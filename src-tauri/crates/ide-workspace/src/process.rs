use serde::Serialize;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

// Comparable and clonable so a caller -- and a test -- can hold on to the output of a run
// that was stopped at its deadline as easily as one that finished (WS-5).
#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
    /// Standard output passed its limit; the tool was stopped and what is here is its start.
    pub truncated: bool,
    /// Standard error passed its limit; what is here is its start (the tool ran on).
    pub stderr_truncated: bool,
    /// The tool ended but something it started still held its output open, so reading stopped
    /// after `DRAIN_AFTER_EXIT`: what that process wrote later is not here.
    pub output_incomplete: bool,
    /// Standard output was not valid UTF-8, so `stdout` above is a lossy rendering of it and
    /// every byte that could not be decoded has become U+FFFD (GIT-12.3).
    ///
    /// Recorded because once the bytes have become a `String` this is the only honest signal
    /// left: U+FFFD on its own cannot be told from a file genuinely named with that character.
    /// It says nothing about *which* path is affected -- a flag over the whole of stdout is all
    /// that can be known here, and carrying raw bytes instead would change every tool in the app
    /// for a case only Git has.
    ///
    /// It is a refusal signal and not a step towards support: Yavin's native argv is
    /// `Vec<String>`, so a pathspec that is not valid UTF-8 cannot be expressed at all, and no
    /// amount of recovering the bytes here would let one be sent back.
    pub stdout_not_utf8: bool,
}

/// How long output is still read after the tool itself has ended. Its own output is in the pipe
/// by then and is read in well under this; only a process it started and left running (a signing
/// agent, a daemon) can keep the pipe open longer, and waiting for that one would never end.
pub const DRAIN_AFTER_EXIT: Duration = Duration::from_secs(2);
/// The most of standard error that is kept.
const STDERR_LIMIT: usize = 64 * 1024;
/// The most of standard output that is kept.
const STDOUT_LIMIT: usize = 16 * 1024 * 1024;

/// How much of a tool's output is kept, and whether it may be cut mid-line (WS-5).
///
/// The numbers belong to the caller, not to the runner: a search over a large tree and a
/// linter on one file want the same deadline policy and wildly different amounts of output,
/// and the runner cannot tell which is which. `Caps::default()` is what every caller got
/// before there was a choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    /// The most of standard output that is kept. Reading stops here and the tool is ended.
    pub stdout: usize,
    /// The most of standard error that is kept. Reading goes on past it -- and is dropped --
    /// so the tool is never blocked writing to a pipe nobody is emptying.
    pub stderr: usize,
    /// Cut what is kept back to the last complete line instead of at the byte the cap fell on.
    ///
    /// For a tool read as records -- one JSON object per line, one diagnostic per line -- half
    /// a line is not a smaller answer but an unparseable one, and the parser that meets it
    /// usually discards the whole run rather than the one line. Off by default, because for
    /// plain text shown to a person the last partial line is still worth reading.
    pub line_oriented: bool,
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            stdout: STDOUT_LIMIT,
            stderr: STDERR_LIMIT,
            line_oriented: false,
        }
    }
}

/// How long a tool may run before it is killed. Generous for interactive commands, which all
/// finish in well under a second; a command that is still going after two minutes has hung.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

/// Held while a process is created, by everything in Yavin that creates one.
///
/// Windows hands a child the handles that are marked inheritable *at that moment*, across the
/// whole process -- and the sandbox has to mark its three pipe ends inheritable for the moment
/// it creates its child (`sandbox.rs`), even though it then limits that child to those three
/// by name. A process another thread creates in that moment inherits them too: it would hold
/// the write end of someone else's output open, so the read of it never ends, and it could
/// read and write a stream that was never meant for it.
///
/// There is no way to pass a handle to a child without marking it inheritable, so creating one
/// process at a time is the whole of the remedy, and it works only where it is taken. Every
/// creation in Yavin's own crates takes it; a crate Yavin depends on that starts a process of
/// its own does not, and cannot be made to.
///
/// Take it immediately around the call that creates the process and let it go directly after.
/// It is not re-entrant: `capture` takes it itself, so a caller that holds it and then calls
/// `capture` waits for itself forever.
pub fn creating_a_process() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // A caller that panicked while holding it left nothing behind to protect: the guard covers
    // a call to Windows and no state of our own.
    LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn capture(
    command: Command,
    input: Option<String>,
    cancel: Arc<AtomicBool>,
) -> Result<ToolOutput, String> {
    capture_within(command, input, cancel, DEFAULT_TIMEOUT)
}

/// What `capture_within` says when its caller cancelled the run.
const CANCELLED: &str = "Cancelled";
/// What `capture_within` says when the run outlived its deadline. Worded for Git, its first
/// and busiest caller; `capture_classified` lets other callers say it their own way.
const TIMED_OUT: &str = "Tool timed out. Refresh before retrying a Git operation.";

/// Why a run did not produce output, for callers that tell a user what happened (a stopped or
/// timed-out checker is not a failure to run it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureError {
    /// The caller's cancel flag stopped it.
    Cancelled,
    /// It outlived its deadline and was ended, carrying what it had written by then (WS-5).
    ///
    /// A tool that is killed at its deadline has usually done most of its work: a linter that
    /// timed out over a large tree still found the problems it reported before it ran out of
    /// time. Throwing those away is throwing away the only answer there is. Boxed because the
    /// output is far larger than the other variants and this one is the rare case.
    TimedOut(Box<ToolOutput>),
    /// It could not be started, or its output could not be read.
    Failed(String),
}

