//! Where Barehand keeps its data.
//!
//! `BAREHAND_HOME` overrides the default `%USERPROFILE%\.barehand`; tests and headless runs use
//! it so they never touch a real profile. Session folders use a validated component from the
//! session id, so the id can never escape the sessions directory.

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// The resolved data locations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    root: PathBuf,
}

impl Paths {
    /// Resolve the data directory. Does not touch the filesystem.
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

    /// Deleted sessions, separate from their optional workspaces.
    pub fn trash_dir(&self) -> PathBuf {
        self.root.join("trash")
    }

    /// `sessions/` under the data root.
    pub fn sessions_dir(&self) -> PathBuf {
        self.root.join("sessions")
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
}

/// A new profile may not have this folder yet. Other errors must not look like an empty list.
pub fn entries(path: &Path) -> io::Result<impl Iterator<Item = io::Result<std::fs::DirEntry>> + use<>> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => Some(entries),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    Ok(entries.into_iter().flatten())
}

/// True when `name` is one ordinary path component: no separators, drives, wildcards, reserved
/// device names, trailing dot/space, or over-long text.
pub fn is_safe_component(name: &str) -> bool {
    !name.starts_with('.') && name.chars().nth(128).is_none() && is_file_name(name)
}

/// One ordinary Windows filename, independent of the stricter session ID limits.
pub fn is_file_name(name: &str) -> bool {
    if name.is_empty() || name.ends_with(['.', ' ']) {
        return false;
    }
    if name
        .chars()
        .any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'))
    {
        return false;
    }
    let stem = name
        .split_once('.')
        .map_or(name, |(stem, _)| stem)
        .trim_end_matches(' ');
    if ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"]
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        return false;
    }
    // Win32 also recognizes the superscript digits in COM¹/LPT² as device names.
    !stem.split_at_checked(3).is_some_and(|(kind, number)| {
        (kind.eq_ignore_ascii_case("COM") || kind.eq_ignore_ascii_case("LPT"))
            && matches!(number.as_bytes(), [b'1'..=b'9'] | [0xc2, 0xb9 | 0xb2 | 0xb3])
    })
}

// Windows can also report ACCESS_DENIED (5) on a blocked rename or while
// opening its replacement. Don't delay ordinary permission failures elsewhere.
fn retry_busy<T>(retry_denied: bool, mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for delay in [4, 8, 16, 32, 64, 128] {
        match op() {
            Err(e) if matches!(e.raw_os_error(), Some(32 | 33)) || (retry_denied && e.raw_os_error() == Some(5)) => {
                std::thread::sleep(std::time::Duration::from_millis(delay));
            }
            result => return result,
        }
    }
    op()
}

/// Only retry sharing/lock violations on an operation safe to repeat.
pub fn retry_file_busy<T>(op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    retry_busy(false, op)
}

/// Read a settings file that another instance may be atomically replacing.
/// Retry only transient Windows errors, never a missing file or a parse error.
pub fn read_replacing(path: &Path) -> io::Result<Vec<u8>> {
    retry_busy(true, || std::fs::read(path))
}

pub(crate) fn rename_dir(from: &Path, to: &Path) -> Result<()> {
    retry_busy(true, || std::fs::rename(from, to)).map_err(|error| Error::io(from, error))
}

/// Open a reader with the default read/write/delete sharing while a session is live.
pub fn open_reader(path: &Path) -> io::Result<std::fs::File> {
    retry_file_busy(|| std::fs::File::open(path))
}

/// Stream a complete file into a sibling, then atomically publish it. The encoder
/// must finish any buffering it owns before returning.
pub fn atomic_write_with(path: &Path, encode: impl FnOnce(&mut std::fs::File) -> io::Result<()>) -> io::Result<()> {
    PendingReplace::encode(path, true, encode)?.commit()
}

/// Atomically replace `path` with `bytes`.
///
/// The temporary file is made in the same directory so the final rename is on one volume. A
/// reader polling the destination therefore sees either the previous complete document or the
/// new complete document, never a half-written one.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_with(path, |file| file.write_all(bytes))
}

/// As [`atomic_write`], but never recreate a folder deleted while a save was pending.
pub fn atomic_replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    PendingReplace::stage(path, bytes)?.commit()
}

/// Copy using the OS's file-copy semantics without exposing partial data or truncating a
/// previous destination on failure. The parent must already exist.
pub fn atomic_copy(source: &Path, destination: &Path) -> io::Result<()> {
    let (pending, file) = PendingReplace::reserve(destination, false)?;
    drop(file);
    std::fs::copy(source, &pending.temp)?;
    pending.commit()
}

fn revision(path: &Path) -> Option<(std::time::SystemTime, std::time::SystemTime, u64)> {
    let file = std::fs::metadata(path).ok()?;
    Some((file.created().ok()?, file.modified().ok()?, file.len()))
}

/// A prepared sibling file. Dropping without committing leaves the destination alone.
pub struct PendingReplace<'a> {
    path: &'a Path,
    temp: PathBuf,
}

