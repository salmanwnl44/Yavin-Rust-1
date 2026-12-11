//! The session: the folders Yavin has opened, and what each of them looked like.
//!
//! Closing the window and opening it again should land you back where you were -- the same
//! folder, the same editor tabs, the same part of the tree unfolded. That is the whole point
//! of this module, and it is why the state lives in the user's own config directory rather
//! than in the webview's storage: it has to survive a cleared cache, and it should be
//! readable and removable by hand. It is read once, when it is first needed, and written
//! through from there -- so an edit made by hand while Yavin is running is overwritten by
//! the next save rather than picked up.
//!
//! Everything here is bounded. A session file that grew with every folder ever opened, or
//! with every folder ever unfolded inside a large project, would eventually cost more to read
//! at startup than the feature is worth, so the lists are capped and the oldest entries fall
//! off. The caps are the only reason this cannot become a slow startup.

use crate::paths::normalise;
use ide_workspace::durable::json_version;
use ide_workspace::shared_store::{Codec, SharedStore, StoreError};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::OnceLock;
use tauri::{AppHandle, Manager, State};

/// Folders remembered in the recent list. Enough to cover the projects someone moves
/// between in a week, short enough to stay a list rather than a search problem.
const MAX_FOLDERS: usize = 15;
/// Editor tabs remembered per folder. Beyond this, reopening costs more than it restores.
const MAX_FILES: usize = 50;
/// Tabs for documents never saved anywhere, remembered per folder (ED-1.2). A cap of its own,
/// so scratch buffers cannot crowd out the files; fewer than the files, because each also
/// costs a record in the backup store that holds its text.
const MAX_UNTITLED: usize = 20;
/// The longest name an untitled tab may carry, and the longest a view mode may be. Both are
/// drawn or compared as short words; anything longer is a hand-edited file, not a session.
const MAX_TAB_NAME: usize = 255;
const MAX_VIEW_MODE: usize = 32;
/// Unfolded directories remembered per folder, so one enormous tree cannot bloat the file.
const MAX_EXPANDED: usize = 500;
/// Explorer entries remembered as selected per folder.
const MAX_SELECTED: usize = 100;

/// Where the editor was in one open file (IDE-06): numbers only, never the engine's object.
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct FileView {
    pub file: String,
    pub line: u32,
    pub column: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor_line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor_column: Option<u32>,
    pub top_line: u32,
    /// Pixels: fractional at any zoom other than 100% (see `scroll`).
    pub top_delta: f64,
    pub scroll_left: f64,
}

/// An editor tab for a document that was never saved anywhere (ED-1.2): the key the UI had
/// for it and the name its tab showed, and nothing else. The text is the backup store's
/// (`backups.rs`), which pairs with this entry by `key`; the session file holds no content.
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct UntitledTab {
    pub key: String,
    pub name: String,
}

/// How one Markdown document was being shown (ED-1.2). `file` is the tab's key: a file's path,
/// or an untitled document's key. Which modes exist is the UI's vocabulary, not this module's.
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct MarkdownView {
    pub file: String,
    pub mode: String,
}

/// The side bar and panel around the editor (IDE-06). Visibility and which view only -- never
/// what a view holds (a terminal's output, a debug session, a task's run).
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct WindowLayout {
    pub sidebar_view: String,
    pub sidebar_open: bool,
    pub panel_open: bool,
}

/// What one folder looked like when it was last open.
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct WorkspaceSession {
    pub folder: String,
    /// The workspace it was written for (IDE-06); absent in files written before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    /// Open editor tabs, in tab order.
    pub files: Vec<String>,
    /// The tab that was in front: one of `files`, or one of `untitled`'s keys.
    pub active: Option<String>,
    /// Directories the explorer had unfolded.
    pub expanded: Vec<String>,
    /// Where the explorer was scrolled, in pixels.
    ///
    /// A float because that is what the browser measures: `scrollTop` is fractional at a
    /// fractional device pixel ratio or any zoom level other than 100%. Declaring it as an
    /// integer made serde refuse the whole call -- and since saving is deliberately
    /// fire-and-forget, the session would simply have stopped being written, silently, for
    /// everyone not at 100% zoom.
    pub scroll: f64,
    /// What the explorer had selected. Absent in files written before it was remembered.
    pub selected: Vec<String>,
    /// The explorer entry that had keyboard focus, if any.
    pub focused: Option<String>,
    /// Where the editor was in each open file (IDE-06), one per file at most.
    pub views: Vec<FileView>,
    /// The side bar and panel (IDE-06).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<WindowLayout>,
    /// Tabs for documents never saved anywhere, in tab order (ED-1.2).
    pub untitled: Vec<UntitledTab>,
    /// How each Markdown document was shown (ED-1.2), one per open tab at most.
    pub markdown: Vec<MarkdownView>,
    /// Read-only files the user chose to edit anyway (ED-1.2), by tab key.
    pub edit_anyway: Vec<String>,
}

