//! Yavin's extension host (IDE-08): runs extensions' JavaScript, and nothing else.
//!
//! ```text
//! Yavin (renderer: ExtensionHost, capabilities)  ⇄  native extension_host.rs  ⇄  this process
//!                                       Content-Length JSON frames on stdin/stdout
//!                                                       │
//!                         one QuickJS runtime + context per extension (bootstrap.js API)
//! ```
//!
//! Isolation, as it is:
//! - **Process.** One host process per workspace, started by Yavin, in the servers' Job Object:
//!   a crash or a runaway extension ends this process, not Yavin, and Yavin's exit ends it.
//! - **Engine.** QuickJS without its `std`/`os` modules: no filesystem, network, process or
//!   native code exist in the language environment to call. Timers (EXT-25) are kept by this
//!   process (`runtime.rs`): each fires as an entry of its own, under the same deadline. The only way out is one function,
//!   `__yavin_send`, captured by the bootstrap before extension code runs; everything an
//!   extension wants is a message Yavin decides on.
//! - **Per extension.** Each extension has its own runtime (globals, memory limit) -- one
//!   extension cannot see another's objects.
//! - **Time and memory.** Every entry into an extension (loading it, each message) runs under a
//!   deadline enforced by QuickJS's interrupt handler, and each runtime has a memory limit.
//! - **Identity.** Every message an extension sends is stamped here with its real extension id,
//!   workspace and host generation, whatever the script put in it.
//!
//! - **Scheduling (HOST-3.1).** The loop is a round-robin over extensions with a timer slice,
//!   not a drain-the-inbox-then-timers loop. A batch is served one message per extension per
//!   pass, so a backlog for one extension does not hold the others, and the timers are looked
//!   at every `TIMER_SLICE` of serving as well as whenever the inbox falls quiet -- an interval
//!   is a promise about elapsed time, and how deep the inbox is is nothing the extension that
//!   set it can see. An extension's own messages keep their arrival order; only whose turn it
//!   is changes.
//! - **Watchdog.** An entry still running at twice its deadline plus a second -- code QuickJS
//!   could not interrupt -- ends this process (`watchdog`, EXT-10).
//! - **Workers (EXT-32).** An extension's `new Worker(...)` is a runtime of its own, owned by
//!   that extension's (`worker`): it speaks only to its extension, and each entry into it is one
//!   step between the extensions' own, under the same deadline and watchdog (`pump`).
//!
//! **The OS sandbox (EXT-10).** Yavin starts this process in a Windows AppContainer with no
//! capabilities, in a job of its own (`ide_workspace::sandbox`): no file but its program and the
//! system's, no network, no child process, memory and CPU capped. It needs none of them: its
//! input is stdin (extension code included, read by Yavin), its output stdout and stderr. A bug
//! in QuickJS would still be a bug in the script's confinement -- inside that sandbox.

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

pub mod protocol;
mod runtime;
pub mod watchdog;
mod worker;

use ide_workspace::lsp_framing::{frame, FrameReader};
use protocol::{HostLimits, Inbound, MAX_MESSAGE};
use runtime::{ExtensionRuntime, VscodeCode};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::Instant;

/// The host's identity, from `init`: every later message must carry the same.
struct Identity {
    workspace_id: String,
    generation: u64,
    workspace_folder: Option<String>,
    api_version: String,
    limits: HostLimits,
}

/// Writes one message, bounded: an oversized one is replaced by something of its own kind
/// saying so, rather than by a bare `error` (HOST-2.2).
///
/// The replacement keeps the frame's identity, and that matters more than it looks. A bare
/// `error` told Yavin that *something* was too big and left whatever was waiting to wait: a
/// `response` substituted by an `error` lost the `requestId` its caller was waiting on, and an
/// `error` arriving while an extension was loading was read by the native side as the load
/// having failed -- so an oversized log line at module scope could stop an extension loading.
///
/// The runtime settles an extension's own oversized frames before they ever reach here, where
/// the promise that is waiting is still to hand (`runtime.rs`). This is the backstop for the
/// rest: frames the host itself makes, and anything the runtime did not catch.
fn write(out: &mut impl Write, message: &Value) {
    let text = message.to_string();
    let text = if text.len() > MAX_MESSAGE {
        replacement_for(message, text.len()).to_string()
    } else {
        text
    };
    let _ = out.write_all(&frame(&text));
    let _ = out.flush();
}

/// The most of a `requestId` that is echoed back in a replacement frame.
///
/// A replacement must itself be under `MAX_MESSAGE`, and the one part of it that comes from the
/// oversized frame is the id. Yavin's own ids are a letter and a number; anything longer than
/// this is not an id this host issued, and a truncated one answers nothing -- but an id that
/// made the replacement oversized in its turn would have nothing answer at all.
const MAX_ECHOED_ID: usize = 256;

