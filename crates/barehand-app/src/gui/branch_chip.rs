//! The conversation header's Git branch chip and its switch/create menu.

use std::path::{Path, PathBuf};
use std::sync::mpsc::TryRecvError;

use barehand_core::config::Language;
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::motion;
use barehand_ui::theme::{self, Palette};
use barehand_ui::widgets::{paint_galley_midline_centered, paint_weighted_label, truncated_line, wash};
use egui::{Context, CursorIcon, FontId, Id, Pos2, Rect, RectAlign, Response, Sense, Ui, Vec2};

use crate::gui::background::{Queue, Slot, Worker};
use crate::gui::dropdown;
use crate::gui::git_panel::{self, git};
use crate::gui::i18n::t;

pub(super) const CHIP_HEIGHT: f32 = 28.0;
const LABEL_MIN: f32 = 72.0;
const LABEL_MAX: f32 = 132.0;

/// Give up the label before shrinking the hit target or overlapping the title.
pub(super) fn width(budget: f32) -> f32 {
    if budget < LABEL_MIN {
        CHIP_HEIGHT
    } else {
        budget.min(LABEL_MAX)
    }
}

struct BranchList {
    root: Option<PathBuf>,
    current: String,
    names: Vec<String>,
}

#[derive(Default)]
pub(super) struct BranchChip {
    cwd: Option<PathBuf>,
    root: Option<PathBuf>,
    branch: String,
    branches: Vec<String>,
    open: bool,
    pub(super) new_branch: String,
    pub(super) new_branch_open: bool,
    pub(super) new_branch_focus: bool,
    /// The probe asked for and not yet taken.
    pending: Slot<BranchList>,
    asked: Option<u64>,
    action: Option<Worker<Result<(), String>>>,
    /// Repo root and dialog kind of the in-flight action, so a late result never closes or
    /// refocuses a branch dialog belonging to another folder or a newer action.
    action_root: Option<PathBuf>,
    action_create: bool,
}

impl BranchChip {
    pub(super) fn tracks(&self, cwd: Option<&Path>) -> bool {
        self.cwd.as_deref() == cwd
    }

    pub(super) fn set_folder(&mut self, cwd: Option<PathBuf>) {
        // A dialog or list from the last conversation must never act on the new repository.
        // A submitted Git command still completes against the root captured at submission.
        *self = Self {
            cwd,
            action: self.action.take(),
            action_root: self.action_root.take(),
            action_create: self.action_create,
            ..Self::default()
        };
    }

    pub(super) fn ensure(&mut self, queue: Option<&mut Queue>) {
        let generation = git_panel::probe_generation();
        let Some(cwd) = &self.cwd else { return };
        if self.asked.is_some_and(|since| !git_panel::invalidated(cwd, since)) {
            self.asked = Some(generation);
            if let Some(list) = self.pending.take() {
                self.root = list.root;
                self.branch = list.current;
                self.branches = list.names;
                self.open &= self.root.is_some();
            }
            return;
        }
        let Some(queue) = queue else {
            return;
        };
        self.asked = Some(generation);
        let cwd = cwd.clone();
        self.pending.request(queue, move |_| {
            let catalog = git_panel::probe_shared(&cwd);
            BranchList {
                names: catalog.branches(),
                root: catalog.root.clone(),
                current: catalog.branch.clone(),
            }
        });
    }

    pub(super) fn visible(&self) -> bool {
        self.root.is_some()
    }

    pub(super) fn toggle(&mut self) {
        if !self.busy() {
            self.open = !self.open;
            if self.open
                && let Some(root) = &self.root
            {
                // External Git writes don't increment our generation. Show cached rows immediately
                // and have the next frame queue a fresh probe, never run Git in the click handler.
                git_panel::invalidate(root);
            }
        }
    }