impl WorkspaceSession {
    /// Within the caps, and consistent: an active tab, a view, a Markdown mode or an
    /// Edit-Anyway choice for a tab that is not open is not kept, so the UI never has to
    /// defend against restoring what it cannot show.
    fn bound(&mut self) {
        self.files.truncate(MAX_FILES);
        self.untitled.truncate(MAX_UNTITLED);
        self.expanded.truncate(MAX_EXPANDED);
        self.selected.truncate(MAX_SELECTED);
        // Trimmed before anything is matched against them: a hand-edited file could otherwise
        // make the scans below as long as it liked.
        self.markdown.truncate(MAX_FILES + MAX_UNTITLED);
        self.edit_anyway.truncate(MAX_FILES);
        // An untitled tab with no key is no tab, and one key is one tab (ED-1.2).
        let mut keys: Vec<String> = Vec::new();
        self.untitled.retain(|tab| {
            let keep =
                !tab.key.is_empty() && tab.name.len() <= MAX_TAB_NAME && !keys.contains(&tab.key);
            if keep {
                keys.push(tab.key.clone());
            }
            keep
        });
        let files = self.files.clone();
        // Every tab that is kept, by the key the UI will know it by.
        let open: Vec<String> = files.iter().chain(keys.iter()).cloned().collect();
        if let Some(active) = &self.active {
            if !open.iter().any(|one| one == active) {
                self.active = None;
            }
        }
        let mut seen = Vec::new();
        self.views.retain(|view| {
            let keep = files.contains(&view.file)
                && view.line >= 1
                && view.column >= 1
                && !seen.contains(&view.file);
            if keep {
                seen.push(view.file.clone());
            }
            keep
        });
        let mut shown = Vec::new();
        self.markdown.retain(|view| {
            let keep = open.contains(&view.file)
                && !view.mode.is_empty()
                && view.mode.len() <= MAX_VIEW_MODE
                && !shown.contains(&view.file);
            if keep {
                shown.push(view.file.clone());
            }
            keep
        });
        // Read-only is a property of a file on disk, so only a file can have been unlocked.
        let mut unlocked = Vec::new();
        self.edit_anyway.retain(|file| {
            let keep = files.contains(file) && !unlocked.contains(file);
            if keep {
                unlocked.push(file.clone());
            }
            keep
        });
    }
}

/// The whole session. `folders` is the recent list, most recent first; its head is the
/// folder to reopen. Keeping one ordered list rather than a separate "last folder" means
/// the two can never disagree about which folder that is.
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
#[serde(default)]
pub struct Session {
    pub folders: Vec<String>,
    pub workspaces: Vec<WorkspaceSession>,
}

impl Session {
    /// Moves `folder` to the front of the recent list, without duplicating a folder that is
    /// merely spelled differently, and drops whatever falls off the end.
    fn promote(&mut self, folder: &str) {
        let key = normalise(Path::new(folder));
        self.folders
            .retain(|existing| normalise(Path::new(existing)) != key);
        self.folders.insert(0, folder.to_string());
        self.folders.truncate(MAX_FOLDERS);
    }

    /// Removes a folder from the recent list and forgets what it looked like.
    fn forget(&mut self, folder: &str) {
        let key = normalise(Path::new(folder));
        self.folders
            .retain(|existing| normalise(Path::new(existing)) != key);
        self.workspaces
            .retain(|state| normalise(Path::new(&state.folder)) != key);
    }

    /// Records what a folder looks like now. Returns whether anything actually changed, so
    /// that the file is not rewritten for a save that says exactly what it already says --
    /// the UI reports a snapshot whenever the explorer moves, and most of those are noise.
    fn remember(&mut self, mut state: WorkspaceSession) -> bool {
        state.bound();
        let key = normalise(Path::new(&state.folder));
        let unchanged = self
            .folders
            .first()
            .map(|first| normalise(Path::new(first)))
            == Some(key)
            && self.workspace(&state.folder) == Some(&state);
        if unchanged {
            return false;
        }
        self.drop_state_for(&state.folder);
        self.promote(&state.folder);
        self.workspaces.push(state);
        self.prune();
        true
    }

    /// Brings a session that came from the file inside the caps, whoever wrote it.
    fn trim(&mut self) {
        self.folders.truncate(MAX_FOLDERS);
        for state in &mut self.workspaces {
            state.bound();
        }
        self.prune();
    }

    fn drop_state_for(&mut self, folder: &str) {
        let key = normalise(Path::new(folder));
        self.workspaces
            .retain(|existing| normalise(Path::new(&existing.folder)) != key);
    }

    /// Drops state for folders that are no longer in the recent list: they can never be
    /// restored from the UI again, so keeping their tabs would only grow the file.
    fn prune(&mut self) {
        let keys: Vec<String> = self
            .folders
            .iter()
            .map(|folder| normalise(Path::new(folder)))
            .collect();
        self.workspaces
            .retain(|state| keys.contains(&normalise(Path::new(&state.folder))));
    }

