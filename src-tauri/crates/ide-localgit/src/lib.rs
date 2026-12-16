//! Yavin Local Git: a workspace-scoped, content-addressed local history store.
//!
//! It is not real Git and never touches it: nothing here runs `git`, reads or writes `.git`, or
//! knows about the real index, branches or remotes. A store lives in Yavin's private data
//! directory, one per workspace, and holds immutable objects (blobs, trees, workspace roots,
//! commits) in segment files, plus a small atomically replaced `refs.json` and an append-only
//! reflog. See ARCHITECTURE.md, "Local Git".
//!
//! LG-01 is the storage foundation; LG-02 adds snapshots of the workspace -- the disk, and the
//! disk with unsaved documents applied -- and status against Local HEAD (`snapshot`, `scan`,
//! `exclude`, `status`). Commits made by people, branches and everything that builds on them
//! come in later phases on top of these APIs.

// REL-3.2: this crate is the Local History store -- it parses its own on-disk objects, refs
// and segments, so a panic here is a crash on bytes a previous release, a crashed write or a
// half-filled disk left behind. Every panic left is justified in place with a reason, and a
// new one has to be argued for rather than typed.
//
// The lints cannot live in Cargo.toml: this crate inherits the workspace lint table with
// `lints.workspace = true`, and cargo refuses a `[lints.clippy]` table beside it ("cannot
// override `workspace.lints` in `lints`"). A crate-root attribute scopes them the same way
// and keeps the inherited table.
//
// Tests stay readable: an unwrap in a test is a failed assertion with a worse message, not a
// crash in front of anyone.
#![deny(clippy::unwrap_used, clippy::expect_used)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

pub mod ai;
pub mod branches;
pub mod compare;
pub mod diff;
pub mod error;
pub mod exclude;
pub mod fault;
pub mod finding;
pub mod fixed;
pub mod gc;
pub mod gitblob;
pub mod history;
pub mod id;
pub mod index;
pub mod locking;
pub mod merge;
pub mod merge3;
pub mod object;
pub mod odb;
pub mod operation;
pub mod promote;
pub mod reflog;
pub mod refs;
pub mod repository;
pub mod reset;
pub mod restore;
pub mod revert;
pub mod scan;
pub mod segment;
pub mod snapshot;
pub mod stash;
pub mod status;
pub mod switch;
pub mod transition;
pub mod workspace;

pub use error::{LgError, Result};
pub use finding::{Finding, InterruptedUpdate, SegmentFault};
pub use id::{hash_blob_stream, hash_object, ObjectHasher, ObjectId, ObjectKind};
pub use object::{
    Author, Commit, EntryKind, EntryName, FolderId, LinkKind, Root, Source, Stored, Tree, TreeEntry,
};
pub use reflog::ReflogRecord;
pub use refs::{Head, RefName, RefUpdate, RefsState};
pub use repository::{
    FolderRecord, Mode, Object, OpenOptions, ReadOnlyReason, Repository, WorkspaceMeta, WriteTxn,
    DEFAULT_MAX_BLOB_BYTES, FORMAT_VERSION,
};
pub use scan::{Problem, Untouchable, UntouchableDir, UntouchableRule, RACY_WINDOW_NS};
pub use snapshot::{
    Control, FolderRoot, FullReason, ObjectIdText, OverlayInput, OverlayRecord, Progress,
    RequestedMode, ScanMode, Snapshot, SnapshotEngine, SnapshotRequest, UntitledInput,
    UntitledRecord, WatchedChange, FULL_EVERY, FULL_EVERY_SNAPSHOTS,
};
pub use status::{ChangeKind, EntryClass, MemoryState, Status, StatusEntry};
pub use workspace::{resource_id_of, FolderSpec, WorkspaceSpec};
