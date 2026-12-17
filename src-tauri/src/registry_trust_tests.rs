use super::*;
use crate::test_scratch::Scratch;
use ed25519_dalek::{Signer, SigningKey};

const BASE: &str = "https://registry.example/yavin/";
const TODAY: i64 = 20_745; // 2026-10-19

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn anchors_with(keys: &[(&str, u8, &str, Option<&str>)]) -> Result<RegistryAnchors, String> {
    let keys: Vec<serde_json::Value> = keys
        .iter()
        .map(|(id, seed, status, not_after)| {
            serde_json::json!({
                "keyId": id, "algorithm": "ed25519",
                "publicKey": crate::package_trust::tests::pem_of([*seed; 32]),
                "status": status, "notAfter": not_after,
                "added": "2026-10-19", "provenance": "a test key"
            })
        })
        .collect();
    RegistryAnchors::parse(
        &serde_json::json!({"schema": 1, "revision": 3, "registries": [
            {"id": "acme", "base": BASE, "minSequence": 0, "keys": keys}
        ]})
        .to_string(),
    )
}

fn anchors() -> Result<RegistryAnchors, String> {
    anchors_with(&[("k1", 7, "active", None)])
}

fn index(sequence: u64, registry: &str, expires: &str) -> Vec<u8> {
    index_issued(sequence, registry, "2026-10-01", expires)
}

fn index_issued(sequence: u64, registry: &str, issued: &str, expires: &str) -> Vec<u8> {
    serde_json::to_vec_pretty(&serde_json::json!({
        "schema": 1, "registryId": registry, "sequence": sequence,
        "issuedAt": issued, "expiresAt": expires,
        "name": "Acme", "categories": [], "recommended": [],
        "extensions": [{"id": "acme.one", "versions": [
            {"version": "1.0.0", "package": "packages/acme.one-1.0.0.yvx", "sha256": "a".repeat(64), "size": 10}
        ]}]
    }))
    .unwrap()
}

fn sign(seed: u8, key_id: &str, registry: &str, index: &[u8]) -> Vec<u8> {
    let signature = key(seed).sign(&[DOMAIN, index].concat()).to_bytes();
    serde_json::to_vec(&serde_json::json!({
        "schema": 1, "registryId": registry, "keyId": key_id, "algorithm": "ed25519",
        "signature": base64::engine::general_purpose::STANDARD.encode(signature)
    }))
    .unwrap()
}

fn status(
    anchors: &Result<RegistryAnchors, String>,
    index: &[u8],
    sig: Option<&[u8]>,
    seen: Option<&Seen>,
) -> IndexStatus {
    authenticate(anchors, BASE, index, sig, seen, TODAY).status
}

#[test]
fn a_signed_fresh_index_of_this_registry_verifies() {
    let index = index(5, "acme", "2027-01-01");
    let sig = sign(7, "k1", "acme", &index);
    let found = authenticate(&anchors(), BASE, &index, Some(&sig), None, TODAY);
    assert_eq!(found.status, IndexStatus::Verified);
    assert_eq!(found.registry_id.as_deref(), Some("acme"));
    assert_eq!(found.key_id.as_deref(), Some("k1"));
    assert_eq!(found.sequence, Some(5));
    assert_eq!(found.anchors_revision, 3);
}

/// The attack EXT-20 closes: the index *and* its checksums replaced together -- refused, as is
/// any change to the index or the signature, however small.
/// Freshness is judged against a clock, and a clock is something a machine's owner -- or
/// something running as them -- can set. Put forward, an index meant for later would be
/// accepted today; put back, an expired one would be accepted again. So an index issued beyond
/// a small skew is refused, and `today` is never earlier than the day this Yavin was built.
#[test]
fn an_index_from_the_future_is_refused_and_the_clock_has_a_floor() {
    let later = index_issued(5, "acme", "2027-06-01", "2028-01-01");
    let sig = sign(7, "k1", "acme", &later);
    assert_eq!(
        status(&anchors(), &later, Some(&sig), None),
        IndexStatus::Malformed,
        "issued in a future this device has not reached"
    );
    // A day or two of skew is allowed, for time zones and clocks that differ by minutes.
    let tomorrow = index_issued(5, "acme", "2026-10-02", "2028-01-01");
    let sig = sign(7, "k1", "acme", &tomorrow);
    assert_eq!(
        status(&anchors(), &tomorrow, Some(&sig), None),
        IndexStatus::Verified
    );
    // And the floor: whatever the clock says, today is not before this build.
    assert!(
        crate::package_trust::today() >= crate::package_trust::build_day(),
        "the clock has a floor"
    );
    assert!(
        crate::package_trust::build_day() > 20_000,
        "and the floor is a real day (after 2024), not zero"
    );
}

#[test]
fn a_changed_index_or_signature_does_not_verify() {
    let original = index(5, "acme", "2027-01-01");
    let sig = sign(7, "k1", "acme", &original);
    let swapped = String::from_utf8(original.clone())
        .unwrap()
        .replace(&"a".repeat(64), &"b".repeat(64));
    assert_eq!(
        status(&anchors(), swapped.as_bytes(), Some(&sig), None),
        IndexStatus::Invalid
    );
    let mut one_byte = original.clone();
    let last = one_byte.len() - 2;
    one_byte[last] ^= 1;
    assert_eq!(
        status(&anchors(), &one_byte, Some(&sig), None),
        IndexStatus::Invalid
    );
    let mut bad: serde_json::Value = serde_json::from_slice(&sig).unwrap();
    let mut bytes = base64::engine::general_purpose::STANDARD
        .decode(bad["signature"].as_str().unwrap())
        .unwrap();
    bytes[0] ^= 1;
    bad["signature"] = base64::engine::general_purpose::STANDARD
        .encode(&bytes)
        .into();
    assert_eq!(
        status(
            &anchors(),
            &original,
            Some(bad.to_string().as_bytes()),
            None
        ),
        IndexStatus::Invalid
    );
    // Without the domain prefix (a signature over the raw bytes, for another use): refused.
    let raw = key(7).sign(&original).to_bytes();
    let raw = serde_json::json!({"schema": 1, "registryId": "acme", "keyId": "k1", "algorithm": "ed25519",
        "signature": base64::engine::general_purpose::STANDARD.encode(raw)}).to_string();
    assert_eq!(
        status(&anchors(), &original, Some(raw.as_bytes()), None),
        IndexStatus::Invalid
    );
    assert_eq!(
        status(&anchors(), &original, None, None),
        IndexStatus::Missing
    );
}

#[test]
fn keys_registries_and_their_status_are_the_anchors_only() {
    let index = index(5, "acme", "2027-01-01");
    // Another key (not pinned), or a pinned key id with another key's signature.
    assert_eq!(
        status(
            &anchors(),
            &index,
            Some(&sign(9, "k9", "acme", &index)),
            None
        ),
        IndexStatus::UnknownKey
    );
    assert_eq!(
        status(
            &anchors(),
            &index,
            Some(&sign(9, "k1", "acme", &index)),
            None
        ),
        IndexStatus::Invalid
    );
    // Revoked, expired.
    let revoked = anchors_with(&[("k1", 7, "revoked", None)]);
    assert_eq!(
        status(&revoked, &index, Some(&sign(7, "k1", "acme", &index)), None),
        IndexStatus::KeyRevoked
    );
    let ended = anchors_with(&[("k1", 7, "active", Some("2026-10-18"))]);
    assert_eq!(
        status(&ended, &index, Some(&sign(7, "k1", "acme", &index)), None),
        IndexStatus::KeyExpired
    );
    // Rotation: a new key pinned beside the old; both verify what they signed; the old revoked.
    let rotated = anchors_with(&[("k1", 7, "revoked", None), ("k2", 8, "active", None)]);
    assert_eq!(
        status(&rotated, &index, Some(&sign(8, "k2", "acme", &index)), None),
        IndexStatus::Verified
    );
    assert_eq!(
        status(&rotated, &index, Some(&sign(7, "k1", "acme", &index)), None),
        IndexStatus::KeyRevoked
    );
    // Another registry: a signature or an index naming another id; a registry with no anchor.
    assert_eq!(
        status(
            &anchors(),
            &index,
            Some(&sign(7, "k1", "other", &index)),
            None
        ),
        IndexStatus::WrongRegistry
    );
    let other = index_for("other");
    assert_eq!(
        status(
            &anchors(),
            &other,
            Some(&sign(7, "k1", "acme", &other)),
            None
        ),
        IndexStatus::WrongRegistry
    );
    let elsewhere = authenticate(
        &anchors(),
        "https://registry.example/other/",
        &index,
        Some(&sign(7, "k1", "acme", &index)),
        None,
        TODAY,
    );
    assert_eq!(elsewhere.status, IndexStatus::Unanchored);
    // No anchors at all: nothing authenticates.
    assert_eq!(
        status(
            &Err("unreadable".into()),
            &index,
            Some(&sign(7, "k1", "acme", &index)),
            None
        ),
        IndexStatus::Unavailable
    );
}

