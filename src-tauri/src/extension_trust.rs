//! Authenticated trust records (EXT-19).
//!
//! What Yavin decided about an installed copy -- which package it is (its SHA-256), which files
//! it has (`filesSha256`), where it came from, and its signature record -- is kept in the
//! inventory, a file. This binds those facts with an HMAC-SHA256 tag under a key that only this
//! user's Windows logon can unwrap (DPAPI), so a record changed, copied between copies, or made
//! by anyone without that key does not verify, and the copy's code does not run.
//!
//! **What it protects against** (the boundary): changes made without the user's DPAPI keys --
//! the inventory edited offline or from another account, a profile copied to another machine,
//! a tool or person rewriting the JSON (a digest and a signature record made to match changed
//! files), records swapped between copies. **What it does not**: a process running as the same
//! user can ask DPAPI to unwrap the key, as Yavin does, and so forge a record; an administrator
//! can do anything. No user-mode design can stop those without a separate, more privileged
//! principal holding the key (a service): that is a release decision, not this module's claim
//! (ARCHITECTURE.md, EXT-19).
//!
//! **The key**: 32 random bytes (the system RNG), stored DPAPI-protected (current user) in
//! `<extensions>/trust-key.dpapi`, created once -- atomically, so two Yavins agree on one -- and
//! identified by the first 16 hex digits of its SHA-256. A key file that cannot be unwrapped
//! (another user, another machine, damage) is kept aside and a new key made: every record made
//! under the old one then fails, closed, until its copy is reinstalled. Rotation is the same:
//! a new key, reinstalls. Without DPAPI (not Windows) there is no key: no record verifies, so no
//! executable extension runs (they are Windows-only).

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
// Owned paths are needed only where a key file is set aside and put back, which is the
// DPAPI path: Windows-only, like the protection it names.
#[cfg(windows)]
use std::path::PathBuf;
use std::sync::Arc;

use crate::package_trust::SignatureRecord;

/// The trust record format: part of what is tagged, so a record of another format never verifies.
pub const RECORD_SCHEMA: u32 = 1;
/// The key file, in the extensions folder.
///
/// Off Windows there is no key file: nothing there protects a key at rest in a way worth
/// writing one for yet, so `Dpapi` has a stub and this names nothing (REL-10).
#[cfg_attr(not(windows), allow(dead_code))]
pub const KEY_FILE: &str = "trust-key.dpapi";
/// What the tag is of (domain separation from any other use of the key).
const DOMAIN: &str = "Yavin.ExtensionTrust";

/// The tag on a copy's trust facts.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct TrustRecord {
    pub schema: u32,
    /// The key it was made with (`TrustKey::id`).
    pub key_id: String,
    /// HMAC-SHA256, hex.
    pub mac: String,
}

/// The policy record format: part of what is tagged.
pub const POLICY_SCHEMA: u32 = 1;
/// What a policy tag is of: a different domain, so a copy record can never be read as a policy
/// record nor the other way about.
const POLICY_DOMAIN: &str = "Yavin.ExtensionPolicy";

/// The facts a record binds -- everything a trust decision rests on.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrustFacts<'a> {
    pub id: &'a str,
    pub version: &'a str,
    pub folder: &'a str,
    pub sha256: Option<&'a str>,
    pub files_sha256: Option<&'a str>,
    pub source: &'a str,
    pub signature: Option<&'a SignatureRecord>,
}

/// What was decided *about* an extension, rather than about its code: what the user allowed it
/// to do, and whether it is switched on. Both live in the inventory, a file, and neither was
/// bound to anything -- so an inventory edited offline or from another account could add
/// `secrets` to an extension's permissions, or take an id out of the disabled set, and Yavin
/// honoured it. The grant is bound together with the copy it was given to, so a permission
/// allowed for one version is not a permission for the next.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicyFacts<'a> {
    pub id: &'a str,
    /// The copy the grant names, as the grant records it; none when there is no grant.
    pub folder: Option<&'a str>,
    pub version: Option<&'a str>,
    pub sha256: Option<&'a str>,
    /// What was allowed, sorted (a set's order is not a fact).
    pub capabilities: Vec<&'a str>,
    /// Whether the extension is switched on.
    pub enabled: bool,
}

