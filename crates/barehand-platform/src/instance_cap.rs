//! The headless delegate instance cap.
//!
//! Only `barehand -d` processes register here; GUI instances never do. A session-local named
//! mutex serialises the read-modify-write of a small JSON registry under the data root. Entries
//! whose PID is gone, or whose PID now names a process with a different creation time, are pruned
//! before counting, so a crash never permanently spends a slot.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use barehand_core::paths::{Paths, atomic_write};
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess,
    PROCESS_QUERY_LIMITED_INFORMATION, ReleaseMutex, WaitForSingleObject,
};
use windows::core::PCWSTR;

const MUTEX_NAME: &str = "Local\\Barehand.Delegate.Instances.v1";
const FILE_NAME: &str = "delegate.instances.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    pid: u32,
    created: u64,
    nonce: String,
    started: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    progress: Option<DelegateProgress>,
}

/// Only coarse, non-payload activity metadata crosses the process boundary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelegatePhase {
    #[default]
    Preparing,
    Connecting,
    Working,
    Thinking,
    Replying,
    Tool,
    Retrying,
    Finishing,
}

/// Latest delegate state. Never put prompt text, commands, tool output, URLs, keys or error
/// bodies here. The tool description is the same short label shown on GUI shell cards.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DelegateProgress {
    pub transcript: String,
    pub session_id: Option<String>,
    /// A parent is not the transcript owner. Keep its children visible while it works.
    pub parent_id: Option<String>,
    pub model: String,
    pub phase: DelegatePhase,
    pub tool_description: String,
    pub retry: u32,
    /// Unix milliseconds; monotonic clocks cannot be shared across processes.
    pub retry_at_ms: u64,
}

impl DelegateProgress {
    fn bounded(mut self) -> Self {
        self.transcript = bounded_text(&self.transcript, 2048);
        self.parent_id = self.parent_id.map(|id| bounded_text(&id, 128));
        self.model = bounded_text(&self.model, 160);
        self.session_id = self.session_id.map(|id| bounded_text(&id, 160));
        self.tool_description = bounded_text(&self.tool_description, 240);
        self
    }
}

fn bounded_text(text: &str, limit: usize) -> String {
    text.chars().filter(|ch| !ch.is_control()).take(limit).collect()
}

/// One live instance, identified by lease nonce plus PID creation time (not just a reusable PID).
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveDelegate {
    pub id: String,
    pub pid: u32,
    pub started: f64,
    pub progress: DelegateProgress,
}

/// Why a lease was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseError {
    /// The configured number of headless instances is already running.
    CapReached {
        /// Configured maximum.
        limit: u32,
        /// Live instances counted.
        active: u32,
    },
    /// The state file could not be read or written.
    State(String),
    /// The inter-process mutex could not be created or acquired.
    Lock(String),
}

impl std::fmt::Display for LeaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CapReached { limit, active } => {
                write!(
                    f,
                    "the headless instance limit is reached ({active} of {limit} running)"
                )
            }
            Self::State(message) => write!(f, "the headless instance registry is unavailable: {message}"),
            Self::Lock(message) => write!(f, "the headless instance lock is unavailable: {message}"),
        }
    }
}

impl std::error::Error for LeaseError {}

/// A held slot. Dropping it removes this process's entry.
pub struct DelegateLease {
    registry: PathBuf,
    entry: Entry,
    released: bool,
    last_progress_write: Option<Instant>,
}

impl DelegateLease {
    /// The number of the entry we wrote, for diagnostics.
    pub fn pid(&self) -> u32 {
        self.entry.pid
    }

