//! A language server as a process: stdin for requests, stdout for framed messages, stderr for
//! its log, and an exit to report. Everything protocol-level above the framing (JSON-RPC,
//! initialization, shutdown) is the renderer's; this only moves bytes and ends processes.

use crate::lsp_framing::{frame, FrameReader};
use crate::process::{kill_tree, poll_interval};
use crate::sandbox::{SandboxPolicy, SandboxedChild};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What a server process reports, as it happens, from its own threads.
pub trait ServerEvents: Send + Sync + 'static {
    /// One whole message body from stdout.
    fn message(&self, body: String);
    /// One line of stderr (the server's log).
    fn log(&self, line: String);
    /// The process ended: its exit code if it has one, and why the session ended if it was not
    /// the process's own doing (a broken stream).
    fn exit(&self, code: Option<i32>, error: Option<String>);
}

/// A running server. Dropping it does not stop the process; `stop` does. (A sandboxed one
/// ends when the last of it -- this, its reader -- is gone: its job closes.)
pub struct ServerProcess {
    child: Arc<Mutex<Process>>,
    /// Messages on their way to the server, in the order they were sent. A thread of its own
    /// writes them (`run`), so a server that has stopped reading blocks that thread and nothing
    /// else: not the caller of `send`, and never `stop`. `None` once stopped.
    outbox: Mutex<Option<std::sync::mpsc::SyncSender<Vec<u8>>>>,
}

/// The most messages that may wait for a server to read them. A server this far behind is not
/// coming back: it is ended, and the session with it, since dropping one message (an edit, say)
/// would leave it wrong about every document from then on.
pub const MAX_WAITING_MESSAGES: usize = 4096;

/// The listed servers, and the sessions whose exit came before their listing.
type RunningState = (
    std::collections::HashMap<u32, Arc<ServerProcess>>,
    std::collections::HashSet<u32>,
);

/// The servers that are running, by session number.
///
/// A server is added after it has started, and its exit is reported from a thread of its own --
/// which, for a server that ends at once, can be before it was added. That order is remembered
/// (`ended` before `add`), so such a server is never left listed as running.
#[derive(Default)]
pub struct Running {
    state: Mutex<RunningState>,
}

impl Running {
    /// Lists `process` as session `session`, unless it has already ended.
    pub fn add(&self, session: u32, process: ServerProcess) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.1.remove(&session) {
            state.0.insert(session, Arc::new(process));
        }
    }

    /// Session `session` has ended (its exit was reported).
    pub fn ended(&self, session: u32) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.0.remove(&session).is_none() {
            state.1.insert(session);
        }
    }

    pub fn get(&self, session: u32) -> Option<Arc<ServerProcess>> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.0.get(&session).cloned()
    }

    /// Every running server, no longer listed: for stopping them all.
    pub fn take_all(&self) -> Vec<Arc<ServerProcess>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.0.drain().map(|(_, process)| process).collect()
    }

    pub fn len(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).0.len()
    }

    /// The process id of every server still listed, for the Ports view's kill guard (WS-9.2):
    /// it has to be able to tell a server Yavin started from an unrelated program on a port.
    ///
    /// The listed servers are taken out from under the lock before any of them is asked for
    /// its id, because asking locks that server's own process -- and nesting the two locks
    /// here would be a second order for them.
    pub fn pids(&self) -> Vec<u32> {
        let listed: Vec<Arc<ServerProcess>> = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.0.values().cloned().collect()
        };
        listed.iter().filter_map(|process| process.id()).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The process behind a server: an ordinary child, or one in an OS sandbox (EXT-10).
enum Process {
    Plain(Child),
    Sandboxed(SandboxedChild),
}

impl Process {
    /// Ends it and everything it started.
    fn end(&mut self) {
        match self {
            Process::Plain(child) => kill_tree(child),
            Process::Sandboxed(child) => child.kill(),
        }
    }

    /// `Some(code)` once it has ended (the code, if it has one).
    fn ended(&mut self) -> std::io::Result<Option<Option<i32>>> {
        match self {
            Process::Plain(child) => Ok(child.try_wait()?.map(|status| status.code())),
            Process::Sandboxed(child) => Ok(child.try_wait()?.map(Some)),
        }
    }

    fn id(&self) -> u32 {
        match self {
            Process::Plain(child) => child.id(),
            Process::Sandboxed(child) => child.id(),
        }
    }
}

/// Every language server, and everything it starts, lives in one Windows Job Object that ends
/// its processes when its last handle closes. Yavin holds that handle for as long as it runs, so
/// however Yavin ends -- closed, killed, crashed -- Windows ends the servers too, grandchildren
/// included (a TypeScript server's `tsserver`, say). An orderly exit still stops them first.
#[cfg(windows)]
pub mod job {
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    /// A job whose processes end when it is dropped (or when this process ends).
    pub struct Job(HANDLE);

    // SAFETY: the one field is a Win32 job-object handle, which the kernel owns and which may
    // be used from any thread -- there is no thread affinity and no interior mutability on this
    // side of it. `Job` exposes no way to copy or close the handle, so the only close is its own
    // `Drop`, which runs once. The operations performed through it (assign a process, set the
    // kill-on-close limit) are themselves safe to call concurrently.
    unsafe impl Send for Job {}
    // SAFETY: as above -- a shared reference offers nothing that is not thread-safe.
    unsafe impl Sync for Job {}

    impl Job {
        pub fn new() -> Option<Job> {
            // SAFETY: plain Win32 calls on a handle this function owns; the information
            // structure is zeroed and then given its one limit.
            unsafe {
                let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if handle.is_null() {
                    return None;
                }
                let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let set = SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    &limits as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if set == 0 {
                    CloseHandle(handle);
                    return None;
                }
                Some(Job(handle))
            }
        }

