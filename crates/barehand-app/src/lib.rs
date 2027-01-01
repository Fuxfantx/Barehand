//! The code behind the `barehand` executable: argument parsing, the delegate command and the
//! native window host.

mod acp;
pub mod chatgpt;
pub mod cli;
mod config_health;
pub mod connections;
pub mod copilot;
pub mod delegate;
mod drafts;
pub mod export;
mod gui;
#[cfg(feature = "fiatlux")]
mod local;
mod math_render;
pub mod mcp;
mod media;
mod model_discovery;
mod plan_limits;
pub mod rewind;
mod sent_files;
pub mod shells;
#[cfg(test)]
mod test_support;
mod ui_state;
pub mod vertex;

use std::path::{Path, PathBuf};

use barehand_core::CancelToken;
use barehand_core::config::Config;
use barehand_core::paths::Paths;
use barehand_platform::console::{Console, install_cancel_handler};

pub(crate) fn backtick_run(text: &str) -> usize {
    let mut run = 0;
    let mut max = 0;
    for byte in text.bytes() {
        run = if byte == b'`' { run + 1 } else { 0 };
        max = max.max(run);
    }
    max
}

pub(crate) fn file_label(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path)
}

pub(crate) struct Elapsed(pub f64);

impl std::fmt::Display for Elapsed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let seconds = self.0.round() as u64;
        match seconds {
            0..60 => write!(f, "{seconds}s"),
            60..3600 => write!(f, "{}m {}s", seconds / 60, seconds % 60),
            _ => write!(f, "{}h {}m", seconds / 3600, (seconds / 60) % 60),
        }
    }
}

pub(crate) fn format_count(value: u64) -> String {
    grouped_count(value, &mut [0; 26]).to_owned()
}

/// A u64 needs at most 20 digits and six grouping commas.
pub(crate) fn grouped_count(mut value: u64, buffer: &mut [u8; 26]) -> &str {
    let mut start = buffer.len();
    loop {
        for _ in 0..3 {
            start -= 1;
            buffer[start] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                return std::str::from_utf8(&buffer[start..]).unwrap();
            }
        }
        start -= 1;
        buffer[start] = b',';
    }
}

/// Even a single multi-megabyte word must be lazy up to the preview limit.
pub(crate) fn compact_chars(text: &str) -> impl Iterator<Item = char> {
    let mut chars = text.trim_start().chars();
    let mut pending = None;
    std::iter::from_fn(move || {
        let c = pending.take().or_else(|| chars.next())?;
        if !c.is_whitespace() {
            return Some(c);
        }
        pending = chars.find(|c| !c.is_whitespace());
        pending.map(|_| ' ')
    })
}

pub(crate) fn compact_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

pub(crate) fn tool_description(name: &str, args: &serde_json::Value) -> String {
    args.get("description")
        .and_then(serde_json::Value::as_str)
        .map(compact_text)
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| name.to_owned())
}

/// A single tool header retains line boundaries without rendering a second line.
pub(crate) fn single_line(text: &str) -> std::borrow::Cow<'_, str> {
    let text = text.trim();
    if !text.contains('\n') {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if !out.is_empty() {
            out.push_str(" ⏎ ");
        }
        out.push_str(line);
    }
    out.into()
}

/// Resolve on the worker. A lexical prefix can cross a junction, and catalogue
/// order (including drag reordering) must not choose a parent over a subproject.
fn context_project<'a>(roots: &'a [impl AsRef<Path>], cwd: &Path) -> Option<&'a Path> {
    if roots.is_empty() {
        return None;
    }
    let resolved = cwd.canonicalize().ok()?;
    if let Some(root) = roots.iter().map(AsRef::as_ref).find(|&root| root == cwd) {
        return Some(root);
    }
    roots
        .iter()
        .map(AsRef::as_ref)
        .filter_map(|root| {
            let path = root.canonicalize().ok()?;
            resolved.starts_with(&path).then(|| (path.components().count(), root))
        })
        .max_by_key(|&(depth, _)| depth)
        .map(|(_, root)| root)
}

pub(crate) fn turn_context(
    config: &Config,
    journal: Option<PathBuf>,
) -> impl FnOnce(&mut barehand_agent::TurnConfig) + use<> {
    use barehand_agent::context::{EnvInfo, Host, load_project_instructions, render_context};
    let roots: Vec<_> = config.projects.iter().map(|p| PathBuf::from(&p.path)).collect();
    move |turn| {
        let cwd = turn.cwd.clone();
        turn.first_message_context = Some(std::sync::Arc::new(move || {
            let mut env = EnvInfo::collect(&cwd, &Host::default());
            env.date = barehand_platform::system::local_today();
            env.journal = journal.clone();
            let instructions = context_project(&roots, &cwd).and_then(load_project_instructions);
            render_context(&env, instructions.as_ref())
        }));
    }
}

/// Workspace cleanup also protects lexically overlapping folders when offline.
pub(crate) fn folder_is_inside_or_equal(project: &Path, folder: &Path) -> bool {
    let canonical = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let project = canonical(project);
    let folder = canonical(folder);
    folder.starts_with(project)
}

/// Whether two spellings name the same file/folder. Git reports worktree paths with forward
/// slashes while the project list stores Windows paths; canonicalising both keeps a worktree
/// opened from the Git panel from being added as a second project.
pub(crate) fn same_file_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()),
    }
}

pub(crate) fn file_size_text(bytes: u64) -> String {
    if bytes < 1_000 {
        format!("{bytes} B")
    } else if bytes < 1_000_000 {
        format!("{:.1} KB", bytes as f64 / 1_000.0)
    } else {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    }
}

