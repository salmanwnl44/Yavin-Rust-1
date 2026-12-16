//! A workspace's Local Git store: opening it (as its one writer, or read-only), its objects,
//! refs and reflog, and the invariants that hold across crashes.
//!
//! ```text
//! <base>/<key>/                  key = slug + hash of the WorkspaceId (workspace.rs)
//!   workspace.json               identity, format, folders (strict; never recreated over data)
//!   repo.lock                    held (File::try_lock) by the one writer for as long as it is open
//!   refs.json                    HEAD + refs + revision, replaced atomically (write_durably)
//!   logs/refs.log                append-only reflog, written before refs.json
//!   objects/seg-NNNNNNNN.ylseg   immutable segments
//!   tmp/                         segments being written (swept by the writer at open)
//!   cache/                       disposable (later phases)
//!   quarantine/                  copies of anything found damaged; never deleted automatically
//! ```

use crate::error::{LgError, Result};
use crate::fault::{self, FaultPoint};
use crate::finding::{hex, Finding, InterruptedUpdate};
use crate::id::{hash_object, ObjectId, ObjectKind};
use crate::object::{Commit, EntryKind, Root, Stored, Tree};
use crate::odb::ObjectDb;
use crate::reflog::{self, ReflogRecord};
use crate::refs::{Head, RefName, RefUpdate, RefsState};
use crate::segment::{SegmentWriter, TEMP_SUFFIX};
use crate::workspace::WorkspaceSpec;
use ide_workspace::durable::{now_millis, sweep_stale_temps, write_durably};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions as FileOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The layout this code reads and writes.
pub const FORMAT_VERSION: u64 = 1;
const META_VERSION: u64 = 1;
/// The default storage limit for one file's content: larger files are hashed, not stored.
pub const DEFAULT_MAX_BLOB_BYTES: u64 = 20 * 1024 * 1024;
/// The most bytes an object other than a blob may be: trees, roots and commits are small.
///
/// Enforced on the way in as well as the way out ([`WriteTxn::put_metadata`]): a directory of
/// roughly a million entries fails at write time, where the scan can report it and go on,
/// rather than becoming an object nothing can ever read.
pub const MAX_METADATA_OBJECT: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReadOnlyReason {
    /// Another process holds the writer lock (another Yavin window on the same workspace).
    HeldByOtherProcess,
    /// Opened read-only on purpose.
    Requested,
}

/// What this handle may do. A read-only store can read, list and verify, and every mutation
/// returns `LgError::ReadOnly`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Writer,
    ReadOnly(ReadOnlyReason),
}

#[derive(Clone, Copy, Default, Debug)]
pub struct OpenOptions {
    /// Never take the writer lock.
    pub read_only: bool,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FolderRecord {
    /// Stable for the life of the store: how objects name this folder.
    pub folder_id: String,
    pub resource_id: String,
    pub path: String,
}

/// `workspace.json`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct WorkspaceMeta {
    pub format: u64,
    pub created_ms: u64,
    /// `ws-…`: the workspace in commits, never a path.
    pub workspace: String,
    pub workspace_id: String,
    pub folders: Vec<FolderRecord>,
    pub max_blob_bytes: u64,
}

impl WorkspaceMeta {
    #[expect(
        clippy::expect_used,
        reason = "the value is built here out of strings and numbers, which serde_json always \
                  serialises"
    )]
    fn to_json(&self) -> String {
        let folders: Vec<Value> = self
            .folders
            .iter()
            .map(
                |f| json!({ "folderId": f.folder_id, "resourceId": f.resource_id, "path": f.path }),
            )
            .collect();
        serde_json::to_string_pretty(&json!({
            "version": META_VERSION,
            "format": self.format,
            "hash": crate::id::HASH_ALGORITHM,
            "createdMs": self.created_ms,
            "workspace": self.workspace,
            "workspaceId": self.workspace_id,
            "folders": folders,
            "settings": { "maxBlobBytes": self.max_blob_bytes },
        }))
        .expect("workspace.json serialises")
    }

    fn parse(text: &str) -> Result<WorkspaceMeta> {
        Self::parse_inner(text).map_err(|error| match error {
            LgError::UnsupportedVersion { .. } | LgError::InvalidFormat(_) => error,
            other => LgError::InvalidFormat(format!("workspace.json: {other}")),
        })
    }

    fn parse_inner(text: &str) -> Result<WorkspaceMeta> {
        let bad = |why: &str| LgError::InvalidFormat(format!("workspace.json: {why}"));
        let value: Value = serde_json::from_str(text).map_err(|e| bad(&e.to_string()))?;
        let number = |key: &str| value.get(key).and_then(Value::as_u64);
        let text_of = |value: &Value, key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| bad(&format!("no {key}")))
        };
        let version = number("version").ok_or_else(|| bad("no version"))?;
        let format = number("format").ok_or_else(|| bad("no format"))?;
        for (what, found, supported) in [
            ("workspace.json", version, META_VERSION),
            ("the Local Git format", format, FORMAT_VERSION),
        ] {
            if found > supported {
                return Err(LgError::UnsupportedVersion {
                    what: what.into(),
                    found,
                    supported,
                });
            }
        }
        let hash = text_of(&value, "hash")?;
        if hash != crate::id::HASH_ALGORITHM {
            return Err(LgError::UnsupportedVersion {
                what: format!("hash algorithm {hash}"),
                found: 0,
                supported: 0,
            });
        }
        let mut folders = Vec::new();
        for folder in value
            .get("folders")
            .and_then(Value::as_array)
            .ok_or_else(|| bad("no folders"))?
        {
            let record = FolderRecord {
                folder_id: text_of(folder, "folderId")?,
                resource_id: text_of(folder, "resourceId")?,
                path: text_of(folder, "path")?,
            };
            crate::object::FolderId::new(&record.folder_id)?;
            folders.push(record);
        }
        if folders.is_empty() {
            return Err(bad("no folders"));
        }
        Ok(WorkspaceMeta {
            format,
            created_ms: number("createdMs").unwrap_or(0),
            workspace: text_of(&value, "workspace")?,
            workspace_id: text_of(&value, "workspaceId")?,
            folders,
            max_blob_bytes: value
                .get("settings")
                .and_then(|s| s.get("maxBlobBytes"))
                .and_then(Value::as_u64)
                .unwrap_or(DEFAULT_MAX_BLOB_BYTES),
        })
    }
}

/// An object as stored, decoded.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Object {
    Blob(Vec<u8>),
    Tree(Tree),
    Root(Root),
    Commit(Box<Commit>),
}

