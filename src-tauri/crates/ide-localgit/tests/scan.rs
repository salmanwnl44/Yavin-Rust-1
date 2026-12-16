//! LH-6.3: what the scan deliberately did not take, recorded beside the trees.
//!
//! An entry that is **absent** from a snapshot was deleted, and a restore may put it back. One
//! that is **untouchable** was never taken -- excluded, unreadable, or something a tree cannot
//! hold -- and a plan that removes "everything the snapshot does not have" would delete it.
//! These tests are about that distinction, so they all assert on `snapshot.untouchable` and
//! not only on the trees.

mod common;

use common::*;
use ide_localgit::scan::{Untouchable, UntouchableRule, UNTOUCHABLE_NAMES};
use ide_localgit::*;
use std::sync::Mutex;

fn setup(label: &str) -> (Fixture, Mutex<Repository>, SnapshotEngine) {
    let f = Fixture::new(label);
    let repo = Mutex::new(f.open().unwrap());
    let engine = engine_for(&repo, &f.project);
    (f, repo, engine)
}

/// What one directory of the snapshot holds that the scan did not take, by name.
fn held(snap: &Snapshot, dir: &str) -> Vec<(String, Untouchable)> {
    snap.untouchable
        .iter()
        .find(|((_, at), _)| at == dir)
        .map(|(_, held)| held.names.clone())
        .unwrap_or_default()
}

/// Every directory the snapshot has something to say about, so a test can assert that a
/// directory is *not* in the map at all.
fn directories(snap: &Snapshot) -> Vec<&str> {
    snap.untouchable.keys().map(|(_, at)| at.as_str()).collect()
}

/// The case a restore has to get right: `node_modules` is on disk and not in the snapshot, and
/// must survive a restore that puts the tracked file back.
#[test]
fn an_excluded_directory_is_recorded_with_the_rule_that_left_it_out() {
    let (f, repo, engine) = setup("untouchable-excluded");
    write(&f.project.join("src.ts"), "kept");
    write(&f.project.join("package.json"), "{}");
    std::fs::create_dir_all(f.project.join("node_modules/left")).unwrap();
    write(&f.project.join("node_modules/left/index.js"), "left out");

    let snap = persist(&engine, &repo);
    let recorded: Vec<String> = disk_listing(&repo, &snap).into_keys().collect();
    assert_eq!(recorded, ["package.json", "src.ts"], "not in the tree");
    assert_eq!(
        held(&snap, ""),
        [(
            "node_modules".to_string(),
            Untouchable::Excluded(UntouchableRule::Builtin)
        )],
        "but recorded, with which layer decided",
    );
    // Nothing is said about a directory that gave up nothing: an empty entry would make every
    // directory of a big workspace a map entry for no reason.
    assert_eq!(directories(&snap), [""]);
}

/// Which layer decided is the part the UI shows, so each layer has to be distinguishable.
#[test]
fn the_rule_recorded_is_the_layer_that_decided() {
    let (f, repo, engine) = setup("untouchable-layers");
    write(&f.project.join(".gitignore"), "built/\n");
    write(&f.project.join(".yavinignore"), "mine/\n");
    write(&f.project.join("src.ts"), "kept");
    write(&f.project.join(".env"), "SECRET=1");
    for dir in ["built", "mine"] {
        std::fs::create_dir_all(f.project.join(dir)).unwrap();
        write(&f.project.join(dir).join("a.txt"), "left out");
    }

    let snap = persist(&engine, &repo);
    let names = held(&snap, "");
    assert_eq!(
        names,
        [
            (
                ".env".to_string(),
                Untouchable::Excluded(UntouchableRule::Secret)
            ),
            (
                "built".to_string(),
                Untouchable::Excluded(UntouchableRule::GitIgnore)
            ),
            (
                "mine".to_string(),
                Untouchable::Excluded(UntouchableRule::YavinIgnore)
            ),
        ],
        "one entry per layer, in the order the scan met them",
    );
}

