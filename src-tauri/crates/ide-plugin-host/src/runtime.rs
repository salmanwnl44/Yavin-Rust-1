//! One extension in the host: its own QuickJS runtime and context, the bootstrap API, and the
//! one function out (`__yavin_send`), with a deadline on every entry and a memory limit.
//!
//! **Timers** (EXT-25): `setTimeout` and `setInterval` are kept here, not in the script -- at most
//! `MAX_TIMERS` per extension, an interval at least `MIN_INTERVAL_MS` -- and fire as entries of
//! their own (`fire_due`), under the same deadline as any message. Nothing waits in the script.

use crate::protocol::{from_extension, HostLimits, MAX_MESSAGE};
use crate::worker::{FromWorker, Worker, WorkerRequest, WorkerRequests};
use rquickjs::{Context, Ctx, Function, Persistent, Runtime};
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;
use std::time::{Duration, Instant};

const BOOTSTRAP: &str = include_str!("bootstrap.js");
/// The VS Code compatibility layer (EXT-25), part of the bootstrap: used only by an extension
/// Yavin loads as a VS Code extension.
const VSCODE: &str = include_str!("vscode.js");
/// The Web platform globals and the Intl subset the layer installs (EXT-28).
const WEB: &str = include_str!("web.js");
const INTL: &str = include_str!("intl.js");
/// The most random bytes one call may ask for (Web Crypto's `getRandomValues` limit).
pub const MAX_RANDOM: usize = 65_536;
/// The most unhandled promise rejections said after one entry (the rest are counted).
const MAX_REJECTIONS: usize = 10;
/// The deepest stack one extension's script may use (its thread has far more, `main.rs`).
pub const MAX_STACK: usize = 8 * 1024 * 1024;
/// The most timers one extension may have waiting.
pub const MAX_TIMERS: usize = 1000;
/// The shortest repeat of an interval.
pub const MIN_INTERVAL_MS: u64 = 10;
/// The longest delay a timer may have (as a browser's: about 24.8 days).
const MAX_DELAY_MS: f64 = 2_147_483_647.0;

struct Timer {
    due: Instant,
    every: Option<Duration>,
}
/// Messages one extension may send in answer to one entry: a loop that sends forever is cut off.
const MAX_OUTGOING: usize = 1000;
/// Bytes one extension may have waiting to be sent in answer to one entry.
///
/// A thousand messages is a thousand of whatever size they are, and these are Rust's bytes,
/// outside the memory the JavaScript runtime accounts for. What is kept is the text as it
/// arrived, so what is counted here is what will be written.
const MAX_OUTGOING_BYTES: usize = 16 * 1024 * 1024;

/// Slots, and bytes, of the budgets above that only a protocol frame may take.
///
/// A flood of logs and the answer that follows them go into one queue, and the answer is the one
/// something is waiting on: a promise that never settles is a hang, where a log that never
/// arrives is only a log that never arrives. So the last tenth of the slots, and the last
/// mebibyte, are not a log's to spend. A reservation rather than a second queue, because one
/// queue is what keeps a log and the answer after it in the order the extension wrote them.
const RESERVED_SLOTS: usize = MAX_OUTGOING / 10;
const RESERVED_BYTES: usize = 1024 * 1024;
/// What a replacement frame is charged against the step's byte budget. Generous on purpose: the
/// real ones are a few hundred bytes, and over-charging a frame that stands in for an oversized
/// one cannot let the budget be exceeded, while under-charging could.
const REPLACEMENT_BYTES: usize = 4096;

/// How many frames are parsed after even the reserve is spent, to recover the `requestId` of a
/// request that has to be answered rather than dropped.
///
/// Bounded, because parsing is the cost a frame over the budget is meant not to incur: past
/// this, a frame costs its own length and no more, as every frame over the budget used to.
const MAX_REFUSALS: usize = MAX_OUTGOING;

/// Text an extension wrote that is not JSON: how many, and the first of them.
#[derive(Default)]
struct Unparseable {
    count: usize,
    /// Its length, and its first characters, for the one line that says so.
    first: Option<(usize, String)>,
}

/// Whether a frame is one something is waiting on: an answer to a request the IDE made, or a
/// request of the extension's own whose answer it is awaiting. A `log` or an `event` is nobody's
/// answer, and is sent when there is room for it.
fn is_protocol(frame: &Value) -> bool {
    match frame.get("type").and_then(Value::as_str) {
        Some("response") => true,
        Some("request") => frame.get("requestId").is_some(),
        _ => false,
    }
}

