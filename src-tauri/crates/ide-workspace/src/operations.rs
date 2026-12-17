//! Yavin's own filesystem operations, as the watcher needs to know them.
//!
//! One logical action -- a save, a copy, a Git switch -- is one operation, however many
//! filesystem effects it has: a save writes a temporary file and renames it over the target, a
//! create may make the folders above the file first, a copy writes a whole tree. The operation
//! is begun before anything touches the disk, every effect it will have is registered against
//! it as an `Expectation`, and it ends completed or failed. When the watcher reports a change,
//! `ExpectedWrites::attribute` credits it to the operation whose expectation the disk -- read
//! at that moment -- satisfies.
//!
//! Nothing is ever credited by timing or by path alone. A change is Yavin's only if the disk
//! is in the state the operation said it would leave: the bytes it wrote, the folder it made,
//! the file it copied, the index Git checked out. Another program writing something else to the
//! same path, even while the operation runs, is reported as external. There is no "ignore this
//! path for a while".
//!
//! Attribution grants nothing: every operation is still checked by the command that performs
//! it. And an operation that fails is forgotten at once, so its expectations cannot account for
//! anything that happens afterwards.

use crate::git_harden::{self, HARDENING};
use crate::process::capture_within;
use crate::resource_events::{ChangeKind, ResourceChange};
use std::collections::{HashSet, VecDeque};
use std::hash::{DefaultHasher, Hasher};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A completed operation is forgotten this long after it finished. Only memory is at stake:
/// matching is by disk state, so keeping one longer could not hide a change, and dropping one
/// earlier could only leave a Yavin change unattributed.
const COMPLETED_TTL: Duration = Duration::from_secs(10);
/// A started operation that never finished -- its thread died without the guard running --
/// is forgotten after this. Long enough for the slowest legitimate operation, a clone or a pull.
const STARTED_TTL: Duration = Duration::from_secs(30 * 60);
/// Operations held at once. Past it the oldest go, completed ones first.
const MAX_OPERATIONS: usize = 256;
/// Expectations one operation may register. Enough for a create under a new folder chain as
/// deep as anyone makes one; a tree (a copy, a checkout) is one expectation, not one per file.
const MAX_EXPECTATIONS_PER_OPERATION: usize = 64;
/// How long a `git status` asked for attribution may take before it is abandoned (and the
/// changes it was checking reported as external).
const GIT_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// However large the batch, one `git status` never gets longer than this. A burst big enough to
/// need more is one where a rescan is the better answer anyway.
const GIT_CHECK_CEILING: Duration = Duration::from_secs(120);

/// What kind of action an operation is. Kept for diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationKind {
    Save,
    CreateFile,
    CreateDirectory,
    Rename,
    Delete,
    Copy,
    Git,
    /// A Local Git restore: files, folders and links set to a historical state.
    Restore,
}

/// What an operation leaves at a path when it succeeds. Each is checked against the disk when
/// a change is reported there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expectation {
    /// A file with exactly these bytes.
    Content { size: u64, hash: u64 },
    /// A file that exists only while the operation runs -- a save's temporary file: either
    /// already gone, or holding exactly these bytes.
    Transient { size: u64, hash: u64 },
    /// A directory.
    Directory,
    /// Something: a rename's destination, or its old name after a case-only rename.
    Present,
    /// Nothing -- and, for a deletion, nothing below it either.
    Absent,
    /// A copy of `source`: the path, and anything created or written below it, holds exactly
    /// what the corresponding path under `source` holds.
    CopyOf { source: String },
    /// A Git working tree, for an operation that writes it: the path, and anything below it,
    /// is exactly what Git's index says -- as `git status` reports it.
    GitClean,
}

impl Expectation {
    pub fn content(bytes: &[u8]) -> Self {
        Expectation::Content {
            size: bytes.len() as u64,
            hash: content_hash(bytes),
        }
    }

    pub fn transient(bytes: &[u8]) -> Self {
        Expectation::Transient {
            size: bytes.len() as u64,
            hash: content_hash(bytes),
        }
    }
}

/// An identity for file content. Not cryptographic -- it only has to tell Yavin's own bytes
/// from anything else that lands at the same path, and it is always checked with the size.
fn content_hash(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    hasher.write(bytes);
    hasher.finish()
}

/// The same identity, for a file, without holding it whole (WS-4). The hasher is fed the
/// file's bytes in order, which is the same byte stream `content_hash` is given.
fn file_content_hash(path: &Path) -> Option<u64> {
    let mut hasher = DefaultHasher::new();
    crate::content::read_in_chunks(path, |chunk| hasher.write(chunk)).then(|| hasher.finish())
}

/// Whether the file at `path` holds exactly `size` bytes hashing to `hash`. Reads the file
/// only when the size already matches, and only up to `budget` bytes: a file longer than that
/// is taken at its size, for the reason recorded below.
fn has_content_within(path: &Path, size: u64, hash: u64, budget: u64) -> bool {
    if !std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() == size) {
        return false;
    }
    size > budget || file_content_hash(path) == Some(hash)
}

fn has_content(path: &Path, size: u64, hash: u64) -> bool {
    has_content_within(path, size, hash, crate::content::MAX_COMPARE_BYTES)
}

// Why a file too large to read is believed on its size alone (WS-4): attribution only labels
// a watcher event -- this change is one Yavin itself made, or it came from outside. The
// question is asked for a single path that an operation of Yavin's registered moments ago,
// and the length matches what that operation wrote. Reading two 40 GB files to be sure would
// hold every other change event behind it for minutes, and the worst a wrong guess does is
// call an outside change Yavin's own, which is a notification not shown. The opposite guess
// is the expensive one: re-reporting Yavin's own write as an outside change puts a "changed on
// disk" warning over a file the user has just saved.

fn is_absent(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

/// Whether `path` and `source` hold the same thing: both folders, or both files with the same
/// bytes -- or, past the budget, the same length.
fn same_as(path: &Path, source: &Path) -> bool {
    same_as_within(path, source, crate::content::MAX_COMPARE_BYTES)
}

fn same_as_within(path: &Path, source: &Path, budget: u64) -> bool {
    match (std::fs::metadata(path), std::fs::metadata(source)) {
        (Ok(ours), Ok(theirs)) if ours.is_dir() && theirs.is_dir() => true,
        // Compared a chunk at a time, and only so many chunks: a 3 GB duplicate used to ask
        // this thread for both files at once, and a machine without the memory ended the
        // process; reading both in full, even in chunks, held every other change event behind
        // it. Past the budget the lengths decide, which `ASSUMED_ABOVE` explains (WS-4).
        (Ok(ours), Ok(theirs)) if ours.is_file() && theirs.is_file() => matches!(
            crate::content::same_file_bytes_within(path, source, budget),
            crate::content::Sameness::Same | crate::content::Sameness::TooLarge
        ),
        _ => false,
    }
}

/// `path` relative to `folder`, per segment: `Some("")` for the folder itself, `Some("a/b")`
/// below it, `None` outside. Both are cleaned paths from one watch, so they share a spelling.
fn below(path: &str, folder: &str) -> Option<String> {
    if path == folder {
        return Some(String::new());
    }
    let rest = path.strip_prefix(folder)?;
    if folder.ends_with('/') {
        Some(rest.to_string())
    } else {
        rest.strip_prefix('/').map(str::to_string)
    }
}

/// Whether a change of this kind at `path` is what `expectation`, registered at `at`, says the
/// operation leaves. Git working trees are checked a batch at a time instead (`attribute`).
fn accounts_for(
    expectation: &Expectation,
    at: &str,
    path: &str,
    kind: ChangeKind,
    finished: bool,
) -> bool {
    // Reading a folder to copy it updates the folder's access time, which Windows reports as a
    // modification of the *source*. That is the copy's doing -- but only for folders: a file
    // under the source changing is someone else's edit, and a file added inside a source
    // folder arrives as its own creation, which is not credited here.
    if let Expectation::CopyOf { source } = expectation {
        if kind == ChangeKind::Modified && below(path, source).is_some() && Path::new(path).is_dir()
        {
            return true;
        }
    }
    let Some(rest) = below(path, at) else {
        return false;
    };
    let here = rest.is_empty();
    let disk = Path::new(path);
    match expectation {
        Expectation::Content { size, hash } => here && has_content(disk, *size, *hash),
        Expectation::Transient { size, hash } => {
            here && (is_absent(disk) || has_content(disk, *size, *hash))
        }
        Expectation::Directory => here && disk.is_dir(),
        Expectation::Present => here && !is_absent(disk),
        // A deletion below a folder the operation deleted is its too: the folder being gone is
        // exactly what it said it would leave.
        //
        // While the operation is still running, the folder is not gone *yet*, and asking the
        // disk gets a different answer depending on when the question is asked. A recursive
        // delete reports the files inside before the folders above them: the first of those
        // events is attributed while the folder still stands and the last after it has gone, so
        // the folders of a tree Yavin deleted were credited to the delete and the files in it
        // came out looking like someone else's doing (REL-5.10). A deletion inside a folder
        // this operation is in the middle of deleting is the operation's, whether the folder
        // has disappeared yet or not; once it has finished, the folder being gone is the test
        // again, so an unrelated deletion under a folder that is still there is not credited.
        Expectation::Absent => {
            (here || kind == ChangeKind::Deleted) && (!finished || is_absent(Path::new(at)))
        }
        // A copy creates and writes; it never deletes.
        Expectation::CopyOf { source } => {
            kind != ChangeKind::Deleted && {
                let source = if here {
                    source.clone()
                } else {
                    format!("{source}/{rest}")
                };
                same_as(disk, Path::new(&source))
            }
        }
        Expectation::GitClean => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OperationState {
    Started,
    Completed,
}

#[derive(Debug)]
struct Record {
    id: u64,
    kind: OperationKind,
    state: OperationState,
    expectations: Vec<(String, Expectation)>,
    started: Instant,
    finished: Option<Instant>,
}

/// The operations in flight or recently finished, and what each will leave on disk.
#[derive(Debug, Default)]
pub struct ExpectedWrites {
    operations: Mutex<VecDeque<Record>>,
    next: AtomicU64,
}

/// A running operation. Register every effect with `expect` before causing it, then `complete`
/// or `fail`. Dropped without either -- an early return, a panic -- it counts as failed, so its
/// expectations never outlive it.
#[must_use = "an operation that is dropped immediately is failed"]
pub struct Operation<'a> {
    owner: &'a ExpectedWrites,
    id: u64,
    finished: bool,
}

impl Operation<'_> {
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Registers what the operation will leave at `path` (a cleaned path). Must come before
    /// the effect: registered afterwards, the change may already have been reported.
    pub fn expect(&self, path: impl Into<String>, expectation: Expectation) {
        self.owner.add(self.id, path.into(), expectation);
    }

    pub fn complete(mut self) {
        self.finished = true;
        self.owner.finish(self.id, true);
    }

    pub fn fail(mut self) {
        self.finished = true;
        self.owner.finish(self.id, false);
    }

    /// Completes or fails the operation to match how it went.
    pub fn finish<T, E>(self, result: &Result<T, E>) {
        if result.is_ok() {
            self.complete();
        } else {
            self.fail();
        }
    }
}

impl Drop for Operation<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.owner.finish(self.id, false);
        }
    }
}