impl<'a> PendingReplace<'a> {
    fn reserve(path: &'a Path, create_parent: bool) -> io::Result<(Self, std::fs::File)> {
        if path.file_name().is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path has no file name",
            ));
        }
        let temp = temp_sibling(path);
        let file = match std::fs::File::create_new(&temp) {
            Err(e) if create_parent && e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::File::create_new(&temp)?
            }
            result => result?,
        };
        Ok((Self { path, temp }, file))
    }

    fn encode(
        path: &'a Path,
        create_parent: bool,
        encode: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
    ) -> io::Result<Self> {
        let (pending, mut file) = Self::reserve(path, create_parent)?;
        encode(&mut file)?;
        file.sync_all()?;
        Ok(pending)
    }

    /// Write and flush all bytes before an operation that must not start on a full disk.
    pub fn stage(path: &'a Path, bytes: &[u8]) -> io::Result<Self> {
        Self::encode(path, false, |file| file.write_all(bytes))
    }

    /// Stream a large replacement without materializing a second full copy in memory.
    pub fn stage_stream(path: &'a Path, write: impl FnOnce(&mut dyn io::Write) -> io::Result<()>) -> io::Result<Self> {
        Self::encode(path, false, |file| {
            let mut output = io::BufWriter::new(file);
            write(&mut output)?;
            output.flush()
        })
    }

    /// Inspect the exact revision about to be published, without racing a second
    /// replacement of the destination after commit.
    pub fn open_staged(&self) -> io::Result<std::fs::File> {
        open_reader(&self.temp)
    }

    /// Link only an immutable, already durable source. The parent must exist.
    pub(crate) fn link(path: &'a Path, source: &Path) -> io::Result<Self> {
        let temp = temp_sibling(path);
        std::fs::hard_link(source, &temp)?;
        Ok(Self { path, temp })
    }

    /// Publish the complete file with a single same-directory rename.
    pub fn commit(self) -> io::Result<()> {
        self.publish_with(|temp, path| {
            // Never retry a blocked rename over a concurrent edit.
            let mut blocked = None;
            retry_busy(true, || {
                if let Some(previous) = blocked
                    && revision(path) != previous
                {
                    return Err(io::Error::other("destination changed while waiting for file access"));
                }
                std::fs::rename(temp, path).inspect_err(|_| {
                    blocked.get_or_insert_with(|| revision(path));
                })
            })
        })
    }

    /// A platform-specific rename may choose a fresh sibling instead of replacing `path`.
    /// Only a successful move transfers ownership of the staged file.
    pub fn publish_with<E>(
        mut self,
        rename: impl FnOnce(&Path, &Path) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        rename(&self.temp, self.path)?;
        self.temp.clear();
        Ok(())
    }
}

impl Drop for PendingReplace<'_> {
    fn drop(&mut self) {
        if !self.temp.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.temp);
        }
    }
}

pub(crate) fn temp_sibling(path: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    // A short, fixed prefix also works for destinations near the component length limit.
    path.with_file_name(format!(
        ".barehand.{}.{}-{}.tmp",
        std::process::id(),
        nonce,
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Create (or reopen) an append-only log such as the journal, positioned so the next record starts
/// its own line.
///
/// A file created here is durable before it can receive a record, so a power loss cannot leave a
/// journal that is "newer" than its own first event. An existing file is only examined at its tail:
/// a record a crash left without its newline is terminated, so it cannot swallow the next event.
pub fn create_append_log(path: &Path) -> io::Result<std::fs::File> {
    open_append_log(path, false)
}

/// Like [`create_append_log`], but while the returned handle is open no other handle may write,
/// truncate, rename or delete the file. The runtime uses this for a turn's journal so a model's
/// shell command cannot accidentally edit the append-only history.
pub fn create_append_log_protected(path: &Path) -> io::Result<std::fs::File> {
    open_append_log(path, true)
}

fn open_append_log(path: &Path, protected: bool) -> io::Result<std::fs::File> {
    use std::io::{Read as _, Seek as _, SeekFrom};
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
    let mut file = retry_file_busy(|| options.open(path))?;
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
    let bytes = retry_file_busy(|| std::fs::read(path)).map_err(|e| Error::io(path, e))?;
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return Err(Error::invalid(format!(
            "{} starts with a UTF-8 byte-order mark; rewrite it without a BOM",
            path.display()
        )));
    }
    String::from_utf8(bytes).map_err(|_| Error::invalid(format!("{} is not valid UTF-8", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aborting_a_staged_write_or_a_failed_copy_keeps_the_previous_destination() {
        let dir = std::env::temp_dir().join(format!("barehand-stage-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("file");
        std::fs::write(&path, b"old").unwrap();
        let staged = PendingReplace::stage(&path, b"partial").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        drop(staged);
        let source = dir.join("input");
        assert!(atomic_copy(&source, &path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::write(&source, b"new").unwrap();
        atomic_copy(&source, &path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        std::fs::remove_dir_all(dir).unwrap();
    }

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
        for name in [
            "nuL .txt",
            "PRN.out",
            "CoM9.txt",
            "LPT¹.foo",
            "com²",
            "lpt³",
            "CONIN$",
            "ConOut$.log",
        ] {
            assert!(!is_safe_component(name), "{name}");
        }
        for name in ["com10", "conversations", "LPT0", "COM4a", "项目", "a会话", "abc.1"] {
            assert!(is_safe_component(name), "{name}");
        }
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
    #[test]
    fn interrupted_encoding_preserves_destination_and_cleans_temporary_file() {
        let dir = std::env::temp_dir().join(format!(
            "bh-snap-atomic-{}-{}",
            std::process::id(),
            crate::time::now_unix()
        ));
        let path = dir.join("saved.json");
        atomic_write_with(&path, |file| file.write_all(b"previous")).unwrap();
        let error = atomic_write_with(&path, |file| {
            file.write_all(b"incomplete")?;
            Err(io::Error::other("interrupted encoding"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "interrupted encoding");
        assert_eq!(std::fs::read(&path).unwrap(), b"previous");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
