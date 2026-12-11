//! One file, several Yavin windows: read-modify-write that does not lose the other window's
//! change.
//!
//! Every window is its own process, and the files Yavin keeps about itself -- trust decisions,
//! capability grants, the session, the extension inventory -- are each read, changed in memory
//! and written back whole. Two windows doing that at once both read the same contents, and the
//! second rename wins: whatever the first one decided is gone, with nothing on screen to say
//! so. `durable.rs` already makes each write all-or-nothing; what is missing is making the
//! *read and the write together* one step that no other window can interleave with.
//!
//! ```text
//! <folder>/state.json            the document itself, replaced atomically (durable.rs)
//! <folder>/state.json.lock       this layer's own file: the OS lock, and the generation
//! ```
//!
//! The lock is an OS file lock (`File::try_lock`), the same mechanism Local Git's writer lock
//! uses, so it is released by the operating system when a window dies -- a window killed
//! mid-save blocks nobody. `update` takes it exclusively, re-reads the file *under it*, runs
//! the caller's change on what it found, writes, and lets go; a change can therefore never be
//! based on contents that have already been replaced.
//!
//! The generation is eight little-endian bytes at the start of the lock file, bumped by every
//! write. It is there, and not in the document, because the documents' formats are not this
//! layer's to change: `registry-state.json`'s bytes are fixed so that a Yavin rolled back
//! still reads what this one wrote, and `trusted-folders.txt` is a hand-readable list of
//! tab-separated lines. Keeping the counter beside them means an unchanged-since check is one
//! eight-byte read instead of parsing a document, which is what makes `read` cheap enough for
//! the window to call whenever it likes.
//!
//! `std` has no timed file lock -- `File::lock` waits for as long as it takes -- so a jammed
//! peer would turn into a save that never returns. Every acquisition here is a `try_lock` loop
//! bounded by a deadline, and gives up with `StoreError::Busy`.

use crate::durable::{self, read_versioned, sweep_stale_temps, write_durably};
// The age at which one of Yavin's own temporary files is certainly a crash's leavings and
// not a write in progress. Unlike Local Git, where the one writer holds the store open and
// so can only ever sweep its own, these folders are shared by every window at once.
use crate::recovery::STALE_TEMP_AGE;
use std::cell::Cell;
use std::fs::{File, TryLockError};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long an acquisition waits for another window before giving up with `StoreError::Busy`.
/// Long enough that a peer part way through a save is waited for, short enough that a jammed
/// one is reported rather than endured.
pub const LOCK_WAIT: Duration = Duration::from_secs(5);
/// Attempts that yield rather than sleep, so two windows that merely brushed past each other
/// do not pay a sleep for it.
const SPINS: u32 = 16;
const BACKOFF_START: Duration = Duration::from_micros(200);
const BACKOFF_MAX: Duration = Duration::from_millis(20);

/// How one document's bytes become a `T` and back.
///
/// Function pointers rather than a `Serialize`/`DeserializeOwned` bound because the documents
/// this has to carry are not all serde's to describe: one is a tab-separated text file, and
/// another's byte layout is fixed for the sake of a Yavin rolled back to an older release.
/// Reading corrupt and newer-than-this files is `durable::read_versioned`'s job, not a
/// codec's.
pub struct Codec<T> {
    /// The version this code writes.
    pub current: u32,
    /// How the document's text states its version.
    pub version_of: durable::VersionOf,
    /// Reads any version up to `current` into the current shape, or fails.
    pub parse: fn(&str, u32) -> Option<T>,
    /// The bytes to write.
    pub encode: fn(&T) -> Result<Vec<u8>, String>,
}

impl<T: serde::Serialize> Codec<T> {
    /// A codec for a JSON document with a top-level numeric `version`, written as pretty JSON.
    pub fn json(current: u32, parse: fn(&str, u32) -> Option<T>) -> Codec<T> {
        Codec {
            current,
            version_of: durable::json_version,
            parse,
            encode: encode_json::<T>,
        }
    }
}

fn encode_json<T: serde::Serialize>(value: &T) -> Result<Vec<u8>, String> {
    serde_json::to_string_pretty(value)
        .map(|text| text.into_bytes())
        .map_err(|error| error.to_string())
}

/// Why a shared store would not do what was asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    /// Another window held the file for longer than this store waits. Nothing was written, and
    /// trying again later is reasonable -- unlike every other case here.
    Busy,
    /// The document could be neither read nor set aside, so it was not written over: it is
    /// still where it was, and overwriting it would destroy the only copy of something that
    /// might yet be recovered by hand.
    NotWritable,
    /// The document moved on since the generation this change was based on. Nothing was
    /// written; read it again and decide afresh.
    Stale { expected: u64, found: u64 },
    /// The file system refused.
    Io(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Busy => write!(
                f,
                "another window is saving this file and did not finish in time; nothing was changed"
            ),
            StoreError::NotWritable => write!(
                f,
                "this file could not be read and was left exactly as it is, so the change was not saved"
            ),
            StoreError::Stale { expected, found } => write!(
                f,
                "this file was changed by another window (generation {found}, not {expected}); nothing was saved"
            ),
            StoreError::Io(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for StoreError {}

/// The value last read, and the generation it was read at.
struct Cached<T> {
    value: Arc<T>,
    generation: u64,
}

type Observer<T> = Arc<dyn Fn(&T) + Send + Sync>;

/// One document, shared by every Yavin window on the machine.
pub struct SharedStore<T> {
    file: PathBuf,
    /// The lock and the counter, the same ones any other holder of this document takes.
    lock: DocumentLock,
    codec: Codec<T>,
    cached: Mutex<Option<Cached<T>>>,
    observers: Mutex<Vec<Observer<T>>>,
}

/// Which kind of OS lock to take: exclusive to write, shared to read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hold {
    Exclusive,
    Shared,
}

fn guard<'a, X>(lock: &'a Mutex<X>) -> std::sync::MutexGuard<'a, X> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The lock-and-generation file beside `file`.
fn lock_path(file: &Path) -> PathBuf {
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("store");
    file.with_file_name(format!("{name}.lock"))
}

