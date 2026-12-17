//! The workspace's filesystem event source: operating-system notifications in, typed resource
//! changes out.
//!
//! ```text
//! notify (ReadDirectoryChangesW / inotify / FSEvents)
//!   -> normalize   one OS event -> Raw operations on cleaned paths; `.git` internals dropped
//!   -> pair        a rename's old-name/new-name notifications -> one Renamed
//!   -> coalesce    a burst -> at most one change per resource, in order; bounded, with overflow
//!                  collapsing into a scoped rescan
//!   -> attribute   a change whose resulting disk state is what a Yavin operation said it would
//!                  leave carries that operation's id (see `operations`)
//!   -> batch       emitted with the watcher's generation, only while that generation is live
//! ```
//!
//! This reports what happened to the filesystem and nothing else. Whether a change matters --
//! to the explorer, to Git, to an open document -- is each consumer's decision, which is why
//! almost nothing is filtered here: `build/`, `dist/`, `node_modules/` and the rest are ordinary
//! folders as far as the filesystem is concerned, and a folder of that name can hold
//! hand-written source.
//!
//! Two things are left out, and only two, because neither is a change to the workspace at all:
//! Git's own internals (`is_git_internal`) and Yavin's own scratch space (`is_app_scratch`, the
//! staging tree a directory copy is built under). A consumer cannot be expected to recognise
//! either, and a path under them has no content to be a change to. It lives on the native side, as an exception to TypeScript
//! owning behavior, because it has to sit next to the event source: a burst of thousands of
//! raw events cannot be shipped over IPC just to be merged there, a rename's two halves are only
//! recognisable as adjacent notifications, and Yavin's writes happen in native commands that
//! must register what they expect before they touch the disk.
//!
//! Paths are cleaned with `clean_path_str` -- the form the rest of the UI already receives
//! (`/` separators, no extended-length prefix) -- and are otherwise exactly what the OS reported
//! under the watched root. Identity comparison beyond that (case, containment) is the UI's
//! `resource.ts`; nothing here normalises paths a third way.

use crate::file_tree::clean_path_str;
pub use crate::operations::{Expectation, ExpectedWrites, Operation, OperationKind};
use notify::event::{EventKind, ModifyKind, RenameMode};
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Quiet period that ends a burst. The value the workspace watcher has used in production:
/// long enough that a save, a checkout or a formatter pass arrives as one batch, short enough
/// that an external edit shows up in the explorer without a noticeable wait.
pub const SETTLE: Duration = Duration::from_millis(300);
/// The longest a batch is held, however busy the filesystem stays. Without it a build that
/// never pauses for `SETTLE` would never be reported at all.
pub const MAX_BATCH_LATENCY: Duration = Duration::from_millis(1000);

/// Notifications held between the filesystem backend and the thread that describes them
/// (WS-10.3). Generous, because the ordinary case is a burst that fits and is coalesced; past it
/// the batch collapses to a rescan, which is both cheaper and the only truthful answer once
/// individual notifications have been lost.
const EVENT_QUEUE: usize = 8_192;

/// How long an unpaired old name is carried past the end of its batch, waiting for the new name
/// (WS-10.3).
///
/// A rename is two notifications, and a batch boundary can fall between them -- which reported a
/// renamed file as *deleted*, closing the document in the window rather than following it. Long
/// enough to cover a boundary, short enough that a real deletion is not held back noticeably;
/// one name at a time, so the carry cannot accumulate.
const RENAME_GRACE: Duration = Duration::from_millis(500);
/// Changes one batch may hold before it stops tracking them individually and reports a rescan
/// of their common folder instead. Past this point per-file detail is worth less than bounded
/// memory, and every consumer can reconcile a folder from a listing.
pub const MAX_PENDING_CHANGES: usize = 4096;
/// Distinct rescan scopes one batch may carry before they collapse into the root.
const MAX_RESCAN_SCOPES: usize = 16;

// ---------------------------------------------------------------------------------------------
// The contract
// ---------------------------------------------------------------------------------------------

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ChangeKind {
    Created,
    Modified,
    Deleted,
    Renamed,
}

/// One resource that changed. `path` is the resource as it is now (the new name, for a rename);
/// `from` is set only for a rename. `operation` is set when the change is the result of a Yavin
/// operation (see `operations`) and absent for anything else -- another program, Git, or a
/// change nothing can vouch for.
#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ResourceChange {
    pub kind: ChangeKind,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<u64>,
}

impl ResourceChange {
    fn new(kind: ChangeKind, path: String) -> Self {
        Self {
            kind,
            path,
            from: None,
            operation: None,
        }
    }
    fn renamed(from: String, to: String) -> Self {
        Self {
            kind: ChangeKind::Renamed,
            path: to,
            from: Some(from),
            operation: None,
        }
    }
}

/// One settled burst. `rescan` lists folders whose individual changes were not all observed --
/// the OS dropped notifications, the batch overflowed, or the watch failed -- and which a
/// consumer that keeps state about them must re-read rather than trust `changes` alone.
#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ResourceChangeBatch {
    pub generation: u64,
    pub root: String,
    pub changes: Vec<ResourceChange>,
    pub rescan: Vec<String>,
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum WatcherState {
    /// Changes under the root are being reported.
    Watching,
    /// They are not, or not all of them: the watch stopped or could not be kept up. The
    /// explorer's manual refresh is the fallback until the folder is opened again.
    Failed,
}

#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WatcherStatus {
    pub generation: u64,
    pub root: String,
    pub state: WatcherState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchOutput {
    Changes(ResourceChangeBatch),
    Status(WatcherStatus),
}

// ---------------------------------------------------------------------------------------------
// Normalize: one notify event -> operations on cleaned paths
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Raw {
    Created(String),
    Modified(String),
    Removed(String),
    RenameFrom(String, Option<usize>),
    RenameTo(String, Option<usize>),
    Renamed(String, String),
    /// Notifications were lost below this folder (`None`: anywhere under the root).
    Rescan(Option<String>),
    /// The watch reported an error; it may no longer be active.
    Failure(String),
    /// The watched root itself is gone.
    RootRemoved,
}

/// Whether `path` is inside a `.git` directory under `root`. Git's own machinery changes on
/// every Git command, Yavin's included; the Git watcher (`watcher::start_git_watcher`) follows
/// the few parts of it that matter. This is the one thing the workspace stream leaves out.
fn is_git_internal(path: &Path, root: &Path) -> bool {
    let inside = path.strip_prefix(root).unwrap_or(path);
    inside
        .components()
        .any(|component| matches!(component, Component::Normal(name) if name == ".git"))
}

/// Whether `path` is inside scratch space of Yavin's own, which is never content.
///
/// The second -- and, like `.git`, the last -- thing this stream leaves out (WS-7.1). A copy of a
/// directory is built under a hidden sibling named `.<name>.yavin-copy-<pid>-<nanos>` and renamed
/// into place only once the whole tree succeeded, so the user never sees a half-copy. Without
/// this, that staging tree arrives as a burst of `Created` events for a hidden folder, each
/// credited to no operation -- which is the stream's way of saying *somebody else changed this* --
/// followed by nothing, because the rename takes the folder away again.
///
/// Filtered here rather than left to each consumer, for the reason `.git` is: these are not
/// changes to the workspace at all, and a consumer cannot be expected to recognise a name it did
/// not invent. The marker is the app's own and distinctive enough that a user's file carrying it
/// is not a case worth trading this for.
fn is_app_scratch(path: &Path, root: &Path) -> bool {
    let inside = path.strip_prefix(root).unwrap_or(path);
    inside.components().any(|component| {
        matches!(component, Component::Normal(name)
            if name.to_string_lossy().contains(SCRATCH_MARKER))
    })
}

/// What marks a path as Yavin's own scratch. Kept beside `file_tree::staging_name`, which is
/// what puts it there; a test asserts the two still agree.
pub(crate) const SCRATCH_MARKER: &str = ".yavin-copy-";

/// Whether this stream reports `path` at all.
fn reported(path: &Path, root: &Path) -> bool {
    !is_git_internal(path, root) && !is_app_scratch(path, root)
}

fn normalize(result: notify::Result<notify::Event>, root: &Path) -> Vec<Raw> {
    let event = match result {
        Ok(event) => event,
        Err(error) => return vec![Raw::Failure(error.to_string())],
    };
    if event.need_rescan() {
        let scope = event
            .paths
            .first()
            .filter(|path| reported(path, root))
            .map(clean_path_str);
        return vec![Raw::Rescan(scope)];
    }
    let tracker = event.tracker();
    let paths: Vec<&Path> = event
        .paths
        .iter()
        .map(|path| path.as_path())
        .filter(|path| reported(path, root))
        .collect();
    let clean = |path: &Path| clean_path_str(path);
    match event.kind {
        EventKind::Create(_) => paths.iter().map(|p| Raw::Created(clean(p))).collect(),
        EventKind::Remove(_) => paths
            .iter()
            .map(|p| {
                if *p == root {
                    Raw::RootRemoved
                } else {
                    Raw::Removed(clean(p))
                }
            })
            .collect(),
        EventKind::Modify(ModifyKind::Name(RenameMode::From)) => paths
            .iter()
            .map(|p| Raw::RenameFrom(clean(p), tracker))
            .collect(),
        EventKind::Modify(ModifyKind::Name(RenameMode::To)) => paths
            .iter()
            .map(|p| Raw::RenameTo(clean(p), tracker))
            .collect(),
        EventKind::Modify(ModifyKind::Name(RenameMode::Both)) if paths.len() == 2 => {
            vec![Raw::Renamed(clean(paths[0]), clean(paths[1]))]
        }
        // Reads, opens and closes change nothing.
        EventKind::Access(_) => vec![],
        // Everything else -- content, metadata, a rename whose direction the backend cannot
        // tell (FSEvents), or a kind it cannot classify -- is reported as a modification. A
        // consumer that re-reads the path learns whether it still exists; nothing is lost.
        _ => paths.iter().map(|p| Raw::Modified(clean(p))).collect(),
    }
}

