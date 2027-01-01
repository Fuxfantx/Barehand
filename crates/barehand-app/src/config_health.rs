//! Recovery and health for the settings file.
//!
//! The GUI keeps the last readable `config.json` as `config.backup.json`. At startup an
//! unreadable file is moved aside instead of being overwritten; the backup is restored when it
//! still parses, and otherwise the app starts with defaults but keeps the broken file for
//! inspection.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::gui::shortcuts::KeyBindings;
use barehand_core::config::Config;
use barehand_core::paths::{Paths, atomic_write, read_replacing};

/// What happened when the GUI tried to read `config.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Recovery {
    /// The original read or parse error.
    pub(crate) reason: String,
    /// The unreadable file, when it could be moved or copied aside.
    pub(crate) quarantine: Option<PathBuf>,
    /// Whether the last readable backup was restored.
    pub(crate) used_backup: bool,
    /// When the restored settings could not be written back to `config.json`.
    pub(crate) restore_error: Option<String>,
}

/// The last readable settings file.
pub(crate) fn backup_file(paths: &Paths) -> PathBuf {
    paths.root().join("config.backup.json")
}

fn read_config(path: &Path) -> barehand_core::Result<(Config, Option<Vec<u8>>)> {
    let (mut config, bytes) = Config::load_snapshot(path)?;
    config.shortcuts = KeyBindings::from_config(&config.shortcuts).overrides();
    Ok((config, bytes))
}

fn refresh_backup(paths: &Paths, bytes: &[u8]) {
    let backup = backup_file(paths);
    if !read_replacing(&backup).is_ok_and(|previous| previous == bytes) {
        let _ = atomic_write(&backup, bytes);
    }
}

pub(crate) fn load(paths: &Paths) -> (Config, Option<Recovery>, Version) {
    match read_config(&paths.config_file()) {
        Ok((config, source)) => {
            let mut version = Version(source);
            if let Some(bytes) = version.0.as_deref()
                && let Ok(current) = config.snapshot(paths)
            {
                if current == bytes {
                    refresh_backup(paths, bytes);
                } else {
                    let _ = version.write(current, paths);
                }
            }
            (config, None, version)
        }
        Err(error) => {
            // Failing to open the file is not evidence that its bytes are corrupt.
            // Never quarantine or replace a valid profile after a sharing failure.
            let quarantine = match error {
                barehand_core::Error::Json { .. } => preserve_unreadable(paths),
                _ => None,
            };
            let mut used_backup = false;
            let mut config = Config::default();
            let mut restore_error = None;
            let mut version = Version::default();
            if let Ok((backup, Some(_))) = read_config(&backup_file(paths)) {
                config = backup;
                used_backup = true;
                // Do not overwrite an original that could not be preserved.
                if quarantine.is_some() {
                    restore_error = version.save(&config, paths).err().map(|error| error.to_string());
                } else {
                    restore_error = Some("The original file could not be preserved.".into());
                }
            }
            (
                config,
                Some(Recovery {
                    reason: error.to_string(),
                    quarantine,
                    used_backup,
                    restore_error,
                }),
                version,
            )
        }
    }
}

/// The serial writer owns the previous file while saving. Compare the actual bytes rather
/// than timestamps: editors can replace a file with a same-length document within one tick.
#[derive(Default)]
pub(crate) struct Version(Option<Vec<u8>>);

impl Version {
    pub(crate) fn save(&mut self, config: &Config, paths: &Paths) -> barehand_core::Result<()> {
        self.write(config.snapshot(paths)?, paths)
    }

    fn write(&mut self, bytes: Vec<u8>, paths: &Paths) -> barehand_core::Result<()> {
        let path = paths.config_file();
        let current = match read_replacing(&path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(barehand_core::Error::io(&path, error)),
        };
        if current != self.0 {
            return Err(barehand_core::Error::invalid(
                "config.json changed outside Barehand. Restart to use the external settings; they have not been overwritten.",
            ));
        }
        drop(current);
        if self.0.as_ref() == Some(&bytes) {
            refresh_backup(paths, &bytes);
            return Ok(());
        }
        atomic_write(&path, &bytes).map_err(|e| barehand_core::Error::io(&path, e))?;
        let _ = atomic_write(&backup_file(paths), &bytes);
        self.0 = Some(bytes);
        Ok(())
    }