/// `.git` is left out and is deliberately *not* recorded: naming it would only invite a caller
/// to do something about a directory that is none of a restore's business.
#[test]
fn git_itself_is_left_out_without_being_recorded() {
    let (f, repo, engine) = setup("untouchable-git");
    write(&f.project.join("src.ts"), "kept");
    std::fs::create_dir_all(f.project.join(".git")).unwrap();
    write(&f.project.join(".git/HEAD"), "ref: refs/heads/main\n");

    let snap = persist(&engine, &repo);
    assert!(
        snap.untouchable.is_empty(),
        "nothing recorded: {:?}",
        snap.untouchable
    );
}

/// A file open in another program, with nothing in the snapshot to carry forward. It is on
/// disk, so it is untouchable rather than absent -- the case that loses someone's work if a
/// restore treats it as deleted.
#[test]
#[cfg(windows)]
fn an_unreadable_file_with_nothing_to_carry_is_recorded_and_reported() {
    use std::os::windows::fs::OpenOptionsExt;
    let (f, repo, engine) = setup("untouchable-unreadable");
    write(&f.project.join("src.ts"), "kept");
    let locked = f.project.join("locked.bin");
    write(&locked, "held open");
    // Opened with no sharing at all: a reader gets a sharing violation, which is what a file
    // another program is writing looks like.
    let _guard = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&locked)
        .unwrap();

    let snap = persist(&engine, &repo);
    assert_eq!(
        held(&snap, ""),
        [("locked.bin".to_string(), Untouchable::Unreadable)],
    );
    // And still a Problem: the map is for the planner, a Problem is for the person.
    assert!(
        snap.problems.iter().any(|problem| matches!(
            problem,
            Problem::Unreadable { path, carried_forward: false, .. } if path == "locked.bin"
        )),
        "{:?}",
        snap.problems,
    );
}

/// The other half of the rule: a file that *was* carried forward is in the snapshot, so it is
/// not untouchable. Recording it would tell a planner to leave alone something it is perfectly
/// able to restore.
#[test]
#[cfg(windows)]
fn an_unreadable_file_that_is_carried_forward_is_not_untouchable() {
    use std::os::windows::fs::OpenOptionsExt;
    let (f, repo, engine) = setup("untouchable-carried");
    let locked = f.project.join("locked.bin");
    write(&locked, "readable for now");
    // One snapshot while it can be read, so there is a previous entry to carry.
    let first = persist(&engine, &repo);
    assert!(disk_listing(&repo, &first).contains_key("locked.bin"));

    let _guard = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&locked)
        .unwrap();
    let snap = persist(&engine, &repo);

    assert!(
        disk_listing(&repo, &snap).contains_key("locked.bin"),
        "kept, from the previous snapshot",
    );
    assert!(
        snap.untouchable.is_empty(),
        "and so not untouchable: {:?}",
        snap.untouchable,
    );
    assert!(snap.problems.iter().any(|problem| matches!(
        problem,
        Problem::Unreadable {
            carried_forward: true,
            ..
        }
    )));
}

/// A name a tree cannot hold -- here one over the 255-byte limit, which NTFS allows because it
/// counts UTF-16 units and a tree counts bytes. The entry exists on disk and no tree can name
/// it, which is the definition of untouchable.
#[test]
fn a_name_a_tree_cannot_hold_is_recorded_as_unsupported() {
    let (f, repo, engine) = setup("untouchable-long-name");
    write(&f.project.join("src.ts"), "kept");
    // 90 characters, 90 UTF-16 units (so the filesystem takes it), 270 UTF-8 bytes.
    let long = "\u{65e5}".repeat(90);
    write(&f.project.join(&long), "left out");

    let snap = persist(&engine, &repo);
    let recorded: Vec<String> = disk_listing(&repo, &snap).into_keys().collect();
    assert_eq!(recorded, ["src.ts"]);
    assert_eq!(held(&snap, ""), [(long, Untouchable::Unsupported)]);
}

