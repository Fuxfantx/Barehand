//! Every failure this crate can produce, as a value the shell can print.
//!
//! Nothing here panics: a missing `git`, a repository that is not ours to read, a snapshot that was
//! never taken — all of them are answers with a message, and
//! `Display` is written for a person in the UI, not for a log scraper. Git's own stderr is carried
//! verbatim (truncated) because it is the only text that explains a refused `add`.

use std::fmt;

/// Shorthand for this crate's results.
pub type Result<T> = std::result::Result<T, Error>;

/// How many characters of git's stderr we keep. Upstream truncates at 500 (`snapshots.py:170`); the
/// number matters less than doing it at all, so a 2 MB libgcrypt dump cannot ride into the transcript.
pub const STDERR_CAP: usize = 500;

/// Why a snapshot operation did not happen.
#[derive(Clone, Debug)]
pub enum Error {
    /// `git` is not on `PATH`, or the name is there but will not start. v1 has no fallback: a fake
    /// snapshot that cannot be restored is worse than no undo at all.
    GitMissing {
        /// The program name we tried to run.
        program: String,
        /// The OS failure, as text.
        detail: String,
    },
    /// `git --version` answered, but not in a shape we can compare.
    GitVersionUnreadable {
        /// The first line of its output.
        output: String,
    },
    /// `git` is older than the features this crate parses. See [`crate::git::Git::verify_features`]:
    /// the version *number* only rejects the hopeless cases; the probe is what we actually rely on.
    GitTooOld {
        /// What we found, e.g. `2.39.0`.
        found: String,
        /// What we need at minimum.
        required: String,
        /// The construct that failed to run, when a probe decided it.
        missing: Option<String>,
    },
    /// A git invocation ran and answered non-zero.
    Git {
        /// The command line as we built it, for the message and for `log::debug!`.
        argv: String,
        /// Its exit code, when the OS reported one.
        code: Option<i32>,
        /// Its stderr, truncated to [`STDERR_CAP`].
        stderr: String,
    },
    /// A git invocation outlived the runner's budget and was killed.
    GitTimeout {
        /// The command line that was killed.
        argv: String,
        /// The budget it exceeded, in whole seconds.
        seconds: u64,
    },
    /// The process could not be created at all (`CREATE_NO_WINDOW`, an argv the OS rejected, …).
    Spawn {
        /// The command line we tried to start.
        argv: String,
        /// The OS failure, as text.
        detail: String,
    },
    /// A filesystem failure, with the operation that hit it.
    Io {
        /// What we were doing, e.g. `write snapshots.json`.
        context: String,
        /// The OS failure, as text.
        detail: String,
    },
    /// `snapshots.json` is not the shape we expect.
    Json {
        /// The file involved.
        path: String,
        /// What serde complained about.
        detail: String,
    },
    /// The private repository exists but is not usable: no `HEAD`, not a git directory, or it records a
    /// different work folder than the caller handed us.
    Repo {
        /// The repository directory.
        path: String,
        /// What is wrong with it.
        detail: String,
    },
    /// No checkpoint was recorded for that turn.
    NoSnapshot {
        /// The turn that was asked for.
        turn: u32,
    },
    /// A path git reported is not one we are willing to touch: `..`, absolute, or a drive-qualified
    /// name. A snapshot of a hostile repository must not become a write outside the work folder.
    PathOutside {
        /// The offending path, as git printed it.
        path: String,
    },
    /// A branch or remote name git would refuse, or would read as an option rather than a ref. The
    /// message is upstream's own sentence where one exists (`gitflow.py:155`, `:159`;
    /// `workbench.py:712`), and git's measured `check-ref-format` text otherwise.
    InvalidRefName {
        /// The name, exactly as the caller supplied it.
        name: String,
        /// The person-facing sentence, already worded.
        message: String,
    },
    /// The work folder itself is missing, so there is nothing to snapshot or restore.
    WorkdirMissing {
        /// The folder.
        path: String,
    },
    /// A file we needed to read is gone or unreadable (it changed under us mid-operation).
    Vanished {
        /// The path.
        path: String,
    },
    /// A selected-file restore was refused. The sentence is ready for the Changes panel.
    FileRestore(String),
}

impl Error {
    /// Wrap an IO failure with the operation name, the way `bh-auth` wraps its storage errors.
    #[must_use]
    pub fn io(context: impl Into<String>, source: &std::io::Error) -> Self {
        Self::Io {
            context: context.into(),
            detail: source.to_string(),
        }
    }

