//! Per-file parsing and inline highlighting for Changes, and layout shared by both diff panels.
//!
//! Git emits one `diff --git` section per changed file, in the same order as the `--numstat`
//! listing that becomes [`barehand_snapshot::Patch::files`]. This module turns that text into
//! per-file hunks and pairs the removed/added lines of each hunk. Paired lines get a character
//! level diff; only the spans that actually differ are painted red or green, while the text the
//! two lines still share stays neutral. The parser is deliberately independent of egui so the
//! worker can run it before publishing a readout to the UI.

use std::sync::{Arc, Mutex};

use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::{self, Palette};
use barehand_ui::widgets::{self, layout_text, paint_galley};
use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId, Pos2, Rect, Ui, Vec2};

use crate::gui::i18n::t;
use crate::gui::selectable;

/// The workbench already scrolls both panels. Reserve a fixed-pitch list once, then build only
/// the rows in that viewport. Each row uses its own persistent interaction ids; keep the auto ids
/// of subsequent fields stable too, including when the entire list scrolls out of view.
pub(super) fn visible_rows(ui: &mut Ui, count: usize, height: f32) -> impl Iterator<Item = (usize, Rect)> + use<> {
    let gap = ui.spacing().item_spacing.y;
    let pitch = height + gap;
    let mut list = Rect::NOTHING;
    let mut visible = 0..0;
    if count > 0 {
        list = ui
            .allocate_space(Vec2::new(ui.available_width(), count as f32 * pitch - gap))
            .1;
        ui.skip_ahead_auto_ids(count - 1);
        let clip = ui.clip_rect().intersect(list);
        if clip.is_positive() {
            let first = ((clip.top() - list.top()) / pitch).floor() as usize;
            let end = ((clip.bottom() - list.top()) / pitch).ceil() as usize;
            visible = first..end.min(count);
        }
    }
    visible.map(move |index| {
        let top = list.min + Vec2::new(0.0, index as f32 * pitch);
        (index, Rect::from_min_size(top, Vec2::new(list.width(), height)))
    })
}

/// A fold's child can have unbounded height. Centre against the original viewport, never infinity,
/// and reserve the actual wrapped text height when a narrow panel needs more than the usual card.
pub(super) fn empty_panel(
    ui: &mut Ui,
    icons: &mut IconCache,
    palette: Palette,
    icon: &str,
    title: &str,
    body: &str,
    available: Vec2,
) {
    let width = (available.x - 36.0).max(1.0);
    let title = layout_text(
        ui.ctx(),
        title,
        FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
        palette.ink,
        width,
        Some(20.0),
    );
    let body = layout_text(
        ui.ctx(),
        body,
        FontId::new(12.5, fonts::regular()),
        palette.muted,
        (width - 30.0).max(100.0).min(width),
        Some(18.0),
    );
    let body_y = 46.0 + title.size().y + 6.0;
    let height = (body_y + body.size().y).max(130.0);
    let available_y = if available.y.is_finite() {
        available.y
    } else {
        ui.clip_rect().bottom() - ui.cursor().top()
    };
    ui.add_space(((available_y - height) * 0.5).max(24.0));
    let (_, rect) = ui.allocate_space(Vec2::new(available.x, height));
    let center = rect.center().x;
    icons.paint(
        ui.ctx(),
        ui.painter(),
        icon,
        Rect::from_center_size(Pos2::new(center, rect.top() + 20.0), Vec2::splat(28.0)),
        palette.muted,
    );
    for (galley, y) in [(title, 46.0), (body, body_y)] {
        paint_galley(
            ui.painter(),
            Pos2::new(center - galley.size().x * 0.5, rect.top() + y),
            galley,
        );
    }
}

/// Geometry belongs to the immutable parsed payload, not the egui context. It disappears with the
/// panel payload and is shared by the short-lived closing animation. Never retain offscreen meshes.
#[derive(Clone, Default)]
pub(super) struct RowCache(Arc<Mutex<Option<Arc<MeasuredRows>>>>);

pub(super) struct MeasuredRows {
    key: [u32; 3],
    pub rows: Vec<selectable::WrappedLine>,
}

impl RowCache {
    pub(super) fn get(
        &self,
        ui: &Ui,
        width: f32,
        font: &FontId,
        build: impl FnOnce() -> Vec<selectable::WrappedLine>,
    ) -> Arc<MeasuredRows> {
        let key = [
            width.to_bits(),
            ui.ctx().pixels_per_point().to_bits(),
            ui.fonts_mut(|fonts| fonts.glyph_width(font, 'M')).to_bits(),
        ];
        let mut cached = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(layout) = cached.as_ref().filter(|layout| layout.key == key) {
            return Arc::clone(layout);
        }
        let layout = Arc::new(MeasuredRows { key, rows: build() });
        *cached = Some(Arc::clone(&layout));
        layout
    }
}

impl std::fmt::Debug for RowCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RowCache")
    }
}

/// The DP table is `(old_middle + 1) * (new_middle + 1)` cells. A paired line whose *differing*
/// middle is larger than this is highlighted conservatively: the whole differing middle is marked
/// changed instead of spending unbounded time on an LCS. Common prefixes and suffixes are removed
/// before this check, so ordinary code edits almost always fit.
const MAX_INLINE_LCS_CELLS: usize = 250_000;

/// The grey hunk band's text inset and the gap between the band and the first diff row. The
/// padding belongs to the band, so the text and the band edge never touch.
const HUNK_BAND_PAD_X: f32 = 8.0;
const HUNK_BAND_PAD_Y: f32 = 6.0;
/// One 6 px gap, the same between hunks as between a hunk band and its first diff row.
const HUNK_BAND_GAP: f32 = 6.0;

/// One file's section of the unified diff.
#[derive(Clone, Debug)]
pub(crate) struct FileDiff {
    /// Repo-relative path, decoded from git's optional C-style quoting. The UI aligns sections with
    /// `FileStatus` rows by position, because both listings come from the same ordered git walk.
    pub(crate) path: String,
    pub(crate) body: DiffBody,
    digits: usize,
    layout: RowCache,
}

impl PartialEq for FileDiff {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path && self.body == other.body
    }
}