/// Every folder of a store this crate writes durably into, and so every folder that can hold
/// one of its temporaries after a process died mid-write (LH-6.4). The store root is swept
/// too, separately, because it is not a sub-folder of itself.
///
/// `gc/` and `cache/` hold live files, so what makes this safe is not the folder list but the
/// suffix match in `sweep_stale_temps`: only `.<name>.<pid>-<n>` names ending in the temp
/// suffix are removed. Widening that match, rather than this list, is what would be dangerous.
const TEMP_FOLDERS: [&str; 3] = ["tmp", "gc", "cache"];

pub struct Repository {
    dir: PathBuf,
    key: String,
    mode: Mode,
    /// Held for as long as this is the writer; the OS releases it if the process dies.
    _lock: Option<File>,
    meta: WorkspaceMeta,
    odb: ObjectDb,
    refs: RefsState,
    /// What the store looked like when this handle last re-read it (LH-4.3): the refs revision
    /// and the objects directory's change stamp. Compared against `stamp()` to decide whether a
    /// read needs a reload, so an unchanged store is not re-indexed on every read command.
    seen: (u64, Option<std::time::SystemTime>),
    /// The highest revision the reflog has used, applied or not: the next update is above it.
    reflog_revision: u64,
    /// An append failed and could not be undone (LH-2.1), so the log may end in a fragment.
    /// Every later append in this session refuses rather than writing after it: a second
    /// append would turn a fragment the recovery tooling can see and cut into a line that
    /// parses as something nobody did.
    reflog_damaged: bool,
    /// The limit [`WriteTxn::put_metadata`] enforces. Always [`MAX_METADATA_OBJECT`] outside
    /// tests; see [`Repository::limit_metadata_for_test`].
    metadata_limit: u64,
    findings: Vec<Finding>,
}

impl std::fmt::Debug for Repository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Repository")
            .field("key", &self.key)
            .field("mode", &self.mode)
            .finish()
    }
}

thread_local! {
    /// How many times this thread has re-read a store's refs and segment indexes (LH-4.3).
    ///
    /// A reload reads every segment's index, so "did this read reload?" is a real cost question
    /// and not a curiosity: the point of `refresh`'s cheap check is that an unchanged store is
    /// not re-indexed on every read command, and only a count can show that it is not.
    ///
    /// Per thread rather than process-wide, so an exact assertion does not have to share a
    /// counter with whatever else the parallel test harness is doing.
    static RELOADS: Cell<u64> = const { Cell::new(0) };
}

/// How many reloads this thread has done. Take it before and after, and the difference is what
/// an operation cost.
pub fn reloads() -> u64 {
    RELOADS.with(Cell::get)
}

/// Whether this error is one a handle that has fallen behind would explain (LH-4.3).
///
/// Three shapes, and each is a thing a writer did after this handle last looked:
/// - it published a segment and moved a ref into it, so the ref names an object not indexed here;
/// - the same, seen as a ref that resolves to nothing;
/// - its GC retired a segment, so a path this handle still holds is gone.
///
/// Deliberately not every error. A corrupt object, a bad hash or a refused length are not things
/// looking again will fix, and retrying them would turn one clear failure into two.
///
/// `Io` is included whole rather than narrowed to `NotFound`, because `LgError::Io` keeps only the
/// message and not the `io::ErrorKind`, and matching on the text of an OS error is not something
/// to build correctness on. Including it is the safe direction: the overwhelmingly common I/O
/// failure during a reader's read *is* a file the writer has moved, and a real disk error fails
/// the same way the second time, so the cost of being wrong here is one wasted reload.
fn stale_explains(why: &LgError) -> bool {
    matches!(
        why,
        LgError::MissingObject(_)
            | LgError::DanglingRef { .. }
            | LgError::NotFound(_)
            | LgError::Io(_)
    )
}

/// Reads a file that must be exactly right. Missing is `None`; unreadable content is an error,
/// never "empty". When the writer finds it damaged (not merely newer), a copy goes to
/// `quarantine/` -- the original stays where it is, so every later open fails the same way
/// until someone decides, and nothing is lost.
fn read_strict<T>(
    path: &Path,
    quarantine: Option<&Path>,
    parse: impl Fn(&str) -> Result<T>,
) -> Result<Option<T>> {
    // LH-4.3: a point where a test may let a writer move, just before this file is read.
    //
    // The ordering `open` and `reload` depend on is a race, and a race cannot be tested by running
    // its two halves one after the other: both orders then see the same final state. A test needs
    // to act *inside* one of the two reads, and this is the hook that lets it.
    //
    // Deliberately before the read and not after it, unlike `scan.rs`'s use of the same hook: a
    // writer that moves after the bytes are in hand cannot affect them, so firing afterwards would
    // make the wrong order look correct. (It did: the first version of this passed with the reads
    // reversed.) Compiled away entirely without the `fault-injection` feature.
    crate::fault::read_hook::run(path, 0);
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let parsed = std::str::from_utf8(&bytes)
        .map_err(|_| LgError::InvalidFormat(format!("{} is not UTF-8", path.display())))
        .and_then(&parse);
    match parsed {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            if let (Some(dir), LgError::InvalidFormat(_)) = (quarantine, &error) {
                quarantine_copy(dir, path, &bytes, "corrupt");
            }
            Err(error)
        }
    }
}

/// Copies damaged bytes aside, named by their content, so the same damage is kept once.
fn quarantine_copy(dir: &Path, original: &Path, bytes: &[u8], reason: &str) -> Option<String> {
    let digest = Sha256::digest(bytes);
    let short: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    let name = format!(
        "{}.{short}.{reason}",
        original.file_name()?.to_string_lossy()
    );
    let target = dir.join(&name);
    if !target.exists() {
        fs::create_dir_all(dir).ok()?;
        fs::write(&target, bytes).ok()?;
    }
    Some(name)
}

fn new_folder_id(resource_id: &str, index: usize) -> String {
    let digest = Sha256::digest(
        format!(
            "{resource_id}\0{index}\0{}\0{}",
            now_millis(),
            std::process::id()
        )
        .as_bytes(),
    );
    let hex: String = digest.iter().take(6).map(|b| format!("{b:02x}")).collect();
    format!("f-{hex}")
}

impl Repository {
    /// Opens `spec`'s store under `base`, creating it on first use. The first process to open
    /// a store is its writer; while it holds it, others open it read-only. A store that belongs
    /// to another workspace, is damaged, or was written by a newer Yavin is refused -- never
    /// recreated, reset or read as empty.
    pub fn open(base: &Path, spec: &WorkspaceSpec, options: OpenOptions) -> Result<Repository> {
        let key = spec.key();
        let dir = base.join(&key);
        fs::create_dir_all(&dir)?;
        let (mode, lock) = if options.read_only {
            (Mode::ReadOnly(ReadOnlyReason::Requested), None)
        } else {
            let lock = FileOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.join("repo.lock"))?;
            match lock.try_lock() {
                Ok(()) => (Mode::Writer, Some(lock)),
                Err(std::fs::TryLockError::WouldBlock) => {
                    (Mode::ReadOnly(ReadOnlyReason::HeldByOtherProcess), None)
                }
                Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
            }
        };
        let writer = mode == Mode::Writer;
        let quarantine = dir.join("quarantine");
        let quarantine_dir = writer.then_some(quarantine.as_path());
        let mut findings = Vec::new();

