//! EXT-33 E2: native **consent and capability grants** for the C1 broker.
//!
//! A C1 filter runs only when the user has granted it (deny by default). A grant is created only
//! through a real approval ([`Approver`] -- a native dialog in production), never from anything
//! the renderer or an extension says: there is no API that turns an outside "approved" into a
//! grant. Each grant binds to the extension's identity and installed copy, the program's path and
//! SHA-256, a C1 profile, the scope, and (optionally) a workspace, plus an id for revocation that
//! is never given to a second grant (the mark in the grants file, not a counter in a window, is
//! what guarantees it). What authorises a launch, and what a registration is bound to, is that
//! identity and not the number alone. The authority re-validates every binding at launch; the broker independently
//! re-verifies the program's bytes (§7). A change to the copy, the program or the scope matches
//! no grant, so the user is asked again.
//!
//! Revocation ends the grant's running processes **before it returns** and stops new launches,
//! and it is race-safe against a launch in flight: the authority's lock is held across both the
//! check-and-register at launch and the revoke, so a launch either registers before the revoke
//! (and is then ended) or finds its grant gone (and is refused).
//!
//! Grants are persisted by Yavin alone, as JSON in the app's config folder, through
//! [`crate::shared_store`]: every window on the machine shares that one file, so each change is
//! made under an exclusive lock on the latest contents rather than by writing back a list read
//! earlier. If the store cannot be read, or an entry does not parse, the authority holds no
//! grants and every launch is denied (fail closed). Grants are **separate** from Workspace
//! Trust: trust is necessary (as for every class) but never, by itself, consent to run a
//! program.
//!
//! E2 implements the authority and its enforcement; it does not wire a window command or an
//! extension-facing API (that is E4), and Yavin registers no C1 profiles yet.

use crate::broker::{C1Broker, C1Code, C1Error, C1Output, LaunchObserver, SlotValue};
use crate::sandbox::SandboxedChild;
use crate::shared_store::{Codec, SharedStore, StoreError};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The capability class a grant covers. C1 is the stdin→stdout filter (E1–E4). C2 is a contained
/// server with read-only workspace access (E5): a C2 grant is always bound to a workspace. C3
/// (contained execution) is not grantable here yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Scope {
    C1,
    C2,
}

/// What a C1 grant binds to (§8.2). Everything here is decided natively; none comes from the
/// renderer as an authority.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Grant {
    pub grant_id: u64,
    pub extension_id: String,
    /// The installed copy's identity (version and package hash, EXT-19): an update changes it.
    pub copy_id: String,
    /// The program's canonical path and the SHA-256 it had when granted.
    pub program_path: String,
    pub program_sha256: String,
    pub profile_id: String,
    pub scope: Scope,
    /// The workspace the grant is bound to, or `None` for a C1 filter (its input is stdin, so it
    /// reads no workspace). A bound grant applies only in that workspace.
    pub workspace: Option<String>,
}

/// The launch the broker is about to perform; a grant must match it in every field.
#[derive(Clone, Debug, PartialEq)]
pub struct LaunchKey {
    pub extension_id: String,
    pub copy_id: String,
    pub program_path: String,
    pub program_sha256: String,
    pub profile_id: String,
    pub scope: Scope,
    pub workspace: Option<String>,
}

impl Grant {
    /// Whether this grant authorises `key`: every identity binding equal, and the workspace
    /// either unbound (`None`) or the same.
    fn authorises(&self, key: &LaunchKey) -> bool {
        self.extension_id == key.extension_id
            && self.copy_id == key.copy_id
            && self.program_path == key.program_path
            && self
                .program_sha256
                .eq_ignore_ascii_case(&key.program_sha256)
            && self.profile_id == key.profile_id
            && self.scope == key.scope
            && (self.workspace.is_none() || self.workspace == key.workspace)
    }
}

/// What the user is shown before granting (§8.1). Data only; the [`Approver`] renders it, and the
/// dialog never says "safe" (§8.6).
#[derive(Clone, Debug)]
pub struct ConsentRequest {
    pub extension_id: String,
    pub extension_version: String,
    /// The signer, or `None` for "not signed".
    pub signer: Option<String>,
    pub program_path: String,
    /// The full hash; an approver shows the first 12 hex digits.
    pub program_sha256: String,
    pub bundled: bool,
    pub profile_id: String,
    pub scope: Scope,
    /// The workspace a C2 server would read (shown in the C2 consent); `None` for a C1 filter.
    pub workspace: Option<String>,
}

/// How a grant is approved. The sole authority for creating a grant: nothing the renderer or an
/// extension sends is an input here. A production approver is a native OS dialog
/// ([`DialogApprover`]); tests use a scripted one.
pub trait Approver: Send + Sync {
    /// Shown the request; returns `true` only on the user's explicit approval. Deny by default.
    fn approve(&self, request: &ConsentRequest) -> bool;
}

/// What a revocation ends. [`SandboxedChild`] is the only one in production; it is a trait so
/// that ending the right process -- and only the right one -- can be tested, which a sandboxed
/// process a unit test cannot start would otherwise put out of reach.
pub trait Revocable: Send + Sync {
    /// Ends the process. Idempotent.
    fn end(&self);
}

impl Revocable for SandboxedChild {
    fn end(&self) {
        self.kill()
    }
}

/// A running launch the authority can end on revocation, and the launch it was authorised for.
///
/// The key is kept because a revocation is about one grant, not about a number: ending every
/// launch registered under an id would, if a number ever named two grants, end the other
/// grant's process.
struct Live {
    key: LaunchKey,
    child: Arc<dyn Revocable>,
    flag: Arc<AtomicBool>,
}

/// Whether a launch registered for `key` belongs to `grant`, the grant being revoked. With no
/// grant -- it is already gone from the file, or could not be read -- everything registered
/// under the id is ended, because nothing whose grant has gone may keep running.
fn ends_launch(grant: Option<&Grant>, key: &LaunchKey) -> bool {
    grant.is_none_or(|g| g.authorises(key))
}

/// Holds one of an extension's [`MAX_PER_EXTENSION`] slots while a run is in flight; releases it
/// (under the authority's lock) when dropped, however the run ends.
struct PerExtensionSlot<'a> {
    authority: &'a GrantAuthority,
    extension_id: String,
}

impl<'a> PerExtensionSlot<'a> {
    fn acquire(
        authority: &'a GrantAuthority,
        extension_id: &str,
    ) -> Result<PerExtensionSlot<'a>, C1Error> {
        let taken = authority
            .with_inner(|inner| {
                let count = inner
                    .per_extension
                    .entry(extension_id.to_string())
                    .or_insert(0);
                if *count >= MAX_PER_EXTENSION {
                    false
                } else {
                    *count += 1;
                    true
                }
            })
            .map_err(|e| denied(format!("grants could not be read: {e}")))?;
        if !taken {
            return Err(C1Error {
                code: C1Code::TooManyProcesses,
                message: "this extension is already running as many filters as it may at once."
                    .into(),
                profile: None,
            });
        }
        Ok(PerExtensionSlot {
            authority,
            extension_id: extension_id.to_string(),
        })
    }
}