        /// A job that groups processes so they can be ended together (`terminate`) but does not
        /// end them when it closes: for a tool whose own leftovers are not Yavin's to end.
        pub fn lasting() -> Option<Job> {
            // SAFETY: a plain Win32 call; the handle it returns is owned by the `Job`.
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            (!handle.is_null()).then_some(Job(handle))
        }

        /// Puts `child` in the job; what it starts from now on is in the job too.
        pub fn assign(&self, child: &Child) -> bool {
            // SAFETY: both handles are live: the job's is owned here, the child's by `child`.
            unsafe { AssignProcessToJobObject(self.0, child.as_raw_handle() as HANDLE) != 0 }
        }

        /// Puts the process `pid` in the job, for a process this crate did not start itself
        /// (a terminal's shell, started through a pseudoconsole). What it starts from now on is
        /// in the job too.
        pub fn assign_process_id(&self, pid: u32) -> bool {
            use windows_sys::Win32::System::Threading::{
                OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
            };
            // SAFETY: the process handle is opened, used once and closed here; the job's is
            // owned by `self`.
            unsafe {
                let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
                if process.is_null() {
                    return false;
                }
                let assigned = AssignProcessToJobObject(self.0, process) != 0;
                CloseHandle(process);
                assigned
            }
        }

        /// Lets the job's processes outlive it: clears kill-on-close before the handle closes.
        ///
        /// For a terminal whose shell exited by itself (TERM-6.1). `start notepad`, a GUI editor,
        /// `gradle --daemon`, `adb start-server`, a detached dev server -- all were killed when
        /// the shell exited, because the job that groups them ends its processes when its handle
        /// closes. The user typing `exit` is not a request to end what they deliberately left
        /// running.
        ///
        /// Cleared on release rather than never set (`lasting()` does that): until the shell
        /// exits by itself, kill-on-close is the safety net that stops a crash of Yavin leaving
        /// shells behind. Nothing else about the job changes, so `terminate` still works on it.
        pub fn release(&self) -> bool {
            // SAFETY: a plain Win32 call on the handle this value owns; the information
            // structure is zeroed, so every limit including `LimitFlags` is cleared.
            unsafe {
                let limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                SetInformationJobObject(
                    self.0,
                    JobObjectExtendedLimitInformation,
                    &limits as *const _ as *const core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                ) != 0
            }
        }

        /// Whether the job still ends its processes when its handle closes.
        ///
        /// Read back from the kernel rather than tracked alongside it, so `release` is checked
        /// by its effect and not by a second flag that could agree while the call did nothing.
        pub fn kills_on_close(&self) -> Option<bool> {
            use windows_sys::Win32::System::JobObjects::QueryInformationJobObject;
            // SAFETY: a plain Win32 query on the owned handle, into a zeroed structure of the
            // size the call is told; `written` is ignored beyond the call's own success.
            unsafe {
                let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                let mut written: u32 = 0;
                let ok = QueryInformationJobObject(
                    self.0,
                    JobObjectExtendedLimitInformation,
                    &mut limits as *mut _ as *mut core::ffi::c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                    &mut written,
                );
                (ok != 0).then_some(
                    limits.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                        != 0,
                )
            }
        }

