//! Composer `@file` completion.

use std::borrow::Cow;
use std::collections::{BTreeMap, BinaryHeap, HashSet};
use std::path::Path;
use std::sync::mpsc;

use super::char_to_byte;
use crate::gui::background::Worker;
use barehand_core::CancelToken;
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{text_band_centered_top, truncated_line};
use barehand_ui::{motion, theme};
use egui::{
    Color32, Context, CursorIcon, FontId, Frame, Id, Margin, Order, Pos2, Rect, ScrollArea, Sense, Stroke, Vec2,
};

const MAX_FILES: usize = 4_000;
const MAX_VISITS: usize = 20_000;
const MAX_DEPTH: usize = 10;
const MAX_CANDIDATES: usize = 30;
const ROW_HEIGHT: f32 = 30.0;
const LIST_HEIGHT: f32 = 240.0;
const INSET: i8 = 4;
const BORDER: f32 = 1.0;
const CHROME: f32 = 2.0 * (INSET as f32 + BORDER);

pub(super) fn folder_key(path: &str) -> String {
    path.trim_end_matches(['/', '\\']).replace('\\', "/").to_lowercase()
}

struct Token {
    start: usize,
    end: usize,
    query: String,
}

struct IndexedPath {
    original: String,
    folded: Option<Box<str>>,
}

/// Match prefixes independently of surrounding letters (e.g. a Greek sigma
/// before a file extension). Already normalized ASCII paths need no copy.
fn folded_path(path: &str) -> Cow<'_, str> {
    if path.is_ascii() && !path.bytes().any(|b| b.is_ascii_uppercase() || b == b'\\') {
        return Cow::Borrowed(path);
    }
    let mut folded = String::with_capacity(path.len());
    for ch in path.chars() {
        if ch == '\\' {
            folded.push('/');
        } else if ch.is_ascii() {
            folded.push(ch.to_ascii_lowercase());
        } else {
            folded.extend(ch.to_uppercase().flat_map(char::to_lowercase));
        }
    }
    Cow::Owned(folded)
}

impl IndexedPath {
    fn new(original: String) -> Self {
        let folded = match folded_path(&original) {
            Cow::Owned(text) if text != original => Some(text.into_boxed_str()),
            _ => None,
        };
        Self { original, folded }
    }

    fn lower(&self) -> &str {
        self.folded.as_deref().unwrap_or(&self.original)
    }
}

#[derive(Default)]
pub(super) struct Selection {
    pub index: usize,
    pub reveal: bool,
}

impl Selection {
    pub fn step(&mut self, count: usize, delta: isize) {
        if count != 0 {
            self.index = super::stepped_selection(self.index, count, delta);
            self.reveal = true;
        }
    }
}

/// Composer completion state. The file list is cached while the working folder is unchanged.
#[derive(Default)]
pub struct State {
    token: Option<Token>,
    candidates: Vec<usize>,
    selection: Selection,
    dismissed: Option<(usize, String)>,
    cwd: String,
    folder_key: String,
    references: Vec<String>,
    pending: Option<Worker<Vec<IndexedPath>>>,
    files: Vec<IndexedPath>,
}

impl State {
    pub fn is_active(&self) -> bool {
        self.token.is_some() && self.dismissed.is_none() && (self.pending.is_some() || !self.candidates.is_empty())
    }

    pub fn clear(&mut self) {
        self.clear_active();
        self.dismissed = None;
    }

    pub fn invalidate_files(&mut self) {
        self.clear();
        self.pending = None;
        self.files = Vec::new();
        self.cwd.clear();
        self.references.clear();
        self.folder_key.clear();
    }

    pub fn dismiss(&mut self) {
        self.dismissed = self.token.take().map(|token| (token.start, token.query));
        self.clear_active();
    }

    fn clear_active(&mut self) {
        self.token = None;
        self.candidates.clear();
        self.selection.index = 0;
    }

    pub fn move_selection(&mut self, delta: isize) {
        self.selection.step(self.candidates.len(), delta);
    }

