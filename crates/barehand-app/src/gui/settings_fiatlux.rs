//! Local preferences reuse the settings card, picker and capsule controls.
use super::super::{
    fiatlux_usage::Usage,
    local_models::{Attention, LoadState},
};
use super::*;

pub(super) fn draw(app: &mut App, ui: &mut Ui, stats: &mut Usage, width: f32, palette: Palette) {
    let lang = app.cfg.language;
    section_head(
        app,
        ui,
        width,
        t(lang, "Usage", "用量"),
        None,
        SectionLead::ColumnTop,
        palette,
    );
    usage(stats, lang, ui, width, palette);
    section_head(
        app,
        ui,
        width,
        t(lang, "Configuration", "配置"),
        None,
        SectionLead::BetweenSections,
        palette,
    );

    configuration(app, ui, width, palette);
    section_head(app, ui, width, "NPU", None, SectionLead::BetweenSections, palette);
    npu(app, ui, width, palette);
}

fn configuration(app: &mut App, ui: &mut Ui, width: f32, palette: Palette) {
    let lang = app.cfg.language;
    let action_width = button_width(ui, t(lang, "100% · Cancel", "100% · 取消"), None).max(124.);
    let current = app.local_current();
    let description = current.map(|m| format!("{} · {}", m.name, m.quantization));
    let status = if app.local.reading() {
        t(lang, "Scanning…", "正在扫描…")
    } else {
        t(lang, "None", "无")
    };
    let column = (width - 260.).clamp(240., 364.);
    let mut specs = vec![
        RowSpec {
            title: t(lang, "Current model", "当前模型"),
            desc: Some(description.as_deref().unwrap_or(status)),
            control: control_size(action_width),
            extra_height: 0.,
        },
        RowSpec {
            title: t(lang, "Model path", "模型路径"),
            desc: Some(t(
                lang,
                "Look for supported GGUF models in this folder and its subfolders.",
                "在此文件夹及其子文件夹中查找支持的 GGUF 模型。",
            )),
            control: control_size(column),
            extra_height: 0.,
        },
    ];
    let attention = Preference::new(
        "fiatlux-attention",
        [
            (Attention::Q4_0, text_segment("Q4_0")),
            (Attention::Q8_0, text_segment("Q8_0")),
            (Attention::Full, text_segment("Full")),
        ],
    );
    let default = app.local.default_model();
    let offered = default.map(|m| m.efforts).unwrap_or_default();
    let efforts: Vec<_> = offered
        .iter()
        .map(|e| {
            text_segment(match *e {
                "none" => t(lang, "Off", "关闭"),
                "low" => t(lang, "Low", "低"),
                "medium" => t(lang, "Medium", "中"),
                "high" => t(lang, "High", "高"),
                "xhigh" => t(lang, "XHigh", "极高"),
                _ => e,
            })
        })
        .collect();
    if default.is_some() {
        specs.extend([
            RowSpec {
                title: t(lang, "Default model", "默认模型"),
                desc: Some(t(
                    lang,
                    "Used when no other local model is selected.",
                    "未选用其他本地模型时使用。",
                )),
                control: control_size(column),
                extra_height: 0.,
            },
            RowSpec {
                title: t(lang, "Default reasoning effort", "默认推理强度"),
                desc: Some(t(
                    lang,
                    "Available levels depend on the default model.",
                    "可选档位取决于默认模型。",
                )),
                control: control_size(seg_width(ui, &efforts, SegMetrics::settings())),
                extra_height: 0.,
            },
            RowSpec {
                title: t(lang, "Attention type", "注意力类型"),
                desc: Some(t(
                    lang,
                    "Precision of the key and value cache.",
                    "键值缓存（KV Cache）的精度。",
                )),
                control: attention.size(ui),
                extra_height: 0.,
            },
        ]);
    }
    let slots = dynamic_rows(ui, width, &specs, palette);
    let available = current.is_some();
    model_button(app, ui, slots[0], available, palette);
    if path_control(app, ui, slots[1], false, palette) {
        return;
    }
    let Some(default) = app.local.default_model() else {
        return;
    };
    let names = app.local.names();
    let selected = app
        .local
        .models
        .iter()
        .position(|m| m.path == default.path)
        .unwrap_or(0);
    if let Some(i) = select_at(ui, slots[2], "fiatlux-default", &names[selected], names, palette)
        && i != selected
    {
        app.local.prefs.default_model.clone_from(&app.local.models[i].path);
        app.local.prefs.effort = None;
        app.sync_local_load();
        app.save_local_models();
        ui.ctx().request_repaint();
        return;
    }
    let selected = offered
        .iter()
        .position(|e| *e == app.local.effort(default))
        .unwrap_or_default();
    let control = SegControl {
        options: &efforts,
        selected,
        metrics: SegMetrics::settings(),
        id: "fiatlux-effort",
    };
    if let Some(index) = seg_at(app, ui, slots[3], control, palette)
        && index != selected
    {
        app.local.prefs.effort = Some(offered[index].to_owned());
        app.save_local_models();
    }
    if let Some(mode) = attention.pick(app, ui, slots[4], palette, app.local.prefs.attention) {
        app.local.prefs.attention = mode;
        app.save_local_models();
    }
}

