//! The Rewind confirmation: truncate the conversation at a chosen user message and optionally
//! revert that turn's file changes.

use crate::gui::conversation::RewindRequest;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::TryRecvError;

use barehand_core::config::Language;
use barehand_ui::{fonts, motion, theme::Palette, widgets};
use egui::{
    Color32, Context, FontId, Galley, Id, Key, Modifiers, Order, Pos2, Rect, Sense, Stroke, StrokeKind, Ui, Vec2,
};

use super::{
    App,
    overlays::{SheetLayout, SheetPop, dialog_button_with_id, sheet_backdrop, sheet_content},
};
use crate::gui::background::Worker;
use crate::gui::i18n::t;
use crate::rewind::{FileNote, RewindPreview};

pub(crate) struct RewindState {
    session_id: String,
    message: RewindRequest,
    plan: Option<crate::rewind::FilePlan>,
    files: Vec<crate::rewind::FileLine>,
    conflicts: usize,
    restore_files: bool,
    error: Option<String>,
    /// Per-path effect of a file restore on the person's own hand edits, read on the preview worker.
    notes: BTreeMap<String, FileNote>,
    unavailable: bool,
    preview: Option<Worker<Result<Option<RewindPreview>, String>>>,
}

impl RewindState {
    /// Opening a conversation rewind never starts Git or waits for a checkpoint.
    pub(super) fn new(session_id: String, message: RewindRequest) -> Self {
        Self {
            session_id,
            message,
            plan: None,
            files: Vec::new(),
            conflicts: 0,
            restore_files: false,
            error: None,
            notes: BTreeMap::new(),
            unavailable: false,
            preview: None,
        }
    }

    fn request_preview(&mut self, app: &App, ctx: &Context) -> Result<(), String> {
        let meta = app
            .sessions
            .iter()
            .find(|s| s.id == self.session_id)
            .ok_or("Conversation unavailable.")?;
        let work = PathBuf::from(&meta.cwd);
        let dir = app.store.files(&self.session_id).map_err(|e| e.to_string())?.dir;
        let ts = self.message.ts;
        let worker = Worker::spawn(ctx, "barehand-rewind-preview", move |cancel, sender| {
            if !cancel.is_cancelled() {
                let _ = sender.send(crate::rewind::preview_message(&dir, &work, ts));
            }
        })
        .map_err(|e| e.to_string())?;
        self.preview = Some(worker);
        ctx.request_repaint();
        Ok(())
    }

    /// Non-blocking poll for the worker result. The send wakes the window, so no timer is needed.
    fn poll_preview(&mut self) {
        let Some(worker) = self.preview.as_ref() else {
            return;
        };
        let result = match worker.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("The file preview stopped unexpectedly.".into()),
            Ok(result) => result,
        };
        self.preview = None;
        // A late preview must never re-enable file restore after the user cleared it.
        if !self.restore_files {
            return;
        }
        match result {
            Ok(Some(preview)) => {
                self.plan = Some(crate::rewind::FilePlan {
                    turn: preview.turn,
                    review: preview.review,
                });
                self.files = preview.files;
                self.conflicts = preview.conflicts;
                self.notes = preview.notes;
            }
            Ok(None) => {
                self.unavailable = true;
                self.restore_files = false;
            }
            Err(error) => self.error = Some(error),
        }
    }
}

struct Part {
    text: Arc<Galley>,
    toggle: bool,
    height: f32,
    file: Option<FileRowPart>,
}

struct FileRowPart {
    path: String,
    dir: Arc<Galley>,
    base: Arc<Galley>,
    base_offset: f32,
    effects: Vec<EffectPiece>,
    effect_width: f32,
    note: Option<Arc<Galley>>,
}

struct EffectPiece {
    galley: Arc<Galley>,
    /// Left offset inside the right-aligned effect block.
    offset: f32,
}

struct PathGalleys {
    dir: Arc<Galley>,
    base: Arc<Galley>,
    base_offset: f32,
}

struct FileColumns {
    icon: Rect,
    path: Rect,
    effect: Rect,
}

// Three-column row: 16 px icon, flexible path, right-aligned effect; the sub-line starts in the
// path column like upstream's `grid-column: 2 / -1`. A 12 px right inset keeps the floating
// scrollbar off the effect digits.
const FILE_ICON_WIDTH: f32 = 16.0;
const FILE_COLUMN_GAP: f32 = 8.0;
const FILE_SCROLLBAR_ROOM: f32 = 12.0;
const FILE_LINE_HEIGHT: f32 = 20.0;
const FILE_NOTE_LINE_HEIGHT: f32 = 16.0;
const FILE_ROW_TOP_PAD: f32 = 5.0;
const FILE_ROW_BOTTOM_PAD: f32 = 5.0;

fn split_path(path: &str) -> (&str, &str) {
    let cut = path.rfind(['/', '\\']).map_or(0, |index| index + 1);
    (&path[..cut], &path[cut..])
}