// ---------------------------------------------------------------------------------------------
// Pair + coalesce: a burst of operations -> ordered, de-duplicated changes
// ---------------------------------------------------------------------------------------------

/// Everything observed in one burst, reduced as it arrives.
///
/// Rename pairing: a backend reports a rename as its old name then its new name. On Windows
/// the two are consecutive records of one `ReadDirectoryChangesW` completion; on Linux they
/// carry the same inotify cookie. So a pending old name pairs only with the new name that
/// immediately follows it (and, where the backend supplies one, has the same tracker). Anything
/// else arriving first means it will not be paired: the old name is reported as deleted and the
/// new name, when it comes, as created -- never a guessed rename between unrelated files. At
/// most one old name is ever pending. A move between folders arrives on Windows as a removal
/// and a creation and is reported as exactly that.
///
/// One old name *does* survive the end of a batch, for up to [`RENAME_GRACE`] (WS-10.3). A
/// batch ends on a settle gap or a latency ceiling, and nothing stops that boundary falling
/// between a rename's two notifications -- which reported a renamed file as deleted, so the
/// window closed the document instead of following it. The watcher loop holds the name and
/// hands it to the next batch before its first `push`, which keeps the adjacency rule exactly as
/// it is: the carried name pairs with that batch's first notification or with nothing. If the
/// grace period passes with no next batch, the deletion is reported, as before -- later by up to
/// half a second, which is the price of not being wrong about it.
///
/// The name lives in the loop rather than in a `Burst`, because a `Burst` is built per batch and
/// "at most one pending, and it is this batch's" is worth keeping true of the type.
///
/// Coalescing: at most one live change per path, in the order the paths first changed, by
/// these rules (`x` is the change already held for the path):
///
/// | then       | x = none   | Created      | Modified     | Deleted    | Renamed(a -> p)     |
/// |------------|------------|--------------|--------------|------------|---------------------|
/// | created p  | Created    | --           | --           | Modified   | --                  |
/// | modified p | Modified   | --           | --           | Modified   | + Modified after it |
/// | deleted p  | Deleted    | cancelled    | Deleted      | --         | Deleted(a)          |
///
/// A rename `p -> q` of a path created in this batch is a creation of `q` (an atomic save: a
/// temporary file written and moved into place); of a path renamed from `a` in this batch it is
/// `a -> q` (or nothing, when `q` is `a` again); of a modified path it is the rename followed
/// by a modification of `q`. Ordering is the order changes are held in, never a map's.
#[derive(Debug, Default)]
struct Burst {
    changes: Vec<Option<ResourceChange>>,
    /// The index of the live change describing each path.
    current: HashMap<String, usize>,
    /// Renames whose new name was also written to afterwards: reported as the rename followed
    /// by a modification, but held as one entry so a later delete or rename of the path
    /// carries both.
    modified_after: std::collections::HashSet<usize>,
    live: usize,
    pending_from: Option<(String, Option<usize>)>,
    /// Set once the burst has overflowed: from then on only the folder that covers everything
    /// seen is tracked, and the batch reports a rescan of it instead of individual changes.
    overflow: Option<String>,
    rescan: Vec<String>,
    failures: Vec<String>,
    root_removed: bool,
    root: String,
}

impl Burst {
    fn new(root: String) -> Self {
        Self {
            root,
            ..Self::default()
        }
    }

    /// Takes the old name still waiting for its pair, so the caller may carry it into the next
    /// batch (WS-10.3). Called instead of letting [`Self::finish`] turn it into a deletion.
    fn take_pending_from(&mut self) -> Option<(String, Option<usize>)> {
        self.pending_from.take()
    }

    /// Puts a carried-over old name back, before anything is pushed.
    ///
    /// Before, strictly: `push` consults `pending_from` first, so this is what makes the carried
    /// name pair with the *first* notification of this batch and no other -- the same adjacency
    /// rule as within a batch, which is the rule that keeps unrelated files from being guessed
    /// into a rename.
    fn adopt_pending_from(&mut self, from: (String, Option<usize>)) {
        debug_assert!(self.changes.is_empty(), "adopted after the batch began");
        self.pending_from = Some(from);
    }

    fn push(&mut self, raw: Raw) {
        // A pending old name pairs only with the very next notification.
        if let Some((from, from_tracker)) = self.pending_from.take() {
            match &raw {
                Raw::RenameTo(to, tracker)
                    if from_tracker.is_none() || tracker.is_none() || from_tracker == *tracker =>
                {
                    let to = to.clone();
                    self.renamed(from, to);
                    return;
                }
                _ => self.deleted(from),
            }
        }
        match raw {
            Raw::Created(path) => self.created(path),
            Raw::Modified(path) => self.modified(path),
            Raw::Removed(path) => self.deleted(path),
            Raw::RenameFrom(path, tracker) => self.pending_from = Some((path, tracker)),
            Raw::RenameTo(path, _) => self.created(path),
            Raw::Renamed(from, to) => self.renamed(from, to),
            Raw::Rescan(scope) => {
                let scope = scope.unwrap_or_else(|| self.root.clone());
                self.add_rescan(scope);
            }
            Raw::Failure(message) => {
                self.failures.push(message);
                let root = self.root.clone();
                self.add_rescan(root);
            }
            Raw::RootRemoved => {
                self.root_removed = true;
                let root = self.root.clone();
                self.add_rescan(root);
            }
        }
    }

    fn add_rescan(&mut self, scope: String) {
        if self
            .rescan
            .iter()
            .any(|held| is_same_or_inside(&scope, held))
        {
            return;
        }
        self.rescan.retain(|held| !is_same_or_inside(held, &scope));
        self.rescan.push(scope);
        if self.rescan.len() > MAX_RESCAN_SCOPES {
            self.rescan = vec![self.root.clone()];
        }
    }

    /// Records that `paths` changed once the batch is over its bound: only their common folder
    /// is kept.
    fn widen_overflow(&mut self, paths: &[&str]) -> bool {
        let Some(scope) = self.overflow.take() else {
            return false;
        };
        let widened = paths
            .iter()
            .fold(scope, |scope, path| common_folder(&scope, path, &self.root));
        self.overflow = Some(widened);
        true
    }

    fn hold(&mut self, change: ResourceChange) {
        let path = change.path.clone();
        self.changes.push(Some(change));
        self.current.insert(path, self.changes.len() - 1);
        self.live += 1;
        if self.live > MAX_PENDING_CHANGES {
            self.overflow_now();
        }
    }

    fn overflow_now(&mut self) {
        self.modified_after.clear();
        let mut scope: Option<String> = None;
        for change in self.changes.drain(..).flatten() {
            for path in std::iter::once(change.path.as_str()).chain(change.from.as_deref()) {
                scope = Some(match scope {
                    Some(scope) => common_folder(&scope, path, &self.root),
                    None => parent_folder(path, &self.root),
                });
            }
        }
        self.current.clear();
        self.live = 0;
        self.overflow = Some(scope.unwrap_or_else(|| self.root.clone()));
    }

    fn kind_of(&self, path: &str) -> Option<(usize, ChangeKind)> {
        let index = *self.current.get(path)?;
        let change = self.changes[index].as_ref()?;
        Some((index, change.kind))
    }

    fn drop_change(&mut self, index: usize) {
        self.modified_after.remove(&index);
        if let Some(change) = self.changes[index].take() {
            if self.current.get(&change.path) == Some(&index) {
                self.current.remove(&change.path);
            }
            self.live -= 1;
        }
    }

    fn replace(&mut self, index: usize, change: ResourceChange) {
        if let Some(old) = &self.changes[index] {
            if self.current.get(&old.path) == Some(&index) {
                self.current.remove(&old.path);
            }
        }
        self.current.insert(change.path.clone(), index);
        self.changes[index] = Some(change);
    }

    fn created(&mut self, path: String) {
        if self.widen_overflow(&[&path]) {
            return;
        }
        match self.kind_of(&path) {
            None => self.hold(ResourceChange::new(ChangeKind::Created, path)),
            Some((index, ChangeKind::Deleted)) => {
                self.replace(index, ResourceChange::new(ChangeKind::Modified, path))
            }
            Some(_) => {}
        }
    }

    fn modified(&mut self, path: String) {
        if self.widen_overflow(&[&path]) {
            return;
        }
        match self.kind_of(&path) {
            None => self.hold(ResourceChange::new(ChangeKind::Modified, path)),
            Some((index, ChangeKind::Deleted)) => {
                self.replace(index, ResourceChange::new(ChangeKind::Modified, path))
            }
            Some((index, ChangeKind::Renamed)) => {
                // Reported after the rename, so a consumer applies them in that order.
                self.modified_after.insert(index);
            }
            Some(_) => {}
        }
    }

    fn deleted(&mut self, path: String) {
        if self.widen_overflow(&[&path]) {
            return;
        }
        match self.kind_of(&path) {
            None => self.hold(ResourceChange::new(ChangeKind::Deleted, path)),
            Some((index, ChangeKind::Created)) => self.drop_change(index),
            Some((index, ChangeKind::Modified)) => {
                self.replace(index, ResourceChange::new(ChangeKind::Deleted, path))
            }
            Some((_, ChangeKind::Deleted)) => {}
            Some((index, ChangeKind::Renamed)) => {
                let from = self.changes[index]
                    .as_ref()
                    .and_then(|change| change.from.clone())
                    .unwrap_or_default();
                self.drop_change(index);
                self.deleted(from);
            }
        }
    }

