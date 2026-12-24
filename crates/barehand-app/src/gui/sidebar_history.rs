//! The compact sidebar's history pages, ported from FreeHand PR #931.
//!
//! The compact sidebar keeps pinned rows uncapped and previews at most three loose conversations,
//! six sessions of each project and four projects. "View all" rows open pages inside the same
//! sidebar. Pages are a stack so a project opened from All projects returns to that page first.
//! The data is local, so paging is lazy rendering rather than a request. Search covers the whole
//! group, a settled query edits the list only, and a pending Back/Escape is applied on the next
//! frame so the outgoing surface can record the direction of its exit ghost.

use std::time::Duration;

use barehand_ui::motion;
use egui::{Id, Vec2};

pub(crate) const RECENT_CONVERSATIONS: usize = 3;
pub(crate) const RECENT_SESSIONS: usize = 6;
pub(crate) const RECENT_PROJECTS: usize = 4;
pub(crate) const HISTORY_PAGE_ROWS: usize = 60;
pub(crate) const HISTORY_LOAD_MORE_PX: f32 = 160.0;
pub(crate) const HISTORY_SEARCH_TYPING: f32 = 0.18;
/// The scheduled wake can arrive a few nanoseconds before the requested instant, and the debounce
/// is in text-entry time, not simulation time.
const SEARCH_EPSILON: f64 = 1e-6;

/// The local calendar buckets a session page uses. Barehand has no separate "asked" timestamp;
/// the recency timestamp already used for sorting is the same date a person would expect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HistoryPeriod {
    Today,
    Yesterday,
    Previous7Days,
    Earlier,
}

/// Turn a local `YYYY-MM-DD` from the platform into a day count so date buckets do not depend on
/// a fixed UTC offset (and therefore stay correct across daylight-saving changes).
pub(crate) fn local_day_number(unix_seconds: f64) -> Option<i64> {
    let date = barehand_platform::system::local_date(unix_seconds);
    date_day_number(&date)
}

fn date_day_number(date: &str) -> Option<i64> {
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Howard Hinnant's days-from-civil conversion, with March as the start of the year so leap
    // days fall at the end.
    let year = year - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_from_march = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_from_march + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era - 719_468)
}

