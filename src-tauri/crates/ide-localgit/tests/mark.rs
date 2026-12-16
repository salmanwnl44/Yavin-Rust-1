//! LH-3.1: the GC mark phase refuses what it cannot read, and the metadata limit is enforced
//! on the way in.

mod common;

use common::*;
use ide_localgit::fault::{self, FaultPoint};
use ide_localgit::gc::{self, RetentionPolicy};
use ide_localgit::*;
use std::sync::Mutex;

fn now() -> u64 {
    ide_workspace::durable::now_millis() as u64
}

/// The folder tree of the commit at `id`: the object these tests damage, because it is
/// reachable from a ref and it has children, which is the whole difference between "missing"
/// and "unreadable".
fn folder_tree_of(repo: &Repository, id: ObjectId) -> ObjectId {
    let commit = repo.read_commit(&id).unwrap();
    let root = repo.read_root(&commit.root).unwrap();
    *root.folders.values().next().unwrap()
}

/// Flips a byte inside `needle` wherever it appears in a segment file, so the object holding it
/// fails its hash check on the next read. A real corruption, not a simulated one.
fn corrupt_bytes_containing(store: &std::path::Path, needle: &[u8]) -> bool {
    let objects = store.join("objects");
    for entry in std::fs::read_dir(&objects).unwrap().flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "ylseg") {
            continue;
        }
        let mut bytes = std::fs::read(&path).unwrap();
        let Some(at) = bytes
            .windows(needle.len())
            .position(|window| window == needle)
        else {
            continue;
        };
        bytes[at] ^= 0x20;
        std::fs::write(&path, &bytes).unwrap();
        return true;
    }
    false
}

/// The bug: `walk` swallowed every read failure with `let Ok(object) = … else { continue }`, so
/// a tree that could not be decoded looked like a leaf. Its children were then unreachable, and
/// the GC retired the segment holding them -- losing a whole subtree to one bad byte.
#[test]
fn a_tree_that_cannot_be_read_stops_the_plan_and_the_run() {
    let f = Fixture::new("lh31-unreadable-tree");
    let repo = f.open().unwrap();
    let project = f.project.clone();
    std::fs::create_dir_all(project.join("sub")).unwrap();
    write(
        &project.join("sub/deep.txt"),
        "the child nobody should lose",
    );
    let repo = Mutex::new(repo);
    let engine = engine_for(&repo, &project);
    let snap = persist(&engine, &repo);
    let mut repo = repo.into_inner().unwrap();
    let commit = history::commit_snapshot(
        &mut repo,
        &snap,
        &history::CommitRequest {
            message: "a commit with a subdirectory".into(),
            author: Author {
                name: "T".into(),
                id: "t".into(),
            },
            time_ms: 0,
            tz_offset_min: 0,
        },
    )
    .unwrap()
    .commit
    .id
    .0;
    advance(&mut repo, commit);
    let tree = folder_tree_of(&repo, commit);
    drop(repo);

    // "deep.txt" appears in the subdirectory's tree, so flipping a byte of the name breaks that
    // tree's hash while leaving every ref and every other object intact.
    assert!(
        corrupt_bytes_containing(&f.store(), b"deep.txt"),
        "the name was found in a segment",
    );

    let repo = f.open().unwrap();
    let plan = gc::plan(&repo, &RetentionPolicy::default(), now()).unwrap();
    assert!(
        plan.missing.is_empty(),
        "nothing is missing: {:?}",
        plan.missing
    );
    assert_eq!(plan.unreadable.len(), 1, "{:?}", plan.unreadable);
    match &plan.unreadable[0] {
        Finding::UnreadableObject { from, reason, .. } => {
            assert!(!from.is_empty(), "it says what reached it");
            assert!(!reason.is_empty(), "and why it could not be read: {reason}");
        }
        other => panic!("{other:?}"),
    }
    // The tree itself is still in the index -- being present is not being readable, which is
    // exactly why `missing` could not have caught this.
    assert!(repo.contains(&tree));

    drop(repo);
    let mut repo = f.open().unwrap();
    let error = gc::run(&mut repo, &plan, now()).unwrap_err();
    match &error {
        LgError::RecoveryRequired(detail) => {
            assert!(detail.contains("cannot be read"), "{detail}");
            assert!(
                detail.contains(&tree.to_hex()),
                "it names the object: {detail}"
            );
        }
        other => panic!("{other:?}"),
    }
    // And nothing moved: no quarantine folder, so no segment was retired on the strength of a
    // walk that could not finish.
    let quarantine = f.store().join("quarantine");
    let retired = std::fs::read_dir(&quarantine)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("gc-"))
        .count();
    assert_eq!(retired, 0, "nothing was retired");
}

