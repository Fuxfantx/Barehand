//! Resolve one explicitly selected GGUF and its numbered siblings. Paths come
//! only from the directory entry, never from model-controlled metadata.
use super::*;
use std::os::windows::fs::OpenOptionsExt;

/// Inspect from any shard. This authorises only matching names in the same
/// directory. Unlike picker eligibility, inspection does not require a known
/// architecture, quantization recipe or tensor type. No handles escape.
pub fn inspect(entry: &Path, cancelled: impl Fn() -> bool) -> io::Result<SplitSet> {
    let group = paths(&std::path::absolute(entry)?)?;
    Ok(index(&group, None, &cancelled, |_| {})?.directory)
}

/// The conventional suffix is one-based. Treat an unnumbered file as a
/// singleton and cross-check the resulting group with zero-based split.no.
pub(super) fn paths(entry: &Path) -> io::Result<Vec<PathBuf>> {
    let ext = entry.extension().and_then(|s| s.to_str()).ok_or_else(invalid)?;
    let stem = entry.file_stem().and_then(|s| s.to_str()).ok_or_else(invalid)?;
    if !ext.eq_ignore_ascii_case("gguf") || stem.contains(':') {
        return Err(invalid());
    }
    let Some((prefix, count)) = stem.rsplit_once("-of-") else {
        return Ok(vec![entry.to_owned()]);
    };
    let Some((base, ordinal)) = prefix.rsplit_once('-') else {
        return Ok(vec![entry.to_owned()]);
    };
    if ![ordinal, count]
        .iter()
        .all(|s| s.len() == 5 && s.bytes().all(|b| b.is_ascii_digit()))
    {
        return Ok(vec![entry.to_owned()]);
    }
    let count: usize = count.parse().map_err(|_| invalid())?;
    let ordinal: usize = ordinal.parse().map_err(|_| invalid())?;
    if base.is_empty() || count > MAX_PARTS || !(1..=count).contains(&ordinal) {
        return Err(invalid());
    }
    Ok((1..=count)
        .map(|i| entry.with_file_name(format!("{base}-{i:05}-of-{count:05}.{ext}")))
        .collect())
}

pub(super) struct Index {
    pub(super) files: Vec<FileSource>,
    pub(super) directory: SplitSet,
    pub(super) first: Header,
}

const OPEN_REPARSE_POINT: u32 = 0x0020_0000;

fn open(path: &Path) -> io::Result<FileSource> {
    // FILE_SHARE_READ denies writes and replacement for this generation. Never
    // follow a link substituted for the file between discovery and load.
    let file = File::options()
        .read(true)
        .share_mode(1)
        .custom_flags(OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.file_attributes() & REPARSE_POINT != 0 {
        return Err(invalid());
    }
    Ok(FileSource::new(file, &meta))
}

/// Prevent a directory swap from redirecting subsequent siblings. Check every
/// component from the root down without following junctions, and deny rename
/// until all the regular file handles have been acquired.
pub(super) fn pin(folder: &Path) -> io::Result<Vec<File>> {
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    // A metadata-only handle does not participate in Windows share checks.
    // FILE_TRAVERSE requests read sharing without requiring directory listing.
    const TRAVERSE: u32 = 0x20;
    const READ_ATTRIBUTES: u32 = 0x80;
    let dirs = folder.ancestors().collect::<Vec<_>>();
    let mut guards = Vec::with_capacity(dirs.len());
    for dir in dirs.into_iter().rev() {
        let handle = File::options()
            .access_mode(TRAVERSE | READ_ATTRIBUTES)
            .share_mode(3)
            .custom_flags(BACKUP_SEMANTICS | OPEN_REPARSE_POINT)
            .open(dir)?;
        let meta = handle.metadata()?;
        if !meta.is_dir() || meta.file_attributes() & REPARSE_POINT != 0 {
            return Err(invalid());
        }
        guards.push(handle);
    }
    Ok(guards)
}

/// All-or-nothing: the directory and every handle stay local until both the
/// ordinal/total checks and the authoritative first shard's metadata pass.
pub(super) fn index(
    paths: &[PathBuf],
    budget: Option<u64>,
    cancelled: &impl Fn() -> bool,
    mut progress: impl FnMut(u64),
) -> io::Result<Index> {
    let mut directory = SplitSet::default();
    let mut files = Vec::new();
    let mut primary: Option<kv::Metadata> = None;
    let mut indexed = 0;
    let mut expected = None;
    let limit = budget.unwrap_or(MAX_HEADER * MAX_PARTS as u64);
    let parent = paths.first().and_then(|p| p.parent()).ok_or_else(invalid)?;
    if cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let _guards = pin(parent)?;
    for (i, path) in paths.iter().enumerate() {
        if cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let remaining = limit.checked_sub(indexed).ok_or_else(invalid)?;
        let file = open(path)?;
        let fields = header(
            &file,
            remaining,
            cancelled,
            |pos| progress(indexed + pos),
            &mut directory,
        )?;
        let split = fields.number("split.no")?;
        let count = fields.number("split.count")?;
        let total = fields.number("split.tensors.count")?.map(u64::from);
        let standalone = paths.len() == 1 && split.is_none() && count.is_none() && total.is_none();
        if !standalone
            && (split != Some(i as u32) || count != Some(paths.len() as u32) || !matches!(total, Some(1..=MAX_TENSORS)))
        {
            return Err(invalid());
        }
        if let Some(first) = &primary {
            if total != expected {
                return Err(invalid());
            }
            fields.check_secondary(first, &file, &files[0], cancelled)?;
        } else {
            expected = total;
            primary = Some(fields);
        }
        indexed += directory.files()[i].index_bytes;
        files.push(file);
        progress(indexed);
    }
    if expected.is_some_and(|n| n != directory.tensors().len() as u64) || budget.is_some_and(|bytes| indexed != bytes) {
        return Err(invalid());
    }
    if cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(Index {
        files,
        directory,
        first: metadata(primary.ok_or_else(invalid)?)?,
    })
}

pub(super) fn header(
    source: &(impl Source + ?Sized),
    budget: u64,
    cancelled: &impl Fn() -> bool,
    mut progress: impl FnMut(u64),
    directory: &mut SplitSet,
) -> io::Result<kv::Metadata> {
    if budget < FIXED_BYTES as u64 {
        return Err(invalid());
    }
    let fixed = gguf::read_fixed(source)?;
    let limit = source.len().min(MAX_HEADER).min(budget);
    let window = Window::new(source, FIXED_BYTES as u64..limit, |position| {
        if cancelled() {
            return false;
        }
        progress(position);
        true
    });
    let mut reader = BufReader::with_capacity(BUFFER_BYTES, window);
    let result = (|| {
        let fields = kv::read(&mut reader, fixed.kv, cancelled, |key| match key {
            "general.architecture" | "general.type" | "tokenizer.ggml.model" | "tokenizer.ggml.pre" => Some(64),
            "general.name" => Some(512),
            "tokenizer.chat_template" => Some(1 << 20),
            _ => None,
        })?;
        let alignment = fields.number("general.alignment")?.unwrap_or(DEFAULT_ALIGNMENT);
        directory.read_file(&mut reader, fixed.tensors, source.len(), alignment, cancelled)?;
        Ok(fields)
    })();
    if reader.get_ref().stopped() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    result
}
