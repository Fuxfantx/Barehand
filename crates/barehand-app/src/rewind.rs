//! Conversation rewind: truncate the journal and transcript at one user message and optionally
//! restore the file checkpoint from the turn that message started.

use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::OnceLock;

use barehand_agent::history::{guard_history, still_current};
use barehand_core::paths::{PendingReplace, atomic_replace};
use barehand_core::session::{JournalEvent, SessionFiles};
use barehand_core::transcript;
pub(crate) use barehand_snapshot::FileStatus as FileLine;
use barehand_snapshot::restore::{RewindReview, review_rewind};
use barehand_snapshot::{Git, How, Layout, SnapshotId, Store, patch};

static GIT: OnceLock<Result<Git, String>> = OnceLock::new();

fn git() -> Result<Git, String> {
    GIT.get_or_init(|| Git::discover().map_err(|error| error.to_string()))
        .clone()
}

fn open_store_with(layout: Layout, work_dir: &Path) -> Result<Store, String> {
    let git = git()?;
    let mut store = Store::with_layout(layout, work_dir, git);
    store.load().map_err(|error| error.to_string())?;
    Ok(store)
}

/// What confirming the rewind does to the person's own hand edits at one path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileNote {
    /// Local edits survive, either untouched or merged with the undo.
    Kept,
    /// Confirm overwrites or removes the hand edit from the checkpoint.
    Conflict,
}

/// What the rewind dialog shows for the selected user message before anything is changed.
#[derive(Debug)]
pub(crate) struct RewindPreview {
    pub turn: u32,
    pub review: RewindReview,
    pub files: Vec<FileLine>,
    /// Conflicts come first, then kept edits, then ordinary paths. The UI can jump to
    /// any row by its vertical offset without walking or laying out the earlier rows.
    pub conflicts: usize,
    pub annotated: usize,
}

/// Only an explicitly reviewed file rewind may change files or retire checkpoints.
pub(crate) struct FilePlan {
    pub turn: u32,
    pub review: RewindReview,
}

/// An error aborts the rewind. A warning means the histories were committed but checkpoint
/// cleanup failed and the GUI must still replace its old rows.
pub(crate) fn apply(
    files: &SessionFiles,
    work: &Path,
    index: u32,
    text: &str,
    ts: f64,
    plan: Option<&FilePlan>,
) -> Result<Option<String>, String> {
    let mut recovery = None;
    let histories = rewind_checked(files, index, Some((text, ts)), || {
        if let Some(plan) = plan {
            recovery = restore_files(&files.dir, work, plan.turn, &plan.review)?;
        }
        Ok(())
    });
    let warning = histories.map_err(|error| match recovery {
        Some(id) => format!("{error}; working files were already restored. Pre-restore backup: {id}"),
        None => error,
    })?;
    let cleanup = plan.and_then(|plan| truncate_checkpoints(&files.dir, work, plan.turn).err());
    Ok(match (warning, cleanup) {
        (Some(first), Some(second)) => Some(format!("{first}; {second}")),
        (first, second) => first.or(second),
    })
}

/// New writers record the exact journal timestamp: a background first-turn checkpoint can
/// finish *after* its user event. Never fall back to an unrelated tagged checkpoint when a
/// failed turn has no checkpoint. Older, untagged sessions retain their original lookup.
fn turn_for_ts(store: &Store, ts: f64) -> Option<u32> {
    let mut legacy = None;
    for entry in store.manifest().entries.iter().rev() {
        match entry.extra.get("user_time").and_then(serde_json::Value::as_f64) {
            Some(user_time) if user_time == ts => return Some(entry.turn),
            Some(user_time) if user_time < ts => return None,
            None if entry.at <= ts && legacy.is_none() => legacy = Some(entry.turn),
            _ => {}
        }
    }
    legacy
}