fn index_for(registry: &str) -> Vec<u8> {
    index(5, registry, "2027-01-01")
}

#[test]
fn freshness_replay_and_equivocation() {
    let fresh = index(5, "acme", "2027-01-01");
    let stale = index(5, "acme", "2026-10-18");
    assert_eq!(
        status(
            &anchors(),
            &stale,
            Some(&sign(7, "k1", "acme", &stale)),
            None
        ),
        IndexStatus::Expired
    );
    let seen = Seen {
        sequence: 6,
        sha256: "x".into(),
    };
    // An older signed index (a downgrade to it): refused.
    assert_eq!(
        status(
            &anchors(),
            &fresh,
            Some(&sign(7, "k1", "acme", &fresh)),
            Some(&seen)
        ),
        IndexStatus::Replay
    );
    // The same sequence with other bytes: refused; the very same index again: fine.
    let same = Seen {
        sequence: 5,
        sha256: "x".into(),
    };
    assert_eq!(
        status(
            &anchors(),
            &fresh,
            Some(&sign(7, "k1", "acme", &fresh)),
            Some(&same)
        ),
        IndexStatus::Replay
    );
    let accepted = authenticate(
        &anchors(),
        BASE,
        &fresh,
        Some(&sign(7, "k1", "acme", &fresh)),
        None,
        TODAY,
    );
    let again = Seen {
        sequence: 5,
        sha256: accepted.sha256.clone(),
    };
    assert_eq!(
        status(
            &anchors(),
            &fresh,
            Some(&sign(7, "k1", "acme", &fresh)),
            Some(&again)
        ),
        IndexStatus::Verified
    );
    // Newer: fine.
    let newer = index(7, "acme", "2027-01-01");
    assert_eq!(
        status(
            &anchors(),
            &newer,
            Some(&sign(7, "k1", "acme", &newer)),
            Some(&seen)
        ),
        IndexStatus::Verified
    );
}

/// Signed, but not unambiguous or not well formed: refused -- a duplicate key (which two
/// parsers may read differently), missing freshness fields, another schema; a signature file
/// with a field too many, the wrong length, text instead of base64.
#[test]
fn malformed_and_ambiguous_metadata_is_refused() {
    let dup = br#"{"schema":1,"registryId":"acme","sequence":5,"issuedAt":"2026-10-01","expiresAt":"2027-01-01","extensions":[{"id":"acme.one","id":"acme.evil","versions":[]}]}"#.to_vec();
    assert!(!unambiguous(&dup));
    assert_eq!(
        status(&anchors(), &dup, Some(&sign(7, "k1", "acme", &dup)), None),
        IndexStatus::Malformed
    );
    let top_dup = br#"{"schema":1,"registryId":"acme","registryId":"acme","sequence":5,"issuedAt":"2026-10-01","expiresAt":"2027-01-01"}"#.to_vec();
    assert_eq!(
        status(
            &anchors(),
            &top_dup,
            Some(&sign(7, "k1", "acme", &top_dup)),
            None
        ),
        IndexStatus::Malformed
    );
    for bad in [
        serde_json::json!({"schema": 1, "registryId": "acme", "issuedAt": "2026-10-01", "expiresAt": "2027-01-01"}),
        serde_json::json!({"schema": 2, "registryId": "acme", "sequence": 1, "issuedAt": "2026-10-01", "expiresAt": "2027-01-01"}),
        serde_json::json!({"schema": 1, "registryId": "acme", "sequence": 1, "issuedAt": "2027-02-01", "expiresAt": "2027-01-01"}),
        serde_json::json!({"schema": 1, "registryId": "acme", "sequence": -1, "issuedAt": "2026-10-01", "expiresAt": "2027-01-01"}),
        serde_json::json!({"schema": 1, "registryId": "acme", "sequence": 1, "issuedAt": "yesterday", "expiresAt": "2027-01-01"}),
    ] {
        let bytes = serde_json::to_vec(&bad).unwrap();
        assert_eq!(
            status(
                &anchors(),
                &bytes,
                Some(&sign(7, "k1", "acme", &bytes)),
                None
            ),
            IndexStatus::Malformed,
            "{bad}"
        );
    }
    let index = index(5, "acme", "2027-01-01");
    let good: serde_json::Value = serde_json::from_slice(&sign(7, "k1", "acme", &index)).unwrap();
    let mut extra = good.clone();
    extra["note"] = "x".into();
    let mut short = good.clone();
    short["signature"] = base64::engine::general_purpose::STANDARD
        .encode([0u8; 63])
        .into();
    let mut text = good.clone();
    text["signature"] = "not base64!".into();
    let mut algorithm = good.clone();
    algorithm["algorithm"] = "rsa".into();
    for bad in [extra, short, text, algorithm] {
        assert_eq!(
            status(&anchors(), &index, Some(bad.to_string().as_bytes()), None),
            IndexStatus::Malformed,
            "{bad}"
        );
    }
    let dup_sig = format!(
        r#"{{"schema":1,"registryId":"acme","keyId":"k9","keyId":"k1","algorithm":"ed25519","signature":"{}"}}"#,
        good["signature"].as_str().unwrap()
    );
    assert_eq!(
        status(&anchors(), &index, Some(dup_sig.as_bytes()), None),
        IndexStatus::Malformed
    );
    assert_eq!(
        status(&anchors(), &index, Some(b"not json"), None),
        IndexStatus::Malformed
    );
}

#[test]
fn the_pinned_anchors_read_and_bind_the_official_registry() {
    let pinned = RegistryAnchors::parse(BUILTIN).unwrap();
    let official = pinned
        .for_base(crate::marketplace::OFFICIAL_REGISTRY)
        .expect("the official registry is pinned");
    assert_eq!(official.id, "yavin-official");
    // Same origin, another path (someone else's files on raw.githubusercontent.com): not it.
    assert!(pinned
        .for_base("https://raw.githubusercontent.com/someone/else/main/registry/")
        .is_none());
    // Malformed anchors refuse the whole file.
    for bad in [
        r#"{"schema":2,"revision":1,"registries":[]}"#,
        r#"{"schema":1,"revision":1,"registries":[{"id":"a","base":"http://x.example/","minSequence":0,"keys":[]}]}"#,
        r#"{"schema":1,"revision":1,"registries":[],"extra":1}"#,
    ] {
        assert!(RegistryAnchors::parse(bad).is_err(), "{bad}");
    }
}

fn seen_dir(label: &str) -> Scratch {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "yavin-registry-seen-{label}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    Scratch::new(dir)
}

/// A verified index from `acme`, at `sequence`, whose digest says which one it was.
fn verified(sequence: u64) -> IndexVerification {
    let fresh = index(sequence, "acme", "2027-01-01");
    let accepted = authenticate(
        &anchors(),
        BASE,
        &fresh,
        Some(&sign(7, "k1", "acme", &fresh)),
        None,
        TODAY,
    );
    assert_eq!(accepted.status, IndexStatus::Verified);
    IndexVerification {
        sequence: Some(sequence),
        sha256: format!("{sequence:064x}"),
        ..accepted
    }
}

