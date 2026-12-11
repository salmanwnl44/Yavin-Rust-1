//! EXT-33 E2: the grant authority's enforcement, end to end through the real broker and the
//! Windows sandbox. The test binary is itself the brokered program; a grant lets it run, and a
//! revocation ends it while it runs. Nothing is mocked: the process really starts in the sandbox
//! and is really killed by the revocation.
#![cfg(windows)]

mod common;

use common::Scratch;
use ide_workspace::broker::{
    self, C1Broker, C1Code, C1Error, C1Output, C1Profile, ProgramId, Slot, SlotValue,
};
use ide_workspace::grants::{
    Approver, ConsentRequest, GrantAuthority, GrantRequest, LaunchKey, Scope,
};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

struct Yes;
impl Approver for Yes {
    fn approve(&self, _: &ConsentRequest) -> bool {
        true
    }
}

/// The folder (which the caller holds, so that it goes away when the test ends) and the grants
/// file in it (which the authority under test owns).
fn grants_file() -> (Scratch, PathBuf) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "yavin-grants-live-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("grants.json");
    (Scratch::new(dir), file)
}

fn program() -> (PathBuf, String) {
    let me = std::env::current_exe().unwrap();
    let sha = broker::sha256_hex(&me).unwrap();
    (me, sha)
}

fn broker() -> C1Broker {
    let (path, sha256) = program();
    C1Broker::new(vec![C1Profile {
        id: "probe",
        program: ProgramId { path, sha256 },
        argv: vec![
            Slot::Literal("grants_probe"),
            Slot::Literal("--exact"),
            Slot::Literal("--ignored"),
            Slot::Literal("--nocapture"),
            Slot::Literal("--test-threads=1"),
        ],
    }])
}

fn request() -> GrantRequest {
    let (path, sha256) = program();
    GrantRequest {
        extension_id: "acme.fmt".into(),
        extension_version: "1.0.0".into(),
        signer: None,
        copy_id: "copy-1".into(),
        program_path: path.to_string_lossy().into_owned(),
        program_sha256: sha256,
        bundled: true,
        profile_id: "probe".into(),
        scope: Scope::C1,
        workspace: None,
    }
}

fn launch_key() -> LaunchKey {
    let (path, sha256) = program();
    // The canonical path, as the broker verifies it (sha256_hex uses the plain path; the broker
    // canonicalises, so match that for the grant key).
    let canonical = std::fs::canonicalize(&path).unwrap();
    let canonical = canonical
        .to_string_lossy()
        .strip_prefix(r"\\?\")
        .map(str::to_string)
        .unwrap_or_else(|| canonical.to_string_lossy().into_owned());
    LaunchKey {
        extension_id: "acme.fmt".into(),
        copy_id: "copy-1".into(),
        program_path: canonical,
        program_sha256: sha256,
        profile_id: "probe".into(),
        scope: Scope::C1,
        workspace: None,
    }
}

fn fixed() -> Vec<SlotValue> {
    (0..5).map(|_| SlotValue::Fixed).collect()
}

fn uncancelled() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

// --- One filter at a time ---------------------------------------------------------------------

/// Every filter these tests launch is a second copy of this test binary, started in the sandbox.
/// The harness runs this file's tests side by side, and `cargo test --workspace` runs this binary
/// while other crates' tests are spawning too; three sandboxed copies at once left so little of
/// the machine that a launch could not finish inside the time a test allowed it. The cap test
/// was failing `Timeout` on its last launch, which reads as a slot that was never given back.
/// Held while a test has a filter running, this keeps it to one test at a time. It costs almost
/// nothing -- there are four tests here -- and it sits in the test file, where a reader meets
/// it, rather than in a harness flag.
static ONE_FILTER: Mutex<()> = Mutex::new(());

/// Takes [`ONE_FILTER`]. A poisoned lock is taken anyway: a test that fails has no business
/// turning the rest of the file red.
fn one_filter_at_a_time() -> MutexGuard<'static, ()> {
    ONE_FILTER.lock().unwrap_or_else(|held| held.into_inner())
}

