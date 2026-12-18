// A panic in a desktop editor takes the window with it, and the user's unsaved work with that.
// `ide-workspace` has denied these two since WS-2; this is the rest of the tree catching up, and
// the 28 `unwrap`/`expect` calls that sat in non-test code with nothing watching them (REL-3).
//
// Declared here rather than in `[workspace.lints]` for the reason `ide-workspace/src/lib.rs`
// records -- cargo refuses a `[lints.clippy]` table beside an inherited one -- and for a second:
// an integration test under `tests/` is its own crate, so a workspace lint would sweep in every
// fixture helper in it and force an allow on each. This reaches the code that ships.
//
// `expect` rather than `allow` at each surviving site, so one that stops needing the suppression
// is reported instead of carrying it for ever.
#![deny(clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

use file_tree::WorkspaceManager;
use ide_workspace::durable::{prune_backups, sweep_stale_temps};
use ide_workspace::file_tree::{self, FileNode};
use ide_workspace::recovery::{
    self, DiskState, Effect, Intent, IntentLog, RecordError, RecoveryReport, Role, STALE_TEMP_AGE,
};
use ide_workspace::resource_events::{
    self, Expectation, ExpectedWrites, OperationKind, ResourceWatch, WatchOutput, WatcherState,
    WatcherStatus,
};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::{env, path::Path, sync::Mutex};
use tauri::{AppHandle, Emitter, Manager, State};
/// What this build was linked as: `production`, or `test` when cargo was given a feature that
/// only a test build has (`build.rs` decides from the features themselves). It is here as a
/// static the linker keeps, so the flavour is a run of bytes inside the binary that
/// `scripts/validate-artifact.mjs --binary` can look for: an installer is then checked against
/// what was linked rather than against what a configuration file beside it claims.
#[used]
static BUILD_FLAVOR_MARKER: &[u8] =
    concat!("yavin-build-flavor=", env!("YAVIN_BUILD_FLAVOR")).as_bytes();

/// The flavour, for anything that reports what is running.
pub fn build_flavor() -> &'static str {
    env!("YAVIN_BUILD_FLAVOR")
}

#[cfg(test)]
mod build_flavor_tests {
    /// The flavour the binary carries is the one cargo was actually given its features as: a
    /// build with a test-only feature can never report itself as a production one.
    #[test]
    fn the_flavour_is_the_one_the_features_say() {
        let expected = if cfg!(any(feature = "test-registry", feature = "c2-test-profiles")) {
            "test"
        } else {
            "production"
        };
        assert_eq!(super::build_flavor(), expected);
        let marker = String::from_utf8(super::BUILD_FLAVOR_MARKER.to_vec()).unwrap();
        assert_eq!(marker, format!("yavin-build-flavor={expected}"));
    }
}

mod backups;
// The command list `build.rs` includes to declare a permission for each name (SEC-04). It is a
// module here only so its tests run: nothing at run time reads the list, because what it
// governs was decided when the crate was built.
mod c2_capability;
mod checkers;
#[cfg(test)]
mod commands;
mod dap;
mod discard_copy;
mod extension_dependencies;
mod extension_diagnostics;
mod extension_host;
mod extension_package;
mod extension_permissions;
mod extension_profiles;
mod extension_secrets;
mod extension_service;
mod extension_state;
mod extension_trust;
mod extension_webviews;
mod extensions;
mod external;
mod git;
mod localgit;
mod localgit_restore;
mod lsp;
mod marketplace;
mod openvsx;
mod package_trust;
mod paths;
mod ports;
mod process_capability;
mod registry_trust;
mod reveal;
mod session;
mod store_events;
mod terminal;
mod terminal_shell;
mod terminal_stream;
mod test_runner;
// REL-5.6: the guard that removes a test's temporary folder however the test ends -- one
// definition for the whole crate, which every test family here uses.
#[cfg(test)]
mod test_scratch;
mod trust;
mod vsix;
mod window_focus;
mod workbench;
use backups::{backup_clear, backup_list, backup_write};
use checkers::{available_checkers, cancel_checker, run_checker, Checks};
use dap::{dap_available_adapters, dap_send, dap_start, dap_stop, dap_stop_all, DapSessions};
use discard_copy::{discard_copy_clear, discard_copy_restore, discard_copy_save};
use extension_host::{
    ext_host_send, ext_host_start, ext_host_stop, ext_host_stop_all, ExtHostSessions,
};
use extension_service::{
    extensions_diagnostics, extensions_diagnostics_clear, extensions_diagnostics_note,
    extensions_diagnostics_report, extensions_dismiss_set_aside, extensions_list,
    extensions_profile_create, extensions_profile_delete, extensions_profile_rename,
    extensions_profile_select, extensions_profile_setting, extensions_profile_settings,
    extensions_profiles, extensions_read_resource, extensions_restore_set_aside,
    extensions_safe_mode, extensions_set_enabled, extensions_set_grants, extensions_start_over,
    ExtensionService,
};
use external::{open_external_url, open_terminal_link};
use git::{
    git_cancel_repo, git_clone_repo, git_close_repo, git_exec, git_init_repo, git_open_repo,
    git_probe_worktree, git_remove_stale_lock, git_repo_state, git_stale_lock, git_unwatch_repo,
    git_watch_repo, GitJobs, GitWatches, NetworkLocks, Repos, StashLocks,
};
use localgit::lg09::{
    localgit_compare_git, localgit_gc_plan, localgit_gc_purge, localgit_gc_roll_back,
    localgit_gc_run, localgit_integrity, localgit_promote, localgit_storage,
};
use localgit::{
    localgit_abort, localgit_ai_associate, localgit_ai_checkpoint, localgit_ai_commit,
    localgit_ai_record_changes, localgit_ai_report, localgit_ai_run, localgit_ai_runs,
    localgit_ai_undo, localgit_blob_info, localgit_branches, localgit_cancel, localgit_checkpoint,
    localgit_checkpoints, localgit_cherry_pick, localgit_close, localgit_commit, localgit_continue,
    localgit_create_branch, localgit_create_tag, localgit_delete_branch, localgit_delete_tag,
    localgit_diff_commits, localgit_diff_workspace, localgit_get_tag, localgit_head,
    localgit_history, localgit_index, localgit_info, localgit_merge, localgit_open,
    localgit_operation, localgit_put_overlays, localgit_read_blob, localgit_read_commit,
    localgit_read_tree, localgit_reflog, localgit_refs, localgit_reset, localgit_resolve,
    localgit_restore, localgit_revert, localgit_snapshot, localgit_stage, localgit_stage_hunks,
    localgit_stash_apply, localgit_stash_drop, localgit_stash_list, localgit_stash_push,
    localgit_status, localgit_switch, localgit_tags, localgit_tree, localgit_unstage,
    localgit_verify, LocalGit,
};
use lsp::{
    lsp_choose_program, lsp_send, lsp_servers, lsp_start, lsp_stop, lsp_stop_all, LspSessions,
    ProjectServers,
};
use ports::{list_listening_ports, stop_listening_process, stop_listening_process_tree};
use session::{forget_workspace, read_session, save_workspace_session, Sessions};
use terminal::{
    terminal_ack, terminal_close, terminal_close_all, terminal_kill, terminal_open,
    terminal_resize, terminal_shells, terminal_subscribe, terminal_unsubscribe, terminal_write,
    Terminals,
};
use test_runner::{cancel_test, run_test, TestRuns};
use trust::{forget_trusted_folder, set_workspace_trust, trusted_folders, workspace_trust, Trust};
use workbench::{cancel_search, read_notices, search_captures, search_project, write_file_guarded};

struct Workspace(Mutex<Option<WorkspaceManager>>);

/// Files outside the workspace that the user chose in a native dialog, and so may be opened
/// and saved (ED-2).
///
/// Before this, a window with no folder open could not save a new file anywhere -- the only
/// way out of an untitled document was to throw the text away -- and with a folder open,
/// nothing outside it could be opened or saved to at all.
///
/// A grant is created only from a path the OS dialog returned, never from one the window
/// asked for: choosing the file in the dialog is the user's permission, and the window cannot
/// grant itself anything by naming a path. Each grant is for that one file -- reading it,
/// writing it, asking whether it is read-only. Listing, renaming, deleting, copying and every
/// recursive operation stay inside the workspace. Grants last as long as the process and are
/// never written down.
/// Files outside the workspace that a language server named in a message to this window, and
/// so may be read -- never written (ED-2).
///
/// Go to Definition into a dependency, a standard library, a sibling package: the answer is a
/// path outside the folder the user opened, and reading it was refused, so the jump ended in an
/// error banner. The user did not pick the file in a dialog, so there is nothing to treat as
/// their permission to write it; what there is, is a server this window started, for this
/// workspace, telling the window that this is where the symbol lives. That is enough to show
/// the file, and not enough to change it: Yavin reports such a file as read-only, and Save As
/// -- which goes through the dialog, and so through a real grant -- is how it becomes editable.
///
/// The set is bounded, because a server that named a new path in every message would otherwise
/// grow it without limit.
const REPORTED_LIMIT: usize = 4096;

/// How many paths are taken from one message. A server's answer to one request mentions a
/// handful; a workspace-symbol answer mentions many; nothing legitimate mentions thousands.
const REPORTED_PER_MESSAGE: usize = 256;

#[derive(Default)]
pub(crate) struct ExternalFiles {
    /// Chosen in a dialog: readable and writable.
    granted: Mutex<HashSet<String>>,
    /// Readable only: named by a language server, or restored from the session (ED-2.1). Both
    /// mint the same right, which is why they share a set -- the permission is what the set
    /// holds, and where it came from changes nothing about what may be done with the file.
    reported: Mutex<HashSet<String>>,
}

impl ExternalFiles {
    /// Records the user's choice and answers with the path to use for it.
    ///
    /// Canonical, so one file cannot be granted under two spellings, and so a link cannot be
    /// pointed somewhere else afterwards: a chosen file is resolved as it is, and a Save As
    /// target that does not exist yet is resolved through its folder, which must.
    fn grant(&self, chosen: &Path) -> Result<String, String> {
        let canonical = match chosen.canonicalize() {
            Ok(path) => path,
            Err(_) => {
                let name = chosen.file_name().ok_or("That is not a file name")?;
                let folder = chosen.parent().ok_or("That file has no folder")?;
                folder
                    .canonicalize()
                    .map_err(|error| format!("That folder cannot be used: {error}"))?
                    .join(name)
            }
        };
        let path = file_tree::clean_path_str(&canonical);
        self.granted
            .lock()
            .map_err(|error| error.to_string())?
            .insert(key_of(&path));
        Ok(path)
    }

    /// Records every file a language server named in one message it sent this window, so the
    /// window may show them (ED-2). Nothing here makes a file writable.
    pub(crate) fn note_reported(&self, message: &str) {
        let Ok(mut reported) = self.reported.lock() else {
            return;
        };
        for uri in file_uris_in(message).take(REPORTED_PER_MESSAGE) {
            if reported.len() >= REPORTED_LIMIT {
                return;
            }
            reported.insert(key_of(&file_tree::clean_path_str(Path::new(&uri))));
        }
    }

    /// Makes a file the session recorded readable again, so a tab restored over it has its
    /// contents rather than being dropped in silence (ED-2.1).
    ///
    /// **Read-only, deliberately, even for a file the user originally chose in a dialog.** The
    /// session file lives in the user's own configuration directory and is meant to be editable
    /// by hand, so the paths in it are a list this process is told rather than one it
    /// established. Reading what that list names is the same trust the session already has --
    /// it reopens those tabs either way -- while writing to it is not, and a right to write
    /// that nobody granted in this run is not one worth restoring automatically. Save As, and
    /// reopening through the dialog, both still mint a full grant.
    ///
    /// Shares `REPORTED_LIMIT` with the servers' paths for the same reason it exists: the set
    /// is bounded, and a session is capped well below it.
    pub(crate) fn note_restored(&self, path: &str) -> Result<(), String> {
        let cleaned = file_tree::clean_path_str(Path::new(path));
        let mut reported = self.reported.lock().map_err(|error| error.to_string())?;
        if reported.len() >= REPORTED_LIMIT {
            return Err("Too many files are already open from outside the folder.".into());
        }
        reported.insert(key_of(&cleaned));
        Ok(())
    }

