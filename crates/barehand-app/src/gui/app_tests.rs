//! Application-level regression tests.

use super::*;
use crate::test_support::{click_at, temp_dir as test_app_root};
use barehand_core::paths::Paths;
use barehand_core::session::{append_journal, read_journal};

#[test]
fn single_line_preedit_survives_idle_frames_and_replaces_the_whole_composition() {
    use egui::{Event, ImeEvent};
    let ctx = Context::default();
    let id = Id::unique("ime-address");
    let mut text = String::new();
    let mut frame = |events| {
        ctx.run_ui(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                ctx.memory_mut(|m| m.request_focus(id));
                ui.add(egui::TextEdit::singleline(&mut text).id(id).hint_text("example.com"));
            },
        )
        .drop_without_applying_deltas();
        text.clone()
    };
    let preedit = |s: &str| {
        Event::Ime(ImeEvent::Preedit {
            text: s.into(),
            active_range_chars: Some(s.chars().count()..s.chars().count()),
        })
    };
    frame(vec![]);
    for pinyin in ["b", "ba", "bai", "bai'du"] {
        assert_eq!(frame(vec![preedit(pinyin)]), pinyin);
        assert_eq!(frame(vec![]), pinyin);
    }
    let commit = Event::Ime(ImeEvent::Commit("百度".into()));
    assert_eq!(frame(vec![preedit(""), commit]), "百度");
    // A real Latin prefix identical to the first preedit must survive cancellation.
    assert_eq!(frame(vec![Event::Text("b".into()), preedit("b")]), "百度bb");
    frame(vec![]);
    assert_eq!(frame(vec![preedit("")]), "百度b");
}

#[test]
fn single_line_overflow_follows_caret_motion_and_retargets_without_snapping() {
    use egui::text::{CCursor, CCursorRange};
    let ctx = Context::default();
    fonts::install(&ctx);
    motion::set_enabled(&ctx, true);
    let id = Id::unique("test-overflow");
    let seconds = f64::from(motion::CONTROL_SECONDS);
    let frame = |time: f64, cursor: Option<usize>| {
        let mut offset = 0.0;
        let input = egui::RawInput {
            time: Some(time * seconds),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            let mut value = "流动 text ".repeat(16);
            if let Some(index) = cursor {
                let mut state = egui::text_edit::TextEditState::load(&ctx, id).unwrap_or_default();
                let pos = index.min(value.chars().count());
                state.cursor.set_char_range(Some(CCursorRange::one(CCursor::new(pos))));
                state.store(&ctx, id);
                ctx.memory_mut(|m| m.request_focus(id));
            } else {
                ctx.memory_mut(|m| m.surrender_focus(id));
            }
            let out = egui::TextEdit::singleline(&mut value)
                .id(id)
                .desired_width(100.0)
                .show(ui);
            offset = out.text_clip_rect.left() - out.galley_pos.x;
        });
        output.textures_delta.clear();
        offset
    };
    let end = Some(usize::MAX);
    assert_eq!(frame(0.0, Some(0)), 0.0);
    assert_eq!(frame(1.0, end), 0.0);
    let mid = frame(1.5, end);
    let full = frame(2.1, end);
    assert!(full > 100.0 && mid < full);
    assert!((mid / full - motion::ease(0.5)).abs() < 0.001);
    assert_eq!(frame(3.0, None), full);
    let returning = frame(3.5, None);
    assert!(returning > 0.0 && returning < mid);
    assert!((frame(3.5, end) - returning).abs() < 0.01);
    assert!(frame(3.75, end) > returning);
    motion::set_enabled(&ctx, false);
    assert_eq!(frame(3.8, Some(0)), 0.0);
    assert_eq!(frame(3.9, end), full);
    assert_eq!(frame(4.0, None), 0.0);
}

#[test]
fn label_drag_distinguishes_cross_paragraph_selection_from_dragging_existing_text() {
    use egui::{Event, Modifiers, PointerButton};
    let ctx = Context::default();
    fonts::install(&ctx);
    let mut drag = LabelDrag::Idle;
    let mut time = 0.0;
    let mut frame = |events, retry| {
        time += 0.016;
        let mut points = Vec::new();
        let input = egui::RawInput {
            time: Some(time),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            drag.before_layout(&ctx, false);
            points.clear();
            for line in ["before alpha", "middle", "omega after"] {
                let galley = ui
                    .painter()
                    .layout_no_wrap(line.into(), FontId::proportional(16.0), Color32::WHITE);
                let (rect, _) = ui.allocate_exact_size(galley.size(), egui::Sense::hover());
                for index in 0..=line.len() {
                    points.push(
                        rect.min
                            + galley
                                .pos_from_cursor(egui::text::CCursor::new(index))
                                .center()
                                .to_vec2(),
                    );
                }
                crate::gui::selectable::galley(ui, rect, galley);
            }
            drag.after_layout(&ctx);
            if retry && ctx.current_pass_index() == 0 {
                ctx.request_discard("test layout replay");
            }
        });
        output.textures_delta.clear();
        let copied = output.platform_output.commands.iter().find_map(|c| match c {
            egui::OutputCommand::CopyText(s) => Some(s.clone()),
            _ => None,
        });
        (points, copied)
    };
    let button = |pos, pressed| Event::PointerButton {
        pos,
        pressed,
        button: PointerButton::Primary,
        modifiers: Modifiers::NONE,
    };
    let (points, _) = frame(vec![], false);
    let (a, b) = (points[7], points[25]);
    for (from, to) in [(b, a), (a, b)] {
        frame(
            vec![button(from, true), Event::PointerMoved(to), button(to, false)],
            true,
        );
        let (_, text) = frame(vec![Event::Copy], false);
        assert_eq!(
            text.unwrap().split_whitespace().collect::<Vec<_>>(),
            ["alpha", "middle", "omega"]
        );
        assert!(!egui::DragAndDrop::has_any_payload(&ctx));
        ctx.plugin::<egui::text_selection::LabelSelectionState>()
            .lock()
            .clear_selection();
    }
    // A new drag can end over its own freshly painted highlight in pass 2.
    frame(vec![button(a, true), Event::PointerMoved(b)], true);
    assert!(!egui::DragAndDrop::has_any_payload(&ctx));
    frame(vec![button(b, false)], false);
    frame(vec![button(points[9], true), Event::PointerMoved(points[0])], false);
    let payload = egui::DragAndDrop::payload::<egui::text_selection::DraggedText>(&ctx).unwrap();
    assert_eq!(
        payload.text.split_whitespace().collect::<Vec<_>>(),
        ["alpha", "middle", "omega"]
    );
}

#[test]
fn secondary_drag_in_a_text_edit_preserves_both_selection_ends() {
    use egui::{Event, Modifiers, PointerButton};
    let ctx = Context::default();
    fonts::install(&ctx);
    let id = Id::unique("context-test");
    let mut text = String::from("alpha beta gamma");
    let mut frame = |events| {
        let mut center = Pos2::ZERO;
        let mut output = ctx.run_ui(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                let edit = egui::TextEdit::singleline(&mut text).id(id).show(ui);
                center = edit.galley_pos + edit.galley.size() * 0.5;
            },
        );
        output.textures_delta.clear();
        center
    };
    let pos = frame(vec![]);
    ctx.memory_mut(|m| m.request_focus(id));
    frame(vec![]); // Install the initial caret before extending it.
    frame(vec![Event::Key {
        key: egui::Key::A,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::COMMAND,
    }]);
    let range = egui::text_edit::TextEditState::load(&ctx, id)
        .unwrap()
        .cursor
        .char_range()
        .unwrap();
    assert!(!range.is_empty());
    let button = |pos, pressed| Event::PointerButton {
        pos,
        pressed,
        button: PointerButton::Secondary,
        modifiers: Modifiers::NONE,
    };
    frame(vec![Event::PointerMoved(pos), button(pos, true)]);
    let moved = pos + Vec2::new(10., 0.);
    frame(vec![Event::PointerMoved(moved)]);
    frame(vec![button(moved, false)]);
    assert_eq!(
        egui::text_edit::TextEditState::load(&ctx, id)
            .unwrap()
            .cursor
            .char_range(),
        Some(range)
    );
}

#[test]
fn cite_appends_an_undoable_quote_without_overwriting_the_draft() {
    let (mut app, root) = test_app("cite");
    let ctx = Context::default();
    app.composer = "草稿".into();
    app.composer_select_all(&ctx);
    app.handle_context_action(&ctx, ContextAction::CiteInComposer("地\r\n\r\nb".into()));
    assert_eq!(app.composer, "草稿\n> 地\n> \n> b\n\n");
    assert!(app.focus_composer);
    app.composer_history_step(&ctx, false);
    assert_eq!(app.composer, "草稿");
    let _ = std::fs::remove_dir_all(root);
}

fn history_note(text: &str) -> ConvItem {
    ConvItem::Note {
        text: text.to_owned(),
        ts: 0.0,
    }
}

#[test]
fn back_to_latest_only_animates_a_jump_when_the_destination_is_visible() {
    assert!(back_to_latest_is_a_flight(801.0, 800.0));
    assert!(back_to_latest_is_a_flight(1_000_000.0, 800.0));
    assert!(!back_to_latest_is_a_flight(800.0, 800.0));
    assert!(!back_to_latest_is_a_flight(20.0, 800.0));
    assert!(!back_to_latest_is_a_flight(100.0, 0.0));
}

fn optimistic_user(text: &str, ts: f64, user_index: u32) -> ConvItem {
    ConvItem::User {
        text: text.into(),
        images: Vec::new(),
        audio: Vec::new(),
        queued: false,
        ts,
        user_index,
    }
}

#[test]
fn titlebar_regions_cover_every_pixel_that_is_not_a_control() {
    let strip = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 64.0));
    let controls = [
        Rect::from_min_size(Pos2::new(27.0, 17.0), Vec2::new(28.0, 28.0)),
        Rect::from_min_size(Pos2::new(210.0, 17.0), Vec2::new(30.0, 30.0)),
        Rect::from_min_size(Pos2::new(1230.0, 20.0), Vec2::new(30.0, 30.0)),
    ];
    let mut regions = Vec::new();
    titlebar_regions(strip, &controls, &mut regions);
    let storage = regions.as_ptr();
    titlebar_regions(strip, &controls, &mut regions);
    assert_eq!(regions.as_ptr(), storage);
    for (index, region) in regions.iter().enumerate() {
        for other in &regions[..index] {
            assert!(!region.intersect(*other).is_positive(), "{region:?} overlaps {other:?}");
        }
    }
    let total: f32 = regions.iter().chain(&controls).map(Rect::area).sum();
    assert_eq!(total, strip.area());
    for point in [
        Pos2::new(10.0, 10.0),
        Pos2::new(100.0, 62.0),
        Pos2::new(195.0, 30.0),
        Pos2::new(600.0, 12.0),
        Pos2::new(1237.0, 62.0),
    ] {
        let index = regions.iter().find(|region| region.contains(point));
        assert!(index.is_some(), "{point:?} should be caption");
        assert!(
            controls.iter().all(|control| !control.contains(point)),
            "{point:?} is not a control"
        );
        assert_eq!(
            regions.iter().filter(|region| region.contains(point)).count(),
            1,
            "{point:?} must belong to one region"
        );
    }
    for point in [Pos2::new(40.0, 30.0), Pos2::new(225.0, 32.0), Pos2::new(1245.0, 35.0)] {
        assert!(
            regions.iter().all(|region| !region.contains(point)),
            "{point:?} is a control, not caption"
        );
    }
}

#[test]
fn both_header_title_blocks_are_bottom_anchored_on_one_type_scale() {
    let (crumb, title) = header_title_positions(24.0, HEADER_HEIGHT, 16.0);
    assert_eq!(crumb.x, 24.0);
    assert_eq!(title.x, 24.0);
    assert_eq!(title.y - crumb.y, 16.0);
    let safe_bottom = HEADER_HEIGHT - widgets::EDGE_FADE - 2.0;
    assert!((title.y + HEADER_TITLE_LINE - safe_bottom).abs() < 0.001);
    assert_eq!(HEADER_CRUMB_SIZE, 11.0);
    assert_eq!(HEADER_TITLE_SIZE, 14.0);
}

#[test]
fn close_waits_for_a_second_request_only_while_work_is_running() {
    let now = Instant::now();
    let armed = now + CLOSE_ARM_WINDOW;
    assert!(!close_should_wait(false, None, now));
    assert!(close_should_wait(true, None, now));
    assert!(!close_should_wait(true, Some(armed), armed - Duration::from_millis(1)));
    assert!(close_should_wait(true, Some(armed), armed));
    assert!(!close_should_wait(false, Some(armed), armed - Duration::from_millis(1)));
}

fn history_batch(reset: bool, base_len: usize, users: u32, appended: Vec<ConvItem>) -> conversation::JournalDelta {
    let mut delta = conversation::JournalDelta::default();
    delta.reset = reset;
    delta.base_len = base_len;
    delta.users = users;
    delta.appended = appended;
    delta
}

#[test]
fn foreground_composer_receives_wheel_before_the_log_behind_it() {
    let ctx = Context::default();
    fonts::install(&ctx);
    motion::set_enabled(&ctx, false);
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 640.0));
    let dock = Rect::from_min_size(Pos2::new(20.0, 360.0), Vec2::new(380.0, 240.0));
    let editor = Rect::from_min_size(dock.min + Vec2::splat(16.0), Vec2::new(338.0, 150.0));
    let mut text = "long editable line\n".repeat(80);
    let mut frame = |time, pointer: Pos2, wheel: f32| {
        let mut offsets = (0.0, 0.0);
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                time: Some(time),
                events: vec![egui::Event::PointerMoved(pointer)],
                ..Default::default()
            },
            |ui| {
                ui.input_mut(|input| input.smooth_scroll_delta = Vec2::new(0.0, wheel));
                let mut log = ui.new_child(egui::UiBuilder::new().max_rect(screen));
                let history = egui::ScrollArea::vertical()
                    .id_salt("wheel-log")
                    .scroll_source(conversation_scroll_source(dock.contains(pointer)))
                    .auto_shrink([false, false])
                    .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                    .show(&mut log, |ui| {
                        ui.allocate_space(Vec2::new(300.0, 5000.0));
                    });
                let edit = composer_editor(
                    ui,
                    editor,
                    Id::unique("wheel-editor"),
                    "a",
                    &mut text,
                    egui::TextFormat::simple(FontId::new(14.0, fonts::regular()), Color32::WHITE),
                    editor.bottom(),
                );
                offsets = (history.state.clamped_offset().y, edit.state.clamped_offset().y);
            },
        );
        output.textures_delta.clear();
        offsets
    };
    frame(0.0, editor.center(), 0.0);
    frame(0.02, editor.center(), 0.0);
    let (log, composer) = frame(0.04, editor.center(), -80.0);
    assert_eq!(log, 0.0, "a painted-behind log cannot consume the dock's wheel input");
    assert!(composer > 0.0, "the foreground editor must scroll");
    let (log, unchanged) = frame(0.06, Pos2::new(160.0, 150.0), -80.0);
    assert!(log > 0.0);
    assert_eq!(unchanged, composer);
}

#[test]
fn compact_welcome_keeps_complete_artwork_above_the_project_picker() {
    for height in [60.0, 110.0, 140.0, 200.0, 300.0] {
        let body = Rect::from_min_size(Pos2::new(30.0, 64.0), Vec2::new(400.0, height));
        let (brand, tagline, chip) = welcome_art_regions(body, 280.0, 360.0);
        for art in [brand, tagline].into_iter().flatten() {
            assert!(body.contains_rect(art));
            assert!(art.bottom() <= chip - 20.0);
        }
        assert!(chip >= body.top());
        assert!(chip + 34.5 <= body.bottom());
    }
}

#[test]
fn image_thumbnails_preserve_aspect_with_bounded_click_targets() {
    assert_eq!(thumbnail_size(Vec2::new(440.0, 100.0), 500.0), Vec2::new(226.0, 56.0));
    assert_eq!(thumbnail_size(Vec2::new(10.0, 200.0), 500.0), Vec2::new(36.0, 76.0));
    assert_eq!(thumbnail_size(Vec2::splat(2.0), 500.0), Vec2::splat(36.0));
    assert_eq!(thumbnail_size(Vec2::splat(200.0), 50.0), Vec2::splat(50.0));
}

#[test]
fn composer_budget_keeps_queue_attachments_editor_and_controls_on_screen() {
    for height in [320.0, 480.0, 640.0, 900.0] {
        for line in [21.7, 31.0] {
            for queued in [false, true] {
                let outbox = if queued { height * 0.30 + 8.0 } else { 0.0 };
                for tray in [0.0, 76.0, 4000.0] {
                    for expanded in [false, true] {
                        let (tray_view, text) = composer_budget(height, 64.0, outbox, tray, line, expanded);
                        let attachments = if tray_view > 0.0 { tray_view + 10.0 } else { 0.0 };
                        assert!(tray_view <= tray);
                        assert!(text >= line);
                        assert!(64.0 + outbox + 114.0 + attachments + text <= height + 0.01);
                    }
                }
            }
        }
    }
}

#[test]
fn effort_slider_keeps_fixed_level_labels_and_uses_infinity_for_persistent() {
    let offered = ["low", "medium", "high", "xhigh", "max", "persistent"]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert_eq!(effort_label("low", &offered), "Low");
    assert_eq!(effort_label("medium", &offered), "Medium");
    assert_eq!(effort_label("high", &offered), "High");
    assert_eq!(effort_label("xhigh", &offered), "Xhigh");
    assert_eq!(effort_label("max", &offered), "Max");
    assert_eq!(effort_label("persistent", &offered), "\u{221e}");
}

#[test]
fn find_bar_columns_fit_narrow_panes_on_one_axis() {
    for width in [220.0, 280.0, 380.0, 720.0] {
        let row = Rect::from_min_size(Pos2::new(24.0, 70.0), Vec2::new(width, 32.0));
        let (field, count, buttons, scope) = find_bar_regions(row, 40.0);
        let columns = [scope, field, count, buttons[0], buttons[1], buttons[2]];
        for column in columns {
            assert!(row.contains_rect(column));
            assert_eq!(column.center().y, row.center().y);
        }
        assert!(columns.windows(2).all(|pair| pair[0].right() < pair[1].left()));
    }
}

#[test]
fn find_bar_ink_shares_one_axis_across_scripts_and_scales() {
    use crate::test_support::{icon_axis, text_axis};
    let (mut app, root) = test_app("find-bar-ink");
    let panel = Rect::from_min_size(Pos2::new(20.0, 31.0), Vec2::new(400.0, 44.0));
    for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25] {
        for (query, language) in [
            ("", Language::English),
            ("", Language::Chinese),
            ("Type gyp", Language::English),
            ("查找内容", Language::Chinese),
            ("查找 gyp 中文 A1", Language::English),
        ] {
            let ctx = Context::default();
            barehand_ui::install(&ctx, false);
            motion::set_enabled(&ctx, false);
            ctx.set_pixels_per_point(scale);
            app.icons = IconCache::default();
            app.cfg.language = language;
            app.find.query = query.into();
            app.find.include_work = language == Language::Chinese;
            let frame = ctx.run_ui(Default::default(), |ui| {
                app.draw_find_bar_contents(ui, panel, Palette::light(), &mut false);
            });
            let atlas = ctx.fonts(|f| f.image());
            let axes: Vec<_> = frame
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if !text.galley.text().is_empty() => Some(text_axis(text, &atlas, scale)),
                    egui::Shape::Mesh(mesh) if mesh.vertices.len() == 4 => Some(icon_axis(mesh, &frame, scale)),
                    _ => None,
                })
                .collect();
            frame.drop_without_applying_deltas();
            let center = panel.center().y * scale;
            assert_eq!(axes.len(), 6, "{scale}x {query:?} {axes:?}");
            assert!(
                axes.iter().all(|y| (y - center).abs() <= 0.51),
                "{scale}x {query:?} {language:?}: {axes:?} vs {center}"
            );
        }
    }
    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn history_recall_only_visits_the_requested_prefix() {
    let global = (0..20_001).map(|n| format!("message {n}")).collect::<Vec<_>>();
    let mut visited = 0;
    let mut nav = None;
    let mut composer = "draft".to_owned();
    assert!(history_step(
        sent_history_entries(&[], &global).inspect(|_| visited += 1),
        &mut nav,
        &mut composer,
        true
    ));
    assert_eq!(visited, 1);
    assert_eq!(composer, "message 20000");
    assert!(history_step(
        sent_history_entries(&[], &global).inspect(|_| visited += 1),
        &mut nav,
        &mut composer,
        false
    ));
    assert_eq!(visited, 1);
    assert_eq!(composer, "draft");
}

#[test]
fn service_choices_fit_before_artwork_on_a_minimum_size_window() {
    for rows in [1.0, 2.0] {
        let measured = 30.0 + 26.0 * BODY_LINE + (rows - 1.0) * 10.0;
        for available in 258..600 {
            let layout = setup_layout(available as f32, 392.0, measured, rows);
            assert!(layout.height <= available as f32 + 0.01);
            assert!(layout.tile_height >= 26.0 * BODY_LINE + 18.0);
            assert!(layout.brand_height == 0.0 || layout.brand_height >= 28.0);
        }
        let full = setup_layout(800.0, 720.0, measured, rows);
        assert!((full.brand_height * LOCKUP_ASPECT - 300.0).abs() < 0.01);
        assert_eq!(full.tile_height, 72.3);
    }
}

#[test]
fn welcome_dock_stays_on_screen_while_short_body_scrolls() {
    for origin in [Pos2::ZERO, Pos2::new(60.0, 90.0)] {
        for height in [320.0, 480.0, 640.0, 1080.0] {
            let main = Rect::from_min_size(origin, Vec2::new(420.0, height));
            let dock = height * 0.4 + 114.0;
            let (body, composer) = welcome_regions(main, 64.0, 300.0, dock);
            assert!(main.contains_rect(body));
            assert_eq!(composer, body.bottom());
            assert!(composer + dock <= main.bottom() + 0.01);
            assert!(body.top() >= main.top() + 64.0);
            if height >= 1080.0 {
                assert_eq!(body.height(), 300.0);
                assert!(((body.top() - main.top() - 64.0) - (main.bottom() - composer - dock)).abs() < 0.01);
            }
        }
    }
}

#[test]
fn composer_applies_same_frame_typing_before_accepting_a_completion() {
    let (mut app, root) = test_app("completion-order");
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    motion::set_enabled(&ctx, false);
    app.user_commands.value = Some(Arc::new(vec![user_commands::Command {
        name: "/review".into(),
        description: "Review".into(),
        body: "Review".into(),
    }]));
    let card = Rect::from_min_size(Pos2::new(80., 480.), Vec2::new(620., 120.));
    let frame = |app: &mut App, events| {
        ctx.run_ui(
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| {
                let layout = app.composer_layout(&ctx, ui.max_rect(), card.width(), 0.0);
                app.draw_composer(ui, card, layout, 0.0);
            },
        )
        .drop_without_applying_deltas();
    };
    frame(&mut app, vec![]);
    frame(&mut app, vec![egui::Event::Text("/re".into())]);
    assert!(app.slash.is_active());
    frame(
        &mut app,
        vec![
            egui::Event::Text("v".into()),
            egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
    );
    assert_eq!(app.composer, "/review ");
    assert!(!app.slash.is_active());
    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn rapid_completion_keys_do_not_submit_the_composer_in_the_same_frame() {
    use egui::{Event, Key, Modifiers};
    let key = |key, modifiers| Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    };
    let mut input = egui::InputState::default();
    input.events = vec![
        key(Key::ArrowDown, Modifiers::NONE),
        key(Key::Enter, Modifiers::NONE),
        key(Key::Tab, Modifiers::NONE),
        key(Key::Enter, Modifiers::SHIFT),
    ];
    assert_eq!(list_keys(&mut input, true), (1, Some(Key::Enter)));
    assert_eq!(input.events, [key(Key::Enter, Modifiers::SHIFT)]);
    let mut repeat = key(Key::Enter, Modifiers::NONE);
    if let Event::Key { repeat, .. } = &mut repeat {
        *repeat = true;
    }
    input.events = vec![repeat, key(Key::Tab, Modifiers::NONE)];
    assert_eq!(list_keys(&mut input, false), (0, None));
    assert_eq!(input.events, [key(Key::Tab, Modifiers::NONE)]);
}

#[test]
fn completion_accepts_only_unmodified_enter_or_tab() {
    let ctx = Context::default();
    for (modifiers, expected) in [
        (egui::Modifiers::NONE, true),
        (egui::Modifiers::SHIFT, false),
        (egui::Modifiers::ALT, false),
        (egui::Modifiers::CTRL, false),
    ] {
        for key in [egui::Key::Enter, egui::Key::Tab] {
            let mut consumed = false;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    events: vec![egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers,
                    }],
                    ..Default::default()
                },
                |ui| {
                    consumed = ui
                        .ctx()
                        .input_mut(|input| consume_key_exact(input, egui::Modifiers::NONE, key));
                },
            );
            output.textures_delta.clear();
            assert_eq!(consumed, expected, "{key:?} with {modifiers:?}");
        }
    }
}

#[test]
fn native_text_paste_follows_queued_input_and_respects_overlays() {
    let (mut app, root) = test_app("paste-order");
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    motion::set_enabled(&ctx, false);
    app.splash_considered = true;
    app.splash = None;
    app.composer = "old".into();
    let frame = |app: &mut App, events| {
        ctx.run_ui(
            egui::RawInput {
                events,
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(980.0, 760.0))),
                ..Default::default()
            },
            |ui| app.ui(ui),
        )
        .drop_without_applying_deltas();
    };
    frame(&mut app, vec![]);
    frame(&mut app, vec![]);
    assert!(app.composer_wants_clipboard_paste(&ctx));
    let mut events = vec![egui::Event::Key {
        key: egui::Key::A,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::COMMAND | egui::Modifiers::CTRL,
    }];
    app.paste_text(&ctx, "中\r\nB".into(), Some(&mut events));
    events.push(egui::Event::Text("!".into()));
    assert_eq!(app.composer, "old");
    frame(&mut app, events);
    assert_eq!(app.composer, "中\nB!");
    app.composer_select_all(&ctx);
    app.paste_text(&ctx, "menu".into(), None);
    assert_eq!(app.composer, "menu");
    app.nav_open = true;
    assert!(!app.composer_wants_clipboard_paste(&ctx));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn the_composer_menu_takes_the_same_undo_and_redo_steps_as_the_keyboard() {
    let ctx = Context::default();
    fonts::install(&ctx);
    let id = Id::unique("composer-input");
    let mut text = String::new();
    let mut frame = |time: f64, events: Vec<egui::Event>| {
        let mut output = ctx.run_ui(
            egui::RawInput {
                time: Some(time),
                events,
                ..Default::default()
            },
            |ui| {
                ui.add(egui::TextEdit::multiline(&mut text).id(id));
            },
        );
        output.textures_delta.clear();
    };
    ctx.memory_mut(|memory| memory.request_focus(id));
    frame(0.0, vec![egui::Event::Text("a".into())]);
    // egui's undoer only records a point once the text has been stable for a second.
    frame(1.2, vec![]);
    frame(1.3, vec![egui::Event::Text("b".into())]);
    frame(2.6, vec![]);
    assert_eq!(text, "ab");
    assert_eq!(editor_history(&ctx, id, &text), (true, false));
    assert!(editor_history_step(&ctx, id, &mut text, false));
    assert_eq!(text, "a");
    assert_eq!(editor_history(&ctx, id, &text), (true, true));
    assert!(editor_history_step(&ctx, id, &mut text, true));
    assert_eq!(text, "ab");
}

#[test]
fn native_edit_before_the_first_frame_uses_the_incoming_drafts_selection_and_undo() {
    let (mut app, root) = test_app("draft-native-edit");
    let ctx = Context::default();
    app.composer = "old".into();
    app.composer_select_all(&ctx);
    app.stash_draft();
    app.pending_folder = Some(root.to_string_lossy().into_owned());
    app.restore_draft();
    app.composer = "新草稿".into();
    app.composer_insert_text(&ctx, "!");
    assert_eq!(app.composer, "新草稿!");
    app.composer_history_step(&ctx, false);
    assert_eq!(app.composer, "新草稿");
    app.stash_draft();
    app.pending_folder = None;
    app.restore_draft();
    assert_eq!(app.composer_selection(&ctx), Some("old"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_drafts_undo_history_never_leaks_into_another_draft() {
    let (mut app, root) = test_app("draft-undo");
    let ctx = Context::default();
    fonts::install(&ctx);
    let id = Id::unique("composer-input");
    let frame = |app: &mut App, time: f64, events: Vec<egui::Event>| {
        let mut output = ctx.run_ui(
            egui::RawInput {
                time: Some(time),
                events,
                ..Default::default()
            },
            |ui| {
                ui.add(egui::TextEdit::multiline(&mut app.composer).id(id));
            },
        );
        output.textures_delta.clear();
    };
    ctx.memory_mut(|memory| memory.request_focus(id));
    // Draft A types "a" and pauses, so egui's undoer records a point.
    app.composer_state_owner = Some("A".to_owned());
    frame(&mut app, 0.0, vec![egui::Event::Text("a".into())]);
    frame(&mut app, 1.2, vec![]);
    // Draft B has no state of its own; it types "b" and pauses.
    app.adopt_draft_edit_state(&ctx, id, "B".to_owned());
    app.composer.clear();
    frame(&mut app, 2.0, vec![egui::Event::Text("b".into())]);
    frame(&mut app, 3.3, vec![]);
    // Back in A, Ctrl+Z undoes A's own typing and must never bring B's text back.
    app.adopt_draft_edit_state(&ctx, id, "A".to_owned());
    app.composer = "a".to_owned();
    frame(
        &mut app,
        4.0,
        vec![egui::Event::Key {
            key: egui::Key::Z,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        }],
    );
    assert_eq!(app.composer, "", "Ctrl+Z in A undoes A's own typing");
    app.forget_draft_edit_state("A");
    app.adopt_draft_edit_state(&ctx, id, "B".into());
    assert!(
        !app.draft_edit_states.contains_key("A"),
        "a discarded owner cannot be parked again"
    );
    app.adopt_draft_edit_state(&ctx, id, String::new());
    frame(&mut app, 5.0, vec![egui::Event::Text("first message".into())]);
    frame(&mut app, 6.5, vec![]);
    app.adopt_new_draft_owner("", "new-id");
    assert_eq!(app.composer_state_owner.as_deref(), Some("new-id"));
    app.composer.clear();
    app.adopt_draft_edit_state(&ctx, id, String::new());
    assert!(app.draft_edit_states.contains_key("new-id"));
    assert_eq!(
        editor_history(&ctx, Id::unique("composer-input"), &app.composer),
        (false, false)
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn the_composer_keeps_its_caret_keys_and_owns_escape() {
    let ctx = Context::default();
    fonts::install(&ctx);
    let id = Id::unique("composer-caret-keys");
    let rect = Rect::from_min_size(Pos2::new(40.0, 80.0), Vec2::new(280.0, 60.0));
    let font = FontId::new(14.0, fonts::regular());
    let mut text = String::new();
    let key = |key: egui::Key| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    let mut frame = |time: f64, events: Vec<egui::Event>| {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0))),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ui| {
                let _ = composer_editor(
                    ui,
                    rect,
                    id,
                    "a",
                    &mut text,
                    egui::TextFormat::simple(font.clone(), Color32::WHITE),
                    rect.bottom(),
                );
            },
        );
        output.textures_delta.clear();
    };
    ctx.memory_mut(|memory| memory.request_focus(id));
    frame(0.0, vec![]);
    // The editor locks its filter from its second focused pass.
    frame(0.1, vec![]);
    frame(0.2, vec![egui::Event::Text("abc".into())]);
    frame(0.3, vec![key(egui::Key::ArrowLeft)]);
    assert!(
        ctx.memory(|memory| memory.has_focus(id)),
        "Left moves the caret; it must not move focus"
    );
    let cursor = egui::TextEdit::load_state(&ctx, id)
        .and_then(|state| state.cursor.char_range())
        .map(|range| range.primary.index.0);
    assert_eq!(cursor, Some(2), "Left moved the caret one character");
    frame(0.4, vec![key(egui::Key::ArrowUp)]);
    assert!(
        ctx.memory(|memory| memory.has_focus(id)),
        "Up stays with the editor too"
    );
    frame(0.5, vec![key(egui::Key::Escape)]);
    assert!(
        ctx.memory(|memory| memory.has_focus(id)),
        "the composer owns Escape; the app reads it at the end of the frame"
    );
}

#[test]
fn the_menubar_filter_keeps_its_caret_keys_and_owns_escape() {
    let (mut app, root) = test_app("menubar-filter-keys");
    let ctx = Context::default();
    fonts::install(&ctx);
    let id = Id::unique("menubar-session-filter");
    let key = |key: egui::Key| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    let frame = |app: &mut App, time: f64, events: Vec<egui::Event>| {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0))),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ui| {
                let painter = ui.painter().clone();
                app.draw_menubar_filter(ui, &ctx, &painter, 10.0, 10.0, 300.0);
            },
        );
        output.textures_delta.clear();
    };
    app.menubar_filter_open = true;
    app.menubar_filter_focus = true;
    frame(&mut app, 0.0, vec![]);
    frame(&mut app, 0.1, vec![]);
    frame(&mut app, 0.2, vec![egui::Event::Text("abc".into())]);
    frame(&mut app, 0.3, vec![key(egui::Key::ArrowLeft)]);
    assert!(
        ctx.memory(|memory| memory.has_focus(id)),
        "Left moves the caret; it must not move focus"
    );
    let cursor = egui::TextEdit::load_state(&ctx, id)
        .and_then(|state| state.cursor.char_range())
        .map(|range| range.primary.index.0);
    assert_eq!(cursor, Some(2), "Left moved the caret one character");
    assert_eq!(app.menubar_filter, "abc");
    frame(&mut app, 0.4, vec![key(egui::Key::Escape)]);
    assert!(
        ctx.memory(|memory| memory.has_focus(id)),
        "the filter owns Escape until the menu reads it"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn every_dismissal_of_the_model_picker_commits_its_staged_choice() {
    let (mut app, root) = test_app("picker-dismiss");
    let meta = app.store.create("C:\\work").unwrap();
    app.index_session(meta.clone());
    app.view_session = Some(meta.id.clone());
    app.model_picker_open = true;
    app.pending_picker_model = Some(PendingPickerModel {
        provider: "test-provider".to_owned(),
        model: "test-model".to_owned(),
        effort: None,
    });
    // A covering surface (here the command palette) dismisses the picker; the staged model
    // is what the conversation keeps.
    app.open_command_palette();
    assert!(!app.model_picker_open);
    assert!(app.pending_picker_model.is_none());
    let saved = app.store.load(&meta.id).unwrap();
    assert_eq!(saved.model.as_deref(), Some("test-model"));
    assert_eq!(saved.provider.as_deref(), Some("test-provider"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn changing_conversations_applies_the_staged_model_only_to_its_owner() {
    let (mut app, root) = test_app("picker-owner");
    let first = app.store.create("C:\\work").unwrap();
    let second = app.store.create("C:\\work").unwrap();
    app.index_session(first.clone());
    app.index_session(second.clone());
    app.open_session(&first.id);
    let stage = |app: &mut App, name: &str| {
        app.model_picker_open = true;
        app.pending_picker_model = Some(PendingPickerModel {
            provider: "test-provider".into(),
            model: name.into(),
            effort: None,
        });
    };
    stage(&mut app, "first pick");
    app.open_session(&second.id);
    assert_eq!(app.store.load(&first.id).unwrap().model.as_deref(), Some("first pick"));
    assert_eq!(app.store.load(&second.id).unwrap().model, None);
    stage(&mut app, "second pick");
    app.new_conversation();
    assert_eq!(
        app.store.load(&second.id).unwrap().model.as_deref(),
        Some("second pick")
    );
    assert!(app.next_model.is_none());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn final_chinese_selection_keeps_the_rounded_end_inside_the_editor_clip() {
    let ctx = Context::default();
    fonts::install(&ctx);
    motion::set_enabled(&ctx, false);
    let rect = Rect::from_min_size(Pos2::new(40.0, 80.0), Vec2::new(280.0, 52.0));
    let font = fonts::font(14.0);
    for multiline in [true, false] {
        let id = Id::unique(("final-selection", multiline));
        let mut text = String::from("第七次尝试");
        let mut frame = |events| {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    if multiline {
                        composer_editor(
                            ui,
                            rect,
                            id,
                            "test",
                            &mut text,
                            egui::TextFormat::simple(font.clone(), Color32::WHITE),
                            rect.bottom(),
                        );
                    } else {
                        ui.put(
                            rect,
                            egui::TextEdit::singleline(&mut text)
                                .id(id)
                                .font(font.clone())
                                .desired_width(rect.width()),
                        );
                    }
                },
            );
            out.textures_delta.clear();
            out
        };
        frame(vec![]);
        for start in [3, 4] {
            ctx.memory_mut(|memory| memory.request_focus(id));
            let mut state = egui::text_edit::TextEditState::load(&ctx, id).unwrap();
            state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(start))));
            state.store(&ctx, id);
            let out = frame(vec![egui::Event::Key {
                key: egui::Key::End,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::SHIFT,
            }]);
            let end = out
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(t) => Some(t.pos.x + t.galley.rows[0].size.x),
                    _ => None,
                })
                .unwrap();
            let wash = ctx.global_style().visuals.selection.bg_fill;
            let mut bounds = Rect::NOTHING;
            for primitive in ctx.tessellate(out.shapes, out.pixels_per_point) {
                let egui::epaint::Primitive::Mesh(mesh) = primitive.primitive else {
                    continue;
                };
                for v in mesh.vertices.iter().filter(|v| v.color == wash) {
                    assert!(
                        primitive.clip_rect.expand(0.01).contains(v.pos),
                        "clipped selection vertex {:?} in {:?}, multiline={multiline}",
                        v.pos,
                        primitive.clip_rect
                    );
                    bounds.extend_with(v.pos);
                }
            }
            assert!(
                bounds.right() > end + 1.0 && bounds.right() < rect.right(),
                "selection {bounds:?} should extend beyond {end}"
            );
        }
    }
}

#[test]
fn composer_stroke_tracks_drop_preview_and_its_own_menu_without_claiming_focus() {
    let (mut app, root) = test_app("composer-preview");
    app.focus_composer = false;
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    motion::set_enabled(&ctx, false);
    let card = Rect::from_min_size(Pos2::new(80., 480.), Vec2::new(620., 120.));
    let id = Id::unique("composer-input");
    let inside = card.min + Vec2::new(36., 28.);
    let outside = card.left_top() - Vec2::splat(5.);
    let palette = app.palette;
    let frame = |app: &mut App, pos, hovered_text, secondary: Option<bool>| {
        let output = ctx.run_ui(
            egui::RawInput {
                hovered_text,
                events: std::iter::once(egui::Event::PointerMoved(pos))
                    .chain(secondary.map(|pressed| egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Secondary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    }))
                    .collect(),
                ..Default::default()
            },
            |ui| {
                let layout = app.composer_layout(&ctx, ui.max_rect(), card.width(), 0.0);
                app.draw_composer(ui, card, layout, 0.0);
            },
        );
        let color = output
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Rect(r) if r.rect == card && r.stroke.width > 0.0 => Some(r.stroke.color),
                _ => None,
            })
            .unwrap();
        output.drop_without_applying_deltas();
        color
    };
    assert_eq!(frame(&mut app, inside, false, None), palette.hair);
    assert_eq!(frame(&mut app, inside, true, None), palette.edge);
    assert!(!ctx.memory(|m| m.has_focus(id)));
    assert_eq!(frame(&mut app, outside, true, None), palette.hair);
    ctx.memory_mut(|m| m.request_focus(id));
    assert_eq!(frame(&mut app, inside, true, None), palette.edge);
    assert_eq!(frame(&mut app, outside, true, None), palette.edge);
    assert_eq!(frame(&mut app, inside, false, Some(true)), palette.edge);
    assert!(ctx.memory(|m| m.has_focus(id)), "the editor still paints its caret");
    assert_eq!(frame(&mut app, outside, false, Some(false)), palette.edge);
    assert_eq!(frame(&mut app, outside, false, None), palette.edge);
    app.dismiss_transient_menus(&ctx);
    assert!(ctx.memory(|m| m.has_focus(id)));
    app.show_context_menu(&ctx, ContextMenu::new(outside));
    assert_eq!(frame(&mut app, outside, false, None), palette.hair);
    app.dismiss_transient_menus(&ctx);
    App::release_text_focus(&ctx);
    app.open_composer_context(&ctx, inside);
    assert_eq!(frame(&mut app, outside, false, None), palette.edge);
    app.dismiss_transient_menus(&ctx);
    assert_eq!(frame(&mut app, outside, false, None), palette.hair);
    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn composer_text_drop_previews_then_focuses_and_types_at_the_release_point() {
    use egui::text::CCursor;
    use egui::text_selection::ExternalTextDrop;
    use egui::{Event, RawInput};

    for focused in [false, true] {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let id = Id::unique("composer-input");
        let rect = Rect::from_min_size(Pos2::new(40.0, 80.0), Vec2::new(280.0, 90.0));
        let mut text = String::from("A中B\nsecond line");
        let frame = |text: &mut String, input: RawInput| {
            let mut point = Pos2::ZERO;
            let mut output = ctx.run_ui(input, |ui| {
                let edit = composer_editor(
                    ui,
                    rect,
                    id,
                    "draft",
                    text,
                    egui::TextFormat::simple(FontId::new(14.0, fonts::regular()), Color32::BLACK),
                    rect.bottom(),
                )
                .inner;
                point = edit.galley.pos_from_cursor(CCursor::new(2)).center() + edit.galley_pos.to_vec2();
                if edit.response.changed() && ctx.current_pass_index() == 0 {
                    assert_eq!(edit.galley.text(), text);
                    assert_eq!(
                        edit.cursor_range.unwrap().primary.index.0,
                        text.chars().count() - "B\nsecond line".len()
                    );
                    ctx.request_discard("edits must not replay");
                }
            });
            output.textures_delta.clear();
            (point, output)
        };
        let (pos, _) = frame(&mut text, RawInput::default());
        let (_, preview) = frame(
            &mut text,
            RawInput {
                focused,
                hovered_text: true,
                events: vec![Event::PointerMoved(pos)],
                ..Default::default()
            },
        );
        assert_eq!(text, "A中B\nsecond line");
        assert!(!ctx.memory(|mem| mem.has_focus(id)));
        let caret = ctx.global_style().visuals.text_cursor.stroke.color;
        assert!(
            preview.shapes.iter().any(|shape| matches!(&shape.shape,
                egui::Shape::Rect(bar) if bar.fill == caret && bar.rect.contains(pos)
            )),
            "missing insertion preview at {pos:?}, focused={focused}"
        );
        // Current mouse position is not the insertion point, even in the same pass.
        let (_, drop) = frame(
            &mut text,
            RawInput {
                focused,
                events: vec![Event::PointerMoved(rect.center())],
                dropped_text: Some(ExternalTextDrop {
                    text: "文".into(),
                    pos,
                    source: None,
                }),
                ..Default::default()
            },
        );
        assert_eq!(text, "A中文B\nsecond line");
        assert!(ctx.memory(|mem| mem.has_focus(id)));
        assert_eq!(drop.platform_output.cursor_icon, CursorIcon::Text);
        assert_eq!(
            drop.viewport_output
                .values()
                .any(|o| o.commands.contains(&egui::ViewportCommand::Focus)),
            !focused
        );
        frame(
            &mut text,
            RawInput {
                events: vec![Event::Text("!".into())],
                ..Default::default()
            },
        );
        assert_eq!(text, "A中文!B\nsecond line");
    }
}

#[test]
fn dragging_selected_text_requests_native_transfer_but_never_exports_passwords() {
    use egui::text::CCursor;
    use egui::{Event, PointerButton};
    for password in [false, true] {
        let ctx = Context::default();
        fonts::install(&ctx);
        let id = Id::unique("source");
        let mut text = String::from("one two three");
        let mut frame = |events| {
            let mut pos = Pos2::ZERO;
            ctx.run_ui(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ui| {
                    let edit = egui::TextEdit::singleline(&mut text).password(password).id(id).show(ui);
                    pos = edit.galley.pos_from_cursor(CCursor::new(5)).center() + edit.galley_pos.to_vec2();
                },
            )
            .drop_without_applying_deltas();
            pos
        };
        frame(vec![]);
        ctx.memory_mut(|m| m.request_focus(id));
        let pos = frame(vec![]);
        frame(vec![Event::Key {
            key: egui::Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        }]);
        let range = egui::TextEdit::load_state(&ctx, id)
            .unwrap()
            .cursor
            .char_range()
            .unwrap();
        assert!(!range.is_empty());
        frame(vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                pressed: true,
                button: PointerButton::Primary,
                modifiers: egui::Modifiers::NONE,
            },
        ]);
        frame(vec![Event::PointerMoved(pos + Vec2::new(40.0, 0.0))]);
        let payload = egui::DragAndDrop::take_payload::<egui::text_selection::DraggedText>(&ctx);
        if password {
            assert!(payload.is_none());
        } else {
            let payload = payload.unwrap();
            assert_eq!(payload.text, "one two three");
            let source = payload.source.unwrap();
            assert_eq!(source.id, id);
            assert_eq!(source.range, range);
        }
        frame(vec![Event::PointerCancelled(PointerButton::Primary)]);
        assert_eq!(text, "one two three");
    }
}

#[test]
fn native_moves_only_remove_the_original_selection_in_the_same_editor() {
    use egui::text::{CCursor, CCursorRange};
    use egui::text_selection::{ExternalTextDrop, TextDragSource};
    let id = Id::unique("drop-test");
    let other = Id::unique("other");
    let range = CCursorRange::two(CCursor::new(1), CCursor::new(3));
    for (source, payload, index, expected) in [
        (id, "文B", 4, "AC文B"),
        (id, "文B", 0, "文BAC"),
        (id, "文B", 2, "A文BC"),
        (other, "文B", 4, "A文BC文B"),
        (id, "old", 4, "A文BCold"),
    ] {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        let mut text = String::from("A文BC");
        let mut pos = Pos2::ZERO;
        for drop in [false, true] {
            let input = egui::RawInput {
                events: vec![egui::Event::PointerMoved(pos)],
                dropped_text: drop.then(|| ExternalTextDrop {
                    text: payload.into(),
                    pos,
                    source: Some(TextDragSource { id: source, range }),
                }),
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                let edit = egui::TextEdit::singleline(&mut text).id(id).show(ui);
                pos = edit.galley.pos_from_cursor(CCursor::new(index)).center() + edit.galley_pos.to_vec2();
            })
            .drop_without_applying_deltas();
        }
        assert_eq!(text, expected);
    }
}

#[test]
fn composer_rejects_a_text_drop_below_its_visible_viewport() {
    let ctx = Context::default();
    fonts::install(&ctx);
    let id = Id::unique("composer-input");
    let rect = Rect::from_min_size(Pos2::new(40.0, 80.0), Vec2::new(280.0, 50.0));
    let original = "wrapped line\n".repeat(80);
    let mut text = original.clone();
    let pos = rect.center_bottom() + Vec2::new(0.0, 10.0);
    for drop in [false, true] {
        ctx.run_ui(
            egui::RawInput {
                events: vec![egui::Event::PointerMoved(pos)],
                dropped_text: drop.then(|| egui::text_selection::ExternalTextDrop {
                    text: "no".into(),
                    pos,
                    source: None,
                }),
                ..Default::default()
            },
            |ui| {
                let edit = composer_editor(
                    ui,
                    rect,
                    id,
                    "draft",
                    &mut text,
                    egui::TextFormat::simple(FontId::new(14.0, fonts::regular()), Color32::BLACK),
                    rect.bottom(),
                );
                assert!(edit.inner.response.rect.contains(pos));
                assert!(!edit.inner.response.has_focus());
            },
        )
        .drop_without_applying_deltas();
    }
    assert_eq!(text, original);
}

#[test]
fn composer_viewport_clips_long_drafts_and_follows_keyboard_caret() {
    let ctx = Context::default();
    fonts::install(&ctx);
    motion::set_enabled(&ctx, false);
    let id = Id::unique("bounded-composer-test");
    let rect = Rect::from_min_size(Pos2::new(40.0, 80.0), Vec2::new(280.0, 110.0));
    let font = FontId::new(14.0, fonts::regular());
    let mut text = (0..80)
        .map(|n| format!("{n:02} a wrapped line for the editing viewport\n"))
        .collect::<String>();
    let original = text.clone();
    let mut frame = |time: f64, draft: &str, events: Vec<egui::Event>| {
        let mut observed = None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0))),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ui| {
                let edit = composer_editor(
                    ui,
                    rect,
                    id,
                    draft,
                    &mut text,
                    egui::TextFormat::simple(font.clone(), Color32::WHITE),
                    rect.bottom(),
                );
                assert!((edit.inner.galley.job.wrap.max_width - rect.width()).abs() < 0.01);
                assert!(edit.inner_rect.bottom() <= rect.bottom() + 0.01);
                assert!(edit.content_size.y > rect.height() * 5.0);
                let cursor = edit.inner.cursor_range.map(|cursor| {
                    edit.inner
                        .galley
                        .pos_from_cursor(cursor.primary)
                        .translate(edit.inner.galley_pos.to_vec2())
                });
                observed = Some((edit.state.clamped_offset().y, cursor));
            },
        );
        for shape in &output.shapes {
            if let egui::Shape::Text(_) = &shape.shape {
                assert!(shape.clip_rect.top() >= rect.top());
                assert!(
                    shape.clip_rect.bottom() <= rect.bottom(),
                    "text clip {:?} exceeds composer rect {:?}",
                    shape.clip_rect,
                    rect
                );
            }
        }
        output.textures_delta.clear();
        observed.unwrap()
    };
    frame(0.0, "a", vec![]);
    ctx.memory_mut(|memory| memory.request_focus(id));
    let mut state = egui::text_edit::TextEditState::load(&ctx, id).unwrap();
    state
        .cursor
        .set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(0))));
    state.store(&ctx, id);
    let key = |key| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::CTRL,
    };
    frame(0.1, "a", vec![key(egui::Key::End)]);
    let (offset, caret) = frame(0.2, "a", vec![]);
    assert!(offset > 500.0, "keyboard End must scroll inside the composer: {offset}");
    assert!(caret.unwrap().center().y <= rect.bottom() + 1.0);
    let mut state = egui::text_edit::TextEditState::load(&ctx, id).unwrap();
    state
        .cursor
        .set_char_range(Some(egui::text::CCursorRange::one(egui::text::CCursor::new(0))));
    state.store(&ctx, id);
    frame(0.3, "a", vec![]);
    assert_eq!(frame(0.4, "a", vec![]).0, 0.0);
    frame(0.5, "a", vec![key(egui::Key::End)]);
    frame(0.6, "a", vec![]);
    ctx.memory_mut(|memory| memory.surrender_focus(id));
    assert_eq!(
        frame(0.7, "b", vec![]).0,
        0.0,
        "another draft must not inherit this scroll"
    );
    assert_eq!(text, original);
}

#[test]
fn composer_editor_rubber_bands_past_its_bottom_edge_with_trackpad_input() {
    let ctx = Context::default();
    fonts::install(&ctx);
    motion::set_enabled(&ctx, false);
    let id = Id::unique("bounce-composer-test");
    let rect = Rect::from_min_size(Pos2::new(40.0, 80.0), Vec2::new(280.0, 110.0));
    let font = FontId::new(14.0, fonts::regular());
    let draft = "long draft";
    let mut text = (0..80)
        .map(|n| format!("{n:02} a wrapped line for the editing viewport\n"))
        .collect::<String>();
    let frame = |time: f64, events: Vec<egui::Event>, text: &mut String| {
        let mut observed = None;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 480.0))),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ui| {
                let edit = composer_editor(
                    ui,
                    rect,
                    id,
                    draft,
                    text,
                    egui::TextFormat::simple(font.clone(), Color32::WHITE),
                    rect.bottom(),
                );
                observed = Some((
                    edit.state.unclamped_offset().y,
                    edit.state.clamped_offset().y,
                    (edit.content_size.y - edit.inner_rect.height()).max(0.0),
                ));
            },
        );
        output.textures_delta.clear();
        observed.unwrap()
    };

    let _ = frame(0.0, Vec::new(), &mut text);
    let _ = frame(0.1, vec![egui::Event::PointerMoved(rect.center())], &mut text);
    let wheel = egui::Event::MouseWheel {
        time: None,
        unit: egui::MouseWheelUnit::Point,
        delta: Vec2::new(0.0, -4000.0),
        phase: egui::TouchPhase::Move,
        source: egui::MouseWheelSource::Trackpad,
        modifiers: egui::Modifiers::NONE,
    };
    let (raw, clamped, max) = frame(0.2, vec![wheel], &mut text);
    assert!(
        raw > clamped + 0.1,
        "a trackpad push past the composer's bottom must overscroll: raw={raw} clamped={clamped} max={max}"
    );
}

#[test]
fn composer_history_borrows_twenty_thousand_payloads() {
    let global = (0..20_001)
        .map(|n| format!("message {n}: {}", "payload ".repeat(64)))
        .collect::<Vec<_>>();
    let history = sent_history_entries(&[], &global).collect::<Vec<_>>();
    assert_eq!(history.len(), global.len());
    for (entry, source) in history.iter().zip(global.iter().rev()) {
        assert_eq!(entry.as_ptr(), source.as_ptr());
    }
}

#[test]
fn composer_placeholder_measures_every_wrapped_row_before_the_button_bar() {
    let ctx = Context::default();
    fonts::install(&ctx);
    let mut output = ctx.run_ui(egui::RawInput::default(), |_| {
        for language in [Language::English, Language::Chinese] {
            let text = t(
                language,
                "Send a message or create a task, / for commands, @ for files or conversations",
                "发消息或创建任务，/ 调用指令，@ 文件或对话",
            );
            for size in [14.0, 18.0] {
                let line_h = size * BODY_LINE;
                let narrow =
                    side_chat::placeholder_galley(&ctx, text, Color32::WHITE, FontChoice::System, size, 200.0, line_h);
                let wide =
                    side_chat::placeholder_galley(&ctx, text, Color32::WHITE, FontChoice::System, size, 720.0, line_h);
                assert!(narrow.rows.len() > 1);
                assert!(narrow.size().y > line_h);
                assert!(narrow.size().y >= wide.size().y);
                for row in &narrow.rows {
                    assert!(row.pos.y + row.size.y <= narrow.size().y + 0.01);
                }
            }
        }
    });
    output.textures_delta.clear();
}

#[test]
fn composer_uses_one_continuous_blurred_shadow() {
    let rect = Rect::from_min_size(Pos2::new(30.0, 40.0), Vec2::new(400.0, 120.0));
    let quiet = composer_shadow(rect, 0.0);
    let mid = composer_shadow(rect, 0.5);
    let focused = composer_shadow(rect, 1.0);
    assert_eq!(quiet.rect, focused.rect);
    assert_eq!(quiet.rect, rect.translate(Vec2::new(0.0, 3.0)));
    assert!(quiet.blur_width < mid.blur_width && mid.blur_width < focused.blur_width);
    assert!(quiet.fill.a() < mid.fill.a() && mid.fill.a() < focused.fill.a());
}

#[test]
fn text_only_image_fallback_is_acknowledged_as_a_single_user_row() {
    let mut ready = SendPrepared::default();
    ready.image_names.push("0001.png".into());
    ready.image_fallback.push("\"C:/images/0001.png\"".into());
    let text = ready.direct_text("inspect".into());
    assert_eq!(text, "inspect\n\n\"C:/images/0001.png\"");
    let mut optimistic = vec![ConvItem::User {
        text: text.clone(),
        images: ready.image_names,
        audio: ready.audio_names,
        queued: false,
        ts: 1.0,
        user_index: 0,
    }];
    let mut items = Arc::new(optimistic.clone());
    let mut rows = 0;
    apply_history_delta(
        &mut items,
        &mut rows,
        &mut optimistic,
        history_batch(true, 0, 1, vec![optimistic_user(&text, 1.1, 0)]),
    );
    assert!(optimistic.is_empty());
    assert_eq!(items.len(), 1);
}

#[test]
fn incremental_cold_load_preserves_optimistic_user_then_acknowledges_exactly_once() {
    let mut items = Arc::new(vec![optimistic_user("repeat", 100.0, 0)]);
    let mut optimistic = items.as_ref().clone();
    let mut rows = 0;
    // An identical historical user is not acknowledgement of a newly sent user.
    apply_history_delta(
        &mut items,
        &mut rows,
        &mut optimistic,
        history_batch(
            true,
            0,
            1,
            vec![optimistic_user("repeat", 1.0, 0), history_note("old answer")],
        ),
    );
    assert_eq!(items.len(), 3);
    assert_eq!(optimistic.len(), 1);
    assert!(matches!(&items[2], ConvItem::User { user_index: 1, .. }));
    apply_history_delta(
        &mut items,
        &mut rows,
        &mut optimistic,
        history_batch(false, 2, 2, vec![optimistic_user("repeat", 100.5, 1)]),
    );
    assert!(optimistic.is_empty());
    assert_eq!(rows, 3);
    assert_eq!(
        items.len(),
        3,
        "journal replaces, rather than duplicates, optimistic row"
    );
    // Sending while a cached snapshot is revalidated works the same way with reset batches.
    optimistic.push(optimistic_user("second", 200.0, 2));
    Arc::make_mut(&mut items).push(optimistic[0].clone());
    apply_history_delta(
        &mut items,
        &mut rows,
        &mut optimistic,
        history_batch(
            true,
            0,
            3,
            vec![
                optimistic_user("repeat", 1.0, 0),
                optimistic_user("repeat", 100.5, 1),
                optimistic_user("second", 200.5, 2),
            ],
        ),
    );
    assert_eq!(items.len(), 3);
    assert!(optimistic.is_empty());
}

#[test]
fn incremental_loader_coalesces_refreshes_and_discards_switch_and_rewind_completions() {
    let mut state = HistoryLoading {
        session: Some("a".into()),
        dirty: true,
        ..Default::default()
    };
    let (generation_a, cursor_a) = state.begin().unwrap();
    for _ in 0..1000 {
        state.dirty = true;
        assert!(state.begin().is_none(), "only one in-flight job even under tool bursts");
    }
    state.session = Some("b".into());
    state.generation += 1;
    assert!(
        state
            .complete(HistoryLoaded {
                generation: generation_a,
                cursor: cursor_a,
                result: Ok(history_batch(true, 0, 0, vec![history_note("stale a")]))
            })
            .is_none()
    );
    assert!(state.cursor.is_none(), "stale a cursor must not become b cursor");
    let (generation_b, cursor_b) = state.begin().unwrap();
    assert!(!state.dirty);
    // Rewinding and immediately retrying also invalidates an in-flight result.
    state.generation += 1;
    state.dirty = true;
    assert!(
        state
            .complete(HistoryLoaded {
                generation: generation_b,
                cursor: cursor_b,
                result: Ok(history_batch(true, 0, 0, vec![history_note("before rewind")]))
            })
            .is_none()
    );
    let (generation, cursor) = state.begin().unwrap();
    assert!(
        state
            .complete(HistoryLoaded {
                generation,
                cursor,
                result: Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "locked"))
            })
            .unwrap()
            .is_err(),
        "I/O failure is returned without publishing any rows"
    );
    assert!(!state.busy);
    assert!(state.begin().is_none(), "no retry spin after permanent error");
    state.dirty = true;
    let (generation, cursor) = state.begin().unwrap();
    state.dirty = true;
    assert!(
        state
            .complete(HistoryLoaded {
                generation,
                cursor,
                result: Ok(history_batch(true, 0, 0, vec![history_note("current")]))
            })
            .is_some()
    );
    assert!(
        state.begin().is_some(),
        "exactly one coalesced follow-up after completion"
    );
}

#[test]
fn incremental_spawn_failure_keeps_optimistic_rows_and_next_job_resets() {
    let mut state = HistoryLoading {
        session: Some("a".into()),
        dirty: true,
        ..Default::default()
    };
    let (_, cursor) = state.begin().unwrap();
    drop(cursor); // failed spawn drops closure/cursor without publishing a batch
    state.busy = false;
    state.dirty = true;
    let (_, fresh) = state.begin().unwrap();
    assert_eq!(fresh.source_len(), 0);
    let mut items = Arc::new(vec![history_note("cached"), optimistic_user("pending", 100.0, 1)]);
    let mut rows = 1;
    let mut pending = vec![items[1].clone()];
    apply_history_delta(
        &mut items,
        &mut rows,
        &mut pending,
        history_batch(true, 0, 1, vec![optimistic_user("persisted", 1.0, 0)]),
    );
    assert_eq!(items.len(), 2);
    assert_eq!(pending.len(), 1);
    assert!(matches!(&items[1], ConvItem::User { user_index: 1, .. }));
}

#[test]
fn incremental_apply_invalidates_find_and_timeline_without_cloning_20k_payloads() {
    let mut items = Arc::new(
        (0..20_001)
            .map(|_| history_note("retained payload"))
            .collect::<Vec<_>>(),
    );
    let address = match &items[0] {
        ConvItem::Note { text, .. } => text.as_ptr(),
        _ => unreachable!(),
    };
    let mut source = Arc::downgrade(&items);
    let mut timeline = TimelineCache::default();
    timeline.prepare(&items);
    let mut find = find::State {
        query: "needle".into(),
        include_work: true,
        ..find::State::default()
    };
    let mut rows = items.len();
    apply_history_delta(
        &mut items,
        &mut rows,
        &mut Vec::new(),
        history_batch(false, 20_001, 0, vec![history_note("needle")]),
    );
    assert!(source.upgrade().is_none());
    assert!(timeline.source.upgrade().is_none());
    let mut frames = 1;
    while refresh_find_snapshot(&mut find, &mut source, &items) {
        assert_eq!(find.hit(), None);
        frames += 1;
    }
    assert_eq!(frames, items.len().div_ceil(FIND_ROWS_PER_FRAME));
    assert_eq!(find.hit(), Some((20_001, 0)));
    assert_eq!(
        address,
        match &items[0] {
            ConvItem::Note { text, .. } => text.as_ptr(),
            _ => unreachable!(),
        }
    );
}

#[test]
fn history_cache_transfers_shared_rows_once_for_background_validation() {
    let mut cache = ConversationCache::default();
    let items = Arc::new(vec![history_note("retained")]);
    cache.insert("session", 100, Arc::clone(&items));
    let hit = cache.remove("session").unwrap();
    assert!(Arc::ptr_eq(&items, &hit.items), "switches must not deep-copy history");
    assert_eq!(hit.bytes, 100);
    assert!(
        cache.remove("session").is_none(),
        "active history is not retained twice"
    );
}

#[test]
fn history_cache_keeps_recent_switches_within_count_and_source_byte_budgets() {
    let mut cache = ConversationCache::default();
    for index in 0..CONVERSATION_CACHE_ENTRIES {
        cache.insert(&index.to_string(), 1, Arc::default());
    }
    let hit = cache.remove("0").unwrap();
    cache.insert("0", hit.bytes, hit.items);
    cache.insert("new", 1, Arc::default());
    assert!(cache.entries.iter().any(|entry| entry.id == "0"));
    assert!(!cache.entries.iter().any(|entry| entry.id == "1"));
    assert_eq!(cache.entries.len(), CONVERSATION_CACHE_ENTRIES);
    let large = CONVERSATION_CACHE_BYTES / 2 + 1;
    cache.insert("large-a", large, Arc::default());
    cache.insert("large-b", large, Arc::default());
    assert_eq!(cache.entries.len(), 1);
    assert_eq!(cache.entries[0].id, "large-b");
    cache.insert("large-b", CONVERSATION_CACHE_BYTES + 1, Arc::default());
    assert!(
        cache.entries.is_empty(),
        "oversized journals may be viewed, not retained"
    );
}

#[test]
fn optimistic_append_moves_the_vec_without_cloning_its_history() {
    let mut cache = ConversationCache::default();
    let mut items = Arc::new(vec![history_note("large payload")]);
    let text_address = match &items[0] {
        ConvItem::Note { text, .. } => text.as_ptr(),
        _ => unreachable!(),
    };
    cache.insert("session", 100, Arc::clone(&items));
    let mut timeline = TimelineCache::default();
    timeline.prepare(&items);
    cache.remove("session");
    Arc::make_mut(&mut items).push(history_note("new"));
    let after = match &items[0] {
        ConvItem::Note { text, .. } => text.as_ptr(),
        _ => unreachable!(),
    };
    assert_eq!(
        after, text_address,
        "only the Vec owner may move; payloads must not clone"
    );
    assert!(
        timeline.source.upgrade().is_none(),
        "make_mut disassociates the old weak identity"
    );
    timeline.prepare(&items);
    assert!(timeline.source.upgrade().is_some());
}

#[test]
fn twenty_thousand_turn_timeline_is_cached_and_pixel_bounded() {
    let mut source = Vec::new();
    for user_index in 0..20_000 {
        source.push(ConvItem::User {
            text: String::new(),
            images: Vec::new(),
            audio: Vec::new(),
            queued: false,
            ts: 0.0,
            user_index,
        });
        source.push(ConvItem::Assistant {
            text: String::new(),
            ts: 0.0,
            final_reply: true,
            decode_tps: None,
        });
    }
    let mut items = Arc::new(source);
    let mut cache = TimelineCache::default();
    let ticks = cache.prepare(&items);
    assert_eq!(ticks.len(), 40_000);
    assert_eq!(ticks.first().unwrap().index, 0);
    assert_eq!(ticks.first().unwrap().ordinal, 1);
    assert_eq!(ticks.last().unwrap().index, 39_999);
    assert_eq!(ticks.last().unwrap().ordinal, 20_000, "the last final output is #20000");
    assert!(ticks.windows(2).all(|pair| pair[0].index < pair[1].index));
    let tick_allocation = ticks.as_ptr();
    assert_eq!(cache.prepare(&items).as_ptr(), tick_allocation);
    Arc::make_mut(&mut items).push(ConvItem::User {
        text: String::new(),
        images: Vec::new(),
        audio: Vec::new(),
        queued: false,
        ts: 0.0,
        user_index: 20_000,
    });
    let last = cache.prepare(&items).last().unwrap();
    assert_eq!(last.index, 40_000);
    assert_eq!(last.ordinal, 20_001, "user messages have their own one-based ordinal");
    let viewport = Rect::from_min_size(Pos2::ZERO, Vec2::splat(2000.0));
    assert!(timeline::viewport(viewport, viewport.bottom(), items.len()).height() < 300.0);
    let empty = Arc::default();
    assert!(cache.prepare(&empty).is_empty());
}

#[test]
fn menubar_cache_refreshes_badges_in_place_and_reuses_titles() {
    let projects = vec![Project {
        name: "Project".into(),
        path: "C:/work".into(),
    }];
    let mut sessions = vec![
        SessionMeta {
            id: "older".into(),
            title: "Older".into(),
            updated: 1.0,
            ..SessionMeta::default()
        },
        SessionMeta {
            id: "newer".into(),
            title: "Newer".into(),
            updated: 2.0,
            ..SessionMeta::default()
        },
        SessionMeta {
            id: "project".into(),
            cwd: "C:/work".into(),
            ..SessionMeta::default()
        },
        SessionMeta {
            id: "pinned".into(),
            pinned: true,
            ..SessionMeta::default()
        },
    ];
    let mut rows = MenubarRows::default();
    rows.prepare(&sessions, &projects, false);
    assert_eq!(rows.loose[0].id, "newer");
    assert_eq!(rows.project_rows[0][0].id, "project");
    assert_eq!(rows.pinned[0].id, "pinned");
    let title = rows.loose[1].title.as_ptr();
    rows.status.insert(
        "older".into(),
        RowStatus {
            busy: true,
            failed: true,
            ..RowStatus::default()
        },
    );
    rows.prepare(&sessions, &projects, true);
    assert_eq!(rows.loose[1].id, "older");
    assert_eq!(
        rows.loose[1].title.as_ptr(),
        title,
        "badges must not rebuild title copies"
    );
    assert!(rows.loose[1].failed && rows.loose[1].busy && !rows.loose[0].busy);
    sessions[0].title = "Renamed".into();
    rows.update_one(&sessions[0]);
    rows.status.clear();
    rows.prepare(&sessions, &projects, true);
    assert_eq!(rows.loose[1].title, "Renamed");
    assert!(!rows.loose[1].busy, "a quiet frame clears the badge");
    rows.prepare(&sessions, &[], false);
    assert!(rows.project_rows.is_empty());
    assert_eq!(rows.loose.len(), 3);
}

use crate::test_support::text_body;

#[test]
fn activity_packs_only_visible_badges_against_the_shortcut_edge() {
    let (mut app, root) = test_app("activity-layout");
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    motion::set_enabled(&ctx, false);
    app.cfg.language = Language::English;
    let area = Rect::from_min_size(Pos2::ZERO, Vec2::new(264.0, 520.0));
    let palette = app.palette;
    let mut draw = |running: usize, review: usize| {
        app.sessions.clear();
        app.workers.clear();
        app.unread.clear();
        for index in 0..running + review {
            let id = format!("test-{index}");
            if index < running {
                app.workers.insert(
                    id.clone(),
                    WorkerHandle {
                        cancel: CancelToken::new(),
                        steer: Weak::new(),
                        trim_requests: Default::default(),
                        model_updates: Arc::new(Mutex::new(None)),
                        unconfirmed: None,
                    },
                );
            } else {
                app.unread.insert(id.clone());
            }
            app.sessions.push(SessionMeta {
                id,
                ..Default::default()
            });
        }
        app.invalidate_session_index();
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(area),
                ..Default::default()
            },
            |ui| app.draw_menubar_layer(ui, menubar_docked_layer(), area, 1.0, true),
        );
        output.textures_delta.clear();
        let row = ctx.read_response(Id::unique("menubar-activity")).unwrap().rect;
        let mut labels = Vec::new();
        let mut dots = Vec::new();
        let mut edge = None;
        for clipped in &output.shapes {
            match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text() == "Ctrl+K" => edge = Some(t.pos.x + t.galley.size().x),
                egui::Shape::Text(t) if row.contains(t.pos) && t.galley.text() != "Activity" => {
                    let ink = widgets::ink_bounds(&t.galley).translate(t.pos.to_vec2());
                    assert!((ink.center().y - row.center().y).abs() < 0.01);
                    assert_ne!(t.galley.text(), "0", "an outgoing badge must fade its last value");
                    labels.push((t.galley.text().to_owned(), t.pos.x, t.pos.x + t.galley.size().x));
                }
                egui::Shape::Circle(c) if row.contains(c.center) => {
                    assert_eq!(c.center.y, row.center().y);
                    dots.push((
                        c.fill,
                        (c.center.x - c.radius).max(clipped.clip_rect.left()),
                        c.center.x + c.radius,
                    ));
                }
                _ => {}
            }
        }
        (edge.unwrap(), labels, dots)
    };
    for dpi in [1.0, 1.25, 1.5, 2.0] {
        ctx.set_pixels_per_point(dpi);
        for (running, review) in [(0, 0), (1, 0), (0, 7), (9, 12), (100, 101)] {
            let (mut edge, labels, dots) = draw(running, review);
            let badges: Vec<_> = [(review, palette.ok), (running, palette.violet)]
                .into_iter()
                .filter(|b| b.0 != 0)
                .collect();
            assert_eq!(labels.len(), badges.len());
            assert_eq!(dots.len(), badges.len());
            for ((count, color), ((text, left, right), (fill, dot_left, dot_right))) in
                badges.into_iter().zip(labels.into_iter().zip(dots))
            {
                assert_eq!(text, if count > 99 { "99+".into() } else { count.to_string() });
                assert_eq!(fill, color);
                assert!(
                    (right - edge).abs() < 0.01,
                    "{dpi}x: {text} at {right}, expected {edge}"
                );
                assert!((left - dot_right - 4.0).abs() < 0.01);
                edge = dot_left - 10.0;
            }
        }
    }
    motion::set_enabled(&ctx, true);
    draw(1, 9);
    let (_, labels, _) = draw(1, 12);
    assert!(labels.iter().any(|l| l.0 == "9"));
    for _ in 0..16 {
        draw(1, 12);
    }
    let (edge, both, _) = draw(1, 12);
    let (_, fading, _) = draw(1, 0);
    assert!(fading.iter().any(|l| l.0 == "12"));
    assert!(both[1].2 < fading[1].2 && fading[1].2 < edge);
    for _ in 0..16 {
        draw(1, 0);
    }
    let (_, alone, _) = draw(1, 0);
    assert_eq!(alone.len(), 1);
    assert!((alone[0].2 - edge).abs() < 0.01);
    for review in [99, 0] {
        for _ in 0..12 {
            let (_, labels, dots) = draw(if review == 0 { 0 } else { 1 }, review);
            if dots.len() == 2 {
                assert!(
                    labels.last().unwrap().2 <= dots[0].1,
                    "adjacent badges must not overlap"
                );
            }
        }
    }
    assert!(draw(0, 0).1.is_empty());
    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn menubar_navigation_optical_axes() {
    let (mut app, root) = test_app("menubar-navigation");
    for language in [Language::English, Language::Chinese] {
        app.cfg.language = language;
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25] {
            let ctx = Context::default();
            barehand_ui::install(&ctx, false);
            fonts::install(&ctx);
            motion::set_enabled(&ctx, false);
            ctx.set_pixels_per_point(scale);
            app.icons = IconCache::default();
            let area = Rect::from_min_size(Pos2::ZERO, Vec2::new(264., 680.));
            let mut draw = |pointer| {
                ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(area),
                        events: vec![egui::Event::PointerMoved(pointer)],
                        ..Default::default()
                    },
                    |ui| app.draw_menubar_layer(ui, menubar_docked_layer(), area, 1.0, true),
                )
            };
            let frame = draw(Pos2::ZERO);
            let atlas = ctx.fonts(|f| f.image());
            let mut reference = None;
            let mut last_bottom = None;
            let mut label_column = None;
            for (id, gap) in [("menubar-new", 0.0), ("menubar-search", 3.0), ("menubar-activity", 1.0)] {
                let row = ctx.read_response(Id::unique(id)).unwrap().rect;
                if let Some(bottom) = last_bottom {
                    assert!(f32::abs((row.top() - bottom - gap) * scale) <= 0.51);
                }
                last_bottom = Some(row.bottom());
                let icon = frame
                    .shapes
                    .iter()
                    .find_map(|s| match &s.shape {
                        egui::Shape::Mesh(mesh) if row.contains(mesh.calc_bounds().center()) => {
                            Some(crate::test_support::icon_ink(mesh, &frame, scale))
                        }
                        _ => None,
                    })
                    .unwrap();
                let axis = row.center().y * scale;
                let mut left = f32::INFINITY;
                for shape in &frame.shapes {
                    if let egui::Shape::Text(t) = &shape.shape
                        && row.contains(t.pos)
                    {
                        let ink = crate::test_support::text_body(t, &atlas, scale);
                        assert!(
                            (ink.center().y - axis).abs() <= 0.51,
                            "{scale}x {id} {} {ink:?} vs {axis}",
                            t.galley.text()
                        );
                        left = left.min(t.pos.x * scale);
                    }
                }
                // The diagonal A overhangs the optical column by one point.
                if id == "menubar-activity" && language == Language::English {
                    left += scale;
                }
                assert!(left - icon.right() >= 12.0 * scale - 0.01);
                let column = *label_column.get_or_insert(left);
                assert!((left - column).abs() <= 0.51, "{scale}x {id}: {left} vs {column}");
                assert!((icon.center().y - axis).abs() < 0.01);
                let metrics = [
                    row.left() * scale,
                    row.width() * scale,
                    row.height() * scale,
                    icon.center().x,
                ];
                let first = *reference.get_or_insert(metrics);
                assert!(
                    metrics.iter().zip(first).all(|(a, b)| (a - b).abs() < 0.01),
                    "{id}: {metrics:?} vs {first:?}"
                );
                let surface = |frame: &egui::FullOutput| {
                    frame
                        .shapes
                        .iter()
                        .find_map(|shape| match &shape.shape {
                            egui::Shape::Rect(r) if r.rect == row => {
                                assert_eq!(
                                    r.corner_radius,
                                    egui::CornerRadius::same(barehand_ui::theme::ROW_RADIUS as u8)
                                );
                                Some(r.fill)
                            }
                            _ => None,
                        })
                        .unwrap_or(Color32::TRANSPARENT)
                };
                let idle = surface(&frame);
                assert_eq!(idle.a() > 0, id == "menubar-new");
                let hovered = draw(row.center());
                assert_ne!(idle, surface(&hovered), "{id} hover");
                hovered.drop_without_applying_deltas();
            }
            frame.drop_without_applying_deltas();
        }
    }
    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn menubar_session_hover_reuses_the_age_slot() {
    let (mut app, root) = test_app("menubar-axes");
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    motion::set_enabled(&ctx, false);
    app.cfg.language = Language::English;
    app.sessions.push(SessionMeta {
        id: "slot".into(),
        title: "A long session title that needs truncation in this menubar".into(),
        updated: now_unix() - 125.0,
        ..Default::default()
    });
    app.sessions.push(SessionMeta {
        id: "selected".into(),
        title: "Barehand GPT #7".into(),
        updated: now_unix() - 8.0 * 86_400.0,
        ..Default::default()
    });
    app.view_session = Some("Barehand GPT 第七次尝试".into());
    app.view_new = false;
    let examples = [
        ("Barehand GPT 第七次尝试", 1.25 / 24.0),
        ("第七次尝试 GPT", 0.1),
        ("中文标题", 0.2),
        ("冬季用电安全四大要点", 8.2),
        ("即时消息 · now", 0.0),
        ("South Korea Capital Question", 1.2),
        ("Capitals of Korea", 1.5),
        ("Capital of France is Paris", 8.5),
    ];
    app.cfg.menubar_limits.conversations = 10;
    for (title, days) in examples {
        app.sessions.push(SessionMeta {
            id: title.into(),
            title: title.into(),
            updated: now_unix() - days * 86_400.0,
            ..Default::default()
        });
    }
    app.invalidate_session_index();
    let area = Rect::from_min_size(Pos2::ZERO, Vec2::new(264.0, 1300.0));
    let mut draw = |pointer| {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(area),
                events: vec![egui::Event::PointerMoved(pointer)],
                ..Default::default()
            },
            |ui| app.draw_menubar_layer(ui, menubar_docked_layer(), area, 1.0, true),
        );
        output.textures_delta.clear();
        output
    };
    let text = |frame: &egui::FullOutput, label: &str| {
        frame.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Text(t) if t.galley.text().starts_with(label) => {
                Some(widgets::ink_bounds(&t.galley).translate(t.pos.to_vec2()))
            }
            _ => None,
        })
    };
    for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
        ctx.set_pixels_per_point(scale);
        draw(Pos2::ZERO); // Install the new DPI before querying the previous pass's hit targets.
        let frame = draw(Pos2::ZERO);
        let atlas = ctx.fonts(|fonts| fonts.image());
        for id in ["slot", "selected"].into_iter().chain(examples.map(|(title, _)| title)) {
            let row_id = menubar_session_row_id(id);
            let row = ctx.read_response(row_id).unwrap().rect;
            let button = ctx.read_response(row_id.with("more")).unwrap().rect;
            let axis = (row.center().y * scale).round();
            let texts = |shape: &egui::epaint::ClippedShape| match &shape.shape {
                egui::Shape::Text(t) if row.contains(t.pos) => Some((t.pos, text_body(t, &atlas, scale).center().y)),
                _ => None,
            };
            let mut idle = frame.shapes.iter().filter_map(texts);
            let title = idle.next().unwrap();
            let age = idle.next().unwrap();
            assert!(title.0.x < age.0.x && idle.next().is_none());
            for delta in [title.1 - age.1, title.1 - axis, age.1 - axis] {
                assert!(
                    delta.abs() <= 0.501,
                    "{id} at {scale}x: title={}, time={}, axis={axis}",
                    title.1,
                    age.1
                );
            }
            let hovered = draw(button.center());
            let surface = |frame: &egui::FullOutput| {
                frame.shapes.iter().find_map(|shape| match &shape.shape {
                    egui::Shape::Rect(r)
                        if r.rect == row.shrink2(Vec2::new(0.0, 1.0)) && r.fill != Color32::TRANSPARENT =>
                    {
                        Some(r.corner_radius)
                    }
                    _ => None,
                })
            };
            let radius = Some(egui::CornerRadius::from(barehand_ui::theme::ROW_RADIUS));
            assert_eq!(surface(&hovered), radius, "hover {id} at {scale}x");
            if id == examples[0].0 {
                assert_eq!(surface(&frame), radius, "selected at {scale}x");
            }
            assert!(hovered.shapes.iter().filter_map(texts).eq([title]));
            assert!(hovered.shapes.iter().any(|shape| matches!(&shape.shape,
                egui::Shape::Mesh(m) if m.calc_bounds().center() == button.center()
                    && (m.calc_bounds().center().y * scale - axis).abs() < 0.001)));
            assert_eq!(ctx.read_response(row_id.with("more")).unwrap().rect, button);
        }
    }
    let row = menubar_session_row_id("slot");
    let slot = ctx.read_response(row.with("more")).unwrap().rect;
    let menu_center = |frame: &egui::FullOutput| {
        frame.shapes.iter().find_map(|shape| match &shape.shape {
            egui::Shape::Mesh(mesh) => Some(mesh.calc_bounds().center()).filter(|p| slot.contains(*p)),
            _ => None,
        })
    };
    let idle = draw(Pos2::ZERO);
    let age = text(&idle, "2m").unwrap();
    assert!(slot.intersects(age));
    assert!(menu_center(&idle).is_none());
    let title = text(&idle, "A long session").unwrap();
    for pointer in [ctx.read_response(row).unwrap().rect.center(), slot.center()] {
        let hover = draw(pointer);
        assert!(text(&hover, "2m").is_none());
        assert_eq!(menu_center(&hover), Some(slot.center()));
        assert_eq!(text(&hover, "A long session"), Some(title));
    }
    let away = draw(Pos2::ZERO);
    assert!(text(&away, "2m").is_some() && menu_center(&away).is_none());

    motion::set_enabled(&ctx, true);
    for _ in 0..16 {
        draw(Pos2::ZERO);
    }
    let sample = |frame: &egui::FullOutput| {
        let rise = age.center().y - text(frame, "2m").unwrap().center().y;
        let remaining = menu_center(frame).unwrap().y - slot.center().y;
        assert!(rise > 0.0 && remaining > 0.0);
        assert!((rise + remaining - motion::RISE_FROM).abs() < 0.001);
        assert_eq!(text(frame, "A long session"), Some(title));
        assert_eq!(ctx.read_response(row.with("more")).unwrap().rect, slot);
        rise
    };
    let entering = sample(&draw(slot.center()));
    let expected = motion::RISE_FROM * motion::ease(ctx.input(|i| i.stable_dt) / motion::SLIDE_SECONDS);
    assert!((entering - expected).abs() < 0.001);
    let leaving = sample(&draw(Pos2::ZERO));
    assert!(leaving < entering);
    assert!(sample(&draw(slot.center())) > leaving);
    for _ in 0..10 {
        draw(slot.center());
    }
    let settled = draw(slot.center());
    assert_eq!(menu_center(&settled), Some(slot.center()));
    assert!(text(&settled, "2m").is_none());
    sample(&draw(Pos2::ZERO));
    motion::set_enabled(&ctx, false);
    let reduced = draw(Pos2::ZERO);
    assert_eq!(text(&reduced, "2m"), Some(age));
    assert!(menu_center(&reduced).is_none());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn menubar_drags_move_only_siblings_and_leave_history_ranked() {
    use egui::{Event, Modifiers, PointerButton};
    let (mut app, root) = test_app("menubar-reorder");
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    motion::set_enabled(&ctx, false);
    for name in ["One", "Two"] {
        app.cfg.projects.push(Project {
            name: name.into(),
            path: format!(r"C:\{name}"),
        });
    }
    app.folded_projects.insert(r"C:\Two".into());
    for (i, id) in ["a", "b", "c", "d", "e", "f", "g"].into_iter().enumerate() {
        app.sessions.push(SessionMeta {
            id: id.into(),
            title: id.into(),
            updated: 100.0 - i as f64,
            cwd: if i < 5 { r"C:\Loose" } else { r"C:\One" }.into(),
            pinned: i < 2,
            ..Default::default()
        });
    }
    app.invalidate_session_index();
    let area = Rect::from_min_size(Pos2::ZERO, Vec2::new(300.0, 800.0));
    let frame = |app: &mut App, events| {
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(area),
                events,
                ..Default::default()
            },
            |ui| {
                app.draw_menubar_layer(ui, menubar_docked_layer(), area, 1.0, true);
            },
        )
        .drop_without_applying_deltas();
    };
    let center = |id| ctx.read_response(id).expect("visible sibling").rect.center();
    let drag = |app: &mut App, source, target, cancel| {
        frame(app, vec![]);
        let (a, b) = (center(source), center(target));
        let button = |pos, pressed| Event::PointerButton {
            pos,
            pressed,
            button: PointerButton::Primary,
            modifiers: Modifiers::NONE,
        };
        frame(app, vec![Event::PointerMoved(a), button(a, true)]);
        frame(app, vec![Event::PointerMoved(b)]);
        assert!(app.menubar_drag.is_some(), "expected drag from {a:?} to {b:?}");
        if cancel {
            frame(
                app,
                vec![Event::Key {
                    key: egui::Key::Escape,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }],
            );
        }
        frame(app, vec![button(b, false)]);
        frame(app, vec![]);
        if !cancel && !motion::enabled(&ctx) {
            assert_eq!(center(source).y < center(target).y, b.y < a.y);
        }
    };
    let row = menubar_session_row_id;
    drag(&mut app, row("a"), row("b"), true);
    assert!(app.ui_state.menubar_order.is_empty());
    drag(&mut app, row("a"), row("b"), false);
    drag(&mut app, row("e"), row("c"), false);
    drag(&mut app, row("f"), row("g"), false);
    drag(
        &mut app,
        menubar_project_head_id(r"C:\One"),
        menubar_project_head_id(r"C:\Two"),
        false,
    );
    assert_eq!(app.cfg.projects[0].name, "Two");
    assert_eq!(app.folded_projects.len(), 1);
    assert_eq!(app.ui_state.menubar_order["pinned"], ["b", "a"]);
    assert_eq!(app.ui_state.menubar_order["conversations"], ["e", "c", "d"]);
    assert_eq!(app.ui_state.menubar_order[r"C:\One"], ["g", "f"]);
    assert_eq!(app.menubar_rows.loose[0].id, "c");
    assert!(app.view_session.is_none());
    motion::set_enabled(&ctx, true);
    drag(&mut app, row("e"), row("d"), false);
    for _ in 0..24 {
        frame(&mut app, vec![]);
    }
    assert!(app.menubar_drag.is_none());
    assert!(center(row("e")).y > center(row("d")).y);
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn menubar_history_focus_and_view_all_session_activation() {
    use egui::{Event, Key, Modifiers};
    let (mut app, root) = test_app("menubar-history-focus");
    let path = root.to_string_lossy().into_owned();
    app.cfg.projects.push(Project {
        name: "Demo".into(),
        path: path.clone(),
    });
    app.cfg.menubar_limits.sessions = 1;
    let active = app.store.create(&path).unwrap();
    let other = app.store.create(&path).unwrap();
    app.index_session(active.clone());
    app.index_session(other.clone());
    app.open_session(&active.id);
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    motion::set_enabled(&ctx, false);
    let area = Rect::from_min_size(Pos2::ZERO, Vec2::new(300.0, 800.0));
    let frame = |app: &mut App, events| {
        let input = egui::RawInput {
            screen_rect: Some(area),
            events,
            ..Default::default()
        };
        ctx.run_ui(input, |ui| {
            app.draw_menubar_layer(ui, menubar_docked_layer(), area, 1.0, true)
        })
        .drop_without_applying_deltas();
    };
    let activate = |app: &mut App, id, key: Option<Key>| {
        let row = ctx.read_response(id).expect("visible history control");
        let events = if let Some(key) = key {
            if key != Key::Escape {
                row.request_focus();
            }
            vec![Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }]
        } else {
            click_at(row.rect.center())
        };
        frame(app, events);
        assert!(app.menubar_history.has_pending());
        frame(app, vec![]);
        ctx.memory(|memory| memory.focused())
    };
    let all = menubar_view_all_id(PageKind::Sessions, Some(&path));
    let back = menubar_history::history_back_id;
    frame(&mut app, vec![]);
    assert_eq!(activate(&mut app, all, None), None);
    assert_eq!(activate(&mut app, back(0), None), None);
    assert_eq!(activate(&mut app, all, Some(Key::Enter)), Some(back(1)));
    assert_eq!(activate(&mut app, back(1), None), None);
    assert_eq!(activate(&mut app, all, None), None);
    assert_eq!(activate(&mut app, back(2), Some(Key::Escape)), Some(all));
    assert_eq!(activate(&mut app, all, Some(Key::Space)), Some(back(3)));
    assert_eq!(activate(&mut app, back(3), Some(Key::Enter)), Some(all));

    // Exercise the actual View all sessions row, not just open_session directly.
    assert_eq!(activate(&mut app, all, None), None);
    let click_session = |app: &mut App, id: &str| {
        let row = ctx.read_response(menubar_session_row_id(id)).unwrap();
        frame(app, click_at(row.rect.center()));
        frame(app, vec![]);
    };
    app.mark_sessions_unread(vec![active.id.clone()]);
    app.composer = "Draft · 保留".into();
    app.conversation_scroll_to_bottom = false;
    app.conversation_scroll_override = Some(87.5);
    app.conversation_ui.open_rise = false;
    app.focus_composer = false;
    let revision = app.view_items_revision;
    let items = Arc::clone(&app.view_items);
    click_session(&mut app, &active.id);
    assert!(app.focus_composer && !app.manual_unread.contains(&active.id));
    assert!(Arc::ptr_eq(&app.view_items, &items));
    assert_eq!(app.view_items_revision, revision);
    assert!(!app.conversation_ui.open_rise && !app.conversation_scroll_to_bottom);
    assert_eq!(app.conversation_scroll_override, Some(87.5));
    assert_eq!(app.composer, "Draft · 保留");
    click_session(&mut app, &other.id);
    assert_eq!(app.view_session.as_ref(), Some(&other.id));
    assert_ne!(app.view_items_revision, revision);
    click_session(&mut app, &active.id);
    assert_eq!(app.composer, "Draft · 保留");
    // Event modifiers, not end-of-frame keyboard state, decide the gesture.
    let modified_click = |app: &mut App, id: &str, modifiers, button| {
        let row = ctx.read_response(menubar_session_row_id(id)).unwrap();
        let mut events = click_at(row.rect.center());
        for event in &mut events {
            if let Event::PointerButton {
                modifiers: m,
                button: b,
                ..
            } = event
            {
                *m = modifiers;
                *b = button;
            }
        }
        frame(app, events);
        frame(app, vec![]);
    };
    let selected = |app: &App| app.menubar_history.current().unwrap().selection.ids.len();
    modified_click(&mut app, &other.id, Modifiers::SHIFT, egui::PointerButton::Primary);
    assert_eq!(selected(&app), 2);
    assert_eq!(app.view_session.as_ref(), Some(&active.id));
    let blank = ctx
        .read_response(menubar_session_row_id(&other.id))
        .unwrap()
        .rect
        .center()
        + Vec2::new(0.0, 180.0);
    frame(&mut app, click_at(blank));
    assert_eq!(selected(&app), 0);
    for id in [&active.id, &other.id] {
        modified_click(&mut app, id, Modifiers::CTRL, egui::PointerButton::Primary);
    }
    assert_eq!(selected(&app), 2);
    assert_eq!(app.composer, "Draft · 保留");
    modified_click(&mut app, &active.id, Modifiers::NONE, egui::PointerButton::Secondary);
    assert!(app.menu.is_some());
    assert_eq!(selected(&app), 2);
    app.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn project_tools_keep_hover_and_tooltips_while_the_pointer_stays_on_either_button() {
    let (mut app, root) = test_app("project-button-hover");
    let path = root.to_string_lossy().into_owned();
    app.cfg.projects.push(Project {
        name: "Demo".into(),
        path: path.clone(),
    });
    app.ui_state.project_names.insert(path.clone(), "Alias".into());
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    let area = Rect::from_min_size(Pos2::ZERO, Vec2::new(264.0, 720.0));
    let mut frame = |pointer: Option<Pos2>| {
        let input = egui::RawInput {
            screen_rect: Some(area),
            events: pointer.into_iter().map(egui::Event::PointerMoved).collect(),
            ..Default::default()
        };
        ctx.run_ui(input, |ui| {
            app.draw_menubar_layer(ui, menubar_docked_layer(), area, 1.0, true)
        })
        .drop_without_applying_deltas();
    };
    let head = menubar_project_head_id(&path);
    for enabled in [false, true] {
        motion::set_enabled(&ctx, enabled);
        frame(Some(Pos2::ZERO));
        let row = ctx.read_response(head).unwrap().rect;
        frame(Some(row.center()));
        for name in ["project-more", "project-plus"] {
            let id = Id::unique((name, path.as_str()));
            let button = ctx.read_response(id).unwrap().rect;
            frame(Some(button.center()));
            for i in 0..60 {
                frame(None);
                let response = ctx.read_response(id).expect("hover must not unmount the button");
                assert!(response.hovered());
                assert_eq!(response.rect, button);
                if i >= 48 {
                    assert!(response.is_tooltip_open(), "{name} lost its tooltip at frame {i}");
                    assert!(!ctx.read_response(head).unwrap().is_tooltip_open());
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
#[ignore = "manual 20,000-conversation menubar timings; run with --ignored --nocapture"]
fn menubar_frame_cost_at_twenty_thousand_conversations() {
    let (mut app, root) = test_app("menubar-benchmark");
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    motion::set_enabled(&ctx, false);
    let area = Rect::from_min_size(Pos2::ZERO, Vec2::new(310.0, 800.0));
    let base = SessionMeta::default();
    app.sessions = (0..20_000)
        .map(|i| SessionMeta {
            id: format!("s_{i}"),
            title: format!("测试 session {i}"),
            updated: base.updated - 120.0 * f64::from(i),
            ..base.clone()
        })
        .collect();
    app.view_new = false;
    app.view_session = Some("s_19999".into());
    app.invalidate_session_index();
    assert!(app.menubar_history.request_push(
        PageKind::Conversations,
        None,
        NavSource::keyboard(menubar_view_all_id(PageKind::Conversations, None)),
        0.0
    ));
    app.menubar_history.apply_pending().unwrap();
    let mut extent = 0.0_f32;
    for mode in ["compact", "deep"] {
        let mut samples = Vec::with_capacity(100);
        for frame in 0..110 {
            let page = app.menubar_history.current_mut().unwrap();
            page.pages = 400;
            page.scroll = 360_000.0 + (frame % 12) as f32 * 8.0;
            let now = Instant::now();
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(area),
                    ..Default::default()
                },
                |ui| {
                    if mode == "deep" {
                        app.draw_menubar_history(ui, &ctx, area, 10.0, 290.0);
                    } else {
                        let mut y = 0.0;
                        app.draw_menubar_sections(
                            &mut MenubarCanvas {
                                ui,
                                ctx: &ctx,
                                painter: &ctx.layer_painter(egui::LayerId::background()),
                                x: 10.0,
                                width: 290.0,
                                now: base.updated,
                            },
                            &mut y,
                        );
                        std::hint::black_box(y);
                    }
                },
            );
            let elapsed = now.elapsed();
            output.textures_delta.clear();
            assert!(!output.shapes.is_empty());
            if frame >= 10 {
                samples.push(elapsed);
                if mode == "deep" {
                    let max = app.menubar_history.current().unwrap().scroll_max;
                    if frame == 10 {
                        extent = max;
                    }
                    assert!(extent > 400_000.0 && (max - extent).abs() < 0.5);
                }
            }
        }
        samples.sort_unstable();
        eprintln!(
            "{mode}: 20,000 rows, 100 frames, median {:?}, p95 {:?}",
            samples[50], samples[94]
        );
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn menubar_point_updates_match_a_fresh_index_and_leave_stable_badges_alone() {
    let (mut app, root) = test_app("menubar-delta");
    app.cfg.projects.push(Project {
        name: "folder".into(),
        path: "C:/work".into(),
    });
    for i in 0..48 {
        app.index_session(SessionMeta {
            id: format!("row_{i}"),
            title: format!("Title {i}"),
            updated: f64::from(i % 4),
            ..SessionMeta::default()
        });
    }
    app.unread.insert("row_3".into());
    app.failed_sessions.insert("row_3".into());
    app.view_new = false;
    app.view_session = Some("row_5".into());
    app.composer = "in progress".into();
    app.menubar_rows = app.menubar_rows_snapshot();
    let row = |id: &str| app.menubar_rows.loose.iter().find(|row| row.id == id).unwrap();
    assert!(row("row_3").failed && row("row_3").unread);
    assert!(row("row_5").draft);
    let generation = app.menubar_rows.generation;
    let title = app.menubar_rows.loose[0].title.as_ptr();
    app.menubar_rows = app.menubar_rows_snapshot();
    assert_eq!(app.menubar_rows.generation, generation);
    let mut meta = app.current_meta().unwrap().clone();
    for (pinned, archived, cwd) in [
        (true, false, ""),
        (false, false, "C:/work/sub"),
        (false, true, ""),
        (false, false, ""),
    ] {
        meta.pinned = pinned;
        meta.archived = archived;
        meta.cwd = cwd.into();
        app.index_session(meta.clone());
        app.menubar_rows = app.menubar_rows_snapshot();
        let rows = &app.menubar_rows;
        assert_eq!(rows.loose[0].title.as_ptr(), title);
        let mut fresh = MenubarRows {
            status: rows.status.clone(),
            ..Default::default()
        };
        fresh.prepare(&app.sessions, &app.cfg.projects, false);
        fresh.select(app.current_meta());
        assert_eq!(rows.loose, fresh.loose);
        assert_eq!(rows.pinned, fresh.pinned);
        assert_eq!(rows.project_rows, fresh.project_rows);
        assert_eq!(rows.loose_activity, fresh.loose_activity);
        assert_eq!(rows.selected_row, fresh.selected_row);
    }
    app.composer.clear();
    app.unread.clear();
    app.failed_sessions.clear();
    let rows = app.menubar_rows_snapshot();
    assert!(rows.status.is_empty());
    assert!(
        rows.loose
            .iter()
            .all(|row| !row.busy && !row.unread && !row.draft && !row.failed)
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn history_pages_search_the_whole_group_before_the_sixty_row_slice() {
    let projects = vec![
        Project {
            name: "Work".into(),
            path: "C:/work".into(),
        },
        Project {
            name: "Elsewhere".into(),
            path: "C:/elsewhere".into(),
        },
    ];
    let mut sessions = Vec::new();
    for index in 0..70 {
        sessions.push(SessionMeta {
            id: format!("loose-{index}"),
            title: format!("Loose {index}"),
            updated: index as f64,
            ..SessionMeta::default()
        });
    }
    for index in 0..65 {
        sessions.push(SessionMeta {
            id: format!("project-{index}"),
            title: format!("Project {index}"),
            cwd: "C:/work".into(),
            updated: index as f64,
            ..SessionMeta::default()
        });
    }
    sessions.push(SessionMeta {
        id: "pinned".into(),
        title: "Pinned result".into(),
        pinned: true,
        ..SessionMeta::default()
    });
    let mut rows = MenubarRows::default();
    rows.prepare(&sessions, &projects, false);

    let labels = crate::ui_state::UiState::default();
    let (matches, total) = menubar_history_matches(&rows, PageKind::Conversations, None, "loose 63", &labels).unwrap();
    assert_eq!(
        first_history_match(&rows, PageKind::Conversations, None, "LOOSE 63", &labels)
            .open
            .as_deref(),
        Some("loose-63")
    );
    assert!(
        first_history_match(&rows, PageKind::Conversations, None, "not a result", &labels)
            .open
            .is_none()
    );
    assert_eq!(matches.len(), 1);
    assert_eq!(rows.loose[matches[0]].id, "loose-63");
    assert_eq!(total, 70, "pinned rows stay out of the conversations page");
    assert_eq!(menubar_history::HISTORY_PAGE_ROWS, 60);

    let (matches, total) =
        menubar_history_matches(&rows, PageKind::Sessions, Some("C:/work"), "PROJECT 64", &labels).unwrap();
    assert_eq!(matches.len(), 1);
    assert_eq!(rows.project_rows[0][matches[0]].id, "project-64");
    assert_eq!(total, 65);

    let (matches, total) = menubar_history_matches(&rows, PageKind::Projects, None, "  work ", &labels).unwrap();
    assert_eq!(matches, vec![0]);
    assert_eq!(total, 2);
}

#[test]
fn single_session_index_refresh_orders_replaces_and_removes_archived_rows() {
    let mut sessions = vec![
        SessionMeta {
            id: "pin".into(),
            updated: 0.0,
            pinned: true,
            ..SessionMeta::default()
        },
        SessionMeta {
            id: "old".into(),
            updated: 2.0,
            ..SessionMeta::default()
        },
    ];
    update_session_index(
        &mut sessions,
        SessionMeta {
            id: "new".into(),
            updated: 2.0,
            ..SessionMeta::default()
        },
    );
    assert_eq!(
        sessions.iter().map(|meta| meta.id.as_str()).collect::<Vec<_>>(),
        ["pin", "new", "old"]
    );
    update_session_index(
        &mut sessions,
        SessionMeta {
            id: "old".into(),
            title: "Changed".into(),
            updated: 3.0,
            ..SessionMeta::default()
        },
    );
    assert_eq!(sessions.len(), 3);
    assert_eq!(sessions[1].title, "Changed");
    let mut completed = sessions[2].clone();
    completed.touch(100.0);
    update_session_index(&mut sessions, completed);
    assert_eq!(
        sessions[1].title, "Changed",
        "late completion must not reorder sessions"
    );
    update_session_index(
        &mut sessions,
        SessionMeta {
            id: "old".into(),
            archived: true,
            ..SessionMeta::default()
        },
    );
    assert_eq!(sessions.len(), 2);
    assert!(!sessions.iter().any(|meta| meta.id == "old"));
}

#[test]
fn expanded_working_keeps_one_card_through_output_and_delayed_journal_handoff() {
    use barehand_core::session::JournalEvent;
    use conversation::Symbol;
    let (mut app, root) = test_app("working-handoff");
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    motion::set_enabled(&ctx, true);
    let id = app.store.create("work").unwrap().id;
    let files = app.store.files(&id).unwrap();
    let path = files.journal();
    let mut journal = barehand_core::journal::Journal::open_protected(&path).unwrap();
    let start = journal.byte_len().unwrap();
    app.view_session = Some(id.clone());
    app.view_new = false;
    app.history.session = Some(id.clone());
    app.live.insert(
        id.clone(),
        LiveTurn {
            model_call: 1,
            journal_bytes: Some(start),
            ..Default::default()
        },
    );
    let args = serde_json::json!({"command": "echo marker", "description": "Print marker"});
    let tool = JournalEvent::ToolCall {
        id: "same".into(),
        tool: "shell".into(),
        args: args.clone(),
        ts: 1.0,
    };
    journal
        .append(&JournalEvent::Reasoning {
            text: "Checking".into(),
            summary: false,
            phases: None,
            ts: 0.9,
        })
        .unwrap();
    journal.append(&tool).unwrap();
    let turn = app.live.get_mut(&id).unwrap();
    turn.apply(AgentEvent::ReasoningDelta {
        text: "Checking".into(),
    });
    turn.apply(AgentEvent::ToolCall {
        id: "same".into(),
        name: "shell".into(),
        started_at: Instant::now(),
        arguments: args.to_string(),
        args,
    });
    let base = Id::unique(("conversation", id.as_str()));
    let work = Id::unique((base, "live-work-header"));
    let mut time = 1.0;
    let mut frame = |app: &mut App, events| {
        time += 0.05;
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000., 780.));
        let output = ctx.run_ui(
            egui::RawInput {
                time: Some(time),
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| app.draw_session(ui, screen, screen.width()),
        );
        let markers = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text() == "marker" => Some((text.pos, text.opacity_factor)),
                _ => None,
            })
            .collect::<Vec<_>>();
        output.drop_without_applying_deltas();
        (app.conversation_content_height, markers)
    };
    for _ in 0..8 {
        frame(&mut app, vec![]);
    }
    frame(&mut app, click_at(ctx.read_response(work).unwrap().rect.center()));
    app.conversation_ui.open_tools.insert(Symbol::Live(0));
    app.live.get_mut(&id).unwrap().apply(AgentEvent::ToolOutput {
        id: "same".into(),
        text: "marker\nold".into(),
        replace_from: None,
    });
    for _ in 0..10 {
        frame(&mut app, vec![]);
    }
    let before = frame(&mut app, vec![]);
    assert_eq!(before.1.len(), 1, "{before:?}");
    app.live.get_mut(&id).unwrap().apply(AgentEvent::ToolOutput {
        id: "same".into(),
        text: "new".into(),
        replace_from: Some(7),
    });
    assert_eq!(frame(&mut app, vec![]), before);
    journal
        .append(&JournalEvent::ToolResult {
            id: "same".into(),
            tool: "shell".into(),
            exit_code: Some(0),
            killed: false,
            sleep_end: None,
            duration_s: 1.0,
            result: "marker\nnew".into(),
            chars: 10,
            output_path: None,
            ts: 2.0,
        })
        .unwrap();
    app.live.get_mut(&id).unwrap().apply(AgentEvent::ToolEnd {
        id: "same".into(),
        name: "shell".into(),
        exit_code: Some(0),
        killed: false,
        cancelled: false,
        sleep_end: None,
        duration_s: 1.0,
        result: "marker\nnew".into(),
        chars: 10,
        output_path: None,
    });
    assert_eq!(frame(&mut app, vec![]), before);
    let end = journal.byte_len().unwrap();
    app.history.apply_live_event(
        &mut app.live,
        &id,
        AgentEvent::TurnStarted {
            model_call: 2,
            journal_bytes: Some(end),
        },
    );
    journal.append(&tool).unwrap(); // the new call has already reused the wire ID
    for _ in 0..4 {
        assert_eq!(frame(&mut app, vec![]), before);
    }
    let mut cursor = conversation::JournalCursor::default();
    let result = cursor.refresh_cancellable(&path, &CancelToken::new(), Some(end));
    assert_eq!(cursor.source_len(), end);
    app.finish_history(HistoryLoaded {
        generation: app.history.generation,
        cursor,
        result,
    });
    assert!(app.history.handoff.is_none());
    assert_eq!(app.view_items.len(), 2);
    assert!(app.conversation_ui.open_tools.contains(&Symbol::History(1)));
    assert!(!app.conversation_ui.open_tools.contains(&Symbol::Live(0)));
    for _ in 0..4 {
        assert_eq!(frame(&mut app, vec![]), before);
    }
    drop(journal);
    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn model_call_start_preserves_the_live_lane_for_subsequent_deltas() {
    let mut history = HistoryLoading::default();
    let mut live = HashMap::from([(
        "one".to_owned(),
        LiveTurn {
            started: 2.0,
            ..Default::default()
        },
    )]);
    for model_call in 1..=2 {
        history.apply_live_event(
            &mut live,
            "one",
            AgentEvent::TurnStarted {
                model_call,
                journal_bytes: None,
            },
        );
        history.apply_live_event(&mut live, "one", AgentEvent::ReasoningDelta { text: "step".into() });
        history.apply_live_event(&mut live, "one", AgentEvent::TextDelta { text: "stream".into() });
        assert_eq!(live["one"].assistant_text, "stream");
        assert_eq!(live["one"].reasoning_text, "step");
        assert_eq!(live["one"].model_call, model_call);
        assert_eq!(live["one"].started, 2.0);
    }
    history.apply_live_event(&mut live, "retired", AgentEvent::TextDelta { text: "stale".into() });
    assert_eq!(live.len(), 1);
}

#[test]
fn worker_wake_is_coalesced_across_threads_and_rearmed_before_drain() {
    let wake = Arc::new(WorkerWake::default());
    let workers: Vec<_> = (0..32)
        .map(|_| {
            let wake = Arc::clone(&wake);
            thread::spawn(move || usize::from(wake.claim()))
        })
        .collect();
    assert_eq!(
        workers.into_iter().map(|worker| worker.join().unwrap()).sum::<usize>(),
        1
    );
    wake.begin_drain();
    assert!(
        wake.claim(),
        "a producer after begin_drain must leave a wake, even at the final receive"
    );
    assert!(!wake.claim());
}

#[test]
fn bounded_worker_delivery_preserves_fifo_and_disconnect_unblocks_senders() {
    let (tx, rx) = mpsc::sync_channel(WORKER_QUEUE_LIMIT);
    let worker = thread::spawn(move || {
        for index in 0..WORKER_QUEUE_LIMIT * 2 {
            if tx.send(index).is_err() {
                return;
            }
        }
    });
    for index in 0..WORKER_QUEUE_LIMIT + 1 {
        assert_eq!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), index);
    }
    drop(rx);
    worker.join().unwrap();
}

#[test]
fn ellipsis_is_single_line_utf8_safe_and_fits_the_available_width() {
    let ctx = Context::default();
    barehand_ui::install(&ctx, true);
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
        let font = FontId::new(13.0, fonts::regular());
        let text = "Unicode \u{4e16}\u{754c} and a very long session title";
        let result = ellipsize_font(ui.ctx(), text, font.clone(), 90.0);
        assert!(result.ends_with('\u{2026}'));
        assert!(line(ui.ctx(), &result, font.clone(), Color32::BLACK).size().x <= 91.0);
        assert!(text.starts_with(result.trim_end_matches('\u{2026}')));
        assert_eq!(ellipsize_font(ui.ctx(), "short", font.clone(), 500.0), "short");
        assert_eq!(ellipsize_font(ui.ctx(), "", font, 0.0), "");
    });
    output.textures_delta.clear();
}

#[test]
fn appended_journal_batches_extend_partial_find_and_timeline_indexes() {
    let (mut app, root) = test_app("find-append");
    let batch = |app: &mut App, reset, rows: Vec<ConvItem>| {
        let base = if reset { 0 } else { app.history.rows };
        app.finish_history(HistoryLoaded {
            generation: app.history.generation,
            cursor: Default::default(),
            result: Ok(history_batch(reset, base, 0, rows)),
        });
        refresh_find_snapshot(&mut app.find, &mut app.find_source, &app.view_items);
        app.timeline_cache.prepare(&app.view_items);
    };
    app.find.open();
    app.find.query = "needle".into();
    let reply = || ConvItem::Assistant {
        text: "needle".into(),
        ts: 1.0,
        final_reply: true,
        decode_tps: None,
    };
    let mut initial = vec![history_note("prefix"); FIND_ROWS_PER_FRAME * 2];
    initial[0] = reply();
    batch(&mut app, true, initial);
    assert_eq!(app.find.scanned, FIND_ROWS_PER_FRAME);
    batch(&mut app, false, vec![reply()]);
    assert_eq!(app.find.scanned, 2 * FIND_ROWS_PER_FRAME);
    assert!(app.find.hit().is_none());
    batch(&mut app, false, vec![reply()]);
    assert_eq!(app.find.hit(), Some((0, 0)));
    assert_eq!(app.find.matches.len(), 3);
    assert_eq!(app.timeline_cache.all.len(), 3);
    assert_eq!(app.timeline_cache.all[2].ordinal, 3);
    app.find.next();
    batch(&mut app, false, vec![history_note("later")]);
    assert_eq!(app.find.hit(), Some((2 * FIND_ROWS_PER_FRAME, 0)));
    batch(&mut app, true, vec![history_note("replaced")]);
    assert_eq!(app.find.hit(), None);
    assert!(app.timeline_cache.all.is_empty());
    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn journal_finalization_replaces_only_the_edited_suffix_of_both_indexes() {
    let (mut app, root) = test_app("find-finalization");
    let path = root.join("journal.jsonl");
    let mut journal = barehand_core::journal::Journal::open(&path).unwrap();
    let mut events = vec![event_user("prefix"); FIND_ROWS_PER_FRAME * 2];
    events.extend([event_assistant("needle"), event_end(), event_assistant("needle later")]);
    journal.append_batch(&events).unwrap();
    let load = |app: &mut App| {
        let mut cursor = app.history.cursor.take().unwrap_or_default();
        let result = cursor.refresh(&path);
        app.finish_history(HistoryLoaded {
            generation: app.history.generation,
            cursor,
            result,
        });
    };
    let scan = |app: &mut App| refresh_find_snapshot(&mut app.find, &mut app.find_source, &app.view_items);
    load(&mut app);
    let suffix = app.history.rows - 1;
    app.find.open();
    app.find.query = "needle".into();
    while scan(&mut app) {}
    assert!(app.find.scope_matches_work());
    assert_eq!(app.find.counter(), "1/1");
    app.find.last_revealed = app.find.hit();
    app.append_view_item(ConvItem::Assistant {
        text: "needle pending".into(),
        ts: 2.0,
        final_reply: true,
        decode_tps: None,
    });
    assert!(!scan(&mut app));
    assert_eq!(app.find.counter(), "1/2");
    assert_eq!(app.timeline_cache.prepare(&app.view_items).last().unwrap().ordinal, 2);

    journal.append(&event_end()).unwrap();
    load(&mut app);
    assert_eq!(app.find.scanned, suffix);
    assert_eq!(app.timeline_cache.indexed, suffix);
    assert_eq!(app.find.last_revealed, Some((suffix - 1, 0)));
    assert!(!scan(&mut app));
    assert!(!app.find.scope_matches_work());
    assert_eq!(app.find.counter(), "1/3");
    let ticks = app.timeline_cache.prepare(&app.view_items);
    assert_eq!(ticks[ticks.len() - 2].index, suffix);
    assert_eq!(ticks.last().unwrap().ordinal, 3);
    drop(journal);
    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn find_snapshot_cache_invalidates_equal_length_replacements_and_append() {
    let mut find = find::State {
        query: "needle".into(),
        include_work: true,
        ..find::State::default()
    };
    let mut source = Weak::new();
    let mut items = Arc::new(vec![history_note("needle")]);
    refresh_find_snapshot(&mut find, &mut source, &items);
    assert_eq!(find.hit(), Some((0, 0)));
    let allocation = find.matches.as_ptr();
    refresh_find_snapshot(&mut find, &mut source, &items);
    assert_eq!(find.matches.as_ptr(), allocation);
    items = Arc::new(vec![history_note("different")]);
    refresh_find_snapshot(&mut find, &mut source, &items);
    assert!(find.matches.is_empty());
    Arc::make_mut(&mut items).push(history_note("needle"));
    refresh_find_snapshot(&mut find, &mut source, &items);
    assert_eq!(find.hit(), Some((1, 0)));
    find.query = "different".into();
    find.refresh_budgeted(&items, usize::MAX);
    assert_eq!(find.hit(), Some((0, 0)));
}

#[test]
fn notice_details_join_with_the_languages_punctuation() {
    assert_eq!(
        detail_text(
            Language::English,
            "The model could not be saved",
            "无法保存模型",
            &"boom"
        ),
        "The model could not be saved: boom"
    );
    assert_eq!(
        detail_text(
            Language::Chinese,
            "The model could not be saved",
            "无法保存模型",
            &"boom"
        ),
        "无法保存模型：boom"
    );
}

#[test]
fn tray_file_chips_bottom_align_inside_their_row() {
    let ctx = Context::default();
    let mut label = None;
    let mut output = ctx.run_ui(egui::RawInput::default(), |_| {
        label = Some(line(&ctx, "file", FontId::default(), Color32::BLACK));
    });
    output.textures_delta.clear();
    let label = label.unwrap();
    let mut files = vec![
        TrayFileItem {
            id: 1,
            rect: Rect::from_min_size(Pos2::ZERO, Vec2::new(100.0, 32.0)),
            name: Arc::clone(&label),
            small: None,
            can_open: true,
            play: false,
            preview: None,
        },
        TrayFileItem {
            id: 2,
            rect: Rect::from_min_size(Pos2::new(108.0, 0.0), Vec2::new(232.0, 158.0)),
            name: Arc::clone(&label),
            small: None,
            can_open: true,
            play: false,
            preview: Some((egui::TextureId::default(), Vec2::splat(1.0))),
        },
        TrayFileItem {
            id: 3,
            rect: Rect::from_min_size(Pos2::new(0.0, 166.0), Vec2::new(100.0, 32.0)),
            name: label,
            small: None,
            can_open: true,
            play: false,
            preview: None,
        },
    ];
    align_tray_rows(&mut files, &mut []);
    assert_eq!(files[0].rect.top(), 126.0);
    assert_eq!(files[0].rect.bottom(), 158.0);
    assert_eq!(files[1].rect.top(), 0.0);
    assert_eq!(files[2].rect.top(), 166.0);
}

fn event_user(text: &str) -> barehand_core::session::JournalEvent {
    barehand_core::session::JournalEvent::User {
        text: text.to_owned(),
        images: Vec::new(),
        audio: Vec::new(),
        queued: false,
        ts: 0.0,
    }
}

fn event_assistant(text: &str) -> barehand_core::session::JournalEvent {
    barehand_core::session::JournalEvent::Assistant {
        text: text.to_owned(),
        ts: 0.0,
    }
}

fn event_end() -> barehand_core::session::JournalEvent {
    barehand_core::session::JournalEvent::TurnEnd {
        status: "replied".to_owned(),
        summary: String::new(),
        ts: 0.0,
    }
}

#[test]
fn branching_copies_the_prefix_meta_files_and_snapshot_history() {
    let root = test_app_root("branch-session");
    let store = SessionStore::new(Paths::rooted(&root));
    let mut meta = store.create("C:\\work").unwrap();
    let files = store.files(&meta.id).unwrap();
    let doc = transcript::TranscriptDocument::new(vec![
        transcript::system_message("system"),
        transcript::user_message("first", &[]),
        transcript::assistant_message("one"),
        transcript::developer_note("meter"),
        transcript::user_message("second", &[]),
        transcript::assistant_message("two"),
        transcript::developer_note("meter"),
        transcript::user_message("third", &[]),
        transcript::assistant_message("three"),
    ]);
    transcript::save(&files.transcript(), &doc).unwrap();
    for event in [
        event_user("first"),
        event_assistant("one"),
        event_end(),
        event_user("second"),
        event_assistant("two"),
        event_end(),
        event_user("third"),
        event_assistant("three"),
        event_end(),
    ] {
        append_journal(&files, &event).unwrap();
    }
    std::fs::write(files.images().join("0001.png"), b"image").unwrap();
    let preview = |dir: &Path, n| crate::gui::reply_images::thumbnail_path(dir, n, 0, "chart.png");
    std::fs::create_dir(preview(&files.dir, 1).parent().unwrap()).unwrap();
    for n in 1..=3 {
        image::RgbaImage::new(n, 1)
            .save(preview(&files.dir, n as usize))
            .unwrap();
    }
    std::fs::create_dir_all(files.audio()).unwrap();
    std::fs::write(files.audio().join("0001.wav"), b"audio").unwrap();
    std::fs::write(files.outputs().join("out.txt"), b"output").unwrap();
    std::fs::write(files.dir.join("snapshots.json"), b"{\"version\":1,\"entries\":[]}\n").unwrap();
    std::fs::write(files.state_meta(), b"{\"turns\":3}\n").unwrap();
    meta.title = "Original".into();
    meta.project = Some("QA".into());
    meta.provider = Some("provider".into());
    meta.model = Some("model".into());
    meta.effort = Some("high".into());
    meta.connection = Some(barehand_core::session::SessionConnection {
        id: "provider".into(),
        base_url: "https://frozen.invalid/v1".into(),
        ..Default::default()
    });
    meta.pinned = true;
    store.save_meta(&meta).unwrap();
    let request = BranchRequest {
        assistant: 2,
        text: "two".into(),
    };
    let id = branch_session(&store, &meta, &request).unwrap().id;
    assert_ne!(id, meta.id);
    let new_meta = store.load(&id).unwrap();
    assert_eq!(new_meta.title, "Original (branch)");
    assert_eq!(new_meta.title_source, TitleSource::Manual);
    assert_eq!(new_meta.project.as_deref(), Some("QA"));
    assert_eq!(new_meta.provider.as_deref(), Some("provider"));
    assert_eq!(new_meta.model.as_deref(), Some("model"));
    assert_eq!(new_meta.effort.as_deref(), Some("high"));
    assert_eq!(new_meta.connection, meta.connection);
    assert!(!new_meta.pinned);
    let new_files = store.files(&id).unwrap();
    let new_doc = transcript::load(&new_files.transcript()).unwrap();
    assert_eq!(new_doc.items.len(), 7);
    assert_eq!(transcript::text_of(&new_doc.items[5]), "two");
    let events = read_journal(&new_files);
    assert_eq!(events.len(), 6);
    assert!(matches!(
        events[5],
        barehand_core::session::JournalEvent::TurnEnd { .. }
    ));
    assert_eq!(read_journal(&files).len(), 9);
    assert_eq!(std::fs::read(new_files.images().join("0001.png")).unwrap(), b"image");
    assert_eq!(image::image_dimensions(preview(&new_files.dir, 2)).unwrap(), (2, 1));
    assert!(!preview(&new_files.dir, 3).exists());
    crate::rewind::truncate_conversation(&files, 1).unwrap();
    assert!(preview(&files.dir, 1).exists());
    assert!(!preview(&files.dir, 2).exists());
    assert!(preview(&new_files.dir, 2).exists());
    assert_eq!(std::fs::read(new_files.audio().join("0001.wav")).unwrap(), b"audio");
    assert_eq!(std::fs::read(new_files.outputs().join("out.txt")).unwrap(), b"output");
    assert_eq!(
        std::fs::read(new_files.dir.join("snapshots.json")).unwrap(),
        b"{\"version\":1,\"entries\":[]}\n"
    );
    assert_eq!(std::fs::read(new_files.state_meta()).unwrap(), b"{\"turns\":3}\n");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_branch_can_recover_a_removed_reply_and_rewind_again() {
    let root = test_app_root("branch-edited");
    let store = SessionStore::new(Paths::rooted(&root));
    let meta = store.create("C:\\work").unwrap();
    let files = store.files(&meta.id).unwrap();
    let mut journal = barehand_core::journal::Journal::open(&files.journal()).unwrap();
    for (index, text) in ["one", "two"].into_iter().enumerate() {
        let mut user = event_user(text);
        if let barehand_core::session::JournalEvent::User { ts, .. } = &mut user {
            *ts = index as f64 + 1.0;
        }
        journal.append(&user).unwrap();
        journal.append(&event_assistant(text)).unwrap();
    }
    drop(journal);
    let items = vec![
        transcript::user_message("one", &[]),
        transcript::assistant_message("one"),
    ];
    let saved = serde_json::json!({ "cuts": [[1.0,0],[2.0,2]], "items": items });
    barehand_core::paths::atomic_write(&files.rewind_contexts(), saved.to_string().as_bytes()).unwrap();
    let branch = branch_session(
        &store,
        &meta,
        &BranchRequest {
            assistant: 1,
            text: "one".into(),
        },
    )
    .unwrap();
    let new_files = store.files(&branch.id).unwrap();
    assert_eq!(transcript::load(&new_files.transcript()).unwrap().items, items);
    assert!(
        !std::fs::read_to_string(new_files.rewind_contexts())
            .unwrap()
            .contains("2.0")
    );
    crate::rewind::truncate_conversation(&new_files, 0).unwrap();
    assert!(transcript::load(&new_files.transcript()).unwrap().items.is_empty());
    assert_eq!(read_journal(&files).len(), 4);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_stale_reply_does_not_create_a_branch() {
    let root = test_app_root("branch-stale");
    let store = SessionStore::new(Paths::rooted(&root));
    let meta = store.create("C:\\work").unwrap();
    let files = store.files(&meta.id).unwrap();
    transcript::save(
        &files.transcript(),
        &transcript::TranscriptDocument::new(vec![
            transcript::user_message("first", &[]),
            transcript::assistant_message("one"),
        ]),
    )
    .unwrap();
    append_journal(&files, &event_user("first")).unwrap();
    append_journal(&files, &event_assistant("one")).unwrap();
    append_journal(&files, &event_end()).unwrap();
    let request = BranchRequest {
        assistant: 1,
        text: "other".into(),
    };
    assert!(branch_session(&store, &meta, &request).is_err());
    assert_eq!(store.list().unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn batch_exports_render_both_formats_once_per_row_and_never_replace_a_sibling() {
    let (mut app, root) = test_app("batch-export");
    let ctx = Context::default();
    let mut ids = Vec::new();
    for title in ["Same: title", "same? title"] {
        let mut meta = app.store.create("C:/work").unwrap();
        meta.title = title.into();
        app.store.save_meta(&meta).unwrap();
        ids.push(meta.id.clone());
        app.index_session(meta);
    }
    for format in [crate::export::Format::Markdown, crate::export::Format::Html] {
        let ext = format.extension();
        let existing = root.join(format!("barehand-same-title.{ext}"));
        std::fs::write(&existing, "prior").unwrap();
        assert!(app.start_batch(
            &ctx,
            ids.clone(),
            SessionAction::Export {
                format,
                target: root.clone(),
                folder: true
            }
        ));
        assert!(ids.iter().all(|id| app.transfer_reads(id)));
        finish_transfer(&mut app);
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "prior");
        for (index, meta) in ids.iter().map(|id| app.store.load(id).unwrap()).enumerate() {
            let actual = root.join(format!("barehand-same-title ({}).{ext}", index + 2));
            let text = std::fs::read_to_string(actual).unwrap();
            assert!(text.contains(&meta.title), "{}", meta.title);
        }
    }
    assert!(
        !std::fs::read_dir(&root)
            .unwrap()
            .flatten()
            .any(|entry| entry.path().extension().is_some_and(|x| x == "tmp"))
    );
    app.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn batch_commands_commit_once_and_retire_only_successful_ids() {
    let (mut app, root) = test_app("batch-commit");
    let ctx = Context::default();
    let mut ids = Vec::new();
    for _ in 0..4 {
        let meta = app.store.create("C:/work").unwrap();
        ids.push(meta.id.clone());
        app.index_session(meta);
    }
    app.open_session(&ids[0]);
    app.mark_sessions_unread(ids.clone());
    let selected = ids[..3].to_vec();
    app.pin_sessions(selected.clone(), true);
    assert!(app.sessions[..3].iter().all(|m| m.pinned));
    assert_eq!(app.profile_writes.edits.len(), 3);
    drain_profile(&mut app, &ctx);
    assert!(app.start_batch(&ctx, selected[1..].to_vec(), SessionAction::Archive));
    finish_transfer(&mut app);
    for id in &selected[1..] {
        let meta = app.store.load(id).unwrap();
        assert!(meta.archived && meta.pinned);
        assert!(!app.unread.contains(id) && !app.manual_unread.contains(id));
    }
    assert_eq!(app.view_session.as_ref(), Some(&ids[0]));
    let conflict = app.paths.trash_dir().join(&ids[3]);
    std::fs::create_dir_all(&conflict).unwrap();
    let revision = app.session_revision;
    assert!(app.start_batch(&ctx, vec![ids[0].clone(), ids[3].clone()], SessionAction::Trash));
    finish_transfer(&mut app);
    assert_eq!(app.session_revision, revision + 1);
    assert!(app.view_new);
    assert_eq!(app.sessions.len(), 1);
    assert_eq!(app.sessions[0].id, ids[3]);
    assert_eq!(app.unread, HashSet::from([ids[3].clone()]));
    assert!(app.store.load(&ids[3]).is_ok() && app.store.restore(&ids[0]).is_ok());
    app.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn export_file_names_strip_reserved_characters() {
    use session_actions::export_file_name;
    assert_eq!(export_file_name("A/B: C?", "s_1", "md"), "barehand-A-B-C.md");
    assert_eq!(export_file_name("  .  ", "s_1", "html"), "barehand-s_1.html");
}

#[test]
fn history_preview_never_replaces_a_draft_on_save_or_switch() {
    let (mut app, root) = test_app("preview-draft");
    let key = app.draft_key();
    for (text, edit) in [("unsent draft", false), ("", false), ("old", true)] {
        app.composer = text.into();
        assert!(history_step(
            ["sent"].into_iter(),
            &mut app.history_nav,
            &mut app.composer,
            true
        ));
        if edit {
            app.composer.push_str(" + file");
        }
        let expected = if edit { "sent + file" } else { text };
        let saved = app.stored_drafts();
        assert_eq!(
            saved.get(&key).map(|d| d.text.as_str()),
            (!expected.is_empty()).then_some(expected)
        );
        app.stash_draft();
        app.restore_draft();
        assert_eq!(app.composer, expected);
        assert!(app.history_nav.is_none());
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn sent_history_walks_and_restores_the_draft() {
    let history = ["newest", "older"];
    let mut nav: Option<HistoryNav> = None;
    let mut composer = "half typed".to_owned();
    assert!(history_step(history.iter().copied(), &mut nav, &mut composer, true));
    assert_eq!(composer, "newest");
    assert_eq!(nav.as_ref().map(|nav| nav.index), Some(0));
    assert!(history_step(history.iter().copied(), &mut nav, &mut composer, true));
    assert_eq!(composer, "older");
    assert!(!history_step(history.iter().copied(), &mut nav, &mut composer, true));
    assert!(history_step(history.iter().copied(), &mut nav, &mut composer, false));
    assert_eq!(composer, "newest");
    assert!(history_step(history.iter().copied(), &mut nav, &mut composer, false));
    assert_eq!(composer, "half typed");
    assert!(nav.is_none());
    assert!(!history_step(history.iter().copied(), &mut nav, &mut composer, false));
    assert!(!history_step(std::iter::empty(), &mut nav, &mut composer, true));
}

#[test]
fn sent_history_puts_this_conversation_before_other_sent_texts() {
    let user = |text: &str, queued: bool| ConvItem::User {
        text: text.to_owned(),
        images: Vec::new(),
        audio: Vec::new(),
        queued,
        ts: 0.0,
        user_index: 0,
    };
    let items = vec![
        user("first", false),
        user("second", false),
        user("queued", true),
        user("first", false),
    ];
    let global = vec!["second".to_owned(), "third".to_owned()];
    assert_eq!(
        sent_history_entries(&items, &global).collect::<Vec<_>>(),
        vec!["first", "second", "third"]
    );
}

#[test]
fn unopened_drafts_do_not_decode_images_and_switching_during_restore_keeps_the_owner() {
    let (mut app, root) = test_app("deferred-draft");
    let ctx = Context::default();
    let meta = app.store.create("").unwrap();
    let images = app.store.files(&meta.id).unwrap().images();
    image::RgbaImage::new(2, 2).save(images.join("1.png")).unwrap();
    app.index_session(meta.clone());
    let saved = crate::drafts::StoredDraft {
        text: "caption".into(),
        files: vec![crate::drafts::StoredFile::ReturnedImage {
            name: "photo".into(),
            stored: "1.png".into(),
        }],
    };
    crate::drafts::save(&app.drafts_path(), &HashMap::from([(meta.id.clone(), saved.clone())])).unwrap();
    app.load_drafts();
    app.poll_imports(&ctx);
    assert!(app.draft_files.active.is_none());
    assert!(app.has_draft(&meta.id));
    assert!(app.drafts[&meta.id].attachments.is_empty());
    app.open_session(&meta.id);
    assert_eq!(app.composer, "caption");
    app.draft_files.failed = Some(meta.id.clone());
    assert_eq!(app.attachment_block(), Some(AttachmentBlock::Retry));
    app.send_current(&ctx);
    assert_eq!(app.attachment_block(), Some(AttachmentBlock::Loading));
    assert_eq!(app.composer, "caption");
    assert!(app.workers.is_empty());
    app.poll_imports(&ctx);
    assert!(app.attachments_pending(&meta.id));
    assert_eq!(app.stored_drafts()[&meta.id], saved);
    app.new_conversation();
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.attachments_pending(&meta.id) {
        app.poll_imports(&ctx);
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(app.composer_attachments.is_empty());
    assert_eq!(app.drafts[&meta.id].attachments[0].display_name(), "photo");
    assert_eq!(app.stored_drafts()[&meta.id], saved);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn queued_images_restore_in_place_across_edits_navigation_and_another_take_back() {
    let (mut app, root) = test_app("draft-image-order");
    let ctx = Context::default();
    let meta = app.store.create("").unwrap();
    let dir = app.store.files(&meta.id).unwrap().images();
    image::RgbaImage::new(2, 2).save(dir.join("1.png")).unwrap();
    app.index_session(meta.clone());
    app.open_session(&meta.id);
    let queued = |id| outbox::WaitingMessage {
        id,
        text: format!("text {id}"),
        mode: outbox::WaitingMode::Queue,
        attachments: vec![
            outbox::WaitingAttachment::Image {
                name: format!("{id}.png"),
                stored: "1.png".into(),
            },
            outbox::WaitingAttachment::File(attachments::PendingFile {
                name: format!("{id}.txt"),
                size: 1,
                content: attachments::PendingFileContent::Text(id.to_string(), None),
            }),
        ],
    };
    app.waiting
        .insert(meta.id.clone(), vec![queued(1), queued(2), queued(3)]);
    app.composer = "existing draft".into();
    app.waiting_expanded.insert(2);
    app.take_back_waiting(&meta.id, 1, &ctx);
    app.take_back_waiting(&meta.id, 2, &ctx);
    assert_eq!(app.composer, "text 2\ntext 1\nexisting draft");
    assert!(!app.waiting_expanded.contains(&2));
    assert!(app.attachments_pending(&meta.id));
    app.poll_imports(&ctx);
    assert!(app.draft_files.active.is_some());
    app.remove_attachment(app.composer_attachments[0].id);
    app.take_back_waiting(&meta.id, 3, &ctx);
    let snapshot = app.stored_drafts();
    assert_eq!(snapshot[&meta.id].files.len(), 5);
    assert_eq!(snapshot[&meta.id].text, "text 3\ntext 2\ntext 1\nexisting draft");
    app.new_conversation();
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.draft_files.active.is_some() {
        app.poll_imports(&ctx);
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    assert!(app.composer_attachments.is_empty());
    assert!(app.attachments_pending(&meta.id), "the later batch stays lazy");
    app.open_session(&meta.id);
    while app.attachments_pending(&meta.id) {
        app.poll_imports(&ctx);
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    assert_eq!(app.stored_drafts()[&meta.id], snapshot[&meta.id]);
    assert!(
        app.composer_attachments
            .iter()
            .map(|a| a.display_name())
            .eq(["3.png", "3.txt", "2.txt", "1.png", "1.txt"])
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_missing_returned_image_remains_visible_and_blocks_a_partial_send() {
    let (mut app, root) = test_app("missing-queued-image");
    let ctx = Context::default();
    let meta = app.store.create("").unwrap();
    app.index_session(meta.clone());
    app.open_session(&meta.id);
    app.restore_unsent(
        &meta.id,
        vec![outbox::WaitingMessage {
            id: 1,
            text: "hold this".into(),
            mode: outbox::WaitingMode::Queue,
            attachments: vec![outbox::WaitingAttachment::Image {
                name: "lost".into(),
                stored: "lost.png".into(),
            }],
        }],
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.needs_draft_read(&meta.id) {
        app.poll_imports(&ctx);
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    assert!(app.attachments_pending(&meta.id));
    app.send_current(&ctx);
    assert_eq!(app.composer, "hold this");
    assert_eq!(app.stored_drafts()[&meta.id].files.len(), 1);
    let saved = app.stored_drafts().remove(&meta.id).unwrap();
    let images = app.store.files(&meta.id).unwrap().images();
    let restored = restore_stored_draft(saved, &mut app.next_attachment_id, Some((&ctx, &images))).unwrap();
    app.replace_composer(restored);
    assert!(
        app.attachments_pending(&meta.id),
        "restart must not silently drop the broken part"
    );
    assert!(!app.needs_draft_read(&meta.id));
    assert_eq!(app.attachment_block(), Some(AttachmentBlock::Missing));
    assert_eq!(app.composer_attachments[0].display_name(), "lost");
    app.remove_attachment(app.composer_attachments[0].id);
    assert!(!app.attachments_pending(&meta.id));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn tray_chips_reserve_the_remove_button_before_truncating_long_file_names() {
    let (mut app, root) = test_app("narrow-tray");
    let ctx = Context::default();
    fonts::install(&ctx);
    let long = "录音文件 meeting 🎙️ ".repeat(32);
    let mut audio = test_audio_source(&root.join("recording.wav"));
    audio.name.clone_from(&long);
    app.composer_attachments = vec![
        attachments::PendingAttachment {
            id: 1,
            kind: attachments::PendingKind::Audio(audio),
        },
        attachments::PendingAttachment {
            id: 2,
            kind: attachments::PendingKind::File(attachments::PendingFile {
                name: long,
                size: 12,
                content: attachments::PendingFileContent::Text("data".into(), None),
            }),
        },
    ];
    let mut output = ctx.run_ui(egui::RawInput::default(), |_| {
        for (width, lang) in [142.0, 208.0, 280.0, 620.0]
            .into_iter()
            .flat_map(|w| [(w, Language::Chinese), (w, Language::English)])
        {
            app.cfg.language = lang;
            let layout = app.attachment_tray_layout(&ctx, width);
            assert_eq!(layout.files.len(), 2);
            if width == 620.0 {
                assert_eq!(
                    layout.files[1].small.as_ref().unwrap().text(),
                    attachments::file_size_text(12)
                );
            }
            for item in layout.files {
                assert!(item.name.elided);
                let name = item.name;
                let detail = item.small.map_or(0.0, |small| small.size().x + CHIP_GAP);
                assert!(item.rect.right() <= width - 28.0 - COMPOSER_SCROLL_GUTTER + 0.1);
                assert!(
                    CHIP_HEIGHT + name.size().x + detail + CHIP_END + if item.play { CHIP_BUTTON } else { 0.0 }
                        <= item.rect.width() + 0.5
                );
                assert!(item.rect.bottom() <= layout.height);
            }
        }
    });
    output.textures_delta.clear();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn tray_file_ink_and_controls_share_the_pixel_row_across_font_fallbacks() {
    let (mut app, root) = test_app("tray-axis");
    let ctx = Context::default();
    fonts::install(&ctx);
    let mut audio = test_audio_source(&root.join("recording.wav"));
    for dpi in [1.0, 1.25, 1.5, 1.75, 2.0] {
        ctx.set_pixels_per_point(dpi);
        for name in ["graph.py", "中文文档", "中文测试_data.png"] {
            audio.name = name.into();
            app.composer_attachments = vec![attachments::PendingAttachment {
                id: 1,
                kind: attachments::PendingKind::Audio(audio.clone()),
            }];
            let mut frame = ctx.run_ui(Default::default(), |ui| {
                let tray = app.attachment_tray_layout(&ctx, 420.0);
                app.draw_attachment_tray(ui, Pos2::new(18.0, 24.37), &tray);
            });
            frame.textures_delta.clear();
            let id = Id::unique(("attachment-file", 1_u64));
            let axis = ctx.read_response(id.with("remove")).unwrap().rect.center().y * dpi;
            assert!((axis - axis.round()).abs() < 0.001);
            assert!((ctx.read_response(id.with("play")).unwrap().rect.center().y * dpi - axis).abs() < 0.001);
            let (mut labels, mut icons) = (0, 0);
            for shape in frame.shapes {
                if let egui::Shape::Text(text) = shape.shape {
                    let center = (text.pos.y * dpi).round() + widgets::label_body_center(&text.galley) * dpi;
                    assert!((center - axis).abs() <= 0.501, "{name} @ {dpi}: {center} vs {axis}");
                    labels += 1;
                } else if let egui::Shape::Mesh(mesh) = shape.shape {
                    let center = mesh.calc_bounds().center().y * dpi;
                    assert!((center - axis).abs() <= 0.501);
                    icons += 1;
                }
            }
            assert_eq!((labels, icons), (2, 3));
        }
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn tray_remove_tooltips_and_clicks_belong_to_the_button_not_the_attachment() {
    let (mut app, root) = test_app("tray-remove");
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    app.cfg.language = Language::Chinese;
    let pixels = egui::ColorImage::from_rgba_unmultiplied([1, 1], &[255; 4]);
    app.composer_attachments = vec![
        attachments::PendingAttachment {
            id: 1,
            kind: attachments::PendingKind::File(attachments::PendingFile {
                name: "文件 file".repeat(20),
                size: 1234,
                content: attachments::PendingFileContent::Text(String::new(), None),
            }),
        },
        attachments::image_attachment_from_color_image(&ctx, 2, &pixels).unwrap(),
    ];
    let mut time = 0.0;
    let mut frame = |events| {
        time += 0.2;
        let mut action = None;
        ctx.run_ui(
            egui::RawInput {
                events,
                time: Some(time),
                ..Default::default()
            },
            |ui| {
                let tray = app.attachment_tray_layout(&ctx, 460.0);
                action = app.draw_attachment_tray(ui, Pos2::new(40.0, 40.0), &tray);
            },
        )
        .drop_without_applying_deltas();
        action
    };
    frame(vec![]);
    let file = Id::unique(("attachment-file", 1_u64));
    for (button, expected) in [
        (file.with("remove"), 1),
        (Id::unique(("attachment-image-remove", 2_u64)), 2),
    ] {
        let center = ctx.read_response(button).unwrap().rect.center();
        frame(vec![egui::Event::PointerMoved(center)]);
        for _ in 0..6 {
            frame(vec![]);
        }
        assert!(ctx.read_response(button).unwrap().is_tooltip_open(), "{expected}");
        assert!(!ctx.read_response(file).unwrap().is_tooltip_open());
        assert!(matches!(frame(click_at(center)), Some(TrayAction::Remove(id)) if id == expected));
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn queued_input_keeps_indentation_on_take_back_and_failed_dispatch() {
    let (mut app, root) = test_app("queue-whitespace");
    let ctx = Context::default();
    let session = app.store.create("").unwrap().id;
    app.view_session = Some(session.clone());
    app.view_new = false;
    let raw = "\n  if ready:\n    run()  \n";
    for take_back in [true, false] {
        app.composer = raw.into();
        app.waiting.insert(session.clone(), vec![]);
        app.send_current(&ctx);
        assert!(app.composer.is_empty());
        let message = &app.waiting[&session][0];
        assert_eq!(queued_outgoing_text(message, false), raw.trim());
        assert_eq!(outbox::preview(message, Language::English), "if ready:");
        if take_back {
            app.take_back_waiting(&session, message.id, &ctx);
        } else {
            assert!(!app.start_next_waiting(&ctx, &session));
        }
        assert_eq!(app.composer, raw);
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_image_reserves_its_queue_position_before_its_worker_lands_and_survives_shutdown() {
    let (mut app, root) = test_app("outbox-write");
    let ctx = Context::default();
    let session = app.store.create("").unwrap();
    app.index_session(session.clone());
    app.view_session = Some(session.id.clone());
    app.view_new = false;
    let image = egui::ColorImage::from_rgba_unmultiplied([2, 2], &[255; 16]);
    app.composer_attachments
        .push(attachments::image_attachment_from_color_image(&ctx, 7, &image).unwrap());
    app.wait_current(&ctx, &session.id, "first".into());
    app.wait_current(&ctx, &session.id, "second".into());
    assert!(app.start_next_waiting(&ctx, &session.id));
    assert!(app.workers.is_empty());
    assert_eq!(app.waiting[&session.id][0].mode, outbox::WaitingMode::Storing);
    assert_eq!(app.waiting[&session.id][1].text, "second");
    assert!(!app.confirm_close());
    app.new_conversation();
    app.shutdown();
    let stored = crate::drafts::load(&app.drafts_path());
    let draft = &stored[&session.id];
    assert_eq!(draft.text, "first\nsecond");
    let [crate::drafts::StoredFile::ReturnedImage { stored, .. }] = draft.files.as_slice() else {
        panic!("queued image missing")
    };
    assert!(app.store.files(&session.id).unwrap().images().join(stored).is_file());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_failed_queue_write_returns_original_media_to_the_right_draft() {
    let (mut app, root) = test_app("outbox-write-failed");
    let ctx = Context::default();
    let session = app.store.create("").unwrap();
    app.index_session(session.clone());
    app.view_session = Some(session.id.clone());
    app.view_new = false;
    let pixels = egui::ColorImage::from_rgba_unmultiplied([1, 1], &[255; 4]);
    let mut item = attachments::image_attachment_from_color_image(&ctx, 42, &pixels).unwrap();
    let attachments::PendingKind::Image(image) = &mut item.kind else {
        unreachable!()
    };
    image.extension = "bad/extension";
    app.composer_attachments.push(item);
    app.wait_current(&ctx, &session.id, "image".into());
    app.wait_current(&ctx, &session.id, "depends on the image".into());
    app.composer_attachments
        .push(attachments::image_attachment_from_color_image(&ctx, 43, &pixels).unwrap());
    app.wait_current(&ctx, &session.id, "second image".into());
    app.composer = "later".into();
    app.new_conversation();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !app.queue_writes.is_empty() {
        app.poll_queue_writes(&ctx);
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(app.composer.is_empty());
    assert!(app.waiting.is_empty());
    assert_eq!(
        app.drafts[&session.id].text,
        "image\ndepends on the image\nsecond image\nlater"
    );
    assert_eq!(app.drafts[&session.id].attachments[0].id, 42);
    assert_eq!(app.drafts[&session.id].attachments[1].id, 43);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn returned_image_survives_reload_without_embedding_pixels_or_following_paths() {
    let ctx = Context::default();
    let session = crate::test_support::TempSession::new();
    let dir = session.files.images();
    image::RgbaImage::new(2, 2).save(dir.join("1.png")).unwrap();
    let mut draft = ComposerDraft::default();
    let mut next = 10;
    let message = outbox::WaitingMessage {
        id: 1,
        text: String::new(),
        mode: outbox::WaitingMode::Queue,
        attachments: vec![outbox::WaitingAttachment::Image {
            name: "screen.png".into(),
            stored: "1.png".into(),
        }],
    };
    draft.append_waiting(message, &mut next);
    assert!(matches!(
        draft.attachments[0].kind,
        attachments::PendingKind::ReturnedImage { .. }
    ));
    let mut saved = store_draft(&draft.text, &draft.attachments).unwrap();
    saved.files.push(crate::drafts::StoredFile::ReturnedImage {
        name: "outside".into(),
        stored: "../images/1.png".into(),
    });
    let restored = restore_stored_draft(saved, &mut next, Some((&ctx, &dir))).unwrap();
    assert_eq!(restored.attachments.len(), 1);
    assert_eq!(restored.attachments[0].display_name(), "screen.png");
    assert_eq!(next, 12);
}

#[test]
fn unsent_followups_preserve_existing_text_order_and_files() {
    let mut draft = ComposerDraft {
        text: "still typing".into(),
        ..Default::default()
    };
    let mut next = 42;
    for (id, mode) in [outbox::WaitingMode::Steer, outbox::WaitingMode::Queue]
        .into_iter()
        .enumerate()
    {
        let message = outbox::WaitingMessage {
            id: id as u64,
            text: format!("follow-up {id}"),
            mode,
            attachments: vec![outbox::WaitingAttachment::File(attachments::PendingFile {
                name: format!("{id}.txt"),
                size: 1,
                content: attachments::PendingFileContent::Text(id.to_string(), None),
            })],
        };
        draft.append_waiting(message, &mut next);
    }
    assert_eq!(draft.text, "still typing\nfollow-up 0\nfollow-up 1");
    assert_eq!(next, 44);
    let saved = store_draft(&draft.text, &draft.attachments).unwrap();
    let restored = restore_stored_draft(saved, &mut next, None).unwrap();
    assert_eq!(restored.attachments[0].display_name(), "0.txt");
    assert_eq!(restored.attachments[1].display_name(), "1.txt");
}

#[test]
fn unacknowledged_attachments_stay_in_recovery_without_overwriting_new_input() {
    let (mut app, root) = test_app("draft-receipt");
    let ctx = Context::default();
    let session = app.store.create("work").unwrap();
    app.view_session = Some(session.id.clone());
    app.view_new = false;
    app.composer = "later".into();
    let original = ComposerDraft {
        text: "first".into(),
        attachments: vec![attachments::PendingAttachment {
            id: 1,
            kind: attachments::PendingKind::ReturnedImage {
                name: "shot.png".into(),
                stored: "1.png".into(),
                missing: false,
            },
        }],
    };
    app.workers.insert(
        session.id.clone(),
        WorkerHandle {
            cancel: CancelToken::new(),
            steer: Weak::new(),
            trim_requests: Default::default(),
            model_updates: Arc::default(),
            unconfirmed: Some(Submitted::Draft(original, None)),
        },
    );
    let before = app.stored_drafts();
    assert_eq!(before[&session.id].text, "first\nlater");
    assert_eq!(before[&session.id].files.len(), 1);
    assert!(app.worker_tx.send(WorkerMessage::Event {
        session_id: session.id.as_str().into(),
        event: AgentEvent::InputAccepted
    }));
    app.drain_worker(&ctx);
    let after = app.stored_drafts();
    assert_eq!(after[&session.id].text, "later");
    assert!(after[&session.id].files.is_empty());
    assert_eq!(app.composer, "later");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn confirmed_close_keeps_only_unacknowledged_input_and_does_not_start_followups() {
    let (mut app, root) = test_app("close-receipts");
    let ctx = Context::default();
    for key in ["committed", "unsent"] {
        app.workers.insert(
            key.into(),
            WorkerHandle {
                cancel: CancelToken::new(),
                steer: Weak::new(),
                trim_requests: Default::default(),
                model_updates: Arc::default(),
                unconfirmed: Some(Submitted::Draft(
                    ComposerDraft {
                        text: "direct".into(),
                        ..Default::default()
                    },
                    None,
                )),
            },
        );
        app.waiting.insert(
            key.into(),
            vec![outbox::WaitingMessage {
                id: 5,
                text: "followup".into(),
                mode: outbox::WaitingMode::Steer,
                attachments: Vec::new(),
            }],
        );
    }
    for event in [
        AgentEvent::InputAccepted,
        AgentEvent::UserSteer {
            id: 5,
            text: "followup".into(),
        },
    ] {
        assert!(app.worker_tx.send(WorkerMessage::Event {
            session_id: "committed".into(),
            event
        }));
    }
    assert!(!app.confirm_close());
    assert!(!app.closing);
    assert!(!app.confirm_close());
    assert!(app.closing && app.workers.values().all(|w| w.cancel.is_cancelled()));
    app.drain_worker(&ctx);
    assert!(!app.confirm_close(), "the unsent worker still owns both messages");
    assert!(app.worker_tx.send(WorkerMessage::Done {
        session_id: "unsent".into(),
        outcome: TurnOutcome {
            status: TurnStatus::Interrupted,
            summary: String::new(),
            final_text: String::new(),
            model_calls: 0
        },
    }));
    while app.drain_worker(&ctx) {}
    assert!(app.confirm_close());
    app.shutdown();
    let drafts = crate::drafts::load(&app.drafts_path());
    assert!(!drafts.contains_key("committed"));
    assert_eq!(drafts["unsent"].text, "direct\nfollowup");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn saving_window_geometry_does_not_replace_an_external_config_edit() {
    let (mut app, root) = test_app("profile-external");
    app.config_version.save(&app.cfg, &app.paths).unwrap();
    let backup = std::fs::read(crate::config_health::backup_file(&app.paths)).unwrap();
    let manual = br#"{"editor":"manual","future_field":1}"#;
    std::fs::write(app.paths.config_file(), manual).unwrap();
    app.persist_window(Some((921.0, 730.0)), Some((30, 40)), false);
    app.shutdown();
    assert_eq!(std::fs::read(app.paths.config_file()).unwrap(), manual);
    assert_eq!(
        std::fs::read(crate::config_health::backup_file(&app.paths)).unwrap(),
        backup
    );
    let _ = std::fs::remove_dir_all(root);
}

pub(super) fn finish_transfer(app: &mut App) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.transfer.is_some() {
        app.poll_session_transfer();
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
}

fn finish_navigation(app: &mut App) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.session_navigation.pending() {
        app.poll_session_navigation();
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
}

#[test]
fn startup_index_preserves_live_edits_archive_delete_and_unread_without_reopening_the_view() {
    let root = test_app_root("initial-index");
    let paths = Paths::rooted(&root);
    let store = SessionStore::new(paths.clone());
    let open = store.create("work").unwrap();
    let archived = store.create("work").unwrap();
    let deleted = store.create("work").unwrap();
    let unread = store.create("work").unwrap();
    crate::ui_state::save(
        &root.join("ui.json"),
        &crate::ui_state::UiState {
            last_session: Some(open.id.clone()),
            manual_unread: vec![unread.id.clone(), "no-longer-present".into()],
            ..Default::default()
        },
    )
    .unwrap();
    let ctx = Context::default();
    let mut app = App::new(&ctx, paths, Config::default(), false, shared_test_event_proxy(), None);
    assert_eq!(app.view_session.as_deref(), Some(open.id.as_str()));
    assert!(app.unread.contains(&unread.id));
    app.rename_session(&open.id, "new title");
    assert_eq!(store.load(&open.id).unwrap().title, open.title);
    assert_eq!(
        app.sessions.iter().find(|m| m.id == open.id).unwrap().title,
        "new title"
    );
    app.open_session(&archived.id);
    finish_navigation(&mut app);
    assert!(app.start_batch(&Context::default(), vec![archived.id.clone()], SessionAction::Archive));
    finish_transfer(&mut app);
    app.open_session(&deleted.id);
    finish_navigation(&mut app);
    assert!(app.start_batch(&ctx, vec![deleted.id.clone()], SessionAction::Trash));
    finish_transfer(&mut app);
    app.composer = "new draft".into();
    let deadline = Instant::now() + Duration::from_secs(10);
    while app.initial_index.is_some() {
        app.poll_initial_index();
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    assert_eq!(app.composer, "new draft");
    assert!(app.view_new && app.view_session.is_none());
    assert_eq!(app.manual_unread, HashSet::from([unread.id]));
    assert_eq!(app.unread, app.manual_unread);
    assert_eq!(app.sessions.len(), 2);
    drain_profile(&mut app, &ctx);
    assert_eq!(
        app.sessions,
        store
            .list()
            .unwrap()
            .into_iter()
            .filter(|meta| !meta.archived)
            .collect::<Vec<_>>()
    );
    assert!(
        app.sessions
            .iter()
            .any(|meta| meta.id == open.id && meta.title == "new title")
    );
    app.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

fn drain_profile(app: &mut App, ctx: &Context) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        app.flush_profile(ctx);
        if app.profile_writes.pending.is_none() {
            return;
        }
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
}

#[test]
fn pin_and_rename_coalesce_keep_unrelated_fields_and_survive_an_older_ack() {
    let (mut app, root) = test_app("coalesced-meta");
    let ctx = Context::default();
    let meta = app.store.create("work").unwrap();
    let id = &meta.id;
    app.index_session(meta.clone());
    app.store
        .update_meta(id, |m| {
            m.project = Some("updated outside this view".into());
            m.model = Some("new model".into());
            m.updated += 600.0;
            true
        })
        .unwrap();
    app.pin_sessions(vec![id.clone()], true);
    app.rename_session(id, "older");
    assert_eq!(app.profile_writes.edits.len(), 1);
    let before = app.store.load(id).unwrap();
    assert!(!before.pinned && before.title == meta.title);
    app.flush_profile(&ctx);
    app.pin_sessions(vec![id.clone()], false);
    app.rename_session(id, "newer");
    app.index_session(before.clone());
    let row = app.sessions.iter().find(|m| m.id == *id).unwrap();
    assert_eq!(row.title, "newer");
    assert!(!row.pinned);
    app.shutdown();
    let saved = app.store.load(id).unwrap();
    assert_eq!(saved.title, "newer");
    assert!(!saved.pinned && saved.title_source == TitleSource::Manual);
    assert_eq!(saved.model, before.model);
    assert_eq!(saved.project, before.project);
    assert_eq!(saved.updated, before.updated);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_failed_profile_row_can_retry_on_exit_without_replaying_successful_edits() {
    let (mut app, root) = test_app("retry-meta");
    let ctx = Context::default();
    let ok = app.store.create("work").unwrap();
    let bad = app.store.create("work").unwrap();
    app.index_session(ok.clone());
    app.index_session(bad.clone());
    app.pin_sessions(vec![bad.id.clone()], true);
    app.rename_session(&bad.id, "retry");
    app.rename_session(&ok.id, "written");
    let file = app.store.files(&bad.id).unwrap().meta();
    let original = std::fs::read(&file).unwrap();
    std::fs::write(&file, b"{invalid").unwrap();
    drain_profile(&mut app, &ctx);
    assert_eq!(app.profile_writes.unconfirmed.len(), 1);
    assert!(app.profile_writes.unconfirmed.contains_key(&bad.id));
    assert_eq!(app.store.load(&ok.id).unwrap().title, "written");
    app.store
        .update_meta(&ok.id, |row| row.rename("outside", now_unix()))
        .unwrap();
    std::fs::write(file, original).unwrap();
    app.composer = "unrelated draft".into();
    app.persist_drafts();
    drain_profile(&mut app, &ctx);
    assert_eq!(app.profile_writes.unconfirmed.len(), 1);
    app.rename_session(&bad.id, "after failure");
    app.shutdown();
    let saved = app.store.load(&bad.id).unwrap();
    assert!(saved.pinned);
    assert_eq!(saved.title, "after failure");
    assert_eq!(app.store.load(&ok.id).unwrap().title, "outside");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn unindexed_navigation_never_blocks_or_overtakes_a_newer_choice() {
    let (mut app, root) = test_app("session-navigation");
    let pending = app.store.create("work").unwrap();
    let other = app.store.create("other").unwrap();
    app.index_session(other.clone());
    app.open_session(&pending.id);
    assert!(app.session_navigation.pending());
    app.open_session(&other.id);
    assert!(!app.session_navigation.pending());
    assert_eq!(app.current_meta().unwrap().id, other.id);
    app.open_session(&pending.id);
    finish_navigation(&mut app);
    assert_eq!(app.current_meta().unwrap().id, pending.id);
    app.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn reselecting_the_active_conversation_preserves_the_reading_and_edit_state() {
    let (mut app, root) = test_app("active-session");
    let meta = app.store.create("work").unwrap();
    let id = meta.id.clone();
    app.index_session(meta);
    app.open_session(&id);
    app.conversation_scroll_override = Some(175.5);
    app.conversation_scroll_to_bottom = false;
    app.conversation_ui.open_rise = false;
    app.focus_composer = false;
    app.nav_open = true;
    app.composer = "keep 🦀".into();
    let revision = app.view_items_revision;
    app.open_session(&id);
    assert!(app.focus_composer && !app.nav_open);
    assert_eq!(app.view_items_revision, revision);
    assert_eq!(app.conversation_scroll_override, Some(175.5));
    assert!(!app.conversation_scroll_to_bottom && !app.conversation_ui.open_rise);
    assert_eq!(app.composer, "keep 🦀");
    app.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn changing_only_effort_keeps_the_latest_connection_and_pending_rename() {
    let (mut app, root) = test_app("effort-edit");
    let mut meta = app.store.create("work").unwrap();
    meta.model = Some("model".into());
    meta.provider = Some("provider".into());
    let id = &meta.id;
    app.index_session(meta.clone());
    app.open_session(id);
    app.rename_session(id, "queued");
    meta.connection = Some(barehand_core::session::SessionConnection {
        id: "provider".into(),
        base_url: "https://new.invalid/v1".into(),
        ..Default::default()
    });
    app.store.save_meta(&meta).unwrap();
    app.pending_picker_model = Some(PendingPickerModel {
        provider: "provider".into(),
        model: "model".into(),
        effort: Some("high".into()),
    });
    app.commit_pending_picker_model();
    let row = app.current_meta().unwrap();
    assert_eq!(row.title, "queued");
    assert_eq!(row.connection, meta.connection);
    assert_eq!(row.effort.as_deref(), Some("high"));
    app.shutdown();
    let row = app.store.load(id).unwrap();
    assert_eq!(row.title, "queued");
    assert_eq!(row.connection, meta.connection);
    assert_eq!(row.effort.as_deref(), Some("high"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn restoring_from_archive_respects_newer_navigation() {
    let (mut app, root) = test_app("archive-navigation");
    let ctx = Context::default();
    let archived = app.store.create("work").unwrap();
    let other = app.store.create("work").unwrap();
    app.store
        .update_meta(&archived.id, |meta| {
            meta.archived = true;
            true
        })
        .unwrap();
    app.index_session(other.clone());
    assert!(app.unarchive_session(&ctx, archived.id.clone(), true));
    app.open_session(&other.id);
    finish_transfer(&mut app);
    assert_eq!(app.view_session.as_ref(), Some(&other.id));
    assert!(app.sessions.iter().any(|meta| meta.id == archived.id));
    assert!(app.unarchive_session(&ctx, archived.id.clone(), true));
    finish_transfer(&mut app);
    assert_eq!(app.view_session.as_ref(), Some(&archived.id));
    app.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn already_applied_archive_and_restore_still_synchronize_the_index() {
    let (mut app, root) = test_app("archive-repeat");
    let mut meta = app.store.create("work").unwrap();
    app.index_session(meta.clone());
    app.open_session(&meta.id);
    meta.archived = true;
    app.store.save_meta(&meta).unwrap();
    assert!(app.start_batch(&Context::default(), vec![meta.id.clone()], SessionAction::Archive));
    finish_transfer(&mut app);
    assert!(app.view_new && app.sessions.is_empty());
    meta.archived = false;
    meta.title = "restored elsewhere".into();
    app.store.save_meta(&meta).unwrap();
    assert!(app.unarchive_session(&Context::default(), meta.id.clone(), false));
    finish_transfer(&mut app);
    assert!(app.unarchive_session(&Context::default(), meta.id.clone(), false));
    finish_transfer(&mut app);
    assert_eq!(app.sessions, [meta]);
    app.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn archiving_and_restoring_never_publishes_an_obsolete_row() {
    let (mut app, root) = test_app("archive-meta");
    let meta = app.store.create("work").unwrap();
    let id = &meta.id;
    app.index_session(meta.clone());
    app.store
        .update_meta(id, |row| row.rename("outside", now_unix()))
        .unwrap();
    app.pin_sessions(vec![id.clone()], true);
    assert!(app.start_batch(&Context::default(), vec![id.clone()], SessionAction::Archive));
    finish_transfer(&mut app);
    assert!(app.sessions.iter().all(|m| m.id != *id));
    let row = app.store.load(id).unwrap();
    assert!(row.archived);
    assert_eq!(row.title, "outside");
    assert!(app.unarchive_session(&Context::default(), id.clone(), false));
    finish_transfer(&mut app);
    let restored = app.sessions.iter().find(|m| m.id == *id).unwrap();
    assert!(restored.pinned && !restored.archived);
    assert_eq!(restored.title, "outside");
    app.shutdown();
    assert!(app.store.load(id).unwrap().pinned);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn delayed_activity_writes_keep_a_newer_title_and_never_resurrect_deleted_metadata() {
    let (mut app, root) = test_app("late-activity");
    let mut meta = app.store.create("work").unwrap();
    let deleted = app.store.create("work").unwrap();
    let newer = meta.updated + 60.0;
    app.profile_writes.edits.entry(meta.id.clone()).or_default().updated = Some(newer);
    app.profile_writes.edits.entry(deleted.id.clone()).or_default().updated = Some(newer);
    meta.title = "newer name".into();
    app.store.save_meta(&meta).unwrap();
    app.store.trash(&deleted.id).unwrap();
    app.flush_profile(&Context::default());
    app.profile_writes.edits.entry(meta.id.clone()).or_default().updated = Some(newer - 10.0);
    app.shutdown();
    let saved = app.store.load(&meta.id).unwrap();
    assert_eq!(saved.title, "newer name");
    assert_eq!(saved.updated, newer);
    assert!(!app.store.files(&deleted.id).unwrap().dir.exists());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn per_message_titles_ignore_stale_jobs_merge_pending_results_and_keep_manual_names() {
    let (mut app, root) = test_app("titles-order");
    app.cfg.auto_titles = AutoTitles::PerMessage;
    let mut meta = app.store.create(".").unwrap();
    meta.title = "Initial".into();
    meta.title_source = TitleSource::Fallback;
    app.store.save_meta(&meta).unwrap();
    app.index_session(meta.clone());
    let old = CancelToken::new();
    let current = CancelToken::new();
    app.title_workers.insert(meta.id.clone(), current.clone());
    app.finish_title(&meta.id, "Initial".into(), &old, Some("Stale".into()));
    assert!(app.title_workers.contains_key(&meta.id));
    app.finish_title(&meta.id, "Initial".into(), &current, Some("Fresh".into()));
    app.apply_auto_title(&meta.id, "Fresh".into(), "Freshest".into());
    assert!(app.sessions.iter().any(|s| s.id == meta.id && s.title == "Freshest"));
    app.shutdown();
    let saved = app.store.load(&meta.id).unwrap();
    assert_eq!(saved.title, "Freshest");
    assert_eq!(saved.title_source, TitleSource::Generated);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_manual_rename_to_the_same_text_locks_the_title_and_cancels_the_worker() {
    let (mut app, root) = test_app("titles-manual-same");
    app.cfg.auto_titles = AutoTitles::PerMessage;
    let mut meta = app.store.create(".").unwrap();
    meta.title = "Same".into();
    meta.title_source = TitleSource::Generated;
    app.store.save_meta(&meta).unwrap();
    app.index_session(meta.clone());
    let cancel = CancelToken::new();
    app.title_workers.insert(meta.id.clone(), cancel.clone());
    app.rename_session(&meta.id, "Same");
    assert!(cancel.is_cancelled());
    app.finish_title(&meta.id, "Same".into(), &cancel, Some("Changed".into()));
    app.shutdown();
    let saved = app.store.load(&meta.id).unwrap();
    assert_eq!(saved.title, "Same");
    assert_eq!(saved.title_source, TitleSource::Manual);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_automatic_title_waits_for_the_writer_and_never_replaces_a_manual_edit() {
    let (mut app, root) = test_app("deferred-title");
    app.cfg.auto_titles = AutoTitles::FirstMessage;
    let mut ids = Vec::new();
    for _ in 0..2 {
        let mut meta = app.store.create("work").unwrap();
        meta.title_source = TitleSource::Fallback;
        app.store.save_meta(&meta).unwrap();
        app.index_session(meta.clone());
        app.apply_auto_title(&meta.id, meta.title.clone(), "generated".into());
        assert_eq!(app.store.load(&meta.id).unwrap().title, meta.title);
        ids.push(meta.id);
    }
    app.rename_session(&ids[0], "manual");
    app.shutdown();
    assert_eq!(app.store.load(&ids[0]).unwrap().title, "manual");
    assert_eq!(app.store.load(&ids[1]).unwrap().title, "generated");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn idle_profile_skips_empty_saves_but_a_cleared_draft_stays_cleared_on_exit() {
    let (mut app, root) = test_app("empty-profile");
    let ctx = Context::default();
    app.remember_view();
    app.persist_drafts();
    app.flush_profile(&ctx);
    assert!(app.profile_writes.pending.is_none());
    app.composer = "temporary".into();
    app.persist_drafts();
    app.flush_profile(&ctx);
    assert!(app.profile_writes.pending.is_some());
    app.composer.clear();
    app.shutdown();
    assert!(crate::drafts::load(&app.drafts_path()).is_empty());
    assert!(!app.ui_state_path().exists());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn shutdown_orders_the_final_config_and_draft_after_a_pending_write() {
    let (mut app, root) = test_app("profile-order");
    let ctx = Context::default();
    app.cfg.editor = "initial".into();
    app.composer = "old".into();
    app.save_config();
    app.persist_drafts();
    assert!(!app.paths.config_file().exists(), "save requests only mark dirty state");
    app.flush_profile(&ctx);
    assert!(app.profile_writes.pending.is_some());
    app.cfg.editor = "last".into();
    app.composer = "new".into();
    app.save_config();
    app.shutdown();
    assert_eq!(Config::load(&app.paths).unwrap().editor, "last");
    assert_eq!(
        std::fs::read(app.paths.config_file()).unwrap(),
        std::fs::read(crate::config_health::backup_file(&app.paths)).unwrap()
    );
    assert_eq!(crate::drafts::load(&app.drafts_path())[""].text, "new");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn exiting_keeps_queued_followups_in_their_draft_and_leaves_in_flight_steers_out() {
    let (mut app, root) = test_app("shutdown-outbox");
    let meta = app.store.create("C:\\work").unwrap();
    app.index_session(meta.clone());
    let audio = outbox::WaitingAttachment::Audio(attachments::PendingAudio {
        name: "clip.wav".to_owned(),
        size: 3,
        extension: "wav".to_owned(),
        format: "wav".to_owned(),
        mime: "audio/wav".to_owned(),
        path: PathBuf::from("C:\\work\\clip.wav"),
    });
    app.waiting.insert(
        meta.id.clone(),
        vec![
            outbox::WaitingMessage {
                id: 1,
                text: "first".to_owned(),
                mode: outbox::WaitingMode::Queue,
                attachments: vec![audio],
            },
            outbox::WaitingMessage {
                id: 2,
                text: "second".to_owned(),
                mode: outbox::WaitingMode::Queue,
                attachments: Vec::new(),
            },
            outbox::WaitingMessage {
                id: 3,
                text: "steered".to_owned(),
                mode: outbox::WaitingMode::Steer,
                attachments: Vec::new(),
            },
        ],
    );
    app.shutdown();
    let stored = crate::drafts::load(&app.drafts_path());
    let draft = stored.get(&meta.id).expect("the queued follow-ups are in the draft");
    assert_eq!(
        draft.text, "first\nsecond",
        "queued in order, the in-flight steer left out"
    );
    assert!(
        matches!(draft.files.as_slice(), [crate::drafts::StoredFile::Audio { name, mime, .. }] if name == "clip.wav" && mime == "audio/wav"),
        "the clip keeps its audio type: {:?}",
        draft.files
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn draft_snapshots_keep_text_and_files_only() {
    let file = attachments::PendingAttachment {
        id: 1,
        kind: attachments::PendingKind::File(attachments::PendingFile {
            name: "notes.md".to_owned(),
            size: 4,
            content: attachments::PendingFileContent::Text("text".to_owned(), None),
        }),
    };
    let snapshot = store_draft("hello", &[file]).unwrap();
    assert_eq!(snapshot.text, "hello");
    assert_eq!(snapshot.files.len(), 1);
    let mut next_id = 7;
    let draft = restore_stored_draft(snapshot, &mut next_id, None).unwrap();
    assert_eq!(draft.text, "hello");
    assert_eq!(draft.attachments.len(), 1);
    assert_eq!(next_id, 8);
    let attachments::PendingKind::File(restored) = &draft.attachments[0].kind else {
        panic!("expected a file");
    };
    assert_eq!(restored.name, "notes.md");
    assert!(matches!(
        restored.content,
        attachments::PendingFileContent::Text(ref text, None) if text == "text"
    ));
    assert!(store_draft("", &[]).is_none());
    let missing = crate::drafts::StoredDraft {
        text: "kept".to_owned(),
        files: vec![crate::drafts::StoredFile::Path {
            name: "gone.csv".to_owned(),
            size: 1,
            path: "C:\\barehand\\a-file-that-does-not-exist.csv".to_owned(),
        }],
    };
    let restored = restore_stored_draft(missing, &mut next_id, None).unwrap();
    assert_eq!(restored.text, "kept");
    assert!(restored.attachments.is_empty());
}

#[test]
fn menubar_uses_recency_then_id_regardless_of_badges() {
    let row = |id: &str, busy, unread, draft, updated| MenubarSession {
        id: id.to_owned(),
        title: id.to_owned(),
        updated,
        busy,
        unread,
        failed: false,
        draft,
        pinned: false,
    };
    let mut rows = [
        row("rest", false, false, false, 100.0),
        row("draft", false, false, true, 1.0),
        row("unread", false, true, false, 1.0),
        row("busy", true, false, false, 1.0),
    ];
    rows.sort_unstable_by(MenubarSession::order);
    let order: Vec<&str> = rows.iter().map(|row| row.id.as_str()).collect();
    assert_eq!(order, ["rest", "busy", "draft", "unread"]);
}

#[test]
fn menubar_and_activity_share_one_index_until_rows_or_badges_change() {
    let (mut app, root) = test_app("badge-cache");
    let first = app.store.create("work").unwrap();
    let second = app.store.create("work").unwrap();
    app.index_session(first.clone());
    app.index_session(second.clone());
    assert_eq!(overlays::activity_counts(&mut app), (0, 0));
    app.mark_sessions_unread(vec![first.id.clone()]);
    assert_eq!(overlays::activity_counts(&mut app), (0, 1));
    app.mark_sessions_unread(vec![second.id.clone()]);
    assert_eq!(overlays::activity_counts(&mut app), (0, 2));
    assert!(app.start_batch(&Context::default(), vec![first.id.clone()], SessionAction::Archive));
    finish_transfer(&mut app);
    assert_eq!(overlays::activity_counts(&mut app), (0, 1));
    app.clear_session_unread(&second.id);
    assert_eq!(overlays::activity_counts(&mut app), (0, 0));
    assert_eq!(relative_when(59.0, Language::Chinese).to_string(), "刚刚");
    assert_eq!(relative_when(60.0, Language::Chinese).to_string(), "1分钟");
    assert_eq!(relative_when(3_600.0, Language::English).to_string(), "1h");
    assert_eq!(relative_when(604_800.0, Language::Chinese).to_string(), "1周");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn folded_conversations_prioritize_working_over_unread() {
    let row = |id: &str, busy, unread| MenubarSession {
        id: id.to_owned(),
        title: id.to_owned(),
        updated: 1.0,
        busy,
        unread,
        failed: false,
        draft: false,
        pinned: false,
    };
    let rows = vec![
        row("working", true, false),
        row("finished", false, true),
        row("rest", false, false),
    ];
    assert_eq!(conversations_activity(&rows), (1, 1));
    let rows = vec![row("finished", false, true), row("also", false, true)];
    assert_eq!(conversations_activity(&rows), (0, 2));
}

#[test]
fn last_folder_matches_only_a_configured_project_even_if_temporarily_offline() {
    let root = test_app_root("last-folder");
    let projects = vec![Project {
        name: "work".to_owned(),
        path: root.to_string_lossy().into_owned(),
    }];
    assert_eq!(
        projects::by_path(&projects, &root.to_string_lossy()),
        Some(&projects[0])
    );
    assert_eq!(projects::by_path(&projects, "C:\\barehand\\missing-folder"), None);
    let _ = std::fs::remove_dir_all(root);
    assert_eq!(projects::by_path(&projects, &projects[0].path), Some(&projects[0]));
}

#[test]
fn workbench_paths_follow_new_projects_and_two_conversations_in_one_folder() {
    let (mut app, root) = test_app("bound-paths");
    let path = root.to_string_lossy().into_owned();
    app.cfg.projects.push(Project {
        name: "root".into(),
        path: path.clone(),
    });
    app.new_conversation_in_project(path.clone());
    app.refresh_view_paths();
    assert_eq!(app.view_paths.cwd.as_deref(), Some(root.as_path()));
    assert!(app.view_paths.images.parent().is_none());
    for _ in 0..2 {
        let meta = app.store.create(&path).unwrap();
        app.index_session(meta.clone());
        app.view_session = Some(meta.id.clone());
        app.view_new = false;
        app.refresh_view_paths();
        assert!(app.view_paths.terminal.is_empty());
        assert_eq!(
            app.view_paths.images.parent(),
            Some(app.paths.session_dir(&meta.id).unwrap().as_path())
        );
        app.view_paths.terminal.push_str("bound");
        app.refresh_view_paths();
        assert_eq!(app.view_paths.terminal, "bound");
    }
    app.new_conversation();
    app.refresh_view_paths();
    assert!(app.view_paths.images.parent().is_none());
    assert!(app.view_paths.cwd.is_none() && app.view_paths.terminal.is_empty());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn archived_session_belongs_by_verified_folder_not_by_reused_name() {
    // A saved label whose folder is a different place (a removed folder re-added with the
    // same basename) must not pull the conversation into the new project.
    let by_name = SessionMeta {
        id: "named".to_owned(),
        cwd: "D:\\B\\Demo".to_owned(),
        project: Some("Demo".to_owned()),
        ..SessionMeta::default()
    };
    assert!(!session_belongs_to_project(&by_name, "Demo", "D:\\A\\Demo"));
    // The same conversation (or a subfolder of the project) belongs by folder.
    assert!(session_belongs_to_project(&by_name, "Demo", "D:\\B\\Demo"));
    let in_subfolder = SessionMeta {
        id: "sub".to_owned(),
        cwd: "D:\\B\\Demo\\packages\\app".to_owned(),
        project: None,
        ..SessionMeta::default()
    };
    assert!(session_belongs_to_project(&in_subfolder, "Demo", "D:\\B\\Demo"));
    assert!(!session_belongs_to_project(&in_subfolder, "Demo", "D:\\B\\De"));
    // A label with no folder at all to compare is still honored.
    let label_only = SessionMeta {
        id: "label".to_owned(),
        cwd: String::new(),
        project: Some("Work".to_owned()),
        ..SessionMeta::default()
    };
    assert!(session_belongs_to_project(&label_only, "Work", "C:\\work"));
    assert!(!session_belongs_to_project(&label_only, "Other", "C:\\work"));
}

#[test]
fn removing_a_project_detaches_archived_sessions_before_a_same_named_folder_is_added() {
    let root = test_app_root("project-reuse");
    let a = root.join("A").join("Demo");
    let b = root.join("B").join("Demo");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    let ctx = Context::default();
    let paths = Paths::rooted(root.join("data"));
    let store = SessionStore::new(paths.clone());
    let mut archived = store.create(&a.to_string_lossy()).unwrap();
    archived.project = Some("Demo".to_owned());
    archived.archived = true;
    store.save_meta(&archived).unwrap();
    let mut config = Config::default();
    config.projects.push(Project {
        name: "Demo".to_owned(),
        path: a.to_string_lossy().into_owned(),
    });
    let mut app = App::new(&ctx, paths, config, false, shared_test_event_proxy(), None);
    // The archived conversation is not in the live index, but belongs to A\Demo by folder.
    assert!(!app.sessions.iter().any(|session| session.id == archived.id));
    assert!(session_belongs_to_project(&archived, "Demo", &a.to_string_lossy()));
    app.remove_project(&ctx, &a.to_string_lossy());
    assert!(!app.confirm_close(), "metadata writes must finish before exit");
    // The detach runs on a worker; wait for it to land.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !app.project_detach.is_empty() {
        app.poll_project_detach();
        assert!(std::time::Instant::now() < deadline, "the detach worker timed out");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    // Removing the project cleared the archived label on disk.
    let after = store.load(&archived.id).unwrap();
    assert!(after.archived);
    assert_eq!(after.project, None, "archived metadata must be detached on remove");
    // Adding B\Demo must not adopt the archived A conversation.
    app.check_project(&ctx, b.clone(), ProjectAction::Add);
    finish_project_check(&mut app, &ctx);
    assert!(app.cfg.projects.iter().any(|p| Path::new(&p.path) == b));
    let listed = store.list().unwrap();
    let row = listed.iter().find(|session| session.id == archived.id).unwrap();
    assert!(!session_belongs_to_project(row, "Demo", &b.to_string_lossy()));
    assert!(session_belongs_to_project(row, "Demo", &a.to_string_lossy()));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn new_drafts_follow_the_visible_folder_across_navigation_and_restart() {
    let (mut app, root) = test_app("project-drafts");
    let ctx = Context::default();
    let [a, b] = ["A", "B"].map(|parent| {
        let dir = root.join(parent).join("Demo");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.to_string_lossy().into_owned();
        app.cfg.projects.push(Project {
            path: path.clone(),
            name: parent.into(),
        });
        app.rename_project(&path, "Shared");
        path
    });
    app.composer = "loose".into();
    app.new_conversation_in_project(a.clone());
    assert!(app.composer.is_empty());
    app.composer = "first".into();
    app.composer_attachments.push(attachments::PendingAttachment {
        id: 7,
        kind: attachments::PendingKind::File(attachments::PendingFile {
            name: "first.txt".into(),
            size: 4,
            content: attachments::PendingFileContent::Text("only".into(), None),
        }),
    });
    app.new_conversation_in_project(b.clone());
    assert!(app.composer.is_empty() && app.composer_attachments.is_empty());
    app.composer = "second".into();
    let session = app.store.create(&a).unwrap();
    app.index_session(session.clone());
    app.open_session(&session.id);
    app.composer = "existing".into();
    app.check_project(&ctx, PathBuf::from(&b), ProjectAction::Open);
    app.new_conversation_like_current(&ctx);
    finish_project_check(&mut app, &ctx);
    assert_eq!(app.current_folder(), Some(a.as_str()));
    assert_eq!(app.composer, "first");
    assert_eq!(app.composer_attachments[0].id, 7);
    app.shutdown();
    let mut restored = App::new(
        &ctx,
        app.paths.clone(),
        app.cfg.clone(),
        false,
        shared_test_event_proxy(),
        None,
    );
    assert_eq!(restored.pending_label(), Some("Shared"));
    assert_eq!(restored.composer, "first");
    assert_eq!(restored.draft_files.pending[&a].len(), 1);
    assert_eq!(restored.drafts[&session.id].text, "existing");
    restored.new_conversation_in_project(b.clone());
    assert_eq!(restored.composer, "second");
    restored.new_conversation();
    assert_eq!(restored.composer, "loose");
    restored.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn project_rename_is_searchable_without_rewriting_history_or_another_folder() {
    let (mut app, root) = test_app("alias-search");
    let path = root.join("Demo").to_string_lossy().into_owned();
    app.cfg.projects.push(Project {
        name: "Demo".into(),
        path: path.clone(),
    });
    let mut session = app.store.create(&path).unwrap();
    session.project = Some("Demo".into());
    session.archived = true;
    app.store.save_meta(&session).unwrap();
    app.rename_project(&path, "  新名字  ");
    assert_eq!(app.cfg.projects[0].name, "Demo");
    assert_eq!(app.store.load(&session.id).unwrap().project.as_deref(), Some("Demo"));
    for query in ["新名字", "demo"] {
        assert_eq!(
            filtered_menubar_projects(&app.cfg.projects, query, &app.ui_state).len(),
            1
        );
        for projects in [&app.cfg.projects[..], &[]] {
            let rows = filter_menubar_sessions(
                std::slice::from_ref(&session),
                projects,
                &[],
                query,
                &app.ui_state,
                Language::English,
            );
            assert_eq!(rows[0].id, session.id);
            assert!(rows[0].detail.contains("新名字"));
        }
    }
    app.rename_project(&path, "  ");
    assert!(app.ui_state.project_names.is_empty());
    app.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn project_check_preserves_newer_navigation_and_revalidates_grown_catalogues() {
    let (mut app, root) = test_app("project-worker");
    let ctx = Context::default();
    let path = root.join("Demo");
    std::fs::create_dir(&path).unwrap();
    app.check_project(&ctx, path.clone(), ProjectAction::Open);
    app.cfg.projects.push(Project {
        path: path.to_string_lossy().into_owned(),
        name: "already here".into(),
    });
    app.new_conversation();
    app.composer = "do not switch folders".into();
    finish_project_check(&mut app, &ctx);
    assert!(app.pending_folder.is_none());
    assert_eq!(app.composer, "do not switch folders");
    assert_eq!(app.cfg.projects.len(), 1);
    app.check_project(&ctx, path, ProjectAction::Open);
    finish_project_check(&mut app, &ctx);
    assert_eq!(app.pending_label(), Some("already here"));
    assert_eq!(app.cfg.projects.len(), 1);
    app.check_project(&ctx, root.join("missing"), ProjectAction::Add);
    finish_project_check(&mut app, &ctx);
    assert_eq!(app.cfg.projects.len(), 1);
    let _ = std::fs::remove_dir_all(root);
}

fn finish_project_check(app: &mut App, ctx: &Context) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while app.project_check.is_some() {
        app.poll_project_check(ctx);
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
}

#[test]
fn reply_menu_prefers_workspace_then_session_and_cancels_on_navigation() {
    let (mut app, root) = test_app("relative-link");
    let ctx = Context::default();
    let session = app.paths.session_dir("current").unwrap();
    std::fs::create_dir_all(&session).unwrap();
    app.sessions.push(SessionMeta {
        id: "current".into(),
        cwd: root.display().to_string(),
        ..Default::default()
    });
    app.view_session = Some("current".into());
    let target = |dir: &Path| LinkTarget::Local {
        path: dir.join("report.md"),
        explicit: false,
    };
    let request = LinkMenuRequest {
        target: target(&root),
        anchor: Pos2::ZERO,
    };
    std::fs::write(session.join("report.md"), "session").unwrap();
    for expected in [&session, &root] {
        std::fs::write(expected.join("report.md"), "report").unwrap();
        app.request_link_menu(&ctx, request.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        let reply = loop {
            if let Some(link) = app.reply_link.take() {
                break link;
            }
            assert!(app.reply_link.pending() && Instant::now() < deadline);
            thread::yield_now();
        };
        let (reply, url) = reply;
        assert_eq!(reply.target, target(expected));
        let url = url.expect("the resolved report is a previewable file");
        assert_eq!(
            barehand_platform::system::file_path(&url).unwrap(),
            expected.join("report.md")
        );
    }
    app.request_link_menu(&ctx, request);
    app.new_conversation();
    assert!(!app.reply_link.pending());
    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn local_file_and_directory_menus_preserve_the_target() {
    use crate::gui::context_menu::ContextRow;
    let (mut app, root) = test_app("local-link");
    let ctx = Context::default();
    app.cfg.language = Language::English;
    let folder = root.join("folder with spaces");
    std::fs::create_dir_all(&folder).unwrap();
    for path in [folder.join("程序.ExE"), folder] {
        let target = LinkTarget::Local {
            path: path.clone(),
            explicit: true,
        };
        app.open_link_menu(
            &ctx,
            LinkMenuRequest {
                target: target.clone(),
                anchor: Pos2::ZERO,
            },
            None,
        );
        let menu = app.context_menu.take().unwrap();
        let action = |label: &str| {
            menu.rows.iter().find_map(|row| match row {
                ContextRow::Item(item) if item.label == label => item.action.as_ref(),
                _ => None,
            })
        };
        assert!(
            matches!(action("Show in Explorer"), Some(ContextAction::RevealFileLocation { path: reveal, explicit: true }) if *reveal == path)
        );
        assert!(
            matches!(action("Open in default app"), Some(ContextAction::OpenLinkExternal(link)) if *link == target)
        );
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn explorer_capacity_is_checked_before_another_resolver_starts() {
    let (mut app, root) = test_app("reveal-cap");
    let ctx = Context::default();
    let (started, rx) = mpsc::channel();
    for i in 0..9 {
        let started = started.clone();
        app.start_shell_action(&ctx, move |_| {
            started.send(i).unwrap();
            Err("test only".to_owned())
        });
    }
    drop(started);
    let mut calls: Vec<_> = rx.into_iter().collect();
    calls.sort_unstable();
    assert_eq!(calls, (0..8).collect::<Vec<_>>());
    let deadline = Instant::now() + Duration::from_secs(5);
    while !app.shell_actions.is_empty() {
        app.poll_shell_actions();
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn new_draft_checks_descendants_off_thread_and_cannot_steal_newer_navigation() {
    let (mut app, root) = test_app("draft-descendant");
    let ctx = Context::default();
    let cwd = root.join("project").join("sub");
    std::fs::create_dir_all(&cwd).unwrap();
    let project = cwd.parent().unwrap().to_string_lossy().into_owned();
    app.cfg.projects.push(Project {
        name: "Demo".into(),
        path: project.clone(),
    });
    let session = app.store.create(&cwd.to_string_lossy()).unwrap();
    app.index_session(session.clone());
    app.open_session(&session.id);
    app.new_conversation_like_current(&ctx);
    assert!(app.project_navigation.is_some());
    assert_eq!(app.view_session.as_deref(), Some(session.id.as_str()));
    app.new_conversation();
    app.composer = "newer draft".into();
    app.poll_project_navigation();
    assert!(app.project_navigation.is_none());
    assert!(app.pending_folder.is_none());
    assert_eq!(app.composer, "newer draft");
    let finish = |app: &mut App| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.project_navigation.is_some() {
            app.poll_project_navigation();
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
    };
    app.open_session(&session.id);
    app.new_conversation_like_current(&ctx);
    finish(&mut app);
    assert_eq!(app.pending_folder.as_deref(), Some(project.as_str()));
    app.open_session(&session.id);
    app.new_conversation_like_current(&ctx);
    app.cfg.projects.clear();
    finish(&mut app);
    assert_eq!(app.view_session.as_deref(), Some(session.id.as_str()));
    app.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn new_conversation_like_current_does_not_trust_a_reused_project_name() {
    let root = test_app_root("like-current");
    let b = root.join("B").join("Demo");
    std::fs::create_dir_all(&b).unwrap();
    let paths = Paths::rooted(root.join("data"));
    let store = SessionStore::new(paths.clone());
    let mut meta = store.create("D:\\A\\Demo").unwrap();
    meta.project = Some("Demo".to_owned());
    store.save_meta(&meta).unwrap();
    let mut config = Config::default();
    config.projects.push(Project {
        name: "Demo".to_owned(),
        path: b.to_string_lossy().into_owned(),
    });
    let ctx = Context::default();
    let mut app = App::new(&ctx, paths, config, false, shared_test_event_proxy(), None);
    app.open_session(&meta.id);
    app.new_conversation_like_current(&ctx);
    assert!(app.view_new);
    assert_eq!(app.pending_folder, None, "stale name must not start in B\\Demo");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn composer_highlights_only_for_drags_over_its_own_surface() {
    assert!(composer_drop_highlight(true, false));
    assert!(!composer_drop_highlight(false, false));
    assert!(!composer_drop_highlight(true, true));
}

#[test]
fn queued_file_attachments_become_part_of_the_next_prompt() {
    let message = outbox::WaitingMessage {
        id: 7,
        text: "look".to_owned(),
        mode: outbox::WaitingMode::Queue,
        attachments: vec![
            outbox::WaitingAttachment::Image {
                name: "photo.png".to_owned(),
                stored: "0001.png".to_owned(),
            },
            outbox::WaitingAttachment::File(attachments::PendingFile {
                name: "notes.md".to_owned(),
                size: 2,
                content: attachments::PendingFileContent::Text("hi".to_owned(), None),
            }),
            outbox::WaitingAttachment::File(attachments::PendingFile {
                name: "report.pdf".to_owned(),
                size: 0,
                content: attachments::PendingFileContent::Path(PathBuf::from(r"C:\work\report.pdf")),
            }),
        ],
    };
    let expected = format!(
        "look\n\n{}\n\n{}",
        attachments::file_block("notes.md", "hi"),
        attachments::quote_path(Path::new(r"C:\work\report.pdf"))
    );
    assert_eq!(queued_outgoing_text(&message, false), expected);
    let image_only = outbox::WaitingMessage {
        id: 8,
        text: String::new(),
        mode: outbox::WaitingMode::Queue,
        attachments: vec![outbox::WaitingAttachment::Image {
            name: "photo.png".to_owned(),
            stored: "0001.png".to_owned(),
        }],
    };
    assert_eq!(queued_outgoing_text(&image_only, false), "");
}

#[test]
fn menubar_filter_matches_titles_projects_and_archived_content() {
    let root = test_app_root("menubar-filter");
    let work = root.join("Work");
    std::fs::create_dir_all(&work).unwrap();
    let projects = vec![Project {
        name: "Work".to_owned(),
        path: work.to_string_lossy().into_owned(),
    }];
    let sessions = vec![
        SessionMeta {
            id: "1".to_owned(),
            title: "Fix login".to_owned(),
            project: Some("Work".to_owned()),
            updated: 3.0,
            ..SessionMeta::default()
        },
        SessionMeta {
            id: "2".to_owned(),
            title: "Other".to_owned(),
            project: Some("Site".to_owned()),
            archived: true,
            updated: 2.0,
            ..SessionMeta::default()
        },
        SessionMeta {
            id: "3".to_owned(),
            title: "Notes".to_owned(),
            archived: true,
            updated: 1.0,
            ..SessionMeta::default()
        },
    ];
    let hits = vec![ContentHit {
        session_id: "3".to_owned(),
        line: "the needle appears".to_owned(),
    }];
    let labels = crate::ui_state::UiState::default();
    let titles = |query: &str| -> Vec<String> {
        filter_menubar_sessions(
            &sessions,
            &projects,
            if query == "needle" { &hits } else { &[] },
            query,
            &labels,
            Language::English,
        )
        .into_iter()
        .map(|row| row.id)
        .collect()
    };
    assert_eq!(titles("login"), vec!["1"]);
    assert_eq!(titles("work"), vec!["1"]);
    assert_eq!(titles("site"), vec!["2"]);
    assert_eq!(titles("needle"), vec!["3"]);
    assert!(titles("missing").is_empty());
    let archived = filter_menubar_sessions(&sessions, &projects, &hits, "needle", &labels, Language::English);
    assert!(archived[0].detail.contains("archived"));
    assert!(archived[0].detail.contains("the needle appears"));
    let chinese = filter_menubar_sessions(&sessions, &projects, &hits, "needle", &labels, Language::Chinese);
    assert_eq!(chinese[0].detail, "已归档 · the needle appears");
    let clipped = [ContentHit {
        session_id: "3".into(),
        line: "a clipped preview…".into(),
    }];
    assert_eq!(
        filter_menubar_sessions(
            &sessions,
            &projects,
            &clipped,
            "a very long search query",
            &labels,
            Language::English
        )[0]
        .id,
        "3"
    );
    assert_eq!(
        filtered_menubar_projects(&projects, "work", &labels)
            .iter()
            .map(|project| project.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Work"]
    );
    assert!(filtered_menubar_projects(&projects, "gone", &labels).is_empty());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn overlay_focus_depends_on_layer_not_on_the_covered_rectangle() {
    let ctx = Context::default();
    let id = Id::unique("underlay");
    let layer = menubar_overlay_layer();
    let rect = Rect::from_min_size(Pos2::ZERO, Vec2::splat(100.0));
    ctx.run_ui(Default::default(), |ui| {
        ui.interact(rect, id, Sense::click());
        ctx.memory_mut(|m| {
            m.areas_mut().set_state(
                layer,
                egui::AreaState {
                    pivot_pos: Some(rect.min),
                    pivot: egui::Align2::LEFT_TOP,
                    size: Some(rect.size()),
                    interactable: true,
                    last_became_visible_at: Some(0.0),
                },
            )
        });
        assert!(!focus_on_layer(&ctx, id, layer));
        assert!(focus_on_layer(&ctx, id, ui.layer_id()));
    })
    .drop_without_applying_deltas();
}

#[test]
fn overlay_menu_owns_its_remapped_toggle_but_not_other_shortcuts_or_desktop_preferences() {
    let (mut app, root) = test_app("menu-remap");
    let ctx = Context::default();
    app.cfg.shortcuts.insert("menubar".into(), "Ctrl+Shift+B".into());
    app.cfg.window.menubar_visible = false;
    app.focus_composer = true;
    app.workbench.open = true;
    let press = |app: &mut App, key, repeat| {
        ctx.input_mut(|input| {
            input.events = vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat,
                modifiers: if key == egui::Key::B {
                    egui::Modifiers::CTRL | egui::Modifiers::SHIFT
                } else {
                    egui::Modifiers::CTRL
                },
            }]
        });
        app.handle_shortcuts(&ctx, OVERLAY_WIDTH);
    };
    press(&mut app, egui::Key::B, false);
    assert!(app.nav_open && !app.focus_composer && !app.workbench.open);
    press(&mut app, egui::Key::B, true);
    assert!(app.nav_open);
    press(&mut app, egui::Key::N, false);
    assert!(ctx.input(|input| input.key_pressed(egui::Key::N)));
    press(&mut app, egui::Key::B, false);
    assert!(!app.nav_open && !app.cfg.window.menubar_visible);
    app.cfg.window.menubar_visible = true;
    app.workbench.open = true;
    app.toggle_menubar(SINGLE_DOCK_WIDTH);
    assert!(!app.workbench.open && app.cfg.window.menubar_visible);
    app.workbench.open = true;
    app.show_menubar(SINGLE_DOCK_WIDTH + 1.0);
    assert!(app.workbench.open);
    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn narrow_navigation_never_consumes_the_reading_column() {
    for width in [420.0, 720.0, 760.0] {
        for preferred in [false, true] {
            for workbench in [false, true] {
                assert!(!dock_menubar(width, preferred, workbench));
            }
        }
    }
    assert!(dock_menubar(1120.0, true, false));
    assert!(!dock_menubar(1120.0, true, true));
    assert!(dock_menubar(1600.0, true, true));
    assert!(!dock_menubar(1600.0, false, false));
}

#[test]
fn composer_keeps_its_context_menu_over_a_scrolled_reply() {
    let (mut app, root) = test_app("composer-over-log");
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    motion::set_enabled(&ctx, false);
    app.view_new = false;
    app.view_session = Some("overlap".into());
    app.replace_view_items(Arc::new(vec![assistant_reply(&"long reply ".repeat(1200), true, 1.0)]));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 600.0));
    let frame = |app: &mut App, events| {
        app.conversation_scroll_override = Some(0.0);
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| app.draw_session(ui, screen, screen.width()),
        )
        .drop_without_applying_deltas();
    };
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Secondary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    frame(&mut app, vec![]);
    frame(&mut app, vec![]);
    let editor = Id::unique("composer-input");
    let input = ctx.read_response(editor).unwrap().rect.center();
    let reply = screen.center();
    frame(&mut app, vec![button(input, true)]);
    assert_eq!(app.context_menu.as_ref().unwrap().editor, Some(editor));
    frame(&mut app, vec![button(input, false), egui::Event::PointerMoved(reply)]);
    assert_eq!(app.context_menu.take().unwrap().editor, Some(editor));

    let card = editor.with("card");
    let margin = ctx.read_response(card).unwrap().rect.left_center() + Vec2::new(8.0, 0.0);
    frame(&mut app, vec![button(margin, true), button(margin, false)]);
    assert!(ctx.read_response(card).unwrap().secondary_clicked());
    assert_eq!(app.context_menu.take().unwrap().editor, Some(editor));

    frame(
        &mut app,
        vec![
            button(reply, true),
            button(reply, false),
            egui::Event::PointerMoved(input),
        ],
    );
    let menu = app.context_menu.take().unwrap();
    assert_eq!(menu.anchor, reply);
    assert_eq!(menu.editor, None);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn session_log_never_presents_the_old_offset_with_a_new_wrap_width() {
    let (mut app, root) = test_app("log-reflow");
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    motion::set_enabled(&ctx, false);
    app.view_new = false;
    app.view_session = Some("reflow".into());
    app.replace_view_items(Arc::new(
        (0..24)
            .map(|i| ConvItem::User {
                text: format!("{i}: {}", "a message that wraps over several lines. ".repeat(8)),
                images: Vec::new(),
                audio: Vec::new(),
                queued: false,
                user_index: i,
                ts: 0.0,
            })
            .collect(),
    ));
    // The workbench changes the wrap width before the visible edge starts travelling.
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 720.0));
    let frame = |app: &mut App, width| {
        let output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| app.draw_session(ui, screen, width),
        );
        output.drop_without_applying_deltas();
    };
    for _ in 0..3 {
        frame(&mut app, 960.0);
    }
    for width in [520.0, 490.0, 455.0, 730.0, 960.0, 960.0] {
        frame(&mut app, width);
        let bottom = app.conversation_content_height - app.conversation_viewport.unwrap().height();
        assert!(
            (app.conversation_scroll_offset - bottom).abs() < 1.0,
            "wrap width {width}: painted {} but the bottom is {bottom}",
            app.conversation_scroll_offset
        );
    }
    let top = app.conversation_viewport.unwrap().top();
    app.conversation_scroll_override =
        Some(app.conversation_ui.item_top(12).unwrap() - top + app.conversation_scroll_offset);
    for width in [960.0, 960.0, 500.0, 470.0, 430.0, 640.0, 960.0, 960.0] {
        frame(&mut app, width);
        let y = app.conversation_ui.item_top(12).unwrap();
        assert!((y - top).abs() < 1.0, "reader at {width}: {y} vs {top}");
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn workbench_opening_does_not_rewrap_the_log_while_the_menubar_slides() {
    use crate::gui::conversation::log_column;

    let menubar = 264.0;
    let workbench_preferred = 420.0;
    for width in [1280.0, 1320.0, 1600.0] {
        // Closed Workbench: the menu is docked (for these widths).
        let menubar_before = if dock_menubar(width, true, false) { menubar } else { 0.0 };
        let main_before = main_settled_width(width, 0.0, menubar_before);
        let before = log_column(main_before, main_before);
        assert_eq!(
            before.content_width, 760.0,
            "the test widths start with a capped log column ({width})"
        );

        // Open Workbench at or below 1320: the menu leaves as an overlay. Above it, the
        // menubar stays docked. Either way the settled column is still at its 760 px cap.
        let menubar_after = if dock_menubar(width, true, true) { menubar } else { 0.0 };
        let main_after = main_settled_width(
            width,
            workbench_settled_width(width, menubar_after, workbench_preferred),
            menubar_after,
        );
        let after = log_column(main_after, main_after);
        assert_eq!(
            after.content_width, 760.0,
            "opening the Workbench must not move a capped column below its cap ({width})"
        );

        // Walk the menu animation, including the frame where the workbench has already
        // taken its width but the departing menubar still narrows the page. The wrap width
        // must stay at the settled value on every frame.
        let menubar_stays = dock_menubar(width, true, true);
        for progress in [1.0, 0.75, 0.5, 0.25, 0.0] {
            let menubar_layout = if menubar_stays {
                menubar_after
            } else {
                menubar_before * progress
            };
            let visible = (main_after + menubar_after - menubar_layout).max(0.0);
            let column = log_column(main_after, visible);
            assert_eq!(
                column.content_width, after.content_width,
                "the log rewrapped mid-slide at window width {width}, menubar progress {progress}"
            );
        }
    }

    // A narrower window settles below the cap. That is one reflow when the workbench opens, but
    // the in-between frames keep the settled wrap width instead of following the menu.
    let settled = main_settled_width(1120.0, workbench_settled_width(1120.0, 0.0, workbench_preferred), 0.0);
    let column = log_column(settled, settled);
    assert!(column.content_width < 760.0);
    for visible in [settled - 264.0, settled - 132.0, settled] {
        assert_eq!(
            log_column(settled, visible).content_width,
            column.content_width,
            "a below-cap column rewrapped mid-slide"
        );
    }
}

#[test]
fn workbench_slide_moves_log_and_composer_without_a_jump_or_rewrap() {
    let window_right = 1440.0;
    let target_width = 420.0;
    let menubar = 264.0;
    let measure_dock_w = 700.0;
    for progress in [0.0, 0.05, 0.2, 0.4, 0.6, 0.8, 0.95, 1.0] {
        let (main_right, translate_x) = workbench_slide_geometry(window_right, target_width, progress, false);
        let workbench_left_on_screen = window_right - target_width + translate_x;
        assert!(
            (main_right - workbench_left_on_screen).abs() < 1e-4,
            "page right edge and workbench left edge must meet at progress {progress}"
        );
        let main_rect = Rect::from_min_max(Pos2::new(menubar, 0.0), Pos2::new(main_right, 800.0));
        let (dock_x, dock_w) = session_slide_dock(main_rect, measure_dock_w, true);
        assert_eq!(dock_w, measure_dock_w, "Composer never rewraps mid-slide");
        assert!(dock_x >= main_rect.left(), "the Composer never slides under the menu");
        // At rest the box is clamped to the page instead of being covered by the workbench.
        let (_, rest_w) = session_slide_dock(main_rect, measure_dock_w, false);
        assert!(rest_w <= main_rect.width().max(1.0));
    }
    // Endpoints coincide exactly with the settled layout on both sides.
    let (closed_right, closed_dx) = workbench_slide_geometry(window_right, target_width, 0.0, false);
    assert_eq!(closed_right, window_right);
    assert_eq!(closed_dx, target_width);
    let (open_right, open_dx) = workbench_slide_geometry(window_right, target_width, 1.0, false);
    assert_eq!(open_right, window_right - target_width);
    assert_eq!(open_dx, 0.0);

    // Narrow screens keep the page in place and overlay-slide the workbench instead.
    for progress in [0.0, 0.5, 1.0] {
        let (main_right, dx) = workbench_slide_geometry(420.0, 420.0, progress, true);
        assert_eq!(main_right, 420.0);
        assert!((420.0 - 420.0 + dx - (420.0 - 420.0 * progress)).abs() < 1e-4);
    }

    // The exit slide keeps the width the workbench settled at. Sizing it from the closed layout
    // (which has no workbench) collapses it to zero on the click frame, and the page jumps back
    // with no animation at all.
    let settled = workbench_settled_width(window_right, menubar, target_width);
    assert!(settled > 0.0);
    let open_main = main_settled_width(window_right, settled, menubar);
    let closed_main = main_settled_width(window_right, 0.0, menubar);
    assert!(closed_main > open_main, "closing the workbench widens the page");
    for progress in [1.0, 0.75, 0.5, 0.25, 0.0] {
        let (main_right, translate_x) = workbench_slide_geometry(window_right, settled, progress, false);
        let expected = window_right - settled * progress;
        assert!(
            (main_right - expected).abs() < 1e-3,
            "exit keeps the settled width at {progress}"
        );
        assert!((translate_x - settled * (1.0 - progress)).abs() < 1e-3);
    }
}

#[test]
fn workbench_slide_clock_is_nonlinear_and_reversible() {
    let ctx = Context::default();
    barehand_ui::motion::set_enabled(&ctx, true);
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 600.0));
    let tick = |t: f64, target: f32| {
        let mut value = 0.0;
        let mut output = ctx.run_ui(
            egui::RawInput {
                time: Some(t),
                predicted_dt: 1.0 / 60.0,
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                value = barehand_ui::motion::fraction_with(
                    ui.ctx(),
                    Id::unique("wb-clock-test"),
                    target,
                    barehand_ui::motion::CALM_SECONDS,
                );
            },
        );
        output.textures_delta.clear();
        value
    };
    // First use primes at the initial target (closed = 0).
    assert_eq!(tick(1.0, 0.0), 0.0);
    // Opening samples at equal 20 ms steps on CALM_SECONDS (0.26 s).
    let samples: Vec<f32> = (1..=8).map(|i| tick(1.0 + f64::from(i) * 0.02, 1.0)).collect();
    assert!(
        samples[1] > 0.3,
        "expected non-linear deceleration, got {:?}",
        samples[1]
    );
    assert!(samples[0] < samples[1] && samples[1] < samples[7]);
    assert!(samples[1] - samples[0] > samples[6] - samples[5]);
    // Reversing mid-flight starts from the current value and moves downwards from the next step.
    let mid = tick(1.2, 0.0);
    let next = tick(1.22, 0.0);
    assert!(
        next < mid && mid < 1.0,
        "reversal heads down from current value: next {next}, mid {mid}"
    );
    assert_eq!(tick(2.5, 0.0), 0.0);
}

#[test]
fn foreground_overlays_own_pointer_input_over_the_main_page() {
    let ctx = Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 300.0));
    for _ in 0..2 {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![egui::Event::PointerMoved(Pos2::new(50.0, 50.0))],
                ..Default::default()
            },
            |ui| {
                ui.allocate_rect(screen, Sense::hover());
                egui::Area::new(Id::unique("overlay-input-test"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(Pos2::ZERO)
                    .show(&ctx, |ui| {
                        let _ = ui.allocate_exact_size(Vec2::new(100.0, 100.0), Sense::click());
                    });
            },
        );
        output.textures_delta.clear();
    }

    // The overlay was registered on the previous pass, exactly as Settings is when the log
    // draws underneath it. A wheel there must not cancel the log's reading anchor or pin its
    // offset; a wheel on the page outside the overlay still belongs to the page.
    assert!(!pointer_owns_main_layer(&ctx, Pos2::new(50.0, 50.0)));
    assert!(pointer_owns_main_layer(&ctx, Pos2::new(200.0, 200.0)));
}

#[test]
fn copy_path_feedback_follows_language_without_translating_the_path() {
    let (mut app, dir) = test_app("copy-path-language");
    let ctx = Context::default();
    app.handle_context_action(&ctx, ContextAction::CopyPath("Rename.txt".into()));
    let toast = &app.toasts.last().unwrap().text;
    assert_eq!(toast.label(Language::English), "Path copied");
    assert_eq!(toast.label(Language::Chinese), "路径已复制");
    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn toasts_use_the_bottom_gap_until_the_measured_label_hits_the_composer() {
    let (mut app, dir) = test_app("toast-bottom");
    let ctx = egui::Context::default();
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 680.0));
    let now = Instant::now();
    let toast = |text: &str| Toast {
        text: ToastText::Message(text.to_owned()),
        started: now - Duration::from_secs(1),
        until: now + Duration::from_secs(60),
        mark: None,
        session: None,
    };
    // Even a modal drawn later must not cover a notification. Prime the Area's
    // size before checking its actual paint order on the second frame.
    app.toasts = vec![toast("Error")];
    for frame in 0..2 {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                app.draw_toasts(ui.ctx(), screen);
                egui::Area::new(Id::unique("cover-toast"))
                    .order(egui::Order::Tooltip)
                    .fade_in(false)
                    .fixed_pos(Pos2::ZERO)
                    .show(ui.ctx(), |ui| {
                        ui.set_min_size(screen.size());
                        ui.painter().rect_filled(screen, 0.0, Color32::RED);
                    });
            },
        );
        output.textures_delta.clear();
        if frame == 1 {
            let panel = output
                .shapes
                .iter()
                .position(|s| matches!(&s.shape, egui::Shape::Rect(r) if r.fill == Color32::RED))
                .unwrap();
            let message = output
                .shapes
                .iter()
                .position(|s| matches!(s.shape, egui::Shape::Text(_)))
                .unwrap();
            assert!(message > panel);
        }
    }
    let mut positions = |base: f32, labels: &[&str]| {
        app.toasts = labels.iter().map(|text| toast(text)).collect();
        app.toast_obstacle = Rect::from_min_size(Pos2::new(160.0, base - 140.0), Vec2::new(580.0, 140.0));
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| app.draw_toasts(ui.ctx(), screen),
        );
        out.textures_delta.clear();
        out.shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(label) => Some(label.pos.y + label.galley.size().y * 0.5),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let bottom = positions(420.0, &["One"]);
    assert_eq!(bottom.len(), 1);
    assert!(bottom[0] > 630.0);
    assert_eq!(positions(600.0, &["One"]), bottom);
    let stack = positions(600.0, &["Two", "One"]);
    assert_eq!(stack.len(), 2);
    assert_eq!(stack[0], bottom[0]);
    assert!(stack[1] < 460.0);
    assert!(positions(600.0, &["A\nlonger\nnotice"])[0] < 460.0);
    assert!(positions(648.0, &["One"])[0] < 508.0);
    drop(app);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn toast_motion_sleeps_on_the_readable_plateau_and_respects_reduced_motion() {
    let started = Instant::now();
    let toast = Toast {
        text: ToastText::Message("saved".into()),
        started,
        until: started + Duration::from_secs(4),
        mark: None,
        session: None,
    };
    for center in [Pos2::new(160.0, 280.0), Pos2::new(1860.0, 1930.0)] {
        let (alpha, _, delay) = toast_pose(&toast, started, center, true);
        assert_eq!((alpha, delay), (0.0, Duration::ZERO));
        let early = started + Duration::from_millis(80);
        let (alpha, pose, delay) = toast_pose(&toast, early, center, true);
        assert_eq!(delay, Duration::ZERO);
        let t = barehand_ui::motion::toast_ease(0.08 / barehand_ui::motion::TOAST_SECONDS);
        assert!((alpha - t).abs() < 1e-6, "opacity follows toast_ease: {alpha} vs {t}");
        assert!((pose.scaling - (0.96 + 0.04 * t)).abs() < 1e-6);
        assert!((pose * center - center - Vec2::splat(-10.0 * (1.0 - t))).length() < 0.001);
        // Settled: fully opaque and exactly untransformed, so the glyphs do not re-tessellate.
        let (alpha, pose, delay) = toast_pose(&toast, started + Duration::from_secs(1), center, true);
        assert_eq!(alpha, 1.0);
        assert_eq!(pose, egui::emath::TSTransform::IDENTITY);
        assert!(delay > Duration::from_secs(2));
        // The exit fades and moves on the shared curve, from the resting place.
        let leaving = toast.until - Duration::from_millis(80);
        let (alpha, pose, delay) = toast_pose(&toast, leaving, center, true);
        assert_eq!(delay, Duration::ZERO);
        let out = barehand_ui::motion::ease(1.0 - 0.08 / barehand_ui::motion::ENTER_SECONDS);
        assert!((alpha - (1.0 - out)).abs() < 1e-6);
        assert!((pose * center - center - Vec2::splat(6.0 * out)).length() < 0.001);
        assert!((pose.scaling - (1.0 - 0.02 * out)).abs() < 1e-6);
        let (alpha, pose, delay) = toast_pose(&toast, started, center, false);
        assert_eq!(
            (alpha, pose, delay),
            (1.0, egui::emath::TSTransform::IDENTITY, Duration::from_secs(4))
        );
        let (alpha, pose, _) = toast_pose(&toast, toast.until, center, true);
        assert_eq!(alpha, 0.0);
        assert!((pose * center - center - Vec2::splat(6.0)).length() < 0.001);
    }
}

#[test]
fn turn_notification_pairs_the_outcome_with_its_mark_and_detail() {
    let outcome = |status: TurnStatus, summary: &str| TurnOutcome {
        status,
        summary: summary.to_owned(),
        final_text: String::new(),
        model_calls: 0,
    };
    assert_eq!(
        turn_notification(Language::English, "Plan", &outcome(TurnStatus::Replied, "")),
        ("“Plan” is done".into(), Some(ToastMark::Success))
    );
    assert_eq!(
        turn_notification(
            Language::English,
            "Plan",
            &outcome(TurnStatus::Error, "rate limited\nretry later")
        ),
        (
            "“Plan” failed: rate limited retry later".into(),
            Some(ToastMark::Failure)
        )
    );
    assert_eq!(
        turn_notification(Language::English, "Plan", &outcome(TurnStatus::Interrupted, "")),
        ("“Plan” was stopped".into(), None)
    );
    assert_eq!(
        turn_notification(Language::Chinese, "计划", &outcome(TurnStatus::Error, "稍后再试")),
        ("“计划”失败：稍后再试".into(), Some(ToastMark::Failure))
    );
    for palette in [Palette::dark(), Palette::light()] {
        assert_eq!(ToastMark::Success.appearance(palette), ("check", palette.ok));
        assert_eq!(ToastMark::Failure.appearance(palette), ("close", palette.red));
        assert_eq!(ToastMark::Warning.appearance(palette), ("alert", palette.amber));
    }
    for status in [TurnStatus::ContextFull, TurnStatus::Refused] {
        assert_eq!(
            turn_notification(Language::English, "Plan", &outcome(status, "")).1,
            Some(ToastMark::Failure)
        );
    }
    let (long, _) = turn_notification(
        Language::English,
        "Plan",
        &outcome(TurnStatus::Error, &"word ".repeat(60)),
    );
    assert!(long.ends_with('…'));
}

#[test]
fn composer_hints_capitalize_actions_and_mark_keys_as_code() {
    let parts = composer_hint_parts(Language::English, false, false, true, false);
    assert!(
        parts == composer_hint_parts(Language::English, false, false, false, false),
        "typing the first character must not restart an unchanged hint"
    );
    let text: String = parts.iter().map(|part| part.text).collect();
    assert_eq!(text, "EnterSend·Ctrl+EnterSide Send·Shift+EnterNew Line");
    assert!(
        parts
            .iter()
            .filter(|part| part.code)
            .map(|part| part.text)
            .eq(["Enter", "Ctrl+Enter", "Shift+Enter"])
    );
    let running = composer_hint_parts(Language::English, true, false, true, true);
    let text: String = running.iter().map(|part| part.text).collect();
    assert_eq!(text, "EnterQueue·EscStop");
    let chinese_stop = composer_hint_parts(Language::Chinese, false, true, true, false);
    assert!(chinese_stop.iter().any(|part| part.text == "停止过问"));
    let chinese_running = composer_hint_parts(Language::Chinese, false, true, false, false);
    assert!(chinese_running.iter().any(|part| part.text == "过问运行中"));
    let side_send = composer_hint_parts(Language::Chinese, false, false, true, false);
    assert!(side_send.iter().any(|part| part.text == "过问"));
}

#[test]
fn composer_keycaps_and_actions_share_the_same_visible_axis() {
    let ctx = Context::default();
    fonts::install(&ctx);
    for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
        ctx.set_pixels_per_point(scale);
        for (lang, running, y) in [
            (Language::English, false, 20.0),
            (Language::English, false, 22.7),
            (Language::English, false, 23.0),
            (Language::Chinese, false, 20.0),
            (Language::English, true, 20.0),
            (Language::Chinese, true, 20.0),
        ] {
            let parts = composer_hint_parts(lang, running, false, false, false);
            let mut frame = ctx.run_ui(egui::RawInput::default(), |ui| {
                paint_hint_parts_faded(&ctx, ui.painter(), Pos2::new(20.0, y), parts, Palette::dark(), 1.0);
            });
            frame.textures_delta.clear();
            let atlas = ctx.fonts(|f| f.image());
            let mut axis = None;
            let mut key_baseline = None;
            let mut labels = 0;
            for shape in &frame.shapes {
                match &shape.shape {
                    egui::Shape::Rect(r) => {
                        let y = r.rect.center().y * scale;
                        assert_eq!(*axis.get_or_insert(y), y);
                    }
                    egui::Shape::Text(t) => {
                        if t.galley.text().ends_with("Enter") || t.galley.text() == "Esc" {
                            let base =
                                (t.pos.y * scale).round() + (widgets::galley_baseline(&t.galley) * scale).round();
                            assert_eq!(
                                *key_baseline.get_or_insert(base),
                                base,
                                "{} at {scale}x",
                                t.galley.text()
                            );
                        }
                        let delta = text_body(t, &atlas, scale).center().y - axis.unwrap();
                        assert!(delta.abs() <= 0.501, "{} at {scale}x: {delta} px", t.galley.text());
                        labels += 1;
                    }
                    _ => (),
                }
            }
            assert_eq!(labels, parts.iter().count());
        }
    }
}

#[test]
fn composer_hint_crossfades_when_its_state_changes() {
    let ctx = Context::default();
    fonts::install(&ctx);
    motion::set_enabled(&ctx, true);
    let palette = Palette::dark();
    let frame = |row: &str, state: (bool, bool, bool), time: f64| {
        let parts = composer_hint_parts(Language::English, state.0, state.1, state.2, false);
        let mut output = ctx.run_ui(
            egui::RawInput {
                time: Some(time),
                ..Default::default()
            },
            |ui| {
                paint_composer_hint(
                    &ctx,
                    ui.painter(),
                    Pos2::new(20.0, 20.0),
                    parts,
                    palette,
                    Id::unique(("composer-hint", row)),
                );
            },
        );
        output.textures_delta.clear();
        output
    };
    // First frame: the row appears on the entrance clock from zero, not as a hard cut. The
    // key chips paint their labels inside their own plates, so only the word galleys carry
    // the row's fade; inspect those.
    // A painter's opacity is multiplied into the text glyph colours (not `opacity_factor`), so
    // read the first vertex alpha of each word galley relative to the full `faint` ink.
    let full = f32::from(palette.faint.a());
    let word_opacities = |output: &egui::FullOutput| -> Vec<f32> {
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) => text
                    .galley
                    .rows
                    .first()
                    .and_then(|row| row.row.visuals.mesh.vertices.first())
                    .map(|vertex| f32::from(vertex.color.a()) / full),
                _ => None,
            })
            .collect()
    };
    let first = frame("full", (false, false, true), 0.0);
    let first_opacities = word_opacities(&first);
    assert!(
        first_opacities.iter().all(|opacity| *opacity < 0.05),
        "the row fades in from zero on first paint (nothing at full strength): {first_opacities:?}"
    );
    let early = frame("full", (false, false, true), 0.05);
    let early_opacities = word_opacities(&early);
    assert!(
        early_opacities.iter().any(|opacity| *opacity > 0.01 && *opacity < 0.99),
        "the row is still arriving a few frames in: {early_opacities:?}"
    );
    // Settled on the same state: fully opaque and the clock no longer runs.
    let settled = frame("full", (false, false, true), 1.0);
    let settled_opacities = word_opacities(&settled);
    assert!(
        !settled_opacities.is_empty() && settled_opacities.iter().all(|opacity| (*opacity - 1.0).abs() < 0.01),
        "the settled row is fully opaque: {settled_opacities:?}"
    );
    // A state change starts the exit at that frame: the old row is still at full strength and
    // the incoming row is not painted yet. A moment later both are partial.
    let changed = frame("full", (true, false, true), 1.05);
    let changed_opacities = word_opacities(&changed);
    assert!(
        changed_opacities.iter().all(|opacity| *opacity > 0.99),
        "the outgoing row starts its fade at full strength: {changed_opacities:?}"
    );
    let mid = frame("full", (true, false, true), 1.13);
    let mid_opacities = word_opacities(&mid);
    assert!(
        mid_opacities.iter().any(|opacity| *opacity > 0.01 && *opacity < 0.99),
        "state change crossfades: {mid_opacities:?}"
    );
    // A width change swaps the variant id; it must crossfade the same way rather than swapping
    // the wording in place.
    let variant_start = frame("compact", (true, false, true), 1.7);
    assert!(
        word_opacities(&variant_start).iter().all(|opacity| *opacity > 0.99),
        "the old variant starts the fade at full strength"
    );
    let variant_mid = frame("compact", (true, false, true), 1.78);
    assert!(
        word_opacities(&variant_mid)
            .iter()
            .any(|opacity| *opacity > 0.01 && *opacity < 0.99),
        "a variant change crossfades too"
    );
    // A change that interrupts an entrance leaves from the opacity that row had reached, and
    // the row already leaving keeps fading: nothing flashes back to full strength.
    frame("compact", (true, false, true), 2.0);
    frame("full", (false, true, false), 2.05);
    let reached = motion::ease(((2.08 - 2.05) / f64::from(motion::ENTER_SECONDS)) as f32);
    let interrupted_opacities = word_opacities(&frame("full", (true, true, false), 2.08));
    assert!(
        interrupted_opacities.iter().all(|opacity| *opacity <= reached + 0.02),
        "an interrupted row never restarts its exit at full strength: {interrupted_opacities:?}"
    );
    assert!(
        interrupted_opacities.iter().any(|opacity| *opacity > 0.01),
        "the rows already leaving keep fading: {interrupted_opacities:?}"
    );
}

#[test]
fn header_tools_fade_under_the_eased_overlay_edge_instead_of_snapping() {
    // First frame of the slide: the eased workbench has covered nothing yet, so the tools are
    // fully shown and the selector does not own the strip.
    assert_eq!(header_tool_opacity(0.0), 1.0);
    // The fade begins only once the edge has reached the tools, and completes when the edge
    // has covered them (the caption keep-out plus the 98 px tool band).
    let keepout = CAPTION_WIDTH + 98.0;
    assert_eq!(header_tool_opacity(CAPTION_WIDTH), 1.0);
    assert_eq!(header_tool_opacity(keepout), 0.0);
    let reveal = header_tool_opacity(CAPTION_WIDTH + 40.0);
    assert!((reveal - (1.0 - 40.0 / 98.0)).abs() < 1e-3, "mid-fade, reveal {reveal}");
    // Fully open: covered and the tools are gone (no invisible hit targets).
    assert_eq!(header_tool_opacity(keepout + 200.0), 0.0);
}

#[cfg(windows)]
#[test]
fn workbench_menus_clip_the_live_page_through_entrance_and_exit() {
    let (mut app, root) = test_app("selector-preview");
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    motion::set_enabled(&ctx, false);
    app.splash = None;
    app.splash_considered = true;
    app.view_session = Some("preview".into());
    app.view_new = false;
    app.preview_context();
    app.open_in_workbench("https://example.test/".into());
    let mut now = 0.0;
    let mut frame = |app: &mut App, events| {
        now += 1.0 / 60.0;
        ctx.run_ui(
            egui::RawInput {
                time: Some(now),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0))),
                events,
                ..Default::default()
            },
            |ui| app.ui(ui),
        )
        .drop_without_applying_deltas();
        app.preview_surface().expect("a popup must not hide the native page")
    };
    frame(&mut app, vec![]);
    let initial = frame(&mut app, vec![]);
    assert!(initial.menu.is_none());
    let trigger = app.workbench.selector_rect.unwrap().center();
    motion::set_enabled(&ctx, true);
    let mut step = |events| {
        let page = frame(&mut app, events);
        assert_eq!(
            (page.id, page.generation, page.rect),
            (initial.id, initial.generation, initial.rect)
        );
        page.menu
    };
    step(click_at(trigger));
    let entering = step(vec![]).unwrap();
    for _ in 0..14 {
        step(vec![]);
    }
    let open = step(vec![]).unwrap();
    assert!(entering.width() < open.width() && open.intersects(initial.rect));
    step(click_at(trigger));
    let exiting = step(vec![]).unwrap();
    assert!(exiting.width() < open.width());
    step(click_at(trigger)); // reverse mid-exit without dropping the cutout
    assert!(step(vec![]).is_some());
    step(click_at(initial.rect.right_bottom() - Vec2::splat(10.0)));
    for _ in 0..14 {
        step(vec![]);
    }
    assert!(step(vec![]).is_none());
    app.open_header_context(&ctx, Pos2::new(80.0, 24.0), false);
    for _ in 0..4 {
        let page = frame(&mut app, vec![]);
        assert_eq!(
            (page.id, page.generation, page.rect),
            (initial.id, initial.generation, initial.rect)
        );
        assert!(app.preview_menu_open() && !app.preview_interactive());
        assert!(!page.menu.is_some_and(|rect| rect.intersects(page.rect)));
    }
    app.dismiss_transient_menus(&ctx);
    for _ in 0..14 {
        frame(&mut app, vec![]);
    }

    use barehand_platform::webview::{PageMenu, PreviewSnapshot};
    let request = |generation| PreviewSnapshot {
        menu: Some(PageMenu {
            id: initial.id,
            generation,
            point: [45, 67],
            selection: Some("Selected text".into()),
            commands: vec![("copy".to_owned(), None)],
            ..Default::default()
        }),
        ..Default::default()
    };
    app.update_preview_state(&ctx, request(initial.generation + 1));
    assert!(app.context_menu.is_none(), "late menu for a replaced document");
    app.update_preview_state(&ctx, request(initial.generation));
    assert_eq!(
        app.context_menu.as_ref().unwrap().anchor,
        initial.rect.min + Vec2::new(45., 67.)
    );
    frame(&mut app, vec![]);
    let entering = frame(&mut app, vec![]).menu.unwrap();
    for _ in 0..14 {
        frame(&mut app, vec![]);
    }
    let panel = frame(&mut app, vec![]).menu.unwrap();
    assert!(panel.intersects(initial.rect) && entering.width() < panel.width());
    assert_eq!(panel, app.context_menu.as_ref().unwrap().panel);
    let cite = ctx.read_response(Id::unique(("context-menu-item", 1usize))).unwrap();
    frame(&mut app, click_at(cite.rect.center()));
    assert!(!app.preview_menu_open());
    assert_eq!(app.composer, "> Selected text\n\n");
    frame(&mut app, vec![]);
    let exiting = frame(&mut app, vec![]).menu.unwrap();
    assert!(exiting.width() < panel.width());
    for _ in 0..14 {
        frame(&mut app, vec![]);
    }
    assert!(frame(&mut app, vec![]).menu.is_none());
    app.activity_open = true;
    assert!(app.preview_surface().is_none(), "full overlays still cover the page");
    app.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn docked_workbench_keeps_the_session_header_and_every_layout_can_collapse() {
    for width in [1440.0, 1100.0, 761.0, 760.0, 420.0] {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        fonts::install(&ctx);
        motion::set_enabled(&ctx, false);
        let root = test_app_root("docked-header");
        let mut app = App::new(
            &ctx,
            Paths::rooted(&root),
            Config::default(),
            false,
            shared_test_event_proxy(),
            None,
        );
        app.splash = None;
        app.splash_considered = true;
        let mut meta = app.store.create(&root.to_string_lossy()).unwrap();
        meta.title = "Atlas".into();
        app.store.save_meta(&meta).unwrap();
        app.index_session(meta.clone());
        app.open_session(&meta.id);
        app.workbench.open = true;
        let frame = |app: &mut App, events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 900.0))),
                    events,
                    ..Default::default()
                },
                |ui| app.ui(ui),
            );
            output.textures_delta.clear();
            output
        };
        for _ in 0..3 {
            let _ = frame(&mut app, Vec::new());
        }
        let output = frame(&mut app, Vec::new());
        let panel = ctx.read_response(Id::unique("header-workbench")).unwrap().rect;
        let selector = app.workbench.selector_rect.unwrap();
        assert!(panel.right() <= width - CAPTION_WIDTH);
        if width > 760.0 {
            assert!(panel.right() <= selector.left());
            let title = ctx.read_response(Id::unique("header-title")).unwrap().rect;
            let workspace = ctx.read_response(Id::unique("header-workspace")).unwrap().rect;
            assert!(title.right() < workspace.left() && workspace.right() < panel.left());
            assert!(
                output.shapes.iter().any(|shape| {
                    matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == "Atlas"
                    && title.contains(text.pos) && shape.clip_rect.intersects(title))
                }),
                "session title missing at {width} px"
            );
        } else {
            assert!(selector.right() <= panel.left());
            assert!(ctx.read_response(Id::unique("header-title")).is_none());
        }
        let _ = frame(&mut app, click_at(panel.center()));
        assert!(!app.workbench.open, "collapse button did not answer at {width} px");
        app.shutdown();
        let _ = std::fs::remove_dir_all(root);
    }
}

#[test]
fn outbox_gap_grows_in_proportion_to_the_eased_presence() {
    // The gap presence is the same CALM clock the outbox height rides, and it eases from 0,
    // so the first queued message is revealed from its top instead of under a full 8 px gap.
    let ctx = Context::default();
    motion::set_enabled(&ctx, true);
    let presence = |target: f32, time: f64| {
        let mut value = 0.0;
        let mut output = ctx.run_ui(
            egui::RawInput {
                time: Some(time),
                ..Default::default()
            },
            |_| {
                value = motion::fraction_with(&ctx, Id::unique("test-outbox-presence"), target, motion::CALM_SECONDS);
            },
        );
        output.textures_delta.clear();
        value
    };
    // A queue present from earlier frames (closed at 0), then the first message arrives.
    assert_eq!(presence(0.0, 0.0), 0.0);
    assert_eq!(presence(0.0, 0.5), 0.0);
    assert!(
        presence(1.0, 0.5) < 0.01,
        "the gap starts at zero as the first message arrives"
    );
    let mid = presence(1.0, 0.5 + motion::CALM_SECONDS as f64 * 0.5);
    assert!(mid > 0.05 && mid < 0.999, "the gap grows on the calm clock, {mid}");
    assert!((presence(1.0, 5.0) - 1.0).abs() < 0.001, "the gap settles at 8 px");
}

#[cfg(feature = "fiatlux")]
pub(super) fn fiatlux_samples() -> Vec<fiatlux::catalog::Model> {
    vec![
        fiatlux::catalog::Model {
            index_bytes: 256,
            path: "C:/models/qwen.gguf".into(),
            name: "Qwen4-35B-A3B".into(),
            quantization: "Q4_K_M",
            context: Some(1048576),
            efforts: &["none", "low", "high", "xhigh"],
            default_effort: "high",
        },
        fiatlux::catalog::Model {
            index_bytes: 256,
            path: "C:/models/bonsai.gguf".into(),
            name: "Ternary-Bonsai-2.5-27B".into(),
            quantization: "Q2_0",
            context: Some(262144),
            efforts: &["none", "low", "medium", "xhigh"],
            default_effort: "xhigh",
        },
    ]
}

#[cfg(feature = "fiatlux")]
#[test]
fn fiatlux_draft_never_becomes_a_provider_or_falls_through_to_the_queue() {
    use barehand_core::config::SideChatModel;
    use model_picker::PickerChoice;
    let (mut app, root) = test_app("fiatlux-picker");
    app.connections = switch_connections(true);
    app.cfg.default_model = Some("first/old-model".into());
    app.view_new = true;
    app.view_session = None;
    app.local.models = fiatlux_samples();
    let menu = app.picker_models();
    assert_eq!(menu.len(), 4);
    assert_eq!(menu[3].display_name(), "Ternary-Bonsai-2.5-27B");
    assert_eq!(menu[3].service_name, "Q2_0");
    assert!(!app.uses_local_model());
    assert_eq!(app.local_current().unwrap().quantization, "Q4_K_M");
    app.apply_picker_choice(PickerChoice::Model(3), &menu);
    app.apply_picker_choice(PickerChoice::Effort("medium".to_owned()), &menu);
    assert!(app.local_pick().is_none());
    app.composer = "stay local".into();
    app.send_current(&Context::default());
    assert_eq!(app.composer, "stay local");
    assert!(app.workers.is_empty() && app.waiting.is_empty() && app.sessions.is_empty());
    let chip = app.take_model_chip().unwrap().1;
    assert_eq!(chip.label, menu[3].label);
    assert_eq!(chip.mark, Some("qwen"));
    assert_eq!(chip.effort.as_deref(), Some("medium"));
    assert_eq!(app.local_current().unwrap().quantization, "Q2_0");
    assert!(app.side_model_for_send().is_none());
    app.cfg.side_chat_model = SideChatModel::Default;
    assert_eq!(app.side_model_for_send().unwrap().reference.provider, "first");
    app.local.prefs.side_chat = true;
    assert!(app.side_model_for_send().is_none());
    assert!(app.next_model.is_none() && app.ui_state.recent_models.is_empty());
    assert_eq!(app.connections.len(), 2);
    assert!(app.cfg.connections.is_empty());
    let ctx = Context::default();
    app.scan_local_models(&ctx);
    assert!(app.block_local_send());
    assert!(!app.take_model_chip().unwrap().1.available);
    app.apply_picker_choice(PickerChoice::Model(1), &menu);
    app.dismiss_model_picker();
    assert!(!app.uses_local_model());
    assert_eq!(app.take_model_chip().unwrap().1.provider, "second");
    app.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(feature = "fiatlux")]
#[test]
fn fiatlux_favorites_survive_reload_without_registering_or_selecting_a_provider() {
    use model_picker::PickerChoice;
    let (mut app, root) = test_app("fiatlux-favorites");
    app.local.models = fiatlux_samples();
    // Identical names and recipes still have distinct physical first-shard identities.
    let mut another = app.local.models[0].clone();
    another.path = "C:/different/qwen.gguf".into();
    app.local.models.push(another);
    let models = app.picker_models();
    let first = &models[0];
    let last = &models[2];
    assert_eq!(first.label, last.label);
    for index in [2, 0, 2] {
        app.apply_picker_choice(PickerChoice::ToggleFavorite(index), &models);
    }
    assert!(app.pending_picker_model.is_none() && app.local_pick().is_none());
    assert!(app.cfg.connections.is_empty() && app.ui_state.recent_models.is_empty());
    let path = app.ui_state_path();
    app.shutdown();
    drop(app);
    let (ui, _) = crate::ui_state::load(&path);
    assert_eq!(ui.favorite_models[local_models::LOCAL], [first.model_id.as_str()]);
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(feature = "fiatlux")]
#[test]
fn fiatlux_auto_titles_intercepts_before_resolving_any_remote_target() {
    let (mut app, root) = test_app("fiatlux-local-title");
    app.cfg.auto_titles = AutoTitles::PerMessage;
    app.local.prefs.auto_titles = true;
    let meta = test_meta("remote", "old-model", None);
    let id = meta.id.clone();
    app.sessions = vec![meta];
    let count = app.toasts.len();
    app.title_for_input(&id, "manual name must be kept");
    assert_eq!(app.toasts.len(), count);
    app.sessions[0].title_source = TitleSource::Fallback;
    app.title_for_input(&id, "private content");
    assert!(app.title_workers.is_empty());
    assert_eq!(app.toasts.len(), count + 1);
    app.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn every_picker_selection_is_staged_until_the_menu_closes() {
    use model_picker::PickerChoice;
    let (mut app, root) = test_app("picker-commit");
    app.connections = vec![test_connection(
        "custom-name",
        "deepseek",
        true,
        vec![test_model("demo", Some(128_000), &["low", "high"])],
    )];
    app.model_picker_open = true;
    let models = app.picker_models();
    app.apply_picker_choice(PickerChoice::Model(0), &models);
    app.apply_picker_choice(PickerChoice::Effort("high".into()), &models);
    app.apply_picker_choice(PickerChoice::ToggleFavorite(0), &models);
    assert!(app.next_model.is_none() && app.model_picker_open);
    assert_eq!(app.ui_state.favorite_models["custom-name"], ["demo"]);
    assert_eq!(
        app.pending_picker_model.as_ref().unwrap().effort.as_deref(),
        Some("high")
    );
    app.dismiss_model_picker();
    assert_eq!(app.next_model.as_ref().unwrap().model, "demo");
    assert_eq!(app.next_effort.as_deref(), Some("high"));
    assert_eq!(app.take_model_chip().unwrap().1.mark, Some("deepseek"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn model_chip_falls_only_the_icon_and_name_before_it_returns() {
    let chip = barehand_ui::motion::MODEL_CHIP_SECONDS;
    assert_eq!(chip, 0.44, "the chip clock is the one named in motion.rs");
    assert_eq!(motion::model_chip_chevron(0.0), 0.0);
    assert!((motion::model_chip_chevron(1.0) + std::f32::consts::PI).abs() < 1e-5);
    assert!(motion::model_chip_chevron(0.5) < motion::model_chip_chevron(0.25));

    let early = 0.25;
    let icon = motion::model_chip_drop(early, motion::MODEL_CHIP_ICON_START, 2.0);
    let name = motion::model_chip_drop(early, motion::MODEL_CHIP_NAME_START, 2.3);
    assert!(icon > name);
    assert!(motion::model_chip_swing(0.25, motion::MODEL_CHIP_NAME_START, -4.0) < 0.0);

    let later = 0.5;
    let icon = motion::model_chip_drop(later, motion::MODEL_CHIP_ICON_START, 2.0);
    let name = motion::model_chip_drop(later, motion::MODEL_CHIP_NAME_START, 2.3);
    assert!(icon > name && name > 0.0);
    assert_eq!(motion::model_chip_drop(1.0, motion::MODEL_CHIP_ICON_START, 2.0), 1.0);
    assert_eq!(motion::model_chip_drop(1.0, motion::MODEL_CHIP_NAME_START, 2.3), 1.0);
    assert!(motion::model_chip_swing(1.0, motion::MODEL_CHIP_NAME_START, -4.0).abs() < 1e-4);
}

#[test]
fn model_chip_optical_axes() {
    let (mut app, root) = test_app("model-chip-axis");
    for (name, effort, mark) in [
        ("GPT-5 推理", "High", "openai"),
        ("GPT-5", "∞", "openai"),
        ("o4-mini", "中", "openai"),
        ("Gemini 3 Pro", "最高", "openai"),
        ("智谱GLM-4.7", "Extra High", "openai"),
        ("gpt-oss", "低", "openai"),
        ("DeepSeek-V4.1-Flash-1214", "medium", "deepseek"),
        ("深度求索-V4.1-Flash", "低", "deepseek"),
        ("深度求索", "最高", "deepseek"),
        ("Kimi K2", "high", "openai"),
    ] {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25] {
            let ctx = Context::default();
            fonts::install(&ctx);
            ctx.set_pixels_per_point(scale);
            app.icons = IconCache::default();
            app.next_model = Some(ModelRef {
                provider: "openai".into(),
                model: "gpt-5".into(),
            });
            let key = app.model_chip_key();
            let chip = ChipInfo {
                provider: "openai".into(),
                model: "gpt-5".into(),
                mark: mark.into(),
                context_window: Default::default(),
                label: name.into(),
                efforts: vec![effort.to_owned()],
                effort: Some(effort.to_owned()),
                initial: Default::default(),
                available: true,
            };
            let effort = effort_label(effort, &chip.efforts);
            app.model_chip = Some((key, chip));
            let frame = ctx.run_ui(Default::default(), |ui| {
                let layout =
                    app.composer_layout(&ctx, Rect::from_min_size(Pos2::ZERO, Vec2::new(960., 760.)), 620.0, 0.0);
                app.draw_composer(
                    ui,
                    Rect::from_min_size(Pos2::new(80., 480.), Vec2::new(620., 120.)),
                    layout,
                    0.,
                );
            });
            let slot = ctx.read_response(Id::unique("composer-model-chip")).unwrap().rect;
            let bounds = |label| {
                frame
                    .shapes
                    .iter()
                    .find_map(|shape| match &shape.shape {
                        egui::Shape::Text(text) if text.galley.text() == label => {
                            Some(Rect::from_min_size(text.pos, text.galley.size()))
                        }
                        _ => None,
                    })
                    .unwrap()
            };
            let (model, tail) = (bounds(name), bounds(effort));
            assert!(
                (slot.right() - 28.0 - tail.right()).abs() * scale <= 0.51,
                "{scale}x {effort}: {tail:?} in {slot:?}"
            );
            assert!((tail.left() - model.right() - 5.0).abs() * scale <= 1.01);
            let atlas = ctx.fonts(|f| f.image());
            let axes: Vec<_> = frame
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if [name, effort].contains(&text.galley.text()) => {
                        Some(crate::test_support::text_body(text, &atlas, scale).center().y)
                    }
                    egui::Shape::Mesh(mesh)
                        if slot.contains(mesh.calc_bounds().center()) && mesh.vertices.len() == 4 =>
                    {
                        Some(crate::test_support::icon_axis(mesh, &frame, scale))
                    }
                    _ => None,
                })
                .collect();
            frame.drop_without_applying_deltas();

            assert_eq!(axes.len(), 4, "{scale}x {axes:?}");
            assert!(
                axes.iter().all(|y| (y - slot.center().y * scale).abs() <= 0.51),
                "{scale}x {slot:?}: {axes:?}"
            );
        }
    }
    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn model_chip_hover_is_a_highlight() {
    let ink = Color32::from_rgb(0x18, 0x18, 0x1b);
    let accent = Color32::from_rgb(0x2f, 0x6f, 0xed);
    assert_eq!(model_chip_color(ink, accent, 0.0), ink);
    assert_eq!(model_chip_color(ink, accent, 1.0), accent);
    assert_ne!(model_chip_color(ink, accent, 0.5), ink);
}

#[test]
fn model_chip_hit_area_shrinks_to_the_tail_while_the_picker_is_open() {
    let chip = Rect::from_min_size(Pos2::new(100.0, 200.0), Vec2::new(200.0, 28.0));
    let tail_x = 245.0;
    let open = model_chip_hit_rect(chip, tail_x, false, true);
    assert_eq!(open.left(), tail_x);
    assert_eq!(open.max, chip.max);
    assert!(!open.contains(Pos2::new(110.0, 214.0)), "the mark has fallen");
    assert!(!open.contains(Pos2::new(220.0, 214.0)), "the name has fallen");
    assert!(open.contains(Pos2::new(260.0, 214.0)));
    assert_eq!(model_chip_hit_rect(chip, tail_x, false, false), chip);
    assert_eq!(model_chip_hit_rect(chip, tail_x, true, true), chip);
}

fn assistant_reply(text: &str, final_reply: bool, ts: f64) -> ConvItem {
    ConvItem::Assistant {
        text: text.to_owned(),
        ts,
        final_reply,
        decode_tps: None,
    }
}

#[test]
fn the_finished_reply_anchor_uses_the_reply_after_the_latest_user() {
    let mut items = vec![
        optimistic_user("first", 0.0, 0),
        assistant_reply("done", true, 1.0),
        optimistic_user("second", 2.0, 1),
    ];
    assert_eq!(
        final_reply_after_last_user(&items, "done"),
        None,
        "an older reply with the same text is before the newest user message"
    );
    assert_eq!(last_final_reply_index(&items, "done"), Some(1));
    items.push(assistant_reply("done", true, 3.0));
    assert_eq!(final_reply_after_last_user(&items, "done"), Some(3));
    assert_eq!(persisted_final_replies(&items, 3, "done"), 1);
    assert_eq!(persisted_final_replies(&items, 2, "done"), 1);
    assert_eq!(persisted_final_replies(&items, 1, "done"), 0);
}

#[test]
fn an_optimistic_final_is_removed_from_the_tail_when_history_acknowledges_it() {
    let persisted = [history_note("persisted")];
    let mut optimistic = vec![assistant_reply("done", true, 2.0), optimistic_user("next", 3.0, 1)];
    let mut items = Arc::new(
        persisted
            .iter()
            .cloned()
            .chain(optimistic.iter().cloned())
            .collect::<Vec<_>>(),
    );
    assert!(remove_optimistic_final(&mut items, 1, &mut optimistic, "done"));
    assert_eq!(optimistic.len(), 1);
    assert!(matches!(&optimistic[0], ConvItem::User { text, .. } if text == "next"));
    assert_eq!(items.len(), 2);
    assert!(matches!(&items[1], ConvItem::User { text, .. } if text == "next"));
    assert!(!remove_optimistic_final(&mut items, 1, &mut optimistic, "done"));
}

fn test_connection(id: &str, service_id: &str, connected: bool, models: Vec<ModelEntry>) -> ResolvedConnection {
    let service = barehand_core::models::SERVICES
        .iter()
        .find(|service| service.id == service_id)
        .expect("a built-in service");
    ResolvedConnection {
        id: id.to_owned(),
        label: id.to_owned(),
        service,
        config: None,
        base_url: format!("https://{id}.invalid/v1"),
        style: service.api_style,
        api_key: connected.then(|| "sk-test".to_owned()),
        key_error: None,
        key_env: None,
        connected,
        models,
        default_model: None,
    }
}

#[test]
fn workspace_provider_uses_the_custom_display_name_but_not_a_profile_id() {
    let mut connection = test_connection("profile-42", "custom", true, vec![]);
    assert_eq!(connection.provider_name(), "Custom API");
    connection.config = Some(barehand_core::models::ConnectionConfig {
        label: Some("  Home Lab  ".to_owned()),
        ..Default::default()
    });
    assert_eq!(connection.provider_name(), "Home Lab");
    connection.service = barehand_core::models::service("chatgpt").unwrap();
    assert_eq!(connection.provider_name(), "ChatGPT");
}

fn test_model(id: &str, context_window: Option<u32>, efforts: &[&str]) -> ModelEntry {
    ModelEntry {
        id: id.to_owned(),
        label: id.to_owned(),
        context_window,
        efforts: efforts.iter().map(|effort| (*effort).to_owned()).collect(),
        ..ModelEntry::default()
    }
}

fn test_meta(provider: &str, model: &str, effort: Option<&str>) -> SessionMeta {
    SessionMeta {
        id: "session-1".into(),
        provider: Some(provider.into()),
        model: Some(model.into()),
        effort: effort.map(str::to_owned),
        ..SessionMeta::default()
    }
}

/// The two connections a mid-turn switch moves between: `first` (old) and `second` (new).
fn switch_connections(second_connected: bool) -> Vec<ResolvedConnection> {
    vec![
        test_connection(
            "first",
            "deepseek",
            true,
            vec![test_model("old-model", Some(1_000_000), &["low", "high"])],
        ),
        test_connection(
            "second",
            "deepseek",
            second_connected,
            vec![test_model("new-model", Some(1_000_000), &["low", "medium", "high"])],
        ),
    ]
}

#[test]
fn a_queued_turn_uses_the_model_and_effort_chosen_mid_turn() {
    let connections = switch_connections(true);
    let config = Config::default();
    // The turn ended on `first`, then the person switched to `second/new-model` with `high`
    // while it ran; the saved metadata carries the new choice.
    let mut meta = test_meta("second", "new-model", Some("high"));
    meta.connection = Some(barehand_core::session::SessionConnection {
        id: "first".into(),
        service: "deepseek".into(),
        base_url: "https://first.invalid/v1".into(),
        style: barehand_core::models::ApiStyle::Chat,
        ..Default::default()
    });
    let prepared = prepare_next_waiting(meta, &connections, &config, true).expect("the queued turn prepares");
    assert_eq!(prepared.meta.provider.as_deref(), Some("second"));
    assert_eq!(prepared.meta.model.as_deref(), Some("new-model"));
    assert_eq!(prepared.meta.effort.as_deref(), Some("high"));
    assert_eq!(prepared.choice.reference.provider, "second");
    assert_eq!(prepared.choice.reference.model, "new-model");
    // The stale snapshot of the old connection is replaced by the new one.
    let snapshot = prepared.meta.connection.as_ref().expect("a connection snapshot");
    assert_eq!(snapshot.id, "second");
    assert_eq!(snapshot.base_url, "https://second.invalid/v1");
}

#[test]
fn a_queued_turn_routes_to_the_new_connection_not_the_old_one() {
    let connections = switch_connections(true);
    let config = Config::default();
    let meta = test_meta("second", "new-model", None);
    let prepared = prepare_next_waiting(meta, &connections, &config, true).expect("the queued turn prepares");
    let connection = connections
        .get(prepared.choice.connection_index)
        .expect("the new connection");
    let (style, base_url, _) = turn_wire(prepared.meta.connection.as_ref(), connection);
    assert_eq!(style, barehand_core::models::ApiStyle::Chat);
    assert_eq!(base_url, "https://second.invalid/v1");
}

#[test]
fn a_failed_model_connection_switch_is_reported_instead_of_falling_back_to_the_old_connection() {
    let config = Config::default();
    // The person picked `second/new-model` while the first turn ran on `first`; `second` is no
    // longer connected. The queued message must not fall back to `first/old-model`.
    let meta = test_meta("second", "new-model", None);
    let error = prepare_next_waiting(meta.clone(), &switch_connections(false), &config, true)
        .expect_err("the unconnected switch must fail");
    assert!(
        matches!(
            error,
            PrepareNextError::Unresolved(ModelResolveError::NotConnected { .. })
        ),
        "{error:?}"
    );
    // The same switch prepares normally once `second` is connected again.
    let prepared =
        prepare_next_waiting(meta, &switch_connections(true), &config, true).expect("the connected switch prepares");
    assert_eq!(prepared.choice.reference.provider, "second");
    // A connection that no longer exists at all is an error too, not a fallback.
    let removed = test_meta("gone", "new-model", None);
    let error = prepare_next_waiting(removed, &switch_connections(true), &config, true)
        .expect_err("the missing connection must fail");
    assert!(
        matches!(
            error,
            PrepareNextError::Unresolved(ModelResolveError::UnknownConnection(_))
        ),
        "{error:?}"
    );
}

#[test]
fn a_connected_connection_without_a_key_or_context_window_fails_with_a_typed_error() {
    let config = Config::default();
    let mut connections = switch_connections(true);
    connections[1].connected = true;
    connections[1].api_key = None;
    // resolve_model refuses an unconnected connection; a connected one missing its key is
    // caught by the turnable check.
    let error = prepare_next_waiting(test_meta("second", "new-model", None), &connections, &config, true)
        .expect_err("a missing API key must fail");
    assert!(matches!(error, PrepareNextError::Unusable(_)), "{error:?}");
    assert!(error.to_string().contains("API key"), "{error}");

    let connections = vec![
        test_connection(
            "first",
            "deepseek",
            true,
            vec![test_model("old-model", Some(1_000_000), &[])],
        ),
        test_connection("second", "deepseek", true, vec![test_model("no-window", None, &[])]),
    ];
    let error = prepare_next_waiting(test_meta("second", "no-window", None), &connections, &config, true)
        .expect_err("a missing context window must fail");
    assert!(matches!(error, PrepareNextError::Unusable(_)), "{error:?}");
    assert!(error.to_string().contains("context window"), "{error}");
}

#[test]
fn a_queued_turn_without_a_saved_model_uses_the_default_and_without_any_is_typed() {
    let connections = switch_connections(true);
    let mut config = Config::default();
    let unsaved = || SessionMeta {
        id: "session-1".into(),
        ..SessionMeta::default()
    };
    // No saved model and no usable connection: nothing can be sent.
    let error = prepare_next_waiting(unsaved(), &[], &config, true).expect_err("no model means no turn");
    assert_eq!(error, PrepareNextError::NoModel);
    // A saved model is never replaced by the default when its own connection is gone.
    config.default_model = Some("first/old-model".into());
    let error = prepare_next_waiting(test_meta("gone", "new-model", None), &connections, &config, true)
        .expect_err("the saved model must not fall back to the default");
    assert!(matches!(error, PrepareNextError::Unresolved(_)), "{error:?}");
    // With no saved model at all the default is used.
    let defaulted = prepare_next_waiting(unsaved(), &connections, &config, true).expect("the default model prepares");
    assert_eq!(defaulted.choice.reference.provider, "first");
    assert_eq!(defaulted.choice.reference.model, "old-model");
}

#[test]
fn a_queued_turn_fits_a_stale_effort_to_the_new_model_and_keeps_persistent_only_on_responses() {
    let config = Config::default();
    // `second` has a Responses connection; it is built with the Responses service style.
    let chat_connections = vec![test_connection(
        "second",
        "deepseek",
        true,
        vec![test_model("new-model", Some(1_000_000), &["low", "medium", "high"])],
    )];
    let mut meta = test_meta("second", "new-model", Some("xhigh"));
    let prepared = prepare_next_waiting(meta.clone(), &chat_connections, &config, true).expect("prepared");
    assert_eq!(
        prepared.meta.effort.as_deref(),
        Some("high"),
        "xhigh is fitted to the closest offered level"
    );
    assert_eq!(prepared.meta.effort.as_deref(), Some("high"));

    // A model with no effort list keeps the chosen level; the turnable check passes too.
    meta.effort = Some("high".into());
    let mut connections = vec![test_connection(
        "second",
        "deepseek",
        true,
        vec![test_model("new-model", Some(1_000_000), &[])],
    )];
    let prepared = prepare_next_waiting(meta.clone(), &connections, &config, true).expect("prepared");
    assert_eq!(prepared.meta.effort.as_deref(), Some("high"));

    // `persistent` is offered only on a Responses connection listing it, and falls back
    // otherwise.
    let persistent_model = test_model("resp-model", Some(1_000_000), &["low", "high", "persistent"]);
    let mut responses = test_connection("second", "deepseek", true, vec![persistent_model]);
    responses.style = barehand_core::models::ApiStyle::Responses;
    let prepared = prepare_next_waiting(
        test_meta("second", "resp-model", Some("persistent")),
        &[responses.clone()],
        &config,
        true,
    )
    .expect("prepared");
    assert_eq!(prepared.meta.effort.as_deref(), Some("persistent"));
    responses.style = barehand_core::models::ApiStyle::Chat;
    let prepared = prepare_next_waiting(
        test_meta("second", "resp-model", Some("persistent")),
        &[responses],
        &config,
        true,
    )
    .expect("prepared");
    assert_eq!(
        prepared.meta.effort.as_deref(),
        Some("high"),
        "Chat keeps persistent out of its levels"
    );

    // A conversation effort that the model still offers is kept as chosen.
    connections[0].models[0].efforts = vec!["low".into(), "high".into()];
    meta.effort = Some("high".into());
    let prepared = prepare_next_waiting(meta, &connections, &config, true).expect("prepared");
    assert_eq!(prepared.meta.effort.as_deref(), Some("high"));
}

#[test]
fn a_queued_turn_needs_the_powershell_engine() {
    let connections = switch_connections(true);
    let error = prepare_next_waiting(
        test_meta("second", "new-model", None),
        &connections,
        &Config::default(),
        false,
    )
    .expect_err("no engine means no turn");
    assert!(matches!(error, PrepareNextError::Unusable(_)), "{error:?}");
    assert!(error.to_string().contains("PowerShell"), "{error}");
}

#[cfg(windows)]
fn shared_test_event_proxy() -> winit::event_loop::EventLoopProxy<crate::gui::UserEvent> {
    static PROXY: std::sync::OnceLock<winit::event_loop::EventLoopProxy<crate::gui::UserEvent>> =
        std::sync::OnceLock::new();
    PROXY
        .get_or_init(|| {
            use winit::platform::windows::EventLoopBuilderExtWindows;
            let (tx, rx) = mpsc::channel();
            thread::Builder::new()
                .name("barehand-test-event-loop".into())
                .spawn(move || {
                    let event_loop = winit::event_loop::EventLoop::<crate::gui::UserEvent>::with_user_event()
                        .with_any_thread(true)
                        .build()
                        .expect("one test event loop for the process");
                    tx.send(event_loop.create_proxy())
                        .expect("receiver waiting for the proxy");
                    // Keep the EventLoop alive (and never dropped) while tests hold proxies
                    // to it. Tests never pump this loop or create windows on it.
                    loop {
                        thread::park();
                    }
                })
                .expect("spawn event loop thread");
            rx.recv().expect("event loop proxy delivered")
        })
        .clone()
}

#[cfg(windows)]
#[test]
fn ctrl_f_scope_toggle_end_to_end_finds_unfolds_and_scrolls_to_work_matches() {
    let root = test_app_root("find-e2e");
    let paths = Paths::rooted(&root);
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    barehand_ui::motion::set_enabled(&ctx, false);
    let mut app = App::new(&ctx, paths, Config::default(), false, shared_test_event_proxy(), None);
    app.splash = None;
    app.splash_considered = true;

    let tool_symbol = super::conversation::test_symbol("find-tool");
    // Enough earlier turns that the match is off screen and the log can actually scroll to
    // it: a jump clamps to the range the log can reach, so a short log is already showing
    // everything there is.
    let mut items = Vec::new();
    for turn in 0..12u32 {
        items.push(ConvItem::User {
            text: format!("Earlier question {turn} about the release plan and its steps."),
            images: Vec::new(),
            audio: Vec::new(),
            queued: false,
            user_index: turn,
            ts: turn as f64,
        });
        items.push(ConvItem::Assistant {
            text: format!("Earlier answer {turn}: the plan stays the same, step by step."),
            ts: turn as f64 + 0.5,
            final_reply: true,
            decode_tps: None,
        });
    }
    let tool_index = items.len() + 2;
    items.extend([
        ConvItem::User {
            text: "release plan".into(),
            images: Vec::new(),
            audio: Vec::new(),
            queued: false,
            user_index: 12,
            ts: 0.0,
        },
        ConvItem::Assistant {
            text: "Working on it.".into(),
            ts: 1.0,
            final_reply: false,
            decode_tps: None,
        },
        ConvItem::Tool {
            id: tool_symbol,
            name: "run_command".into(),
            args: serde_json::json!({"command": "echo toolneedleunique"}),
            result: Some(conversation::ToolResultInfo {
                sleep_end: None,
                duration_ms: 0,
                exit_code: Some(0),
                killed: false,
                cancelled: false,
                result: "output has toolneedleunique".into(),
            }),
            ts: 2.0,
        },
        ConvItem::Assistant {
            text: "Release is ready.".into(),
            ts: 4.0,
            final_reply: true,
            decode_tps: None,
        },
        ConvItem::TurnEnd {
            status: "completed".into(),
            summary: "done".into(),
            ts: 4.1,
        },
    ]);
    app.view_session = Some("find-e2e-session".to_owned());
    app.view_new = false;
    app.replace_view_items(Arc::new(items));
    app.conversation_scroll_to_bottom = false;
    app.find.close();

    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1120.0, 760.0));
    let mut now = 10.0_f64;
    let mut step = |app: &mut App, events: Vec<egui::Event>| {
        now += 0.05;
        let mut output = ctx.run_ui(
            egui::RawInput {
                time: Some(now),
                predicted_dt: 0.05,
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| app.ui(ui),
        );
        output.textures_delta.clear();
    };
    let click = |pos: Pos2| {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    };

    for _ in 0..5 {
        step(&mut app, Vec::new());
    }
    let key_ctrl = |key, pressed| egui::Event::Key {
        key,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers: egui::Modifiers::CTRL,
    };
    step(
        &mut app,
        vec![key_ctrl(egui::Key::F, true), key_ctrl(egui::Key::F, false)],
    );
    assert!(app.find.open, "Ctrl+F opens the find bar");
    step(&mut app, Vec::new());
    assert!(
        ctx.memory(|m| m.has_focus(Id::unique("conversation-find-query"))),
        "the query field receives keyboard focus"
    );
    step(&mut app, vec![egui::Event::Text("toolneedleunique".into())]);
    assert_eq!(app.find.query, "toolneedleunique");
    for _ in 0..3 {
        step(&mut app, Vec::new());
    }
    assert_eq!(app.find.counter(), "0/0", "default scope hides tool output");
    assert!(app.find.scope_matches_work());
    assert!(!app.conversation_ui.open_tools.contains(&tool_symbol));

    let scope_rect = ctx
        .read_response(Id::unique("find-scope-toggle"))
        .expect("scope toggle painted")
        .rect;
    let scope_center = scope_rect.center();
    step(&mut app, click(scope_center));
    for _ in 0..30 {
        step(&mut app, Vec::new());
    }
    assert!(app.find.include_work, "clicking scope icon enables work history");
    assert_ne!(app.find.counter(), "0/0", "work match becomes visible");
    assert_eq!(
        app.find.hit().map(|(item, _)| item),
        Some(tool_index),
        "the first match is on the tool item"
    );
    assert!(
        app.conversation_ui.open_tools.contains(&tool_symbol),
        "reveal_find_target opened the tool card"
    );
    let exact = app
        .conversation_ui
        .find_target_rect
        .expect("the matched text rectangle is computed after unfolding");
    let viewport = app.conversation_viewport.expect("log viewport exists");
    assert!(
        (exact.center().y - viewport.center().y).abs() < 30.0,
        "the match is scrolled near the viewport centre: target {exact:?}, viewport {viewport:?}"
    );

    // Turning scope back off returns to conversation-only matches (none for this query).
    step(&mut app, click(scope_center));
    for _ in 0..10 {
        step(&mut app, Vec::new());
    }
    assert!(!app.find.include_work);
    assert_eq!(app.find.counter(), "0/0");

    ctx.memory_mut(|memory| memory.request_focus(Id::unique("composer-input")));
    step(&mut app, vec![]);
    step(&mut app, vec![egui::Event::Text("/re".into())]);
    assert!(app.slash.is_active());
    let escape = || {
        [true, false]
            .map(|pressed| egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            })
            .to_vec()
    };
    step(&mut app, escape());
    assert!(!app.slash.is_active());
    assert!(app.find.open, "the foreground completion owns the first Escape");
    step(&mut app, escape());
    assert!(!app.find.open);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn find_scope_weights_follow_the_animation_and_show_one_glyph_at_rest() {
    assert_eq!(
        find_scope_weights(0.0),
        (1.0, 0.0),
        "default scope is messages and final replies"
    );
    assert_eq!(
        find_scope_weights(1.0),
        (0.0, 1.0),
        "widened scope is every journal event"
    );
    let (chat, list) = find_scope_weights(0.4);
    assert!((chat - 0.6).abs() < 1e-6 && (list - 0.4).abs() < 1e-6);
    assert!(
        (chat + list - 1.0).abs() < 1e-6,
        "the two glyphs cross-fade, they never both vanish"
    );
    // Out-of-range input cannot hide both glyphs.
    assert_eq!(find_scope_weights(-3.0), (1.0, 0.0));
    assert_eq!(find_scope_weights(7.0), (0.0, 1.0));
}

#[test]
fn find_scope_glyph_paints_chat_by_default_and_list_only_when_widened() {
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 120.0));
    let center = Pos2::new(60.0, 60.0);
    let color = Color32::from_rgb(20, 20, 20);
    let size = 15.0;

    // Learn which atlas uv belongs to which glyph by painting each one on its own.
    let mut icons = IconCache::new();
    let mut reference: Vec<(Pos2, &'static str)> = Vec::new();
    for name in ["chat", "list"] {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let painter = ui.painter().clone();
                icons.paint(
                    &ctx,
                    &painter,
                    name,
                    Rect::from_center_size(center, Vec2::splat(size)),
                    color,
                );
            },
        );
        output.textures_delta.clear();
        let uv = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Mesh(mesh) => mesh.vertices.first().map(|vertex| vertex.uv),
                _ => None,
            })
            .unwrap_or_else(|| panic!("the {name} glyph painted no mesh"));
        reference.push((uv, name));
    }
    assert_eq!(reference.len(), 2, "chat and list occupy different atlas regions");
    assert!(
        reference[0].0 != reference[1].0,
        "chat and list must not share an atlas region"
    );

    let painted = |icons: &mut IconCache, progress: f32| -> Vec<(String, u8)> {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                let painter = ui.painter().clone();
                paint_find_scope_glyph(&ctx, &painter, icons, center, size, color, progress);
            },
        );
        output.textures_delta.clear();
        output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Mesh(mesh) => {
                    let uv = mesh.vertices.first()?.uv;
                    let name = reference
                        .iter()
                        .find(|(candidate, _)| *candidate == uv)
                        .map_or("unknown", |(_, name)| *name);
                    Some((name.to_owned(), mesh.vertices.first()?.color.a()))
                }
                _ => None,
            })
            .collect()
    };

    assert_eq!(
        painted(&mut icons, 0.0),
        vec![("chat".to_owned(), 255)],
        "the default scope shows the conversation glyph at full strength"
    );
    assert_eq!(
        painted(&mut icons, 1.0),
        vec![("list".to_owned(), 255)],
        "the widened scope shows the all-events glyph at full strength"
    );
    let mid = painted(&mut icons, 0.5);
    assert_eq!(mid.len(), 2, "mid-slide both glyphs are on screen: {mid:?}");
    assert!(mid.iter().all(|(_, alpha)| *alpha > 0 && *alpha < 255), "{mid:?}");
}

#[cfg(windows)]
#[test]
fn workbench_slide_answers_on_the_click_and_leaves_nothing_to_snap_at_rest() {
    // 1600 keeps the menu docked, so only the workbench moves. 1120 is the reported case: the
    // page is narrow enough that opening the workbench would rewrap the transcript.
    for window_width in [1600.0_f32, 1120.0_f32] {
        let root = test_app_root("slide");
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, true);
        let mut app = App::new(
            &ctx,
            Paths::rooted(&root),
            Config::default(),
            false,
            shared_test_event_proxy(),
            None,
        );
        app.splash = None;
        app.splash_considered = true;
        app.cfg.window.menubar_visible = true;
        app.cfg.window.workbench_width = 500.0;
        app.view_session = Some("slide-session".to_owned());
        app.view_new = false;
        app.replace_view_items(Arc::new(vec![
            ConvItem::User {
                text: "a question long enough to wrap across more than one line of the log column".into(),
                images: Vec::new(),
                audio: Vec::new(),
                queued: false,
                user_index: 0,
                ts: 0.0,
            },
            ConvItem::Assistant {
                text: "an answer long enough to wrap across more than one line of the log column".into(),
                ts: 1.0,
                final_reply: true,
                decode_tps: None,
            },
            ConvItem::TurnEnd {
                status: "completed".into(),
                summary: String::new(),
                ts: 1.1,
            },
        ]));
        app.conversation_scroll_to_bottom = false;

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(window_width, 900.0));
        let mut now = 100.0_f64;
        let mut step = |app: &mut App| {
            now += 1.0 / 60.0;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(now),
                    predicted_dt: 1.0 / 60.0,
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| app.ui(ui),
            );
            output.textures_delta.clear();
        };
        let sample = |app: &App| {
            (
                app.conversation_viewport.expect("log viewport").right(),
                app.conversation_ui.last_layout_width().expect("log layout width"),
                app.log_column_now.0,
            )
        };

        for _ in 0..8 {
            step(&mut app);
        }
        let (closed_right, closed_layout, closed_left) = sample(&app);
        assert!(!app.workbench.open);

        let workbench_width = workbench_settled_width(
            window_width,
            if dock_menubar(window_width, true, true) {
                264.0
            } else {
                0.0
            },
            500.0,
        );
        assert!(workbench_width > 0.0);

        // --- open ---
        app.workbench.open = true;
        let mut opening = Vec::new();
        for _ in 0..45 {
            step(&mut app);
            opening.push(sample(&app));
        }
        let (open_right, open_layout, open_left) = *opening.last().expect("frames");
        assert!(
            (opening[0].0 - closed_right).abs() < 2.0,
            "the page jumped on the first frame of the opening slide: {} -> {}",
            closed_right,
            opening[0].0
        );
        assert!(
            (opening[0].2 - closed_left).abs() < 1.0,
            "the column jumped on the first frame of the opening slide: {} -> {}",
            closed_left,
            opening[0].2
        );
        let settled_at = opening
            .iter()
            .position(|(right, _, _)| (right - open_right).abs() < 0.5)
            .expect("the slide settles");
        assert!(
            settled_at > 3,
            "the opening slide must travel over several frames, not snap"
        );
        for (index, (right, layout, left)) in opening.iter().enumerate() {
            if index > 0 {
                assert!(
                    *right <= opening[index - 1].0 + 1.0,
                    "the page moved back while opening at frame {index}: {:?}",
                    &opening[index.saturating_sub(3)..=index]
                );
                assert!(
                    *left <= opening[index - 1].2 + 0.5,
                    "the column moved away from its resting place while opening at frame {index}: {:?}",
                    &opening[index.saturating_sub(3)..=index]
                );
            }
            // One rewrap, on the click. Nothing is left for the settle frame to change.
            assert!(
                (*layout - open_layout).abs() < 0.01,
                "the transcript rewrapped after the click (frame {index}): {layout} != {open_layout}"
            );
        }
        assert!(
            ((closed_right - open_right) - workbench_width).abs() < 40.0,
            "the page gave up {} px for a {workbench_width} px workbench",
            closed_right - open_right
        );
        assert!(
            (open_layout - closed_layout).abs() < 0.01 || open_layout < closed_layout,
            "an opened workbench may only narrow the settled column"
        );

        // --- close ---
        app.workbench.open = false;
        let mut closing = Vec::new();
        for _ in 0..45 {
            step(&mut app);
            closing.push(sample(&app));
        }
        let (reclosed_right, reclosed_layout, reclosed_left) = *closing.last().expect("frames");
        assert!(
            (closing[0].0 - open_right).abs() < 2.0,
            "the page jumped on the first frame of the closing slide: {} -> {}",
            open_right,
            closing[0].0
        );
        assert!(
            (closing[0].2 - open_left).abs() < 1.0,
            "the column jumped on the first frame of the closing slide: {} -> {}",
            open_left,
            closing[0].2
        );
        let closed_at = closing
            .iter()
            .position(|(right, _, _)| (right - reclosed_right).abs() < 0.5)
            .expect("the slide settles");
        assert!(
            closed_at > 3,
            "the closing slide must travel over several frames, not snap"
        );
        for (index, (right, layout, left)) in closing.iter().enumerate() {
            if index > 0 {
                assert!(
                    *right >= closing[index - 1].0 - 1.0,
                    "the page moved forward while closing at frame {index}: {:?}",
                    &closing[index.saturating_sub(3)..=index]
                );
                assert!(
                    *left >= closing[index - 1].2 - 0.5,
                    "the column moved away from its resting place while closing at frame {index}: {:?}",
                    &closing[index.saturating_sub(3)..=index]
                );
            }
            assert!(
                (*layout - reclosed_layout).abs() < 0.01,
                "the transcript rewrapped after the click (frame {index}): {layout} != {reclosed_layout}"
            );
        }
        assert!(
            (reclosed_right - closed_right).abs() < 2.0,
            "closing must restore the page edge: {reclosed_right} vs {closed_right}"
        );
        assert!(
            (reclosed_layout - closed_layout).abs() < 0.01,
            "closing must restore the settled column: {reclosed_layout} vs {closed_layout}"
        );
        assert!(
            (reclosed_left - closed_left).abs() < 0.5,
            "closing must restore the column inset: {reclosed_left} vs {closed_left}"
        );
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(windows)]
#[test]
fn workbench_splitter_tracks_drag_resets_and_preserves_preferences_on_narrow_screens() {
    let (mut app, root) = test_app("workbench-splitter");
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    motion::set_enabled(&ctx, true);
    app.splash = None;
    app.splash_considered = true;
    app.workbench.open = true;
    app.view_new = false;
    app.view_session = Some("resize".into());
    let mut time = 10.0;
    let mut frame = |app: &mut App, width, events| {
        time += 1.0 / 60.0;
        ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 900.0))),
                time: Some(time),
                events,
                ..Default::default()
            },
            |ui| app.ui(ui),
        )
        .drop_without_applying_deltas();
    };
    let seam = || ctx.read_response(splitter_id()).unwrap().rect.center();
    let wide = 1600.0;
    for _ in 0..4 {
        frame(&mut app, wide, vec![]);
    }
    assert_eq!(seam().x, 1100.0);
    let press = Pos2::new(seam().x - 3.0, HEADER_HEIGHT * 0.5);
    assert!(ctx.read_response(splitter_id()).unwrap().interact_rect.contains(press));
    assert!(!app.titlebar_regions.iter().any(|region| region.contains(press)));
    let pointer = press - Vec2::new(120.0, 0.0);
    frame(&mut app, wide, click_at(press)[..2].to_vec());
    frame(&mut app, wide, vec![egui::Event::PointerMoved(pointer)]);
    frame(&mut app, wide, vec![]);
    assert_eq!(app.cfg.window.workbench_width, 500.0, "no config writes while tracking");
    assert!(seam().x > 980.0 && seam().x < 1100.0, "eased drag: {:?}", seam());
    frame(&mut app, wide, click_at(pointer)[2..].to_vec());
    assert_eq!(app.cfg.window.workbench_width, 620.0);
    for _ in 0..18 {
        frame(&mut app, wide, vec![]);
    }
    assert_eq!(seam().x, 980.0);
    assert!((app.conversation_viewport.unwrap().right() - seam().x).abs() < 1.0);
    frame(&mut app, 1120.0, vec![]);
    assert!((seam().x - 649.6).abs() < 0.01);
    for _ in 0..30 {
        frame(&mut app, 1120.0, vec![]);
    }
    assert!(!app.slide_in_flight);
    frame(&mut app, 720.0, vec![]);
    assert!(ctx.read_response(splitter_id()).is_none());
    assert_eq!(app.workbench_settled_width, 640.0);
    for _ in 0..18 {
        frame(&mut app, wide, vec![]);
    }
    assert_eq!(seam().x, 980.0);
    for _ in 0..2 {
        frame(&mut app, wide, click_at(seam()));
    }
    assert_eq!(app.cfg.window.workbench_width, WindowState::DEFAULT_WORKBENCH_WIDTH);
    for _ in 0..4 {
        frame(&mut app, wide, vec![]);
    }
    assert!(seam().x > 1040.0 && seam().x < 1100.0, "non-linear reset: {:?}", seam());
    for _ in 0..16 {
        frame(&mut app, wide, vec![]);
    }
    assert_eq!(seam().x, 1100.0);
    assert!(!app.slide_in_flight);
    // Reduced motion snaps, and a fresh profile read gets the custom width.
    motion::set_enabled(&ctx, false);
    let press = seam();
    frame(&mut app, wide, click_at(press)[..2].to_vec());
    frame(&mut app, wide, vec![egui::Event::PointerMoved(pointer)]);
    assert_eq!(seam().x, pointer.x);
    frame(&mut app, wide, click_at(pointer)[2..].to_vec());
    app.shutdown();
    assert_eq!(
        Config::load(&app.paths).unwrap().window.workbench_width,
        wide - pointer.x
    );
    let _ = std::fs::remove_dir_all(root);
}

/// The whole workbench layer moves with the slide, so its controls must answer the pointer where
/// they are drawn, not where they will settle.
#[cfg(windows)]
#[test]
fn a_moving_workbench_answers_clicks_where_it_is_painted() {
    let root = test_app_root("slide-hit");
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    barehand_ui::motion::set_enabled(&ctx, true);
    let mut app = App::new(
        &ctx,
        Paths::rooted(&root),
        Config::default(),
        false,
        shared_test_event_proxy(),
        None,
    );
    app.splash = None;
    app.splash_considered = true;
    app.view_session = Some("slide-hit-session".to_owned());
    app.view_new = false;
    app.replace_view_items(Arc::new(vec![ConvItem::User {
        text: "a question".into(),
        images: Vec::new(),
        audio: Vec::new(),
        queued: false,
        user_index: 0,
        ts: 0.0,
    }]));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0));
    let mut now = 10.0_f64;
    let mut step = |app: &mut App| {
        now += 1.0 / 60.0;
        let mut output = ctx.run_ui(
            egui::RawInput {
                time: Some(now),
                predicted_dt: 1.0 / 60.0,
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| app.ui(ui),
        );
        output.textures_delta.clear();
    };
    for _ in 0..6 {
        step(&mut app);
    }
    app.workbench.open = true;
    for _ in 0..3 {
        step(&mut app);
    }
    let layer = egui::LayerId::new(egui::Order::Background, Id::unique("workbench-layer"));
    let translation = ctx
        .layer_transform_to_global(layer)
        .expect("the workbench layer carries the slide transform")
        .translation;
    assert!(
        translation.x > 40.0,
        "mid-slide the workbench is offset: {translation:?}"
    );
    let selector = app.workbench.selector_rect.expect("selector painted");
    let painted = selector.center() + Vec2::new(translation.x, 0.0);
    let hits = ctx.widget_hits_at(painted);
    assert_eq!(
        hits.click.map(|widget| widget.id),
        Some(Id::unique("workbench-selector")),
        "the pointer over the painted chip must reach it mid-slide"
    );
    let settled = ctx.widget_hits_at(selector.center());
    assert_ne!(
        settled.click.map(|widget| widget.id),
        Some(Id::unique("workbench-selector")),
        "the chip's resting place is not its live target while the workbench is still moving"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// The narrow menubar travels on its own layer transform too: its controls must answer the
/// pointer where they are drawn for the whole slide, not at the x they will settle at.
#[cfg(windows)]
#[test]
fn a_moving_overlay_menubar_answers_clicks_where_it_is_painted() {
    let root = test_app_root("overlay-hit");
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    barehand_ui::motion::set_enabled(&ctx, true);
    let mut app = App::new(
        &ctx,
        Paths::rooted(&root),
        Config::default(),
        false,
        shared_test_event_proxy(),
        None,
    );
    app.splash = None;
    app.splash_considered = true;
    app.view_session = Some("overlay-hit-session".to_owned());
    app.view_new = false;
    app.replace_view_items(Arc::new(vec![ConvItem::User {
        text: "a question".into(),
        images: Vec::new(),
        audio: Vec::new(),
        queued: false,
        user_index: 0,
        ts: 0.0,
    }]));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 900.0));
    let mut now = 10.0_f64;
    let mut step = |app: &mut App| {
        now += 1.0 / 60.0;
        let mut output = ctx.run_ui(
            egui::RawInput {
                time: Some(now),
                predicted_dt: 1.0 / 60.0,
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| app.ui(ui),
        );
        output.textures_delta.clear();
    };
    for _ in 0..6 {
        step(&mut app);
    }
    app.nav_open = true;
    for _ in 0..3 {
        step(&mut app);
    }
    let layer = menubar_overlay_layer();
    let translation = ctx
        .layer_transform_to_global(layer)
        .expect("the overlay menubar layer carries the slide transform")
        .translation;
    assert!(
        translation.x < -40.0,
        "mid-slide the overlay menubar is offset: {translation:?}"
    );
    let width = (screen.width() * 0.86).clamp(210.0, 300.0).min(screen.width());
    let nav_width = width - MENUBAR_PAD * 2.0;
    let row_height = 13.0 * BODY_LINE + 18.0;
    let local = Pos2::new(MENUBAR_PAD + nav_width * 0.5, HEADER_HEIGHT + 8.0 + row_height * 0.5);
    let painted = local + translation;
    let hits = ctx.widget_hits_at(painted);
    assert_eq!(
        hits.click.map(|widget| widget.id),
        Some(Id::unique("menubar-new")),
        "the pointer over the painted nav row must reach it mid-slide"
    );
    let settled = ctx.widget_hits_at(local);
    assert_ne!(
        settled.click.map(|widget| widget.id),
        Some(Id::unique("menubar-new")),
        "the row's resting place is not its live target while the overlay is still moving"
    );
    // Once the slide is over and the menu layer is hidden, its old hit target must be
    // released instead of intercepting a pointer press over the page.
    app.nav_open = false;
    for _ in 0..40 {
        step(&mut app);
    }
    let closed = ctx.widget_hits_at(local);
    assert_ne!(
        closed.click.map(|widget| widget.id),
        Some(Id::unique("menubar-new")),
        "the closed overlay menubar must not keep answering the pointer at its old position"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// The three window buttons must answer with the Workbench open, in both the wide and the
/// narrow layout. The workbench paints on a layer above the page, and a scope registers its own
/// rectangle as a hover target: one scope spanning the whole workbench used to cover the window
/// controls, and egui stops looking for widgets below the top-most layer under the pointer.
#[cfg(windows)]
#[test]
fn window_controls_answer_with_the_workbench_open() {
    for window_width in [1440.0_f32, 720.0] {
        let root = test_app_root("caption");
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        fonts::install(&ctx);
        barehand_ui::motion::set_enabled(&ctx, false);
        let mut app = App::new(
            &ctx,
            Paths::rooted(&root),
            Config::default(),
            false,
            shared_test_event_proxy(),
            None,
        );
        app.splash = None;
        app.splash_considered = true;
        app.workbench.open = true;
        app.view_session = Some("caption-session".to_owned());
        app.view_new = false;
        app.replace_view_items(Arc::new(vec![ConvItem::User {
            text: "a question".into(),
            images: Vec::new(),
            audio: Vec::new(),
            queued: false,
            user_index: 0,
            ts: 0.0,
        }]));
        app.conversation_scroll_to_bottom = false;

        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(window_width, 900.0));
        let mut now = 10.0_f64;
        let mut step = |app: &mut App, events: Vec<egui::Event>| {
            now += 1.0 / 60.0;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    time: Some(now),
                    predicted_dt: 1.0 / 60.0,
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| app.ui(ui),
            );
            output.textures_delta.clear();
            output
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .map(|viewport| viewport.commands.clone())
                .unwrap_or_default()
        };
        for _ in 0..8 {
            step(&mut app, Vec::new());
        }

        let controls_left = window_width - CAPTION_WIDTH;
        let controls_top = (HEADER_HEIGHT - 30.0) * 0.5;
        // Minimize, maximize/restore and close, in that order.
        for (index, expected) in [
            (0usize, egui::ViewportCommand::Minimized(true)),
            (1, egui::ViewportCommand::Maximized(true)),
            (2, egui::ViewportCommand::Close),
        ] {
            let pos = Pos2::new(controls_left + index as f32 * 34.0 + 15.0, controls_top + 15.0);
            let commands = step(&mut app, click_at(pos));
            assert!(
                commands.contains(&expected),
                "window button {index} did not answer at {window_width}px with the Workbench open: {commands:?}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(windows)]
#[test]
fn a_timeline_jump_travels_once_and_never_past_an_edge() {
    let root = test_app_root("tl-jump");
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    barehand_ui::motion::set_enabled(&ctx, true);
    let mut app = App::new(
        &ctx,
        Paths::rooted(&root),
        Config::default(),
        false,
        shared_test_event_proxy(),
        None,
    );
    app.splash = None;
    app.splash_considered = true;
    let mut items = Vec::new();
    for turn in 0..40u32 {
        items.push(ConvItem::User {
            text: format!("Turn {turn}: what does step {turn} change in the layout?"),
            images: Vec::new(),
            audio: Vec::new(),
            queued: false,
            user_index: turn,
            ts: turn as f64,
        });
        items.push(ConvItem::Assistant {
            text: format!(
                "Step {turn} moved the row by {} points and kept the column aligned.",
                turn * 2
            ),
            ts: turn as f64 + 0.5,
            final_reply: true,
            decode_tps: None,
        });
        items.push(ConvItem::TurnEnd {
            status: "completed".into(),
            summary: String::new(),
            ts: turn as f64 + 0.6,
        });
    }
    app.view_session = Some("tl-explore".to_owned());
    app.view_new = false;
    app.replace_view_items(Arc::new(items));
    app.conversation_scroll_to_bottom = true;

    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1337.0, 935.0));
    let mut now = 10.0_f64;
    let mut step = |app: &mut App, events: Vec<egui::Event>| {
        now += 1.0 / 60.0;
        let mut output = ctx.run_ui(
            egui::RawInput {
                time: Some(now),
                predicted_dt: 1.0 / 60.0,
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| app.ui(ui),
        );
        output.textures_delta.clear();
    };
    for _ in 0..40 {
        step(&mut app, Vec::new());
    }
    let inner = app.conversation_viewport.expect("log viewport");
    let composer_top = app.toast_obstacle.top();
    let max_offset = (app.conversation_content_height - inner.height()).max(0.0);
    assert!(
        max_offset > 1000.0,
        "the fixture is long enough to travel: {max_offset}"
    );
    let rail = timeline::viewport(inner, composer_top, 80);
    // Drag from the last page toward older ticks. A tap after settling must
    // select an older item, without scrolling or clicking the log underneath.
    let touch = |pos, phase| egui::Event::Touch {
        device_id: egui::TouchDeviceId(1),
        id: egui::TouchId(1),
        phase,
        pos,
        force: None,
    };
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        pressed,
        button: egui::PointerButton::Primary,
        modifiers: Default::default(),
    };
    let mut p = rail.center() - Vec2::new(0.0, 60.0);
    step(
        &mut app,
        vec![
            touch(p, egui::TouchPhase::Start),
            egui::Event::PointerMoved(p),
            button(p, true),
        ],
    );
    for _ in 0..6 {
        p.y += 18.0;
        step(
            &mut app,
            vec![touch(p, egui::TouchPhase::Move), egui::Event::PointerMoved(p)],
        );
    }
    step(
        &mut app,
        vec![
            touch(p, egui::TouchPhase::End),
            button(p, false),
            egui::Event::PointerGone,
        ],
    );
    for _ in 0..100 {
        step(&mut app, Vec::new());
    }
    assert!(app.reading_jump.is_none());
    assert!((app.conversation_scroll_offset - max_offset).abs() < 2.0);
    step(&mut app, click_at(rail.center_bottom() - Vec2::new(0.0, 9.0)));
    for _ in 0..120 {
        step(&mut app, Vec::new());
    }
    assert!(
        app.conversation_scroll_offset < max_offset - 10.0,
        "a touch drag must expose earlier ticks"
    );

    let mut travel = |app: &mut App, pos: Pos2, scroll: Option<(egui::MouseWheelSource, f32)>| {
        if let Some((source, delta)) = scroll {
            let before = app.conversation_scroll_offset;
            let wheel = |phase, dy| egui::Event::MouseWheel {
                time: None,
                unit: if source == egui::MouseWheelSource::Wheel {
                    egui::MouseWheelUnit::Line
                } else {
                    egui::MouseWheelUnit::Point
                },
                delta: Vec2::new(0.0, dy),
                phase,
                source,
                modifiers: egui::Modifiers::NONE,
            };
            step(app, vec![egui::Event::PointerMoved(rail.center())]);
            if source == egui::MouseWheelSource::Wheel {
                step(app, vec![wheel(egui::TouchPhase::Move, delta)]);
            } else {
                step(app, vec![wheel(egui::TouchPhase::Start, 0.0)]);
                step(app, vec![wheel(egui::TouchPhase::Move, delta)]);
                step(app, vec![wheel(egui::TouchPhase::End, 0.0)]);
            }
            for _ in 0..90 {
                step(app, Vec::new());
            }
            assert!(
                (app.conversation_scroll_offset - before).abs() < 1.0,
                "{source:?} scrolled the log behind the rail"
            );
        }
        step(app, click_at(pos));
        let mut offsets = vec![app.conversation_scroll_offset];
        for _ in 0..120 {
            step(app, Vec::new());
            offsets.push(app.conversation_scroll_offset);
            if app.reading_jump.is_none() {
                break;
            }
        }
        offsets
    };

    // The first tick sits at the very top: centring it would ask for a negative offset. The
    // jump must land on the edge instead of bouncing in rubber-band overscroll, and it must
    // end; the scroll area's own target animation neither clamped nor settled.
    let to_top = travel(
        &mut app,
        rail.center_top() + Vec2::new(0.0, 9.0),
        Some((egui::MouseWheelSource::Wheel, 120.0)),
    );
    assert!(app.reading_jump.is_none(), "the jump to the top never ended");
    assert_eq!(
        to_top.last().copied().unwrap_or(-1.0).round(),
        0.0,
        "it lands on the top edge"
    );
    for pair in to_top.windows(2) {
        assert!(pair[1] <= pair[0] + 0.5, "the travel to the top reversed: {to_top:?}");
        assert!(
            pair[1] >= -0.01,
            "the travel to the top overshot past the start: {to_top:?}"
        );
    }
    let first_step = to_top[0] - to_top[1];
    assert!(
        first_step < 0.35 * max_offset,
        "the first frame teleported {first_step} of {max_offset}"
    );
    assert!(
        to_top.len() > 8,
        "the travel must take several frames, not snap: {}",
        to_top.len()
    );

    // The last tick sits at the very bottom: the same clamp on the other edge.
    let to_bottom = travel(
        &mut app,
        rail.center_bottom() - Vec2::new(0.0, 9.0),
        Some((egui::MouseWheelSource::NativeTrackpad, -1400.0)),
    );
    assert!(app.reading_jump.is_none(), "the jump to the bottom never ended");
    assert!(
        (to_bottom.last().copied().unwrap_or(0.0) - max_offset).abs() < 2.0,
        "it lands on the bottom edge: {:?} vs {max_offset}",
        to_bottom.last()
    );
    for pair in to_bottom.windows(2) {
        assert!(
            pair[1] >= pair[0] - 0.5,
            "the travel to the bottom reversed: {to_bottom:?}"
        );
        assert!(
            pair[1] <= max_offset + 0.01,
            "the travel to the bottom overshot past the end: {to_bottom:?}"
        );
    }

    // A middle tick is centred: neither edge is involved.
    let to_middle = travel(&mut app, rail.center() + Vec2::new(0.0, 9.0), None);
    assert!(app.reading_jump.is_none(), "the jump to the middle never ended");
    let middle = to_middle.last().copied().unwrap_or(0.0);
    assert!(
        middle > 1.0 && middle < max_offset - 1.0,
        "a middle tick stays inside: {middle}"
    );
    for pair in to_middle.windows(2) {
        assert!(
            pair[1] <= pair[0] + 0.5,
            "the travel to the middle reversed: {to_middle:?}"
        );
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn side_chat_configures_history_model_and_effort_independently_of_the_main_turn() {
    use barehand_core::config::{SideChatContext, SideChatEffort, SideChatModel};
    let (mut app, root) = test_app("side-options");
    app.connections = switch_connections(true);
    app.cfg.default_model = Some("second/new-model".into());
    let mut meta = test_meta("first", "old-model", Some("low"));
    meta.id = app.store.create("work").unwrap().id;
    app.view_new = false;
    app.view_session = Some(meta.id.clone());
    app.sessions = vec![meta.clone()];
    let prepare = |app: &mut App| {
        let choice = app.side_model_for_send().unwrap();
        app.prepare_side_turn(&choice, &meta.id, &root, "test").unwrap()
    };
    let (turn, source) = prepare(&mut app);
    assert_eq!(
        source.unwrap().transcript(),
        app.store.files(&meta.id).unwrap().transcript()
    );
    assert_eq!(turn.model, "old-model");
    assert_eq!(turn.effort.as_deref(), Some("low"));

    assert_eq!(turn.tools[0].name, "shell");
    app.apply_picker_choice(model_picker::PickerChoice::ToggleTools, &[]);
    assert!(prepare(&mut app).0.tools.is_empty());
    app.cfg.side_chat_context = SideChatContext::Fresh;
    app.cfg.side_chat_effort = SideChatEffort::Medium;
    let (turn, source) = prepare(&mut app);
    assert!(source.is_none());
    assert_eq!(turn.effort.as_deref(), Some("high"));

    app.cfg.side_chat_model = SideChatModel::Default;
    app.cfg.side_chat_context = SideChatContext::Inherit;
    let (turn, source) = prepare(&mut app);
    assert!(source.is_some());
    assert_eq!(turn.model, "new-model");
    assert_eq!(turn.base_url, app.connections[1].base_url);
    assert_eq!(turn.effort.as_deref(), Some("medium"));

    app.cfg.side_chat_effort = SideChatEffort::Current;
    app.connections[1].models[0].efforts = vec!["high".into(), "medium".into()];
    assert_eq!(prepare(&mut app).0.effort.as_deref(), Some("medium"));
    assert_eq!(app.current_effort().as_deref(), Some("low"));
    app.connections[1].connected = false;
    assert!(app.side_model_for_send().is_none());
    app.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn automatic_titles_use_the_default_model_at_its_lowest_effort() {
    let connections = vec![
        test_connection(
            "first",
            "deepseek",
            true,
            vec![test_model("old-model", Some(1_000_000), &["low", "high"])],
        ),
        test_connection(
            "second",
            "deepseek",
            true,
            vec![test_model("new-model", Some(1_000_000), &["medium", "high", "xhigh"])],
        ),
    ];
    let config = Config {
        default_model: Some("second/new-model".into()),
        ..Config::default()
    };
    let target = auto_title_target(&connections, &config).expect("a default model");
    assert_eq!(target.connection_index, 1, "the default provider's connection");
    assert_eq!(target.model, "new-model");
    assert_eq!(target.effort.as_deref(), Some("medium"), "the lowest level it offers");

    // A model that can switch reasoning off is named with it off, not with a level above it.
    let switchable = vec![test_connection(
        "switchable",
        "deepseek",
        true,
        vec![test_model("switch-model", Some(1_000_000), &["high", "none", "low"])],
    )];
    let config = Config {
        default_model: Some("switchable/switch-model".into()),
        ..Config::default()
    };
    assert_eq!(
        auto_title_target(&switchable, &config).and_then(|target| target.effort),
        Some("none".to_owned())
    );

    // A model that lists no levels leaves the effort to the provider.
    let plain = vec![test_connection(
        "plain",
        "deepseek",
        true,
        vec![test_model("plain-model", Some(1_000_000), &[])],
    )];
    let config = Config {
        default_model: Some("plain/plain-model".into()),
        ..Config::default()
    };
    assert_eq!(
        auto_title_target(&plain, &config).expect("a default model").effort,
        None
    );

    // No configured default falls back to the first connected connection's default model.
    let fallback = auto_title_target(&connections, &Config::default()).expect("a fallback model");
    assert_eq!(fallback.model, "old-model");
    assert_eq!(fallback.effort.as_deref(), Some("low"));

    // Nothing usable means no title request at all, never a guessed model or effort.
    assert!(auto_title_target(&[], &Config::default()).is_none());
    let unconnected = vec![test_connection(
        "first",
        "deepseek",
        false,
        vec![test_model("old-model", None, &["low"])],
    )];
    assert!(auto_title_target(&unconnected, &Config::default()).is_none());
}

/// A throwaway `App` over a fresh profile folder for behavioural tests of app methods.
pub(super) fn test_app(name: &str) -> (App, PathBuf) {
    let root = test_app_root(name);
    let ctx = Context::default();
    let paths = Paths::rooted(root.join("data"));
    let app = App::new(&ctx, paths, Config::default(), false, shared_test_event_proxy(), None);
    (app, root)
}

#[test]
fn blocked_links_need_consent_and_never_gain_external_launch_actions() {
    use crate::gui::context_menu::ContextRow;
    let (mut app, root) = test_app("blocked-preview");
    let ctx = Context::default();
    app.pending_folder = Some(root.display().to_string());
    app.view_session = None;
    app.view_new = true;
    let path = PathBuf::from(r"Q:\external\report.md");
    let menu = |app: &mut App, explicit| {
        let target = LinkTarget::Local {
            path: path.clone(),
            explicit,
        };
        app.open_link_menu(
            &ctx,
            LinkMenuRequest {
                target,
                anchor: Pos2::ZERO,
            },
            Some("preview".into()),
        );
        let mut grant = None;
        let mut preview = false;
        for row in app.context_menu.take().unwrap().rows {
            if let ContextRow::Item(item) = row {
                match item.action {
                    Some(action @ ContextAction::AllowPreview(_)) => grant = Some(action),
                    Some(ContextAction::OpenInWorkbench(_)) => preview = true,
                    Some(ContextAction::OpenLinkExternal(_) | ContextAction::ShowInFiles(_)) => panic!("preview only"),
                    _ => {}
                }
            }
        }
        (grant, preview)
    };
    assert!(matches!(menu(&mut app, false), (None, false)));
    let (grant, preview) = menu(&mut app, true);
    assert!(!preview);
    app.handle_context_action(&ctx, grant.unwrap());
    assert!(app.preview_prompt.is_some() && app.cfg.preview_folders.is_empty());
    app.clear_reading_state();
    assert!(app.preview_prompt.is_none() && app.folder_check.is_none());
    app.cfg.preview_folders.insert(
        mentions::folder_key(app.current_folder().unwrap()),
        vec![r"Q:\external".into()],
    );
    assert!(matches!(menu(&mut app, true), (None, true)));
    assert!(matches!(menu(&mut app, false), (None, false)));
    app.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn preview_grants_are_explicit_project_scoped_and_revocable_offline() {
    let (mut app, root) = test_app("preview-grant");
    let ctx = Context::default();
    let project = root.join("work").display().to_string();
    app.pending_folder = Some(project.clone());
    app.view_session = None;
    app.view_new = true;
    let folder = root.join("extras");
    let file = folder.join("docs").join("notes.md");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "# note").unwrap();
    let edit = |app: &mut App, action| {
        app.edit_folders(&ctx, action, folder.to_str().unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.folder_check.is_some() {
            app.poll_folder_check();
            assert!(Instant::now() < deadline);
            thread::yield_now();
        }
    };
    edit(&mut app, folders::Edit::Add);
    assert!(!app.allows_preview(&file));
    edit(&mut app, folders::Edit::Allow);
    assert!(app.allows_preview(&file));
    assert!(!app.allows_preview(&root.join("extras2/notes.md")));
    let config: Config = serde_json::from_value(serde_json::to_value(&app.cfg).unwrap()).unwrap();
    assert_eq!(config.preview_folders, app.cfg.preview_folders);
    app.pending_folder = Some(root.display().to_string());
    assert!(!app.allows_preview(&file));
    app.pending_folder = Some(project);
    edit(&mut app, folders::Edit::Revoke);
    assert!(!app.allows_preview(&file));
    assert!(!app.cfg.completion_folders.is_empty());
    edit(&mut app, folders::Edit::Allow);
    std::fs::remove_dir_all(&folder).unwrap();
    edit(&mut app, folders::Edit::Remove);
    assert!(app.cfg.completion_folders.is_empty() && app.cfg.preview_folders.is_empty());
    app.shutdown();
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn additional_folder_check_is_bound_to_the_original_project_and_removal_needs_no_disk() {
    let (mut app, root) = test_app("check-completion-folder");
    let ctx = Context::default();
    let folder = root.join("library");
    std::fs::create_dir_all(&folder).unwrap();
    app.pending_folder = Some(root.to_string_lossy().into_owned());
    app.view_session = None;
    app.view_new = true;
    let key = mentions::folder_key(&root.to_string_lossy());
    app.edit_folders(&ctx, folders::Edit::Add, "library");
    assert!(app.folder_check.is_some());
    app.pending_folder = Some(folder.to_string_lossy().into_owned());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.folder_check.is_some() {
        app.poll_folder_check();
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert_eq!(app.cfg.completion_folders[&key], [folder.to_string_lossy()]);
    std::fs::remove_dir_all(folder).unwrap();
    app.pending_folder = Some(root.to_string_lossy().into_owned());
    app.edit_folders(&ctx, folders::Edit::Remove, "library");
    assert!(!app.cfg.completion_folders.contains_key(&key));
    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn restore_feedback_distinguishes_conflicts_failures_and_background_sessions() {
    use barehand_snapshot::restore::Counts;
    let (mut app, root) = test_app("restore-receipt");
    app.view_session = Some("current".into());
    for language in [Language::English, Language::Chinese] {
        app.cfg.language = language;
        let source = app.paths.session_dir("original").unwrap();
        for (outcome, mark) in [
            (
                Ok(Some(Counts {
                    merged: 1,
                    conflicts: 1,
                    ..Counts::default()
                })),
                ToastMark::Warning,
            ),
            (
                Ok(Some(Counts {
                    merged: 1,
                    ..Counts::default()
                })),
                ToastMark::Success,
            ),
            (Err("error".to_owned()), ToastMark::Failure),
        ] {
            app.report_restore(crate::gui::changes_panel::RestoreReceipt {
                session: source.clone(),
                result: outcome,
            });
            let toast = app.toasts.pop().unwrap();
            assert_eq!(toast.session.as_deref(), Some("original"));
            assert_eq!(toast.mark, Some(mark));
            assert_eq!(
                toast.text.label(language).contains(t(language, "conflicts", "冲突")),
                mark == ToastMark::Warning
            );
        }
        app.report_restore(crate::gui::changes_panel::RestoreReceipt {
            session: app.paths.session_dir("current").unwrap(),
            result: Ok(Some(Counts::default())),
        });
        assert!(app.toasts.pop().unwrap().session.is_none());
    }
    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn trim_receipts_link_to_the_originating_session_only_in_the_background() {
    let (mut app, root) = test_app("trim-receipt");
    app.view_session = Some("other".into());
    app.report_trim("first", &Ok(true));
    assert_eq!(app.toasts.last().unwrap().session.as_deref(), Some("first"));
    app.report_trim("other", &Ok(false));
    assert!(app.toasts.last().unwrap().session.is_none());
    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn composer_menu_preserves_the_insertion_point_and_owns_keys_even_in_the_padding() {
    use egui::text::{CCursor, CCursorRange};
    let (mut app, root) = test_app("menu-caret");
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    motion::set_enabled(&ctx, false);
    app.splash_considered = true;
    app.splash = None;
    app.composer = "A中🦀B\nnext".into();
    let frame = |app: &mut App, events| {
        ctx.run_ui(
            egui::RawInput {
                events,
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(980.0, 760.0))),
                ..Default::default()
            },
            |ui| app.ui(ui),
        )
        .drop_without_applying_deltas();
    };
    for _ in 0..3 {
        frame(&mut app, vec![]);
    }
    let id = Id::unique("composer-input");
    let mut state = egui::TextEdit::load_state(&ctx, id).unwrap();
    let caret = CCursorRange::one(CCursor::new(2));
    state.cursor.set_char_range(Some(caret));
    state.store(&ctx, id);
    ctx.memory_mut(|m| m.request_focus(id));
    frame(&mut app, vec![]);
    let key = |key| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    let padding = ctx.read_response(id.with("card")).unwrap().rect.left_center() + Vec2::new(7., 0.);
    for pos in [ctx.read_response(id).unwrap().rect.center(), padding] {
        for pressed in [true, false] {
            frame(
                &mut app,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Secondary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
            assert_eq!(app.context_menu.as_ref().unwrap().editor, Some(id));
            assert!(ctx.memory(|m| m.has_focus(id)));
        }
        frame(
            &mut app,
            vec![
                key(egui::Key::End),
                egui::Event::Text("!".into()),
                egui::Event::Paste("!".into()),
            ],
        );
        assert_eq!(
            egui::TextEdit::load_state(&ctx, id).unwrap().cursor.char_range(),
            Some(caret)
        );
        assert_eq!(app.composer, "A中🦀B\nnext");
        frame(&mut app, vec![key(egui::Key::Escape)]);
        assert!(app.context_menu.is_none());
        assert!(ctx.memory(|m| m.has_focus(id)));
        frame(&mut app, vec![]);
    }
    let mut shortcut = key(egui::Key::F10);
    if let egui::Event::Key { modifiers, .. } = &mut shortcut {
        modifiers.shift = true;
    }
    frame(&mut app, vec![shortcut]);
    assert_eq!(app.context_menu.as_ref().unwrap().editor, Some(id));
    frame(
        &mut app,
        vec![egui::Event::PointerMoved(Pos2::ZERO), key(egui::Key::Enter)],
    );
    assert_eq!(app.composer, "A中🦀B\nnext");
    assert!(app.context_menu.is_some());
    app.dismiss_transient_menus(&ctx);
    frame(&mut app, vec![egui::Event::Text("!".into())]);
    assert_eq!(app.composer, "A中!🦀B\nnext");
    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn session_links_offer_workbench_only_for_resolved_renderable_targets() {
    use crate::gui::context_menu::ContextRow;
    let (mut app, root) = test_app("file-preview");
    let ctx = Context::default();
    let path = root.join("review #1.PDF");
    let unsupported = root.join("archive.txt");
    std::fs::write(&path, b"%PDF-1.7\n").unwrap();
    std::fs::write(&unsupported, b"PK\x03\x04\0\0").unwrap();
    for (language, label) in [
        (Language::English, "Open in workbench"),
        (Language::Chinese, "在工作台中打开"),
    ] {
        app.cfg.language = language;
        for (target, expected) in [
            (
                LinkTarget::Local {
                    path: unsupported.clone(),
                    explicit: true,
                },
                None,
            ),
            (
                LinkTarget::Local {
                    path: root.clone(),
                    explicit: false,
                },
                None,
            ),
            (
                LinkTarget::Local {
                    path: path.clone(),
                    explicit: true,
                },
                Some(barehand_platform::system::path_url(&path).unwrap()),
            ),
            (
                LinkTarget::Web("https://example.test/doc".into()),
                Some("https://example.test/doc".into()),
            ),
        ] {
            app.request_link_menu(
                &ctx,
                LinkMenuRequest {
                    target,
                    anchor: Pos2::ZERO,
                },
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            while app.reply_link.pending() {
                if let Some((request, preview)) = app.reply_link.take() {
                    app.open_link_menu(&ctx, request, preview);
                    break;
                }
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
            let action = app
                .context_menu
                .take()
                .unwrap()
                .rows
                .into_iter()
                .find_map(|row| match row {
                    ContextRow::Item(item) if item.label == label => item.action,
                    _ => None,
                });
            let count = app.preview_tabs().retained().len();
            if let Some(expected) = expected {
                let action = action.unwrap();
                assert!(matches!(&action, ContextAction::OpenInWorkbench(url) if *url == expected));
                app.handle_context_action(&ctx, action);
                assert_eq!(app.preview_tabs().retained().len(), count + 1);
            } else {
                assert!(action.is_none());
            }
        }
    }
    drop(app);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn composer_menu_cut_keeps_the_selection_across_press_and_release() {
    let (mut app, root) = test_app("menu-cut");
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    barehand_ui::motion::set_enabled(&ctx, false);
    app.splash = None;
    app.splash_considered = true;
    app.composer = "A中🦀B".into();
    let frame = |app: &mut App, events| {
        let mut output = ctx.run_ui(
            egui::RawInput {
                events,
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(980.0, 760.0))),
                ..Default::default()
            },
            |ui| app.ui(ui),
        );
        output.textures_delta.clear();
        output.platform_output.commands
    };
    for _ in 0..3 {
        let _ = frame(&mut app, vec![]);
    }
    let id = Id::unique("composer-input");
    let mut state = egui::text_edit::TextEditState::load(&ctx, id).unwrap();
    use egui::text::{CCursor, CCursorRange};
    state.cursor.set_char_range(Some(CCursorRange::one(CCursor::new(3))));
    state.store(&ctx, id);
    ctx.memory_mut(|memory| memory.request_focus(id));
    let left = egui::Event::Key {
        key: egui::Key::ArrowLeft,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::SHIFT,
    };
    let _ = frame(&mut app, vec![left.clone(), left]);
    assert_eq!(app.composer_selection(&ctx).unwrap(), "中🦀");
    app.open_composer_context(&ctx, Pos2::new(360.0, 390.0));
    for _ in 0..3 {
        let _ = frame(&mut app, vec![]);
    }
    let index = app.context_menu.as_ref().unwrap().rows.iter().position(|row| matches!(row, crate::gui::context_menu::ContextRow::Item(item) if matches!(item.action, Some(ContextAction::ComposerCut)))).unwrap();
    let cut = ctx.read_response(Id::unique(("context-menu-item", index))).unwrap();
    let mut press = click_at(cut.rect.center());
    let release = press.pop().unwrap();
    let _ = frame(&mut app, press);
    let output = frame(&mut app, vec![release]);
    assert!(app.context_menu.is_none());
    assert_eq!(app.composer, "AB");
    assert!(
        output
            .iter()
            .any(|command| { matches!(command, egui::OutputCommand::CopyText(text) if text == "中🦀") })
    );
    let _ = frame(&mut app, vec![]);
    app.composer_history_step(&ctx, false);
    assert_eq!(app.composer, "A中🦀B");
    app.composer_select_all(&ctx);
    let _ = frame(&mut app, vec![]);
    assert_eq!(app.composer_selection(&ctx), Some("A中🦀B"));
    app.composer_insert_text(&ctx, "替换");
    assert_eq!(app.composer, "替换");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn archive_refuses_while_a_worker_runs_or_an_import_is_pending() {
    let (mut app, root) = test_app("archive-gate");
    let meta = app.store.create("C:\\work").unwrap();
    app.index_session(meta.clone());
    // A running worker for the conversation blocks archiving with no state change.
    app.workers.insert(
        meta.id.clone(),
        WorkerHandle {
            cancel: CancelToken::new(),
            steer: Weak::new(),
            trim_requests: Default::default(),
            model_updates: Arc::new(Mutex::new(None)),
            unconfirmed: None,
        },
    );
    assert!(!app.start_batch(&Context::default(), vec![meta.id.clone()], SessionAction::Archive));
    assert!(!app.store.load(&meta.id).unwrap().archived);
    assert!(
        app.sessions
            .iter()
            .any(|session| session.id == meta.id && !session.archived)
    );
    assert!(!app.toasts.is_empty(), "refusal must show a notice");
    app.workers.remove(&meta.id);
    // A pending attachment import for the same conversation blocks archiving too.
    assert!(
        app.imports
            .push(&meta.id, 1, [attachments::Import::Path(PathBuf::from("C:\\gone.txt"))])
    );
    assert!(!app.start_batch(&Context::default(), vec![meta.id.clone()], SessionAction::Archive));
    assert!(!app.store.load(&meta.id).unwrap().archived);
    assert!(app.sessions.iter().any(|session| session.id == meta.id));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn catalogue_edits_reach_background_turns_without_losing_a_pending_switch() {
    use barehand_core::models::InputType;
    let (mut app, root) = test_app("running-editor");
    let meta = test_meta("custom", "local", None);
    let profile = app.cfg.connections.entry("custom".into()).or_default();
    profile.api_base = Some("http://127.0.0.1:9000/v1".into());
    profile.models = vec![test_model("local", Some(128_000), &[])];
    app.refresh_runtime(None);
    app.index_session(meta.clone());
    let slot = Arc::new(Mutex::new(None));
    app.workers.insert(
        meta.id.clone(),
        WorkerHandle {
            cancel: CancelToken::new(),
            steer: Weak::new(),
            trim_requests: Default::default(),
            model_updates: Arc::clone(&slot),
            unconfirmed: None,
        },
    );
    app.cfg.connections.get_mut("custom").unwrap().models[0].delegate_allowed = false;
    app.refresh_connection("custom");
    assert!(slot.lock().unwrap().is_none());
    app.deliver_running_model_change(&meta, None);
    app.toasts.clear();
    let model = &mut app.cfg.connections.get_mut("custom").unwrap().models[0];
    model.context_window = Some(64_000);
    model.set_input_type(InputType::Full);
    model.max_output = Some(2048);
    app.refresh_connection("custom");
    app.cfg.connections.get_mut("custom").unwrap().models[0].context_window = Some(8192);
    app.refresh_connection("custom");
    let pending = slot.lock().unwrap().take().unwrap();
    assert_eq!(pending.context_window, 8192);
    assert_eq!(pending.tools[0].name, "shell");
    app.apply_picker_choice(model_picker::PickerChoice::ToggleTools, &[]);
    assert!(slot.lock().unwrap().take().unwrap().tools.is_empty());
    let mut extra = vec![
        ("tools".into(), serde_json::json!([{}])),
        ("tool_choice".into(), "required".into()),
        ("keep".into(), true.into()),
    ];
    assert!(app.gui_tools(Some("low"), &mut extra).is_empty());
    assert_eq!(extra, [("keep".to_string(), true.into())]);
    assert_eq!(app.gui_tools(Some("persistent"), &mut extra)[0].name, "shell");
    assert!(app.ui_state.tools_disabled);
    assert_eq!(pending.input_type, InputType::Full);
    assert_eq!(pending.max_output_tokens, Some(2048));
    assert!(
        pending
            .notice
            .as_deref()
            .is_some_and(|note| note.starts_with("New Model · "))
    );
    app.cfg.connections.get_mut("custom").unwrap().models[0].context_window = None;
    app.refresh_connection("custom");
    assert!(slot.lock().unwrap().is_none());
    assert!(!app.toasts.is_empty());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn an_unresolved_saved_model_is_not_replaced_by_the_default() {
    let (mut app, root) = test_app("strict-model");
    let meta = app.store.create("C:\\work").unwrap();
    let mut meta = meta;
    meta.provider = Some("removed-connection".to_owned());
    meta.model = Some("saved-model".to_owned());
    app.store.save_meta(&meta).unwrap();
    app.index_session(meta.clone());
    app.open_session(&meta.id);
    // No default exists; `current_model` still refuses to fall back for the saved reference.
    assert!(app.current_model().is_none());
    let reference = app
        .unavailable_model()
        .expect("the saved reference is reported unavailable");
    assert_eq!(reference.provider, "removed-connection");
    assert_eq!(reference.model, "saved-model");
    // A new conversation has no saved reference and simply has no model either way.
    app.new_conversation();
    assert!(app.unavailable_model().is_none());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn the_context_menu_and_overlays_block_file_drops() {
    let (mut app, root) = test_app("drop-guard");
    assert!(!app.drop_blocked());
    app.context_menu = Some(ContextMenu::selection(app.cfg.language, Pos2::new(10.0, 10.0)));
    assert!(app.drop_blocked());
    app.context_menu = None;
    app.nav_open = true;
    assert!(app.drop_blocked());
    app.nav_open = false;
    app.model_picker_open = true;
    assert!(app.drop_blocked());
    app.model_picker_open = false;
    assert!(!app.drop_blocked());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn indexed_grouping_agrees_with_individual_lookups_across_reorders() {
    let mut projects = [r"C:\Work\.\.\.\.\", r"c:\work\sub", r"D:\different\sub"].map(|path| Project {
        path: path.into(),
        name: crate::file_label(path).into(),
    });
    let mut rows = MenubarRows::default();
    for _ in 0..2 {
        rows.prepare(&[], &projects, false);
        for cwd in [
            r"c:/WORK//sub/./dir",
            r"C:\WORK\submarine",
            r"c:/work/sub/../outer",
            r"D:\different\sub\",
            "",
        ] {
            let meta = SessionMeta {
                cwd: cwd.into(),
                project: Some("sub".into()),
                ..Default::default()
            };
            assert_eq!(
                rows.folders.session(&meta),
                display_project_index(&meta, &projects),
                "{cwd}"
            );
        }
        projects.reverse();
    }
}

#[test]
fn the_immediate_menubar_filter_never_requires_project_folders_to_exist() {
    let projects = vec![Project {
        name: "Work".to_owned(),
        path: "Z:\\barehand\\missing-project-folder".to_owned(),
    }];
    let sessions = vec![
        SessionMeta {
            id: "by-folder".to_owned(),
            title: "Loose".to_owned(),
            cwd: "z:/barehand/missing-project-folder/".to_owned(),
            updated: 2.0,
            ..SessionMeta::default()
        },
        SessionMeta {
            id: "labelled".to_owned(),
            title: "Labelled".to_owned(),
            project: Some("Work".to_owned()),
            updated: 1.0,
            ..SessionMeta::default()
        },
    ];
    // The project folder does not exist, yet matching works from the normalized path map.
    let rows = filter_menubar_sessions(
        &sessions,
        &projects,
        &[],
        "work",
        &Default::default(),
        Language::English,
    );
    assert_eq!(
        rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["by-folder", "labelled"]
    );
    assert_eq!(rows[0].detail, "Work");
    let mut rows = MenubarRows::default();
    rows.prepare(&sessions, &projects, false);
    assert_eq!(rows.project_rows[0].len(), 2);
}

#[test]
fn take_back_of_queued_audio_restores_a_native_audio_attachment() {
    let path = PathBuf::from("C:\\work\\clip.wav");
    let message = outbox::WaitingMessage {
        id: 5,
        text: "listen".to_owned(),
        mode: outbox::WaitingMode::Queue,
        attachments: vec![
            outbox::WaitingAttachment::Audio(attachments::PendingAudio {
                name: "clip.wav".to_owned(),
                size: 1234,
                extension: "wav".to_owned(),
                format: "wav".to_owned(),
                mime: "audio/wav".to_owned(),
                path,
            }),
            outbox::WaitingAttachment::File(attachments::PendingFile {
                name: "report.pdf".to_owned(),
                size: 0,
                content: attachments::PendingFileContent::Path(PathBuf::from(r"C:\work\report.pdf")),
            }),
        ],
    };
    // An audio-capable model gets the clip as audio, not as a quoted path; the ordinary
    // file keeps its quoted path.
    let text = queued_outgoing_text(&message, true);
    assert!(text.starts_with("listen\n\n"), "{text:?}");
    assert!(text.contains("report.pdf"), "{text:?}");
    assert!(!text.contains("clip.wav"), "{text:?}");
    // A model without audio support receives its local path instead.
    assert!(queued_outgoing_text(&message, false).contains("clip.wav"));
    let mut draft = ComposerDraft::default();
    let mut next = 10;
    draft.append_waiting(message, &mut next);
    assert_eq!(draft.attachments.len(), 2);
    assert!(matches!(draft.attachments[0].kind, attachments::PendingKind::Audio(_)));
    assert!(matches!(draft.attachments[1].kind, attachments::PendingKind::File(_)));
    assert_eq!(next, 12);
    // An ordinary file with an audio-looking extension keeps its file type.
    let ordinary = outbox::WaitingMessage {
        id: 6,
        text: String::new(),
        mode: outbox::WaitingMode::Queue,
        attachments: vec![outbox::WaitingAttachment::File(attachments::PendingFile {
            name: "noise.wav".to_owned(),
            size: 3,
            content: attachments::PendingFileContent::Path(PathBuf::from(r"C:\work\noise.wav")),
        })],
    };
    assert!(queued_outgoing_text(&ordinary, true).ends_with("noise.wav"));
    assert!(App::queued_media_sources(&ordinary.attachments, true).1.is_empty());
    let mut draft = ComposerDraft::default();
    draft.append_waiting(ordinary, &mut next);
    assert!(matches!(draft.attachments[0].kind, attachments::PendingKind::File(_)));
}

fn test_audio_source(path: &Path) -> attachments::PendingAudio {
    attachments::PendingAudio {
        size: 12,
        name: "clip.wav".to_owned(),
        extension: "wav".to_owned(),
        format: "wav".to_owned(),
        mime: attachments::audio_mime("wav").to_owned(),
        path: path.to_path_buf(),
    }
}

fn test_audio_model(choice_connection: usize) -> ModelChoice {
    ModelChoice {
        connection_index: choice_connection,
        reference: ModelRef {
            provider: "p".to_owned(),
            model: "audio-model".to_owned(),
        },
        model: ModelEntry {
            id: "audio-model".to_owned(),
            label: "audio-model".to_owned(),
            context_window: Some(4096),
            input_modalities: vec!["text".into(), "audio".into()],
            ..ModelEntry::default()
        },
        known: true,
    }
}

/// Drain the media workers deterministically: poll the frame hook until nothing is in flight.
fn drain_send_preps(app: &mut App, ctx: &Context) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        app.poll_send_preps(ctx);
        if app.send_preps.is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "media worker timed out");
        std::thread::yield_now();
    }
}

#[test]
fn a_failed_media_batch_only_removes_new_files_and_success_uses_original_bytes() {
    let root = test_app_root("media-rollback");
    let store = SessionStore::new(Paths::rooted(&root));
    let session = store.create("").unwrap();
    let files = store.files(&session.id).unwrap();
    let stored = barehand_core::session::store_image(&files, b"already queued", "png").unwrap();
    let images = [
        SendImage::Stored(stored.clone()),
        SendImage::Pending {
            bytes: Arc::new(vec![1, 2, 3]),
            extension: "jpg",
        },
    ];
    let prepare = |clips: &[attachments::PendingAudio]| {
        MediaBatch {
            clips,
            images: &images,
            mode: MediaMode::Send {
                image: true,
                audio: true,
            },
        }
        .prepare(&store, &session.id, None, &CancelToken::new())
    };
    let clip = root.join("voice.wav");
    std::fs::write(&clip, b"voice").unwrap();
    assert!(prepare(&[test_audio_source(&clip), test_audio_source(&root.join("missing.wav"))]).is_err());
    assert_eq!(std::fs::read_dir(files.audio()).unwrap().count(), 0);
    assert_eq!(std::fs::read_dir(files.images()).unwrap().count(), 1);
    assert_eq!(std::fs::read(files.images().join(&stored)).unwrap(), b"already queued");
    let ready = prepare(&[]).unwrap();
    assert_eq!(ready.images.len(), 2);
    assert_eq!(ready.images[1].data_uri, "data:image/jpeg;base64,AQID");
    assert_eq!(ready.image_names[0], stored);
    assert_eq!(
        std::fs::read(files.images().join(&ready.image_names[1])).unwrap(),
        [1, 2, 3]
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn worker_media_preparation_stores_native_audio_and_quotes_it_without_audio_support() {
    let root = test_app_root("media-worker");
    let paths = Paths::rooted(&root);
    let store = SessionStore::new(paths);
    let session = store.create("").unwrap();
    let clip = root.join("meeting.wav");
    std::fs::write(&clip, b"RIFF....WAVE").unwrap();
    let source = test_audio_source(&clip);

    let batch = |audio| MediaBatch {
        clips: std::slice::from_ref(&source),
        images: &[],
        mode: MediaMode::Send { image: true, audio },
    };
    let native = batch(true)
        .prepare(&store, &session.id, None, &CancelToken::new())
        .unwrap();
    assert_eq!(native.audio.len(), 1);
    assert_eq!(native.audio_names.len(), 1);
    let part = &native.audio[0];
    assert_eq!(part.file_name, native.audio_names[0]);
    assert!(part.file_name.ends_with(".wav"), "{}", part.file_name);
    assert_eq!(part.name, "clip.wav");
    assert_eq!(part.format, "wav");
    assert!(part.data_uri.starts_with("data:audio/wav;base64,"));
    assert_eq!(part.path.as_deref(), Some(clip.to_string_lossy().as_ref()));
    // The stored file is in the session's audio folder under the same name.
    let stored = store.files(&session.id).unwrap().audio().join(&part.file_name);
    assert_eq!(std::fs::read(&stored).unwrap(), b"RIFF....WAVE");

    // A model without native audio gets quoted paths and nothing is stored or read.
    let other = store.create("").unwrap();
    let quoted = batch(false)
        .prepare(&store, &other.id, None, &CancelToken::new())
        .unwrap();
    assert!(quoted.audio.is_empty());
    assert!(quoted.audio_names.is_empty());
    assert_eq!(quoted.audio_fallback, vec![attachments::quote_path(&clip)]);
    assert!(
        !store.files(&other.id).unwrap().audio().exists(),
        "a non-audio model must not store a clip"
    );

    // Cancelled work does not store the clip.
    let cancel = CancelToken::new();
    cancel.cancel();
    let third = store.create("").unwrap();
    let cancelled = batch(true).prepare(&store, &third.id, None, &cancel);
    assert!(cancelled.is_err(), "a cancelled preparation is reported");
    assert!(!store.files(&third.id).unwrap().audio().exists());
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(windows)]
fn audio_send_app(tag: &str) -> (Context, PathBuf, App, SessionMeta, PathBuf) {
    let root = test_app_root(tag);
    let paths = Paths::rooted(&root);
    let store = SessionStore::new(paths.clone());
    let session = store.create("").unwrap();
    let clip = root.join("clip.wav");
    std::fs::write(&clip, b"RIFF....WAVE").unwrap();
    let ctx = Context::default();
    let mut app = App::new(&ctx, paths, Config::default(), false, shared_test_event_proxy(), None);
    app.index_session(session.clone());
    (ctx, root, app, session, clip)
}

#[cfg(windows)]
#[test]
fn a_background_followup_survives_navigation_and_cannot_be_started_twice() {
    let (ctx, root, mut app, session, _) = audio_send_app("media-switch");
    app.view_session = Some(session.id.clone());
    app.view_new = false;
    let job = super::super::background::Worker::spawn(&ctx, "queued-test", |_, tx| {
        let _ = tx.send(Ok(SendPrepared::default()));
    })
    .unwrap();
    app.send_preps.push(SendPrep {
        job,
        kind: SendPrepKind::Queued(Box::new(QueuedSend {
            message: outbox::WaitingMessage {
                id: 1,
                text: "follow-up".into(),
                mode: outbox::WaitingMode::Queue,
                attachments: Vec::new(),
            },
            meta: session.clone(),
            choice: test_audio_model(0),
        })),
    });
    app.new_conversation();
    assert!(app.queued_prep_for(&session.id));
    assert!(app.start_next_waiting(&ctx, &session.id));
    assert!(!app.start_batch(&Context::default(), vec![session.id.clone()], SessionAction::Archive));
    assert!(!app.store.load(&session.id).unwrap().archived);
    assert!(!app.start_batch(&ctx, vec![session.id.clone()], SessionAction::Trash));
    app.connections.clear();
    drain_send_preps(&mut app, &ctx);
    assert_eq!(app.drafts[&session.id].text, "follow-up");
    assert!(app.composer.is_empty());
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn taking_back_a_preparing_steer_cannot_send_it_later() {
    let (ctx, root, mut app, session, _) = audio_send_app("media-take-back");
    app.view_session = Some(session.id.clone());
    app.view_new = false;
    let queue = Arc::new(SteerQueue::default());
    app.workers.insert(
        session.id.clone(),
        WorkerHandle {
            cancel: CancelToken::new(),
            steer: Arc::downgrade(&queue),
            trim_requests: Default::default(),
            model_updates: Arc::default(),
            unconfirmed: None,
        },
    );
    let message = outbox::WaitingMessage {
        id: 7,
        text: "mine".into(),
        mode: outbox::WaitingMode::Queue,
        attachments: Vec::new(),
    };
    app.waiting.insert(session.id.clone(), vec![message]);
    let send = SteerSend {
        session_id: session.id.clone(),
        message_id: 7,
        supports_audio: true,
    };
    app.take_back_waiting(&session.id, 7, &ctx);
    app.complete_steer_prep(&ctx, send, Ok(SendPrepared::default()));
    assert!(queue.is_empty());
    assert_eq!(app.composer, "mine");
    assert!(!app.waiting.contains_key(&session.id));
    app.wait_current(&ctx, &session.id, "only once".into());
    let id = app.waiting[&session.id][0].id;
    app.complete_steer_prep(
        &ctx,
        SteerSend {
            session_id: session.id.clone(),
            message_id: id,
            supports_audio: false,
        },
        Ok(SendPrepared::default()),
    );
    assert!(!queue.is_empty());
    assert_eq!(app.waiting[&session.id][0].mode, outbox::WaitingMode::Steer);
    assert_eq!(app.waiting[&session.id][0].text, "only once");
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn failed_side_setup_restores_only_the_original_lane_and_preserves_later_edits() {
    let (_, root, mut app, session, _) = audio_send_app("side-setup-failed");
    let failed = || TurnOutcome {
        status: TurnStatus::Error,
        summary: "could not load".into(),
        final_text: String::new(),
        model_calls: 0,
    };
    app.view_new = true;
    app.composer = "next".into();
    app.side_running.insert(String::new(), 3);
    app.side_chats
        .entry(String::new())
        .or_default()
        .begin_turn(CancelToken::new(), "earlier".into());
    app.finish_side_turn(3, failed());
    assert_eq!(app.composer, "earlier\nnext");
    app.side_running.insert(session.id.clone(), 4);
    app.side_chats
        .entry(session.id.clone())
        .or_default()
        .begin_turn(CancelToken::new(), "inactive".into());
    app.finish_side_turn(4, failed());
    assert_eq!(app.composer, "earlier\nnext");
    assert_eq!(app.drafts[&session.id].text, "inactive");
    assert!(app.side_running.is_empty());
    assert!(!app.side_chats.contains_key(&session.id));
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn media_completion_consumes_only_the_submitted_parts_and_preflight_returns_them_once() {
    let (_, root, mut app, session, clip) = audio_send_app("pending-edits");
    app.view_session = Some(session.id.clone());
    app.view_new = false;
    let attachment = |id| attachments::PendingAttachment {
        id,
        kind: attachments::PendingKind::Audio(test_audio_source(&clip)),
    };
    app.composer = "changed while sending".into();
    app.composer_attachments = vec![attachment(1), attachment(3)];
    let original = app.consume_direct_input(
        DirectInput::Pending {
            verbatim: None,
            ids: vec![1, 2],
        },
        "sent",
    );
    assert_eq!(app.composer, "changed while sending");
    assert_eq!(app.composer_attachments.len(), 1);
    assert_eq!(app.composer_attachments[0].id, 3);
    assert_eq!(original.attachments.len(), 1);
    assert_eq!(original.attachments[0].id, 1);
    app.restore_submitted_draft(&session.id, original);
    assert_eq!(app.composer, "changed while sending");
    assert_eq!(app.composer_attachments.len(), 2);
    let original = app.consume_direct_input(
        DirectInput::Pending {
            verbatim: Some(app.composer.clone()),
            ids: vec![1],
        },
        "expanded command",
    );
    assert!(app.composer.is_empty());
    assert_eq!(original.text, "changed while sending");
    assert_eq!(app.composer_attachments[0].id, 3);
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn retry_keeps_the_editor_and_does_not_prepare_media_or_rewind_even_on_local_failure() {
    let (ctx, root, mut app, mut session, clip) = audio_send_app("retry-media-draft");
    let model = test_audio_model(0);
    app.connections = vec![test_connection("p", "deepseek", true, vec![model.model])];
    session.cwd = root.join("unavailable").to_string_lossy().into_owned();
    session.provider = Some("p".into());
    session.model = Some("audio-model".into());
    app.view_new = false;
    app.view_session = Some(session.id.clone());
    app.index_session(session.clone());
    app.composer = "keep this draft".into();
    app.composer_attachments.push(attachments::PendingAttachment {
        id: 9,
        kind: attachments::PendingKind::Audio(test_audio_source(&clip)),
    });
    let files = app.store.files(&session.id).unwrap();
    std::fs::write(files.journal(), b"original journal").unwrap();
    std::fs::write(files.transcript(), b"original transcript").unwrap();
    app.retry_turn(3.0);
    assert!(!app.current_preparing() && app.rewinding.is_none());
    assert!(app.workers.contains_key(&session.id));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !app.workers.is_empty() && Instant::now() < deadline {
        app.drain_worker(&ctx);
        std::thread::yield_now();
    }
    assert!(app.workers.is_empty());
    assert_eq!(app.composer, "keep this draft");
    assert_eq!(app.composer_attachments.len(), 1);
    assert_eq!(app.composer_attachments[0].id, 9);
    assert_eq!(std::fs::read(files.journal()).unwrap(), b"original journal");
    assert_eq!(std::fs::read(files.transcript()).unwrap(), b"original transcript");
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn direct_send_prepares_large_audio_on_a_worker_and_preserves_the_draft_on_failure() {
    let (ctx, root, mut app, session, clip) = audio_send_app("direct-audio-prep");
    app.view_new = false;
    app.view_session = Some(session.id.clone());
    app.composer = "listen to this".to_owned();
    // No connections/engine: the completion cannot spawn a turn, so this exercises the
    // failure path and proves the composer is untouched by the worker.
    app.connections.clear();
    app.engine = None;
    let send = DirectSend {
        typed: "listen to this".to_owned(),
        was_new: false,
        meta: session.clone(),
        choice: test_audio_model(0),
        audio: vec![test_audio_source(&clip)],
        text: "listen to this".to_owned(),
        input: DirectInput::Composer,
    };
    app.start_direct_send(&ctx, send);
    assert_eq!(app.send_preps.len(), 1, "the send is waiting on the worker");
    assert!(app.current_preparing());
    // The worker may have finished before this thread resumes, but only polling can
    // commit a result to the composer.
    assert_eq!(app.composer, "listen to this");
    drain_send_preps(&mut app, &ctx);
    assert!(!app.current_preparing());
    assert!(
        app.store.files(&session.id).unwrap().audio().exists(),
        "the worker stored the clip"
    );
    assert_eq!(
        std::fs::read_dir(app.store.files(&session.id).unwrap().audio())
            .unwrap()
            .count(),
        0
    );
    assert_eq!(app.composer, "listen to this", "the draft survives a failed spawn");
    assert!(app.workers.is_empty());
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn direct_send_audio_failure_keeps_the_draft_and_reports_a_notice() {
    let (ctx, root, mut app, session, _clip) = audio_send_app("direct-audio-fail");
    app.view_new = false;
    app.view_session = Some(session.id.clone());
    app.composer = "keep me".to_owned();
    let missing = root.join("missing.wav");
    let send = DirectSend {
        typed: "keep me".to_owned(),
        was_new: false,
        meta: session.clone(),
        choice: test_audio_model(0),
        audio: vec![test_audio_source(&missing)],
        text: "keep me".to_owned(),
        input: DirectInput::Composer,
    };
    let before = app.toasts.len();
    app.start_direct_send(&ctx, send);
    drain_send_preps(&mut app, &ctx);
    assert_eq!(app.composer, "keep me", "a preparation failure preserves the text");
    assert!(app.workers.is_empty());
    assert!(app.toasts.len() > before, "a failure is reported");
    assert!(
        !app.store.files(&session.id).unwrap().audio().exists(),
        "a missing clip stores nothing"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn a_stale_audio_preparation_generation_is_dropped_after_cancel() {
    let (ctx, root, mut app, session, clip) = audio_send_app("stale-audio-gen");
    app.view_new = false;
    app.view_session = Some(session.id.clone());
    app.composer = "stale".to_owned();
    let send = DirectSend {
        typed: "stale".to_owned(),
        was_new: false,
        meta: session.clone(),
        choice: test_audio_model(0),
        audio: vec![test_audio_source(&clip)],
        text: "stale".to_owned(),
        input: DirectInput::Composer,
    };
    let (go, wait) = mpsc::channel();
    let (report, done) = mpsc::channel();
    let job = super::super::background::Worker::spawn(&ctx, "test-stale-prep", move |cancel, tx| {
        wait.recv().unwrap();
        let rejected = tx.send(Ok(SendPrepared::default())).is_err();
        report.send((cancel.is_cancelled(), rejected)).unwrap();
    })
    .unwrap();
    app.send_preps.push(SendPrep {
        job,
        kind: SendPrepKind::Direct(Box::new(send)),
    });
    app.composer = "/new".into();
    app.send_current(&ctx);
    assert_eq!(
        app.composer, "/new",
        "a slash command cannot consume the pending editor"
    );
    assert!(!app.view_new);
    app.composer = "stale".into();
    app.send_side_current(&ctx);
    assert!(app.side_running.is_empty());
    assert!(app.current_preparing());
    app.cancel_direct_prep();
    assert!(app.send_preps.is_empty(), "cancel drops the in-flight job");
    assert!(!app.send_prep_for(&session.id));
    go.send(()).unwrap();
    assert_eq!(done.recv_timeout(Duration::from_secs(5)).unwrap(), (true, true));
    app.poll_send_preps(&ctx);
    assert_eq!(app.composer, "stale", "a stale completion must not consume the draft");
    assert!(app.workers.is_empty());
    let _ = std::fs::remove_dir_all(root);
}

#[cfg(windows)]
#[test]
fn queued_audio_preparation_defers_when_the_session_is_occupied() {
    let (_, root, mut app, session, _clip) = audio_send_app("queued-audio-busy");
    // Pretend another turn owns the session.
    app.workers.insert(
        session.id.clone(),
        WorkerHandle {
            cancel: CancelToken::new(),
            steer: Weak::new(),
            trim_requests: Default::default(),
            model_updates: Arc::new(Mutex::new(None)),
            unconfirmed: None,
        },
    );
    let message = outbox::WaitingMessage {
        id: 9,
        text: "second".to_owned(),
        mode: outbox::WaitingMode::Queue,
        attachments: Vec::new(),
    };
    app.complete_queued_prep(
        QueuedSend {
            message,
            meta: session.clone(),
            choice: test_audio_model(0),
        },
        Ok(SendPrepared::default()),
    );
    // The message went back to the head of the outbox and no second turn was spawned.
    let waiting = app.waiting.get(&session.id).expect("the message is still queued");
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].text, "second");
    assert!(app.workers.len() == 1, "no second turn was spawned");
    assert!(app.send_preps.is_empty());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn cancelling_a_new_conversation_audio_prep_removes_the_unsent_session() {
    let (ctx, root, mut app, _, clip) = audio_send_app("cancel-new-audio-prep");
    let mut meta = app.store.new_interactive_meta("");
    let workspace = root.join("conversations").join(&meta.id);
    meta.cwd = workspace.to_string_lossy().into_owned();
    let id = meta.id.clone();
    app.new_conversation();
    app.composer = "keep this".into();
    app.start_direct_send(
        &ctx,
        DirectSend {
            typed: app.composer.clone(),
            text: app.composer.clone(),
            was_new: true,
            meta,
            choice: test_audio_model(0),
            audio: vec![test_audio_source(&clip)],
            input: DirectInput::Composer,
        },
    );
    assert!(app.current_preparing());
    let start = Instant::now();
    let ready = loop {
        match app.send_preps[0].job.try_recv() {
            Ok(result) => break result.unwrap(),
            Err(mpsc::TryRecvError::Empty) if start.elapsed().as_secs() < 5 => thread::yield_now(),
            _ => panic!("worker did not stage the message"),
        }
    };
    assert!(workspace.is_dir());
    assert!(app.workspace_busy(&workspace));
    assert!(app.store.load(&id).is_err());
    app.cancel_direct_prep();
    drop(ready);
    assert!(app.send_preps.is_empty());
    assert!(!workspace.exists());
    assert!(!app.paths.trash_dir().join(&id).exists());
    assert_eq!(app.composer, "keep this");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn selecting_a_session_in_a_project_does_not_keep_the_project_plate() {
    let root = test_app_root("project-row-plate");
    let project_dir = root.join("project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let ctx = Context::default();
    barehand_ui::install(&ctx, false);
    fonts::install(&ctx);
    barehand_ui::motion::set_enabled(&ctx, false);
    let mut app = App::new(
        &ctx,
        Paths::rooted(root.join("data")),
        Config::default(),
        false,
        shared_test_event_proxy(),
        None,
    );
    app.splash = None;
    app.splash_considered = true;
    app.cfg.projects.push(Project {
        name: "Plate".to_owned(),
        path: project_dir.to_string_lossy().into_owned(),
    });
    let mut meta = app.store.create(&project_dir.to_string_lossy()).unwrap();
    meta.title = "Plate session".to_owned();
    meta.title_source = TitleSource::Manual;
    meta.project = Some("Plate".to_owned());
    meta.updated = now_unix();
    app.store.save_meta(&meta).unwrap();
    app.index_session(meta.clone());
    app.view_session = Some(meta.id);
    app.view_new = false;
    app.replace_view_items(Arc::new(vec![ConvItem::User {
        text: "a question".into(),
        images: Vec::new(),
        audio: Vec::new(),
        queued: false,
        ts: 0.0,
        user_index: 0,
    }]));
    app.nav_open = true;
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(520.0, 900.0));
    let mut now = 10.0_f64;
    let mut output = None;
    for _ in 0..8 {
        now += 1.0 / 60.0;
        let mut frame = ctx.run_ui(
            egui::RawInput {
                time: Some(now),
                predicted_dt: 1.0 / 60.0,
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| app.ui(ui),
        );
        frame.textures_delta.clear();
        output = Some(frame);
    }
    let output = output.unwrap();
    let palette = app.palette;
    let text_center = |needle: &str| {
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Text(text) if text.galley.text() == needle => {
                    let rect = Rect::from_min_size(text.pos, text.galley.size());
                    Some(clipped.transform_after_tessellation.mul_rect(rect).center())
                }
                _ => None,
            })
            // The window title repeats both names above the menu. The menubar row is the
            // lowest occurrence.
            .max_by(|a, b| a.y.total_cmp(&b.y))
    };
    let selected_plate = |center: Pos2| {
        output.shapes.iter().any(|clipped| {
            matches!(&clipped.shape, egui::Shape::Rect(rect)
                if rect.fill == palette.press
                    && (28.0..=32.0).contains(&rect.rect.height())
                    && clipped.transform_after_tessellation.mul_rect(rect.rect).contains(center))
        })
    };
    let project = text_center("Plate").expect("the project folder row is painted");
    assert!(
        !selected_plate(project),
        "the project folder plate must not stay selected while its session is the selection"
    );
    let session = text_center("Plate session").expect("the selected conversation is painted");
    assert!(
        selected_plate(session),
        "the selected conversation still carries the rounded selection plate"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn near_latest_eases_to_a_moving_tail_then_rearms_sticky_scrolling() {
    let (mut app, root) = test_app("latest-motion");
    let ctx = Context::default();
    barehand_ui::motion::set_enabled(&ctx, true);
    let mut frame = |time: f64, bottom: f32, start: bool| {
        let mut offset = None;
        ctx.run_ui(
            egui::RawInput {
                time: Some(time),
                ..Default::default()
            },
            |_| {
                if start {
                    app.start_reading_jump(&ctx, "session", ReadingJumpKind::Latest { origin: 100.0 });
                }
                offset = app.reading_jump_offset(
                    &ctx,
                    "session",
                    Rect::from_min_size(Pos2::ZERO, Vec2::splat(480.0)),
                    bottom,
                );
            },
        )
        .textures_delta
        .clear();
        offset
    };
    assert_eq!(frame(0.0, 300.0, true), Some(100.0));
    let early = frame(0.04, 300.0, false).unwrap();
    assert!((100.0..116.0).contains(&early));
    assert!((300.0..360.0).contains(&frame(0.32, 360.0, false).unwrap()));
    assert_eq!(frame(0.5, 370.0, false), None);
    assert!(app.reading_jump.is_none() && app.conversation_scroll_to_bottom);
    drop(app);
    let _ = std::fs::remove_dir_all(root);
}
