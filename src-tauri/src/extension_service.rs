//! The installed-extension inventory and its one writer (EXT-02).
//!
//! `<extensions root>/inventory.json` records, per canonical id, the installed copy Yavin uses
//! (`active`), the one it replaced (`previous`, kept as the known-good fallback), whether the
//! extension is disabled, and the install operations in flight. It is the single source of
//! truth: the renderer's registry is built from `list`, and the extension host loads code only
//! from the copy `host_copy` chooses -- the same choice `list` reported.
//!
//! **One writer.** Every change -- install, update, rollback, uninstall, enable/disable,
//! recovery, cleanup -- goes through `ExtensionService` under one lock, and every inventory
//! change is one durable replacement of the file (`durable::write_durably`). The lock is not
//! held while a package downloads: an operation owns its staging folder (`.staging/<op>/`),
//! recorded in the inventory, and nothing else touches it. One operation per id at a time.
//!
//! **Layout.** `.store/<id>/<version>-<sha8>/` holds immutable installed copies (never
//! overwritten: a published copy is only ever deleted, when nothing references it). Folders
//! directly in the root (`<root>/<id>/`) are IDE-09 installs, adopted as they are by
//! migration and never moved. Dot-folders stay invisible to an older Yavin's discovery.
//!
//! **An install** (`begin` → download → `staged` → `commit` → `finish`):
//!
//! 1. `begin`: the operation is recorded (`staging`) and its folder made;
//! 2. the package is downloaded and unpacked into it (no lock held);
//! 3. `staged`: the unpacked manifest must be the id and version asked for (`staged`);
//! 4. `commit`: the staged manifest is read again from disk and checked; the files are renamed
//!    into a new store folder (atomic, one volume); then one inventory write makes it active
//!    and records the operation `committed` with the record as it was before;
//! 5. `finish`: kept -- the operation ends and copies only the old record held are deleted;
//!    rolled back -- the old record is restored and copies only the new one held are deleted.
//!
//! **Recovery** runs once, when the inventory is first read in a process -- before any
//! operation of this process exists -- so it never touches an operation in flight: an
//! operation still `staging`/`staged` is discarded (the old version was never changed), one
//! `committed` is kept (the inventory already chose the new copy); staging folders and store
//! copies nothing references are then deleted. Listing adopts root folders the inventory does
//! not know (migration: recorded as they are, nothing copied or deleted), reports every other
//! copy of an id as shadowed, and falls back to the previous copy when the active one is gone
//! or unusable (recorded as a recovery), else reports the install as broken.
//!
//! **A damaged or missing inventory** never costs an installation. Every save writes the
//! inventory twice, durably: `inventory.last-good.json` first, then `inventory.json` -- so the
//! last-good copy is never older than the inventory. When `inventory.json` is missing or cannot
//! be read while installed copies exist (`.store`, `.staging`, a last-good copy), it is restored
//! from the last-good copy; if that cannot be read either, it is rebuilt from the store copies
//! that validate (`rebuild`) -- each recorded **disabled** (what was enabled is not known) and
//! with no grant -- and everything that does not validate, staging included, is moved into
//! `.unrecovered-<ms>/` (never swept, never discovered): nothing is deleted. A missing inventory
//! with nothing installed is a new folder, or IDE-09's (its root folders are adopted as before).
//!
//! **Permissions** (EXT-07, `extension_permissions.rs`). What the user allowed an extension is
//! recorded here too (`grants`), bound to the very copy it was allowed for -- its folder,
//! version and package hash: an update, a reinstall or another copy has none of it. Only a
//! capability that copy's manifest requests can be granted (`set_grants`); the window names
//! capabilities, never the copy. `authorize` is what the host bridge asks before every
//! privileged request, from the inventory in memory: a revocation holds for the next request.

use crate::extension_dependencies as deps;
use crate::extension_diagnostics::{self as diag, Diagnostic, Diagnostics, Event};
use crate::extension_package::identity;
use crate::extension_permissions::{declared, grantable, Denial};
use crate::extension_profiles::{self as profiles, Profiles, ProfilesView};
use crate::extension_secrets::{SecretBackend, SecretOwner, SecretScope, SecretStore};
use crate::extensions::{discover, read_manifest, read_resource};
use crate::package_trust::SignatureRecord;
use ide_workspace::durable::{json_version, read_versioned, remove_durably, write_durably, Loaded};
use ide_workspace::extension_id::{canonical_id, is_canonical};
use ide_workspace::shared_store::DocumentLock;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Manager, State};

pub const INVENTORY: &str = "inventory.json";
pub const STORE: &str = ".store";

/// How many times a passing read failure is tried again inside one reconcile, and how long it
/// waits between tries (EXT-3.1). Short on purpose: the inventory lock is held while it waits.
const DIGEST_RETRIES: u32 = 2;
const DIGEST_RETRY_WAIT: std::time::Duration = std::time::Duration::from_millis(40);

/// Why a copy cannot be used right now (EXT-3.1).
enum Unusable {
    /// It is not the copy that was recorded, and the inventory should say so.
    Changed(String),
    /// It could not be read at this moment, and nothing about the record is to be concluded.
    Unavailable(String),
}
pub const STAGING: &str = ".staging";

/// Where a copy goes on its way out (EXT-5.1).
///
/// Uninstall used to remove the record and then delete the folders, discarding the result. On
/// Windows a file of a running extension is locked, so the delete failed, the command reported
/// success, and the folder stayed at the root with no record -- where the next listing *adopted*
/// it as a new, enabled extension. The extension came back.
///
/// A rename is the step that can be trusted here: it fails atomically when a file is locked, and
/// succeeds while handles stay open. So each folder is renamed in here first, and only then is the
/// record removed; if the rename fails the record stays and the command says so. `.trash` rather
/// than deleting in place so that a crash between the two leaves something for the sweep to find.
///
/// Begins with a dot, so `discover` passes over it with `.store` and `.staging` and nothing in
/// here is ever discovered, let alone adopted.
pub const TRASH: &str = ".trash";

/// The file an operation's owner holds open, inside its staging folder, for as long as the
/// operation runs (EXT-1.2).
///
/// Recovery takes this to decide whether an operation is some window's live work or the
/// leftovers of a process that died. A lock rather than a recorded process id, because the OS
/// releases it when the holder dies: there is no liveness to guess at, and no pid to be reused
/// by something unrelated in the meantime.
const OWNER_LOCK: &str = "owner.lock";
/// The inventory as last written (written before it): what a damaged inventory is restored from.
pub const LAST_GOOD: &str = "inventory.last-good.json";
/// Where a rebuild keeps what it could not validate (`.unrecovered-<ms>`).
const UNRECOVERED: &str = ".unrecovered";
/// IDE-09's folder for a version moved aside during an update.
const LEGACY_PREVIOUS: &str = ".previous";
/// The inventory's schema (EXT-17). 2 adds `filesSha256` and `unchecked` on copies and
/// `replaced` on records. **Every change of what is persisted bumps it** (and is migrated in
/// `read_inventory`): a Yavin that reads an inventory written by a newer one refuses it --
/// it never reads it and drops what it does not know (grants, profiles, signature records,
/// files digests) on its next write. A test pins the persisted fields to this version.
/// 3 (EXT-19) adds `trust` on copies. 4 (EXT-21) adds no field: it marks the persisted value
/// `indexSigned` (EXT-20), which a version-3 Yavin cannot read -- EXT-19 took such an inventory
/// for damage and rebuilt over it. **Persisted values are pinned with the fields**: a new value
/// of a persisted enum bumps the version too.
const INVENTORY_VERSION: u32 = 6;
/// The oldest inventory version this Yavin reads (and migrates).
const OLDEST_INVENTORY: u32 = 1;
const MAX_RECOVERIES: usize = 20;
/// How long a staged or committed operation of this process may wait for its window before
/// another operation of its id may end it. The window takes milliseconds between the steps; an
/// operation idle this long lost its window (a page reload).
const ABANDONED_AFTER: Duration = Duration::from_secs(60);

/// One installed copy of an extension.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Copy {
    pub version: String,
    /// Inside the root, `/`-separated: `.store/<id>/<version>-<sha8>`, or `<folder>` (IDE-09).
    pub folder: String,
    /// The verified package's SHA-256; none for an adopted copy.
    pub sha256: Option<String>,
    /// Where it came from: `registry <url>`, `file`, or `unknown` (adopted).
    pub source: String,
    /// Seconds since the Unix epoch.
    pub installed_at: u64,
    /// What its package's signature was found to be when installed (EXT-09), bound to the
    /// package's SHA-256. None: installed before signatures were checked, adopted, or rebuilt
    /// by a recovery -- never taken for verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<SignatureRecord>,
    /// The digest of its files as they were put in place (EXT-15, `tree_digest`): what binds
    /// the unpacked copy to the verified package. Checked whenever the copy is used; none for a
    /// copy installed before EXT-15, adopted or rebuilt (its files cannot be checked).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_sha256: Option<String>,
    /// Why it has no files digest (EXT-17), when it has none: never a claim that its files
    /// are the package's. A copy with neither is taken for `Rebuilt` (the most restricted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unchecked: Option<Unchecked>,
    /// Its trust facts, authenticated (EXT-19: `extension_trust`): made when Yavin verified
    /// its package and files -- at install, or a reinstall that bound them -- and checked
    /// whenever it is listed or loaded. None: never vouched for; its code does not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<crate::extension_trust::TrustRecord>,
}

/// Why a copy's files cannot be checked (EXT-17), and so what it may do.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Unchecked {
    /// Installed by Yavin before files were bound (EXT-15): its package was verified then;
    /// its files were never compared. It runs; a reinstall checks and binds them.
    Legacy,
    /// One of IDE-09's root folders, adopted where it was: no package is on record. It runs;
    /// a reinstall from a registry binds it.
    Adopted,
    /// Recovered from the folders after the inventory and its last good copy were lost --
    /// what an attacker who stripped the digests would cause. Its code does not run until it
    /// is reinstalled; what is declarative (themes, snippets) still applies.
    Rebuilt,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    pub active: Copy,
    pub previous: Option<Copy>,
    /// Why the active copy cannot be used and there was nothing to fall back to.
    pub broken: Option<String>,
    /// The copy that could not be used when its previous one took its place (EXT-17): said
    /// beside the copy now used, until the next install, update or uninstall.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced: Option<Replaced>,
}

/// A copy that was replaced by its intact previous one (EXT-17).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Replaced {
    pub version: String,
    pub reason: String,
    /// Seconds since the Unix epoch.
    pub at: u64,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum OpState {
    Staging,
    Staged,
    Committed,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Operation {
    pub id: String,
    pub version: String,
    pub source: String,
    pub state: OpState,
    pub sha256: Option<String>,
    /// The record before `commit` changed it (for `finish`).
    pub before: Option<Record>,
    /// Its package's signature, as `staged` was told (EXT-09).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<SignatureRecord>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Recovery {
    pub at: u64,
    pub id: Option<String>,
    pub reason: String,
}

/// What the user allowed one copy of an extension (EXT-07): bound to that copy -- its folder,
/// version and package hash -- so no other copy (an update, a reinstall) has any of it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Grant {
    /// The copy's folder as listed (`Listed::folder`).
    pub folder: String,
    pub version: String,
    pub sha256: Option<String>,
    pub capabilities: BTreeSet<String>,
    /// Seconds since the Unix epoch.
    pub granted_at: u64,
}

impl Grant {
    fn binds(&self, folder: &str, version: &str, sha256: Option<&str>) -> bool {
        self.folder == folder && self.version == version && self.sha256.as_deref() == sha256
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Inventory {
    pub version: u32,
    pub extensions: BTreeMap<String, Record>,
    /// Disabled extension ids (installed or development copies alike).
    pub disabled: BTreeSet<String>,
    /// Whether the renderer's IDE-07 disabled list has been brought in.
    pub disabled_imported: bool,
    pub operations: BTreeMap<String, Operation>,
    /// The latest recoveries, newest last.
    pub recoveries: Vec<Recovery>,
    /// What the user allowed, per extension id (EXT-07). Absent in an older inventory: none.
    #[serde(default)]
    pub grants: BTreeMap<String, Grant>,
    /// The extension profiles (EXT-13); the active one's enabled set is `disabled`. Absent
    /// in an older inventory: the default profile alone, with what was disabled.
    #[serde(default)]
    pub profiles: Profiles,
    /// What was decided *about* each extension -- the permissions allowed it and whether it is
    /// switched on -- bound under this user's trust key, per id. Empty in an inventory written
    /// before this was sealed, and in one with no key to seal it with.
    #[serde(default)]
    pub policy: BTreeMap<String, crate::extension_trust::TrustRecord>,
    /// Profiles whose secrets are still to be deleted (EXT-5.4).
    ///
    /// A profile deleted while the credential store was unavailable used to leave its secrets
    /// behind with nothing recording that it had: the profile was gone, so nothing would ever go
    /// back for them. An id goes in here instead, and comes out when the store next answers.
    #[serde(default)]
    pub secrets_to_forget: BTreeSet<String>,
    /// Whether safe mode is on (EXT-5.4). Absent in an older inventory: off.
    ///
    /// Here rather than in memory alone because it is a policy decision, and this is where the
    /// other policy decisions live. It was an `AtomicBool` and nothing else, so a restart turned
    /// it off -- which is the one thing a person who turned it on because an extension was
    /// breaking their editor would not expect. Sealed under `SAFE_MODE` below, so it cannot be
    /// turned off by editing the file.
    #[serde(default)]
    pub safe_mode: bool,
}

impl Default for Inventory {
    fn default() -> Self {
        Inventory {
            version: INVENTORY_VERSION,
            extensions: BTreeMap::new(),
            disabled: BTreeSet::new(),
            disabled_imported: false,
            operations: BTreeMap::new(),
            recoveries: Vec::new(),
            grants: BTreeMap::new(),
            profiles: Profiles::default(),
            policy: BTreeMap::new(),
            secrets_to_forget: BTreeSet::new(),
            safe_mode: false,
        }
    }
}

/// A copy found but not used: another copy of its id is.
#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Shadowed {
    pub folder: String,
    pub version: Option<String>,
    pub reason: String,
}

/// What the renderer registers: one entry per id (the copy used), or a folder that is not a
/// usable extension (with its manifest, if readable, for the renderer to explain).
#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Listed {
    pub id: Option<String>,
    pub folder: String,
    pub manifest: Option<String>,
    pub error: Option<String>,
    /// `installed` (Yavin's extensions folder) or `development` (a repository sample).
    pub source: &'static str,
    pub shadowed: Vec<Shadowed>,
    /// What it requests and what of it is allowed (EXT-07); none for an unusable copy.
    pub permissions: Option<PermissionState>,
    /// Which copy it is, for the host and for grants (not sent to the window).
    #[serde(skip)]
    pub copy: Option<CopyFacts>,
    /// What its package's signature was found to be when installed (EXT-09) -- reported only
    /// while its files are bound to that package (EXT-17).
    pub signature: Option<SignatureRecord>,
    /// Whether its files are the package's (EXT-17); none for an entry with no copy.
    pub integrity: Option<Integrity>,
    /// The copy that could not be used, when this one -- its intact previous one -- took its
    /// place (EXT-17).
    pub replaced: Option<Replaced>,
    /// Where the copy in use came from and its package's SHA-256, as recorded when it was
    /// installed (EXT-22) -- never what the window happens to be browsing.
    pub provenance: Option<Provenance>,
}

/// Where an installed copy came from (EXT-22), from the inventory's record of it.
#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Provenance {
    /// `registry` (Yavin's or a custom one), `openvsx`, `file`, or `unknown` (adopted or
    /// rebuilt: nothing is known of where it came from).
    pub kind: &'static str,
    /// The registry's address, for a registry or Open VSX.
    pub location: Option<String>,
    /// The verified package's SHA-256; none when no package is on record.
    pub sha256: Option<String>,
}

impl Provenance {
    fn of(copy: &Copy) -> Provenance {
        let (kind, location) = match copy.source.split_once(' ') {
            Some(("registry", url)) => ("registry", Some(url.to_string())),
            Some(("openvsx", url)) => ("openvsx", Some(url.to_string())),
            _ if copy.source == "file" => ("file", None),
            _ => ("unknown", None),
        };
        Provenance {
            kind,
            location,
            sha256: copy.sha256.clone(),
        }
    }
}

/// Whose secrets a copy's secrets are (EXT-13).
///
/// An id is not a publisher. Where a copy came from was the whole of the answer, and every
/// package installed from a file came from `file` -- so a package carrying another's id, built
/// by anyone and installed from a file, read the secrets the first one had stored. (Installed
/// over it, so nothing wiped them on the way.)
///
/// So the owner is narrowed to what is actually known about who made the copy:
/// - signed: the key that signed it, which is a publisher and stays the same across versions,
///   so an update keeps the secrets and a package signed by somebody else does not get them;
/// - unsigned, from a file: the package's own bytes. Two different packages are two owners.
///   An update of an unsigned package is a new owner too and starts with nothing, which is the
///   safe side of a question that cannot be answered from the bytes alone;
/// - unsigned, from a registry: the registry, as before -- the registry is the publisher there.
fn secret_origin(copy: &Copy) -> String {
    match (
        copy.signature.as_ref().and_then(|s| s.key_id.as_deref()),
        copy.source.as_str(),
        copy.sha256.as_deref(),
    ) {
        (Some(key), _, _) => format!("key {key}"),
        (None, "file", Some(sha256)) => format!("file {sha256}"),
        (None, source, _) => source.to_string(),
    }
}

/// `secret_origin` for the tests, which build the three things it reads rather than a whole
/// inventory record.
#[cfg(test)]
pub fn secret_origin_for_tests(key_id: Option<&str>, source: &str, sha256: Option<&str>) -> String {
    secret_origin(&Copy {
        version: "1.0.0".into(),
        folder: "f".into(),
        sha256: sha256.map(str::to_string),
        source: source.into(),
        installed_at: 0,
        signature: key_id.map(|key| crate::package_trust::SignatureRecord {
            status: crate::package_trust::SignatureStatus::IndexSigned,
            registry: source.into(),
            key_id: Some(key.to_string()),
            namespace: String::new(),
            sha256: sha256.unwrap_or_default().into(),
            store_revision: 0,
        }),
        files_sha256: None,
        unchecked: None,
        trust: None,
    })
}

/// What is known of a copy's files (EXT-17), as the window shows it.
#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Integrity {
    /// `verified` (bound and as installed), `unchecked` (no digest), `changed` (not as
    /// installed: not used), or `development` (a repository sample: mutable by design).
    pub state: &'static str,
    /// For `unchecked`: `legacy`, `adopted` or `rebuilt`.
    pub reason: Option<&'static str>,
    /// Whether its code may run.
    pub runs: bool,
}

impl Integrity {
    /// What is known of `copy` of `id`: its files digest, and -- EXT-19 -- its trust record,
    /// authenticated under `key`. Only a copy with both runs. A copy never checked (legacy,
    /// adopted, rebuilt) does not run either: it is reinstalled to be checked (EXT-19).
    fn of(
        id: &str,
        copy: &Copy,
        key: Result<&crate::extension_trust::TrustKey, &String>,
    ) -> Integrity {
        use crate::extension_trust::TrustFailure;
        let untrusted = |why: TrustFailure| Integrity {
            state: "untrusted",
            reason: Some(why.code()),
            runs: false,
        };
        match (&copy.files_sha256, copy.unchecked) {
            (Some(_), _) => match (&copy.trust, key) {
                (None, _) => untrusted(TrustFailure::Missing),
                (Some(_), Err(_)) => untrusted(TrustFailure::Unavailable),
                (Some(record), Ok(key)) => match key.verify(&trust_facts(id, copy), record) {
                    Ok(()) => Integrity {
                        state: "verified",
                        reason: None,
                        runs: true,
                    },
                    Err(why) => untrusted(why),
                },
            },
            (None, Some(Unchecked::Legacy)) => Integrity {
                state: "unchecked",
                reason: Some("legacy"),
                runs: false,
            },
            (None, Some(Unchecked::Adopted)) => Integrity {
                state: "unchecked",
                reason: Some("adopted"),
                runs: false,
            },
            (None, Some(Unchecked::Rebuilt) | None) => Integrity {
                state: "unchecked",
                reason: Some("rebuilt"),
                runs: false,
            },
        }
    }
    fn changed() -> Integrity {
        Integrity {
            state: "changed",
            reason: None,
            runs: false,
        }
    }
    fn development() -> Integrity {
        Integrity {
            state: "development",
            reason: None,
            runs: true,
        }
    }
}

/// The facts a trust record of `copy` of `id` binds (EXT-19).
fn trust_facts<'a>(id: &'a str, copy: &'a Copy) -> crate::extension_trust::TrustFacts<'a> {
    crate::extension_trust::TrustFacts {
        id,
        version: &copy.version,
        folder: &copy.folder,
        sha256: copy.sha256.as_deref(),
        files_sha256: copy.files_sha256.as_deref(),
        source: &copy.source,
        signature: copy.signature.as_ref(),
    }
}

/// The facts a policy record of `id` binds (SEC-3): the permissions allowed to the copy they
/// were allowed for, and whether the extension is switched on.
/// Whether a staged copy has any code in it (EXT-5.4).
///
/// From the manifest's `main` plus the module scan, not from the package format: a VS Code
/// package with nothing activatable is declarative in practice, and refusing to install a theme
/// because no key is available would be refusing it for no reason.
///
/// Errs towards "it has code" when the folder cannot be read: this decides whether an install is
/// refused for want of a key, and guessing "declarative" would install the very copy that can
/// never run.
fn has_code(folder: &Path) -> bool {
    let named_main = crate::extensions::read_manifest(folder)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .map(|value| {
            value
                .get("main")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|main| !main.trim().is_empty())
        });
    match named_main {
        Some(true) => true,
        // The manifest read, and names no entry point: the modules decide.
        Some(false) => match crate::extensions::read_modules(folder) {
            Ok((modules, _)) => !modules.is_empty(),
            Err(_) => true,
        },
        None => true,
    }
}

/// The name safe mode's seal is kept under, in the policy records (EXT-5.4).
///
/// Not a possible extension id: ids are `publisher.name`, all of `[a-z0-9-]`, so nothing a user
/// installs can ever land on this and shadow it.
pub const SAFE_MODE: &str = "!safe-mode";

/// What is sealed about safe mode: that it is on, or that it is off.
///
/// Off is sealed too, deliberately. A record that only existed while safe mode was on could be
/// deleted to turn it off, which is the thing the seal is here to stop.
fn safe_mode_facts(on: bool) -> crate::extension_trust::PolicyFacts<'static> {
    crate::extension_trust::PolicyFacts {
        id: SAFE_MODE,
        folder: None,
        version: None,
        sha256: None,
        capabilities: Vec::new(),
        enabled: on,
    }
}

fn policy_facts<'a>(
    id: &'a str,
    grant: Option<&'a Grant>,
    enabled: bool,
) -> crate::extension_trust::PolicyFacts<'a> {
    crate::extension_trust::PolicyFacts {
        id,
        folder: grant.map(|g| g.folder.as_str()),
        version: grant.map(|g| g.version.as_str()),
        sha256: grant.and_then(|g| g.sha256.as_deref()),
        capabilities: grant
            .map(|g| g.capabilities.iter().map(String::as_str).collect())
            .unwrap_or_default(),
        enabled,
    }
}

/// The copy an entry is (EXT-07): what a grant is bound to.
#[derive(Debug, Clone, PartialEq)]
pub struct CopyFacts {
    pub version: String,
    pub sha256: Option<String>,
    /// The inventory's folder for an installed copy; none for a development copy.
    pub stored: Option<String>,
}

/// An extension's permissions as the window shows them (EXT-07).
#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PermissionState {
    /// Its manifest has no `permissions`: it is taken to request what extensions could do before.
    pub legacy: bool,
    pub requested: Vec<String>,
    /// Allowed for this very copy.
    pub granted: Vec<String>,
    /// Allowed for another copy (the version before an update): shown, never used.
    pub previous: Option<PreviousGrant>,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PreviousGrant {
    pub version: String,
    pub granted: Vec<String>,
}