/// Describe the files the selected message's turn changed and what a merge would decide, on the
/// caller's worker: this opens the snapshot store and runs Git.
pub(crate) fn preview_message(session_dir: &Path, work_dir: &Path, ts: f64) -> Result<Option<RewindPreview>, String> {
    let layout = Layout::for_session(session_dir, work_dir);
    if !layout.index_path.try_exists().map_err(|e| e.to_string())? {
        return Ok(None);
    }
    let repo = layout.repo_dir.clone();
    barehand_snapshot::with_repo_io(&repo, || {
        let store = open_store_with(layout, work_dir)?;
        let Some(turn) = turn_for_ts(&store, ts) else {
            return Ok(None);
        };
        let Some(entry) = store.manifest().entry(turn) else {
            return Ok(None);
        };
        let Some(end) = entry.end.as_ref() else { return Ok(None) };
        if &entry.commit == end {
            return Ok(None);
        }
        let mut files = patch::file_changes(&store, &entry.commit, end).map_err(|error| error.to_string())?;
        if files.is_empty() {
            return Ok(None);
        }
        let (plan, review) = review_rewind(&store, turn).map_err(|error| error.to_string())?;
        let merged = plan.changes().iter().filter(|c| c.how == How::Merged).map(|c| &c.path);
        let mut notes: BTreeMap<_, _> = plan.kept().iter().chain(merged).map(|p| (p, FileNote::Kept)).collect();
        // A conflict may also be in `kept` or `merged`. Only these paths are overwritten on confirm.
        for conflict in plan.conflicts() {
            notes.insert(&conflict.path, FileNote::Conflict);
        }
        // Keep the original order within each group. Only the worker needs the lookup table.
        let rank = |f: &FileLine| match notes.get(&f.path) {
            Some(FileNote::Conflict) => 0,
            Some(FileNote::Kept) => 1,
            None => 2,
        };
        files.sort_by_key(rank);
        let annotated = files.partition_point(|f| rank(f) < 2);
        let conflicts = files[..annotated].partition_point(|f| rank(f) == 0);
        if conflicts != plan.conflicts().len() {
            return Err("Cannot show every conflicting file. Review the latest changes and try again.".into());
        }
        Ok(Some(RewindPreview {
            turn,
            review,
            files,
            conflicts,
            annotated,
        }))
    })
}

/// Preserve every complete prefix line verbatim, including future fields. Only the one
/// batch straddling the cut needs re-encoding. Steer is a user message in the transcript
/// but not a numbered user bubble in the journal.
struct Prefix {
    bytes: Vec<u8>,
    ordinal: usize,
    replies: usize,
    cut: Option<usize>,
    ambiguous: bool,
    ts: f64,
    kept_users: HashSet<u64>,
}

fn journal_prefix(
    mut reader: impl BufRead,
    index: u32,
    expected: Option<(&str, f64)>,
    items: &[serde_json::Value],
) -> Result<Prefix, String> {
    let mut pairs = transcript::MessagePairs::users(items);
    let mut kept = Vec::new();
    let mut users = 0u32;
    let mut kept_users = HashSet::new();
    let mut replies = 0;
    let mut target = None;
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).map_err(|error| error.to_string())? == 0 {
            break;
        }
        let mut position = 0usize;
        let mut selected = None;
        barehand_core::journal::visit_line(&line, &mut |event| {
            match event {
                JournalEvent::User { text, ts, .. } => {
                    let ordinal = pairs.push(&text);
                    if users < index {
                        kept_users.insert(ts.to_bits());
                    } else if users == index {
                        selected = Some((ordinal, position, text, ts));
                    }
                    users += 1;
                }
                JournalEvent::Steer { text, .. } => {
                    pairs.push(&text);
                }
                JournalEvent::Assistant { text, .. }
                    if target.is_none() && selected.is_none() && !text.trim().is_empty() =>
                {
                    replies += 1
                }
                _ => {}
            }
            position += 1;
            true
        });
        if let Some((ordinal, position, text, ts)) = selected {
            if expected.is_some_and(|(visible, stamp)| visible != text || stamp != ts) {
                return Err("The selected message changed. Reopen the conversation before rewinding.".into());
            }
            if position != 0 {
                let mut batch: Vec<serde_json::Value> = serde_json::from_slice(&line).map_err(|e| e.to_string())?;
                batch.truncate(position);
                serde_json::to_writer(&mut kept, &batch).map_err(|e| e.to_string())?;
                kept.push(b'\n');
            }
            target = Some((ordinal, ts));
        } else if target.is_none() {
            kept.extend_from_slice(&line);
        }
    }
    let (ordinal, ts) = target.ok_or("That message is no longer in the journal.")?;
    let ambiguous = pairs.missing_copy(ordinal);
    let cut = pairs.locate(ordinal);
    Ok(Prefix {
        ambiguous,
        ts,
        kept_users,
        bytes: kept,
        ordinal,
        replies,
        cut,
    })
}

