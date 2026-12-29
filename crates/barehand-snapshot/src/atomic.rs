//! Failure-safe same-directory replacement for checkpoint lists and merged files.

use std::io::{self, Write};
use std::path::Path;

/// The callback must finish all buffered writes before returning. The live destination is
/// never opened for writing: a failed serialization, sync or replacement preserves it.
pub(crate) fn write(path: &Path, encode: impl FnOnce(&mut std::fs::File) -> io::Result<()>) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let mut temporary = std::ffi::OsString::from(".");
    temporary.push(name);
    temporary.push(format!(".{}-{}.tmp", std::process::id(), crate::git::next_seq()));
    let temporary = parent.join(temporary);
    // If creation fails, this call does not own the path and must not delete it.
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let result = (|| {
        encode(&mut file)?;
        file.flush()?;
        file.sync_all()
    })();
    drop(file);
    let result = result.and_then(|()| std::fs::rename(&temporary, path));
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_encoding_preserves_destination_and_cleans_temporary_file() {
        let dir = std::env::temp_dir().join(format!(
            "bh-snap-atomic-{}-{}",
            std::process::id(),
            crate::git::next_seq()
        ));
        let path = dir.join("saved.json");
        write(&path, |file| file.write_all(b"previous")).unwrap();
        let error = write(&path, |file| {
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
