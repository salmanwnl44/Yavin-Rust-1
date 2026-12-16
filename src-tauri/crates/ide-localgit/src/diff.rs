//! Diffs between two states of the workspace (LG-03): commit to commit, or a commit (HEAD by
//! default) to the workspace as the user has it -- disk plus unsaved documents, taken by an
//! LG-02 snapshot, never a second scanner.
//!
//! **Which paths changed** comes from the same tree comparison as status (`status.rs`): whole
//! subtrees with equal ids are skipped, so two identical commits cost nothing, and a change is
//! added, deleted, modified, type-changed or renamed (exactly the same content at another
//! path, paired deterministically; no similarity matching).
//!
//! **What changed in a file** is a line diff in structured hunks (`LineDiff`) -- for text
//! only. A side is *binary* when its first 8 KiB hold a NUL or it is not UTF-8, and binary
//! files get no line diff. A side whose content is not available says why:
//!
//! - `notStored`: over the storage limit when it was recorded; only its hash and size exist.
//!   Its historical content is never read from disk in its place.
//! - `missing`: the store does not have the blob (damage; see `verify`).
//! - `changedOnDisk`: the workspace file changed after the snapshot was taken.
//! - `notAFile`: a directory or a link.
//!
//! Line diffs are bounded: a file over `DiffOptions::max_file_bytes` gets none (`tooLarge`),
//! and once `budget_bytes` of content have been compared the remaining files get none
//! (`budget`) -- their entries are still there.

use crate::error::Result;
use crate::id::{hash_object, ObjectId, ObjectKind};
use crate::object::{EntryKind, FolderId, Stored, Tree, TreeEntry};
use crate::repository::Repository;
use crate::scan::TreeLookup;
use crate::snapshot::ObjectIdText;
use crate::status::{changes, side, ChangeKind, Counts, Side};
use serde::Serialize;
use similar::{capture_diff_slices_deadline, Algorithm, DiffOp};
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How much a diff reads and compares.
#[derive(Clone, Copy, Debug)]
pub struct DiffOptions {
    /// Compute line diffs (otherwise only which paths changed, and how).
    pub line_diffs: bool,
    /// No line diff for a file larger than this on either side.
    pub max_file_bytes: u64,
    /// Stop computing line diffs once this much content has been compared.
    pub budget_bytes: u64,
    /// Unchanged lines around each change.
    pub context: usize,
    /// How long one file's line diff may take before the rest of it is reported as replaced
    /// (LH-5.1). A diff that is correct but not minimal beats a window that stops responding.
    pub deadline_ms: u64,
    /// The most entries one diff reports. Past it the rest are left out and
    /// [`DiffResult::truncated`] says so (LH-5.2) -- a diff that quietly omits changes is worse
    /// than one that admits it.
    pub max_entries: usize,
}

impl DiffOptions {
    pub fn deadline(&self) -> Duration {
        Duration::from_millis(self.deadline_ms)
    }
}