/// Validate and stage both histories before the optional file restore. Keep the journal
/// protected against concurrent appends, and roll back a failed second replace byte-for-byte.
pub(crate) fn rewind_checked(
    files: &SessionFiles,
    user_index: u32,
    expected: Option<(&str, f64)>,
    before_commit: impl FnOnce() -> Result<(), String>,
) -> Result<Option<String>, String> {
    let journal = files.journal();
    let transcript_path = files.transcript();
    let journal_guard = guard_history(&journal).map_err(|e| format!("{}: {e}", journal.display()))?;
    let transcript_guard =
        guard_history(&transcript_path).map_err(|e| format!("{}: {e}", transcript_path.display()))?;
    let original = std::io::read_to_string(&transcript_guard).map_err(|e| e.to_string())?;
    let mut doc = transcript::parse_str(&original).map_err(|e| e.to_string())?;
    let Prefix {
        bytes: kept,
        ordinal,
        replies,
        cut,
        ambiguous,
        ts,
        kept_users,
    } = journal_prefix(BufReader::new(&journal_guard), user_index, expected, &doc.items)?;
    let recovery = barehand_agent::RewindRecovery::new(files);
    let last_good = files.last_good_transcript();
    let archive = files.rewind_contexts();
    let state_path = files.state_meta();
    let mut sidecars = Vec::new();
    for path in recovery
        .paths()
        .into_iter()
        .chain([last_good.as_path(), archive.as_path(), state_path.as_path()])
    {
        match guard_history(path) {
            Ok(file) => sidecars.push((path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("{}: {error}", path.display())),
        }
    }
    std::fs::create_dir_all(files.state()).map_err(|e| e.to_string())?;
    let mut state = barehand_core::session::load_run_state(files).map_err(|e| e.to_string())?;
    let had_cuts = !state.rewind.is_empty() || state.provisional.is_some();
    let mut saved = barehand_agent::history::Prefixes::open(files, &mut state, &doc).map_err(|e| e.to_string())?;
    let restored = if ambiguous || cut.is_none() {
        saved.before(ts)
    } else {
        None
    };
    let (replacement, mut recovery_writes) = if let Some(items) = restored {
        items.clone_into(&mut doc.items);
        let text = transcript::encode(&doc);
        let writes = recovery.stage_restored(text.as_bytes()).map_err(|e| e.to_string())?;
        (text, writes)
    } else {
        let cut = cut.ok_or("The transcript no longer matches this journal message; nothing was rewound.")?;
        let removed = doc.items.split_off(cut);
        let text = transcript::encode(&doc);
        let writes = recovery
            .stage(ordinal, &removed, text.as_bytes())
            .map_err(|e| e.to_string())?;
        (text, writes)
    };
    saved.retain(&mut state, &kept_users);
    drop(doc);
    if !saved.is_empty() || archive.try_exists().map_err(|e| e.to_string())? {
        recovery_writes.push(saved.stage(&archive).map_err(|e| e.to_string())?);
    }
    drop(saved);
    if had_cuts {
        let meta = serde_json::to_vec(&state).map_err(|e| e.to_string())?;
        recovery_writes.push(PendingReplace::stage(&state_path, &meta).map_err(|e| e.to_string())?);
    }
    let checkpoint = PendingReplace::stage(&last_good, replacement.as_bytes()).map_err(|e| e.to_string())?;
    let new_journal = PendingReplace::stage(&journal, &kept).map_err(|e| e.to_string())?;
    drop(kept);
    let new_transcript = PendingReplace::stage(&transcript_path, replacement.as_bytes()).map_err(|e| e.to_string())?;
    before_commit()?;
    for (path, guard) in sidecars.iter().map(|(path, guard)| (*path, guard)).chain([
        (transcript_path.as_path(), &transcript_guard),
        (journal.as_path(), &journal_guard),
    ]) {
        if !still_current(path, guard).map_err(|e| e.to_string())? {
            return Err(format!("{} was replaced while preparing the rewind.", path.display()));
        }
    }
    new_transcript.commit().map_err(|e| e.to_string())?;
    if let Err(error) = new_journal.commit() {
        if std::fs::read(&transcript_path).is_ok_and(|saved| saved == replacement.as_bytes()) {
            atomic_replace(&transcript_path, original.as_bytes())
                .map_err(|undo| format!("{error}; transcript rollback failed: {undo}"))?;
        }
        return Err(error.to_string());
    }
    // The history is committed: an unexpected late failure must refresh the visible rows
    // and show a warning rather than offer to apply the same rewind twice.
    crate::gui::reply_images::discard_after(&files.dir, replies);
    let mut warning = None;
    for write in recovery_writes {
        if let Err(error) = write.commit() {
            warning = Some(format!("Could not update edit recovery: {error}"));
        }
    }
    if let Err(error) = checkpoint.commit() {
        warning = Some(format!("Could not update transcript checkpoint: {error}"));
    }
    Ok(warning)
}

#[cfg(test)]
pub(crate) fn truncate_conversation(files: &SessionFiles, user_index: u32) -> Result<(), String> {
    rewind_checked(files, user_index, None, || Ok(())).map(|warning| assert!(warning.is_none()))
}

/// Remove the checkpoints from `turn` onward; the git objects stay in the private repository.
pub(crate) fn truncate_checkpoints(session_dir: &Path, work_dir: &Path, turn: u32) -> Result<(), String> {
    let layout = Layout::for_session(session_dir, work_dir);
    let repo = layout.repo_dir.clone();
    barehand_snapshot::with_repo_io(&repo, || {
        let mut store = open_store_with(layout, work_dir)?;
        if store.manifest_mut().truncate_from(turn) == 0 {
            return Ok(());
        }
        store.save().map_err(|error| error.to_string())
    })
}

fn restore_files(
    session_dir: &Path,
    work_dir: &Path,
    turn: u32,
    review: &RewindReview,
) -> Result<Option<SnapshotId>, String> {
    let layout = Layout::for_session(session_dir, work_dir);
    let repo = layout.repo_dir.clone();
    barehand_snapshot::with_repo_io(&repo, || {
        let mut store = open_store_with(layout, work_dir)?;
        let result = review.confirm(&mut store, turn).map_err(|error| error.to_string())?;
        if !result.applied() {
            return Err(result.summary());
        }
        Ok(result.backup().cloned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use barehand_core::paths::atomic_write;
    use barehand_core::session::{append_journal, read_journal};
    use barehand_core::transcript::{TranscriptDocument, assistant_message, system_message, user_message};

    fn session() -> (std::path::PathBuf, SessionFiles) {
        let dir = crate::test_support::temp_dir("rewind");
        (dir.clone(), SessionFiles::new(dir))
    }

    #[test]
    fn manual_trim_guards_the_reviewed_version_and_only_rewrites_once() {
        use barehand_agent::history::trim_context;
        use serde_json::json;
        let (root, _) = session();
        let path = root.join("transcript.json");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&path, "[]").unwrap();
        let stamp = || barehand_agent::current_stamp(&path).unwrap();
        let old = stamp();
        let mut items = vec![
            json!({"role":"user","content":"hello"}),
            transcript::developer_note("[Turn 1] Context 20k"),
        ];
        for index in 0..5 {
            let id = format!("call-{index}");
            items.push(json!({"type":"function_call", "call_id":id, "name":"shell", "arguments":r#"{"command":"ls", "description":"List files"}"#}));
            items.push(
                json!({"type":"function_call_output", "call_id":id,"output":"long output\n[exit 0, 14tok, 1.2s]"}),
            );
        }
        items.push(transcript::developer_note("[Turn 2] Context 30k"));
        let raw = json!({"items": items, "extra-key": 7}).to_string();
        std::fs::write(&path, &raw).unwrap();
        assert!(trim_context(&path, old).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
        assert!(trim_context(&path, stamp()).unwrap());
        let after = transcript::load(&path).unwrap();
        assert_eq!(after.extra["extra-key"], 7);
        assert_eq!(after.items[0], items[0]);
        let args: serde_json::Value = serde_json::from_str(after.items[1]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args["command"], "[summarized] List files");
        assert_eq!(after.items[2]["output"], "[exit 0, 14tok, 1.2s] see journal.jsonl");
        assert_eq!(&after.items[5..], &items[6..]);
        let saved = stamp();
        assert!(!trim_context(&path, saved).unwrap());
        assert_eq!(stamp(), saved);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn truncating_keeps_the_prefix_before_the_selected_message() {
        let (dir, files) = session();
        let doc = TranscriptDocument::new(vec![
            system_message("prompt"),
            user_message("first", &[]),
            assistant_message("answer one"),
            user_message("second", &[]),
            assistant_message("answer two"),
        ]);
        transcript::save(&files.transcript(), &doc).unwrap();
        for text in ["first", "second"] {
            append_journal(
                &files,
                &JournalEvent::User {
                    text: text.into(),
                    images: Vec::new(),
                    audio: Vec::new(),
                    queued: false,
                    ts: 1.0,
                },
            )
            .unwrap();
            append_journal(
                &files,
                &JournalEvent::Assistant {
                    text: "answer".into(),
                    ts: 1.0,
                },
            )
            .unwrap();
        }
        // Conversation-only rewind neither parses the snapshot index nor opens a Git store.
        let work = dir.join("offline");
        let layout = Layout::for_session(&files.dir, &work);
        std::fs::write(&layout.index_path, b"unreadable").unwrap();
        assert!(apply(&files, &work, 1, "second", 1.0, None).unwrap().is_none());
        assert_eq!(std::fs::read(&layout.index_path).unwrap(), b"unreadable");
        assert!(!layout.repo_dir.exists());
        let items = transcript::load(&files.transcript()).unwrap().items;
        assert_eq!(items.len(), 3);
        assert_eq!(transcript::text_of(&items[1]), "first");
        let journal = read_journal(&files);
        assert_eq!(
            journal
                .iter()
                .filter(|event| matches!(event, JournalEvent::User { .. }))
                .count(),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn edits_cannot_move_a_rewind_to_an_earlier_copy_of_the_message() {
        let (dir, files) = session();
        let doc = TranscriptDocument::new(vec![
            user_message("<context>AGENTS.md: go</context>\n\nfirst", &[]),
            user_message("go", &[]),
            assistant_message("done"),
        ]);
        transcript::save(&files.transcript(), &doc).unwrap();
        let events = ["first", "go", "go"]
            .into_iter()
            .enumerate()
            .map(|(i, text)| JournalEvent::User {
                text: text.into(),
                images: vec![],
                audio: vec![],
                queued: false,
                ts: i as f64,
            })
            .collect::<Vec<_>>();
        barehand_core::journal::Journal::open(&files.journal())
            .unwrap()
            .append_batch(&events)
            .unwrap();
        assert!(rewind_checked(&files, 1, Some(("go", 1.0)), || panic!("removed message")).is_err());
        assert_eq!(read_journal(&files), events);
        rewind_checked(&files, 2, Some(("go", 2.0)), || Ok(())).unwrap();
        assert_eq!(read_journal(&files), events[..2]);
        assert_eq!(transcript::load(&files.transcript()).unwrap().items, doc.items[..1]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn displaced_repeated_message_preserves_later_manual_redactions_and_rebases_recovery() {
        let (dir, files) = session();
        let first = user_message("go", &[]);
        let answer = assistant_message("private");
        let accepted = TranscriptDocument::new(vec![first.clone(), answer.clone()]);
        transcript::save(&files.accepted_transcript(), &accepted).unwrap();
        let edited = TranscriptDocument::new(vec![first.clone(), assistant_message("edited")]);
        transcript::save(&files.transcript(), &edited).unwrap();
        let archive = serde_json::json!({ "cuts": [[1.0,0],[2.0,2]], "items": accepted.items });
        atomic_write(&files.rewind_contexts(), format!("{archive}\n{{bad").as_bytes()).unwrap();
        for ts in [1.0, 2.0] {
            append_journal(
                &files,
                &JournalEvent::User {
                    text: "go".into(),
                    images: vec![],
                    audio: vec![],
                    queued: false,
                    ts,
                },
            )
            .unwrap();
        }
        rewind_checked(&files, 1, Some(("go", 2.0)), || Ok(())).unwrap();
        assert_eq!(transcript::load(&files.transcript()).unwrap(), edited);
        assert_eq!(transcript::load(&files.accepted_transcript()).unwrap(), edited);
        assert_eq!(transcript::load(&files.last_good_transcript()).unwrap(), edited);
        assert_eq!(read_journal(&files).len(), 1);
        let kept = std::fs::read_to_string(files.rewind_contexts()).unwrap();
        assert!(!kept.contains("private") && !kept.contains("2.0"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn adjacent_manual_image_removals_restore_only_surviving_parts() {
        let (dir, files) = session();
        let private = ("data:image/png;base64,AAAA".into(), "auto".into());
        let shared = ("data:image/png;base64,BBBB".into(), "auto".into());
        let original = TranscriptDocument::new(vec![
            user_message("one", std::slice::from_ref(&private)),
            user_message("two", &[private, shared.clone()]),
            user_message("three", &[]),
        ]);
        transcript::save(&files.accepted_transcript(), &original).unwrap();
        let edited = TranscriptDocument::new(vec![user_message("one", &[]), user_message("two", &[shared])]);
        transcript::save(&files.transcript(), &edited).unwrap();
        let archive = serde_json::json!({"cuts": [[1.0, 0], [2.0, 1], [3.0, 2]], "items": &original.items[..2]});
        atomic_write(&files.rewind_contexts(), archive.to_string().as_bytes()).unwrap();
        for (ts, text) in [(1.0, "one"), (2.0, "two"), (3.0, "three")] {
            append_journal(
                &files,
                &JournalEvent::User {
                    text: text.into(),
                    images: vec![],
                    audio: vec![],
                    queued: false,
                    ts,
                },
            )
            .unwrap();
        }
        truncate_conversation(&files, 2).unwrap();
        for path in [
            files.transcript(),
            files.accepted_transcript(),
            files.last_good_transcript(),
        ] {
            assert_eq!(transcript::load(&path).unwrap(), edited);
        }
        assert!(
            !std::fs::read_to_string(files.rewind_contexts())
                .unwrap()
                .contains("AAAA")
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn manual_removal_before_rewind_is_not_undone_even_without_another_turn() {
        let (dir, files) = session();
        let original = TranscriptDocument::new(vec![
            user_message("one", &[]),
            assistant_message("private"),
            user_message("two", &[]),
        ]);
        transcript::save(&files.accepted_transcript(), &original).unwrap();
        let edited = TranscriptDocument::new(vec![original.items[0].clone()]);
        transcript::save(&files.transcript(), &edited).unwrap();
        barehand_core::session::save_run_state(
            &files,
            &barehand_core::session::RunState {
                rewind: vec![(1.0, 0), (2.0, 2)],
                ..Default::default()
            },
        )
        .unwrap();
        for (ts, text) in [(1.0, "one"), (2.0, "two")] {
            append_journal(
                &files,
                &JournalEvent::User {
                    text: text.into(),
                    images: vec![],
                    audio: vec![],
                    queued: false,
                    ts,
                },
            )
            .unwrap();
        }
        truncate_conversation(&files, 1).unwrap();
        assert_eq!(transcript::load(&files.transcript()).unwrap(), edited);
        assert_eq!(read_journal(&files).len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn steer_in_a_batch_is_kept_before_the_next_numbered_user_message() {
        let (dir, files) = session();
        let doc = TranscriptDocument::new(vec![
            user_message("first", &[]),
            user_message("steer", &[]),
            assistant_message("done"),
            user_message("second", &[]),
        ]);
        transcript::save(&files.transcript(), &doc).unwrap();
        let events = [
            JournalEvent::User {
                text: "first".into(),
                images: vec![],
                audio: vec![],
                queued: false,
                ts: 1.0,
            },
            JournalEvent::Steer {
                text: "steer".into(),
                images: vec![],
                audio: vec![],
                files: vec![],
                ts: 2.0,
            },
            JournalEvent::Assistant {
                text: "done".into(),
                ts: 3.0,
            },
            JournalEvent::User {
                text: "second".into(),
                images: vec![],
                audio: vec![],
                queued: false,
                ts: 4.0,
            },
        ];
        barehand_core::journal::Journal::open(&files.journal())
            .unwrap()
            .append_batch(&events)
            .unwrap();
        let before = std::fs::read(files.journal()).unwrap();
        assert!(
            rewind_checked(&files, 1, Some(("second", 99.0)), || panic!(
                "stale selection must not restore files"
            ))
            .is_err()
        );
        assert!(rewind_checked(&files, 1, Some(("second", 4.0)), || Err("blocked".into())).is_err());
        assert_eq!(std::fs::read(files.journal()).unwrap(), before);
        assert_eq!(transcript::load(&files.transcript()).unwrap(), doc);
        rewind_checked(&files, 1, Some(("second", 4.0)), || Ok(())).unwrap();
        assert_eq!(read_journal(&files), &events[..3]);
        assert_eq!(transcript::load(&files.transcript()).unwrap().items, &doc.items[..3]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_locked_journal_or_concurrent_transcript_edit_cannot_leave_a_half_rewind() {
        use std::os::windows::fs::OpenOptionsExt;
        let (dir, files) = session();
        let original = b"[ {\"type\":\"message\", \"role\":\"user\",\"content\":\"first\"} ]\n";
        std::fs::write(files.transcript(), original).unwrap();
        append_journal(
            &files,
            &JournalEvent::User {
                text: "first".into(),
                images: vec![],
                audio: vec![],
                queued: false,
                ts: 1.0,
            },
        )
        .unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(files.journal())
            .unwrap();
        assert!(truncate_conversation(&files, 0).is_err());
        assert_eq!(std::fs::read(files.transcript()).unwrap(), original);
        assert_eq!(read_journal(&files).len(), 1);
        drop(lock);
        let bytes = std::fs::read(files.journal()).unwrap();
        assert!(
            rewind_checked(&files, 0, None, || {
                atomic_write(&files.journal(), &bytes).unwrap();
                Ok(())
            })
            .is_err()
        );
        assert_eq!(std::fs::read(files.transcript()).unwrap(), original);
        assert!(
            rewind_checked(&files, 0, None, || {
                atomic_write(&files.transcript(), b"[]").unwrap();
                Ok(())
            })
            .is_err()
        );
        assert_eq!(std::fs::read(files.transcript()).unwrap(), b"[]");
        assert_eq!(read_journal(&files).len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_missing_user_message_changes_nothing() {
        let (dir, files) = session();
        transcript::save(
            &files.transcript(),
            &TranscriptDocument::new(vec![system_message("p"), user_message("only", &[])]),
        )
        .unwrap();
        assert!(truncate_conversation(&files, 4).is_err());
        assert!(truncate_conversation(&files, 0).is_err());
        assert_eq!(transcript::load(&files.transcript()).unwrap().items.len(), 2);
        assert_eq!(read_journal(&files).len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_turn_checkpoint_is_previewed_restored_and_dropped() {
        let (dir, files) = session();
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("note.txt"), "one\n").unwrap();
        let git = Git::discover().unwrap();
        let mut store = Store::with_layout(Layout::for_session(&files.dir, &work), &work, git);
        store.prepare().unwrap();
        store.load().unwrap();
        store.commit_workdir(0, "edit note").unwrap();
        std::fs::write(work.join("note.txt"), "two\n").unwrap();
        store.finish_turn(0).unwrap();
        let at = store.manifest().entry(0).unwrap().at;
        let preview = preview_message(&files.dir, &work, at + 1.0).unwrap().unwrap();
        assert_eq!(preview.turn, 0);
        let user_ts = at - 1.0;
        store.manifest_mut().entries[0]
            .extra
            .insert("user_time".into(), user_ts.into());
        assert_eq!(turn_for_ts(&store, user_ts), Some(0), "first-turn commit landed late");
        assert_eq!(
            turn_for_ts(&store, at + 20.0),
            None,
            "a failed later turn has no checkpoint"
        );
        let old_end = store.manifest_mut().entries[0].end.take();
        store.save().unwrap();
        assert!(
            restore_files(&files.dir, &work, 0, &preview.review)
                .unwrap_err()
                .contains("checkpoint changed")
        );
        store.manifest_mut().entries[0].end = old_end;
        store.save().unwrap();
        assert_eq!(std::fs::read_to_string(work.join("note.txt")).unwrap(), "two\n");
        assert!(
            preview
                .files
                .iter()
                .any(|file| file.path == "note.txt" && file.status == 'M')
        );
        use std::os::windows::fs::OpenOptionsExt;
        let doc = TranscriptDocument::new(vec![user_message("edit note", &[])]);
        transcript::save(&files.transcript(), &doc).unwrap();
        append_journal(
            &files,
            &JournalEvent::User {
                text: "edit note".into(),
                images: vec![],
                audio: vec![],
                queued: false,
                ts: user_ts,
            },
        )
        .unwrap();
        let plan = FilePlan {
            turn: 0,
            review: preview.review,
        };
        let rewind = || apply(&files, &work, 0, "edit note", user_ts, Some(&plan));
        let accepted = files.accepted_transcript();
        transcript::save(&accepted, &doc).unwrap();
        std::fs::copy(files.transcript(), files.last_good_transcript()).unwrap();
        for path in [files.journal(), files.transcript(), accepted.clone()] {
            let _lock = std::fs::OpenOptions::new().read(true).share_mode(1).open(path).unwrap();
            assert!(rewind().is_err());
            assert_eq!(std::fs::read_to_string(work.join("note.txt")).unwrap(), "two\n");
            assert_eq!(read_journal(&files).len(), 1);
            assert_eq!(transcript::load(&files.transcript()).unwrap(), doc);
        }
        assert!(rewind().unwrap().is_none());
        assert!(read_journal(&files).is_empty());
        assert!(transcript::load(&accepted).unwrap().items.is_empty());
        std::fs::write(files.transcript(), b"in-place edit").unwrap();
        assert!(
            transcript::load(&files.last_good_transcript())
                .unwrap()
                .items
                .is_empty()
        );
        assert_eq!(std::fs::read_to_string(work.join("note.txt")).unwrap(), "one\n");
        let mut store = open_store_with(Layout::for_session(&files.dir, &work), &work).unwrap();
        store.load().unwrap();
        assert!(store.manifest().entries.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn confirmation_overwrites_only_reviewed_conflicts_and_preserves_a_clean_merge() {
        let (dir, files) = session();
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let base = work.join("base.txt");
        std::fs::write(&base, "one\n2\n3\n4\n5\n6\n7\n").unwrap();
        let git = Git::discover().unwrap();
        let mut store = Store::with_layout(Layout::for_session(&files.dir, &work), &work, git);
        store.prepare().unwrap();
        store.load().unwrap();
        store.commit_workdir(0, "add file").unwrap();
        std::fs::write(&base, "agent\n2\n3\n4\n5\n6\n7\n").unwrap();
        std::fs::write(work.join("created.txt"), "agent\n").unwrap();
        store.finish_turn(0).unwrap();
        let user_ts = store.manifest().entry(0).unwrap().at - 1.0;
        store.manifest_mut().entries[0]
            .extra
            .insert("user_time".into(), user_ts.into());
        store.save().unwrap();
        let with_edits = "agent\n2\n3\n4\n5\n6\nmine\n";
        std::fs::write(&base, with_edits).unwrap();
        std::fs::write(work.join("created.txt"), "mine\n").unwrap();

        let preview = preview_message(&files.dir, &work, user_ts).unwrap().unwrap();
        assert_eq!(preview.conflicts, 1);
        assert_eq!(preview.annotated, 2);
        assert_eq!(preview.files[0].path, "created.txt");
        assert_eq!(preview.files[1].path, "base.txt");

        let doc = TranscriptDocument::new(vec![user_message("add file", &[])]);
        transcript::save(&files.transcript(), &doc).unwrap();
        append_journal(
            &files,
            &JournalEvent::User {
                text: "add file".into(),
                images: vec![],
                audio: vec![],
                queued: false,
                ts: user_ts,
            },
        )
        .unwrap();
        let plan = FilePlan {
            turn: preview.turn,
            review: preview.review,
        };
        let rewind = || apply(&files, &work, 0, "add file", user_ts, Some(&plan));
        for (file, previous, newer) in [
            ("created.txt", "mine\n", "yours\n"),
            ("base.txt", with_edits, "overlap\n"),
        ] {
            std::fs::write(work.join(file), newer).unwrap();
            assert!(rewind().unwrap_err().contains("changed since"));
            assert_eq!(std::fs::read_to_string(work.join(file)).unwrap(), newer);
            assert!(work.join("created.txt").exists());
            assert_eq!(read_journal(&files).len(), 1);
            assert_eq!(transcript::load(&files.transcript()).unwrap(), doc);
            std::fs::write(work.join(file), previous).unwrap();
        }
        std::fs::write(work.join("unrelated.txt"), "outside the turn").unwrap();
        assert_eq!(rewind().unwrap(), None);
        assert!(
            !work.join("created.txt").exists(),
            "confirmed deletion of the turn-added file"
        );
        assert_eq!(std::fs::read_to_string(&base).unwrap(), "one\n2\n3\n4\n5\n6\nmine\n");
        assert_eq!(
            std::fs::read_to_string(work.join("unrelated.txt")).unwrap(),
            "outside the turn"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
