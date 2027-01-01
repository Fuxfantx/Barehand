//! One pass over the GGUF metadata. Keep scalar values, not the vocabulary. Only
//! explicitly requested text is decoded; a GGUF string may carry arbitrary bytes.
use super::Error;
use super::gguf::{bytes, u32le, u64le, utf8};
use super::source::{BUFFER_BYTES, Input, Source};
use std::collections::{HashMap, hash_map::Entry};
use std::io;
use std::ops::Range;

const MAX_KEY: u64 = 1024;
const MAX_STRING: u64 = 1 << 20;
const MAX_TEXT_BYTES: u64 = 2 << 20;
const MAX_ELEMENTS: u64 = 2_000_000;
const MAX_DEPTH: u8 = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    U8,
    I8,
    U16,
    I16,
    U32,
    I32,
    F32,
    Bool,
    String,
    Array,
    U64,
    I64,
    F64,
}

fn invalid(offset: u64, reason: &'static str) -> io::Error {
    Error::Metadata { offset, reason }.into()
}

fn kind(r: &mut impl Input) -> io::Result<Kind> {
    Ok(match u32le(r)? {
        0 => Kind::U8,
        1 => Kind::I8,
        2 => Kind::U16,
        3 => Kind::I16,
        4 => Kind::U32,
        5 => Kind::I32,
        6 => Kind::F32,
        7 => Kind::Bool,
        8 => Kind::String,
        9 => Kind::Array,
        10 => Kind::U64,
        11 => Kind::I64,
        12 => Kind::F64,
        _ => return Err(invalid(r.position() - 4, "unknown GGUF type")),
    })
}

/// Absolute payload range, excluding the element type and count. For string
/// elements the range includes each u64 length prefix, even for empty strings.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Array {
    pub(crate) kind: Kind,
    pub(crate) count: u64,
    pub(crate) bytes: Range<u64>,
}

#[derive(Debug, PartialEq)]
pub(crate) enum Value {
    Unsigned(u64),
    Signed(i64),
    F32(f32),
    F64(f64),
    Bool(bool),
    Text(String),
    Bytes(Range<u64>),
    Array(Array),
}

/// Temporary, bounded by the fixed header's KV count. Missing fields are
/// distinct from present fields with the wrong wire type or numeric range.
#[derive(Debug, Default)]
pub(crate) struct Metadata(HashMap<String, (u64, Value)>);

impl Metadata {
    /// The wire type's absolute offset, followed by its decoded value.
    pub(crate) fn get(&self, key: &str) -> Option<&(u64, Value)> {
        self.0.get(key)
    }
    pub(crate) fn number(&self, key: &str) -> io::Result<Option<u32>> {
        let Some((at, value)) = self.get(key) else {
            return Ok(None);
        };
        match value {
            Value::Unsigned(n) => u32::try_from(*n),
            Value::Signed(n) => u32::try_from(*n),
            _ => return Err(invalid(*at, "expected integer")),
        }
        .map(Some)
        .map_err(|_| invalid(*at, "integer out of u32 range"))
    }

    pub(crate) fn take_text(&mut self, key: &str) -> io::Result<Option<String>> {
        match self.0.remove(key) {
            Some((_, Value::Text(s))) => Ok(Some(s)),
            Some((at, _)) => Err(invalid(at, "expected text")),
            None => Ok(None),
        }
    }

    pub(crate) fn take_array(&mut self, key: &str, expected: Kind) -> io::Result<Option<Array>> {
        match self.0.remove(key) {
            Some((_, Value::Array(a))) if a.kind == expected => Ok(Some(a)),
            Some((at, _)) => Err(invalid(at, "unexpected array type")),
            None => Ok(None),
        }
    }

