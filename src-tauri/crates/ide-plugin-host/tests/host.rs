//! The extension host as Yavin uses it: the real `yavin-extension-host` process, driven over
//! its framed protocol. Each test proves a boundary holds.

use ide_workspace::lsp_framing::{frame, FrameReader};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

struct Host {
    child: Child,
    stdin: ChildStdin,
    messages: Receiver<Value>,
}

const WS: &str = "file://c:/work";

impl Host {
    fn start() -> Host {
        Host::start_with(json!({"memoryBytes": 16 * 1024 * 1024, "loadMs": 2000, "callMs": 500}))
    }
    fn start_with(limits: Value) -> Host {
        let mut child = Command::new(env!("CARGO_BIN_EXE_yavin-extension-host"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("the host starts");
        let stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let (sender, messages) = channel();
        std::thread::spawn(move || {
            let mut reader = FrameReader::default();
            let mut buffer = vec![0u8; 65536];
            while let Ok(count) = stdout.read(&mut buffer) {
                if count == 0 {
                    break;
                }
                for text in reader.push(&buffer[..count]).unwrap_or_default() {
                    let _ = sender.send(serde_json::from_str::<Value>(&text).unwrap());
                }
            }
        });
        let mut host = Host {
            child,
            stdin,
            messages,
        };
        host.send(json!({"type": "init", "workspaceId": WS, "hostGeneration": 3, "workspaceFolder": "C:/work", "apiVersion": "2.0.0", "limits": limits}));
        assert_eq!(host.recv()["type"], "ready");
        host
    }
    fn send(&mut self, message: Value) {
        self.send_text(&message.to_string());
    }
    fn send_text(&mut self, text: &str) {
        self.stdin.write_all(&frame(text)).unwrap();
        self.stdin.flush().unwrap();
    }
    /// Every message in one write, so the host reads them as one batch (HOST-3.1).
    ///
    /// Sending them one at a time would let the loop come back to the inbox between each, which
    /// is the opposite of what a test about serving a *backlog* wants: the batch has to already
    /// be in hand when the loop picks it up, the way `FrameReader::push` hands one over.
    fn send_batch(&mut self, messages: &[Value]) {
        let mut batch = Vec::new();
        for message in messages {
            batch.extend_from_slice(&frame(&message.to_string()));
        }
        self.stdin.write_all(&batch).unwrap();
        self.stdin.flush().unwrap();
    }
    /// `to`'s stamps, for a whole batch, without sending any of it yet.
    fn batch_to(&self, extension: &str, messages: Vec<Value>) -> Vec<Value> {
        messages
            .into_iter()
            .map(|mut message| {
                let object = message.as_object_mut().unwrap();
                object.insert("extensionId".into(), json!(extension));
                object.insert("workspaceId".into(), json!(WS));
                object.insert("hostGeneration".into(), json!(3));
                message
            })
            .collect()
    }
    fn recv(&self) -> Value {
        self.messages
            .recv_timeout(Duration::from_secs(10))
            .expect("the host answers")
    }
    /// The next message satisfying `wanted` (others are skipped).
    fn until(&self, wanted: impl Fn(&Value) -> bool) -> Value {
        loop {
            let message = self.recv();
            if wanted(&message) {
                return message;
            }
        }
    }
    fn to(&mut self, extension: &str, mut message: Value) {
        let object = message.as_object_mut().unwrap();
        object.insert("extensionId".into(), json!(extension));
        object.insert("workspaceId".into(), json!(WS));
        object.insert("hostGeneration".into(), json!(3));
        self.send(message);
    }
    fn load(&mut self, extension: &str, code: &str) -> Value {
        self.to(
            extension,
            json!({"type": "load", "code": code, "extensionPath": "C:/ext"}),
        );
        self.until(|m| m["type"] == "loaded" || m["type"] == "error")
    }
    /// Yavin asks the extension; every request it makes meanwhile is answered `ok` with `answer`.
    fn ask(
        &mut self,
        extension: &str,
        id: &str,
        method: &str,
        params: Value,
        answer: Value,
    ) -> Value {
        self.to(
            extension,
            json!({"type": "request", "requestId": id, "method": method, "params": params}),
        );
        loop {
            let message = self.recv();
            if message["type"] == "request" {
                let request_id = message["requestId"].clone();
                self.to(extension, json!({"type": "response", "requestId": request_id, "ok": true, "result": answer}));
                continue;
            }
            if message["type"] == "response" && message["requestId"] == json!(id) {
                return message;
            }
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

const GREETER: &str = r#"
module.exports.activate = function (context, yavin) {
  context.subscriptions.push(yavin.commands.registerCommand("acme.greeter.greet", function (who) {
    return "hello " + who + " from " + context.workspaceFolder;
  }));
};
"#;

#[test]
fn an_extension_is_loaded_activated_and_runs_a_command_through_the_protocol() {
    let mut host = Host::start();
    assert_eq!(host.load("acme.greeter", GREETER)["type"], "loaded");
    host.to("acme.greeter", json!({"type": "request", "requestId": "y1", "method": "activate", "params": {"globalState": {}, "configuration": {}}}));
    // Registering the command is a request to Yavin, stamped with the extension's identity.
    let registered = host.until(|m| m["type"] == "request");
    assert_eq!(registered["method"], "commands.register");
    assert_eq!(registered["params"]["id"], "acme.greeter.greet");
    assert_eq!(registered["extensionId"], "acme.greeter");
    assert_eq!(registered["workspaceId"], WS);
    assert_eq!(registered["hostGeneration"], 3);
    let request_id = registered["requestId"].clone();
    host.to(
        "acme.greeter",
        json!({"type": "response", "requestId": request_id, "ok": true, "result": null}),
    );
    let activated = host.until(|m| m["type"] == "response" && m["requestId"] == "y1");
    assert_eq!(activated["ok"], true);

    let ran = host.ask(
        "acme.greeter",
        "y2",
        "command.run",
        json!({"id": "acme.greeter.greet", "args": ["ada"]}),
        json!(null),
    );
    assert_eq!(ran["result"], "hello ada from C:/work");
}

#[test]
/// EXT-25: timers exist now, kept by the host (`timers_are_the_hosts_bounded_and_interruptible`);
/// nothing else does.
fn extension_code_has_no_filesystem_network_or_process() {
    let mut host = Host::start();
    let probe = r#"
      module.exports.activate = function () {
        return {
          require: typeof require, fetch: typeof fetch, process: typeof process,
          std: typeof std, os: typeof os, xhr: typeof XMLHttpRequest,
          send: typeof __yavin_send, timer: typeof __yavin_timer, untimer: typeof __yavin_untimer,
          webSocket: typeof WebSocket, importScripts: typeof importScripts,
        };
      };
    "#;
    host.load("acme.probe", probe);
    let answer = host.ask("acme.probe", "p1", "activate", json!({}), json!(null));
    for (name, value) in answer["result"].as_object().unwrap() {
        assert_eq!(
            value, "undefined",
            "{name} must not exist inside an extension"
        );
    }
}

#[test]
fn a_hung_or_greedy_extension_is_stopped_and_the_host_and_others_carry_on() {
    let mut host = Host::start();
    host.load(
        "acme.spin",
        "module.exports.activate = function () { while (true) {} };",
    );
    let hung = host.ask("acme.spin", "s1", "activate", json!({}), json!(null));
    assert_eq!(hung["ok"], false);
    assert_eq!(hung["error"]["code"], "ExtensionFailed");

    host.load("acme.hog", "module.exports.activate = function () { var a = []; while (true) a.push('x'.repeat(100000)); };");
    let hog = host.ask("acme.hog", "g1", "activate", json!({}), json!(null));
    assert_eq!(hog["ok"], false);

    // A loop at load time is stopped too.
    let looping = host.load("acme.loop", "while (true) {}");
    assert_eq!(looping["type"], "error");
    assert_eq!(looping["error"]["code"], "LoadFailed");

    // The host still serves a well-behaved extension.
    assert_eq!(host.load("acme.greeter", GREETER)["type"], "loaded");
    let answer = host.ask("acme.greeter", "a1", "activate", json!({}), json!(null));
    assert_eq!(answer["ok"], true);
}

#[test]
fn extensions_do_not_share_globals_and_cannot_forge_their_identity() {
    let mut host = Host::start();
    host.load("acme.one", "globalThis.secret = 'one'; module.exports.activate = function () { return typeof secret; };");
    host.load(
        "acme.two",
        r#"
        // Tries to impersonate another extension, and to take over the dispatch.
        globalThis.__yavin_receive = function () { throw new Error("hijacked"); };
        module.exports.activate = function (context, yavin) {
          yavin.window.showInformationMessage("hi");
          return typeof secret;
        };
        "#,
    );
    assert_eq!(
        host.ask("acme.one", "o1", "activate", json!({}), json!(null))["result"],
        "string"
    );
    host.to(
        "acme.two",
        json!({"type": "request", "requestId": "t1", "method": "activate", "params": {}}),
    );
    let message = host.until(|m| m["type"] == "request");
    // Stamped by the host: its own id, whatever the script did.
    assert_eq!(message["extensionId"], "acme.two");
    let request_id = message["requestId"].clone();
    host.to(
        "acme.two",
        json!({"type": "response", "requestId": request_id, "ok": true, "result": null}),
    );
    let answer = host.until(|m| m["type"] == "response" && m["requestId"] == "t1");
    // Its replacement of __yavin_receive changed nothing, and it cannot see acme.one's global.
    assert_eq!(answer["result"], "undefined");
}

#[test]
fn stale_malformed_unknown_and_oversized_messages_are_refused_and_the_host_lives() {
    let mut host = Host::start();
    host.load("acme.greeter", GREETER);
    // Another generation: refused.
    host.send(json!({"type": "request", "extensionId": "acme.greeter", "workspaceId": WS, "hostGeneration": 2, "requestId": "x", "method": "activate", "params": {}}));
    assert_eq!(host.recv()["error"]["code"], "StaleGeneration");
    // Another workspace: refused.
    host.send(json!({"type": "request", "extensionId": "acme.greeter", "workspaceId": "file://c:/other", "hostGeneration": 3, "requestId": "x", "method": "activate", "params": {}}));
    assert_eq!(host.recv()["error"]["code"], "StaleGeneration");
    // Not JSON, no type, an invalid extension id, an unknown type.
    for text in [
        "{not json".to_string(),
        "{}".to_string(),
        json!({"type": "load", "extensionId": "../evil", "workspaceId": WS, "hostGeneration": 3})
            .to_string(),
        json!({"type": "explode"}).to_string(),
    ] {
        host.send_text(&text);
        assert_eq!(host.recv()["error"]["code"], "MalformedMessage", "{text}");
    }
    // A request for an extension not loaded is answered, not left hanging.
    host.to(
        "acme.ghost",
        json!({"type": "request", "requestId": "g", "method": "activate", "params": {}}),
    );
    assert_eq!(host.recv()["error"]["code"], "NotLoaded");
    // An extension trying to send more than the message limit is told so, where it is waiting
    // (HOST-2.2). It used to be Yavin that was told, by a bare `error` frame naming nothing, and
    // the extension's own promise waited for ever.
    host.load(
        "acme.big",
        r#"module.exports.activate = function (c, yavin) {
             return yavin.window
               .showInformationMessage("x".repeat(2 * 1024 * 1024))
               .then(function () { return "sent"; }, function (e) { return "refused:" + (e && e.code); });
           };"#,
    );
    host.to(
        "acme.big",
        json!({"type": "request", "requestId": "b1", "method": "activate", "params": {}}),
    );
    let answered = host.until(|m| m["type"] == "response" && m["requestId"] == "b1");
    assert_eq!(
        answered["result"], "refused:MessageTooLarge",
        "the extension's own call is answered: {answered}"
    );
    // Still alive.
    assert_eq!(
        host.ask("acme.greeter", "ok", "activate", json!({}), json!(null))["ok"],
        true
    );
}

#[test]
fn deactivation_disposes_subscriptions_and_reports_failures() {
    let mut host = Host::start();
    host.load(
        "acme.tidy",
        r#"
        module.exports.activate = function (context) {
          context.subscriptions.push({ dispose: function () { throw new Error("stuck"); } });
          context.subscriptions.push({ dispose: function () {} });
        };
        module.exports.deactivate = function () {};
        "#,
    );
    host.ask("acme.tidy", "a", "activate", json!({}), json!(null));
    let answer = host.ask("acme.tidy", "d", "deactivate", json!({}), json!(null));
    assert_eq!(answer["ok"], true);
    assert_eq!(answer["result"]["disposeErrors"], json!(["stuck"]));
    host.to("acme.tidy", json!({"type": "unload"}));
    assert_eq!(
        host.until(|m| m["type"] == "unloaded")["extensionId"],
        "acme.tidy"
    );
    // Unloading frees its runtime and the host goes on: loaded again, it works.
    assert_eq!(
        host.load(
            "acme.tidy",
            "module.exports.activate = function () { return 1; };"
        )["type"],
        "loaded"
    );
    assert_eq!(
        host.ask("acme.tidy", "a2", "activate", json!({}), json!(null))["result"],
        1
    );
}

#[test]
fn shutdown_ends_the_host_cleanly() {
    let mut host = Host::start();
    host.send(json!({"type": "shutdown"}));
    let status = host.child.wait().unwrap();
    assert!(status.success());
}

/// The bundled sample, as written, in the real host: activation, a command, a view.
#[test]
fn the_sample_extension_runs_in_the_real_host() {
    let code = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../extensions/samples/hello-world/extension.js"
    ))
    .unwrap();
    let mut host = Host::start();
    assert_eq!(
        host.load("yavin-samples.hello-world", &code)["type"],
        "loaded"
    );
    let activated = host.ask(
        "yavin-samples.hello-world",
        "a",
        "activate",
        json!({"globalState": {}, "workspaceState": {}, "configuration": {"yavin-samples.hello-world.name": "Ada"}}),
        json!(null),
    );
    assert_eq!(activated["ok"], true, "{activated}");
    let greeted = host.ask(
        "yavin-samples.hello-world",
        "g",
        "command.run",
        json!({"id": "yavin-samples.hello-world.greet", "args": []}),
        json!(null),
    );
    assert_eq!(greeted["result"], "Hello, Ada!");
    let rows = host.ask(
        "yavin-samples.hello-world",
        "v",
        "view.items",
        json!({"id": "yavin-samples.hello-world.greetings"}),
        json!(null),
    );
    assert_eq!(rows["result"][0]["label"], "Hello, Ada!");
}

/// Performance budgets (IDE-08), on the real host with the sample. Budgets are for a debug build
/// on a loaded developer machine -- generous ceilings that catch regressions of an order of
/// magnitude, not micro-benchmarks. Measured values are printed (`--nocapture`).
#[test]
fn performance_stays_within_budgets() {
    use std::time::Instant;
    let ms = |since: Instant| since.elapsed().as_secs_f64() * 1000.0;
    let p95 = |mut samples: Vec<f64>| {
        samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
        samples[(samples.len() * 95 / 100).min(samples.len() - 1)]
    };
    let code = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../extensions/samples/hello-world/extension.js"
    ))
    .unwrap();
    let id = "yavin-samples.hello-world";