        // Only the writer may clean up, and it is the only process that could have left these.
        if writer {
            // Every folder this crate writes durably into, not only the segment folder
            // (LH-6.4): `gc/journal.json` and the scan caches are written the same way and
            // leave the same temporaries behind when the process dies mid-write.
            //
            // `gc/` and `cache/` hold live files too, so this stays suffix-matched -- the
            // sweep removes only names this crate itself produced (`.<name>.<pid>-<n>`
            // ending in the temp suffix) and never a file it merely found there.
            let removed: usize = TEMP_FOLDERS
                .iter()
                .map(|at| sweep_stale_temps(&dir.join(at), Duration::ZERO))
                .sum::<usize>()
                + sweep_stale_temps(&dir, Duration::ZERO);
            if removed > 0 {
                findings.push(Finding::StaleTempsRemoved { count: removed });
            }
        }

        let meta_path = dir.join("workspace.json");
        let refs_path = dir.join("refs.json");
        let log_path = dir.join("logs").join("refs.log");
        let objects_dir = dir.join("objects");
        let has_data = refs_path.exists()
            || log_path.exists()
            || fs::read_dir(&objects_dir)
                .map(|mut entries| entries.next().is_some())
                .unwrap_or(false);

        let meta =
            match read_strict(&meta_path, quarantine_dir, WorkspaceMeta::parse)? {
                Some(meta) => {
                    if meta.workspace_id != spec.workspace_id {
                        return Err(LgError::WorkspaceMismatch {
                            stored: meta.workspace_id,
                            expected: spec.workspace_id.clone(),
                        });
                    }
                    let stored: HashSet<&str> = meta
                        .folders
                        .iter()
                        .map(|f| f.resource_id.as_str())
                        .collect();
                    let wanted: HashSet<&str> = spec
                        .folders
                        .iter()
                        .map(|f| f.resource_id.as_str())
                        .collect();
                    if stored != wanted {
                        return Err(LgError::WorkspaceMismatch {
                            stored: meta.workspace_id,
                            expected: spec.workspace_id.clone(),
                        });
                    }
                    meta
                }
                None if has_data => return Err(LgError::RecoveryRequired(
                    "workspace.json is missing but the store has data; it is not recreated over it"
                        .into(),
                )),
                None if !writer => {
                    return Err(LgError::RecoveryRequired(
                        "the store has not been created yet and this handle is read-only".into(),
                    ))
                }
                None => {
                    let meta = WorkspaceMeta {
                        format: FORMAT_VERSION,
                        created_ms: now_millis() as u64,
                        workspace: spec.hash_id(),
                        workspace_id: spec.workspace_id.clone(),
                        folders: spec
                            .folders
                            .iter()
                            .enumerate()
                            .map(|(i, f)| FolderRecord {
                                folder_id: new_folder_id(&f.resource_id, i),
                                resource_id: f.resource_id.clone(),
                                path: f.path.clone(),
                            })
                            .collect(),
                        max_blob_bytes: DEFAULT_MAX_BLOB_BYTES,
                    };
                    write_durably(&meta_path, meta.to_json().as_bytes()).map_err(LgError::Io)?;
                    meta
                }
            };

        // LH-4.3: refs before objects, and the order is the whole point.
        //
        // A writer publishes a segment and then moves a ref into it, in that order. A reader that
        // indexed the objects first and read the refs second can catch both halves of that: an
        // object index from before the segment appeared, and a ref that points into it. Every
        // read of that ref then fails with `MissingObject`, and nothing is wrong with the store.
        //
        // Reading refs first can only go wrong in the harmless direction -- refs no newer than
        // the object index, so every ref resolves and the reader is merely a moment behind, which
        // is what a reader without a lock is anyway. This is why the store can stay single-writer
        // with no lock shared across processes.
        let refs_on_disk = read_strict(&refs_path, quarantine_dir, RefsState::parse)?;
        let (odb, segment_findings) = ObjectDb::load(&objects_dir, quarantine_dir)?;
        findings.extend(segment_findings);

        let refs = match refs_on_disk {
            Some(refs) => refs,
            None => {
                // Only a store that never got past creation has no refs: anything else lost
                // them, and inventing an empty history over existing data is refused.
                if log_path.exists() || odb.object_count() > 0 {
                    return Err(LgError::RecoveryRequired(
                        "refs.json is missing but the store has history; it is not recreated"
                            .into(),
                    ));
                }
                let initial = RefsState::initial();
                if writer {
                    write_durably(&refs_path, initial.to_json().as_bytes()).map_err(LgError::Io)?;
                }
                initial
            }
        };