/// A socket or FIFO is in no tree and cannot be recreated from one, so a restore has to be told
/// it is there rather than discovering it by deleting it.
#[test]
#[cfg(unix)]
fn a_fifo_is_recorded_as_unsupported() {
    let (f, repo, engine) = setup("untouchable-fifo");
    write(&f.project.join("src.ts"), "kept");
    // Through `mkfifo(1)` rather than `libc`, which this crate does not depend on and would
    // not be worth depending on for one test.
    let made = std::process::Command::new("mkfifo")
        .arg(f.project.join("pipe"))
        .status()
        .expect("mkfifo");
    assert!(made.success());

    let snap = persist(&engine, &repo);
    assert_eq!(
        held(&snap, ""),
        [("pipe".to_string(), Untouchable::Unsupported)],
    );
}

/// Off Windows a link to a directory is a link to a directory, where the scan used to call
/// every link a file.
#[test]
#[cfg(unix)]
fn a_unix_symlink_to_a_directory_is_recorded_as_a_directory_link() {
    let (f, repo, engine) = setup("untouchable-symlink");
    std::fs::create_dir_all(f.project.join("real")).unwrap();
    write(&f.project.join("real/a.txt"), "kept");
    std::os::unix::fs::symlink("real", f.project.join("to-dir")).unwrap();
    std::os::unix::fs::symlink("real/a.txt", f.project.join("to-file")).unwrap();
    std::os::unix::fs::symlink("nowhere", f.project.join("broken")).unwrap();

    let snap = persist(&engine, &repo);
    let listing = disk_listing(&repo, &snap);
    assert_eq!(listing["to-dir"], "link:Directory real");
    assert_eq!(listing["to-file"], "link:File real/a.txt");
    // A link to nothing cannot be classified, and `File` is the harmless answer.
    assert_eq!(listing["broken"], "link:File nowhere");
}

/// The list is for a window to show, so it is bounded; the count is not, so "and 12 more" is
/// still true.
#[test]
fn the_names_are_capped_and_the_count_is_not() {
    let (f, repo, engine) = setup("untouchable-many");
    write(&f.project.join("src.ts"), "kept");
    write(&f.project.join(".yavinignore"), "out-*\n");
    for n in 0..UNTOUCHABLE_NAMES + 3 {
        write(&f.project.join(format!("out-{n}.txt")), "left out");
    }

    let snap = persist(&engine, &repo);
    let (_, one) = snap.untouchable.iter().next().unwrap();
    assert_eq!(one.count, UNTOUCHABLE_NAMES + 3);
    assert_eq!(one.names.len(), UNTOUCHABLE_NAMES);
    assert_eq!(one.more(), 3);
}

/// Recorded under the directory that holds it, not under the folder's root: the planner looks
/// up the directory it is about to touch.
#[test]
fn an_entry_is_recorded_under_its_own_directory() {
    let (f, repo, engine) = setup("untouchable-nested");
    std::fs::create_dir_all(f.project.join("app/deep")).unwrap();
    write(&f.project.join("app/deep/kept.ts"), "kept");
    write(&f.project.join("app/deep/.yavinignore"), "noise/\n");
    std::fs::create_dir_all(f.project.join("app/deep/noise")).unwrap();
    write(&f.project.join("app/deep/noise/a.txt"), "left out");

    let snap = persist(&engine, &repo);
    assert_eq!(directories(&snap), ["app/deep"]);
    assert_eq!(
        held(&snap, "app/deep"),
        [(
            "noise".to_string(),
            Untouchable::Excluded(UntouchableRule::YavinIgnore)
        )],
    );
}

// LH-4.4: a file big enough to be worth streaming is stored by streaming, and the two paths
// agree about what they stored.
//
// Above `STREAM_BLOB_BYTES` (1 MiB) the scan opens the file and copies it into the segment
// 64 KiB at a time, hashing as it goes, instead of reading it whole into a buffer the rayon
// thread owns. With `max_blob` at 20 MiB, the read-whole path's peak was a multiple of 20 MiB
// across threads for files that are rare in a source tree in the first place.
//
// The thing that must not drift is the id. If the two paths ever disagreed about the hash of the
// same bytes, every checkpoint taken after a file crossed the threshold would look like a change
// nobody made, and the history would fill with duplicates of untouched files.

