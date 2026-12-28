//! A small case-insensitive environment block for the snapshot git runner.
//!
//! Windows environment names are case-insensitive, and the parent may carry both `NO_PROXY` and
//! `no_proxy`. Git is started with a cleared environment plus this block, so each name reaches the
//! child exactly once.

use std::ffi::OsString;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EnvBlock {
    entries: Vec<(String, String)>,
}

impl EnvBlock {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn from_process() -> Self {
        Self::from_pairs(
            std::env::vars_os()
                .map(|(k, v)| (os_to_string(&k), os_to_string(&v)))
                .filter(|(k, _)| !k.is_empty()),
        )
    }

    #[must_use]
    pub fn from_pairs<I, K, V>(pairs: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut out = Self::new();
        for (k, v) in pairs {
            out.set(k.into(), v.into());
        }
        out
    }

    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) {
        let (key, value) = (key.into(), value.into());
        if key.is_empty() {
            return;
        }
        if let Some(slot) = self.entries.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(&key)) {
            *slot = (key, value);
            return;
        }
        self.entries.push((key, value));
    }

    pub fn remove(&mut self, key: impl AsRef<str>) {
        self.entries.retain(|(k, _)| !k.eq_ignore_ascii_case(key.as_ref()));
    }

    /// Drop inherited Git-specific entries without cloning the environment into a second block.
    pub(crate) fn strip_git(&mut self) {
        self.entries
            .retain(|(name, _)| !name.get(..4).is_some_and(|s| s.eq_ignore_ascii_case("GIT_")));
    }

    #[must_use]
    pub fn get(&self, key: impl AsRef<str>) -> Option<&str> {
        self.entries
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key.as_ref()))
            .map(|(_, v)| v.as_str())
    }

    #[must_use]
    pub fn contains(&self, key: impl AsRef<str>) -> bool {
        self.get(key).is_some()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &String)> {
        self.entries.iter().map(|(k, v)| (k, v))
    }

    #[must_use]
    pub fn has_case_duplicates(&self) -> bool {
        let mut seen: Vec<String> = Vec::with_capacity(self.entries.len());
        for (k, _) in &self.entries {
            let upper = k.to_ascii_uppercase();
            if seen.iter().any(|s| s == &upper) {
                return true;
            }
            seen.push(upper);
        }
        false
    }
}

fn os_to_string(os: &OsString) -> String {
    match os.to_str() {
        Some(s) => s.to_owned(),
        None => os.to_string_lossy().into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_duplicates_collapse() {
        let block = EnvBlock::from_pairs([("PATH", "C:\\x"), ("NO_PROXY", "localhost"), ("no_proxy", "localhost")]);
        assert!(!block.has_case_duplicates());
        assert_eq!(block.len(), 2);
        assert_eq!(block.get("no_proxy"), Some("localhost"));
    }
}
