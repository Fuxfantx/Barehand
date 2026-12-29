//! `snapshots.json` — the session's list of checkpoints, and the only file of ours a person is meant
//! to read.
//!
//! Upstream writes a bare JSON list here (`snapshots.py:180`, entries carrying `commit`/`label`/`time`
//! /`owner` and later `end`/`end_time`, `snapshots.py:282-283` and `:293`). This crate writes an
//! **object with a `version`** instead, and that is a deliberate divergence rather than an oversight:
//! forward-compatible unknown-key retention needs a schema version so a file written by a newer
//! version can still load without silently downgrading its schema number. The key names that upstream
//! already uses are kept verbatim (`commit`, `end`, `label`, `time`, `end_time`, `owner`) so a folder
//! inspected by hand still reads the same way.
//!
//! ```text
//! {
//!   "version": 1,
//!   "workdir": "C:\\work\\project",
//!   "entries": [ { "turn": 1, "commit": "…", "end": "…", "label": "…", "time": 1765…,
//!                  "owner": "20261214-031012-a1b2c3", "skipped": [ … ] } ],
//!   …anything else a newer writer added, kept verbatim…
//! }
//! ```

use std::collections::BTreeMap;
use std::io::{BufWriter, Write as _};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{Error, Result};

/// The schema version this crate writes.
pub const SCHEMA_VERSION: u32 = 1;

/// A commit in the private repository, as git prints it: 40 lowercase hex digits.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize)]
#[serde(transparent)]
pub struct SnapshotId(String);

impl SnapshotId {
    /// Accept only something that can be a git object id. A repository written by hand, or a file that
    /// was truncated by a crash, must not be passed to `checkout` as a revspec.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let t = text.trim();
        Self::valid(t).then(|| Self(t.to_owned()))
    }

    pub(crate) fn valid(t: &str) -> bool {
        matches!(t.len(), 40 | 64) && t.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    /// The hex text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for SnapshotId {
    /// The same gate as [`SnapshotId::parse`], applied to `snapshots.json` as well as to git's stdout.
    ///
    /// `#[serde(transparent)]` on the derive would read any string, so a hand-edited or corrupted
    /// manifest could put `--upload-pack=…` where a commit id belongs and have it reach `git checkout` or
    /// `git diff` as an **option** (the same injection class as the branch-name bug in upstream #563).
    /// A value this field will not accept is a `Json` error naming the file, not a git run.
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| {
            serde::de::Error::custom(format!("not a git object id: {:?}", crate::error::clip(&text, 40)))
        })
    }
}

impl std::fmt::Display for SnapshotId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a file is not in a snapshot. Persisted, because a silent skip is how a restore later looks like
/// data loss — the panel shows this list next to the file count.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skip {
    /// Repo-relative path with forward slashes.
    pub path: String,
    /// One of `too-large`, `excluded`, `unreadable`, `nested-repo`.
    pub reason: String,
    /// The size that decided it, when a size did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

/// One turn's checkpoint.
///
/// `PartialEq` only, never `Eq`: `at` is a fractional Unix second (`snapshots.py:282` writes
/// `time.time()`), and `f64` is not `Eq`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// The turn this was taken before.
    pub turn: u32,
    /// The commit holding the files as they were *before* the turn (`snapshots.py:282`).
    pub commit: SnapshotId,
    /// The commit holding them *after* it (`snapshots.py:293`), which is what makes a three-way merge
    /// possible: without it there is no way to tell the turn's edits from someone else's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<SnapshotId>,
    /// Short description, kept for the transcript line.
    #[serde(default)]
    pub label: String,
    /// Unix seconds, upstream's `time` (`snapshots.py:282`).
    #[serde(default, rename = "time")]
    pub at: f64,
    /// Unix seconds of the turn end, upstream's `end_time` (`snapshots.py:293`).
    #[serde(default, rename = "end_time", skip_serializing_if = "Option::is_none")]
    pub end_at: Option<f64>,
    /// The session that took it, upstream's `owner` (`snapshots.py:283`). Two sessions in one folder
    /// share the repository, so an entry has to say who wrote it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Files left out of this commit, newest first, capped by [`SKIP_CAP`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<Skip>,
    /// How many skips were dropped by the cap, so the count stays honest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_more: Option<u32>,
    /// Git blob id in the private repository listing what ignore rules kept out of this checkpoint:
    /// NUL-separated, sorted, deduplicated paths, with `name/` for a folder ignored as a whole.
    ///
    /// Why a blob and not a list here or in the commit message: an ignored tree can hold tens of
    /// thousands of paths, while this field stays a fixed 40-byte object id and git deduplicates
    /// identical lists across checkpoints and sessions. Content addressing also means two checkpoints
    /// with the same commit id can still refer to their own list. `None` (and omitted from the JSON)
    /// when nothing ignored was recorded, and for checkpoints written before this field existed —
    /// those keep the old undo behaviour and pay nothing at restore time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignored: Option<SnapshotId>,
    /// Keys from a newer writer, kept so a round-trip does not lose them.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// How many skips are stored per entry: enough for a panel, bounded so a folder of 200 000 media files
