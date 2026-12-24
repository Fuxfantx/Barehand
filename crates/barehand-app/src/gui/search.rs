//! Shared, debounced history search. One in-flight disk reader per surface, even while typing.

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use barehand_core::{
    CancelToken,
    config::Project,
    session::{SessionMeta, SessionStore},
};
use egui::Context;

const DEBOUNCE: Duration = Duration::from_millis(150);

pub(super) struct ContentHit {
    pub session_id: String,
    pub line: String,
}

pub(super) struct SearchResult {
    pub sessions: Vec<SessionMeta>,
    pub projects: Vec<Project>,
    pub hits: Vec<ContentHit>,
}

struct SearchKey {
    query: String,
    projects: Vec<Project>,
}

struct SearchJob {
    cancel: CancelToken,
    result: Receiver<SearchResult>,
}

impl Drop for SearchJob {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Default)]
pub(super) struct HistorySearch {
    key: Option<SearchKey>,
    due: Option<Instant>,
    job: Option<SearchJob>,
    pub result: Option<SearchResult>,
    pub error: Option<String>,
}

impl HistorySearch {
    /// Invalidate on close or metadata changes. Keep the cancelled job until it exits;
    /// replacing its receiver immediately would allow rapid input to accumulate disk readers.
    pub fn invalidate(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.cancel();
            if !matches!(job.result.try_recv(), Err(TryRecvError::Empty)) {
                self.job = None;
            }
        }
        self.key = None;
        self.due = None;
        self.result = None;
        self.error = None;
    }

    pub fn pending(&self) -> bool {
        self.due.is_some() || self.job.is_some()
    }

    /// Returns true only when a current result is published. Matching keys reuse the snapshot
    /// without filesystem work, including an empty-query catalogue for archived counts.
    pub fn update(&mut self, ctx: &Context, store: &SessionStore, query: &str, projects: &[Project]) -> bool {
        let query = query.trim().to_lowercase();
        if !self
            .key
            .as_ref()
            .is_some_and(|key| key.query == query && key.projects == projects)
        {
            self.invalidate();
            self.due = Some(Instant::now() + if query.is_empty() { Duration::ZERO } else { DEBOUNCE });
            self.key = Some(SearchKey {
                query,
                projects: projects.to_vec(),
            });
        }
        if let Some(job) = &self.job {
            match job.result.try_recv() {
                Ok(result) => {
                    let current = !job.cancel.is_cancelled();
                    self.job = None;
                    if current {
                        self.result = Some(result);
                        return true;
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    if !job.cancel.is_cancelled() {
                        self.error = Some("the search worker stopped".into());
                    }
                    self.job = None;
                }
                Err(TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                    return false;
                }
            }
        }
        let Some(due) = self.due else {
            return false;
        };
        let now = Instant::now();
        if due > now {
            ctx.request_repaint_after(due - now);
            return false;
        }
        self.due = None;
        let key = self.key.as_ref().expect("a scheduled search has a key");
        let query = key.query.clone();
        let projects = key.projects.clone();
        let store = store.clone();
        let cancel = CancelToken::new();
        let worker_cancel = cancel.clone();
        let repaint = ctx.clone();
        let (tx, result) = mpsc::sync_channel(1);
        match std::thread::Builder::new()
            .name("barehand-history-search".into())
            .spawn(move || {
                let sessions = store.list_cancellable(&worker_cancel);
                let projects = projects
                    .into_iter()
                    .take_while(|_| !worker_cancel.is_cancelled())
                    .filter(|project| std::path::Path::new(&project.path).is_dir())
                    .collect();
                let hits = search_sessions_cancellable(&store, &sessions, &query, &worker_cancel);
                if !worker_cancel.is_cancelled() {
                    let _ = tx.send(SearchResult {
                        sessions,
                        projects,
                        hits,
                    });
                }
                repaint.request_repaint();
            }) {
            Ok(_) => self.job = Some(SearchJob { cancel, result }),
            Err(error) => self.error = Some(error.to_string()),
        }
        false
    }
}

#[cfg(test)]
fn search_sessions_in(store: &SessionStore, sessions: &[SessionMeta], query: &str) -> Vec<ContentHit> {
    search_sessions_cancellable(store, sessions, query, &CancelToken::new())
}