/// What the host loads for an extension, and what its requests are checked against (EXT-07).
#[derive(Debug, Clone, PartialEq)]
pub struct HostCopy {
    pub id: String,
    /// As listed (`Listed::folder`).
    pub folder: String,
    pub main: String,
    pub version: String,
    pub sha256: Option<String>,
    pub stored: Option<String>,
    pub requested: BTreeSet<String>,
    /// Where its copy came from (`Copy::source`; `development` for a sample): who its
    /// secrets belong to (EXT-13).
    pub origin: String,
    /// Its required dependencies (EXT-12): each must stay enabled, installed and in range for
    /// its code to act. `installed`: it was an installed copy (not a development one) when
    /// loaded.
    pub requires: Vec<HostRequirement>,
    /// A VS Code extension's code (EXT-25): its generated manifest's `vsix.runtime` -- what the
    /// compatibility layer maps (commands, settings, views); none for a Yavin extension.
    pub runtime: Option<serde_json::Value>,
    /// The digest its files were bound to when it was installed (`Copy::files_sha256`), which
    /// the host checks again over the bytes it actually reads before any of them is code. None
    /// for a development copy, whose files are meant to change.
    pub files_sha256: Option<String>,
    /// Whether its manifest declares `capabilities.untrustedWorkspaces` (FEXT-4.3): its author
    /// says its code is safe to run in a folder nobody has vouched for.
    ///
    /// Read **here**, from the manifest in the inventory's own copy, and never from the window:
    /// it decides whether code runs in an untrusted folder, so the renderer's word on it is
    /// worth nothing (A2, SEC-4).
    pub untrusted_workspaces: bool,
}

/// A profile switch (EXT-13): the profiles now, and which enabled extensions it leaves unable
/// to load, and why.
#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProfileSwitch {
    pub profiles: ProfilesView,
    pub unavailable: Vec<Unavailable>,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Unavailable {
    pub id: String,
    pub reason: String,
}

/// A required dependency of a loaded copy (EXT-12).
#[derive(Debug, Clone, PartialEq)]
pub struct HostRequirement {
    pub id: String,
    pub range: deps::Range,
    /// It has code: the host must have loaded it first (`extension_host::prepare`).
    pub code: bool,
    pub installed: bool,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Listing {
    pub root: String,
    pub extensions: Vec<Listed>,
    pub skipped: usize,
    pub disabled: Vec<String>,
    pub recoveries: Vec<Recovery>,
    /// The extension profiles, and the active one's settings (EXT-13).
    pub profiles: ProfilesView,
    /// An inventory an older Yavin set aside that this one reads and that differs from the one
    /// in use: what restoring would bring back (EXT-21).
    pub set_aside: Option<SetAside>,
}

/// An inventory set aside by an older Yavin -- one it could not read, which this Yavin can
/// (EXT-21). Restoring it is the user's choice: what was done since would be replaced.
#[derive(Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SetAside {
    /// Its file name, in the extensions folder.
    pub file: String,
    /// When it was set aside (ms since the Unix epoch).
    pub at: u64,
    pub version: u32,
    pub extensions: usize,
    pub grants: usize,
    pub profiles: usize,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Committed {
    pub folder: String,
    pub replaced: bool,
}

struct Paths {
    root: PathBuf,
    development: Vec<PathBuf>,
}

#[derive(Default)]
struct Inner {
    inventory: Option<Inventory>,
    /// The generation the cached inventory was read at, so a window can tell cheaply whether
    /// another one has written since (EXT-1.1). `None` with an inventory present means it was
    /// read before this was known, and is re-read on the next look.
    generation: Option<u64>,
    /// Operations of this process whose native work is running now (a download), since when.
    ///
    /// The instant is what lets a wedged one be given up on (EXT-5.3). This used to be a set, so
    /// an operation that stopped making progress -- a download against a server that accepts the
    /// connection and then says nothing -- answered `Busy` for that extension id until the window
    /// was restarted, with nothing able to clear it.
    running: HashMap<String, Instant>,
    /// Operations of this process waiting for their window (staged, or committed), since when.
    /// An operation in neither set has no owner: a step of it failed (EXT-06).
    waiting: HashMap<String, Instant>,
    /// The owner lock each operation of this process holds, kept open for the operation's life
    /// (EXT-1.2). Another window's recovery asks the OS for these, and leaves alone what it
    /// cannot have. Dropping a handle here is what makes an operation reclaimable.
    owned: HashMap<String, File>,
    /// What `reconcile` last produced, and the inventory generation it was computed from
    /// (EXT-3.2). Every read used to walk every copy's files again -- so opening a workspace
    /// with twenty extensions hashed twenty trees for each of `host_copy`, `resource_of`,
    /// `list` and `declared_settings`, several times over during start-up.
    ///
    /// Keyed on the generation rather than on a dirty flag, so it is as correct when another
    /// window writes the inventory as when this one does: `lock` replaces the cached inventory
    /// and its generation together, and a key that no longer matches is simply not used.
    reconciled: Option<(u64, (Vec<Listed>, usize))>,
}

/// Whether some window still holds `op`: its lock file is there, and cannot be taken.
///
/// No lock file means no live owner, which is also the answer for an operation begun by a Yavin
/// from before this existed. An error that is not contention is read as held: recovery deletes
/// another window's work, and an unclear answer is not a reason to do that -- the operation
/// expires through `ABANDONED_AFTER` either way.
fn held_by_a_live_owner(root: &Path, op: &str) -> bool {
    let Ok(handle) = File::open(root.join(STAGING).join(op).join(OWNER_LOCK)) else {
        return false;
    };
    match handle.try_lock() {
        // Taken here and let go at the end of this scope: holding it means nobody else does.
        Ok(()) => false,
        Err(_) => true,
    }
}

/// Lets go of an operation's owner lock, so the folder holding it can be removed.
///
/// On Windows an open file cannot be deleted, so the handle goes before the folder, every time.
/// Which is the same moment the operation stops being this window's live work and becomes
/// something another window's recovery may reclaim -- one fact, not two.
/// Gives up a staging operation that nothing else finished (EXT-5.3).
///
/// Held by whoever does the work between `begin` and `staged_with`, which is the only place that
/// can tell an abandoned operation from a running one: the service itself cannot, because from
/// inside it a download that will never finish looks exactly like one that is about to.
///
/// A `Drop` guard rather than catching the unwind, so it covers the early returns too -- which
/// are the common case, there being a dozen of them in that path and one panic.
pub struct StagingGuard<'a> {
    service: &'a ExtensionService,
    op: String,
}

impl Drop for StagingGuard<'_> {
    fn drop(&mut self) {
        // Already staged or already aborted: nothing owed. Checked rather than assumed, because
        // the success path drops this guard too, and aborting there would throw away the very
        // package that had just been staged.
        if !self.service.is_running(&self.op) {
            return;
        }
        self.service.diagnostics().record(
            Event::new("InstallAbandoned", "install")
                .correlation(format!("install-{}", self.op))
                .detail(
                    "The install stopped before the package was staged; the operation was given \
                     up so the extension can be installed again without waiting.",
                ),
        );
        self.service.abort(&self.op);
    }
}

fn release(inner: &mut Inner, op: &str) {
    inner.owned.remove(op);
}

#[derive(Default)]
pub struct ExtensionService {
    paths: OnceLock<Paths>,
    inner: Mutex<Inner>,
    /// What `authorize` reads, published out from under the inventory lock (EXT-3.3).
    ///
    /// Its own mutex, held for exactly as long as it takes to clone an `Arc`. An install may
    /// hold `inner` for seconds while it hashes and copies; a capability check must not wait
    /// for that to be told something that did not change.
    /// `None` until something has read the inventory: an empty snapshot is not the same answer
    /// as no snapshot, and must never be given as one. An installed copy is not in an empty
    /// snapshot's `active`, so answering from it would refuse every extension in a window that
    /// happens to ask before anything else has looked.
    /// With the generation it was built from, so "has another window written?" is answerable
    /// without the inventory lock. The first version compared against `inner.generation` and
    /// deadlocked against an install holding `inner` -- the test below hung rather than failed,
    /// which is how that was found.
    authorized: Mutex<Option<(Option<u64>, std::sync::Arc<AuthSnapshot>)>>,
    /// Where extensions' secrets are kept (EXT-13): the platform's credential store unless a
    /// test says otherwise.
    secret_backend: Mutex<Option<std::sync::Arc<dyn SecretBackend>>>,
    /// What happened to extensions (EXT-14), beside them.
    diagnostics: OnceLock<Diagnostics>,
    /// Safe mode (EXT-14): no extension code loads, whatever is enabled. It only refuses.
    safe_mode: std::sync::atomic::AtomicBool,
    /// Whether `set_safe_mode` has run in this process (EXT-5.4). From then on the atomic holds
    /// this run's decision and no load may replace it with what the file said at startup.
    safe_mode_decided: std::sync::atomic::AtomicBool,
    /// Copies' files digests, by folder, with the fingerprint they were computed for (EXT-15):
    /// computed again only when a file changed.
    digests: Mutex<HashMap<PathBuf, (String, String)>>,
    /// Counts grant changes in this process (EXT-16): a refusal already told to a window is
    /// told again once a grant changed since (it forgot it when the permission was allowed).
    grants_revision: std::sync::atomic::AtomicU64,
    /// Where the trust key is kept (EXT-19); the platform's unless a test says otherwise.
    trust_keys: Mutex<Option<std::sync::Arc<dyn crate::extension_trust::TrustKeyStore>>>,
    /// The trust key, once had (it does not change while Yavin runs).
    trust_key: Mutex<Option<std::sync::Arc<crate::extension_trust::TrustKey>>>,
    /// What getting the key said (an unreadable key kept aside), to be recorded as a recovery.
    trust_notes: Mutex<Vec<String>>,
    /// Test only: the step at which to stop as if Yavin crashed there.
    #[cfg(test)]
    pub crash_at: Mutex<Option<&'static str>>,
    /// Test only: run between `commit`'s hashing and its lock (EXT-3.4).
    ///
    /// A seam because that moment cannot be observed from outside: the whole point of the change
    /// is that no lock is held there, and "no lock is held" is only visible by trying to take it
    /// while the commit is parked. `crash_at` cannot stand in -- it aborts, so the commit is not
    /// in progress at all and the test would pass with the hashing put back under the lock.
    #[cfg(test)]
    #[allow(clippy::type_complexity)]
    pub between_hashing_and_locking: Mutex<Option<Box<dyn Fn() + Send>>>,
    /// Test only: how many times `reconcile` has walked the copies (EXT-3.2), so a test can
    /// show that reading twice does not read the files twice.
    #[cfg(test)]
    pub reconciles: std::sync::atomic::AtomicU64,
    /// Test only: instead of `ABANDONED_AFTER`.
    #[cfg(test)]
    pub abandoned_after: Mutex<Option<Duration>>,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn new_operation_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{:x}{:x}{:x}",
        nanos,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// An operation id as `new_operation_id` makes them (it names a folder).
pub fn operation_id_ok(op: &str) -> Result<(), String> {
    if (8..=64).contains(&op.len()) && op.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(format!("InvalidRequest: \"{op}\" is not an install token."))
    }
}

/// A recorded folder Yavin may use and delete: a store copy, or one plain folder of the root.
fn folder_ok(folder: &str) -> bool {
    let parts: Vec<_> = folder.split('/').collect();
    // One plain component: never empty, hidden (Yavin's own folders), `..` or a path.
    let plain = |part: &str| {
        !part.is_empty()
            && !part.starts_with('.')
            && !part
                .chars()
                .any(|c| c == '\\' || c == ':' || c.is_control())
    };
    match parts.as_slice() {
        [one] => plain(one),
        [store, id, key] => *store == STORE && is_canonical(id) && plain(key),
        _ => false,
    }
}

fn join(root: &Path, folder: &str) -> PathBuf {
    folder
        .split('/')
        .fold(root.to_path_buf(), |path, part| path.join(part))
}

fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// The manifest of the extension in `folder`, which must be a real folder holding `id` at
/// `version` (when given). Returns the manifest's text.
fn read_copy(folder: &Path, id: &str, version: Option<&str>) -> Result<String, String> {
    let kind = fs::symlink_metadata(folder).map_err(|_| "its folder is missing".to_string())?;
    if !kind.is_dir() {
        return Err("its folder is not a plain folder".into());
    }
    let text = read_manifest(folder)?;
    let (found, found_version) = identity(&text)?;
    if found != id {
        return Err(format!("its manifest is {found}, not {id}"));
    }
    if let Some(version) = version {
        if found_version != version {
            return Err(format!(
                "its manifest is version {found_version}, not {version}"
            ));
        }
    }
    Ok(text)
}

/// What an authorization decision needs, and nothing else (EXT-3.3).
///
/// `authorize` is on the hot path -- every capability-bearing request from every extension host
/// goes through it -- and it used to take the inventory lock to read three fields. That is the
/// same lock an install holds while it hashes a package and copies it into the store, so a
/// request could wait out a multi-second install to be told a thing that had not changed since
/// before the install began.
///
/// So the three fields are published separately, behind their own lock, and `authorize` reads
/// those. The point is not that the read is lock-free; it is that it is not the *inventory's*
/// lock.
///
/// Built from an `Inventory` and never edited, so there is no second place where an
/// authorization rule could be written down differently: `authorize_in` takes one of these and
/// is the only function that decides anything, which is what keeps the published copy and the
/// inventory it came from from drifting apart.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AuthSnapshot {
    disabled: BTreeSet<String>,
    /// Each id's active copy, as `(folder, version)` -- the identity `authorize_in` compares a
    /// running copy against. The rest of a `Record` has no part in a decision.
    active: BTreeMap<String, (String, String)>,
    grants: BTreeMap<String, Grant>,
}

impl AuthSnapshot {
    /// The decisions `inv` would make, as of now.
    fn of(inv: &Inventory) -> AuthSnapshot {
        AuthSnapshot {
            disabled: inv.disabled.clone(),
            active: inv
                .extensions
                .iter()
                .map(|(id, record)| {
                    (
                        id.clone(),
                        (record.active.folder.clone(), record.active.version.clone()),
                    )
                })
                .collect(),
            grants: inv.grants.clone(),
        }
    }
}

/// `ExtensionService::authorize` against a published snapshot of the inventory.
fn authorize_in(
    inv: &AuthSnapshot,
    copy: &HostCopy,
    capability: Option<&str>,
) -> Result<(), Denial> {
    let id = &copy.id;
    if inv.disabled.contains(id) {
        return Err(Denial::new(
            "ExtensionDisabled",
            format!("{id} is disabled."),
        ));
    }
    let current = match (&copy.stored, inv.active.get(id)) {
        (Some(stored), Some((folder, version))) => *folder == *stored && *version == copy.version,
        // A development copy: still the one used while nothing is installed over it.
        (None, None) => true,
        _ => false,
    };
    if !current {
        return Err(Denial::new(
            "ExtensionChanged",
            format!(
                "The running code of {id} is no longer the installed copy; it must be reloaded."
            ),
        ));
    }
    // Its required dependencies still there, enabled and in range (EXT-12).
    for need in &copy.requires {
        let gone = || {
            Denial::new(
                "DependencyUnavailable",
                format!(
                    "{id} needs {} {}, which is no longer available.",
                    need.id, need.range.text
                ),
            )
        };
        if inv.disabled.contains(&need.id) {
            return Err(Denial::new(
                "DependencyUnavailable",
                format!("{id} needs {}, which is disabled.", need.id),
            ));
        }
        match inv.active.get(&need.id) {
            Some((_, version)) => {
                let fits = semver::Version::parse(version).is_ok_and(|v| need.range.matches(&v));
                if !fits {
                    return Err(gone());
                }
            }
            None if need.installed => return Err(gone()),
            None => {}
        }
    }
    let Some(capability) = capability else {
        return Ok(());
    };
    if !copy.requested.contains(capability) {
        return Err(Denial::new(
            "PermissionDenied",
            format!("{id} does not request \"{capability}\" in its manifest."),
        ));
    }
    let granted = inv.grants.get(id).is_some_and(|grant| {
        grant.binds(&copy.folder, &copy.version, copy.sha256.as_deref())
            && grant.capabilities.contains(capability)
    });
    if !granted {
        return Err(Denial::new(
            "PermissionDenied",
            format!("\"{capability}\" is not allowed for {id} {}.", copy.version),
        ));
    }
    Ok(())
}

/// Whether signature record `s` can be the record of a copy installed from `source`
/// (EXT-15): a signed one only from that very registry (`openvsx <url>` whose origin it
/// names); an unsigned one from a file only if it says `file`. A record that names another
/// source is not this copy's.
fn record_matches_source(s: &SignatureRecord, source: &str) -> bool {
    let origin_of = |url: &str| {
        url::Url::parse(url)
            .ok()
            .map(|u| u.origin().ascii_serialization())
    };
    match source.split_once(' ') {
        Some(("openvsx", url)) => origin_of(url).is_some_and(|o| o == s.registry),
        // Yavin's registry: a signed index of that very registry (EXT-20: its base URL, not
        // just its origin), or unsigned from its origin.
        Some(("registry", url)) => match s.status {
            crate::package_trust::SignatureStatus::IndexSigned => {
                crate::marketplace::registry(url).is_ok_and(|registry| registry.base == s.registry)
            }
            _ => !s.status.trusted() && origin_of(url).is_some_and(|o| o == s.registry),
        },
        // Never signed: neither a package signature nor a signed index vouches for a file.
        None if source == "file" => {
            !s.status.trusted()
                && s.status != crate::package_trust::SignatureStatus::IndexSigned
                && s.registry == "file"
        }
        _ => false,
    }
}

/// Every usable listed copy but `except`, as the resolver's candidates (EXT-12): its version,
/// enabled or not, and what its manifest declares -- or why it cannot be used.
fn installed_candidates(inner: &Inner, listed: &[Listed], except: &str) -> Vec<deps::Candidate> {
    let disabled = |id: &str| {
        inner
            .inventory
            .as_ref()
            .is_some_and(|inv| inv.disabled.contains(id))
    };
    listed
        .iter()
        .filter(|one| one.error.is_none())
        .filter_map(|one| {
            let id = one.id.clone()?;
            if id == except {
                return None;
            }
            let version = semver::Version::parse(&one.copy.as_ref()?.version).ok()?;
            let value: serde_json::Value = serde_json::from_str(one.manifest.as_deref()?).ok()?;
            let (declared, unusable) = match deps::declared(&value, &id) {
                Ok(declared) => (declared, None),
                Err(why) => (
                    deps::Declared::default(),
                    Some(format!("its manifest cannot be read: {why}")),
                ),
            };
            Some(deps::Candidate {
                source: deps::Source::Installed {
                    enabled: !disabled(&id),
                },
                id,
                version,
                declared,
                unusable,
            })
        })
        .collect()
}

/// What a load of `chosen` needs (EXT-12): its API this Yavin's, and each required dependency
/// listed, usable, enabled, in range and itself API-compatible -- or why it cannot load.
fn load_requirements(
    inner: &Inner,
    listed: &[Listed],
    chosen: &Listed,
    id: &str,
) -> Result<Vec<HostRequirement>, String> {
    let value: serde_json::Value = serde_json::from_str(chosen.manifest.as_deref().unwrap_or("{}"))
        .map_err(|e| format!("InvalidManifest: {e}."))?;
    let declared =
        deps::declared(&value, id).map_err(|e| format!("InvalidManifest: {id}: {e}."))?;
    deps::check_api(&declared).map_err(|e| format!("IncompatibleApi: {id}: {e}."))?;
    let disabled = |dep: &str| {
        inner
            .inventory
            .as_ref()
            .is_some_and(|inv| inv.disabled.contains(dep))
    };
    let mut requires = Vec::new();
    for need in declared.required() {
        let unavailable = |why: String| {
            format!(
                "DependencyUnavailable: {id} needs {} {}: {why}.",
                need.id, need.range.text
            )
        };
        let Some(found) = listed
            .iter()
            .find(|one| one.id.as_deref() == Some(need.id.as_str()) && one.error.is_none())
        else {
            return Err(unavailable("it is not installed".into()));
        };
        if disabled(&need.id) {
            return Err(unavailable("it is disabled".into()));
        }
        let version = found
            .copy
            .as_ref()
            .map(|c| c.version.clone())
            .unwrap_or_default();
        if !semver::Version::parse(&version).is_ok_and(|v| need.range.matches(&v)) {
            return Err(unavailable(format!("{version} is installed")));
        }
        let dependency: serde_json::Value =
            serde_json::from_str(found.manifest.as_deref().unwrap_or("{}")).unwrap_or_default();
        let declared = deps::declared(&dependency, &need.id).map_err(unavailable)?;
        deps::check_api(&declared).map_err(unavailable)?;
        requires.push(HostRequirement {
            id: need.id.clone(),
            range: need.range.clone(),
            code: declared.code,
            installed: found.source == "installed",
        });
    }
    Ok(requires)
}

fn note(inventory: &mut Inventory, id: Option<&str>, reason: String) {
    inventory.recoveries.push(Recovery {
        at: now(),
        id: id.map(str::to_string),
        reason,
    });
    let over = inventory.recoveries.len().saturating_sub(MAX_RECOVERIES);
    inventory.recoveries.drain(..over);
}