pub(crate) fn binary_size(bytes: u64) -> impl std::fmt::Display {
    std::fmt::from_fn(move |f| {
        const KB: f64 = 1024.0;
        const MB: f64 = KB * 1024.0;
        const GB: f64 = MB * 1024.0;
        const TB: f64 = GB * 1024.0;
        let value = bytes as f64;
        if value < KB {
            write!(f, "{bytes} B")
        } else if value < MB {
            write!(f, "{:.1} KB", value / KB)
        } else if value < GB {
            write!(f, "{:.1} MB", value / MB)
        } else if value < TB {
            write!(f, "{:.2} GB", value / GB)
        } else {
            write!(f, "{:.2} TB", value / TB)
        }
    })
}

/// Read a regular file through one handle. Recheck the actual byte count in case the file
/// grows between metadata and EOF. Used by both GUI attachments and headless exports.
pub(crate) fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let too_large = || format!("Too large \u{b7} limit {}", file_size_text(limit as u64));
    let file = std::fs::File::open(path).map_err(|_| "Could not read this file")?;
    let metadata = file.metadata().map_err(|_| "Could not read this file")?;
    if !metadata.is_file() {
        return Err("That is not a file".into());
    }
    if metadata.len() > limit as u64 {
        return Err(too_large());
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take((limit as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| "Could not read this file")?;
    if bytes.len() > limit {
        return Err(too_large());
    }
    Ok(bytes)
}

/// Process entry point.
pub fn run() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|value| value.to_string_lossy().into_owned())
        .collect();
    // The GUI first acquires its single-instance guard, then loads and recovers the profile.
    if args.is_empty() {
        return gui::run();
    }
    let paths = Paths::discover();
    let config = Config::load(&paths).unwrap_or_default();
    match cli::parse_with(&args, config.language) {
        cli::CliAction::Gui => gui::run(),
        cli::CliAction::Help => {
            let mut console = Console::attach();
            std::process::exit(delegate::help(&mut console, &config, &paths));
        }
        cli::CliAction::Delegate {
            transcript,
            parent_id,
            model,
            effort,
        } => {
            let mut console = Console::attach();
            let cancel = CancelToken::new();
            let _ = install_cancel_handler(cancel.clone());
            let args = delegate::DelegateArgs {
                transcript,
                parent_id,
                model,
                effort,
            };
            std::process::exit(delegate::run(&args, &config, &paths, &mut console, &cancel));
        }
        cli::CliAction::Acp { model, effort } => {
            std::process::exit(acp::run(&config, &paths, model, effort));
        }
        cli::CliAction::Use { args } => {
            let mut console = Console::attach();
            let config_path = paths.config_file();
            std::process::exit(mcp::run(&args, &mut console, &config, &config_path));
        }
        cli::CliAction::UsageError(message) => {
            let mut console = Console::attach();
            console.ensure_output();
            let short: String = compact_chars(&message).take(300).collect();
            let _ = console.write_stderr(&format!("barehand: {short}\n"));
            let _ = console.write_stdout(&format!("{short}\n"));
            std::process::exit(delegate::EXIT_USAGE);
        }
    }
}

#[test]
fn grouped_counts_and_bounded_previews_match_full_formatting() {
    assert_eq!(format_count(0), "0");
    assert_eq!(format_count(123_456), "123,456");
    assert_eq!(format_count(u64::MAX), "18,446,744,073,709,551,615");
    for text in ["", "  ", " a\n\tb ", "你好\u{3000}世界", "👋 a👋"] {
        assert_eq!(compact_chars(text).collect::<String>(), compact_text(text));
    }
}

#[cfg(test)]
mod path_tests {
    use super::{Path, same_file_path};

    #[test]
    fn counts_group_digits_from_the_right() {
        for (value, expected) in [
            (0, "0"),
            (999, "999"),
            (1_000, "1,000"),
            (123_456, "123,456"),
            (u64::MAX, "18,446,744,073,709,551,615"),
        ] {
            assert_eq!(super::format_count(value), expected);
        }
    }

    #[test]
    fn context_uses_the_deepest_resolved_project_and_never_guesses_missing_paths() {
        let root = crate::test_support::temp_dir("context-project");
        let sub = root.join("inner");
        let cwd = sub.join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let mut roots = [root.clone(), sub.clone()];
        for _ in 0..2 {
            assert_eq!(super::context_project(&roots, &cwd), Some(sub.as_path()));
            assert_eq!(super::context_project(&roots, &sub), Some(sub.as_path()));
            assert_eq!(super::context_project(&roots, &sub.join("missing")), None);
            roots.reverse();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_junction_cannot_carry_the_enclosing_projects_context_outside() {
        let root = crate::test_support::temp_dir("context-junction");
        let project = root.join("project");
        let target = root.join("outside");
        let link = project.join("link");
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&target).unwrap();
        let status = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J", "project\\link", "outside"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(status.status.success());
        assert_eq!(super::context_project(std::slice::from_ref(&project), &link), None);
        assert_eq!(
            super::context_project(&[project, target.clone()], &link),
            Some(target.as_path())
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn forward_and_backward_worktree_spellings_are_the_same_project_path() {
        let dir = std::env::temp_dir().join(format!("barehand-same-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let forward = dir.to_string_lossy().replace('\\', "/");
        assert!(same_file_path(&dir, Path::new(&forward)));
        let _ = std::fs::remove_dir_all(dir);
    }
}
