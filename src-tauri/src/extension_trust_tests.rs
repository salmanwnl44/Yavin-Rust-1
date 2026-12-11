use super::*;
use crate::package_trust::SignatureStatus;

fn signature() -> SignatureRecord {
    SignatureRecord {
        status: SignatureStatus::RegistrySigned,
        registry: "https://open-vsx.org".into(),
        key_id: Some("k1".into()),
        namespace: "acme".into(),
        sha256: "a".repeat(64),
        store_revision: 1,
    }
}

fn facts(signature: &SignatureRecord) -> TrustFacts<'_> {
    TrustFacts {
        id: "acme.one",
        version: "1.0.0",
        folder: ".store/acme.one/1.0.0-aaaaaaaa",
        sha256: Some("a".repeat(64).leak()),
        files_sha256: Some("b".repeat(64).leak()),
        source: "openvsx https://open-vsx.org",
        signature: Some(signature),
    }
}

/// A record verifies for exactly the facts it was made for, with the key and format it names:
/// any fact changed -- or the tag, the key id, the format -- and it does not.
#[test]
fn a_record_binds_every_fact_its_key_and_its_format() {
    let key = TrustKey::from_bytes([7; 32]);
    let sig = signature();
    let record = key.seal(&facts(&sig));
    key.verify(&facts(&sig), &record).unwrap();
    let other_sig = SignatureRecord {
        status: SignatureStatus::Missing,
        ..signature()
    };
    let changed: Vec<(&str, TrustFacts)> = vec![
        (
            "id",
            TrustFacts {
                id: "acme.two",
                ..facts(&sig)
            },
        ),
        (
            "version",
            TrustFacts {
                version: "1.0.1",
                ..facts(&sig)
            },
        ),
        (
            "folder",
            TrustFacts {
                folder: ".store/acme.one/other",
                ..facts(&sig)
            },
        ),
        (
            "package",
            TrustFacts {
                sha256: Some("c".repeat(64).leak()),
                ..facts(&sig)
            },
        ),
        (
            "no package",
            TrustFacts {
                sha256: None,
                ..facts(&sig)
            },
        ),
        (
            "files",
            TrustFacts {
                files_sha256: Some("d".repeat(64).leak()),
                ..facts(&sig)
            },
        ),
        (
            "no files",
            TrustFacts {
                files_sha256: None,
                ..facts(&sig)
            },
        ),
        (
            "source",
            TrustFacts {
                source: "registry https://example.com",
                ..facts(&sig)
            },
        ),
        (
            "signature",
            TrustFacts {
                signature: Some(&other_sig),
                ..facts(&sig)
            },
        ),
        (
            "no signature",
            TrustFacts {
                signature: None,
                ..facts(&sig)
            },
        ),
    ];
    for (what, changed) in changed {
        assert_eq!(
            key.verify(&changed, &record),
            Err(TrustFailure::Mismatch),
            "{what}"
        );
    }
    let mut tag = record.clone();
    tag.mac
        .replace_range(0..1, if tag.mac.starts_with('0') { "1" } else { "0" });
    assert_eq!(key.verify(&facts(&sig), &tag), Err(TrustFailure::Mismatch));
    assert_eq!(
        key.verify(
            &facts(&sig),
            &TrustRecord {
                mac: "zz".into(),
                ..record.clone()
            }
        ),
        Err(TrustFailure::Mismatch)
    );
    assert_eq!(
        key.verify(
            &facts(&sig),
            &TrustRecord {
                schema: 2,
                ..record.clone()
            }
        ),
        Err(TrustFailure::Schema)
    );
    // Another key: refused for its id, and -- the id forged to match -- for its tag.
    let other = TrustKey::from_bytes([9; 32]);
    assert_eq!(other.verify(&facts(&sig), &record), Err(TrustFailure::Key));
    let forged = TrustRecord {
        key_id: key.id.clone(),
        ..other.seal(&facts(&sig))
    };
    assert_eq!(
        key.verify(&facts(&sig), &forged),
        Err(TrustFailure::Mismatch)
    );
    assert_ne!(key.id, other.id);
}