    /// Exclusive creation keeps an existing settings file available for manual repair.
    pub(crate) fn prepare_editor(&mut self, paths: &Paths) -> std::io::Result<PathBuf> {
        use std::io::{Error, ErrorKind, Write};
        std::fs::create_dir_all(paths.root())?;
        let path = paths.config_file();
        match std::fs::File::create_new(&path) {
            Ok(mut file) => {
                let bytes = Config::default().snapshot(paths).map_err(Error::other)?;
                file.write_all(&bytes)?;
                self.0 = Some(bytes);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                if !std::fs::symlink_metadata(&path)?.is_file() {
                    return Err(Error::new(ErrorKind::InvalidInput, "config.json is not a regular file"));
                }
            }
            Err(error) => return Err(error),
        }
        Ok(path)
    }
}

/// Move the unreadable file aside. A rename keeps the original bytes; if that is unavailable a
/// copy is still better than letting the next save overwrite them.
fn preserve_unreadable(paths: &Paths) -> Option<PathBuf> {
    let source = paths.config_file();
    if !source.is_file() {
        return None;
    }
    for attempt in 0..100u32 {
        let target = quarantine_file(paths, attempt);
        if target.exists() {
            continue;
        }
        if std::fs::rename(&source, &target).is_ok() {
            return Some(target);
        }
        if std::fs::copy(&source, &target).is_ok() {
            return Some(target);
        }
        return None;
    }
    None
}

