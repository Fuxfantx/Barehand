//! The first-message `<context>` block: the environment, the session journal path when known, and
//! whether its trusted project has an `AGENTS.md`. The file's text is not copied into the block.
//!
//! This is deliberately narrower than the reference harness. Barehand reads no user/global
//! instructions, no `CLAUDE.md` and no Skills here. The trusted project's `AGENTS.md` is the
//! only instruction source, matching the owner's design decision. The first message carries no
//! MCP hint at all; the `barehand -h` help describes how the model reaches MCP servers.

use std::path::{Path, PathBuf};

/// Per-file clamp; a model given a truncated file can read the rest with its shell.
pub const FILE_CLAMP: usize = 40_000;

/// The only project instruction file Barehand reads.
pub const PROJECT_INSTRUCTION_FILE: &str = "AGENTS.md";

/// The host facts the context block names.
#[derive(Clone, Debug)]
pub struct Host {
    pub os: String,
    pub arch: String,
}

impl Default for Host {
    fn default() -> Self {
        Self {
            os: friendly_os(std::env::consts::OS),
            arch: friendly_arch(std::env::consts::ARCH),
        }
    }
}

fn friendly_os(os: &str) -> String {
    match os {
        "windows" => "Windows".to_owned(),
        "macos" => "macOS".to_owned(),
        other => other.to_owned(),
    }
}

fn friendly_arch(arch: &str) -> String {
    match arch {
        "aarch64" => "arm64".to_owned(),
        "x86_64" => "x64".to_owned(),
        other => other.to_owned(),
    }
}

/// The environment lines plus the enclosing git repository when there is one.
#[derive(Clone, Debug)]
pub struct EnvInfo {
    pub cwd: PathBuf,
    pub os: String,
    pub arch: String,
    pub date: String,
    pub git_root: Option<PathBuf>,
    /// Absolute path of this session's `log/journal.jsonl` when the caller knows the session.
    pub journal: Option<PathBuf>,
}

impl EnvInfo {
    /// Collect the environment for `cwd`. `date` starts as the UTC date; the Windows host replaces
    /// it with the person's local date before rendering.
    pub fn collect(cwd: &Path, host: &Host) -> Self {
        let seconds = barehand_core::time::now_secs();
        let (year, month, day) = barehand_core::time::civil_from_days((seconds / 86_400) as i64);
        Self {
            cwd: cwd.to_path_buf(),
            os: host.os.clone(),
            arch: host.arch.clone(),
            date: format!("{year:04}-{month:02}-{day:02}"),
            git_root: git_root(cwd),
            journal: None,
        }
    }

    /// The lines inside `<context>`, with the trustworthy-project fact filled in.
    pub fn render(&self, agents_md: bool) -> String {
        let mut lines = vec![
            format!("os: {} ({})", self.os, self.arch),
            format!("cwd: {}", self.cwd.display()),
        ];
        if let Some(journal) = &self.journal {
            lines.push(format!("journal: {}", journal.display()));
        }
        if let Some(root) = &self.git_root {
            lines.push(format!("git-repo: {}", root.display()));
        }
        lines.push(format!(
            "agents-md: {}",
            if agents_md {
                "found, let it be your long-term memory"
            } else {
                "none in cwd, create AGENTS.md as your long-term memory"
            }
        ));
        lines.push(format!("date: {}", self.date));
        lines.join("\n")
    }
}

fn git_root(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors()
        .find(|folder| folder.join(".git").exists())
        .map(Path::to_path_buf)
}

/// One clamped project instruction file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectInstructions {
    pub path: PathBuf,
    pub text: String,
}

/// Read the project's `AGENTS.md`; a missing, empty or non-UTF-8 file contributes nothing. Call
/// only after the trusted-folder gate has passed.
pub fn load_project_instructions(project_root: &Path) -> Option<ProjectInstructions> {
    let path = project_root.join(PROJECT_INSTRUCTION_FILE);
    let text = std::fs::read_to_string(&path).ok()?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    if text.trim().is_empty() {
        return None;
    }
    Some(ProjectInstructions {
        path,
        text: clamp(text, FILE_CLAMP),
    })
}

fn clamp(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        None => text.to_owned(),
        Some((end, _)) => {
            let mut cut = String::with_capacity(end + 64);
            cut.push_str(&text[..end]);
            cut.push_str("\n…[truncated; full file: the AGENTS.md path above]");
            cut
        }
    }
}

