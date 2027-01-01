//! The opt-in catalogue lives outside provider connections. Local choices are draft overlays:
//! never put one into a remote session's saved reference, queue or connection settings.
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::TryRecvError;
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use std::time::{Duration, Instant};

use egui::Context;
use fiatlux::catalog::{self, Catalog, Model};
use serde::{Deserialize, Serialize};

use super::{
    App, ChipInfo, PendingPickerModel,
    model_picker::{self, PickerModel},
};
use crate::gui::background::Worker;

// A slash is not legal in connection IDs. Reserve this namespace exclusively for the
// picker and its UI favourites. It never becomes a connection or a session provider.
pub(super) const LOCAL: &str = "/fiatlux";

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Attention {
    #[default]
    Q4_0,
    Q8_0,
    Full,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Preferences {
    pub model_path: String,
    pub skel_path: String,
    pub npu: bool,
    pub default_model: PathBuf,
    pub effort: Option<String>,
    pub attention: Attention,
    pub side_chat: bool,
    pub auto_titles: bool,
}

#[derive(Default)]
pub(super) struct LocalModels {
    pub prefs: Preferences,
    pub path_edit: String,
    pub models: Vec<Model>,
    pub skel_edit: String,
    pub snapdragon: bool,
    pub loading: LoadState,
    skel_due: Option<Instant>,
    pub revision: u64,
    scan: Option<Worker<io::Result<Catalog>>>,
    edits_due: Option<Instant>,
    picks: HashMap<String, PendingPickerModel>,
}

#[derive(Default)]
pub(super) enum LoadState {
    #[default]
    Idle,
    Opening {
        path: PathBuf,
        progress: Arc<AtomicU8>,
        job: Worker<io::Result<catalog::LoadedModel>>,
    },
    Loaded(catalog::LoadedModel),
}

impl LoadState {
    fn path(&self) -> Option<&Path> {
        match self {
            Self::Idle => None,
            Self::Opening { path, .. } => Some(path),
            Self::Loaded(files) => Some(&files.model().path),
        }
    }
    pub fn percent(&self) -> Option<u8> {
        match self {
            Self::Opening { progress, .. } => Some(progress.load(Ordering::Relaxed).min(99)),
            _ => None,
        }
    }
}

impl LocalModels {
    pub fn default_model(&self) -> Option<&Model> {
        self.models
            .iter()
            .find(|m| m.path == self.prefs.default_model)
            .or_else(|| self.models.first())
    }

    fn find(&self, id: &str) -> Option<&Model> {
        self.models.iter().find(|m| m.path.to_str() == Some(id))
    }

    pub fn effort(&self, model: &Model) -> &'static str {
        model
            .efforts
            .iter()
            .copied()
            .find(|e| Some(*e) == self.prefs.effort.as_deref())
            .unwrap_or(model.default_effort)
    }

    pub fn reading(&self) -> bool {
        self.scan.is_some()
    }

    pub fn edit(&mut self, ctx: &Context, skel: bool) {
        let delay = Duration::from_millis(550);
        let due = Some(Instant::now() + delay);
        if skel {
            self.skel_due = due;
        } else {
            self.edits_due = due;
        }
        ctx.request_repaint_after(delay);
    }

    pub fn picker_models(&self) -> impl Iterator<Item = PickerModel> + '_ {
        self.models.iter().map(|m| PickerModel {
            provider: LOCAL.into(),
            model_id: m.path.to_string_lossy().into_owned(),
            label: m.name.clone(),
            service_name: m.quantization.into(),
            service_id: "qwen", // Both supported architectures belong to the Qwen family.
            efforts: m.efforts.iter().map(|s| (*s).into()).collect(),
        })
    }
}

impl App {
    fn local_settings_path(&self) -> PathBuf {
        self.paths.root().join("fiatlux.json")
    }

    fn local_path(&self, value: &str, subdir: &str) -> String {
        let value = value.trim().trim_matches('"');
        if value.is_empty() {
            self.paths.root().join(subdir).to_string_lossy().into_owned()
        } else {
            value.to_owned()
        }
    }