fn model_button(app: &mut App, ui: &Ui, slot: Rect, available: bool, palette: Palette) {
    let lang = app.cfg.language;
    let progress;
    let (label, kind, id, hint) = match &app.local.loading {
        LoadState::Idle => (
            t(lang, "Load", "加载"),
            ButtonKind::Primary,
            "fiatlux-load",
            t(
                lang,
                "Open and index the GGUF files for on-demand access. Inference is not available yet.",
                "打开 GGUF 分片并建立按需访问索引。暂不支持推理。",
            ),
        ),
        LoadState::Opening { .. } => {
            progress = format!(
                "{}% · {}",
                app.local.loading.percent().unwrap_or(0),
                t(lang, "Cancel", "取消")
            );
            (
                progress.as_str(),
                ButtonKind::Secondary,
                "fiatlux-cancel",
                t(lang, "Cancel loading and close the files.", "取消加载并关闭文件。"),
            )
        }
        LoadState::Loaded(_) => (
            t(lang, "Eject", "卸载"),
            ButtonKind::Secondary,
            "fiatlux-eject",
            t(
                lang,
                "Release the model index and all open shards.",
                "释放模型索引并关闭全部分片。",
            ),
        ),
    };
    let response = button_response(ui, slot, label, kind, Id::unique(id), palette, available).on_hover_text(hint);
    if response.clicked() && available {
        if matches!(app.local.loading, LoadState::Idle) {
            app.begin_local_load(ui.ctx());
        } else {
            app.local.loading = LoadState::Idle;
            ui.ctx().request_repaint();
        }
    }
}

fn npu(app: &mut App, ui: &mut Ui, width: f32, palette: Palette) {
    let lang = app.cfg.language;
    let supported = app.local.snapdragon;
    let enabled = supported && app.local.prefs.npu;
    let status = t(lang, "Not supported yet", "暂不支持");
    let status_text = widgets::line(ui.ctx(), status, FontId::new(13., fonts::regular()), palette.muted);
    let status_width = if supported { 0. } else { status_text.size().x + 12. };
    let specs = [
        RowSpec {
            title: t(lang, "Enable NPU", "启用 NPU"),
            desc: Some(t(
                lang,
                "Allow Fiatlux to use a Snapdragon NPU when a compatible backend and Skel are available.",
                "在后端与 Skel 兼容时，允许 Fiatlux 使用骁龙 NPU。",
            )),
            control: control_size(40. + status_width),
            extra_height: 0.,
        },
        RowSpec {
            title: t(lang, "Skel path", "Skel 路径"),
            desc: Some(t(
                lang,
                "Folder containing the Hexagon Skel .so files for your device.",
                "存放与此设备匹配的 Hexagon Skel .so 文件的文件夹。",
            )),
            control: control_size((width - 260.).clamp(240., 364.)),
            extra_height: 0.,
        },
    ];
    let slots = dynamic_rows(ui, width, &specs[..1 + usize::from(enabled)], palette);
    let slot = slots[0];
    if !supported {
        let track = Rect::from_center_size(Pos2::new(slot.left() + 20., slot.center().y), Vec2::new(40., 24.));
        let response = ui.interact_enabled(track, Id::unique("fiatlux-enable-npu"), Sense::click(), false);
        response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Switch, false, false, specs[0].title));
        ui.painter()
            .rect_filled(track, 12., palette.fill_strong.gamma_multiply(0.65));
        ui.painter()
            .circle_filled(track.center() - Vec2::new(8., 0.), 10., palette.bg);
        widgets::paint_label(ui.painter(), slot.left() + 52., slot.center().y, status_text);
        return;
    }
    if toggle_at(ui, slot, enabled, Id::unique("fiatlux-enable-npu"), palette) {
        app.local.prefs.npu = !enabled;
        app.save_local_models();
        if !enabled {
            app.notice_l(
                "NPU preference saved. Hexagon inference is not supported yet.",
                "已保存 NPU 偏好。暂不支持 Hexagon 推理。",
            );
        }
    }
    if let Some(&path) = slots.get(1) {
        path_control(app, ui, path, true, palette);
    }
}

