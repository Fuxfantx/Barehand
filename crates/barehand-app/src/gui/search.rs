//! Shared, debounced history search. Both surfaces share a bounded in-memory message corpus
//! so an unchanged journal is read once and an appended journal is read only from its last
//! committed line onward. One in-flight build is shared by both entry points.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Seek, SeekFrom};
#[cfg(test)]
use std::sync::atomic::Ordering;
use std::sync::mpsc::TryRecvError;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use barehand_core::{
    CancelToken,
    config::Project,
    session::{SessionMeta, SessionStore},
};
use egui::Context;

use super::background::Worker;

const DEBOUNCE: Duration = Duration::from_millis(150);
const CATALOGUE_REUSE: Duration = Duration::from_secs(3);
const MAX_HITS: usize = 200;
const DEFAULT_CORPUS_BUDGET: usize = 64 * 1024 * 1024;

/// Merge the two already-sorted slices in SessionStore's listing. Most UI callers stop
/// at 40 or 60 hits and never need an owned permutation of every conversation.
pub(super) fn newest_first(sessions: &[SessionMeta]) -> impl Iterator<Item = &SessionMeta> {
    let (pinned, rest) = sessions.split_at(sessions.partition_point(|row| row.pinned));
    let mut pinned = pinned.iter().peekable();
    let mut rest = rest.iter().peekable();
    std::iter::from_fn(move || match (pinned.peek(), rest.peek()) {
        (Some(a), Some(b)) if a.asked_at().total_cmp(&b.asked_at()).is_lt() => rest.next(),
        (Some(_), _) => pinned.next(),
        _ => rest.next(),
    })
}

/// Match a pre-folded query without a lowercase allocation for ordinary ASCII metadata.
pub(super) fn contains_lower(text: &str, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    if text.is_ascii() {
        return query.is_ascii()
            && text
                .as_bytes()
                .windows(query.len())
                .any(|s| s.eq_ignore_ascii_case(query.as_bytes()));
    }
    text.to_lowercase().contains(query)
}

pub(super) struct ContentHit {
    pub session_id: String,
    pub line: String,
}

pub(super) struct SearchResult {
    listed_at: Instant,
    pub sessions: Vec<SessionMeta>,
    pub projects: Vec<Project>,
    pub hits: Vec<ContentHit>,
}

struct SearchKey {
    query: String,
    projects: Vec<Project>,
}

pub(super) struct HistorySearch {
    key: Option<SearchKey>,
    due: Option<Instant>,
    job: Option<Worker<barehand_core::Result<SearchResult>>>,
    previous: Option<SearchResult>,
    pub result: Option<SearchResult>,
    pub error: Option<String>,
    corpus: Arc<SearchCorpus>,
}

/// A disposable projection of searchable journal messages (`user`/`steer`/`assistant`),
/// shared by the command palette and sidebar search. Only extracted text is kept, never raw JSON.
pub(super) struct SearchCorpus {
    state: Mutex<CorpusState>,
    ready: Condvar,
    budget: usize,
    #[cfg(test)]
    opens: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    bytes_read: std::sync::atomic::AtomicUsize,
}

#[derive(Default)]
struct CorpusState {
    entries: HashMap<String, CorpusEntry>,
    used_bytes: usize,
    clock: u64,
    refreshing: bool,
}

struct CorpusEntry {
    stamp: FileStamp,
    identity: Option<(u64, u64)>,
    /// Byte offset of the end of the last complete line consumed (after its `\n`).
    offset: u64,
    texts: Vec<String>,
    bytes: usize,
    last_used: u64,
}

/// Cheap unchanged-file check. On growth also compare the open handles' identities: an
/// atomic replacement can inherit its predecessor's creation timestamp on Windows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    created: Option<SystemTime>,
    modified: Option<SystemTime>,
    len: u64,
}

impl FileStamp {
    fn from_meta(meta: &std::fs::Metadata) -> Self {
        Self {
            created: meta.created().ok(),
            modified: meta.modified().ok(),
            len: meta.len(),
        }
    }
}

impl Default for SearchCorpus {
    fn default() -> Self {
        Self::with_budget(DEFAULT_CORPUS_BUDGET)
    }
}