    // The first start of a binary the OS has not run before includes its one-time check of
    // the new image -- measured at 0.4 to 10 s inside process creation alone, before any host
    // code runs, and only once per build. That is not the host's startup: it is started and
    // shut down once, untimed by the budget, and the budget measures the next start.
    let started = Instant::now();
    let mut first = Host::start();
    first.send(json!({"type": "shutdown"}));
    assert!(first.child.wait().unwrap().success());
    let first_start = ms(started);

    let started = Instant::now();
    let mut host = Host::start();
    let startup = ms(started);

    let started = Instant::now();
    assert_eq!(host.load(id, &code)["type"], "loaded");
    let activated = host.ask(
        id,
        "a",
        "activate",
        json!({"globalState": {}, "workspaceState": {}, "configuration": {}}),
        json!(null),
    );
    assert_eq!(activated["ok"], true);
    let activation = ms(started);

    let mut run = |method: &str, params: Value, count: usize| {
        (0..count)
            .map(|n| {
                let started = Instant::now();
                let answer = host.ask(
                    id,
                    &format!("{method}{n}"),
                    method,
                    params.clone(),
                    json!(null),
                );
                assert_eq!(answer["ok"], true, "{answer}");
                ms(started)
            })
            .collect::<Vec<_>>()
    };
    let command = p95(run(
        "command.run",
        json!({"id": "yavin-samples.hello-world.describe", "args": []}),
        100,
    ));
    let view = p95(run(
        "view.items",
        json!({"id": "yavin-samples.hello-world.greetings"}),
        100,
    ));
    let provider = p95(run(
        "provider.invoke",
        json!({"providerId": "yavin-samples.hello-world#hover#1", "kind": "hover", "document": {"uri": "file:///C:/work/a.md", "languageId": "markdown"}, "position": {"line": 1, "column": 1}}),
        100,
    ));

