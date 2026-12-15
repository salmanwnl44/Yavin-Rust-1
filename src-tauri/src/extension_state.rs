//! Extensions' own stored state (IDE-07, FEXT-7.1), shared by every window on the machine.
//!
//! An extension's `globalState` and `workspaceState` used to live in each window's
//! `localStorage`. Every Yavin window is its own process sharing one WebView2 profile, so they
//! shared the file and nothing else: a window read the record, changed one key and wrote the
//! whole thing back, with no lock between the read and the write. Two windows with the same
//! extension active therefore overwrote each other -- whichever wrote last won, and the other
//! window's value was gone with no error anywhere. An extension that keeps anything across
//! sessions (a place in a walkthrough, a cached token, a list of recent things) lost it.
//!
//! Here each record is a [`SharedStore`] of its own, and a change is a **merge under the lock**:
//! only the keys the window asked to change are applied, to the record as it stands at the
//! moment of the write. A window that changed `a` and one that changed `b` both keep their key.
//!
//! - **One file per record**, not one for everything: `state/global/<id>.json` and
//!   `state/workspace/<workspace>/<id>.json`. State is written often and matters little per
//!   write, so one lock for all of it would make every extension wait for every other.
//! - **`Busy` is retryable** here, unlike almost everywhere else: an update that did not take
//!   the lock changed nothing, and the caller still holds what it meant to write.
//! - **Bounded** at [`MAX_RECORD`] per extension and scope, checked on the merged record -- so
//!   an extension cannot grow one past the limit by writing one key at a time, which a check on
//!   the incoming keys alone would have allowed.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ide_workspace::shared_store::{Codec, SharedStore, StoreError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::State;

/// The version this code writes. A record from a newer Yavin is read, never written over.
pub const STATE_VERSION: u32 = 1;
/// The most one extension may keep in one scope, as JSON bytes.
pub const MAX_RECORD: usize = 64 * 1024;
/// The longest key name, in characters.
pub const MAX_KEY: usize = 200;

/// One extension's state in one scope.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct StateRecord {
    pub version: u32,
    /// Ordered, so the bytes written for the same values are the same bytes.
    pub values: BTreeMap<String, Value>,
}

/// Which record: the installation's, or one workspace's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Global,
    Workspace,
}

fn parse(text: &str, version: u32) -> Option<StateRecord> {
    let record: StateRecord = serde_json::from_str(text).ok()?;
    // A record claiming a version it is not is not a record this understands.
    (record.version == version).then_some(record)
}

fn codec() -> Codec<StateRecord> {
    Codec::json(STATE_VERSION, parse)
}

/// A name safe to use as one path component: an extension id or a workspace id, both of which
/// are checked before they reach here, with anything unexpected refused rather than escaped.
fn component(name: &str) -> Result<&str, String> {
    let ok = !name.is_empty()
        && name.len() <= 200
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        && !name.starts_with('.');
    ok.then_some(name)
        .ok_or_else(|| format!("\"{name}\" is not a name state can be kept under."))
}

/// Every window's view of one machine's extension state.
pub struct ExtensionStateStore {
    root: PathBuf,
    open: Mutex<HashMap<PathBuf, Arc<SharedStore<StateRecord>>>>,
}

impl ExtensionStateStore {
    pub fn new(root: PathBuf) -> ExtensionStateStore {
        ExtensionStateStore {
            root,
            open: Mutex::new(HashMap::new()),
        }
    }

    fn file(&self, scope: Scope, workspace: Option<&str>, id: &str) -> Result<PathBuf, String> {
        let id = component(id)?;
        Ok(match scope {
            Scope::Global => self.root.join("global").join(format!("{id}.json")),
            Scope::Workspace => {
                let workspace =
                    component(workspace.ok_or("There is no workspace to keep state in.")?)?;
                self.root
                    .join("workspace")
                    .join(workspace)
                    .join(format!("{id}.json"))
            }
        })
    }

