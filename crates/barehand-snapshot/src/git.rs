//! System Git for private checkpoints. Each path is one argument, never shell input.
//!
//! Even project discovery reads `.git/config`: pin `core.fsmonitor=false` so discovery cannot
//! launch a project-supplied command. Strip inherited `GIT_*` names case-insensitively to prevent
//! redirection to another index, repository or object store. Preserve file bytes and UTF-8 paths,
//! pin the expected diff prefixes and disable interactive prompts. Options specific to diff, such
//! as `--no-ext-diff` and `--no-color`, belong in [`crate::patch`], not in the global prefix.
//!
//! Output goes to delete-on-close files in the private store or OS temporary directory, never
//! the project's `.git`. A large diff cannot fill a pipe while the parent waits for Git.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::env::EnvBlock;
use barehand_platform::capture::{Capture, wait_bounded};

use crate::error::{Error, Result, STDERR_CAP, clip};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Per-command timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// The oldest `git` this crate will drive on the strength of its version string alone. `core.quotepath` is
/// passed on every invocation and arrived in git 2.8.0, so an older binary cannot be trusted to accept our
/// argv at all. [`Git::verify_features`] then *probes* the constructs we parse: that, not the number, is
/// the authority on "is this git usable here".
pub const MIN_GIT: GitVersion = GitVersion {
    major: 2,
    minor: 8,
    patch: 0,
};

/// Read-back ceiling for one stdout capture, so a pathological repository cannot exhaust memory.
/// Comfortably above the 400 000 characters [`crate::patch`] keeps (`snapshots.py:401`).
pub const STDOUT_CAP: u64 = 64 * 1024 * 1024;

/// Global Git options in argv order.
pub const PINS: &[&str] = &[
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.quotepath=false",
    "-c",
    "credential.interactive=false",
    "-c",
    "core.autocrlf=false",
    "-c",
    "core.safecrlf=false",
    "-c",
    "diff.noprefix=false",
    "-c",
    "diff.relative=false",
    // An over-cap file that already has a commit becomes ignored; a plain `add -A` still stages its
    // removal, but naming it as a pathspec exclusion makes git *advise* `-f` and fail (measured, exit 1).
    // The pin keeps the checkpoint as it always was: the file stays in the index and the tree.
    "-c",
    "advice.addIgnoredFile=false",
];

/// The environment names this runner sets itself, after stripping the inherited `GIT_*`.
pub const ENV_PINS: &[&str] = &["GIT_TERMINAL_PROMPT", "GIT_ATTR_NOSYSTEM", "GIT_MERGE_AUTOEDIT"];

/// A parsed `git version A.B.C`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct GitVersion {
    /// Major, e.g. `2`.
    pub major: u32,
    /// Minor, e.g. `56`.
    pub minor: u32,
    /// Patch, e.g. `0`.
    pub patch: u32,
}

impl GitVersion {
    /// Pull a version out of the first line of `git --version`, e.g. `git version 2.56.0.windows.4`.
    /// Tolerates the `windows.N` suffix and a missing patch digit.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let line = text.lines().next()?.trim();
        let rest = line.strip_prefix("git version").unwrap_or(line).trim();
        let mut parts = rest.split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        let patch_text = parts.next().unwrap_or("0");
        let digits: String = patch_text.chars().take_while(char::is_ascii_digit).collect();
        let patch = digits.parse().unwrap_or(0);
        Some(Self { major, minor, patch })
    }
}