    let started = Instant::now();
    host.send(json!({"type": "shutdown"}));
    assert!(host.child.wait().unwrap().success());
    let shutdown = ms(started);

    eprintln!(
        "extension host: first start {first_start:.1} ms (not budgeted), startup {startup:.1} ms, sample load+activate {activation:.1} ms, \
         command p95 {command:.2} ms, view p95 {view:.2} ms, provider p95 {provider:.2} ms, shutdown {shutdown:.1} ms"
    );
    for (what, value, budget) in [
        ("startup", startup, 1000.0),
        ("load+activate", activation, 500.0),
        ("command p95", command, 50.0),
        ("view p95", view, 50.0),
        ("provider p95", provider, 50.0),
        ("shutdown", shutdown, 1000.0),
    ] {
        assert!(
            value < budget,
            "{what}: {value:.1} ms is over its {budget} ms budget"
        );
    }
}

/// EXT-25 (found by the Open VSX benchmark): recursion too deep for the stack is an error the
/// extension sees -- not a host that overflows its native stack and ends.
#[test]
fn deep_recursion_is_an_error_and_the_host_lives() {
    let mut host = Host::start();
    let code = r#"
      const deep = (n) => (n === 0 ? 0 : 1 + deep(n - 1));
      module.exports.activate = function () {
        try { return "returned " + deep(10000000); } catch (e) { return "caught " + e.name; }
      };
    "#;
    assert_eq!(host.load("acme.deep", code)["type"], "loaded");
    let answer = host.ask("acme.deep", "d1", "activate", json!({}), json!(null));
    assert_eq!(answer["result"], "caught RangeError", "{answer}");
    host.load("acme.greeter", GREETER);
    assert_eq!(
        host.ask("acme.greeter", "g1", "activate", json!({}), json!(null))["ok"],
        true
    );
}

