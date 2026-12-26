//! A small, dependency-free Base64 implementation.

/// Standard Base64 with padding, as used by data URIs and JSON payloads.
pub fn encode(input: &[u8]) -> String {
    let mut out = String::new();
    encode_into(&mut out, input);
    out
}

/// Append directly into an existing payload instead of making another full-sized string.
pub fn encode_into(out: &mut String, input: &[u8]) {
    append(
        out,
        input,
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/",
        true,
    );
}

/// Base64url without padding, for OAuth PKCE verifiers and JWT segments.
pub fn encode_urlsafe(input: &[u8]) -> String {
    let mut out = String::new();
    append(
        &mut out,
        input,
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_",
        false,
    );
    out
}

fn append(out: &mut String, input: &[u8], alphabet: &[u8; 64], pad: bool) {
    out.reserve(input.len().div_ceil(3) * 4);
    let symbol = |value: u8| alphabet[usize::from(value & 63)] as char;
    let (triples, tail) = input.as_chunks::<3>();
    for &[a, b, c] in triples {
        out.push(symbol(a >> 2));
        out.push(symbol((a << 4) | (b >> 4)));
        out.push(symbol((b << 2) | (c >> 6)));
        out.push(symbol(c));
    }
    if let Some(&a) = tail.first() {
        let b = tail.get(1).copied().unwrap_or_default();
        out.push(symbol(a >> 2));
        out.push(symbol((a << 4) | (b >> 4)));
        if tail.len() == 2 {
            out.push(symbol(b << 2));
        } else if pad {
            out.push('=');
        }
        if pad {
            out.push('=');
        }
    }
}

/// Decode standard Base64. Whitespace is ignored; invalid characters and impossible lengths are
/// errors. Padding may be omitted.
pub fn decode(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len().div_ceil(4) * 3);
    let mut acc = 0u32;
    let mut bits = 0u32;
    let mut padding = 0;
    for c in input.bytes() {
        if c.is_ascii_whitespace() {
            continue;
        }
        if c == b'=' {
            padding += 1;
            if padding > 2 {
                return Err("invalid base64 padding".into());
            }
            continue;
        }
        if padding != 0 {
            return Err("invalid base64 padding".into());
        }
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err(format!("invalid base64 character {:?}", c as char)),
        } as u32;
        acc = (acc << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xFF) as u8);
        }
    }
    if bits == 6 {
        return Err("base64 has an impossible length".into());
    }
    if padding != 0 && bits != padding * 2 {
        return Err("invalid base64 padding".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        for len in 0..40 {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            let text = encode(&bytes);
            assert_eq!(decode(&text).unwrap(), bytes);
            assert_eq!(decode(&encode_urlsafe(&bytes)).unwrap(), bytes);
            let mut prefixed = "prefix,".to_owned();
            encode_into(&mut prefixed, &bytes);
            assert_eq!(&prefixed[7..], text);
        }
        assert_eq!(encode(b"Man"), "TWFu");
        assert_eq!(encode(b"Ma"), "TWE=");
        assert_eq!(encode_urlsafe(&[251, 255]), "-_8");
    }

    #[test]
    fn whitespace_and_optional_padding_are_not_interchangeable_with_broken_padding() {
        assert_eq!(decode(" T W E =\n").unwrap(), b"Ma");
        assert_eq!(decode("TQ").unwrap(), b"M");
        for bad in ["T", "===", "=", "TWE==", "TQ=", "T=W=E", "TWFu="] {
            assert!(decode(bad).is_err(), "{bad}");
        }
    }
}
