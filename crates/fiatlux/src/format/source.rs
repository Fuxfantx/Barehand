use super::Error;
use std::fs::{File, Metadata};
use std::io;
use std::os::windows::fs::FileExt;

/// A length snapshot and positional reads. No shared logical cursor, alignment
/// requirement or promise that bytes still exist at the time of a read.
pub(crate) trait Source {
    fn len(&self) -> u64;
    fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> Result<(), Error>;
}

#[derive(Debug)]
pub(crate) struct FileSource {
    file: File,
    len: u64,
}

impl FileSource {
    /// Takes ownership: on Windows seek_read also changes the file pointer.
    pub(crate) fn new(file: File, snapshot: &Metadata) -> Self {
        Self {
            file,
            len: snapshot.len(),
        }
    }
}

impl Source for FileSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> Result<(), Error> {
        read_exact(self.len, offset, dst, |at, out| self.file.seek_read(out, at))
    }
}

impl Source for [u8] {
    fn len(&self) -> u64 {
        self.len() as u64
    }

    fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> Result<(), Error> {
        read_exact(self.len() as u64, offset, dst, |at, out| {
            out.copy_from_slice(&self[at as usize..][..out.len()]);
            Ok(out.len())
        })
    }
}

/// Validate the whole range before touching the destination. A short successful
/// read advances both the file offset and the unfilled tail, never the snapshot.
pub(super) fn read_exact(
    len: u64,
    offset: u64,
    dst: &mut [u8],
    mut read: impl FnMut(u64, &mut [u8]) -> io::Result<usize>,
) -> Result<(), Error> {
    let expected = dst.len() as u64;
    let end = offset
        .checked_add(expected)
        .ok_or(Error::Overflow { offset, len: expected })?;
    if end > len {
        return Err(Error::ShortRead {
            offset,
            expected,
            actual: len.saturating_sub(offset),
        });
    }
    let mut done = 0;
    while done < dst.len() {
        let at = offset + done as u64; // below the checked end
        match read(at, &mut dst[done..]) {
            Ok(0) => {
                return Err(Error::ShortRead {
                    offset,
                    expected,
                    actual: done as u64,
                });
            }
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(source) => return Err(Error::Io { offset: at, source }),
        }
    }
    Ok(())
}

/// Cap direct reads too: BufReader bypasses its buffer for long strings.
pub(crate) const BUFFER_BYTES: usize = 64 * 1024;

/// Logical cursor, excluding read-ahead. `remaining` also includes buffered bytes.
pub(crate) trait Input: io::BufRead {
    fn position(&self) -> u64;
    fn remaining(&self) -> u64;
    /// Advance over an opaque range (no payload validation or materialization).
    fn skip_bytes(&mut self, len: u64) -> io::Result<()>;

    fn require(&self, len: u64) -> io::Result<()> {
        let actual = self.remaining();
        if len > actual {
            return Err(Error::ShortRead {
                offset: self.position(),
                expected: len,
                actual,
            }
            .into());
        }
        Ok(())
    }
}

impl<S: Source + ?Sized, F: FnMut(u64) -> bool> Input for io::BufReader<Window<'_, S, F>> {
    fn position(&self) -> u64 {
        self.get_ref().range.start - self.buffer().len() as u64
    }

    fn skip_bytes(&mut self, len: u64) -> io::Result<()> {
        self.require(len)?;
        let buffered = len.min(self.buffer().len() as u64);
        io::BufRead::consume(self, buffered as usize);
        // Only advance the underlying window after exhausting the buffer. The
        // next refill still goes through the normal progress/cancellation gate.
        if len > buffered {
            self.get_mut().range.start += len - buffered;
        }
        Ok(())
    }

    fn remaining(&self) -> u64 {
        self.get_ref().range.end - self.position()
    }
}

/// A bounded sequential view for buffered metadata reads. Its position is local
/// to this walk; no read, including a speculative buffer fill, can cross `end`.
pub(crate) struct Window<'a, S: ?Sized, F> {
    source: &'a S,
    range: std::ops::Range<u64>,
    before_read: F,
    stopped: bool,
}

impl<'a, S: Source + ?Sized, F: FnMut(u64) -> bool> Window<'a, S, F> {
    pub(crate) fn new(source: &'a S, range: std::ops::Range<u64>, before_read: F) -> Self {
        Self {
            source,
            range,
            before_read,
            stopped: false,
        }
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stopped
    }
}

impl<S: Source + ?Sized, F: FnMut(u64) -> bool> io::Read for Window<'_, S, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.range.is_empty() || self.stopped {
            return Ok(0);
        }
        if !(self.before_read)(self.range.start) {
            // read_exact retries Interrupted. End this view instead and let the
            // owner report cancellation outside the buffering layer.
            self.stopped = true;
            return Ok(0);
        }
        let n = (self.range.end - self.range.start).min(buf.len().min(BUFFER_BYTES) as u64) as usize;
        self.source.read_exact_at(self.range.start, &mut buf[..n])?;
        self.range.start += n as u64;
        Ok(n)
    }
}