        /// Ends every process in the job now.
        pub fn terminate(&self) -> bool {
            use windows_sys::Win32::System::JobObjects::TerminateJobObject;
            // SAFETY: the job's handle is owned by `self` and live.
            unsafe { TerminateJobObject(self.0, 1) != 0 }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle is owned by this value and closed once.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    /// The job every language server is put in, created on first use and never closed while
    /// Yavin runs (closing it would end every server).
    pub fn servers() -> Option<&'static Job> {
        static JOB: std::sync::OnceLock<Option<Job>> = std::sync::OnceLock::new();
        JOB.get_or_init(Job::new).as_ref()
    }
}

/// The longest a stderr line is kept; a server printing a megabyte on one line is truncated.
const MAX_LOG_LINE: usize = 16 * 1024;

/// Reads `input` to its end as lines of at most `max_line` bytes, handing each to `emit`
/// (EXT-08). Nothing grows with the stream: a longer line is cut at `max_line` (and marked),
/// the rest of it read and dropped -- also a stream with no newline at all -- and the pipe is
/// drained to its end, so the writer never blocks on it. Invalid UTF-8 is replaced, not refused.
pub fn pump_lines(mut input: impl Read, max_line: usize, emit: &mut dyn FnMut(String)) {
    let text = |bytes: &[u8]| {
        String::from_utf8_lossy(bytes)
            .trim_end_matches('\r')
            .to_string()
    };
    let mut buffer = [0u8; 8192];
    let mut line: Vec<u8> = Vec::with_capacity(256);
    // Past `max_line` in this line: dropped until its newline.
    let mut dropping = false;
    loop {
        let count = match input.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        for &byte in &buffer[..count] {
            if byte == b'\n' {
                if !dropping {
                    emit(text(&line));
                }
                line.clear();
                dropping = false;
            } else if !dropping {
                line.push(byte);
                if line.len() >= max_line {
                    emit(format!("{} …(cut)", text(&line)));
                    line.clear();
                    dropping = true;
                }
            }
        }
    }
    if !line.is_empty() && !dropping {
        emit(text(&line));
    }
}

impl ServerProcess {
    /// Starts `program` with `args` in `cwd`. Nothing about the command comes from the caller
    /// beyond these three, which the caller has already resolved from its allow-list.
    pub fn spawn(
        program: &Path,
        args: &[&str],
        cwd: &Path,
        events: Arc<dyn ServerEvents>,
    ) -> Result<ServerProcess, String> {
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // No console window for a background process.
            command.creation_flags(0x08000000);
        }
        let creating = crate::process::creating_a_process();
        let child = command.spawn().map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => format!("{} was not found.", program.display()),
            std::io::ErrorKind::PermissionDenied => {
                format!("{} could not be run: permission denied.", program.display())
            }
            _ => format!("{} could not be started: {error}", program.display()),
        });
        drop(creating);
        let mut child = child?;
        // In the servers' job before it can start anything of its own that would outlive it.
        #[cfg(windows)]
        if let Some(job) = job::servers() {
            job.assign(&child);
        }
        let stdout = child.stdout.take().ok_or("The server has no output")?;
        let stderr = child
            .stderr
            .take()
            .ok_or("The server has no error output")?;
        let stdin = child
            .stdin
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn Write + Send>);
        Ok(Self::run(
            Process::Plain(child),
            stdin,
            stdout,
            stderr,
            events,
        ))
    }

    /// Starts `program` -- with no arguments -- in an operating-system sandbox with `policy`
    /// (`crate::sandbox`, EXT-10): the extension host. It fails, and nothing runs, if the
    /// sandbox cannot be set up; there is no unsandboxed fallback.
    pub fn spawn_sandboxed(
        program: &Path,
        policy: &SandboxPolicy,
        events: Arc<dyn ServerEvents>,
    ) -> Result<ServerProcess, String> {
        let spawned = crate::sandbox::spawn(program, &[], policy)?;
        Ok(Self::run(
            Process::Sandboxed(spawned.child),
            Some(Box::new(spawned.stdin)),
            spawned.stdout,
            spawned.stderr,
            events,
        ))
    }

    /// A started child whose protocol runs over a **TCP socket** (loopback) instead of its stdio
    /// (WS6): js-debug's transport. The socket carries the framed messages; the child's own stdout
    /// and stderr are only logs. The child is owned here for process-tree cleanup exactly as a
    /// stdio server is — `stop` closes the socket (dropping the write half) and ends the process
    /// tree. This feeds the same `run` reader/writer/exit machinery: there is no second session
    /// path, framing, or size limit. The caller has already started `child` and connected `stream`
    /// to the adapter's loopback port.
    pub fn from_tcp(
        mut child: Child,
        stream: TcpStream,
        events: Arc<dyn ServerEvents>,
    ) -> Result<ServerProcess, String> {
        // In the servers' job before it can start anything of its own that would outlive it.
        #[cfg(windows)]
        if let Some(job) = job::servers() {
            job.assign(&child);
        }
        // The child's stdout/stderr are logs (the socket is the protocol channel): pump stdout
        // here, hand stderr to `run` as its log stream.
        if let Some(out) = child.stdout.take() {
            let log = events.clone();
            std::thread::spawn(move || {
                pump_lines(out, MAX_LOG_LINE, &mut |line| log.log(line));
            });
        }
        let stderr: Box<dyn Read + Send + 'static> = match child.stderr.take() {
            Some(err) => Box::new(err),
            None => Box::new(std::io::empty()),
        };
        // One half reads the framed messages, the other writes them; `stop`/EOF closes both.
        // Nothing is left running if that fails: the child is ended here, not left behind.
        let reader = match stream.try_clone() {
            Ok(reader) => reader,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "The debug adapter socket could not be used: {error}"
                ));
            }
        };
        Ok(Self::run(
            Process::Plain(child),
            Some(Box::new(stream)),
            reader,
            stderr,
            events,
        ))
    }

    /// Reads a started process's stderr (its log) and stdout (framed messages) on threads of
    /// their own, and reports its end once.
    fn run(
        child: Process,
        stdin: Option<Box<dyn Write + Send>>,
        stdout: impl Read + Send + 'static,
        stderr: impl Read + Send + 'static,
        events: Arc<dyn ServerEvents>,
    ) -> ServerProcess {
        let child = Arc::new(Mutex::new(child));

        let log = events.clone();
        std::thread::spawn(move || {
            pump_lines(stderr, MAX_LOG_LINE, &mut |line| log.log(line));
        });

        let watched = child.clone();
        std::thread::spawn(move || {
            let mut stdout = stdout;
            let mut reader = FrameReader::default();
            let mut buffer = vec![0u8; 64 * 1024];
            let mut broken = None;
            loop {
                match stdout.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(count) => match reader.push(&buffer[..count]) {
                        Ok(messages) => {
                            for message in messages {
                                events.message(message);
                            }
                        }
                        Err(error) => {
                            // The stream cannot be resynchronized: the session is over.
                            broken = Some(error.to_string());
                            if let Ok(mut child) = watched.lock() {
                                child.end();
                            }
                            break;
                        }
                    },
                }
            }
            if broken.is_none() && reader.pending() > 0 {
                broken = Some("The server's output ended in the middle of a message.".into());
            }
            events.exit(wait_for_exit(&watched), broken);
        });

        let outbox = stdin.map(|mut pipe| {
            let (outbox, waiting) = std::sync::mpsc::sync_channel::<Vec<u8>>(MAX_WAITING_MESSAGES);
            std::thread::spawn(move || {
                // Ends when `stop` drops the other end, or when the server's input has closed:
                // a write to a process that was ended fails rather than waits.
                for message in waiting {
                    if pipe
                        .write_all(&message)
                        .and_then(|()| pipe.flush())
                        .is_err()
                    {
                        break;
                    }
                }
            });
            outbox
        });
        ServerProcess {
            child,
            outbox: Mutex::new(outbox),
        }
    }

    /// Hands one message, framed, to the writer; messages reach the server in the order they
    /// were sent. Never waits for the server. Fails once the server has gone -- and ends a
    /// server that has left `MAX_WAITING_MESSAGES` unread.
    pub fn send(&self, body: &str) -> Result<(), String> {
        use std::sync::mpsc::TrySendError;
        let sent = {
            let outbox = self.outbox.lock().map_err(|e| e.to_string())?;
            let outbox = outbox.as_ref().ok_or("The language server has stopped.")?;
            outbox.try_send(frame(body))
        };
        match sent {
            Ok(()) => Ok(()),
            Err(TrySendError::Disconnected(_)) => Err("The language server has stopped.".into()),
            Err(TrySendError::Full(_)) => {
                self.stop();
                Err("The language server stopped reading and was ended.".into())
            }
        }
    }

    /// Ends the process and everything it started. The exit is still reported, once, by the
    /// reader thread when the output closes.
    pub fn stop(&self) {
        // The process first: that is what unblocks a writer waiting on a server that is not
        // reading. Neither lock is ever held across a write, so neither can be waited on.
        if let Ok(mut child) = self.child.lock() {
            child.end();
        }
        if let Ok(mut outbox) = self.outbox.lock() {
            outbox.take();
        }
    }

    pub fn id(&self) -> Option<u32> {
        self.child.lock().ok().map(|child| child.id())
    }
}