/// `capture_within`, with a cancelled or timed-out run told apart from a failed one.
pub fn capture_classified(
    command: Command,
    input: Option<String>,
    cancel: Arc<AtomicBool>,
    timeout: Duration,
) -> Result<ToolOutput, CaptureError> {
    capture_with(command, input, cancel, Some(timeout), Caps::default())
}

/// `capture_classified` with the caller's own limits on how much output is kept (WS-5).
///
/// `timeout` of `None` means it runs until it ends or its caller cancels it, as
/// `capture_until_cancelled` does.
pub fn capture_with(
    command: Command,
    input: Option<String>,
    cancel: Arc<AtomicBool>,
    timeout: Option<Duration>,
    caps: Caps,
) -> Result<ToolOutput, CaptureError> {
    run(command, input, cancel, timeout, caps, None)
}

/// What a caller that only wants a message says about a stopped run.
fn message_for(error: CaptureError) -> String {
    match error {
        CaptureError::Cancelled => CANCELLED.into(),
        CaptureError::TimedOut(_) => TIMED_OUT.into(),
        CaptureError::Failed(message) => message,
    }
}

/// `capture` with an explicit deadline, for the few commands where the default is genuinely
/// too short -- cloning a large repository over a slow network is minutes of legitimate work,
/// and killing it at two minutes would make the feature useless on exactly the repositories
/// people most want it for.
pub fn capture_within(
    command: Command,
    input: Option<String>,
    cancel: Arc<AtomicBool>,
    timeout: Duration,
) -> Result<ToolOutput, String> {
    run(command, input, cancel, Some(timeout), Caps::default(), None).map_err(message_for)
}

/// `capture` with no deadline at all: it runs until it ends or its caller cancels it. For work
/// whose length is the user's to judge -- a checkout of a large tree, a commit whose hooks run a
/// test suite -- where any fixed limit would kill legitimate work half-way through a change to
/// the working tree.
pub fn capture_until_cancelled(
    command: Command,
    input: Option<String>,
    cancel: Arc<AtomicBool>,
) -> Result<ToolOutput, String> {
    run(command, input, cancel, None, Caps::default(), None).map_err(message_for)
}

/// Reads a tool's standard error as it arrives, chunk by chunk (GIT-03).
pub type ErrorWatcher = Box<dyn FnMut(&[u8]) + Send>;

/// `capture_until_cancelled`, with `watch` called on each chunk of standard error as it
/// arrives, for a tool whose progress someone is waiting to see (GIT-03).
pub fn capture_watching_errors(
    command: Command,
    cancel: Arc<AtomicBool>,
    watch: ErrorWatcher,
) -> Result<ToolOutput, String> {
    run(command, None, cancel, None, Caps::default(), Some(watch)).map_err(message_for)
}

/// Reads `from` to its end into `into`, keeping at most `limit` bytes (one more marks the
/// overflow) and raising `over` past it. With `stop_at_limit` reading ends there; without, the
/// rest is read and dropped so the writer is never blocked. Says so on `done` when it ends.
/// How much of one stream is kept, and how the cap is applied to it.
#[derive(Debug, Clone, Copy)]
struct Keep {
    /// The most that is kept; one byte more marks the overflow.
    limit: usize,
    /// Stop reading at the cap. Without it the rest is read and dropped, so the writer is
    /// never blocked on a pipe nobody is emptying.
    stop_at_limit: bool,
    /// Cut what is kept back to its last whole line rather than at the byte the cap fell on.
    line_oriented: bool,
}

fn collect(
    from: impl Read + Send + 'static,
    into: Arc<std::sync::Mutex<Vec<u8>>>,
    keep: Keep,
    over: Arc<AtomicBool>,
    done: std::sync::mpsc::Sender<()>,
) {
    collect_watching(from, into, keep, over, done, None)
}

/// Cuts `kept` back to the end of its last complete line, for a cap that fell mid-record.
///
/// Nothing is cut when there is no complete line at all: a cap small enough to fall inside the
/// first line would otherwise leave the caller with nothing, and a truncated first line is
/// more use than no output and no explanation.
fn to_last_line(kept: &mut Vec<u8>) {
    if let Some(end) = kept.iter().rposition(|byte| *byte == b'\n') {
        kept.truncate(end + 1);
    }
}

/// `collect`, with `watch` called on each chunk as it is read (GIT-03).
///
/// A tool whose progress the user is waiting on -- a clone, so far -- writes it to standard
/// error as it goes, and the buffer this fills is only read when the tool has finished. The
/// watcher sees the same bytes on the way past; it is given the chunk as it came, because
/// where one read ends in the middle of a line is the reader's accident, not a boundary the
/// tool meant, and the caller is the one who knows how to piece its own output together.
fn collect_watching(
    mut from: impl Read + Send + 'static,
    into: Arc<std::sync::Mutex<Vec<u8>>>,
    keep: Keep,
    over: Arc<AtomicBool>,
    done: std::sync::mpsc::Sender<()>,
    mut watch: Option<ErrorWatcher>,
) {
    let Keep {
        limit,
        stop_at_limit,
        line_oriented,
    } = keep;
    std::thread::spawn(move || {
        let mut buffer = [0; 16 * 1024];
        // The cap has been reached and what is kept is settled; the rest is read and dropped.
        // Without this, cutting back to a line boundary would free room for the next chunk to
        // fill, and the output would end mid-line after all.
        let mut full = false;
        loop {
            let count = match from.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => count,
            };
            if let Some(watch) = watch.as_mut() {
                watch(&buffer[..count]);
            }
            if full {
                continue;
            }
            let mut kept = into.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let room = limit.saturating_sub(kept.len());
            kept.extend_from_slice(&buffer[..count.min(room)]);
            if count > room {
                over.store(true, Ordering::Relaxed);
                full = true;
                if line_oriented {
                    to_last_line(&mut kept);
                }
                if stop_at_limit {
                    break;
                }
            }
        }
        let _ = done.send(());
    });
}

