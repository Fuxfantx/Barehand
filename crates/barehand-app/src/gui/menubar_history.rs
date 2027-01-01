//! Menubar navigation, debounced search and viewport geometry for local history.

use std::collections::HashSet;
use std::time::Duration;

use barehand_ui::motion;
use egui::{Id, Vec2};

pub(crate) const HISTORY_PAGE_ROWS: usize = 60;
pub(crate) const HISTORY_LOAD_MORE_PX: f32 = 160.0;
pub(crate) const PERIOD_HEIGHT: f32 = 30.0;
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

/// `today` is a local calendar day, never egui's elapsed animation time.
pub(crate) fn history_period(updated: f64, today: Option<i64>) -> HistoryPeriod {
    let (Some(updated), Some(now)) = (barehand_platform::system::local_day_number(updated), today) else {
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

/// Capture the opener even for a pointer click: a later Escape still needs its row id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NavSource {
    id: Id,
    pub transfer_focus: bool,
}

impl NavSource {
    pub(crate) fn keyboard(id: Id) -> Self {
        Self {
            id,
            transfer_focus: true,
        }
    }

    pub(crate) fn clicked(response: &egui::Response) -> Option<Self> {
        // `clicked` includes Enter, Space and accessibility actions; `clicked_by` does not.
        response.clicked().then(|| Self {
            id: response.id,
            transfer_focus: !response.clicked_by(egui::PointerButton::Primary),
        })
    }
}

/// Which state change the next frame must apply. Navigation is deferred by one frame so the
/// surface that is leaving can be remembered with the direction of its exit.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Intent {
    Push {
        kind: PageKind,
        project: Option<String>,
        source: NavSource,
    },
    Pop {
        restore_focus: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NavChange {
    Push(u64),
    Pop(u64),
    Compact,
}

/// Stable keys, never viewport slots. The open conversation remains independent
/// of a temporary selection, so extending it cannot switch drafts or mark rows read.
#[derive(Clone, Debug, Default)]
pub(crate) struct Selection {
    pub ids: HashSet<String>,
    anchor: Option<String>,
}

impl Selection {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn highlighted(&self, id: &str, current: bool) -> bool {
        if self.ids.is_empty() {
            current
        } else {
            self.ids.contains(id)
        }
    }

    pub fn reconcile<'a>(&mut self, order: impl Iterator<Item = &'a str> + Clone) {
        if self
            .anchor
            .as_ref()
            .is_some_and(|key| !order.clone().any(|id| id == key))
        {
            self.anchor = None;
        }
        if !self.ids.is_empty() {
            self.ids = order.filter_map(|id| self.ids.take(id)).collect();
        }
    }

    /// Returns true when the gesture replaces ordinary activation.
    pub fn select<'a>(
        &mut self,
        id: &str,
        modifiers: egui::Modifiers,
        order: impl Iterator<Item = &'a str> + Clone,
        current: Option<&str>,
    ) -> bool {
        if modifiers.shift {
            let anchor = self.anchor.as_deref().or(current);
            let Some(to) = order.clone().position(|key| key == id) else {
                return true;
            };
            let from = order.clone().position(|key| Some(key) == anchor).unwrap_or(to);
            if !modifiers.ctrl {
                self.ids.clear();
            }
            if self.anchor.is_none() {
                self.anchor = order.clone().nth(from).map(str::to_owned);
            }
            for key in order.skip(from.min(to)).take(from.abs_diff(to) + 1) {
                if !self.ids.contains(key) {
                    self.ids.insert(key.to_owned());
                }
            }
        } else if modifiers.ctrl {
            if self.ids.is_empty()
                && let Some(anchor) = self.anchor.take()
            {
                self.ids.insert(anchor);
            }
            if !self.ids.remove(id) {
                self.ids.insert(id.to_owned());
            }
            self.anchor = (!self.ids.is_empty()).then(|| id.to_owned());
        } else {
            self.clear();
            self.anchor = Some(id.to_owned());
            return false;
        }
        true
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Page {
    pub selection: Selection,
    pub kind: PageKind,
    /// The configured project path for a Sessions page; the page is invalid if it disappears.
    pub project: Option<String>,
    pub query: String,
    /// Lowercase, trimmed query whose matches are in `matches`.
    pub applied_query: String,
    /// Indices in the ordered group at `source_generation`, not copies of the session ids.
    pub matches: Vec<usize>,
    /// Store the start of each run, not a heading for every row. Activity sorting
    /// can put the same calendar period in several discontiguous runs.
    headings: Vec<(usize, HistoryPeriod)>,
    classified: usize,
    period_day: Option<i64>,
    pub focus_after_scroll: Option<Id>,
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
    opened_from: Id,
}

impl Page {
    fn new(serial: u64, kind: PageKind, project: Option<String>, opened_from: Id) -> Self {
        Self {
            kind,
            selection: Selection::default(),
            project,
            query: String::new(),
            applied_query: String::new(),
            matches: Vec::new(),
            headings: Vec::new(),
            classified: 0,
            period_day: None,
            focus_after_scroll: None,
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

    pub(crate) fn prepare_periods(&mut self, now: f64, updated: impl Fn(usize) -> f64) {
        let day = barehand_platform::system::local_day_number(now);
        let count = self.visible_rows();
        if self.period_day != day || self.classified > count {
            self.classified = 0;
            self.period_day = day;
        }
        if self.classified == 0 {
            self.headings.clear();
        }
        for at in self.classified..count {
            let period = history_period(updated(self.matches[at]), day);
            if self.headings.last().is_none_or(|&(_, previous)| previous != period) {
                self.headings.push((at, period));
            }
        }
        self.classified = count;
    }

    pub(crate) fn period(&self, at: usize) -> HistoryPeriod {
        if self.kind == PageKind::Projects {
            return HistoryPeriod::Today;
        }
        self.headings[self.headings.partition_point(|&(start, _)| start <= at) - 1].1
    }

    /// Content coordinate before the heading (if any) of row `at`. The coordinate
    /// one past the loaded prefix is the exact extent even when no row was painted.
    pub(crate) fn top(&self, at: usize, row_height: f32) -> f32 {
        let headings = if self.kind == PageKind::Projects {
            usize::from(at > 0)
        } else {
            self.headings.partition_point(|&(start, _)| start < at)
        };
        at as f32 * row_height + headings as f32 * PERIOD_HEIGHT
    }

    pub(crate) fn paint_range(&self, row_height: f32, viewport: f32) -> std::ops::Range<usize> {
        let count = self.visible_rows();
        let mut lo = 0;
        let mut hi = count;
        while lo < hi {
            let mid = lo.midpoint(hi);
            if self.top(mid + 1, row_height) <= self.scroll {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        // Headings only add height. One extra row on each side covers a fractional
        // edge and an entering row's motion, including the last row before a heading.
        let span = (viewport.max(0.0) / row_height).ceil() as usize;
        lo.saturating_sub(1)..lo.saturating_add(span).saturating_add(2).min(count)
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
            .is_some_and(|since| now + SEARCH_EPSILON >= since + f64::from(motion::SEARCH_TYPING_SECONDS))
    }

    pub(crate) fn search_wait(&self, now: f64) -> Option<Duration> {
        let since = self.pending_search_at?;
        let left = f64::from(motion::SEARCH_TYPING_SECONDS) - (now - since);
        (left > SEARCH_EPSILON).then(|| Duration::from_secs_f64(left))
    }

    /// Settle an edited query. A different query with the same result set keeps its loaded pages,
    /// scroll and list revision; only a real list replacement restarts the page.
    pub(crate) fn settle_search(&mut self, matches: Vec<usize>) -> bool {
        let changed = matches != self.matches;
        self.matches = matches;
        self.applied_query = self.normalized_query();
        self.pending_search_at = None;
        self.classified = 0;
        if changed {
            self.selection.clear();
            self.focus_after_scroll = None;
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
    pub(crate) fn refresh_matches(&mut self, generation: u64, matches: Vec<usize>, total: usize) -> bool {
        if self.source_generation == generation {
            return false;
        }
        self.source_generation = generation;
        self.classified = 0;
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

    /// Clamp against the full loaded extent *before* resolving the viewport. A batch
    /// removal can otherwise paint one frame entirely beyond the last surviving row.
    pub(crate) fn measure_scroll(&mut self, row_height: f32, viewport: f32) {
        self.scroll_max = (self.top(self.visible_rows(), row_height) - viewport.max(1.0)).max(0.0);
        self.clamp_scroll();
    }

    pub(crate) fn reveal_row(&mut self, viewport: egui::Rect, row: egui::Rect, id: Id) {
        let delta = if row.top() < viewport.top() {
            row.top() - viewport.top()
        } else {
            (row.bottom() - viewport.bottom()).max(0.0)
        };
        if delta != 0.0 {
            self.scroll += delta;
            self.clamp_scroll();
            self.focus_after_scroll = Some(id);
        }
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
    focus: Option<Id>,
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
        matches!(self.pending, Some(Intent::Pop { .. }))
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
        source: NavSource,
        compact_scroll: f32,
    ) -> bool {
        if self.pending.is_some() {
            return false;
        }
        if self.pages.is_empty() {
            self.saved_compact_scroll = compact_scroll;
        }
        self.pending = Some(Intent::Push { kind, project, source });
        true
    }

    pub(crate) fn request_pop(&mut self, restore_focus: bool) -> bool {
        if self.pages.is_empty() || self.pending.is_some() {
            return false;
        }
        self.pending = Some(Intent::Pop { restore_focus });
        true
    }

    pub(crate) fn apply_pending(&mut self) -> Option<NavChange> {
        match self.pending.take()? {
            Intent::Push { kind, project, source } => {
                let serial = self.next_serial;
                self.next_serial = self.next_serial.wrapping_add(1);
                self.pages.push(Page::new(serial, kind, project, source.id));
                self.focus = source.transfer_focus.then(|| history_back_id(serial));
                self.compact_enter = None;
                self.compact_scroll_restore = None;
                Some(NavChange::Push(serial))
            }
            Intent::Pop { restore_focus } => {
                let popped = self.pages.pop()?;
                self.focus = restore_focus.then_some(popped.opened_from);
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

    pub(crate) fn compact_enter_sign(&mut self) -> Option<f32> {
        self.compact_enter.take()
    }

    pub(crate) fn take_compact_scroll_restore(&mut self) -> Option<f32> {
        self.compact_scroll_restore.take()
    }

    pub(crate) fn take_focus(&mut self) -> Option<Id> {
        self.focus.take()
    }

    /// Drop the history stack, for example when the global session search replaces the menu.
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
            self.focus = Some(history_back_id(parent.serial));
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
pub(crate) fn recent_indices(
    len: usize,
    limit: usize,
    selected: Option<usize>,
) -> impl ExactSizeIterator<Item = usize> {
    let count = limit.min(len);
    let last = selected.filter(|&at| (count..len).contains(&at));
    (0..count).map(move |at| if at + 1 == count { last.unwrap_or(at) } else { at })
}

/// Search is over the full in-memory group, before the 60-row render slice. Titles are matched
/// case-insensitively; archived rows never enter the group because MenubarRows already excludes them.
pub(crate) fn filter_indices<'a>(items: impl ExactSizeIterator<Item = &'a str>, query: &str) -> Vec<usize> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return (0..items.len()).collect();
    }
    items
        .enumerate()
        .filter_map(|(i, title)| super::search::contains_lower(title, &needle).then_some(i))
        .collect()
}

#[cfg(test)]
fn filter_history_ids(items: &[(String, String)], query: &str) -> Vec<usize> {
    filter_indices(items.iter().map(|(_, title)| title.as_str()), query)
}

pub(crate) fn history_back_id(serial: u64) -> Id {
    Id::unique(("menubar-history-back", serial))
}

pub(crate) fn history_search_id(serial: u64) -> Id {
    Id::unique(("menubar-history-search", serial))
}

pub(crate) fn history_header_entrance_id(serial: u64) -> Id {
    Id::unique(("menubar-history-header-enter", serial))
}

pub(crate) fn history_header_slide_id(serial: u64) -> Id {
    Id::unique(("menubar-history-header-slide", serial))
}

pub(crate) fn history_list_entrance_id(serial: u64, revision: u64) -> Id {
    Id::unique(("menubar-history-list-enter", serial, revision))
}

pub(crate) fn history_list_slide_id(serial: u64, revision: u64) -> Id {
    Id::unique(("menubar-history-list-slide", serial, revision))
}

pub(crate) fn history_more_entrance_id(serial: u64, revision: u64, previous: usize) -> Id {
    Id::unique(("menubar-history-more-enter", serial, revision, previous))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_follows_keys_through_filtered_ranges_reordering_and_paging() {
        use egui::Modifiers as M;
        let keys: Vec<_> = (0..135).map(|n| format!("s-{n}")).collect();
        let order = keys.iter().map(String::as_str).step_by(2);
        let mut s = Selection::default();
        assert!(!s.select("s-128", M::NONE, order.clone(), None));
        assert!(s.select("s-0", M::SHIFT, order.clone(), None));
        assert_eq!(s.ids.len(), 65);
        assert!(!s.ids.contains("s-3"));
        s.select("s-124", M::SHIFT, order.clone(), None);
        assert_eq!(s.ids.len(), 3);
        s.select("s-126", M::CTRL, order.clone(), None);
        assert!(!s.ids.contains("s-126"));
        s.select("s-132", M::CTRL | M::SHIFT, order.clone(), None);
        assert_eq!(s.ids.len(), 5);
        s.reconcile(["s-130", "s-1", "s-128"].into_iter());
        assert_eq!(s.ids, HashSet::from(["s-130".into(), "s-128".into()]));
        s.select("s-4", M::SHIFT, order, Some("s-8"));
        assert_eq!(s.ids.len(), 3);
        assert!(s.ids.contains("s-6"));
    }

    fn items(count: usize) -> Vec<(String, String)> {
        (0..count)
            .map(|index| (format!("id-{index}"), format!("Conversation {index}")))
            .collect()
    }

    fn push(state: &mut State, kind: PageKind, project: Option<&str>, id: Id) {
        assert!(state.request_push(kind, project.map(str::to_owned), NavSource::keyboard(id), 0.0));
        state.apply_pending().expect("the push applies on the next frame");
    }

    #[test]
    fn compact_previews_replace_the_last_slot_and_never_grow() {
        let defaults = barehand_core::config::MenubarLimits::default();
        assert_eq!(
            (defaults.conversations, defaults.sessions, defaults.projects),
            (3, 6, 4)
        );
        assert!(recent_indices(10, 3, Some(0)).eq([0, 1, 2]));
        assert!(recent_indices(10, 3, Some(8)).eq([0, 1, 8]));
        assert!(recent_indices(10, 4, Some(9)).eq([0, 1, 2, 9]));
        assert!(recent_indices(2, 4, Some(1)).eq([0, 1]));
        assert!(recent_indices(2, 4, Some(3)).eq([0, 1]));
        assert_eq!(recent_indices(0, 3, None).len(), 0);
        assert_eq!(recent_indices(10, 0, Some(5)).len(), 0);
    }

    #[test]
    fn search_reaches_past_the_first_page_and_trims_case() {
        let mut rows = items(140);
        rows[133].1 = "An Older Title".to_owned();
        let found = filter_history_ids(&rows, "  OLDER title ");
        assert_eq!(found, vec![133]);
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
            Id::unique("all-conversations"),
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
            Id::unique("project-path"),
        );
        let page = state.current_mut().unwrap();
        let matches = (0..130).collect();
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
            Id::unique("all-conversations"),
        );
        let page = state.current_mut().unwrap();
        page.refresh_matches(1, filter_history_ids(&rows, ""), rows.len());
        page.load_more();
        page.scroll = 240.0;
        let revision = page.list_revision;
        rows[0].1 = "Renamed".to_owned();
        assert!(!page.refresh_matches(2, filter_history_ids(&rows, ""), rows.len()));
        assert_eq!(page.list_revision, revision);
        assert_eq!(page.pages, 2);
        assert_eq!(page.scroll, 240.0);
        let single = vec![9];
        assert!(page.refresh_matches(3, single, rows.len()));
        assert_eq!(page.list_revision, revision);
        assert_eq!(page.pages, 2);
        assert_eq!(page.scroll, 240.0);
        assert_eq!(page.visible_rows(), 1);
    }

    #[test]
    fn nested_pages_restore_query_pages_scroll_and_focus() {
        let mut state = State::default();
        push(&mut state, PageKind::Projects, None, Id::unique("all-projects"));
        {
            let page = state.current_mut().unwrap();
            page.query = "work".to_owned();
            page.note_search_edit(1.0);
            page.settle_search(vec![0]);
            page.pages = 2;
            page.scroll = 88.0;
        }
        assert!(state.request_push(
            PageKind::Sessions,
            Some("work".to_owned()),
            NavSource::keyboard(Id::unique("work")),
            0.0,
        ));
        assert_eq!(state.apply_pending(), Some(NavChange::Push(1)));
        state.current_mut().unwrap().scroll = 310.0;
        assert!(state.request_pop(true));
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
        assert_eq!(state.take_focus(), Some(Id::unique("work")));
        assert!(state.request_pop(true));
        assert_eq!(state.apply_pending(), Some(NavChange::Compact));
        assert!(state.current().is_none());
        assert_eq!(state.take_focus(), Some(Id::unique("all-projects")));
        assert_eq!(state.compact_enter_sign(), Some(-1.0));
    }

    #[test]
    fn view_all_saves_the_compact_scroll_and_back_restores_it() {
        let mut state = State::default();
        assert!(state.request_push(
            PageKind::Conversations,
            None,
            NavSource::keyboard(Id::unique("all-conversations")),
            145.0,
        ));
        state.apply_pending();
        assert!(state.request_pop(true));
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
            NavSource::keyboard(Id::unique("all-conversations")),
            0.0,
        ));
        assert_eq!(state.exit_offset(), Vec2::new(0.0, -motion::RISE_FROM));
        state.apply_pending();
        assert!(state.request_pop(true));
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
        assert_eq!(motion::SEARCH_TYPING_SECONDS, 0.18);
        assert!(at(45.0) > 0.7 && at(45.0) < 0.8, "45 ms is not linear");
        assert!(at(90.0) > 0.9, "the curve is front-loaded");
        assert!(at(135.0) > 0.98);
        assert_eq!(at(0.0), 0.0);
        assert_eq!(at(180.0), 1.0);
    }

    #[test]
    fn local_calendar_buckets_respect_day_boundaries() {
        let timestamp = 1_800_000_000.0;
        let day = barehand_platform::system::local_day_number(timestamp).unwrap();
        assert_eq!(history_period(timestamp, Some(day)), HistoryPeriod::Today);
        assert_eq!(history_period(timestamp, Some(day + 1)), HistoryPeriod::Yesterday);
        assert_eq!(history_period(timestamp, Some(day + 7)), HistoryPeriod::Previous7Days);
        assert_eq!(history_period(timestamp, Some(day + 8)), HistoryPeriod::Earlier);
        assert_eq!(history_period(f64::NAN, Some(day)), HistoryPeriod::Earlier);
    }

    #[test]
    fn calendar_conversion_only_visits_new_rows_and_invalidates_on_day_or_revision_change() {
        let mut page = Page::new(1, PageKind::Conversations, None, history_back_id(0));
        page.refresh_matches(1, (0..62).collect(), 62);
        let now = 1_800_000_000.0;
        page.prepare_periods(now, |_| now);
        assert_eq!(page.classified, 60);
        page.prepare_periods(now, |_| panic!("unchanged rows converted twice"));
        assert_eq!(page.classified, 60);
        page.load_more();
        page.prepare_periods(now, |index| {
            assert!(index >= 60);
            now
        });
        assert_eq!(page.classified, 62);
        page.prepare_periods(now + 864_000.0, |_| now);
        assert_eq!(page.headings, [(0, HistoryPeriod::Earlier)]);
        page.refresh_matches(2, (0..62).collect(), 62);
        page.prepare_periods(now + 864_000.0, |_| now + 864_000.0);
        assert_eq!(page.headings, [(0, HistoryPeriod::Today)]);
    }

    #[test]
    fn deep_history_only_resolves_the_viewport_and_preserves_repeated_headings() {
        let mut page = Page::new(1, PageKind::Conversations, None, history_back_id(0));
        page.refresh_matches(1, (0..20_000).collect(), 20_000);
        page.pages = 400;
        let now = 1_800_000_000.0;
        page.prepare_periods(now, |i| if i % 100 == 0 { now } else { now - 864_000.0 });
        assert_eq!(page.headings.len(), 400);
        assert_eq!(page.top(20_000, 28.0), 20_000.0 * 28.0 + 400.0 * PERIOD_HEIGHT);
        for i in [0, 1, 101, 15_999, 16_000, 19_999] {
            page.scroll = page.top(i, 28.0) + 0.25;
            let range = page.paint_range(28.0, 560.0);
            assert!(range.contains(&i) && range.len() <= 23);
            assert!(page.top(range.end, 28.0) >= page.scroll + 560.0 || range.end == 20_000);
            assert_eq!(page.period(i) == HistoryPeriod::Today, i % 100 == 0);
        }
        page.kind = PageKind::Projects;
        assert_eq!(page.top(20_000, 30.0), 600_000.0 + PERIOD_HEIGHT);
    }

    #[test]
    fn scrolling_to_the_bottom_does_not_halve_the_history_extent() {
        let mut page = Page::new(1, PageKind::Conversations, None, history_back_id(0));
        page.matches = (0..50).collect();
        page.prepare_periods(0.0, |_| 0.0);
        for offset in [0.0, 150.0, 850.0, 975.0, 1000.0] {
            page.scroll = offset;
            page.measure_scroll(28.0, 430.0);
            assert_eq!(page.scroll_max, 1000.0);
            assert_eq!(page.scroll, offset);
        }
        let viewport = egui::Rect::from_min_size(egui::Pos2::new(0.0, 100.0), Vec2::new(200.0, 350.0));
        let id = Id::unique("revealed-history-row");
        page.reveal_row(
            viewport,
            egui::Rect::from_min_size(egui::Pos2::new(0.0, 70.0), Vec2::new(200.0, 30.0)),
            id,
        );
        assert_eq!(page.scroll, 970.0);
        assert_eq!(page.focus_after_scroll, Some(id));
        page.matches.truncate(4);
        page.prepare_periods(0.0, |_| 0.0);
        page.measure_scroll(28.0, 430.0);
        assert_eq!(page.paint_range(28.0, 430.0), 0..4);
    }

    #[test]
    fn a_disappearing_project_page_falls_back_to_its_parent() {
        let mut state = State::default();
        push(&mut state, PageKind::Projects, None, Id::unique("all-projects"));
        assert!(state.request_push(
            PageKind::Sessions,
            Some("gone".to_owned()),
            NavSource::keyboard(Id::unique("gone")),
            0.0,
        ));
        state.apply_pending();
        assert!(state.retain_projects(|path| path != "gone"));
        assert_eq!(state.depth(), 1);
        assert_eq!(state.current().unwrap().kind, PageKind::Projects);
        let serial = state.current().unwrap().serial;
        assert_eq!(state.take_focus(), Some(history_back_id(serial)));
        assert_eq!(state.current().unwrap().header_sign, -1.0);

        assert!(!state.retain_projects(|_| true));
        // A Projects page has no project condition of its own.
        assert_eq!(state.depth(), 1);

        let mut root = State::default();
        push(&mut root, PageKind::Sessions, Some("gone"), Id::unique("all-sessions"));
        assert!(root.retain_projects(|_| false));
        assert!(root.current().is_none());
        assert_eq!(root.take_focus(), Some(Id::unique("all-sessions")));
    }
}
