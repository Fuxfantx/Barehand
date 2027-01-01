//! The append-only session journal.
//!
//! A line is one `JournalEvent` or an ordered array of them. Append handles isolate torn
//! tails; readers skip malformed records but can report underlying I/O failures to exporters.

use std::io::{BufRead, BufReader, BufWriter, Seek, Write};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::session::{JournalEvent, SessionFiles};

/// One open append handle. Dropping it closes the journal.
pub struct Journal {
    path: PathBuf,
    file: std::fs::File,
}

impl Journal {
    /// Open (creating) `path` for appending, prepared so every later record starts on its own line.
    ///
    /// # Errors
    /// A filesystem failure, reported against `path`.
    pub fn open(path: &Path) -> Result<Self> {
        let file = crate::paths::create_append_log(path).map_err(|e| Error::io(path, e))?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
        })
    }

    /// Open a turn's journal with no other writer permitted while the handle lives. Readers still
    /// work; a shell command that tries to edit the journal is refused by the operating system.
    pub fn open_protected(path: &Path) -> Result<Self> {
        let file = crate::paths::create_append_log_protected(path).map_err(|e| Error::io(path, e))?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
        })
    }

    /// The journal this handle writes.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Byte boundary for readers of a running turn's protected journal.
    pub fn byte_len(&self) -> Option<u64> {
        self.file.metadata().ok().map(|meta| meta.len())
    }

    /// Append one event as one line.
    ///
    /// # Errors
    /// A filesystem failure, reported against the journal.
    pub fn append(&mut self, event: &JournalEvent) -> Result<()> {
        self.append_batch(std::slice::from_ref(event))
    }

    /// Append a batch of events as **one** line, written once and flushed once.
    ///
    /// # Errors
    /// A JSON or filesystem failure. A batch is one write, so a failure leaves no half-record behind
    /// unless the OS wrote part of it; the reader skips that broken line on the next load.
    pub fn append_batch(&mut self, events: &[JournalEvent]) -> Result<()> {
        let line = encode_batch(events).map_err(|e| Error::json(&self.path, e))?;
        self.file
            .write_all(line.as_bytes())
            .map_err(|e| Error::io(&self.path, e))
    }
}

/// One journal line for a batch of events. A single event is written bare, exactly as it always was;
/// an empty batch writes nothing.
fn encode_batch(events: &[JournalEvent]) -> std::result::Result<String, serde_json::Error> {
    let mut line = match events {
        [] => return Ok(String::new()),
        [one] => serde_json::to_string(one)?,
        many => serde_json::to_string(many)?,
    };
    line.push('\n');
    Ok(line)
}

/// Lines of a journal file, as events. A blank line, a torn final line and even invalid UTF-8 are
/// skipped: an interrupted process must not hide everything written before it.
#[derive(Default)]
pub struct JournalReader {
    file: Option<std::fs::File>,
    line: Vec<u8>,
}

impl JournalReader {
    /// Read from the start.
    pub fn open(path: &Path) -> Self {
        Self {
            file: std::fs::File::open(path).ok(),
            line: Vec::new(),
        }
    }

    /// Visit every readable event from the beginning. Stops as soon as `visit` returns false.
    /// Returns how many events were visited.
    pub fn visit(&mut self, mut visit: impl FnMut(JournalEvent) -> bool) -> usize {
        let Some(file) = self.file.as_mut() else {
            return 0;
        };
        // One handle serves every call, so a later visit has to start over: this reads the whole
        // file from the beginning, not what the previous visit left behind.
        if file.rewind().is_err() {
            return 0;
        }
        let mut visited = 0;
        let _ = scan(file, &mut self.line, |event| {
            visited += 1;
            visit(event)
        });
        visited
    }
}

pub(crate) fn scan<T: serde::de::DeserializeOwned>(
    file: &std::fs::File,
    line: &mut Vec<u8>,
    mut visit: impl FnMut(T) -> bool,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(file);
    loop {
        line.clear();
        if reader.read_until(b'\n', line)? == 0 || !visit_line_as(line, &mut visit) {
            return Ok(());
        }
    }
}

