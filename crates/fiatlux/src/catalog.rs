//! Read-only discovery for the model picker. Catalogue eligibility is not load validation.
//! Do not execute templates or read/dequantize weight tensors here.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[path = "catalog_load.rs"]
mod loader;
pub use loader::{LoadedModel, load};

const MAX_HEADER: u64 = 64 << 20;
const MAX_ENTRIES: usize = 16_384;
const MAX_FILES: usize = 512;
const MAX_DEPTH: usize = 8;
const REPARSE_POINT: u32 = 0x400;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    /// First shard. Never use a display name as an identity.
    pub path: PathBuf,
    /// Total metadata and tensor-directory bytes across all shards, excluding padding.
    pub index_bytes: u64,
    pub name: String,
    pub quantization: &'static str,
    pub context: Option<u32>,
    /// Model-specific controls, in the host's vocabulary (`none` disables thinking).
    pub efforts: &'static [&'static str],
    pub default_effort: &'static str,
}

#[derive(Debug, Default)]
pub struct Catalog {
    pub models: Vec<Model>,
    /// Some entries could not be enumerated or the scan reached its bounds.
    pub partial: bool,
}

/// Scan an explicitly chosen tree, skipping junctions and links. Invalid/unsupported GGUFs
/// are not candidates. A cancelled walk never publishes a partially selected model.
pub fn scan(root: &Path, cancelled: impl Fn() -> bool) -> io::Result<Catalog> {
    let mut pending = vec![(root.to_owned(), 0)];
    let mut files = BTreeMap::new();
    let mut entries = 0;
    let mut candidates = 0;
    let mut result = Catalog::default();
    'walk: while let Some((folder, depth)) = pending.pop() {
        let dir = match fs::read_dir(folder) {
            Ok(dir) => dir,
            Err(e) if depth == 0 => return Err(e),
            Err(_) => {
                result.partial = true;
                continue;
            }
        };
        for entry in dir {
            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            entries += 1;
            if entries > MAX_ENTRIES || candidates == MAX_FILES {
                result.partial = true;
                break 'walk;
            }
            let Ok((path, meta)) = entry.and_then(|e| Ok((e.path(), e.metadata()?))) else {
                result.partial = true;
                continue;
            };
            if meta.file_attributes() & REPARSE_POINT != 0 {
                continue;
            }
            if meta.is_dir() {
                if depth < MAX_DEPTH {
                    pending.push((path, depth + 1));
                } else {
                    result.partial = true;
                }
            } else if meta.is_file() && path.extension().is_some_and(|s| s.eq_ignore_ascii_case("gguf")) {
                candidates += 1;
                let Ok(file) = File::open(&path) else {
                    result.partial = true;
                    continue;
                };
                let mut reader = BufReader::with_capacity(64 * 1024, file).take(MAX_HEADER.min(meta.len()));
                if let Ok(info) = header(&mut reader, meta.len(), &cancelled, None) {
                    files.insert(path, info);
                }
            }
        }
    }
    if cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    for (path, info) in &files {
        if let Some(model) = info.model(path, &files) {
            result.models.push(model);
        }
    }
    result
        .models
        .sort_by(|a, b| (&a.name, a.quantization, &a.path).cmp(&(&b.name, b.quantization, &b.path)));
    Ok(result)
}

#[derive(Default)]
struct Header {
    name: String,
    arch: String,
    kind: Option<String>,
    file_type: Option<u32>,
    context: Option<u32>,
    split: Option<u32>,
    count: Option<u32>,
    total: Option<u32>,
    tensors: u64,
    has_first_layer: bool,
    medium_profile: bool,
    alignment: Option<u32>,
    index_bytes: u64,
}

fn shard_path(first: &Path, i: u32, count: u32) -> Option<PathBuf> {
    if !(2..=128).contains(&count) || i >= count {
        return None;
    }
    let stem = first.file_stem()?.to_str()?;
    let base = stem.strip_suffix(&format!("-00001-of-{count:05}"))?;
    let ext = first.extension()?.to_str()?;
    Some(first.with_file_name(format!("{base}-{:05}-of-{count:05}.{ext}", i + 1)))
}