    /// Non-primary shards may omit model metadata, never redefine it. Compare the
    /// actual bytes of repeated lazy fields, not just counts or file-local ranges.
    /// The usual split-only secondary needs no scratch buffer or additional reads.
    pub(crate) fn check_secondary(
        &self,
        first: &Self,
        source: &impl Source,
        primary: &impl Source,
        cancelled: &impl Fn() -> bool,
    ) -> io::Result<()> {
        let mut scratch = Vec::new();
        for (key, (at, value)) in &self.0 {
            check_cancel(cancelled)?;
            // Checked separately against the file group and its ordinal.
            if matches!(key.as_str(), "split.no" | "split.count" | "split.tensors.count") {
                continue;
            }
            let mismatch = || invalid(*at, "conflicting shard metadata");
            let (_, other) = first.get(key).ok_or_else(mismatch)?;
            let (a, b) = match (value, other) {
                (Value::Array(a), Value::Array(b)) if a.kind == b.kind && a.count == b.count => (&a.bytes, &b.bytes),
                (Value::Bytes(a), Value::Bytes(b)) => (a, b),
                (Value::F32(a), Value::F32(b)) if a.to_bits() == b.to_bits() => continue,
                (Value::F64(a), Value::F64(b)) if a.to_bits() == b.to_bits() => continue,
                _ if value == other => continue,
                _ => return Err(mismatch()),
            };
            if a.end - a.start != b.end - b.start {
                return Err(mismatch());
            }
            let mut pos = 0;
            while pos < a.end - a.start {
                check_cancel(cancelled)?;
                let n = (a.end - a.start - pos).min(BUFFER_BYTES as u64) as usize;
                scratch.resize(2 * n, 0);
                let (left, right) = scratch.split_at_mut(n);
                source.read_exact_at(a.start + pos, left)?;
                primary.read_exact_at(b.start + pos, right)?;
                if left != right {
                    return Err(mismatch());
                }
                pos += n as u64;
            }
        }
        Ok(())
    }
}

fn length(r: &mut impl Input, min: u64, max: u64) -> io::Result<u64> {
    let actual = u64le(r)?;
    if !(min..=max).contains(&actual) {
        return Err(Error::Count {
            offset: r.position() - 8,
            min,
            max,
            actual,
        }
        .into());
    }
    Ok(actual)
}

fn text(r: &mut impl Input, budget: &mut u64, min: u64, max: u64) -> io::Result<String> {
    if *budget < min {
        return Err(invalid(r.position(), "metadata text budget exhausted"));
    }
    let len = length(r, min, max.min(*budget))?;
    *budget -= len;
    utf8(r, len)
}