    pub(super) fn chip(
        &self,
        ui: &mut Ui,
        rect: Rect,
        ctx: &Context,
        icons: &mut IconCache,
        palette: Palette,
    ) -> Response {
        let response = ui.interact(rect, Id::unique("header-branch-chip"), Sense::click());
        let painter = ui.painter();
        let emphasis = barehand_ui::motion::hover(ctx, response.id.with("hover"), response.hovered() || self.open);
        let radius = barehand_ui::theme::control_radius(rect.height());
        wash(painter, rect, radius, palette.raised_state(emphasis, 0.0));
        painter.rect_stroke(
            rect,
            radius,
            egui::Stroke::new(1.0, palette.hair),
            egui::StrokeKind::Inside,
        );
        let compact = rect.width() < LABEL_MIN;
        icons.paint(
            ctx,
            painter,
            "gitbranch",
            Rect::from_center_size(
                Pos2::new(
                    if compact { rect.center().x } else { rect.left() + 15.0 },
                    rect.center().y,
                ),
                Vec2::splat(14.0),
            ),
            if self.open { palette.ink } else { palette.muted },
        );
        let label = if self.branch.is_empty() {
            "detached"
        } else {
            self.branch.as_str()
        };
        if !compact {
            dropdown::paint_chevron(
                ctx,
                painter,
                Id::unique("header-branch-chevron"),
                rect.right() - 17.0,
                rect.center().y,
                self.open,
                palette.faint,
            );
            let galley = truncated_line(
                ctx,
                label,
                FontId::new(12.0, fonts::regular()),
                palette.soft,
                (rect.width() - 50.0).max(0.0),
            );
            paint_galley_midline_centered(painter, rect.left() + 27.0, rect.center().y, galley);
        }
        response
            .on_hover_cursor(if self.busy() {
                CursorIcon::Progress
            } else {
                CursorIcon::PointingHand
            })
            .on_hover_text(label)
    }

    /// Draw the branch menu; only a clicked row allocates and starts a branch switch.
    pub(super) fn menu(
        &mut self,
        ui: &mut Ui,
        response: &Response,
        ctx: &Context,
        icons: &mut IconCache,
        palette: Palette,
        language: Language,
    ) -> Result<(), String> {
        let mut close = false;
        let mut switch_to: Option<String> = None;
        let mut open_new_branch = false;
        let branches = &self.branches;
        let out = dropdown::menu(
            ui,
            dropdown::MenuSpec::new(
                Id::unique("header-branch-menu"),
                response.rect,
                300.0,
                RectAlign::BOTTOM_END,
            ),
            self.open,
            palette,
            |ui| {
                let root_name = self
                    .root
                    .as_ref()
                    .and_then(|root| root.file_name())
                    .map(|name| name.to_string_lossy())
                    .unwrap_or_else(|| t(language, "Repository", "仓库").into());
                dropdown::section_label(ui, &root_name, palette);
                if branches.is_empty() {
                    dropdown::section_label(ui, t(language, "No local branches.", "没有本地分支。"), palette);
                } else {
                    let list_height = (ui.available_height() - dropdown::MENU_ITEM_HEIGHT - 2.0).clamp(0.0, 230.0);
                    egui::ScrollArea::vertical()
                        .id_salt("header-branch-list")
                        .max_height(list_height)
                        .min_scrolled_height(0.0)
                        .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                        .show_rows(ui, dropdown::MENU_ITEM_HEIGHT, branches.len(), |ui, rows| {
                            for branch in &branches[rows] {
                                let is_current = branch == &self.branch;
                                if branch_row(ui, icons, branch, is_current, palette) && !is_current {
                                    switch_to = Some(branch.clone());
                                    close = true;
                                }
                            }
                        });
                }
                ui.add_space(2.0);
                if dropdown::option_row(
                    ui,
                    Id::unique("header-new-branch"),
                    t(language, "New branch", "新建分支"),
                    false,
                    true,
                    Some(("plus", icons)),
                    palette,
                )
                .clicked()
                {
                    open_new_branch = true;
                    close = true;
                }
            },
        );
        self.open &= !(close || out.close);
        if open_new_branch {
            self.new_branch.clear();
            self.new_branch_focus = true;
            self.new_branch_open = true;
        }
        if let Some(branch) = switch_to {
            self.start_action(ctx, branch, false, language)?;
        }
        Ok(())
    }

    pub(super) fn busy(&self) -> bool {
        self.action.is_some()
    }

    pub(super) fn create_branch(&mut self, ctx: &Context, language: Language) -> Result<(), String> {
        self.start_action(ctx, self.new_branch.trim().to_owned(), true, language)
    }

    fn start_action(&mut self, ctx: &Context, branch: String, create: bool, language: Language) -> Result<(), String> {
        if self.busy() {
            return Err(t(language, "Git is still working.", "Git 仍在工作。").to_owned());
        }
        if branch.is_empty() || branch.starts_with('-') {
            return Err(t(language, "Enter a branch name.", "请输入分支名称。").to_owned());
        }
        let Some(root) = self.root.clone() else {
            return Err(t(language, "No Git repository in this folder.", "此文件夹没有 Git 仓库。").to_owned());
        };
        let action_root = root.clone();
        let job = Worker::spawn(ctx, "barehand-branch", move |_, tx| {
            // Git validates the ref itself. A separate check would launch a second process and
            // still wouldn't guarantee that the subsequent switch succeeds.
            let result = if create {
                git(&root, &["switch", "-c", &branch])
            } else {
                git(&root, &["switch", "--", &branch])
            };
            if result.is_ok() {
                git_panel::invalidate(&root);
            }
            let _ = tx.send(result.map(drop));
        })
        .map_err(|error| error.to_string())?;
        self.action = Some(job);
        self.action_root = Some(action_root);
        self.action_create = create;
        self.open = false;
        ctx.request_repaint();
        Ok(())
    }

