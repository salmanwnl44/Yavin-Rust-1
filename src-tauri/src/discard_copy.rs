//! The bytes a discard threw away, kept until the next one, so "Undo last discard" can put
//! them back exactly (GIT-04).
//!
//! Discard used to be a text replacement: the panel read the file as text, read the index
//! version as text, and asked the editor to write one over the other. Text is the wrong
//! currency for it. `git` hands back bytes, and a file committed in an encoding that is not
//! UTF-8 came through the decode as replacement characters, which is what then went to disk --
//! the original bytes were not restored, and the file still showed as modified. A file over
//! the reader's limit, or one holding a NUL, could not be discarded at all.
//!
//! So Git does the restoring (`git restore --worktree`, byte for byte), and the copy that
//! makes it undoable is made here, as bytes, under the settings folder: one file per discarded
//! file, named by the hash of its path so a second discard of the same file overwrites its own
//! copy rather than accumulating. A copy is written durably, so a crash in the middle leaves
//! either the whole previous copy or the whole new one.
//!
//! The copies are not a backup store and do not try to be: the next discard replaces them, and
//! `discard_copy_clear` empties the folder when the workspace closes. What they are for is the
//! one undo the panel offers.

use ide_workspace::durable::write_durably;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager};

/// Where the copies live: beside the hot-exit backups and the settings.
fn folder(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_config_dir()
        .map(|directory| directory.join("discarded"))
        .map_err(|error| format!("Cannot find the settings folder: {error}"))
}

/// A copy's file name: the path's hash, so one file has one copy whatever it is called and
/// however long its name is, and no part of the path ends up in a file name.
fn name_for(path: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(path.as_bytes());
    format!("{:x}.bin", hasher.finalize())
}

/// Copy `path`'s current bytes aside and answer the token that brings them back.
///
/// The token is the file name of the copy, not the path it came from: `discard_copy_restore`
/// is given both, and writes a copy back only to the path whose own token it is.
pub fn save(app: &AppHandle, path: &str) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|error| format!("Cannot read {path}: {error}"))?;
    let directory = folder(app)?;
    fs::create_dir_all(&directory)
        .map_err(|error| format!("Cannot make the folder for discarded copies: {error}"))?;
    let name = name_for(path);
    write_durably(&directory.join(&name), &bytes)
        .map_err(|error| format!("Cannot keep a copy of {path}: {error}"))?;
    Ok(name)
}

/// Put a copy back at the path it was taken from.
pub fn restore(app: &AppHandle, path: &str, token: &str) -> Result<(), String> {
    // The token must be this path's own, so a token from elsewhere -- or one built by hand --
    // cannot name a copy to write over this file.
    if token != name_for(path) {
        return Err("That copy does not belong to this file.".into());
    }
    let copy = folder(app)?.join(token);
    let bytes =
        fs::read(&copy).map_err(|_| format!("The copy of {path} is no longer here to restore."))?;
    write_durably(Path::new(path), &bytes)
        .map_err(|error| format!("Cannot write {path}: {error}"))?;
    Ok(())
}

/// Throw away every copy: the workspace is closing, or a new discard is about to make its own.
pub fn clear(app: &AppHandle) -> Result<(), String> {
    let directory = folder(app)?;
    match fs::read_dir(&directory) {
        Ok(entries) => {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("Cannot empty the discarded copies: {error}")),
    }
}

#[tauri::command(async)]
pub fn discard_copy_save(app: AppHandle, path: String) -> Result<String, String> {
    save(&app, &path)
}

#[tauri::command(async)]
pub fn discard_copy_restore(app: AppHandle, path: String, token: String) -> Result<(), String> {
    restore(&app, &path, &token)
}

#[tauri::command(async)]
pub fn discard_copy_clear(app: AppHandle) -> Result<(), String> {
    clear(&app)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bytes a discard throws away come back exactly, whatever they are: an encoding that
    /// is not UTF-8, a NUL in the middle, more bytes than the text reader would take. This is
    /// the whole point of keeping the copy as bytes -- the text round trip turned every one of
    /// these into something else.
    #[test]
    fn a_copy_is_the_bytes_and_not_a_decoding_of_them() {
        let directory = std::env::temp_dir().join(format!(
            "yavin-discard-copy-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&directory).expect("a folder to work in");
        let directory = crate::test_scratch::Scratch::new(directory);
        for (what, bytes) in [
            // "café" in Windows-1252: 0xE9 is not valid UTF-8 and decodes to U+FFFD.
            ("windows-1252", vec![b'c', b'a', b'f', 0xE9, b'\n']),
            ("a NUL in the middle", vec![b'a', 0, b'b']),
            ("UTF-16 with a byte-order mark", vec![0xFF, 0xFE, b'a', 0]),
            ("every byte there is", (0u8..=255).collect()),
        ] {
            let file = directory.join("file.bin");
            fs::write(&file, &bytes).expect("the file to discard");
            let path = file.to_string_lossy().into_owned();

            // What `save`/`restore` do, without a running app to hold the folder: the copy is
            // written and read as bytes, and the name is the path's own.
            let name = name_for(&path);
            write_durably(&directory.join(&name), &bytes).expect("a copy kept");
            fs::write(&file, b"what git restored").expect("the discard");
            let copy = fs::read(directory.join(&name)).expect("the copy read back");
            write_durably(&file, &copy).expect("the undo");

            assert_eq!(
                fs::read(&file).expect("the file read back"),
                bytes,
                "{what}"
            );
        }
        let _ = fs::remove_dir_all(&directory);
    }

    /// A token names one path's copy and no other's, so nothing can hand back a token for a
    /// file it did not take a copy of.
    #[test]
    fn a_token_belongs_to_the_path_it_was_made_for() {
        assert_eq!(name_for("C:/w/a.txt"), name_for("C:/w/a.txt"));
        assert_ne!(name_for("C:/w/a.txt"), name_for("C:/w/b.txt"));
        // A name, not a path: nothing in it can lead out of the folder.
        let name = name_for("C:/w/../../elsewhere/a.txt");
        assert!(
            !name.contains('/') && !name.contains('\\') && !name.contains(".."),
            "{name}"
        );
        assert!(name.ends_with(".bin"));
    }
}
