//! Shared bounded inputs and GGUF decoding. No weight or tokenizer materialization.

pub(crate) mod gguf;
pub(crate) mod kv;
pub(crate) mod source;
pub(crate) mod tensor;

#[cfg(test)]
mod tests;

use std::{fmt, io};

/// Byte offsets are absolute within one shard. Never include paths or file contents
/// in user-facing messages. Keep the offending field for callers doing diagnostics.
#[derive(Debug)]
pub(crate) enum Error {
    Overflow {
        offset: u64,
        len: u64,
    },
    ShortRead {
        offset: u64,
        expected: u64,
        actual: u64,
    },
    Io {
        offset: u64,
        source: io::Error,
    },
    Magic {
        offset: u64,
        expected: [u8; 4],
        actual: [u8; 4],
    },
    Version {
        offset: u64,
        expected: u32,
        actual: u32,
    },
    Metadata {
        offset: u64,
        reason: &'static str,
    },
    Count {
        offset: u64,
        min: u64,
        max: u64,
        actual: u64,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Overflow { offset, len } => write!(f, "range overflow at byte {offset} (length {len})"),
            Self::ShortRead {
                offset,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "short read at byte {offset}: expected {expected} bytes, got {actual}"
                )
            }
            Self::Io { offset, source } => write!(f, "I/O failure at byte {offset}: {}", source.kind()),
            Self::Magic {
                offset,
                expected,
                actual,
            } => {
                let reason = if actual.iter().eq(expected.iter().rev()) {
                    "reversed GGUF magic"
                } else {
                    "invalid GGUF magic"
                };
                write!(f, "{reason} at byte {offset}")
            }
            Self::Version {
                offset,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "unsupported GGUF version at byte {offset}: expected {expected}, got {actual}"
                )
            }
            Self::Metadata { offset, reason } => write!(f, "{reason} at byte {offset}"),
            Self::Count {
                offset,
                min,
                max,
                actual,
            } => {
                write!(
                    f,
                    "invalid count at byte {offset}: expected {min}..={max}, got {actual}"
                )
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<Error> for io::Error {
    fn from(error: Error) -> Self {
        let kind = match &error {
            Error::Io { source, .. } => source.kind(),
            Error::ShortRead { .. } => io::ErrorKind::UnexpectedEof,
            _ => io::ErrorKind::InvalidData,
        };
        Self::new(kind, error)
    }
}