/// The generation in an open lock file: `Some(0)` when nothing has been written through it
/// yet, `None` when it could not be read at all -- on Windows that is what reading a range
/// another process has locked gives, which is to say "a write is happening right now", and the
/// caller's answer to it is to read the document properly rather than to trust a cache.
fn generation_in(handle: &File) -> Option<u64> {
    let mut source = handle;
    source.seek(SeekFrom::Start(0)).ok()?;
    let mut bytes = [0u8; 8];
    match source.read_exact(&mut bytes) {
        Ok(()) => Some(u64::from_le_bytes(bytes)),
        // Empty, or a count torn by a crash: nothing has been written that can be trusted.
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => Some(0),
        Err(_) => None,
    }
}

/// A small fixed offset, in eighths, different for every thread and every process, added to
/// each backoff so that two windows which once collided do not go on colliding in step.
///
/// An OS file lock has no queue: whoever asks at the right instant wins. Contenders sleeping
/// to one schedule can therefore keep losing to each other for far longer than the total work
/// would suggest, which is how eight windows saving at once can exhaust a five-second wait
/// between them. Deterministic rather than random: these only have to differ from one another,
/// not to be unguessable.
fn backoff_spread() -> u32 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    std::thread::current().id().hash(&mut hasher);
    std::process::id().hash(&mut hasher);
    (hasher.finish() % 8) as u32
}

fn set_generation(handle: &File, generation: u64) -> Result<(), String> {
    let mut sink = handle;
    sink.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    sink.write_all(&generation.to_le_bytes())
        .map_err(|e| e.to_string())?;
    sink.flush().map_err(|e| e.to_string())?;
    handle.sync_all().map_err(|e| e.to_string())
}

/// The generation counter of a document held for writing, as [`DocumentLock::held`] hands it to
/// its caller.
pub struct Generation<'a> {
    handle: &'a File,
    at: Cell<u64>,
}

impl Generation<'_> {
    /// The count as it stands: what a reader would see now.
    pub fn now(&self) -> u64 {
        self.at.get()
    }

    /// Moves the count on, and returns what it now says.
    ///
    /// Called *before* the write it describes, not after: a write that then fails leaves the
    /// count one ahead of a document that was not changed, which costs other windows one
    /// re-read they did not need. The other order risks the opposite and worse -- a document
    /// written, a count that failed to move, and every other window going on trusting a cache
    /// of something that has in fact changed.
    pub fn moving_on(&self) -> Result<u64, String> {
        let next = self.at.get().wrapping_add(1);
        set_generation(self.handle, next)?;
        self.at.set(next);
        Ok(next)
    }
}

/// The lock two Yavin windows share over one document, and the generation counter beside it.
///
/// [`SharedStore`] is this plus a codec, and is what almost everything wants. This is for the
/// document whose *reading* is too particular for a codec to express: the extension inventory
/// falls back to a last-good copy, keeps what it cannot read byte for byte and never rebuilds
/// over it (EXT-21), and is written as two files rather than one. None of that fits
/// `Codec::parse`, which returns `Option<T>` and whose failure means "set it aside".
///
/// What such a document must still share is the lock and the counter. Two implementations of
/// "the lock over this file" is the one thing this layer exists to prevent, so there is one,
/// and `SharedStore` is built on it too.
pub struct DocumentLock {
    lock_file: PathBuf,
    wait: Duration,
}

impl DocumentLock {
    /// The lock for the document at `file`. Creates nothing until it is taken.
    pub fn beside(file: &Path) -> DocumentLock {
        DocumentLock {
            lock_file: lock_path(file),
            wait: LOCK_WAIT,
        }
    }

    /// The same lock, waiting at most `wait` for another window before reporting `Busy`.
    pub fn waiting_up_to(mut self, wait: Duration) -> DocumentLock {
        self.wait = wait;
        self
    }

    /// The generation the lock file states, without taking the lock.
    ///
    /// `None` means "no idea", never "unchanged": on Windows that is what reading a range
    /// another process has locked gives, which is to say a write is happening right now.
    pub fn generation(&self) -> Option<u64> {
        match File::open(&self.lock_file) {
            Ok(handle) => generation_in(&handle),
            // No lock file: no window has ever written through this layer.
            Err(error) if error.kind() == ErrorKind::NotFound => Some(0),
            Err(_) => None,
        }
    }

    /// Runs `work` holding the lock exclusively, with the document's generation counter.
    ///
    /// `work` is the only thing that reads or writes the document, and runs with no other
    /// window able to interleave -- which is the whole point of holding this. It moves the
    /// counter itself, with [`Generation::moving_on`], immediately before it writes.
    ///
    /// That is deliberately the caller's call rather than this method's: a caller that reads
    /// under the lock and finds nothing to write must leave the counter alone, or every other
    /// window re-reads the document for a write that never happened. Changing a setting back
    /// to what it already was should cost nothing.
    pub fn held<R>(
        &self,
        work: impl FnOnce(&Generation) -> Result<R, String>,
    ) -> Result<R, StoreError> {
        let held = match self.take(Hold::Exclusive)? {
            Some(held) => held,
            None => return Err(StoreError::Io("the lock file could not be opened".into())),
        };
        let at = generation_in(&held).ok_or_else(|| {
            StoreError::Io("the lock file's generation could not be read".to_string())
        })?;
        let counter = Generation {
            handle: &held,
            at: Cell::new(at),
        };
        let outcome = work(&counter).map_err(StoreError::Io);
        // `counter` borrows the handle and holds nothing of its own, so its borrow ends here;
        // the lock is released by closing the handle, after the work and after any write.
        drop(held);
        outcome
    }

