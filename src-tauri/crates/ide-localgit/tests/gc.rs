//! LG-09: garbage collection, retention, storage statistics and integrity.

mod common;

use common::*;
use ide_localgit::ai;
use ide_localgit::fault::{self, FaultPoint};
use ide_localgit::gc::{self, GcStage, RetentionPolicy};
use ide_localgit::*;
use std::collections::BTreeMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::AtomicBool;
use std::sync::Mutex;

const DAY: u64 = 24 * 60 * 60 * 1000;

fn now() -> u64 {
    ide_workspace::durable::now_millis() as u64
}

/// Nothing from the reflog keeps anything: only live refs do.
fn refs_only() -> RetentionPolicy {
    RetentionPolicy {
        reflog_max_age_days: Some(0),
        reflog_keep_recent: 0,
        ai_finished_max_age_days: None,
    }
}

/// An object nothing refers to: a blob, the tree holding it, a root and a commit.
fn orphan(repo: &mut Repository, text: &str) -> [ObjectId; 4] {
    let folder = FolderId::new(&repo.meta().folders[0].folder_id).unwrap();
    let workspace = repo.meta().workspace.clone();
    let mut txn = repo.begin_write().unwrap();
    let blob = txn.put_blob(text.as_bytes()).unwrap();
    let tree = txn
        .put_tree(
            &Tree::new(vec![TreeEntry {
                name: EntryName::new("orphan.txt").unwrap(),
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
            parents: vec![],
            workspace,
            author: Author {
                name: "T".into(),
                id: "t".into(),
            },
            time_ms: 0,
            tz_offset_min: 0,
            source: Source::Automatic,
            meta: BTreeMap::new(),
            meta_objects: BTreeMap::new(),
            message: format!("orphan {text}"),
        })
        .unwrap();
    txn.commit().unwrap();
    [blob, tree, root, commit]
}

fn set_ref(repo: &mut Repository, name: &str, id: Option<ObjectId>) {
    let name = RefName::new(name).unwrap();
    let expected = repo.refs().refs.get(&name).copied();
    let revision = repo.refs().revision;
    repo.update_refs(
        revision,
        &[RefUpdate {
            name,
            expected,
            new: id,
        }],
        None,
        "test",
        "set",
    )
    .unwrap();
}

fn collect(repo: &mut Repository, policy: &RetentionPolicy, at: u64) -> gc::GcOutcome {
    let plan = gc::plan(repo, policy, at).unwrap();
    gc::run(repo, &plan, at).unwrap()
}

#[test]
fn unreachable_objects_go_to_quarantine_and_everything_reachable_stays() {
    let f = Fixture::new("gc-basic");
    let mut repo = f.open().unwrap();
    let one = write_commit(&mut repo, "one", None);
    advance(&mut repo, one);
    let two = write_commit(&mut repo, "two", Some(one));
    advance(&mut repo, two);
    let garbage = orphan(&mut repo, "nobody wants me");
    let plan = gc::plan(&repo, &RetentionPolicy::default(), now()).unwrap();
    assert_eq!(plan.unreachable, 4, "blob, tree, root, commit");
    assert!(plan.unreachable_bytes > 0);
    assert!(plan.missing.is_empty());
    assert_eq!(plan.protected["branch"], 1);
    let outcome = gc::run(&mut repo, &plan, now()).unwrap();
    assert!(outcome.objects_after < outcome.objects_before);
    for id in garbage {
        assert!(!repo.contains(&id), "{id} collected");
    }
    for id in [one, two] {
        assert!(repo.read_commit(&id).is_ok());
    }
    assert!(repo.verify(true).is_empty());
    // Nothing was deleted yet: the old segments wait in quarantine.
    let quarantine = f.store().join(outcome.quarantine.unwrap());
    assert!(std::fs::read_dir(&quarantine).unwrap().count() > 0);
    let stats = gc::stats(&repo).unwrap();
    assert!(stats.quarantine_gc_bytes > 0);
    assert_eq!(stats.last_gc.unwrap().stage, GcStage::Done);
    // Reopening sees the same store; purging removes the quarantine, and only it.
    drop(repo);
    let mut repo = f.open().unwrap();
    assert!(repo.findings().is_empty(), "{:?}", repo.findings());
    assert!(repo.verify(true).is_empty());
    let purged = gc::purge(&mut repo).unwrap();
    assert_eq!(purged.folders.len(), 1);
    assert!(!quarantine.exists());
    assert!(repo.verify(true).is_empty());
    // A second GC finds nothing to do.
    let again = gc::plan(&repo, &RetentionPolicy::default(), now()).unwrap();
    assert_eq!(again.unreachable, 0);
}

#[test]
fn every_kind_of_ref_is_a_root() {
    let f = Fixture::new("gc-roots");
    let mut repo = f.open().unwrap();
    let mut kept = Vec::new();
    for name in [
        "refs/heads/main",
        "refs/heads/feature",
        "refs/tags/v1",
        "refs/yavin/index",
        "refs/yavin/checkpoint",
        "refs/yavin/operation",
        "refs/yavin/stash/s0000000000001-000",
        "refs/yavin/ai/r000000000000000000000001",
        "refs/yavin/something-new",
    ] {
        let id = write_commit(&mut repo, name, None);
        set_ref(&mut repo, name, Some(id));
        kept.push(id);
    }
    let plan = gc::plan(&repo, &refs_only(), now()).unwrap();
    for kind in [
        "branch",
        "tag",
        "index",
        "checkpoint",
        "operation",
        "stash",
        "aiRun",
        "other",
    ] {
        assert!(
            plan.protected.contains_key(kind),
            "{kind}: {:?}",
            plan.protected
        );
    }
    // Only live refs protect anything here, and every one of them does.
    gc::run(&mut repo, &plan, now()).unwrap();
    for id in kept {
        assert!(repo.read_commit(&id).is_ok());
    }
    assert!(repo.verify(true).is_empty());
}

#[test]
fn deleted_branches_and_dropped_stashes_stay_while_their_reflog_does() {
    let f = Fixture::new("gc-reflog");
    let mut repo = f.open().unwrap();
    let main = write_commit(&mut repo, "main", None);
    set_ref(&mut repo, "refs/heads/main", Some(main));
    let branch = write_commit(&mut repo, "feature", Some(main));
    set_ref(&mut repo, "refs/heads/feature", Some(branch));
    let stash = write_commit(&mut repo, "stash", Some(main));
    set_ref(
        &mut repo,
        "refs/yavin/stash/s0000000000001-000",
        Some(stash),
    );
    set_ref(&mut repo, "refs/heads/feature", None);
    set_ref(&mut repo, "refs/yavin/stash/s0000000000001-000", None);
    // By default history keeps them.
    collect(&mut repo, &RetentionPolicy::default(), now());
    assert!(repo.contains(&branch) && repo.contains(&stash));
    // Once retention lets that history go, they are collectible -- the live branch never.
    let later = now() + 10 * DAY;
    let policy = RetentionPolicy {
        reflog_max_age_days: Some(7),
        reflog_keep_recent: 0,
        ai_finished_max_age_days: None,
    };
    let plan = gc::plan(&repo, &policy, later).unwrap();
    assert!(plan.expired_reflog_entries > 0);
    gc::run(&mut repo, &plan, later).unwrap();
    assert!(!repo.contains(&branch));
    assert!(!repo.contains(&stash));
    assert!(repo.read_commit(&main).is_ok());
    // The reflog still names them: expired history, not corruption.
    assert!(repo.verify(true).is_empty());
    let again = gc::plan(&repo, &policy, later).unwrap();
    assert!(again.missing.is_empty());
}

#[test]
fn retention_keeps_each_refs_newest_entries_and_lets_old_checkpoints_go() {
    let f = Fixture::new("gc-retention");
    let mut repo = f.open().unwrap();
    let main = write_commit(&mut repo, "main", None);
    set_ref(&mut repo, "refs/heads/main", Some(main));
    let mut checkpoints = Vec::new();
    for i in 0..5 {
        let id = write_commit(&mut repo, &format!("checkpoint {i}"), Some(main));
        set_ref(&mut repo, "refs/yavin/checkpoint", Some(id));
        checkpoints.push(id);
    }
    let later = now() + 30 * DAY;
    let policy = RetentionPolicy {
        reflog_max_age_days: Some(7),
        reflog_keep_recent: 2,
        ai_finished_max_age_days: None,
    };
    collect(&mut repo, &policy, later);
    // The ref's own (newest) and the newest two reflog entries' checkpoints remain.
    assert!(repo.contains(&checkpoints[4]));
    assert!(repo.contains(&checkpoints[3]));
    assert!(
        !repo.contains(&checkpoints[0]),
        "an old automatic checkpoint expired"
    );
    assert!(repo.contains(&main), "the branch is never subject to age");
    // The checkpoint list shows only what is still there.
    let listed = ide_localgit::history::checkpoints(&repo, 100).unwrap();
    assert!(listed.iter().all(|c| repo.contains(&c.id.0)));
}

fn engine(repo: &Mutex<Repository>, f: &Fixture) -> SnapshotEngine {
    engine_for(repo, &f.project)
}

#[test]
fn ai_runs_that_may_still_be_undone_are_kept_and_finished_ones_can_expire() {
    let f = Fixture::new("gc-ai");
    write(&f.project.join("a.txt"), "a");
    let repo = Mutex::new(f.open().unwrap());
    let engine = engine(&repo, &f);
    let cancel = AtomicBool::new(false);
    let control = Control {
        cancel: &cancel,
        progress: &|_| {},
    };
    let by = ide_localgit::history::CommitRequest {
        message: String::new(),
        author: Author {
            name: "AI".into(),
            id: "ai".into(),
        },
        time_ms: 0,
        tz_offset_min: 0,
    };
    let checkpoint = |id: &str| {
        engine
            .ai_checkpoint(
                &repo,
                &SnapshotRequest::default(),
                &control,
                &ai::CheckpointRequest {
                    agent_run_id: id.into(),
                    reason: "x".into(),
                    ..Default::default()
                },
                &by,
            )
            .unwrap()
            .1
    };
    let active = checkpoint("active");
    let interrupted = checkpoint("interrupted");
    ai::report(
        &mut repo.lock().unwrap(),
        "interrupted",
        ai::RunEvent::Started,
    )
    .unwrap();
    let finished = checkpoint("finished");
    ai::report(
        &mut repo.lock().unwrap(),
        "finished",
        ai::RunEvent::Cancelled(None),
    )
    .unwrap();
    let mut repo = repo.into_inner().unwrap();
    let later = now() + 60 * DAY;
    let policy = RetentionPolicy {
        reflog_max_age_days: Some(7),
        reflog_keep_recent: 0,
        ai_finished_max_age_days: Some(30),
    };
    let plan = gc::plan(&repo, &policy, later).unwrap();
    assert_eq!(plan.expired_ai_runs, vec!["finished".to_string()]);
    let outcome = gc::run(&mut repo, &plan, later).unwrap();
    assert_eq!(outcome.expired_ai_runs, vec!["finished".to_string()]);
    assert!(ai::find_run(&repo, "finished").unwrap().is_none());
    for record in [active, interrupted] {
        let kept = ai::get_run(&repo, &record.agent_run_id).unwrap();
        assert!(repo.contains(&ObjectId::from_hex(&kept.checkpoint).unwrap()));
    }
    assert!(repo.verify(true).is_empty());
    let _ = finished;
}

#[test]
fn an_interrupted_gc_is_reported_and_rolled_back_never_finished_by_itself() {
    for point in [FaultPoint::GcCopied, FaultPoint::GcRetired] {
        let f = Fixture::new("gc-crash");
        let mut repo = f.open().unwrap();
        let one = write_commit(&mut repo, "one", None);
        advance(&mut repo, one);
        let garbage = orphan(&mut repo, "garbage");
        let plan = gc::plan(&repo, &RetentionPolicy::default(), now()).unwrap();
        let crashed = catch_unwind(AssertUnwindSafe(|| {
            fault::arm(point);
            let result = gc::run(&mut repo, &plan, now());
            fault::disarm();
            result
        }));
        fault::disarm();
        assert!(crashed.is_err(), "{point:?}");
        drop(repo);
        let mut repo = f.open().unwrap();
        assert!(
            repo.findings()
                .iter()
                .any(|finding| matches!(finding, Finding::InterruptedGc { .. })),
            "{point:?}: {:?}",
            repo.findings()
        );
        // Consistent either way: everything reachable is readable.
        assert!(repo.read_commit(&one).is_ok(), "{point:?}");
        // No new GC, and no purge, until it is rolled back.
        let plan = gc::plan(&repo, &RetentionPolicy::default(), now()).unwrap();
        assert!(matches!(
            gc::run(&mut repo, &plan, now()),
            Err(LgError::RecoveryRequired(_))
        ));
        assert!(matches!(
            gc::purge(&mut repo),
            Err(LgError::RecoveryRequired(_))
        ));
        let rolled = gc::roll_back(&mut repo).unwrap().unwrap();
        assert_eq!(rolled.stage, GcStage::RolledBack);
        assert!(repo.verify(true).is_empty(), "{point:?}");
        // Then a GC runs normally.
        collect(&mut repo, &RetentionPolicy::default(), now());
        assert!(!repo.contains(&garbage[0]), "{point:?}");
        assert!(repo.verify(true).is_empty(), "{point:?}");
    }
}

#[test]
fn a_store_that_changed_since_the_plan_or_is_damaged_is_not_collected() {
    let f = Fixture::new("gc-stale");
    let mut repo = f.open().unwrap();
    let one = write_commit(&mut repo, "one", None);
    advance(&mut repo, one);
    orphan(&mut repo, "x");
    let plan = gc::plan(&repo, &RetentionPolicy::default(), now()).unwrap();
    let two = write_commit(&mut repo, "two", Some(one));
    advance(&mut repo, two);
    assert!(matches!(
        gc::run(&mut repo, &plan, now()),
        Err(LgError::StaleRevision { .. })
    ));
    // A ref naming a missing object: refused, nothing moved.
    let missing = ObjectId::from_hex(&"ab".repeat(32)).unwrap();
    let mut refs = std::fs::read_to_string(f.store().join("refs.json")).unwrap();
    refs = refs.replace(&two.to_hex(), &missing.to_hex());
    std::fs::write(f.store().join("refs.json"), refs).unwrap();
    drop(repo);
    let mut repo = f.open().unwrap();
    let plan = gc::plan(&repo, &RetentionPolicy::default(), now()).unwrap();
    assert!(!plan.missing.is_empty());
    let segments = repo.segment_count();
    assert!(matches!(
        gc::run(&mut repo, &plan, now()),
        Err(LgError::RecoveryRequired(_))
    ));
    assert_eq!(repo.segment_count(), segments);
}

#[test]
fn a_second_process_cannot_collect() {
    let f = Fixture::new("gc-readonly");
    let mut writer = f.open().unwrap();
    let one = write_commit(&mut writer, "one", None);
    advance(&mut writer, one);
    orphan(&mut writer, "x");
    let mut reader = f.open().unwrap();
    assert!(matches!(reader.mode(), Mode::ReadOnly(_)));
    let plan = gc::plan(&reader, &RetentionPolicy::default(), now()).unwrap();
    assert!(plan.unreachable > 0, "a reader may look");
    assert!(matches!(
        gc::run(&mut reader, &plan, now()),
        Err(LgError::ReadOnly)
    ));
    assert!(matches!(gc::purge(&mut reader), Err(LgError::ReadOnly)));
    drop(writer);
}

#[test]
fn gc_in_one_workspace_never_touches_another() {
    let a = Fixture::new("gc-iso-a");
    let b = Fixture::new("gc-iso-b");
    let mut repo_a = a.open().unwrap();
    let mut repo_b = b.open().unwrap();
    let one = write_commit(&mut repo_a, "a", None);
    advance(&mut repo_a, one);
    orphan(&mut repo_a, "a garbage");
    let b_orphan = orphan(&mut repo_b, "b garbage");
    let b_before = listing(&b.store());
    collect(&mut repo_a, &RetentionPolicy::default(), now());
    assert_eq!(listing(&b.store()), b_before);
    assert!(repo_b.contains(&b_orphan[0]));
}

#[test]
fn integrity_reports_problems_with_steps_and_repairs_nothing() {
    let f = Fixture::new("gc-integrity");
    let mut repo = f.open().unwrap();
    let one = write_commit(&mut repo, "integrity-marker-content", None);
    advance(&mut repo, one);
    let report = gc::integrity(&repo, true);
    assert!(report.ok, "{report:?}");
    // A flipped byte inside a stored blob.
    drop(repo);
    let objects = f.store().join("objects");
    let segment = std::fs::read_dir(&objects)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut bytes = std::fs::read(&segment).unwrap();
    let marker = b"integrity-marker-content";
    let at = bytes
        .windows(marker.len())
        .position(|w| w == marker)
        .expect("the blob is in the segment");
    bytes[at] ^= 0x20;
    std::fs::write(&segment, &bytes).unwrap();
    // An operation ref naming a commit with no state.
    let repo = f.open().unwrap();
    let report = gc::integrity(&repo, true);
    assert!(!report.ok);
    assert!(report
        .findings
        .iter()
        .any(|finding| matches!(finding, Finding::CorruptObject { .. })));
    assert!(!report.repair.is_empty());
    let before = std::fs::read(&segment).unwrap();
    drop(repo);
    let mut repo = f.open().unwrap();
    let plain = write_commit(&mut repo, "not an operation", None);
    set_ref(&mut repo, "refs/yavin/operation", Some(plain));
    let report = gc::integrity(&repo, false);
    assert!(
        report
            .records
            .iter()
            .any(|r| r.starts_with("operation state")),
        "{report:?}"
    );
    assert_eq!(
        std::fs::read(&segment).unwrap(),
        before,
        "nothing was repaired"
    );
}

/// Everything reachable from the live refs, walked independently through the public API.
fn expected_reachable(repo: &Repository) -> std::collections::HashSet<ObjectId> {
    let mut seen = std::collections::HashSet::new();
    let mut stack: Vec<ObjectId> = repo.refs().refs.values().copied().collect();
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        if let Ok(commit) = repo.read_commit(&id) {
            stack.push(commit.root);
            stack.extend(commit.disk_root);
            stack.extend(commit.parents.iter().copied());
            stack.extend(commit.meta_objects.values().copied());
        } else if let Ok(root) = repo.read_root(&id) {
            stack.extend(root.folders.values().copied());
        } else if let Ok(tree) = repo.read_tree(&id) {
            for entry in tree.entries() {
                if !matches!(
                    entry.kind,
                    EntryKind::File {
                        stored: Stored::No { .. },
                        ..
                    }
                ) {
                    stack.push(entry.id);
                }
            }
        }
    }
    seen
}

#[test]
fn a_randomized_history_keeps_exactly_what_its_refs_reach_through_gc_and_reopening() {
    let f = Fixture::new("gc-random");
    let mut repo = f.open().unwrap();
    let mut seed: u64 = 0x5eed_1234_abcd_0001;
    let mut next = move |n: u64| {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (seed >> 33) % n
    };
    let names = [
        "refs/heads/main",
        "refs/heads/feature",
        "refs/heads/experiment",
        "refs/tags/v1",
        "refs/tags/v2",
        "refs/yavin/checkpoint",
        "refs/yavin/stash/s0000000000001-000",
        "refs/yavin/stash/s0000000000002-000",
        // (AI run refs name AI records, which have their own test.)
        "refs/yavin/index",
    ];
    let mut commits: Vec<ObjectId> = Vec::new();
    for step in 0..400 {
        match next(5) {
            // A commit on top of a random earlier one (or a root).
            0 | 1 => {
                let parent = (!commits.is_empty() && next(4) > 0)
                    .then(|| commits[next(commits.len() as u64) as usize]);
                commits.push(write_commit(&mut repo, &format!("step {step}"), parent));
            }
            // A ref moved to a commit, or deleted.
            2 | 3 if !commits.is_empty() => {
                let name = names[next(names.len() as u64) as usize];
                let target = if next(5) == 0 {
                    None
                } else {
                    Some(commits[next(commits.len() as u64) as usize])
                };
                set_ref(&mut repo, name, target);
            }
            // Garbage nothing refers to.
            _ => {
                orphan(&mut repo, &format!("orphan {step}"));
            }
        }
    }
    let expected = expected_reachable(&repo);
    let at = now() + 365 * DAY;
    collect(&mut repo, &refs_only(), at);
    for id in &expected {
        assert!(repo.contains(id), "{id} was reachable and is gone");
    }
    assert_eq!(
        repo.object_count(),
        expected.len(),
        "nothing unreachable is left"
    );
    drop(repo);
    let mut repo = f.open().unwrap();
    assert!(repo.findings().is_empty(), "{:?}", repo.findings());
    assert!(repo.verify(true).is_empty());
    assert_eq!(expected_reachable(&repo), expected);
    gc::purge(&mut repo).unwrap();
    assert!(gc::integrity(&repo, true).ok);
}

// LH-4.2: the copy path reads every live object of a segment it is rewriting. That read used to
// pass `u64::MAX` as its limit, so a single corrupt length in a segment being compacted could ask
// the allocator for an impossible amount -- in the middle of rewriting the store, with nobody
// watching. These pin that it refuses instead.

/// A blob that is kept and a blob that is not, in one segment, so a collection has to rewrite it
/// and copy the live one across. Returns the live blob's id.
fn live_and_dead_together(repo: &mut Repository) -> ObjectId {
    let folder = FolderId::new(&repo.meta().folders[0].folder_id).unwrap();
    let workspace = repo.meta().workspace.clone();
    let mut txn = repo.begin_write().unwrap();
    // One transaction, so both land in the same segment.
    let live = txn.put_blob(b"this one is referred to").unwrap();
    let dead = txn.put_blob(b"this one is not").unwrap();
    assert_ne!(live, dead);
    let tree = txn
        .put_tree(
            &Tree::new(vec![TreeEntry {
                name: EntryName::new("kept.txt").unwrap(),
                kind: EntryKind::File {
                    executable: false,
                    stored: Stored::Yes,
                },
                id: live,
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
            parents: vec![],
            workspace,
            author: Author {
                name: "T".into(),
                id: "t".into(),
            },
            time_ms: 0,
            tz_offset_min: 0,
            source: Source::Automatic,
            meta: BTreeMap::new(),
            meta_objects: BTreeMap::new(),
            message: "one live, one dead".into(),
        })
        .unwrap();
    txn.commit().unwrap();
    advance(repo, commit);
    live
}

/// The only segment file in the store, and the record for `id` in it.
fn record_for(
    store: &std::path::Path,
    id: &ObjectId,
) -> (std::path::PathBuf, segment::IndexRecord) {
    let objects = store.join("objects");
    for entry in std::fs::read_dir(&objects).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "ylseg") {
            continue;
        }
        if let Some(record) = segment::read_index(&path)
            .unwrap()
            .into_iter()
            .find(|r| &r.id == id)
        {
            return (path, record);
        }
    }
    panic!("no segment holds {id}");
}

#[test]
fn the_copy_path_refuses_an_impossible_length_instead_of_allocating_for_it() {
    let f = Fixture::new("gc-bounded-copy");
    let mut repo = f.open().unwrap();
    let live = live_and_dead_together(&mut repo);

    let plan = gc::plan(&repo, &refs_only(), now()).unwrap();
    assert!(
        plan.live_objects_to_copy > 0,
        "the fixture has to make the collection rewrite a segment and copy the live objects \
         across, or this does not exercise the copy path at all"
    );
    drop(plan);
    // The writer lock is held for as long as this handle lives, so the reopen below would get a
    // read-only one and the collection would fail for that reason instead of the one being tested.
    drop(repo);

    // A length that runs past this entry into the next one, but stays inside the file.
    //
    // Deliberately not 2^63: a length that does not fit the *file* is refused whatever bound the
    // copy path passes, so it cannot tell the per-entry bound from the fallback. Only a length
    // that fits the file and not the entry does -- and that is the shape a real corruption takes,
    // since a flipped low bit in a size field lands inside the file far more often than outside
    // it. (Reverting this call site to `u64::MAX, None` survived the first version of this test
    // for exactly that reason.)
    let (path, record) = record_for(&f.store(), &live);
    let too_far = record.available + 64;
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        for at in [record.offset + 2, record.offset + 10] {
            file.seek(SeekFrom::Start(at)).unwrap();
            file.write_all(&too_far.to_le_bytes()).unwrap();
        }
        file.flush().unwrap();
    }
    assert!(
        std::fs::metadata(&path).unwrap().len() > record.offset + 18 + too_far,
        "the corrupt length has to fit the file, or this tests the fallback bound instead"
    );

    // Re-open, because the open read the index and the index is what carries the room.
    let mut repo = f.open().unwrap();
    assert!(repo.begin_write().is_ok(), "the reopen is a writer");
    let plan = gc::plan(&repo, &refs_only(), now()).unwrap();
    let why = format!(
        "{:?}",
        gc::run(&mut repo, &plan, now()).expect_err("the copy refuses the corrupt entry")
    );
    assert!(
        why.contains("room for"),
        "refused by the entry's own bound, which is what distinguishes it from the hash catching \
         the same corruption one read later: {why}"
    );
}