/// The folders a record uses.
fn folders_of(record: Option<&Record>) -> Vec<String> {
    record
        .map(|r| {
            std::iter::once(r.active.folder.clone())
                .chain(r.previous.iter().map(|p| p.folder.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// What `commit` hashed before it took the lock (EXT-3.4), and the fingerprint that says the
/// staged folder has not changed since.
struct HashedBeforeCommitting {
    /// The staged tree's digest: what binds the files to the verified package (EXT-15).
    staged: String,
    /// The staged tree's cheap fingerprint -- paths, sizes and times -- taken immediately after
    /// the digest, to be compared again under the lock.
    fingerprint: String,
    /// The digest of each store folder the copy could go to that already exists, by folder.
    /// Both candidates are hashed, because which of the two is used depends on the inventory as
    /// it reads *under* the lock, and hashing there is the thing being avoided.
    in_place: HashMap<String, String>,
}

impl ExtensionService {
    #[cfg(test)]
    pub fn new(root: PathBuf, development: Vec<PathBuf>) -> Self {
        let service = ExtensionService::default();
        service.set_paths(root, development);
        service
    }

    pub fn set_paths(&self, root: PathBuf, development: Vec<PathBuf>) {
        let _ = self.paths.set(Paths { root, development });
    }

    /// Yavin's extensions folder (EXT-20: where a registry's accepted index is remembered).
    pub fn root_folder(&self) -> Result<PathBuf, String> {
        self.paths().map(|paths| paths.root.clone())
    }

    fn paths(&self) -> Result<&Paths, String> {
        self.paths
            .get()
            .ok_or_else(|| "InstallFailed: Yavin's extensions folder is not known.".to_string())
    }

    /// The EXT-3.4 seam, where a test can see that no lock is held after the hashing.
    #[cfg(test)]
    fn between_hashing_and_locking(&self) {
        // Taken out of the mutex before it runs: the hook may itself call back into the service,
        // and holding this while it does would be a lock of my own making in the very window the
        // test exists to prove is free of them.
        let hook = self.between_hashing_and_locking.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
            *self.between_hashing_and_locking.lock().unwrap() = Some(hook);
        }
    }

    #[cfg(not(test))]
    #[inline]
    fn between_hashing_and_locking(&self) {}

    #[cfg(test)]
    fn crash(&self, step: &'static str) -> Result<(), String> {
        if *self.crash_at.lock().unwrap() == Some(step) {
            return Err(format!("Crashed: at {step}"));
        }
        Ok(())
    }
    #[cfg(not(test))]
    fn crash(&self, _step: &'static str) -> Result<(), String> {
        Ok(())
    }

    #[cfg(test)]
    fn abandoned_after(&self) -> Duration {
        self.abandoned_after
            .lock()
            .unwrap()
            .unwrap_or(ABANDONED_AFTER)
    }
    #[cfg(not(test))]
    fn abandoned_after(&self) -> Duration {
        ABANDONED_AFTER
    }

    /// The lock, with the inventory read (and recovered) the first time.
    fn lock(&self) -> Result<(MutexGuard<'_, Inner>, &Paths), String> {
        let paths = self.paths()?;
        // A panic while this lock was held used to end extension management for the run: every
        // call and every `authorize` answered "the extension inventory is unavailable" until the
        // window was restarted, because `Mutex` stays poisoned for ever once poisoned (EXT-5.3).
        //
        // The value behind it is recovered instead, the way `extension_host.rs`'s `held` does.
        // What makes that sound is the next two lines rather than the recovery itself: whatever
        // panicked may have left the cached inventory half-updated, so it is thrown away and the
        // branch below re-reads it from disk. The file is the inventory's only real home -- every
        // write goes to it under its own lock -- so a cache discarded here loses nothing.
        //
        // The poison is cleared once it has been acted on, so this is paid once and not on every
        // call for the rest of the run.
        let mut inner = match self.inner.lock() {
            Ok(inner) => inner,
            Err(poisoned) => {
                let mut inner = poisoned.into_inner();
                inner.inventory = None;
                inner.generation = None;
                self.inner.clear_poison();
                self.diagnostics()
                    .record(Event::new("InventoryRecovered", "host").detail(
                        "An extension operation stopped unexpectedly while it held the \
                         inventory; what was cached was discarded and the inventory was read \
                         again from disk.",
                    ));
                inner
            }
        };
        if inner.inventory.is_none() {
            let (loaded, restored) = self.load(paths)?;
            let before = loaded.clone();
            let mut inventory = sanitized(loaded);
            self.recover(paths, &mut inventory);
            // Secrets owed by profiles that are already gone (EXT-5.4): tried again now that
            // the store may be answering. What still fails stays on the list for the next start.
            if !inventory.secrets_to_forget.is_empty() {
                let store = self.secret_store(paths);
                if store.available() {
                    let owed = std::mem::take(&mut inventory.secrets_to_forget);
                    let mut done = 0usize;
                    for profile in owed {
                        if store.forget_profile(&profile).is_ok() {
                            done += 1;
                        } else {
                            inventory.secrets_to_forget.insert(profile);
                        }
                    }
                    if done > 0 {
                        note(
                            &mut inventory,
                            None,
                            format!(
                                "The saved secrets of {done} deleted extension profile(s) were \
                                 removed now that the credential store is available."
                            ),
                        );
                    }
                }
            }
            self.check_policies(paths, &mut inventory);
            // A restored or rebuilt inventory is written at once: the next start reads it.
            if restored || inventory != before {
                self.save_sealed(paths, &mut inventory)?;
            }
            // Safe mode as it was left (EXT-5.4), from the inventory this has just recovered.
            //
            // This *replaces* whatever `seed_safe_mode`'s plain read put there, and must: the
            // plain read believes the file, while this value has been through `check_policies`
            // and so has had its seal checked. A file edited to turn safe mode off is caught
            // only here, and only if this is allowed to overwrite the read.
            //
            // Not after a change made in this run, though -- `set_safe_mode` is the one source
            // that outranks the file, and it says so by setting `safe_mode_decided`.
            if !self.safe_mode_decided.load(Ordering::SeqCst) {
                self.safe_mode.store(inventory.safe_mode, Ordering::SeqCst);
            }
            let generation = inventory_lock(paths).generation();
            self.hold(&mut inner, inventory, generation);
        } else if let Some(generation) = inventory_lock(paths).generation() {
            // Another window has written since this one last looked (EXT-1.1): the cached copy
            // is replaced before it is handed out, so a window that has been open all along
            // lists what is actually installed. An eight-byte read when nothing changed, which
            // is the usual case, and no read of the inventory at all.
            //
            // `None` from the counter means "no idea" -- a write is in flight -- and is left
            // alone rather than guessed at: the next look settles it, and every write re-reads
            // under the lock regardless, so nothing can be lost by waiting for that.
            if inner.generation != Some(generation) {
                // An unreadable inventory leaves the cache alone: what this window holds is
                // still a whole inventory that was true, and is better than refusing to list
                // anything. Every write re-reads under the lock regardless.
                if let Ok(inventory) = self.on_disk(paths) {
                    self.hold(&mut inner, inventory, Some(generation));
                }
            }
        }
        Ok((inner, paths))
    }

    /// The inventory, and whether it was restored or rebuilt (so it must be written now).
    fn load(&self, paths: &Paths) -> Result<(Inventory, bool), String> {
        fs::create_dir_all(&paths.root).map_err(|e| format!("InstallFailed: {e}"))?;
        let file = paths.root.join(INVENTORY);
        let loaded = match read_inventory(&file) {
            Ok(loaded) => loaded,
            // A newer Yavin's: left as it is, however often this Yavin starts (EXT-21).
            Err(why @ Unsupported::Newer(_)) => {
                return Err(unsupported("the extension inventory", why))
            }
            // Readable JSON of a known version that this Yavin cannot read: its last good copy
            // is used if that reads -- the inventory kept first, byte for byte -- and nothing
            // is ever rebuilt over it.
            Err(why @ Unsupported::NotUnderstood(_)) => {
                let mut inventory = match read_inventory(&paths.root.join(LAST_GOOD)) {
                    Ok(
                        Loaded::Current(inventory)
                        | Loaded::Migrated {
                            value: inventory, ..
                        },
                    ) => inventory,
                    _ => return Err(unsupported("the extension inventory", why)),
                };
                let kept = paths.root.join(format!(
                    "{INVENTORY}.unreadable-{}.bak",
                    ide_workspace::durable::now_millis()
                ));
                let text = fs::read(&file).map_err(|e| {
                    format!("InventoryUnavailable: the extension inventory cannot be read right now ({e}); nothing was changed.")
                })?;
                write_durably(&kept, &text).map_err(|e| {
                    format!("InventoryUnavailable: the extension inventory could not be kept before it was restored ({e}); nothing was changed.")
                })?;
                note(
                    &mut inventory,
                    None,
                    format!(
                        "The extension inventory could not be read by this Yavin: it holds data this Yavin does not understand (it was kept as {}); it was restored from its last good copy.",
                        display(&kept)
                    ),
                );
                return Ok((inventory, true));
            }
        };
        match loaded {
            // A newer Yavin's inventory an older Yavin moved aside: nothing is restored or
            // rebuilt over it, however often this Yavin starts (EXT-17).
            Loaded::Missing if newer_kept_aside(&paths.root).is_some() => Err(unsupported(
                "the extension inventory (kept aside by an older Yavin)",
                Unsupported::Newer(newer_kept_aside(&paths.root).unwrap_or_default()),
            )),
            // Nothing installed: a new folder, or IDE-09's (adopted as it is by listing).
            Loaded::Missing if !installed_data(&paths.root) => Ok((Inventory::default(), false)),
            Loaded::Missing => self.restore(paths, "was missing").map(|inv| (inv, true)),
            Loaded::Current(inventory) => Ok((inventory, false)),
            // Migrated (EXT-17): the file as it was is kept beside it, then the new version is
            // written at once -- an older Yavin then refuses it rather than drop what is new.
            Loaded::Migrated {
                value: mut inventory,
                from,
            } => {
                let original = paths.root.join(format!(
                    "{INVENTORY}.v{from}-migrated-{}.bak",
                    ide_workspace::durable::now_millis()
                ));
                let text = fs::read(&file).map_err(|e| {
                    format!("InventoryUnavailable: the extension inventory cannot be read right now ({e}); nothing was changed.")
                })?;
                write_durably(&original, &text).map_err(|e| {
                    format!("InventoryUnavailable: the extension inventory could not be kept before it was upgraded ({e}); nothing was changed.")
                })?;
                note(
                    &mut inventory,
                    None,
                    format!(
                        "The extension inventory was upgraded from version {from} (the original was kept as {}).{}",
                        display(&original),
                        if from < 2 {
                            " Copies installed before Yavin checked installed files are marked as not checked."
                        } else {
                            ""
                        }
                    ),
                );
                Ok((inventory, true))
            }
            Loaded::Corrupt {
                backup: Some(backup),
            } => self
                .restore(
                    paths,
                    &format!("could not be read (it was kept as {})", display(&backup)),
                )
                .map(|inv| (inv, true)),
            // Not reached: a newer inventory is refused above, before anything moves it.
            Loaded::Future { version, .. } => Err(unsupported(
                "the extension inventory",
                Unsupported::Newer(version),
            )),
            Loaded::Corrupt { backup: None } | Loaded::Unreadable => Err(
                "InventoryUnavailable: the extension inventory cannot be read right now; nothing was changed.".into(),
            ),
        }
    }

    /// `inventory.json` `what` (missing, unreadable) while copies are installed: the last-good
    /// copy if it reads; else the newest inventory an older Yavin set aside that reads now
    /// (EXT-21); else a rebuild. A last-good copy a newer Yavin
    /// wrote or this one cannot read, or one that cannot be read right now, stops here: nothing
    /// is rebuilt over it.
    fn restore(&self, paths: &Paths, what: &str) -> Result<Inventory, String> {
        let both = format!("the extension inventory {what}, and its last good copy");
        match read_inventory(&paths.root.join(LAST_GOOD)) {
            Ok(
                Loaded::Current(mut inventory)
                | Loaded::Migrated {
                    value: mut inventory,
                    ..
                },
            ) => {
                note(
                    &mut inventory,
                    None,
                    format!(
                        "The extension inventory {what}; it was restored from its last good copy."
                    ),
                );
                Ok(inventory)
            }
            Err(why) => Err(unsupported(&both, why)),
            Ok(Loaded::Future { version, .. }) => {
                Err(unsupported(&both, Unsupported::Newer(version)))
            }
            Ok(Loaded::Unreadable | Loaded::Corrupt { backup: None }) => Err(format!(
                "InventoryUnavailable: {both} cannot be read right now; nothing was changed."
            )),
            Ok(Loaded::Missing | Loaded::Corrupt { backup: Some(_) }) => {
                if let Some((found, mut inventory)) = set_aside(&paths.root).into_iter().next() {
                    note(
                        &mut inventory,
                        None,
                        format!(
                            "The extension inventory {what}, and so was its last good copy; it was restored from {}, {}{}.",
                            found.file,
                            whose(&found.file),
                            when(found.at)
                        ),
                    );
                    mark_set_aside(&paths.root, &found.file, "restored");
                    Ok(inventory)
                } else {
                    self.rebuild(paths, what)
                }
            }
        }
    }

    /// An inventory from the store copies alone: each that validates -- a canonical id, a plain
    /// folder inside the store named `<version>-<sha8>`, its manifest that id and version -- is
    /// recorded (the newest active, the next its previous), disabled, with no grant. Everything
    /// else -- what does not validate, older copies, staging -- is moved, not deleted, into
    /// `.unrecovered-<ms>/`. Idempotent: run again (after a crash), it finds what is left.
    fn rebuild(&self, paths: &Paths, what: &str) -> Result<Inventory, String> {
        let root = &paths.root;
        let aside = root.join(format!(
            "{UNRECOVERED}-{}",
            ide_workspace::durable::now_millis()
        ));
        let mut kept = 0;
        let mut copies: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        if let Ok(ids) = fs::read_dir(root.join(STORE)) {
            for entry in ids.flatten() {
                let id = entry.file_name().to_string_lossy().into_owned();
                let plain = fs::symlink_metadata(entry.path()).is_ok_and(|m| m.is_dir());
                if !is_canonical(&id) || !plain {
                    self.keep(root, &aside, &entry.path(), &mut kept)?;
                    continue;
                }
                for copy in fs::read_dir(entry.path()).into_iter().flatten().flatten() {
                    let folder = format!("{STORE}/{id}/{}", copy.file_name().to_string_lossy());
                    match validated(root, &id, &folder) {
                        Some(version) => copies
                            .entry(id.clone())
                            .or_default()
                            .push((version, folder)),
                        None => self.keep(root, &aside, &copy.path(), &mut kept)?,
                    }
                }
            }
        }
        // Staging nothing records any more: kept, not discarded.
        for entry in fs::read_dir(root.join(STAGING))
            .into_iter()
            .flatten()
            .flatten()
        {
            self.keep(root, &aside, &entry.path(), &mut kept)?;
        }
        let mut inventory = Inventory {
            // Imported long ago, or never needed: a stale list is not brought in again.
            disabled_imported: true,
            ..Inventory::default()
        };
        for (id, mut found) in copies {
            found.sort_by(|a, b| version_order(&b.0, &a.0));
            for (_, folder) in found.iter().skip(2) {
                self.keep(root, &aside, &join(root, folder), &mut kept)?;
            }
            let copy = |(version, folder): &(String, String)| Copy {
                version: version.clone(),
                folder: folder.clone(),
                sha256: None,
                source: "unknown".into(),
                installed_at: now(),
                // Rebuilt from the folder alone: what its signature was is not known (EXT-09).
                signature: None,
                files_sha256: None,
                unchecked: Some(Unchecked::Rebuilt),
                trust: None,
            };
            inventory.extensions.insert(
                id.clone(),
                Record {
                    active: copy(&found[0]),
                    previous: found.get(1).map(copy),
                    broken: None,
                    replaced: None,
                },
            );
            inventory.disabled.insert(id);
        }
        // IDE-09's root folders are adopted by listing, as always -- disabled too.
        for found in discover(root).extensions {
            if let Some(Ok((id, _))) = found.manifest.as_deref().map(identity) {
                inventory.disabled.insert(id);
            }
        }
        self.crash("rebuilt")?;
        let count = inventory.disabled.len();
        note(
            &mut inventory,
            None,
            format!(
                "The extension inventory {what}, and so was its last good copy; it was rebuilt from the installed copies. {count} extension(s) are disabled until you enable them again, and none has the permissions it had.{}",
                if kept > 0 {
                    format!(" {kept} folder(s) that could not be used were kept in {}.", display(&aside))
                } else {
                    String::new()
                }
            ),
        );
        Ok(inventory)
    }

    /// Moves `path` (inside the root) to the same place under `aside`: kept, never deleted. A
    /// move that fails stops the rebuild with nothing written.
    fn keep(&self, root: &Path, aside: &Path, path: &Path, kept: &mut usize) -> Result<(), String> {
        let relative = path
            .strip_prefix(root)
            .map_err(|_| "InventoryUnrecoverable: a folder outside the extensions folder.")?;
        let target = aside.join(relative);
        let refused = |e: std::io::Error| {
            format!(
                "InventoryUnrecoverable: {} could not be kept aside ({e}); nothing was deleted or written.",
                display(path)
            )
        };
        fs::create_dir_all(target.parent().unwrap_or(aside)).map_err(refused)?;
        fs::rename(path, &target).map_err(refused)?;
        *kept += 1;
        self.crash("kept")
    }

    /// The start of a process: no operation of it exists yet, so every recorded one is an
    /// interrupted one. Idempotent.
    fn recover(&self, paths: &Paths, inventory: &mut Inventory) {
        let root = &paths.root;
        for (op, operation) in std::mem::take(&mut inventory.operations) {
            if held_by_a_live_owner(root, &op) {
                // Another window is installing this now. Its record and its staging folder are
                // its own: recovery is for what nobody holds, and taking them would fail the
                // install of a window that is doing nothing wrong.
                inventory.operations.insert(op, operation);
                continue;
            }
            let id = operation.id.clone();
            match operation.state {
                OpState::Staging | OpState::Staged => {
                    let _ = fs::remove_dir_all(root.join(STAGING).join(&op));
                    note(
                        inventory,
                        Some(&id),
                        format!("An interrupted install of {id} {} was discarded; the installed version was not changed.", operation.version),
                    );
                }
                OpState::Committed => {
                    let keep = folders_of(inventory.extensions.get(&id));
                    for folder in folders_of(operation.before.as_ref()) {
                        if !keep.contains(&folder) {
                            // Ignored on purpose (EXT-5.1): nothing records this copy any more,
                            // and a leftover is swept the next time recovery runs. The answer is
                            // still there to be had, which it was not before.
                            let _ = remove_copy(root, &folder);
                        }
                    }
                    note(
                        inventory,
                        Some(&id),
                        format!(
                            "An interrupted install of {id} {} was completed.",
                            operation.version
                        ),
                    );
                }
            }
        }
        // IDE-09's interrupted update: an installation moved aside whose replacement never
        // arrived is moved back (what IDE-09's recovery did). Anything else is left alone.
        if let Ok(entries) = fs::read_dir(root.join(LEGACY_PREVIOUS)) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let Some((id, _)) = name.rsplit_once('-') else {
                    continue;
                };
                if is_canonical(id)
                    && !inventory.extensions.contains_key(id)
                    && !root.join(id).exists()
                    && fs::rename(entry.path(), root.join(id)).is_ok()
                {
                    note(
                        inventory,
                        Some(id),
                        format!("{id}, set aside by an interrupted update, was put back."),
                    );
                }
            }
            let _ = fs::remove_dir(root.join(LEGACY_PREVIOUS));
        }
        // Tombstones of an uninstall whose delete did not finish (EXT-5.1). Nothing records
        // them and nothing discovers them; this is only to stop them accumulating. A delete that
        // fails again is left for the next start, exactly as it was.
        if let Ok(entries) = fs::read_dir(root.join(TRASH)) {
            let mut swept = 0usize;
            for entry in entries.flatten() {
                let path = entry.path();
                let gone = if path.is_dir() {
                    fs::remove_dir_all(&path)
                } else {
                    fs::remove_file(&path)
                };
                if gone.is_ok() {
                    swept += 1;
                }
            }
            if swept > 0 {
                note(
                    inventory,
                    None,
                    format!("{swept} uninstalled extension folders were cleaned up."),
                );
            }
            let _ = fs::remove_dir(root.join(TRASH));
        }
        // Staging nothing owns any more -- which is now asked of each entry rather than assumed
        // of the whole folder. A window installing something has a folder in here, and before
        // EXT-1.2 another window listing its extensions emptied it underneath them.
        if let Ok(entries) = fs::read_dir(root.join(STAGING)) {
            for entry in entries.flatten() {
                if held_by_a_live_owner(root, &entry.file_name().to_string_lossy()) {
                    continue;
                }
                let path = entry.path();
                let _ = if path.is_dir() {
                    fs::remove_dir_all(&path)
                } else {
                    fs::remove_file(&path)
                };
            }
        }
        // What a restore kept, once it is older than it is offered for, goes -- and the copies
        // only it named go with it, because the sweep below no longer sees them referenced
        // (EXT-2.2). Done before `referenced` is built, so both happen in one pass.
        let now = ide_workspace::durable::now_millis();
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !is_replaced(&name) {
                    continue;
                }
                // A clock that has gone backwards leaves the file alone rather than removing
                // something a person may still want: the next sweep settles it.
                if set_aside_at(&name).is_some_and(|at| {
                    now.saturating_sub(u128::from(at)) > u128::from(RESTORABLE_FOR_MS)
                }) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        // Store copies nothing references. The operations left in the inventory at this point
        // are the ones a live owner holds, and the copy such an operation may still roll back
        // to is referenced by it -- so it is not unreferenced, whatever the extensions say.
        //
        // And every copy an inventory still offered for restoring names: a restore that cannot
        // be gone back on is not a restore, and going back to an inventory whose copies were
        // swept would leave it naming folders that are no longer there.
        let referenced: HashSet<String> = inventory
            .extensions
            .values()
            .flat_map(|record| folders_of(Some(record)))
            .chain(
                inventory
                    .operations
                    .values()
                    .flat_map(|operation| folders_of(operation.before.as_ref())),
            )
            .chain(
                set_aside(root)
                    .iter()
                    .flat_map(|(_, kept)| kept.extensions.values())
                    .flat_map(|record| folders_of(Some(record)))
                    .collect::<Vec<_>>(),
            )
            .collect();
        if let Ok(ids) = fs::read_dir(root.join(STORE)) {
            for id in ids.flatten() {
                let id_name = id.file_name().to_string_lossy().into_owned();
                if let Ok(keys) = fs::read_dir(id.path()) {
                    for key in keys.flatten() {
                        let folder =
                            format!("{STORE}/{id_name}/{}", key.file_name().to_string_lossy());
                        if !referenced.contains(&folder) {
                            let _ = fs::remove_dir_all(key.path());
                        }
                    }
                }
                let _ = fs::remove_dir(id.path());
            }
        }
    }

    /// Reads the inventory again if another window has written since this one last looked, and
    /// says whether it took anything on (EXT-1.3).
    ///
    /// For the change supervisor's tick (`store_events`). Reading is already current -- `lock`
    /// replaces the cached copy when the counter beside the inventory has moved (EXT-1.1) --
    /// but nothing prompts a window that is only sitting there to read, so what its registry is
    /// showing is whatever it was when it last had reason to ask. This is the prompt.
    ///
    /// A window that has not read the inventory yet does no work at all: it has nothing cached
    /// to be stale and nothing to tell anyone. One that has pays an eight-byte read, and reads
    /// the inventory only when that says to.
    pub fn written_elsewhere(&self) -> bool {
        let Ok(paths) = self.paths() else {
            return false;
        };
        {
            let Ok(inner) = self.inner.lock() else {
                return false;
            };
            if inner.inventory.is_none() {
                return false;
            }
            // `None` is "no idea" -- a write is in flight -- and waits for the next tick.
            let Some(generation) = inventory_lock(paths).generation() else {
                return false;
            };
            if inner.generation == Some(generation) {
                return false;
            }
        }
        if self.lock().is_err() {
            return false;
        }
        self.forget_digests_of_folders_that_are_gone();
        true
    }

    /// Drops memoised files digests for copies that are no longer on disk.
    ///
    /// The memo holds the fingerprint each digest was computed for, so a copy whose files change
    /// is recomputed without help. What it cannot notice by itself is a copy that another window
    /// uninstalled: that entry would sit there for the life of the process, keyed by a folder
    /// nothing will ask about again.
    fn forget_digests_of_folders_that_are_gone(&self) {
        if let Ok(mut digests) = self.digests.lock() {
            digests.retain(|folder, _| folder.exists());
        }
    }

    /// Applies `change` to the inventory **as it is on disk**, and makes it durable; the
    /// inventory in memory changes only when the write succeeded.
    ///
    /// The read, the change and the write are one step no other window can interleave with
    /// (EXT-1.1). Before, `change` was applied to this process's cached copy and that copy was
    /// written whole -- so of two windows, the second to write put back a copy that did not
    /// have the first's change in it, and an extension installed in one window was simply gone
    /// after the other enabled something. Nothing said so: the inventory was valid, just
    /// older.
    fn write<R>(
        &self,
        inner: &mut Inner,
        paths: &Paths,
        change: impl FnOnce(&mut Inventory) -> Result<R, String>,
    ) -> Result<R, String> {
        // Present before the lock is taken, so a caller with no inventory at all still fails
        // the way it did, rather than taking a lock to find out.
        inner.inventory.as_ref().ok_or("InstallFailed")?;
        let held = inventory_lock(paths).held(|counter| {
            let current = self.on_disk(paths)?;
            let mut next = current.clone();
            let result = change(&mut next)?;
            if next == current {
                // Nothing to write, so the counter does not move: a setting put back to what
                // it already was must not make every other window re-read.
                return Ok((result, next, counter.now()));
            }
            let generation = counter.moving_on()?;
            self.save_sealed(paths, &mut next)?;
            Ok((result, next, generation))
        });
        let (result, next, generation) = held.map_err(busy_or_failed)?;
        self.hold(inner, next, Some(generation));
        Ok(result)
    }

    /// Holds the inventory lock until `let_go` is dropped or sends -- a test seam for EXT-3.3.
    ///
    /// A seam because there is no other way to put the system in the state this is about. A real
    /// install holds this lock for as long as it takes to hash a package and copy it into the
    /// store, and the point of the published snapshot is that a capability check does not wait
    /// for that. `crash_at` cannot stand in: it aborts the operation rather than parking it, so
    /// the lock is released either way and the test would pass with the snapshot removed.
    #[cfg(test)]
    pub(crate) fn while_the_inventory_is_held(
        &self,
        ready: &std::sync::mpsc::Sender<()>,
        let_go: &std::sync::mpsc::Receiver<()>,
    ) {
        let _held = self.lock().expect("the inventory is available");
        let _ = ready.send(());
        // Whatever ends the wait ends the hold: a send, or the other end going away.
        let _ = let_go.recv();
    }

    /// What the cached inventory says is disabled, read through `lock` and nothing else.
    ///
    /// A test seam, because the guard in `lock` -- replacing a cached copy another window has
    /// written past -- cannot otherwise be observed: every public read goes through
    /// `reconcile`, which writes, and a write re-reads under the lock anyway. So each of the
    /// two guards would hide the other's absence, and a test through `list` passes with either
    /// one removed. This reads the cache at the level the guard works at.
    #[cfg(test)]
    pub(crate) fn cached_disabled(&self) -> Result<Vec<String>, String> {
        let (inner, _) = self.lock()?;
        Ok(inner
            .inventory
            .as_ref()
            .map(|inv| inv.disabled.iter().cloned().collect())
            .unwrap_or_default())
    }

    /// The inventory as it is on disk now, for re-reading under the write lock.
    ///
    /// A plain read: no `recover`, no policy check, no rebuild. Those run once, when this
    /// service first takes its lock, and running them again on every write would move copies
    /// around for each enable or disable (EXT-1.2 is where recovery's own sharing is settled).
    /// What this has to do is see another window's write -- and refuse rather than overwrite
    /// anything it cannot read, which is EXT-21's rule and the reason it reports instead of
    /// falling back to an empty inventory.
    fn on_disk(&self, paths: &Paths) -> Result<Inventory, String> {
        match read_inventory(&paths.root.join(INVENTORY)) {
            Ok(Loaded::Current(inventory))
            | Ok(Loaded::Migrated {
                value: inventory, ..
            }) => Ok(sanitized(inventory)),
            // A first run, or a window that has not written yet: an empty inventory is what
            // `load` would have given, and the change is applied to that.
            Ok(Loaded::Missing) => Ok(Inventory::default()),
            Ok(Loaded::Unreadable) => Err("InventoryUnavailable: the extension inventory cannot be read right now; nothing was changed.".into()),
            // Set aside by the read: whatever is there now is not what this window knows, and
            // writing over it would be writing over a decision that might yet be recovered.
            Ok(Loaded::Corrupt { .. }) | Ok(Loaded::Future { .. }) => Err(
                "InventoryUnavailable: the extension inventory was set aside and could not be read; nothing was changed.".into(),
            ),
            Err(why) => Err(unsupported("the extension inventory", why)),
        }
    }

    /// Ends an idle operation of `id` before another starts: a staged one is discarded, a
    /// committed one kept. One that is running, or waiting for its window, refuses (`Busy`);
    /// one waiting longer than `ABANDONED_AFTER`, or with no owner (a step of it failed, so
    /// no window can go on with it), is ended now.
    fn settle(&self, inner: &mut Inner, paths: &Paths, id: &str) -> Result<(), String> {
        let found = inner.inventory.as_ref().and_then(|inv| {
            inv.operations
                .iter()
                .find(|(_, op)| op.id == id)
                .map(|(op, operation)| (op.clone(), operation.state))
        });
        let Some((op, state)) = found else {
            return Ok(());
        };
        // An operation is only in the way while it is still plausibly making progress. Both sets
        // are read the same way (EXT-5.3): one that entered either longer ago than
        // `abandoned_after()` is treated as abandoned and settled below, rather than standing in
        // the way of this id for the rest of the run.
        let fresh =
            |at: Option<&Instant>| at.is_some_and(|since| since.elapsed() < self.abandoned_after());
        if fresh(inner.running.get(&op)) || fresh(inner.waiting.get(&op)) {
            return Err(format!("Busy: {id} is already being installed."));
        }
        // Abandoned: it is no longer running, whatever it thought.
        inner.running.remove(&op);
        // Each end leaves `waiting` only once its write succeeded: a failed one is tried again.
        match state {
            OpState::Committed => self.finish_locked(inner, paths, &op, true),
            _ => {
                self.write(inner, paths, |inv| {
                    inv.operations.remove(&op);
                    Ok(())
                })?;
                inner.waiting.remove(&op);
                release(inner, &op);
                let _ = fs::remove_dir_all(paths.root.join(STAGING).join(&op));
                Ok(())
            }
        }
    }

    // --- Install -----------------------------------------------------------------------------

    /// Records a new install operation of `id` at `version` and makes its staging folder.
    /// Returns the operation id and the folder the package goes into.
    pub fn begin(
        &self,
        id: &str,
        version: &str,
        source: &str,
    ) -> Result<(String, PathBuf), String> {
        if !is_canonical(id) {
            return Err(format!("InvalidRequest: \"{id}\" is not an extension id."));
        }
        crate::extension_package::version_ok(version)?;
        let (mut inner, paths) = self.lock()?;
        self.settle(&mut inner, paths, id)?;
        let op = new_operation_id();
        let folder = paths.root.join(STAGING).join(&op);
        self.write(&mut inner, paths, |inv| {
            inv.operations.insert(
                op.clone(),
                Operation {
                    id: id.to_string(),
                    version: version.to_string(),
                    source: source.to_string(),
                    state: OpState::Staging,
                    sha256: None,
                    before: None,
                    signature: None,
                },
            );
            Ok(())
        })?;
        if let Err(e) = fs::create_dir_all(&folder) {
            // Not left recorded. Should this write fail too, the operation has no owner and the
            // next `settle` ends it.
            let _ = self.write(&mut inner, paths, |inv| {
                inv.operations.remove(&op);
                Ok(())
            });
            let _ = fs::remove_dir_all(&folder);
            return Err(format!("InstallFailed: {e}"));
        }
        // Held from here until the operation ends, so another window's recovery can tell this
        // apart from the leftovers of a process that died part way through.
        match File::create(folder.join(OWNER_LOCK)).and_then(|handle| {
            handle.lock()?;
            Ok(handle)
        }) {
            Ok(handle) => {
                inner.owned.insert(op.clone(), handle);
            }
            // The operation goes ahead without one. It is then indistinguishable from a dead
            // owner's, so another window may reclaim it -- which is the old behaviour, and
            // better than refusing an install because a lock file could not be made.
            Err(error) => note(
                inner.inventory.get_or_insert_with(Inventory::default),
                Some(id),
                format!(
                    "The install of {id} {version} could not mark itself as running ({error}); \
                     another window may clean it up if it takes too long."
                ),
            ),
        }
        inner.running.insert(op.clone(), Instant::now());
        Ok((op, folder))
    }

    /// Gives up `op` if nothing else has (EXT-5.3): held across the staging work.
    ///
    /// Between `begin` and `staged_with` the work happens in the caller -- the download, the
    /// unpack, the VSIX adaptation -- and a panic or an early return anywhere in there left `op`
    /// in `running` with nothing to take it out. Until step 3 of EXT-5.3 that wedged the
    /// extension id for the rest of the run; it now clears after `abandoned_after()`, and this
    /// makes it immediate instead, which is what the person looking at the Extensions view needs.
    ///
    /// Nothing to disarm. `staged_with` and `abort` both take `op` out of `running`, so "still in
    /// `running` when this is dropped" is exactly "neither staged nor aborted", which is the only
    /// case the guard should act on.
    pub fn staging_guard<'a>(&'a self, op: &str) -> StagingGuard<'a> {
        StagingGuard {
            service: self,
            op: op.to_string(),
        }
    }

    /// Whether `op`'s native work is still marked as running (EXT-5.3).
    fn is_running(&self, op: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .running
            .contains_key(op)
    }

    /// The package of `op` is unpacked into `<staging>/files`: its manifest must be what
    /// `begin` was asked for. Returns the manifest's text.
    #[cfg(test)]
    pub fn staged(&self, op: &str, sha256: &str) -> Result<String, String> {
        self.staged_with(op, sha256, None)
    }

    /// `staged`, with what the package's signature was found to be (EXT-09) -- bound to these
    /// very package bytes (its SHA-256), or refused.
    pub fn staged_with(
        &self,
        op: &str,
        sha256: &str,
        signature: Option<SignatureRecord>,
    ) -> Result<String, String> {
        if signature
            .as_ref()
            .is_some_and(|s| !s.sha256.eq_ignore_ascii_case(sha256))
        {
            self.abort(op);
            return Err("InstallFailed: the signature checked is not this package's.".into());
        }
        let (mut inner, paths) = self.lock()?;
        inner.running.remove(op);
        let operation = inner
            .inventory
            .as_ref()
            .and_then(|inv| inv.operations.get(op).cloned())
            .filter(|operation| operation.state == OpState::Staging)
            .ok_or_else(|| format!("InvalidRequest: nothing is being staged as {op}."))?;
        let files = paths.root.join(STAGING).join(op).join("files");
        let checked = read_copy(&files, &operation.id, Some(&operation.version)).map_err(|why| {
            format!(
                "ManifestMismatch: the package is not {} {}: {why}.",
                operation.id, operation.version
            )
        });
        // Its permissions must be ones this Yavin offers (EXT-07): a refused declaration is
        // never installed.
        let checked = checked.and_then(|manifest| {
            let value = serde_json::from_str::<serde_json::Value>(&manifest).unwrap_or_default();
            declared(&value, &operation.id)
                .map(|_| manifest)
                .map_err(|why| format!("InvalidPackage: its permissions cannot be used: {why}."))
        });
        // Its API and its dependencies (EXT-12): the whole graph, against what is installed,
        // before anything is put in place -- or nothing is.
        let checked = match checked {
            Ok(manifest) => self
                .resolvable(
                    &mut inner,
                    paths,
                    &operation.id,
                    &operation.version,
                    &manifest,
                )
                .map(|()| manifest),
            Err(error) => Err(error),
        };
        let manifest = match checked {
            Ok(manifest) => manifest,
            Err(error) => {
                drop(inner);
                self.abort(op);
                return Err(error);
            }
        };
        self.write(&mut inner, paths, |inv| {
            let operation = inv.operations.get_mut(op).ok_or("InstallFailed")?;
            operation.state = OpState::Staged;
            operation.sha256 = Some(sha256.to_ascii_lowercase());
            operation.signature = signature.clone();
            Ok(())
        })?;
        inner.waiting.insert(op.to_string(), Instant::now());
        self.crash("staged")?;
        Ok(manifest)
    }

    /// Whether `id` `version` (its `manifest`) can be installed beside what is installed
    /// (EXT-12): its API is this Yavin's, its declarations are valid, every required dependency
    /// is installed, enabled, usable and in range (none is installed, replaced or enabled for
    /// it), no cycle, no incompatibility, and no installed extension it would break.
    fn resolvable(
        &self,
        inner: &mut Inner,
        paths: &Paths,
        id: &str,
        version: &str,
        manifest: &str,
    ) -> Result<(), String> {
        let value = serde_json::from_str::<serde_json::Value>(manifest)
            .map_err(|e| format!("InvalidManifest: {e}."))?;
        let declared = deps::declared(&value, id).map_err(|e| format!("InvalidManifest: {e}."))?;
        deps::check_api(&declared).map_err(|e| format!("IncompatibleApi: {id} {version}: {e}."))?;
        let version = semver::Version::parse(version)
            .map_err(|e| format!("InvalidManifest: version {version}: {e}."))?;
        let listed = self.reconcile(inner, paths)?.0;
        let mut candidates = installed_candidates(inner, &listed, id);
        candidates.push(deps::Candidate {
            id: id.to_string(),
            version: version.clone(),
            source: deps::Source::Available,
            declared,
            unusable: None,
        });
        let plan = deps::resolve(id, &deps::Range::exactly(&version), &candidates)
            .map_err(|conflict| conflict.text())?;
        // Nothing is installed for it: what it needs must already be there.
        let others: Vec<String> = plan
            .install
            .iter()
            .filter(|(other, _)| other != id)
            .map(|(other, v)| format!("{other} {v}"))
            .collect();
        if !others.is_empty() {
            return Err(format!(
                "DependencyMissing: {id} needs {}; install them first.",
                others.join(", ")
            ));
        }
        Ok(())
    }

    /// Ends `op` without installing anything (a failed download, a refused package).
    pub fn abort(&self, op: &str) {
        let Ok((mut inner, paths)) = self.lock() else {
            return;
        };
        inner.running.remove(op);
        inner.waiting.remove(op);
        let _ = self.write(&mut inner, paths, |inv| {
            if inv
                .operations
                .get(op)
                .is_some_and(|o| o.state != OpState::Committed)
            {
                inv.operations.remove(op);
            }
            Ok(())
        });
        release(&mut inner, op);
        let _ = fs::remove_dir_all(paths.root.join(STAGING).join(op));
    }

    /// Throws a staged package away.
    pub fn discard(&self, op: &str) -> Result<(), String> {
        operation_id_ok(op)?;
        let (inner, _) = self.lock()?;
        if inner.running.contains_key(op) {
            return Err(format!("Busy: {op} is still being downloaded."));
        }
        let committed = inner
            .inventory
            .as_ref()
            .and_then(|inv| inv.operations.get(op))
            .is_some_and(|o| o.state == OpState::Committed);
        if committed {
            return Err(format!(
                "InvalidRequest: {op} is installed; finish it instead."
            ));
        }
        drop(inner);
        self.abort(op);
        Ok(())
    }

    /// Hashes what `commit` needs, holding no lock (EXT-3.4).
    ///
    /// Nothing should be writing into `.staging/<op>/files` while an operation is staged, so the
    /// fingerprint taken here is expected to still hold when the lock is granted; `commit`
    /// refuses rather than hashing again if it does not, because a difference there is a real
    /// fault and not a race to paper over.
    fn hash_before_committing(
        &self,
        op: &str,
        peeked: &Operation,
    ) -> Result<HashedBeforeCommitting, String> {
        let paths = self.paths()?;
        let root = &paths.root;
        let staged_folder = root.join(STAGING).join(op).join("files");
        let staged = crate::extension_package::tree_digest(&staged_folder)
            .map_err(|why| format!("InstallFailed: the staged package cannot be read: {why}."))?;
        // After the digest, not before: what it has to prove is that the bytes just read are the
        // bytes still there when the lock is granted.
        let fingerprint = crate::extension_package::tree_fingerprint(&staged_folder)
            .map_err(|why| format!("InstallFailed: the staged package cannot be read: {why}."))?;
        // The two folder names the copy could take (EXT-15): the short one, and the full-hash one
        // for when a different package has already taken it. Both come from the operation alone,
        // so neither depends on anything the lock protects.
        let mut in_place = HashMap::new();
        if let Some(sha256) = peeked.sha256.as_deref().filter(|s| s.len() == 64) {
            for folder in [
                format!("{STORE}/{}/{}-{}", peeked.id, peeked.version, &sha256[..8]),
                format!(
                    "{STORE}/{}/{}-{}",
                    peeked.id,
                    peeked.version,
                    sha256.to_ascii_lowercase()
                ),
            ] {
                let path = join(root, &folder);
                if path.exists() {
                    if let Ok(digest) = crate::extension_package::tree_digest(&path) {
                        in_place.insert(folder, digest);
                    }
                }
            }
        }
        Ok(HashedBeforeCommitting {
            staged,
            fingerprint,
            in_place,
        })
    }
}