/// The `requestId` of a request whose answer the extension is awaiting, if this is one.
fn request_id(frame: &Value) -> Option<String> {
    if frame.get("type").and_then(Value::as_str) != Some("request") {
        return None;
    }
    frame
        .get("requestId")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// Fields drop in order: what lives in the runtime (the saved function, the context) before
/// the runtime itself -- QuickJS refuses to free a runtime with objects still held.
pub struct ExtensionRuntime {
    receive: Persistent<Function<'static>>,
    context: Context,
    runtime: Runtime,
    deadline: Rc<Cell<Option<Instant>>>,
    outbox: Rc<RefCell<Vec<Value>>>,
    /// Bytes waiting in `outbox`, as they arrived (`MAX_OUTGOING_BYTES`).
    outgoing: Rc<Cell<usize>>,
    /// Best-effort frames -- logs and events -- the budget had no room for, counted: the
    /// extension is told how many rather than left to wonder which of its logs it is missing.
    dropped: Rc<Cell<usize>>,
    /// What it wrote that is not JSON. There is no `requestId` to be had from text that cannot
    /// be parsed, so saying so is all that can be done.
    unparseable: Rc<RefCell<Unparseable>>,
    /// Requests the budget had no room for: each is answered with an error on the next turn.
    /// A request that is simply dropped leaves a promise inside the extension that nothing will
    /// ever settle, which is a hang and not a lost message.
    refused: Rc<RefCell<VecDeque<String>>>,
    /// Requests of the extension's own refused for being over `MAX_MESSAGE`, by id: a separate
    /// queue from `refused` so each is answered with the reason that is actually true of it.
    too_large: Rc<RefCell<VecDeque<String>>>,
    timers: Rc<RefCell<BTreeMap<u32, Timer>>>,
    /// Whether the last drain stopped with jobs still pending (HOST-3.2).
    ///
    /// Set when the drain ends at its hundred-thousand-job cap or at the call deadline, so the
    /// loop knows to come back for the rest. A cached flag rather than asking the engine in
    /// `next_due`: that is called for every runtime on every turn of the loop, and this only
    /// changes when a drain runs.
    more_jobs: Cell<bool>,
    /// Promises rejected with no handler yet (EXT-28), and why: said after the entry's jobs.
    rejected: Rejected,
    /// Its workers (EXT-32, `worker.rs`): what it asked of them, and those running.
    requests: Rc<RefCell<WorkerRequests>>,
    workers: BTreeMap<u32, Worker>,
    /// What it is to hear of its workers ending, not yet given it.
    notices: VecDeque<Value>,
    /// The worker served last, so each is served in turn.
    turn: u32,
}

type Rejected = Rc<RefCell<Vec<(Persistent<rquickjs::Value<'static>>, String)>>>;

impl Drop for ExtensionRuntime {
    fn drop(&mut self) {
        // The saved promises are released while their runtime is still alive.
        self.rejected.borrow_mut().clear();
    }
}

/// What a VS Code extension is loaded with (EXT-25): the modules its code may `require` (JSON:
/// path → source), the compatibility layer's mapping, and its entry point's path.
pub struct VscodeCode<'a> {
    pub modules: &'a Value,
    pub runtime: &'a Value,
    pub main: &'a str,
}

fn error(code: &str, message: impl Into<String>) -> Value {
    json!({"code": code, "message": message.into()})
}

/// What QuickJS threw, as text (the exception is taken from the context).
fn thrown(ctx: &Ctx<'_>, error: rquickjs::Error) -> String {
    thrown_with_stack(ctx, error).0
}

/// What QuickJS threw, and where (its first stack lines, EXT-25: why a load failed, for the
/// extension's page and the benchmark).
fn thrown_with_stack(ctx: &Ctx<'_>, error: rquickjs::Error) -> (String, Option<String>) {
    if let rquickjs::Error::Exception = error {
        let value = ctx.catch();
        if let Some(object) = value.as_object() {
            let message: Option<String> = object.get("message").ok();
            let stack: Option<String> = object.get("stack").ok();
            let stack = stack.map(|s| {
                s.lines().take(6).collect::<Vec<_>>().join(
                    "
",
                )
            });
            if let Some(message) = message {
                return (message, stack);
            }
        }
        if let Some(text) = value.as_string().and_then(|s| s.to_string().ok()) {
            return (text, None);
        }
        return (
            "an exception (or the call ran out of time or memory)".into(),
            None,
        );
    }
    (error.to_string(), None)
}

impl ExtensionRuntime {
    /// A runtime with the API, and the extension's code evaluated in it (not yet activated).
    #[allow(clippy::too_many_arguments)]
    pub fn load(
        extension_id: &str,
        workspace_id: &str,
        generation: u64,
        workspace_folder: Option<&str>,
        extension_path: Option<&str>,
        api_version: &str,
        code: &str,
        vscode: Option<VscodeCode<'_>>,
        limits: &HostLimits,
    ) -> Result<(ExtensionRuntime, Vec<Value>), Value> {
        let runtime = Runtime::new().map_err(|e| error("HostFailed", e.to_string()))?;
        runtime.set_memory_limit(limits.memory_bytes);
        runtime.set_max_stack_size(MAX_STACK);
        let deadline: Rc<Cell<Option<Instant>>> = Rc::new(Cell::new(None));
        let watched = deadline.clone();
        runtime.set_interrupt_handler(Some(Box::new(move || {
            watched.get().is_some_and(|until| Instant::now() > until)
        })));
        let context = Context::full(&runtime).map_err(|e| error("HostFailed", e.to_string()))?;
        // A rejection with no handler is noted; one handled later (in the same entry) is let go.
        let rejected: Rejected = Rc::new(RefCell::new(Vec::new()));
        let tracked = rejected.clone();
        runtime.set_host_promise_rejection_tracker(Some(Box::new(
            move |ctx, promise, reason, handled| {
                if handled {
                    // Restoring a saved promise is Rust's own work: no extension code runs, so
                    // the list can be held while it happens.
                    if let Ok(mut list) = tracked.try_borrow_mut() {
                        list.retain(|(saved, _)| {
                            saved
                                .clone()
                                .restore(&ctx)
                                .map(|p| p != promise)
                                .unwrap_or(false)
                        });
                    }
                    return;
                }
                // Reading what a promise was rejected with runs the extension's own getters,
                // and those can reject another promise -- which brings the tracker back in
                // here. So nothing is held while it happens: there is room, then the reason is
                // read, then the list is taken again to add to it. A list that cannot be taken
                // means the tracker is somehow inside itself, and then the rejection is let go
                // rather than the whole host brought down with it.
                let room = tracked
                    .try_borrow()
                    .is_ok_and(|list| list.len() <= MAX_REJECTIONS * 10);
                if !room {
                    return;
                }
                let said = describe(&reason);
                let saved = Persistent::save(&ctx, promise);
                if let Ok(mut list) = tracked.try_borrow_mut() {
                    if list.len() <= MAX_REJECTIONS * 10 {
                        list.push((saved, said));
                    }
                }
            },
        )));
        let outbox: Rc<RefCell<Vec<Value>>> = Rc::new(RefCell::new(Vec::new()));
        // What the outbox holds, in bytes of the text it came as, kept as it goes in: putting a
        // message there costs the same whether the queue is empty or nearly full.
        let outgoing: Rc<Cell<usize>> = Rc::new(Cell::new(0));
        let dropped: Rc<Cell<usize>> = Rc::new(Cell::new(0));
        let unparseable: Rc<RefCell<Unparseable>> = Rc::new(RefCell::new(Unparseable::default()));
        let refused: Rc<RefCell<VecDeque<String>>> = Rc::new(RefCell::new(VecDeque::new()));
        let too_large: Rc<RefCell<VecDeque<String>>> = Rc::new(RefCell::new(VecDeque::new()));
        let init = json!({
            "extensionId": extension_id,
            "workspaceId": workspace_id,
            "hostGeneration": generation,
            "workspaceFolder": workspace_folder,
            "extensionPath": extension_path,
            "apiVersion": api_version,
            "runtime": if vscode.is_some() { "vscode" } else { "yavin" },
            // HOST-2.3: how long a call to Yavin may go unanswered. The glue holds the waiting
            // calls, so the glue is where the deadline has to be applied.
            "answerMs": limits.answer_ms,
        });
        let bootstrap = BOOTSTRAP
            .replace("/*__YAVIN_VSCODE__*/", &format!("{WEB}\n{INTL}\n{VSCODE}"))
            .replace("__YAVIN_INIT__", &init.to_string());
        let timers: Rc<RefCell<BTreeMap<u32, Timer>>> = Rc::new(RefCell::new(BTreeMap::new()));
        let requests: Rc<RefCell<WorkerRequests>> =
            Rc::new(RefCell::new(WorkerRequests::default()));
        deadline.set(Some(Instant::now() + Duration::from_millis(limits.load_ms)));
        let loaded = context.with(|ctx| -> Result<Persistent<Function<'static>>, Value> {
            let sink = outbox.clone();
            let waiting = outgoing.clone();
            let counted = dropped.clone();
            let not_json = unparseable.clone();
            let turned_away = refused.clone();
            let oversized = too_large.clone();
            let send = Function::new(ctx.clone(), move |text: String| {
                let length = text.len();
                let mut queue = sink.borrow_mut();
                // One frame over the whole-message limit cannot be sent however much room is
                // left, so it is settled here rather than at the write: here the request's id is
                // still to hand, and answering it is what keeps the extension's promise from
                // waiting for ever (HOST-2.2). Parsed, and only this one is -- it is a single
                // frame and what it was decides who is owed an answer for it.
                if length > MAX_MESSAGE {
                    let frame = serde_json::from_str::<Value>(&text).ok();
                    let kind = frame
                        .as_ref()
                        .and_then(|frame| frame.get("type"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let id = frame
                        .as_ref()
                        .and_then(|frame| frame.get("requestId"))
                        .and_then(Value::as_str);
                    match (kind, id) {
                        // The extension awaits this one: it is answered where it waits.
                        ("request", Some(id)) => {
                            let mut ids = oversized.borrow_mut();
                            if ids.len() < MAX_REFUSALS {
                                ids.push_back(id.to_string());
                                return;
                            }
                        }
                        // Yavin awaits this one, and knows it only by its id. A short answer
                        // carrying that id goes out in the oversized one's place, because the
                        // alternative is a caller over there waiting out its ten seconds for a
                        // result that was computed and never sent.
                        ("response", Some(id)) => {
                            waiting.set(waiting.get() + REPLACEMENT_BYTES);
                            queue.push(json!({
                                "type": "response",
                                "requestId": id,
                                "ok": false,
                                "error": error(
                                    "MessageTooLarge",
                                    format!("The answer was {length} bytes, over the {MAX_MESSAGE}-byte limit for one message, and was not sent."),
                                ),
                            }));
                            return;
                        }
                        _ => {}
                    }
                    // A log, an event, or a frame too broken to say what it was: nobody is
                    // waiting on it, and the step's own count says one was not sent.
                    counted.set(counted.get() + 1);
                    return;
                }
                // Measured before anything is parsed, as it always was: a message over the whole
                // budget costs its own length and no more, never a parsed copy of itself.
                if queue.len() >= MAX_OUTGOING || waiting.get() + length > MAX_OUTGOING_BYTES {
                    // Even the reserve is gone. A request still has to be answered -- a dropped
                    // one leaves the extension awaiting a promise nothing will settle -- so its
                    // id is read out of it, for a bounded number of frames and no more.
                    let mut ids = turned_away.borrow_mut();
                    if ids.len() < MAX_REFUSALS {
                        if let Some(id) = serde_json::from_str::<Value>(&text)
                            .ok()
                            .as_ref()
                            .and_then(request_id)
                        {
                            ids.push_back(id);
                            return;
                        }
                    }
                    counted.set(counted.get() + 1);
                    return;
                }
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    let mut broken = not_json.borrow_mut();
                    broken.count += 1;
                    broken
                        .first
                        .get_or_insert_with(|| (length, text.chars().take(80).collect()));
                    return;
                };
                // Screened here, where what is written is certainly the extension's own: the
                // host's own frames go into the same outbox and are not an extension's to
                // make, nor to be judged by this rule.
                let value = from_extension(value);
                // A log or an event stops at the reserve, which is kept for the answers this
                // step owes. A response, or a request awaiting one, goes on to the last slot.
                if !is_protocol(&value)
                    && (queue.len() + RESERVED_SLOTS >= MAX_OUTGOING
                        || waiting.get() + length + RESERVED_BYTES > MAX_OUTGOING_BYTES)
                {
                    counted.set(counted.get() + 1);
                    return;
                }
                waiting.set(waiting.get() + length);
                queue.push(value);
            })
            .map_err(|e| error("HostFailed", e.to_string()))?;
            ctx.globals()
                .set("__yavin_send", send)
                .map_err(|e| error("HostFailed", e.to_string()))?;
            let waiting = timers.clone();
            let set_timer =
                Function::new(ctx.clone(), move |id: u32, ms: f64, repeat: bool| -> bool {
                    let mut waiting = waiting.borrow_mut();
                    if waiting.len() >= MAX_TIMERS && !waiting.contains_key(&id) {
                        return false;
                    }
                    let ms = if ms.is_finite() {
                        ms.clamp(0.0, MAX_DELAY_MS)
                    } else {
                        0.0
                    } as u64;
                    let every = repeat.then(|| Duration::from_millis(ms.max(MIN_INTERVAL_MS)));
                    let delay = every.unwrap_or(Duration::from_millis(ms));
                    waiting.insert(
                        id,
                        Timer {
                            due: Instant::now() + delay,
                            every,
                        },
                    );
                    true
                })
                .map_err(|e| error("HostFailed", e.to_string()))?;
            let cleared = timers.clone();
            let clear_timer = Function::new(ctx.clone(), move |id: u32| {
                cleared.borrow_mut().remove(&id);
            })
            .map_err(|e| error("HostFailed", e.to_string()))?;
            ctx.globals()
                .set("__yavin_timer", set_timer)
                .map_err(|e| error("HostFailed", e.to_string()))?;
            ctx.globals()
                .set("__yavin_untimer", clear_timer)
                .map_err(|e| error("HostFailed", e.to_string()))?;
            // Random bytes from the operating system (EXT-28: `crypto`), as hex; nothing if
            // more are asked for than one call may have, or if the system's source fails.
            let random = Function::new(ctx.clone(), |n: u32| -> Option<String> {
                let n = n as usize;
                if n > MAX_RANDOM {
                    return None;
                }
                let mut bytes = vec![0u8; n];
                getrandom::fill(&mut bytes).ok()?;
                Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
            })
            .map_err(|e| error("HostFailed", e.to_string()))?;
            ctx.globals()
                .set("__yavin_random", random)
                .map_err(|e| error("HostFailed", e.to_string()))?;
            // EXT-32: its workers -- asked for here, done by the host between entries
            // (`pump_step`); each answers why not, or nothing.
            let asked = requests.clone();
            let start_worker = Function::new(
                ctx.clone(),
                move |id: u32, source: String, url: String, name: String| -> Option<String> {
                    asked.borrow_mut().start(id, source, url, name)
                },
            )
            .map_err(|e| error("HostFailed", e.to_string()))?;
            let asked = requests.clone();
            let post_worker = Function::new(
                ctx.clone(),
                move |id: u32, data: String| -> Option<String> {
                    asked.borrow_mut().post(id, data)
                },
            )
            .map_err(|e| error("HostFailed", e.to_string()))?;
            let asked = requests.clone();
            let end_worker = Function::new(ctx.clone(), move |id: u32| {
                asked.borrow_mut().end(id);
            })
            .map_err(|e| error("HostFailed", e.to_string()))?;
            for (name, function) in [
                ("__yavin_worker_start", start_worker),
                ("__yavin_worker_post", post_worker),
                ("__yavin_worker_end", end_worker),
            ] {
                ctx.globals()
                    .set(name, function)
                    .map_err(|e| error("HostFailed", e.to_string()))?;
            }
            ctx.eval::<(), _>(bootstrap.as_str())
                .map_err(|e| error("HostFailed", thrown(&ctx, e)))?;
            // Taken now, before the extension's code runs: it cannot replace them.
            let receive: Function = ctx
                .globals()
                .get("__yavin_receive")
                .map_err(|e| error("HostFailed", e.to_string()))?;
            let load: Function = ctx
                .globals()
                .get("__yavin_load")
                .map_err(|e| error("HostFailed", e.to_string()))?;
            let (modules, runtime, main) = match &vscode {
                Some(v) => (
                    v.modules.to_string(),
                    v.runtime.to_string(),
                    v.main.to_string(),
                ),
                None => ("null".into(), "null".into(), String::new()),
            };
            load.call::<_, ()>((code, modules, runtime, main))
                .map_err(|e| {
                    let (message, stack) = thrown_with_stack(&ctx, e);
                    let mut failure = error("LoadFailed", message);
                    if let Some(stack) = stack {
                        failure["stack"] = json!(stack);
                    }
                    failure
                })?;
            Ok(Persistent::save(&ctx, receive))
        });
        deadline.set(None);
        let receive = loaded?;
        let mut runtime = ExtensionRuntime {
            receive,
            context,
            runtime,
            deadline,
            outbox,
            outgoing,
            dropped,
            unparseable,
            refused,
            too_large,
            timers,
            more_jobs: Cell::new(false),
            rejected,
            requests,
            workers: BTreeMap::new(),
            notices: VecDeque::new(),
            turn: 0,
        };
        let sent = runtime.drain(limits, false);
        Ok((runtime, sent))
    }

    /// Gives the extension one message and runs what it starts (its promise jobs) under the
    /// call deadline. Returns what it sent.
    pub fn deliver(&mut self, message: &Value, limits: &HostLimits) -> Vec<Value> {
        self.deadline
            .set(Some(Instant::now() + Duration::from_millis(limits.call_ms)));
        let text = message.to_string();
        let failed = self.context.with(|ctx| {
            let receive = self.receive.clone().restore(&ctx).ok()?;
            match receive.call::<_, ()>((text,)) {
                Ok(()) => None,
                Err(e) => Some(thrown(&ctx, e)),
            }
        });
        let mut sent = self.drain(limits, false);
        if let Some(reason) = failed {
            // The entry itself failed (a timeout, out of memory): a waiting request is answered.
            if let Some(request_id) = message
                .get("requestId")
                .filter(|_| message.get("type") == Some(&json!("request")))
            {
                sent.push(json!({"type": "response", "requestId": request_id, "ok": false, "error": error("ExtensionFailed", reason)}));
            } else {
                sent.push(json!({"type": "error", "error": error("ExtensionFailed", reason)}));
            }
        }
        self.deadline.set(None);
        sent
    }

    /// When it next has something to do: now, if its workers have (`pump_step`); else its or
    /// its workers' next timer, if one waits.
    pub fn next_due(&self) -> Option<Instant> {
        if self.has_worker_work() {
            return Some(Instant::now());
        }
        // Jobs left over from a truncated drain are due now (HOST-3.2): the loop gives itself a
        // zero timeout, takes the timeout branch and resumes the drain there. Without this a
        // chain of promises longer than the cap stopped dead and stayed stopped until something
        // unrelated arrived -- a chain of 250,000 `.then` links simply never finished, and the
        // extension waiting on it waited on the next message from Yavin, whenever that was.
        if self.more_jobs.get() {
            return Some(Instant::now());
        }
        let own = self.timers.borrow().values().map(|t| t.due).min();
        let theirs = self.workers.values().filter_map(Worker::next_due).min();
        match (own, theirs) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Its workers running now.
    pub fn worker_count(&self) -> usize {
        self.workers.len()
    }

    fn has_worker_work(&self) -> bool {
        !self.requests.borrow().queue.is_empty()
            || !self.notices.is_empty()
            || self
                .workers
                .values()
                .any(|w| !w.inbox.is_empty() || w.has_said())
    }

    /// Its workers in turn, starting after the one served last.
    fn in_turn(&self) -> Vec<u32> {
        let (after, upto): (Vec<u32>, Vec<u32>) =
            self.workers.keys().copied().partition(|id| *id > self.turn);
        after.into_iter().chain(upto).collect()
    }

    /// A worker ends (it failed, or could not start): gone, and its extension told.
    fn end_worker(&mut self, id: u32, reason: String) {
        self.workers.remove(&id);
        self.requests.borrow_mut().forget(id);
        self.notices.push_back(
            json!({"type": "worker", "id": id, "kind": "error", "text": reason, "ended": true}),
        );
    }

    /// One step of its workers' work (EXT-32), at most one entry into one runtime, so the host's
    /// watchdog sees each: requests first (in order; a start runs the worker's script), then what
    /// a worker said (given to the extension), then a message for a worker, then a worker's due
    /// timer -- each worker in turn. `capacity`: how many more workers the host may run. Returns
    /// what the extension sent meanwhile, or nothing when there was nothing to do.
    pub fn pump_step(&mut self, limits: &HostLimits, capacity: usize) -> Option<Vec<Value>> {
        loop {
            let request = self.requests.borrow_mut().queue.pop_front();
            let Some(request) = request else { break };
            match request {
                WorkerRequest::Post { id, data } => {
                    if let Some(worker) = self.workers.get_mut(&id) {
                        worker.inbox.push_back(data);
                    }
                }
                WorkerRequest::End { id } => {
                    self.workers.remove(&id);
                    self.requests.borrow_mut().forget(id);
                }
                WorkerRequest::Start {
                    id,
                    source,
                    url,
                    name,
                } => {
                    if !self.requests.borrow().known.contains(&id) {
                        continue;
                    }
                    let started = if capacity == 0 {
                        Err(format!(
                            "This host runs at most {} workers at once.",
                            crate::worker::MAX_HOST_WORKERS
                        ))
                    } else {
                        Worker::start(&source, &url, &name, limits)
                    };
                    match started {
                        Ok(worker) => {
                            self.workers.insert(id, worker);
                        }
                        Err(reason) => self.end_worker(id, reason),
                    }
                    return Some(Vec::new());
                }
            }
        }
        if let Some(notice) = self.notices.pop_front() {
            return Some(self.deliver(&notice, limits));
        }
        for id in self.in_turn() {
            let Some(worker) = self.workers.get_mut(&id) else {
                continue;
            };
            let name = worker.name.clone();
            let Some(said) = worker.take_said() else {
                continue;
            };
            self.turn = id;
            let event = |kind: &str, field: &str, text: String| json!({"type": "worker", "id": id, "kind": kind, field: text});
            return Some(match said {
                FromWorker::Message(data) => self.deliver(&event("message", "data", data), limits),
                FromWorker::Error(text) => self.deliver(&event("error", "text", text), limits),
                FromWorker::Log(level, text) => {
                    let level = if level == "warn" || level == "error" {
                        level
                    } else {
                        "info".into()
                    };
                    let who = if name.is_empty() {
                        "a worker".to_string()
                    } else {
                        format!("worker {name}")
                    };
                    vec![json!({"type": "log", "level": level, "text": format!("[{who}] {text}")})]
                }
                FromWorker::Close => {
                    self.workers.remove(&id);
                    self.requests.borrow_mut().forget(id);
                    Vec::new()
                }
            });
        }
        for id in self.in_turn() {
            let Some(worker) = self.workers.get_mut(&id) else {
                continue;
            };
            let Some(entered) = worker.take_message(limits) else {
                continue;
            };
            self.turn = id;
            self.requests.borrow_mut().delivered(id);
            if let Err(reason) = entered {
                self.end_worker(id, reason);
            }
            return Some(Vec::new());
        }
        let now = Instant::now();
        for id in self.in_turn() {
            let Some(worker) = self.workers.get_mut(&id) else {
                continue;
            };
            let Some(entered) = worker.fire_due(now, limits) else {
                continue;
            };
            self.turn = id;
            if let Err(reason) = entered {
                self.end_worker(id, reason);
            }
            return Some(Vec::new());
        }
        None
    }

    /// Fires its timers due by `now` (earliest first), each an entry of its own: an interval is
    /// due again a period later, a timeout is gone. Returns what it sent.
    /// Picks a truncated drain back up (HOST-3.2).
    ///
    /// Only the jobs: no callback is entered, nothing new is delivered. The drain sets its own
    /// deadline the way an entry does, so a chain that would run longer than `callMs` is
    /// interrupted each turn rather than run to the end inside one -- the cap and the deadline
    /// become slice boundaries, which is what they should always have been.
    pub fn resume(&mut self, limits: &HostLimits) -> Vec<Value> {
        self.deadline
            .set(Some(Instant::now() + Duration::from_millis(limits.call_ms)));
        let sent = self.drain(limits, true);
        self.deadline.set(None);
        sent
    }

    /// Whether a drain of its is owed the rest of its jobs (HOST-3.2).
    pub fn has_jobs_left(&self) -> bool {
        self.more_jobs.get()
    }

    pub fn fire_due(&mut self, now: Instant, limits: &HostLimits) -> Vec<Value> {
        // The earliest due timer, and only that one (HOST-1).
        //
        // This fired every due timer in one call, and the host arms its watchdog around the
        // call -- so three timers of an extension due in the same turn ran under one allowance
        // while each was given a fresh `callMs` deadline of its own. Three callbacks of 1.8s,
        // none of them interrupted because none was over its own 2s limit, came to 5.4s under
        // an allowance of 5s, and the watchdog ended the host. Every other extension in the
        // workspace stopped because one extension had three slow timers that were each legal.
        //
        // One per call makes the watchdog's unit the callback, which is the thing that has a
        // deadline. It also hands the loop back between callbacks, so the next turn can serve
        // another extension's message or timer before this extension's remaining ones -- the
        // time slice HOST-1.3 asks for, for free, rather than a budget counted by hand.
        //
        // It costs no delay: the loop waits until the earliest `next_due`, so with one still
        // due that wait is zero and the next turn comes round immediately.
        let due = self
            .timers
            .borrow()
            .iter()
            .filter(|(_, t)| t.due <= now)
            .map(|(id, t)| (t.due, *id))
            .min();
        let Some((_, id)) = due else {
            return Vec::new();
        };
        {
            let mut timers = self.timers.borrow_mut();
            let Some(timer) = timers.get_mut(&id) else {
                return Vec::new();
            };
            match timer.every {
                Some(every) => timer.due = now + every,
                None => {
                    timers.remove(&id);
                }
            }
        }
        self.deliver(&json!({"type": "timer", "id": id}), limits)
    }

    /// Runs pending promise jobs within the current deadline, then takes the outbox.
    /// `resumed` says this is the remainder of an earlier drain (HOST-3.2), not an entry's own.
    ///
    /// It changes one thing: what happens when the deadline bites. An *entry* that runs past it
    /// has a callback wedged, and the extension is told so. A *resume* that runs past it has
    /// nothing wrong with it at all -- it is a long chain being served a slice at a time, which
    /// is exactly what the slice is for -- so it simply stops, and the rest comes back on the
    /// next turn. Reporting a timeout there would hand the extension an error for every slice of
    /// its own work.
    fn drain(&mut self, limits: &HostLimits, resumed: bool) -> Vec<Value> {
        if self.deadline.get().is_none() {
            self.deadline
                .set(Some(Instant::now() + Duration::from_millis(limits.call_ms)));
        }
        // Always describes the most recent drain (HOST-3.2).
        self.more_jobs.set(false);
        let mut jobs = 0;
        while self.runtime.is_job_pending() && jobs < 100_000 {
            jobs += 1;
            match self.runtime.execute_pending_job() {
                Ok(true) => {}
                Ok(false) => break,
                Err(_) => {
                    if self
                        .deadline
                        .get()
                        .is_some_and(|until| Instant::now() > until)
                    {
                        if !resumed {
                            self.outbox.borrow_mut().push(json!({"type": "error", "error": error("Timeout", "The extension ran past its time limit.")}));
                        }
                        break;
                    }
                }
            }
        }
        // Why the loop ended, for the loop outside to act on (HOST-3.2). The cap is kept: it is
        // what stops one promise chain holding the thread, and the bug was that nothing resumed,
        // not that the cap exists. Asked once, here, where it is already known.
        self.more_jobs.set(self.runtime.is_job_pending());
        // What is still rejected with no handler, once the jobs have run, is said (as Node.js
        // says it); the promises are let go.
        let unhandled: Vec<String> = std::mem::take(&mut *self.rejected.borrow_mut())
            .into_iter()
            .map(|(_, reason)| reason)
            .collect();
        let mut outbox = self.outbox.borrow_mut();
        self.outgoing.set(0);
        for reason in unhandled.iter().take(MAX_REJECTIONS) {
            outbox.push(json!({"type": "log", "level": "error", "text": format!("An unhandled promise rejection: {reason}")}));
        }
        if unhandled.len() > MAX_REJECTIONS {
            outbox.push(json!({"type": "log", "level": "error", "text": format!("{} more unhandled promise rejections.", unhandled.len() - MAX_REJECTIONS)}));
        }
        // One line for the whole step, not one per frame: the point is that the extension is
        // told, and a count told a thousand times is a second flood.
        let dropped = self.dropped.replace(0);
        if dropped > 0 {
            outbox.push(json!({"type": "log", "level": "warn", "text": format!("{dropped} messages from this extension were not sent in one step.")}));
        }
        let broken = std::mem::take(&mut *self.unparseable.borrow_mut());
        if let Some((length, start)) = broken.first {
            outbox.push(json!({"type": "log", "level": "error", "text": format!(
                "{} messages from this extension were not JSON and were not sent. The first was {length} characters beginning: {start}. If one of them was an answer, whatever was waiting for it is still waiting: text that cannot be parsed does not say which call it belonged to.",
                broken.count,
            )}));
        }
        // Answered rather than dropped, and on the next turn rather than now: an error reply
        // settles the promise where the extension awaits it, instead of throwing at whatever
        // line of its code happened to call `send`.
        for id in std::mem::take(&mut *self.too_large.borrow_mut()) {
            self.notices.push_back(json!({
                "type": "response",
                "requestId": id,
                "ok": false,
                "error": error(
                    "MessageTooLarge",
                    format!("The call was over the {MAX_MESSAGE}-byte limit for one message and was not sent."),
                ),
            }));
        }
        for id in std::mem::take(&mut *self.refused.borrow_mut()) {
            self.notices.push_back(json!({
                "type": "response",
                "requestId": id,
                "ok": false,
                "error": error(
                    "TooManyMessages",
                    "The host had no room left for this request: the extension sent more in one step than it is allowed.",
                ),
            }));
        }
        std::mem::take(&mut *outbox)
    }
}

/// A rejection's reason, for the log: an error's name and message, or the value as text.
fn describe(reason: &rquickjs::Value<'_>) -> String {
    let text = if let Some(object) = reason.as_object() {
        let name: Option<String> = object.get("name").ok();
        let message: Option<String> = object.get("message").ok();
        match (name, message) {
            (Some(name), Some(message)) => format!("{name}: {message}"),
            (None, Some(message)) => message,
            _ => reason
                .get::<rquickjs::convert::Coerced<String>>()
                .map(|c| c.0)
                .unwrap_or_else(|_| "an object".into()),
        }
    } else {
        reason
            .get::<rquickjs::convert::Coerced<String>>()
            .map(|c| c.0)
            .unwrap_or_else(|_| "a value".into())
    };
    text.chars().take(300).collect()
}