/// Both folders have independent debounce deadlines. A Skel edit never rescans or
/// ejects a model, and it never authorizes loading native code.
fn path_control(app: &mut App, ui: &mut Ui, slot: Rect, skel: bool, palette: Palette) -> bool {
    let lang = app.cfg.language;
    let (id, browse, title, hint) = if skel {
        (
            "fiatlux-skel-path",
            "fiatlux-skel-browse",
            t(lang, "Choose the Skel folder", "选择 Skel 文件夹"),
            t(lang, "Skel folder", "Skel 文件夹"),
        )
    } else {
        (
            "fiatlux-path",
            "fiatlux-browse",
            t(lang, "Choose the GGUF model folder", "选择 GGUF 模型文件夹"),
            t(lang, "GGUF folder", "GGUF 模型文件夹"),
        )
    };
    let [input, pick] = footer_actions(slot, (slot.width() - CONTROL_HEIGHT - 8.).max(20.), CONTROL_HEIGHT);
    let value = if skel {
        &mut app.local.skel_edit
    } else {
        &mut app.local.path_edit
    };
    // text_input_at uses Ui::put, which advances the cursor. The card has already
    // allocated all five rows: don't pull the following NPU section up over them.
    let mut field = ui.new_child(UiBuilder::new().max_rect(input));
    let entry = text_input_at(&mut field, input, Id::unique(id), value, hint, false, palette);
    if entry.changed() {
        app.local.edit(ui.ctx(), skel);
    }
    let changed = if skel {
        app.local.skel_edit != app.local.prefs.skel_path
    } else {
        app.local.path_edit != app.local.prefs.model_path
    };
    let mut apply = entry.lost_focus() && (changed || ui.input(|i| i.key_pressed(egui::Key::Enter)));
    if widgets::icon_button(
        ui,
        &mut app.icons,
        pick,
        Id::unique(browse),
        ("folderOpen", BUTTON_ICON),
        ButtonKind::Secondary,
        palette,
    )
    .on_hover_text(title)
    .clicked()
    {
        match barehand_platform::dialog::pick_folder(title) {
            Ok(Some(folder)) => {
                let edit = if skel {
                    &mut app.local.skel_edit
                } else {
                    &mut app.local.path_edit
                };
                *edit = folder.to_string_lossy().into_owned();
                apply = true;
            }
            Ok(None) => {}
            Err(error) => app.notice(&error),
        }
    }
    if apply {
        if skel {
            app.save_skel_path();
        } else {
            app.scan_local_models(ui.ctx());
        }
        ui.ctx().request_repaint();
    }
    apply
}

