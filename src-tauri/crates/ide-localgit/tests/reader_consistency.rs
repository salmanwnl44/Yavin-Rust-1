// LH-4.3: a reader sees refs and objects consistently, and catches up.
//
// The store is single-writer by design and readers take no lock, so a reader is always allowed to
// be a moment behind. What it is not allowed to be is *inconsistent* -- holding a ref that points
// into a segment it has not indexed -- and that is entirely a question of which of the two it
// reads first.

mod common;

use common::*;
use ide_localgit::fault::read_hook;
use ide_localgit::gc::{self, RetentionPolicy};
use ide_localgit::repository::reloads;
use ide_localgit::*;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

fn now() -> u64 {
    ide_workspace::durable::now_millis() as u64
}

/// A commit, and beside it in the same segment a blob nothing refers to.
fn commit_with_a_dead_neighbour(repo: &mut Repository, parent: Option<ObjectId>) -> ObjectId {
    let folder = FolderId::new(&repo.meta().folders[0].folder_id).unwrap();
    let workspace = repo.meta().workspace.clone();
    let mut txn = repo.begin_write().unwrap();
    txn.put_blob(b"nobody refers to this").unwrap();
    let blob = txn.put_blob(b"two").unwrap();
    let tree = txn
        .put_tree(
            &Tree::new(vec![TreeEntry {
                name: EntryName::new("file.txt").unwrap(),
                kind: EntryKind::File {
                    executable: false,
                    stored: Stored::Yes,
                },
                id: blob,
            }])
            .unwrap(),
        )
        .unwrap();
    let root = txn
        .put_root(&Root {
            folders: [(folder, tree)].into_iter().collect(),
        })
        .unwrap();
    let commit = txn
        .put_commit(&Commit {
            root,
            disk_root: None,
            parents: parent.into_iter().collect(),
            workspace,
            author: Author {
                name: "Test".into(),
                id: "test@yavin".into(),
            },
            time_ms: 1_790_000_000_000,
            tz_offset_min: 0,
            source: Source::Checkpoint,
            meta: BTreeMap::new(),
            meta_objects: BTreeMap::new(),
            message: "commit two".into(),
        })
        .unwrap();
    txn.commit().unwrap();
    commit
}

/// The interleaving the order exists for, with the writer actually moving in between.
///
/// `reload` reads refs.json and then indexes the segments, back to back, so running the two halves
/// sequentially from a test cannot catch the wrong order -- both reads see the same final state
/// either way. (The first version of this test did exactly that and passed with the order
/// reversed, which is how I know.) The read hook on refs.json is the injection point: it fires the
/// instant refs.json has been read and before the segments are indexed, which is precisely the
/// window a writer has to move through.
///
/// With refs read first, the reader holds refs from *before* the writer's commit and an object
/// index from after it: every ref resolves. With objects read first it would hold the reverse.
#[test]
fn a_writer_moving_mid_reload_does_not_leave_the_reader_inconsistent() {
    let f = Fixture::new("reader-interleaved");
    let mut writer = f.open().unwrap();
    let first = write_commit(&mut writer, "one", None);
    advance(&mut writer, first);
    let mut reader = f.open_read_only().unwrap();
    assert!(reader.read_commit(&first).is_ok());

    // The writer has to be reachable from inside the hook, which runs on the reader's thread.
    let writer = Arc::new(Mutex::new(writer));
    let moved = writer.clone();
    let times = Arc::new(AtomicUsize::new(0));
    let counter = times.clone();
    let refs_path = f.store().join("refs.json");
    read_hook::set(&refs_path, move |_, _| {
        // Once: the hook fires on every refs.json read, including the writer's own below.
        if counter.fetch_add(1, Ordering::SeqCst) != 0 {
            return;
        }
        let mut writer = moved.lock().unwrap();
        let second = write_commit(&mut writer, "two", Some(first));
        advance(&mut writer, second);
    });

    reader.reload().unwrap();
    read_hook::clear(&refs_path);
    assert!(
        times.load(Ordering::SeqCst) > 0,
        "the hook has to have fired, or this test proves nothing"
    );

    // Whatever the reader ended up holding must be self-consistent.
    let refs = reader.refs().clone();
    for (name, id) in &refs.refs {
        assert!(
            reader.read_commit(id).is_ok(),
            "ref {} -> {id} does not resolve: the refs were read from a newer store than the \
             objects were",
            name.as_str()
        );
    }
    if let Head::Detached(id) = &refs.head {
        assert!(reader.read_commit(id).is_ok(), "detached HEAD -> {id}");
    }
}