/// HOST-3.3: a flood of events is shed, and nothing waiting on an answer is lost with it.
///
/// The inbox was unbounded: whatever Yavin wrote, the host held, and a window that fell behind
/// on a chatty workspace could grow the host's memory without limit -- memory the extension's own
/// limit does not account for, because none of it is the extension's.
#[test]
fn a_flooded_inbox_sheds_events_and_keeps_every_response() {
    let mut host = Host::start();
    host.load("acme.greeter", GREETER);
    assert_eq!(
        host.ask("acme.greeter", "up", "activate", json!({}), json!(null))["ok"],
        true
    );

    // Fifty thousand events in one go, and then a request. The host must answer the request.
    let mut flood = Vec::new();
    for i in 0..50_000 {
        flood.extend_from_slice(&frame(
            &json!({"type": "event", "extensionId": "acme.greeter", "workspaceId": WS,
                    "hostGeneration": 3, "event": "documents.change",
                    "payload": {"uri": format!("file://c:/work/{i}.txt")}})
            .to_string(),
        ));
    }
    host.stdin.write_all(&flood).unwrap();
    host.stdin.flush().unwrap();
    host.to(
        "acme.greeter",
        json!({"type": "request", "requestId": "after-the-flood", "method": "command.run",
               "params": {"id": "acme.greeter.greet", "args": ["world"]}}),
    );

    let answered = host.until(|m| m["type"] == "response" && m["requestId"] == "after-the-flood");
    assert_eq!(
        answered["result"], "hello world from C:/work",
        "the request behind fifty thousand events is answered: {answered}"
    );
}