fn check_cancel(cancelled: &impl Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        return Err(io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

fn booleans(r: &mut impl Input, mut len: u64) -> io::Result<()> {
    r.require(len)?;
    while len != 0 {
        let buf = r.fill_buf()?;
        if buf.is_empty() {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let n = len.min(buf.len() as u64) as usize;
        if let Some(i) = buf[..n].iter().position(|&b| b > 1) {
            return Err(invalid(r.position() + i as u64, "invalid boolean"));
        }
        r.consume(n);
        len -= n as u64;
    }
    Ok(())
}

/// Vocabularies have hundreds of thousands of short strings. Walk complete
/// records directly in the current buffer, polling even for empty strings.
fn strings(r: &mut impl Input, count: u64, cancelled: &impl Fn() -> bool) -> io::Result<()> {
    for batch in (0..count).step_by(4096) {
        check_cancel(cancelled)?;
        let mut left = (count - batch).min(4096);
        while left != 0 {
            let buf = r.fill_buf()?;
            // The buffer itself bounds the common path. Keep the hot loop to
            // one dependent prefix read and a single remaining-length check.
            let mut rest = &buf[..buf.len().min(MAX_STRING as usize)];
            let available = rest.len();
            while left != 0
                && let Some((prefix, payload)) = rest.split_first_chunk::<8>()
                && let Ok(n) = usize::try_from(u64::from_le_bytes(*prefix))
                && let Some(next) = payload.get(n..)
            {
                rest = next;
                left -= 1;
            }
            let used = available - rest.len();
            r.consume(used);
            if left != 0 {
                // Split prefix, long payload or invalid length. The normal
                // checked path handles refills and reports the absolute offset.
                let len = length(r, 0, MAX_STRING)?;
                r.skip_bytes(len)?;
                left -= 1;
            }
        }
    }
    Ok(())
}

fn array(r: &mut impl Input, left: &mut u64, depth: u8, cancelled: &impl Fn() -> bool) -> io::Result<Array> {
    if depth > MAX_DEPTH {
        return Err(invalid(r.position(), "array nesting limit exceeded"));
    }
    let kind = kind(r)?;
    let count = length(r, 0, *left)?;
    *left -= count;
    let start = r.position();
    // All widths are at most 8; the count is already capped by MAX_ELEMENTS.
    match kind {
        Kind::Bool => booleans(r, count)?,
        Kind::U8 | Kind::I8 => r.skip_bytes(count)?,
        Kind::U16 | Kind::I16 => r.skip_bytes(count * 2)?,
        Kind::U32 | Kind::I32 | Kind::F32 => r.skip_bytes(count * 4)?,
        Kind::U64 | Kind::I64 | Kind::F64 => r.skip_bytes(count * 8)?,
        Kind::String => strings(r, count, cancelled)?,
        Kind::Array => {
            for i in 0..count {
                if i % 4096 == 0 {
                    check_cancel(cancelled)?;
                }
                array(r, left, depth + 1, cancelled)?;
            }
        }
    }
    Ok(Array {
        kind,
        count,
        bytes: start..r.position(),
    })
}

/// `count` comes from `read_fixed`; never reserve capacity from a declaration.
/// The caller supplies byte limits only for scalar strings it needs as UTF-8.
pub(crate) fn read(
    r: &mut impl Input,
    count: u64,
    cancelled: &impl Fn() -> bool,
    text_limit: impl Fn(&str) -> Option<u64>,
) -> io::Result<Metadata> {
    let mut fields = Metadata::default();
    let mut available = MAX_TEXT_BYTES;
    let mut elements = MAX_ELEMENTS;
    for _ in 0..count {
        check_cancel(cancelled)?;
        let at = r.position();
        let key = text(r, &mut available, 1, MAX_KEY)?;
        if key.contains('\0') {
            return Err(invalid(at, "invalid metadata key"));
        }
        let Entry::Vacant(entry) = fields.0.entry(key) else {
            return Err(invalid(at, "duplicate metadata key"));
        };
        let at = r.position();
        let value = match kind(r)? {
            Kind::U8 => Value::Unsigned(u8::from_le_bytes(bytes(r)?).into()),
            Kind::I8 => Value::Signed(i8::from_le_bytes(bytes(r)?).into()),
            Kind::U16 => Value::Unsigned(u16::from_le_bytes(bytes(r)?).into()),
            Kind::I16 => Value::Signed(i16::from_le_bytes(bytes(r)?).into()),
            Kind::U32 => Value::Unsigned(u32le(r)?.into()),
            Kind::I32 => Value::Signed(i32::from_le_bytes(bytes(r)?).into()),
            Kind::F32 => Value::F32(f32::from_le_bytes(bytes(r)?)),
            Kind::U64 => Value::Unsigned(u64le(r)?),
            Kind::I64 => Value::Signed(i64::from_le_bytes(bytes(r)?)),
            Kind::F64 => Value::F64(f64::from_le_bytes(bytes(r)?)),
            Kind::Bool => match bytes(r)? {
                [0] => Value::Bool(false),
                [1] => Value::Bool(true),
                _ => return Err(invalid(at + 4, "invalid boolean")),
            },
            Kind::String => match text_limit(entry.key()) {
                Some(max) => Value::Text(text(r, &mut available, 0, max.min(MAX_STRING))?),
                None => {
                    let len = length(r, 0, MAX_STRING)?;
                    let start = r.position();
                    r.skip_bytes(len)?;
                    Value::Bytes(start..r.position())
                }
            },
            Kind::Array => Value::Array(array(r, &mut elements, 1, cancelled)?),
        };
        entry.insert((at, value));
    }
    Ok(fields)
}

#[cfg(test)]
#[path = "kv_tests.rs"]
mod tests;