fn run(
    mut command: Command,
    input: Option<String>,
    cancel: Arc<AtomicBool>,
    timeout: Option<Duration>,
    caps: Caps,
    watch: Option<ErrorWatcher>,
) -> Result<ToolOutput, CaptureError> {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut child = {
        let _creating = creating_a_process();
        command
            .spawn()
            .map_err(|e| CaptureError::Failed(format!("Cannot start tool: {e}")))?
    };
    let failed = |message: &str| CaptureError::Failed(message.to_string());
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| failed("Missing tool output"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| failed("Missing tool errors"))?;
    // The tool and everything it starts are in one job, so stopping it stops all of them:
    // `taskkill /T` (the fallback) cannot find the children of a parent that has already gone.
    // The job does not end them when it closes: what a tool leaves running on purpose after a
    // normal exit (a signing agent, a file-system monitor) is not Yavin's to end.
    #[cfg(windows)]
    let job = crate::lsp_process::job::Job::lasting().filter(|job| job.assign(&child));
    let overflow = Arc::new(AtomicBool::new(false));
    let stderr_overflow = Arc::new(AtomicBool::new(false));
    let bytes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let errors = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (done, finished) = std::sync::mpsc::channel();
    collect(
        stdout,
        bytes.clone(),
        Keep {
            limit: caps.stdout,
            stop_at_limit: true,
            line_oriented: caps.line_oriented,
        },
        overflow.clone(),
        done.clone(),
    );
    // Standard error is read to its end even past its limit, so the tool is never blocked on it.
    collect_watching(
        stderr,
        errors.clone(),
        Keep {
            limit: caps.stderr,
            stop_at_limit: false,
            line_oriented: caps.line_oriented,
        },
        stderr_overflow.clone(),
        done,
        watch,
    );
    // Never joined: a process the tool started may hold the pipe and never read it.
    if let Some(mut stdin) = child.stdin.take() {
        std::thread::spawn(move || stdin.write_all(input.unwrap_or_default().as_bytes()));
    }
    let start = Instant::now();
    // Decided once per tick, and only once the process is confirmed still running --
    // `try_wait()` is checked first every iteration (see the loop below) so a process
    // that finishes naturally always wins the race against a cancel/overflow/timeout
    // observed in that same tick: killing an already-exited child is a harmless
    // no-op, but reporting a real, successful exit as "Cancelled" would not be.
    let mut kill_reason: Option<&'static str> = None;
    let mut killed = false;
    let status = loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|e| CaptureError::Failed(e.to_string()))?
        {
            break status;
        }
        kill_reason = stop_reason(
            cancel.load(Ordering::Relaxed),
            overflow.load(Ordering::Relaxed),
            timeout.is_some_and(|timeout| start.elapsed() > timeout),
        );
        if kill_reason.is_some() && !killed {
            killed = true;
            #[cfg(windows)]
            if let Some(job) = &job {
                job.terminate();
            }
            kill_tree(&mut child);
        }
        std::thread::sleep(poll_interval(start.elapsed()));
    };
    // A cancelled run has nothing worth waiting for, and a timed-out one has only what it has
    // already written -- which is in the buffers below, not in the pipe. Neither waits.
    let stopped_early = outcome(kill_reason, overflow.load(Ordering::Relaxed));
    if stopped_early == Some(Stopped::Cancelled) {
        return Err(CaptureError::Cancelled);
    }
    // The tool has ended, so its output is already written: reading it to the end takes
    // moments. It is waited for with a deadline all the same, because the pipes close only when
    // every process holding them has -- and one the tool started and left running (measured:
    // 40 s behind an orphaned `git-remote-http`; without a limit, a signing agent that inherited
    // the handles made the call never return) may hold them for as long as it lives.
    let deadline = Instant::now() + DRAIN_AFTER_EXIT;
    let mut output_incomplete = false;
    if stopped_early.is_none() {
        for _ in 0..2 {
            let left = deadline.saturating_duration_since(Instant::now());
            if finished.recv_timeout(left).is_err() {
                output_incomplete = true;
                break;
            }
        }
    } else {
        // Killed at its deadline: the readers are still at their pipes and what they have is
        // what there is, so the rest of the output is knowingly not here.
        output_incomplete = true;
    }
    let take = |from: &Arc<std::sync::Mutex<Vec<u8>>>| {
        std::mem::take(&mut *from.lock().unwrap_or_else(|poisoned| poisoned.into_inner()))
    };
    let (bytes, errors) = (take(&bytes), take(&errors));
    let truncated = overflow.load(Ordering::Relaxed);
    // `outcome` only ever sees `kill_reason` -- a value already fixed during the loop
    // above -- never the live `cancel` flag. That is what makes it structurally
    // impossible for a cancel flag flipping true *after* the process already finished
    // to turn an otherwise-successful result into a reported cancellation. (Called
    // once more here only because `truncated` is final once the output is read.)
    let stopped = outcome(kill_reason, truncated);
    let output = ToolOutput {
        // Lossy, like stderr below, rather than failing the whole call: a path that is not
        // valid UTF-8 is legal on Linux and turns up after a latin-1 checkout on any OS, and
        // hard-erroring meant one such filename anywhere in a repository made `git status`
        // -- and therefore the entire Source Control panel -- fail with a message that never
        // said which file. One unreadable name rendered with replacement characters is a far
        // smaller failure than no Git UI at all.
        stdout_not_utf8: std::str::from_utf8(&bytes).is_err(),
        stdout: String::from_utf8_lossy(&bytes).into_owned(),
        stderr: String::from_utf8_lossy(&errors).into_owned(),
        code: status.code().unwrap_or(-1),
        truncated,
        stderr_truncated: stderr_overflow.load(Ordering::Relaxed),
        output_incomplete,
    };
    match stopped {
        Some(Stopped::Cancelled) => Err(CaptureError::Cancelled),
        Some(Stopped::TimedOut) => Err(CaptureError::TimedOut(Box::new(output))),
        None => Ok(output),
    }
}

