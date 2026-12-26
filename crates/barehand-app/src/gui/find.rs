//! In-conversation find: the query bar above the transcript, its matches and the message the next
//! or previous match scrolls to. Matching is occurrence-level: every occurrence in user text,
//! rendered reply text, tool name/arguments/output or turn summary is a step, in transcript order.
//! One cumulative count per matching row keeps huge repetitive tool output small.

use std::borrow::Cow;
use std::ops::Range;

use crate::gui::conversation::ConvItem;

use super::markdown;

#[derive(Clone, Copy, Debug)]
pub(super) struct HitRow {
    item: usize,
    end: usize,
}

/// The find bar's state; it lives for the whole app so reopening keeps the last query.
#[derive(Default)]
pub struct State {
    /// Whether the bar is showing.
    pub open: bool,
    /// The current query as typed.
    pub query: String,
    /// Exclusive cumulative ends in occurrence order. Not navigable during a scan.
    pub(super) matches: Vec<HitRow>,
    /// Occurrence index, not a row index.
    pub current: usize,
    /// The query `matches` was computed for; the bar recomputes when it changes.
    pub built_for: String,
    /// Rows already examined for `built_for`; a long history is scanned in budgeted steps so a
    /// keystroke never waits for the whole transcript.
    pub scanned: usize,
    pub(super) compiled: Query,
    pub(super) jump_on_finish: bool,
    /// Whether a scan is still under way, so the counter can say so instead of showing a stale count.
    pub scanning: bool,
    /// Whether the rows scanned so far for `built_for` contain the query in work items (tools,
    /// reasoning, notes and intermediate text). The find bar asks for this hint every frame, so
    /// it is recorded by the budgeted scan instead of rescanning the whole history per frame.
    pub(super) work_matches: bool,
    /// A message index to scroll to on the next frame.
    pub scroll_to: Option<usize>,
    /// Ask the text field for keyboard focus on the next frame.
    pub focus: bool,
    /// The `(item, occurrence)` last explicitly unfolded for find. Kept here so a query or scope
    /// change resets it while a user's manual fold afterwards is not fought every frame.
    pub last_revealed: Option<(usize, usize)>,
    /// Whether "include work" is on: search tool calls, reasoning, notes and intermediate model
    /// text as well as the person's messages and the final replies. Off by default.
    pub include_work: bool,
}

impl State {
    /// Show the bar, focus its field and prepare the first match for the current transcript.
    pub fn open(&mut self) {
        self.open = true;
        self.focus = true;
        self.current = 0;
        self.jump_on_finish = true;
        self.invalidate();
    }

    /// Hide the bar and drop the pending scroll.
    pub fn close(&mut self) {
        self.open = false;
        self.scroll_to = None;
        self.focus = false;
        self.jump_on_finish = false;
        self.include_work = false;
        self.matches = Vec::new();
        self.scanning = false;
        self.work_matches = false;
        self.last_revealed = None;
    }

    /// Flip the search scope; the next refresh rescans from the top.
    pub fn set_include_work(&mut self, include_work: bool) {
        if self.include_work != include_work {
            self.include_work = include_work;
            // A new scope is a fresh search: jump to its first match once the scan completes.
            self.current = 0;
            self.jump_on_finish = true;
            self.invalidate();
        }
    }
    /// Whether the current query has at least one match in work items (anything outside the
    /// person's messages and the model's final replies). Lets the bar hint that widening the
    /// scope would reveal matches.
    pub fn scope_matches_work(&self, items: &[ConvItem]) -> bool {
        if self.query.trim().is_empty() {
            return false;
        }
        if self.built_for == self.query {
            // The budgeted scan saw this query. It may still be running, in which case the hint
            // covers the rows examined so far and becomes true when it reaches a matching row.
            return self.work_matches;
        }
        // One-shot callers that never ran `refresh_budgeted` keep the full answer.
        let query = Query::new(&self.query);
        items
            .iter()
            .any(|item| !in_conversation(item) && item_occurrences(item, &query, true) > 0)
    }

