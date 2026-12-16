use crate::id::ObjectId;
use serde::Serialize;

/// Why a segment could not be read (LH-4.1), which decides what is done about it.
///
/// Quarantining is the right answer to proven corruption and the wrong answer to everything
/// else: from the store's point of view it is irreversible, because refs into the segment then
/// dangle. A file that is merely busy, or merely newer, is left exactly where it is.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SegmentFault {
    /// The bytes are not a segment any more: a bad checksum, an out-of-order index, an object
    /// outside the file. The only cause that moves the file aside.
    Corrupt,
    /// Written by a newer Yavin. Not damaged, and nothing to decide: update Yavin.
    Unsupported,
    /// The file could not be read right now -- locked, busy, out of handles. Retried first;
    /// never moved, because trying again later is the fix.
    Unreadable,
}

/// Something found while opening or verifying a store that needs to be known -- and, for
/// some, decided by the user -- but that Local Git never resolves by guessing. The store stays
/// usable and inspectable; nothing it held is deleted.
#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Finding {
    /// A ref update reached the reflog but not `refs.json` (a crash in between). The refs keep
    /// their old values; the update is marked aborted in the reflog, and its target objects stay
    /// in the store, so recovery can offer it. Never completed automatically.
    #[serde(rename_all = "camelCase")]
    InterruptedRefUpdate {
        revision: u64,
        updates: Vec<InterruptedUpdate>,
    },
    /// The reflog ended in half a record (a crash while appending). The whole log was copied to
    /// `quarantine/` and the half record removed, so later appends start on a clean line.
    #[serde(rename_all = "camelCase")]
    TornReflog { quarantined: Option<String> },
    /// The reflog was rewritten after repairing or dropping lines, with the log as it was
    /// copied to `quarantine/` first -- so a repair is never the only copy of what was there.
    /// A read-only open reports the lines and rewrites nothing, and then this is absent.
    #[serde(rename_all = "camelCase")]
    ReflogRewritten { quarantined: Option<String> },
    /// A reflog line held a partial record followed by a whole one (a torn append and the
    /// append after it). The whole one was kept and the partial one dropped; the log as it was
    /// is in `quarantine/`.
    #[serde(rename_all = "camelCase")]
    RepairedReflogLine { detail: String },
    /// A reflog line that could not be read at all, and was dropped. The log as it was is in
    /// `quarantine/`, so nothing is actually gone.
    #[serde(rename_all = "camelCase")]
    DroppedReflogLine { detail: String },
    /// `refs.json` is at a newer revision than the reflog records (reflog records were lost).
    #[serde(rename_all = "camelCase")]
    ReflogBehind { refs: u64, reflog: u64 },
    /// A segment that could not be read, moved to `quarantine/` (writer) or left in place
    /// (read-only). The objects in it are unavailable.
    #[serde(rename_all = "camelCase")]
    UnreadableSegment {
        segment: String,
        /// Which kind of unreadable (LH-4.1): the window says "a newer Yavin wrote this" or
        /// "this file is damaged" or "something else has it open", and those are three
        /// different things to tell someone to do about it.
        cause: SegmentFault,
        reason: String,
        quarantined: Option<String>,
    },
    /// A ref names an object the store does not have. The ref is not rewritten.
    #[serde(rename_all = "camelCase")]
    DanglingRef { name: String, id: String },
    /// An object that fails its hash check (from a full verify).
    #[serde(rename_all = "camelCase")]
    CorruptObject { id: String, detail: String },
    /// An object reachable from a ref that is not in the store (from a full verify).
    #[serde(rename_all = "camelCase")]
    MissingObject { id: String, from: String },
    /// An object reachable from a ref whose bytes are present but cannot be read: a decode or
    /// hash failure, or one over the metadata limit (LH-3.1).
    ///
    /// Deliberately not the same thing as [`Finding::MissingObject`]. An object that is absent
    /// has no children to lose; one that cannot be read may have any number, and treating it
    /// as a leaf is precisely what loses them. GC refuses to run either way, but a reader of
    /// the findings should be able to tell the two apart.
    #[serde(rename_all = "camelCase")]
    UnreadableObject {
        id: String,
        from: String,
        reason: String,
    },
    /// Temporary files of an interrupted write were removed (they were never published).
    #[serde(rename_all = "camelCase")]
    StaleTempsRemoved { count: usize },
    /// A garbage collection stopped partway (LG-09). The store is consistent -- every live
    /// object is in an old or the new segment -- and nothing was deleted; it is rolled back
    /// explicitly before another GC, never finished on its own.
    #[serde(rename_all = "camelCase")]
    InterruptedGc { id: u64, stage: String },
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InterruptedUpdate {
    pub name: String,
    pub old: Option<String>,
    pub new: Option<String>,
}

pub(crate) fn hex(id: &Option<ObjectId>) -> Option<String> {
    id.map(|id| id.to_hex())
}
