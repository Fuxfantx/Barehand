//! The private repository: where a turn's files are kept, and how they get there.
//!
//! Layout is upstream's (`_fh/FreeHand-main/src/freehand/snapshots.py`), with one divergence this crate
//! needs on Windows and several deliberate restrictions for v1.
//!
//! ```text
//! <session dir>\snapshots.json      the session's checkpoint list (crate::index)
//! <data root>\snapshots\<name>-<key>\  the repository shared by sessions in one folder
//!   HEAD, objects\, refs\           ordinary git; the branch name comes from init.defaultBranch
//!   objects\info\alternates         the project's object store, when it has one (`:198-210`)
//!   info\exclude                    node_modules/, the over-cap files, and nothing else of theirs
//!   workdir                         the folder this repository is about (`:189`)
//!   bh-capture\                     our git stdout/stderr capture files, deleted after each run
//! ```
//!
//! The work tree is **the user's folder**, and the repository lives under the Barehand data root
//! shared by every session in that folder. Nothing is ever
//! written to the project's own `.git`, its index or its branches (`snapshots.py:8-9`), which is also why
//! [`Store::discover_parent`] only ever runs `rev-parse`.
//!
//! # What this crate refuses to snapshot
//!
//! | rule | upstream | why it exists |
//! |---|---|---|
//! | a file over [`MAX_FILE_BYTES`] | `:31` (1 MiB) | "data, media, archives: rarely what a turn edits"; copying them cost seconds before the first model call and hundreds of megabytes per session (`:28-30`) |
//! | `node_modules/`, `.venv/`, `venv/`, `__pycache__/`, `*.pyc`, `.mypy_cache/`, `.pytest_cache/`, ``.ruff_cache/`, `.tox/`, `.DS_Store` | `:32-33` | regenerable, enormous, never what a turn changed |
//! | what the project's own ignore rules exclude | `--exclude-standard`, `:224` | "Files the project's `.gitignore` excludes are not snapshotted (and so not restored)" (`:9-10`) |
//! | a nested repository | `:191-194`, restricted here | see [`Store::nested_repos`] — v1 excludes every one of them, born or unborn |
//!
//! A skip is never silent: [`Snapshot::skipped`][crate::Snapshot::skipped] carries the path and the reason,
//! and it is persisted into `snapshots.json`, because a restore that quietly leaves a file behind reads as
//! data loss.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufWriter, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result, clip};
use crate::git::{Git, GitVersion, Output, Target, split_z};
use crate::index::{Entry, Manifest, SKIP_CAP, Skip, SnapshotId};

/// The attribute pin written into `<git-dir>/info/attributes` at init.
///
/// gitattributes(5) §DESCRIPTION: "When deciding what attributes are assigned to a path, Git consults
/// `$GIT_DIR/info/attributes` file (**which has the highest precedence**), `.gitattributes` file in the same
/// directory as the path in question, and its parent directories up to the toplevel of the work tree …
/// Finally global and system-wide files are considered (they have the lowest precedence)."
///
/// That ordering is the whole reason this file exists rather than only `-c core.autocrlf=false`: a project's
/// own `.gitattributes` outranks the config, so `* text=auto` in a repository would normalise CRLF on the
/// way into our snapshot no matter what we pass on the command line. Verified on git
/// 2.56.0.windows.4): with `.gitattributes` = `* text=auto eol=crlf` in both the repo root and the file's own
/// directory, and this file containing `* -text`, `git check-attr text -- f.txt` answers `unset` and
/// `git ls-files --eol` answers `i/crlf w/crlf attr/-text` — the CRs are still there.
///
/// Each attribute is disabled for a distinct way git can change a file's bytes underneath us:
///
/// | attribute | what it would otherwise do |
/// |---|---|
/// | `-text` | normalise line endings on add and re-add them on checkout (`text=auto`, `text`, `eol=…`) |
/// | `-working-tree-encoding` | re-encode UTF-16 files to UTF-8 on add and back on checkout, which gitattributes(5) documents as a real round-trip hazard for `*.ps1`/`*.rc` |
/// | `-ident` | expand `$Id$` into `$Id: <oid> …$` on checkout, so a restored file differs from the one the user wrote |
/// | `-filter` | run a `clean`/`smudge` **command** on add/checkout — git-lfs being the ordinary case. Both a byte mutation and a second command-execution vector beside `core.fsmonitor` |
pub const INFO_ATTRIBUTES: &str = concat!(
    "# bh-snap: a snapshot must store the folder's bytes exactly.\n",
    "# $GIT_DIR/info/attributes has the highest precedence of any attribute source, per\n",
    "# gitattributes(5), so this outranks the project's own .gitattributes.\n",
    "* -text -working-tree-encoding -ident -filter\n",
);

/// Upstream's `MAX_FILE_BYTES = 1024 * 1024` (`snapshots.py:31`), measured in bytes of *content*.
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// The branch this crate's private repository is created on.
///
/// Upstream inherits `init.defaultBranch` (`snapshots.py:184-190`); we pin it, because the branch name is
/// ours rather than the project's and a machine configured for `master` must not change the shape of a
/// session's repository. It is also the one git ref this crate creates, so [`Store::prepare`] sends it
/// through [`crate::refname::branch`] before `git init` sees it.
pub const DEFAULT_BRANCH: &str = "barehand-snap";

/// Upstream's `ALWAYS_LEFT_OUT` (`snapshots.py:32-33`), kept as gitignore patterns verbatim.
pub const ALWAYS_LEFT_OUT: &[&str] = &[
    "node_modules/",
    ".venv/",
    "venv/",
    "__pycache__/",
    "*.pyc",
    ".mypy_cache/",
    ".pytest_cache/",
    ".ruff_cache/",
    ".tox/",
    ".DS_Store",
];

/// The snapshot directory names. Every session keeps its own checkpoint list (`snapshots.json`), while
/// sessions working in the same folder share one repository under the Barehand data root.
#[derive(Clone, Debug)]
pub struct Layout {
    /// The session directory.
    pub session_dir: PathBuf,
    /// The shared repository for the session's working folder.
    pub repo_dir: PathBuf,
    /// `snapshots.json`, upstream's `self.index` (`snapshots.py:95`).
    pub index_path: PathBuf,
}

impl Layout {
    /// The layout upstream uses (`snapshots.py:92-95`): the session's own index, and the shared
    /// per-work-folder repository.
    #[must_use]
    pub fn for_session(session_dir: impl Into<PathBuf>, work_dir: &Path) -> Self {
        let session_dir = session_dir.into();
        let repo_dir = shared_repo(&session_dir, work_dir);
        Self {
            repo_dir,
            index_path: session_dir.join("snapshots.json"),
            session_dir,
        }
    }
}

/// The shared repository for the working folder: `<data root>/snapshots/<name>-<key>`, upstream's
/// `store_for` (`snapshots.py:57-65`). The name is for a human; the key keeps two folders with the
/// same name apart.
fn shared_repo(session_dir: &Path, work_dir: &Path) -> PathBuf {
    let mut name = normalize(work_dir)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "root".to_owned());
    name.make_ascii_lowercase();
    shared_root(session_dir)
        .join("snapshots")
        .join(format!("{name}-{}", work_key(work_dir)))
}

