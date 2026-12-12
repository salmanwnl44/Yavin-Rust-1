//! Telling this window when another window has written (WS-6.4).
//!
//! Every Yavin window is its own process, and the files they share -- the session, the trusted
//! folders, the capability grants -- are read through `SharedStore`, which re-reads under the
//! lock whenever the count beside the document has moved. So a window that *reads* is never
//! stale. A window that is just sitting there is: nothing prompts it to look, so the recent
//! list it is showing and the trust badge in its title bar are whatever they were when it last
//! had reason to ask.
//!
//! This is the thing that gives it a reason. Each registered store is looked at on a slow tick
//! and when the window is given focus; one that has moved is read again, and the renderer is
//! told which one, so it can refresh what it is showing.
//!
//! A count poll rather than a file watcher. It is an eight-byte read per store, it needs no
//! watcher registered over the app's config folder (which the workspace watcher is not set up
//! for), and it cannot be defeated by a write that the OS reports only as a change to the
//! containing directory -- which this codebase has already had to work around once, in
//! `file_tree.rs`'s `announce`.
//!
//! An event rather than a command, deliberately: a new command needs a name in `commands.rs`
//! and an `allow-*` entry in the capability file (#216), and an event needs neither. Nothing
//! the renderer could ask for here is anything it should have to ask for.

use serde::Serialize;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};

use crate::extension_service::ExtensionService;
use crate::process_capability::ProcessCapability;
use crate::{session, trust};

/// How often a window looks, when nothing has drawn its attention.
///
/// Slow on purpose: the cost of being a second or two behind on a recent list is nothing, and
/// the cost of looking is one small read per store, so there is no reason to be quick about it
/// and no reason to leave it longer than a person would notice.
pub const TICK: Duration = Duration::from_secs(2);

/// How a store is looked at: shared, so `tick` can take a handle and let its lock go first.
type Look = Arc<dyn Fn() -> bool + Send + Sync>;

/// One store this window watches: what the renderer calls it, and how to look at it.
struct Watched {
    store: &'static str,
    /// Looks for another window's write and reads the document again if there was one. True
    /// when something new was taken on, which is the only case worth telling anyone about.
    ///
    look: Look,
}

/// The shared stores this window watches.
///
/// Registered once at startup, looked at by the tick thread and on focus. The looking itself is
/// a closure per store, so this knows nothing about what any of them hold -- and nothing about
/// Tauri, which is what lets the whole of it be tested against a counting emitter.
#[derive(Default)]
pub struct Stores(Mutex<Vec<Watched>>);

impl Stores {
    /// Watches `store`, which is the name the renderer will be given.
    pub fn watch(&self, store: &'static str, look: impl Fn() -> bool + Send + Sync + 'static) {
        let mut watched = self.0.lock().unwrap_or_else(|e| e.into_inner());
        watched.push(Watched {
            store,
            look: Arc::new(look),
        });
    }

    /// One look at every store, naming to `changed` each that took something on.
    ///
    /// The lock is not held while a store is looked at: looking reads a file, and an observer
    /// of a store that changed may go on to read that store. Holding this while that happened
    /// would make the tick thread the one place two unrelated stores could deadlock.
    pub fn tick(&self, changed: &dyn Fn(&'static str)) {
        let looks: Vec<(&'static str, Look)> = {
            let watched = self.0.lock().unwrap_or_else(|e| e.into_inner());
            watched
                .iter()
                .map(|w| (w.store, Arc::clone(&w.look)))
                .collect()
        };
        for (store, look) in looks {
            if look() {
                changed(store);
            }
        }
    }
}

/// The name the renderer is given, and what it means for the window to be shown.
///
/// A store earns a place here by being *cached* by the window and *shown* to the person: the
/// registry replay record is neither (`registry_trust`'s store is built where it is used and
/// kept nowhere, so every read of it is already current), so it is not watched, and watching it
/// would be a tick that could never find anything.
pub fn watch_the_shared_stores(app: &AppHandle) {
    let stores = app.state::<Stores>();
    for (name, look) in [
        (
            "session",
            session::written_elsewhere as fn(&AppHandle) -> bool,
        ),
        ("trust", trust::written_elsewhere),
        ("grants", grants_written_elsewhere),
        (EXTENSIONS, inventory_written_elsewhere),
    ] {
        let handle = app.clone();
        stores.watch(name, move || look(&handle));
    }
    let handle = app.clone();
    std::thread::spawn(move || loop {
        std::thread::sleep(TICK);
        look_now(&handle);
    });
}

/// Reads the grants again if another window has written them.
fn grants_written_elsewhere(app: &AppHandle) -> bool {
    app.state::<ProcessCapability>().grants_written_elsewhere()
}

/// Reads the extension inventory again if another window has written it (EXT-1.3).
fn inventory_written_elsewhere(app: &AppHandle) -> bool {
    app.state::<ExtensionService>().written_elsewhere()
}

/// One look at every watched store now, telling the renderer about each that changed.
///
/// The event rather than a payload of what changed: the renderer holds its own shape of this
/// data and reads it back through the commands it already has, so sending the contents here
/// would be a second way of saying the same thing, and the two could disagree.
pub fn look_now(app: &AppHandle) {
    let stores = app.state::<Stores>();
    stores.tick(&|store| {
        // The extension inventory is announced under its own name. The registry that listens
        // for it (FEXT-3) listens for nothing else, and the shared-store event would have every
        // window's registry deciding, for each name it was given, whether it was its business.
        let _ = match store {
            EXTENSIONS => app.emit(INVENTORY_CHANGED, Changed { store }),
            _ => app.emit(CHANGED, Changed { store }),
        };
    });
}

/// The event a window gets when another window has written a store it is showing.
pub const CHANGED: &str = "shared-store-changed";

/// The extension inventory, which is watched like the rest and announced on its own.
const EXTENSIONS: &str = "extensions";

/// The event a window gets when another window has installed, removed, enabled or disabled an
/// extension (EXT-1.3).
pub const INVENTORY_CHANGED: &str = "ext-inventory-changed";

/// What the event carries: which store, and nothing else.
#[derive(Clone, Serialize)]
pub struct Changed {
    pub store: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A store that changes when it is told to, standing in for one another window has written.
    #[derive(Default)]
    struct Fake {
        moved: AtomicUsize,
        looked: AtomicUsize,
    }