/// Why a record does not verify.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustFailure {
    /// None was made (installed before EXT-19, or without a key).
    Missing,
    /// Another format.
    Schema,
    /// Made with another key (lost, replaced, another machine).
    Key,
    /// The facts or the tag were changed.
    Mismatch,
    /// No key can be had (no DPAPI, or it failed).
    Unavailable,
}

impl TrustFailure {
    pub fn code(self) -> &'static str {
        match self {
            TrustFailure::Missing => "missing",
            TrustFailure::Schema => "schema",
            TrustFailure::Key => "key",
            TrustFailure::Mismatch => "mismatch",
            TrustFailure::Unavailable => "unavailable",
        }
    }
}

pub struct TrustKey {
    pub id: String,
    bytes: [u8; 32],
}

impl TrustKey {
    /// Off Windows the only callers are the tests: no platform store hands bytes back.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn from_bytes(bytes: [u8; 32]) -> TrustKey {
        let id = crate::extension_package::hex(&Sha256::digest(bytes))[..16].to_string();
        TrustKey { id, bytes }
    }

    fn mac(&self, schema: u32, key_id: &str, facts: &TrustFacts) -> Hmac<Sha256> {
        self.tag(
            DOMAIN,
            schema,
            key_id,
            &serde_json::to_vec(facts).unwrap_or_default(),
        )
    }

    fn policy_mac(&self, schema: u32, key_id: &str, facts: &PolicyFacts) -> Hmac<Sha256> {
        self.tag(
            POLICY_DOMAIN,
            schema,
            key_id,
            &serde_json::to_vec(facts).unwrap_or_default(),
        )
    }

    fn tag(&self, domain: &str, schema: u32, key_id: &str, facts: &[u8]) -> Hmac<Sha256> {
        // HMAC is defined for a key of any length -- it pads or hashes it to the block size --
        // so `new_from_slice` has no failing case for this construction.
        #[expect(
            clippy::expect_used,
            reason = "HMAC accepts a key of any length by definition"
        )]
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.bytes).expect("any key length");
        mac.update(domain.as_bytes());
        mac.update(&[0]);
        mac.update(&schema.to_le_bytes());
        mac.update(key_id.as_bytes());
        mac.update(&[0]);
        // A fixed field order (the struct's): the same facts are always the same bytes.
        mac.update(facts);
        mac
    }

    pub fn seal(&self, facts: &TrustFacts) -> TrustRecord {
        TrustRecord {
            schema: RECORD_SCHEMA,
            key_id: self.id.clone(),
            mac: crate::extension_package::hex(
                &self
                    .mac(RECORD_SCHEMA, &self.id, facts)
                    .finalize()
                    .into_bytes(),
            ),
        }
    }

    /// A record of what was decided about an extension ({@link PolicyFacts}).
    pub fn seal_policy(&self, facts: &PolicyFacts) -> TrustRecord {
        TrustRecord {
            schema: POLICY_SCHEMA,
            key_id: self.id.clone(),
            mac: crate::extension_package::hex(
                &self
                    .policy_mac(POLICY_SCHEMA, &self.id, facts)
                    .finalize()
                    .into_bytes(),
            ),
        }
    }

    pub fn verify_policy(
        &self,
        facts: &PolicyFacts,
        record: &TrustRecord,
    ) -> Result<(), TrustFailure> {
        if record.schema != POLICY_SCHEMA {
            return Err(TrustFailure::Schema);
        }
        if record.key_id != self.id {
            return Err(TrustFailure::Key);
        }
        let given = decode_hex(&record.mac).ok_or(TrustFailure::Mismatch)?;
        self.policy_mac(record.schema, &record.key_id, facts)
            .verify_slice(&given)
            .map_err(|_| TrustFailure::Mismatch)
    }

    pub fn verify(&self, facts: &TrustFacts, record: &TrustRecord) -> Result<(), TrustFailure> {
        if record.schema != RECORD_SCHEMA {
            return Err(TrustFailure::Schema);
        }
        if record.key_id != self.id {
            return Err(TrustFailure::Key);
        }
        let given = decode_hex(&record.mac).ok_or(TrustFailure::Mismatch)?;
        // Compared in constant time (the hmac crate's verify).
        self.mac(record.schema, &record.key_id, facts)
            .verify_slice(&given)
            .map_err(|_| TrustFailure::Mismatch)
    }
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Where the key is kept.
pub trait TrustKeyStore: Send + Sync {
    /// The key for the extensions folder `root`, made if there is none -- and a note when an
    /// unreadable one was kept aside.
    fn key(&self, root: &Path) -> Result<(TrustKey, Option<String>), String>;
}