/// The Barehand data root that holds a session directory: `<root>/sessions/<id>`. A directory that
/// is not under a `sessions` folder (test and scratch layouts) keeps its shared store inside itself.
fn shared_root(session_dir: &Path) -> PathBuf {
    let absolute = normalize(session_dir);
    let Some(parent) = absolute.parent() else {
        return absolute;
    };
    if parent
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("sessions"))
    {
        parent.parent().unwrap_or(parent).to_path_buf()
    } else {
        absolute
    }
}

/// A stable, filesystem-safe key for a working folder. The manifest still records the real folder
/// and `verify` refuses a collision, so this name only has to be stable and unlikely to collide.
fn work_key(work_dir: &Path) -> String {
    let mut text = normalize(work_dir).to_string_lossy().replace('/', "\\");
    text.make_ascii_lowercase();
    let mut hash: u128 = 0x6c62272e07bb014262b821756295c58d;
    for byte in text.as_bytes() {
        hash ^= u128::from(*byte);
        hash = hash.wrapping_mul(0x0000000001000000000000000000013b);
    }
    format!("{:016x}", (hash >> 64) as u64)
}

/// What one turn's checkpoint contains and what it left out.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// The turn this was taken before.
    pub turn: u32,
    /// The commit's [`SnapshotId`], carried with the skip report so a caller cannot get an id without
    /// also getting what is missing from it.
    pub id: SnapshotId,
    /// Files left out, in the order they were found, capped at [`SKIP_CAP`].
    pub skipped: Vec<Skip>,
    /// Skips beyond the cap, counted but not listed.
    pub skipped_more: u32,
    /// Paths in the tree.
    pub files: usize,
    /// Total bytes of their content, for the panel's "8.4 MB in 312 files".
    pub bytes: u64,
}

impl Snapshot {
    /// The commit id on its own.
    #[must_use]
    pub fn id(&self) -> &SnapshotId {
        &self.id
    }

    /// Whether anything was left out.
    #[must_use]
    pub fn has_skips(&self) -> bool {
        !self.skipped.is_empty() || self.skipped_more > 0
    }
}

/// A commit's tree: every path with its object id, mode and size.
///
/// A named type rather than the `(files, bytes, map)` tuple it used to be: the public API reads better, and
/// a three-part tuple with a map in it is exactly the shape where a caller silently swaps two fields.
#[derive(Clone, Debug, Default)]
pub struct Tree {
    /// `path -> Blob`, ordered by path so a listing is stable between runs.
    pub files: BTreeMap<String, Blob>,
    /// Total bytes of the regular files in it.
    pub bytes: u64,
}

impl Tree {
    /// How many entries it holds, including any gitlink.
    #[must_use]
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Whether the commit holds nothing at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// One path's entry.
    #[must_use]
    pub fn get(&self, path: &str) -> Option<&Blob> {
        self.files.get(path)
    }

    /// Whether a path is in the snapshot at all.
    #[must_use]
    pub fn contains(&self, path: &str) -> bool {
        self.files.contains_key(path)
    }
}

/// A commit and the tree object it points at, kept so a folder that has not moved since the last
/// checkpoint can answer with that commit instead of minting an identical one.
#[derive(Clone, Debug)]
struct Commit {
    /// The commit itself.
    id: SnapshotId,
    /// Its root tree object, as `git log -1 --format=%T` prints it.
    root: String,
}

/// A file in a snapshot tree: its mode, object id and size, all three from one `ls-tree`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blob {
    /// `100644`, `100755`, `120000`, `160000`.
    pub mode: String,
    /// The object id.
    pub oid: SnapshotId,
    /// Content length in bytes, from `ls-tree -l`.
    pub size: u64,
}

impl Blob {
    /// Whether this is a regular file whose bytes can be compared and merged. A symlink (`120000`) or a
    /// gitlink (`160000`) is not: upstream's `_text` (`snapshots.py:371-375`) refuses those too.
    #[must_use]
    pub fn is_file(&self) -> bool {
        self.mode == "100644" || self.mode == "100755"
    }
}

/// What the repository looked like when it was checked.
#[derive(Clone, Debug)]
pub struct Status {
    /// Whether `HEAD` exists, i.e. whether at least one commit was ever made.
    pub initialized: bool,
    /// The git this repository was checked with.
    pub git: GitVersion,
    /// The folder recorded at init time (upstream's `workdir` file, `snapshots.py:189`).
    pub workdir_marker: Option<String>,
    /// Whether `objects/info/alternates` exists and still points at a real object store.
    pub alternates: Vec<String>,
    /// Whether the project's object store was borrowed at all.
    pub borrowing: bool,
}

/// The per-turn snapshot store.
pub struct Store {
    git: Git,
    layout: Layout,
    work_dir: PathBuf,
    manifest: Manifest,
    /// `core.ignorecase`, probed once per store: on a folder whose names fold case, git must compare
    /// names the way the folder does, or a case-only rename reads as a new file beside the old one and a
    /// restore deletes the only copy (upstream's comment at `snapshots.py:149-155`).
    ignore_case: Option<bool>,
    /// The folder that probe was made for.
    probed_folder: Option<PathBuf>,
}

impl Store {
    /// A store for one session's folder. Does no I/O: nothing exists until [`Store::prepare`].
    ///
    /// The explicit layout is how a test points the repository at a temporary
    /// directory, and how the shared per-work-folder store is wired.
    #[must_use]
    pub fn with_layout(layout: Layout, work_dir: impl Into<PathBuf>, git: Git) -> Self {
        Self {
            git,
            layout,
            work_dir: work_dir.into(),
            manifest: Manifest::default(),
            ignore_case: None,
            probed_folder: None,
        }
    }

    /// The private repository directory.
    #[must_use]
    pub fn repo_dir(&self) -> &Path {
        &self.layout.repo_dir
    }

    /// The folder being snapshotted.
    #[must_use]
    pub fn work_dir(&self) -> &Path {
        &self.work_dir
    }

    /// Where `snapshots.json` lives.
    #[must_use]
    pub fn index_path(&self) -> &Path {
        &self.layout.index_path
    }

    /// The checkpoint list, as loaded or as written by the last [`Store::commit_workdir`].
    #[must_use]
    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    /// Mutable access, for a caller that wants to annotate an entry (the `owner` field, say).
    pub fn manifest_mut(&mut self) -> &mut Manifest {
        &mut self.manifest
    }

    /// The runner, for [`crate::patch`] and [`crate::restore`].
    #[must_use]
    pub fn git(&self) -> &Git {
        &self.git
    }