impl ExtensionService {
    /// Puts staged `op` in place: a new immutable store copy, made active in one inventory
    /// write. `requested` is the renderer's id: it must be the operation's -- the id itself
    /// comes from the staged manifest, read again here.
    pub fn commit(&self, op: &str, requested: &str) -> Result<Committed, String> {
        operation_id_ok(op)?;
        // --- Before the lock (EXT-3.4) -------------------------------------------------------
        //
        // Hashing a staged copy reads every byte of it, and an extension can be tens of
        // megabytes. Doing that while holding the inventory lock made every other window's
        // reads of the inventory wait on a disk's worth of work -- an install of one extension
        // froze the rest of extension management for as long as it took.
        //
        // What follows is a peek at what is staged, the hashing, and then the lock. The peek is
        // taken under the lock and let go of at once: it reads two short fields, and nothing
        // expensive happens while it is held.
        let peeked = {
            let (inner, _) = self.lock()?;
            inner
                .inventory
                .as_ref()
                .and_then(|inv| inv.operations.get(op).cloned())
        };
        let peeked = peeked
            .filter(|operation| operation.state == OpState::Staged)
            .ok_or_else(|| format!("InvalidRequest: nothing is staged as {op}."))?;
        let hashed = self.hash_before_committing(op, &peeked)?;
        self.between_hashing_and_locking();
        // --- Under the lock ------------------------------------------------------------------
        let (mut inner, paths) = self.lock()?;
        let root = &paths.root;
        let operation = inner
            .inventory
            .as_ref()
            .and_then(|inv| inv.operations.get(op).cloned())
            .filter(|operation| operation.state == OpState::Staged)
            .ok_or_else(|| format!("InvalidRequest: nothing is staged as {op}."))?;
        let id = operation.id.clone();
        if canonical_id(requested).as_deref() != Some(id.as_str()) {
            return Err(format!(
                "ManifestMismatch: {op} installs {id}, not \"{requested}\"."
            ));
        }
        let staged = root.join(STAGING).join(op).join("files");
        read_copy(&staged, &id, Some(&operation.version)).map_err(|why| {
            format!(
                "ManifestMismatch: the staged package is no longer {id} {}: {why}.",
                operation.version
            )
        })?;
        let sha256 = operation.sha256.clone().unwrap_or_default();
        if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("InstallFailed: {op} has no verified package hash."));
        }
        // Before anything is moved (EXT-5.4): a copy with code that cannot be vouched for must
        // not be installed at all.
        //
        // `seal` returns `None` when no trust key can be had, and `commit` took that and carried
        // on -- so the install reported success and the copy could never run, refused ever after
        // with a message telling the user to reinstall it. Reinstalling would do the same thing
        // again. Said here instead, before the staged folder is published, so there is nothing to
        // undo and nothing claiming to be installed.
        //
        // A declarative copy still installs: no code means nothing to vouch for, and a theme or a
        // snippet set is useful without a key.
        if self.trust_key(root).is_err() && has_code(&staged) {
            return Err(format!(
                "TrustKeyUnavailable: {id} was not installed because Yavin cannot reach the key \
                 it uses to vouch for extension code, so this copy could never run. This is \
                 usually the credential store being unavailable: sign in again, or restart \
                 Windows, and install it again."
            ));
        }
        let before = inner
            .inventory
            .as_ref()
            .and_then(|inv| inv.extensions.get(&id).cloned());
        // A copy already in place is reused only if it is these very bytes: a different package
        // whose hash merely starts the same (32 bits) gets a folder of its own (EXT-15).
        let short = format!("{STORE}/{id}/{}-{}", operation.version, &sha256[..8]);
        let taken_by_other = before.as_ref().is_some_and(|record| {
            std::iter::once(&record.active)
                .chain(record.previous.as_ref())
                .any(|copy| {
                    copy.folder == short
                        && !copy
                            .sha256
                            .as_deref()
                            .is_some_and(|s| s.eq_ignore_ascii_case(&sha256))
                })
        });
        let mut folder = if taken_by_other {
            format!(
                "{STORE}/{id}/{}-{}",
                operation.version,
                sha256.to_ascii_lowercase()
            )
        } else {
            short
        };
        let mut target = join(root, &folder);
        // What binds the files to the verified package (EXT-15): their digest, hashed before the
        // lock was taken (EXT-3.4).
        //
        // Only a cheap fingerprint is checked here -- paths, sizes and times -- not the bytes
        // again. Nothing should be writing into `.staging/<op>/files` while an operation is
        // staged, so a difference is a real fault and refusing is the right answer to it;
        // hashing again would turn a fault into a silent retry and put the cost back under the
        // lock, which is the whole thing being fixed.
        let now_staged = crate::extension_package::tree_fingerprint(&staged)
            .map_err(|why| format!("InstallFailed: the staged package cannot be read: {why}."))?;
        if now_staged != hashed.fingerprint {
            return Err(format!(
                "InstallFailed: the staged files of {op} changed while it was being installed."
            ));
        }
        // And that it is still the same operation: a peek, a hash and a lock is three moments,
        // and what was hashed has to be what is being committed.
        if (&peeked.id, &peeked.version, &peeked.sha256)
            != (&operation.id, &operation.version, &operation.sha256)
        {
            return Err(format!(
                "InstallFailed: {op} changed while it was being installed."
            ));
        }
        let files_sha256 = Some(hashed.staged.clone());
        let mut in_use = folders_of(before.as_ref()).contains(&folder);
        // The same package again (a reinstall) into a copy already in place (EXT-17): its files
        // are compared with the verified package's. The same: they are bound to it (and its
        // fresh signature record kept). Not the same: that copy is not reused, nor kept to
        // fall back on -- the package gets a folder of its own.
        let mut mismatched: Option<String> = None;
        if in_use {
            // Hashed before the lock, for both folders the copy could take (EXT-3.4). A folder
            // that was not there to hash then is treated as not matching, which sends the
            // package to a folder of its own -- the safe answer either way.
            let actual = hashed.in_place.get(&folder).cloned();
            if actual.as_deref() != files_sha256.as_deref() {
                mismatched = Some(folder.clone());
                let short = format!("{STORE}/{id}/{}-{}", operation.version, &sha256[..8]);
                let long = format!(
                    "{STORE}/{id}/{}-{}",
                    operation.version,
                    sha256.to_ascii_lowercase()
                );
                let other = if folder == short { long } else { short };
                if folders_of(before.as_ref()).contains(&other) {
                    return Err(format!(
                        "InstallFailed: both of {id} {}'s folders are in use; uninstall it, then install it again.",
                        operation.version
                    ));
                }
                folder = other;
                target = join(root, &folder);
                in_use = false;
            }
        }
        let mut published = false;
        if !in_use {
            // An unreferenced folder of that name is a publish a crash interrupted.
            if target.exists() {
                fs::remove_dir_all(&target).map_err(|e| format!("InstallFailed: {e}"))?;
            }
            fs::create_dir_all(root.join(STORE).join(&id))
                .map_err(|e| format!("InstallFailed: {e}"))?;
            fs::rename(&staged, &target).map_err(|e| format!("InstallFailed: {e}"))?;
            published = true;
        }
        self.crash("published")?;
        let mut copy = Copy {
            version: operation.version.clone(),
            folder: folder.clone(),
            sha256: Some(sha256),
            source: operation.source.clone(),
            installed_at: now(),
            signature: operation.signature.clone(),
            files_sha256,
            unchecked: None,
            trust: None,
        };
        // Vouched for (EXT-19): its package verified, its files just digested.
        copy.trust = self.seal(root, &id, &copy);
        // A copy in place that is this package, checked just now: bound to it (EXT-17).
        let fresh = copy.clone();
        let bound = |old: &Copy| {
            let mut bound = Copy {
                files_sha256: fresh.files_sha256.clone(),
                unchecked: None,
                signature: fresh.signature.clone(),
                source: fresh.source.clone(),
                trust: None,
                ..old.clone()
            };
            // Its files are the verified package's, checked just now: vouched for (EXT-19).
            bound.trust = self.seal(root, &id, &bound);
            bound
        };
        let switched = self.write(&mut inner, paths, |inv| {
            let record = match &before {
                Some(old) if old.active.folder == folder => Record {
                    active: bound(&old.active),
                    previous: old.previous.clone(),
                    broken: None,
                    replaced: None,
                },
                Some(old) if old.previous.as_ref().is_some_and(|p| p.folder == folder) => Record {
                    active: bound(old.previous.as_ref().ok_or("InstallFailed")?),
                    previous: Some(old.active.clone()),
                    broken: None,
                    replaced: None,
                },
                // The copy in place was not this package: never kept to fall back on.
                Some(old) if mismatched.is_some() => Record {
                    previous: [Some(&old.active), old.previous.as_ref()]
                        .into_iter()
                        .flatten()
                        .find(|c| Some(&c.folder) != mismatched.as_ref())
                        .cloned(),
                    active: copy,
                    broken: None,
                    replaced: None,
                },
                Some(old) => Record {
                    active: copy,
                    previous: Some(old.active.clone()),
                    broken: None,
                    replaced: None,
                },
                None => Record {
                    active: copy,
                    previous: None,
                    broken: None,
                    replaced: None,
                },
            };
            inv.extensions.insert(id.clone(), record);
            let operation = inv.operations.get_mut(op).ok_or("InstallFailed")?;
            operation.state = OpState::Committed;
            operation.before = before.clone();
            Ok(())
        });
        if let Err(error) = switched {
            if published {
                let _ = fs::rename(&target, &staged);
            }
            return Err(error);
        }
        inner.waiting.insert(op.to_string(), Instant::now());
        self.crash("switched")?;
        // The work is done and recorded; what is left of the operation is the window's to
        // finish, and its staging folder and lock are no longer anyone's to hold.
        release(&mut inner, op);
        let _ = fs::remove_dir_all(root.join(STAGING).join(op));
        Ok(Committed {
            folder: display(&target),
            replaced: before.is_some(),
        })
    }

    /// After `commit`: keep the new copy, or roll back to the record as it was.
    pub fn finish(&self, op: &str, requested: &str, keep: bool) -> Result<(), String> {
        operation_id_ok(op)?;
        let (mut inner, paths) = self.lock()?;
        let id = inner
            .inventory
            .as_ref()
            .and_then(|inv| inv.operations.get(op))
            .map(|o| o.id.clone());
        if id.is_none() || id != canonical_id(requested) {
            return Err(format!(
                "InvalidRequest: {op} is not an install of \"{requested}\"."
            ));
        }
        // Recorded here, not before the lock (EXT-5.3). It used to be the first thing this did,
        // so any call with a wrong or expired token wrote "the previous version was restored"
        // about an extension whose previous version nothing had touched -- a record of an event
        // that did not happen, in the one place someone looks to find out what did. A stale
        // token is the ordinary case for it: a window that was reloaded while an install was in
        // flight retries with the token it still holds.
        if !keep {
            self.diagnostics().record(
                Event::new("InstallRolledBack", "update")
                    .extension(canonical_id(requested).unwrap_or_default())
                    .correlation(format!("install-{op}")),
            );
        }
        self.finish_locked(&mut inner, paths, op, keep)
    }

    fn finish_locked(
        &self,
        inner: &mut Inner,
        paths: &Paths,
        op: &str,
        keep: bool,
    ) -> Result<(), String> {
        let operation = inner
            .inventory
            .as_ref()
            .and_then(|inv| inv.operations.get(op).cloned())
            .filter(|o| o.state == OpState::Committed)
            .ok_or_else(|| format!("InvalidRequest: {op} is not installed."))?;
        let id = operation.id.clone();
        let current = inner
            .inventory
            .as_ref()
            .and_then(|inv| inv.extensions.get(&id).cloned());
        let (gone, kept) = if keep {
            (
                folders_of(operation.before.as_ref()),
                folders_of(current.as_ref()),
            )
        } else {
            (
                folders_of(current.as_ref()),
                folders_of(operation.before.as_ref()),
            )
        };
        self.write(inner, paths, |inv| {
            inv.operations.remove(op);
            if !keep {
                match &operation.before {
                    Some(before) => {
                        inv.extensions.insert(id.clone(), before.clone());
                    }
                    None => {
                        inv.extensions.remove(&id);
                    }
                }
            }
            Ok(())
        })?;
        // Only now: a failed write leaves it the window's, to finish again.
        inner.waiting.remove(op);
        for folder in gone.iter().filter(|f| !kept.contains(f)) {
            // Ignored on purpose (EXT-5.1), as above: the record no longer names this copy, and
            // recovery sweeps what is left of it.
            let _ = remove_copy(&paths.root, folder);
        }
        let _ = fs::remove_dir(paths.root.join(STORE).join(&id));
        Ok(())
    }

    // --- Uninstall, enable/disable -------------------------------------------------------------

    /// Moves `id`'s copies out of the way, then removes it from the inventory -- or says why it
    /// cannot (EXT-5.1).
    ///
    /// In that order, and the order is the fix. It used to remove the record and then delete the
    /// folders, discarding the delete's result: on Windows a file of a running extension is
    /// locked, so the delete failed, the command answered success, and the folder stayed at the
    /// root with no record -- where the next listing adopted it as a new, enabled extension. The
    /// extension the person had just uninstalled came back, enabled, with its grants gone.
    ///
    /// A rename is the step that can be trusted: it fails atomically when a file is locked, and
    /// succeeds while handles stay open. So each folder is renamed into `.trash` first. If any
    /// rename fails, the ones already moved go back and the record stays exactly as it was, so
    /// the inventory still describes the disk and the answer is `ExtensionInUse` rather than a
    /// success that was not one.
    /// Which enabled extensions require `id` and would break without it (EXT-5.2).
    ///
    /// Built from the reconciled listing, because that is what says which copies are really there
    /// and readable; the inventory's `disabled` set says which of them are on. An entry whose
    /// manifest will not parse is skipped rather than guessed at -- it is not working now, so
    /// nothing of its is broken by this.
    fn dependents_of(&self, inner: &Inner, listed: &[Listed], id: &str) -> Vec<deps::Dependent> {
        let disabled = |one: &str| {
            inner
                .inventory
                .as_ref()
                .is_some_and(|inv| inv.disabled.contains(one))
        };
        let declared: Vec<(String, deps::Declared)> = listed
            .iter()
            .filter(|one| one.error.is_none())
            .filter_map(|one| {
                let own = one.id.as_deref()?;
                if disabled(own) {
                    return None;
                }
                let value: serde_json::Value =
                    serde_json::from_str(one.manifest.as_deref().unwrap_or("{}")).ok()?;
                Some((own.to_string(), deps::declared(&value, own).ok()?))
            })
            .collect();
        deps::dependents_on(id, declared.iter().map(|(own, d)| (own.as_str(), d)))
    }

    /// Why `id` cannot go away yet, naming who needs it (EXT-5.2).
    ///
    /// The dependents are in the message because the window has to be able to list them: being
    /// told "something depends on this" without being told what is not an answer anyone can act
    /// on. `doing` is the verb, so uninstall and disable read as themselves.
    fn refuse_for_dependents(doing: &str, id: &str, dependents: &[deps::Dependent]) -> String {
        let who = dependents
            .iter()
            .map(|d| format!("{} (needs {} {})", d.id, id, d.range))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "WouldBreakDependents: {id} cannot be {doing} because {} still \
             {} it: {who}. Disable or remove {} first, or repeat this with force.",
            if dependents.len() == 1 {
                "one enabled extension"
            } else {
                "enabled extensions"
            },
            if dependents.len() == 1 {
                "needs"
            } else {
                "need"
            },
            if dependents.len() == 1 { "it" } else { "them" },
        )
    }

    /// Records that dependents were knowingly broken (EXT-5.2), when force was used.
    fn note_broken_dependents(&self, doing: &str, id: &str, dependents: &[deps::Dependent]) {
        if dependents.is_empty() {
            return;
        }
        let who = dependents
            .iter()
            .map(|d| d.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        self.diagnostics().record(
            Event::new("DependentsBroken", "install")
                .extension(id.to_string())
                .detail(format!(
                    "{id} was {doing} with force while {who} still needed it; \
                     those extensions will not load until their requirement is met again."
                )),
        );
    }

    pub fn uninstall(&self, requested: &str, force: bool) -> Result<String, String> {
        let id = canonical_id(requested)
            .ok_or_else(|| format!("InvalidRequest: \"{requested}\" is not an extension id."))?;
        let (mut inner, paths) = self.lock()?;
        self.settle(&mut inner, paths, &id)?;
        let listed = self.reconcile(&mut inner, paths)?.0;
        // Before anything is written or moved (EXT-5.2). Until now the dependents stayed enabled
        // and loaded and began failing every request with `DependencyUnavailable`, which named
        // the dependency but not the removal that took it away.
        let dependents = self.dependents_of(&inner, &listed, &id);
        if !dependents.is_empty() {
            if !force {
                return Err(Self::refuse_for_dependents("uninstalled", &id, &dependents));
            }
            self.note_broken_dependents("uninstalled", &id, &dependents);
        }
        // Read before anything moves: the folders to move are the record's, and the record is
        // what is put back if they will not.
        let record = inner
            .inventory
            .as_ref()
            .and_then(|inv| inv.extensions.get(&id).cloned())
            .ok_or_else(|| {
                format!("UnknownExtension: {id} is not installed in Yavin's extensions folder.")
            })?;
        let mut graves: Vec<(String, PathBuf)> = Vec::new();
        for folder in folders_of(Some(&record)) {
            match entomb(&paths.root, &folder) {
                Ok(Some(grave)) => graves.push((folder, grave)),
                Ok(None) => {}
                Err(why) => {
                    // Back where they were, so the record that stays still describes the disk.
                    for (folder, grave) in graves.iter().rev() {
                        let _ = exhume(&paths.root, folder, grave);
                    }
                    return Err(format!(
                        "ExtensionInUse: {id} could not be uninstalled because its files are in \
                         use ({why}). Close the windows using it, or restart Yavin, and try again."
                    ));
                }
            }
        }
        let written = self.write(&mut inner, paths, |inv| {
            inv.disabled.remove(&id);
            inv.grants.remove(&id);
            profiles::forget_extension(&mut inv.profiles, &id);
            inv.extensions.remove(&id).ok_or_else(|| {
                format!("UnknownExtension: {id} is not installed in Yavin's extensions folder.")
            })
        });
        let record = match written {
            Ok(record) => record,
            Err(why) => {
                // The record could not be written, so the copies are still its: put them back.
                for (folder, grave) in graves.iter().rev() {
                    let _ = exhume(&paths.root, folder, grave);
                }
                return Err(why);
            }
        };
        // Nothing references the tombstones now. A delete that fails here is no longer a
        // correctness problem -- there is no record and nothing discovers `.trash` -- so it is
        // left for the sweep at the next start.
        for (_, grave) in &graves {
            let _ = fs::remove_dir_all(grave);
        }
        let _ = fs::remove_dir(paths.root.join(STORE).join(&id));
        // Its secrets go with it (EXT-13). If the store cannot delete them now, that is said;
        // a later install from another origin still cannot read them (`SecretOwnerChanged`).
        let store = self.secret_store(paths);
        if let Err(why) = store.forget_extension(&id) {
            if store.available() {
                let _ = self.write(&mut inner, paths, |inv| {
                    note(
                        inv,
                        Some(&id),
                        format!(
                            "{id} was uninstalled, but its secrets could not be deleted: {why}"
                        ),
                    );
                    Ok(())
                });
            }
        }
        Ok(display(&join(&paths.root, &record.active.folder)))
    }

    pub fn set_enabled(&self, requested: &str, enabled: bool, force: bool) -> Result<(), String> {
        let id = canonical_id(requested)
            .ok_or_else(|| format!("InvalidRequest: \"{requested}\" is not an extension id."))?;
        let (mut inner, paths) = self.lock()?;
        // Disabling takes a dependency away just as surely as removing it (EXT-5.2). Enabling
        // cannot break anyone, so it is not asked.
        if !enabled {
            let listed = self.reconcile(&mut inner, paths)?.0;
            let dependents = self.dependents_of(&inner, &listed, &id);
            if !dependents.is_empty() {
                if !force {
                    return Err(Self::refuse_for_dependents("disabled", &id, &dependents));
                }
                self.note_broken_dependents("disabled", &id, &dependents);
            }
        }
        self.write(&mut inner, paths, |inv| {
            if enabled {
                inv.disabled.remove(&id);
            } else {
                inv.disabled.insert(id.clone());
            }
            Ok(())
        })
    }

    // --- Profiles (EXT-13) -----------------------------------------------------------------------

    pub fn profiles(&self) -> Result<ProfilesView, String> {
        let (inner, _) = self.lock()?;
        Ok(inner
            .inventory
            .as_ref()
            .ok_or("InstallFailed")?
            .profiles
            .view())
    }

    /// One change to the profiles, written with the inventory or not at all.
    fn change_profiles(
        &self,
        change: impl FnOnce(&mut Inventory) -> Result<(), String>,
    ) -> Result<ProfilesView, String> {
        let (mut inner, paths) = self.lock()?;
        self.write(&mut inner, paths, change)?;
        Ok(inner
            .inventory
            .as_ref()
            .ok_or("InstallFailed")?
            .profiles
            .view())
    }

    pub fn create_profile(&self, name: &str) -> Result<ProfilesView, String> {
        self.change_profiles(|inv| {
            let live = inv.disabled.clone();
            profiles::create(&mut inv.profiles, &live, name).map(|_| ())
        })
    }

    pub fn rename_profile(&self, id: &str, name: &str) -> Result<ProfilesView, String> {
        self.change_profiles(|inv| profiles::rename(&mut inv.profiles, id, name))
    }

    /// Deletes profile `id` and its secrets -- the secrets first: if they cannot be deleted,
    /// the profile is kept (nothing is left that no profile owns).
    pub fn delete_profile(&self, id: &str) -> Result<ProfilesView, String> {
        let (mut inner, paths) = self.lock()?;
        let view = inner
            .inventory
            .as_ref()
            .ok_or("InstallFailed")?
            .profiles
            .clone();
        if id == view.active || id == profiles::DEFAULT || !view.list.contains_key(id) {
            let mut probe = view;
            profiles::delete(&mut probe, id)?;
        }
        // The secrets go with the profile, or the deletion is remembered until they can
        // (EXT-5.4). `forget_profile` was called only while the store was available, so a profile
        // deleted with the store down left its secrets behind for ever -- a profile that no
        // longer exists, with credentials still in the user's credential store, and nothing
        // anywhere that would ever go back for them.
        let store = self.secret_store(paths);
        // A store that is there and refuses the delete is a live error: it is returned, the
        // profile stays, and the user can try again -- nothing is orphaned, because nothing is
        // deleted. A store that cannot be asked at all is the hole: the deletion went ahead and
        // the secrets stayed behind with nothing recording that they had. Those are deferred.
        let deferred = !store.available();
        if !deferred {
            store.forget_profile(id)?;
        }
        self.write(&mut inner, paths, |inv| {
            profiles::delete(&mut inv.profiles, id)?;
            if deferred {
                inv.secrets_to_forget.insert(id.to_string());
            }
            Ok(())
        })?;
        Ok(inner
            .inventory
            .as_ref()
            .ok_or("InstallFailed")?
            .profiles
            .view())
    }

    /// Makes `id` the active profile, in one write: from now on every load and request sees its
    /// enabled set. Its enabled extensions whose required dependency it disables are said
    /// (they do not load: EXT-12) -- the switch is not refused for them.
    pub fn select_profile(&self, id: &str) -> Result<ProfileSwitch, String> {
        let view = self.change_profiles(|inv| {
            let mut live = std::mem::take(&mut inv.disabled);
            let result = profiles::select(&mut inv.profiles, &mut live, id);
            inv.disabled = live;
            result
        })?;
        let (mut inner, paths) = self.lock()?;
        let listed = self.reconcile(&mut inner, paths)?.0;
        let mut unavailable = Vec::new();
        for one in listed.iter().filter(|one| one.error.is_none()) {
            let Some(own) = one.id.as_deref() else {
                continue;
            };
            if inner
                .inventory
                .as_ref()
                .is_some_and(|inv| inv.disabled.contains(own))
            {
                continue;
            }
            let value: serde_json::Value =
                serde_json::from_str(one.manifest.as_deref().unwrap_or("{}")).unwrap_or_default();
            if let Err(why) = load_requirements(&inner, &listed, one, own) {
                if value.get("main").is_some() || why.starts_with("DependencyUnavailable") {
                    unavailable.push(Unavailable {
                        id: own.to_string(),
                        reason: why,
                    });
                }
            }
        }
        for one in &unavailable {
            self.diagnostics().record(
                Event::new("ProfileDependency", "profile")
                    .extension(one.id.clone())
                    .detail(one.reason.clone())
                    .correlation(format!("profile-{id}")),
            );
        }
        Ok(ProfileSwitch {
            profiles: view,
            unavailable,
        })
    }

    /// Sets (`None`: removes) extension `id`'s setting `key` in the active profile -- a
    /// setting it declares, a value valid for it (EXT-18), whatever it replaces.
    pub fn set_profile_setting(
        &self,
        id: &str,
        key: &str,
        value: Option<serde_json::Value>,
    ) -> Result<ProfilesView, String> {
        let (mut inner, paths) = self.lock()?;
        let declared = self.declared_settings(&mut inner, paths, id)?;
        let kind = declared
            .get(key)
            .ok_or_else(|| format!("UnknownSetting: {id} declares no setting \"{key}\"."))?;
        if let Some(value) = &value {
            profiles::check_value(kind, value)
                .map_err(|why| format!("InvalidSetting: {key} {why}."))?;
        }
        self.write(&mut inner, paths, |inv| {
            profiles::set_setting(&mut inv.profiles, id, key, value)
        })?;
        Ok(inner
            .inventory
            .as_ref()
            .ok_or("InstallFailed")?
            .profiles
            .view())
    }

    /// Changes extension `id`'s settings in profile `profile`, all or none, each checked
    /// against what the extension declares and against the value it was made from (EXT-18:
    /// `profiles::apply_settings`). One durable write; the view after it.
    pub fn set_profile_settings(
        &self,
        id: &str,
        profile: &str,
        changes: &[profiles::SettingChange],
    ) -> Result<ProfilesView, String> {
        let (mut inner, paths) = self.lock()?;
        let declared = self.declared_settings(&mut inner, paths, id)?;
        self.write(&mut inner, paths, |inv| {
            profiles::apply_settings(&mut inv.profiles, profile, id, &declared, changes)
        })?;
        Ok(inner
            .inventory
            .as_ref()
            .ok_or("InstallFailed")?
            .profiles
            .view())
    }

    /// The settings the copy of `id` that `list` reports declares (EXT-18) -- installed or
    /// development, enabled or not; refused for one that is not listed usable.
    fn declared_settings(
        &self,
        inner: &mut Inner,
        paths: &Paths,
        requested: &str,
    ) -> Result<BTreeMap<String, profiles::SettingKind>, String> {
        let id = canonical_id(requested)
            .ok_or_else(|| format!("InvalidRequest: \"{requested}\" is not an extension id."))?;
        let (listed, _) = self.reconciled(inner, paths)?;
        let manifest = listed
            .iter()
            .find(|one| one.id.as_deref() == Some(id.as_str()) && one.error.is_none())
            .and_then(|one| one.manifest.as_deref())
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
            .ok_or_else(|| format!("UnknownExtension: {id} is not installed."))?;
        Ok(profiles::declared_settings(&manifest, &id))
    }

    // --- Diagnostics and safe mode (EXT-14) ------------------------------------------------

    /// The diagnostic log, beside the extensions (in memory only until the folder is known).
    pub fn diagnostics(&self) -> &Diagnostics {
        self.diagnostics.get_or_init(|| {
            Diagnostics::in_folder(self.paths().ok().map(|paths| diag::folder_of(&paths.root)))
        })
    }

    /// The files digest of the copy in `folder` (`tree_digest`), computed again only when a
    /// file of it changed (`tree_fingerprint`).
    fn files_digest(&self, folder: &Path) -> Result<String, crate::extension_package::TreeError> {
        let fingerprint = crate::extension_package::tree_fingerprint(folder)?;
        if let Some((seen, digest)) = self
            .digests
            .lock()
            .ok()
            .and_then(|m| m.get(folder).cloned())
        {
            if seen == fingerprint {
                return Ok(digest);
            }
        }
        let digest = crate::extension_package::tree_digest(folder)?;
        if let Ok(mut memo) = self.digests.lock() {
            memo.insert(folder.to_path_buf(), (fingerprint, digest.clone()));
        }
        Ok(digest)
    }

    /// How many times grants changed in this process (EXT-16; never decides anything).
    pub fn grants_revision(&self) -> u64 {
        self.grants_revision.load(Ordering::SeqCst)
    }

    /// Whether safe mode is on.
    ///
    /// The atomic is a fast read of what the inventory says, filled in by `lock()` on the first
    /// load (EXT-5.4). It is only right once that has happened, so every caller asks *after*
    /// the inventory is in hand -- `host_copy` and `authorize` were changed to, and `secrets`
    /// already held it.
    ///
    /// Reading the file here instead was tried and is wrong twice over: `secrets` calls this
    /// with the inventory lock held, and a std mutex is not reentrant; and a plain read believes
    /// a file edited to turn safe mode off, which is exactly what `check_policies` exists to
    /// catch and can only catch under the lock.
    pub fn safe_mode(&self) -> bool {
        self.safe_mode.load(Ordering::SeqCst)
    }

    /// Nothing an extension asks for is allowed while safe mode is on (SEC-04). Loading a copy
    /// was already refused, but an extension already running when it was turned on went on
    /// asking: the window is what stops the host, and until it does -- or if it never does --
    /// every request is refused here, which is what "no extension code runs" has to mean.
    fn refuse_in_safe_mode(&self, id: &str) -> Result<(), Denial> {
        if !self.safe_mode() {
            return Ok(());
        }
        Err(Denial::new(
            "SafeMode",
            format!("safe mode is on: {id} is allowed nothing until it is turned off."),
        ))
    }

    /// Turns safe mode on or off, and keeps it that way across a restart (EXT-5.4).
    ///
    /// On, no extension code loads; what is enabled, installed, granted or signed is untouched.
    /// It used to live in an `AtomicBool` and nowhere else, so restarting Yavin turned it off --
    /// which is the one thing someone who turned it on because an extension was breaking their
    /// editor would not expect. It is written to the inventory, under the same seal as the
    /// disabled set and the grants.
    ///
    /// The atomic is still the fast read, and it is set whether or not the write succeeds: this
    /// run must honour the decision even if it cannot be recorded for the next one.
    pub fn set_safe_mode(&self, on: bool) {
        // Before the swap: from here the atomic holds this run's decision, and no later load
        // may replace it with what the file said when the service started.
        self.safe_mode_decided.store(true, Ordering::SeqCst);
        let changed = self.safe_mode.swap(on, Ordering::SeqCst) != on;
        if changed && on {
            self.diagnostics().record(Event::new("SafeMode", "host"));
        }
        if !changed {
            return;
        }
        let recorded = self.lock().and_then(|(mut inner, paths)| {
            self.write(&mut inner, paths, |inv| {
                inv.safe_mode = on;
                Ok(())
            })
            .map(|_| ())
        });
        if let Err(why) = recorded {
            self.diagnostics()
                .record(Event::new("SafeModeNotRecorded", "host").detail(format!(
                    "safe mode is {} for this run, but could not be recorded for the next: {why}",
                    if on { "on" } else { "off" }
                )));
        }
    }

    /// What `window` may see -- its own records, the application's, and the inventory's
    /// recoveries (EXT-02) -- newest first; for one extension if `extension`.
    pub fn diagnostics_for(&self, window: &str, extension: Option<&str>) -> Vec<Diagnostic> {
        let mut records = self.diagnostics().visible(window, extension);
        if let Ok((inner, _)) = self.lock() {
            if let Some(inv) = inner.inventory.as_ref() {
                for recovery in &inv.recoveries {
                    if extension.is_some_and(|id| recovery.id.as_deref() != Some(id)) {
                        continue;
                    }
                    let meaning = diag::classify("InventoryRecovered");
                    records.push(Diagnostic {
                        at: recovery.at,
                        code: "InventoryRecovered".into(),
                        category: meaning.category,
                        severity: meaning.severity,
                        refusal: meaning.refusal,
                        extension: recovery.id.clone(),
                        version: None,
                        window: None,
                        session: None,
                        phase: "recovery".into(),
                        summary: meaning.summary.into(),
                        remedy: meaning.remedy.map(str::to_string),
                        detail: Some(diag::redact(&recovery.reason)),
                        correlation: None,
                        count: 1,
                        source: "native".into(),
                    });
                }
            }
        }
        records.sort_by_key(|r| std::cmp::Reverse(r.at));
        records.truncate(diag::MAX_RECORDS);
        records
    }

    /// Clears what `window` may see (for one extension if `extension`): its diagnostic
    /// records and the inventory's recovery notes. Nothing else -- no extension, grant, trust
    /// record or secret -- is touched. How many.
    pub fn clear_diagnostics(
        &self,
        window: &str,
        extension: Option<&str>,
    ) -> Result<usize, String> {
        let mut cleared = self.diagnostics().clear(window, extension);
        let (mut inner, paths) = self.lock()?;
        let notes = inner.inventory.as_ref().map_or(0, |inv| {
            inv.recoveries
                .iter()
                .filter(|r| extension.is_none_or(|id| r.id.as_deref() == Some(id)))
                .count()
        });
        if notes > 0 {
            self.write(&mut inner, paths, |inv| {
                inv.recoveries
                    .retain(|r| extension.is_some_and(|id| r.id.as_deref() != Some(id)));
                Ok(())
            })?;
            cleared += notes;
        }
        Ok(cleared)
    }

    // --- Secrets (EXT-13) --------------------------------------------------------------------

    /// Test only: keeps the trust key in `keys` (a store that is unavailable or fails).
    #[cfg(test)]
    pub fn use_trust_keys(&self, keys: std::sync::Arc<dyn crate::extension_trust::TrustKeyStore>) {
        *self.trust_keys.lock().unwrap() = Some(keys);
        *self.trust_key.lock().unwrap() = None;
    }

    /// The trust key for `root` (EXT-19), had once and kept; an error when none can be had.
    fn trust_key(
        &self,
        root: &Path,
    ) -> Result<std::sync::Arc<crate::extension_trust::TrustKey>, String> {
        if let Some(key) = self.trust_key.lock().ok().and_then(|k| k.clone()) {
            return Ok(key);
        }
        let store = self
            .trust_keys
            .lock()
            .ok()
            .and_then(|s| s.clone())
            .unwrap_or_else(crate::extension_trust::platform);
        let (key, note) = store.key(root)?;
        let key = std::sync::Arc::new(key);
        if let Ok(mut kept) = self.trust_key.lock() {
            *kept = Some(key.clone());
        }
        if let (Some(note), Ok(mut notes)) = (note, self.trust_notes.lock()) {
            notes.push(note);
        }
        Ok(key)
    }

    /// A trust record for `copy` of `id`, if a key can be had (else none: it will not run).
    fn seal(
        &self,
        root: &Path,
        id: &str,
        copy: &Copy,
    ) -> Option<crate::extension_trust::TrustRecord> {
        self.trust_key(root)
            .ok()
            .map(|key| key.seal(&trust_facts(id, copy)))
    }

    /// Writes the inventory with what was decided about each extension sealed first (SEC-3).
    /// Every write of permissions or of the disabled set goes through here, so the records and
    /// what they describe are written together or not at all.
    fn save_sealed(&self, paths: &Paths, inventory: &mut Inventory) -> Result<(), String> {
        self.seal_policies(paths, inventory);
        save(paths, inventory)
    }

    /// Seals what was decided about every extension this inventory knows of.
    fn seal_policies(&self, paths: &Paths, inventory: &mut Inventory) {
        let Ok(key) = self.trust_key(&paths.root) else {
            // No key: no copy's own record verifies either, so nothing runs. A record made
            // under no key would be a record anyone could make.
            inventory.policy.clear();
            return;
        };
        let ids: BTreeSet<String> = inventory
            .extensions
            .keys()
            .chain(inventory.grants.keys())
            .chain(inventory.disabled.iter())
            .cloned()
            .collect();
        let mut sealed: BTreeMap<String, crate::extension_trust::TrustRecord> = ids
            .iter()
            .map(|id| {
                let facts = policy_facts(
                    id,
                    inventory.grants.get(id),
                    !inventory.disabled.contains(id),
                );
                (id.clone(), key.seal_policy(&facts))
            })
            .collect();
        // Safe mode is one decision about the whole application rather than about an extension,
        // so it is sealed under a name no extension id can take (EXT-5.4): `is_canonical` wants
        // `publisher.name`, and this has neither.
        sealed.insert(
            SAFE_MODE.to_string(),
            key.seal_policy(&safe_mode_facts(inventory.safe_mode)),
        );
        inventory.policy = sealed;
    }

    /// Checks what the inventory says was decided about each extension against its record
    /// (SEC-3), and refuses what does not verify: the permissions are dropped, so the
    /// extension is allowed nothing until the user allows it again, and it is switched off.
    ///
    /// An inventory with no records at all was written before they existed -- or had them
    /// removed, which comes to the same thing and is why removing them is safe. Its
    /// permissions cannot be told apart from permissions added to the file, so they are not
    /// carried over; the extensions stay installed and switched on, and ask again.
    fn check_policies(&self, paths: &Paths, inventory: &mut Inventory) {
        let Ok(key) = self.trust_key(&paths.root) else {
            return;
        };
        if inventory.policy.is_empty() {
            if !inventory.grants.is_empty() {
                inventory.grants.clear();
                note(
                    inventory,
                    None,
                    "What extensions were allowed to do is now kept with a tag only this Yavin can make, and what was allowed before this update could not be told from what anything else may have written. Extensions are allowed nothing until they ask again."
                        .into(),
                );
            }
            return;
        }
        let ids: BTreeSet<String> = inventory
            .extensions
            .keys()
            .chain(inventory.grants.keys())
            .chain(inventory.disabled.iter())
            .cloned()
            .collect();
        // What to do with each, decided before anything is changed.
        enum Refuse {
            /// Only the switch does not match: the record says the other way, so that is what
            /// the user chose, and it is put back -- off if they switched it off, on if they
            /// switched it on.
            Switch,
            /// The permissions do not match (or the record is for another copy). The extension
            /// is allowed nothing and asks again; its code is not in question, so it stays as
            /// switched on or off as it is.
            Permissions,
            /// There is no record at all, though others have one: one was taken away. Nothing
            /// here can say what was decided, so the extension is switched off as well.
            Gone,
        }
        // Safe mode's own record, checked the same way (EXT-5.4). A file edited to turn it off
        // does not turn it off: the seal says which it was, and the seal is what is believed.
        match inventory.policy.get(SAFE_MODE) {
            Some(record) => {
                let on = inventory.safe_mode;
                if key.verify_policy(&safe_mode_facts(on), record).is_err() {
                    if key.verify_policy(&safe_mode_facts(!on), record).is_ok() {
                        inventory.safe_mode = !on;
                        note(
                            inventory,
                            None,
                            "Whether safe mode was on does not match what Yavin recorded; it is back as you left it."
                                .into(),
                        );
                    } else {
                        // Neither reading verifies: this record is not this key's work. That is
                        // the ordinary state after a key is rotated or replaced, when every
                        // policy record fails the same way -- so it cannot mean safe mode turns
                        // itself on, which would leave the editor with no extensions and a
                        // switch the user never touched.
                        //
                        // Off, the default, and said. Turning safe mode off gains a tamperer
                        // nothing: every extension's own record fails with this one, and those
                        // do fail closed -- each loses its grant and goes back as it was. Safe
                        // mode is a convenience for the person using Yavin, not the thing
                        // keeping unvouched-for code from running.
                        inventory.safe_mode = false;
                        note(
                            inventory,
                            None,
                            "Yavin's record of whether safe mode was on cannot be read, so safe mode is off. Each extension's permissions were checked separately."
                                .into(),
                        );
                    }
                }
            }
            // No record while others have one: written before safe mode was sealed, or had its
            // record taken out. Taking the record out must not be a way to turn safe mode off.
            None if !inventory.policy.is_empty() && inventory.safe_mode => {
                note(
                    inventory,
                    None,
                    "Safe mode is on and Yavin has no record of it being turned on; it stays on until you turn it off."
                        .into(),
                );
            }
            None => {}
        }
        let refused: Vec<(String, Refuse)> = ids
            .into_iter()
            .filter_map(|id| {
                let enabled = !inventory.disabled.contains(&id);
                let grant = inventory.grants.get(&id);
                let record = inventory.policy.get(&id)?;
                let verifies = |enabled: bool| {
                    key.verify_policy(&policy_facts(&id, grant, enabled), record)
                        .is_ok()
                };
                if verifies(enabled) {
                    None
                } else if verifies(!enabled) {
                    Some((id, Refuse::Switch))
                } else {
                    Some((id, Refuse::Permissions))
                }
            })
            .chain(
                // An id with no record of its own, while others have one.
                inventory
                    .extensions
                    .keys()
                    .filter(|id| !inventory.policy.contains_key(*id))
                    .map(|id| (id.clone(), Refuse::Gone))
                    .collect::<Vec<_>>(),
            )
            .collect();
        for (id, refuse) in refused {
            let said = match refuse {
                Refuse::Switch => {
                    if inventory.disabled.contains(&id) {
                        inventory.disabled.remove(&id);
                    } else {
                        inventory.disabled.insert(id.clone());
                    }
                    format!("Whether {id} was switched on does not match what Yavin recorded; it is back as you left it.")
                }
                Refuse::Permissions => {
                    inventory.grants.remove(&id);
                    format!("What {id} was allowed to do does not match what Yavin recorded: it is allowed nothing until you decide again.")
                }
                Refuse::Gone => {
                    inventory.grants.remove(&id);
                    inventory.disabled.insert(id.clone());
                    format!("What was decided about {id} is not in the inventory any more: it is switched off and allowed nothing until you decide again.")
                }
            };
            note(inventory, Some(&id), said);
        }
    }

    /// Test only: another credential store.
    #[cfg(test)]
    pub fn use_secret_backend(&self, backend: std::sync::Arc<dyn SecretBackend>) {
        *self.secret_backend.lock().unwrap() = Some(backend);
    }

    fn secret_store(&self, paths: &Paths) -> SecretStore {
        let backend = self
            .secret_backend
            .lock()
            .ok()
            .and_then(|b| b.clone())
            .unwrap_or_else(crate::extension_secrets::platform);
        SecretStore::new(backend, &paths.root)
    }

    /// A secret request of the code of `copy` (`secrets.get|store|delete`), in `workspace`
    /// (the one its host was started in): allowed for that very copy now (EXT-07: the
    /// `secrets` grant, enabled, still installed, its dependencies there), then done in the OS
    /// store for its owner (its id and origin), the active profile and the scope asked. The
    /// answer is the value for a read; nothing else carries one.
    ///
    /// The check and the operation are one step (EXT-16): the inventory's lock is held across
    /// both, so a revocation, a disable or an update -- each a change of the inventory, under
    /// the same lock -- either comes before the check (the operation is refused) or waits until
    /// the operation is done (it completes, allowed). Once `set_grants` answers, nothing it
    /// revoked is still running.
    pub fn secret(
        &self,
        copy: &HostCopy,
        workspace: Option<&str>,
        method: &str,
        params: &serde_json::Value,
    ) -> Result<serde_json::Value, Denial> {
        let (inner, paths) = self
            .lock()
            .map_err(|why| Denial::new("InventoryUnavailable", why))?;
        let inv = inner
            .inventory
            .as_ref()
            .ok_or_else(|| Denial::new("InventoryUnavailable", "The inventory is not read."))?;
        self.refuse_in_safe_mode(&copy.id)?;
        // Built from the inventory this function is already holding, and deliberately **not**
        // through `authorization()`.
        //
        // `authorization()` falls back to `self.lock()` when nothing is published or when
        // another window has written since, and `inner` is held right here: that second lock is
        // re-entrant on a `std::sync::Mutex` and deadlocks. The window is narrow -- the lock
        // above publishes as it is taken, so only another window writing in between reaches it --
        // and a narrow deadlock is still a deadlock, in the function that answers an extension's
        // request for a secret.
        //
        // Nothing is given up by building it here. This function's contract, in its own doc
        // comment, is that the inventory lock is held across the credential-store call below, so
        // the inventory it holds *is* the current one; and `authorize_in` is still the only
        // thing that decides, so the two callers cannot disagree about a revocation.
        authorize_in(
            &AuthSnapshot::of(inv),
            copy,
            Some(crate::extension_permissions::SECRETS),
        )?;
        let profile = inv.profiles.active.clone();
        // `inner` stays held until the operation is done (see above).
        let refused = |text: String| {
            let (code, message) = text
                .split_once(": ")
                .unwrap_or(("SecretFailed", text.as_str()));
            let code: &'static str = match code {
                "SecretInvalid" => "SecretInvalid",
                "SecretTooLarge" => "SecretTooLarge",
                "SecretCorrupted" => "SecretCorrupted",
                "SecretOwnerChanged" => "SecretOwnerChanged",
                "SecretStorageUnavailable" => "SecretStorageUnavailable",
                _ => "SecretFailed",
            };
            Denial::new(code, message.to_string())
        };
        let scope = SecretScope {
            profile,
            workspace: match params.get("scope").and_then(serde_json::Value::as_str) {
                Some("workspace") => Some(workspace.map(str::to_string).ok_or_else(|| {
                    Denial::new("NoWorkspace", "There is no workspace to keep a secret in.")
                })?),
                _ => None,
            },
        };
        let owner = SecretOwner {
            id: copy.id.clone(),
            origin: copy.origin.clone(),
        };
        let key = params
            .get("key")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let store = self.secret_store(paths);
        match method {
            "secrets.get" => store
                .get(&owner, &scope, key)
                .map(|value| value.map_or(serde_json::Value::Null, serde_json::Value::String))
                .map_err(refused),
            "secrets.store" => {
                let value = params
                    .get("value")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                store
                    .store(&owner, &scope, key, value)
                    .map(|()| serde_json::Value::Null)
                    .map_err(refused)
            }
            "secrets.delete" => store
                .delete(&owner, &scope, key)
                .map(serde_json::Value::Bool)
                .map_err(refused),
            _ => Err(Denial::new(
                "UnknownMethod",
                format!("\"{method}\" is not a secrets method."),
            )),
        }
    }

    // --- Listing and the host's choice ---------------------------------------------------------

    /// Every extension, one entry per id, with the copies it shadows. `legacy_disabled`, the
    /// renderer's IDE-07 disabled list, is brought into the inventory once.
    pub fn list(&self, legacy_disabled: Option<Vec<String>>) -> Result<Listing, String> {
        let (mut inner, paths) = self.lock()?;
        if let Some(ids) = legacy_disabled {
            self.write(&mut inner, paths, |inv| {
                if !inv.disabled_imported {
                    inv.disabled
                        .extend(ids.iter().filter_map(|id| canonical_id(id)));
                    inv.disabled_imported = true;
                }
                Ok(())
            })?;
        }
        let (extensions, skipped) = self.reconcile(&mut inner, paths)?;
        let inventory = inner.inventory.as_ref().ok_or("InstallFailed")?;
        let set_aside = set_aside(&paths.root)
            .into_iter()
            .find(|(_, kept)| differs(kept, inventory))
            .map(|(found, _)| found);
        Ok(Listing {
            root: display(&paths.root),
            extensions,
            skipped,
            disabled: inventory.disabled.iter().cloned().collect(),
            recoveries: inventory.recoveries.clone(),
            profiles: inventory.profiles.view(),
            set_aside,
        })
    }

    /// Restores `file`, an inventory an older Yavin set aside (EXT-21), in place of the one in
    /// use -- which is kept first, byte for byte. Its records are used as they are: every copy
    /// is checked against its own files digest and authenticated trust record as always, and
    /// nothing is vouched for, signed or granted that the inventory did not already hold.
    pub fn restore_set_aside(&self, file: &str) -> Result<Listing, String> {
        {
            let (mut inner, paths) = self.lock()?;
            if !inner.running.is_empty()
                || inner
                    .inventory
                    .as_ref()
                    .is_some_and(|inv| !inv.operations.is_empty())
            {
                return Err(
                    "Busy: an extension is being installed; try again when it is done.".into(),
                );
            }
            let (found, mut inventory) = set_aside(&paths.root)
                .into_iter()
                .find(|(found, _)| found.file == file)
                .ok_or_else(|| format!("SetAsideUnavailable: {file} is not an inventory this Yavin has set aside and can read; nothing was changed."))?;
            let replaced = paths.root.join(format!(
                "{INVENTORY}.replaced-{}.bak",
                ide_workspace::durable::now_millis()
            ));
            if let Ok(current) = fs::read(paths.root.join(INVENTORY)) {
                write_durably(&replaced, &current).map_err(|e| {
                    format!("InventoryUnavailable: the inventory in use could not be kept ({e}); nothing was changed.")
                })?;
            }
            inventory = sanitized(inventory);
            self.check_policies(paths, &mut inventory);
            note(
                &mut inventory,
                None,
                format!(
                    "The extension inventory was restored from {}, {}{}; the one it replaced was kept as {}.",
                    found.file,
                    whose(&found.file),
                    when(found.at),
                    display(&replaced)
                ),
            );
            self.crash("restoring")?;
            self.save_sealed(paths, &mut inventory)?;
            // Durable: the restore has happened and cannot be lost now, which is what makes
            // removing anything safe (EXT-2.1). `recover` completes interrupted operations and
            // sweeps copies the inventory does not name, and it used to run before this save --
            // so a save that failed left the inventory on disk naming folders that were already
            // gone, and the window offering a restore that could no longer work.
            let saved = inventory.clone();
            self.recover(paths, &mut inventory);
            if inventory != saved {
                // `recover` notes what it did, so what is in memory is no longer what was
                // saved. Written again, as `lock` does for the same reason; `recover` is
                // idempotent, so a crash between the two saves is settled at the next start.
                self.save_sealed(paths, &mut inventory)?;
            }
            self.hold(&mut inner, inventory, None);
            mark_set_aside(&paths.root, &found.file, "restored");
        }
        self.grants_revision.fetch_add(1, Ordering::SeqCst);
        self.list(None)
    }

    /// Keeps the inventory in use: `file`, set aside by an older Yavin, is no longer offered.
    /// It is renamed, never deleted.
    pub fn dismiss_set_aside(&self, file: &str) -> Result<Listing, String> {
        {
            let (_inner, paths) = self.lock()?;
            if !set_aside(&paths.root)
                .iter()
                .any(|(found, _)| found.file == file)
            {
                return Err(format!("SetAsideUnavailable: {file} is not an inventory set aside by an older Yavin; nothing was changed."));
            }
            mark_set_aside(&paths.root, file, "dismissed");
        }
        self.list(None)
    }

    /// The user's choice when this Yavin cannot use the inventory (EXT-21): both files are set
    /// aside -- renamed, byte for byte, where a Yavin that reads them finds them -- and an
    /// inventory is rebuilt from the installed copies: disabled, without permissions, and with
    /// no copy's code running until it is reinstalled. Never offered while the inventory is in
    /// use.
    pub fn start_over(&self) -> Result<Listing, String> {
        let paths = self.paths()?;
        {
            let mut inner = self.inner.lock().map_err(|_| {
                "InstallFailed: the extension inventory is unavailable.".to_string()
            })?;
            if inner.inventory.is_some() {
                return Err("InventoryInUse: the extension inventory is in use; there is nothing to set aside.".into());
            }
            match self.load(paths) {
                Err(error) if error.starts_with("InventoryUnsupported") => {}
                Err(error) => return Err(error),
                Ok(_) => return Err("InventoryInUse: this Yavin can use the extension inventory; there is nothing to set aside.".into()),
            }
            let at = ide_workspace::durable::now_millis();
            for name in [INVENTORY, LAST_GOOD] {
                let file = paths.root.join(name);
                let Ok(text) = fs::read_to_string(&file) else {
                    continue;
                };
                let label = match json_version(&text) {
                    Ok(Some(version)) => format!("v{version}"),
                    _ => "corrupt".into(),
                };
                fs::rename(&file, paths.root.join(format!("{name}.{label}-{at}.bak"))).map_err(|e| {
                    format!("InventoryUnrecoverable: {} could not be set aside ({e}); nothing was changed.", display(&file))
                })?;
            }
            let mut inventory = self.rebuild(
                paths,
                "could not be used by this Yavin and was set aside at your request",
            )?;
            self.recover(paths, &mut inventory);
            self.save_sealed(paths, &mut inventory)?;
            self.hold(&mut inner, inventory, None);
        }
        self.grants_revision.fetch_add(1, Ordering::SeqCst);
        self.list(None)
    }

    /// A file of `id`'s copy -- the one `list` reports -- for the window to read: a theme or
    /// snippets (EXT-04). Contained in that folder, a plain file, at most 1 MiB.
    pub fn resource_of(&self, requested: &str, path: &str) -> Result<String, String> {
        let id = canonical_id(requested)
            .ok_or_else(|| format!("UnknownExtension: \"{requested}\" is not an extension id."))?;
        let (mut inner, paths) = self.lock()?;
        let (listed, _) = self.reconciled(&mut inner, paths)?;
        drop(inner);
        let chosen = listed
            .into_iter()
            .find(|one| one.id.as_deref() == Some(id.as_str()) && one.error.is_none())
            .ok_or_else(|| format!("UnknownExtension: {id} is not installed."))?;
        read_resource(Path::new(&chosen.folder), path)
    }

    /// The folder and entry point the host loads for `id` (`host_copy`'s choice), for tests.
    #[cfg(test)]
    pub fn folder_of(&self, requested: &str) -> Result<(PathBuf, String), String> {
        self.host_copy(requested)
            .map(|copy| (PathBuf::from(copy.folder), copy.main))
    }

    // --- Permissions (EXT-07) ------------------------------------------------------------------

    /// Allows exactly `capabilities` for the copy of `id` that `list` reports (an empty list
    /// allows nothing: the grant is removed). Each must be one that copy's manifest requests;
    /// the copy is chosen here, never by the window. `reviewed`: the version the user decided
    /// about -- another copy listed meanwhile (an update) is refused (`ExtensionChanged`).
    /// Returns the state now.
    pub fn set_grants(
        &self,
        requested: &str,
        reviewed: Option<&str>,
        capabilities: &[String],
    ) -> Result<PermissionState, String> {
        let id = canonical_id(requested)
            .ok_or_else(|| format!("InvalidRequest: \"{requested}\" is not an extension id."))?;
        let (mut inner, paths) = self.lock()?;
        let (listed, _) = self.reconcile(&mut inner, paths)?;
        let chosen = listed
            .into_iter()
            .find(|one| one.id.as_deref() == Some(id.as_str()) && one.error.is_none())
            .ok_or_else(|| format!("UnknownExtension: {id} is not installed."))?;
        let (Some(copy), Some(state)) = (chosen.copy, chosen.permissions) else {
            return Err(format!("UnknownExtension: {id} is not installed."));
        };
        if let Some(version) = reviewed.filter(|v| *v != copy.version) {
            return Err(format!(
                "ExtensionChanged: {id} is now version {}, not {version}; review its permissions again.",
                copy.version
            ));
        }
        let mut wanted = BTreeSet::new();
        for capability in capabilities {
            if !state.requested.contains(capability) {
                return Err(format!(
                    "NotRequested: {id} {} does not request \"{capability}\"; only what an extension's manifest requests can be allowed.",
                    copy.version
                ));
            }
            wanted.insert(capability.clone());
        }
        let grant = Grant {
            folder: chosen.folder.clone(),
            version: copy.version.clone(),
            sha256: copy.sha256.clone(),
            capabilities: wanted,
            granted_at: now(),
        };
        self.write(&mut inner, paths, |inv| {
            if grant.capabilities.is_empty() {
                inv.grants.remove(&id);
            } else {
                inv.grants.insert(id.clone(), grant.clone());
            }
            Ok(())
        })?;
        self.grants_revision.fetch_add(1, Ordering::SeqCst);
        let grants = &inner.inventory.as_ref().ok_or("InstallFailed")?.grants;
        let requested: BTreeSet<String> = state.requested.iter().cloned().collect();
        Ok(permission_state(
            &requested,
            state.legacy,
            grants.get(&id),
            &chosen.folder,
            &copy,
        ))
    }

    /// The copy the host loads for `id` (the one `list` reports), with what it requests. A
    /// disabled extension is never loaded (EXT-07, F5).
    pub fn host_copy(&self, requested: &str) -> Result<HostCopy, String> {
        let id = canonical_id(requested)
            .ok_or_else(|| format!("UnknownExtension: \"{requested}\" is not an extension id."))?;
        // The lock first, then the question (EXT-5.4): the first load is what fills the fast
        // read in from the inventory and what checks its seal, so asking before it would answer
        // from an atomic nothing had filled in -- and a restart would run the code that safe
        // mode was turned on to stop.
        let (mut inner, paths) = self.lock()?;
        if self.safe_mode() {
            return Err(format!(
                "SafeMode: safe mode is on: {id}'s code does not run until it is turned off."
            ));
        }
        let (listed, _) = self.reconciled(&mut inner, paths)?;
        // The one place a cached answer is not trusted on its own (EXT-3.2). Everywhere else it
        // is a listing; here it decides which bytes are about to run, so the copy this call is
        // about is checked again -- one tree, not every tree, and the fingerprint memo makes it
        // nothing at all when the files have not been touched. If it no longer matches, the
        // cache is dropped and the whole thing is worked out properly, which is what produces
        // the fallback to the previous version and the record of it.
        let listed = if self.files_bound(&listed, &id, paths, &inner) {
            listed
        } else {
            inner.reconciled = None;
            self.reconcile(&mut inner, paths)?.0
        };
        let disabled = inner
            .inventory
            .as_ref()
            .is_some_and(|inv| inv.disabled.contains(&id));
        if disabled {
            return Err(format!("ExtensionDisabled: {id} is disabled."));
        }
        let chosen = listed
            .iter()
            .find(|one| one.id.as_deref() == Some(id.as_str()) && one.error.is_none())
            .cloned()
            .ok_or_else(|| format!("UnknownExtension: {id} is not installed."))?;
        let manifest = chosen
            .manifest
            .as_deref()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok());
        let main = manifest
            .as_ref()
            .and_then(|value| value.get("main")?.as_str().map(str::to_string))
            .ok_or_else(|| format!("UnsupportedRuntime: {id} has no code (no \"main\")."))?;
        // FEXT-4.3: its author's declaration that it is safe in an untrusted folder. Strictly
        // `true`: a missing, misspelt or non-boolean value is not a declaration.
        let untrusted_workspaces = manifest
            .as_ref()
            .and_then(|value| value.get("capabilities")?.get("untrustedWorkspaces"))
            == Some(&serde_json::Value::Bool(true));
        let runtime = manifest
            .as_ref()
            .and_then(|value| value.get("vsix")?.get("runtime"))
            .filter(|runtime| {
                runtime.get("api").and_then(serde_json::Value::as_str) == Some("vscode")
            })
            .cloned();
        // Only a copy whose files are bound and whose trust record verifies runs (EXT-17,
        // EXT-19); every other is refused, saying why, with the way out.
        if let Some(integrity) = chosen.integrity.as_ref().filter(|i| !i.runs) {
            return Err(match (integrity.state, integrity.reason) {
                ("untrusted", Some("unavailable")) => format!(
                    "TrustStateUnavailable: Yavin's trust key cannot be used, so {id}'s record of verified files cannot be checked and its code does not run."
                ),
                ("untrusted", reason) => format!(
                    "TrustStateInvalid: Yavin could not authenticate its record of {id}'s verified files ({}); its code does not run. Reinstall it.",
                    reason.unwrap_or("mismatch")
                ),
                (_, Some("rebuilt")) => format!(
                    "IntegrityUnverified: {id} was recovered from its folder after Yavin's extension inventory was lost; its files cannot be checked, so its code does not run. Reinstall it."
                ),
                _ => format!(
                    "IntegrityUnverified: {id}'s installed files have never been checked against its package, so its code does not run. Reinstall it to have them checked."
                ),
            });
        }
        let (Some(copy), Some(state)) = (chosen.copy.clone(), chosen.permissions.clone()) else {
            return Err(format!("UnknownExtension: {id} is not installed."));
        };
        // Its API and its dependencies (EXT-12), natively, whatever the window believes.
        let requires = load_requirements(&inner, &listed, &chosen, &id)?;
        let origin = match (
            chosen.source,
            inner
                .inventory
                .as_ref()
                .and_then(|inv| inv.extensions.get(&id)),
        ) {
            ("installed", Some(record)) => secret_origin(&record.active),
            ("installed", None) => "unknown".into(),
            _ => "development".into(),
        };
        let files_sha256 = inner
            .inventory
            .as_ref()
            .and_then(|inv| inv.extensions.get(&id))
            .and_then(|record| record.active.files_sha256.clone());
        Ok(HostCopy {
            id,
            folder: chosen.folder,
            main,
            version: copy.version,
            sha256: copy.sha256,
            stored: copy.stored,
            requested: state.requested.into_iter().collect(),
            origin,
            requires,
            runtime,
            files_sha256,
            untrusted_workspaces,
        })
    }

    /// What `authorize` decides from, without the inventory lock (EXT-3.3).
    ///
    /// The published copy, if anything has read the inventory. If nothing has -- the first
    /// capability-bearing request of a window can arrive before any listing -- then the
    /// inventory is read first, which publishes as it goes, and that is the one call here that
    /// can wait on an install. It happens once per window.
    fn authorization(&self) -> Result<std::sync::Arc<AuthSnapshot>, Denial> {
        let unavailable = |why: String| Denial::new("InventoryUnavailable", why);
        let published = |service: &ExtensionService| {
            service.authorized.lock().ok().and_then(|held| held.clone())
        };
        // Taking the inventory lock is what notices another window's write, and `authorize` no
        // longer takes it -- so without this a revocation made in another window would go on
        // being allowed here until something else in this one happened to read. That is not a
        // race worth having on a capability check, and the existing cross-window test does not
        // catch it: that test calls `written_elsewhere` twice first, and that takes the lock
        // itself, so it passes either way. Found by asking, not by a red test.
        //
        // The cost is the eight-byte generation read this layer exists to make cheap -- not a
        // parse of the inventory, and not the install's lock. `None` means "no idea", which is a
        // write in flight: the snapshot is one decision behind for that moment and the next call
        // settles it, the same answer every other reader of this counter gives.
        if let Some((built_from, snapshot)) = published(self) {
            // Against the generation the snapshot was built from, never against `inner`: an
            // install holds `inner`, so reading it here would wait for exactly the thing this
            // whole mechanism exists to avoid waiting for.
            let moved = self
                .paths()
                .ok()
                .and_then(|paths| inventory_lock(paths).generation())
                .is_some_and(|on_disk| built_from != Some(on_disk));
            if !moved {
                return Ok(snapshot);
            }
        }
        // Dropped before the snapshot is read back, so this never holds two locks at once.
        drop(self.lock().map_err(unavailable)?);
        published(self)
            .map(|(_, snapshot)| snapshot)
            .ok_or_else(|| unavailable("The inventory is not read.".to_string()))
    }

    /// Whether the code of `copy` (what a host loaded) may still act: the extension is enabled
    /// and `copy` is still the copy Yavin uses -- and, for `capability`, its manifest requests
    /// it and it is granted for that very copy. From the inventory in memory, so a revocation,
    /// a disable or an update holds for the next request.
    pub fn authorize(&self, copy: &HostCopy, capability: Option<&str>) -> Result<(), Denial> {
        // The snapshot first (EXT-5.4): it is either published -- which only happens after some
        // operation has taken the lock and filled the fast read in -- or it takes the lock
        // itself. Either way safe mode is known by the time it is asked about, where asking
        // first would have read an atomic nothing had filled in yet.
        let snapshot = self.authorization()?;
        self.refuse_in_safe_mode(&copy.id)?;
        authorize_in(&snapshot, copy, capability)
    }

    /// The disk and the inventory, made to agree; what to list. Root folders the inventory
    /// does not know are adopted; other copies of a recorded id are shadowed; an unusable
    /// active copy falls back to the previous one, or the install is reported broken.
    /// `reconcile`, or what it said last time if nothing has been written since (EXT-3.2).
    ///
    /// For the paths that only read. What this gives up is stated plainly: a copy whose files
    /// are tampered with between two reads is caught at the next write rather than on every
    /// read. That is the trade, and it is a small one -- `authorize` checks the loaded copy's
    /// identity on every single request the extension makes, which is where it matters.
    fn reconciled(&self, inner: &mut Inner, paths: &Paths) -> Result<(Vec<Listed>, usize), String> {
        if let (Some(generation), Some((at, cached))) =
            (inner.generation, inner.reconciled.as_ref())
        {
            if *at == generation {
                return Ok(cached.clone());
            }
        }
        let fresh = self.reconcile(inner, paths)?;
        // `reconcile` writes in its fallback paths, so the generation to key on is the one
        // after it, not before; a generation that is not known yet is not cached under.
        if let Some(generation) = inner.generation {
            inner.reconciled = Some((generation, fresh.clone()));
        }
        Ok(fresh)
    }

    /// Whether the copy `listed` holds for `id` still has the files its record was made for.
    ///
    /// True when there is nothing to check -- no entry, no copy, no recorded digest -- because
    /// the question is whether a cached answer has gone stale, and an answer that never rested
    /// on a digest cannot have. A read that fails for a passing reason also answers true: the
    /// cache is no more wrong than it was a moment ago, and working the whole thing out again
    /// would only reach the same unreadable file.
    ///
    /// The inventory comes from the guard the caller is holding. Taking the lock again here
    /// would wait on the caller for ever.
    fn files_bound(&self, listed: &[Listed], id: &str, paths: &Paths, inner: &Inner) -> bool {
        let Some(entry) = listed
            .iter()
            .find(|one| one.id.as_deref() == Some(id) && one.error.is_none())
        else {
            return true;
        };
        let Some(folder) = entry.copy.as_ref().and_then(|copy| copy.stored.as_ref()) else {
            return true;
        };
        let Some(expected) = inner
            .inventory
            .as_ref()
            .and_then(|inv| inv.extensions.get(id))
            .and_then(|record| record.active.files_sha256.clone())
        else {
            return true;
        };
        match self.files_digest(&join(&paths.root, folder)) {
            Ok(actual) => actual.eq_ignore_ascii_case(&expected),
            Err(error) => error.is_transient(),
        }
    }

    /// Takes a different inventory as the cached one, with what is known about its generation.
    ///
    /// The only way `Inner`'s inventory is replaced, so that what `reconcile` worked out about
    /// the one before it cannot outlive it (EXT-3.2). `restore_set_aside` and `start_over` put a
    /// different inventory in place without the on-disk counter moving under them, so a cache
    /// keyed on the generation alone would have been served for the wrong inventory -- and the
    /// next person to add such a path would have had to notice. Here there is nothing to notice.
    fn hold(&self, inner: &mut Inner, inventory: Inventory, generation: Option<u64>) {
        // Published here because this is the only place a cached inventory is set, and it is
        // reached only after a successful load or a successful save -- so a refused mutation can
        // never be observed as applied, and no future path can set the cache without publishing.
        //
        // Taken before `inner` is given the inventory, so the two cannot be seen disagreeing by a
        // reader that gets between them: a reader holds neither lock and `authorize` is allowed
        // to be one decision behind, never ahead.
        if let Ok(mut published) = self.authorized.lock() {
            *published = Some((
                generation,
                std::sync::Arc::new(AuthSnapshot::of(&inventory)),
            ));
        }
        inner.inventory = Some(inventory);
        inner.generation = generation;
        // Belt and braces, and said so rather than implied: no test can show this line matters,
        // because `reconciled` serves nothing when the generation is unknown and every path
        // that moves the inventory either moves the generation with it or leaves it unknown. It
        // stays because the cheap way to get this wrong is a future path that puts a new
        // inventory in place under a generation it has seen before.
        inner.reconciled = None;
    }

    fn reconcile(&self, inner: &mut Inner, paths: &Paths) -> Result<(Vec<Listed>, usize), String> {
        #[cfg(test)]
        self.reconciles
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = &paths.root;
        // The trust key (EXT-19): each copy's record is checked under it. None to be had: no
        // record verifies, and no extension code runs.
        let key = self.trust_key(root);
        let notes: Vec<String> = self
            .trust_notes
            .lock()
            .map(|mut n| std::mem::take(&mut *n))
            .unwrap_or_default();
        if !notes.is_empty() {
            self.write(inner, paths, |inv| {
                for text in &notes {
                    note(inv, None, text.clone());
                }
                Ok(())
            })?;
        }
        let scan = discover(root);
        let mut skipped = scan.skipped;
        let mut invalid = Vec::new();
        let mut copies: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        for found in scan.extensions {
            let name = Path::new(&found.folder)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let checked = found
                .manifest
                .as_deref()
                .ok_or_else(|| found.error.clone().unwrap_or_default())
                .and_then(identity);
            match checked {
                Ok((id, version)) if folder_ok(&name) => {
                    copies.entry(id).or_default().push((name, version))
                }
                Ok(_) | Err(_) => invalid.push(Listed {
                    id: None,
                    folder: found.folder,
                    error: Some(found.error.or_else(|| checked.err()).unwrap_or_else(|| {
                        "Its folder name cannot be used by Yavin's extensions folder.".into()
                    })),
                    manifest: found.manifest,
                    source: "installed",
                    shadowed: Vec::new(),
                    permissions: None,
                    copy: None,
                    signature: None,
                    integrity: None,
                    replaced: None,
                    provenance: None,
                }),
            }
        }
        let shadow = |folder: &str, version: &str, reason: &str| Shadowed {
            folder: display(&root.join(folder)),
            version: Some(version.to_string()),
            reason: reason.to_string(),
        };
        let mut shadows: BTreeMap<String, Vec<Shadowed>> = BTreeMap::new();
        self.write(inner, paths, |inv| {
            for (id, mut found) in copies {
                if let Some(record) = inv.extensions.get(&id) {
                    let used = folders_of(Some(record));
                    for (folder, version) in found.iter().filter(|(f, _)| !used.contains(f)) {
                        shadows.entry(id.clone()).or_default().push(shadow(
                            folder,
                            version,
                            "Yavin's inventory records another copy of this extension.",
                        ));
                    }
                    continue;
                }
                // Migration: the IDE-09 installer named the folder after the id.
                found.sort_by_key(|(folder, _)| (folder != &id, folder.clone()));
                let (folder, version) = found.remove(0);
                for (other, other_version) in &found {
                    shadows.entry(id.clone()).or_default().push(shadow(
                        other,
                        other_version,
                        "Another copy of this extension in Yavin's extensions folder is used.",
                    ));
                }
                inv.extensions.insert(
                    id,
                    Record {
                        active: Copy {
                            version,
                            folder,
                            sha256: None,
                            source: "unknown".into(),
                            installed_at: now(),
                            signature: None,
                            files_sha256: None,
                            unchecked: Some(Unchecked::Adopted),
                            trust: None,
                        },
                        previous: None,
                        broken: None,
                        replaced: None,
                    },
                );
            }
            Ok(())
        })?;

        let mut listed = Vec::new();
        let records: Vec<(String, Record)> = inner
            .inventory
            .as_ref()
            .map(|inv| inv.extensions.clone().into_iter().collect())
            .unwrap_or_default();
        for (id, record) in records {
            // Three answers, not two (EXT-3.1). "Its files changed" rewrites the inventory and
            // tells the person their copy is not the package that was verified; "it could not be
            // read just now" must do neither, because it says nothing about whether the copy
            // changed. A file held open for a moment by a scanner used to be reported as the
            // first, which downgraded the extension and left the newer copy to be swept.
            let usable = |copy: &Copy| -> Result<String, Unusable> {
                if !folder_ok(&copy.folder) {
                    return Err(Unusable::Changed(
                        "its recorded folder is not inside Yavin's extensions folder".to_string(),
                    ));
                }
                let text = read_copy(&join(root, &copy.folder), &id, Some(&copy.version))
                    .map_err(Unusable::Changed)?;
                // Its files are still the ones put in place (EXT-15): else it is not the copy
                // that was verified -- not used, not listed as signed, its grants not applied.
                if let Some(expected) = &copy.files_sha256 {
                    // A read that failed for a passing reason is tried again, twice, within this
                    // call. Longer than that belongs to the next reconcile and not to a held
                    // lock: nothing else can make progress while this one waits.
                    let mut attempt = 0;
                    let actual = loop {
                        match self.files_digest(&join(root, &copy.folder)) {
                            Ok(digest) => break digest,
                            Err(error) if error.is_transient() && attempt < DIGEST_RETRIES => {
                                attempt += 1;
                                std::thread::sleep(DIGEST_RETRY_WAIT);
                            }
                            Err(error) if error.is_transient() => {
                                return Err(Unusable::Unavailable(error.why().to_string()));
                            }
                            Err(error) => return Err(Unusable::Changed(error.why().to_string())),
                        }
                    };
                    if !actual.eq_ignore_ascii_case(expected) {
                        return Err(Unusable::Changed("its files changed since it was installed (they are not the package that was verified)".to_string()));
                    }
                }
                Ok(text)
            };
            let facts = |copy: &Copy| CopyFacts {
                version: copy.version.clone(),
                sha256: copy.sha256.clone(),
                stored: Some(copy.folder.clone()),
            };
            // A signature record holds only for the bytes it was checked against (EXT-09): one
            // whose SHA-256 is not this copy's is not reported at all.
            // ... and only while its files are bound to those bytes (EXT-17): a copy whose
            // files were never checked keeps its record, unshown, until a reinstall binds them.
            let signature_of = |copy: &Copy| {
                copy.signature.clone().filter(|s| {
                    copy.files_sha256.is_some()
                        && copy
                            .sha256
                            .as_deref()
                            .is_some_and(|sha| s.sha256.eq_ignore_ascii_case(sha))
                        && record_matches_source(s, &copy.source)
                })
            };
            let mut entry = Listed {
                id: Some(id.clone()),
                folder: display(&join(root, &record.active.folder)),
                manifest: None,
                error: None,
                source: "installed",
                shadowed: shadows.remove(&id).unwrap_or_default(),
                permissions: None,
                copy: Some(facts(&record.active)),
                signature: signature_of(&record.active),
                integrity: Some(Integrity::of(&id, &record.active, key.as_deref())),
                replaced: record.replaced.clone(),
                provenance: Some(Provenance::of(&record.active)),
            };
            match usable(&record.active) {
                Ok(text) => {
                    entry.manifest = Some(text);
                    if record.broken.is_some() {
                        self.write(inner, paths, |inv| {
                            if let Some(r) = inv.extensions.get_mut(&id) {
                                r.broken = None;
                            }
                            Ok(())
                        })?;
                    }
                }
                // Not this copy's fault and not this moment's business: the record stays
                // exactly as it is, nothing is written, and the window is told it cannot be
                // read right now rather than that it changed (EXT-3.1).
                Err(Unusable::Unavailable(why)) => {
                    self.diagnostics().record(
                        Event::new("CopyUnavailable", "reconcile")
                            .extension(&id)
                            .version(&record.active.version)
                            .detail(&why),
                    );
                    entry.error = Some(format!(
                        "{id} {} could not be read just now ({why}); nothing was changed. It is tried again when the extensions are next looked at.",
                        record.active.version
                    ));
                }
                Err(Unusable::Changed(why)) => {
                    let fallback = record.previous.as_ref().and_then(|previous| {
                        usable(previous).ok().map(|text| (previous.clone(), text))
                    });
                    match fallback {
                        Some((previous, text)) => {
                            let replaced = Replaced {
                                version: record.active.version.clone(),
                                reason: why.clone(),
                                at: now(),
                            };
                            self.write(inner, paths, |inv| {
                                if let Some(r) = inv.extensions.get_mut(&id) {
                                    r.active = previous.clone();
                                    r.previous = None;
                                    r.broken = None;
                                    r.replaced = Some(replaced.clone());
                                }
                                note(inv, Some(&id), format!(
                                    "{id} {} could not be used ({why}); the previous version, {}, is used instead.",
                                    record.active.version, previous.version
                                ));
                                Ok(())
                            })?;
                            entry.folder = display(&join(root, &previous.folder));
                            entry.manifest = Some(text);
                            entry.copy = Some(facts(&previous));
                            entry.signature = signature_of(&previous);
                            entry.provenance = Some(Provenance::of(&previous));
                            // The fallback is checked on its own (its own record, files).
                            entry.integrity = Some(Integrity::of(&id, &previous, key.as_deref()));
                            entry.replaced = Some(replaced);
                        }
                        None => {
                            let reason = format!("The installed {id} {} cannot be used: {why}. Reinstall or uninstall it.", record.active.version);
                            if record.broken.as_deref() != Some(reason.as_str()) {
                                self.write(inner, paths, |inv| {
                                    if let Some(r) = inv.extensions.get_mut(&id) {
                                        r.broken = Some(reason.clone());
                                    }
                                    note(inv, Some(&id), reason.clone());
                                    Ok(())
                                })?;
                            }
                            entry.error = Some(reason);
                            entry.copy = None;
                            entry.signature = None;
                            entry.integrity = why
                                .starts_with("its files changed")
                                .then(Integrity::changed);
                        }
                    }
                }
            }
            listed.push(entry);
        }
        listed.extend(invalid);

        // Development samples: never recorded; an installed copy takes precedence.
        for development in &paths.development {
            let scan = discover(development);
            skipped += scan.skipped;
            for found in scan.extensions {
                let checked = found
                    .manifest
                    .as_deref()
                    .ok_or_else(|| found.error.clone().unwrap_or_default())
                    .and_then(identity);
                let Ok((id, version)) = checked else {
                    listed.push(Listed {
                        id: None,
                        folder: found.folder,
                        error: found.error.or_else(|| checked.err()),
                        manifest: found.manifest,
                        source: "development",
                        shadowed: Vec::new(),
                        permissions: None,
                        copy: None,
                        signature: None,
                        integrity: None,
                        replaced: None,
                        provenance: None,
                    });
                    continue;
                };
                if let Some(winner) = listed
                    .iter_mut()
                    .find(|one| one.id.as_deref() == Some(id.as_str()))
                {
                    let reason = if winner.source == "installed" {
                        "An installed copy takes precedence over a development copy."
                    } else {
                        "Another development copy of this extension sorts first."
                    };
                    winner.shadowed.push(Shadowed {
                        folder: found.folder,
                        version: Some(version),
                        reason: reason.into(),
                    });
                    continue;
                }
                listed.push(Listed {
                    id: Some(id),
                    folder: found.folder,
                    manifest: found.manifest,
                    error: None,
                    source: "development",
                    shadowed: Vec::new(),
                    permissions: None,
                    copy: Some(CopyFacts {
                        version,
                        sha256: None,
                        stored: None,
                    }),
                    signature: None,
                    integrity: Some(Integrity::development()),
                    replaced: None,
                    provenance: None,
                });
            }
        }
        // What each usable copy requests, and what of it is granted for that very copy. A
        // declaration this Yavin cannot read makes the copy unusable: it is never loaded.
        let grants = &inner.inventory.as_ref().ok_or("InstallFailed")?.grants;
        for entry in &mut listed {
            let (Some(id), Some(copy), None) = (&entry.id, &entry.copy, &entry.error) else {
                continue;
            };
            let manifest = entry
                .manifest
                .as_deref()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                .unwrap_or_default();
            match declared(&manifest, id) {
                Ok(wanted) => {
                    entry.permissions = Some(permission_state(
                        &wanted.requested,
                        wanted.legacy,
                        grants.get(id),
                        &entry.folder,
                        copy,
                    ))
                }
                Err(why) => {
                    entry.error = Some(format!("Its permissions cannot be used: {why}."));
                    entry.copy = None;
                }
            }
        }
        Ok((listed, skipped))
    }
}

