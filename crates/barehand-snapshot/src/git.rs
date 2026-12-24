//! The `git` runner: one place that decides how a `git` process is started.
//!
//! `std::process::Command` against the system `git` on `PATH` — no libgit2: the binary is already
//! installed wherever this app is useful, and a C dependency is not welcome in a size-obsessed build.
//!
//! # argv, and what can be pinned *globally*
//!
//! Upstream builds its prefix at `_fh/FreeHand-main/src/freehand/snapshots.py:35`:
//!
//! ```python
//! GIT = ("git", "-c", "core.fsmonitor=false", "-c", "core.quotePath=false")
//! ```
//!
//! **`-c core.fsmonitor=false` is a security pin, not a cosmetic one.** Finding the project's object store
//! means running `git rev-parse --git-common-dir` *inside the user's folder* (`snapshots.py:202-203`), and
//! that reads the project's own `.git/config`; a `core.fsmonitor` value there names a command git will
//! execute (`snapshots.py:34` says exactly this). A folder cloned from anywhere would otherwise be able to
//! run code as the user the moment a turn is checkpointed.
//!
//! `--no-color` and `--no-ext-diff` **cannot** go on every invocation. Measured against git
//! 2.56.0.windows.4: `git commit --no-color` exits 129 with
//! `error: unknown option 'no-color'`, and `git rev-parse --no-color HEAD` accepts the flag as a positional
//! and prints `--no-color` back as if it were a revision. Both belong to the diff family, where they are
//! applied — in [`crate::patch`], mirroring upstream's own argv at `snapshots.py:418`.
//!
//! Globally pinned instead, on every invocation:
//!
//! | pin | why |
//! |---|---|
//! | `-c core.fsmonitor=false` | the project's `.git/config` must not name a command (above) |
//! | `-c core.quotepath=false` | paths arrive as UTF-8 (`说明.md`), not `"\350\257\264…"`, so a path can be turned back into a `PathBuf` (`snapshots.py:35`) |
//! | `-c credential.interactive=false` | no credential prompt may block a background turn |
//! | `-c core.autocrlf=false` | byte fidelity. A machine whose Git config sets `core.autocrlf=input` would otherwise store an LF-normalised copy of a CRLF file and make a restore rewrite every line ending in the tree |
//! | `-c core.safecrlf=false` | `safecrlf` turns a round-trip surprise into a hard error; with autocrlf off this is a belt, and an error storm is worse |
//! | `-c diff.noprefix=false` | unified diff parsing expects `a/`/`b/`; a user with `diff.noprefix=true` must not change the shape of the text |
//! | `-c diff.relative=false` | `diff.relative` silently narrows a diff to the current directory; our paths are repo-relative |
//! | `--no-pager` | a pager is the classic detached-process hang. Valid globally (measured: `git --no-pager rev-parse --is-inside-work-tree` → `true`, exit 0) |
//!
//! # environment
//!
//! The child block is built through [`crate::env::EnvBlock`] rather than a map keyed by exact name, because
//! a Windows environment can carry both `NO_PROXY` and `no_proxy` (a case-sensitive map throws when building
//! the process block and the child never starts). `EnvBlock` is case-insensitively keyed, so each name
//! reaches git exactly once.
//!
//! Every `GIT_*` name is then stripped, **case-insensitively** — a hardening over upstream's
//! `not k.startswith("GIT_")` (`snapshots.py:148`), which suffices on POSIX but not here: Windows names are
//! case-insensitive, so a parent's `git_dir` or `git_alternate_object_directories` would otherwise choose
//! which repository we snapshot and which object stores we read.
//!
//! # no shell, ever
//!
//! A user path is only ever one argv element. No `cmd /C`, no quoting, no interpretation: a file named
//! `x && echo owned.txt` is a filename, and user-derived pathspecs use `:(literal)` magic so git does not
//! glob characters such as `*` or `[`.
//!
//! # output goes to a file
//!
//! stdout and stderr are redirected to capture files, not pipes: no pipe-buffer deadlock when a diff
//! exceeds the buffer, and no console to fight
//! over. It also lets the timeout be a `try_wait` poll with no reader thread to join. Capture files live in
//! **our** repository (`<git-dir>/bh-capture`) or the OS temp directory, never inside the project's `.git`:
//! upstream's rule is that nothing is ever written to the project's own repository (`snapshots.py:8-9`).

use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::env::EnvBlock;