impl Drop for PerExtensionSlot<'_> {
    fn drop(&mut self) {
        let _ = self.authority.with_inner(|inner| {
            if let Some(count) = inner.per_extension.get_mut(&self.extension_id) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    inner.per_extension.remove(&self.extension_id);
                }
            }
        });
    }
}

/// The most C1 filters one extension may run at once (§11; the host-wide cap of 8 is the
/// broker's). A formatter runs per save or keystroke (debounced); two allow a little overlap.
pub const MAX_PER_EXTENSION: u32 = 2;

/// How a write that gave up because another window was holding the grants file ends. It is
/// there for the user -- "nothing happened, ask again" is the whole of what they need to know
/// -- and it lets a caller tell this answer, which waiting may well mend, from the ones it
/// will not.
pub const NOTHING_CHANGED: &str = "nothing was changed, so it is safe to try again";

/// The grants file's format. Version 0 was a bare JSON array of grants, with no mark saying
/// what ids had been handed out; version 1 is an object that carries both.
const GRANTS_VERSION: u32 = 1;

/// How long one attempt waits for another window's save before it reports `Busy`. Shorter than
/// the shared store's own default, because nothing written here is large: a whole second of
/// being told no is already a window in trouble rather than one merely busy. What each call
/// site below chooses for itself is how long it is prepared to go on asking.
const ONE_ATTEMPT: Duration = Duration::from_secs(1);

/// How long recording a new grant keeps trying. The user approved it a moment ago and is
/// waiting on the answer, and if it will not land the honest thing is to say so and let them
/// approve again -- which is safe, since a grant that was not written is not in force.
const ADD_PATIENCE: Duration = Duration::from_secs(15);

/// How long revoking keeps trying. Longer than adding, because the two are not alike: the
/// processes are already ended and nobody is waiting on a dialog, while a revocation that is
/// never written comes back the next time Yavin starts. Still bounded, so a shutdown that
/// revokes every grant cannot hang on one of them.
const REVOKE_PATIENCE: Duration = Duration::from_secs(30);

/// How long a read keeps trying before it denies. A window saving steadily can keep a reader
/// out too, so this is not nothing; but a denied launch is a save the user repeats, and
/// denying is the fail-closed answer, so it is much shorter than either write.
const READ_PATIENCE: Duration = Duration::from_secs(5);

/// Keeps asking while the answer is `Busy`, up to `patience` in total.
///
/// Retrying `Busy` cannot apply a change twice or lose one: an attempt that comes back `Busy`
/// never took the lock, so it never ran the closure and never wrote a byte. The rest --
/// `NotWritable`, `Stale`, `Io` -- say something that waiting will not mend, and are raised at
/// once.
fn insisting<R>(
    patience: Duration,
    mut attempt: impl FnMut() -> Result<R, StoreError>,
) -> Result<R, StoreError> {
    let deadline = Instant::now() + patience;
    loop {
        match attempt() {
            Err(StoreError::Busy) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5))
            }
            answer => return answer,
        }
    }
}

/// What the user is told when a change to the grants did not happen. `prefix` says which
/// change it was.
fn not_saved(prefix: &str, error: StoreError) -> String {
    match error {
        StoreError::Busy => format!(
            "{prefix}: another window is saving the grants and did not finish in time; {NOTHING_CHANGED}."
        ),
        other => format!("{prefix}: {other}"),
    }
}

/// What the grants file holds: the grants, and the mark that says which ids have been used.
#[derive(Default, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Grants {
    /// [`GRANTS_VERSION`], so a file this release wrote is told from the bare array before it.
    #[serde(default)]
    version: u32,
    #[serde(default)]
    grants: Vec<Grant>,
    /// One past the highest id ever handed out from this file. **Never lowered** -- not when
    /// the grant that had it is revoked, not when the file is rewritten.
    ///
    /// It is in the file, and not in a window, because every window allocates from it and an
    /// id must never name two grants. A window's own counter cannot do that: it starts again
    /// at one in each new window, and the highest id among the grants still in the file falls
    /// back as soon as the newest grant is revoked -- so the next window would hand the number
    /// just freed to an entirely different grant. An id is what a revocation and the
    /// registration a launch does are given, so two grants that answered to one number would
    /// be indistinguishable to both.
    #[serde(default)]
    next_id: u64,
}

impl Grants {
    /// The id for a new grant, and the mark raised past it. Called inside the store's write
    /// lock, so two windows granting at once cannot be given the same number.
    ///
    /// Above the mark and above every id in the file: the first keeps ids from coming round
    /// again after a revocation, the second repairs a file whose mark was lost or written by an
    /// older release.
    fn allocate(&mut self) -> u64 {
        let highest = self.grants.iter().map(|g| g.grant_id).max().unwrap_or(0);
        let id = self.next_id.max(highest + 1);
        self.next_id = id + 1;
        id
    }
}

/// Reads the grants file. Anything unreadable or unparseable is no grants at all (fail closed);
/// a corrupt file is set aside by [`crate::durable`] before anything replaces it.
fn parse_grants(text: &str, version: u32) -> Option<Grants> {
    if version < GRANTS_VERSION {
        // The format before the mark was kept: a bare array. The best this file can then say
        // about what has been handed out is the highest id in it, so the mark starts there --
        // and from the first grant this release records, it is kept properly.
        let grants: Vec<Grant> = serde_json::from_str(text).ok()?;
        let next_id = grants.iter().map(|g| g.grant_id).max().unwrap_or(0) + 1;
        return Some(Grants {
            version: GRANTS_VERSION,
            grants,
            next_id,
        });
    }
    serde_json::from_str(text).ok()
}

fn encode_grants(file: &Grants) -> Result<Vec<u8>, String> {
    let written = Grants {
        version: GRANTS_VERSION,
        ..file.clone()
    };
    serde_json::to_string_pretty(&written)
        .map(String::into_bytes)
        .map_err(|error| error.to_string())
}

fn grants_codec() -> Codec<Grants> {
    Codec {
        current: GRANTS_VERSION,
        version_of: crate::durable::json_version,
        parse: parse_grants,
        encode: encode_grants,
    }
}

struct Inner {
    live: HashMap<u64, Vec<Live>>,
    /// How many filters each extension is running now, for the per-extension cap.
    per_extension: HashMap<String, u32>,
    /// Grants this window revoked and could not write away. The revocation stands here
    /// whatever the file still says, so a grant whose removal would not save is not in force in
    /// the window that revoked it -- it is back only after a restart, which is what the error
    /// the user was shown says. An id lands here only when the write failed, which means the
    /// grant is still in the file, so no other window will give the same id to a new grant.
    unsaved_revocations: HashSet<u64>,
}

/// The native grant authority: it owns the grants, their persistence, and the live processes so a
/// revocation can end them.
pub struct GrantAuthority {
    /// The grants, as every window on the machine shares them.
    grants: SharedStore<Grants>,
    inner: Mutex<Inner>,
}