    impl Fake {
        /// What a look at this store answers: true once for each write it was told about.
        fn look(self: &Arc<Fake>) -> impl Fn() -> bool + Send + Sync + use<> {
            let me = Arc::clone(self);
            move || {
                me.looked.fetch_add(1, Ordering::Relaxed);
                let waiting = me.moved.load(Ordering::Relaxed);
                if waiting == 0 {
                    return false;
                }
                me.moved.store(waiting - 1, Ordering::Relaxed);
                true
            }
        }
    }

    /// A tick names the stores that changed, and only those.
    #[test]
    fn a_tick_names_what_changed_and_says_nothing_about_the_rest() {
        let stores = Stores::default();
        let session = Arc::new(Fake::default());
        let trust = Arc::new(Fake::default());
        stores.watch("session", session.look());
        stores.watch("trust", trust.look());

        let said = Mutex::new(Vec::new());
        let collect = |store: &'static str| said.lock().unwrap().push(store);

        // Nothing has happened: every store is looked at, and nobody is told anything.
        stores.tick(&collect);
        assert!(said.lock().unwrap().is_empty(), "nothing to say");
        assert_eq!(session.looked.load(Ordering::Relaxed), 1, "it did look");
        assert_eq!(trust.looked.load(Ordering::Relaxed), 1);

        // One of them moves.
        session.moved.store(1, Ordering::Relaxed);
        stores.tick(&collect);
        assert_eq!(
            *said.lock().unwrap(),
            vec!["session"],
            "one event, for one store"
        );

        // And the next tick, with nothing new, says nothing more.
        stores.tick(&collect);
        assert_eq!(
            *said.lock().unwrap(),
            vec!["session"],
            "a change is reported once, not until it is acknowledged"
        );
    }

    /// Two writes between two ticks are one event. The tick reports what it found, not how many
    /// times it was missed -- the renderer's answer to either is the same, and it is to re-read.
    #[test]
    fn two_writes_between_two_ticks_are_one_event() {
        let stores = Stores::default();
        let session = Arc::new(Fake::default());
        stores.watch("session", session.look());

        session.moved.store(2, Ordering::Relaxed);
        let said = Mutex::new(Vec::new());
        stores.tick(&|store| said.lock().unwrap().push(store));
        assert_eq!(*said.lock().unwrap(), vec!["session"], "one event");
    }

    /// A store whose look fails is not reported, and does not stop the stores after it.
    #[test]
    fn a_store_that_cannot_be_looked_at_does_not_stop_the_others() {
        let stores = Stores::default();
        let trust = Arc::new(Fake::default());
        stores.watch("unreadable", || false);
        stores.watch("trust", trust.look());
        trust.moved.store(1, Ordering::Relaxed);

        let said = Mutex::new(Vec::new());
        stores.tick(&|store| said.lock().unwrap().push(store));
        assert_eq!(
            *said.lock().unwrap(),
            vec!["trust"],
            "the one after it was looked at"
        );
    }
}