impl Default for DiffOptions {
    fn default() -> Self {
        DiffOptions {
            line_diffs: true,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            budget_bytes: 32 * 1024 * 1024,
            context: 3,
            deadline_ms: DEFAULT_DIFF_DEADLINE_MS,
            max_entries: 10_000,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LineKind {
    Context,
    Addition,
    Deletion,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffLine {
    pub kind: LineKind,
    /// The line without its line ending.
    pub text: String,
    /// 1-based, on the side it exists on.
    pub old_line: Option<u32>,
    pub new_line: Option<u32>,
    /// The file's last line, with no line ending after it.
    pub no_newline: bool,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hunk {
    /// 1-based first line and count on each side (a count of 0 has the line before it).
    pub old_start: u32,
    pub old_lines: u32,
    pub new_start: u32,
    pub new_lines: u32,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LineDiff {
    pub hunks: Vec<Hunk>,
    pub additions: usize,
    pub deletions: usize,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffEntry {
    pub folder_id: String,
    pub path: String,
    /// For a rename: where it was.
    pub old_path: Option<String>,
    pub kind: ChangeKind,
    pub old: Option<Side>,
    pub new: Option<Side>,
    /// Whether both sides' content (where there is a side) could be read.
    pub content_available: bool,
    /// Why not: `notStored`, `missing`, `changedOnDisk`, `notAFile`.
    pub unavailable: Option<&'static str>,
    pub binary: bool,
    /// The encoding the content had to be decoded from to be diffed: `utf-16le` or `utf-16be`,
    /// and `None` for everything else -- which is not "no encoding" but "the bytes were diffed as
    /// they are", the case for UTF-8 and every single-byte encoding alike (LH-5.3).
    pub encoding: Option<&'static str>,
    pub line_diff: Option<LineDiff>,
    /// Why there is no line diff where one could be expected: `binary`, `unavailable`,
    /// `tooLarge`, `budget`, `notRequested`, `notAFile`.
    pub line_diff_skipped: Option<&'static str>,
}

/// One end of a diff.
#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffEnd {
    /// `commit`, `workspace` or `empty` (before the first commit).
    pub kind: &'static str,
    pub commit: Option<ObjectIdText>,
    pub root: Option<ObjectIdText>,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffResult {
    pub from: DiffEnd,
    pub to: DiffEnd,
    /// Both ends are the same tree: nothing was compared.
    pub identical: bool,
    pub entries: Vec<DiffEntry>,
    pub counts: Counts,
    /// Content bytes this diff actually read (LH-5.2). `counts` says what changed; this says
    /// what finding out cost, which is what `budget_bytes` is measured against.
    pub bytes_read: u64,
    /// More changed than `entries` holds: [`DiffOptions::max_entries`] bit, and `counts` is
    /// still the whole truth about how many.
    pub truncated: bool,
}

/// A side's bytes, or why they cannot be had.
pub enum Content {
    Bytes(Arc<Vec<u8>>),
    Unavailable(&'static str),
}

/// Where one end of a diff gets file content.
pub trait ContentSource {
    /// The bytes `entry` would cost to read, without reading it (LH-5.2).
    ///
    /// `None` means the size is not knowable without reading -- treated as "no gate", so an
    /// unknown size is never silently reported as too large. The point of this method is that
    /// every caller it matters for *can* answer: a segment's entry header carries the length,
    /// an unstored entry carries it in the tree, and a file on disk has a `stat`.
    fn size(&self, folder: &FolderId, path: &str, entry: &TreeEntry) -> Option<u64>;

    /// `entry`'s bytes, reading at most `max` of them: past that the answer is
    /// `Unavailable("tooLarge")` rather than an allocation nobody asked for.
    fn content(&self, folder: &FolderId, path: &str, entry: &TreeEntry, max: u64) -> Content;
}

/// History: the store, and nothing else.
pub struct StoreContent<'a> {
    pub repo: &'a Repository,
}

impl ContentSource for StoreContent<'_> {
    fn size(&self, _folder: &FolderId, _path: &str, entry: &TreeEntry) -> Option<u64> {
        stored_size(self.repo, entry)
    }

    fn content(&self, _folder: &FolderId, _path: &str, entry: &TreeEntry, max: u64) -> Content {
        match entry.kind {
            EntryKind::File {
                stored: Stored::No { .. },
                ..
            } => Content::Unavailable("notStored"),
            EntryKind::Directory => Content::Unavailable("notAFile"),
            _ if stored_size(self.repo, entry).is_some_and(|size| size > max) => {
                Content::Unavailable("tooLarge")
            }
            // `max` is still passed down as a backstop. It can only fire if the entry header
            // disagrees with the size just read from it, which is corruption, and corruption
            // is what "missing" has always meant here.
            _ => match self.repo.read_blob(&entry.id, max) {
                Ok(bytes) => Content::Bytes(Arc::new(bytes)),
                Err(_) => Content::Unavailable("missing"),
            },
        }
    }
}

/// What `entry` costs to read out of `repo`, from the tree or the segment's entry header --
/// never from the payload.
fn stored_size(repo: &Repository, entry: &TreeEntry) -> Option<u64> {
    match entry.kind {
        // Zero, and truthfully: there is nothing to read. Both answer immediately with a reason
        // of their own (`notStored`, `notAFile`), which is more use than "too large" -- so they
        // must not be gated out before `content` can say it.
        EntryKind::File {
            stored: Stored::No { .. },
            ..
        }
        | EntryKind::Directory => Some(0),
        _ => repo.object_size(&entry.id),
    }
}

/// Whether either side is a file the store deliberately did not keep because it was over the
/// storage limit. Taken from the size recorded in the tree, which is the only size there is for
/// one of these.
fn declared_too_large(leaf: &[&Option<TreeEntry>; 2], max_file_bytes: u64) -> bool {
    leaf.iter().any(|side| {
        side.as_ref().is_some_and(|e| match e.kind {
            EntryKind::File {
                stored: Stored::No { size },
                ..
            } => size > max_file_bytes,
            _ => false,
        })
    })
}

/// The workspace as a snapshot saw it: unsaved documents' bytes, then the store, then the file
/// on disk -- accepted only if it still hashes to what the snapshot recorded.
pub struct WorkspaceContent<'a> {
    pub repo: &'a Repository,
    pub overlays: HashMap<ObjectId, Arc<Vec<u8>>>,
    pub folders: HashMap<FolderId, PathBuf>,
}

impl ContentSource for WorkspaceContent<'_> {
    fn size(&self, folder: &FolderId, path: &str, entry: &TreeEntry) -> Option<u64> {
        if let Some(bytes) = self.overlays.get(&entry.id) {
            return Some(bytes.len() as u64);
        }
        stored_size(self.repo, entry).or_else(|| {
            let root = self.folders.get(folder)?;
            std::fs::metadata(root.join(path))
                .ok()
                .map(|meta| meta.len())
        })
    }

    fn content(&self, folder: &FolderId, path: &str, entry: &TreeEntry, max: u64) -> Content {
        match entry.kind {
            EntryKind::File {
                stored: Stored::No { .. },
                ..
            } => return Content::Unavailable("notStored"),
            EntryKind::Directory => return Content::Unavailable("notAFile"),
            _ => {}
        }
        if let Some(bytes) = self.overlays.get(&entry.id) {
            if bytes.len() as u64 > max {
                return Content::Unavailable("tooLarge");
            }
            return Content::Bytes(bytes.clone());
        }
        if stored_size(self.repo, entry).is_some_and(|size| size > max) {
            return Content::Unavailable("tooLarge");
        }
        if let Ok(bytes) = self.repo.read_blob(&entry.id, max) {
            return Content::Bytes(Arc::new(bytes));
        }
        if let EntryKind::Symlink(_) = entry.kind {
            return Content::Unavailable("notAFile");
        }
        let Some(root) = self.folders.get(folder) else {
            return Content::Unavailable("missing");
        };
        let path = root.join(path);
        // No stat first. One would only be a hint -- the file can grow between the stat and the
        // read -- and the bounded read is what actually holds, so a stat would be a syscall
        // buying a branch nothing can distinguish. `size()` above does stat, for the gate; this
        // is the read that has to be safe whatever the gate believed.
        match read_bounded(&path, max) {
            Some(bytes) if hash_object(ObjectKind::Blob, &bytes) == entry.id => {
                Content::Bytes(Arc::new(bytes))
            }
            Some(_) => Content::Unavailable("changedOnDisk"),
            None => Content::Unavailable("tooLarge"),
        }
    }
}

/// At most `max` bytes of the file at `path`, or `None` if it holds more than that (or cannot
/// be read at all, which the caller reports the same way the old `fs::read` did).
fn read_bounded(path: &Path, max: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    // One over the bound, so a file of exactly `max` bytes still reads and one byte more is
    // caught without reading the rest of it.
    file.take(max.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= max).then_some(bytes)
}

/// A store's trees, plus the empty tree (which may never have been stored).
pub struct Trees<'a> {
    pub repo: Option<&'a Repository>,
    pub extra: Option<&'a (dyn TreeLookup + 'a)>,
}

impl TreeLookup for Trees<'_> {
    fn tree(&self, id: &ObjectId) -> Option<Tree> {
        if *id == Tree::default().id() {
            return Some(Tree::default());
        }
        if let Some(tree) = self.extra.and_then(|extra| extra.tree(id)) {
            return Some(tree);
        }
        self.repo.and_then(|repo| repo.read_tree(id).ok())
    }
}

/// What a file's bytes are, as far as diffing them is concerned (LH-5.3).
///
/// Three answers, not two, because "can this be diffed?" and "can this be read as UTF-8?" are
/// different questions and the old code asked only the second. A Latin-1 or Shift-JIS source file
/// is text that happens not to be UTF-8; calling it binary meant Yavin showed "binary file" for a
/// file the editor was quite happily displaying, and refused to stage a hunk of it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Shape {
    /// Diff it as byte lines. UTF-8, Latin-1, Shift-JIS, anything whose lines are bytes between
    /// newlines -- which is every encoding Yavin is likely to meet except the UTF-16 family.
    Bytes,
    /// UTF-16 with a byte-order mark. Diffable, but only after decoding: its lines are separated
    /// by a two-byte newline, and a byte-oriented `lines()` would split them in the middle of a
    /// code unit.
    Utf16 { little_endian: bool },
    /// Not text. There is no useful line diff and staging a hunk of it would be meaningless.
    Binary,
}

