use super::*;
use crate::test_scratch::Scratch;
use ide_terminal_protocol::{
    ShellSignal, TerminalDetached, TerminalErrorEvent, TerminalExit, TerminalMessage,
    TerminalOutputChunk, TerminalProfile, TerminalShellEvent, FIRST_SEQUENCE,
};
use std::path::Path;
// Only `ending_a_session_does_not_wait_on_the_console_host` uses this, and that test is
// Windows-only -- `cargo clippy -D warnings` on Linux fails on the unused import otherwise.
#[cfg(windows)]
use std::sync::mpsc;
use std::sync::Condvar;
use std::sync::LazyLock;
use std::time::Instant;

const WORKSPACE: &str = "file://c:/test-workspace";

fn shell(name: &str, path: &str, is_default: bool) -> Shell {
    Shell {
        name: name.into(),
        path: path.into(),
        kind: ShellKind::of(path),
        platform: "windows",
        available: true,
        reason: None,
        is_default,
    }
}

fn offered() -> Vec<Shell> {
    vec![
        shell("First", "C:/Windows/System32/cmd.exe", true),
        shell("Second", "C:/Program Files/Git/bin/bash.exe", false),
    ]
}

// --- Recording events ------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum Event {
    Output(TerminalOutputChunk),
    State(TerminalStateChanged),
    Exit(TerminalExit),
    Error(TerminalErrorEvent),
    Detached(TerminalDetached),
    Shell(TerminalShellEvent),
}

#[derive(Default)]
struct Recorder {
    events: Mutex<Vec<Event>>,
    changed: Condvar,
    /// Where to acknowledge output, once known.
    acks: Mutex<Option<(Terminals, SubscriptionId)>>,
}

impl Recorder {
    fn push(&self, event: Event) {
        self.events.lock().unwrap().push(event);
        self.changed.notify_all();
    }

    fn snapshot(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    /// Everything the shell has written so far, as text (for matching only).
    fn text(&self) -> String {
        let bytes: Vec<u8> = self
            .snapshot()
            .into_iter()
            .filter_map(|event| match event {
                Event::Output(chunk) => Some(chunk.bytes),
                _ => None,
            })
            .flatten()
            .collect();
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn ended(&self) -> bool {
        self.snapshot()
            .iter()
            .any(|event| matches!(event, Event::Exit(_) | Event::Error(_) | Event::Detached(_)))
    }

    /// Waits until `done` holds or `timeout` passes; answers whether it held.
    fn wait(&self, timeout: Duration, done: impl Fn(&Recorder) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if done(self) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let events = self.events.lock().unwrap();
            let _ = self
                .changed
                .wait_timeout(events, (deadline - now).min(Duration::from_millis(100)))
                .unwrap();
        }
    }
}

/// A subscriber's channel, as the tests see it: every message parsed back from the wire, and
/// each output chunk acknowledged as soon as it arrives, the way xterm's write callback does.
impl Sink for Recorder {
    fn send(&self, message: &str) -> bool {
        let message: TerminalMessage =
            serde_json::from_str(message).expect("every message is in the contract's shape");
        if let TerminalMessage::Output(chunk) = &message {
            if let Some((terminals, subscription)) = &*self.acks.lock().unwrap() {
                let _ = ack(
                    terminals,
                    TerminalAckRequest {
                        subscription_id: subscription.clone(),
                        session_id: chunk.session_id.clone(),
                        generation: chunk.generation,
                        seq: chunk.seq,
                    },
                );
            }
        }
        self.push(match message {
            TerminalMessage::Output(chunk) => Event::Output(chunk),
            TerminalMessage::State(event) => Event::State(event),
            TerminalMessage::Exit(event) => Event::Exit(event),
            TerminalMessage::Error(event) => Event::Error(event),
            TerminalMessage::Detached(event) => Event::Detached(event),
            TerminalMessage::Shell(event) => Event::Shell(event),
        });
        true
    }
}

// --- Helpers ---------------------------------------------------------------------------------

fn id(text: &str) -> TerminalId {
    TerminalId::new(text).unwrap()
}

fn generation(value: u64) -> Generation {
    Generation::new(value).unwrap()
}

fn request(session: &str, launch: u64) -> TerminalOpenRequest {
    TerminalOpenRequest {
        session_id: id(session),
        workspace_id: WORKSPACE.into(),
        generation: generation(launch),
        profile: None,
        cwd: None,
        dimensions: TerminalDimensions::new(120, 30).unwrap(),
        // TERM-6.2 off, which is the default: a shell's own exit leaves what it started running.
        // The one test that wants the strict behaviour sets it on its own request.
        kill_process_tree_on_close: false,
    }
}

fn launch() -> Launch {
    Launch {
        root: env::temp_dir(),
        workspace_id: WORKSPACE.into(),
        shells: available_shells(),
    }
}

/// A subscription id for one launch of `session`.
fn subscription(session: &str, launch: u64) -> SubscriptionId {
    SubscriptionId::new(format!("{session}-{launch}-view")).unwrap()
}

/// A recorder subscribed as `session`'s launch `launch` opener, acknowledging what it is sent.
fn subscriber(
    terminals: &Terminals,
    session: &str,
    launch: u64,
) -> (SubscriptionId, Arc<Recorder>) {
    let id = subscription(session, launch);
    let recorder = Arc::new(Recorder::default());
    *recorder.acks.lock().unwrap() = Some((terminals.clone(), id.clone()));
    (id, recorder)
}

/// Opens `session`'s launch `launch` with a recording, acknowledging subscriber.
/// Opens `session`'s launch `launch` the way the TerminalService does -- with a lifecycle
/// subscriber -- and attaches a recording, acknowledging view, which is replayed whatever the
/// shell wrote before it attached. Answers the view.
fn open_recorded(
    terminals: &Terminals,
    session: &str,
    launch: u64,
) -> Result<Arc<Recorder>, TerminalError> {
    open_recorded_with(terminals, request(session, launch), self::launch())
}

/// `open_recorded` for a request and launch of the test's own (a profile, a folder).
fn open_recorded_with(
    terminals: &Terminals,
    request: TerminalOpenRequest,
    launch: Launch,
) -> Result<Arc<Recorder>, TerminalError> {
    let owned = request.session_id.as_str().to_string();
    let (session, launch_no) = (owned.as_str(), request.generation.get());
    // A new generation counts its input from zero, so the caller's idea of the next piece does
    // too (TERM-4.1). Cleared here rather than left to each test: `TYPED` is one map for the
    // whole process while a `Terminals` is one per test, so without this an earlier test that
    // typed into the same name and launch leaves a count behind for a later one.
    TYPED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&(owned.clone(), launch_no));
    let service = Arc::new(Recorder::default());
    open(
        terminals,
        request,
        launch,
        (
            SubscriptionId::new(format!("{session}-{launch_no}-service")).unwrap(),
            service,
        ),
    )?;
    let (id, recorder) = subscriber(terminals, session, launch_no);
    subscribe(
        terminals,
        TerminalSubscribeRequest {
            subscription_id: id,
            session_id: self::id(session),
            generation: generation(launch_no),
        },
        recorder.clone(),
    )?;
    Ok(recorder)
}

/// What the caller believes the next input sequence is, per session and generation (TERM-4.1).
///
/// A count of its own rather than a read of the session's: a test that asked the session what it
/// expected and then sent exactly that would agree with any counting bug the session had. This
/// is the frontend's side of the contract, kept independently, so a session that advanced its
/// count twice for one piece -- or advanced it for a piece it refused -- desynchronises here and
/// the next `type_in` fails.
static TYPED: LazyLock<Mutex<HashMap<(String, u64), u64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Sends one piece at the sequence the caller believes is next, advancing only on acceptance.
///
/// Not advancing on a refusal is the contract, not a convenience: the native side does not
/// advance either, so the same piece is what comes next. A helper that advanced regardless would
/// hide a session that counted a refused piece.
fn try_type_in(
    terminals: &Terminals,
    session: &str,
    launch: u64,
    text: &str,
) -> Result<(), TerminalError> {
    let mut typed = TYPED.lock().unwrap_or_else(|e| e.into_inner());
    let next = typed.entry((session.to_owned(), launch)).or_insert(0);
    let sent = write(
        terminals,
        TerminalWriteRequest {
            session_id: id(session),
            generation: generation(launch),
            data: text.into(),
            sequence: *next,
        },
    );
    if sent.is_ok() {
        *next += 1;
    }
    sent
}

fn type_in(terminals: &Terminals, session: &str, launch: u64, text: &str) {
    try_type_in(terminals, session, launch, text).unwrap();
}

/// Opens a real shell and waits until it is ready for input. ConPTY asks for the cursor
/// position (ESC[6n) before it lets cmd.exe draw a prompt; xterm.js answers that in the
/// application, and this answers it the same way. A Unix shell does not ask: it is ready once
/// it has printed something and gone quiet.
fn start(terminals: &Terminals, session: &str, launch_no: u64) -> Arc<Recorder> {
    let recorder = open_recorded(terminals, session, launch_no).unwrap();
    let started = Instant::now();
    let ready = recorder.wait(Duration::from_secs(30), |r| {
        let text = r.text();
        text.contains("\u{1b}[6n")
            || (!text.is_empty() && started.elapsed() > Duration::from_secs(2))
    });
    assert!(ready, "the shell never started; saw {:?}", recorder.text());
    if recorder.text().contains("\u{1b}[6n") {
        type_in(terminals, session, launch_no, "\x1b[1;1R");
    }
    recorder
}

/// The events of one generation are in the contract's order: `Running` first, then output
/// numbered from 0 without gaps, `Exiting` at most once, and exactly one end, last, naming
/// the last chunk.
fn assert_protocol_order(events: &[Event], launch: u64) {
    let mut next_seq = FIRST_SEQUENCE.get();
    let mut ended = false;
    let mut exiting = 0;
    for (index, event) in events.iter().enumerate() {
        assert!(!ended, "an event after the end: {event:?}");
        match event {
            Event::State(state) => {
                assert_eq!(state.generation, generation(launch));
                match state.state {
                    LiveState::Running { pid } => {
                        assert_eq!(index, 0, "Running is the first event");
                        assert!(pid.is_some(), "the shell's pid is reported");
                    }
                    LiveState::Exiting => exiting += 1,
                }
            }
            Event::Output(chunk) => {
                assert!(index > 0, "output before Running");
                assert_eq!(chunk.generation, generation(launch));
                assert_eq!(chunk.seq.get(), next_seq, "output out of order");
                next_seq += 1;
            }
            Event::Detached(detached) => panic!("a subscriber was detached: {detached:?}"),
            Event::Shell(shell) => {
                assert!(index > 0, "shell integration before Running");
                assert_eq!(shell.generation, generation(launch));
            }
            Event::Exit(TerminalExit { last_seq, .. })
            | Event::Error(TerminalErrorEvent { last_seq, .. }) => {
                let expected = next_seq.checked_sub(1);
                assert_eq!(
                    last_seq.map(|s| s.get()),
                    expected,
                    "the end names the last chunk"
                );
                ended = true;
            }
        }
    }
    assert!(exiting <= 1, "Exiting reported {exiting} times");
    assert!(ended, "the generation never ended");
}

fn registered(terminals: &Terminals, session: &str) -> bool {
    terminals.find(&id(session)).is_some()
}

// --- The session runtime, with a real shell --------------------------------------------------

#[test]
fn a_real_shell_runs_a_command_and_every_event_follows_the_protocol() {
    const MARKER: &str = "yavin-terminal-works";
    let terminals = Terminals::default();
    let recorder = start(&terminals, "t-run", 1);

    type_in(&terminals, "t-run", 1, &format!("echo {MARKER}\r"));
    assert!(
        recorder.wait(Duration::from_secs(30), |r| r
            .text()
            .matches(MARKER)
            .count()
            >= 2),
        "the command did not run; saw {:?}",
        recorder.text()
    );

    close(
        &terminals,
        TerminalCloseRequest {
            session_id: id("t-run"),
            generation: generation(1),
        },
    );
    assert!(
        recorder.wait(Duration::from_secs(30), Recorder::ended),
        "never ended"
    );
    assert_protocol_order(&recorder.snapshot(), 1);
    // Reaped: the session is gone once its end is reported.
    assert!(!registered(&terminals, "t-run"));
}

#[test]
fn a_shell_that_exits_by_itself_is_reported_and_reaped() {
    // Typing `exit` must end the generation on every platform. With ConPTY the output pipe
    // stays open until the pseudoconsole is closed, so the end has to come from the process,
    // not from the reader running dry.
    let terminals = Terminals::default();
    let recorder = start(&terminals, "t-exit", 1);
    type_in(&terminals, "t-exit", 1, "exit 3\r");

    assert!(
        recorder.wait(Duration::from_secs(30), Recorder::ended),
        "the shell's own exit was never reported; saw {:?}",
        recorder.text()
    );
    let events = recorder.snapshot();
    assert_protocol_order(&events, 1);
    let Some(Event::Exit(exit)) = events.last() else {
        panic!("ended without an exit: {events:?}");
    };
    assert_eq!(exit.exit_code, Some(3));
    assert!(!registered(&terminals, "t-exit"));
}