    /// Refresh the completion from the composer's text, caret and current working folder.
    pub fn refresh(
        &mut self,
        ctx: &Context,
        text: &str,
        caret: Option<usize>,
        focused: bool,
        cwd: Option<&str>,
        folders: &BTreeMap<String, Vec<String>>,
    ) {
        if !focused {
            self.clear();
            return;
        }
        let Some((start, end, query)) = caret.and_then(|caret| token_slice(text, caret)) else {
            self.clear();
            return;
        };
        if self
            .dismissed
            .as_ref()
            .is_some_and(|(offset, previous)| *offset == start && previous == query)
        {
            return;
        }
        self.dismissed = None;
        let cwd_text = cwd.unwrap_or("");
        if cwd_text != self.cwd {
            self.folder_key = folder_key(cwd_text);
        }
        let references = folders.get(&self.folder_key).map_or(&[][..], Vec::as_slice);
        let cwd_changed = cwd_text != self.cwd || references != self.references;
        if cwd_changed {
            self.cwd = cwd_text.to_owned();
            self.references = references.to_vec();
            self.files = Vec::new();
            // Each scan owns its return channel. Switching project drops the old
            // receiver, so even a stalled network share cannot publish stale files.
            self.pending = None;
            if !self.cwd.is_empty() {
                let root = self.cwd.clone();
                let extra = self.references.clone();
                self.pending = Worker::read(ctx, "file-completion", move |cancel| {
                    project_files(&root, &extra, cancel)
                        .into_iter()
                        .take_while(|_| !cancel.is_cancelled())
                        .map(IndexedPath::new)
                        .collect()
                })
                .ok();
            }
        }
        let ready = self.pending.as_ref().and_then(|rx| match rx.try_recv() {
            Ok(files) => Some(files),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Vec::new()),
        });
        let loaded = ready.is_some();
        if let Some(files) = ready {
            self.files = files;
            self.pending = None;
        }
        let query_changed = self.token.as_ref().is_none_or(|old| old.query != query);
        if query_changed || cwd_changed || loaded {
            self.selection.reveal = true;
            filter_files(&self.files, query, &mut self.candidates);
            self.selection.index = 0;
        }
        if let Some(token) = &mut self.token {
            token.start = start;
            token.end = end;
            if query_changed {
                query.clone_into(&mut token.query);
            }
        } else {
            self.token = Some(Token {
                start,
                end,
                query: query.to_owned(),
            });
        }
    }

    pub fn accept_selected(&mut self, text: &mut String) -> Option<usize> {
        self.accept(text, self.selection.index)
    }

    pub fn accept(&mut self, text: &mut String, index: usize) -> Option<usize> {
        let token = self.token.as_ref()?;
        let candidate = &self.files[*self.candidates.get(index)?].original;
        let current = completion_parts(text, token.end)
            .and_then(|(before, _)| before.split_at_checked(token.start))
            .filter(|(prefix, _)| prefix.is_empty() || prefix.ends_with(char::is_whitespace))
            .and_then(|(_, word)| word.strip_prefix('@'));
        if current != Some(&token.query) {
            self.clear();
            return None;
        }
        let caret = text[..token.start].chars().count() + candidate.chars().count() + 1;
        replace_completion(text, token.start..token.end, candidate);
        self.clear();
        Some(caret)
    }
}

/// Reuse the first separator, leaving indentation and line breaks after the caret intact.
pub(super) fn replace_completion(text: &mut String, range: std::ops::Range<usize>, word: &str) {
    let insert = range.start + word.len();
    text.reserve((word.len() + 1).saturating_sub(range.len()));
    text.replace_range(range, word);
    if !text[insert..].starts_with(' ') {
        text.insert(insert, ' ');
    }
}

/// A completion may replace a whole token, never the first half of a path.
pub(super) fn completion_parts(text: &str, end: usize) -> Option<(&str, &str)> {
    let (before, after) = text.split_at_checked(end)?;
    (after.is_empty() || after.starts_with(char::is_whitespace)).then_some((before, after))
}

/// The `@query` token immediately before the caret, if there is one.
fn token_slice(text: &str, caret_char: usize) -> Option<(usize, usize, &str)> {
    let caret = char_to_byte(text, caret_char);
    let (before, _) = completion_parts(text, caret)?;
    let start = before
        .rsplit_once(char::is_whitespace)
        .map_or(0, |(_, word)| before.len() - word.len());
    let query = before[start..].strip_prefix('@')?;
    if query.contains('@') {
        return None;
    }
    Some((start, caret, query))
}

