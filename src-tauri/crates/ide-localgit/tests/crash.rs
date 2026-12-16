//! A crash at every durable boundary of "store a commit, then move a ref to it": after each,
//! the store reopens valid, with the ref at exactly its old or its new value, nothing
//! half-published, nothing silently reset, and an interrupted ref update reported and never
//! completed.

mod common;

use common::*;
use ide_localgit::fault::{self, FaultPoint};
use ide_localgit::reflog::{self, ReflogRecord};
use ide_localgit::*;
use std::panic::{catch_unwind, AssertUnwindSafe};

/// Runs `step` with a crash armed at `point`; returns whether the crash happened.
fn crash_at(point: FaultPoint, step: impl FnOnce()) -> bool {
    fault::arm(point);
    let crashed = catch_unwind(AssertUnwindSafe(step)).is_err();
    fault::disarm();
    crashed
}

/// Sets up a store with one commit on main, then crashes while adding a second on top.
/// Returns the fixture, the first commit and the second commit's id (computed ahead, so the
/// test knows it even when the crash came before it was stored).
fn crashed_commit(point: FaultPoint) -> (Fixture, ObjectId) {
    let f = Fixture::new(&format!("crash-{point:?}"));
    let mut repo = f.open().unwrap();
    let first = write_commit(&mut repo, "first", None);
    advance(&mut repo, first);
    let crashed = crash_at(point, || {
        let second = write_commit(&mut repo, "second", Some(first));
        advance(&mut repo, second);
    });
    assert!(crashed, "{point:?} was never reached");
    // The process is gone: its handle and lock with it.
    drop(repo);
    (f, first)
}

/// Tries to move main to a new commit, without unwrapping: LH-2.1's tests are about the error.
fn try_advance(repo: &mut Repository, new: ObjectId) -> Result<u64> {
    let revision = repo.refs().revision;
    let current = repo.refs().refs.get(&main_ref()).copied();
    repo.update_refs(
        revision,
        &[RefUpdate {
            name: main_ref(),
            expected: current,
            new: Some(new),
        }],
        None,
        "test",
        "advance main",
    )
}

fn reflog_len(f: &Fixture) -> u64 {
    std::fs::metadata(f.store().join("logs").join("refs.log"))
        .map(|meta| meta.len())
        .unwrap_or(0)
}

/// LH-2.1: an append that fails is undone, not left half-done.
///
/// A failed write is not a dead process. A process that dies leaves a fragment the recovery
/// tooling can see and cut; a write that *returns* has a handle in its hand and must leave the
/// file exactly as it found it -- otherwise the next append puts a complete line after a
/// fragment, and the two together parse as a record of something nobody did.
///
/// Both points are covered: the write itself, and a sync after a write that claimed success --
/// where the bytes are in the page cache and are not durable, so it is the same failure.
#[test]
fn an_error_on_the_reflog_write_leaves_the_log_exactly_as_it_was() {
    for point in [FaultPoint::ReflogWrite, FaultPoint::ReflogSync] {
        let f = Fixture::new(&format!("reflog-error-{point:?}"));
        let mut repo = f.open().unwrap();
        let first = write_commit(&mut repo, "first", None);
        advance(&mut repo, first);
        let before = reflog_len(&f);
        let revision_before = repo.refs().revision;

        let second = write_commit(&mut repo, "second", Some(first));
        fault::arm_error(point);
        let failed = try_advance(&mut repo, second);
        fault::disarm();
        assert!(failed.is_err(), "{point:?}: {failed:?}");
        assert_eq!(reflog_len(&f), before, "{point:?}: cut back to its length");
        assert_eq!(
            only_main(&repo),
            first,
            "{point:?}: and the ref never moved"
        );
        assert_eq!(repo.refs().revision, revision_before, "{point:?}");

        // The session carries on: the very next attempt succeeds.
        let revision = try_advance(&mut repo, second).expect("the next one works");
        assert_eq!(only_main(&repo), second, "{point:?}");
        assert!(reflog_len(&f) > before, "{point:?}: and it was logged");

        // And the store reopens, with the log parsing and the failed update nowhere in it.
        drop(repo);
        let repo = f.open().unwrap();
        assert_eq!(only_main(&repo), second, "{point:?}");
        let log = reflog::read(&f.store().join("logs").join("refs.log")).unwrap();
        assert!(!log.torn, "{point:?}");
        assert_eq!(
            log.records
                .iter()
                .filter(|record| record.revision() == revision)
                .count(),
            1,
            "{point:?}: logged once, by the attempt that worked",
        );
        assert!(
            repo.findings().is_empty(),
            "{point:?}: nothing to recover: {:?}",
            repo.findings(),
        );
    }
}

