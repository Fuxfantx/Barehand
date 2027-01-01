//! Menubar navigation, history, filtering and project rows.

use barehand_ui::theme::ROW_RADIUS;

use super::*;

const NAV_ICON_X: f32 = 18.0;
const NAV_LABEL_X: f32 = 36.5;
const LIST_INSET: f32 = 4.0;
const LIST_LABEL_X: f32 = 28.0;
const ROW_LABEL_X: f32 = LIST_LABEL_X - LIST_INSET;
const ROW_MARK_X: f32 = ROW_LABEL_X * 0.5;

// The modifier can already be up by the end of the frame containing the click.
fn activation_modifiers(response: &egui::Response) -> egui::Modifiers {
    let pointer = response.clicked_by(egui::PointerButton::Primary);
    response.ctx.input(|input| {
        input
            .events
            .iter()
            .rev()
            .find_map(|event| match event {
                egui::Event::PointerButton {
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers,
                    ..
                } if pointer => Some(*modifiers),
                egui::Event::Key {
                    key: egui::Key::Enter | egui::Key::Space,
                    pressed: true,
                    modifiers,
                    ..
                } if !pointer => Some(*modifiers),
                _ => None,
            })
            .unwrap_or(input.modifiers)
    })
}

impl MenubarRows {
    fn history_key<'a>(&'a self, group: Option<&'a [MenubarSession]>, index: usize) -> &'a str {
        match group {
            Some(sessions) => &sessions[index].id,
            None => &self.projects[index].path,
        }
    }
}

// Keep hit targets and drag slots contiguous. Only the surface needs a gutter,
// including while hover and selection are fading on neighbouring rows.
fn session_surface(row: Rect) -> Rect {
    row.shrink2(Vec2::new(0.0, 1.0))
}

#[test]
fn menubar_search_leaves_room_for_the_icon_and_centres_the_hint() {
    let ctx = Context::default();
    barehand_ui::install(&ctx, true);
    let rect = Rect::from_min_size(Pos2::new(12.0, 40.0), Vec2::new(235.0, widgets::SEARCH_HEIGHT));
    for hint in ["Search sessions", "搜索对话"] {
        let mut out = ctx.run_ui(Default::default(), |ui| {
            let mut query = String::new();
            let edit = widgets::search_edit(
                &mut query,
                Id::unique("fixture"),
                hint,
                Palette::dark(),
                widgets::SEARCH_INSET,
            );
            let response = widgets::place_search(ui, &mut IconCache::new(), rect, edit, Palette::dark());
            assert_eq!(response.rect, rect);
        });
        out.textures_delta.clear();
        let label = out
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == hint => Some(t),
                _ => None,
            })
            .unwrap();
        assert!(label.pos.x >= rect.left() + 28.0);
        let axis = label.pos.y + widgets::ink_bounds(&label.galley).center().y;
        assert!(
            (axis - rect.center().y).abs() <= 2.0,
            "{hint}: {axis} vs {}",
            rect.center().y
        );
    }
}

#[test]
fn adjacent_session_surfaces_keep_a_gutter_without_moving_the_title_axis() {
    for density in [Density::Compact, Density::Comfortable] {
        let h = menubar_session_height(density);
        let row = Rect::from_min_size(Pos2::new(4.0, 12.25), Vec2::new(200.0, h));
        let next = row.translate(Vec2::new(0.0, h));
        let plate = session_surface(row);
        assert_eq!(plate.center(), row.center());
        assert!(session_surface(next).top() - plate.bottom() >= 1.99);
    }
}

struct SessionGroup<'a> {
    key: &'a str,
    rows: &'a [MenubarSession],
    indices: &'a [usize],
}

/// Lay out the two counters from the shortcut edge inward. A fading badge gives its
/// space back to its neighbour and retains its last nonzero number until it is gone.
fn paint_activity_counts(
    painter: &egui::Painter,
    row: Rect,
    right: f32,
    palette: Palette,
    (running, review): (usize, usize),
) -> f32 {
    const RADIUS: f32 = 3.0;
    const DOT_GAP: f32 = 4.0;
    const BADGE_GAP: f32 = 10.0;
    let ctx = painter.ctx();
    let axis = row.center().y;
    let mut edge = right;
    let review_id = Id::unique("menubar-review-count");
    let running_id = Id::unique("menubar-running-count");
    let running_visible = motion::toggle(ctx, running_id.with("visible"), running > 0);
    let review_visible = motion::toggle(ctx, review_id.with("visible"), review > 0);
    for (count, color, id, visible) in [
        (review, palette.ok, review_id, review_visible),
        (running, palette.violet, running_id, running_visible),
    ] {
        if visible == 0.0 {
            if count == 0 {
                ctx.data_mut(|data| data.remove::<CountSwap>(id));
            }
            continue;
        }
        let now = ctx.input(|i| i.time);
        let animate = motion::enabled(ctx);
        let count = count.min(100);
        let (current, previous, changed) = ctx.data_mut(|data| {
            let swap = data.get_temp_mut_or_default::<CountSwap>(id);
            if count != 0 && swap.count != Some(count) {
                swap.previous = swap.count.replace(count);
                swap.changed = now;
            }
            if !animate || now - swap.changed >= f64::from(motion::ENTER_SECONDS) {
                swap.previous = None;
            }
            (swap.count, swap.previous, swap.changed)
        });
        let Some(current) = current else { continue };
        let label = |value: usize| {
            let number;
            let text = if value > 99 {
                "99+"
            } else {
                number = value.to_string();
                &number
            };
            line(ctx, text, FontId::new(11.0, fonts::regular()), palette.muted)
        };
        let galley = label(current);
        let old = previous.map(label);
        let t = if old.is_some() {
            ctx.request_repaint();
            motion::ease(((now - changed) / f64::from(motion::ENTER_SECONDS)) as f32)
        } else {
            1.0
        };
        let width = galley.size().x;
        let text_width = old.as_ref().map_or(width, |old| egui::lerp(old.size().x..=width, t));
        let dot = Pos2::new(edge - text_width - DOT_GAP - RADIUS, axis);
        let mut advance = text_width + DOT_GAP + 2.0 * RADIUS + BADGE_GAP;
        // Reveal only the space that has opened up while the other badge slides aside.
        // Its opacity (not count) matters when both counters are fading out together.
        let mut clip = row;
        if id == review_id && running_visible > 0.0 {
            advance *= visible;
            clip.set_left((edge - advance + 2.0).min(edge));
        }
        let mut faded = painter.with_clip_rect(clip);
        faded.set_opacity(visible);
        faded.circle_filled(dot, RADIUS, color);
        if let Some(old) = old {
            clip.set_left(clip.left().max(dot.x + RADIUS));
            faded = painter.with_clip_rect(clip);
            faded.set_opacity(visible * (1.0 - t));
            widgets::paint_galley_ink_centered(&faded, edge - old.size().x, axis, old);
        }
        faded.set_opacity(visible * t);
        widgets::paint_galley_ink_centered(&faded, edge - width, axis, galley);
        edge -= advance;
    }
    (right - edge - BADGE_GAP).max(0.0)
}

impl App {
    pub(super) fn project_available(&self, path: &str) -> bool {
        self.project_availability
            .value
            .as_deref()
            .is_none_or(|missing| !missing.contains(path))
    }

    pub(super) fn refresh_project_availability(&mut self, ctx: &Context) {
        if self.project_availability_key != self.cfg.projects {
            self.project_availability.invalidate();
            self.project_availability_key.clone_from(&self.cfg.projects);
        }
        if self.cfg.projects.is_empty() || !self.project_availability.needs_load() {
            return;
        }
        let paths: Vec<_> = self.cfg.projects.iter().map(|project| project.path.clone()).collect();
        self.project_availability.update(ctx, move |_, cancel| {
            Ok(paths
                .into_iter()
                .take_while(|_| !cancel.is_cancelled())
                .filter(|path| !Path::new(path).is_dir())
                .collect())
        });
    }

    pub(super) fn draw_menubar_layer(
        &mut self,
        ui: &mut Ui,
        layer: egui::LayerId,
        local: Rect,
        progress: f32,
        interactable: bool,
    ) {
        let ctx = ui.ctx();
        let shift = Vec2::new(-local.width() * (1.0 - progress), 0.0);
        ctx.set_transform_layer(layer, egui::emath::TSTransform::from_translation(shift));
        let now = ctx.input(|input| input.time);
        ctx.memory_mut(|memory| {
            memory.areas_mut().set_state(
                layer,
                egui::AreaState {
                    pivot_pos: Some(local.min),
                    pivot: egui::Align2::LEFT_TOP,
                    size: Some(local.size()),
                    interactable,
                    last_became_visible_at: Some(now),
                },
            );
        });
        ui.scope_builder(egui::UiBuilder::new().layer_id(layer).max_rect(local), |ui| {
            ui.set_clip_rect(local.intersect(ui.clip_rect()));
            self.draw_menubar(ui, local, interactable.then_some(shift));
        });
    }