/// How long a test waits for a condition it needs. Generous on purpose: how quickly this machine
/// can start a process is not what any of these tests is about.
const PATIENCE: Duration = Duration::from_secs(30);

/// Waits up to [`PATIENCE`] for `f`, polling it.
fn wait_until(mut f: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < PATIENCE {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

/// Filters a test left running in threads of their own. Dropping this ends them and waits for
/// those threads, so no path out of the test -- a failed assertion included -- leaves a
/// sandboxed child behind; a leftover child has held a built binary open and failed a later link.
struct Running {
    cancel: Arc<AtomicBool>,
    threads: Vec<JoinHandle<Result<C1Output, C1Error>>>,
}

impl Running {
    /// `count` filters that block until [`Running::end`] ends them, each holding one of the
    /// extension's per-extension slots.
    fn blocking(count: u32, authority: &Arc<GrantAuthority>, broker: &Arc<C1Broker>) -> Running {
        let cancel = uncancelled();
        let threads = (0..count)
            .map(|_| {
                let (authority, broker, cancel) =
                    (authority.clone(), broker.clone(), cancel.clone());
                std::thread::spawn(move || loop {
                    let run = authority.run_c1(
                        &broker,
                        &launch_key(),
                        &fixed(),
                        b"mode block\n",
                        cancel.clone(),
                    );
                    let lost_the_cap = matches!(&run, Err(e) if e.code == C1Code::TooManyProcesses);
                    if !lost_the_cap || cancel.load(Ordering::SeqCst) {
                        return run;
                    }
                    // Holding a slot is this filter's whole job, so a cap it lost a race for is
                    // asked for again: a test finds out whether the cap is full by launching a
                    // filter of its own, and that one may hold the slot for the moment this one
                    // asks.
                    std::thread::sleep(Duration::from_millis(20));
                })
            })
            .collect();
        Running { cancel, threads }
    }

    /// Whether every filter's thread has finished.
    fn all_finished(&self) -> bool {
        self.threads.iter().all(JoinHandle::is_finished)
    }

    /// Ends every filter and waits for its thread; what each run returned, in order. Nothing in
    /// here panics, because `Drop` calls it while a failed assertion is unwinding.
    fn end(&mut self) -> Vec<Result<C1Output, C1Error>> {
        self.cancel.store(true, Ordering::SeqCst);
        self.threads
            .drain(..)
            .filter_map(|thread| thread.join().ok())
            .collect()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Usually a no-op: the test has ended them and drained the threads already.
        let _ = self.end();
    }
}

/// The grant key's program path must be the canonical path (the authority stores what the caller
/// gives; the broker verifies the canonical file). We align them here so a granted key authorises.
fn grant_with_canonical_path(a: &GrantAuthority) {
    let mut r = request();
    r.program_path = launch_key().program_path;
    a.request(r, &Yes).unwrap();
}

/// A granted filter runs end to end: authority → broker → sandbox → stdout.
#[test]
fn a_granted_filter_runs() {
    let _one_at_a_time = one_filter_at_a_time();
    let (_folder, file) = grants_file();
    let a = GrantAuthority::new(file);
    grant_with_canonical_path(&a);
    let out = a
        .run_c1(
            &broker(),
            &launch_key(),
            &fixed(),
            b"mode echo\nMARK-xyz\n",
            uncancelled(),
        )
        .expect("a granted filter runs");
    assert!(String::from_utf8_lossy(&out.stdout).contains("echo MARK-xyz"));
}

/// Without a grant the launch never reaches the broker.
#[test]
fn an_ungranted_filter_is_denied() {
    let (_folder, file) = grants_file();
    let a = GrantAuthority::new(file);
    let e = a
        .run_c1(
            &broker(),
            &launch_key(),
            &fixed(),
            b"mode echo\n",
            uncancelled(),
        )
        .unwrap_err();
    assert_eq!(e.code, C1Code::PermissionDenied);
}

/// Revocation ends a running filter before `revoke` returns, and the run fails `PermissionDenied`.
#[test]
fn revocation_ends_a_running_filter() {
    let _one_at_a_time = one_filter_at_a_time();
    let (_folder, file) = grants_file();
    let a = Arc::new(GrantAuthority::new(file));
    grant_with_canonical_path(&a);
    let grant_id = a.grants().unwrap()[0].grant_id;

    let broker = Arc::new(broker());
    let mut running = Running::blocking(1, &a, &broker);

    // Let the process actually start and register, then revoke it. A revocation that arrives
    // first is still `PermissionDenied`, from the authority rather than the broker, so this is
    // about which path is taken, not about whether the test holds.
    std::thread::sleep(Duration::from_millis(800));
    a.revoke(grant_id).expect("revoke succeeds");
    // `revoke` must have ended the process before returning; the run then finishes promptly.
    assert!(
        wait_until(|| running.all_finished()),
        "the run did not end after revoke"
    );
    let e = running.end().remove(0).expect_err("a revoked run fails");
    assert_eq!(e.code, C1Code::PermissionDenied, "{e:?}");

    // And the grant is gone: a new launch is denied.
    assert_eq!(
        a.run_c1(
            &broker,
            &launch_key(),
            &fixed(),
            b"mode echo\n",
            uncancelled()
        )
        .unwrap_err()
        .code,
        C1Code::PermissionDenied
    );
}

/// EXT-33 E4: one extension may run at most `MAX_PER_EXTENSION` filters at once. Two block; the
/// third is refused `TooManyProcesses`; after they end, the cap is free again.
#[test]
fn an_extension_cannot_exceed_its_per_extension_cap() {
    use ide_workspace::grants::MAX_PER_EXTENSION;
    let _one_at_a_time = one_filter_at_a_time();
    assert_eq!(MAX_PER_EXTENSION, 2);
    let (_folder, file) = grants_file();
    let a = Arc::new(GrantAuthority::new(file));
    grant_with_canonical_path(&a);
    // The broker's own deadline, which is what a filter gets in production. The three seconds
    // this used to set were meant to end the blocking pair, but every launch shares a broker's
    // deadline, so the last launch below had three seconds to start a whole copy of this test
    // binary in the sandbox -- and under a workspace run it did not always manage it. The flag
    // `Running` holds is what ends the pair now, so nothing here is timed.
    let broker = Arc::new(broker());

    let mut blocked = Running::blocking(MAX_PER_EXTENSION, &a, &broker);
    // The cap is full once a third launch for the same extension is refused -- waited for, not
    // assumed after a sleep, because how long two filters take to start is the machine's
    // business. `TooManyProcesses` here is the cap, not the host-wide limit.
    let mut third = None;
    let refused = wait_until(|| {
        third = a
            .run_c1(
                &broker,
                &launch_key(),
                &fixed(),
                b"mode echo\nx\n",
                uncancelled(),
            )
            .err();
        matches!(&third, Some(e) if e.code == C1Code::TooManyProcesses)
    });
    assert!(
        refused,
        "a third filter is refused while two run: {third:?}"
    );

    // Ends the pair and waits for their threads: each gives its slot back as its run returns,
    // so the cap is certainly free by the time the join is done.
    blocked.end();
    let ok = a
        .run_c1(
            &broker,
            &launch_key(),
            &fixed(),
            b"mode echo\nagain\n",
            uncancelled(),
        )
        .expect("the cap is free after the blocked filters end");
    assert!(String::from_utf8_lossy(&ok.stdout).contains("echo again"));
}

// --- The probe --------------------------------------------------------------------------------

#[test]
#[ignore = "a child process a test in this file starts; never run on its own"]
fn grants_probe() {
    use std::io::Read;
    let mut input = String::new();
    let _ = std::io::stdin().read_to_string(&mut input);
    if input.contains("mode block") {
        // Runs until the broker ends it (revocation).
        std::thread::sleep(Duration::from_secs(120));
    } else {
        for line in input.lines() {
            if !line.starts_with("mode ") {
                println!("echo {line}");
                let _ = std::io::stdout().flush();
            }
        }
    }
}
