//! Signed Yavin registry metadata (EXT-20).
//!
//! Yavin's registry is static files: `index.json` lists every extension, version, package path,
//! size and SHA-256 (IDE-09). The SHA-256s authenticate the packages only as far as the index
//! itself is authentic -- whoever can replace both could install anything. So the index is
//! signed, and Yavin authenticates it natively before any package it lists is installed.
//!
//! **The protocol (version 1).**
//!
//! - **Bytes signed**: exactly the bytes of `index.json` as served, after the domain prefix
//!   `Yavin.RegistryIndex.v1\0` -- no canonicalization, so there is nothing to disagree about.
//!   The signature is a separate file, `index.json.sig`: strict JSON
//!   `{"schema":1,"registryId":…,"keyId":…,"algorithm":"ed25519","signature":<base64 of 64 bytes>}`
//!   (no other field; the signature exactly 64 bytes).
//! - **Algorithm**: Ed25519 (RFC 8032), checked with `verify_strict` (no small-order keys, no
//!   non-canonical signatures) -- the dalek crate EXT-09 already uses.
//! - **Trust anchors** are **pinned in Yavin** (`registry_anchors.json`, compiled in, reviewed
//!   in the repository) -- never read from the registry, the network or user data: a key served
//!   beside the index would prove nothing. Each anchor binds a **registry id** to the registry's
//!   exact **base URL** (not just its origin: raw.githubusercontent.com serves anyone's files)
//!   and lists its keys with a status (`active`, `revoked`) and an optional last day.
//! - **Identity and freshness**, inside the signed index: `registryId` (must be the anchor's),
//!   `sequence` (a counter the publisher raises with every change), `issuedAt` and `expiresAt`
//!   (`YYYY-MM-DD`). An index past `expiresAt` is refused; one with a lower `sequence` than an
//!   index Yavin already accepted from that registry is a replay (a downgrade to older metadata)
//!   and refused; one with the same `sequence` and other bytes is refused too (equivocation).
//!   The highest accepted `(sequence, SHA-256)` per registry is kept in the extensions folder.
//! - **Strictness**: an index with a duplicate key anywhere is refused (two parsers could read it
//!   differently); its `schema` must be 1; the signature file's schema 1.
//! - **Rotation**: a new key is added to the anchors in a Yavin release; the publisher signs with
//!   it; the old one may stay active for a while or be marked `revoked` (refused at once) or
//!   given a last day. **Revocation and recovery** are a Yavin release too: a compromised key is
//!   marked revoked, a new one pinned. Until a Yavin with the new key is installed, an index
//!   signed only with it is `UnknownKey` -- the safe failure.
//! - **What it proves**: the index -- and so each package's SHA-256 and size -- is the one the
//!   holder of the pinned key published. **Not** who wrote any extension, nor that the
//!   publisher is honest. A registry with no anchor (one a user names in Settings) is
//!   unauthenticated: its declarative packages may be installed, its code is refused.