/// HOST-3.3: a request the host will not handle is refused, not dropped.
///
/// Shedding a request silently would leave Yavin's caller waiting out its timeout for an answer
/// nothing was ever going to send -- the failure #86 settled may not happen, arriving by another
/// road.
#[test]
fn a_shed_request_is_answered_not_dropped() {
    let mut host = Host::start();
    host.load("acme.greeter", GREETER);

    // More requests in one go than the host will hold, each with an id of its own.
    let mut flood = Vec::new();
    for i in 0..12_000 {
        flood.extend_from_slice(&frame(
            &json!({"type": "request", "extensionId": "acme.greeter", "workspaceId": WS,
                    "hostGeneration": 3, "requestId": format!("r{i}"), "method": "activate",
                    "params": {}})
            .to_string(),
        ));
    }
    host.stdin.write_all(&flood).unwrap();
    host.stdin.flush().unwrap();

    // Every one of them is answered, however it is answered.
    let mut answered = std::collections::HashSet::new();
    let mut refused = 0;
    while answered.len() < 12_000 {
        let message = host.recv();
        if message["type"] == "request" {
            let id = message["requestId"].clone();
            host.to(
                "acme.greeter",
                json!({"type": "response", "requestId": id, "ok": true, "result": null}),
            );
            continue;
        }
        if message["type"] != "response" {
            continue;
        }
        if message["error"]["code"] == "HostBusy" {
            refused += 1;
        }
        answered.insert(
            message["requestId"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        );
    }
    assert_eq!(answered.len(), 12_000, "every request got an answer");
    assert!(
        refused > 0,
        "and some of them were refused, which is the point"
    );
}

/// HOST-3.3: the host is never killed by its own back-pressure.
///
/// The regression test for the failure the other design would have introduced. A host that stops
/// reading its input lets the pipe fill, and then Yavin's writer -- which gives up on a host it
/// cannot write to -- ends it. So this writes far more than the host will hold and asks it to
/// work afterwards.
#[test]
fn the_host_is_never_killed_by_its_own_back_pressure() {
    let mut host = Host::start();
    host.load("acme.greeter", GREETER);
    assert_eq!(
        host.ask("acme.greeter", "up", "activate", json!({}), json!(null))["ok"],
        true
    );

    // Roughly 100 MiB of events: fifty rounds of two thousand frames of a kilobyte each. Every
    // round on its own is three times the host's frame bound, so the rounds are about the host
    // going on working under a flood that does not stop, not about the total.
    let payload = "p".repeat(1024);
    for round in 0..50 {
        let mut batch = Vec::new();
        for i in 0..2_000 {
            batch.extend_from_slice(&frame(
                &json!({"type": "event", "extensionId": "acme.greeter", "workspaceId": WS,
                        "hostGeneration": 3, "event": "documents.change",
                        "payload": {"uri": format!("file://c:/work/{round}-{i}.txt"), "text": &payload}})
                .to_string(),
            ));
        }
        host.stdin.write_all(&batch).unwrap();
        host.stdin.flush().unwrap();
    }

    // Still there, and still the extension's own code answering.
    host.to(
        "acme.greeter",
        json!({"type": "request", "requestId": "alive", "method": "command.run",
               "params": {"id": "acme.greeter.greet", "args": ["world"]}}),
    );
    let answered = host.until(|m| m["type"] == "response" && m["requestId"] == "alive");
    assert_eq!(answered["result"], "hello world from C:/work", "{answered}");
}

/// HOST-2.2: a result too large to send is still an answer to the request that asked for it.
///
/// A bare `error` frame went out in its place, carrying no `requestId`, so Yavin's caller waited
/// out its ten seconds for a result that had been computed and thrown away. The answer now keeps
/// its identity and says what happened to it.
#[test]
fn an_oversized_response_is_an_error_response_with_its_request_id() {
    let mut host = Host::start();
    host.load(
        "acme.verbose",
        r#"module.exports.activate = function (context, yavin) {
             context.subscriptions.push(
               yavin.commands.registerCommand("acme.verbose.everything", function () {
                 return "x".repeat(2 * 1024 * 1024);
               }),
             );
           };"#,
    );
    assert_eq!(
        host.ask("acme.verbose", "a", "activate", json!({}), json!(null))["ok"],
        true
    );

    host.to(
        "acme.verbose",
        json!({"type": "request", "requestId": "big-one", "method": "command.run",
               "params": {"id": "acme.verbose.everything", "args": []}}),
    );
    let answered = host.until(|m| m["type"] == "response" && m["requestId"] == "big-one");
    assert_eq!(answered["ok"], false, "{answered}");
    assert_eq!(answered["error"]["code"], "MessageTooLarge");
    let message = answered["error"]["message"].as_str().unwrap_or_default();
    // The frame, not the string inside it: a couple of hundred bytes of protocol around the
    // two megabytes of text, which is what the limit is actually measured against.
    assert!(
        message.contains("209") && message.contains("1048576"),
        "it says roughly how big it was and exactly what the limit is: {message}"
    );

    // And the host is still answering for that extension afterwards.
    assert_eq!(
        host.ask(
            "acme.verbose",
            "after",
            "command.run",
            json!({"id": "acme.verbose.everything", "args": []}),
            json!(null)
        )["error"]["code"],
        "MessageTooLarge",
        "the same again, rather than a host that has stopped"
    );
}