/// What goes out in place of a frame too large to send: the same kind of frame, so that what is
/// waiting on it is answered and nothing reads it as something it is not.
fn replacement_for(message: &Value, length: usize) -> Value {
    let kind = message.get("type").and_then(Value::as_str).unwrap_or("");
    let too_large =
        format!("A message of {length} bytes was not sent (the limit is {MAX_MESSAGE}).");
    let mut replacement = match kind {
        // Somebody is waiting on this one, and knows it only by its id.
        "response" => {
            let id = message
                .get("requestId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            json!({
                "type": "response",
                "requestId": &id[..id.len().min(MAX_ECHOED_ID)],
                "ok": false,
                "error": {"code": "MessageTooLarge", "message": too_large},
            })
        }
        // Nobody waits on these, so the news of it is the news itself, and stays a log: an
        // `error` frame here is what a load failure looks like to the native side.
        "log" | "event" => {
            json!({"type": "log", "level": "warn", "text": too_large})
        }
        // `ready`, `loaded` and `unloaded` are the host's own and a few dozen bytes by
        // construction, so arriving here means something is wrong in a way an `error` describes.
        _ => json!({
            "type": "error",
            "error": {"code": "MessageTooLarge", "message": too_large},
        }),
    };
    // The identity every frame from the host carries, kept from the frame being replaced.
    if let Some(object) = replacement.as_object_mut() {
        for field in ["extensionId", "workspaceId", "hostGeneration"] {
            if let Some(value) = message.get(field) {
                object.insert(field.into(), value.clone());
            }
        }
    }
    replacement
}

/// Stamps what an extension sent with its identity, as every message from the host is.
fn stamped(mut message: Value, extension_id: &str, host: &Identity) -> Value {
    if let Some(object) = message.as_object_mut() {
        object.insert("extensionId".into(), json!(extension_id));
        object.insert("workspaceId".into(), json!(host.workspace_id));
        object.insert("hostGeneration".into(), json!(host.generation));
    }
    message
}

/// The most worker steps (`ExtensionRuntime::pump_step`) in one turn of the loop, and the time
/// they may take, before it reads its input and fires its timers again: a busy worker shares
/// the host, it does not hold it.
const MAX_WORKER_STEPS: usize = 256;
const MAX_WORKER_TURN: std::time::Duration = std::time::Duration::from_millis(50);

/// How long the loop may spend serving messages before it looks at the timers again (HOST-3.1).
///
/// The same 50 ms as `MAX_WORKER_TURN`, so timers and workers get comparable attention and a
/// busy host feels one scheduler rather than two. A time slice and not a message count, because
/// "every N messages" means something different for a batch of two-kilobyte events than for a
/// batch of two-hundred-kilobyte ones, and elapsed time is the quantity a starved interval is
/// measured in -- it is what the extension asked about.
const TIMER_SLICE: std::time::Duration = std::time::Duration::from_millis(50);

/// EXT-32: the extensions' workers' work -- each step one entry, under the watchdog, each
/// extension in turn -- until there is none, or the turn's steps are spent.
/// Whether a parsed frame may be served out of its arrival order relative to *other*
/// extensions' frames (HOST-3.1).
///
/// `init` and `shutdown` are the host's own, and `load` and `unload` decide whether an
/// extension's code is there to be spoken to at all: moving any of them would change what the
/// stream means, not merely when each part of it is served. Everything else -- events,
/// requests, responses -- is a message to one extension, and which extension's turn it is
/// changes nothing about it.
fn interleavable(item: &Result<Inbound, String>) -> bool {
    matches!(
        item,
        Ok(Inbound::ToExtension { kind, .. }) if kind != "load" && kind != "unload"
    )
}

/// Serves one message per extension per pass, so a backlog for one does not hold the turn
/// (HOST-3.1).
///
/// A batch off `FrameReader::push` can be thousands of frames for a single extension, and they
/// were served strictly in arrival order: another extension's one request sat behind every one
/// of them. **An extension's own messages keep their arrival order** -- only which extension
/// goes next changes. That distinction is the whole safety of this: Yavin orders an extension's
/// stream causally (a `response` follows the `request` it answers), so reordering within one
/// extension would be a protocol change, while interleaving between them is a scheduling one.
fn round_robin(batch: Vec<Result<Inbound, String>>) -> Vec<Result<Inbound, String>> {
    // Nothing to do for the ordinary case -- one frame, or a batch with no two extensions in it
    // -- and this is on the hot path for every batch the host reads.
    if batch.len() < 2 {
        return batch;
    }
    let mut served = Vec::with_capacity(batch.len());
    let mut run: Vec<Result<Inbound, String>> = Vec::new();
    for item in batch {
        if interleavable(&item) {
            run.push(item);
        } else {
            // A frame that keeps its place ends the run before it and starts a new one after.
            interleave(std::mem::take(&mut run), &mut served);
            served.push(item);
        }
    }
    interleave(run, &mut served);
    served
}