impl GrantAuthority {
    /// An authority persisting to `file` (in the app's config folder). Grants are read on first
    /// use; an unreadable or corrupt store yields no grants (fail closed).
    pub fn new(file: PathBuf) -> GrantAuthority {
        // The lock beside the grants has to be creatable before the first write, where
        // `write_durably` used to be the one that made the folder.
        if let Some(folder) = file.parent() {
            let _ = std::fs::create_dir_all(folder);
        }
        GrantAuthority {
            grants: SharedStore::new(file, grants_codec()).waiting_up_to(ONE_ATTEMPT),
            inner: Mutex::new(Inner {
                live: HashMap::new(),
                per_extension: HashMap::new(),
                unsaved_revocations: HashSet::new(),
            }),
        }
    }

    fn with_inner<T>(&self, run: impl FnOnce(&mut Inner) -> T) -> Result<T, String> {
        let mut guard = self.inner.lock().map_err(|e| e.to_string())?;
        Ok(run(&mut guard))
    }

    /// The grants in force here: what the file holds now, less any revocation this window could
    /// not write (see [`Inner::unsaved_revocations`]). Fails closed -- a file that cannot be
    /// read, or that another window held past this read's patience, is an error, and every
    /// caller denies on it.
    fn in_force(&self) -> Result<Vec<Grant>, String> {
        let stored = insisting(READ_PATIENCE, || self.grants.read())
            .map_err(|e| format!("grants could not be read: {e}"))?;
        let revoked = self.with_inner(|inner| inner.unsaved_revocations.clone())?;
        Ok(stored
            .grants
            .iter()
            .filter(|g| !revoked.contains(&g.grant_id))
            .cloned()
            .collect())
    }

    /// Whether the grant `grant_id` is in force **and is still the grant that authorises
    /// `key`**, decided with the in-process lock already held: the check a launch registers
    /// behind, so it cannot register after a revoke has decided what to end. Reading the file
    /// here, under that lock, is what makes the two one step -- and a revoke in this window has
    /// already refreshed what this read sees. Fails closed.
    ///
    /// The identity is checked and not only the number. Ids are not reused -- the mark in the
    /// file is what guarantees that -- but this check does not depend on the counter being
    /// right: a number that somehow named a different grant, with a different program or scope,
    /// would still not pass for the one the launch was authorised against.
    fn holds(&self, inner: &Inner, grant_id: u64, key: &LaunchKey) -> bool {
        !inner.unsaved_revocations.contains(&grant_id)
            && insisting(READ_PATIENCE, || self.grants.read()).is_ok_and(|file| {
                file.grants
                    .iter()
                    .any(|g| g.grant_id == grant_id && g.authorises(key))
            })
    }

    /// Records a grant, but **only** if `approver` approves (deny by default). The grant's
    /// identity is what the caller verified natively, never a value from the renderer. A new
    /// approval for the same extension copy, profile, scope and workspace replaces the old grant.
    /// Fails (and records nothing) if the scope is unsupported, approval is withheld, or the store
    /// cannot be written.
    pub fn request(&self, grant: GrantRequest, approver: &dyn Approver) -> Result<Grant, String> {
        match grant.scope {
            Scope::C1 => {}
            // A C2 server reads a workspace, so its grant must name one (deny the ambiguous case).
            Scope::C2 => {
                if grant.workspace.is_none() {
                    return Err("a contained server must be granted a specific workspace.".into());
                }
            }
        }
        let consent = ConsentRequest {
            extension_id: grant.extension_id.clone(),
            extension_version: grant.extension_version.clone(),
            signer: grant.signer.clone(),
            program_path: grant.program_path.clone(),
            program_sha256: grant.program_sha256.clone(),
            bundled: grant.bundled,
            profile_id: grant.profile_id.clone(),
            scope: grant.scope,
            workspace: grant.workspace.clone(),
        };
        if !approver.approve(&consent) {
            return Err("not allowed.".into());
        }
        let made = |grant_id: u64| Grant {
            grant_id,
            extension_id: grant.extension_id.clone(),
            copy_id: grant.copy_id.clone(),
            program_path: grant.program_path.clone(),
            program_sha256: grant.program_sha256.clone(),
            profile_id: grant.profile_id.clone(),
            scope: grant.scope,
            workspace: grant.workspace.clone(),
        };
        // Persist first; keep nothing in memory that is not durably stored (fail closed). The
        // store gives this for free: nothing of what the closure decided is cached until the
        // write has returned.
        let record = insisting(ADD_PATIENCE, || {
            self.grants.update(|file| {
                // Decided on the file's own contents at the moment of the write, not on a copy
                // read earlier: another window may have granted since, and its grant must
                // neither be thrown away nor end up sharing this one's id. The id comes from
                // the mark the file carries, which no revocation lowers, so no number is ever
                // handed to a second grant.
                let record = made(file.allocate());
                // Replace any prior grant for the same copy, profile, scope and workspace.
                file.grants.retain(|g| {
                    !(g.extension_id == record.extension_id
                        && g.copy_id == record.copy_id
                        && g.profile_id == record.profile_id
                        && g.scope == record.scope
                        && g.workspace == record.workspace)
                });
                file.grants.push(record.clone());
                record
            })
        })
        .map_err(|e| not_saved("the grant could not be saved", e))?;
        Ok(record)
    }

    /// The grant that authorises `key`, or [`C1Code::PermissionDenied`] if none does (deny by
    /// default; a changed copy, program, scope or workspace matches nothing).
    pub fn authorize(&self, key: &LaunchKey) -> Result<u64, C1Error> {
        let found = self
            .in_force()
            .map_err(denied)?
            .iter()
            .find(|g| g.authorises(key))
            .map(|g| g.grant_id);
        found.ok_or_else(|| {
            denied(
                "this extension is not allowed to run this filter; it must be allowed first."
                    .to_string(),
            )
        })
    }

    /// Runs the C1 profile for `key` through `broker`, under this authority: it authorises first
    /// (deny by default), then runs with an observer so a revocation ends the process. The broker
    /// still verifies the program's bytes itself.
    pub fn run_c1(
        &self,
        broker: &C1Broker,
        key: &LaunchKey,
        slots: &[SlotValue],
        stdin: &[u8],
        cancel: Arc<AtomicBool>,
    ) -> Result<C1Output, C1Error> {
        let grant_id = self.authorize(key)?;
        // Per-extension cap (the broker holds the host-wide one). Reserved under the lock and
        // released when this run ends, so an extension cannot exceed its share even under a race.
        let _slot = PerExtensionSlot::acquire(self, &key.extension_id)?;
        let observer = AuthorityObserver {
            authority: self,
            grant_id,
            key: key.clone(),
        };
        broker.run_observed(&key.profile_id, slots, stdin, cancel, Some(&observer))
    }