/// The window's view of a copy's permissions: what it requests, what of it the grant -- if
/// bound to this very copy -- allows, and a grant for another copy, shown as such.
fn permission_state(
    requested: &BTreeSet<String>,
    legacy: bool,
    grant: Option<&Grant>,
    folder: &str,
    copy: &CopyFacts,
) -> PermissionState {
    let bound = grant.filter(|g| g.binds(folder, &copy.version, copy.sha256.as_deref()));
    PermissionState {
        legacy,
        requested: requested.iter().cloned().collect(),
        granted: bound
            .map(|g| g.capabilities.intersection(requested).cloned().collect())
            .unwrap_or_default(),
        previous: grant.filter(|_| bound.is_none()).map(|g| PreviousGrant {
            version: g.version.clone(),
            granted: g.capabilities.iter().cloned().collect(),
        }),
    }
}

/// An inventory read from disk, without what could name a path outside Yavin's folders: an
/// extension or operation whose id breaks the id rule, an operation key that is not one Yavin
/// makes. (Recorded folders are checked where they are used, `folder_ok`.)
fn sanitized(mut inventory: Inventory) -> Inventory {
    let before = (inventory.extensions.len(), inventory.operations.len());
    inventory.extensions.retain(|id, _| is_canonical(id));
    inventory
        .operations
        .retain(|op, operation| operation_id_ok(op).is_ok() && is_canonical(&operation.id));
    // A grant naming what is not a capability, or for what is not an id, is dropped whole: an
    // unreadable grant allows nothing (EXT-07).
    let grants = inventory.grants.len();
    inventory
        .grants
        .retain(|id, grant| grant.capabilities.iter().all(|c| grantable(id, c)));
    if grants != inventory.grants.len() {
        note(
            &mut inventory,
            None,
            "Extension permissions that are not valid were dropped; those extensions are allowed nothing until they are allowed again.".into(),
        );
    }
    // Profiles that are not valid are made so, and said (EXT-13).
    for why in profiles::normalize(&mut inventory.profiles) {
        note(&mut inventory, None, why);
    }
    if before != (inventory.extensions.len(), inventory.operations.len()) {
        note(
            &mut inventory,
            None,
            "Entries of the extension inventory that are not valid extension ids or install operations were dropped.".into(),
        );
    }
    inventory
}

