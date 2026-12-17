use crate::resource_events::MAX_BATCH_LATENCY;
use notify::{RecursiveMode, Watcher};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

pub use notify::RecommendedWatcher;

/// A burst of writes (a checkout, a build, a formatter) settles before we react,
/// so a refresh reads the finished state instead of a half-written tree.
const SETTLE: Duration = Duration::from_millis(300);

/// What a burst that has been collecting for some time should do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CoalesceStep {
    /// Wait this long for the burst's next event: the settle gap, or only what is left
    /// of the maximum latency when that is shorter.
    Wait(Duration),
    /// Report the burst now, however busy the filesystem still is.
    Report,
}

/// `elapsed` is how long this burst has been collecting, `settle` the quiet gap that
/// ends it, `max_latency` the longest it may be held whatever arrives meanwhile.
///
/// Waiting only for the settle gap was the bug: every new event restarted it, so a
/// `git fetch` loop, or a rebase script that never pauses for `settle`, pushed the
/// report out for as long as the churn lasted -- and a refresh the user was waiting
/// for was deferred indefinitely. Capping the wait bounds that without shortening the
/// gap itself: a single change is still reported no sooner than `settle` after it
/// arrives, which is what the downstream suppression of Yavin's own writes relies on.
fn coalesce_step(elapsed: Duration, settle: Duration, max_latency: Duration) -> CoalesceStep {
    let left = max_latency.saturating_sub(elapsed);
    if left.is_zero() {
        CoalesceStep::Report
    } else {
        CoalesceStep::Wait(settle.min(left))
    }
}

/// Blocks for the first event, drains the rest of the burst (waiting up to `SETTLE`
/// between events, and never longer than `MAX_BATCH_LATENCY` in total), classifies
/// every event in the whole burst via `classify`, and -- once the burst settles or
/// that ceiling is reached -- reports the distinct set of classifications found via
/// `report`, skipping the call entirely if nothing classified as relevant. Used by
/// `start_git_watcher`, the narrow per-repository Git-ref watcher. The workspace
/// watcher is `resource_events::start_resource_watcher`, which keeps each change
/// rather than only its category, and holds its batches under the same ceiling.
fn coalesce_events<T, C, R>(
    receiver: &Receiver<notify::Result<notify::Event>>,
    classify: C,
    report: R,
) where
    T: Eq + std::hash::Hash,
    C: Fn(&notify::Result<notify::Event>) -> Vec<T>,
    R: Fn(HashSet<T>),
{
    coalesce_events_within(receiver, SETTLE, MAX_BATCH_LATENCY, classify, report);
}