/// The ordinary read path is bounded too, not just the copy path. `odb::read` carries the room on
/// the location, so `read_blob` -- what the diff, the restore and the staging all go through --
/// refuses an entry whose declared length runs past it.
///
/// This exists because dropping the room at that one call site survived the copy-path test: the
/// two paths are bounded separately and so have to be pinned separately.
#[test]
fn an_ordinary_read_refuses_an_entry_that_runs_past_its_room() {
    let f = Fixture::new("gc-bounded-read");
    let mut repo = f.open().unwrap();
    let live = live_and_dead_together(&mut repo);
    assert_eq!(
        repo.read_blob(&live, 1024).unwrap(),
        b"this one is referred to",
        "it reads before the corruption"
    );
    drop(repo);

    let (path, record) = record_for(&f.store(), &live);
    let too_far = record.available + 64;
    {
        use std::io::{Seek, SeekFrom, Write};
        let mut file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        for at in [record.offset + 2, record.offset + 10] {
            file.seek(SeekFrom::Start(at)).unwrap();
            file.write_all(&too_far.to_le_bytes()).unwrap();
        }
        file.flush().unwrap();
    }

    let repo = f.open().unwrap();
    let why = format!(
        "{:?}",
        repo.read_blob(&live, u64::MAX)
            .expect_err("a length past the entry's room is refused")
    );
    assert!(
        why.contains("room for"),
        "refused by the entry's own bound: {why}"
    );
}