/// An append is one write of one batch, so a reader never sees a batch half-applied. Under
/// the fault-injection feature it is deliberately split, which is what makes the crash tests
/// above able to tear a line -- so this asserts the production shape another way: the batch
/// that is written is the batch that is read, all of it or none.
#[test]
fn a_batch_reaches_the_log_whole_or_not_at_all() {
    let f = Fixture::new("reflog-batch-whole");
    let mut repo = f.open().unwrap();
    let first = write_commit(&mut repo, "first", None);
    // One update_refs moving two refs: two records, one batch.
    let other = RefName::new("refs/heads/other").unwrap();
    let revision = repo
        .update_refs(
            repo.refs().revision,
            &[
                RefUpdate {
                    name: main_ref(),
                    expected: None,
                    new: Some(first),
                },
                RefUpdate {
                    name: other.clone(),
                    expected: None,
                    new: Some(first),
                },
            ],
            None,
            "test",
            "two at once",
        )
        .unwrap();

    let log = reflog::read(&f.store().join("logs").join("refs.log")).unwrap();
    let batch: Vec<&ReflogRecord> = log
        .records
        .iter()
        .filter(|record| record.revision() == revision)
        .collect();
    assert_eq!(batch.len(), 2, "both, under one revision: {batch:?}");
    assert!(!log.torn);
}

/// `append` hands back the length the log had before it wrote, which is what #472 will cut the
/// batch back to when the `refs.json` write that follows it fails. Asserted here, against the
/// function, so the contract is tested from the moment it exists rather than from its first
/// caller.
#[test]
fn append_reports_the_length_it_wrote_from() {
    let f = Fixture::new("reflog-returns-length");
    let repo = f.open().unwrap();
    let log = f.store().join("logs").join("refs.log");
    drop(repo);

    let record = |revision| ReflogRecord::Update {
        revision,
        name: "refs/heads/main".into(),
        old: None,
        new: Some("0".repeat(64)),
        ms: 1,
        op: "test".into(),
        reason: "a record".into(),
    };

    // Nothing there yet: the log starts at nothing.
    assert_eq!(reflog::append(&log, &[record(1)]).unwrap(), 0);
    let after_one = std::fs::metadata(&log).unwrap().len();
    assert!(after_one > 0);

    // The second batch goes on from exactly where the first ended.
    assert_eq!(reflog::append(&log, &[record(2)]).unwrap(), after_one);

    // An empty batch writes nothing and still answers truthfully.
    let after_two = std::fs::metadata(&log).unwrap().len();
    assert_eq!(reflog::append(&log, &[]).unwrap(), after_two);
    assert_eq!(std::fs::metadata(&log).unwrap().len(), after_two);
}

/// The worst case: the append failed *and* the cut-back failed, so a fragment is on disk that
/// nobody undid. Yavin says which it is -- the length to cut back to is part of the error --
/// and then refuses every later append, because a second append would put a complete line
/// after the fragment and the two together would parse as a record of something nobody did.
#[test]
fn a_log_left_unfinished_says_so_and_refuses_every_later_append() {
    let f = Fixture::new("reflog-damaged");
    let mut repo = f.open().unwrap();
    let first = write_commit(&mut repo, "first", None);
    advance(&mut repo, first);
    let before = reflog_len(&f);

    let second = write_commit(&mut repo, "second", Some(first));
    fault::arm_error(FaultPoint::ReflogWrite);
    fault::arm_error(FaultPoint::ReflogUndo);
    let damaged = try_advance(&mut repo, second);
    fault::disarm();
    match damaged {
        Err(LgError::ReflogDamaged { complete_len, .. }) => assert_eq!(
            complete_len, before,
            "the length recovery has to cut back to",
        ),
        other => panic!("{other:?}"),
    }
    assert!(reflog_len(&f) > before, "the fragment is still there");
    assert_eq!(only_main(&repo), first, "and nothing moved");

    // Every later append in this session refuses, rather than writing after the fragment.
    let fragment = reflog_len(&f);
    let refused = try_advance(&mut repo, second);
    assert!(
        matches!(refused, Err(LgError::RecoveryRequired(_))),
        "{refused:?}",
    );
    assert_eq!(reflog_len(&f), fragment, "nothing more was written");
    assert_eq!(only_main(&repo), first);
}