/// A read that fails once and then succeeds is a segment held open for a moment, not damage.
#[test]
fn a_read_that_fails_once_is_tried_again_and_the_gc_completes() {
    let f = Fixture::new("lh31-transient");
    let mut repo = f.open().unwrap();
    let one = write_commit(&mut repo, "one", None);
    advance(&mut repo, one);
    let garbage = write_commit(&mut repo, "nobody wants me", None);

    fault::arm_error(FaultPoint::ObjectRead);
    let plan = gc::plan(&repo, &RetentionPolicy::default(), now()).unwrap();
    fault::disarm();
    assert!(plan.unreadable.is_empty(), "{:?}", plan.unreadable);
    assert!(plan.missing.is_empty(), "{:?}", plan.missing);

    gc::run(&mut repo, &plan, now()).unwrap();
    assert!(repo.read_commit(&one).is_ok(), "the live commit survived");
    assert!(!repo.contains(&garbage), "the orphan was collected");
}

/// A read that keeps failing is reported as unreadable -- not as missing, and not ignored.
#[test]
fn a_read_that_never_succeeds_is_unreadable_not_missing() {
    let f = Fixture::new("lh31-persistent");
    let mut repo = f.open().unwrap();
    let one = write_commit(&mut repo, "one", None);
    advance(&mut repo, one);

    // Three attempts is what the walk makes, so three armed failures exhaust them.
    for _ in 0..3 {
        fault::arm_error(FaultPoint::ObjectRead);
    }
    let plan = gc::plan(&repo, &RetentionPolicy::default(), now()).unwrap();
    fault::disarm();
    assert!(plan.missing.is_empty(), "{:?}", plan.missing);
    assert_eq!(plan.unreadable.len(), 1, "{:?}", plan.unreadable);

    let error = gc::run(&mut repo, &plan, now()).unwrap_err();
    assert!(
        matches!(&error, LgError::RecoveryRequired(detail) if detail.contains("cannot be read")),
        "{error:?}",
    );
}

/// The write-side limit: a directory whose tree would be over it is refused where the scan can
/// report it, instead of becoming an object that nothing can ever read.
#[test]
fn an_oversized_directory_is_reported_and_the_store_stays_readable() {
    let f = Fixture::new("lh31-oversized");
    let mut repo = f.open().unwrap();
    // A real tree of a quarter of a million entries is what this limit is for; the limit moves
    // instead, and everything below it -- the refusal, the error, the scan's handling -- is the
    // production path.
    repo.limit_metadata_for_test(200);
    let project = f.project.clone();
    std::fs::create_dir_all(project.join("wide")).unwrap();
    for n in 0..12 {
        write(&project.join(format!("wide/file-{n}.txt")), "x");
    }
    write(&project.join("small.txt"), "kept");

    let repo = Mutex::new(repo);
    let engine = engine_for(&repo, &project);
    let snap = persist(&engine, &repo);

    let too_large: Vec<&Problem> = snap
        .problems
        .iter()
        .filter(|problem| matches!(problem, Problem::TooLarge { .. }))
        .collect();
    assert_eq!(too_large.len(), 1, "{:?}", snap.problems);
    match too_large[0] {
        Problem::TooLarge { path, detail, .. } => {
            assert_eq!(path, "wide");
            assert!(detail.contains("entries"), "{detail}");
        }
        other => panic!("{other:?}"),
    }

    // The snapshot still happened, without the directory it could not hold.
    let mut repo = repo.into_inner().unwrap();
    let folder = folder_tree(&repo, snap.effective_root.0);
    let listed = tree_listing(&repo, folder);
    assert!(listed.contains_key("small.txt"), "{listed:?}");
    assert!(
        !listed.keys().any(|name| name.starts_with("wide")),
        "the oversized directory is left out: {listed:?}",
    );
    assert!(repo.verify(true).is_empty(), "{:?}", repo.findings());

    // And the refusal is the transaction's, not the scan's: `put_tree` says no on its own.
    let mut txn = repo.begin_write().unwrap();
    let blob = txn.put_blob(b"x").unwrap();
    let entries: Vec<object::TreeEntry> = (0..12)
        .map(|n| object::TreeEntry {
            name: object::EntryName::new(&format!("file-{n}.txt")).unwrap(),
            kind: object::EntryKind::File {
                executable: false,
                stored: object::Stored::Yes,
            },
            id: blob,
        })
        .collect();
    let error = txn
        .put_tree(&object::Tree::new(entries).unwrap())
        .unwrap_err();
    match &error {
        LgError::ObjectTooLarge {
            kind, bytes, limit, ..
        } => {
            assert_eq!(kind, "tree");
            assert!(bytes > limit, "{bytes} > {limit}");
        }
        other => panic!("{other:?}"),
    }
}

