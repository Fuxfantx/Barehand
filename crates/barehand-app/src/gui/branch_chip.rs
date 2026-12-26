//! The conversation header's Git branch chip and its switch/create menu.

use std::path::{Path, PathBuf};
use std::sync::mpsc::TryRecvError;

use barehand_core::config::Language;
use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{paint_galley_midline_centered, truncated_line, wash};
use egui::{Context, CursorIcon, FontId, Id, Pos2, Rect, RectAlign, Response, Sense, Ui, Vec2};

use crate::gui::background::{Queue, Slot, Worker};
use crate::gui::dropdown;
use crate::gui::git_panel::{self, git};
use crate::gui::i18n::t;

pub(super) const CHIP_WIDTH: f32 = 132.0;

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
            ..Self::default()
        };
    }

    pub(super) fn ensure(&mut self, queue: Option<&mut Queue>) {
        let generation = git_panel::probe_generation();
        if self.asked == Some(generation) {
            if let Some(list) = self.pending.take() {
                self.root = list.root;
                self.branch = list.current;
                self.branches = list.names;
                self.open &= self.root.is_some();
            }
            return;
        }
        let (Some(cwd), Some(queue)) = (&self.cwd, queue) else {
            return;
        };
        self.asked = Some(generation);
        let cwd = cwd.clone();
        let land = self.pending.fill();
        queue.push(Box::new(move || {
            let catalog = git_panel::probe_shared(&cwd);
            land(BranchList {
                names: catalog.branches(),
                root: catalog.root.clone(),
                current: catalog.branch.clone(),
            });
        }));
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
        wash(
            painter,
            rect,
            radius,
            palette.raised_state(emphasis, 0.0),
        );
        painter.rect_stroke(
            rect,
            radius,
            egui::Stroke::new(1.0, palette.hair),
            egui::StrokeKind::Inside,
        );
        let compact = rect.width() < 72.0;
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
                rect.right() - 12.0,
                rect.center().y,
                self.open,
                palette.faint,
            );
            let galley = truncated_line(
                ctx,
                label,
                FontId::new(12.0, fonts::regular()),
                palette.soft,
                (rect.width() - 46.0).max(0.0),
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

    /// Only a clicked name is copied out of the list. Idle menus need no repaint loop.
    pub(super) fn menu(
        &mut self,
        ui: &mut Ui,
        response: &Response,
        ctx: &Context,
        icons: &mut IconCache,
        palette: Palette,
        language: Language,
    ) -> Result<(), String> {
        let mut open = self.open;
        let mut close = false;
        let mut switch_to: Option<String> = None;
        let mut open_new_branch = false;
        let branches = &self.branches;
        let root_name = self
            .root
            .as_ref()
            .and_then(|root| root.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| t(language, "Repository", "仓库").to_owned());
        let out = dropdown::menu(
            ui,
            dropdown::MenuSpec::new(Id::unique("header-branch-menu"), response.rect, 300.0, RectAlign::BOTTOM_END),
            open,
            palette,
            |ui| {
                ui.label(egui::RichText::new(root_name).size(11.0).color(palette.muted));
                ui.add_space(3.0);
                if branches.is_empty() {
                    ui.label(
                        egui::RichText::new(t(language, "No local branches.", "没有本地分支。"))
                            .size(11.0)
                            .color(palette.faint),
                    );
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("header-branch-list")
                        .max_height(230.0)
                        .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                        .show_rows(ui, 27.0, branches.len(), |ui, rows| {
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
                if new_branch_row(ui, icons, palette, language) {
                    open_new_branch = true;
                    close = true;
                }
            },
        );
        if close || out.close {
            open = false;
        }
        self.open = open;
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
        if result.is_ok() {
            self.new_branch.clear();
            self.new_branch_open = false;
            self.new_branch_focus = false;
        } else {
            self.new_branch_focus = self.new_branch_open;
        }
        Some(result)
    }
}

fn new_branch_row(ui: &mut Ui, icons: &mut IconCache, palette: Palette, language: Language) -> bool {
    let ctx = ui.ctx().clone();
    let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 27.0), Sense::click());
    if response.hovered() || response.has_focus() {
        wash(&ui.painter().clone(), rect, 6.0, palette.hover);
    }
    icons.paint(
        &ctx,
        &ui.painter().clone(),
        "plus",
        Rect::from_center_size(Pos2::new(rect.left() + 15.0, rect.center().y), Vec2::splat(14.0)),
        palette.muted,
    );
    let label = truncated_line(
        &ctx,
        t(language, "New branch", "新建分支"),
        FontId::new(12.0, fonts::regular()),
        palette.ink,
        (rect.width() - 34.0).max(20.0),
    );
    paint_galley_midline_centered(&ui.painter().clone(), rect.left() + 28.0, rect.center().y, label);
    let clicked = response.clicked();
    response.on_hover_cursor(CursorIcon::PointingHand);
    clicked
}

fn branch_row(ui: &mut Ui, icons: &mut IconCache, branch: &str, current: bool, palette: Palette) -> bool {
    let ctx = ui.ctx().clone();
    let (rect, response) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 27.0), Sense::click());
    if response.hovered() {
        wash(&ui.painter().clone(), rect, 6.0, palette.hover);
    }
    icons.paint(
        &ctx,
        &ui.painter().clone(),
        if current { "check" } else { "gitbranch" },
        Rect::from_center_size(Pos2::new(rect.left() + 15.0, rect.center().y), Vec2::splat(14.0)),
        if current { palette.ink } else { palette.muted },
    );
    let galley = truncated_line(
        &ctx,
        branch,
        FontId::new(
            12.0,
            if current {
                fonts::named(fonts::SEMIBOLD)
            } else {
                fonts::regular()
            },
        ),
        palette.ink,
        (rect.width() - 34.0).max(20.0),
    );
    paint_galley_midline_centered(ui.painter(), rect.left() + 28.0, rect.center().y, galley);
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
        let root = std::env::temp_dir().join(format!("barehand-branch-chip-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        git_panel::invalidate(&root);
        std::fs::create_dir_all(&root).unwrap();
        git(&root, &["init"]).ok()?;
        git(&root, &["config", "user.email", "test@example.com"]).ok()?;
        git(&root, &["config", "user.name", "Test User"]).ok()?;
        git(&root, &["commit", "--allow-empty", "-m", "first"]).ok()?;
        Some(root)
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
