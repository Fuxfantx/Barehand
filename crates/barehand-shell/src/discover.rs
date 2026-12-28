//! Finding PowerShell on this machine.
//!
//! Discovery looks on `PATH` and in the usual installation folders, reads each candidate's PE
//! architecture and asks it for its version. Candidates run in parallel. Store execution aliases
//! are skipped when a missing Store install could otherwise pop the Store window during startup.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use barehand_core::script::{ScriptCategory, ShellInstance};
use windows::Win32::System::SystemInformation::IMAGE_FILE_MACHINE;
use windows::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};

#[derive(PartialEq, Eq)]
struct Candidate {
    path: PathBuf,
    bytes: u64,
    modified: SystemTime,
}

impl Candidate {
    fn inspect(path: PathBuf) -> Option<Self> {
        let metadata = path.metadata().ok()?;
        if !metadata.is_file() || metadata.len() == 0 {
            return None;
        }
        Some(Self {
            path,
            bytes: metadata.len(),
            modified: metadata.modified().ok()?,
        })
    }
}

struct Probe {
    candidate: Candidate,
    result: OnceLock<Option<ShellInstance>>,
}

impl Probe {
    fn get(&self) -> Option<ShellInstance> {
        self.result.get_or_init(|| describe(&self.candidate.path)).clone()
    }
}

/// Re-check PATH and file identity, but share the expensive interpreter startup
/// across simultaneous consumers. Retain only the current candidates; failed
/// probes are retried on the next scan. No lock spans process creation or I/O.
pub fn discover_all() -> Vec<ShellInstance> {
    static PROBES: Mutex<Vec<Arc<Probe>>> = Mutex::new(Vec::new());
    let candidates: Vec<_> = candidates().into_iter().filter_map(Candidate::inspect).collect();
    let probes = {
        let mut previous = PROBES.lock().unwrap_or_else(|e| e.into_inner());
        let current: Vec<_> = candidates
            .into_iter()
            .map(|candidate| {
                previous
                    .iter()
                    .find(|p| p.candidate == candidate && !matches!(p.result.get(), Some(None)))
                    .cloned()
                    .unwrap_or_else(|| {
                        Arc::new(Probe {
                            candidate,
                            result: OnceLock::new(),
                        })
                    })
            })
            .collect();
        previous.clone_from(&current);
        current
    };
    if probes.len() <= 1 || probes.iter().all(|p| p.result.get().is_some()) {
        return probes.iter().filter_map(|p| p.get()).collect();
    }
    std::thread::scope(|scope| {
        let tasks: Vec<_> = probes.iter().map(|probe| scope.spawn(|| probe.get())).collect();
        tasks
            .into_iter()
            .filter_map(|task| task.join().ok().flatten())
            .collect()
    })
}

/// Probe one explicit executable. Return `None` when it is missing, fails to start, or has no
/// readable version.
pub fn probe_path(path: &Path) -> Option<ShellInstance> {
    Candidate::inspect(path.to_path_buf())?;
    describe(path)
}

fn describe(path: &Path) -> Option<ShellInstance> {
    let text = probe_output(path)?;
    let version = find_version(&text)?;
    let product = product_name(path, &version);
    let arch = pe_architecture(path).unwrap_or_else(|| "unknown".into());
    let host = host_architecture();
    Some(ShellInstance {
        id: ShellInstance::id_for_path(path),
        category: ScriptCategory::PowerShell,
        product,
        path: path.to_path_buf(),
        version,
        native: arch.eq_ignore_ascii_case(host),
        arch,
    })
}

