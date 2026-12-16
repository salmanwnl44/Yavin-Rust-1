//! LG-03: diffs between commits, and between a commit and the workspace.

mod common;

use common::*;
use ide_localgit::diff::*;
use ide_localgit::history::*;
use ide_localgit::*;
use ide_workspace::file_tree::clean_path_str;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

struct World {
    f: Fixture,
    repo: Mutex<Repository>,
    engine: SnapshotEngine,
}

impl World {
    fn new(label: &str) -> World {
        World::with_limit(label, DEFAULT_MAX_BLOB_BYTES)
    }

    fn with_limit(label: &str, max_blob: u64) -> World {
        let f = Fixture::new(label);
        let repo = Mutex::new(f.open().unwrap());
        let engine = engine_with(&repo.lock().unwrap(), &f.project, max_blob);
        World { f, repo, engine }
    }

    fn p(&self, rel: &str) -> std::path::PathBuf {
        self.f.project.join(rel)
    }

    fn commit(&self, message: &str) -> ObjectId {
        let snap = persist(&self.engine, &self.repo);
        commit_snapshot(
            &mut self.repo.lock().unwrap(),
            &snap,
            &CommitRequest {
                message: message.into(),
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
        .0
    }

    fn diff(&self, from: Option<ObjectId>, to: ObjectId) -> DiffResult {
        self.diff_with(from, to, &DiffOptions::default())
    }

    fn diff_with(&self, from: Option<ObjectId>, to: ObjectId, options: &DiffOptions) -> DiffResult {
        diff_commits(&self.repo.lock().unwrap(), from, to, options).unwrap()
    }

    fn workspace(&self, overlays: Vec<OverlayInput>) -> DiffResult {
        let cancel = AtomicBool::new(false);
        self.engine
            .diff_workspace(
                &self.repo,
                &SnapshotRequest {
                    overlays,
                    ..Default::default()
                },
                &Control {
                    cancel: &cancel,
                    progress: &|_| {},
                },
                None,
                &DiffOptions::default(),
            )
            .unwrap()
            .1
    }
}

fn kinds(diff: &DiffResult) -> Vec<String> {
    diff.entries
        .iter()
        .map(|e| match &e.old_path {
            Some(from) => format!("{} {:?}<-{from}", e.path, e.kind),
            None => format!("{} {:?}", e.path, e.kind),
        })
        .collect()
}

fn entry<'a>(diff: &'a DiffResult, path: &str) -> &'a DiffEntry {
    diff.entries.iter().find(|e| e.path == path).unwrap()
}

fn text_of(line_diff: &LineDiff) -> Vec<String> {
    line_diff
        .hunks
        .iter()
        .flat_map(|h| h.lines.iter())
        .map(|l| {
            let mark = match l.kind {
                LineKind::Context => ' ',
                LineKind::Addition => '+',
                LineKind::Deletion => '-',
            };
            format!("{mark}{}", l.text)
        })
        .collect()
}

#[test]
fn commit_to_commit_finds_every_kind_of_change() {
    let w = World::new("diff-kinds");
    write(&w.p("edit.txt"), "one\ntwo\nthree\n");
    write(&w.p("drop.txt"), "gone\n");
    write(&w.p("move/me.txt"), "moved content\n");
    write(&w.p("was-file"), "a file\n");
    std::fs::create_dir_all(w.p("old-empty")).unwrap();
    let a = w.commit("a");
    write(&w.p("edit.txt"), "one\n2\nthree\n");
    std::fs::remove_file(w.p("drop.txt")).unwrap();
    write(&w.p("add.txt"), "new\n");
    std::fs::create_dir_all(w.p("moved")).unwrap();
    std::fs::rename(w.p("move/me.txt"), w.p("moved/me.txt")).unwrap();
    std::fs::remove_file(w.p("was-file")).unwrap();
    write(&w.p("was-file/inside.txt"), "x\n");
    std::fs::remove_dir(w.p("old-empty")).unwrap();
    std::fs::create_dir_all(w.p("new-empty")).unwrap();
    let b = w.commit("b");

    let diff = w.diff(Some(a), b);
    assert!(!diff.identical);
    assert_eq!(
        kinds(&diff),
        vec![
            "add.txt Added",
            "drop.txt Deleted",
            "edit.txt Modified",
            "moved/me.txt Renamed<-move/me.txt",
            "new-empty Added",
            "old-empty Deleted",
            "was-file TypeChanged",
            "was-file/inside.txt Added",
        ]
    );
    let edit = entry(&diff, "edit.txt");
    assert!(edit.content_available && !edit.binary);
    assert_eq!(
        text_of(edit.line_diff.as_ref().unwrap()),
        vec![" one", "-two", "+2", " three"]
    );
    let hunk = &edit.line_diff.as_ref().unwrap().hunks[0];
    assert_eq!(
        (
            hunk.old_start,
            hunk.old_lines,
            hunk.new_start,
            hunk.new_lines
        ),
        (1, 3, 1, 3)
    );
    // A pure rename has nothing to show line by line.
    let moved = entry(&diff, "moved/me.txt");
    assert!(moved.line_diff.as_ref().unwrap().hunks.is_empty());
    // Directories carry no content.
    assert_eq!(entry(&diff, "new-empty").unavailable, Some("notAFile"));
    assert_eq!(diff.counts.renamed, 1);
    // The first commit against nothing: all added.
    let first = w.diff(None, a);
    assert_eq!(first.from.kind, "empty");
    assert_eq!(first.counts.added, 5);
}