/// How long a process whose output has closed is left to exit on its own.
const EXIT_GRACE: Duration = Duration::from_secs(5);
/// And how long after being ended it is waited for, before the job object is left to it.
const HARD_EXIT_GRACE: Duration = Duration::from_secs(5);

/// What the wait below should do on this poll (WS-1).
#[derive(Debug, PartialEq, Eq)]
enum ExitStep {
    /// Keep waiting.
    Wait,
    /// The grace period is over: end it, once.
    End,
    /// It was ended and still has not gone: stop waiting for it.
    GiveUp,
}

/// The exit code once the process has ended, waiting a little for a process whose output has
/// closed but which has not quite exited, and ending it if it lingers.
fn wait_for_exit(child: &Arc<Mutex<Process>>) -> Option<i32> {
    wait_for_exit_within(child, EXIT_GRACE, HARD_EXIT_GRACE)
}

/// `wait_for_exit` with the two grace periods given, so a test need not take ten seconds.
fn wait_for_exit_within(
    child: &Arc<Mutex<Process>>,
    grace: Duration,
    hard: Duration,
) -> Option<i32> {
    let start = Instant::now();
    let mut ended_at: Option<Instant> = None;
    loop {
        // The lock is taken for the check, and for the one `end()`, and let go before the
        // sleep: `stop()` and `id()` want the same lock, and neither should wait on a kill.
        {
            let mut guard = child.lock().unwrap_or_else(|e| e.into_inner());
            match guard.ended() {
                Ok(Some(code)) => return code,
                Ok(None) => {
                    let waited = start.elapsed();
                    let since_end = ended_at.map(|at: Instant| at.elapsed());
                    match exit_step(waited, since_end, grace, hard) {
                        ExitStep::Wait => {}
                        ExitStep::End => {
                            guard.end();
                            ended_at = Some(Instant::now());
                        }
                        ExitStep::GiveUp => return None,
                    }
                }
                Err(_) => return None,
            }
        }
        std::thread::sleep(poll_interval(start.elapsed()));
    }
}

/// `waited` is how long the process has had since its output closed; `since_end` how long
/// since it was ended, if it has been.
///
/// Ending it happens exactly once. Before this, every poll past the grace period called
/// `end()` again, and for an ordinary child that means spawning `taskkill /T /F` -- about
/// fifty processes a second, each with the child's mutex held, for as long as the wait went
/// on. And the wait could go on for ever: nothing ended the loop, so a process that never
/// reported its exit kept a thread and that mutex busy until Yavin itself closed.
fn exit_step(
    waited: Duration,
    since_end: Option<Duration>,
    grace: Duration,
    hard: Duration,
) -> ExitStep {
    match since_end {
        None if waited > grace => ExitStep::End,
        None => ExitStep::Wait,
        Some(since) if since > hard => ExitStep::GiveUp,
        Some(_) => ExitStep::Wait,
    }
}