#[cfg(windows)]
fn scratch(name: &str) -> crate::test_scratch::Scratch {
    let dir = std::env::temp_dir().join(format!("yavin-trust-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    crate::test_scratch::Scratch::new(dir)
}

/// The key is made once, kept DPAPI-protected (no key bytes in the file), and is the same key
/// on the next start; a key file that cannot be unwrapped is kept aside and replaced -- what was
/// made under it no longer verifies.
#[cfg(windows)]
#[test]
fn the_key_is_kept_protected_reused_and_replaced_when_unreadable() {
    let dir = scratch("key");
    let store = dpapi::Dpapi;
    let (key, note) = store.key(&dir).unwrap();
    assert!(note.is_none());
    let sealed = std::fs::read(dir.join(KEY_FILE)).unwrap();
    assert!(sealed.len() > 32, "a DPAPI blob, not the key");
    let (again, _) = store.key(&dir).unwrap();
    assert_eq!(key.id, again.id, "the same key on the next start");
    let sig = signature();
    let record = key.seal(&facts(&sig));
    again.verify(&facts(&sig), &record).unwrap();
    // Damaged: kept aside, a new key; the old records fail.
    std::fs::write(dir.join(KEY_FILE), b"not a DPAPI blob").unwrap();
    let (new, note) = store.key(&dir).unwrap();
    assert!(note.unwrap().contains("kept as"));
    assert_ne!(new.id, key.id);
    assert_eq!(new.verify(&facts(&sig), &record), Err(TrustFailure::Key));
    let aside = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".unreadable-"))
        .count();
    assert_eq!(aside, 1, "never deleted");
    // DPAPI's entropy is Yavin's: a blob protected for another purpose does not unwrap as one.
    assert!(dpapi::unprotect(b"\x01\x02").is_err());
    let _ = std::fs::remove_dir_all(dir);
}

/// A read that fails in a way that passes -- something else holding the file for a moment -- is
/// waited out, and the key is the same key. The file is not touched and nothing is kept aside.
#[cfg(windows)]
#[test]
fn a_key_held_for_a_moment_is_waited_for_not_replaced() {
    let dir = scratch("held");
    let store = dpapi::Dpapi;
    let (key, _) = store.key(&dir).unwrap();
    let file = dir.join(KEY_FILE);
    let sealed = std::fs::read(&file).unwrap();

    // Twice refused with a sharing violation, then the bytes: what a scan looks like.
    let tries = std::sync::atomic::AtomicU32::new(0);
    let read = dpapi::read_with(
        |_| match tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
            0 | 1 => Err(std::io::Error::from_raw_os_error(32)),
            _ => Ok(sealed.clone()),
        },
        &file,
    );
    assert_eq!(
        read.err(),
        Some(dpapi::KeyProblem::Transient(
            "the key file cannot be read just now (The process cannot access the file because it is being used by another process. (os error 32))".into()
        )),
        "a held file is not damaged"
    );

    // The store itself waits and ends up with the same key, and the file is as it was.
    let (again, note) = store.key(&dir).unwrap();
    assert_eq!(again.id, key.id);
    assert!(note.is_none(), "{note:?}");
    assert_eq!(std::fs::read(&file).unwrap(), sealed, "unchanged");
    assert_eq!(aside_count(&dir), 0, "nothing was set aside");
    let _ = std::fs::remove_dir_all(dir);
}

/// The waiting itself, not only how a held file is classified (EXT-9.1): a read that is refused
/// and then passes is waited out, and the key comes back. Without this, the retry was never
/// exercised -- a `read_patiently` that gave up on the first refusal would have passed every
/// test in this file, and rotating on a scan holding the file for a moment costs every trust
/// decision the user has made.
#[cfg(windows)]
#[test]
fn a_read_that_is_refused_and_then_passes_is_waited_out() {
    let dir = scratch("waited");
    let store = dpapi::Dpapi;
    let (key, _) = store.key(&dir).unwrap();
    let file = dir.join(KEY_FILE);
    let sealed = std::fs::read(&file).unwrap();

    let tries = std::sync::atomic::AtomicU32::new(0);
    let started = std::time::Instant::now();
    let read = dpapi::read_patiently_with(
        |at| {
            // Refused twice with a sharing violation -- what a scan looks like -- then the bytes.
            dpapi::read_with(
                |path| match tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 | 1 => Err(std::io::Error::from_raw_os_error(32)),
                    _ => std::fs::read(path),
                },
                at,
            )
        },
        &file,
    );
    assert_eq!(
        read.unwrap().id,
        key.id,
        "the same key, after waiting for it"
    );
    assert_eq!(
        tries.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "it retried twice"
    );
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(100),
        "it waited"
    );
    assert_eq!(std::fs::read(&file).unwrap(), sealed, "unchanged");
    assert_eq!(aside_count(&dir), 0, "nothing was set aside");
    let _ = std::fs::remove_dir_all(dir);
}