/// The shell's process id, as its `Running` event reported it.
fn shell_pid(recorder: &Recorder) -> u32 {
    recorder
        .snapshot()
        .iter()
        .find_map(|event| match event {
            Event::State(TerminalStateChanged {
                state: LiveState::Running { pid },
                ..
            }) => *pid,
            _ => None,
        })
        .expect("Running reports the shell's pid")
}

/// Whether a process with this id exists, asked of the OS.
/// A process by identity: its PID and when it started (Windows FILETIME; 0 where the platform
/// does not say). Windows reuses PIDs at once, and a process keeps naming a parent long gone, so a
/// PID alone can name another process -- under load, a system service (EXT-24: the cause of this
/// file's intermittent "outlived the kill").
#[derive(Clone, Copy, Debug, PartialEq)]
struct Process {
    pid: u32,
    started: u64,
}

/// Every process: PID, parent PID and start time.
fn process_table() -> Vec<(u32, u32, u64)> {
    let table = if cfg!(windows) {
        std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Get-CimInstance Win32_Process | ForEach-Object { \"$($_.ProcessId) $($_.ParentProcessId) $(if ($_.CreationDate) { $_.CreationDate.ToFileTimeUtc() } else { 0 })\" }",
            ])
            .output()
            .expect("the process table can be listed")
            .stdout
    } else {
        std::process::Command::new("ps")
            .args(["-A", "-o", "pid=,ppid="])
            .output()
            .expect("the process table can be listed")
            .stdout
    };
    String::from_utf8_lossy(&table)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let ppid = fields.next()?.parse().ok()?;
            let started = fields.next().and_then(|t| t.parse().ok()).unwrap_or(0);
            Some((pid, ppid, started))
        })
        .collect()
}

/// The process running as `pid` now -- taken while it is known to be the one meant.
fn identify(pid: u32) -> Process {
    let started = process_table()
        .into_iter()
        .find(|&(p, _, _)| p == pid)
        .map_or(0, |(_, _, started)| started);
    Process { pid, started }
}

/// Whether that very process is still running: its PID, started at the same moment.
fn still_running(process: Process) -> bool {
    if cfg!(windows) {
        process_table()
            .into_iter()
            .any(|(pid, _, started)| pid == process.pid && started == process.started)
    } else {
        std::process::Command::new("kill")
            .args(["-0", &process.pid.to_string()])
            .status()
            .is_ok_and(|status| status.success())
    }
}

/// A process the shell started in the background, appending to a file every ~100 ms until a
/// stop file appears. Dropping this creates the stop file, so even a process that escaped its
/// tree -- the failure these tests look for -- ends when its test does.
struct BackgroundWriter {
    file: PathBuf,
    stop: PathBuf,
}

impl BackgroundWriter {
    fn size(&self) -> u64 {
        std::fs::metadata(&self.file).map(|m| m.len()).unwrap_or(0)
    }
}

impl Drop for BackgroundWriter {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.stop, "stop");
        thread::sleep(Duration::from_millis(500));
        let _ = std::fs::remove_file(&self.file);
        let _ = std::fs::remove_file(&self.stop);
    }
}

/// Has the shell start a `BackgroundWriter` and waits until it is running.
///
/// On Windows it gets a console of its own (`start /min`, not `start /b`): a process attached
/// to the terminal's pseudoconsole is ended by closing the pseudoconsole anyway, so only one
/// outside it shows that the process tree -- the Job Object -- is what ends it.
fn start_background_writer(
    terminals: &Terminals,
    session: &str,
    recorder: &Recorder,
    name: &str,
) -> BackgroundWriter {
    let base = env::temp_dir().join(format!("yavin-terminal-{name}-{}", std::process::id()));
    let writer = BackgroundWriter {
        file: base.with_extension("txt"),
        stop: base.with_extension("stop"),
    };
    let _ = std::fs::remove_file(&writer.file);
    let _ = std::fs::remove_file(&writer.stop);
    let (path, stop) = (writer.file.to_string_lossy(), writer.stop.to_string_lossy());
    let command = if cfg!(windows) {
        format!(
            "start \"\" /min cmd /d /c \"for /l %i in (0,0,1) do @((if exist \"{stop}\" exit) & echo x>>\"{path}\" & ping -n 1 -w 100 127.0.0.1 >nul)\"\r"
        )
    } else {
        format!("(while [ ! -e '{stop}' ]; do echo x >> '{path}'; sleep 0.1; done) &\r")
    };
    type_in(terminals, session, 1, &command);
    let deadline = Instant::now() + Duration::from_secs(20);
    while writer.size() < 10 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        writer.size() >= 10,
        "the background process never ran; saw {:?}",
        recorder.text()
    );
    writer
}

/// After a generation's end: the shell's process is gone, and the background process it
/// started has stopped (the file it appends to no longer grows) -- nothing is left orphaned.
///
/// For every ending the *user asked for*. A shell that exited by itself releases what it
/// started instead (TERM-6.1): see `assert_what_it_started_is_still_running`.
fn assert_nothing_left(shell: Process, writer: &BackgroundWriter) {
    thread::sleep(Duration::from_millis(500));
    let after = writer.size();
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(
        writer.size(),
        after,
        "a process the shell started outlived it"
    );
    assert!(
        !still_running(shell),
        "the shell's process {shell:?} is still running"
    );
}

#[test]
fn killing_a_terminal_ends_everything_its_shell_started() {
    let terminals = Terminals::default();
    let recorder = start(&terminals, "t-tree", 1);
    let shell = identify(shell_pid(&recorder));
    let writer = start_background_writer(&terminals, "t-tree", &recorder, "kill");

    kill(
        &terminals,
        TerminalKillRequest {
            session_id: id("t-tree"),
            generation: generation(1),
        },
    )
    .unwrap();
    assert!(
        recorder.wait(Duration::from_secs(30), Recorder::ended),
        "never ended"
    );
    assert_nothing_left(shell, &writer);
    assert_protocol_order(&recorder.snapshot(), 1);
    assert!(!registered(&terminals, "t-tree"));
}

/// After a shell exited by itself: the shell is gone, and what it started is still running.
///
/// The opposite of `assert_nothing_left`, and deliberately so (TERM-6.1). Typing `exit` is not a
/// request to end a `start notepad`, a GUI editor, a `gradle --daemon`, an `adb start-server` or
/// a detached dev server.
fn assert_what_it_started_is_still_running(shell: Process, writer: &BackgroundWriter) {
    assert!(
        !still_running(shell),
        "the shell's process {shell:?} is still running"
    );
    let after = writer.size();
    thread::sleep(Duration::from_millis(1500));
    assert!(
        writer.size() > after,
        "what the shell started was killed with it"
    );
}

/// TERM-6.1: a shell that exits by itself leaves what it started running.
///
/// This test asserted the opposite -- `assert_nothing_left`, the same assertion the kill and
/// close tests make -- which is the finding stated as a guarantee. The reaper called
/// `session.tree.kill()` for every ending alike, so the Job Object that groups the shell's
/// processes took them all down when the user typed `exit`.
#[test]
fn a_shell_that_exits_by_itself_leaves_what_it_started_running() {
    let terminals = Terminals::default();
    let recorder = start(&terminals, "t-leave", 1);
    let shell = identify(shell_pid(&recorder));
    let writer = start_background_writer(&terminals, "t-leave", &recorder, "exit");

    type_in(&terminals, "t-leave", 1, "exit\r");
    assert!(
        recorder.wait(Duration::from_secs(30), Recorder::ended),
        "the shell's own exit was never reported"
    );
    let events = recorder.snapshot();
    assert!(
        matches!(events.last(), Some(Event::Exit(_))),
        "ended without an exit: {events:?}"
    );
    assert_what_it_started_is_still_running(shell, &writer);
    assert_protocol_order(&events, 1);
    assert!(!registered(&terminals, "t-leave"));
}

#[test]
fn a_stale_generation_never_touches_the_current_launch() {
    let terminals = Terminals::default();
    let old = start(&terminals, "t-gen", 2);
    // A restart: generation 3 replaces generation 2, which ends.
    let current = open_recorded(&terminals, "t-gen", 3).unwrap();
    assert!(
        old.wait(Duration::from_secs(30), Recorder::ended),
        "the replaced launch never ended"
    );
    assert_protocol_order(&old.snapshot(), 2);

    // Requests naming generation 2 are refused or do nothing; generation 3 is untouched.
    let stale_write = write(
        &terminals,
        TerminalWriteRequest {
            session_id: id("t-gen"),
            generation: generation(2),
            data: "x".into(),
            sequence: 0,
        },
    );
    assert_eq!(
        stale_write.unwrap_err().code,
        TerminalErrorCause::StaleGeneration
    );
    let stale_resize = resize(
        &terminals,
        TerminalResizeRequest {
            session_id: id("t-gen"),
            generation: generation(2),
            dimensions: TerminalDimensions::new(80, 24).unwrap(),
        },
    );
    assert_eq!(
        stale_resize.unwrap_err().code,
        TerminalErrorCause::StaleGeneration
    );
    close(
        &terminals,
        TerminalCloseRequest {
            session_id: id("t-gen"),
            generation: generation(2),
        },
    );
    kill(
        &terminals,
        TerminalKillRequest {
            session_id: id("t-gen"),
            generation: generation(2),
        },
    )
    .unwrap();
    // An open naming an older (or the same) generation is refused outright.
    for older in [1, 3] {
        let refused = open(
            &terminals,
            request("t-gen", older),
            launch(),
            (subscription("t-gen-refused", older), current.clone()),
        );
        assert_eq!(refused.unwrap_err().code, TerminalErrorCause::ProtocolError);
    }
    thread::sleep(Duration::from_millis(500));
    assert!(registered(&terminals, "t-gen"));
    assert!(!current.ended(), "a stale request ended the current launch");
    resize(
        &terminals,
        TerminalResizeRequest {
            session_id: id("t-gen"),
            generation: generation(3),
            dimensions: TerminalDimensions::new(100, 40).unwrap(),
        },
    )
    .unwrap();

    kill(
        &terminals,
        TerminalKillRequest {
            session_id: id("t-gen"),
            generation: generation(3),
        },
    )
    .unwrap();
    assert!(current.wait(Duration::from_secs(30), Recorder::ended));
}

#[test]
fn a_terminal_killed_before_its_shell_finished_starting_still_ends() {
    // Nothing answers ConPTY's first cursor-position query here, as when a terminal is closed
    // the moment it is created: its console host may never let the output end. The end is
    // reported anyway, after whatever output there was, and the session is reaped.
    let terminals = Terminals::default();
    let recorder = open_recorded(&terminals, "t-early", 1).unwrap();
    kill(
        &terminals,
        TerminalKillRequest {
            session_id: id("t-early"),
            generation: generation(1),
        },
    )
    .unwrap();
    assert!(
        recorder.wait(Duration::from_secs(30), Recorder::ended),
        "never ended"
    );
    let count = recorder.snapshot().len();
    thread::sleep(Duration::from_millis(500));
    assert_eq!(recorder.snapshot().len(), count, "an event after the end");
    assert_protocol_order(&recorder.snapshot(), 1);
    assert!(!registered(&terminals, "t-early"));
}

#[test]
fn a_session_with_no_view_keeps_running_and_replays_to_the_next_view() {
    // Switching workspace detaches a terminal's views; the shell goes on, and a view attaching
    // later is replayed what it wrote meanwhile, then continues live.
    let terminals = Terminals::default();
    let first = start(&terminals, "t-detach", 1);
    unsubscribe(
        &terminals,
        TerminalUnsubscribeRequest {
            subscription_id: subscription("t-detach", 1),
        },
    );
    type_in(&terminals, "t-detach", 1, "echo while-detached\r");
    thread::sleep(Duration::from_millis(500));
    assert!(
        registered(&terminals, "t-detach"),
        "detaching ended the session"
    );
    assert!(!first.text().contains("while-detached\r\n"));

    let again = SubscriptionId::new("t-detach-again").unwrap();
    let view = Arc::new(Recorder::default());
    *view.acks.lock().unwrap() = Some((terminals.clone(), again.clone()));
    subscribe(
        &terminals,
        TerminalSubscribeRequest {
            subscription_id: again,
            session_id: id("t-detach"),
            generation: generation(1),
        },
        view.clone(),
    )
    .unwrap();
    assert!(view.wait(Duration::from_secs(30), |r| r
        .text()
        .matches("while-detached")
        .count()
        >= 2));
    type_in(&terminals, "t-detach", 1, "echo after-attach\r");
    assert!(view.wait(Duration::from_secs(30), |r| r
        .text()
        .matches("after-attach")
        .count()
        >= 2));
    kill(
        &terminals,
        TerminalKillRequest {
            session_id: id("t-detach"),
            generation: generation(1),
        },
    )
    .unwrap();
    assert!(view.wait(Duration::from_secs(30), Recorder::ended));
    assert_protocol_order(&view.snapshot(), 1);
}