impl Eq for FileDiff {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DiffBody {
    /// Text hunks. An empty list is a valid text diff with no textual change (mode-only changes,
    /// an added or deleted empty file, and a section cut before its first hunk).
    Hunks(Vec<Hunk>),
    /// `Binary files … differ` or a `GIT binary patch` payload.
    Binary,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Hunk {
    /// The `@@ -a,b +c,d @@ …` line, kept verbatim so the reader sees the ranges and function.
    pub(crate) header: String,
    pub(crate) lines: Vec<DiffLine>,
    /// Position of the header in the flat list of logical rows, including earlier headers.
    first_row: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineKind {
    Context,
    Removed,
    Added,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiffLine {
    pub(crate) kind: LineKind,
    pub(crate) spans: Vec<DiffSpan>,
    /// The line's number on the old side, when it exists there (context and removed lines).
    pub(crate) old_line: Option<u32>,
    /// The line's number on the new side, when it exists there (context and added lines).
    pub(crate) new_line: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SpanKind {
    /// Text shared with the paired line (or an unchanged context line).
    Same,
    Removed,
    Added,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DiffSpan {
    pub(crate) kind: SpanKind,
    pub(crate) text: String,
}

/// Parse a git unified diff into one section per `diff --git` header.
///
/// A truncated patch simply yields the sections and hunks that were fully written; the caller
/// reports [`barehand_snapshot::Patch::cut`] separately. Text that does not begin with a
/// `diff --git` header (some hand-written diffs) yields no sections.
pub(crate) fn parse(patch: &str) -> Vec<FileDiff> {
    let mut files = Vec::new();
    let mut current: Option<RawSection<'_>> = None;
    for line in patch.split('\n') {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(section) = current.take() {
                files.push(section.finish());
            }
            current = Some(RawSection {
                git_line: rest,
                lines: Vec::new(),
            });
        } else if let Some(section) = current.as_mut() {
            section.lines.push(line);
        }
    }
    if let Some(section) = current {
        files.push(section.finish());
    }
    files
}

struct RawSection<'a> {
    /// The text after `diff --git ` on the section's first line.
    git_line: &'a str,
    lines: Vec<&'a str>,
}

impl RawSection<'_> {
    fn finish(self) -> FileDiff {
        let mut minus: Option<String> = None;
        let mut plus: Option<String> = None;
        let mut binary = false;
        let mut cursor = 0;
        // Only the header block before the first hunk is a header. An added line whose content
        // begins `++ ` renders as `+++ …` and must not be mistaken for a file header.
        while cursor < self.lines.len() {
            let line = self.lines[cursor].trim_end_matches('\r');
            if line.starts_with("@@ ") {
                break;
            }
            if line == "GIT binary patch" || line.starts_with("Binary files ") {
                binary = true;
                break;
            }
            if let Some(rest) = line.strip_prefix("--- ") {
                minus = path_field(rest, "a/");
            } else if let Some(rest) = line.strip_prefix("+++ ") {
                plus = path_field(rest, "b/");
            }
            cursor += 1;
        }

        let path = plus
            .or(minus)
            .or_else(|| git_header_path(self.git_line))
            .or_else(|| binary_path(&self.lines))
            .unwrap_or_default();

        if binary {
            return FileDiff {
                path,
                body: DiffBody::Binary,
                digits: 0,
                layout: RowCache::default(),
            };
        }

        let mut hunks = Vec::new();
        let mut header: Option<&str> = None;
        let mut raw_lines: Vec<(&str, LineKind)> = Vec::new();
        for raw in &self.lines[cursor..] {
            let line = raw.trim_end_matches('\r');
            if line.starts_with("@@ ") {
                flush_hunk(&mut hunks, header, &mut raw_lines);
                header = Some(line);
                continue;
            }
            let Some(_) = header else { continue };
            // `\ No newline at end of file` annotates the previous removal/addition. Skipping it
            // must not split a delete/add pair, so it does not flush the pending hunk region.
            if line.starts_with('\\') {
                continue;
            }
            let kind = match line.as_bytes().first() {
                Some(b' ') => LineKind::Context,
                Some(b'-') => LineKind::Removed,
                Some(b'+') => LineKind::Added,
                _ => continue,
            };
            raw_lines.push((&line[1..], kind));
        }
        flush_hunk(&mut hunks, header, &mut raw_lines);

        FileDiff {
            path,
            digits: hunk_digits(&hunks).max(2),
            layout: RowCache::default(),
            body: DiffBody::Hunks(hunks),
        }
    }
}

fn flush_hunk<'a>(hunks: &mut Vec<Hunk>, header: Option<&'a str>, raw: &mut Vec<(&'a str, LineKind)>) {
    let Some(header) = header else {
        raw.clear();
        return;
    };
    let mut lines = Vec::with_capacity(raw.len());
    let mut index = 0;
    while index < raw.len() {
        let (text, kind) = raw[index];
        if kind == LineKind::Context {
            lines.push(DiffLine {
                kind,
                spans: whole_span(text, SpanKind::Same),
                old_line: None,
                new_line: None,
            });
            index += 1;
            continue;
        }

        // A change region runs until the next context line. Git writes all removals of a region
        // before all additions, so consecutive removal/addition runs pair by position.
        let region_start = index;
        while index < raw.len() && raw[index].1 != LineKind::Context {
            index += 1;
        }
        let region = &raw[region_start..index];
        let mut at = 0;
        while at < region.len() {
            let mut removed_start = at;
            while at < region.len() && region[at].1 == LineKind::Removed {
                at += 1;
            }
            let removed = &region[removed_start..at];
            removed_start = at;
            while at < region.len() && region[at].1 == LineKind::Added {
                at += 1;
            }
            let added = &region[removed_start..at];
            push_change_region(&mut lines, removed, added);
        }
    }
    // Number the lines from the hunk's own ranges so the gutter shows real file line numbers even
    // when the hunk starts deep in a file.
    let (mut old_line, mut new_line) = hunk_starts(header);
    for line in &mut lines {
        match line.kind {
            LineKind::Context => {
                line.old_line = Some(old_line);
                line.new_line = Some(new_line);
                old_line = old_line.saturating_add(1);
                new_line = new_line.saturating_add(1);
            }
            LineKind::Removed => {
                line.old_line = Some(old_line);
                old_line = old_line.saturating_add(1);
            }
            LineKind::Added => {
                line.new_line = Some(new_line);
                new_line = new_line.saturating_add(1);
            }
        }
    }
    hunks.push(Hunk {
        first_row: hunks.last().map_or(0, |h| h.first_row + h.lines.len() + 1),
        header: header.to_owned(),
        lines,
    });
    raw.clear();
}

/// The old and new starting line numbers in a `@@ -a,b +c,d @@` hunk header.
fn hunk_starts(header: &str) -> (u32, u32) {
    let mut fields = header.split_whitespace().skip(1);
    let old = fields
        .next()
        .and_then(|field| field.strip_prefix('-'))
        .and_then(|range| range.split(',').next())
        .and_then(|number| number.parse().ok())
        .unwrap_or(0);
    let new = fields
        .next()
        .and_then(|field| field.strip_prefix('+'))
        .and_then(|range| range.split(',').next())
        .and_then(|number| number.parse().ok())
        .unwrap_or(0);
    (old, new)
}

fn push_change_region(lines: &mut Vec<DiffLine>, removed: &[(&str, LineKind)], added: &[(&str, LineKind)]) {
    let paired = removed.len().min(added.len());
    let mut removed_spans = Vec::with_capacity(removed.len());
    let mut added_spans = Vec::with_capacity(added.len());
    for index in 0..paired {
        let (old, new) = inline_spans(removed[index].0, added[index].0);
        removed_spans.push(old);
        added_spans.push(new);
    }
    for (text, _) in &removed[paired..] {
        removed_spans.push(whole_span(text, SpanKind::Removed));
    }
    for (text, _) in &added[paired..] {
        added_spans.push(whole_span(text, SpanKind::Added));
    }
    lines.extend(removed_spans.into_iter().map(|spans| DiffLine {
        kind: LineKind::Removed,
        spans,
        old_line: None,
        new_line: None,
    }));
    lines.extend(added_spans.into_iter().map(|spans| DiffLine {
        kind: LineKind::Added,
        spans,
        old_line: None,
        new_line: None,
    }));
}

fn whole_span(text: &str, kind: SpanKind) -> Vec<DiffSpan> {
    if text.is_empty() {
        Vec::new()
    } else {
        vec![DiffSpan {
            kind,
            text: text.to_owned(),
        }]
    }
}

/// Character-level diff of one paired removed/added line pair.
///
/// The result is two span lists that concatenate back to the original lines. Shared prefixes and
/// suffixes are peeled off first; the remaining middle uses an LCS over Unicode scalar values, so
/// no span ever cuts a UTF-8 code point. If the middle exceeds [`MAX_INLINE_LCS_CELLS`], the two
/// middles are emitted as one removed and one added span, which is conservative (it may paint a
/// shared character as changed) but cannot make parsing time grow without bound.
pub(crate) fn inline_spans(old: &str, new: &str) -> (Vec<DiffSpan>, Vec<DiffSpan>) {
    let old_chars: Vec<char> = old.chars().collect();
    let new_chars: Vec<char> = new.chars().collect();
    let prefix = old_chars
        .iter()
        .zip(&new_chars)
        .take_while(|(left, right)| left == right)
        .count();
    let suffix = old_chars[prefix..]
        .iter()
        .rev()
        .zip(new_chars[prefix..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    let old_end = old_chars.len() - suffix;
    let new_end = new_chars.len() - suffix;
    let old_middle = &old_chars[prefix..old_end];
    let new_middle = &new_chars[prefix..new_end];

    let mut old_spans = Vec::new();
    let mut new_spans = Vec::new();
    push_chars(&mut old_spans, SpanKind::Same, &old_chars[..prefix]);
    push_chars(&mut new_spans, SpanKind::Same, &new_chars[..prefix]);
    // Plain insertions and deletions need no DP table, even for very long lines.
    if !old_middle.is_empty()
        && !new_middle.is_empty()
        && old_middle.len().saturating_mul(new_middle.len()) <= MAX_INLINE_LCS_CELLS
    {
        push_lcs(&mut old_spans, &mut new_spans, old_middle, new_middle);
    } else {
        push_chars(&mut old_spans, SpanKind::Removed, old_middle);
        push_chars(&mut new_spans, SpanKind::Added, new_middle);
    }
    push_chars(&mut old_spans, SpanKind::Same, &old_chars[old_end..]);
    push_chars(&mut new_spans, SpanKind::Same, &new_chars[new_end..]);
    (old_spans, new_spans)
}

fn push_lcs(old_spans: &mut Vec<DiffSpan>, new_spans: &mut Vec<DiffSpan>, old: &[char], new: &[char]) {
    let width = new.len() + 1;
    let mut table = vec![0u32; (old.len() + 1) * width];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            table[i * width + j] = if old[i] == new[j] {
                table[(i + 1) * width + j + 1] + 1
            } else {
                table[(i + 1) * width + j].max(table[i * width + j + 1])
            };
        }
    }
    let mut i = 0;
    let mut j = 0;
    while i < old.len() && j < new.len() {
        if old[i] == new[j] {
            push_char(old_spans, SpanKind::Same, old[i]);
            push_char(new_spans, SpanKind::Same, new[j]);
            i += 1;
            j += 1;
        } else if table[(i + 1) * width + j] >= table[i * width + j + 1] {
            push_char(old_spans, SpanKind::Removed, old[i]);
            i += 1;
        } else {
            push_char(new_spans, SpanKind::Added, new[j]);
            j += 1;
        }
    }
    push_chars(old_spans, SpanKind::Removed, &old[i..]);
    push_chars(new_spans, SpanKind::Added, &new[j..]);
}

fn push_chars(spans: &mut Vec<DiffSpan>, kind: SpanKind, chars: &[char]) {
    if chars.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.kind == kind
    {
        last.text.extend(chars);
    } else {
        spans.push(DiffSpan {
            kind,
            text: chars.iter().collect(),
        });
    }
}

fn push_char(spans: &mut Vec<DiffSpan>, kind: SpanKind, character: char) {
    push_chars(spans, kind, &[character]);
}

/// A `---`/`+++` field: an optional C-quoted path, or a path optionally followed by a tab and a
/// timestamp. `/dev/null` means the file did not exist on that side.
fn path_field(raw: &str, prefix: &str) -> Option<String> {
    let raw = raw.trim_end_matches('\r');
    let path = if raw.starts_with('"') {
        quoted(raw)?
    } else {
        raw.split('\t').next().unwrap_or(raw).to_owned()
    };
    if path == "/dev/null" {
        return None;
    }
    Some(path.strip_prefix(prefix).unwrap_or(path.as_str()).to_owned())
}

fn binary_path(lines: &[&str]) -> Option<String> {
    for line in lines {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("Binary files ")
            && let Some((_, right)) = rest.split_once(" and ")
        {
            let right = right.strip_suffix(" differ").unwrap_or(right);
            if let Some(path) = right.strip_prefix("b/") {
                return Some(path.to_owned());
            }
        }
    }
    None
}

/// Recover the path from `diff --git a/<path> b/<path>` (the header uses no-renames in this app).
/// Quoted headers are unescaped; for the unquoted form only the matching `a/… b/…` shape is
/// trusted, because spaces in a path make a split on the last space unsafe.
fn git_header_path(rest: &str) -> Option<String> {
    if rest.starts_with('"') {
        let (first, consumed) = quoted_with_len(rest)?;
        let second = rest[consumed..].trim_start();
        let (second, _) = quoted_with_len(second)?;
        let path = second.strip_prefix("b/")?.to_owned();
        if first.strip_prefix("a/") == Some(path.as_str()) {
            return Some(path);
        }
        return None;
    }
    let split = rest.rfind(" b/")?;
    let left = rest[..split].strip_prefix("a/")?;
    let right = rest[split + 1..].strip_prefix("b/")?;
    (left == right).then(|| right.to_owned())
}

/// Decode one C-quoted git path, returning the value and how many bytes it consumed.
fn quoted_with_len(raw: &str) -> Option<(String, usize)> {
    if !raw.starts_with('"') {
        return None;
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 1;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => {
                return Some((String::from_utf8_lossy(&out).into_owned(), index + 1));
            }
            b'\\' if index + 1 < bytes.len() => {
                index += 1;
                let escaped = bytes[index];
                if (b'0'..=b'7').contains(&escaped) {
                    let mut value = u16::from(escaped - b'0');
                    let mut digits = 1;
                    while digits < 3 && index + 1 < bytes.len() && (b'0'..=b'7').contains(&bytes[index + 1]) {
                        index += 1;
                        value = value * 8 + u16::from(bytes[index] - b'0');
                        digits += 1;
                    }
                    out.push(value as u8);
                } else {
                    out.push(match escaped {
                        b'a' => 0x07,
                        b'b' => 0x08,
                        b'f' => 0x0c,
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b't' => b'\t',
                        b'v' => 0x0b,
                        other => other,
                    });
                }
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    None
}

fn quoted(raw: &str) -> Option<String> {
    quoted_with_len(raw).map(|(value, _)| value)
}

/// Draw one file's expanded diff. `truncated` means the stored patch was cut before this section
/// could be completed: either the section is missing, or it is the final section of a cut patch.
pub(crate) fn draw(
    ui: &mut Ui,
    file: Option<&FileDiff>,
    truncated: bool,
    width: f32,
    palette: Palette,
    language: barehand_core::config::Language,
) {
    let Some(file) = file else {
        let text = if truncated {
            t(
                language,
                "The stored diff was truncated before this file.",
                "存储的差异在此文件之前已截断。",
            )
        } else {
            t(language, "No diff was recorded for this file.", "此文件没有记录差异。")
        };
        note(ui, text, width, palette);
        return;
    };
    match &file.body {
        DiffBody::Binary => note(
            ui,
            t(
                language,
                "Binary file — no textual diff.",
                "二进制文件 — 没有文本差异。",
            ),
            width,
            palette,
        ),
        DiffBody::Hunks(hunks) if hunks.is_empty() && truncated => note(
            ui,
            t(
                language,
                "The stored diff was truncated before this file's first hunk.",
                "存储的差异在此文件的第一个差异段之前已截断。",
            ),
            width,
            palette,
        ),
        DiffBody::Hunks(hunks) if hunks.is_empty() => {
            note(ui, t(language, "No textual changes.", "没有文本改动。"), width, palette)
        }
        DiffBody::Hunks(hunks) => draw_hunks(ui, file, hunks, width, palette),
    }
}

fn note(ui: &mut Ui, text: &str, width: f32, palette: Palette) {
    let job = LayoutJob::simple(
        text.to_owned(),
        FontId::new(12.0, fonts::regular()),
        palette.muted,
        width.max(1.0),
    );
    let galley = ui.ctx().fonts_mut(|fonts| fonts.layout_job(job));
    let rect = Rect::from_min_size(ui.cursor().min, Vec2::new(width, galley.size().y));
    selectable::galley(ui, rect, galley);
}

/// Local diff colours derived from the theme's existing `add`/`del` diff washes. The row wash is
/// the theme's subtle overlay; the differing characters get the same hue at a higher alpha, so
/// both light and dark themes keep their own red/green without extra palette fields.
struct DiffColors {
    row_added: Color32,
    row_removed: Color32,
    mark_added: Color32,
    mark_removed: Color32,
    /// Neutral overlay behind a hunk header; reads as grey over the code background.
    hunk: Color32,
    gutter: Color32,
    marker: Color32,
    context: Color32,
    same: Color32,
    added: Color32,
    removed: Color32,
}

impl DiffColors {
    fn for_palette(palette: Palette) -> Self {
        Self {
            row_added: palette.add,
            row_removed: palette.del,
            mark_added: stronger(palette.add, 1.9),
            mark_removed: stronger(palette.del, 1.9),
            hunk: palette.fill_strong,
            gutter: palette.faint,
            marker: palette.muted,
            context: palette.soft,
            same: palette.ink,
            added: palette.ok,
            removed: palette.red,
        }
    }
}

/// The same colour with its alpha raised, made opaque enough to read as a highlight over the row
/// wash without turning into a solid block that would hide text selection.
fn stronger(color: Color32, factor: f32) -> Color32 {
    let alpha = ((color.a() as f32) * factor).round().clamp(1.0, 220.0) as u8;
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

fn hunk_digits(hunks: &[Hunk]) -> usize {
    let mut widest = 1usize;
    for hunk in hunks {
        for line in &hunk.lines {
            for number in [line.old_line, line.new_line].into_iter().flatten() {
                widest = widest.max(number.max(1).ilog10() as usize + 1);
            }
        }
    }
    widest
}

/// Split a unified-diff hunk header at its second `@@`. Line one is the range only
/// (`@@ -a,b +c,d`), and line two starts with the second `@@` followed by the function/context
/// text. A bare header still gets its second `@@` on line two, consistently with every other
/// hunk. Both lines have their redundant spaces pruned. A header without two markers is returned
/// on one line, since there is no second marker to move.
fn hunk_header_parts(header: &str) -> (String, Option<String>) {
    let Some(first) = header.find("@@") else {
        return (crate::compact_text(header), None);
    };
    let rest = &header[first + 2..];
    let Some(second) = rest.find("@@") else {
        return (crate::compact_text(header), None);
    };
    let second_at = first + 2 + second;
    (
        crate::compact_text(&header[..second_at]),
        Some(crate::compact_text(&header[second_at..])),
    )
}

fn draw_hunks(ui: &mut Ui, file: &FileDiff, hunks: &[Hunk], width: f32, palette: Palette) {
    let colors = DiffColors::for_palette(palette);
    let font = FontId::new(12.0, fonts::named(fonts::MONO));
    let line_height = Some(18.0);
    let format = |color: Color32, background: Color32| TextFormat {
        font_id: font.clone(),
        color,
        background,
        line_height,
        ..Default::default()
    };
    let marker_format = format(colors.marker, Color32::TRANSPARENT);
    let context_format = format(colors.context, Color32::TRANSPARENT);
    let same_format = format(colors.same, Color32::TRANSPARENT);
    // Only the differing runs carry a strong wash and the bright red/green text. The rest of a
    // removed/added line keeps the neutral text colour on top of the row wash.
    let removed_format = format(colors.removed, colors.mark_removed);
    let added_format = format(colors.added, colors.mark_added);

    let width = width.max(1.0);
    let painter = ui.painter().clone();
    let number = widgets::value_line(
        ui.ctx(),
        format_args!("{:0width$}", 0, width = file.digits),
        font.clone(),
        colors.gutter,
    );
    let gutter = number.size().x.ceil() + 2.0 * super::review::GAP;
    let gutter_width = if width >= gutter + 2.0 * font.size { gutter } else { 0.0 };
    let code_width = width - gutter_width;
    let pad_x = HUNK_BAND_PAD_X.min((width - 1.0) * 0.5);
    let inner_width = width - pad_x * 2.0;
    let header = |hunk: &Hunk| {
        let mut job = LayoutJob::default();
        job.wrap.max_width = inner_width;
        job.wrap.break_anywhere = true;
        let (mut text, marker) = hunk_header_parts(&hunk.header);
        if let Some(marker) = marker {
            text.push('\n');
            text.push_str(&marker);
        }
        job.append(&text, 0.0, marker_format.clone());
        painter.layout_job(job)
    };
    let code = |line: &DiffLine| {
        let mut job = LayoutJob::default();
        job.wrap.max_width = code_width;
        job.wrap.break_anywhere = true;
        let marker = match line.kind {
            LineKind::Context => " ",
            LineKind::Removed => "-",
            LineKind::Added => "+",
        };
        job.append(marker, 0.0, marker_format.clone());
        for span in &line.spans {
            let style = match span.kind {
                SpanKind::Removed => &removed_format,
                SpanKind::Added => &added_format,
                SpanKind::Same if line.kind == LineKind::Context => &context_format,
                SpanKind::Same => &same_format,
            };
            job.append(&span.text, 0.0, style.clone());
        }
        painter.layout_job(job)
    };
    // Measure actual wrapped heights once per width and font scale, not once per frame. `start`
    // identifies the hunk; the difference from `first_row` identifies the line within that hunk.
    let layout = file.layout.get(ui, width, &font, || {
        let mut rows = Vec::with_capacity(hunks.last().map_or(0, |h| h.first_row + h.lines.len() + 1));
        let mut bottom = 0.0;
        for (start, hunk) in hunks.iter().enumerate() {
            if start > 0 {
                bottom += HUNK_BAND_GAP;
            }
            bottom += header(hunk).size().y + HUNK_BAND_PAD_Y * 2.0 + HUNK_BAND_GAP;
            rows.push(selectable::WrappedLine { start, bottom });
            for line in &hunk.lines {
                bottom += code(line).size().y.max(18.0);
                rows.push(selectable::WrappedLine { start, bottom });
            }
        }
        rows
    });
    let rows = &layout.rows;
    let height = rows.last().map_or(0.0, |row| row.bottom);
    // One allocation fixes the scroll extent even if all rows are offscreen. Reserve one child
    // id per logical row so scrolling doesn't retarget an existing cross-widget selection.
    ui.scope_builder(
        egui::UiBuilder::new().layout(egui::Layout::top_down(egui::Align::Min)),
        |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let (_, rect) = ui.allocate_space(Vec2::new(width, height));
            let clip = ui.clip_rect().intersect(rect);
            let painter = ui.painter().with_clip_rect(clip);
            let mut next = 0;
            for index in selectable::LayoutBands::new(ui).lines(rows, rect.top()) {
                ui.skip_ahead_auto_ids(index - next);
                next = index + 1;
                let row = &rows[index];
                let hunk = &hunks[row.start];
                let top = selectable::line_top(rows, index);
                let y = rect.top() + top;
                let (text_rect, galley) = if index == hunk.first_row {
                    let y = if row.start > 0 { y + HUNK_BAND_GAP } else { y };
                    let galley = header(hunk);
                    let band = Rect::from_min_size(
                        Pos2::new(rect.left(), y),
                        Vec2::new(width, galley.size().y + HUNK_BAND_PAD_Y * 2.0),
                    );
                    painter.rect_filled(band, theme::ROW_RADIUS * 0.5, colors.hunk);
                    super::review::stripe(&painter, band, palette.violet);
                    (band.shrink2(Vec2::new(pad_x, HUNK_BAND_PAD_Y)), galley)
                } else {
                    let line = &hunk.lines[index - hunk.first_row - 1];
                    let band = Rect::from_min_size(Pos2::new(rect.left(), y), Vec2::new(width, row.bottom - top));
                    let wash = match line.kind {
                        LineKind::Removed => Some(colors.row_removed),
                        LineKind::Added => Some(colors.row_added),
                        LineKind::Context => None,
                    };
                    if let Some(wash) = wash {
                        painter.rect_filled(band, 0.0, wash);
                        super::review::stripe(
                            &painter,
                            band,
                            if matches!(line.kind, LineKind::Added) {
                                colors.added
                            } else {
                                colors.removed
                            },
                        );
                    }
                    let contents = code(line);
                    let number = match line.kind {
                        LineKind::Removed => line.old_line.or(line.new_line),
                        LineKind::Added | LineKind::Context => line.new_line.or(line.old_line),
                    };
                    if gutter_width > 0.0
                        && let Some(number) = number
                    {
                        let galley = widgets::value_line(ui.ctx(), number, font.clone(), colors.gutter);
                        painter.galley(
                            Pos2::new(
                                rect.left() + gutter_width - super::review::GAP - galley.size().x,
                                widgets::gutter_number_top(Some(&contents), &galley, y, 18.0),
                            ),
                            galley,
                            Color32::PLACEHOLDER,
                        );
                    }
                    let pos = Pos2::new(rect.left() + gutter_width, y);
                    (Rect::from_min_size(pos, Vec2::new(code_width, band.height())), contents)
                };
                let mut text_ui = ui.new_child(egui::UiBuilder::new().max_rect(text_rect));
                text_ui.set_clip_rect(clip);
                selectable::galley(&mut text_ui, text_rect, galley);
            }
            ui.skip_ahead_auto_ids(rows.len() - next);
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_lists_keep_the_full_scroll_extent_and_following_ids_at_any_offset() {
        let ctx = egui::Context::default();
        let mut after = None;
        for offset in [0, 12_345, 19_999, 20_001] {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(240.0);
                ui.spacing_mut().item_spacing.y = 4.0;
                let origin = ui.cursor().min;
                let clip = Rect::from_min_size(
                    origin + Vec2::new(0.0, offset as f32 * 32.0 + 7.0),
                    Vec2::new(240.0, 64.0),
                );
                ui.set_clip_rect(clip);
                let rows: Vec<_> = visible_rows(ui, 20_000, 28.0).collect();
                assert_eq!(rows.len(), 20_000usize.saturating_sub(offset).min(3));
                for (i, (index, rect)) in rows.iter().enumerate() {
                    assert_eq!(*index, offset + i);
                    assert!(rect.intersects(clip));
                }
                assert_eq!(ui.cursor().top() - origin.y, 20_000.0 * 32.0);
                let next = ui.next_auto_id();
                assert_eq!(*after.get_or_insert(next), next);
                assert_eq!(visible_rows(ui, 0, 28.0).count(), 0);
                assert_eq!(ui.next_auto_id(), next);
            });
            output.drop_without_applying_deltas();
        }
    }

    #[test]
    fn large_wrapped_diffs_cache_geometry_but_visit_both_view_and_selection() {
        let mut patch = "diff --git a/f b/f\n@@ -0,0 +1,2048 @@\n".to_owned();
        for i in 0..2048 {
            patch.push_str(&format!("+row {i} with enough 漢字 text to wrap\n"));
        }
        let files = parse(&patch);
        let file = &files[0];
        assert_eq!(file.digits, 4);
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let frame = |width: f32| {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(width);
                ui.set_clip_rect(Rect::from_min_size(ui.cursor().min, Vec2::new(width, 100.0)));
                draw(
                    ui,
                    Some(file),
                    false,
                    width,
                    Palette::dark(),
                    barehand_core::config::Language::English,
                );
                assert!(ui.min_rect().width() <= width + 1.0);
            });
            assert!(output.shapes.len() < 100, "offscreen rows must not become shapes");
            output.drop_without_applying_deltas();
            file.layout.0.lock().unwrap().as_ref().unwrap().clone()
        };
        let wide = frame(480.0);
        assert!(Arc::ptr_eq(&wide, &frame(480.0)));
        assert_eq!(wide.rows.len(), 2049);
        let narrow = frame(78.0);
        assert!(narrow.rows.last().unwrap().bottom > wide.rows.last().unwrap().bottom);
        let band = |y| Rect::from_min_size(Pos2::new(0.0, y), Vec2::new(78.0, 20.0));
        let bands = selectable::LayoutBands(band(0.0), band(narrow.rows[1800].bottom - 1.0));
        let hits: Vec<_> = bands.lines(&narrow.rows, 0.0).collect();
        assert!(hits.contains(&0) && hits.contains(&1800));
        assert!(hits.len() < 10);
    }

    #[test]
    fn hunk_numbers_saturate_instead_of_wrapping_on_a_large_range() {
        let files = parse("diff --git a/f b/f\n@@ -4294967295 +4294967295 @@\n a\n b\n");
        let DiffBody::Hunks(hunks) = &files[0].body else {
            panic!("text diff")
        };
        assert_eq!(hunks[0].lines[1].new_line, Some(u32::MAX));
        assert_eq!(files[0].digits, 10);
    }

    fn spans(spans: &[DiffSpan]) -> Vec<(SpanKind, &str)> {
        spans.iter().map(|span| (span.kind, span.text.as_str())).collect()
    }

    #[test]
    fn parses_multiple_files_with_added_deleted_and_binary_sections() {
        let patch = concat!(
            "diff --git a/src/lib.rs b/src/lib.rs\n",
            "index 1111111..2222222 100644\n",
            "--- a/src/lib.rs\n",
            "+++ b/src/lib.rs\n",
            "@@ -1,2 +1,2 @@ fn main\n",
            " let value = 1;\n",
            "-old name\n",
            "+new name\n",
            "diff --git a/new.txt b/new.txt\n",
            "new file mode 100644\n",
            "--- /dev/null\n",
            "+++ b/new.txt\n",
            "@@ -0,0 +1,2 @@\n",
            "+first\n",
            "+second\n",
            "diff --git a/old.txt b/old.txt\n",
            "deleted file mode 100644\n",
            "--- a/old.txt\n",
            "+++ /dev/null\n",
            "@@ -1 +0,0 @@\n",
            "-gone\n",
            "diff --git a/logo.png b/logo.png\n",
            "index 3333333..4444444 100644\n",
            "Binary files a/logo.png and b/logo.png differ\n",
        );
        let files = parse(patch);
        assert_eq!(files.len(), 4);
        assert_eq!(files[0].path, "src/lib.rs");
        assert_eq!(files[1].path, "new.txt");
        assert_eq!(files[2].path, "old.txt");
        assert_eq!(files[3].path, "logo.png");
        assert_eq!(files[3].body, DiffBody::Binary);

        let DiffBody::Hunks(hunks) = &files[0].body else {
            panic!("text section");
        };
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].header, "@@ -1,2 +1,2 @@ fn main");
        assert_eq!(hunks[0].lines.len(), 3);
        assert_eq!(hunks[0].lines[0].kind, LineKind::Context);
        assert_eq!(hunks[0].lines[1].kind, LineKind::Removed);
        assert_eq!(hunks[0].lines[2].kind, LineKind::Added);

        let DiffBody::Hunks(hunks) = &files[1].body else {
            panic!("added text section");
        };
        assert_eq!(hunks[0].lines.len(), 2);
        assert_eq!(spans(&hunks[0].lines[0].spans), vec![(SpanKind::Added, "first")]);

        let DiffBody::Hunks(hunks) = &files[2].body else {
            panic!("deleted text section");
        };
        assert_eq!(spans(&hunks[0].lines[0].spans), vec![(SpanKind::Removed, "gone")]);
    }