#[test]
fn the_highest_accepted_index_is_kept() {
    let dir = seen_dir("highest");
    let mut accepted = verified(5);
    record_seen(&dir, &mut accepted).unwrap();
    assert_eq!(read_seen(&dir).unwrap()["acme"].sequence, 5);
    // An older one is never recorded over it; a refused one never at all.
    let mut older = IndexVerification {
        sequence: Some(4),
        ..accepted.clone()
    };
    record_seen(&dir, &mut older).unwrap();
    assert_eq!(read_seen(&dir).unwrap()["acme"].sequence, 5);
    let mut refused = IndexVerification {
        sequence: Some(9),
        status: IndexStatus::Invalid,
        ..accepted
    };
    record_seen(&dir, &mut refused).unwrap();
    assert_eq!(read_seen(&dir).unwrap()["acme"].sequence, 5);
}

/// Keeps asking while the answer is that another window was writing and nothing happened.
///
/// A lock every window on the machine shares cannot promise that contention never happens, so
/// `record_seen` gives up after its own patience and says so; asking again is safe precisely
/// because nothing was written. Anything else is a real failure and is raised at once.
fn insisting(what: &str, mut attempt: impl FnMut() -> Result<(), String>) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(180);
    let mut attempts = 0usize;
    loop {
        attempts += 1;
        match attempt() {
            Ok(()) => return,
            Err(error)
                if error.contains("did not finish in time")
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(5))
            }
            Err(error) => panic!("{what} gave up after {attempts} attempts: {error}"),
        }
    }
}

