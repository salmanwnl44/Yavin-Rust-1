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

/// LH-5.3: a source file in a legacy single-byte encoding is text, and gets real hunks.
///
/// This is the behaviour the old `is_binary` got wrong. `caf\xe9` is Latin-1; it is not valid
/// UTF-8, so the old test "can this be read as UTF-8?" called the whole file binary and Yavin
/// showed "binary file" for a file the editor was displaying perfectly well.
#[test]
fn a_latin_1_source_file_is_text_and_gets_hunks() {
    let w = World::new("diff-latin1");
    // Three lines, the middle one holding bytes no UTF-8 decoder will accept.
    let old = b"fn main() {\n    // caf\xe9 au lait\n}\n";
    write(&w.p("src.rs"), old);
    let a = w.commit("a");
    let new = b"fn main() {\n    // th\xe9 au citron\n}\n";
    write(&w.p("src.rs"), new);
    let b = w.commit("b");

    let diff = w.diff(Some(a), b);
    let file = entry(&diff, "src.rs");
    assert!(!file.binary, "a Latin-1 file is not binary");
    assert_eq!(file.line_diff_skipped, None);
    assert_eq!(
        file.encoding, None,
        "its bytes were diffed as they are, so there is no encoding to report"
    );
    let line_diff = file.line_diff.as_ref().unwrap();
    assert_eq!(line_diff.hunks.len(), 1, "one changed line, one hunk");
    // The text is decoded lossily for display only -- the diff itself was over bytes, which is
    // why exactly one line changed rather than the whole file.
    let shown = text_of(line_diff).join("");
    assert!(
        shown.contains("au citron") && shown.contains("au lait"),
        "both sides of the change are shown: {shown}"
    );
    // One line replaced and not the file: the counts are what say so. `old_lines` covers the
    // hunk's context as well, which for a three-line file is the whole of it, so the claim is
    // made with the addition and deletion counts instead.
    assert_eq!(
        (line_diff.additions, line_diff.deletions),
        (1, 1),
        "exactly one line changed; a byte-blind diff would have replaced all three"
    );
}

/// UTF-16 with a mark is diffable; without one it stays binary, and says which.
#[test]
fn utf16_diffs_with_a_mark_and_is_binary_without_one() {
    let w = World::new("diff-utf16");
    let utf16 = |text: &str, le: bool| {
        let mut out: Vec<u8> = if le {
            vec![0xff, 0xfe]
        } else {
            vec![0xfe, 0xff]
        };
        for unit in text.encode_utf16() {
            out.extend_from_slice(&if le {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            });
        }
        out
    };
    write(&w.p("marked.ps1"), utf16("Write-Host one\ntwo\n", true));
    write(&w.p("big.ps1"), utf16("Write-Host one\ntwo\n", false));
    // No mark: the same text, and indistinguishable from a binary file by its bytes alone.
    write(&w.p("bare.ps1"), &utf16("Write-Host one\ntwo\n", true)[2..]);
    let a = w.commit("a");
    write(&w.p("marked.ps1"), utf16("Write-Host ONE\ntwo\n", true));
    write(&w.p("big.ps1"), utf16("Write-Host ONE\ntwo\n", false));
    write(&w.p("bare.ps1"), &utf16("Write-Host ONE\ntwo\n", true)[2..]);
    let b = w.commit("b");

    let diff = w.diff(Some(a), b);
    for (path, encoding) in [("marked.ps1", "utf-16le"), ("big.ps1", "utf-16be")] {
        let file = entry(&diff, path);
        assert!(!file.binary, "{path} has a mark and is text");
        assert_eq!(file.encoding, Some(encoding), "{path}");
        let line_diff = file.line_diff.as_ref().unwrap();
        assert_eq!(line_diff.hunks.len(), 1, "{path}: one changed line");
        assert_eq!(
            (line_diff.additions, line_diff.deletions),
            (1, 1),
            "{path}: the second line is unchanged, so one line changed, not two"
        );
        assert!(
            text_of(line_diff).join("").contains("Write-Host ONE"),
            "{path}: the new text is shown"
        );
    }
    let bare = entry(&diff, "bare.ps1");
    assert!(bare.binary, "UTF-16 without a mark is not guessed at");
    assert_eq!(bare.line_diff_skipped, Some("binary"));
    assert_eq!(bare.encoding, None);
}

