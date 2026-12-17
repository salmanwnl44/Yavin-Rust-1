//! Extension host processes (IDE-08), as the renderer may ask for them.
//!
//! One `yavin-extension-host` process per workspace host generation, started on the same
//! process host as language servers and debug adapters (`ServerProcess`: Content-Length
//! framing, the Job Object, the exit report) -- not a second process system. Starting one
//! needs the folder to be trusted: extensions run their authors' code. The renderer speaks the
//! extension protocol to it through `ext_host_send`; this layer adds what follows, and checks it:
//!
//! - a `load` names only an extension id; the code is read here, from the folder the inventory
//!   chose for that id (`ExtensionService::host_copy`, the copy the renderer was listed;
//!   `read_main`: contained, bounded) -- the renderer never supplies code or a folder, so it
//!   cannot make the host run something that is not the installed extension (EXT-02). A
//!   disabled extension, or any in an untrusted folder, is not loaded (EXT-07);
//! - every message is bounded (1 MiB);
//! - **the permission boundary (EXT-07).** Every request an extension makes passes here before
//!   the window sees it. The host stamps each with the extension's real id (the script cannot
//!   choose it); this layer checks it against what that extension's loaded code is
//!   (`HostCopy`, recorded once the host has loaded it) and the native authority
//!   (`HostAuthority`: trust, enabled, still the installed copy -- for every request -- and for
//!   a capability, granted for that very copy: `extension_permissions::need_of_request`). A
//!   refused request never reaches the window: the extension is answered `PermissionDenied` (or
//!   why) here, and the window is told that it was refused (`ext-host-denied`). Events the
//!   window sends an extension pass the same check (`documents.*` needs `documents.read`), and
//!   so does every call into an extension's code (`activate`, `command.run`, ...): none for a
//!   disabled extension or an untrusted folder, except its `deactivate`. The window's answer
//!   to an extension's request is checked again when it comes back (EXT-16): it is delivered
//!   only for a request this session passed to the window and is still waiting on, and only if
//!   what that request needed is still allowed -- else the extension is answered why, with
//!   nothing of what the window found;
//! - **one host at a time (EXT-08).** A session is a host's identity (never reused; its own
//!   pipes). Starting one retires every other -- marked (nothing it says is passed on, nothing is
//!   sent to it), then ended. Every message must carry its session's `init` identity, and what
//!   only an extension's code says must come from an extension the session holds.
//!
//! - **an OS sandbox and resource limits (EXT-10).** The host runs in a Windows AppContainer
//!   with no capabilities, in a job of its own (`ide_workspace::sandbox`): no file but its
//!   program and the system's, no network, no process, memory and CPU capped -- set before it
//!   runs, or it does not start (`SandboxUnavailable`). Its limits are `HostResources`: the
//!   user's settings, bounded here; the window's `init` may ask for less, never more. What it
//!   sends is bounded here too: requests waiting for the window (`MAX_PENDING`), messages per
//!   second (`Budget`), and hosts that keep crashing are not started again at once.
//!
//! - **owned by a window (EXT-11).** Every host belongs to the window that started it: its
//!   native label (from the IPC call, never the renderer's word) and that window's page
//!   generation (`HostOwner`). Only its owner can speak to it or stop it (`NotOwner`), its
//!   events go to that window alone (`emit_to`), and starting one retires only its owner's
//!   others. A page load or a closed window ends that window's hosts; a host is bound to the
//!   workspace it started in, and its authority refuses once that is no longer the workspace.
//!
//! The work is done by `ExtHostSessions` (no Tauri in it, so the real host is tested through
//! the same code the application runs); the commands add trust, the inventory's choices and
//! the window's events (`AppAuthority`). Errors are `Code: message`, mapped by the renderer to
//! `ExtensionError`.
//!
//! **Where the host is.** Packaged as a bundle resource, like the search tool:
//! `<resources>/resources/extension-host/yavin-extension-host(.exe)`, put there by
//! `scripts/build-extension-host.mjs`, which the Tauri build runs first. A development build
//! also looks beside its own executable (the Cargo target folder) and in the source tree's
//! resource folder, and `YAVIN_EXTENSION_HOST` overrides both. A release build looks only in
//! its own resources: no environment variable or setting chooses the executable it runs, and the
//! host is started with no arguments (EXT-06).

use crate::extension_diagnostics::{code_of, Event};
use crate::extension_permissions::{need_of_event, need_of_request, Denial, Need};
use crate::extension_service::{ExtensionService, HostCopy};
use crate::extensions::{read_main, read_modules, read_vscode_main};
use crate::trust::{require_trust, Trust};
use crate::Workspace;
use ide_workspace::lsp_process::{ServerEvents, ServerProcess};
use ide_workspace::sandbox::{cpu_rate_for, SandboxPolicy};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager, State};

/// The largest message either way (the host enforces the same).
const MAX_MESSAGE: usize = 1024 * 1024;

/// The host's file name.
pub const HOST_NAME: &str = if cfg!(windows) {
    "yavin-extension-host.exe"
} else {
    "yavin-extension-host"
};
/// The host's folder among Yavin's bundle resources (`bundle.resources` in tauri.conf.json).
pub const HOST_RESOURCE: &str = "resources/extension-host";

/// Where to look for the host, in order. Packaged (a release build): its resource folder only --
/// `explicit` (`YAVIN_EXTENSION_HOST`) is ignored, so nothing outside the installation picks
/// the program it starts. In a development build: `explicit` alone if set; else the Cargo target
/// folder beside Yavin's executable (freshest), then the source tree's resource folder.
pub fn host_candidates(
    explicit: Option<PathBuf>,
    development: bool,
    executable: Option<&Path>,
    resources: Option<&Path>,
    source_tree: &Path,
) -> Vec<PathBuf> {
    if let Some(path) = explicit.filter(|_| development) {
        return vec![path];
    }
    let mut candidates = Vec::new();
    if development {
        if let Some(folder) = executable.and_then(Path::parent) {
            candidates.push(folder.join(HOST_NAME));
        }
        candidates.push(source_tree.join(HOST_RESOURCE).join(HOST_NAME));
    } else if let Some(resources) = resources {
        candidates.push(resources.join(HOST_RESOURCE).join(HOST_NAME));
    }
    candidates
}

/// The first candidate that is a file, or `HostUnavailable` naming where it looked.
pub fn find_host(candidates: &[PathBuf]) -> Result<PathBuf, String> {
    candidates
        .iter()
        .find(|path| path.is_file())
        .cloned()
        .ok_or_else(|| {
            let looked = candidates
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join("; ");
            format!(
                "HostUnavailable: The extension host ({HOST_NAME}) is missing (looked in: {looked}). Reinstall Yavin; in development, run `node scripts/build-extension-host.mjs`."
            )
        })
}

fn host_program(app: &AppHandle) -> Result<PathBuf, String> {
    let executable = std::env::current_exe().ok();
    let resources = app.path().resource_dir().ok();
    find_host(&host_candidates(
        std::env::var_os("YAVIN_EXTENSION_HOST").map(PathBuf::from),
        cfg!(debug_assertions),
        executable.as_deref(),
        resources.as_deref(),
        Path::new(env!("CARGO_MANIFEST_DIR")),
    ))
}

/// The extension host's resources (EXT-10), in one place: what the user's settings ask for,
/// each bounded (`bounded`). Enforced at three levels -- the job (Windows: the whole process's
/// memory and CPU, hard), the host's QuickJS runtimes (each extension's memory, each entry's
/// time: interrupted), and this layer (requests, messages, restarts).
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct HostResources {
    /// The whole host process's committed memory, MiB (its job).
    pub memory_mb: u64,
    /// Each extension's JavaScript heap, MiB (its runtime).
    pub extension_memory_mb: u64,
    /// CPU, in logical processors' worth (its job's hard cap).
    pub cpu_cores: u32,
    /// The longest one entry into an extension may run, ms (a command, an event, a provider).
    pub call_ms: u64,
    /// The longest loading an extension may run, ms.
    pub load_ms: u64,
}

impl Default for HostResources {
    fn default() -> Self {
        HostResources {
            memory_mb: 1024,
            extension_memory_mb: 64,
            cpu_cores: 1,
            call_ms: 2_000,
            load_ms: 5_000,
        }
    }
}

/// The AppContainer the extension host runs in.
pub const HOST_CONTAINER: &str = "Yavin.ExtensionHost";

impl HostResources {
    /// Each value within its bounds: what any request for resources becomes.
    pub fn bounded(self) -> HostResources {
        let memory_mb = self.memory_mb.clamp(256, 4096);
        HostResources {
            memory_mb,
            // An extension's heap never exceeds the process's.
            extension_memory_mb: self.extension_memory_mb.clamp(16, 512).min(memory_mb / 2),
            cpu_cores: self.cpu_cores.clamp(1, 64),
            call_ms: self.call_ms.clamp(100, 30_000),
            load_ms: self.load_ms.clamp(500, 60_000),
        }
    }

    /// The OS sandbox these resources make.
    pub fn policy(&self) -> SandboxPolicy {
        let processors = std::thread::available_parallelism().map_or(1, |n| n.get() as u32);
        SandboxPolicy {
            container: HOST_CONTAINER.into(),
            memory_bytes: self.memory_mb << 20,
            cpu_rate: cpu_rate_for(self.cpu_cores, processors),
        }
    }

    /// The host's `init` limits: what the window asked for, never more than these (nor less
    /// than the floors `bounded` keeps).
    fn limits(&self, asked: Option<&Value>) -> Value {
        let ask = |name: &str, most: u64, least: u64| {
            asked
                .and_then(|limits| limits.get(name))
                .and_then(Value::as_u64)
                .map_or(most, |value| value.clamp(least, most))
        };
        json!({
            "memoryBytes": ask("memoryBytes", self.extension_memory_mb << 20, 4 << 20),
            "loadMs": ask("loadMs", self.load_ms, 100),
            "callMs": ask("callMs", self.call_ms, 50),
        })
    }
}

/// The most requests of one host's extensions waiting for the window's answer (EXT-10); more
/// are answered `TooManyRequests` at once.
pub const MAX_PENDING: usize = 256;

/// How many of those one extension may hold (EXT-4.1).
///
/// A host-wide ceiling alone let one extension fill it and then every other extension's next
/// request was refused -- and told, in a message naming the extension that asked rather than the
/// one that had taken the room. A share each, with the ceiling kept as what bounds the host's
/// memory when many extensions each sit just under their own.
pub const MAX_PENDING_PER_EXTENSION: usize = 64;

/// How long an entry waits for the window before the host gives up on it (EXT-4.1).
///
/// Longer than the five minutes an extension's own call waits (HOST-2.3), on purpose: the
/// extension's deadline should be the one that settles its promise, because it can say which
/// call it was. This is the backstop that keeps the map from holding entries nothing will ever
/// answer -- a window that closed with a quick-pick open, a request whose answer was dropped.
const PENDING_FOR: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// How many messages a host may send: a burst of `BUDGET_BURST`, then `BUDGET_RATE` a second.
/// Past it, messages are dropped (a request is answered `RateLimited`) and the window is told
/// once per burst.
const BUDGET_BURST: f64 = 5_000.0;
const BUDGET_RATE: f64 = 2_000.0;

/// And what one of its extensions may send on its own (EXT-4.2): a quarter of the host's.
///
/// Smaller than the host's, which is the whole point -- equal allowances would let one noisy
/// extension spend the host's last token and have every other extension's next frame dropped,
/// which is the behaviour this flow exists to end. A quarter means four at once can still reach
/// the host's ceiling, and the ceiling is what bounds the host.
const EXTENSION_BURST: f64 = BUDGET_BURST / 4.0;
const EXTENSION_RATE: f64 = BUDGET_RATE / 4.0;

/// A token bucket over a host's messages, or over one extension's.
struct Budget {
    tokens: f64,
    at: std::time::Instant,
    /// Dropping since the last message that fit: told once.
    dropping: bool,
    burst: f64,
    rate: f64,
}

impl Budget {
    /// The host's own: every frame it sends, whoever sent it.
    fn new() -> Budget {
        Budget::of(BUDGET_BURST, BUDGET_RATE)
    }

    /// One extension's share of it.
    fn for_one_extension() -> Budget {
        Budget::of(EXTENSION_BURST, EXTENSION_RATE)
    }

    fn of(burst: f64, rate: f64) -> Budget {
        Budget {
            tokens: burst,
            at: std::time::Instant::now(),
            dropping: false,
            burst,
            rate,
        }
    }

    /// Whether one more message fits now, and whether this is the first one of a burst that
    /// does not (`Err(true)`).
    fn take(&mut self, now: std::time::Instant) -> Result<(), bool> {
        let elapsed = now.saturating_duration_since(self.at).as_secs_f64();
        self.at = now;
        self.tokens = (self.tokens + elapsed * self.rate).min(self.burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            self.dropping = false;
            Ok(())
        } else {
            Err(!std::mem::replace(&mut self.dropping, true))
        }
    }
}

/// Hosts ending on their own (a crash, a runaway extension the sandbox ended) within
/// `CRASH_WINDOW`: at `MAX_CRASHES`, no host starts until the oldest is out of the window.
/// The window holds extensions off sooner (three, until Restart); this holds whatever it asks.
const MAX_CRASHES: usize = 5;
const CRASH_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

/// What a host sends, and its end, for one session.
pub trait HostEvents: Send + Sync + 'static {
    fn message(&self, session: u32, message: String);
    fn exit(&self, session: u32, code: Option<i32>, error: Option<String>);
    /// A line the process wrote to stderr (a panic, a runtime error), bounded (EXT-05).
    fn log(&self, _session: u32, _line: String) {}
    /// A request of an extension this layer refused (EXT-07); the extension was answered.
    fn denied(&self, _session: u32, _denied: Denied) {}
}

/// A refused request, as the window is told of it (EXT-07): which extension, which method,
/// the capability it needed (if one), and why -- never what the request carried.
#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Denied {
    pub extension_id: String,
    pub method: String,
    pub capability: Option<String>,
    pub code: String,
    pub message: String,
}

/// The native authority over a host's extensions (EXT-07). The window's own state -- what it
/// thinks is trusted, enabled or granted -- is never asked.
pub trait HostAuthority: Send + Sync + 'static {
    /// The copy a `load` of `id` reads; refused for an untrusted folder, a disabled, unknown
    /// or unusable extension.
    fn copy_of(&self, id: &str) -> Result<HostCopy, String>;
    /// Whether the code of `copy` may act now: the folder trusted, the extension enabled and
    /// `copy` still its installed copy -- and, with `capability`, that granted for `copy`.
    fn allow(&self, copy: &HostCopy, capability: Option<&str>) -> Result<(), Denial>;
    /// A secret request of the code of `copy` (EXT-13), done natively: its answer.
    fn secret(&self, copy: &HostCopy, method: &str, params: &Value) -> Result<Value, Denial>;
    /// A `process.runFilter` request of the code of `copy` (EXT-33 E4), done natively through the
    /// grant authority and broker: its result, or a denial. Deny by default: an authority with no
    /// process capability refuses it, so the capability is opt-in and fail-closed.
    fn run_filter(&self, _copy: &HostCopy, _params: &Value) -> Result<Value, Denial> {
        Err(Denial::new(
            "UnsupportedApi",
            "running filters is not available here.",
        ))
    }
    /// A `process.callServer` request of the code of `copy` (EXT-33 E5), routed natively to the C2
    /// authority: its bounded response, or a denial. Deny by default: an authority with no C2
    /// authority refuses it (opt-in, fail-closed), exactly as C1.
    fn call_server(&self, _copy: &HostCopy, _params: &Value) -> Result<Value, Denial> {
        Err(Denial::new(
            "UnsupportedApi",
            "contained servers are not available here.",
        ))
    }
    /// Records what happened (EXT-14). Best effort: never fails, never decides.
    fn note(&self, _event: Event) {}
    /// Changes whenever a grant does (EXT-16): a refusal is told again after one. Never decides.
    fn revision(&self) -> u64 {
        0
    }
}

/// Whether the bytes just read from `folder` are the bytes `copy` is bound to (EXT-17).
///
/// The check that a copy's files are the installed ones is made where a copy is handed out, and
/// what runs is read after that. Between the two, a file can be replaced -- by another process
/// of this same user, which is a user who has not therefore agreed to run its code. So the
/// bytes in hand are measured where they are in hand: `digest_of_read` takes them for the paths
/// they came from and the files for the rest, and the result must be the digest the copy was
/// installed with. A development copy is bound to nothing and is left alone, by design.
fn verify_read(
    copy: &HostCopy,
    folder: &Path,
    read: &BTreeMap<String, Vec<u8>>,
) -> Result<(), String> {
    let Some(expected) = copy.files_sha256.as_deref() else {
        return Ok(());
    };
    let actual = crate::extension_package::digest_of_read(folder, read)
        .map_err(|why| format!("IntegrityFailed: {} could not be checked: {why}", copy.id))?;
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(format!(
            "IntegrityFailed: {}'s files are not the ones it was installed with, so its code does not run. Reinstall it.",
            copy.id
        ));
    }
    Ok(())
}

/// One host's permission state: its authority, and what each extension it loaded is.
/// A request of an extension's that the window has not answered yet (EXT-4.1).
struct Waiting {
    /// What it needed, checked again when the answer comes back (EXT-16).
    capability: Option<String>,
    /// When the host stops waiting for it.
    until: std::time::Instant,
    /// Its id as the host sent it -- the value, not the key, which is that value's JSON text --
    /// so the answer owed for it carries the id the extension is waiting on.
    requested: Value,
    workspace_id: Option<String>,
    generation: Option<u64>,
}

/// One of the three requests Yavin answers out of its own authority rather than passing to the
/// window (EXT-4.4): its secrets (EXT-13), a C1 filter and a C2 contained-server call (EXT-33).
///
/// All three were written out in full, three times over, differing only in which authority call
/// they made and what the refusal was recorded under. One shape now, so a change to how any of
/// them is answered cannot reach two of the three and miss the last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Authority {
    Secret,
    RunFilter,
    CallServer,
}

impl Authority {
    fn of(method: &str) -> Option<Self> {
        // `secrets.` is a family (`secrets.get`, `secrets.store`, ...); the other two are exact.
        if method.starts_with("secrets.") {
            return Some(Self::Secret);
        }
        match method {
            "process.runFilter" => Some(Self::RunFilter),
            "process.callServer" => Some(Self::CallServer),
            _ => None,
        }
    }
    /// The phase a refusal of it is recorded under (EXT-14).
    fn phase(self) -> &'static str {
        match self {
            Self::Secret => "secret",
            Self::RunFilter | Self::CallServer => "process",
        }
    }
    /// The capability a refusal of it names to the window.
    fn capability(self) -> &'static str {
        match self {
            Self::Secret => crate::extension_permissions::SECRETS,
            Self::RunFilter | Self::CallServer => crate::extension_permissions::PROCESS,
        }
    }
}

/// A request `screen` has allowed, for a worker to run (EXT-4.4).
///
/// Everything the answer needs is in here, so the worker reads nothing the reader thread holds
/// and the two never contend. The permission decision is *already made*, on the reader thread,
/// before this exists: what moves is the authority call itself, which goes out to the credential
/// store or the broker and takes as long as those take.
#[derive(Clone, Debug, PartialEq)]
struct AuthorityCall {
    which: Authority,
    extension_id: String,
    method: String,
    params: Value,
    /// The loaded copy the call is made as -- taken when the decision was made, so a load that
    /// replaces it while the call is out does not change whose call this is.
    copy: HostCopy,
    /// The request's stamps, for the response to carry back: workspace, generation, request id.
    workspace_id: Option<Value>,
    host_generation: Option<Value>,
    request_id: Option<Value>,
}

