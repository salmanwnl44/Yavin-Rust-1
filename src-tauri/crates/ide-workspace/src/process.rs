use serde::Serialize;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

#[derive(Serialize, Debug)]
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
}

/// How long output is still read after the tool itself has ended. Its own output is in the pipe
/// by then and is read in well under this; only a process it started and left running (a signing
/// agent, a daemon) can keep the pipe open longer, and waiting for that one would never end.
pub const DRAIN_AFTER_EXIT: Duration = Duration::from_secs(2);
/// The most of standard error that is kept.
const STDERR_LIMIT: usize = 64 * 1024;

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
    /// It outlived its deadline and was ended.
    TimedOut,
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
    capture_within(command, input, cancel, timeout).map_err(|error| match error.as_str() {
        CANCELLED => CaptureError::Cancelled,
        TIMED_OUT => CaptureError::TimedOut,
        _ => CaptureError::Failed(error),
    })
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
    run(command, input, cancel, Some(timeout))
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
    run(command, input, cancel, None)
}

/// Reads `from` to its end into `into`, keeping at most `limit` bytes (one more marks the
/// overflow) and raising `over` past it. With `stop_at_limit` reading ends there; without, the
/// rest is read and dropped so the writer is never blocked. Says so on `done` when it ends.
fn collect(
    mut from: impl Read + Send + 'static,
    into: Arc<std::sync::Mutex<Vec<u8>>>,
    limit: usize,
    stop_at_limit: bool,
    over: Arc<AtomicBool>,
    done: std::sync::mpsc::Sender<()>,
) {
    std::thread::spawn(move || {
        let mut buffer = [0; 16 * 1024];
        loop {
            let count = match from.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => count,
            };
            let mut kept = into.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let room = limit.saturating_sub(kept.len());
            kept.extend_from_slice(&buffer[..count.min(room)]);
            if count > room {
                over.store(true, Ordering::Relaxed);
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
) -> Result<ToolOutput, String> {
    const LIMIT: u64 = 16 * 1024 * 1024;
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
            .map_err(|e| format!("Cannot start tool: {e}"))?
    };
    let stdout = child.stdout.take().ok_or("Missing tool output")?;
    let stderr = child.stderr.take().ok_or("Missing tool errors")?;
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
        LIMIT as usize,
        true,
        overflow.clone(),
        done.clone(),
    );
    // Standard error is read to its end even past its limit, so the tool is never blocked on it.
    collect(
        stderr,
        errors.clone(),
        STDERR_LIMIT,
        false,
        stderr_overflow.clone(),
        done,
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
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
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
    // A cancelled or timed-out run has nothing worth waiting for.
    outcome(kill_reason, overflow.load(Ordering::Relaxed))?;
    // The tool has ended, so its output is already written: reading it to the end takes
    // moments. It is waited for with a deadline all the same, because the pipes close only when
    // every process holding them has -- and one the tool started and left running (measured:
    // 40 s behind an orphaned `git-remote-http`; without a limit, a signing agent that inherited
    // the handles made the call never return) may hold them for as long as it lives.
    let deadline = Instant::now() + DRAIN_AFTER_EXIT;
    let mut output_incomplete = false;
    for _ in 0..2 {
        let left = deadline.saturating_duration_since(Instant::now());
        if finished.recv_timeout(left).is_err() {
            output_incomplete = true;
            break;
        }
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
    outcome(kill_reason, truncated)?;
    Ok(ToolOutput {
        // Lossy, like stderr below, rather than failing the whole call: a path that is not
        // valid UTF-8 is legal on Linux and turns up after a latin-1 checkout on any OS, and
        // hard-erroring meant one such filename anywhere in a repository made `git status`
        // -- and therefore the entire Source Control panel -- fail with a message that never
        // said which file. One unreadable name rendered with replacement characters is a far
        // smaller failure than no Git UI at all.
        stdout: String::from_utf8_lossy(&bytes).into_owned(),
        stderr: String::from_utf8_lossy(&errors).into_owned(),
        code: status.code().unwrap_or(-1),
        truncated,
        stderr_truncated: stderr_overflow.load(Ordering::Relaxed),
        output_incomplete,
    })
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
fn outcome(kill_reason: Option<&'static str>, truncated: bool) -> Result<(), String> {
    if kill_reason == Some("cancelled") {
        return Err(CANCELLED.into());
    }
    if kill_reason == Some("timed out") && !truncated {
        return Err(TIMED_OUT.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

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
        assert!(outcome(None, false).is_ok());
        assert!(
            outcome(None, true).is_ok(),
            "truncated alone is not an error"
        );
    }

    #[test]
    fn outcome_reports_cancellation_regardless_of_truncation() {
        assert_eq!(outcome(Some("cancelled"), false), Err("Cancelled".into()));
        assert_eq!(outcome(Some("cancelled"), true), Err("Cancelled".into()));
    }

    #[test]
    fn outcome_reports_timeout_only_when_not_also_truncated() {
        assert!(outcome(Some("timed out"), false).is_err());
        assert!(
            outcome(Some("timed out"), true).is_ok(),
            "a truncated timeout is reported as truncated output, not a timeout error"
        );
    }

    #[test]
    fn outcome_never_errors_for_the_truncated_kill_reason_alone() {
        // kill_reason == "truncated" only ever arises together with truncated == true
        // (see stop_reason), but outcome makes no such assumption -- proving it stays
        // Ok either way keeps the two functions independently correct.
        assert!(outcome(Some("truncated"), true).is_ok());
        assert!(outcome(Some("truncated"), false).is_ok());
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
        command.args(["/C", "ping", "-n", "30", "127.0.0.1"]);
        let start = Instant::now();
        let result = capture(command, None, cancel);
        assert_eq!(result.unwrap_err(), "Cancelled");
        assert!(
            start.elapsed() < Duration::from_secs(5),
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
        assert!(
            start.elapsed() < DRAIN_AFTER_EXIT + Duration::from_secs(5),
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
        assert!(start.elapsed() < Duration::from_secs(5));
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
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "cancellation should stop the process almost immediately, not wait for it \
             to run its full 30s course"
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
        assert_eq!(
            capture_classified(
                long_running(),
                None,
                Arc::new(AtomicBool::new(false)),
                Duration::from_millis(300)
            )
            .unwrap_err(),
            CaptureError::TimedOut
        );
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
}