    /// Takes the lock, backing off between attempts.
    ///
    /// `Ok(None)` only for a shared hold whose lock file could not be opened at all -- a folder
    /// that is read-only, say. A read may go ahead unlocked, because `write_durably`'s rename
    /// means it still sees one whole document or another. A write may not: without the lock it
    /// could lose another window's change, which is the one thing this layer is for.
    fn take(&self, how: Hold) -> Result<Option<File>, StoreError> {
        let opened = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.lock_file);
        let handle = match opened {
            Ok(handle) => handle,
            Err(error) => {
                return match how {
                    Hold::Shared => Ok(None),
                    Hold::Exclusive => Err(StoreError::Io(error.to_string())),
                }
            }
        };
        let deadline = Instant::now() + self.wait;
        let mut backoff = BACKOFF_START;
        let mut spins = 0;
        let spread = backoff_spread();
        loop {
            let attempt = match how {
                Hold::Exclusive => handle.try_lock(),
                Hold::Shared => handle.try_lock_shared(),
            };
            match attempt {
                Ok(()) => return Ok(Some(handle)),
                Err(TryLockError::Error(error)) => return Err(StoreError::Io(error.to_string())),
                Err(TryLockError::WouldBlock) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(StoreError::Busy);
                    }
                    if spins < SPINS {
                        spins += 1;
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep((backoff + backoff * spread / 8).min(left));
                        backoff = (backoff * 2).min(BACKOFF_MAX);
                    }
                }
            }
        }
    }
}

impl<T: Default> SharedStore<T> {
    /// A store over `file`. Does not read it: the first `read` or `update` does that.
    pub fn new(file: PathBuf, codec: Codec<T>) -> SharedStore<T> {
        // What a window killed part way through a write leaves behind. Only files carrying
        // `durable.rs`'s own suffix, and only ones old enough that no live write owns them.
        if let Some(folder) = file.parent() {
            sweep_stale_temps(folder, STALE_TEMP_AGE);
        }
        SharedStore {
            lock: DocumentLock::beside(&file),
            file,
            codec,
            cached: Mutex::new(None),
            observers: Mutex::new(Vec::new()),
        }
    }

    /// The same store, waiting at most `wait` for another window. For tests and for callers on
    /// a path where a long wait is worse than reporting `Busy`.
    pub fn waiting_up_to(mut self, wait: Duration) -> SharedStore<T> {
        self.lock = self.lock.waiting_up_to(wait);
        self
    }

    /// The document this store is over.
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// The generation of the value this store last read. 0 before it has read anything.
    pub fn generation(&self) -> u64 {
        guard(&self.cached)
            .as_ref()
            .map_or(0, |cached| cached.generation)
    }

    /// Runs `observer` whenever this store takes on a value it did not have before -- a change
    /// another window made and `reload` picked up, or one this window wrote. Observers are
    /// called with no lock of this store's held, so one may read the store or write to it.
    pub fn on_change(&self, observer: Box<dyn Fn(&T) + Send + Sync>) {
        guard(&self.observers).push(Arc::from(observer));
    }

    /// Reads the document, changes it, and writes it back as one step that no other window can
    /// interleave with: `change` is handed what is on disk at the moment of the write, not
    /// what this window read earlier.
    ///
    /// Nothing is written when the document could be neither read nor set aside
    /// (`NotWritable`), nor when another window held it too long (`Busy`).
    pub fn update<R>(&self, change: impl FnOnce(&mut T) -> R) -> Result<R, StoreError> {
        self.write_locked(None, change).map(|(outcome, _)| outcome)
    }

    /// Writes `value` only if the document is still at generation `since` -- the generation
    /// `snapshot` handed out. For a change decided away from the lock: shown to the user in a
    /// dialog, say, and saved when they are done. `Stale` means another window got there
    /// first, and the caller has to decide again rather than silently overwrite.
    ///
    /// Returns the generation written.
    pub fn save_if_unchanged(&self, since: u64, value: T) -> Result<u64, StoreError> {
        self.write_locked(Some(since), |current| *current = value)
            .map(|((), generation)| generation)
    }

    /// The document's current value, re-read only if another window has written since this
    /// store last looked. The cheap path: an unchanged generation costs one eight-byte read.
    pub fn read(&self) -> Result<Arc<T>, StoreError> {
        self.snapshot().map(|(value, _)| value)
    }

    /// The current value together with the generation it is at, for `save_if_unchanged`.
    pub fn snapshot(&self) -> Result<(Arc<T>, u64), StoreError> {
        if let Some(generation) = self.lock.generation() {
            let cached = guard(&self.cached);
            if let Some(entry) = cached.as_ref().filter(|e| e.generation == generation) {
                return Ok((Arc::clone(&entry.value), entry.generation));
            }
        }
        self.read_locked()
    }

    /// Whether another window has written since this store last read, by the count beside the
    /// document and no read of the document at all.
    ///
    /// `false` when the count cannot be read. That is "no idea" rather than "unchanged", and a
    /// poll's answer to not knowing is to ask again on its next tick -- not to re-read every
    /// document it watches every time a lock file is momentarily unavailable.
    pub fn written_elsewhere(&self) -> bool {
        self.lock
            .generation()
            .is_some_and(|on_disk| on_disk != self.generation())
    }