impl std::fmt::Display for GitVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Which repository and folder one invocation talks to.
#[derive(Clone, Copy, Debug)]
pub enum Target<'a> {
    /// Our private snapshot repository: `--git-dir` plus `--work-tree`, exactly as upstream passes them
    /// (`snapshots.py:159`), with the work folder as the process cwd so relative pathspecs mean what the
    /// caller thinks they mean.
    Store {
        /// The repository directory: `<repo>`, whose `.git` `init` created, or `<repo>/.git` itself.
        /// `--git-dir` names the git directory *itself*, never its parent (measured: pointing it at the
        /// parent answers "fatal: not a git repository", and at `<repo>/.git` works).
        git_dir: &'a Path,
        /// The folder being snapshotted.
        work_dir: &'a Path,
    },
    /// Run inside a folder against whatever repository owns it, with no `--git-dir`. Read-only use only:
    /// the probe that finds the project's object store (`snapshots.py:202`).
    Folder(&'a Path),
    /// Run inside a working folder against its own repository, allowing the command to write to it
    /// (fetch, pull, push, stash). The Git panel uses this for remote operations.
    Project(&'a Path),
    /// No repository at all: `git --version`.
    Bare,
}

/// The git directory that `--git-dir` must name for a store rooted at `repo`: the `.git` inside it when
/// there is one, otherwise the path itself (a bare-style layout).
fn git_dir_of(repo: &Path) -> PathBuf {
    let dot = repo.join(".git");
    if dot.is_dir() { dot } else { repo.to_path_buf() }
}

/// One completed git run.
#[derive(Clone, Debug)]
pub struct Output {
    /// The exit code, if the OS reported one.
    pub code: Option<i32>,
    /// Everything it wrote to stdout, up to [`STDOUT_CAP`].
    pub stdout: Vec<u8>,
    /// Its stderr, trimmed and truncated to [`STDERR_CAP`] characters, ready to show a person.
    pub stderr: String,
    /// Whether stdout hit the cap, so `stdout` is a prefix rather than the whole thing.
    pub over_limit: bool,
}

impl Output {
    /// stdout as text. `git` writes UTF-8 for paths (we pin `core.quotepath=false`) and raw file bytes
    /// inside a patch body, so a body that is not UTF-8 can only be shown lossily — which is what upstream
    /// does too (`encoding="utf-8", errors="replace"`, `snapshots.py:160`).
    #[must_use]
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    // Structured listings must be complete before any restore decisions use their paths.
    pub(crate) fn require_complete(&self, repo: &Path) -> Result<()> {
        if self.over_limit {
            return Err(Error::Repo {
                path: repo.display().to_string(),
                detail: "git output exceeded the capture limit; refusing an incomplete file listing".into(),
            });
        }
        Ok(())
    }

    /// Whether the run succeeded.
    #[must_use]
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// Split a `-z` record list: NUL-terminated fields, with no C-quoting to undo.
#[must_use]
pub fn split_z(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter(|f| !f.is_empty())
        // NTFS stores names as UTF-16 and git writes UTF-8, so this is valid UTF-8 in every case we can
        // reach; lossy keeps a pathological name readable instead of failing the whole run.
        .map(|f| String::from_utf8_lossy(f).into_owned())
        .collect()
}

/// A git invocation under construction. Nothing runs until [`Cmd::run`].
///
/// The command line is kept as two lists rather than one, because git parses options **relative to the
/// subcommand**: `-c` before `commit` sets a config, `-c` after it asks for a commit to re-edit. A single
/// vector would make that a convention someone eventually breaks.
pub struct Cmd<'a> {
    git: &'a Git,
    target: Target<'a>,
    /// Everything before the subcommand: the pins, `--git-dir`, `--work-tree`, `--no-pager`, identity.
    global: Vec<OsString>,
    /// The subcommand and its own arguments, in order.
    args: Vec<OsString>,
    /// Exit codes that are an answer rather than a failure — `git merge-file` reports its conflict count
    /// as the exit code, and a conflict is not an error (`crate::restore` turns it into markers).
    allow: Vec<i32>,
    stdout_limit: u64,
    stdin: Option<std::fs::File>,
    index_file: Option<PathBuf>,
}

impl<'a> Cmd<'a> {
    /// Append one argv element. Never a shell: the value reaches `git` exactly as written.
    #[must_use]
    pub fn arg(mut self, value: impl AsRef<OsStr>) -> Self {
        self.args.push(value.as_ref().to_os_string());
        self
    }

    /// Append many argv elements.
    #[must_use]
    pub fn args<I, S>(mut self, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args.extend(values.into_iter().map(|v| v.as_ref().to_os_string()));
        self
    }

    /// Supply a local identity and disable signing. These `-c` settings must precede the
    /// subcommand: `git commit -c` means re-editing an existing commit message.
    #[must_use]
    pub fn identity(self) -> Self {
        self.global([
            OsString::from("-c"),
            OsString::from("user.name=barehand"),
            OsString::from("-c"),
            OsString::from("user.email=barehand@localhost"),
            OsString::from("-c"),
            OsString::from("commit.gpgsign=false"),
        ])
    }

    /// Treat these non-zero exit codes as success.
    #[must_use]
    pub fn allow(mut self, codes: impl IntoIterator<Item = i32>) -> Self {
        self.allow.extend(codes);
        self
    }

    pub(crate) fn stdout_limit(mut self, limit: u64) -> Self {
        self.stdout_limit = limit.min(STDOUT_CAP);
        self
    }

    /// File-backed input keeps bulk ref transactions off the command line and avoids pipe waits.
    pub(crate) fn stdin(mut self, file: std::fs::File) -> Self {
        self.stdin = Some(file);
        self
    }

    /// A rewind captures just its own paths, never the shared working index.
    pub(crate) fn index_file(mut self, path: &Path) -> Self {
        self.index_file = Some(path.to_owned());
        self
    }

    /// Add one **global** `-c key=value` pin, i.e. before the subcommand.
    ///
    /// This exists because `git init -c foo=bar` is a usage error (measured: `git commit --no-color` answers
    /// `error: unknown option`, and the same applies to `-c` after the subcommand), so a pin that has to
    /// outrank the repository's own config cannot simply be appended to the caller's argument list.
    #[must_use]
    pub fn config(self, key: &str, value: &str) -> Self {
        self.global([OsString::from("-c"), OsString::from(format!("{key}={value}"))])
    }

    /// Append options to the **global** section — the part of the command line before the subcommand,
    /// where `-c`, `--git-dir` and `--no-pager` live.
    #[must_use]
    fn global(mut self, values: impl IntoIterator<Item = OsString>) -> Self {
        self.global.extend(values);
        self
    }

    /// The command line, lossy, for messages and `log::debug!`.
    #[must_use]
    pub fn display(&self) -> String {
        let mut text = self.git.program.to_string_lossy().into_owned();
        for arg in self.global.iter().chain(&self.args) {
            text.push(' ');
            text.push_str(&arg.to_string_lossy());
        }
        text
    }

    /// Run it. A non-zero exit becomes [`Error::Git`], carrying git's own stderr.
    ///
    /// # Errors
    /// [`Error::Git`], [`Error::GitTimeout`], [`Error::Spawn`], [`Error::Io`].
    pub fn run(mut self) -> Result<Output> {
        let argv = self.display();
        let out = self.git.spawn_and_wait(&mut self, &argv)?;
        if out.success() || out.code.is_some_and(|c| self.allow.contains(&c)) {
            return Ok(out);
        }
        Err(Error::Git {
            argv,
            code: out.code,
            stderr: out.stderr,
        })
    }
}

/// The `git` executable, its verified version, and the run budget.
#[derive(Clone, Debug)]
pub struct Git {
    program: OsString,
    version: GitVersion,
    timeout: Duration,
}

static CAPTURE_SEQ: AtomicU64 = AtomicU64::new(0);

#[must_use]
pub(crate) fn next_seq() -> u64 {
    CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Own only a directory created by this invocation. PID reuse must not turn cleanup into
/// deletion of a different process's files.
pub(crate) struct Scratch(pub PathBuf);

impl Scratch {
    pub fn new(parent: &Path, purpose: &str) -> Result<Self> {
        loop {
            let dir = parent.join(format!("bh-{purpose}-{}-{}", std::process::id(), next_seq()));
            match std::fs::create_dir(&dir) {
                Ok(()) => return Ok(Self(dir)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(Error::io(format!("create {}", dir.display()), &e)),
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Git {
    /// The program name we run, resolved through `PATH`.
    pub const PROGRAM: &str = "git";

    /// Find `git` on `PATH` and read its version.
    ///
    /// A missing git is [`Error::GitMissing`] — which the shell shows as *undo is unavailable*, never as a
    /// silent no-op snapshot; there is no fallback path in this crate.
    ///
    /// # Errors
    /// [`Error::GitMissing`], [`Error::GitVersionUnreadable`], [`Error::GitTooOld`], [`Error::Spawn`],
    /// [`Error::GitTimeout`], [`Error::Git`], [`Error::Io`].
    pub fn discover() -> Result<Self> {
        Self::with_program(OsString::from(Self::PROGRAM))
    }

    /// As [`Git::discover`], for an explicit path (a settings field, or a test fixture).
    ///
    /// # Errors
    /// As [`Git::discover`].
    pub fn with_program(program: impl Into<OsString>) -> Result<Self> {
        let program = program.into();
        let probe = Self {
            program: program.clone(),
            version: GitVersion {
                major: 0,
                minor: 0,
                patch: 0,
            },
            timeout: DEFAULT_TIMEOUT,
        };
        let out = probe.cmd(Target::Bare).arg("--version").run().map_err(|e| match e {
            // `git` not being there at all is the one case worth naming distinctly.
            Error::Spawn { detail, .. } => Error::GitMissing {
                program: program.to_string_lossy().into_owned(),
                detail,
            },
            other => other,
        })?;
        let text = out.text();
        let Some(version) = GitVersion::parse(&text) else {
            return Err(Error::GitVersionUnreadable {
                output: clip(&text, 120),
            });
        };
        if version < MIN_GIT {
            return Err(Error::GitTooOld {
                found: version.to_string(),
                required: MIN_GIT.to_string(),
                missing: Some("core.quotepath".to_string()),
            });
        }
        Ok(Self {
            program,
            version,
            timeout: DEFAULT_TIMEOUT,
        })
    }

    /// The version this runner was built against.
    #[must_use]
    pub fn version(&self) -> GitVersion {
        self.version
    }

    /// The program name, for messages.
    #[must_use]
    pub fn program(&self) -> &OsStr {
        &self.program
    }

    /// The per-invocation budget.
    #[must_use]
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Set the budget (upstream's is 30 s; the case that needs more is a very large folder).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Start a pinned invocation. Add the subcommand with [`Cmd::arg`], then [`Cmd::run`].
    #[must_use]
    pub fn cmd<'a>(&'a self, target: Target<'a>) -> Cmd<'a> {
        let mut global: Vec<OsString> = PINS.iter().map(|p| OsString::from(*p)).collect();
        if let Target::Store { git_dir, work_dir } = target {
            global.push(OsString::from(format!("--git-dir={}", git_dir_of(git_dir).display())));
            global.push(OsString::from(format!("--work-tree={}", work_dir.display())));
        }
        global.push(OsString::from("--no-pager"));
        Cmd {
            git: self,
            target,
            global,
            args: Vec::new(),
            allow: Vec::new(),
            stdout_limit: STDOUT_CAP,
            stdin: None,
            index_file: None,
        }
    }

    /// Answer once per process whether this git understands the constructs this crate parses.
    ///
    /// A turn asks for this before any other work. The answer is a property of the installed binary and
    /// the argv this crate builds, not of the folder, so proving it again on every turn only ever cost five
    /// git launches. The probe runs against a scratch repository of its own, so a stale `index.lock` in a
    /// repository a crashed writer abandoned can never be read as "git is too old".
    ///
    /// # Errors
    /// As [`Git::verify_features`].
    pub fn ensure_usable(&self) -> Result<()> {
        static PROBED: std::sync::OnceLock<std::result::Result<(), String>> = std::sync::OnceLock::new();
        let verdict = PROBED.get_or_init(|| self.probe_in_scratch().map_err(|e| e.to_string()));
        verdict.clone().map_err(|detail| Error::GitTooOld {
            found: self.version.to_string(),
            required: MIN_GIT.to_string(),
            missing: Some(detail),
        })
    }

    /// Run [`Git::verify_features`] in a temporary repository this crate creates and removes.
    fn probe_in_scratch(&self) -> Result<()> {
        let scratch = Scratch::new(&std::env::temp_dir(), "snap-probe")?;
        let key = scratch.0.join("repo");
        self.cmd(Target::Bare)
            .config("init.defaultBranch", crate::store::DEFAULT_BRANCH)
            .args([OsString::from("init"), OsString::from("-q"), key.as_os_str().to_owned()])
            .run()?;
        self.verify_features(&key, &key)
    }

    /// Probe the constructs this crate parses against a repository we own, and name the first one the
    /// installed git refused. This is how "too old" becomes a measured fact rather than a changelog claim:
    /// a git that accepts our argv is a git whose output we can parse.
    ///
    /// `git_dir`/`work_dir` must be a real repository (the permanent one at init, or the scratch repository
    /// [`Git::ensure_usable`] created). Read-only apart from `add`, which is why it is given a directory that
    /// is ours.
    ///
    /// # Errors
    /// [`Error::GitTooOld`] with `missing` naming the construct, plus anything the runner can report.
    pub fn verify_features(&self, git_dir: &Path, work_dir: &Path) -> Result<()> {
        let target = Target::Store { git_dir, work_dir };
        // Each probe states the exit codes that mean "understood". A git without the feature answers 129
        // (`error: unknown option`) or 128, which is not in the list, and the message check is the belt for
        // a git that words its refusal differently.
        let probes: &[(&str, &[&str], &[i32])] = &[
            (
                "git diff --no-renames --no-color --no-ext-diff --no-textconv --unified=3",
                &[
                    "diff",
                    "--no-renames",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--unified=3",
                    "--exit-code",
                    "--quiet",
                ],
                // 0 = nothing changed, 1 = something did. Both mean the flags parsed.
                &[0, 1],
            ),
            (
                "git diff --name-status --no-renames -z",
                &["diff", "--name-status", "--no-renames", "-z", "--exit-code", "--quiet"],
                &[0, 1],
            ),
            (
                "git ls-files --others --exclude-standard -z",
                &["ls-files", "--others", "--exclude-standard", "-z"],
                &[0],
            ),
            (
                // The pathspec magic upstream relies on for the same reason (`snapshots.py:194`).
                "pathspec magic :(exclude,literal)",
                &["ls-files", "--", ":(exclude,literal)."],
                &[0],
            ),
        ];
        for (name, args, expect) in probes {
            let out = self.cmd(target).args(args.iter().copied()).allow(0..=129).run()?;
            if git_refused(&out.stderr) || !expect.contains(&out.code.unwrap_or(-1)) {
                return Err(Error::GitTooOld {
                    found: self.version.to_string(),
                    required: MIN_GIT.to_string(),
                    missing: Some((*name).to_string()),
                });
            }
        }
        self.probe_merge_file(target, git_dir)
    }

    /// Check actual conflict markers and exit status; `merge-file --help` cannot establish either.
    fn probe_merge_file(&self, target: Target<'_>, git_dir: &Path) -> Result<()> {
        let dir = Scratch::new(git_dir, "merge-probe")?;
        let sides: [(&str, &[u8]); 3] = [
            ("ours", b"line one\nours\nline three\n"),
            ("base", b"line one\nshared\nline three\n"),
            ("theirs", b"line one\ntheirs\nline three\n"),
        ];
        let mut command = self.cmd(target).args(["merge-file", "--diff3", "-p"]);
        for (role, _) in &sides {
            command = command.args(["-L", *role]);
        }
        for (role, body) in &sides {
            let p = dir.0.join(role);
            std::fs::write(&p, body).map_err(|e| Error::io("write probe file", &e))?;
            command = command.arg(p);
        }
        let out = command.allow(0..=129).run()?;
        let markers = ["<<<<<<<", "|||||||", "=======", ">>>>>>>"];
        let missing = markers
            .iter()
            .find(|m| !out.stdout.windows(m.len()).any(|w| w == m.as_bytes()));
        if git_refused(&out.stderr) || out.code != Some(1) || missing.is_some() {
            return Err(Error::GitTooOld {
                found: self.version.to_string(),
                required: MIN_GIT.to_string(),
                missing: Some(match missing {
                    Some(m) => format!("git merge-file --diff3 -p: no {m} marker"),
                    None => format!("git merge-file --diff3 -p: exit {:?}, not 1", out.code),
                }),
            });
        }
        Ok(())
    }

    /// The child's environment: this process's block, minus every `GIT_*`, plus this runner's own pins.
    ///
    /// Windows environment names are deduplicated case-insensitively.
    #[must_use]
    pub fn child_env() -> EnvBlock {
        let mut env = EnvBlock::from_process();
        env.strip_git();
        // System attributes may attach text conversion drivers to binary documents.
        env.set("GIT_TERMINAL_PROMPT", "0");
        env.set("GIT_ATTR_NOSYSTEM", "1");
        env.set("GIT_MERGE_AUTOEDIT", "no");
        // Global GIT_LITERAL_PATHSPECS would disable :(exclude,literal) for nested repos.
        // Use :(literal) on each user-supplied pathspec instead.
        env
    }

    fn spawn_and_wait(&self, request: &mut Cmd<'_>, label: &str) -> Result<Output> {
        let target = request.target;
        let env = Self::child_env();
        let mut cmd = Command::new(&self.program);
        let files = match target {
            Target::Store { git_dir, .. } => Capture::redirect(&mut cmd, git_dir),
            _ => Capture::redirect(&mut cmd, &std::env::temp_dir()),
        }
        .map_err(|e| Error::io("redirect Git output", &e))?;
        cmd.args(&request.global)
            .args(&request.args)
            .stdin(request.stdin.take().map_or_else(Stdio::null, Stdio::from))
            .env_clear()
            .envs(env.iter());
        if let Some(index) = &request.index_file {
            cmd.env("GIT_INDEX_FILE", index);
        }
        match target {
            Target::Store { work_dir, .. } | Target::Folder(work_dir) | Target::Project(work_dir) => {
                cmd.current_dir(work_dir);
            }
            Target::Bare => {}
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().map_err(|e| Error::Spawn {
            argv: label.to_string(),
            detail: e.to_string(),
        })?;
        drop(cmd);
        let status = wait_bounded(&mut child, self.timeout)
            .map_err(|e| Error::io("wait for git", &e))?
            .ok_or_else(|| Error::GitTimeout {
                argv: label.to_owned(),
                seconds: self.timeout.as_secs().max(1),
            })?;
        let captured = files
            .read(request.stdout_limit, 64 * 1024)
            .map_err(|e| Error::io("read Git output", &e))?;
        Ok(Output {
            code: status.code(),
            stdout: captured.stdout,
            stderr: clip(
                String::from_utf8_lossy(&captured.stderr).trim_matches(['\r', '\n', '\t', ' ']),
                STDERR_CAP,
            ),
            over_limit: captured.truncated,
        })
    }
}

/// Did git reject the *command line* itself, as opposed to answering a question?
///
/// Deliberately narrow. `usage: git …` is **not** evidence of a refusal — `git merge-file --help` prints it
/// on success — so only the two messages git emits for an unparsable option are matched, and the probes in
/// [`Git::verify_features`] additionally require the exit code they expect.
fn git_refused(stderr: &str) -> bool {
    let hay = stderr.to_ascii_lowercase();
    hay.contains("unknown option") || hay.contains("bad option") || hay.contains("unknown syntax")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_structured_output_is_never_accepted() {
        let mut output = Output {
            code: Some(0),
            stdout: Vec::new(),
            stderr: String::new(),
            over_limit: true,
        };
        assert!(output.require_complete(Path::new("repo")).is_err());
        output.over_limit = false;
        assert!(output.require_complete(Path::new("repo")).is_ok());
    }

    #[test]
    fn version_parse_handles_the_real_string_and_the_suffixes() {
        assert_eq!(
            GitVersion::parse("git version 2.56.0.windows.4\n"),
            Some(GitVersion {
                major: 2,
                minor: 56,
                patch: 0
            })
        );
        assert_eq!(
            GitVersion::parse("git version 2.39.1"),
            Some(GitVersion {
                major: 2,
                minor: 39,
                patch: 1
            })
        );
        // A two-part version still reads; the patch is 0 rather than a guess.
        assert_eq!(
            GitVersion::parse("git version 2.40"),
            Some(GitVersion {
                major: 2,
                minor: 40,
                patch: 0
            })
        );
        assert_eq!(GitVersion::parse(""), None);
        assert_eq!(GitVersion::parse("git version bc"), None);
        assert_eq!(GitVersion::parse("hello"), None);
    }

    #[test]
    fn the_floor_rejects_older_gits() {
        assert!(GitVersion::parse("git version 2.8.0").is_some_and(|v| v >= MIN_GIT));
        assert!(GitVersion::parse("git version 2.7.4").is_some_and(|v| v < MIN_GIT));
        assert!(GitVersion::parse("git version 1.9.5").is_some_and(|v| v < MIN_GIT));
    }

    #[test]
    fn child_env_has_no_case_duplicates_and_no_inherited_git_overrides() {
        let env = Git::child_env();
        assert!(
            !env.has_case_duplicates(),
            "the block must reach git with one entry per name"
        );
        for (name, _) in env.iter() {
            let upper = name.to_ascii_uppercase();
            if ENV_PINS.contains(&upper.as_str()) {
                continue;
            }
            assert!(!upper.starts_with("GIT_"), "inherited GIT_* survived: {name}");
        }
        assert_eq!(env.get("GIT_TERMINAL_PROMPT"), Some("0"));
        assert_eq!(env.get("GIT_ATTR_NOSYSTEM"), Some("1"));
        // Measured, and the reason it is absent: with it set, `git add -A -- . ":(exclude,literal)child"`
        // fails with `fatal: pathspec '…' did not match any files`, because the variable switches off the
        // magic prefixes along with the globbing. See `child_env`.
        assert_eq!(
            env.get("GIT_LITERAL_PATHSPECS"),
            None,
            "GIT_LITERAL_PATHSPECS breaks :(…) magic pathspecs"
        );
    }

    #[test]
    fn split_z_drops_the_trailing_empty_field() {
        assert_eq!(split_z(b"a\0b\0"), vec!["a".to_string(), "b".to_string()]);
        assert_eq!(split_z(b""), Vec::<String>::new());
        assert_eq!(split_z(b"one\0"), vec!["one".to_string()]);
        // A name that is not valid UTF-8 survives as replacement text rather than failing the run.
        let odd = split_z(b"bad\xffname\0");
        assert_eq!(odd.len(), 1);
    }

    #[test]
    fn global_pins_are_the_settings_not_the_diff_flags() {
        let joined = PINS.join(" ");
        for want in [
            "core.fsmonitor=false",
            "core.quotepath=false",
            "credential.interactive=false",
            "core.autocrlf=false",
            "diff.noprefix=false",
        ] {
            assert!(joined.contains(want), "missing pin {want} in {joined}");
        }
        // Measured to be rejected by `git commit`, so they must not be here.
        assert!(!joined.contains("no-color"), "see the module comment");
        assert!(!joined.contains("no-ext-diff"));
    }

    #[test]
    fn refused_detects_the_command_line_rejections_only() {
        assert!(git_refused("error: unknown option `no-color'"));
        assert!(git_refused("error: unknown syntax of the argument"));
        // The two things that must NOT read as a refusal.
        assert!(!git_refused(
            "usage: git merge-file [<options>] [-L <name1>] <file1> <orig> <file2>"
        ));
        assert!(!git_refused(
            "fatal: not a git repository (or any of the parent directories): .git"
        ));
        assert!(!git_refused(""));
    }
}