#[cfg(test)]
fn token_at(text: &str, caret_char: usize) -> Option<Token> {
    token_slice(text, caret_char).map(|(start, end, query)| Token {
        start,
        end,
        query: query.to_owned(),
    })
}

/// A bounded recursive listing of the project's files, relative with `/` separators.
fn project_files(root: &str, extra: &[String], cancel: &CancelToken) -> Vec<String> {
    if extra.is_empty() {
        return collect_files(Path::new(root), MAX_FILES, cancel);
    }
    let mut files = Vec::new();
    // One entry per file, however many listed folders reach it: a folder at or under the working
    // folder is already walked above. Windows compares these paths without case or separator
    // differences, and so does the key.
    let mut seen = HashSet::new();
    let mut remaining = extra.len() + 1;
    for (index, dir) in std::iter::once(root)
        .chain(extra.iter().map(String::as_str))
        .enumerate()
    {
        let limit = (MAX_FILES - files.len()).div_ceil(remaining);
        remaining -= 1;
        if limit == 0 || cancel.is_cancelled() {
            break;
        }
        let batch = collect_files(Path::new(dir), limit, cancel);
        let base = dir.trim_end_matches(['/', '\\']).replace('\\', "/");
        for path in batch {
            // The working folder's files are offered relative to it; a further folder's files are
            // offered by their full path, which is also what the key compares.
            let full = format!("{base}/{path}");
            if seen.insert(full.to_lowercase()) {
                files.push(if index == 0 { path } else { full });
            }
        }
    }
    files
}

fn collect_files(root: &Path, limit: usize, cancel: &CancelToken) -> Vec<String> {
    let mut files = Vec::new();
    let mut visits = 0usize;
    walk(root, root, 0, &mut visits, limit, &mut files, cancel);
    files.sort_unstable();
    files
}

fn walk(
    root: &Path,
    dir: &Path,
    depth: usize,
    visits: &mut usize,
    limit: usize,
    files: &mut Vec<String>,
    cancel: &CancelToken,
) {
    if depth > MAX_DEPTH || *visits >= MAX_VISITS || files.len() >= limit || cancel.is_cancelled() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries
        .take(MAX_VISITS - *visits)
        .take_while(|_| !cancel.is_cancelled())
        .inspect(|_| *visits += 1)
        .flatten()
        .collect();
    if cancel.is_cancelled() {
        return;
    }
    entries.sort_by_cached_key(|entry| entry.file_name());
    for entry in entries {
        if cancel.is_cancelled() || files.len() >= limit {
            break;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || ignored_directory(&name) {
                continue;
            }
            walk(root, &entry.path(), depth + 1, visits, limit, files, cancel);
        } else if file_type.is_file()
            && let Some(path) = relative_path(root, &entry.path())
        {
            files.push(path);
        }
    }
}

fn ignored_directory(name: &str) -> bool {
    [
        "node_modules",
        "target",
        "dist",
        "build",
        "out",
        "coverage",
        "__pycache__",
        "venv",
    ]
    .iter()
    .any(|ignored| name.eq_ignore_ascii_case(ignored))
}

fn relative_path(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?.to_str()?;
    (!relative.is_empty()).then(|| relative.replace('\\', "/"))
}

/// Keep only visible results. The underlying index outlives a completion and owns the strings.
fn filter_files(files: &[IndexedPath], query: &str, candidates: &mut Vec<usize>) {
    candidates.clear();
    let query = query.trim();
    if query.is_empty() {
        candidates.extend(0..files.len().min(MAX_CANDIDATES));
        return;
    }
    let folded = folded_path(query);
    let needle = folded.as_ref();
    let mut best = BinaryHeap::with_capacity(MAX_CANDIDATES);
    for (index, file) in files.iter().enumerate() {
        let lower = file.lower();
        let base = lower.rsplit('/').next().unwrap_or(lower);
        let score = if base.starts_with(needle) {
            0
        } else if base.contains(needle) {
            1
        } else if lower.starts_with(needle) {
            2
        } else if lower.contains(needle) {
            3
        } else {
            continue;
        };
        let key = (score, lower, &file.original, index);
        if best.len() < MAX_CANDIDATES {
            best.push(key);
        } else if let Some(mut last) = best.peek_mut()
            && key < *last
        {
            *last = key;
        }
    }
    candidates.extend(best.into_sorted_vec().into_iter().map(|(_, _, _, index)| index));
}

