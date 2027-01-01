//! In-conversation find: the query bar above the transcript, its matches and the message the next
//! or previous match scrolls to. Matching is occurrence-level: every occurrence in user text,
//! rendered reply text, the tool card's painted fields (description, command, name and output) or
//! turn summary is a step, in transcript order. One cumulative count per matching row keeps huge
//! repetitive tool output small.

use std::borrow::Cow;
use std::ops::Range;

use barehand_core::config::Language;
use serde_json::Value;

use crate::gui::conversation::{ConvItem, ToolBody, tool_header_description, turn_end_display_text};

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
    pub(super) resolved: Option<ResolvedHit>,
    pub(super) jump_on_finish: bool,
    /// Whether a scan is still under way, so the counter can say so instead of showing a stale count.
    pub scanning: bool,
    /// Remember the first witness so a suffix edit can invalidate the scope hint
    /// without rechecking earlier, potentially very large tool outputs.
    pub(super) first_work_match: Option<usize>,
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
    /// UI language for localized receipt text (turn ends paint localized lines, not raw status).
    /// Kept in sync with the host's `cfg.language` through `set_language`.
    pub(super) language: Language,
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
        self.resolved = None;
        self.scanning = false;
        self.first_work_match = None;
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

    /// Set the interface language used for rendered receipt text. Changing it rescans because
    /// the painted strings (e.g. "Stopped" vs "已停止") differ by language.
    pub fn set_language(&mut self, language: Language) {
        if self.language != language {
            self.language = language;
            self.invalidate();
        }
    }
    pub fn scope_matches_work(&self) -> bool {
        self.first_work_match.is_some() && self.built_for == self.query
    }

    pub fn invalidate(&mut self) {
        self.retain_prefix(0);
    }

    pub(super) fn retain_prefix(&mut self, unchanged: usize) {
        self.scanning = true;
        self.scanned = self.scanned.min(unchanged);
        if unchanged == 0 {
            self.matches.clear();
        } else if self.matches.last().is_some_and(|hit| hit.item >= unchanged) {
            self.matches
                .truncate(self.matches.partition_point(|hit| hit.item < unchanged));
        }
        self.first_work_match = self.first_work_match.filter(|&item| item < unchanged);
        self.scroll_to = self.scroll_to.filter(|&item| item < unchanged);
        self.resolved = self.resolved.filter(|hit| hit.item < unchanged);
        self.last_revealed = self.last_revealed.filter(|&(item, _)| item < unchanged);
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

    /// Mapping a late hit can scan megabytes. Its line depends on the same
    /// immutable prefix as the count, not the scroll position or wrap width.
    pub(super) fn resolved_hit(&mut self, items: &[ConvItem]) -> Option<ResolvedHit> {
        if !self.open {
            return None;
        }
        let (item, ordinal) = self.hit()?;
        if self
            .resolved
            .is_none_or(|hit| (hit.item, hit.ordinal) != (item, ordinal))
        {
            self.resolved = Some(ResolvedHit::new(&self.compiled, items, item, ordinal));
        }
        self.resolved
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
        if self.scanned > items.len() {
            // A caller that passed a shorter slice without changing the Arc identity must not
            // publish item indices from the old longer transcript.
            self.invalidate();
        }
        if !self.scanning {
            return false;
        }
        let mut end = if self.compiled.text.is_empty() {
            self.scanned = items.len();
            items.len()
        } else {
            self.scanned.saturating_add(budget.max(1)).min(items.len())
        };
        let mut total = self.matches.last().map_or(0, |hit| hit.end);
        // A tool result can outweigh hundreds of ordinary messages. Stop between
        // fields' owning rows, so there is always progress and no half-counted hit.
        let mut bytes = 0usize;
        for (index, item) in items.iter().enumerate().take(end).skip(self.scanned) {
            let work = !in_conversation(item);
            let hint_only = work && !self.include_work;
            if hint_only && self.first_work_match.is_some() {
                continue;
            }
            if budget != usize::MAX && bytes >= 256 * 1024 {
                end = index;
                break;
            }
            let mut count = 0;
            visit_item_fields(item, self.language, |field| {
                bytes = bytes.saturating_add(field.len());
                if hint_only {
                    if self.first_work_match.is_none() && self.compiled.contains(field) {
                        self.first_work_match = Some(index);
                    }
                } else {
                    count += self.compiled.count(field);
                }
            });
            if count != 0 {
                if work {
                    self.first_work_match.get_or_insert(index);
                }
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
    find_matches_in(items, query, Language::English)
}

#[cfg(test)]
fn find_matches_in(items: &[ConvItem], query: &str, language: Language) -> Vec<usize> {
    let query = Query::new(query);
    if query.text.is_empty() {
        return Vec::new();
    }
    items
        .iter()
        .enumerate()
        .flat_map(|(index, item)| std::iter::repeat_n(index, item_occurrences(item, &query, true, language)))
        .collect()
}

/// KMP matcher for ASCII queries: a compiled failure table keeps matching linear in field length
/// on the UI thread, even for repetitive text and nearly-matching prefixes.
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

    pub(super) fn contains(&self, text: &str) -> bool {
        if self.text.is_empty() {
            return false;
        }
        if self.text.is_ascii() && text.is_ascii() {
            self.ascii_matches(text).next().is_some()
        } else {
            text.to_lowercase().contains(&self.text)
        }
    }

    pub(super) fn count(&self, text: &str) -> usize {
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

    /// Whether the query can match across a newline. Field-separated counting only looks at
    /// each painted field on its own, so the mapping onto those fields is exact only then.
    pub(super) fn is_single_line(&self) -> bool {
        !self.text.contains('\n')
    }

    /// Project matches onto original character indices as they arrive. Walk the
    /// source once, without two offsets per character or a Vec per occurrence.
    pub(super) fn for_each_range(&self, text: &str, mut emit: impl FnMut(Range<usize>)) {
        self.for_each_range_until(text, |range| {
            emit(range);
            true
        });
    }

    /// Like [`Self::for_each_range`], stopping early once `emit` returns `false`. Ordinal
    /// lookups use this so the first hit in a huge output does not scan every later match.
    fn for_each_range_until(&self, text: &str, mut emit: impl FnMut(Range<usize>) -> bool) {
        if self.text.is_empty() {
            return;
        }
        if self.text.is_ascii() && text.is_ascii() {
            for range in self.ascii_matches(text) {
                if !emit(range) {
                    break;
                }
            }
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
            if !emit(first..last + 1) {
                break;
            }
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

#[cfg(test)]
fn item_occurrences(item: &ConvItem, query: &Query, include_work: bool, language: Language) -> usize {
    if !include_work && !in_conversation(item) {
        return 0;
    }
    // Count each rendered field on its own, never a synthetic "\n" join: a match spanning two
    // separate galleys (command then output, two paragraphs) is never painted and must not count.
    let mut count = 0;
    visit_item_fields(item, language, |field| count += query.count(field));
    count
}

/// Exactly the strings the card paints for this item, in paint order. Every counted match is
/// therefore a substring of a painted field rather than raw JSON, raw status codes, or a join
/// between separate fields.
fn visit_item_fields(item: &ConvItem, language: Language, mut visit: impl FnMut(&str)) {
    match item {
        ConvItem::Reasoning { text, .. } if text.contains("![") => markdown::visit_searchable(text, visit),
        ConvItem::User { text, .. }
        | ConvItem::Steer { text, .. }
        | ConvItem::Reasoning { text, phases: None, .. }
        | ConvItem::Note { text, .. } => visit(text),
        ConvItem::Reasoning {
            text, phases: Some(_), ..
        } => visit(&markdown::SummaryText::parse(text).text),
        // One field per Markdown block: each is its own galley, so a phrase may cross inline
        // styling inside a block and never two blocks.
        ConvItem::Assistant { text, .. } => markdown::visit_searchable(text, visit),
        ConvItem::Tool { name, args, result, .. } => {
            let fields = tool_search_fields(name, args, result.as_ref().map_or("", |result| result.result.as_str()));
            visit(&fields.header);
            if let Some(command) = fields.command {
                visit(command);
            }
            visit(fields.output);
        }
        ConvItem::TurnEnd { status, summary, .. } => {
            visit(&turn_end_display_text(status, summary, language));
        }
    }
}

/// The tool card's painted fields in paint order, built once for both the search scan and the
/// output target mapper so a field cannot be counted twice (such as a bare tool's name) and
/// header/command ordinals cannot diverge from output ordinals.
struct ToolSearchFields<'a> {
    /// Header line text: the single-lined description when non-empty, else the command, else the
    /// bare tool name. When it is the command (or bare name), that same string is also the command
    /// or header galley text.
    header: Cow<'a, str>,
    /// Command galley in the opened body when it is a separate galley from the header (a card with
    /// a description header). When the header already shows the command, this is `None` so the
    /// command text is counted once rather than twice.
    command: Option<&'a str>,
    /// Output text as laid out by the card (`draw_tool` trims trailing CR/LF). Output lines are
    /// individual galleys; single-line queries cannot cross a line break, and multi-line matches
    /// are mapped to their starting line rather than a cross-field join.
    output: &'a str,
}

fn tool_search_fields<'a>(name: &'a str, args: &'a Value, raw_output: &'a str) -> ToolSearchFields<'a> {
    let ToolBody { command, output } = ToolBody::new(args, raw_output);
    let description = tool_header_description(name, args);
    let command_body = if description.is_some() { command } else { None };
    let header = match description {
        Some(text) => text,
        // With no description the header is the command (or bare name); the command text is also
        // the opened body galley, so a multi-line command match still exists inside a galley.
        None => Cow::Borrowed(command.unwrap_or(name)),
    };
    ToolSearchFields {
        header,
        command: command_body,
        output,
    }
}

#[derive(Clone, Copy)]
pub(super) struct ResolvedHit {
    pub item: usize,
    pub ordinal: usize,
    pub output: Option<ToolOutputTarget>,
}

impl ResolvedHit {
    pub(super) fn new(query: &Query, items: &[ConvItem], item: usize, ordinal: usize) -> Self {
        let output = match items.get(item) {
            Some(ConvItem::Tool { name, args, result, .. }) => {
                let raw = result.as_ref().map_or("", |result| result.result.as_str());
                tool_output_target(query, ordinal, &tool_search_fields(name, args, raw))
            }
            _ => None,
        };
        Self { item, ordinal, output }
    }
}

/// Where a find occurrence inside a tool item lands in the opened card's output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ToolOutputTarget {
    /// Zero-based output line, in the same split order the card lays out (`ToolCardLayout`).
    pub(super) line: usize,
    /// Occurrence within that line, in the same order `Query::for_each_range` emits on the galley.
    pub(super) occurrence: usize,
    /// For a multi-line query match in the output: `(start, end)` character range of the match's
    /// portion on its starting line, relative to that line's galley text. `None` for single-line
    /// occurrences, which locate by `occurrence` ordinal.
    pub(super) range: Option<(usize, usize)>,
}

/// Map the `ordinal`-th occurrence of `query` within one tool item onto an output line and the
/// occurrence inside that line (or, for a multi-line query, the starting line and the local char
/// range of the match's portion on that line). Both this mapper and `item_occurrences` consume
/// `ToolSearchFields` built by `tool_search_fields` and count with the same `Query`, so the
/// ordinal maps identically. Returns `None` for header/command hits (painted normally).
fn tool_output_target(query: &Query, ordinal: usize, fields: &ToolSearchFields<'_>) -> Option<ToolOutputTarget> {
    if query.text.is_empty() {
        return None;
    }
    let mut remaining = ordinal;
    for field in [Some(fields.header.as_ref()), fields.command].into_iter().flatten() {
        let count = query.count(field);
        if remaining < count {
            return None;
        }
        remaining -= count;
    }
    let output = fields.output;
    if query.is_single_line() {
        for (line, text) in output.split('\n').enumerate() {
            let text = text.strip_suffix('\r').unwrap_or(text);
            let count = query.count(text);
            if remaining < count {
                return Some(ToolOutputTarget {
                    line,
                    occurrence: remaining,
                    range: None,
                });
            }
            remaining -= count;
        }
        return None;
    }
    // Multi-line query: count matches within the output field alone (never across a field join),
    // then map the ordinal-th match to its starting line and the portion of that match on it.
    let mut found_range = None;
    query.for_each_range_until(output, |range| {
        if remaining == 0 {
            found_range = Some(range);
            false
        } else {
            remaining -= 1;
            true
        }
    });
    let char_range = found_range?;
    let byte_start = output
        .char_indices()
        .nth(char_range.start)
        .map_or(output.len(), |(at, _)| at);
    let line_start_byte = output[..byte_start].rfind('\n').map_or(0, |at| at + 1);
    let line = output[..line_start_byte].bytes().filter(|byte| *byte == b'\n').count();
    let line_end_byte = output[line_start_byte..]
        .find('\n')
        .map_or(output.len(), |rel| line_start_byte + rel);
    let raw_line = &output[line_start_byte..line_end_byte];
    let text = raw_line.strip_suffix('\r').unwrap_or(raw_line);
    let line_chars = text.chars().count();
    let line_start_char = output[..line_start_byte].chars().count();
    if line_chars == 0 || char_range.start < line_start_char || char_range.start >= line_start_char + line_chars {
        return None;
    }
    let local_start = char_range.start - line_start_char;
    let local_end = (char_range.end - line_start_char).min(line_chars).max(local_start + 1);
    Some(ToolOutputTarget {
        line,
        occurrence: 0,
        range: Some((local_start, local_end)),
    })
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
            decode_tps: None,
        }
    }

    fn tool_args(name: &str, args: serde_json::Value, output: &str) -> ConvItem {
        ConvItem::Tool {
            id: crate::gui::conversation::test_symbol("call-1"),
            name: name.to_owned(),
            args,
            result: Some(crate::gui::conversation::ToolResultInfo {
                result: output.to_owned(),
                exit_code: Some(0),
                ..Default::default()
            }),
            ts: 0.0,
        }
    }

    /// A shell-style tool call whose command is the given text.
    fn tool(name: &str, args: &str, output: &str) -> ConvItem {
        let args = if args.is_empty() {
            json!({})
        } else {
            json!({ "command": args })
        };
        tool_args(name, args, output)
    }

    #[test]
    fn work_search_counts_only_the_fields_the_tool_card_renders() {
        let items = vec![tool_args(
            "shell",
            json!({ "command": "echo ok", "description": "Run" }),
            "ok",
        )];
        // The serialized argument JSON is never drawn: its key must not count or jump.
        assert!(find_matches(&items, "\"command\"").is_empty());
        assert!(find_matches(&items, "command").is_empty());
        assert!(find_matches(&items, "description").is_empty());
        // The header description, the opened command and the output do count.
        assert_eq!(find_matches(&items, "Run"), vec![0]);
        assert_eq!(find_matches(&items, "echo"), vec![0]);
        assert_eq!(find_matches(&items, "ok"), vec![0, 0]);
        // A tool whose header shows its name is searchable by that name; one whose header shows
        // a command or description is not.
        let bare = vec![tool_args("browser", json!({ "url": "https://example.com" }), "")];
        assert_eq!(find_matches(&bare, "browser"), vec![0]);
        assert_eq!(find_matches(&bare, "https"), Vec::<usize>::new());
        assert!(find_matches(&items, "shell").is_empty());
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
                    let mut count = 0;
                    visit_item_fields(item, Language::English, |field| {
                        count += field.to_lowercase().matches(&normalized).count();
                    });
                    std::iter::repeat_n(index, count)
                })
                .collect();
            assert_eq!(find_matches(&items, query), expected, "query {query:?}");
        }
        // Cross-field multiline text is never one galley, so it counts nothing even when both
        // fields individually contain part of the query.
        assert!(find_matches(&items, "shell\nA").is_empty());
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
        state.open();
        while state.refresh_budgeted(&items, 512) {}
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
        assert_eq!(find_matches(&items, &query), [0]);
        assert!(find_matches(&items, &format!("{}c", "a".repeat(8192))).is_empty());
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
    fn search_respects_collapsed_prose_literal_code_and_media_boundaries() {
        let items = vec![
            assistant("**one**  `two`   three"),
            assistant("left![img](photo.png)right"),
            assistant("before$x$after"),
            assistant("```rust\none  two   three\n```"),
        ];
        assert_eq!(find_matches(&items, "one two three"), [0]);
        assert_eq!(find_matches(&items, "one  two   three"), [3]);
        assert!(find_matches(&items, "leftright").is_empty());
        assert!(find_matches(&items, "beforeafter").is_empty());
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
            decode_tps: None,
        }
    }

    fn intermediate(text: &str) -> ConvItem {
        ConvItem::Assistant {
            text: text.to_owned(),
            ts: 0.0,
            final_reply: false,
            decode_tps: None,
        }
    }

    fn reasoning(text: &str) -> ConvItem {
        ConvItem::Reasoning {
            text: text.to_owned(),
            phases: None,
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
        // user + reasoning + tool(header, output) + intermediate + final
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
        assert!(
            !state.scope_matches_work(),
            "the hint must not run a second, unbudgeted scan"
        );
        for (query, expected) in [("hidden", true), ("visible", false), ("   ", false)] {
            state.query = query.into();
            while state.refresh_budgeted(&items, 1) {}
            assert_eq!(state.scope_matches_work(), expected);
        }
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
            !state.scope_matches_work(),
            "the published prefix has no work match yet"
        );
        assert!(
            !state.refresh_budgeted(&items, 1),
            "the second budget finishes the scan"
        );
        assert!(!state.scanning);
        assert!(state.scope_matches_work(), "the tool output is the recorded work match");
        // Changing the query drops the old hint until the next scan reaches the same row.
        state.query = "question".into();
        assert!(!state.scope_matches_work());
        while state.refresh_budgeted(&items, 1) {}
        assert!(!state.scope_matches_work());
        // Widening the scope also records the hint for a work-matching query.
        state.query = "hidden".into();
        state.set_include_work(true);
        while state.refresh_budgeted(&items, 1) {}
        assert!(state.scope_matches_work());
        state.set_include_work(false);
        assert!(!state.scope_matches_work());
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
        assert!(state.scope_matches_work());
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
    fn resolved_tool_line_follows_navigation_query_and_edits() {
        let mut state = State {
            open: true,
            include_work: true,
            query: "hit".into(),
            ..Default::default()
        };
        let mut items = [tool("shell", "", "hit\nother\nhit")];
        let line = |state: &mut State, items: &[ConvItem]| {
            while state.refresh_budgeted(items, usize::MAX) {}
            state.resolved_hit(items).unwrap().output.unwrap().line
        };
        assert_eq!(line(&mut state, &items), 0);
        state.next();
        assert_eq!(line(&mut state, &items), 2);
        state.retain_prefix(1);
        assert!(state.resolved.is_some());
        assert!(state.resolved_hit(&items).is_none());
        assert_eq!(line(&mut state, &items), 2);
        state.query = "other".into();
        assert_eq!(line(&mut state, &items), 1);
        items[0] = tool("shell", "", "other\nhit\nhit");
        state.invalidate();
        assert_eq!(line(&mut state, &items), 0);
        state.close();
        assert!(state.resolved.is_none());
    }

    #[test]
    fn tool_output_target_maps_the_search_ordinal_onto_output_lines() {
        let query = Query::new("needle");
        let described = json!({ "description": "Run needle job", "command": "echo needle" });
        let fields = tool_search_fields("shell", &described, "first\nneedle here\nlast needle too");
        // Header (description), command body and then the output lines, in card order.
        let target = tool_output_target(&query, 2, &fields).expect("the third occurrence is in the output");
        assert_eq!((target.line, target.occurrence), (1, 0));
        assert_eq!(target.range, None);
        let target = tool_output_target(&query, 3, &fields).expect("the fourth occurrence is the last output line");
        assert_eq!((target.line, target.occurrence), (2, 0));
        // Header and command hits are painted normally and need no forced output line.
        assert_eq!(tool_output_target(&query, 0, &fields), None);
        assert_eq!(tool_output_target(&query, 1, &fields), None);
        // A bare tool shows its name as the header only once, never in two slots.
        let empty_args = json!({});
        let bare_fields = tool_search_fields("needle", &empty_args, "needle out");
        assert_eq!(tool_output_target(&query, 0, &bare_fields), None);
        let second = tool_output_target(&query, 1, &bare_fields).expect("the second occurrence is the output");
        assert_eq!((second.line, second.occurrence), (0, 0));
        // Several occurrences within one line keep their local ordinal.
        let plain = tool_search_fields("shell", &empty_args, "needle and NEEDLE");
        let repeated = tool_output_target(&query, 1, &plain).expect("the second output occurrence");
        assert_eq!((repeated.line, repeated.occurrence), (0, 1));
        // A multiline query within output maps to its starting line and local portion range.
        let multiline = Query::new("a\nb");
        let cross = tool_search_fields("shell", &empty_args, "a\nb");
        let mapped = tool_output_target(&multiline, 0, &cross).expect("cross-line match in output maps");
        assert_eq!((mapped.line, mapped.range), (0, Some((0, 1))));
        // Trailing line breaks are trimmed by the card, and both the scan and the mapper use the
        // same trimmed `ToolSearchFields.output`, so their counts agree.
        let trailing_nl = tool_search_fields("shell", &empty_args, "needle\n");
        assert_eq!(
            tool_output_target(&query, 0, &trailing_nl).map(|target| (target.line, target.occurrence)),
            Some((0, 0))
        );
        let two_nl = tool_search_fields("shell", &empty_args, "needle\nneedle");
        assert_eq!(
            tool_output_target(&query, 1, &two_nl).map(|target| (target.line, target.occurrence)),
            Some((1, 0))
        );
        // A multiline match starting on the first of two lines clamps its range to that line.
        let trailing = Query::new("needle\nneedle");
        let mapped = tool_output_target(&trailing, 0, &two_nl).expect("cross-line output match maps");
        assert_eq!((mapped.line, mapped.range), (0, Some((0, 6))));
        // Beyond the last occurrence.
        assert_eq!(tool_output_target(&query, 9, &plain), None);
        // Whitespace at either end is trimmed; an internal CRLF is searchable.
        assert!(Query::new("\nneedle\r\n").is_single_line());
        // CRLF output strips `\r` for galley text while preserving line indices.
        let crlf_two = Query::new("needle\r\nlast");
        let crlf_fields = tool_search_fields("shell", &empty_args, "alpha\r\nneedle\r\nlast");
        assert_eq!(
            tool_output_target(&crlf_two, 0, &crlf_fields).map(|t| (t.line, t.range)),
            Some((1, Some((0, 6))))
        );
    }

    #[test]
    fn large_tool_results_yield_between_rows_and_resume_without_double_counting() {
        let payload = "needle ".repeat(40_000);
        let items = vec![tool_args("shell", json!({}), &payload), user("needle")];
        let mut state = State {
            query: "needle".into(),
            include_work: true,
            ..Default::default()
        };
        assert!(state.refresh_budgeted(&items, 512));
        assert_eq!(state.scanned, 1);
        assert!(state.hit().is_none());
        assert!(!state.refresh_budgeted(&items, 512));
        assert_eq!(state.total(), 40_001);
        assert!(!state.refresh_budgeted(&items[..1], 512));
        assert_eq!(state.total(), 40_000);
    }

    #[test]
    fn turn_end_work_scope_counts_only_the_line_it_paints() {
        // Replied/interrupted receipts ignore summary; their raw status is never painted either.
        for status in ["replied", "interrupted"] {
            let items = vec![turn_end(status, "needle in summary")];
            assert_eq!(
                item_occurrences(&items[0], &Query::new("needle"), true, Language::English),
                0
            );
            assert_eq!(
                item_occurrences(&items[0], &Query::new("summary"), true, Language::English),
                0
            );
            let mut find = State {
                query: "needle".into(),
                include_work: true,
                ..Default::default()
            };
            find.refresh_budgeted(&items, usize::MAX);
            assert_eq!(find.counter(), "0/0", "{status} summary must not count in work scope");
            assert_eq!(find.hit(), None);
        }
        assert_eq!(
            item_occurrences(
                &turn_end("replied", "ignored"),
                &Query::new("turn ended (replied)"),
                true,
                Language::English,
            ),
            1
        );
        assert_eq!(
            item_occurrences(
                &turn_end("interrupted", "needle"),
                &Query::new("Stopped"),
                true,
                Language::English
            ),
            1
        );
        assert_eq!(
            item_occurrences(
                &turn_end("interrupted", "needle"),
                &Query::new("Stopped"),
                true,
                Language::Chinese
            ),
            0,
            "Chinese receipt paints 已停止, not Stopped"
        );
        assert_eq!(
            item_occurrences(
                &turn_end("interrupted", "needle"),
                &Query::new("已停止"),
                true,
                Language::Chinese
            ),
            1
        );
        // Error shows summary when non-empty; context_full replaces summary with its localized line.
        assert_eq!(
            item_occurrences(
                &turn_end("error", "needle"),
                &Query::new("needle"),
                true,
                Language::English
            ),
            1
        );
        assert_eq!(
            item_occurrences(
                &turn_end("context_full", "needle"),
                &Query::new("needle"),
                true,
                Language::English,
            ),
            0
        );
        assert_eq!(
            item_occurrences(
                &turn_end("context_full", "needle"),
                &Query::new("context window"),
                true,
                Language::English,
            ),
            1
        );
        // State-level language switching rescans localized receipt text.
        let mut chinese = State {
            query: "已停止".into(),
            include_work: true,
            ..Default::default()
        };
        chinese.set_language(Language::Chinese);
        chinese.refresh_budgeted(&[turn_end("interrupted", "Stopped")], usize::MAX);
        assert_eq!(chinese.counter(), "1/1");
        chinese.set_language(Language::English);
        while chinese.refresh_budgeted(&[turn_end("interrupted", "Stopped")], usize::MAX) {}
        assert_eq!(chinese.counter(), "0/0", "English receipt paints Stopped, not 已停止");
    }

    #[test]
    fn multiline_queries_count_within_a_field_and_never_across_fields() {
        // Command ends with "echo ok" and output starts with "ok": the join match lives in no galley.
        let items = vec![tool("shell", "echo ok", "ok\nnext")];
        assert!(find_matches(&items, "echo ok\nok").is_empty());
        assert!(find_matches(&items, "ok\necho").is_empty());
        // A multiline phrase wholly inside one field still counts.
        let command_multiline = vec![tool("shell", "first line\nsecond line", "plain output")];
        assert_eq!(find_matches(&command_multiline, "first line\nsecond line"), vec![0]);
        let output_multiline = vec![tool("shell", "echo ok", "alpha beta\ngamma delta")];
        assert_eq!(find_matches(&output_multiline, "beta\ngamma"), vec![0]);
        // Bare tool name appears once in the shared field list: ordinal 1 is the first output hit.
        let bare_named = tool_args("grep", json!({}), "plain\ngrep hit");
        let empty_args = json!({});
        let fields = tool_search_fields("grep", &empty_args, "plain\ngrep hit");
        assert_eq!(
            item_occurrences(&bare_named, &Query::new("grep"), true, Language::English),
            2
        );
        assert_eq!(tool_output_target(&Query::new("grep"), 0, &fields), None);
        let target = tool_output_target(&Query::new("grep"), 1, &fields).expect("ordinal 1 is the first output hit");
        assert_eq!((target.line, target.occurrence), (1, 0));
    }

    #[test]
    fn a_reply_counts_within_a_markdown_block_and_never_across_two() {
        // Two paragraphs are two galleys: a phrase spanning the boundary is painted nowhere.
        let items = vec![assistant("end of one\n\nstart of two")];
        assert!(find_matches(&items, "one\nstart").is_empty());
        // Inline styling is not a block boundary, so a phrase may cross it.
        let styled = vec![assistant("plain **bold** tail")];
        assert_eq!(find_matches(&styled, "plain bold tail"), vec![0]);
        // A hard line break inside a paragraph stays inside one block (the break's own trailing
        // spaces are not text).
        let hard = vec![assistant("first  \nsecond")];
        assert_eq!(find_matches(&hard, "first\nsecond"), vec![0]);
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
        assert_eq!(
            state.scroll_to,
            Some(0),
            "scroll target published once the wider scan finishes"
        );
        assert_eq!(state.counter(), "1/4", "2 in user + 2 in tool args/result");
    }

    #[test]
    fn suffix_edits_keep_the_scanned_prefix_but_drop_stale_counts_hints_and_targets() {
        let mut state = State {
            query: "needle".into(),
            ..State::default()
        };
        let mut items = [user("needle"), intermediate("needle"), user("needle needle")];
        assert!(state.refresh_budgeted(&items, 2));
        state.retain_prefix(2);
        assert!(!state.refresh_budgeted(&items, 1));
        assert!(state.scope_matches_work());
        state.previous();
        assert_eq!(state.hit(), Some((2, 1)));
        state.last_revealed = state.hit();
        items[1] = assistant("other");
        items[2] = user("other");
        state.retain_prefix(1);
        assert!(state.last_revealed.is_none() && state.scroll_to.is_none());
        assert!(!state.scope_matches_work());
        assert!(!state.refresh_budgeted(&items, 2));
        assert_eq!(state.hit(), Some((0, 0)));
        assert_eq!(state.counter(), "1/1");
    }

    #[test]
    fn shorter_same_identity_items_drop_stale_scanned_offsets() {
        let mut state = State {
            query: "needle".into(),
            ..State::default()
        };
        let long = [user("needle"), assistant("other"), user("needle tail")];
        assert!(state.refresh_budgeted(&long, 2));
        assert_eq!(state.scanned, 2);
        let short = [user("miss")];
        assert!(!state.refresh_budgeted(&short, 8));
        assert_eq!(state.total(), 0);
        assert_eq!(state.hit(), None);
        assert_eq!(state.scanned, 1);
        assert_eq!(state.counter(), "0/0");
    }
}
