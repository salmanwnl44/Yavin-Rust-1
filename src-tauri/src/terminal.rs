//! The terminal's native session runtime (TERMINAL-01), speaking the contract in
//! `ide-terminal-protocol` (see ARCHITECTURE.md, "Terminal").
//!
//! One session is one PTY and the shell in it, and lives on four pieces:
//!
//! - the **commands** (`terminal_*`), which never wait on the process: they find the session,
//!   check its generation, and hand work over (starting and ending shells off the main thread);
//! - a **writer** thread per session, fed by a bounded queue: `terminal_write` only queues, so
//!   a shell that stops reading its input can never stall a command, the window or another
//!   terminal;
//! - a **reader** thread, which hands what the shell writes to the session's output stream
//!   (`terminal_stream`, TERMINAL-02): batched, numbered, delivered to each subscriber's own
//!   channel under flow control. The reader never delivers anything itself;
//! - a **reaper** thread, which waits for the shell to end, ends whatever it started, lets the
//!   reader drain, has the stream deliver the end -- after the last chunk -- and removes the
//!   session.
//!
//! A shell and everything it starts are one process tree: a Windows Job Object, and on Unix the
//! shell's own process group (portable-pty starts the shell as a session leader). The job ends
//! its processes when its handle closes, so a crash of Yavin leaves no shells behind.
//!
//! A shell that exits *by itself* releases its tree instead (TERM-6.1): `start notepad`, a GUI
//! editor, `gradle --daemon`, `adb start-server` or a detached dev server go on running, because
//! typing `exit` is not a request to end what was deliberately left running. Every ending the
//! user asked for -- Kill Terminal, closing a tab whose shell still runs, a page reload, Yavin
//! exiting -- still takes the whole tree. `Ending` is the one record of which happened.
//!
//! The map of sessions is locked only to look one up, add one or remove one; every session
//! has its own locks, so one terminal never waits on another.