/// HOST-2.2: an oversized frame while an extension is loading does not stop it loading.
///
/// The replacement used to be an `error` frame, and on the native side every `error` cleared the
/// loading entry -- so the `loaded` that followed belonged to nothing and was dropped. A log line
/// over a megabyte at module scope was enough to stop an extension loading, with nothing to say
/// why. The replacement is now a log, because that is what it is news about.
#[test]
fn an_oversized_frame_during_load_does_not_lose_the_loaded() {
    let mut host = Host::start();
    host.to(
        "acme.loud",
        json!({"type": "load", "extensionPath": "C:/ext",
               "code": "console.log('y'.repeat(2 * 1024 * 1024));\nmodule.exports.activate = function () { return 1; };"}),
    );

    let loaded = host.until(|m| m["type"] == "loaded" || m["type"] == "error");
    assert_eq!(loaded["type"], "loaded", "it loaded: {loaded}");

    // And it works, which is the point of it having loaded.
    assert_eq!(
        host.ask("acme.loud", "go", "activate", json!({}), json!(null))["result"],
        json!(1)
    );
}

/// EXT-4.3: the host echoes the name Yavin gave a load, on whichever answer it sends.
///
/// Yavin keys its record of loads in flight on that name, so an answer that does not carry it
/// can only be matched by extension id -- which is what let a reload racing an update register
/// the wrong copy. The host does not read the token and does not mind its absence: carrying it
/// is all that is asked.
#[test]
fn a_load_answer_echoes_the_token_the_load_carried() {
    let mut host = Host::start();

    host.to(
        "acme.greeter",
        json!({"type": "load", "code": GREETER, "extensionPath": "C:/ext", "loadToken": "l7"}),
    );
    let loaded = host.until(|m| m["type"] == "loaded" || m["type"] == "error");
    assert_eq!(loaded["type"], "loaded", "{loaded}");
    assert_eq!(
        loaded["loadToken"], "l7",
        "the answer names its load: {loaded}"
    );

    // And a load that fails says which load failed, which is the case the race turned on.
    host.to(
        "acme.broken",
        json!({"type": "load", "code": "throw new Error('nope');", "extensionPath": "C:/ext", "loadToken": "l8"}),
    );
    let failed = host.until(|m| m["type"] == "loaded" || m["type"] == "error");
    assert_eq!(failed["type"], "error", "{failed}");
    assert_eq!(failed["loadToken"], "l8", "{failed}");

    // A load with no token is answered as it always was.
    host.to(
        "acme.plainload",
        json!({"type": "load", "code": GREETER, "extensionPath": "C:/ext"}),
    );
    let loaded = host.until(|m| m["type"] == "loaded" || m["type"] == "error");
    assert_eq!(loaded["type"], "loaded", "{loaded}");
    assert_eq!(
        loaded["loadToken"],
        json!(null),
        "nothing invented: {loaded}"
    );
}