    pub(super) fn restore_local_models(&mut self, ctx: &Context) {
        let prefs = match std::fs::read(self.local_settings_path()) {
            Ok(bytes) => serde_json::from_slice::<Preferences>(&bytes).map_err(io::Error::other),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Preferences::default()),
            Err(e) => Err(e),
        };
        match prefs {
            Ok(prefs) => self.local.prefs = prefs,
            Err(error) => self.notice_with("Could not read Fiatlux preferences", "无法读取 Fiatlux 设置", error),
        }
        self.local.snapdragon = super::fiatlux_usage::snapdragon();
        self.local.prefs.model_path = self.local_path(&self.local.prefs.model_path, "models");
        self.local.prefs.skel_path = self.local_path(&self.local.prefs.skel_path, "skels");
        self.local.path_edit.clone_from(&self.local.prefs.model_path);
        self.local.skel_edit.clone_from(&self.local.prefs.skel_path);
        self.scan_local_models(ctx);
    }

    pub(super) fn save_skel_path(&mut self) {
        self.local.skel_due = None;
        let path = self.local_path(&self.local.skel_edit, "skels");
        self.local.skel_edit.clone_from(&path);
        if path != self.local.prefs.skel_path {
            self.local.prefs.skel_path = path;
            self.save_local_models();
        }
    }

    pub(super) fn save_local_models(&mut self) {
        self.local.revision = self.local.revision.wrapping_add(1);
        let result = serde_json::to_vec_pretty(&self.local.prefs)
            .map_err(io::Error::other)
            .and_then(|bytes| barehand_core::paths::atomic_write(&self.local_settings_path(), &bytes));
        if let Err(e) = result {
            self.notice_with("Could not save Fiatlux preferences", "无法保存 Fiatlux 设置", e);
        }
    }

    pub(super) fn finish_local_edits(&mut self) {
        self.save_skel_path();
        self.local.loading = LoadState::Idle;
        self.finish_model_path();
    }

    fn finish_model_path(&mut self) {
        self.local.edits_due = None;
        self.local.scan = None; // drop cancels and disconnects the previous generation
        let path = self.local_path(&self.local.path_edit, "models");
        self.local.path_edit.clone_from(&path);
        if path != self.local.prefs.model_path {
            self.local.prefs.model_path.clone_from(&path);
            self.save_local_models();
        }
    }

    pub(super) fn scan_local_models(&mut self, ctx: &Context) {
        self.finish_model_path();
        self.local.loading = LoadState::Idle;
        self.local.models.clear();
        self.local.revision = self.local.revision.wrapping_add(1);
        self.picker_catalogue = None;
        let folder = PathBuf::from(&self.local.prefs.model_path);
        let builtin = folder == self.paths.root().join("models");
        if !folder.is_absolute() {
            self.notice_l("Choose an absolute model folder.", "请选择模型目录的绝对路径。");
            return;
        }
        // An unpopulated built-in directory is the normal first-run state. Avoid
        // starting a scan or producing a toast on every launch in that case.
        if builtin && !folder.exists() {
            return;
        }
        match Worker::read(ctx, "fiatlux-catalog", move |cancel| {
            // Resolve aliases and Windows drive casing off the UI thread. Use that
            // identity for favourites; never use a display name as a file key.
            let resolved = folder.canonicalize()?;
            let root = resolved
                .to_str()
                .and_then(|s| s.strip_prefix(r"\\?\"))
                .map(Path::new)
                .filter(|p| p.is_absolute())
                .unwrap_or(&resolved);
            catalog::scan(root, || cancel.is_cancelled())
        }) {
            Ok(job) => {
                self.local.scan = Some(job);
            }
            Err(error) => self.notice_with("Model scan could not start", "无法开始扫描模型", error),
        }
    }

    pub(super) fn begin_local_load(&mut self, ctx: &Context) {
        let Some(model) = self.local_current().cloned() else {
            return;
        };
        if !matches!(self.local.loading, LoadState::Idle) {
            return;
        }
        let path = model.path.clone();
        let progress = Arc::new(AtomicU8::new(0));
        let counter = progress.clone();
        match Worker::read(ctx, "fiatlux-load", move |cancel| {
            catalog::load(
                &model,
                || cancel.is_cancelled(),
                |p| counter.store(p, Ordering::Relaxed),
            )
        }) {
            Ok(job) => self.local.loading = LoadState::Opening { path, job, progress },
            Err(e) => self.notice_with("Cannot start model loading", "无法开始加载模型", e),
        }
        ctx.request_repaint();
    }

    // Dropping the mailbox cancels the worker and any undelivered result. A previous
    // generation can never finish into a different model's slot, even after A → B → A.
    pub(super) fn sync_local_load(&mut self) {
        if let Some(path) = self.local.loading.path()
            && self.local_current().is_none_or(|m| m.path != path)
        {
            self.local.loading = LoadState::Idle;
        }
    }

    fn poll_local_load(&mut self, ctx: &Context) {
        self.sync_local_load();
        let LoadState::Opening { job, .. } = &self.local.loading else {
            return;
        };
        let result = match job.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(32));
                return;
            }
            Err(TryRecvError::Disconnected) => Err(io::Error::other("Fiatlux loader stopped")),
        };
        self.local.loading = match result {
            Ok(files) => LoadState::Loaded(files),
            Err(error) => {
                self.notice_with("Could not open this model", "无法打开此模型", error);
                LoadState::Idle
            }
        };
        ctx.request_repaint();
    }

    pub(super) fn poll_local_models(&mut self, ctx: &Context) {
        self.poll_local_load(ctx);
        if let Some(due) = self.local.skel_due {
            if due <= Instant::now() {
                self.save_skel_path();
            } else {
                ctx.request_repaint_after(due.saturating_duration_since(Instant::now()));
            }
        }
        if let Some(due) = self.local.edits_due {
            if due <= Instant::now() {
                self.scan_local_models(ctx);
            } else {
                ctx.request_repaint_after(due.saturating_duration_since(Instant::now()));
            }
        }
        let Some(job) = self.local.scan.as_ref() else {
            return;
        };
        let result = match job.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err(io::Error::other("Fiatlux scan stopped")),
        };
        self.local.scan = None;
        self.picker_catalogue = None;
        self.local.revision = self.local.revision.wrapping_add(1);
        match result {
            Ok(catalog) => {
                self.local.models = catalog.models;
                if catalog.partial {
                    self.notice_l("Some entries could not be scanned.", "部分目录或文件未能扫描。");
                } else if self.local.models.is_empty()
                    && Path::new(&self.local.prefs.model_path) != self.paths.root().join("models")
                {
                    self.notice_l("No supported GGUF models found.", "未找到支持的 GGUF 模型。");
                }
            }
            Err(error) => self.notice_with("Could not read the model folder", "无法读取模型目录", error),
        }
        ctx.request_repaint();
    }

    pub(super) fn local_pick(&self) -> Option<&PendingPickerModel> {
        self.local.picks.get(self.draft_id())
    }

    // Only fall back to a local default on a fresh draft with no remote model. A saved but
    // unavailable provider must stay unavailable until the person explicitly changes it.
    pub(super) fn uses_local_model(&self) -> bool {
        self.local_pick().is_some()
            || (self.view_new && !self.local.models.is_empty() && self.current_model().is_none())
    }

    pub(super) fn local_current(&self) -> Option<&Model> {
        self.local_pick()
            .and_then(|p| self.local.find(&p.model))
            .or_else(|| self.local.default_model())
    }

    pub(super) fn local_chip(&self) -> Option<ChipInfo> {
        let pick = self.local_pick();
        let model = self.local_current()?;
        let effort = pick
            .filter(|p| model.path.to_str() == Some(p.model.as_str()))
            .and_then(|p| p.effort.as_deref())
            .filter(|e| model.efforts.contains(e))
            .unwrap_or_else(|| self.local.effort(model));
        Some(ChipInfo {
            provider: LOCAL.into(),
            model: model.path.to_string_lossy().into_owned(),
            label: model.name.clone(),
            mark: model_picker::model_mark("", &model.name).or(Some("qwen")),
            initial: String::new(),
            efforts: model.efforts.iter().map(|e| (*e).into()).collect(),
            effort: Some(effort.into()),
            context_window: model.context,
            available: true,
        })
    }

    pub(super) fn stage_local_model(&mut self, id: &str, effort: Option<String>) {
        if let Some(model) = self.local.find(id) {
            self.pending_picker_model = Some(PendingPickerModel {
                provider: LOCAL.into(),
                model: id.to_owned(),
                effort: effort.or_else(|| Some(self.local.effort(model).into())),
            });
        }
    }

    pub(super) fn commit_local_pick(&mut self, pending: PendingPickerModel) {
        if self.current_preparing() {
            self.cancel_direct_prep();
        }
        self.local.picks.insert(self.draft_key(), pending);
        self.sync_local_load();
        self.local.revision = self.local.revision.wrapping_add(1);
    }

    pub(super) fn clear_local_pick(&mut self) {
        if self.local.picks.remove(&self.draft_key()).is_some() {
            self.sync_local_load();
            self.local.revision = self.local.revision.wrapping_add(1);
        }
    }

    pub(super) fn block_local_send(&mut self) -> bool {
        if !self.uses_local_model() {
            return false;
        }
        self.notice_l(
            "Fiatlux inference is not supported yet. Your draft was not sent.",
            "Fiatlux 暂不支持推理。草稿未发送。",
        );
        true
    }
}