    #[test]
    fn inline_spans_highlight_only_the_differing_characters() {
        let (old, new) = inline_spans("let value = 1;", "let value = 2;");
        assert_eq!(
            spans(&old),
            vec![
                (SpanKind::Same, "let value = "),
                (SpanKind::Removed, "1"),
                (SpanKind::Same, ";")
            ]
        );
        assert_eq!(
            spans(&new),
            vec![
                (SpanKind::Same, "let value = "),
                (SpanKind::Added, "2"),
                (SpanKind::Same, ";")
            ]
        );

        let (old, new) = inline_spans("let x = foo(a);", "let x = bar(a);");
        assert_eq!(
            spans(&old),
            vec![
                (SpanKind::Same, "let x = "),
                (SpanKind::Removed, "foo"),
                (SpanKind::Same, "(a);")
            ]
        );
        assert_eq!(
            spans(&new),
            vec![
                (SpanKind::Same, "let x = "),
                (SpanKind::Added, "bar"),
                (SpanKind::Same, "(a);")
            ]
        );
    }

    #[test]
    fn hunk_headers_number_old_and_new_lines_for_context_removed_and_added_rows() {
        let patch = concat!(
            "diff --git a/a.txt b/a.txt\n",
            "--- a/a.txt\n",
            "+++ b/a.txt\n",
            "@@ -10,3 +20,4 @@\n",
            " keep\n",
            "-old\n",
            "+new\n",
            "+extra\n",
            " tail\n",
        );
        let files = parse(patch);
        let DiffBody::Hunks(hunks) = &files[0].body else {
            panic!("hunks");
        };
        let lines = &hunks[0].lines;
        assert_eq!(
            (lines[0].kind, lines[0].old_line, lines[0].new_line),
            (LineKind::Context, Some(10), Some(20))
        );
        assert_eq!(
            (lines[1].kind, lines[1].old_line, lines[1].new_line),
            (LineKind::Removed, Some(11), None)
        );
        assert_eq!(
            (lines[2].kind, lines[2].old_line, lines[2].new_line),
            (LineKind::Added, None, Some(21))
        );
        assert_eq!(
            (lines[3].kind, lines[3].old_line, lines[3].new_line),
            (LineKind::Added, None, Some(22))
        );
        assert_eq!(
            (lines[4].kind, lines[4].old_line, lines[4].new_line),
            (LineKind::Context, Some(12), Some(23))
        );
    }