/// Ellipsize the directory part into whatever room the file's own name leaves behind, so the
/// base name survives until even it alone no longer fits. Single-line, UTF-8-safe layouts.
fn layout_path(
    ctx: &Context,
    path: &str,
    font: FontId,
    dir_color: Color32,
    base_color: Color32,
    width: f32,
) -> PathGalleys {
    let (dir, base) = split_path(path);
    let width = width.max(0.0);
    let base_galley = widgets::truncated_line(ctx, base, font.clone(), base_color, width);
    let dir_room = (width - base_galley.size().x).max(0.0);
    let dir_galley = if dir.is_empty() || dir_room <= 0.0 {
        widgets::line(ctx, "", font, dir_color)
    } else {
        widgets::truncated_line(ctx, dir, font, dir_color, dir_room)
    };
    let base_offset = dir_galley.size().x.min(dir_room);
    PathGalleys {
        dir: dir_galley,
        base: base_galley,
        base_offset,
    }
}

fn file_columns(band: Rect, effect_width: f32) -> FileColumns {
    let icon = Rect::from_min_size(band.min, Vec2::new(FILE_ICON_WIDTH, band.height()));
    let max_effect = (band.width() - FILE_ICON_WIDTH - 2.0 * FILE_COLUMN_GAP).max(0.0);
    let effect_width = effect_width.min(max_effect);
    let path_left = icon.right() + FILE_COLUMN_GAP;
    let path_right = (band.right() - effect_width - FILE_COLUMN_GAP).max(path_left);
    let path = Rect::from_min_max(Pos2::new(path_left, band.top()), Pos2::new(path_right, band.bottom()));
    let effect_left = (band.right() - effect_width).max(path_right);
    let effect = Rect::from_min_max(
        Pos2::new(effect_left, band.top()),
        Pos2::new(band.right(), band.bottom()),
    );
    FileColumns { icon, path, effect }
}

/// The upstream effect column: `Delete` for turn-added files, `Restore` for turn-deleted or
/// binary files, and `+N −N` with monospace (tabular-figure) digits and a fixed 5ch removed
/// sub-column so rows line up when right-aligned.
fn effect_pieces(
    ctx: &Context,
    file: &crate::rewind::FileLine,
    language: Language,
    dimmed: bool,
    palette: Palette,
) -> (Vec<EffectPiece>, f32) {
    let font = FontId::new(12.0, fonts::regular());
    let mono = FontId::new(12.0, fonts::named(fonts::MONO));
    let text_color = |color: Color32| if dimmed { palette.muted } else { color };
    if file.status == 'A' {
        let galley = widgets::line(ctx, t(language, "Delete", "删除"), font, text_color(palette.red));
        let width = galley.size().x;
        return (vec![EffectPiece { galley, offset: 0.0 }], width);
    }
    if file.status == 'D' {
        let galley = widgets::line(ctx, t(language, "Restore", "还原"), font, text_color(palette.ok));
        let width = galley.size().x;
        return (vec![EffectPiece { galley, offset: 0.0 }], width);
    }
    if file.binary {
        let galley = widgets::line(
            ctx,
            t(language, "Restore", "还原"),
            font,
            if dimmed { palette.muted } else { palette.soft },
        );
        let width = galley.size().x;
        return (vec![EffectPiece { galley, offset: 0.0 }], width);
    }
    let added = widgets::line(ctx, &format!("+{}", file.added), mono.clone(), text_color(palette.ok));
    let removed = widgets::line(
        ctx,
        &format!("−{}", file.deleted),
        mono.clone(),
        text_color(palette.red),
    );
    let ch = widgets::line(ctx, "0", mono, Color32::WHITE).size().x;
    let removed_slot = removed.size().x.max(5.0 * ch);
    let added_width = added.size().x;
    let width = added_width + FILE_COLUMN_GAP + removed_slot;
    (
        vec![
            EffectPiece {
                galley: added,
                offset: 0.0,
            },
            EffectPiece {
                galley: removed,
                offset: added_width + FILE_COLUMN_GAP,
            },
        ],
        width,
    )
}