    fn holds(set: &Mutex<HashSet<String>>, cleaned: &str) -> Result<bool, String> {
        Ok(set
            .lock()
            .map_err(|error| error.to_string())?
            .contains(&key_of(cleaned)))
    }

    /// Whether `path` is a file a server named and the user has not been given write access to:
    /// readable, and reported to the window as read-only.
    fn reported_only(&self, path: &str) -> Result<bool, String> {
        let cleaned = file_tree::clean_path_str(Path::new(path));
        Ok(Self::holds(&self.reported, &cleaned)? && !Self::holds(&self.granted, &cleaned)?)
    }

    /// A manager for a file that may be read: granted, or named by a server.
    fn readable(&self, path: &str) -> Result<Option<WorkspaceManager>, String> {
        let cleaned = file_tree::clean_path_str(Path::new(path));
        if !Self::holds(&self.granted, &cleaned)? && !Self::holds(&self.reported, &cleaned)? {
            return Ok(None);
        }
        Self::rooted_at_its_folder(&cleaned)
    }

    fn rooted_at_its_folder(cleaned: &str) -> Result<Option<WorkspaceManager>, String> {
        let folder = Path::new(cleaned)
            .parent()
            .ok_or("That file has no folder")?;
        WorkspaceManager::new(folder).map(Some)
    }

    /// A manager for `path` when it is a granted external file: rooted at the file's own
    /// folder, so the file goes through exactly the checks a workspace file goes through --
    /// and nothing else is reachable through it, because only this one path is granted.
    fn manager(&self, path: &str) -> Result<Option<WorkspaceManager>, String> {
        let cleaned = file_tree::clean_path_str(Path::new(path));
        if !Self::holds(&self.granted, &cleaned)? {
            return Ok(None);
        }
        Self::rooted_at_its_folder(&cleaned)
    }
}

/// Every `file://` URI in `text`, as the path it names. A language server's messages are JSON,
/// so the URIs are inside string literals: the scan takes what follows `file://` up to the
/// quote that ends the literal, which is where a URI always ends.
fn file_uris_in(text: &str) -> impl Iterator<Item = String> + '_ {
    text.match_indices("file://").filter_map(|(at, _)| {
        let rest = &text[at..];
        let end = rest.find('"').unwrap_or(rest.len());
        path_of_file_uri(&rest[..end])
    })
}

/// The path a `file://` URI names, or `None` for one this cannot read.
///
/// `file:///C:/x/y` is a Windows path, `file:///home/a` a POSIX one, and `file://server/share`
/// a UNC path; percent escapes are decoded, because a server sends `%20` for a space and the
/// file on disk has the space.
fn path_of_file_uri(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("file://")?;
    // A query or fragment is not part of the path, and nothing Yavin opens has one.
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let decoded = percent_decoded(rest)?;
    let path = match decoded.strip_prefix('/') {
        // `/C:/x` -- a Windows path whose drive letter the URI's root slash precedes.
        Some(after) if is_windows_drive(after) => after.to_string(),
        Some(_) => decoded.clone(),
        // No root slash: an authority, which for a file URI is a UNC host.
        None if !decoded.is_empty() => format!("//{decoded}"),
        None => return None,
    };
    (!path.is_empty()).then_some(path)
}

/// Whether `text` starts with a drive letter and a colon, as `C:/x` does.
fn is_windows_drive(text: &str) -> bool {
    let mut characters = text.chars();
    characters.next().is_some_and(|c| c.is_ascii_alphabetic())
        && characters.next() == Some(':')
        && matches!(characters.next(), None | Some('/') | Some('\\'))
}

/// `%XX` escapes decoded; `None` if any escape is malformed, which no real URI has.
fn percent_decoded(text: &str) -> Option<String> {
    if !text.contains('%') {
        return Some(text.to_string());
    }
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text.get(index + 1..index + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// How a granted path is compared: two spellings of one Windows path differ in case without
/// being different files, and the window may send either.
fn key_of(path: &str) -> String {
    if cfg!(windows) {
        path.to_lowercase()
    } else {
        path.to_string()
    }
}

/// The manager one read runs under: the workspace's, or -- for a file outside it that the user
/// picked in a dialog, or that a language server named -- one rooted at that file's own folder
/// (ED-2). Reading is all this allows; `with_file` is what a write goes through.
pub(crate) fn with_readable_file<T>(
    state: &Workspace,
    external: &ExternalFiles,
    path: &str,
    action: impl FnOnce(&WorkspaceManager) -> Result<T, String>,
) -> Result<T, String> {
    match external.readable(path)? {
        Some(manager) => action(&manager),
        None => with_workspace(state, action),
    }
}

/// The manager one file operation runs under: the workspace's, or -- for a file outside it
/// that the user picked in a dialog -- one rooted at that file's own folder (ED-2).
pub(crate) fn with_file<T>(
    state: &Workspace,
    external: &ExternalFiles,
    path: &str,
    action: impl FnOnce(&WorkspaceManager) -> Result<T, String>,
) -> Result<T, String> {
    match external.manager(path)? {
        Some(manager) => action(&manager),
        // A file a server named is readable and not writable, and saying so beats the refusal
        // the workspace check would give for a path it has never heard of (ED-2).
        None if external.reported_only(path)? => Err(format!(
            "{path} is outside the folder you opened. Use Save As to choose where to keep your \
             changes."
        )),
        None => with_workspace(state, action),
    }
}

/// The path to work with for a file the user picked in a native dialog: inside the workspace
/// it is validated against the root as ever, and outside it is granted (ED-2).
fn chosen_file(
    state: &Workspace,
    external: &ExternalFiles,
    chosen: &Path,
) -> Result<String, String> {
    let inside = state
        .0
        .lock()
        .map_err(|error| error.to_string())?
        .as_ref()
        .and_then(|manager| manager.validate_path(chosen).ok());
    match inside {
        Some(path) => Ok(file_tree::clean_path_str(&path)),
        None => external.grant(chosen),
    }
}

/// The live filesystem watch, and what Yavin's own file operations expect it to see.
/// Replacing the watch stops the previous one before anything else can be emitted from it.
#[derive(Default)]
pub(crate) struct Watch {
    current: Mutex<Option<ResourceWatch>>,
    expected: Arc<ExpectedWrites>,
    /// This process's crash-recovery intent log, opened at startup (see `recover_at_startup`).
    /// An error here means operations are performed without being recorded (WS-3).
    intents: OnceLock<Result<IntentLog, String>>,
    /// Why the last operation went unrecorded, if one did. Reported by `recovery_health`.
    degraded: Mutex<Option<String>>,
}

impl Watch {
    /// Remembers that an operation went ahead without a crash-recovery record.
    fn degraded(&self, reason: &str) {
        eprintln!("Crash recovery is unavailable: {reason}");
        if let Ok(mut held) = self.degraded.lock() {
            *held = Some(reason.to_string());
        }
    }
}

/// Whether this session's file operations are being recorded for crash recovery.
#[derive(serde::Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RecoveryHealth {
    available: bool,
    /// Why not, in the words of the failure, when `available` is false.
    reason: Option<String>,
}

/// What startup recovery found, for the UI to show (`recovery_report`).
#[derive(Default)]
struct Recovery {
    root: OnceLock<PathBuf>,
    report: Mutex<RecoveryReport>,
}

/// Reports every change under `root` to the UI as `resource-changes` batches, and the watch's
/// health as `watcher-status` (see `resource_events`).
fn watch_workspace(app: &AppHandle, watch: &Watch, root: &Path) {
    // The previous watch ends first, so none of its events can follow the new one's.
    if let Ok(mut guard) = watch.current.lock() {
        guard.take();
    }
    let handle = app.clone();
    let started =
        resource_events::start_resource_watcher(root, Arc::clone(&watch.expected), move |output| {
            // Local Git's snapshots follow the same stream natively (incremental scans).
            handle.state::<LocalGit>().observe(&output);
            let _ = match output {
                WatchOutput::Changes(batch) => handle.emit("resource-changes", batch),
                WatchOutput::Status(status) => handle.emit("watcher-status", status),
            };
        });
    match started {
        Ok(active) => {
            if let Ok(mut guard) = watch.current.lock() {
                *guard = Some(active);
            }
        }
        // Losing live updates is not fatal -- the explorer still has manual Refresh -- but
        // the UI is told, rather than left believing the folder is watched.
        Err(error) => {
            eprintln!("Cannot watch workspace: {error}");
            let status = WatcherStatus {
                generation: 0,
                root: file_tree::clean_path_str(root),
                state: WatcherState::Failed,
                message: Some(error),
            };
            app.state::<LocalGit>()
                .observe(&WatchOutput::Status(status.clone()));
            let _ = app.emit("watcher-status", status);
        }
    }
}

/// One effect of a file operation, described twice: what the watcher's change will be matched
/// against (`expectation`, Module 03), and what crash recovery compares the disk with --
/// before the operation (`pre`) and after it (`post`).
pub(crate) struct Planned {
    path: PathBuf,
    expectation: Expectation,
    pre: DiskState,
    post: DiskState,
    role: Role,
}

impl Planned {
    /// An effect whose `pre` is whatever is at `path` now.
    pub(crate) fn new(path: PathBuf, expectation: Expectation, post: DiskState) -> Self {
        Planned {
            pre: DiskState::observe(&path),
            path,
            expectation,
            post,
            role: Role::Target,
        }
    }

    pub(crate) fn pre(mut self, pre: DiskState) -> Self {
        self.pre = pre;
        self
    }

    pub(crate) fn role(mut self, role: Role) -> Self {
        self.role = role;
        self
    }
}

/// The intent log once recovery has set it, waiting up to `RECOVERY_WAIT` for that (WS-4).
///
/// With recovery on a thread of its own, an operation can now arrive while it is still running.
/// Waiting is the right answer there and refusing is not: recovery is undoing interrupted work,
/// so letting the operation through would race it, and failing the user's first save after launch
/// to say so would be a worse way to be correct.
///
/// Polled rather than parked on `OnceLock::wait`, because that cannot be given a bound and this
/// runs on a command's thread: a recovery that panicked before setting the log would park every
/// operation for the rest of the session with nothing to wake them. The poll is coarse on purpose
/// -- recovery takes as long as it takes, and 20 ms of latency on a path that was blocking the
/// whole of startup until now is not worth a condition variable.
fn intents_when_ready(watch: &Watch) -> Option<&Result<IntentLog, String>> {
    intents_within(watch, RECOVERY_WAIT)
}

/// `intents_when_ready` with the bound given, so a test need not wait out the real one.
fn intents_within(watch: &Watch, bound: std::time::Duration) -> Option<&Result<IntentLog, String>> {
    if let Some(opened) = watch.intents.get() {
        return Some(opened);
    }
    let until = std::time::Instant::now() + bound;
    while std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(20));
        if let Some(opened) = watch.intents.get() {
            return Some(opened);
        }
    }
    None
}

/// Durably records an operation's intent, before it touches the disk.
///
/// `None` means the operation goes ahead unrecorded (WS-3). Crash recovery is a safety net,
/// not a precondition: when the intent log could not be opened at all, or a record cannot be
/// written because the disk is full, refusing every save, rename and delete for the rest of
/// the session costs the user far more than an interrupted operation that cannot be settled
/// afterwards. The reason is kept, and `recovery_health` reports it.
///
/// It still refuses in the two cases where waiting is the right answer: recovery has not
/// finished starting, and too many operations are already in flight.
pub(crate) fn record_intent<'a>(
    watch: &'a Watch,
    operation: u64,
    kind: OperationKind,
    effects: Vec<Effect>,
) -> Result<Option<Intent<'a>>, String> {
    let log = match intents_when_ready(watch)
        .ok_or("Crash recovery has not started yet; try again in a moment.")?
    {
        Ok(log) => log,
        Err(error) => {
            watch.degraded(error);
            return Ok(None);
        }
    };
    match log.record(operation, kind.into(), effects) {
        Ok(intent) => Ok(Some(intent)),
        Err(RecordError::Busy(message)) => Err(format!("Yavin is busy: {message}.")),
        Err(RecordError::NotWritten(reason)) => {
            watch.degraded(&reason);
            Ok(None)
        }
    }
}