impl Header {
    fn index_size(&self, path: &Path, files: &BTreeMap<PathBuf, Header>) -> Option<u64> {
        let count = self.count.unwrap_or(1);
        if !(1..=128).contains(&count)
            || self.split.unwrap_or(0) != 0
            || (count > 1 && (self.split.is_none() || self.total.is_none()))
        {
            return None;
        }
        let mut tensors = self.tensors;
        let mut bytes = self.index_bytes;
        for i in 1..count {
            let part = files.get(&shard_path(path, i, count)?)?;
            if part.split != Some(i)
                || part.count != Some(count)
                || part.total != self.total
                || (!part.arch.is_empty() && part.arch != self.arch)
                || (!part.name.is_empty() && part.name != self.name)
                || (part.file_type.is_some() && part.file_type != self.file_type)
            {
                return None;
            }
            tensors = tensors.checked_add(part.tensors)?;
            bytes = bytes.checked_add(part.index_bytes)?;
        }
        (tensors <= 100_000 && self.total.is_none_or(|total| u64::from(total) == tensors)).then_some(bytes)
    }

    fn model(&self, path: &Path, files: &BTreeMap<PathBuf, Header>) -> Option<Model> {
        if !self.has_first_layer
            || self.kind.as_deref().is_some_and(|kind| kind != "model")
            || self.name.trim().is_empty()
            || self.name.chars().any(char::is_control)
        {
            return None;
        }
        // Profiles verified against the two supported templates. 'none' maps to
        // enable_thinking=false on Bonsai, and reasoning_effort=off on Qwen4.
        let (efforts, default_effort) = match self.arch.as_str() {
            "qwen35" => (&["none", "low", "medium", "xhigh"], "xhigh"),
            "qwen4exp" if self.medium_profile => (&["none", "low", "medium", "xhigh"], "xhigh"),
            "qwen4exp" => (&["none", "low", "high", "xhigh"], "high"),
            _ => return None,
        };
        // general.file_type (recipe), *not* the per-tensor ggml type enum.
        let quantization = match self.file_type? {
            0 => "F32",
            1 => "F16",
            2 => "Q4_0",
            7 => "Q8_0",
            14 => "Q4_K_S",
            15 => "Q4_K_M",
            16 => "Q5_K_S",
            17 => "Q5_K_M",
            18 => "Q6_K",
            25 => "IQ4_NL",
            30 => "IQ4_XS",
            32 => "BF16",
            41 => "Q2_0",
            _ => return None,
        };
        Some(Model {
            path: path.to_owned(),
            index_bytes: self.index_size(path, files)?,
            name: self.name.trim().to_owned(),
            quantization,
            context: self.context,
            efforts,
            default_effort,
        })
    }
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

fn bytes<const N: usize>(r: &mut impl Read) -> io::Result<[u8; N]> {
    let mut b = [0; N];
    r.read_exact(&mut b)?;
    Ok(b)
}
fn u32le(r: &mut impl Read) -> io::Result<u32> {
    Ok(u32::from_le_bytes(bytes(r)?))
}
fn u64le(r: &mut impl Read) -> io::Result<u64> {
    Ok(u64::from_le_bytes(bytes(r)?))
}
fn string(r: &mut impl Read, max: u64) -> io::Result<String> {
    let len = u64le(r)?;
    if len > max {
        return Err(invalid());
    }
    let mut data = vec![0; len as usize];
    r.read_exact(&mut data)?;
    String::from_utf8(data).map_err(|_| invalid())
}
fn integer(r: &mut impl Read, ty: u32) -> io::Result<u32> {
    match ty {
        0 => Ok(bytes::<1>(r)?[0].into()),
        2 => Ok(u16::from_le_bytes(bytes(r)?).into()),
        4 | 5 => u32le(r),
        _ => Err(invalid()),
    }
}
fn skip(r: &mut impl BufRead, mut len: u64) -> io::Result<()> {
    while len > 0 {
        let n = len.min(r.fill_buf()?.len() as u64) as usize;
        if n == 0 {
            return Err(invalid());
        }
        r.consume(n);
        len -= n as u64;
    }
    Ok(())
}
fn skip_value(r: &mut impl BufRead, ty: u32, cancelled: &impl Fn() -> bool) -> io::Result<()> {
    let (ty, count) = if ty == 9 { (u32le(r)?, u64le(r)?) } else { (ty, 1) };
    if count > 2_000_000 {
        return Err(invalid());
    }
    let size = match ty {
        0 | 1 | 7 => 1,
        2 | 3 => 2,
        4..=6 => 4,
        10..=12 => 8,
        8 => {
            for i in 0..count {
                if i % 4096 == 0 && cancelled() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let n = u64le(r)?;
                skip(r, n)?;
            }
            return Ok(());
        }
        _ => return Err(invalid()),
    };
    skip(r, count * size)
}

fn header(
    r: &mut std::io::Take<impl BufRead>,
    file_len: u64,
    cancelled: &impl Fn() -> bool,
    mut directory: Option<&mut Vec<(String, u64)>>,
) -> io::Result<Header> {
    if &bytes::<4>(r)? != b"GGUF" || u32le(r)? != 3 {
        return Err(invalid());
    }
    let tensors = u64le(r)?;
    let kv = u64le(r)?;
    if !(1..=100_000).contains(&tensors) || kv > 16_384 {
        return Err(invalid());
    }
    let mut h = Header {
        tensors,
        ..Default::default()
    };
    for _ in 0..kv {
        if cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let key = string(r, 1024)?;
        let ty = u32le(r)?;
        match key.as_str() {
            "general.architecture" if ty == 8 => h.arch = string(r, 64)?,
            "general.name" if ty == 8 => h.name = string(r, 512)?,
            "general.type" if ty == 8 => h.kind = Some(string(r, 64)?),
            "tokenizer.chat_template" if ty == 8 => {
                // qwen4exp also ships with the medium/xhigh profile. Inspect only its
                // effort declaration: do not infer options from arbitrary prompt words.
                let template = string(r, 1 << 20)?;
                h.medium_profile = template.lines().any(|line| {
                    line.contains("reasoning_effort not in")
                        && (line.contains("'medium'") || line.contains("\"medium\""))
                });
            }
            "general.alignment" => h.alignment = Some(integer(r, ty)?),
            "general.file_type" => h.file_type = Some(integer(r, ty)?),
            "qwen35.context_length" | "qwen4exp.context_length" => h.context = Some(integer(r, ty)?),
            "split.no" => h.split = Some(integer(r, ty)?),
            "split.count" => h.count = Some(integer(r, ty)?),
            "split.tensors.count" => h.total = Some(integer(r, ty)?),
            _ => skip_value(r, ty, cancelled)?,
        }
    }
    // A standalone MTP sidecar can claim both `general.type=model` and a supported
    // architecture. Inspect the directory for a real trunk, not just output/nextn.
    let mut last_offset = 0u64;
    for i in 0..tensors {
        if i % 32 == 0 && cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let name = string(r, 512)?;
        h.has_first_layer |= name.starts_with("blk.0.");
        let rank = u32le(r)?;
        if !(1..=4).contains(&rank) {
            return Err(invalid());
        }
        for _ in 0..rank {
            if u64le(r)? == 0 {
                return Err(invalid());
            }
        }
        // GGML tensor types, not file recipes. Never advertise PTQ or an unknown layout.
        if !matches!(u32le(r)?, 0..=2 | 8 | 11..=14 | 20 | 23 | 30 | 42) {
            return Err(invalid());
        }
        let offset = u64le(r)?;
        last_offset = last_offset.max(offset);
        if let Some(ref mut entries) = directory {
            entries.push((name, offset));
        }
    }
    let consumed = MAX_HEADER.min(file_len) - r.limit();
    h.index_bytes = consumed;
    let align = u64::from(h.alignment.unwrap_or(32));
    if !align.is_power_of_two() {
        return Err(invalid());
    }
    let start = consumed.checked_next_multiple_of(align).ok_or_else(invalid)?;
    if start >= file_len || last_offset >= file_len - start {
        return Err(invalid());
    }
    if let Some(entries) = directory {
        for (_, offset) in entries {
            if !offset.is_multiple_of(align) {
                return Err(invalid());
            }
            *offset += start;
        }
    }
    Ok(h)
}

#[cfg(test)]
#[path = "catalog_tests.rs"]
mod tests;