fn paint_file_row(ui: &Ui, row: Rect, row_part: &FileRowPart, restore_files: bool, palette: Palette, id: Id) {
    let band = Rect::from_min_size(
        Pos2::new(row.left(), row.top() + FILE_ROW_TOP_PAD),
        Vec2::new(row.width(), FILE_LINE_HEIGHT),
    );
    let cols = file_columns(band, row_part.effect_width);
    let path_painter = ui.painter().with_clip_rect(cols.path.intersect(ui.clip_rect()));
    if !row_part.dir.text().is_empty() {
        widgets::paint_galley_text_band_centered(
            &path_painter,
            cols.path.left(),
            band.center().y,
            row_part.dir.clone(),
        );
    }
    widgets::paint_galley_text_band_centered(
        &path_painter,
        cols.path.left() + row_part.base_offset,
        band.center().y,
        row_part.base.clone(),
    );

    // A small document outline with a folded corner in the icon column.
    let icon_box = Rect::from_center_size(Pos2::new(cols.icon.center().x, band.center().y), Vec2::new(11.0, 14.0));
    let fold = 3.5;
    let stroke = Stroke::new(1.0, palette.muted);
    ui.painter().add(egui::Shape::closed_line(
        vec![
            icon_box.left_top(),
            Pos2::new(icon_box.right() - fold, icon_box.top()),
            icon_box.right_top() + Vec2::new(0.0, fold),
            icon_box.right_bottom(),
            icon_box.left_bottom(),
        ],
        stroke,
    ));
    ui.painter().add(egui::Shape::line(
        vec![
            Pos2::new(icon_box.right() - fold, icon_box.top()),
            Pos2::new(icon_box.right() - fold, icon_box.top() + fold),
            Pos2::new(icon_box.right(), icon_box.top() + fold),
        ],
        stroke,
    ));

    let effect_painter = ui.painter().with_clip_rect(cols.effect.intersect(ui.clip_rect()));
    for (index, piece) in row_part.effects.iter().enumerate() {
        // Right-align each piece inside its slot; slots start at effect.left() and tile effect_width.
        let slot_end = row_part
            .effects
            .get(index + 1)
            .map(|next| next.offset - FILE_COLUMN_GAP)
            .unwrap_or(row_part.effect_width);
        let slot_width = (slot_end - piece.offset).max(piece.galley.size().x);
        let draw_x = cols.effect.left() + piece.offset + (slot_width - piece.galley.size().x).max(0.0);
        widgets::paint_galley_text_band_centered(&effect_painter, draw_x, band.center().y, piece.galley.clone());
    }

    if let Some(note) = &row_part.note {
        let note_y = band.bottom() + FILE_NOTE_LINE_HEIGHT * 0.5;
        let note_clip = Rect::from_min_max(Pos2::new(cols.path.left(), band.bottom()), row.max);
        let note_painter = ui.painter().with_clip_rect(note_clip.intersect(ui.clip_rect()));
        widgets::paint_galley_text_band_centered(&note_painter, cols.path.left(), note_y, note.clone());
    }

    ui.interact(row, id, Sense::hover())
        .on_hover_text(&row_part.path)
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, restore_files, &row_part.path));
}

fn contents(ctx: &Context, state: &RewindState, language: Language, palette: Palette, width: f32) -> Vec<Part> {
    let mut parts = Vec::new();
    let add = |parts: &mut Vec<Part>, text: &str, size: f32, color: Color32, heading: bool, toggle: bool| {
        let text = widgets::layout_text(
            ctx,
            text,
            FontId::new(
                size,
                if heading {
                    fonts::named(fonts::SEMIBOLD)
                } else {
                    fonts::regular()
                },
            ),
            color,
            (width - if toggle { 24.0 } else { 0.0 }).max(1.0),
            Some(size * 1.5),
        );
        let height = text.size().y.max(if toggle { 34.0 } else { 0.0 }) + 8.0;
        parts.push(Part {
            text,
            toggle,
            height,
            file: None,
        });
    };
    add(
        &mut parts,
        t(language, "Confirm undo", "确认撤销"),
        15.5,
        palette.ink,
        true,
        false,
    );
    add(
        &mut parts,
        t(
            language,
            "The conversation will go back to before this message, and its text returns to the composer for editing. Later messages and turns are removed.",
            "对话将回到这条消息之前，消息文本会返回输入框供编辑。之后的消息和轮次将被移除。",
        ),
        13.0,
        palette.muted,
        false,
        false,
    );
    if state.unavailable {
        add(
            &mut parts,
            t(
                language,
                "No file changes are available to revert for this turn.",
                "本轮没有可还原的文件更改。",
            ),
            12.0,
            palette.muted,
            false,
            false,
        );
    } else {
        add(
            &mut parts,
            t(language, "Revert file changes", "还原文件更改"),
            13.0,
            palette.ink,
            false,
            true,
        );
    }
    if state.restore_files && state.preview.is_some() {
        add(
            &mut parts,
            t(
                language,
                "Checking the files this turn changed…",
                "正在检查本轮更改的文件…",
            ),
            12.0,
            palette.muted,
            false,
            false,
        );
    }
    if !state.files.is_empty() {
        let count = state.files.len();
        let label = match language {
            Language::English => format!("{count} file(s) changed by this turn"),
            Language::Chinese => format!("此轮更改了 {count} 个文件"),
        };
        add(&mut parts, &label, 11.5, palette.muted, false, false);
        let dimmed = !state.restore_files;
        let base_color = if state.restore_files {
            palette.ink
        } else {
            palette.muted
        };
        let path_font = FontId::new(12.0, fonts::regular());
        let row_width = (width - FILE_SCROLLBAR_ROOM).max(1.0);
        for file in state.files.iter().take(7) {
            let (effects, effect_width) = effect_pieces(ctx, file, language, dimmed, palette);
            let band_width = row_width.max(1.0);
            let cols = file_columns(
                Rect::from_min_size(Pos2::ZERO, Vec2::new(band_width, FILE_LINE_HEIGHT)),
                effect_width,
            );
            let path_width = cols.path.width();
            let paths = layout_path(
                ctx,
                &file.path,
                path_font.clone(),
                palette.muted,
                base_color,
                path_width,
            );
            let note = state.notes.get(&file.path).map(|note_kind| {
                let (label, color) = match note_kind {
                    FileNote::Kept => (t(language, "Keeps your changes", "保留你的更改"), palette.muted),
                    FileNote::Conflict => (
                        t(language, "Overwrites your changes", "将覆盖你的更改"),
                        if state.restore_files {
                            palette.red
                        } else {
                            palette.muted
                        },
                    ),
                };
                widgets::truncated_line(
                    ctx,
                    label,
                    FontId::new(11.5, fonts::regular()),
                    color,
                    cols.path.width() + cols.effect.width() + FILE_COLUMN_GAP,
                )
            });
            let height = FILE_ROW_TOP_PAD
                + FILE_LINE_HEIGHT
                + if note.is_some() { FILE_NOTE_LINE_HEIGHT } else { 0.0 }
                + FILE_ROW_BOTTOM_PAD;
            parts.push(Part {
                text: paths.base.clone(),
                toggle: false,
                height,
                file: Some(FileRowPart {
                    path: file.path.clone(),
                    dir: paths.dir,
                    base: paths.base,
                    base_offset: paths.base_offset,
                    effects,
                    effect_width,
                    note,
                }),
            });
        }
        let more = count.saturating_sub(7);
        if more > 0 {
            let label = match language {
                Language::English => format!("… and {more} more"),
                Language::Chinese => format!("…另有 {more} 个文件"),
            };
            add(&mut parts, &label, 11.5, palette.faint, false, false);
        }
    }
    if state.restore_files && state.conflicts > 0 {
        let count = state.conflicts;
        let warning = match language {
            Language::English => format!("{count} conflicting hand edit(s): Confirm overwrites them."),
            Language::Chinese => format!("有 {count} 处手动编辑冲突：确认将覆盖这些更改。"),
        };
        add(&mut parts, &warning, 12.0, palette.amber, false, false);
    }
    if let Some(error) = &state.error {
        add(
            &mut parts,
            t(
                language,
                "Could not preview files. Uncheck file restore to rewind just the conversation, or check it again to retry.",
                "无法预览文件。取消勾选可只回退对话，重新勾选可重试。",
            ),
            12.0,
            palette.muted,
            false,
            false,
        );
        add(&mut parts, error, 12.0, palette.red, false, false);
    }
    parts
}