    #[test]
    fn hunk_header_ranges_keep_the_function_text_on_a_second_line() {
        assert_eq!(
            hunk_header_parts("@@ -10,3 +20,4 @@ fn demo() {"),
            ("@@ -10,3 +20,4".to_owned(), Some("@@ fn demo() {".to_owned()))
        );
        assert_eq!(
            hunk_header_parts("@@ -10,3 +20,4 @@"),
            ("@@ -10,3 +20,4".to_owned(), Some("@@".to_owned()))
        );
        assert_eq!(
            hunk_header_parts("@@ -10,3 +20,4 @@   \t "),
            ("@@ -10,3 +20,4".to_owned(), Some("@@".to_owned()))
        );
        // Redundant alignment spaces are pruned on both lines while the function words stay.
        assert_eq!(
            hunk_header_parts("@@  -37,12   +37,12   @@   cargo   test  --workspace  "),
            (
                "@@ -37,12 +37,12".to_owned(),
                Some("@@ cargo test --workspace".to_owned())
            )
        );
        // A header without a second marker has nothing to move to a second line.
        assert_eq!(hunk_header_parts("@@ -10,3 +20,4"), ("@@ -10,3 +20,4".to_owned(), None));

        let patch = concat!(
            "diff --git a/a.rs b/a.rs\n",
            "--- a/a.rs\n",
            "+++ b/a.rs\n",
            "@@ -10,3 +20,4 @@ fn an unusually long function signature that has to wrap safely\n",
            " keep\n",
            "-old\n",
            "+new\n",
        );
        let files = parse(patch);
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(260.0);
            draw(
                ui,
                Some(&files[0]),
                false,
                220.0,
                Palette::dark(),
                barehand_core::config::Language::English,
            );
        });
        output.textures_delta.clear();
        let header = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.job.text.starts_with("@@ -10,3 +20,4") => {
                    Some(text.galley.clone())
                }
                _ => None,
            })
            .expect("hunk header was not painted");
        let first_line = header.job.text.lines().next().unwrap_or_default();
        assert_eq!(first_line, "@@ -10,3 +20,4");
        assert!(header.job.text.contains("\n@@ fn an unusually long"));
        assert!(
            header.rows.len() >= 3,
            "the trailing function text should wrap within the available width: {} rows",
            header.rows.len()
        );
    }

    #[test]
    fn one_line_number_column_uses_old_for_removed_and_new_for_added_and_context() {
        use egui::Shape;

        let patch = concat!(
            "diff --git a/a.txt b/a.txt\n",
            "--- a/a.txt\n",
            "+++ b/a.txt\n",
            "@@ -10,3 +20,4 @@\n",
            " keep\n",
            "-old\n",
            "+new\n",
            "+extra\n",
            " tail\n",
        );
        let files = parse(patch);
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(320.0);
            draw(
                ui,
                Some(&files[0]),
                false,
                280.0,
                Palette::dark(),
                barehand_core::config::Language::English,
            );
        });
        output.textures_delta.clear();
        let numbers: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                Shape::Text(text)
                    if !text.galley.job.text.trim().is_empty()
                        && text
                            .galley
                            .job
                            .text
                            .trim()
                            .chars()
                            .all(|character| character.is_ascii_digit()) =>
                {
                    Some(text.galley.job.text.trim().to_owned())
                }
                _ => None,
            })
            .collect();
        assert_eq!(numbers, ["20", "11", "21", "22", "23"]);
    }

    #[test]
    fn inline_spans_keep_unicode_on_char_boundaries() {
        let old = "café 😀 déjeuner";
        let new = "cafè 😃 déjeuner!";
        let (old_spans, new_spans) = inline_spans(old, new);
        let rebuilt_old: String = old_spans.iter().map(|span| span.text.as_str()).collect();
        let rebuilt_new: String = new_spans.iter().map(|span| span.text.as_str()).collect();
        assert_eq!(rebuilt_old, old);
        assert_eq!(rebuilt_new, new);
        assert!(
            old_spans
                .iter()
                .filter(|span| span.kind == SpanKind::Removed)
                .all(|span| !span.text.is_empty())
        );
        assert!(
            old_spans
                .iter()
                .filter(|span| span.kind == SpanKind::Removed)
                .map(|span| span.text.as_str())
                .collect::<String>()
                .contains('é')
        );
    }

    #[test]
    fn a_hunk_pairs_removed_and_added_lines_and_ignores_no_newline_markers() {
        let patch = concat!(
            "diff --git a/a.txt b/a.txt\n",
            "--- a/a.txt\n",
            "+++ b/a.txt\n",
            "@@ -1 +1 @@\n",
            "-color = red\n",
            "\\ No newline at end of file\n",
            "+color = green\n",
            "\\ No newline at end of file\n",
        );
        let files = parse(patch);
        let DiffBody::Hunks(hunks) = &files[0].body else {
            panic!("hunks");
        };
        assert_eq!(hunks[0].lines.len(), 2);
        assert_eq!(
            spans(&hunks[0].lines[0].spans),
            vec![(SpanKind::Same, "color = re"), (SpanKind::Removed, "d")]
        );
        assert_eq!(
            spans(&hunks[0].lines[1].spans),
            vec![
                (SpanKind::Same, "color = "),
                (SpanKind::Added, "g"),
                (SpanKind::Same, "re"),
                (SpanKind::Added, "en")
            ]
        );
    }

    #[test]
    fn a_cut_patch_keeps_the_sections_and_hunks_it_has() {
        let patch = concat!(
            "diff --git a/one.txt b/one.txt\n",
            "--- a/one.txt\n",
            "+++ b/one.txt\n",
            "@@ -1 +1 @@\n",
            "-one\n",
            "+two\n",
            "diff --git a/two.txt b/two.txt\n",
            "--- a/two.txt\n",
            "+++ b/two.txt\n",
            "@@ -1 +1 @@\n",
            "-three\n",
            "+fo",
        );
        let files = parse(patch);
        assert_eq!(files.len(), 2);
        assert_eq!(files[1].path, "two.txt");
        let DiffBody::Hunks(hunks) = &files[1].body else {
            panic!("hunks");
        };
        assert_eq!(spans(&hunks[0].lines[0].spans), vec![(SpanKind::Removed, "three")]);
        assert_eq!(spans(&hunks[0].lines[1].spans), vec![(SpanKind::Added, "fo")]);
    }

    #[test]
    fn added_text_that_looks_like_a_file_header_is_not_parsed_as_one() {
        let patch = concat!(
            "diff --git a/a.md b/a.md\n",
            "--- a/a.md\n",
            "+++ b/a.md\n",
            "@@ -1 +1,2 @@\n",
            " keep\n",
            "+++ not a header\n",
            "+real add\n",
        );
        let files = parse(patch);
        assert_eq!(files.len(), 1);
        let DiffBody::Hunks(hunks) = &files[0].body else {
            panic!("hunks");
        };
        assert_eq!(hunks[0].lines.len(), 3);
        assert_eq!(hunks[0].lines[1].kind, LineKind::Added);
        assert_eq!(hunks[0].lines[1].spans[0].text, "++ not a header");
        assert_eq!(hunks[0].lines[2].kind, LineKind::Added);
        assert_eq!(hunks[0].lines[2].spans[0].text, "real add");
    }

    #[test]
    fn quoted_git_paths_are_decoded() {
        assert_eq!(quoted(r#""b/sp ace.txt""#).as_deref(), Some("b/sp ace.txt"));
        assert_eq!(quoted(r#""b/caf\303\251.txt""#).as_deref(), Some("b/café.txt"));
        assert_eq!(
            git_header_path(r#""a/caf\303\251.txt" "b/caf\303\251.txt""#).as_deref(),
            Some("café.txt")
        );
        assert_eq!(
            git_header_path("a/two words.txt b/two words.txt").as_deref(),
            Some("two words.txt")
        );
    }

    #[test]
    fn very_long_differing_middles_fall_back_to_a_bounded_whole_block_change() {
        let old = "a".repeat(1000);
        let new = "b".repeat(1000);
        let (old_spans, new_spans) = inline_spans(&old, &new);
        assert_eq!(
            old_spans,
            vec![DiffSpan {
                kind: SpanKind::Removed,
                text: old
            }]
        );
        assert_eq!(
            new_spans,
            vec![DiffSpan {
                kind: SpanKind::Added,
                text: new
            }]
        );
    }

    #[test]
    fn rendering_washes_changed_rows_and_highlights_only_changed_runs_in_both_themes() {
        use egui::Shape;
        use egui::epaint::text::ByteRangeExt as _;

        let patch = concat!(
            "diff --git a/a.rs b/a.rs\n",
            "--- a/a.rs\n",
            "+++ b/a.rs\n",
            "@@ -1 +1 @@\n",
            "-let value = 1;\n",
            "+let value = 2;\n",
        );
        let files = parse(patch);
        for palette in [Palette::dark(), Palette::light()] {
            let colors = DiffColors::for_palette(palette);
            assert!(
                colors.mark_removed.a() > palette.del.a() && colors.mark_added.a() > palette.add.a(),
                "the character highlight must be stronger than the row wash"
            );
            let ctx = egui::Context::default();
            fonts::install(&ctx);
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(420.0);
                draw(
                    ui,
                    Some(&files[0]),
                    false,
                    380.0,
                    palette,
                    barehand_core::config::Language::English,
                );
            });
            output.textures_delta.clear();

            let mut checked = false;
            let mut gutter_checked = false;
            let mut removed_wash = false;
            let mut added_wash = false;
            let mut hunk_band = false;
            for shape in &output.shapes {
                match &shape.shape {
                    Shape::Rect(rect) if (rect.rect.width() - 380.0).abs() < 0.75 => {
                        if rect.fill == colors.row_removed {
                            removed_wash = true;
                        } else if rect.fill == colors.row_added {
                            added_wash = true;
                        } else if rect.fill == colors.hunk {
                            hunk_band = true;
                        }
                    }
                    Shape::Text(text) => {
                        let job = &text.galley.job;
                        let sections: Vec<(&str, Color32, Color32)> = job
                            .sections
                            .iter()
                            .map(|section| {
                                (
                                    section.byte_range.slice(&job.text),
                                    section.format.color,
                                    section.format.background,
                                )
                            })
                            .collect();
                        if job.text.contains("let value = 1;") {
                            checked = true;
                            // Marker: neutral colour, no highlight of its own.
                            assert!(
                                sections.iter().any(|(text, color, background)| *text == "-"
                                    && *color == palette.muted
                                    && *background == Color32::TRANSPARENT),
                                "{sections:?}"
                            );
                            // Shared characters stay neutral even on a changed row.
                            assert!(
                                sections.iter().any(|(text, color, background)| *text == "let value = "
                                    && *color == palette.ink
                                    && *background == Color32::TRANSPARENT),
                                "{sections:?}"
                            );
                            assert!(
                                sections.contains(&(";", palette.ink, Color32::TRANSPARENT)),
                                "{sections:?}"
                            );
                            // Only the differing character gets the bright wash and colour.
                            assert!(
                                sections.contains(&("1", palette.red, colors.mark_removed)),
                                "{sections:?}"
                            );
                            assert!(
                                !sections
                                    .iter()
                                    .any(|(text, color, _)| (*color == palette.red || *color == palette.ok)
                                        && *text == "let value = 1;"),
                                "an entire changed line was coloured: {sections:?}"
                            );
                        } else if job.text.contains("let value = 2;") {
                            assert!(
                                sections.iter().any(|(text, color, background)| *text == "+"
                                    && *color == palette.muted
                                    && *background == Color32::TRANSPARENT),
                                "{sections:?}"
                            );
                            assert!(sections.contains(&("2", palette.ok, colors.mark_added)), "{sections:?}");
                        } else if job.text.trim().chars().all(|character| character.is_ascii_digit())
                            && !job.text.trim().is_empty()
                            && sections.iter().all(|(_, color, background)| {
                                *color == palette.faint && *background == Color32::TRANSPARENT
                            })
                        {
                            // A removed or added row has one line-number column; it is painted in
                            // the gutter's faint colour and carries no wash of its own. The row text
                            // may have leading digits, but never a second, space-separated column.
                            gutter_checked = true;
                        }
                    }
                    _ => {}
                }
            }
            assert!(checked, "the renderer did not paint the diff");
            assert!(gutter_checked, "the renderer did not paint line numbers");
            assert!(removed_wash && added_wash, "missing row washes");
            assert!(hunk_band, "the hunk header has no grey band");
        }
    }

    #[test]
    fn diff_lines_stack_vertically_when_drawn_inside_a_horizontal_row() {
        use egui::Shape;

        let patch = concat!(
            "diff --git a/a.rs b/a.rs\n",
            "--- a/a.rs\n",
            "+++ b/a.rs\n",
            "@@ -1 +1 @@\n",
            "-let value = 1;\n",
            "+let value = 2;\n",
        );
        let files = parse(patch);
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            // The Changes panel draws the diff as the single item of a horizontal frame row; the
            // diff must not inherit that layout and put removed/added lines side by side.
            ui.set_width(460.0);
            ui.horizontal(|ui| {
                draw(
                    ui,
                    Some(&files[0]),
                    false,
                    380.0,
                    Palette::dark(),
                    barehand_core::config::Language::English,
                );
            });
        });
        output.textures_delta.clear();
        let mut removed_y = None;
        let mut added_y = None;
        let mut header_y = None;
        for shape in &output.shapes {
            let Shape::Text(text) = &shape.shape else {
                continue;
            };
            if text.galley.job.text.contains("let value = 1;") {
                removed_y = Some(text.pos.y);
            } else if text.galley.job.text.contains("let value = 2;") {
                added_y = Some(text.pos.y);
            } else if text.galley.job.text.starts_with("@@ ") {
                header_y = Some(text.pos.y);
            }
        }
        let header_y = header_y.expect("hunk header was not painted");
        let removed_y = removed_y.expect("removed line was not painted");
        let added_y = added_y.expect("added line was not painted");
        assert!(header_y < removed_y, "{header_y} !< {removed_y}");
        assert!(removed_y < added_y, "{removed_y} !< {added_y}");
    }

    #[test]
    fn hunk_headers_put_the_second_marker_on_line_two_and_prune_spaces() {
        use egui::Shape;

        let cases = [
            (
                "@@ -37,12   +37,12   @@   cargo   test  --workspace  ",
                "@@ -37,12 +37,12\n@@ cargo test --workspace",
            ),
            ("@@ -1 +1 @@", "@@ -1 +1\n@@"),
        ];
        for (header, expected) in cases {
            let patch = format!("diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n{header}\n keep\n-old\n+new\n");
            let files = parse(&patch);
            let DiffBody::Hunks(hunks) = &files[0].body else {
                panic!("hunks");
            };
            // The parser keeps the real content: the diff marker is stripped, but indentation in
            // the content itself is preserved.
            assert_eq!(hunks[0].lines[0].spans[0].text, "keep");
            let ctx = egui::Context::default();
            fonts::install(&ctx);
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                ui.set_width(360.0);
                draw(
                    ui,
                    Some(&files[0]),
                    false,
                    300.0,
                    Palette::dark(),
                    barehand_core::config::Language::English,
                );
            });
            output.textures_delta.clear();
            let text = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    Shape::Text(text) if text.galley.job.text.contains("@@") => Some(text.galley.job.text.clone()),
                    _ => None,
                })
                .expect("hunk header was not painted");
            assert_eq!(text, expected, "header {header:?}");
        }
    }

    #[test]
    fn hunk_bands_pad_their_text_and_leave_a_gap_before_the_first_diff_row() {
        use egui::Shape;

        let patch = concat!(
            "diff --git a/a.rs b/a.rs\n",
            "--- a/a.rs\n",
            "+++ b/a.rs\n",
            "@@ -1 +1 @@\n",
            "-let value = 1;\n",
            "+let value = 2;\n",
        );
        let files = parse(patch);
        let ctx = egui::Context::default();
        fonts::install(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(420.0);
            draw(
                ui,
                Some(&files[0]),
                false,
                380.0,
                Palette::dark(),
                barehand_core::config::Language::English,
            );
        });
        output.textures_delta.clear();
        let colors = DiffColors::for_palette(Palette::dark());
        let band = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                Shape::Rect(rect) if rect.fill == colors.hunk && (rect.rect.width() - 380.0).abs() < 0.75 => {
                    Some(rect.rect)
                }
                _ => None,
            })
            .expect("hunk band was not painted");
        let mut header = None;
        for shape in &output.shapes {
            let Shape::Text(text) = &shape.shape else {
                continue;
            };
            if header.is_none() && text.galley.job.text.starts_with("@@ -1 +1") {
                header = Some(text);
            }
        }
        let header = header.expect("hunk header text");
        // The removed line is the first diff row after the band; the added line follows it.
        let first_row = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                Shape::Rect(rect) if rect.fill == colors.row_removed && (rect.rect.width() - 380.0).abs() < 0.75 => {
                    Some(rect.rect)
                }
                _ => None,
            })
            .expect("first removed row wash");
        assert!(
            (header.pos.y - (band.top() + HUNK_BAND_PAD_Y)).abs() < 0.01,
            "header text y {} band top {}",
            header.pos.y,
            band.top()
        );
        assert!(
            (header.pos.x - (band.left() + HUNK_BAND_PAD_X)).abs() < 0.01,
            "header text x {} band left {}",
            header.pos.x,
            band.left()
        );
        assert!(
            (band.height() - (header.galley.size().y + HUNK_BAND_PAD_Y * 2.0)).abs() < 0.01,
            "band height {} header height {}",
            band.height(),
            header.galley.size().y
        );
        assert!(
            (first_row.top() - (band.bottom() + HUNK_BAND_GAP)).abs() < 0.01,
            "first row top {} band bottom {}",
            first_row.top(),
            band.bottom()
        );
    }
}