use crate::error::{Error, Result, STDERR_CAP, clip};

/// `CREATE_NO_WINDOW` (`barehand-app/src/exec.rs:36`, `barehand-core/src/env.rs:404`): a snapshot runs beside the UI,
/// and a console flash per turn is both ugly and focus-stealing.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Upstream's `TIMEOUT_S = 30` (`snapshots.py:27`).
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

/// The global pins, in argv order. See the module comment for each one.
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
pub const ENV_PINS: &[&str] = &[
    "GIT_TERMINAL_PROMPT",
    "GIT_LITERAL_PATHSPECS",
    "GIT_ATTR_NOSYSTEM",
    "GIT_MERGE_AUTOEDIT",
];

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

impl Target<'_> {
    fn capture_dir(self) -> PathBuf {
        match self {
            Self::Store { git_dir, .. } => git_dir.join("bh-capture"),
            // Never inside the project's `.git` (see the module comment), so the OS temporary directory.
            Self::Folder(_) | Self::Project(_) | Self::Bare => std::env::temp_dir().join("bh-snap-capture"),
        }
    }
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

    /// Pin the committer identity, so a snapshot commit needs no user config and never asks a GPG key for
    /// one: upstream's `IDENTITY` (`snapshots.py:36`), which it likewise places **before** the subcommand
    /// (`[*GIT, *case, --git-dir, --work-tree, *IDENTITY, *args]`).
    ///
    /// Position matters more than it looks. Appended after `commit`, a `-c` is not a global option at all:
    /// `git commit -m x -c y=z` reads it as `-c/--reedit-message <commit>` and dies with
    /// `fatal: options '-m' and '-c' cannot be used together` — the failure this avoids by going through
    /// [`Cmd::global`].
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
        let mut parts: Vec<String> = vec![self.git.program.to_string_lossy().into_owned()];
        parts.extend(self.global.iter().map(|a| a.to_string_lossy().into_owned()));
        parts.extend(self.args.iter().map(|a| a.to_string_lossy().into_owned()));
        parts.join(" ")
    }

    /// Run it. A non-zero exit becomes [`Error::Git`], carrying git's own stderr.
    ///
    /// # Errors
    /// [`Error::Git`], [`Error::GitTimeout`], [`Error::Spawn`], [`Error::Io`].
    pub fn run(self) -> Result<Output> {
        let argv = self.display();
        let out = self
            .git
            .spawn_and_wait(self.target, &self.global, &self.args, &argv, self.stdout_limit)?;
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

/// Monotonic counter for capture-file names, so two runs in one process never share a file.
static CAPTURE_SEQ: AtomicU64 = AtomicU64::new(0);

/// A fresh number for a scratch filename. Used by this module and by [`crate::restore`]'s merge inputs, so
/// nothing in the process ever writes the same temporary name twice.
#[must_use]
pub(crate) fn next_seq() -> u64 {
    CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed)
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
        let key = std::env::temp_dir()
            .join("bh-snap-probe")
            .join(format!("{}-{}", std::process::id(), next_seq()));
        // `git init` creates the repository it is given, down to the last component, but a directory that
        // already exists and is empty makes it exit 0 *without writing a repository* (measured); the probes
        // would then all answer "not a git repository", which reads exactly like an old git refusing the
        // options. So the folder is handed over unborn.
        let parent = key.parent().unwrap_or(&key).to_path_buf();
        std::fs::create_dir_all(&parent).map_err(|e| Error::io("create probe directory", &e))?;
        let _ = std::fs::remove_dir_all(&key);
        let outcome = self
            .cmd(Target::Bare)
            .config("init.defaultBranch", crate::store::DEFAULT_BRANCH)
            .args([OsString::from("init"), OsString::from("-q"), key.as_os_str().to_owned()])
            .run()
            .and_then(|_| self.verify_features(&key, &key));
        let _ = std::fs::remove_dir_all(&key);
        outcome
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

    /// Run `git merge-file --diff3 -p` on three files we wrote, and require the marker contract
    /// [`crate::restore`] depends on: the exit code is the number of conflicts, and the output carries
    /// `<<<<<<<`, `|||||||`, `=======`, `>>>>>>>`.
    ///
    /// This replaced a probe that passed `--help`, which for `merge-file` prints `usage: git merge-file …`
    /// even on success — so the old probe reported every healthy git as too old and would have turned undo
    /// off on affected Git installations. A probe must test the behaviour, not the help text.
    fn probe_merge_file(&self, target: Target<'_>, git_dir: &Path) -> Result<()> {
        let dir = git_dir.join("bh-capture").join(format!("{}-probe", next_seq()));
        std::fs::create_dir_all(&dir).map_err(|e| Error::io("create probe directory", &e))?;
        let sides: [(&str, &[u8]); 3] = [
            ("ours", b"line one\nours\nline three\n"),
            ("base", b"line one\nshared\nline three\n"),
            ("theirs", b"line one\ntheirs\nline three\n"),
        ];
        let mut paths: Vec<PathBuf> = Vec::with_capacity(3);
        for (role, body) in &sides {
            let p = dir.join(role);
            std::fs::write(&p, body).map_err(|e| Error::io("write probe file", &e))?;
            paths.push(p);
        }
        let mut args: Vec<OsString> = vec![
            OsString::from("merge-file"),
            OsString::from("--diff3"),
            OsString::from("-p"),
        ];
        for role in ["ours", "base", "theirs"] {
            args.push(OsString::from("-L"));
            args.push(OsString::from(role));
        }
        for p in &paths {
            args.push(p.as_os_str().to_os_string());
        }
        let out = self.cmd(target).args(args).allow(0..=129).run();
        for p in &paths {
            let _ = std::fs::remove_file(p);
        }
        let _ = std::fs::remove_dir(&dir);
        if let Some(parent) = dir.parent() {
            let _ = std::fs::remove_dir(parent);
        }
        let out = out?;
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
    /// Built through [`EnvBlock`] so a `NO_PROXY`/`no_proxy` pair collapses to a single entry.
    #[must_use]
    pub fn child_env() -> EnvBlock {
        let base = EnvBlock::from_process();
        let mut env = EnvBlock::from_pairs(
            base.iter()
                // Case-insensitively: see the module comment. Here `git_dir` is as effective as `GIT_DIR`.
                .filter(|(name, _)| !name.to_ascii_uppercase().starts_with("GIT_"))
                .map(|(name, value)| (name.clone(), value.clone())),
        );
        // Never prompt on a terminal; the next pin hardens git's attribute handling.
        // `GIT_ATTR_NOSYSTEM` keeps the *system* gitattributes out of the picture, which matters
        // specifically on this install: `C:\Program Files\Git\etc\gitattributes` maps
        // `*.docx diff=astextplain` (measured with `git check-attr -a -- a.docx`) and the system config
        // gives that driver `textconv=astextplain`, so a plain `git diff` of an Office file would print a
        // *converted* body instead of the file's bytes.
        env.set("GIT_TERMINAL_PROMPT", "0");
        env.set("GIT_ATTR_NOSYSTEM", "1");
        // Nothing may ask a question a background turn cannot answer.
        env.set("GIT_MERGE_AUTOEDIT", "no");
        //
        // **`GIT_LITERAL_PATHSPECS=1` is deliberately NOT set**: measured on git 2.56.0.windows.4,
        // with that variable set, `git add -A -- . ":(exclude,literal)child"` exits 128 with
        // `fatal: pathspec ':(exclude,literal)child' did not match any files` — the variable makes git
        // treat the whole string as a filename, which also switches off the `:(…)` magic prefixes. Since
        // skipping a nested repository *is* that magic (upstream `snapshots.py:194`), honouring the
        // variable would make every checkpoint fail. The protection it was wanted for is kept in the form
        // that composes: every path derived from user input is passed as `:(literal)<path>`, which is
        // git's per-pathspec spelling of the same guarantee and is what upstream itself uses
        // (`snapshots.py:194`, `:405`).
        env
    }

    fn spawn_and_wait(
        &self,
        target: Target<'_>,
        global: &[OsString],
        args: &[OsString],
        label: &str,
        stdout_limit: u64,
    ) -> Result<Output> {
        let seq = CAPTURE_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = u64::from(std::process::id());
        // One directory per *run*, not one per process: a diff asked for on another thread while a turn is
        // checkpointing (`snapshots.py:101` keeps a lock for exactly this) would otherwise have its
        // capture files deleted by, or collide with, the run that shares its folder.
        let capture = target.capture_dir().join(format!("{pid}-{seq}"));
        std::fs::create_dir_all(&capture).map_err(|e| Error::io("create capture directory", &e))?;
        // A guard, not inline deletes: the failure paths (`spawn` refused, a read error, a timeout) return
        // before any trailing cleanup would run — measured as a `bh-snap-capture` folder left behind by
        // `Git::with_program` on a name that cannot start.
        let files = Capture { dir: capture };
        let out_path = files.path("out.bin");
        let err_path = files.path("err.txt");

        let env = Self::child_env();
        let mut cmd = Command::new(&self.program);
        cmd.args(global)
            .args(args)
            .stdin(Stdio::null())
            // Files, not pipes: no buffer deadlock on a large diff, nothing to drain while we wait.
            .stdout(open_capture(&out_path).map_err(|e| Error::io(format!("open {}", out_path.display()), &e))?)
            .stderr(open_capture(&err_path).map_err(|e| Error::io(format!("open {}", err_path.display()), &e))?)
            .env_clear()
            // Keep each name's original spelling; the block already holds one entry per name.
            .envs(env.iter().map(|(k, v)| (OsString::from(k), OsString::from(v))));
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
        let code = wait_bounded(&mut child, self.timeout, label)?;

        let (stdout, over_limit) = read_bounded(&out_path, stdout_limit)
            .map_err(|e| Error::io(format!("read capture {}", out_path.display()), &e))?;
        let (err_bytes, _) = read_bounded(&err_path, 64 * 1024).unwrap_or_default();
        drop(files);
        Ok(Output {
            code,
            stdout,
            stderr: clip(
                String::from_utf8_lossy(&err_bytes).trim_matches(['\r', '\n', '\t', ' ']),
                STDERR_CAP,
            ),
            over_limit,
        })
    }
}

/// One run's capture directory, and its removal.
struct Capture {
    dir: PathBuf,
}

impl Capture {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                remove_when_free(&entry.path());
            }
        }
        // Only this run's directory, so a concurrent run's files are untouched; then the shared parent,
        // when it has become empty, so a finished process leaves nothing in the temporary directory.
        remove_when_free(&self.dir);
        if let Some(parent) = self.dir.parent() {
            remove_when_free(parent);
        }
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

