//! The preview loader owns the shard handles and a compact random-access index. Loading
//! here does not claim that a particular tensor layout has a working inference kernel.
use super::*;
use std::os::windows::fs::{FileExt, OpenOptionsExt};

/// No more than one buffered fill between cancellation checks. Limit the last
/// read to the index size discovered by the scan, not the full weight file.
struct IndexReader<'a, F> {
    file: &'a File,
    before_read: F,
    remaining: u64,
}
impl<F: FnMut(u64) -> io::Result<()>> Read for IndexReader<'_, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (self.before_read)(self.remaining)?;
        let n = buf.len().min(self.remaining as usize);
        let bytes = self.file.read(&mut buf[..n])?;
        self.remaining -= bytes as u64;
        Ok(bytes)
    }
}

#[derive(Debug)]
pub struct LoadedModel {
    model: Model,
    files: Vec<File>,
    tensors: BTreeMap<String, Span>,
}

#[derive(Debug)]
struct Span {
    file: usize,
    start: u64,
    end: u64,
}

impl LoadedModel {
    pub fn model(&self) -> &Model {
        &self.model
    }

    /// Read within one directory span (which may include alignment padding). Callers must
    /// additionally validate the layout before decoding. Never read an entire PLE table.
    pub fn read_at(&self, name: &str, offset: u64, dst: &mut [u8]) -> io::Result<()> {
        let span = self.tensors.get(name).ok_or_else(invalid)?;
        let mut start = span.start.checked_add(offset).ok_or_else(invalid)?;
        if start > span.end || dst.len() as u64 > span.end - start {
            return Err(invalid());
        }
        let mut rest = dst;
        while !rest.is_empty() {
            let n = self.files[span.file].seek_read(rest, start)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            start += n as u64;
            rest = &mut rest[n..];
        }
        Ok(())
    }
}

/// Acquire a consistent read-only model, or drop every handle on error/cancellation.
/// Progress is directory work completed, not weight bytes copied to RAM. Split sets are
/// rechecked against the current files rather than trusted from an earlier folder scan.
pub fn load(model: &Model, cancelled: impl Fn() -> bool, mut progress: impl FnMut(u8)) -> io::Result<LoadedModel> {
    let mut files = Vec::new();
    let mut headers = BTreeMap::new();
    let mut tensors = BTreeMap::new();
    let mut count = 1;
    let mut indexed = 0;
    let total = model.index_bytes;
    if total == 0 || total > MAX_HEADER * 128 {
        return Err(invalid());
    }
    let mut reported = 0;
    progress(0);
    while files.len() < count as usize {
        if cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let index = files.len();
        let path = if index == 0 {
            model.path.clone()
        } else {
            shard_path(&model.path, index as u32, count).ok_or_else(invalid)?
        };
        // FILE_SHARE_READ denies changes and replacement while this generation is live.
        // OPEN_REPARSE_POINT avoids following a link substituted after discovery.
        let file = File::options()
            .read(true)
            .share_mode(1)
            .custom_flags(0x0020_0000)
            .open(&path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.file_attributes() & REPARSE_POINT != 0 {
            return Err(invalid());
        }
        let len = meta.len();
        let source = IndexReader {
            file: &file,
            remaining: total - indexed,
            before_read: |remaining: u64| {
                if cancelled() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let pct = ((total - remaining) * 100 / total).min(99) as u8;
                if pct > reported {
                    reported = pct;
                    progress(pct);
                }
                Ok(())
            },
        };
        let mut reader = BufReader::with_capacity(64 * 1024, source).take(MAX_HEADER.min(len));
        let mut entries = Vec::new();
        let h = header(&mut reader, len, &cancelled, Some(&mut entries))?;
        indexed += h.index_bytes;
        if indexed > total {
            return Err(invalid());
        }
        if index == 0 {
            count = h.count.unwrap_or(1);
            if !(1..=128).contains(&count) || h.split.unwrap_or(0) != 0 {
                return Err(invalid());
            }
        }
        if tensors.len() + entries.len() > 100_000 {
            return Err(invalid());
        }
        entries.sort_unstable_by_key(|(_, start)| *start);
        let mut end = len;
        for (i, (name, start)) in entries.into_iter().rev().enumerate() {
            if i % 32 == 0 && cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if start >= end
                || tensors
                    .insert(
                        name,
                        Span {
                            file: index,
                            start,
                            end,
                        },
                    )
                    .is_some()
            {
                return Err(invalid());
            }
            end = start;
        }
        headers.insert(path, h);
        files.push(file);
        reported = (indexed * 100 / total).min(99) as u8;
        progress(reported);
    }
    let current = headers
        .get(&model.path)
        .and_then(|h| h.model(&model.path, &headers))
        .ok_or_else(invalid)?;
    if current != *model {
        return Err(invalid());
    }
    if cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    progress(100);
    Ok(LoadedModel {
        model: current,
        files,
        tensors,
    })
}