#[derive(Default)]
struct Outcome {
    cancel: bool,
    confirm: bool,
}

fn draw_state(
    ctx: &Context,
    screen: Rect,
    state: &mut RewindState,
    language: Language,
    palette: Palette,
    suppress: bool,
) -> Outcome {
    let identity = Id::unique(("rewind", state.session_id.as_str(), state.message.user_index));
    let parts = contents(ctx, state, language, palette, SheetLayout::text_width(screen, 560.0));
    let height = parts.iter().map(|part| part.height).sum::<f32>();
    let cancel_label = t(language, "Cancel", "取消");
    let confirm_label = if state.restore_files && state.conflicts > 0 {
        t(language, "Revert anyway", "仍然还原")
    } else {
        t(language, "Rewind", "撤回")
    };
    let labels = [cancel_label, confirm_label];
    let blocked = state.restore_files && (state.preview.is_some() || state.error.is_some());
    let labels = &labels[..if blocked { 1 } else { 2 }];
    let layout = SheetLayout::new(ctx, screen, 560.0, height, labels);
    let mut outcome = Outcome::default();
    egui::Area::new(identity.with("area"))
        .fade_in(false)
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .default_size(screen.size())
        .constrain(false)
        .interactable(true)
        .show(ctx, |ui| {
            // Area remembers its previous size. Establish this frame's viewport before any
            // painting, including when a long error arrives or the window is resized.
            ui.set_min_size(screen.size());
            ui.set_clip_rect(screen);
            ui.multiply_opacity(motion::appear(ctx, identity.with("enter")));
            let painter = ui.painter().clone();
            // Every sheet dims the page by the same amount: the shared backdrop, not a private
            // 120-alpha scrim.
            let backdrop = sheet_backdrop(ui, screen, "rewind");
            let pop = SheetPop::begin(ui, "rewind-area");
            widgets::elevated_panel(&painter, layout.panel, 14.0, palette.dark, palette.raised);
            painter.rect_stroke(layout.panel, 14.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            let _ = ui.interact(layout.panel, identity.with("panel"), Sense::click());
            sheet_content(ui, layout.body, identity.with("body"), height, |ui, origin| {
                let mut y = origin.y;
                for (part_index, part) in parts.iter().enumerate() {
                    if part.toggle {
                        let rect = Rect::from_min_size(
                            Pos2::new(origin.x, y),
                            Vec2::new(layout.text_width, part.height - 8.0),
                        );
                        let mut response = ui
                            .interact(rect, identity.with("restore"), Sense::click())
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        if response.clicked() {
                            state.restore_files = !state.restore_files;
                            state.error = None;
                            ctx.request_repaint();
                            response.mark_changed();
                        }
                        response.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::Role::CheckBox,
                                true,
                                state.restore_files,
                                part.text.text(),
                            )
                        });
                        widgets::paint_row(ui, rect, &response, false, palette);
                        let box_rect =
                            Rect::from_center_size(Pos2::new(rect.left() + 8.0, rect.center().y), Vec2::splat(14.0));
                        ui.painter().rect_filled(box_rect, 3.0, palette.bg);
                        ui.painter()
                            .rect_stroke(box_rect, 3.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
                        let checked = motion::toggle(ctx, identity.with("checked"), state.restore_files);
                        if checked > 0.0 {
                            ui.painter()
                                .circle_filled(box_rect.center(), 4.0 * checked, palette.accent);
                        }
                        // The dot is centred on the row's midline, so the label must use the same
                        // optical axis. `ink_center` would let a descender ("g" in "changes") pull
                        // the whole label up and off the dot; `midline` is top-of-ink to baseline.
                        ui.painter().galley(
                            widgets::midline_centered_top(&part.text, rect.left() + 24.0, rect.center().y),
                            part.text.clone(),
                            Color32::PLACEHOLDER,
                        );
                    } else if let Some(file) = &part.file {
                        let row = Rect::from_min_size(
                            Pos2::new(origin.x, y),
                            Vec2::new((layout.text_width - FILE_SCROLLBAR_ROOM).max(1.0), part.height),
                        );
                        paint_file_row(
                            ui,
                            row,
                            file,
                            state.restore_files,
                            palette,
                            identity.with(("rewind-file", part_index)),
                        );
                    } else {
                        ui.painter()
                            .galley(Pos2::new(origin.x, y), part.text.clone(), Color32::PLACEHOLDER);
                    }
                    y += part.height;
                }
            });
            for (index, label) in labels.iter().copied().enumerate() {
                let rect = layout.buttons[index];
                // The same button grammar as every other sheet: the destructive confirm takes the
                // danger primary weight, so Rewind and Delete match.
                let clicked = dialog_button_with_id(
                    ui,
                    rect,
                    label,
                    if index == 0 {
                        widgets::ButtonKind::Secondary
                    } else {
                        widgets::ButtonKind::DangerPrimary
                    },
                    palette,
                    identity.with(if index == 0 { "cancel" } else { "confirm" }),
                );
                if clicked {
                    if index == 0 {
                        outcome.cancel = true;
                    } else {
                        outcome.confirm = true;
                    }
                }
            }
            if !suppress
                && backdrop.clicked()
                && !ctx.pointer_interact_pos().is_some_and(|pos| layout.panel.contains(pos))
            {
                outcome.cancel = true;
            }
            pop.dialog(ui, layout.panel.center());
        });
    outcome
}

