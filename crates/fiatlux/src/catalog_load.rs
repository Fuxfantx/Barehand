//! The preview loader owns the shard handles and a compact random-access index. Loading
//! here does not claim that a particular tensor layout has a working inference kernel.
use super::*;

#[derive(Debug)]
pub struct LoadedModel {
    model: Model,
    files: Vec<FileSource>,
    tokenizer: Box<TokenizerIndex>,
    directory: Box<SplitSet>,
}

/// Raw, little-endian GGUF array payloads in the first shard.
#[derive(Debug, Clone, Copy)]
pub enum TokenizerArray {
    Tokens,
    Merges,
    TokenType,
    Scores,
}

impl LoadedModel {
    pub fn model(&self) -> &Model {
        &self.model
    }

    /// The same immutable structural index that backs `read_at`.
    pub fn directory(&self) -> &SplitSet {
        &self.directory
    }

    pub fn tokenizer(&self) -> &TokenizerIndex {
        &self.tokenizer
    }

    /// Return the item count and a lazy stream limited to this exact array. Tokens
    /// and merges have u64 byte lengths (no UTF-8 assumption); token types are i32
    /// and scores f32. Drop the stream to stop. Never reopen by path after indexing.
    pub fn tokenizer_array(&self, which: TokenizerArray) -> Option<(u64, impl io::BufRead + '_)> {
        let array = match which {
            TokenizerArray::Tokens => &self.tokenizer.tokens,
            TokenizerArray::Merges => &self.tokenizer.merges,
            TokenizerArray::TokenType => &self.tokenizer.token_type,
            TokenizerArray::Scores => &self.tokenizer.scores,
        }
        .as_ref()?;
        let window = Window::new(&self.files[0], array.bytes.clone(), |_| true);
        Some((array.count, BufReader::with_capacity(BUFFER_BYTES, window)))
    }

    /// Read within one directory span (which may include alignment padding). Callers must
    /// additionally validate the layout before decoding. Never read an entire PLE table.
    pub fn read_at(&self, name: &str, offset: u64, dst: &mut [u8]) -> io::Result<()> {
        let info = self.directory.tensor(name).ok_or_else(invalid)?;
        let start = info.offset.checked_add(offset).ok_or_else(invalid)?;
        if start > info.limit || dst.len() as u64 > info.limit - start {
            return Err(invalid());
        }
        let i = info.file.index();
        let absolute = self.directory.files()[i].data_start + start; // start <= limit <= file_bytes - data_start
        self.files[i].read_exact_at(absolute, dst).map_err(Into::into)
    }
}

/// Acquire a consistent read-only model, or drop every handle on error/cancellation.
/// Progress is directory work completed, not weight bytes copied to RAM. Split sets are
/// rechecked against the current files rather than trusted from an earlier folder scan.
pub fn load(model: &Model, cancelled: impl Fn() -> bool, mut progress: impl FnMut(u8)) -> io::Result<LoadedModel> {
    let entry = std::path::absolute(&model.path)?;
    let paths = split::paths(&entry)?;
    let total = model.index_bytes;
    if total == 0 || total > MAX_HEADER * paths.len() as u64 || paths[0] != entry {
        return Err(invalid());
    }
    let mut reported = 0;
    progress(0);
    let index = split::index(&paths, Some(total), &cancelled, |position| {
        let pct = (position * 100 / total).min(99) as u8;
        if pct > reported {
            reported = pct;
            progress(pct);
        }
    })?;
    let current = index.first.model(&model.path, &index.directory).ok_or_else(invalid)?;
    if current != *model {
        return Err(invalid());
    }
    if cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    progress(100);
    Ok(LoadedModel {
        model: current,
        tokenizer: Box::new(index.first.tokenizer),
        files: index.files,
        directory: Box::new(index.directory),
    })
}
