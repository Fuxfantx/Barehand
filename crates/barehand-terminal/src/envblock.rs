//! The environment block one terminal child receives.
//!
//! Keep names in Windows environment order. The spelling of the last assignment wins.

use std::ffi::OsString;

/// A Windows environment block under construction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EnvBlock {
    entries: Vec<(String, String)>,
}

impl EnvBlock {
    /// A new, empty block.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A snapshot of this process's environment, case-folded to one entry per name.
    #[must_use]
    pub fn from_process() -> Self {
        let mut block = Self::new();
        for (key, value) in std::env::vars_os() {
            block.set(os_to_string(key), os_to_string(value));
        }
        block
    }

    /// Set a name, replacing any existing entry that differs only by case.
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.assign(key.into(), value, true);
    }

    /// Set a name only when it is not already present.
    pub fn set_default(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.assign(key.into(), value, false);
    }

    fn assign(&mut self, key: String, value: impl Into<String>, replace: bool) {
        if key.is_empty() || key.contains(['=', '\0']) {
            return;
        }
        let at = self
            .entries
            .binary_search_by(|(name, _)| sort_key(name).cmp(sort_key(&key)));
        if !replace && at.is_ok() {
            return;
        }
        let value = value.into();
        if value.contains('\0') {
            return;
        }
        match at {
            Ok(i) => self.entries[i] = (key, value),
            Err(i) => self.entries.insert(i, (key, value)),
        }
    }

    /// The `CreateProcessW` environment: `K=V\0` per entry, then a final `\0`.
    /// Entries are ordered case-insensitively, as `CreateProcessW` requires of Unicode blocks.
    #[must_use]
    pub fn wide(&self) -> Vec<u16> {
        if self.entries.is_empty() {
            return vec![0, 0];
        }
        // UTF-8 byte length is always >= UTF-16 unit length, so this reserves once without underflowing.
        let capacity = self.entries.iter().map(|(k, v)| k.len() + v.len() + 2).sum::<usize>() + 1;
        let mut out = Vec::with_capacity(capacity);
        for (key, value) in &self.entries {
            out.extend(key.encode_utf16());
            out.push('=' as u16);
            out.extend(value.encode_utf16());
            out.push(0);
        }
        out.push(0);
        out
    }
}

fn sort_key(name: &str) -> impl Iterator<Item = u16> + '_ {
    // Ordinal case folding never expands one code unit into several (ß and SS are distinct).
    name.encode_utf16().map(|unit| {
        if unit < 128 {
            return (unit as u8).to_ascii_uppercase() as u16;
        }
        let Some(ch) = char::from_u32(u32::from(unit)) else {
            return unit;
        };
        let mut upper = ch.to_uppercase();
        match (upper.next(), upper.next()) {
            (Some(ch), None) => u16::try_from(ch as u32).unwrap_or(unit),
            _ => unit,
        }
    })
}

fn os_to_string(text: OsString) -> String {
    text.into_string().unwrap_or_else(|s| s.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn casing_is_merged_and_the_block_is_double_nul_terminated() {
        let mut block = EnvBlock::new();
        block.set("NO_PROXY", "a");
        block.set("no_proxy", "b");
        block.set_default("TERM", "xterm-256color");
        block.set_default("TERM", "never");
        let wide = block.wide();
        let text = String::from_utf16(&wide).unwrap_or_default();
        assert_eq!(text, "no_proxy=b\0TERM=xterm-256color\0\0");
    }

    #[test]
    fn empty_and_non_ascii_names_follow_windows_block_rules() {
        let mut block = EnvBlock::new();
        assert_eq!(block.wide(), [0, 0]);
        block.set("ü", "a");
        block.set("Ü", "b");
        block.set("ß", "c");
        block.set("SS", "d");
        assert_eq!(String::from_utf16(&block.wide()).unwrap(), "SS=d\0Ü=b\0ß=c\0\0");
    }

    #[test]
    fn wide_is_sorted_and_rejects_embedded_nuls() {
        let mut block = EnvBlock::new();
        block.set("windir", r"C:\Windows");
        block.set("Alpha", "1");
        block.set("alpha2", "bad\0value");
        block.set("bad\0key", "2");
        assert_eq!(block.wide(), {
            let mut expected = Vec::new();
            for s in ["Alpha=1\0", "windir=C:\\Windows\0"] {
                expected.extend(s.encode_utf16());
            }
            expected.push(0);
            expected
        });
    }
}