use base64::Engine;
use ed25519_dalek::{Signature, VerifyingKey};
use ide_workspace::shared_store::{Codec, SharedStore, StoreError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The signature file, beside `index.json`.
pub const SIGNATURE_FILE: &str = "index.json.sig";
/// The largest signature file read.
pub const MAX_SIGNATURE: u64 = 4096;
/// The index and its signature as one file (EXT-10.2).
pub const ENVELOPE_FILE: &str = "index.signed.json";
const DOMAIN: &[u8] = b"Yavin.RegistryIndex.v1\0";
const BUILTIN: &str = include_str!("registry_anchors.json");
/// Where the highest accepted index per registry is kept (in the extensions folder).
pub const STATE_FILE: &str = "registry-state.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct AnchorsFile {
    schema: u32,
    revision: u32,
    registries: Vec<RegistryFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct RegistryFile {
    id: String,
    base: String,
    /// The lowest index sequence this release accepts from the registry (EXT-24): required.
    min_sequence: u64,
    keys: Vec<KeyFile>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct KeyFile {
    key_id: String,
    algorithm: String,
    public_key: String,
    status: String,
    not_after: Option<String>,
    added: String,
    provenance: String,
}

#[derive(Debug, Clone)]
struct PinnedKey {
    key_id: String,
    key: VerifyingKey,
    revoked: bool,
    not_after: Option<i64>,
}

/// One pinned registry: its id, base URL and keys.
#[derive(Debug, Clone)]
pub struct RegistryAnchor {
    pub id: String,
    pub base: String,
    /// The freshness floor this release pins (EXT-24): an index with a lower sequence is
    /// refused as a replay on every device -- a first install, a reinstall, a reset or lost
    /// record of accepted indexes included -- whatever the registry serves. Raised to the
    /// published sequence with each Yavin release.
    pub min_sequence: u64,
    keys: Vec<PinnedKey>,
}

/// Every pinned registry (a parsed `registry_anchors.json`).
#[derive(Debug, Clone)]
pub struct RegistryAnchors {
    pub revision: u32,
    registries: Vec<RegistryAnchor>,
}

fn id_ok(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl RegistryAnchors {
    /// The anchors' text, strictly: anything it does not expect refuses it whole (anchors Yavin
    /// cannot read authenticate nothing).
    pub fn parse(text: &str) -> Result<RegistryAnchors, String> {
        let file: AnchorsFile = serde_json::from_str(text)
            .map_err(|e| format!("the registry anchors are not valid: {e}"))?;
        if file.schema != 1 {
            return Err(format!(
                "registry anchors schema {} is not supported",
                file.schema
            ));
        }
        let mut registries: Vec<RegistryAnchor> = Vec::new();
        for one in file.registries {
            let what = format!("registry anchor {}", one.id);
            if !id_ok(&one.id) || registries.iter().any(|r| r.id == one.id) {
                return Err(format!("{what}: its id is not valid, or pinned twice"));
            }
            let base = crate::marketplace::registry(&one.base)
                .map_err(|why| format!("{what}: its base is not a registry URL ({why})"))?
                .base;
            if base != one.base || registries.iter().any(|r| r.base == base) {
                return Err(format!(
                    "{what}: its base must be written as Yavin reads it, once"
                ));
            }
            let mut keys: Vec<PinnedKey> = Vec::new();
            for key in one.keys {
                let what = format!("{what} key {}", key.key_id);
                if !(1..=64).contains(&key.key_id.len())
                    || !key
                        .key_id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
                    || keys.iter().any(|k| k.key_id == key.key_id)
                {
                    return Err(format!("{what}: its id is not valid, or pinned twice"));
                }
                if key.algorithm != "ed25519" {
                    return Err(format!(
                        "{what}: algorithm {} is not supported",
                        key.algorithm
                    ));
                }
                let raw = crate::package_trust::ed25519_from_pem(&key.public_key)
                    .map_err(|why| format!("{what}: {why}"))?;
                let verifying = VerifyingKey::from_bytes(&raw)
                    .map_err(|_| format!("{what}: not a valid key"))?;
                let revoked = match key.status.as_str() {
                    "active" => false,
                    "revoked" => true,
                    other => return Err(format!("{what}: status {other} is not known")),
                };
                let not_after = match &key.not_after {
                    None => None,
                    Some(date) => Some(day(date).ok_or(format!("{what}: notAfter is not a date"))?),
                };
                if day(&key.added).is_none() || key.provenance.trim().is_empty() {
                    return Err(format!(
                        "{what}: when and how it was pinned must be recorded"
                    ));
                }
                keys.push(PinnedKey {
                    key_id: key.key_id,
                    key: verifying,
                    revoked,
                    not_after,
                });
            }
            registries.push(RegistryAnchor {
                id: one.id,
                base,
                min_sequence: one.min_sequence,
                keys,
            });
        }
        Ok(RegistryAnchors {
            revision: file.revision,
            registries,
        })
    }

    /// The anchor of the registry at `base` (as `marketplace::registry` normalizes it).
    pub fn for_base(&self, base: &str) -> Option<&RegistryAnchor> {
        self.registries.iter().find(|r| r.base == base)
    }

    /// These anchors with `min_sequence` as every registry's freshness floor (tests).
    #[cfg(test)]
    pub fn with_min_sequence(mut self, min_sequence: u64) -> RegistryAnchors {
        for registry in &mut self.registries {
            registry.min_sequence = min_sequence;
        }
        self
    }

    /// One registry with one key, active (tests; and a test-registry build's loopback registry).
    /// Nothing a shipped build does needs it: the loopback registry it serves is compiled in
    /// only for a `test-registry` build (see `from_the_environment`).
    #[cfg_attr(not(any(test, feature = "test-registry")), allow(dead_code))]
    pub fn single(
        id: &str,
        base: &str,
        key_id: &str,
        key: [u8; 32],
    ) -> Result<RegistryAnchors, String> {
        Ok(RegistryAnchors {
            revision: 0,
            registries: vec![RegistryAnchor {
                id: id.into(),
                base: base.into(),
                min_sequence: 0,
                keys: vec![PinnedKey {
                    key_id: key_id.into(),
                    key: VerifyingKey::from_bytes(&key).map_err(|_| "not a valid key")?,
                    revoked: false,
                    not_after: None,
                }],
            }],
        })
    }
}

/// `YYYY-MM-DD` as days since 1970-01-01.
fn day(date: &str) -> Option<i64> {
    crate::package_trust::days_of(date)
}

#[cfg(test)]
thread_local! {
    static TEST_ANCHORS: std::cell::RefCell<Option<Result<RegistryAnchors, String>>> =
        const { std::cell::RefCell::new(None) };
}

/// Test only: runs `f` with `anchors` as the pinned registry anchors.
#[cfg(test)]
pub fn with_anchors<R>(anchors: Result<RegistryAnchors, String>, f: impl FnOnce() -> R) -> R {
    TEST_ANCHORS.with(|cell| *cell.borrow_mut() = Some(anchors));
    let result = f();
    TEST_ANCHORS.with(|cell| *cell.borrow_mut() = None);
    result
}

/// The anchors checks use: the pinned ones. A `test-registry` build (the end-to-end test's,
/// never shipped) also pins the loopback registry `YAVIN_TEST_REGISTRY` under the key
/// `YAVIN_TEST_REGISTRY_KEY` (base64, 32 bytes) -- no other build reads either.
pub fn anchors() -> Result<RegistryAnchors, String> {
    #[cfg(test)]
    if let Some(anchors) = TEST_ANCHORS.with(|cell| cell.borrow().clone()) {
        return anchors;
    }
    if let Some(anchors) = from_the_environment() {
        return anchors;
    }
    RegistryAnchors::parse(BUILTIN)
}

/// The loopback registry a `test-registry` build pins. Compiled in only for that build: as a
/// `cfg!` condition the names of both variables, and the code reading them, were compiled into
/// every build and left for the optimiser to drop -- which it is not obliged to do. Now a
/// release holds neither the names nor the path that reads them, and
/// `scripts/validate-artifact.mjs` can look for those names in a built binary and mean it.
#[cfg(feature = "test-registry")]
fn from_the_environment() -> Option<Result<RegistryAnchors, String>> {
    let (Ok(url), Ok(key)) = (
        std::env::var("YAVIN_TEST_REGISTRY"),
        std::env::var("YAVIN_TEST_REGISTRY_KEY"),
    ) else {
        return None;
    };
    Some((|| {
        let raw: [u8; 32] = base64::engine::general_purpose::STANDARD
            .decode(key.trim())
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or("YAVIN_TEST_REGISTRY_KEY is not a base64 Ed25519 key")?;
        let base = crate::marketplace::registry(&url)?.base;
        RegistryAnchors::single("yavin-test", &base, "test", raw)
    })())
}

#[cfg(not(feature = "test-registry"))]
fn from_the_environment() -> Option<Result<RegistryAnchors, String>> {
    None
}

/// What authenticating a registry's index found.
/// How far ahead of this device's day an index may say it was issued: a day on either side of
/// the date line, and the minutes between a publisher's clock and this one.
pub const FUTURE_SKEW_DAYS: i64 = 2;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum IndexStatus {
    /// Signed with a pinned, current key of this very registry, fresh, not a replay.
    Verified,
    /// No anchor is pinned for this registry: nothing can authenticate it.
    Unanchored,
    /// The registry is pinned but served no signature.
    Missing,
    /// The registry is pinned and its signature could not be fetched at all -- a server error, a
    /// refusal, a network failure (EXT-10.1).
    ///
    /// Distinct from `Missing`, which is a 404 and means the registry does not sign its index,
    /// and from `Unavailable`, which is Yavin having no anchors to check anything with. All three
    /// leave the index unauthenticated and the remedies are different, so the refusal has to say
    /// which: this one is worth retrying, the other two are not.
    SignatureUnavailable,
    /// The signature does not verify: the index or the signature was changed.
    Invalid,
    /// Signed with a key not pinned for this registry.
    UnknownKey,
    /// Signed with a key pinned as revoked.
    KeyRevoked,
    /// Signed with a key whose pinning has ended.
    KeyExpired,
    /// The index (or its signature) names another registry.
    WrongRegistry,
    /// Past its `expiresAt`.
    Expired,
    /// Older than an index already accepted from this registry (or the same one, changed).
    Replay,
    /// The signature or the index cannot be read unambiguously.
    Malformed,
    /// The anchors cannot be read: nothing authenticates.
    Unavailable,
    /// Signed and fresh, but Yavin's record of the indexes it accepted cannot be read, so a
    /// replay could not be told (EXT-21). The record is left as it is until the user resets it.
    StateInvalid,
}

impl IndexStatus {
    pub fn verified(self) -> bool {
        self == IndexStatus::Verified
    }
}

/// The outcome, as the window shows it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct IndexVerification {
    pub status: IndexStatus,
    pub registry_id: Option<String>,
    pub key_id: Option<String>,
    pub sequence: Option<u64>,
    pub issued_at: Option<String>,
    pub expires_at: Option<String>,
    /// The index's SHA-256 (what a replay check compares).
    pub sha256: String,
    pub anchors_revision: u32,
    /// Why the acceptance was not written down, when it could not be (EXT-10.3). The index is
    /// still verified: see `record_seen`. `None` whenever there was nothing to say.
    #[serde(default)]
    pub record_warning: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct SignatureFile {
    schema: u32,
    registry_id: String,
    key_id: String,
    algorithm: String,
    signature: String,
}

/// `index.signed.json`: the index bytes and the signature record in one file (EXT-10.2).
///
/// The index and its signature used to be two separate GETs with nothing binding them. During a
/// publish or a renewal a CDN can serve the new `index.json` with the old `index.json.sig` for
/// its cache window, and the result is not "try again later" -- it is `Invalid`, which tells the
/// user the index "was changed after it was signed". A correctly published registry looking
/// tampered with is the worst available failure, because it is indistinguishable from the attack
/// the check exists to catch.
///
/// The envelope carries the index *bytes*, not a hash of them: a hash would still need the second
/// fetch it is meant to remove.
///
/// Base64 is the padded standard alphabet, and `serde` rejects any field not named here -- the
/// same strictness as `SignatureFile`, for the same reason.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Envelope {
    schema: u32,
    registry_id: String,
    key_id: String,
    algorithm: String,
    signature: String,
    /// The exact bytes of `index.json`, base64.
    index: String,
}

/// The largest envelope read: the index base64-encoded (4/3, plus padding) and the record beside
/// it. The decoded index is checked against `max_index` separately by `open_envelope`, so a
/// generous bound here cannot be used to smuggle a larger index past that limit (EXT-10.2).
pub const MAX_ENVELOPE: u64 = MAX_SIGNATURE + 4 * (4 * 1024 * 1024) / 3 + 1024;

/// Splits an envelope into the index bytes and a signature record `authenticate` can read
/// (EXT-10.2).
///
/// Returning the signature as the *bytes of a signature file* rather than a parsed value is
/// deliberate: `authenticate` then runs on the envelope path exactly as it does on the two-file
/// path, with one implementation of every rule about anchors, sequences, expiry and key status.
/// An envelope that took its own route through those checks would be a second place for them to
/// be wrong.
///
/// `max_index` bounds the *decoded* index, so the limit that applies to `index.json` applies here
/// too (EXT-10.2 step 4).
pub fn open_envelope(bytes: &[u8], max_index: u64) -> Result<(Vec<u8>, Vec<u8>), String> {
    use base64::Engine;
    let bad = |why: &str| format!("RegistryIndexInvalid: {ENVELOPE_FILE} {why}.");
    if !unambiguous(bytes) {
        return Err(bad("has a duplicate key"));
    }
    let envelope: Envelope = serde_json::from_slice(bytes)
        .map_err(|e| bad(&format!("is not the expected JSON ({e})")))?;
    if envelope.schema != 1 {
        return Err(bad(&format!("has schema {}, not 1", envelope.schema)));
    }
    let index = base64::engine::general_purpose::STANDARD
        .decode(envelope.index.as_bytes())
        .map_err(|e| bad(&format!("does not hold base64 index bytes ({e})")))?;
    if index.len() as u64 > max_index {
        return Err(format!(
            "RegistryIndexInvalid: {ENVELOPE_FILE} holds an index of {} bytes, over the {max_index} allowed.",
            index.len()
        ));
    }
    // The record `index.json.sig` would have carried, built from the envelope's own fields so the
    // two forms cannot disagree about what a signature record is.
    let signature = serde_json::to_vec(&serde_json::json!({
        "schema": envelope.schema,
        "registryId": envelope.registry_id,
        "keyId": envelope.key_id,
        "algorithm": envelope.algorithm,
        "signature": envelope.signature,
    }))
    .map_err(|e| bad(&format!("could not be read as a signature record ({e})")))?;
    Ok((index, signature))
}

/// The highest index accepted from a registry.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Seen {
    pub sequence: u64,
    pub sha256: String,
}

/// Every key in `bytes` (JSON) is unique within its object -- else the text means different
/// things to different readers.
pub fn unambiguous(bytes: &[u8]) -> bool {
    use serde::de::{self, Deserializer, MapAccess, SeqAccess, Visitor};
    struct Check;
    impl<'de> Visitor<'de> for Check {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("JSON")
        }
        fn visit_bool<E>(self, _: bool) -> Result<(), E> {
            Ok(())
        }
        fn visit_i64<E>(self, _: i64) -> Result<(), E> {
            Ok(())
        }
        fn visit_u64<E>(self, _: u64) -> Result<(), E> {
            Ok(())
        }
        fn visit_f64<E>(self, _: f64) -> Result<(), E> {
            Ok(())
        }
        fn visit_str<E>(self, _: &str) -> Result<(), E> {
            Ok(())
        }
        fn visit_unit<E>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while seq.next_element_seed(Seed)?.is_some() {}
            Ok(())
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            let mut keys = std::collections::HashSet::new();
            while let Some(key) = map.next_key::<String>()? {
                if !keys.insert(key.clone()) {
                    return Err(de::Error::custom(format!("duplicate key {key}")));
                }
                map.next_value_seed(Seed)?;
            }
            Ok(())
        }
    }
    struct Seed;
    impl<'de> de::DeserializeSeed<'de> for Seed {
        type Value = ();
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
            d.deserialize_any(Check)
        }
    }
    let mut d = serde_json::Deserializer::from_slice(bytes);
    d.deserialize_any(Check).is_ok() && d.end().is_ok()
}