struct Shared {
    authority: Arc<dyn HostAuthority>,
    /// Replaced or stopped (EXT-08): nothing it sends is heard, nothing is sent to it.
    retired: std::sync::atomic::AtomicBool,
    /// The workspace and generation of its `init` (the first, which the host takes): what every
    /// stamped message of this session must carry.
    identity: Mutex<Option<(String, u64)>>,
    /// Unloads sent and not yet answered: their `unloaded` is still this extension's.
    unloading: Mutex<std::collections::HashSet<String>>,
    /// What each loaded extension's code is: recorded when the host says it loaded it.
    loaded: Mutex<HashMap<String, HostCopy>>,
    /// Loads sent and not yet answered: the host keeps what it had until a load succeeds.
    loading: Mutex<HashMap<(String, String), HostCopy>>,
    /// Loads a later `load` for the same extension took the place of (EXT-4.3), newest last.
    ///
    /// Needed to tell a *stale* answer from an answer to a load this session never made. Both
    /// miss `loading`, and the right thing differs: the stale one means that extension's old
    /// code is running in the host and must be unloaded, while a `loaded` for something never
    /// asked for is a frame to ignore -- acting on it would let a host have Yavin send unloads
    /// for extensions of its choosing. Bounded, oldest first: it is a memory of what was asked,
    /// not a record to keep.
    superseded: Mutex<std::collections::VecDeque<(String, String)>>,
    /// Refusals the window was told of, and the last one with the grants' revision then
    /// (repeats are not told again -- unless a grant changed since: EXT-16).
    told: Mutex<(usize, Option<(Denied, u64)>)>,
    /// Its resources (EXT-10): the ceiling of what its `init` may ask.
    resources: HostResources,
    /// Requests of its extensions passed to the window and not yet answered, by (id,
    /// requestId), with the capability each needed (EXT-16: checked again on the answer).
    pending: Mutex<HashMap<(String, String), Waiting>>,
    /// Answers owed for entries the sweep let go, for the session to send (EXT-4.1). `screen`
    /// cannot send them itself: the channel to the host belongs to the session, not here.
    timed_out: Mutex<Vec<String>>,
    /// Its messages' budget, host-wide: the ceiling over all of its extensions together.
    budget: Mutex<Budget>,
    /// And one each (EXT-4.2), so a noisy extension spends its own allowance and not the one
    /// every other extension in the host shares with it. A frame that names no extension --
    /// the host's own `ready`, a frame too broken to say -- is charged to the host alone.
    budgets: Mutex<HashMap<String, Budget>>,
    /// Its window and session, for what it records (EXT-14).
    owner: Mutex<Option<(String, u32)>>,
}

/// The most refusals one host's window is told of (each extension was answered regardless).
const MAX_TOLD: usize = 1000;

/// A lock that a panic elsewhere did not leave unusable: the maps hold no invariant a panic
/// could break, and a refusal to read them must not open anything.
fn held<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Shared {
    #[cfg(test)]
    fn new(authority: Arc<dyn HostAuthority>) -> Shared {
        Shared::with(authority, HostResources::default())
    }

    fn with(authority: Arc<dyn HostAuthority>, resources: HostResources) -> Shared {
        Shared {
            resources,
            pending: Mutex::new(HashMap::new()),
            timed_out: Mutex::new(Vec::new()),
            budget: Mutex::new(Budget::new()),
            budgets: Mutex::new(HashMap::new()),
            owner: Mutex::new(None),
            authority,
            retired: std::sync::atomic::AtomicBool::new(false),
            identity: Mutex::new(None),
            unloading: Mutex::new(std::collections::HashSet::new()),
            loaded: Mutex::new(HashMap::new()),
            loading: Mutex::new(HashMap::new()),
            superseded: Mutex::new(std::collections::VecDeque::new()),
            told: Mutex::new((0, None)),
        }
    }

    fn loaded(&self, id: &str) -> Option<HostCopy> {
        held(&self.loaded).get(id).cloned()
    }

    /// Records `code` of this session (EXT-14): its window and session, the extension and
    /// its loaded version, a detail that is never a payload (a method name, an exit code).
    fn note(
        &self,
        code: &str,
        phase: &'static str,
        extension: Option<&str>,
        detail: Option<String>,
    ) {
        let mut event = Event::new(code, phase);
        if let Some((window, session)) = held(&self.owner).clone() {
            event = event
                .window(window, session)
                .correlation(format!("session-{session}"));
        }
        if let Some(id) = extension {
            event = event.extension(id.to_string());
            if let Some(copy) = self.loaded(id) {
                event = event.version(copy.version);
            }
        }
        event.detail = detail;
        self.authority.note(event);
    }

    fn retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }

    /// Whether `value`'s stamp (if it has one) is this session's own identity.
    fn stamped_here(&self, value: &Value) -> bool {
        let identity = held(&self.identity);
        let Some((workspace, generation)) = identity.as_ref() else {
            return true;
        };
        let workspace_ok = value
            .get("workspaceId")
            .is_none_or(|w| w.as_str() == Some(workspace.as_str()));
        let generation_ok = value
            .get("hostGeneration")
            .is_none_or(|g| g.as_u64() == Some(*generation));
        workspace_ok && generation_ok
    }

    /// Whether the window is told of `denied`: not a repeat of the last with no grant changed
    /// since (the window forgets a refusal once what it needed is allowed), not past `MAX_TOLD`.
    fn tell(&self, denied: &Denied) -> bool {
        let revision = self.authority.revision();
        let mut told = held(&self.told);
        let repeat = told
            .1
            .as_ref()
            .is_some_and(|(last, then)| last == denied && *then == revision);
        if repeat || told.0 >= MAX_TOLD {
            return false;
        }
        told.0 += 1;
        told.1 = Some((denied.clone(), revision));
        true
    }

    /// What a request of an extension needs, decided: `Ok` (with the capability it needed, if
    /// any) to pass it to the window.
    /// Shapes the answer to one of the three authority requests, and what the window is told
    /// (EXT-4.4).
    ///
    /// The one place that shape is written, for both halves of the flow: a refusal decided on
    /// the reader thread, and an answer a worker got back from the authority. They were the same
    /// shape written out six times before -- twice for each of three methods -- and the point of
    /// one copy is that the refused case and the ran case cannot drift apart.
    fn authority_answer(
        &self,
        which: Authority,
        id: &str,
        method: &str,
        stamps: (Option<&Value>, Option<&Value>, Option<&Value>),
        result: Result<Value, (Denial, Option<String>)>,
    ) -> (String, Option<Denied>) {
        let (workspace_id, host_generation, request_id) = stamps;
        let answer = match &result {
            Ok(result) => {
                json!({"type": "response", "extensionId": id, "workspaceId": workspace_id, "hostGeneration": host_generation, "requestId": request_id, "ok": true, "result": result})
            }
            Err((denial, _)) => {
                json!({"type": "response", "extensionId": id, "workspaceId": workspace_id, "hostGeneration": host_generation, "requestId": request_id, "ok": false, "error": {"code": denial.code, "message": denial.message}})
            }
        };
        if let Err((denial, _)) = &result {
            // Recorded natively (EXT-14): the code and the method, never what it carried.
            self.note(
                denial.code,
                which.phase(),
                Some(id),
                Some(format!("method {method}")),
            );
        }
        // A refused one is told like any refused request (never what it carried).
        let told = match result {
            Err((denial, capability))
                if capability.is_some() || denial.code == "PermissionDenied" =>
            {
                let denied = Denied {
                    extension_id: id.to_string(),
                    method: method.to_string(),
                    capability: Some(which.capability().to_string()),
                    code: denial.code.to_string(),
                    message: denial.message,
                };
                self.tell(&denied).then_some(denied)
            }
            _ => None,
        };
        (answer.to_string(), told)
    }

    /// Makes an allowed authority call and shapes its answer (EXT-4.4). **Runs on a worker.**
    ///
    /// Nothing here touches the reader thread's work: the decision is already made and the copy
    /// already taken, so this locks only what `note` and `tell` lock, and only if the authority
    /// refuses. A session that retired while the call was out is checked for by the caller, not
    /// here -- the call has already been made by then, and the answer is simply not sent.
    fn run_authority(&self, call: &AuthorityCall) -> (String, Option<Denied>) {
        let result = match call.which {
            Authority::Secret => self
                .authority
                .secret(&call.copy, &call.method, &call.params),
            Authority::RunFilter => self.authority.run_filter(&call.copy, &call.params),
            Authority::CallServer => self.authority.call_server(&call.copy, &call.params),
        };
        self.authority_answer(
            call.which,
            &call.extension_id,
            &call.method,
            (
                call.workspace_id.as_ref(),
                call.host_generation.as_ref(),
                call.request_id.as_ref(),
            ),
            result.map_err(|denial| (denial, None)),
        )
    }

    fn decide(
        &self,
        id: &str,
        method: &str,
        params: &Value,
    ) -> Result<Option<String>, (Denial, Option<String>)> {
        let copy = self.loaded(id).ok_or_else(|| {
            (
                Denial::new("NotLoaded", format!("{id} is not loaded in this host.")),
                None,
            )
        })?;
        match need_of_request(id, method, params) {
            // Mandatory, but only while its code may act at all: enabled, current, trusted.
            Need::Nothing => self
                .authority
                .allow(&copy, None)
                .map(|()| None)
                .map_err(|denial| (denial, None)),
            Need::Capability(capability) => match self.authority.allow(&copy, Some(&capability)) {
                Ok(()) => Ok(Some(capability)),
                Err(denial) => Err((denial, Some(capability))),
            },
            Need::NotOwned(why) => Err((Denial::new("NotOwned", why), None)),
            Need::Invalid(why) => Err((Denial::new("InvalidRequest", why), None)),
            Need::Unknown => Err((
                Denial::new(
                    "UnknownMethod",
                    format!("\"{method}\" is not part of the extension API."),
                ),
                None,
            )),
        }
    }

    /// A message from the host, decided: passed to the window, dropped (a retired host, a
    /// stamp that is not this session's, an extension this session does not hold), or a
    /// refused request (the answer to the extension, and what the window is told).
    /// Lets go of entries nothing is going to answer, and owes each of them an answer
    /// (EXT-4.1).
    ///
    /// An entry was released by a window's answer, an unload or the host exiting, and by nothing
    /// else -- so a window closed with a quick-pick open, or an answer dropped on the way back,
    /// left the entry in the map for the life of the host and its share of the cap with it.
    ///
    /// Run when a request is screened, which is when the room is wanted. A host that has gone
    /// quiet keeps its entries until it speaks again, and that is all right: the extension's own
    /// call gives up after five minutes (HOST-2.3) and says which call it was, which is a better
    /// answer than this one. This is about the room, not about the promise.
    fn give_up_on_what_will_not_be_answered(
        &self,
        pending: &mut HashMap<(String, String), Waiting>,
    ) {
        let now = std::time::Instant::now();
        let gone: Vec<(String, String)> = pending
            .iter()
            .filter(|(_, waiting)| waiting.until <= now)
            .map(|(key, _)| key.clone())
            .collect();
        if gone.is_empty() {
            return;
        }
        let mut owed = held(&self.timed_out);
        for key in &gone {
            let Some(waiting) = pending.remove(key) else {
                continue;
            };
            owed.push(
                json!({
                    "type": "response",
                    "extensionId": key.0,
                    "workspaceId": waiting.workspace_id,
                    "hostGeneration": waiting.generation,
                    "requestId": waiting.requested,
                    "ok": false,
                    "error": {"code": "RequestTimedOut", "message": "The window did not answer this request, and the host stopped waiting for it."},
                })
                .to_string(),
            );
        }
        // One line for the sweep, not one per entry, as the budget path does.
        let names: std::collections::BTreeSet<&str> =
            gone.iter().map(|(id, _)| id.as_str()).collect();
        self.note(
            "RequestTimedOut",
            "request",
            None,
            Some(format!(
                "{} requests of {} were not answered and are no longer waited for",
                gone.len(),
                names.into_iter().collect::<Vec<_>>().join(", ")
            )),
        );
    }

    /// Test seam: the frames the tests drive this with are text, and the session parses before
    /// it decides anything (EXT-4.2), so nothing in the product calls this any more.
    #[cfg(test)]
    fn screen(&self, text: &str) -> Screened {
        // The host's own output is JSON, always: anything else is not passed on.
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            return Screened::Drop;
        };
        self.screen_value(&value)
    }

    /// `screen` of a frame already parsed (EXT-4.2).
    ///
    /// The session parses each frame once, to know whether the budget applies to it at all, and
    /// hands the result here. `screen` stays for the tests that drive this with text, and is
    /// the only thing that parses.
    fn screen_value(&self, value: &Value) -> Screened {
        if self.retired() {
            return Screened::Drop;
        }
        let value = value.clone();
        if !self.stamped_here(&value) {
            return Screened::Drop;
        }
        let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
        let id = value.get("extensionId").and_then(Value::as_str);
        let holds = |id: &str| held(&self.loaded).contains_key(id);
        match (kind, id) {
            // A load's answer: only a load the host made, and only the one it answers (EXT-4.3).
            ("loaded", Some(id)) => {
                return match self.take_loading(id, &value) {
                    Some(copy) => {
                        held(&self.loaded).insert(id.to_string(), copy);
                        Screened::Pass
                    }
                    // An answer to a load that is no longer the one in hand: a second `load` for
                    // this id has been sent since. Registering this copy would leave Yavin
                    // thinking the old code is what runs, so it is dropped -- and the runtime is
                    // told to unload, because the old code is running over there and nothing
                    // else would ever stop it.
                    // Nothing in hand for it. If this answers a load that a later one took the
                    // place of, that extension's code is running over there and nothing else
                    // would ever stop it; if it answers no load of ours at all, it is a frame to
                    // ignore and not a reason to send anything.
                    None if self.was_superseded(id, &value) => {
                        self.note(
                            "StaleLoad",
                            "load",
                            Some(id),
                            Some("a load answered after it was superseded".to_string()),
                        );
                        Screened::Unload(id.to_string())
                    }
                    None => Screened::Drop,
                };
            }
            ("unloaded", Some(id)) => {
                return if held(&self.unloading).remove(id) {
                    // Its requests will not be answered to it any more: they wait no longer.
                    held(&self.pending).retain(|(of, _), _| of != id);
                    Screened::Pass
                } else {
                    Screened::Drop
                };
            }
            ("error", Some(id)) => {
                // Only an error that says the load failed ends the load (HOST-2.2). Any other
                // error frame is news about one message, and a load in flight still has its
                // `loaded` to come: clearing the entry here left that `loaded` with nothing to
                // find at the arm above, so it was dropped and the extension never loaded --
                // an oversized log line at module scope was enough to do it.
                if ends_a_load(&value) {
                    // Its own load only (EXT-4.3): a first load's failure used to erase a second
                    // load's entry, and then the second's `loaded` had nothing to belong to.
                    self.take_loading(id, &value);
                }
                return Screened::Pass;
            }
            // What only a loaded extension's code says: from one this session holds, or nothing.
            ("response" | "log", Some(id)) => {
                return if holds(id) || held(&self.loading).keys().any(|(of, _)| of == id) {
                    Screened::Pass
                } else {
                    Screened::Drop
                };
            }
            ("request", _) => {}
            ("response" | "log" | "loaded" | "unloaded", None) => return Screened::Drop,
            _ => return Screened::Pass,
        }
        // The host stamps every message an extension sends; one without an id is not passed on.
        let Some(id) = id else {
            return Screened::Drop;
        };
        let method = value.get("method").and_then(Value::as_str).unwrap_or("");
        let params = value.get("params").cloned().unwrap_or(Value::Null);
        // The three Yavin answers out of its own authority (EXT-4.4): its secrets (EXT-13), a C1
        // filter and a C2 contained-server call (EXT-33 E4/E5). Each is allowed like any other
        // request -- the same `decide`, on this thread, so allow and refuse stay in step with
        // inventory changes exactly as before -- and then done natively, so the window never
        // sees the request, holds the process or learns the secret. Identity comes from the
        // loaded copy, never from the request.
        if let Some(which) = Authority::of(method) {
            let decided = self.decide(id, method, &params).and_then(|_| {
                self.loaded(id).ok_or_else(|| {
                    (
                        Denial::new("NotLoaded", format!("{id} is not loaded in this host.")),
                        None,
                    )
                })
            });
            return match decided {
                // Allowed: the authority call itself is the slow part, and it is not made here.
                // It goes out to the credential store or to the broker, and while one ran on
                // this thread no other frame from the host was read -- so one extension waiting
                // on a secret was every extension in that host waiting with it.
                Ok(copy) => Screened::Authority(Box::new(AuthorityCall {
                    which,
                    extension_id: id.to_string(),
                    method: method.to_string(),
                    params,
                    copy,
                    workspace_id: value.get("workspaceId").cloned(),
                    host_generation: value.get("hostGeneration").cloned(),
                    request_id: value.get("requestId").cloned(),
                })),
                // Refused: nothing slow about saying no, so it is said here and now.
                Err(denial) => {
                    let (answer, told) = self.authority_answer(
                        which,
                        id,
                        method,
                        (
                            value.get("workspaceId"),
                            value.get("hostGeneration"),
                            value.get("requestId"),
                        ),
                        Err(denial),
                    );
                    Screened::Refuse(answer, told)
                }
            };
        }
        let decided = self.decide(id, method, &params).and_then(|capability| {
            // Allowed: it waits for the window, within the bounds (EXT-10, EXT-4.1).
            let key = (id.to_string(), request_key(&value));
            let mut pending = held(&self.pending);
            self.give_up_on_what_will_not_be_answered(&mut pending);
            let mine = pending.keys().filter(|(of, _)| of == id).count();
            if mine >= MAX_PENDING_PER_EXTENSION && !pending.contains_key(&key) {
                return Err((
                    Denial::new(
                        "TooManyRequests",
                        format!("{id} has {MAX_PENDING_PER_EXTENSION} requests waiting already, which is as many as one extension may have."),
                    ),
                    None,
                ));
            }
            if pending.len() >= MAX_PENDING && !pending.contains_key(&key) {
                return Err((
                    Denial::new(
                        "TooManyRequests",
                        format!("the extensions in this host have {MAX_PENDING} requests waiting already, which is as many as a host may have."),
                    ),
                    None,
                ));
            }
            pending.insert(
                key,
                Waiting {
                    capability,
                    until: std::time::Instant::now() + PENDING_FOR,
                    requested: value.get("requestId").cloned().unwrap_or(Value::Null),
                    workspace_id: value
                        .get("workspaceId")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    generation: value.get("hostGeneration").and_then(Value::as_u64),
                },
            );
            Ok(())
        });
        let Err((denial, capability)) = decided else {
            return Screened::Pass;
        };
        self.note(
            denial.code,
            "request",
            Some(id),
            Some(format!("method {method}")),
        );
        let answer = json!({
            "type": "response",
            "extensionId": id,
            "workspaceId": value.get("workspaceId"),
            "hostGeneration": value.get("hostGeneration"),
            "requestId": value.get("requestId"),
            "ok": false,
            "error": {"code": denial.code, "message": denial.message},
        });
        // The window is told what the user can act on: a capability, or a request that is not
        // the extension's to make. (A disabled or replaced extension's cleanup is just answered.)
        let tell = capability.is_some()
            || matches!(denial.code, "NotOwned" | "InvalidRequest" | "UnknownMethod");
        let denied = Denied {
            extension_id: id.to_string(),
            method: method.to_string(),
            capability,
            code: denial.code.to_string(),
            message: denial.message,
        };
        Screened::Refuse(
            answer.to_string(),
            (tell && self.tell(&denied)).then_some(denied),
        )
    }
}