    pub fn invalidate(&mut self) {
        self.scanned = 0;
        self.matches.clear();
        self.scroll_to = None;
        self.scanning = true;
        self.work_matches = false;
        self.last_revealed = None;
    }

    fn total(&self) -> usize {
        if self.scanning {
            0
        } else {
            self.matches.last().map_or(0, |hit| hit.end)
        }
    }

    /// Resolve one occurrence, including its ordinal within the matching item.
    pub fn hit(&self) -> Option<(usize, usize)> {
        if self.scanning {
            return None;
        }
        let row = self.matches.partition_point(|hit| hit.end <= self.current);
        let hit = self.matches.get(row)?;
        let start = if row == 0 { 0 } else { self.matches[row - 1].end };
        Some((hit.item, self.current - start))
    }

    /// Examine at most `budget` more rows. A snapshot change invalidates both
    /// the published results and a partially scanned prefix, even at equal length.
    pub fn refresh_budgeted(&mut self, items: &[ConvItem], budget: usize) -> bool {
        if self.built_for != self.query {
            self.built_for.clone_from(&self.query);
            self.compiled = Query::new(&self.query);
            self.current = 0;
            self.jump_on_finish = true;
            self.invalidate();
        }
        if !self.scanning {
            return false;
        }
        let end = if self.compiled.text.is_empty() {
            self.scanned = items.len();
            items.len()
        } else {
            self.scanned.saturating_add(budget.max(1)).min(items.len())
        };
        let mut total = self.matches.last().map_or(0, |hit| hit.end);
        for (index, item) in items.iter().enumerate().take(end).skip(self.scanned) {
            let work = !in_conversation(item);
            if work && !self.include_work {
                // Work rows never contribute to the default match list, but the bar hints when
                // widening the scope would find something. Skip them entirely once found, and
                // never search row payloads for an empty query.
                if !self.work_matches
                    && !self.compiled.text.is_empty()
                    && item_occurrences(item, &self.compiled, true) > 0
                {
                    self.work_matches = true;
                }
                continue;
            }
            let count = item_occurrences(item, &self.compiled, self.include_work);
            if work && count > 0 {
                self.work_matches = true;
            }
            if count > 0 {
                total += count;
                self.matches.push(HitRow {
                    item: index,
                    end: total,
                });
            }
        }
        self.scanned = end;
        self.scanning = end < items.len();
        if self.scanning {
            return true;
        }
        if self.current >= total {
            self.current = 0;
        }
        if std::mem::take(&mut self.jump_on_finish) {
            self.scroll_to = self.hit().map(|hit| hit.0);
        }
        false
    }

    /// Move to the next match (wrapping) and ask the transcript to scroll there.
    pub fn next(&mut self) {
        if self.total() == 0 {
            return;
        }
        self.current = (self.current + 1) % self.total();
        self.scroll_to = self.hit().map(|hit| hit.0);
    }

    /// Move to the previous match (wrapping) and ask the transcript to scroll there.
    pub fn previous(&mut self) {
        if self.total() == 0 {
            return;
        }
        self.current = (self.current + self.total() - 1) % self.total();
        self.scroll_to = self.hit().map(|hit| hit.0);
    }

    /// `"3/12"`, or `"0/0"` when nothing matches, for the bar's counter.
    pub fn counter(&self) -> String {
        if self.scanning {
            return "\u{2026}".to_owned();
        }
        if self.matches.is_empty() {
            "0/0".to_owned()
        } else {
            format!("{}/{}", self.current + 1, self.total())
        }
    }
}

/// Message indices with one entry per case-insensitive occurrence of `query`. An empty or
/// whitespace-only query matches nothing. A message can appear more than once.
#[cfg(test)]
fn find_matches(items: &[ConvItem], query: &str) -> Vec<usize> {
    let query = Query::new(query);
    if query.text.is_empty() {
        return Vec::new();
    }
    items
        .iter()
        .enumerate()
        .flat_map(|(index, item)| std::iter::repeat_n(index, item_occurrences(item, &query, true)))
        .collect()
}

