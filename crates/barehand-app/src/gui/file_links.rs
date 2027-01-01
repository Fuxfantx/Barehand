//! Local link policy. Build menus lexically; resolve targets only on a worker. Outside the
//! session roots Explorer may visit only the absolute location named by the link itself.

use std::path::{Component, Path, PathBuf, Prefix};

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

/// A document may use sibling assets in its workspace, never arbitrary file: or UNC targets.
pub(crate) fn document_image(path: &Path, root: &Path) -> Option<PathBuf> {
    if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        || path
            .components()
            .any(|c| matches!(c, Component::Normal(n) if n.as_encoded_bytes().contains(&b':')))
        || !lexical_clean(path).starts_with(root)
    {
        return None;
    }
    resolve_file(path, &[root.to_owned()], false).ok()
}

fn comparable_key(path: &Path) -> String {
    let text = path.to_string_lossy();
    let mut key = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        format!("//{}", rest.replace('\\', "/"))
    } else {
        text.strip_prefix(r"\\?\").unwrap_or(&text).replace('\\', "/")
    };
    key.make_ascii_lowercase();
    while key.len() > 3 && key.ends_with('/') {
        key.pop();
    }
    key
}

fn inside(key: &str, root: &Path) -> bool {
    let root = comparable_key(root);
    let root = root.strip_suffix('/').unwrap_or(&root);
    !root.is_empty() && (key == root || key.strip_prefix(root).is_some_and(|rest| rest.starts_with('/')))
}

/// Pure lexical containment check for building the menu without touching the disk.
pub(super) fn link_outside_roots(path: &Path, roots: &[PathBuf]) -> bool {
    let key = comparable_key(&lexical_clean(path));
    !roots.iter().any(|root| inside(&key, root))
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

/// Only the explicitly named file can be previewed outside the session roots.
/// Never turn a relative reference, a mapped share or a device path into an external read.
pub(super) fn resolve_reply_image(
    source: &Path,
    cwd: &Path,
    session: &Path,
    roots: &[PathBuf],
) -> Result<PathBuf, RevealError> {
    if !source.is_absolute() {
        return resolve_reply_file(&mut cwd.join(source), roots, Some((source, session)));
    }
    if !link_outside_roots(source, roots) {
        return resolve_file(source, roots, false);
    }
    direct_file(source)
}

/// Lexical part of the external-file policy. No mapped-drive queries while building a menu.
fn disk_path(path: &Path) -> Option<u8> {
    let mut parts = path.components();
    let Component::Prefix(prefix) = parts.next()? else {
        return None;
    };
    let Prefix::Disk(drive) = prefix.kind() else {
        return None;
    };
    (parts.next() == Some(Component::RootDir) && path.file_name().is_some() && parts.all(|part| {
        matches!(part, Component::Normal(name) if name.to_str().is_some_and(barehand_core::paths::is_file_name))
    })).then_some(drive)
}

pub(super) fn preview_parent(path: &Path) -> Option<&Path> {
    disk_path(path)?;
    path.parent().filter(|folder| folder.file_name().is_some())
}

pub(super) fn preview_allowed(path: &Path, folders: &[String]) -> bool {
    let Some(parent) = preview_parent(path) else {
        return false;
    };
    folders
        .iter()
        .map(Path::new)
        .any(|root| disk_path(root).is_some() && parent.starts_with(root))
}

/// A grant never follows a redirected folder or authorizes a share, even if a drive
/// was remapped after consent. Recheck the full target, not just the stored parent.
fn direct_path(path: &Path) -> Result<PathBuf, RevealError> {
    if !disk_path(path).is_some_and(barehand_platform::system::is_local_drive) {
        return Err(RevealError::Outside);
    }
    resolve(path, &[], true)
}

pub(super) fn direct_folder(path: &Path) -> bool {
    direct_path(path).is_ok_and(|resolved| resolved.is_dir())
}

pub(super) fn direct_file(path: &Path) -> Result<PathBuf, RevealError> {
    regular_file(direct_path(path)?)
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
    regular_file(resolve(path, roots, allow_external)?)
}

fn regular_file(resolved: PathBuf) -> Result<PathBuf, RevealError> {
    if !resolved.is_file() {
        return Err(RevealError::NotFound);
    }
    Ok(resolved)
}

pub(super) fn resolve(path: &Path, roots: &[PathBuf], allow_external: bool) -> Result<PathBuf, RevealError> {
    let resolved = path.canonicalize().map_err(|_| RevealError::NotFound)?;
    let key = comparable_key(&resolved);
    if roots
        .iter()
        .any(|root| root.canonicalize().is_ok_and(|root| inside(&key, &root)))
    {
        return Ok(resolved);
    }
    let has_parent = path
        .components()
        .any(|component| matches!(component, Component::ParentDir));
    if allow_external && !has_parent && key == comparable_key(&lexical_clean(path)) {
        return Ok(resolved);
    }
    Err(RevealError::Outside)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grants_never_cover_roots_devices_or_paths_with_traversal() {
        let folders = [r"C:\docs".to_owned()];
        assert!(preview_allowed(Path::new(r"C:\docs\guide\intro.md"), &folders));
        for raw in [
            r"C:\readme",
            r"C:docs\file",
            r"C:\docs\..\docs\file",
            r"C:\docs\NUL.md",
            r"C:\docs\a:alt",
            r"\\server\share\docs\file",
            r"\\?\C:\docs\file",
            r"C:\docs\file.",
        ] {
            assert!(preview_parent(Path::new(raw)).is_none(), "{raw}");
            assert!(!preview_allowed(Path::new(raw), &folders));
        }
        assert!(!preview_allowed(Path::new(r"C:\docs\file"), &[r"C:\".into()]));
    }

    #[test]
    fn only_direct_disk_images_can_be_previewed_outside_session_roots() {
        let base = crate::test_support::temp_dir("outside-image");
        let work = base.join("work");
        std::fs::create_dir(&work).unwrap();
        let roots = [work.clone()];
        let screenshot = base.join("屏幕截图 2027-01-01 221114.png");
        std::fs::write(&screenshot, b"fixture").unwrap();
        let image = |path: &Path| resolve_reply_image(path, &work, &work, &roots);
        assert_eq!(image(&screenshot), Ok(screenshot.canonicalize().unwrap()));
        assert_eq!(resolve_file(&screenshot, &roots, false), Err(RevealError::Outside));
        assert!(document_image(&screenshot, &work).is_none());
        let alias = Path::new("..").join(screenshot.file_name().unwrap());
        assert_eq!(image(&alias), Err(RevealError::Outside));
        assert_eq!(image(&work.join(alias)), Err(RevealError::Outside));
        for raw in [
            r"\\server\share\file.png",
            r"\\.\pipe\test",
            r"C:\file:alt.png",
            r"C:\COM1.png",
            r"C:\NUL.png",
            r"\\?\C:\file.png",
        ] {
            assert_eq!(image(Path::new(raw)), Err(RevealError::Outside));
        }
        let link = base.join("alias.png");
        if std::os::windows::fs::symlink_file(&screenshot, &link).is_ok() {
            assert_eq!(image(&link), Err(RevealError::Outside));
        }
        std::fs::remove_dir_all(base).unwrap();
    }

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