#[test]
fn a_view_attaching_after_the_shell_exited_is_shown_its_output_and_end_until_closed() {
    let terminals = Terminals::default();
    let first = start(&terminals, "t-after", 1);
    type_in(&terminals, "t-after", 1, "echo last-words & exit 7\r");
    assert!(first.wait(Duration::from_secs(30), Recorder::ended));
    assert!(!registered(&terminals, "t-after"));

    // Attaching to the ended session does not revive it: it replays, then the end.
    let late = SubscriptionId::new("t-after-late").unwrap();
    let view = Arc::new(Recorder::default());
    subscribe(
        &terminals,
        TerminalSubscribeRequest {
            subscription_id: late,
            session_id: id("t-after"),
            generation: generation(1),
        },
        view.clone(),
    )
    .unwrap();
    assert!(view.text().contains("last-words"));
    let Some(Event::Exit(exit)) = view.snapshot().last().cloned() else {
        panic!("no end was replayed: {:?}", view.snapshot().last());
    };
    assert_eq!(exit.exit_code, Some(7));
    assert!(
        !registered(&terminals, "t-after"),
        "attaching revived the session"
    );

    // Closing it lets go of it: nothing more can attach.
    close(
        &terminals,
        TerminalCloseRequest {
            session_id: id("t-after"),
            generation: generation(1),
        },
    );
    let refused = subscribe(
        &terminals,
        TerminalSubscribeRequest {
            subscription_id: SubscriptionId::new("t-after-gone").unwrap(),
            session_id: id("t-after"),
            generation: generation(1),
        },
        Arc::new(Recorder::default()),
    );
    assert_eq!(
        refused.unwrap_err().code,
        TerminalErrorCause::InvalidSession
    );
}

#[test]
fn close_all_ends_every_session() {
    let terminals = Terminals::default();
    let one = start(&terminals, "t-all-1", 1);
    let two = start(&terminals, "t-all-2", 1);
    close_all(&terminals);
    assert!(one.wait(Duration::from_secs(30), Recorder::ended));
    assert!(two.wait(Duration::from_secs(30), Recorder::ended));
    assert!(terminals.registry().sessions.is_empty());
}

// --- The session runtime, without a shell ----------------------------------------------------

/// Stands in for a process that cannot be killed or waited on: these tests never start one.
#[derive(Debug, Clone)]
struct NoProcess;

impl ChildKiller for NoProcess {
    fn kill(&mut self) -> std::io::Result<()> {
        Ok(())
    }
    fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
        Box::new(self.clone())
    }
}

/// A `Running` session whose input nobody reads.
fn stalled_session(terminals: &Terminals, session: &str) -> Receiver<Vec<u8>> {
    // Its own generation, so its own count -- see `open_recorded_with`.
    TYPED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&(session.to_owned(), 1));
    let (input, queued) = sync_channel(INPUT_QUEUE);
    let stream = OutputStream::start(
        id(session),
        generation(1),
        LIMITS.clone(),
        (
            subscription(session, 1),
            Arc::new(Recorder::default()),
            Delivery::Output,
        ),
    );
    let session = Arc::new(Session {
        id: id(session),
        generation: generation(1),
        next_sequence: Mutex::new(0),
        metadata: TerminalSessionMetadata {
            session_id: id(session),
            workspace_id: WORKSPACE.into(),
            profile: None,
            cwd: None,
        },
        started_at: 0,
        pid: None,
        input,
        master: Mutex::new(None),
        killer: Mutex::new(Box::new(NoProcess)),
        tree: ProcessTree::contain(None),
        state: Mutex::new(TerminalState::Running),
        dimensions: Mutex::new(TerminalDimensions::new(80, 24).unwrap()),
        stream,
        kill_process_tree_on_close: false,
        ending: Mutex::new(Ending::Natural),
    });
    terminals
        .registry()
        .sessions
        .insert(session.id.clone(), session);
    queued
}

#[test]
fn input_to_a_shell_that_stops_reading_is_refused_instead_of_blocking() {
    let terminals = Terminals::default();
    let _queued = stalled_session(&terminals, "t-stall");
    let started = Instant::now();
    for _ in 0..INPUT_QUEUE {
        type_in(&terminals, "t-stall", 1, "x");
    }
    let full = write(
        &terminals,
        TerminalWriteRequest {
            session_id: id("t-stall"),
            generation: generation(1),
            data: "x".into(),
            sequence: INPUT_QUEUE as u64,
        },
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "a write waited on the shell"
    );
    let error = full.unwrap_err();
    // TERM-4.1: a full queue says so. This assertion read `WriteFailed` until the cause existed,
    // which is exactly the ambiguity the finding was about -- "wait and send this again" and
    // "the shell has stopped taking input" arrived as the same answer, so the caller could only
    // guess, and guessing wrong either drops a piece or retries into a dead shell.
    assert_eq!(error.code, TerminalErrorCause::WriteQueueFull);
    // Another terminal is not held up by the stalled one.
    let _other = stalled_session(&terminals, "t-other");
    type_in(&terminals, "t-other", 1, "y");
}

/// TERM-4.1: a refused piece is the one that comes next, and the queue takes it once there is
/// room. This is the whole point of a distinct retry answer -- a caller that waits and sends the
/// same piece again gets it delivered, in its place, with nothing after it jumping ahead.
#[test]
fn a_piece_a_full_queue_refused_is_accepted_once_the_queue_drains() {
    let terminals = Terminals::default();
    let queued = stalled_session(&terminals, "t-retry");
    for n in 0..INPUT_QUEUE {
        type_in(&terminals, "t-retry", 1, &format!("{n},"));
    }
    let refused = write(
        &terminals,
        TerminalWriteRequest {
            session_id: id("t-retry"),
            generation: generation(1),
            data: "last,".into(),
            sequence: INPUT_QUEUE as u64,
        },
    );
    assert_eq!(
        refused.unwrap_err().code,
        TerminalErrorCause::WriteQueueFull
    );

    // The reader takes one piece, so there is room for exactly one more.
    let first = queued.recv().expect("the queue had a piece in it");
    assert_eq!(first, b"0,".to_vec());

    // The same sequence, because a refused piece did not advance the count. If `write` had
    // advanced it on the refusal, this would come back a protocol error instead.
    write(
        &terminals,
        TerminalWriteRequest {
            session_id: id("t-retry"),
            generation: generation(1),
            data: "last,".into(),
            sequence: INPUT_QUEUE as u64,
        },
    )
    .expect("the retry was refused after the queue drained");

    // Everything in order, nothing missing, nothing twice.
    let mut got = String::from("0,");
    for _ in 1..=INPUT_QUEUE {
        got.push_str(&String::from_utf8(queued.recv().unwrap()).unwrap());
    }
    let expected: String = (0..INPUT_QUEUE)
        .map(|n| format!("{n},"))
        .chain(std::iter::once("last,".to_owned()))
        .collect();
    assert_eq!(got, expected);
}

/// TERM-4.1: a piece out of order is refused, nothing is queued, and the sequence is per
/// generation -- so a restart is not blocked by a count the shell before it left behind.
#[test]
fn an_input_piece_out_of_order_is_refused_and_a_new_generation_counts_again() {
    let terminals = Terminals::default();
    let queued = stalled_session(&terminals, "t-order");

    // Piece 1 before piece 0: refused, and the writer never saw it.
    let ahead = write(
        &terminals,
        TerminalWriteRequest {
            session_id: id("t-order"),
            generation: generation(1),
            data: "ahead".into(),
            sequence: 1,
        },
    );
    assert_eq!(ahead.unwrap_err().code, TerminalErrorCause::ProtocolError);
    assert!(
        queued.try_recv().is_err(),
        "a piece out of order reached the writer"
    );

    // Piece 0 is still what it wants, and piece 0 twice is refused the second time: the shell
    // is not handed the same keystroke again because an invoke was retried.
    type_in(&terminals, "t-order", 1, "a");
    let again = write(
        &terminals,
        TerminalWriteRequest {
            session_id: id("t-order"),
            generation: generation(1),
            data: "a".into(),
            sequence: 0,
        },
    );
    assert_eq!(again.unwrap_err().code, TerminalErrorCause::ProtocolError);
    assert_eq!(queued.recv().unwrap(), b"a".to_vec());
    assert!(queued.try_recv().is_err());

    // A second generation of the same id: its own session, so its own count. The first
    // generation accepted one piece; this one still wants piece 0.
    let queued_again = stalled_session(&terminals, "t-order");
    write(
        &terminals,
        TerminalWriteRequest {
            session_id: id("t-order"),
            generation: generation(1),
            data: "fresh".into(),
            sequence: 0,
        },
    )
    .expect("a new generation counts its input from zero");
    assert_eq!(queued_again.recv().unwrap(), b"fresh".to_vec());
}

#[test]
fn oversized_input_is_refused_before_it_is_queued() {
    let terminals = Terminals::default();
    let queued = stalled_session(&terminals, "t-big");
    let big = write(
        &terminals,
        TerminalWriteRequest {
            session_id: id("t-big"),
            generation: generation(1),
            data: "x".repeat(ide_terminal_protocol::MAX_WRITE_BYTES + 1),
            // The size is checked before the sequence, so this is the next one: the test would
            // otherwise pass for the wrong reason.
            sequence: 0,
        },
    );
    assert_eq!(big.unwrap_err().code, TerminalErrorCause::ProtocolError);
    assert!(queued.try_recv().is_err());
}

#[test]
fn requests_for_a_session_that_does_not_exist_are_typed() {
    let terminals = Terminals::default();
    let missing = write(
        &terminals,
        TerminalWriteRequest {
            session_id: id("nobody"),
            generation: generation(1),
            data: "x".into(),
            sequence: 0,
        },
    );
    assert_eq!(
        missing.unwrap_err().code,
        TerminalErrorCause::InvalidSession
    );
    // Closing or killing nothing is not an error.
    close(
        &terminals,
        TerminalCloseRequest {
            session_id: id("nobody"),
            generation: generation(1),
        },
    );
    kill(
        &terminals,
        TerminalKillRequest {
            session_id: id("nobody"),
            generation: generation(1),
        },
    )
    .unwrap();
}

#[test]
fn a_launch_that_cannot_start_says_why_and_reports_no_events() {
    let terminals = Terminals::default();
    let recorder = Arc::new(Recorder::default());
    let refused = |request: TerminalOpenRequest, launch: Launch| {
        open(
            &terminals,
            request,
            launch,
            (subscription("t-bad", 1), recorder.clone()),
        )
        .unwrap_err()
    };

    let mut elsewhere = request("t-bad", 1);
    elsewhere.workspace_id = "file://c:/another".into();
    assert_eq!(
        refused(elsewhere, launch()).code,
        TerminalErrorCause::InvalidWorkspace
    );

    let mut unknown = request("t-bad", 2);
    unknown.profile = Some(TerminalProfile {
        id: "calc".into(),
        name: "Calculator".into(),
        executable: "C:/Windows/System32/calc.exe".into(),
        args: vec![],
        cwd: None,
        env: vec![],
        login: false,
    });
    assert_eq!(
        refused(unknown, launch()).code,
        TerminalErrorCause::ShellUnavailable
    );

    let mut nowhere = request("t-bad", 3);
    nowhere.cwd = Some("/definitely/not/here/at/all".into());
    assert_eq!(
        refused(nowhere, launch()).code,
        TerminalErrorCause::InvalidCwd
    );

    let mut bad_profile = request("t-bad", 4);
    bad_profile.profile = Some(TerminalProfile {
        id: "p".into(),
        name: "P".into(),
        executable: available_shells()[0].path.clone(),
        args: vec!["a\nb".into()],
        cwd: None,
        env: vec![],
        login: false,
    });
    assert_eq!(
        refused(bad_profile, launch()).code,
        TerminalErrorCause::ProtocolError
    );

    let no_shells = Launch {
        shells: vec![],
        ..launch()
    };
    let error = refused(request("t-bad", 5), no_shells);
    assert_eq!(error.code, TerminalErrorCause::ShellUnavailable);
    // As a command reports it: `"Cause: message"`, never raw OS text.
    let wire = String::from(error);
    assert!(wire.starts_with("ShellUnavailable: "), "{wire}");
    assert!(!wire.contains("os error"), "{wire}");

    assert!(
        recorder.snapshot().is_empty(),
        "a failed open reported events"
    );
    assert!(terminals.registry().sessions.is_empty());
}

