//! LH-6.4: the store leaves no temporary file behind.
//!
//! Two halves, and they pull against each other. A transaction that is dropped without
//! committing must take its temporary with it, there and then -- not leave it for the next
//! open, because a session that hits many early returns may never reach one. And the sweep that
//! does run at open must remove only this crate's own temporaries: `gc/` and `cache/` hold live
//! files, and a sweep that got greedy there would delete the GC journal or a scan cache.

mod common;

use common::*;
use ide_localgit::index::{stage, StagePath};
use ide_localgit::*;
use std::fs;
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;

fn setup(label: &str) -> (Fixture, Mutex<Repository>, SnapshotEngine) {
    let f = Fixture::new(label);
    let repo = Mutex::new(f.open().unwrap());
    let engine = engine_for(&repo, &f.project);
    (f, repo, engine)
}

/// A temporary of exactly the shape `write_durably` makes, so a test is about the real sweep.
fn hand_placed(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    fs::create_dir_all(dir).unwrap();
    let at = dir.join(format!(".{name}.4242-0.yavin-tmp"));
    fs::write(&at, b"half a write").unwrap();
    at
}

/// The case that made this a bug rather than a tidiness complaint: `set_paths` puts trees into
/// the transaction and then returns early for the *second* path, so the temporary already has
/// bytes in it when the `?` fires.
#[test]
fn an_early_error_while_staging_leaves_no_temporary() {
    let (f, repo, engine) = setup("storage-early-error");
    write(&f.project.join("a.txt"), "staged");
    write(&f.project.join("b.txt"), "never reached");

    let failed = stage(
        &engine,
        &repo,
        &SnapshotRequest::default(),
        &Control {
            cancel: &AtomicBool::new(false),
            progress: &|_| {},
        },
        &[
            StagePath {
                folder: None,
                path: "a.txt".into(),
            },
            // No such folder: the error comes after the first path was written.
            StagePath {
                folder: Some(FolderId::new("folder-nobody-has").unwrap()),
                path: "b.txt".into(),
            },
        ],
    );
    assert!(matches!(failed, Err(LgError::NotFound(_))), "{failed:?}");

    assert_eq!(
        repo.lock().unwrap().stray_temporaries(),
        Vec::<String>::new(),
        "the dropped transaction took its segment with it",
    );
}

/// The same thing from the other side: a transaction dropped without `commit` cleans up, while
/// one that committed leaves a published segment that no sweep may touch.
#[test]
fn a_dropped_transaction_cleans_up_and_a_committed_one_is_left_alone() {
    let f = Fixture::new("storage-drop-vs-commit");
    let mut repo = f.open().unwrap();

    let mut txn = repo.begin_write().unwrap();
    txn.put_blob(b"never published").unwrap();
    drop(txn);
    assert_eq!(repo.stray_temporaries(), Vec::<String>::new());

    let mut txn = repo.begin_write().unwrap();
    let kept = txn.put_blob(b"published").unwrap();
    txn.commit().unwrap();
    assert_eq!(repo.stray_temporaries(), Vec::<String>::new());

    // Reopened by a writer, so the sweep runs: the committed object is still there.
    drop(repo);
    let repo = f.open().unwrap();
    assert_eq!(repo.read_blob(&kept, 1 << 20).unwrap(), b"published");
}

/// `gc/` and `cache/` are written durably too, so they collect the same temporaries -- and they
/// hold live files beside them, which is the whole reason the sweep is suffix-matched.
#[test]
fn the_sweep_reaches_gc_and_cache_and_takes_nothing_else() {
    let f = Fixture::new("storage-sweep-folders");
    let repo = f.open().unwrap();
    let store = f.store();
    drop(repo);

    let temps = [
        hand_placed(&store.join("gc"), "journal.json"),
        hand_placed(&store.join("cache"), "scan-folder-1.bin"),
        hand_placed(&store.join("tmp"), "seg-1-2-3.ylseg"),
        hand_placed(&store, "refs.json"),
    ];
    // Live files beside them, each with a name a greedier sweep would have taken: a leading dot
    // without the suffix, and the suffix without the leading dot.
    let live = [
        (store.join("gc").join("journal.json"), "the journal"),
        (store.join("cache").join("scan-folder-1.bin"), "a cache"),
        (store.join("gc").join(".hidden"), "dotted, not ours"),
        (store.join("cache").join("notes.yavin-tmp"), "suffixed only"),
    ];
    for (at, what) in &live {
        fs::write(at, what.as_bytes()).unwrap();
    }

    let repo = f.open().unwrap();
    for at in &temps {
        assert!(!at.exists(), "still there: {}", at.display());
    }
    for (at, what) in &live {
        assert_eq!(
            fs::read_to_string(at).unwrap(),
            *what,
            "removed or changed: {}",
            at.display(),
        );
    }
    assert_eq!(repo.stray_temporaries(), Vec::<String>::new());
}

/// The open says what it did: a store that had temporaries reports it, and a clean one does not
/// report a sweep of nothing.
#[test]
fn the_open_reports_what_it_swept() {
    let f = Fixture::new("storage-sweep-finding");
    let repo = f.open().unwrap();
    let store = f.store();
    drop(repo);
    hand_placed(&store.join("cache"), "scan-folder-1.bin");

    let findings = Repository::open(&f.base, &f.spec, OpenOptions::default())
        .unwrap()
        .findings()
        .to_vec();
    assert!(
        findings
            .iter()
            .any(|finding| matches!(finding, Finding::StaleTempsRemoved { count: 1 })),
        "{findings:?}",
    );

    let next = f.open().unwrap();
    assert!(
        !next
            .findings()
            .iter()
            .any(|finding| matches!(finding, Finding::StaleTempsRemoved { .. })),
        "nothing to sweep, nothing to say: {:?}",
        next.findings(),
    );
}

/// A read-only open may not write, so it may not sweep either, and it must still open.
#[test]
fn a_read_only_open_sweeps_nothing() {
    let f = Fixture::new("storage-read-only");
    let repo = f.open().unwrap();
    let store = f.store();
    drop(repo);
    let at = hand_placed(&store.join("gc"), "journal.json");

    let repo = f.open_read_only().unwrap();
    assert!(at.exists(), "a reader left it alone");
    assert_eq!(
        repo.stray_temporaries(),
        ["gc/.journal.json.4242-0.yavin-tmp"]
    );
}