    fn renamed(&mut self, from: String, to: String) {
        if self.widen_overflow(&[&from, &to]) {
            return;
        }
        // A "rename" onto the same name moves nothing (a case-only rename is a different name).
        if from == to {
            self.modified(to);
            return;
        }
        // Whatever was held for the destination is superseded: the rename put something else
        // there, and the rename is what a consumer needs to know about that path now.
        if let Some((index, _)) = self.kind_of(&to) {
            self.drop_change(index);
        }
        match self.kind_of(&from) {
            Some((index, ChangeKind::Created)) => {
                self.drop_change(index);
                self.created(to);
            }
            Some((index, ChangeKind::Renamed)) => {
                let origin = self.changes[index]
                    .as_ref()
                    .and_then(|change| change.from.clone())
                    .unwrap_or_default();
                let written = self.modified_after.contains(&index);
                self.drop_change(index);
                if origin == to {
                    // Renamed away and back: nothing moved, though the content may have
                    // changed while it was away.
                    self.modified(to);
                } else {
                    self.renamed(origin, to.clone());
                    if written {
                        self.modified(to);
                    }
                }
            }
            Some((index, ChangeKind::Modified)) => {
                self.drop_change(index);
                self.hold(ResourceChange::renamed(from, to.clone()));
                self.modified(to);
            }
            _ => self.hold(ResourceChange::renamed(from, to)),
        }
    }

    /// Ends the burst: an unpaired old name is a deletion, and what remains is the batch.
    fn finish(mut self) -> (Vec<ResourceChange>, Vec<String>, Vec<String>, bool) {
        if let Some((from, _)) = self.pending_from.take() {
            self.deleted(from);
        }
        if let Some(scope) = self.overflow.take() {
            self.add_rescan(scope);
        }
        let mut changes = Vec::with_capacity(self.live + self.modified_after.len());
        for (index, change) in self.changes.into_iter().enumerate() {
            let Some(change) = change else { continue };
            let written = self
                .modified_after
                .contains(&index)
                .then(|| change.path.clone());
            changes.push(change);
            if let Some(path) = written {
                changes.push(ResourceChange::new(ChangeKind::Modified, path));
            }
        }
        (changes, self.rescan, self.failures, self.root_removed)
    }
}

/// Whether `path` is `folder` or inside it, per segment. Both are cleaned paths from the same
/// watch, so they share one spelling and an exact segment comparison is the right one.
fn is_same_or_inside(path: &str, folder: &str) -> bool {
    path == folder
        || path
            .strip_prefix(folder)
            .is_some_and(|rest| rest.starts_with('/') || folder.ends_with('/'))
}

fn parent_folder(path: &str, root: &str) -> String {
    match path.rfind('/') {
        Some(cut) if is_same_or_inside(&path[..cut], root) && cut > 0 => path[..cut].to_string(),
        _ => root.to_string(),
    }
}

/// The deepest folder containing both `folder` and `path`, never above `root`.
fn common_folder(folder: &str, path: &str, root: &str) -> String {
    let mut common = folder.to_string();
    while !is_same_or_inside(path, &common) {
        let parent = parent_folder(&common, root);
        if parent == common {
            return root.to_string();
        }
        common = parent;
    }
    if is_same_or_inside(&common, root) {
        common
    } else {
        root.to_string()
    }
}

// ---------------------------------------------------------------------------------------------
// The watcher: one generation per watch, emitting only while it is live
// ---------------------------------------------------------------------------------------------

/// Increases for every watch started in this process. Each batch and status carries the
/// generation that produced it, so a consumer can tell a late event from a previous watch.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// A live watch. Dropping it ends the watch: its generation stops emitting -- checked under
/// the same lock every emission takes, so nothing from it can be delivered afterwards -- and
/// the OS watch and its thread are released, discarding any burst still being collected.
pub struct ResourceWatch {
    generation: u64,
    live: Arc<Mutex<bool>>,
    _watcher: RecommendedWatcher,
}