/// A request's id as a key (whatever JSON it is).
fn request_key(value: &Value) -> String {
    value
        .get("requestId")
        .map(Value::to_string)
        .unwrap_or_default()
}

impl Shared {
    /// Takes the load that `answer` answers out of `loading`, if it is one this host made.
    ///
    /// A frame with no `loadToken` matches by id alone, which is what an older host sends: it is
    /// accepted for a version so a mismatched pair during development does not leave every
    /// extension unable to load. A frame with a token must match it exactly -- a wrong one is a
    /// stale answer, and failing closed there is the whole point.
    /// Notes that a load of `id` in flight is being replaced by a newer one.
    fn supersede(&self, id: &str) {
        let mut loading = held(&self.loading);
        let outstanding: Vec<(String, String)> =
            loading.keys().filter(|(of, _)| of == id).cloned().collect();
        if outstanding.is_empty() {
            return;
        }
        let mut superseded = held(&self.superseded);
        for key in outstanding {
            // Out of `loading`, because the copy it named is no longer the one Yavin is waiting
            // for -- and into the memory of what was asked, so that its answer, if it comes, is
            // known for what it is.
            loading.remove(&key);
            superseded.push_back(key);
        }
        while superseded.len() > MAX_SUPERSEDED {
            superseded.pop_front();
        }
    }

    /// Whether `answer` answers a load of `id` that a later one took the place of.
    fn was_superseded(&self, id: &str, answer: &Value) -> bool {
        let mut superseded = held(&self.superseded);
        let at = match answer.get("loadToken").and_then(Value::as_str) {
            Some(token) => superseded.iter().position(|(of, t)| of == id && t == token),
            // An older host echoes nothing: any superseded load of this id will do, which is as
            // much as can be known and errs towards stopping code that may be running.
            None => superseded.iter().position(|(of, _)| of == id),
        };
        match at {
            Some(at) => {
                superseded.remove(at);
                true
            }
            None => false,
        }
    }

    fn take_loading(&self, id: &str, answer: &Value) -> Option<HostCopy> {
        let mut loading = held(&self.loading);
        match answer.get("loadToken").and_then(Value::as_str) {
            Some(token) => loading.remove(&(id.to_string(), token.to_string())),
            None => {
                let key = loading.keys().find(|(of, _)| of == id).cloned()?;
                loading.remove(&key)
            }
        }
    }
}

/// How many superseded loads one session remembers (EXT-4.3). Each is two short strings, and
/// more than a handful outstanding at once means something else has gone wrong already.
const MAX_SUPERSEDED: usize = 64;

/// A name for one `load`, never the same twice in this process (EXT-4.3).
fn next_load_token() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!("l{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Whether an `error` frame from the host says that a load did not happen (HOST-2.2).
///
/// The host has two codes for that -- `LoadFailed` for an extension whose own code would not
/// load, `HostFailed` for the runtime underneath it -- and uses others for news that has nothing
/// to do with a load: `MessageTooLarge` for a frame it could not send, `Timeout` for a step that
/// ran too long. A frame with no code at all is treated as fatal, because an error that cannot
/// say what went wrong is not one to go on waiting through.
fn ends_a_load(message: &Value) -> bool {
    match message
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
    {
        Some(code) => matches!(code, "LoadFailed" | "HostFailed"),
        None => true,
    }
}

/// What becomes of a message from the host (`Shared::screen`).
#[derive(Debug, PartialEq)]
enum Screened {
    Pass,
    Drop,
    /// A refused request: the answer to the extension, and what the window is told, if anything.
    Refuse(String, Option<Denied>),
    /// An answer to a load that has been superseded (EXT-4.3): the frame is dropped, and the
    /// runtime is told to unload that extension, because its code is running over there and
    /// nothing else is going to stop it.
    Unload(String),
    /// An allowed authority request for a worker to run and answer (EXT-4.4). Boxed because it
    /// is much the largest of these and every other screening would otherwise carry its weight.
    Authority(Box<AuthorityCall>),
}

#[cfg(test)]
impl Screened {
    fn is_pass(&self) -> bool {
        *self == Screened::Pass
    }
    fn refused(self) -> (String, Option<Denied>) {
        match self {
            Screened::Refuse(answer, told) => (answer, told),
            other => panic!("not refused: {other:?}"),
        }
    }
    /// The call a worker would run (EXT-4.4), for the tests that drive `screen` directly.
    fn authority(self) -> AuthorityCall {
        match self {
            Screened::Authority(call) => *call,
            other => panic!("not an authority call: {other:?}"),
        }
    }
}

/// The most stderr lines passed on per host, and the longest line.
const MAX_LOG_LINES: usize = 200;
const MAX_LOG_LINE: usize = 1000;
/// The latest stderr lines kept (EXT-08): passed on at the host's end when it wrote more than
/// `MAX_LOG_LINES`, so what it said last -- before a crash -- is not lost. Bounded.
const RECENT_LINES: usize = 20;

/// Who a host belongs to (EXT-11): a window -- its native label -- and that window's page
/// generation (a reload is a new page: what the old one started is not the new one's).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HostOwner {
    pub window: String,
    pub page: u64,
}

/// The owner tests speak as: the one window of a test (page 0, never reloaded).
#[cfg(test)]
pub fn test_owner() -> HostOwner {
    HostOwner {
        window: "main".into(),
        page: 0,
    }
}

/// A running host: its process, its permission state, whose it is and where it runs.
#[derive(Clone)]
struct Host {
    process: Arc<ServerProcess>,
    shared: Arc<Shared>,
    owner: HostOwner,
    /// The workspace it was started in (EXT-11).
    workspace: Option<String>,
}

/// The hosts that are live, by session number, and the sessions whose exit was reported before
/// they were listed.
///
/// A host is listed only once it has started, while the threads that read it and report its end
/// are started inside the spawn call itself -- so a host that dies at once is reported gone
/// before it was ever listed. That order is remembered (`ended`, written by `Session::exit`),
/// and a session already there is not listed at all: its dead host is dropped and the start
/// fails, rather than leaving a host that is handed out, spoken to and stopped as though it
/// were running. The language servers' `Running` keeps the same two parts for the same reason.
///
/// `ended` holds a session only between its exit and the listing that consults and clears it,
/// so ordinary use cannot grow it: nothing else writes to it. `stop_all` is the exception --
/// it takes the whole list as Yavin exits, so the exits that follow find nothing to remove and
/// leave their ids behind. That is one id per host still running at exit, after which no host
/// starts again.
type LiveState = (HashMap<u32, Host>, std::collections::HashSet<u32>);

type Live = Arc<Mutex<LiveState>>;

/// How a host process is started: in the OS sandbox (`ServerProcess::spawn_sandboxed`). Tests
/// put one that fails in its place, to see that nothing starts.
pub type Spawner =
    fn(&Path, &SandboxPolicy, Arc<dyn ServerEvents>) -> Result<ServerProcess, String>;

/// Every extension host Yavin started, by session number (never reused).
pub struct ExtHostSessions {
    next: AtomicU32,
    live: Live,
    crashes: Crashes,
    spawn: Spawner,
    /// Held while a host is started (EXT-10): retiring the owner's others, starting it and
    /// recording it are one step, so two starts at once cannot each find no other and both run.
    starting: Mutex<()>,
    /// Each window's page generation (EXT-11): raised when its page loads.
    pages: Mutex<HashMap<String, u64>>,
    /// Yavin is exiting: no host starts any more (EXT-11).
    exiting: std::sync::atomic::AtomicBool,
}

impl Default for ExtHostSessions {
    fn default() -> Self {
        ExtHostSessions::with_spawner(ServerProcess::spawn_sandboxed)
    }
}

/// A session's process events: its end takes it out of the live set before it is reported.
struct Session {
    session: u32,
    live: Live,
    events: Arc<dyn HostEvents>,
    /// Lines of stderr passed on so far.
    logged: AtomicU32,
    /// The latest lines (`RECENT_LINES`), whether passed on or not.
    recent: Mutex<std::collections::VecDeque<String>>,
    shared: Arc<Shared>,
    /// Answers to refused requests, written to the host by the session's answering thread.
    answers: std::sync::mpsc::SyncSender<String>,
    /// The threads that make its authority calls (EXT-4.4), so the reader thread only reads.
    /// Absent in the tests that drive `screen` directly and never dispatch one.
    workers: Option<Workers>,
    /// When hosts ended on their own (EXT-10), shared by every session.
    crashes: Crashes,
    /// The window that owns it (EXT-11): its crashes are that window's.
    window: String,
}

/// When hosts ended on their own, per window (EXT-10, EXT-11).
type Crashes = Arc<Mutex<HashMap<String, std::collections::VecDeque<std::time::Instant>>>>;

/// The exit code of a host its watchdog ended (`ide_plugin_host::watchdog::EXIT_CODE`).
fn ide_plugin_host_watchdog_exit() -> i32 {
    70
}

/// The most refusals waiting to be answered; more are dropped (a flood is not answered).
const MAX_ANSWERS: usize = 1024;

/// The threads that make authority calls (EXT-4.4), and how many may be waiting for one.
///
/// A fixed few, not one per request: the work is I/O against the credential store and the C2
/// broker, both of which serialise internally, so more threads buy nothing -- and a thread per
/// request is a denial of service in itself, which is the thing being fixed here, not a tool to
/// fix it with. The queue is bounded for the same reason: past it, requests are refused rather
/// than piled up, because an extension that is owed ten thousand answers is not helped by the
/// memory holding them.
const AUTHORITY_WORKERS: usize = 4;
const MAX_AUTHORITY_QUEUE: usize = 64;

/// The pool that makes a session's authority calls off its reader thread (EXT-4.4).
struct Workers {
    /// Calls waiting for a worker.
    queue: std::sync::mpsc::SyncSender<AuthorityCall>,
}

impl Workers {
    fn start(
        session: u32,
        shared: Arc<Shared>,
        answers: std::sync::mpsc::SyncSender<String>,
        events: Arc<dyn HostEvents>,
    ) -> Self {
        let (queue, waiting) = std::sync::mpsc::sync_channel::<AuthorityCall>(MAX_AUTHORITY_QUEUE);
        let waiting = Arc::new(Mutex::new(waiting));
        for _ in 0..AUTHORITY_WORKERS {
            let waiting = waiting.clone();
            let shared = shared.clone();
            let answers = answers.clone();
            let events = events.clone();
            // Not joined on retirement, deliberately: a worker is only ever slow because the
            // call it is making is slow, so joining would make closing a window wait on the
            // credential store -- the very wait this moved the call off the reader thread to
            // avoid. What retirement needs is that nothing more is *answered*, and the two
            // checks below give that. The threads themselves end when the session is dropped
            // and the queue with it, which is when the host's process is let go of.
            let _ = std::thread::Builder::new()
                .name(format!("yavin-ext-authority-{session}"))
                .spawn(move || {
                    loop {
                        // Taken under the lock; the call is made outside it, or the pool would
                        // be one worker wearing four hats.
                        let call = {
                            let waiting = held(&waiting);
                            waiting.recv()
                        };
                        let Ok(call) = call else { return };
                        // Retired before it was picked up: the queue is drained, not served.
                        if shared.retired() {
                            continue;
                        }
                        let (answer, told) = shared.run_authority(&call);
                        // And retired while the call was out. The answering thread checks that
                        // the session is still live as well, so this is the first of two gates,
                        // not the only one -- but it is the one that stops the window being
                        // told about a host that is already gone.
                        if shared.retired() {
                            continue;
                        }
                        let _ = answers.try_send(answer);
                        if let Some(denied) = told {
                            events.denied(session, denied);
                        }
                    }
                });
        }
        Self { queue }
    }
}

impl Session {
    /// Hands an allowed authority call to a worker (EXT-4.4), or refuses it if they are all
    /// busy and the queue behind them is full.
    ///
    /// Refusing is the right answer to a flood, and a settled one: the extension is told
    /// `TooManyRequests` and can try again, which is what `MAX_PENDING_PER_EXTENSION` tells it
    /// when the window is the one being asked too much of. The alternative -- an unbounded queue
    /// -- answers every request eventually and holds the memory for all of them meanwhile, which
    /// is how an extension that asks for its secret in a loop takes the host down with it.
    fn dispatch(&self, call: AuthorityCall) {
        let Some(workers) = &self.workers else {
            // No pool (a test that drives `screen` directly): made here, as it used to be.
            let (answer, told) = self.shared.run_authority(&call);
            let _ = self.answers.try_send(answer);
            if let Some(denied) = told {
                self.events.denied(self.session, denied);
            }
            return;
        };
        let (which, id, method) = (call.which, call.extension_id.clone(), call.method.clone());
        let stamps = (
            call.workspace_id.clone(),
            call.host_generation.clone(),
            call.request_id.clone(),
        );
        if workers.queue.try_send(call).is_err() {
            let (answer, _) = self.shared.authority_answer(
                which,
                &id,
                &method,
                (stamps.0.as_ref(), stamps.1.as_ref(), stamps.2.as_ref()),
                Err((
                    Denial::new(
                        "TooManyRequests",
                        format!("Yavin is answering as many {method} requests as it will at once."),
                    ),
                    None,
                )),
            );
            let _ = self.answers.try_send(answer);
        }
    }
}

impl ServerEvents for Session {
    fn message(&self, message: String) {
        if self.shared.retired() {
            return;
        }
        // Parsed once, before anything is decided about it: what kind of frame it is settles
        // whether the budget applies at all (EXT-4.2).
        let Ok(value) = serde_json::from_str::<Value>(&message) else {
            return;
        };
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let whose = value
            .get("extensionId")
            .and_then(Value::as_str)
            .map(str::to_string);
        // A frame that answers something this side set in motion, or that says what became of a
        // load, is never dropped. Their number is bounded by the loads and requests the native
        // side passed on itself, so there is nothing here for an extension to flood with -- and
        // dropping one of them is how a `loaded` went missing and an extension never appeared
        // while its host was busy.
        let correlated = matches!(kind, "loaded" | "unloaded" | "error" | "response" | "ready");
        if !correlated {
            // The extension's own allowance first, then the host's: one extension being noisy
            // is that extension's affair, and the host-wide bound is what keeps the sum of them
            // from costing more than the host may.
            let now = std::time::Instant::now();
            let mine = match &whose {
                Some(id) => held(&self.shared.budgets)
                    .entry(id.clone())
                    .or_insert_with(Budget::for_one_extension)
                    .take(now),
                None => Ok(()),
            };
            let host = held(&self.shared.budget).take(now);
            if let Err(first) = mine.and(host) {
                if first {
                    self.shared
                        .note("MessageBudget", "request", whose.as_deref(), None);
                    self.events.log(
                        self.session,
                        match &whose {
                            Some(id) => format!("({id} sends more than Yavin takes; its messages are being dropped)"),
                            None => "(the extension host sends more than Yavin takes; its messages are being dropped)".to_string(),
                        },
                    );
                }
                if kind == "request" {
                    let answer = json!({
                        "type": "response",
                        "extensionId": value.get("extensionId"),
                        "workspaceId": value.get("workspaceId"),
                        "hostGeneration": value.get("hostGeneration"),
                        "requestId": value.get("requestId"),
                        "ok": false,
                        "error": {"code": "RateLimited", "message": "Too many messages: this request was not passed on."},
                    });
                    let _ = self.answers.try_send(answer.to_string());
                }
                return;
            }
        }
        let screened = self.shared.screen_value(&value);
        // What the sweep inside `screen` owes (EXT-4.1): `screen` cannot send these itself,
        // because the channel to the host is the session's. Sent before this message's own
        // answer, so an extension hears that its old request was given up on before it hears
        // about the new one.
        for owed in std::mem::take(&mut *held(&self.shared.timed_out)) {
            let _ = self.answers.try_send(owed);
        }
        match screened {
            Screened::Pass => self.events.message(self.session, message),
            Screened::Drop => {}
            Screened::Refuse(answer, denied) => {
                let _ = self.answers.try_send(answer);
                if let Some(denied) = denied {
                    self.events.denied(self.session, denied);
                }
            }
            // The answer is not passed on, and the runtime is asked to let the superseded code
            // go (EXT-4.3). Sent down the same channel the refusals use, which is the one thing
            // this side can write to the host without the session's writer.
            Screened::Unload(id) => {
                let unload = json!({
                    "type": "unload",
                    "extensionId": id,
                    "workspaceId": value.get("workspaceId"),
                    "hostGeneration": value.get("hostGeneration"),
                });
                let _ = self.answers.try_send(unload.to_string());
            }
            // Allowed, and answered by a worker (EXT-4.4). The decision has been made; what is
            // left is the call itself, and this thread goes back to reading.
            Screened::Authority(call) => self.dispatch(*call),
        }
    }
    fn log(&self, line: String) {
        let n = self.logged.fetch_add(1, Ordering::Relaxed) as usize;
        let line: String = line.chars().take(MAX_LOG_LINE).collect();
        {
            let mut recent = held(&self.recent);
            if recent.len() == RECENT_LINES {
                recent.pop_front();
            }
            recent.push_back(line.clone());
        }
        if n < MAX_LOG_LINES {
            self.events.log(self.session, line);
        } else if n == MAX_LOG_LINES {
            self.events.log(
                self.session,
                "(the extension host wrote more; the rest is not shown)".into(),
            );
        }
    }
    fn exit(&self, code: Option<i32>, error: Option<String>) {
        if let Ok(mut live) = self.live.lock() {
            // Its end came before it was listed (a host that died at once): remembered, so the
            // listing drops it instead of handing out a host that has already gone.
            if live.0.remove(&self.session).is_none() {
                live.1.insert(self.session);
            }
        }
        // Not stopped, not replaced: it ended on its own (EXT-14: recorded, without what it
        // wrote -- extensions' output is not a diagnostic).
        if !self.shared.retired() {
            let code_name = if code == Some(ide_plugin_host_watchdog_exit()) {
                "HostWatchdog"
            } else {
                "HostCrashed"
            };
            self.shared.note(
                code_name,
                "host",
                None,
                Some(match code {
                    Some(code) => format!("exit code {code}"),
                    None => "no exit code".to_string(),
                }),
            );
            held(&self.crashes)
                .entry(self.window.clone())
                .or_default()
                .push_back(std::time::Instant::now());
        }
        // Whatever it held is let go: nothing it asked waits for an answer.
        held(&self.shared.pending).clear();
        // It wrote more than was passed on: what it wrote last, before its end.
        if self.logged.load(Ordering::Relaxed) as usize > MAX_LOG_LINES {
            let recent: Vec<String> = held(&self.recent).iter().cloned().collect();
            self.events.log(
                self.session,
                format!("(the last {} lines it wrote:)", recent.len()),
            );
            for line in recent {
                self.events.log(self.session, line);
            }
        }
        self.events.exit(self.session, code, error);
    }
}