/// `coalesce_events` with the two windows given, so a test need not wait whole
/// seconds to watch a never-quiet stream reach the ceiling.
fn coalesce_events_within<T, C, R>(
    receiver: &Receiver<notify::Result<notify::Event>>,
    settle: Duration,
    max_latency: Duration,
    classify: C,
    report: R,
) where
    T: Eq + std::hash::Hash,
    C: Fn(&notify::Result<notify::Event>) -> Vec<T>,
    R: Fn(HashSet<T>),
{
    while let Ok(first) = receiver.recv() {
        let mut changed: HashSet<T> = classify(&first).into_iter().collect();
        let started = Instant::now();
        while let CoalesceStep::Wait(wait) = coalesce_step(started.elapsed(), settle, max_latency) {
            match receiver.recv_timeout(wait) {
                Ok(next) => changed.extend(classify(&next)),
                Err(RecvTimeoutError::Timeout) => break,
                // The watch was dropped: the repository closed, and so does this burst.
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        if !changed.is_empty() {
            report(changed);
        }
    }
}

/// Which category of Git-relevant path changed, matching the Git State &
/// Synchronization plan's Section H watcher-path classification. `Head`/
/// `OperationState` are per-worktree (carry that worktree's own gitdir --
/// `<worktree>/.git` for the main worktree, `<common-dir>/worktrees/<name>/` for a
/// linked one); `Refs`/`Remotes`/`Stash` are repository-shared and carry no
/// worktree of their own.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GitChangeKind {
    /// A worktree's own `HEAD` file changed (a switch, checkout, or a commit/
    /// merge/rebase/cherry-pick/revert moving it).
    Head(PathBuf),
    /// A worktree's own `MERGE_HEAD`/`CHERRY_PICK_HEAD`/`REVERT_HEAD`/
    /// `rebase-merge`/`rebase-apply` appeared or disappeared.
    OperationState(PathBuf),
    /// `refs/heads/**` or `packed-refs` -- a local branch was created, deleted, or
    /// (via `packed-refs`) had its loose ref packed.
    Refs,
    /// `refs/remotes/**` -- a fetch (from anywhere) updated a remote-tracking ref.
    Remotes,
    /// `refs/stash` or its reflog -- a stash was pushed, applied, popped, or dropped.
    Stash,
    /// `worktrees/**` -- a linked worktree was added, removed, or pruned (GIT-12.1).
    ///
    /// Non-recursive, so this is the appearance or disappearance of a worktree's own
    /// directory. Anything *inside* one of them that matters is already classified
    /// per-worktree above, and those checks run first for that reason.
    Worktrees,
}

fn is_operation_state_path(path: &Path, gitdir: &Path) -> bool {
    ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD"]
        .iter()
        .any(|name| path == gitdir.join(name))
        || path.starts_with(gitdir.join("rebase-merge"))
        || path.starts_with(gitdir.join("rebase-apply"))
}

fn classify_git_path(
    path: &Path,
    common_dir: &Path,
    worktree_gitdirs: &[PathBuf],
) -> Option<GitChangeKind> {
    for gitdir in worktree_gitdirs {
        if path == gitdir.join("HEAD") {
            return Some(GitChangeKind::Head(gitdir.clone()));
        }
        if is_operation_state_path(path, gitdir) {
            return Some(GitChangeKind::OperationState(gitdir.clone()));
        }
    }
    if path == common_dir.join("packed-refs") || path.starts_with(common_dir.join("refs/heads")) {
        return Some(GitChangeKind::Refs);
    }
    if path.starts_with(common_dir.join("refs/remotes")) {
        return Some(GitChangeKind::Remotes);
    }
    if path == common_dir.join("refs/stash") || path == common_dir.join("logs/refs/stash") {
        return Some(GitChangeKind::Stash);
    }
    // Last, and deliberately: a linked worktree's gitdir *is* a path under `worktrees/`, so the
    // per-worktree loop above has to have had its say first. `<common>/worktrees/feature/HEAD` is
    // that worktree's HEAD, not "the set of worktrees changed".
    if path.starts_with(common_dir.join("worktrees")) {
        return Some(GitChangeKind::Worktrees);
    }
    None
}

/// Whether a repository's ref watcher can actually see everything it was asked to
/// watch. `resource_events::WatcherState` reports the same two outcomes for the
/// workspace watcher; this is that model for the narrower Git watcher, which
/// registers several paths and can lose them one at a time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitWatchState {
    /// Every path asked for that is on disk is being watched.
    Watching,
    /// Some of it is not, so ref changes there go unnoticed: a registration failed,
    /// a repository or worktree Yavin was asked about is not on disk, or the backend
    /// reported an error after the watch started. Until this clears, the caller's
    /// periodic or focus-triggered poll is the only thing that will notice a ref
    /// change -- which is why it is said out loud instead of being discarded.
    Degraded {
        /// The paths nothing is watching. Can be empty: a backend error need not name
        /// one.
        unwatched: Vec<PathBuf>,
        /// One `path: reason` per problem, for the log and for the panel.
        message: String,
    },
}

impl GitWatchState {
    fn from_problems(problems: Vec<(PathBuf, String)>) -> Self {
        if problems.is_empty() {
            return Self::Watching;
        }
        let message = problems
            .iter()
            .map(|(path, why)| format!("{}: {why}", path.display()))
            .collect::<Vec<_>>()
            .join("; ");
        Self::Degraded {
            unwatched: problems.into_iter().map(|(path, _)| path).collect(),
            message,
        }
    }
}

/// An error arriving in place of an event: the backend may have stopped reporting the
/// paths it names -- a watch whose directory handle has gone, a queue that overflowed
/// or was lost -- which is exactly the silent blindness this state exists to show.
/// Discarding it (as this watcher used to) leaves a window that looks like it is
/// working while nothing on disk reaches it again.
fn degradation_from_event_error(error: &notify::Error) -> GitWatchState {
    GitWatchState::Degraded {
        unwatched: error.paths.clone(),
        message: error.to_string(),
    }
}

