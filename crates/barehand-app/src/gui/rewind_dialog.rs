//! The Rewind confirmation: truncate the conversation at a chosen user message and optionally
//! revert that turn's file changes.

use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::TryRecvError;

use barehand_core::config::Language;
use barehand_ui::{fonts, motion, theme::Palette, widgets};
use egui::{Color32, Context, FontId, Galley, Id, Key, Modifiers, Order, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};

use super::{
    App,
    overlays::{SheetLayout, sheet_content},
};
use crate::gui::background::Worker;
use crate::gui::i18n::t;

pub(crate) struct RewindState {
    pub session_id: String,
    pub ts: f64,
    pub user_index: u32,
    pub text: String,
    pub images: Vec<String>,
    pub audio: Vec<String>,
    pub turn: Option<u32>,
    pub boundary: Option<(barehand_snapshot::SnapshotId, barehand_snapshot::SnapshotId)>,
    pub files: Vec<crate::rewind::FileLine>,
    pub conflicts: usize,
    pub restore_files: bool,
    pub error: Option<String>,
    previewing: bool,
    preview: Option<Worker<Result<Option<crate::rewind::RewindPreview>, String>>>,
}

impl RewindState {
    /// Open the confirmation immediately and read the snapshot preview on a worker. The previous
    /// synchronous read could block the window for as long as the snapshot store took to open.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn loading(
        session_id: String,
        user_index: u32,
        text: String,
        images: Vec<String>,
        audio: Vec<String>,
        ctx: &Context,
        session_dir: &Path,
        work_dir: &Path,
        ts: f64,
    ) -> Self {
        let session_dir = session_dir.to_path_buf();
        let work_dir = work_dir.to_path_buf();
        let (preview, error) = match Worker::spawn(ctx, "barehand-rewind-preview", move |_cancel, sender| {
            let result = crate::rewind::preview_message(&session_dir, &work_dir, ts);
            let _ = sender.send(result);
        }) {
            Ok(worker) => (Some(worker), None),
            Err(error) => (None, Some(format!("The file preview could not start: {error}"))),
        };
        Self {
            session_id,
            ts,
            user_index,
            text,
            images,
            audio,
            turn: None,
            boundary: None,
            files: Vec::new(),
            conflicts: 0,
            restore_files: false,
            error,
            previewing: preview.is_some(),
            preview,
        }
    }

    /// Non-blocking poll for the worker result. The send wakes the window, so no timer is needed.
    fn poll_preview(&mut self) {
        let Some(worker) = self.preview.as_ref() else {
            return;
        };
        match worker.try_recv() {
            Ok(Ok(Some(preview))) => {
                self.turn = Some(preview.turn);
                self.boundary = Some(preview.boundary);
                self.files = preview.files;
                self.conflicts = preview.conflicts;
                self.restore_files = true;
                self.error = None;
                self.previewing = false;
                self.preview = None;
            }
            Ok(Ok(None)) => {
                self.turn = None;
                self.files.clear();
                self.conflicts = 0;
                self.restore_files = false;
                self.error = None;
                self.previewing = false;
                self.preview = None;
            }
            Ok(Err(error)) => {
                self.turn = None;
                self.files.clear();
                self.conflicts = 0;
                self.restore_files = false;
                self.error = Some(error);
                self.previewing = false;
                self.preview = None;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                self.turn = None;
                self.files.clear();
                self.conflicts = 0;
                self.restore_files = false;
                self.error = Some("The file preview stopped unexpectedly.".to_owned());
                self.previewing = false;
                self.preview = None;
            }
        }
    }
}

struct Part {
    text: Arc<Galley>,
    toggle: bool,
    height: f32,
}

