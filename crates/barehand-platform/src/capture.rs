//! Bounded child output for Git commands. The child writes ordinary temporary files, not pipes:
//! no reader threads, pipe backpressure or dependency on descendants closing inherited handles.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_TEMPORARY, FILE_FLAG_DELETE_ON_CLOSE};
use windows::Win32::System::Threading::WaitForSingleObject;

/// Separate reader handles keep our file offsets independent of the child and its descendants.
pub struct Capture {
    stdout: File,
    stderr: File,
}

impl Capture {
    /// Redirect the command's output to exclusively created files under an existing directory.
    /// Drop the command after spawning to release the parent's copy of the write handles.
    pub fn redirect(command: &mut Command, dir: &Path) -> io::Result<Self> {
        let (stdout, out) = stream(dir)?;
        let (stderr, err) = stream(dir)?;
        command.stdout(out).stderr(err);
        Ok(Self { stdout, stderr })
    }

    /// Feed a bounded child without a pipe writer or Windows command-line length limit.
    pub fn input(dir: &Path, bytes: &[u8]) -> io::Result<File> {
        use std::io::Write as _;
        let (reader, mut writer) = stream(dir)?;
        writer.write_all(bytes)?;
        Ok(reader)
    }

    /// Read each stream independently. Truncated structured stdout must never be parsed as complete.
    pub fn read(self, stdout_limit: u64, stderr_limit: u64) -> io::Result<Captured> {
        let (stdout, truncated) = read_bounded(self.stdout, stdout_limit)?;
        let (stderr, _) = read_bounded(self.stderr, stderr_limit).unwrap_or_default();
        Ok(Captured {
            stdout,
            stderr,
            truncated,
        })
    }
}

/// The bounded output of one child process.
pub struct Captured {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
}

fn stream(dir: &Path) -> io::Result<(File, File)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    loop {
        let path = dir.join(format!(
            "bh-capture-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let writer = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .attributes(FILE_ATTRIBUTE_TEMPORARY.0)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        return Ok((File::open(path)?, writer));
    }
}

fn read_bounded(mut file: File, limit: u64) -> io::Result<(Vec<u8>, bool)> {
    let size = file.metadata()?.len();
    let mut bytes = Vec::with_capacity(size.min(limit) as usize);
    file.by_ref().take(limit).read_to_end(&mut bytes)?;
    // A descendant may be writing after metadata(). Check one extra byte without growing the Vec.
    let truncated = file.read(&mut [0u8; 1])? != 0;
    Ok((bytes, truncated))
}

/// Wait without polling. A timeout returns `None`; timeout and wait errors both reap the child.
/// Use only with non-blocking standard streams or an independent consumer for each pipe.
pub fn wait_bounded(child: &mut Child, budget: Duration) -> io::Result<Option<ExitStatus>> {
    let start = Instant::now();
    let result = loop {
        let left = budget.saturating_sub(start.elapsed());
        let millis = left.as_nanos().div_ceil(1_000_000).min(u128::from(u32::MAX - 1)) as u32;
        // SAFETY: child owns this process handle and the exclusive borrow outlives the wait.
        match unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), millis) } {
            WAIT_OBJECT_0 => break child.wait().map(Some),
            WAIT_TIMEOUT if start.elapsed() < budget => continue,
            WAIT_TIMEOUT => break Ok(None),
            _ => break Err(io::Error::last_os_error()),
        }
    };
    if !matches!(result, Ok(Some(_))) {
        let _ = child.kill();
        child.wait()?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn readback_never_exceeds_the_requested_budget() {
        for (limit, bytes, truncated) in [
            (0, &b""[..], true),
            (3, b"abc", true),
            (6, b"abcdef", false),
            (9, b"abcdef", false),
        ] {
            let (reader, mut writer) = stream(&std::env::temp_dir()).unwrap();
            writer.write_all(b"abcdef").unwrap();
            drop(writer);
            assert_eq!(read_bounded(reader, limit).unwrap(), (bytes.to_vec(), truncated));
        }
    }

    #[test]
    fn failed_spawn_releases_only_the_files_created_by_this_run() {
        let root = std::env::temp_dir().join(format!(
            "bh-capture-test-{}-{}",
            std::process::id(),
            crate::system::random_hex(8).unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        let other = root.join("keep");
        std::fs::write(&other, b"keep").unwrap();
        let mut cmd = Command::new(root.join("missing.exe"));
        let capture = Capture::redirect(&mut cmd, &root).unwrap();
        assert!(cmd.spawn().is_err());
        drop(cmd);
        drop(capture);
        assert_eq!(std::fs::read(&other).unwrap(), b"keep");
        std::fs::remove_file(other).unwrap();
        std::fs::remove_dir(root).unwrap();
    }
}