/// cannot make the index megabytes big.
pub const SKIP_CAP: usize = 200;

/// The whole file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    /// The schema this file was written with. May be newer than [`SCHEMA_VERSION`], which is loadable.
    #[serde(default = "default_version")]
    pub version: u32,
    /// The folder these checkpoints describe, kept for a human and for the mismatch check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    /// Checkpoints, oldest first.
    #[serde(default)]
    pub entries: Vec<Entry>,
    /// Everything we do not know about.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_version() -> u32 {
    SCHEMA_VERSION
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            version: SCHEMA_VERSION,
            workdir: None,
            entries: Vec::new(),
            extra: Map::new(),
        }
    }
}

impl Manifest {
    /// An empty manifest for a folder.
    #[must_use]
    pub fn new(workdir: &Path) -> Self {
        Self {
            version: SCHEMA_VERSION,
            workdir: Some(workdir.to_string_lossy().into_owned()),
            entries: Vec::new(),
            extra: Map::new(),
        }
    }

    /// The entry for a turn, if one was taken.
    #[must_use]
    pub fn entry(&self, turn: u32) -> Option<&Entry> {
        self.entries.iter().rev().find(|e| e.turn == turn)
    }

    /// Entries from `turn` upwards, oldest first — the set a rewind to that turn takes back.
    #[must_use]
    pub fn from(&self, turn: u32) -> Vec<Entry> {
        self.entries.iter().filter(|e| e.turn >= turn).cloned().collect()
    }

    /// Whether any checkpoint has files this crate refused to read, which is the honest input to
    /// "rewinding may not restore everything".
    #[must_use]
    pub fn any_skipped(&self) -> bool {
        self.entries
            .iter()
            .any(|e| !e.skipped.is_empty() || e.skipped_more.unwrap_or(0) > 0)
    }

    /// Insert or replace this turn's `before` checkpoint. A turn that is re-armed before it ran (the user
    /// stopped it and sent again) replaces rather than stacking, so the list stays one entry per turn.
    pub fn record(&mut self, mut entry: Entry) {
        let turn = entry.turn;
        // The usual append must not scan the entire session on every turn.
        if self.entries.last().is_none_or(|last| last.turn < turn) {
            self.entries.push(entry);
            return;
        }
        // Position first, then mutate by index through `get_mut`: holding an `iter_mut` borrow while
        // taking a second one is what the borrow checker refuses here.
        let at = self.entries.iter().rposition(|e| e.turn == turn);
        let Some(i) = at else {
            let pos = self.entries.partition_point(|e| e.turn <= turn);
            self.entries.insert(pos, entry);
            return;
        };
        // A turn that already ran has an end boundary; re-arming it before it runs again must not erase
        // the fact that it finished, because a merge without a boundary is a `Blocked`.
        if let Some(slot) = self.entries.get_mut(i) {
            if entry.end.is_none() {
                entry.end = slot.end.take();
                entry.end_at = slot.end_at;
            }
            // Re-arming a turn must not discard annotations written by a newer client. A value
            // supplied by this caller takes precedence over a carried-forward value.
            let mut extra = std::mem::take(&mut slot.extra);
            extra.append(&mut entry.extra);
            entry.extra = extra;
            *slot = entry;
        }
    }