/// One run of interleavable frames, emitted a turn at a time.
fn interleave(run: Vec<Result<Inbound, String>>, served: &mut Vec<Result<Inbound, String>>) {
    let whose = |item: &Result<Inbound, String>| match item {
        Ok(Inbound::ToExtension { extension_id, .. }) => extension_id.clone(),
        // Not reachable: `interleavable` admits nothing else. Grouped under one key regardless,
        // which keeps such a frame in order rather than losing it.
        _ => String::new(),
    };
    let mut order: Vec<String> = Vec::new();
    let mut queues: HashMap<String, std::collections::VecDeque<Result<Inbound, String>>> =
        HashMap::new();
    for item in run {
        let id = whose(&item);
        if !queues.contains_key(&id) {
            order.push(id.clone());
        }
        queues.entry(id).or_default().push_back(item);
    }
    // One extension: its order is its arrival order, and that is the answer.
    if order.len() < 2 {
        for id in &order {
            if let Some(queue) = queues.get_mut(id) {
                served.extend(queue.drain(..));
            }
        }
        return;
    }
    loop {
        let mut any = false;
        for id in &order {
            if let Some(item) = queues.get_mut(id).and_then(VecDeque::pop_front) {
                served.push(item);
                any = true;
            }
        }
        if !any {
            return;
        }
    }
}

/// Fires every timer that is due, each extension's in turn (HOST-3.1).
///
/// Called wherever the loop might otherwise be a while getting back here, not only when the
/// inbox falls quiet. It used to live inside the `Timeout` arm alone, which meant a timer was
/// served only when *nothing at all* was arriving: an extension with a backlog of events held
/// every other extension's interval for as long as its backlog took, and a host that was busy
/// enough never fired a timer again. An interval is a promise about elapsed time, and the
/// inbox's depth is not something the extension that set it can see or do anything about.
///
/// Ids in order, so which timer goes first is the same from run to run rather than whatever the
/// map iterates; `fire_due` takes the earliest due timer of that extension and arms the
/// watchdog for the callback itself (EXT-4.3, #85), so there is no watchdog bookkeeping here.
fn serve_timers(
    extensions: &mut HashMap<String, ExtensionRuntime>,
    host: &Identity,
    watchdog: &watchdog::Watchdog,
    output: &mut impl Write,
) {
    let now = Instant::now();
    let mut ids: Vec<String> = extensions.keys().cloned().collect();
    ids.sort();
    for id in ids {
        let Some(runtime) = extensions.get_mut(&id) else {
            continue;
        };
        // The rest of a drain that stopped at its cap or its deadline (HOST-3.2). No callback is
        // entered and nothing is delivered: this is the same extension's own work, picked back
        // up. A chain longer than the cap used to stop dead and stay stopped until an unrelated
        // message arrived -- the cap bounded how long one chain could hold the thread, which is
        // right, but nothing came back for the remainder, which is not.
        if runtime.has_jobs_left() {
            watchdog.enter(host.limits.call_ms, || {
                format!("The rest of a step of {id}")
            });
            let sent = runtime.resume(&host.limits);
            watchdog.leave();
            for mut outgoing in sent {
                if let Some(object) = outgoing.as_object_mut() {
                    object.insert("extensionId".into(), json!(id));
                    object.insert("workspaceId".into(), json!(host.workspace_id));
                    object.insert("hostGeneration".into(), json!(host.generation));
                }
                write(output, &outgoing);
            }
        }
        let Some(runtime) = extensions.get_mut(&id) else {
            continue;
        };
        if runtime.next_due().is_none_or(|due| due > now) {
            continue;
        }
        watchdog.enter(host.limits.call_ms, || format!("A timer of {id}"));
        let sent = runtime.fire_due(now, &host.limits);
        watchdog.leave();
        for mut outgoing in sent {
            if let Some(object) = outgoing.as_object_mut() {
                object.insert("extensionId".into(), json!(id));
                object.insert("workspaceId".into(), json!(host.workspace_id));
                object.insert("hostGeneration".into(), json!(host.generation));
            }
            write(output, &outgoing);
        }
    }
}