/// Terminates the child and everything it started. `Child::kill()` maps to
/// `TerminateProcess`, which ends only that one process: on Windows `git.exe` runs
/// `git-remote-http`/`ssh`/hooks as children (and some installs put a launcher in
/// front of the real `git.exe`), so killing just the parent leaves the network
/// process alive and its pipes open. `taskkill /T` walks the tree.
pub fn kill_tree(child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .creation_flags(0x08000000)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    // Still needed off Windows, and as a fallback if `taskkill` was unavailable.
    let _ = child.kill();
}

/// How long to sleep between checks on a running process (or a lock being waited
/// for): ~1 ms at first, growing to the original 20 ms ceiling after ~150 ms. Git
/// commands are mostly short, and a fixed 20 ms quantum measurably added ~14 ms of
/// dead time to every one of them; cancel/timeout latency stays bounded by the
/// ceiling because long-running work reaches it quickly.
pub fn poll_interval(elapsed: Duration) -> Duration {
    Duration::from_millis((1 + elapsed.as_millis() as u64 / 8).min(20))
}

/// Which reason (if any) the still-running process should be killed for, given the
/// three independent conditions the poll loop watches. Pulled out as a pure function
/// so the priority order between them is exhaustively unit-testable without spawning
/// a real process; the loop above only calls this once it already knows (via
/// `try_wait()`) the process hasn't exited on its own this tick.
fn stop_reason(cancelled: bool, overflowed: bool, timed_out: bool) -> Option<&'static str> {
    if cancelled {
        Some("cancelled")
    } else if overflowed {
        Some("truncated")
    } else if timed_out {
        Some("timed out")
    } else {
        None
    }
}

/// Turns the loop's fixed `kill_reason` (never the live flags) into the final
/// success/failure classification. Taking `kill_reason` -- a plain value decided
/// once, while the process was confirmed still running -- rather than reading
/// `cancel`/`overflow` directly is what makes it structurally impossible for a
/// cancel flag that flips true only after the process already exited (e.g. while
/// `capture()` is still joining its reader threads) to turn an already-successful
/// result into a reported cancellation: this function has no way to observe that
/// later flip at all.
fn outcome(kill_reason: Option<&'static str>, truncated: bool) -> Option<Stopped> {
    if kill_reason == Some("cancelled") {
        return Some(Stopped::Cancelled);
    }
    if kill_reason == Some("timed out") && !truncated {
        return Some(Stopped::TimedOut);
    }
    None
}

/// What ended a run short of its own exit, as `outcome` classifies it. Not the public error:
/// a timed-out run still has to be given its output before a caller hears about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stopped {
    Cancelled,
    TimedOut,
}

#[cfg(test)]
mod tests {
    use super::*;
    // Only the Windows test below uses it: the one thing that needs a `PathBuf` here is the
    // extended-length form, which does not exist off Windows.
    #[cfg(windows)]
    use std::path::PathBuf;
    use std::sync::atomic::AtomicBool;

    // --- LANG-03: the working directory a child is actually given ---------------------------