pub(crate) fn history_period(updated: f64, now: f64) -> HistoryPeriod {
    let (Some(updated), Some(now)) = (local_day_number(updated), local_day_number(now)) else {
        return HistoryPeriod::Earlier;
    };
    match now - updated {
        days if days <= 0 => HistoryPeriod::Today,
        1 => HistoryPeriod::Yesterday,
        days if days <= 7 => HistoryPeriod::Previous7Days,
        _ => HistoryPeriod::Earlier,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PageKind {
    Conversations,
    Sessions,
    Projects,
}

/// What gets keyboard focus when a page or the compact list returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FocusToken {
    Back(u64),
    ViewAll { kind: PageKind, project: Option<String> },
    Project(String),
}

/// Which state change the next frame must apply. Navigation is deferred by one frame so the
/// surface that is leaving can be remembered with the direction of its exit.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Intent {
    Push {
        kind: PageKind,
        project: Option<String>,
        opened_from: FocusToken,
    },
    Pop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NavChange {
    Push(u64),
    Pop(u64),
    Compact,
}

#[derive(Clone, Debug)]
pub(crate) struct Page {
    pub kind: PageKind,
    /// The configured project path for a Sessions page; the page is invalid if it disappears.
    pub project: Option<String>,
    pub query: String,
    /// Lowercase, trimmed query whose matches are in `matches`.
    pub applied_query: String,
    pub matches: Vec<String>,
    pub total: usize,
    pub pages: usize,
    pub scroll: f32,
    pub scroll_max: f32,
    pub list_revision: u64,
    pub serial: u64,
    pub source_generation: u64,
    pub pending_search_at: Option<f64>,
    /// The visible count before the latest appended batch, for its one entrance.
    pub more_previous: Option<usize>,
    /// The direction of the entrance currently running for the fixed header and scrolling list.
    pub header_sign: f32,
    pub list_sign: f32,
    opened_from: FocusToken,
}

impl Page {
    fn new(serial: u64, kind: PageKind, project: Option<String>, opened_from: FocusToken) -> Self {
        Self {
            kind,
            project,
            query: String::new(),
            applied_query: String::new(),
            matches: Vec::new(),
            total: 0,
            pages: 1,
            scroll: 0.0,
            scroll_max: 0.0,
            list_revision: 1,
            serial,
            source_generation: 0,
            pending_search_at: None,
            more_previous: None,
            header_sign: 1.0,
            list_sign: 1.0,
            opened_from,
        }
    }

    pub(crate) fn visible_rows(&self) -> usize {
        self.pages.saturating_mul(HISTORY_PAGE_ROWS).min(self.matches.len())
    }

    pub(crate) fn has_more(&self) -> bool {
        self.visible_rows() < self.matches.len()
    }

    pub(crate) fn load_more(&mut self) -> Option<usize> {
        if !self.has_more() {
            return None;
        }
        let previous = self.visible_rows();
        self.pages = self.pages.saturating_add(1);
        self.more_previous = Some(previous);
        Some(previous)
    }

    pub(crate) fn normalized_query(&self) -> String {
        self.query.trim().to_lowercase()
    }

    /// Called after an edit in the search field. The 180 ms debounce restarts on every keystroke.
    pub(crate) fn note_search_edit(&mut self, now: f64) {
        self.pending_search_at = (self.normalized_query() != self.applied_query).then_some(now);
    }

    pub(crate) fn search_due(&self, now: f64) -> bool {
        self.pending_search_at
            .is_some_and(|since| now + SEARCH_EPSILON >= since + f64::from(HISTORY_SEARCH_TYPING))
    }

    pub(crate) fn search_wait(&self, now: f64) -> Option<Duration> {
        let since = self.pending_search_at?;
        let left = f64::from(HISTORY_SEARCH_TYPING) - (now - since);
        (left > SEARCH_EPSILON).then(|| Duration::from_secs_f64(left))
    }

    /// Settle an edited query. A different query with the same result set keeps its loaded pages,
    /// scroll and list revision; only a real list replacement restarts the page.
    pub(crate) fn settle_search(&mut self, matches: Vec<String>) -> bool {
        let changed = matches != self.matches;
        self.matches = matches;
        self.applied_query = self.normalized_query();
        self.pending_search_at = None;
        if changed {
            self.pages = 1;
            self.scroll = 0.0;
            self.scroll_max = 0.0;
            self.more_previous = None;
            self.list_revision = self.list_revision.wrapping_add(1);
            self.list_sign = 1.0;
        }
        changed
    }

    /// Live metadata changes replace rows in place. Loaded pages and scroll stay where they were
    /// even when the list momentarily shrinks, so a returning row does not lose the reader's place.
    pub(crate) fn refresh_matches(&mut self, generation: u64, matches: Vec<String>, total: usize) -> bool {
        if self.source_generation == generation {
            return false;
        }
        self.source_generation = generation;
        let changed = self.matches != matches || self.total != total;
        self.matches = matches;
        self.total = total;
        if changed {
            self.more_previous = None;
        }
        changed
    }

    pub(crate) fn clamp_scroll(&mut self) {
        self.scroll = self.scroll.min(self.scroll_max).max(0.0);
    }
}

/// The stack plus the page-local state that must survive Back.
#[derive(Default)]
pub(crate) struct State {
    pages: Vec<Page>,
    saved_compact_scroll: f32,
    next_serial: u64,
    pending: Option<Intent>,
    compact_enter: Option<f32>,
    compact_scroll_restore: Option<f32>,
    focus: Option<FocusToken>,
    pub ime_composing: bool,
}

impl State {
    pub(crate) fn is_open(&self) -> bool {
        !self.pages.is_empty()
    }

    pub(crate) fn current(&self) -> Option<&Page> {
        self.pages.last()
    }

    pub(crate) fn current_mut(&mut self) -> Option<&mut Page> {
        self.pages.last_mut()
    }

    #[cfg(test)]
    pub(crate) fn depth(&self) -> usize {
        self.pages.len()
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn pending_pop(&self) -> bool {
        matches!(self.pending, Some(Intent::Pop))
    }

    /// The offset a surface leaving this frame must be remembered with. A deeper page floats up
    /// with the rest of the outgoing content; going back sends the current page down.
    pub(crate) fn exit_offset(&self) -> Vec2 {
        Vec2::new(
            0.0,
            if self.pending_pop() {
                motion::RISE_FROM
            } else {
                -motion::RISE_FROM
            },
        )
    }

    /// A View all row asked for a page. The compact scroll is captured only at the root.
    pub(crate) fn request_push(
        &mut self,
        kind: PageKind,
        project: Option<String>,
        opened_from: FocusToken,
        compact_scroll: f32,
    ) -> bool {
        if self.pending.is_some() {
            return false;
        }
        if self.pages.is_empty() {
            self.saved_compact_scroll = compact_scroll;
        }
        self.pending = Some(Intent::Push {
            kind,
            project,
            opened_from,
        });
        true
    }

    pub(crate) fn request_pop(&mut self) -> bool {
        if self.pages.is_empty() || self.pending.is_some() {
            return false;
        }
        self.pending = Some(Intent::Pop);
        true
    }

    pub(crate) fn apply_pending(&mut self) -> Option<NavChange> {
        match self.pending.take()? {
            Intent::Push {
                kind,
                project,
                opened_from,
            } => {
                let serial = self.next_serial;
                self.next_serial = self.next_serial.wrapping_add(1);
                self.pages.push(Page::new(serial, kind, project, opened_from));
                self.focus = Some(FocusToken::Back(serial));
                self.compact_enter = None;
                self.compact_scroll_restore = None;
                Some(NavChange::Push(serial))
            }
            Intent::Pop => {
                let popped = self.pages.pop()?;
                self.focus = Some(popped.opened_from);
                if self.pages.is_empty() {
                    self.compact_enter = Some(-1.0);
                    self.compact_scroll_restore = Some(self.saved_compact_scroll);
                    Some(NavChange::Compact)
                } else {
                    if let Some(page) = self.pages.last_mut() {
                        page.header_sign = -1.0;
                        page.list_sign = -1.0;
                    }
                    Some(NavChange::Pop(popped.serial))
                }
            }
        }
    }

    /// A full-page "View all" returned to the parent. Its next painted frame enters from above.
    pub(crate) fn apply_due_search(&mut self, now: f64, matches: impl FnOnce(&str) -> Vec<String>) -> bool {
        if self.pending.is_some() {
            return false;
        }
        let Some(page) = self.pages.last_mut() else {
            return false;
        };
        if !page.search_due(now) {
            return false;
        }
        let normalized = page.normalized_query();
        let matches = matches(&normalized);
        page.settle_search(matches)
    }

    pub(crate) fn compact_enter_sign(&mut self) -> Option<f32> {
        self.compact_enter.take()
    }

    pub(crate) fn take_compact_scroll_restore(&mut self) -> Option<f32> {
        self.compact_scroll_restore.take()
    }

    pub(crate) fn take_focus(&mut self) -> Option<FocusToken> {
        self.focus.take()
    }

    /// Drop the history stack, for example when the global session search replaces the sidebar.
    pub(crate) fn clear(&mut self) {
        self.pages.clear();
        self.pending = None;
        self.focus = None;
        self.compact_enter = None;
        self.compact_scroll_restore = None;
    }

    /// Drop the first page whose project disappeared and every page below it. The page that
    /// remains, or the compact list, receives focus where the dropped page came from.
    pub(crate) fn retain_projects(&mut self, valid: impl Fn(&str) -> bool) -> bool {
        let Some(index) = self.pages.iter().position(|page| {
            page.kind == PageKind::Sessions && page.project.as_deref().is_none_or(|path| !valid(path))
        }) else {
            return false;
        };
        let removed = self.pages.remove(index);
        self.pages.truncate(index);
        self.pending = None;
        if let Some(parent) = self.pages.last_mut() {
            self.focus = Some(FocusToken::Back(parent.serial));
            parent.header_sign = -1.0;
            parent.list_sign = -1.0;
        } else {
            self.focus = Some(removed.opened_from);
            self.compact_enter = Some(-1.0);
            self.compact_scroll_restore = Some(self.saved_compact_scroll);
        }
        true
    }
}

/// The compact preview: the first `limit` rows, with the current row taking the last slot when it
/// would otherwise fall outside the preview. The list never grows past the limit.
pub(crate) fn recent_indices<T>(items: &[T], limit: usize, selected: impl Fn(&T) -> bool) -> Vec<usize> {
    let count = limit.min(items.len());
    let mut indices: Vec<usize> = (0..count).collect();
    if count == 0 {
        return indices;
    }
    if let Some(current) = items.iter().position(selected)
        && current >= count
    {
        indices[count - 1] = current;
    }
    indices
}

/// Search is over the full in-memory group, before the 60-row render slice. Titles are matched
/// case-insensitively; archived rows never enter the group because SidebarRows already excludes them.
pub(crate) fn filter_history_ids_iter<'a>(
    items: impl IntoIterator<Item = (&'a str, &'a str)>,
    query: &str,
) -> Vec<String> {
    let needle = query.trim().to_lowercase();
    items
        .into_iter()
        .filter(|(_, title)| needle.is_empty() || title.to_lowercase().contains(&needle))
        .map(|(id, _)| id.to_owned())
        .collect()
}

#[cfg(test)]
pub(crate) fn filter_history_ids(items: &[(String, String)], query: &str) -> Vec<String> {
    filter_history_ids_iter(items.iter().map(|(id, title)| (id.as_str(), title.as_str())), query)
}

pub(crate) fn history_back_id(serial: u64) -> Id {
    Id::unique(("sidebar-history-back", serial))
}

pub(crate) fn history_search_id(serial: u64) -> Id {
    Id::unique(("sidebar-history-search", serial))
}

pub(crate) fn history_header_entrance_id(serial: u64) -> Id {
    Id::unique(("sidebar-history-header-enter", serial))
}

pub(crate) fn history_header_slide_id(serial: u64) -> Id {
    Id::unique(("sidebar-history-header-slide", serial))
}

pub(crate) fn history_list_entrance_id(serial: u64, revision: u64) -> Id {
    Id::unique(("sidebar-history-list-enter", serial, revision))
}

pub(crate) fn history_list_slide_id(serial: u64, revision: u64) -> Id {
    Id::unique(("sidebar-history-list-slide", serial, revision))
}

pub(crate) fn history_more_entrance_id(serial: u64, revision: u64, previous: usize) -> Id {
    Id::unique(("sidebar-history-more-enter", serial, revision, previous))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(count: usize) -> Vec<(String, String)> {
        (0..count)
            .map(|index| (format!("id-{index}"), format!("Conversation {index}")))
            .collect()
    }

    fn push(state: &mut State, kind: PageKind, project: Option<&str>, focus: FocusToken) {
        assert!(state.request_push(kind, project.map(str::to_owned), focus, 0.0));
        state.apply_pending().expect("the push applies on the next frame");
    }

    #[test]
    fn compact_previews_replace_the_last_slot_and_never_grow() {
        assert_eq!(RECENT_CONVERSATIONS, 3);
        assert_eq!(RECENT_SESSIONS, 6);
        assert_eq!(RECENT_PROJECTS, 4);
        let rows: Vec<u32> = (0..10).collect();
        assert_eq!(recent_indices(&rows, 3, |row| *row == 0), vec![0, 1, 2]);
        assert_eq!(recent_indices(&rows, 3, |row| *row == 8), vec![0, 1, 8]);
        assert_eq!(recent_indices(&rows, 4, |row| *row == 9), vec![0, 1, 2, 9]);
        assert_eq!(recent_indices(&rows[..2], 4, |row| *row == 1), vec![0, 1]);
        assert!(recent_indices::<u32>(&[], 3, |_| true).is_empty());
        assert!(recent_indices(&rows, 0, |_| true).is_empty());
    }

    #[test]
    fn search_reaches_past_the_first_page_and_trims_case() {
        let mut rows = items(140);
        rows[133].1 = "An Older Title".to_owned();
        let found = filter_history_ids(&rows, "  OLDER title ");
        assert_eq!(found, vec!["id-133"]);
        assert_eq!(filter_history_ids(&rows, "").len(), rows.len());
        assert!(filter_history_ids(&rows, "nothing-matches").is_empty());
    }

    #[test]
    fn query_debounce_bumps_only_a_changed_result_set() {
        let mut state = State::default();
        push(
            &mut state,
            PageKind::Conversations,
            None,
            FocusToken::ViewAll {
                kind: PageKind::Conversations,
                project: None,
            },
        );
        let page = state.current_mut().unwrap();
        let base = filter_history_ids(&items(75), "");
        assert!(page.refresh_matches(1, base.clone(), base.len()));
        page.note_search_edit(10.0);
        page.query = "Conversation 6".to_owned();
        page.note_search_edit(10.0);
        assert!(!page.search_due(10.17));
        assert!(page.search_due(10.18));
        let found = filter_history_ids(&items(75), "Conversation 6");
        let revision = page.list_revision;
        assert!(page.settle_search(found.clone()));
        assert_eq!(page.list_revision, revision + 1);
        assert_eq!(page.pages, 1);
        assert_eq!(page.scroll, 0.0);
        assert_eq!(page.applied_query, "conversation 6");

        // A second query with the same result set must not restart the page.
        page.pages = 2;
        page.scroll = 120.0;
        page.query = "conversation 6 ".to_owned();
        page.note_search_edit(11.0);
        let revision = page.list_revision;
        assert!(!page.settle_search(found));
        assert_eq!(page.list_revision, revision);
        assert_eq!(page.pages, 2);
        assert_eq!(page.scroll, 120.0);
    }

    #[test]
    fn loading_more_appends_sixty_per_batch_and_records_one_entrance() {
        assert_eq!(HISTORY_PAGE_ROWS, 60);
        assert_eq!(HISTORY_LOAD_MORE_PX, 160.0);
        let mut state = State::default();
        push(
            &mut state,
            PageKind::Sessions,
            Some("project-path"),
            FocusToken::Project("project-path".to_owned()),
        );
        let page = state.current_mut().unwrap();
        let matches = items(130).into_iter().map(|(id, _)| id).collect();
        page.refresh_matches(1, matches, 130);
        assert_eq!(page.visible_rows(), 60);
        assert!(page.has_more());
        let revision = page.list_revision;
        assert_eq!(page.load_more(), Some(60));
        assert_eq!(page.visible_rows(), 120);
        assert_eq!(page.more_previous, Some(60));
        assert_eq!(page.pages, 2);
        assert_eq!(page.list_revision, revision);
        assert_eq!(page.load_more(), Some(120));
        assert_eq!(page.visible_rows(), 130);
        assert_eq!(page.pages, 3);
        assert_eq!(page.load_more(), None);
        assert_eq!(page.pages, 3);
    }

    #[test]
    fn live_metadata_refresh_preserves_loaded_pages_scroll_and_revision() {
        let mut rows = items(130);
        let mut state = State::default();
        push(
            &mut state,
            PageKind::Conversations,
            None,
            FocusToken::ViewAll {
                kind: PageKind::Conversations,
                project: None,
            },
        );
        let page = state.current_mut().unwrap();
        page.refresh_matches(1, rows.iter().map(|(id, _)| id.clone()).collect(), rows.len());
        page.load_more();
        page.scroll = 240.0;
        let revision = page.list_revision;
        rows[0].1 = "Renamed".to_owned();
        let same_ids: Vec<String> = rows.iter().map(|(id, _)| id.clone()).collect();
        assert!(!page.refresh_matches(2, same_ids.clone(), rows.len()));
        assert_eq!(page.list_revision, revision);
        assert_eq!(page.pages, 2);
        assert_eq!(page.scroll, 240.0);
        let single = vec!["id-9".to_owned()];
        assert!(page.refresh_matches(3, single, rows.len()));
        assert_eq!(page.list_revision, revision);
        assert_eq!(page.pages, 2);
        assert_eq!(page.scroll, 240.0);
        assert_eq!(page.visible_rows(), 1);
    }

    #[test]
    fn nested_pages_restore_query_pages_scroll_and_focus() {
        let mut state = State::default();
        push(
            &mut state,
            PageKind::Projects,
            None,
            FocusToken::ViewAll {
                kind: PageKind::Projects,
                project: None,
            },
        );
        {
            let page = state.current_mut().unwrap();
            page.query = "work".to_owned();
            page.note_search_edit(1.0);
            page.settle_search(vec!["work".to_owned()]);
            page.pages = 2;
            page.scroll = 88.0;
        }
        assert!(state.request_push(
            PageKind::Sessions,
            Some("work".to_owned()),
            FocusToken::Project("work".to_owned()),
            0.0,
        ));
        assert_eq!(state.apply_pending(), Some(NavChange::Push(1)));
        state.current_mut().unwrap().scroll = 310.0;
        assert!(state.request_pop());
        assert_eq!(state.apply_pending(), Some(NavChange::Pop(1)));
        {
            let page = state.current().unwrap();
            assert_eq!(page.kind, PageKind::Projects);
            assert_eq!(page.query, "work");
            assert_eq!(page.pages, 2);
            assert_eq!(page.scroll, 88.0);
            assert_eq!(page.header_sign, -1.0);
            assert_eq!(page.list_sign, -1.0);
        }
        assert_eq!(state.take_focus(), Some(FocusToken::Project("work".to_owned())));
        assert!(state.request_pop());
        assert_eq!(state.apply_pending(), Some(NavChange::Compact));
        assert!(state.current().is_none());
        assert_eq!(
            state.take_focus(),
            Some(FocusToken::ViewAll {
                kind: PageKind::Projects,
                project: None
            })
        );
        assert_eq!(state.compact_enter_sign(), Some(-1.0));
    }

    #[test]
    fn view_all_saves_the_compact_scroll_and_back_restores_it() {
        let mut state = State::default();
        assert!(state.request_push(
            PageKind::Conversations,
            None,
            FocusToken::ViewAll {
                kind: PageKind::Conversations,
                project: None,
            },
            145.0,
        ));
        state.apply_pending();
        assert!(state.request_pop());
        state.apply_pending();
        assert_eq!(state.take_compact_scroll_restore(), Some(145.0));
        assert_eq!(state.compact_enter_sign(), Some(-1.0));
    }

    #[test]
    fn pending_push_and_pop_ask_for_opposite_exit_ghosts() {
        let mut state = State::default();
        assert!(state.request_push(
            PageKind::Conversations,
            None,
            FocusToken::ViewAll {
                kind: PageKind::Conversations,
                project: None
            },
            0.0,
        ));
        assert_eq!(state.exit_offset(), Vec2::new(0.0, -motion::RISE_FROM));
        state.apply_pending();
        assert!(state.request_pop());
        assert_eq!(state.exit_offset(), Vec2::new(0.0, motion::RISE_FROM));
        state.apply_pending();
        assert_eq!(state.exit_offset(), Vec2::new(0.0, -motion::RISE_FROM));
    }

    #[test]
    fn history_ids_keep_the_header_live_while_the_list_revision_changes() {
        assert_eq!(
            history_header_entrance_id(7),
            history_header_entrance_id(7),
            "the header keeps one entrance for the life of its page"
        );
        assert_ne!(
            history_list_entrance_id(7, 1),
            history_list_entrance_id(7, 2),
            "a replaced list gets a fresh entrance"
        );
        assert_ne!(
            history_more_entrance_id(7, 1, 60),
            history_more_entrance_id(7, 1, 120),
            "each appended batch gets its own one-shot entrance"
        );
    }

    #[test]
    fn the_history_arrival_uses_the_shared_non_linear_slide_clock() {
        let at = |milliseconds: f32| motion::ease(milliseconds / (motion::SLIDE_SECONDS * 1000.0));
        assert_eq!(motion::SLIDE_SECONDS, 0.18);
        assert_eq!(motion::RISE_FROM, 6.0);
        assert_eq!(HISTORY_SEARCH_TYPING, 0.18);
        assert!(at(45.0) > 0.7 && at(45.0) < 0.8, "45 ms is not linear");
        assert!(at(90.0) > 0.9, "the curve is front-loaded");
        assert!(at(135.0) > 0.98);
        assert_eq!(at(0.0), 0.0);
        assert_eq!(at(180.0), 1.0);
    }

    #[test]
    fn local_calendar_buckets_respect_day_boundaries() {
        assert_eq!(date_day_number("2026-12-22"), date_day_number("2026-12-22"));
        assert_eq!(
            date_day_number("2026-12-23").unwrap() - date_day_number("2026-12-22").unwrap(),
            1
        );
        assert_eq!(
            date_day_number("2027-01-01").unwrap() - date_day_number("2026-12-31").unwrap(),
            1
        );
        assert_eq!(
            date_day_number("2026-03-01").unwrap() - date_day_number("2026-02-28").unwrap(),
            1
        );
        assert_eq!(date_day_number("2026-13-01"), None);
        assert_eq!(date_day_number("not-a-date"), None);
    }

    #[test]
    fn a_disappearing_project_page_falls_back_to_its_parent() {
        let mut state = State::default();
        push(
            &mut state,
            PageKind::Projects,
            None,
            FocusToken::ViewAll {
                kind: PageKind::Projects,
                project: None,
            },
        );
        assert!(state.request_push(
            PageKind::Sessions,
            Some("gone".to_owned()),
            FocusToken::Project("gone".to_owned()),
            0.0,
        ));
        state.apply_pending();
        assert!(state.retain_projects(|path| path != "gone"));
        assert_eq!(state.depth(), 1);
        assert_eq!(state.current().unwrap().kind, PageKind::Projects);
        let serial = state.current().unwrap().serial;
        assert_eq!(state.take_focus(), Some(FocusToken::Back(serial)));
        assert_eq!(state.current().unwrap().header_sign, -1.0);

        assert!(!state.retain_projects(|_| true));
        // A Projects page has no project condition of its own.
        assert_eq!(state.depth(), 1);

        let mut root = State::default();
        push(
            &mut root,
            PageKind::Sessions,
            Some("gone"),
            FocusToken::ViewAll {
                kind: PageKind::Sessions,
                project: Some("gone".to_owned()),
            },
        );
        assert!(root.retain_projects(|_| false));
        assert!(root.current().is_none());
        assert_eq!(
            root.take_focus(),
            Some(FocusToken::ViewAll {
                kind: PageKind::Sessions,
                project: Some("gone".to_owned())
            })
        );
    }
}