impl SearchCorpus {
    pub fn with_budget(budget: usize) -> Self {
        Self {
            state: Mutex::default(),
            ready: Condvar::new(),
            budget,
            #[cfg(test)]
            opens: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            bytes_read: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

impl Default for HistorySearch {
    fn default() -> Self {
        Self::with_corpus(Arc::new(SearchCorpus::default()))
    }
}

impl HistorySearch {
    /// Build a search surface sharing an existing journal corpus with other surfaces.
    pub fn with_corpus(corpus: Arc<SearchCorpus>) -> Self {
        Self {
            key: None,
            due: None,
            job: None,
            previous: None,
            result: None,
            error: None,
            corpus,
        }
    }
    /// Invalidate on close or metadata changes. Keep the cancelled job until it exits;
    /// replacing its receiver immediately would allow rapid input to accumulate disk readers.
    pub fn invalidate(&mut self) {
        if let Some(job) = &self.job {
            job.cancel();
            if !matches!(job.try_recv(), Err(TryRecvError::Empty)) {
                self.job = None;
            }
        }
        self.key = None;
        self.due = None;
        self.previous = None;
        self.result = None;
        self.error = None;
    }

    pub fn pending(&self) -> bool {
        self.due.is_some() || self.job.is_some()
    }

    /// Returns true only when a current result is published. Matching keys reuse the snapshot
    /// without filesystem work, including an empty-query catalogue for archived counts.
    pub fn update(&mut self, ctx: &Context, store: &SessionStore, query: &str, projects: &[Project]) -> bool {
        let query = query.trim();
        let same_projects = self.key.as_ref().is_some_and(|key| key.projects == projects);
        if !same_projects
            || !self
                .key
                .as_ref()
                .is_some_and(|key| key.query.eq_ignore_ascii_case(query))
        {
            // Move the listing through a burst of edits. Closing, metadata changes, a changed
            // project list or expiry all force a fresh scan. Journal stamps are still checked.
            let previous = same_projects
                .then(|| self.result.take().or_else(|| self.previous.take()))
                .flatten();
            let projects = self
                .key
                .take()
                .filter(|_| same_projects)
                .map_or_else(|| projects.to_vec(), |key| key.projects);
            self.invalidate();
            self.previous = previous;
            self.due = Some(Instant::now() + if query.is_empty() { Duration::ZERO } else { DEBOUNCE });
            self.key = Some(SearchKey {
                query: query.to_owned(),
                projects,
            });
        }
        if let Some(job) = &self.job {
            match job.try_recv() {
                Ok(result) => {
                    let current = !job.cancelled();
                    self.job = None;
                    if current {
                        match result {
                            Ok(result) => {
                                self.result = Some(result);
                                return true;
                            }
                            Err(error) => self.error = Some(error.to_string()),
                        }
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    if !job.cancelled() {
                        self.error = Some("the search worker stopped".into());
                    }
                    self.job = None;
                }
                Err(TryRecvError::Empty) => return false,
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
        let previous = self
            .previous
            .take()
            .filter(|result| result.listed_at.elapsed() < CATALOGUE_REUSE);
        let projects = if previous.is_some() {
            Vec::new()
        } else {
            key.projects.clone()
        };
        let store = store.clone();
        let corpus = Arc::clone(&self.corpus);
        match Worker::read(ctx, "barehand-history-search", move |cancel| {
            let mut result = match previous {
                Some(result) => result,
                None => SearchResult {
                    sessions: store.list_cancellable(cancel)?,
                    projects: projects
                        .into_iter()
                        .take_while(|_| !cancel.is_cancelled())
                        .filter(|project| std::path::Path::new(&project.path).is_dir())
                        .collect(),
                    listed_at: Instant::now(),
                    hits: Vec::new(),
                },
            };
            result.hits = search_sessions_cancellable(&corpus, &store, &result.sessions, &query, cancel);
            Ok(result)
        }) {
            Ok(job) => self.job = Some(job),
            Err(error) => self.error = Some(error.to_string()),
        }
        false
    }
}

fn lock_state(corpus: &SearchCorpus) -> MutexGuard<'_, CorpusState> {
    corpus.state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn entry_cost(id: &str) -> usize {
    std::mem::size_of::<(String, CorpusEntry)>() + id.len()
}

fn text_cost(text: &str) -> usize {
    std::mem::size_of::<String>() + text.len()
}

impl CorpusState {
    fn remove(&mut self, id: &str) -> Option<CorpusEntry> {
        let entry = self.entries.remove(id)?;
        self.used_bytes = self.used_bytes.saturating_sub(entry.bytes);
        Some(entry)
    }

    fn insert(&mut self, id: String, mut entry: CorpusEntry, budget: usize) {
        self.remove(&id);
        if entry.bytes > budget {
            // A huge session serves the current query but is not retained.
            return;
        }
        self.clock = self.clock.saturating_add(1);
        entry.last_used = self.clock;
        self.used_bytes = self.used_bytes.saturating_add(entry.bytes);
        self.entries.insert(id, entry);
        while self.used_bytes > budget {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(id, _)| id.clone())
            else {
                self.used_bytes = 0;
                break;
            };
            self.remove(&oldest);
        }
    }
}

struct BuildSlotGuard<'a> {
    corpus: &'a SearchCorpus,
    state: CorpusState,
    remaining: usize,
    line: Vec<u8>,
}

impl Drop for BuildSlotGuard<'_> {
    fn drop(&mut self) {
        *lock_state(self.corpus) = std::mem::take(&mut self.state);
        self.corpus.ready.notify_all();
    }
}

#[cfg(test)]
fn search_sessions_in(store: &SessionStore, sessions: &[SessionMeta], query: &str) -> Vec<ContentHit> {
    search_sessions_cancellable(&SearchCorpus::default(), store, sessions, query, &CancelToken::new())
}

fn search_sessions_cancellable(
    corpus: &SearchCorpus,
    store: &SessionStore,
    sessions: &[SessionMeta],
    query: &str,
    cancel: &CancelToken,
) -> Vec<ContentHit> {
    let query = query.trim().to_lowercase();
    if query.is_empty() || cancel.is_cancelled() {
        return Vec::new();
    }
    let Some(mut slot) = corpus.acquire(cancel) else {
        return Vec::new();
    };
    if !slot.state.entries.is_empty() {
        let live: HashSet<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
        slot.state.entries.retain(|id, _| live.contains(id.as_str()));
        slot.state.used_bytes = slot.state.entries.values().map(|entry| entry.bytes).sum();
    }
    let mut hits = Vec::new();
    for session in newest_first(sessions) {
        if cancel.is_cancelled() || hits.len() >= MAX_HITS {
            break;
        }
        if let Some(line) = slot.search_session(store, session, &query, cancel) {
            hits.push(ContentHit {
                session_id: session.id.clone(),
                line,
            });
        }
    }
    hits
}

impl SearchCorpus {
    /// One worker owns the cache during a scan. No lock across disk reads and no per-entry Arc:
    /// appending to a long journal can reuse its strings instead of cloning the entire prefix.
    fn acquire(&self, cancel: &CancelToken) -> Option<BuildSlotGuard<'_>> {
        let mut shared = lock_state(self);
        while !cancel.is_cancelled() {
            if !shared.refreshing {
                let state = std::mem::take(&mut *shared);
                shared.refreshing = true;
                return Some(BuildSlotGuard {
                    corpus: self,
                    state,
                    remaining: self.budget,
                    line: Vec::new(),
                });
            }
            (shared, _) = self
                .ready
                .wait_timeout(shared, Duration::from_millis(20))
                .unwrap_or_else(PoisonError::into_inner);
        }
        None
    }
}

impl BuildSlotGuard<'_> {
    fn search_session(
        &mut self,
        store: &SessionStore,
        session: &SessionMeta,
        query: &str,
        cancel: &CancelToken,
    ) -> Option<String> {
        let path = store.files(&session.id).ok()?.journal();
        let Ok(meta) = std::fs::metadata(&path) else {
            self.state.remove(&session.id);
            return None;
        };
        let current = FileStamp::from_meta(&meta);
        let find = |texts: &[String]| {
            texts
                .iter()
                .take_while(|_| !cancel.is_cancelled())
                .find_map(|text| first_match_line(text, query))
        };
        if let Some(entry) = self.state.entries.get_mut(&session.id)
            && entry.stamp == current
        {
            self.state.clock = self.state.clock.saturating_add(1);
            entry.last_used = self.state.clock;
            self.remaining = self.remaining.saturating_sub(entry.bytes);
            return find(&entry.texts);
        }

        let mut file = barehand_core::paths::open_reader(&path).ok()?;
        #[cfg(test)]
        self.corpus.opens.fetch_add(1, Ordering::Relaxed);
        let opened = file
            .metadata()
            .map(|meta| FileStamp::from_meta(&meta))
            .unwrap_or(current);
        let identity = barehand_agent::file_identity(&file).ok();
        let prefix = self.state.remove(&session.id).filter(|entry| {
            identity.is_some()
                && entry.identity == identity
                && entry.stamp.created == opened.created
                && opened.len > entry.stamp.len
        });
        let (mut offset, mut texts, mut bytes) = prefix.map_or_else(
            || (0, Vec::new(), entry_cost(&session.id)),
            |e| (e.offset, e.texts, e.bytes),
        );
        if offset != 0 {
            file.seek(SeekFrom::Start(offset)).ok()?;
        }
        let mut hit = find(&texts);
        let mut reader = BufReader::new(file);
        #[cfg(test)]
        let start_offset = offset;
        while let Some(consumed) = read_search_line(&mut reader, &mut self.line, cancel).ok()? {
            offset = offset.saturating_add(consumed);
            visit_search_texts(&self.line, |text| {
                if hit.is_none() {
                    hit = first_match_line(&text, query);
                }
                if bytes <= self.remaining {
                    bytes = bytes.saturating_add(text_cost(&text));
                    if bytes <= self.remaining {
                        texts.push(text.into_owned());
                    } else {
                        // Keep searching without retaining the rest of an over-budget journal.
                        texts = Vec::new();
                    }
                }
            });
            if bytes > self.remaining && hit.is_some() {
                break;
            }
        }
        #[cfg(test)]
        self.corpus.bytes_read.fetch_add(
            (reader.stream_position().unwrap() - start_offset) as usize,
            Ordering::Relaxed,
        );
        if cancel.is_cancelled() {
            return None;
        }
        if bytes <= self.remaining {
            self.remaining -= bytes;
            let stamp = FileStamp {
                len: opened.len.max(offset),
                ..opened
            };
            self.state.insert(
                session.id.clone(),
                CorpusEntry {
                    stamp,
                    identity,
                    offset,
                    texts,
                    bytes,
                    last_used: 0,
                },
                self.corpus.budget,
            );
        }
        hit
    }
}

fn visit_search_texts(line: &[u8], mut visit: impl FnMut(Cow<'_, str>)) {
    #[derive(serde::Deserialize)]
    struct SearchLine<'a> {
        #[serde(borrow)]
        kind: Cow<'a, str>,
        #[serde(default, borrow)]
        text: Cow<'a, str>,
    }
    barehand_core::journal::visit_line_as(line, |event: SearchLine<'_>| {
        if matches!(event.kind.as_ref(), "user" | "steer" | "assistant") && !event.text.is_empty() {
            visit(event.text);
        }
        true
    });
}

