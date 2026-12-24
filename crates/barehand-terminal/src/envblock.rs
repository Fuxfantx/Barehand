//! The environment block one terminal child receives.
//!
//! Case-insensitive de-duplication matters on Windows: this machine carries both `NO_PROXY` and
//! `no_proxy`, and passing both to a child makes some tools read one and some the other. The
//! spelling of the last assignment wins, matching the shell tool's environment builder.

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
        let (key, value) = (key.into(), value.into());
        if key.is_empty() || key.contains('=') {
            return;
        }
        if let Some(slot) = self.entries.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(&key)) {
            *slot = (key, value);
        } else {
            self.entries.push((key, value));
        }
    }

    /// Set a name only when it is not already present.
    pub fn set_default(&mut self, key: impl Into<String>, value: impl Into<String>) {
        let key = key.into();
        if !self.entries.iter().any(|(k, _)| k.eq_ignore_ascii_case(&key)) {
            self.set(key, value);
        }
    }

    /// The `CreateProcessW` environment: `K=V\0` per entry, then a final `\0`.
    #[must_use]
    pub fn wide(&self) -> Vec<u16> {
        let mut out = Vec::with_capacity(self.entries.len() * 32 + 1);
        for (key, value) in &self.entries {
            push_wide(&mut out, key);
            out.push('=' as u16);
            push_wide(&mut out, value);
            out.push(0);
        }
        out.push(0);
        out
    }
}

fn push_wide(out: &mut Vec<u16>, text: &str) {
    out.extend(text.encode_utf16().filter(|c| *c != 0));
}

fn os_to_string(text: OsString) -> String {
    text.to_string_lossy().into_owned()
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
}