/// Compile the ASCII failure table once for the entire history. Sliding windows compare up
/// to query.len() bytes at every position: repetitive tool output and a nearly-matching long
/// query made that O(history bytes * query bytes), all on the find interaction's UI thread.
#[derive(Default)]
pub(super) struct Query {
    text: String,
    failure: Vec<usize>,
}

impl Query {
    pub(super) fn new(text: &str) -> Self {
        let text = text.trim().to_lowercase();
        let mut failure = Vec::new();
        if text.is_ascii() {
            failure.resize(text.len(), 0);
            let bytes = text.as_bytes();
            let mut matched = 0;
            for index in 1..bytes.len() {
                while matched > 0 && bytes[index] != bytes[matched] {
                    matched = failure[matched - 1];
                }
                if bytes[index] == bytes[matched] {
                    matched += 1;
                }
                failure[index] = matched;
            }
        }
        Self { text, failure }
    }

    /// Non-overlapping ASCII matches. Counting and painting must use the same
    /// rules even when the original contains uppercase or overlapping prefixes.
    fn ascii_matches<'a>(&'a self, text: &'a str) -> impl Iterator<Item = Range<usize>> + 'a {
        let query = self.text.as_bytes();
        let mut matched = 0;
        text.bytes().enumerate().filter_map(move |(index, byte)| {
            let byte = byte.to_ascii_lowercase();
            while matched > 0 && byte != query[matched] {
                matched = self.failure[matched - 1];
            }
            matched += usize::from(byte == query[matched]);
            if matched == query.len() {
                matched = 0;
                Some(index + 1 - query.len()..index + 1)
            } else {
                None
            }
        })
    }

    fn count(&self, text: &str) -> usize {
        if self.text.is_empty() {
            return 0;
        }
        if text.is_ascii() && self.text.is_ascii() {
            return self.ascii_matches(text).count();
        }
        // Counting needs no source-character map or Vec<Range>. Only rendered
        // galleys need that mapping for highlighting.
        text.to_lowercase().matches(&self.text).count()
    }

    /// Project matches onto original character indices as they arrive. Walk the
    /// source once, without two offsets per character or a Vec per occurrence.
    pub(super) fn for_each_range(&self, text: &str, mut emit: impl FnMut(Range<usize>)) {
        if self.text.is_empty() {
            return;
        }
        if self.text.is_ascii() && text.is_ascii() {
            self.ascii_matches(text).for_each(emit);
            return;
        }
        // Whole-string conversion preserves contextual case (e.g. final sigma).
        // Repeating the source index handles expansions such as Turkish İ.
        let folded = text.to_lowercase();
        let mut origin = text
            .chars()
            .enumerate()
            .flat_map(|(i, c)| c.to_lowercase().map(move |_| i));
        let width = self.text.chars().count();
        let mut previous = 0;
        for (start, hit) in folded.match_indices(&self.text) {
            let gap = folded[previous..start].chars().count();
            let Some(first) = origin.nth(gap) else { break };
            let last = if width == 1 {
                first
            } else {
                origin.nth(width - 2).unwrap_or(first)
            };
            emit(first..last + 1);
            previous = start + hit.len();
        }
    }

    #[cfg(test)]
    fn ranges(&self, text: &str) -> Vec<Range<usize>> {
        let mut ranges = Vec::new();
        self.for_each_range(text, |hit| ranges.push(hit));
        ranges
    }
}

/// Whether an item is part of the person's conversation: their messages, steering and the model's
/// final reply. Everything else (reasoning, notes, tools, turn ends, intermediate model text) is
/// "work" and only searched when the scope includes it.
fn in_conversation(item: &ConvItem) -> bool {
    matches!(
        item,
        ConvItem::User { .. } | ConvItem::Steer { .. } | ConvItem::Assistant { final_reply: true, .. }
    )
}

