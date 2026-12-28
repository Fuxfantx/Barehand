//! Link-to-file reveal policy from upstream FreeHand #1159, adapted to Barehand's link menu.
//!
//! Links inside the session's working folder, Barehand's managed worktrees, the session folder
//! or the system temporary folder keep the full menu. A link outside those roots offers only
//! "Show in folder" (when it explicitly named an absolute location) and "Copy path". Revealing
//! outside the roots never follows a symlink/junction or `..` to a location the link did not
//! name itself. Every filesystem check runs on a background worker, never on the UI thread.

use std::path::{Component, Path, PathBuf};

/// Shared by explicit file menus and automatic local image reads. No filesystem probes here.
pub(super) fn roots(cwd: Option<&Path>, session: Option<&Path>, home: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::with_capacity(4);
    if let Some(cwd) = cwd {
        roots.push(cwd.to_owned());
    }
    roots.push(home.join("worktrees"));
    if let Some(session) = session {
        roots.push(session.to_owned());
    }
    roots.push(std::env::temp_dir());
    roots
}

/// Why an external local link could not be revealed. `Copy path` never needs disk I/O.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RevealError {
    NotFound,
    Outside,
}

impl RevealError {
    pub(super) fn message(self) -> (&'static str, &'static str) {
        match self {
            Self::NotFound => (
                "That file no longer exists, or is not a regular file.",
                "该文件不存在，或不是常规文件。",
            ),
            Self::Outside => (
                "This file is outside the session's working folder and its session and temporary folders.",
                "该文件不在会话的工作目录、会话目录或临时目录内，不能在此显示。",
            ),
        }
    }
}

/// Pure lexical normalization (`.`, duplicate separators and `..` collapsed, never touching the
/// disk) for containment checks. Never pops past a path's root/prefix.
pub(super) fn lexical_clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn comparable_key(path: &Path) -> String {
    let text = path.to_string_lossy();
    let stripped = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        text.into_owned()
    };
    let mut key: String = stripped
        .chars()
        .map(|c| if c == '\\' { '/' } else { c.to_ascii_lowercase() })
        .collect();
    while key.len() > 3 && key.ends_with('/') {
        key.pop();
    }
    key
}

fn inside_any(path: &Path, roots: &[PathBuf]) -> bool {
    let key = comparable_key(path);
    roots.iter().any(|root| {
        let root_key = comparable_key(root);
        if root_key.is_empty() {
            return false;
        }
        let root_key = root_key.strip_suffix('/').unwrap_or(&root_key);
        key == root_key || key.strip_prefix(root_key).is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Pure lexical containment check for building the menu without touching the disk.
pub(super) fn link_outside_roots(path: &Path, roots: &[PathBuf]) -> bool {
    let clean = lexical_clean(path);
    !inside_any(&clean, roots)
}

/// Validate and resolve a local file link for Explorer reveal. Runs on a background worker.
pub(super) fn resolve_reveal(path: &Path, roots: &[PathBuf], allow_external: bool) -> Result<PathBuf, RevealError> {
    let resolved = path.canonicalize().map_err(|_| RevealError::NotFound)?;
    if !resolved.is_file() {
        return Err(RevealError::NotFound);
    }
    let resolved_roots: Vec<PathBuf> = roots
        .iter()
        .map(|root| root.canonicalize().unwrap_or_else(|_| lexical_clean(root)))
        .collect();
    // Inside the roots a resolved path may arrive through a symlink, exactly as `linked_file` does.
    if inside_any(&resolved, &resolved_roots) {
        return Ok(resolved);
    }
    // Outside the roots only the location the link literally named is allowed (`path == location`
    // upstream): no `..` spelling and no symlink/junction redirection to a different path.
    let has_parent = path
        .components()
        .any(|component| matches!(component, Component::ParentDir));
    if allow_external && !has_parent && comparable_key(&resolved) == comparable_key(&lexical_clean(path)) {
        return Ok(resolved);
    }
    Err(RevealError::Outside)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outside_roots_is_lexical_and_respects_folder_boundaries() {
        let roots = vec![PathBuf::from(r"C:\work\demo"), PathBuf::from(r"C:\tmp")];
        assert!(!link_outside_roots(Path::new(r"C:\work\demo\src\a.rs"), &roots));
        assert!(!link_outside_roots(Path::new(r"C:\work\demo\sub\..\a.rs"), &roots));
        // Common string prefix without a separator is a sibling folder, not inside the root.
        assert!(link_outside_roots(Path::new(r"C:\work\demo-other\a.rs"), &roots));
        assert!(link_outside_roots(Path::new(r"C:\work\demo\..\..\outside.txt"), &roots));
    }

    #[test]
    fn reveal_checks_canonical_path_and_never_follows_an_alias_outside_roots() {
        let base = std::env::temp_dir().join(format!(
            "barehand-link-reveal-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let work = base.join("work");
        let nested = work.join("sub");
        std::fs::create_dir_all(&nested).unwrap();
        let inside = work.join("inside.txt");
        let outside = base.join("outside.txt");
        std::fs::write(&inside, b"inside").unwrap();
        std::fs::write(&outside, b"outside").unwrap();
        let roots = vec![work.clone()];

        // Inside the root: `..` and canonicalized forms are fine.
        assert_eq!(
            resolve_reveal(&work.join("sub").join("..").join("inside.txt"), &roots, false),
            Ok(inside.canonicalize().unwrap())
        );
        // Explicitly named, canonical absolute path outside the root: allowed for reveal.
        assert_eq!(
            resolve_reveal(&outside, &roots, true),
            Ok(outside.canonicalize().unwrap())
        );
        // Not allowed to reveal when the link did not name an explicit absolute location.
        assert_eq!(resolve_reveal(&outside, &roots, false), Err(RevealError::Outside));
        // A `..` spelling that lands outside the roots is refused (`path != location`).
        let alias = nested.join("..").join("..").join("outside.txt");
        assert_eq!(resolve_reveal(&alias, &roots, true), Err(RevealError::Outside));
        // Missing files and directories are never revealed as files.
        assert_eq!(
            resolve_reveal(&base.join("missing.txt"), &roots, true),
            Err(RevealError::NotFound)
        );
        assert_eq!(resolve_reveal(&base, &roots, true), Err(RevealError::NotFound));

        let _ = std::fs::remove_dir_all(base);
    }
}