/// Registers every path the Git watcher needs, through `watch` so a test can make one
/// registration fail without having to find a directory the operating system will
/// really refuse.
///
/// A missing *optional* path is normal and is simply not watched: no remotes yet, so
/// no `refs/remotes`; nothing reflogged yet, so no `logs/refs`. The caller's poll
/// covers whatever such a path means this watcher cannot see yet. A missing
/// *required* path is not normal -- the repository's own common dir, or the gitdir of
/// a worktree Yavin was explicitly asked to watch, means this watcher is blind to
/// that whole worktree, and a window that silently stops noticing commits looks
/// exactly like one where nothing has happened.
fn register_watches(
    common_dir: &Path,
    worktree_gitdirs: &[PathBuf],
    mut watch: impl FnMut(&Path, RecursiveMode) -> Result<(), String>,
) -> GitWatchState {
    let mut wanted: Vec<(PathBuf, RecursiveMode, bool)> = vec![
        (common_dir.to_path_buf(), RecursiveMode::NonRecursive, true),
        (common_dir.join("refs"), RecursiveMode::NonRecursive, false),
        (
            common_dir.join("refs/heads"),
            RecursiveMode::Recursive,
            false,
        ),
        (
            common_dir.join("refs/remotes"),
            RecursiveMode::Recursive,
            false,
        ),
        (
            common_dir.join("logs/refs"),
            RecursiveMode::NonRecursive,
            false,
        ),
        // Optional, and usually absent: a repository with no linked worktrees has no
        // `worktrees/` directory at all, which is the normal case rather than a fault.
        (
            common_dir.join("worktrees"),
            RecursiveMode::NonRecursive,
            false,
        ),
    ];
    wanted.extend(
        worktree_gitdirs
            .iter()
            .map(|gitdir| (gitdir.clone(), RecursiveMode::NonRecursive, true)),
    );

    let mut problems: Vec<(PathBuf, String)> = Vec::new();
    for (path, mode, required) in wanted {
        if !path.is_dir() {
            if required {
                problems.push((path, "no such directory".to_string()));
            }
            continue;
        }
        if let Err(error) = watch(&path, mode) {
            problems.push((path, error));
        }
    }
    GitWatchState::from_problems(problems)
}

/// Turns this repository's filesystem events into `GitChangeKind` reports until the
/// channel closes, telling `on_state` whenever the watch itself goes wrong. Split out
/// of `start_git_watcher_with_state` so a test can drive it with a channel of its own.
fn report_git_events(
    receiver: &Receiver<notify::Result<notify::Event>>,
    common_dir: &Path,
    worktree_gitdirs: &[PathBuf],
    on_change: impl Fn(GitChangeKind),
    on_state: impl Fn(GitWatchState),
) {
    coalesce_events(
        receiver,
        |result| match result {
            Ok(event) => event
                .paths
                .iter()
                .filter_map(|path| classify_git_path(path, common_dir, worktree_gitdirs))
                .collect(),
            Err(error) => {
                on_state(degradation_from_event_error(error));
                vec![]
            }
        },
        |changed: HashSet<GitChangeKind>| {
            for kind in changed {
                on_change(kind);
            }
        },
    );
}

/// Watches only the small, fixed set of Git ref-relevant paths for one repository
/// -- never `<common_dir>/objects/**`, never a whole-`.git` recursive watch (see
/// the Git State & Synchronization plan's Section G for why: the object database
/// churns on every single Git operation, including Yavin's own, for zero
/// additional detection benefit, and would be the single most expensive thing to
/// watch in a repository with any real history). Missing directories (e.g. no
/// remotes yet, so `refs/remotes` doesn't exist) are skipped rather than failing the
/// whole watcher -- they simply aren't watched until they exist, with the caller's own
/// periodic/focus-triggered poll as the permanent fallback for whatever a missing
/// directory means this watcher can't see yet.
///
/// `on_change` is called once per distinct `GitChangeKind` found in a settled
/// burst (never once per raw filesystem event), via `coalesce_events`. Watching
/// stops when the returned handle is dropped.
///
/// Whatever goes wrong with the watch itself is logged; a caller that can do more than
/// log it -- show it, and poll the refs while it holds -- wants
/// `start_git_watcher_with_state`.
pub fn start_git_watcher<F>(
    common_dir: &Path,
    worktree_gitdirs: &[PathBuf],
    on_change: F,
) -> Result<RecommendedWatcher, String>
where
    F: Fn(GitChangeKind) + Send + 'static,
{
    start_git_watcher_with_state(common_dir, worktree_gitdirs, on_change, |state| {
        if let GitWatchState::Degraded { message, .. } = state {
            eprintln!("Git ref watcher degraded: {message}");
        }
    })
}