fn candidates() -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut push = |path: PathBuf| {
        let key = path.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
        if !key.is_empty() && seen.insert(key) {
            found.push(path);
        }
    };

    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            if dir.as_os_str().is_empty() || should_skip_store_alias(&dir) {
                continue;
            }
            for name in ScriptCategory::PowerShell.executable_names() {
                push(dir.join(name));
            }
        }
    }

    let system_root = env_path("SystemRoot").unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let program_files = env_path("ProgramFiles");
    let program_files_x86 = env_path("ProgramFiles(x86)");
    let local = env_path("LOCALAPPDATA");

    // PowerShell 5.1 lives in the system directory.
    push(
        system_root
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe"),
    );
    if let Some(sysnative) = std::env::var_os("SystemRoot") {
        let native = PathBuf::from(sysnative).join("Sysnative");
        push(native.join("WindowsPowerShell").join("v1.0").join("powershell.exe"));
    }
    // PowerShell 7 is installed under Program Files.
    for base in [&program_files, &program_files_x86].into_iter().flatten() {
        for version_dir in ["7", "7-preview"] {
            push(base.join("PowerShell").join(version_dir).join("pwsh.exe"));
        }
    }
    if let Some(local) = &local {
        push(local.join("Programs").join("PowerShell").join("7").join("pwsh.exe"));
    }

    found
}

fn should_skip_store_alias(dir: &Path) -> bool {
    let text = dir.to_string_lossy().to_ascii_lowercase();
    text.contains(r"\microsoft\windowsapps")
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn probe_output(path: &Path) -> Option<String> {
    let args: &[&str] = &[
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "$PSVersionTable.PSVersion.ToString()",
    ];
    let mut command = Command::new(path);
    let output = crate::process::JobChild::capture(
        command.args(args),
        &barehand_core::CancelToken::new(),
        Duration::from_secs(4),
        64 * 1024,
    )
    .ok()?;
    version_output(output)
}

fn version_output(output: std::process::Output) -> Option<String> {
    if !output.status.success() {
        return None;
    }
    let mut text = String::from_utf8_lossy_owned(output.stdout);
    if text.trim().is_empty() {
        text = String::from_utf8_lossy_owned(output.stderr);
    }
    Some(text)
}

/// The first dotted numeric version in the text.
pub fn find_version(text: &str) -> Option<String> {
    text.split(|c: char| !c.is_ascii_digit() && c != '.')
        .map(|candidate| candidate.trim_matches('.'))
        .find(|version| version.contains('.') && !version.contains(".."))
        .map(str::to_owned)
}

fn product_name(path: &Path, version: &str) -> String {
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let major = version
        .split('.')
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    if stem == "pwsh" || major >= 6 {
        "PowerShell".into()
    } else {
        "Windows PowerShell".into()
    }
}

/// Read the `Machine` field from a PE image without loading it.
pub fn pe_architecture(path: &Path) -> Option<String> {
    pe_machine(std::fs::File::open(path).ok()?).map(str::to_owned)
}

fn pe_machine(mut file: impl Read + Seek) -> Option<&'static str> {
    let mut dos = [0u8; 64];
    file.read_exact(&mut dos).ok()?;
    if &dos[..2] != b"MZ" {
        return None;
    }
    // e_lfanew is a signed file offset. A valid DOS stub can put the PE
    // signature beyond the first page. Seek, never allocate up to that offset.
    let offset = i32::from_le_bytes(dos[0x3c..].try_into().ok()?);
    if offset < dos.len() as i32 {
        return None;
    }
    file.seek(SeekFrom::Start(offset as u64)).ok()?;
    let mut header = [0u8; 6];
    file.read_exact(&mut header).ok()?;
    if &header[..4] != b"PE\0\0" {
        return None;
    }
    machine_name(u16::from_le_bytes([header[4], header[5]]))
}

fn machine_name(machine: u16) -> Option<&'static str> {
    match machine {
        0x8664 => Some("x64"),
        0xAA64 => Some("ARM64"),
        0x014C => Some("x86"),
        0x01C4 => Some("ARM"),
        0x0200 => Some("IA64"),
        _ => None,
    }
}