/// The post-check after retiring used to ask only `repo.contains(id)` -- that an entry names
/// the object, which a bad copy into the new segment satisfies perfectly. Decoding every kept
/// commit, root and tree is what actually proves the copy worked.
#[test]
fn a_kept_object_that_no_longer_decodes_puts_the_segments_back() {
    let f = Fixture::new("lh31-post-check");
    let mut repo = f.open().unwrap();
    let one = write_commit(&mut repo, "one", None);
    advance(&mut repo, one);
    // An orphan (a commit no ref points at), so there is something to collect and a segment
    // to retire.
    write_commit(&mut repo, "nobody wants me", None);
    let plan = gc::plan(&repo, &RetentionPolicy::default(), now()).unwrap();
    assert!(plan.unreadable.is_empty());
    assert!(plan.segments_to_rewrite > 0, "there is work to do");

    // The copy goes through `read_each`, which this point does not touch; the first read it
    // does touch is the post-check's, and three failures exhaust its attempts.
    for _ in 0..3 {
        fault::arm_error(FaultPoint::ObjectRead);
    }
    let error = gc::run(&mut repo, &plan, now()).unwrap_err();
    fault::disarm();
    assert!(
        matches!(&error, LgError::RecoveryRequired(detail) if detail.contains("would have lost")),
        "{error:?}",
    );

    // Put back, not left in quarantine: the store is whole and the commit still reads.
    drop(repo);
    let mut repo = f.open().unwrap();
    assert!(repo.read_commit(&one).is_ok());
    assert!(repo.verify(true).is_empty(), "{:?}", repo.findings());
    // And a second GC, with nothing armed, completes.
    let plan = gc::plan(&repo, &RetentionPolicy::default(), now()).unwrap();
    gc::run(&mut repo, &plan, now()).unwrap();
    assert!(repo.read_commit(&one).is_ok());
}

/// History that cannot be *read* is still corruption. An object the reflog reaches and no ref
/// does is allowed to be gone -- that is expired history -- but one whose bytes are there and
/// wrong is damage, and the second walk has to say so too.
#[test]
fn an_unreadable_object_the_reflog_reaches_is_reported_as_well() {
    let f = Fixture::new("lh31-reflog-only");
    let mut repo = f.open().unwrap();
    let project = f.project.clone();
    write(&project.join("first.txt"), "one");
    let one = write_commit(&mut repo, "one", None);
    advance(&mut repo, one);

    // A second commit with its own subdirectory, then the ref goes back: only the reflog
    // reaches it now.
    std::fs::create_dir_all(project.join("later")).unwrap();
    write(&project.join("later/second.txt"), "the reflog's child");
    let repo_cell = Mutex::new(repo);
    let engine = engine_for(&repo_cell, &project);
    let snap = persist(&engine, &repo_cell);
    let mut repo = repo_cell.into_inner().unwrap();
    let two = history::commit_snapshot(
        &mut repo,
        &snap,
        &history::CommitRequest {
            message: "two".into(),
            author: Author {
                name: "T".into(),
                id: "t".into(),
            },
            time_ms: 0,
            tz_offset_min: 0,
        },
    )
    .unwrap()
    .commit
    .id
    .0;
    advance(&mut repo, two);
    let tree = folder_tree_of(&repo, two);
    let revision = repo.refs().refs[&main_ref()];
    assert_eq!(revision, two);
    let at = repo.refs().revision;
    repo.update_refs(
        at,
        &[RefUpdate {
            name: main_ref(),
            expected: Some(two),
            new: Some(one),
        }],
        None,
        "test",
        "back to one",
    )
    .unwrap();
    drop(repo);

    assert!(
        corrupt_bytes_containing(&f.store(), b"second.txt"),
        "the name was found in a segment",
    );

    let repo = f.open().unwrap();
    // Nothing expires, so the reflog still protects `two` and everything under it.
    let plan = gc::plan(&repo, &RetentionPolicy::default(), now()).unwrap();
    assert!(plan.missing.is_empty(), "{:?}", plan.missing);
    assert_eq!(plan.unreadable.len(), 1, "{:?}", plan.unreadable);
    match &plan.unreadable[0] {
        Finding::UnreadableObject { id, from, .. } => {
            assert_ne!(
                id,
                &tree.to_hex(),
                "the subdirectory's tree, not the root's"
            );
            assert!(!from.is_empty(), "it says what reached it");
        }
        other => panic!("{other:?}"),
    }

    // And it is the *history* walk that found it: with a policy where the reflog keeps nothing,
    // the same object is ordinary garbage and the plan is clean.
    let forgetful = RetentionPolicy {
        reflog_max_age_days: Some(0),
        reflog_keep_recent: 0,
        ai_finished_max_age_days: None,
    };
    let plan = gc::plan(&repo, &forgetful, now()).unwrap();
    assert!(plan.unreadable.is_empty(), "{:?}", plan.unreadable);
    assert!(plan.missing.is_empty(), "{:?}", plan.missing);
}