/// LH-2.2: the reflog never holds an applied-looking record for a revision `refs.json` does
/// not have.
///
/// The append succeeds, the `refs.json` write fails. Left alone, the log claims the update
/// happened -- and a checkpoint list reads the log, so it would offer a commit nothing points
/// at. The batch is cut back out instead.
#[test]
fn a_refs_write_that_fails_takes_its_reflog_batch_back_out() {
    let f = Fixture::new("refs-write-fails");
    let mut repo = f.open().unwrap();
    let first = write_commit(&mut repo, "first", None);
    advance(&mut repo, first);
    let before = reflog_len(&f);
    let revision_before = repo.refs().revision;

    let second = write_commit(&mut repo, "second", Some(first));
    fault::arm_error(FaultPoint::RefsWrite);
    let failed = try_advance(&mut repo, second);
    fault::disarm();
    assert!(failed.is_err(), "{failed:?}");

    assert_eq!(reflog_len(&f), before, "the batch is out of the log again");
    assert_eq!(only_main(&repo), first, "and the ref never moved");
    assert_eq!(repo.refs().revision, revision_before);

    // The next attempt works and takes the revision the failed one would have had, which is
    // only safe because the log does not already hold a record for it.
    let revision = try_advance(&mut repo, second).expect("the next one works");
    drop(repo);
    let repo = f.open().unwrap();
    assert_eq!(only_main(&repo), second);
    let log = reflog::read(&f.store().join("logs").join("refs.log")).unwrap();
    assert_eq!(
        log.records
            .iter()
            .filter(|record| record.revision() == revision)
            .count(),
        1,
        "logged once: {:?}",
        log.records,
    );
    assert!(repo.findings().is_empty(), "{:?}", repo.findings());
}

/// And when the cut-back cannot be done either: an `Aborted` marker says the same thing in a
/// way the log itself carries, so every later reader knows the revision was not applied.
#[test]
fn a_batch_that_cannot_be_cut_back_is_marked_aborted() {
    let f = Fixture::new("refs-write-fails-no-cut");
    let mut repo = f.open().unwrap();
    let first = write_commit(&mut repo, "first", None);
    advance(&mut repo, first);

    let second = write_commit(&mut repo, "second", Some(first));
    fault::arm_error(FaultPoint::RefsWrite);
    fault::arm_error(FaultPoint::ReflogUndo);
    let failed = try_advance(&mut repo, second);
    fault::disarm();
    assert!(failed.is_err(), "{failed:?}");
    assert_eq!(only_main(&repo), first);

    let log = reflog::read(&f.store().join("logs").join("refs.log")).unwrap();
    let marked: Vec<u64> = log
        .records
        .iter()
        .filter_map(|record| match record {
            ReflogRecord::Aborted { revision, .. } => Some(*revision),
            _ => None,
        })
        .collect();
    assert_eq!(marked.len(), 1, "one marker: {:?}", log.records);

    // Reopened, the store says what was interrupted and the ref is still the old one.
    drop(repo);
    let repo = f.open().unwrap();
    assert_eq!(only_main(&repo), first);
    assert!(
        !reflog::read(&f.store().join("logs").join("refs.log"))
            .unwrap()
            .torn
    );
}