/// The open has the same two reads in the same order, and the panel's first load goes through it,
/// so it gets the same treatment and the same test.
#[test]
fn a_writer_moving_mid_open_does_not_leave_the_reader_inconsistent() {
    let f = Fixture::new("reader-interleaved-open");
    let mut writer = f.open().unwrap();
    let first = write_commit(&mut writer, "one", None);
    advance(&mut writer, first);

    let writer = Arc::new(Mutex::new(writer));
    let moved = writer.clone();
    let times = Arc::new(AtomicUsize::new(0));
    let counter = times.clone();
    let refs_path = f.store().join("refs.json");
    read_hook::set(&refs_path, move |_, _| {
        if counter.fetch_add(1, Ordering::SeqCst) != 0 {
            return;
        }
        let mut writer = moved.lock().unwrap();
        let second = write_commit(&mut writer, "two", Some(first));
        advance(&mut writer, second);
    });

    let reader = f.open_read_only().unwrap();
    read_hook::clear(&refs_path);
    assert!(
        times.load(Ordering::SeqCst) > 0,
        "the hook has to have fired"
    );

    let refs = reader.refs().clone();
    for (name, id) in &refs.refs {
        assert!(
            reader.read_commit(id).is_ok(),
            "ref {} -> {id} does not resolve after an interleaved open",
            name.as_str()
        );
    }
}

/// The same claim without the injection, which is worth keeping because it is the ordinary case:
/// a writer that got ahead and a reader that caught up afterwards.
///
/// Reading objects first and refs second catches both halves of that -- an object index from
/// before the segment appeared and a ref that points inside it -- and every read of that ref then
/// fails with `MissingObject` while nothing at all is wrong with the store. Reading refs first can
/// only be wrong in the harmless direction.
///
/// `reload` is what both the open and every read command go through, so driving it directly is
/// driving the real thing.
#[test]
fn a_reader_never_sees_a_ref_newer_than_its_objects() {
    let f = Fixture::new("reader-order");
    let mut writer = f.open().unwrap();
    let first = write_commit(&mut writer, "one", None);
    advance(&mut writer, first);

    let mut reader = f.open_read_only().unwrap();
    assert!(
        reader.read_commit(&first).is_ok(),
        "the reader starts out current"
    );

    // The writer gets ahead: a new commit in a new segment, and the ref moved into it.
    let second = write_commit(&mut writer, "two", Some(first));
    advance(&mut writer, second);

    // The reader catches up. Whatever it ends up holding has to be self-consistent: every ref it
    // can see resolves to an object it has indexed.
    reader.reload().unwrap();
    let refs = reader.refs().clone();
    for (name, id) in &refs.refs {
        assert!(
            reader.read_commit(id).is_ok(),
            "ref {} points at {id}, which this reader has not indexed -- the ref was read from \
             a newer store than the objects were",
            name.as_str()
        );
    }
    // HEAD too, whichever shape it has: a detached id directly, or whatever the branch it names
    // resolves to through the refs above.
    if let Head::Detached(id) = &refs.head {
        assert!(
            reader.read_commit(id).is_ok(),
            "detached HEAD points at an object this reader has not indexed"
        );
    }
}