    /// Reads the document again if another window has written since this store last read, and
    /// says whether it took anything on.
    ///
    /// For a supervisor that looks every so often (WS-6.4): when nothing has moved this is one
    /// eight-byte read and nothing else, which is what makes looking often affordable. The
    /// observers hear about it through `reload`, as they do for any other change.
    pub fn reload_if_written_elsewhere(&self) -> bool {
        self.written_elsewhere() && self.reload().is_ok()
    }

    /// Reads the document whatever the generation says, and tells the observers when the
    /// generation moved. For the tick that goes and looks: a document replaced by hand, or a
    /// backup restored over it, changes without any window bumping the count, and only a read
    /// that does not trust the count picks that up.
    pub fn reload(&self) -> Result<Arc<T>, StoreError> {
        self.read_locked().map(|(value, _)| value)
    }

    /// Reads the document under a shared lock, caches it, and announces a change.
    fn read_locked(&self) -> Result<(Arc<T>, u64), StoreError> {
        let held = self.lock.take(Hold::Shared)?;
        // Read the generation from the handle that holds the lock: no write can be part way
        // through while this is held, so the count and the document are the same moment.
        let generation = held.as_ref().and_then(generation_in).unwrap_or(0);
        let loaded = read_versioned(
            &self.file,
            self.codec.current,
            self.codec.version_of,
            self.codec.parse,
        );
        let value = Arc::new(loaded.value().unwrap_or_default());
        drop(held);
        let moved = self.remember(Arc::clone(&value), generation);
        if moved {
            self.announce(&value);
        }
        Ok((value, generation))
    }

    fn write_locked<R>(
        &self,
        expected: Option<u64>,
        change: impl FnOnce(&mut T) -> R,
    ) -> Result<(R, u64), StoreError> {
        let held = match self.lock.take(Hold::Exclusive)? {
            Some(held) => held,
            // `take_lock` only ever reports no handle for a shared hold.
            None => return Err(StoreError::Io("the lock file could not be opened".into())),
        };
        let generation = generation_in(&held).ok_or_else(|| {
            StoreError::Io("the lock file's generation could not be read".to_string())
        })?;
        if let Some(expected) = expected {
            if expected != generation {
                return Err(StoreError::Stale {
                    expected,
                    found: generation,
                });
            }
        }
        let loaded = read_versioned(
            &self.file,
            self.codec.current,
            self.codec.version_of,
            self.codec.parse,
        );
        // The semantics the stores already have: a document that could not be read, or that
        // was corrupt or newer and could not be moved aside, is left exactly as it is.
        if !loaded.can_replace() {
            return Err(StoreError::NotWritable);
        }
        let mut value = loaded.value().unwrap_or_default();
        let outcome = change(&mut value);
        let bytes = (self.codec.encode)(&value).map_err(StoreError::Io)?;
        let next = generation.wrapping_add(1);
        // The count goes up before the document, deliberately. A failure here means nothing
        // was written at all, which is a clean refusal; a count left one ahead of a document
        // that failed to write only costs other windows one re-read they did not need.
        set_generation(&held, next).map_err(StoreError::Io)?;
        write_durably(&self.file, &bytes).map_err(StoreError::Io)?;
        let value = Arc::new(value);
        self.remember(Arc::clone(&value), next);
        drop(held);
        self.announce(&value);
        Ok((outcome, next))
    }

    /// Caches `value`; true when this store did not already hold that generation.
    fn remember(&self, value: Arc<T>, generation: u64) -> bool {
        let mut cached = guard(&self.cached);
        let moved = cached
            .as_ref()
            .is_none_or(|entry| entry.generation != generation);
        *cached = Some(Cached { value, generation });
        moved
    }