        let mut repository = Repository {
            // What the open just read, so the first read after it does not reload for nothing.
            seen: (
                refs.revision,
                fs::metadata(&objects_dir).and_then(|m| m.modified()).ok(),
            ),
            dir,
            key,
            mode,
            _lock: lock,
            meta,
            odb,
            refs,
            reflog_revision: 0,
            reflog_damaged: false,
            metadata_limit: MAX_METADATA_OBJECT,
            findings,
        };
        repository.reconcile_reflog(&quarantine)?;
        repository.findings.extend(repository.dangling_refs());
        // LH-3.3: the open reports rather than refuses, like `integrity` and unlike the GC entry
        // points. A store whose GC journal cannot be read still has to be openable -- that is how
        // somebody gets to the panel that tells them to repair it -- but it must not open
        // *quietly*, because an interrupted collection it cannot see is exactly the state where
        // the next purge would destroy the rolled-back-from copies. So the unreadable journal
        // becomes a finding of its own, with the stage named as what it is.
        match crate::gc::interrupted(&repository.dir) {
            Ok(Some(journal)) => repository.findings.push(Finding::InterruptedGc {
                id: journal.id,
                stage: format!("{:?}", journal.stage),
            }),
            Ok(None) => {}
            Err(why) => repository.findings.push(Finding::InterruptedGc {
                id: 0,
                stage: format!("unreadable journal: {why}"),
            }),
        }
        Ok(repository)
    }

    /// Revisions this store knows were never applied, from the reconciliation at open and from
    /// any failure since (LH-2.2).
    ///
    /// The reflog's own `Aborted` markers say the same thing and outlive the session; this
    /// covers the window before one could be written -- a `refs.json` write that failed *and*
    /// whose batch could be neither cut back nor marked. Without it, a checkpoint that was
    /// never recorded is offered for the rest of the session.
    pub fn unapplied_revisions(&self) -> HashSet<u64> {
        self.findings
            .iter()
            .filter_map(|finding| match finding {
                Finding::InterruptedRefUpdate { revision, .. } => Some(*revision),
                _ => None,
            })
            .collect()
    }

    /// Appends to the reflog, and refuses once an append has been left unfinished (LH-2.1).
    ///
    /// Returns the length the log had before this batch, so the caller can cut the batch back
    /// out if a later step fails.
    fn append_reflog(&mut self, records: &[ReflogRecord]) -> Result<u64> {
        if self.reflog_damaged {
            return Err(LgError::RecoveryRequired(
                "the history log was left unfinished earlier in this session".into(),
            ));
        }
        match reflog::append(&self.log_path(), records) {
            Err(error @ LgError::ReflogDamaged { .. }) => {
                self.reflog_damaged = true;
                Err(error)
            }
            other => other,
        }
    }

    /// Compares the reflog with `refs.json` after a possible crash. An update the reflog has
    /// and `refs.json` does not was never applied: it is reported and marked aborted, never
    /// completed. A half-written last line is copied aside and removed.
    fn reconcile_reflog(&mut self, quarantine: &Path) -> Result<()> {
        let log_path = self.log_path();
        // The tolerant read (LH-2.2): refusing the open because of one bad line in the middle
        // of the log would make the user's whole history unavailable, which is a worse answer
        // than reporting what could not be read. A version from a newer Yavin is still a
        // refusal -- that is not damage and must not be guessed at.
        let (mut read, repairs) = reflog::read_repairing(&log_path)?;
        let writer = self.mode == Mode::Writer;
        if !repairs.is_empty() {
            // The log as it was goes to `quarantine/` before anything is rewritten, exactly as
            // the torn-tail path does, so a repair is never the only copy of what was there.
            let mut quarantined = None;
            if writer {
                let bytes = fs::read(&log_path)?;
                quarantined = quarantine_copy(quarantine, &log_path, &bytes, "repaired");
                let rewritten: String = read.records.iter().map(ReflogRecord::to_line).collect();
                write_durably(&log_path, rewritten.as_bytes()).map_err(LgError::Io)?;
                read.complete_len = rewritten.len() as u64;
                read.torn = false;
            }
            self.findings.extend(repairs);
            if writer {
                self.findings.push(Finding::ReflogRewritten { quarantined });
            }
        }
        if read.torn {
            let mut quarantined = None;
            if writer {
                let bytes = fs::read(&log_path)?;
                quarantined = quarantine_copy(quarantine, &log_path, &bytes, "torn");
                let file = FileOptions::new().write(true).open(&log_path)?;
                file.set_len(read.complete_len)?;
                file.sync_data()?;
                read.torn = false;
            }
            self.findings.push(Finding::TornReflog { quarantined });
        }
        let aborted: HashSet<u64> = read
            .records
            .iter()
            .filter_map(|record| match record {
                ReflogRecord::Aborted { revision, .. } => Some(*revision),
                _ => None,
            })
            .collect();
        let highest = read
            .records
            .iter()
            .map(ReflogRecord::revision)
            .max()
            .unwrap_or(0);
        self.reflog_revision = highest;
        let mut interrupted: BTreeMap<u64, Vec<InterruptedUpdate>> = BTreeMap::new();
        for record in &read.records {
            if let ReflogRecord::Update {
                revision,
                name,
                old,
                new,
                ..
            } = record
            {
                if *revision > self.refs.revision {
                    interrupted
                        .entry(*revision)
                        .or_default()
                        .push(InterruptedUpdate {
                            name: name.clone(),
                            old: old.clone(),
                            new: new.clone(),
                        });
                }
            }
        }
        // The case a revision comparison cannot see (LH-2.2): an update that failed, and then a
        // *later* update succeeded and raised `refs.revision` past it. Its revision is no
        // longer above the current one, so the test above lets it through as applied, and the
        // checkpoint list offers a commit that was never recorded.
        //
        // Found by replaying in revision order: for each ref, the last update of it that the
        // log holds is what `refs.json` should say. Where it does not, that update never
        // happened. Only the last one per ref is judged -- an earlier value being gone is what
        // a later update of the same ref is *for*.
        let mut last_per_ref: BTreeMap<&str, (u64, &Option<String>)> = BTreeMap::new();
        for record in &read.records {
            if let ReflogRecord::Update {
                revision,
                name,
                new,
                ..
            } = record
            {
                if !aborted.contains(revision) {
                    last_per_ref.insert(name.as_str(), (*revision, new));
                }
            }
        }
        for (name, (revision, new)) in last_per_ref {
            if revision > self.refs.revision || interrupted.contains_key(&revision) {
                continue;
            }
            let held = if name == "HEAD" {
                Some(self.refs.head.describe())
            } else {
                RefName::new(name)
                    .ok()
                    .and_then(|parsed| self.refs.refs.get(&parsed).map(ObjectId::to_hex))
            };
            if held.as_ref() != new.as_ref() {
                interrupted
                    .entry(revision)
                    .or_default()
                    .push(InterruptedUpdate {
                        name: name.to_string(),
                        old: held,
                        new: new.clone(),
                    });
            }
        }
        let mut markers = Vec::new();
        for (revision, updates) in interrupted {
            if !aborted.contains(&revision) {
                markers.push(ReflogRecord::Aborted {
                    revision,
                    ms: now_millis() as u64,
                });
            }
            self.findings
                .push(Finding::InterruptedRefUpdate { revision, updates });
        }
        if writer && !markers.is_empty() {
            // Through the same gate as every other append, so a store that cannot write its
            // log says so at open rather than at the first commit.
            self.append_reflog(&markers)?;
        }
        let applied = read
            .records
            .iter()
            .filter(|record| matches!(record, ReflogRecord::Update { .. }))
            .map(ReflogRecord::revision)
            .filter(|revision| !aborted.contains(revision) && *revision <= self.refs.revision)
            .max()
            .unwrap_or(0);
        if self.refs.revision > applied && self.refs.revision > 0 {
            self.findings.push(Finding::ReflogBehind {
                refs: self.refs.revision,
                reflog: applied,
            });
        }
        Ok(())
    }

    fn dangling_refs(&self) -> Vec<Finding> {
        let mut found = Vec::new();
        for (name, id) in &self.refs.refs {
            if !self.odb.contains(id) {
                found.push(Finding::DanglingRef {
                    name: name.as_str().into(),
                    id: id.to_hex(),
                });
            }
        }
        if let Head::Detached(id) = &self.refs.head {
            if !self.odb.contains(id) {
                found.push(Finding::DanglingRef {
                    name: "HEAD".into(),
                    id: id.to_hex(),
                });
            }
        }
        found
    }

    fn log_path(&self) -> PathBuf {
        self.dir.join("logs").join("refs.log")
    }

    fn require_writer(&self) -> Result<()> {
        match self.mode {
            Mode::Writer => Ok(()),
            Mode::ReadOnly(_) => Err(LgError::ReadOnly),
        }
    }

    // --- Reading ---------------------------------------------------------------------------

    /// `cache/`: disposable data a later open may use to go faster (the snapshot scan cache).
    /// Nothing in it is ever needed for correctness.
    pub fn cache_dir(&self) -> PathBuf {
        self.dir.join("cache")
    }

    /// Every temporary of this crate's own making still lying about in the store, by path
    /// relative to it -- for tests, which assert that a failed operation left none.
    ///
    /// It looks for exactly what the sweep removes, so a test that passes here is a test about
    /// the sweep and not about a second idea of what a temporary is.
    pub fn stray_temporaries(&self) -> Vec<String> {
        let mut found = Vec::new();
        for at in std::iter::once("").chain(TEMP_FOLDERS) {
            let folder = if at.is_empty() {
                self.dir.clone()
            } else {
                self.dir.join(at)
            };
            let Ok(entries) = fs::read_dir(&folder) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') && name.ends_with(TEMP_SUFFIX) {
                    found.push(if at.is_empty() {
                        name
                    } else {
                        format!("{at}/{name}")
                    });
                }
            }
        }
        found.sort();
        found
    }

    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn meta(&self) -> &WorkspaceMeta {
        &self.meta
    }

    pub fn refs(&self) -> &RefsState {
        &self.refs
    }

    pub fn findings(&self) -> &[Finding] {
        &self.findings
    }

    pub fn object_count(&self) -> usize {
        self.odb.object_count()
    }

    pub fn segment_count(&self) -> usize {
        self.odb.segment_count()
    }

    pub fn storage_bytes(&self) -> u64 {
        self.odb.storage_bytes()
    }

    pub fn contains(&self, id: &ObjectId) -> bool {
        self.odb.contains(id)
    }

    /// Any object except a blob, decoded (blobs can be large: use `read_blob`).
    pub fn object(&self, id: &ObjectId) -> Result<Object> {
        let (kind, bytes) = self.odb.read(id, MAX_METADATA_OBJECT)?;
        Ok(match kind {
            ObjectKind::Blob => Object::Blob(bytes),
            ObjectKind::Tree => Object::Tree(Tree::decode(&bytes)?),
            ObjectKind::Root => Object::Root(Root::decode(&bytes)?),
            ObjectKind::Commit => Object::Commit(Box::new(Commit::decode(&bytes)?)),
        })
    }

    fn expect_kind(&self, id: &ObjectId, expected: ObjectKind) -> Result<()> {
        match self.odb.kind_of(id) {
            None => Err(LgError::MissingObject(*id)),
            Some(kind) if kind == expected => Ok(()),
            Some(kind) => Err(LgError::WrongKind {
                id: *id,
                expected: expected.name(),
                found: kind.name(),
            }),
        }
    }

    pub fn read_tree(&self, id: &ObjectId) -> Result<Tree> {
        self.expect_kind(id, ObjectKind::Tree)?;
        match self.object(id)? {
            Object::Tree(tree) => Ok(tree),
            _ => unreachable!("checked kind"),
        }
    }

    pub fn read_root(&self, id: &ObjectId) -> Result<Root> {
        self.expect_kind(id, ObjectKind::Root)?;
        match self.object(id)? {
            Object::Root(root) => Ok(root),
            _ => unreachable!("checked kind"),
        }
    }

    pub fn read_commit(&self, id: &ObjectId) -> Result<Commit> {
        self.expect_kind(id, ObjectKind::Commit)?;
        match self.object(id)? {
            Object::Commit(commit) => Ok(*commit),
            _ => unreachable!("checked kind"),
        }
    }

    /// A blob's bytes, refused over `max_len`.
    /// An object's payload length, from its segment's entry header -- without reading the
    /// payload. `None` if the store does not have it (LH-5.2).
    pub fn object_size(&self, id: &ObjectId) -> Option<u64> {
        self.odb.info(id).ok().map(|(_, len)| len)
    }

    pub fn read_blob(&self, id: &ObjectId, max_len: u64) -> Result<Vec<u8>> {
        self.expect_kind(id, ObjectKind::Blob)?;
        Ok(self.odb.read(id, max_len)?.1)
    }

    /// A file entry's content: its blob, or `ContentUnavailable` for a file that was hashed but
    /// deliberately not stored -- never "missing", never empty.
    pub fn read_file(&self, kind: &EntryKind, id: &ObjectId, max_len: u64) -> Result<Vec<u8>> {
        if let EntryKind::File {
            stored: Stored::No { .. },
            ..
        } = kind
        {
            return Err(LgError::ContentUnavailable(*id));
        }
        self.read_blob(id, max_len)
    }

    /// Streams a blob into `out`, 64 KiB at a time, checking it at the end.
    pub fn stream_blob(&self, id: &ObjectId, out: &mut impl std::io::Write) -> Result<u64> {
        self.expect_kind(id, ObjectKind::Blob)?;
        self.odb.stream(id, out)
    }

    /// A blob's size and whether it looks binary (a NUL in its first 8 KiB, the rule the
    /// editor's own file reading uses).
    /// An object's kind and size, from the segment index (nothing is read or hashed).
    pub fn object_info(&self, id: &ObjectId) -> Result<(ObjectKind, u64)> {
        self.odb.info(id)
    }

    pub fn blob_info(&self, id: &ObjectId) -> Result<(u64, bool)> {
        self.expect_kind(id, ObjectKind::Blob)?;
        let (_, size) = self.odb.info(id)?;
        let mut head = PrefixWriter {
            bytes: Vec::new(),
            limit: 8192,
        };
        // Streams the whole blob to check its hash, keeping only the first 8 KiB.
        self.odb.stream(id, &mut head)?;
        Ok((size, head.bytes.contains(&0)))
    }

    pub fn reflog(&self) -> Result<Vec<ReflogRecord>> {
        Ok(reflog::read(&self.log_path())?.records)
    }

    /// What this handle would have to re-read to be current: the refs revision on disk and the
    /// objects directory's change stamp (LH-4.3).
    ///
    /// Both, because they answer different questions. A writer that moves a ref bumps the
    /// revision, so that catches ordinary commits cheaply -- one small file, not every segment
    /// index. But GC publishes a segment and retires others without necessarily touching a ref,
    /// and the directory's modification time is what notices that.
    ///
    /// The stamp is a heuristic and is treated as one: a filesystem with timestamps too coarse to
    /// notice a change within one tick will miss it here, which is why a read that then fails
    /// because a segment is gone retries once (see `with_fresh`). The cheap check is an
    /// optimisation; the retry is the correctness.
    fn stamp(&self) -> (u64, Option<std::time::SystemTime>) {
        let revision = read_strict(&self.dir.join("refs.json"), None, RefsState::parse)
            .ok()
            .flatten()
            .map(|refs| refs.revision)
            .unwrap_or(self.refs.revision);
        let published = fs::metadata(self.dir.join("objects"))
            .and_then(|m| m.modified())
            .ok();
        (revision, published)
    }

    /// Re-reads refs and segments only if the store has changed since this handle last looked,
    /// and answers whether it did (LH-4.3).
    ///
    /// A writer never reloads: it holds the lock, so nothing changes underneath it, and re-reading
    /// would at best waste the work and at worst pick up a half-published state it is itself in
    /// the middle of writing.
    pub fn refresh(&mut self) -> Result<bool> {
        if self.mode == Mode::Writer {
            return Ok(false);
        }
        let now = self.stamp();
        if now == self.seen {
            return Ok(false);
        }
        self.reload()?;
        self.seen = now;
        Ok(true)
    }

    /// Runs a read, and if it fails in a way a stale handle explains, reloads once and runs it
    /// again (LH-4.3).
    ///
    /// The retry is the backstop behind `refresh`'s cheap check, and it is what makes the whole
    /// arrangement correct rather than merely usually right: whatever the directory stamp missed,
    /// a ref pointing at an object this handle has not indexed, or a segment the writer's GC
    /// retired out from under it, both show up as a failed read and both are fixed by looking
    /// again.
    ///
    /// Once, and only for a reader. A writer holds the lock, so the same failure there is real
    /// corruption, and retrying would turn a diagnosis into a loop.
    pub fn with_fresh<T>(&mut self, mut read: impl FnMut(&Repository) -> Result<T>) -> Result<T> {
        match read(self) {
            Err(why) if self.mode != Mode::Writer && stale_explains(&why) => {
                self.reload()?;
                self.seen = self.stamp();
                read(self)
            }
            other => other,
        }
    }

    /// Re-reads refs and segments: how a read-only handle sees what the writer published.
    ///
    /// Refs first, then objects, for the reason `open` gives at length: the other order can leave
    /// a reader holding a ref that points into a segment it has not indexed (LH-4.3).
    pub fn reload(&mut self) -> Result<()> {
        RELOADS.with(|n| n.set(n.get().saturating_add(1)));
        let quarantine = self.dir.join("quarantine");
        let writer = self.mode == Mode::Writer;
        let refs = read_strict(&self.dir.join("refs.json"), None, RefsState::parse)?
            .ok_or_else(|| LgError::RecoveryRequired("refs.json disappeared".into()))?;
        let (odb, _) = ObjectDb::load(
            &self.dir.join("objects"),
            writer.then_some(quarantine.as_path()),
        )?;
        self.odb = odb;
        self.refs = refs;
        Ok(())
    }

    /// The store's own folder (GC keeps its journal and quarantine there).
    pub(crate) fn store_dir(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn odb(&self) -> &ObjectDb {
        &self.odb
    }

    pub(crate) fn is_writer(&self) -> bool {
        self.mode == Mode::Writer
    }

    /// GC: writes `ids` (each read and re-hashed from where it is now) into one new segment,
    /// published in `objects/` beside the old ones -- deliberately not deduplicated against
    /// the store, whose copies are about to be retired. Nothing else changes. Returns the new
    /// segment's name (none: nothing to copy).
    pub(crate) fn copy_objects(&mut self, ids: &[ObjectId]) -> Result<Option<String>> {
        self.require_writer()?;
        if ids.is_empty() {
            return Ok(None);
        }
        let mut writer = SegmentWriter::create(&self.dir.join("tmp"))?;
        let copied = self.odb.read_each(ids, |_, kind, bytes| {
            writer.put(kind, &bytes)?;
            Ok(())
        });
        if let Err(error) = copied {
            writer.abandon();
            return Err(error);
        }
        let name = self.odb.next_segment_name();
        let objects_dir = self.odb.objects_dir().to_path_buf();
        let records = writer.finish(&objects_dir, &name)?;
        self.odb.publish(objects_dir.join(&name), &records);
        Ok(Some(name))
    }

    /// GC: moves segments (by name) from `objects/` into `into`, then re-indexes the store.
    /// Nothing is deleted. A segment already moved (a retried step) is skipped.
    pub(crate) fn move_segments(
        &mut self,
        names: &[String],
        from: &Path,
        into: &Path,
    ) -> Result<()> {
        self.require_writer()?;
        fs::create_dir_all(into)?;
        for name in names {
            let source = from.join(name);
            if source.exists() {
                fs::rename(&source, into.join(name))?;
            }
        }
        self.reload_objects()
    }

    /// Re-indexes the segments, for the test that a reload keeps what it found (LH-4.1).
    ///
    /// The real callers are inside the crate (GC moves segments and re-indexes afterwards);
    /// this is the same call from a test, behind `fault-injection` so no shipped build has it.
    #[cfg(any(test, feature = "fault-injection"))]
    pub fn reload_objects_for_test(&mut self) -> Result<()> {
        self.reload_objects()
    }

    /// Re-indexes the segments only.
    ///
    /// Anything it finds is kept (LH-4.1): a reload that quarantines a segment used to discard
    /// the finding, so a GC step could take a segment away and the command that ran it would
    /// report success with nothing said.
    pub(crate) fn reload_objects(&mut self) -> Result<()> {
        let quarantine = self.dir.join("quarantine");
        let writer = self.mode == Mode::Writer;
        let (odb, findings) = ObjectDb::load(
            &self.dir.join("objects"),
            writer.then_some(quarantine.as_path()),
        )?;
        self.odb = odb;
        self.findings.extend(findings);
        Ok(())
    }

    // --- Writing ---------------------------------------------------------------------------

    /// Starts a write transaction: its objects go into one new segment, published by
    /// `WriteTxn::commit` and visible only after it.
    /// Lowers the metadata limit for the rest of this handle's life, so a test can reach the
    /// refusal without writing a directory of a quarter of a million files.
    ///
    /// Only the limit moves: the refusal, the error it returns and the scan's handling of it
    /// are the production ones, which is the point.
    #[cfg(any(test, feature = "fault-injection"))]
    pub fn limit_metadata_for_test(&mut self, bytes: u64) {
        self.metadata_limit = bytes;
    }

    pub fn begin_write(&mut self) -> Result<WriteTxn<'_>> {
        self.require_writer()?;
        let metadata_limit = self.metadata_limit;
        Ok(WriteTxn {
            repo: self,
            segment: None,
            metadata_limit,
        })
    }

    /// Moves refs (and optionally HEAD) together, as one atomic step, if they are still what
    /// the caller last saw: `expected_revision` must be the current revision and every
    /// `expected` value must match. Every new target must already be durably stored. The
    /// reflog records the change before `refs.json` does. Returns the new revision.
    pub fn update_refs(
        &mut self,
        expected_revision: u64,
        updates: &[RefUpdate],
        head: Option<Head>,
        op: &str,
        reason: &str,
    ) -> Result<u64> {
        self.require_writer()?;
        if expected_revision != self.refs.revision {
            return Err(LgError::StaleRevision {
                expected: expected_revision,
                found: self.refs.revision,
            });
        }
        let mut next = self.refs.clone();
        let mut seen = HashSet::new();
        for update in updates {
            if !seen.insert(update.name.clone()) {
                return Err(LgError::InvalidName(format!(
                    "{} is updated twice in one step",
                    update.name.as_str()
                )));
            }
            let current = self.refs.refs.get(&update.name).copied();
            if current != update.expected {
                return Err(LgError::RefConflict {
                    name: update.name.as_str().into(),
                    expected: update.expected,
                    found: current,
                });
            }
            match update.new {
                Some(id) => {
                    if !self.odb.contains(&id) {
                        return Err(LgError::MissingObject(id));
                    }
                    if current.is_none() {
                        let folded = update.name.as_str().to_lowercase();
                        if next
                            .refs
                            .keys()
                            .any(|name| name.as_str().to_lowercase() == folded)
                        {
                            return Err(LgError::InvalidName(format!(
                                "{} differs only in case from an existing ref",
                                update.name.as_str()
                            )));
                        }
                    }
                    next.refs.insert(update.name.clone(), id);
                }
                None => {
                    next.refs.remove(&update.name);
                }
            }
        }
        if let Some(Head::Detached(id)) = &head {
            if !self.odb.contains(id) {
                return Err(LgError::MissingObject(*id));
            }
        }
        let revision = self.refs.revision.max(self.reflog_revision) + 1;
        let ms = now_millis() as u64;
        let mut records: Vec<ReflogRecord> = updates
            .iter()
            .map(|update| ReflogRecord::Update {
                revision,
                name: update.name.as_str().into(),
                old: hex(&update.expected),
                new: hex(&update.new),
                ms,
                op: op.into(),
                reason: reason.into(),
            })
            .collect();
        if let Some(head) = &head {
            records.push(ReflogRecord::Update {
                revision,
                name: "HEAD".into(),
                old: Some(self.refs.head.describe()),
                new: Some(head.describe()),
                ms,
                op: op.into(),
                reason: reason.into(),
            });
            next.head = head.clone();
        }
        next.revision = revision;
        let before = self.append_reflog(&records)?;
        self.reflog_revision = revision;
        let written = fault::failed(FaultPoint::RefsWrite)
            .map_err(|error| error.to_string())
            .and_then(|()| write_durably(&self.dir.join("refs.json"), next.to_json().as_bytes()));
        if let Err(error) = written {
            // The log says this revision happened and `refs.json` does not (LH-2.2). Left
            // alone, the next open reads an applied update of something nobody did, so the
            // batch is cut back out -- or, failing that, marked aborted.
            let outcome = reflog::undo_batch(&self.log_path(), before, revision, ms);
            if outcome == reflog::UndoOutcome::CutBack {
                self.reflog_revision = self.refs.revision;
            }
            if outcome == reflog::UndoOutcome::Neither {
                self.findings.push(Finding::InterruptedRefUpdate {
                    revision,
                    updates: records
                        .iter()
                        .filter_map(|record| match record {
                            ReflogRecord::Update { name, old, new, .. } => {
                                Some(InterruptedUpdate {
                                    name: name.clone(),
                                    old: old.clone(),
                                    new: new.clone(),
                                })
                            }
                            ReflogRecord::Aborted { .. } => None,
                        })
                        .collect(),
                });
            }
            // The original failure is what the caller hears: the undo is the cleanup, not the
            // news.
            return Err(LgError::Io(error));
        }
        fault::hit(FaultPoint::RefsWritten);
        self.refs = next;
        Ok(revision)
    }

    /// Checks the store. `quick`: every ref's target exists. `full`: also re-hashes every
    /// object and walks everything reachable from the refs and HEAD, reporting what is missing
    /// (files hashed but deliberately not stored are expected to be absent).
    pub fn verify(&self, full: bool) -> Vec<Finding> {
        let mut findings = self.dangling_refs();
        if !full {
            return findings;
        }
        for id in self.odb.ids() {
            if let Err(error) = self.odb.stream(id, &mut std::io::sink()) {
                findings.push(Finding::CorruptObject {
                    id: id.to_hex(),
                    detail: error.to_string(),
                });
            }
        }
        let mut seen = HashSet::new();
        let mut stack: Vec<(ObjectId, ObjectKind, String)> = Vec::new();
        for (name, id) in &self.refs.refs {
            stack.push((*id, ObjectKind::Commit, name.as_str().into()));
        }
        if let Head::Detached(id) = &self.refs.head {
            stack.push((*id, ObjectKind::Commit, "HEAD".into()));
        }
        while let Some((id, kind, from)) = stack.pop() {
            if !seen.insert(id) {
                continue;
            }
            if !self.odb.contains(&id) {
                findings.push(Finding::MissingObject {
                    id: id.to_hex(),
                    from,
                });
                continue;
            }
            let here = format!("{} {}", kind.name(), id);
            match self.object_quietly(&id) {
                Some(Object::Commit(commit)) => {
                    stack.push((commit.root, ObjectKind::Root, here.clone()));
                    if let Some(disk) = commit.disk_root {
                        stack.push((disk, ObjectKind::Root, here.clone()));
                    }
                    for parent in commit.parents {
                        stack.push((parent, ObjectKind::Commit, here.clone()));
                    }
                    for (_, id) in commit.meta_objects {
                        stack.push((id, ObjectKind::Blob, here.clone()));
                    }
                }
                Some(Object::Root(root)) => {
                    for tree in root.folders.values() {
                        stack.push((*tree, ObjectKind::Tree, here.clone()));
                    }
                }
                Some(Object::Tree(tree)) => {
                    for entry in tree.entries() {
                        match entry.kind {
                            EntryKind::Directory => {
                                stack.push((entry.id, ObjectKind::Tree, here.clone()))
                            }
                            EntryKind::File {
                                stored: Stored::No { .. },
                                ..
                            } => {}
                            _ => stack.push((entry.id, ObjectKind::Blob, here.clone())),
                        }
                    }
                }
                _ => {}
            }
        }
        findings
    }

    fn object_quietly(&self, id: &ObjectId) -> Option<Object> {
        match self.odb.kind_of(id)? {
            ObjectKind::Blob => None,
            _ => self.object(id).ok(),
        }
    }
}