/// Visit one single-event or batch line. False means the visitor requested a stop.
pub fn visit_line(line: &[u8], visit: &mut dyn FnMut(JournalEvent) -> bool) -> bool {
    visit_line_as(line, visit)
}

/// Visit one single-event or batch line as `T`. False means the visitor requested a stop.
///
/// The same line rules as [`visit_line`]: invalid UTF-8, a blank line and a line that does not parse
/// as `T` are skipped rather than hiding their neighbours, and a line that is a JSON array is the
/// same events in the same order. `T` may borrow from `line`, so a caller that needs only a few
/// fields of an event can deserialize a small projection instead of a whole [`JournalEvent`].
pub fn visit_line_as<'a, T: serde::Deserialize<'a>>(line: &'a [u8], mut visit: impl FnMut(T) -> bool) -> bool {
    let Ok(text) = std::str::from_utf8(line) else {
        return true;
    };
    let text = text.trim();
    if text.is_empty() {
        return true;
    }
    match text.as_bytes()[0] {
        b'[' => {
            let Ok(events) = serde_json::from_str::<Vec<T>>(text) else {
                return true;
            };
            events.into_iter().all(&mut visit)
        }
        _ => serde_json::from_str::<T>(text).map_or(true, &mut visit),
    }
}

/// Visit every readable event of a session's journal without holding the file or the events.
pub fn visit(files: &SessionFiles, visit: impl FnMut(JournalEvent)) {
    let _ = try_visit(files, visit);
}

/// Unlike a best-effort UI read, an export must not publish a partial file as a success.
pub fn try_visit(files: &SessionFiles, mut visit: impl FnMut(JournalEvent)) -> Result<()> {
    let path = files.journal();
    let file = std::fs::File::open(&path).map_err(|e| Error::io(&path, e))?;
    scan(&file, &mut Vec::new(), |event| {
        visit(event);
        true
    })
    .map_err(|e| Error::io(path, e))
}

/// The first omitted user identifies the saved context if an edit removed the reply.
pub struct ReplyBoundary {
    pub live: Result<usize>,
    pub ambiguous: bool,
    pub next: Option<f64>,
    pub users: std::collections::HashSet<u64>,
}

/// Copy a branch into a new, unpublished journal and return the corresponding
/// transcript cut. Scan past the cut for duplicate replies, without copying them.
pub fn copy_reply_prefix(
    source: &Path,
    destination: &Path,
    assistant: usize,
    expected: &str,
    items: &[serde_json::Value],
) -> Result<ReplyBoundary> {
    let target = assistant
        .checked_sub(1)
        .ok_or_else(|| Error::invalid("No reply selected."))?;
    let input = std::fs::File::open(source).map_err(|e| Error::io(source, e))?;
    let file = std::fs::File::create_new(destination).map_err(|e| Error::io(destination, e))?;
    let mut output = BufWriter::with_capacity(64 * 1024, file);
    let mut pairs = crate::transcript::MessagePairs::replies(items);
    let mut matched = false;
    let mut copying = true;
    let mut following = 0usize;
    let mut users = std::collections::HashSet::new();
    let mut next = None;
    let mut result = Ok(());
    scan(&input, &mut Vec::new(), |event| {
        if copying {
            match &event {
                JournalEvent::User { ts, .. } if !matched => {
                    users.insert(ts.to_bits());
                }
                JournalEvent::User { ts, .. } => {
                    next = Some(*ts);
                    copying = false;
                }
                JournalEvent::Steer { .. } if matched => copying = false,
                _ => {}
            }
        }
        if let JournalEvent::Assistant { text, .. } = &event
            && !text.trim().is_empty()
        {
            if pairs.push(text) == target {
                if text != expected {
                    return false;
                }
                matched = true;
            } else if matched && copying {
                following += 1;
            }
        }
        if copying {
            result = serde_json::to_writer(&mut output, &event)
                .map_err(|e| Error::json(destination, e))
                .and_then(|()| output.write_all(b"\n").map_err(|e| Error::io(destination, e)));
        }
        result.is_ok()
    })
    .map_err(|e| Error::io(source, e))?;
    result?;
    if !matched {
        return Err(Error::invalid("That reply is no longer in this conversation."));
    }
    output.flush().map_err(|e| Error::io(destination, e))?;
    Ok(ReplyBoundary {
        ambiguous: pairs.missing_copy(target),
        live: reply_cut(items, pairs.locate(target), following),
        next,
        users,
    })
}

