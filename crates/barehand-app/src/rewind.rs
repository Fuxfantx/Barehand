//! Conversation rewind: truncate the journal and transcript at one user message and optionally
//! restore the file checkpoint from the turn that message started.

use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::OnceLock;

use barehand_core::paths::atomic_write;
use barehand_core::session::{JournalEvent, SessionFiles};
use barehand_core::transcript;
use barehand_snapshot::{Git, Layout, Policy, SnapshotId, Store, patch, preview, restore};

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

/// One file in the turn that a rewind would revert.
#[derive(Clone, Debug)]
pub(crate) struct FileLine {
    pub path: String,
    pub status: char,
    pub added: u64,
    pub deleted: u64,
    pub binary: bool,
}

/// What the rewind dialog shows for the selected user message before anything is changed.
#[derive(Clone, Debug)]
pub(crate) struct RewindPreview {
    pub turn: u32,
    pub boundary: (SnapshotId, SnapshotId),
    pub files: Vec<FileLine>,
    pub conflicts: usize,
}

/// A retry has no file plan. A confirmed rewind can opt out of restoring the working tree
/// while still retiring the checkpoints for the messages that are about to disappear.
pub(crate) struct FilePlan {
    pub turn: Option<u32>,
    pub boundary: Option<(SnapshotId, SnapshotId)>,
    pub restore: bool,
    pub force: bool,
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
    rewind_checked(files, index, Some((text, ts)), || {
        if let Some(plan) = plan
            && plan.restore
        {
            let turn = plan.turn.ok_or("No checkpoint selected.")?;
            let boundary = plan.boundary.as_ref().ok_or("The checkpoint preview is missing.")?;
            restore_files(&files.dir, work, turn, boundary, plan.force)?;
        }
        Ok(())
    })?;
    Ok(plan
        .and_then(|plan| plan.turn)
        .and_then(|turn| truncate_checkpoints(&files.dir, work, turn).err()))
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

/// Describe the files the selected message's turn changed and what a merge would decide.
pub(crate) fn preview_message(session_dir: &Path, work_dir: &Path, ts: f64) -> Result<Option<RewindPreview>, String> {
    let layout = Layout::for_session(session_dir, work_dir);
    let repo = layout.repo_dir.clone();
    barehand_snapshot::with_repo_io(&repo, || {
        let mut store = open_store_with(layout, work_dir)?;
        let Some(turn) = turn_for_ts(&store, ts) else {
            return Ok(None);
        };
        let Some(entry) = store.manifest().entry(turn) else {
            return Ok(None);
        };
        let Some(end) = entry.end.as_ref() else { return Ok(None) };
        let boundary = (entry.commit.clone(), end.clone());
        let files = patch::diff(&store, &entry.commit, end)
            .map_err(|error| error.to_string())?
            .files
            .into_iter()
            .map(|file| FileLine {
                path: file.path,
                status: file.status,
                added: file.added,
                deleted: file.deleted,
                binary: file.binary,
            })
            .collect();
        let plan = preview(&mut store, turn, Policy::Merge).map_err(|error| error.to_string())?;
        if !plan.applied() {
            return Err(plan.summary());
        }
        Ok(Some(RewindPreview {
            turn,
            boundary,
            files,
            conflicts: plan.conflicts().len(),
        }))
    })
}

/// Preserve every complete prefix line verbatim, including future fields. Only the one
/// batch straddling the cut needs re-encoding. Steer is a user message in the transcript
/// but not a numbered user bubble in the journal.
fn journal_prefix(reader: impl BufRead, index: u32) -> Result<(Vec<u8>, usize, String, f64), String> {
    let mut kept = Vec::new();
    let mut users = 0u32;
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
            return Ok((kept, transcript_index, text, ts));
        }
    }
}