fn search_sessions_cancellable(
    store: &SessionStore,
    sessions: &[SessionMeta],
    query: &str,
    cancel: &CancelToken,
) -> Vec<ContentHit> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let mut sessions: Vec<_> = sessions.iter().collect();
    sessions.sort_by(|a, b| b.updated.total_cmp(&a.updated));
    let mut hits = Vec::new();
    let mut line = Vec::new();
    for session in sessions {
        if cancel.is_cancelled() || hits.len() >= 200 {
            break;
        }
        let Ok(files) = store.files(&session.id) else {
            continue;
        };
        let Ok(file) = std::fs::File::open(files.journal()) else {
            continue;
        };
        let mut reader = std::io::BufReader::new(file);
        loop {
            if cancel.is_cancelled() {
                return hits;
            }
            line.clear();
            match read_search_line(&mut reader, &mut line, cancel) {
                Ok(Some(true)) => {}
                Ok(Some(false)) => continue,
                Ok(None) | Err(_) => break,
            }
            #[derive(serde::Deserialize)]
            struct SearchLine {
                kind: String,
                #[serde(default)]
                text: String,
            }
            let Ok(event) = serde_json::from_slice::<SearchLine>(&line) else {
                continue;
            };
            if !matches!(event.kind.as_str(), "user" | "assistant") {
                continue;
            }
            if let Some(line) = first_match_line(&event.text, &query) {
                hits.push(ContentHit {
                    session_id: session.id.clone(),
                    line,
                });
                break;
            }
        }
    }
    hits
}

fn read_search_line(
    reader: &mut impl std::io::BufRead,
    line: &mut Vec<u8>,
    cancel: &CancelToken,
) -> std::io::Result<Option<bool>> {
    const MAX_SEARCH_LINE: usize = 4 * 1024 * 1024;
    line.clear();
    let mut oversized = false;
    loop {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok((oversized || !line.is_empty()).then_some(!oversized));
        }
        let end = available.iter().position(|byte| *byte == b'\n').map(|index| index + 1);
        let take = end.unwrap_or(available.len());
        if !oversized {
            if line.len().saturating_add(take) > MAX_SEARCH_LINE {
                line.clear();
                oversized = true;
            } else {
                line.extend_from_slice(&available[..take]);
            }
        }
        reader.consume(take);
        if end.is_some() {
            return Ok(Some(!oversized));
        }
    }
}