/// Authenticates `index` (its exact bytes) served from the registry at `base`, with its
/// signature file `signature` (if served), against `anchors`, `today` (days since 1970) and
/// the highest index already accepted from that registry (`seen`).
pub fn authenticate(
    anchors: &Result<RegistryAnchors, String>,
    base: &str,
    index: &[u8],
    signature: Option<&[u8]>,
    seen: Option<&Seen>,
    today: i64,
) -> IndexVerification {
    let sha256 = crate::extension_package::hex(&Sha256::digest(index));
    let mut out = IndexVerification {
        status: IndexStatus::Unavailable,
        registry_id: None,
        key_id: None,
        sequence: None,
        issued_at: None,
        expires_at: None,
        sha256,
        anchors_revision: 0,
        record_warning: None,
    };
    let Ok(anchors) = anchors else {
        return out;
    };
    out.anchors_revision = anchors.revision;
    let Some(anchor) = anchors.for_base(base) else {
        out.status = IndexStatus::Unanchored;
        return out;
    };
    out.registry_id = Some(anchor.id.clone());
    let finish = |mut out: IndexVerification, status| {
        out.status = status;
        out
    };
    let Some(signature) = signature else {
        return finish(out, IndexStatus::Missing);
    };
    let file: SignatureFile = match (unambiguous(signature), serde_json::from_slice(signature)) {
        (true, Ok(file)) => file,
        _ => return finish(out, IndexStatus::Malformed),
    };
    if file.schema != 1 || file.algorithm != "ed25519" {
        return finish(out, IndexStatus::Malformed);
    }
    out.key_id = Some(file.key_id.clone());
    let Some(bytes) = base64::engine::general_purpose::STANDARD
        .decode(&file.signature)
        .ok()
        .and_then(|b| <[u8; 64]>::try_from(b).ok())
    else {
        return finish(out, IndexStatus::Malformed);
    };
    if file.registry_id != anchor.id {
        return finish(out, IndexStatus::WrongRegistry);
    }
    let Some(key) = anchor.keys.iter().find(|k| k.key_id == file.key_id) else {
        return finish(out, IndexStatus::UnknownKey);
    };
    if key.revoked {
        return finish(out, IndexStatus::KeyRevoked);
    }
    if key.not_after.is_some_and(|last| today > last) {
        return finish(out, IndexStatus::KeyExpired);
    }
    let message = [DOMAIN, index].concat();
    if key
        .key
        .verify_strict(&message, &Signature::from_bytes(&bytes))
        .is_err()
    {
        return finish(out, IndexStatus::Invalid);
    }
    // Signed by a pinned key: now what it says is read -- strictly.
    if !unambiguous(index) {
        return finish(out, IndexStatus::Malformed);
    }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(index) else {
        return finish(out, IndexStatus::Malformed);
    };
    let text = |name: &str| value.get(name).and_then(|v| v.as_str()).map(str::to_string);
    out.sequence = value.get("sequence").and_then(|v| v.as_u64());
    out.issued_at = text("issuedAt");
    out.expires_at = text("expiresAt");
    let registry_id = text("registryId");
    let (Some(sequence), Some(issued), Some(expires)) = (
        out.sequence,
        out.issued_at.as_deref().and_then(day),
        out.expires_at.as_deref().and_then(day),
    ) else {
        return finish(out, IndexStatus::Malformed);
    };
    if value.get("schema").and_then(|v| v.as_u64()) != Some(1) || issued > expires {
        return finish(out, IndexStatus::Malformed);
    }
    if registry_id.as_deref() != Some(anchor.id.as_str()) {
        return finish(out, IndexStatus::WrongRegistry);
    }
    if today > expires {
        return finish(out, IndexStatus::Expired);
    }
    // An index issued in a future this device has not reached is not fresh, it is wrong: a clock
    // put forward would otherwise make one acceptable long before it was meant to be, and a
    // clock put back is what `package_trust::today` floors. A little skew is allowed, for the
    // time zones and the minutes between a publisher's day and this one.
    if issued > today + FUTURE_SKEW_DAYS {
        return finish(out, IndexStatus::Malformed);
    }
    // Fresh enough for this release (EXT-24): not below the floor it pins -- the only floor a
    // device that has accepted nothing yet has, and one no registry response can lower.
    if sequence < anchor.min_sequence {
        return finish(out, IndexStatus::Replay);
    }
    if let Some(seen) = seen {
        if sequence < seen.sequence || (sequence == seen.sequence && seen.sha256 != out.sha256) {
            return finish(out, IndexStatus::Replay);
        }
    }
    finish(out, IndexStatus::Verified)
}