/// Runs one file operation as Module 03 describes it, with its crash-recovery intent recorded
/// first:
///
/// ```text
/// begin -> expect every effect -> record the intent durably -> mutate -> finish -> close intent
/// ```
///
/// The watcher credits the changes it causes to it (`operations`); a crash between recording
/// and closing leaves the record for the next start to settle (`recovery`). When the intent
/// cannot be recorded at all, the operation still runs, unrecorded (see `record_intent`).
pub(crate) fn expecting<T>(
    watch: &Watch,
    kind: OperationKind,
    plan: Vec<Planned>,
    run: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    expecting_operation(watch, kind, plan, run).map(|(_, value)| value)
}

/// `expecting`, also returning the operation's id -- the id the watcher credits the changes
/// it caused to, so that the caller (an open document saving itself) can recognise them as
/// its own when they arrive.
pub(crate) fn expecting_operation<T>(
    watch: &Watch,
    kind: OperationKind,
    plan: Vec<Planned>,
    run: impl FnOnce() -> Result<T, String>,
) -> Result<(u64, T), String> {
    let operation = watch.expected.begin(kind);
    let id = operation.id();
    let mut effects = Vec::with_capacity(plan.len());
    for planned in plan {
        let path = file_tree::clean_path_str(&planned.path);
        operation.expect(path.clone(), planned.expectation);
        effects.push(Effect {
            path,
            pre: planned.pre,
            post: planned.post,
            role: planned.role,
        });
    }
    // On failure the operation is dropped, which fails it: nothing has touched the disk.
    let intent = record_intent(watch, operation.id(), kind, effects)?;
    let result = run();
    operation.finish(&result);
    if let Some(intent) = intent {
        intent.close();
    }
    result.map(|value| (id, value))
}

/// The folders a create of `target` will make on the way, as effects of that create.
pub(crate) fn made_folders(target: &Path) -> Vec<Planned> {
    file_tree::missing_ancestors(target)
        .into_iter()
        .map(|folder| {
            Planned::new(folder, Expectation::Directory, DiskState::Directory).role(Role::Folder)
        })
        .collect()
}

/// Runs `action` on a copy of the workspace so long filesystem work does not hold the lock.
fn with_workspace<T>(
    state: &Workspace,
    action: impl FnOnce(&WorkspaceManager) -> Result<T, String>,
) -> Result<T, String> {
    let manager = state
        .0
        .lock()
        .map_err(|e| e.to_string())?
        .clone()
        .ok_or("Open a workspace first")?;
    action(&manager)
}

/// Release builds start without a workspace; development builds open the current directory.
#[tauri::command(async)]
fn get_default_workspace(
    app: AppHandle,
    state: State<'_, Workspace>,
    watch: State<'_, Watch>,
) -> Result<Option<String>, String> {
    let mut guard = state.0.lock().map_err(|e| e.to_string())?;
    if guard.is_none() && cfg!(debug_assertions) {
        *guard = Some(WorkspaceManager::new(
            env::current_dir().map_err(|e| e.to_string())?,
        )?);
    }
    let root = guard.as_ref().map(|manager| manager.root().to_path_buf());
    drop(guard);
    if let Some(root) = &root {
        watch_workspace(&app, &watch, root);
    }
    Ok(root.as_deref().map(file_tree::clean_path_str))
}

#[tauri::command(async)]
fn list_workspace_files(
    state: State<'_, Workspace>,
    path: String,
    max_depth: Option<usize>,
) -> Result<FileNode, String> {
    with_workspace(&state, |manager| {
        manager.list_directory(&path, max_depth.unwrap_or(1).min(12))
    })
}

#[tauri::command(async)]
fn read_file_content(
    state: State<'_, Workspace>,
    external: State<'_, ExternalFiles>,
    path: String,
) -> Result<String, String> {
    with_readable_file(&state, &external, &path, |manager| manager.read_file(&path))
}

/// An image for a Markdown preview, as raw bytes (not JSON numbers): see `read_image`.
#[tauri::command(async)]
fn read_image_file(
    state: State<'_, Workspace>,
    path: String,
) -> Result<tauri::ipc::Response, String> {
    with_workspace(&state, |manager| manager.read_image(&path)).map(tauri::ipc::Response::new)
}

#[tauri::command(async)]
fn is_read_only(
    state: State<'_, Workspace>,
    external: State<'_, ExternalFiles>,
    path: String,
) -> Result<bool, String> {
    // A file a server named, which the user has not picked in a dialog, is read-only to Yavin
    // however the file system has it: there is nothing standing for the user's permission to
    // write it. Save As, which goes through the dialog, is how it becomes editable (ED-2).
    if external.reported_only(&path)? {
        return Ok(true);
    }
    with_readable_file(&state, &external, &path, |manager| {
        manager.is_read_only(&path)
    })
}

#[tauri::command(async)]
fn create_file(
    state: State<'_, Workspace>,
    watch: State<'_, Watch>,
    path: String,
) -> Result<(), String> {
    with_workspace(&state, |manager| {
        let target = manager.validate_path(&path)?;
        let mut plan = made_folders(&target);
        plan.push(Planned::new(
            target,
            Expectation::content(b""),
            DiskState::file(b""),
        ));
        expecting(&watch, OperationKind::CreateFile, plan, || {
            manager.create_file(&path)
        })
    })
}

/// Creates `path` holding `content`, refusing if anything is already there -- Save As to a new
/// file, and saving a document whose file was deleted. One operation, as `create_file`;
/// returns its id (see `expecting_operation`).
#[tauri::command(async)]
fn create_file_with_content(
    state: State<'_, Workspace>,
    external: State<'_, ExternalFiles>,
    watch: State<'_, Watch>,
    path: String,
    content: String,
) -> Result<u64, String> {
    with_file(&state, &external, &path, |manager| {
        create_with_content(manager, &watch, &path, &content)
    })
}

fn create_with_content(
    manager: &WorkspaceManager,
    watch: &Watch,
    path: &str,
    content: &str,
) -> Result<u64, String> {
    let target = manager.validate_path(path)?;
    let bytes = content.as_bytes();
    let mut plan = made_folders(&target);
    plan.push(Planned::new(
        target,
        Expectation::content(bytes),
        DiskState::file(bytes),
    ));
    expecting_operation(watch, OperationKind::CreateFile, plan, || {
        manager.create_file_with(path, content)
    })
    .map(|(id, ())| id)
}

#[tauri::command(async)]
fn create_directory(
    state: State<'_, Workspace>,
    watch: State<'_, Watch>,
    path: String,
) -> Result<(), String> {
    with_workspace(&state, |manager| {
        let target = manager.validate_path(&path)?;
        let mut plan = made_folders(&target);
        plan.push(Planned::new(
            target,
            Expectation::Directory,
            DiskState::Directory,
        ));
        expecting(&watch, OperationKind::CreateDirectory, plan, || {
            manager.create_directory(&path)
        })
    })
}

#[tauri::command(async)]
fn rename_path(
    state: State<'_, Workspace>,
    watch: State<'_, Watch>,
    old_path: String,
    new_path: String,
) -> Result<(), String> {
    with_workspace(&state, |manager| {
        let old = manager.validate_entry(&old_path)?;
        let new = manager.validate_entry(&new_path)?;
        // A case-only rename leaves the old spelling resolving, on a case-insensitive disk, to
        // the same entry -- so it cannot be expected to be gone.
        let case_only = file_tree::clean_path_str(&old).to_lowercase()
            == file_tree::clean_path_str(&new).to_lowercase();
        let (old_after, old_state) = if case_only {
            (Expectation::Present, DiskState::Present)
        } else {
            (Expectation::Absent, DiskState::Absent)
        };
        let plan = vec![
            Planned::new(old, old_after, old_state),
            Planned::new(new, Expectation::Present, DiskState::Present),
        ];
        expecting(&watch, OperationKind::Rename, plan, || {
            manager.rename_path(&old_path, &new_path)
        })
    })
}

/// Deletes a workspace entry. `permanent` is a permanent delete rather than a move to the
/// Recycle Bin (ED-4.1): the window asks for that one through its own confirmation, and
/// nothing on the way here downgrades a recycling delete into it.
#[tauri::command(async)]
fn delete_path(
    state: State<'_, Workspace>,
    watch: State<'_, Watch>,
    path: String,
    recursive: bool,
    permanent: bool,
) -> Result<(), String> {
    with_workspace(&state, |manager| {
        let target = manager.validate_entry(&path)?;
        // A folder is recorded with its entry count, so an interrupted delete of it can be
        // told from one that never started.
        let pre = DiskState::observe_tree(&target);
        let plan = vec![Planned::new(target, Expectation::Absent, DiskState::Absent).pre(pre)];
        expecting(&watch, OperationKind::Delete, plan, || {
            manager.delete_path(&path, recursive, permanent)
        })
    })
}

#[tauri::command(async)]
fn duplicate_path(
    state: State<'_, Workspace>,
    watch: State<'_, Watch>,
    path: String,
) -> Result<String, String> {
    with_workspace(&state, |manager| {
        let p = manager.validate_path(&path)?;
        if p == manager.root() {
            return Err("Cannot duplicate the workspace root".into());
        }
        let source = file_tree::clean_path_str(p);
        let destination = file_tree::duplicate_destination(&source)?;
        // Everything written below the destination is the copy's, checked file by file
        // against the source.
        let copy = Expectation::CopyOf {
            source: source.clone(),
        };
        let copied = DiskState::CopyOf {
            source: source.clone(),
        };
        // WS-7.1: the hidden sibling a directory copy is built under, so an interrupted copy's
        // half-built tree is swept at the next start rather than left hidden in the folder. It
        // should be absent both before and after -- the copy renames it into place -- so a
        // recovery that finds it there knows the copy did not finish.
        let mut plan = vec![Planned::new(PathBuf::from(&destination), copy, copied)];
        if let Some(staging) = file_tree::staging_name(Path::new(&destination)) {
            plan.push(
                Planned::new(staging, Expectation::Absent, DiskState::Absent)
                    .pre(DiskState::Absent)
                    .role(Role::Temporary),
            );
        }
        expecting(&watch, OperationKind::Copy, plan, || {
            file_tree::copy_path(&source, &destination, false).map(|_| ())
        })?;
        Ok(destination)
    })
}

#[tauri::command(async)]
fn reveal_in_explorer(state: State<'_, Workspace>, path: String) -> Result<(), String> {
    with_workspace(&state, |manager| {
        let target = manager.validate_path(&path)?;
        // The shell API selects the item with no command line to split on a comma (WS-11.2).
        // `clean_path_str` is deliberately gone from here: it strips `\\?\` unconditionally, so
        // a path that is only reachable in that form was handed over in a spelling that names
        // something else, or nothing. `reveal_in_os_explorer` now does the conversion itself,
        // with the one helper that only ever returns a path naming the same folder.
        if reveal::shell_reveal(&target) {
            return Ok(());
        }
        file_tree::reveal_in_os_explorer(&target)
    })
}