// --- Shells and folders ----------------------------------------------------------------------

#[test]
fn only_a_detected_shell_can_be_started() {
    let shells = offered();
    // No request at all takes the first detected shell.
    assert_eq!(resolve_shell(None, &shells).unwrap().path, shells[0].path);
    assert_eq!(
        resolve_shell(Some(""), &shells).unwrap().path,
        shells[0].path
    );
    // A detected shell is accepted whatever its casing on disk.
    assert_eq!(
        resolve_shell(Some("c:/windows/system32/CMD.EXE"), &shells)
            .unwrap()
            .path,
        shells[0].path
    );
    assert_eq!(
        resolve_shell(Some(r"C:\Windows\System32\cmd.exe"), &shells)
            .unwrap()
            .path,
        shells[0].path
    );
    // Anything else is refused, including a real program that was never offered.
    for refused in [
        "C:/Windows/System32/calc.exe",
        "/bin/sh",
        "--upload-pack=touch",
    ] {
        assert_eq!(
            resolve_shell(Some(refused), &shells).unwrap_err().code,
            TerminalErrorCause::ShellUnavailable,
            "{refused} must be refused"
        );
    }
    assert!(resolve_shell(None, &[]).is_err());
}

#[test]
fn detection_finds_a_usable_shell_and_never_repeats_one() {
    let shells = available_shells();
    assert!(!shells.is_empty(), "this machine must offer a shell");
    for shell in &shells {
        assert!(
            Path::new(&shell.path).is_file(),
            "{} does not exist",
            shell.path
        );
        assert!(!shell.name.is_empty());
    }
    let mut paths: Vec<String> = shells.iter().map(|s| s.path.to_lowercase()).collect();
    paths.sort();
    let count = paths.len();
    paths.dedup();
    assert_eq!(paths.len(), count, "a shell was offered twice");
}