fn open_capture(path: &Path) -> std::io::Result<Stdio> {
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .map(Stdio::from)
}

/// Remove a capture file or directory, retrying briefly.
///
/// On Windows a child's file handle is not always closed by the time `wait` returns, so the delete
/// immediately after exit can fail with a sharing violation — measured here as a `bh-snap-capture` folder
/// left in the temporary directory by the very first run of a process. A few retries clears it; failing
/// after that is still only a leftover file, never a correctness problem, so nothing is reported.
fn remove_when_free(path: &Path) {
    for _ in 0..5 {
        match std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path)) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => return,
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Wait for the child, killing it if the budget runs out. Polling `try_wait` suffices because neither
/// stdout nor stderr is a pipe, so there is nothing to drain concurrently and nothing to deadlock on.
fn wait_bounded(child: &mut Child, timeout: Duration, label: &str) -> Result<Option<i32>> {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.code()),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(Error::GitTimeout {
                        argv: label.to_string(),
                        seconds: timeout.as_secs().max(1),
                    });
                }
                std::thread::sleep(Duration::from_millis(4));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::io("wait for git", &e));
            }
        }
    }
}

/// Read at most `limit` bytes; the second field says the file was larger than that.
fn read_bounded(path: &Path, limit: u64) -> std::io::Result<(Vec<u8>, bool)> {
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut buf = Vec::with_capacity(size.min(limit) as usize);
    // Always use take: a descendant may still grow this file after the metadata check.
    // Probe overflow separately, avoiding Vec growth/doubled capacity for a single sentinel byte.
    file.by_ref().take(limit).read_to_end(&mut buf)?;
    let mut extra = [0u8; 1];
    let over = file.read(&mut extra)? != 0;
    Ok((buf, over))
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
    fn readback_never_exceeds_the_requested_budget() {
        let path = std::env::temp_dir().join(format!("bh-read-limit-{}-{}", std::process::id(), next_seq()));
        std::fs::write(&path, b"abcdef").expect("fixture");
        assert_eq!(read_bounded(&path, 0).unwrap(), (Vec::new(), true));
        assert_eq!(read_bounded(&path, 3).unwrap(), (b"abc".to_vec(), true));
        assert_eq!(read_bounded(&path, 6).unwrap(), (b"abcdef".to_vec(), false));
        assert_eq!(read_bounded(&path, 9).unwrap(), (b"abcdef".to_vec(), false));
        std::fs::remove_file(path).unwrap();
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