#[cfg(test)]
use crate::terminal_stream::StreamStats;
use crate::terminal_stream::{Delivery, End, OutputStream, Sink, LIMITS};
use crate::{with_workspace, Workspace};
use ide_terminal_protocol::{
    require_current, Generation, LiveState, SubscriptionId, TerminalAckRequest,
    TerminalCloseRequest, TerminalDimensions, TerminalError, TerminalErrorCause, TerminalId,
    TerminalKillRequest, TerminalOpenRequest, TerminalProfile, TerminalResizeRequest,
    TerminalSession, TerminalSessionMetadata, TerminalSessionRuntime, TerminalState,
    TerminalStateChanged, TerminalSubscribeRequest, TerminalUnsubscribeRequest,
    TerminalWriteRequest,
};
// The form a working directory has to take for a process to start in it, and the form a tool
// is given one in as an argument. It lives with the process runner now, because the launchers
// that need it are not only this one (LANG-03).
use ide_workspace::paths::plain_form;
use portable_pty::{native_pty_system, Child, ChildKiller, CommandBuilder, MasterPty, PtySize};
use serde::Serialize;
use std::{
    collections::HashMap,
    env,
    io::{Read, Write},
    path::PathBuf,
    sync::{
        mpsc::{channel, sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError},
        Arc, Mutex, Weak,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::State;

/// The renderer's `EMPTY_WORKSPACE`: the window with no folder open.
pub const EMPTY_WORKSPACE: &str = "empty:";

/// Input waiting for a shell, in requests (each at most `MAX_WRITE_BYTES`). A shell that has
/// stopped reading gets this much queued and then refuses more until it reads again.
const INPUT_QUEUE: usize = 64;

/// How long a closed shell has to end by itself after being hung up before it is killed.
const CLOSE_GRACE: Duration = Duration::from_secs(2);

/// One PTY read. The output stream batches reads into chunks of up to `LIMITS.max_chunk_bytes`.
/// How long a stream of a shell that exited by itself is kept for a view that may attach.
///
/// Generous: this is a *leak* bound, not a feature timeout. A view that wants the replay
/// subscribes long before this, and one that has subscribed is never swept.
const ENDED_GRACE: Duration = Duration::from_secs(300);

/// How long app exit waits, in total, for pseudoconsoles to close (TERM-7.1).
const EXIT_HANG_UP: Duration = Duration::from_secs(2);

const READ_BUFFER: usize = 8192;

/// How long the reaper waits, once the shell has ended, for output to stop arriving. ConPTY
/// keeps its output open until its console host has finished, and a host still waiting for an
/// answer (a shell killed before the terminal answered its first cursor-position query) may never
/// finish; the end is reported regardless, and nothing of the generation follows it. Time spent
/// with the reader paused by backpressure does not count: that output is still coming.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

// ---------------------------------------------------------------------------------------------
// Subscribers

/// A subscriber's window: the channel it created and passed with its request. Every message is
/// already serialized (once, by the stream); a send that fails means the window has gone.
pub struct ChannelSink(pub Channel<InvokeResponseBody>);

impl Sink for ChannelSink {
    fn send(&self, message: &str) -> bool {
        self.0
            .send(InvokeResponseBody::Json(message.to_string()))
            .is_ok()
    }
}

// ---------------------------------------------------------------------------------------------
// Process trees

/// The shell and everything it starts.
struct ProcessTree {
    #[cfg(windows)]
    job: Option<ide_workspace::lsp_process::job::Job>,
    #[cfg(unix)]
    group: Option<i32>,
}

impl ProcessTree {
    /// Takes in the shell `pid`. On Windows the shell is put in a new kill-on-close job right
    /// after it starts; whatever it starts from then on is in the job. (A process it started in
    /// the instant before that would not be: portable-pty cannot start a shell suspended.)
    fn contain(pid: Option<u32>) -> ProcessTree {
        #[cfg(windows)]
        {
            let job = pid.and_then(|pid| {
                let job = ide_workspace::lsp_process::job::Job::new()?;
                job.assign_process_id(pid).then_some(job)
            });
            ProcessTree { job }
        }
        #[cfg(unix)]
        {
            ProcessTree {
                group: pid.map(|pid| pid as i32),
            }
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = pid;
            ProcessTree {}
        }
    }

    /// Ends every process in the tree now.
    fn kill(&self) {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
        #[cfg(unix)]
        if let Some(group) = self.group {
            // SAFETY: a plain signal to the shell's own process group.
            unsafe {
                libc::killpg(group, libc::SIGKILL);
            }
        }
    }

    /// Lets the tree's processes outlive Yavin, for a shell that exited by itself (TERM-6.1).
    ///
    /// On Windows that is clearing the job's kill-on-close limit. On Unix there is nothing to
    /// do: the group is only ever signalled deliberately, so processes in it already survive --
    /// the behaviour this restores on Windows is the one Unix always had.
    fn release(&self) {
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.release();
        }
    }

    /// Whether the tree still ends its processes when Yavin lets go of it.
    ///
    /// Read back from the kernel, so a test of the reaper's choice sees what actually happened
    /// to the job rather than a flag this side kept alongside it. `None` where there is no tree
    /// (no job could be made) or on a platform with no such notion.
    #[cfg(all(windows, test))]
    fn kills_on_close(&self) -> Option<bool> {
        self.job.as_ref().and_then(|job| job.kills_on_close())
    }

    /// Whether the shell is held in a tree that can be ended as a whole.
    fn is_contained(&self) -> bool {
        #[cfg(windows)]
        {
            self.job.is_some()
        }
        #[cfg(unix)]
        {
            self.group.is_some()
        }
        #[cfg(not(any(windows, unix)))]
        {
            false
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Sessions

struct Session {
    id: TerminalId,
    generation: Generation,
    metadata: TerminalSessionMetadata,
    started_at: u64,
    pid: Option<u32>,
    /// Bounded: see `INPUT_QUEUE`.
    input: SyncSender<Vec<u8>>,
    /// The next input piece this generation will accept, counted from zero (TERM-4.1).
    ///
    /// A paste is cut into pieces and each piece is its own `invoke`. Nothing promises concurrent
    /// invokes arrive in the order they were issued, so the order the shell sees was the order
    /// the webview happened to deliver -- a paste could reach the shell with its middle
    /// rearranged, and a shell cannot tell that from what the user typed.
    ///
    /// Lives on the `Session` rather than beside the registry because it is per *generation*: a
    /// restart starts a new `Session`, so the count starts again with it, and a piece left over
    /// from the generation before cannot block the new shell's first keystroke.
    next_sequence: Mutex<u64>,
    /// The PTY. `None` once hung up: dropping it closes the pseudoconsole (Windows) or the
    /// master (Unix), which tells the shell its terminal has gone.
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    tree: ProcessTree,
    state: Mutex<TerminalState>,
    dimensions: Mutex<TerminalDimensions>,
    /// This generation's output and lifecycle, in order, to its subscribers.
    stream: Arc<OutputStream>,
    /// Whether this generation's own exit takes what it started with it (TERM-6.2).
    ///
    /// Carried on the open request and kept here, so a session ends the way it was started: the
    /// user changing the setting does not change how terminals already running will end. Not
    /// read natively at reap time -- settings live in the webview's storage, and there is no
    /// native place to read them from.
    kill_process_tree_on_close: bool,
    /// How this generation is ending (TERM-6.1), set before `end` or the reaper acts on it.
    ///
    /// One answer rather than a pair of flags: this replaced a `closing` boolean that `close`,
    /// `kill` and `close_all` all set alike, so the reaper could not tell a shell the user
    /// deliberately left running from one they asked to be killed -- and killed the whole job
    /// either way.
    ending: Mutex<Ending>,
}

/// Why a generation is ending. `Natural` is also its value while it still runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ending {
    /// The shell exited by itself, or has not ended yet. What it started is left running.
    Natural,
    /// The tab was closed: hung up, then the whole job after `CLOSE_GRACE`, so closing a tab is
    /// not a way to leak processes.
    Closed,
    /// Kill Terminal: the whole job, now.
    Killed,
    /// The page reloaded, or Yavin is exiting: the whole job, now, and nothing is kept.
    AppExit,
}

impl Ending {
    /// Whether the user asked for this ending, which is what decides both that the replay is
    /// released rather than kept and that the process tree is killed rather than let go.
    fn requested(self) -> bool {
        !matches!(self, Ending::Natural)
    }
}

impl Session {
    fn ending(&self) -> Ending {
        *self.ending.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Records why this generation is ending, before it is ended.
    ///
    /// First writer wins: a tab closed while the shell was already exiting on its own is still a
    /// natural exit, and a kill that races the close is not downgraded by it.
    fn ending_is(&self, reason: Ending) {
        let mut ending = self.ending.lock().unwrap_or_else(|e| e.into_inner());
        if *ending == Ending::Natural && reason != Ending::Natural {
            *ending = reason;
        }
    }

    fn state(&self) -> TerminalState {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Takes one step of the state machine, reporting the live ones; `false` if the step is not
    /// allowed from where the session is (a second close, say).
    fn advance(&self, to: TerminalState) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.can_transition(to) {
            return false;
        }
        *state = to;
        // Reported under the lock, so two steps are always reported in the order taken.
        let live = match to {
            TerminalState::Running => Some(LiveState::Running { pid: self.pid }),
            TerminalState::Exiting => Some(LiveState::Exiting),
            _ => None,
        };
        if let Some(state) = live {
            self.stream.live(TerminalStateChanged {
                session_id: self.id.clone(),
                generation: self.generation,
                state,
            });
        }
        true
    }

    fn hang_up(&self) {
        let master = self.master.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(master);
    }

    /// Hangs up on a thread of its own, signalling when it is done.
    ///
    /// Dropping the master closes the pseudoconsole, and `ClosePseudoConsole` can wait on the
    /// console host -- which, if the shell still has output in flight, is itself waiting. The
    /// reaper has always done this on its own thread for that reason (see `reap`); `end` did it
    /// inline, including from the event-loop thread at app exit, where that wait is the window
    /// refusing to go away. So every hang-up goes off-thread now (TERM-7.1).
    fn hang_up_off_thread(self: &Arc<Self>) -> Receiver<()> {
        let (done, wait) = channel();
        let session = self.clone();
        thread::spawn(move || {
            session.hang_up();
            // The receiver is dropped by a caller that stopped waiting; nothing to report to.
            let _ = done.send(());
        });
        wait
    }

    /// Ends the session: hung up gently, then killed if still there after `CLOSE_GRACE`; or,
    /// `forced`, its whole process tree at once. The reaper reports the end either way.
    ///
    /// The returned channel reports when the hang-up finished, for a caller that must bound how
    /// long it waits (`close_all`). Dropping it is how a caller says it will not wait.
    fn end(self: &Arc<Self>, forced: bool) -> Receiver<()> {
        self.advance(TerminalState::Exiting);
        if forced {
            self.kill_now();
            return self.hang_up_off_thread();
        }
        let wait = self.hang_up_off_thread();
        let session: Weak<Session> = Arc::downgrade(self);
        thread::spawn(move || {
            thread::sleep(CLOSE_GRACE);
            // Gone already when the reaper has finished with it.
            if let Some(session) = session.upgrade() {
                session.kill_now();
            }
        });
        wait
    }

    fn kill_now(&self) {
        self.tree.kill();
        // The shell itself, should it not be in a tree (or the tree could not be ended).
        let _ = self.killer.lock().unwrap_or_else(|e| e.into_inner()).kill();
    }

    fn snapshot(&self) -> TerminalSession {
        TerminalSession {
            metadata: self.metadata.clone(),
            runtime: TerminalSessionRuntime {
                generation: self.generation,
                state: self.state(),
                pid: self.pid,
                dimensions: *self.dimensions.lock().unwrap_or_else(|e| e.into_inner()),
                started_at: self.started_at,
                exit_code: None,
            },
        }
    }
}

#[derive(Default)]
struct Registry {
    sessions: HashMap<TerminalId, Arc<Session>>,
    /// Every subscription's stream, kept after the stream ends so a late acknowledgement is
    /// recognised (and harmless) rather than unknown. Pruned of finished streams as it grows.
    subscriptions: HashMap<SubscriptionId, Arc<OutputStream>>,
    /// The newest generation each id has had, kept after its session ends, so an open naming an
    /// older one -- a late request from before a restart -- is refused rather than run.
    newest: HashMap<TerminalId, Generation>,
    /// The stream of a session that ended by itself, kept (with its bounded replay) until the
    /// session is closed, so a view can attach to it and show how it ended. With the moment it
    /// was parked, for the sweep below.
    ended: HashMap<TerminalId, (Instant, Arc<OutputStream>)>,
}

/// Every terminal session of the application.
#[derive(Default, Clone)]
pub struct Terminals(Arc<Mutex<Registry>>);

impl Terminals {
    fn registry(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn find(&self, id: &TerminalId) -> Option<Arc<Session>> {
        self.registry().sessions.get(id).cloned()
    }

    /// The shell pid of every terminal still running (WS-9.2), for the Ports view's kill
    /// guard. The sessions are taken out from under the registry's lock before any of them is
    /// asked for its state, which locks the session's own.
    ///
    /// It is the shell's pid, not the pids of what the user ran in it: the guard walks up from
    /// a port's process to find the terminal above it.
    pub fn pids(&self) -> Vec<u32> {
        let sessions: Vec<Arc<Session>> = self.registry().sessions.values().cloned().collect();
        sessions
            .iter()
            .filter(|session| session.state() == TerminalState::Running)
            .filter_map(|session| session.pid)
            .collect()
    }

    /// The session a write or resize may act on: the request's own generation, still running.
    fn running(
        &self,
        id: &TerminalId,
        generation: Generation,
    ) -> Result<Arc<Session>, TerminalError> {
        let gone = || {
            TerminalError::new(
                TerminalErrorCause::InvalidSession,
                "That terminal is no longer running.",
            )
        };
        let session = self.find(id).ok_or_else(gone)?;
        require_current(generation, session.generation)?;
        if session.state() != TerminalState::Running {
            return Err(TerminalError::new(
                TerminalErrorCause::SessionEnded,
                "That terminal has ended.",
            ));
        }
        Ok(session)
    }

    /// Records a subscription's stream, dropping finished streams once there are many.
    ///
    /// The 256-entry pass is the backstop, not the mechanism: `forget_subscription` removes an
    /// id as it is unsubscribed, so an id of a *live* stream no longer stays forever and this
    /// pass -- which locks every stream from the caller's thread -- is reached far less often
    /// (TERM-7.1).
    fn record(&self, id: SubscriptionId, stream: Arc<OutputStream>) {
        let mut registry = self.registry();
        if registry.subscriptions.len() >= 256 {
            registry
                .subscriptions
                .retain(|_, stream| !stream.is_finished());
        }
        registry.subscriptions.insert(id, stream);
    }

    /// Drops a subscription's entry: it has unsubscribed, so no acknowledgement follows.
    fn forget_subscription(&self, id: &SubscriptionId) {
        self.registry().subscriptions.remove(id);
    }

    fn stream_of(&self, id: &SubscriptionId) -> Result<Arc<OutputStream>, TerminalError> {
        self.registry()
            .subscriptions
            .get(id)
            .cloned()
            .ok_or_else(|| {
                TerminalError::new(
                    TerminalErrorCause::InvalidSession,
                    "There is no such subscription.",
                )
            })
    }

    /// Removes `session` if it is still the one registered under its id. Unless it was closed,
    /// its stream is kept for views to attach to until the session is closed.
    fn forget(&self, session: &Arc<Session>) {
        let mut registry = self.registry();
        Self::sweep_ended(&mut registry, ENDED_GRACE);
        if registry
            .sessions
            .get(&session.id)
            .is_some_and(|current| Arc::ptr_eq(current, session))
        {
            registry.sessions.remove(&session.id);
            if session.ending().requested() {
                session.stream.release();
                // The renderer asked for this close, so it has let the id go -- and it never
                // reuses one (`terminal-<time>-<n>`). Only a restart reuses an id, and that
                // happens while the session is still held, so the guard still covers it.
                registry.newest.remove(&session.id);
            } else {
                registry
                    .ended
                    .insert(session.id.clone(), (Instant::now(), session.stream.clone()));
            }
        } else {
            session.stream.release();
        }
    }

    /// Releases parked streams nobody is attached to and nobody will close (TERM-7.1).
    ///
    /// A stream lands in `ended` when a shell exits by itself, so a view can attach and show how
    /// it ended; `close` releases it when the tab goes. Nothing releases one whose view never
    /// came back -- a page that closed, a renderer that crashed. Rather than trust that every
    /// park is matched by a close, this sweeps: parked longer than `ENDED_GRACE` with no
    /// subscriber, and it is freed. So the class of leak the atomic transition above fixes
    /// cannot come back through some other path either.
    ///
    /// Called from the registry operations rather than a timer: a leak only matters while the
    /// process is doing something, and a thread here would be one more thing to shut down.
    /// Takes `registry` already locked, so a caller holding it does not deadlock.
    ///
    /// `grace` is a parameter so a test can sweep without waiting out `ENDED_GRACE` or
    /// back-dating a clock; the production callers all pass that constant.
    fn sweep_ended(registry: &mut Registry, grace: Duration) {
        let now = Instant::now();
        let stale: Vec<TerminalId> = registry
            .ended
            .iter()
            .filter(|(_, (parked, stream))| {
                now.duration_since(*parked) >= grace && stream.has_no_subscriber()
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            if let Some((_, stream)) = registry.ended.remove(&id) {
                stream.release();
                registry.newest.remove(&id);
            }
        }
    }

    /// Marks a live session as ending for `reason`, under the lock `forget` takes.
    ///
    /// `None` when the session is no longer registered -- the reaper got there first -- which
    /// tells the caller to take the already-ended path instead (TERM-7.1).
    ///
    /// The lookup and the marking have to be one step. `close` used to `find` (taking and
    /// releasing the registry lock) and *then* mark, and `forget` reads the reason under that
    /// same lock to decide whether to release the stream or park it in `ended`. A reaper running
    /// between the two parked a stream the renderer had already forgotten, and only
    /// `release_ended` frees one -- which nobody would ever call for it.
    fn mark_ending(
        &self,
        id: &TerminalId,
        generation: Generation,
        reason: Ending,
    ) -> Option<Arc<Session>> {
        let registry = self.registry();
        let session = registry
            .sessions
            .get(id)
            .filter(|session| session.generation == generation)
            .cloned()?;
        session.ending_is(reason);
        Some(session)
    }

    /// Releases the kept stream of an ended session, if it is of `generation`.
    fn release_ended(&self, id: &TerminalId, generation: Generation) -> bool {
        let mut registry = self.registry();
        if registry
            .ended
            .get(id)
            .is_some_and(|(_, stream)| stream.generation() == generation)
        {
            if let Some((_, stream)) = registry.ended.remove(id) {
                stream.release();
                registry.newest.remove(id);
            }
            return true;
        }
        false
    }
}

/// What a launch is checked against: where the window's workspace is, and which shells exist.
pub struct Launch {
    /// The workspace's root, or the user's home with no folder open.
    pub root: PathBuf,
    /// The window's workspace, spelled as the renderer spells it (`EMPTY_WORKSPACE` with none).
    pub workspace_id: String,
    pub shells: Vec<Shell>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn pty_size(dimensions: TerminalDimensions) -> PtySize {
    PtySize {
        rows: dimensions.rows,
        cols: dimensions.cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// A portable-pty failure as a typed error: an OS failure by its kind, anything else as
/// `cause` with the given sentence -- never the library's own text.
fn pty_error(cause: TerminalErrorCause, doing: &str, error: &anyhow::Error) -> TerminalError {
    match error.root_cause().downcast_ref::<std::io::Error>() {
        Some(io) => TerminalError::from_io(cause, doing, io),
        None => TerminalError::new(cause, format!("{doing}.")),
    }
}

/// Opens a generation of a session: checks everything, starts the shell in its process tree,
/// and starts the session's threads. `subscriber` -- the opener, the workspace's
/// TerminalService -- is sent the generation's lifecycle; views attach with `subscribe`.
/// Answers the session, already `Running`.
pub fn open(
    terminals: &Terminals,
    request: TerminalOpenRequest,
    launch: Launch,
    subscriber: (SubscriptionId, Arc<dyn Sink>),
) -> Result<TerminalSession, TerminalError> {
    if terminals
        .registry()
        .subscriptions
        .get(&subscriber.0)
        .is_some_and(|stream| !stream.is_finished())
    {
        return Err(TerminalError::protocol("That subscription already exists."));
    }
    if request.workspace_id != launch.workspace_id {
        return Err(TerminalError::new(
            TerminalErrorCause::InvalidWorkspace,
            "That terminal belongs to a workspace that is no longer open.",
        ));
    }
    if let Some(profile) = &request.profile {
        profile.validate()?;
    }
    let shell = resolve_shell(
        request.profile.as_ref().map(|p| p.executable.as_str()),
        &launch.shells,
    )?;
    let args = launch_args(&shell, request.profile.as_ref())?;
    let executable = shell.path.clone();
    let cwd = resolve_cwd(
        request
            .cwd
            .as_deref()
            .or(request.profile.as_ref().and_then(|p| p.cwd.as_deref())),
        launch.root,
    )?;

    // Claim the generation before starting anything, so two opens of one id cannot both run.
    let replaced = {
        let mut registry = terminals.registry();
        let newest = registry.newest.get(&request.session_id).copied();
        if !request.generation.is_newer_than(newest) {
            return Err(TerminalError::protocol(
                "That terminal launch is older than one already started.",
            ));
        }
        registry
            .newest
            .insert(request.session_id.clone(), request.generation);
        if let Some((_, stream)) = registry.ended.remove(&request.session_id) {
            stream.release();
        }
        registry.sessions.remove(&request.session_id)
    };
    // A restart: the previous generation ends, all of it.
    if let Some(previous) = replaced {
        previous.end(true);
    }

    let pair = native_pty_system()
        .openpty(pty_size(request.dimensions))
        .map_err(|e| {
            pty_error(
                TerminalErrorCause::SpawnFailed,
                "Cannot open a terminal",
                &e,
            )
        })?;
    let shell_name = std::path::Path::new(&executable)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| executable.clone());

    // The shell is started as itself. Arguments come only from a profile, never from an
    // interpolated command line, so there is no string to inject into.
    let mut command = CommandBuilder::new(&executable);
    for argument in &args {
        command.arg(argument);
    }
    command.cwd(&cwd);
    command.env("TERM", "xterm-256color");
    command.env("COLORTERM", "truecolor");
    if let Some(profile) = &request.profile {
        for (name, value) in
            expanded_env(&profile.env, cfg!(windows), |name| std::env::var(name).ok())
        {
            command.env(name, value);
        }
    }
    let starting = format!("Cannot start {shell_name}");
    // One process created at a time, Yavin-wide: see `process::creating_a_process`. A shell is
    // the process a user is most likely to start while something else of Yavin's is starting
    // one, and this is a console process, which inherits whatever is inheritable just then.
    let creating = ide_workspace::process::creating_a_process();
    let child = pair
        .slave
        .spawn_command(command)
        .map_err(|e| pty_error(TerminalErrorCause::SpawnFailed, &starting, &e));
    drop(creating);
    let child = child?;
    drop(pair.slave);
    let pid = child.process_id();
    // Contained before anything else happens, so a failure below still ends it all.
    let tree = ProcessTree::contain(pid);

    let killer = child.clone_killer();
    let fail = |error: TerminalError, mut killer: Box<dyn ChildKiller + Send + Sync>| {
        tree.kill();
        let _ = killer.kill();
        error
    };
    let reader = match pair.master.try_clone_reader() {
        Ok(reader) => reader,
        Err(e) => {
            return Err(fail(
                pty_error(TerminalErrorCause::SpawnFailed, &starting, &e),
                killer,
            ))
        }
    };
    let writer = match pair.master.take_writer() {
        Ok(writer) => writer,
        Err(e) => {
            return Err(fail(
                pty_error(TerminalErrorCause::SpawnFailed, &starting, &e),
                killer,
            ))
        }
    };

    let (input, queued) = sync_channel::<Vec<u8>>(INPUT_QUEUE);
    let subscription = subscriber.0.clone();
    let stream = OutputStream::start(
        request.session_id.clone(),
        request.generation,
        LIMITS.clone(),
        (subscriber.0, subscriber.1, Delivery::Lifecycle),
    );
    let session = Arc::new(Session {
        id: request.session_id.clone(),
        generation: request.generation,
        metadata: TerminalSessionMetadata {
            session_id: request.session_id.clone(),
            workspace_id: request.workspace_id.clone(),
            profile: request.profile.clone(),
            cwd: request.cwd.clone(),
        },
        started_at: now_ms(),
        pid,
        input,
        next_sequence: Mutex::new(0),
        master: Mutex::new(Some(pair.master)),
        killer: Mutex::new(killer),
        tree,
        state: Mutex::new(TerminalState::Spawning),
        dimensions: Mutex::new(request.dimensions),
        stream: stream.clone(),
        kill_process_tree_on_close: request.kill_process_tree_on_close,
        ending: Mutex::new(Ending::Natural),
    });

    {
        let mut registry = terminals.registry();
        // A newer open of the same id arrived while this one was starting: it wins.
        if registry.newest.get(&session.id) != Some(&session.generation) {
            drop(registry);
            session.kill_now();
            stream.finish(End::Error(TerminalError::new(
                TerminalErrorCause::InvalidSession,
                "That terminal was started again before this launch finished.",
            )));
            return Err(TerminalError::new(
                TerminalErrorCause::InvalidSession,
                "That terminal was started again before this launch finished.",
            ));
        }
        registry
            .sessions
            .insert(session.id.clone(), session.clone());
    }
    terminals.record(subscription, stream);
    // `Running` is reported before any output can be: the reader starts after it.
    session.advance(TerminalState::Running);

    thread::spawn(move || write_input(queued, writer));
    let (drained, drain) = sync_channel::<()>(1);
    {
        let session = session.clone();
        thread::spawn(move || {
            read_output(&session, reader);
            let _ = drained.send(());
        });
    }
    {
        let session = session.clone();
        let terminals = terminals.clone();
        thread::spawn(move || reap(&terminals, &session, child, drain));
    }
    Ok(session.snapshot())
}

/// The writer: takes queued input in order until the session goes or the shell stops taking it.
fn write_input(queued: Receiver<Vec<u8>>, mut writer: Box<dyn Write + Send>) {
    for bytes in queued {
        if writer
            .write_all(&bytes)
            .and_then(|()| writer.flush())
            .is_err()
        {
            break;
        }
    }
}

/// The reader: hands every read, untouched, to the session's output stream, which may make it
/// wait (backpressure) but never makes it deliver anything. Stops when the PTY has nothing more
/// or the stream's input has been closed.
fn read_output(session: &Session, mut reader: Box<dyn Read + Send>) {
    let mut buffer = vec![0u8; READ_BUFFER];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(count) => {
                if !session.stream.push(&buffer[..count]) {
                    return;
                }
            }
        }
    }
}

/// The reaper: waits for the shell, then ends everything it started, hangs up so the reader
/// drains to its end, and has the stream deliver the end after the last chunk.
fn reap(
    terminals: &Terminals,
    session: &Arc<Session>,
    mut child: Box<dyn Child + Send + Sync>,
    drain: Receiver<()>,
) {
    let status = child.wait();
    session.advance(TerminalState::Exiting);
    // The shell is gone. What it started outlives it only when the shell exited by itself
    // (TERM-6.1): `start notepad`, a GUI editor, `gradle --daemon`, `adb start-server`, a
    // detached dev server. Typing `exit` is not a request to end those.
    //
    // Every ending the user asked for -- Kill Terminal, a tab closed while the shell ran, the
    // page reloading, Yavin exiting -- still takes the whole job. So is a shell that was
    // already being closed when it exited: `end(false)` hung it up, and the grace timer is
    // still coming for the job.
    //
    // `terminal.killProcessTreeOnClose` makes the strict behaviour available to anyone who wants
    // a terminal to leave nothing behind (TERM-6.2). It governs only this case: the endings the
    // user asked for are above, so no setting can leak processes.
    if session.ending().requested() || session.kill_process_tree_on_close {
        session.tree.kill();
    } else {
        session.tree.release();
    }
    // Closing the pseudoconsole is what lets a ConPTY reader reach its end. Closed apart from
    // the reaper: closing it can wait on the console host.
    {
        let session = session.clone();
        thread::spawn(move || session.hang_up());
    }
    let mut quiet_since = Instant::now();
    loop {
        match drain.recv_timeout(Duration::from_millis(100)) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                if session.stream.reader_paused() {
                    quiet_since = Instant::now();
                } else if quiet_since.elapsed() >= DRAIN_TIMEOUT {
                    break;
                }
            }
        }
    }
    session.stream.close_input();
    terminals.forget(session);
    match status {
        Ok(status) => {
            if session.advance(TerminalState::Exited) {
                // Windows exit codes are 32-bit unsigned; the contract carries them as i32.
                session
                    .stream
                    .finish(End::Exit(Some(status.exit_code() as i32)));
            }
        }
        Err(error) => {
            if session.advance(TerminalState::Failed) {
                session.stream.finish(End::Error(TerminalError::from_io(
                    TerminalErrorCause::ProcessFailed,
                    "Lost track of the shell",
                    &error,
                )));
            }
        }
    }
}

/// Queues input for the shell; never waits for the shell to read it.
///
/// Three answers, and the caller does something different with each (TERM-4.1):
///
/// - `Ok`: queued, and the sequence advanced.
/// - `WriteQueueFull`: queued *nothing*. Wait, then send this same piece again.
/// - `WriteFailed` / `ProtocolError`: do not send this piece again.
///
/// The sequence is checked and advanced under one lock held across the `try_send`, so a refused
/// piece never advances it and a concurrent piece cannot slip between the check and the send.
pub fn write(terminals: &Terminals, request: TerminalWriteRequest) -> Result<(), TerminalError> {
    request.validate()?;
    let session = terminals.running(&request.session_id, request.generation)?;
    let mut next = session
        .next_sequence
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if request.sequence != *next {
        // Nothing is queued. Out of order is a protocol error rather than a retry answer: the
        // caller holds the pieces and knows which one is next, so this says its queue is wrong,
        // not that the shell is busy.
        return Err(TerminalError::protocol(format!(
            "That terminal expects input piece {} next, not {}.",
            *next, request.sequence
        )));
    }
    match session.input.try_send(request.data.into_bytes()) {
        Ok(()) => {
            *next += 1;
            Ok(())
        }
        // The sequence does NOT advance: this piece was not queued, and the caller is expected
        // to send it again. Advancing here would make the retry itself out of order.
        Err(TrySendError::Full(_)) => Err(TerminalError::new(
            TerminalErrorCause::WriteQueueFull,
            "The shell is not reading its input. Try again when it is.",
        )),
        Err(TrySendError::Disconnected(_)) => Err(TerminalError::new(
            TerminalErrorCause::WriteFailed,
            "The shell has stopped taking input.",
        )),
    }
}

pub fn resize(terminals: &Terminals, request: TerminalResizeRequest) -> Result<(), TerminalError> {
    let session = terminals.running(&request.session_id, request.generation)?;
    let master = session.master.lock().unwrap_or_else(|e| e.into_inner());
    let Some(master) = master.as_ref() else {
        return Err(TerminalError::new(
            TerminalErrorCause::InvalidSession,
            "That terminal is no longer running.",
        ));
    };
    master.resize(pty_size(request.dimensions)).map_err(|e| {
        pty_error(
            TerminalErrorCause::ResizeFailed,
            "Cannot resize the terminal",
            &e,
        )
    })?;
    *session.dimensions.lock().unwrap_or_else(|e| e.into_inner()) = request.dimensions;
    Ok(())
}

/// Ends a generation gently, and lets go of it once it has ended. Closing a session that has
/// already ended releases what was kept of it; a stale generation is left alone.
pub fn close(terminals: &Terminals, request: TerminalCloseRequest) {
    if let Some(session) =
        terminals.mark_ending(&request.session_id, request.generation, Ending::Closed)
    {
        session.end(false);
    } else {
        // Either it had already ended, or the reaper forgot it between this call arriving and
        // the lock being taken -- in which case its stream is parked in `ended` and this is what
        // releases it.
        terminals.release_ended(&request.session_id, request.generation);
    }
}

/// Ends a generation and everything it started, now, and lets go of it once it has ended. A
/// stale generation is left alone.
pub fn kill(terminals: &Terminals, request: TerminalKillRequest) -> Result<(), TerminalError> {
    // Marked under the registry lock, for the race `close` describes: the reaper reads the
    // reason under that same lock.
    if let Some(session) =
        terminals.mark_ending(&request.session_id, request.generation, Ending::Killed)
    {
        if !session.tree.is_contained() && session.pid.is_none() {
            return Err(TerminalError::new(
                TerminalErrorCause::TerminationFailed,
                "Cannot end that terminal's processes.",
            ));
        }
        session.end(true);
    } else {
        terminals.release_ended(&request.session_id, request.generation);
    }
    Ok(())
}

/// Attaches a view to a session's generation, running or ended: it is first sent the bounded
/// replay (its `Running`, recent output, and its end if it has ended), then live output, in its
/// own stream with its own window.
pub fn subscribe(
    terminals: &Terminals,
    request: TerminalSubscribeRequest,
    sink: Arc<dyn Sink>,
) -> Result<(), TerminalError> {
    let stream = {
        let registry = terminals.registry();
        registry
            .sessions
            .get(&request.session_id)
            .map(|session| session.stream.clone())
            .or_else(|| {
                registry
                    .ended
                    .get(&request.session_id)
                    .map(|(_, stream)| stream.clone())
            })
    }
    .ok_or_else(|| {
        TerminalError::new(
            TerminalErrorCause::InvalidSession,
            "That terminal is no longer running.",
        )
    })?;
    require_current(request.generation, stream.generation())?;
    stream.subscribe(
        request.subscription_id.clone(),
        sink,
        Delivery::Output,
        true,
    )?;
    terminals.record(request.subscription_id, stream);
    Ok(())
}

/// Ends one subscription; the session and its other subscribers go on. Idempotent.
pub fn unsubscribe(terminals: &Terminals, request: TerminalUnsubscribeRequest) {
    if let Ok(stream) = terminals.stream_of(&request.subscription_id) {
        stream.unsubscribe(&request.subscription_id);
    }
    // The entry was only there so a late acknowledgement would be recognised; an unsubscribe
    // says none is coming, so it goes now rather than waiting for the 256-entry pass.
    terminals.forget_subscription(&request.subscription_id);
}

/// A subscriber's cumulative acknowledgement (see `OutputStream::ack`).
pub fn ack(terminals: &Terminals, request: TerminalAckRequest) -> Result<(), TerminalError> {
    terminals.stream_of(&request.subscription_id)?.ack(
        &request.subscription_id,
        request.generation,
        request.seq,
    )
}

/// What a session's output stream is doing; for development and tests, never content.
///
/// Not a command any more (WS-12.1): it was registered in release while nothing in the window
/// called it. `terminal_tests.rs` still reads it, so it is gated to the tests that do.
#[cfg(test)]
pub fn stats(terminals: &Terminals, id: &TerminalId) -> Option<StreamStats> {
    terminals.find(id).map(|session| session.stream.stats())
}

/// The one webview that may open a terminal, as `capabilities/default.json` grants it.
///
/// `commands.rs`'s capability test pins that file to exactly this window, so an extension's own
/// panel has none of Yavin's commands and can hold no session. That is what makes it safe for a
/// page load in this window to end every session (TERM-7.1): within a process there is one such
/// window, and sessions record the workspace they belong to, not the webview.
pub const TERMINAL_WINDOW: &str = "main";

/// Ends every session now and keeps nothing: the page reloaded, or Yavin is exiting.
pub fn close_all(terminals: &Terminals) {
    let (sessions, ended): (Vec<_>, Vec<_>) = {
        let mut registry = terminals.registry();
        (
            registry.sessions.values().cloned().collect(),
            registry
                .ended
                .drain()
                .map(|(_, (_, stream))| stream)
                .collect(),
        )
    };
    // The tree of each is killed before its hang-up (`end(true)` does that first), so what is
    // waited for here is only the pseudoconsole closing. Bounded: a console host that will not
    // finish must not be what keeps the window on screen. Past the bound the process exits and
    // the OS closes the handles -- the shells are already dead.
    let waits: Vec<Receiver<()>> = sessions
        .into_iter()
        .map(|session| {
            session.ending_is(Ending::AppExit);
            session.end(true)
        })
        .collect();
    let deadline = Instant::now() + EXIT_HANG_UP;
    for wait in waits {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || wait.recv_timeout(left).is_err() {
            break;
        }
    }
    for stream in ended {
        stream.release();
    }
}

// ---------------------------------------------------------------------------------------------
// Shells and folders

/// What kind of shell a program is: what decides its login flag, nothing else.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ShellKind {
    Cmd,
    PowerShell,
    Pwsh,
    Bash,
    Zsh,
    Fish,
    Sh,
    Other,
}

impl ShellKind {
    /// The kind of `path`, by its file name.
    pub fn of(path: &str) -> ShellKind {
        let name = std::path::Path::new(path)
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        match name.as_str() {
            "cmd" => ShellKind::Cmd,
            "powershell" => ShellKind::PowerShell,
            "pwsh" => ShellKind::Pwsh,
            "bash" => ShellKind::Bash,
            "zsh" => ShellKind::Zsh,
            "fish" => ShellKind::Fish,
            "sh" | "dash" | "ksh" => ShellKind::Sh,
            _ => ShellKind::Other,
        }
    }

    /// The flag that starts this shell as a login shell, if it has such a mode. cmd and
    /// PowerShell do not: Windows has no login-shell concept to translate to.
    pub fn login_flag(self) -> Option<&'static str> {
        match self {
            ShellKind::Bash | ShellKind::Zsh | ShellKind::Fish | ShellKind::Sh => Some("-l"),
            _ => None,
        }
    }
}

/// One shell discovery knows of (TERMINAL-05): found or not, and why not. Discovery answers
/// "what shells are there"; how one is launched is a profile's business.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Shell {
    /// A display name to suggest; profiles carry their own.
    pub name: String,
    pub path: String,
    pub kind: ShellKind,
    /// "windows" or "unix".
    pub platform: &'static str,
    pub available: bool,
    /// Why it is not available, fit to show.
    pub reason: Option<String>,
    /// The platform's default among the available shells (exactly one, when any is available).
    pub is_default: bool,
}

const PLATFORM: &str = if cfg!(windows) { "windows" } else { "unix" };

/// Whether two paths name the same program, ignoring separator style and case.
/// Windows is case-insensitive and the panel may echo a path back in either form.
fn same_path(one: &str, other: &str) -> bool {
    one.replace(char::from(92), "/")
        .eq_ignore_ascii_case(&other.replace(char::from(92), "/"))
}

/// The first entry of `PATH` that holds `program`, if any.
fn find_on_path(program: &str) -> Option<PathBuf> {
    env::var_os("PATH").and_then(|paths| {
        env::split_paths(&paths)
            .map(|directory| directory.join(program))
            .find(|candidate| candidate.is_file())
    })
}

/// A candidate shell: the first of `places` that exists, or, if none does, unavailable with the
/// reason. `places` are where this one shell may be; none is ever another shell.
fn candidate(shells: &mut Vec<Shell>, name: &str, places: Vec<Option<PathBuf>>, missing: &str) {
    let known: Vec<PathBuf> = places.into_iter().flatten().collect();
    let found = known.iter().find(|path| path.is_file());
    let (path, available, reason) = match found {
        Some(path) => (path.to_string_lossy().into_owned(), true, None),
        None => (
            known
                .first()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
            false,
            Some(missing.to_string()),
        ),
    };
    // The same shell can be reached by several names; it is offered once.
    if available
        && shells
            .iter()
            .any(|shell| shell.available && same_path(&shell.path, &path))
    {
        return;
    }
    shells.push(Shell {
        name: name.to_string(),
        kind: ShellKind::of(&path),
        path,
        platform: PLATFORM,
        available,
        reason,
        is_default: false,
    });
}

/// Every shell discovery looks for on this platform, found or not, best first. The platform
/// default is the first one found ($SHELL on Unix; the Command Prompt on Windows, as it always
/// has been -- a profile can make any other shell the default).
pub fn discover_shells() -> Vec<Shell> {
    let mut shells = Vec::new();
    if cfg!(windows) {
        let var = |name: &str| env::var_os(name).map(PathBuf::from);
        let system = var("SystemRoot");
        candidate(
            &mut shells,
            "Command Prompt",
            vec![
                var("COMSPEC"),
                system
                    .as_ref()
                    .map(|root| root.join("System32").join("cmd.exe")),
            ],
            "cmd.exe was not found.",
        );
        candidate(
            &mut shells,
            "PowerShell",
            vec![
                find_on_path("pwsh.exe"),
                var("ProgramFiles").map(|root| root.join("PowerShell").join("7").join("pwsh.exe")),
            ],
            "PowerShell 7 (pwsh.exe) is not installed.",
        );
        candidate(
            &mut shells,
            "Windows PowerShell",
            vec![system.as_ref().map(|root| {
                root.join("System32")
                    .join("WindowsPowerShell")
                    .join("v1.0")
                    .join("powershell.exe")
            })],
            "Windows PowerShell was not found.",
        );
        let git_bash =
            |root: Option<PathBuf>| root.map(|root| root.join("Git").join("bin").join("bash.exe"));
        candidate(
            &mut shells,
            "Git Bash",
            vec![
                git_bash(var("ProgramFiles")),
                git_bash(var("ProgramFiles(x86)")),
                // A per-user Git for Windows install.
                git_bash(var("LOCALAPPDATA").map(|root| root.join("Programs"))),
            ],
            "Git Bash (Git for Windows) is not installed.",
        );
    } else {
        if let Some(shell) = env::var_os("SHELL").map(PathBuf::from) {
            let name = shell
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Default shell".into());
            candidate(
                &mut shells,
                &name,
                vec![Some(shell)],
                "$SHELL names a program that is not there.",
            );
        }
        for (name, path) in [
            ("zsh", "/bin/zsh"),
            ("bash", "/bin/bash"),
            ("fish", "/usr/bin/fish"),
            ("sh", "/bin/sh"),
        ] {
            candidate(
                &mut shells,
                name,
                vec![Some(PathBuf::from(path))],
                &format!("{path} was not found."),
            );
        }
    }
    if let Some(first) = shells.iter_mut().find(|shell| shell.available) {
        first.is_default = true;
    }
    shells
}

/// The shells that can be started: the program allowlist. A terminal can only be started with
/// a program that appears here. (What the shell is then told to do -- by a profile's arguments
/// or by typing -- is the user's own authority.)
pub fn available_shells() -> Vec<Shell> {
    discover_shells()
        .into_iter()
        .filter(|shell| shell.available)
        .collect()
}

/// Accepts only a shell this machine actually offers. Without a request, the platform default.
pub fn resolve_shell(requested: Option<&str>, offered: &[Shell]) -> Result<Shell, TerminalError> {
    let Some(default) = offered
        .iter()
        .find(|shell| shell.is_default)
        .or_else(|| offered.first())
    else {
        return Err(TerminalError::new(
            TerminalErrorCause::ShellUnavailable,
            "No shell could be found on this system.",
        ));
    };
    let Some(requested) = requested.filter(|name| !name.is_empty()) else {
        return Ok(default.clone());
    };
    offered
        .iter()
        .find(|shell| same_path(&shell.path, requested))
        .cloned()
        .ok_or_else(|| {
            TerminalError::new(
                TerminalErrorCause::ShellUnavailable,
                "That shell is not available on this system.",
            )
        })
}

/// A profile's arguments, as the shell is started with them: the login flag first, when asked
/// for and the shell has one, then the profile's own, each its own argument -- never joined into
/// a command line.
pub fn launch_args(
    shell: &Shell,
    profile: Option<&TerminalProfile>,
) -> Result<Vec<String>, TerminalError> {
    let Some(profile) = profile else {
        return Ok(Vec::new());
    };
    let mut args = Vec::new();
    if profile.login {
        let Some(flag) = shell.kind.login_flag() else {
            return Err(TerminalError::protocol(format!(
                "{} has no login mode.",
                shell.name
            )));
        };
        args.push(flag.to_string());
    }
    args.extend(profile.args.iter().cloned());
    Ok(args)
}

/// Where a terminal should start when no workspace folder is open: the user's home
/// directory, falling back to the process's own current directory.
fn default_cwd() -> PathBuf {
    let home = if cfg!(windows) {
        env::var_os("USERPROFILE")
    } else {
        env::var_os("HOME")
    };
    home.map(PathBuf::from)
        .filter(|path| path.is_dir())
        .or_else(|| env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Where a terminal starts. Must be a directory that exists: a missing or file path would
/// otherwise fail deep inside the spawn with a message that names nothing useful.
fn resolve_cwd(requested: Option<&str>, fallback: PathBuf) -> Result<PathBuf, TerminalError> {
    let invalid = |message: String| TerminalError::new(TerminalErrorCause::InvalidCwd, message);
    let Some(requested) = requested.filter(|path| !path.is_empty()) else {
        // The fallback is usually the workspace root -- which may be gone: a folder deleted or
        // renamed while it was open (TERM-7.1). Unchecked, that failed deep inside the spawn as
        // "Cannot start <shell>: not found", which names the shell and not the real problem.
        if !fallback.is_dir() {
            // Home, so a terminal still opens -- somewhere plainly not the workspace, rather
            // than refusing and leaving the user with no terminal at all.
            let home = default_cwd();
            if !home.is_dir() {
                return Err(invalid(format!(
                    "{} is gone, and no folder could be found to start in instead.",
                    fallback.display()
                )));
            }
            return Ok(plain_form(home));
        }
        // Canonical, and so on Windows in the extended-length form a shell cannot start in
        // (see `plain_form`).
        return Ok(plain_form(fallback));
    };
    if requested.contains(['\0', '\r', '\n']) {
        return Err(invalid(
            "A terminal's folder cannot contain a line break or NUL.".into(),
        ));
    }
    // A relative folder is relative to the workspace root (or home, with no folder open), never
    // to wherever Yavin itself was started.
    let path = if std::path::Path::new(requested).is_relative() {
        fallback.join(requested)
    } else {
        PathBuf::from(requested)
    };
    if !path.is_dir() {
        return Err(invalid(format!(
            "{requested} is not a folder this terminal can start in."
        )));
    }
    // Deliberately NOT canonicalised: that would produce the extended-length form. The path
    // has already been shown to be a real directory, which is what actually needed checking.
    Ok(plain_form(path))
}

// ---------------------------------------------------------------------------------------------
// Commands
//
// None waits on a shell. The ones with real work -- starting a shell, ending one, detecting
// shells -- run off the main thread (`async`). `terminal_write` and `terminal_resize` only queue
// input or set a size, so they stay on the main thread, which runs them in the order they were
// sent: keystrokes must reach the shell in the order they were typed, and async commands run
// concurrently. Failures are the contract's `"Cause: message"`.

/// The window's workspace as a launch is checked against it.
fn launch_for(workspace: &Workspace) -> Launch {
    let root = with_workspace(workspace, |manager| Ok(manager.root().to_path_buf())).ok();
    let workspace_id = root
        .as_ref()
        .and_then(|root| ide_localgit::WorkspaceSpec::from_paths(&[root]).ok())
        .map(|spec| spec.workspace_id)
        .unwrap_or_else(|| EMPTY_WORKSPACE.to_string());
    Launch {
        root: root.unwrap_or_else(default_cwd),
        workspace_id,
        shells: available_shells(),
    }
}

/// Every shell discovery looks for, found or not (TERMINAL-05).
#[tauri::command(async)]
pub fn terminal_shells() -> Vec<Shell> {
    discover_shells()
}

/// Opens a session; `events` is the opener's channel, and receives every message of this
/// generation (see `terminal_stream`), acknowledged with `terminal_ack`.
#[tauri::command(async)]
pub fn terminal_open(
    workspace: State<'_, Workspace>,
    terminals: State<'_, Terminals>,
    request: TerminalOpenRequest,
    subscription_id: SubscriptionId,
    events: Channel<InvokeResponseBody>,
) -> Result<TerminalSession, String> {
    let launch = launch_for(&workspace);
    open(
        &terminals,
        request,
        launch,
        (subscription_id, Arc::new(ChannelSink(events))),
    )
    .map_err(String::from)
}

/// Queues input; never waits for the shell (see `write`).
#[tauri::command]
pub fn terminal_write(
    terminals: State<'_, Terminals>,
    request: TerminalWriteRequest,
) -> Result<(), String> {
    write(&terminals, request).map_err(String::from)
}

#[tauri::command]
pub fn terminal_resize(
    terminals: State<'_, Terminals>,
    request: TerminalResizeRequest,
) -> Result<(), String> {
    resize(&terminals, request).map_err(String::from)
}

#[tauri::command(async)]
pub fn terminal_close(terminals: State<'_, Terminals>, request: TerminalCloseRequest) {
    close(&terminals, request);
}

#[tauri::command(async)]
pub fn terminal_kill(
    terminals: State<'_, Terminals>,
    request: TerminalKillRequest,
) -> Result<(), String> {
    kill(&terminals, request).map_err(String::from)
}

#[tauri::command(async)]
pub fn terminal_close_all(terminals: State<'_, Terminals>) {
    close_all(&terminals);
}

#[tauri::command]
pub fn terminal_subscribe(
    terminals: State<'_, Terminals>,
    request: TerminalSubscribeRequest,
    events: Channel<InvokeResponseBody>,
) -> Result<(), String> {
    subscribe(&terminals, request, Arc::new(ChannelSink(events))).map_err(String::from)
}

#[tauri::command]
pub fn terminal_unsubscribe(terminals: State<'_, Terminals>, request: TerminalUnsubscribeRequest) {
    unsubscribe(&terminals, request);
}

/// Cheap and never waiting: a cumulative acknowledgement only moves a counter (and may wake the
/// stream's pump).
#[tauri::command]
pub fn terminal_ack(
    terminals: State<'_, Terminals>,
    request: TerminalAckRequest,
) -> Result<(), String> {
    ack(&terminals, request).map_err(String::from)
}

/// A profile's environment with its references filled in (TERM-3).
///
/// A profile's variables are ordered so that one "may be written in terms of an earlier one",
/// but nothing ever expanded them: `PATH=%PATH%;C:\tools` replaced PATH with that literal
/// text and the shell lost every program on it. `${NAME}` is expanded everywhere and
/// `%NAME%` on Windows, from the profile's earlier entries first and then from the
/// environment the shell inherits. A name that is set nowhere is left as written, so a typo
/// is visible in the shell instead of silently becoming nothing.
fn expanded_env(
    env: &[(String, String)],
    windows: bool,
    inherited: impl Fn(&str) -> Option<String>,
) -> Vec<(String, String)> {
    let mut done: Vec<(String, String)> = Vec::with_capacity(env.len());
    for (name, value) in env {
        let lookup = |wanted: &str| {
            done.iter()
                .rev()
                .find(|(earlier, _)| {
                    if windows {
                        earlier.eq_ignore_ascii_case(wanted)
                    } else {
                        earlier == wanted
                    }
                })
                .map(|(_, value)| value.clone())
                .or_else(|| inherited(wanted))
        };
        let expanded = expand_references(value, windows, lookup);
        done.push((name.clone(), expanded));
    }
    done
}

/// One value's `${NAME}` (and, with `percent`, `%NAME%`) references replaced by `lookup`.
fn expand_references(
    value: &str,
    percent: bool,
    lookup: impl Fn(&str) -> Option<String>,
) -> String {
    let is_name = |name: &str| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '(' | ')'))
    };
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(at) = rest.find(|c| c == '$' || (percent && c == '%')) {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let (open, close) = if tail.starts_with("${") {
            (2, '}')
        } else if tail.starts_with('%') {
            (1, '%')
        } else {
            out.push('$');
            rest = &tail[1..];
            continue;
        };
        let found = tail[open..]
            .find(close)
            .map(|end| (&tail[open..open + end], open + end + 1))
            .filter(|(name, _)| is_name(name));
        match found.and_then(|(name, used)| lookup(name).map(|value| (value, used))) {
            Some((replacement, used)) => {
                out.push_str(&replacement);
                rest = &tail[used..];
            }
            // Not a reference, or a name set nowhere: kept as written.
            None => {
                out.push_str(&tail[..1]);
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
#[path = "terminal_tests.rs"]
mod tests;