/// The highest index accepted per registry id, from `<extensions>/registry-state.json`:
/// nothing yet if there is none. One that cannot be read is an error, never "nothing accepted"
/// (EXT-21): that would let an older index in, and the next write would erase the record. Its
/// format is fixed -- EXT-20 reads and writes it as it is -- so a Yavin rolled back to EXT-20
/// keeps it; a change of format needs a new file.
///
/// This reads the bytes itself rather than going through the shared store, and that is what
/// keeps it fail-closed: the store answers a read it could not parse with an empty record, and
/// an empty record here means "nothing accepted". The writes below, where the risk is losing
/// another window's change rather than admitting an older index, do go through the store.
pub fn read_seen(root: &Path) -> Result<BTreeMap<String, Seen>, String> {
    let bytes = match std::fs::read(root.join(STATE_FILE)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(format!("VerificationUnavailable: Yavin's record of accepted registry indexes cannot be read right now ({e}); nothing was installed.")),
    };
    if !unambiguous(&bytes) {
        return Err(state_invalid());
    }
    serde_json::from_slice(&bytes).map_err(|_| state_invalid())
}

fn state_invalid() -> String {
    format!("RegistryStateInvalid: Yavin's record of the registry indexes it accepted ({STATE_FILE}) cannot be read, so an older index could not be told from a current one. It was left as it is; until it is reset (in the Extensions view), nothing with code is installed from a signed registry.")
}