    fn draw_menubar(&mut self, ui: &mut Ui, rect: Rect, screen_shift: Option<Vec2>) {
        self.refresh_project_availability(ui.ctx());
        let palette = self.palette;
        let language = self.cfg.language;
        let ctx = ui.ctx().clone();
        let applied = self.menubar_history.apply_pending().is_some();
        let pruned = self
            .menubar_history
            .retain_projects(|path| self.cfg.projects.iter().any(|project| project.path == path));
        if applied || pruned {
            ctx.request_repaint();
        }
        if let Some(scroll) = self.menubar_history.take_compact_scroll_restore() {
            self.menubar_scroll = scroll;
        }
        let painter = ui.painter().clone();
        let height = rect.height();
        let menubar_width = rect.width();
        painter.rect_filled(rect, 0.0, palette.side);
        painter.rect_filled(
            Rect::from_min_max(Pos2::new(menubar_width - 1.0, 0.0), Pos2::new(menubar_width, height)),
            0.0,
            palette.hair,
        );

        // The splash owns the lockup until it lands on this exact rectangle.
        let header_axis = HEADER_HEIGHT * 0.5;
        let logo_height = 27.0;
        let logo_width = logo_height * LOCKUP_ASPECT;
        let logo_rect = Rect::from_center_size(
            Pos2::new(MENUBAR_PAD + 8.0 + logo_width * 0.5, header_axis),
            Vec2::new(logo_width, logo_height),
        );
        if self.splash.is_none()
            && let Some(texture) = self.brand.lockup(&ctx, self.dark, logo_width)
        {
            painter.add(egui::Shape::image(
                texture.id(),
                logo_rect,
                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                Color32::WHITE,
            ));
        }
        let hide_rect = Rect::from_center_size(
            Pos2::new(menubar_width - MENUBAR_PAD - 15.0, header_axis),
            Vec2::splat(30.0),
        );
        // The splash and native caption use screen coordinates, not the layer's local ones.
        if let Some(shift) = screen_shift {
            self.menubar_brand_rect = Some(logo_rect.translate(shift));
            self.titlebar_exclusions.push(hide_rect.translate(shift));
        }
        let hide = ui.interact(hide_rect, Id::unique("menubar-hide"), Sense::click());
        let toggle_color = widgets::paint_button(ui, hide_rect, &hide, widgets::ButtonKind::Quiet, palette);
        let clicked = hide.clicked();
        hide.on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(t(self.cfg.language, "Collapse menu", "收起菜单"));
        self.icons
            .paint_optical(&ctx, &painter, "side", centered_square(hide_rect, 20.0), toggle_color);
        if clicked {
            self.hide_menubar();
        }

        let scale = ctx.pixels_per_point();
        let snap = |points: f32| (points * scale).round() / scale;
        let nav_width = snap(menubar_width - MENUBAR_PAD) - snap(MENUBAR_PAD);
        let row_height = snap(13.0 * BODY_LINE + 18.0);
        // Leave a little more room below the permanent New plate than between plain rows.
        let mut nav_bottom = snap(HEADER_HEIGHT + 8.0);
        for (item, gap) in [
            (Navigation::New, 0.0),
            (Navigation::Search, 3.0),
            (Navigation::Activity, 1.0),
        ] {
            let nav = Rect::from_min_size(
                Pos2::new(snap(MENUBAR_PAD), nav_bottom + snap(gap)),
                Vec2::new(nav_width, row_height),
            );
            nav_bottom = nav.bottom();
            if self.nav_row(ui, nav, &item) {
                match item {
                    Navigation::New => self.new_conversation_like_current(&ctx),
                    Navigation::Search => self.open_command_palette(),
                    Navigation::Activity => self.open_activity(),
                }
            }
        }
        let filter_id = Id::unique("menubar-session-filter");
        let mut filter_visible = self.menubar_filter_open && !self.any_modal();
        // Read Enter and Escape before TextEdit can surrender focus or consume them.
        let mut filter_submit = false;
        let mut filter_escape = false;
        if filter_visible && ctx.memory(|memory| memory.has_focus(filter_id)) {
            let escaped = ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            if escaped {
                filter_escape = true;
            } else if !self.menubar_filter.trim().is_empty() {
                filter_submit = ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
            }
        }
        if filter_escape {
            self.close_menubar_filter();
            self.focus_composer = !self.nav_open;
            filter_visible = false;
        }
        let history_visible = self.menubar_history.is_open() && !filter_visible;
        if !filter_visible
            && !self.any_modal()
            && let Some(id) = self.menubar_history.take_focus()
        {
            ctx.memory_mut(|memory| memory.request_focus(id));
        }
        // Opening the filter pushes the session list down on the shared slide clock instead of
        // jumping it. The field itself settles at the top of that band and fades in on its own.
        let filter_shift = motion::scalar(
            &ctx,
            Id::unique("menubar-filter-shift"),
            if filter_visible { FILTER_BAND } else { MENUBAR_NAV_GAP },
        );
        let sessions_top = nav_bottom + filter_shift;

        // The sessions list.
        let footer_height = 12.0 + 13.0 * BODY_LINE + 14.0;
        let footer_top = height - MENUBAR_PAD - footer_height;
        let sessions_bottom = footer_top - 8.0 - 12.0;
        // The session/project list sits four points wider on each side than the navigation,
        // as FreeHand's #sessions negative margin does.
        let content_x = MENUBAR_PAD - 4.0;
        let content_w = menubar_width - 2.0 * (MENUBAR_PAD - 4.0);
        let list_rect = Rect::from_min_max(Pos2::new(0.0, sessions_top), Pos2::new(menubar_width, sessions_bottom));
        let pointer_over_list = ui.rect_contains_pointer(list_rect);
        if filter_visible {
            self.draw_menubar_filter(ui, &ctx, &painter, content_x, nav_bottom + 6.0, content_w);
            filter_visible = self.menubar_filter_open && !self.any_modal();
            if filter_visible {
                self.refresh_menubar_filter(&ctx);
            }
        }
        let filter_rows_shown = filter_visible && !self.menubar_filter.trim().is_empty();
        let mut scroll_activity = pointer_over_list
            && ctx.input_mut(|input| {
                let direct = input.scroll_source() != Some(egui::MouseWheelSource::Momentum);
                let consumed = if filter_rows_shown {
                    input.scroll_vertical(&mut self.menubar_filter_scroll, self.menubar_filter_scroll_max)
                } else if history_visible {
                    self.menubar_history
                        .current_mut()
                        .is_some_and(|page| input.scroll_vertical(&mut page.scroll, page.scroll_max))
                } else if !filter_visible {
                    input.scroll_vertical(&mut self.menubar_scroll, self.menubar_scroll_max)
                } else {
                    false
                };
                direct && consumed
            });
        let scroll = self.menubar_scroll.min(self.menubar_scroll_max);
        let filter_scroll = self.menubar_filter_scroll.min(self.menubar_filter_scroll_max);
        let mut y = if filter_rows_shown {
            sessions_top - filter_scroll
        } else {
            sessions_top - scroll
        };
        if filter_rows_shown {
            // Clip results to their own scroll viewport above the footer.
            let old_clip = ui.clip_rect();
            let results_clip = list_rect.intersect(old_clip);
            ui.set_clip_rect(results_clip);
            let results_layer = ui.layer_id();
            let results_start = motion::mark(&ctx, results_layer);
            // The results arrive on the shared entrance clock instead of swapping in on the
            // first keystroke: one child surface fades every row, dot and label together.
            let appear = motion::appear(&ctx, Id::unique("menubar-filter-results"));
            let mut faded = painter.clone();
            faded.set_opacity(appear);
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(ui.max_rect()));
            child.multiply_opacity(appear);
            self.draw_menubar_filter_results(
                &mut MenubarCanvas {
                    ui: &mut child,
                    ctx: &ctx,
                    painter: &faded,
                    x: content_x,
                    width: content_w,
                    now: now_unix(),
                },
                &mut y,
                filter_submit,
            );
            ui.set_clip_rect(old_clip);
            // Cancel the field and list ghosts together when the entire menubar leaves.
            let results_end = motion::mark(&ctx, results_layer);
            motion::remember_slide_in(
                &ctx,
                menubar_slide_group(),
                Id::unique("menubar-filter-results-slide"),
                results_layer,
                results_start..results_end,
                Vec2::new(0.0, -motion::RISE_FROM),
                motion::SLIDE_SECONDS,
            );
            // Recover the full content extent from the scrolled bottom edge.
            let content_bottom = y + filter_scroll;
            self.menubar_filter_scroll_max = (content_bottom - sessions_bottom).max(0.0);
            if self.menubar_filter_scroll_max <= 0.0 {
                self.menubar_filter_scroll = 0.0;
            } else {
                self.menubar_filter_scroll = self.menubar_filter_scroll.min(self.menubar_filter_scroll_max);
            }
        } else if history_visible {
            self.draw_menubar_history(ui, &ctx, list_rect, content_x, content_w);
        } else {
            // Capture the settled geometry before applying the incoming transform.
            let compact_layer = ui.layer_id();
            let compact_start = motion::mark(&ctx, compact_layer);
            let compact_entrance = motion::Entrance::swift(Id::unique("menubar-compact-enter"));
            let compact_opacity = compact_entrance.opacity(&ctx);
            let compact_sign = self.menubar_history.compact_enter_sign().unwrap_or(0.0);
            let list_clip = list_rect.intersect(ui.clip_rect());
            ui.scope_builder(UiBuilder::new().max_rect(list_clip), |ui| {
                ui.multiply_opacity(compact_opacity);
                let old_clip = ui.clip_rect();
                ui.set_clip_rect(list_clip.intersect(old_clip));
                let list_painter = ui.painter().clone();
                self.draw_menubar_sections(
                    &mut MenubarCanvas {
                        ui: &mut *ui,
                        ctx: &ctx,
                        painter: &list_painter,
                        x: content_x,
                        width: content_w,
                        now: now_unix(),
                    },
                    &mut y,
                );
                ui.set_clip_rect(old_clip);
            });
            let compact_end = motion::mark(&ctx, compact_layer);
            let content_bottom = y + scroll;
            self.menubar_scroll_max = (content_bottom - sessions_top - (sessions_bottom - sessions_top)).max(0.0);
            if self.menubar_scroll_max <= 0.0 {
                self.menubar_scroll = 0.0;
            } else {
                self.menubar_scroll = self.menubar_scroll.min(self.menubar_scroll_max);
            }
            // Never refresh the snapshot at a moving offset: the outgoing ghost would
            // then overlap the incoming search field.
            let shift_settled =
                (filter_shift - MENUBAR_NAV_GAP).abs() <= 0.01 || (filter_shift - FILTER_BAND).abs() <= 0.01;
            if shift_settled {
                // On filter entry move the outgoing list by the field's inset. Otherwise
                // follow the direction of the history stack.
                let exit_offset = if filter_shift > MENUBAR_NAV_GAP + 0.01 {
                    Vec2::new(0.0, -(filter_shift - MENUBAR_NAV_GAP))
                } else {
                    self.menubar_history.exit_offset()
                };
                // Overwrite any snapshot from before a history page. Skipping this on the entrance
                // frame would let the old compact snapshot start an exit ghost over the returning list.
                motion::remember_slide_in(
                    &ctx,
                    menubar_slide_group(),
                    Id::unique("menubar-compact-slide"),
                    compact_layer,
                    compact_start..compact_end,
                    exit_offset,
                    motion::SLIDE_SECONDS,
                );
            }
            compact_entrance.settle(
                &ctx,
                compact_layer,
                compact_start,
                Vec2::new(0.0, compact_sign * motion::RISE_FROM),
            );
        }
        if filter_visible {
            self.menubar_scroll = 0.0;
            self.menubar_scroll_max = 0.0;
        }
        let (active_scroll, active_scroll_max, scrollbar_top) = if filter_rows_shown {
            (self.menubar_filter_scroll, self.menubar_filter_scroll_max, sessions_top)
        } else if history_visible {
            self.menubar_history
                .current()
                .map(|page| {
                    (
                        page.scroll,
                        page.scroll_max,
                        sessions_top + MENUBAR_HISTORY_HEADER_HEIGHT,
                    )
                })
                .unwrap_or((0.0, 0.0, sessions_top))
        } else {
            (self.menubar_scroll, self.menubar_scroll_max, sessions_top)
        };
        // Reveal the thumb for wheel input, dragging or hovering its reserved strip.
        let bar_hint = (ui.spacing().scroll.bar_width
            + ui.spacing().scroll.bar_inner_margin
            + ui.spacing().scroll.bar_outer_margin)
            .max(ui.spacing().scroll.floating_width)
            + 4.0;
        let pointer = ctx.input(|input| input.pointer.hover_pos());
        let pointer_on_this_layer = pointer
            .and_then(|position| ctx.layer_id_at(position))
            .is_none_or(|layer| layer == ui.layer_id());
        let list = Rect::from_min_max(
            Pos2::new(0.0, scrollbar_top),
            Pos2::new(menubar_width - 1.0, sessions_bottom),
        );
        widgets::paint_edge_fades(
            &painter,
            list,
            palette.side,
            active_scroll,
            active_scroll_max - active_scroll,
        );
        let thumb_hover = active_scroll_max > 0.0
            && scrollbar_top < sessions_bottom
            && pointer.is_some_and(|position| {
                pointer_on_this_layer && list_rect.contains(position) && position.x >= menubar_width - bar_hint
            });
        let thumb_id = Id::unique("menubar-thumb-drag-pressing");
        let (pressed, released, down) = ctx.input(|input| {
            (
                input.pointer.primary_pressed(),
                input.pointer.primary_released(),
                input.pointer.primary_down(),
            )
        });
        // A drag belongs to the thumb it started on, even after the pointer leaves the strip.
        let thumb_down = if pressed {
            let pressing = thumb_hover && !ctx.data(|data| data.get_temp::<bool>(thumb_id).unwrap_or(false));
            ctx.data_mut(|data| data.insert_temp(thumb_id, pressing));
            pressing
        } else if released || !down {
            ctx.data_mut(|data| data.remove::<bool>(thumb_id));
            false
        } else {
            ctx.data(|data| data.get_temp::<bool>(thumb_id).unwrap_or(false))
        };
        scroll_activity |= thumb_down;
        let menubar_scrollbar = if barehand_ui::widgets::scrollbars_always_visible(&ctx) {
            1.0
        } else {
            // The thumb keeps the visible interval and the fade of every egui scroll bar: one
            // affordance, one implementation (`scroll_area`'s hold and fade).
            let now = ctx.input(|input| input.time);
            let hold = Id::unique("menubar-scrollbar-hold");
            let until = if scroll_activity || thumb_hover {
                let previous = ctx.data(|data| data.get_temp::<f64>(hold).unwrap_or(f64::NEG_INFINITY));
                let until = egui::containers::scroll_area::scroll_bar_hold_until(previous, now);
                ctx.data_mut(|data| data.insert_temp(hold, until));
                until
            } else {
                ctx.data(|data| data.get_temp::<f64>(hold).unwrap_or(f64::NEG_INFINITY))
            };
            if until > now {
                ctx.request_repaint_after(Duration::from_secs_f64(until - now));
            }
            egui::containers::scroll_area::scroll_bar_fade(&ctx, Id::unique("menubar-scrollbar-active"), until > now)
        };
        if active_scroll_max > 0.0 && menubar_scrollbar > 0.01 {
            let track = Rect::from_min_max(
                Pos2::new(menubar_width - 6.0, scrollbar_top + 4.0),
                Pos2::new(menubar_width - 4.0, sessions_bottom - 4.0),
            );
            let view = (sessions_bottom - scrollbar_top - 8.0).max(1.0);
            let total = view + active_scroll_max;
            let thumb = (view / total).clamp(0.08, 1.0);
            let thumb_h = track.height() * thumb;
            let travel = track.height() - thumb_h;
            let progress = if active_scroll_max > 0.0 {
                active_scroll / active_scroll_max
            } else {
                0.0
            };
            if thumb_down
                && let Some(pointer) = pointer
                && travel > 0.0
                && ctx.input(|input| !input.pointer.primary_released())
            {
                // The thumb follows the pointer within the track; the list is redrawn at the
                // dragged offset next frame.
                let dragged = ((pointer.y - track.top() - thumb_h * 0.5) / travel).clamp(0.0, 1.0);
                let target = dragged * active_scroll_max;
                if filter_rows_shown {
                    self.menubar_filter_scroll = target;
                } else if let Some(page) = self.menubar_history.current_mut().filter(|_| history_visible) {
                    page.scroll = target;
                } else {
                    self.menubar_scroll = target;
                }
                ctx.request_repaint();
            }
            painter.rect_filled(
                Rect::from_min_size(
                    Pos2::new(track.left(), track.top() + travel * progress),
                    Vec2::new(2.0, thumb_h),
                ),
                1.0,
                with_alpha(palette.faint, menubar_scrollbar),
            );
        }