fn usage(stats: &mut Usage, lang: Language, ui: &mut Ui, width: f32, palette: Palette) {
    stats.update(ui.ctx());
    let sample = &stats.sample;
    let ram = sample.ram.map(|n| format!("{:.1} MiB", n as f64 / 1048576.));
    let meters = [
        (
            "TTFT",
            None,
            t(
                lang,
                "Time to the first token. Available once inference is supported.",
                "从请求到首个 token 的耗时，支持推理后可用。",
            ),
        ),
        (
            "Decode TPS",
            None,
            t(
                lang,
                "Committed tokens per second. Available once inference is supported.",
                "每秒提交的 token 数，支持推理后可用。",
            ),
        ),
        (
            "RAM",
            ram,
            t(lang, "Barehand’s current working set.", "Barehand 进程的实时工作集。"),
        ),
        (
            t(lang, "Power", "功耗"),
            sample.package_watts.map(|w| format!("{w:.1} W")),
            t(
                lang,
                "Processor package power from Windows Energy Meter. A dash means no reading is available.",
                "Windows 能源计量器报告的处理器封装功耗。长横线表示暂无读数。",
            ),
        ),
    ];
    let details = [
        (
            "CPU",
            sample.cpu,
            t(
                lang,
                "System CPU busy time, excluding idle time.",
                "整机 CPU 非空闲时间占比。",
            ),
        ),
        (
            "GPU",
            sample.gpu,
            t(
                lang,
                "Busiest hardware compute or 3D engine across all processes.",
                "整机最繁忙的 GPU 计算或 3D 引擎的忙时占比。",
            ),
        ),
        (
            "NPU",
            sample.npu,
            t(
                lang,
                "Busiest NPU engine across all processes. A dash means the counter is unavailable.",
                "整机最繁忙的 NPU 引擎的忙时占比。长横线表示暂无读数。",
            ),
        ),
    ];
    let narrow = width < 510.;
    let columns = if width < 460. { 2 } else { 4 };
    let rows = meters.len() / columns;
    let bottom_h = if narrow { 88. } else { 56. };
    let heights = [82., 82., bottom_h];
    let mut pos = allocate_card(ui, width, heights[2 - rows..].iter().copied(), palette);
    let top = next_row(&mut pos, width, 82. * rows as f32);
    let bottom = next_row(&mut pos, width, bottom_h);
    let pad = if narrow { 10. } else { 20. };
    let caption = FontId::new(13., fonts::regular());
    let value = FontId::new(if narrow { 15. } else { 18. }, fonts::named(fonts::SEMIBOLD));
    for (i, (name, v, tip)) in meters.into_iter().enumerate() {
        let w = width / columns as f32;
        let col = i % columns;
        let rect = Rect::from_min_size(
            top.min + Vec2::new(w * col as f32, 82. * (i / columns) as f32),
            Vec2::new(w, 82.),
        );
        if col > 0 {
            ui.painter()
                .vline(rect.left(), rect.y_range(), Stroke::new(1., palette.hair));
        }
        let label = widgets::truncated_line(ui.ctx(), name, caption.clone(), palette.muted, w - 2. * pad);
        let number = widgets::truncated_line(
            ui.ctx(),
            v.as_deref().unwrap_or("—"),
            value.clone(),
            palette.ink,
            w - 2. * pad,
        );
        widgets::paint_label(ui.painter(), rect.left() + pad, rect.top() + 25., label);
        widgets::paint_label(ui.painter(), rect.left() + pad, rect.top() + 55., number);
        ui.interact(rect, Id::unique(("fiatlux-metric", i)), Sense::hover())
            .on_hover_text(tip);
    }
    let heading = widgets::line(
        ui.ctx(),
        t(lang, "System compute usage", "整机算力使用率"),
        caption.clone(),
        palette.muted,
    );
    let axis = if narrow { bottom.top() + 21. } else { bottom.center().y };
    widgets::paint_label(ui.painter(), bottom.left() + pad, axis, heading);
    // Lay out from the right edge in fixed-width number slots. A change from 9.9%
    // to 100.0% must not move the neighbouring labels or the hover targets.
    let font = FontId::new(14., fonts::named(fonts::SEMIBOLD));
    let value_width = widgets::line(ui.ctx(), "100.0%", font.clone(), palette.ink)
        .size()
        .x
        .ceil();
    let gap = if narrow { 16. } else { 32. };
    let y = bottom.bottom() - 28.;
    let mut right = bottom.right() - pad;
    for (name, pct, tip) in details.into_iter().rev() {
        let text = pct.map(|v| format!("{v:.1}%")).unwrap_or_else(|| "—".into());
        let label = widgets::line(ui.ctx(), name, caption.clone(), palette.muted);
        let number = widgets::line(ui.ctx(), &text, font.clone(), palette.ink);
        let left = right - value_width - 6. - label.size().x;
        widgets::paint_label(ui.painter(), left, y, label);
        widgets::paint_label(ui.painter(), right - number.size().x, y, number);
        let rect = Rect::from_min_max(Pos2::new(left, y - 20.), Pos2::new(right, y + 20.));
        ui.interact(rect, Id::unique(("fiatlux-device", name)), Sense::hover())
            .on_hover_text(tip);
        right = left - gap;
    }
}