/// The record as this layer found it: either read, or bytes that are not a record at all.
///
/// Those bytes have to be carried through [`SharedStore`] rather than parsed away, because this
/// is the one store where defaulting after a failed read would be the wrong answer: an empty
/// record says "nothing accepted", which admits any older index and then writes that over the
/// floor the file was holding. `encode` below refuses to write [`Record::Unreadable`], and
/// `SharedStore::update` encodes before it writes anything at all, so a record it could not
/// read is left exactly where it is.
#[derive(Debug, Clone, PartialEq)]
enum Record {
    Known(BTreeMap<String, Seen>),
    Unreadable,
}

impl Default for Record {
    fn default() -> Record {
        Record::Known(BTreeMap::new())
    }
}

/// `registry-state.json` states no version and never will: EXT-20 reads and writes it as it
/// stands, so a Yavin rolled back keeps it, and a change of format needs a new file. Saying so
/// here -- rather than looking for a top-level `version` -- also means a registry that one day
/// calls itself `version` is a registry id and not a corrupt file.
fn no_version(_text: &str) -> Result<Option<u32>, ide_workspace::durable::BadVersion> {
    Ok(None)
}

fn parse_state(text: &str, _version: u32) -> Option<Record> {
    // Duplicate keys anywhere mean two parsers could read the record differently, which for a
    // replay floor is as good as unreadable.
    if !unambiguous(text.as_bytes()) {
        return Some(Record::Unreadable);
    }
    Some(match serde_json::from_str(text) {
        Ok(seen) => Record::Known(seen),
        Err(_) => Record::Unreadable,
    })
}

