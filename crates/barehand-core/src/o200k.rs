//! Ordinary text only (no special token interpretation).
//! Source: https://openaipublic.blob.core.windows.net/encodings/o200k_base.tiktoken
//! SHA256: 446a9538cb6c348e3516120d7c08b09f57c36495e2acfffe59a5bf8b0cfb1a2d
//! See docs/o200k.md for the numeric merge table layout and regeneration.

use std::hash::{BuildHasher, RandomState};
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex};
use unicode_general_category::{GeneralCategory as G, get_general_category};

const TABLE: &[u8] = include_bytes!("o200k.bin");
const RANKS: usize = 199_998;
const NONE: u32 = u32::MAX;
const PREFIX: usize = 13;
const SLOTS_PER_SIDE: usize = 1 << PREFIX;

// Canonical prefix codes, grouped into consecutive ID ranges. One lookup
// gives both the bit length and the translation from code to operand.
struct Operands<'a> {
    data: &'a [u8],
    bit: usize,
    codes: Vec<(u32, u32)>,
}

impl<'a> Operands<'a> {
    fn new(data: &'a [u8]) -> Self {
        let mut starts = [0; 32];
        let mut slots = 0;
        let mut widths = Vec::with_capacity(SLOTS_PER_SIDE);
        let mut bytes = data.iter();
        while slots < SLOTS_PER_SIDE {
            let run = *bytes.next().unwrap();
            let width = usize::from(run & 31);
            let count = usize::from(run >> 5) + 1;
            widths.extend(std::iter::repeat_n(width as u8, count));
            let used = count << PREFIX.saturating_sub(width);
            starts[width] += used;
            slots += used;
        }
        let mut next = 0;
        for start in &mut starts {
            (*start, next) = (next, next + *start);
        }
        let mut codes = vec![(0, 0); SLOTS_PER_SIDE];
        let mut base = 0u32;
        for width in widths {
            let width = usize::from(width);
            let start = &mut starts[width];
            let end = *start + (1 << PREFIX.saturating_sub(width));
            let first = ((*start as u32) << (32 - PREFIX)) >> (32 - width);
            codes[*start..end].fill((64 - width as u32, base.wrapping_sub(first)));
            *start = end;
            base += 1 << width.saturating_sub(PREFIX);
        }
        Self {
            data: bytes.as_slice(),
            bit: 0,
            codes,
        }
    }

    fn read(&mut self) -> u32 {
        let word = u64::from_be_bytes(self.data[self.bit / 8..][..8].try_into().unwrap()) << (self.bit % 8);
        let (shift, offset) = self.codes[(word >> (64 - PREFIX)) as usize];
        self.bit += 64 - shift as usize;
        ((word >> shift) as u32).wrapping_add(offset)
    }
}

fn pairs() -> impl Iterator<Item = (u32, u32, u32)> {
    let split = u32::from_le_bytes(TABLE[..4].try_into().unwrap()) as usize;
    let mut left = Operands::new(&TABLE[4..]);
    let mut right = Operands::new(&TABLE[4 + split..]);
    (256..RANKS as u32).map(move |rank| (left.read(), right.read(), rank))
}

const BUCKETS: usize = 1 << 18;
const MASK: u32 = BUCKETS as u32 - 1;
static RULES: LazyLock<Rules> = LazyLock::new(Rules::build);

pub(crate) fn prewarm() {
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| {
        if LazyLock::get(&RULES).is_none() {
            let _ = std::thread::Builder::new().name("barehand-o200k".into()).spawn(|| {
                LazyLock::force(&RULES);
            });
        }
    });
}

struct Rules {
    bytes: Box<[u32; 65_536]>,
    slots: Vec<u64>,
}

// The bucket and the left ID determine the entire right ID. Each slot
// holds [next slot | left:18 | rank:18], with zero terminating a chain.
fn bucket(left: u32, right: u32) -> usize {
    ((left.wrapping_mul(0x9e37_79b9) >> 14) ^ right) as usize
}