    fn announce(&self, value: &T) {
        // Copied out so that an observer is free to call back into this store.
        let observers: Vec<Observer<T>> = guard(&self.observers).clone();
        for observer in observers {
            observer(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_scratch::Scratch;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    /// A document with a counter every window adds to, a list every window appends to, and
    /// bulk, so that a half-written one would be unmistakable.
    #[derive(Default, Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
    struct Doc {
        #[serde(default)]
        version: u32,
        #[serde(default)]
        count: u64,
        #[serde(default)]
        notes: Vec<String>,
        #[serde(default)]
        padding: String,
    }

    const DOC_VERSION: u32 = 1;

    fn parse_doc(text: &str, version: u32) -> Option<Doc> {
        if version > DOC_VERSION {
            return None;
        }
        serde_json::from_str(text).ok()
    }

    fn encode_doc(doc: &Doc) -> Result<Vec<u8>, String> {
        let mut written = doc.clone();
        written.version = DOC_VERSION;
        serde_json::to_vec(&written).map_err(|error| error.to_string())
    }

    fn codec() -> Codec<Doc> {
        Codec {
            current: DOC_VERSION,
            version_of: durable::json_version,
            parse: parse_doc,
            encode: encode_doc,
        }
    }

    fn temp(label: &str) -> Scratch {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().canonicalize().unwrap().join(format!(
            "yavin-shared-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch::new(dir)
    }

    /// A store over `<dir>/state.json`, standing in for one window.
    fn window(dir: &Path) -> SharedStore<Doc> {
        SharedStore::new(dir.join("state.json"), codec())
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Keeps asking until it is not `Busy`, and returns what finally came back.
    ///
    /// `Busy` after the deadline is this layer's contract, not a fault in it: a lock shared by
    /// every window cannot promise that contention never happens, and a bounded wait is the
    /// whole reason a window never hangs on a lock another window is holding. So the tests do
    /// what a real caller has to do -- decide for themselves how long they are willing to keep
    /// trying -- and the property they prove is the one that matters: every change reported as
    /// saved is in the final document, and with retries every change is reported as saved.
    ///
    /// Retrying cannot apply a change twice: an attempt that comes back `Busy` never took the
    /// lock, so it never ran the closure at all. Anything other than `Busy` is a real failure
    /// and is raised at once rather than retried.
    fn insisting<R>(what: &str, mut attempt: impl FnMut() -> Result<R, StoreError>) -> R {
        let deadline = Instant::now() + Duration::from_secs(180);
        let mut attempts = 0usize;
        loop {
            attempts += 1;
            match attempt() {
                Ok(outcome) => return outcome,
                Err(StoreError::Busy) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                Err(error) => panic!("{what} gave up after {attempts} attempts: {error}"),
            }
        }
    }

    // --- a real second process -------------------------------------------------------------
    //
    // The lock has to be the operating system's, not this process's, so the tests that matter
    // most run a second process: this same test binary, with one ignored test selected and the
    // task in an environment variable. An in-process thread would prove far less -- most of
    // all for the window that dies holding the lock.

    const CHILD_TASK: &str = "YAVIN_SHARED_STORE_CHILD_TASK";
    const CHILD_UPDATES: u64 = 40;

    #[test]
    #[ignore = "a helper the concurrency tests run as a second process, never part of the suite"]
    fn second_process_task() {
        let Ok(task) = std::env::var(CHILD_TASK) else {
            return;
        };
        let (kind, folder) = task.split_once('|').expect("a task and a folder");
        let folder = PathBuf::from(folder);
        let file = folder.join("state.json");
        match kind {
            // Take the lock, say so, and keep it until this process is killed.
            "hold" => {
                let handle = File::options()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(lock_path(&file))
                    .expect("the lock file");
                handle.lock().expect("the lock");
                std::fs::write(folder.join("ready"), b"1").unwrap();
                // Long enough for the test, short enough that one left behind by a test that
                // failed before killing it goes away on its own.
                std::thread::sleep(Duration::from_secs(60));
            }
            // Add to the counter as fast as it can, while this process's parent does too.
            "bump" => {
                let store = window(&folder);
                std::fs::write(folder.join("ready"), b"1").unwrap();
                for _ in 0..CHILD_UPDATES {
                    insisting("an increment", || store.update(|doc| doc.count += 1));
                }
                std::fs::write(folder.join("done"), b"1").unwrap();
            }
            other => panic!("unknown task {other}"),
        }
    }

    fn second_process(kind: &str, folder: &Path) -> Child {
        Command::new(std::env::current_exe().expect("this test binary"))
            .args([
                "shared_store::tests::second_process_task",
                "--exact",
                "--ignored",
                "--test-threads=1",
            ])
            .env(CHILD_TASK, format!("{kind}|{}", folder.display()))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("a second process")
    }

    fn wait_for(marker: &Path, within: Duration) -> bool {
        let deadline = Instant::now() + within;
        while Instant::now() < deadline {
            if marker.exists() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    // --- WS-6.4: looking for another window's write ------------------------------------------

    /// What a change supervisor's tick costs when nothing has happened, and what it finds when
    /// something has: the two halves of the same question, in one test because the answer to
    /// either alone would be half the story.
    #[test]
    fn a_window_can_ask_whether_another_has_written_without_reading_the_document() {
        let dir = temp("looking");
        let one = window(&dir);
        let two = window(&dir);
        one.update(|doc| doc.notes.push("one".into())).unwrap();
        // Two has never read, so it is behind whatever is there -- including the empty document
        // of a folder nobody has written in.
        assert!(two.written_elsewhere(), "two has not read this yet");
        assert!(two.reload_if_written_elsewhere(), "so it takes it on");
        assert_eq!(two.read().unwrap().notes, vec!["one".to_string()]);

        // Now it is current, and looking again finds nothing and reads nothing.
        assert!(!two.written_elsewhere(), "nothing has moved since");
        assert!(
            !two.reload_if_written_elsewhere(),
            "so there is nothing to do"
        );

        // One window's own write does not make it behind itself.
        one.update(|doc| doc.notes.push("again".into())).unwrap();
        assert!(!one.written_elsewhere(), "it wrote that itself");
        assert!(two.written_elsewhere(), "but two has not seen it");
    }

    /// Two writes between two looks are one change, not two: a tick reports what it found, not
    /// how many times it was missed.
    #[test]
    fn two_writes_between_two_looks_are_one_change() {
        let dir = temp("twice");
        let one = window(&dir);
        let two = window(&dir);
        two.read().unwrap();

        one.update(|doc| doc.notes.push("first".into())).unwrap();
        one.update(|doc| doc.notes.push("second".into())).unwrap();

        assert!(two.reload_if_written_elsewhere(), "it found the change");
        assert_eq!(
            two.read().unwrap().notes,
            vec!["first".to_string(), "second".to_string()],
            "and it has both writes, not just the last one it was told about"
        );
        assert!(
            !two.reload_if_written_elsewhere(),
            "and there is nothing left to find"
        );
    }

    // --- what goes wrong today -------------------------------------------------------------

    #[test]
    fn two_windows_interleaving_do_not_lose_each_other_s_change() {
        let dir = temp("interleave");
        let one = window(&dir);
        let two = window(&dir);

        // Each window reads before it writes, and they take turns. Today both would have read
        // the same contents and the second rename would have thrown the first away.
        one.update(|doc| doc.notes.push("one-first".into()))
            .unwrap();
        two.update(|doc| doc.notes.push("two-first".into()))
            .unwrap();
        one.update(|doc| doc.notes.push("one-second".into()))
            .unwrap();
        two.update(|doc| doc.notes.push("two-second".into()))
            .unwrap();

        let all = ["one-first", "two-first", "one-second", "two-second"];
        // A third window, with nothing cached, reads what is actually on disk.
        assert_eq!(window(&dir).read().unwrap().notes, all);
        // And each of the two sees the other's writes rather than its own last value.
        assert_eq!(one.read().unwrap().notes, all);
        assert_eq!(two.read().unwrap().notes, all);
        assert_eq!(one.generation(), 4, "one write each, counted once");
    }

    #[test]
    fn every_window_the_machine_can_run_at_once_lands_every_increment() {
        let dir = temp("threads");
        // As many writers as the machine can genuinely run at once. Eight threads fighting
        // over two cores is not the contention this design is for, and a test that cannot be
        // reproduced on the machine that runs it is not much of a test. The total number of
        // increments is fixed whatever the core count, so what the final count proves -- that
        // every increment reported as saved is in the document -- does not change with it.
        let windows = std::thread::available_parallelism().map_or(2, |cores| cores.get());
        let windows = windows.clamp(2, 8) as u64;
        let rounds = 800 / windows;
        let total = windows * rounds;
        std::thread::scope(|scope| {
            for _ in 0..windows {
                scope.spawn(|| {
                    // Its own store, its own lock file handle per update: threads contend for
                    // the operating system's lock exactly as separate processes do.
                    let store = window(&dir);
                    for _ in 0..rounds {
                        // Eight windows all saving at once is exactly the contention the
                        // deadline exists for, and on a loaded machine some of these attempts
                        // do come back `Busy`. Insisting is what a caller must do; the count
                        // below is what proves no accepted increment was lost on the way.
                        insisting("an increment", || store.update(|doc| doc.count += 1));
                    }
                });
            }
        });
        assert_eq!(
            window(&dir).read().unwrap().count,
            total,
            "{windows} windows times {rounds} increments each"
        );
    }

    #[test]
    fn a_second_process_writing_the_same_file_loses_nothing() {
        let dir = temp("two-processes");
        let store = window(&dir);
        let mut child = second_process("bump", &dir);
        assert!(
            wait_for(&dir.join("ready"), Duration::from_secs(60)),
            "the second process did not start"
        );
        for _ in 0..CHILD_UPDATES {
            insisting("an increment", || store.update(|doc| doc.count += 1));
        }
        assert!(
            wait_for(&dir.join("done"), Duration::from_secs(120)),
            "the second process did not finish"
        );
        child.wait().unwrap();
        assert_eq!(window(&dir).read().unwrap().count, CHILD_UPDATES * 2);
    }

    #[test]
    fn a_reader_never_sees_part_of_a_document() {
        let dir = temp("torn");
        let chunk = 256;
        // Enough interleaved rounds to catch a torn read many times over; the writer waits
        // for a read after each one, so more rounds buy coverage only at the cost of time.
        let rounds = 60u64;
        let writing = std::sync::atomic::AtomicBool::new(true);
        let seen = AtomicUsize::new(0);
        let readers_that_gave_up = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let reader = window(&dir);
                    let mut highest = 0;
                    // A net, not a budget: these stop when the writer says it has finished,
                    // and this only keeps them from reading for ever if the writer dies
                    // holding its own assertion. Generous, so that on a machine too loaded
                    // to finish in time the failure comes from the counted floor below --
                    // which says how many reads there were -- and not from here.
                    let deadline = Instant::now() + Duration::from_secs(600);
                    while writing.load(Ordering::Relaxed) && Instant::now() < deadline {
                        // `reload` reads the file every time rather than trusting the count:
                        // the reads and the writes really do overlap.
                        let doc = insisting("a read", || reader.reload());
                        assert_eq!(
                            doc.padding.len() as u64,
                            doc.count * chunk,
                            "a document read with its two halves disagreeing"
                        );
                        assert!(doc.count >= highest, "the counter went backwards");
                        highest = doc.count;
                        seen.fetch_add(1, Ordering::Relaxed);
                    }
                    if writing.load(Ordering::Relaxed) {
                        readers_that_gave_up.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
            let writer = window(&dir);
            for round in 1..=rounds {
                let before = seen.load(Ordering::Relaxed);
                insisting("a write", || {
                    writer.update(|doc| {
                        doc.count = round;
                        doc.padding = "x".repeat((round * chunk) as usize);
                    })
                });
                // Give the readers a window after each write instead of taking the lock
                // straight back. A writer that never lets go can starve a shared reader
                // indefinitely -- no amount of asking wins a lock that is never free at the
                // moment you ask -- and this test is about what a reader sees, not about who
                // wins. The window is short and the writer gives up on it rather than
                // insisting, so a slow reader costs time here and is reported by the counted
                // floor below; it never wedges the writer. The window has to stay small
                // enough that reads still land while a write is in flight, which the
                // mutation in this module's notes is what actually checks.
                let window = Instant::now() + Duration::from_secs(5);
                while seen.load(Ordering::Relaxed) == before && Instant::now() < window {
                    std::thread::sleep(Duration::from_micros(200));
                }
            }
            writing.store(false, Ordering::Relaxed);
        });
        // Counted and asserted rather than assumed, and the number is in the message. The
        // floor is deliberately well under one read per write: how many reads two threads
        // manage while a writer keeps taking the lock is a throughput, and a loaded machine
        // does not owe anybody one. What must never happen is a run where a reader got in
        // zero times, which would pass every other assertion here while proving nothing --
        // so that fails loudly, as starvation, and says how many reads there were.
        let reads = seen.load(Ordering::Relaxed);
        let floor = (rounds / 4) as usize;
        assert!(
            reads >= floor,
            "only {reads} whole reads against {rounds} writes, needing {floor}: \
             the readers were starved of the lock"
        );
        assert_eq!(
            readers_that_gave_up.load(Ordering::Relaxed),
            0,
            "a reader ran out its own budget instead of reading until the writer was done, \
             after {reads} whole reads"
        );
        assert_eq!(window(&dir).read().unwrap().count, rounds);
        // Nothing was ever found corrupt: no reader saw a document that did not parse.
        assert_eq!(names(&dir), ["state.json", "state.json.lock"]);
    }

    // --- the generation --------------------------------------------------------------------

    #[test]
    fn a_write_based_on_a_generation_that_has_moved_is_refused() {
        let dir = temp("stale");
        let one = window(&dir);
        let two = window(&dir);
        one.update(|doc| doc.notes.push("agreed".into())).unwrap();

        // One window reads, and decides what to write away from the lock -- a dialog, say.
        let (value, generation) = one.snapshot().unwrap();
        let mut decided = (*value).clone();
        decided
            .notes
            .push("decided while the dialog was open".into());

        // The other window changes the file in the meantime.
        two.update(|doc| doc.notes.push("from the other window".into()))
            .unwrap();

        assert_eq!(
            one.save_if_unchanged(generation, decided.clone()),
            Err(StoreError::Stale {
                expected: generation,
                found: generation + 1
            })
        );
        // Refused, and nothing written: the other window's change is still there.
        assert_eq!(
            window(&dir).read().unwrap().notes,
            ["agreed", "from the other window"]
        );

        // Reading again and deciding again does go through.
        let (value, generation) = one.snapshot().unwrap();
        let mut decided = (*value).clone();
        decided.notes.push("decided again".into());
        assert_eq!(one.save_if_unchanged(generation, decided).unwrap(), 3);
        assert_eq!(
            window(&dir).read().unwrap().notes,
            ["agreed", "from the other window", "decided again"]
        );
    }

    #[test]
    fn an_unchanged_generation_is_not_read_through_the_document_again() {
        static PARSES: AtomicUsize = AtomicUsize::new(0);
        fn counting_parse(text: &str, version: u32) -> Option<Doc> {
            PARSES.fetch_add(1, Ordering::Relaxed);
            parse_doc(text, version)
        }
        fn counting_codec() -> Codec<Doc> {
            Codec {
                parse: counting_parse,
                ..codec()
            }
        }

        let dir = temp("cache");
        let file = dir.join("state.json");
        let one = SharedStore::new(file.clone(), counting_codec());
        one.update(|doc| doc.count = 7).unwrap();
        let after_write = PARSES.load(Ordering::Relaxed);

        for _ in 0..20 {
            assert_eq!(one.read().unwrap().count, 7);
        }
        assert_eq!(
            PARSES.load(Ordering::Relaxed),
            after_write,
            "an unchanged generation costs no parse at all"
        );

        // Another window writes: the count moves, and the next read does go to the document.
        SharedStore::new(file, counting_codec())
            .update(|doc| doc.count = 8)
            .unwrap();
        let after_other = PARSES.load(Ordering::Relaxed);
        assert_eq!(one.read().unwrap().count, 8);
        assert_eq!(PARSES.load(Ordering::Relaxed), after_other + 1);
        assert_eq!(one.read().unwrap().count, 8);
        assert_eq!(PARSES.load(Ordering::Relaxed), after_other + 1);
    }

    #[test]
    fn the_generation_lives_beside_the_document_and_never_inside_it() {
        let dir = temp("generation");
        let store = window(&dir);
        store.update(|doc| doc.count = 1).unwrap();
        store.update(|doc| doc.count = 2).unwrap();
        store.update(|doc| doc.count = 3).unwrap();
        assert_eq!(store.generation(), 3);
        // Eight little-endian bytes in the sibling file, and the document's own bytes are
        // whatever its codec wrote -- no counter smuggled into a format this layer does not
        // own.
        let lock = std::fs::read(dir.join("state.json.lock")).unwrap();
        assert_eq!(lock, 3u64.to_le_bytes());
        let text = std::fs::read_to_string(dir.join("state.json")).unwrap();
        assert_eq!(text, r#"{"version":1,"count":3,"notes":[],"padding":""}"#);
    }

    // --- a lock nobody lets go of ----------------------------------------------------------

    #[test]
    fn a_lock_held_past_the_deadline_is_refused_rather_than_waited_out() {
        let dir = temp("deadline");
        let file = dir.join("state.json");
        let wait = Duration::from_millis(300);
        let store = SharedStore::new(file.clone(), codec()).waiting_up_to(wait);

        let holder = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path(&file))
            .unwrap();
        holder.lock().unwrap();

        let started = Instant::now();
        let refused = store.update(|doc| doc.count = 1);
        let waited = started.elapsed();
        assert_eq!(refused, Err(StoreError::Busy));
        assert!(waited >= wait, "it did wait for the holder: {waited:?}");
        assert!(waited < wait * 10, "but it did not hang: {waited:?}");
        // A read is bounded the same way, and for the same reason.
        assert_eq!(store.reload(), Err(StoreError::Busy));
        assert!(!file.exists(), "nothing was written");

        drop(holder);
        store.update(|doc| doc.count = 1).unwrap();
        assert_eq!(store.read().unwrap().count, 1);
    }

    #[test]
    fn a_lock_left_by_a_window_that_died_is_taken_over_not_waited_on_forever() {
        let dir = temp("died");
        let store = window(&dir).waiting_up_to(Duration::from_millis(300));
        let mut child = second_process("hold", &dir);
        assert!(
            wait_for(&dir.join("ready"), Duration::from_secs(60)),
            "the second process did not take the lock"
        );

        // While that process lives, the lock really does keep this one out -- across process
        // boundaries, which is the only kind that matters here.
        assert_eq!(store.update(|doc| doc.count = 1), Err(StoreError::Busy));

        // Killed without ever unlocking anything, as a crashed window is. The operating
        // system lets go of the lock when the process ends, which is why the lock is the
        // operating system's and not a file that says "someone is in here".
        child.kill().unwrap();
        child.wait().unwrap();

        let started = Instant::now();
        store.update(|doc| doc.count = 1).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the lock was taken over at once"
        );
        assert_eq!(window(&dir).read().unwrap().count, 1);
    }

    // --- documents that cannot be read -----------------------------------------------------

    #[test]
    fn a_document_that_could_not_be_read_is_never_written_over() {
        let dir = temp("unreadable");
        let file = dir.join("state.json");
        // A folder where the document should be stands in for one the file system will not
        // hand over: `read_versioned` calls that `Unreadable`, and refuses to replace it.
        std::fs::create_dir_all(&file).unwrap();
        let store = SharedStore::new(file.clone(), codec());
        assert_eq!(
            store.update(|doc| doc.count = 1),
            Err(StoreError::NotWritable)
        );
        assert!(file.is_dir(), "left exactly as it was");
        assert_eq!(
            std::fs::read(dir.join("state.json.lock")).unwrap(),
            Vec::<u8>::new(),
            "the count did not move either, so no window re-reads for nothing"
        );
        // Reading still answers -- with nothing, the way the stores already start empty.
        assert_eq!(*store.read().unwrap(), Doc::default());
    }

    #[test]
    fn a_corrupt_document_is_set_aside_and_the_store_starts_from_nothing() {
        let dir = temp("corrupt");
        let file = dir.join("state.json");
        std::fs::write(&file, br#"{"version":1,"count":4,"not"#).unwrap();
        let store = window(&dir);

        assert_eq!(*store.read().unwrap(), Doc::default());
        let moved: Vec<String> = names(&dir)
            .into_iter()
            .filter(|name| name.contains(".corrupt-"))
            .collect();
        assert_eq!(moved.len(), 1, "{:?}", names(&dir));
        assert_eq!(
            std::fs::read(dir.join(&moved[0])).unwrap(),
            br#"{"version":1,"count":4,"not"#,
            "kept whole, so it can still be recovered by hand"
        );
        assert!(!file.exists());
        // And writing then starts afresh rather than refusing for ever.
        store.update(|doc| doc.count = 1).unwrap();
        assert_eq!(window(&dir).read().unwrap().count, 1);
    }

    #[test]
    fn a_document_a_newer_yavin_wrote_is_set_aside_untouched() {
        let dir = temp("future");
        let file = dir.join("state.json");
        let newer = br#"{"version":9,"count":4,"whatever":true}"#;
        std::fs::write(&file, newer).unwrap();
        let store = window(&dir);
        assert_eq!(*store.read().unwrap(), Doc::default());
        let moved: Vec<String> = names(&dir)
            .into_iter()
            .filter(|name| name.contains(".v9-"))
            .collect();
        assert_eq!(moved.len(), 1, "{:?}", names(&dir));
        assert_eq!(std::fs::read(dir.join(&moved[0])).unwrap(), newer);
    }

    // --- telling the window ----------------------------------------------------------------

    #[test]
    fn an_observer_hears_the_change_another_window_made() {
        let dir = temp("observer");
        let one = window(&dir);
        let two = window(&dir);
        let heard: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let recording = Arc::clone(&heard);
        one.on_change(Box::new(move |doc: &Doc| guard(&recording).push(doc.count)));

        // Its own write is a change to this store as much as anyone else's.
        one.update(|doc| doc.count = 1).unwrap();
        assert_eq!(*guard(&heard), [1]);

        // The other window's write is heard when this one goes and looks.
        two.update(|doc| doc.count = 2).unwrap();
        assert_eq!(*guard(&heard), [1], "not before it looks");
        one.reload().unwrap();
        assert_eq!(*guard(&heard), [1, 2]);
        // And looking again at an unchanged file says nothing.
        one.reload().unwrap();
        assert_eq!(*guard(&heard), [1, 2]);
    }

    #[test]
    fn a_json_codec_is_one_line_for_the_documents_that_are_json() {
        let dir = temp("json-codec");
        let store = SharedStore::new(dir.join("state.json"), Codec::json(DOC_VERSION, parse_doc));
        store
            .update(|doc| {
                doc.version = DOC_VERSION;
                doc.count = 5
            })
            .unwrap();
        assert_eq!(store.read().unwrap().count, 5);
        assert!(std::fs::read_to_string(dir.join("state.json"))
            .unwrap()
            .contains("\n  \"count\": 5"));
    }

    #[test]
    fn this_layer_sweeps_only_temporary_files_old_enough_to_be_nobody_s() {
        let dir = temp("sweep");
        let file = dir.join("state.json");
        // What a window killed mid-write leaves, and what a window writing right now has open.
        let stale = dir.join(format!(".state.json.1-0{}", durable::TEMP_SUFFIX));
        let live = dir.join(format!(".state.json.2-0{}", durable::TEMP_SUFFIX));
        for leftover in [&stale, &live] {
            std::fs::write(leftover, b"part of a document").unwrap();
        }
        File::options()
            .write(true)
            .open(&stale)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - STALE_TEMP_AGE - Duration::from_secs(60))
            .unwrap();
        let _ = SharedStore::new(file, codec());
        let left = names(&dir);
        assert!(!left.iter().any(|name| name.contains(".1-0")), "{left:?}");
        assert!(
            left.iter().any(|name| name.contains(".2-0")),
            "a write happening right now owns its temporary file: {left:?}"
        );
    }
}
