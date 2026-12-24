//! The conversation header's Git branch chip and its switch/create menu.

use std::path::{Path, PathBuf};

use barehand_ui::fonts;
use barehand_ui::icons::IconCache;
use barehand_ui::theme::Palette;
use barehand_ui::widgets::{layout_text, paint_galley, paint_galley_midline_centered, truncated_line, wash};
use egui::{Context, CursorIcon, FontId, Id, Pos2, Rect, Response, Sense, Ui, Vec2};

use crate::gui::background::{Queue, Slot};
use crate::gui::git_panel::{self, GitCatalog, git};

pub(super) const CHIP_WIDTH: f32 = 132.0;

#[derive(Default)]
pub(super) struct BranchChip {
    cwd: Option<PathBuf>,
    root: Option<PathBuf>,
    branch: String,
    branches: Vec<String>,
    error: Option<String>,
    open: bool,
    pub(super) new_branch: String,
    pub(super) new_branch_open: bool,
    pub(super) new_branch_focus: bool,
    /// The probe asked for and not yet taken.
    pending: Slot<GitCatalog>,
    /// The folder and probe generation the visible catalogue was asked for, or is being asked for.
    asked: Option<(Option<PathBuf>, u64)>,
}

impl BranchChip {
    /// Follow the conversation's working folder, and any repository change made elsewhere in the
    /// window, without reading Git on the frame: a probe runs on the workbench's worker and the
    /// chip appears, or changes, when it lands.
    pub(super) fn ensure(&mut self, cwd: Option<&Path>, queue: Option<&mut Queue>) {
        if let Some(catalog) = self.pending.take() {
            self.apply(catalog);
        }
        let key = (cwd.map(Path::to_path_buf), git_panel::probe_generation());
        if self.asked.as_ref() == Some(&key) {
            return;
        }
        let folder_changed = self.cwd != key.0;
        self.cwd = key.0.clone();
        self.asked = Some(key);
        if folder_changed {
            self.error = None;
            self.root = None;
            self.branch.clear();
            self.branches.clear();
        }
        self.pending = Slot::empty();
        if let Some(cwd) = self.cwd.clone() {
            match queue {
                Some(queue) => {
                    let land = self.pending.fill();
                    queue.push(Box::new(move || land(git_panel::probe(&cwd))));
                }
                // Without the worker the answer is still owed; read it here rather than never show it.
                None => self.apply(git_panel::probe(&cwd)),
            }
        }
    }

    fn apply(&mut self, catalog: GitCatalog) {
        self.root = catalog.root.clone();
        self.branch = catalog.branch.clone();
        self.branches = catalog.branches();
    }

    /// Read the repository now. The header chip used to spawn four `git` processes of its own for
    /// this; it now reads the same cached probe the Git tab does. Opening the menu and switching
    /// or creating a branch are the person's own actions, so they stay synchronous.
    pub(super) fn refresh(&mut self) {
        self.asked = Some((self.cwd.clone(), git_panel::probe_generation()));
        self.error = None;
        self.root = None;
        self.branch.clear();
        self.branches.clear();
        let Some(cwd) = self.cwd.as_deref() else {
            return;
        };
        let catalog = git_panel::probe(cwd);
        self.apply(catalog);
    }

    pub(super) fn visible(&self) -> bool {
        self.root.is_some()
    }

    pub(super) fn toggle(&mut self) {
        if self.open {
            self.open = false;
        } else {
            self.refresh();
            self.new_branch.clear();
            self.open = true;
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
            let galley = truncated_line(
                ctx,
                label,
                FontId::new(12.0, fonts::regular()),
                palette.soft,
                (rect.width() - 46.0).max(0.0),
            );
            paint_galley_midline_centered(painter, rect.left() + 27.0, rect.center().y, galley);
            icons.paint(
                ctx,
                painter,
                "down",
                Rect::from_center_size(Pos2::new(rect.right() - 12.0, rect.center().y), Vec2::splat(11.0)),
                palette.faint,
            );
        }
        response.on_hover_cursor(CursorIcon::PointingHand).on_hover_text(label)
    }