fn encode_state(record: &Record) -> Result<Vec<u8>, String> {
    match record {
        // Byte for byte what EXT-20 wrote: `to_vec_pretty` over the map.
        Record::Known(seen) => serde_json::to_vec_pretty(seen).map_err(|e| e.to_string()),
        Record::Unreadable => Err(state_invalid()),
    }
}

/// The record in `root`, as every Yavin window on the machine shares it.
///
/// Built where it is needed rather than kept: the only two callers below both write, and a
/// cache would buy them nothing -- what they need from the store is that the read and the write
/// are one step no other window can interleave with. The lock and the generation live in a file
/// beside the record, so two stores over the same folder are still the same lock.
fn state_store(root: &Path) -> SharedStore<Record> {
    SharedStore::new(
        root.join(STATE_FILE),
        Codec {
            current: 0,
            version_of: no_version,
            parse: parse_state,
            encode: encode_state,
        },
    )
    .waiting_up_to(ONE_ATTEMPT)
}

/// How long one attempt waits for another window before it reports `Busy`.
const ONE_ATTEMPT: Duration = Duration::from_secs(1);

/// How long recording an accepted index keeps trying. This is a record kept in the background
/// of an install the user is already waiting on the network for, and nothing is shown if it
/// succeeds -- but if it does not, the floor was not raised, and the install must refuse rather
/// than go ahead on a record that does not know about this index.
const RECORD_PATIENCE: Duration = Duration::from_secs(15);

/// How long resetting keeps trying. Shorter: the user pressed a button and is watching, and
/// pressing it again is both obvious and safe.
const RESET_PATIENCE: Duration = Duration::from_secs(10);

/// Keeps asking while the answer is `Busy`, up to `patience` in total.
///
/// Retrying `Busy` can neither lose a change nor apply one twice: an attempt that comes back
/// `Busy` never took the lock, so it never ran the closure and never wrote a byte.
/// `NotWritable`, `Stale` and `Io` say something waiting will not mend, and come back at once.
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

/// What the user is told when a change to the record did not happen.
fn not_saved(error: StoreError) -> String {
    match error {
        StoreError::Busy => format!(
            "VerificationUnavailable: another window is writing Yavin's record of accepted registry indexes ({STATE_FILE}) and did not finish in time; nothing was changed and nothing was installed. Try again."
        ),
        // The record is there but could not be read at all, so it was not written over: it is
        // still exactly where it was. `read_seen` says the same of the same situation.
        StoreError::NotWritable => format!(
            "VerificationUnavailable: Yavin's record of accepted registry indexes ({STATE_FILE}) cannot be read right now; it was left exactly as it is and nothing was changed."
        ),
        // `Io` carries two different things. One is `encode_state`'s refusal to write over a
        // record it could not read, which is already the words for it.
        StoreError::Io(message) if message.starts_with("RegistryStateInvalid") => message,
        // The other is the filesystem saying no, which arrives as bare text like "Access is
        // denied. (os error 5)". That was tolerable while this only ever aborted an install
        // beside other errors that explained themselves; EXT-10.3 shows it to the user as a
        // warning on an index that verified, where on its own it says nothing about what
        // happened, what it affects, or that the index is still good.
        StoreError::Io(message) => format!(
            "VerificationUnavailable: Yavin accepted this registry's index but could not record \
             having done so in {STATE_FILE} ({message}). The index is verified and the extensions \
             it lists can be installed; until the record can be written, Yavin will not remember \
             this index past the end of this session."
        ),
        other => format!("InstallFailed: {STATE_FILE} could not be written ({other}); nothing was changed."),
    }
}

