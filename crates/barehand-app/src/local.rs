//! Fiatlux configuration and discovery shared by the desktop and explicit local delegate.
use std::io;
use std::path::{Path, PathBuf};

use barehand_core::config::{read_settings, settings_bytes};
use barehand_core::paths::Paths;
use fiatlux::catalog::{self, Catalog, Model};
use serde::{Deserialize, Serialize};

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Attention {
    #[default]
    Q4_0,
    Q8_0,
    Full,
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Preferences {
    pub model_path: String,
    pub skel_path: String,
    pub npu: bool,
    pub default_model: PathBuf,
    pub effort: Option<String>,
    pub attention: Attention,
    pub side_chat: bool,
    pub auto_titles: bool,
}

impl Preferences {
    pub fn read(paths: &Paths) -> barehand_core::Result<Self> {
        read_settings(&paths.root().join("fiatlux.json")).map(|(prefs, _)| prefs)
    }

    pub fn save(&self, paths: &Paths) -> io::Result<()> {
        let bytes = settings_bytes(self).map_err(io::Error::other)?;
        barehand_core::paths::atomic_write(&paths.root().join("fiatlux.json"), &bytes)
    }

    pub fn default_in<'a>(&self, models: &'a [Model]) -> Option<&'a Model> {
        models
            .iter()
            .find(|m| m.path == self.default_model)
            .or_else(|| models.first())
    }

    pub fn effort_for(&self, model: &Model) -> &'static str {
        model
            .efforts
            .iter()
            .copied()
            .find(|e| Some(*e) == self.effort.as_deref())
            .unwrap_or(model.default_effort)
    }
}

pub fn folder(paths: &Paths, value: &str, subdir: &str) -> String {
    let value = value.trim().trim_matches('"');
    if value.is_empty() {
        paths.root().join(subdir).to_string_lossy().into_owned()
    } else {
        value.to_owned()
    }
}

pub fn scan(folder: &Path, cancelled: impl Fn() -> bool) -> io::Result<Catalog> {
    if !folder.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // Use the same canonical identity for favourites, saved defaults and split files.
    let resolved = folder.canonicalize()?;
    let root = resolved
        .to_str()
        .and_then(|s| s.strip_prefix(r"\\?\"))
        .map(Path::new)
        .filter(|p| p.is_absolute())
        .unwrap_or(&resolved);
    catalog::scan(root, cancelled)
}