/// The lock every window takes over the inventory, and the generation counter beside it.
///
/// The same `DocumentLock` the session, trust and grants stores take over theirs: the
/// inventory does its own reading and writing -- it falls back to a last-good copy, keeps what
/// it cannot read byte for byte, and is written as two files -- but the lock it shares with
/// other windows must not be a second implementation of one (A1).
fn inventory_lock(paths: &Paths) -> DocumentLock {
    DocumentLock::beside(&paths.root.join(INVENTORY))
}

/// A refusal from the lock, as the rest of this file reports things.
fn busy_or_failed(error: ide_workspace::shared_store::StoreError) -> String {
    use ide_workspace::shared_store::StoreError;
    match error {
        StoreError::Busy => {
            "Busy: another Yavin window is changing extensions. Try again in a moment.".into()
        }
        StoreError::NotWritable => {
            "InventoryUnavailable: the extension inventory could not be read; nothing was changed."
                .into()
        }
        StoreError::Stale { .. } => {
            "Busy: the extension inventory changed while this was being saved. Try again.".into()
        }
        StoreError::Io(why) => why,
    }
}

/// Both copies, the last-good one first: it is never older than the inventory. Either write
/// failing leaves the inventory as it was -- and, should the inventory's own write fail, the
/// last-good copy is put back as it was too, so it is never ahead with a change that failed.
fn save(paths: &Paths, inventory: &Inventory) -> Result<(), String> {
    let text =
        serde_json::to_string_pretty(inventory).map_err(|e| format!("InstallFailed: {e}"))?;
    let failed =
        |e: String| format!("InstallFailed: the extension inventory could not be saved ({e}).");
    let last_good = paths.root.join(LAST_GOOD);
    let earlier = fs::read(&last_good).ok();
    write_durably(&last_good, text.as_bytes()).map_err(failed)?;
    if let Err(error) = write_durably(&paths.root.join(INVENTORY), text.as_bytes()) {
        let _ = match &earlier {
            Some(bytes) => write_durably(&last_good, bytes),
            None => remove_durably(&last_good),
        };
        return Err(failed(error));
    }
    Ok(())
}