    /// Best-effort progress, limited to two registry writes per second. Updating cannot recreate
    /// a released/missing lease. Failure never stops a model run or changes the cap semantics.
    pub fn update_progress(&mut self, progress: DelegateProgress) -> Result<bool, LeaseError> {
        let progress = progress.bounded();
        if self.entry.progress.as_ref() == Some(&progress)
            || self
                .last_progress_write
                .is_some_and(|last| last.elapsed() < Duration::from_millis(500))
        {
            return Ok(false);
        }
        with_mutex(|| {
            let mut entries = read_entries(&self.registry);
            let Some(entry) = entries.iter_mut().find(|entry| entry.nonce == self.entry.nonce) else {
                return Ok(false);
            };
            entry.progress = Some(progress.clone());
            write_entries(&self.registry, &entries)?;
            self.entry.progress = Some(progress);
            self.last_progress_write = Some(Instant::now());
            Ok(true)
        })
    }
}

impl Drop for DelegateLease {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let _ = with_mutex(|| {
            let mut entries = read_entries(&self.registry);
            if !entries.iter().any(|entry| entry.nonce == self.entry.nonce) {
                return Ok(());
            }
            entries.retain(|entry| entry.nonce != self.entry.nonce);
            write_entries(&self.registry, &entries)
        });
    }
}

struct MutexGuard(HANDLE);