/// Repeatedly, with the writer moving between every reload, because the window the order protects
/// is small and a single pass can miss it by luck.
#[test]
fn the_reader_stays_consistent_across_many_catch_ups() {
    let f = Fixture::new("reader-order-repeated");
    let mut writer = f.open().unwrap();
    let mut head = write_commit(&mut writer, "0", None);
    advance(&mut writer, head);
    let mut reader = f.open_read_only().unwrap();

    for n in 1..12 {
        head = write_commit(&mut writer, &n.to_string(), Some(head));
        advance(&mut writer, head);
        reader.reload().unwrap();
        let refs = reader.refs().clone();
        for (name, id) in &refs.refs {
            assert!(
                reader.read_commit(id).is_ok(),
                "round {n}: ref {} -> {id} does not resolve",
                name.as_str()
            );
        }
    }
}

/// A read-only handle still works after the writer's GC has rewritten the store underneath it.
///
/// This is the case the cheap staleness check can miss: GC publishes a new segment and retires the
/// ones it replaced without necessarily moving a ref, so the refs revision does not change. The
/// reload-and-retry behind the check is what covers it, and that is why the check is allowed to be
/// a heuristic.
#[test]
fn a_read_after_the_writer_ran_gc_still_resolves() {
    let f = Fixture::new("reader-after-gc");
    let mut writer = f.open().unwrap();
    let one = write_commit(&mut writer, "one", None);
    advance(&mut writer, one);
    // Commit two, and in the *same* transaction a blob nothing will refer to, so the two share a
    // segment. That is what makes the collection rewrite the segment the reader is reading from:
    // a segment whose objects are all live is skipped, and one that holds only dead objects is
    // retired without the reader ever having pointed into it. Only a mixed segment puts the
    // reader's own path on the retirement list -- and the first two versions of this test did not
    // produce one, so the retry it is meant to exercise was never reached.
    let two = commit_with_a_dead_neighbour(&mut writer, Some(one));
    advance(&mut writer, two);

    let mut reader = f.open_read_only().unwrap();
    assert!(reader.read_commit(&two).is_ok(), "current before the GC");

    // The writer collects, which rewrites segments and retires the originals.
    let policy = RetentionPolicy {
        reflog_max_age_days: Some(0),
        reflog_keep_recent: 0,
        ai_finished_max_age_days: None,
    };
    let plan = gc::plan(&writer, &policy, now()).unwrap();
    assert!(
        plan.segments_to_rewrite > 0,
        "the collection has to rewrite a segment, or the reader's paths never go stale and this \
         test exercises nothing"
    );
    gc::run(&mut writer, &plan, now()).unwrap();
    gc::purge(&mut writer).unwrap();

    // The reader is now holding paths to segments that are gone. `with_fresh` is what the read
    // commands use, and it has to recover from exactly this.
    let commit = reader
        .with_fresh(|repo| repo.read_commit(&two))
        .expect("a read after the writer collected finds the commit again");
    assert_eq!(commit.message, "commit two");

    // And the reachable history is still walkable, not just the one commit asked for.
    let first = reader
        .with_fresh(|repo| repo.read_commit(&one))
        .expect("its parent too");
    assert_eq!(first.message, "commit one");
}

/// The cheap check is cheap: a read against a store nothing has touched does not re-index it.
///
/// Without this, `refresh` would be `reload` with extra steps -- and reloading reads every
/// segment's index, so a panel polling a quiet store would re-index it several times a second.
#[test]
fn a_read_of_an_unchanged_store_does_not_reload() {
    let f = Fixture::new("reader-no-needless-reload");
    let mut writer = f.open().unwrap();
    let commit = write_commit(&mut writer, "one", None);
    advance(&mut writer, commit);
    drop(writer);

    let mut reader = f.open_read_only().unwrap();
    // The open itself read the store, so the first refresh after it has nothing to do either.
    let before = reloads();
    for _ in 0..10 {
        assert!(
            !reader.refresh().unwrap(),
            "nothing changed, so nothing is re-read"
        );
        reader.with_fresh(|repo| repo.read_commit(&commit)).unwrap();
    }
    assert_eq!(
        reloads(),
        before,
        "ten reads of a quiet store cost no reloads at all"
    );
}