impl Rules {
    fn build() -> Self {
        let mut bytes = vec![NONE; 65_536].into_boxed_slice();
        let mut slots = Vec::with_capacity(BUCKETS + 65_536);
        slots.resize(BUCKETS, 0u64);
        for (left, right, rank) in pairs() {
            if let (Ok(a), Ok(b)) = (u8::try_from(left), u8::try_from(right)) {
                bytes[usize::from(u16::from_be_bytes([a, b]))] = rank;
                continue;
            }
            let index = bucket(left, right);
            let entry = (u64::from(left) << 18) | u64::from(rank);
            if slots[index] == 0 {
                slots[index] = entry;
            } else {
                // Keep the lowest rank at the head without walking the chain.
                const PAIR: u64 = (1 << 36) - 1;
                let next = slots.len() as u64;
                slots.push(entry | (slots[index] & !PAIR));
                slots[index] = (slots[index] & PAIR) | (next << 36);
            }
        }
        Self {
            bytes: bytes.try_into().unwrap(),
            slots,
        }
    }

    #[inline]
    fn merge(&self, left: u32, right: u32) -> u32 {
        if let (Ok(a), Ok(b)) = (u8::try_from(left), u8::try_from(right)) {
            return self.bytes[usize::from(u16::from_be_bytes([a, b]))];
        }
        let mut entry = self.slots[bucket(left, right)];
        while entry != 0 {
            if (entry >> 18) as u32 & MASK == left {
                return entry as u32 & MASK;
            }
            let next = entry >> 36;
            if next == 0 {
                break;
            }
            entry = self.slots[next as usize];
        }
        NONE
    }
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

// A short piece fits in a contiguous list. Only the two edges touching
// the new token change. Strict comparison keeps the first minimum.
const INLINE: usize = 32;
fn small_piece(rules: &Rules, bytes: &[u8]) -> usize {
    let mut parts = [(0, NONE); INLINE];
    let mut n = bytes.len();
    for (i, &byte) in bytes.iter().enumerate() {
        parts[i].0 = u32::from(byte);
        if i > 0 {
            parts[i - 1].1 = rules.merge(parts[i - 1].0, parts[i].0);
        }
    }
    while n > 1 {
        let mut best = 0;
        for i in 1..n - 1 {
            if parts[i].1 < parts[best].1 {
                best = i;
            }
        }
        let id = parts[best].1;
        if id == NONE {
            break;
        }
        n -= 1;
        if best > 0 {
            parts[best - 1].1 = rules.merge(parts[best - 1].0, id);
        }
        if best + 1 < n {
            parts.copy_within(best + 2..=n, best + 1);
            parts[best].1 = rules.merge(id, parts[best + 1].0);
        }
        parts[best].0 = id;
    }
    n
}

// Nodes are indexed by byte offset. Adjacent live nodes are never more
// than 128 bytes apart (verified for every rank).
#[derive(Clone, Copy)]
struct Node {
    prev_len: u8,
    len: u8,
    id: u32,
}

struct Merges {
    rules: &'static Rules,
    links: Vec<Node>,
    tree: Vec<u32>,
}

impl Default for Merges {
    fn default() -> Self {
        Self {
            rules: &RULES,
            links: Vec::new(),
            tree: Vec::new(),
        }
    }
}

// A tournament over the adjacent ranks. Equal children always descend
// left. Merges only change the winning pair and its two neighbours.
fn update(tree: &mut [u32], mut i: usize, mut rank: u32) {
    while tree[i] != rank {
        tree[i] = rank;
        if i == 1 {
            break;
        }
        rank = rank.min(tree[i ^ 1]);
        i /= 2;
    }
}

impl Merges {
    fn tokens(&mut self, bytes: &[u8]) -> usize {
        let n = bytes.len();
        match n {
            0 | 1 => return n,
            2 => return 1 + usize::from(self.rules.merge(bytes[0].into(), bytes[1].into()) == NONE),
            3 => {
                let (a, b, c) = (u32::from(bytes[0]), u32::from(bytes[1]), u32::from(bytes[2]));
                let (left, right) = (self.rules.merge(a, b), self.rules.merge(b, c));
                if left == NONE && right == NONE {
                    return 3;
                }
                let joined = if left <= right {
                    self.rules.merge(left, c)
                } else {
                    self.rules.merge(a, right)
                };
                return 1 + usize::from(joined == NONE);
            }
            4..=INLINE => return small_piece(self.rules, bytes),
            _ => (),
        }
        let base = n.next_power_of_two();
        let tree = &mut self.tree;
        // Draining a piece leaves every leaf at NONE, including any padding.
        tree.resize(2 * base, NONE);
        let links = &mut self.links;
        links.clear();
        links.extend(bytes.iter().map(|&byte| Node {
            prev_len: 1,
            len: 1,
            id: u32::from(byte),
        }));
        for (dst, p) in tree[base..].iter_mut().zip(bytes.windows(2)) {
            *dst = self.rules.merge(p[0].into(), p[1].into());
        }
        for i in (1..base).rev() {
            tree[i] = tree[2 * i].min(tree[2 * i + 1]);
        }
        let mut count = n;
        while tree[1] != NONE {
            let rank = tree[1];
            let mut winner = 1;
            while winner < base {
                winner *= 2;
                winner += usize::from(tree[winner] != rank);
            }
            let left = winner - base;
            let right = left + usize::from(links[left].len);
            let len = links[left].len + links[right].len;
            let next = left + usize::from(len);
            links[left].id = rank;
            links[left].len = len;
            update(tree, base + right, NONE);
            let after = if next < n {
                links[next].prev_len = len;
                self.rules.merge(rank, links[next].id)
            } else {
                NONE
            };
            update(tree, winner, after);
            if left > 0 {
                let prev = left - usize::from(links[left].prev_len);
                update(tree, base + prev, self.rules.merge(links[prev].id, rank));
            }
            count -= 1;
        }

        count
    }
}

// Small sets keep colliding history entries from evicting one another on
// every pass. Hold only keyed fingerprints and counts, never the text.
const CACHE_MIN: usize = 64;
const SETS: usize = 512;
const WAYS: usize = 8;
#[derive(Clone, Copy, PartialEq, Eq)]
struct Key([u64; 2]);
type Line = Mutex<[(Key, u64); WAYS]>;
static CACHE: [Line; SETS] = [const { Mutex::new([(Key([0; 2]), 0); WAYS]) }; SETS];

impl Key {
    fn new(text: &str) -> Self {
        static SEEDS: LazyLock<[RandomState; 2]> = LazyLock::new(Default::default);
        Self(SEEDS.each_ref().map(|seed| seed.hash_one(text)))
    }