/// A line holding a torn record followed by a whole one: the whole one is kept and the store
/// opens. Before LH-2.2 `Repository::open` refused, which made one bad line in the middle of a
/// log cost the user their entire history.
#[test]
fn a_line_of_two_records_run_together_is_split_and_the_store_opens() {
    let f = Fixture::new("reflog-concatenated");
    let mut repo = f.open().unwrap();
    let first = write_commit(&mut repo, "first", None);
    advance(&mut repo, first);
    let second = write_commit(&mut repo, "second", Some(first));
    advance(&mut repo, second);
    let log = f.store().join("logs").join("refs.log");
    let lines: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert!(lines.len() >= 2);
    drop(repo);

    // The first line cut in half with the second line's text run onto it: what a torn append
    // followed by a successful one leaves.
    let torn = &lines[0][..lines[0].len() / 2];
    let rest = lines[1..].join("\n");
    std::fs::write(&log, format!("{torn}{}\n{rest}\n", lines[0])).unwrap();

    let repo = f.open().unwrap();
    assert_eq!(only_main(&repo), second, "the refs are untouched");
    assert!(
        repo.findings()
            .iter()
            .any(|finding| matches!(finding, Finding::RepairedReflogLine { .. })),
        "{:?}",
        repo.findings(),
    );
    assert!(
        repo.findings().iter().any(|finding| matches!(
            finding,
            Finding::ReflogRewritten {
                quarantined: Some(_)
            }
        )),
        "the log as it was is kept: {:?}",
        repo.findings(),
    );
    // Every valid record survived, and the repaired line's complete half with them.
    let read = reflog::read(&log).unwrap();
    assert_eq!(read.records.len(), lines.len(), "{:?}", read.records);
    assert!(!read.torn);
}

/// A line that cannot be read at all is dropped with a finding, and the log as it was is in
/// `quarantine/` -- so nothing is actually gone, and the rest of the history is usable.
#[test]
fn an_unreadable_line_is_dropped_and_the_original_is_quarantined() {
    let f = Fixture::new("reflog-unreadable-line");
    let mut repo = f.open().unwrap();
    let first = write_commit(&mut repo, "first", None);
    advance(&mut repo, first);
    let second = write_commit(&mut repo, "second", Some(first));
    advance(&mut repo, second);
    let log = f.store().join("logs").join("refs.log");
    let lines: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    drop(repo);

    let mut rewritten = lines.clone();
    rewritten.insert(1, "{not a record at all".into());
    std::fs::write(&log, format!("{}\n", rewritten.join("\n"))).unwrap();

    let repo = f.open().unwrap();
    assert_eq!(only_main(&repo), second);
    assert!(
        repo.findings()
            .iter()
            .any(|finding| matches!(finding, Finding::DroppedReflogLine { .. })),
        "{:?}",
        repo.findings(),
    );
    assert_eq!(
        reflog::read(&log).unwrap().records.len(),
        lines.len(),
        "every readable record survived",
    );
    assert!(
        !listing(&f.store().join("quarantine")).is_empty(),
        "the pre-repair log is kept",
    );
}

fn only_main(repo: &Repository) -> ObjectId {
    *repo.refs().refs.get(&main_ref()).expect("main exists")
}

/// Note on the name this test used to have ("...but a swept temp"): it asserted that the open
/// *found* a temporary to sweep. Since LH-6.4 a transaction cleans up when it is dropped, and
/// the fault here is a panic, so the unwind takes the temporary with it and there is nothing
/// left for the open to find. That is strictly better, and the property this test is really
/// about -- nothing half-published, nothing left behind -- is what it asserts now. The sweep
/// itself is covered in `storage.rs`, by planting the temporaries a *real* process death
/// leaves, which no unwinding harness can produce.
#[test]
fn a_crash_before_the_segment_is_published_leaves_no_trace() {
    for point in [
        FaultPoint::SegmentTempCreated,
        FaultPoint::SegmentPartlyWritten,
        FaultPoint::SegmentWritten,
        FaultPoint::SegmentSynced,
    ] {
        let (f, first) = crashed_commit(point);
        let objects_before = {
            let repo = f.open_read_only().unwrap();
            repo.object_count()
        };
        let mut repo = f.open().unwrap();
        assert_eq!(only_main(&repo), first, "{point:?}: the ref never moved");
        assert_eq!(
            repo.stray_temporaries(),
            Vec::<String>::new(),
            "{point:?}: nothing left behind",
        );
        assert_eq!(
            repo.object_count(),
            objects_before,
            "{point:?}: nothing half-published"
        );
        assert!(listing(&f.store().join("tmp")).is_empty(), "{point:?}");
        assert!(
            repo.verify(true).is_empty(),
            "{point:?}: {:?}",
            repo.verify(true)
        );
        // The store carries on: the same commit can be made again.
        let second = write_commit(&mut repo, "second", Some(first));
        advance(&mut repo, second);
        assert_eq!(only_main(&repo), second);
    }
}