/// And it is not cheap by being broken: once the store does change, the very next read catches up.
#[test]
fn a_read_after_a_change_reloads_once_and_then_stops() {
    let f = Fixture::new("reader-reloads-when-it-must");
    let mut writer = f.open().unwrap();
    let one = write_commit(&mut writer, "one", None);
    advance(&mut writer, one);

    let mut reader = f.open_read_only().unwrap();
    assert!(!reader.refresh().unwrap(), "current to begin with");

    let two = write_commit(&mut writer, "two", Some(one));
    advance(&mut writer, two);

    let before = reloads();
    assert!(
        reader.refresh().unwrap(),
        "the store moved, so the reader re-reads it"
    );
    assert_eq!(reloads() - before, 1, "once");
    assert!(
        reader.read_commit(&two).is_ok(),
        "and the new commit is there"
    );

    // Nothing has changed since, so the next several reads are free again.
    let before = reloads();
    for _ in 0..5 {
        assert!(!reader.refresh().unwrap());
    }
    assert_eq!(reloads(), before, "and then it stops");
}

/// A writer never reloads, however often it is asked. It holds the lock, so nothing changes
/// underneath it -- and re-reading could pick up a half-published state it is itself writing.
#[test]
fn a_writer_does_not_refresh() {
    let f = Fixture::new("writer-never-refreshes");
    let mut writer = f.open().unwrap();
    let commit = write_commit(&mut writer, "one", None);
    advance(&mut writer, commit);

    let before = reloads();
    for _ in 0..5 {
        assert!(
            !writer.refresh().unwrap(),
            "a writer is never behind, so it never catches up"
        );
    }
    assert_eq!(reloads(), before, "and never pays for it");

    // Nor does it retry. A missing object is exactly the shape a stale *reader* would retry, and
    // for a writer it is the opposite: it holds the lock, so nothing has changed underneath it and
    // the object really is not there. Looking again cannot help, and reporting the real failure
    // rather than re-indexing the store first is what a diagnosis needs.
    let absent = ObjectId::from_bytes(&[7u8; 32]).unwrap();
    let before = reloads();
    assert!(
        writer.with_fresh(|repo| repo.read_commit(&absent)).is_err(),
        "a writer's missing object is a missing object"
    );
    assert_eq!(
        reloads(),
        before,
        "and is reported rather than re-indexed around"
    );
}

/// The reader's half of the same thing: a missing object *is* worth looking again for, because a
/// writer may have published it since. It costs one reload and then reports the failure.
#[test]
fn a_reader_looks_again_for_a_missing_object_and_then_gives_up() {
    let f = Fixture::new("reader-retries-once");
    let mut writer = f.open().unwrap();
    let commit = write_commit(&mut writer, "one", None);
    advance(&mut writer, commit);
    drop(writer);

    let mut reader = f.open_read_only().unwrap();
    let absent = ObjectId::from_bytes(&[9u8; 32]).unwrap();
    let before = reloads();
    assert!(
        reader.with_fresh(|repo| repo.read_commit(&absent)).is_err(),
        "an object that is genuinely absent is still an error"
    );
    assert_eq!(
        reloads() - before,
        1,
        "after exactly one look again -- not none, and not a loop"
    );
}

/// The retry does not paper over real corruption: an error a reload cannot explain is reported
/// as it is, and is not retried.
#[test]
fn a_failure_a_reload_cannot_explain_is_not_retried() {
    let f = Fixture::new("reader-no-pointless-retry");
    let mut writer = f.open().unwrap();
    let commit = write_commit(&mut writer, "one", None);
    advance(&mut writer, commit);
    drop(writer);

    let mut reader = f.open_read_only().unwrap();
    // Asking for a blob by a commit's id is a kind mismatch -- a stable fact about the store, not
    // a thing that changes when it is read again.
    let before = reloads();
    assert!(
        reader
            .with_fresh(|repo| repo.read_blob(&commit, 1024))
            .is_err(),
        "a kind mismatch is still an error"
    );
    assert_eq!(
        reloads(),
        before,
        "and is not worth re-indexing the store over"
    );
}