/// Picks a folder and enters it, without the window freezing while either happens (WS-11.1).
///
/// Two separate problems, both from this having been a plain `#[tauri::command]`, which Tauri
/// runs on the UI thread:
///
/// * The dialog blocked it. `rfd::AsyncFileDialog` does not -- on Windows it runs the dialog on
///   a thread of its own, and on macOS it dispatches to the main queue, so it is correct to
///   await from anywhere. That is why the old "native dialogs stay on the main thread" comment
///   is gone rather than worked around: it was true of the blocking API, not of this one.
/// * `enter_workspace` blocked it for seconds afterwards -- stopping debug adapters (up to
///   `LEAVING_BUDGET`), telling the extension hosts, revoking Local Git handles, starting the
///   watcher. None of that needs the main thread, so it runs on a blocking worker.
///
/// `workspace-opening` marks the boundary between the two, which is the one thing the renderer
/// cannot observe: dialog and entry are a single command, so from the outside there is no moment
/// at which the user stopped choosing and the folder started opening. Without it the window sits
/// silent for the seconds after the dialog closes.
///
/// Emitted only once a folder has actually been chosen -- a cancelled dialog leaves no trace --
/// and only here. `open_workspace` needs none: its caller already knows, because there is no
/// dialog in front of the work.
#[tauri::command(async)]
async fn open_folder_dialog(
    app: AppHandle,
    window: tauri::Window,
    webview: tauri::Webview,
) -> Result<Option<String>, String> {
    let Some(path) = file_tree::pick_workspace_folder(&window).await? else {
        return Ok(None);
    };
    let _ = app.emit("workspace-opening", &path);
    let label = webview.label().to_string();
    entering(app, label, path).await.map(Some)
}

/// Runs `enter_workspace` off the UI thread and flattens the join error into the same `Result`.
///
/// A panic in the worker would otherwise surface as a join error with nothing said; the window
/// is left without a workspace either way, so it is reported like any other failure to open one.
async fn entering(app: AppHandle, window: String, path: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || enter_workspace(&app, &window, &path))
        .await
        .map_err(|e| format!("Opening the folder did not finish: {e}"))?
}

/// A chosen folder as a workspace, and the one spelling of its root the UI is given back.
///
/// That spelling is the canonical root, cleaned for the UI -- the same string the tree's root
/// node carries -- never the spelling the folder arrived in. The dialog hands back the path as
/// the user navigated to it (a junction, a `subst` drive, a short name, a different case), and
/// returning that meant one folder had two spellings: the recent list and the session kept the
/// dialog's while the tree and every later lookup used the canonical one, and the explorer and
/// Source Control, keyed on the workspace path, mounted twice as it changed from one to the other.
fn workspace_for(path: &Path) -> Result<(WorkspaceManager, String), String> {
    let manager = WorkspaceManager::new(path)?;
    let root = file_tree::clean_path_str(manager.root());
    Ok((manager, root))
}

/// Makes `path` the window's workspace and starts watching it, whichever way it was chosen.
/// One stop step: a name for the report, and the work.
type StopStep = (&'static str, fn(&AppHandle));

/// Everything that has to end when the application does, in the order it has always been in.
///
/// Terminals first: a shell's children are the most likely to outlive the window, and ending
/// them is also the quickest of these. The order is pinned by a test, because a refactor that
/// quietly reordered it would be invisible until something was orphaned.
const EXIT_STEPS: &[StopStep] = &[
    ("terminals", |app| {
        terminal::close_all(&app.state::<Terminals>())
    }),
    // Language servers too: the renderer shuts them down politely when it can, and whatever is
    // left is ended here rather than orphaned.
    ("language servers", |app| {
        lsp::stop_all(&app.state::<LspSessions>())
    }),
    // Debug adapters, and the programs they debug (IDE-05).
    ("debug adapters", |app| {
        dap::stop_all(&app.state::<DapSessions>())
    }),
    // Extension hosts, and whatever their extensions were doing (IDE-08).
    ("extension hosts", |app| {
        extension_host::stop_all(&app.state::<ExtHostSessions>())
    }),
    // EXT-33 E5: end any contained server, remove its workspace ACE, and wait for the ACL
    // workers to quiesce so none outlives the app.
    ("contained servers", |app| {
        app.state::<ide_workspace::c2::C2Authority>().shutdown()
    }),
    // A checker is a child process too, and a cold `cargo check` outlives the window by minutes
    // if nothing stops it.
    ("checkers", |app| {
        checkers::cancel_running(&app.state::<Checks>())
    }),
    // A test run is a child process too (WS5); stop any still going.
    ("test runs", |app| {
        test_runner::cancel_all_runs(&app.state::<TestRuns>())
    }),
];

/// What belongs to the workspace being left, and must not run on in the one being entered.
///
/// Not [`EXIT_STEPS`]: a folder switch is not a shutdown. Terminals survive it by design --
/// switching detaches their views and the workspace's `TerminalService` keeps them
/// (TERMINAL-03) -- and ending language servers, checkers and test runs here would stop work the
/// user did not ask to stop. (The issue proposed reusing the exit list for both; it cannot be,
/// for that reason. The helper and the budget are shared, which is the part that was worth
/// sharing.)
const LEAVING_STEPS: &[StopStep] = &[("debug adapters", |app| {
    dap::stop_all(&app.state::<DapSessions>())
})];

/// Which steps did not finish inside their share of the budget.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct StopReport {
    unfinished: Vec<&'static str>,
}

impl StopReport {
    /// What to say about it, or `None` when everything finished.
    fn describe(&self) -> Option<String> {
        match self.unfinished.as_slice() {
            [] => None,
            names => Some(format!("still shutting down: {}", names.join(", "))),
        }
    }
}

/// Runs `steps`, each on a worker with its share of `budget`, and reports which did not finish.
///
/// **The caller proceeds regardless. That is the point** (WS-11.3). Before this, the exit
/// sequence and the folder switch both ran their stop work inline with no deadline of any kind,
/// so one child that would not die held the whole application -- at exit, a window that will not
/// close; on a switch, a folder that will not open.
///
/// Abandoning a step is safe because every child Yavin starts is in a kill-on-close job object
/// (`ide-workspace/src/lsp_process.rs`): they die with the process whether or not anybody waited
/// for them. What is lost by abandoning is the orderly part -- a politely closed stdin, a
/// flushed log -- not the guarantee that nothing outlives the app.
///
/// The budget is divided per step rather than shared, so one slow step cannot starve the rest.
/// Dividing wastes time when an early step is slow and the later ones are instant; sharing would
/// mean a single hung step consuming all of it and the rest never being asked at all, which is
/// the failure this exists to prevent.
fn stop_steps(app: &AppHandle, steps: &[StopStep], budget: std::time::Duration) -> StopReport {
    let handle = app.clone();
    let mut bounded: Vec<(&'static str, BoundedStep)> = steps
        .iter()
        .map(|(name, step)| {
            let step = *step;
            let handle = handle.clone();
            (*name, Box::new(move || step(&handle)) as BoundedStep)
        })
        .collect();
    run_bounded(&mut bounded, budget)
}

/// One piece of bounded work, as [`run_bounded`] takes it.
type BoundedStep = Box<dyn FnOnce() + Send + 'static>;

/// The loop itself, over work that is already closed over whatever it needs.
///
/// Separate from [`stop_steps`] so the deadline behaviour can be tested with steps of a test's
/// own making: building a Tauri `AppHandle` in a unit test is not practical, and the part worth
/// pinning -- that a step which never returns costs its share and nothing more -- has nothing to
/// do with what the steps are.
fn run_bounded(
    steps: &mut Vec<(&'static str, BoundedStep)>,
    budget: std::time::Duration,
) -> StopReport {
    let mut report = StopReport::default();
    let Ok(count) = u32::try_from(steps.len()) else {
        return report;
    };
    let share = budget / count.max(1);
    for (name, step) in steps.drain(..) {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            step();
            // The receiver is gone if the step was abandoned; nothing to report to.
            let _ = done.send(());
        });
        if finished.recv_timeout(share).is_err() {
            report.unfinished.push(name);
        }
    }
    report
}

/// How long the whole shutdown may take. Past it the window closes with work still winding down,
/// which is the better of the two outcomes: the children die with the process anyway.
const EXIT_BUDGET: std::time::Duration = std::time::Duration::from_secs(5);

/// And a folder switch, which is a thing the user is waiting on rather than the end of the
/// session -- so less of it.
const LEAVING_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

/// Enters `path` as the workspace, reporting the one spelling of its root the UI is given back.
///
/// State is resolved from `app` rather than taken as `State<'_, _>` parameters (WS-11.1). Those
/// are borrows tied to a command's own frame, and this now runs on a blocking worker: the slow
/// parts -- stopping debug adapters, telling the extension hosts, revoking Local Git handles and
/// starting the watcher -- took seconds with the window frozen behind them, because the command
/// was synchronous and so ran on the UI thread.
fn enter_workspace(app: &AppHandle, window: &str, path: &str) -> Result<String, String> {
    let state = app.state::<Workspace>();
    let watch = app.state::<Watch>();
    let (manager, root) = workspace_for(Path::new(path))?;
    let watched = manager.root().to_path_buf();
    *state.0.lock().map_err(|e| e.to_string())? = Some(manager);
    // Local Git handles of the workspace left are revoked: nothing late from it gets through.
    let now = ide_localgit::WorkspaceSpec::from_paths(&[&watched])
        .ok()
        .map(|spec| spec.workspace_id);
    app.state::<LocalGit>().revoke_except(now.as_deref());
    // A debug session belongs to the workspace it debugs: the renderer ends it on leaving, and
    // whatever adapter (and debuggee) is left is ended here rather than outliving it (IDE-05).
    // Bounded, so a stuck adapter delays the new workspace by at most `LEAVING_BUDGET` instead
    // of indefinitely (WS-11.3).
    let report = stop_steps(app, LEAVING_STEPS, LEAVING_BUDGET);
    // So are the window's extension hosts: an extension of A never runs on in B (IDE-08) --
    // and any host started in another workspace than this one (EXT-11).
    let entered = state
        .0
        .lock()
        .ok()
        .and_then(|open| open.as_ref().map(|m| m.root().display().to_string()));
    app.state::<ExtHostSessions>()
        .workspace_entered(window, entered.as_deref());
    // Its terminals are not: switching workspace detaches their views and the workspace's
    // TerminalService keeps them (TERMINAL-03); the page and the application end them.
    watch_workspace(app, &watch, &watched);
    // Said, not waited for: the workspace is open either way, and a user who sees the editor
    // come up should be told what is still winding down behind it rather than held until it is.
    if let Some(message) = report.describe() {
        eprintln!("Leaving the previous workspace, {message}");
        let _ = app.emit("workspace-shutdown-pending", message);
    }
    Ok(root)
}

/// Opens a folder the user has already chosen once -- restoring the last session, or a pick
/// from the recent list -- without putting a dialog in front of them.
///
/// It is as powerful as `open_folder_dialog` and grants the same access: from here on, every
/// file command is bounded by this root rather than the previous one. What it checks is only
/// that the path exists and is a directory (`WorkspaceManager` canonicalizes it) -- not that
/// the user ever chose it, which no command can tell. The protection against opening
/// something unexpected is that the only paths sent here come from the user's own session
/// file. A folder that has been moved or deleted since is reported as an error rather than
/// silently leaving the previous workspace in place.
#[tauri::command(async)]
async fn open_workspace(
    app: AppHandle,
    webview: tauri::Webview,
    path: String,
) -> Result<String, String> {
    // Already `(async)` before WS-11.1, so this path never froze the window -- but it ran
    // `enter_workspace` on an async-runtime thread, where its blocking waits held a runtime
    // worker. The same blocking worker as the dialog path, so both behave alike.
    let label = webview.label().to_string();
    entering(app, label, path).await
}

// A side-effect-free folder picker: unlike `open_folder_dialog`, this never replaces
// the active file-tree workspace. Used to add an extra repository to Source Control.
#[tauri::command(async)]
async fn pick_folder_dialog(window: tauri::Window) -> Result<Option<String>, String> {
    file_tree::pick_workspace_folder(&window).await
}

/// Makes the files a restored session recorded outside the workspace readable again (ED-2.1).
///
/// Called once, with the session's own file list, before the tabs are reopened. A path inside
/// the workspace needs nothing and is skipped here -- the workspace check already allows it --
/// so this only ever widens what is readable by the paths the session itself holds, and only
/// to reading. See `ExternalFiles::note_restored` for why it is not a full grant.
///
/// Answers with both lists: the paths it made readable, and the ones that are outside and it
/// could not. The second is the point -- without it the window cannot tell a file it was unable
/// to permit from one deleted since last time, and reporting the second as a failure would mean
/// complaining every time somebody tidies up a file between two runs.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RestoredExternals {
    restored: Vec<String>,
    refused: Vec<String>,
}