#[test]
fn a_crash_after_the_segment_is_published_leaves_its_objects_unreferenced_and_the_ref_old() {
    let (f, first) = crashed_commit(FaultPoint::SegmentRenamed);
    let repo = f.open().unwrap();
    assert_eq!(only_main(&repo), first);
    assert_eq!(repo.segment_count(), 2, "the second segment is durable");
    assert!(repo.findings().is_empty(), "{:?}", repo.findings());
    assert!(repo.verify(true).is_empty());
}

#[test]
fn half_a_reflog_line_is_set_aside_and_the_ref_stays_old() {
    let (f, first) = crashed_commit(FaultPoint::ReflogPartlyAppended);
    let mut repo = f.open().unwrap();
    assert_eq!(only_main(&repo), first);
    assert!(repo.findings().iter().any(|finding| matches!(
        finding,
        Finding::TornReflog {
            quarantined: Some(_)
        }
    )));
    assert!(!repo
        .findings()
        .iter()
        .any(|finding| matches!(finding, Finding::InterruptedRefUpdate { .. })));
    let again = write_commit(&mut repo, "again", Some(first));
    advance(&mut repo, again);
    drop(repo);
    assert!(f.open().unwrap().findings().is_empty());
}

#[test]
fn an_update_in_the_reflog_but_not_in_refs_is_reported_and_never_completed() {
    let (f, first) = crashed_commit(FaultPoint::ReflogAppended);
    let repo = f.open().unwrap();
    // The ref keeps its old value: which one the user meant is not guessed.
    assert_eq!(only_main(&repo), first);
    let interrupted: Vec<_> = repo
        .findings()
        .iter()
        .filter_map(|finding| match finding {
            Finding::InterruptedRefUpdate { revision, updates } => {
                Some((*revision, updates.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(interrupted.len(), 1, "{:?}", repo.findings());
    let (revision, updates) = &interrupted[0];
    assert_eq!(*revision, 2);
    assert_eq!(updates[0].name, "refs/heads/main");
    assert_eq!(updates[0].old.as_deref(), Some(first.to_hex().as_str()));
    // Its target is kept, so recovery can offer it.
    let target = ObjectId::from_hex(updates[0].new.as_deref().unwrap()).unwrap();
    assert!(repo.contains(&target));
    assert_eq!(repo.read_commit(&target).unwrap().parents, [first]);
    // Marked aborted in the reflog, once.
    let aborted = |repo: &Repository| {
        repo.reflog()
            .unwrap()
            .iter()
            .filter(|record| matches!(record, ReflogRecord::Aborted { revision: 2, .. }))
            .count()
    };
    assert_eq!(aborted(&repo), 1);
    drop(repo);
    let mut repo = f.open().unwrap();
    assert_eq!(aborted(&repo), 1, "reopening does not mark it again");
    assert_eq!(only_main(&repo), first);
    // The next update never reuses the aborted revision.
    let rev = advance(&mut repo, target);
    assert_eq!(rev, 3);
    assert_eq!(only_main(&repo), target);
}

#[test]
fn a_crash_after_refs_json_is_written_keeps_the_new_value() {
    let (f, first) = crashed_commit(FaultPoint::RefsWritten);
    let repo = f.open().unwrap();
    let head = only_main(&repo);
    assert_ne!(head, first);
    assert_eq!(repo.read_commit(&head).unwrap().parents, [first]);
    assert!(repo.findings().is_empty(), "{:?}", repo.findings());
    assert!(repo.verify(true).is_empty());
}

#[test]
fn a_leftover_refs_temp_file_is_swept_and_refs_json_is_untouched() {
    let f = Fixture::new("refs-temp");
    let mut repo = f.open().unwrap();
    let first = write_commit(&mut repo, "first", None);
    advance(&mut repo, first);
    drop(repo);
    // What a crash inside `write_durably` leaves: a temp next to refs.json, never renamed.
    let temp = f.store().join(".refs.json.999-1.yavin-tmp");
    std::fs::write(&temp, b"{ half").unwrap();
    let repo = f.open().unwrap();
    assert!(!temp.exists());
    assert_eq!(only_main(&repo), first);
}