// LH-3.3: a GC journal that cannot be read stops every entry point, rather than reading as "no
// collection was interrupted".
//
// The two answers used to be the same one: `interrupted` reached its `Option` through
// `.ok().flatten()`. The worst of the three consequences is `purge`, which removes the quarantine
// -- and the quarantine holds the only copy of the segments an interrupted collection is rolled
// back *from*. Purging while one is in flight, because its journal could not be parsed, destroys
// them.

/// Everything under `dir`, by relative path and byte length, so a test can assert that a refusal
/// changed nothing at all rather than merely that it returned an error.
fn listing(dir: &std::path::Path) -> BTreeMap<String, u64> {
    fn walk(at: &std::path::Path, base: &std::path::Path, out: &mut BTreeMap<String, u64>) {
        let Ok(entries) = std::fs::read_dir(at) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            match entry.metadata() {
                Ok(meta) if meta.is_dir() => walk(&path, base, out),
                Ok(meta) => {
                    out.insert(name, meta.len());
                }
                Err(_) => {}
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// A store with an interrupted collection in flight, and then its journal damaged: the state in
/// which every one of these calls used to carry on regardless.
fn store_with_a_damaged_journal(label: &str, damage: &[u8]) -> (Fixture, std::path::PathBuf) {
    let f = Fixture::new(label);
    let mut repo = f.open().unwrap();
    let one = write_commit(&mut repo, "one", None);
    advance(&mut repo, one);
    let two = write_commit(&mut repo, "two", Some(one));
    advance(&mut repo, two);
    orphan(&mut repo, "collect me");

    // A real collection, so there is a real quarantine with real segments in it.
    let plan = gc::plan(&repo, &RetentionPolicy::default(), now()).unwrap();
    let outcome = gc::run(&mut repo, &plan, now()).unwrap();
    assert!(
        outcome.quarantine.is_some(),
        "the fixture needs a quarantine for the purge to be able to destroy"
    );
    drop(repo);

    let journal = f.store().join(gc::GC_JOURNAL);
    std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
    std::fs::write(&journal, damage).unwrap();
    (f, journal)
}

/// Each of `plan`, `run`, `purge` and `roll_back` refuses, names the journal, and leaves the store
/// byte for byte as it was.
fn every_entry_point_refuses(label: &str, damage: &[u8]) {
    let (f, journal) = store_with_a_damaged_journal(label, damage);
    let objects = f.store().join("objects");
    let quarantine = f.store().join("quarantine");
    let before = (listing(&objects), listing(&quarantine));
    assert!(
        !before.1.is_empty(),
        "the quarantine has to hold something, or `purge` has nothing to destroy"
    );

    let mut repo = f.open().unwrap();

    // `plan` changes nothing and does not read the journal, so it still answers. That is on
    // purpose and is the same judgement `integrity` and the open make: a store that needs repair
    // has to be inspectable, and refusing to say how much space it uses would withhold the answer
    // somebody is trying to get. `run` is where a plan turns into writes, and `run` refuses.
    assert!(
        gc::plan(&repo, &RetentionPolicy::default(), now()).is_ok(),
        "planning is read-only and keeps working"
    );
    // `stats` does read it, and already propagated before this change.
    assert!(
        gc::stats(&repo).is_err(),
        "storage statistics include the last collection, so they cannot be given"
    );

    // The three that write refuse, each with the wording that names the repair.
    let plan = gc::plan(&repo, &RetentionPolicy::default(), now()).unwrap();
    for (what, why) in [
        ("run", gc::run(&mut repo, &plan, now()).err()),
        ("roll_back", gc::roll_back(&mut repo).err()),
        ("purge", gc::purge(&mut repo).err()),
    ] {
        let why = why.unwrap_or_else(|| panic!("{what} refuses"));
        let text = why.to_string();
        assert!(
            matches!(why, LgError::RecoveryRequired(_)),
            "{what} refuses with RecoveryRequired, not {why:?}"
        );
        assert!(
            text.contains("journal cannot be read"),
            "{what} says what is wrong: {text}"
        );
        assert!(
            text.contains(gc::GC_JOURNAL),
            "{what} names the file to look at: {text}"
        );
        assert!(
            text.contains("nothing has been changed"),
            "{what} says the store was left alone: {text}"
        );
    }

    drop(repo);
    assert_eq!(
        (listing(&objects), listing(&quarantine)),
        before,
        "nothing in objects/ or quarantine/ changed"
    );
    assert!(journal.exists(), "and the journal itself was not removed");
}

#[test]
fn a_truncated_gc_journal_stops_every_entry_point() {
    // The shape a crash mid-write leaves: valid JSON up to the cut.
    every_entry_point_refuses("gc-journal-truncated", br#"{"id":7,"stage":"Copy"#);
}

#[test]
fn a_gc_journal_that_is_not_json_stops_every_entry_point() {
    every_entry_point_refuses("gc-journal-garbage", b"\x00\x01 not json at all \xff");
}

#[test]
fn an_empty_gc_journal_stops_every_entry_point() {
    // Zero bytes: what a `write_durably` interrupted before its first write leaves behind, and
    // the one most likely to be mistaken for "no journal" by a reader that is not careful.
    every_entry_point_refuses("gc-journal-empty", b"");
}

/// `roll_back` in particular must not say "there was nothing to roll back", which is a claim its
/// caller acts on.
#[test]
fn roll_back_does_not_report_nothing_to_do_when_it_cannot_tell() {
    let (f, _) = store_with_a_damaged_journal("gc-journal-rollback", b"not json");
    let mut repo = f.open().unwrap();
    let answer = gc::roll_back(&mut repo);
    assert!(
        !matches!(answer, Ok(None)),
        "an unreadable journal is not 'nothing to roll back': {answer:?}"
    );
}

/// An *absent* journal is still not a problem: a store that has never collected is the ordinary
/// case, and the change must not turn it into an error.
#[test]
fn a_store_that_never_collected_is_not_a_problem() {
    let f = Fixture::new("gc-journal-absent");
    let mut repo = f.open().unwrap();
    let one = write_commit(&mut repo, "one", None);
    advance(&mut repo, one);
    assert!(!f.store().join(gc::GC_JOURNAL).exists());

    assert!(gc::interrupted(&f.store()).unwrap().is_none());
    assert!(gc::plan(&repo, &RetentionPolicy::default(), now()).is_ok());
    assert_eq!(
        gc::roll_back(&mut repo).unwrap(),
        None,
        "nothing to roll back"
    );
    assert!(gc::purge(&mut repo).is_ok());
}

/// Integrity is the exception, and deliberately so: its job is to say what is wrong with a store,
/// so it reports the unreadable journal instead of refusing to answer.
#[test]
fn integrity_reports_an_unreadable_journal_rather_than_refusing() {
    let (f, _) = store_with_a_damaged_journal("gc-journal-integrity", b"not json");
    let repo = f.open().unwrap();
    let report = gc::integrity(&repo, true);
    let text = format!("{report:?}");
    assert!(
        text.contains("GC journal"),
        "the report names the journal: {text}"
    );
}

/// And the open reports it too, rather than opening quietly on a store whose journal it cannot
/// read -- which is the state where the next purge would do the damage.
#[test]
fn the_open_reports_an_unreadable_journal() {
    let (f, _) = store_with_a_damaged_journal("gc-journal-open", b"not json");
    let repo = f.open().unwrap();
    let findings = format!("{:?}", repo.findings());
    assert!(
        findings.contains("unreadable journal"),
        "the open records it: {findings}"
    );
}