/// No key anywhere: nothing verifies (a platform without DPAPI).
#[cfg_attr(all(windows, not(test)), allow(dead_code))]
pub struct Unavailable;

impl TrustKeyStore for Unavailable {
    fn key(&self, _: &Path) -> Result<(TrustKey, Option<String>), String> {
        Err("this platform has no protected store for Yavin's trust key".into())
    }
}

/// The platform's key store: DPAPI (current user) on Windows; none elsewhere.
pub fn platform() -> Arc<dyn TrustKeyStore> {
    #[cfg(windows)]
    {
        Arc::new(dpapi::Dpapi)
    }
    #[cfg(not(windows))]
    {
        Arc::new(Unavailable)
    }
}

#[cfg(windows)]
pub mod dpapi {
    use super::*;
    use std::fs;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        BCryptGenRandom, CryptProtectData, CryptUnprotectData, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};

    /// What DPAPI mixes in besides the user's keys: a blob for another purpose does not unwrap.
    const ENTROPY: &[u8] = b"Yavin.ExtensionTrust.v1";

    pub struct Dpapi;

    fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: bytes.len() as u32,
            pbData: bytes.as_ptr() as *mut u8,
        }
    }

    fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        // SAFETY: DPAPI allocated `cbData` bytes at `pbData` (LocalAlloc); copied, then freed.
        let bytes = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
        // SAFETY: the same allocation, freed exactly once now that it has been copied, and not
        // read again afterwards.
        unsafe { LocalFree(out.pbData as _) };
        bytes
    }

    pub fn protect(secret: &[u8]) -> Result<Vec<u8>, String> {
        let input = blob(secret);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: the blobs point at live slices for the call; `out` is DPAPI's to fill.
        let ok = unsafe {
            CryptProtectData(
                &input,
                std::ptr::null(),
                &entropy,
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            return Err(format!(
                "the key could not be protected ({})",
                std::io::Error::last_os_error()
            ));
        }
        Ok(take(out))
    }

    /// Unwraps what `protect` sealed, with the code the call failed with: that code says
    /// whether the bytes are wrong or the service could not answer.
    pub fn unprotect(sealed: &[u8]) -> Result<Vec<u8>, (String, Option<i32>)> {
        let input = blob(sealed);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: as in `protect`.
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                &entropy,
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 {
            let failed = std::io::Error::last_os_error();
            let code = failed.raw_os_error();
            return Err((format!("the key could not be unwrapped ({failed})"), code));
        }
        Ok(take(out))
    }

    fn random() -> Result<[u8; 32], String> {
        let mut bytes = [0u8; 32];
        // SAFETY: the buffer is 32 writable bytes.
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                bytes.as_mut_ptr(),
                bytes.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status != 0 {
            return Err(format!("no random key could be made (status {status:#x})"));
        }
        Ok(bytes)
    }

    /// Why a key could not be read, which decides what may be done about it (EXT-9).
    #[derive(Debug, PartialEq, Eq)]
    pub enum KeyProblem {
        /// There is no key file yet: one may be made.
        Missing,
        /// The file is there but could not be read or unwrapped this time, and may read next
        /// time: something else holds it, or the service that unwraps it is not answering. The
        /// file is left exactly as it is -- the key is simply not available in this session.
        Transient(String),
        /// The bytes were read in full and are not a key of this user's: the file itself is
        /// damaged, and reading it again will not change that.
        Damaged(String),
    }

    impl KeyProblem {
        fn why(&self) -> String {
            match self {
                KeyProblem::Missing => "there is no key file".into(),
                KeyProblem::Transient(why) | KeyProblem::Damaged(why) => why.clone(),
            }
        }
    }

    /// Whether a failure to open or read the file is one that may pass. Sharing violations, a
    /// lock held by something that scans files, a denial while another process has the file
    /// open, and interrupted reads all pass on their own.
    fn transient_io(e: &std::io::Error) -> bool {
        use std::io::ErrorKind::*;
        matches!(
            e.kind(),
            PermissionDenied | Interrupted | WouldBlock | TimedOut | ResourceBusy | Unsupported
        ) || matches!(e.raw_os_error(), Some(32) | Some(33) | Some(1224))
    }

    /// Whether DPAPI's refusal means the bytes are not a key of this user's -- the file itself
    /// is wrong -- or that it could not answer right now. A malformed blob comes back as
    /// `ERROR_INVALID_PARAMETER`, one that fails its own integrity check as
    /// `ERROR_INVALID_DATA` or `NTE_BAD_DATA`, and a file read short as `ERROR_FILE_CORRUPT`.
    /// Everything else -- a key set that is not loaded, a profile that is not, a service that
    /// is not answering -- says nothing about the bytes and may pass (EXT-9).
    fn damaged_dpapi(code: Option<i32>) -> bool {
        matches!(code, Some(13) | Some(87) | Some(1392) | Some(-2146893819))
    }

    fn read(file: &Path) -> Result<TrustKey, KeyProblem> {
        read_with(|at| fs::read(at), file)
    }

    /// `read`, with the file's bytes from `load`, so a test can make reading fail the way the
    /// file system does.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn read_with(
        load: impl Fn(&Path) -> std::io::Result<Vec<u8>>,
        file: &Path,
    ) -> Result<TrustKey, KeyProblem> {
        let sealed = match load(file) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(KeyProblem::Missing),
            Err(e) if transient_io(&e) => {
                return Err(KeyProblem::Transient(format!(
                    "the key file cannot be read just now ({e})"
                )));
            }
            Err(e) => {
                return Err(KeyProblem::Damaged(format!(
                    "the key file cannot be read ({e})"
                )));
            }
        };
        let bytes = unprotect(&sealed).map_err(|(why, code)| {
            if damaged_dpapi(code) {
                KeyProblem::Damaged(why)
            } else {
                KeyProblem::Transient(why)
            }
        })?;
        let bytes: [u8; 32] = bytes
            .try_into()
            .map_err(|_| KeyProblem::Damaged("the key file does not hold a key".to_string()))?;
        Ok(TrustKey::from_bytes(bytes))
    }

    /// Reads the key, waiting out a failure that may pass: about two seconds in all, which is
    /// longer than a scan holds a small file and short enough not to delay a start that is
    /// never going to work.
    fn read_patiently(file: &Path) -> Result<TrustKey, KeyProblem> {
        read_patiently_with(read, file)
    }

    /// `read_patiently`, with the read it retries, so a test can exercise the waiting itself
    /// and not only the classification: whether a failure that passes is waited out, and
    /// whether one that does not is given up on rather than waited on for ever.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn read_patiently_with(
        read: impl Fn(&Path) -> Result<TrustKey, KeyProblem>,
        file: &Path,
    ) -> Result<TrustKey, KeyProblem> {
        let mut waited = 0;
        loop {
            match read(file) {
                Err(KeyProblem::Transient(why)) if waited < 2_000 => {
                    let pause = 100 + waited / 2;
                    std::thread::sleep(std::time::Duration::from_millis(pause as u64));
                    waited += pause;
                    if waited >= 2_000 {
                        return Err(KeyProblem::Transient(why));
                    }
                }
                other => return other,
            }
        }
    }

    /// A key set aside earlier that unwraps now, newest first: the one a damaged file replaced.
    fn kept_aside(root: &Path) -> Option<(PathBuf, TrustKey)> {
        let mut aside: Vec<PathBuf> = fs::read_dir(root)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(KEY_FILE) && name.ends_with(".bak"))
            })
            .collect();
        aside.sort();
        aside
            .into_iter()
            .rev()
            .find_map(|path| read(&path).ok().map(|key| (path, key)))
    }

    /// Puts `sealed` at `file` only if nothing is there: the first writer's key is the key.
    /// `fs::rename` on Windows replaces what it finds, and a hard link needs a file system that
    /// has them, which a redirected profile or a removable disk may not.
    fn publish_new(temp: &Path, file: &Path) -> std::io::Result<()> {
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            let wide = |path: &Path| {
                path.as_os_str()
                    .encode_wide()
                    .chain(std::iter::once(0))
                    .collect::<Vec<u16>>()
            };
            let (from, to) = (wide(temp), wide(file));
            // SAFETY: both strings are NUL-terminated and live for the call. No flags: the move
            // fails rather than replacing a key another Yavin published first.
            let ok = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) };
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            fs::hard_link(temp, file)
        }
    }

    impl TrustKeyStore for Dpapi {
        fn key(&self, root: &Path) -> Result<(TrustKey, Option<String>), String> {
            let file = root.join(KEY_FILE);
            let mut note = None;
            match read_patiently(&file) {
                Ok(key) => return Ok((key, None)),
                // Nothing to read: a key is made below.
                Err(KeyProblem::Missing) => {}
                // It may read next time, so the file is left alone and nothing is made in its
                // place: a key made now would leave every record unverifiable for good, over
                // something that could be a scan holding the file for a moment (EXT-9).
                Err(KeyProblem::Transient(why)) => {
                    return Err(format!("Yavin's trust key cannot be read just now ({why}). Extensions with code do not run until it can be; nothing has been changed."));
                }
                Err(KeyProblem::Damaged(why)) => {
                    // A key set aside by an earlier start may be the real one, kept aside over
                    // a failure that has since passed: it goes back rather than being replaced.
                    if let Some((aside, key)) = kept_aside(root) {
                        match fs::rename(&aside, &file) {
                            Ok(()) => {
                                return Ok((
                                    key,
                                    Some(format!(
                                        "Yavin's trust key file could not be used ({why}); the key kept as {} reads, and is in use again.",
                                        aside.display()
                                    )),
                                ));
                            }
                            Err(e) => {
                                return Err(format!(
                                    "Yavin's trust key file could not be used ({why}); the key kept as {} reads, but could not be put back ({e}).",
                                    aside.display()
                                ));
                            }
                        }
                    }
                    // Nothing to go back to: kept aside (never deleted), a new key made. Every
                    // record made under the old one now fails, closed.
                    let aside: PathBuf = root.join(format!(
                        "{KEY_FILE}.unreadable-{}.bak",
                        ide_workspace::durable::now_millis()
                    ));
                    fs::rename(&file, &aside)
                        .map_err(|e| format!("{why}; and it could not be kept aside ({e})"))?;
                    note = Some(format!(
                        "Yavin's trust key could not be used ({why}); it was kept as {} and a new one made. Extensions with code must be reinstalled before they run.",
                        aside.display()
                    ));
                }
            }
            fs::create_dir_all(root).map_err(|e| format!("the key cannot be kept ({e})"))?;
            let sealed = protect(&random()?)?;
            // Made once: written beside, then moved into place only if no key is there yet --
            // so two Yavins starting together agree on the first one made.
            // A name of this attempt's own (another process, or another thread here, may be
            // making one at the same moment).
            static ATTEMPT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let attempt = ATTEMPT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let temp = root.join(format!("{KEY_FILE}.new-{}-{attempt}", std::process::id()));
            ide_workspace::durable::write_durably(&temp, &sealed)
                .map_err(|e| format!("the key cannot be kept ({e})"))?;
            let published = publish_new(&temp, &file);
            let _ = fs::remove_file(&temp);
            if let Err(e) = published {
                // Someone else published one first: theirs is the key. Any other refusal is
                // this machine saying the key cannot be kept at all.
                if !matches!(
                    e.kind(),
                    std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::PermissionDenied
                ) && e.raw_os_error() != Some(183)
                {
                    return Err(format!("the key cannot be kept ({e})"));
                }
            }
            let key = read_patiently(&file)
                .map_err(|problem| format!("the key was not kept ({})", problem.why()))?;
            Ok((key, note))
        }
    }
}

#[cfg(test)]
#[path = "extension_trust_tests.rs"]
mod tests;