impl ExtHostSessions {
    pub fn with_spawner(spawn: Spawner) -> ExtHostSessions {
        ExtHostSessions {
            next: AtomicU32::new(0),
            live: Live::default(),
            crashes: Crashes::default(),
            spawn,
            starting: Mutex::new(()),
            pages: Mutex::new(HashMap::new()),
            exiting: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// The pid of every extension host still live (WS-9.2), for the Ports view's kill guard.
    /// The hosts are taken out from under the live lock before any is asked for its id, which
    /// locks that host's own process.
    pub fn pids(&self) -> Vec<u32> {
        let hosts: Vec<Arc<ServerProcess>> = {
            let live = held(&self.live);
            live.0.values().map(|host| host.process.clone()).collect()
        };
        hosts.iter().filter_map(|host| host.id()).collect()
    }

    /// The owner a window is now: its label and its current page (EXT-11).
    pub fn owner_of(&self, window: &str) -> HostOwner {
        HostOwner {
            window: window.to_string(),
            page: held(&self.pages).get(window).copied().unwrap_or(0),
        }
    }

    /// `window` loaded a page: a new page generation, and what the old page started ends.
    pub fn page_loaded(&self, window: &str) {
        *held(&self.pages).entry(window.to_string()).or_insert(0) += 1;
        self.stop_window(window);
    }

    /// `window` closed: its hosts end, and it is forgotten.
    pub fn window_closed(&self, window: &str) {
        self.stop_window(window);
        held(&self.pages).remove(window);
        held(&self.crashes).remove(window);
    }

    /// Hosts of `window` running and not retired: one at most (EXT-08, per window: EXT-11).
    #[cfg(test)]
    pub fn running_hosts_of(&self, window: &str) -> usize {
        held(&self.live)
            .0
            .values()
            .filter(|host| !host.shared.retired() && host.owner.window == window)
            .count()
    }

    /// Hosts running and not retired, every window's.
    #[cfg(test)]
    pub fn running_hosts(&self) -> usize {
        held(&self.live)
            .0
            .values()
            .filter(|host| !host.shared.retired())
            .count()
    }

    /// Starts `program` as a host whose extensions `authority` decides for, with the default
    /// resources (tests; the application starts hosts with the user's, `start_with`).
    #[cfg(test)]
    pub fn start(
        &self,
        program: &Path,
        events: Arc<dyn HostEvents>,
        authority: Arc<dyn HostAuthority>,
    ) -> Result<u32, String> {
        self.start_with(program, HostResources::default(), events, authority)
    }

    /// `start`, with `resources` (tests: the test window's).
    #[cfg(test)]
    pub fn start_with(
        &self,
        program: &Path,
        resources: HostResources,
        events: Arc<dyn HostEvents>,
        authority: Arc<dyn HostAuthority>,
    ) -> Result<u32, String> {
        self.start_for(&test_owner(), None, program, resources, events, authority)
    }

    /// Starts a host owned by `owner`, in `workspace`, with `resources` (bounded here) -- in
    /// its sandbox, or not at all. Only `owner`'s other hosts are retired (EXT-11).
    pub fn start_for(
        &self,
        owner: &HostOwner,
        workspace: Option<String>,
        program: &Path,
        resources: HostResources,
        events: Arc<dyn HostEvents>,
        authority: Arc<dyn HostAuthority>,
    ) -> Result<u32, String> {
        let resources = resources.bounded();
        let _one = held(&self.starting);
        if self.exiting.load(Ordering::SeqCst) {
            return Err("HostStopped: Yavin is exiting; no extension host starts.".into());
        }
        // A start the window's previous page asked for is not the new page's (EXT-11).
        if self.owner_of(&owner.window) != *owner {
            return Err(
                "NotOwner: this window has loaded again since; the extension host was not started."
                    .into(),
            );
        }
        // A host that keeps ending on its own is not started again at once (EXT-10) -- per
        // window: one window's crash loop does not hold another's extensions off (EXT-11).
        {
            let now = std::time::Instant::now();
            let mut all = held(&self.crashes);
            let crashes = all.entry(owner.window.clone()).or_default();
            while crashes
                .front()
                .is_some_and(|at| now.duration_since(*at) >= CRASH_WINDOW)
            {
                crashes.pop_front();
            }
            if crashes.len() >= MAX_CRASHES {
                let wait = CRASH_WINDOW.saturating_sub(now.duration_since(crashes[0]));
                let mut event = Event::new("HostCrashedRepeatedly", "host");
                event.window = Some(owner.window.clone());
                authority.note(event);
                return Err(format!(
                    "HostCrashedRepeatedly: the extension host ended unexpectedly {MAX_CRASHES} times within a minute; it can start again in {} s.",
                    wait.as_secs().max(1)
                ));
            }
        }
        let session = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        // One host at a time per window (EXT-08, EXT-11): the owner's every other is retired --
        // not heard, not spoken to, ended -- before this one exists, whether or not the window
        // stopped it. Other windows' hosts are not touched.
        self.retire_where(|host| host.owner.window == owner.window);
        let shared = Arc::new(Shared::with(authority.clone(), resources.clone()));
        *held(&shared.owner) = Some((owner.window.clone(), session));
        // Refusals are answered on a thread of their own: the thread reading the host's output
        // never waits to write its input (with both pipes full, that would deadlock). It ends
        // with the session (its `Session`, holding the sender, goes with the process).
        let (answers, queue) = std::sync::mpsc::sync_channel::<String>(MAX_ANSWERS);
        let live = self.live.clone();
        std::thread::spawn(move || {
            for answer in queue {
                let process = live
                    .lock()
                    .ok()
                    .and_then(|live| live.0.get(&session).map(|host| host.process.clone()));
                if let Some(process) = process {
                    let _ = process.send(&answer);
                }
            }
        });
        // In its sandbox (EXT-10), or not at all: there is no unsandboxed fallback.
        let process = (self.spawn)(
            program,
            &resources.policy(),
            Arc::new(Session {
                session,
                live: self.live.clone(),
                workers: Some(Workers::start(
                    session,
                    shared.clone(),
                    answers.clone(),
                    events.clone(),
                )),
                events,
                logged: AtomicU32::new(0),
                recent: Mutex::new(std::collections::VecDeque::with_capacity(RECENT_LINES)),
                shared: shared.clone(),
                answers,
                crashes: self.crashes.clone(),
                window: owner.window.clone(),
            }),
        )
        .map_err(|why| {
            let why = if why.starts_with("SandboxUnavailable:") {
                why
            } else {
                format!("HostFailed: {why}")
            };
            shared.note(code_of(&why), "host", None, Some(why.clone()));
            why
        })?;
        let process = Arc::new(process);
        // Listed now that it has started -- unless its end was reported first (WS-1.2), in
        // which case there is nothing to list and the caller is told it did not start. Its exit
        // has already been recorded as a crash, by the callback that got in first.
        {
            let mut live = self.live.lock().map_err(|e| e.to_string())?;
            if live.1.remove(&session) {
                drop(live);
                process.stop();
                return Err("HostStopped: the extension host ended as soon as it started.".into());
            }
            live.0.insert(
                session,
                Host {
                    process,
                    shared,
                    owner: owner.clone(),
                    workspace,
                },
            );
        }
        Ok(session)
    }

    fn live(&self, session: u32) -> Result<Host, String> {
        self.live
            .lock()
            .map_err(|e| e.to_string())?
            .0
            .get(&session)
            .cloned()
            .ok_or_else(|| "HostStopped: The extension host has stopped.".to_string())
    }

    /// Retires every live host `which` picks: marked first (nothing more of it is heard),
    /// then ended. Idempotent.
    fn retire_where(&self, which: impl Fn(&Host) -> bool) {
        let picked: Vec<Host> = match self.live.lock() {
            Ok(live) => live
                .0
                .values()
                .filter(|host| which(host))
                .cloned()
                .collect(),
            Err(_) => return,
        };
        for host in picked {
            host.shared.retired.store(true, Ordering::SeqCst);
            host.process.stop();
        }
    }

    /// `session`, if `owner` owns it; another window's (or an earlier page's) is not its to
    /// speak to or stop (EXT-11).
    fn owned(&self, owner: &HostOwner, session: u32) -> Result<Host, String> {
        let host = self.live(session)?;
        if host.owner != *owner {
            return Err("NotOwner: this extension host belongs to another window.".into());
        }
        Ok(host)
    }

    /// Test only: marks `session` retired without ending it -- a host that outlives its
    /// replacement, for the tests to try to speak through.
    #[cfg(test)]
    pub fn retire_but_keep_running(&self, session: u32) {
        if let Ok(host) = self.live(session) {
            host.shared.retired.store(true, Ordering::SeqCst);
        }
    }

    /// Sends one protocol message, checked (EXT-07, EXT-08); a `load` gets its extension's code
    /// from the copy the authority names for it (and the entry point its manifest names).
    #[cfg(test)]
    pub fn send(&self, session: u32, message: &str) -> Result<(), String> {
        self.send_as(&test_owner(), session, message)
    }

    /// `send`, as `owner`: only to a host it owns (EXT-11).
    pub fn send_as(&self, owner: &HostOwner, session: u32, message: &str) -> Result<(), String> {
        let host = self.owned(owner, session)?;
        if host.shared.retired() {
            return Err(
                "HostRetired: this extension host was replaced or stopped; it takes no more messages."
                    .into(),
            );
        }
        let prepared = prepare(&host.shared, message).inspect_err(|why| {
            let code = code_of(why);
            if matches!(
                code,
                "DependencyNotLoaded"
                    | "DependencyUnavailable"
                    | "IncompatibleApi"
                    | "InvalidManifest"
                    | "ExtensionDisabled"
                    | "TrustRequired"
                    | "PermissionDenied"
                    | "SafeMode"
                    | "WorkspaceChanged"
            ) {
                let value: Value = serde_json::from_str(message).unwrap_or_default();
                let id = value.get("extensionId").and_then(Value::as_str);
                let phase = match value.get("type").and_then(Value::as_str) {
                    Some("load") => "load",
                    Some("event") => "event",
                    _ => "request",
                };
                host.shared.note(code, phase, id, Some(why.clone()));
            }
        })?;
        host.process
            .send(&prepared)
            .map_err(|why| format!("HostStopped: {why}"))
    }

    /// The host process's id, while it runs (the real-host tests watch the process).
    #[cfg(test)]
    pub fn process_id(&self, session: u32) -> Option<u32> {
        self.live(session).ok().and_then(|host| host.process.id())
    }

    /// Ends a host and everything it started (its exit is still reported); nothing more of it
    /// is heard meanwhile.
    #[cfg(test)]
    pub fn stop(&self, session: u32) {
        let _ = self.stop_as(&test_owner(), session);
    }

    /// `stop`, as `owner`: only a host it owns (EXT-11).
    pub fn stop_as(&self, owner: &HostOwner, session: u32) -> Result<(), String> {
        let host = self.owned(owner, session)?;
        host.shared.retired.store(true, Ordering::SeqCst);
        host.process.stop();
        Ok(())
    }

    /// Ends every host of `window`, whatever its page: its page reloaded or it closed.
    pub fn stop_window(&self, window: &str) {
        self.retire_where(|host| host.owner.window == window);
    }

    /// `window` entered `workspace` (EXT-11): its hosts end -- an extension of A never runs on
    /// in B (IDE-08) -- and so does any other window's host started in another workspace than
    /// `workspace`: Yavin's native workspace is one for the whole application, so such a host
    /// has lost its own. Other windows' hosts in `workspace` carry on.
    pub fn workspace_entered(&self, window: &str, workspace: Option<&str>) {
        self.retire_where(|host| {
            host.owner.window == window || host.workspace.as_deref() != workspace
        });
    }

    /// Ends every host of every window: Yavin is exiting. No host starts after it -- a start
    /// under way finishes first (the start lock), and is ended here with the rest (EXT-11).
    pub fn stop_all(&self) {
        let _one = held(&self.starting);
        self.exiting.store(true, Ordering::SeqCst);
        let all: Vec<_> = match self.live.lock() {
            Ok(mut live) => live.0.drain().map(|(_, host)| host).collect(),
            Err(_) => return,
        };
        for host in all {
            host.shared.retired.store(true, Ordering::SeqCst);
            host.process.stop();
        }
    }
}

/// `Code: message`, as the window maps errors.
fn refused(denial: Denial) -> String {
    format!("{}: {}", denial.code, denial.message)
}

/// A message from the window, checked and completed (EXT-07): a `load` gets the code of the
/// copy the authority names, recorded as what that extension is in this host; an event, and a
/// call into an extension, must be allowed for it now; the rest goes as it is.
fn prepare(shared: &Shared, message: &str) -> Result<String, String> {
    if message.len() > MAX_MESSAGE {
        return Err(format!(
            "MessageTooLarge: {} bytes (the limit is {MAX_MESSAGE}).",
            message.len()
        ));
    }
    let mut value: Value =
        serde_json::from_str(message).map_err(|e| format!("MalformedMessage: {e}"))?;
    let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
    let id = value
        .get("extensionId")
        .and_then(Value::as_str)
        .map(str::to_string);
    // The session's identity is its first `init`'s; every other message must carry it.
    if kind == "init" {
        let mut identity = held(&shared.identity);
        if identity.is_none() {
            if let (Some(workspace), Some(generation)) = (
                value.get("workspaceId").and_then(Value::as_str),
                value.get("hostGeneration").and_then(Value::as_u64),
            ) {
                *identity = Some((workspace.to_string(), generation));
            }
        }
        drop(identity);
        // Its limits are Yavin's (EXT-10): what the window asked, never past the resources.
        let limits = shared.resources.limits(value.get("limits"));
        let object = value.as_object_mut().ok_or("MalformedMessage")?;
        object.insert("limits".into(), limits);
        return Ok(value.to_string());
    } else if !shared.stamped_here(&value) {
        return Err(
            "StaleGeneration: this message is for another workspace or host generation.".into(),
        );
    }
    match (kind, id) {
        ("load", Some(id)) => {
            let copy = shared.authority.copy_of(&id)?;
            // A dependency with code runs first, in this same host (EXT-12): loaded here, at a
            // version in range -- never another window's or session's (EXT-11).
            for need in copy.requires.iter().filter(|need| need.code) {
                let loaded = shared.loaded(&need.id).and_then(|dependency| {
                    semver::Version::parse(&dependency.version)
                        .ok()
                        .filter(|v| need.range.matches(v))
                });
                if loaded.is_none() {
                    return Err(format!(
                        "DependencyNotLoaded: {id} needs {} {}, which this host has not loaded; it loads first.",
                        need.id, need.range.text
                    ));
                }
            }
            let folder = Path::new(&copy.folder);
            // What is read here is what runs, so it is what is checked (EXT-17). The copy's
            // folder was checked a moment ago, by whoever answered `copy_of`; these are the
            // bytes in hand, and they are measured as they stand before any of them is code.
            let mut read: std::collections::BTreeMap<String, Vec<u8>> =
                std::collections::BTreeMap::new();
            let mut skipped: Vec<crate::extensions::Skipped> = Vec::new();
            let (code, modules, main) = if copy.runtime.is_some() {
                // A VS Code extension (EXT-25): its entry point and the modules it may
                // `require`, all from its verified copy.
                let main = copy.main.replace('\\', "/");
                let (mut modules, not_loaded) = read_modules(folder)?;
                skipped = not_loaded;
                modules.remove(&main); // sent once, as the code
                let code = read_vscode_main(folder, &copy.main)?;
                for (path, text) in std::iter::once((&main, &code)).chain(modules.iter()) {
                    read.insert(path.clone(), text.as_bytes().to_vec());
                }
                (code, Some(modules), Some(main))
            } else {
                let code = read_main(folder, &copy.main)?;
                read.insert(copy.main.replace('\\', "/"), code.as_bytes().to_vec());
                (code, None, None)
            };
            verify_read(&copy, folder, &read)?;
            let object = value.as_object_mut().ok_or("MalformedMessage")?;
            object.insert("code".into(), Value::String(code));
            if let (Some(runtime), Some(modules), Some(main)) = (&copy.runtime, modules, main) {
                object.insert("modules".into(), json!(modules));
                object.insert("main".into(), Value::String(main));
                object.insert("vscode".into(), runtime.clone());
            }
            object.insert("extensionPath".into(), Value::String(copy.folder.clone()));
            // What was not loaded, said where someone can see it (EXT-7.2). The load still
            // succeeds -- a skipped module is not a refusal -- but a `require()` that fails later
            // in the host had nothing anywhere naming the file, which made it unexplainable.
            if !skipped.is_empty() {
                // One record naming them all, not one each. The store coalesces by code and
                // extension, so one-per-file became a single record with `count: 2` that kept
                // only the last path -- which is the opposite of the point: the window is meant
                // to be able to show which files, and a count of two names neither.
                let named = skipped
                    .iter()
                    .map(|file| format!("{} ({})", file.path, file.reason))
                    .collect::<Vec<_>>()
                    .join(", ");
                shared.note(
                    "ModuleSkipped",
                    "load",
                    Some(&id),
                    Some(format!(
                        "{} of its files were not loaded: {named}",
                        skipped.len()
                    )),
                );
                // And in the load itself, so the host can match a `require()` failure to it.
                object.insert(
                    "skipped".into(),
                    json!(skipped
                        .iter()
                        .map(|file| json!({ "path": file.path, "reason": file.reason }))
                        .collect::<Vec<_>>()),
                );
            }
            // A name for this load, carried out and echoed back (EXT-4.3). Without one, every
            // answer was matched by extension id alone -- so a reload racing an update had the
            // first load's `loaded` register the second load's copy, or the first's failure
            // erase the second's entry and the extension never appear at all.
            let token = next_load_token();
            let object = value.as_object_mut().ok_or("MalformedMessage")?;
            object.insert("loadToken".into(), Value::String(token.clone()));
            // A load already in flight for this extension is superseded by this one, and its
            // answer -- if it ever comes -- is an answer about code that is still running.
            shared.supersede(&id);
            // What it is once the host says it loaded it (`Shared::screen`): a load that fails
            // leaves the host, and this, as they were.
            held(&shared.loading).insert((id, token), copy);
            Ok(value.to_string())
        }
        ("load", None) => Err("MalformedMessage: a load names its extension".into()),
        ("unload", Some(id)) => {
            held(&shared.loaded).remove(&id);
            held(&shared.loading).retain(|(of, _), _| of != &id);
            held(&shared.unloading).insert(id);
            Ok(message.to_string())
        }
        ("event", Some(id)) => {
            let event = value.get("event").and_then(Value::as_str).unwrap_or("");
            match need_of_event(event) {
                // Its configuration: only while its code may act at all.
                Need::Nothing => {
                    if let Some(copy) = shared.loaded(&id) {
                        shared.authority.allow(&copy, None).map_err(refused)?;
                    }
                    Ok(message.to_string())
                }
                Need::Capability(capability) => {
                    let copy = shared
                        .loaded(&id)
                        .ok_or_else(|| format!("NotLoaded: {id} is not loaded in this host."))?;
                    shared
                        .authority
                        .allow(&copy, Some(&capability))
                        .map_err(refused)?;
                    Ok(message.to_string())
                }
                Need::Invalid(why) => Err(format!("InvalidRequest: {why}")),
                _ => Err(format!("InvalidRequest: \"{event}\" is not an event.")),
            }
        }
        // A call into an extension's code: only one this session loaded (EXT-08: refused here,
        // at once, not left to a host answer), and only while it may run -- its deactivation
        // always may (it lets the extension let go).
        ("request", Some(id)) => {
            let method = value.get("method").and_then(Value::as_str).unwrap_or("");
            let copy = shared
                .loaded(&id)
                .ok_or_else(|| format!("NotLoaded: {id} is not loaded in this host."))?;
            if method != "deactivate" {
                shared.authority.allow(&copy, None).map_err(refused)?;
            }
            Ok(message.to_string())
        }
        // An answer to an extension's request: only to one this session loaded, and only to a
        // request it passed to the window and is still waiting on. It is no longer waiting.
        ("response", Some(id)) if shared.loaded(&id).is_none() => {
            Err(format!("NotLoaded: {id} is not loaded in this host."))
        }
        ("response", Some(id)) => {
            let Some(capability) = held(&shared.pending).remove(&(id.clone(), request_key(&value)))
            else {
                return Err(format!(
                    "NotPending: {id} is not waiting for an answer to this request."
                ));
            };
            // What the request needed, checked again now (EXT-16): revoked, disabled, replaced
            // or untrusted since it was passed on, the extension gets the refusal -- not the
            // answer. (What the window did for it is done; what it found is not delivered.)
            let copy = shared
                .loaded(&id)
                .ok_or_else(|| format!("NotLoaded: {id} is not loaded in this host."))?;
            match shared
                .authority
                .allow(&copy, capability.capability.as_deref())
            {
                Ok(()) => Ok(message.to_string()),
                Err(denial) => {
                    shared.note(
                        denial.code,
                        "request",
                        Some(&id),
                        Some("an answer withheld: no longer allowed".into()),
                    );
                    let object = value.as_object_mut().ok_or("MalformedMessage")?;
                    object.remove("result");
                    object.insert("ok".into(), Value::Bool(false));
                    object.insert(
                        "error".into(),
                        json!({"code": denial.code, "message": denial.message}),
                    );
                    Ok(value.to_string())
                }
            }
        }
        _ => Ok(message.to_string()),
    }
}

/// The application's authority (EXT-07): Workspace Trust and the extension inventory, both
/// native, asked every time.
struct AppAuthority {
    app: AppHandle,
    /// The workspace its host was started in (EXT-11): its code may act only while that is
    /// still the workspace.
    workspace: Option<String>,
}

/// The workspace Yavin has open now, as a host is bound to it.
fn current_workspace(app: &AppHandle) -> Option<String> {
    let state = app.state::<Workspace>();
    let open = state.0.lock().ok()?;
    open.as_ref()
        .map(|manager| manager.root().display().to_string())
}

/// Whether a host started in `bound` may act while Yavin has `now` open (EXT-11).
fn still_in(bound: Option<&str>, now: Option<&str>) -> Result<(), Denial> {
    if bound != now {
        return Err(Denial::new(
            "WorkspaceChanged",
            "This extension host was started for another workspace.",
        ));
    }
    Ok(())
}

impl AppAuthority {
    /// This host still belongs to the workspace Yavin has open. Always required: a host from a
    /// folder that is no longer open has no business acting, trusted or not.
    fn in_workspace(&self) -> Result<(), Denial> {
        still_in(
            self.workspace.as_deref(),
            current_workspace(&self.app).as_deref(),
        )
    }

    /// Whether the folder itself is trusted.
    fn folder_trusted(&self) -> Result<(), Denial> {
        require_trust(
            &self.app,
            &self.app.state::<Workspace>(),
            &self.app.state::<Trust>(),
        )
        .map_err(|why| Denial::new("TrustRequired", why))
    }

    /// The gate for everything an extension's code does: in this workspace, and either the
    /// folder is trusted or this very copy's manifest declares `untrustedWorkspaces`
    /// (FEXT-4.3). The declaration is read from the inventory's copy of the manifest, never
    /// from the window.
    fn may_act(&self, untrusted_workspaces: bool) -> Result<(), Denial> {
        self.in_workspace()?;
        if untrusted_workspaces {
            return Ok(());
        }
        self.folder_trusted()
    }

    /// The gate for everything an extension's code may *not* do in limited mode, whatever it
    /// declares: reach a secret, run a program, call a contained server. A declaration is its
    /// author's word that reading this folder's files is safe, which is not the same as being
    /// handed the user's credentials in it.
    fn trusted(&self) -> Result<(), Denial> {
        self.in_workspace()?;
        self.folder_trusted()
    }
}

impl HostAuthority for AppAuthority {
    fn copy_of(&self, id: &str) -> Result<HostCopy, String> {
        self.in_workspace().map_err(refused)?;
        // The copy first, because only its own manifest says whether it may load here at all
        // (FEXT-4.3) -- and it is the native inventory's manifest, not the window's claim.
        let copy = self.app.state::<ExtensionService>().host_copy(id)?;
        self.may_act(copy.untrusted_workspaces).map_err(refused)?;
        Ok(copy)
    }
    fn note(&self, event: Event) {
        self.app
            .state::<ExtensionService>()
            .diagnostics()
            .record(event);
    }
    fn secret(&self, copy: &HostCopy, method: &str, params: &Value) -> Result<Value, Denial> {
        self.trusted()?;
        self.app
            .state::<ExtensionService>()
            .secret(copy, self.workspace.as_deref(), method, params)
    }
    fn run_filter(&self, copy: &HostCopy, params: &Value) -> Result<Value, Denial> {
        // Trust is necessary (as for every class), but the grant, not trust, is the consent.
        self.trusted()?;
        self.app
            .state::<crate::process_capability::ProcessCapability>()
            .run_filter(copy, self.workspace.as_deref(), params)
    }
    fn call_server(&self, copy: &HostCopy, params: &Value) -> Result<Value, Denial> {
        // Trust is necessary, but the C2 grant (consent) is the gate. The workspace is native.
        self.trusted()?;
        crate::c2_capability::call_server(
            &self.app.state::<ide_workspace::c2::C2Authority>(),
            copy,
            self.workspace.as_deref(),
            params,
        )
    }
    fn allow(&self, copy: &HostCopy, capability: Option<&str>) -> Result<(), Denial> {
        // Limited mode (FEXT-4.3): a copy that declares `untrustedWorkspaces` may act here, and
        // its grants still decide what it may do. Everything else needs the folder trusted.
        self.may_act(copy.untrusted_workspaces)?;
        self.app
            .state::<ExtensionService>()
            .authorize(copy, capability)
    }
    fn revision(&self) -> u64 {
        self.app.state::<ExtensionService>().grants_revision()
    }
}

// --- The window's commands -------------------------------------------------------------------

#[derive(Clone, Serialize)]
struct Message {
    session: u32,
    message: String,
}

#[derive(Clone, Serialize)]
struct Log {
    session: u32,
    line: String,
}

#[derive(Clone, Serialize)]
struct DeniedEvent {
    session: u32,
    #[serde(flatten)]
    denied: Denied,
}

#[derive(Clone, Serialize)]
struct Exit {
    session: u32,
    code: Option<i32>,
    error: Option<String>,
}

/// Events to the window that owns the host -- that window alone (EXT-11), never broadcast:
/// `ext-host-message`, `ext-host-log` (its stderr), `ext-host-denied` (a refused request,
/// EXT-07), `ext-host-exit`, by session.
struct Emitting {
    app: AppHandle,
    window: String,
}

impl HostEvents for Emitting {
    fn message(&self, session: u32, message: String) {
        let _ = self.app.emit_to(
            self.window.as_str(),
            "ext-host-message",
            Message { session, message },
        );
    }
    fn log(&self, session: u32, line: String) {
        let _ = self
            .app
            .emit_to(self.window.as_str(), "ext-host-log", Log { session, line });
    }
    fn denied(&self, session: u32, denied: Denied) {
        let _ = self.app.emit_to(
            self.window.as_str(),
            "ext-host-denied",
            DeniedEvent { session, denied },
        );
    }
    fn exit(&self, session: u32, code: Option<i32>, error: Option<String>) {
        let _ = self.app.emit_to(
            self.window.as_str(),
            "ext-host-exit",
            Exit {
                session,
                code,
                error,
            },
        );
    }
}

/// Starts an extension host. Its messages arrive as `ext-host-message`, its end as
/// `ext-host-exit`. The renderer then sends `init`.
#[tauri::command]
pub async fn ext_host_start(
    app: AppHandle,
    webview: tauri::Webview,
    state: State<'_, Workspace>,
    trust: State<'_, Trust>,
    sessions: State<'_, ExtHostSessions>,
    resources: Option<HostResources>,
) -> Result<u32, String> {
    // Not gated on trust (FEXT-4.3): a host in an untrusted folder is an empty sandbox until
    // something is loaded into it, and the gate that matters is per extension -- `copy_of`
    // refuses a load for every copy whose manifest does not declare `untrustedWorkspaces`, and
    // `allow` refuses its every request. Refusing the host itself made limited mode impossible
    // while protecting nothing the per-copy gates do not.
    //
    // `trust` stays a parameter: the command's permission and its arguments are part of the
    // conformance test's surface, and the next thing to need it should not have to re-add it.
    let _ = (&trust, &state);
    let program = host_program(&app)?;
    // Its owner is the window that asked, as Tauri says it (EXT-11); its workspace is
    // Yavin's now.
    let owner = sessions.owner_of(webview.label());
    let workspace = current_workspace(&app);
    // The user's settings, as the window sends them -- bounded natively (`start_for`).
    sessions.start_for(
        &owner,
        workspace.clone(),
        &program,
        resources.unwrap_or_default(),
        Arc::new(Emitting {
            app: app.clone(),
            window: owner.window.clone(),
        }),
        Arc::new(AppAuthority {
            app: app.clone(),
            workspace,
        }),
    )
}

/// Sends one protocol message to a host of the calling window (framing is added by the
/// process host).
#[tauri::command(async)]
pub fn ext_host_send(
    webview: tauri::Webview,
    sessions: State<'_, ExtHostSessions>,
    session: u32,
    message: String,
) -> Result<(), String> {
    sessions.send_as(&sessions.owner_of(webview.label()), session, &message)
}

/// Ends a host of the calling window and everything it started.
#[tauri::command(async)]
pub fn ext_host_stop(
    webview: tauri::Webview,
    sessions: State<'_, ExtHostSessions>,
    session: u32,
) -> Result<(), String> {
    sessions.stop_as(&sessions.owner_of(webview.label()), session)
}

/// Ends every host of every window: Yavin is exiting.
pub fn stop_all(sessions: &ExtHostSessions) {
    sessions.stop_all();
}

/// Ends the calling window's hosts (an earlier page's left running) -- no other window's.
#[tauri::command(async)]
pub fn ext_host_stop_all(
    webview: tauri::Webview,
    sessions: State<'_, ExtHostSessions>,
) -> Result<(), String> {
    sessions.stop_window(webview.label());
    Ok(())
}

/// The application's authority without Tauri, for tests: the real inventory, and Workspace
/// Trust as a switch.
#[cfg(test)]
pub struct ServiceAuthority {
    pub service: Arc<ExtensionService>,
    pub trusted: std::sync::atomic::AtomicBool,
    /// The workspace its host was started in (EXT-13: a workspace secret's).
    pub workspace: Mutex<Option<String>>,
    /// EXT-33 E4: the C1 process capability this authority routes `process.runFilter` to, when a
    /// test wired one. `None` uses the trait's default-deny.
    pub process: Option<Arc<crate::process_capability::ProcessCapability>>,
    /// EXT-33 E5: the C2 authority this authority routes `process.callServer` to, when a test wired
    /// one. `None` uses the trait's default-deny.
    pub c2: Option<Arc<ide_workspace::c2::C2Authority>>,
}

#[cfg(test)]
impl ServiceAuthority {
    pub fn new(service: Arc<ExtensionService>) -> Arc<ServiceAuthority> {
        Self::with(service, None, None)
    }

    /// A service authority wiring an optional C1 capability and C2 authority (EXT-33 E4/E5 tests).
    pub fn with(
        service: Arc<ExtensionService>,
        process: Option<Arc<crate::process_capability::ProcessCapability>>,
        c2: Option<Arc<ide_workspace::c2::C2Authority>>,
    ) -> Arc<ServiceAuthority> {
        Arc::new(ServiceAuthority {
            service,
            trusted: std::sync::atomic::AtomicBool::new(true),
            workspace: Mutex::new(None),
            process,
            c2,
        })
    }
    fn trusted(&self) -> Result<(), Denial> {
        if self.trusted.load(Ordering::SeqCst) {
            Ok(())
        } else {
            Err(Denial::new("TrustRequired", "This folder is not trusted."))
        }
    }

    /// Limited mode (FEXT-4.3), exactly as `AppAuthority::may_act` decides it: a copy whose
    /// manifest declares `untrustedWorkspaces` may act in an untrusted folder. Kept in step
    /// with the real authority on purpose -- a test authority that gates differently is a test
    /// that proves nothing about what ships.
    fn may_act(&self, untrusted_workspaces: bool) -> Result<(), Denial> {
        if untrusted_workspaces {
            return Ok(());
        }
        self.trusted()
    }
}

#[cfg(test)]
impl HostAuthority for ServiceAuthority {
    fn copy_of(&self, id: &str) -> Result<HostCopy, String> {
        let copy = self.service.host_copy(id)?;
        self.may_act(copy.untrusted_workspaces).map_err(refused)?;
        Ok(copy)
    }
    fn note(&self, event: Event) {
        self.service.diagnostics().record(event);
    }
    fn secret(&self, copy: &HostCopy, method: &str, params: &Value) -> Result<Value, Denial> {
        self.trusted()?;
        let workspace = held(&self.workspace).clone();
        self.service
            .secret(copy, workspace.as_deref(), method, params)
    }
    fn run_filter(&self, copy: &HostCopy, params: &Value) -> Result<Value, Denial> {
        self.trusted()?;
        match &self.process {
            Some(process) => {
                let workspace = held(&self.workspace).clone();
                process.run_filter(copy, workspace.as_deref(), params)
            }
            None => Err(Denial::new(
                "UnsupportedApi",
                "running filters is not available here.",
            )),
        }
    }
    fn call_server(&self, copy: &HostCopy, params: &Value) -> Result<Value, Denial> {
        self.trusted()?;
        match &self.c2 {
            Some(c2) => {
                let workspace = held(&self.workspace).clone();
                crate::c2_capability::call_server(c2, copy, workspace.as_deref(), params)
            }
            None => Err(Denial::new(
                "UnsupportedApi",
                "contained servers are not available here.",
            )),
        }
    }
    fn allow(&self, copy: &HostCopy, capability: Option<&str>) -> Result<(), Denial> {
        self.may_act(copy.untrusted_workspaces)?;
        self.service.authorize(copy, capability)
    }
    fn revision(&self) -> u64 {
        self.service.grants_revision()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy_at(folder: &Path, files_sha256: Option<String>) -> HostCopy {
        HostCopy {
            id: "acme.hello".into(),
            folder: folder.to_string_lossy().into_owned(),
            main: "extension.js".into(),
            version: "1.0.0".into(),
            sha256: None,
            stored: None,
            requested: Default::default(),
            origin: "installed".into(),
            requires: Vec::new(),
            runtime: None,
            files_sha256,
            untrusted_workspaces: false,
        }
    }

    /// The code that runs is checked as it was read (EXT-17): a file replaced between the
    /// folder's check and the read is not loaded, and a development copy is left alone.
    #[test]
    fn code_read_from_a_changed_copy_does_not_load() {
        let dir = std::env::temp_dir().join(format!("yavin-verify-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = crate::test_scratch::Scratch::new(dir);
        std::fs::write(dir.join("extension.js"), "installed").unwrap();
        let installed = crate::extension_package::tree_digest(&dir).unwrap();

        // Read as installed: it loads.
        let mut read = BTreeMap::new();
        read.insert("extension.js".to_string(), b"installed".to_vec());
        let copy = copy_at(&dir, Some(installed.clone()));
        assert!(verify_read(&copy, &dir, &read).is_ok());

        // Someone else's bytes, from the same folder: refused, and the reason says so.
        let mut swapped = BTreeMap::new();
        swapped.insert("extension.js".to_string(), b"swapped!!".to_vec());
        let why = verify_read(&copy, &dir, &swapped).unwrap_err();
        assert!(why.starts_with("IntegrityFailed:"), "{why}");
        assert!(why.contains("acme.hello"), "{why}");

        // The installed bytes still load after the file itself has been replaced: what was read
        // is what is checked, and what is checked is what runs.
        std::fs::write(dir.join("extension.js"), b"swapped!!").unwrap();
        assert!(verify_read(&copy, &dir, &read).is_ok());
        assert!(verify_read(&copy, &dir, &swapped).is_err());

        // A development copy is bound to nothing: its files are meant to change.
        let development = copy_at(&dir, None);
        assert!(verify_read(&development, &dir, &swapped).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A host's stderr reaches the window, bounded: at most `MAX_LOG_LINES` lines, each cut to
    /// `MAX_LOG_LINE` characters, then one notice -- never more (EXT-05).
    #[test]
    fn a_hosts_stderr_is_passed_on_bounded() {
        #[derive(Default)]
        struct Seen(Mutex<Vec<(u32, String)>>);
        impl HostEvents for Seen {
            fn message(&self, _: u32, _: String) {}
            fn exit(&self, _: u32, _: Option<i32>, _: Option<String>) {}
            fn log(&self, session: u32, line: String) {
                self.0.lock().unwrap().push((session, line));
            }
        }
        let seen = Arc::new(Seen::default());
        let session = Session {
            workers: None,
            session: 7,
            live: Live::default(),
            events: seen.clone(),
            logged: AtomicU32::new(0),
            recent: Mutex::new(std::collections::VecDeque::new()),
            shared: Arc::new(Shared::new(ServiceAuthority::new(Arc::new(
                ExtensionService::default(),
            )))),
            answers: std::sync::mpsc::sync_channel(1).0,
            crashes: Crashes::default(),
            window: "main".into(),
        };
        session.log("x".repeat(MAX_LOG_LINE + 50));
        for n in 0..(MAX_LOG_LINES + 20) {
            session.log(format!("line {n}"));
        }
        {
            let lines = seen.0.lock().unwrap();
            assert_eq!(lines.len(), MAX_LOG_LINES + 1);
            assert!(lines.iter().all(|(s, _)| *s == 7));
            assert_eq!(lines[0].1.chars().count(), MAX_LOG_LINE);
            assert!(lines.last().unwrap().1.contains("the rest is not shown"));
        }
        // At its end, what it wrote last (EXT-08): the latest lines, bounded.
        session.exit(Some(1), None);
        let lines = seen.0.lock().unwrap();
        let tail: Vec<&str> = lines[MAX_LOG_LINES + 1..]
            .iter()
            .map(|(_, l)| l.as_str())
            .collect();
        assert_eq!(tail.len(), RECENT_LINES + 1, "{tail:?}");
        assert!(tail[0].contains("the last 20 lines"));
        assert_eq!(
            tail[1],
            format!("line {}", MAX_LOG_LINES + 20 - RECENT_LINES)
        );
        assert_eq!(
            *tail.last().unwrap(),
            format!("line {}", MAX_LOG_LINES + 19)
        );
    }

    #[test]
    fn a_packaged_build_looks_only_in_its_resources() {
        let found = host_candidates(
            None,
            false,
            Some(Path::new("C:/Program Files/Yavin IDE/yavin-ide.exe")),
            Some(Path::new("C:/Program Files/Yavin IDE")),
            Path::new("C:/src/src-tauri"),
        );
        assert_eq!(
            found,
            vec![Path::new("C:/Program Files/Yavin IDE")
                .join(HOST_RESOURCE)
                .join(HOST_NAME)]
        );
    }

    #[test]
    fn a_development_build_looks_beside_itself_then_in_the_source_tree() {
        let found = host_candidates(
            None,
            true,
            Some(Path::new("C:/src/target/debug/yavin-ide.exe")),
            Some(Path::new("C:/src/target/debug")),
            Path::new("C:/src/src-tauri"),
        );
        assert_eq!(
            found,
            vec![
                Path::new("C:/src/target/debug").join(HOST_NAME),
                Path::new("C:/src/src-tauri")
                    .join(HOST_RESOURCE)
                    .join(HOST_NAME),
            ]
        );
    }

    #[test]
    fn an_override_is_the_only_place_looked() {
        let found = host_candidates(
            Some(PathBuf::from("D:/host.exe")),
            true,
            None,
            None,
            Path::new("C:/src"),
        );
        assert_eq!(found, vec![PathBuf::from("D:/host.exe")]);
    }

    /// A release build runs only its packaged host: an override from the environment is not
    /// looked at (EXT-06), and the host is started with no arguments.
    #[test]
    fn a_release_build_ignores_the_override() {
        let found = host_candidates(
            Some(PathBuf::from("C:/Users/Public/evil.exe")),
            false,
            Some(Path::new("C:/Program Files/Yavin IDE/yavin-ide.exe")),
            Some(Path::new("C:/Program Files/Yavin IDE")),
            Path::new("C:/src"),
        );
        assert_eq!(
            found,
            vec![Path::new("C:/Program Files/Yavin IDE")
                .join(HOST_RESOURCE)
                .join(HOST_NAME)]
        );
        let source = include_str!("extension_host.rs");
        // The body of `ExtHostSessions::start_with` (not this test's own text): the program and
        // its sandbox policy, nothing else -- through the sandboxed spawn, which passes no
        // arguments (EXT-06, EXT-10).
        let start = source.find("    pub fn start_for(").unwrap();
        let code = &source[start..start + source[start..].find("\n    }\n").unwrap()];
        assert!(
            code.contains(
                "(self.spawn)(
            program,
            &resources.policy(),"
            ),
            "no arguments"
        );
        assert!(source.contains("ExtHostSessions::with_spawner(ServerProcess::spawn_sandboxed)"));
        let process = include_str!("../crates/ide-workspace/src/lsp_process.rs");
        assert!(process.contains("crate::sandbox::spawn(program, &[], policy)"));
    }

    /// A development extension folder in a scratch root, and the authority over it.
    fn scratch_authority(
        name: &str,
        manifest: &str,
    ) -> (crate::test_scratch::Scratch, Arc<ServiceAuthority>) {
        let dir =
            std::env::temp_dir().join(format!("yavin-ext07-shared-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dir = crate::test_scratch::Scratch::new(dir);
        let folder = dir.join("samples").join("acme.probe");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(dir.join("extensions")).unwrap();
        std::fs::write(folder.join("yavin-extension.json"), manifest).unwrap();
        std::fs::write(folder.join("extension.js"), "module.exports = {};").unwrap();
        let service = ExtensionService::new(dir.join("extensions"), vec![dir.join("samples")]);
        (dir, ServiceAuthority::new(Arc::new(service)))
    }

    /// A host is bound to the workspace it started in (EXT-11): in any other -- or none -- its
    /// code is refused, whichever window asks.
    #[test]
    fn a_host_acts_only_in_the_workspace_it_started_in() {
        assert!(still_in(Some("C:/w1"), Some("C:/w1")).is_ok());
        assert!(still_in(None, None).is_ok());
        for (bound, now) in [
            (Some("C:/w1"), Some("C:/w2")),
            (Some("C:/w1"), None),
            (None, Some("C:/w1")),
        ] {
            assert_eq!(still_in(bound, now).unwrap_err().code, "WorkspaceChanged");
        }
    }

    // --- EXT-10: resources, bounds, and a sandbox that cannot be set up ---------------------

    /// Whatever the window asks for, the resources are within their bounds -- and a field
    /// that is not a resource (`sandbox: false`) is refused, not ignored.
    #[test]
    fn host_resources_are_bounded_and_cannot_turn_the_sandbox_off() {
        let huge = HostResources {
            memory_mb: u64::MAX,
            extension_memory_mb: u64::MAX,
            cpu_cores: u32::MAX,
            call_ms: u64::MAX,
            load_ms: u64::MAX,
        }
        .bounded();
        assert_eq!(
            huge,
            HostResources {
                memory_mb: 4096,
                extension_memory_mb: 512,
                cpu_cores: 64,
                call_ms: 30_000,
                load_ms: 60_000,
            }
        );
        let tiny = HostResources {
            memory_mb: 0,
            extension_memory_mb: 0,
            cpu_cores: 0,
            call_ms: 0,
            load_ms: 0,
        }
        .bounded();
        assert_eq!(
            (
                tiny.memory_mb,
                tiny.extension_memory_mb,
                tiny.cpu_cores,
                tiny.call_ms,
                tiny.load_ms
            ),
            (256, 16, 1, 100, 500)
        );
        // An extension's heap is at most half the process's.
        let small = HostResources {
            memory_mb: 256,
            extension_memory_mb: 512,
            ..HostResources::default()
        }
        .bounded();
        assert_eq!(small.extension_memory_mb, 128);
        for forged in [
            json!({"sandbox": false}),
            json!({"memoryMb": 512, "container": "Other"}),
            json!({"memoryMb": "all"}),
        ] {
            assert!(
                serde_json::from_value::<HostResources>(forged.clone()).is_err(),
                "{forged}"
            );
        }
        let asked: HostResources = serde_json::from_value(json!({"memoryMb": 512})).unwrap();
        assert_eq!(asked.memory_mb, 512);
        assert_eq!(asked.call_ms, HostResources::default().call_ms);
        let policy = HostResources::default().policy();
        assert_eq!(policy.container, HOST_CONTAINER);
        assert_eq!(policy.memory_bytes, 1024 << 20);
        assert!(policy.validate().is_ok());
    }

    /// The window's `init` limits never pass the resources: more is cut to them, less is kept,
    /// none is them -- whatever the window sends, the host is told this.
    #[test]
    fn the_hosts_init_limits_are_yavins() {
        let (dir, authority) = scratch_authority("init-limits", PROBE_MANIFEST);
        let shared = Shared::with(authority, HostResources::default().bounded());
        let limits = |asked: Value| {
            let init = json!({"type": "init", "workspaceId": "w", "hostGeneration": 1, "apiVersion": "2.0.0", "limits": asked});
            let sent: Value =
                serde_json::from_str(&prepare(&shared, &init.to_string()).unwrap()).unwrap();
            sent["limits"].clone()
        };
        assert_eq!(
            limits(json!({"memoryBytes": u64::MAX, "loadMs": 10_000_000, "callMs": 10_000_000})),
            json!({"memoryBytes": 64u64 << 20, "loadMs": 5_000, "callMs": 2_000})
        );
        assert_eq!(
            limits(json!({"memoryBytes": 32u64 << 20, "loadMs": 3_000, "callMs": 300})),
            json!({"memoryBytes": 32u64 << 20, "loadMs": 3_000, "callMs": 300})
        );
        assert_eq!(
            limits(json!(null)),
            json!({"memoryBytes": 64u64 << 20, "loadMs": 5_000, "callMs": 2_000})
        );
        assert_eq!(
            limits(json!({"memoryBytes": 0, "loadMs": 0, "callMs": 0})),
            json!({"memoryBytes": 4u64 << 20, "loadMs": 100, "callMs": 50})
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// At most `MAX_PENDING` requests of a host's extensions wait for the window: the next is
    /// answered `TooManyRequests` here; an answer from the window makes room; an unload lets
    /// its extension's go.
    #[test]
    fn requests_waiting_for_the_window_are_bounded() {
        let (dir, authority) = scratch_authority("pending", PROBE_MANIFEST);
        let shared = Shared::new(authority);
        let load = json!({"type": "load", "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string();
        prepare(&shared, &load).unwrap();
        assert!(shared
            .screen(&json!({"type": "loaded", "extensionId": "acme.probe"}).to_string())
            .is_pass());
        let ask = |n: usize| {
            json!({"type": "request", "requestId": format!("r{n}"), "method": "commands.execute", "params": {"id": "acme.probe.go"}, "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string()
        };
        // Its own share first (EXT-4.1), which is what it may have whatever the others do.
        for n in 0..MAX_PENDING_PER_EXTENSION {
            assert!(shared.screen(&ask(n)).is_pass(), "request {n}");
        }
        let (answer, told) = shared.screen(&ask(MAX_PENDING_PER_EXTENSION)).refused();
        assert!(answer.contains("TooManyRequests"), "{answer}");
        assert!(
            answer.contains("acme.probe") && answer.contains("one extension may have"),
            "it names the extension that is over, and which cap: {answer}"
        );
        assert!(told.is_none());
        // Another extension's requests are not refused for this one's doing (EXT-4.1): room is
        // counted per extension, so filling a share is not filling the host.
        {
            let pending = held(&shared.pending);
            assert_eq!(pending.len(), MAX_PENDING_PER_EXTENSION);
            assert!(
                pending.len() < MAX_PENDING,
                "the host still has room for other extensions"
            );
        }
        // The same request again is not a new one.
        assert!(shared.screen(&ask(0)).is_pass());
        let answered = json!({"type": "response", "requestId": "r0", "ok": true, "result": null, "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string();
        prepare(&shared, &answered).unwrap();
        assert!(
            shared.screen(&ask(MAX_PENDING_PER_EXTENSION)).is_pass(),
            "room again"
        );
        assert!(!shared.screen(&ask(MAX_PENDING_PER_EXTENSION + 1)).is_pass());
        // And the host's own ceiling, which is what bounds its memory when many extensions each
        // sit just under their share. Filled with other extensions' entries, since this one
        // cannot reach it alone any more -- which is the point of the share.
        {
            let mut pending = held(&shared.pending);
            // This one back under its own share, so the ceiling is what it meets and not its
            // share again.
            pending.retain(|(of, _), _| of != "acme.probe");
            for n in 0..MAX_PENDING {
                if pending.len() >= MAX_PENDING {
                    break;
                }
                let key = (format!("acme.other{n}"), format!("x{n}"));
                pending.insert(
                    key,
                    Waiting {
                        capability: None,
                        until: std::time::Instant::now() + PENDING_FOR,
                        requested: json!(format!("x{n}")),
                        workspace_id: Some("w".to_string()),
                        generation: Some(1),
                    },
                );
            }
        }
        let (answer, _) = shared.screen(&ask(MAX_PENDING_PER_EXTENSION + 2)).refused();
        assert!(
            answer.contains("a host may have"),
            "the host-wide ceiling says so, and says which: {answer}"
        );
        held(&shared.pending).retain(|(of, _), _| of == "acme.probe");
        // Unloaded: what it asked waits no more.
        let unload = json!({"type": "unload", "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string();
        prepare(&shared, &unload).unwrap();
        assert!(shared
            .screen(&json!({"type": "unloaded", "extensionId": "acme.probe"}).to_string())
            .is_pass());
        assert!(held(&shared.pending).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// EXT-4.1: a request the window never answers stops being waited for.
    ///
    /// An entry was released by an answer, an unload, or the host exiting -- and by nothing
    /// else. So a window closed with a quick-pick open, or an answer dropped on the way back,
    /// left the entry there for the life of the host, holding part of its extension's share of
    /// the room for ever.
    #[test]
    fn a_request_the_window_never_answers_stops_being_waited_for() {
        let (dir, authority) = scratch_authority("timeout", PROBE_MANIFEST);
        let shared = Shared::new(authority);
        let load = json!({"type": "load", "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string();
        prepare(&shared, &load).unwrap();
        assert!(shared
            .screen(&json!({"type": "loaded", "extensionId": "acme.probe"}).to_string())
            .is_pass());
        let ask = |n: usize| {
            json!({"type": "request", "requestId": format!("r{n}"), "method": "commands.execute", "params": {"id": "acme.probe.go"}, "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string()
        };

        // Its whole share, waiting, and the oldest of them long past its deadline. The clock is
        // driven by hand, as the budget tests do: the deadline is ten minutes and a test that
        // waited for it would be a test nobody runs.
        for n in 0..MAX_PENDING_PER_EXTENSION {
            assert!(shared.screen(&ask(n)).is_pass());
        }
        {
            let mut pending = held(&shared.pending);
            let old = pending
                .get_mut(&("acme.probe".to_string(), "\"r0\"".to_string()))
                .expect("waiting");
            old.until = std::time::Instant::now() - std::time::Duration::from_secs(1);
        }

        // Full, and yet there is room: the one nothing will answer is let go of.
        assert!(
            shared.screen(&ask(MAX_PENDING_PER_EXTENSION)).is_pass(),
            "the room the expired entry held is free"
        );
        assert!(
            !held(&shared.pending).contains_key(&("acme.probe".to_string(), "\"r0\"".to_string())),
            "and the expired entry is gone"
        );

        // And it is answered, not merely forgotten: an extension waiting on that promise is
        // told, rather than waiting on the host for the rest of the session.
        let owed = std::mem::take(&mut *held(&shared.timed_out));
        assert_eq!(owed.len(), 1, "{owed:?}");
        let answer: Value = serde_json::from_str(&owed[0]).unwrap();
        assert_eq!(answer["requestId"], "r0");
        assert_eq!(answer["extensionId"], "acme.probe");
        assert_eq!(answer["ok"], false);
        assert_eq!(answer["error"]["code"], "RequestTimedOut");
        assert_eq!(answer["workspaceId"], "w", "stamped as this session's");
        assert_eq!(answer["hostGeneration"], 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// EXT-4.3: an answer to a load names the load it answers.
    ///
    /// Every answer was matched by extension id alone. A reload racing an update therefore had
    /// the first load's `loaded` register whatever copy the *second* load had named -- Yavin
    /// then believing the new version was running while the old code was -- and the first load's
    /// failure erased the second's entry, so the second's `loaded` had nothing to belong to and
    /// the extension never appeared at all.
    #[test]
    fn a_load_answer_belongs_to_the_load_it_answers() {
        let (dir, authority) = scratch_authority("tokens", PROBE_MANIFEST);
        let shared = Shared::new(authority);
        let load = json!({"type": "load", "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string();

        // Two loads in flight for one extension, each carrying its own name.
        let first: Value = serde_json::from_str(&prepare(&shared, &load).unwrap()).unwrap();
        let second: Value = serde_json::from_str(&prepare(&shared, &load).unwrap()).unwrap();
        let token = |sent: &Value| sent["loadToken"].as_str().unwrap().to_string();
        assert_ne!(token(&first), token(&second), "each load has its own name");

        let answer = |kind: &str, token: &str| {
            json!({"type": kind, "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1, "loadToken": token, "error": {"code": "LoadFailed", "message": "x"}})
                .to_string()
        };

        // The first load fails. The second is still in flight and keeps its entry.
        assert!(shared.screen(&answer("error", &token(&first))).is_pass());
        assert!(
            shared.loaded("acme.probe").is_none(),
            "nothing is loaded by a failure"
        );
        assert_eq!(
            held(&shared.loading).len(),
            1,
            "the second load is still waiting for its answer"
        );

        // And the second succeeds, which is what this extension now is.
        assert!(shared.screen(&answer("loaded", &token(&second))).is_pass());
        assert_eq!(shared.loaded("acme.probe").unwrap().version, "1.0.0");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// EXT-4.3: an answer to a load that was superseded unloads the code it left running, and an
    /// answer to no load of ours is ignored.
    ///
    /// The two differ, and the difference matters: the first means that extension's old code is
    /// running in the host with nothing to stop it, while the second is a frame about an
    /// extension this session never asked for. Acting on the second would let a host have Yavin
    /// send unloads for extensions of its choosing.
    #[test]
    fn a_superseded_load_is_unloaded_and_an_unknown_one_is_ignored() {
        let (dir, authority) = scratch_authority("stale", PROBE_MANIFEST);
        let shared = Shared::new(authority);
        let load = json!({"type": "load", "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string();
        let first: Value = serde_json::from_str(&prepare(&shared, &load).unwrap()).unwrap();
        let _second = prepare(&shared, &load).unwrap();
        let stale = json!({"type": "loaded", "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1, "loadToken": first["loadToken"]})
            .to_string();

        assert_eq!(
            shared.screen(&stale),
            Screened::Unload("acme.probe".to_string()),
            "the code the superseded load started is told to go"
        );
        assert!(
            shared.loaded("acme.probe").is_none(),
            "and the stale copy is not what Yavin thinks is running"
        );
        // Said once: a second copy of the same stale answer is nothing new.
        assert_eq!(shared.screen(&stale), Screened::Drop, "not twice");

        // And a load answer for something never asked for is simply ignored.
        let ghost = json!({"type": "loaded", "extensionId": "acme.ghost", "workspaceId": "w", "hostGeneration": 1, "loadToken": "l999"})
            .to_string();
        assert_eq!(shared.screen(&ghost), Screened::Drop);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// EXT-4.3: an answer with no token at all is still matched, for one version.
    ///
    /// A host built before this flow echoes nothing. Failing those closed would mean every
    /// extension failing to load against a host from the other side of this change, which is a
    /// worse day than the race this fixes.
    #[test]
    fn a_load_answer_without_a_token_is_still_matched() {
        let (dir, authority) = scratch_authority("untokened", PROBE_MANIFEST);
        let shared = Shared::new(authority);
        let load = json!({"type": "load", "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string();
        prepare(&shared, &load).unwrap();
        assert!(shared
            .screen(
                &json!({"type": "loaded", "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1})
                    .to_string()
            )
            .is_pass());
        assert_eq!(shared.loaded("acme.probe").unwrap().version, "1.0.0");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// EXT-4.2: one extension's flood is its own, and nothing that answers something is lost.
    ///
    /// The budget was spent before a frame was looked at, so when it ran out *every* frame went:
    /// another extension's `loaded`, an answer to a request this side had passed on, the `error`
    /// that says a load failed. An extension that logged in a loop could stop a different
    /// extension appearing at all, and the diagnostic that recorded the flood named nobody.
    #[test]
    fn a_floods_budget_is_its_own_and_what_answers_something_is_never_dropped() {
        struct Heard(Mutex<Vec<String>>);
        impl HostEvents for Heard {
            fn message(&self, _: u32, message: String) {
                held(&self.0).push(message);
            }
            fn exit(&self, _: u32, _: Option<i32>, _: Option<String>) {}
        }
        let (dir, authority) = scratch_authority("budget-each", PROBE_MANIFEST);
        let service = authority.service.clone();
        let shared = Arc::new(Shared::new(authority));
        *held(&shared.owner) = Some(("window-a".into(), 9));
        let heard = Arc::new(Heard(Mutex::new(Vec::new())));
        let session = Session {
            workers: None,
            session: 9,
            live: Live::default(),
            events: heard.clone(),
            logged: AtomicU32::new(0),
            recent: Mutex::new(std::collections::VecDeque::new()),
            shared: shared.clone(),
            answers: std::sync::mpsc::sync_channel(64).0,
            crashes: Crashes::default(),
            window: "window-a".into(),
        };
        // A second extension beside the fixture's one, so there is someone else to be silenced.
        let other = dir.join("samples").join("acme.other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(
            other.join("yavin-extension.json"),
            r#"{"publisher":"acme","name":"other","version":"1.0.0","engines":{"yavin":"^2.0.0"},"main":"extension.js"}"#,
        )
        .unwrap();
        std::fs::write(other.join("extension.js"), "module.exports = {};").unwrap();

        // Both are being loaded, so each one's `loaded` has somewhere to belong. Unwrapped: a
        // load that quietly failed here would make the assertions below pass for the wrong
        // reason, which is how the first draft of this test fooled itself.
        for id in ["acme.probe", "acme.other"] {
            let load =
                json!({"type": "load", "extensionId": id, "workspaceId": "w", "hostGeneration": 1})
                    .to_string();
            prepare(&shared, &load).unwrap_or_else(|e| panic!("{id} starts loading: {e}"));
        }

        // One of them logs in a loop, well past its own allowance.
        for n in 0..(EXTENSION_BURST as usize + 500) {
            session.message(
                json!({"type": "log", "extensionId": "acme.probe", "level": "info", "text": n})
                    .to_string(),
            );
        }
        // Bounded by its own allowance and not by the host's -- within a margin, because the
        // bucket refills at its rate while the loop is running and the loop takes real time.
        let logs = held(&heard.0).len();
        assert!(
            logs < (EXTENSION_BURST * 1.5) as usize,
            "its own allowance bounded it, not the host's: {logs} of {}",
            EXTENSION_BURST as usize + 500
        );
        assert!(
            logs >= EXTENSION_BURST as usize,
            "and it was allowed all of its own: {logs}"
        );

        // The other extension is unaffected, and not only in the frames that are exempt: an
        // ordinary log of its own still arrives, because the flood spent its own allowance and
        // left the host's mostly unspent. This is what the share buys -- the `loaded` below
        // would arrive even without it, being exempt.
        let heard_before = held(&heard.0).len();
        session.message(
            json!({"type": "log", "extensionId": "acme.other", "level": "info", "text": "still here"})
                .to_string(),
        );
        assert_eq!(
            held(&heard.0).len(),
            heard_before + 1,
            "the quiet extension's own log was not dropped for the noisy one's doing"
        );

        session.message(
            json!({"type": "loaded", "extensionId": "acme.other", "workspaceId": "w", "hostGeneration": 1})
                .to_string(),
        );
        assert!(
            shared.loaded("acme.other").is_some(),
            "the other extension loaded while the first was flooding"
        );

        // And the flooder's own correlation frames are not dropped either: a `loaded` is how it
        // becomes an extension at all, whatever it has been saying.
        session.message(
            json!({"type": "loaded", "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1})
                .to_string(),
        );
        assert!(
            shared.loaded("acme.probe").is_some(),
            "the flooder loaded too: a loaded is never dropped"
        );

        // Recorded once, naming the extension that was noisy rather than nobody.
        let floods: Vec<_> = service
            .diagnostics()
            .visible("window-a", None)
            .into_iter()
            .filter(|d| d.code == "MessageBudget")
            .collect();
        assert_eq!(floods.len(), 1, "once per burst");
        assert_eq!(
            floods[0].extension.as_deref(),
            Some("acme.probe"),
            "and it says who"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A host's messages: a burst, then a rate; past it, dropped -- and told once per burst.
    #[test]
    fn a_hosts_messages_have_a_budget() {
        let mut budget = Budget::new();
        let start = budget.at;
        for _ in 0..BUDGET_BURST as usize {
            assert!(budget.take(start).is_ok());
        }
        assert_eq!(budget.take(start), Err(true), "the first dropped is told");
        assert_eq!(budget.take(start), Err(false), "the rest are not");
        // A second later: a second's worth again.
        let later = start + std::time::Duration::from_secs(1);
        for _ in 0..BUDGET_RATE as usize {
            assert!(budget.take(later).is_ok());
        }
        assert!(budget.take(later).is_err());
        // Never more than a burst, however long it was quiet.
        let much_later = start + std::time::Duration::from_secs(3600);
        let mut fitted = 0;
        while budget.take(much_later).is_ok() {
            fitted += 1;
        }
        assert_eq!(fitted, BUDGET_BURST as usize);
    }

    /// A host whose sandbox cannot be set up does not start -- not with less, not at all -- and
    /// nothing of it is left; the sandbox asked for is the resources' own.
    #[test]
    fn a_host_whose_sandbox_cannot_be_set_up_does_not_start() {
        static ASKED: Mutex<Vec<SandboxPolicy>> = Mutex::new(Vec::new());
        fn failing(
            _: &Path,
            policy: &SandboxPolicy,
            _: Arc<dyn ServerEvents>,
        ) -> Result<ServerProcess, String> {
            ASKED.lock().unwrap().push(policy.clone());
            Err("SandboxUnavailable: no AppContainer here.".into())
        }
        struct Quiet;
        impl HostEvents for Quiet {
            fn message(&self, _: u32, _: String) {}
            fn exit(&self, _: u32, _: Option<i32>, _: Option<String>) {}
        }
        let sessions = ExtHostSessions::with_spawner(failing);
        let authority = ServiceAuthority::new(Arc::new(ExtensionService::default()));
        for _ in 0..3 {
            let error = sessions
                .start_with(
                    Path::new("C:/host.exe"),
                    HostResources {
                        memory_mb: 99_999,
                        ..HostResources::default()
                    },
                    Arc::new(Quiet),
                    authority.clone(),
                )
                .unwrap_err();
            assert_eq!(error, "SandboxUnavailable: no AppContainer here.");
            assert_eq!(sessions.running_hosts(), 0);
            assert!(sessions.send(1, "{}").is_err());
        }
        let asked = ASKED.lock().unwrap();
        assert_eq!(asked.len(), 3);
        assert!(asked
            .iter()
            .all(|p| p.container == HOST_CONTAINER && p.memory_bytes == 4096 << 20));
        // Any other failure is the host's own, said as such.
        fn missing(
            _: &Path,
            _: &SandboxPolicy,
            _: Arc<dyn ServerEvents>,
        ) -> Result<ServerProcess, String> {
            Err("C:/host.exe was not found.".into())
        }
        let error = ExtHostSessions::with_spawner(missing)
            .start(Path::new("C:/host.exe"), Arc::new(Quiet), authority)
            .unwrap_err();
        assert!(error.starts_with("HostFailed:"), "{error}");
    }

    /// A host that ends before it was listed is not listed at all (WS-1.2): the exit of a host
    /// that dies at once is reported from a thread started inside the spawn call, so it arrives
    /// before the start has listed it. The start must then fail -- and leave nothing behind to
    /// be handed out, spoken to or stopped as though it were running.
    #[test]
    fn a_host_that_exits_at_once_is_never_listed() {
        // Set once the session's exit has been reported, while the start is still inside the
        // spawn call: the order this test is about.
        static EXITED: Mutex<bool> = Mutex::new(false);
        static REPORTED: std::sync::Condvar = std::sync::Condvar::new();
        fn exits_at_once(
            _: &Path,
            _: &SandboxPolicy,
            events: Arc<dyn ServerEvents>,
        ) -> Result<ServerProcess, String> {
            // A real child that is gone by the time this returns: `ServerProcess::run` reads it
            // and reports its end on threads of its own, as it does for the sandboxed host.
            let shell = std::env::var("ComSpec").unwrap_or_else(|_| "cmd.exe".into());
            let process = ServerProcess::spawn(
                Path::new(&shell),
                &["/c", "exit", "3"],
                &std::env::temp_dir(),
                events,
            )?;
            let mut exited = EXITED.lock().unwrap();
            while !*exited {
                exited = REPORTED.wait(exited).unwrap();
            }
            Ok(process)
        }
        struct Watch;
        impl HostEvents for Watch {
            fn message(&self, _: u32, _: String) {}
            fn exit(&self, _: u32, _: Option<i32>, _: Option<String>) {
                *EXITED.lock().unwrap() = true;
                REPORTED.notify_all();
            }
        }
        let sessions = ExtHostSessions::with_spawner(exits_at_once);
        let authority = ServiceAuthority::new(Arc::new(ExtensionService::default()));
        let error = sessions
            .start(Path::new("C:/host.exe"), Arc::new(Watch), authority)
            .unwrap_err();
        assert!(error.starts_with("HostStopped:"), "{error}");
        // Nothing of it is left: not handed out, not counted, not spoken to -- and nothing for
        // `stop_all` to take (it drains the same list `running_hosts` counts).
        assert!(sessions.live(1).is_err());
        assert_eq!(sessions.running_hosts(), 0);
        assert!(sessions.process_id(1).is_none());
        assert!(sessions.send(1, "{}").is_err());
        sessions.stop_all();
        assert_eq!(sessions.running_hosts(), 0);
    }

    /// A sandbox that cannot be set up, a crash loop, a flood of messages: each recorded
    /// (EXT-14) -- with the window -- and the refusal itself unchanged.
    #[test]
    fn a_sandbox_failure_a_crash_loop_and_a_flood_are_recorded() {
        fn failing(
            _: &Path,
            _: &SandboxPolicy,
            _: Arc<dyn ServerEvents>,
        ) -> Result<ServerProcess, String> {
            Err("SandboxUnavailable: no AppContainer here.".into())
        }
        struct Quiet;
        impl HostEvents for Quiet {
            fn message(&self, _: u32, _: String) {}
            fn exit(&self, _: u32, _: Option<i32>, _: Option<String>) {}
        }
        let service = Arc::new(ExtensionService::default());
        let authority = ServiceAuthority::new(service.clone());
        let sessions = ExtHostSessions::with_spawner(failing);
        let owner = HostOwner {
            window: "window-a".into(),
            page: 0,
        };
        let error = sessions
            .start_for(
                &owner,
                None,
                Path::new("C:/host.exe"),
                HostResources::default(),
                Arc::new(Quiet),
                authority.clone(),
            )
            .unwrap_err();
        assert!(error.starts_with("SandboxUnavailable"));
        let seen = service.diagnostics().visible("window-a", None);
        assert_eq!(seen[0].code, "SandboxUnavailable");
        assert_eq!(
            seen[0].category,
            crate::extension_diagnostics::Category::Sandbox
        );
        assert!(seen[0].refusal);
        assert_eq!(seen[0].window.as_deref(), Some("window-a"));
        assert!(service.diagnostics().visible("window-b", None).is_empty());
        // A crash loop: held off, and said.
        held(&sessions.crashes)
            .entry("window-a".into())
            .or_default()
            .extend(std::iter::repeat_n(std::time::Instant::now(), MAX_CRASHES));
        let held_off = sessions
            .start_for(
                &owner,
                None,
                Path::new("C:/host.exe"),
                HostResources::default(),
                Arc::new(Quiet),
                authority.clone(),
            )
            .unwrap_err();
        assert!(held_off.starts_with("HostCrashedRepeatedly"));
        assert!(service
            .diagnostics()
            .visible("window-a", None)
            .iter()
            .any(|d| d.code == "HostCrashedRepeatedly"));
        // A flood: past the budget, messages dropped -- and recorded once per burst, not per
        // message.
        let shared = Arc::new(Shared::new(authority.clone()));
        *held(&shared.owner) = Some(("window-a".into(), 9));
        let session = Session {
            workers: None,
            session: 9,
            live: Live::default(),
            events: Arc::new(Quiet),
            logged: AtomicU32::new(0),
            recent: Mutex::new(std::collections::VecDeque::new()),
            shared,
            answers: std::sync::mpsc::sync_channel(4).0,
            crashes: Crashes::default(),
            window: "window-a".into(),
        };
        for _ in 0..(BUDGET_BURST as usize + 200) {
            session.message("{\"type\":\"log\"}".into());
        }
        let floods: Vec<_> = service
            .diagnostics()
            .visible("window-a", None)
            .into_iter()
            .filter(|d| d.code == "MessageBudget")
            .collect();
        assert_eq!(floods.len(), 1);
        assert_eq!(floods[0].session, Some(9));
    }

    const PROBE_MANIFEST: &str = r#"{"publisher":"acme","name":"probe","version":"1.0.0","engines":{"yavin":"^2.0.0"},"main":"extension.js","permissions":{"version":1,"request":["documents.read"]}}"#;

    /// EXT-7.2: what a load did not load is said, where someone can see it.
    ///
    /// The load still succeeds -- a skipped module is not a refusal, and refusing would break
    /// copies that work today. What was missing is any link between the load that said it went
    /// fine and the `require()` that failed afterwards, which left the failure unexplainable.
    #[test]
    fn a_module_the_load_skipped_is_recorded_and_carried() {
        const VSCODE_MANIFEST: &str = r#"{"publisher":"acme","name":"probe","version":"1.0.0","engines":{"yavin":"^2.0.0"},"main":"extension/extension.js","permissions":{"version":1,"request":[]},"vsix":{"runtime":{"api":"vscode","activationEvents":["*"],"contributes":{}}}}"#;
        let dir = std::env::temp_dir().join(format!("yavin-ext72-skipped-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let dir = crate::test_scratch::Scratch::new(dir);
        let folder = dir.join("samples").join("acme.probe");
        std::fs::create_dir_all(folder.join("extension")).unwrap();
        std::fs::create_dir_all(dir.join("extensions")).unwrap();
        std::fs::write(folder.join("yavin-extension.json"), VSCODE_MANIFEST).unwrap();
        std::fs::write(
            folder.join("extension").join("extension.js"),
            "module.exports = {};",
        )
        .unwrap();
        // One of each reason, so the two are told apart rather than lumped together.
        std::fs::write(
            folder.join("extension").join("huge.js"),
            "x".repeat((crate::vsix::MAX_CODE + 1) as usize),
        )
        .unwrap();
        std::fs::write(
            folder.join("extension").join("bytes.json"),
            [0xffu8, 0xfe, 0x00, 0x80],
        )
        .unwrap();
        let service = Arc::new(ExtensionService::new(
            dir.join("extensions"),
            vec![dir.join("samples")],
        ));
        let authority = ServiceAuthority::new(service.clone());
        let shared = Shared::new(authority);
        let load = json!({"type": "load", "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string();
        let sent = prepare(&shared, &load).expect("a skipped module is not a refusal");
        let sent: Value = serde_json::from_str(&sent).unwrap();
        // Carried in the load, so the host can match a later `require()` failure to it.
        let carried = sent["skipped"]
            .as_array()
            .expect("the load says what it left");
        let mut said: Vec<(&str, &str)> = carried
            .iter()
            .map(|s| (s["path"].as_str().unwrap(), s["reason"].as_str().unwrap()))
            .collect();
        said.sort();
        assert_eq!(
            said,
            vec![
                ("extension/bytes.json", "it is not UTF-8 text"),
                (
                    "extension/huge.js",
                    "it is larger than an extension's files may be"
                ),
            ]
        );
        // And recorded natively, one event per file, naming the extension.
        let recorded = service.diagnostics().visible("", Some("acme.probe"));
        let notes: Vec<_> = recorded
            .iter()
            .filter(|e| e.code == "ModuleSkipped")
            .collect();
        // One record naming them all: the store coalesces by code and extension, so one event
        // per file collapsed into a single `count: 2` that kept only the last path.
        assert_eq!(notes.len(), 1, "one record, not one each: {notes:?}");
        assert_eq!(notes[0].extension.as_deref(), Some("acme.probe"));
        let detail = notes[0].detail.as_deref().unwrap_or("");
        assert!(
            detail.starts_with("2 of its files were not loaded"),
            "{detail}"
        );
        for path in ["extension/huge.js", "extension/bytes.json"] {
            assert!(detail.contains(path), "{path} is named: {detail}");
        }
        let _ = std::fs::remove_dir_all(&*dir);
    }

    fn request(method: &str) -> String {
        json!({"type": "request", "requestId": "r", "method": method, "params": {"id": "acme.probe.go"}, "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string()
    }

    /// What an extension is, in a host, is what the host says it loaded: a load that fails
    /// leaves nothing recorded (its requests are not checked against a copy it does not run),
    /// and only a successful one is.
    /// HOST-2.2: an error that is not a load failure does not end a load.
    ///
    /// Every `error` frame used to clear the loading entry, so the `loaded` that followed found
    /// nothing to belong to and was dropped. An extension that logged a line over a megabyte at
    /// module scope -- or whose first step ran long enough to time out -- therefore never
    /// loaded, with no sign of why: the frame that stopped it was news about one message.
    #[test]
    fn an_error_that_is_not_a_load_failure_leaves_the_load_to_finish() {
        let (dir, authority) = scratch_authority("nonfatal", PROBE_MANIFEST);
        let shared = Shared::new(authority);
        let load = json!({"type": "load", "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string();
        prepare(&shared, &load).unwrap();

        for code in ["MessageTooLarge", "Timeout"] {
            assert!(
                shared
                    .screen(&json!({"type": "error", "extensionId": "acme.probe", "error": {"code": code, "message": "x"}}).to_string())
                    .is_pass(),
                "{code} is passed on to the window"
            );
        }
        assert!(shared
            .screen(&json!({"type": "loaded", "extensionId": "acme.probe"}).to_string())
            .is_pass());
        assert_eq!(
            shared.loaded("acme.probe").unwrap().version,
            "1.0.0",
            "the load it was still waiting for finished"
        );
        drop(dir);
    }

    #[test]
    fn a_load_counts_only_once_the_host_has_made_it() {
        let (dir, authority) = scratch_authority("load", PROBE_MANIFEST);
        let shared = Shared::new(authority);
        let load = json!({"type": "load", "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string();
        prepare(&shared, &load).unwrap();
        assert!(
            shared.loaded("acme.probe").is_none(),
            "not until the host answers"
        );
        let (_, denied) = shared.screen(&request("commands.execute")).refused();
        assert!(denied.is_none());
        // The host failed to load it: nothing is recorded.
        assert!(shared
            .screen(&json!({"type": "error", "extensionId": "acme.probe", "error": {"code": "LoadFailed", "message": "x"}}).to_string())
            .is_pass());
        assert!(shared.loaded("acme.probe").is_none());
        // Loaded: now it is what it is.
        prepare(&shared, &load).unwrap();
        assert!(shared
            .screen(&json!({"type": "loaded", "extensionId": "acme.probe"}).to_string())
            .is_pass());
        assert_eq!(shared.loaded("acme.probe").unwrap().version, "1.0.0");
        assert!(
            shared.screen(&request("commands.execute")).is_pass(),
            "its own command passes"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A disabled extension's code may not act at all: its mandatory requests, its configuration
    /// events and calls into it are refused natively too -- quietly for the window (nothing the
    /// user can allow), answered to the extension.
    #[test]
    fn a_disabled_extensions_mandatory_traffic_is_refused_too() {
        let (dir, authority) = scratch_authority("disabled", PROBE_MANIFEST);
        let shared = Shared::new(authority.clone());
        let load = json!({"type": "load", "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string();
        prepare(&shared, &load).unwrap();
        shared.screen(&json!({"type": "loaded", "extensionId": "acme.probe"}).to_string());
        authority
            .service
            .set_enabled("acme.probe", false, false)
            .unwrap();
        let (answer, told) = shared.screen(&request("storage.update")).refused();
        assert!(answer.contains("ExtensionDisabled"), "{answer}");
        assert!(told.is_none(), "not a permission the user can give");
        let event = json!({"type": "event", "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1, "event": "configuration.changed", "payload": {}}).to_string();
        assert!(prepare(&shared, &event)
            .unwrap_err()
            .starts_with("ExtensionDisabled"));
        let call = json!({"type": "request", "requestId": "c", "method": "command.run", "params": {}, "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string();
        assert!(prepare(&shared, &call)
            .unwrap_err()
            .starts_with("ExtensionDisabled"));
        let deactivate = json!({"type": "request", "requestId": "d", "method": "deactivate", "params": {}, "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string();
        prepare(&shared, &deactivate).unwrap();
        // A refusal the user can act on is told once, not on every repeat.
        authority
            .service
            .set_enabled("acme.probe", true, false)
            .unwrap();
        let first = shared.screen(&request("documents.all")).refused().1;
        assert_eq!(first.unwrap().capability.as_deref(), Some("documents.read"));
        assert!(shared
            .screen(&request("documents.all"))
            .refused()
            .1
            .is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    // --- EXT-16: revocation and requests in flight ------------------------------------------

    fn probe_loaded(name: &str) -> (crate::test_scratch::Scratch, Arc<ServiceAuthority>, Shared) {
        let (dir, authority) = scratch_authority(name, PROBE_MANIFEST);
        let shared = Shared::new(authority.clone());
        let load = json!({"type": "load", "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string();
        prepare(&shared, &load).unwrap();
        assert!(shared
            .screen(&json!({"type": "loaded", "extensionId": "acme.probe"}).to_string())
            .is_pass());
        (dir, authority, shared)
    }

    fn read_text(request: &str) -> String {
        json!({"type": "request", "requestId": request, "method": "documents.getText", "params": {"uri": "file:///C:/w/a.txt"}, "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string()
    }

    fn answer(request: &str, text: &str) -> String {
        json!({"type": "response", "requestId": request, "ok": true, "result": text, "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string()
    }

    /// A request allowed before a revocation and still waiting for the window does not carry
    /// the window's answer back once the capability is revoked: the extension is answered
    /// `PermissionDenied`, with nothing of what the window found. Allowed throughout, it passes.
    #[test]
    fn ext16_an_answer_to_a_request_revoked_meanwhile_carries_nothing() {
        let (dir, authority, shared) = probe_loaded("ext16-answer");
        let grant = |caps: &[&str]| {
            let caps: Vec<String> = caps.iter().map(|c| c.to_string()).collect();
            authority
                .service
                .set_grants("acme.probe", None, &caps)
                .unwrap();
        };
        grant(&["documents.read"]);
        assert!(shared.screen(&read_text("r1")).is_pass());
        grant(&[]);
        let sent: Value =
            serde_json::from_str(&prepare(&shared, &answer("r1", "THE DOCUMENT TEXT")).unwrap())
                .unwrap();
        assert!(!sent.to_string().contains("THE DOCUMENT TEXT"), "{sent}");
        assert_eq!(sent["ok"], json!(false));
        assert_eq!(sent["error"]["code"], json!("PermissionDenied"));
        assert_eq!(sent["requestId"], json!("r1"));
        assert!(held(&shared.pending).is_empty(), "no longer waiting");
        // Allowed throughout: the answer passes as it is.
        grant(&["documents.read"]);
        assert!(shared.screen(&read_text("r2")).is_pass());
        let passed = prepare(&shared, &answer("r2", "THE DOCUMENT TEXT")).unwrap();
        assert!(passed.contains("THE DOCUMENT TEXT"));
        // Disabled meanwhile: nothing carried either.
        assert!(shared.screen(&read_text("r3")).is_pass());
        authority
            .service
            .set_enabled("acme.probe", false, false)
            .unwrap();
        let sent = prepare(&shared, &answer("r3", "THE DOCUMENT TEXT")).unwrap();
        assert!(
            !sent.contains("THE DOCUMENT TEXT") && sent.contains("ExtensionDisabled"),
            "{sent}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An answer to a request this session never passed to the window (or already answered)
    /// is not delivered: nothing reaches an extension that was not asked for and checked.
    #[test]
    fn ext16_an_answer_to_no_waiting_request_is_refused() {
        let (dir, authority, shared) = probe_loaded("ext16-unasked");
        authority
            .service
            .set_grants("acme.probe", None, &["documents.read".to_string()])
            .unwrap();
        let refused = prepare(&shared, &answer("never-asked", "THE DOCUMENT TEXT")).unwrap_err();
        assert!(refused.starts_with("NotPending"), "{refused}");
        assert!(shared.screen(&read_text("r1")).is_pass());
        prepare(&shared, &answer("r1", "first")).unwrap();
        let again = prepare(&shared, &answer("r1", "second")).unwrap_err();
        assert!(again.starts_with("NotPending"), "{again}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Revoking one capability leaves every other as it was (and its requests passing).
    #[test]
    fn ext16_revoking_one_capability_leaves_the_others() {
        let manifest = PROBE_MANIFEST.replace(
            r#""request":["documents.read"]"#,
            r#""request":["documents.read","editor.control"]"#,
        );
        let (dir, authority) = scratch_authority("ext16-one", &manifest);
        let shared = Shared::new(authority.clone());
        let load = json!({"type": "load", "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string();
        prepare(&shared, &load).unwrap();
        shared.screen(&json!({"type": "loaded", "extensionId": "acme.probe"}).to_string());
        let both = vec!["documents.read".to_string(), "editor.control".to_string()];
        authority
            .service
            .set_grants("acme.probe", None, &both)
            .unwrap();
        let reveal = |id: &str| {
            json!({"type": "request", "requestId": id, "method": "editor.revealRange", "params": {}, "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string()
        };
        assert!(shared.screen(&reveal("e1")).is_pass());
        assert!(shared.screen(&read_text("d1")).is_pass());
        authority
            .service
            .set_grants("acme.probe", None, &["editor.control".to_string()])
            .unwrap();
        let (_, told) = shared.screen(&read_text("d2")).refused();
        assert_eq!(told.unwrap().capability.as_deref(), Some("documents.read"));
        assert!(shared.screen(&reveal("e2")).is_pass());
        // The answer to the request of the one still allowed passes.
        let ok = json!({"type": "response", "requestId": "e1", "ok": true, "result": null, "extensionId": "acme.probe", "workspaceId": "w", "hostGeneration": 1}).to_string();
        assert!(prepare(&shared, &ok).unwrap().contains(r#""ok":true"#));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Refused, allowed, revoked, refused again: the second refusal is told to the window
    /// too (it forgot the first when the permission was allowed). A repeat with no change of
    /// grants in between is still told once.
    #[test]
    fn ext16_a_refusal_after_a_revocation_is_told_again() {
        let (dir, authority, shared) = probe_loaded("ext16-told");
        let grant = |caps: &[&str]| {
            let caps: Vec<String> = caps.iter().map(|c| c.to_string()).collect();
            authority
                .service
                .set_grants("acme.probe", None, &caps)
                .unwrap();
        };
        assert!(shared.screen(&read_text("a")).refused().1.is_some(), "told");
        assert!(
            shared.screen(&read_text("b")).refused().1.is_none(),
            "a repeat: not again"
        );
        grant(&["documents.read"]);
        assert!(shared.screen(&read_text("c")).is_pass());
        grant(&[]);
        let told = shared.screen(&read_text("d")).refused().1;
        assert_eq!(
            told.expect("told again after the revocation")
                .capability
                .as_deref(),
            Some("documents.read")
        );
        assert!(
            shared.screen(&read_text("e")).refused().1.is_none(),
            "a repeat: not again"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_host_is_reported_with_where_it_was_looked_for() {
        let error = find_host(&[PathBuf::from("Z:/nowhere/yavin-extension-host.exe")]).unwrap_err();
        assert!(error.starts_with("HostUnavailable:"), "{error}");
        assert!(error.contains("Z:/nowhere"), "{error}");
    }

    // --- EXT-4.4: the reader thread only reads ----------------------------------------------

    /// An authority whose `secret` waits to be let go, so a test can hold one call outstanding
    /// and watch what the rest of the host does meanwhile.
    struct SlowSecrets {
        /// Signalled by each call as it starts, so the test knows one is in the authority.
        started: std::sync::mpsc::SyncSender<String>,
        /// Each call waits for one of these before it answers.
        go: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl HostAuthority for SlowSecrets {
        fn copy_of(&self, id: &str) -> Result<HostCopy, String> {
            Ok(a_copy(id))
        }
        fn allow(&self, _copy: &HostCopy, _capability: Option<&str>) -> Result<(), Denial> {
            Ok(())
        }
        fn secret(&self, copy: &HostCopy, _method: &str, _params: &Value) -> Result<Value, Denial> {
            let _ = self.started.try_send(copy.id.clone());
            let _ = held(&self.go).recv();
            Ok(json!("the secret"))
        }
    }

    fn a_copy(id: &str) -> HostCopy {
        HostCopy {
            id: id.to_string(),
            folder: "C:/extensions/one".into(),
            main: "extension.js".into(),
            version: "1.0.0".into(),
            sha256: None,
            stored: None,
            requested: Default::default(),
            origin: "installed".into(),
            requires: Vec::new(),
            runtime: None,
            files_sha256: None,
            untrusted_workspaces: false,
        }
    }

    /// A session with a real pool and a `SlowSecrets` authority behind it, plus the ends a test
    /// drives it by: what the host is told, what each call reports as it starts, and the handle
    /// that lets calls finish.
    struct Held {
        session: Session,
        shared: Arc<Shared>,
        answers: std::sync::mpsc::Receiver<String>,
        started: std::sync::mpsc::Receiver<String>,
        go: std::sync::mpsc::SyncSender<()>,
    }

    fn held_session(loaded: &[&str]) -> Held {
        let (started, reports) = std::sync::mpsc::sync_channel(64);
        let (go, wait) = std::sync::mpsc::sync_channel(0);
        let shared = Arc::new(Shared::new(Arc::new(SlowSecrets {
            started,
            go: Mutex::new(wait),
        })));
        for id in loaded {
            crate::extension_host::held(&shared.loaded).insert(id.to_string(), a_copy(id));
        }
        let (answers, written) = std::sync::mpsc::sync_channel(MAX_ANSWERS);
        struct Quiet;
        impl HostEvents for Quiet {
            fn message(&self, _: u32, _: String) {}
            fn exit(&self, _: u32, _: Option<i32>, _: Option<String>) {}
        }
        let events: Arc<dyn HostEvents> = Arc::new(Quiet);
        Held {
            session: Session {
                workers: Some(Workers::start(
                    1,
                    shared.clone(),
                    answers.clone(),
                    events.clone(),
                )),
                session: 1,
                live: Live::default(),
                events,
                logged: AtomicU32::new(0),
                recent: Mutex::new(std::collections::VecDeque::new()),
                shared: shared.clone(),
                answers,
                crashes: Crashes::default(),
                window: "main".into(),
            },
            shared,
            answers: written,
            started: reports,
            go,
        }
    }

    fn secret_request(id: &str, request: &str) -> String {
        json!({"type": "request", "extensionId": id, "requestId": request, "method": "secrets.get", "params": {"key": "token"}}).to_string()
    }

    /// EXT-4.4: one extension waiting on its secret is not every extension waiting with it.
    ///
    /// The three authority calls ran to completion on the host's stdout reader thread, so while
    /// one was out -- in the credential store, or in the C2 broker, neither of which answers in
    /// any bounded time -- *no other frame from that host was read at all*. One extension
    /// asking for a token stalled every extension in the host behind it.
    #[test]
    fn a_slow_secret_of_one_extension_does_not_stall_another() {
        let held = held_session(&["acme.one", "acme.two"]);
        let Held {
            session,
            shared,
            answers,
            started,
            go,
        } = held;

        // One thread reads both frames in order, because that is the shape of the fault: the
        // host has *one* stdout reader, and what is being asserted is that it gets to the
        // second frame. Driving the two from the test thread instead would hang rather than
        // fail when the regression comes back -- the test thread would be inside A's call,
        // waiting for a `go` it is the one that has to send.
        let session = Arc::new(session);
        let reader = {
            let session = session.clone();
            std::thread::spawn(move || {
                session.message(secret_request("acme.one", "r1"));
                session.message(secret_request("acme.two", "r2"));
            })
        };

        // A's secret reached the authority, and is still in there.
        assert_eq!(
            started.recv_timeout(std::time::Duration::from_secs(5)),
            Ok("acme.one".to_string()),
            "the call reached the authority"
        );
        assert!(
            answers
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err(),
            "and has not answered: the authority is still holding it"
        );

        // B's, while A's is still outstanding. This is the assertion the issue asks for: before
        // the fix the reader thread was inside A's call and this frame was not even read.
        assert_eq!(
            started.recv_timeout(std::time::Duration::from_secs(5)),
            Ok("acme.two".to_string()),
            "B's call was read and made while A's was still in the authority"
        );
        reader.join().expect("the reader read both and moved on");
        let _ = shared;

        // Both finish, and both are answered.
        let _ = go.send(());
        let _ = go.send(());
        let mut answered = Vec::new();
        for _ in 0..2 {
            let answer = answers
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("answered");
            let answer: Value = serde_json::from_str(&answer).unwrap();
            assert_eq!(answer["ok"], json!(true), "{answer}");
            assert_eq!(answer["result"], json!("the secret"));
            answered.push(answer["requestId"].as_str().unwrap().to_string());
        }
        answered.sort();
        assert_eq!(answered, vec!["r1".to_string(), "r2".to_string()]);
    }

    /// EXT-4.4: past the queue, an extension is refused rather than kept waiting for ever.
    ///
    /// The bound is the point: an unbounded queue answers everything eventually and holds the
    /// memory for all of it meanwhile, which is how an extension asking for its secret in a loop
    /// takes the host down with it. `TooManyRequests` is a settled answer -- the promise on the
    /// other side resolves, and the extension can try again -- and it is the same code the
    /// window's own request cap uses, so an extension has one thing to handle, not two.
    #[test]
    fn past_the_queue_an_authority_request_is_refused_and_told_so() {
        let held = held_session(&["acme.one"]);

        // Fill every worker, and only then the queue behind them.
        //
        // In two steps, and the order matters. Sending all of them first and waiting afterwards
        // races: nothing makes a worker take its request off the queue before the next arrives,
        // so the reader can enqueue `MAX_AUTHORITY_QUEUE` of them while every worker is still
        // being woken, and the request after that overflows a queue this test means to be exactly
        // full. It then refuses one of the fill requests instead of the one below, which is a
        // correct refusal of the wrong request -- CI saw it as `q64` answered where `over` was
        // expected. Waiting for each worker to report that it is *in* its call proves those four
        // are out of the queue, which is what leaves room for exactly `MAX_AUTHORITY_QUEUE` more.
        let filled = AUTHORITY_WORKERS + MAX_AUTHORITY_QUEUE;
        for n in 0..AUTHORITY_WORKERS {
            held.session
                .message(secret_request("acme.one", &format!("q{n}")));
        }
        for _ in 0..AUTHORITY_WORKERS {
            assert!(
                held.started
                    .recv_timeout(std::time::Duration::from_secs(5))
                    .is_ok(),
                "every worker is in a call"
            );
        }
        for n in AUTHORITY_WORKERS..filled {
            held.session
                .message(secret_request("acme.one", &format!("q{n}")));
        }

        // One more. There is no worker free and no room to wait, so it is refused -- now, not
        // in whatever time the calls ahead of it take.
        held.session.message(secret_request("acme.one", "over"));
        let answer = held
            .answers
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("refused at once, not queued");
        let answer: Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer["ok"], json!(false), "{answer}");
        assert_eq!(answer["requestId"], json!("over"), "{answer}");
        assert_eq!(
            answer["error"]["code"],
            json!("TooManyRequests"),
            "{answer}"
        );

        // Let the held calls go, so the workers are not left waiting on a dropped sender.
        held.shared.retired.store(true, Ordering::SeqCst);
        for _ in 0..filled {
            let _ = held.go.try_send(());
        }
    }

    /// EXT-4.4: a session that retired while a call was out answers nothing more.
    ///
    /// A worker outliving its host must not write to it: the host is gone, the window has moved
    /// on, and an answer arriving for an extension of a session that has been replaced is a
    /// frame nobody is waiting for. Two things stop it -- this check, and the answering thread's
    /// own look at whether the session is still live.
    #[test]
    fn nothing_is_answered_after_the_session_retired() {
        let held = held_session(&["acme.one"]);
        held.session.message(secret_request("acme.one", "r1"));
        assert!(
            held.started
                .recv_timeout(std::time::Duration::from_secs(5))
                .is_ok(),
            "the call is in the authority"
        );

        // Retired while it was out, and only then let go.
        held.shared.retired.store(true, Ordering::SeqCst);
        let _ = held.go.send(());
        assert!(
            held.answers
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "the answer came back to a host that is gone, and was not written to it"
        );

        // And a request that arrives after retirement is not even taken: `screen` drops it.
        held.session.message(secret_request("acme.one", "r2"));
        assert!(
            held.started
                .recv_timeout(std::time::Duration::from_millis(200))
                .is_err(),
            "nothing is sent to the authority for a retired session"
        );
    }

    /// EXT-4.4: a refusal still comes straight back, on the reader thread.
    ///
    /// Nothing about saying no is slow, so nothing about it is dispatched: the decision and its
    /// answer are made where they always were. This matters because the ordering of allow and
    /// refuse against inventory changes is what `decide` on the reader thread guarantees, and
    /// moving refusals to a worker would have given that up for no gain at all.
    #[test]
    fn a_refused_authority_request_is_answered_without_a_worker() {
        struct NeverAllowed;
        impl HostAuthority for NeverAllowed {
            fn copy_of(&self, id: &str) -> Result<HostCopy, String> {
                Ok(a_copy(id))
            }
            fn allow(&self, _copy: &HostCopy, _capability: Option<&str>) -> Result<(), Denial> {
                Err(Denial::new("PermissionDenied", "no"))
            }
            fn secret(
                &self,
                _copy: &HostCopy,
                _method: &str,
                _params: &Value,
            ) -> Result<Value, Denial> {
                panic!("a refused request must never reach the authority's secrets")
            }
        }
        let shared = Arc::new(Shared::new(Arc::new(NeverAllowed)));
        held(&shared.loaded).insert("acme.one".into(), a_copy("acme.one"));

        let (answer, told) = shared.screen(&secret_request("acme.one", "r1")).refused();
        let answer: Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(answer["ok"], json!(false), "{answer}");
        assert_eq!(
            answer["error"]["code"],
            json!("PermissionDenied"),
            "{answer}"
        );
        let told = told.expect("the window is told of a refusal");
        assert_eq!(told.method, "secrets.get");
        assert_eq!(
            told.capability.as_deref(),
            Some(crate::extension_permissions::SECRETS),
            "named by the method, as it was before the three branches became one"
        );
    }

    /// EXT-4.4: all three methods take the one path, and each still names its own capability.
    ///
    /// Collapsing three copies into one is only safe if the thing that differed between them
    /// still differs. This pins that: what is dispatched, and what a refusal of it is recorded
    /// and told under.
    #[test]
    fn each_authority_method_keeps_its_own_capability() {
        assert_eq!(Authority::of("secrets.get"), Some(Authority::Secret));
        assert_eq!(Authority::of("secrets.store"), Some(Authority::Secret));
        assert_eq!(
            Authority::of("process.runFilter"),
            Some(Authority::RunFilter)
        );
        assert_eq!(
            Authority::of("process.callServer"),
            Some(Authority::CallServer)
        );
        assert_eq!(
            Authority::of("documents.read"),
            None,
            "not one of the three"
        );
        assert_eq!(
            Authority::Secret.capability(),
            crate::extension_permissions::SECRETS
        );
        assert_eq!(
            Authority::RunFilter.capability(),
            crate::extension_permissions::PROCESS
        );
        assert_eq!(
            Authority::CallServer.capability(),
            crate::extension_permissions::PROCESS
        );
        assert_eq!(Authority::Secret.phase(), "secret");
        assert_eq!(Authority::RunFilter.phase(), "process");

        // And an allowed one is dispatched, carrying the stamps its answer has to come back with.
        let shared = Arc::new(Shared::new(Arc::new(SlowSecrets {
            started: std::sync::mpsc::sync_channel(1).0,
            go: Mutex::new(std::sync::mpsc::sync_channel(1).1),
        })));
        held(&shared.loaded).insert("acme.one".into(), a_copy("acme.one"));
        let call = shared
            .screen(
                &json!({"type": "request", "extensionId": "acme.one", "requestId": "r1", "workspaceId": "w", "hostGeneration": 3, "method": "process.callServer", "params": {"profile": "fmt", "op": "format", "input": ""}})
                    .to_string(),
            )
            .authority();
        assert_eq!(call.which, Authority::CallServer);
        assert_eq!(call.extension_id, "acme.one");
        assert_eq!(call.request_id, Some(json!("r1")));
        assert_eq!(call.workspace_id, Some(json!("w")));
        assert_eq!(call.host_generation, Some(json!(3)));
    }
}

#[cfg(test)]
#[path = "extension_host_real_tests.rs"]
mod real_host;
