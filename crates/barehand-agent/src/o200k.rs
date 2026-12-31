//! Ordinary text only (no special token interpretation), for shell receipts.
//! Source: https://openaipublic.blob.core.windows.net/encodings/o200k_base.tiktoken
//! SHA256: 446a9538cb6c348e3516120d7c08b09f57c36495e2acfffe59a5bf8b0cfb1a2d
//! See docs/o200k.md for the numeric merge table layout and regeneration.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use unicode_general_category::{GeneralCategory as G, get_general_category};

const TABLE: &[u8] = include_bytes!("o200k.bin");
const BYTE_PAIRS: usize = 65536 * 3;
const OFFSETS: usize = 65537 * 4;
const NONE: u32 = u32::MAX;

fn merge(left: u32, right: u32) -> u32 {
    if (left | right) < 256 {
        let index = ((left << 8) | right) as usize * 3;
        let rank = u32::from_le_bytes(TABLE[index..][..4].try_into().unwrap()) & 0xff_ffff;
        return if rank == 0 { NONE } else { rank };
    }
    // Bucket and key together identify both 18-bit operands without collisions.
    let bucket = ((left.wrapping_mul(0x9e37_79b9) >> 15) ^ right) as u16;
    let key = (left << 2) | (right >> 16);
    let offset = BYTE_PAIRS + usize::from(bucket) * 4;
    let mut pos = u32::from_le_bytes(TABLE[offset..][..4].try_into().unwrap()) as usize;
    let end = u32::from_le_bytes(TABLE[offset + 4..][..4].try_into().unwrap()) as usize;
    let records = &TABLE[BYTE_PAIRS + OFFSETS..];
    while pos < end {
        let record = u64::from_le_bytes(records[pos..][..8].try_into().unwrap());
        if record as u32 & 0xf_ffff == key {
            return (record >> 20) as u32 & 0x3_ffff;
        }
        pos += 5;
    }
    NONE
}

// The two word branches in o200k_base share modifiers, marks and uncased letters.
// An uppercase run prefers to end on the last shared character if no lowercase follows.
#[derive(PartialEq, Eq, Clone, Copy)]
enum Class {
    Upper,
    Lower,
    Shared,
    Mark,
    Number,
    Other,
}

fn class(c: char) -> Class {
    match c {
        'A'..='Z' => Class::Upper,
        'a'..='z' => Class::Lower,
        '0'..='9' => Class::Number,
        c if c.is_ascii() => Class::Other,
        _ => match get_general_category(c) {
            G::UppercaseLetter | G::TitlecaseLetter => Class::Upper,
            G::LowercaseLetter => Class::Lower,
            G::OtherLetter | G::ModifierLetter => Class::Shared,
            G::NonspacingMark | G::EnclosingMark | G::SpacingMark => Class::Mark,
            G::DecimalNumber | G::LetterNumber | G::OtherNumber => Class::Number,
            _ => Class::Other,
        },
    }
}

fn contraction(rest: &str) -> usize {
    let Some(suffix) = rest.strip_prefix('\'') else {
        return 0;
    };
    match suffix.as_bytes() {
        [b's' | b'S' | b't' | b'T' | b'm' | b'M' | b'd' | b'D', ..] => 2,
        [b'r' | b'R' | b'v' | b'V', b'e' | b'E', ..] | [b'l' | b'L', b'l' | b'L', ..] => 3,
        _ if suffix.starts_with('ſ') => 3,
        _ => 0,
    }
}

fn piece_len(text: &str) -> usize {
    use Class::*;
    let first = text.chars().next().unwrap();
    let kind = class(first);
    if kind == Number {
        return text
            .chars()
            .take(3)
            .take_while(|&c| class(c) == Number)
            .map(char::len_utf8)
            .sum();
    }
    let prefix = matches!(kind, Other | Mark) && !matches!(first, '\r' | '\n');
    let start = if prefix { first.len_utf8() } else { 0 };
    let mut end = start;
    let mut lower = false;
    let mut last_shared = 0;
    for ch in text[start..].chars() {
        match class(ch) {
            Upper if !lower => (),
            Lower => lower = true,
            Mark | Shared => last_shared = end + ch.len_utf8(),
            _ => break,
        }
        end += ch.len_utf8();
    }
    if end > start || kind == Mark {
        if !lower {
            if last_shared > 0 {
                end = last_shared;
            } else if kind == Mark {
                end = start;
            }
        }
        return end + contraction(&text[end..]);
    }
    // Punctuation absorbs one leading space and trailing newlines / slashes.
    let mut punct = usize::from(first == ' ');
    for ch in text[punct..].chars() {
        if ch.is_whitespace() || !matches!(class(ch), Other | Mark) {
            break;
        }
        punct += ch.len_utf8();
    }
    if punct > usize::from(first == ' ') {
        return punct
            + text.as_bytes()[punct..]
                .iter()
                .take_while(|b| matches!(b, b'\r' | b'\n' | b'/'))
                .count();
    }
    let (mut whitespace, mut previous, mut newline) = (0, 0, 0);
    for ch in text.chars().take_while(|c| c.is_whitespace()) {
        previous = whitespace;
        whitespace += ch.len_utf8();
        if matches!(ch, '\r' | '\n') {
            newline = whitespace;
        }
    }
    if newline > 0 {
        newline
    } else if whitespace < text.len() && previous > 0 {
        previous
    } else {
        whitespace
    }
}