impl ResourceWatch {
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

impl Drop for ResourceWatch {
    fn drop(&mut self) {
        match self.live.lock() {
            Ok(mut live) => *live = false,
            Err(poisoned) => *poisoned.into_inner() = false,
        }
    }
}

fn emit_if_live(live: &Mutex<bool>, emit: &dyn Fn(WatchOutput), output: WatchOutput) {
    if let Ok(live) = live.lock() {
        if *live {
            emit(output);
        }
    }
}

/// Settled bursts waiting for attribution. Small, because the point of the queue is to let the
/// watcher thread keep receiving while Git is asked about the batch before it -- not to hold a
/// backlog. Past this the batches collapse into a rescan, which is both cheaper and, for a
/// workspace changing this fast, more accurate than a list of individual changes.
const ATTRIBUTION_QUEUE: usize = 8;

/// How long the watcher thread will wait for room in that queue before giving up on detail and
/// asking for a rescan instead. Long enough to ride out one slow `git status`, short enough that
/// the thread is back to receiving events well inside the OS buffer's own patience.
const ATTRIBUTION_HANDOFF: Duration = Duration::from_millis(250);

/// Puts `job` on `queue`, waiting up to `bound` for room. `Err` means it did not go: the queue
/// stayed full for the whole of `bound`, or the worker is gone.
///
/// Written out rather than `SyncSender::send_timeout`, which is still unstable (`std_internals`)
/// and so not available to a crate on stable. The polling interval only decides how promptly
/// room is noticed, not how long is waited.
fn hand_over(
    queue: &std::sync::mpsc::SyncSender<Attribution>,
    job: Attribution,
    bound: Duration,
) -> Result<(), ()> {
    use std::sync::mpsc::TrySendError;
    let deadline = Instant::now() + bound;
    let mut waiting = job;
    loop {
        match queue.try_send(waiting) {
            Ok(()) => return Ok(()),
            // The worker is gone: the watch is being dropped, and nothing is waiting for this.
            Err(TrySendError::Disconnected(_)) => return Err(()),
            Err(TrySendError::Full(job)) => {
                if Instant::now() >= deadline {
                    return Err(());
                }
                waiting = job;
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

/// One settled burst on its way to being emitted: everything `burst.finish()` produced, plus the
/// working trees [`ExpectedWrites::attribute`] still wants Git asked about.
struct Attribution {
    changes: Vec<ResourceChange>,
    rescan: Vec<String>,
    working_trees: Vec<(String, u64)>,
    failure: Option<String>,
    root_removed: bool,
}

/// Watches `root` recursively and reports typed batches through `emit`, starting with a
/// `Watching` status. `root` should be the canonical root the workspace was opened with.
pub fn start_resource_watcher<F>(
    root: &Path,
    expected: Arc<ExpectedWrites>,
    emit: F,
) -> Result<ResourceWatch, String>
where
    // `Sync` as well as `Send` (WS-10.2): the collecting thread and the attributing thread both
    // hold it, through one `Arc`.
    F: Fn(WatchOutput) + Send + Sync + 'static,
{
    if !root.is_dir() {
        return Err(format!("Cannot watch {}: not a directory", root.display()));
    }
    let generation = GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
    let root_clean = clean_path_str(root);
    // Bounded (WS-10.3): an unbounded channel grows without limit while the thread is busy, so
    // a tree being written faster than it can be described became memory rather than back
    // pressure. `try_send`, never `send`, because this closure runs on the backend's own thread
    // and blocking it would stall the notifications themselves.
    let (sender, receiver) = std::sync::mpsc::sync_channel(EVENT_QUEUE);
    let overflowed = Arc::new(AtomicBool::new(false));
    let handler_overflowed = Arc::clone(&overflowed);
    let mut watcher = notify::recommended_watcher(move |event| {
        if sender.try_send(event).is_err() {
            // Dropped, and said so: the watcher thread turns this into a rescan, which is the
            // one honest thing to report when the detail is gone.
            handler_overflowed.store(true, Ordering::Relaxed);
        }
    })
    .map_err(|e| e.to_string())?;
    watcher
        .watch(root, RecursiveMode::Recursive)
        .map_err(|e| e.to_string())?;

    let live = Arc::new(Mutex::new(true));
    emit_if_live(
        &live,
        &emit,
        WatchOutput::Status(WatcherStatus {
            generation,
            root: root_clean.clone(),
            state: WatcherState::Watching,
            message: None,
        }),
    );

    let root = root.to_path_buf();

    // Attribution runs here, not on the watcher thread (WS-10.2): asking Git about a burst of a
    // few thousand changes is several processes, and every file event in the workspace used to
    // wait behind them.
    //
    // *Every* batch goes through this queue, including the ones needing no Git at all. Routing
    // only the slow ones would let a later cheap batch overtake an earlier slow one, and a
    // create arriving after the delete that followed it is worse than either arriving late. One
    // queue, so the order out is the order in.
    let (handoff, jobs) = std::sync::mpsc::sync_channel::<Attribution>(ATTRIBUTION_QUEUE);
    let emit = Arc::new(emit);
    let worker_emit = Arc::clone(&emit);
    let worker_live = Arc::clone(&live);
    let worker_root = root_clean.clone();
    let worker_expected = Arc::clone(&expected);
    std::thread::spawn(move || {
        let status = |state, message: Option<String>| {
            WatchOutput::Status(WatcherStatus {
                generation,
                root: worker_root.clone(),
                state,
                message,
            })
        };
        // Ends when the watcher thread drops the sender, which is when the watch is dropped.
        while let Ok(mut job) = jobs.recv() {
            ExpectedWrites::attribute_git(&job.working_trees, &mut job.changes);
            // After attribution, so a temporary file's events are gone whether or not the
            // watcher gave us a rename pair to collapse them with (#678).
            worker_expected.swallow_transients(&mut job.changes);
            if !job.changes.is_empty() || !job.rescan.is_empty() {
                emit_if_live(
                    &worker_live,
                    &*worker_emit,
                    WatchOutput::Changes(ResourceChangeBatch {
                        generation,
                        root: worker_root.clone(),
                        changes: job.changes,
                        rescan: job.rescan,
                    }),
                );
            }
            // Emitted from here, after the batch it belongs with, for the same reason the
            // batches share one queue: a failure that overtook the changes it explains would
            // read as being about the ones after it.
            if job.root_removed {
                eprintln!("Watched folder was removed: {worker_root}");
                emit_if_live(
                    &worker_live,
                    &*worker_emit,
                    status(
                        WatcherState::Failed,
                        Some("The watched folder was removed.".into()),
                    ),
                );
            } else if let Some(message) = job.failure {
                eprintln!("Watching {worker_root} failed: {message}");
                emit_if_live(
                    &worker_live,
                    &*worker_emit,
                    status(WatcherState::Failed, Some(message)),
                );
            }
        }
    });

    std::thread::spawn(move || {
        // Set when a batch could not be handed over: the next one that can carries a rescan of
        // the root, so the detail that was dropped is replaced by an instruction to re-read
        // rather than by silence.
        let mut dropped_detail = false;
        // An old name waiting for its pair across a batch boundary, and when the wait began
        // (WS-10.3). At most one, so the carry cannot accumulate.
        let mut carried: Option<((String, Option<usize>), Instant)> = None;
        loop {
            // The first notification of the next batch. Bounded while something is carried --
            // waiting for ever would mean a real deletion was never reported at all, which is a
            // worse answer than reporting it half a second late.
            let first = match &carried {
                Some((_, since)) => {
                    match receiver.recv_timeout(RENAME_GRACE.saturating_sub(since.elapsed())) {
                        Ok(event) => event,
                        // The pair never came: the old name was a deletion after all. Reported
                        // through a burst of its own, so `finish` converts it exactly as it
                        // always has, rather than by a second spelling of that rule here.
                        Err(RecvTimeoutError::Timeout) => {
                            let mut alone = Burst::new(root_clean.clone());
                            if let Some((from, _)) = carried.take() {
                                alone.adopt_pending_from(from);
                            }
                            let (mut changes, rescan, failures, root_removed) = alone.finish();
                            let working_trees = expected.attribute(&mut changes);
                            let job = Attribution {
                                changes,
                                rescan,
                                working_trees,
                                failure: failures.last().cloned(),
                                root_removed,
                            };
                            if hand_over(&handoff, job, ATTRIBUTION_HANDOFF).is_err() {
                                dropped_detail = true;
                            }
                            continue;
                        }
                        // The watch was dropped. The carried name goes with it: the workspace is
                        // closed and there is nobody to tell.
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                None => match receiver.recv() {
                    Ok(event) => event,
                    Err(_) => return,
                },
            };
            let mut burst = Burst::new(root_clean.clone());
            // Before the first push, which is what makes a carried name pair with the first
            // notification of this batch and with nothing else.
            if let Some((from, _)) = carried.take() {
                burst.adopt_pending_from(from);
            }
            // Notifications were lost while this thread was busy. Pushed as a rescan through the
            // burst's own collapse machinery, so it is reduced and reported the way a backend's
            // own rescan already is -- and pushed first, so it covers everything in this batch.
            if overflowed.swap(false, Ordering::Relaxed) {
                // Drained first: what is queued is already covered by the rescan, and describing
                // it would be work spent on detail that is known to be incomplete.
                while receiver.try_recv().is_ok() {}
                burst.push(Raw::Rescan(None));
            }
            for raw in normalize(first, &root) {
                burst.push(raw);
            }
            let started = Instant::now();
            loop {
                let left = MAX_BATCH_LATENCY.saturating_sub(started.elapsed());
                if left.is_zero() {
                    break;
                }
                match receiver.recv_timeout(SETTLE.min(left)) {
                    Ok(next) => {
                        for raw in normalize(next, &root) {
                            burst.push(raw);
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => break,
                    // The watch was dropped: the workspace closed, and so does this burst.
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            // Taken before `finish`, which would otherwise turn it into a deletion.
            carried = burst.take_pending_from().map(|from| (from, Instant::now()));
            let (mut changes, mut rescan, failures, root_removed) = burst.finish();
            // The cheap half: a lock and a comparison. The processes happen on the worker.
            let working_trees = expected.attribute(&mut changes);
            if std::mem::take(&mut dropped_detail) {
                // A batch before this one could not be handed over. Its changes are gone, so
                // this one asks for the whole root to be re-read; whatever was in it is covered
                // by that, and the rescan the explorer already knows how to do.
                rescan = vec![root_clean.clone()];
            }
            let job = Attribution {
                changes,
                rescan,
                working_trees,
                failure: failures.last().cloned(),
                root_removed,
            };
            // The one place this thread waits, and it waits for a quarter of a second rather
            // than for Git. Past that the detail is given up instead of the thread -- a watcher
            // that stops receiving loses events the OS cannot hold for ever, and a rescan says
            // "look again" where silence says "nothing happened".
            if hand_over(&handoff, job, ATTRIBUTION_HANDOFF).is_err() {
                dropped_detail = true;
            }
        }
    });

    Ok(ResourceWatch {
        generation,
        live,
        _watcher: watcher,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_scratch::Scratch;
    use notify::event::{CreateKind, Flag, RemoveKind};
    use std::fs;
    use std::path::PathBuf;

    const ROOT: &str = "/w";

    /// A job with nothing in it, for the tests that are about the queue rather than the contents.
    fn empty_job() -> Attribution {
        Attribution {
            changes: Vec::new(),
            rescan: Vec::new(),
            working_trees: Vec::new(),
            failure: None,
            root_removed: false,
        }
    }

    /// WS-10.2: the handoff waits for room, and then stops waiting.
    ///
    /// Both halves matter. Not waiting at all would make a single slow `git status` cost the
    /// detail of whatever arrived during it; waiting indefinitely would put the watcher thread
    /// back behind Git, which is the thing being fixed -- and a watcher that stops receiving
    /// loses events the OS will not hold for ever.
    #[test]
    fn a_batch_waits_for_room_in_the_queue_and_gives_up_rather_than_waiting_for_ever() {
        let (queue, held) = std::sync::mpsc::sync_channel::<Attribution>(2);

        // Room: it goes straight in.
        let quick = Instant::now();
        assert!(hand_over(&queue, empty_job(), Duration::from_secs(5)).is_ok());
        assert!(hand_over(&queue, empty_job(), Duration::from_secs(5)).is_ok());
        assert!(
            quick.elapsed() < Duration::from_millis(500),
            "a queue with room is not waited on"
        );

        // Full, and nothing is reading: it waits its bound and then declines.
        let bound = Duration::from_millis(120);
        let waited = Instant::now();
        assert!(hand_over(&queue, empty_job(), bound).is_err());
        let took = waited.elapsed();
        assert!(took >= bound, "gave up after {took:?}, before its bound");
        // Generously, because this is a sleep loop on a machine running other tests: what is
        // being checked is that it is bounded at all, not that it is punctual.
        assert!(took < bound * 20, "waited {took:?}, far past its bound");

        // Room again, because something read: the next batch goes in.
        drop(held.recv().expect("a job was queued"));
        assert!(hand_over(&queue, empty_job(), bound).is_ok());

        // The worker gone is not something to wait for.
        drop(held);
        let gone = Instant::now();
        assert!(hand_over(&queue, empty_job(), Duration::from_secs(30)).is_err());
        assert!(
            gone.elapsed() < Duration::from_millis(500),
            "a dropped queue is answered at once, not waited out"
        );
    }

    /// A change as the tests compare it: kind, path, and the old path of a rename.
    type Summary = (ChangeKind, String, Option<String>);

    fn run(raws: Vec<Raw>) -> (Vec<Summary>, Vec<String>) {
        let mut burst = Burst::new(ROOT.into());
        for raw in raws {
            burst.push(raw);
        }
        let (changes, rescan, _, _) = burst.finish();
        let changes = changes
            .into_iter()
            .map(|change| (change.kind, change.path, change.from))
            .collect();
        (changes, rescan)
    }

    fn p(path: &str) -> String {
        format!("{ROOT}/{path}")
    }
    fn created(path: &str) -> Raw {
        Raw::Created(p(path))
    }
    fn modified(path: &str) -> Raw {
        Raw::Modified(p(path))
    }
    fn removed(path: &str) -> Raw {
        Raw::Removed(p(path))
    }
    fn from(path: &str) -> Raw {
        Raw::RenameFrom(p(path), None)
    }
    fn to(path: &str) -> Raw {
        Raw::RenameTo(p(path), None)
    }
    fn change(kind: ChangeKind, path: &str) -> Summary {
        (kind, p(path), None)
    }
    fn renamed(old: &str, new: &str) -> Summary {
        (ChangeKind::Renamed, p(new), Some(p(old)))
    }

    #[test]
    fn a_creation_followed_by_writes_is_one_creation() {
        let (changes, _) = run(vec![created("a"), modified("a"), modified("a")]);
        assert_eq!(changes, [change(ChangeKind::Created, "a")]);
    }

    #[test]
    fn repeated_writes_are_one_modification() {
        let (changes, _) = run(vec![modified("a"); 50]);
        assert_eq!(changes, [change(ChangeKind::Modified, "a")]);
    }

    #[test]
    fn a_file_created_and_deleted_in_one_burst_never_existed() {
        let (changes, _) = run(vec![created("a"), modified("a"), removed("a")]);
        assert!(changes.is_empty());
    }

    #[test]
    fn deleted_and_recreated_is_modified_and_modified_then_deleted_is_deleted() {
        let (changes, _) = run(vec![
            removed("a"),
            created("a"),
            modified("b"),
            removed("b"),
        ]);
        assert_eq!(
            changes,
            [
                change(ChangeKind::Modified, "a"),
                change(ChangeKind::Deleted, "b")
            ]
        );
    }

    #[test]
    fn an_old_name_followed_by_its_new_name_is_one_rename() {
        let (changes, _) = run(vec![from("a"), to("b")]);
        assert_eq!(changes, [renamed("a", "b")]);
        // A case-only rename is a rename, not a no-op: the names are different.
        let (changes, _) = run(vec![from("readme.md"), to("README.md")]);
        assert_eq!(changes, [renamed("readme.md", "README.md")]);
    }

    #[test]
    fn a_rename_that_cannot_be_paired_is_a_deletion_and_a_creation() {
        // Something else arrives between the halves: never guess that they belong together.
        let (changes, _) = run(vec![from("a"), created("c"), to("b")]);
        assert_eq!(
            changes,
            [
                change(ChangeKind::Deleted, "a"),
                change(ChangeKind::Created, "c"),
                change(ChangeKind::Created, "b"),
            ]
        );
        // An old name still waiting when the burst ends.
        let (changes, _) = run(vec![modified("x"), from("a")]);
        assert_eq!(
            changes,
            [
                change(ChangeKind::Modified, "x"),
                change(ChangeKind::Deleted, "a")
            ]
        );
        // A new name with no old name before it.
        let (changes, _) = run(vec![to("b")]);
        assert_eq!(changes, [change(ChangeKind::Created, "b")]);
    }

    #[test]
    fn halves_with_different_trackers_are_not_paired() {
        let (changes, _) = run(vec![
            Raw::RenameFrom(p("a"), Some(1)),
            Raw::RenameTo(p("b"), Some(2)),
        ]);
        assert_eq!(
            changes,
            [
                change(ChangeKind::Deleted, "a"),
                change(ChangeKind::Created, "b")
            ]
        );
        let (changes, _) = run(vec![
            Raw::RenameFrom(p("a"), Some(7)),
            Raw::RenameTo(p("b"), Some(7)),
        ]);
        assert_eq!(changes, [renamed("a", "b")]);
    }

    #[test]
    fn an_atomic_save_is_a_change_to_the_target_and_the_temporary_file_never_surfaces() {
        let (changes, _) = run(vec![
            created(".a.ts.tmp.1"),
            modified(".a.ts.tmp.1"),
            from(".a.ts.tmp.1"),
            to("a.ts"),
        ]);
        assert_eq!(changes, [change(ChangeKind::Created, "a.ts")]);
    }

    #[test]
    fn a_rename_and_a_write_keep_their_order_either_way_round() {
        let (changes, _) = run(vec![from("a"), to("b"), modified("b")]);
        assert_eq!(
            changes,
            [renamed("a", "b"), change(ChangeKind::Modified, "b")]
        );
        let (changes, _) = run(vec![modified("a"), from("a"), to("b")]);
        assert_eq!(
            changes,
            [renamed("a", "b"), change(ChangeKind::Modified, "b")]
        );
    }

    #[test]
    fn chained_renames_collapse_and_renaming_back_is_only_a_possible_modification() {
        let (changes, _) = run(vec![from("a"), to("b"), from("b"), to("c")]);
        assert_eq!(changes, [renamed("a", "c")]);
        let (changes, _) = run(vec![from("a"), to("b"), from("b"), to("a")]);
        assert_eq!(changes, [change(ChangeKind::Modified, "a")]);
        let (changes, _) = run(vec![from("a"), to("b"), removed("b")]);
        assert_eq!(changes, [change(ChangeKind::Deleted, "a")]);
    }

    #[test]
    fn a_directory_rename_is_one_change_not_one_per_child() {
        let (changes, _) = run(vec![from("src/components"), to("src/ui")]);
        assert_eq!(changes, [renamed("src/components", "src/ui")]);
    }

    #[test]
    fn a_burst_past_its_bound_becomes_a_rescan_of_the_folder_it_touched() {
        let mut burst = Burst::new(ROOT.into());
        for index in 0..MAX_PENDING_CHANGES + 100 {
            burst.push(created(&format!("target/debug/deps/f{index}.o")));
            assert!(burst.live <= MAX_PENDING_CHANGES, "memory stays bounded");
        }
        burst.push(modified("target/debug/build/x"));
        let (changes, rescan, _, _) = burst.finish();
        assert!(
            changes.is_empty(),
            "individual changes are dropped once over the bound"
        );
        assert_eq!(rescan, [p("target/debug")]);

        // Spread across the workspace, the common folder is the root.
        let mut burst = Burst::new(ROOT.into());
        for index in 0..MAX_PENDING_CHANGES + 1 {
            burst.push(created(&format!("a{}/f{index}", index % 2)));
        }
        let (_, rescan, _, _) = burst.finish();
        assert_eq!(rescan, [ROOT.to_string()]);
    }

    /// Two bursts, the way the watcher loop runs them: the second adopts what the first was
    /// still holding. This is the seam the carry-over is made of.
    fn across_a_boundary(first: Vec<Raw>, second: Vec<Raw>) -> (Vec<Summary>, Vec<Summary>) {
        let mut one = Burst::new(ROOT.into());
        for raw in first {
            one.push(raw);
        }
        let carried = one.take_pending_from();
        let summarise = |burst: Burst| -> Vec<Summary> {
            burst
                .finish()
                .0
                .into_iter()
                .map(|change| (change.kind, change.path, change.from))
                .collect()
        };
        let before = summarise(one);

        let mut two = Burst::new(ROOT.into());
        // Before the first push, exactly as the loop does it.
        if let Some(from) = carried {
            two.adopt_pending_from(from);
        }
        for raw in second {
            two.push(raw);
        }
        (before, summarise(two))
    }

    /// WS-10.3: a rename whose two notifications fall either side of a batch boundary is still a
    /// rename.
    ///
    /// A batch ends on a settle gap or a latency ceiling, and nothing stopped that landing
    /// between the old name and the new one. The old name was then reported as a *deletion* --
    /// so an open document for a renamed file was closed rather than followed, which is the user
    /// losing their place in a file they only moved.
    #[test]
    fn a_rename_split_across_a_batch_boundary_is_still_one_rename() {
        let (before, after) = across_a_boundary(vec![from("a.ts")], vec![to("b.ts")]);
        assert!(
            before.is_empty(),
            "the first batch reports nothing about it yet, {before:?}"
        );
        assert_eq!(after, [renamed("a.ts", "b.ts")]);

        // And the rest of the first batch is unaffected: only the unpaired name is carried.
        let (before, after) = across_a_boundary(
            vec![created("kept.ts"), from("a.ts")],
            vec![to("b.ts"), modified("later.ts")],
        );
        assert_eq!(before, [change(ChangeKind::Created, "kept.ts")]);
        assert_eq!(
            after,
            [
                renamed("a.ts", "b.ts"),
                change(ChangeKind::Modified, "later.ts")
            ]
        );
    }

    /// WS-10.3: and the adjacency rule is unchanged by the carry.
    ///
    /// The carried name pairs with the first notification of the next batch or with nothing. A
    /// rename is never guessed between two files that merely changed near each other -- that
    /// would move a document to a path the user never named, which is worse than the deletion
    /// this is fixing.
    #[test]
    fn a_carried_name_pairs_with_the_first_notification_of_the_next_batch_and_no_other() {
        // Something unrelated first: the carried name was a deletion, and the new name a
        // creation, exactly as within one batch.
        let (_, after) = across_a_boundary(
            vec![from("a.ts")],
            vec![modified("unrelated.ts"), to("b.ts")],
        );
        assert_eq!(
            after,
            [
                change(ChangeKind::Deleted, "a.ts"),
                change(ChangeKind::Modified, "unrelated.ts"),
                change(ChangeKind::Created, "b.ts"),
            ]
        );

        // Tracker ids that disagree are not a pair either, carried or not.
        let mut one = Burst::new(ROOT.into());
        one.push(Raw::RenameFrom(p("a.ts"), Some(1)));
        let carried = one.take_pending_from().expect("the old name is held");
        let mut two = Burst::new(ROOT.into());
        two.adopt_pending_from(carried);
        two.push(Raw::RenameTo(p("b.ts"), Some(2)));
        let after: Vec<Summary> = two
            .finish()
            .0
            .into_iter()
            .map(|change| (change.kind, change.path, change.from))
            .collect();
        assert_eq!(
            after,
            [
                change(ChangeKind::Deleted, "a.ts"),
                change(ChangeKind::Created, "b.ts"),
            ],
            "different trackers are different files"
        );

        // Nothing follows at all: still the deletion it always was, which is what the loop
        // reports when the grace period passes.
        let mut alone = Burst::new(ROOT.into());
        alone.adopt_pending_from((p("a.ts"), None));
        let after: Vec<Summary> = alone
            .finish()
            .0
            .into_iter()
            .map(|change| (change.kind, change.path, change.from))
            .collect();
        assert_eq!(after, [change(ChangeKind::Deleted, "a.ts")]);
    }

    /// WS-10.3: the grace period is half a second, and saying so here is what stops it growing
    /// quietly.
    ///
    /// It is the delay added to every real deletion that happens to be the last thing in a
    /// batch, so it is a cost paid in the common case to be right about the rare one. The loop
    /// cannot be driven from a test -- its channel is created inside `start_resource_watcher`
    /// and there is no way in -- so the bound is asserted where it is declared.
    #[test]
    fn the_rename_grace_period_stays_short() {
        assert!(
            RENAME_GRACE <= Duration::from_millis(500),
            "{RENAME_GRACE:?} is long enough for a user to notice a deletion missing"
        );
        assert!(
            RENAME_GRACE < SETTLE + MAX_BATCH_LATENCY,
            "a carried name must not outlive the batch that could pair it"
        );
    }

    /// WS-10.3: notifications lost to a full channel become a rescan, through the collapse the
    /// burst already does for a backend's own rescan.
    ///
    /// The changes that *did* arrive are still reported. They are true, merely incomplete, and
    /// the rescan beside them is what says so.
    #[test]
    fn a_full_event_channel_is_reported_as_a_rescan_of_everything() {
        let (changes, rescan) = run(vec![Raw::Rescan(None), created("a.ts"), modified("b/c.ts")]);
        assert_eq!(
            rescan,
            [ROOT.to_string()],
            "one scope, the root: nothing narrower is known once notifications were dropped"
        );
        assert_eq!(
            changes,
            [
                change(ChangeKind::Created, "a.ts"),
                change(ChangeKind::Modified, "b/c.ts"),
            ],
            "what did arrive is still reported"
        );

        // And the queue being full twice in one batch is still one scope, not two.
        let (_, rescan) = run(vec![Raw::Rescan(None), created("a.ts"), Raw::Rescan(None)]);
        assert_eq!(rescan, [ROOT.to_string()]);
    }

    #[test]
    fn rescans_are_scoped_merged_and_bounded() {
        let (_, rescan) = run(vec![
            Raw::Rescan(Some(p("a/b"))),
            Raw::Rescan(Some(p("a"))),
            Raw::Rescan(Some(p("a/c"))),
            Raw::Rescan(Some(p("z"))),
        ]);
        assert_eq!(rescan, [p("a"), p("z")]);
        let (_, rescan) = run(vec![Raw::Rescan(None)]);
        assert_eq!(rescan, [ROOT.to_string()]);
        let many = (0..MAX_RESCAN_SCOPES + 1)
            .map(|index| Raw::Rescan(Some(p(&format!("d{index}")))))
            .collect();
        let (_, rescan) = run(many);
        assert_eq!(rescan, [ROOT.to_string()]);
    }

    #[test]
    fn a_failure_or_a_removed_root_asks_for_a_rescan_of_everything() {
        let mut burst = Burst::new(ROOT.into());
        burst.push(Raw::Failure("boom".into()));
        let (_, rescan, failures, removed) = burst.finish();
        assert_eq!(
            (rescan, failures, removed),
            (vec![ROOT.into()], vec!["boom".into()], false)
        );
        let mut burst = Burst::new(ROOT.into());
        burst.push(Raw::RootRemoved);
        let (_, rescan, _, removed) = burst.finish();
        assert_eq!((rescan, removed), (vec![ROOT.to_string()], true));
    }

    #[test]
    fn common_folders_stop_at_the_root_and_respect_segments() {
        assert_eq!(common_folder("/w/a/b", "/w/a/c/d", "/w"), "/w/a");
        assert_eq!(common_folder("/w/src", "/w/src2/x", "/w"), "/w");
        assert_eq!(common_folder("/w/a", "/elsewhere/x", "/w"), "/w");
        assert!(is_same_or_inside("C:/x", "C:/"));
        assert!(!is_same_or_inside("/w/src2", "/w/src"));
    }

    /// Random bursts over a handful of paths: whatever the order, the result is the same on
    /// every run, stays bounded, and holds at most one change per path -- except a rename
    /// followed by a modification of its new name.
    #[test]
    fn properties_of_coalescing_over_random_bursts() {
        let mut state = 0x2545_f491_u64;
        let mut next = move |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound as u64) as usize
        };
        let names = ["a", "b", "c", "d/e"];
        for _ in 0..3000 {
            let raws: Vec<Raw> = (0..next(12))
                .map(|_| {
                    let name = names[next(names.len())];
                    match next(6) {
                        0 => created(name),
                        1 => modified(name),
                        2 => removed(name),
                        3 => from(name),
                        4 => to(name),
                        _ => Raw::Renamed(p(name), p(names[next(names.len())])),
                    }
                })
                .collect();
            let first = run(raws.clone());
            assert_eq!(first, run(raws.clone()), "deterministic: {raws:?}");
            assert!(first.0.len() <= raws.len());
            for name in names {
                let about: Vec<_> = first.0.iter().filter(|c| c.1 == p(name)).collect();
                let renamed_then_modified = about.len() == 2
                    && about[0].0 == ChangeKind::Renamed
                    && about[1].0 == ChangeKind::Modified;
                assert!(
                    about.len() <= 1 || renamed_then_modified,
                    "{raws:?} -> {first:?}"
                );
            }
        }
    }

    // --- normalize ---------------------------------------------------------------------------

    fn event(kind: EventKind, paths: &[&str]) -> notify::Result<notify::Event> {
        let mut event = notify::Event::new(kind);
        for path in paths {
            event = event.add_path(PathBuf::from(path));
        }
        Ok(event)
    }

    /// WS-7.1: a copy's staging tree is not reported, and `file_tree` still marks it the way
    /// this filter looks for it.
    ///
    /// The two live in different modules, so the agreement between them is the kind that breaks
    /// quietly: a renamed marker would leave the filter matching nothing and every staged copy
    /// arriving as a burst of changes credited to nobody.
    #[test]
    fn a_copys_staging_tree_is_not_reported_and_the_marker_is_the_one_file_tree_writes() {
        let root = Path::new("/w");
        let staging = crate::file_tree::staging_name(Path::new("/w/project/thing")).unwrap();
        assert!(
            is_app_scratch(&staging, root),
            "file_tree's own staging name is filtered: {}",
            staging.display(),
        );
        // And everything inside it, which is where the burst would come from.
        assert!(is_app_scratch(&staging.join("deep/a.ts"), root));
        assert!(!reported(&staging.join("deep/a.ts"), root));

        // The destination itself is reported: it is the copy, and the window has to learn of it.
        assert!(reported(Path::new("/w/project/thing"), root));
        assert!(reported(Path::new("/w/project/thing/deep/a.ts"), root));
        // So is an ordinary hidden folder: this filters the app's marker, not dot-names.
        assert!(reported(Path::new("/w/.vscode/settings.json"), root));
        assert!(reported(Path::new("/w/.env"), root));
        // Both exceptions, and only those two.
        assert!(!reported(Path::new("/w/.git/index"), root));
    }

    #[test]
    fn folders_named_like_build_output_are_reported_and_only_git_internals_are_not() {
        let root = Path::new("/w");
        for path in [
            "/w/src/build/a.ts",
            "/w/src/dist/a.ts",
            "/w/src/target/a.ts",
            "/w/src/node_modules/a.ts",
            "/w/src/.cache/a.ts",
            "/w/packages/foo/node_modules/x/index.js",
            "/w/build/index.html",
            "/w/.github/workflows/ci.yml",
        ] {
            let raws = normalize(event(EventKind::Create(CreateKind::File), &[path]), root);
            assert_eq!(raws, [Raw::Created(path.to_string())], "{path}");
        }
        for path in [
            "/w/.git/index",
            "/w/.git/refs/heads/main",
            "/w/sub/.git/HEAD",
        ] {
            let raws = normalize(event(EventKind::Create(CreateKind::File), &[path]), root);
            assert!(raws.is_empty(), "{path}");
        }
    }

    #[test]
    fn notify_events_become_the_matching_operations() {
        let root = Path::new("/w");
        let rename = |mode| EventKind::Modify(ModifyKind::Name(mode));
        assert_eq!(
            normalize(event(rename(RenameMode::From), &["/w/a"]), root),
            [Raw::RenameFrom("/w/a".into(), None)]
        );
        assert_eq!(
            normalize(event(rename(RenameMode::To), &["/w/b"]), root),
            [Raw::RenameTo("/w/b".into(), None)]
        );
        assert_eq!(
            normalize(event(rename(RenameMode::Both), &["/w/a", "/w/b"]), root),
            [Raw::Renamed("/w/a".into(), "/w/b".into())]
        );
        assert_eq!(
            normalize(event(EventKind::Remove(RemoveKind::File), &["/w/a"]), root),
            [Raw::Removed("/w/a".into())]
        );
        assert_eq!(
            normalize(event(EventKind::Remove(RemoveKind::Folder), &["/w"]), root),
            [Raw::RootRemoved]
        );
        assert!(normalize(
            event(EventKind::Access(notify::event::AccessKind::Any), &["/w/a"]),
            root
        )
        .is_empty());
        let rescan = notify::Event::new(EventKind::Other).set_flag(Flag::Rescan);
        assert_eq!(normalize(Ok(rescan), root), [Raw::Rescan(None)]);
        let failed = normalize(Err(notify::Error::generic("gone")), root);
        assert!(matches!(failed.as_slice(), [Raw::Failure(message)] if message.contains("gone")));
    }

    fn temp(label: &str) -> Scratch {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("yavin-events-{label}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        Scratch::new(dir)
    }

    // --- the real watcher --------------------------------------------------------------------

    struct Recorder {
        outputs: Arc<Mutex<Vec<WatchOutput>>>,
    }

    impl Recorder {
        fn start(root: &Path, expected: Arc<ExpectedWrites>) -> (Recorder, ResourceWatch) {
            let outputs = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&outputs);
            let watch = start_resource_watcher(root, expected, move |output| {
                sink.lock().unwrap().push(output)
            })
            .unwrap();
            (Recorder { outputs }, watch)
        }

        /// Drops whatever the test's own setup produced, and does not return until it has all
        /// arrived (WS-10.4).
        ///
        /// A barrier, because neither a sleep nor a wait for quiet can do this: Windows reports a
        /// folder's `Modified` for work done *before* the watch attached, and before the first
        /// event turns up "nothing yet" and "nothing more" look exactly alike. So this writes one
        /// file and waits for it. The platform queues its creation behind everything the setup
        /// did, and the watcher reports in order, so once it is seen the setup's events are in --
        /// and `arrived` waits out the rest of its batch, which is where a sibling folder's
        /// `Modified` would be. The file is left in place: deleting it would only make another
        /// event, and no test here enumerates the root.
        fn drain_setup(&self, dir: &Path) {
            let barrier = dir.join("setup-barrier");
            fs::write(&barrier, "").unwrap();
            self.arrived(&[&[&clean_path_str(&barrier)]], "the setup barrier");
            self.clear();
        }

        /// Waits until every group in `wanted` has a path reported, *and* nothing new has been
        /// recorded for a settle period, then returns every change reported so far.
        ///
        /// This is what a phase boundary needs, and `settled` below is not it (WS-10.4). A sleep
        /// asserts that the previous phase's events have all been delivered; on a loaded two-core
        /// runner that is false, because Windows can report a folder's `Modified` later than three
        /// settle periods. `clear` then files it under the *next* phase, and an assertion that
        /// every change in a phase belongs to one operation sees two. That is how this test failed
        /// the `rust` job of a pull request whose diff does not touch this crate at all.
        ///
        /// So: wait for the events themselves. Each group is satisfied by any one of its paths,
        /// which is how a phase says "the copy root or the file under it, whichever the platform
        /// reports". `CEILING` is not a timing assumption -- the normal case returns as soon as
        /// the events are in -- it only makes a broken watcher fail as a timeout rather than hang.
        fn arrived(&self, wanted: &[&[&str]], what: &str) -> Vec<ResourceChange> {
            const CEILING: Duration = Duration::from_secs(30);
            let deadline = std::time::Instant::now() + CEILING;
            let mut quiet_since = None;
            let mut seen = 0;
            loop {
                let changes = self.changes();
                let missing: Vec<&&[&str]> = wanted
                    .iter()
                    .filter(|group| {
                        !group
                            .iter()
                            .any(|path| changes.iter().any(|c| c.path == *path))
                    })
                    .collect();
                if changes.len() != seen {
                    // Still arriving: the batch is not closed yet whatever has turned up.
                    seen = changes.len();
                    quiet_since = None;
                } else if missing.is_empty() {
                    let since = *quiet_since.get_or_insert_with(std::time::Instant::now);
                    if since.elapsed() >= SETTLE {
                        return changes;
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{what}: waited {CEILING:?} and these never arrived: {missing:?} (recorded: {changes:?})"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        /// Every change reported so far, without waiting for anything.
        fn changes(&self) -> Vec<ResourceChange> {
            self.batches()
                .into_iter()
                .flat_map(|batch| batch.changes)
                .collect()
        }

        /// Waits for the burst to settle and returns every change reported so far.
        ///
        /// Only sound where a test asserts that something did *not* arrive, which a condition
        /// cannot wait for. At a phase boundary use `arrived`.
        fn settled(&self) -> Vec<ResourceChange> {
            std::thread::sleep(SETTLE * 3);
            self.batches()
                .into_iter()
                .flat_map(|batch| batch.changes)
                .collect()
        }

        fn batches(&self) -> Vec<ResourceChangeBatch> {
            self.outputs
                .lock()
                .unwrap()
                .iter()
                .filter_map(|output| match output {
                    WatchOutput::Changes(batch) => Some(batch.clone()),
                    WatchOutput::Status(_) => None,
                })
                .collect()
        }

        fn clear(&self) {
            self.outputs.lock().unwrap().clear();
        }
    }

    fn has(changes: &[ResourceChange], kind: ChangeKind, path: &Path) -> bool {
        let path = clean_path_str(path);
        changes.iter().any(|c| c.kind == kind && c.path == path)
    }

    #[test]
    fn a_real_watch_reports_creation_modification_and_deletion_by_resource() {
        let dir = temp("real-basic");
        let (recorder, watch) = Recorder::start(&dir, Arc::default());
        assert!(matches!(
            recorder.outputs.lock().unwrap().first(),
            Some(WatchOutput::Status(WatcherStatus {
                state: WatcherState::Watching,
                ..
            }))
        ));

        let file = dir.join("a.txt");
        fs::write(&file, "one").unwrap();
        let changes = recorder.settled();
        assert!(has(&changes, ChangeKind::Created, &file), "{changes:?}");
        assert_eq!(
            changes.len(),
            1,
            "one creation, not a creation and a write: {changes:?}"
        );

        recorder.clear();
        for _ in 0..5 {
            fs::write(&file, "two").unwrap();
        }
        let changes = recorder.settled();
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert!(has(&changes, ChangeKind::Modified, &file));

        recorder.clear();
        fs::remove_file(&file).unwrap();
        let changes = recorder.settled();
        assert!(has(&changes, ChangeKind::Deleted, &file), "{changes:?}");
        drop(watch);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_real_rename_of_a_file_or_a_folder_is_one_rename() {
        let dir = temp("real-rename");
        fs::write(dir.join("a.ts"), "x").unwrap();
        fs::create_dir_all(dir.join("components/deep")).unwrap();
        fs::write(dir.join("components/deep/b.ts"), "x").unwrap();
        let (recorder, watch) = Recorder::start(&dir, Arc::default());
        // Without this the setup's `components` and `components/deep` folders report `Modified`
        // into the first phase, and the exact-equality assertion below fails. It did, on this
        // machine, three runs out of three before this line existed (WS-10.4).
        recorder.drain_setup(&dir);

        fs::rename(dir.join("a.ts"), dir.join("b.ts")).unwrap();
        let renamed_to = clean_path_str(dir.join("b.ts"));
        let changes = recorder.arrived(&[&[&renamed_to]], "the file rename");
        let expected = ResourceChange::renamed(
            clean_path_str(dir.join("a.ts")),
            clean_path_str(dir.join("b.ts")),
        );
        assert_eq!(changes, [expected]);

        recorder.clear();
        fs::rename(dir.join("components"), dir.join("ui")).unwrap();
        let folder_now = clean_path_str(dir.join("ui"));
        let changes = recorder.arrived(&[&[&folder_now]], "the folder rename");
        let renames: Vec<_> = changes
            .iter()
            .filter(|c| c.kind == ChangeKind::Renamed)
            .collect();
        assert_eq!(renames.len(), 1, "{changes:?}");
        assert_eq!(renames[0].path, clean_path_str(dir.join("ui")));
        assert!(
            !changes.iter().any(|c| c.path.contains("/ui/deep")),
            "no synthetic events for the folder's contents: {changes:?}"
        );
        drop(watch);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_real_watch_reports_folders_named_like_output_and_ignores_git_internals() {
        let dir = temp("real-filter");
        for folder in [
            "src/build",
            "src/dist",
            "src/target",
            "src/node_modules",
            "src/.cache",
            ".git",
        ] {
            fs::create_dir_all(dir.join(folder)).unwrap();
        }
        let (recorder, watch) = Recorder::start(&dir, Arc::default());
        for folder in [
            "src/build",
            "src/dist",
            "src/target",
            "src/node_modules",
            "src/.cache",
        ] {
            fs::write(dir.join(folder).join("a.ts"), "x").unwrap();
        }
        fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        let changes = recorder.settled();
        for folder in [
            "src/build",
            "src/dist",
            "src/target",
            "src/node_modules",
            "src/.cache",
        ] {
            assert!(
                has(
                    &changes,
                    ChangeKind::Created,
                    &dir.join(folder).join("a.ts")
                ),
                "{folder}: {changes:?}"
            );
        }
        assert!(
            !changes.iter().any(|c| c.path.contains("/.git")),
            "{changes:?}"
        );
        drop(watch);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_stopped_watch_reports_nothing_and_each_watch_has_a_newer_generation() {
        let dir = temp("real-generation");
        let (first, first_watch) = Recorder::start(&dir, Arc::default());
        let (second, second_watch) = Recorder::start(&dir, Arc::default());
        assert!(second_watch.generation() > first_watch.generation());

        // A burst in flight when the watch stops is dropped with it.
        fs::write(dir.join("during.txt"), "x").unwrap();
        drop(first_watch);
        std::thread::sleep(SETTLE * 3);
        fs::write(dir.join("after.txt"), "x").unwrap();
        let theirs = first.settled();
        assert!(theirs.is_empty(), "the stopped watch emitted {theirs:?}");

        let batches = second.batches();
        assert!(!batches.is_empty());
        assert!(batches
            .iter()
            .all(|batch| batch.generation == second_watch.generation()));
        drop(second_watch);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_yavin_save_is_credited_and_an_external_write_is_not() {
        let dir = temp("real-attribution");
        // In a folder below the root, so any report about the folder itself is seen too.
        fs::create_dir_all(dir.join("sub")).unwrap();
        let file = dir.join("sub/a.ts");
        fs::write(&file, "before").unwrap();
        let expected = Arc::new(ExpectedWrites::default());
        let (recorder, watch) = Recorder::start(&dir, Arc::clone(&expected));

        // Registered the way the save command does: the target and its temporary file, as
        // the canonical paths, cleaned.
        let nonce = crate::file_tree::temp_nonce();
        let temporary = crate::file_tree::temp_path_for(&file, nonce);
        let operation = expected.begin(OperationKind::Save);
        let id = operation.id();
        operation.expect(clean_path_str(&temporary), Expectation::transient(b"saved"));
        operation.expect(clean_path_str(&file), Expectation::content(b"saved"));
        let written = crate::file_tree::atomic_write_file_via(&file, &temporary, "saved");
        operation.finish(&written);
        let changes = recorder.settled();
        let saved: Vec<_> = changes
            .iter()
            .filter(|c| c.path == clean_path_str(&file))
            .collect();
        // The save is reported as a change to the file, not only to the folder it is in:
        // Windows reports a replace (WS-2) as a change to the folder alone, so the save says
        // so for itself -- without this, nothing watching would hear of it.
        assert!(!saved.is_empty(), "{changes:?}");
        assert!(
            changes.iter().all(|c| c.operation == Some(id)),
            "{changes:?}"
        );
        assert!(
            !changes.iter().any(|c| c.path.contains(".tmp.")),
            "the temporary file never surfaces: {changes:?}"
        );

        recorder.clear();
        fs::write(&file, "someone else").unwrap();
        let changes = recorder.settled();
        assert!(has(&changes, ChangeKind::Modified, &file), "{changes:?}");
        assert!(changes.iter().all(|c| c.operation.is_none()), "{changes:?}");

        // Another program writing while a Yavin save is still open is reported as theirs.
        recorder.clear();
        let operation = expected.begin(OperationKind::Save);
        operation.expect(clean_path_str(&file), Expectation::content(b"yavin"));
        fs::write(&file, "editor").unwrap();
        let changes = recorder.settled();
        operation.complete();
        assert!(has(&changes, ChangeKind::Modified, &file), "{changes:?}");
        assert!(changes.iter().all(|c| c.operation.is_none()), "{changes:?}");
        drop(watch);
        fs::remove_dir_all(&dir).ok();
    }

    /// Multi-step operations, as the commands register them, through a real watch: every
    /// change they cause arrives credited to the one operation -- none of it looks external.
    #[test]
    fn a_create_with_new_folders_and_a_tree_copy_arrive_as_one_operation_each() {
        let dir = temp("real-operations");
        let source = dir.join("src");
        fs::create_dir_all(source.join("deep/deeper")).unwrap();
        fs::write(source.join("a.ts"), "a").unwrap();
        fs::write(source.join("deep/deeper/b.ts"), "b").unwrap();
        let expected = Arc::new(ExpectedWrites::default());
        let (recorder, watch) = Recorder::start(&dir, Arc::clone(&expected));
        // Windows may deliver the setup's own changes (its folders' "modified") after the watch
        // has started: they are not the operation's. This is the boundary that matters most --
        // a stray setup event recorded against the first operation is what fails its assertion.
        recorder.drain_setup(&dir);

        // A file two new folders down, the way `create_file` registers it.
        let file = dir.join("x/y/new.ts");
        let create = expected.begin(OperationKind::CreateFile);
        let create_id = create.id();
        for folder in crate::file_tree::missing_ancestors(&file) {
            create.expect(clean_path_str(&folder), Expectation::Directory);
        }
        create.expect(clean_path_str(&file), Expectation::content(b""));
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "").unwrap();
        create.complete();
        let created = clean_path_str(&file);
        let changes = recorder.arrived(&[&[&created]], "the created file");
        assert!(!changes.is_empty());
        assert!(
            changes.iter().all(|c| c.operation == Some(create_id)),
            "{changes:?}"
        );

        // A tree, the way `copy_path` registers it.
        recorder.clear();
        let copy_to = dir.join("src_copy");
        let copy = expected.begin(OperationKind::Copy);
        let copy_id = copy.id();
        copy.expect(
            clean_path_str(&copy_to),
            Expectation::CopyOf {
                source: clean_path_str(&source),
            },
        );
        crate::file_tree::copy_path(&clean_path_str(&source), &clean_path_str(&copy_to), false)
            .unwrap();
        copy.complete();
        // Either spelling, which is what the assertion below accepts: the platform reports the
        // tree's root or the deepest file in it, and both mean the copy arrived.
        let copy_root = clean_path_str(&copy_to);
        let copy_deep = clean_path_str(copy_to.join("deep/deeper/b.ts"));
        let changes = recorder.arrived(&[&[&copy_root, &copy_deep]], "the copied tree");
        assert!(
            has(
                &changes,
                ChangeKind::Created,
                &copy_to.join("deep/deeper/b.ts")
            ) || has(&changes, ChangeKind::Created, &copy_to),
            "{changes:?}"
        );
        assert!(
            changes.iter().all(|c| c.operation == Some(copy_id)),
            "{changes:?}"
        );

        // Another program then writing into the copy is reported as theirs.
        recorder.clear();
        let edited = clean_path_str(copy_to.join("a.ts"));
        fs::write(copy_to.join("a.ts"), "edited").unwrap();
        let changes = recorder.arrived(&[&[&edited]], "the outside program's write");
        assert!(
            has(&changes, ChangeKind::Modified, &copy_to.join("a.ts")),
            "{changes:?}"
        );
        assert!(changes.iter().all(|c| c.operation.is_none()), "{changes:?}");

        // A rename and a delete inside a folder, the way `rename_path` and `delete_path`
        // register them: nothing about them -- the folder's own change included -- is external.
        recorder.clear();
        let (old, new) = (
            copy_to.join("deep/deeper/b.ts"),
            copy_to.join("deep/deeper/c.ts"),
        );
        let rename = expected.begin(OperationKind::Rename);
        let rename_id = rename.id();
        rename.expect(clean_path_str(&old), Expectation::Absent);
        rename.expect(clean_path_str(&new), Expectation::Present);
        fs::rename(&old, &new).unwrap();
        rename.complete();
        let renamed_to = clean_path_str(&new);
        let changes = recorder.arrived(&[&[&renamed_to]], "the rename");
        assert!(!changes.is_empty());
        // The rename's own paths are the rename's.
        assert!(
            changes
                .iter()
                .filter(
                    |c| c.path == renamed_to || c.from.as_deref() == Some(&*clean_path_str(&old))
                )
                .all(|c| c.operation == Some(rename_id)),
            "{changes:?}"
        );
        // And nothing in the batch is external, which is what this is really about. Not all of
        // it is the *rename's*: since WS-7.1 a directory copy arrives as one rename of its
        // staging tree into place, so the folder-modified events for each level of the new tree
        // can still be settling when this batch is collected, and they carry the copy's id. A
        // change credited to the copy that made the folder is not a change from outside -- the
        // assertion above and the external-write check before it are what would catch that.
        assert!(changes.iter().all(|c| c.operation.is_some()), "{changes:?}");
        recorder.clear();
        let doomed = copy_to.join("deep");
        let delete = expected.begin(OperationKind::Delete);
        let delete_id = delete.id();
        delete.expect(clean_path_str(&doomed), Expectation::Absent);
        fs::remove_dir_all(&doomed).unwrap();
        delete.complete();
        let deleted = clean_path_str(&doomed);
        let changes = recorder.arrived(&[&[&deleted]], "the deleted folder");
        assert!(has(&changes, ChangeKind::Deleted, &doomed), "{changes:?}");
        assert!(
            changes.iter().all(|c| c.operation == Some(delete_id)),
            "{changes:?}"
        );
        drop(watch);
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_removed_root_is_reported_as_a_failed_watch_with_a_rescan() {
        let parent = temp("real-root");
        let dir = parent.join("root");
        fs::create_dir_all(&dir).unwrap();
        let (recorder, watch) = Recorder::start(&dir, Arc::default());
        fs::remove_dir_all(&dir).unwrap();
        std::thread::sleep(SETTLE * 3);
        let outputs = recorder.outputs.lock().unwrap().clone();
        assert!(
            outputs.iter().any(|output| matches!(
                output,
                WatchOutput::Status(WatcherStatus {
                    state: WatcherState::Failed,
                    ..
                })
            )),
            "{outputs:?}"
        );
        let root = clean_path_str(&dir);
        assert!(recorder
            .batches()
            .iter()
            .any(|batch| batch.rescan.contains(&root)));
        drop(watch);
        fs::remove_dir_all(&parent).ok();
    }

    /// Volumes a real workspace produces, through the pure pipeline: every size stays one
    /// bounded batch.
    #[test]
    fn event_volumes_from_one_to_ten_thousand_stay_bounded() {
        for count in [1, 10, 100, 1_000, 10_000] {
            let mut burst = Burst::new(ROOT.into());
            for index in 0..count {
                burst.push(created(&format!("out/f{index}")));
                burst.push(modified(&format!("out/f{index}")));
            }
            assert!(burst.live <= MAX_PENDING_CHANGES);
            let (changes, rescan, _, _) = burst.finish();
            if count <= MAX_PENDING_CHANGES {
                assert_eq!((changes.len(), rescan.len()), (count, 0));
            } else {
                assert_eq!((changes.len(), rescan), (0, vec![p("out")]));
            }
        }
    }
}