    /// Attach the turn-end boundary to a checkpoint. Returns whether an entry was found.
    pub fn finish(&mut self, turn: u32, end: SnapshotId, at: f64) -> bool {
        if let Some(e) = self.entries.iter_mut().rfind(|e| e.turn == turn) {
            e.end = Some(end);
            e.end_at = Some(at);
            return true;
        }
        false
    }

    /// Drop every checkpoint from `turn` upwards: those turns' edits are gone from the files, so their
    /// boundaries would claim authorship over work that no longer exists.
    pub fn truncate_from(&mut self, turn: u32) -> usize {
        let before = self.entries.len();
        self.entries.retain(|e| e.turn < turn);
        before - self.entries.len()
    }

    /// Read the file. A missing file is the first turn, not an error; unreadable JSON is.
    ///
    /// # Errors
    /// [`Error::Json`] when the file exists and is not this shape, [`Error::Io`] for anything else.
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(Error::io(format!("read {}", path.display()), &e)),
        };
        let manifest: Self = serde_json::from_slice(&bytes).map_err(|e| Error::Json {
            path: path.display().to_string(),
            detail: e.to_string(),
        })?;
        // A file whose top level is an object but whose `entries` are not a list of ours fails above;
        // this catches the shape we refuse to guess at rather than treating it as empty.
        if manifest.version < SCHEMA_VERSION {
            log::warn!(
                "{} is schema version {}, older than the {} we write",
                path.display(),
                manifest.version,
                SCHEMA_VERSION
            );
        }
        Ok(manifest)
    }

    /// Whether this file came from a writer newer than us. The shell turns it into a notice: we can read
    /// it, but we may not understand everything in it.
    #[must_use]
    pub fn is_newer_than_us(&self) -> bool {
        self.version > SCHEMA_VERSION
    }

    /// Serialise as pretty JSON with one trailing newline, keeping keys we never heard of exactly as
    /// they were.
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut bytes = Vec::new();
        if self.write_json(&mut bytes).is_err() {
            return "{}\n".to_owned();
        }
        String::from_utf8(bytes).unwrap_or_else(|_| "{}\n".to_owned())
    }

    // Borrow the history instead of cloning it into a second JSON object graph.
    // Sorted root keys preserve the existing pretty format and extra-field overrides.
    fn write_json(&self, writer: &mut impl std::io::Write) -> std::io::Result<()> {
        #[derive(Serialize)]
        #[serde(untagged)]
        enum Field<'a> {
            Version(u32),
            Workdir(&'a str),
            Entries(&'a [Entry]),
            Extra(&'a Value),
        }
        let mut root = BTreeMap::new();
        root.insert("version", Field::Version(self.version.max(SCHEMA_VERSION)));
        if let Some(workdir) = &self.workdir {
            root.insert("workdir", Field::Workdir(workdir));
        }
        root.insert("entries", Field::Entries(&self.entries));
        for (key, value) in &self.extra {
            root.insert(key.as_str(), Field::Extra(value));
        }
        serde_json::to_writer_pretty(&mut *writer, &root).map_err(std::io::Error::other)?;
        writer.write_all(b"\n")
    }

    /// Stream to a same-directory temporary file, flush and sync it, then atomically replace
    /// the manifest. If replacement is refused (for example by a reader denying delete sharing),
    /// leave the previous checkpoint list intact rather than truncating it in place.
    ///
    /// # Errors
    /// [`Error::Io`] on a filesystem failure; the previous manifest is preserved.
    pub fn save(&self, path: &Path) -> Result<()> {
        barehand_core::paths::atomic_write_with(path, |file| {
            let mut writer = BufWriter::new(file);
            self.write_json(&mut writer)?;
            writer.flush()
        })
        .map_err(|e| Error::io(format!("replace {}", path.display()), &e))
    }
}

/// A side map keyed by turn, for the caller that wants `O(1)` answers about skips. Built from a
/// [`Manifest`], never written anywhere.
#[must_use]
pub fn skips_by_turn(manifest: &Manifest) -> BTreeMap<u32, usize> {
    let mut out = BTreeMap::new();
    for e in &manifest.entries {
        let n = e.skipped.len() + e.skipped_more.unwrap_or(0) as usize;
        if n > 0 {
            out.insert(e.turn, n);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn sample() -> Value {
        serde_json::json!({
            "version": SCHEMA_VERSION,
            "workdir": "C:\\work",
            "entries": [
                {"turn": 1, "commit": "0123456789abcdef0123456789abcdef01234567",
                 "end": "8123456789abcdef0123456789abcdef01234567",
                 "label": "first", "time": 1765000000.5, "owner": "20261214-031012-a1b2c3"}
            ]
        })
    }

    #[test]
    fn parses_the_shape_it_writes() {
        let m: Manifest = serde_json::from_value(sample()).expect("sample loads");
        assert_eq!(m.version, SCHEMA_VERSION);
        assert_eq!(m.entries.len(), 1);
        assert_eq!(m.entries[0].turn, 1);
        assert_eq!(m.workdir.as_deref(), Some("C:\\work"));
        assert_eq!(m.entry(1).map(|e| e.label.as_str()), Some("first"));
        assert!(m.entry(2).is_none());
    }

    #[test]
    fn unknown_keys_survive_a_round_trip_at_both_levels() {
        let mut raw = sample();
        raw["authoring_tool"] = serde_json::json!({"name": "barehand", "version": "9.9"});
        raw["entries"][0]["model_hint"] = serde_json::json!("gpt-later");
        raw["entries"][0]["turn_ledger"] = serde_json::json!([1, 2, 3]);
        let m: Manifest = serde_json::from_value(raw.clone()).expect("loads");
        let again: Manifest = serde_json::from_str(&m.to_json()).expect("reloads");
        assert_eq!(m, again, "a rewrite must be an identity");
        let text = m.to_json();
        for want in ["authoring_tool", "model_hint", "turn_ledger"] {
            assert!(text.contains(want), "{want} was dropped:\n{text}");
        }
        assert_eq!(
            again.entries[0].extra.get("model_hint"),
            Some(&serde_json::json!("gpt-later"))
        );
    }

    /// Forward-compatibility guarantee: a file written by a *newer* version still loads,
    /// keeps its unknown fields, and is not silently downgraded to our schema number.
    #[test]
    fn a_file_from_a_newer_version_still_loads() {
        let mut future = sample();
        future["version"] = serde_json::json!(SCHEMA_VERSION + 7);
        future["rewind_ledger"] = serde_json::json!({"kept": true});
        future["entries"][0]["merge_strategy"] = serde_json::json!("ort");
        future["entries"][0]["restored_via"] = serde_json::json!(["checkout", "merge-file"]);
        let dir = temp("newer-version");
        let path = dir.join("snapshots.json");
        std::fs::write(&path, future.to_string()).expect("write fixture");

        let m = Manifest::load(&path).expect("a newer schema must still load");
        assert!(m.is_newer_than_us());
        assert_eq!(m.version, SCHEMA_VERSION + 7);
        assert_eq!(m.entries.len(), 1, "the parts we understand are still usable");
        assert_eq!(m.entry(1).map(|e| e.turn), Some(1));

        // And writing it back does not downgrade the file or shed the fields we cannot see.
        m.save(&path).expect("save");
        let on_disk: Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
        assert_eq!(on_disk["version"], serde_json::json!(SCHEMA_VERSION + 7));
        assert_eq!(on_disk["rewind_ledger"], serde_json::json!({"kept": true}));
        assert_eq!(on_disk["entries"][0]["merge_strategy"], serde_json::json!("ort"));
        cleanup(&dir);
    }

    #[test]
    fn a_missing_file_is_the_first_turn_not_an_error() {
        let dir = temp("absent");
        let m = Manifest::load(&dir.join("snapshots.json")).expect("missing is fine");
        assert!(m.entries.is_empty());
        assert_eq!(m.version, SCHEMA_VERSION);
        cleanup(&dir);
    }

    #[test]
    fn corrupt_json_is_an_error_that_names_the_file() {
        let dir = temp("corrupt");
        let path = dir.join("snapshots.json");
        std::fs::write(&path, b"{ this is not json").expect("write");
        let e = Manifest::load(&path).expect_err("must not pretend");
        assert!(matches!(e, Error::Json { .. }), "{e:?}");
        assert!(e.to_string().contains("snapshots.json"), "{e}");
        cleanup(&dir);
    }

    #[test]
    fn invalid_utf8_is_not_silently_rewritten_in_a_restore_path() {
        let dir = temp("invalid-utf8");
        let path = dir.join("snapshots.json");
        let bytes = b"{\"workdir\":\"C:/work/\xff\",\"entries\":[]}";
        std::fs::write(&path, bytes).unwrap();
        assert!(matches!(Manifest::load(&path), Err(Error::Json { .. })));
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        cleanup(&dir);
    }

    #[test]
    fn record_replaces_a_re_armed_turn_and_keeps_order() {
        let mut m = Manifest::new(Path::new("C:\\work"));
        let id = |c: char| SnapshotId(format!("{c:0<40}"));
        m.record(entry(1, id('a')));
        m.record(entry(3, id('c')));
        m.record(entry(2, id('b')));
        assert_eq!(m.entries.iter().map(|e| e.turn).collect::<Vec<_>>(), vec![1, 2, 3]);
        // Turn 3 armed again before it ran: one entry, the newer commit.
        m.record(entry(3, id('d')));
        assert_eq!(m.entries.len(), 3);
        assert_eq!(m.entry(3).map(|e| e.commit.as_str().chars().next()), Some(Some('d')));
        // Once a turn has an end boundary it has run, so a fresh before-commit for it is a new
        // checkpoint and must not erase the boundary.
        m.finish(3, id('e'), 1.0);
        m.entries[2].extra.insert("future".into(), serde_json::json!([1, 2, 3]));
        m.record(entry(3, id('f')));
        assert!(m.entry(3).is_some_and(|e| e.end.is_some()), "end survived");
        assert_eq!(m.entries[2].extra["future"], serde_json::json!([1, 2, 3]));
    }

    #[test]
    fn truncate_from_drops_the_rewound_turns() {
        let mut m = Manifest::new(Path::new("C:\\work"));
        let id = |c: char| SnapshotId(format!("{c:0<40}"));
        for t in 1..=4 {
            m.record(entry(t, id(char::from(b'a' + t as u8))));
        }
        assert_eq!(m.from(3).len(), 2);
        assert_eq!(m.truncate_from(3), 2);
        assert_eq!(m.entries.iter().map(|e| e.turn).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(m.truncate_from(9), 0);
    }

    #[test]
    fn snapshot_id_only_accepts_a_real_object_id() {
        assert!(SnapshotId::parse("0123456789abcdef0123456789abcdef01234567").is_some());
        // A 64-hex id is a valid object id too (sha256 repositories exist), so it is accepted.
        assert!(
            SnapshotId::parse(&"a".repeat(64)).is_some(),
            "sha256-length oids are valid"
        );
        assert!(SnapshotId::parse("deadbeef").is_none(), "short");
        assert!(
            SnapshotId::parse("0123456789ABCDEF0123456789abcdef01234567").is_none(),
            "uppercase is not what git prints, and accepting it would accept a revspec"
        );
        assert!(SnapshotId::parse(&"g".repeat(40)).is_none(), "not hex");
        assert!(
            SnapshotId::parse("--output=C:x").is_none(),
            "never a revspec we did not mint"
        );
        assert!(SnapshotId::parse("HEAD").is_none(), "never a branch name");
        assert!(SnapshotId::parse("").is_none());
        // Surrounding whitespace is what `rev-parse` printed with a trailing newline.
        assert!(SnapshotId::parse(" 0123456789abcdef0123456789abcdef01234567 ").is_some());
    }

    #[test]
    fn a_manifest_commit_that_is_a_git_option_never_reaches_git() {
        // `SnapshotId` used to derive `Deserialize` through `#[serde(transparent)]`, so every check in
        // `parse` applied to git's stdout and none applied to `snapshots.json`. This is the same class as
        // #563: a stored value that git would read as an option instead of an object id.
        let mut raw = sample();
        raw["entries"][0]["commit"] = serde_json::json!("--upload-pack=./evil.sh");
        let dir = temp("hostile-commit");
        let path = dir.join("snapshots.json");
        std::fs::write(&path, raw.to_string()).expect("write fixture");

        let e = Manifest::load(&path).expect_err("an option is not an object id");
        assert!(matches!(e, Error::Json { .. }), "{e:?}");
        assert!(e.to_string().contains("not a git object id"), "{e}");
        cleanup(&dir);
    }

    #[test]
    fn save_is_atomic_and_readable_after() {
        let dir = temp("atomic");
        let path = dir.join("snapshots.json");
        let mut m = Manifest::new(Path::new("C:\\work"));
        m.record(entry(1, SnapshotId("f".repeat(40))));
        m.save(&path).expect("save");
        // No temp file left behind on the happy path.
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
        let back = Manifest::load(&path).expect("reload");
        assert_eq!(m, back);
        // Pretty-printed with a trailing newline, like bh-core's settings.
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(text.ends_with("}\n"), "{text}");
        assert!(text.contains("\n  \"entries\""), "not pretty:\n{text}");
        cleanup(&dir);
    }

    #[test]
    #[cfg(windows)]
    fn refused_atomic_replace_preserves_the_previous_manifest() {
        use std::os::windows::fs::OpenOptionsExt;

        let dir = temp("refused-replace");
        let path = dir.join("snapshots.json");
        let original = Manifest::new(Path::new(r"C:\work"));
        original.save(&path).unwrap();
        let previous = std::fs::read(&path).unwrap();
        // Allow both reads and writes, but deny delete sharing. The old fallback could
        // truncate this live file even though atomic replacement was refused.
        let reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2)
            .open(&path)
            .unwrap();
        let mut changed = original.clone();
        changed.record(entry(1, SnapshotId("f".repeat(40))));
        assert!(changed.save(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), previous);
        assert_eq!(Manifest::load(&path).unwrap(), original);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        drop(reader);
        changed.save(&path).unwrap();
        assert_eq!(Manifest::load(&path).unwrap(), changed);
        cleanup(&dir);
    }

    #[test]
    fn skips_are_counted_and_reported() {
        let mut m = Manifest::new(Path::new("C:\\work"));
        let mut e = entry(1, SnapshotId("f".repeat(40)));
        e.skipped = vec![Skip {
            path: "big.bin".into(),
            reason: "too-large".into(),
            bytes: Some(4 * 1024 * 1024),
        }];
        e.skipped_more = Some(3);
        m.record(e);
        assert!(m.any_skipped());
        assert_eq!(skips_by_turn(&m).get(&1), Some(&4));
    }

    #[test]
    fn twenty_thousand_turns_stream_and_reload_without_losing_metadata() {
        let dir = temp("long-history");
        let path = dir.join("snapshots.json");
        let mut manifest = Manifest::new(Path::new("C:/work"));
        manifest.version = SCHEMA_VERSION + 1;
        manifest
            .extra
            .insert("future".into(), serde_json::json!({"keep": true}));
        for turn in 0..20_000 {
            let mut checkpoint = entry(turn, SnapshotId("a".repeat(40)));
            checkpoint.label = format!("turn {turn}: multilingual \u{4e16}\u{754c}");
            checkpoint.extra.insert("future_entry".into(), Value::from(turn));
            manifest.record(checkpoint);
        }
        manifest.save(&path).expect("stream long manifest");
        let saved = std::fs::read_to_string(&path).expect("read saved manifest");
        assert_eq!(saved, manifest.to_json());
        assert_eq!(Manifest::load(&path).expect("reload"), manifest);
        assert!(manifest.finish(19_999, SnapshotId("b".repeat(40)), 1.0));
        manifest.record(entry(19_999, SnapshotId("c".repeat(40))));
        assert!(manifest.entry(19_999).unwrap().end.is_some());
        assert_eq!(manifest.entries.len(), 20_000);
        cleanup(&dir);
    }

    #[test]
    fn capped_only_skip_reports_still_warn() {
        let mut manifest = Manifest::default();
        let mut checkpoint = entry(1, SnapshotId("a".repeat(40)));
        checkpoint.skipped_more = Some(3);
        manifest.record(checkpoint);
        assert!(manifest.any_skipped());
        assert_eq!(skips_by_turn(&manifest).get(&1), Some(&3));
    }

    fn entry(turn: u32, commit: SnapshotId) -> Entry {
        Entry {
            turn,
            commit,
            end: None,
            label: String::new(),
            at: 0.0,
            end_at: None,
            owner: None,
            skipped: Vec::new(),
            skipped_more: None,
            ignored: None,
            extra: Map::new(),
        }
    }

    /// A unique temporary directory, so parallel `cargo test` threads never collide on one.
    fn temp(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("bh-snap-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn cleanup(dir: &Path) {
        let _ = std::fs::remove_dir_all(dir);
    }

    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
}
