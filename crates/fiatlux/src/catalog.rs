//! Read-only discovery for the model picker. Catalogue eligibility is not load validation.
//! Do not execute templates or read/dequantize weight tensors here.

use crate::format::gguf::{self, FIXED_BYTES, MAX_TENSORS};
use crate::format::kv::{self, Array, Kind};
use crate::format::source::{BUFFER_BYTES, FileSource, Source, Window};
use crate::format::tensor::{DEFAULT_ALIGNMENT, MAX_PARTS};
pub use crate::format::tensor::{FileId, FileInfo, SplitSet, TensorInfo};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, BufReader};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

#[path = "catalog_load.rs"]
mod loader;
#[path = "catalog_split.rs"]
mod split;
pub use loader::{LoadedModel, TokenizerArray, load};
pub use split::inspect;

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
    let mut pending = vec![(std::path::absolute(root)?, 0)];
    let mut files = BTreeSet::new();
    let mut entries = 0;
    let mut candidates = 0;
    let mut result = Catalog::default();
    'walk: while let Some((folder, depth)) = pending.pop() {
        if cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        // The root is user-selected. A queued child may have been replaced
        // with a junction since enumeration; don't walk the new destination.
        let (_guards, dir) = match split::pin(&folder).and_then(|g| Ok((g, fs::read_dir(&folder)?))) {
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
                files.insert(path);
            }
        }
    }
    // The walk bounds the authorised candidates, even if cut short. Index only
    // one complete set at a time; don't keep every file's tensor names alive.
    for path in &files {
        if cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let Ok(paths) = split::paths(path) else { continue };
        if paths[0] != *path || !paths.iter().all(|p| files.contains(p)) {
            continue;
        }
        match split::index(&paths, None, &cancelled, |_| {}) {
            Ok(index) => {
                if let Some(model) = index.first.model(path, &index.directory) {
                    result.models.push(model);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => return Err(e),
            Err(e) if matches!(e.kind(), io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof) => (),
            Err(_) => result.partial = true,
        }
    }
    if cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    result
        .models
        .sort_by(|a, b| (&a.name, a.quantization, &a.path).cmp(&(&b.name, b.quantization, &b.path)));
    Ok(result)
}

struct Header {
    name: String,
    arch: String,
    kind: Option<String>,
    file_type: Option<u32>,
    context: Option<u32>,
    medium_profile: bool,
    tokenizer: TokenizerIndex,
}

impl Header {
    fn model(&self, path: &Path, directory: &SplitSet) -> Option<Model> {
        // Raw type IDs aren't file recipes. Keep unknowns inspectable without
        // advertising them or a standalone MTP (no layer zero) in the picker.
        let mut has_trunk = false;
        for (name, tensor) in directory.tensors() {
            if !matches!(tensor.raw_type, 0..=2 | 8 | 11..=14 | 20 | 23 | 30 | 42) {
                return None;
            }
            has_trunk |= name.starts_with("blk.0.");
        }
        if !has_trunk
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
            index_bytes: directory.index_bytes(),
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

/// First-shard identifiers, not a constructed tokenizer or an executable template.
#[derive(Default, Debug)]
pub struct TokenizerIndex {
    pub model: Option<String>,
    pub pre: Option<String>,
    pub template_bytes: Option<u64>,
    tokens: Option<Array>,
    merges: Option<Array>,
    token_type: Option<Array>,
    scores: Option<Array>,
}

fn metadata(mut fields: kv::Metadata) -> io::Result<Header> {
    let arch = fields.take_text("general.architecture")?.unwrap_or_default();
    let context = match arch.as_str() {
        "qwen35" => fields.number("qwen35.context_length")?,
        "qwen4exp" => fields.number("qwen4exp.context_length")?,
        _ => None,
    };
    // Only inspect the effort declaration. Never retain, print or execute the template.
    let template = fields.take_text("tokenizer.chat_template")?;
    let medium_profile = template.as_ref().is_some_and(|s| {
        s.lines().any(|line| {
            line.contains("reasoning_effort not in") && (line.contains("'medium'") || line.contains("\"medium\""))
        })
    });
    Ok(Header {
        arch,
        context,
        medium_profile,
        name: fields.take_text("general.name")?.unwrap_or_default(),
        kind: fields.take_text("general.type")?,
        file_type: fields.number("general.file_type")?,
        tokenizer: TokenizerIndex {
            model: fields.take_text("tokenizer.ggml.model")?,
            pre: fields.take_text("tokenizer.ggml.pre")?,
            template_bytes: template.map(|s| s.len() as u64),
            tokens: fields.take_array("tokenizer.ggml.tokens", Kind::String)?,
            merges: fields.take_array("tokenizer.ggml.merges", Kind::String)?,
            token_type: fields.take_array("tokenizer.ggml.token_type", Kind::I32)?,
            scores: fields.take_array("tokenizer.ggml.scores", Kind::F32)?,
        },
    })
}

#[cfg(test)]
#[path = "catalog_tests.rs"]
mod tests;