/// The byte-order marks this recognises, and what each means.
const BOM_UTF16_LE: &[u8] = &[0xff, 0xfe];
const BOM_UTF16_BE: &[u8] = &[0xfe, 0xff];

/// How much of a file is examined. The first 8 KiB, like Git: a file whose first 8 KiB are text
/// and whose middle is not is rare enough, and reading all of a 50 MiB file to classify it would
/// cost more than the diff it is deciding about.
const SNIFF: usize = 8192;

/// The share of examined bytes that may be control characters before the file is called binary.
///
/// One third, which is deliberately generous: a text file has almost none (only the newlines and
/// the occasional tab are excluded from the count already), while a binary one is typically well
/// over half. Setting it tighter would start calling text binary, and the whole point of this
/// change is to stop doing that.
const CONTROL_SHARE: usize = 3;

/// What `bytes` is.
///
/// Classified by content, which is what Git does and the only approach that keeps a legacy-encoded
/// source file usable. A NUL byte is the strong signal -- no text encoding except the UTF-16/32
/// family emits one -- and a crowd of other control bytes is the weak one, for the formats that
/// avoid NUL but are not text either.
pub(crate) fn shape(bytes: &[u8]) -> Shape {
    // The mark first: UTF-16 is full of NUL bytes for ASCII content, so the NUL test below would
    // otherwise call every UTF-16 file binary. Only with a mark -- without one, a UTF-16 file and
    // a binary file are genuinely hard to tell apart, and guessing wrong turns a diff into
    // nonsense, so it stays binary and the entry says so.
    if bytes.starts_with(BOM_UTF16_LE) {
        return Shape::Utf16 {
            little_endian: true,
        };
    }
    if bytes.starts_with(BOM_UTF16_BE) {
        return Shape::Utf16 {
            little_endian: false,
        };
    }
    let head = &bytes[..bytes.len().min(SNIFF)];
    if head.contains(&0) {
        return Shape::Binary;
    }
    // Tab, newline and carriage return are text. Everything else below 0x20, and DEL, is not.
    let controls = head
        .iter()
        .filter(|b| (**b < 0x20 && !matches!(**b, b'\t' | b'\n' | b'\r')) || **b == 0x7f)
        .count();
    if !head.is_empty() && controls * CONTROL_SHARE > head.len() {
        return Shape::Binary;
    }
    Shape::Bytes
}

/// Whether `bytes` has no useful line diff. Kept as the name the rest of the crate asks by.
pub(crate) fn is_binary(bytes: &[u8]) -> bool {
    shape(bytes) == Shape::Binary
}

/// UTF-16 decoded to UTF-8, mark and all removed, for diffing.
///
/// Lossy: an unpaired surrogate becomes U+FFFD rather than failing the whole diff. A file with one
/// is still a file somebody wants to see the changes in, and the alternative -- calling it binary
/// because of a single bad code unit -- is the behaviour this change exists to remove.
pub(crate) fn decode_utf16(bytes: &[u8], little_endian: bool) -> Vec<u8> {
    // The mark is stripped only where there is one. An added or deleted file hands this function
    // the *other* side as an empty slice -- the shape was decided by the one side that exists --
    // and `bytes[2..]` on an empty slice panics, which would be a crash on adding a UTF-16 file to
    // the repository. `strip_prefix` answers `None` instead, and an empty side then decodes to
    // nothing, which is what an absent side is.
    let body = bytes
        .strip_prefix(BOM_UTF16_LE)
        .or_else(|| bytes.strip_prefix(BOM_UTF16_BE))
        .unwrap_or(bytes);
    // `as_chunks` and not `chunks_exact`: a trailing odd byte is dropped either way (a half code
    // unit is not a character), and this is the form that gives a fixed-size array per pair.
    let units: Vec<u16> = body
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes(*pair)
            } else {
                u16::from_be_bytes(*pair)
            }
        })
        .collect();
    String::from_utf16_lossy(&units).into_bytes()
}

/// UTF-8 back to UTF-16, with the mark, so a staged hunk is a file of the same encoding it came
/// from. The inverse of `decode_utf16` for any input that round-trips -- which is everything
/// except the unpaired surrogates `decode_utf16` has already replaced.
pub(crate) fn encode_utf16(bytes: &[u8], little_endian: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() * 2 + 2);
    out.extend_from_slice(if little_endian {
        BOM_UTF16_LE
    } else {
        BOM_UTF16_BE
    });
    for unit in String::from_utf8_lossy(bytes).encode_utf16() {
        out.extend_from_slice(&if little_endian {
            unit.to_le_bytes()
        } else {
            unit.to_be_bytes()
        });
    }
    out
}