/// An inventory file this Yavin must not act on (EXT-21). It is left where it is, byte for
/// byte: never moved, rewritten, migrated down or rebuilt over.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Unsupported {
    /// Written by a newer Yavin (this version).
    Newer(u32),
    /// A version this Yavin knows, holding what it cannot read -- most likely a newer Yavin's
    /// that did not change the version (EXT-20's `indexSigned` under version 3).
    NotUnderstood(u32),
}

/// `text` (an inventory at `version`) in the current shape: the migration, in one place.
fn parse_inventory(text: &str, version: u32) -> Option<Inventory> {
    let inventory = serde_json::from_str::<Inventory>(text).ok()?;
    match version {
        INVENTORY_VERSION => Some(inventory),
        // Version 6 (EXT-5.4) adds `safeMode` and `secretsToForget`. An older inventory has
        // neither, and the defaults are right for it: safe mode was never written down before, so
        // it was off at every restart whatever the user chose, and no profile deletion can have
        // been deferred because nothing deferred them. `check_policies` finds no safe-mode seal
        // in a version 5 policy map, which with safe mode off is nothing to act on.
        // Version 5 (SEC-3) adds `policy`, which an older inventory has none of: what was
        // allowed before cannot be told from what anything else may have written into the
        // file, so it is not carried over and the extensions ask again (`check_policies`).
        // Version 4 (EXT-21) adds nothing; version 3 (EXT-19) adds only `trust`, which no
        // older copy has: such a copy is unauthenticated and its code does not run until it
        // is reinstalled. No record is made for it here -- a migration never vouches for
        // files it did not check.
        2..=5 => Some(Inventory {
            version: INVENTORY_VERSION,
            ..inventory
        }),
        1 => Some(migrate_v1(inventory)),
        _ => None,
    }
}