fn reply_cut(items: &[serde_json::Value], index: Option<usize>, following: usize) -> Result<usize> {
    let index = index.ok_or_else(|| Error::invalid("That reply is no longer in the transcript."))?;
    let after = index + 1;
    let cut = items[after..]
        .iter()
        .position(|item| crate::transcript::is_message(item, "user"))
        .map_or(items.len(), |i| after + i);
    // A deleted user boundary must not pull later replies into the branch.
    if items[after..cut]
        .iter()
        .filter(|item| {
            crate::transcript::is_message(item, "assistant") && !crate::transcript::message_text(item).trim().is_empty()
        })
        .count()
        > following
    {
        return Err(Error::invalid(
            "The transcript no longer has a matching branch boundary.",
        ));
    }
    Ok(cut)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::{assistant_message, developer_note, user_message};

    fn events() -> Vec<JournalEvent> {
        vec![
            JournalEvent::User {
                text: "a".into(),
                images: vec![],
                audio: vec![],
                queued: false,
                ts: 1.0,
            },
            JournalEvent::Assistant {
                text: "b\nline two".into(),
                ts: 2.0,
            },
            JournalEvent::Step {
                model: None,
                input_tokens: Some(4),
                cached_tokens: None,
                output_tokens: Some(9),
                decode_s: 0.0,
            },
        ]
    }

    fn read_all(path: &Path) -> Vec<JournalEvent> {
        let mut read = Vec::new();
        JournalReader::open(path).visit(|event| {
            read.push(event);
            true
        });
        read
    }

    #[test]
    fn a_branch_stops_inside_a_batch_and_checks_the_selected_reply() {
        let dir = std::env::temp_dir().join(format!("barehand-journal-fork-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("source");
        let copy = dir.join("copy");
        let first = events();
        let batch = [first.as_slice(), first.as_slice()].concat();
        std::fs::write(&path, encode_batch(&batch).unwrap()).unwrap();
        let items = [
            assistant_message("b\nline two"),
            developer_note("meter"),
            user_message("a", &[]),
            assistant_message("b\nline two"),
        ];
        let branch = |file: &Path, n, text: &str| copy_reply_prefix(&path, file, n, text, &items).and_then(|b| b.live);
        assert_eq!(branch(&copy, 1, "b\nline two").unwrap(), 2);
        assert_eq!(read_all(&copy), first);
        assert!(branch(&copy, 1, "b\nline two").is_err());
        assert!(branch(&dir.join("stale"), 1, "stale").is_err());
        assert!(branch(&dir.join("missing"), 3, "b\nline two").is_err());
        assert!(branch(&dir.join("zero"), 0, "b\nline two").is_err());
        // A transcript edit left one of two identical replies. Never branch the
        // earlier journal event at the remaining, later copy.
        let no_boundary = [items[0].clone(), items[3].clone()];
        assert!(
            copy_reply_prefix(&path, &dir.join("no-boundary"), 1, "b\nline two", &no_boundary)
                .and_then(|b| b.live)
                .is_err()
        );
        let edited = &items[2..];
        assert!(
            copy_reply_prefix(&path, &dir.join("removed"), 1, "b\nline two", edited)
                .and_then(|b| b.live)
                .is_err()
        );
        assert_eq!(
            copy_reply_prefix(&path, &dir.join("kept"), 2, "b\nline two", edited)
                .and_then(|b| b.live)
                .unwrap(),
            2
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_batch_is_one_line_and_reads_back_in_order() {
        let dir = std::env::temp_dir().join(format!("barehand-journal-batch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("journal.jsonl");
        let mut journal = Journal::open(&path).unwrap();
        let events = events();
        journal.append(&events[0]).unwrap();
        journal.append_batch(&events[1..]).unwrap();
        journal.append_batch(&[]).unwrap();
        drop(journal);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2, "a batch is one line");
        assert_eq!(read_all(&path), events);

        // A record left without its newline (a crash mid-append, an older writer) is isolated rather
        // than swallowing the next event.
        std::fs::write(&path, "{\"kind\":\"interrupt\",\"ts\":3.0}").unwrap();
        let mut journal = Journal::open(&path).unwrap();
        journal.append(&events[0]).unwrap();
        drop(journal);
        let read = read_all(&path);
        assert_eq!(read.len(), 2, "the torn line is skipped, the new event kept");
        assert!(matches!(read.last(), Some(JournalEvent::User { text, .. }) if text == "a"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_branch_stops_at_a_steered_message_like_the_transcript_does() {
        let dir = std::env::temp_dir().join(format!("barehand-journal-steer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("source");
        let events = [
            JournalEvent::User {
                text: "a".into(),
                images: vec![],
                audio: vec![],
                queued: false,
                ts: 1.0,
            },
            JournalEvent::Assistant {
                text: "b".into(),
                ts: 2.0,
            },
            JournalEvent::Steer {
                text: "look at this".into(),
                images: vec![],
                audio: vec![],
                files: vec![],
                ts: 3.0,
            },
            JournalEvent::Assistant {
                text: "c".into(),
                ts: 4.0,
            },
            JournalEvent::TurnEnd {
                status: "replied".into(),
                summary: String::new(),
                ts: 5.0,
            },
        ];

        // One event per line first, then the same history as a single batched line.
        let mut lines = String::new();
        for event in &events {
            lines.push_str(&encode_batch(std::slice::from_ref(event)).unwrap());
        }
        std::fs::write(&path, &lines).unwrap();
        let copy = dir.join("copy");
        let items = [
            assistant_message("b"),
            user_message("look at this", &[]),
            assistant_message("c"),
        ];
        assert_eq!(
            copy_reply_prefix(&path, &copy, 1, "b", &items)
                .and_then(|b| b.live)
                .unwrap(),
            1
        );
        assert_eq!(
            read_all(&copy),
            events[..2],
            "a message steered into the turn ends the branch as a user message does"
        );

        std::fs::write(&path, encode_batch(&events).unwrap()).unwrap();
        let batched = dir.join("batched");
        copy_reply_prefix(&path, &batched, 1, "b", &items)
            .and_then(|b| b.live)
            .unwrap();
        assert_eq!(read_all(&batched), events[..2], "and it stops inside a batched line");

        // The reply that answers the steered message is still a branch point of its own.
        let later = dir.join("later");
        copy_reply_prefix(&path, &later, 2, "c", &items)
            .and_then(|b| b.live)
            .unwrap();
        assert_eq!(read_all(&later), events);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_lines_do_not_hide_their_neighbours() {
        let dir = std::env::temp_dir().join(format!("barehand-journal-torn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("journal.jsonl");
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"{\"kind\":\"assistant\",\"text\":\"one\",\"ts\":1.0}\n");
        bytes.extend_from_slice(b"not json\n");
        // A torn write of a non-ASCII payload leaves exactly this: an unpaired byte.
        bytes.push(0xff);
        bytes.extend_from_slice(b"\n\n");
        bytes.extend_from_slice(b"[{\"kind\":\"turn_end\",\"status\":\"replied\",\"summary\":\"\",\"ts\":2.0}]\n");
        bytes.extend_from_slice(b"{\"kind\":\"tur");
        std::fs::write(&path, bytes).unwrap();
        let read = read_all(&path);
        assert_eq!(read.len(), 2);
        assert!(matches!(read[1], JournalEvent::TurnEnd { .. }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lightweight_projection_reads_single_and_batched_lines() {
        // A projection may borrow from the line, so a reader that needs one field of an event does
        // not pay for a whole `JournalEvent`.
        #[derive(serde::Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum Mention<'a> {
            User { text: &'a str },
            Assistant { text: &'a str },
        }
        let events = [
            JournalEvent::User {
                text: "first".into(),
                images: vec![],
                audio: vec![],
                queued: false,
                ts: 1.0,
            },
            JournalEvent::Assistant {
                text: "second".into(),
                ts: 2.0,
            },
            JournalEvent::Step {
                model: None,
                input_tokens: Some(4),
                cached_tokens: None,
                output_tokens: Some(9),
                decode_s: 0.0,
            },
        ];
        let single = encode_batch(&events[..1]).unwrap();
        let batch = encode_batch(&events[..2]).unwrap();

        let mut found = Vec::new();
        let mut record = |mention: Mention<'_>| {
            found.push(match mention {
                Mention::User { text } | Mention::Assistant { text } => text.to_owned(),
            });
            true
        };
        assert!(visit_line_as(single.as_bytes(), &mut record));
        assert!(visit_line_as(batch.as_bytes(), &mut record));
        assert_eq!(found, vec!["first".to_owned(), "first".to_owned(), "second".to_owned()]);

        // A stop inside a batch is honoured, exactly as it is for whole events.
        let mut seen = 0;
        assert!(!visit_line_as(batch.as_bytes(), |_: Mention<'_>| {
            seen += 1;
            false
        }));
        assert_eq!(seen, 1);

        // A kind the projection does not know leaves that line unread, the same rule a whole
        // event that no longer parses follows.
        let unknown = encode_batch(&events[2..]).unwrap();
        let mut skipped = 0;
        assert!(visit_line_as(unknown.as_bytes(), |_: Mention<'_>| {
            skipped += 1;
            true
        }));
        assert_eq!(skipped, 0);

        // The full event type reads through the same entry point.
        let mut whole = 0;
        assert!(visit_line_as(batch.as_bytes(), |_: JournalEvent| {
            whole += 1;
            true
        }));
        assert_eq!(whole, 2);
    }

    #[test]
    fn a_protected_journal_refuses_other_writers_but_keeps_reading() {
        let dir = std::env::temp_dir().join(format!("barehand-journal-protected-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("journal.jsonl");
        let mut journal = Journal::open_protected(&path).unwrap();
        let events = events();
        journal.append(&events[0]).unwrap();
        let reader = read_all(&path);
        assert_eq!(reader.len(), 1);
        #[cfg(windows)]
        {
            let refused = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .open(&path);
            assert!(
                refused.is_err(),
                "another writer must be refused while the turn holds the journal"
            );
        }
        journal.append(&events[1]).unwrap();
        drop(journal);
        assert_eq!(read_all(&path), events[..2]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reader_starts_from_the_beginning_on_every_visit() {
        let dir = std::env::temp_dir().join(format!("barehand-journal-rewind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("journal.jsonl");
        let events = events();
        std::fs::write(&path, encode_batch(&events).unwrap()).unwrap();

        let mut reader = JournalReader::open(&path);
        let mut first = Vec::new();
        assert_eq!(
            reader.visit(|event| {
                first.push(event);
                true
            }),
            events.len()
        );
        assert_eq!(first, events);
        // A visit that stops early must not move the start of the next one.
        assert_eq!(reader.visit(|_| false), 1);
        let mut again = Vec::new();
        assert_eq!(
            reader.visit(|event| {
                again.push(event);
                true
            }),
            events.len(),
            "the second visit reads the same events as the first"
        );
        assert_eq!(again, events);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