fn first_match_line(text: &str, query: &str) -> Option<String> {
    const CONTEXT: usize = 12;
    const SNIPPET: usize = 180;
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let lower = line.to_lowercase();
        let Some(offset) = lower.find(query) else {
            continue;
        };
        // Unicode lowercasing can expand a character (e.g. İ). Map the match back to
        // source characters before slicing so snippets never split a UTF-8 codepoint.
        let mut lower_bytes = 0;
        let match_char = line
            .chars()
            .position(|ch| {
                lower_bytes += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
                lower_bytes > offset
            })
            .unwrap_or(0);
        let start = match_char.saturating_sub(CONTEXT);
        let mut chars = line.chars().skip(start);
        let mut snippet = String::new();
        if start != 0 {
            snippet.push('…');
        }
        snippet.extend(chars.by_ref().take(SNIPPET));
        if chars.next().is_some() {
            snippet.push('…');
        }
        return Some(snippet);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use barehand_core::paths::Paths;
    use barehand_core::session::{JournalEvent, append_journal};

    #[test]
    fn background_catalogue_is_reused_without_reopening_the_files_on_idle_updates() {
        let root = std::env::temp_dir().join(format!(
            "barehand-search-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = SessionStore::new(Paths::rooted(&root));
        let mut meta = store.create(r"C:\work").unwrap();
        meta.archived = true;
        store.save_meta(&meta).unwrap();
        let ctx = Context::default();
        let mut state = HistorySearch::default();
        state.update(&ctx, &store, "", &[]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while state.pending() && Instant::now() < deadline {
            state.update(&ctx, &store, "", &[]);
            std::thread::sleep(Duration::from_millis(5));
        }
        let result = state.result.as_ref().expect("background catalogue");
        assert_eq!(result.sessions.len(), 1);
        assert!(result.sessions[0].archived);
        assert!(result.hits.is_empty());
        let pointer = result.sessions.as_ptr();
        std::fs::remove_dir_all(&root).unwrap();
        for _ in 0..20 {
            assert!(!state.update(&ctx, &store, "", &[]));
            assert!(!state.pending());
            assert_eq!(state.result.as_ref().unwrap().sessions.as_ptr(), pointer);
        }
        state.invalidate();
        assert!(state.result.is_none());
    }

    #[test]
    fn snippets_include_late_matches_and_preserve_unicode_boundaries() {
        let text = format!("{}İstanbul {}NEEDLE end", "界".repeat(220), "🦀".repeat(50));
        let snippet = first_match_line(&text, "needle").unwrap();
        assert!(snippet.starts_with('…'));
        assert!(snippet.contains("NEEDLE"));
        assert!(snippet.chars().count() <= 182);
        assert!(first_match_line(&text, "i\u{307}stanbul").unwrap().contains("İstanbul"));
        assert_eq!(
            first_match_line("first\n  Next Line  \n", "next"),
            Some("Next Line".into())
        );
        assert!(first_match_line(&text, "absent").is_none());
    }

    #[test]
    fn rapid_queries_keep_one_reader_and_reject_cancelled_same_query_results() {
        let ctx = Context::default();
        let store = SessionStore::new(Paths::rooted(std::env::temp_dir().join("barehand-search-no-io")));
        let (tx, rx) = mpsc::sync_channel(1);
        let cancel = CancelToken::new();
        let mut state = HistorySearch {
            key: Some(SearchKey {
                query: "a".into(),
                projects: Vec::new(),
            }),
            job: Some(SearchJob {
                cancel: cancel.clone(),
                result: rx,
            }),
            ..Default::default()
        };
        for query in ["b", "a", "b", "a"] {
            assert!(!state.update(&ctx, &store, query, &[]));
            assert!(state.job.is_some());
            assert!(cancel.is_cancelled());
        }
        tx.send(SearchResult {
            sessions: Vec::new(),
            projects: Vec::new(),
            hits: vec![ContentHit {
                session_id: "stale".into(),
                line: "a".into(),
            }],
        })
        .unwrap();
        assert!(!state.update(&ctx, &store, "a", &[]));
        assert!(state.result.is_none());
        assert!(state.job.is_none(), "the next query remains debounced");
        assert!(state.due.is_some());
    }

    #[test]
    fn closing_discards_a_completed_catalogue_instead_of_retaining_its_queue() {
        let (tx, rx) = mpsc::sync_channel(1);
        tx.send(SearchResult {
            sessions: vec![SessionMeta::default()],
            projects: Vec::new(),
            hits: Vec::new(),
        })
        .unwrap();
        let mut state = HistorySearch {
            job: Some(SearchJob {
                cancel: CancelToken::new(),
                result: rx,
            }),
            ..Default::default()
        };
        state.invalidate();
        assert!(state.job.is_none());
        assert!(state.result.is_none());
        assert!(!state.pending());
    }

    #[test]
    fn closing_a_search_cancels_without_detaching_its_disk_reader() {
        let (_tx, rx) = mpsc::sync_channel(1);
        let cancel = CancelToken::new();
        let mut state = HistorySearch {
            job: Some(SearchJob {
                cancel: cancel.clone(),
                result: rx,
            }),
            due: Some(Instant::now()),
            ..Default::default()
        };
        state.invalidate();
        assert!(cancel.is_cancelled());
        assert!(state.job.is_some());
        assert!(state.due.is_none());
        assert!(state.key.is_none());
    }

    #[test]
    fn content_search_reads_archived_sessions() {
        let root = std::env::temp_dir().join(format!(
            "barehand-archived-search-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = SessionStore::new(Paths::rooted(&root));
        let meta = store.create("C:\\work").unwrap();
        let files = store.files(&meta.id).unwrap();
        append_journal(
            &files,
            &JournalEvent::User {
                text: "the needle is here".to_owned(),
                images: Vec::new(),
                audio: Vec::new(),
                queued: false,
                ts: 0.0,
            },
        )
        .unwrap();
        let mut archived = meta.clone();
        archived.archived = true;
        store.save_meta(&archived).unwrap();
        let sessions = store.list();
        assert!(sessions.iter().all(|session| session.archived));
        let hits = search_sessions_in(&store, &sessions, "NEEDLE");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, meta.id);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn history_search_skips_oversized_records_and_remains_cancellable() {
        let mut bytes = vec![b'x'; 4 * 1024 * 1024 + 1];
        bytes.extend_from_slice(b"\nlast line\n");
        let mut reader = std::io::BufReader::with_capacity(123, std::io::Cursor::new(bytes));
        let cancel = CancelToken::new();
        let mut line = Vec::new();
        assert_eq!(read_search_line(&mut reader, &mut line, &cancel).unwrap(), Some(false));
        assert!(line.len() <= 4 * 1024 * 1024);
        assert_eq!(read_search_line(&mut reader, &mut line, &cancel).unwrap(), Some(true));
        assert_eq!(line, b"last line\n");
        cancel.cancel();
        assert_eq!(read_search_line(&mut reader, &mut line, &cancel).unwrap(), None);
    }
}
