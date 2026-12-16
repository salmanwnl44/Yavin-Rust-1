//! LH-1.1: one lock order — the engine's state, then the repository.

mod common;

use common::*;
use ide_localgit::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// How long the two threads push against each other. Long enough that an AB-BA order loses the
/// race many times over, short enough to be an ordinary test.
const PRESSURE: Duration = Duration::from_secs(3);

/// How long the harness waits for the pair to finish before calling it a deadlock. Generous,
/// because a loaded CI runner is slow, not stuck -- and a deadlock fails here rather than
/// hanging the job until the whole workflow times out.
const PATIENCE: Duration = Duration::from_secs(60);

/// The bug: `index::stage` took `repo` and then asked the engine for its in-memory trees, which
/// locks the engine's state -- while `status`, `diff_workspace` and every `plan_*` take state
/// first and reach for `repo` through the lookup. Two threads, one of each, and the pair stops
/// for good.
///
/// Before the fix this hangs until `PATIENCE` runs out and the test fails. It does not hang
/// *reliably* -- it is a race, and an unlucky run of the old code could pass -- so the pressure
/// window is three seconds of continuous contention rather than a handful of attempts.
#[test]
fn staging_and_status_run_against_each_other_without_deadlocking() {
    let (done, finished) = mpsc::channel();
    let body = std::thread::spawn(move || {
        let outcome = std::panic::catch_unwind(pressure);
        // Sent whatever happened, so a panic in the body is reported as a panic and not as a
        // deadlock.
        let _ = done.send(outcome.is_ok());
        outcome.unwrap_or_else(|panic| std::panic::resume_unwind(panic));
    });
    match finished.recv_timeout(PATIENCE) {
        Ok(true) => body.join().unwrap(),
        Ok(false) => body.join().unwrap(),
        Err(_) => panic!(
            "staging and status deadlocked: neither finished within {PATIENCE:?}, \
             which is the lock order being taken two ways",
        ),
    }
}

fn pressure() {
    let f = Fixture::new("lh11-lock-order");
    // A few hundred files, so a scan takes long enough for the two threads to overlap properly
    // rather than finishing between each other's locks.
    for n in 0..300 {
        write(&f.project.join(format!("file-{n}.txt")), format!("v0 {n}"));
    }
    let repo = Arc::new(Mutex::new(f.open().unwrap()));
    let engine = Arc::new(engine_for(&repo, &f.project));
    // One snapshot first, so the engine has trees to hand out and the loops below are measuring
    // contention rather than a cold start.
    persist(&engine, &repo);

    let stop = Arc::new(AtomicBool::new(false));
    let staged = Arc::new(AtomicBool::new(false));
    let scanned = Arc::new(AtomicBool::new(false));

    let stage_thread = {
        let (repo, engine, stop, staged) = (
            Arc::clone(&repo),
            Arc::clone(&engine),
            Arc::clone(&stop),
            Arc::clone(&staged),
        );
        std::thread::spawn(move || {
            let cancel = AtomicBool::new(false);
            while !stop.load(Ordering::Relaxed) {
                let result = index::stage(
                    &engine,
                    &repo,
                    &SnapshotRequest {
                        persist: true,
                        ..Default::default()
                    },
                    &Control {
                        cancel: &cancel,
                        progress: &|_| {},
                    },
                    &[index::StagePath {
                        folder: None,
                        path: "file-0.txt".into(),
                    }],
                );
                // A refusal while another operation is in flight is a legitimate answer under
                // contention. A deadlock is the thing being tested; a refusal is not a failure.
                match result {
                    Ok(_) => {
                        staged.store(true, Ordering::Relaxed);
                    }
                    Err(LgError::OperationInProgress(_)) => {}
                    Err(other) => panic!("stage: {other:?}"),
                }
            }
        })
    };

    let status_thread = {
        let (repo, engine, stop, scanned) = (
            Arc::clone(&repo),
            Arc::clone(&engine),
            Arc::clone(&stop),
            Arc::clone(&scanned),
        );
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                status_with(&engine, &repo, &SnapshotRequest::default());
                scanned.store(true, Ordering::Relaxed);
            }
        })
    };

    let started = Instant::now();
    while started.elapsed() < PRESSURE {
        std::thread::yield_now();
    }
    stop.store(true, Ordering::Relaxed);
    stage_thread.join().unwrap();
    status_thread.join().unwrap();

    // Both sides really ran: a test where one thread never got going proves nothing about an
    // order it never took.
    assert!(staged.load(Ordering::Relaxed), "a stage completed");
    assert!(scanned.load(Ordering::Relaxed), "a status completed");
}