/// Validate both histories *before* applying the optional file restore. Keep the journal
/// protected against concurrent appends, and roll back a failed second replace byte-for-byte.
pub(crate) fn rewind_checked(
    files: &SessionFiles,
    user_index: u32,
    expected: Option<(&str, f64)>,
    before_commit: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ};
    let journal = files.journal();
    let transcript_path = files.transcript();
    let guarded = |path: &Path| {
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode((FILE_SHARE_READ | FILE_SHARE_DELETE).0)
            .open(path)
            .map_err(|e| e.to_string())
    };
    let journal_guard = guarded(&journal)?;
    let transcript_guard = guarded(&transcript_path)?;
    let (kept, ordinal, text, ts) = journal_prefix(BufReader::new(&journal_guard), user_index)?;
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
    let actual = transcript::text_of(item);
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
    before_commit()?;
    if std::fs::read(&transcript_path).map_err(|e| e.to_string())? != original.as_bytes() {
        return Err("The transcript was edited while preparing the rewind.".into());
    }
    atomic_write(&transcript_path, replacement.as_bytes()).map_err(|e| e.to_string())?;
    if let Err(error) = atomic_write(&journal, &kept) {
        if std::fs::read(&transcript_path).is_ok_and(|saved| saved == replacement.as_bytes()) {
            atomic_write(&transcript_path, original.as_bytes())
                .map_err(|undo| format!("{error}; transcript rollback failed: {undo}"))?;
        }
        return Err(error.to_string());
    }
    barehand_agent::note_rewind_transcript(files, &removed);
    Ok(())
}

#[cfg(test)]
pub(crate) fn truncate_conversation(files: &SessionFiles, user_index: u32) -> Result<(), String> {
    rewind_checked(files, user_index, None, || Ok(()))
}

/// Remove the checkpoints from `turn` onward; the git objects stay in the private repository.
pub(crate) fn truncate_checkpoints(session_dir: &Path, work_dir: &Path, turn: u32) -> Result<(), String> {
    let layout = Layout::for_session(session_dir, work_dir);
    let repo = layout.repo_dir.clone();
    barehand_snapshot::with_repo_io(&repo, || {
        let mut store = open_store_with(layout, work_dir)?;
        store.manifest_mut().entries.retain(|entry| entry.turn < turn);
        store.save().map_err(|error| error.to_string())
    })
}

/// Restore the selected turn's before-checkpoint. `force` overwrites a conflicting hand edit;
/// otherwise the safe three-way merge leaves markers or refuses.
pub(crate) fn restore_files(
    session_dir: &Path,
    work_dir: &Path,
    turn: u32,
    boundary: &(SnapshotId, SnapshotId),
    force: bool,
) -> Result<(), String> {
    let layout = Layout::for_session(session_dir, work_dir);
    let repo = layout.repo_dir.clone();
    barehand_snapshot::with_repo_io(&repo, || {
        let mut store = open_store_with(layout, work_dir)?;
        if !store
            .manifest()
            .entry(turn)
            .is_some_and(|entry| entry.commit == boundary.0 && entry.end.as_ref() == Some(&boundary.1))
        {
            return Err("The checkpoint changed. Review the files again.".into());
        }
        let result = restore(&mut store, turn, if force { Policy::Force } else { Policy::Merge })
            .map_err(|error| error.to_string())?;
        if !result.applied() {
            return Err(result.summary());
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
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
        truncate_conversation(&files, 1).unwrap();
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
        let wrong = (preview.boundary.1.clone(), preview.boundary.0.clone());
        assert!(restore_files(&files.dir, &work, 0, &wrong, false).is_err());
        assert_eq!(std::fs::read_to_string(work.join("note.txt")).unwrap(), "two\n");
        assert!(
            preview
                .files
                .iter()
                .any(|file| file.path == "note.txt" && file.status == 'M')
        );
        restore_files(&files.dir, &work, 0, &preview.boundary, false).unwrap();
        assert_eq!(std::fs::read_to_string(work.join("note.txt")).unwrap(), "one\n");
        truncate_checkpoints(&files.dir, &work, 0).unwrap();
        let mut store = open_store_with(Layout::for_session(&files.dir, &work), &work).unwrap();
        store.load().unwrap();
        assert!(store.manifest().entries.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