fn pump(
    extensions: &mut HashMap<String, ExtensionRuntime>,
    host: &Identity,
    watchdog: &watchdog::Watchdog,
    output: &mut impl Write,
) {
    let mut ids: Vec<String> = extensions.keys().cloned().collect();
    ids.sort();
    let mut steps = 0;
    let started = Instant::now();
    loop {
        let mut worked = false;
        for id in &ids {
            let running: usize = extensions
                .values()
                .map(ExtensionRuntime::worker_count)
                .sum();
            let capacity = worker::MAX_HOST_WORKERS.saturating_sub(running);
            let Some(runtime) = extensions.get_mut(id) else {
                continue;
            };
            // A start runs the worker's script under the load deadline; anything else, the call's.
            watchdog.enter(host.limits.load_ms.max(host.limits.call_ms), || {
                format!("A worker of {id}")
            });
            let sent = runtime.pump_step(&host.limits, capacity);
            watchdog.leave();
            let Some(sent) = sent else {
                continue;
            };
            worked = true;
            steps += 1;
            for outgoing in sent {
                write(output, &stamped(outgoing, id, host));
            }
            if steps >= MAX_WORKER_STEPS || started.elapsed() >= MAX_WORKER_TURN {
                return;
            }
        }
        if !worked {
            return;
        }
    }
}

/// Input as it arrives: framed messages, the end of input, or a stream that cannot be read.
enum Input {
    Messages(Vec<String>),
    /// What was shed because more was waiting than the host will hold, and the answers owed for
    /// it (HOST-3.3). Sent after the frames it was shed alongside, so what is kept is handled
    /// first and the news of the rest follows it.
    Shed(Shed),
    End,
    Broken,
}

/// How many frames, and how many bytes of them, may be waiting for the loop at once.
///
/// Both, because eight thousand one-byte frames and eight thousand one-megabyte frames are not
/// the same amount of memory -- the lesson `MAX_OUTGOING_BYTES` already carries on the way out.
/// Well under the four thousand ninety-six frames Yavin's own writer queues before it gives up
/// on the host, so the host sheds long before Yavin's side comes near its own limit.
const MAX_INBOX_MESSAGES: usize = 8192;
const MAX_INBOX_BYTES: usize = 64 * 1024 * 1024;

/// What is kept back from events for the frames nothing else can stand in for.
///
/// Without a reserve, a flood of events fills the inbox and the request behind them is refused
/// for want of room -- the flood having cost nothing itself, since an event is the one thing
/// here that may be dropped. So events stop at the reserve and everything else may use it, the
/// same shape `RESERVED_SLOTS` keeps on the way out (`runtime.rs`).
const RESERVED_INBOX_MESSAGES: usize = 1024;
const RESERVED_INBOX_BYTES: usize = 8 * 1024 * 1024;

/// What one episode of shedding let go, and what it owes for it.
#[derive(Default, Debug, PartialEq)]
struct Shed {
    events: usize,
    requests: usize,
    /// A response for each request shed: the extension would otherwise be waiting on a call
    /// that nothing will ever answer, which is the one thing #86 settled may not happen.
    answers: Vec<Value>,
}

impl Shed {
    fn nothing(&self) -> bool {
        self.events == 0 && self.requests == 0
    }
}

/// What may be let go when more is waiting than the host will hold.
enum Afford {
    /// An event: nobody is waiting on it, and the window can send it again.
    Event,
    /// A request, with the answer owed for not handling it.
    Request(Value),
    /// Lifecycle (`init`, `load`, `unload`, `shutdown`), a `response` something is waiting on,
    /// or a frame too broken to say which -- that last one is kept because the loop's own
    /// `MalformedMessage` is what tells Yavin its stream has gone wrong.
    Keep,
}

fn afford(text: &str) -> Afford {
    let Ok(frame) = serde_json::from_str::<Value>(text) else {
        return Afford::Keep;
    };
    match frame.get("type").and_then(Value::as_str) {
        Some("event") => Afford::Event,
        Some("request") => match frame.get("requestId") {
            Some(id) => Afford::Request(json!({
                "type": "response",
                "requestId": id,
                "extensionId": frame.get("extensionId"),
                "workspaceId": frame.get("workspaceId"),
                "hostGeneration": frame.get("hostGeneration"),
                "ok": false,
                "error": {"code": "HostBusy", "message": format!(
                    "The host had {MAX_INBOX_MESSAGES} messages waiting and did not handle this one.",
                )},
            })),
            // A request with no id is nobody's answer to wait for; the loop refuses it.
            None => Afford::Keep,
        },
        _ => Afford::Keep,
    }
}