/// A UTF-16 file that is added, or deleted, has only one side -- and the other side must not
/// crash the diff.
///
/// The shape is decided by the side that exists, and both sides are then decoded. The absent one
/// arrives as an empty slice, so stripping a two-byte mark from it without checking it is there
/// panics: adding a UTF-16 file to the repository would have taken the whole diff down. Found by
/// review rather than by the tests above, which is why this one exists.
#[test]
fn an_added_or_deleted_utf16_file_has_one_side_and_does_not_panic() {
    let w = World::new("diff-utf16-onesided");
    let utf16le = |text: &str| {
        let mut out: Vec<u8> = vec![0xff, 0xfe];
        for unit in text.encode_utf16() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out
    };
    write(&w.p("kept.txt"), "unchanged\n");
    write(&w.p("goes.ps1"), utf16le("Write-Host gone\n"));
    let a = w.commit("a");
    std::fs::remove_file(w.p("goes.ps1")).unwrap();
    write(&w.p("comes.ps1"), utf16le("Write-Host new\nand more\n"));
    let b = w.commit("b");

    let diff = w.diff(Some(a), b);

    // Added: every line is an addition, and the encoding is reported.
    let added = entry(&diff, "comes.ps1");
    assert!(!added.binary, "an added UTF-16 file is text");
    assert_eq!(added.encoding, Some("utf-16le"));
    let line_diff = added.line_diff.as_ref().unwrap();
    assert_eq!(
        (line_diff.additions, line_diff.deletions),
        (2, 0),
        "two lines added, nothing deleted"
    );

    // Deleted: the mirror image.
    let gone = entry(&diff, "goes.ps1");
    assert!(!gone.binary, "a deleted UTF-16 file is text");
    assert_eq!(gone.encoding, Some("utf-16le"));
    let line_diff = gone.line_diff.as_ref().unwrap();
    assert_eq!((line_diff.additions, line_diff.deletions), (0, 1));
}

/// A file whose two sides are not the same kind of thing has no line diff worth showing.
///
/// Diffing a decoded side against a raw one, or text against binary, gives a hunk for every line:
/// technically a diff, and no use to anybody. The stricter of the two answers wins, which is what
/// lets the entry say "binary" rather than show that.
#[test]
fn a_file_that_changes_kind_between_the_two_sides_is_binary() {
    let w = World::new("diff-mixed");
    let utf16le = |text: &str| {
        let mut out: Vec<u8> = vec![0xff, 0xfe];
        for unit in text.encode_utf16() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out
    };
    // Text that becomes binary, binary that becomes text, and UTF-8 that becomes UTF-16.
    write(&w.p("was_text.dat"), b"one\ntwo\n");
    write(&w.p("was_binary.dat"), b"one\0two\n");
    write(&w.p("recoded.ps1"), b"one\ntwo\n");
    let a = w.commit("a");
    write(&w.p("was_text.dat"), b"one\0two\n");
    write(&w.p("was_binary.dat"), b"one\ntwo\n");
    write(&w.p("recoded.ps1"), utf16le("one\ntwo\n"));
    let b = w.commit("b");

    let diff = w.diff(Some(a), b);
    for path in ["was_text.dat", "was_binary.dat", "recoded.ps1"] {
        let file = entry(&diff, path);
        assert!(
            file.binary,
            "{path}: the two sides disagree, so there is no line diff to show"
        );
        assert_eq!(file.line_diff_skipped, Some("binary"), "{path}");
        assert!(file.line_diff.is_none(), "{path}");
        assert_eq!(
            file.encoding, None,
            "{path}: nothing was decoded, so there is no encoding to name"
        );
    }
}