    pub(super) fn poll_action(&mut self) -> Option<Result<(), String>> {
        let result = match self.action.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return None,
            Err(TryRecvError::Disconnected) => Err("Git worker stopped.".to_owned()),
        };
        self.action = None;
        self.finish_action(result.as_ref().is_ok());
        Some(result)
    }

    fn finish_action(&mut self, ok: bool) {
        let same_root = self.root.is_some() && self.root == self.action_root;
        if ok && self.action_create && same_root {
            self.new_branch.clear();
            self.new_branch_open = false;
            self.new_branch_focus = false;
        } else if !ok && self.action_create && same_root {
            self.new_branch_focus = self.new_branch_open;
        }
    }
}

fn branch_row(ui: &mut Ui, icons: &mut IconCache, branch: &str, current: bool, palette: Palette) -> bool {
    let ctx = ui.ctx().clone();
    let (rect, response) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), dropdown::MENU_ITEM_HEIGHT),
        Sense::click(),
    );
    // The current branch's plate lights at once and releases on the row clock if the list changes
    // underneath it; hover is a separate row wash on the same clock, so the two never pin.
    let selected_t = motion::row_selected(&ctx, response.id.with("selected"), current);
    let hover_t = motion::row_hover(
        &ctx,
        response.id.with("wash"),
        response.hovered() || response.has_focus(),
    );
    if selected_t > 0.0 {
        wash(
            ui.painter(),
            rect,
            theme::MENU_ITEM_RADIUS,
            palette.press.gamma_multiply(selected_t),
        );
    }
    if hover_t > 0.0 && !current {
        wash(
            ui.painter(),
            rect,
            theme::MENU_ITEM_RADIUS,
            palette.hover.gamma_multiply(hover_t),
        );
    }
    let icon_rect = Rect::from_center_size(Pos2::new(rect.left() + 15.0, rect.center().y), Vec2::splat(14.0));
    if selected_t < 0.999 {
        icons.paint(
            &ctx,
            ui.painter(),
            "gitbranch",
            icon_rect,
            palette.muted.gamma_multiply(1.0 - selected_t),
        );
    }
    if selected_t > 0.001 {
        icons.paint(
            &ctx,
            ui.painter(),
            "check",
            icon_rect,
            palette.ink.gamma_multiply(selected_t),
        );
    }
    // The label's weight cross-fades on the control clock and both faces share one band, so the
    // branch name eases from regular to semibold when the repository state changes.
    let label_t = motion::toggle(&ctx, response.id.with("label"), current);
    paint_weighted_label(
        ui.painter(),
        Rect::from_min_max(
            rect.min + Vec2::new(dropdown::MENU_ITEM_TEXT_X, 0.0),
            rect.max - Vec2::new(6.0, 0.0),
        ),
        branch,
        dropdown::MENU_ITEM_FONT,
        egui::Align::Min,
        palette.ink,
        label_t,
    );
    let clicked = response.clicked();
    response.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(branch);
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn wait_for(mut ready: impl FnMut() -> bool) {
        let start = Instant::now();
        while !ready() {
            assert!(start.elapsed() < Duration::from_secs(30), "Git worker timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn temp_repo(name: &str) -> Option<PathBuf> {
        if !Command::new("git")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok()?
            .success()
        {
            return None;
        }
        let root = crate::test_support::temp_dir(name);
        git_panel::invalidate(&root);
        git(&root, &["init"]).ok()?;
        git(&root, &["config", "user.email", "test@example.com"]).ok()?;
        git(&root, &["config", "user.name", "Test User"]).ok()?;
        git(&root, &["commit", "--allow-empty", "-m", "first"]).ok()?;
        Some(root)
    }

    #[test]
    fn branch_width_fits_each_available_label_budget() {
        for n in 0..400 {
            let w = width(n as f32);
            assert!((CHIP_HEIGHT..=LABEL_MAX).contains(&w));
            assert!(w == CHIP_HEIGHT || (LABEL_MIN..=n as f32).contains(&w));
        }
    }

    #[test]
    fn late_branch_action_only_closes_its_own_create_dialog() {
        let root_a = PathBuf::from("repo-a");
        let root_b = PathBuf::from("repo-b");
        let mut chip = BranchChip {
            root: Some(root_b),
            new_branch: "draft-b".into(),
            new_branch_open: true,
            new_branch_focus: true,
            action_root: Some(root_a.clone()),
            action_create: true,
            ..Default::default()
        };
        chip.finish_action(true);
        assert!(
            chip.new_branch_open && chip.new_branch == "draft-b",
            "old repo create closed new repo dialog"
        );
        chip.finish_action(false);
        assert!(
            chip.new_branch_focus,
            "old repo failure must not steal or clear focus of another repo"
        );

        chip.root = Some(root_a.clone());
        chip.action_root = Some(root_a);
        chip.action_create = false;
        chip.finish_action(true);
        assert!(
            chip.new_branch_open && chip.new_branch == "draft-b",
            "plain branch switch closed new-branch dialog"
        );

        chip.action_create = true;
        chip.new_branch_focus = false;
        chip.finish_action(true);
        assert!(!chip.new_branch_open && chip.new_branch.is_empty());
    }

    #[test]
    fn a_short_branch_popup_keeps_the_create_action_visible_and_clickable() {
        let ctx = Context::default();
        barehand_ui::install(&ctx, false);
        motion::set_enabled(&ctx, false);
        let screen = Rect::from_min_size(Pos2::new(67.0, 42.0), Vec2::new(207.0, 124.0));
        let anchor = Rect::from_center_size(screen.center(), Vec2::new(100.0, 30.0));
        let mut chip = BranchChip {
            open: true,
            branches: (0..100).map(|i| format!("feature/a-long-branch-name-{i}")).collect(),
            ..Default::default()
        };
        let mut icons = IconCache::new();
        let mut frame = |events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let trigger = ui.interact(anchor, Id::unique("branch-test-trigger"), Sense::click());
                    chip.menu(ui, &trigger, &ctx, &mut icons, Palette::light(), Language::English)
                        .unwrap();
                },
            );
            output.textures_delta.clear();
        };
        frame(vec![]);
        let button = ctx.read_response(Id::unique("header-new-branch")).unwrap();
        let rect = ctx.layer_transform_to_global(button.layer_id).unwrap_or_default() * button.rect;
        assert!(screen.shrink(7.5).contains_rect(rect), "{rect:?} outside {screen:?}");
        for pressed in [true, false] {
            frame(vec![
                egui::Event::PointerMoved(rect.center()),
                egui::Event::PointerButton {
                    pos: rect.center(),
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]);
        }
        assert!(chip.new_branch_open && chip.new_branch_focus && !chip.open);
    }

    #[test]
    fn the_header_chip_reads_switches_and_creates_branches() {
        let Some(root) = temp_repo("header") else {
            return;
        };
        let mut chip = BranchChip::default();
        let ctx = Context::default();
        let mut queue = Queue::start(std::sync::Arc::new(|| {})).unwrap();
        chip.set_folder(Some(root.clone()));
        wait_for(|| {
            chip.ensure(Some(&mut queue));
            chip.visible()
        });
        assert!(chip.visible());
        let initial = chip.branch.clone();
        assert!(!initial.is_empty());
        assert!(chip.branches.contains(&initial));
        chip.new_branch = "feature/header".into();
        chip.new_branch_open = true;
        chip.create_branch(&ctx, Language::English).unwrap();
        assert!(chip.busy());
        assert!(chip.create_branch(&ctx, Language::English).is_err());
        wait_for(|| chip.poll_action().map(Result::unwrap).is_some());
        assert!(!chip.new_branch_open);
        wait_for(|| {
            chip.ensure(Some(&mut queue));
            chip.branch == "feature/header"
        });
        chip.start_action(&ctx, initial.clone(), false, Language::English)
            .unwrap();
        wait_for(|| chip.poll_action().map(Result::unwrap).is_some());
        wait_for(|| {
            chip.ensure(Some(&mut queue));
            chip.branch == initial
        });
        assert!(chip.branches.contains(&"feature/header".to_owned()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        chip.set_folder(Some(root.join("src")));
        wait_for(|| {
            chip.ensure(Some(&mut queue));
            chip.branch == initial
        });
        chip.new_branch = "-bad".into();
        assert!(chip.create_branch(&ctx, Language::English).is_err());
        chip.new_branch_open = true;
        chip.new_branch = "feature/header".into();
        chip.create_branch(&ctx, Language::English).unwrap();
        wait_for(|| chip.poll_action().map(Result::unwrap_err).is_some());
        assert!(chip.new_branch_open);
        assert_eq!(chip.new_branch, "feature/header");
        chip.set_folder(None);
        assert!(!chip.new_branch_open && !chip.visible());
        let _ = std::fs::remove_dir_all(root);
    }
}