// Short pieces need only a compact ordered list. Update the two affected edges
// after a merge, resolving ties at the leftmost occurrence like tiktoken.
const INLINE: usize = 32;
fn small_piece(bytes: &[u8]) -> usize {
    let mut ids = [0; INLINE];
    let mut ranks = [NONE; INLINE];
    let mut n = bytes.len();
    for (i, &byte) in bytes.iter().enumerate() {
        ids[i] = u32::from(byte);
        if i > 0 {
            ranks[i - 1] = merge(ids[i - 1], ids[i]);
        }
    }
    while n > 1 {
        let mut best = 0;
        for i in 1..n - 1 {
            if ranks[i] < ranks[best] {
                best = i;
            }
        }
        let id = ranks[best];
        if id == NONE {
            break;
        }
        ids[best] = id;
        ids.copy_within(best + 2..n, best + 1);
        ranks.copy_within(best + 2..n, best + 1);
        n -= 1;
        if best > 0 {
            ranks[best - 1] = merge(ids[best - 1], id);
        }
        if best + 1 < n {
            ranks[best] = merge(id, ids[best + 1]);
        }
    }
    n
}

#[derive(Clone, Copy)]
struct Node {
    prev: usize,
    next: usize,
    id: u32,
    rank: u32,
}

// Avoid quadratic scans for long runs (minified output, base64, whitespace).
#[derive(Default)]
struct Merges {
    links: Vec<Node>,
    pairs: BinaryHeap<Reverse<(u32, usize)>>,
}

impl Merges {
    fn queue(&mut self, left: usize) {
        let Node { next, id, .. } = self.links[left];
        let rank = merge(id, self.links[next].id);
        self.links[left].rank = rank;
        if rank != NONE {
            self.pairs.push(Reverse((rank, left)));
        }
    }

    fn tokens(&mut self, bytes: &[u8]) -> usize {
        let n = bytes.len();
        match n {
            0 | 1 => return n,
            2 => return 1 + usize::from(merge(bytes[0].into(), bytes[1].into()) == NONE),
            3..=INLINE => return small_piece(bytes),
            _ => (),
        }
        self.links.clear();
        self.links.extend(bytes.iter().enumerate().map(|(i, &byte)| Node {
            prev: i.saturating_sub(1),
            next: i + 1,
            id: byte.into(),
            rank: NONE,
        }));
        for i in 0..n - 1 {
            self.queue(i);
        }
        let mut count = n;
        while let Some(Reverse((rank, left))) = self.pairs.pop() {
            let Node {
                prev,
                next: right,
                rank: current,
                ..
            } = self.links[left];
            if current != rank {
                continue;
            }
            count -= 1;
            let next = self.links[right].next;
            self.links[right].rank = NONE;
            self.links[left] = Node {
                prev,
                next,
                id: rank,
                rank: NONE,
            };
            if left > 0 {
                self.queue(prev);
            }
            if next < n {
                self.links[next].prev = left;
                self.queue(left);
            }
        }
        count
    }
}

pub(crate) fn count(mut text: &str) -> usize {
    let mut merges = Merges::default();
    let mut total = 0;
    while !text.is_empty() {
        let (piece, rest) = text.split_at(piece_len(text));
        total += merges.tokens(piece.as_bytes());
        text = rest;
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_text_matches_o200k_base() {
        for (input, expected) in [
            ("", 0),
            ("Hello, world!", 4),
            ("你好，世界！", 4),
            (" I'm we'Re THAT's she'll 'm shouldn't test?!\r\n路径C:\\工作区", 17),
            ("a\u{301}BBϿBA1", 7),
            ("a\n\n   \t👩‍💻!\r\n", 10),
            ("お誕生日おめでとう", 8),
            ("antidisestablishmentarianism", 6),
            ("2 + 2 = 4", 7),
            ("🦀📁x1234567\n", 10),
        ] {
            assert_eq!(count(input), expected, "{input:?}");
        }
        assert_eq!(count(&" ".repeat(128)), 1);
        assert_eq!(count(&"a".repeat(40_000)), 5_000);
    }

    #[test]
    fn all_decimal_groups_in_the_receipt_are_single_tokens() {
        for width in 1..=3 {
            for value in 0..10usize.pow(width as u32) {
                assert_eq!(count(&format!("{value:0width$}")), 1);
            }
        }
    }

    #[test]
    fn every_rank_has_exactly_one_pair_of_preceding_operands() {
        let mut seen = vec![false; 199_998];
        let mut verify = |left, right, rank: u32| {
            assert!(rank > left && rank > right);
            assert!(!std::mem::replace(&mut seen[rank as usize], true));
            assert_eq!(merge(left, right), rank);
        };
        for (i, word) in TABLE[..BYTE_PAIRS].as_chunks::<3>().0.iter().enumerate() {
            let rank = u32::from_le_bytes([word[0], word[1], word[2], 0]);
            if rank != 0 {
                verify((i >> 8) as u32, (i & 255) as u32, rank);
            }
        }
        let offsets = &TABLE[BYTE_PAIRS..BYTE_PAIRS + OFFSETS];
        let body = &TABLE[BYTE_PAIRS + OFFSETS..];
        for bucket in 0..65536 {
            let pos = |i: usize| u32::from_le_bytes(offsets[4 * i..][..4].try_into().unwrap()) as usize;
            let (records, rest) = body[pos(bucket)..pos(bucket + 1)].as_chunks::<5>();
            assert!(rest.is_empty());
            for chunk in records {
                let bits = u64::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], 0, 0, 0]);
                let left = (bits as u32 >> 2) & 0x3_ffff;
                let low = ((left.wrapping_mul(0x9e37_79b9) >> 15) ^ bucket as u32) & 65535;
                let right = ((bits as u32 & 3) << 16) | low;
                verify(left, right, (bits >> 20) as u32);
            }
        }
        assert!(seen[256..].iter().all(|&v| v));
    }
}