/// Draw the candidate list above the composer and return the clicked index.
pub fn draw(
    ctx: &Context,
    anchor: Rect,
    state: &mut State,
    palette: Palette,
    icons: &mut IconCache,
    loading: &str,
) -> Option<usize> {
    if !state.is_active() {
        return None;
    }
    completion_popup(
        ctx,
        anchor,
        Id::unique("composer-mention-popup"),
        palette,
        CompletionList {
            count: state.candidates.len().max(1),
            selected: state.selection.index,
            scroll_to_selected: std::mem::take(&mut state.selection.reveal),
            limits: [240.0, 420.0, LIST_HEIGHT],
        },
        |ui, index, row, emphasis| {
            if state.pending.is_some() {
                completion_label(ui, row.shrink2(Vec2::new(10.0, 0.0)), palette, 0.0, loading, "", None);
                return;
            }
            let painter = ui.painter().with_clip_rect(row.intersect(ui.clip_rect()));
            icons.paint(
                ui.ctx(),
                &painter,
                "file",
                Rect::from_center_size(Pos2::new(row.left() + 15.0, row.center().y), Vec2::splat(14.0)),
                palette.muted.lerp_to_gamma(palette.ink, emphasis),
            );
            let path = &state.files[state.candidates[index]].original;
            let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
            let mut words = row.shrink2(Vec2::new(10.0, 0.0));
            words.min.x += 18.0;
            completion_label(ui, words, palette, emphasis, name, folder, None);
        },
    )
    .filter(|_| state.pending.is_none())
}

/// Names are the actionable part. Path context and command descriptions use
/// the leftover width; animated colour must not invalidate a text layout.
pub(super) fn completion_label(
    ui: &egui::Ui,
    rect: Rect,
    palette: Palette,
    emphasis: f32,
    name: &str,
    hint: &str,
    column: Option<f32>,
) {
    if !rect.is_positive() {
        return;
    }
    let font = if column.is_some() {
        fonts::named(fonts::SEMIBOLD)
    } else {
        fonts::regular()
    };
    let width = column.map_or(rect.width(), |w| {
        w.min((rect.width() * 0.5).max(86.0)).min(rect.width())
    });
    let text = truncated_line(ui.ctx(), name, FontId::new(13.0, font), Color32::WHITE, width);
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    let x = rect.left() + column.map_or(text.size().x, |_| width) + 12.0;
    let y = rect.center().y;
    painter.galley_with_override_text_color(
        text_band_centered_top(&text, rect.left(), y),
        text,
        palette.soft.lerp_to_gamma(palette.ink, emphasis),
    );
    if !hint.is_empty() && rect.right() - x >= 24.0 {
        let detail = truncated_line(
            ui.ctx(),
            hint,
            FontId::new(12.0, fonts::regular()),
            Color32::WHITE,
            rect.right() - x,
        );
        painter.galley_with_override_text_color(
            text_band_centered_top(&detail, x, y),
            detail,
            palette.muted.lerp_to_gamma(palette.soft, emphasis),
        );
    }
}

pub(super) fn completion_geometry(screen: Rect, anchor: Rect, count: usize, limits: [f32; 3]) -> Rect {
    let desired = Vec2::new(
        anchor.width().clamp(limits[0], limits[1]),
        (count as f32 * ROW_HEIGHT).min(limits[2]) + CHROME,
    );
    crate::gui::dropdown::list_panel(screen, anchor, egui::RectAlign::TOP_START, desired, ROW_HEIGHT + CHROME)
}

/// A completion list's entries and the selection the popup shows.
pub(super) struct CompletionList {
    pub(super) count: usize,
    pub(super) selected: usize,
    pub(super) scroll_to_selected: bool,
    pub(super) limits: [f32; 3],
}