/// Content that is not a repeating byte, so a hash taken over the wrong length cannot agree by
/// accident, and `n` is its exact size.
fn varied(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8).collect()
}

#[test]
fn a_file_above_the_streaming_threshold_is_stored_under_the_id_of_its_own_bytes() {
    let (f, repo, engine) = setup("stream-large-blob");
    // Either side of 1 MiB, so one file takes each path in the same scan.
    let big = varied(1024 * 1024 + 4096);
    let small = varied(4096);
    write(&f.project.join("big.bin"), &big);
    write(&f.project.join("small.bin"), &small);

    let snap = persist(&engine, &repo);
    let listing = disk_listing(&repo, &snap);
    assert!(
        listing.contains_key("big.bin"),
        "the large file is in the tree"
    );
    assert!(listing.contains_key("small.bin"));
    // Which path each file took. Without this the test passes whether or not the streaming path
    // exists, because the read-whole path stores a 1 MiB file perfectly well -- measured by
    // disabling the streaming branch and watching every assertion below still pass.
    assert_eq!(
        snap.stats.blobs_streamed, 1,
        "exactly the file over the threshold was streamed, and the one under it was not"
    );
    assert_eq!(snap.stats.files_hashed, 2, "both files were hashed");

    let guard = repo.lock().unwrap();
    let tree = guard
        .read_tree(&folder_tree(&guard, snap.disk_root.0))
        .unwrap();
    for (name, bytes) in [("big.bin", &big), ("small.bin", &small)] {
        let entry = tree
            .entries()
            .iter()
            .find(|e| e.name.as_str() == name)
            .unwrap_or_else(|| panic!("{name} is in the tree"));
        assert_eq!(
            entry.id,
            hash_object(ObjectKind::Blob, bytes),
            "{name} is recorded under the id of its own bytes, whichever path stored it"
        );
        // And the object is really there. For the streamed one this is what says
        // `put_blob_stream` wrote the bytes rather than only hashing them -- before this change
        // it had no caller at all, so a file of this size was hashed into a tree with nothing
        // behind the id.
        let stored = guard
            .read_blob(&entry.id, u64::MAX)
            .unwrap_or_else(|why| panic!("{name} was hashed but not stored: {why}"));
        assert_eq!(
            stored.len(),
            bytes.len(),
            "{name} is stored at its full length"
        );
        assert_eq!(&stored[..], &bytes[..], "{name} reads back byte for byte");
    }
}

#[test]
fn a_file_above_max_blob_is_still_recorded_without_being_stored() {
    // The threshold this change adds is not the cap that already existed. `max_blob` is the point
    // at which a file is deliberately *not* stored (`Stored::No`), and the streaming path must sit
    // below it rather than quietly start storing files the store had decided to leave out.
    let f = Fixture::new("stream-above-max-blob");
    let repo = Mutex::new(f.open().unwrap());
    // A cap below the streaming threshold, so "would be streamed" and "is too big to store" can
    // be told apart: this file is over both.
    let engine = engine_with(&repo.lock().unwrap(), &f.project, 64 * 1024);
    let huge = varied(1024 * 1024 + 4096);
    write(&f.project.join("huge.bin"), &huge);

    let snap = persist(&engine, &repo);
    assert_eq!(
        snap.stats.blobs_streamed, 0,
        "a file the cap excludes is not streamed either: it is not stored at all"
    );
    let guard = repo.lock().unwrap();
    let tree = guard
        .read_tree(&folder_tree(&guard, snap.disk_root.0))
        .unwrap();
    let entry = tree
        .entries()
        .iter()
        .find(|e| e.name.as_str() == "huge.bin")
        .expect("it is in the tree");
    assert!(
        matches!(
            entry.kind,
            EntryKind::File {
                stored: Stored::No { size },
                ..
            } if size == huge.len() as u64
        ),
        "over max_blob it is recorded with its size and not stored: {:?}",
        entry.kind
    );
    assert!(
        guard.read_blob(&entry.id, u64::MAX).is_err(),
        "and the bytes really are absent, rather than streamed in behind the cap's back"
    );
}