// --- HOST-3.1: timers are served whatever the inbox holds -------------------------------------

/// An extension that ticks on an interval, and one that does real work per document change.
const TICKER: &str = r#"
module.exports.activate = function (context, yavin) {
  setInterval(function () { console.log("tick"); }, 20);
};
"#;
const BUSY: &str = r#"
let seen = 0;
module.exports.activate = function (context, yavin) {
  yavin.documents.onDidChange(function () {
    let n = 0;
    for (let i = 0; i < 20000; i += 1) n += i;
    seen += 1;
    if (n < 0) console.log("never");
    if (seen === 300) console.log("busy done");
  });
};
"#;

/// Activates `id`, answering the requests activation makes (`events.subscribe` among them).
fn activate(host: &mut Host, id: &str) {
    assert_eq!(
        host.ask(
            id,
            "up",
            "activate",
            json!({"globalState": {}, "configuration": {}}),
            json!(null)
        )["ok"],
        true,
        "{id} activates"
    );
}

/// HOST-3.1: one extension's backlog does not hold another extension's interval.
///
/// The timer sweep lived inside the loop's `Timeout` arm alone, so a timer was served only when
/// *nothing at all* was arriving. An extension with a backlog of events held every other
/// extension's interval for as long as its backlog took, and a host busy enough never fired one
/// again. An interval is a promise about elapsed time; how deep the inbox is is nothing the
/// extension that set it can see or do anything about.
#[test]
fn a_busy_inbox_does_not_starve_another_extensions_interval() {
    let mut host =
        Host::start_with(json!({"memoryBytes": 32 * 1024 * 1024, "loadMs": 2000, "callMs": 2000}));
    host.load("acme.ticker", TICKER);
    host.load("acme.busy", BUSY);
    activate(&mut host, "acme.ticker");
    activate(&mut host, "acme.busy");

    // The flood, in one write: the batch is already in hand when the loop picks it up, which is
    // how `FrameReader::push` hands one over. Each event is enough work that the backlog takes
    // real time -- without which there is no backlog to be held by, and the test would pass
    // whatever the loop did.
    let flood = host.batch_to(
        "acme.busy",
        (0..300)
            .map(|i| {
                json!({"type": "event", "event": "documents.change",
                       "payload": {"uri": format!("file://c:/work/{i}.txt")}})
            })
            .collect(),
    );
    host.send_batch(&flood);

    // Ticks heard before the backlog is finished. Two is a low bar on purpose: the assertion is
    // that the interval is served *at all* while another extension is busy, and a loaded CI
    // machine should not have to meet a number tuned on a quiet one.
    let mut ticks = 0;
    let mut done = false;
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !done && std::time::Instant::now() < deadline {
        let message = host.until(|m| m["type"] == "log");
        let text = message["text"].as_str().unwrap_or_default();
        if text.contains("tick") {
            ticks += 1;
        } else if text.contains("busy done") {
            done = true;
        }
    }
    assert!(done, "the busy extension got through its backlog");
    assert!(
        ticks >= 2,
        "the ticker's interval fired while the busy extension's backlog was being served, \
         not only once it had finished: {ticks} ticks"
    );
}