    /// This store's git target: `--git-dir` at our repository, `--work-tree` at the folder.
    #[must_use]
    pub fn target(&self) -> Target<'_> {
        Target::Store {
            git_dir: &self.layout.repo_dir,
            work_dir: &self.work_dir,
        }
    }

    /// Read `snapshots.json`. A missing file is the first turn.
    ///
    /// # Errors
    /// As [`Manifest::load`].
    pub fn load(&mut self) -> Result<()> {
        self.manifest = Manifest::load(&self.layout.index_path)?;
        if self.manifest.is_newer_than_us() {
            log::warn!(
                "{} was written by a newer Barehand (schema {}); reading what we understand",
                self.layout.index_path.display(),
                self.manifest.version
            );
        }
        Ok(())
    }

    /// Write `snapshots.json` atomically.
    ///
    /// # Errors
    /// As [`Manifest::save`].
    pub fn save(&self) -> Result<()> {
        self.manifest.save(&self.layout.index_path)
    }

    /// Create the repository if it is not there, borrow the project's objects, and load the index.
    /// Idempotent, so a turn can call it every time.
    ///
    /// # Errors
    /// Any runner or filesystem failure. Never a panic, and never a partial repository that later looks
    /// like a valid one: [`Store::verify`] runs after init and reports what is wrong.
    pub fn prepare(&mut self) -> Result<()> {
        if !self.work_dir.is_dir() {
            return Err(Error::WorkdirMissing {
                path: self.work_dir.display().to_string(),
            });
        }
        std::fs::create_dir_all(&self.layout.repo_dir)
            .map_err(|e| Error::io(format!("create {}", self.layout.repo_dir.display()), &e))?;
        let fresh = !self.layout.repo_dir.join("HEAD").try_exists().unwrap_or(false);
        if fresh {
            // The only ref name this crate hands git. It is a constant, so this cannot fail today; it is
            // here so a later edit to the constant is a typed error at init rather than a repository git
            // refuses to create (`refname.rs` is the same calculator the Git panel will use).
            crate::refname::branch(DEFAULT_BRANCH).map_err(Error::from)?;
            // Upstream's init (`snapshots.py:184-190`): `-q`, then `info/exclude`, then the `workdir`
            // marker, then the object borrow. `init.defaultBranch` is pinned because the folder may have
            // no HEAD *branch* to inherit from and we must not create `master` on a machine configured
            // for something else: the branch name is ours, not the project's.
            // `-c` is a *global* option, so it goes through [`Cmd::config`] rather than after `init`.
            self.cmd(["init", "-q"])
                .config("init.defaultBranch", DEFAULT_BRANCH)
                .run()?;
            self.write_exclude()?;
            std::fs::write(
                self.layout.repo_dir.join("workdir"),
                format!("{}\n", self.work_dir.display()),
            )
            .map_err(|e| Error::io("write the workdir marker", &e))?;
            let _ = self.borrow_objects();
        }
        // Repositories created by older builds need the same byte-fidelity invariants.
        self.write_attributes()?;
        self.set_ignore_case();
        self.load()?;
        if self.manifest.workdir.is_none() {
            self.manifest.workdir = Some(self.work_dir.to_string_lossy().into_owned());
        }
        // The folder is still the one the repository belongs to, and `preflight` has proved the installed
        // git answers the way this crate parses: re-proving that on every turn cost five git launches per
        // turn forever. `verify` is the one folder check.
        self.verify().map(|_| ())
    }

    /// Preflight, before any other work: the folder must exist and `git` must be installed and new
    /// enough. This is the only place the feature probe runs.
    ///
    /// # Errors
    /// [`Error::WorkdirMissing`], [`Error::GitMissing`], [`Error::GitTooOld`] and runner failures.
    pub fn preflight(&self) -> Result<()> {
        if !self.work_dir.is_dir() {
            return Err(Error::WorkdirMissing {
                path: self.work_dir.display().to_string(),
            });
        }
        self.git.ensure_usable()
    }

    /// Check the pieces the rest of the crate assumes: `HEAD`, the marker, and that the work tree still
    /// matches the folder recorded at init time. The installed git itself is only probed once per process
    /// (see [`Store::preflight`]), so this is cheap enough to run on every read.
    ///
    /// # Errors
    /// [`Error::Repo`] when `HEAD` is missing or the folder moved, plus runner failures.
    pub fn verify(&self) -> Result<Status> {
        let head = self.layout.repo_dir.join("HEAD");
        let initialized = head.try_exists().unwrap_or(false);
        if !initialized {
            return Err(Error::Repo {
                path: self.layout.repo_dir.display().to_string(),
                detail: "no HEAD: the repository was never initialised".to_string(),
            });
        }
        self.git.ensure_usable()?;
        // Two records of which folder this repository belongs to: the marker `init` wrote, and the
        // manifest every session in it shares. Restoring against the wrong folder would delete files the
        // user never let us touch, so both must agree.
        let marker = std::fs::read_to_string(self.layout.repo_dir.join("workdir")).ok();
        let marker = marker.map(|s| s.trim_end_matches(['\r', '\n']).to_string());
        let recorded = marker.as_deref().or(self.manifest.workdir.as_deref());
        if let Some(recorded) = recorded
            && !same_folder(recorded, &self.work_dir)
        {
            return Err(Error::Repo {
                path: self.layout.repo_dir.display().to_string(),
                detail: format!(
                    "it snapshots {recorded:?}, not the folder it was handed ({})",
                    self.work_dir.display()
                ),
            });
        }
        let alternates = read_alternates(&self.layout.repo_dir);
        Ok(Status {
            initialized,
            git: self.git.version(),
            workdir_marker: marker,
            borrowing: !alternates.is_empty(),
            alternates,
        })
    }

    /// The pinned invocation for this repository. Accepts any argv-shaped iterable, because a caller that
    /// builds a pathspec list holds `String`s and a caller with fixed flags holds `&str`s.
    #[must_use]
    pub fn cmd<I, S>(&self, args: I) -> crate::git::Cmd<'_>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let mut cmd = self.git.cmd(self.target());
        if self.ignore_case.unwrap_or(false) {
            // A global option, so it goes through `config` and not after the subcommand. Given on every
            // call, so a repository created before this setting existed is covered too — upstream's
            // reasoning at `snapshots.py:151-152`.
            cmd = cmd.config("core.ignorecase", "true");
        }
        cmd.args(args)
    }

    /// Probe the work folder the way upstream does (`snapshots.py:68-88`): if an entry's name with its
    /// case swapped is the same file, this folder folds case, and git has to be told to fold it as well.
    ///
    /// `git init` already guesses this for *its own* directory, which is our repository — and on a
    /// Windows drive both are usually the same volume, so this is the belt for the case where they are not
    /// (a repository on one drive, a work tree on another).
    ///
    /// The fold is a property of the volume the folder is on, so one probe lasts until the folder itself
    /// changes; two `canonicalize` calls per turn is not something a checkpoint needs.
    fn set_ignore_case(&mut self) {
        if self.probed_folder.as_deref() != Some(self.work_dir.as_path()) {
            self.probed_folder = Some(self.work_dir.clone());
            self.ignore_case = Some(folds_case(&self.work_dir));
        }
    }

    /// The project's own object store, if the folder is inside a git repository.
    ///
    /// Read-only by construction: `rev-parse --git-common-dir` prints a path and touches nothing. Returns
    /// `None` when the folder is not a repository, which is an ordinary answer, not a failure — a bare
    /// folder still gets a working snapshot store, just without shared objects.
    ///
    /// # Errors
    /// A runner error other than "not a repository"; a failure here is reported by the caller as a
    /// degraded (still correct) store, never as a lost snapshot.
    pub fn discover_parent(&self) -> Result<Option<PathBuf>> {
        let out = self
            .git
            .cmd(Target::Folder(&self.work_dir))
            .args(["rev-parse", "--git-common-dir"])
            .allow([128])
            .run();
        match out {
            // `fatal: not a git repository` is exit 128 on this box; without a parent repo we simply do
            // not borrow anything.
            Ok(o) if !o.success() || o.stdout.iter().all(|b| !b.is_ascii_alphanumeric()) => Ok(None),
            Ok(o) => {
                let text = o.text();
                let raw = text.trim();
                if raw.is_empty() {
                    return Ok(None);
                }
                let common = if Path::new(raw).is_absolute() {
                    PathBuf::from(raw)
                } else {
                    // Relative to the folder, which is how `rev-parse` answers `.git` (`snapshots.py:207`).
                    self.work_dir.join(raw)
                };
                Ok(Some(normalize(&common)))
            }
            // Any runner error here means "we could not ask", and not borrowing is the safe answer: the
            // snapshot is still correct, it just stores its own copy of objects the project also has.
            Err(_) => Ok(None),
        }
    }

    /// Point our object store at the project's, so files the project already committed are not copied.
    ///
    /// Only done when the parent actually has an `objects` directory and it is not our own
    /// (`snapshots.py:207-210`); the file is `objects/info/alternates`, one path per line, and it is
    /// rewritten whole rather than appended to, so a moved folder does not leave a dead line behind.
    ///
    /// Returns the path that was written, or `None` when there was nothing to borrow.
    ///
    /// # Errors
    /// Filesystem failures only.
    pub fn borrow_objects(&mut self) -> Result<Option<PathBuf>> {
        let Some(common) = self.discover_parent()? else {
            return Ok(None);
        };
        let objects = common.join("objects");
        if !objects.is_dir() {
            return Ok(None);
        }
        let ours = normalize(&self.layout.repo_dir.join("objects"));
        let theirs = normalize(&objects);
        if ours == theirs {
            return Ok(None);
        }
        let info = self.layout.repo_dir.join("objects").join("info");
        std::fs::create_dir_all(&info).map_err(|e| Error::io("create objects/info", &e))?;
        // Forward slashes: git reads either, and a backslash in that file is an escape character.
        let text = format!("{}\n", theirs.display().to_string().replace('\\', "/"));
        std::fs::write(info.join("alternates"), text.clone())
            .map_err(|e| Error::io("write objects/info/alternates", &e))?;
        log::debug!("bh-snap: borrowing objects from {}", theirs.display());
        Ok(Some(theirs))
    }

    /// `info/exclude`: upstream's static list, plus every file we left out for size (`snapshots.py:234`).
    /// Writing it whole (rather than appending, as upstream does) keeps a repeated `prepare` from growing
    /// it forever; the over-cap list is regenerated from the folder each turn anyway.
    fn write_exclude(&self) -> Result<()> {
        let info = self.layout.repo_dir.join("info");
        std::fs::create_dir_all(&info).map_err(|e| Error::io("create info", &e))?;
        let mut text = String::new();
        text.push_str("# bh-snap: never snapshot these.\n");
        for p in ALWAYS_LEFT_OUT {
            text.push_str(p);
            text.push('\n');
        }
        std::fs::write(info.join("exclude"), text).map_err(|e| Error::io("write info/exclude", &e))
    }

    /// `info/attributes`: the byte-fidelity pin explained on [`INFO_ATTRIBUTES`]. Written every `prepare`,
    /// because `init` only happens once and this crate's rules have to hold for a repository that was
    /// created by an older build of itself.
    fn write_attributes(&self) -> Result<()> {
        let info = self.layout.repo_dir.join("info");
        std::fs::create_dir_all(&info).map_err(|e| Error::io("create info", &e))?;
        let path = info.join("attributes");
        if std::fs::read(&path).is_ok_and(|bytes| bytes == INFO_ATTRIBUTES.as_bytes()) {
            return Ok(());
        }
        std::fs::write(path, INFO_ATTRIBUTES).map_err(|e| Error::io("write info/attributes", &e))
    }

    /// The files git considers untracked right now, as upstream reads them (`snapshots.py:224`):
    /// `--others --exclude-standard`, NUL-separated so a name with a newline still survives.
    ///
    /// A name ending in `/` is a **nested repository** (measured on this box: a folder containing its own
    /// `.git` is listed as `child/`, not as the files inside it).
    ///
    /// # Errors
    /// Runner failures.
    pub fn untracked(&self) -> Result<Vec<String>> {
        let out = self.cmd(["ls-files", "--others", "--exclude-standard", "-z"]).run()?;
        out.require_complete(self.repo_dir())?;
        Ok(split_z(&out.stdout))
    }

    /// The nested repositories in the folder. v1 excludes all of them from a snapshot, born or unborn:
    /// upstream stores a born one as a *gitlink* (`snapshots.py:191-196`), which records a commit id and
    /// no files, and then must refuse to restore over it (`snapshots.py:522-533`). Skipping them outright
    /// gives the same safety for free and leaves `git` itself in charge of those folders.
    #[must_use]
    pub fn nested_repos(untracked: &[String]) -> Vec<String> {
        untracked
            .iter()
            .filter(|p| p.ends_with('/'))
            .map(|p| p.trim_end_matches('/').to_string())
            .collect()
    }

    /// Everything the folder holds right now, as one commit, with the pathspecs that keep the named
    /// paths out of it. This is the one write sequence every checkpoint uses: `add -A` (which refreshes
    /// the index in a single pass), then a commit allowed to be empty — a turn that changed nothing
    /// must still have a boundary to merge against (`snapshots.py:194-195`).
    ///
    /// A commit whose recorded tree is the one the folder now holds is returned rather than minted again:
    /// an idle session must not grow a commit per turn that says nothing. The commit is reused only when it
    /// is what HEAD already is, so the history never refers to the same commit twice.
    ///
    /// `--no-status` keeps the commit from printing `status` for a folder of thousands of files, and
    /// `--quiet` keeps it from printing the new commit's summary; the id is read with `rev-parse` anyway.
    fn record_folder(&self, excluded: &[String], message: &str, known: &mut Option<Commit>) -> Result<SnapshotId> {
        let mut args: Vec<String> = vec!["add".into(), "-A".into(), "--".into(), ".".into()];
        args.extend(excluded.iter().cloned());
        self.cmd(&args).run()?;
        // The commit on record is handed back when it still names this tree and is still HEAD, so a turn
        // that changed nothing never mints a second commit saying exactly what the first one said.
        let root = self.root_tree()?;
        if let Some(before) = known
            && before.root == root
            && before.id == self.head()?
        {
            return Ok(before.id.clone());
        }
        self.cmd([
            "commit",
            "--quiet",
            "--no-status",
            "--allow-empty",
            "--no-verify",
            "-m",
            message,
        ])
        .identity()
        .run()?;
        let id = self.head()?;
        *known = Some(Commit {
            id: id.clone(),
            root,
        });
        Ok(id)
    }

    /// The commit at `HEAD`, in the form the caller gets back from [`Store::commit_workdir`]. A
    /// repository that never committed answers with no `HEAD`, which is the first turn.
    ///
    /// # Errors
    /// As [`Store::commit_workdir`], plus [`Error::Repo`] when there is no commit yet.
    pub fn snapshot_at_head(&mut self, turn: u32) -> Result<Snapshot> {
        self.preflight()?;
        let id = self.head()?;
        let tree = self.tree(&id)?;
        Ok(Snapshot {
            turn,
            id,
            skipped: Vec::new(),
            skipped_more: 0,
            files: tree.len(),
            bytes: tree.bytes,
        })
    }

    /// The tree object `HEAD` points at, or the empty tree's object id when there is no commit yet.
    ///
    /// A repository with no commit has exactly one tree: the empty one, whose object id is fixed by the
    /// hash algorithm. Naming it costs nothing, so an unbalanced repository (one git has no index for) is
    /// not reported as a git failure.
    fn root_tree(&self) -> Result<String> {
        let out = self
            .cmd(["log", "-1", "--format=%T", "HEAD"])
            .allow([128])
            .run()?;
        if !out.success() {
            return Ok(EMPTY_TREE_SHA1.to_owned());
        }
        Ok(out.text().trim().to_owned())
    }

    /// Commit the folder as it is, before a turn, returning the commit id with the skip report attached
    /// so no caller can ignore it.
    ///
    /// # Errors
    /// [`Error::Repo`] if the store was never prepared, [`Error::PathOutside`] if git reports a name that
    /// is not inside the folder, plus runner and filesystem failures.
    pub fn commit_workdir(&mut self, turn: u32, label: &str) -> Result<Snapshot> {
        self.preflight()?;
        let untracked = self.untracked()?;
        let left_out = self.left_out_over_cap_from(&untracked)?;
        let nested = Self::nested_repos(&untracked);
        // Only nested repositories are excluded from `add -A`. An over-cap path is excluded from the
        // *snapshot* by `info/exclude`, and git refuses to add a tracked path that its ignore rules name
        // (and, while that path is untracked and newly ignored, wants `-f`): passing it as a pathspec
        // exclusion would cover neither case and would break checkpoints that work today.
        let excluded = exclude_pathspecs(&nested);
        let msg = format!("turn {turn} before: {}", clip_label(label));
        let mut known = None;
        let id = self.record_folder(&excluded, &msg, &mut known)?;

        let mut skipped: Vec<Skip> = left_out
            .into_iter()
            .map(|(path, bytes)| Skip {
                path,
                reason: "too-large".to_string(),
                bytes: Some(bytes),
            })
            .collect();
        // A file left out once stays out for the session (upstream's `snapshots.py:29-30`: "A file once left
        // out stays out for the session, so undo never mistakes it for a new file"), and once it is in
        // `info/exclude` git stops listing it as untracked — so a later turn would otherwise report *no*
        // skip and the panel would stop being able to explain the gap. Carry the previous entry's list
        // forward while the file is still on disk and still over the cap.
        if let Some(prior) = self.manifest.entries.last() {
            for s in &prior.skipped {
                if skipped.iter().any(|k| k.path == s.path) {
                    continue;
                }
                let full = self.work_dir.join(&s.path);
                let still_there = match s.reason.as_str() {
                    "too-large" => std::fs::symlink_metadata(&full).is_ok_and(|m| m.len() > MAX_FILE_BYTES),
                    "nested-repo" => full.join(".git").symlink_metadata().is_ok(),
                    // A reason this build does not know about is not carried: better an incomplete list
                    // than one that repeats a claim nothing re-checked.
                    _ => false,
                };
                if still_there {
                    skipped.push(s.clone());
                }
            }
        }
        for n in nested {
            skipped.push(Skip {
                path: n,
                reason: "nested-repo".to_string(),
                bytes: None,
            });
        }
        let tree = self.tree(&id)?;
        // A name git printed that is not inside the folder means the repository is not ours to restore
        // against; refuse loudly rather than keep an id we cannot honour.
        for p in tree.files.keys() {
            if !safe_rel(p) {
                return Err(Error::PathOutside { path: p.to_string() });
            }
        }
        let skipped_more = skipped.len().saturating_sub(SKIP_CAP) as u32;
        skipped.truncate(SKIP_CAP);

        let at = now_unix();
        self.manifest.record(Entry {
            turn,
            commit: id.clone(),
            end: None,
            label: clip_label(label),
            at,
            end_at: None,
            owner: Some(owner_of(&self.layout.session_dir)),
            skipped: skipped.clone(),
            skipped_more: (skipped_more > 0).then_some(skipped_more),
            extra: serde_json::Map::new(),
        });
        self.save()?;
        Ok(Snapshot {
            turn,
            id,
            skipped,
            skipped_more,
            files: tree.len(),
            bytes: tree.bytes,
        })
    }

    /// Commit the folder again at the end of a turn, so a later rewind can tell the turn's own edits from
    /// someone else's. Upstream calls this `finish` (`snapshots.py:287-294`).
    ///
    /// # Errors
    /// As [`Store::commit_workdir`], plus [`Error::NoSnapshot`] when the turn was never armed.
    pub fn finish_turn(&mut self, turn: u32) -> Result<Option<SnapshotId>> {
        if self.manifest.entry(turn).is_none() {
            return Ok(None);
        }
        // Files that crossed the cap *during* the turn are left out here, and since `add -A` runs after
        // this they never enter the end tree either — which is what keeps a later diff from reading the
        // turn as having deleted a file it never touched.
        let untracked = self.untracked()?;
        let _over_cap = self.left_out_over_cap_from(&untracked)?;
        let excluded = exclude_pathspecs(&Self::nested_repos(&untracked));
        let msg = format!("turn {turn} after");
        let mut known = None;
        let id = self.record_folder(&excluded, &msg, &mut known)?;
        self.manifest.finish(turn, id.clone(), now_unix());
        self.save()?;
        Ok(Some(id))
    }

    /// Close a turn that ran no tool: the folder's boundary is the commit already taken at its
    /// start, so later edits are never attributed to this turn and no second Git write is needed.
    ///
    /// # Errors
    /// Manifest save failures.
    pub fn finish_turn_unchanged(&mut self, turn: u32) -> Result<Option<SnapshotId>> {
        let Some(commit) = self.manifest.entry(turn).map(|entry| entry.commit.clone()) else {
            return Ok(None);
        };
        // The boundary is the start commit itself, which the turn already recorded: nothing else in the
        // repository moves for it.
        self.manifest.finish(turn, commit.clone(), now_unix());
        self.save()?;
        Ok(Some(commit))
    }

    /// Commit the folder *as it is right now*, for a diff against the working tree. Upstream does the same
    /// for `changes_since` and `diff` (`snapshots.py:396`, `:407`).
    ///
    /// When `known` names the commit a caller already wants to compare against and the folder has not
    /// moved since the last checkpoint, that commit comes back without an add or a commit.
    ///
    /// # Errors
    /// As [`Store::commit_workdir`].
    pub fn commit_now(&mut self, why: &str, known: Option<&SnapshotId>) -> Result<SnapshotId> {
        self.preflight()?;
        let known = match known {
            Some(id) => Some(self.commit_at(id)?),
            None => None,
        };
        if let Some(commit) = &known
            && commit.id == self.head()?
            && self.cmd(["update-index", "--refresh"]).allow([1]).run()?.success()
        {
            return Ok(commit.id.clone());
        }
        let untracked = self.untracked()?;
        let _over_cap = self.left_out_over_cap_from(&untracked)?;
        let excluded = exclude_pathspecs(&Self::nested_repos(&untracked));
        let msg = format!("now: {why}");
        let mut current = None;
        self.record_folder(&excluded, &msg, &mut current)
    }

    /// The commit `id` itself with the root tree it points at.
    fn commit_at(&self, id: &SnapshotId) -> Result<Commit> {
        let out = self.cmd(["log", "-1", "--format=%T", id.as_str()]).run()?;
        Ok(Commit {
            id: id.clone(),
            root: out.text().trim().to_owned(),
        })
    }

    /// `rev-parse HEAD`.
    ///
    /// # Errors
    /// Runner failures; an unborn branch answers as [`Error::Repo`].
    pub fn head(&self) -> Result<SnapshotId> {
        let out = self.cmd(["rev-parse", "HEAD"]).run().map_err(|e| match e {
            Error::Git { stderr, .. } if stderr.contains("ambiguous argument") => Error::Repo {
                path: self.layout.repo_dir.display().to_string(),
                detail: "no commit yet".to_string(),
            },
            other => other,
        })?;
        let text = out.text();
        SnapshotId::parse(text.trim()).ok_or_else(|| Error::Repo {
            path: self.layout.repo_dir.display().to_string(),
            detail: format!("HEAD is not an object id: {:?}", clip(&text, 40)),
        })
    }

    /// The tree of a commit: `path -> Blob`, plus totals. One `ls-tree -r -l -z --full-tree`
    /// (`snapshots.py:356`), so sizes come free and a huge blob is never read back to find out.
    ///
    /// # Errors
    /// Runner failures, and [`Error::Repo`] when a record is not in the shape `ls-tree` prints.
    pub fn tree(&self, commit: &SnapshotId) -> Result<Tree> {
        self.tree_at(commit, &[])
    }

    /// A single-file action only needs the selected entries, not three copies
    /// of the whole repository tree. Paths here are validated repo-relative names.
    pub(crate) fn tree_at(&self, commit: &SnapshotId, paths: &[String]) -> Result<Tree> {
        let mut args = vec!["ls-tree", "-r", "-l", "-z", "--full-tree", commit.as_str(), "--"];
        args.extend(paths.iter().map(String::as_str));
        let out = self.cmd(args).run()?;
        out.require_complete(self.repo_dir())?;
        let mut files = BTreeMap::new();
        let mut bytes = 0u64;
        for raw in out.stdout.split(|byte| *byte == 0).filter(|raw| !raw.is_empty()) {
            let record = String::from_utf8_lossy(raw);
            // `100644 blob <oid> <size>\t<path>`; the tab is the only reliable split point because a
            // path may contain a space.
            let Some((meta, path)) = record.split_once('\t') else {
                return Err(Error::Repo {
                    path: self.layout.repo_dir.display().to_string(),
                    detail: format!("unexpected ls-tree record {:?}", clip(&record, 60)),
                });
            };
            let mut fields = meta.split_whitespace();
            let mode = fields.next().unwrap_or_default().to_string();
            let kind = fields.next().unwrap_or_default();
            let oid_text = fields.next().unwrap_or_default();
            let size = fields.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            // A tree entry cannot appear with `-r`; a commit entry means a submodule we did not exclude.
            // It stays in the map so a caller can see it, and is never merged (`Blob::is_file` is false).
            if kind != "blob" && kind != "commit" {
                continue;
            }
            let Some(oid) = SnapshotId::parse(oid_text) else {
                return Err(Error::Repo {
                    path: self.layout.repo_dir.display().to_string(),
                    detail: format!("ls-tree gave a bad object id for {path:?}"),
                });
            };
            if kind == "blob" {
                bytes = bytes.saturating_add(size);
            }
            files.insert(path.to_string(), Blob { mode, oid, size });
        }
        Ok(Tree { files, bytes })
    }

    /// A blob's bytes. Refuses to read anything over [`MAX_FILE_BYTES`] into memory: `ls-tree -l` already
    /// told us the size, so the cap is checked before the read rather than after.
    ///
    /// A tracked file can legitimately be bigger than the cap — the cap decides what is *newly* added, and
    /// upstream keeps a file once it is in (`snapshots.py:29-30`) — so an oversized blob is not an error,
    /// just unreadable here: the caller treats it like upstream's `_text` returning `None`
    /// (`snapshots.py:371-375`), which means "binary to me, do not merge it".
    ///
    /// # Errors
    /// Runner failures.
    pub fn blob(&self, oid: &SnapshotId) -> Result<Option<Vec<u8>>> {
        let out = self
            .cmd(["cat-file", "blob", oid.as_str()])
            .stdout_limit(MAX_FILE_BYTES)
            .run()?;
        if out.over_limit {
            return Ok(None);
        }
        Ok(Some(out.stdout))
    }

    /// The paths over [`MAX_FILE_BYTES`] among the currently untracked files, added to `info/exclude`
    /// so they stay out for the rest of the session (upstream's `_leave_out_large`, `snapshots.py:220-237`).
    ///
    /// Returns `(path, bytes)` for each one it newly left out.
    ///
    /// # Errors
    /// Runner and filesystem failures.
    pub fn left_out_over_cap(&mut self) -> Result<Vec<(String, u64)>> {
        let untracked = self.untracked()?;
        self.left_out_over_cap_from(&untracked)
    }

    fn left_out_over_cap_from(&self, untracked: &[String]) -> Result<Vec<(String, u64)>> {
        let mut big: Vec<(String, u64)> = Vec::new();
        for path in untracked {
            if path.ends_with('/') {
                continue; // nested repository, handled by the pathspec
            }
            let full = self.work_dir.join(path);
            // `symlink_metadata`, so a link's own length decides and we never follow it outside.
            let Ok(meta) = std::fs::symlink_metadata(&full) else {
                continue; // vanished between the listing and the stat: it is not in the snapshot
            };
            if meta.len() > MAX_FILE_BYTES {
                big.push((path.clone(), meta.len()));
            }
        }
        if !big.is_empty() {
            self.append_exclude(&big)?;
        }
        Ok(big)
    }

    /// Append the over-cap files to `info/exclude`, one literal path per line. Upstream prefixes `/` and
    /// escapes glob metacharacters (`_literal`, `snapshots.py:607-610`) so a file named `a[b].dat`
    /// excludes itself and nothing else.
    fn append_exclude(&self, paths: &[(String, u64)]) -> Result<()> {
        let file = self.layout.repo_dir.join("info").join("exclude");
        let append = || -> std::io::Result<()> {
            let mut file = std::fs::OpenOptions::new()
                .read(true)
                .append(true)
                .create(true)
                .open(&file)?;
            let needs_newline = if file.metadata()?.len() > 0 {
                file.seek(SeekFrom::End(-1))?;
                let mut last = [0];
                file.read_exact(&mut last)?;
                last[0] != b'\n'
            } else {
                false
            };
            let mut writer = BufWriter::new(file);
            if needs_newline {
                writer.write_all(b"\n")?;
            }
            for (path, _) in paths {
                writeln!(writer, "/{}", gitignore_literal(path))?;
            }
            writer.flush()
        };
        append().map_err(|e| Error::io("append info/exclude", &e))
    }

    /// Which files exist in the folder but are not in a snapshot, and which are in the snapshot but gone
    /// from the folder. The `Blocked` guard for a restore: a path we refused to read must never be
    /// mistaken for a deletion.
    #[must_use]
    pub fn left_out_paths(&self, turn: u32) -> BTreeSet<String> {
        self.manifest
            .entry(turn)
            .map(|e| e.skipped.iter().map(|s| s.path.clone()).collect())
            .unwrap_or_default()
    }
}

