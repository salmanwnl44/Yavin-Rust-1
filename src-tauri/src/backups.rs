//! Hot exit: a copy of each document's unsaved text, kept outside the file it belongs to, so
//! that unsaved work is never the only copy (ED-1).
//!
//! Yavin kept nothing. An editor with unsaved changes that ended any way but through the
//! prompt -- a crash, a power cut, Task Manager, a Windows restart -- lost the text, and an
//! untitled document that had never been saved anywhere lost all of it.
//!
//! One record per document, under the settings folder: the unsaved text, what the file held
//! when the document was opened or last saved, and when the record was written. The record is
//! written durably (`write_durably`), so a crash during a backup leaves either the previous
//! record or the new one, never half of either. A record that cannot be read is moved aside
//! rather than failing the start: a backup store is for rescuing work, so it must never be the
//! reason the app will not open.

use ide_workspace::durable::write_durably;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Manager};

/// One document's unsaved text, as it was when the backup was written.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Backup {
    /// The workspace the document belongs to: the folder's path, or empty for a document in a
    /// window with no folder open. Backups are listed per workspace, so one folder's restore
    /// never offers another folder's files.
    pub workspace: String,
    /// The document's key: its path, or `untitled:<n>` for one that has never been saved.
    pub key: String,
    /// What the tab shows, so a restore can name the document before reading anything.
    pub name: String,
    /// The unsaved text.
    pub text: String,
    /// The fingerprint of what the file held when the document was opened or last saved -- the
    /// one the document model already keeps -- so a restore can tell that the file has moved
    /// underneath the backup and ask, instead of overwriting one side. Absent for a document
    /// that has never been saved anywhere.
    pub base: Option<String>,
    pub encoding: String,
    pub line_ending: String,
    /// Milliseconds since the Unix epoch: how old the text is, for the user to judge.
    pub written: u64,
}

/// The name of the file a backup is kept in: one per (workspace, document), so a document's
/// own later backups replace it and nothing else. Hashed because a document key is a path,
/// which is longer than a file name may be and holds separators.
fn name_of(workspace: &str, key: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"yavin-backup-v1\0");
    hasher.update(workspace.as_bytes());
    hasher.update(b"\0");
    hasher.update(key.as_bytes());
    format!("{:x}.json", hasher.finalize())
}

/// Milliseconds since the Unix epoch, or 0 on a clock that cannot be read.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// Keeps `backup` as the record for its document, replacing any earlier one.
pub fn write(folder: &Path, backup: &Backup) -> Result<(), String> {
    let text = serde_json::to_vec(backup).map_err(|error| error.to_string())?;
    write_durably(&folder.join(name_of(&backup.workspace, &backup.key)), &text)
}

/// Every backup for `workspace`, newest first.
///
/// A record that cannot be read or parsed is moved aside (`.unreadable`) and left out, so one
/// damaged file never hides the rest and never fails the start.
pub fn list(folder: &Path, workspace: &str) -> Result<Vec<Backup>, String> {
    let entries = match fs::read_dir(folder) {
        Ok(entries) => entries,
        // No folder yet: nothing has ever been backed up.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    let mut found: Vec<Backup> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        match fs::read(&path)
            .map_err(|e| e.to_string())
            .and_then(|bytes| {
                serde_json::from_slice::<Backup>(&bytes).map_err(|error| error.to_string())
            }) {
            Ok(backup) => {
                if backup.workspace == workspace {
                    found.push(backup);
                }
            }
            Err(_) => {
                let _ = fs::rename(&path, path.with_extension("unreadable"));
            }
        }
    }
    found.sort_by_key(|backup| std::cmp::Reverse(backup.written));
    Ok(found)
}

