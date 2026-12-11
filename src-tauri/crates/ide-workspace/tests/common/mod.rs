#![allow(dead_code)]

//! A test's temporary folder, removed when the test ends rather than when it passes (REL-5.6).
//!
//! A test that removes its folder on its last line removes it only when it passes: a failed
//! assertion or a panic never reaches that line, so the folder stays behind for ever and every
//! later run adds more. Measured on a development machine while this was being written: 20,432
//! `yavin-*` folders, 5.61 GB, on a drive with 11.7 GB free -- which had already reached zero
//! bytes free once and broken cargo with `os error 112`.
//!
//! So a test's folder is owned by a guard that removes it in `Drop`, which runs on the way out
//! of a failing test just as it does out of a passing one. A helper that used to return a
//! `PathBuf` returns a [`Scratch`] instead; because it dereferences to `Path`, its callers are
//! unchanged.
//!
//! Keeping a folder for inspection is a decision, not the accident of a test failing: set
//! `YAVIN_KEEP_TEST_DIRS` to anything but `0` or the empty string and the guard prints what it
//! would have removed and leaves it in place.

use std::path::{Path, PathBuf};

/// The variable that asks for a run's folders to be kept.
const KEEP: &str = "YAVIN_KEEP_TEST_DIRS";

/// A temporary path -- a folder, or a single file -- that is removed when this value is dropped.
pub struct Scratch(PathBuf);

impl Scratch {
    /// Takes ownership of a path the caller has just created.
    pub fn new(path: impl Into<PathBuf>) -> Scratch {
        Scratch(path.into())
    }
}

impl std::ops::Deref for Scratch {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

/// So that `&scratch` is accepted by the many functions that take `impl AsRef<Path>`, where a
/// `Deref` is not enough: nothing in a call site has to change but the helper it came from.
impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

/// For the call sites that hand the path to a command line or a `PATH` variable.
impl AsRef<std::ffi::OsStr> for Scratch {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.0.as_os_str()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if keeping(std::env::var_os(KEEP)) {
            eprintln!("{KEEP}: keeping {}", self.0.display());
            return;
        }
        // A test may have made a file read-only to make a write fail, and Windows will not
        // remove one of those: clear the attribute first, because a folder left behind is left
        // behind however the test ended.
        clear_read_only(&self.0);
        // A file that ripgrep or a language server has just read can stay locked on Windows for
        // a moment after the process that read it has gone, so removal is retried briefly.
        for _ in 0..40 {
            if remove(&self.0).is_ok() || !self.0.exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }
}

/// Removes a folder and everything in it, or a single guarded file.
fn remove(path: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// Whether the variable's value asks for the folders to be kept.
///
/// A separate function so that it can be tested without changing the process's environment,
/// which the rest of the suite is reading at the same time.
fn keeping(value: Option<std::ffi::OsString>) -> bool {
    match value {
        None => false,
        Some(value) => !value.is_empty() && value.to_string_lossy() != "0",
    }
}

/// Clears the read-only attribute on `path` and, if it is a folder, everything under it.
///
/// Symbolic links and junctions are not followed: a test's folder may point at a real one.
fn clear_read_only(path: &Path) {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return;
    };
    let mut mode = metadata.permissions();
    if mode.readonly() {
        // Clearing it is the whole point: this is a scratch path in the temporary folder, about
        // to be removed.
        #[allow(clippy::permissions_set_readonly_false)]
        mode.set_readonly(false);
        let _ = std::fs::set_permissions(path, mode);
    }
    if metadata.is_dir() {
        if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.flatten() {
                clear_read_only(&entry.path());
            }
        }
    }
}