fn contents(ctx: &Context, state: &RewindState, language: Language, palette: Palette, width: f32) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut add = |text: &str, size: f32, color: Color32, heading: bool, toggle: bool| {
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
        parts.push(Part { text, toggle, height });
    };
    add(t(language, "Confirm undo", "确认撤销"), 15.5, palette.ink, true, false);
    add(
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
    if state.previewing {
        add(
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
    if state.turn.is_some() {
        add(
            t(language, "Revert file changes", "还原文件更改"),
            13.0,
            palette.ink,
            false,
            true,
        );
    }
    if !state.files.is_empty() {
        let count = state.files.len();
        let label = match language {
            Language::English => format!("{count} file(s) changed by this turn"),
            Language::Chinese => format!("此轮更改了 {count} 个文件"),
        };
        add(&label, 11.5, palette.muted, false, false);
        for file in state.files.iter().take(7) {
            let detail = if file.binary {
                t(language, "binary", "二进制").to_owned()
            } else {
                format!("+{} -{}", file.added, file.deleted)
            };
            add(
                &format!("{} {}  {detail}", file.status, file.path),
                12.0,
                if state.restore_files {
                    palette.ink
                } else {
                    palette.muted
                },
                false,
                false,
            );
        }
        let more = count.saturating_sub(7);
        if more > 0 {
            let label = match language {
                Language::English => format!("… and {more} more"),
                Language::Chinese => format!("…另有 {more} 个文件"),
            };
            add(&label, 11.5, palette.faint, false, false);
        }
    }
    if state.restore_files && state.conflicts > 0 {
        let count = state.conflicts;
        let warning = match language {
            Language::English => format!("{count} conflicting hand edit(s): Confirm overwrites them."),
            Language::Chinese => format!("有 {count} 处手动编辑冲突：确认将覆盖这些更改。"),
        };
        add(&warning, 12.0, palette.amber, false, false);
    }
    if let Some(error) = &state.error {
        add(error, 12.0, palette.red, false, false);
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
    let identity = Id::unique(("rewind", state.session_id.as_str(), state.user_index));
    let parts = contents(ctx, state, language, palette, SheetLayout::text_width(screen, 560.0));
    let height = parts.iter().map(|part| part.height).sum::<f32>();
    let cancel_label = t(language, "Cancel", "取消");
    let confirm_label = if state.restore_files && state.conflicts > 0 {
        t(language, "Revert anyway", "仍然还原")
    } else {
        t(language, "Rewind", "撤回")
    };
    let labels = [cancel_label, confirm_label];
    let labels = &labels[..if state.previewing { 1 } else { 2 }];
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
            painter.rect_filled(screen, 0.0, Color32::from_rgba_unmultiplied(10, 10, 14, 120));
            let backdrop = ui.interact(screen, identity.with("backdrop"), Sense::click());
            let mark = motion::mark(ctx, ui.layer_id());
            widgets::elevated_panel(&painter, layout.panel, 14.0, palette.dark, palette.raised);
            painter.rect_stroke(layout.panel, 14.0, Stroke::new(1.0, palette.hair), StrokeKind::Inside);
            let _ = ui.interact(layout.panel, identity.with("panel"), Sense::click());
            sheet_content(ui, layout.body, identity.with("body"), height, |ui, origin| {
                let mut y = origin.y;
                for part in &parts {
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
                    } else {
                        ui.painter()
                            .galley(Pos2::new(origin.x, y), part.text.clone(), Color32::PLACEHOLDER);
                    }
                    y += part.height;
                }
            });
            for (index, label) in labels.iter().copied().enumerate() {
                let rect = layout.buttons[index];
                let response = ui
                    .interact(
                        rect,
                        identity.with(if index == 0 { "cancel" } else { "confirm" }),
                        Sense::click(),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, label));
                widgets::paint_button_label(
                    ui,
                    rect,
                    &response,
                    label,
                    FontId::new(13.0, fonts::regular()),
                    if index == 0 {
                        widgets::ButtonKind::Secondary
                    } else {
                        widgets::ButtonKind::DangerPrimary
                    },
                    palette,
                );
                if response.clicked() {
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
            motion::Entrance::swift(identity.with("enter")).dialog(ctx, ui.layer_id(), mark, layout.panel.center());
        });
    outcome
}

pub(crate) fn draw(app: &mut App, ctx: &Context, screen: Rect) {
    if app.rewinding.is_some() {
        egui::Modal::new(Id::unique("rewind-in-progress")).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(t(app.cfg.language, "Rewinding conversation…", "正在回退对话…"));
            });
        });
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
    } else if outcome.confirm {
        app.perform_rewind(ctx, state);
    } else {
        app.rewind_dialog = Some(state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> RewindState {
        RewindState {
            session_id: "authored-fixture".into(),
            ts: 1.0,
            user_index: 3,
            text: "Public fixture message".into(),
            images: vec![],
            audio: vec![],
            turn: Some(2),
            boundary: None,
            files: vec![],
            conflicts: 0,
            restore_files: true,
            error: None,
            previewing: false,
            preview: None,
        }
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
    fn rewind_wraps_paths_without_expanding_the_existing_preview() {
        let ctx = Context::default();
        fonts::install(&ctx);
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
            let files: Vec<_> = parts
                .iter()
                .filter(|part| part.text.text().contains("fixture.txt"))
                .collect();
            assert_eq!(files.len(), 7);
            for file in files {
                assert!(file.text.text().contains(&path));
                assert!(file.text.size().x <= 189.0);
                assert!(file.text.rows.len() > 4);
            }
            assert!(parts.last().unwrap().text.text().contains("13 more"));
        });
        output.textures_delta.clear();
    }

    #[test]
    fn rewind_footer_survives_resize_and_error_growth() {
        let ctx = Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        let mut state = fixture();
        let identity = Id::unique(("rewind", state.session_id.as_str(), state.user_index));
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
                    for id in ["cancel", "confirm"] {
                        let response = ctx.read_response(identity.with(id)).unwrap();
                        assert!(screen.contains_rect(response.rect), "{screen:?} {:?}", response.rect);
                        assert_eq!(response.rect, response.interact_rect);
                    }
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
        let identity = Id::unique(("rewind", state.session_id.as_str(), state.user_index));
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
        let identity = Id::unique(("rewind", state.session_id.as_str(), state.user_index));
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
            let identity = Id::unique(("rewind", state.session_id.as_str(), state.user_index));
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
    fn loading_state_shows_progress_and_keeps_only_cancel_available() {
        let ctx = Context::default();
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        let screen = Rect::from_min_size(Pos2::new(35.0, 60.0), Vec2::new(640.0, 480.0));
        let mut state = fixture();
        state.turn = None;
        state.files.clear();
        state.conflicts = 0;
        state.restore_files = false;
        state.previewing = true;
        let identity = Id::unique(("rewind", state.session_id.as_str(), state.user_index));
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(0.0),
                ..Default::default()
            },
            |_| {
                draw_state(&ctx, screen, &mut state, Language::English, Palette::dark(), false);
                assert!(ctx.read_response(identity.with("cancel")).is_some());
                assert!(ctx.read_response(identity.with("confirm")).is_none());
            },
        );
        output.textures_delta.clear();
        let parts = contents(&ctx, &state, Language::English, Palette::dark(), 400.0);
        assert!(
            parts
                .iter()
                .any(|part| part.text.text().contains("Checking the files this turn changed"))
        );
        assert!(!parts.iter().any(|part| part.text.text() == "Revert file changes"));
    }
}