    fn line(self) -> &'static Line {
        &CACHE[self.0[0] as usize % SETS]
    }

    fn lookup(self) -> Option<u64> {
        self.line()
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .iter()
            .find_map(|&(key, n)| (key == self && n != 0).then_some(n))
    }

    fn insert(self, tokens: u64) {
        let mut line = self.line().lock().unwrap_or_else(|err| err.into_inner());
        if !line.iter().any(|&(key, n)| key == self && n != 0) {
            line.rotate_right(1);
            line[0] = (self, tokens);
        }
    }
}

pub(crate) fn remember(text: &str, tokens: u64) {
    if text.len() >= CACHE_MIN {
        Key::new(text).insert(tokens);
    }
}

pub(crate) fn count(text: &str) -> u64 {
    if text.len() < CACHE_MIN {
        return encode_len(text);
    }
    let key = Key::new(text);
    if let Some(count) = key.lookup() {
        return count;
    }
    let tokens = encode_len(text);
    key.insert(tokens);
    tokens
}

// Cut only where a letter/number ends before whitespace or punctuation.
// An apostrophe could still start a contraction. Never split a long run
// just to fill a worker: the merge order depends on the whole piece.
fn boundary(text: &str, near: usize) -> Option<usize> {
    let start = text.ceil_char_boundary(near);
    let mut word = false;
    for (i, c) in text[start..].char_indices().take(1024) {
        let kind = class(c);
        if word && kind == Class::Other && c != '\'' {
            return Some(start + i);
        }
        word = matches!(kind, Class::Upper | Class::Lower | Class::Shared | Class::Number);
    }
    None
}

// Nested large messages and concurrent Context reads share a worker budget.
// The caller processes the tail, or the entire input if spawning fails.
pub(super) const LANE_BYTES: usize = 128 * 1024;
const LANES: usize = 6;
static WORKERS: LazyLock<AtomicUsize> = LazyLock::new(|| {
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    AtomicUsize::new(cpus.min(LANES) - 1)
});

struct Permit;

impl Permit {
    fn take() -> Option<Self> {
        WORKERS
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .ok()
            .map(|_| Self)
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        WORKERS.fetch_add(1, Ordering::Relaxed);
    }
}

pub(super) fn partition<T: Send>(
    len: usize,
    lanes: usize,
    boundary: impl Fn(usize) -> Option<usize>,
    work: impl Fn(Range<usize>) -> T + Sync,
) -> Vec<T> {
    let lanes = lanes.min(LANES).min(len).max(1);
    std::thread::scope(|scope| {
        let mut jobs = Vec::with_capacity(lanes - 1);
        let mut start = 0;
        let work = &work;
        for lane in 1..lanes {
            let Some(end) = boundary(len / lanes * lane) else {
                continue;
            };
            let Some(permit) = Permit::take() else { break };
            let Ok(job) = std::thread::Builder::new().spawn_scoped(scope, move || {
                let _permit = permit;
                work(start..end)
            }) else {
                break;
            };
            jobs.push(job);
            start = end;
        }
        let tail = work(start..len);
        jobs.into_iter().map(|job| job.join().unwrap()).chain([tail]).collect()
    })
}