        // Footer.
        let settings_rect = Rect::from_min_size(
            Pos2::new(MENUBAR_PAD, height - MENUBAR_PAD - (13.0 * BODY_LINE + 14.0)),
            Vec2::new(96.0, 13.0 * BODY_LINE + 14.0),
        );
        let settings = ui.interact(settings_rect, Id::unique("menubar-settings"), Sense::click());
        let settings_color = widgets::paint_button(ui, settings_rect, &settings, widgets::ButtonKind::Quiet, palette);
        self.icons.paint(
            &ctx,
            &painter,
            "gear",
            Rect::from_min_size(
                Pos2::new(settings_rect.left() + 10.0, settings_rect.center().y - 8.0),
                Vec2::new(16.0, 16.0),
            ),
            palette.muted,
        );
        widgets::paint_galley_midline_centered(
            &painter,
            settings_rect.left() + 36.0,
            settings_rect.center().y,
            line(
                &ctx,
                t(language, "Settings", "设置"),
                FontId::new(13.0, fonts::regular()),
                settings_color,
            ),
        );
        let settings_clicked = settings.clicked();
        settings.on_hover_cursor(CursorIcon::PointingHand);
        if settings_clicked {
            self.pending_service = Some("settings");
        }

        // Share the composer's cached resolution (including unavailable profiles).
        let right = menubar_width - MENUBAR_PAD;
        let available = right - settings_rect.right() - 8.0;
        if self.cfg.show_menubar_provider && available >= 48.0 {
            self.model_chip = self.take_model_chip();
            if let Some((_, chip)) = &self.model_chip
                && let Some(connection) = self.connections.iter().find(|c| c.id == chip.provider)
            {
                let label = widgets::truncated_line(
                    &ctx,
                    &connection.label,
                    fonts::font_named(12.0, fonts::READING),
                    palette.muted,
                    available - 38.0,
                );
                let mut button = settings_rect;
                button.set_right(right);
                button.set_left(right - (label.size().x + 38.0).min(available));
                let response = ui
                    .interact(button, Id::unique("menubar-connection"), Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(&connection.label);
                widgets::paint_button(ui, button, &response, widgets::ButtonKind::Quiet, palette);
                let mark =
                    Rect::from_center_size(Pos2::new(button.left() + 16.0, button.center().y), Vec2::splat(20.0));
                settings::draw_connection_mark(
                    &mut self.icons,
                    ui,
                    mark,
                    connection.service.id,
                    &connection.label,
                    self.cfg.connections.get(&connection.id),
                    palette,
                );
                widgets::paint_galley_midline_centered(&painter, button.left() + 31.0, button.center().y, label);
                if response.clicked() {
                    self.pending_service = Some("models");
                }
            }
        }
    }

