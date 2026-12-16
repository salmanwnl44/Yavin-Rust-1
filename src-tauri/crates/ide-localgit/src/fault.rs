//! Simulated crashes at every durable boundary, and simulated I/O errors, for tests.
//!
//! A crash is a panic at the armed point: everything after it -- including the clean-up an
//! ordinary error would run -- does not happen, exactly as when the process dies there. Tests
//! catch the panic, drop what they held (which releases the writer lock, as a dead process
//! would) and reopen the store. Without the `fault-injection` feature (or `cfg(test)`) every
//! point compiles to nothing.

// REL-3.2: this module is test scaffolding -- a fault point *is* a panic, and the rest of it
// is armed and read from tests. The crate's deny does not fit it, and the crate root cannot
// exempt it with `cfg_attr(feature = "fault-injection", ...)`: the integration tests build the
// crate with that feature on, so such an exemption would switch the lint off for the real code
// as well. An attribute on this module alone exempts exactly this file.
#![allow(clippy::unwrap_used, clippy::expect_used)]

/// Where a crash can be simulated, in the order a commit passes them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FaultPoint {
    /// The temporary segment exists, with its header only.
    SegmentTempCreated,
    /// Some objects are in the temporary segment, no index yet.
    SegmentPartlyWritten,
    /// The whole temporary segment is written, not yet synced.
    SegmentWritten,
    /// Synced, not yet renamed into `objects/`.
    SegmentSynced,
    /// Published in `objects/`; nothing refers to it yet.
    SegmentRenamed,
    /// Half a reflog line is on disk.
    ReflogPartlyAppended,
    /// The reflog records the update; `refs.json` does not yet.
    ReflogAppended,
    /// `refs.json` holds the update; the in-memory state does not yet.
    RefsWritten,
    /// GC: the live objects are copied into a new segment; no old segment is retired yet.
    GcCopied,
    /// GC: the old segments are in quarantine; the journal does not say done yet.
    GcRetired,
    /// Undoing a failed streamed entry, before the file is put back (LH-4.4). Armed with
    /// `arm_error`, this is the only way to reach the writer's poisoned state: a truncation that
    /// fails leaves bytes in the file that nothing can account for, and `finish` must then refuse
    /// rather than publish a segment whose index describes a file that is not there.
    SegmentEntryUndone,
    /// The reflog's single `write_all` (LH-2.1). An **error** point, not a crash point: a
    /// failed write is not a dead process, and the difference is the whole subject -- a
    /// process that dies leaves the fragment for recovery, while a write that returns an
    /// error must leave the file as it was.
    ReflogWrite,
    /// The reflog's `sync_data`, after a write that reported success (LH-2.1). Also an error
    /// point. The bytes may be in the page cache and are not durable, so this is treated
    /// exactly like a failed write.
    ReflogSync,
    /// Cutting the reflog back after a failed append (LH-2.1). Also an error point, and the
    /// only way to reach the state where a fragment is left that nobody can undo.
    ReflogUndo,
    /// Writing `refs.json`, after the reflog already recorded the update (LH-2.2). An error
    /// point: the log then says a revision happened that `refs.json` does not have, which is
    /// the state the batch has to be taken back out of.
    RefsWrite,
    /// Reading an object out of a segment (LH-3.1). An error point, and it fires once, which
    /// is exactly the transient failure GC retries: a segment held open for a moment by a
    /// backup or an indexer, or one open handle too many.
    ObjectRead,
}

#[cfg(any(test, feature = "fault-injection"))]
mod armed {
    use super::FaultPoint;
    use std::cell::{Cell, RefCell};

    thread_local! {
        pub static POINT: Cell<Option<FaultPoint>> = const { Cell::new(None) };
        // A list, not one point: a test that wants the undo to fail has to arm the write as
        // well, so two have to be armed at once.
        pub static FAILING: RefCell<Vec<FaultPoint>> = const { RefCell::new(Vec::new()) };
    }
}

/// Makes the next pass through `point` on this thread crash.
#[cfg(any(test, feature = "fault-injection"))]
pub fn arm(point: FaultPoint) {
    armed::POINT.with(|armed| armed.set(Some(point)));
}

/// Makes the next pass through `point` on this thread return an I/O error instead of crashing.
///
/// A separate arming from [`arm`] because the two are different events and a test has to be
/// able to say which it means: a crash never returns, an error does, and code that cleans up
/// after an error must not be reachable after a crash.
#[cfg(any(test, feature = "fault-injection"))]
pub fn arm_error(point: FaultPoint) {
    armed::FAILING.with(|armed| armed.borrow_mut().push(point));
}

/// Clears any armed point on this thread, crash or error.
#[cfg(any(test, feature = "fault-injection"))]
pub fn disarm() {
    armed::POINT.with(|armed| armed.set(None));
    armed::FAILING.with(|armed| armed.borrow_mut().clear());
}

/// An error at `point` if one is armed, taken, so it fires once.
#[cfg(any(test, feature = "fault-injection"))]
pub(crate) fn failed(point: FaultPoint) -> std::io::Result<()> {
    let fire = armed::FAILING.with(|armed| {
        let mut armed = armed.borrow_mut();
        match armed.iter().position(|one| *one == point) {
            Some(at) => {
                armed.remove(at);
                true
            }
            None => false,
        }
    });
    if fire {
        return Err(std::io::Error::other(format!(
            "simulated failure at {point:?}"
        )));
    }
    Ok(())
}

#[cfg(not(any(test, feature = "fault-injection")))]
#[inline(always)]
pub(crate) fn failed(_point: FaultPoint) -> std::io::Result<()> {
    Ok(())
}

#[cfg(any(test, feature = "fault-injection"))]
pub(crate) fn hit(point: FaultPoint) {
    let fire = armed::POINT.with(|armed| {
        if armed.get() == Some(point) {
            armed.set(None);
            true
        } else {
            false
        }
    });
    if fire {
        panic!("simulated crash at {point:?}");
    }
}

#[cfg(not(any(test, feature = "fault-injection")))]
#[inline(always)]
pub(crate) fn hit(_point: FaultPoint) {}

/// A test's hook into a file read: called after a file's bytes were read and before its
/// metadata is checked again, with the path and the attempt (0, then 1 on the retry). Tests
/// change, delete or lock the file here to exercise the snapshot's race detection. Hooks are
/// keyed by path, so tests running in parallel (in other temp directories) never see each
/// other's.
#[cfg(any(test, feature = "fault-injection"))]
pub mod read_hook {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, OnceLock};

    type Hook = Arc<dyn Fn(&Path, u32) + Send + Sync>;

    fn hooks() -> &'static Mutex<HashMap<PathBuf, Hook>> {
        static HOOKS: OnceLock<Mutex<HashMap<PathBuf, Hook>>> = OnceLock::new();
        HOOKS.get_or_init(Default::default)
    }

    /// Calls `hook` whenever the file at `path` has just been read.
    pub fn set(path: &Path, hook: impl Fn(&Path, u32) + Send + Sync + 'static) {
        hooks()
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), Arc::new(hook));
    }

    pub fn clear(path: &Path) {
        hooks().lock().unwrap().remove(path);
    }

    pub(crate) fn run(path: &Path, attempt: u32) {
        let hook = hooks().lock().unwrap().get(path).cloned();
        if let Some(hook) = hook {
            hook(path, attempt);
        }
    }
}

#[cfg(not(any(test, feature = "fault-injection")))]
pub(crate) mod read_hook {
    #[inline(always)]
    pub(crate) fn run(_path: &std::path::Path, _attempt: u32) {}
}