fn read_search_line(
    reader: &mut impl BufRead,
    line: &mut Vec<u8>,
    cancel: &CancelToken,
) -> std::io::Result<Option<u64>> {
    const MAX_SEARCH_LINE: usize = 4 * 1024 * 1024;
    line.clear();
    let mut consumed = 0u64;
    loop {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let available = reader.fill_buf()?;
        if available.is_empty() {
            // A final line without `\n` is still being written; never index a torn record.
            return Ok(None);
        }
        let end = available.iter().position(|byte| *byte == b'\n').map(|index| index + 1);
        let take = end.unwrap_or(available.len());
        consumed = consumed.saturating_add(take as u64);
        if consumed > MAX_SEARCH_LINE as u64 {
            line.clear();
        } else {
            line.extend_from_slice(&available[..take]);
        }
        reader.consume(take);
        if end.is_some() {
            return Ok(Some(consumed));
        }
    }
}

fn first_match_line(text: &str, query: &str) -> Option<String> {
    const CONTEXT: usize = 12;
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let lower = if line.is_ascii() && !line.bytes().any(|b| b.is_ascii_uppercase()) {
            Cow::Borrowed(line)
        } else {
            Cow::Owned(line.to_lowercase())
        };
        let Some(offset) = lower.find(query) else {
            continue;
        };
        if line.is_ascii() {
            let width = 180.max(CONTEXT + query.len());
            let start = offset.saturating_sub(CONTEXT);
            let end = (start + width).min(line.len());
            let mut snippet = String::with_capacity(end - start + 6);
            if start > 0 {
                snippet.push('…');
            }
            snippet.push_str(&line[start..end]);
            if end != line.len() {
                snippet.push('…');
            }
            return Some(snippet);
        }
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
        let width = 180.max(CONTEXT + query.chars().count());
        let mut chars = line.chars().skip(start);
        let mut snippet = String::new();
        if start != 0 {
            snippet.push('…');
        }
        snippet.extend(chars.by_ref().take(width));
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
    use std::sync::mpsc;

    #[test]
    fn recent_search_merges_pinned_rows_without_putting_old_pins_first() {
        let rows =
            [(true, 4.), (true, 1.), (false, 5.), (false, 4.), (false, 2.)].map(|(pinned, updated)| SessionMeta {
                pinned,
                updated,
                ..SessionMeta::default()
            });
        let actual: Vec<_> = newest_first(&rows).map(|row| (row.pinned, row.updated)).collect();
        assert_eq!(actual, [(false, 5.), (true, 4.), (false, 4.), (false, 2.), (true, 1.)]);
        assert!(newest_first(&[]).next().is_none());
        assert!(contains_lower("Mixed", "ix"));
        assert!(contains_lower("测试É", "试é"));
        assert!(contains_lower("", ""));
    }

    #[test]
    fn background_catalogue_is_reused_without_reopening_the_files_on_idle_updates() {
        let root = crate::test_support::temp_dir("search-cache");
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
        for needle in ["abc".repeat(100), "大写İ".repeat(100)] {
            let text = format!("{}{}...", "before ".repeat(50), needle);
            assert!(
                first_match_line(&text, &needle.to_lowercase())
                    .unwrap()
                    .contains(&needle)
            );
        }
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
        let (sent, received) = mpsc::channel();
        let job = Worker::spawn(&ctx, "test-search", move |_, sender| {
            sender.send(rx.recv().unwrap()).unwrap();
            sent.send(()).unwrap();
        })
        .unwrap();
        let mut state = HistorySearch {
            key: Some(SearchKey {
                query: "a".into(),
                projects: Vec::new(),
            }),
            job: Some(job),
            ..Default::default()
        };
        for query in ["b", "a", "b", "a"] {
            assert!(!state.update(&ctx, &store, query, &[]));
            assert!(state.job.is_some());
            assert!(state.job.as_ref().unwrap().cancelled());
        }
        tx.send(Ok(SearchResult {
            listed_at: Instant::now(),
            sessions: Vec::new(),
            projects: Vec::new(),
            hits: vec![ContentHit {
                session_id: "stale".into(),
                line: "a".into(),
            }],
        }))
        .unwrap();
        received.recv_timeout(Duration::from_secs(5)).unwrap();
        state.due = Some(Instant::now() + DEBOUNCE);
        assert!(!state.update(&ctx, &store, "a", &[]));
        assert!(state.result.is_none());
        assert!(state.job.is_none(), "the next query remains debounced");
        assert!(state.due.is_some());
    }

    #[test]
    fn closing_discards_a_completed_catalogue_instead_of_retaining_its_queue() {
        let (sent, received) = mpsc::channel();
        let job = Worker::spawn(&Context::default(), "test-search", move |_, sender| {
            sender
                .send(Ok(SearchResult {
                    listed_at: Instant::now(),
                    sessions: vec![SessionMeta::default()],
                    projects: Vec::new(),
                    hits: Vec::new(),
                }))
                .unwrap();
            sent.send(()).unwrap();
        })
        .unwrap();
        received.recv_timeout(Duration::from_secs(5)).unwrap();
        let mut state = HistorySearch {
            job: Some(job),
            ..Default::default()
        };
        state.invalidate();
        assert!(state.job.is_none());
        assert!(state.result.is_none());
        assert!(!state.pending());
    }

    #[test]
    fn closing_a_search_cancels_without_detaching_its_disk_reader() {
        let (_tx, rx) = mpsc::channel::<()>();
        let job = Worker::spawn(&Context::default(), "test-search", move |_, _| {
            let _ = rx.recv();
        })
        .unwrap();
        let mut state = HistorySearch {
            job: Some(job),
            due: Some(Instant::now()),
            ..Default::default()
        };
        state.invalidate();
        assert!(state.job.as_ref().unwrap().cancelled());
        assert!(state.job.is_some());
        assert!(state.due.is_none());
        assert!(state.key.is_none());
    }

    #[test]
    fn content_search_reads_archived_sessions() {
        let root = crate::test_support::temp_dir("archived-search");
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
        let sessions = store.list().unwrap();
        assert!(sessions.iter().all(|session| session.archived));
        let hits = search_sessions_in(&store, &sessions, "NEEDLE");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, meta.id);
        barehand_core::journal::Journal::open(&files.journal())
            .unwrap()
            .append_batch(&[
                JournalEvent::Reasoning {
                    text: "batch private".into(),
                    summary: false,
                    phases: None,
                    ts: 1.0,
                },
                JournalEvent::Assistant {
                    text: "first\nBatch \"reply\" 中文".into(),
                    ts: 2.0,
                },
                JournalEvent::Assistant {
                    text: "batch duplicate".into(),
                    ts: 3.0,
                },
            ])
            .unwrap();
        let hits = search_sessions_in(&store, &sessions, "batch");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].line, "Batch \"reply\" 中文");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn history_search_skips_oversized_records_and_remains_cancellable() {
        let mut bytes = vec![b'x'; 4 * 1024 * 1024 + 1];
        bytes.extend_from_slice(b"\nlast line\n");
        let mut reader = std::io::BufReader::with_capacity(123, std::io::Cursor::new(bytes));
        let cancel = CancelToken::new();
        let mut line = Vec::new();
        assert_eq!(
            read_search_line(&mut reader, &mut line, &cancel).unwrap(),
            Some(4 * 1024 * 1024 + 2)
        );
        assert!(line.is_empty());
        assert_eq!(read_search_line(&mut reader, &mut line, &cancel).unwrap(), Some(10));
        assert_eq!(line, b"last line\n");
        cancel.cancel();
        assert_eq!(read_search_line(&mut reader, &mut line, &cancel).unwrap(), None);
    }

    fn new_store(tag: &str) -> (std::path::PathBuf, SessionStore) {
        let root = crate::test_support::temp_dir(tag);
        let store = SessionStore::new(Paths::rooted(&root));
        (root, store)
    }

    fn add_user(files: &barehand_core::session::SessionFiles, text: &str) {
        append_journal(
            files,
            &JournalEvent::User {
                text: text.to_owned(),
                images: Vec::new(),
                audio: Vec::new(),
                queued: false,
                ts: 1.0,
            },
        )
        .unwrap();
    }

    fn query_corpus(corpus: &SearchCorpus, store: &SessionStore, query: &str) -> Vec<(String, String)> {
        search_sessions_cancellable(corpus, store, &store.list().unwrap(), query, &CancelToken::new())
            .into_iter()
            .map(|hit| (hit.session_id, hit.line))
            .collect()
    }

    fn run_search(
        state: &mut HistorySearch,
        ctx: &Context,
        store: &SessionStore,
        query: &str,
    ) -> Vec<(String, String)> {
        state.update(ctx, store, query, &[]);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            std::thread::sleep(Duration::from_millis(10));
            if state.update(ctx, store, query, &[]) {
                break;
            }
            assert!(state.error.is_none(), "search failed: {:?}", state.error);
            assert!(Instant::now() < deadline, "search timed out for {query}");
        }
        state
            .result
            .as_ref()
            .unwrap()
            .hits
            .iter()
            .map(|hit| (hit.session_id.clone(), hit.line.clone()))
            .collect()
    }

    #[test]
    fn refining_a_query_reuses_the_listing_but_not_stale_hits_or_expired_metadata() {
        let (root, store) = new_store("catalogue-refine");
        let meta = store.create(r"C:\work").unwrap();
        let files = store.files(&meta.id).unwrap();
        add_user(&files, "only first");
        let ctx = Context::default();
        let mut search = HistorySearch::default();
        assert_eq!(run_search(&mut search, &ctx, &store, "first").len(), 1);
        let first = search.result.as_ref().unwrap().listed_at;
        add_user(&files, "second update");
        assert_eq!(run_search(&mut search, &ctx, &store, "second")[0].1, "second update");
        assert_eq!(search.result.as_ref().unwrap().listed_at, first);
        let added = store.create(r"C:\work").unwrap();
        add_user(&store.files(&added.id).unwrap(), "external");
        search.result.as_mut().unwrap().listed_at -= CATALOGUE_REUSE;
        assert_eq!(run_search(&mut search, &ctx, &store, "external")[0].0, added.id);
        search.invalidate();
        assert!(search.previous.is_none() && search.result.is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn reaching_the_hit_limit_skips_older_journals_even_on_a_cold_search() {
        let (root, store) = new_store("hit-limit");
        let rows: Vec<_> = (0..MAX_HITS + 3)
            .map(|i| {
                let row = SessionMeta {
                    id: format!("row_{i}"),
                    updated: -(i as f64),
                    ..Default::default()
                };
                let journal = store.files(&row.id).unwrap().journal();
                std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
                std::fs::write(journal, b"{\"kind\":\"user\",\"text\":\"needle\"}\n").unwrap();
                row
            })
            .collect();
        let corpus = SearchCorpus::default();
        let hits = search_sessions_cancellable(&corpus, &store, &rows, "needle", &CancelToken::new());
        assert_eq!(hits.len(), MAX_HITS);
        assert_eq!(hits.last().unwrap().session_id, rows[MAX_HITS - 1].id);
        assert_eq!(corpus.opens.load(Ordering::Relaxed), MAX_HITS);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn corpus_reuses_unchanged_journals_across_queries_and_surfaces() {
        let (root, store) = new_store("shared");
        let meta = store.create(r"C:\work").unwrap();
        let files = store.files(&meta.id).unwrap();
        add_user(&files, "屏幕录制 100%_done。");
        let archived = store.create(r"C:\work").unwrap();
        let archived_files = store.files(&archived.id).unwrap();
        add_user(&archived_files, "归档消息 hiddenarch");
        let mut meta_arch = archived.clone();
        meta_arch.archived = true;
        store.save_meta(&meta_arch).unwrap();

        let corpus = Arc::new(SearchCorpus::default());
        let ctx = Context::default();
        let mut palette = HistorySearch::with_corpus(Arc::clone(&corpus));
        let first = run_search(&mut palette, &ctx, &store, "屏幕");
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].0, meta.id);
        assert_eq!(first[0].1, "屏幕录制 100%_done。");
        let opens = corpus.opens.load(Ordering::Relaxed);
        let bytes = corpus.bytes_read.load(Ordering::Relaxed);
        assert!(opens > 0 && bytes > 0);

        // Two more queries on the same surface: single character and literal punctuation.
        assert_eq!(run_search(&mut palette, &ctx, &store, "屏").len(), 1);
        assert_eq!(run_search(&mut palette, &ctx, &store, "%_done").len(), 1);

        // A second HistorySearch sharing the corpus also reads nothing from journals.
        let mut sidebar = HistorySearch::with_corpus(Arc::clone(&corpus));
        assert_eq!(run_search(&mut sidebar, &ctx, &store, "录制").len(), 1);
        assert_eq!(run_search(&mut sidebar, &ctx, &store, "。").len(), 1);
        let hidden = run_search(&mut sidebar, &ctx, &store, "hiddenarch");
        assert_eq!(hidden.len(), 1);
        assert_eq!(hidden[0].0, archived.id, "archived sessions stay searchable");
        assert_eq!(query_corpus(&corpus, &store, "100%_done").len(), 1);
        assert_eq!(corpus.opens.load(Ordering::Relaxed), opens);
        assert_eq!(corpus.bytes_read.load(Ordering::Relaxed), bytes);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn corpus_reads_only_appended_tail_and_skips_oversized_tail_records() {
        let (root, store) = new_store("append");
        let meta = store.create(r"C:\work").unwrap();
        let files = store.files(&meta.id).unwrap();
        add_user(&files, "anchor first line");
        let corpus = SearchCorpus::default();
        assert_eq!(query_corpus(&corpus, &store, "anchor").len(), 1);
        assert_eq!(corpus.opens.load(Ordering::Relaxed), 1);
        let bytes_before = corpus.bytes_read.load(Ordering::Relaxed);
        let prefix_ptr = lock_state(&corpus).entries[&meta.id].texts[0].as_ptr();
        let len_before = std::fs::metadata(files.journal()).unwrap().len();

        add_user(&files, "tailword second line");
        let len_after = std::fs::metadata(files.journal()).unwrap().len();
        let added = (len_after - len_before) as usize;
        assert_eq!(
            query_corpus(&corpus, &store, "tailword"),
            vec![(meta.id.clone(), "tailword second line".to_owned())]
        );
        assert_eq!(corpus.opens.load(Ordering::Relaxed), 2);
        assert_eq!(corpus.bytes_read.load(Ordering::Relaxed) - bytes_before, added);
        assert_eq!(lock_state(&corpus).entries[&meta.id].texts[0].as_ptr(), prefix_ptr);
        assert_eq!(query_corpus(&corpus, &store, "anchor").len(), 1);
        assert_eq!(corpus.bytes_read.load(Ordering::Relaxed), bytes_before + added);

        // An oversized complete line is consumed for offset purposes but never indexed.
        let mut oversized = b"{\"kind\":\"user\",\"text\":\"".to_vec();
        oversized.extend(std::iter::repeat_n(b'x', 4 * 1024 * 1024 + 16));
        oversized.extend_from_slice(b" hiddenoversize\"}\n");
        use std::io::Write;
        let mut handle = std::fs::OpenOptions::new().append(true).open(files.journal()).unwrap();
        handle.write_all(&oversized).unwrap();
        add_user(&files, "after oversized word");
        drop(handle);
        let after_huge = std::fs::metadata(files.journal()).unwrap().len();
        assert_eq!(query_corpus(&corpus, &store, "after oversized").len(), 1);
        assert!(query_corpus(&corpus, &store, "hiddenoversize").is_empty());
        assert_eq!(
            corpus.bytes_read.load(Ordering::Relaxed) - (bytes_before + added),
            (after_huge - len_after) as usize
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn corpus_rebuilds_after_atomic_shortening_and_keeps_retained_prefix() {
        let (root, store) = new_store("rewind");
        let meta = store.create(r"C:\work").unwrap();
        let files = store.files(&meta.id).unwrap();
        add_user(&files, "keepword first turn");
        add_user(&files, "dropword second turn");
        let corpus = SearchCorpus::default();
        assert_eq!(query_corpus(&corpus, &store, "dropword").len(), 1);

        let raw = std::fs::read(files.journal()).unwrap();
        let first_end = raw.iter().position(|b| *b == b'\n').unwrap() + 1;
        barehand_core::paths::atomic_write(&files.journal(), &raw[..first_end]).unwrap();

        assert!(query_corpus(&corpus, &store, "dropword").is_empty());
        assert_eq!(corpus.opens.load(Ordering::Relaxed), 2, "rewind rebuilt the entry");
        assert_eq!(query_corpus(&corpus, &store, "keepword").len(), 1);
        assert_eq!(corpus.opens.load(Ordering::Relaxed), 2, "rebuilt prefix is cached");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn longer_atomic_replacement_is_not_mistaken_for_an_append() {
        let (root, store) = new_store("longer-replacement");
        let meta = store.create(r"C:\work").unwrap();
        let files = store.files(&meta.id).unwrap();
        let corpus = SearchCorpus::default();
        add_user(&files, "old");
        assert_eq!(query_corpus(&corpus, &store, "old").len(), 1);
        let replacement = format!("{{\"kind\":\"assistant\",\"text\":\"new {}\"}}\n", "x".repeat(1024));
        barehand_core::paths::atomic_write(&files.journal(), replacement.as_bytes()).unwrap();
        // Simulate a filesystem that preserves creation time across replacement.
        let created = std::fs::metadata(files.journal()).unwrap().created().ok();
        lock_state(&corpus).entries.get_mut(&meta.id).unwrap().stamp.created = created;
        assert!(query_corpus(&corpus, &store, "old").is_empty());
        assert_eq!(query_corpus(&corpus, &store, "new").len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn corpus_holds_torn_final_line_until_newline_without_rereading_torn_tail() {
        use std::io::Write;
        let (root, store) = new_store("torn");
        let meta = store.create(r"C:\work").unwrap();
        let files = store.files(&meta.id).unwrap();
        add_user(&files, "base committed line");
        let partial = br#"{"kind":"user","text":"tornneedle"}"#;
        {
            let mut handle = std::fs::OpenOptions::new().append(true).open(files.journal()).unwrap();
            handle.write_all(partial).unwrap();
        }

        let corpus = SearchCorpus::default();
        assert!(query_corpus(&corpus, &store, "tornneedle").is_empty());
        assert_eq!(query_corpus(&corpus, &store, "base committed").len(), 1);
        let opens_after_first = corpus.opens.load(Ordering::Relaxed);
        let bytes_after_torn = corpus.bytes_read.load(Ordering::Relaxed);
        assert_eq!(query_corpus(&corpus, &store, "base committed").len(), 1);
        assert_eq!(corpus.bytes_read.load(Ordering::Relaxed), bytes_after_torn);

        {
            let mut handle = std::fs::OpenOptions::new().append(true).open(files.journal()).unwrap();
            handle.write_all(b"\n").unwrap();
        }
        assert_eq!(
            query_corpus(&corpus, &store, "tornneedle"),
            vec![(meta.id.clone(), "tornneedle".to_owned())]
        );
        assert_eq!(corpus.opens.load(Ordering::Relaxed), opens_after_first + 1);
        assert_eq!(
            corpus.bytes_read.load(Ordering::Relaxed) - bytes_after_torn,
            (partial.len() + 1),
            "only the uncommitted tail from the last complete line was read"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn corpus_pre_cancelled_query_does_no_io_and_removed_session_is_dropped() {
        let (root, store) = new_store("cancel-remove");
        let meta = store.create(r"C:\work").unwrap();
        let files = store.files(&meta.id).unwrap();
        add_user(&files, "removeme word");
        let corpus = SearchCorpus::default();

        let cancelled = CancelToken::new();
        cancelled.cancel();
        let hits = search_sessions_cancellable(&corpus, &store, &store.list().unwrap(), "removeme", &cancelled);
        assert!(hits.is_empty());
        assert_eq!(corpus.opens.load(Ordering::Relaxed), 0);
        assert_eq!(corpus.bytes_read.load(Ordering::Relaxed), 0);
        assert!(lock_state(&corpus).entries.is_empty());

        assert_eq!(query_corpus(&corpus, &store, "removeme").len(), 1);
        assert!(lock_state(&corpus).entries.contains_key(&meta.id));
        std::fs::remove_dir_all(&files.dir).unwrap();
        assert!(query_corpus(&corpus, &store, "removeme").is_empty());
        assert!(!lock_state(&corpus).entries.contains_key(&meta.id));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn corpus_budget_evicts_lru_and_serves_huge_sessions_without_retaining_them() {
        let (root, store) = new_store("budget");
        let text = format!("{} marker", "a".repeat(192));
        let cost = entry_cost("session-id") + text_cost(&text);
        let corpus = SearchCorpus::with_budget(cost * 2);
        {
            let mut state = lock_state(&corpus);
            for (id, age_offset) in [("oldest", 0), ("middle", 1)] {
                state.insert(
                    id.to_owned(),
                    CorpusEntry {
                        identity: None,
                        stamp: FileStamp {
                            created: None,
                            modified: None,
                            len: 0,
                        },
                        offset: 0,
                        texts: vec![text.clone()],
                        bytes: cost,
                        last_used: age_offset,
                    },
                    cost * 2,
                );
            }
            assert_eq!(state.used_bytes, cost * 2);
            assert_eq!(state.entries.len(), 2);
            // Inserting a third entry evicts the least recently used ("oldest"), not MRU.
            state.insert(
                "newest".to_owned(),
                CorpusEntry {
                    identity: None,
                    stamp: FileStamp {
                        created: None,
                        modified: None,
                        len: 0,
                    },
                    offset: 0,
                    texts: vec![text.clone()],
                    bytes: cost,
                    last_used: 0,
                },
                cost * 2,
            );
            assert_eq!(state.entries.len(), 2);
            assert!(state.used_bytes <= cost * 2);
            assert!(!state.entries.contains_key("oldest"));
            assert!(state.entries.contains_key("middle"));
            assert!(state.entries.contains_key("newest"));
        }

        // End-to-end: a session larger than the budget still matches the current query,
        // is not retained in the map, and does not evict retained entries.
        let huge_meta = store.create(r"C:\work").unwrap();
        let huge_text = format!("{} hugeword", "z".repeat(cost * 4));
        add_user(&store.files(&huge_meta.id).unwrap(), &huge_text);
        let hits =
            search_sessions_cancellable(&corpus, &store, &store.list().unwrap(), "hugeword", &CancelToken::new());
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].session_id, huge_meta.id);
        assert!(!lock_state(&corpus).entries.contains_key(&huge_meta.id));

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn concurrent_entry_points_share_one_in_flight_build() {
        let (root, store) = new_store("concurrent");
        for word in ["alpha_concurrent", "beta_concurrent"] {
            let meta = store.create(r"C:\work").unwrap();
            add_user(&store.files(&meta.id).unwrap(), word);
        }
        let corpus = Arc::new(SearchCorpus::default());
        let sessions = store.list().unwrap();
        let handles: Vec<_> = ["alpha_concurrent", "beta_concurrent", "concurrent"]
            .into_iter()
            .map(|query| {
                let corpus = Arc::clone(&corpus);
                let store = store.clone();
                let sessions = sessions.clone();
                std::thread::spawn(move || {
                    search_sessions_cancellable(&corpus, &store, &sessions, query, &CancelToken::new()).len()
                })
            })
            .collect();
        let mut counts: Vec<usize> = handles.into_iter().map(|handle| handle.join().unwrap()).collect();
        counts.sort_unstable();
        assert_eq!(counts, vec![1, 1, 2]);
        assert_eq!(corpus.opens.load(Ordering::Relaxed), 2);
        assert_eq!(store.list().unwrap().len(), sessions.len());

        let _ = std::fs::remove_dir_all(root);
    }
}