#[tauri::command]
fn restore_external_files(
    state: State<'_, Workspace>,
    external: State<'_, ExternalFiles>,
    paths: Vec<String>,
) -> Result<RestoredExternals, String> {
    let mut restored = Vec::new();
    let mut refused = Vec::new();
    for path in paths {
        let candidate = Path::new(&path);
        // Inside the open folder: nothing to grant, and nothing to report. Decided by
        // `validate_path`, the same check every workspace path goes through, rather than by a
        // prefix comparison of my own -- a path that merely starts with the root is not
        // necessarily inside it.
        let inside = state
            .0
            .lock()
            .map_err(|e| e.to_string())?
            .as_ref()
            .and_then(|manager| manager.validate_path(candidate).ok())
            .is_some();
        if inside {
            continue;
        }
        let cleaned = file_tree::clean_path_str(candidate);
        // One unusable path does not cost the rest their tabs.
        match external.note_restored(&cleaned) {
            Ok(()) => restored.push(cleaned),
            Err(_) => refused.push(cleaned),
        }
    }
    Ok(RestoredExternals { restored, refused })
}

#[tauri::command(async)]
async fn open_file_dialog(
    window: tauri::Window,
    state: State<'_, Workspace>,
    external: State<'_, ExternalFiles>,
) -> Result<Option<String>, String> {
    file_tree::pick_file(&window)
        .await?
        .map(|path| chosen_file(&state, &external, Path::new(&path)))
        .transpose()
}

/// The Save As dialog, opening in the workspace. What is chosen must be inside the workspace,
/// as every path Yavin writes must.
#[tauri::command(async)]
async fn save_file_dialog(
    window: tauri::Window,
    state: State<'_, Workspace>,
    external: State<'_, ExternalFiles>,
    default_name: Option<String>,
) -> Result<Option<String>, String> {
    // Read and released before the dialog is awaited: holding the workspace lock across a dialog
    // the user may leave open for minutes would block every other file command behind it.
    let root = state
        .0
        .lock()
        .map_err(|e| e.to_string())?
        .as_ref()
        .map(|manager| manager.root().to_path_buf());
    file_tree::pick_save_file(&window, default_name, root.as_deref())
        .await?
        .map(|path| chosen_file(&state, &external, Path::new(&path)))
        .transpose()
}

#[tauri::command(async)]
fn copy_path(
    state: State<'_, Workspace>,
    watch: State<'_, Watch>,
    src: String,
    dest: String,
    // WS-7.1: accept a copy that could not take everything, and report what it left.
    copy_what_is_readable: bool,
) -> Result<file_tree::CopyReport, String> {
    with_workspace(&state, |manager| {
        let destination = manager.validate_path(&dest)?;
        let source = file_tree::clean_path_str(manager.validate_path(&src)?);
        let target = file_tree::clean_path_str(&destination);
        let copy = Expectation::CopyOf {
            source: source.clone(),
        };
        let copied = DiskState::CopyOf {
            source: source.clone(),
        };
        let mut plan = made_folders(&destination);
        let staging = file_tree::staging_name(&destination);
        plan.push(Planned::new(destination, copy, copied));
        // The staging tree, as in `duplicate_path`: absent before and after, so one found at the
        // next start says the copy was interrupted, and is swept rather than left hidden.
        if let Some(staging) = staging {
            plan.push(
                Planned::new(staging, Expectation::Absent, DiskState::Absent)
                    .pre(DiskState::Absent)
                    .role(Role::Temporary),
            );
        }
        expecting(&watch, OperationKind::Copy, plan, || {
            file_tree::copy_path(&source, &target, copy_what_is_readable)
        })
    })
}

/// Opens this process's intent log and settles whatever a previous Yavin left in progress,
/// before any window can start a new operation. Cost follows the number of interrupted
/// operations and, for an interrupted copy, the size of what it had copied -- which is read
/// in bounded memory, but still read (WS-4).
/// How long an operation waits for recovery to finish before giving up on it (WS-4).
///
/// Not a deadline recovery has to meet -- it finishes when it finishes -- but a bound on how long
/// one command will sit waiting. Past it the caller gets the "not started yet" refusal that was
/// already the answer for an operation arriving before recovery had set up at all.
const RECOVERY_WAIT: std::time::Duration = std::time::Duration::from_secs(20);

/// Recovery, on a thread of its own (WS-4).
///
/// It used to run inside `.setup`, which is the main thread, before any window exists. Cost
/// follows the number of interrupted operations and, for an interrupted copy, the size of what had
/// been copied -- bounded in memory since this issue's first half, but still read, and still read
/// before the window appears. A workspace whose last session was interrupted mid-copy opened to
/// nothing for as long as comparing that copy took.
///
/// The ordering it guaranteed is kept: recovery is *undoing* interrupted operations, so a new
/// operation must not run beside it. What enforces that is `watch.intents`, which no operation can
/// record through until this thread sets it -- the refusal for an unset log was already written
/// and already says to try again in a moment. `intents_when_ready` turns that into a short wait
/// instead, so the first save after launch does not have to fail to be safe.
///
/// `intents` is set on every path out of `recover_at_startup`, including the failing ones, so a
/// waiter is never left for the whole bound by anything but real work.
fn recover_on_a_worker(app: &AppHandle) {
    let handle = app.clone();
    // Named, because a panic here is reported against the thread and "unnamed" would not say
    // which part of startup had stopped.
    let spawned = std::thread::Builder::new()
        .name("yavin-recovery".into())
        .spawn(move || recover_at_startup(&handle));
    if let Err(error) = spawned {
        // The thread could not start, so nothing will ever set `intents` and every operation
        // would wait out its bound and then refuse. Better to run it here, on the main thread,
        // exactly as before: slow is a great deal better than broken.
        eprintln!("Recovery could not be given a thread ({error}); running it inline.");
        recover_at_startup(app);
    }
}

fn recover_at_startup(app: &AppHandle) {
    let watch = app.state::<Watch>();
    let state = app.state::<Recovery>();
    let root = app
        .path()
        .app_local_data_dir()
        .map(|folder| folder.join("recovery"))
        .map_err(|error| error.to_string());
    let opened = root.and_then(|root| {
        let log = IntentLog::open(&root)?;
        let report = recovery::recover(&root, log.instance());
        for item in report.actions.iter().chain(&report.unresolved) {
            eprintln!("Recovery ({:?}): {}", item.outcome, item.message);
        }
        if let Ok(mut held) = state.report.lock() {
            *held = report;
        }
        let _ = state.root.set(root);
        Ok(log)
    });
    if let Err(error) = &opened {
        eprintln!("Crash recovery is unavailable: {error}");
    }
    let _ = watch.intents.set(opened);
    // Leftovers of Yavin's own settings writes; the settings files themselves are never swept.
    if let Ok(config) = app.path().app_config_dir() {
        sweep_stale_temps(&config, STALE_TEMP_AGE);
        prune_backups(&config.join("session.json"));
        prune_backups(&config.join("trusted-folders.txt"));
    }
}

/// Whether crash recovery is recording this session's operations, and why not if it is not.
/// Operations are never held back for it (WS-3); this is how the window says so.
#[tauri::command]
fn recovery_health(watch: State<'_, Watch>) -> RecoveryHealth {
    let reason = watch
        .intents
        .get()
        .and_then(|opened| opened.as_ref().err())
        .cloned()
        .or_else(|| watch.degraded.lock().ok().and_then(|held| held.clone()));
    RecoveryHealth {
        available: reason.is_none(),
        reason,
    }
}

/// What startup recovery did, and everything still waiting for the user.
#[tauri::command]
fn recovery_report(state: State<'_, Recovery>) -> Result<RecoveryReport, String> {
    let mut report = state.report.lock().map_err(|e| e.to_string())?.clone();
    if let Some(root) = state.root.get() {
        report.unresolved = recovery::unresolved(root);
    }
    Ok(report)
}

