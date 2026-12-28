//! Conversation rewind: truncate the journal and transcript at one user message and optionally
//! restore the file checkpoint from the turn that message started.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::OnceLock;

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
    pub conflicts: usize,
    /// Per-path effect on hand edits, for the paths the plan keeps or overwrites.
    pub notes: BTreeMap<String, FileNote>,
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
        let files = patch::file_changes(&store, &entry.commit, end).map_err(|error| error.to_string())?;
        if files.is_empty() {
            return Ok(None);
        }
        let (plan, review) = review_rewind(&store, turn).map_err(|error| error.to_string())?;
        let merged = plan.changes().iter().filter(|c| c.how == How::Merged).map(|c| &c.path);
        let mut notes: BTreeMap<_, _> = plan
            .kept()
            .iter()
            .chain(merged)
            .map(|p| (p.clone(), FileNote::Kept))
            .collect();
        // A conflict may also be in `kept` or `merged`. Only these paths are overwritten on confirm.
        for conflict in plan.conflicts() {
            notes.insert(conflict.path.clone(), FileNote::Conflict);
        }
        if files
            .iter()
            .filter(|f| notes.get(&f.path) == Some(&FileNote::Conflict))
            .count()
            != plan.conflicts().len()
        {
            return Err("Cannot show every conflicting file. Review the latest changes and try again.".into());
        }
        Ok(Some(RewindPreview {
            turn,
            review,
            files,
            conflicts: plan.conflicts().len(),
            notes,
        }))
    })
}

/// Preserve every complete prefix line verbatim, including future fields. Only the one
/// batch straddling the cut needs re-encoding. Steer is a user message in the transcript
/// but not a numbered user bubble in the journal.
fn journal_prefix(reader: impl BufRead, index: u32) -> Result<(Vec<u8>, usize, usize, String, f64), String> {
    let mut kept = Vec::new();
    let mut users = 0u32;
    let mut replies = 0;
    let mut transcript_index = 0usize;
    let mut reader = reader;
    loop {
        let start = kept.len();
        if reader.read_until(b'\n', &mut kept).map_err(|error| error.to_string())? == 0 {
            return Err("That message is no longer in the journal.".into());
        }
        let mut position = 0usize;
        let mut selected = None;
        barehand_core::journal::visit_line(&kept[start..], &mut |event| {
            match event {
                JournalEvent::User { text, ts, .. } if users == index => {
                    selected = Some((text, ts));
                    return false;
                }
                JournalEvent::User { .. } => {
                    users += 1;
                    transcript_index += 1;
                }
                JournalEvent::Steer { .. } => transcript_index += 1,
                JournalEvent::Assistant { text, .. } if !text.trim().is_empty() => replies += 1,
                _ => {}
            }
            position += 1;
            true
        });
        if let Some((text, ts)) = selected {
            if position == 0 {
                kept.truncate(start);
            } else {
                let mut batch: Vec<serde_json::Value> =
                    serde_json::from_slice(&kept[start..]).map_err(|e| e.to_string())?;
                batch.truncate(position);
                kept.truncate(start);
                serde_json::to_writer(&mut kept, &batch).map_err(|e| e.to_string())?;
                kept.push(b'\n');
            }
            return Ok((kept, transcript_index, replies, text, ts));
        }
    }
}

/// Refuse outstanding writers and handles that disallow replacement *before* modifying
/// working files. Both the data and permission checks must precede the optional restore.
fn guard_history(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{DELETE, FILE_GENERIC_READ, FILE_SHARE_DELETE, FILE_SHARE_READ};
    let file = std::fs::OpenOptions::new()
        .access_mode((FILE_GENERIC_READ | DELETE).0)
        .share_mode((FILE_SHARE_READ | FILE_SHARE_DELETE).0)
        .open(path)?;
    if file.metadata()?.permissions().readonly() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "History is read-only",
        ));
    }
    Ok(file)
}

fn still_current(path: &Path, guarded: &std::fs::File) -> std::io::Result<bool> {
    let current = std::fs::File::open(path)?;
    Ok(barehand_agent::file_identity(&current)? == barehand_agent::file_identity(guarded)?)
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
    let (kept, ordinal, replies, text, ts) = journal_prefix(BufReader::new(&journal_guard), user_index)?;
    if expected.is_some_and(|(visible, stamp)| visible != text || stamp != ts) {
        return Err("The selected message changed. Reopen the conversation before rewinding.".into());
    }
    let original = std::io::read_to_string(&transcript_guard).map_err(|e| e.to_string())?;
    let mut doc = transcript::parse_str(&original).map_err(|e| e.to_string())?;
    let (cut, item) = doc
        .items
        .iter()
        .enumerate()
        .filter(|(_, item)| transcript::is_message(item, "user"))
        .nth(ordinal)
        .ok_or("That message is no longer in the transcript.")?;
    let actual = transcript::message_text(item);
    if actual != text
        && !(ordinal == 0
            && actual.starts_with("<context>")
            && actual.split_once("</context>").is_some_and(|(_, tail)| {
                tail.trim_start_matches(['\r', '\n']) == text.trim_start_matches(['\r', '\n'])
            }))
    {
        return Err("The transcript no longer matches this journal message; nothing was rewound.".into());
    }
    let removed = doc.items.split_off(cut);
    let replacement = transcript::encode(&doc);
    let recovery = barehand_agent::RewindRecovery::new(files);
    let last_good = files.last_good_transcript();
    let mut sidecars = Vec::new();
    for path in recovery.paths().into_iter().chain([last_good.as_path()]) {
        match guard_history(path) {
            Ok(file) => sidecars.push((path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("{}: {error}", path.display())),
        }
    }
    std::fs::create_dir_all(files.state()).map_err(|e| e.to_string())?;
    let recovery_writes = recovery
        .stage(ordinal, &removed, replacement.as_bytes())
        .map_err(|e| e.to_string())?;
    drop(removed);
    drop(doc);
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
    if !barehand_core::session::checkpoint_saved_transcript(files)
        && let Err(error) = atomic_replace(&last_good, replacement.as_bytes())
    {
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
        let dir = std::env::temp_dir().join(format!(
            "barehand-rewind-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (dir.clone(), SessionFiles::new(dir))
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
        let accepted = files.state().join("transcript.accepted.json");
        transcript::save(&accepted, &doc).unwrap();
        assert!(barehand_core::session::checkpoint_saved_transcript(&files));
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
        assert_eq!(preview.notes.get("created.txt"), Some(&FileNote::Conflict));
        assert_eq!(preview.notes.get("base.txt"), Some(&FileNote::Kept));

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
