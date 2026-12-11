//! The host's side of the extension protocol (IDE-08). Messages are JSON objects in
//! Content-Length frames. Yavin → host:
//!
//! - `{"type":"init","workspaceId","hostGeneration","workspaceFolder","apiVersion","limits"}` -- once.
//! - `{"type":"load"|"unload","extensionId","workspaceId","hostGeneration",...}`
//! - `{"type":"request"|"response"|"event","extensionId","workspaceId","hostGeneration",...}`
//! - `{"type":"shutdown"}`
//!
//! Host → Yavin: `ready`, `loaded`, `unloaded`, `request`, `response`, `log`, `error` -- each
//! carrying the extension's id, workspace and generation (stamped by the host).

use serde_json::Value;

/// The largest message either way (Yavin enforces the same).
pub const MAX_MESSAGE: usize = 1024 * 1024;
/// The largest `load`: Yavin puts the extension's code in it -- a VS Code extension's modules
/// too (EXT-25: at most 24 MiB of them, `extensions::read_modules`).
pub const MAX_LOAD: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct HostLimits {
    /// Memory each extension's runtime may use.
    pub memory_bytes: usize,
    /// How long loading an extension may run.
    pub load_ms: u64,
    /// How long any one entry into an extension (a message, its promise jobs) may run.
    pub call_ms: u64,
    /// How long a call the extension makes *to Yavin* may go unanswered before its promise
    /// rejects (HOST-2.3). Zero means never, which is for tests.
    ///
    /// Generous next to `call_ms`, and for a different thing: `call_ms` bounds one entry of
    /// extension code, where this bounds a question put to the IDE. A question waiting on a
    /// person to click something is not a lost call, so this is not here to be prompt -- it is
    /// here so that a call nothing will ever answer settles in the end rather than leaving a
    /// promise inside the extension that never resolves and a `pending` entry that never goes.
    pub answer_ms: u64,
}

impl Default for HostLimits {
    fn default() -> Self {
        HostLimits {
            memory_bytes: 64 * 1024 * 1024,
            load_ms: 5_000,
            call_ms: 2_000,
            answer_ms: 5 * 60_000,
        }
    }
}

pub enum Inbound {
    Init {
        workspace_id: String,
        generation: u64,
        workspace_folder: Option<String>,
        api_version: String,
        limits: HostLimits,
    },
    Shutdown,
    ToExtension {
        workspace_id: String,
        generation: u64,
        extension_id: String,
        kind: String,
        message: Value,
    },
}

/// `publisher.name` in canonical form: Yavin's one id rule (`ide_workspace::extension_id`).
pub fn valid_extension_id(id: &str) -> bool {
    ide_workspace::extension_id::is_canonical(id)
}

pub fn parse(text: &str) -> Result<Inbound, String> {
    // A load may carry code; nothing else may be larger than a message (checked once its type
    // is known, below).
    if text.len() > MAX_LOAD {
        return Err(format!(
            "a message of {} bytes is over the limit",
            text.len()
        ));
    }
    let message: Value = serde_json::from_str(text).map_err(|e| format!("not JSON: {e}"))?;
    let kind = message
        .get("type")
        .and_then(Value::as_str)
        .ok_or("no type")?
        .to_string();
    if kind != "load" && text.len() > MAX_MESSAGE {
        return Err(format!(
            "a message of {} bytes is over the limit",
            text.len()
        ));
    }
    let string = |name: &str| {
        message
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or(format!("no {name}"))
    };
    let generation = || {
        message
            .get("hostGeneration")
            .and_then(Value::as_u64)
            .ok_or("no hostGeneration".to_string())
    };
    match kind.as_str() {
        "init" => {
            let limits = message.get("limits");
            let number = |name: &str, default: u64, max: u64| {
                limits
                    .and_then(|l| l.get(name))
                    .and_then(Value::as_u64)
                    .unwrap_or(default)
                    .min(max)
            };
            let defaults = HostLimits::default();
            Ok(Inbound::Init {
                workspace_id: string("workspaceId")?,
                generation: generation()?,
                workspace_folder: message
                    .get("workspaceFolder")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                api_version: string("apiVersion")?,
                limits: HostLimits {
                    memory_bytes: number("memoryBytes", defaults.memory_bytes as u64, 512 << 20)
                        as usize,
                    load_ms: number("loadMs", defaults.load_ms, 60_000),
                    call_ms: number("callMs", defaults.call_ms, 60_000),
                    // An hour is the ceiling, not a target: the number only has to be longer
                    // than any answer a person could reasonably still be deciding on.
                    answer_ms: number("answerMs", defaults.answer_ms, 60 * 60_000),
                },
            })
        }
        "shutdown" => Ok(Inbound::Shutdown),
        "load" | "unload" | "request" | "response" | "event" => {
            let extension_id = string("extensionId")?;
            if !valid_extension_id(&extension_id) {
                return Err(format!("\"{extension_id}\" is not an extension id"));
            }
            Ok(Inbound::ToExtension {
                workspace_id: string("workspaceId")?,
                generation: generation()?,
                extension_id,
                kind,
                message,
            })
        }
        other => Err(format!("unknown message type \"{other}\"")),
    }
}

/// The kinds of message an extension's own code sends: it asks, it answers, it tells Yavin
/// something happened, it logs. What an extension *is* -- loaded, unloaded, in error, the host
/// ready -- is the host's to say, and only the host says it.
///
/// The glue that writes an extension's messages used `JSON.stringify` and `Object.assign` as
/// extension code could leave them, so a lifecycle frame could be made up by the extension it
/// is about. Yavin's own side screens those too, which held the damage to that one extension;
/// this is the other half of the same rule. It is applied where the extension writes, so the
/// host's own frames -- a timeout, an unhandled rejection -- pass through untouched.
pub const EXTENSION_TYPES: [&str; 4] = ["request", "response", "event", "log"];

/// An extension's own message, or a log saying it was not sent.
pub fn from_extension(message: Value) -> Value {
    let kind = message
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if EXTENSION_TYPES.contains(&kind.as_str()) {
        return message;
    }
    serde_json::json!({
        "type": "log",
        "level": "error",
        "text": format!("A message of type \"{kind}\" was not sent: an extension sends requests, responses, events and logs."),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only the host says what an extension is.
    #[test]
    fn only_the_host_says_what_an_extension_is() {
        for kind in EXTENSION_TYPES {
            let message = serde_json::json!({"type": kind, "requestId": "r1"});
            assert_eq!(
                from_extension(message.clone()),
                message,
                "{kind} is an extension's own"
            );
        }
        for kind in ["loaded", "unloaded", "error", "ready", "", "anything"] {
            let turned =
                from_extension(serde_json::json!({"type": kind, "error": {"code": "Forged"}}));
            assert_eq!(turned["type"], "log", "{kind} is not sent as itself");
            assert_eq!(turned["level"], "error");
            let text = turned["text"].as_str().unwrap_or_default();
            assert!(text.contains("was not sent"), "{text}");
            assert!(text.contains(kind), "it says which: {text}");
            assert_eq!(turned.get("error"), None, "and nothing of it is kept");
        }
    }
}