    /// A captured tool runs in the folder it was given, even when that is the canonical form
    /// validation returns -- which on Windows is the extended-length one (LANG-03).
    ///
    /// `cmd.exe` is what every `node_modules/.bin` shim is (npx, vitest, jest, playwright), and
    /// it refuses an extended-length working directory: given one it prints "UNC paths are not
    /// supported. Defaulting to Windows directory." and starts in `C:\Windows`, where a runner
    /// finds no configuration and no tests. It never sees one here, because `Command` converts
    /// a verbatim directory to the plain form before `CreateProcess` -- measured, not assumed:
    /// the same folder passed straight to `CreateProcess` (.NET's `ProcessStartInfo`, which
    /// does not convert) produces exactly that warning. The terminal cannot rely on this and
    /// converts for itself: ConPTY does not spawn through `Command`.
    ///
    /// This pins the behaviour rather than the mechanism, so if the conversion ever stops
    /// happening underneath, this fails and `plain_form` belongs in the line above.
    #[cfg(windows)]
    #[test]
    fn a_captured_tool_runs_in_the_folder_it_was_given_however_that_folder_is_spelled() {
        let directory = std::env::temp_dir().join("yavin-lang03-cwd");
        std::fs::create_dir_all(&directory).expect("a directory to run in");
        let _scratch = crate::test_scratch::Scratch::new(directory.clone());
        let canonical = std::fs::canonicalize(&directory).expect("its canonical form");
        assert!(
            canonical.to_string_lossy().starts_with(r"\\?\"),
            "canonicalize gives the extended-length form: {}",
            canonical.display()
        );

        // `cmd.exe` is what every `node_modules/.bin` shim is, and it prints where it is.
        let mut command = Command::new("cmd.exe");
        command.args(["/c", "cd"]).current_dir(&canonical);
        let output = capture_within(
            command,
            None,
            Arc::new(AtomicBool::new(false)),
            Duration::from_secs(30),
        )
        .expect("cmd.exe ran");
        let printed = output.stdout.trim().to_string();
        assert_eq!(
            PathBuf::from(&printed),
            crate::paths::plain_form(canonical.clone()),
            "cmd.exe started in the folder it was given, not in the Windows directory \
             (it printed {printed})"
        );
        assert!(
            !printed.contains(r"\Windows"),
            "it printed {printed}, which is where cmd.exe lands when it refuses a cwd"
        );
        let _ = std::fs::remove_dir(&directory);
    }

    #[test]
    fn stop_reason_prefers_cancellation_over_every_other_condition() {
        assert_eq!(stop_reason(true, false, false), Some("cancelled"));
        assert_eq!(stop_reason(true, true, true), Some("cancelled"));
    }

    #[test]
    fn stop_reason_prefers_truncation_over_timeout_when_not_cancelled() {
        assert_eq!(stop_reason(false, true, false), Some("truncated"));
        assert_eq!(stop_reason(false, true, true), Some("truncated"));
    }

    #[test]
    fn stop_reason_reports_timeout_only_once_nothing_else_applies() {
        assert_eq!(stop_reason(false, false, true), Some("timed out"));
    }

    #[test]
    fn stop_reason_is_none_when_nothing_applies() {
        assert_eq!(stop_reason(false, false, false), None);
    }

    /// The actual regression test for the bug this module's revision fixes: the
    /// pre-fix code's post-loop check (`if cancel.load() { return Err("Cancelled") }`)
    /// re-read the *live* flag whenever the function happened to reach that line --
    /// so a cancel request arriving after the process had already exited (while
    /// `capture()` was still joining its reader threads, a real if narrow window)
    /// would still discard a genuinely successful result. `outcome` closes this by
    /// construction: it only ever sees `kill_reason`, a value already fixed while the
    /// process was still confirmed running, never the flags themselves -- so there is
    /// no code path left for a later flip to reach. These cases are exhaustive over
    /// every `(kill_reason, truncated)` combination `capture()` can actually produce.
    #[test]
    fn outcome_is_ok_when_nothing_stopped_the_process() {
        assert_eq!(outcome(None, false), None);
        assert!(
            outcome(None, true).is_none(),
            "truncated alone is not an error"
        );
    }

    #[test]
    fn outcome_reports_cancellation_regardless_of_truncation() {
        assert_eq!(outcome(Some("cancelled"), false), Some(Stopped::Cancelled));
        assert_eq!(outcome(Some("cancelled"), true), Some(Stopped::Cancelled));
    }

    #[test]
    fn outcome_reports_timeout_only_when_not_also_truncated() {
        assert_eq!(outcome(Some("timed out"), false), Some(Stopped::TimedOut));
        assert!(
            outcome(Some("timed out"), true).is_none(),
            "a truncated timeout is reported as truncated output, not a timeout error"
        );
    }

    #[test]
    fn outcome_never_errors_for_the_truncated_kill_reason_alone() {
        // kill_reason == "truncated" only ever arises together with truncated == true
        // (see stop_reason), but outcome makes no such assumption -- proving it stays
        // Ok either way keeps the two functions independently correct.
        assert_eq!(outcome(Some("truncated"), true), None);
        assert_eq!(outcome(Some("truncated"), false), None);
    }

    /// The bug the final audit reproduced: killing only the direct child left a
    /// descendant holding the output pipe, and `capture()` then waited for it (40 s
    /// against a stalled `git-remote-http`). `ping` is a grandchild of `cmd` here, the
    /// same shape as `git.exe` -> `git-remote-http`.
    #[cfg(windows)]
    #[test]
    fn cancelling_does_not_wait_for_a_descendant_that_keeps_the_pipes_open() {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            flag.store(true, Ordering::Relaxed);
        });