fn quarantine_file(paths: &Paths, attempt: u32) -> PathBuf {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let name = if attempt == 0 {
        format!("config.invalid-{now}.json")
    } else {
        format!("config.invalid-{now}-{attempt}.json")
    };
    paths.root().join(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_paths(tag: &str) -> Paths {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!("barehand-config-health-{tag}-{}-{nonce}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("temp root");
        Paths::rooted(root)
    }

    fn cleanup(paths: &Paths) {
        let _ = std::fs::remove_dir_all(paths.root());
    }

    #[test]
    fn editor_creates_a_missing_profile_but_never_replaces_a_file_in_need_of_repair() {
        let parent = temp_paths("editor");
        let paths = Paths::rooted(parent.root().join("new"));
        let mut version = Version::default();
        let path = version.prepare_editor(&paths).unwrap();
        assert_eq!(
            std::fs::read(&path).unwrap(),
            Config::default().snapshot(&paths).unwrap()
        );
        std::fs::write(&path, b"{unfinished").unwrap();
        assert_eq!(version.prepare_editor(&paths).unwrap(), path);
        assert!(version.save(&Config::default(), &paths).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"{unfinished");
        cleanup(&parent);
    }

    #[cfg(windows)]
    #[test]
    fn transient_sharing_failure_does_not_trigger_recovery() {
        use std::os::windows::fs::OpenOptionsExt;
        let paths = temp_paths("busy");
        std::fs::write(paths.config_file(), br#"{"editor":"fresh"}"#).unwrap();
        let lock = std::fs::File::options()
            .read(true)
            .share_mode(0)
            .open(paths.config_file())
            .unwrap();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(12));
                drop(lock);
            });
            let (config, recovery, _) = load(&paths);
            assert!(recovery.is_none());
            assert_eq!(config.editor, "fresh");
        });
        cleanup(&paths);
    }

    #[test]
    fn saving_refreshes_the_backup() {
        let paths = temp_paths("save");
        let config = Config {
            editor: "zed".to_owned(),
            ..Config::default()
        };
        Version::default().save(&config, &paths).expect("save settings");
        assert!(paths.config_file().is_file());
        assert!(backup_file(&paths).is_file());
        assert_eq!(Config::load(&paths).expect("load settings").editor, "zed");
        cleanup(&paths);
    }

    #[test]
    fn an_unreadable_config_is_preserved_and_restored_from_backup() {
        let paths = temp_paths("recover");
        let config = Config {
            editor: "zed".to_owned(),
            ..Config::default()
        };
        Version::default().save(&config, &paths).expect("save settings");

        let broken = b"{ not valid settings ";
        std::fs::write(paths.config_file(), broken).expect("write broken settings");
        let (loaded, recovery, _) = load(&paths);
        let recovery = recovery.expect("recovery is reported");
        assert!(recovery.used_backup);
        assert_eq!(loaded.editor, "zed");
        let preserved = recovery.quarantine.expect("unreadable file is preserved");
        assert_eq!(std::fs::read(&preserved).expect("read preserved file"), broken);
        assert_eq!(Config::load(&paths).expect("load restored settings").editor, "zed");

        let (again, recovery, _) = load(&paths);
        assert!(recovery.is_none());
        assert_eq!(again.editor, "zed");
        cleanup(&paths);
    }

    #[test]
    fn without_a_backup_an_unreadable_config_falls_back_to_defaults() {
        let paths = temp_paths("defaults");
        let broken = b"not json";
        std::fs::write(paths.config_file(), broken).expect("write broken settings");
        let (loaded, recovery, _) = load(&paths);
        let recovery = recovery.expect("recovery is reported");
        assert!(!recovery.used_backup);
        assert_eq!(loaded, Config::default());
        let preserved = recovery.quarantine.expect("unreadable file is preserved");
        assert_eq!(std::fs::read(&preserved).expect("read preserved file"), broken);
        assert!(!backup_file(&paths).exists());
        cleanup(&paths);
    }

    #[test]
    fn a_current_backup_is_not_rewritten_on_startup() {
        let paths = temp_paths("unchanged-backup");
        Version::default().save(&Config::default(), &paths).unwrap();
        let path = backup_file(&paths);
        let stamp = UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        assert!(load(&paths).1.is_none());
        assert_eq!(std::fs::metadata(path).unwrap().modified().unwrap(), stamp);
        cleanup(&paths);
    }

    #[test]
    fn startup_prunes_unknown_settings_and_writes_defaults_once() {
        let paths = temp_paths("normalize");
        std::fs::create_dir_all(paths.root()).unwrap();
        let path = paths.config_file();
        std::fs::write(
            &path,
            br#"{
            "extra": 1, "editor":"zed", "window":{"unknown":1},
            "last_session":"unused", "last_folder":"unused", "notify_on_finish":true,
            "projects":[{}, {"path":"C:\\src\\demo"}],
            "connections":{"work":{"models":[{"id":"x","reasoning":true,"efforts":["high"]}],
                "extra_request":{"reasoning":{"summary":"auto"}}}},
            "shortcuts":{"unknown":"Ctrl+T", "menubar":"Alt+B"},
            "mcp_servers":{"demo":{"command":"test", "env":{"custom":"1"}}}
        }"#,
        )
        .unwrap();
        let (cfg, recovery, mut version) = load(&paths);
        assert!(recovery.is_none());
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes, std::fs::read(backup_file(&paths)).unwrap());
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(json.get("extra").is_none() && json["window"].get("unknown").is_none());
        assert_eq!(json["shortcuts"], serde_json::json!({"menubar":"Alt+B"}));
        for key in ["last_session", "last_folder", "notify_on_finish"] {
            assert!(json.get(key).is_none());
        }
        assert_eq!(cfg.projects.len(), 1);
        assert_eq!(cfg.projects[0].name, "demo");
        let work = &json["connections"]["work"];
        let model = &work["models"][0];
        assert!(model.get("reasoning").is_none());
        assert_eq!(model["delegate_allowed"], true);
        assert_eq!(model["efforts"][0], "high");
        assert_eq!(work["extra_request"]["reasoning"]["summary"], "auto");
        assert_eq!(json["menubar_limits"]["sessions"], 6);
        assert_eq!(json["mcp_servers"]["demo"]["env"]["custom"], "1");
        assert_eq!(cfg.editor, "zed");
        version.save(&cfg, &paths).unwrap();
        std::fs::write(&path, b"{}").unwrap();
        assert!(version.save(&cfg, &paths).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"{}");
        cleanup(&paths);
    }

    #[test]
    fn restored_settings_and_backup_share_the_current_schema() {
        let paths = temp_paths("repair");
        std::fs::write(paths.config_file(), b"{").unwrap();
        std::fs::write(
            backup_file(&paths),
            br#"{
            "obsolete":true,"shortcuts":{"gone":"Alt+W"},"window":{"width":1},"notifications":{"toast":false}
        }"#,
        )
        .unwrap();
        let (cfg, recovery, _) = load(&paths);
        assert!(recovery.unwrap().used_backup);
        assert_eq!(cfg.window.width, 420);
        assert!(cfg.shortcuts.is_empty());
        assert!(!cfg.notifications.toast && cfg.notifications.taskbar_flash);
        let bytes = cfg.snapshot(&paths).unwrap();
        assert_eq!(std::fs::read(paths.config_file()).unwrap(), bytes);
        assert_eq!(std::fs::read(backup_file(&paths)).unwrap(), bytes);
        cleanup(&paths);
    }

    #[test]
    fn a_valid_startup_refreshes_a_missing_backup() {
        let paths = temp_paths("startup-backup");
        let config = Config {
            editor: "windsurf".to_owned(),
            ..Config::default()
        };
        config.save(&paths).expect("write settings");
        let _ = std::fs::remove_file(backup_file(&paths));
        let (loaded, recovery, _) = load(&paths);
        assert!(recovery.is_none());
        assert_eq!(loaded.editor, "windsurf");
        assert!(backup_file(&paths).is_file());
        cleanup(&paths);
    }
}