pub(super) fn completion_popup(
    ctx: &Context,
    anchor: Rect,
    id: Id,
    palette: Palette,
    list: CompletionList,
    mut paint: impl FnMut(&mut egui::Ui, usize, Rect, f32),
) -> Option<usize> {
    let CompletionList {
        count,
        selected,
        scroll_to_selected,
        limits,
    } = list;
    let panel = completion_geometry(ctx.content_rect(), anchor, count, limits);
    let mut clicked = None;
    egui::Area::new(id)
        .order(Order::Foreground)
        .fade_in(false)
        .fixed_pos(panel.min)
        .default_size(panel.size())
        .constrain(false)
        .show(ctx, |ui| {
            ui.multiply_opacity(motion::appear(ctx, id.with(1)));
            Frame::new()
                .fill(palette.raised)
                .stroke(Stroke::new(BORDER, palette.hair))
                .corner_radius(theme::MENU_RADIUS)
                .inner_margin(Margin::same(INSET))
                .shadow(theme::popup_shadow(palette.dark))
                .show(ui, |ui| {
                    ui.set_width((panel.width() - CHROME).max(0.0));
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ScrollArea::vertical()
                        .id_salt(id.with(2))
                        .max_height((panel.height() - CHROME).max(0.0))
                        .min_scrolled_height(0.0)
                        .auto_shrink([false, true])
                        .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                        .show_rows(ui, ROW_HEIGHT, count, |ui, visible| {
                            if scroll_to_selected && selected < count {
                                barehand_ui::widgets::reveal_virtual_row(ui, visible.start, selected, ROW_HEIGHT);
                            }
                            for index in visible {
                                let (row, response) =
                                    ui.allocate_exact_size(Vec2::new(ui.available_width(), ROW_HEIGHT), Sense::click());
                                if !ui.is_rect_visible(row) {
                                    continue;
                                }
                                let highlighted = index == selected || response.hovered();
                                let emphasis = motion::row_hover(ctx, response.id.with(3), highlighted);
                                if emphasis > 0.0 {
                                    ui.painter().rect_filled(
                                        row,
                                        theme::ROW_RADIUS,
                                        palette.hover.gamma_multiply(emphasis),
                                    );
                                }
                                paint(ui, index, row, emphasis);
                                if response.clicked() {
                                    clicked = Some(index);
                                }
                                response.on_hover_cursor(CursorIcon::PointingHand);
                            }
                        });
                });
            motion::Entrance::swift(id.with(1)).settle_layer(ctx, ui.layer_id(), Vec2::new(0.0, motion::RISE_FROM));
        });
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_geometry_fits_narrow_short_and_offset_viewports() {
        for size in [
            Vec2::new(180.0, 100.0),
            Vec2::new(420.0, 340.0),
            Vec2::new(1120.0, 830.0),
        ] {
            let screen = Rect::from_min_size(Pos2::new(100.0, 80.0), size);
            for center in [
                screen.center(),
                screen.left_top() + Vec2::splat(20.0),
                screen.right_bottom() - Vec2::splat(20.0),
            ] {
                for limits in [[240.0, 420.0, 240.0], [280.0, 460.0, 330.0]] {
                    let panel = completion_geometry(
                        screen,
                        Rect::from_center_size(center, Vec2::new(80.0, 30.0)),
                        100,
                        limits,
                    );
                    assert!(screen.shrink(7.0).contains_rect(panel), "{screen:?} / {panel:?}");
                    assert!(panel.height() > CHROME && panel.height() <= limits[2] + CHROME);
                }
            }
        }
    }

    #[test]
    fn completion_navigation_scrolls_once_without_locking_the_wheel() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let id = Id::unique("scroll-regression");
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 500.0));
        let anchor = Rect::from_min_size(Pos2::new(20.0, 420.0), Vec2::new(300.0, 60.0));
        let mut state = State {
            token: token_at("@", 1),
            files: (0..30).map(|index| IndexedPath::new(format!("file-{index}"))).collect(),
            candidates: (0..30).collect(),
            ..Default::default()
        };
        let frame = |time, selected, scroll| {
            let mut last = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |_| {
                    completion_popup(
                        &ctx,
                        anchor,
                        id,
                        Palette::light(),
                        CompletionList {
                            count: 30,
                            selected,
                            scroll_to_selected: scroll,
                            limits: [240.0, 420.0, 240.0],
                        },
                        |ui, index, row, _| {
                            if index == 29 {
                                last = Some(row.intersect(ui.clip_rect()));
                            }
                        },
                    );
                },
            );
            output.textures_delta.clear();
            last
        };
        frame(0.0, 0, true);
        frame(0.1, 0, false);
        state.move_selection(-1);
        assert_eq!(state.selection.index, 29);
        assert!(std::mem::take(&mut state.selection.reveal));
        assert!(!state.selection.reveal);
        frame(0.2, state.selection.index, true);
        frame(0.6, state.selection.index, false);
        assert!(frame(1.0, state.selection.index, false).is_some_and(|rect| rect.height() > 25.0));
    }

    #[test]
    fn completion_motion_is_paint_only_reduced_and_settles() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 500.0));
        let anchor = Rect::from_min_size(Pos2::new(20.0, 420.0), Vec2::new(300.0, 60.0));
        motion::set_enabled(&ctx, true);
        let frame = |time| {
            let mut painted = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(time),
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |_| {
                    completion_popup(
                        &ctx,
                        anchor,
                        Id::unique("motion-regression"),
                        Palette::light(),
                        CompletionList {
                            count: 3,
                            selected: 0,
                            scroll_to_selected: false,
                            limits: [240.0, 420.0, 240.0],
                        },
                        |ui, index, row, _| {
                            if index == 0 {
                                painted = Some((row, ui.opacity()));
                            }
                        },
                    );
                },
            );
            output.textures_delta.clear();
            (painted, output.viewport_output[&egui::ViewportId::ROOT].repaint_delay)
        };
        frame(0.0);
        let early = frame(0.02).0.unwrap();
        let middle = frame(0.08).0.unwrap();
        assert_eq!(early.0, middle.0);
        assert!(early.1 < middle.1 && middle.1 < 1.0);
        for step in 1..=25 {
            frame(0.08 + step as f64 * 0.02);
        }
        let settled = frame(1.0);
        assert_eq!(settled.0.unwrap().1, 1.0);
        assert!(settled.1 > std::time::Duration::from_millis(100));
        motion::set_enabled(&ctx, false);
        assert_eq!(frame(1.02).0.unwrap().1, 1.0);
    }

    #[test]
    fn completion_limit_keeps_the_best_matches_even_when_they_arrive_last() {
        let mut files: Vec<_> = (0..MAX_FILES)
            .rev()
            .map(|i| IndexedPath::new(format!("code/name{i:04}.rs")))
            .collect();
        files.push(IndexedPath::new("src/Code.rs".into()));
        let mut candidates = Vec::new();
        filter_files(&files, "code", &mut candidates);
        assert_eq!(candidates.len(), MAX_CANDIDATES);
        assert_eq!(files[candidates[0]].original, "src/Code.rs");
        assert_eq!(files[candidates[1]].original, "code/name0000.rs");
        assert_eq!(files[*candidates.last().unwrap()].original, "code/name0028.rs");
    }

    #[test]
    fn token_at_accepts_a_bare_at_and_rejects_email_middles() {
        let token = token_at("look @src/ma", "look @src/ma".chars().count()).unwrap();
        assert_eq!(token.query, "src/ma");
        assert_eq!(token.start, 5);
        assert!(token_at("hello", 5).is_none());
        assert!(token_at("foo@bar", 7).is_none());
        assert!(token_at("@a@b", 4).is_none());
        assert!(token_at("@src/main.rs", 4).is_none());
        assert_eq!(token_at("@", 1).unwrap().query, "");
    }

    #[test]
    fn files_are_collected_and_filtered_without_build_folders() {
        let root = std::env::temp_dir().join(format!(
            "barehand-mentions-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        std::fs::write(root.join("README.md"), "read").unwrap();
        std::fs::write(root.join("src").join("main.rs"), "fn main() {}").unwrap();
        std::fs::write(root.join("node_modules").join("ignored.js"), "x").unwrap();
        let cancel = CancelToken::new();
        let files = collect_files(&root, MAX_FILES, &cancel);
        assert!(files.contains(&"README.md".to_owned()));
        assert!(files.contains(&"src/main.rs".to_owned()));
        assert!(!files.iter().any(|file| file.starts_with("node_modules/")));
        let indexed: Vec<_> = files.into_iter().map(IndexedPath::new).collect();
        let mut candidates = Vec::new();
        for (query, path) in [
            ("main", "src/main.rs"),
            (r"SRC\ma", "src/main.rs"),
            ("read", "README.md"),
        ] {
            filter_files(&indexed, query, &mut candidates);
            assert_eq!(candidates.len(), 1);
            assert_eq!(indexed[candidates[0]].original, path);
        }
        let extra = root.join("src").to_string_lossy().into_owned();
        let indexed = project_files(&root.to_string_lossy(), std::slice::from_ref(&extra), &cancel);
        // A folder under the working folder is already covered by its walk: one entry, not two.
        assert!(indexed.contains(&"src/main.rs".to_owned()));
        assert_eq!(indexed.iter().filter(|file| file.ends_with("main.rs")).count(), 1);
        assert!(indexed.contains(&"README.md".to_owned()));
        assert_eq!(folder_key("C:\\Work\\"), folder_key("c:/work"));
        cancel.cancel();
        assert!(project_files(&root.to_string_lossy(), &[extra], &cancel).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_file_reached_from_two_folders_is_listed_once() {
        let stamp = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let root = std::env::temp_dir().join(format!("barehand-mentions-root-{stamp}"));
        let other = std::env::temp_dir().join(format!("barehand-mentions-other-{stamp}"));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(other.join("lib")).unwrap();
        std::fs::write(root.join("notes.txt"), "notes").unwrap();
        std::fs::write(root.join("src").join("local.rs"), "fn local() {}").unwrap();
        std::fs::write(other.join("lib").join("shared.js"), "export {}").unwrap();
        let nested = root.join("src").to_string_lossy().into_owned();
        let elsewhere = other.to_string_lossy().into_owned();
        let files = project_files(
            &root.to_string_lossy(),
            &[elsewhere.clone(), elsewhere.clone(), nested],
            &CancelToken::new(),
        );
        let shown = |suffix: &str| files.iter().filter(|file| file.ends_with(suffix)).count();
        assert_eq!(
            shown("local.rs"),
            1,
            "a folder under the working folder adds no duplicate"
        );
        assert_eq!(
            shown("shared.js"),
            1,
            "the same extra folder named twice adds no duplicate"
        );
        assert_eq!(shown("notes.txt"), 1);
        assert!(files.contains(&"src/local.rs".to_owned()));
        assert!(files.contains(&format!("{}/lib/shared.js", elsewhere.replace('\\', "/"))));
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(other);
    }

    #[test]
    fn file_queries_use_the_same_unicode_lowercasing_as_the_index() {
        let files = [IndexedPath::new("dir/ΚΟΣ.txt".into())];
        let mut candidates = vec![];
        for query in [r"DIR\ΚΟΣ", "dir/κος", "κοσ", "ΚΟΣ.txt"] {
            filter_files(&files, query, &mut candidates);
            assert_eq!(candidates, [0]);
        }
    }

    #[test]
    fn stale_at_word_is_not_accepted_inside_an_email() {
        let mut state = State {
            token: token_at("a @src", 6),
            candidates: vec![0],
            files: vec![IndexedPath::new("src/one.rs".into())],
            ..State::default()
        };
        let mut draft = String::from("ab@src");
        assert!(state.accept_selected(&mut draft).is_none());
        assert_eq!(draft, "ab@src");
        assert!(ignored_directory("NoDe_MoDuLeS"));
    }

    #[test]
    fn accepting_a_candidate_rewrites_the_token_and_returns_the_caret() {
        let root = std::env::temp_dir().join(format!(
            "barehand-mentions-accept-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("main.rs"), "fn main() {}").unwrap();
        let mut state = State {
            cwd: root.to_string_lossy().into_owned(),
            files: collect_files(&root, MAX_FILES, &CancelToken::new())
                .into_iter()
                .map(IndexedPath::new)
                .collect(),
            ..State::default()
        };
        let mut text = "look @ma".to_owned();
        let ctx = Context::default();
        let refresh = |state: &mut State| {
            state.refresh(
                &ctx,
                &text,
                Some(text.chars().count()),
                true,
                root.to_str(),
                &BTreeMap::new(),
            )
        };
        refresh(&mut state);
        assert!(state.is_active());
        assert_eq!(state.candidates, [0]);
        let mut changed = "这个文本已经变了".to_owned();
        assert!(state.accept_selected(&mut changed).is_none());
        assert_eq!(changed, "这个文本已经变了");
        refresh(&mut state);
        text.push_str(" here");
        let caret = state.accept_selected(&mut text).unwrap();
        assert_eq!(text, "look main.rs here");
        assert_eq!(caret, "look main.rs ".chars().count());
        assert!(!state.is_active());
        let _ = std::fs::remove_dir_all(root);
    }
}