    /// The state remembered for one folder, however either path is spelled.
    fn workspace(&self, folder: &str) -> Option<&WorkspaceSession> {
        let key = normalise(Path::new(folder));
        self.workspaces
            .iter()
            .find(|state| normalise(Path::new(&state.folder)) == key)
    }
}

/// The session, shared with every other Yavin window (WS-6.2).
///
/// A `SharedStore` rather than a copy read once at startup: each window is its own process,
/// and the copy read once was the bug -- the last window to write replaced the recent-folder
/// list with its own, so a folder opened in another window simply vanished from the list.
/// Every write here re-reads the file under the lock and applies the change to what is there.
#[derive(Default)]
pub struct Sessions(pub OnceLock<SharedStore<Session>>);

/// The session file's format. Version 0 is the same shape without a `version` field -- every
/// file written before versions existed -- and is read as it stands.
pub const SESSION_VERSION: u32 = 1;

/// The session as it is written: the current version, then the session itself.
#[derive(Serialize)]
struct VersionedSession<'a> {
    version: u32,
    #[serde(flatten)]
    session: &'a Session,
}

/// Reads any version up to [`SESSION_VERSION`].
///
/// The caps are applied on the way in as well as on the way out: a file that was hand-edited,
/// or written by a future version, must not be able to make startup slow.
fn parse_session(text: &str, version: u32) -> Option<Session> {
    let mut session: Session = match version {
        0 | 1 => serde_json::from_str(text).ok()?,
        _ => return None,
    };
    session.trim();
    Some(session)
}

/// Written whole and durably by the store: a torn write would lose the folders someone
/// works in.
fn encode_session(session: &Session) -> Result<Vec<u8>, String> {
    serde_json::to_string_pretty(&VersionedSession {
        version: SESSION_VERSION,
        session,
    })
    .map(String::into_bytes)
    .map_err(|e| format!("Cannot save the session: {e}"))
}

/// A refusal as the caller hears it.
fn why(error: StoreError) -> String {
    match error {
        StoreError::NotWritable => {
            "The session file could not be read, so it is left as it is and not saved over.".into()
        }
        StoreError::Busy => "Another Yavin window is writing the session file.".into(),
        StoreError::Stale { .. } => "The session file changed while this was being saved.".into(),
        StoreError::Io(e) => format!("Cannot save the session: {e}"),
    }
}

/// The shared store over the session file, built on first use: the app config directory is
/// not known until there is an `AppHandle`.
/// Looks for another window's write to session, and reads them again if there was one
/// (WS-6.4). True when something new was taken on.
///
/// Built on the lazy accessor below, so a window that has not yet had reason to touch the file
/// starts watching it as soon as the supervisor's first tick builds it -- and a window whose
/// config folder cannot be found does not keep trying every two seconds for ever, because
/// that is what `OnceLock` already decides.
pub fn written_elsewhere(app: &AppHandle) -> bool {
    let state = app.state::<Sessions>();
    store(app, &state).is_ok_and(|store| store.reload_if_written_elsewhere())
}

fn store<'a>(
    app: &AppHandle,
    sessions: &'a State<'_, Sessions>,
) -> Result<&'a SharedStore<Session>, String> {
    if let Some(built) = sessions.0.get() {
        return Ok(built);
    }
    let directory = app
        .path()
        .app_config_dir()
        .map_err(|e| format!("Cannot find the settings folder: {e}"))?;
    let built = SharedStore::new(
        directory.join("session.json"),
        Codec {
            current: SESSION_VERSION,
            version_of: json_version,
            parse: parse_session,
            encode: encode_session,
        },
    );
    Ok(sessions.0.get_or_init(|| built))
}

#[tauri::command(async)]
pub fn read_session(app: AppHandle, sessions: State<'_, Sessions>) -> Result<Session, String> {
    let session = store(&app, &sessions)?.read().map_err(why)?;
    Ok((*session).clone())
}

/// Records what a folder looks like now, and makes it the folder to reopen.
#[tauri::command(async)]
pub fn save_workspace_session(
    app: AppHandle,
    sessions: State<'_, Sessions>,
    state: WorkspaceSession,
) -> Result<(), String> {
    if state.folder.is_empty() {
        return Err("A session needs a folder.".into());
    }
    let store = store(&app, &sessions)?;
    // A cheap check against what this window last read, before taking the file lock. Most
    // saves say exactly what the file already says -- the UI reports a snapshot whenever the
    // explorer moves -- and locking and rewriting the file for each of those would make every
    // click a write. When another window has written in between, the worst this check costs
    // is one redundant write; it can never lose a change, because the write itself re-reads.
    let known = store.read().map_err(why)?;
    if !(*known).clone().remember(state.clone()) {
        return Ok(());
    }
    drop(known);
    store
        .update(|session| session.remember(state))
        .map_err(why)?;
    Ok(())
}