/// Sets the record of accepted indexes aside (`registry-state.json.reset-<ms>.bak`, kept) at
/// the user's request: replay protection starts again from the next verified index.
///
/// The move happens under the record's own lock, and the empty record that replaces it is
/// written through the store, so the generation moves: a window holding a copy of the old
/// record learns that it is out of date instead of going on trusting it.
pub fn reset_seen(root: &Path) -> Result<Option<PathBuf>, String> {
    let file = root.join(STATE_FILE);
    if !file.exists() {
        return Ok(None);
    }
    let store = state_store(root);
    let moved = insisting(RESET_PATIENCE, || {
        store.update(|record| {
            let kept = root.join(format!(
                "{STATE_FILE}.reset-{}.bak",
                ide_workspace::durable::now_millis()
            ));
            // The bytes that are there now, whatever they are: a record too damaged to read is
            // exactly the one the user is resetting, and it is kept, never deleted.
            match std::fs::rename(&file, &kept) {
                Ok(()) => {
                    *record = Record::Known(BTreeMap::new());
                    Ok(kept)
                }
                // Leave the record alone, so nothing of it is lost by this failing.
                Err(e) => Err(format!(
                    "InstallFailed: {STATE_FILE} could not be set aside ({e}); nothing was changed."
                )),
            }
        })
    })
    .map_err(not_saved)??;
    // And this run's floor with it (EXT-10.3). A reset is the user saying to forget what was
    // accepted; a floor left behind in memory would keep refusing the indexes the reset is
    // supposed to let through, until the window was restarted -- which would make the one
    // recovery this flow offers only half work.
    SESSION_FLOOR
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|(folder, _), _| folder != root);
    Ok(Some(moved))
}

/// Records `verification` (verified) as accepted, if it is newer than what was.
///
/// The read and the write are one step under the record's lock, and what the closure does is a
/// maximum: the sequence goes in only if it is above the one the file holds at that moment. So
/// whichever window writes last, the recorded floor can only go up -- two windows accepting
/// different indexes at once cannot leave the lower of them on record.
/// The highest index accepted from each registry *this run*, keyed by record folder and registry
/// id (EXT-10.3).
///
/// The file is the durable floor; this is the one that holds when the file cannot be written. A
/// device whose `registry-state.json` is read-only would otherwise accept a verified index, fail
/// to write it down, and then accept an older one from the same registry a moment later -- the
/// replay this whole flow exists to refuse, reachable without the attacker touching anything but
/// the network. Warning instead of failing (below) is only safe because of this.
///
/// Keyed by root as well as id so two records in one process are two floors. Tests are the
/// reason that matters -- they run in parallel threads over their own temporary folders -- but it
/// is also the honest key: the floor belongs to a record, not to a process.
static SESSION_FLOOR: std::sync::LazyLock<
    std::sync::Mutex<BTreeMap<(std::path::PathBuf, String), Seen>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(BTreeMap::new()));

/// The floor to check an index against: the higher of what the record holds and what this run has
/// already accepted (EXT-10.3).
///
/// A poisoned lock is recovered rather than propagated. The alternative is refusing every
/// registry fetch for the rest of the run because some unrelated thread panicked, and the value
/// behind it is a map of numbers that no panic can leave half-written.
pub fn floor(root: &Path, id: &str, from_file: Option<Seen>) -> Option<Seen> {
    let key = (root.to_path_buf(), id.to_string());
    let session = SESSION_FLOOR
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned();
    match (from_file, session) {
        (Some(file), Some(run)) if run.sequence > file.sequence => Some(run),
        (Some(file), _) => Some(file),
        (None, run) => run,
    }
}

/// Raises this run's floor for `id`, and says whether it moved.
fn raise_session_floor(root: &Path, id: &str, seen: Seen) {
    let key = (root.to_path_buf(), id.to_string());
    let mut floors = SESSION_FLOOR.lock().unwrap_or_else(|e| e.into_inner());
    match floors.get(&key) {
        Some(held) if held.sequence >= seen.sequence => {}
        _ => {
            floors.insert(key, seen);
        }
    }
}

