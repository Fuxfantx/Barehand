//! Where Barehand keeps its data.
//!
//! `BAREHAND_HOME` overrides the default `%USERPROFILE%\.barehand`; tests and headless runs use
//! it so they never touch a real profile. Session folders use a validated component from the
//! session id, so the id can never escape the sessions directory.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// The resolved data locations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    root: PathBuf,
}

impl Paths {
    /// Resolve the data directory. Creates nothing until [`Paths::ensure`] is called.
    pub fn discover() -> Self {
        if let Some(value) = std::env::var_os("BAREHAND_HOME")
            && !value.is_empty()
        {
            return Self {
                root: PathBuf::from(value),
            };
        }
        let home = std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            root: home.join(".barehand"),
        }
    }

    /// Use an explicit root, for tests and embedding.
    pub fn rooted(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The data root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `logs/` under the data root.
    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    /// `sessions/` under the data root.
    pub fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
    }

    /// `themes/` for imported theme files.
    pub fn themes_dir(&self) -> PathBuf {
        self.root.join("themes")
    }

    /// `models.cache.json`: providers' last fetched model lists.
    pub fn model_cache_file(&self) -> PathBuf {
        self.root.join("models.cache.json")
    }

    /// `config.json`.
    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.json")
    }

    /// A session directory, after validating the id.
    pub fn session_dir(&self, id: &str) -> Result<PathBuf> {
        if !is_safe_component(id) {
            return Err(Error::invalid(format!("invalid session id: {id:?}")));
        }
        Ok(self.sessions_dir().join(id))
    }

    /// Create the base directories. Safe to call repeatedly.
    pub fn ensure(&self) -> Result<()> {
        for dir in [self.root.clone(), self.sessions_dir(), self.logs_dir()] {
            std::fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
        }
        Ok(())
    }
}

/// True when `name` is one ordinary path component: no separators, drives, wildcards, reserved
/// device names, trailing dot/space, or over-long text.
pub fn is_safe_component(name: &str) -> bool {
    if name.is_empty() || name.chars().count() > 128 || name.ends_with('.') || name.ends_with(' ') {
        return false;
    }
    if name.starts_with('.') {
        return false;
    }
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
    {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "COM2" | "COM3" | "COM4" | "COM5" | "COM6" | "COM7"
            | "COM8" | "COM9" | "LPT1" | "LPT2" | "LPT3" | "LPT4" | "LPT5" | "LPT6" | "LPT7" | "LPT8"
            | "LPT9"
    )
}

/// Atomically replace `path` with `bytes`.
///
/// The temporary file is made in the same directory so the final rename is on one volume. A
/// reader polling the destination therefore sees either the previous complete document or the
/// new complete document, never a half-written one.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no file name"))?;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temp = parent.join(format!(
        ".{name}.{}.{}-{}.tmp",
        std::process::id(),
        nonce,
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&temp)?;
    let result = (|| {
        use std::io::Write;
        file.write_all(bytes)?;
        file.flush()?;
        // Durability matters for the editable transcript: a power loss must not leave a newer
        // directory entry pointing at data that was never written.
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

/// Create (or reopen) an append-only log such as the journal, positioned so the next record starts
/// its own line.
///
/// A file created here is durable before it can receive a record, so a power loss cannot leave a
/// journal that is "newer" than its own first event. An existing file is only examined at its tail:
/// a record a crash left without its newline is terminated, so it cannot swallow the next event.
pub fn create_append_log(path: &Path) -> std::io::Result<std::fs::File> {
    open_append_log(path, false)
}

/// Like [`create_append_log`], but while the returned handle is open no other handle may write,
/// truncate, rename or delete the file. The runtime uses this for a turn's journal so a model's
/// shell command cannot accidentally edit the append-only history.
pub fn create_append_log_protected(path: &Path) -> std::io::Result<std::fs::File> {
    open_append_log(path, true)
}

fn open_append_log(path: &Path, protected: bool) -> std::io::Result<std::fs::File> {
    use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).append(true);
    #[cfg(windows)]
    if protected {
        use std::os::windows::fs::OpenOptionsExt as _;
        // FILE_SHARE_READ only: readers (the GUI, search, export) keep working, but no second
        // writer can open the journal for the lifetime of this turn.
        options.share_mode(0x0000_0001);
    }
    #[cfg(not(windows))]
    let _ = protected;
    let mut file = options.open(path)?;
    let len = file.metadata()?.len();
    if len == 0 {
        file.sync_all()?;
        return Ok(file);
    }
    file.seek(SeekFrom::End(-1))?;
    let mut last = [0u8; 1];
    file.read_exact(&mut last)?;
    if last[0] != b'\n' {
        file.write_all(b"\n")?;
    }
    Ok(file)
}

/// Read UTF-8 text and reject a byte-order mark explicitly. PowerShell 5.1's `Out-File -Encoding
/// UTF8` writes one; a transcript carrying it is refused rather than silently rewritten.
pub fn read_utf8_no_bom(path: &Path) -> Result<String> {
    let bytes = std::fs::read(path).map_err(|e| Error::io(path, e))?;
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Err(Error::invalid(format!(
            "{} starts with a UTF-8 byte-order mark; rewrite it without a BOM",
            path.display()
        )));
    }
    String::from_utf8(bytes)
        .map_err(|_| Error::invalid(format!("{} is not valid UTF-8", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_atomic_replace_removes_its_temp_file() {
        let dir = std::env::temp_dir().join(format!("barehand-atomic-fail-{}", std::process::id()));
        let path = dir.join("occupied");
        std::fs::create_dir_all(&path).unwrap();
        assert!(atomic_write(&path, b"cannot replace a directory").is_err());
        assert!(path.is_dir());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn components_are_strict() {
        assert!(is_safe_component("s_20261215_abc"));
        assert!(!is_safe_component(""));
        assert!(!is_safe_component("a/b"));
        assert!(!is_safe_component(".."));
        assert!(!is_safe_component("CON"));
        assert!(!is_safe_component("name."));
        assert!(!is_safe_component("a?b"));
        assert!(!is_safe_component(".hidden"));
    }

    #[test]
    fn atomic_write_replaces_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("barehand-paths-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("file.json");
        atomic_write(&path, b"one").unwrap();
        atomic_write(&path, b"two").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