    /// The store for one record, made once and kept: its cache and its lock are what make a
    /// read that nothing has changed cost one eight-byte read.
    fn store(
        &self,
        scope: Scope,
        workspace: Option<&str>,
        id: &str,
    ) -> Result<Arc<SharedStore<StateRecord>>, String> {
        let file = self.file(scope, workspace, id)?;
        // The folder, not the record: the store writes the document and its lock file, and
        // neither can be created in a folder that is not there.
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("Its state folder could not be made: {error}"))?;
        }
        let mut open = self.open.lock().map_err(|_| "state store poisoned")?;
        Ok(Arc::clone(open.entry(file.clone()).or_insert_with(|| {
            Arc::new(SharedStore::new(file, codec()))
        })))
    }

    /// One record as it stands, re-read only if another window has written since.
    pub fn read(
        &self,
        scope: Scope,
        workspace: Option<&str>,
        id: &str,
    ) -> Result<StateRecord, String> {
        let store = self.store(scope, workspace, id)?;
        match store.read() {
            Ok(record) => Ok((*record).clone()),
            // Nothing kept yet is an empty record, not a failure.
            Err(StoreError::Busy) => Err(BUSY.into()),
            Err(error) => Err(describe(error)),
        }
    }

    /// Applies `changes` to one record under the lock: a key with a value is set, a key with
    /// `None` removed, and every other key of the record is left exactly as it is.
    ///
    /// Answers the record as it stands afterwards, so the window's cache is what is on disk
    /// rather than what it hoped to write.
    pub fn update(
        &self,
        scope: Scope,
        workspace: Option<&str>,
        id: &str,
        changes: BTreeMap<String, Option<Value>>,
    ) -> Result<StateRecord, String> {
        for key in changes.keys() {
            if key.is_empty() || key.chars().count() > MAX_KEY {
                return Err(format!("A key is a string of 1-{MAX_KEY} characters."));
            }
        }
        let store = self.store(scope, workspace, id)?;
        let outcome = store.update(|record| {
            // A record a newer Yavin wrote never reaches here: the shared store sets it aside
            // under its own version, bytes untouched, and hands this code a fresh record --
            // the semantics every store on that layer has, so that an older Yavin cannot
            // destroy what a newer one kept and cannot refuse to work either.
            let before = record.clone();
            record.version = STATE_VERSION;
            for (key, value) in &changes {
                match value {
                    Some(value) => {
                        record.values.insert(key.clone(), value.clone());
                    }
                    None => {
                        record.values.remove(key);
                    }
                }
            }
            // On the merged record, so writing one key at a time cannot grow it past the limit.
            let size = serde_json::to_vec(&record)
                .map(|bytes| bytes.len())
                .unwrap_or(usize::MAX);
            if size > MAX_RECORD {
                *record = before;
                return Err(format!(
                    "Storing this would exceed {} KiB for this extension.",
                    MAX_RECORD / 1024
                ));
            }
            Ok(record.clone())
        });
        match outcome {
            Ok(Ok(record)) => Ok(record),
            Ok(Err(refused)) => Err(refused),
            Err(StoreError::Busy) => Err(BUSY.into()),
            Err(error) => Err(describe(error)),
        }
    }

    /// Removes everything an extension kept -- its global record and its record in every
    /// workspace. Only on uninstall, and only when the user asks (IDE-09). Answers how many
    /// records went.
    pub fn remove_all(&self, id: &str) -> Result<usize, String> {
        let id = component(id)?;
        let name = format!("{id}.json");
        let mut gone = 0;
        let mut doomed: Vec<PathBuf> = vec![self.root.join("global").join(&name)];
        if let Ok(entries) = std::fs::read_dir(self.root.join("workspace")) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    doomed.push(entry.path().join(&name));
                }
            }
        }
        if let Ok(mut open) = self.open.lock() {
            for file in &doomed {
                open.remove(file);
            }
        }
        for file in doomed {
            gone += remove(&file);
        }
        Ok(gone)
    }
}

/// Removes one record and the lock file beside it; answers 1 if the record was there.
fn remove(file: &Path) -> usize {
    let had = std::fs::remove_file(file).is_ok();
    let _ = std::fs::remove_file(file.with_extension("json.lock"));
    usize::from(had)
}

const BUSY: &str = "Another window is writing this extension's state; try again.";

fn describe(error: StoreError) -> String {
    match error {
        StoreError::Busy => BUSY.to_string(),
        other => format!("Its state could not be written: {other:?}"),
    }
}

/// One extension's state in one scope, as it stands on disk.
///
/// The window asks for a record by id: the native side cannot tell which extension is behind
/// the call, the same as when this lived in `localStorage`. What keeps one extension out of
/// another's state is the host, which stamps every request with the id of the extension that
/// made it (EXT-07) and asks only for that one.
#[tauri::command(async)]
pub fn extension_state_read(
    store: State<'_, ExtensionStateStore>,
    scope: Scope,
    workspace: Option<String>,
    id: String,
) -> Result<StateRecord, String> {
    store.read(scope, workspace.as_deref(), &id)
}

/// Applies only the keys given, under the lock, to the record as it stands -- and answers the
/// record afterwards, so the window caches what was written rather than what it hoped to write.
#[tauri::command(async)]
pub fn extension_state_update(
    store: State<'_, ExtensionStateStore>,
    scope: Scope,
    workspace: Option<String>,
    id: String,
    changes: BTreeMap<String, Option<Value>>,
) -> Result<StateRecord, String> {
    store.update(scope, workspace.as_deref(), &id, changes)
}

/// Everything one extension kept, in every scope. Uninstall only, and only when asked (IDE-09).
#[tauri::command(async)]
pub fn extension_state_remove_all(
    store: State<'_, ExtensionStateStore>,
    id: String,
) -> Result<usize, String> {
    store.remove_all(&id)
}

#[cfg(test)]
#[path = "extension_state_tests.rs"]
mod tests;