        let mut command = Command::new("cmd");
        // The grandchild lives about thirty seconds and holds the pipes the whole time.
        command.args(["/C", "ping", "-n", "30", "127.0.0.1"]);
        let start = Instant::now();
        let result = capture(command, None, cancel);
        assert_eq!(result.unwrap_err(), "Cancelled");
        // Twenty seconds, because the grandchild lives for thirty: anything under twenty is a
        // cancel that did not wait for it, which is the whole claim. A tighter wall measures how
        // fast this machine spawns and tears down `cmd /C ping` instead -- under a second idle,
        // and five under a full workspace run, which is what failed this at five seconds. A
        // cancel being quick is worth having and is not what this test is for; it would need its
        // own measurement, run alone.
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "cancel took {:?}; it must not wait for the grandchild to exit",
            start.elapsed()
        );
    }

    /// The tool ends at once but leaves a process running that inherited its output pipe
    /// (`start /B`): the same shape as a commit whose signing agent stays up. Reading to the end
    /// of the pipe would last as long as that process -- 30 s here, for ever for an agent.
    #[cfg(windows)]
    #[test]
    fn a_tool_that_has_ended_is_not_waited_on_for_what_it_left_running() {
        let mut command = Command::new("cmd");
        command.args(["/C", "echo done& start /B ping -n 30 127.0.0.1"]);
        let start = Instant::now();
        let output = capture(command, None, Arc::new(AtomicBool::new(false))).unwrap();
        // The drain's own bound, and then eighteen seconds: the process left running lives
        // thirty, so anything short of that is a drain that did not wait for it. A tighter wall
        // measures how fast this machine starts a `cmd` and a `ping` -- a second idle, ten
        // while the three tests around it are starting their own (WS-5.7).
        assert!(
            start.elapsed() < DRAIN_AFTER_EXIT + Duration::from_secs(18),
            "took {:?}: it waited for the process the tool left running",
            start.elapsed()
        );
        assert_eq!(output.code, 0);
        assert!(output.stdout.contains("done"), "{:?}", output.stdout);
        assert!(output.output_incomplete);
    }

    #[test]
    fn output_read_to_its_end_is_complete_and_says_when_standard_error_was_cut() {
        let quiet = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/C", "echo out& echo err 1>&2"]);
            command
        } else {
            let mut command = Command::new("sh");
            command.args(["-c", "echo out; echo err 1>&2"]);
            command
        };
        let output = capture(quiet, None, Arc::new(AtomicBool::new(false))).unwrap();
        assert!(output.stdout.contains("out") && output.stderr.contains("err"));
        assert!(!output.truncated && !output.stderr_truncated && !output.output_incomplete);

        // About 100 KiB on standard error: past its limit, and the tool still runs to its end.
        let loud = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args([
                "/C",
                "for /L %i in (1,1,2000) do @echo 0123456789012345678901234567890123456789012345678 1>&2",
            ]);
            command
        } else {
            let mut command = Command::new("sh");
            command.args([
                "-c",
                "head -c 100000 /dev/zero | tr '\\0' 'x' 1>&2; echo end",
            ]);
            command
        };
        let output = capture(loud, None, Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(output.code, 0);
        assert!(output.stderr_truncated);
        assert_eq!(output.stderr.len(), STDERR_LIMIT);
        assert!(!output.truncated && !output.output_incomplete);
    }

    #[test]
    fn a_run_without_a_deadline_ends_only_when_cancelled() {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            flag.store(true, Ordering::Relaxed);
        });
        let start = Instant::now();
        assert_eq!(
            capture_until_cancelled(long_running(), None, cancel).unwrap_err(),
            "Cancelled"
        );
        // A wall is needed here and not only for tidiness: the run has no deadline of its own,
        // so a cancel that did not work would hang the suite rather than fail it. Twenty seconds
        // is as good a backstop as five and does not fail for a busy machine (WS-5.7).
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "took {:?}: the cancel did not end a run that has no deadline of its own",
            start.elapsed()
        );
    }

    /// A real, end-to-end proof that cancellation still actually terminates a
    /// genuinely still-running process (not just that `outcome`'s classification is
    /// pure) -- a long-lived `git`-shaped command, cancelled shortly after it starts,
    /// must be killed and reported as cancelled within a small bound, not run to
    /// completion or hang until the 120s timeout.
    #[test]
    fn a_genuinely_running_process_is_actually_killed_on_cancellation() {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            flag.store(true, Ordering::Relaxed);
        });

        // `ping`, not `timeout`: `timeout` refuses to run without a console for its input
        // ("Input redirection is not supported") and exits at once, so on the CI runner there
        // was nothing left to cancel and the test failed there only.
        let mut command = Command::new("cmd");
        command.args(["/C", "ping", "-n", "30", "127.0.0.1"]);
        let start = Instant::now();
        let result = capture(command, None, cancel);
        assert_eq!(result.unwrap_err(), "Cancelled");
        // Twenty seconds, because the process runs for thirty: under twenty is a cancel that
        // killed it rather than waited it out, which is the whole claim (WS-5.7).
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "took {:?}: cancellation should stop the process, not wait out its full 30s course",
            start.elapsed()
        );
    }

    /// A command that runs for ~30 s unless stopped.
    fn long_running() -> Command {
        if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/C", "ping", "-n", "30", "127.0.0.1"]);
            command
        } else {
            let mut command = Command::new("sleep");
            command.arg("30");
            command
        }
    }

    /// WS-5: a cap that falls inside a record cuts back to the last whole line.
    #[test]
    fn a_line_oriented_cap_ends_on_a_whole_line_and_a_plain_one_does_not() {
        let kept = |limit: usize, line_oriented: bool| {
            let into = Arc::new(std::sync::Mutex::new(Vec::new()));
            let over = Arc::new(AtomicBool::new(false));
            let (done, finished) = std::sync::mpsc::channel();
            // Six 10-byte records, so a cap of 45 falls in the middle of the fifth.
            let records: Vec<u8> = (0..6)
                .flat_map(|n| format!("{n}23456789\n").into_bytes())
                .collect();
            collect(
                std::io::Cursor::new(records),
                into.clone(),
                Keep {
                    limit,
                    stop_at_limit: false,
                    line_oriented,
                },
                over.clone(),
                done,
            );
            finished.recv_timeout(Duration::from_secs(5)).unwrap();
            let bytes = std::mem::take(&mut *into.lock().unwrap());
            (
                String::from_utf8(bytes).unwrap(),
                over.load(Ordering::Relaxed),
            )
        };

        let (lines, overflowed) = kept(45, true);
        assert!(overflowed, "45 bytes of a 60-byte stream is over the cap");
        assert_eq!(lines, "023456789\n123456789\n223456789\n323456789\n");
        assert!(
            lines.ends_with('\n'),
            "a reader of records must never see half of one"
        );

        let (bytes, overflowed) = kept(45, false);
        assert!(overflowed);
        assert_eq!(
            bytes, "023456789\n123456789\n223456789\n323456789\n42345",
            "cut at the byte"
        );

        // A cap too small for even one record keeps what it can rather than nothing at all.
        assert_eq!(kept(4, true).0, "0234");
        // And nothing is cut when the stream fits.
        assert!(
            !kept(1000, true).1,
            "a stream that fits is not over its cap"
        );
        assert_eq!(kept(1000, true).0.lines().count(), 6);
    }

    /// WS-5: the cut is made once, so what is kept does not creep past the line it ended on.
    #[test]
    fn output_read_past_its_cap_still_ends_where_it_was_cut() {
        let into = Arc::new(std::sync::Mutex::new(Vec::new()));
        let over = Arc::new(AtomicBool::new(false));
        let (done, finished) = std::sync::mpsc::channel();
        // More than one read's worth, so chunks keep arriving after the cap is reached. Standard
        // error is read to its end this way, so the tool is never blocked writing to it.
        let records: Vec<u8> = (0..8000)
            .flat_map(|n| format!("record {n}\n").into_bytes())
            .collect();
        collect(
            std::io::Cursor::new(records),
            into.clone(),
            Keep {
                limit: 1000,
                stop_at_limit: false,
                line_oriented: true,
            },
            over.clone(),
            done,
        );
        finished.recv_timeout(Duration::from_secs(5)).unwrap();
        let kept = String::from_utf8(std::mem::take(&mut *into.lock().unwrap())).unwrap();
        assert!(over.load(Ordering::Relaxed));
        assert!(
            kept.len() <= 1000,
            "kept {} bytes for a cap of 1000",
            kept.len()
        );
        assert!(
            kept.ends_with('\n'),
            "ends mid-record: {:?}",
            &kept[kept.len() - 20..]
        );
        assert!(kept.starts_with("record 0\n"), "the start is what is kept");
    }

    /// WS-5: the caller's own caps, and the defaults they replace.
    #[test]
    fn caps_default_to_what_every_caller_had_before_they_were_a_choice() {
        let caps = Caps::default();
        assert_eq!(caps.stdout, 16 * 1024 * 1024);
        assert_eq!(caps.stderr, 64 * 1024);
        assert!(
            !caps.line_oriented,
            "plain text keeps its last partial line"
        );
    }

    /// WS-5: a tool told to keep little says so, on a line boundary, through the public API.
    #[cfg(windows)]
    #[test]
    fn a_run_with_a_small_cap_reports_truncation_and_keeps_whole_lines() {
        let mut command = Command::new("cmd");
        command.args([
            "/C",
            "for /L %i in (1,1,400) do @echo line %i of four hundred",
        ]);
        let output = capture_with(
            command,
            None,
            Arc::new(AtomicBool::new(false)),
            Some(Duration::from_secs(60)),
            Caps {
                stdout: 500,
                line_oriented: true,
                ..Caps::default()
            },
        )
        .expect("a truncated run still succeeds");
        assert!(output.truncated, "400 lines do not fit in 500 bytes");
        assert!(output.stdout.ends_with('\n'), "{:?}", output.stdout);
        assert!(output.stdout.starts_with("line 1 "), "{:?}", output.stdout);
        assert!(output.stdout.len() <= 500);
    }

    /// WS-5: what a tool wrote before its deadline is not thrown away with it.
    #[cfg(windows)]
    #[test]
    fn a_run_stopped_at_its_deadline_hands_back_what_it_had_written() {
        // Writes a line, then runs on for ~30 s: the shape of a checker that reports as it
        // goes over a tree too large to finish inside its deadline.
        let mut command = Command::new("cmd");
        command.args(["/C", "echo found something& ping -n 30 127.0.0.1"]);
        let error = capture_with(
            command,
            None,
            Arc::new(AtomicBool::new(false)),
            Some(Duration::from_millis(600)),
            Caps::default(),
        )
        .expect_err("it cannot have finished");
        let CaptureError::TimedOut(output) = error else {
            panic!("expected a timeout, got {error:?}");
        };
        assert!(
            output.stdout.contains("found something"),
            "the work it did finish is lost: {:?}",
            output.stdout
        );
        assert!(
            output.output_incomplete,
            "a run that was cut short must say its output is not all there"
        );
    }

    #[test]
    fn a_classified_run_tells_cancelled_timed_out_and_failed_apart() {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            flag.store(true, Ordering::Relaxed);
        });
        assert_eq!(
            capture_classified(long_running(), None, cancel, Duration::from_secs(20)).unwrap_err(),
            CaptureError::Cancelled
        );
        // What it had written by the deadline comes back with the timeout; that it is the
        // tool's own output is pinned by its own test below. Here only the kind matters.
        assert!(matches!(
            capture_classified(
                long_running(),
                None,
                Arc::new(AtomicBool::new(false)),
                Duration::from_millis(300)
            )
            .unwrap_err(),
            CaptureError::TimedOut(_)
        ));
        assert!(matches!(
            capture_classified(
                Command::new("yavin-no-such-program"),
                None,
                Arc::new(AtomicBool::new(false)),
                Duration::from_secs(5)
            ),
            Err(CaptureError::Failed(_))
        ));
        // The string API is unchanged for its existing callers (Git words the timeout).
        assert_eq!(
            capture_within(
                long_running(),
                None,
                Arc::new(AtomicBool::new(false)),
                Duration::from_millis(300)
            )
            .unwrap_err(),
            TIMED_OUT
        );
    }

    /// Nothing creates a process while the guard is held. The sandbox marks its pipes
    /// inheritable for exactly that moment, and a child created in it would inherit them.
    #[test]
    fn a_process_is_not_created_while_another_is_being_created() {
        use std::sync::atomic::AtomicUsize;
        static STARTED: AtomicUsize = AtomicUsize::new(0);
        let held = creating_a_process();
        let waiting = std::thread::spawn(|| {
            let _creating = creating_a_process();
            STARTED.fetch_add(1, Ordering::SeqCst);
            // Created the way the guard's holders create one -- directly, not through
            // `capture`, which takes the guard itself and would wait for this one.
            Command::new("yavin-no-such-program").spawn().ok();
        });
        // While the guard is held, the other thread is still waiting for it.
        for _ in 0..20 {
            assert_eq!(
                STARTED.load(Ordering::SeqCst),
                0,
                "a process was created while one was being created"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(held);
        waiting.join().expect("the waiting thread finishes");
        assert_eq!(STARTED.load(Ordering::SeqCst), 1, "and then it goes ahead");
    }

    /// A caller that panicked holding it leaves it usable: it covers a call to Windows, not
    /// state of ours, so there is nothing a later caller could find half-made.
    #[test]
    fn a_panic_while_it_is_held_does_not_shut_the_door() {
        let panicked = std::thread::spawn(|| {
            let _creating = creating_a_process();
            panic!("while creating");
        })
        .join();
        assert!(panicked.is_err());
        let _creating = creating_a_process();
    }
    /// GIT-12.3: output that is not valid text says so, and still hands back the lossy rendering.
    ///
    /// The flag exists because once the bytes have become a `String` nothing else can tell a
    /// file genuinely named with U+FFFD from one whose name was undecodable -- and only the
    /// former can be acted on. `type` is used rather than `echo` because a batch `echo` cannot
    /// emit arbitrary bytes, and the bytes are the subject.
    #[cfg(windows)]
    #[test]
    fn output_that_is_not_valid_text_is_reported_as_such_and_still_returned() {
        let directory = std::env::temp_dir().join("yavin-git123-notutf8");
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("name.bin");
        // A lone 0x80 continuation byte: valid Latin-1, never valid UTF-8. The shape a path has
        // after a latin-1 checkout, which is where this turns up in practice.
        std::fs::write(&file, b"before \x80 after\r\n").unwrap();

        let mut command = Command::new("cmd");
        command.args(["/C", "type", file.to_str().unwrap()]);
        let output = capture_with(
            command,
            None,
            Arc::new(AtomicBool::new(false)),
            Some(Duration::from_secs(60)),
            Caps::default(),
        )
        .expect("an undecodable byte is not a failure to run");

        assert!(output.stdout_not_utf8, "{:?}", output.stdout);
        // Lossy, not empty and not an error: the Source Control panel still renders.
        assert!(output.stdout.contains('\u{FFFD}'), "{:?}", output.stdout);
        assert!(output.stdout.contains("before "), "{:?}", output.stdout);
        assert!(output.stdout.contains(" after"), "{:?}", output.stdout);
        assert_eq!(output.code, 0);
        std::fs::remove_dir_all(&directory).ok();
    }

    /// GIT-12.3: and valid text does not set it -- including text that really does contain the
    /// replacement character, which is the case the flag exists to tell apart.
    #[cfg(windows)]
    #[test]
    fn valid_text_is_not_reported_as_invalid_even_when_it_holds_a_replacement_character() {
        let directory = std::env::temp_dir().join("yavin-git123-utf8");
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("name.txt");
        // U+FFFD, properly encoded. A file may legitimately be named this way.
        std::fs::write(&file, "a \u{FFFD} name\r\n".as_bytes()).unwrap();

        let mut command = Command::new("cmd");
        command.args(["/C", "type", file.to_str().unwrap()]);
        let output = capture_with(
            command,
            None,
            Arc::new(AtomicBool::new(false)),
            Some(Duration::from_secs(60)),
            Caps::default(),
        )
        .expect("valid text runs");

        assert!(
            !output.stdout_not_utf8,
            "a correctly encoded U+FFFD is not an encoding failure: {:?}",
            output.stdout
        );
        assert!(output.stdout.contains('\u{FFFD}'), "{:?}", output.stdout);
        std::fs::remove_dir_all(&directory).ok();
    }
    /// GIT-12.3: the flag reaches the renderer under the name the TypeScript side reads.
    ///
    /// `git_exec` returns `ToolOutput` as it stands, so there is no conversion step to test --
    /// which is exactly why this is worth pinning. A later `#[serde(rename_all)]` or a `skip`
    /// on the field would compile, pass every other test, and silently leave the Source Control
    /// panel unable to tell an unreadable name from a real one.
    #[test]
    fn the_encoding_flag_is_serialized_under_the_name_the_renderer_reads() {
        let output = ToolOutput {
            stdout: "x".into(),
            stderr: String::new(),
            code: 0,
            truncated: false,
            stderr_truncated: false,
            output_incomplete: false,
            stdout_not_utf8: true,
        };
        let json = serde_json::to_value(&output).unwrap();
        assert_eq!(
            json.get("stdout_not_utf8"),
            Some(&serde_json::Value::Bool(true)),
            "`ToolOutput.stdout_not_utf8` in src/services/native.ts reads this exact key: {json}"
        );
    }
}