/// Forgets one document's backup -- it has been saved, or its unsaved text was discarded on
/// purpose. Nothing to forget is not an error.
pub fn clear(folder: &Path, workspace: &str, key: &str) -> Result<(), String> {
    match fs::remove_file(folder.join(name_of(workspace, key))) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

/// Where the records live: beside the session and the settings.
fn folder(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_config_dir()
        .map(|directory| directory.join("backups"))
        .map_err(|error| format!("Cannot find the settings folder: {error}"))
}

#[tauri::command(async)]
pub fn backup_write(app: AppHandle, mut backup: Backup) -> Result<(), String> {
    // The time is the native side's to decide: a window cannot make its backup look newer
    // than another's.
    backup.written = now_ms();
    write(&folder(&app)?, &backup)
}

#[tauri::command(async)]
pub fn backup_list(app: AppHandle, workspace: String) -> Result<Vec<Backup>, String> {
    list(&folder(&app)?, &workspace)
}

#[tauri::command(async)]
pub fn backup_clear(app: AppHandle, workspace: String, key: String) -> Result<(), String> {
    clear(&folder(&app)?, &workspace, &key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_scratch::Scratch;

    fn temp_folder(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("yavin-backups-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        Scratch::new(dir)
    }

    fn backup(workspace: &str, key: &str, text: &str) -> Backup {
        Backup {
            workspace: workspace.into(),
            key: key.into(),
            name: key.rsplit('/').next().unwrap_or(key).into(),
            text: text.into(),
            base: Some("sha256:0".into()),
            encoding: "utf-8".into(),
            line_ending: "lf".into(),
            written: now_ms(),
        }
    }

    /// The whole point: text that was never saved is still there afterwards.
    #[test]
    fn unsaved_text_is_kept_and_found_again() {
        let folder = temp_folder("roundtrip");
        assert!(list(&folder, "/work").unwrap().is_empty(), "nothing yet");

        write(&folder, &backup("/work", "/work/a.ts", "half an edit")).unwrap();
        write(&folder, &backup("/work", "untitled:1", "a note")).unwrap();
        let found = list(&folder, "/work").unwrap();
        assert_eq!(found.len(), 2);
        let a = found.iter().find(|b| b.key == "/work/a.ts").unwrap();
        assert_eq!(a.text, "half an edit");
        assert_eq!(a.name, "a.ts");
        assert_eq!(
            found.iter().find(|b| b.key == "untitled:1").unwrap().text,
            "a note"
        );
        let _ = fs::remove_dir_all(&folder);
    }

    /// A document backs itself up again and again as it is typed in; each one replaces the
    /// last, rather than piling up copies of the same document.
    #[test]
    fn a_later_backup_of_one_document_replaces_the_earlier_one() {
        let folder = temp_folder("replace");
        for text in ["a", "ab", "abc"] {
            write(&folder, &backup("/work", "/work/a.ts", text)).unwrap();
        }
        let found = list(&folder, "/work").unwrap();
        assert_eq!(found.len(), 1, "one record per document");
        assert_eq!(found[0].text, "abc");

        // Saved, so there is nothing to rescue any more.
        clear(&folder, "/work", "/work/a.ts").unwrap();
        assert!(list(&folder, "/work").unwrap().is_empty());
        // And forgetting what is not there is no error: a save after a discard.
        clear(&folder, "/work", "/work/a.ts").unwrap();
        let _ = fs::remove_dir_all(&folder);
    }

    /// One folder's restore offers that folder's work, not another's.
    #[test]
    fn backups_are_listed_for_one_workspace_at_a_time() {
        let folder = temp_folder("per-workspace");
        write(&folder, &backup("/work", "/work/a.ts", "mine")).unwrap();
        write(&folder, &backup("/other", "/other/a.ts", "theirs")).unwrap();
        write(&folder, &backup("", "untitled:1", "no folder open")).unwrap();

        assert_eq!(
            list(&folder, "/work")
                .unwrap()
                .iter()
                .map(|b| b.text.clone())
                .collect::<Vec<_>>(),
            vec!["mine".to_string()]
        );
        assert_eq!(list(&folder, "/other").unwrap().len(), 1);
        assert_eq!(list(&folder, "").unwrap()[0].text, "no folder open");
        let _ = fs::remove_dir_all(&folder);
    }

    /// A store for rescuing work must never be the reason the app will not open: a damaged
    /// record is moved aside, and everything else is still offered.
    #[test]
    fn a_record_that_cannot_be_read_is_moved_aside_not_fatal() {
        let folder = temp_folder("damaged");
        write(&folder, &backup("/work", "/work/a.ts", "whole")).unwrap();
        fs::write(folder.join("half-written.json"), b"{\"workspace\":\"/wo").unwrap();

        let found = list(&folder, "/work").unwrap();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].text, "whole");
        assert!(
            folder.join("half-written.unreadable").is_file(),
            "kept, out of the way"
        );
        // And a second listing does not trip over it again.
        assert_eq!(list(&folder, "/work").unwrap().len(), 1);
        let _ = fs::remove_dir_all(&folder);
    }

    /// Newest first, so the restore and anything that shows the user what it found agree.
    #[test]
    fn the_newest_backup_is_listed_first() {
        let folder = temp_folder("order");
        let mut older = backup("/work", "/work/a.ts", "older");
        older.written = 1_000;
        let mut newer = backup("/work", "/work/b.ts", "newer");
        newer.written = 2_000;
        write(&folder, &older).unwrap();
        write(&folder, &newer).unwrap();
        assert_eq!(
            list(&folder, "/work")
                .unwrap()
                .iter()
                .map(|b| b.key.clone())
                .collect::<Vec<_>>(),
            vec!["/work/b.ts".to_string(), "/work/a.ts".to_string()]
        );
        let _ = fs::remove_dir_all(&folder);
    }
}