/// HOST-3.1: a batch is served a message per extension per pass, not one extension at a time.
///
/// A batch can be thousands of frames for a single extension, and they were served strictly in
/// arrival order -- so another extension's one event sat behind every one of them. This is the
/// scheduling half of the same fault, and unlike the interval above it does not depend on how
/// fast anything runs: the second extension's first message is served second, whatever the
/// machine is doing.
#[test]
fn one_extensions_backlog_does_not_hold_the_turn() {
    let mut host =
        Host::start_with(json!({"memoryBytes": 32 * 1024 * 1024, "loadMs": 2000, "callMs": 2000}));
    let code = r#"
module.exports.activate = function (context, yavin) {
  yavin.documents.onDidChange(function (payload) { console.log(payload.uri); });
};
"#;
    host.load("acme.first", code);
    host.load("acme.second", code);
    activate(&mut host, "acme.first");
    activate(&mut host, "acme.second");

    // Two hundred each, the first extension's all ahead of the second's, in one write.
    let each = 200;
    let mut batch = host.batch_to(
        "acme.first",
        (0..each)
            .map(|i| {
                json!({"type": "event", "event": "documents.change",
                       "payload": {"uri": format!("first-{i}")}})
            })
            .collect(),
    );
    batch.extend(
        host.batch_to(
            "acme.second",
            (0..each)
                .map(|i| {
                    json!({"type": "event", "event": "documents.change",
                       "payload": {"uri": format!("second-{i}")}})
                })
                .collect(),
        ),
    );
    host.send_batch(&batch);

    // The second extension's first log before the first extension's last, which is only
    // possible if the turn was shared.
    let mut firsts = 0;
    let mut seconds = 0;
    let mut shared = false;
    while firsts < each {
        let message = host.until(|m| m["type"] == "log");
        let text = message["text"].as_str().unwrap_or_default().to_string();
        if let Some(n) = text.strip_prefix("first-") {
            // Per-extension order is untouched: only whose turn it is changes.
            assert_eq!(
                n.parse::<i32>().ok(),
                Some(firsts),
                "an extension's own messages keep their arrival order"
            );
            firsts += 1;
        } else if let Some(n) = text.strip_prefix("second-") {
            if seconds == 0 {
                shared = true;
            }
            assert_eq!(
                n.parse::<i32>().ok(),
                Some(seconds),
                "and so do the other's"
            );
            seconds += 1;
        }
    }
    assert!(
        shared,
        "the second extension was served while the first still had a backlog"
    );
}

/// HOST-3.2: one extension's promise chain is served in slices, so another keeps its turn.
///
/// The companion to the resume itself. Coming back for the rest of a drain is only safe because
/// each visit is bounded -- a hundred thousand jobs, or the call deadline, whichever comes first.
/// Were a resume to run a chain to its end instead, it would be the starvation of HOST-3.1 again
/// by another door: this time the host would be inside one extension's promise work rather than
/// its message backlog, and every other extension would wait for it exactly as before.
///
/// Placed here rather than beside the resume's own test because it takes two extensions in one
/// host, which is what this file's harness drives and the runtime suite's `Ext` does not.
#[test]
fn a_long_chain_of_one_extension_leaves_another_its_turn() {
    let mut host =
        Host::start_with(json!({"memoryBytes": 64 * 1024 * 1024, "loadMs": 5000, "callMs": 2000}));
    host.load("acme.ticker", TICKER);
    host.load(
        "acme.chain",
        r#"
module.exports.activate = function (context, yavin) {
  // Millions of jobs, one promise alive at a time. Far more than a single slice, and far more
  // than the whole test will wait for: the point is what happens while it is still going.
  let ran = 0;
  const next = function () {
    ran += 1;
    if (ran < 20000000) Promise.resolve().then(next);
  };
  Promise.resolve().then(next);
};
"#,
    );
    activate(&mut host, "acme.ticker");
    activate(&mut host, "acme.chain");

    // The ticker is still heard while the chain grinds. Ten ticks at 20 ms is a fifth of a
    // second of the ticker's own time, which the chain would swallow whole if a resume ran it
    // to the end -- twenty million jobs is minutes of work at the rate a slice runs them.
    let mut ticks = 0;
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while ticks < 10 && std::time::Instant::now() < deadline {
        let message = host.until(|m| m["type"] == "log" || m["type"] == "error");
        if message["type"] == "log" && message["text"].as_str().unwrap_or("").contains("tick") {
            ticks += 1;
        }
    }
    assert!(
        ticks >= 10,
        "the ticker kept its turn while another extension's chain was being served: {ticks} ticks"
    );
}