/// The user has dealt with these items: forget them. Nothing else is ever removed.
#[tauri::command]
fn recovery_dismiss(
    state: State<'_, Recovery>,
    ids: Vec<String>,
) -> Result<RecoveryReport, String> {
    let root = state.root.get().ok_or("Crash recovery is unavailable.")?;
    recovery::dismiss(root, &ids)?;
    recovery_report(state)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    if let Err(error) = tauri::Builder::default()
        .manage(Workspace(Mutex::new(None)))
        .manage(ExternalFiles::default())
        .manage(Watch::default())
        .manage(workbench::Jobs::default())
        .manage(Repos::default())
        .manage(StashLocks::default())
        .manage(NetworkLocks::default())
        .manage(GitJobs::default())
        .manage(GitWatches::default())
        .manage(Terminals::default())
        .manage(Trust::default())
        .manage(Sessions::default())
        .manage(Checks::default())
        .manage(TestRuns::default())
        .manage(LspSessions::default())
        .manage(ProjectServers::default())
        .manage(DapSessions::default())
        .manage(ExtHostSessions::default())
        // A window's extension hosts are its own (EXT-11): its page loading again ends what the
        // earlier page started, and so does the window closing -- no other window's.
        .on_page_load(|webview, payload| {
            if payload.event() == tauri::webview::PageLoadEvent::Started {
                webview
                    .state::<ExtHostSessions>()
                    .page_loaded(webview.label());
                // TERM-7.1: the page that opened these shells is gone, so they go with it. The
                // renderer's `closeLeftoverShells` was the only thing ending them, and it cannot
                // run during unload -- an IPC call does not finish there, which is why the
                // leftovers exist at all. So the old page's shells kept running until the next
                // terminal was opened and that fallback got around to them. It stays as the
                // fallback it is, for a page that never opens a terminal again.
                if webview.label() == terminal::TERMINAL_WINDOW {
                    terminal::close_all(&webview.state::<Terminals>());
                }
                // EXT-31: the page that showed its webviews is gone; the webview origin is
                // served to this webview, and its frames guarded.
                let webviews = webview.state::<extension_webviews::Webviews>();
                webviews.close_all(webview.label(), None);
                if webviews.needs_guard(webview.label()) {
                    extension_webviews::attach(webview, webview.app_handle().clone());
                }
            }
        })
        .on_window_event(|window, event| {
            // WS-6.4: focus is when a person looks at what this window is showing, so it is
            // when being a tick behind would be seen. The tick carries the rest of the time.
            if let tauri::WindowEvent::Focused(true) = event {
                store_events::look_now(window.app_handle());
            }
            if let tauri::WindowEvent::Destroyed = event {
                window
                    .state::<ExtHostSessions>()
                    .window_closed(window.label());
                window
                    .state::<extension_webviews::Webviews>()
                    .window_closed(window.label());
            }
        })
        .manage(ExtensionService::default())
        .manage(store_events::Stores::default())
        .manage(extension_webviews::Webviews::default())
        .manage(Recovery::default())
        .manage(LocalGit::default())
        .setup(|app| {
            recover_on_a_worker(app.handle());
            // The window's focus as the OS says it (EXT-27), followed from the UI thread.
            window_focus::follow(app.handle());
            // WS-6.4: what another window may write under this window's feet, and the tick that
            // notices. Registered here because this is where the state it reaches through is.
            store_events::watch_the_shared_stores(app.handle());
            // The extension inventory (EXT-02): Yavin's extensions folder, and in development
            // builds the repository's samples.
            if let Ok((root, development)) = extension_service::paths_of(app.handle()) {
                app.state::<ExtensionService>().set_paths(root, development);
            }
            // Local Git lives in Yavin's private data, never in a project.
            if let Ok(folder) = app.path().app_local_data_dir() {
                app.state::<LocalGit>().set_base(folder.join("local-git"));
            }
            // EXT-33 E4: the native C1 process capability. Its grants live in Yavin's config
            // folder; it ships with no profiles, so nothing runs until a profile is approved.
            let grants_file = app
                .path()
                .app_config_dir()
                .map(|dir| dir.join("process-grants.json"))
                .unwrap_or_else(|_| std::path::PathBuf::from("process-grants.json"));
            app.manage(process_capability::ProcessCapability::new(grants_file));
            // EXT-33 E5: the native C2 contained-server authority. Its grants and ACL journal live
            // in Yavin's config folder; it ships with no profiles, so nothing launches. Startup
            // reconciliation removes any workspace ACE a crash left before a launch is permitted.
            let config = app.path().app_config_dir().ok();
            let c2_grants = config
                .as_ref()
                .map(|dir| dir.join("c2-grants.json"))
                .unwrap_or_else(|| std::path::PathBuf::from("c2-grants.json"));
            let c2_journal = config
                .as_ref()
                .map(|dir| dir.join("c2-acl-journal.json"))
                .unwrap_or_else(|| std::path::PathBuf::from("c2-acl-journal.json"));
            // FEXT-7.1: extensions' own stored state, one record per extension and scope,
            // shared by every window on the machine through the WS-6 locked store rather than
            // through `localStorage`, where two windows overwrote each other's keys.
            let state_root = config
                .as_ref()
                .map(|dir| dir.join("extension-state"))
                .unwrap_or_else(|| std::path::PathBuf::from("extension-state"));
            app.manage(extension_state::ExtensionStateStore::new(state_root));
            let c2 = ide_workspace::c2::C2Authority::new(c2_grants, c2_journal);
            if let Err(e) = c2.reconcile() {
                // Fail closed: a workspace ACE could not be reconciled, so record it; launches are
                // gated by `may_start`'s fresh re-verify regardless, and production launches none.
                eprintln!("EXT-33 E5: C2 startup reconciliation did not complete cleanly: {e:?}");
            }
            app.manage(c2);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            localgit_open,
            localgit_close,
            localgit_info,
            localgit_verify,
            localgit_refs,
            localgit_reflog,
            localgit_read_commit,
            localgit_read_tree,
            localgit_blob_info,
            localgit_read_blob,
            localgit_put_overlays,
            localgit_snapshot,
            localgit_status,
            localgit_cancel,
            localgit_checkpoint,
            localgit_commit,
            localgit_head,
            localgit_history,
            localgit_checkpoints,
            localgit_tree,
            localgit_diff_commits,
            localgit_diff_workspace,
            localgit_restore,
            localgit_index,
            localgit_stage,
            localgit_unstage,
            localgit_stage_hunks,
            localgit_branches,
            localgit_create_branch,
            localgit_delete_branch,
            localgit_tags,
            localgit_get_tag,
            localgit_create_tag,
            localgit_delete_tag,
            localgit_switch,
            localgit_reset,
            localgit_revert,
            localgit_stash_push,
            localgit_stash_list,
            localgit_stash_apply,
            localgit_stash_drop,
            localgit_merge,
            localgit_cherry_pick,
            localgit_operation,
            localgit_resolve,
            localgit_continue,
            localgit_abort,
            localgit_compare_git,
            localgit_promote,
            localgit_gc_plan,
            localgit_gc_run,
            localgit_gc_roll_back,
            localgit_gc_purge,
            localgit_storage,
            localgit_integrity,
            localgit_ai_checkpoint,
            localgit_ai_run,
            localgit_ai_runs,
            localgit_ai_report,
            localgit_ai_associate,
            localgit_ai_record_changes,
            localgit_ai_commit,
            localgit_ai_undo,
            recovery_report,
            recovery_health,
            recovery_dismiss,
            get_default_workspace,
            list_workspace_files,
            read_file_content,
            is_read_only,
            read_image_file,
            create_file,
            create_file_with_content,
            create_directory,
            rename_path,
            delete_path,
            duplicate_path,
            copy_path,
            reveal_in_explorer,
            open_folder_dialog,
            open_workspace,
            pick_folder_dialog,
            open_file_dialog,
            restore_external_files,
            save_file_dialog,
            search_project,
            search_captures,
            cancel_search,
            read_notices,
            write_file_guarded,
            git_open_repo,
            git_init_repo,
            git_clone_repo,
            git_close_repo,
            git_exec,
            git_cancel_repo,
            git_stale_lock,
            git_remove_stale_lock,
            git_probe_worktree,
            open_external_url,
            open_terminal_link,
            available_checkers,
            workspace_trust,
            set_workspace_trust,
            window_focus::window_focused,
            trusted_folders,
            forget_trusted_folder,
            read_session,
            backup_write,
            backup_list,
            backup_clear,
            discard_copy_save,
            discard_copy_restore,
            discard_copy_clear,
            save_workspace_session,
            forget_workspace,
            run_checker,
            cancel_checker,
            run_test,
            cancel_test,
            list_listening_ports,
            stop_listening_process,
            stop_listening_process_tree,
            git_repo_state,
            git_watch_repo,
            git_unwatch_repo,
            terminal_shells,
            terminal_open,
            terminal_write,
            terminal_resize,
            terminal_close,
            terminal_kill,
            terminal_close_all,
            terminal_subscribe,
            terminal_unsubscribe,
            terminal_ack,
            lsp_servers,
            lsp_start,
            lsp_choose_program,
            lsp_send,
            lsp_stop,
            lsp_stop_all,
            dap_start,
            dap_send,
            dap_stop,
            dap_stop_all,
            dap_available_adapters,
            extensions_list,
            extensions_restore_set_aside,
            extensions_dismiss_set_aside,
            extensions_start_over,
            extensions_set_enabled,
            extension_state::extension_state_read,
            extension_state::extension_state_update,
            extension_state::extension_state_remove_all,
            extensions_profiles,
            extensions_diagnostics,
            extensions_diagnostics_report,
            extensions_diagnostics_clear,
            extensions_diagnostics_note,
            extensions_safe_mode,
            extensions_profile_create,
            extensions_profile_rename,
            extensions_profile_delete,
            extensions_profile_select,
            extensions_profile_setting,
            extensions_profile_settings,
            extensions_set_grants,
            extensions_read_resource,
            extension_webviews::extensions_webview_open,
            extension_webviews::extensions_webview_update,
            extension_webviews::extensions_webview_close,
            ext_host_start,
            ext_host_send,
            ext_host_stop,
            ext_host_stop_all,
            marketplace::marketplace_default_registry,
            marketplace::marketplace_get_text,
            marketplace::marketplace_index,
            marketplace::marketplace_reset_registry_state,
            marketplace::marketplace_get_icon,
            marketplace::extensions_stage,
            marketplace::extensions_commit,
            marketplace::extensions_finish,
            marketplace::extensions_discard,
            marketplace::extensions_uninstall,
            openvsx::marketplace_openvsx,
            openvsx::marketplace_openvsx_icon,
        ])
        .build(tauri::generate_context!())
        .map(|app| {
            // Shells are children of this process, not of the window, so they have to be
            // ended explicitly or they outlive the application.
            app.run(|handle, event| {
                if matches!(
                    event,
                    tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit
                ) {
                    // Each step on a worker with its share of a deadline (WS-11.3): one child
                    // that will not die used to hold the whole exit, leaving a window that does
                    // not close. What each step is, and in what order, is `EXIT_STEPS`.
                    if let Some(message) = stop_steps(handle, EXIT_STEPS, EXIT_BUDGET).describe() {
                        eprintln!("Exiting, {message}");
                    }
                    // Not a child process and not on the budget: leftover temporary files of
                    // this process's own records. The records themselves are gone unless an
                    // operation is still running, which the next start then settles.
                    if let Some(Ok(log)) = handle.state::<Watch>().intents.get() {
                        log.sweep();
                    }
                }
            })
        })
    {
        eprintln!("Failed to run Yavin: {error}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_scratch::Scratch;
    use std::time::{Duration, Instant};

    fn temp_folder(name: &str) -> Scratch {
        let dir = env::temp_dir().join(format!("yavin-open-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        Scratch::new(dir)
    }

    /// What the UI is told the workspace root is, for a folder chosen spelled as `spelling`,
    /// checked against the root node the explorer then lists for it -- the two have to be one
    /// string, or the recent list, the session and the explorer each hold a different one.
    fn opened_as(spelling: &str) -> String {
        let (manager, root) = workspace_for(Path::new(spelling)).unwrap();
        let tree = manager.list_directory(&root, 1).unwrap();
        assert_eq!(root, tree.path, "the root returned for {spelling}");
        root
    }

    #[test]
    fn every_spelling_of_a_chosen_folder_opens_as_the_explorers_root() {
        let dir = temp_folder("Spelled");
        let canonical = opened_as(&dir.to_string_lossy());
        let spellings = if cfg!(windows) {
            let plain = dir.to_string_lossy().to_string();
            vec![
                format!(r"{plain}\"),
                plain.replace('\\', "/"),
                plain.to_uppercase(),
                plain.to_lowercase(),
                format!(r"\\?\{plain}"),
                format!(r"{plain}\src\.."),
            ]
        } else {
            let plain = dir.to_string_lossy().to_string();
            vec![format!("{plain}/"), format!("{plain}/src/..")]
        };
        for spelling in spellings {
            assert_eq!(opened_as(&spelling), canonical, "{spelling}");
        }
        // The one spelling is the cleaned form the rest of the UI compares against: no
        // extended-length prefix, `/` separators.
        assert!(!canonical.starts_with("//?/") && !canonical.contains('\\'));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// How the window spells a path: what every file command receives.
    fn spelled(path: &Path) -> String {
        file_tree::clean_path_str(path)
    }

    /// WS-11.3: a stop step that never returns costs its share of the budget and nothing more.
    ///
    /// Before this, the exit sequence and the folder switch both ran their stop work inline with
    /// no deadline of any kind, so one child that would not die held the whole application: at
    /// exit a window that does not close, on a switch a folder that does not open.
    #[test]
    fn a_stop_step_that_hangs_costs_its_share_and_is_named_in_the_report() {
        let budget = Duration::from_millis(600);
        let ran = Arc::new(Mutex::new(Vec::new()));
        let note = |ran: &Arc<Mutex<Vec<&'static str>>>, what: &'static str| {
            let ran = Arc::clone(ran);
            move || ran.lock().unwrap_or_else(|e| e.into_inner()).push(what)
        };

        let mut steps: Vec<(&'static str, BoundedStep)> = vec![
            ("first", Box::new(note(&ran, "first"))),
            // Never returns. The real ones that could do this are a child that ignores its kill
            // and a lock nobody releases.
            (
                "stuck",
                Box::new(|| std::thread::sleep(Duration::from_secs(300))),
            ),
            ("third", Box::new(note(&ran, "third"))),
        ];
        // Run on a worker and waited for with the test's own deadline. Without that, a
        // regression that removed the budget would make this test *hang* rather than fail, and
        // a hung run reports nothing useful -- it just stops, somewhere, after a timeout
        // somebody else set.
        let started = Instant::now();
        let (answer, from_worker) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = answer.send(run_bounded(&mut steps, budget));
        });
        let report = from_worker
            .recv_timeout(budget * 8)
            .expect("run_bounded answered; if it did not, the per-step deadline is gone");
        let took = started.elapsed();

        assert_eq!(
            report,
            StopReport {
                unfinished: vec!["stuck"]
            },
            "the one that did not finish, named"
        );
        // The steps after it still ran: the budget is divided per step, so one hung step cannot
        // starve the rest. That is the whole reason it is divided rather than shared.
        assert_eq!(
            *ran.lock().unwrap(),
            ["first", "third"],
            "and the rest were still asked"
        );
        // Bounded by roughly one share, not by the hung step's three hundred seconds. Loose at
        // the top because this is a thread handoff on a machine running other tests; what is
        // being pinned is that it returns at all, and in that order of time.
        assert!(
            took >= budget / 3,
            "returned in {took:?}, before the stuck step's share was even spent"
        );
        assert!(took < budget * 4, "waited {took:?}, far past the budget");
    }

    /// WS-11.3: and nothing hung means nothing reported.
    #[test]
    fn a_shutdown_where_every_step_finishes_reports_nothing() {
        let mut steps: Vec<(&'static str, BoundedStep)> =
            vec![("a", Box::new(|| {})), ("b", Box::new(|| {}))];
        let report = run_bounded(&mut steps, Duration::from_secs(5));
        assert_eq!(report, StopReport::default());
        assert_eq!(report.describe(), None, "and says nothing");

        let mut none: Vec<(&'static str, BoundedStep)> = Vec::new();
        assert_eq!(
            run_bounded(&mut none, Duration::from_secs(5)),
            StopReport::default()
        );
    }

    /// WS-11.3: the exit order is pinned, because a refactor that reordered it would be
    /// invisible until something was orphaned.
    ///
    /// Also that a folder switch is *not* a shutdown: terminals survive it by design
    /// (TERMINAL-03), and ending language servers, checkers or test runs on a switch would stop
    /// work the user never asked to stop. The two lists are deliberately different, and this is
    /// where that is written down.
    #[test]
    fn the_exit_steps_keep_their_order_and_a_folder_switch_is_not_a_shutdown() {
        let order: Vec<&str> = EXIT_STEPS.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            order,
            [
                "terminals",
                "language servers",
                "debug adapters",
                "extension hosts",
                "contained servers",
                "checkers",
                "test runs",
            ]
        );

        let leaving: Vec<&str> = LEAVING_STEPS.iter().map(|(name, _)| *name).collect();
        assert_eq!(leaving, ["debug adapters"]);
        for survives in ["terminals", "language servers", "checkers", "test runs"] {
            assert!(
                !leaving.contains(&survives),
                "{survives} must not be ended by a folder switch"
            );
        }
        // Every step a switch does take is one the exit also takes: a switch can only ever be a
        // subset, or leaving a folder would end something closing the app does not.
        for step in &leaving {
            assert!(order.contains(step), "{step} is not an exit step");
        }
    }

    /// WS-11.3: the report says which steps, or nothing at all.
    #[test]
    fn the_report_names_what_is_still_going() {
        assert_eq!(StopReport::default().describe(), None);
        assert_eq!(
            StopReport {
                unfinished: vec!["checkers"]
            }
            .describe()
            .as_deref(),
            Some("still shutting down: checkers")
        );
        assert_eq!(
            StopReport {
                unfinished: vec!["checkers", "test runs"]
            }
            .describe()
            .as_deref(),
            Some("still shutting down: checkers, test runs")
        );
    }

    /// ED-2.1: a file outside the folder, recorded by the session, is readable again after a
    /// restart -- and only readable.
    ///
    /// Before this, the grant died with the process, so restoring a session that had such a tab
    /// called `documents.open` on a path nothing permitted: the open failed and the tab was
    /// dropped without a word. The file was in the session, and neither the tab nor any
    /// explanation came back.
    #[test]
    fn a_file_the_session_recorded_outside_the_folder_is_readable_again_and_not_writable() {
        let outside = temp_folder("ed21-restored");
        let recorded = outside.join("notes.txt");
        std::fs::write(&recorded, "kept\n").unwrap();
        let neighbour = outside.join("private.txt");
        std::fs::write(&neighbour, "not in the session\n").unwrap();

        let nothing_open = Workspace(Mutex::new(None));
        let external = ExternalFiles::default();
        // A fresh process: the session's path is permitted by nothing yet.
        assert!(
            external.readable(&spelled(&recorded)).unwrap().is_none(),
            "nothing is readable before the session is restored"
        );

        external.note_restored(&spelled(&recorded)).unwrap();

        // Readable: the tab gets its contents.
        assert_eq!(
            with_readable_file(&nothing_open, &external, &spelled(&recorded), |manager| {
                manager.read_file(spelled(&recorded))
            })
            .unwrap(),
            "kept\n"
        );
        // And not writable -- the write path still refuses it, and says why rather than
        // reporting a path it has never heard of.
        let refused = with_file(&nothing_open, &external, &spelled(&recorded), |manager| {
            manager.read_file(spelled(&recorded))
        })
        .unwrap_err();
        assert!(
            refused.contains("outside the folder you opened") && refused.contains("Save As"),
            "{refused}"
        );

        // One path, not its folder: the neighbour the session never named stays unreachable.
        assert!(
            external.readable(&spelled(&neighbour)).unwrap().is_none(),
            "a restored path is one file, not the folder it sits in"
        );
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// ED-2.1: and the set it goes into is bounded, so a session file edited to name a great
    /// many paths cannot grow it without limit.
    #[test]
    fn restoring_more_paths_than_the_limit_is_refused_rather_than_unbounded() {
        let external = ExternalFiles::default();
        for n in 0..REPORTED_LIMIT {
            external
                .note_restored(&format!("C:/outside/f{n}.txt"))
                .unwrap();
        }
        let refused = external
            .note_restored("C:/outside/one-too-many.txt")
            .unwrap_err();
        assert!(refused.contains("Too many files"), "{refused}");
    }

    /// ED-2: a file the user picked in a native dialog can be read and written wherever it
    /// is -- including with no folder open at all, which used to leave an untitled document
    /// no way to reach the disk but to be thrown away.
    #[test]
    fn a_file_the_user_picked_is_reachable_with_no_workspace_open() {
        let outside = temp_folder("ed2-outside");
        let chosen = outside.join("notes.txt");
        std::fs::write(&chosen, "picked\n").unwrap();
        let neighbour = outside.join("private.txt");
        std::fs::write(&neighbour, "not picked\n").unwrap();

        let nothing_open = Workspace(Mutex::new(None));
        let external = ExternalFiles::default();
        // Before anything is chosen, no path is reachable: that is the old refusal, and it
        // still stands for everything the window merely names.
        assert!(external.manager(&spelled(&chosen)).unwrap().is_none());
        assert_eq!(
            with_file(&nothing_open, &external, &spelled(&chosen), |manager| {
                manager.read_file(spelled(&chosen))
            })
            .unwrap_err(),
            "Open a workspace first"
        );

        // What the dialog returned.
        let granted = chosen_file(&nothing_open, &external, &chosen).unwrap();
        assert_eq!(
            with_file(&nothing_open, &external, &granted, |manager| {
                manager.read_file(&granted)
            })
            .unwrap(),
            "picked\n"
        );

        // The file next to it was not chosen, so naming it still gets nowhere -- a grant is
        // for one file, not for the folder it happens to sit in.
        assert!(external.manager(&spelled(&neighbour)).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// ED-2: Save As names a file that is not there yet, so a grant cannot require it to
    /// exist -- and the window may spell the granted path either way.
    #[test]
    fn a_file_chosen_in_save_as_is_granted_before_it_exists() {
        let outside = temp_folder("ed2-save-as");
        let target = outside.join("untitled.txt");
        let nothing_open = Workspace(Mutex::new(None));
        let external = ExternalFiles::default();

        let granted = chosen_file(&nothing_open, &external, &target).unwrap();
        with_file(&nothing_open, &external, &granted, |manager| {
            manager.create_file_with(&granted, "rescued\n")
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "rescued\n");

        // The same file by another spelling is the same grant, not a second one.
        assert!(external
            .manager(&granted.replace('/', "\\"))
            .unwrap()
            .is_some());
        if cfg!(windows) {
            assert!(external.manager(&granted.to_uppercase()).unwrap().is_some());
        }
        // A folder that is not there cannot be saved into, and nothing is granted for it.
        assert!(chosen_file(
            &nothing_open,
            &external,
            &outside.join("no-such-folder").join("a.txt")
        )
        .is_err());
        let _ = std::fs::remove_dir_all(&outside);
    }

    /// ED-2: a file inside the workspace is validated against the root exactly as before and
    /// is granted nothing -- the grant table stays empty in ordinary use.
    #[test]
    fn a_file_chosen_inside_the_workspace_is_not_granted() {
        let root = temp_folder("ed2-inside");
        let inside = root.join("src").join("a.txt");
        std::fs::write(&inside, "inside\n").unwrap();
        let state = Workspace(Mutex::new(Some(WorkspaceManager::new(&root).unwrap())));
        let external = ExternalFiles::default();

        let path = chosen_file(&state, &external, &inside).unwrap();
        assert!(
            external.granted.lock().unwrap().is_empty(),
            "a file in the workspace needs no grant"
        );
        assert_eq!(
            with_file(&state, &external, &path, |manager| manager.read_file(&path)).unwrap(),
            "inside\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// ED-2: a file a language server named can be opened, read-only, without the user having
    /// picked it in a dialog -- which is what Go to Definition into a dependency needs.
    #[test]
    fn a_file_a_server_named_can_be_read_but_not_written() {
        let outside = temp_folder("ed2-reported");
        let target = outside.join("lib.rs");
        std::fs::write(&target, "pub fn f() {}\n").unwrap();
        let neighbour = outside.join("secrets.rs");
        std::fs::write(&neighbour, "const KEY: &str = \"\";\n").unwrap();
        let root = temp_folder("ed2-reported-root");
        let state = Workspace(Mutex::new(Some(WorkspaceManager::new(&root).unwrap())));
        let external = ExternalFiles::default();
        let path = spelled(&target);

        // Until a server names it, it is outside the workspace and that is the end of it.
        assert!(
            with_readable_file(&state, &external, &path, |manager| manager.read_file(&path))
                .is_err()
        );

        // The server's answer to a definition request, as it arrives.
        let uri = format!("file:///{}", path.trim_start_matches('/'));
        external.note_reported(&format!(
            "{{\"id\":3,\"result\":[{{\"uri\":\"{uri}\",\"range\":{{}}}}]}}"
        ));
        assert_eq!(
            with_readable_file(&state, &external, &path, |manager| manager.read_file(&path))
                .unwrap(),
            "pub fn f() {}\n"
        );
        // Read-only, whatever the file system says: nothing here stands for the user's
        // permission to change the file, and Save As is how that is given.
        assert!(external.reported_only(&path).unwrap());
        // A write is refused, because the write path knows only about dialog grants.
        assert!(external.manager(&path).unwrap().is_none());
        let refused = with_file(&state, &external, &path, |manager| {
            manager.create_file_with(&path, "edited")
        })
        .unwrap_err();
        assert!(refused.contains("Use Save As"), "{refused}");

        // The file beside it was never named: a report is for one file, like a grant.
        let other = spelled(&neighbour);
        assert!(
            with_readable_file(&state, &external, &other, |manager| manager
                .read_file(&other))
            .is_err()
        );

        // Picking it in a dialog afterwards is what makes it writable, and then it is no
        // longer reported-only.
        let granted = chosen_file(&state, &external, &target).unwrap();
        assert!(!external.reported_only(&granted).unwrap());
        assert!(external.manager(&granted).unwrap().is_some());
        let _ = std::fs::remove_dir_all(&outside);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// ED-2: what a `file://` URI in a server's message means, including the spellings that
    /// are easy to get wrong.
    #[test]
    fn file_uris_in_a_message_are_read_as_paths() {
        let found: Vec<String> = file_uris_in(
            r#"{"a":"file:///C:/work/a.rs","b":"file:///home/me/b%20c.rs",
                "c":"file://server/share/d.rs","d":"https://example.com/e.rs",
                "e":"file:///C:/work/f.rs?v=1","f":"file://"}"#,
        )
        .collect();
        assert_eq!(
            found,
            vec![
                "C:/work/a.rs".to_string(),
                "/home/me/b c.rs".to_string(),
                "//server/share/d.rs".to_string(),
                "C:/work/f.rs".to_string(),
            ],
            "a web address is not a file, an empty URI is no path, and %20 is a space"
        );
        // A malformed escape is not guessed at.
        assert_eq!(path_of_file_uri("file:///C:/work/%2.rs"), None);
        // One message cannot fill the table, however many paths it names.
        let external = ExternalFiles::default();
        let many: String = (0..REPORTED_PER_MESSAGE + 50)
            .map(|n| format!("\"file:///C:/w/{n}.rs\","))
            .collect();
        external.note_reported(&many);
        assert_eq!(
            external.reported.lock().unwrap().len(),
            REPORTED_PER_MESSAGE
        );
    }

    /// REL-3: every crate that ships denies `unwrap_used` and `expect_used` at its root.
    ///
    /// This test exists because of a mutation that survived without it. Taking the `#![deny]`
    /// out of a crate root produces **no** clippy error: both lints are `allow` by default, so
    /// with the deny gone clippy does not run them, the `#[expect(clippy::expect_used, ..)]`
    /// attributes left at the justified sites are never evaluated, and nothing reports an
    /// unfulfilled expectation. The whole policy switches off in silence, and every build stays
    /// green.
    ///
    /// `include_str!` rather than reading a path at run time: the content is embedded when this
    /// test is compiled, so there is no working directory to get wrong and no file to go missing.
    #[test]
    fn every_crate_that_ships_denies_the_panicking_shortcuts() {
        let roots = [
            ("yavin-ide", include_str!("lib.rs")),
            (
                "ide-localgit",
                include_str!("../crates/ide-localgit/src/lib.rs"),
            ),
            (
                "ide-workspace",
                include_str!("../crates/ide-workspace/src/lib.rs"),
            ),
            (
                "ide-terminal-protocol",
                include_str!("../crates/ide-terminal-protocol/src/lib.rs"),
            ),
            (
                "ide-plugin-host",
                include_str!("../crates/ide-plugin-host/src/lib.rs"),
            ),
            ("yavin-ide (build script)", include_str!("../build.rs")),
            (
                "ide-plugin-host (binary)",
                include_str!("../crates/ide-plugin-host/src/main.rs"),
            ),
        ];
        // Split so that the needle is not a contiguous literal in this file. It is the same
        // string once `concat!` joins it, but `lib.rs` is one of the files being searched, and
        // with the needle spelled out in one piece the assertion found *itself* -- this crate
        // passed with its own `#![deny]` deleted. Found by the mutation, not by review.
        let needed = concat!("#![", "deny(clippy::unwrap_used, clippy::expect_used)]");
        for (crate_name, source) in roots {
            assert!(
                source.contains(needed),
                "{crate_name} no longer denies unwrap_used and expect_used at its root. \
                 Removing it fails nothing: the lints are allow-by-default, so clippy stops \
                 running them and the `#[expect]` attributes at the justified sites stop being \
                 checked too. Put it back, or argue for the change here as well."
            );
        }
    }

    /// WS-4: recovery runs on a thread of its own now, so an operation can arrive while it is
    /// still going. It has to wait for it -- recovery is undoing interrupted work, and letting
    /// the operation through beside it would race exactly the files it is putting back.
    #[test]
    fn an_operation_waits_for_recovery_instead_of_racing_it() {
        let root = temp_folder("recovery-waits");
        let watch = Arc::new(Watch::default());

        // Nothing has set the log yet, which is what the window sees during recovery. A bound is
        // passed so the test does not sit out the real twenty seconds; what it pins is that the
        // wait happens at all, and the bound is the same code path either way.
        let began = std::time::Instant::now();
        assert!(
            intents_within(&watch, std::time::Duration::from_millis(120)).is_none(),
            "an operation cannot be given a log that recovery has not produced"
        );
        assert!(
            began.elapsed() >= std::time::Duration::from_millis(100),
            "it waited rather than refusing at once: {:?}",
            began.elapsed()
        );

        // And once recovery finishes -- on its thread, as it now does -- the operation that was
        // waiting gets the log rather than the refusal.
        let setter = Arc::clone(&watch);
        let opened = IntentLog::open(&root).unwrap();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(60));
            let _ = setter.intents.set(Ok(opened));
        });
        let waited = std::time::Instant::now();
        assert!(
            intents_within(&watch, std::time::Duration::from_secs(10)).is_some(),
            "the log recovery produced is what the waiting operation records through"
        );
        assert!(
            waited.elapsed() >= std::time::Duration::from_millis(40),
            "and it was still waiting when recovery set it: {:?}",
            waited.elapsed()
        );
        thread.join().unwrap();

        // Thereafter it costs nothing: every operation for the rest of the session takes the
        // first branch and never sleeps.
        let settled = std::time::Instant::now();
        assert!(intents_within(&watch, std::time::Duration::from_secs(10)).is_some());
        assert!(
            settled.elapsed() < std::time::Duration::from_millis(20),
            "a set log is returned without a poll: {:?}",
            settled.elapsed()
        );
    }

    /// The two tests above exercise the helper; this one pins the call site, which is what
    /// actually matters. `record_intent` reached for `intents.get()` before this change and
    /// refused outright when it was unset -- so with recovery moved to a thread, the user's first
    /// save after launch would have failed rather than waited.
    #[test]
    fn the_first_save_after_launch_waits_for_recovery_rather_than_failing() {
        let root = temp_folder("recovery-first-save");
        let watch = Arc::new(Watch::default());

        let setter = Arc::clone(&watch);
        let opened = IntentLog::open(&root).unwrap();
        let recovery = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(80));
            let _ = setter.intents.set(Ok(opened));
        });

        // Recovery is still running at this point, exactly as it is for a save made in the first
        // moments after launch.
        assert!(watch.intents.get().is_none());
        let recorded = record_intent(&watch, 1, OperationKind::Save, Vec::new());
        recovery.join().unwrap();

        match recorded {
            Ok(Some(intent)) => intent.close(),
            Ok(None) => panic!("the log opened, so the operation is recorded, not waved through"),
            Err(error) => panic!("the save should have waited for recovery, not failed: {error}"),
        }
    }

    /// The bound exists so that a recovery which panicked before setting the log cannot park
    /// every operation for the rest of the session. Past it the caller gets the refusal that was
    /// already the answer for an operation arriving before recovery had set up at all.
    #[test]
    fn a_recovery_that_never_finishes_does_not_hold_operations_for_ever() {
        let watch = Watch::default();
        let began = std::time::Instant::now();
        assert!(intents_within(&watch, std::time::Duration::from_millis(80)).is_none());
        assert!(
            began.elapsed() < std::time::Duration::from_secs(5),
            "the wait is bounded, not indefinite: {:?}",
            began.elapsed()
        );
        // Which is the refusal `record_intent` turns into "try again in a moment" -- an operation
        // is never let through unrecorded on this path, because recovery may still be running.
        assert!(watch.intents.get().is_none());
    }

    fn records_in(root: &Path) -> usize {
        std::fs::read_dir(root.join("instances"))
            .map(|instances| {
                instances
                    .flatten()
                    .flat_map(|i| std::fs::read_dir(i.path()).into_iter().flatten().flatten())
                    .filter(|f| f.file_name().to_string_lossy().starts_with("op-"))
                    .count()
            })
            .unwrap_or(0)
    }

    /// The whole path, through `expecting` as the save command drives it: the intent is
    /// recorded, the temporary file is written, and then the process dies. The next start
    /// finds the target untouched and the temporary file complete, and finishes the save.
    #[test]
    fn a_save_interrupted_by_a_crash_is_finished_at_the_next_start() {
        use ide_workspace::recovery::Outcome;
        let root = temp_folder("recovery-root");
        let dir = temp_folder("recovery-files");
        let target = dir.join("a.ts");
        std::fs::write(&target, "before").unwrap();
        let temporary = file_tree::temp_path_for(&target, 7);

        let watch = Watch::default();
        watch
            .intents
            .set(Ok(IntentLog::open(&root).unwrap()))
            .unwrap();
        let plan = vec![
            Planned::new(
                temporary.clone(),
                Expectation::transient(b"after"),
                DiskState::file(b"after"),
            )
            .pre(DiskState::Absent)
            .role(Role::Temporary),
            Planned::new(
                target.clone(),
                Expectation::content(b"after"),
                DiskState::file(b"after"),
            )
            .pre(DiskState::file(b"before")),
        ];
        let died = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            expecting(
                &watch,
                OperationKind::Save,
                plan,
                || -> Result<(), String> {
                    std::fs::write(&temporary, "after").unwrap();
                    panic!("the process dies between writing the temporary file and renaming it");
                },
            )
        }));
        assert!(died.is_err());
        assert_eq!(records_in(&root), 1, "the intent outlives the crash");
        drop(watch); // The process is gone: its instance lock goes with it.

        let report = recovery::recover(&root, "the-next-start");
        assert_eq!(report.actions.len(), 1, "{report:?}");
        assert_eq!(report.actions[0].outcome, Outcome::RolledForward);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "after");
        assert!(!temporary.exists());
        assert_eq!(records_in(&root), 0);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn recording_watch(root: &Path) -> Watch {
        let watch = Watch::default();
        watch
            .intents
            .set(Ok(IntentLog::open(root).unwrap()))
            .unwrap();
        watch
    }

    /// Save As and a deleted document's save: the file is created holding the text, as one
    /// recorded operation whose id is returned -- and something already there is never
    /// replaced, the operation ending without leaving a record behind.
    #[test]
    fn a_file_created_with_content_is_one_operation_and_never_replaces_anything() {
        let root = temp_folder("create-content-root");
        let dir = temp_folder("create-content-files");
        let manager = WorkspaceManager::new(&dir).unwrap();
        let watch = recording_watch(&root);
        let target = file_tree::clean_path_str(dir.join("new").join("a.ts"));

        let first = create_with_content(&manager, &watch, &target, "one\r\ntwo").unwrap();
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"one\r\ntwo",
            "bytes exactly"
        );
        assert_eq!(records_in(&root), 0, "the intent is closed");

        let again = create_with_content(&manager, &watch, &target, "other");
        assert!(again.unwrap_err().contains("already exists"));
        assert_eq!(std::fs::read(&target).unwrap(), b"one\r\ntwo", "untouched");
        assert_eq!(records_in(&root), 0);

        let other = file_tree::clean_path_str(dir.join("b.ts"));
        let second = create_with_content(&manager, &watch, &other, "").unwrap();
        assert!(second > first, "each operation has its own id");
        drop(watch);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// WS-3: crash recovery is a safety net, not a precondition. An operation whose intent
    /// cannot be recorded happens anyway -- refusing it meant a full disk, or a recovery
    /// folder that could not be opened, refused every save, rename and delete instead.
    #[test]
    fn an_operation_whose_intent_cannot_be_recorded_still_happens() {
        let dir = temp_folder("unrecorded");
        let target = dir.join("new.ts");
        let watch = Watch::default();
        watch
            .intents
            .set(Err("the recovery folder cannot be created".into()))
            .unwrap();
        let mut ran = false;
        let plan = vec![Planned::new(
            target.clone(),
            Expectation::content(b""),
            DiskState::file(b""),
        )];
        let result = expecting(&watch, OperationKind::CreateFile, plan, || {
            ran = true;
            std::fs::write(&target, "").map_err(|e| e.to_string())
        });
        assert!(result.is_ok(), "{result:?}");
        assert!(ran, "the operation the user asked for ran");
        assert!(target.exists());
        // And the reason is kept, for `recovery_health` to tell the window.
        assert_eq!(
            watch.degraded.lock().unwrap().as_deref(),
            Some("the recovery folder cannot be created")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_operation_that_ends_either_way_leaves_no_record() {
        let root = temp_folder("closed-root");
        let dir = temp_folder("closed-files");
        let watch = Watch::default();
        watch
            .intents
            .set(Ok(IntentLog::open(&root).unwrap()))
            .unwrap();
        let target = dir.join("made");
        let plan = || {
            vec![Planned::new(
                target.clone(),
                Expectation::Directory,
                DiskState::Directory,
            )]
        };
        expecting(&watch, OperationKind::CreateDirectory, plan(), || {
            std::fs::create_dir(&target).map_err(|e| e.to_string())
        })
        .unwrap();
        assert_eq!(records_in(&root), 0);
        // A failure the live process reports is not a crash: nothing is left for recovery.
        let failed: Result<(), String> =
            expecting(&watch, OperationKind::CreateDirectory, plan(), || {
                Err("already exists".into())
            });
        assert!(failed.is_err());
        assert_eq!(records_in(&root), 0);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
