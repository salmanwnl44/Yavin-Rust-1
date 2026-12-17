// REL-3.2: this crate parses what is already on disk and what other processes wrote, so a
// panic here is a crash on someone else's malformed bytes. A panic is either returned as an
// error through the crate's error type or justified in place with `#[expect(..., reason = ...)]`.
//
// The lints cannot live in Cargo.toml: this crate inherits the workspace lint table with
// `lints.workspace = true`, and cargo refuses a `[lints.clippy]` table beside it ("cannot
// override `workspace.lints` in `lints`"). A crate-root attribute scopes them the same way and
// keeps the inherited table.
//
// Tests stay readable: an unwrap in a test is a failed assertion with a worse message, not a
// crash in front of a user.
#![deny(clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod broker;
pub mod c2;
pub mod content;
pub mod durable;
pub mod extension_id;
pub mod file_tree;
pub mod git_harden;
pub mod grants;
pub mod links;
pub mod lsp_framing;
pub mod lsp_process;
pub mod operations;
pub mod paths;
pub mod process;
pub mod recovery;
pub mod resource_events;
pub mod sandbox;
pub mod shared_store;
// REL-5.6: the guard that removes a test's temporary folder however the test ends. One
// definition for this crate's unit tests; the integration tests in `tests/` are separate
// crates and have their own in `tests/common/mod.rs`.
#[cfg(test)]
mod test_scratch;
pub mod watcher;
pub mod workspace_acl;
pub mod workspace_identity;