/// A raw git run's text, for callers that only have an [`Output`] at hand.
#[must_use]
pub fn out_text(out: &Output) -> String {
    out.text()
}

/// Escape a path so a gitignore pattern matches exactly it. Upstream's rule, verbatim
/// (`snapshots.py:607-610`): backslash-escape every `*?[]\!#`, then turn a trailing space into `\ `,
/// because a pattern's trailing space is otherwise stripped.
fn gitignore_literal(path: &str) -> String {
    const SPECIAL: &[char] = &['*', '?', '[', ']', '\\', '!', '#'];
    let mut out = String::with_capacity(path.len() + 4);
    for ch in path.chars() {
        if SPECIAL.contains(&ch) {
            out.push('\\');
        }
        out.push(ch);
    }
    if path.ends_with(' ') {
        out.pop();
        out.push_str("\\ ");
    }
    out
}

/// The last path component of the session directory, upstream's `owner` (`snapshots.py:283`).
fn owner_of(session_dir: &Path) -> String {
    session_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Truncate a label the way upstream does (`label[:200]`, `snapshots.py:265`).
fn clip_label(label: &str) -> String {
    label.chars().take(200).collect()
}

/// Whether a repo-relative path is safe to write: no traversal, no absolute, no drive.
pub(crate) fn safe_rel(path: &str) -> bool {
    let p = path.replace('\\', "/");
    if p.is_empty() || p.starts_with('/') || p.contains(':') {
        return false;
    }
    !p.split('/').any(|c| c == "..")
}

/// The empty tree's object id in a SHA-1 repository (what git prints for `git hash-object -t tree</dev/null`).
/// A repository with no commits has nothing else.
const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// The Windows verbatim prefix, spelled as Rust source.
const VERBATIM: &str = "\\\\?\\";

/// The older spelling Windows uses when it prints a local NT path: `NT AUTHORITY\\?`.
const NT_VERBATIM: &str = "NT AUTHORITY\\?\\";

/// Whether a recorded folder and the one we were handed name the same place.
///
/// Both are reduced to their plain absolute spelling first (see [`normalize`]), then compared without
/// regard to ASCII case: a folder that folds case (`folds_case` below) must not read as a move because
/// the two spellings differ in letter case.
fn same_folder(recorded: &str, now: &Path) -> bool {
    let a = normalize(Path::new(recorded));
    let b = normalize(now);
    a == b || a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
}

/// Strip trailing separators, drop a `\\?\` verbatim prefix, and resolve what the OS will resolve for us.
fn normalize(path: &Path) -> PathBuf {
    // A verbatim path is `\\?\C:\folder` or `\\?\UNC\server\share`; without the prefix the drive
    // letter or the UNC server leads exactly as an ordinary path spells it.
    let text = path.to_string_lossy();
    // Windows prints a local NT path as `NT AUTHORITY\?\C:\folder` (a legacy verbatim spelling),
    // and a verbatim UNC path as `\\?\UNC\server\share`; an ordinary UNC path is `\\server\share`
    // and keeps its two leading separators.
    let plain = match text.strip_prefix(VERBATIM) {
        Some(rest) => rest.strip_prefix("UNC\\").map_or(rest, |_| &text[..2]),
        None => match text.strip_prefix(NT_VERBATIM) {
            Some(rest) => rest,
            None => &text,
        },
    };
    let trimmed = plain.trim_end_matches(['/', '\\']);
    let p = Path::new(if trimmed.is_empty() { plain } else { trimmed });
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

/// The pathspecs that keep the named folders out of `add -A`: upstream's magic (`snapshots.py:194`),
/// literal so a folder named `a*b` is that folder and not a glob.
fn exclude_pathspecs(nested: &[String]) -> Vec<String> {
    nested.iter().map(|n| format!(":(exclude,literal){n}")).collect()
}

/// The upstream probe (`snapshots.py:68-88`), simplified for a native Windows build: look for an entry
/// whose name with its case swapped is the same file. On NTFS that is true of the very first entry that
/// has a letter, so this costs one directory read.
#[must_use]
pub fn folds_case(folder: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return false;
    };
    for entry in entries.take(200) {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        let swapped: String = name
            .chars()
            .map(|c| {
                if c.is_uppercase() {
                    c.to_lowercase().next().unwrap_or(c)
                } else {
                    c.to_uppercase().next().unwrap_or(c)
                }
            })
            .collect();
        if swapped == name {
            continue;
        }
        let own = entry.path();
        let other = own.with_file_name(swapped);
        if std::fs::symlink_metadata(&own).is_err() || std::fs::symlink_metadata(&other).is_err() {
            // The swapped name does not exist at all: this folder tells its names apart by case.
            return false;
        }
        return same_file(&own, &other);
    }
    false
}

/// Whether two names point at one file. `MetadataExt::file_index` is still unstable
/// (`windows_by_handle`), so the discriminator is the canonical path: on a case-folding folder the
/// case-swapped name canonicalises to the same thing, and on a case-sensitive one it does not.
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// Read `objects/info/alternates`, so `verify` can report what this repository borrows and from where.
fn read_alternates(repo: &Path) -> Vec<String> {
    let file = repo.join("objects").join("info").join("alternates");
    match std::fs::read_to_string(&file) {
        Ok(text) => text
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Unix seconds with a fraction, matching upstream's `time.time()` in `snapshots.json`.
fn now_unix() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| {
            let micros = d.subsec_micros() as f64 / 1_000_000.0;
            d.as_secs() as f64 + micros
        })
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopened_store_repairs_attributes_and_live_commits_respect_size_exclusions() {
        let root = std::env::temp_dir().join(format!(
            "bh-store-regression-{}-{}",
            std::process::id(),
            crate::git::next_seq()
        ));
        let work = root.join("work");
        let session = root.join("session");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("file.txt"), b"before\r\n").unwrap();
        std::fs::write(work.join(".gitattributes"), b"* text=auto eol=lf\n").unwrap();
        let git = Git::discover().expect("system git");
        let layout = Layout::for_session(&session, &work);
        let mut store = Store::with_layout(layout.clone(), &work, git.clone());
        store.prepare().unwrap();
        let before = store.commit_workdir(1, "edit").unwrap();
        let tree = store.tree(&before.id).unwrap();
        assert_eq!(
            store.blob(&tree.get("file.txt").unwrap().oid).unwrap().unwrap(),
            b"before\r\n"
        );
        std::fs::write(work.join("file.txt"), b"after\r\n").unwrap();
        store.finish_turn(1).unwrap().unwrap();
        std::fs::remove_file(layout.repo_dir.join("info/attributes")).unwrap();
        let mut reopened = Store::with_layout(layout.clone(), &work, git);
        reopened.prepare().unwrap();
        assert_eq!(
            std::fs::read_to_string(layout.repo_dir.join("info/attributes")).unwrap(),
            INFO_ATTRIBUTES
        );
        assert!(reopened.ignore_case.is_some());
        let large = work.join("large.bin");
        std::fs::File::create(&large)
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        let exclude = layout.repo_dir.join("info/exclude");
        let mut excludes = std::fs::read_to_string(&exclude).unwrap();
        excludes.push_str("# retained comment");
        std::fs::write(&exclude, excludes).unwrap();
        let now = reopened.commit_now("size regression", None).unwrap();
        assert!(!reopened.tree(&now).unwrap().contains("large.bin"));
        assert!(
            std::fs::read_to_string(&exclude)
                .unwrap()
                .contains("# retained comment\n/large.bin\n")
        );
        let excluded = std::fs::read(&exclude).unwrap();
        reopened.commit_now("repeat", None).unwrap();
        assert_eq!(std::fs::read(&exclude).unwrap(), excluded);
        // A knowledge-only preview writes nothing: no commit, no file move, no backup to report.
        let head = reopened.head().unwrap();
        let preview = crate::restore::preview(&mut reopened, 1, crate::restore::Policy::Merge).unwrap();
        assert!(preview.changes().iter().any(|change| change.path == "file.txt"));
        assert!(preview.backup().is_none());
        assert_eq!(reopened.head().unwrap(), head, "a preview must not commit");
        let restored = crate::restore::restore(&mut reopened, 1, crate::restore::Policy::Merge).unwrap();
        assert!(restored.applied());
        assert_eq!(std::fs::read(work.join("file.txt")).unwrap(), b"before\r\n");
        assert_eq!(large.metadata().unwrap().len(), MAX_FILE_BYTES + 1);
        std::fs::File::create(work.join("file.txt"))
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        let now = reopened.commit_now("tracked growth", None).unwrap();
        let tree = reopened.tree(&now).unwrap();
        assert!(reopened.blob(&tree.get("file.txt").unwrap().oid).unwrap().is_none());
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_ignored_file_is_not_committed_by_the_plain_add() {
        let root = std::env::temp_dir().join(format!("bh-store-ignored-{}", crate::git::next_seq()));
        let work = root.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let git = Git::discover().expect("system git");
        let layout = Layout::for_session(root.join("session"), &work);
        let mut store = Store::with_layout(layout.clone(), &work, git);
        store.prepare().unwrap();
        std::fs::write(work.join("keep.txt"), b"keep").unwrap();
        store.commit_workdir(1, "first").unwrap();
        store.finish_turn(1).unwrap().unwrap();
        // A file this crate refuses for size becomes ignored by `info/exclude`. Git never adds an
        // ignored file, so a checkpoint that named the exclusion itself would change nothing — and a
        // checkpoint that named it as a pathspec asks git for `-f` instead and fails.
        std::fs::File::create(work.join("huge.bin"))
            .unwrap()
            .set_len(MAX_FILE_BYTES + 4096)
            .unwrap();
        let second = store.commit_workdir(2, "second").unwrap();
        assert!(second.skipped.iter().any(|skip| skip.path == "huge.bin"));
        let tree = store.tree(&second.id).unwrap();
        assert_eq!(tree.files.keys().map(String::as_str).collect::<Vec<_>>(), ["keep.txt"]);
        // A folder that has not moved since the last commit answers with that commit, not a new one.
        let third = store.commit_now("third", Some(&second.id)).unwrap();
        assert_eq!(third, second.id);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn nested_repos_are_the_slash_terminated_entries_and_their_pathspecs_are_literal() {
        let u = vec!["child/".to_string(), "a.txt".to_string(), "deep/one/".to_string()];
        assert_eq!(
            Store::nested_repos(&u),
            vec!["child".to_string(), "deep/one".to_string()]
        );
        // Upstream's magic pathspec (`snapshots.py:194`): literal, so a folder named `a*b` is that folder.
        assert_eq!(
            exclude_pathspecs(&Store::nested_repos(&u)),
            vec![
                ":(exclude,literal)child".to_string(),
                ":(exclude,literal)deep/one".to_string()
            ]
        );
    }

    #[test]
    fn a_traversal_path_is_refused() {
        assert!(safe_rel("src/lib.rs"));
        assert!(safe_rel("two words.txt"));
        assert!(safe_rel("说明.md"));
        assert!(!safe_rel("../escape"));
        assert!(!safe_rel("src/../../escape"));
        assert!(!safe_rel("/absolute"));
        assert!(!safe_rel("C:/elsewhere"));
        assert!(!safe_rel(""));
    }

    #[test]
    fn exclude_escaping_matches_the_upstream_rule() {
        assert_eq!(gitignore_literal("plain.txt"), "plain.txt");
        assert_eq!(gitignore_literal("a[b].dat"), "a\\[b\\].dat");
        assert_eq!(gitignore_literal("st*ar?txt"), "st\\*ar\\?txt");
        assert_eq!(gitignore_literal("back\\slash"), "back\\\\slash");
        assert_eq!(gitignore_literal("bang#hash"), "bang\\#hash");
        assert_eq!(gitignore_literal("trail "), "trail\\ ");
        // A directory separator is not special and must stay readable.
        assert_eq!(gitignore_literal("deep/one/two.bin"), "deep/one/two.bin");
    }

    #[test]
    fn the_case_probe_answers_on_this_device() {
        // NTFS folds case, so a temp directory with one lettered file must report true. A volume that
        // does not fold would report false, and both answers are usable.
        let dir = std::env::temp_dir().join(format!("bh-snap-case-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("Alpha.txt"), b"x").expect("write");
        let folded = folds_case(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(folded, "expected a case-folding temp folder on this box");
    }

    #[test]
    fn owner_is_the_session_folder_name() {
        assert_eq!(
            owner_of(Path::new(
                "C:/Users/x/AppData/Local/barehand/sessions/20261214-031012-a1b2c3"
            )),
            "20261214-031012-a1b2c3"
        );
        assert_eq!(owner_of(Path::new("C:/x/")), "x");
    }

    #[test]
    fn shared_layout_shares_the_repository_but_keeps_session_indexes() {
        let root = std::env::temp_dir().join(format!("bh-snap-shared-{}", std::process::id()));
        let work = root.join("work");
        let other = root.join("other");
        let one_dir = root.join("sessions").join("one");
        let two_dir = root.join("sessions").join("two");
        let one = Layout::for_session(&one_dir, &work);
        let two = Layout::for_session(&two_dir, &work);
        let elsewhere = Layout::for_session(&one_dir, &other);
        assert_eq!(one.repo_dir, two.repo_dir);
        assert_ne!(one.index_path, two.index_path);
        assert_eq!(one.index_path, one_dir.join("snapshots.json"));
        assert_eq!(two.index_path, two_dir.join("snapshots.json"));
        assert_ne!(one.repo_dir, elsewhere.repo_dir);
        assert!(one.repo_dir.starts_with(root.join("snapshots")));
        assert!(
            one.repo_dir
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("work-"))
        );
        let same_case = Layout::for_session(&one_dir, Path::new(&work.to_string_lossy().to_ascii_uppercase()));
        assert_eq!(one.repo_dir, same_case.repo_dir);
        let flat = Layout::for_session(root.join("session"), &work);
        assert!(flat.repo_dir.starts_with(root.join("session").join("snapshots")));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn same_folder_survives_separators_and_case() {
        // A verbatim path for the same folder, in the form Windows prints it for a drive letter.
        const BV: &str = concat!("\\\\?", "\\");
        let dir = std::env::temp_dir().join(format!("bh-snap-same-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let text = dir.to_string_lossy().into_owned();
        assert!(same_folder(&text, &dir));
        assert!(same_folder(&text.to_uppercase(), &dir));
        assert!(same_folder(&format!("{text}\\"), &dir));
        // Windows names both spellings of the same folder the same way; a `\\?\C:\Users\...` form kept
        // in snapshots.json must not read as a different one, or every session looks moved.
        assert!(same_folder(&text, Path::new(&format!("{BV}{text}"))));
        assert!(!same_folder(&text, Path::new("C:\\definitely\\not\\it")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn max_file_bytes_is_upstreams_one_mebibyte() {
        assert_eq!(MAX_FILE_BYTES, 1024 * 1024);
        assert_eq!(ALWAYS_LEFT_OUT.len(), 10);
        assert!(ALWAYS_LEFT_OUT.contains(&"node_modules/"));
    }

    #[test]
    fn blob_mode_gate_matches_upstreams_text_rule() {
        let id = SnapshotId::parse("0123456789abcdef0123456789abcdef01234567").expect("id");
        assert!(
            Blob {
                mode: "100644".into(),
                oid: id.clone(),
                size: 1
            }
            .is_file()
        );
        assert!(
            Blob {
                mode: "100755".into(),
                oid: id.clone(),
                size: 1
            }
            .is_file()
        );
        assert!(
            !Blob {
                mode: "120000".into(),
                oid: id.clone(),
                size: 1
            }
            .is_file()
        );
        assert!(
            !Blob {
                mode: "160000".into(),
                oid: id,
                size: 1
            }
            .is_file()
        );
    }
}