    /// Draw the popup under the chip. Returns whether the branch changed, so the Git panel and
    /// the branch list can refresh.
    pub(super) fn menu(
        &mut self,
        ui: &mut Ui,
        response: &Response,
        ctx: &Context,
        icons: &mut IconCache,
        palette: Palette,
    ) -> bool {
        if !self.open {
            return false;
        }
        let mut open = self.open;
        let mut close = false;
        let mut switch_to: Option<String> = None;
        let mut open_new_branch = false;
        let branches = self.branches.clone();
        let current = self.branch.clone();
        let error = self.error.clone();
        let root_name = self
            .root
            .as_ref()
            .and_then(|root| root.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Repository".to_owned());
        let frame = egui::Frame::popup(ui.style())
            .fill(palette.raised)
            .stroke(egui::Stroke::new(1.0, palette.hair))
            .corner_radius(10.0)
            .inner_margin(egui::Margin::same(7));
        egui::Popup::from_response(response)
            .align(egui::RectAlign::TOP_END)
            .gap(6.0)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .open_bool(&mut open)
            .width(300.0)
            .frame(frame)
            .layout(egui::Layout::top_down(egui::Align::Min))
            .show(|ui| {
                ui.label(egui::RichText::new(root_name).size(11.0).color(palette.muted));
                if let Some(error) = &error {
                    ui.add(egui::Label::new(egui::RichText::new(error).size(11.0).color(palette.red)).wrap());
                }
                ui.add_space(3.0);
                if branches.is_empty() {
                    ui.label(
                        egui::RichText::new("No local branches.")
                            .size(11.0)
                            .color(palette.faint),
                    );
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("header-branch-list")
                        .max_height(230.0)
                        .scroll_bar_visibility(barehand_ui::widgets::scroll_bar_visibility(ui.ctx()))
                        .show(ui, |ui| {
                            for branch in &branches {
                                let is_current = branch == &current;
                                if branch_row(ui, icons, branch, is_current, palette) && !is_current {
                                    switch_to = Some(branch.clone());
                                    close = true;
                                }
                            }
                        });
                }
                ui.add_space(2.0);
                if new_branch_row(ui, icons, palette) {
                    open_new_branch = true;
                    close = true;
                }

            });
        self.open = if close { false } else { open };
        if open_new_branch {
            self.new_branch.clear();
            self.new_branch_focus = true;
            self.new_branch_open = true;
        }
        let mut changed = false;
        if let Some(branch) = switch_to {
            changed = self.switch(&branch);
        }
        if changed {
            self.refresh();
        } else if self.error.is_some() {
            self.open = true;
        }
        if !close && self.open {
            ctx.request_repaint();
        }
        changed
    }

    fn switch(&mut self, branch: &str) -> bool {
        let Some(root) = self.root.clone() else {
            self.error = Some("No Git repository in this folder.".to_owned());
            return false;
        };
        match git(&root, &["switch", branch]) {
            Ok(_) => {
                self.new_branch.clear();
                self.open = false;
                git_panel::invalidate(&root);
                self.refresh();
                true
            }
            Err(error) => {
                self.error = Some(error);
                false
            }
        }
    }

    /// Validate and create the branch named in the standalone sheet. The sheet keeps its input
    /// after a failure; a successful creation closes it and refreshes the branch catalogue.
    pub(super) fn create_branch(&mut self) -> Result<(), String> {
        let Some(root) = self.root.clone() else {
            return Err("No Git repository in this folder.".to_owned());
        };
        let branch = self.new_branch.trim().to_owned();
        if branch.is_empty() || branch.starts_with('-') {
            return Err("Enter a branch name.".to_owned());
        }
        if git(&root, &["check-ref-format", "--branch", &branch]).is_err() {
            return Err("That is not a valid branch name.".to_owned());
        }
        match git(&root, &["switch", "-c", &branch]) {
            Ok(_) => {
                self.new_branch.clear();
                self.open = false;
                self.new_branch_open = false;
                git_panel::invalidate(&root);
                self.refresh();
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
}

fn new_branch_row(ui: &mut Ui, icons: &mut IconCache, palette: Palette) -> bool {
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
    let label = layout_text(
        &ctx,
        "New branch",
        FontId::new(12.0, fonts::regular()),
        palette.ink,
        (rect.width() - 34.0).max(20.0),
        Some(18.0),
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
    let galley = layout_text(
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
        Some(18.0),
    );
    paint_galley(
        &ui.painter().clone(),
        Pos2::new(rect.left() + 28.0, rect.top() + 5.0),
        galley,
    );
    let clicked = response.clicked();
    response.on_hover_cursor(CursorIcon::PointingHand);
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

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
        chip.ensure(Some(&root), None);
        assert!(chip.visible());
        let initial = chip.branch.clone();
        assert!(!initial.is_empty());
        assert!(chip.branches.contains(&initial));
        chip.new_branch = "feature/header".into();
        assert!(chip.create_branch().is_ok());
        assert_eq!(chip.branch, "feature/header");
        assert!(chip.switch(&initial));
        assert_eq!(chip.branch, initial);
        assert!(chip.branches.contains(&"feature/header".to_owned()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        chip.ensure(Some(&root.join("src")), None);
        assert_eq!(chip.branch, initial);
        chip.new_branch = "-bad".into();
        assert!(chip.create_branch().is_err());
        let _ = std::fs::remove_dir_all(root);
    }
}