#[test]
fn identical_commits_compare_nothing() {
    let w = World::new("diff-identical");
    write(&w.p("a.txt"), "a");
    let a = w.commit("a");
    let b = w.commit("b, same tree");
    let diff = w.diff(Some(a), b);
    assert!(diff.identical);
    assert!(diff.entries.is_empty());
}

#[test]
fn binary_files_get_no_line_diff_and_unstored_ones_say_so() {
    let w = World::with_limit("diff-binary", 1024);
    write(&w.p("image.bin"), [0u8, 1, 2, 3]);
    write(&w.p("big.log"), "x".repeat(5000));
    let a = w.commit("a");
    write(&w.p("image.bin"), [0u8, 9, 9, 9]);
    write(&w.p("big.log"), "y".repeat(5000));
    let b = w.commit("b");
    let diff = w.diff(Some(a), b);
    let image = entry(&diff, "image.bin");
    assert!(image.binary && image.content_available);
    assert_eq!(image.line_diff_skipped, Some("binary"));
    assert!(image.line_diff.is_none());
    let big = entry(&diff, "big.log");
    assert!(!big.content_available);
    assert_eq!(big.unavailable, Some("notStored"));
    assert!(big.line_diff.is_none());
    assert_eq!(big.new.as_ref().unwrap().size, Some(5000));
    // Its current bytes are on disk -- and are not taken for the historical ones.
    assert!(w.p("big.log").exists());
}

#[test]
fn head_to_workspace_includes_unsaved_documents_and_touches_nothing() {
    let w = World::new("diff-workspace");
    write(&w.p("foo.txt"), "A\n");
    write(&w.p("bar.txt"), "bar\n");
    w.commit("head");
    // On disk bar changes; in the editor foo is dirty with B.
    write(&w.p("bar.txt"), "bar, saved\n");
    let before = std::fs::read(w.p("foo.txt")).unwrap();
    let diff = w.workspace(vec![OverlayInput {
        path: clean_path_str(w.p("foo.txt")),
        bytes: Arc::new(b"B\n".to_vec()),
        encoding: "utf8".into(),
        line_ending: "lf".into(),
        version: 2,
    }]);
    assert_eq!(diff.to.kind, "workspace");
    assert_eq!(kinds(&diff), vec!["bar.txt Modified", "foo.txt Modified"]);
    assert_eq!(
        text_of(entry(&diff, "foo.txt").line_diff.as_ref().unwrap()),
        vec!["-A", "+B"]
    );
    assert_eq!(
        text_of(entry(&diff, "bar.txt").line_diff.as_ref().unwrap()),
        vec!["-bar", "+bar, saved"]
    );
    // Nothing saved.
    assert_eq!(std::fs::read(w.p("foo.txt")).unwrap(), before);
    // A clean workspace: identical, nothing compared.
    let clean = World::new("diff-workspace-clean");
    write(&clean.p("a.txt"), "a");
    clean.commit("a");
    assert!(clean.workspace(vec![]).identical);
}

#[test]
fn a_workspace_file_that_changes_after_the_snapshot_is_not_shown_as_its_content() {
    let w = World::new("diff-changed-after");
    write(&w.p("a.txt"), "one\n");
    w.commit("a");
    write(&w.p("a.txt"), "two\n");
    let cancel = AtomicBool::new(false);
    let path = w.p("a.txt");
    // It changes between the scan and the diff reading it.
    let (_, diff) = {
        let snap_and_diff = w.engine.diff_workspace(
            &w.repo,
            &SnapshotRequest::default(),
            &Control {
                cancel: &cancel,
                progress: &|p| {
                    if p.phase == "overlays" {
                        std::fs::write(&path, "three\n").unwrap();
                    }
                },
            },
            None,
            &DiffOptions::default(),
        );
        snap_and_diff.unwrap()
    };
    let a = entry(&diff, "a.txt");
    assert!(!a.content_available);
    assert_eq!(a.unavailable, Some("changedOnDisk"));
}