/// Lines of `bytes`, each with its line ending (so `a\n` and `a` differ, and so do `a\r\n`
/// and `a\n`).
pub(crate) fn lines(bytes: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0;
    for (at, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            out.push(&bytes[start..=at]);
            start = at + 1;
        }
    }
    if start < bytes.len() {
        out.push(&bytes[start..]);
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Edit {
    Equal,
    Delete,
    Insert,
}

/// How long one file's diff may take before the rest of it is reported as replaced.
///
/// A diff that is still correct but not minimal is a far better answer than a window that
/// stops responding, and a quarter of a second is about where someone notices. Callers that
/// care more about the shape than the wait (a merge, a test) can raise it.
pub const DEFAULT_DIFF_DEADLINE_MS: u64 = 250;

/// The most one side of a file may be before it gets no line diff at all. Named rather than
/// written twice, because `merge3`'s limits are deliberately the same ceiling (LH-5.4).
pub const DEFAULT_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

thread_local! {
    /// How many edit-script searches this thread has run (LH-5.4).
    ///
    /// Every search goes through `edit_script_timed`, so this counts all of them. It exists so a
    /// test can assert *how many* searches an operation costs rather than only how long it took:
    /// "this diff is fast" is a claim about the machine, "this diff searched once" is a claim
    /// about the code.
    ///
    /// Per thread, not per process, and that is the whole reason it is a `Cell` in a
    /// `thread_local!` rather than an `AtomicU64`. The test harness runs tests in parallel, so a
    /// process-wide counter would be incremented by whatever else happened to be diffing and an
    /// exact assertion on it would fail at random -- which is exactly how the allocation counter
    /// in LH-5.1's tests had to be weakened. Nothing in this crate's diff or merge paths moves a
    /// search to another thread, so per-thread is also simply the right count.
    static SEARCHES: Cell<u64> = const { Cell::new(0) };
}

/// How many searches this thread has run. Take it before an operation and after, and the
/// difference is what the operation cost.
pub fn searches() -> u64 {
    SEARCHES.with(Cell::get)
}

/// The shortest edit script between `a` and `b`, within the default deadline.
/// [`edit_script`] with the deadline given, for a caller that can afford more or less.
///
/// Past the deadline the rest is reported as deleted and then inserted -- a correct diff, and
/// the same fallback the hand-written Myers had, reached by the clock rather than by finishing
/// a bounded search. That search kept one frontier vector *per round*, so two unrelated files
/// cost O(d²) memory: with the old cap of 4,000 rounds, 4,000 vectors of 8,002 `isize`, about
/// 256 MB, allocated before it gave up and said "replaced" anyway.
///
/// No hand-rolled trimming of the common ends and no line cap here: `similar` trims internally
/// (measured: a one-line change in a 50,000-line file takes the same 16 ms either way), and the
/// deadline is a real limit where a line cap is only a guess at one.
pub(crate) fn edit_script_within(a: &[&[u8]], b: &[&[u8]], budget: Duration) -> Vec<Edit> {
    edit_script_timed(a, b, budget).script
}

/// An edit script and whether the clock ran out while it was being found (LH-5.4).
pub(crate) struct Timed {
    pub script: Vec<Edit>,
    /// The deadline had passed by the time the search returned, so the script is the rushed one:
    /// correct, but not minimal, and past some point just "all of this was replaced".
    ///
    /// A caller that only shows a diff can ignore this -- a rushed diff is still a diff. A caller
    /// that *acts* on one cannot: a merge built from a rushed script produces a conflict set that
    /// looks like a real disagreement between two branches and is actually an artefact of the
    /// clock, and telling the user "too divergent to merge automatically" is both truer and more
    /// useful than handing them that.
    pub rushed: bool,
}

/// [`edit_script_within`], and whether the deadline fired.
///
/// The elapsed time is the signal, because `similar` does not report one: `capture_diff_slices_
/// deadline` takes an instant and silently emits a coarser script once it passes. So the question
/// asked here is "had the deadline passed when this returned?", which is true exactly when the
/// search was still going at the deadline -- a search that finishes early finishes well before it,
/// and one that does not has by definition been cut short.
pub(crate) fn edit_script_timed(a: &[&[u8]], b: &[&[u8]], budget: Duration) -> Timed {
    SEARCHES.with(|n| n.set(n.get().saturating_add(1)));
    let deadline = Instant::now() + budget;
    let script = edit_script_raw(a, b, deadline);
    Timed {
        rushed: Instant::now() >= deadline,
        script,
    }
}

fn edit_script_raw(a: &[&[u8]], b: &[&[u8]], deadline: Instant) -> Vec<Edit> {
    // No short-circuit for an empty side: `similar` answers one `Delete` or one `Insert` for
    // that, which is the same script this would have written by hand.
    //
    // Myers rather than Patience: this replaces a hand-written Myers, and the hunk shapes every
    // consumer and test depends on are its. Patience is available here and could be offered as
    // an option later, but not as a silent change of output.
    let ops = capture_diff_slices_deadline(Algorithm::Myers, a, b, Some(deadline));
    let mut out = Vec::with_capacity(a.len() + b.len());
    for op in ops {
        match op {
            DiffOp::Equal { len, .. } => out.extend(std::iter::repeat_n(Edit::Equal, len)),
            DiffOp::Delete { old_len, .. } => {
                out.extend(std::iter::repeat_n(Edit::Delete, old_len))
            }
            DiffOp::Insert { new_len, .. } => {
                out.extend(std::iter::repeat_n(Edit::Insert, new_len))
            }
            // Deletions then insertions, in that order: the shape the hand-written script
            // produced and the one the hunk builder reads.
            DiffOp::Replace {
                old_len, new_len, ..
            } => {
                out.extend(std::iter::repeat_n(Edit::Delete, old_len));
                out.extend(std::iter::repeat_n(Edit::Insert, new_len));
            }
        }
    }
    out
}

fn line_text(line: &[u8]) -> (String, bool) {
    let has_newline = line.ends_with(b"\n");
    let mut body = if has_newline {
        &line[..line.len() - 1]
    } else {
        line
    };
    if body.ends_with(b"\r") {
        body = &body[..body.len() - 1];
    }
    (String::from_utf8_lossy(body).into_owned(), !has_newline)
}

/// Which lines of an edit script (`changed[i]`: line `i` is an addition or deletion) each hunk
/// covers, as inclusive `(start, end)` positions: every change with `context` lines around it,
/// changes close enough to share context in one hunk. `line_diff` and `apply_hunks` both use
/// it, so a hunk number always means the same lines.
fn hunk_ranges(changed: &[bool], context: usize) -> Vec<(usize, usize)> {
    let positions: Vec<usize> = changed
        .iter()
        .enumerate()
        .filter(|(_, c)| **c)
        .map(|(at, _)| at)
        .collect();
    let mut ranges = Vec::new();
    let mut at = 0;
    while at < positions.len() {
        let start = positions[at].saturating_sub(context);
        let mut end = positions[at];
        at += 1;
        while at < positions.len() && positions[at] <= end + 2 * context + 1 {
            end = positions[at];
            at += 1;
        }
        ranges.push((start, (end + context).min(changed.len() - 1)));
    }
    ranges
}

/// `old` with the chosen hunks of `line_diff(old, new, context)` applied (and the others
/// not): every line kept exactly, line endings included. Applying every hunk gives `new`, and
/// none gives `old`. Fails on a hunk number the diff does not have.
pub fn apply_hunks(
    old: &[u8],
    new: &[u8],
    selected: &[usize],
    context: usize,
) -> std::result::Result<Vec<u8>, String> {
    apply_hunks_within(
        old,
        new,
        selected,
        context,
        Duration::from_millis(DEFAULT_DIFF_DEADLINE_MS),
    )
}

/// [`apply_hunks`] with the deadline the diff that produced these hunk numbers was given (LH-5.4).
///
/// The deadline is a parameter and not a constant because this function does the search *again*:
/// the hunks it is handed came from a `line_diff` elsewhere, and only the numbers crossed. Run at
/// a different budget it can find a different script, and therefore a different number of hunks --
/// so "hunk 1" would mean one thing to the diff the user clicked on and another thing here, and
/// the bytes staged would not be the bytes shown. Passing the same budget is what makes the two
/// searches agree.
///
/// Two searches rather than one is deliberate and not an oversight. The diff and the staging are
/// two separate commands with the user in between, so there is no request for a cache to live in;
/// keeping the script between them would mean a session-lifetime cache of large edit scripts keyed
/// by blob pair, and the measurement in the pull request for this change shows no *single* request
/// searching one pair twice. `searches()` is what would notice if one ever did.
pub fn apply_hunks_within(
    old: &[u8],
    new: &[u8],
    selected: &[usize],
    context: usize,
    budget: Duration,
) -> std::result::Result<Vec<u8>, String> {
    let (a, b) = (lines(old), lines(new));
    let script = edit_script_within(&a, &b, budget);
    let changed: Vec<bool> = script.iter().map(|e| *e != Edit::Equal).collect();
    let ranges = hunk_ranges(&changed, context);
    if let Some(bad) = selected.iter().find(|h| **h >= ranges.len()) {
        return Err(format!(
            "there is no hunk {bad} (the diff has {})",
            ranges.len()
        ));
    }
    let chosen = |at: usize| {
        ranges
            .iter()
            .enumerate()
            .any(|(n, (start, end))| (*start..=*end).contains(&at) && selected.contains(&n))
    };
    let mut out = Vec::with_capacity(old.len().max(new.len()));
    let (mut i, mut j) = (0usize, 0usize);
    for (at, edit) in script.iter().enumerate() {
        match edit {
            Edit::Equal => {
                out.extend_from_slice(a[i]);
                i += 1;
                j += 1;
            }
            Edit::Delete => {
                if !chosen(at) {
                    out.extend_from_slice(a[i]);
                }
                i += 1;
            }
            Edit::Insert => {
                if chosen(at) {
                    out.extend_from_slice(b[j]);
                }
                j += 1;
            }
        }
    }
    Ok(out)
}

/// The line diff of two texts, in hunks with `context` unchanged lines around each change,
/// within the default deadline.
pub fn line_diff(old: &[u8], new: &[u8], context: usize) -> LineDiff {
    line_diff_within(
        old,
        new,
        context,
        Duration::from_millis(DEFAULT_DIFF_DEADLINE_MS),
    )
}

/// [`line_diff`] with the deadline given, for a caller that can afford more or less.
pub fn line_diff_within(old: &[u8], new: &[u8], context: usize, budget: Duration) -> LineDiff {
    let (a, b) = (lines(old), lines(new));
    let script = edit_script_within(&a, &b, budget);
    // Every line, numbered.
    let mut all = Vec::with_capacity(script.len());
    let (mut i, mut j) = (0usize, 0usize);
    for edit in script {
        match edit {
            Edit::Equal => {
                let (text, no_newline) = line_text(a[i]);
                all.push(DiffLine {
                    kind: LineKind::Context,
                    text,
                    old_line: Some(i as u32 + 1),
                    new_line: Some(j as u32 + 1),
                    no_newline,
                });
                i += 1;
                j += 1;
            }
            Edit::Delete => {
                let (text, no_newline) = line_text(a[i]);
                all.push(DiffLine {
                    kind: LineKind::Deletion,
                    text,
                    old_line: Some(i as u32 + 1),
                    new_line: None,
                    no_newline,
                });
                i += 1;
            }
            Edit::Insert => {
                let (text, no_newline) = line_text(b[j]);
                all.push(DiffLine {
                    kind: LineKind::Addition,
                    text,
                    old_line: None,
                    new_line: Some(j as u32 + 1),
                    no_newline,
                });
                j += 1;
            }
        }
    }
    let changed: Vec<bool> = all.iter().map(|l| l.kind != LineKind::Context).collect();
    let mut hunks = Vec::new();
    for (start, end) in hunk_ranges(&changed, context) {
        let lines: Vec<DiffLine> = all[start..=end].to_vec();
        let old_lines = lines
            .iter()
            .filter(|l| l.kind != LineKind::Addition)
            .count() as u32;
        let new_lines = lines
            .iter()
            .filter(|l| l.kind != LineKind::Deletion)
            .count() as u32;
        // Where each side's part of the hunk starts: its first line there, or (none) the
        // line before it.
        let old_before = all[..start]
            .iter()
            .filter(|l| l.kind != LineKind::Addition)
            .count();
        let new_before = all[..start]
            .iter()
            .filter(|l| l.kind != LineKind::Deletion)
            .count();
        hunks.push(Hunk {
            old_start: if old_lines == 0 {
                old_before as u32
            } else {
                old_before as u32 + 1
            },
            old_lines,
            new_start: if new_lines == 0 {
                new_before as u32
            } else {
                new_before as u32 + 1
            },
            new_lines,
            lines,
        });
    }
    LineDiff {
        additions: all.iter().filter(|l| l.kind == LineKind::Addition).count(),
        deletions: all.iter().filter(|l| l.kind == LineKind::Deletion).count(),
        hunks,
    }
}

fn is_file(entry: &Option<TreeEntry>) -> bool {
    matches!(
        entry,
        Some(TreeEntry {
            kind: EntryKind::File { .. },
            ..
        })
    )
}

/// Compares `old` and `new` (folder -> tree), with content from `old_src` and `new_src`.
#[allow(clippy::too_many_arguments)]
pub fn diff_trees(
    lookup: &dyn TreeLookup,
    old: &BTreeMap<FolderId, ObjectId>,
    new: &BTreeMap<FolderId, ObjectId>,
    old_src: &dyn ContentSource,
    new_src: &dyn ContentSource,
    options: &DiffOptions,
) -> Result<Compared> {
    let empty = Tree::default().id();
    let mut folders: Vec<&FolderId> = old.keys().chain(new.keys()).collect();
    folders.sort();
    folders.dedup();
    let mut entries = Vec::new();
    let mut counts = Counts::default();
    let mut budget = options.budget_bytes;
    let mut bytes_read = 0u64;
    let mut truncated = false;
    for folder in folders {
        let from = old.get(folder).copied();
        let to = new.get(folder).copied().unwrap_or(empty);
        for leaf in changes(lookup, from.or(Some(empty)), to)? {
            match leaf.kind {
                ChangeKind::Added => counts.added += 1,
                ChangeKind::Modified => counts.modified += 1,
                ChangeKind::Deleted => counts.deleted += 1,
                ChangeKind::TypeChanged => counts.type_changed += 1,
                ChangeKind::Renamed => counts.renamed += 1,
            }
            if entries.len() >= options.max_entries {
                // Counted above, so `counts` is still the whole truth; only the list stops.
                truncated = true;
                continue;
            }
            let old_path = leaf.from.clone();
            let read =
                |src: &dyn ContentSource, entry: &Option<TreeEntry>, path: &str, max: u64| {
                    entry
                        .as_ref()
                        .map(|entry| src.content(folder, path, entry, max))
                };
            let size = |src: &dyn ContentSource, entry: &Option<TreeEntry>, path: &str| {
                entry
                    .as_ref()
                    .and_then(|entry| src.size(folder, path, entry))
                    .unwrap_or(0)
            };
            let files = (leaf.old.is_none() || is_file(&leaf.old))
                && (leaf.new.is_none() || is_file(&leaf.new));
            let mut entry = DiffEntry {
                folder_id: folder.as_str().into(),
                path: leaf.path.clone(),
                old_path: old_path.clone(),
                kind: leaf.kind,
                old: leaf.old.as_ref().map(side),
                new: leaf.new.as_ref().map(side),
                content_available: true,
                unavailable: None,
                binary: false,
                encoding: None,
                line_diff: None,
                line_diff_skipped: None,
            };
            if !files {
                entry.content_available = false;
                entry.unavailable = Some("notAFile");
                entry.line_diff_skipped = Some("notAFile");
                entries.push(entry);
                continue;
            }
            let old_name = old_path.as_deref().unwrap_or(&leaf.path);
            // Decided from the sizes the trees and the segment headers already carry, *before*
            // anything is read (LH-5.2). An unstored entry carries its size in the tree, a
            // stored one in its segment's entry header, and a file on disk has a `stat`: none
            // of the three costs a payload read, and reading 5 MiB to then announce it is too
            // large to diff is the bug this closes.
            let old_size = size(old_src, &leaf.old, old_name);
            let new_size = size(new_src, &leaf.new, &leaf.path);
            let too_large = old_size.max(new_size) > options.max_file_bytes;
            let over_budget = old_size.saturating_add(new_size) > budget;
            // Only a read worth skipping is skipped. A side that answers for free -- an unstored
            // file, a directory -- is still asked, because `notStored` tells the reader more
            // than `tooLarge`, and asking costs nothing.
            if too_large || over_budget {
                entry.content_available = false;
                entry.unavailable = Some(if too_large { "tooLarge" } else { "budget" });
                entry.line_diff_skipped = entry.unavailable;
                entries.push(entry);
                continue;
            }
            let declared = declared_too_large(&[&leaf.old, &leaf.new], options.max_file_bytes);
            let old_content = read(old_src, &leaf.old, old_name, options.max_file_bytes);
            let new_content = read(new_src, &leaf.new, &leaf.path, options.max_file_bytes);
            let mut texts: Vec<Arc<Vec<u8>>> = Vec::new();
            for content in [&old_content, &new_content].into_iter().flatten() {
                match content {
                    Content::Bytes(bytes) => texts.push(bytes.clone()),
                    Content::Unavailable(why) => {
                        entry.content_available = false;
                        entry.unavailable.get_or_insert(why);
                    }
                }
            }
            // What was actually read, which is what the budget is spent on. The sizes above are
            // a gate; this is the bill.
            let cost: u64 = texts.iter().map(|t| t.len() as u64).sum();
            bytes_read = bytes_read.saturating_add(cost);
            budget = budget.saturating_sub(cost);
            // One classification for both sides, and the stricter answer wins: a file that was
            // text and is now binary (or the reverse) has no line diff worth showing, and a side
            // that is UTF-16 while the other is not cannot be diffed line against line either.
            let shapes: Vec<Shape> = texts.iter().map(|bytes| shape(bytes)).collect();
            let shape = match shapes.as_slice() {
                [] => Shape::Bytes,
                [only] => *only,
                [a, b] if a == b => *a,
                // Two sides that disagree: diffing a decoded side against a raw one would produce
                // a hunk for every line. Honest to call it what the user cannot usefully see.
                _ => Shape::Binary,
            };
            entry.binary = shape == Shape::Binary;
            entry.encoding = match shape {
                Shape::Utf16 {
                    little_endian: true,
                } => Some("utf-16le"),
                Shape::Utf16 {
                    little_endian: false,
                } => Some("utf-16be"),
                _ => None,
            };
            entry.line_diff_skipped = if !entry.content_available {
                Some(if declared { "tooLarge" } else { "unavailable" })
            } else if entry.binary {
                Some("binary")
            } else if !options.line_diffs {
                Some("notRequested")
            } else {
                None
            };
            if entry.line_diff_skipped.is_none() {
                let empty = Vec::new();
                let old_raw = match &old_content {
                    Some(Content::Bytes(bytes)) => bytes.as_slice(),
                    _ => &empty,
                };
                let new_raw = match &new_content {
                    Some(Content::Bytes(bytes)) => bytes.as_slice(),
                    _ => &empty,
                };
                // Decoded for UTF-16, as-is for everything else. Never decoded before the
                // classification above: `lines()` splits on a `\n` byte, and in UTF-16LE that byte
                // is half of a code unit, so a byte-oriented diff of UTF-16 would cut every line
                // in two. The decode is the only case where the bytes diffed are not the bytes
                // read, which is why it happens here and nowhere earlier.
                let (decoded_old, decoded_new) = match shape {
                    Shape::Utf16 { little_endian } => (
                        Some(decode_utf16(old_raw, little_endian)),
                        Some(decode_utf16(new_raw, little_endian)),
                    ),
                    _ => (None, None),
                };
                let old_bytes = decoded_old.as_deref().unwrap_or(old_raw);
                let new_bytes = decoded_new.as_deref().unwrap_or(new_raw);
                entry.line_diff = Some(line_diff_within(
                    old_bytes,
                    new_bytes,
                    options.context,
                    options.deadline(),
                ));
            }
            entries.push(entry);
        }
    }
    Ok(Compared {
        entries,
        counts,
        bytes_read,
        truncated,
    })
}

/// What one comparison produced, and what producing it cost.
pub struct Compared {
    pub entries: Vec<DiffEntry>,
    pub counts: Counts,
    pub bytes_read: u64,
    pub truncated: bool,
}

/// A commit's root folders.
fn commit_folders(
    repo: &Repository,
    commit: &ObjectId,
) -> Result<(ObjectId, BTreeMap<FolderId, ObjectId>)> {
    let root = repo.read_commit(commit)?.root;
    Ok((root, repo.read_root(&root)?.folders))
}

/// Commit `from` (none: the empty state before the first commit) to commit `to`.
pub fn diff_commits(
    repo: &Repository,
    from: Option<ObjectId>,
    to: ObjectId,
    options: &DiffOptions,
) -> Result<DiffResult> {
    let (to_root, to_folders) = commit_folders(repo, &to)?;
    let (from_root, from_folders) = match from {
        Some(id) => {
            let (root, folders) = commit_folders(repo, &id)?;
            (Some(root), folders)
        }
        None => (None, BTreeMap::new()),
    };
    let end = |commit: Option<ObjectId>, root: Option<ObjectId>| DiffEnd {
        kind: if commit.is_some() { "commit" } else { "empty" },
        commit: commit.map(ObjectIdText),
        root: root.map(ObjectIdText),
    };
    if from_root == Some(to_root) {
        return Ok(DiffResult {
            from: end(from, from_root),
            to: end(Some(to), Some(to_root)),
            identical: true,
            entries: Vec::new(),
            counts: Counts::default(),
            bytes_read: 0,
            truncated: false,
        });
    }
    let trees = Trees {
        repo: Some(repo),
        extra: None,
    };
    let source = StoreContent { repo };
    let compared = diff_trees(
        &trees,
        &from_folders,
        &to_folders,
        &source,
        &source,
        options,
    )?;
    Ok(DiffResult {
        from: end(from, from_root),
        to: end(Some(to), Some(to_root)),
        identical: false,
        entries: compared.entries,
        counts: compared.counts,
        bytes_read: compared.bytes_read,
        truncated: compared.truncated,
    })
}

/// A commit, its root, and the root's folder trees.
pub type BaseCommit = (ObjectId, ObjectId, BTreeMap<FolderId, ObjectId>);

/// The commit a diff against the workspace starts from: `from`, or HEAD (none if unborn).
pub fn base_commit(repo: &Repository, from: Option<ObjectId>) -> Result<Option<BaseCommit>> {
    match from.or_else(|| repo.refs().head_commit()) {
        Some(id) => {
            let (root, folders) = commit_folders(repo, &id)?;
            Ok(Some((id, root, folders)))
        }
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(diff: &LineDiff) -> Vec<String> {
        let mut out = Vec::new();
        for hunk in &diff.hunks {
            out.push(format!(
                "@@ -{},{} +{},{} @@",
                hunk.old_start, hunk.old_lines, hunk.new_start, hunk.new_lines
            ));
            for line in &hunk.lines {
                let mark = match line.kind {
                    LineKind::Context => ' ',
                    LineKind::Addition => '+',
                    LineKind::Deletion => '-',
                };
                out.push(format!("{mark}{}", line.text));
            }
        }
        out
    }

    #[test]
    fn a_one_line_change_is_one_hunk_with_context() {
        let old = b"1\n2\n3\n4\n5\n6\n7\n8\n9\n";
        let new = b"1\n2\n3\n4\nfive\n6\n7\n8\n9\n";
        let diff = line_diff(old, new, 3);
        assert_eq!(
            render(&diff),
            vec![
                "@@ -2,7 +2,7 @@",
                " 2",
                " 3",
                " 4",
                "-5",
                "+five",
                " 6",
                " 7",
                " 8"
            ]
        );
        assert_eq!((diff.additions, diff.deletions), (1, 1));
    }

    #[test]
    fn far_apart_changes_are_separate_hunks_and_near_ones_merge() {
        let text = |changed: &[(usize, &str)]| -> String {
            (1..=30)
                .map(|i| match changed.iter().find(|(at, _)| *at == i) {
                    Some((_, to)) => format!(
                        "{to}
"
                    ),
                    None => format!(
                        "{i}
"
                    ),
                })
                .collect()
        };
        let old = text(&[]);
        let far = text(&[(3, "three"), (27, "twenty-seven")]);
        assert_eq!(line_diff(old.as_bytes(), far.as_bytes(), 3).hunks.len(), 2);
        let near = text(&[(10, "ten"), (14, "fourteen")]);
        assert_eq!(line_diff(old.as_bytes(), near.as_bytes(), 3).hunks.len(), 1);
    }

    #[test]
    fn added_and_removed_files_and_edges() {
        let added = line_diff(b"", b"a\nb\n", 3);
        assert_eq!(render(&added), vec!["@@ -0,0 +1,2 @@", "+a", "+b"]);
        let removed = line_diff(b"a\nb\n", b"", 3);
        assert_eq!(render(&removed), vec!["@@ -1,2 +0,0 @@", "-a", "-b"]);
        // The line ending at the end of the file, and CRLF against LF, are changes.
        let eof = line_diff(b"a\nb\n", b"a\nb", 3);
        assert_eq!(eof.deletions, 1);
        assert!(eof.hunks[0].lines.last().unwrap().no_newline);
        let crlf = line_diff(b"a\r\nb\r\n", b"a\nb\n", 3);
        assert_eq!((crlf.additions, crlf.deletions), (2, 2));
        assert!(line_diff(b"same\n", b"same\n", 3).hunks.is_empty());
    }

    #[test]
    fn the_script_is_minimal_and_reproduces_the_new_text() {
        let old = b"a\nb\nc\nd\ne\nf\n";
        let new = b"a\nc\nd\nx\ne\nf\ng\n";
        let diff = line_diff(old, new, 100);
        assert_eq!((diff.additions, diff.deletions), (2, 1));
        let rebuilt: Vec<String> = diff.hunks[0]
            .lines
            .iter()
            .filter(|l| l.kind != LineKind::Deletion)
            .map(|l| l.text.clone())
            .collect();
        assert_eq!(rebuilt, vec!["a", "c", "d", "x", "e", "f", "g"]);
    }

    #[test]
    fn applying_hunks_gives_exactly_the_chosen_changes() {
        let old: String = (1..=30)
            .map(|i| {
                format!(
                    "{i}
"
                )
            })
            .collect();
        let new = old
            .replace(
                "
3
", "
three
",
            )
            .replace(
                "
27
",
                "
twenty-seven
",
            );
        let (o, n) = (old.as_bytes(), new.as_bytes());
        assert_eq!(line_diff(o, n, 3).hunks.len(), 2);
        assert_eq!(apply_hunks(o, n, &[0, 1], 3).unwrap(), n);
        assert_eq!(apply_hunks(o, n, &[], 3).unwrap(), o);
        let first = String::from_utf8(apply_hunks(o, n, &[0], 3).unwrap()).unwrap();
        assert!(
            first.contains(
                "
three
"
            ) && first.contains(
                "
27
"
            )
        );
        let second = String::from_utf8(apply_hunks(o, n, &[1], 3).unwrap()).unwrap();
        assert!(
            second.contains(
                "
3
"
            ) && second.contains("twenty-seven")
        );
        assert!(apply_hunks(o, n, &[2], 3).is_err());
        // Additions at the end of a file with no final newline, and a new file.
        assert_eq!(
            apply_hunks(
                b"a",
                b"a
b
",
                &[0],
                3
            )
            .unwrap(),
            b"a
b
"
        );
        assert_eq!(
            apply_hunks(
                b"",
                b"x
",
                &[0],
                3
            )
            .unwrap(),
            b"x
"
        );
    }

    /// LH-5.3. What used to be `binary_is_a_nul_or_not_utf8`, and the name is the change: a file
    /// that is not UTF-8 is no longer binary by that fact alone.
    #[test]
    fn binary_is_decided_by_content_and_not_by_decodability() {
        // A NUL is still the strong signal.
        assert_eq!(shape(b"a\0b"), Shape::Binary);
        assert_eq!(shape("ünïcode\n".as_bytes()), Shape::Bytes);
        // Latin-1: `é` is 0xe9, which is not valid UTF-8 and is certainly text. This is the
        // assertion the old test had backwards.
        assert_eq!(shape(b"caf\xe9 au lait\n"), Shape::Bytes);
        // Shift-JIS, likewise: two bytes of a double-byte character, neither valid UTF-8.
        assert_eq!(shape(b"\x93\xfa\x96\x7b\x8c\xea\n"), Shape::Bytes);
        // A lone 0xff with no 0xfe after it is not a mark and not NUL -- and not binary either,
        // because one odd byte is not evidence.
        assert_eq!(shape(&[0xff, 0x41, b'\n']), Shape::Bytes);
        // The marks.
        assert_eq!(
            shape(&[0xff, 0xfe, 0x41, 0x00]),
            Shape::Utf16 {
                little_endian: true
            }
        );
        assert_eq!(
            shape(&[0xfe, 0xff, 0x00, 0x41]),
            Shape::Utf16 {
                little_endian: false
            }
        );
        // UTF-16 without a mark stays binary: its NUL bytes are indistinguishable from a binary
        // file's, and a wrong guess turns a diff into nonsense.
        assert_eq!(shape(&[0x41, 0x00, 0x42, 0x00]), Shape::Binary);
        // Mostly control bytes, no NUL: the weak signal. Twelve controls in a 16-byte head is over
        // a third.
        let mut crowded = vec![0x01u8; 12];
        crowded.extend_from_slice(b"text");
        assert_eq!(shape(&crowded), Shape::Binary);
        // And just under the share is text.
        let mut sparse = vec![0x01u8; 5];
        sparse.extend_from_slice(b"plenty of ordinary text here\n");
        assert_eq!(shape(&sparse), Shape::Bytes);
        // Empty is text: there is nothing to diff, and calling it binary would report "binary
        // file" for a file somebody has just created.
        assert_eq!(shape(b""), Shape::Bytes);
        // A NUL past the sniff window is not seen, which is the documented bound and not an
        // accident: 8 KiB of text then a NUL reads as text.
        let mut late = vec![b'a'; SNIFF];
        late.push(0);
        assert_eq!(shape(&late), Shape::Bytes);
    }

    /// The decode and its inverse, which is what a staged UTF-16 hunk depends on.
    #[test]
    fn utf16_round_trips_through_the_decoder() {
        for little_endian in [true, false] {
            let text = "line one\nlíne twö\n日本語\n";
            let encoded = encode_utf16(text.as_bytes(), little_endian);
            assert_eq!(
                shape(&encoded),
                Shape::Utf16 { little_endian },
                "the encoder writes a mark the classifier reads back"
            );
            assert_eq!(decode_utf16(&encoded, little_endian), text.as_bytes());
        }
        // An unpaired surrogate is replaced rather than failing the diff: 0xd800 with nothing
        // after it. The file is still one somebody wants to see the changes in.
        let broken = [0xff, 0xfe, 0x00, 0xd8, 0x41, 0x00];
        let decoded = decode_utf16(&broken, true);
        assert_eq!(String::from_utf8_lossy(&decoded), "\u{fffd}A");
        // A trailing odd byte is dropped: half a code unit is not a character.
        let odd = [0xff, 0xfe, 0x41, 0x00, 0x42];
        assert_eq!(decode_utf16(&odd, true), b"A");
    }
}
