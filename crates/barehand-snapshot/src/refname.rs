//! Git ref names, validated in one place.
//!
//! # Why this module exists
//!
//! Upstream FreeHand does not carry a rule engine for branch names: it hands the name to
//! `git check-ref-format --branch` (`_fh/FreeHand-main/src/freehand/gitflow.py:196`, and the same call
//! before `switch`/`branch`/`merge`/`worktree-add` at `workbench.py:739`), and lets git refuse it. It
//! does carry two narrower calculators of its own:
//!
//! * `branch_name()` — strips, rejects empty, a leading `-`, and names over 200 characters
//!   (`gitflow.py:184-188`);
//! * a remote-name regex, `[A-Za-z0-9][A-Za-z0-9_.-]*`, with the sentence *"Choose a valid remote name."*
//!   (`workbench.py:711-712`).
//!
//! Upstream patch #563 then added a third, one-line rule at every place a branch or remote was about to be used
//! as an **operand**: reject a name that starts with `-`, because `git push --set-upstream origin
//! --receive-pack=…` reads the ref as an option and runs a program. Its messages are *"Invalid branch
//! name."* and *"Invalid remote name."* (`gitflow.py:155`, `:159`, `:219`; `workbench.py:736-737`).
//!
//! [`crate::store::Store`] validates the ref it creates — `refs/heads/barehand-snap` — through [`branch`];
//! [`branch`], [`remote`] and [`operand`] are the single calculators for callers validating ref names
//! before passing them to `git` (`RefKind` is re-exported from the crate root).
//!
//! # The rules, and which upstream mechanism each one mirrors
//!
//! [`branch`] reproduces `git check-ref-format --branch`, measured on this device as git
//! 2.56.0.windows.4. The rule list is `git-check-ref-format(1)` §DESCRIPTION; `--branch` is stricter in
//! two ways the documentation names: **a leading `-` is refused**, and the exact name `HEAD` is refused
//! even though `refs/heads/HEAD` is a well-formed ref. A dash is still legal at the start of a later
//! component (`feature/-x` is valid), which is the distinction the manual draws at lines 84-87.
//!
//! [`remote`] reproduces upstream's regex rather than git's ref rules, because that is the check
//! upstream actually runs before `git remote add`. It is deliberately looser than git for `release..2`
//! and `x.lock` (the regex accepts them; git's own `remote add` then refuses them — measured) and
//! deliberately tighter for `feature/x` (git accepts that, upstream's regex does not). Both facts are
//! asserted in the tests so a later reader cannot "fix" the regex into a different validator by accident.
//!
//! [`operand`] is #563's guard on its own: a name that starts with `-` is an option to git, not a ref.

use std::fmt;

use crate::error::Error;

/// Which namespace a name belongs to. It decides the sentence a person reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefKind {
    /// `refs/heads/*`, or the shorthand `git check-ref-format --branch` accepts.
    Branch,
    /// A configured remote name, i.e. a `[remote "<name>"]` section.
    Remote,
}

impl RefKind {
    /// The word upstream uses in its messages.
    #[must_use]
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Branch => "branch",
            Self::Remote => "remote",
        }
    }
}

/// Which rule a name broke.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// An empty name. Upstream's own sentence for this is *"Name the branch."* (`gitflow.py:185`).
    Empty,
    /// The name would be parsed by git as an option (`-x`, `--upload-pack=…`). Patch #563's rule.
    LeadingDash,
    /// A byte below `0x20`, or `0x7f` DEL.
    Control,
    /// One of the printable characters git reserves: space, `~`, `^`, `:`, `?`, `*`, `[`, `\`.
    Forbidden(char),
    /// Two consecutive dots, which revision syntax reads as a range.
    DoubleDot,
    /// The `@{` sequence, which revision syntax reads as a reflog entry.
    AtBrace,
    /// A leading `/`.
    LeadingSlash,
    /// A trailing `/`.
    TrailingSlash,
    /// Two consecutive slashes.
    DoubleSlash,
    /// A slash-separated component that starts with `.`.
    DotComponent,
    /// A slash-separated component that ends with `.lock`.
    LockComponent,
    /// A name that ends with `.`.
    TrailingDot,
    /// The exact name `HEAD`, which `--branch` refuses even though `refs/heads/HEAD` is well formed.
    Reserved,
    /// Upstream's remote-name regex did not match (`workbench.py:711`).
    NotARemote,
}