/// The recorded floor only ever goes up, however many windows are recording at once and
/// whichever of them writes last.
///
/// Each window read the record, raised the floor in its own copy and wrote the lot back. Two
/// doing that at once both read the same floor, and the second write decides: the record ends
/// up at whichever sequence happened to be written last rather than the highest one accepted,
/// and an index this device has already seen and accepted can be served to it again.
#[test]
fn the_recorded_floor_never_goes_down_when_windows_record_at_once() {
    let dir = seen_dir("floor-race");
    std::fs::create_dir_all(&*dir).unwrap();
    // As many writers as the machine can genuinely run at once; the sequences they record are
    // fixed whatever this comes to, so what the floor at the end proves does not change.
    let windows = std::thread::available_parallelism()
        .map_or(2, |cores| cores.get())
        .clamp(2, 6) as u64;
    let each = 20u64;
    let highest = windows * each;
    let folder: &std::path::Path = &dir;
    // Interleaved on purpose: window 0 records 1, 1 + windows, ... so the windows take turns
    // at being the one with the highest sequence so far, and a window writing an older
    // sequence last is the common case rather than a rarity. Signing and verifying an index is
    // slow enough to hide the very race these windows are in, so all of that is done before
    // any of them starts recording.
    let prepared: Vec<Vec<IndexVerification>> = (0..windows)
        .map(|window| {
            (0..each)
                .map(|step| verified(window + 1 + step * windows))
                .collect()
        })
        .collect();
    let recording = std::sync::atomic::AtomicBool::new(true);
    let reads = std::sync::atomic::AtomicU64::new(0);
    std::thread::scope(|scope| {
        // A window that only reads. The floor it is shown must never go backwards -- which is
        // what a lost write looks like from outside, and catches one anywhere in the run
        // rather than only if it happens to be the last.
        let reader = scope.spawn(|| {
            let mut floor = 0;
            while recording.load(std::sync::atomic::Ordering::Relaxed) {
                if let Some(entry) = read_seen(folder).unwrap().get("acme") {
                    assert!(
                        entry.sequence >= floor,
                        "the recorded floor went down, from {floor} to {}",
                        entry.sequence
                    );
                    floor = entry.sequence;
                    reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        });
        let writers: Vec<_> = prepared
            .iter()
            .map(|records| {
                scope.spawn(move || {
                    for verification in records {
                        // Cloned per attempt: `record_seen` now writes a warning back into the
                        // verification it is given, and these are shared across the threads.
                        insisting("a record", || {
                            record_seen(folder, &mut verification.clone())
                        });
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().expect("a window finished recording");
        }
        recording.store(false, std::sync::atomic::Ordering::Relaxed);
        reader.join().expect("the reading window");
    });
    // The reader spins as fast as it can while every window writes, so it sees the record far
    // more often than this; the floor is here so that a reader which somehow saw almost
    // nothing cannot pass by having had nothing to disagree with.
    assert!(
        reads.load(std::sync::atomic::Ordering::Relaxed) > each,
        "the reading window hardly ever saw the record"
    );
    let recorded = &read_seen(&dir).unwrap()["acme"];
    assert_eq!(
        recorded.sequence, highest,
        "the highest sequence every window accepted between them"
    );
    assert_eq!(
        recorded.sha256,
        format!("{highest:064x}"),
        "and the digest of that index, not of another one"
    );
}

/// The same thing without the race, so the maximum itself is pinned and not merely the absence
/// of a lost write: a lower sequence recorded afterwards does not lower the floor.
#[test]
fn a_lower_sequence_recorded_last_does_not_lower_the_floor() {
    let dir = seen_dir("floor-order");
    record_seen(&dir, &mut verified(9)).unwrap();
    record_seen(&dir, &mut verified(5)).unwrap();
    let recorded = &read_seen(&dir).unwrap()["acme"];
    assert_eq!(recorded.sequence, 9);
    assert_eq!(recorded.sha256, format!("{:064x}", 9));
}

/// A record that cannot be read is an error and is left exactly as it is -- never replaced by
/// one built from nothing, which would say "nothing accepted" and admit any older index.
#[test]
fn a_record_that_cannot_be_read_is_never_written_over() {
    let dir = seen_dir("fail-closed");
    std::fs::create_dir_all(&*dir).unwrap();
    let state = dir.join(STATE_FILE);
    for damaged in [
        "{ not json",
        r#"{"acme": {"sequence": 9, "sha256": "x"}, "acme": {"sequence": 1, "sha256": "y"}}"#,
        r#"{"acme": 9}"#,
    ] {
        std::fs::write(&state, damaged).unwrap();
        let refused = record_seen(&dir, &mut verified(5)).unwrap_err();
        assert!(refused.starts_with("RegistryStateInvalid"), "{refused}");
        assert_eq!(
            std::fs::read_to_string(&state).unwrap(),
            damaged,
            "left as it is"
        );
        assert!(read_seen(&dir).is_err());

        // The user's reset keeps those bytes, byte for byte, and starts the record again.
        let kept = reset_seen(&dir).unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(kept).unwrap(), damaged, "kept");
        assert!(
            read_seen(&dir).unwrap().is_empty(),
            "and nothing is accepted yet"
        );
        record_seen(&dir, &mut verified(5)).unwrap();
        assert_eq!(read_seen(&dir).unwrap()["acme"].sequence, 5);
    }
}

/// The bytes on disk are the ones EXT-20 wrote, so a Yavin rolled back to it still reads the
/// record: pretty JSON of the map, and no version marker of this layer's own.
#[test]
fn the_record_is_written_byte_for_byte_as_before() {
    let dir = seen_dir("bytes");
    record_seen(&dir, &mut verified(3)).unwrap();
    let mut expected: std::collections::BTreeMap<String, Seen> = Default::default();
    expected.insert(
        "acme".to_string(),
        Seen {
            sequence: 3,
            sha256: format!("{:064x}", 3),
        },
    );
    assert_eq!(
        std::fs::read(dir.join(STATE_FILE)).unwrap(),
        serde_json::to_vec_pretty(&expected).unwrap()
    );
}

/// Makes the record unwritable, and says whether it could be made so.
///
/// Read-only on the file itself, which on Windows is enough to fail the rename `write_durably`
/// finishes with. If the platform or the filesystem will not take it, the test says so and stops
/// rather than passing on a write that in fact succeeded.
fn make_unwritable(dir: &std::path::Path) -> bool {
    std::fs::create_dir_all(dir).unwrap();
    let file = dir.join(STATE_FILE);
    std::fs::write(&file, b"{}\n").unwrap();
    let Ok(metadata) = std::fs::metadata(&file) else {
        return false;
    };
    let mut permissions = metadata.permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&file, permissions).is_ok()
        && std::fs::metadata(&file).is_ok_and(|m| m.permissions().readonly())
}

/// Lets the scratch folder be cleaned up again afterwards.
fn make_writable(dir: &std::path::Path) {
    let file = dir.join(STATE_FILE);
    // `set_readonly(false)` is what clippy warns about on Unix, where it would widen the mode to
    // 0o666. This is the Windows read-only attribute being taken back off a scratch file so the
    // folder can be removed, which is the one case the lint is not about.
    #[cfg(windows)]
    if let Ok(metadata) = std::fs::metadata(&file) {
        let mut permissions = metadata.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        let _ = std::fs::set_permissions(&file, permissions);
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = std::fs::metadata(&file) {
            let mut permissions = metadata.permissions();
            permissions.set_mode(0o644);
            let _ = std::fs::set_permissions(&file, permissions);
        }
    }
}

/// EXT-10.3: a record that cannot be *written* does not fail an index that verified.
///
/// It used to. `authenticated_index` propagated this with `?`, so a read-only record -- a full
/// disk, a locked-down profile, a file someone marked read-only -- turned every correctly signed,
/// correctly sequenced index into a refusal. The registry looked broken because the device was,
/// and nothing said which.
///
/// Deliberately not the same as a record that cannot be *read*, which stays fail-closed: see
/// `a_record_that_cannot_be_read_is_never_written_over`. An unreadable record cannot say what the
/// floor is, so an older index cannot be told from a current one. An unwritable one knows the
/// floor perfectly well.
#[test]
fn ext103_a_record_that_cannot_be_written_still_verifies_and_warns() {
    let dir = seen_dir("unwritable");
    if !make_unwritable(&dir) {
        // Not a silent pass: if this ever stops being settable the test stops proving anything,
        // and saying so is the only way that becomes visible.
        panic!("the record could not be made read-only, so this test proves nothing");
    }

    let mut accepted = verified(7);
    let outcome = record_seen(&dir, &mut accepted);

    assert!(
        outcome.is_ok(),
        "a verified index is not refused: {outcome:?}"
    );
    assert_eq!(
        accepted.status,
        IndexStatus::Verified,
        "and it is still verified"
    );
    let warning = accepted
        .record_warning
        .as_deref()
        .expect("the window is told the acceptance was not kept");
    // The words matter here in a way they did not before: this is now shown to a person beside
    // an index that is fine, so it has to say what happened, what it affects, and that the index
    // is still good. The bare "Access is denied. (os error 5)" this used to pass through said
    // none of the three.
    assert!(warning.starts_with("VerificationUnavailable:"), "{warning}");
    assert!(warning.contains(STATE_FILE), "names the record: {warning}");
    assert!(
        warning.contains("The index is verified"),
        "says the index is still good: {warning}"
    );
    assert!(
        warning.contains("past the end of this session"),
        "says what is actually lost: {warning}"
    );

    make_writable(&dir);
}

/// EXT-10.3: and the floor it could not write down still holds for the rest of the run.
///
/// This is what makes warning instead of failing safe. Without it, a device whose record cannot
/// be written would accept a verified index, fail to remember it, and accept an older one from
/// the same registry a moment later -- the replay this whole flow exists to refuse, reached
/// without the attacker touching anything but the network.
#[test]
fn ext103_the_floor_this_run_accepted_holds_when_the_record_could_not_keep_it() {
    let dir = seen_dir("unwritable-floor");
    if !make_unwritable(&dir) {
        panic!("the record could not be made read-only, so this test proves nothing");
    }

    let mut accepted = verified(7);
    record_seen(&dir, &mut accepted).unwrap();
    assert!(
        accepted.record_warning.is_some(),
        "nothing was written down"
    );
    // Nothing durable holds it: the file is the one `make_unwritable` wrote.
    assert!(
        !read_seen(&dir).unwrap().contains_key("acme"),
        "the record really is empty, so the floor below is the in-memory one alone"
    );

    // The floor this run accepted is the one an index is now checked against.
    let held = floor(&dir, "acme", None).expect("this run remembers accepting 7");
    assert_eq!(held.sequence, 7);

    // ... and an older index from the same registry is a replay, not a fresh index.
    let fresh = index(5, "acme", "2027-01-01");
    let older = authenticate(
        &anchors(),
        BASE,
        &fresh,
        Some(&sign(7, "k1", "acme", &fresh)),
        floor(&dir, "acme", None).as_ref(),
        TODAY,
    );
    assert_eq!(
        older.status,
        IndexStatus::Replay,
        "an index below the floor this run accepted is refused: {older:?}"
    );

    // The record's own floor still wins when it is the higher of the two: the session floor is a
    // floor, not an override.
    let recorded = Seen {
        sequence: 9,
        sha256: format!("{:064x}", 9),
    };
    assert_eq!(
        floor(&dir, "acme", Some(recorded)).unwrap().sequence,
        9,
        "the higher of the two is the floor"
    );

    make_writable(&dir);
}

/// EXT-10.3: the user's reset clears this run's floor as well as the file.
///
/// A reset is the user saying to forget what was accepted, and it is the one recovery this flow
/// offers. A floor left behind in memory would keep refusing the very indexes the reset is meant
/// to let through, until the window was restarted -- so the reset would only half work, in the
/// situation where it is the only thing to try.
#[test]
fn ext103_a_reset_clears_the_floor_this_run_accepted() {
    let dir = seen_dir("reset-floor");
    let mut accepted = verified(9);
    record_seen(&dir, &mut accepted).unwrap();
    assert_eq!(read_seen(&dir).unwrap()["acme"].sequence, 9);
    assert_eq!(floor(&dir, "acme", None).unwrap().sequence, 9);

    reset_seen(&dir)
        .unwrap()
        .expect("there was a record to keep");

    assert!(
        read_seen(&dir).unwrap().is_empty(),
        "the file was set aside"
    );
    assert!(
        floor(&dir, "acme", None).is_none(),
        "and this run no longer holds a floor the reset was supposed to clear"
    );
}

// --- Through the real installer (EXT-20) ----------------------------------------------------------

use crate::extension_service::ExtensionService;
use crate::marketplace::{stage, PackageSource};
use std::sync::{Arc, Mutex};

/// What a loopback registry serves, by path: its content type and bytes.
type Files = Arc<Mutex<std::collections::BTreeMap<String, (String, Vec<u8>)>>>;

/// A registry served on loopback: what it serves at each path, changeable.
struct Served {
    files: Files,
    base: String,
}

impl Served {
    fn new() -> Served {
        let files: Files = Arc::default();
        let shared = files.clone();
        let base = crate::marketplace::tests::serve(move |path| {
            match shared
                .lock()
                .unwrap()
                .get(path.trim_start_matches("/registry/"))
            {
                Some((kind, body)) => (200, vec![("Content-Type", kind.clone())], body.clone()),
                None => (404, vec![], vec![]),
            }
        });
        Served { files, base }
    }
    fn put(&self, path: &str, kind: &str, body: Vec<u8>) {
        self.files
            .lock()
            .unwrap()
            .insert(path.into(), (kind.into(), body));
    }
    fn drop_file(&self, path: &str) {
        self.files.lock().unwrap().remove(path);
    }
    /// Publishes `packages` (id, version, bytes) in an index signed with sequence `sequence`.
    fn publish(&self, packages: &[(&str, &str, &[u8])], sequence: u64) -> (String, String) {
        let extensions: Vec<serde_json::Value> = packages
            .iter()
            .map(|(id, version, bytes)| {
                let path = format!("{id}-{version}.yvx");
                self.put(&path, "application/octet-stream", bytes.to_vec());
                serde_json::json!({"id": id, "versions": [{"version": version, "package": path,
                    "sha256": crate::marketplace::tests::sha(bytes), "size": bytes.len()}]})
            })
            .collect();
        let (index, signature) =
            fixtures::signed(serde_json::json!({"extensions": extensions}), sequence);
        self.put("index.json", "application/json", index.clone().into_bytes());
        self.put(SIGNATURE_FILE, "text/plain", signature.clone().into_bytes());
        (index, signature)
    }
}

fn package_of(dir: &Path, version: &str, code: &str) -> Vec<u8> {
    let manifest = format!(
        r#"{{"publisher":"acme","name":"hello","version":"{version}","engines":{{"yavin":"^2.0.0"}},"main":"extension.js"}}"#
    );
    let at = dir.join(format!("pkg-{version}-{}", code.len()));
    std::fs::create_dir_all(&at).unwrap();
    std::fs::read(crate::extension_package::tests::package(
        &at,
        &[
            (crate::extensions::MANIFEST_FILE, manifest.as_bytes()),
            ("extension.js", code.as_bytes()),
        ],
    ))
    .unwrap()
}

fn from(served: &Served, version: &str, bytes: &[u8]) -> PackageSource {
    PackageSource::Registry {
        registry_url: served.base.clone(),
        path: format!("acme.hello-{version}.yvx"),
        sha256: crate::marketplace::tests::sha(bytes),
        size: bytes.len() as u64,
    }
}

fn install(service: &ExtensionService, source: PackageSource, version: &str) -> Result<(), String> {
    let staged = stage(service, source, "acme.hello", version)?;
    service.commit(&staged.token, "acme.hello")?;
    service.finish(&staged.token, "acme.hello", true)
}

fn scratch(name: &str) -> Scratch {
    let dir = std::env::temp_dir().join(format!("yavin-ext20-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Scratch::new(dir)
}

/// A signed registry's package installs, its record says so -- the registry (its base URL),
/// the key, the package's SHA-256 -- and its trust record (EXT-19) makes it run, after a
/// restart too.
#[test]
fn a_package_from_a_signed_index_installs_and_is_recorded_as_such() {
    let dir = scratch("signed");
    let served = Served::new();
    let v1 = package_of(&dir, "1.0.0", "module.exports = 1;");
    served.publish(&[("acme.hello", "1.0.0", &v1)], 1);
    with_anchors(fixtures::anchors_for(&served.base), || {
        let service = ExtensionService::new(dir.join("extensions"), Vec::new());
        install(&service, from(&served, "1.0.0", &v1), "1.0.0").unwrap();
        let listed = service
            .list(None)
            .unwrap()
            .extensions
            .into_iter()
            .find(|e| e.id.as_deref() == Some("acme.hello"))
            .unwrap();
        let record = listed.signature.clone().unwrap();
        assert_eq!(
            record.status,
            crate::package_trust::SignatureStatus::IndexSigned
        );
        assert_eq!(record.registry, served.base);
        assert_eq!(record.key_id.as_deref(), Some("t"));
        assert_eq!(record.sha256, crate::marketplace::tests::sha(&v1));
        service.host_copy("acme.hello").unwrap();
        // EXT-22: and the listing says where it came from: this very registry.
        let from = listed.provenance.unwrap();
        assert_eq!(
            (from.kind, from.location.as_deref()),
            ("registry", Some(served.base.as_str()))
        );
        assert_eq!(from.sha256, Some(crate::marketplace::tests::sha(&v1)));
        drop(service);
        let service = ExtensionService::new(dir.join("extensions"), Vec::new());
        service.host_copy("acme.hello").expect("after a restart");
        drop(service);
        // The record names the registry's base URL, not just its origin: one rewritten to
        // the origin, or to another registry on it, does not vouch for this copy.
        let origin = served
            .base
            .trim_end_matches("registry/")
            .trim_end_matches('/');
        assert!(served.base.starts_with(origin) && served.base.len() > origin.len() + 1);
        let root = dir.join("extensions");
        let mut was = served.base.clone();
        for other in [origin.to_string(), format!("{origin}/other/")] {
            for name in [
                crate::extension_service::INVENTORY,
                crate::extension_service::LAST_GOOD,
            ] {
                let path = root.join(name);
                let text = std::fs::read_to_string(&path).unwrap();
                assert!(text.contains(&format!("\"registry\": \"{was}\"")), "{name}");
                let text = text.replace(
                    &format!("\"registry\": \"{was}\""),
                    &format!("\"registry\": \"{other}\""),
                );
                std::fs::write(&path, text).unwrap();
            }
            was = other.clone();
            let service = ExtensionService::new(root.clone(), Vec::new());
            let listed = service
                .list(None)
                .unwrap()
                .extensions
                .into_iter()
                .find(|e| e.id.as_deref() == Some("acme.hello"))
                .unwrap();
            assert!(
                listed.signature.is_none(),
                "{other}: not this registry's record"
            );
            assert!(
                service.host_copy("acme.hello").is_err(),
                "{other}: nor trusted"
            );
        }
    });
}

/// The attack: index and checksums replaced together -- and every other way an update's
/// metadata or bytes can be wrong. Each is refused; the installed version, its grant, its
/// trust record and its signature record are exactly as they were, and it still runs.
#[test]
fn a_malicious_update_is_refused_and_the_installed_version_kept() {
    let dir = scratch("update");
    let served = Served::new();
    let v1 = package_of(&dir, "1.0.0", "module.exports = 1;");
    let evil = package_of(&dir, "2.0.0", "module.exports = 'evil';");
    let good2 = package_of(&dir, "2.0.0", "module.exports = 2;");
    let (index1, sig1) = served.publish(&[("acme.hello", "1.0.0", &v1)], 5);
    with_anchors(fixtures::anchors_for(&served.base), || {
        let root = dir.join("extensions");
        let service = ExtensionService::new(root.clone(), Vec::new());
        install(&service, from(&served, "1.0.0", &v1), "1.0.0").unwrap();
        let before =
            std::fs::read_to_string(root.join(crate::extension_service::INVENTORY)).unwrap();
        let refuse = |what: &str, source: PackageSource, code: &str| {
            let error = install(&service, source, "2.0.0").unwrap_err();
            assert!(error.starts_with(code), "{what}: {error}");
            assert_eq!(
                std::fs::read_to_string(root.join(crate::extension_service::INVENTORY)).unwrap(),
                before,
                "{what}: nothing changed"
            );
            service
                .host_copy("acme.hello")
                .unwrap_or_else(|e| panic!("{what}: {e}"));
        };
        // 1. The index and its checksum replaced together; the old signature served beside it.
        served.put(
            "acme.hello-2.0.0.yvx",
            "application/octet-stream",
            evil.clone(),
        );
        let forged = index1.replace(
            r#""versions":[{"#,
            &format!(
                r#""versions":[{{"version":"2.0.0","package":"acme.hello-2.0.0.yvx","sha256":"{}","size":{}}},{{"#,
                crate::marketplace::tests::sha(&evil),
                evil.len()
            ),
        );
        assert_ne!(forged, index1);
        served.put("index.json", "application/json", forged.into_bytes());
        refuse(
            "index and checksum replaced",
            from(&served, "2.0.0", &evil),
            "SignatureInvalid",
        );
        // 2. The signature removed.
        served.drop_file(SIGNATURE_FILE);
        refuse(
            "no signature",
            from(&served, "2.0.0", &evil),
            "SignatureMissing",
        );
        // 3. Signed properly for 2.0.0 -- and then other bytes served for the package.
        served.publish(&[("acme.hello", "2.0.0", &good2)], 6);
        // The same size as the published package, other bytes.
        let swapped = package_of(&dir, "2.0.0", "module.exports = 3;");
        assert_eq!(swapped.len(), good2.len());
        served.put("acme.hello-2.0.0.yvx", "application/octet-stream", swapped);
        refuse(
            "package substituted",
            from(&served, "2.0.0", &good2),
            "IntegrityFailed",
        );
        // 4. Replay: the older signed index again (sequence 5, after 6 was accepted).
        served.put(
            "index.json",
            "application/json",
            index1.clone().into_bytes(),
        );
        served.put(SIGNATURE_FILE, "text/plain", sig1.clone().into_bytes());
        refuse(
            "replay of an older index",
            from(&served, "1.0.0", &v1),
            "RegistryReplay",
        );
    });
    // 5. Another key; another registry; a revoked key -- under anchors that say so.
    // 5. A pinned key id, but not the key that signed (another key is pinned under "t").
    let another = ed25519_dalek::SigningKey::from_bytes(&[9; 32])
        .verifying_key()
        .to_bytes();
    with_anchors(
        RegistryAnchors::single(fixtures::REGISTRY_ID, &served.base, "t", another),
        || {
            served.publish(&[("acme.hello", "2.0.0", &good2)], 7);
            let service = ExtensionService::new(dir.join("extensions"), Vec::new());
            let error = install(&service, from(&served, "2.0.0", &good2), "2.0.0").unwrap_err();
            assert!(error.starts_with("SignatureInvalid"), "{error}");
        },
    );
    with_anchors(
        RegistryAnchors::single(
            "someone-else",
            &served.base,
            "t",
            ed25519_dalek::SigningKey::from_bytes(&[5; 32])
                .verifying_key()
                .to_bytes(),
        ),
        || {
            let service = ExtensionService::new(dir.join("extensions"), Vec::new());
            let error = install(&service, from(&served, "2.0.0", &good2), "2.0.0").unwrap_err();
            assert!(error.starts_with("WrongRegistry"), "{error}");
        },
    );
}

/// A registry with no pinned key (one a user names): its index cannot be authenticated -- a
/// package with code is refused, a declarative one installed (unsigned, said so).
#[test]
fn an_unpinned_registry_installs_no_code() {
    let dir = scratch("unpinned");
    let served = Served::new();
    let code = package_of(&dir, "1.0.0", "module.exports = 1;");
    served.publish(&[("acme.hello", "1.0.0", &code)], 1);
    with_anchors(
        RegistryAnchors::parse(r#"{"schema":1,"revision":1,"registries":[]}"#),
        || {
            let service = ExtensionService::new(dir.join("extensions"), Vec::new());
            let error = install(&service, from(&served, "1.0.0", &code), "1.0.0").unwrap_err();
            assert!(error.starts_with("RegistryUnverified"), "{error}");
            // Declarative: installed, unsigned.
            let manifest = r#"{"publisher":"acme","name":"hello","version":"1.0.1","engines":{"yavin":"^2.0.0"},"contributes":{"configuration":{"properties":{"acme.hello.x":{"type":"boolean","default":true,"description":"X."}}}}}"#;
            let at = dir.join("declarative");
            std::fs::create_dir_all(&at).unwrap();
            let theme = std::fs::read(crate::extension_package::tests::package(
                &at,
                &[(crate::extensions::MANIFEST_FILE, manifest.as_bytes())],
            ))
            .unwrap();
            served.publish(&[("acme.hello", "1.0.1", &theme)], 2);
            install(&service, from(&served, "1.0.1", &theme), "1.0.1").unwrap();
            let listed = service
                .list(None)
                .unwrap()
                .extensions
                .into_iter()
                .find(|e| e.id.as_deref() == Some("acme.hello"))
                .unwrap();
            assert_eq!(
                listed.signature.unwrap().status,
                crate::package_trust::SignatureStatus::Missing
            );
        },
    );
}

/// Offline (the registry unreachable), or stopped mid-update: nothing installed, nothing
/// changed; a signed index accepted before is not trusted from memory -- it is fetched and
/// checked again.
#[test]
fn offline_and_interrupted_updates_change_nothing() {
    let dir = scratch("offline");
    let served = Served::new();
    let v1 = package_of(&dir, "1.0.0", "module.exports = 1;");
    let v2 = package_of(&dir, "2.0.0", "module.exports = 2;");
    served.publish(&[("acme.hello", "1.0.0", &v1)], 1);
    with_anchors(fixtures::anchors_for(&served.base), || {
        let root = dir.join("extensions");
        let service = ExtensionService::new(root.clone(), Vec::new());
        install(&service, from(&served, "1.0.0", &v1), "1.0.0").unwrap();
        let before =
            std::fs::read_to_string(root.join(crate::extension_service::INVENTORY)).unwrap();
        // The index gone (unreachable for it): refused.
        served.drop_file("index.json");
        assert!(install(&service, from(&served, "2.0.0", &v2), "2.0.0").is_err());
        // Stopped after staging: the next start keeps 1.0.0, verified.
        served.publish(&[("acme.hello", "2.0.0", &v2)], 2);
        *service.crash_at.lock().unwrap() = Some("staged");
        assert!(install(&service, from(&served, "2.0.0", &v2), "2.0.0").is_err());
        drop(service);
        let service = ExtensionService::new(root.clone(), Vec::new());
        service.list(None).unwrap();
        // Nothing of either attempt is installed: the copies and grants as they were after 1.0.0
        // (the interrupted one is only noted, as discarded).
        let read = |text: &str| {
            let value: serde_json::Value = serde_json::from_str(text).unwrap();
            (value["extensions"].clone(), value["grants"].clone())
        };
        assert_eq!(
            read(&std::fs::read_to_string(root.join(crate::extension_service::INVENTORY)).unwrap()),
            read(&before)
        );
        service.host_copy("acme.hello").unwrap();
    });
}

/// A local file is never recorded or shown as from a signed index -- not even with a record
/// forged to say so.
#[test]
fn a_file_is_never_index_signed() {
    let dir = scratch("file");
    let v1 = package_of(&dir, "1.0.0", "module.exports = 1;");
    let file = dir.join("hello.yvx");
    std::fs::write(&file, &v1).unwrap();
    let root = dir.join("extensions");
    let service = ExtensionService::new(root.clone(), Vec::new());
    install(
        &service,
        PackageSource::File {
            path: file.to_string_lossy().into(),
        },
        "1.0.0",
    )
    .unwrap();
    let listed = |service: &ExtensionService| {
        service
            .list(None)
            .unwrap()
            .extensions
            .into_iter()
            .find(|e| e.id.as_deref() == Some("acme.hello"))
            .unwrap()
    };
    assert_eq!(
        listed(&service).signature.unwrap().status,
        crate::package_trust::SignatureStatus::Missing
    );
    drop(service);
    for name in [
        crate::extension_service::INVENTORY,
        crate::extension_service::LAST_GOOD,
    ] {
        let path = root.join(name);
        let text = std::fs::read_to_string(&path)
            .unwrap()
            .replace("\"status\": \"missing\"", "\"status\": \"indexSigned\"");
        std::fs::write(&path, text).unwrap();
    }
    let service = ExtensionService::new(root, Vec::new());
    assert!(
        listed(&service).signature.is_none(),
        "a forged record is not shown"
    );
    assert!(
        service
            .host_copy("acme.hello")
            .unwrap_err()
            .starts_with("TrustStateInvalid"),
        "nor trusted"
    );
}

/// The registry in the repository -- what users download -- verifies under the anchors this
/// Yavin pins, as the official registry; changed by one byte, it does not.
#[test]
fn the_published_registry_verifies_under_the_pinned_key() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("registry");
    let index = std::fs::read(folder.join("index.json")).unwrap();
    let signature = std::fs::read(folder.join(SIGNATURE_FILE)).unwrap();
    let pinned = RegistryAnchors::parse(BUILTIN);
    let found = authenticate(
        &pinned,
        crate::marketplace::OFFICIAL_REGISTRY,
        &index,
        Some(&signature),
        None,
        crate::package_trust::today(),
    );
    assert_eq!(found.status, IndexStatus::Verified, "{found:?}");
    assert_eq!(found.registry_id.as_deref(), Some("yavin-official"));
    let mut changed = index.clone();
    let at = changed.len() / 2;
    changed[at] ^= 0x20;
    let refused = authenticate(
        &pinned,
        crate::marketplace::OFFICIAL_REGISTRY,
        &changed,
        Some(&signature),
        None,
        crate::package_trust::today(),
    );
    assert_ne!(refused.status, IndexStatus::Verified);
}

/// EXT-21: Yavin's record of accepted indexes, unreadable -- damaged, or rewritten -- is never
/// taken as "nothing accepted" (an older index could then be accepted, and the next write would
/// erase the record): code is not installed from a signed registry, the record is left byte for
/// byte, and only the user's reset sets it aside (kept) so verification starts again.
#[test]
fn an_unreadable_replay_record_refuses_installs_until_reset() {
    let dir = scratch("state");
    let served = Served::new();
    let v1 = package_of(&dir, "1.0.0", "module.exports = 1;");
    served.publish(&[("acme.hello", "1.0.0", &v1)], 3);
    with_anchors(fixtures::anchors_for(&served.base), || {
        let root = dir.join("extensions");
        let state = root.join(STATE_FILE);
        for damaged in [
            "{ not json",
            r#"{"acme-test": {"sequence": 9, "sha256": "x"}, "acme-test": {"sequence": 1, "sha256": "y"}}"#,
            // JSON, unambiguous, but not the record's shape.
            r#"{"acme-test": 9}"#,
        ] {
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(&state, damaged).unwrap();
            let service = ExtensionService::new(root.clone(), Vec::new());
            let refused = install(&service, from(&served, "1.0.0", &v1), "1.0.0").unwrap_err();
            assert!(refused.starts_with("RegistryStateInvalid"), "{refused}");
            assert_eq!(
                std::fs::read_to_string(&state).unwrap(),
                damaged,
                "left as it is"
            );
            assert!(read_seen(&root).is_err());
            // Said as such: the index verifies, but is not taken as verified.
            let registry = crate::marketplace::registry(&served.base).unwrap();
            let (_, shown) =
                crate::marketplace::authenticated_index(&registry, Some(&root)).unwrap();
            assert_eq!(shown.status, IndexStatus::StateInvalid, "{damaged}");
            assert_eq!(std::fs::read_to_string(&state).unwrap(), damaged);
            let kept = reset_seen(&root).unwrap().unwrap();
            assert_eq!(
                std::fs::read_to_string(kept).unwrap(),
                damaged,
                "kept on reset"
            );
            install(&service, from(&served, "1.0.0", &v1), "1.0.0").unwrap();
            assert_eq!(read_seen(&root).unwrap()[fixtures::REGISTRY_ID].sequence, 3);
            service.uninstall("acme.hello", false).unwrap();
        }
    });
}

/// EXT-23: a signature record is shown only for the very bytes it was checked against. One
/// whose SHA-256 is not the copy's package -- the inventory edited -- is never listed (the
/// page would say "Verified registry metadata" for bytes it never matched), and the copy does
/// not run (its trust record binds the record too, EXT-19).
#[test]
fn a_listed_signature_record_must_be_the_copys_own() {
    let dir = scratch("own-record");
    let served = Served::new();
    let v1 = package_of(&dir, "1.0.0", "module.exports = 1;");
    served.publish(&[("acme.hello", "1.0.0", &v1)], 1);
    with_anchors(fixtures::anchors_for(&served.base), || {
        let root = dir.join("extensions");
        let service = ExtensionService::new(root.clone(), Vec::new());
        install(&service, from(&served, "1.0.0", &v1), "1.0.0").unwrap();
        drop(service);
        for name in [
            crate::extension_service::INVENTORY,
            crate::extension_service::LAST_GOOD,
        ] {
            let path = root.join(name);
            let mut value: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            value["extensions"]["acme.hello"]["active"]["signature"]["sha256"] =
                serde_json::json!("0".repeat(64));
            std::fs::write(&path, value.to_string()).unwrap();
        }
        let service = ExtensionService::new(root, Vec::new());
        let listed = service
            .list(None)
            .unwrap()
            .extensions
            .into_iter()
            .find(|e| e.id.as_deref() == Some("acme.hello"))
            .unwrap();
        assert!(
            listed.signature.is_none(),
            "not this copy's record: not shown"
        );
        assert!(service
            .host_copy("acme.hello")
            .unwrap_err()
            .starts_with("TrustStateInvalid"));
    });
}

/// EXT-24: the freshness floor a release pins. A device that has accepted nothing -- a first
/// install, a reinstall, a reset or lost record -- still refuses an index below it, whatever the
/// registry serves; at or above it, the index is fresh. A device's own record above the floor
/// still holds, and a floor above a device's record (an older release's) raises it. The floor is
/// the registry's, not a key's: a rotated key's index is held to it the same.
#[test]
fn a_release_pinned_floor_refuses_older_indexes_on_every_device() {
    let floor = |n| anchors().map(|a| a.with_min_sequence(n));
    let signed = |sequence, seed, key| {
        let text = index(sequence, "acme", "2027-01-01");
        let sig = sign(seed, key, "acme", &text);
        (text, sig)
    };
    // Nothing accepted on this device: below the floor refused, at and above it accepted.
    for (sequence, expected) in [
        (3, IndexStatus::Replay),
        (4, IndexStatus::Verified),
        (9, IndexStatus::Verified),
    ] {
        let (text, sig) = signed(sequence, 7, "k1");
        assert_eq!(
            status(&floor(4), &text, Some(&sig), None),
            expected,
            "{sequence}"
        );
    }
    // The device's record above the floor still holds: an index between them is a replay.
    let (five, five_sig) = signed(5, 7, "k1");
    let seen = Seen {
        sequence: 6,
        sha256: "x".into(),
    };
    assert_eq!(
        status(&floor(4), &five, Some(&five_sig), Some(&seen)),
        IndexStatus::Replay
    );
    // A record below the floor (kept from an older release): the floor wins.
    let low = Seen {
        sequence: 2,
        sha256: "x".into(),
    };
    let (three, three_sig) = signed(3, 7, "k1");
    assert_eq!(
        status(&floor(4), &three, Some(&three_sig), Some(&low)),
        IndexStatus::Replay
    );
    // A rotated key (k2 beside the revoked k1) is held to the same floor.
    let rotated = anchors_with(&[("k1", 7, "revoked", None), ("k2", 8, "active", None)])
        .map(|a| a.with_min_sequence(4));
    let (old, old_sig) = signed(3, 8, "k2");
    assert_eq!(
        status(&rotated, &old, Some(&old_sig), None),
        IndexStatus::Replay
    );
    let (new, new_sig) = signed(4, 8, "k2");
    assert_eq!(
        status(&rotated, &new, Some(&new_sig), None),
        IndexStatus::Verified
    );
    // An expired index is expired whatever its sequence.
    let expired = index(9, "acme", "2026-10-18");
    let expired_sig = sign(7, "k1", "acme", &expired);
    assert_eq!(
        status(&floor(4), &expired, Some(&expired_sig), None),
        IndexStatus::Expired
    );
}

/// EXT-24: the floor needs no record at all -- the replay record reset by the user (kept aside),
/// or lost -- and an older signed index is still refused, through the real installer; the
/// record is not written for a refused index; one at the floor installs.
#[test]
fn the_floor_holds_after_the_replay_record_is_reset_or_lost() {
    let dir = scratch("floor");
    let served = Served::new();
    let v1 = package_of(&dir, "1.0.0", "module.exports = 1;");
    with_anchors(
        fixtures::anchors_for(&served.base).map(|a| a.with_min_sequence(5)),
        || {
            let root = dir.join("extensions");
            let state = root.join(STATE_FILE);
            let service = ExtensionService::new(root.clone(), Vec::new());
            // An old, properly signed index (sequence 4): refused on this fresh device.
            served.publish(&[("acme.hello", "1.0.0", &v1)], 4);
            let refused = install(&service, from(&served, "1.0.0", &v1), "1.0.0").unwrap_err();
            assert!(refused.starts_with("RegistryReplay"), "{refused}");
            assert!(!state.exists(), "nothing recorded for a refused index");
            // At the floor: installs, and is recorded.
            served.publish(&[("acme.hello", "1.0.0", &v1)], 5);
            install(&service, from(&served, "1.0.0", &v1), "1.0.0").unwrap();
            assert_eq!(read_seen(&root).unwrap()[fixtures::REGISTRY_ID].sequence, 5);
            service.uninstall("acme.hello", false).unwrap();
            // The record reset (kept aside), then lost: the old index is still refused.
            let kept = reset_seen(&root).unwrap().unwrap();
            assert!(kept.exists());
            served.publish(&[("acme.hello", "1.0.0", &v1)], 4);
            for _ in ["reset", "lost"] {
                let refused = install(&service, from(&served, "1.0.0", &v1), "1.0.0").unwrap_err();
                assert!(refused.starts_with("RegistryReplay"), "{refused}");
                let _ = std::fs::remove_file(&state);
            }
        },
    );
}

/// EXT-24: the release's pinned floor is the published registry's sequence or below -- else
/// this Yavin would refuse the live index -- and every pinned registry has one.
#[test]
fn the_pinned_floor_admits_the_published_registry() {
    let pinned = RegistryAnchors::parse(BUILTIN).unwrap();
    let official = pinned
        .for_base("https://raw.githubusercontent.com/salmanwnl44/Yavin-Rust-1/main/registry/")
        .unwrap();
    let published: serde_json::Value =
        serde_json::from_str(include_str!("../../registry/index.json")).unwrap();
    let sequence = published["sequence"].as_u64().unwrap();
    assert!(official.min_sequence >= 1, "a floor is pinned");
    assert!(
        official.min_sequence <= sequence,
        "the floor {} admits the published sequence {sequence}",
        official.min_sequence
    );
    // A floor is required: anchors without one are refused whole.
    let without = BUILTIN.replace("\"minSequence\": 1,", "");
    assert!(RegistryAnchors::parse(&without).is_err());
}

// --- EXT-10.2 the index and its signature as one file -------------------------------------------

/// An envelope holding `index` and a signature over it, as `build-registry.mjs` publishes one.
fn envelope(seed: u8, key_id: &str, registry: &str, index: &[u8]) -> Vec<u8> {
    let record: serde_json::Value =
        serde_json::from_slice(&sign(seed, key_id, registry, index)).unwrap();
    let mut one = record.as_object().unwrap().clone();
    one.insert(
        "index".into(),
        serde_json::Value::String(base64::engine::general_purpose::STANDARD.encode(index)),
    );
    serde_json::to_vec(&one).unwrap()
}

/// EXT-10.2: one fetch carries both, and what comes out of it verifies exactly as the pair does.
///
/// The point of the envelope is that the index cannot be stale with respect to the signature over
/// it, so the two must reach the same verdict: `open_envelope` hands `authenticate` the same two
/// arguments the two-file path hands it, which is why there is one implementation of every rule
/// about anchors, sequences, expiry and key status rather than two.
#[test]
fn ext102_an_envelope_verifies_exactly_as_the_pair_does() {
    let index = index(1, "acme", "2027-01-01");
    let sealed = envelope(7, "k1", "acme", &index);
    let (out, signature) = open_envelope(&sealed, 4 * 1024 * 1024).unwrap();
    assert_eq!(out, index, "the index bytes come back exactly");
    // The same verdict as the pair, from the same function.
    assert_eq!(
        status(&anchors(), &out, Some(&signature), None),
        IndexStatus::Verified
    );
    assert_eq!(
        status(
            &anchors(),
            &index,
            Some(&sign(7, "k1", "acme", &index)),
            None
        ),
        IndexStatus::Verified
    );
}

/// EXT-10.2: an envelope whose index was changed does not verify. The signature is over the index
/// bytes, so changing them inside the envelope breaks it exactly as changing `index.json` would.
#[test]
fn ext102_a_changed_envelope_does_not_verify() {
    let index = index(1, "acme", "2027-01-01");
    let sealed = envelope(7, "k1", "acme", &index);
    let mut one: serde_json::Value = serde_json::from_slice(&sealed).unwrap();
    let swapped = index_issued(1, "acme", "2026-10-19", "2027-06-01");
    one["index"] =
        serde_json::Value::String(base64::engine::general_purpose::STANDARD.encode(&swapped));
    let (out, signature) = open_envelope(&serde_json::to_vec(&one).unwrap(), 4 * 1024 * 1024)
        .expect("it is still well-formed: the bytes inside it are what changed");
    assert_eq!(out, swapped);
    assert_eq!(
        status(&anchors(), &out, Some(&signature), None),
        IndexStatus::Invalid,
        "the signature is over the bytes, so other bytes do not verify"
    );
}

/// EXT-10.2 step 4: the limit that applies to `index.json` applies to what an envelope holds.
///
/// Without this, the envelope would be a way around `MAX_INDEX`: the envelope's own bound has to
/// allow for base64's 4/3 expansion, so a bound on the envelope alone admits a larger index than
/// the two-file path ever would.
#[test]
fn ext102_the_index_limit_applies_inside_the_envelope() {
    let index = index(1, "acme", "2027-01-01");
    let sealed = envelope(7, "k1", "acme", &index);
    let small = (index.len() - 1) as u64;
    let refused = open_envelope(&sealed, small).unwrap_err();
    assert!(
        refused.starts_with("RegistryIndexInvalid:") && refused.contains("over the"),
        "{refused}"
    );
    // And it is the decoded length that is measured, not the envelope's.
    assert!(open_envelope(&sealed, index.len() as u64).is_ok());
}

/// EXT-10.2: the strictness the pair has, the envelope has. A field nobody expects, a missing
/// one, a wrong schema, duplicate keys and bad base64 are each refused -- and refused by
/// `open_envelope`, before anything is verified, so a malformed envelope never reaches the
/// signature check at all.
#[test]
fn ext102_a_malformed_envelope_is_refused() {
    let index = index(1, "acme", "2027-01-01");
    let good = envelope(7, "k1", "acme", &index);
    let edited = |f: &dyn Fn(&mut serde_json::Map<String, serde_json::Value>)| {
        let mut one: serde_json::Value = serde_json::from_slice(&good).unwrap();
        f(one.as_object_mut().unwrap());
        serde_json::to_vec(&one).unwrap()
    };
    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "an unknown field",
            edited(&|m| {
                m.insert("extra".into(), serde_json::Value::Bool(true));
            }),
        ),
        (
            "no index",
            edited(&|m| {
                m.remove("index");
            }),
        ),
        (
            "no signature",
            edited(&|m| {
                m.remove("signature");
            }),
        ),
        (
            "schema 2",
            edited(&|m| {
                m.insert("schema".into(), serde_json::json!(2));
            }),
        ),
        (
            "index that is not base64",
            edited(&|m| {
                m.insert("index".into(), serde_json::json!("not base64 !!!"));
            }),
        ),
        ("not JSON at all", b"{".to_vec()),
        (
            // Written out rather than built from `good`, which would depend on serde's field
            // order: the point is two keys of the same name, and the rest need only be plausible.
            "a duplicate key",
            br#"{"schema":1,"schema":1,"registryId":"acme","keyId":"k1","algorithm":"ed25519","signature":"AA==","index":"e30="}"#.to_vec(),
        ),
    ];
    for (what, bytes) in cases {
        let refused = open_envelope(&bytes, 4 * 1024 * 1024);
        assert!(
            refused.is_err(),
            "{what} should be refused, got {:?}",
            refused.map(|(i, _)| i.len())
        );
        assert!(
            refused.unwrap_err().starts_with("RegistryIndexInvalid:"),
            "{what} is reported as an invalid index"
        );
    }
}
