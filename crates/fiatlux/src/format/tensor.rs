//! GGUF tensor descriptors, not validated weight layouts. Each shard has its own
//! alignment, data origin and offset space. Names are unique across the whole set.
use super::Error;
use super::gguf::{MAX_TENSORS, u32le, u64le, utf8};
use super::source::Input;
use std::collections::HashMap;
use std::io;

pub(crate) const MAX_PARTS: usize = 128;
pub(crate) const DEFAULT_ALIGNMENT: u32 = 32;
const MAX_NAME: u64 = 512;
const MAX_RANK: usize = 4;

/// Zero-based shard number within one index generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileId(u8);

impl FileId {
    pub fn index(self) -> usize {
        self.0.into()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct FileInfo {
    pub file_bytes: u64,
    /// End of the last descriptor, excluding alignment padding.
    pub index_bytes: u64,
    pub alignment: u32,
    pub data_start: u64,
    pub tensors: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct TensorInfo {
    pub file: FileId,
    pub raw_type: u32,
    /// Relative to this file's data_start, not the start of the GGUF.
    pub offset: u64,
    /// Exclusive relative bound from the next offset or EOF. Includes possible
    /// padding; this is NOT a byte count derived from a block layout.
    pub limit: u64,
    rank: u8,
    ne: [u64; MAX_RANK],
}

impl TensorInfo {
    /// Exactly `rank` dimensions, in wire order (ne[0] first).
    pub fn dimensions(&self) -> &[u64] {
        &self.ne[..self.rank as usize]
    }
}

/// Structural snapshot only. Neither a kernel availability check nor a proof that
/// a tensor's shape and element encoding fit the bytes between adjacent offsets.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SplitSet {
    files: Vec<FileInfo>,
    tensors: Vec<TensorInfo>,
    names: HashMap<String, usize>,
}

impl SplitSet {
    /// In split.no order. Index with `tensor.file.index()` from this set only.
    pub fn files(&self) -> &[FileInfo] {
        &self.files
    }

    /// At most MAX_PARTS shards, each bounded by the per-file header cap.
    pub fn index_bytes(&self) -> u64 {
        self.files.iter().map(|file| file.index_bytes).sum()
    }

    pub fn tensor(&self, name: &str) -> Option<&TensorInfo> {
        Some(&self.tensors[*self.names.get(name)?])
    }

    pub fn tensors(&self) -> impl ExactSizeIterator<Item = (&str, &TensorInfo)> {
        self.names.iter().map(|(name, &i)| (name.as_str(), &self.tensors[i]))
    }

    pub(crate) fn read_file(
        &mut self,
        r: &mut impl Input,
        count: u64,
        file_bytes: u64,
        alignment: u32,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<()> {
        if self.files.len() >= MAX_PARTS || count > MAX_TENSORS - self.tensors.len() as u64 {
            return Err(invalid(r.position(), "split set exceeds limits"));
        }
        if !alignment.is_power_of_two() {
            return Err(invalid(r.position(), "invalid data alignment"));
        }
        let file = FileId(self.files.len() as u8);
        // Bound initial working storage by available descriptor bytes, not just the
        // count in the fixed header. The shortest descriptor is 33 bytes.
        let capacity = count.min(r.remaining() / 33).min(2048) as usize;
        // Keep a little headroom for subsequent shards. An exact first-shard
        // allocation would copy the whole directory for a single PLE tensor.
        if self.tensors.is_empty() {
            self.tensors.reserve(capacity.next_power_of_two());
        }
        self.names.reserve(capacity);
        let mut entries = Vec::with_capacity(capacity);
        for i in 0..count {
            check_cancel(i, cancelled)?;
            let at = r.position();
            let len = u64le(r)?;
            if !(1..=MAX_NAME).contains(&len) {
                return Err(invalid(at, "invalid tensor name length"));
            }
            let name = utf8(r, len)?;
            if name.chars().any(char::is_control) {
                return Err(invalid(at, "invalid tensor name"));
            }
            let rank = u32le(r)?;
            if !(1..=MAX_RANK as u32).contains(&rank) {
                return Err(invalid(r.position() - 4, "invalid tensor rank"));
            }
            let mut ne = [1; MAX_RANK];
            for dim in &mut ne[..rank as usize] {
                *dim = u64le(r)?;
                if !(1..=i64::MAX as u64).contains(dim) {
                    return Err(invalid(r.position() - 8, "invalid tensor dimension"));
                }
            }
            let info = TensorInfo {
                file,
                rank: rank as u8,
                ne,
                raw_type: u32le(r)?,
                offset: u64le(r)?,
                limit: 0,
            };
            let i = self.tensors.len();
            if self.names.insert(name, i).is_some() {
                return Err(invalid(at, "duplicate tensor name"));
            }
            entries.push((info.offset, i, at));
            self.tensors.push(info);
        }

        let index_bytes = r.position();
        let align = u64::from(alignment);
        let data_start = index_bytes
            .checked_next_multiple_of(align)
            .filter(|&start| start < file_bytes)
            .ok_or_else(|| invalid(index_bytes, "no aligned data region"))?;
        // Descriptors need not be stored in data order. Bound offsets by subtraction
        // so an attacker-controlled u64 can never wrap into the metadata region.
        entries.sort_unstable_by_key(|&(offset, ..)| offset);
        let mut limit = file_bytes - data_start;

        for (i, (offset, index, at)) in entries.into_iter().rev().enumerate() {
            check_cancel(i as u64, cancelled)?;
            if offset >= limit || !offset.is_multiple_of(align) {
                return Err(invalid(at, "invalid or duplicate tensor offset"));
            }
            self.tensors[index].limit = limit;
            limit = offset;
        }
        self.files.push(FileInfo {
            file_bytes,
            index_bytes,
            alignment,
            data_start,
            tensors: count,
        });
        Ok(())
    }
}

fn invalid(offset: u64, reason: &'static str) -> io::Error {
    Error::Metadata { offset, reason }.into()
}

fn check_cancel(i: u64, cancelled: &impl Fn() -> bool) -> io::Result<()> {
    if i.is_multiple_of(32) && cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}