/// A rejected name, carrying everything a caller needs to show and to test.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidRefName {
    kind: RefKind,
    name: String,
    problem: Problem,
}

impl InvalidRefName {
    fn new(kind: RefKind, name: &str, problem: Problem) -> Self {
        Self {
            kind,
            name: name.to_string(),
            problem,
        }
    }

    /// The namespace the name was offered for.
    #[must_use]
    pub const fn kind(&self) -> RefKind {
        self.kind
    }

    /// The name, exactly as the caller supplied it.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Which rule it broke.
    #[must_use]
    pub const fn problem(&self) -> Problem {
        self.problem
    }

    /// The sentence the UI shows.
    ///
    /// Three of these are upstream's verbatim text; the rest are git's own measured text, which is what
    /// upstream displays for a `check-ref-format` refusal because its `run()` raises git's stderr
    /// (`workbench.py:87`).
    #[must_use]
    pub fn message(&self) -> String {
        match (self.kind, self.problem) {
            (RefKind::Branch, Problem::Empty) => "Name the branch.".to_string(),
            (RefKind::Branch, Problem::LeadingDash) => "Invalid branch name.".to_string(),
            (RefKind::Branch, _) => {
                format!("fatal: '{}' is not a valid branch name", self.name)
            }
            (RefKind::Remote, Problem::LeadingDash) => "Invalid remote name.".to_string(),
            (RefKind::Remote, _) => "Choose a valid remote name.".to_string(),
        }
    }
}

impl fmt::Display for InvalidRefName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for InvalidRefName {}

impl From<InvalidRefName> for Error {
    fn from(value: InvalidRefName) -> Self {
        Self::InvalidRefName {
            name: value.name().to_string(),
            message: value.message(),
        }
    }
}

/// Validate a **branch** name the way `git check-ref-format --branch` does.
///
/// This is the check upstream runs before `switch`, `branch`, `merge`, `worktree-add` and `branch
/// --delete` (`workbench.py:725`, `:739`) and before creating a worktree branch (`gitflow.py:196`).
///
/// # Errors
/// [`InvalidRefName`] naming the first rule broken, with [`InvalidRefName::message`] ready for the UI.
pub fn branch(name: &str) -> Result<(), InvalidRefName> {
    let fail = |problem| Err(InvalidRefName::new(RefKind::Branch, name, problem));
    if name.is_empty() {
        return fail(Problem::Empty);
    }
    // `--branch` is stricter than a plain refname in exactly two ways; see the manual quotation in the
    // module comment.
    if name.starts_with('-') {
        return fail(Problem::LeadingDash);
    }
    if name == "HEAD" {
        return fail(Problem::Reserved);
    }
    if name.starts_with('/') {
        return fail(Problem::LeadingSlash);
    }
    if name.ends_with('/') {
        return fail(Problem::TrailingSlash);
    }
    if name.contains("//") {
        return fail(Problem::DoubleSlash);
    }
    if name.contains("..") {
        return fail(Problem::DoubleDot);
    }
    if name.contains("@{") {
        return fail(Problem::AtBrace);
    }
    if name.ends_with('.') {
        return fail(Problem::TrailingDot);
    }
    for ch in name.chars() {
        // Byte rule from the manual: values below \040 and \177 DEL. A Unicode code point above 0x7f is
        // two or more UTF-8 bytes and is legal, which is why this is not `char::is_control`.
        if ch < '\u{20}' || ch == '\u{7f}' {
            return fail(Problem::Control);
        }
        if matches!(ch, ' ' | '~' | '^' | ':' | '?' | '*' | '[' | '\\') {
            return fail(Problem::Forbidden(ch));
        }
    }
    for component in name.split('/') {
        if component.starts_with('.') {
            return fail(Problem::DotComponent);
        }
        if component.ends_with(".lock") {
            return fail(Problem::LockComponent);
        }
    }
    Ok(())
}