/// Where `program` is: in the project's own `node_modules/.bin` first when `node_package` (a
/// project pins its own TypeScript server, say), then on `PATH`. On Windows the executable
/// suffixes are tried in `PATHEXT` order, since npm installs `name.cmd` shims -- `.exe` first.
///
/// EXT-33 E0-B: only absolute `PATH` folders are looked in -- a relative entry (`.`, or an
/// empty one) would be resolved against Yavin's own working folder, where nothing should be
/// found -- and on Windows only what Windows can start (`.exe`, and `.cmd`/`.bat` shims), never
/// a suffix-less name. This lookup is for Yavin's own fixed allow-lists (`lsp.rs`,
/// `checkers.rs`, `dap.rs`) in trusted folders; it is not, and must not become, a lookup for
/// programs an extension names (`PROCESS_CAPABILITY_DESIGN.md`, §9.3).
pub fn resolve_program(
    program: &str,
    node_package: bool,
    project: &Path,
    path_var: Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    let names: Vec<String> = if cfg!(windows) {
        [".exe", ".cmd", ".bat"]
            .iter()
            .map(|suffix| format!("{program}{suffix}"))
            .collect()
    } else {
        vec![program.to_string()]
    };
    let mut folders = Vec::new();
    if node_package {
        folders.push(project.join("node_modules").join(".bin"));
    }
    if let Some(path) = path_var {
        folders.extend(std::env::split_paths(&path).filter(|folder| folder.is_absolute()));
    }
    folders.iter().find_map(|folder| {
        names
            .iter()
            .map(|name| folder.join(name))
            .find(|candidate| candidate.is_file())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_scratch::Scratch;
    // Read by the Windows-only job-object test, which is the only test here that starts a
    // grandchild and has to hear its pid back.
    #[cfg(windows)]
    use std::io::{BufRead, BufReader};
    use std::sync::mpsc;

    fn temp(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("yavin-lsp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch::new(dir)
    }

    /// WS-1: the kill happens once, and the wait always ends.
    #[test]
    fn a_lingering_process_is_ended_once_and_waited_for_only_so_long() {
        let grace = Duration::from_millis(40);
        let hard = Duration::from_millis(60);
        // Before the grace period, waiting is all there is to do.
        assert_eq!(
            exit_step(Duration::from_millis(10), None, grace, hard),
            ExitStep::Wait
        );
        // Past it, it is ended.
        assert_eq!(
            exit_step(Duration::from_millis(50), None, grace, hard),
            ExitStep::End
        );
        // And then never ended again, however long the wait has run: this is the bug -- every
        // poll past the grace period used to spawn another `taskkill`, with the lock held.
        assert_eq!(
            exit_step(
                Duration::from_secs(600),
                Some(Duration::from_millis(10)),
                grace,
                hard
            ),
            ExitStep::Wait
        );
        // Once even that has run out, the thread stops waiting rather than spinning for ever.
        assert_eq!(
            exit_step(
                Duration::from_secs(600),
                Some(Duration::from_millis(100)),
                grace,
                hard
            ),
            ExitStep::GiveUp
        );
    }

    /// WS-1: a real process that is still running is ended and reaped, and while that wait is
    /// going on the child's mutex is free -- `stop()` and `id()` both want it.
    #[test]
    fn the_wait_ends_a_running_process_without_holding_its_lock() {
        let mut command = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/c", "ping", "-n", "30", "127.0.0.1"]);
            command
        } else {
            let mut command = Command::new("sleep");
            command.arg("30");
            command
        };
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = Arc::new(Mutex::new(Process::Plain(command.spawn().unwrap())));

        // Another thread asks for the id, as `id()` does, while the wait is polling.
        let asking = child.clone();
        let (answered, asked) = mpsc::channel();
        let waiting = std::thread::spawn(move || {
            let _ = answered.send(asking.lock().unwrap().id());
        });
        let started = Instant::now();
        let code = wait_for_exit_within(&child, Duration::from_millis(50), Duration::from_secs(10));
        let answer = asked.recv_timeout(Duration::from_secs(5));
        waiting.join().unwrap();
        assert!(answer.is_ok(), "the child's lock was never free");
        assert!(answer.unwrap() > 0, "the id should be a real process id");
        // It was ended rather than waited out: `ping -n 30` would take half a minute.
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{:?}",
            started.elapsed()
        );
        // Whether Windows reports a code for a killed process is Windows' business; what
        // matters is that the wait returned at all.
        let _ = code;
    }

    #[test]
    fn a_program_is_found_in_the_project_before_the_path_and_only_if_it_exists() {
        let project = temp("resolve-project");
        let elsewhere = temp("resolve-path");
        let name = if cfg!(windows) { "srv.cmd" } else { "srv" };
        std::fs::write(elsewhere.join(name), "").unwrap();
        let path_var = Some(std::env::join_paths([&elsewhere]).unwrap());
        assert_eq!(
            resolve_program("srv", true, &project, path_var.clone()),
            Some(elsewhere.join(name))
        );
        let local = project.join("node_modules").join(".bin");
        std::fs::create_dir_all(&local).unwrap();
        std::fs::write(local.join(name), "").unwrap();
        assert_eq!(
            resolve_program("srv", true, &project, path_var.clone()),
            Some(local.join(name))
        );
        // Not a Node package: the project's folder is never looked in.
        assert_eq!(
            resolve_program("srv", false, &project, path_var.clone()),
            Some(elsewhere.join(name))
        );
        assert_eq!(resolve_program("missing", true, &project, path_var), None);
        let _ = std::fs::remove_dir_all(project);
        let _ = std::fs::remove_dir_all(elsewhere);
    }

    /// EXT-33 E0-B: a relative `PATH` entry is never looked in (it would be Yavin's own working
    /// folder), and on Windows a name Windows cannot start is never chosen.
    #[test]
    fn only_absolute_path_folders_and_startable_names_are_chosen() {
        let here = std::env::current_dir().unwrap();
        let planted = if cfg!(windows) {
            "yavin-e0b-planted.cmd"
        } else {
            "yavin-e0b-planted"
        };
        std::fs::write(here.join(planted), "").unwrap();
        let relative = Some(std::env::join_paths([".", ""]).unwrap_or_else(|_| ".".into()));
        let found = resolve_program("yavin-e0b-planted", false, &here, relative);
        let _ = std::fs::remove_file(here.join(planted));
        assert_eq!(found, None, "a relative PATH entry was searched");
        let folder = temp("resolve-names");
        let absolute = Some(std::env::join_paths([&folder]).unwrap());
        if cfg!(windows) {
            // Suffix-less: not something Windows starts, so not chosen.
            std::fs::write(folder.join("tool"), "").unwrap();
            assert_eq!(
                resolve_program("tool", false, &folder, absolute.clone()),
                None
            );
            // A shim when that is all there is, and the program itself before any shim.
            std::fs::write(folder.join("tool.cmd"), "").unwrap();
            assert_eq!(
                resolve_program("tool", false, &folder, absolute.clone()),
                Some(folder.join("tool.cmd"))
            );
            std::fs::write(folder.join("tool.exe"), "").unwrap();
            assert_eq!(
                resolve_program("tool", false, &folder, absolute),
                Some(folder.join("tool.exe"))
            );
        }
        let _ = std::fs::remove_dir_all(folder);
    }

    struct Recorder(Mutex<mpsc::Sender<String>>);
    impl ServerEvents for Recorder {
        fn message(&self, body: String) {
            let _ = self.0.lock().unwrap().send(format!("message {body}"));
        }
        fn log(&self, line: String) {
            let _ = self.0.lock().unwrap().send(format!("log {line}"));
        }
        fn exit(&self, code: Option<i32>, error: Option<String>) {
            let _ = self
                .0
                .lock()
                .unwrap()
                .send(format!("exit {code:?} {}", error.unwrap_or_default()));
        }
    }

    fn node() -> Option<PathBuf> {
        resolve_program("node", false, Path::new("."), std::env::var_os("PATH"))
    }

    /// A real process: an echo server written in Node (skipped where Node is not installed).
    /// It answers each framed message with the same body, logs to stderr, and exits on "bye".
    #[test]
    fn a_real_server_process_exchanges_framed_messages_and_reports_its_exit() {
        let Some(node) = node() else { return };
        let script = r#"
let buffer = Buffer.alloc(0);
process.stderr.write("echo ready\n");
process.stdin.on("data", (chunk) => {
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {
    const end = buffer.indexOf("\r\n\r\n");
    if (end < 0) return;
    const length = Number(/Content-Length: (\d+)/i.exec(buffer.slice(0, end).toString())[1]);
    if (buffer.length < end + 4 + length) return;
    const body = buffer.slice(end + 4, end + 4 + length).toString("utf8");
    buffer = buffer.slice(end + 4 + length);
    if (body === '"bye"') process.exit(3);
    const out = Buffer.from(body, "utf8");
    process.stdout.write("Content-Length: " + out.length + "\r\n\r\n");
    process.stdout.write(out);
  }
});
"#;
        let dir = temp("echo");
        std::fs::write(dir.join("echo.js"), script).unwrap();
        let (sender, received) = mpsc::channel();
        let events = Arc::new(Recorder(Mutex::new(sender)));
        let server = ServerProcess::spawn(&node, &["echo.js"], &dir, events).unwrap();
        let next = || received.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(next(), "log echo ready");
        server.send(r#"{"id":1,"text":"ünïcode ✓"}"#).unwrap();
        assert_eq!(next(), r#"message {"id":1,"text":"ünïcode ✓"}"#);
        server.send(r#""bye""#).unwrap();
        assert_eq!(next(), "exit Some(3) ");
        assert!(server.send("{}").is_err() || received.try_recv().is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A real language server, found and started exactly as Yavin does it: the project's pinned
    /// `typescript-language-server` (on Windows an npm `.cmd` shim) resolved from its
    /// `node_modules/.bin`, spoken to over framed stdio, shut down politely. Skipped where the
    /// project's dependencies are not installed.
    #[test]
    fn the_projects_typescript_server_initializes_and_shuts_down() {
        let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let Some(program) = resolve_program("typescript-language-server", true, &project, None)
        else {
            return;
        };
        let dir = temp("tsls");
        std::fs::write(dir.join("a.ts"), "export const a: number = 1;\n").unwrap();
        let (sender, received) = mpsc::channel();
        let events = Arc::new(Recorder(Mutex::new(sender)));
        let server = ServerProcess::spawn(&program, &["--stdio"], &dir, events).unwrap();
        let root = format!("file:///{}", dir.display().to_string().replace('\\', "/"))
            .replace("file:////", "file:///");
        server
            .send(&format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"processId":null,"rootUri":"{root}","capabilities":{{}}}}}}"#
            ))
            .unwrap();
        // The answer to `initialize` (logs and notifications may come first).
        let deadline = Instant::now() + Duration::from_secs(60);
        let answer = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let event = received
                .recv_timeout(remaining)
                .expect("an initialize answer");
            assert!(!event.starts_with("exit"), "the server ended: {event}");
            if event.starts_with("message ") && event.contains(r#""id":1"#) {
                break event;
            }
        };
        assert!(answer.contains(r#""capabilities""#), "{answer}");
        assert!(answer.contains(r#""completionProvider""#), "{answer}");

        server
            .send(r#"{"jsonrpc":"2.0","id":2,"method":"shutdown"}"#)
            .unwrap();
        server.send(r#"{"jsonrpc":"2.0","method":"exit"}"#).unwrap();
        let exited = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let event = received
                .recv_timeout(remaining)
                .expect("the server to exit");
            if event.starts_with("exit") {
                break event;
            }
        };
        assert!(exited.starts_with("exit Some(0)"), "{exited}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stopping_a_server_ends_it_and_a_broken_stream_ends_the_session() {
        let Some(node) = node() else { return };
        let dir = temp("broken");
        // Writes garbage instead of framed messages after its first input.
        std::fs::write(
            dir.join("broken.js"),
            r#"process.stdin.on("data", () => process.stdout.write("not a header\r\n\r\n"));
setInterval(() => {}, 1000);"#,
        )
        .unwrap();
        std::fs::write(dir.join("idle.js"), "setInterval(() => {}, 1000);").unwrap();

        let (sender, received) = mpsc::channel();
        let broken = ServerProcess::spawn(
            &node,
            &["broken.js"],
            &dir,
            Arc::new(Recorder(Mutex::new(sender))),
        )
        .unwrap();
        broken.send("{}").unwrap();
        let exit = received.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(
            exit.starts_with("exit ") && exit.contains("Malformed"),
            "{exit}"
        );

        let (sender, received) = mpsc::channel();
        let idle = ServerProcess::spawn(
            &node,
            &["idle.js"],
            &dir,
            Arc::new(Recorder(Mutex::new(sender))),
        )
        .unwrap();
        let started = Instant::now();
        idle.stop();
        let exit = received.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(exit.starts_with("exit "), "{exit}");
        assert!(started.elapsed() < Duration::from_secs(8));
        assert!(idle.send("{}").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A server that never reads its input (suspended in a debugger, deadlocked): the pipe to it
    /// fills, and a write waits for ever. That wait held the lock `stop` needed, so stopping the
    /// server -- and with it closing Yavin -- waited for ever too.
    #[test]
    fn a_server_that_is_not_reading_blocks_neither_send_nor_stop() {
        let Some(node) = node() else { return };
        let dir = temp("deaf");
        std::fs::write(dir.join("idle.js"), "setInterval(() => {}, 1000);").unwrap();
        let (sender, received) = mpsc::channel();
        let deaf = ServerProcess::spawn(
            &node,
            &["idle.js"],
            &dir,
            Arc::new(Recorder(Mutex::new(sender))),
        )
        .unwrap();
        // Far more than any pipe holds: 64 MiB.
        let big = format!("\"{}\"", "x".repeat(1024 * 1024));
        let started = Instant::now();
        for _ in 0..64 {
            deaf.send(&big).unwrap();
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "send waited for the server: {:?}",
            started.elapsed()
        );
        let stopping = Instant::now();
        deaf.stop();
        assert!(
            stopping.elapsed() < Duration::from_secs(5),
            "stop waited for the server: {:?}",
            stopping.elapsed()
        );
        let exit = received.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(exit.starts_with("exit "), "{exit}");
        assert!(deaf.send("{}").is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A server that ends at once reports its exit before `spawn`'s caller has listed it.
    #[test]
    fn a_server_whose_exit_is_reported_before_it_is_listed_is_not_left_listed() {
        let Some(node) = node() else { return };
        let dir = temp("early");
        std::fs::write(dir.join("idle.js"), "setInterval(() => {}, 1000);").unwrap();
        let spawn = || {
            let (sender, _received) = mpsc::channel();
            ServerProcess::spawn(
                &node,
                &["idle.js"],
                &dir,
                Arc::new(Recorder(Mutex::new(sender))),
            )
            .unwrap()
        };
        let running = Running::default();
        // The exit first, then the listing: nothing is listed, and nothing is remembered.
        let early = spawn();
        early.stop();
        running.ended(7);
        running.add(7, early);
        assert!(running.get(7).is_none() && running.is_empty());
        // The usual order.
        running.add(8, spawn());
        assert_eq!(running.len(), 1);
        running.get(8).unwrap().stop();
        running.ended(8);
        assert!(running.is_empty());
        // A number is used once, but one that were reused would be listed again.
        running.add(7, spawn());
        assert_eq!(running.len(), 1);
        for process in running.take_all() {
            process.stop();
        }
        assert!(running.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn messages_reach_the_server_in_the_order_they_were_sent() {
        let Some(node) = node() else { return };
        let dir = temp("order");
        // Echoes every framed body it reads back as one framed message.
        std::fs::write(
            dir.join("echo.js"),
            r#"let buffer = Buffer.alloc(0);
process.stdin.on("data", (chunk) => {
  buffer = Buffer.concat([buffer, chunk]);
  for (;;) {
    const end = buffer.indexOf("\r\n\r\n");
    if (end < 0) return;
    const length = Number(/Content-Length: (\d+)/i.exec(buffer.subarray(0, end).toString())[1]);
    if (buffer.length < end + 4 + length) return;
    const body = buffer.subarray(end + 4, end + 4 + length);
    buffer = buffer.subarray(end + 4 + length);
    process.stdout.write(`Content-Length: ${body.length}\r\n\r\n`);
    process.stdout.write(body);
  }
});"#,
        )
        .unwrap();
        let (sender, received) = mpsc::channel();
        let echo = ServerProcess::spawn(
            &node,
            &["echo.js"],
            &dir,
            Arc::new(Recorder(Mutex::new(sender))),
        )
        .unwrap();
        for n in 0..500 {
            echo.send(&format!("{{\"n\":{n}}}")).unwrap();
        }
        for n in 0..500 {
            let message = received.recv_timeout(Duration::from_secs(20)).unwrap();
            assert!(
                message.contains(&format!("{{\"n\":{n}}}")),
                "{n}: {message}"
            );
        }
        echo.stop();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// What the job is for: when its handle closes -- as it does when Yavin dies, however it
    /// dies -- the server and what the server started end, without anyone stopping them.
    #[cfg(windows)]
    #[test]
    fn closing_the_job_ends_a_server_and_what_it_started() {
        let Some(node) = node() else { return };
        let dir = temp("job");
        // A "server" that starts a child of its own and reports the child's process id.
        std::fs::write(
            dir.join("parent.js"),
            r#"const child = require("child_process").spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"], { stdio: "ignore" });
process.stdout.write(String(child.pid) + "\n");
setInterval(() => {}, 1000);"#,
        )
        .unwrap();
        let job = job::Job::new().expect("a job object");
        let mut parent = Command::new(&node)
            .arg("parent.js")
            .current_dir(&dir)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(job.assign(&parent));
        let mut line = String::new();
        BufReader::new(parent.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let grandchild: u32 = line.trim().parse().unwrap();
        let alive = |pid: u32| {
            let output = Command::new(&node)
                .args(["-e", &format!("try {{ process.kill({pid}, 0); console.log('alive') }} catch {{ console.log('gone') }}")])
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).trim() == "alive"
        };
        assert!(alive(grandchild), "the server's own child is running");

        drop(job);
        let started = Instant::now();
        while parent.try_wait().unwrap().is_none() || alive(grandchild) {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the job did not end its processes"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// TERM-6.1: a released job's processes outlive it, and `terminate` still ends them.
    ///
    /// The mechanism a shell that exits by itself relies on. Tested at the job rather than
    /// through a shell because this is the whole of the behaviour -- whether a `start notepad`
    /// survives `exit` is exactly whether a released job's grandchild survives the handle
    /// closing -- and a job plus a real child says so without a pseudoconsole, a shell's
    /// quoting, or a wait for either.
    #[cfg(windows)]
    #[test]
    fn a_released_job_leaves_its_processes_running_and_can_still_end_them() {
        let Some(node) = node() else { return };
        let dir = temp("job-release");
        // The same shape as the kill-on-close test above: a "shell" with a child of its own, so
        // what is checked is a grandchild of the job's own process, as a detached dev server or
        // a `gradle --daemon` is.
        std::fs::write(
            dir.join("parent.js"),
            r#"const child = require("child_process").spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)"], { stdio: "ignore" });
process.stdout.write(String(child.pid) + "\n");
setInterval(() => {}, 1000);"#,
        )
        .unwrap();
        let job = job::Job::new().expect("a job object");
        assert_eq!(
            job.kills_on_close(),
            Some(true),
            "a new job ends its processes when it closes -- the safety net for a crash of Yavin"
        );
        let mut parent = Command::new(&node)
            .arg("parent.js")
            .current_dir(&dir)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(job.assign(&parent));
        let mut line = String::new();
        BufReader::new(parent.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let grandchild: u32 = line.trim().parse().unwrap();
        let alive = |pid: u32| {
            let output = Command::new(&node)
                .args(["-e", &format!("try {{ process.kill({pid}, 0); console.log('alive') }} catch {{ console.log('gone') }}")])
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).trim() == "alive"
        };
        assert!(alive(grandchild));

        // Released: the kernel agrees, read back rather than assumed.
        assert!(job.release(), "the limit was cleared");
        assert_eq!(job.kills_on_close(), Some(false));

        // Closing the handle now leaves both running. Given a moment, because the failure this
        // guards against -- the processes being killed -- is not instant either.
        drop(job);
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            parent.try_wait().unwrap().is_none(),
            "the shell was killed by the job closing"
        );
        assert!(
            alive(grandchild),
            "what the shell started was killed by the job closing"
        );

        // Nothing was leaked by the test: these are ordinary processes now, with no job holding
        // them, so they are ended the ordinary way.
        let _ = parent.kill();
        let _ = Command::new(&node)
            .args([
                "-e",
                &format!("try {{ process.kill({grandchild}) }} catch {{}}"),
            ])
            .output();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A released job still groups its processes: `terminate` ends them together.
    ///
    /// `release` clears every limit, so this is the check that it did not also undo what the job
    /// is for. App exit relies on it for a session whose shell is still running.
    #[cfg(windows)]
    #[test]
    fn a_released_job_can_still_be_terminated_as_a_whole() {
        let Some(node) = node() else { return };
        let job = job::Job::new().expect("a job object");
        let mut child = Command::new(&node)
            .args(["-e", "setInterval(() => {}, 1000)"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        assert!(job.assign(&child));
        assert!(job.release());
        assert!(job.terminate(), "a released job still terminates");
        let started = Instant::now();
        while child.try_wait().unwrap().is_none() {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "terminate did not end the released job's process"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A job made `lasting` never killed on close in the first place; `release` is for one that
    /// did, so the two agree on where they end up.
    #[cfg(windows)]
    #[test]
    fn a_lasting_job_and_a_released_one_agree() {
        assert_eq!(
            job::Job::lasting().expect("a job object").kills_on_close(),
            Some(false)
        );
        let released = job::Job::new().expect("a job object");
        assert!(released.release());
        assert_eq!(released.kills_on_close(), Some(false));
    }

    #[test]
    fn a_program_that_does_not_exist_says_so() {
        let (sender, _) = mpsc::channel();
        let error = ServerProcess::spawn(
            Path::new("definitely-not-a-language-server-xyz"),
            &[],
            &std::env::temp_dir(),
            Arc::new(Recorder(Mutex::new(sender))),
        )
        .err()
        .unwrap();
        assert!(error.contains("was not found"), "{error}");
    }

    /// What `pump_lines` emits for `bytes`.
    fn pumped(bytes: &[u8], max: usize) -> Vec<String> {
        let mut lines = Vec::new();
        pump_lines(bytes, max, &mut |line| lines.push(line));
        lines
    }

    /// Lines are kept at most `max` bytes: an oversized one is cut and marked, the rest of it
    /// dropped; CRLF ends a line; invalid UTF-8 is replaced; the last line needs no newline.
    #[test]
    fn stderr_lines_are_bounded_and_whatever_bytes_they_hold() {
        assert_eq!(pumped(b"one\r\ntwo\nthree", 100), ["one", "two", "three"]);
        let long = format!("{}\nafter\n", "x".repeat(5000));
        let lines = pumped(long.as_bytes(), 1000);
        assert_eq!(
            lines.len(),
            2,
            "{:?}",
            lines.iter().map(String::len).collect::<Vec<_>>()
        );
        assert!(lines[0].starts_with(&"x".repeat(1000)) && lines[0].ends_with("…(cut)"));
        assert_eq!(lines[1], "after");
        assert_eq!(
            pumped(b"bad \xff\xfe bytes\n", 100),
            ["bad \u{fffd}\u{fffd} bytes"]
        );
        let repeated = "same line\n".repeat(10_000);
        assert_eq!(pumped(repeated.as_bytes(), 100).len(), 10_000);
    }

    /// A child writing many megabytes with no newline: the pipe is drained to the end (the
    /// writer is never blocked), and what is kept is one bounded line.
    #[test]
    fn a_stream_with_no_newline_is_drained_and_kept_bounded() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let total = 16 * 1024 * 1024;
        let writing = std::thread::spawn(move || {
            let chunk = vec![b'z'; 64 * 1024];
            let mut written = 0;
            while written < total {
                writer.write_all(&chunk).unwrap();
                written += chunk.len();
            }
            written
        });
        let started = std::time::Instant::now();
        let mut kept = 0usize;
        let mut lines = 0usize;
        pump_lines(reader, MAX_LOG_LINE, &mut |line| {
            kept += line.len();
            lines += 1;
        });
        assert_eq!(
            writing.join().unwrap(),
            total,
            "the writer was never blocked"
        );
        assert_eq!(lines, 1);
        assert!(kept <= MAX_LOG_LINE + 16, "kept {kept} bytes of {total}");
        assert!(started.elapsed() < std::time::Duration::from_secs(30));
    }

    /// High-volume output in bursts, through a pipe: every line comes through, each bounded, and
    /// the writer finishes.
    #[test]
    fn high_volume_output_is_passed_through_line_by_line() {
        let (reader, mut writer) = std::io::pipe().unwrap();
        let writing = std::thread::spawn(move || {
            for n in 0..50_000 {
                writeln!(writer, "line {n} {}", "y".repeat(n % 200)).unwrap();
            }
        });
        let mut count = 0usize;
        let mut longest = 0usize;
        pump_lines(reader, 100, &mut |line| {
            count += 1;
            longest = longest.max(line.len());
        });
        writing.join().unwrap();
        assert_eq!(count, 50_000);
        assert!(longest <= 100 + "…(cut)".len() + 4, "{longest}");
    }
}