pub fn record_seen(root: &Path, verification: &mut IndexVerification) -> Result<(), String> {
    let (Some(id), Some(sequence), true) = (
        &verification.registry_id,
        verification.sequence,
        verification.status.verified(),
    ) else {
        return Ok(());
    };
    // Fail closed, and before any lock is taken or any file created: a record that cannot be
    // read is an error (EXT-21), and nothing below may replace the floor it is holding.
    let seen = read_seen(root)?;
    // Nothing to add: the file already knows of this index or a later one. Checked here as well
    // as under the lock so that the common case -- every fetch of an index already accepted --
    // writes nothing at all and leaves the record's generation alone.
    if seen.get(id).is_some_and(|s| s.sequence >= sequence) {
        return Ok(());
    }
    // The lock lives beside the record, so the folder has to exist before the store is used;
    // `write_durably` used to be what made it.
    std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
    let sha256 = verification.sha256.clone();
    let accepted = Seen {
        sequence,
        sha256: sha256.clone(),
    };
    // Raised before the write is attempted, and kept whatever the write does. This is what makes
    // the warning below safe: an index accepted in this run is never undercut in this run, even
    // when nothing durable records it.
    raise_session_floor(root, id, accepted.clone());
    let store = state_store(root);
    let written = insisting(RECORD_PATIENCE, || {
        store.update(|record| {
            if let Record::Known(seen) = record {
                if seen.get(id).is_none_or(|s| sequence > s.sequence) {
                    seen.insert(id.clone(), accepted.clone());
                }
            }
        })
    });
    // A record that cannot be *written* does not fail an index that verified (EXT-10.3). It used
    // to: `authenticated_index` propagated this with `?`, so a read-only or full disk turned a
    // correctly signed, correctly sequenced index into a refusal -- the registry looking broken
    // because the device was.
    //
    // Deliberately not the same as a record that cannot be *read*, which stays fail-closed and
    // keeps `StateInvalid`: an unreadable record cannot say what the floor is, so an older index
    // cannot be told from a current one. An unwritable one knows the floor perfectly well; it
    // just cannot remember it past this run, and `SESSION_FLOOR` covers the rest of this run.
    if let Err(why) = written {
        verification.record_warning = Some(not_saved(why));
    }
    Ok(())
}

/// Why a code package is refused from a registry whose index has `status` (`Code: message`).
pub fn refusal(status: IndexStatus, label: &str) -> String {
    match status {
        IndexStatus::Verified => String::new(),
        IndexStatus::Unanchored => format!("RegistryUnverified: {label} comes from a registry Yavin has no key for, so its index cannot be authenticated; Yavin installs extensions with code only from an authenticated registry."),
        IndexStatus::Missing => format!("SignatureMissing: the registry's index is not signed; {label} was not installed."),
        IndexStatus::SignatureUnavailable => format!("SignatureUnavailable: the registry's signature could not be fetched, so its index could not be authenticated; {label} was not installed. This is a problem reaching the registry, not a problem with the index: try again."),
        IndexStatus::Invalid => format!("SignatureInvalid: the registry's index does not match its signature: it was changed after it was signed. {label} was not installed."),
        IndexStatus::UnknownKey => format!("UntrustedKey: the registry's index is signed with a key this Yavin does not trust for it. {label} was not installed; a Yavin update may be needed."),
        IndexStatus::KeyRevoked => format!("KeyRevoked: the registry's index is signed with a key Yavin no longer trusts (revoked). {label} was not installed."),
        IndexStatus::KeyExpired => format!("KeyExpired: the registry's index is signed with a key whose trust has ended. {label} was not installed."),
        IndexStatus::WrongRegistry => format!("WrongRegistry: the index served here is signed for another registry. {label} was not installed."),
        IndexStatus::Expired => format!("RegistryMetadataExpired: the registry's index is past its expiry date; {label} was not installed. Try again later."),
        IndexStatus::StateInvalid => format!("{} {label} was not installed.", state_invalid()),
        IndexStatus::Replay => format!("RegistryReplay: the registry served an older index than this Yavin accepts -- older than one it already accepted, or than the minimum this release requires (a downgrade). {label} was not installed."),
        IndexStatus::Malformed => format!("RegistryMetadataMalformed: the registry's index or its signature cannot be read unambiguously. {label} was not installed."),
        IndexStatus::Unavailable => format!("VerificationUnavailable: the registry's index could not be authenticated (no trust anchors); {label} was not installed."),
    }
}

#[cfg(test)]
#[path = "registry_trust_tests.rs"]
mod tests;

/// Test only: a pinned test registry and indexes signed for it.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    pub const REGISTRY_ID: &str = "acme-test";
    const SEED: [u8; 32] = [5; 32];

    /// The registry at `base` pinned under the test key.
    pub fn anchors_for(base: &str) -> Result<RegistryAnchors, String> {
        RegistryAnchors::single(
            REGISTRY_ID,
            base,
            "t",
            SigningKey::from_bytes(&SEED).verifying_key().to_bytes(),
        )
    }

    /// `index` (an object) as the registry publishes it -- with its identity, `sequence` and
    /// dates -- and its signature file.
    pub fn signed(mut index: serde_json::Value, sequence: u64) -> (String, String) {
        index["schema"] = 1.into();
        index["registryId"] = REGISTRY_ID.into();
        index["sequence"] = sequence.into();
        index["issuedAt"] = "2026-01-01".into();
        index["expiresAt"] = "2099-12-31".into();
        let text = index.to_string();
        let signature = SigningKey::from_bytes(&SEED)
            .sign(&[DOMAIN, text.as_bytes()].concat())
            .to_bytes();
        let file = serde_json::json!({
            "schema": 1, "registryId": REGISTRY_ID, "keyId": "t", "algorithm": "ed25519",
            "signature": base64::engine::general_purpose::STANDARD.encode(signature)
        });
        (text, file.to_string())
    }
}