/// Reads an inventory file. One a newer Yavin wrote, or one this Yavin cannot read although it
/// knows its version, is refused where it is (EXT-21): before EXT-21 the first was moved aside
/// and the second taken for damage -- moved, and rebuilt over. Only what is not an inventory
/// at all (not JSON, no readable version) is damage: moved aside and recovered as before.
fn read_inventory(file: &Path) -> Result<Loaded<Inventory>, Unsupported> {
    if let Ok(text) = fs::read_to_string(file) {
        if let Ok(Some(version)) = json_version(&text) {
            if version > INVENTORY_VERSION {
                return Err(Unsupported::Newer(version));
            }
            if version >= OLDEST_INVENTORY && parse_inventory(&text, version).is_none() {
                return Err(Unsupported::NotUnderstood(version));
            }
        }
    }
    Ok(read_versioned(
        file,
        INVENTORY_VERSION,
        json_version,
        parse_inventory,
    ))
}

/// Why extensions cannot be used while `what` stays as it is (`InventoryUnsupported`).
fn unsupported(what: &str, why: Unsupported) -> String {
    match why {
        Unsupported::Newer(version) => format!(
            "InventoryUnsupported: {what} was written by a newer Yavin (inventory version {version}; this Yavin reads up to {INVENTORY_VERSION}). It was left exactly as it is, and no extension runs until that Yavin, or a newer one, is installed again -- then your extensions, permissions, profiles and settings are as they were. Nothing needs to be deleted."
        ),
        Unsupported::NotUnderstood(version) => format!(
            "InventoryUnsupported: {what} (inventory version {version}) holds data this Yavin cannot read -- most likely written by a newer Yavin. It was left exactly as it is, and no extension runs until a Yavin that reads it is installed again. Nothing needs to be deleted."
        ),
    }
}

/// A version-1 inventory as version 2 (EXT-17). Nothing is raised: a copy without a files
/// digest is marked unchecked -- `Adopted` (an IDE-09 root folder), `Rebuilt` (a store
/// copy with no recorded source: a rebuild), else `Legacy` (installed before EXT-15). Its
/// signature record, grants, profiles and the rest are kept as they were.
fn migrate_v1(mut inventory: Inventory) -> Inventory {
    inventory.version = INVENTORY_VERSION;
    let mark = |copy: &mut Copy| {
        if copy.files_sha256.is_none() && copy.unchecked.is_none() {
            copy.unchecked = Some(if !copy.folder.starts_with(&format!("{STORE}/")) {
                Unchecked::Adopted
            } else if copy.source == "unknown" {
                Unchecked::Rebuilt
            } else {
                Unchecked::Legacy
            });
        }
    };
    for record in inventory.extensions.values_mut() {
        mark(&mut record.active);
        if let Some(previous) = record.previous.as_mut() {
            mark(previous);
        }
    }
    for operation in inventory.operations.values_mut() {
        if let Some(before) = operation.before.as_mut() {
            mark(&mut before.active);
            if let Some(previous) = before.previous.as_mut() {
                mark(previous);
            }
        }
    }
    inventory
}

/// Whether a newer Yavin's inventory was kept aside here (`inventory.json.v<N>-<ms>.bak`, N
/// past this one's): then a missing inventory is not restored or rebuilt over it (EXT-17).
fn newer_kept_aside(root: &Path) -> Option<u32> {
    fs::read_dir(root).ok()?.flatten().find_map(|entry| {
        let name = entry.file_name().to_string_lossy().into_owned();
        [INVENTORY, LAST_GOOD].iter().find_map(|file| {
            let rest = name.strip_prefix(&format!("{file}.v"))?;
            let version: u32 = rest.split('-').next()?.parse().ok()?;
            (version > INVENTORY_VERSION && name.ends_with(".bak")).then_some(version)
        })
    })
}

/// When an inventory was set aside, said (` on <date>`), from its file's milliseconds.
fn when(at: u64) -> String {
    let days = at / 86_400_000;
    let (y, m, d) = crate::package_trust::civil_from_days(days as i64);
    format!(" on {y:04}-{m:02}-{d:02}")
}

/// The milliseconds of a set-aside inventory's name: `inventory.json.v<N>-<ms>.bak` or
/// `inventory.json.corrupt-<ms>.bak` (and the last-good copy's), as an older Yavin names an
/// inventory it cannot read. A migration's `.v<N>-migrated-` copy, one restored or dismissed,
/// and anything else is not one.
fn set_aside_at(name: &str) -> Option<u64> {
    let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
    [INVENTORY, LAST_GOOD].iter().find_map(|base| {
        let rest = name
            .strip_prefix(&format!("{base}."))?
            .strip_suffix(".bak")?;
        let (label, at) = rest.rsplit_once('-')?;
        // `replaced` is this Yavin's own: what a restore kept of the inventory it replaced
        // (EXT-2.2). Offering it back is what makes a restore something you can go back on --
        // before this, the file was written and then never looked at again, so restoring the
        // wrong inventory was final. `migrated`, `restored` and `dismissed` stay refused: each
        // marks a file that has already been dealt with, and offering one again would be
        // offering the same decision twice.
        let ours = label == "corrupt"
            || label == "replaced"
            || label.strip_prefix('v').is_some_and(digits);
        (ours && digits(at)).then(|| at.parse().ok()).flatten()
    })
}

/// How long a `replaced-*.bak` is offered, and the copies only it names kept with it.
///
/// A bound is not optional here: sparing every copy any restorable backup names is what makes a
/// restore reversible, and without an age the store keeps every version of every extension that
/// was ever installed. Thirty days is long enough to notice that a restore was the wrong one.
const RESTORABLE_FOR_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// Who set a kept inventory aside, for the sentence that says where a restore came from.
///
/// Calling this Yavin's own `replaced-*.bak` "set aside by an older Yavin" was wrong the moment
/// EXT-2.2 made those restorable, and a message that says the wrong thing about where a person's
/// extensions just came from is worse than no message.
fn whose(file: &str) -> &'static str {
    if is_replaced(file) {
        "which this Yavin kept when the inventory was last restored"
    } else {
        "which an older Yavin had set aside"
    }
}

/// Whether `name` is one of this Yavin's own `replaced-*.bak` files.
fn is_replaced(name: &str) -> bool {
    [INVENTORY, LAST_GOOD].iter().any(|base| {
        name.strip_prefix(&format!("{base}."))
            .and_then(|rest| rest.strip_suffix(".bak"))
            .and_then(|rest| rest.rsplit_once('-'))
            .is_some_and(|(label, _)| label == "replaced")
    })
}

/// The inventories older Yavins set aside here that this one reads (in the current shape),
/// newest first -- an inventory before its last-good copy. Read only: nothing is moved.
fn set_aside(root: &Path) -> Vec<(SetAside, Inventory)> {
    let mut found: Vec<(SetAside, Inventory)> = fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let file = entry.file_name().to_string_lossy().into_owned();
            let at = set_aside_at(&file)?;
            let text = fs::read_to_string(entry.path()).ok()?;
            let version = json_version(&text).ok()??;
            if !(OLDEST_INVENTORY..=INVENTORY_VERSION).contains(&version) {
                return None;
            }
            let inventory = parse_inventory(&text, version)?;
            Some((
                SetAside {
                    file,
                    at,
                    version,
                    extensions: inventory.extensions.len(),
                    grants: inventory.grants.len(),
                    profiles: inventory.profiles.list.len(),
                },
                inventory,
            ))
        })
        .collect();
    found.sort_by(|a, b| {
        b.0.at.cmp(&a.0.at).then(
            a.0.file
                .starts_with(LAST_GOOD)
                .cmp(&b.0.file.starts_with(LAST_GOOD)),
        )
    });
    found
}

/// Whether restoring `kept` would change what is installed, enabled, allowed or configured.
fn differs(kept: &Inventory, current: &Inventory) -> bool {
    kept.extensions != current.extensions
        || kept.disabled != current.disabled
        || kept.grants != current.grants
        || kept.profiles != current.profiles
}

/// Renames set-aside `file` to `<…>.<how>.bak`: kept, no longer offered.
fn mark_set_aside(root: &Path, file: &str, how: &str) {
    if let Some(stem) = file.strip_suffix(".bak") {
        let _ = fs::rename(root.join(file), root.join(format!("{stem}.{how}.bak")));
    }
}

/// Whether anything was installed here by an inventory (not just IDE-09's root folders).
fn installed_data(root: &Path) -> bool {
    let nonempty = |folder: &str| {
        fs::read_dir(root.join(folder)).is_ok_and(|mut entries| entries.next().is_some())
    };
    nonempty(STORE) || nonempty(STAGING) || root.join(LAST_GOOD).exists()
}

/// The version of store copy `folder` of `id` if it is one: a plain folder inside the root
/// named `<version>-<sha8>` (or `<version>-<sha256>`, when the short name was another package's:
/// EXT-15), whose manifest is `id` at that version.
fn validated(root: &Path, id: &str, folder: &str) -> Option<String> {
    if !folder_ok(folder) {
        return None;
    }
    let path = join(root, folder);
    if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    let name = folder.rsplit('/').next()?;
    let (version, sha) = name.rsplit_once('-')?;
    let hex =
        matches!(sha.len(), 8 | 64) && sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !hex || crate::extension_package::version_ok(version).is_err() {
        return None;
    }
    let inside = match (root.canonicalize(), path.canonicalize()) {
        (Ok(base), Ok(real)) => real.starts_with(&base),
        _ => false,
    };
    (inside && read_copy(&path, id, Some(version)).is_ok()).then(|| version.to_string())
}

/// Semantic version order (a pre-release before its release); enough to choose the newest copy.
fn version_order(a: &str, b: &str) -> std::cmp::Ordering {
    let parts = |v: &str| {
        let v = v.split('+').next().unwrap_or(v);
        let (core, pre) = match v.split_once('-') {
            Some((core, pre)) => (core.to_string(), Some(pre.to_string())),
            None => (v.to_string(), None),
        };
        let numbers: Vec<u64> = core.split('.').map(|n| n.parse().unwrap_or(0)).collect();
        (numbers, pre)
    };
    let ((a_core, a_pre), (b_core, b_pre)) = (parts(a), parts(b));
    a_core.cmp(&b_core).then_with(|| match (a_pre, b_pre) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(x), Some(y)) => x.cmp(&y),
    })
}

/// Deletes a copy no record uses any more: a store copy, or an IDE-09 folder directly in the
/// root -- never a link, never anything outside the root.
/// Deletes a copy's folder, and says whether it went (EXT-5.1).
///
/// It used to discard `remove_dir_all`'s result, so every caller believed it had worked. Callers
/// that genuinely do not mind -- because a leftover is swept at the next start -- still ignore the
/// answer, but they do so visibly, and the ones that must know now can.
///
/// `Ok(())` when there is nothing of the sort there: a folder already gone is the wanted end.
fn remove_copy(root: &Path, folder: &str) -> std::io::Result<()> {
    if !folder_ok(folder) {
        return Ok(());
    }
    let path = join(root, folder);
    let real_folder = fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir());
    let inside = match (root.canonicalize(), path.canonicalize()) {
        (Ok(base), Ok(real)) => real.starts_with(&base) && real != base,
        _ => false,
    };
    if real_folder && inside {
        return fs::remove_dir_all(&path);
    }
    Ok(())
}

/// Renames `folder` into `.trash`, for a copy on its way out (EXT-5.1).
///
/// `Ok(None)` when there is nothing there to move -- a folder already gone needs no tombstone.
/// The error is the rename's own, which on Windows is what a locked file looks like.
fn entomb(root: &Path, folder: &str) -> std::io::Result<Option<PathBuf>> {
    if !folder_ok(folder) {
        return Ok(None);
    }
    let path = join(root, folder);
    if !fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
        return Ok(None);
    }
    let trash = root.join(TRASH);
    fs::create_dir_all(&trash)?;
    // Unique by time and by a counter, because two uninstalls in one millisecond are a thing and
    // a tombstone that collides would take the other's folder with it.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = folder.replace(['/', '\\'], "-");
    let grave = trash.join(format!(
        "{name}-{}-{n}",
        ide_workspace::durable::now_millis()
    ));
    fs::rename(&path, &grave)?;
    Ok(Some(grave))
}

/// Puts a tombstone back where it came from, when an uninstall could not finish (EXT-5.1).
///
/// Without this a half-done uninstall would leave the record describing folders that have moved:
/// the record stays when the uninstall is refused, so the disk has to stay with it.
fn exhume(root: &Path, folder: &str, grave: &Path) -> std::io::Result<()> {
    let path = join(root, folder);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(grave, &path)
}

/// Yavin's extensions folder, and in development builds the repository's samples.
pub fn paths_of(app: &AppHandle) -> Result<(PathBuf, Vec<PathBuf>), String> {
    let root = app
        .path()
        .app_local_data_dir()
        .map_err(|e| format!("Cannot find Yavin's data folder: {e}"))?
        .join("extensions");
    let mut development = Vec::new();
    if cfg!(debug_assertions) {
        development.push(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("..")
                .join("extensions")
                .join("samples"),
        );
    }
    Ok((root, development))
}

// --- Commands --------------------------------------------------------------------------------

/// The extensions, one per id (the inventory's choice), with shadowed copies and recoveries.
#[tauri::command(async)]
pub fn extensions_list(
    service: State<'_, ExtensionService>,
    legacy_disabled: Option<Vec<String>>,
) -> Result<Listing, String> {
    service.list(legacy_disabled)
}

/// One of an installed extension's files (its themes and snippets: EXT-04), as text.
#[tauri::command(async)]
pub fn extensions_read_resource(
    service: State<'_, ExtensionService>,
    id: String,
    path: String,
) -> Result<String, String> {
    service.resource_of(&id, &path)
}

#[tauri::command(async)]
pub fn extensions_set_enabled(
    service: State<'_, ExtensionService>,
    id: String,
    enabled: bool,
    // `force`: disable it even though enabled extensions still need it (EXT-5.2). An argument
    // rather than a second command, so the refusal and the override cannot drift apart. `Option`
    // so a caller that has not been taught about it still compiles and still gets the refusal.
    force: Option<bool>,
) -> Result<(), String> {
    service.set_enabled(&id, enabled, force.unwrap_or(false))
}

/// What the calling window may see of extensions' diagnostics (EXT-14): newest first.
#[tauri::command(async)]
pub fn extensions_diagnostics(
    webview: tauri::Webview,
    service: State<'_, ExtensionService>,
    id: Option<String>,
) -> Result<Vec<Diagnostic>, String> {
    Ok(service.diagnostics_for(webview.label(), id.as_deref()))
}

/// The redacted report of those, for the user to copy.
#[tauri::command(async)]
pub fn extensions_diagnostics_report(
    webview: tauri::Webview,
    service: State<'_, ExtensionService>,
    id: Option<String>,
) -> Result<String, String> {
    let records = service.diagnostics_for(webview.label(), id.as_deref());
    Ok(diag::render_report(&records, env!("YAVIN_VERSION")))
}

/// Clears what the calling window may see.
#[tauri::command(async)]
pub fn extensions_diagnostics_clear(
    webview: tauri::Webview,
    service: State<'_, ExtensionService>,
    id: Option<String>,
) -> Result<usize, String> {
    service.clear_diagnostics(webview.label(), id.as_deref())
}

/// What the window observed (an activation that timed out, say): one of a few codes,
/// classified and redacted here, marked as the window's -- it decides nothing.
#[tauri::command(async)]
pub fn extensions_diagnostics_note(
    webview: tauri::Webview,
    service: State<'_, ExtensionService>,
    code: String,
    id: Option<String>,
    detail: Option<String>,
) -> Result<Diagnostic, String> {
    let mut event = Event::new(&code, "activation");
    event.extension = id;
    event.detail = detail;
    service
        .diagnostics()
        .record_from_window(webview.label(), event)
}

/// Safe mode (EXT-14): on, no extension code loads (for this run of Yavin).
#[tauri::command(async)]
pub fn extensions_safe_mode(
    service: State<'_, ExtensionService>,
    enabled: Option<bool>,
) -> Result<bool, String> {
    if let Some(on) = enabled {
        service.set_safe_mode(on);
    }
    Ok(service.safe_mode())
}

/// The extension profiles (EXT-13).
#[tauri::command(async)]
pub fn extensions_profiles(service: State<'_, ExtensionService>) -> Result<ProfilesView, String> {
    service.profiles()
}

#[tauri::command(async)]
pub fn extensions_profile_create(
    service: State<'_, ExtensionService>,
    name: String,
) -> Result<ProfilesView, String> {
    service.create_profile(&name)
}

#[tauri::command(async)]
pub fn extensions_profile_rename(
    service: State<'_, ExtensionService>,
    id: String,
    name: String,
) -> Result<ProfilesView, String> {
    service.rename_profile(&id, &name)
}

#[tauri::command(async)]
pub fn extensions_profile_delete(
    service: State<'_, ExtensionService>,
    id: String,
) -> Result<ProfilesView, String> {
    service.delete_profile(&id)
}

#[tauri::command(async)]
pub fn extensions_profile_select(
    service: State<'_, ExtensionService>,
    id: String,
) -> Result<ProfileSwitch, String> {
    service.select_profile(&id)
}

/// Changes an extension's settings in a profile, all or none (EXT-18).
#[tauri::command(async)]
pub fn extensions_profile_settings(
    service: State<'_, ExtensionService>,
    id: String,
    profile: String,
    changes: Vec<profiles::SettingChange>,
) -> Result<ProfilesView, String> {
    service.set_profile_settings(&id, &profile, &changes)
}

#[tauri::command(async)]
pub fn extensions_profile_setting(
    service: State<'_, ExtensionService>,
    id: String,
    key: String,
    value: Option<serde_json::Value>,
) -> Result<ProfilesView, String> {
    service.set_profile_setting(&id, &key, value)
}

/// Allows exactly `capabilities` for an extension's installed copy, the `version` the user
/// reviewed (EXT-07); returns the state.
#[tauri::command(async)]
pub fn extensions_set_grants(
    service: State<'_, ExtensionService>,
    id: String,
    version: String,
    capabilities: Vec<String>,
) -> Result<PermissionState, String> {
    service.set_grants(&id, Some(&version), &capabilities)
}

/// Restores an inventory an older Yavin set aside (EXT-21); the one in use is kept.
#[tauri::command(async)]
pub fn extensions_restore_set_aside(
    service: State<'_, ExtensionService>,
    file: String,
) -> Result<Listing, String> {
    service.restore_set_aside(&file)
}

/// Keeps the inventory in use; the set-aside one is no longer offered (EXT-21).
#[tauri::command(async)]
pub fn extensions_dismiss_set_aside(
    service: State<'_, ExtensionService>,
    file: String,
) -> Result<Listing, String> {
    service.dismiss_set_aside(&file)
}

/// Sets aside an inventory this Yavin cannot use and starts over from the installed copies
/// (EXT-21) -- only at the user's request.
#[tauri::command(async)]
pub fn extensions_start_over(service: State<'_, ExtensionService>) -> Result<Listing, String> {
    service.start_over()
}

#[cfg(test)]
#[path = "extension_service_tests.rs"]
mod tests;