struct PrefixWriter {
    bytes: Vec<u8>,
    limit: usize,
}

impl std::io::Write for PrefixWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let room = self.limit.saturating_sub(self.bytes.len());
        self.bytes.extend_from_slice(&buf[..buf.len().min(room)]);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A set of new objects, written into one segment and published together. Every object it
/// adds must refer only to objects already stored or added before it in the same transaction,
/// so nothing published can dangle.
///
/// Dropped without `commit`, nothing is published and the temporary segment is removed there
/// and then (LH-6.4). It used to be left for the next open to sweep, which is right after a
/// crash and wrong after a `?`: every early return out of a caller -- `set_paths` and the rest
/// -- left a `tmp/.seg-*` behind until the store was next opened by a writer, and a session
/// that hits many of them never reaches that open.
///
/// `Drop` rather than an abandon on each `?`, because such an audit is only correct until the
/// next early return is added.
pub struct WriteTxn<'a> {
    repo: &'a mut Repository,
    segment: Option<SegmentWriter>,
    /// The metadata limit this transaction enforces: always [`MAX_METADATA_OBJECT`] in a
    /// release build. Tests lower it, because the alternative is a directory of a quarter of a
    /// million real files.
    metadata_limit: u64,
}

impl WriteTxn<'_> {
    /// Whether the store, or this transaction, already has `id`.
    pub fn has(&self, id: &ObjectId) -> bool {
        self.repo.odb.contains(id) || self.segment.as_ref().is_some_and(|s| s.contains(id))
    }

    fn require(&self, id: &ObjectId) -> Result<()> {
        if self.has(id) {
            Ok(())
        } else {
            Err(LgError::MissingObject(*id))
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "the line above puts a writer there when there was none"
    )]
    fn segment(&mut self) -> Result<&mut SegmentWriter> {
        if self.segment.is_none() {
            self.segment = Some(SegmentWriter::create(&self.repo.dir.join("tmp"))?);
        }
        Ok(self.segment.as_mut().expect("just created"))
    }

    fn put(&mut self, kind: ObjectKind, payload: &[u8]) -> Result<ObjectId> {
        let id = hash_object(kind, payload);
        if self.has(&id) {
            return Ok(id);
        }
        self.segment()?.put(kind, payload)
    }

    /// [`WriteTxn::put`] for a tree, root or commit: the same, refusing one over
    /// [`MAX_METADATA_OBJECT`]. `detail` names what it is, for the error.
    fn put_metadata(
        &mut self,
        kind: ObjectKind,
        payload: &[u8],
        detail: impl FnOnce() -> String,
    ) -> Result<ObjectId> {
        let bytes = payload.len() as u64;
        if bytes > self.metadata_limit {
            return Err(LgError::ObjectTooLarge {
                kind: format!("{kind:?}").to_lowercase(),
                detail: detail(),
                bytes,
                limit: self.metadata_limit,
            });
        }
        self.put(kind, payload)
    }

    /// The store this transaction writes to, for reading while it is open.
    pub fn repository(&self) -> &Repository {
        self.repo
    }

    /// Stores bytes as a blob. The store itself sets no size limit; deciding what is too big to
    /// keep (and hashing it with `hash_blob_stream` instead) is the snapshot layer's job.
    pub fn put_blob(&mut self, bytes: &[u8]) -> Result<ObjectId> {
        self.put(ObjectKind::Blob, bytes)
    }

    /// Stores `len` bytes from `reader` as a blob without holding them in memory.
    pub fn put_blob_stream(&mut self, len: u64, reader: &mut impl Read) -> Result<ObjectId> {
        self.segment()?.put_stream(len, reader)
    }

    pub fn put_tree(&mut self, tree: &Tree) -> Result<ObjectId> {
        for entry in tree.entries() {
            match entry.kind {
                EntryKind::File {
                    stored: Stored::No { .. },
                    ..
                } => {}
                _ => self.require(&entry.id)?,
            }
        }
        self.put_metadata(ObjectKind::Tree, &tree.encode(), || {
            format!("a directory of {} entries", tree.entries().len())
        })
    }

    pub fn put_root(&mut self, root: &Root) -> Result<ObjectId> {
        for tree in root.folders.values() {
            self.require(tree)?;
        }
        self.put_metadata(ObjectKind::Root, &root.encode(), || {
            format!("a snapshot of {} folder(s)", root.folders.len())
        })
    }

    pub fn put_commit(&mut self, commit: &Commit) -> Result<ObjectId> {
        self.require(&commit.root)?;
        if let Some(disk) = &commit.disk_root {
            self.require(disk)?;
        }
        for id in commit.parents.iter().chain(commit.meta_objects.values()) {
            self.require(id)?;
        }
        let bytes = commit.encode()?;
        self.put_metadata(ObjectKind::Commit, &bytes, || {
            format!("the commit {:?}", commit.message)
        })
    }

    /// Publishes the transaction's objects: synced, then renamed into `objects/`. Refs may
    /// point at them only after this returns.
    pub fn commit(mut self) -> Result<()> {
        // Taken, not borrowed: this is also what tells `Drop` the segment is spoken for, so an
        // error from `finish` below cannot make the drop remove a file it has already renamed.
        let Some(segment) = self.segment.take() else {
            return Ok(());
        };
        if segment.is_empty() {
            segment.abandon();
            return Ok(());
        }
        let name = self.repo.odb.next_segment_name();
        let objects_dir = self.repo.odb.objects_dir().to_path_buf();
        let records = segment.finish(&objects_dir, &name)?;
        self.repo.odb.publish(objects_dir.join(name), &records);
        Ok(())
    }

    /// Discards everything added: nothing is published, and the temporary is removed now.
    pub fn abandon(mut self) {
        if let Some(segment) = self.segment.take() {
            segment.abandon();
        }
    }
}

impl Drop for WriteTxn<'_> {
    /// Removes the temporary segment unless it has been spoken for.
    ///
    /// No `finished` flag: `commit` and `abandon` both take the segment out, so there is
    /// nothing here for them to switch off, and a flag would be a branch no test could tell
    /// apart from this. What this does rely on is that every path which hands the segment
    /// somewhere else takes it out of `self` -- keep it that way.
    fn drop(&mut self) {
        if let Some(segment) = self.segment.take() {
            segment.abandon();
        }
    }
}