/// A file that is genuinely binary still is -- the point of LH-5.3 is to stop calling text binary,
/// not to start calling binary text.
#[test]
fn a_nul_byte_and_a_crowd_of_controls_are_both_still_binary() {
    let w = World::new("diff-still-binary");
    write(&w.p("nul.bin"), b"text\0more\n");
    write(&w.p("controls.bin"), vec![0x01u8; 40]);
    let a = w.commit("a");
    write(&w.p("nul.bin"), b"text\0other\n");
    write(&w.p("controls.bin"), vec![0x02u8; 40]);
    let b = w.commit("b");

    let diff = w.diff(Some(a), b);
    for path in ["nul.bin", "controls.bin"] {
        let file = entry(&diff, path);
        assert!(file.binary, "{path}");
        assert_eq!(file.line_diff_skipped, Some("binary"), "{path}");
        assert!(file.line_diff.is_none(), "{path}");
    }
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
///
/// The counter is process-wide and the test harness runs tests in parallel, so other tests'
/// allocations land in this number too. That makes it useful only where the thing being
/// measured is megabytes and the noise is kilobytes -- which is the case it exists for. A test
/// wanting an exact figure should assert on `DiffResult::bytes_read` instead, which is counted
/// by the diff itself and does not care what else is running.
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

// --- LH-5.2: the limits are consulted before anything is read ------------------------------

/// The bug: every limit was checked *after* the content was read, so a 5 MiB file was loaded
/// into memory, measured, and then reported as too large to diff. The sizes were already on the
/// tree entries and in the segment headers the whole time.
#[test]
fn a_file_over_the_size_limit_costs_no_read() {
    let w = World::new("lh52-too-large");
    let big: String = (0..8_000).map(|n| format!("line {n}\n")).collect();
    assert!(big.len() > 64 * 1024, "{} bytes", big.len());
    std::fs::write(w.p("big.txt"), "small\n").unwrap();
    let first = w.commit("small");
    std::fs::write(w.p("big.txt"), &big).unwrap();
    let second = w.commit("big");

    let options = DiffOptions {
        max_file_bytes: 64 * 1024,
        ..Default::default()
    };
    let diff = w.diff_with(Some(first), second, &options);

    let big_entry = entry(&diff, "big.txt");
    assert_eq!(big_entry.line_diff_skipped, Some("tooLarge"));
    assert!(big_entry.line_diff.is_none());
    // Exact, and immune to whatever else the harness is running: the diff counts this itself.
    assert_eq!(diff.bytes_read, 0, "nothing was read");
}

/// Once the budget is spent the rest of the files are reported as over budget, and the bytes
/// actually read stay inside it.
#[test]
fn the_budget_stops_the_reading_and_the_diff_says_so() {
    let w = World::new("lh52-budget");
    let text =
        |mark: &str| -> String { (0..2_000).map(|n| format!("{mark} line {n}\n")).collect() };
    let (before, after) = (text("old"), text("new"));
    let each = before.len() as u64;
    for n in 0..12 {
        std::fs::write(w.p(&format!("f{n}.txt")), &before).unwrap();
    }
    let first = w.commit("before");
    for n in 0..12 {
        std::fs::write(w.p(&format!("f{n}.txt")), &after).unwrap();
    }
    let second = w.commit("after");

    // Room for about three files' worth of both sides.
    let budget = each * 6;
    let options = DiffOptions {
        budget_bytes: budget,
        ..Default::default()
    };
    let diff = w.diff_with(Some(first), second, &options);

    assert_eq!(diff.entries.len(), 12);
    assert_eq!(diff.counts.modified, 12, "every change is still counted");
    let diffed = diff
        .entries
        .iter()
        .filter(|e| e.line_diff.is_some())
        .count();
    let over = diff
        .entries
        .iter()
        .filter(|e| e.line_diff_skipped == Some("budget"))
        .count();
    assert!(diffed > 0 && diffed < 12, "{diffed} of 12 were diffed");
    assert_eq!(diffed + over, 12, "the rest say why: {over} over budget");
    assert!(
        diff.bytes_read <= budget,
        "{} read against a budget of {budget}",
        diff.bytes_read,
    );
    // And it is the real bill, not a zero: both sides of every file that was diffed. Each file
    // is `each` bytes on both sides, so this is exact.
    assert_eq!(
        diff.bytes_read,
        diffed as u64 * 2 * each,
        "{diffed} files at {each} bytes a side",
    );
}

/// A change set larger than `max_entries` reports the first N and admits there are more --
/// `counts` still describes all of them, so the panel can say "showing the first N of M".
#[test]
fn too_many_changes_are_truncated_and_the_counts_stay_whole() {
    let w = World::new("lh52-max-entries");
    for n in 0..30 {
        std::fs::write(w.p(&format!("f{n}.txt")), "one\n").unwrap();
    }
    let first = w.commit("one");
    for n in 0..30 {
        std::fs::write(w.p(&format!("f{n}.txt")), "two\n").unwrap();
    }
    let second = w.commit("two");

    let whole = w.diff_with(Some(first), second, &DiffOptions::default());
    assert_eq!(whole.entries.len(), 30);
    assert!(!whole.truncated);

    let capped = w.diff_with(
        Some(first),
        second,
        &DiffOptions {
            max_entries: 5,
            ..Default::default()
        },
    );
    assert_eq!(capped.entries.len(), 5);
    assert!(capped.truncated, "it says there are more");
    assert_eq!(capped.counts.modified, 30, "and how many more");
}

/// The workspace's disk fallback stats first and reads a bounded amount anyway, so a file that
/// is over the limit -- or that grew past it between the stat and the read -- is reported
/// rather than loaded.
#[test]
fn the_disk_fallback_does_not_read_a_file_over_the_limit() {
    let w = World::new("lh52-disk-fallback");
    let path = w.p("a.txt");
    std::fs::write(&path, "one\n").unwrap();
    w.commit("one");
    std::fs::write(&path, "two\n").unwrap();

    let big: String = (0..8_000).map(|n| format!("grown {n}\n")).collect();
    let cancel = AtomicBool::new(false);
    let options = DiffOptions {
        max_file_bytes: 64 * 1024,
        ..Default::default()
    };
    // The file grows after the scan hashed it, so the store has no blob for what is on disk now
    // and the fallback is what answers.
    let (_, diff) = w
        .engine
        .diff_workspace(
            &w.repo,
            &SnapshotRequest::default(),
            &Control {
                cancel: &cancel,
                progress: &|p| {
                    if p.phase == "overlays" {
                        std::fs::write(&path, &big).unwrap();
                    }
                },
            },
            None,
            &options,
        )
        .unwrap();

    let a = entry(&diff, "a.txt");
    assert!(!a.content_available);
    assert_eq!(a.unavailable, Some("tooLarge"), "{:?}", a.unavailable);
    assert_eq!(diff.bytes_read, 0, "the grown file was never read");
}

/// The size boundary itself: a file of exactly `max_file_bytes` is inside the limit and is
/// diffed, and one byte more is not. Off by one here is the difference between a limit and a
/// limit minus one, which nobody would notice until a file sat exactly on it.
#[test]
fn a_file_of_exactly_the_limit_still_reads() {
    let w = World::new("lh52-boundary");
    // 16 bytes a line, so an exact size is easy to hit.
    let line = "0123456789abcde\n";
    let limit = 4_096u64;
    let exact: String = line.repeat(limit as usize / line.len());
    assert_eq!(exact.len() as u64, limit);
    let over = format!("{exact}{line}");

    std::fs::write(w.p("exact.txt"), "small\n").unwrap();
    std::fs::write(w.p("over.txt"), "small\n").unwrap();
    let first = w.commit("small");
    std::fs::write(w.p("exact.txt"), &exact).unwrap();
    std::fs::write(w.p("over.txt"), &over).unwrap();
    let second = w.commit("grown");

    let diff = w.diff_with(
        Some(first),
        second,
        &DiffOptions {
            max_file_bytes: limit,
            ..Default::default()
        },
    );
    assert!(
        entry(&diff, "exact.txt").line_diff.is_some(),
        "exactly the limit is inside it: {:?}",
        entry(&diff, "exact.txt").line_diff_skipped,
    );
    assert_eq!(entry(&diff, "over.txt").line_diff_skipped, Some("tooLarge"));
}

/// An unsaved document over the limit is reported from *its* size, not from the size of the
/// file still on disk. The two differ by definition -- that is what unsaved means -- and
/// reading the overlay to find out would be the bug this flow is about.
#[test]
fn an_oversized_unsaved_document_is_judged_by_its_own_size() {
    let w = World::new("lh52-overlay-size");
    std::fs::write(w.p("a.txt"), "small on disk\n").unwrap();
    w.commit("small");

    let big: String = (0..1_000).map(|n| format!("unsaved line {n}\n")).collect();
    assert!(big.len() > 4_096, "{} bytes", big.len());
    let cancel = AtomicBool::new(false);
    let (_, diff) = w
        .engine
        .diff_workspace(
            &w.repo,
            &SnapshotRequest {
                overlays: vec![OverlayInput {
                    path: clean_path_str(w.p("a.txt")),
                    bytes: Arc::new(big.clone().into_bytes()),
                    encoding: "utf8".into(),
                    line_ending: "lf".into(),
                    version: 2,
                }],
                ..Default::default()
            },
            &Control {
                cancel: &cancel,
                progress: &|_| {},
            },
            None,
            &DiffOptions {
                max_file_bytes: 4_096,
                ..Default::default()
            },
        )
        .unwrap();

    let a = entry(&diff, "a.txt");
    assert_eq!(a.line_diff_skipped, Some("tooLarge"), "{:?}", a.unavailable);
    assert_eq!(diff.bytes_read, 0, "the overlay was never handed over");
}

/// A side that is not there costs nothing, so an added or deleted file is still diffed. The
/// gate reads sizes from both sides, and "no side" has to mean zero rather than "unknown, so
/// assume the worst" -- otherwise every new file in history would be reported as too large.
#[test]
fn an_added_or_deleted_file_is_still_diffed() {
    let w = World::new("lh52-one-sided");
    std::fs::write(w.p("goes.txt"), "a\nb\n").unwrap();
    let first = w.commit("one file");
    std::fs::remove_file(w.p("goes.txt")).unwrap();
    std::fs::write(w.p("arrives.txt"), "c\nd\n").unwrap();
    let second = w.commit("swapped");

    let diff = w.diff_with(Some(first), second, &DiffOptions::default());
    let arrived = entry(&diff, "arrives.txt");
    assert_eq!(arrived.line_diff_skipped, None, "{:?}", arrived.unavailable);
    assert_eq!(arrived.line_diff.as_ref().unwrap().hunks.len(), 1);
    let gone = entry(&diff, "goes.txt");
    assert_eq!(gone.line_diff_skipped, None, "{:?}", gone.unavailable);
    assert_eq!(gone.line_diff.as_ref().unwrap().hunks.len(), 1);
}

/// The disk fallback at the boundary: a file of exactly `max_file_bytes`, in a diff that never
/// persisted its blob, is read from disk and diffed. This is the path with its own bounded
/// read, so it has its own boundary.
#[test]
fn the_disk_fallback_reads_a_file_of_exactly_the_limit() {
    let w = World::new("lh52-fallback-boundary");
    let line = "0123456789abcde\n";
    let limit = 4_096u64;
    let exact: String = line.repeat(limit as usize / line.len());
    assert_eq!(exact.len() as u64, limit);

    std::fs::write(w.p("a.txt"), "small\n").unwrap();
    let first = w.commit("small");
    std::fs::write(w.p("a.txt"), &exact).unwrap();

    // `workspace` does not persist, so the store has no blob for what is on disk and the
    // fallback is what answers -- with the bytes hashing to exactly what the scan recorded.
    let cancel = AtomicBool::new(false);
    let (_, diff) = w
        .engine
        .diff_workspace(
            &w.repo,
            &SnapshotRequest::default(),
            &Control {
                cancel: &cancel,
                progress: &|_| {},
            },
            Some(first),
            &DiffOptions {
                max_file_bytes: limit,
                ..Default::default()
            },
        )
        .unwrap();

    let a = entry(&diff, "a.txt");
    assert!(a.content_available, "{:?}", a.unavailable);
    assert_eq!(a.line_diff_skipped, None);
    assert!(a.line_diff.is_some());
    assert_eq!(diff.bytes_read, limit + "small\n".len() as u64);
}

/// A file the store deliberately did not keep says so, even when it is also over the diff's
/// size limit. "We never kept this" and "this is too big to diff" are different facts, and the
/// first is the one that explains why there is nothing to show -- it costs no read to say it,
/// so the size gate must not answer in its place.
#[test]
fn an_unstored_file_over_the_limit_still_says_not_stored() {
    let w = World::with_limit("lh52-unstored-reason", 1_024);
    write(&w.p("keep.txt"), "a\n");
    let a = w.commit("a");
    // Over the store's blob limit, so it is hashed and not kept -- and over the diff's file
    // limit as well, which is the combination that used to lose the reason.
    write(&w.p("huge.log"), "y".repeat(8_192));
    write(&w.p("keep.txt"), "b\n");
    let b = w.commit("b");

    let diff = w.diff_with(
        Some(a),
        b,
        &DiffOptions {
            max_file_bytes: 2_048,
            ..Default::default()
        },
    );
    let huge = entry(&diff, "huge.log");
    assert!(!huge.content_available);
    assert_eq!(huge.unavailable, Some("notStored"), "the reason survives");
    assert_eq!(huge.line_diff_skipped, Some("tooLarge"), "and the size too");
    assert!(huge.line_diff.is_none());
    // The small sibling is still diffed, so the gate did not spill over onto it.
    assert!(entry(&diff, "keep.txt").line_diff.is_some());

    // And the same against the workspace, which is the side a person actually looks at. Here
    // the file is still on disk, so a gate that fell back to its size on disk would report
    // "tooLarge" and lose the reason.
    let cancel = AtomicBool::new(false);
    let (_, live) = w
        .engine
        .diff_workspace(
            &w.repo,
            &SnapshotRequest::default(),
            &Control {
                cancel: &cancel,
                progress: &|_| {},
            },
            Some(a),
            &DiffOptions {
                max_file_bytes: 2_048,
                ..Default::default()
            },
        )
        .unwrap();
    let huge = entry(&live, "huge.log");
    assert_eq!(
        huge.unavailable,
        Some("notStored"),
        "{:?}",
        huge.unavailable
    );
}

/// LH-5.4: the search `apply_hunks` runs is given the same budget as the one that produced the
/// hunk numbers, so "hunk 1" means the same lines in both.
///
/// Measured, not assumed. For a file whose ends differ and whose 4,000-line middle is shared:
///
/// | budget | hunks | additions | deletions |
/// |---|---|---|---|
/// | 30 s | 2 | 2 | 2 |
/// | none | 1 | 4,002 | 4,002 |
///
/// So staging "hunk 0" against a rushed script would replace four thousand lines where the diff
/// the user clicked on offered to replace one. That is the bug, and it is not hypothetical: a
/// 20,000-line file with scattered changes gives 40 hunks thoroughly and 1 rushed, so most hunk
/// numbers would not even be in range.
#[test]
fn the_second_search_is_given_the_same_budget_as_the_first() {
    let middle: String = (0..4_000u32).map(|i| format!("mid {i}\n")).collect();
    let old = format!("head-old\n{middle}tail-old\n").into_bytes();
    let new = format!("head-new\n{middle}tail-new\n").into_bytes();

    let generous = std::time::Duration::from_secs(30);
    let thorough = line_diff_within(&old, &new, 3, generous);
    assert_eq!(thorough.hunks.len(), 2, "one change at each end");
    assert_eq!((thorough.additions, thorough.deletions), (2, 2));

    // The property staging depends on: every hunk of a diff, applied at that diff's budget,
    // reproduces the new side exactly, and none of them leaves the old side.
    let all: Vec<usize> = (0..thorough.hunks.len()).collect();
    assert_eq!(
        apply_hunks_within(&old, &new, &all, 3, generous).unwrap(),
        new
    );
    assert_eq!(
        apply_hunks_within(&old, &new, &[], 3, generous).unwrap(),
        old
    );

    // One hunk at a time, which is what partial staging actually does: hunk 0 changes the head
    // and leaves the tail, hunk 1 the reverse. Both are one line, because the budget agrees.
    let head_only = apply_hunks_within(&old, &new, &[0], 3, generous).unwrap();
    assert!(head_only.starts_with(b"head-new\n") && head_only.ends_with(b"tail-old\n"));
    let tail_only = apply_hunks_within(&old, &new, &[1], 3, generous).unwrap();
    assert!(tail_only.starts_with(b"head-old\n") && tail_only.ends_with(b"tail-new\n"));

    // And the disagreement the budget prevents, stated outright: at no budget at all the same two
    // sides give one hunk of four thousand lines.
    let rushed = line_diff_within(&old, &new, 3, std::time::Duration::ZERO);
    assert_eq!(rushed.hunks.len(), 1, "rushed: one hunk, not two");
    assert!(
        rushed.additions > 4_000,
        "rushed: the whole middle is reported as replaced, not one line each end (+{})",
        rushed.additions
    );
    // So hunk 1 does not exist against the rushed script -- the error a mismatched budget turns
    // into, when it is lucky enough to error rather than stage the wrong bytes.
    assert!(
        apply_hunks_within(&old, &new, &[1], 3, std::time::Duration::ZERO).is_err(),
        "a hunk number from the thorough diff is out of range against the rushed one"
    );
}

/// And the count: one line diff is one search, and applying its hunks is one more. Not more.
#[test]
fn a_line_diff_costs_one_search_and_applying_its_hunks_costs_one() {
    let old = b"one\ntwo\nthree\n";
    let new = b"one\nTWO\nthree\n";

    let before = searches();
    let diff = line_diff(old, new, 3);
    assert_eq!(searches() - before, 1, "a line diff is one search");
    assert_eq!(diff.hunks.len(), 1);

    let before = searches();
    apply_hunks(old, new, &[0], 3).unwrap();
    assert_eq!(
        searches() - before,
        1,
        "applying hunks searches once -- the diff and the staging are separate commands with the \
         user in between, so there is no request for a shared script to live in"
    );
}