/// The whole block, ready to prepend to the first user message. The project file's text is not
/// included; only whether `AGENTS.md` was found. The environment is always present.
pub fn render_context(env: &EnvInfo, project: Option<&ProjectInstructions>) -> String {
    format!("<context>\n{}\n</context>", env.render(project.is_some()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> Host {
        Host {
            os: "Windows".into(),
            arch: "arm64".into(),
        }
    }

    #[test]
    fn the_environment_names_the_folder_host_date_git_root_and_agents_flag() {
        let root = std::env::temp_dir().join(format!("barehand-context-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let env = EnvInfo::collect(&root.join("sub"), &host());
        let text = env.render(false);
        assert!(text.starts_with("os: Windows (arm64)\n"));
        assert!(text.contains("cwd: "));
        assert!(!text.contains("shell:"));
        assert!(text.contains("agents-md: none in cwd, create AGENTS.md as your long-term memory\n"));
        assert!(!text.contains("journal:"));
        assert!(text.contains("date: "));
        assert!(text.contains(&format!("git-repo: {}", root.display())));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_agents_md_is_read_and_it_is_the_trusted_projects_file() {
        let root = std::env::temp_dir().join(format!("barehand-agents-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("CLAUDE.md"), "claude instructions").unwrap();
        assert!(load_project_instructions(&root).is_none());
        std::fs::write(root.join("AGENTS.md"), "project instructions\n").unwrap();
        let project = load_project_instructions(&root).expect("agents");
        assert!(project.text.contains("project instructions"));
        assert_eq!(project.path, root.join("AGENTS.md"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_context_has_the_exact_simplified_shape_without_a_trusted_project() {
        let env = EnvInfo {
            cwd: PathBuf::from(r"C:\work"),
            os: "Windows".into(),
            arch: "arm64".into(),
            date: "2026-01-02".into(),
            git_root: None,
            journal: None,
        };
        let text = render_context(&env, None);
        assert_eq!(
            text,
            "<context>\nos: Windows (arm64)\ncwd: C:\\work\nagents-md: none in cwd, create AGENTS.md as your long-term memory\ndate: 2026-01-02\n</context>"
        );
        assert!(!text.contains("<environment>"));
        assert!(!text.contains("<project_instructions"));
        assert!(!text.contains("<skills"));
        assert!(!text.contains("<user_instructions"));
    }

    #[test]
    fn the_context_reports_a_found_agents_file_without_its_contents_or_path() {
        let root = std::env::temp_dir().join(format!("barehand-agents-found-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("AGENTS.md"), "secret project instructions\n").unwrap();
        let project = load_project_instructions(&root).expect("agents");
        let env = EnvInfo {
            cwd: root.clone(),
            os: "Windows".into(),
            arch: "arm64".into(),
            date: "2026-01-02".into(),
            git_root: None,
            journal: None,
        };
        let text = render_context(&env, Some(&project));
        assert!(text.contains("agents-md: found, let it be your long-term memory\n"));
        assert!(!text.contains("long-term memory.\n"));
        assert!(!text.contains("secret project instructions"));
        assert!(!text.contains("AGENTS.md"));
        assert!(!text.contains("project_instructions"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_context_carries_no_mcp_hint() {
        let env = EnvInfo {
            cwd: PathBuf::from(r"C:\work"),
            os: "Windows".into(),
            arch: "arm64".into(),
            date: "2026-01-02".into(),
            git_root: None,
            journal: None,
        };
        let text = render_context(&env, None);
        assert!(!text.contains("<mcp_servers>"), "{text}");
        assert!(!text.contains("barehand mcp"), "{text}");
        assert!(!text.contains("config.json"), "{text}");
        assert!(text.ends_with("\n</context>"));
    }

    #[test]
    fn the_context_places_the_journal_line_between_cwd_and_the_git_repo() {
        let env = EnvInfo {
            cwd: PathBuf::from(r"C:\work\sub"),
            os: "Windows".into(),
            arch: "arm64".into(),
            date: "2026-01-02".into(),
            git_root: Some(PathBuf::from(r"C:\work")),
            journal: Some(PathBuf::from(r"C:\sessions\s-1\log\journal.jsonl")),
        };
        let text = render_context(&env, None);
        assert_eq!(
            text,
            "<context>\nos: Windows (arm64)\ncwd: C:\\work\\sub\njournal: C:\\sessions\\s-1\\log\\journal.jsonl\ngit-repo: C:\\work\nagents-md: none in cwd, create AGENTS.md as your long-term memory\ndate: 2026-01-02\n</context>"
        );
    }

    #[test]
    fn the_context_omits_the_journal_line_when_no_journal_is_known() {
        let env = EnvInfo {
            cwd: PathBuf::from(r"C:\work"),
            os: "Windows".into(),
            arch: "arm64".into(),
            date: "2026-01-02".into(),
            git_root: Some(PathBuf::from(r"C:\work")),
            journal: None,
        };
        let text = render_context(&env, None);
        assert_eq!(
            text,
            "<context>\nos: Windows (arm64)\ncwd: C:\\work\ngit-repo: C:\\work\nagents-md: none in cwd, create AGENTS.md as your long-term memory\ndate: 2026-01-02\n</context>"
        );
        assert!(!text.contains("journal:"));
    }

    #[test]
    fn a_large_agents_file_is_clamped_with_a_marker() {
        let root = std::env::temp_dir().join(format!("barehand-agents-big-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let big = "x".repeat(FILE_CLAMP + 100);
        std::fs::write(root.join("AGENTS.md"), big).unwrap();
        let project = load_project_instructions(&root).unwrap();
        assert!(project.text.contains("truncated"));
        assert!(project.text.chars().count() < FILE_CLAMP + 200);
        // Exact character limit boundary on multibyte text is preserved without splitting UTF-8.
        let exact = "字".repeat(5);
        assert_eq!(clamp(&exact, 5), exact);
        assert_eq!(
            clamp(&exact, 3),
            format!("{}\n…[truncated; full file: the AGENTS.md path above]", "字".repeat(3))
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