impl Drop for MutexGuard {
    fn drop(&mut self) {
        // SAFETY: this thread owns the mutex acquired in with_mutex.
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

fn with_mutex<T>(work: impl FnOnce() -> Result<T, LeaseError>) -> Result<T, LeaseError> {
    let name: Vec<u16> = MUTEX_NAME.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: the name is NUL terminated; the returned handle is owned by the guard.
    let mutex = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }
        .map_err(|error| LeaseError::Lock(error.message()))?;
    // SAFETY: mutex is a live handle.
    let wait = unsafe { WaitForSingleObject(mutex, 2000) };
    if wait != WAIT_OBJECT_0 && wait != WAIT_ABANDONED {
        // SAFETY: mutex is a live handle we just created; the lock was not acquired.
        unsafe {
            let _ = CloseHandle(mutex);
        }
        return Err(LeaseError::Lock(format!("wait failed with {}", wait.0)));
    }
    let _guard = MutexGuard(mutex);
    work()
}

fn file_time_to_u64(time: windows::Win32::Foundation::FILETIME) -> u64 {
    (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
}

fn creation_time(process: HANDLE) -> Option<u64> {
    let mut creation = Default::default();
    let mut exit = Default::default();
    let mut kernel = Default::default();
    let mut user = Default::default();
    // SAFETY: process is live and all four pointers are valid out-parameters.
    unsafe { GetProcessTimes(process, &mut creation, &mut exit, &mut kernel, &mut user) }.ok()?;
    Some(file_time_to_u64(creation))
}

fn self_identity() -> Result<(u32, u64), LeaseError> {
    let pid = std::process::id();
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing.
    let created = creation_time(unsafe { GetCurrentProcess() })
        .ok_or_else(|| LeaseError::State("could not read this process's creation time".into()))?;
    Ok((pid, created))
}

fn process_state(pid: u32) -> Option<(bool, u64)> {
    // SAFETY: OpenProcess takes a PID and returns an owned handle or an error.
    let handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(handle) => handle,
        Err(error) if error.code() == windows::Win32::Foundation::ERROR_INVALID_PARAMETER.to_hresult() => {
            return Some((false, 0));
        }
        Err(_) => return None,
    };
    let mut code = 0u32;
    // SAFETY: handle is live and code is a valid out-parameter.
    let status = unsafe { GetExitCodeProcess(handle, &mut code) };
    let created = creation_time(handle);
    // SAFETY: the handle was opened by OpenProcess and is closed once here.
    unsafe {
        let _ = CloseHandle(handle);
    }
    status.ok()?;
    Some((code == 259, created?))
}

fn is_live(entry: &Entry) -> bool {
    process_state(entry.pid) == Some((true, entry.created))
}

/// A reused PID can delay cleanup. Never infer that a live worker is stale from a directory's
/// creation time: Windows can preserve that timestamp when a name is reused.
pub fn temporary_owner_gone(pid: u32) -> bool {
    pid != 0 && matches!(process_state(pid), Some((false, _)))
}

fn registry_path(paths: &Paths) -> PathBuf {
    paths.root().join(FILE_NAME)
}

fn read_raw_entries(path: &Path) -> Vec<Entry> {
    // Hard bound even a corrupted/manually edited registry. Normal cap: at most 256 small rows.
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let mut bytes = Vec::new();
    if file.take(4 * 1024 * 1024 + 1).read_to_end(&mut bytes).is_err() || bytes.len() > 4 * 1024 * 1024 {
        return Vec::new();
    }
    serde_json::from_slice::<Vec<Entry>>(&bytes).unwrap_or_default()
}

fn read_entries(path: &Path) -> Vec<Entry> {
    let mut entries = read_raw_entries(path);
    entries.retain(is_live);
    entries
}

/// Snapshot the existing lease registry. Poll from a background thread, not a UI frame. Dead or
/// reused PIDs are removed on disk; a live process waiting on a congested network never expires.
pub fn active_delegates(paths: &Paths) -> Result<Vec<ActiveDelegate>, LeaseError> {
    let registry = registry_path(paths);
    // An empty registry is `[]` with an optional newline. In the idle case
    // avoid taking the cross-process mutex and reopening it once per second.
    if !std::fs::metadata(&registry).is_ok_and(|info| info.len() > 3) {
        return Ok(Vec::new());
    }
    with_mutex(|| {
        let mut entries = read_raw_entries(&registry);
        let before = entries.len();
        entries.retain(is_live);
        if entries.len() != before {
            write_entries(&registry, &entries)?;
        }
        Ok(entries
            .into_iter()
            .map(|entry| ActiveDelegate {
                id: bounded_text(&entry.nonce, 160),
                pid: entry.pid,
                started: entry.started,
                progress: entry.progress.unwrap_or_default().bounded(),
            })
            .collect())
    })
}

fn write_entries(path: &Path, entries: &[Entry]) -> Result<(), LeaseError> {
    let mut text = serde_json::to_string_pretty(entries).map_err(|error| LeaseError::State(error.to_string()))?;
    text.push('\n');
    atomic_write(path, text.as_bytes()).map_err(|error| LeaseError::State(error.to_string()))
}

/// Try to take one of `limit` headless slots under the data root.
pub fn acquire(paths: &Paths, limit: u32) -> Result<DelegateLease, LeaseError> {
    let limit = limit.clamp(1, 256);
    let registry = registry_path(paths);
    if let Some(parent) = registry.parent() {
        std::fs::create_dir_all(parent).map_err(|error| LeaseError::State(error.to_string()))?;
    }
    with_mutex(|| {
        let mut entries = read_entries(&registry);
        // read_entries already pruned dead PIDs; write the pruned list when adding ourselves.
        let active = entries.len() as u32;
        if active >= limit {
            return Err(LeaseError::CapReached { limit, active });
        }
        let (pid, created) = self_identity()?;
        static NONCE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let counter = NONCE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nonce = format!(
            "{pid}-{}-{counter}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        let started = barehand_core::time::now_unix();
        let entry = Entry {
            pid,
            created,
            nonce,
            started,
            progress: None,
        };
        entries.push(entry.clone());
        write_entries(&registry, &entries)?;
        Ok(DelegateLease {
            registry: registry.clone(),
            entry,
            released: false,
            last_progress_write: None,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root() -> Paths {
        let dir = std::env::temp_dir().join(format!(
            "barehand-cap-test-{}-{}",
            std::process::id(),
            barehand_core::time::now_unix().to_bits()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        Paths::rooted(dir)
    }

    #[test]
    fn progress_is_bounded_throttled_and_removed_with_its_lease() {
        let paths = root();
        let mut lease = acquire(&paths, 2).unwrap();
        let progress = DelegateProgress {
            transcript: "C:/external/transcript.json".into(),
            model: "provider/model".into(),
            tool_description: "x\n".repeat(1000),
            phase: DelegatePhase::Tool,
            ..DelegateProgress::default()
        };
        assert!(lease.update_progress(progress.clone()).unwrap());
        let active = active_delegates(&paths).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].progress.tool_description.len(), 240);
        assert!(!active[0].progress.tool_description.contains('\n'));
        let before = std::fs::read(registry_path(&paths)).unwrap();
        let retry = DelegateProgress {
            phase: DelegatePhase::Retrying,
            retry: 3,
            ..progress
        };
        assert!(!lease.update_progress(retry.clone()).unwrap());
        assert_eq!(std::fs::read(registry_path(&paths)).unwrap(), before);
        lease.last_progress_write = Some(Instant::now() - Duration::from_secs(1));
        assert!(lease.update_progress(retry.clone()).unwrap());
        assert!(!lease.update_progress(retry).unwrap());
        assert_eq!(active_delegates(&paths).unwrap()[0].progress.retry, 3);
        drop(lease);
        assert!(active_delegates(&paths).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(paths.root());
    }

    #[test]
    fn enumeration_prunes_reused_pid_and_accepts_old_schema() {
        let paths = root();
        std::fs::create_dir_all(paths.root()).unwrap();
        let (pid, created) = self_identity().unwrap();
        let entries = vec![
            Entry {
                pid,
                created,
                nonce: "live".into(),
                started: 1.0,
                progress: None,
            },
            Entry {
                pid,
                created: created + 1,
                nonce: "reused".into(),
                started: 1.0,
                progress: None,
            },
        ];
        write_entries(&registry_path(&paths), &entries).unwrap();
        let active = active_delegates(&paths).unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, "live");
        assert_eq!(active[0].progress.phase, DelegatePhase::Preparing);
        assert_eq!(read_raw_entries(&registry_path(&paths)).len(), 1);
        assert!(entries[0].progress.is_none());
        let _ = std::fs::remove_dir_all(paths.root());
    }

    #[test]
    fn missing_lease_is_not_resurrected_and_old_schema_is_readable() {
        let paths = root();
        let mut lease = acquire(&paths, 1).unwrap();
        let bytes = std::fs::read(registry_path(&paths)).unwrap();
        let mut old: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        old[0].as_object_mut().unwrap().remove("progress");
        std::fs::write(registry_path(&paths), serde_json::to_vec(&old).unwrap()).unwrap();
        assert_eq!(active_delegates(&paths).unwrap().len(), 1);
        write_entries(&registry_path(&paths), &[]).unwrap();
        assert!(!lease.update_progress(DelegateProgress::default()).unwrap());
        assert!(active_delegates(&paths).unwrap().is_empty());
        drop(lease);
        let _ = std::fs::remove_dir_all(paths.root());
    }

    #[test]
    fn the_cap_counts_live_headless_instances_and_releases_on_drop() {
        let paths = root();
        let one = acquire(&paths, 2).unwrap();
        let two = acquire(&paths, 2).unwrap();
        let refused = acquire(&paths, 2);
        assert!(matches!(refused, Err(LeaseError::CapReached { limit: 2, active: 2 })));
        drop(one);
        let three = acquire(&paths, 2).unwrap();
        drop(two);
        drop(three);
        let _ = std::fs::remove_dir_all(paths.root());
    }

    #[test]
    fn a_dead_pid_in_the_registry_is_pruned() {
        let paths = root();
        std::fs::create_dir_all(paths.root()).unwrap();
        let stale = vec![Entry {
            pid: 0xFFFF_FFF0,
            created: 1,
            nonce: "stale".into(),
            started: 0.0,
            progress: None,
        }];
        write_entries(&registry_path(&paths), &stale).unwrap();
        let lease = acquire(&paths, 1).unwrap();
        assert_eq!(lease.pid(), std::process::id());
        drop(lease);
        let _ = std::fs::remove_dir_all(paths.root());
    }

    #[test]
    fn limit_one_refuses_a_second_instance_while_the_first_lives() {
        let paths = root();
        let guard = acquire(&paths, 1).unwrap();
        assert!(matches!(acquire(&paths, 1), Err(LeaseError::CapReached { .. })));
        drop(guard);
        let _ = std::fs::remove_dir_all(paths.root());
    }
}