/// And the other side of it: a read that never passes is given up on, bounded, rather than
/// holding the start for ever. The failure is still `Transient`, so the caller refuses the
/// operation instead of making a new key.
#[cfg(windows)]
#[test]
fn a_read_that_never_passes_is_given_up_on_rather_than_waited_on_for_ever() {
    let dir = scratch("gaveup");
    let store = dpapi::Dpapi;
    store.key(&dir).unwrap();
    let file = dir.join(KEY_FILE);

    let started = std::time::Instant::now();
    let read = dpapi::read_patiently_with(
        |at| dpapi::read_with(|_| Err(std::io::Error::from_raw_os_error(32)), at),
        &file,
    );
    // Matched rather than printed: `TrustKey` has no `Debug`, deliberately -- a key is not a
    // thing to put in a log line.
    let why = match read {
        Err(dpapi::KeyProblem::Transient(why)) => why,
        Err(other) => panic!("still transient, so nothing is replaced over it: {other:?}"),
        Ok(_) => panic!("a read that never passes must not hand back a key"),
    };
    assert!(why.contains("cannot be read just now"), "{why}");
    let waited = started.elapsed();
    assert!(
        waited >= std::time::Duration::from_secs(1),
        "it did wait: {waited:?}"
    );
    assert!(
        waited < std::time::Duration::from_secs(10),
        "and it stopped: {waited:?}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A key file that cannot be read at all, start after start, leaves everything as it is: no new
/// key, nothing set aside. Extensions with code do not run until it can be read.
#[cfg(windows)]
#[test]
fn a_key_that_cannot_be_read_changes_nothing() {
    let dir = scratch("locked");
    let store = dpapi::Dpapi;
    let (key, _) = store.key(&dir).unwrap();
    let file = dir.join(KEY_FILE);
    let sealed = std::fs::read(&file).unwrap();
    // Held open with no sharing at all: reading it fails the way a locked file does.
    let held = {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&file)
            .unwrap()
    };

    let failed = match store.key(&dir) {
        Err(why) => why,
        Ok((_, note)) => panic!("the key cannot be read, yet one was given ({note:?})"),
    };
    assert!(failed.contains("cannot be read just now"), "{failed}");
    assert!(failed.contains("nothing has been changed"), "{failed}");
    drop(held);
    assert_eq!(std::fs::read(&file).unwrap(), sealed, "unchanged");
    assert_eq!(aside_count(&dir), 0, "nothing was set aside");
    assert_eq!(store.key(&dir).unwrap().0.id, key.id, "and it reads again");
    let _ = std::fs::remove_dir_all(dir);
}

/// A key set aside by an earlier start, next to a damaged file: it goes back, and what was
/// sealed under it verifies again.
#[cfg(windows)]
#[test]
fn a_key_kept_aside_comes_back_rather_than_being_replaced() {
    let dir = scratch("restore");
    let store = dpapi::Dpapi;
    let (key, _) = store.key(&dir).unwrap();
    let sig = signature();
    let record = key.seal(&facts(&sig));
    let file = dir.join(KEY_FILE);
    // What an earlier start did: the real key kept aside, a damaged file in its place.
    std::fs::rename(
        &file,
        dir.join(format!("{KEY_FILE}.unreadable-1700000000000.bak")),
    )
    .unwrap();
    std::fs::write(&file, b"not a DPAPI blob").unwrap();

    let (back, note) = store.key(&dir).unwrap();
    assert_eq!(back.id, key.id, "the key that was kept aside");
    assert!(note.unwrap().contains("in use again"));
    back.verify(&facts(&sig), &record)
        .expect("what it sealed verifies again");
    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(windows)]
fn aside_count(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".unreadable-"))
        .count()
}

/// Two Yavins making the key at once agree on one.
#[cfg(windows)]
#[test]
fn concurrent_starts_agree_on_one_key() {
    let dir = scratch("race");
    let ids: Vec<String> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..8)
            .map(|_| scope.spawn(|| dpapi::Dpapi.key(&dir).unwrap().0.id))
            .collect();
        workers.into_iter().map(|w| w.join().unwrap()).collect()
    });
    assert!(ids.windows(2).all(|w| w[0] == w[1]), "{ids:?}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn without_a_protected_store_there_is_no_key() {
    assert!(Unavailable.key(std::path::Path::new(".")).is_err());
}
