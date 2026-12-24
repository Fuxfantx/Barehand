//! PowerShell discovery and selection.
//!
//! Barehand gives the model one fixed PowerShell: PowerShell 7 (`pwsh`) when it is installed,
//! otherwise Windows PowerShell 5.1 (`powershell`). There is no interpreter family or executable
//! picker.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// The one interpreter family Barehand accepts.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ScriptCategory {
    /// PowerShell 7 (`pwsh`) or Windows PowerShell 5.1 (`powershell`).
    #[default]
    PowerShell,
}

impl ScriptCategory {
    /// The menu label.
    pub fn label(self) -> &'static str {
        match self {
            Self::PowerShell => "PowerShell",
        }
    }

    /// Executable base names scanned inside a folder or on `PATH`.
    pub fn executable_names(self) -> &'static [&'static str] {
        match self {
            Self::PowerShell => &["pwsh.exe", "powershell.exe"],
        }
    }
}

/// One discovered interpreter executable.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShellInstance {
    /// Stable id: the lower-cased full executable path.
    pub id: String,
    /// Family.
    pub category: ScriptCategory,
    /// Product name, e.g. "Windows PowerShell" or "PowerShell".
    pub product: String,
    /// Full executable path.
    pub path: PathBuf,
    /// Version text without the product name, e.g. "7.5.2" or "5.1.28000.3779".
    pub version: String,
    /// Architecture label: "ARM64", "x64" or "x86".
    pub arch: String,
    /// True when the binary runs natively on this machine's architecture.
    pub native: bool,
}

impl ShellInstance {
    /// The one-line label a person sees: `PowerShell · PowerShell · ARM64 native · 7.5.2`.
    pub fn label(&self) -> String {
        let arch = if self.native {
            format!("{} native", self.arch)
        } else {
            format!("{} (emulated)", self.arch)
        };
        let mut text = format!(
            "{} · {} · {}",
            self.category.label(),
            self.product,
            arch
        );
        if !self.version.trim().is_empty() {
            text.push_str(" · ");
            text.push_str(self.version.trim());
        }
        text
    }

    /// The interpreter's command name: the executable stem, lower-cased. The first-message
    /// environment and `BAREHAND_SHELL` use it.
    pub fn command_name(&self) -> String {
        self.path
            .file_stem()
            .and_then(|name| name.to_str())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| self.category.label())
            .to_ascii_lowercase()
    }

    /// The stable id for a path.
    pub fn id_for_path(path: &std::path::Path) -> String {
        path.to_string_lossy().replace('/', "\\").to_ascii_lowercase()
    }

    /// Sort key: preferred first. PowerShell 7 beats 5.1, then newer major versions, native before
    /// emulated, then lexical by path so the result is deterministic.
    pub fn rank(&self) -> (u8, u8, u32, u8, String) {
        let major = parse_major(&self.version).unwrap_or(0);
        let generation = if self.product.eq_ignore_ascii_case("Windows PowerShell") {
            5
        } else {
            7
        };
        let preferred = if generation >= 7 {
            0
        } else if generation == 5 {
            1
        } else {
            2
        };
        (
            preferred,
            u8::from(!self.native),
            major,
            u8::from(generation < 7),
            self.path.to_string_lossy().to_ascii_lowercase(),
        )
    }
}

/// Extract the leading numeric major version.
pub fn parse_major(version: &str) -> Option<u32> {
    let digits: String = version
        .trim()
        .trim_start_matches(|c: char| !c.is_ascii_digit())
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// The discovered instances, kept in display order.
#[derive(Debug, Clone, Default)]
pub struct ShellRegistry {
    instances: Vec<ShellInstance>,
}

impl ShellRegistry {
    /// An empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add or replace an instance by id.
    pub fn upsert(&mut self, instance: ShellInstance) {
        if let Some(existing) = self.instances.iter_mut().find(|i| i.id == instance.id) {
            *existing = instance;
        } else {
            self.instances.push(instance);
        }
        self.sort();
    }

    /// Merge many instances.
    pub fn extend(&mut self, instances: impl IntoIterator<Item = ShellInstance>) {
        for instance in instances {
            self.upsert(instance);
        }
    }

    /// All instances in preferred order.
    pub fn all(&self) -> &[ShellInstance] {
        &self.instances
    }

    /// The preferred PowerShell: 7 when available, otherwise 5.1.
    pub fn resolve_default(&self) -> Option<&ShellInstance> {
        self.instances.iter().min_by_key(|instance| instance.rank())
    }

    fn sort(&mut self) {
        self.instances.sort_by_key(|instance| instance.rank());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inst(product: &str, version: &str, path: &str, native: bool) -> ShellInstance {
        ShellInstance {
            id: ShellInstance::id_for_path(std::path::Path::new(path)),
            category: ScriptCategory::PowerShell,
            product: product.into(),
            path: PathBuf::from(path),
            version: version.into(),
            arch: if native { "ARM64".into() } else { "x64".into() },
            native,
        }
    }

    #[test]
    fn powershell_seven_wins_over_five_one() {
        let mut registry = ShellRegistry::new();
        registry.upsert(inst(
            "Windows PowerShell",
            "5.1.28000.3779",
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
            true,
        ));
        registry.upsert(inst(
            "PowerShell",
            "7.5.2",
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            true,
        ));
        let picked = registry.resolve_default().unwrap();
        assert_eq!(picked.version, "7.5.2");
        assert_eq!(picked.command_name(), "pwsh");
    }

    #[test]
    fn five_one_is_the_fallback_when_seven_is_absent() {
        let mut registry = ShellRegistry::new();
        registry.upsert(inst(
            "Windows PowerShell",
            "5.1.28000.3779",
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
            true,
        ));
        assert_eq!(
            registry.resolve_default().unwrap().version,
            "5.1.28000.3779"
        );
    }

    #[test]
    fn no_instances_resolve_to_none() {
        assert!(ShellRegistry::new().resolve_default().is_none());
    }

    #[test]
    fn an_upsert_replaces_the_same_path_and_sorts_native_first() {
        let mut registry = ShellRegistry::new();
        let seven = inst(
            "PowerShell",
            "7.5.2",
            r"C:\Program Files\PowerShell\7\pwsh.exe",
            true,
        );
        registry.upsert(seven.clone());
        registry.upsert(seven.clone());
        assert_eq!(registry.all().len(), 1);
        registry.upsert(inst(
            "PowerShell",
            "7.6.0",
            r"C:\Other\pwsh.exe",
            false,
        ));
        assert_eq!(registry.resolve_default().unwrap().version, "7.5.2");
        assert_eq!(registry.all().len(), 2);
    }

}
