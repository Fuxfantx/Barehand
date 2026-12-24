//! Recovery and health for the settings file.
//!
//! The GUI keeps the last readable `config.json` as `config.backup.json`. At startup an
//! unreadable file is moved aside instead of being overwritten; the backup is restored when it
//! still parses, and otherwise the app starts with defaults but keeps the broken file for
//! inspection.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use barehand_core::config::Config;
use barehand_core::paths::{Paths, atomic_write};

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

/// Load the GUI settings, preserving an unreadable file and restoring the last backup when
/// possible.
pub(crate) fn load(paths: &Paths) -> (Config, Option<Recovery>) {
    match Config::load(paths) {
        Ok(config) => {
            let _ = refresh_backup(paths);
            (config, None)
        }
        Err(error) => {
            let quarantine = preserve_unreadable(paths);
            let mut used_backup = false;
            let mut config = Config::default();
            let mut restore_error = None;
            if let Some(backup) = read_backup(paths) {
                config = backup;
                used_backup = true;
                // Make the backup the active file again, so a later restart does not need to
                // recover it a second time.
                match config.save(paths) {
                    Ok(()) => {
                        let _ = refresh_backup(paths);
                    }
                    Err(error) => restore_error = Some(error.to_string()),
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
            )
        }
    }
}

/// Persist the settings and refresh the backup used by the next startup.
pub(crate) fn save(config: &Config, paths: &Paths) -> barehand_core::Result<()> {
    config.save(paths)?;
    let _ = refresh_backup(paths);
    Ok(())
}

fn refresh_backup(paths: &Paths) -> std::io::Result<()> {
    let bytes = std::fs::read(paths.config_file())?;
    atomic_write(&backup_file(paths), &bytes)
}

fn read_backup(paths: &Paths) -> Option<Config> {
    let bytes = std::fs::read(backup_file(paths)).ok()?;
    let mut config: Config = serde_json::from_slice(&bytes).ok()?;
    config.clamp();
    Some(config)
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
    fn saving_refreshes_the_backup() {
        let paths = temp_paths("save");
        let config = Config {
            editor: "zed".to_owned(),
            ..Config::default()
        };
        save(&config, &paths).expect("save settings");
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
        save(&config, &paths).expect("save settings");

        let broken = b"{ not valid settings ";
        std::fs::write(paths.config_file(), broken).expect("write broken settings");
        let (loaded, recovery) = load(&paths);
        let recovery = recovery.expect("recovery is reported");
        assert!(recovery.used_backup);
        assert_eq!(loaded.editor, "zed");
        let preserved = recovery.quarantine.expect("unreadable file is preserved");
        assert_eq!(std::fs::read(&preserved).expect("read preserved file"), broken);
        assert_eq!(Config::load(&paths).expect("load restored settings").editor, "zed");

        let (again, recovery) = load(&paths);
        assert!(recovery.is_none());
        assert_eq!(again.editor, "zed");
        cleanup(&paths);
    }

    #[test]
    fn without_a_backup_an_unreadable_config_falls_back_to_defaults() {
        let paths = temp_paths("defaults");
        let broken = b"not json";
        std::fs::write(paths.config_file(), broken).expect("write broken settings");
        let (loaded, recovery) = load(&paths);
        let recovery = recovery.expect("recovery is reported");
        assert!(!recovery.used_backup);
        assert_eq!(loaded, Config::default());
        let preserved = recovery.quarantine.expect("unreadable file is preserved");
        assert_eq!(std::fs::read(&preserved).expect("read preserved file"), broken);
        assert!(!backup_file(&paths).exists());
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
        let (loaded, recovery) = load(&paths);
        assert!(recovery.is_none());
        assert_eq!(loaded.editor, "windsurf");
        assert!(backup_file(&paths).is_file());
        cleanup(&paths);
    }
}
