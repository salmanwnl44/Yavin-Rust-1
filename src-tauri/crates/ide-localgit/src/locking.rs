//! Taking a lock, in one place.
//!
//! Every lock in this crate is taken the same way, and a poisoned one is fatal: a thread
//! panicked while it held the lock, so the data behind it may be half-written, and continuing
//! with it would corrupt a store rather than fail a request. That is a decision about
//! poisoning, and #30's LH-1 is the issue that makes it -- this module only gives it one home
//! instead of thirty-nine, so changing it later is one edit.
//!
//! Spelling it once is also why REL-3.2's `unwrap_used` deny is affordable here: without it,
//! the crate would carry forty-three copies of the same annotation and the real panics --
//! the ones worth reading -- would be lost among them.

use std::sync::{Mutex, MutexGuard};

/// The lock, held. Panics if it is poisoned (see the module comment).
#[expect(
    clippy::unwrap_used,
    reason = "a poisoned lock means another thread panicked holding it, so the data behind \
              it is not trustworthy; LH-1 decides what to do instead of panicking"
)]
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap()
}

/// What a mutex held, by value, once nothing else can reach it. Panics if it is poisoned.
#[expect(
    clippy::unwrap_used,
    reason = "as `lock`: a poisoned mutex carries data a panicking thread left behind"
)]
pub(crate) fn owned<T>(mutex: Mutex<T>) -> T {
    mutex.into_inner().unwrap()
}