    /// Is this "git is simply not here", which the shell shows as *undo unavailable* rather than as a
    /// failure of the user's action?
    #[must_use]
    pub fn git_unavailable(&self) -> bool {
        matches!(self, Self::GitMissing { .. } | Self::GitTooOld { .. })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::GitMissing { program, detail } => {
                write!(
                    f,
                    "{program} was not found, so rewind is unavailable ({detail})"
                )
            }
            Self::GitVersionUnreadable { output } => {
                write!(f, "could not read the git version from {output:?}")
            }
            Self::GitTooOld {
                found,
                required,
                missing,
            } => {
                write!(f, "git {found} is too old for snapshots; need {required}")?;
                if let Some(m) = missing {
                    write!(f, " ({m} does not work)")?;
                }
                Ok(())
            }
            Self::Git { argv, code, stderr } => match code {
                Some(c) => write!(
                    f,
                    "`{argv}` failed ({c}){stderr_sep}{stderr}",
                    stderr_sep = sep(*c, stderr)
                ),
                None => write!(
                    f,
                    "`{argv}` failed without an exit code{stderr_sep}{stderr}",
                    stderr_sep = sep(0, stderr)
                ),
            },
            Self::GitTimeout { argv, seconds } => {
                write!(f, "`{argv}` took longer than {seconds}s and was killed")
            }
            Self::Spawn { argv, detail } => {
                write!(f, "could not start `{argv}` ({detail})")
            }
            Self::Io { context, detail } => write!(f, "{context}: {detail}"),
            Self::Json { path, detail } => write!(f, "{path} is not readable snapshots: {detail}"),
            Self::Repo { path, detail } => write!(f, "snapshot repository {path}: {detail}"),
            Self::NoSnapshot { turn } => write!(f, "no snapshot was taken before turn {turn}"),
            Self::PathOutside { path } => {
                write!(
                    f,
                    "snapshot refers to {path:?}, which is outside the work folder"
                )
            }
            Self::InvalidRefName { message, .. } => f.write_str(message),
            Self::WorkdirMissing { path } => write!(f, "work folder {path} does not exist"),
            Self::Vanished { path } => write!(f, "{path} changed or disappeared mid-operation"),
            Self::FileRestore(message) => f.write_str(message),
        }
    }
}

/// `: ` when there is stderr text to show, nothing when there is not.
fn sep(_code: i32, stderr: &str) -> &'static str {
    if stderr.is_empty() { "" } else { ": " }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    /// The fall-through for callers that have no context string to add. Prefer [`Error::io`].
    fn from(source: std::io::Error) -> Self {
        Self::io("filesystem", &source)
    }
}

/// Truncate to at most `cap` characters, on a character boundary, and say so when we cut.
#[must_use]
pub fn clip(text: &str, cap: usize) -> String {
    if text.chars().count() <= cap {
        return text.to_string();
    }
    let keep: String = text.chars().take(cap.saturating_sub(1)).collect();
    format!("{keep}\u{2026}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_is_character_safe_and_says_when_it_cut() {
        assert_eq!(clip("hello", 10), "hello");
        assert_eq!(clip("hello", 5), "hello");
        assert_eq!(clip("hello world", 5), "hell\u{2026}");
        // The result is always at most `cap` characters *including* the ellipsis, and a multi-byte
        // character is never split: 2 kept + the ellipsis for cap 3.
        let cut = clip("说明说明说明", 3);
        assert_eq!(cut.chars().count(), 3);
        assert!(cut.ends_with('\u{2026}'));
        assert!(cut.starts_with("说明"));
        // Never longer than the cap, whatever the cap is.
        for n in 1..8 {
            assert!(
                clip("说明说明说明说明", n).chars().count() <= n.max(1),
                "cap {n}"
            );
        }
    }

    #[test]
    fn messages_name_the_thing_that_failed() {
        let e = Error::Git {
            argv: "git add -A".into(),
            code: Some(128),
            stderr: "fatal: something".into(),
        };
        let text = e.to_string();
        assert!(text.contains("git add -A"), "{text}");
        assert!(text.contains("(128)"), "{text}");
        assert!(text.contains("fatal: something"), "{text}");
        // No stderr, no dangling colon.
        let quiet = Error::Git {
            argv: "git add -A".into(),
            code: Some(1),
            stderr: String::new(),
        };
        assert_eq!(quiet.to_string(), "`git add -A` failed (1)");
        assert!(
            Error::GitMissing {
                program: "git".into(),
                detail: "os error 2".into()
            }
            .git_unavailable()
        );
        assert!(!Error::NoSnapshot { turn: 3 }.git_unavailable());
    }
}