/// Keeps what has to be handled and sheds what can be afforded (HOST-3.3).
///
/// `waiting` and `waiting_bytes` are what has already been handed to the loop and not yet taken
/// off its hands. What is shed is therefore the newest rather than the oldest, which the issue
/// asked for the other way round: the oldest are already with the loop and not this thread's to
/// take back, and shedding the newest leaves what is kept in the order it arrived.
fn bound(messages: Vec<String>, waiting: usize, waiting_bytes: usize) -> (Vec<String>, Shed) {
    let mut kept = Vec::with_capacity(messages.len());
    let mut shed = Shed::default();
    let mut frames = waiting;
    let mut bytes = waiting_bytes;
    for text in messages {
        let length = text.len();
        // The usual case, and the only one that costs nothing: there is room outside the
        // reserve, so nothing has to be looked at to know it can be kept.
        if frames < MAX_INBOX_MESSAGES - RESERVED_INBOX_MESSAGES
            && bytes + length < MAX_INBOX_BYTES - RESERVED_INBOX_BYTES
        {
            frames += 1;
            bytes += length;
            kept.push(text);
            continue;
        }
        let full = frames >= MAX_INBOX_MESSAGES || bytes + length > MAX_INBOX_BYTES;
        match afford(&text) {
            // An event stops at the reserve: nobody is waiting on it, and the window can send
            // it again when the host has caught up.
            Afford::Event => {
                shed.events += 1;
                continue;
            }
            // A request may use the reserve, and is refused only when even that is gone.
            Afford::Request(answer) if full => {
                shed.answers.push(answer);
                shed.requests += 1;
                continue;
            }
            // Into the reserve: a request, an answer something waits on, a load, a shutdown, or
            // a frame too broken to say which. The bound is a bound on what can be afforded,
            // not a licence to lose any of these.
            Afford::Request(_) | Afford::Keep => {
                frames += 1;
                bytes += length;
                kept.push(text);
            }
        }
    }
    (kept, shed)
}