fn item_occurrences(item: &ConvItem, query: &Query, include_work: bool) -> usize {
    if !include_work && !in_conversation(item) {
        return 0;
    }
    // Fields are joined with newlines for search. An ordinary single-line query cannot cross
    // those joins: borrow even very large tool output instead of copying it into a temporary
    // message-sized haystack. Keep the exact joined form for multiline queries.
    if query.text.contains('\n') {
        return query.count(&searchable_text(item));
    }
    match item {
        ConvItem::User { text, .. }
        | ConvItem::Steer { text, .. }
        | ConvItem::Reasoning { text, .. }
        | ConvItem::Note { text, .. } => query.count(text),
        ConvItem::Assistant { text, .. } => query.count(&markdown::searchable_text(text)),
        ConvItem::Tool { name, args, result, .. } => {
            query.count(name)
                + query.count(&args.to_string())
                + result.as_ref().map_or(0, |result| query.count(&result.result))
        }
        ConvItem::TurnEnd { status, summary, .. } => query.count(status) + query.count(summary),
    }
}

/// The text a find query searches for one message.
fn searchable_text(item: &ConvItem) -> Cow<'_, str> {
    match item {
        ConvItem::User { text, .. } | ConvItem::Steer { text, .. } => Cow::Borrowed(text),
        ConvItem::Assistant { text, .. } => Cow::Owned(markdown::searchable_text(text)),
        ConvItem::Reasoning { text, .. } => Cow::Borrowed(text),
        ConvItem::Note { text, .. } => Cow::Borrowed(text),
        ConvItem::Tool { name, args, result, .. } => {
            let mut text = String::new();
            text.push_str(name);
            text.push('\n');
            text.push_str(&args.to_string());
            if let Some(result) = result {
                text.push('\n');
                text.push_str(&result.result);
            }
            Cow::Owned(text)
        }
        ConvItem::TurnEnd { status, summary, .. } => Cow::Owned(format!("{status}\n{summary}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user(text: &str) -> ConvItem {
        ConvItem::User {
            text: text.to_owned(),
            images: Vec::new(),
            audio: Vec::new(),
            queued: false,
            ts: 0.0,
            user_index: 0,
        }
    }

    fn assistant(text: &str) -> ConvItem {
        ConvItem::Assistant {
            text: text.to_owned(),
            ts: 0.0,
            final_reply: true,
        }
    }

    fn tool(name: &str, args: &str, output: &str) -> ConvItem {
        ConvItem::Tool {
            id: crate::gui::conversation::test_symbol("call-1"),
            name: name.to_owned(),
            args: json!(args),
            result: Some(crate::gui::conversation::ToolResultInfo {
                result: output.to_owned(),
                exit_code: Some(0),
                ..Default::default()
            }),
            ts: 0.0,
        }
    }

    #[test]
    fn matches_are_case_insensitive_and_ordered() {
        let items = vec![
            user("Find the bug"),
            assistant("The bug is in rust"),
            tool("shell", "grep -r bug src", "src/lib.rs: bug"),
            assistant("Done"),
        ];
        assert_eq!(find_matches(&items, "BUG"), vec![0, 1, 2, 2]);
        assert_eq!(find_matches(&items, "  rust "), vec![1]);
        assert_eq!(find_matches(&items, "grep"), vec![2]);
        assert_eq!(find_matches(&items, ""), Vec::<usize>::new());
        assert_eq!(find_matches(&items, "   "), Vec::<usize>::new());
        assert_eq!(find_matches(&items, "missing"), Vec::<usize>::new());
    }

    #[test]
    fn borrowed_field_search_preserves_joined_and_unicode_semantics() {
        let items = vec![tool("SHELL", "A\nB", "Straße ΟΣ\noutput"), assistant("ΟΣ")];
        for query in [
            "shell",
            "straße",
            "ος",
            "οσ",
            "output",
            "\\n",
            "shell\n\"a",
            "done\nsummary",
        ] {
            let normalized = query.trim().to_lowercase();
            let expected: Vec<_> = items
                .iter()
                .enumerate()
                .flat_map(|(index, item)| {
                    let text = searchable_text(item).to_lowercase();
                    let count = text.matches(&normalized).count();
                    std::iter::repeat_n(index, count)
                })
                .collect();
            assert_eq!(find_matches(&items, query), expected, "query {query:?}");
        }
    }

    #[test]
    fn navigation_wraps_and_reports_the_counter() {
        let items = vec![user("alpha"), assistant("beta"), user("gamma")];
        let mut state = State {
            query: "a".to_owned(),
            ..State::default()
        };
        state.refresh_budgeted(&items, usize::MAX);
        assert_eq!(state.total(), 5);
        assert_eq!(state.matches.len(), 3);
        assert_eq!(state.hit(), Some((0, 0)));
        assert_eq!(state.counter(), "1/5");
        state.next();
        assert_eq!(state.scroll_to, Some(0));
        assert_eq!(state.hit(), Some((0, 1)));
        assert_eq!(state.counter(), "2/5");
        state.next();
        assert_eq!(state.scroll_to, Some(1));
        assert_eq!(state.counter(), "3/5");
        state.next();
        assert_eq!(state.scroll_to, Some(2));
        state.next();
        state.next();
        assert_eq!(state.counter(), "1/5", "next wraps past the last match");
        state.previous();
        assert_eq!(state.counter(), "5/5");
        assert_eq!(state.scroll_to, Some(2));
    }

    #[test]
    fn refresh_only_rebuilds_when_the_query_changed() {
        let items = vec![user("one")];
        let mut state = State {
            query: "one".to_owned(),
            ..State::default()
        };
        state.refresh_budgeted(&items, usize::MAX);
        assert_eq!(state.hit(), Some((0, 0)));
        state.next();
        assert_eq!(state.counter(), "1/1");
        // Navigating does not reset the list; changing the query does.
        state.query = "two".to_owned();
        state.refresh_budgeted(&items, usize::MAX);
        assert!(state.matches.is_empty());
        assert_eq!(state.counter(), "0/0");
    }
    #[test]
    fn linear_ascii_matcher_agrees_with_lowercase_search_for_overlapping_prefixes() {
        for text in ["", "A", "ABABA", "aabaaabaaac", "zzABCabc", "a\nb", "ASCII 123"] {
            for query in [
                "",
                "a",
                "ab",
                "aba",
                "abaaac",
                "ABABAC",
                "a\nb",
                "123",
                "longer than input",
            ] {
                let compiled = Query::new(query);
                let expected = !query.trim().is_empty() && text.to_lowercase().contains(&query.to_lowercase());
                assert_eq!(compiled.count(text) > 0, expected, "text {text:?}, query {query:?}");
            }
        }
    }

    #[test]
    fn a_million_matches_use_one_slot_and_manual_scroll_cancels_the_delayed_jump() {
        let items = [user(&"A".repeat(1_000_000)), user("miss")];
        let mut state = State {
            query: "a".into(),
            ..Default::default()
        };
        assert!(state.refresh_budgeted(&items, 1));
        assert_eq!(state.hit(), None);
        state.jump_on_finish = false;
        assert!(!state.refresh_budgeted(&items, 1));
        assert_eq!(state.matches.len(), 1);
        assert_eq!(state.scroll_to, None);
        state.previous();
        assert_eq!(state.hit(), Some((0, 999_999)));
        state.query = "miss".into();
        assert!(state.refresh_budgeted(&items, 1));
        assert_eq!(state.hit(), None);
        assert!(!state.refresh_budgeted(&items, 1));
        assert_eq!(state.hit(), Some((1, 0)));
        assert_eq!(state.scroll_to, Some(1));
        assert_eq!(Query::new("Ab").ranges("ab AB aB Ab"), [0..2, 3..5, 6..8, 9..11]);
        assert_eq!(Query::new("İ").ranges("İ中İ"), [0..1, 2..3]);
    }

    #[test]
    fn twenty_thousand_turn_find_keeps_indices_and_wrap_navigation() {
        let mut items = Vec::new();
        for turn in 0..20_001 {
            items.push(user(&format!("question {turn}")));
            items.push(assistant(if turn % 2 == 0 { "needle" } else { "other" }));
        }
        let mut state = State {
            query: "NEEDLE".into(),
            ..Default::default()
        };
        let started = std::time::Instant::now();
        state.open();
        while state.refresh_budgeted(&items, 512) {}
        eprintln!(
            "40,002 rows: find {:?}; {} matches",
            started.elapsed(),
            state.matches.len()
        );
        assert_eq!(state.matches.len(), 10_001);
        assert_eq!(state.scroll_to, Some(1));
        state.previous();
        assert_eq!(state.scroll_to, Some(40_001));
        state.next();
        assert_eq!(state.scroll_to, Some(1));
        state.query = "question 20000".into();
        state.refresh_budgeted(&items, usize::MAX);
        assert_eq!(state.total(), 1);
        assert_eq!(state.hit(), Some((40_000, 0)));
        assert_eq!(state.scroll_to, Some(40_000));
    }

    #[test]
    fn repetitive_large_output_and_nearly_matching_long_query_do_not_multiply_work() {
        let mut output = "A".repeat(4 * 1024 * 1024);
        output.push('b');
        let items = [tool("shell", "", &output)];
        let query = format!("{}b", "a".repeat(8192));
        let started = std::time::Instant::now();
        assert_eq!(find_matches(&items, &query), [0]);
        assert!(find_matches(&items, &format!("{}c", "a".repeat(8192))).is_empty());
        eprintln!(
            "4 MiB repetitive tool output, two 8 KiB queries: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_budgeted_scan_matches_a_full_one_and_never_publishes_a_partial_list() {
        let mut items = Vec::new();
        for turn in 0..5_000 {
            items.push(user(&format!("question {turn}")));
            items.push(assistant(if turn % 3 == 0 { "needle" } else { "other" }));
        }
        let expected = find_matches(&items, "needle");
        let mut state = State {
            query: "needle".into(),
            ..Default::default()
        };
        let mut passes = 0;
        while state.refresh_budgeted(&items, 700) {
            passes += 1;
            assert_eq!(state.total(), 0);
            assert_eq!(state.hit(), None);
        }
        assert!(passes >= 5, "the scan really was split, not done in one pass");
        assert_eq!(state.total(), expected.len());
        assert!(state.matches.iter().map(|hit| hit.item).eq(expected.iter().copied()));
        assert_eq!(state.scroll_to, expected.first().copied());
    }

    #[test]
    fn reopening_rebuilds_matches_before_navigation() {
        let mut state = State {
            query: "hello".into(),
            ..State::default()
        };
        state.open();
        state.refresh_budgeted(&[user("HELLO"), assistant("hello again")], usize::MAX);
        assert_eq!(state.total(), 2);
        assert_eq!(state.hit(), Some((0, 0)));
        state.next();
        assert_eq!(state.scroll_to, Some(1));
        state.close();
        state.open();
        state.refresh_budgeted(&[user("no match")], usize::MAX);
        assert!(state.matches.is_empty());
        assert_eq!(state.scroll_to, None);
    }

    #[test]
    fn search_crosses_inline_markdown_but_not_separate_blocks() {
        let items = vec![
            assistant("Build **release** package. Verify `module` path."),
            assistant("Build **release**\n\npackage."),
            assistant("See [release notes](https://example.com) today."),
            assistant("alpha **beta**\n\ngamma delta"),
        ];
        assert_eq!(find_matches(&items, "build release package"), vec![0]);
        assert_eq!(find_matches(&items, "verify module path"), vec![0]);
        assert_eq!(find_matches(&items, "see release notes today"), vec![2]);
        assert!(find_matches(&items, "beta gamma").is_empty());
        assert!(find_matches(&items, "releasepackage").is_empty());
    }

    #[test]
    fn highlight_ranges_keep_original_unicode_character_offsets() {
        let text = "Turkish test: İSTANBUL finalmark";
        let query = Query::new("İSTANBUL");
        let ranges = query.ranges(text);
        let matched: Vec<String> = ranges
            .iter()
            .map(|range| text.chars().skip(range.start).take(range.end - range.start).collect())
            .collect();
        assert_eq!(matched, ["İSTANBUL"]);
        let matched: Vec<String> = Query::new("finalmark")
            .ranges(text)
            .iter()
            .map(|range| text.chars().skip(range.start).take(range.end - range.start).collect())
            .collect();
        assert_eq!(matched, ["finalmark"]);
    }

    fn final_assistant(text: &str) -> ConvItem {
        ConvItem::Assistant {
            text: text.to_owned(),
            ts: 0.0,
            final_reply: true,
        }
    }

    fn intermediate(text: &str) -> ConvItem {
        ConvItem::Assistant {
            text: text.to_owned(),
            ts: 0.0,
            final_reply: false,
        }
    }

    fn reasoning(text: &str) -> ConvItem {
        ConvItem::Reasoning {
            text: text.to_owned(),
            summary: false,
            ts: 0.0,
        }
    }

    fn note(text: &str) -> ConvItem {
        ConvItem::Note {
            text: text.to_owned(),
            ts: 0.0,
        }
    }

    fn turn_end(status: &str, summary: &str) -> ConvItem {
        ConvItem::TurnEnd {
            status: status.to_owned(),
            summary: summary.to_owned(),
            ts: 0.0,
        }
    }

    #[test]
    fn default_scope_searches_user_and_final_replies_only() {
        let items = vec![
            user("needle in user"),
            reasoning("needle in reasoning"),
            note("needle in note"),
            tool("shell", "greeep needle", "needle in output"),
            intermediate("needle in intermediate"),
            final_assistant("needle in final"),
            turn_end("replied", "needle in turn end"),
        ];
        let mut state = State {
            query: "needle".into(),
            ..State::default()
        };
        assert!(!state.include_work);
        state.refresh_budgeted(&items, usize::MAX);
        let hit_items: Vec<usize> = state.matches.iter().map(|hit| hit.item).collect();
        assert_eq!(hit_items, vec![0, 5], "only the user message and the final reply");
        assert_eq!(state.total(), 2);
    }

    #[test]
    fn include_work_scope_searches_reasoning_tools_and_intermediate_text() {
        let items = vec![
            user("needle in user"),
            reasoning("needle in reasoning"),
            tool("shell", "greeep needle", "needle in output"),
            intermediate("needle in intermediate"),
            final_assistant("needle in final"),
        ];
        let mut state = State {
            query: "needle".into(),
            include_work: true,
            ..State::default()
        };
        state.refresh_budgeted(&items, usize::MAX);
        // user + reasoning + tool(name, args, output) + intermediate + final
        let hit_items: Vec<usize> = state.matches.iter().map(|hit| hit.item).collect();
        assert_eq!(hit_items, vec![0, 1, 2, 3, 4]);
        assert_eq!(state.total(), 6);
    }

    #[test]
    fn scope_matches_work_reports_matches_only_in_work_items() {
        let items = vec![
            user("question"),
            reasoning("hidden answer"),
            tool("shell", "echo hi", "hidden answer"),
            final_assistant("visible reply"),
        ];
        let mut state = State {
            query: "hidden".into(),
            ..State::default()
        };
        assert!(state.scope_matches_work(&items), "hidden matches live in work items");
        // A budgeted default-scope scan records the same hint without rescanning every frame.
        state.refresh_budgeted(&items, 1);
        while state.scanning {
            state.refresh_budgeted(&items, 1);
        }
        assert!(
            state.scope_matches_work(&items),
            "the completed scan found the tool output"
        );
        let state = State {
            query: "visible".into(),
            ..State::default()
        };
        assert!(!state.scope_matches_work(&items), "a visible match is not work");
        let state = State {
            query: "   ".into(),
            ..State::default()
        };
        assert!(!state.scope_matches_work(&items));
    }

    #[test]
    fn work_scope_hint_is_recorded_by_the_budgeted_scan_and_never_rescanned_per_frame() {
        let items = vec![user("question"), tool("shell", "echo hi", "hidden answer")];
        let mut state = State {
            query: "hidden".into(),
            ..State::default()
        };
        // The first budget only examines the user message, so the work answer is not known yet.
        assert!(state.refresh_budgeted(&items, 1));
        assert!(
            !state.scope_matches_work(&items),
            "the published prefix has no work match yet"
        );
        assert!(
            !state.refresh_budgeted(&items, 1),
            "the second budget finishes the scan"
        );
        assert!(!state.scanning);
        assert!(
            state.scope_matches_work(&items),
            "the tool output is the recorded work match"
        );
        // Changing the query drops the old hint until the next scan reaches the same row.
        state.query = "question".into();
        assert!(!state.scope_matches_work(&items));
        while state.refresh_budgeted(&items, 1) {}
        assert!(!state.scope_matches_work(&items));
        // Widening the scope also records the hint for a work-matching query.
        state.query = "hidden".into();
        state.set_include_work(true);
        while state.refresh_budgeted(&items, 1) {}
        assert!(state.scope_matches_work(&items));
        state.set_include_work(false);
        assert!(!state.scope_matches_work(&items));
    }

    #[test]
    fn toggling_scope_invalidates_and_rescans() {
        let items = vec![user("alpha"), tool("shell", "alpha", "alpha")];
        let mut state = State {
            query: "alpha".into(),
            ..State::default()
        };
        state.refresh_budgeted(&items, usize::MAX);
        assert_eq!(state.matches.iter().map(|hit| hit.item).collect::<Vec<_>>(), vec![0]);
        state.set_include_work(true);
        assert!(state.scanning, "a scope change drops the previous scan");
        assert!(state.matches.is_empty());
        assert!(!state.refresh_budgeted(&items, usize::MAX));
        assert_eq!(state.matches.iter().map(|hit| hit.item).collect::<Vec<_>>(), vec![0, 1]);
        assert!(state.scope_matches_work(&items));
        // Same scope again is a no-op and does not rescan.
        state.set_include_work(true);
        assert!(!state.scanning);
        state.set_include_work(false);
        assert!(state.scanning);
        state.refresh_budgeted(&items, usize::MAX);
        assert_eq!(state.matches.iter().map(|hit| hit.item).collect::<Vec<_>>(), vec![0]);
        // Closing the bar resets the scope to the default conversation-only search.
        state.set_include_work(true);
        state.close();
        assert!(!state.include_work);
        assert_eq!(state.last_revealed, None);
        assert!(!state.jump_on_finish);
    }

    #[test]
    fn toggling_scope_asks_for_a_fresh_jump_to_the_first_match_and_clears_reveal_memory() {
        let items = vec![user("alpha alpha"), tool("shell", "alpha", "alpha")];
        let mut state = State {
            query: "alpha".into(),
            ..Default::default()
        };
        state.refresh_budgeted(&items, usize::MAX);
        state.next();
        state.last_revealed = Some((0, 1));
        state.jump_on_finish = false;
        assert_eq!(state.hit(), Some((0, 1)));
        // Widen scope: must land on the new scope's first hit even though jump_on_finish was false.
        state.set_include_work(true);
        assert_eq!(state.current, 0);
        assert!(state.jump_on_finish, "a scope change requests a fresh first-match jump");
        assert_eq!(state.last_revealed, None, "folds closed earlier must be revealed again");
        assert!(!state.refresh_budgeted(&items, usize::MAX));
        assert_eq!(state.scroll_to, Some(0), "scroll target published once the wider scan finishes");
        assert_eq!(state.counter(), "1/4", "2 in user + 2 in tool args/result");
    }
}
