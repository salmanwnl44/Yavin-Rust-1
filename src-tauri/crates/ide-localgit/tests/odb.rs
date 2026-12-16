//! LH-4.1: what the store does with a segment it cannot read.
//!
//! Quarantining is irreversible from the store's point of view -- every ref into the segment
//! then dangles -- so it is the right answer to proven corruption and the wrong answer to
//! everything else. A file that is merely busy, or merely newer, is left exactly where it is
//! and the open refuses, because trying again (or updating Yavin) is the fix and only works if
//! nothing was taken away in the meantime.
//!
//! In `odb.rs` rather than `tests/storage.rs`, which #495 creates: separate files so the two
//! pull requests do not collide.

mod common;

use common::*;
use ide_localgit::*;
use std::fs;

/// A store with one commit on main, closed, and the path of the segment holding it.
fn with_one_commit(label: &str) -> (Fixture, std::path::PathBuf, ObjectId) {
    let f = Fixture::new(label);
    let mut repo = f.open().unwrap();
    let one = write_commit(&mut repo, "one", None);
    advance(&mut repo, one);
    drop(repo);
    let segment = f.store().join("objects").join("seg-00000001.ylseg");
    assert!(segment.exists());
    (f, segment, one)
}

/// A segment that could not be read *now* is left exactly where it is, and the open refuses
/// rather than carrying on without it.
#[test]
#[cfg(windows)]
fn a_segment_something_else_has_open_is_left_alone_and_the_open_refuses() {
    use std::os::windows::fs::OpenOptionsExt;
    let (f, segment, one) = with_one_commit("odb-busy-segment");

    // Opened with no sharing at all: every read of it fails with a sharing violation, which is
    // what a virus scanner or a backup reading the file looks like.
    let guard = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(&segment)
        .unwrap();

    let refused = f.open();
    assert!(refused.is_err(), "the open refuses rather than guessing");
    assert!(segment.exists(), "and the segment is still in objects/");
    assert!(
        listing(&f.store().join("quarantine")).is_empty(),
        "nothing was moved aside",
    );

    // Close whatever had it and the store opens with everything in it. The retry being the fix
    // is only true because nothing was taken away in the meantime.
    drop(guard);
    let repo = f.open().unwrap();
    assert_eq!(repo.refs().head_commit(), Some(one));
    assert!(
        !repo
            .findings()
            .iter()
            .any(|finding| matches!(finding, Finding::UnreadableSegment { .. })),
        "{:?}",
        repo.findings(),
    );
}

/// A segment from a newer Yavin is not damaged and there is nothing for the user to decide:
/// the open refuses, names the segment and the two formats, and leaves the file alone. A build
/// that cannot read a segment must not take it away from the build that can.
#[test]
fn a_segment_from_a_newer_yavin_is_named_and_never_moved() {
    let (f, segment, _) = with_one_commit("odb-newer-version");
    let mut bytes = fs::read(&segment).unwrap();
    // The format version is the four bytes after the magic.
    bytes[8..12].copy_from_slice(&99u32.to_le_bytes());
    fs::write(&segment, &bytes).unwrap();

    match f.open() {
        Err(LgError::StoreFromNewerVersion {
            segment: named,
            found,
            supported,
        }) => {
            assert_eq!(named, "seg-00000001.ylseg");
            assert_eq!((found, supported), (99, 1));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(fs::read(&segment).unwrap(), bytes, "untouched");
    assert!(listing(&f.store().join("quarantine")).is_empty());
}

/// And the case quarantining *is* for: the bytes are not a segment any more.
#[test]
fn a_segment_with_a_broken_trailer_is_quarantined_and_said_to_be_corrupt() {
    let (f, segment, _) = with_one_commit("odb-corrupt-segment");
    let bytes = fs::read(&segment).unwrap();
    fs::write(&segment, &bytes[..bytes.len() - 10]).unwrap();

    let repo = f.open().unwrap();
    let (cause, quarantined) = repo
        .findings()
        .iter()
        .find_map(|finding| match finding {
            Finding::UnreadableSegment {
                cause, quarantined, ..
            } => Some((*cause, quarantined.clone())),
            _ => None,
        })
        .expect("a finding");
    assert_eq!(cause, SegmentFault::Corrupt, "said to be corruption");
    assert!(quarantined.is_some(), "and moved aside");
    assert!(!segment.exists(), "out of objects/");
}

/// A reload that quarantines something used to throw the finding away, so a GC step could take
/// a segment and the command that ran it would report success with nothing said.
#[test]
fn a_reload_keeps_what_it_found() {
    let (f, segment, _) = with_one_commit("odb-reload-findings");
    let mut repo = f.open().unwrap();
    assert!(repo.findings().is_empty());

    // Broken under the open store, then re-indexed: the shape of a GC step, which moves
    // segments about and re-indexes afterwards.
    let bytes = fs::read(&segment).unwrap();
    fs::write(&segment, &bytes[..bytes.len() - 10]).unwrap();
    repo.reload_objects_for_test().unwrap();

    assert!(
        repo.findings().iter().any(|finding| matches!(
            finding,
            Finding::UnreadableSegment {
                cause: SegmentFault::Corrupt,
                quarantined: Some(_),
                ..
            }
        )),
        "{:?}",
        repo.findings(),
    );
}