#[test]
fn a_terminal_starts_in_a_real_folder_or_says_why_not() {
    let dir = std::env::temp_dir().join(format!("yavin-cwd-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = Scratch::new(dir);
    let fallback = std::env::current_dir().unwrap();

    // No request: the caller's fallback is used untouched.
    assert_eq!(resolve_cwd(None, fallback.clone()).unwrap(), fallback);
    assert_eq!(resolve_cwd(Some(""), fallback.clone()).unwrap(), fallback);

    // A real folder is accepted as given, not canonicalised. (What happens to a folder
    // that arrives in extended-length form is `a_shell_starts_in_the_workspace_root_...`.)
    let resolved = resolve_cwd(Some(&dir.to_string_lossy()), fallback.clone()).unwrap();
    assert_eq!(resolved, dir.to_path_buf());

    // A file, and a folder that is not there, each fail by name rather than deep inside
    // the spawn with a message that identifies nothing.
    let file = dir.join("a.txt");
    std::fs::write(&file, "x").unwrap();
    let as_file = resolve_cwd(Some(&file.to_string_lossy()), fallback.clone()).unwrap_err();
    assert_eq!(as_file.code, TerminalErrorCause::InvalidCwd);
    assert!(as_file.message.contains("not a folder"));
    assert!(resolve_cwd(Some("/definitely/not/here/at/all"), fallback.clone()).is_err());
    assert!(resolve_cwd(Some("ok\u{0}evil"), fallback).is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(windows)]
#[test]
fn a_shell_starts_in_the_workspace_root_rather_than_its_extended_length_form() {
    let dir = std::env::temp_dir().join(format!("yavin-cwd-root-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = Scratch::new(dir);
    // The workspace root, as `terminal_open` falls back to it: canonical, and so in the
    // extended-length form.
    let root = dir.canonicalize().unwrap();
    assert!(
        root.to_string_lossy().starts_with(r"\\?\"),
        "{}",
        root.display()
    );

    let cwd = resolve_cwd(None, root.clone()).unwrap();
    assert!(
        !cwd.to_string_lossy().starts_with(r"\\?\"),
        "{}",
        cwd.display()
    );
    assert!(cwd.is_dir());
    assert_eq!(cwd.canonicalize().unwrap(), root, "still the same folder");
    // A requested folder in that form is handled the same way.
    let requested = resolve_cwd(Some(&root.to_string_lossy()), PathBuf::new()).unwrap();
    assert_eq!(requested, cwd);

    // And a shell started the way `terminal_open` starts one really is in that folder.
    let printed = cmd_cd_in_pty(&cwd).to_lowercase();
    let expected = cwd.to_string_lossy().to_lowercase();
    assert!(
        printed.contains(&expected) && !printed.contains("unc paths are not supported"),
        "cmd.exe did not start in {expected}:\n{printed}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// What `cmd /c cd` prints when started in `cwd` through the same PTY and `CommandBuilder`
/// the terminal uses -- which, unlike `std::process::Command`, passes the directory to the
/// OS exactly as given.
#[cfg(windows)]
fn cmd_cd_in_pty(cwd: &Path) -> String {
    use std::sync::mpsc::{channel, RecvTimeoutError};

    let pair = native_pty_system()
        .openpty(pty_size(TerminalDimensions::new(200, 24).unwrap()))
        .unwrap();
    let mut command = CommandBuilder::new("cmd.exe");
    command.args(["/d", "/c", "cd"]);
    command.cwd(cwd);
    let mut child = pair.slave.spawn_command(command).unwrap();
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().unwrap();
    let mut writer = pair.master.take_writer().unwrap();
    let (sender, chunks) = channel();
    thread::spawn(move || {
        let mut buffer = [0u8; 8192];
        while let Ok(count) = reader.read(&mut buffer) {
            if count == 0
                || sender
                    .send(String::from_utf8_lossy(&buffer[..count]).into_owned())
                    .is_err()
            {
                break;
            }
        }
    });

    let mut seen = String::new();
    let mut answered = false;
    let mut exited_at = None;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        match chunks.recv_timeout(Duration::from_millis(100)) {
            Ok(text) => seen.push_str(&text),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        // ConPTY asks for the cursor position before it lets output through.
        if !answered && seen.contains("\u{1b}[6n") {
            writer.write_all(b"\x1b[1;1R").unwrap();
            writer.flush().unwrap();
            answered = true;
        }
        if exited_at.is_none() && matches!(child.try_wait(), Ok(Some(_))) {
            exited_at = Some(Instant::now());
        }
        // Output can trail the exit slightly; give it a moment, then stop.
        if exited_at.is_some_and(|at: Instant| at.elapsed() > Duration::from_millis(750)) {
            break;
        }
    }
    let _ = child.kill();
    seen
}

// --- TERMINAL-02: the output pipeline, with a real shell -------------------------------------

#[test]
fn a_real_shell_streaming_megabytes_stays_ordered_bounded_and_responsive() {
    // A file typed out by the shell: megabytes of output through the PTY, the pipeline and an
    // acknowledging subscriber. (ConPTY re-renders what the shell prints, so the bytes are not
    // the file's own; what is checked is the stream: numbering, bounds, and the end marker.)
    // Typed one way, printed another: only the shell's own output can contain the printed form,
    // never the echo of the command (which ConPTY may repaint).
    let (typed, printed) = if cfg!(windows) {
        ("yavin-%OS%-done", "yavin-Windows_NT-done")
    } else {
        ("yavin-$((6*7))-done", "yavin-42-done")
    };
    let terminals = Terminals::default();
    let recorder = start(&terminals, "t-big", 1);
    let file = env::temp_dir().join(format!("yavin-terminal-big-{}.txt", std::process::id()));
    let file = Scratch::new(file);
    let line = "0123456789abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ\r\n";
    std::fs::write(&file, line.repeat(4 * 1024 * 1024 / line.len())).unwrap();
    let command = if cfg!(windows) {
        format!("type \"{}\" & echo {typed}\r", file.display())
    } else {
        format!("cat '{}'; echo {typed}\r", file.display())
    };
    type_in(&terminals, "t-big", 1, &command);

    // Typing while the output streams is answered at once: the pipeline never holds the
    // commands up.
    let mut slowest = Duration::ZERO;
    let deadline = Instant::now() + Duration::from_secs(120);
    let finished = |r: &Recorder| r.text().contains(printed);
    while !finished(&recorder) && Instant::now() < deadline {
        let asked = Instant::now();
        let _ = stats(&terminals, &id("t-big"));
        resize(
            &terminals,
            TerminalResizeRequest {
                session_id: id("t-big"),
                generation: generation(1),
                dimensions: TerminalDimensions::new(120, 30).unwrap(),
            },
        )
        .unwrap();
        slowest = slowest.max(asked.elapsed());
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        finished(&recorder),
        "the output never finished; {} bytes so far",
        recorder.text().len()
    );
    assert!(
        slowest < Duration::from_millis(250),
        "a command waited {slowest:?}"
    );
    let stats = stats(&terminals, &id("t-big")).unwrap();
    assert!(
        stats.peak_queued_bytes <= LIMITS.ingress_high + READ_BUFFER,
        "peak {} past the bound",
        stats.peak_queued_bytes
    );
    let chunks: Vec<TerminalOutputChunk> = recorder
        .snapshot()
        .into_iter()
        .filter_map(|e| match e {
            Event::Output(chunk) => Some(chunk),
            _ => None,
        })
        .collect();
    assert!(chunks
        .iter()
        .all(|c| c.bytes.len() <= LIMITS.max_chunk_bytes));
    eprintln!(
        "real shell: {} KiB in {} chunks, peak queued {} KiB, slowest command {slowest:?}",
        chunks.iter().map(|c| c.bytes.len()).sum::<usize>() / 1024,
        chunks.len(),
        stats.peak_queued_bytes / 1024
    );

    kill(
        &terminals,
        TerminalKillRequest {
            session_id: id("t-big"),
            generation: generation(1),
        },
    )
    .unwrap();
    assert!(recorder.wait(Duration::from_secs(30), Recorder::ended));
    assert_protocol_order(&recorder.snapshot(), 1);
    let _ = std::fs::remove_file(&file);
}

#[test]
fn a_second_subscriber_gets_its_own_stream_and_leaving_it_ends_nothing() {
    let terminals = Terminals::default();
    let first = start(&terminals, "t-two", 1);
    let second_id = SubscriptionId::new("t-two-second").unwrap();
    let second = Arc::new(Recorder::default());
    *second.acks.lock().unwrap() = Some((terminals.clone(), second_id.clone()));
    subscribe(
        &terminals,
        TerminalSubscribeRequest {
            subscription_id: second_id.clone(),
            session_id: id("t-two"),
            generation: generation(1),
        },
        second.clone(),
    )
    .unwrap();
    // The same id twice, or a stale generation, is refused.
    let again = subscribe(
        &terminals,
        TerminalSubscribeRequest {
            subscription_id: second_id.clone(),
            session_id: id("t-two"),
            generation: generation(1),
        },
        second.clone(),
    );
    assert_eq!(again.unwrap_err().code, TerminalErrorCause::ProtocolError);
    let stale = subscribe(
        &terminals,
        TerminalSubscribeRequest {
            subscription_id: SubscriptionId::new("t-two-stale").unwrap(),
            session_id: id("t-two"),
            generation: generation(9),
        },
        second.clone(),
    );
    assert_eq!(stale.unwrap_err().code, TerminalErrorCause::StaleGeneration);

    type_in(&terminals, "t-two", 1, "echo both-see-this\r");
    for recorder in [&first, &second] {
        assert!(recorder.wait(Duration::from_secs(30), |r| r
            .text()
            .matches("both-see-this")
            .count()
            >= 2));
    }
    // The second numbers its own stream from where it joined: no gaps from then on.
    let seqs: Vec<u64> = second
        .snapshot()
        .into_iter()
        .filter_map(|e| match e {
            Event::Output(c) => Some(c.seq.get()),
            _ => None,
        })
        .collect();
    assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1), "{seqs:?}");

    // Leaving ends that subscription only.
    unsubscribe(
        &terminals,
        TerminalUnsubscribeRequest {
            subscription_id: second_id.clone(),
        },
    );
    type_in(&terminals, "t-two", 1, "echo only-first\r");
    assert!(first.wait(Duration::from_secs(30), |r| r
        .text()
        .matches("only-first")
        .count()
        >= 2));
    assert!(!second.text().contains("only-first"));
    assert!(registered(&terminals, "t-two"));

    kill(
        &terminals,
        TerminalKillRequest {
            session_id: id("t-two"),
            generation: generation(1),
        },
    )
    .unwrap();
    assert!(first.wait(Duration::from_secs(30), Recorder::ended));
    // A late acknowledgement, after the end, is harmless; one for no subscription is not.
    let last = first
        .snapshot()
        .into_iter()
        .rev()
        .filter_map(|e| match e {
            Event::Output(c) => Some(c.seq),
            _ => None,
        })
        .next()
        .unwrap();
    ack(
        &terminals,
        TerminalAckRequest {
            subscription_id: subscription("t-two", 1),
            session_id: id("t-two"),
            generation: generation(1),
            seq: last,
        },
    )
    .unwrap();
    let unknown = ack(
        &terminals,
        TerminalAckRequest {
            subscription_id: SubscriptionId::new("never-subscribed").unwrap(),
            session_id: id("t-two"),
            generation: generation(1),
            seq: last,
        },
    );
    assert_eq!(
        unknown.unwrap_err().code,
        TerminalErrorCause::InvalidSession
    );
}

// --- TERMINAL-05: discovery, profiles and login shells -----------------------------------------

/// Answers ConPTY's first cursor-position query as soon as it is asked (as xterm.js does), or
/// returns once the shell has written its result or ended: a shell that never asks is not
/// waited on.
fn answer_cursor_query(terminals: &Terminals, recorder: &Recorder, session: &str) {
    let asked = recorder.wait(Duration::from_secs(15), |r| {
        r.text().contains("\u{1b}[6n") || r.text().contains("yavin-") || r.ended()
    });
    if asked && recorder.text().contains("\u{1b}[6n") {
        // Through the counter, so a `type_in` after this one is still in sequence.
        let _ = try_type_in(terminals, session, 1, "\x1b[1;1R");
    }
}

#[test]
fn discovery_reports_every_candidate_with_its_availability_and_one_default() {
    let shells = discover_shells();
    assert!(!shells.is_empty());
    let defaults: Vec<_> = shells.iter().filter(|s| s.is_default).collect();
    assert_eq!(defaults.len(), 1, "exactly one default among {shells:?}");
    assert!(defaults[0].available);
    for shell in &shells {
        assert_eq!(
            shell.platform,
            if cfg!(windows) { "windows" } else { "unix" }
        );
        if shell.available {
            assert!(
                Path::new(&shell.path).is_file(),
                "{} is not there",
                shell.path
            );
            assert!(shell.reason.is_none());
        } else {
            assert!(
                shell.reason.is_some(),
                "{} unavailable without a reason",
                shell.name
            );
        }
    }
    // The allowlist is exactly the available ones.
    assert_eq!(
        available_shells().len(),
        shells.iter().filter(|s| s.available).count()
    );
    eprintln!(
        "discovered: {:?}",
        shells
            .iter()
            .map(|s| format!(
                "{} ({:?}) {}",
                s.name,
                s.kind,
                if s.available { "yes" } else { "no" }
            ))
            .collect::<Vec<_>>()
    );
}

#[test]
fn shell_kinds_and_login_flags_are_the_shells_own() {
    assert_eq!(ShellKind::of("C:/Windows/System32/cmd.exe"), ShellKind::Cmd);
    assert_eq!(
        ShellKind::of(r"C:\Program Files\PowerShell\7\pwsh.exe"),
        ShellKind::Pwsh
    );
    assert_eq!(ShellKind::of("/bin/bash"), ShellKind::Bash);
    assert_eq!(ShellKind::of("/usr/bin/fish"), ShellKind::Fish);
    assert_eq!(ShellKind::of("/bin/dash"), ShellKind::Sh);
    assert_eq!(ShellKind::Bash.login_flag(), Some("-l"));
    assert_eq!(ShellKind::Zsh.login_flag(), Some("-l"));
    assert_eq!(ShellKind::Cmd.login_flag(), None);
    assert_eq!(ShellKind::PowerShell.login_flag(), None);
    assert_eq!(ShellKind::Pwsh.login_flag(), None);
}

fn profile(executable: &str, args: &[&str], login: bool) -> TerminalProfile {
    TerminalProfile {
        id: "p".into(),
        name: "P".into(),
        executable: executable.into(),
        args: args.iter().map(|a| a.to_string()).collect(),
        cwd: None,
        env: vec![],
        login,
    }
}

#[test]
fn launch_arguments_keep_their_boundaries_and_put_the_login_flag_first() {
    let bash = shell("Bash", "/bin/bash", false);
    let spaced = ["--rcfile", "a file with spaces & a quote\"", "-i"];
    assert_eq!(
        launch_args(&bash, Some(&profile("/bin/bash", &spaced, false))).unwrap(),
        spaced
    );
    assert_eq!(
        launch_args(&bash, Some(&profile("/bin/bash", &["-i"], true))).unwrap(),
        ["-l", "-i"]
    );
    let cmd = shell("Command Prompt", "C:/Windows/System32/cmd.exe", true);
    let refused = launch_args(&cmd, Some(&profile("cmd.exe", &[], true))).unwrap_err();
    assert_eq!(refused.code, TerminalErrorCause::ProtocolError);
    assert!(
        refused.message.contains("no login mode"),
        "{}",
        refused.message
    );
    assert!(launch_args(&cmd, None).unwrap().is_empty());
}

#[cfg(windows)]
#[test]
fn a_profile_starts_its_shell_with_its_arguments_environment_and_relative_folder() {
    let root = env::temp_dir().join(format!("yavin-profile-root-{}", std::process::id()));
    let root = Scratch::new(root);
    let sub = root.join("sub dir");
    std::fs::create_dir_all(&sub).unwrap();
    let cmd = available_shells()
        .into_iter()
        .find(|s| s.kind == ShellKind::Cmd)
        .expect("cmd.exe");
    let terminals = Terminals::default();
    let mut request = request("t-profile", 1);
    request.profile = Some(TerminalProfile {
        id: "builds".into(),
        name: "Builds".into(),
        executable: cmd.path.clone(),
        // Each its own argument: no command line is ever assembled from them.
        args: vec![
            "/d".into(),
            "/k".into(),
            "echo yavin-%YAVIN_T05%& cd".into(),
        ],
        cwd: Some("sub dir".into()),
        env: vec![("YAVIN_T05".into(), "profile-env".into())],
        login: false,
    });
    let launch = Launch {
        root: root.to_path_buf(),
        ..launch()
    };
    let recorder = open_recorded_with(&terminals, request, launch).unwrap();
    answer_cursor_query(&terminals, &recorder, "t-profile");
    let done = recorder.wait(Duration::from_secs(30), |r| {
        let text = r.text();
        text.contains("yavin-profile-env") && text.to_lowercase().contains("sub dir")
    });
    assert!(done, "saw {:?}", recorder.text());
    kill(
        &terminals,
        TerminalKillRequest {
            session_id: id("t-profile"),
            generation: generation(1),
        },
    )
    .unwrap();
    assert!(recorder.wait(Duration::from_secs(30), Recorder::ended));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_login_profile_starts_its_shell_as_a_login_shell() {
    // Git Bash on Windows, or bash on Unix; skipped (and said so) where there is none.
    let Some(bash) = available_shells()
        .into_iter()
        .find(|s| s.kind == ShellKind::Bash)
    else {
        eprintln!("SKIPPED: no bash on this machine");
        return;
    };
    let script = "shopt -q login_shell && echo yavin-login-yes || echo yavin-login-no";
    let run = |session: &str, login: bool| {
        let terminals = Terminals::default();
        let mut request = request(session, 1);
        request.profile = Some(profile(&bash.path, &["-c", script], login));
        let recorder = open_recorded_with(&terminals, request, launch()).unwrap();
        let seen = |r: &Recorder| {
            r.text().contains("yavin-login-yes") || r.text().contains("yavin-login-no")
        };
        answer_cursor_query(&terminals, &recorder, session);
        assert!(
            recorder.wait(Duration::from_secs(30), seen),
            "saw {:?}",
            recorder.text()
        );
        assert!(recorder.wait(Duration::from_secs(30), Recorder::ended));
        recorder.text()
    };
    assert!(run("t-login", true).contains("yavin-login-yes"));
    assert!(run("t-nologin", false).contains("yavin-login-no"));
}

#[test]
fn a_profile_that_cannot_launch_says_why_and_starts_nothing() {
    let terminals = Terminals::default();
    let refused =
        |request: TerminalOpenRequest| match open_recorded_with(&terminals, request, launch()) {
            Ok(_) => panic!("a profile that cannot launch was launched"),
            Err(error) => error,
        };
    // A program discovery did not offer.
    let mut unknown = request("t-p-bad", 1);
    unknown.profile = Some(profile("C:/Windows/System32/notepad.exe", &[], false));
    assert_eq!(refused(unknown).code, TerminalErrorCause::ShellUnavailable);
    // A folder that is not there, relative or not: never a launch somewhere else.
    for (n, folder) in ["no-such-folder", "/definitely/not/here"]
        .iter()
        .enumerate()
    {
        let mut nowhere = request("t-p-bad", 2 + n as u64);
        let mut p = profile(&available_shells()[0].path, &[], false);
        p.cwd = Some(folder.to_string());
        nowhere.profile = Some(p);
        assert_eq!(refused(nowhere).code, TerminalErrorCause::InvalidCwd);
    }
    // Login asked of a shell with no login mode.
    if let Some(cmd) = available_shells()
        .into_iter()
        .find(|s| s.kind.login_flag().is_none())
    {
        let mut login = request("t-p-bad", 9);
        login.profile = Some(profile(&cmd.path, &[], true));
        assert_eq!(refused(login).code, TerminalErrorCause::ProtocolError);
    }
    assert!(terminals.registry().sessions.is_empty());
}

// --- TERMINAL-05A: shell integration with a real shell -----------------------------------------

/// The shell-integration events the service's lifecycle subscription was sent.
fn shell_events(recorder: &Recorder) -> Vec<TerminalShellEvent> {
    recorder
        .snapshot()
        .into_iter()
        .filter_map(|event| match event {
            Event::Shell(shell) => Some(shell),
            _ => None,
        })
        .collect()
}

#[test]
fn a_real_shell_reports_its_folder_and_command_boundaries() {
    // Git Bash on Windows (bash on Unix), with integration set up the way a user would: through
    // PROMPT_COMMAND in the profile's environment for this one test terminal -- no startup file
    // of anyone's is touched. Skipped, and said so, without bash.
    let Some(bash) = available_shells()
        .into_iter()
        .find(|s| s.kind == ShellKind::Bash)
    else {
        eprintln!("SKIPPED: no bash on this machine");
        return;
    };
    let terminals = Terminals::default();
    let mut request = request("t-osc", 1);
    let mut p = profile(&bash.path, &["--norc", "--noprofile", "-i"], false);
    p.env = vec![
        (
            "PROMPT_COMMAND".into(),
            r#"printf '\033]133;D;%s\007\033]7;file://%s%s\007\033]133;A\007' "$?" "$HOSTNAME" "$PWD""#
                .into(),
        ),
        ("PS1".into(), r"\[\033]133;B\007\]yavin$ ".into()),
        ("PS0".into(), r"\[\033]133;C\007\]".into()),
    ];
    request.profile = Some(p);
    let service = Arc::new(Recorder::default());
    open(
        &terminals,
        request,
        launch(),
        (
            SubscriptionId::new("t-osc-service").unwrap(),
            service.clone(),
        ),
    )
    .unwrap();
    let (view_id, view) = subscriber(&terminals, "t-osc", 1);
    subscribe(
        &terminals,
        TerminalSubscribeRequest {
            subscription_id: view_id,
            session_id: id("t-osc"),
            generation: generation(1),
        },
        view.clone(),
    )
    .unwrap();
    answer_cursor_query(&terminals, &view, "t-osc");
    assert!(
        service.wait(Duration::from_secs(30), |r| shell_events(r)
            .iter()
            .any(|e| e.signal == ShellSignal::Prompt)),
        "no prompt marker; saw {:?}",
        view.text()
    );
    let folder = env::temp_dir().join(format!("yavin osc {}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let folder = Scratch::new(folder);
    let posix = {
        let text = folder.to_string_lossy().replace(char::from(92), "/");
        match text.split_once(':') {
            Some((drive, rest)) if drive.len() == 1 => format!("/{}{rest}", drive.to_lowercase()),
            _ => text,
        }
    };
    type_in(&terminals, "t-osc", 1, &format!("cd '{posix}'; false\r"));
    let finished = |r: &Recorder| {
        shell_events(r)
            .iter()
            .any(|e| e.signal == ShellSignal::Finished && e.exit_code == Some(1))
    };
    assert!(
        service.wait(Duration::from_secs(30), finished),
        "no completion; saw {:?}",
        shell_events(&service)
    );
    assert!(service.wait(Duration::from_secs(10), |r| shell_events(r)
        .iter()
        .any(|e| e.signal == ShellSignal::Cwd
            && e.uri.as_deref().is_some_and(|u| u.contains("yavin")))));
    let events = shell_events(&service);
    let cwd = events
        .iter()
        .rev()
        .find(|e| e.signal == ShellSignal::Cwd)
        .unwrap();
    assert_eq!(cwd.local, Some(true), "{cwd:?}");
    assert!(events.iter().any(|e| e.signal == ShellSignal::Executing));
    assert!(events.iter().any(|e| e.signal == ShellSignal::Input));
    eprintln!(
        "real shell integration: {:?}",
        events
            .iter()
            .map(|e| (e.signal, e.exit_code, e.uri.clone()))
            .collect::<Vec<_>>()
    );
    kill(
        &terminals,
        TerminalKillRequest {
            session_id: id("t-osc"),
            generation: generation(1),
        },
    )
    .unwrap();
    assert!(view.wait(Duration::from_secs(30), Recorder::ended));
    assert_protocol_order(&view.snapshot(), 1);
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn a_shell_without_integration_sends_no_signals_and_works_as_before() {
    let terminals = Terminals::default();
    let recorder = start(&terminals, "t-plain", 1);
    type_in(&terminals, "t-plain", 1, "echo plain-terminal\r");
    assert!(recorder.wait(Duration::from_secs(30), |r| r
        .text()
        .matches("plain-terminal")
        .count()
        >= 2));
    assert!(shell_events(&recorder).is_empty());
    kill(
        &terminals,
        TerminalKillRequest {
            session_id: id("t-plain"),
            generation: generation(1),
        },
    )
    .unwrap();
    assert!(recorder.wait(Duration::from_secs(30), Recorder::ended));
}

// --- TERMINAL-08: containment, by process identity ---------------------------------------------

/// Every process descended from `root`, from one snapshot of the process table (pid, parent).
/// Identity is by ancestry from this test's own shell, so no other process is ever looked at
/// twice, let alone touched.
fn descendants(root: Process) -> Vec<Process> {
    let table = process_table();
    let mut found = vec![root];
    let mut at = 0;
    while at < found.len() {
        let parent = found[at];
        for &(pid, ppid, started) in &table {
            let child = Process { pid, started };
            // Started after its parent: else the PID it names as its parent was another's.
            let after = parent.started == 0 || started >= parent.started;
            if ppid == parent.pid && pid != parent.pid && after && !found.contains(&child) {
                found.push(child);
            }
        }
        at += 1;
    }
    found.remove(0);
    found
}

#[test]
fn killing_a_terminal_ends_its_shells_children_and_grandchildren_by_pid() {
    let terminals = Terminals::default();
    let recorder = start(&terminals, "t-pids", 1);
    let shell = identify(shell_pid(&recorder));
    // shell -> child -> grandchild -> great-grandchild, each waiting on the next.
    let chain = if cfg!(windows) {
        "cmd /d /c \"cmd /d /c ping -n 600 127.0.0.1 >nul\"\r"
    } else {
        "sh -c 'sh -c \"sleep 600\"'\r"
    };
    type_in(&terminals, "t-pids", 1, chain);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut tree = descendants(shell);
    while tree.len() < 3 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(250));
        tree = descendants(shell);
    }
    assert!(
        tree.len() >= 3,
        "the shell's descendants never appeared: {tree:?}"
    );

    kill(
        &terminals,
        TerminalKillRequest {
            session_id: id("t-pids"),
            generation: generation(1),
        },
    )
    .unwrap();
    assert!(
        recorder.wait(Duration::from_secs(30), Recorder::ended),
        "never ended"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut alive: Vec<Process> = tree.iter().copied().filter(|&p| still_running(p)).collect();
    while !alive.is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(250));
        alive.retain(|&p| still_running(p));
    }
    assert!(
        alive.is_empty(),
        "outlived the kill: {alive:?} (of {tree:?})"
    );
    assert!(
        !still_running(shell),
        "the shell {shell:?} outlived the kill"
    );
}

#[test]
fn several_shells_at_once_keep_their_output_apart_and_all_end() {
    for count in [2usize, 4, 8] {
        let terminals = Terminals::default();
        let names: Vec<String> = (0..count).map(|i| format!("t-many-{count}-{i}")).collect();
        // Started together, on separate threads: no session waits on another.
        let recorders: Vec<Arc<Recorder>> = thread::scope(|scope| {
            let started: Vec<_> = names
                .iter()
                .map(|name| scope.spawn(|| start(&terminals, name, 1)))
                .collect();
            started.into_iter().map(|t| t.join().unwrap()).collect()
        });
        let shells: Vec<Process> = recorders.iter().map(|r| identify(shell_pid(r))).collect();
        for (name, _) in names.iter().zip(&recorders) {
            type_in(&terminals, name, 1, &format!("echo marker-{name}-end\r"));
        }
        for (name, recorder) in names.iter().zip(&recorders) {
            let own = format!("marker-{name}-end");
            assert!(
                recorder.wait(Duration::from_secs(30), |r| r.text().matches(&own).count()
                    >= 2),
                "{name} never printed its own marker; saw {:?}",
                recorder.text()
            );
            // Nobody else's output.
            for other in names.iter().filter(|other| *other != name) {
                assert!(
                    !recorder.text().contains(&format!("marker-{other}-end")),
                    "{name} shows {other}'s output"
                );
            }
        }
        close_all(&terminals);
        for (name, recorder) in names.iter().zip(&recorders) {
            assert!(
                recorder.wait(Duration::from_secs(30), Recorder::ended),
                "{name} never ended"
            );
            assert_protocol_order(&recorder.snapshot(), 1);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut alive: Vec<Process> = shells.clone();
        while !alive.is_empty() && Instant::now() < deadline {
            alive.retain(|&process| still_running(process));
            if !alive.is_empty() {
                thread::sleep(Duration::from_millis(250));
            }
        }
        assert!(
            alive.is_empty(),
            "{count} terminals: shells outlived close_all: {alive:?}"
        );
        assert!(terminals.registry().sessions.is_empty());
    }
}

// --- IDE-04: the launch shapes the task layer uses, through this native terminal ----------------

/// Runs `shell` (by kind) with `args` as a terminal session, answering ConPTY's cursor query,
/// until it ends: its text and exit code. `None` when this machine has no such shell.
fn run_task_shape(kind: ShellKind, session: &str, args: &[&str]) -> Option<(String, Option<i32>)> {
    let shell = available_shells().into_iter().find(|s| s.kind == kind)?;
    let terminals = Terminals::default();
    let mut request = request(session, 1);
    request.profile = Some(profile(&shell.path, args, false));
    let recorder = open_recorded_with(&terminals, request, launch()).unwrap();
    answer_cursor_query(&terminals, &recorder, session);
    assert!(
        recorder.wait(Duration::from_secs(60), Recorder::ended),
        "{kind:?} never ended; saw {:?}",
        recorder.text()
    );
    let events = recorder.snapshot();
    let Some(Event::Exit(exit)) = events.last() else {
        panic!("{kind:?} ended without an exit: {events:?}");
    };
    Some((recorder.text(), exit.exit_code))
}

#[test]
fn a_task_line_reaches_bash_cmd_and_powershell_intact_with_its_exit_code() {
    // POSIX shells: `-c <line>`; extra arguments single-quoted, `'` written as `'\''`.
    if let Some((text, code)) = run_task_shape(
        ShellKind::Bash,
        "t-task-bash",
        &["-c", "printf '[%s]' 'a b' 'it'\\''s' \"x;y\"; exit 7"],
    ) {
        assert!(text.contains("[a b][it's][x;y]"), "{text:?}");
        assert_eq!(code, Some(7));
    } else {
        eprintln!("SKIPPED: no bash on this machine");
    }
    // cmd: `/d /s /c <line>`. The line is passed as one argument (quoted by the PTY's argv
    // rules because it has spaces); /s strips exactly those outer quotes.
    if cfg!(windows) {
        let (text, code) = run_task_shape(
            ShellKind::Cmd,
            "t-task-cmd",
            &["/d", "/s", "/c", "echo one two & exit 3"],
        )
        .expect("cmd is always there on Windows");
        assert!(text.contains("one two"), "{text:?}");
        assert_eq!(code, Some(3));
    }
    // PowerShell: `-NoLogo -Command <line>`; arguments single-quoted, `'` doubled.
    for (kind, session) in [
        (ShellKind::Pwsh, "t-task-pwsh"),
        (ShellKind::PowerShell, "t-task-ps"),
    ] {
        let Some((text, code)) = run_task_shape(
            kind,
            session,
            &[
                "-NoLogo",
                "-Command",
                "Write-Output '[a b]' '[it''s]'; exit 5",
            ],
        ) else {
            eprintln!("SKIPPED: no {kind:?} on this machine");
            continue;
        };
        assert!(
            text.contains("[a b]") && text.contains("[it's]"),
            "{text:?}"
        );
        assert_eq!(code, Some(5));
    }
}

// --- Run/Tasks Module 01: what real tools print through this native terminal ------------------

/// Where the captured bytes are kept: next to the task layer that will read them.
#[cfg(windows)] // only `capture_real_task_tool_output` uses this, and the fixtures record ConPTY
fn pty_fixture_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("src")
        .join("services")
        .join("tasks")
        .join("fixtures")
        .join("pty")
}

/// A program's first line of `--version`, for the record.
#[cfg(windows)] // only `capture_real_task_tool_output` uses this, and the fixtures record ConPTY
fn tool_version(program: &str, args: &[&str]) -> String {
    let mut command = std::process::Command::new(if cfg!(windows) { "cmd" } else { "sh" });
    let line = [program]
        .iter()
        .chain(args)
        .copied()
        .collect::<Vec<_>>()
        .join(" ");
    if cfg!(windows) {
        command.args(["/d", "/s", "/c", &line]);
    } else {
        command.args(["-c", &line]);
    }
    command
        .output()
        .ok()
        .map(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or("")
                .to_string()
        })
        .unwrap_or_default()
}

/// Runs `line` the way TaskService runs a task on Windows' default profile -- `cmd.exe /d /s /c
/// <line>` in a terminal of its own, with a lifecycle subscriber and an acknowledging output
/// subscriber -- at `cols` columns, in `cwd`. Stops when the shell ends, or once `until` has been
/// printed (then the session is killed: a watch never ends). The exact bytes and exit code.
#[cfg(windows)] // only `capture_real_task_tool_output` uses this, and the fixtures record ConPTY
fn capture_task_line(
    session: &str,
    line: &str,
    cwd: &Path,
    cols: u16,
    until: Option<&str>,
) -> (Vec<u8>, Option<i32>) {
    let shell = available_shells()
        .into_iter()
        .find(|s| s.kind == ShellKind::Cmd)
        .expect("cmd is always there on Windows");
    let terminals = Terminals::default();
    let mut request = request(session, 1);
    request.profile = Some(profile(&shell.path, &["/d", "/s", "/c", line], false));
    request.cwd = Some(cwd.to_string_lossy().into_owned());
    request.dimensions = TerminalDimensions::new(cols, 30).unwrap();
    let recorder = open_recorded_with(&terminals, request, launch()).unwrap();
    answer_cursor_query(&terminals, &recorder, session);
    let finished = match until {
        Some(text) => recorder.wait(Duration::from_secs(180), |r| {
            r.text().contains(text) || r.ended()
        }),
        None => recorder.wait(Duration::from_secs(300), Recorder::ended),
    };
    assert!(
        finished,
        "{session} did not finish; printed {:?}",
        recorder.text()
    );
    if until.is_some() && !recorder.ended() {
        // Let the end of the cycle's output arrive, then stop the watch.
        thread::sleep(Duration::from_millis(1500));
        let _ = kill(
            &terminals,
            TerminalKillRequest {
                session_id: id(session),
                generation: generation(1),
            },
        );
        recorder.wait(Duration::from_secs(30), Recorder::ended);
    }
    let events = recorder.snapshot();
    let bytes: Vec<u8> = events
        .iter()
        .filter_map(|event| match event {
            Event::Output(chunk) => Some(chunk.bytes.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    let code = events.iter().rev().find_map(|event| match event {
        Event::Exit(exit) => Some(exit.exit_code),
        _ => None,
    });
    close_all(&terminals);
    (bytes, code.flatten())
}

/// A long name, so diagnostics are wider than 80 columns and any wrapping shows.
#[cfg(windows)] // only `capture_real_task_tool_output` uses this, and the fixtures record ConPTY
const LONG_NAME: &str =
    "aDeliberatelyLongIdentifierSoThatTheDiagnosticLineIsWiderThanEightyColumnsInTheTerminal";

/// Captures what `tsc` (the repository's own), `cargo` and `ruff` print when run as tasks through the
/// real PTY, at 80 and 200 columns, into `src/services/tasks/fixtures/pty/` with a manifest
/// (`capture.json`) of the versions and exit codes. Evidence for the problem matchers (Run/Tasks
/// Module 01), not a check of Yavin: run on purpose, it rewrites the fixtures --
/// `cargo test --lib capture_real_task_tool_output -- --ignored --nocapture`.
#[test]
#[cfg(windows)] // the fixtures record ConPTY
#[ignore = "writes fixtures; needs node, the repository's typescript, cargo and ruff"]
fn capture_real_task_tool_output() {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let tsc = repo
        .join("node_modules")
        .join(".bin")
        .join("tsc.cmd")
        .canonicalize()
        .expect("npm install has been run");
    let tsc = tsc
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_string();
    let work = env::temp_dir().join(format!("yavin-pty-capture-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&work);
    let work = Scratch::new(work);

    // A TypeScript project with one error on a line wider than 80 columns.
    let ts = work.join("ts");
    std::fs::create_dir_all(ts.join("src")).unwrap();
    std::fs::write(
        ts.join("tsconfig.json"),
        r#"{ "compilerOptions": { "strict": true, "noEmit": true, "target": "ES2022" }, "include": ["src"] }"#,
    )
    .unwrap();
    std::fs::write(
        ts.join("src").join("bad.ts"),
        format!("export const ok = 1;\nexport const value: number = {LONG_NAME};\n"),
    )
    .unwrap();

    // A crate with one error on a line wider than 80 columns.
    let rs = work.join("rs");
    std::fs::create_dir_all(rs.join("src")).unwrap();
    std::fs::write(
        rs.join("Cargo.toml"),
        "[package]\nname = \"pty_capture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(
        rs.join("src").join("main.rs"),
        format!(
            "fn main() {{\n    let total: u32 = 1 + {};\n    println!(\"{{total}}\");\n}}\n",
            LONG_NAME.to_lowercase()
        ),
    )
    .unwrap();

    // A Python file with two findings, one of whose messages is wider than 80 columns. Ruff is
    // the one tool here whose *default* output is not the format a checker asks for, so both are
    // captured: the matcher has to read what a person's `ruff check` task prints as well.
    let py = work.join("py");
    std::fs::create_dir_all(&py).unwrap();
    std::fs::write(
        py.join("app.py"),
        format!(
            "import os\n\n\ndef greet(name):\n    {} = 1\n    print(f\"hello {{name}}\")\n",
            LONG_NAME.to_lowercase()
        ),
    )
    .unwrap();

    let out = pty_fixture_dir();
    std::fs::create_dir_all(&out).unwrap();
    let mut manifest = vec![];
    let cases: [(&str, String, &Path, Option<&str>); 6] = [
        ("tsc", format!("{tsc} --noEmit -p ."), &ts, None),
        (
            "tsc-watch",
            format!("{tsc} --watch --noEmit -p ."),
            &ts,
            Some("Watching for file changes."),
        ),
        // Its own target folder, and the first build (with its progress) every time.
        (
            "cargo",
            "cargo check --target-dir target-human".into(),
            &rs,
            None,
        ),
        (
            "cargo-short",
            "cargo check --message-format short --target-dir target-short".into(),
            &rs,
            None,
        ),
        // `python -m ruff` rather than `ruff`, so the capture does not depend on where pip put
        // the shim; the bytes a task sees are the same either way.
        ("ruff", "python -m ruff check .".into(), &py, None),
        (
            "ruff-concise",
            "python -m ruff check --output-format concise .".into(),
            &py,
            None,
        ),
    ];
    for cols in [80u16, 200] {
        for (name, line, cwd, until) in &cases {
            let _ = std::fs::remove_dir_all(cwd.join("target-human"));
            let _ = std::fs::remove_dir_all(cwd.join("target-short"));
            let session = format!("t-capture-{name}-{cols}");
            let (bytes, code) = capture_task_line(&session, line, cwd, cols, *until);
            let file = format!("{name}-{cols}.pty");
            std::fs::write(out.join(&file), &bytes).unwrap();
            println!("{file}: {} bytes, exit {code:?}", bytes.len());
            manifest.push(serde_json::json!({
                "file": file,
                "tool": name,
                "cols": cols,
                "rows": 30,
                "shell": "cmd.exe /d /s /c",
                "command": line.replace(&tsc, "<repo>/node_modules/.bin/tsc.cmd"),
                "exitCode": code,
                "bytes": bytes.len(),
            }));
        }
    }
    let windows = tool_version("ver", &[]);
    let record = serde_json::json!({
        "capturedWith": "src-tauri/src/terminal_tests.rs capture_real_task_tool_output (Yavin's native terminal: portable-pty / ConPTY)",
        "versions": {
            "windows": windows,
            "tsc": tool_version(&tsc, &["--version"]),
            "node": tool_version("node", &["--version"]),
            "cargo": tool_version("cargo", &["--version"]),
            "rustc": tool_version("rustc", &["--version"]),
            "ruff": tool_version("python", &["-m", "ruff", "--version"]),
        },
        "longName": LONG_NAME,
        "captures": manifest,
    });
    std::fs::write(
        out.join("capture.json"),
        serde_json::to_string_pretty(&record).unwrap() + "\n",
    )
    .unwrap();
    let _ = std::fs::remove_dir_all(&work);
}

/// TERM-3: a profile's variables are filled in, as the protocol has always said they are.
#[test]
fn a_profile_variable_can_be_written_in_terms_of_another() {
    let inherited = |name: &str| match name {
        "PATH" | "Path" => Some("C:/Windows".to_string()),
        "HOME" => Some("/home/me".to_string()),
        _ => None,
    };
    let env = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect()
    };
    let value_of = |out: &[(String, String)], name: &str| {
        out.iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
            .unwrap()
    };

    // Windows: %NAME% and ${NAME}; before, PATH became the literal text "%PATH%;C:/tools".
    let windows = expanded_env(
        &env(&[
            ("TOOLS", "C:/tools"),
            ("PATH", "%PATH%;%tools%/bin"),
            ("BOTH", "${TOOLS}|%TOOLS%"),
            ("UNKNOWN", "%NOT_SET%;${NOT_SET}"),
            ("PLAIN", "100% sure, $5 and a lone %"),
        ]),
        true,
        inherited,
    );
    assert_eq!(value_of(&windows, "PATH"), "C:/Windows;C:/tools/bin");
    assert_eq!(value_of(&windows, "BOTH"), "C:/tools|C:/tools");
    // A name set nowhere stays as written, so the mistake can be seen.
    assert_eq!(value_of(&windows, "UNKNOWN"), "%NOT_SET%;${NOT_SET}");
    assert_eq!(value_of(&windows, "PLAIN"), "100% sure, $5 and a lone %");

    // Elsewhere only ${NAME}, names are case-sensitive, and an earlier entry wins over the
    // inherited value. Order matters: a later entry is not visible to an earlier one.
    let unix = expanded_env(
        &env(&[
            ("FIRST", "${SECOND}"),
            ("SECOND", "two"),
            ("HOME", "/srv"),
            ("WHERE", "${HOME}/bin:%HOME%:${home}"),
        ]),
        false,
        inherited,
    );
    assert_eq!(value_of(&unix, "FIRST"), "${SECOND}");
    assert_eq!(value_of(&unix, "WHERE"), "/srv/bin:%HOME%:${home}");
    // Nothing is dropped or reordered.
    assert_eq!(unix.len(), 4);
    assert_eq!(unix[1], ("SECOND".to_string(), "two".to_string()));
}

/// TERM-6.1: the ending is recorded before the session ends, and the first writer wins.
///
/// `close`, `kill` and `close_all` all set one `closing` boolean, so the reaper could not tell a
/// shell the user deliberately left running from one they asked to be killed -- and killed the
/// whole job either way. `Ending` is the one record of which happened, and `requested()` is what
/// both the reaper and the replay read.
#[test]
fn how_a_generation_ended_is_recorded_once_and_not_overwritten() {
    assert!(!Ending::Natural.requested(), "a shell's own exit");
    for reason in [Ending::Closed, Ending::Killed, Ending::AppExit] {
        assert!(reason.requested(), "{reason:?} is the user asking");
    }

    let terminals = Terminals::default();
    let recorder = open_recorded(&terminals, "t-ending", 1).unwrap();
    let session = terminals.find(&id("t-ending")).expect("the session");
    assert_eq!(
        session.ending(),
        Ending::Natural,
        "a running shell has not been asked to end"
    );

    // A kill that races a close is not downgraded by it, and a close that arrives after is not
    // either: whichever asked first is what happened.
    session.ending_is(Ending::Killed);
    session.ending_is(Ending::Closed);
    assert_eq!(session.ending(), Ending::Killed);
    // And `Natural` never overwrites a reason -- the reaper reads this after `end` has run.
    session.ending_is(Ending::Natural);
    assert_eq!(session.ending(), Ending::Killed);

    kill(
        &terminals,
        TerminalKillRequest {
            session_id: id("t-ending"),
            generation: generation(1),
        },
    )
    .unwrap();
    assert!(recorder.wait(Duration::from_secs(30), Recorder::ended));
}

/// Each way of ending a session records itself, which is what the reaper then branches on.
///
/// Checked through the public entry points rather than by setting the field, because the finding
/// was precisely that three entry points wrote the same value: a test that sets it by hand would
/// have passed before this change too.
#[test]
fn each_way_of_ending_records_itself() {
    let terminals = Terminals::default();

    let closed = open_recorded(&terminals, "t-closed", 1).unwrap();
    let session = terminals.find(&id("t-closed")).expect("the session");
    close(
        &terminals,
        TerminalCloseRequest {
            session_id: id("t-closed"),
            generation: generation(1),
        },
    );
    assert_eq!(session.ending(), Ending::Closed, "closing a tab");
    assert!(closed.wait(Duration::from_secs(30), Recorder::ended));

    let killed = open_recorded(&terminals, "t-killed", 1).unwrap();
    let session = terminals.find(&id("t-killed")).expect("the session");
    kill(
        &terminals,
        TerminalKillRequest {
            session_id: id("t-killed"),
            generation: generation(1),
        },
    )
    .unwrap();
    assert_eq!(session.ending(), Ending::Killed, "Kill Terminal");
    assert!(killed.wait(Duration::from_secs(30), Recorder::ended));

    let exiting = open_recorded(&terminals, "t-exit", 1).unwrap();
    let session = terminals.find(&id("t-exit")).expect("the session");
    close_all(&terminals);
    assert_eq!(session.ending(), Ending::AppExit, "the app exiting");
    assert!(exiting.wait(Duration::from_secs(30), Recorder::ended));
}

/// TERM-6.1: the reaper releases the tree of a shell that exited by itself, and kills the rest.
///
/// The wiring between `Ending` and the job, which is the finding itself: the reaper called
/// `session.tree.kill()` unconditionally, so `start notepad`, a GUI editor, `gradle --daemon`,
/// `adb start-server` or a detached dev server all died when the user typed `exit`.
///
/// Checked by reading the job's kill-on-close limit back from the kernel after the session has
/// ended, rather than by watching a grandchild: that the release itself leaves processes running
/// is proven directly in `ide-workspace`'s own job tests. What is checked here is that the
/// reaper chooses it -- and nothing else in the suite noticed when that choice was removed.
#[cfg(windows)]
#[test]
fn a_shell_that_exits_by_itself_has_its_tree_released_and_a_killed_one_does_not() {
    let terminals = Terminals::default();
    let natural = open_recorded(&terminals, "t-natural", 1).unwrap();
    answer_cursor_query(&terminals, &natural, "t-natural");
    let session = terminals.find(&id("t-natural")).expect("the session");
    assert_eq!(
        session.tree.kills_on_close(),
        Some(true),
        "a running shell's tree is the safety net: it ends with Yavin however Yavin ends"
    );

    // The shell exits on its own, the way a user ends a terminal they are finished with.
    type_in(&terminals, "t-natural", 1, "exit\r\n");
    assert!(
        natural.wait(Duration::from_secs(30), Recorder::ended),
        "saw {:?}",
        natural.text()
    );
    assert_eq!(
        session.ending(),
        Ending::Natural,
        "nobody asked for this ending"
    );
    assert_eq!(
        session.tree.kills_on_close(),
        Some(false),
        "what the shell started is left running"
    );

    // Kill Terminal is the opposite, and the tree is never released for it.
    let killed = open_recorded(&terminals, "t-killed-tree", 1).unwrap();
    answer_cursor_query(&terminals, &killed, "t-killed-tree");
    let session = terminals.find(&id("t-killed-tree")).expect("the session");
    kill(
        &terminals,
        TerminalKillRequest {
            session_id: id("t-killed-tree"),
            generation: generation(1),
        },
    )
    .unwrap();
    assert!(killed.wait(Duration::from_secs(30), Recorder::ended));
    assert_eq!(session.ending(), Ending::Killed);
    assert_eq!(
        session.tree.kills_on_close(),
        Some(true),
        "a killed terminal's tree is terminated, never released"
    );
}

/// TERM-6.2: with the setting on, a shell's own exit takes what it started with it again.
///
/// The strict behaviour stays available. Checked on the *same* fixture as
/// `a_shell_that_exits_by_itself_leaves_what_it_started_running`, with the one flag flipped, so
/// the two tests differ in exactly the thing the setting controls.
#[test]
fn the_setting_restores_a_shell_taking_what_it_started_with_it() {
    let terminals = Terminals::default();
    let mut request = request("t-strict", 1);
    request.kill_process_tree_on_close = true;
    let recorder = open_recorded_with(&terminals, request, launch()).unwrap();
    answer_cursor_query(&terminals, &recorder, "t-strict");
    let shell = identify(shell_pid(&recorder));
    let writer = start_background_writer(&terminals, "t-strict", &recorder, "strict");

    type_in(&terminals, "t-strict", 1, "exit\r");
    assert!(
        recorder.wait(Duration::from_secs(30), Recorder::ended),
        "the shell's own exit was never reported"
    );
    // The policy travels on the open request, so the session ends the way it was started.
    assert_nothing_left(shell, &writer);
}

/// The flag is absent from an older renderer's request, and absent means the default.
///
/// `#[serde(default)]` rather than a required field: a renderer that predates the setting must
/// get the behaviour TERM-6.1 established, not the strict one it never asked for.
#[test]
fn an_open_request_without_the_setting_leaves_what_the_shell_started_running() {
    let without = serde_json::json!({
        "sessionId": "t-older",
        "workspaceId": WORKSPACE,
        "generation": 1,
        "profile": null,
        "cwd": null,
        "dimensions": { "cols": 120, "rows": 30 },
    });
    let parsed: TerminalOpenRequest = serde_json::from_value(without).expect("an older request");
    assert!(
        !parsed.kill_process_tree_on_close,
        "a request with no setting is the default, not the strict behaviour"
    );
}

// -------------------------------------------------------------------------------------------
// TERM-7.1 lifecycle: the page-load path, the close race, pruning and the fallback folder

/// The page that opened these shells going away ends them, rather than leaving them for the
/// renderer's fallback sweep.
///
/// A source guard, in `commands.rs`'s `include_str!` idiom: the behaviour itself is
/// `close_all`, which has its own tests above, and what this pins is the wiring -- that the
/// `PageLoadEvent::Started` branch actually calls it. Reaching that branch for real needs a
/// running Tauri app with a webview that reloads, which no unit test has.
#[test]
fn a_page_load_ends_the_window_s_terminals() {
    let lib = include_str!("lib.rs");
    let started = lib
        .split_once("PageLoadEvent::Started")
        .expect("the page-load handler")
        .1;
    // The branch, up to the `}` that closes it -- `page_loaded` is its first statement.
    let branch = started
        .split_once("\n            }")
        .expect("the branch ends")
        .0;
    assert!(
        branch.contains("terminal::close_all"),
        "a page load must end the window's terminals, not leave them to the renderer:\n{branch}"
    );
    assert!(
        branch.contains("terminal::TERMINAL_WINDOW"),
        "and only for the window that can hold them:\n{branch}"
    );
}

/// Closing after the reaper has already forgotten the session leaves nothing parked.
///
/// The race TERM-7.1 names: `close` used to look the session up, then mark it, while the
/// reaper decides under the registry lock whether to release the stream or park it in `ended`.
/// A reaper landing between the two parked a stream the renderer had already forgotten -- and
/// only `close` frees a parked stream, so nothing ever would. This is that order, forced.
#[test]
fn a_close_that_arrives_after_the_reaper_releases_the_parked_stream() {
    let terminals = Terminals::default();
    let recorder = open_recorded(&terminals, "t-after", 1).unwrap();
    answer_cursor_query(&terminals, &recorder, "t-after");
    let session = terminals
        .registry()
        .sessions
        .get(&id("t-after"))
        .cloned()
        .expect("it is running");

    // The reaper's half, with the ending still Natural: the stream is parked for a view.
    terminals.forget(&session);
    assert_eq!(terminals.registry().ended.len(), 1, "parked for a view");
    assert!(terminals.registry().sessions.is_empty(), "and forgotten");

    // The close the renderer sent anyway. It has to reach the parked stream.
    close(
        &terminals,
        TerminalCloseRequest {
            session_id: id("t-after"),
            generation: generation(1),
        },
    );
    assert!(
        terminals.registry().ended.is_empty(),
        "a close after the reaper must release the parked stream, not leak it"
    );
    session.end(true);
}

/// Closing before the reaper runs never parks the stream at all.
///
/// The other order. `close` marks the session under the same lock `forget` reads the reason
/// under, so the reaper can only see `Closed` and release -- it cannot park something the
/// renderer has already let go of.
#[test]
fn a_close_before_the_reaper_is_seen_by_it_and_nothing_is_parked() {
    let terminals = Terminals::default();
    let recorder = open_recorded(&terminals, "t-before", 1).unwrap();
    answer_cursor_query(&terminals, &recorder, "t-before");
    let session = terminals
        .registry()
        .sessions
        .get(&id("t-before"))
        .cloned()
        .expect("it is running");

    close(
        &terminals,
        TerminalCloseRequest {
            session_id: id("t-before"),
            generation: generation(1),
        },
    );
    assert!(
        session.ending().requested(),
        "the close is recorded before the reaper can read it"
    );
    terminals.forget(&session);
    assert!(
        terminals.registry().ended.is_empty(),
        "a reaper that sees the close releases the stream instead of parking it"
    );
    session.end(true);
}

/// A parked stream nobody attached to is swept; one with a subscriber is left alone.
///
/// The backstop for the whole class: a page that closed, or a renderer that crashed, sends no
/// close, so without this a parked stream would wait for one that never comes.
#[test]
fn a_parked_stream_with_no_subscriber_is_swept_and_one_with_a_subscriber_is_not() {
    let terminals = Terminals::default();
    let watched = open_recorded(&terminals, "t-watched", 1).unwrap();
    answer_cursor_query(&terminals, &watched, "t-watched");
    let lonely = open_recorded(&terminals, "t-lonely", 1).unwrap();
    answer_cursor_query(&terminals, &lonely, "t-lonely");
    let sessions: Vec<Arc<Session>> = ["t-watched", "t-lonely"]
        .iter()
        .map(|name| {
            terminals
                .registry()
                .sessions
                .get(&id(name))
                .cloned()
                .expect("running")
        })
        .collect();
    for session in &sessions {
        terminals.forget(session);
    }
    assert_eq!(terminals.registry().ended.len(), 2, "both parked");

    // The lonely one's subscribers all go -- the view and the service's lifecycle one, which is
    // what a renderer that crashed leaves behind (a send that fails removes it). The watched
    // one keeps both.
    for gone in [
        subscription("t-lonely", 1),
        SubscriptionId::new("t-lonely-1-service").unwrap(),
    ] {
        unsubscribe(
            &terminals,
            TerminalUnsubscribeRequest {
                subscription_id: gone,
            },
        );
    }

    // Swept with no grace, so the test does not wait out `ENDED_GRACE`; the predicate is what
    // is being checked, not the constant.
    Terminals::sweep_ended(&mut terminals.registry(), Duration::ZERO);
    let parked: Vec<TerminalId> = terminals.registry().ended.keys().cloned().collect();
    assert_eq!(
        parked,
        vec![id("t-watched")],
        "only the stream nobody is attached to is swept"
    );
    for session in &sessions {
        session.end(true);
    }
}

/// Subscribing and unsubscribing many times leaves nothing behind.
///
/// `subscriptions` only dropped *finished* streams, and only at 256 entries, so an id of a live
/// stream was never removed -- and the 256-entry pass locks every stream from the caller's
/// thread. `retired` grew the same way, one entry per subscription the stream ever had.
#[test]
fn a_thousand_subscriptions_on_one_stream_leave_the_registry_as_they_found_it() {
    let terminals = Terminals::default();
    let recorder = open_recorded(&terminals, "t-churn", 1).unwrap();
    answer_cursor_query(&terminals, &recorder, "t-churn");
    let before = terminals.registry().subscriptions.len();

    for round in 0..1_000 {
        let id_of = SubscriptionId::new(format!("t-churn-1-round-{round}")).unwrap();
        subscribe(
            &terminals,
            TerminalSubscribeRequest {
                subscription_id: id_of.clone(),
                session_id: id("t-churn"),
                generation: generation(1),
            },
            Arc::new(Recorder::default()),
        )
        .unwrap();
        unsubscribe(
            &terminals,
            TerminalUnsubscribeRequest {
                subscription_id: id_of,
            },
        );
    }

    assert_eq!(
        terminals.registry().subscriptions.len(),
        before,
        "an unsubscribed id is removed, so the map does not grow with churn"
    );

    let session = terminals
        .registry()
        .sessions
        .get(&id("t-churn"))
        .cloned()
        .expect("running");
    close(
        &terminals,
        TerminalCloseRequest {
            session_id: id("t-churn"),
            generation: generation(1),
        },
    );
    terminals.forget(&session);
    assert_eq!(
        session.stream.retired_len(),
        0,
        "a released stream keeps no retired ids: nothing can arrive that they would answer"
    );
    assert!(
        !terminals.registry().newest.contains_key(&id("t-churn")),
        "and the generation it had is not kept once the renderer has let the id go"
    );
    session.end(true);
}

/// A restart still refuses an older launch, even though release forgets the generation.
///
/// Why `newest` is dropped where the stream is *released* and nowhere else: release is where
/// the renderer has let the id go, and it never reuses one. A restart does reuse it -- and
/// happens while the session is still held -- so the guard has to survive that.
#[test]
fn a_restart_still_refuses_a_launch_older_than_the_one_running() {
    let terminals = Terminals::default();
    let recorder = open_recorded(&terminals, "t-again", 2).unwrap();
    answer_cursor_query(&terminals, &recorder, "t-again");
    let Err(refused) = open_recorded(&terminals, "t-again", 1) else {
        panic!("a launch older than the one running must be refused, not run");
    };
    assert_eq!(refused.code, TerminalErrorCause::ProtocolError);
    let session = terminals
        .registry()
        .sessions
        .get(&id("t-again"))
        .cloned()
        .expect("the newer one is still running");
    session.end(true);
}

/// A workspace folder that is gone sends the terminal home, saying so.
///
/// `resolve_cwd` returned the fallback unchecked, so a folder deleted or renamed while it was
/// open failed deep inside the spawn as "Cannot start <shell>: not found" -- which names the
/// shell, and the shell was fine.
#[test]
fn a_workspace_folder_that_is_gone_starts_the_terminal_at_home() {
    let gone = env::temp_dir().join("yavin-term-7-1-no-such-folder");
    assert!(!gone.is_dir(), "the fixture must really be missing");
    let resolved = resolve_cwd(None, gone).expect("a terminal still opens");
    assert_eq!(
        resolved,
        plain_form(default_cwd()),
        "it falls back to home rather than failing inside the spawn"
    );
    // A folder that is there is still used, unchanged: the check must not redirect everything.
    let real = env::temp_dir();
    assert_eq!(
        resolve_cwd(None, real.clone()).unwrap(),
        plain_form(real),
        "a workspace folder that exists is still where the terminal starts"
    );
}

/// Ending a session returns without waiting on the console host.
///
/// `ClosePseudoConsole` can block until the console host has finished, and a host with output
/// still in flight is itself waiting. `end` used to do that inline -- including from the
/// event-loop thread at app exit, where the wait is the window refusing to go away.
///
/// A host that blocks cannot be arranged on demand, and a test that merely times a hang-up
/// that happened to be quick would pass either way. So the wait is made real instead: the test
/// holds the lock `hang_up` must take, which is exactly as unavailable as a busy console host,
/// and asks whether `end` still returns. Inline, it cannot.
#[cfg(windows)]
#[test]
fn ending_a_session_does_not_wait_on_the_console_host() {
    let terminals = Terminals::default();
    let recorder = start(&terminals, "t-quick", 1);
    let session = terminals
        .registry()
        .sessions
        .get(&id("t-quick"))
        .cloned()
        .expect("running");

    let held = session.master.lock().unwrap();
    let (returned, from_end) = mpsc::channel();
    let ending = session.clone();
    let caller = thread::spawn(move || {
        let wait = ending.end(false);
        let _ = returned.send(());
        wait
    });
    assert!(
        from_end.recv_timeout(Duration::from_secs(10)).is_ok(),
        "end must return while the hang-up is still blocked, not wait on it"
    );

    // Released, the hang-up finishes -- so it really was waiting on this and nothing else.
    drop(held);
    let wait = caller.join().expect("the caller returned");
    assert!(
        wait.recv_timeout(Duration::from_secs(30)).is_ok(),
        "the hang-up never finished"
    );
    assert!(
        recorder.wait(Duration::from_secs(30), Recorder::ended),
        "the end was never reported"
    );
    session.kill_now();
}