    /// Revokes the grant `grant_id`: it stops new launches and **ends the grant's running
    /// processes before returning** (§8.3, T19). Removing the grant is persisted; the processes
    /// are ended whether or not the write succeeds, and so is the revocation itself as far as
    /// this window is concerned.
    pub fn revoke(&self, grant_id: u64) -> Result<(), String> {
        // End running processes and decide the revocation under the in-process lock, so a
        // launch in flight either registered before this (and is ended here) or finds the grant
        // gone (and is refused).
        let mut inner = self.inner.lock().map_err(|e| e.to_string())?;
        // Which grant this revocation is about, read before anything is ended: a revocation
        // concerns one grant, and ending whatever happens to be registered under a number
        // would, if a number ever named two grants, end the other one's process.
        let target = insisting(READ_PATIENCE, || self.grants.read())
            .ok()
            .and_then(|file| file.grants.iter().find(|g| g.grant_id == grant_id).cloned());
        if let Some(live) = inner.live.remove(&grant_id) {
            let mut others = Vec::new();
            for launch in live {
                if ends_launch(target.as_ref(), &launch.key) {
                    launch.flag.store(false, Ordering::SeqCst);
                    launch.child.end();
                } else {
                    others.push(launch);
                }
            }
            if !others.is_empty() {
                inner.live.insert(grant_id, others);
            }
        }
        // Not an early return, and not conditional on what this window thought the file held:
        // what is removed is decided under the file's lock, on the latest contents, so a grant
        // another window added since is not thrown away with this one. Exactly the one grant
        // this revocation is about is removed, so what is removed and what was ended agree.
        let written = insisting(REVOKE_PATIENCE, || {
            self.grants.update(|file| {
                let at = match &target {
                    Some(grant) => file.grants.iter().position(|g| g == grant),
                    None => file.grants.iter().position(|g| g.grant_id == grant_id),
                };
                if let Some(at) = at {
                    file.grants.remove(at);
                }
            })
        });
        match written {
            Ok(()) => {
                inner.unsaved_revocations.remove(&grant_id);
                Ok(())
            }
            // The processes are ended and the grant is out of force here regardless; only a
            // restart can bring it back, and that is what the user is told.
            Err(error) => {
                inner.unsaved_revocations.insert(grant_id);
                Err(not_saved(
                    "the grant was revoked but the change could not be saved",
                    error,
                ))
            }
        }
    }

    /// The current grants (for a management view or a test).
    pub fn grants(&self) -> Result<Vec<Grant>, String> {
        self.in_force()
    }

    /// Registers a live C2 server `child` under `grant_id` so [`Self::revoke`] ends it. Returns the
    /// run flag to watch: a `false` flag means the grant was already gone (revoked in the race), so
    /// the caller must end the process at once. Mirrors the C1 broker observer's registration, so a
    /// C2 server is revocable by the same authority and the same race rules.
    ///
    /// `key` is the launch the grant was authorised for. It is checked here as well as the id,
    /// and kept, so that this registration belongs to that grant and to no other.
    pub fn note_launch(
        &self,
        grant_id: u64,
        key: &LaunchKey,
        child: Arc<dyn Revocable>,
    ) -> Arc<AtomicBool> {
        self.with_inner(|inner| {
            if !self.holds(inner, grant_id, key) {
                return Arc::new(AtomicBool::new(false));
            }
            let flag = Arc::new(AtomicBool::new(true));
            inner.live.entry(grant_id).or_default().push(Live {
                key: key.clone(),
                child,
                flag: flag.clone(),
            });
            flag
        })
        .unwrap_or_else(|_| Arc::new(AtomicBool::new(false)))
    }
}

/// The fields of a grant the caller asks for, plus the consent details. Separate from [`Grant`]
/// so the id is assigned by the authority, never by the caller.
pub struct GrantRequest {
    pub extension_id: String,
    pub extension_version: String,
    pub signer: Option<String>,
    pub copy_id: String,
    pub program_path: String,
    pub program_sha256: String,
    pub bundled: bool,
    pub profile_id: String,
    pub scope: Scope,
    pub workspace: Option<String>,
}

/// A `PermissionDenied` [`C1Error`] (constructed by field, since the broker's own constructor is
/// private to its module).
fn denied(message: String) -> C1Error {
    C1Error {
        code: C1Code::PermissionDenied,
        message,
        profile: None,
    }
}

/// The broker observer for one authorised launch: it registers the process so a revocation of
/// this grant can end it, and deregisters when it finishes.
struct AuthorityObserver<'a> {
    authority: &'a GrantAuthority,
    grant_id: u64,
    /// The launch the grant was authorised for, so the registration is bound to that grant and
    /// not merely to its number.
    key: LaunchKey,
}

impl LaunchObserver for AuthorityObserver<'_> {
    fn started(&self, child: Arc<SandboxedChild>) -> Arc<AtomicBool> {
        let grant_id = self.grant_id;
        self.authority
            .with_inner(|inner| {
                // If the grant is gone (revoked between authorize and now), or the number now
                // names a different grant, do not register and tell the broker to end the
                // process at once.
                if !self.authority.holds(inner, grant_id, &self.key) {
                    return Arc::new(AtomicBool::new(false));
                }
                let flag = Arc::new(AtomicBool::new(true));
                inner.live.entry(grant_id).or_default().push(Live {
                    key: self.key.clone(),
                    child,
                    flag: flag.clone(),
                });
                flag
            })
            // A poisoned lock fails closed: end the process.
            .unwrap_or_else(|_| Arc::new(AtomicBool::new(false)))
    }

    fn ended(&self, child: &Arc<SandboxedChild>) {
        let grant_id = self.grant_id;
        let _ = self.authority.with_inner(|inner| {
            if let Some(live) = inner.live.get_mut(&grant_id) {
                // The same process, by the address of the thing itself: a registration
                // holds it as `dyn Revocable`, so the two handles are not of one type for
                // `Arc::ptr_eq` even when they point at the same child.
                let ended = Arc::as_ptr(child) as *const ();
                live.retain(|l| Arc::as_ptr(&l.child) as *const () != ended);
                if live.is_empty() {
                    inner.live.remove(&grant_id);
                }
            }
        });
    }
}

/// A production [`Approver`] backed by a native OS dialog (`rfd`). The dialog, not the renderer,
/// is the authority. Not used by tests.
pub struct DialogApprover;

/// The body of the consent dialog (§8.1): the extension, the program's path, signer and the first
/// 12 hash digits, the profile, and the C1 class in plain words. It never says or implies "safe"
/// (§8.6). Factored out so its wording is tested without opening a dialog.
pub(crate) fn consent_body(request: &ConsentRequest) -> String {
    let signer = request.signer.as_deref().unwrap_or("not signed");
    let short: String = request.program_sha256.chars().take(12).collect();
    let origin = if request.bundled {
        "shipped by the extension"
    } else {
        "external"
    };
    match request.scope {
        Scope::C1 => format!(
            "{} {} wants to run a filter:\n\n{}\n{} · {} · {}\nprofile: {}\n\nIt can read the text you send it and return text. It cannot read your files, use the network or start programs.\n\nAllow this?",
            request.extension_id,
            request.extension_version,
            request.program_path,
            signer,
            short,
            origin,
            request.profile_id,
        ),
        // A C2 server reads the workspace. The wording states exactly what that exposes and never
        // claims the server is safe (§8.6): granting access is not a judgement that it is.
        Scope::C2 => format!(
            "{} {} wants to run a background server with read access to this workspace:\n\n{}\n{}\n{} · {} · {}\nprofile: {}\n\nThe server will be able to read any file in this workspace, including secrets such as .env files, credentials, private keys and .git/config. Allowing this does not mean the server is safe -- it only grants the access.\n\nAllow this?",
            request.extension_id,
            request.extension_version,
            request.workspace.as_deref().unwrap_or("(this workspace)"),
            request.program_path,
            signer,
            short,
            origin,
            request.profile_id,
        ),
    }
}