/// Removes a folder from the recent list, for "Remove from Recently Opened".
#[tauri::command(async)]
pub fn forget_workspace(
    app: AppHandle,
    sessions: State<'_, Sessions>,
    folder: String,
) -> Result<Session, String> {
    let store = store(&app, &sessions)?;
    store
        .update(|session| {
            session.forget(&folder);
            session.clone()
        })
        .map_err(why)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_scratch::Scratch;
    use std::fs;

    fn temp(name: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("yavin-session-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Scratch::new(dir)
    }

    use std::path::PathBuf;

    /// A store over a real file, as a window has.
    fn store_at(dir: &Path) -> SharedStore<Session> {
        SharedStore::new(
            dir.join("session.json"),
            Codec {
                current: SESSION_VERSION,
                version_of: json_version,
                parse: parse_session,
                encode: encode_session,
            },
        )
    }

    /// Records a workspace through the store, as `save_workspace_session` does.
    fn record(store: &SharedStore<Session>, state: WorkspaceSession) {
        store
            .update(|session| session.remember(state))
            .expect("the session was saved");
    }

    /// The session on disk now, read as a freshly started window reads it.
    fn session_at(dir: &Path) -> Session {
        (*store_at(dir).read().expect("the session read")).clone()
    }

    fn workspace(folder: &str, files: &[&str]) -> WorkspaceSession {
        WorkspaceSession {
            folder: folder.to_string(),
            files: files.iter().map(|file| file.to_string()).collect(),
            active: files.first().map(|file| file.to_string()),
            expanded: Vec::new(),
            scroll: 0.0,
            ..Default::default()
        }
    }

    #[test]
    fn a_folder_and_its_tabs_come_back_after_a_restart() {
        let dir = temp("restart");
        let store = store_at(&dir);
        record(&store, workspace("/work/project", &["/work/project/a.ts"]));

        let reloaded = session_at(&dir);
        assert_eq!(reloaded.folders.first().unwrap(), "/work/project");
        let state = reloaded.workspace("/work/project").unwrap();
        assert_eq!(state.files, vec!["/work/project/a.ts".to_string()]);
        assert_eq!(state.active.as_deref(), Some("/work/project/a.ts"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn opening_a_folder_again_moves_it_to_the_front_rather_than_listing_it_twice() {
        let mut session = Session::default();
        session.remember(workspace("/work/one", &[]));
        session.remember(workspace("/work/two", &[]));
        session.remember(workspace("/work/one", &[]));
        assert_eq!(session.folders, vec!["/work/one", "/work/two"]);
    }

    #[test]
    fn the_same_folder_spelled_differently_is_the_same_folder() {
        // Windows hands back either separator and either case.
        let mut session = Session::default();
        session.remember(workspace("C:\\Work\\Project", &[]));
        session.remember(workspace("c:/work/project", &["c:/work/project/a.ts"]));
        assert_eq!(session.folders.len(), 1);
        assert_eq!(session.workspaces.len(), 1);
        assert_eq!(
            session.workspace("C:/WORK/PROJECT").unwrap().files,
            vec!["c:/work/project/a.ts".to_string()]
        );
    }

    #[test]
    fn the_recent_list_is_capped_and_the_oldest_falls_off() {
        let mut session = Session::default();
        for index in 0..MAX_FOLDERS + 5 {
            session.remember(workspace(&format!("/work/p{index}"), &[]));
        }
        assert_eq!(session.folders.len(), MAX_FOLDERS);
        assert_eq!(session.folders[0], format!("/work/p{}", MAX_FOLDERS + 4));
        assert!(!session.folders.contains(&"/work/p0".to_string()));
    }

    #[test]
    fn state_for_a_folder_that_fell_off_the_list_is_dropped_with_it() {
        // Otherwise the file keeps growing with tabs for folders the UI can no longer reach.
        let mut session = Session::default();
        for index in 0..MAX_FOLDERS + 3 {
            session.remember(workspace(&format!("/work/p{index}"), &["/work/p/a.ts"]));
        }
        assert_eq!(session.workspaces.len(), MAX_FOLDERS);
        assert!(session.workspace("/work/p0").is_none());
    }

    #[test]
    fn one_enormous_project_cannot_bloat_the_file() {
        let mut session = Session::default();
        let files: Vec<String> = (0..MAX_FILES + 40)
            .map(|n| format!("/work/{n}.ts"))
            .collect();
        session.remember(WorkspaceSession {
            folder: "/work".into(),
            files: files.clone(),
            active: Some(files[0].clone()),
            expanded: (0..MAX_EXPANDED + 200)
                .map(|n| format!("/work/{n}"))
                .collect(),
            scroll: 0.0,
            selected: (0..MAX_SELECTED + 50)
                .map(|n| format!("/work/{n}"))
                .collect(),
            ..Default::default()
        });
        let state = session.workspace("/work").unwrap();
        assert_eq!(state.files.len(), MAX_FILES);
        assert_eq!(state.expanded.len(), MAX_EXPANDED);
        assert_eq!(state.selected.len(), MAX_SELECTED);
    }

    /// A session written before the explorer's selection was remembered still loads, with
    /// nothing selected.
    #[test]
    fn a_session_without_selection_still_loads() {
        let dir = temp("no-selection");
        fs::write(
            dir.join("session.json"),
            r#"{"version":1,"folders":["/work"],"workspaces":[{"folder":"/work","files":[],"expanded":["/work/src"],"scroll":3}]}"#,
        )
        .unwrap();
        let session = session_at(&dir);
        let state = session.workspace("/work").unwrap();
        assert_eq!(state.expanded, vec!["/work/src".to_string()]);
        assert!(state.selected.is_empty());
        assert_eq!(state.focused, None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_active_tab_that_is_not_open_is_not_restored() {
        let mut session = Session::default();
        session.remember(WorkspaceSession {
            folder: "/work".into(),
            files: vec!["/work/a.ts".into()],
            active: Some("/work/closed.ts".into()),
            ..Default::default()
        });
        assert_eq!(session.workspace("/work").unwrap().active, None);
    }

    #[test]
    fn forgetting_a_folder_removes_it_and_what_it_looked_like() {
        let mut session = Session::default();
        session.remember(workspace("/work/one", &["/work/one/a.ts"]));
        session.remember(workspace("/work/two", &[]));
        session.forget("/work/one");
        assert_eq!(session.folders, vec!["/work/two"]);
        assert!(session.workspace("/work/one").is_none());
    }

    #[test]
    fn a_scroll_position_is_taken_as_the_browser_measures_it() {
        // `scrollTop` is a double, and is fractional at any zoom level other than 100%.
        // Declaring it an integer made serde refuse the whole call, and because saving is
        // fire-and-forget the session simply stopped being written, without a word.
        let state: WorkspaceSession =
            serde_json::from_str(r#"{"folder":"/work","scroll":12.5}"#).unwrap();
        assert_eq!(state.scroll, 12.5);
    }

    #[test]
    fn a_save_that_says_what_the_file_already_says_does_not_rewrite_it() {
        // The explorer reports a snapshot whenever it moves, and most of those are noise.
        let mut session = Session::default();
        assert!(session.remember(workspace("/work", &["/work/a.ts"])));
        assert!(!session.remember(workspace("/work", &["/work/a.ts"])));
        assert!(session.remember(workspace("/work", &["/work/a.ts", "/work/b.ts"])));
    }

    #[test]
    fn reopening_an_older_folder_is_a_change_even_when_nothing_in_it_moved() {
        // It has to reach the front of the recent list, or the wrong folder reopens.
        let mut session = Session::default();
        session.remember(workspace("/work/one", &[]));
        session.remember(workspace("/work/two", &[]));
        assert!(session.remember(workspace("/work/one", &[])));
        assert_eq!(session.folders, vec!["/work/one", "/work/two"]);
    }

    #[test]
    fn a_file_from_outside_is_brought_inside_the_caps_when_it_is_read() {
        // Hand-edited, or written by a later version. The caps are what keep startup quick,
        // so enforcing them only on the way out would leave them unenforced where it counts.
        let dir = temp("oversized");
        let folders: Vec<String> = (0..MAX_FOLDERS + 10)
            .map(|n| format!("/work/p{n}"))
            .collect();
        let expanded: Vec<String> = (0..MAX_EXPANDED + 100)
            .map(|n| format!("/work/{n}"))
            .collect();
        let session = Session {
            folders: folders.clone(),
            workspaces: vec![WorkspaceSession {
                folder: folders[0].clone(),
                files: (0..MAX_FILES + 20)
                    .map(|n| format!("/work/{n}.ts"))
                    .collect(),
                expanded,
                ..Default::default()
            }],
        };
        fs::write(
            dir.join("session.json"),
            serde_json::to_string(&session).unwrap(),
        )
        .unwrap();

        let session = session_at(&dir);
        assert_eq!(session.folders.len(), MAX_FOLDERS);
        let state = session.workspace(&folders[0]).unwrap();
        assert_eq!(state.files.len(), MAX_FILES);
        assert_eq!(state.expanded.len(), MAX_EXPANDED);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_or_missing_session_starts_as_a_first_run_rather_than_failing() {
        let dir = temp("corrupt");
        fs::write(dir.join("session.json"), "{ this is not json").unwrap();
        assert_eq!(session_at(&dir), Session::default());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_written_from_an_older_version_keeps_the_fields_it_does_have() {
        // Fields are all optional, so adding one later cannot make an old file unreadable.
        let dir = temp("older");
        fs::write(
            dir.join("session.json"),
            r#"{"folders":["/work"],"workspaces":[{"folder":"/work"}]}"#,
        )
        .unwrap();
        let session = session_at(&dir);
        assert_eq!(session.folders, vec!["/work"]);
        assert_eq!(session.workspace("/work").unwrap().files.len(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn saving_leaves_the_session_file_and_nothing_else_behind() {
        // The write goes through a temporary file; leaving it would be read as garbage next
        // time someone went looking for the session by hand.
        //
        // `session.json.lock` is expected and permanent: it is the lock and generation counter
        // the windows share (WS-6.2), and it lives beside the document deliberately, so that
        // two stores over the same file are the same lock. It holds no session data.
        let dir = temp("atomic");
        let store = store_at(&dir);
        record(&store, workspace("/work", &[]));
        let mut names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec!["session.json".to_string(), "session.json.lock".to_string()]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_save_replaces_the_previous_contents_rather_than_appending() {
        let dir = temp("replace");
        let store = store_at(&dir);
        record(&store, workspace("/work/one", &[]));
        record(&store, workspace("/work/two", &[]));

        let reloaded = session_at(&dir);
        assert_eq!(reloaded.folders, vec!["/work/two", "/work/one"]);
        let _ = fs::remove_dir_all(&dir);
    }

    fn backups(dir: &Path) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.to_string_lossy().ends_with(".bak"))
            .collect();
        found.sort();
        found
    }

    #[test]
    fn a_session_is_written_with_its_version_and_read_back() {
        let dir = temp("versioned");
        let store = store_at(&dir);
        record(&store, workspace("/work/one", &["/work/one/a.ts"]));
        let text = fs::read_to_string(dir.join("session.json")).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["version"], SESSION_VERSION);
        assert_eq!(session_at(&dir).folders, vec!["/work/one"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_from_before_versions_is_read_as_it_stands() {
        let dir = temp("legacy");
        fs::write(
            dir.join("session.json"),
            r#"{"folders":["/work/old"],"workspaces":[{"folder":"/work/old","files":["/work/old/a.ts"]}]}"#,
        )
        .unwrap();
        let session = session_at(&dir);
        assert_eq!(session.folders, vec!["/work/old"]);
        assert_eq!(session.workspaces[0].files, vec!["/work/old/a.ts"]);
        assert!(backups(&dir).is_empty(), "nothing to set aside");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_corrupt_session_is_set_aside_and_never_overwritten() {
        let dir = temp("corrupt-set-aside");
        let torn = r#"{"version":1,"folders":["/work/a","/wor"#;
        fs::write(dir.join("session.json"), torn).unwrap();
        let store = store_at(&dir);
        assert!(
            store.read().expect("read").folders.is_empty(),
            "starts the way a first run does"
        );
        // The next save writes a fresh file; the damaged one survives beside it.
        record(&store, workspace("/work/new", &[]));
        let kept = backups(&dir);
        assert_eq!(kept.len(), 1);
        assert_eq!(fs::read_to_string(&kept[0]).unwrap(), torn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_from_a_newer_yavin_is_set_aside_intact() {
        let dir = temp("future");
        let newer = r#"{"version":9,"folders":["/work/a"],"somethingNew":{"x":1}}"#;
        fs::write(dir.join("session.json"), newer).unwrap();
        let session = session_at(&dir);
        assert!(
            session.folders.is_empty(),
            "never reinterpreted as this version"
        );
        let kept = backups(&dir);
        assert_eq!(kept.len(), 1);
        assert!(kept[0].to_string_lossy().contains(".v9-"));
        assert_eq!(fs::read_to_string(&kept[0]).unwrap(), newer);
        let _ = fs::remove_dir_all(&dir);
    }

    /// WS-6.2: two windows each opening a folder keep both in the recent list.
    ///
    /// B reads before A writes, so what B holds does not have A's folder in it. The old store
    /// wrote that held copy back and A's folder was simply gone from Recently Opened -- the
    /// list quietly depended on which window was closed last.
    #[test]
    fn a_folder_opened_in_another_window_stays_in_the_recent_list() {
        let dir = temp("two-windows");
        let a = store_at(&dir);
        let b = store_at(&dir);
        assert!(b.read().expect("read").folders.is_empty(), "B reads first");

        record(&a, workspace("/work/x", &["/work/x/a.ts"]));
        record(&b, workspace("/work/y", &["/work/y/b.ts"]));

        let both = session_at(&dir);
        assert_eq!(
            both.folders,
            vec!["/work/y", "/work/x"],
            "both folders, most recent first"
        );
        // And the tabs of each, not just the names.
        assert_eq!(
            both.workspace("/work/x").expect("x").files,
            vec!["/work/x/a.ts".to_string()]
        );
        assert_eq!(
            both.workspace("/work/y").expect("y").files,
            vec!["/work/y/b.ts".to_string()]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// The cap is a cap on the file, not on one window's idea of it: two windows writing in
    /// turn must not between them grow the list past `MAX_FOLDERS`.
    #[test]
    fn two_windows_writing_in_turn_still_cannot_pass_the_cap() {
        let dir = temp("two-windows-cap");
        let a = store_at(&dir);
        let b = store_at(&dir);
        for n in 0..MAX_FOLDERS + 4 {
            record(
                if n % 2 == 0 { &a } else { &b },
                workspace(&format!("/work/p{n}"), &[]),
            );
        }
        let kept = session_at(&dir);
        assert_eq!(kept.folders.len(), MAX_FOLDERS);
        assert_eq!(
            kept.folders.first().map(String::as_str),
            Some(format!("/work/p{}", MAX_FOLDERS + 3).as_str()),
            "the newest is still first"
        );
        // Nothing is kept for a folder that fell off the list.
        assert!(kept.workspace("/work/p0").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_save_that_fails_keeps_the_last_good_session() {
        let dir = temp("save-fails");
        let store = store_at(&dir);
        record(&store, workspace("/work/good", &[]));
        let good = fs::read_to_string(dir.join("session.json")).unwrap();
        // A store whose file cannot be written at all -- it is under a path whose parent is
        // the session file itself. The good session beside it must survive the failure.
        let blocked = store_at(&dir.join("session.json"));
        let failed = blocked.update(|session| session.remember(workspace("/work/lost", &[])));
        assert!(matches!(failed, Err(StoreError::Io(_))), "{failed:?}");
        assert_eq!(fs::read_to_string(dir.join("session.json")).unwrap(), good);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Another program holds the file so that it cannot be read -- as antivirus does for a
    /// moment -- yet it could still be replaced by a rename. A save then must not replace it:
    /// the session could not be read, so what Yavin holds is not the session.
    #[cfg(windows)]
    #[test]
    fn a_session_file_that_cannot_be_read_is_never_saved_over() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = temp("unreadable-session");
        let file = dir.join("session.json");
        fs::write(&file, r#"{"version":1,"folders":["/work/precious"]}"#).unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0x4) // FILE_SHARE_DELETE: no one else may read or write it
            .open(&file)
            .unwrap();
        let store = store_at(&dir);
        let saved = store.update(|session| session.remember(workspace("/work/new", &[])));
        drop(held);
        assert_eq!(
            saved.err(),
            Some(StoreError::NotWritable),
            "refused rather than replacing what it could not read"
        );
        assert!(fs::read_to_string(&file)
            .unwrap()
            .contains("/work/precious"));
        let _ = fs::remove_dir_all(&dir);
    }

    // --- IDE-06: where the editor was, the layout, and whose session it is -------------------

    fn view(file: &str, line: u32) -> FileView {
        FileView {
            file: file.to_string(),
            line,
            column: 3,
            anchor_line: Some(line + 2),
            anchor_column: Some(1),
            top_line: line,
            top_delta: 4.5,
            scroll_left: 0.0,
        }
    }

    #[test]
    fn views_layout_and_workspace_identity_come_back_after_a_restart() {
        let dir = temp("views");
        let store = store_at(&dir);
        let mut state = workspace("/work/a", &["/work/a/x.py", "/work/a/y.py"]);
        state.workspace_id = Some("file:///work/a".into());
        state.views = vec![view("/work/a/x.py", 12), view("/work/a/y.py", 1)];
        state.layout = Some(WindowLayout {
            sidebar_view: "debug".into(),
            sidebar_open: true,
            panel_open: true,
        });
        record(&store, state.clone());
        let back = session_at(&dir);
        assert_eq!(back.workspaces, vec![state]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_view_of_a_file_that_is_not_open_or_seen_twice_is_not_kept() {
        let mut session = Session::default();
        let mut state = workspace("/work/a", &["/work/a/x.py"]);
        state.views = vec![
            view("/work/a/x.py", 5),
            view("/work/a/x.py", 9),
            view("/work/a/closed.py", 2),
            FileView {
                line: 0,
                ..view("/work/a/x.py", 1)
            },
        ];
        session.remember(state);
        let kept = &session.workspaces[0].views;
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].line, 5);
    }

    #[test]
    fn a_session_from_before_ide_06_reads_and_a_field_from_later_is_ignored() {
        let dir = temp("before-ide-06");
        let file = dir.join("session.json");
        fs::write(
            &file,
            r#"{"version":1,"folders":["/work/a"],"workspaces":[{"folder":"/work/a","files":["/work/a/x.py"],"active":"/work/a/x.py","expanded":[],"scroll":0,"futureThing":{"x":1}}]}"#,
        )
        .unwrap();
        let session = session_at(&dir);
        assert!(
            backups(&dir).is_empty(),
            "a file this version can read is not set aside"
        );
        let state = &session.workspaces[0];
        assert_eq!(state.files, vec!["/work/a/x.py".to_string()]);
        assert_eq!(state.workspace_id, None);
        assert!(state.views.is_empty());
        assert_eq!(state.layout, None);
        // ED-1.2's fields are absent too, and absent reads as none of them rather than failing.
        assert!(state.untitled.is_empty());
        assert!(state.markdown.is_empty());
        assert!(state.edit_anyway.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    // --- ED-1.2: untitled tabs, Markdown modes and Edit Anyway -------------------------------

    fn untitled(key: &str, name: &str) -> UntitledTab {
        UntitledTab {
            key: key.to_string(),
            name: name.to_string(),
        }
    }

    #[test]
    fn untitled_tabs_markdown_modes_and_edit_anyway_come_back_after_a_restart() {
        let dir = temp("untitled");
        let store = store_at(&dir);
        let mut state = workspace("/work/a", &["/work/a/r.md", "/work/a/x.py"]);
        state.untitled = vec![
            untitled("untitled:2", "Untitled-2"),
            untitled("untitled:1", "notes"),
        ];
        state.active = Some("untitled:2".into());
        state.markdown = vec![MarkdownView {
            file: "/work/a/r.md".into(),
            mode: "preview".into(),
        }];
        state.edit_anyway = vec!["/work/a/x.py".into()];
        record(&store, state.clone());

        let back = session_at(&dir);
        // Written whole and read whole: the tab in front was an untitled one, which before
        // ED-1.2 the writer itself would have cleared for not being one of `files`.
        assert_eq!(back.workspaces, vec![state]);
        // And nothing of what was typed into them is in the file: that is the backup store's.
        let text = fs::read_to_string(dir.join("session.json")).unwrap();
        assert!(!text.contains("text"), "{text}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_untitled_tab_without_a_key_or_repeated_is_not_a_tab() {
        let mut session = Session::default();
        let mut state = workspace("/work/a", &["/work/a/x.py"]);
        state.untitled = vec![
            untitled("untitled:1", "Untitled-1"),
            untitled("", "no key at all"),
            untitled("untitled:1", "the same key again"),
            untitled("untitled:2", &"n".repeat(MAX_TAB_NAME + 1)),
        ];
        session.remember(state);
        assert_eq!(
            session.workspaces[0].untitled,
            vec![untitled("untitled:1", "Untitled-1")]
        );
    }

    #[test]
    fn a_mode_or_an_unlocked_file_for_a_tab_that_is_not_open_is_not_kept() {
        let mut session = Session::default();
        let mut state = workspace("/work/a", &["/work/a/r.md"]);
        state.untitled = vec![untitled("untitled:1", "Untitled-1")];
        state.markdown = vec![
            MarkdownView {
                file: "/work/a/r.md".into(),
                mode: "preview".into(),
            },
            MarkdownView {
                file: "untitled:1".into(),
                mode: "split".into(),
            },
            // Closed since, said twice, and a mode long enough to be prose.
            MarkdownView {
                file: "/work/a/closed.md".into(),
                mode: "preview".into(),
            },
            MarkdownView {
                file: "/work/a/r.md".into(),
                mode: "edit".into(),
            },
            MarkdownView {
                file: "untitled:1".into(),
                mode: "m".repeat(MAX_VIEW_MODE + 1),
            },
        ];
        // Read-only is a property of a file on disk, so only a file can have been unlocked.
        state.edit_anyway = vec![
            "/work/a/r.md".into(),
            "/work/a/r.md".into(),
            "/work/a/closed.md".into(),
            "untitled:1".into(),
        ];
        session.remember(state);
        let kept = &session.workspaces[0];
        assert_eq!(
            kept.markdown
                .iter()
                .map(|view| (view.file.as_str(), view.mode.as_str()))
                .collect::<Vec<_>>(),
            vec![("/work/a/r.md", "preview"), ("untitled:1", "split")]
        );
        assert_eq!(kept.edit_anyway, vec!["/work/a/r.md".to_string()]);
    }

    #[test]
    fn untitled_tabs_are_capped_on_their_own_so_the_files_cannot_crowd_them_out() {
        let dir = temp("untitled-caps");
        let session = Session {
            folders: vec!["/work/a".into()],
            workspaces: vec![WorkspaceSession {
                folder: "/work/a".into(),
                files: (0..MAX_FILES + 20)
                    .map(|n| format!("/work/{n}.ts"))
                    .collect(),
                untitled: (0..MAX_UNTITLED + 10)
                    .map(|n| untitled(&format!("untitled:{n}"), &format!("Untitled-{n}")))
                    .collect(),
                ..Default::default()
            }],
        };
        fs::write(
            dir.join("session.json"),
            serde_json::to_string(&session).unwrap(),
        )
        .unwrap();

        let session = session_at(&dir);
        let state = session.workspace("/work/a").unwrap();
        assert_eq!(state.files.len(), MAX_FILES);
        assert_eq!(state.untitled.len(), MAX_UNTITLED);
        let _ = fs::remove_dir_all(&dir);
    }

    /// A save interrupted before its rename leaves only a temporary file beside the session:
    /// the session file is the last complete one, and it is what the next start reads.
    #[test]
    fn a_save_interrupted_before_its_rename_leaves_the_last_complete_session() {
        let dir = temp("interrupted");
        let store = store_at(&dir);
        record(&store, workspace("/work/a", &["/work/a/x.py"]));
        fs::write(
            dir.join("session.json.12345.yavin-tmp"),
            r#"{"version":1,"folders":["/work/b"],"works"#,
        )
        .unwrap();
        let back = session_at(&dir);
        assert_eq!(back.folders, vec!["/work/a".to_string()]);
        assert_eq!(back.workspaces[0].files, vec!["/work/a/x.py".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }
}