/// The machine's real processor architecture, not the architecture this process is emulated as.
pub fn host_architecture() -> &'static str {
    static HOST: OnceLock<String> = OnceLock::new();
    HOST.get_or_init(compute_host_architecture).as_str()
}

fn compute_host_architecture() -> String {
    // Under x64 emulation PROCESSOR_ARCHITECTURE may say AMD64 with no
    // PROCESSOR_ARCHITEW6432. Ask Windows for the machine, not the process.
    let mut process = IMAGE_FILE_MACHINE::default();
    let mut host = IMAGE_FILE_MACHINE::default();
    // SAFETY: pseudo handle for this process and two live output variables.
    if unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, Some(&mut host)) }.is_ok()
        && let Some(name) = machine_name(host.0)
    {
        return name.to_owned();
    }
    let native = std::env::var("PROCESSOR_ARCHITEW6432")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| std::env::var("PROCESSOR_ARCHITECTURE").ok())
        .unwrap_or_default()
        .to_ascii_uppercase();
    match native.as_str() {
        "AMD64" => "x64",
        "ARM64" => "ARM64",
        "X86" => "x86",
        "ARM" => "ARM",
        _ => "unknown",
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_found_in_real_output_shapes() {
        assert_eq!(find_version("7.5.2\r\n").as_deref(), Some("7.5.2"));
        assert_eq!(find_version("5.1.28000.3779").as_deref(), Some("5.1.28000.3779"));
        assert_eq!(
            find_version("错误 2..3\r\nPowerShell 7.6.0-preview.1").as_deref(),
            Some("7.6.0")
        );
        assert_eq!(find_version("1..2 / 42. / 3"), None);
        assert_eq!(find_version("no version here"), None);
    }

    #[test]
    fn a_large_dos_stub_does_not_hide_the_machine_or_require_a_large_read() {
        use std::io::Cursor;
        let mut image = vec![0; 8192];
        image[..2].copy_from_slice(b"MZ");
        image[0x3c..64].copy_from_slice(&8192i32.to_le_bytes());
        image.extend_from_slice(b"PE\0\0\x64\xaa");
        assert_eq!(pe_machine(Cursor::new(&image)), Some("ARM64"));
        assert_eq!(pe_machine(Cursor::new(&image[..image.len() - 1])), None);
        for offset in [i32::MAX, -1, 0, 8] {
            image[0x3c..64].copy_from_slice(&offset.to_le_bytes());
            assert_eq!(pe_machine(Cursor::new(&image)), None);
        }
    }

    #[test]
    fn an_executable_with_a_failed_version_probe_is_not_an_interpreter() {
        use std::os::windows::process::ExitStatusExt;
        let output = |code| std::process::Output {
            status: std::process::ExitStatus::from_raw(code),
            stdout: vec![],
            stderr: b"7.6.1".to_vec(),
        };
        assert_eq!(version_output(output(1)), None);
        assert_eq!(version_output(output(0)).as_deref(), Some("7.6.1"));
    }

    #[test]
    fn the_pe_reader_refuses_non_pe_files() {
        let path = std::env::temp_dir().join(format!("barehand-pe-test-{}.txt", std::process::id()));
        let _ = std::fs::write(&path, b"not a PE file");
        assert_eq!(pe_architecture(&path), None);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn candidates_are_only_powershell_executables() {
        for path in candidates() {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            assert!(
                matches!(name.as_str(), "pwsh.exe" | "powershell.exe"),
                "{}",
                path.display()
            );
        }
    }

    #[test]
    fn discovery_returns_a_deterministic_set() {
        let first = discover_all();
        let second = discover_all();
        let mut a: Vec<String> = first.iter().map(|i| i.id.clone()).collect();
        let mut b: Vec<String> = second.iter().map(|i| i.id.clone()).collect();
        a.sort();
        b.sort();
        assert_eq!(a, b);
        for instance in first {
            assert!(!instance.id.is_empty());
            assert!(instance.path.is_file());
            assert!(!instance.version.is_empty());
        }
    }
}
