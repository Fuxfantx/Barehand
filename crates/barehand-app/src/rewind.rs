//! Conversation rewind: truncate the journal and transcript at one user message and optionally
//! restore the file checkpoint from the turn that message started.

use std::path::Path;
use std::sync::OnceLock;

use barehand_core::paths::atomic_write;
use barehand_core::session::{JournalEvent, SessionFiles, read_journal};
use barehand_core::transcript;
use barehand_snapshot::{Git, Layout, Policy, Restore, Store, patch, preview, restore};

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
    pub files: Vec<FileLine>,
    pub conflicts: usize,
}

/// Find the turn whose before-checkpoint was taken at or before the selected user message.
fn turn_for_ts(store: &Store, ts: f64) -> Option<u32> {
    store
        .manifest()
        .entries
        .iter()
        .filter(|entry| entry.at <= ts)
        .max_by(|a, b| {
            a.at
                .partial_cmp(&b.at)
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|entry| entry.turn)
}

/// Describe the files the selected message's turn changed and what a merge would decide.
pub(crate) fn preview_message(
    session_dir: &Path,
    work_dir: &Path,
    ts: f64,
) -> Result<Option<RewindPreview>, String> {
    let layout = Layout::for_session(session_dir, work_dir);
    let repo = layout.repo_dir.clone();
    barehand_snapshot::with_repo_io(&repo, || {
        let mut store = open_store_with(layout, work_dir)?;
        let Some(turn) = turn_for_ts(&store, ts) else {
            return Ok(None);
        };
        let Some(entry) = store.manifest().entry(turn).cloned() else {
            return Ok(None);
        };
        let files = match entry.end {
            Some(end) => patch::diff(&store, &entry.commit, &end)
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
                .collect(),
            None => Vec::new(),
        };
        let plan = preview(&mut store, turn, Policy::Merge).map_err(|error| error.to_string())?;
        Ok(Some(RewindPreview {
            turn,
            files,
            conflicts: plan.conflicts().len(),
        }))
    })
}

/// Truncate only when both histories actually contain the selected user message.
pub(crate) fn truncate_conversation(
    files: &SessionFiles,
    user_index: u32,
) -> Result<(), String> {
    let mut doc = transcript::load(&files.transcript()).map_err(|error| error.to_string())?;
    let mut seen = 0u32;
    let mut cut = None;
    for (index, item) in doc.items.iter().enumerate() {
        if transcript::is_message(item, "user") {
            if seen == user_index {
                cut = Some(index);
                break;
            }
            seen = seen.saturating_add(1);
        }
    }
    let Some(cut) = cut else {
        return Err("That message is no longer in the transcript.".to_owned());
    };
    let mut kept = read_journal(files);
    let journal_cut = kept
        .iter()
        .enumerate()
        .filter(|(_, event)| matches!(event, JournalEvent::User { .. }))
        .nth(user_index as usize)
        .map(|(index, _)| index)
        .ok_or_else(|| "That message is no longer in the journal.".to_owned())?;
    kept.truncate(journal_cut);
    doc.items.truncate(cut);
    transcript::save(&files.transcript(), &doc).map_err(|error| error.to_string())?;
    let mut text = String::new();
    for event in &kept {
        text.push_str(
            &serde_json::to_string(event).map_err(|error| error.to_string())?,
        );
        text.push('\n');
    }
    atomic_write(&files.journal(), text.as_bytes()).map_err(|error| error.to_string())?;
    Ok(())
}

/// Remove the checkpoints from `turn` onward; the git objects stay in the private repository.
pub(crate) fn truncate_checkpoints(
    session_dir: &Path,
    work_dir: &Path,
    turn: u32,
) -> Result<(), String> {
    let layout = Layout::for_session(session_dir, work_dir);
    let repo = layout.repo_dir.clone();
    barehand_snapshot::with_repo_io(&repo, || {
        let mut store = open_store_with(layout, work_dir)?;
        store
            .manifest_mut()
            .entries
            .retain(|entry| entry.turn < turn);
        store.save().map_err(|error| error.to_string())
    })
}

/// Restore the selected turn's before-checkpoint. `force` overwrites a conflicting hand edit;
/// otherwise the safe three-way merge leaves markers or refuses.
pub(crate) fn restore_files(
    session_dir: &Path,
    work_dir: &Path,
    turn: u32,
    force: bool,
) -> Result<Restore, String> {
    let layout = Layout::for_session(session_dir, work_dir);
    let repo = layout.repo_dir.clone();
    barehand_snapshot::with_repo_io(&repo, || {
        let mut store = open_store_with(layout, work_dir)?;
        restore(
            &mut store,
            turn,
            if force { Policy::Force } else { Policy::Merge },
        )
        .map_err(|error| error.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use barehand_core::session::append_journal;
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
        assert!(
            preview
                .files
                .iter()
                .any(|file| file.path == "note.txt" && file.status == 'M')
        );
        restore_files(&files.dir, &work, 0, false).unwrap();
        assert_eq!(
            std::fs::read_to_string(work.join("note.txt")).unwrap(),
            "one\n"
        );
        truncate_checkpoints(&files.dir, &work, 0).unwrap();
        let mut store =
            open_store_with(Layout::for_session(&files.dir, &work), &work).unwrap();
        store.load().unwrap();
        assert!(store.manifest().entries.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
