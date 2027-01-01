use super::Error;
use super::source::{Input, Source};
use std::io::{self, Read};

pub(crate) const FIXED_BYTES: usize = 24;
pub(crate) const MAX_TENSORS: u64 = 100_000;
const MAX_KV: u64 = 16_384;
const MAGIC: [u8; 4] = *b"GGUF";
const VERSION: u32 = 3;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FixedHeader {
    pub(crate) tensors: u64,
    pub(crate) kv: u64,
}

/// Only the fixed little-endian v3 prefix. No speculative read-ahead or storage
/// proportional to either declaration. Directory validation is a separate step.
pub(crate) fn read_fixed(source: &(impl Source + ?Sized)) -> Result<FixedHeader, Error> {
    let mut bytes = [0; FIXED_BYTES];
    source.read_exact_at(0, &mut bytes)?;
    let mut cursor = bytes.as_slice();
    let magic = take(&mut cursor);
    if magic != MAGIC {
        return Err(Error::Magic {
            offset: 0,
            expected: MAGIC,
            actual: magic,
        });
    }
    let version = u32::from_le_bytes(take(&mut cursor));
    if version != VERSION {
        return Err(Error::Version {
            offset: 4,
            expected: VERSION,
            actual: version,
        });
    }
    let tensors = u64::from_le_bytes(take(&mut cursor));
    let kv = u64::from_le_bytes(take(&mut cursor));
    if !(1..=MAX_TENSORS).contains(&tensors) {
        return Err(Error::Count {
            offset: 8,
            min: 1,
            max: MAX_TENSORS,
            actual: tensors,
        });
    }
    if kv > MAX_KV {
        return Err(Error::Count {
            offset: 16,
            min: 0,
            max: MAX_KV,
            actual: kv,
        });
    }
    Ok(FixedHeader { tensors, kv })
}

fn take<const N: usize>(cursor: &mut &[u8]) -> [u8; N] {
    let (field, tail) = cursor.split_first_chunk().expect("fixed layout: 4 + 4 + 8 + 8 bytes");
    *cursor = tail;
    *field
}

pub(crate) fn bytes<const N: usize>(r: &mut impl Read) -> io::Result<[u8; N]> {
    let mut b = [0; N];
    r.read_exact(&mut b)?;
    Ok(b)
}

pub(crate) fn u32le(r: &mut impl Read) -> io::Result<u32> {
    Ok(u32::from_le_bytes(bytes(r)?))
}

pub(crate) fn u64le(r: &mut impl Read) -> io::Result<u64> {
    Ok(u64::from_le_bytes(bytes(r)?))
}

/// Called only after the field-specific length and allocation limits are enforced.
pub(crate) fn utf8(r: &mut impl Input, len: u64) -> io::Result<String> {
    r.require(len)?;
    let mut data = vec![0; len as usize];
    let offset = r.position();
    r.read_exact(&mut data)?;
    String::from_utf8(data).map_err(|_| {
        Error::Metadata {
            offset,
            reason: "invalid UTF-8",
        }
        .into()
    })
}