pub(crate) fn encode_len(text: &str) -> u64 {
    let lanes = text.len() / LANE_BYTES;
    if lanes < 2 || WORKERS.load(Ordering::Relaxed) == 0 {
        return serial(text);
    }
    partition(text.len(), lanes, |i| boundary(text, i), |range| serial(&text[range]))
        .into_iter()
        .sum()
}

fn serial(mut text: &str) -> u64 {
    if text.len() <= 1 {
        return text.len() as u64;
    }
    let mut merges = Merges::default();
    let mut total = 0;
    // Borrowed pieces live only for this serial run. Small inputs skip initialization.
    let mut cache;
    let recent: &mut [_] = if text.len() >= 512 {
        cache = [(&[][..], 0); 512];
        &mut cache
    } else {
        &mut []
    };
    while !text.is_empty() {
        // ASCII triples always encode as one token. Leave any suffix shorter
        // than three to the Unicode scanner (it can join non-ASCII digits).
        if let [a, b, c, ..] = text.as_bytes()
            && a.is_ascii_digit()
            && b.is_ascii_digit()
            && c.is_ascii_digit()
        {
            total += 1;
            text = &text[3..];
            continue;
        }
        let (piece, rest) = text.split_at(piece_len(text));
        let bytes = piece.as_bytes();
        total += if bytes.len() >= 4 && !recent.is_empty() {
            let first = u32::from_le_bytes(bytes[..4].try_into().unwrap());
            let last = u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap());
            let hash = first.wrapping_mul(0x9e37_79b9) ^ last.wrapping_mul(0x85eb_ca6b);
            let entry = &mut recent[(hash >> 23) as usize];
            if entry.0 != bytes {
                *entry = (bytes, merges.tokens(bytes));
            }
            entry.1
        } else {
            merges.tokens(bytes)
        };
        text = rest;
    }
    total as u64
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
                let digits = format!("{value:0width$}");
                assert_eq!(Merges::default().tokens(digits.as_bytes()), 1);
                assert_eq!(count(&digits), 1);
            }
        }
    }

    #[test]
    fn mixed_numbers_and_long_runs_follow_the_same_piece_boundaries() {
        for unit in ["12٣4½", "中文汉字abc", "\u{301}BBϿ", "1234567\n", "🦀💡", " ()"] {
            let input = unit.repeat(400);
            let mut rest = input.as_str();
            let mut expected = 0;
            let mut merges = Merges::default();
            while !rest.is_empty() {
                let (piece, tail) = rest.split_at(piece_len(rest));
                expected += merges.tokens(piece.as_bytes()) as u64;
                rest = tail;
            }
            assert_eq!(encode_len(&input), expected);
            assert_eq!(count(&input), expected);
        }
    }

    #[test]
    fn partitions_preserve_whole_pieces_and_match_serial_counts() {
        let unit = "a\u{301}BBϿ we'll 中文！１２3𝟚 and Δ'ſ /\r\n  📁";
        let mut cuts = 0;
        for i in 0..unit.len() {
            if let Some(end) = boundary(unit, i) {
                let (left, right) = unit.split_at(end);
                assert_eq!(serial(left) + serial(right), serial(unit), "cut at {end}");
                cuts += 1;
            }
        }
        assert!(cuts > 0);
        assert_eq!(boundary("won't", 0), None);
        assert_eq!(boundary(&"汉".repeat(2048), 1), None);
        let long = unit.repeat(15_000);
        assert_eq!(encode_len(&long), serial(&long));
    }

    #[test]
    fn every_rank_has_exactly_one_pair_of_preceding_operands() {
        let mut lengths = vec![1u16; 256];
        for (left, right, rank) in pairs() {
            assert!(rank > left && rank > right);
            assert_eq!(RULES.merge(left, right), rank);
            lengths.push(lengths[left as usize] + lengths[right as usize]);
        }
        assert_eq!(lengths.len(), RANKS);
        assert_eq!(lengths.into_iter().max(), Some(128));
    }
}
