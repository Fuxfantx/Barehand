//! Local link policy. Build menus lexically; resolve targets only on a worker. Outside the
//! session roots Explorer may visit only the absolute location named by the link itself.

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
                "The linked file or folder is unavailable.",
                "链接指向的文件或文件夹不可用。",
            ),
            Self::Outside => (
                "This path is outside the session's working folder and its session and temporary folders.",
                "该路径不在会话的工作目录、会话目录或临时目录内，不能在此显示。",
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

/// Only an unanchored relative reply can also name a file in this session.
/// `../<session>/` is a label, not permission to walk up to other sessions.
fn session_candidate(relative: &Path, session: &Path) -> Option<PathBuf> {
    let mut parts = relative.components().peekable();
    if parts.peek() == Some(&Component::ParentDir) {
        parts.next();
        if parts.next()? != Component::Normal(session.file_name()?) {
            return None;
        }
    }
    let mut candidate = session.to_owned();
    for part in parts {
        match part {
            Component::Normal(name) if !name.as_encoded_bytes().contains(&b':') => candidate.push(name),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (candidate != session).then_some(candidate)
}

/// Resolve the same destination for the link menu and inline images. Only a missing
/// primary may fall back to the current session; never bypass an access failure.
pub(super) fn resolve_reply_file(
    primary: &mut PathBuf,
    roots: &[PathBuf],
    fallback: Option<(&Path, &Path)>,
) -> Result<PathBuf, RevealError> {
    let resolved = if primary.is_absolute() && !link_outside_roots(primary, roots) {
        resolve_file(primary, roots, false)
    } else {
        Err(RevealError::Outside)
    };
    resolved.or_else(|error| {
        let (relative, session) = fallback.ok_or(error)?;
        let candidate = session_candidate(relative, session).ok_or(error)?;
        if !matches!(primary.try_exists(), Ok(false)) {
            return Err(error);
        }
        // The fallback must stay in this session even when the broader roots include %TEMP%.
        let resolved = resolve_file(&candidate, &[session.to_owned()], false).map_err(|_| error)?;
        *primary = candidate;
        Ok(resolved)
    })
}

fn resolve_file(path: &Path, roots: &[PathBuf], allow_external: bool) -> Result<PathBuf, RevealError> {
    let resolved = resolve(path, roots, allow_external)?;
    if !resolved.is_file() {
        return Err(RevealError::NotFound);
    }
    Ok(resolved)
}

pub(super) fn resolve(path: &Path, roots: &[PathBuf], allow_external: bool) -> Result<PathBuf, RevealError> {
    let resolved = path.canonicalize().map_err(|_| RevealError::NotFound)?;
    let resolved_roots: Vec<PathBuf> = roots
        .iter()
        .map(|root| root.canonicalize().unwrap_or_else(|_| lexical_clean(root)))
        .collect();
    if inside_any(&resolved, &resolved_roots) {
        return Ok(resolved);
    }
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
    fn session_fallback_is_limited_to_the_current_session() {
        let session = Path::new(r"C:\sessions\this");
        for path in ["report.md", "../this/report.md", "./report.md"] {
            assert_eq!(
                session_candidate(Path::new(path), session),
                Some(session.join("report.md"))
            );
        }
        for path in [
            "../other/a",
            "../this/../other/a",
            "a/../b",
            "a/C:/b",
            "C:/report",
            "/report",
            "",
        ] {
            assert!(session_candidate(Path::new(path), session).is_none(), "{path}");
        }
    }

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
            resolve_file(&work.join("sub").join("..").join("inside.txt"), &roots, false),
            Ok(inside.canonicalize().unwrap())
        );
        // Explicitly named, canonical absolute path outside the root: allowed for reveal.
        assert_eq!(
            resolve_file(&outside, &roots, true),
            Ok(outside.canonicalize().unwrap())
        );
        // Not allowed to reveal when the link did not name an explicit absolute location.
        assert_eq!(resolve_file(&outside, &roots, false), Err(RevealError::Outside));
        // A `..` spelling that lands outside the roots is refused (`path != location`).
        let alias = nested.join("..").join("..").join("outside.txt");
        assert_eq!(resolve_file(&alias, &roots, true), Err(RevealError::Outside));
        // Missing files and directories are never revealed as files.
        assert_eq!(
            resolve_file(&base.join("missing.txt"), &roots, true),
            Err(RevealError::NotFound)
        );
        assert_eq!(resolve_file(&base, &roots, true), Err(RevealError::NotFound));

        let dotted = work.join("folder.with.extension");
        std::fs::create_dir(&dotted).unwrap();
        assert_eq!(resolve(&dotted, &roots, false), Ok(dotted.canonicalize().unwrap()));
        assert_eq!(
            resolve(&nested.join(""), &roots, false),
            Ok(nested.canonicalize().unwrap())
        );
        assert_eq!(resolve(&base, &roots, true), Ok(base.canonicalize().unwrap()));
        assert_eq!(resolve(&base, &roots, false), Err(RevealError::Outside));
        assert_eq!(resolve(&work.join(".."), &roots, true), Err(RevealError::Outside));

        let _ = std::fs::remove_dir_all(base);
    }
}
