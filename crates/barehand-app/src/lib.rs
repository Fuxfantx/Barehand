//! The code behind the `barehand` executable: argument parsing, the delegate command and the
//! native window host.

mod acp;
pub mod cli;
pub mod connections;
mod config_health;
pub mod chatgpt;
pub mod copilot;
pub mod vertex;
pub mod delegate;
mod drafts;
pub mod export;
mod gui;
mod math_render;
pub mod mcp;
mod model_discovery;
mod plan_limits;
pub mod rewind;
pub mod shells;
mod sent_files;
mod ui_state;
#[cfg(test)]
mod test_support;

use barehand_core::CancelToken;
use barehand_core::config::Config;
use barehand_core::paths::Paths;
use barehand_platform::console::{Console, install_cancel_handler};

/// The trusted-folder gate shared by GUI turns and the delegate: a session is inside a configured
/// project when its working folder is that project or a descendant of it.
pub(crate) fn folder_is_inside_or_equal(project: &std::path::Path, folder: &std::path::Path) -> bool {
    let canonical = |path: &std::path::Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let project = canonical(project);
    let folder = canonical(folder);
    folder == project || folder.starts_with(project)
}

/// Whether two spellings name the same file/folder. Git reports worktree paths with forward
/// slashes while the project list stores Windows paths; canonicalising both keeps a worktree
/// opened from the Git panel from being added as a second project.
pub(crate) fn same_file_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    if a == b {
        return true;
    }
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy()),
    }
}

/// Process entry point.
pub fn run() {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|value| value.to_string_lossy().into_owned())
        .collect();
    // One settings read answers both the usage language and the data folder, so no mode below
    // resolves the home or parses config.json a second time.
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
            model,
            effort,
        } => {
            let mut console = Console::attach();
            let cancel = CancelToken::new();
            let _ = install_cancel_handler(cancel.clone());
            let args = delegate::DelegateArgs {
                transcript,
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
            let _ = console.write_stderr(&format!("barehand: {message}\n"));
            std::process::exit(delegate::EXIT_USAGE);
        }
    }
}

#[cfg(test)]
mod path_tests {
    use super::same_file_path;

    #[test]
    fn forward_and_backward_worktree_spellings_are_the_same_project_path() {
        let dir = std::env::temp_dir().join(format!(
            "barehand-same-path-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let forward = dir.to_string_lossy().replace('\\', "/");
        assert!(same_file_path(&dir, std::path::Path::new(&forward)));
        let _ = std::fs::remove_dir_all(dir);
    }
}