/// `start_git_watcher`, reporting what the watch can and cannot see through
/// `on_state`: once before this returns (`Watching`, or `Degraded` when something
/// could not be registered), and again for every error the backend delivers in place
/// of an event, which can repeat. A `Degraded` state means some ref change will not
/// arrive, so the caller should fall back to polling the refs -- on window focus, say
/// -- for as long as it holds.
///
/// The watcher still starts, and still reports, for every path that did register: a
/// repository Yavin can watch most of is worth more than no watcher at all.
pub fn start_git_watcher_with_state<F, S>(
    common_dir: &Path,
    worktree_gitdirs: &[PathBuf],
    on_change: F,
    on_state: S,
) -> Result<RecommendedWatcher, String>
where
    F: Fn(GitChangeKind) + Send + 'static,
    S: Fn(GitWatchState) + Send + 'static,
{
    let (sender, receiver) = channel();
    let mut watcher = notify::recommended_watcher(sender).map_err(|e| e.to_string())?;

    on_state(register_watches(
        common_dir,
        worktree_gitdirs,
        |path, mode| watcher.watch(path, mode).map_err(|e| e.to_string()),
    ));

    let common_dir = common_dir.to_path_buf();
    let worktree_gitdirs = worktree_gitdirs.to_vec();
    std::thread::spawn(move || {
        report_git_events(
            &receiver,
            &common_dir,
            &worktree_gitdirs,
            on_change,
            on_state,
        );
    });

    Ok(watcher)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_scratch::Scratch;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    /// A folder for one test. The caller guards it with a [`Scratch`], because these tests pass
    /// `&PathBuf` on to the watcher and so keep the path itself.
    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        // Canonical, as every folder the app watches is (the workspace root, a repository's
        // root and common dir). The temp directory can be spelled with an 8.3 short name
        // (`C:\Users\RUNNER~1\...` on the CI runner), and a watch through that spelling reports
        // some changes twice -- a spelling the app never watches, so not what is under test.
        let base = std::env::temp_dir();
        base.canonicalize()
            .unwrap_or(base)
            .join(format!("yavin-watch-{label}-{nanos}"))
    }

    #[test]
    fn classify_git_path_recognizes_every_watched_pattern() {
        let common = Path::new("/repo/.git");
        let main = Path::new("/repo/.git");
        let linked = Path::new("/repo/.git/worktrees/feature");
        let worktrees = [main.to_path_buf(), linked.to_path_buf()];

        assert_eq!(
            classify_git_path(&main.join("HEAD"), common, &worktrees),
            Some(GitChangeKind::Head(main.to_path_buf()))
        );
        assert_eq!(
            classify_git_path(&linked.join("HEAD"), common, &worktrees),
            Some(GitChangeKind::Head(linked.to_path_buf()))
        );
        assert_eq!(
            classify_git_path(&linked.join("MERGE_HEAD"), common, &worktrees),
            Some(GitChangeKind::OperationState(linked.to_path_buf()))
        );
        assert_eq!(
            classify_git_path(&main.join("rebase-merge/msgnum"), common, &worktrees),
            Some(GitChangeKind::OperationState(main.to_path_buf()))
        );
        assert_eq!(
            classify_git_path(&common.join("refs/heads/feature"), common, &worktrees),
            Some(GitChangeKind::Refs)
        );
        assert_eq!(
            classify_git_path(&common.join("packed-refs"), common, &worktrees),
            Some(GitChangeKind::Refs)
        );
        assert_eq!(
            classify_git_path(&common.join("refs/remotes/origin/main"), common, &worktrees),
            Some(GitChangeKind::Remotes)
        );
        assert_eq!(
            classify_git_path(&common.join("refs/stash"), common, &worktrees),
            Some(GitChangeKind::Stash)
        );
        assert_eq!(
            classify_git_path(&common.join("logs/refs/stash"), common, &worktrees),
            Some(GitChangeKind::Stash)
        );
        // An unrelated path -- and, critically, anything under objects/ -- is not
        // classified at all, since it's never watched in the first place.
        assert_eq!(
            classify_git_path(&common.join("objects/ab/cdef"), common, &worktrees),
            None
        );
        assert_eq!(
            classify_git_path(&common.join("config"), common, &worktrees),
            None
        );

        // GIT-12.1: the set of worktrees changed. A worktree's own directory appearing or
        // disappearing is this, and nothing finer -- `git worktree add` and `prune` are what
        // write here.
        assert_eq!(
            classify_git_path(&common.join("worktrees/other"), common, &worktrees),
            Some(GitChangeKind::Worktrees)
        );
        assert_eq!(
            classify_git_path(&common.join("worktrees"), common, &worktrees),
            Some(GitChangeKind::Worktrees)
        );

        // **Ordering, which is the part that can break silently.** A tracked linked worktree's
        // own gitdir *is* a path under `worktrees/`, so the per-worktree checks have to run
        // first. If they stopped doing so, a commit in a linked worktree would be reported as
        // "the worktree list changed" and that worktree's status would never refresh -- a window
        // that quietly stops noticing commits, which looks exactly like one where nothing
        // happened. These two are the same assertions as the first and third above, repeated
        // here for what they prove about the new arm rather than about Head itself.
        assert_eq!(
            classify_git_path(&linked.join("HEAD"), common, &worktrees),
            Some(GitChangeKind::Head(linked.to_path_buf())),
            "a linked worktree's HEAD is its HEAD, not a change to the worktree list"
        );
        assert_eq!(
            classify_git_path(&linked.join("MERGE_HEAD"), common, &worktrees),
            Some(GitChangeKind::OperationState(linked.to_path_buf())),
            "and so is its operation state"
        );
        // An *untracked* worktree's gitdir, by contrast, has no per-worktree arm to match, so it
        // falls through to Worktrees -- which is right: a worktree Yavin does not track appearing
        // under `worktrees/` is exactly the event that should make it re-read the list.
        assert_eq!(
            classify_git_path(&common.join("worktrees/untracked/HEAD"), common, &worktrees),
            Some(GitChangeKind::Worktrees)
        );
    }

    /// A real linked-worktree fixture (matching Module 1/2's own convention of
    /// testing against real repositories, not synthetic paths) -- writes to the
    /// actual watched files directly (bypassing `git` itself, to isolate the
    /// watcher from any other side effect it might also produce) and asserts each
    /// produces the correctly-classified event.
    #[test]
    fn a_real_repository_reports_correctly_classified_ref_changes() {
        let root = temp_dir("git");
        let _scratch = Scratch::new(root.clone());
        fs::create_dir_all(root.join("refs/heads")).unwrap();
        fs::create_dir_all(root.join("refs/remotes/origin")).unwrap();
        fs::create_dir_all(root.join("logs/refs")).unwrap();
        fs::write(root.join("HEAD"), "ref: refs/heads/main\n").unwrap();

        let events: Arc<Mutex<Vec<GitChangeKind>>> = Arc::new(Mutex::new(Vec::new()));
        let collected = Arc::clone(&events);
        let watcher = start_git_watcher(&root, std::slice::from_ref(&root), move |kind| {
            collected.lock().unwrap().push(kind);
        })
        .unwrap();

        fs::write(root.join("refs/heads/feature"), "abc123\n").unwrap();
        std::thread::sleep(SETTLE * 3);
        fs::write(root.join("refs/remotes/origin/main"), "def456\n").unwrap();
        std::thread::sleep(SETTLE * 3);
        fs::write(root.join("refs/stash"), "ghi789\n").unwrap();
        std::thread::sleep(SETTLE * 3);
        fs::write(root.join("HEAD"), "ref: refs/heads/feature\n").unwrap();
        std::thread::sleep(SETTLE * 3);

        drop(watcher);
        let seen = events.lock().unwrap().clone();
        fs::remove_dir_all(&root).ok();

        assert!(seen.contains(&GitChangeKind::Refs), "{seen:?}");
        assert!(seen.contains(&GitChangeKind::Remotes), "{seen:?}");
        assert!(seen.contains(&GitChangeKind::Stash), "{seen:?}");
        assert!(
            seen.contains(&GitChangeKind::Head(root.clone())),
            "{seen:?}"
        );
    }

    /// Performance verification (the Git State & Synchronization plan's Section
    /// W): `objects/` is never watched at all, not merely unclassified-if-seen --
    /// a real repository with any history has thousands of object files, and this
    /// is the one path category that would scale with repository size if watched.
    #[test]
    fn objects_directory_changes_produce_no_events_at_all() {
        let root = temp_dir("git-objects");
        let _scratch = Scratch::new(root.clone());
        fs::create_dir_all(root.join("refs/heads")).unwrap();
        fs::create_dir_all(root.join("objects/ab")).unwrap();
        fs::write(root.join("HEAD"), "ref: refs/heads/main\n").unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let watcher = start_git_watcher(&root, std::slice::from_ref(&root), move |_kind| {
            counter.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();

        for i in 0..10 {
            fs::write(root.join(format!("objects/ab/{i:040x}")), "object data").unwrap();
        }
        std::thread::sleep(SETTLE * 4);

        let reported = hits.load(Ordering::SeqCst);
        drop(watcher);
        fs::remove_dir_all(&root).ok();
        assert_eq!(
            reported, 0,
            "writes under objects/ must never be watched, let alone reported"
        );
    }

    /// A rapid burst of ref changes (e.g. several quick commits, or an external
    /// tool rewriting refs in a loop) must coalesce into a bounded number of
    /// events, never one per individual write -- the same guarantee
    /// `a_burst_of_writes_reports_at_least_once` already proves for the general
    /// workspace watcher, verified here for the narrower Git-ref watcher too.
    #[test]
    fn a_rapid_burst_of_ref_changes_coalesces_instead_of_reporting_once_per_write() {
        let root = temp_dir("git-burst");
        let _scratch = Scratch::new(root.clone());
        fs::create_dir_all(root.join("refs/heads")).unwrap();
        fs::write(root.join("HEAD"), "ref: refs/heads/main\n").unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&hits);
        let watcher = start_git_watcher(&root, std::slice::from_ref(&root), move |kind| {
            if kind == GitChangeKind::Refs {
                counter.fetch_add(1, Ordering::SeqCst);
            }
        })
        .unwrap();

        for i in 0..10 {
            fs::write(root.join(format!("refs/heads/branch-{i}")), "abc123\n").unwrap();
        }
        std::thread::sleep(SETTLE * 5);

        let reported = hits.load(Ordering::SeqCst);
        drop(watcher);
        fs::remove_dir_all(&root).ok();
        assert!(
            (1..=3).contains(&reported),
            "expected a small, bounded number of coalesced 'refs' reports for 10 rapid \
             writes, got {reported}"
        );
    }

    /// Race H (the Filesystem Watcher & Invalidation Architecture plan's
    /// Section R): a watcher restarted while a prior burst is still in flight
    /// must never leak that burst into the new watcher's own count -- the two
    /// don't share a channel or thread, so this verifies that structural
    /// independence empirically rather than only reasoning about it.
    #[test]
    fn a_watcher_restart_never_leaks_a_prior_bursts_pending_events() {
        let root = temp_dir("git-restart");
        let _scratch = Scratch::new(root.clone());
        fs::create_dir_all(root.join("refs/heads")).unwrap();
        fs::write(root.join("HEAD"), "ref: refs/heads/main\n").unwrap();

        let first_hits = Arc::new(AtomicUsize::new(0));
        let first_counter = Arc::clone(&first_hits);
        let first_watcher = start_git_watcher(&root, std::slice::from_ref(&root), move |_kind| {
            first_counter.fetch_add(1, Ordering::SeqCst);
        })
        .unwrap();

        // Trigger a burst, then drop the watcher well before its own SETTLE
        // window would close -- an in-flight, not-yet-reported burst.
        fs::write(root.join("refs/heads/from-first"), "abc\n").unwrap();
        std::thread::sleep(Duration::from_millis(50));
        drop(first_watcher);

        // A fresh watcher on the exact same paths -- its own channel/thread
        // pair, sharing nothing with the dropped one.
        let second_hits = Arc::new(AtomicUsize::new(0));
        let second_counter = Arc::clone(&second_hits);
        let second_watcher = start_git_watcher(&root, std::slice::from_ref(&root), move |kind| {
            if kind == GitChangeKind::Refs {
                second_counter.fetch_add(1, Ordering::SeqCst);
            }
        })
        .unwrap();

        fs::write(root.join("refs/heads/from-second"), "def\n").unwrap();
        std::thread::sleep(SETTLE * 4);

        let second_reported = second_hits.load(Ordering::SeqCst);
        drop(second_watcher);
        fs::remove_dir_all(&root).ok();

        assert!(
            (1..=2).contains(&second_reported),
            "the fresh watcher must report the one change made after its own creation, \
             never anything leaked from the previous, dropped watcher, and never nothing \
             at all -- one write can reach the watcher as two notifications, and a burst \
             that dribbles past the maximum latency is deliberately reported rather than \
             held, so the count is bounded rather than exactly one; got {second_reported}"
        );
    }

    /// WS-10.1: the coalescing decision itself, with no waiting at all -- the same
    /// shape `exit_step` is tested in: real windows, made-up elapsed times.
    #[test]
    fn a_burst_waits_for_the_settle_gap_only_until_the_maximum_latency_runs_out() {
        let settle = Duration::from_millis(300);
        let max = Duration::from_millis(1000);

        // A burst that has only just started waits a whole settle gap for its next event.
        assert_eq!(
            coalesce_step(Duration::ZERO, settle, max),
            CoalesceStep::Wait(settle)
        );
        // While more than a gap is left of the ceiling, the gap is still what it waits.
        assert_eq!(
            coalesce_step(Duration::from_millis(600), settle, max),
            CoalesceStep::Wait(settle)
        );
        // Near the ceiling it waits only what is left, so the report is not late.
        assert_eq!(
            coalesce_step(Duration::from_millis(900), settle, max),
            CoalesceStep::Wait(Duration::from_millis(100))
        );
        // And once that has run out it reports, however busy the filesystem still is --
        // this is the bug: the old loop broke on the settle gap and on nothing else, so
        // a stream of writes could defer the report for as long as it lasted.
        assert_eq!(coalesce_step(max, settle, max), CoalesceStep::Report);
        assert_eq!(
            coalesce_step(Duration::from_secs(600), settle, max),
            CoalesceStep::Report
        );
    }

    /// Sends `count` events `every` apart down `sender`, keeping it (and so the
    /// channel) alive for `linger` afterwards, so a coalescing loop under test sees a
    /// real stream and then a real disconnect.
    fn feed(
        count: usize,
        every: Duration,
        linger: Duration,
    ) -> (
        Receiver<notify::Result<notify::Event>>,
        std::thread::JoinHandle<()>,
    ) {
        let (sender, receiver) = channel();
        let feeder = std::thread::spawn(move || {
            for _ in 0..count {
                if sender
                    .send(Ok(notify::Event::new(notify::EventKind::Any)))
                    .is_err()
                {
                    return;
                }
                std::thread::sleep(every);
            }
            std::thread::sleep(linger);
        });
        (receiver, feeder)
    }

    /// WS-10.1, end to end: a filesystem that never goes quiet for a whole settle gap
    /// -- a `git fetch` loop, a rebase script -- must still be reported, and keep being
    /// reported, instead of having its report deferred for as long as the churn lasts.
    /// Run with short windows (`coalesce_events_within`) so this costs under a second
    /// rather than the several the production windows would need.
    #[test]
    fn a_stream_that_never_goes_quiet_is_still_reported_within_the_maximum_latency() {
        let settle = Duration::from_millis(150);
        let max = Duration::from_millis(250);
        let reports: Arc<Mutex<Vec<Duration>>> = Arc::new(Mutex::new(Vec::new()));
        let collected = Arc::clone(&reports);

        let started = Instant::now();
        let (receiver, feeder) = feed(32, Duration::from_millis(25), Duration::ZERO);
        coalesce_events_within(
            &receiver,
            settle,
            max,
            |_| vec![1u8],
            move |_| collected.lock().unwrap().push(started.elapsed()),
        );
        feeder.join().unwrap();

        let seen = reports.lock().unwrap().clone();
        assert!(
            !seen.is_empty(),
            "a stream that never pauses for the settle gap produced no report at all"
        );
        assert!(
            seen[0] <= max * 2,
            "the first report waited {:?}, past the {max:?} ceiling: {seen:?}",
            seen[0]
        );
        assert!(
            seen.len() >= 2,
            "the stream ran for about {:?} and should have been reported more than once: \
             {seen:?}",
            Duration::from_millis(800)
        );
    }

    /// The ceiling must not swallow the settle gap: a burst that does go quiet is still
    /// reported on that gap, as soon as it is quiet, and not held to the ceiling. This
    /// is what keeps the ceiling from changing the timing of an ordinary single change
    /// (and so what the downstream suppression of Yavin's own writes still sees).
    #[test]
    fn a_burst_that_goes_quiet_is_reported_on_the_settle_gap_not_held_to_the_ceiling() {
        let settle = Duration::from_millis(80);
        let max = Duration::from_secs(3);
        let reports: Arc<Mutex<Vec<Duration>>> = Arc::new(Mutex::new(Vec::new()));
        let collected = Arc::clone(&reports);

        let started = Instant::now();
        let (receiver, feeder) = feed(1, Duration::ZERO, Duration::from_millis(600));
        coalesce_events_within(
            &receiver,
            settle,
            max,
            |_| vec![1u8],
            move |_| collected.lock().unwrap().push(started.elapsed()),
        );
        feeder.join().unwrap();

        let seen = reports.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert!(seen[0] >= settle, "reported before settling: {seen:?}");
        assert!(
            seen[0] < max / 4,
            "a quiet burst waited {:?}, as though the {max:?} ceiling were the only way \
             out: {seen:?}",
            seen[0]
        );
    }

    /// WS-10.1: a registration that fails leaves the watcher seeing less than it was
    /// asked to, which must be said rather than discarded -- and must not stop the
    /// paths that did register from being watched. Driven through `register_watches`'s
    /// injected `watch` so the failure is exact and not a path the operating system
    /// happens to allow today.
    #[test]
    fn a_watch_that_cannot_be_registered_degrades_the_state_without_losing_the_rest() {
        let root = temp_dir("git-register");
        let _scratch = Scratch::new(root.clone());
        fs::create_dir_all(root.join("refs/heads")).unwrap();
        fs::create_dir_all(root.join("logs/refs")).unwrap();
        fs::write(root.join("HEAD"), "ref: refs/heads/main\n").unwrap();

        let mut attempted: Vec<PathBuf> = Vec::new();
        let state = register_watches(&root, std::slice::from_ref(&root), |path, _mode| {
            attempted.push(path.to_path_buf());
            if path == root.join("refs/heads") {
                Err("Access is denied".to_string())
            } else {
                Ok(())
            }
        });

        // Everything that exists was still registered, the failure included.
        assert!(attempted.contains(&root), "{attempted:?}");
        assert!(attempted.contains(&root.join("refs")), "{attempted:?}");
        assert!(attempted.contains(&root.join("logs/refs")), "{attempted:?}");
        match &state {
            GitWatchState::Degraded { unwatched, message } => {
                assert_eq!(unwatched, &vec![root.join("refs/heads")]);
                assert!(message.contains("Access is denied"), "{message}");
            }
            GitWatchState::Watching => panic!("a failed registration reported as healthy"),
        }

        // And with nothing failing, the same repository is plainly watched: a missing
        // `refs/remotes` (no remotes yet) is not a degradation.
        assert_eq!(
            register_watches(&root, std::slice::from_ref(&root), |_, _| Ok(())),
            GitWatchState::Watching
        );
        fs::remove_dir_all(&root).ok();
    }

    /// WS-10.1, end to end: a real repository reports `Watching`, and one whose
    /// worktree gitdir is not on disk says it is blind to that worktree -- while still
    /// watching, and still reporting, every path that did register. A window that
    /// quietly stops noticing commits is indistinguishable from one where nothing has
    /// happened, which is the whole point of saying so.
    #[test]
    fn a_watcher_asked_about_a_worktree_that_is_not_there_says_so_and_watches_the_rest() {
        let root = temp_dir("git-degraded");
        let _scratch = Scratch::new(root.clone());
        fs::create_dir_all(root.join("refs/heads")).unwrap();
        fs::write(root.join("HEAD"), "ref: refs/heads/main\n").unwrap();

        let healthy: Arc<Mutex<Vec<GitWatchState>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_healthy = Arc::clone(&healthy);
        let watching = start_git_watcher_with_state(
            &root,
            std::slice::from_ref(&root),
            |_kind| {},
            move |state| seen_healthy.lock().unwrap().push(state),
        )
        .unwrap();
        assert_eq!(
            healthy.lock().unwrap().clone(),
            vec![GitWatchState::Watching]
        );
        drop(watching);

        let gone = root.join("worktrees/removed");
        let states: Arc<Mutex<Vec<GitWatchState>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_states = Arc::clone(&states);
        let changes: Arc<Mutex<Vec<GitChangeKind>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_changes = Arc::clone(&changes);
        let watcher = start_git_watcher_with_state(
            &root,
            &[root.clone(), gone.clone()],
            move |kind| seen_changes.lock().unwrap().push(kind),
            move |state| seen_states.lock().unwrap().push(state),
        )
        .unwrap();

        fs::write(root.join("refs/heads/feature"), "abc123\n").unwrap();
        std::thread::sleep(SETTLE * 3);

        let reported = states.lock().unwrap().clone();
        let kinds = changes.lock().unwrap().clone();
        drop(watcher);
        fs::remove_dir_all(&root).ok();

        match reported.as_slice() {
            [GitWatchState::Degraded { unwatched, message }] => {
                assert_eq!(unwatched, &vec![gone]);
                assert!(message.contains("no such directory"), "{message}");
            }
            other => panic!("expected one degraded state, got {other:?}"),
        }
        assert!(
            kinds.contains(&GitChangeKind::Refs),
            "the paths that did register must still be watched and reported: {kinds:?}"
        );
    }

    /// WS-10.1: an error arriving in place of an event (a watch whose handle has gone,
    /// a lost or overflowed queue) used to be dropped on the floor, leaving a window
    /// that looked healthy while nothing on disk reached it again. It now degrades the
    /// watch, and the events that do still arrive are reported as before. Driven
    /// through `report_git_events` with a channel of the test's own, which is the only
    /// way to deliver an error the backend would otherwise have to produce itself.
    #[test]
    fn an_error_in_place_of_an_event_degrades_the_watch_without_stopping_it() {
        let common = temp_dir("git-error");
        let _scratch = Scratch::new(common.clone());
        let (sender, receiver) = channel();
        let written = common.clone();
        let feeder = std::thread::spawn(move || {
            let common = written;
            sender
                .send(Err(
                    notify::Error::generic("the watch stopped").add_path(common.join("refs/heads"))
                ))
                .unwrap();
            sender
                .send(Ok(notify::Event::new(notify::EventKind::Any)
                    .add_path(common.join("refs/heads/main"))))
                .unwrap();
            std::thread::sleep(SETTLE * 4);
        });

        let states: Arc<Mutex<Vec<GitWatchState>>> = Arc::new(Mutex::new(Vec::new()));
        let kinds: Arc<Mutex<Vec<GitChangeKind>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_states = Arc::clone(&states);
        let seen_kinds = Arc::clone(&kinds);
        report_git_events(
            &receiver,
            &common,
            std::slice::from_ref(&common),
            move |kind| seen_kinds.lock().unwrap().push(kind),
            move |state| seen_states.lock().unwrap().push(state),
        );
        feeder.join().unwrap();

        match states.lock().unwrap().as_slice() {
            [GitWatchState::Degraded { unwatched, message }] => {
                assert_eq!(unwatched, &vec![common.join("refs/heads")]);
                assert!(message.contains("the watch stopped"), "{message}");
            }
            other => panic!("expected one degraded state, got {other:?}"),
        }
        assert_eq!(
            kinds.lock().unwrap().clone(),
            vec![GitChangeKind::Refs],
            "an error must not cost the burst the events that did arrive"
        );
    }
}