/// Runs the host on `input`/`output` until `shutdown` or end of input. Returns the exit code.
pub fn run(mut input: impl Read + Send + 'static, mut output: impl Write) -> i32 {
    // Input is read on a thread of its own, so the loop can wake for a timer that is due.
    let (sender, inbox) = channel();
    // What the loop has taken off this thread's hands. The reader goes on reading whatever
    // happens -- a host that stops reading its own input gets a pipe full, and then Yavin's
    // writer gives up on it and ends it, which is worse than anything this bound prevents --
    // so the bound is kept by shedding what can be afforded, not by waiting (HOST-3.3).
    let taken = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let taken_bytes = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handled = taken.clone();
    let handled_bytes = taken_bytes.clone();
    std::thread::spawn(move || {
        use std::sync::atomic::Ordering::Relaxed;
        let mut reader = FrameReader::default();
        let mut buffer = vec![0u8; 64 * 1024];
        let mut sent = 0usize;
        let mut sent_bytes = 0usize;
        loop {
            let next = match input.read(&mut buffer) {
                Ok(0) | Err(_) => Input::End,
                Ok(count) => match reader.push(&buffer[..count]) {
                    Ok(messages) => Input::Messages(messages),
                    // The stream cannot be resynchronized: the host ends, and Yavin sees it end.
                    Err(_) => Input::Broken,
                },
            };
            let next = match next {
                Input::Messages(messages) => {
                    let (kept, shed) = bound(
                        messages,
                        sent.saturating_sub(handled.load(Relaxed)),
                        sent_bytes.saturating_sub(handled_bytes.load(Relaxed)),
                    );
                    sent += kept.len();
                    sent_bytes += kept.iter().map(String::len).sum::<usize>();
                    if !shed.nothing() && sender.send(Input::Shed(shed)).is_err() {
                        return;
                    }
                    Input::Messages(kept)
                }
                other => other,
            };
            let last = !matches!(next, Input::Messages(_));
            if sender.send(next).is_err() || last {
                return;
            }
        }
    });
    let mut identity: Option<Identity> = None;
    let mut extensions: HashMap<String, ExtensionRuntime> = HashMap::new();
    let watchdog = watchdog::Watchdog::start();
    loop {
        let due = extensions
            .values()
            .filter_map(ExtensionRuntime::next_due)
            .min();
        let next = match due {
            Some(due) => inbox.recv_timeout(due.saturating_duration_since(Instant::now())),
            None => inbox.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        let messages = match next {
            Ok(Input::Messages(messages)) => {
                use std::sync::atomic::Ordering::Relaxed;
                taken.fetch_add(messages.len(), Relaxed);
                taken_bytes.fetch_add(messages.iter().map(String::len).sum::<usize>(), Relaxed);
                messages
            }
            Ok(Input::Shed(shed)) => {
                // One line for the episode, not one per frame: a flood reported frame by frame
                // is a second flood. The answers go out whatever happens to the line.
                for answer in &shed.answers {
                    write(&mut output, answer);
                }
                write(
                    &mut output,
                    &json!({"type": "log", "level": "warn", "text": format!(
                        "The host had more waiting than it will hold: {} events were dropped and {} requests refused.",
                        shed.events, shed.requests,
                    )}),
                );
                continue;
            }
            Ok(Input::End) | Err(RecvTimeoutError::Disconnected) => return 0,
            Ok(Input::Broken) => return 2,
            Err(RecvTimeoutError::Timeout) => {
                if let Some(host) = identity.as_ref() {
                    serve_timers(&mut extensions, host, &watchdog, &mut output);
                    pump(&mut extensions, host, &watchdog, &mut output);
                }
                continue;
            }
        };
        // Parsed once, then served a turn at a time per extension (HOST-3.1) rather than
        // strictly as they arrived, so one extension's backlog does not hold the others.
        let batch = round_robin(messages.iter().map(|text| protocol::parse(text)).collect());
        // When the timers were last looked at. A batch can take far longer than the interval an
        // extension asked for, so the loop comes back to them part-way through rather than only
        // at the end.
        let mut turn = Instant::now();
        for inbound in batch {
            let inbound = match inbound {
                Ok(inbound) => inbound,
                Err(reason) => {
                    write(
                        &mut output,
                        &json!({"type": "error", "error": {"code": "MalformedMessage", "message": reason}}),
                    );
                    continue;
                }
            };
            match inbound {
                Inbound::Init {
                    workspace_id,
                    generation,
                    workspace_folder,
                    api_version,
                    limits,
                } => {
                    if identity.is_some() {
                        write(
                            &mut output,
                            &json!({"type": "error", "error": {"code": "AlreadyInitialized", "message": "init was sent twice"}}),
                        );
                        continue;
                    }
                    identity = Some(Identity {
                        workspace_id,
                        generation,
                        workspace_folder,
                        api_version,
                        limits,
                    });
                    write(&mut output, &json!({"type": "ready"}));
                }
                Inbound::Shutdown => return 0,
                Inbound::ToExtension {
                    workspace_id,
                    generation,
                    extension_id,
                    kind,
                    message,
                } => {
                    let Some(host) = identity.as_ref() else {
                        write(
                            &mut output,
                            &json!({"type": "error", "error": {"code": "NotInitialized", "message": "init comes first"}}),
                        );
                        continue;
                    };
                    // A message for another workspace or an earlier host is never applied.
                    if workspace_id != host.workspace_id || generation != host.generation {
                        write(
                            &mut output,
                            &json!({"type": "error", "extensionId": extension_id, "error": {"code": "StaleGeneration", "message": "This message is for another workspace or host generation."}}),
                        );
                        continue;
                    }
                    // The load this message belongs to, if Yavin named one (EXT-4.3). Echoed back
                    // on the answers to it, so an answer to a load that has been superseded can
                    // be told from an answer to the one in hand. The host does not read it and
                    // does not mind its absence: it is Yavin's own bookkeeping, carried.
                    let load_token = message.get("loadToken").cloned();
                    let stamp = |mut message: Value| {
                        if let Some(object) = message.as_object_mut() {
                            object.insert("extensionId".into(), json!(extension_id));
                            object.insert("workspaceId".into(), json!(host.workspace_id));
                            object.insert("hostGeneration".into(), json!(host.generation));
                            if let Some(token) = &load_token {
                                object.insert("loadToken".into(), token.clone());
                            }
                        }
                        message
                    };
                    match kind.as_str() {
                        "load" => {
                            let code = message.get("code").and_then(Value::as_str).unwrap_or("");
                            let extension_path = message
                                .get("extensionPath")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            let vscode = match (
                                message.get("modules"),
                                message.get("vscode"),
                                message.get("main").and_then(Value::as_str),
                            ) {
                                (Some(modules), Some(runtime), Some(main))
                                    if modules.is_object() && runtime.is_object() =>
                                {
                                    Some(VscodeCode {
                                        modules,
                                        runtime,
                                        main,
                                    })
                                }
                                _ => None,
                            };
                            watchdog
                                .enter(host.limits.load_ms, || format!("Loading {extension_id}"));
                            let created = ExtensionRuntime::load(
                                &extension_id,
                                &host.workspace_id,
                                host.generation,
                                host.workspace_folder.as_deref(),
                                extension_path.as_deref(),
                                &host.api_version,
                                code,
                                vscode,
                                &host.limits,
                            );
                            watchdog.leave();
                            match created {
                                Ok((runtime, sent)) => {
                                    for outgoing in sent {
                                        write(&mut output, &stamp(outgoing));
                                    }
                                    extensions.insert(extension_id.clone(), runtime);
                                    write(&mut output, &stamp(json!({"type": "loaded"})));
                                }
                                Err(error) => write(
                                    &mut output,
                                    &stamp(json!({"type": "error", "error": error})),
                                ),
                            }
                        }
                        "unload" => {
                            extensions.remove(&extension_id);
                            write(&mut output, &stamp(json!({"type": "unloaded"})));
                        }
                        _ => {
                            let Some(runtime) = extensions.get_mut(&extension_id) else {
                                // A request needs an answer: Yavin's waiting caller is told.
                                let request_id = message.get("requestId").cloned();
                                write(
                                    &mut output,
                                    &stamp(
                                        json!({"type": "response", "requestId": request_id, "ok": false, "error": {"code": "NotLoaded", "message": "The extension is not loaded in this host."}}),
                                    ),
                                );
                                continue;
                            };
                            watchdog.enter(host.limits.call_ms, || {
                                format!("A call into {extension_id}")
                            });
                            let sent = runtime.deliver(&message, &host.limits);
                            watchdog.leave();
                            for outgoing in sent {
                                write(&mut output, &stamp(outgoing));
                            }
                        }
                    }
                }
            }
            // The slice: long enough into this batch that a timer is owed attention (HOST-3.1).
            if turn.elapsed() >= TIMER_SLICE {
                if let Some(host) = identity.as_ref() {
                    serve_timers(&mut extensions, host, &watchdog, &mut output);
                }
                turn = Instant::now();
            }
        }
        // What the messages set going in workers, and the timers that came due while they were
        // being served (HOST-3.1): the loop is about to block on the inbox again, and a timer
        // that fell due during the batch should not wait for the inbox to fall quiet.
        if let Some(host) = identity.as_ref() {
            serve_timers(&mut extensions, host, &watchdog, &mut output);
            pump(&mut extensions, host, &watchdog, &mut output);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(i: usize) -> String {
        json!({"type": "event", "extensionId": "acme.probe", "event": "documents.change", "payload": i})
            .to_string()
    }
    fn request(i: usize) -> String {
        json!({"type": "request", "extensionId": "acme.probe", "requestId": format!("r{i}"), "method": "activate"})
            .to_string()
    }

    /// HOST-3.3: what the inbox keeps when more arrives than it will hold.
    #[test]
    fn events_stop_at_the_reserve_and_everything_else_may_use_it() {
        // Nothing waiting: everything is kept.
        let (kept, shed) = bound((0..100).map(event).collect(), 0, 0);
        assert_eq!(kept.len(), 100);
        assert_eq!(shed, Shed::default());

        // Full to the reserve: an event is shed, and a request is not.
        let at_reserve = MAX_INBOX_MESSAGES - RESERVED_INBOX_MESSAGES;
        let (kept, shed) = bound(vec![event(1), request(1)], at_reserve, 0);
        assert_eq!(shed.events, 1, "the event stops at the reserve");
        assert_eq!(shed.requests, 0);
        assert_eq!(kept, vec![request(1)], "the request goes into the reserve");

        // Full to the brim: the request is refused, and answered.
        let (kept, shed) = bound(vec![request(2)], MAX_INBOX_MESSAGES, 0);
        assert!(kept.is_empty());
        assert_eq!(shed.requests, 1);
        assert_eq!(shed.answers[0]["requestId"], "r2");
        assert_eq!(shed.answers[0]["ok"], false);
        assert_eq!(shed.answers[0]["error"]["code"], "HostBusy");
        assert_eq!(
            shed.answers[0]["extensionId"], "acme.probe",
            "answered to the extension it was for"
        );
    }

    /// Nothing that something is waiting on, or that the session depends on, is ever shed --
    /// however full the inbox is.
    #[test]
    fn a_load_a_shutdown_and_an_answer_are_never_shed() {
        let keepers = [
            json!({"type": "init", "workspaceId": "w"}).to_string(),
            json!({"type": "load", "extensionId": "acme.probe", "code": "0"}).to_string(),
            json!({"type": "unload", "extensionId": "acme.probe"}).to_string(),
            json!({"type": "shutdown"}).to_string(),
            json!({"type": "response", "requestId": "h1", "ok": true, "result": null}).to_string(),
            // Too broken to say what it is: kept, because the loop's own refusal is what tells
            // Yavin its stream has gone wrong.
            "{not json".to_string(),
            // A request with no id: nobody is waiting on an answer, so the loop refuses it.
            json!({"type": "request", "method": "activate"}).to_string(),
        ];
        let (kept, shed) = bound(
            keepers.to_vec(),
            MAX_INBOX_MESSAGES * 2,
            MAX_INBOX_BYTES * 2,
        );
        assert_eq!(kept, keepers.to_vec(), "every one of them kept");
        assert!(shed.nothing(), "{shed:?}");
    }

    /// The byte bound bites as well as the frame bound: a thousand frames of a megabyte are not
    /// a thousand frames of a byte, which is the lesson `MAX_OUTGOING_BYTES` already carries.
    #[test]
    fn the_bound_is_bytes_as_well_as_frames() {
        let big = json!({"type": "event", "extensionId": "acme.probe", "payload": "x".repeat(2 * 1024 * 1024)})
            .to_string();
        let (kept, shed) = bound(
            vec![big.clone(), big],
            0,
            MAX_INBOX_BYTES - RESERVED_INBOX_BYTES,
        );
        assert!(kept.is_empty(), "both are over the byte reserve");
        assert_eq!(shed.events, 2);

        // And the brim is in bytes too: one frame of two megabytes arriving on a nearly full
        // inbox is refused on its size, with four thousand frames of room left over.
        let call = json!({"type": "request", "extensionId": "acme.probe", "requestId": "fat",
                          "method": "documents.put", "params": "x".repeat(2 * 1024 * 1024)})
        .to_string();
        let (kept, shed) = bound(vec![call], 4096, MAX_INBOX_BYTES - 1024);
        assert!(kept.is_empty(), "there are frames to spare and no bytes");
        assert_eq!(shed.requests, 1);
        assert_eq!(shed.answers[0]["requestId"], "fat");
    }

    /// HOST-2.2: a replacement for an oversized frame is itself always sendable.
    ///
    /// The one part of it that comes from the frame being replaced is the `requestId`, so a
    /// caller that invented a megabyte-long id would otherwise produce a replacement as
    /// unsendable as the frame it stands in for -- and then nothing at all would be sent, which
    /// is the failure this whole flow exists to end.
    #[test]
    fn no_replacement_is_itself_too_large_to_send() {
        let huge = "i".repeat(4 * MAX_MESSAGE);
        for kind in [
            "response", "log", "event", "ready", "loaded", "unloaded", "",
        ] {
            let oversized = json!({
                "type": kind,
                "requestId": &huge,
                "extensionId": "acme.probe",
                "workspaceId": "file://c:/work",
                "hostGeneration": 3,
                "text": &huge,
            });
            let replacement = replacement_for(&oversized, oversized.to_string().len());
            let length = replacement.to_string().len();
            assert!(
                length <= MAX_MESSAGE,
                "the replacement for a {kind} frame is {length} bytes"
            );
            // And it is still the kind of frame something was waiting on.
            match kind {
                "response" => {
                    assert_eq!(replacement["type"], "response");
                    assert_eq!(replacement["ok"], false);
                    assert_eq!(
                        replacement["requestId"].as_str().map(str::len),
                        Some(MAX_ECHOED_ID)
                    );
                }
                "log" | "event" => assert_eq!(replacement["type"], "log"),
                _ => assert_eq!(replacement["type"], "error"),
            }
            assert_eq!(
                replacement["error"]["code"]
                    .as_str()
                    .or(replacement["level"].as_str()),
                Some(if kind == "log" || kind == "event" {
                    "warn"
                } else {
                    "MessageTooLarge"
                })
            );
            // The identity every frame from the host carries is kept, whatever the kind.
            assert_eq!(replacement["extensionId"], "acme.probe");
            assert_eq!(replacement["hostGeneration"], 3);
        }
    }

    /// A frame of exactly the limit is sent, and one byte over is replaced: the boundary is
    /// where it is said to be.
    #[test]
    fn the_limit_is_the_limit_and_not_one_byte_either_side() {
        let mut sent = Vec::new();
        // `{"type":"log","text":"…"}` -- the padding makes the whole frame exactly the limit.
        let shell = json!({"type": "log", "text": ""}).to_string().len();
        let at_limit = json!({"type": "log", "text": "a".repeat(MAX_MESSAGE - shell)});
        assert_eq!(at_limit.to_string().len(), MAX_MESSAGE);
        write(&mut sent, &at_limit);
        assert!(
            sent.len() > MAX_MESSAGE,
            "it went out whole, header and all: {} bytes",
            sent.len()
        );

        let mut replaced = Vec::new();
        let over = json!({"type": "log", "text": "a".repeat(MAX_MESSAGE - shell + 1)});
        assert_eq!(over.to_string().len(), MAX_MESSAGE + 1);
        write(&mut replaced, &over);
        assert!(
            replaced.len() < 1024,
            "one byte over and what went out is the replacement: {} bytes",
            replaced.len()
        );
    }
}