impl ExpectedWrites {
    /// Starts an operation. Nothing it causes is credited to it until its effects are
    /// registered with `Operation::expect`.
    pub fn begin(&self, kind: OperationKind) -> Operation<'_> {
        let id = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let now = Instant::now();
        if let Ok(mut operations) = self.operations.lock() {
            prune(&mut operations, now);
            if operations.len() >= MAX_OPERATIONS {
                let oldest_completed = operations
                    .iter()
                    .position(|record| record.state == OperationState::Completed);
                if let Some(evicted) = operations.remove(oldest_completed.unwrap_or(0)) {
                    if evicted.state == OperationState::Started {
                        // Its changes will now be reported as external: worth knowing why.
                        eprintln!(
                            "{MAX_OPERATIONS} file operations in flight; no longer attributing \
                             changes to the oldest ({:?})",
                            evicted.kind
                        );
                    }
                }
            }
            operations.push_back(Record {
                id,
                kind,
                state: OperationState::Started,
                expectations: Vec::new(),
                started: now,
                finished: None,
            });
        }
        Operation {
            owner: self,
            id,
            finished: false,
        }
    }

    fn add(&self, id: u64, path: String, expectation: Expectation) {
        if let Ok(mut operations) = self.operations.lock() {
            if let Some(record) = operations.iter_mut().find(|record| record.id == id) {
                if record.expectations.len() < MAX_EXPECTATIONS_PER_OPERATION {
                    record.expectations.push((path, expectation));
                }
            }
        }
    }

    /// A completed operation is kept until `COMPLETED_TTL` after this; a failed one goes now.
    fn finish(&self, id: u64, succeeded: bool) {
        if let Ok(mut operations) = self.operations.lock() {
            if succeeded {
                if let Some(record) = operations.iter_mut().find(|record| record.id == id) {
                    record.state = OperationState::Completed;
                    record.finished = Some(Instant::now());
                }
            } else {
                operations.retain(|record| record.id != id);
            }
        }
    }

    /// Credits each change in a batch to the operation that accounts for it, where one does,
    /// by setting `operation`. Changes already credited are left alone.
    /// Drops changes about a path an operation declared transient -- a save's temporary file.
    ///
    /// The temporary file is an implementation detail and nothing watching the workspace should
    /// ever hear of it. That used to rest entirely on the watcher delivering the replace as a
    /// rename *pair*: `from(.a.ts.tmp.N)` then `to(a.ts)`, which `burst.finish()` collapses into
    /// one change about the target. When Windows reported the same save as a creation and a
    /// deletion of the temporary file instead -- which it intermittently does -- there was no
    /// pair to collapse, and the temporary file surfaced to every listener (WS-10, #678). It
    /// failed on CI on branches that had nothing to do with the watcher, which is the worst kind
    /// of failure: it taught people to re-run the job.
    ///
    /// The pairing is still what reports the save as one change about the target. This is only
    /// about the temporary path never being spoken of, and it asks the operation that owns it
    /// rather than the shape the OS happened to use. A `Transient` registration says "this path
    /// exists only while I run": whatever events it produces, and in whatever order, they are
    /// not news.
    pub fn swallow_transients(&self, changes: &mut Vec<ResourceChange>) {
        let Ok(mut operations) = self.operations.lock() else {
            return;
        };
        prune(&mut operations, Instant::now());
        if operations.is_empty() {
            return;
        }
        changes.retain(|change| {
            !operations.iter().any(|record| {
                record.expectations.iter().any(|(at, expectation)| {
                    matches!(expectation, Expectation::Transient { .. }) && *at == change.path
                })
            })
        });
    }

    /// Credits what can be credited from memory, and answers with the working trees whose
    /// changes still need Git asked about them.
    ///
    /// Split from the Git half (WS-10.2) because this half is a lock and a comparison while that
    /// half is processes: a burst of a few thousand changes used to run several `git status`
    /// invocations on the watcher thread, between receiving one burst and being able to receive
    /// the next. Every file event in the workspace waited behind them. The caller decides where
    /// the returned work runs; [`Self::attribute_now`] is the form that runs it here.
    #[must_use = "the working trees still need `attribute_git`, or nothing is credited to Git"]
    pub fn attribute(&self, changes: &mut [ResourceChange]) -> Vec<(String, u64)> {
        let working_trees = {
            let Ok(mut operations) = self.operations.lock() else {
                return Vec::new();
            };
            prune(&mut operations, Instant::now());
            for change in changes.iter_mut().filter(|c| c.operation.is_none()) {
                change.operation = credit(&operations, change);
            }
            // Newest first, so a tree two operations wrote is credited to the later one.
            operations
                .iter()
                .rev()
                .flat_map(|record| {
                    record
                        .expectations
                        .iter()
                        .filter(|(_, e)| *e == Expectation::GitClean)
                        .map(move |(root, _)| (root.clone(), record.id))
                })
                .collect::<Vec<_>>()
        };
        working_trees
    }

    /// Asks Git about the trees [`Self::attribute`] named, and credits what it says is clean.
    ///
    /// Never holds the operations lock: these are processes, and file operations must not wait
    /// for one to begin. Takes no `&self` for the same reason -- there is nothing of the
    /// bookkeeping left to consult, which is what makes this safe to run on another thread.
    pub fn attribute_git(working_trees: &[(String, u64)], changes: &mut [ResourceChange]) {
        for (root, id) in working_trees {
            credit_git(root, *id, changes);
        }
    }

    /// Both halves, here and now. For a caller with nothing else to do while Git answers.
    pub fn attribute_now(&self, changes: &mut [ResourceChange]) {
        let working_trees = self.attribute(changes);
        Self::attribute_git(&working_trees, changes);
    }

    #[cfg(test)]
    pub(crate) fn operation_count(&self) -> usize {
        self.operations.lock().map(|o| o.len()).unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn expectation_count(&self) -> usize {
        self.operations
            .lock()
            .map(|o| o.iter().map(|r| r.expectations.len()).sum())
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub(crate) fn kinds(&self) -> Vec<OperationKind> {
        self.operations
            .lock()
            .map(|o| o.iter().map(|r| r.kind).collect())
            .unwrap_or_default()
    }
}

fn prune(operations: &mut VecDeque<Record>, now: Instant) {
    operations.retain(|record| match record.finished {
        Some(finished) => now.duration_since(finished) < COMPLETED_TTL,
        None => now.duration_since(record.started) < STARTED_TTL,
    });
}

/// The operation whose expectations account for `change`, newest operation first. A rename is
/// credited only when both of its ends are, by the same operation.
fn credit(operations: &VecDeque<Record>, change: &ResourceChange) -> Option<u64> {
    // Newest operation first: of two that could account for a change, the later one made it.
    let find = |path: &str, kind: ChangeKind| {
        operations
            .iter()
            .rev()
            .find(|record| record_accounts_for(record, path, kind))
            .map(|record| record.id)
    };
    match &change.from {
        Some(from) => {
            let to = find(&change.path, ChangeKind::Created)?;
            (find(from, ChangeKind::Deleted) == Some(to)).then_some(to)
        }
        None => find(&change.path, change.kind),
    }
}

/// Whether one operation accounts for a change of `kind` at `path`: by one of its
/// expectations, or as the folder an effect of it sits in.
///
/// Adding, removing or renaming an entry changes its folder's own modification time, which
/// Windows reports as a change to the folder. That report is the operation's when the
/// operation changed an entry directly inside that folder and the entry is as it left it.
/// Anything else changed in the folder meanwhile is reported on its own, uncredited.
fn record_accounts_for(record: &Record, path: &str, kind: ChangeKind) -> bool {
    let finished = record.state == OperationState::Completed;
    record
        .expectations
        .iter()
        .any(|(at, expectation)| accounts_for(expectation, at, path, kind, finished))
        || (kind == ChangeKind::Modified
            && Path::new(path).is_dir()
            && record.expectations.iter().any(|(at, expectation)| {
                at.rsplit_once('/')
                    .is_some_and(|(parent, _)| parent == path)
                    && *expectation != Expectation::GitClean
                    && accounts_for(expectation, at, at, effect_kind(expectation), finished)
            }))
}

/// The change an expectation's own effect is, for checking it at its own path.
fn effect_kind(expectation: &Expectation) -> ChangeKind {
    match expectation {
        Expectation::Absent => ChangeKind::Deleted,
        _ => ChangeKind::Created,
    }
}

/// Credits to `id` the changes in `root` -- a working tree a Git operation wrote -- that Git
/// reports as exactly what its index holds.
fn credit_git(root: &str, id: u64, changes: &mut [ResourceChange]) {
    let inside = |path: &str| below(path, root).filter(|rest| !rest.is_empty());
    let candidates: Vec<usize> = changes
        .iter()
        .enumerate()
        .filter(|(_, change)| change.operation.is_none())
        .filter(|(_, change)| {
            inside(&change.path).is_some()
                && change
                    .from
                    .as_deref()
                    .is_none_or(|from| inside(from).is_some())
        })
        .map(|(index, _)| index)
        .collect();
    if candidates.is_empty() {
        return;
    }
    let mut relative: Vec<String> = Vec::new();
    for &index in &candidates {
        let change = &changes[index];
        relative.extend(inside(&change.path));
        relative.extend(change.from.as_deref().and_then(inside));
    }
    let Some(dirty) = git_dirty(root, &relative) else {
        return;
    };
    // Dirty if Git lists the path itself, anything below it (a folder with an untracked file
    // in it), or a folder above it (Git lists an ignored or untracked folder once, as a whole).
    let related = |listed: &str, path: &str| {
        listed == path
            || listed
                .strip_prefix(path)
                .is_some_and(|t| t.starts_with('/'))
            || path
                .strip_prefix(listed)
                .is_some_and(|t| t.starts_with('/'))
    };
    let clean = |path: &str| {
        inside(path).is_some_and(|rest| !dirty.iter().any(|listed| related(listed, &rest)))
    };
    for index in candidates {
        let change = &changes[index];
        if clean(&change.path) && change.from.as_deref().is_none_or(clean) {
            changes[index].operation = Some(id);
        }
    }
}

/// Characters of pathspec per `git status`. Windows' command line is capped at 32,767 for the
/// whole thing, so this leaves well over half of it for `git`'s own path, [`HARDENING`], the
/// driver overrides and the fixed arguments.
///
/// A budget rather than a count, because a count is only safe for the path lengths it was chosen
/// for. The hundred this replaces was fine for the short names a test uses and over the limit
/// for a hundred paths averaging 320 characters, which a deep `node_modules` tree reaches
/// without trying. It is also what makes a burst cost few processes rather than many: a
/// 4,096-change burst at ordinary path lengths was ~41 `git status` runs and is now ~5.
///
/// (`--pathspec-from-file=-` would have made it exactly one, and `git status` is the one command
/// in the family that does not accept it -- `add`, `commit`, `restore` and `checkout` all do.
/// Checked against Git 2.56.1: `error: unknown option 'pathspec-from-file=-'`.)
const PATHSPEC_BUDGET: usize = 24_000;

/// `paths` split into runs that each fit [`PATHSPEC_BUDGET`].
///
/// A single path longer than the budget goes in a chunk of its own rather than being dropped:
/// one over-long command line that Git itself will reject is a better failure than silently not
/// asking about a file, which would report it clean.
fn pathspec_chunks(paths: &[String]) -> Vec<&[String]> {
    let mut chunks = Vec::new();
    let (mut start, mut width) = (0usize, 0usize);
    for (index, path) in paths.iter().enumerate() {
        // The separator the command line needs between this path and the one before it.
        let cost = path.len() + 1;
        if index > start && width + cost > PATHSPEC_BUDGET {
            chunks.push(&paths[start..index]);
            (start, width) = (index, 0);
        }
        width += cost;
    }
    if start < paths.len() {
        chunks.push(&paths[start..]);
    }
    chunks
}

/// EXT-33 E0.3 (V2): the Git driver overrides for `root`, so Yavin's background `git_dirty`
/// runs under the same hardening as the user-facing Git (`git.rs`). Listing the driver names
/// runs none of them (it is `git config` under [`HARDENING`]). `None` if the names cannot be
/// read, or if one cannot be spelled as a `-c` key: `git_dirty` then declines to check rather
/// than run a repository's own program. This is why a `GitClean` operation records only when
/// trusted or newly cloned, but the hardening here holds even for a hostile just-cloned remote.
fn dirty_driver_overrides(root: &str) -> Option<Vec<String>> {
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .args(HARDENING)
        .args(["config", "-z", "--name-only", "--get-regexp"])
        .arg(git_harden::DRIVER_REGEXP)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C");
    let output = capture_within(
        command,
        None,
        Arc::new(AtomicBool::new(false)),
        GIT_CHECK_TIMEOUT,
    )
    .ok()?;
    // `--get-regexp` exits 1 when nothing matches; anything else is a configuration Git could
    // not read, so nothing is assumed about its drivers.
    if output.code != 0 && !(output.code == 1 && output.stdout.is_empty()) {
        return None;
    }
    git_harden::driver_overrides_from(&output.stdout).ok()
}

/// The paths among `relative` (to `root`) that are *not* exactly what Git's index holds --
/// modified, deleted, untracked, ignored, conflicted -- or `None` if Git could not say.
///
/// Read-only and safe to run beside the operation it checks: no optional locks (so never
/// `index.lock`) and literal pathspecs after `--`. EXT-33 E0.3 (V2): hardened exactly like the
/// user-facing Git -- the fixed `HARDENING` settings (fsmonitor, hooks, submodule recursion and
/// the rest) plus every filter and diff driver the repository names emptied -- so this
/// background check never runs a repository's own program, even on a freshly cloned hostile
/// remote. If the drivers cannot be read safely, it declines (returns `None`).
fn git_dirty(root: &str, relative: &[String]) -> Option<HashSet<String>> {
    let drivers = dirty_driver_overrides(root)?;
    let mut dirty = HashSet::new();
    for chunk in pathspec_chunks(relative) {
        dirty.extend(git_status_of(root, &drivers, chunk)?);
    }
    Some(dirty)
}

/// The paths `git status` lists as dirty out of `paths`, or `None` if it could not be asked.
fn git_status_of(root: &str, drivers: &[String], paths: &[String]) -> Option<HashSet<String>> {
    if paths.is_empty() {
        return Some(HashSet::new());
    }
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .args(HARDENING)
        .args(drivers)
        .args([
            "--no-pager",
            "--literal-pathspecs",
            "status",
            "--porcelain=v1",
            "-z",
            "--ignored=matching",
            "--untracked-files=all",
            "--no-renames",
            "--",
        ])
        .args(paths)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C");
    // Scaled with the batch: ten seconds is right for a hundred paths and is not right for ten
    // thousand, and a deadline that depends on how much the user happened to change is a
    // deadline that fires on the largest changes and no others. Still bounded, so a hung Git
    // cannot hold the worker for ever.
    let bound = GIT_CHECK_TIMEOUT
        + Duration::from_millis(
            u64::try_from(paths.len())
                .unwrap_or(u64::MAX)
                .saturating_mul(2),
        );
    let output = capture_within(
        command,
        None,
        Arc::new(AtomicBool::new(false)),
        bound.min(GIT_CHECK_CEILING),
    )
    .ok()?;
    if output.code != 0 || output.truncated {
        return None;
    }
    Some(
        output
            .stdout
            .split('\0')
            .filter(|entry| entry.len() > 3)
            .map(|entry| entry[3..].trim_end_matches('/').to_string())
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_tree::clean_path_str;
    use crate::test_scratch::Scratch;
    use std::fs;

    /// Several chunks of a file, to be read as more than one.
    fn long_body() -> Vec<u8> {
        (0..crate::content::CHUNK * 2 + 9)
            .map(|i| (i % 251) as u8)
            .collect()
    }

    /// WS-4: a file too large to compare is attributed on its length, and the comparison that
    /// would have read it does not happen.
    ///
    /// The watcher thread answers one question here -- is this change one Yavin made? -- for a
    /// path an operation registered moments ago. Reading both sides of a 40 GB duplicate to be
    /// sure would hold every other change event behind it; the lengths matching is enough, and
    /// the worst a wrong guess does is leave a notification unshown.
    #[test]
    fn a_file_past_the_budget_is_taken_at_its_length_rather_than_read() {
        let dir = temp("budget");
        let bytes = long_body();
        let (source, copy, other) = (dir.join("s.bin"), dir.join("c.bin"), dir.join("o.bin"));
        fs::write(&source, &bytes).unwrap();
        fs::write(&copy, &bytes).unwrap();
        let mut changed = bytes.clone();
        *changed.last_mut().unwrap() ^= 0xff;
        fs::write(&other, &changed).unwrap();

        // Within the budget the bytes decide, as they always did.
        let plenty = bytes.len() as u64;
        assert!(same_as_within(&copy, &source, plenty));
        assert!(!same_as_within(&other, &source, plenty));
        assert!(has_content_within(
            &copy,
            bytes.len() as u64,
            content_hash(&bytes),
            plenty
        ));

        // Past it, the same length is taken as the same file, and a different length is not.
        let tight = plenty - 1;
        assert!(same_as_within(&copy, &source, tight));
        assert!(
            same_as_within(&other, &source, tight),
            "the same length, unread: assumed to be ours"
        );
        assert!(has_content_within(&other, bytes.len() as u64, 0, tight));
        fs::write(&other, &bytes[..9]).unwrap();
        assert!(!same_as_within(&other, &source, tight));
        assert!(!has_content_within(&other, bytes.len() as u64, 0, tight));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// WS-4: a file hashed in chunks is the file hashed whole, so an identity recorded from
    /// bytes in memory still matches the file those bytes were written to.
    #[test]
    fn a_file_hashed_in_chunks_has_the_same_identity_as_the_bytes() {
        let dir = temp("hash");
        let bytes = long_body();
        let path = dir.join("a.bin");
        fs::write(&path, &bytes).unwrap();
        assert_eq!(file_content_hash(&path), Some(content_hash(&bytes)));
        assert!(has_content(&path, bytes.len() as u64, content_hash(&bytes)));
        // One byte different, same length: not the same content.
        let mut other = bytes.clone();
        *other.last_mut().unwrap() ^= 0xff;
        assert!(!has_content(
            &path,
            other.len() as u64,
            content_hash(&other)
        ));
        // Empty, missing and a folder.
        let empty = dir.join("empty.bin");
        fs::write(&empty, b"").unwrap();
        assert_eq!(file_content_hash(&empty), Some(content_hash(b"")));
        assert_eq!(file_content_hash(&dir.join("missing.bin")), None);
        assert!(!has_content(&dir, 0, content_hash(b"")));
        fs::remove_dir_all(&dir).unwrap();
    }

    fn temp(label: &str) -> Scratch {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "yavin-operations-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch::new(dir)
    }

    fn clean(path: &Path) -> String {
        clean_path_str(path)
    }

    fn change(kind: ChangeKind, path: &Path) -> ResourceChange {
        ResourceChange {
            kind,
            path: clean(path),
            from: None,
            operation: None,
        }
    }

    fn renamed(from: &Path, to: &Path) -> ResourceChange {
        ResourceChange {
            kind: ChangeKind::Renamed,
            path: clean(to),
            from: Some(clean(from)),
            operation: None,
        }
    }

    /// WS-10 (#678): a save's temporary file is swallowed however the OS reported it, and in
    /// however many bursts.
    ///
    /// This rested on the watcher delivering the replace as a rename *pair*, which `finish()`
    /// collapses into one change about the target; failing that, on the creation and the
    /// deletion landing in the *same* burst, where they cancel each other out. On a loaded CI
    /// runner neither held: Windows reported a creation and a deletion rather than a rename, and
    /// the burst window closed between them, so both survived and every listener heard about
    /// `.a.ts.tmp.<nonce>`. It failed on branches that had nothing to do with the watcher, which
    /// is the worst kind of failure -- it teaches people to re-run the job.
    ///
    /// The registration spans the whole operation, so it does not care where a burst ended.
    #[test]
    fn a_saves_temporary_file_is_swallowed_in_however_many_bursts() {
        let dir = Path::new("C:/work/sub");
        let file = dir.join("a.ts");
        let temporary = dir.join(".a.ts.tmp.1797434300802512000");
        let writes = ExpectedWrites::default();
        let operation = writes.begin(OperationKind::Save);
        operation.expect(clean(&temporary), Expectation::transient(b"saved"));
        operation.expect(clean(&file), Expectation::content(b"saved"));

        // The exact shape CI reported: a creation of the temporary file in one burst and its
        // deletion in another, with changes to the folder around them.
        let mut first = vec![
            change(ChangeKind::Modified, dir),
            change(ChangeKind::Created, &temporary),
        ];
        writes.swallow_transients(&mut first);
        assert_eq!(
            first,
            [change(ChangeKind::Modified, dir)],
            "the creation is not news"
        );

        let mut second = vec![
            change(ChangeKind::Deleted, &temporary),
            change(ChangeKind::Modified, &file),
            change(ChangeKind::Modified, dir),
        ];
        writes.swallow_transients(&mut second);
        assert_eq!(
            second,
            [
                change(ChangeKind::Modified, &file),
                change(ChangeKind::Modified, dir)
            ],
            "nor the deletion, a burst later -- and the save itself still is"
        );
    }

    /// And nothing else is swallowed: only the path the operation declared transient.
    #[test]
    fn a_file_that_is_not_the_temporary_one_still_surfaces() {
        let dir = Path::new("C:/work/sub");
        let temporary = dir.join(".a.ts.tmp.1");
        let writes = ExpectedWrites::default();
        let operation = writes.begin(OperationKind::Save);
        operation.expect(clean(&temporary), Expectation::transient(b"saved"));

        // A different nonce is a different file: someone else's, as far as this operation knows.
        let other = dir.join(".a.ts.tmp.2");
        let mut changes = vec![
            change(ChangeKind::Created, &other),
            change(ChangeKind::Created, &dir.join("b.ts")),
        ];
        writes.swallow_transients(&mut changes);
        assert_eq!(changes.len(), 2, "{changes:?}");

        // A completed operation still answers for its temporary file, and has to: the events
        // this exists to swallow arrive *after* the save returns -- that is why the burst that
        // carried the deletion was a later one. The registration is held for `COMPLETED_TTL`
        // and pruned with the rest of the record, not dropped at `complete()`.
        operation.complete();
        let mut after = vec![change(ChangeKind::Created, &temporary)];
        writes.swallow_transients(&mut after);
        assert_eq!(after, [], "a late event about it is still not news");
    }

    fn credited(writes: &ExpectedWrites, change: ResourceChange) -> Option<u64> {
        let mut changes = [change];
        writes.attribute_now(&mut changes);
        changes[0].operation
    }

    #[test]
    fn a_single_operation_is_credited_with_what_it_wrote_and_nothing_else() {
        let dir = temp("single");
        let file = dir.join("a.ts");
        let writes = ExpectedWrites::default();
        let op = writes.begin(OperationKind::Save);
        let id = op.id();
        op.expect(clean(&file), Expectation::content(b"mine"));
        fs::write(&file, "mine").unwrap();
        op.complete();
        assert_eq!(
            credited(&writes, change(ChangeKind::Modified, &file)),
            Some(id)
        );
        assert_eq!(
            credited(&writes, change(ChangeKind::Created, &dir.join("b"))),
            None
        );
        fs::remove_dir_all(&dir).ok();
    }

    /// REL-5.10: a delete credits the files inside the tree it is removing, while it is still
    /// removing them.
    ///
    /// A recursive delete reports the files inside a folder before the folder itself. The
    /// credit used to ask the disk whether the folder was gone, which is a different answer
    /// depending on when it is asked: the first events arrived while the folder still stood and
    /// the last after it had gone. So the folders of a tree Yavin deleted were credited to the
    /// delete and the files in it came out as `operation: None` -- someone else's doing, as far
    /// as anything watching could tell, for a delete the user had asked for.
    ///
    /// Deterministic here, where the real watcher's test could only catch it about one run in
    /// twenty.
    #[test]
    fn a_delete_owns_the_files_inside_the_tree_while_it_is_still_removing_it() {
        let dir = temp("delete-in-progress");
        let tree = dir.join("src_copy");
        let deep = tree.join("deep").join("deeper");
        fs::create_dir_all(&deep).unwrap();
        let inside = deep.join("c.ts");
        fs::write(&inside, "x").unwrap();

        let writes = ExpectedWrites::default();
        let op = writes.begin(OperationKind::Delete);
        let id = op.id();
        op.expect(clean(&tree), Expectation::Absent);

        // Part way through: the file is gone, the folder that held it is not yet. This is the
        // state every recursive delete passes through, and the one the events arrive in.
        fs::remove_file(&inside).unwrap();
        assert!(tree.exists(), "the folder is still there");
        assert_eq!(
            credited(&writes, change(ChangeKind::Deleted, &inside)),
            Some(id),
            "the file inside the tree being deleted is the delete's"
        );

        // Once the delete has finished, the folder being gone is the test again: a deletion
        // under a folder that is still standing is not this operation's.
        fs::remove_dir_all(&tree).unwrap();
        op.complete();
        assert_eq!(
            credited(&writes, change(ChangeKind::Deleted, &inside)),
            Some(id)
        );

        let other = dir.join("untouched");
        fs::create_dir_all(&other).unwrap();
        let elsewhere = other.join("d.ts");
        let second = writes.begin(OperationKind::Delete);
        second.expect(clean(&other), Expectation::Absent);
        second.complete();
        assert_eq!(
            credited(&writes, change(ChangeKind::Deleted, &elsewhere)),
            None,
            "a finished delete whose folder still stands credits nothing below it"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_save_owns_its_temporary_file_and_the_rename_onto_the_target() {
        let dir = temp("save");
        let target = dir.join("a.ts");
        fs::write(&target, "before").unwrap();
        let writes = ExpectedWrites::default();
        let temporary = crate::file_tree::temp_path_for(&target, 42);
        let op = writes.begin(OperationKind::Save);
        let id = op.id();
        op.expect(clean(&temporary), Expectation::transient(b"after"));
        op.expect(clean(&target), Expectation::content(b"after"));
        crate::file_tree::atomic_write_file_via(&target, &temporary, "after").unwrap();
        op.complete();
        // Seen in one batch the temporary file never surfaces; seen across two, each half is
        // this save's: the temporary file created (and already gone), then moved onto the target.
        assert_eq!(
            credited(&writes, change(ChangeKind::Created, &temporary)),
            Some(id)
        );
        assert_eq!(credited(&writes, renamed(&temporary, &target)), Some(id));
        assert_eq!(
            credited(&writes, change(ChangeKind::Created, &target)),
            Some(id)
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_temporary_file_holding_other_bytes_is_not_the_save() {
        let dir = temp("save-other");
        let temporary = dir.join(".a.ts.tmp.1");
        let writes = ExpectedWrites::default();
        let op = writes.begin(OperationKind::Save);
        op.expect(clean(&temporary), Expectation::transient(b"after"));
        fs::write(&temporary, "somebody else").unwrap();
        assert_eq!(
            credited(&writes, change(ChangeKind::Created, &temporary)),
            None
        );
        op.complete();
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_external_write_during_or_after_an_operation_is_never_its() {
        let dir = temp("concurrent");
        let file = dir.join("a.ts");
        let writes = ExpectedWrites::default();
        let op = writes.begin(OperationKind::Save);
        let id = op.id();
        op.expect(clean(&file), Expectation::content(b"yavin"));
        fs::write(&file, "yavin").unwrap();
        // Another program writes while the operation is still running...
        fs::write(&file, "editor").unwrap();
        assert_eq!(credited(&writes, change(ChangeKind::Modified, &file)), None);
        op.complete();
        // ...or just after it, with the same length as Yavin's bytes.
        fs::write(&file, "yaviN").unwrap();
        assert_eq!(credited(&writes, change(ChangeKind::Modified, &file)), None);
        // Yavin's bytes again: indistinguishable from Yavin's own write, so credited.
        fs::write(&file, "yavin").unwrap();
        assert_eq!(
            credited(&writes, change(ChangeKind::Modified, &file)),
            Some(id)
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_create_owns_the_folders_it_made_but_not_what_others_put_in_them() {
        let dir = temp("create");
        let (a, b) = (dir.join("a"), dir.join("a/b"));
        let file = b.join("new.ts");
        let writes = ExpectedWrites::default();
        let op = writes.begin(OperationKind::CreateFile);
        let id = op.id();
        for folder in crate::file_tree::missing_ancestors(&file) {
            op.expect(clean(&folder), Expectation::Directory);
        }
        op.expect(clean(&file), Expectation::content(b""));
        fs::create_dir_all(&b).unwrap();
        fs::write(&file, "").unwrap();
        op.complete();
        assert_eq!(credited(&writes, change(ChangeKind::Created, &a)), Some(id));
        assert_eq!(credited(&writes, change(ChangeKind::Created, &b)), Some(id));
        assert_eq!(
            credited(&writes, change(ChangeKind::Created, &file)),
            Some(id)
        );
        let other = b.join("theirs.ts");
        fs::write(&other, "x").unwrap();
        assert_eq!(credited(&writes, change(ChangeKind::Created, &other)), None);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_copy_owns_what_it_wrote_below_its_destination_and_nothing_different() {
        let dir = temp("copy");
        let source = dir.join("src");
        fs::create_dir_all(source.join("deep")).unwrap();
        fs::write(source.join("a.ts"), "a").unwrap();
        fs::write(source.join("deep/b.ts"), "b").unwrap();
        let destination = dir.join("src_copy");
        let writes = ExpectedWrites::default();
        let op = writes.begin(OperationKind::Copy);
        let id = op.id();
        op.expect(
            clean(&destination),
            Expectation::CopyOf {
                source: clean(&source),
            },
        );
        crate::file_tree::copy_path(&clean(&source), &clean(&destination), false).unwrap();
        op.complete();
        for path in [
            destination.clone(),
            destination.join("a.ts"),
            destination.join("deep"),
            destination.join("deep/b.ts"),
        ] {
            assert_eq!(
                credited(&writes, change(ChangeKind::Created, &path)),
                Some(id),
                "{}",
                path.display()
            );
        }
        // Reading the source touched its folders' access times; those reports are the copy's.
        // A file in the source changing is not.
        for folder in [source.clone(), source.join("deep")] {
            assert_eq!(
                credited(&writes, change(ChangeKind::Modified, &folder)),
                Some(id)
            );
        }
        fs::write(source.join("a.ts"), "edited").unwrap();
        assert_eq!(
            credited(&writes, change(ChangeKind::Modified, &source.join("a.ts"))),
            None
        );
        assert_eq!(
            credited(&writes, change(ChangeKind::Deleted, &source.join("deep"))),
            None
        );

        // Something else writing into the copy, or deleting from it, is not the copy.
        fs::write(destination.join("a.ts"), "changed").unwrap();
        assert_eq!(
            credited(
                &writes,
                change(ChangeKind::Modified, &destination.join("a.ts"))
            ),
            None
        );
        fs::write(destination.join("extra.ts"), "x").unwrap();
        assert_eq!(
            credited(
                &writes,
                change(ChangeKind::Created, &destination.join("extra.ts"))
            ),
            None
        );
        fs::remove_file(destination.join("deep/b.ts")).unwrap();
        assert_eq!(
            credited(
                &writes,
                change(ChangeKind::Deleted, &destination.join("deep/b.ts"))
            ),
            None
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_rename_needs_both_ends_and_a_case_only_rename_keeps_its_old_spelling_present() {
        let dir = temp("rename");
        let (old, new) = (dir.join("old.ts"), dir.join("new.ts"));
        fs::write(&old, "x").unwrap();
        let writes = ExpectedWrites::default();
        let op = writes.begin(OperationKind::Rename);
        let id = op.id();
        op.expect(clean(&old), Expectation::Absent);
        op.expect(clean(&new), Expectation::Present);
        fs::rename(&old, &new).unwrap();
        op.complete();
        assert_eq!(credited(&writes, renamed(&old, &new)), Some(id));
        assert_eq!(
            credited(&writes, change(ChangeKind::Deleted, &old)),
            Some(id)
        );
        assert_eq!(
            credited(&writes, change(ChangeKind::Created, &new)),
            Some(id)
        );
        // One end that is not the operation's: not credited.
        let elsewhere = dir.join("elsewhere.ts");
        assert_eq!(credited(&writes, renamed(&elsewhere, &new)), None);

        let (lower, upper) = (dir.join("readme.md"), dir.join("README.md"));
        fs::write(&lower, "x").unwrap();
        let op = writes.begin(OperationKind::Rename);
        let id = op.id();
        op.expect(clean(&lower), Expectation::Present);
        op.expect(clean(&upper), Expectation::Present);
        fs::rename(&lower, &upper).unwrap();
        op.complete();
        assert_eq!(credited(&writes, renamed(&lower, &upper)), Some(id));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_delete_owns_everything_that_went_with_it_and_only_that() {
        let dir = temp("delete");
        let folder = dir.join("gone");
        fs::create_dir_all(folder.join("inner")).unwrap();
        let writes = ExpectedWrites::default();
        let op = writes.begin(OperationKind::Delete);
        let id = op.id();
        op.expect(clean(&folder), Expectation::Absent);
        fs::remove_dir_all(&folder).unwrap();
        op.complete();
        assert_eq!(
            credited(&writes, change(ChangeKind::Deleted, &folder)),
            Some(id)
        );
        assert_eq!(
            credited(&writes, change(ChangeKind::Deleted, &folder.join("inner"))),
            Some(id)
        );
        // A sibling sharing the name's prefix, and something re-created where it was.
        assert_eq!(
            credited(&writes, change(ChangeKind::Deleted, &dir.join("gone2"))),
            None
        );
        fs::create_dir_all(&folder).unwrap();
        assert_eq!(
            credited(&writes, change(ChangeKind::Created, &folder)),
            None
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_newest_operation_wins_only_when_the_disk_satisfies_it() {
        let dir = temp("overlap");
        let file = dir.join("a.ts");
        let writes = ExpectedWrites::default();
        let older = writes.begin(OperationKind::Save);
        let older_id = older.id();
        older.expect(clean(&file), Expectation::content(b"first"));
        fs::write(&file, "first").unwrap();
        older.complete();
        let newer = writes.begin(OperationKind::Save);
        let newer_id = newer.id();
        newer.expect(clean(&file), Expectation::content(b"second"));
        // The newer operation has not written yet: the disk holds the older one's bytes, so
        // the change is the older one's, however recent the newer one is.
        assert_eq!(
            credited(&writes, change(ChangeKind::Modified, &file)),
            Some(older_id)
        );
        fs::write(&file, "second").unwrap();
        newer.complete();
        assert_eq!(
            credited(&writes, change(ChangeKind::Modified, &file)),
            Some(newer_id)
        );
        // Both satisfiable at once (both expect the path gone): the newer one, every time.
        let gone = dir.join("gone");
        let first = writes.begin(OperationKind::Delete);
        first.expect(clean(&gone), Expectation::Absent);
        first.complete();
        let second = writes.begin(OperationKind::Delete);
        let second_id = second.id();
        second.expect(clean(&gone), Expectation::Absent);
        second.complete();
        for _ in 0..10 {
            assert_eq!(
                credited(&writes, change(ChangeKind::Deleted, &gone)),
                Some(second_id)
            );
        }
        // Neither satisfied: nobody's.
        fs::write(&file, "third").unwrap();
        assert_eq!(credited(&writes, change(ChangeKind::Modified, &file)), None);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn temporary_names_never_repeat_even_within_one_clock_tick() {
        let target = Path::new("/w/a.ts");
        let names: HashSet<_> = (0..10_000)
            .map(|_| crate::file_tree::temp_path_for(target, crate::file_tree::temp_nonce()))
            .collect();
        assert_eq!(names.len(), 10_000);
    }

    #[test]
    fn a_folder_reported_changed_is_the_operation_that_changed_an_entry_in_it() {
        let dir = temp("folder");
        let folder = dir.join("sub");
        fs::create_dir_all(&folder).unwrap();
        let file = folder.join("a.ts");
        let writes = ExpectedWrites::default();
        let op = writes.begin(OperationKind::Save);
        let id = op.id();
        op.expect(clean(&file), Expectation::content(b"x"));
        fs::write(&file, "x").unwrap();
        op.complete();
        assert_eq!(
            credited(&writes, change(ChangeKind::Modified, &folder)),
            Some(id)
        );
        // Not the folder above, and not once the entry is no longer what the operation left.
        assert_eq!(credited(&writes, change(ChangeKind::Modified, &dir)), None);
        fs::write(&file, "somebody else").unwrap();
        assert_eq!(
            credited(&writes, change(ChangeKind::Modified, &folder)),
            None
        );
        // A folder is never "created" or "deleted" by this rule, only reported modified.
        fs::write(&file, "x").unwrap();
        assert_eq!(
            credited(&writes, change(ChangeKind::Created, &folder)),
            None
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_failed_or_abandoned_operation_accounts_for_nothing_at_once() {
        let dir = temp("failed");
        let file = dir.join("a.ts");
        let writes = ExpectedWrites::default();
        let op = writes.begin(OperationKind::Save);
        op.expect(clean(&file), Expectation::content(b"x"));
        op.fail();
        fs::write(&file, "x").unwrap();
        assert_eq!(credited(&writes, change(ChangeKind::Created, &file)), None);
        assert_eq!(writes.operation_count(), 0);

        // Dropped without finishing -- an early return, a panic -- is a failure too.
        {
            let op = writes.begin(OperationKind::Save);
            op.expect(clean(&file), Expectation::content(b"x"));
        }
        assert_eq!(writes.operation_count(), 0);
        assert_eq!(credited(&writes, change(ChangeKind::Modified, &file)), None);

        // `finish` follows the result.
        let op = writes.begin(OperationKind::Save);
        op.expect(clean(&file), Expectation::content(b"x"));
        op.finish(&Err::<(), _>("disk full"));
        assert_eq!(writes.operation_count(), 0);
        let op = writes.begin(OperationKind::Save);
        op.finish(&Ok::<_, ()>(()));
        assert_eq!(writes.kinds(), [OperationKind::Save]);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn operations_and_their_expectations_are_bounded() {
        let writes = ExpectedWrites::default();
        for index in 0..MAX_OPERATIONS * 2 {
            let op = writes.begin(OperationKind::Delete);
            op.expect(format!("/w/{index}"), Expectation::Absent);
            op.complete();
        }
        assert_eq!(writes.operation_count(), MAX_OPERATIONS);
        let op = writes.begin(OperationKind::CreateFile);
        for index in 0..MAX_EXPECTATIONS_PER_OPERATION * 2 {
            op.expect(format!("/w/deep/{index}"), Expectation::Directory);
        }
        let held = writes.expectation_count();
        assert!(
            held <= MAX_OPERATIONS * MAX_EXPECTATIONS_PER_OPERATION,
            "{held}"
        );
        op.complete();
        // Evicting keeps the operation still running over completed ones.
        let running = writes.begin(OperationKind::Git);
        let running_id = running.id();
        for _ in 0..MAX_OPERATIONS {
            writes.begin(OperationKind::Delete).complete();
        }
        let ids: Vec<u64> = writes
            .operations
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect();
        assert!(ids.contains(&running_id));
        running.complete();
    }

    #[test]
    fn completed_operations_expire_and_started_ones_last_their_run() {
        let now = Instant::now();
        let record = |finished: Option<Instant>, started: Instant| Record {
            id: 1,
            kind: OperationKind::Save,
            state: OperationState::Completed,
            expectations: vec![],
            started,
            finished,
        };
        let long_ago = now - COMPLETED_TTL - Duration::from_millis(1);
        let mut operations: VecDeque<Record> = [
            record(Some(long_ago), long_ago),
            record(Some(now), now),
            record(None, now - Duration::from_secs(60)),
            record(None, now - STARTED_TTL - Duration::from_secs(1)),
        ]
        .into();
        prune(&mut operations, now);
        assert_eq!(
            operations.len(),
            2,
            "the recently completed and the still-running one"
        );
    }

    // --- Git ---------------------------------------------------------------------------------

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap();
        assert!(status.status.success(), "git {args:?}: {status:?}");
    }

    fn repository(label: &str) -> Scratch {
        let dir = temp(label);
        git(&dir, &["init", "-q", "-b", "main"]);
        git(&dir, &["config", "user.email", "t@example.com"]);
        git(&dir, &["config", "user.name", "Tester"]);
        git(&dir, &["config", "core.autocrlf", "false"]);
        fs::write(dir.join("a.txt"), "main\n").unwrap();
        fs::write(dir.join(".gitignore"), "out/\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-qm", "main"]);
        git(&dir, &["switch", "-qc", "other"]);
        fs::write(dir.join("a.txt"), "other\n").unwrap();
        fs::create_dir_all(dir.join("added")).unwrap();
        fs::write(dir.join("added/b.txt"), "b\n").unwrap();
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-qm", "other"]);
        git(&dir, &["switch", "-q", "main"]);
        dir
    }

    /// EXT-33 E0.3 (V1, V2): the background index check (`git_dirty`) must not run a
    /// repository's own program. A submodule and a bare embedded repository each carry a clean
    /// filter that only appends to a marker file; a control proves the filter is wired, then
    /// `git_dirty` on the outer repository must leave no marker while still doing its job.
    #[test]
    fn the_background_index_check_runs_no_configured_program() {
        let outer = temp("git-dirty-hostile");
        let marker = |name: &str| outer.join(format!("ran-{name}"));
        let planted = |name: &str| format!("echo ran >> '{}'; cat", clean(&marker(name)));
        git(&outer, &["init", "-q", "-b", "main"]);
        git(&outer, &["config", "user.email", "t@example.com"]);
        git(&outer, &["config", "user.name", "Tester"]);
        git(&outer, &["config", "core.autocrlf", "false"]);
        // The outer repository names its own clean filter via `.gitattributes` (emptied by the
        // per-name driver overrides) and an fsmonitor hook (emptied by the fixed `HARDENING`):
        // two reliable triggers, one for each half of `git_dirty`'s hardening.
        git(&outer, &["config", "filter.outer.clean", &planted("outer")]);
        git(&outer, &["config", "core.fsmonitor", &planted("fsmon")]);
        fs::write(outer.join(".gitattributes"), "tracked.txt filter=outer\n").unwrap();
        fs::write(outer.join("tracked.txt"), "aa\n").unwrap();
        git(&outer, &["add", "."]);
        git(&outer, &["commit", "-qm", "base"]);

        // A real submodule with its own marker-writing clean filter.
        let sub = temp("git-dirty-sub");
        git(&sub, &["init", "-q", "-b", "main"]);
        git(&sub, &["config", "user.email", "t@example.com"]);
        git(&sub, &["config", "user.name", "Tester"]);
        git(&sub, &["config", "core.autocrlf", "false"]);
        git(&sub, &["config", "filter.ev.clean", &planted("sub")]);
        fs::write(sub.join(".gitattributes"), "*.txt filter=ev\n").unwrap();
        fs::write(sub.join("s.txt"), "s0\n").unwrap();
        git(&sub, &["add", "."]);
        git(&sub, &["commit", "-qm", "s"]);
        git(
            &outer,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                &clean(&sub),
                "sub",
            ],
        );
        git(&outer, &["commit", "-qm", "with-sub"]);

        // A bare embedded repository (a nested `.git`, not a submodule) with the same filter.
        let nested = outer.join("nested");
        fs::create_dir_all(&nested).unwrap();
        git(&nested, &["init", "-q", "-b", "main"]);
        git(&nested, &["config", "user.email", "t@example.com"]);
        git(&nested, &["config", "user.name", "Tester"]);
        git(&nested, &["config", "core.autocrlf", "false"]);
        git(&nested, &["config", "filter.ev.clean", &planted("emb")]);
        fs::write(nested.join(".gitattributes"), "*.txt filter=ev\n").unwrap();
        fs::write(nested.join("n.txt"), "n0\n").unwrap();
        git(&nested, &["add", "."]);
        git(&nested, &["commit", "-qm", "n"]);

        let markers = || {
            let mut found: Vec<String> = fs::read_dir(&outer)
                .unwrap()
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .filter(|n| n.starts_with("ran-"))
                .collect();
            found.sort();
            for name in &found {
                fs::remove_file(outer.join(name)).unwrap();
            }
            found
        };

        // Control: the outer repository's own clean filter and fsmonitor are live. A plain
        // path-scoped status, as `git_dirty` runs but without the hardening, runs both on a
        // same-size change.
        fs::write(outer.join("tracked.txt"), "bb\n").unwrap();
        git(&outer, &["status", "--porcelain=v1", "--", "tracked.txt"]);
        let live = markers();
        assert!(
            live.iter().any(|n| n == "ran-outer"),
            "the control must prove the outer filter is live: {live:?}"
        );
        assert!(
            live.iter().any(|n| n == "ran-fsmon"),
            "the control must prove the outer fsmonitor is live: {live:?}"
        );
        // And the embedded repository's filter is live (its own status runs it).
        fs::write(nested.join("n.txt"), "n1\n").unwrap();
        git(&nested, &["status", "--porcelain=v1"]);
        assert!(
            markers().iter().any(|n| n == "ran-emb"),
            "the control must prove the embedded filter is live"
        );

        // The background check, over the outer paths, runs none of them.
        fs::write(outer.join("tracked.txt"), "cc\n").unwrap();
        fs::write(sub.join("s.txt"), "s2\n").unwrap();
        fs::write(nested.join("n.txt"), "n2\n").unwrap();
        let root = clean(&outer);
        let dirty = git_dirty(
            &root,
            &[
                "tracked.txt".to_string(),
                "sub".to_string(),
                "nested".to_string(),
            ],
        )
        .expect("git_dirty should report");
        assert_eq!(markers(), Vec::<String>::new(), "git_dirty ran a program");
        // It still does its job: the edited tracked file is reported dirty.
        assert!(dirty.contains("tracked.txt"), "{dirty:?}");

        fs::remove_dir_all(&outer).ok();
        fs::remove_dir_all(&sub).ok();
    }

    /// WS-10.2: the chunks are sized by how long the paths are, not by how many there are.
    ///
    /// The hundred this replaced was chosen for short names. A hundred paths averaging 320
    /// characters is over 32,000, past what Windows accepts for a whole command line -- so the
    /// old constant was not only costing processes, it had a length at which it broke.
    #[test]
    fn a_chunk_of_pathspecs_is_bounded_by_its_length_and_never_by_a_count() {
        let short: Vec<String> = (0..4_096).map(|n| format!("src/f{n}.ts")).collect();
        let chunks = pathspec_chunks(&short);
        // Every path is present, once, in order: chunking is a split and nothing else.
        assert_eq!(
            chunks.concat(),
            short,
            "the chunks are the list, in order and complete"
        );
        for chunk in &chunks {
            let width: usize = chunk.iter().map(|path| path.len() + 1).sum();
            assert!(width <= PATHSPEC_BUDGET, "{width} over budget");
        }
        // The point of the change: a burst that cost ~41 processes costs a handful.
        assert!(
            chunks.len() <= 5,
            "4,096 ordinary paths in at most five commands, got {}",
            chunks.len()
        );

        // Long paths, where a fixed count of a hundred would have built a command line over the
        // limit: the budget splits them finer instead.
        let long: Vec<String> = (0..100)
            .map(|n| format!("{}/f{n}.ts", "node_modules/a-package/dist".repeat(10)))
            .collect();
        for chunk in pathspec_chunks(&long) {
            let width: usize = chunk.iter().map(|path| path.len() + 1).sum();
            assert!(
                width <= PATHSPEC_BUDGET,
                "{width} over budget for long paths"
            );
        }
        assert!(
            pathspec_chunks(&long).len() > 1,
            "a hundred long paths do not go in one command"
        );

        // One path longer than the whole budget is still asked about, in a chunk of its own: a
        // command line Git rejects is a better failure than quietly reporting the file clean.
        let huge = vec!["x".repeat(PATHSPEC_BUDGET * 2)];
        assert_eq!(pathspec_chunks(&huge).len(), 1);
        assert_eq!(pathspec_chunks(&huge)[0], huge);
        assert!(pathspec_chunks(&[]).is_empty());
    }

    /// WS-10.2: and however the paths are split, the verdict is the same.
    ///
    /// 250 paths over a mixture of clean, changed, untracked, ignored and absent -- the count
    /// matters less than each kind landing in the same bucket whether it shared a command with
    /// the others or not.
    #[test]
    fn splitting_the_paths_across_commands_does_not_change_what_git_says_about_them() {
        let dir = repository("chunk-parity");
        let root = clean(&dir);
        let drivers = dirty_driver_overrides(&root).expect("the driver names can be read");

        let mut paths: Vec<String> = Vec::new();
        for n in 0..250u32 {
            let name = format!("f{n}.txt");
            match n % 5 {
                // Committed and then left alone (0) or changed afterwards (1).
                0 | 1 => {
                    fs::write(dir.join(&name), "committed\n").unwrap();
                    paths.push(name);
                }
                // Never added: untracked.
                2 => {
                    fs::write(dir.join(&name), "untracked\n").unwrap();
                    paths.push(name);
                }
                // Ignored, under the `out/` rule the fixture already carries.
                3 => {
                    fs::create_dir_all(dir.join("out")).unwrap();
                    let name = format!("out/{name}");
                    fs::write(dir.join(&name), "ignored\n").unwrap();
                    paths.push(name);
                }
                // Named but never created: Git has nothing to say about it either way.
                _ => paths.push(name),
            }
        }
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "the fixture"]);
        for n in (1..250u32).step_by(5) {
            fs::write(dir.join(format!("f{n}.txt")), "changed since\n").unwrap();
        }

        // All in one command, as the budget now allows for names this short.
        let together = git_status_of(&root, &drivers, &paths).expect("one command ran");
        assert_eq!(
            pathspec_chunks(&paths).len(),
            1,
            "250 short paths are one command now"
        );

        // And split small enough to need several, as a deep tree would force.
        let mut apart = HashSet::new();
        for chunk in paths.chunks(40) {
            apart.extend(git_status_of(&root, &drivers, chunk).expect("a chunk ran"));
        }

        assert_eq!(together, apart, "one command against seven");

        // And it found something: two empty sets would satisfy the line above while saying
        // nothing about whether the paths arrived at all. Named exactly, because the shape of
        // this answer is the shape `credit_git` is written against.
        //
        // The fifty changed files, each listed; and `out` once, not the fifty ignored files
        // under it -- Git lists an ignored folder as a whole, which is why `credit_git` treats a
        // listed folder above a path as covering it.
        let mut expected: HashSet<String> = (1..250u32)
            .step_by(5)
            .map(|n| format!("f{n}.txt"))
            .collect();
        expected.insert("out".to_string());
        assert_eq!(together, expected);
    }

    /// WS-10.2: the half that runs where file events are received does not run Git.
    ///
    /// This is the whole point of the split. Before it, a burst of a few thousand changes under
    /// a registered `GitClean` ran several `git status` invocations before the watcher thread
    /// could receive its next event; every file change in the workspace waited behind them.
    ///
    /// Asserted through the type, not the clock. `attribute` hands the working tree back and
    /// leaves every change uncredited, which it can only do by not having asked -- Git is the
    /// one thing that can say whether those paths are clean. A timing assertion would instead
    /// pass on any machine where Git happened to be fast.
    #[test]
    fn the_half_that_runs_on_the_watcher_thread_asks_git_nothing() {
        let dir = repository("ws102-split");
        let root = clean(&dir);
        let writes = ExpectedWrites::default();
        let op = writes.begin(OperationKind::Git);
        let id = op.id();
        op.expect(root.clone(), Expectation::GitClean);
        op.complete();

        let mut changes: Vec<ResourceChange> = (0..4_096)
            .map(|n| change(ChangeKind::Modified, &dir.join(format!("f{n}.txt"))))
            .collect();

        // The cheap half. It reports the tree still needing Git, and credits nothing from it.
        let working_trees = writes.attribute(&mut changes);
        assert_eq!(
            working_trees,
            [(root.clone(), id)],
            "the tree is handed on, not resolved"
        );
        assert!(
            changes.iter().all(|change| change.operation.is_none()),
            "nothing is credited to the Git operation until Git has been asked"
        );

        // And the half that was moved does the crediting, given the same list.
        fs::write(dir.join("f0.txt"), "changed\n").unwrap();
        ExpectedWrites::attribute_git(&working_trees, &mut changes);
        assert_eq!(
            changes[0].operation, None,
            "a file Git reports as dirty is not the operation's"
        );
        assert_eq!(
            changes[1].operation,
            Some(id),
            "and one it reports as clean is"
        );
    }

    #[test]
    fn what_a_git_operation_checked_out_is_its_and_what_else_changed_is_not() {
        let dir = repository("git");
        let root = clean(&dir);
        let writes = ExpectedWrites::default();
        let op = writes.begin(OperationKind::Git);
        let id = op.id();
        op.expect(root.clone(), Expectation::GitClean);
        git(&dir, &["switch", "-q", "other"]);
        // Meanwhile another program writes a tracked file, an untracked one and an ignored one.
        fs::write(dir.join("stray.txt"), "untracked\n").unwrap();
        fs::create_dir_all(dir.join("out")).unwrap();
        fs::write(dir.join("out/build.o"), "ignored\n").unwrap();
        op.complete();

        let mut changes = vec![
            change(ChangeKind::Modified, &dir.join("a.txt")),
            change(ChangeKind::Created, &dir.join("added")),
            change(ChangeKind::Created, &dir.join("added/b.txt")),
            change(ChangeKind::Created, &dir.join("stray.txt")),
            change(ChangeKind::Created, &dir.join("out/build.o")),
        ];
        writes.attribute_now(&mut changes);
        let credits: Vec<_> = changes.iter().map(|c| c.operation).collect();
        assert_eq!(
            credits,
            [Some(id), Some(id), Some(id), None, None],
            "{changes:?}"
        );

        // A tracked file another program changes after the switch is not Git's either.
        fs::write(dir.join("a.txt"), "edited elsewhere\n").unwrap();
        let mut changes = vec![change(ChangeKind::Modified, &dir.join("a.txt"))];
        writes.attribute_now(&mut changes);
        assert_eq!(changes[0].operation, None);

        // Switching back deletes what only `other` had: those deletions are Git's.
        fs::write(dir.join("a.txt"), "other\n").unwrap();
        let op = writes.begin(OperationKind::Git);
        let id = op.id();
        op.expect(root.clone(), Expectation::GitClean);
        git(&dir, &["switch", "-q", "main"]);
        op.complete();
        let mut changes = vec![
            change(ChangeKind::Deleted, &dir.join("added/b.txt")),
            change(ChangeKind::Modified, &dir.join("a.txt")),
        ];
        writes.attribute_now(&mut changes);
        assert_eq!(changes[0].operation, Some(id));
        assert_eq!(changes[1].operation, Some(id));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn without_a_git_operation_nothing_is_checked_against_the_index() {
        let dir = repository("git-none");
        let writes = ExpectedWrites::default();
        // An operation in another tree does not reach this one.
        let op = writes.begin(OperationKind::Git);
        op.expect(clean(&dir.join("added")), Expectation::GitClean);
        op.complete();
        let mut changes = vec![change(ChangeKind::Modified, &dir.join("a.txt"))];
        writes.attribute_now(&mut changes);
        assert_eq!(changes[0].operation, None);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_git_check_that_cannot_run_credits_nothing() {
        let dir = temp("not-a-repository");
        fs::write(dir.join("a.txt"), "x").unwrap();
        let writes = ExpectedWrites::default();
        let op = writes.begin(OperationKind::Git);
        op.expect(clean(&dir), Expectation::GitClean);
        op.complete();
        let mut changes = vec![change(ChangeKind::Modified, &dir.join("a.txt"))];
        writes.attribute_now(&mut changes);
        assert_eq!(changes[0].operation, None);
        fs::remove_dir_all(&dir).ok();
    }
}