// --- LH-5.1: a linear-space diff with a deadline -------------------------------------------

/// Counts bytes handed out and handed back, so a test can say what a diff cost rather than
/// guess. Installed for the whole binary; every test in this file allocates through it, which
/// is fine because only the measuring ones read it.
struct Counting;

static LIVE: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);
static PEAK: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(0);

// SAFETY: every method forwards to the system allocator with the same arguments, and only adds
// bookkeeping that does not touch the allocation itself.
unsafe impl std::alloc::GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
        let live = LIVE.fetch_add(layout.size() as i64, Ordering::Relaxed) + layout.size() as i64;
        PEAK.fetch_max(live, Ordering::Relaxed);
        // SAFETY: the caller's contract for `alloc`, forwarded unchanged.
        unsafe { std::alloc::System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
        LIVE.fetch_sub(layout.size() as i64, Ordering::Relaxed);
        // SAFETY: the caller's contract for `dealloc`, forwarded unchanged.
        unsafe { std::alloc::System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Runs `work` and returns what it cost at its peak, in bytes above where it started.
fn peak_bytes<T>(work: impl FnOnce() -> T) -> (T, i64) {
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let out = work();
    (out, PEAK.load(Ordering::Relaxed) - before)
}

/// The bug this flow is about: the old implementation kept one frontier vector *per round*, so
/// two unrelated files cost O(d²) memory and the UI stopped while it happened.
#[test]
fn two_unrelated_large_files_diff_quickly_and_in_bounded_space() {
    let old: String = (0..10_000).map(|n| format!("left line {n}\n")).collect();
    let new: String = (0..10_000).map(|n| format!("right line {n}\n")).collect();

    let started = std::time::Instant::now();
    let (diff, peak) = peak_bytes(|| line_diff(old.as_bytes(), new.as_bytes(), 3));
    let took = started.elapsed();

    // Well inside the deadline, with the slack a loaded CI machine needs.
    assert!(took.as_millis() < 4_000, "took {took:?}");
    // The answer itself is tens of thousands of lines, so the bound is about the *search*: a
    // few megabytes, not the hundreds the quadratic frontier used.
    // Measured at about 3.0 MB while this was written, nearly all of it the two line vectors
    // and the answer. The bound is four times that -- loose enough for allocator differences,
    // tight enough to fail if the search ever goes quadratic again: the old implementation kept
    // one 64 KB frontier per round for up to 4,000 rounds, which is 256 MB.
    assert!(peak < 12 * 1024 * 1024, "peak was {peak} bytes");
    // Correct, if not minimal: every old line gone and every new line present.
    let lines = text_of(&diff);
    assert!(lines.iter().any(|line| line.starts_with("-left line 0")));
    assert!(lines.iter().any(|line| line.starts_with("+right line 0")));
    assert!(
        apply_hunks(
            old.as_bytes(),
            new.as_bytes(),
            &(0..diff.hunks.len()).collect::<Vec<_>>(),
            3,
        )
        .unwrap()
            == new.as_bytes(),
        "applying every hunk gives the new text",
    );
}

/// The deadline is what the fallback hangs on, so the test has to be a pair the diff *would*
/// have taken apart: 4,000 lines with eight changes among them, which is eight hunks given
/// time and one replacement without. The old `MAX_EDIT_DISTANCE` cap gave the same answer,
/// reached by finishing a bounded search instead of by the clock.
#[test]
fn a_pair_that_cannot_be_diffed_in_time_becomes_one_replacement() {
    let old: String = (0..4_000).map(|n| format!("line {n}\n")).collect();
    let new: String = (0..4_000)
        .map(|n| {
            if n % 500 == 0 {
                format!("changed {n}\n")
            } else {
                format!("line {n}\n")
            }
        })
        .collect();

    // Given its usual quarter of a second, the eight changes are eight hunks.
    let full = line_diff(old.as_bytes(), new.as_bytes(), 3);
    assert_eq!(full.hunks.len(), 8, "{:?}", full.hunks.len());

    // Given a deadline no search can meet, one replacement -- still a correct diff.
    let rushed = line_diff_within(
        old.as_bytes(),
        new.as_bytes(),
        3,
        std::time::Duration::from_nanos(1),
    );
    assert_eq!(rushed.hunks.len(), 1, "{:?}", rushed.hunks.len());
    // Everything from the first change to the last, in one piece. Not quite the whole file:
    // `similar` trims the common ends before it looks at the clock, so the lines before the
    // first change and after the last are still context.
    let hunk = &rushed.hunks[0];
    assert_eq!(hunk.old_lines, hunk.new_lines);
    assert!(hunk.old_lines > 3_000, "{} lines", hunk.old_lines);
    // Still a correct diff: applying every hunk gives the new text. Note that `apply_hunks`
    // recomputes the script itself at the default deadline, so it is the eight hunks of
    // `full` that it is numbering here, not the one of `rushed` -- a hunk number only means
    // something next to the deadline the diff that produced it ran under.
    assert_eq!(
        apply_hunks(
            old.as_bytes(),
            new.as_bytes(),
            &(0..full.hunks.len()).collect::<Vec<_>>(),
            3,
        )
        .unwrap(),
        new.as_bytes(),
    );
}

/// Myers and Patience are not the same diff, and which one this crate uses is part of its
/// output. Found by brute force over every pair of line sequences up to five lines from a
/// three-letter alphabet: 17,676 of the 131,769 pairs get different hunks, and this is the
/// shortest of them. Pinned so swapping the algorithm cannot be a silent change -- Patience
/// may be worth offering one day, but as an option and not as a surprise.
#[test]
fn the_algorithm_is_myers_and_its_hunk_shapes_are_the_contract() {
    let diff = line_diff(b"b\na\n", b"a\na\nb\n", 0);
    let shape: Vec<(u32, u32, u32, u32)> = diff
        .hunks
        .iter()
        .map(|hunk| {
            (
                hunk.old_start,
                hunk.old_lines,
                hunk.new_start,
                hunk.new_lines,
            )
        })
        .collect();
    // Myers deletes the leading `b`, then adds `a` and `b` at the end. Patience instead adds
    // two lines at the front and deletes the trailing `a`: the same text, different hunks, and
    // a different thing to stage.
    assert_eq!(shape, [(1, 1, 0, 0), (2, 0, 2, 2)], "{:?}", diff.hunks);
    assert_eq!(
        apply_hunks(b"b\na\n", b"a\na\nb\n", &[0, 1], 0).unwrap(),
        b"a\na\nb\n",
    );
}

/// A file with one changed line in the middle is cheap however long it is: `similar` trims the
/// common ends itself, which is why this crate does not.
#[test]
fn one_changed_line_in_a_long_file_is_still_one_hunk() {
    let make = |at: usize, text: &str| -> String {
        (0..50_000)
            .map(|n| {
                if n == at {
                    format!("{text}\n")
                } else {
                    format!("line {n}\n")
                }
            })
            .collect()
    };
    let old = make(25_000, "line 25000");
    let new = make(25_000, "changed");

    let started = std::time::Instant::now();
    let (diff, _) = peak_bytes(|| line_diff(old.as_bytes(), new.as_bytes(), 3));
    assert!(
        started.elapsed().as_millis() < 2_000,
        "the common ends cost nothing"
    );
    assert_eq!(diff.hunks.len(), 1);
    assert_eq!(
        diff.hunks[0].old_lines, 7,
        "three lines of context each side"
    );
}

/// `DiffOptions::deadline_ms` reaches the diff, so a caller that wants an answer sooner than a
/// quarter of a second gets one -- with a coarser diff, which is the trade it asked for.
#[test]
fn a_tightened_deadline_reaches_the_diff() {
    let w = World::new("lh51-deadline-option");
    let old: String = (0..4_000).map(|n| format!("line {n}\n")).collect();
    let new: String = (0..4_000)
        .map(|n| {
            if n % 500 == 0 {
                format!("changed {n}\n")
            } else {
                format!("line {n}\n")
            }
        })
        .collect();
    std::fs::write(w.p("long.txt"), &old).unwrap();
    let first = w.commit("first");
    std::fs::write(w.p("long.txt"), &new).unwrap();
    let second = w.commit("second");

    let patient = w.diff_with(Some(first), second, &DiffOptions::default());
    assert_eq!(
        entry(&patient, "long.txt")
            .line_diff
            .as_ref()
            .unwrap()
            .hunks
            .len(),
        8,
    );

    let hurried = w.diff_with(
        Some(first),
        second,
        &DiffOptions {
            deadline_ms: 0,
            ..Default::default()
        },
    );
    assert_eq!(
        entry(&hurried, "long.txt")
            .line_diff
            .as_ref()
            .unwrap()
            .hunks
            .len(),
        1,
        "a zero deadline is one replacement, not eight hunks",
    );
}
