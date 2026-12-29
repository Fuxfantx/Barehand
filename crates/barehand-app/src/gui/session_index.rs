//! Concurrent startup scan. The window can already show and edit the last conversation.

use std::collections::{HashMap, HashSet};

use barehand_core::session::{SessionMeta, SessionStore};
use egui::Context;

use crate::gui::background::Worker;

pub(super) struct InitialIndex {
    pub job: Worker<Vec<SessionMeta>>,
    pub removed: HashSet<String>,
    pub detached: HashSet<String>,
}

impl InitialIndex {
    pub fn start(ctx: &Context, store: &SessionStore) -> (Vec<SessionMeta>, Option<Self>) {
        let reader = store.clone();
        let job = Worker::spawn(ctx, "barehand-session-index", move |cancel, tx| {
            let mut rows = Vec::new();
            reader.visit_metadata(Some(cancel), |meta| {
                if !meta.archived {
                    rows.push(meta);
                }
            });
            if !cancel.is_cancelled() {
                rows.sort_unstable_by(SessionMeta::list_order);
                let _ = tx.send(rows);
            }
        });
        match job {
            Ok(job) => (
                Vec::new(),
                Some(Self {
                    job,
                    removed: HashSet::new(),
                    detached: HashSet::new(),
                }),
            ),
            Err(_) => {
                let mut rows = store.list();
                rows.retain(|meta| !meta.archived);
                (rows, None)
            }
        }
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

/// Only derived fields can be deferred. A manual rename, pin or model switch may already be
/// on disk when the writer wakes, so never queue a complete `SessionMeta` here.
#[derive(Default)]
pub(super) struct DerivedMeta {
    pub updated: Option<f64>,
    pub asked: Option<f64>,
    pub title: Option<(String, String)>,
}

pub(super) fn save_derived(store: &SessionStore, edits: HashMap<String, DerivedMeta>) -> std::io::Result<()> {
    let mut result = Ok(());
    for (id, edit) in edits {
        match store.update_meta(&id, |meta| {
            let mut changed = edit
                .title
                .as_ref()
                .is_some_and(|(expected, title)| super::titles::apply(meta, expected, title));
            if let Some(asked) = edit.asked
                && meta.asked.is_none_or(|previous| previous < asked)
            {
                meta.asked = Some(asked);
                changed = true;
            }
            if let Some(updated) = edit.updated
                && updated > meta.updated
            {
                meta.touch(updated);
                changed = true;
            }
            changed
        }) {
            Ok(_) => {}
            // A late update cannot re-create a conversation now in Trash.
            Err(barehand_core::Error::Io { source, .. }) if source.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => result = Err(std::io::Error::other(error)),
        }
    }
    result
}