/// Validate a **remote** name the way upstream's `remote-add`/`remote-remove` does.
///
/// Upstream pins the whole rule in one regex (`workbench.py:711`):
/// `[A-Za-z0-9][A-Za-z0-9_.-]*`. That is not git's ref grammar — see the module comment — so this
/// function deliberately does *not* call [`branch`].
///
/// # Errors
/// [`InvalidRefName`] with upstream's *"Choose a valid remote name."* (or *"Invalid remote name."* for a
/// leading dash, which is the operand guard from upstream #563).
pub fn remote(name: &str) -> Result<(), InvalidRefName> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err(InvalidRefName::new(
            RefKind::Remote,
            name,
            Problem::NotARemote,
        ));
    };
    let starts_well = first.is_ascii_alphanumeric();
    let rest_well = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if starts_well && rest_well {
        Ok(())
    } else {
        Err(InvalidRefName::new(
            RefKind::Remote,
            name,
            Problem::NotARemote,
        ))
    }
}

/// #563's guard, on its own: a name that starts with `-` is an option to git, not an operand.
///
/// Upstream applies this before `git push`/`git merge`/`gh pr view` (`gitflow.py:155`, `:159`, `:219`;
/// `workbench.py:736-737`) and passes `--` as well, because either alone is a belt rather than a proof.
/// A name that is not a valid ref never reaches here: it came out of `git branch --show-current` or
/// `git remote`, so it already exists.
///
/// # Errors
/// [`InvalidRefName`] for a leading `-`. The message is upstream's *"Invalid branch name."* or
/// *"Invalid remote name."*.
pub fn operand(kind: RefKind, name: &str) -> Result<(), InvalidRefName> {
    if name.starts_with('-') {
        Err(InvalidRefName::new(kind, name, Problem::LeadingDash))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{Git, Target};

    fn reason(name: &str) -> Problem {
        branch(name).expect_err("must be rejected").problem()
    }

    #[test]
    fn branch_names_from_upstream_and_manual_are_rejected_each_for_its_own_rule() {
        // The list from upstream #563, plus the two rules its prose omitted: a component may not start
        // with `.` and a name may not end with `.`.
        let cases: &[(&str, Problem)] = &[
            ("release..2", Problem::DoubleDot),
            ("bad space", Problem::Forbidden(' ')),
            ("x.lock", Problem::LockComponent),
            ("~t", Problem::Forbidden('~')),
            ("a@{b", Problem::AtBrace),
            ("", Problem::Empty),
            ("/lead", Problem::LeadingSlash),
            ("ctrl\u{1}x", Problem::Control),
            ("*", Problem::Forbidden('*')),
            ("a[b", Problem::Forbidden('[')),
            ("a:b", Problem::Forbidden(':')),
            ("a?b", Problem::Forbidden('?')),
            ("a^b", Problem::Forbidden('^')),
            ("a\\b", Problem::Forbidden('\\')),
            (".hidden", Problem::DotComponent),
            ("a/.b", Problem::DotComponent),
            ("a.", Problem::TrailingDot),
            ("a//b", Problem::DoubleSlash),
            ("trail/", Problem::TrailingSlash),
            ("a/b.lock", Problem::LockComponent),
            ("a.lock/b", Problem::LockComponent),
            ("HEAD", Problem::Reserved),
            ("-x", Problem::LeadingDash),
        ];
        for (name, want) in cases {
            assert_eq!(reason(name), *want, "{name:?}");
        }
    }

    #[test]
    fn valid_branch_names_still_pass_a_validator_that_rejects_all_is_useless() {
        // `feature/-x` and `a/-b` are the manual's own distinction: a dash may begin a later component
        // even though `--branch` refuses one at the front. `@`, `a]b`, `a{b`, Unicode and `%` are all
        // legal refs and were measured as exit 0 from `git check-ref-format --branch`.
        for name in [
            "feature/x",
            "a.b",
            "ok_name-1",
            "feature/-x",
            "a/-b",
            "@",
            "a]b",
            "a{b",
            "a}b",
            "a@b",
            "a%b",
            "a+b",
            "a,b",
            "a;b",
            "x.LOCK",
            "refs/heads/x",
            "HEAD/x",
            "说明/功能",
        ] {
            assert!(
                branch(name).is_ok(),
                "{name:?} is valid and must be accepted"
            );
        }
    }

    #[test]
    fn our_branch_rule_agrees_with_the_git_on_this_device() {
        // The authority is git itself. Build both sides for every name, including the valid ones, so a
        // validator that drifted stricter (or looser) cannot pass by rejecting everything.
        let git = Git::discover().expect("git is installed on this device");
        let cwd = std::env::temp_dir();
        let names = [
            "feature/x",
            "a.b",
            "ok_name-1",
            "feature/-x",
            "a/-b",
            "@",
            "a]b",
            "a{b",
            "a}b",
            "a@b",
            "a%b",
            "a+b",
            "a,b",
            "a;b",
            "x.LOCK",
            "refs/heads/x",
            "HEAD/x",
            "说明/功能",
            "release..2",
            "bad space",
            "x.lock",
            "~t",
            "a@{b",
            "/lead",
            "ctrl\u{1}x",
            "*",
            "a[b",
            "a:b",
            "a?b",
            "a^b",
            "a\\b",
            ".hidden",
            "a/.b",
            "a.",
            "a//b",
            "trail/",
            "a/b.lock",
            "a.lock/b",
            "HEAD",
            "-x",
            "--foo",
            "\u{7f}",
            "a\tb",
            "",
        ];
        for name in names {
            let accepted = git
                .cmd(Target::Folder(&cwd))
                .args(["check-ref-format", "--branch", name])
                .run()
                .is_ok();
            assert_eq!(
                branch(name).is_ok(),
                accepted,
                "our rule and `git check-ref-format --branch` disagree about {name:?}"
            );
        }
    }

    #[test]
    fn the_messages_are_upstreams_own_words() {
        // #563's sentences, verbatim.
        assert_eq!(
            branch("-x").expect_err("dash").message(),
            "Invalid branch name."
        );
        assert_eq!(
            operand(RefKind::Remote, "-x").expect_err("dash").message(),
            "Invalid remote name."
        );
        // Upstream's `branch_name()` sentence for an empty name.
        assert_eq!(branch("").expect_err("empty").message(), "Name the branch.");
        // What upstream's `run()` raises for a `check-ref-format` refusal: git's stderr, verbatim. This
        // string was measured on this device, not invented.
        assert_eq!(
            branch("bad space").expect_err("space").message(),
            "fatal: 'bad space' is not a valid branch name"
        );
        // Upstream's remote-add sentence (`workbench.py:712`).
        assert_eq!(
            remote("feature/x").expect_err("slash").message(),
            "Choose a valid remote name."
        );
    }

    #[test]
    fn the_remote_regex_is_upstreams_not_gits() {
        for name in ["origin", "up-stream", "a.b", "a_b", "1x", "x.y-z_0"] {
            assert!(remote(name).is_ok(), "{name:?}");
        }
        for name in [
            "feature/x",
            "bad space",
            "~t",
            "a@{b",
            "/lead",
            "a*b",
            "",
            ".hidden",
        ] {
            assert!(
                remote(name).is_err(),
                "{name:?} must be refused by the regex"
            );
        }
        // The regex is *looser* than git for these two, and that is upstream's behaviour: the regex
        // accepts them, then `git remote add` refuses them (measured: exit 128 for both). Our remote
        // calculator is deliberately the regex, so a call site that wants git's stricter answer calls
        // `git remote add` and shows its stderr, exactly as upstream does.
        for name in ["release..2", "x.lock"] {
            assert!(
                remote(name).is_ok(),
                "{name:?} matches upstream's regex; git refuses it later"
            );
        }
    }

    #[test]
    fn the_operand_guard_is_only_about_a_leading_dash() {
        assert!(operand(RefKind::Branch, "feature/x").is_ok());
        assert!(operand(RefKind::Remote, "origin").is_ok());
        // Empty is the caller's own precondition ("Switch to a branch…", "Choose a configured remote."),
        // not this guard's: upstream checks those first (`gitflow.py:154`, `workbench.py:735`).
        assert!(operand(RefKind::Branch, "").is_ok());
        assert_eq!(
            operand(RefKind::Branch, "--receive-pack=./evil.sh")
                .expect_err("option")
                .problem(),
            Problem::LeadingDash
        );
    }

    #[test]
    fn the_snapshot_repositorys_own_branch_passes() {
        assert!(branch(crate::store::DEFAULT_BRANCH).is_ok());
    }
}