    fn nav_row(&mut self, ui: &mut Ui, rect: Rect, navigation: &Navigation) -> bool {
        let language = self.cfg.language;
        let keys = self.navigation_keys.get_or_insert_with(|| {
            let bindings = shortcuts::KeyBindings::from_config(&self.cfg.shortcuts);
            [shortcuts::ShortcutAction::New, shortcuts::ShortcutAction::Switcher]
                .map(|action| bindings.chord(action).label())
        });
        let (id, icon, label, shortcut) = match navigation {
            Navigation::New => (
                "menubar-new",
                "plus",
                t(language, "New Conversation", "新对话"),
                Some(keys[0].as_str()),
            ),
            Navigation::Search => (
                "menubar-search",
                "search",
                t(language, "Search", "搜索"),
                Some(keys[1].as_str()),
            ),
            Navigation::Activity => ("menubar-activity", "activity", t(language, "Activity", "活动"), None),
        };
        let emphasised = matches!(navigation, Navigation::New);
        let active = self.activity_open && matches!(navigation, Navigation::Activity);
        let palette = self.palette;
        let ctx = ui.ctx();
        let painter = ui.painter();
        let response = ui.interact(rect, Id::unique(id), Sense::click());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, response.enabled(), label));
        let color = widgets::paint_row(ui, rect, &response, active || emphasised, palette);
        let center_y = rect.center().y;
        let icon_right = self.icons.paint_leading(
            painter,
            icon,
            Rect::from_center_size(Pos2::new(rect.left() + NAV_ICON_X, center_y), Vec2::splat(16.0)),
            palette.muted,
        );
        // Align the body, not the foot of the sloping A. Allow that foot to
        // overhang the icon clearance, even when its rightmost pixel rounds up.
        let column = (rect.left() + NAV_LABEL_X).max(icon_right + 12.0);
        let label_x = if language == Language::English && matches!(navigation, Navigation::Activity) {
            column - 1.0
        } else {
            column
        };
        let family = if emphasised {
            fonts::named(fonts::SEMIBOLD)
        } else {
            fonts::regular()
        };
        // New has a permanent press plate, even when the pointer leaves it.
        let shortcut_ink = if emphasised { palette.muted } else { palette.faint };
        let shortcut_galley = shortcut
            .map(|key| line(ctx, key, FontId::new(11.0, fonts::named(fonts::MONO)), shortcut_ink))
            .filter(|key| rect.width() >= key.size().x + 110.0);
        let right = rect.right() - 10.0;
        let trailing = if let Some(galley) = shortcut_galley {
            let width = galley.size().x;
            widgets::paint_galley_ink_centered(painter, right - width, center_y, galley);
            width
        } else if matches!(navigation, Navigation::Activity) {
            paint_activity_counts(painter, rect, right, palette, overlays::activity_counts(self))
        } else {
            0.0
        };
        let reserved = if trailing > 0.0 { trailing + 8.0 } else { 0.0 };
        let label_galley = widgets::truncated_line(
            ctx,
            label,
            FontId::new(13.0, family),
            Color32::WHITE,
            (right - label_x - reserved).max(0.0),
        );
        painter.galley_with_override_text_color(
            widgets::label_body_top(&label_galley, label_x, center_y),
            label_galley,
            color,
        );
        let clicked = response.clicked();
        response.on_hover_cursor(CursorIcon::PointingHand);
        clicked
    }

    fn row_status(&self, id: &str) -> RowStatus {
        RowStatus {
            busy: self.workers.contains_key(id) || self.send_prep_for(id),
            unread: self.unread.contains(id),
            failed: self.failed_sessions.contains(id),
            draft: self.has_draft(id),
        }
    }

    fn refresh_badges(&self, active: &mut HashMap<String, RowStatus>) -> bool {
        let mut changed = false;
        active.retain(|id, previous| {
            let status = self.row_status(id);
            changed |= status != *previous;
            *previous = status;
            status != RowStatus::default()
        });
        let candidates = self
            .workers
            .keys()
            .chain(&self.unread)
            .chain(&self.failed_sessions)
            .chain(self.drafts.keys())
            .chain(self.draft_files.pending.keys())
            .map(String::as_str)
            .chain(self.send_preps.iter().map(|prep| prep.kind.key()))
            .chain(
                self.view_session
                    .as_deref()
                    .filter(|_| !self.composer.is_empty() || !self.composer_attachments.is_empty()),
            );
        for id in candidates {
            if !id.is_empty() && !Path::new(id).is_absolute() && !active.contains_key(id) {
                let status = self.row_status(id);
                if status != RowStatus::default() {
                    active.insert(id.to_owned(), status);
                    changed = true;
                }
            }
        }
        changed
    }

    pub(super) fn menubar_rows_snapshot(&mut self) -> MenubarRows {
        let mut rows = std::mem::take(&mut self.menubar_rows);
        let changed = self.refresh_badges(&mut rows.status);
        rows.prepare(&self.sessions, &self.cfg.projects, changed);
        rows.select(self.current_meta());
        rows
    }

    /// Keep a history page current without resetting it. A settled query replaces only its list
    /// (and only when the result set changed); live session metadata refreshes rows in place.
    fn refresh_menubar_history(&mut self, rows: &MenubarRows, ctx: &Context) {
        let navigating = self.menubar_history.has_pending();
        let Some(page) = self.menubar_history.current_mut() else {
            return;
        };
        let now = ctx.input(|input| input.time);
        let refreshed = page.source_generation != rows.generation;
        if !navigating && page.search_due(now) {
            let (matches, total) = menubar_history_matches(
                rows,
                page.kind,
                page.project.as_deref(),
                &page.normalized_query(),
                &self.ui_state,
            )
            .unwrap_or_default();
            page.settle_search(matches);
            page.total = total;
            page.source_generation = rows.generation;
        } else if refreshed {
            let (matches, total) = menubar_history_matches(
                rows,
                page.kind,
                page.project.as_deref(),
                &page.applied_query,
                &self.ui_state,
            )
            .unwrap_or_default();
            page.refresh_matches(rows.generation, matches, total);
        }
        if refreshed {
            let group = rows.history_sessions(page.kind, page.project.as_deref());
            page.selection.reconcile(
                page.matches[..page.visible_rows()]
                    .iter()
                    .map(|&i| rows.history_key(group, i)),
            );
        }
        if let Some(wait) = page.search_wait(now) {
            ctx.request_repaint_after(wait);
        }
    }

    /// The header, list and appended batch animate independently.
    pub(super) fn draw_menubar_history(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        area: Rect,
        content_x: f32,
        content_w: f32,
    ) {
        let (menubar_width, sessions_top, sessions_bottom) = (area.width(), area.top(), area.bottom());
        let palette = self.palette;
        let language = self.cfg.language;
        let layer = ui.layer_id();
        let now = ctx.input(|input| input.time);
        let list_top = sessions_top + MENUBAR_HISTORY_HEADER_HEIGHT;
        let list_rect = Rect::from_min_max(Pos2::new(0.0, list_top), Pos2::new(menubar_width, sessions_bottom));

        let rows = self.menubar_rows_snapshot();
        self.refresh_menubar_history(&rows, ctx);
        let Some(page) = self.menubar_history.current_mut() else {
            self.menubar_rows = rows;
            return;
        };
        let serial = page.serial;
        if ui
            .interact(area, Id::unique(("history-background", serial)), Sense::CLICK)
            .clicked()
        {
            page.selection.clear();
        }
        let selected = page.selection.ids.len();
        let kind = page.kind;
        let project = page.project.clone();
        let mut query = std::mem::take(&mut page.query);
        let filtered = !page.applied_query.is_empty();
        let total = page.total;
        let revision = page.list_revision;
        let header_sign = page.header_sign;
        let list_sign = page.list_sign;
        let more_previous = page.more_previous;
        let deferred_focus = page.focus_after_scroll.take();
        let wall_clock = now_unix();
        let loaded = page.visible_rows();
        let group = rows.history_sessions(kind, project.as_deref());
        let row_height = if let Some(group) = group {
            page.prepare_periods(wall_clock, |index| group[index].updated);
            menubar_session_height(self.cfg.density)
        } else {
            30.0
        };
        page.measure_scroll(row_height, list_rect.height());
        let scroll = page.scroll;
        // Keyboard navigation needs neighbours just outside the clip. Ordinary
        // scrolling only resolves the rows that can intersect this viewport.
        let keyboard = ctx.input(|input| {
            [egui::Key::Escape, egui::Key::ArrowUp, egui::Key::ArrowDown]
                .iter()
                .any(|&k| input.key_pressed(k))
        });
        let window = if keyboard {
            0..loaded
        } else {
            page.paint_range(row_height, list_rect.height())
        };
        let start = window.start;
        let mut y = list_top - scroll + page.top(start, row_height);
        let mut last_period = start.checked_sub(1).map(|at| page.period(at));
        let visible = &page.matches[window];
        let mut items = Vec::with_capacity(visible.len());
        if kind == PageKind::Projects {
            for &index in visible {
                items.push(HistoryListRow::Project {
                    project: &rows.projects[index],
                    here: page
                        .selection
                        .highlighted(&rows.projects[index].path, rows.selected_project == Some(index)),
                    count: rows.project_rows[index].len(),
                });
            }
        } else if let Some(group) = group {
            for (offset, &index) in visible.iter().enumerate() {
                let row = &group[index];
                items.push(HistoryListRow::Session {
                    row,
                    current: page
                        .selection
                        .highlighted(&row.id, rows.selected.as_deref() == Some(&row.id)),
                    period: page.period(start + offset),
                });
            }
        }

        let title = match kind {
            PageKind::Conversations => t(language, "Conversations", "对话").to_owned(),
            PageKind::Projects => t(language, "All projects", "全部项目").to_owned(),
            PageKind::Sessions => project
                .as_deref()
                .and_then(|path| rows.projects.iter().find(|project| project.path == path))
                .map(|project| self.ui_state.project_label(project).to_owned())
                .or_else(|| project.clone())
                .unwrap_or_default(),
        };
        let count_text = if selected != 0 {
            match language {
                Language::Chinese => format!("已选 {selected}"),
                Language::English => format!("{selected} selected"),
            }
        } else {
            match kind {
                PageKind::Sessions => match language {
                    Language::English => format!("{total} {}", if total == 1 { "session" } else { "sessions" }),
                    Language::Chinese => format!("{total} 个对话"),
                },
                PageKind::Conversations | PageKind::Projects => total.to_string(),
            }
        };
        let placeholder = match kind {
            PageKind::Conversations => t(language, "Search conversations", "搜索对话"),
            PageKind::Sessions => t(language, "Search sessions", "搜索对话"),
            PageKind::Projects => t(language, "Search projects", "搜索项目"),
        };
        let empty_text = menubar_history_empty_label(language, kind, filtered);
        let back_tip = t(language, "Back to previous list", "返回上一级");
        let back_id = menubar_history::history_back_id(serial);
        let search_id = menubar_history::history_search_id(serial);

        if self.menu.is_none() && !self.any_modal() {
            if let Some(id) = deferred_focus {
                ctx.memory_mut(|memory| memory.request_focus(id));
            }
            let focus_inside = ctx.memory(|memory| {
                let Some(focused) = memory.focused() else {
                    return true;
                };
                focused == back_id
                    || focused == search_id
                    || items.iter().any(|item| {
                        focused
                            == match item {
                                HistoryListRow::Project { project, .. } => menubar_project_head_id(&project.path),
                                HistoryListRow::Session { row, .. } => menubar_session_row_id(&row.id),
                            }
                    })
            });
            if (focus_inside || selected > 0)
                && ctx.input_mut(|input| consume_key_exact(input, egui::Modifiers::NONE, egui::Key::Escape))
            {
                if selected > 0 {
                    self.menubar_history.current_mut().unwrap().selection.clear();
                } else {
                    self.menubar_history.request_pop(true);
                }
                ctx.request_repaint();
            }
        }

        let header_rect = Rect::from_min_size(
            Pos2::new(0.0, sessions_top),
            Vec2::new(menubar_width, MENUBAR_HISTORY_HEADER_HEIGHT),
        );
        let header_start = motion::mark(ctx, layer);
        let header_entrance = motion::Entrance::swift(menubar_history::history_header_entrance_id(serial));
        let header_opacity = header_entrance.opacity(ctx);
        let mut back_source = None;
        let mut search_changed = false;
        let mut open_first_search = false;
        ui.scope_builder(UiBuilder::new().max_rect(header_rect), |ui| {
            ui.multiply_opacity(header_opacity);
            let painter = ui.painter();
            painter.rect_filled(header_rect, 0.0, palette.side);

            let back = Rect::from_min_size(
                Pos2::new(content_x, sessions_top),
                Vec2::new(content_w, MENUBAR_HISTORY_BACK_HEIGHT),
            );
            let response = ui.interact(back, back_id, Sense::click());
            let _ = widgets::paint_row(ui, back, &response, false, palette);
            let nudge = motion::hover(ctx, response.id.with("chevron"), response.hovered());
            let axis = back.center().y;
            self.icons.paint_optical(
                ctx,
                painter,
                "back",
                Rect::from_center_size(Pos2::new(back.left() + 12.0 - 2.0 * nudge, axis), Vec2::splat(17.0)),
                palette.soft,
            );
            let count = line(ctx, &count_text, FontId::new(12.0, fonts::regular()), palette.muted);
            let count_width = count.size().x;
            let title_x = back.left() + 30.0;
            let title_width = (back.right() - 8.0 - count_width - 10.0 - title_x).max(20.0);
            let title = widgets::truncated_line(
                ctx,
                &title,
                FontId::new(14.0, fonts::named(fonts::SEMIBOLD)),
                palette.ink,
                title_width,
            );
            // Align both faces to the SVG's path centre. CJK fallback strokes belong
            // to the body; Latin descenders hang below it.
            for (x, label) in [(title_x, title), (back.right() - 8.0 - count_width, count)] {
                painter.galley(widgets::label_body_top(&label, x, axis), label, Color32::PLACEHOLDER);
            }
            back_source = NavSource::clicked(&response);
            response
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(back_tip);

            let field = Rect::from_min_size(
                Pos2::new(
                    content_x + 3.0,
                    sessions_top + MENUBAR_HISTORY_BACK_HEIGHT + MENUBAR_HISTORY_BACK_GAP,
                ),
                Vec2::new(content_w - 6.0, widgets::SEARCH_HEIGHT),
            );
            let focused = ctx.memory(|memory| memory.has_focus(search_id));
            if focused {
                open_first_search =
                    ctx.input_mut(|input| consume_key_exact(input, egui::Modifiers::NONE, egui::Key::Enter));
            }
            let edit = widgets::search_edit(&mut query, search_id, placeholder, palette, widgets::SEARCH_INSET);
            search_changed = widgets::place_search(ui, &mut self.icons, field, edit, palette).changed();
        });
        let header_end = motion::mark(ctx, layer);
        if let Some(source) = back_source
            && self.menubar_history.request_pop(source.transfer_focus)
        {
            ctx.request_repaint();
        }

        let mut actions = MenubarActions::default();
        if open_first_search && !self.menubar_history.has_pending() {
            // Enter can beat the debounce (including paste + Enter in one input batch).
            // Never open the first row left on-screen by the previous query.
            actions = first_history_match(&rows, kind, project.as_deref(), &query, &self.ui_state);
        }
        if let Some(page) = self.menubar_history.current_mut() {
            page.query = query;
            if search_changed {
                page.note_search_edit(now);
                if page.pending_search_at.is_some() {
                    ctx.request_repaint_after(Duration::from_secs_f32(motion::SEARCH_TYPING_SECONDS));
                }
            }
        }

        let list_start = motion::mark(ctx, layer);
        let list_entrance = motion::Entrance::swift(menubar_history::history_list_entrance_id(serial, revision));
        let list_opacity = list_entrance.opacity(ctx);
        let batch = more_previous.filter(|previous| *previous < loaded).map(|previous| {
            (
                motion::Entrance::swift(menubar_history::history_more_entrance_id(serial, revision, previous)),
                previous,
            )
        });
        let batch_previous = batch.map(|(_, previous)| previous);
        let mut batch_complete = batch.is_none();
        let mut batch_start = None;
        // A keyboard step needs the logical neighbour (possibly just outside the clip).
        // Do not build a second list of ids or hit rectangles on ordinary paint frames.
        let mut navigation = (self.menu.is_none()
            && !self.any_modal()
            && ctx.input(|input| input.key_pressed(egui::Key::ArrowUp) || input.key_pressed(egui::Key::ArrowDown)))
        .then(|| vec![(search_id, header_rect)]);
        ui.scope_builder(UiBuilder::new().max_rect(list_rect), |list_ui| {
            list_ui.multiply_opacity(list_opacity);
            let old_clip = list_ui.clip_rect();
            list_ui.set_clip_rect(list_rect.intersect(old_clip));
            let list_painter = list_ui.painter().clone();
            let stable_end = batch_previous.map_or(items.len(), |at| at.saturating_sub(start).min(items.len()));
            self.draw_history_rows(
                &mut MenubarCanvas {
                    ui: list_ui,
                    ctx,
                    painter: &list_painter,
                    x: content_x,
                    width: content_w,
                    now: wall_clock,
                },
                &items[..stable_end],
                &mut y,
                &mut last_period,
                &mut navigation,
                &mut actions,
            );
            if let Some((entrance, _)) = batch {
                let opacity = entrance.opacity(ctx);
                batch_start = Some(motion::mark(ctx, layer));
                list_ui.scope_builder(UiBuilder::new().max_rect(list_rect), |batch_ui| {
                    batch_ui.multiply_opacity(opacity);
                    let old_clip = batch_ui.clip_rect();
                    batch_ui.set_clip_rect(list_rect.intersect(old_clip));
                    let batch_painter = batch_ui.painter().clone();
                    self.draw_history_rows(
                        &mut MenubarCanvas {
                            ui: batch_ui,
                            ctx,
                            painter: &batch_painter,
                            x: content_x,
                            width: content_w,
                            now: wall_clock,
                        },
                        &items[stable_end..],
                        &mut y,
                        &mut last_period,
                        &mut navigation,
                        &mut actions,
                    );
                });
                batch_complete = opacity >= 1.0;
            }
            if loaded == 0 {
                let empty = layout_text(
                    ctx,
                    empty_text,
                    FontId::new(12.0, fonts::regular()),
                    palette.faint,
                    f32::INFINITY,
                    Some(12.0 * BODY_LINE),
                );
                paint_galley(
                    &list_painter,
                    Pos2::new(content_x + LIST_LABEL_X, (list_top - scroll) + 8.0),
                    empty,
                );
            }
        });
        let list_end = motion::mark(ctx, layer);

        let mut load_more = false;
        let navigation_pending = self.menubar_history.has_pending();
        if let Some(page) = self.menubar_history.current_mut() {
            if batch_complete && page.more_previous.is_some() && page.more_previous == batch_previous {
                page.more_previous = None;
            }
            if page.pending_search_at.is_none()
                && !navigation_pending
                && page.more_previous.is_none()
                && page.has_more()
                && page.scroll_max - page.scroll < menubar_history::HISTORY_LOAD_MORE_PX
                && actions.browse.is_none()
                && page.load_more().is_some()
            {
                load_more = true;
            }
        }
        if load_more {
            ctx.request_repaint();
        }

        if let Some(order) = navigation
            && !self.menubar_history.has_pending()
        {
            let focused = ctx.memory(|memory| memory.focused());
            if let Some(index) = order.iter().position(|(id, _)| Some(*id) == focused) {
                let (down, up) = ctx.input_mut(|input| {
                    (
                        consume_key_exact(input, egui::Modifiers::NONE, egui::Key::ArrowDown),
                        consume_key_exact(input, egui::Modifiers::NONE, egui::Key::ArrowUp),
                    )
                });
                let next = if down {
                    order.get(index + 1).copied()
                } else if up {
                    index.checked_sub(1).and_then(|previous| order.get(previous).copied())
                } else {
                    None
                };
                if down || up {
                    ctx.memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
                }
                if let Some((next, row)) = next {
                    if next != search_id
                        && let Some(page) = self.menubar_history.current_mut()
                    {
                        page.reveal_row(list_rect, row, next);
                    }
                    ctx.memory_mut(|memory| memory.request_focus(next));
                    ctx.request_repaint();
                }
            }
        }

        if let Some(page) = self.menubar_history.current_mut() {
            let keys = &page.matches[..page.visible_rows()];
            let key = |&index: &usize| rows.history_key(group, index);
            let clicked = actions
                .open
                .as_deref()
                .or_else(|| actions.browse.as_ref()?.1.as_deref());
            if let Some(id) = clicked {
                let current = if kind == PageKind::Projects {
                    rows.selected_project.map(|i| rows.projects[i].path.as_str())
                } else {
                    rows.selected.as_deref()
                };
                if page
                    .selection
                    .select(id, actions.modifiers, keys.iter().map(key), current)
                {
                    actions.open = None;
                    actions.browse = None;
                }
                ctx.request_repaint();
            }
            let menu = actions
                .session_menu
                .as_ref()
                .map(|(id, pos)| (id.as_str(), *pos))
                .or_else(|| {
                    actions
                        .project_menu
                        .as_ref()
                        .map(|(project, pos)| (project.path.as_str(), *pos))
                });
            if let Some((id, anchor)) = menu {
                if !page.selection.ids.contains(id) {
                    page.selection.clear();
                } else if page.selection.ids.len() > 1 {
                    let mut ids = Vec::new();
                    for &i in keys.iter().filter(|i| page.selection.ids.contains(key(i))) {
                        match group {
                            Some(sessions) => ids.push(sessions[i].id.clone()),
                            None => ids.extend(rows.project_rows[i].iter().map(|row| row.id.clone())),
                        }
                    }
                    actions.session_menu = None;
                    actions.project_menu = None;
                    if ids.is_empty() {
                        self.notice_l("No conversations in these projects.", "所选项目中没有对话。");
                    } else {
                        self.open_selection_menu(ids, anchor);
                    }
                }
            }
        }
        self.menubar_rows = rows;
        if let Some((kind, project, source)) = actions.browse {
            if self.menubar_history.request_push(kind, project, source, 0.0) {
                ctx.request_repaint();
            }
        } else {
            if let Some(id) = actions.open {
                self.open_session(&id);
            }
            if let Some((id, anchor)) = actions.session_menu {
                self.open_session_menu(&id, anchor);
            }
            if let Some((project, anchor)) = actions.project_menu {
                self.open_project_menu(&project, anchor);
            }
            if let Some(path) = actions.new_in_project {
                self.new_conversation_in_project(path);
            }
        }

        let exit_offset = self.menubar_history.exit_offset();
        motion::remember_slide_in(
            ctx,
            menubar_slide_group(),
            menubar_history::history_header_slide_id(serial),
            layer,
            header_start..header_end,
            exit_offset,
            motion::SLIDE_SECONDS,
        );
        // Keyed by revision, so a replaced list's old snapshot is untouched and replays as the
        // exit ghost; the incoming list starts a fresh key. Growing pages keep the same key.
        motion::remember_slide_in(
            ctx,
            menubar_slide_group(),
            menubar_history::history_list_slide_id(serial, revision),
            layer,
            list_start..list_end,
            exit_offset,
            motion::SLIDE_SECONDS,
        );
        header_entrance.settle(
            ctx,
            layer,
            header_start,
            Vec2::new(0.0, header_sign * motion::RISE_FROM),
        );
        list_entrance.settle(ctx, layer, list_start, Vec2::new(0.0, list_sign * motion::RISE_FROM));
        if let (Some((entrance, _)), Some(start)) = (batch, batch_start) {
            entrance.settle(ctx, layer, start, Vec2::new(0.0, motion::RISE_FROM));
        }
    }

    /// Paint a contiguous range of a history list. Period headings are content, not a fixed
    /// overlay; the caller can split this at an appended batch without resetting the period.
    fn draw_history_rows(
        &mut self,
        canvas: &mut MenubarCanvas<'_>,
        items: &[HistoryListRow<'_>],
        y: &mut f32,
        last_period: &mut Option<menubar_history::HistoryPeriod>,
        navigation: &mut Option<Vec<(Id, Rect)>>,
        actions: &mut MenubarActions,
    ) {
        let palette = self.palette;
        let language = self.cfg.language;
        let row_height = menubar_session_height(self.cfg.density);
        let (x, width) = (canvas.x, canvas.width);
        for item in items {
            match item {
                HistoryListRow::Session { row, current, period } => {
                    let period = *period;
                    if *last_period != Some(period) {
                        paint_history_period(canvas, y, menubar_history_period_label(language, period), palette);
                        *last_period = Some(period);
                    }
                    let row_rect = Rect::from_min_size(
                        Pos2::new(x + LIST_INSET, *y),
                        Vec2::new((width - 2.0 * LIST_INSET).max(20.0), row_height),
                    );
                    if let Some(order) = navigation {
                        order.push((menubar_session_row_id(&row.id), row_rect));
                    }
                    match self.side_session_row(canvas, *y, row, *current) {
                        SessionRowAction::Open(modifiers) => {
                            actions.open = Some(row.id.clone());
                            actions.modifiers = modifiers;
                        }
                        SessionRowAction::Menu(anchor) => actions.session_menu = Some((row.id.clone(), anchor)),
                        SessionRowAction::None => {}
                    }
                    *y += row_height;
                }
                HistoryListRow::Project { project, here, count } => {
                    if last_period.is_none() {
                        paint_history_period(canvas, y, t(language, "Recently active", "最近活跃"), palette);
                        // Projects have one heading, so any marker after it is enough.
                        *last_period = Some(menubar_history::HistoryPeriod::Today);
                    }
                    let row_rect = Rect::from_min_size(Pos2::new(x, *y), Vec2::new(width, 30.0));
                    if let Some(order) = navigation {
                        order.push((menubar_project_head_id(&project.path), row_rect));
                    }
                    match self.project_head(
                        canvas.ui,
                        canvas.painter,
                        row_rect,
                        project,
                        *here,
                        ProjectHead::Browse(*count),
                    ) {
                        ProjectHeadAction::Browse(source, modifiers) => {
                            actions.modifiers = modifiers;
                            actions.browse = Some((PageKind::Sessions, Some(project.path.clone()), source));
                        }
                        ProjectHeadAction::NewConversation => actions.new_in_project = Some(project.path.clone()),
                        ProjectHeadAction::Menu(anchor) => actions.project_menu = Some(((*project).clone(), anchor)),
                        ProjectHeadAction::Toggle | ProjectHeadAction::None => {}
                    }
                    *y += 30.0;
                }
            }
        }
    }

    fn refresh_menubar_filter(&mut self, ctx: &Context) {
        let query = self.menubar_filter.trim();
        let edited = !query.eq_ignore_ascii_case(&self.menubar_filter_last_query);
        if edited || self.menubar_filter_project_source != self.cfg.projects {
            if edited {
                query.clone_into(&mut self.menubar_filter_last_query);
                self.menubar_filter_scroll = 0.0;
                self.menubar_filter_scroll_max = 0.0;
            }
            self.menubar_filter_project_source.clone_from(&self.cfg.projects);
            if query.is_empty() {
                self.menubar_filter_search.invalidate();
            }
            // Search live metadata immediately; wait for the worker for archived rows and file contents.
            self.menubar_filter_rows = filter_menubar_sessions(
                &self.sessions,
                &self.cfg.projects,
                &[],
                query,
                &self.ui_state,
                self.cfg.language,
            );
            self.menubar_filter_projects.clear();
        }
        if query.is_empty() {
            return;
        }
        if self
            .menubar_filter_search
            .update(ctx, &self.store, query, &self.cfg.projects)
            && let Some(result) = &self.menubar_filter_search.result
        {
            self.menubar_filter_rows = filter_menubar_sessions(
                &result.sessions,
                &self.cfg.projects,
                &result.hits,
                query,
                &self.ui_state,
                self.cfg.language,
            );
            self.menubar_filter_projects = filtered_menubar_projects(&result.projects, query, &self.ui_state);
        }
    }

    pub(super) fn draw_menubar_filter(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        painter: &egui::Painter,
        x: f32,
        top: f32,
        width: f32,
    ) {
        let palette = self.palette;
        let language = self.cfg.language;
        let rect = Rect::from_min_size(Pos2::new(x, top), Vec2::new(width, widgets::SEARCH_HEIGHT));
        let id = Id::unique("menubar-session-filter");
        if self.menubar_filter_focus {
            ctx.memory_mut(|memory| memory.request_focus(id));
            self.menubar_filter_focus = false;
        }
        let arrival = motion::Entrance::swift(Id::unique("menubar-filter-field"));
        let opacity = arrival.opacity(ctx);
        let layer = ui.layer_id();
        let mark = motion::mark(ctx, layer);
        let mut field = painter.clone();
        field.set_opacity(opacity);
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(rect));
        child.multiply_opacity(opacity);
        let edit = widgets::search_edit(
            &mut self.menubar_filter,
            id,
            t(language, "Filter sessions", "筛选对话"),
            palette,
            egui::Margin::symmetric(29, 0),
        )
        .event_filter(widgets::escape_owning_filter());
        widgets::place_search(&mut child, &mut self.icons, rect, edit, palette);
        let close_rect = Rect::from_center_size(Pos2::new(rect.right() - 14.0, rect.center().y), Vec2::splat(22.0));
        let close = child
            .interact(close_rect, Id::unique("menubar-session-filter-close"), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        let close_color = widgets::paint_button(&child, close_rect, &close, widgets::ButtonKind::Quiet, palette);
        self.icons
            .paint(ctx, &field, "close", centered_square(close_rect, 12.0), close_color);
        arrival.settle(ctx, layer, mark, Vec2::new(0.0, motion::RISE_FROM));
        let end = motion::mark(ctx, layer);
        motion::remember_slide_in(
            ctx,
            menubar_slide_group(),
            Id::unique("menubar-filter-field-slide"),
            layer,
            mark..end,
            Vec2::new(0.0, -motion::RISE_FROM),
            motion::SLIDE_SECONDS,
        );
        if close.clicked() {
            self.close_menubar_filter();
            self.focus_composer = !self.nav_open;
        }
    }

    fn draw_menubar_filter_results(&mut self, canvas: &mut MenubarCanvas, y: &mut f32, submit: bool) {
        let (ui, ctx, painter) = (&mut *canvas.ui, canvas.ctx, canvas.painter);
        let (x, width) = (canvas.x, canvas.width);
        let palette = self.palette;
        let language = self.cfg.language;
        let projects = &self.menubar_filter_projects;
        let rows = &self.menubar_filter_rows;
        let mut opened: Option<(String, bool)> = None;
        let mut new_in_project: Option<String> = None;
        if submit {
            if let Some(project) = projects.first() {
                new_in_project = Some(project.path.clone());
            } else if let Some(session) = rows.first() {
                opened = Some((session.id.clone(), session.archived));
            }
        }

        // Rows outside the clip contribute height but never accept input.
        let clip = ui.clip_rect();
        for project in projects {
            let row = Rect::from_min_size(Pos2::new(x, *y), Vec2::new(width, 30.0));
            *y += 30.0;
            if row.bottom() <= clip.top() || row.top() >= clip.bottom() {
                continue;
            }
            let response = ui.interact(
                row,
                Id::unique(("menubar-filter-project", project.path.as_str())),
                Sense::click(),
            );
            let row_color = widgets::paint_row(ui, row, &response, false, palette);
            self.icons.paint(
                ctx,
                painter,
                "folder",
                Rect::from_center_size(Pos2::new(row.left() + ROW_MARK_X, row.center().y), Vec2::splat(15.0)),
                palette.muted,
            );
            let name = widgets::truncated_line(
                ctx,
                self.ui_state.project_label(project),
                FontId::new(13.0, fonts::named(fonts::SEMIBOLD)),
                Color32::WHITE,
                (width - 34.0).max(20.0),
            );
            painter.galley_with_override_text_color(
                widgets::text_band_centered_top(&name, row.left() + ROW_LABEL_X, row.center().y),
                name,
                row_color,
            );
            if response.clicked() {
                new_in_project = Some(project.path.clone());
            }
            response.on_hover_cursor(CursorIcon::PointingHand);
        }
        if !projects.is_empty() {
            *y += 6.0;
        }

        for session in rows {
            const ROW_HEIGHT: f32 = 46.0;
            let row = Rect::from_min_size(Pos2::new(x, *y), Vec2::new(width, ROW_HEIGHT));
            *y += ROW_HEIGHT;
            if row.bottom() <= clip.top() || row.top() >= clip.bottom() {
                continue;
            }
            let response = ui.interact(
                row,
                Id::unique(("menubar-filter-session", session.id.as_str())),
                Sense::click(),
            );
            let current = self.view_session.as_deref() == Some(session.id.as_str());
            let row_color = widgets::paint_row(ui, session_surface(row), &response, current, palette);
            let RowStatus {
                busy, unread, draft, ..
            } = self.row_status(&session.id);
            let mark = Pos2::new(row.left() + ROW_MARK_X, row.top() + 16.0);
            let mark_id = Id::unique(("menubar-filter-status", session.id.as_str()));
            let busy_t = motion::toggle(ctx, mark_id.with("busy"), busy);
            let unread_t = motion::toggle(ctx, mark_id.with("unread"), !busy && unread);
            let draft_t = motion::toggle(ctx, mark_id.with("draft"), !busy && !unread && draft);
            if busy_t > 0.01 {
                painter.circle_filled(mark, 4.5, palette.violet.gamma_multiply(busy_t));
            }
            if unread_t > 0.01 {
                painter.circle_filled(mark, 4.5, palette.ok.gamma_multiply(unread_t));
            }
            if draft_t > 0.01 {
                self.icons.paint(
                    ctx,
                    painter,
                    "pencil",
                    Rect::from_center_size(mark, Vec2::splat(12.0)),
                    palette.muted.gamma_multiply(draft_t),
                );
            }
            let family = if current || unread {
                fonts::named(fonts::SEMIBOLD)
            } else {
                fonts::regular()
            };
            let title = widgets::truncated_line(
                ctx,
                &session.title,
                FontId::new(13.5, family),
                Color32::WHITE,
                (width - 34.0).max(20.0),
            );
            painter.galley_with_override_text_color(
                widgets::text_band_centered_top(&title, row.left() + ROW_LABEL_X, mark.y),
                title,
                row_color,
            );
            let detail = widgets::truncated_line(
                ctx,
                &session.detail,
                FontId::new(11.5, fonts::regular()),
                palette.muted,
                (width - 32.0).max(20.0),
            );
            widgets::paint_galley_text_band_centered(painter, row.left() + ROW_LABEL_X, row.top() + 33.0, detail);
            if response.clicked() {
                opened = Some((session.id.clone(), session.archived));
            }
            response.on_hover_cursor(CursorIcon::PointingHand);
        }
        if projects.is_empty() && rows.is_empty() {
            let empty = line(
                ctx,
                if self.menubar_filter_search.error.is_some() {
                    t(language, "Search could not start.", "无法启动搜索。")
                } else if self.menubar_filter_search.pending() {
                    t(language, "Searching conversation history…", "正在搜索对话历史…")
                } else {
                    t(language, "No session matches.", "没有匹配的对话。")
                },
                FontId::new(12.0, fonts::regular()),
                palette.muted,
            );
            let at = Pos2::new(x + 10.0, *y + 6.0);
            if at.y < clip.bottom() && at.y + empty.size().y > clip.top() {
                painter.galley(at, empty, Color32::PLACEHOLDER);
            }
            *y += 28.0;
        }

        if let Some((id, archived)) = opened {
            if archived {
                if self.unarchive_session(ctx, id, true) {
                    self.close_menubar_filter();
                }
            } else {
                self.open_session(&id);
            }
        }
        if let Some(path) = new_in_project {
            self.new_conversation_in_project(path);
        }
    }

    pub(super) fn draw_menubar_sections(&mut self, canvas: &mut MenubarCanvas, y: &mut f32) {
        let (ui, ctx, painter) = (&mut *canvas.ui, canvas.ctx, canvas.painter);
        let (content_x, content_w) = (canvas.x, canvas.width);
        let palette = self.palette;
        let language = self.cfg.language;
        let mut rows = self.menubar_rows_snapshot();
        rows.prepare_compact(self.cfg.menubar_limits, &self.ui_state);
        let mut drag = menubar_order::Drag::begin(ctx, self.menubar_drag.take());
        let mut actions = MenubarActions::default();
        let projects = &rows.projects;
        let compact = &rows.compact;
        let loose = &rows.loose;
        let (conversations_busy, conversations_unread) = rows.loose_activity;
        let line_h = 12.0 * BODY_LINE;
        let row_height = menubar_session_height(self.cfg.density);
        let projects_more = projects.len() > compact.projects.len();
        let mut new_conversation = false;
        let mut add_project = false;
        let mut toggle_fold: Option<String> = None;

        if !compact.pinned.is_empty() {
            self.side_head(
                ui,
                painter,
                Rect::from_min_size(Pos2::new(content_x, *y), Vec2::new(content_w, 30.0)),
                t(language, "Pinned", "置顶"),
                None,
            );
            *y += 30.0;
            self.side_session_group(
                &mut MenubarCanvas {
                    ui,
                    ctx,
                    painter,
                    x: content_x,
                    width: content_w,
                    now: canvas.now,
                },
                *y,
                SessionGroup {
                    key: menubar_order::PINNED,
                    rows: &rows.pinned,
                    indices: &compact.pinned,
                },
                rows.selected.as_deref(),
                &mut drag,
                &mut actions,
            );
            *y += compact.pinned.len() as f32 * row_height;
            *y += MENUBAR_SECTION_GAP;
        }

        let head = Rect::from_min_size(Pos2::new(content_x, *y), Vec2::new(content_w, 30.0));
        let title = layout_text(
            ctx,
            t(language, "Conversations", "对话"),
            FontId::new(11.5, fonts::named(fonts::SEMIBOLD)),
            palette.faint,
            f32::INFINITY,
            Some(11.5 * BODY_LINE),
        );
        let title_width = title.size().x;
        let heading = Rect::from_min_size(head.min, Vec2::new((head.width() - 32.0).max(20.0), head.height()));
        let heading_response = ui
            .interact(heading, Id::unique(("side-head", "conversations")), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        widgets::disclosure_info(&heading_response, title.text(), !self.folded_conversations);
        let heading_color = widgets::paint_row(ui, heading, &heading_response, false, palette);
        paint_galley(
            painter,
            barehand_ui::widgets::text_band_centered_top(&title, head.left() + 8.0, head.center().y),
            title,
        );
        let dot_id = Id::unique("conversations-activity-dot");
        let dot_present = motion::toggle(
            ctx,
            dot_id.with("present"),
            self.folded_conversations && (conversations_busy > 0 || conversations_unread > 0),
        );
        let dot_busy = motion::toggle(ctx, dot_id.with("busy"), conversations_busy > 0);
        if dot_present > 0.01 {
            let dot = Pos2::new(head.left() + 8.0 + title_width + 9.0, head.center().y);
            painter.circle_filled(
                dot,
                4.5,
                palette
                    .ok
                    .lerp_to_gamma(palette.violet, dot_busy)
                    .gamma_multiply(dot_present),
            );
            let dot_response = ui.interact(
                Rect::from_center_size(dot, Vec2::splat(14.0)),
                Id::unique(("conversations-activity", "dot")),
                Sense::hover(),
            );
            let tip = if conversations_busy > 0 {
                match language {
                    Language::Chinese => {
                        format!("{conversations_busy} 个会话正在运行")
                    }
                    Language::English => {
                        format!(
                            "{conversations_busy} conversation{} working",
                            if conversations_busy == 1 { "" } else { "s" }
                        )
                    }
                }
            } else {
                match language {
                    Language::Chinese => {
                        format!("{conversations_unread} 个会话已完成，尚未查看")
                    }
                    Language::English => {
                        format!(
                            "{conversations_unread} conversation{} finished since you last looked",
                            if conversations_unread == 1 { "" } else { "s" }
                        )
                    }
                }
            };
            dot_response.on_hover_text(tip);
        }
        widgets::disclosure(
            ui,
            painter,
            heading_response.id.with("fold"),
            Pos2::new(head.right() - 42.0, head.center().y),
            !self.folded_conversations,
            heading_color,
        );
        if self.side_add(
            ui,
            painter,
            head,
            "conversations",
            t(language, "New Conversation", "新对话"),
        ) {
            new_conversation = true;
        }
        if heading_response.clicked() {
            self.folded_conversations = !self.folded_conversations;
            self.ui_state.folded_conversations = self.folded_conversations;
            self.save_ui_state();
        }
        *y += 30.0;
        let conversations_start = *y;
        let loose_visible = &compact.loose;
        let loose_more = loose.len() > loose_visible.len();
        let conversations_height = if loose.is_empty() {
            3.0 + line_h + 4.0
        } else {
            loose_visible.len() as f32 * row_height + if loose_more { MENUBAR_VIEW_ALL_HEIGHT } else { 0.0 }
        };
        let conversations_progress = motion::fraction(
            ctx,
            Id::unique("menubar-conversations-open"),
            if self.folded_conversations { 0.0 } else { 1.0 },
        );
        let conversations_visible = conversations_height * conversations_progress;
        if conversations_visible > 0.0 {
            let old_clip = ui.clip_rect();
            let body_clip = Rect::from_min_max(
                Pos2::new(content_x, conversations_start),
                Pos2::new(content_x + content_w, conversations_start + conversations_visible),
            )
            .intersect(old_clip);
            ui.set_clip_rect(body_clip);
            let body_painter = painter.with_clip_rect(body_clip);
            if loose.is_empty() {
                paint_galley(
                    &body_painter,
                    Pos2::new(content_x + LIST_LABEL_X, conversations_start + 3.0),
                    layout_text(
                        ctx,
                        t(language, "No conversations yet", "还没有对话"),
                        FontId::new(12.0, fonts::regular()),
                        palette.faint,
                        f32::INFINITY,
                        Some(line_h),
                    ),
                );
            } else {
                self.side_session_group(
                    &mut MenubarCanvas {
                        ui,
                        ctx,
                        painter: &body_painter,
                        x: content_x,
                        width: content_w,
                        now: canvas.now,
                    },
                    conversations_start,
                    SessionGroup {
                        key: menubar_order::LOOSE,
                        rows: &rows.loose,
                        indices: loose_visible,
                    },
                    rows.selected.as_deref(),
                    &mut drag,
                    &mut actions,
                );
                let row_y = conversations_start + loose_visible.len() as f32 * row_height;
                if loose_more
                    && let Some(source) = self.side_view_all_row(
                        ui,
                        &body_painter,
                        Rect::from_min_size(
                            Pos2::new(content_x, row_y),
                            Vec2::new(content_w, MENUBAR_VIEW_ALL_HEIGHT),
                        ),
                        PageKind::Conversations,
                        None,
                    )
                {
                    actions.browse = Some((PageKind::Conversations, None, source));
                }
            }
            ui.set_clip_rect(old_clip);
        }
        *y = conversations_start + conversations_visible + MENUBAR_SECTION_GAP;

        if self.side_head(
            ui,
            painter,
            Rect::from_min_size(Pos2::new(content_x, *y), Vec2::new(content_w, 30.0)),
            t(language, "Projects", "项目"),
            Some(("projects", t(language, "Add project", "添加项目"))),
        ) {
            add_project = true;
        }
        *y += 30.0;
        if projects.is_empty() {
            let line_h = 12.0 * BODY_LINE;
            paint_galley(
                painter,
                Pos2::new(content_x + LIST_LABEL_X, *y + 3.0),
                layout_text(
                    ctx,
                    t(language, "No projects yet", "还没有项目"),
                    FontId::new(12.0, fonts::regular()),
                    palette.faint,
                    f32::INFINITY,
                    Some(line_h),
                ),
            );
            *y += 3.0 + line_h + 4.0;
        }
        // Measure each expanded group once, including its animated clip and View all row.
        let project_top = *y;
        let mut bounds = [(0.0, 0.0); barehand_core::config::MENUBAR_LIMIT_MAX as usize];
        for (slot, &index) in compact.projects.iter().enumerate() {
            let path = &projects[index].path;
            let len = rows.project_rows[index].len();
            let count = compact.sessions[slot].len();
            let height = if len == 0 {
                3.0 + line_h + 4.0
            } else {
                count as f32 * row_height + if len > count { MENUBAR_VIEW_ALL_HEIGHT } else { 0.0 }
            };
            let progress = motion::fraction(
                ctx,
                Id::unique(("menubar-project-open", path.as_str())),
                if self.folded_projects.contains(path) { 0.0 } else { 1.0 },
            );
            let visible = height * progress;
            bounds[slot] = (*y, visible);
            *y += 30.0 + visible + 6.0;
        }
        let placement = menubar_order::Placement::new(
            ctx,
            &mut drag,
            project_top,
            content_x..=content_x + content_w,
            compact
                .projects
                .iter()
                .enumerate()
                .map(|(slot, &i)| (menubar_project_head_id(&projects[i].path), 36.0 + bounds[slot].1)),
        );
        for (slot, dy, lifted) in placement.rows(compact.projects.len()) {
            let index = compact.projects[slot];
            let (base, visible) = bounds[slot];
            let top = base + dy;
            let project = &projects[index];
            let group = &rows.project_rows[index];
            let open_project = !self.folded_projects.contains(&project.path);
            let here = rows.selected_project == Some(index);
            let visible_sessions = &compact.sessions[slot];
            let sessions_more = group.len() > visible_sessions.len();
            let head = Rect::from_min_size(Pos2::new(content_x, top), Vec2::new(content_w, 30.0));
            if lifted {
                let block = Rect::from_min_max(head.min, head.max + Vec2::new(0.0, visible));
                card(painter, block, ROW_RADIUS, palette.raised, palette.edge);
            }
            match self.project_head(
                ui,
                painter,
                head,
                project,
                here,
                ProjectHead::Compact { open: open_project },
            ) {
                ProjectHeadAction::Toggle => toggle_fold = Some(project.path.clone()),
                ProjectHeadAction::NewConversation => actions.new_in_project = Some(project.path.clone()),
                ProjectHeadAction::Menu(anchor) => actions.project_menu = Some((project.clone(), anchor)),
                ProjectHeadAction::Browse(..) => {}
                ProjectHeadAction::None => {}
            }
            let content_start = top + 30.0;
            if visible > 0.0 {
                let old_clip = ui.clip_rect();
                let body_clip = Rect::from_min_max(
                    Pos2::new(content_x, content_start),
                    Pos2::new(content_x + content_w, content_start + visible),
                )
                .intersect(old_clip);
                ui.set_clip_rect(body_clip);
                let body_painter = painter.with_clip_rect(body_clip);
                if group.is_empty() {
                    paint_galley(
                        &body_painter,
                        Pos2::new(content_x + LIST_LABEL_X, content_start + 3.0),
                        layout_text(
                            ctx,
                            t(language, "No sessions yet", "还没有对话"),
                            FontId::new(12.0, fonts::regular()),
                            palette.faint,
                            f32::INFINITY,
                            Some(line_h),
                        ),
                    );
                } else {
                    self.side_session_group(
                        &mut MenubarCanvas {
                            ui,
                            ctx,
                            painter: &body_painter,
                            x: content_x,
                            width: content_w,
                            now: canvas.now,
                        },
                        content_start,
                        SessionGroup {
                            key: &project.path,
                            rows: &rows.project_rows[index],
                            indices: visible_sessions,
                        },
                        rows.selected.as_deref(),
                        &mut drag,
                        &mut actions,
                    );
                    let row_y = content_start + visible_sessions.len() as f32 * row_height;
                    if sessions_more
                        && let Some(source) = self.side_view_all_row(
                            ui,
                            &body_painter,
                            Rect::from_min_size(
                                Pos2::new(content_x, row_y),
                                Vec2::new(content_w, MENUBAR_VIEW_ALL_HEIGHT),
                            ),
                            PageKind::Sessions,
                            Some(project.path.as_str()),
                        )
                    {
                        actions.browse = Some((PageKind::Sessions, Some(project.path.clone()), source));
                    }
                }
                ui.set_clip_rect(old_clip);
            }
        }
        if let Some((from, to)) = placement.commit {
            // Move only visible slots: the selected project can occupy the last slot by exception.
            let slots = &compact.projects[from.min(to)..=from.max(to)];
            let mut pairs = slots.windows(2);
            while let Some(pair) = if from < to { pairs.next() } else { pairs.next_back() } {
                self.cfg.projects.swap(pair[0], pair[1]);
            }
            self.save_config();
        }
        placement.finish(&mut drag);
        if projects_more {
            if let Some(source) = self.side_view_all_row(
                ui,
                painter,
                Rect::from_min_size(Pos2::new(content_x, *y), Vec2::new(content_w, MENUBAR_VIEW_ALL_HEIGHT)),
                PageKind::Projects,
                None,
            ) {
                actions.browse = Some((PageKind::Projects, None, source));
            }
            *y += MENUBAR_VIEW_ALL_HEIGHT;
        }

        if let Some(drag) = drag {
            drag.finish(ctx, ui.clip_rect(), self);
        }
        if actions.reordered {
            rows.compact.invalidate();
        }
        self.menubar_rows = rows;
        let MenubarActions {
            open,
            session_menu,
            project_menu,
            new_in_project,
            browse,
            ..
        } = actions;
        if let Some(id) = open {
            self.open_session(&id);
        }
        if new_conversation {
            self.new_conversation();
        }
        if add_project {
            self.add_project();
        }
        if let Some(path) = toggle_fold
            && !self.folded_projects.remove(&path)
        {
            self.folded_projects.insert(path);
        }
        if let Some((id, anchor)) = session_menu {
            self.open_session_menu(&id, anchor);
        }
        if let Some((project, anchor)) = project_menu {
            self.open_project_menu(&project, anchor);
        }
        if let Some(path) = new_in_project {
            self.new_conversation_in_project(path);
        }
        if let Some((kind, project, source)) = browse {
            let compact_scroll = self.menubar_scroll;
            if self.menubar_history.request_push(kind, project, source, compact_scroll) {
                ctx.request_repaint();
            }
        }
    }

    fn side_head(
        &mut self,
        ui: &mut Ui,
        painter: &egui::Painter,
        rect: Rect,
        title: &str,
        plus: Option<(&'static str, &str)>,
    ) -> bool {
        let palette = self.palette;
        let ctx = ui.ctx();
        let line_h = 11.5 * BODY_LINE;
        paint_galley(
            painter,
            Pos2::new(rect.left() + 8.0, rect.center().y - line_h * 0.5),
            layout_text(
                ctx,
                title,
                FontId::new(11.5, fonts::named(fonts::SEMIBOLD)),
                palette.faint,
                f32::INFINITY,
                Some(line_h),
            ),
        );
        plus.is_some_and(|(key, label)| self.side_add(ui, painter, rect, key, label))
    }

    fn side_add(&mut self, ui: &Ui, painter: &egui::Painter, rect: Rect, key: &str, label: &str) -> bool {
        let ctx = ui.ctx();
        let palette = self.palette;
        let button = Rect::from_min_size(
            Pos2::new(rect.right() - 24.0, rect.center().y - 12.0),
            Vec2::new(24.0, 24.0),
        );
        let response = ui.interact(button, Id::unique(("side-head-plus", key)), Sense::click());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, response.enabled(), label));
        let ink = widgets::paint_button(ui, button, &response, widgets::ButtonKind::Quiet, palette);
        self.icons
            .paint(ctx, painter, "plus", centered_square(button, 16.0), ink);
        let clicked = response.clicked();
        response.on_hover_cursor(CursorIcon::PointingHand);
        clicked
    }

    /// A "View all" row is a normal row: it shares the hover/press plate and focus ring with the
    /// list around it, and its chevron alone eases two points while the hit rectangle stays fixed.
    fn side_view_all_row(
        &mut self,
        ui: &mut Ui,
        painter: &egui::Painter,
        area: Rect,
        kind: PageKind,
        project: Option<&str>,
    ) -> Option<NavSource> {
        let ctx = ui.ctx();
        let palette = self.palette;
        let row = area.shrink2(Vec2::new(LIST_INSET, 0.0));
        if !ui.is_rect_visible(row) {
            return None;
        }
        let response = ui.interact(row, menubar_view_all_id(kind, project), Sense::click());
        let color = widgets::paint_row(ui, row, &response, false, palette);
        let indent = if kind == PageKind::Projects { 2.0 } else { ROW_LABEL_X };
        let label = widgets::truncated_line(
            ctx,
            menubar_view_all_label(self.cfg.language, kind),
            FontId::new(12.5, fonts::regular()),
            color,
            (row.width() - indent - 20.0).max(0.0),
        );
        let nudge = motion::hover(ctx, response.id.with("chevron"), response.hovered());
        let mut slot = row;
        slot.min.x += indent;
        slot.max.x = slot.min.x + label.size().x + 4.0 + 2.0 * nudge + 13.0;
        widgets::label_with_icon(painter, &mut self.icons, slot, label, "chev", 13.0, color);
        let clicked = NavSource::clicked(&response);
        response.on_hover_cursor(CursorIcon::PointingHand);
        clicked
    }

    fn side_session_group(
        &mut self,
        canvas: &mut MenubarCanvas,
        top: f32,
        section: SessionGroup<'_>,
        current: Option<&str>,
        drag: &mut Option<menubar_order::Drag>,
        actions: &mut MenubarActions,
    ) {
        let SessionGroup {
            key,
            rows: group,
            indices,
        } = section;
        let h = menubar_session_height(self.cfg.density);
        let placement = menubar_order::Placement::new(
            canvas.ctx,
            drag,
            top,
            canvas.x..=canvas.x + canvas.width,
            indices.iter().map(|&i| (menubar_session_row_id(&group[i].id), h)),
        );
        for (slot, dy, lifted) in placement.rows(indices.len()) {
            let row = &group[indices[slot]];
            let y = top + h * slot as f32 + dy;
            if lifted {
                let rect = Rect::from_min_size(
                    Pos2::new(canvas.x + LIST_INSET, y),
                    Vec2::new(canvas.width - 2.0 * LIST_INSET, h),
                );
                card(
                    canvas.painter,
                    session_surface(rect),
                    ROW_RADIUS,
                    self.palette.raised,
                    self.palette.edge,
                );
            }
            match self.side_session_row(canvas, y, row, current == Some(&row.id)) {
                SessionRowAction::Open(_) => actions.open = Some(row.id.clone()),
                SessionRowAction::Menu(anchor) => actions.session_menu = Some((row.id.clone(), anchor)),
                SessionRowAction::None => {}
            }
        }
        if let Some((from, to)) = placement.commit {
            let mut ids: Vec<_> = indices.iter().map(|&i| group[i].id.clone()).collect();
            let id = ids.remove(from);
            ids.insert(to, id);
            self.ui_state.menubar_order.insert(key.to_owned(), ids);
            self.save_ui_state();
            actions.reordered = true;
        }
        placement.finish(drag);
    }

    fn side_session_row(
        &mut self,
        canvas: &mut MenubarCanvas,
        top: f32,
        session: &MenubarSession,
        current: bool,
    ) -> SessionRowAction {
        let ui = &mut *canvas.ui;
        let (ctx, painter) = (canvas.ctx, canvas.painter);
        let (x, width) = (canvas.x, canvas.width);
        let palette = self.palette;
        let row = Rect::from_min_size(
            Pos2::new(x + LIST_INSET, top),
            Vec2::new(
                (width - 2.0 * LIST_INSET).max(20.0),
                menubar_session_height(self.cfg.density),
            ),
        );
        if !ui.is_rect_visible(row) {
            return SessionRowAction::None;
        }
        let sense = if self.menubar_history.is_open() {
            Sense::click()
        } else {
            Sense::click_and_drag()
        };
        let response = ui.interact(row, menubar_session_row_id(&session.id), sense);
        let menu_open = self.menu.as_ref().is_some_and(|menu| menu.is_session(&session.id));
        let name_x = row.left() + ROW_LABEL_X;
        let meta = relative_when(canvas.now - session.updated, self.cfg.language);
        let age = widgets::value_line(ctx, meta, FontId::new(11.5, fonts::regular()), palette.faint);
        let mut slot = widgets::TrailingMenu::new(ui, &response);
        slot.set_label(age, name_x);
        let axis = slot.button.rect.center().y;
        let name_color = widgets::paint_row(
            ui,
            session_surface(row),
            &response.union(slot.button.clone()),
            current,
            palette,
        );
        // Independent channels let the status strip change color without blinking off.
        let busy = session.busy;
        let failed = session.failed && !busy;
        let unread = session.unread && !busy && !session.failed;
        let draft = session.draft && !busy && !session.failed && !session.unread;
        let strip_rect = Rect::from_center_size(Pos2::new(row.left() + ROW_MARK_X, axis), Vec2::new(3.0, 16.0));
        for (channel, color, on) in [
            ("busy", palette.violet, busy),
            ("failed", palette.red, failed),
            ("unread", palette.amber, unread),
            ("draft", palette.muted, draft),
        ] {
            let weight = motion::toggle(ctx, response.id.with(("status-strip", channel)), on);
            if weight > 0.01 {
                painter.rect_filled(strip_rect, 1.5, color.gamma_multiply(weight));
            }
        }
        let name_w = (slot.left() - 10.0 - name_x).max(0.0);
        let family = if current || session.unread {
            fonts::named(fonts::SEMIBOLD)
        } else {
            fonts::regular()
        };
        let name_galley =
            widgets::truncated_line(ctx, &session.title, FontId::new(13.5, family), Color32::WHITE, name_w);
        let name_pos = widgets::label_body_top(&name_galley, name_x, axis);
        painter.galley_with_override_text_color(name_pos, name_galley, name_color);
        let more = slot.paint(ui, painter, &mut self.icons, &response, menu_open, palette);
        let more_rect = more.rect;
        let menu_clicked = more.clicked() || more.secondary_clicked() || response.secondary_clicked();
        more.on_hover_text(t(self.cfg.language, "Session menu", "对话菜单"));
        let clicked = response.clicked().then(|| activation_modifiers(&response));
        response.on_hover_cursor(CursorIcon::PointingHand);
        let menu_anchor = Pos2::new(more_rect.right(), more_rect.bottom() + 2.0);
        if menu_clicked {
            SessionRowAction::Menu(menu_anchor)
        } else if let Some(modifiers) = clicked {
            SessionRowAction::Open(modifiers)
        } else {
            SessionRowAction::None
        }
    }

    fn project_head(
        &mut self,
        ui: &mut Ui,
        painter: &egui::Painter,
        row: Rect,
        project: &Project,
        here: bool,
        mode: ProjectHead,
    ) -> ProjectHeadAction {
        let ctx = ui.ctx();
        let width = row.width();
        let (open, count) = match mode {
            ProjectHead::Compact { open } => (open, None),
            ProjectHead::Browse(count) => (here, Some(count)),
        };
        let browse = count.is_some();
        let palette = self.palette;
        let language = self.cfg.language;
        if !ui.is_rect_visible(row) {
            return ProjectHeadAction::None;
        }
        let exists = self.project_available(&project.path);
        let more_x = if exists {
            row.right() - 5.0 - 48.0
        } else {
            row.right() - 5.0 - 24.0
        };
        let more_rect = Rect::from_min_size(Pos2::new(more_x, row.center().y - 12.0), Vec2::splat(24.0));
        let plus_rect = Rect::from_min_size(
            Pos2::new(row.right() - 5.0 - 24.0, row.center().y - 12.0),
            Vec2::splat(24.0),
        );
        // Match both senses on the overlaid actions so the row cannot steal a drag
        // (or show its own tooltip) while the pointer is on a button.
        let sense = if browse {
            Sense::click()
        } else {
            Sense::click_and_drag()
        };
        let response = ui.interact(row, menubar_project_head_id(&project.path), sense);
        // The buttons take exclusive widget hover. Their parent must still keep them mounted.
        let hovered = response.container_hovered();
        let menu_open = self.menu.as_ref().is_some_and(|menu| menu.is_project(&project.path));
        let show_tools = hovered || menu_open;
        let pointer = response.interact_pointer_pos().filter(|_| response.clicked());
        let on_more = pointer.is_some_and(|position| more_rect.contains(position));
        let on_plus = exists && pointer.is_some_and(|position| plus_rect.contains(position));
        let row_color = widgets::paint_row(ui, row, &response, browse && here, palette);
        let color = if !exists {
            palette.faint
        } else if !browse && here {
            palette.ink
        } else {
            row_color
        };
        let folder_center =
            Rect::from_min_size(Pos2::new(row.left() + 5.0, row.center().y - 7.5), Vec2::new(15.0, 15.0));
        let folder_color = if !exists {
            palette.faint
        } else {
            // The mark's ink follows the row highlight instead of snapping with it.
            palette.muted.lerp_to_gamma(
                palette.soft,
                barehand_ui::motion::hover(ctx, response.id.with("folder-ink"), hovered || here),
            )
        };
        // The open and closed folder marks cross-fade on the shared quick clock rather than
        // swapping in one frame.
        let folder_t = barehand_ui::motion::toggle(ctx, response.id.with("folder-open"), open);
        if folder_t < 0.99 {
            self.icons.paint(
                ctx,
                painter,
                "folder",
                folder_center,
                folder_color.gamma_multiply(1.0 - folder_t),
            );
        }
        if folder_t > 0.01 {
            self.icons.paint(
                ctx,
                painter,
                "folderOpen",
                folder_center,
                folder_color.gamma_multiply(folder_t),
            );
        }
        let count_galley = count.map(|count| {
            let count_text = match language {
                Language::English => {
                    format!("{count} {}", if count == 1 { "session" } else { "sessions" })
                }
                Language::Chinese => format!("{count} 个对话"),
            };
            line(ctx, &count_text, FontId::new(11.0, fonts::regular()), palette.muted)
        });
        let tools_full: f32 = if exists { 50.0 } else { 26.0 };
        // The row's tools fade with the row highlight instead of appearing in one frame.
        let tools_t = motion::toggle(ctx, response.id.with("tools"), show_tools);
        let count_width = count_galley.as_ref().map_or(0.0, |galley| galley.size().x + 8.0);
        let reserved = if browse {
            tools_full.max(count_width)
        } else {
            // Animate the reserved tool width with the icons so the title truncates smoothly.
            tools_full * tools_t
        };
        let name = barehand_ui::widgets::truncated_line(
            ctx,
            self.ui_state.project_label(project),
            FontId::new(13.0, fonts::named(fonts::SEMIBOLD)),
            color,
            (width - LIST_LABEL_X - 9.0 - reserved).max(0.0),
        );
        barehand_ui::widgets::paint_galley_midline_centered(painter, row.left() + LIST_LABEL_X, row.center().y, name);
        // The count gives way to the tools on the same clock the tools arrive on.
        if tools_t < 0.99
            && let Some(galley) = count_galley
        {
            let x = row.right() - 8.0 - galley.size().x;
            let mut faded = painter.clone();
            faded.set_opacity(1.0 - tools_t);
            barehand_ui::widgets::paint_galley_midline_centered(&faded, x, row.center().y, galley);
        }
        let mut more_clicked = false;
        let mut plus_clicked = false;
        let mut anchor = Pos2::new(row.right() - 5.0, row.center().y + 12.0 + 2.0);
        if show_tools || tools_t > 0.01 {
            let more = ui.interact(more_rect, Id::unique(("project-more", project.path.as_str())), sense);
            let more_color = widgets::paint_button(ui, more_rect, &more, widgets::ButtonKind::Quiet, palette);
            self.icons.paint(
                ctx,
                painter,
                "more",
                centered_square(more_rect, 16.0),
                (if menu_open { palette.ink } else { more_color }).gamma_multiply(tools_t),
            );
            more_clicked = more.clicked();
            more.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(t(
                self.cfg.language,
                "Project menu",
                "项目菜单",
            ));
            anchor = Pos2::new(more_rect.right(), more_rect.bottom() + 2.0);
            if exists {
                let plus = ui.interact(plus_rect, Id::unique(("project-plus", project.path.as_str())), sense);
                let plus_color = widgets::paint_button(ui, plus_rect, &plus, widgets::ButtonKind::Quiet, palette);
                self.icons.paint(
                    ctx,
                    painter,
                    "plus",
                    centered_square(plus_rect, 16.0),
                    plus_color.gamma_multiply(tools_t),
                );
                plus_clicked = plus.clicked();
                plus.on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(match self.cfg.language {
                        Language::Chinese => format!("在 {} 中新建对话", self.ui_state.project_label(project)),
                        Language::English => format!("New Conversation in {}", self.ui_state.project_label(project)),
                    });
            }
        }
        let secondary = response.secondary_clicked();
        let clicked = NavSource::clicked(&response).map(|source| (source, activation_modifiers(&response)));
        let response = response.on_hover_cursor(CursorIcon::PointingHand);
        if response.hovered() && !menu_open && self.ui_state.project_names.contains_key(&project.path) {
            response.on_hover_text(&project.path);
        }
        if more_clicked || secondary || on_more {
            ProjectHeadAction::Menu(anchor)
        } else if plus_clicked || on_plus {
            ProjectHeadAction::NewConversation
        } else if let Some((source, modifiers)) = clicked {
            if browse {
                ProjectHeadAction::Browse(source, modifiers)
            } else {
                ProjectHeadAction::Toggle
            }
        } else {
            ProjectHeadAction::None
        }
    }

    pub(super) fn draw_menubar_overlay(&mut self, ui: &mut Ui, rect: Rect, progress: f32) {
        let ctx = ui.ctx().clone();
        let painter = ui.painter().clone();
        let width = (rect.width() * 0.86).clamp(210.0, 300.0).min(rect.width());
        let progress = progress.clamp(0.0, 1.0);
        let scrim = (102.0 * progress).round() as u8;
        painter.rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(10, 10, 14, scrim));
        // The scrim stays fixed. The translated menubar becomes click-through on exit.
        if self.nav_open {
            let scrim = ui.interact(rect, Id::unique("menubar-overlay-scrim"), Sense::click());
            if scrim.clicked()
                && ctx
                    .pointer_interact_pos()
                    .is_some_and(|position| position.x >= rect.left() + width * progress)
            {
                self.nav_open = false;
            }
        }
        let layer = menubar_overlay_layer();
        let local = Rect::from_min_size(rect.min, Vec2::new(width, rect.height()));
        if self.nav_open && progress >= 1.0 && !self.any_modal() {
            let target = overlay_nav_focus_id();
            let focused = ctx.memory(|memory| memory.focused());
            if !focused.is_some_and(|id| id == target || focus_on_layer(&ctx, id, layer)) {
                if self.nav_focus_before.is_none() {
                    self.nav_focus_before = focused;
                }
                ctx.memory_mut(|memory| memory.request_focus(target));
            }
        }
        self.draw_menubar_layer(ui, layer, local, progress, self.nav_open);
        // The overlay owns Escape while it is open (the composer's Escape-to-stop and other
        // page-level Escape handlers are gated on `nav_open`, so this is the only consumer).
        if self.nav_open
            && !self.any_modal()
            && ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.nav_open = false;
        }
    }
}