/// The worker is still restoring the conversation. A plain sheet on the shared entrance rather
/// than an egui Modal with its own fade, backdrop and spinner: the arrival, the backdrop and the
/// exit sweep are the app's own motion, like every other overlay.
fn draw_rewinding(ctx: &Context, screen: Rect, language: Language, palette: Palette) {
    let id = Id::unique("rewind-in-progress");
    let text = widgets::layout_text(
        ctx,
        t(language, "Rewinding conversation…", "正在回退对话…"),
        FontId::new(13.0, fonts::regular()),
        palette.ink,
        SheetLayout::text_width(screen, 420.0),
        Some(13.0 * 1.55),
    );
    let layout = SheetLayout::new(ctx, screen, 420.0, text.size().y, &[]);
    egui::Area::new(id.with("area"))
        .fade_in(false)
        .order(Order::Foreground)
        .fixed_pos(screen.min)
        .default_size(screen.size())
        .constrain(false)
        .interactable(true)
        .show(ctx, |ui| {
            ui.set_min_size(screen.size());
            ui.set_clip_rect(screen);
            ui.multiply_opacity(motion::appear(
                ctx,
                Id::unique(("overlay-enter", "rewind-in-progress-area")),
            ));
            let painter = ui.painter().clone();
            let _backdrop = sheet_backdrop(ui, screen, "rewind-in-progress");
            let pop = SheetPop::begin(ui, "rewind-in-progress-area");
            widgets::elevated_panel(&painter, layout.panel, 14.0, palette.dark, palette.raised);
            painter.rect_stroke(layout.panel, 14.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            let _ = ui.interact(layout.panel, id.with("panel"), Sense::click());
            sheet_content(ui, layout.body, id.with("body"), text.size().y, |ui, origin| {
                ui.painter().galley(origin, text.clone(), Color32::PLACEHOLDER);
            });
            pop.dialog(ui, layout.panel.center());
        });
}

pub(crate) fn draw(app: &mut App, ctx: &Context, screen: Rect) {
    if app.rewinding.is_some() {
        draw_rewinding(ctx, screen, app.cfg.language, app.palette);
        return;
    }
    if app.rewind_dialog.is_none() {
        return;
    }
    if ctx.input_mut(|input| input.consume_key(Modifiers::NONE, Key::Escape)) {
        app.rewind_dialog = None;
        return;
    }
    let Some(mut state) = app.rewind_dialog.take() else {
        return;
    };
    state.poll_preview();
    let outcome = draw_state(
        ctx,
        screen,
        &mut state,
        app.cfg.language,
        app.palette,
        app.overlay_suppress,
    );
    if outcome.cancel {
        app.rewind_dialog = None;
    } else if outcome.confirm && (!state.restore_files || state.plan.is_some()) {
        let plan = if state.restore_files { state.plan } else { None };
        app.start_rewind(ctx, state.session_id, state.message, plan, false);
    } else {
        if state.restore_files
            && state.plan.is_none()
            && state.preview.is_none()
            && state.error.is_none()
            && let Err(error) = state.request_preview(app, ctx)
        {
            state.error = Some(error);
            ctx.request_repaint();
        }
        app.rewind_dialog = Some(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> RewindState {
        let mut state = RewindState::new(
            "authored-fixture".into(),
            RewindRequest {
                ts: 1.0,
                user_index: 3,
                text: "Public fixture message".into(),
                images: vec![],
                audio: vec![],
            },
        );
        state.restore_files = true;
        state
    }

    fn frame(
        ctx: &Context,
        screen: Rect,
        time: f64,
        state: &mut RewindState,
        events: Vec<egui::Event>,
    ) -> (Outcome, egui::FullOutput) {
        let mut outcome = Outcome::default();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events,
                ..Default::default()
            },
            |_| {
                outcome = draw_state(ctx, screen, state, Language::English, Palette::dark(), false);
            },
        );
        output.textures_delta.clear();
        (outcome, output)
    }

    #[test]
    fn rewind_wraps_long_errors_in_both_languages() {
        let ctx = Context::default();
        fonts::install(&ctx);
        let mut state = fixture();
        state.error = Some("Public error details. ".repeat(100));
        state.conflicts = 12;
        let mut output = ctx.run_ui(Default::default(), |_| {
            for language in [Language::English, Language::Chinese] {
                let parts = contents(&ctx, &state, language, Palette::dark(), 188.0);
                for part in &parts {
                    assert!(part.text.size().x <= 189.0);
                    assert!(part.height >= part.text.size().y);
                }
                assert_eq!(parts.last().unwrap().text.text(), state.error.as_ref().unwrap());
                assert!(parts.last().unwrap().text.rows.len() > 20);
            }
        });
        output.textures_delta.clear();
    }

    #[test]
    fn rewind_rows_keep_the_base_name_when_the_path_is_too_long() {
        let ctx = Context::default();
        fonts::install(&ctx);
        barehand_ui::install(&ctx, Palette::dark().dark);
        let mut state = fixture();
        let path = "long_directory/".repeat(24) + "fixture.txt";
        state.files = (0..20)
            .map(|_| crate::rewind::FileLine {
                path: path.clone(),
                status: 'M',
                added: 7,
                deleted: 2,
                binary: false,
            })
            .collect();
        let mut output = ctx.run_ui(Default::default(), |_| {
            let parts = contents(&ctx, &state, Language::English, Palette::dark(), 188.0);
            let files: Vec<_> = parts.iter().filter_map(|part| part.file.as_ref()).collect();
            assert_eq!(files.len(), 7);
            for file in files {
                // The base name gives way last: it is whole even though the directory is 24 folders deep.
                assert_eq!(file.base.text(), "fixture.txt", "base name must not be ellipsized");
                assert!(!file.base.elided, "a base name that fits is never elided");
                assert_eq!(file.base.rows.len(), 1);
                assert!(file.dir.elided, "the directory part ellipsizes");
                assert!(file.dir.size().x <= file.base_offset + 0.01);
                assert_eq!(file.effects.len(), 2);
                assert_eq!(file.effects[0].galley.text(), "+7");
                assert_eq!(file.effects[1].galley.text(), "−2");
                // Geometry: icon, path, effect tile the row with gaps and no overlap.
                let band = Rect::from_min_size(Pos2::ZERO, Vec2::new(188.0 - FILE_SCROLLBAR_ROOM, FILE_LINE_HEIGHT));
                let cols = file_columns(band, file.effect_width);
                assert_eq!(cols.icon.width(), FILE_ICON_WIDTH);
                assert!((cols.path.left() - cols.icon.right() - FILE_COLUMN_GAP).abs() < 0.01);
                assert!((cols.effect.left() - cols.path.right() - FILE_COLUMN_GAP).abs() < 0.01);
                assert!(cols.effect.right() <= band.right() + 0.01);
                assert!(file.base_offset + file.base.size().x <= cols.path.width() + 0.5);
            }
            assert!(parts.last().unwrap().text.text().contains("13 more"));
        });
        output.textures_delta.clear();
    }

    #[test]
    fn rewind_rows_place_notes_under_the_path_and_align_effect_columns() {
        use egui::Shape;

        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 760.0));
        let mut state = fixture();
        let dir = "projects/barehand/crates/barehand-app/src/";
        state.files = vec![
            crate::rewind::FileLine {
                path: format!("{dir}a.rs"),
                status: 'M',
                added: 3,
                deleted: 120,
                binary: false,
            },
            crate::rewind::FileLine {
                path: format!("{dir}longer_name_b.rs"),
                status: 'A',
                added: 50,
                deleted: 0,
                binary: false,
            },
            crate::rewind::FileLine {
                path: format!("{dir}c.rs"),
                status: 'D',
                added: 0,
                deleted: 40,
                binary: false,
            },
        ];
        state.notes.insert(state.files[0].path.clone(), FileNote::Kept);
        state.notes.insert(state.files[1].path.clone(), FileNote::Conflict);
        state.conflicts = 1;
        state.restore_files = true;

        // When the base name itself exceeds the whole column, it ellipsizes without dir overlap.
        let mut layout_output = ctx.run_ui(Default::default(), |ui| {
            let paths = layout_path(
                ui.ctx(),
                &format!("{dir}a-very-long-file-name-that-cannot-fit.txt"),
                FontId::new(12.0, fonts::regular()),
                Palette::dark().muted,
                Palette::dark().ink,
                60.0,
            );
            assert!(paths.base.size().x <= 60.01);
            assert!(paths.base.elided);
            assert!(paths.base_offset + paths.base.size().x <= 60.05);
            assert_eq!(split_path("no_dir.rs"), ("", "no_dir.rs"));
        });
        layout_output.textures_delta.clear();

        frame(&ctx, screen, 0.0, &mut state, vec![]);
        let (_, output) = frame(&ctx, screen, 10.0, &mut state, vec![]);
        let mut texts = Vec::new();
        fn collect(shape: &Shape, out: &mut Vec<(Pos2, Vec2, String)>) {
            match shape {
                Shape::Text(t) => out.push((t.pos, t.galley.size(), t.galley.job.text.to_string())),
                Shape::Vec(v) => v.iter().for_each(|s| collect(s, out)),
                _ => {}
            }
        }
        for shape in &output.shapes {
            collect(&shape.shape, &mut texts);
        }

        // Sub-lines sit on their own line below the path line, starting at the path column's left.
        let base_a = texts
            .iter()
            .find(|(_, _, s)| s == "a.rs")
            .expect("base galley a.rs painted");
        let kept_note = texts
            .iter()
            .find(|(_, _, s)| s == "Keeps your changes")
            .expect("kept note painted on its own line");
        assert!(
            kept_note.0.y > base_a.0.y + 8.0,
            "note is below path: {kept_note:?} vs {base_a:?}"
        );
        let dir_pos = texts
            .iter()
            .find(|(pos, _, _)| (pos.y - base_a.0.y).abs() < 1.0 && pos.x <= base_a.0.x + 0.01)
            .map(|(pos, _, _)| pos.x)
            .unwrap_or(base_a.0.x);
        assert!(
            (kept_note.0.x - dir_pos).abs() < 1.0,
            "note starts in path column: {kept_note:?} vs x={dir_pos}"
        );
        let conflict_note = texts
            .iter()
            .find(|(_, _, s)| s == "Overwrites your changes")
            .expect("conflict note painted");
        assert!(conflict_note.0.y > kept_note.0.y, "rows stack without overlapping");

        // Effects sit at the right and align to a common right edge inside the scrollbar gutter.
        assert!(
            texts.iter().any(|(_, _, s)| s == "−120"),
            "tabular removed count painted"
        );
        let deleted_label = texts
            .iter()
            .find(|(_, _, s)| s == "Delete")
            .expect("Delete effect for status A");
        let restore_label = texts
            .iter()
            .find(|(_, _, s)| s == "Restore")
            .expect("Restore effect for status D");
        let deleted_right = deleted_label.0.x + deleted_label.1.x;
        let restore_right = restore_label.0.x + restore_label.1.x;
        assert!(
            (deleted_right - restore_right).abs() < 0.5,
            "{deleted_right} vs {restore_right}"
        );
        let layout = SheetLayout::new(&ctx, screen, 560.0, 100.0, &["Cancel"]);
        let expected_row_right = layout.body.left() + layout.text_width - FILE_SCROLLBAR_ROOM;
        assert!(
            (deleted_right - expected_row_right).abs() < 1.5,
            "effect column ends before the scrollbar room: {deleted_right} vs expected {expected_row_right}"
        );
    }

    #[test]
    fn rewind_footer_survives_resize_and_error_growth() {
        let ctx = Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        let mut state = fixture();
        let identity = Id::unique(("rewind", state.session_id.as_str(), state.message.user_index));
        for (index, (width, height)) in [(720.0, 700.0), (280.0, 220.0), (420.0, 280.0)].into_iter().enumerate() {
            state.error = Some("Long public error. ".repeat(index * 70));
            let screen = Rect::from_min_size(Pos2::new(35.0, 60.0), Vec2::new(width, height));
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(index as f64),
                    ..Default::default()
                },
                |_| {
                    draw_state(&ctx, screen, &mut state, Language::English, Palette::dark(), false);
                    // Read before end-pass swaps this_pass/prev_pass; outside the frame egui
                    // may return the prior pass's still-registered response first.
                    // The checkbox belongs to the scrollable body, not the fixed footer.
                    let cancel = ctx.read_response(identity.with("cancel")).unwrap();
                    assert!(screen.contains_rect(cancel.rect), "{screen:?} {:?}", cancel.rect);
                    assert_eq!(cancel.rect, cancel.interact_rect);
                    assert!(ctx.read_response(identity.with("confirm")).is_none());
                },
            );
            output.textures_delta.clear();
        }
    }

    #[test]
    fn rewind_keyboard_toggle_and_cancel_never_confirm() {
        let ctx = Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(560.0, 700.0));
        let mut state = fixture();
        let identity = Id::unique(("rewind", state.session_id.as_str(), state.message.user_index));
        for index in 0..2 {
            frame(&ctx, screen, index as f64 * 0.1, &mut state, vec![]);
        }
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        };
        ctx.memory_mut(|memory| memory.request_focus(identity.with("restore")));
        let (outcome, _) = frame(&ctx, screen, 0.2, &mut state, vec![key(Key::Space)]);
        assert!(!state.restore_files);
        assert!(!outcome.confirm && !outcome.cancel);
        ctx.memory_mut(|memory| memory.request_focus(identity.with("cancel")));
        let (outcome, _) = frame(&ctx, screen, 0.3, &mut state, vec![key(Key::Enter)]);
        assert!(outcome.cancel && !outcome.confirm);
    }

    #[test]
    fn revert_file_changes_dot_and_label_share_the_row_midline() {
        use egui::Shape;

        let ctx = Context::default();
        fonts::install(&ctx);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(560.0, 700.0));
        let mut state = fixture();
        state.restore_files = true;
        let identity = Id::unique(("rewind", state.session_id.as_str(), state.message.user_index));
        // Let the dialog finish its arrival animation: a first frame at t=0 registers it, the
        // second at t=10 paints it at full opacity instead of `Shape::Noop` placeholders.
        frame(&ctx, screen, 0.0, &mut state, vec![]);
        let (_, output) = frame(&ctx, screen, 10.0, &mut state, vec![]);
        let row = ctx
            .read_response(identity.with("restore"))
            .expect("the revert-files row was not laid out")
            .rect;
        // An arrival animation can group a layer's shapes into `Shape::Vec`, so walk nested
        // shapes rather than only the top level.
        fn text_midline(shape: &Shape, needle: &str) -> Option<f32> {
            match shape {
                Shape::Text(text) if text.galley.job.text == needle => {
                    Some(text.pos.y + widgets::midline_center(&text.galley))
                }
                Shape::Vec(shapes) => shapes.iter().find_map(|shape| text_midline(shape, needle)),
                _ => None,
            }
        }
        fn dot_center(shape: &Shape, row: Rect) -> Option<Pos2> {
            match shape {
                Shape::Circle(circle)
                    if circle.radius >= 3.5
                        && (circle.center.x - (row.left() + 8.0)).abs() < 1.0
                        && (circle.center.y - row.center().y).abs() < 0.01 =>
                {
                    Some(circle.center)
                }
                Shape::Vec(shapes) => shapes.iter().find_map(|shape| dot_center(shape, row)),
                _ => None,
            }
        }
        let label = output
            .shapes
            .iter()
            .find_map(|shape| text_midline(&shape.shape, "Revert file changes"))
            .expect("the revert-files label was not painted");
        assert!(
            (label - row.center().y).abs() < 0.01,
            "label midline {label} is off the row center {}",
            row.center().y
        );
        // The filled dot inside the checkbox is centred on the same row midline as the label.
        let dot = output.shapes.iter().find_map(|shape| dot_center(&shape.shape, row));
        assert!(dot.is_some(), "the checked dot was not centred on the row midline");
    }

    #[test]
    fn rewind_motion_keeps_hit_geometry_and_stops_repainting() {
        for enabled in [false, true] {
            let ctx = Context::default();
            fonts::install(&ctx);
            motion::set_enabled(&ctx, enabled);
            let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(560.0, 700.0));
            let mut state = fixture();
            let identity = Id::unique(("rewind", state.session_id.as_str(), state.message.user_index));
            let mut rect = None;
            let mut last_delay = std::time::Duration::ZERO;
            for index in 0..20 {
                let (_, mut output) = frame(&ctx, screen, index as f64 * 0.05, &mut state, vec![]);
                let current = ctx.read_response(identity.with("confirm")).unwrap().rect;
                if let Some(rect) = rect {
                    assert_eq!(rect, current);
                } else {
                    rect = Some(current);
                }
                last_delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
                output.textures_delta.clear();
            }
            assert!(
                last_delay > std::time::Duration::from_secs(1),
                "{enabled}: {last_delay:?}"
            );
        }
    }

    #[test]
    fn conversation_rewind_starts_without_a_preview_and_never_waits_for_a_deselected_one() {
        let ctx = Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        let screen = Rect::from_min_size(Pos2::new(35.0, 60.0), Vec2::new(640.0, 480.0));
        let mut state = RewindState::new("fresh".into(), fixture().message);
        let identity = Id::unique(("rewind", state.session_id.as_str(), state.message.user_index));
        assert!(!state.restore_files && state.preview.is_none());
        let check = |state: &mut RewindState, loading: bool| {
            for _ in 0..2 {
                ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |_| {
                        draw_state(&ctx, screen, state, Language::English, Palette::dark(), false);
                    },
                )
                .drop_without_applying_deltas();
            }
            assert!(ctx.read_response(identity.with("restore")).is_some());
            assert!(ctx.read_response(identity.with("cancel")).is_some());
            assert_eq!(ctx.read_response(identity.with("confirm")).is_none(), loading);
            let parts = contents(&ctx, state, Language::English, Palette::dark(), 400.0);
            assert_eq!(
                parts.iter().any(|p| p.text.text().contains("Checking the files")),
                loading
            );
        };
        check(&mut state, false);
        let (release, wait) = std::sync::mpsc::channel();
        state.restore_files = true;
        state.preview = Some(
            Worker::spawn(&ctx, "rewind-preview-test", move |_, tx| {
                if wait.recv().is_ok() {
                    let _ = tx.send(Ok(None));
                }
            })
            .unwrap(),
        );
        check(&mut state, true);
        state.restore_files = false;
        check(&mut state, false);
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while state.preview.is_some() {
            state.poll_preview();
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(!state.restore_files && !state.unavailable && state.plan.is_none());
    }
}
