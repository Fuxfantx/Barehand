//! The append-only session journal.
//!
//! `log/journal.jsonl` holds one `JournalEvent` per line. A line may also be an **array** of events:
//! an event carrying multi-megabyte tool output makes one enormous JSON line, and git's own index
//! rewrites every line's newline-to-memory position from scratch, so a session of such lines turns
//! appending into quadratic work. An array is the same events in the same order, is still one line, and
//! is what every reader here already sees through its line splitter. A reader that predates this
//! format would have treated such a line as unreadable; nothing else about the file changed.
//!
//! One file handle per journal, one `write` per batch of events, one flush to the OS. Nothing is
//! reopened and nothing is read back: the torn-tail handling lives in the one place that creates the
//! file (see `crate::paths::create_append_log`) and in the reader, which skips an unreadable line
//! rather than letting it hide its neighbours.

use std::io::{BufRead, BufReader, BufWriter, Write};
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
        let Some(file) = &self.file else {
            return 0;
        };
        let mut reader = BufReader::new(file);
        let mut visited = 0;
        loop {
            self.line.clear();
            match reader.read_until(b'\n', &mut self.line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let keep_going = visit_line(&self.line, &mut |event| {
                        visited += 1;
                        visit(event)
                    });
                    if !keep_going {
                        break;
                    }
                }
            }
        }
        visited
    }
}

/// Visit one single-event or batch line. False means the visitor requested a stop.
pub fn visit_line(line: &[u8], visit: &mut dyn FnMut(JournalEvent) -> bool) -> bool {
    let Ok(text) = std::str::from_utf8(line) else {
        return true;
    };
    let text = text.trim();
    if text.is_empty() {
        return true;
    }
    match text.as_bytes()[0] {
        b'[' => {
            let Ok(events) = serde_json::from_str::<Vec<JournalEvent>>(text) else {
                return true;
            };
            events.into_iter().all(visit)
        }
        _ => serde_json::from_str::<JournalEvent>(text).map_or(true, visit),
    }
}

/// Visit every readable event of a session's journal without holding the file or the events.
pub fn visit(files: &SessionFiles, mut visit: impl FnMut(JournalEvent)) {
    JournalReader::open(&files.journal()).visit(|event| {
        visit(event);
        true
    });
}

/// Copy a branch into a new, unpublished journal. Keep memory proportional
/// to one record, stop before the next user even inside a batched line, and
/// propagate I/O errors rather than publishing a silently truncated branch.
pub fn copy_reply_prefix(source: &Path, destination: &Path, assistant: usize, expected: &str) -> Result<()> {
    let mut input = BufReader::new(std::fs::File::open(source).map_err(|e| Error::io(source, e))?);
    let file = std::fs::File::create_new(destination).map_err(|e| Error::io(destination, e))?;
    let mut output = BufWriter::with_capacity(64 * 1024, file);
    let mut line = Vec::new();
    let mut seen = 0;
    let mut matched = false;
    let mut result = Ok(());
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line).map_err(|e| Error::io(source, e))? == 0 { break; }
        let keep_going = visit_line(&line, &mut |event| {
            if matched && matches!(event, JournalEvent::User { .. }) { return false; }
            if let JournalEvent::Assistant { text, .. } = &event && !text.trim().is_empty() {
                seen += 1;
                if seen == assistant {
                    if text != expected { return false; }
                    matched = true;
                }
            }
            result = serde_json::to_writer(&mut output, &event)
                .map_err(|e| Error::json(destination, e))
                .and_then(|()| output.write_all(b"\n").map_err(|e| Error::io(destination, e)));
            result.is_ok()
        });
        if !keep_going { break; }
    }
    result?;
    if !matched { return Err(Error::invalid("That reply is no longer in this conversation.")); }
    output.flush().map_err(|e| Error::io(destination, e))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        copy_reply_prefix(&path, &copy, 1, "b\nline two").unwrap();
        assert_eq!(read_all(&copy), first);
        assert!(copy_reply_prefix(&path, &copy, 1, "b\nline two").is_err());
        assert!(copy_reply_prefix(&path, &dir.join("stale"), 1, "stale").is_err());
        assert!(copy_reply_prefix(&path, &dir.join("missing"), 3, "b\nline two").is_err());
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
}
