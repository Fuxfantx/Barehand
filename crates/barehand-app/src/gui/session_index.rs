//! Concurrent startup scan. The window can already show and edit the last conversation.

use std::collections::{HashMap, HashSet};

use barehand_core::session::{SessionMeta, SessionStore};
use egui::Context;

use crate::gui::background::Worker;

pub(super) struct InitialIndex {
    pub job: Worker<barehand_core::Result<Vec<SessionMeta>>>,
    pub removed: HashSet<String>,
    pub detached: HashSet<String>,
}

impl InitialIndex {
    pub fn start(ctx: &Context, store: &SessionStore) -> std::io::Result<Self> {
        let reader = store.clone();
        let job = Worker::read(ctx, "barehand-session-index", move |cancel| {
            let mut rows = reader.list_cancellable(cancel)?;
            rows.retain(|meta| !meta.archived);
            Ok(rows)
        })?;
        Ok(Self {
            job,
            removed: HashSet::new(),
            detached: HashSet::new(),
        })
    }

    pub fn merge(&self, live: &mut Vec<SessionMeta>, mut scanned: Vec<SessionMeta>) {
        // Local edits win regardless of whether the reader saw an older or newer
        // version. Already archived/deleted ids must not reappear from the scan.
        if !self.removed.is_empty() {
            scanned.retain(|meta| !self.removed.contains(&meta.id));
        }
        if !self.detached.is_empty() {
            for meta in &mut scanned {
                if meta
                    .project
                    .as_ref()
                    .is_some_and(|project| self.detached.contains(project))
                {
                    meta.project = None;
                }
            }
        }
        if live.len() <= 1 {
            if let Some(meta) = live.pop() {
                update_session_index(&mut scanned, meta);
            }
        } else {
            let updated: HashSet<_> = live.iter().map(|meta| meta.id.as_str()).collect();
            scanned.retain(|meta| !updated.contains(meta.id.as_str()));
            scanned.append(live);
            scanned.sort_unstable_by(SessionMeta::list_order);
        }
        *live = scanned;
    }
}

pub(super) fn update_session_index(sessions: &mut Vec<SessionMeta>, meta: SessionMeta) {
    if let Some(index) = sessions.iter().position(|item| item.id == meta.id) {
        if !meta.archived && sessions[index].list_order(&meta).is_eq() {
            sessions[index] = meta;
            return;
        }
        sessions.remove(index);
    }
    if !meta.archived {
        let at = sessions.partition_point(|item| item.list_order(&meta).is_lt());
        sessions.insert(at, meta);
    }
}

/// User and worker fields share a single coalescing queue, never a stale complete row.
#[derive(Default, Clone)]
pub(super) struct MetaEdit {
    pub updated: Option<f64>,
    pub asked: Option<f64>,
    pub title: Option<Title>,
    pub pinned: Option<bool>,
}

#[derive(Clone)]
pub(super) enum Title {
    Manual(String),
    Automatic { expected: String, title: String },
}

impl MetaEdit {
    pub fn apply(&self, meta: &mut SessionMeta) -> bool {
        let mut changed = match &self.title {
            Some(Title::Manual(title)) => meta.rename(title, self.updated.unwrap_or(meta.updated)),
            Some(Title::Automatic { expected, title }) => super::titles::apply(meta, expected, title),
            None => false,
        };
        if let Some(pinned) = self.pinned
            && pinned != meta.pinned
        {
            meta.pinned = pinned;
            changed = true;
        }
        if let Some(asked) = self.asked
            && meta.asked.is_none_or(|previous| previous < asked)
        {
            meta.asked = Some(asked);
            changed = true;
        }
        if let Some(updated) = self.updated
            && updated > meta.updated
        {
            meta.touch(updated);
            changed = true;
        }
        changed
    }

    pub(super) fn generated(&mut self, expected: String, title: String) {
        match &mut self.title {
            Some(Title::Manual(_)) => {}
            Some(Title::Automatic { title: current, .. }) => *current = title,
            None => self.title = Some(Title::Automatic { expected, title }),
        }
    }

    fn merge_older(&mut self, older: Self) {
        // Collapse A→B and B→C into A→C, including when a failed write rejoins the queue.
        match (&mut self.title, older.title) {
            (None, title) => self.title = title,
            (Some(Title::Automatic { expected, .. }), Some(Title::Automatic { expected: first, .. })) => {
                *expected = first
            }
            (Some(Title::Automatic { .. }), manual @ Some(Title::Manual(_))) => self.title = manual,
            _ => {}
        }
        self.pinned = self.pinned.or(older.pinned);
        for (later, earlier) in [(&mut self.updated, older.updated), (&mut self.asked, older.asked)] {
            if earlier > *later {
                *later = earlier;
            }
        }
    }
}

pub(super) type MetaEdits = HashMap<String, MetaEdit>;

pub(super) fn merge_older(latest: &mut MetaEdits, older: MetaEdits) {
    if latest.is_empty() {
        *latest = older;
    } else {
        for (id, edit) in older {
            latest.entry(id).or_default().merge_older(edit);
        }
    }
}

/// Remove only confirmed edits. Failed rows can be retried without replaying a
/// different session's already-acknowledged rename over a later external change.
pub(super) fn save_edits(store: &SessionStore, edits: &mut MetaEdits) -> std::io::Result<()> {
    let mut result = Ok(());
    edits.retain(|id, edit| match store.update_meta(id, |meta| edit.apply(meta)) {
        Ok(_) => false,
        Err(barehand_core::Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            result = Err(std::io::Error::other(error));
            true
        }
    });
    result
}