impl Approver for DialogApprover {
    fn approve(&self, request: &ConsentRequest) -> bool {
        let body = consent_body(request);
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Warning)
            .set_title("Allow a filter to run?")
            .set_description(body)
            .set_buttons(rfd::MessageButtons::YesNo)
            .show()
            == rfd::MessageDialogResult::Yes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::AtomicU64;

    /// A folder for one test with a grants file in it, which goes away again when the test
    /// ends however it ends.
    ///
    /// A test that tidies up on its last line tidies up only when it passes, and a suite that
    /// leaves a folder behind for every failure eventually fills the disk it runs on.
    struct Scratch {
        folder: PathBuf,
        file: PathBuf,
    }

    impl std::ops::Deref for Scratch {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.file
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            // A test may have made a file read-only to make a write fail, and Windows will not
            // remove one of those: clear it first, because a folder left behind is left behind
            // however the test ended.
            if let Ok(entries) = std::fs::read_dir(&self.folder) {
                for entry in entries.flatten() {
                    if let Ok(metadata) = entry.metadata() {
                        let mut mode = metadata.permissions();
                        if mode.readonly() {
                            // Windows is the only platform here, and clearing the read-only
                            // attribute is the whole point: this is a scratch file in the
                            // temporary folder, about to be removed.
                            #[allow(clippy::permissions_set_readonly_false)]
                            mode.set_readonly(false);
                            let _ = std::fs::set_permissions(entry.path(), mode);
                        }
                    }
                }
            }
            let _ = std::fs::remove_dir_all(&self.folder);
        }
    }

    /// Makes `file` refuse to be replaced, so a write through it fails the way any storage
    /// failure would, while it can still be read.
    fn read_only(file: &Path, readonly: bool) {
        let mut mode = std::fs::metadata(file).unwrap().permissions();
        mode.set_readonly(readonly);
        std::fs::set_permissions(file, mode).unwrap();
    }

    fn temp(label: &str) -> Scratch {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let folder = std::env::temp_dir().join(format!(
            "yavin-grants-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("grants.json");
        Scratch { folder, file }
    }

    /// Keeps asking while the answer is that another window was saving and nothing was changed.
    ///
    /// A lock every window on the machine shares cannot promise that contention never happens,
    /// so the authority gives up after its own patience and says so plainly; a caller that
    /// cares more than that says so by asking again, which is safe precisely because nothing
    /// was written. Anything else is a real failure and is raised at once rather than retried.
    fn insisting<R>(what: &str, mut attempt: impl FnMut() -> Result<R, String>) -> R {
        let deadline = Instant::now() + Duration::from_secs(180);
        let mut attempts = 0usize;
        loop {
            attempts += 1;
            match attempt() {
                Ok(outcome) => return outcome,
                Err(error) if error.contains(NOTHING_CHANGED) && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(error) => panic!("{what} gave up after {attempts} attempts: {error}"),
            }
        }
    }

    /// As many windows as the machine can genuinely run at once. Two windows fighting over one
    /// core is not the contention this is for, and the number of grants written is fixed
    /// whatever this comes to, so what the count at the end proves does not change with it.
    fn windows() -> usize {
        std::thread::available_parallelism()
            .map_or(2, |cores| cores.get())
            .clamp(2, 6)
    }

    /// Stands in for a sandboxed process, which a unit test cannot start. Only records that it
    /// was ended -- which is the whole of what a revocation does to one.
    #[derive(Default)]
    struct Stub(AtomicBool);

    impl Stub {
        fn ended(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }

    impl Revocable for Stub {
        fn end(&self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// An approver that answers a scripted yes/no and records every request it was shown.
    struct Fake {
        yes: bool,
        shown: Mutex<Vec<ConsentRequest>>,
    }
    impl Fake {
        fn new(yes: bool) -> Fake {
            Fake {
                yes,
                shown: Mutex::new(Vec::new()),
            }
        }
    }
    impl Approver for Fake {
        fn approve(&self, request: &ConsentRequest) -> bool {
            self.shown.lock().unwrap().push(request.clone());
            self.yes
        }
    }

    fn req(ext: &str, copy: &str, program: &str, hash: &str, profile: &str) -> GrantRequest {
        GrantRequest {
            extension_id: ext.into(),
            extension_version: "1.0.0".into(),
            signer: None,
            copy_id: copy.into(),
            program_path: program.into(),
            program_sha256: hash.into(),
            bundled: true,
            profile_id: profile.into(),
            scope: Scope::C1,
            workspace: None,
        }
    }

    fn req_c2(ext: &str, copy: &str, workspace: Option<&str>) -> GrantRequest {
        GrantRequest {
            extension_id: ext.into(),
            extension_version: "1.0.0".into(),
            signer: None,
            copy_id: copy.into(),
            program_path: "server.exe".into(),
            program_sha256: "aa".into(),
            bundled: true,
            profile_id: "srv".into(),
            scope: Scope::C2,
            workspace: workspace.map(str::to_string),
        }
    }

    fn key(ext: &str, copy: &str, program: &str, hash: &str, profile: &str) -> LaunchKey {
        LaunchKey {
            extension_id: ext.into(),
            copy_id: copy.into(),
            program_path: program.into(),
            program_sha256: hash.into(),
            profile_id: profile.into(),
            scope: Scope::C1,
            workspace: None,
        }
    }

    #[test]
    fn nothing_is_authorized_without_a_grant() {
        let file = temp("deny");
        let a = GrantAuthority::new(file.to_path_buf());
        let e = a
            .authorize(&key("ext", "c1", "p.exe", "aa", "fmt"))
            .unwrap_err();
        assert_eq!(e.code, C1Code::PermissionDenied);
    }

    #[test]
    fn a_grant_exists_only_after_approval() {
        let file = temp("approve");
        let a = GrantAuthority::new(file.to_path_buf());
        let no = Fake::new(false);
        assert!(a
            .request(req("ext", "c1", "p.exe", "aa", "fmt"), &no)
            .is_err());
        assert!(a.grants().unwrap().is_empty());
        assert!(a
            .authorize(&key("ext", "c1", "p.exe", "aa", "fmt"))
            .is_err());
        assert_eq!(no.shown.lock().unwrap().len(), 1, "the user was asked");

        let yes = Fake::new(true);
        let grant = a
            .request(req("ext", "c1", "p.exe", "aa", "fmt"), &yes)
            .unwrap();
        assert_eq!(grant.scope, Scope::C1);
        assert!(a.authorize(&key("ext", "c1", "p.exe", "aa", "fmt")).is_ok());
    }

    #[test]
    fn the_consent_names_the_program_and_never_says_safe() {
        let r = ConsentRequest {
            extension_id: "acme.fmt".into(),
            extension_version: "2.1.0".into(),
            signer: Some("Acme Inc".into()),
            program_path: "C:/ext/clang-format.exe".into(),
            program_sha256: "0123456789abcdeffedcba".into(),
            bundled: true,
            profile_id: "clang-format.stdin".into(),
            scope: Scope::C1,
            workspace: None,
        };
        let body = consent_body(&r).to_lowercase();
        assert!(body.contains("c:/ext/clang-format.exe"));
        assert!(body.contains("0123456789ab"), "first 12 hash digits");
        assert!(!body.contains("0123456789abc"), "not more than 12");
        assert!(body.contains("clang-format.stdin"));
        assert!(body.contains("cannot read your files"));
        for forbidden in ["safe", "verified", "trusted"] {
            assert!(
                !body.contains(forbidden),
                "consent must not say {forbidden:?}"
            );
        }
    }

    #[test]
    fn the_c2_consent_names_the_workspace_and_its_secret_exposure_and_never_says_safe() {
        let r = ConsentRequest {
            extension_id: "acme.srv".into(),
            extension_version: "3.0.0".into(),
            signer: None,
            program_path: "C:/ext/server.exe".into(),
            program_sha256: "abcdef0123456789".into(),
            bundled: true,
            profile_id: "lsp.server".into(),
            scope: Scope::C2,
            workspace: Some("C:/work/project".into()),
        };
        let body = consent_body(&r);
        let lower = body.to_lowercase();
        assert!(body.contains("C:/work/project"), "names the workspace");
        assert!(lower.contains("read access to this workspace"));
        for secret in [".env", "credentials", "private keys", ".git/config"] {
            assert!(lower.contains(secret), "names {secret:?}");
        }
        assert!(
            lower.contains("does not mean the server is safe"),
            "states that access is not a safety judgement"
        );
        // It must never *claim* safety/trust/verification.
        assert!(!lower.contains("is safe to"), "no safety claim");
        for forbidden in ["verified", "trusted"] {
            assert!(!lower.contains(forbidden), "must not say {forbidden:?}");
        }
    }

    #[test]
    fn a_c2_grant_requires_a_workspace() {
        let file = temp("c2-ws");
        let a = GrantAuthority::new(file.to_path_buf());
        assert!(
            a.request(req_c2("ext", "c1", None), &Fake::new(true))
                .is_err(),
            "a C2 grant without a workspace is refused"
        );
        assert!(a.grants().unwrap().is_empty());
        let granted = a.request(req_c2("ext", "c1", Some("C:/work/a")), &Fake::new(true));
        assert!(granted.is_ok(), "a C2 grant with a workspace is accepted");
        assert_eq!(granted.unwrap().scope, Scope::C2);
    }

    #[test]
    fn a_c2_grant_authorizes_only_its_own_workspace() {
        let file = temp("c2-auth");
        let a = GrantAuthority::new(file.to_path_buf());
        a.request(req_c2("ext", "c1", Some("C:/work/a")), &Fake::new(true))
            .unwrap();
        let mut here = LaunchKey {
            extension_id: "ext".into(),
            copy_id: "c1".into(),
            program_path: "server.exe".into(),
            program_sha256: "aa".into(),
            profile_id: "srv".into(),
            scope: Scope::C2,
            workspace: Some("C:/work/a".into()),
        };
        assert!(a.authorize(&here).is_ok(), "its own workspace");
        here.workspace = Some("C:/work/b".into());
        assert!(a.authorize(&here).is_err(), "another workspace");
        here.workspace = Some("C:/work/a".into());
        here.scope = Scope::C1;
        assert!(a.authorize(&here).is_err(), "another scope");
    }

    #[test]
    fn a_changed_copy_program_or_profile_needs_reapproval() {
        let file = temp("change");
        let a = GrantAuthority::new(file.to_path_buf());
        a.request(req("ext", "c1", "p.exe", "aa", "fmt"), &Fake::new(true))
            .unwrap();
        assert!(a.authorize(&key("ext", "c1", "p.exe", "aa", "fmt")).is_ok());
        assert!(
            a.authorize(&key("ext", "c2", "p.exe", "aa", "fmt"))
                .is_err(),
            "updated copy"
        );
        assert!(
            a.authorize(&key("ext", "c1", "p.exe", "bb", "fmt"))
                .is_err(),
            "changed program"
        );
        assert!(
            a.authorize(&key("ext", "c1", "p.exe", "aa", "other"))
                .is_err(),
            "other profile"
        );
        assert!(
            a.authorize(&key("ext", "c1", "q.exe", "aa", "fmt"))
                .is_err(),
            "other path"
        );
    }

    #[test]
    fn a_grant_is_not_reused_across_extensions_or_installs() {
        let file = temp("reuse");
        let a = GrantAuthority::new(file.to_path_buf());
        a.request(req("ext.one", "c1", "p.exe", "aa", "fmt"), &Fake::new(true))
            .unwrap();
        assert!(
            a.authorize(&key("ext.two", "c1", "p.exe", "aa", "fmt"))
                .is_err(),
            "other extension"
        );
        assert!(
            a.authorize(&key("ext.one", "other-install", "p.exe", "aa", "fmt"))
                .is_err(),
            "other install"
        );
    }

    #[test]
    fn a_workspace_bound_grant_applies_only_there() {
        let file = temp("ws");
        let a = GrantAuthority::new(file.to_path_buf());
        let mut bound = req("ext", "c1", "p.exe", "aa", "fmt");
        bound.workspace = Some("C:/work/a".into());
        a.request(bound, &Fake::new(true)).unwrap();
        let mut here = key("ext", "c1", "p.exe", "aa", "fmt");
        here.workspace = Some("C:/work/a".into());
        assert!(a.authorize(&here).is_ok());
        let mut elsewhere = key("ext", "c1", "p.exe", "aa", "fmt");
        elsewhere.workspace = Some("C:/work/b".into());
        assert!(
            a.authorize(&elsewhere).is_err(),
            "a bound grant is not used elsewhere"
        );
    }

    #[test]
    fn grants_persist_across_a_restart() {
        let file = temp("persist");
        {
            let a = GrantAuthority::new(file.to_path_buf());
            a.request(req("ext", "c1", "p.exe", "aa", "fmt"), &Fake::new(true))
                .unwrap();
        }
        let b = GrantAuthority::new(file.to_path_buf());
        assert!(b.authorize(&key("ext", "c1", "p.exe", "aa", "fmt")).is_ok());
    }

    // --- several windows, one grants file --------------------------------------------------

    /// Every grant reported as granted is in the file afterwards, however many windows were
    /// granting at the time.
    ///
    /// Each window reads the grants, adds one, and writes the lot back. Two that do so at once
    /// both read the same list and the second write decides: whatever the first window's user
    /// approved is gone, with nothing on screen to say so -- and a grant that silently
    /// disappears is an extension the user allowed and that no longer runs, or (on the revoke
    /// side below) one they disallowed and that does.
    #[test]
    fn grants_from_every_window_at_once_are_all_in_the_file() {
        let file = temp("many-windows");
        let path = file.to_path_buf();
        let path = &path;
        let windows = windows();
        let each = 8usize;
        std::thread::scope(|scope| {
            for window in 0..windows {
                scope.spawn(move || {
                    // Its own authority over the one file: one Yavin window each.
                    let authority = GrantAuthority::new(path.clone());
                    for n in 0..each {
                        // A profile of its own, so none of these replaces another: a new
                        // approval for the same copy, profile, scope and workspace is meant
                        // to replace the earlier grant.
                        let profile = format!("fmt-{window}-{n}");
                        insisting("a grant", || {
                            authority.request(
                                req("ext", "c1", "p.exe", "aa", &profile),
                                &Fake::new(true),
                            )
                        });
                    }
                });
            }
        });
        // A window that starts now, with nothing cached, reads what is actually on disk.
        let all = GrantAuthority::new(path.clone()).grants().unwrap();
        let profiles: std::collections::BTreeSet<&str> =
            all.iter().map(|g| g.profile_id.as_str()).collect();
        assert_eq!(
            profiles.len(),
            windows * each,
            "{} grants were approved and saved; the file holds {}",
            windows * each,
            all.len()
        );
        let ids: std::collections::BTreeSet<u64> = all.iter().map(|g| g.grant_id).collect();
        assert_eq!(ids.len(), all.len(), "each grant with an id of its own");
    }

    /// One window granting while another revokes: neither change is lost. The revoke is of a
    /// grant the other window never touches, so both results have to be there at the end.
    #[test]
    fn a_grant_added_in_one_window_survives_a_revoke_in_another() {
        let file = temp("add-and-revoke");
        let one = GrantAuthority::new(file.to_path_buf());
        let two = GrantAuthority::new(file.to_path_buf());
        // Something for `two` to revoke, recorded before either window does anything else.
        let doomed = one
            .request(req("ext", "c1", "p.exe", "aa", "old"), &Fake::new(true))
            .unwrap();

        std::thread::scope(|scope| {
            scope.spawn(|| {
                insisting("a grant", || {
                    one.request(req("ext", "c1", "p.exe", "aa", "new"), &Fake::new(true))
                })
            });
            scope.spawn(|| insisting("a revoke", || two.revoke(doomed.grant_id)));
        });

        let all = GrantAuthority::new(file.to_path_buf()).grants().unwrap();
        let profiles: Vec<&str> = all.iter().map(|g| g.profile_id.as_str()).collect();
        assert_eq!(
            profiles,
            ["new"],
            "the new grant stands and the revoked one is gone"
        );
    }

    /// A revoke whose write will not land still takes the grant out of force in the window
    /// that revoked it, and says what happened.
    ///
    /// Ending the processes and dropping the grant are not conditional on the save: a
    /// revocation that reported a failure and then went on authorising launches would be the
    /// worst of both answers. What the user is told is that it is back after a restart, and
    /// that is exactly what the untouched file gives them.
    #[test]
    fn a_revoke_that_cannot_be_saved_still_puts_the_grant_out_of_force() {
        let file = temp("revoke-unwritable");
        let a = GrantAuthority::new(file.to_path_buf());
        let grant = a
            .request(req("ext", "c1", "p.exe", "aa", "fmt"), &Fake::new(true))
            .unwrap();
        // Readable, so the grants are found and the removal is decided -- but not replaceable.
        read_only(&file, true);

        let error = a.revoke(grant.grant_id).unwrap_err();
        assert!(error.contains("could not be saved"), "{error}");
        assert!(
            !error.contains(NOTHING_CHANGED),
            "a failure that waiting will not mend is not offered as retryable: {error}"
        );
        assert!(
            a.authorize(&key("ext", "c1", "p.exe", "aa", "fmt"))
                .is_err(),
            "revoked here, whatever the file still says"
        );
        assert!(
            a.grants().unwrap().is_empty(),
            "and gone from the list the user is shown"
        );

        read_only(&file, false);
        let restarted = GrantAuthority::new(file.to_path_buf());
        assert!(
            restarted
                .authorize(&key("ext", "c1", "p.exe", "aa", "fmt"))
                .is_ok(),
            "the file was left exactly as it was, so a restart does bring the grant back"
        );
    }

    /// Two windows granting at once never hand out the same id, so revoking one of their
    /// grants cannot end the other's. The id comes from what the file holds at the moment of
    /// the write, and never goes back below one this window has already given out.
    #[test]
    fn an_id_is_never_given_to_two_grants() {
        let file = temp("ids");
        let one = GrantAuthority::new(file.to_path_buf());
        let two = GrantAuthority::new(file.to_path_buf());
        let first = one
            .request(req("ext", "c1", "p.exe", "aa", "one"), &Fake::new(true))
            .unwrap();
        // `two` has never read the file: it must still not reuse `first`'s id.
        let second = two
            .request(req("ext", "c1", "p.exe", "aa", "two"), &Fake::new(true))
            .unwrap();
        assert_ne!(first.grant_id, second.grant_id);
        // Revoking one of them leaves the other exactly where it was.
        one.revoke(second.grant_id).unwrap();
        let left = one.grants().unwrap();
        assert_eq!(
            left.iter().map(|g| g.grant_id).collect::<Vec<u64>>(),
            [first.grant_id],
            "the other window's grant was not revoked with it"
        );
        // Within a window an id still only ever goes up, so nothing it has handed out comes
        // round again.
        let third = one
            .request(req("ext", "c1", "p.exe", "aa", "three"), &Fake::new(true))
            .unwrap();
        assert!(third.grant_id > first.grant_id, "ids only ever go up");
    }

    /// An id is not handed out again after the grant that had it is revoked -- not by the
    /// window that revoked it, and not by a window that starts afterwards and so has no memory
    /// of it at all. The mark the file carries is what both of them allocate from.
    ///
    /// Without it, the highest id a window can see is the highest among the grants still in the
    /// file, and a revocation lowers that: the number just freed would go to an entirely
    /// different grant -- different extension, different program -- and a revocation or a
    /// launch registration given that number could then answer about the wrong one.
    #[test]
    fn an_id_is_not_reused_after_its_grant_is_revoked() {
        let file = temp("ids-after-revoke");
        let first = GrantAuthority::new(file.to_path_buf());
        let mut highest = 0;
        for profile in ["one", "two", "three"] {
            let grant = first
                .request(req("ext", "c1", "p.exe", "aa", profile), &Fake::new(true))
                .unwrap();
            highest = highest.max(grant.grant_id);
            first.revoke(grant.grant_id).unwrap();
        }
        assert!(
            first.grants().unwrap().is_empty(),
            "every grant was revoked, so the highest id in the file is gone with them"
        );
        // A window that starts now reads the mark, not the grants: it has no memory of its own.
        let fresh = GrantAuthority::new(file.to_path_buf());
        let next = fresh
            .request(req("ext", "c1", "q.exe", "bb", "later"), &Fake::new(true))
            .unwrap();
        assert!(
            next.grant_id > highest,
            "id {} was handed out again after {highest}",
            next.grant_id
        );
        // And the window that handed out those ids agrees about where the file now stands.
        let after = first
            .request(
                req("ext", "c1", "r.exe", "cc", "later-still"),
                &Fake::new(true),
            )
            .unwrap();
        assert!(after.grant_id > next.grant_id, "both read the one mark");
    }

    /// A registration is bound to the grant it was authorised against, not to its number: an
    /// id that names a different grant -- a different program, scope or workspace -- does not
    /// pass for it. Ids are not reused, but this check does not depend on the counter.
    #[test]
    fn a_number_that_names_another_grant_does_not_pass_for_this_one() {
        let file = temp("identity");
        let a = GrantAuthority::new(file.to_path_buf());
        let granted = a
            .request(req("ext", "c1", "p.exe", "aa", "fmt"), &Fake::new(true))
            .unwrap();
        let mine = key("ext", "c1", "p.exe", "aa", "fmt");
        let inner = a.inner.lock().unwrap();
        assert!(
            a.holds(&inner, granted.grant_id, &mine),
            "its own grant, by its own number"
        );
        for other in [
            key("ext", "c1", "q.exe", "aa", "fmt"),
            key("ext", "c1", "p.exe", "bb", "fmt"),
            key("ext", "c1", "p.exe", "aa", "other"),
            key("other", "c1", "p.exe", "aa", "fmt"),
            key("ext", "c2", "p.exe", "aa", "fmt"),
        ] {
            assert!(
                !a.holds(&inner, granted.grant_id, &other),
                "the number alone must not authorise {other:?}"
            );
        }
        drop(inner);
        // And once revoked, the number authorises nothing, however it is asked.
        a.revoke(granted.grant_id).unwrap();
        let inner = a.inner.lock().unwrap();
        assert!(!a.holds(&inner, granted.grant_id, &mine), "revoked");
    }

    /// A revocation ends the launches of the grant it is about, and no others. Were a number
    /// ever to name two grants, revoking one would not end the other's process.
    #[test]
    fn a_revocation_ends_its_own_grants_launches_and_no_others() {
        let file = temp("ends-its-own");
        let a = GrantAuthority::new(file.to_path_buf());
        let granted = a
            .request(req("ext", "c1", "p.exe", "aa", "fmt"), &Fake::new(true))
            .unwrap();
        let in_force = a.grants().unwrap();
        let grant = in_force.first().expect("the grant");

        let mine = key("ext", "c1", "p.exe", "aa", "fmt");
        let running = Arc::new(Stub::default());
        let flag = a.note_launch(granted.grant_id, &mine, running.clone());
        assert!(flag.load(Ordering::SeqCst), "registered under its grant");

        // A launch of another program, registered under the same number: what a reused id
        // would look like from here.
        let another = key("ext", "c1", "q.exe", "bb", "other");
        assert!(
            !ends_launch(Some(grant), &another),
            "a revocation of this grant does not reach another grant's launch"
        );
        assert!(ends_launch(Some(grant), &mine), "and does reach its own");
        // With the grant already gone from the file, everything under the number ends:
        // nothing whose grant has gone may keep running.
        assert!(ends_launch(None, &another));

        a.revoke(granted.grant_id).unwrap();
        assert!(running.ended(), "its own process was ended");
        assert!(!flag.load(Ordering::SeqCst), "and told to stop");
    }

    /// A registration under a number whose grant is not the one authorised is refused outright,
    /// so there is nothing for a later revocation to end.
    #[test]
    fn a_launch_registered_against_the_wrong_grant_is_refused() {
        let file = temp("wrong-grant");
        let a = GrantAuthority::new(file.to_path_buf());
        let granted = a
            .request(req("ext", "c1", "p.exe", "aa", "fmt"), &Fake::new(true))
            .unwrap();
        let other = key("ext", "c1", "q.exe", "bb", "other");
        let child = Arc::new(Stub::default());
        let flag = a.note_launch(granted.grant_id, &other, child.clone());
        assert!(
            !flag.load(Ordering::SeqCst),
            "the caller is told to end the process at once"
        );
        // Nothing was registered, so revoking the grant ends nothing of this launch's.
        a.revoke(granted.grant_id).unwrap();
        assert!(!child.ended(), "it was never this grant's to end");
    }

    /// A grants file from the release before the mark -- a bare array -- still reads, and the
    /// mark it starts with is above every id in it.
    #[test]
    fn a_file_from_before_the_mark_still_reads_and_never_reuses_its_ids() {
        let file = temp("older-format");
        std::fs::write(
            &*file,
            serde_json::to_vec_pretty(&vec![Grant {
                grant_id: 7,
                extension_id: "ext".into(),
                copy_id: "c1".into(),
                program_path: "p.exe".into(),
                program_sha256: "aa".into(),
                profile_id: "fmt".into(),
                scope: Scope::C1,
                workspace: None,
            }])
            .unwrap(),
        )
        .unwrap();
        let a = GrantAuthority::new(file.to_path_buf());
        assert!(
            a.authorize(&key("ext", "c1", "p.exe", "aa", "fmt")).is_ok(),
            "the older file's grant is still in force"
        );
        a.revoke(7).unwrap();
        let next = a
            .request(req("ext", "c1", "q.exe", "bb", "new"), &Fake::new(true))
            .unwrap();
        assert!(next.grant_id > 7, "id 7 was not handed out again");
    }

    #[test]
    fn a_corrupt_store_grants_nothing() {
        let file = temp("corrupt");
        std::fs::write(&*file, b"{ this is not valid json ][").unwrap();
        let a = GrantAuthority::new(file.to_path_buf());
        assert!(
            a.grants().unwrap().is_empty(),
            "a corrupt store yields no grants"
        );
        assert!(a
            .authorize(&key("ext", "c1", "p.exe", "aa", "fmt"))
            .is_err());
    }

    #[test]
    fn revocation_stops_new_launches_and_persists() {
        let file = temp("revoke");
        let a = GrantAuthority::new(file.to_path_buf());
        let grant = a
            .request(req("ext", "c1", "p.exe", "aa", "fmt"), &Fake::new(true))
            .unwrap();
        assert!(a.authorize(&key("ext", "c1", "p.exe", "aa", "fmt")).is_ok());
        a.revoke(grant.grant_id).unwrap();
        assert!(
            a.authorize(&key("ext", "c1", "p.exe", "aa", "fmt"))
                .is_err(),
            "revoked"
        );
        let b = GrantAuthority::new(file.to_path_buf());
        assert!(b
            .authorize(&key("ext", "c1", "p.exe", "aa", "fmt"))
            .is_err());
    }

    #[test]
    fn a_grant_that_cannot_be_saved_is_not_in_force() {
        // The grant file's "parent" is actually a regular file, so `create_dir_all` and the write
        // both fail -- a stand-in for any grant-storage failure.
        let blocker = std::env::temp_dir().join(format!(
            "yavin-grants-blocker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&blocker, b"not a directory").unwrap();
        let file = blocker.join("grants.json");
        let a = GrantAuthority::new(file.to_path_buf());
        assert!(
            a.request(req("ext", "c1", "p.exe", "aa", "fmt"), &Fake::new(true))
                .is_err(),
            "a grant that cannot be persisted must not be recorded"
        );
        assert!(a
            .authorize(&key("ext", "c1", "p.exe", "aa", "fmt"))
            .is_err());
    }
}
