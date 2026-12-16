//! Language servers, as processes the renderer can ask for by name.
//!
//! The same shape as `checkers.rs`: a language server is an executable program -- and a server
//! running in a project runs that project's code (TypeScript plugins, build scripts, proc
//! macros) -- so there is no "run this program" here. There is a fixed allow-list of servers,
//! each with a fixed command line; the renderer picks one by id, and nothing it sends becomes
//! part of a command. Starting one needs the folder to be trusted, like the checkers and the
//! terminal. The working directory is a folder inside the workspace; the environment is
//! Yavin's own. Everything above the framing -- JSON-RPC, initialize, shutdown -- is the
//! renderer's (`src/services/lsp`).

use crate::trust::{is_trusted, require_trust, Trust};
use crate::{with_workspace, Workspace};
use ide_workspace::file_tree::clean_path_str;
use ide_workspace::lsp_process::{resolve_program, ServerEvents, ServerProcess};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager, State};

/// EXT-33 E0.1 (F-L1): a language server the project provides itself (its `node_modules/.bin`)
/// is the project's code chosen by the project, so trusting the folder does not by itself choose
/// to run it. `lsp_start` refuses one the user has not chosen with this prefix; the window asks.
pub const NEEDS_APPROVAL: &str = "needs-approval:";

/// What the user chose, per workspace and server, for a server the project provides.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectServerChoice {
    /// The workspace folder, as Yavin spells paths.
    root: String,
    server: String,
    /// `project`: run the project's program -- exactly the file below, with this SHA-256, so a
    /// replaced file is asked about again. `installed`: run the one on `PATH`, never the project's.
    choice: String,
    program: Option<String>,
    sha256: Option<String>,
    /// What the package looked like when it was chosen -- paths, sizes and times, no hashing.
    /// While it still looks like this the hashes are not recomputed; when it does not, they are,
    /// and they are what decides. A record from an older Yavin has none, and is hashed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fingerprint: Option<String>,
}

/// The choices, kept in the app's config folder (`project-servers.json`), read on first use.
#[derive(Default)]
pub struct ProjectServers(Mutex<Option<Vec<ProjectServerChoice>>>);

fn choices_file(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_config_dir()
        .map(|dir| dir.join("project-servers.json"))
        .map_err(|e| format!("Cannot find the settings folder: {e}"))
}

fn with_choices<T>(
    app: &AppHandle,
    projects: &ProjectServers,
    run: impl FnOnce(&mut Vec<ProjectServerChoice>) -> T,
) -> Result<T, String> {
    let mut guard = projects.0.lock().map_err(|e| e.to_string())?;
    // The load happens once, and `get_or_insert_with` is what says so: there is no `is_none`
    // check to keep in step with an `expect("loaded")` after it, because the branch that fills
    // the slot is the one that hands it back (REL-3).
    let choices = match guard.as_mut() {
        Some(loaded) => loaded,
        None => guard.insert(
            // Unreadable or malformed: no choice is assumed (each project server asks again).
            std::fs::read_to_string(choices_file(app)?)
                .ok()
                .and_then(|text| serde_json::from_str::<Vec<ProjectServerChoice>>(&text).ok())
                .unwrap_or_default(),
        ),
    };
    Ok(run(choices))
}

/// EXT-33 E0.3 (V6): whether `candidate` is within `workspace` by its *own location*, not only
/// by where it finally points. A `node_modules/.bin` entry that is a symlink or junction leading
/// outside the workspace is still project-provided -- its selected location is inside -- so the
/// lexical test catches it; and a link from outside that lands inside the workspace is caught by
/// the canonical test. Either way the program is treated as the project's and needs a choice.
fn within_workspace(workspace: &Path, candidate: &Path) -> bool {
    let ws = clean_path_str(workspace);
    let here = clean_path_str(candidate);
    if here == ws || here.starts_with(&format!("{ws}/")) {
        return true;
    }
    match (
        std::fs::canonicalize(workspace),
        std::fs::canonicalize(candidate),
    ) {
        (Ok(w), Ok(c)) => c.starts_with(&w),
        _ => false,
    }
}

/// EXT-33 E0.1/E0.3 (F-L1, V3, V6): the project-provided code that starting `spec` would run, or
/// `None` if only installed code runs. Two sources, each needing the user's explicit choice:
/// - the server program itself, when its selected location is inside the workspace (V6);
/// - a file the server auto-loads from the workspace even when its own program is installed
///   elsewhere -- TypeScript's `tsserver.js` (V3). That file, not the entry program, is the code
///   that actually runs, so the approval's identity (path and SHA-256) binds to it.
fn project_artifact(
    spec: &ServerSpec,
    workspace: &Path,
    folder: &Path,
    resolved: &Path,
) -> Option<PathBuf> {
    if within_workspace(workspace, resolved) {
        return Some(resolved.to_path_buf());
    }
    // Where Node would find it, which is not only the LSP root: a dependency installed once for
    // several packages sits in a parent folder's `node_modules`, and the server loads that copy.
    // The search stops at the workspace, because past it the file is not the project's.
    let relative = spec.delegate?;
    let mut here = folder;
    loop {
        let candidate = here.join(relative);
        if candidate.is_file() && within_workspace(workspace, &candidate) {
            return Some(candidate);
        }
        if clean_path_str(here) == clean_path_str(workspace) {
            return None;
        }
        here = here.parent()?;
        if !within_workspace(workspace, here) {
            return None;
        }
    }
}

/// The most a package's code may be before it is hashed whole: beyond this the identity falls
/// back to the entry file alone, as it was before, rather than keeping the user waiting.
const MAX_PACKAGE_BYTES: u64 = 256 * 1024 * 1024;

/// The npm package a file belongs to: the directory under `node_modules` that holds it, scopes
/// included (`node_modules/@scope/name`). `None` for a file that is not inside a package, and
/// for `node_modules/.bin`, which holds launchers rather than code.
fn package_of(file: &Path) -> Option<PathBuf> {
    let mut here = file.parent()?;
    loop {
        let parent = here.parent()?;
        if parent
            .file_name()
            .is_some_and(|name| name == "node_modules")
        {
            let name = here.file_name()?.to_string_lossy().into_owned();
            if name == ".bin" {
                return None;
            }
            // A scope is not a package: `@scope/name` is, so the child of the scope is wanted.
            if name.starts_with('@') {
                let child = file.strip_prefix(here).ok()?.components().next()?;
                return Some(here.join(child.as_os_str()));
            }
            return Some(here.to_path_buf());
        }
        here = parent;
    }
}

/// What a launcher in `node_modules/.bin` launches. npm's shims -- `.cmd`, `.ps1` and the shell
/// one -- all name the file they run as a path relative to the launcher, and what runs is that
/// file's package, not the shim's fixed text.
fn launched_by(shim: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(shim).ok()?;
    if text.len() > 64 * 1024 {
        return None;
    }
    let dir = shim.parent()?;
    for word in text.split(|c: char| c.is_whitespace() || c == '"' || c == '\'') {
        // Every shim npm writes -- `.cmd`, `.ps1`, the shell one -- names the file it runs
        // relative to the launcher, so the path begins where it climbs out of `.bin`.
        let forward = word.replace('\\', "/");
        let Some(at) = forward.find("../") else {
            continue;
        };
        let mut candidate = dir.to_path_buf();
        for part in forward[at..].split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    candidate.pop();
                }
                name => candidate.push(name),
            }
        }
        if candidate.is_file() && package_of(&candidate).is_some() {
            return Some(candidate);
        }
    }
    None
}

/// The package an artifact's code comes from, if it is in one: a launcher's is the package it
/// launches, a file's is the package holding it.
fn package_for(artifact: &Path) -> Option<PathBuf> {
    let entry = if artifact
        .parent()
        .is_some_and(|dir| dir.file_name().is_some_and(|name| name == ".bin"))
    {
        launched_by(artifact)?
    } else {
        artifact.to_path_buf()
    };
    package_of(&entry)
}

/// The artifact read, and its package only looked at: what makes the cheap path cheap.
///
/// The entry file is hashed every time -- it is one file, and it is the one the server is
/// started from. What is not read every time is the rest of the package, which is where the 22
/// MiB and the 300 ms are; for that, paths, sizes and times stand in, and a package that does
/// not look exactly as it did is hashed in full before anything runs. Times alone would be a
/// poor guard on their own, since a program may set them, which is why they guard only the
/// decision to re-hash and never the decision to run.
fn artifact_fingerprint(artifact: &Path) -> Result<String, String> {
    let mut hasher = Sha256::new();
    hasher.update(crate::extension_package::sha256_file(artifact)?.as_bytes());
    hasher.update([0]);
    if let Some(package) = package_for(artifact) {
        hasher.update(clean_path_str(&package).as_bytes());
        hasher.update([0]);
        hasher.update(crate::extension_package::tree_fingerprint(&package)?.as_bytes());
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Whether the project code behind `artifact` is still the code the choice was made about.
///
/// The entry file's own bytes are read either way; what the cheap look decides is whether the
/// package around it has to be read too. When it does not match, the full identity does decide.
fn still_the_chosen_code(choice: &ProjectServerChoice, artifact: &Path) -> bool {
    if let (Some(stored), Ok(now)) = (
        choice.fingerprint.as_deref(),
        artifact_fingerprint(artifact),
    ) {
        if stored == now {
            return true;
        }
    }
    choice.sha256.as_deref() == artifact_identity(artifact).ok().as_deref()
}

/// The identity of the project code that starting a server would run: the entry file, and the
/// whole package it comes from.
///
/// Hashing the entry file alone said less than it looked like it did. A launcher in
/// `node_modules/.bin` is fixed text that runs the package's JavaScript, and a loader like
/// `tsserver.js` is a few lines that load their siblings -- so the code that actually runs could
/// be replaced from end to end without the hash moving, and "this changed since you chose it"
/// would never be shown. The identity now covers every file of the package, so it does.
///
/// A package too large to hash (`MAX_PACKAGE_BYTES`), or a file in no package at all, keeps the
/// entry file's own hash: less than the whole, never more than before.
fn artifact_identity(artifact: &Path) -> Result<String, String> {
    let own = crate::extension_package::sha256_file(artifact)?;
    let Some(package) = package_for(artifact) else {
        return Ok(own);
    };
    let size = crate::extension_package::tree_size(&package).unwrap_or(u64::MAX);
    if size > MAX_PACKAGE_BYTES {
        return Ok(own);
    }
    match crate::extension_package::tree_digest(&package) {
        Ok(digest) => {
            let mut hasher = Sha256::new();
            hasher.update(own.as_bytes());
            hasher.update([0]);
            hasher.update(clean_path_str(&package).as_bytes());
            hasher.update([0]);
            hasher.update(digest.as_bytes());
            Ok(format!("{:x}", hasher.finalize()))
        }
        // A package that cannot be read whole (a link inside it, a file that disappeared): the
        // entry file's hash stands, as it did before.
        Err(_) => Ok(own),
    }
}

/// The program to run for `spec` in `folder`. A server whose code is entirely installed runs as
/// resolved. One that would run project code ([`project_artifact`]) runs only as the user chose:
/// `project` runs the entry program once the project artifact still matches by path and SHA-256;
/// `installed` runs the one on `PATH`, but only when that would itself run no project code (not a
/// `PATH` entry inside the workspace (V5), nor a workspace file the installed server auto-loads
/// (V3)); otherwise it is refused with `NEEDS_APPROVAL`.
fn chosen_program(
    choices: &[ProjectServerChoice],
    spec: &ServerSpec,
    workspace: &Path,
    folder: &Path,
    resolved: PathBuf,
    path_var: Option<std::ffi::OsString>,
) -> Result<PathBuf, String> {
    let Some(artifact) = project_artifact(spec, workspace, folder, &resolved) else {
        return Ok(resolved);
    };
    let root = clean_path_str(workspace);
    let identity = clean_path_str(&artifact);
    let choice = choices
        .iter()
        .find(|c| c.root == root && c.server == spec.id);
    match choice {
        Some(c) if c.choice == "installed" => {
            let installed = resolve_program(spec.program, false, folder, path_var)
                .ok_or_else(|| {
                    format!(
                        "not-installed: The {} language server ({}) is not installed (you chose the installed one over this project's).",
                        spec.label, spec.program
                    )
                })?;
            // V5 + V3: "installed" must run no project code. If the one on `PATH` is itself inside
            // the workspace, or the installed server would still auto-load a workspace file, Yavin
            // cannot honour "installed" safely -- so it asks rather than run that code unchosen.
            if project_artifact(spec, workspace, folder, &installed).is_some() {
                return Err(format!(
                    "{NEEDS_APPROVAL} The installed {} language server would still run code this project provides ({}). Choose the project's server to run it, or remove it from the project.",
                    spec.label, identity
                ));
            }
            Ok(installed)
        }
        Some(c)
            if c.choice == "project"
                && c.program.as_deref() == Some(identity.as_str())
                && still_the_chosen_code(c, &artifact) =>
        {
            Ok(resolved)
        }
        Some(c) if c.choice == "project" => Err(format!(
            "{NEEDS_APPROVAL} The {} language server this project provides ({}) changed since you chose it. Click to choose again.",
            spec.label, identity
        )),
        _ => Err(format!(
            "{NEEDS_APPROVAL} This project provides its own {} language server ({}). Yavin runs it only once you choose it: click to choose the project's or the installed one.",
            spec.label, identity
        )),
    }
}

/// A server Yavin knows how to start: its program and exact arguments.
struct ServerSpec {
    /// The id the renderer's registry (`src/services/lsp/registry.ts`) uses.
    id: &'static str,
    label: &'static str,
    program: &'static str,
    args: &'static [&'static str],
    /// Installed with npm, so a project may pin its own version in `node_modules/.bin`.
    node_package: bool,
    /// EXT-33 E0.3 (V3): a file, relative to the LSP root, that this server auto-loads and runs
    /// from the workspace even when its own program is installed elsewhere -- the way
    /// `typescript-language-server` runs the workspace's own `tsserver.js`. When the workspace
    /// provides it, it is project code, so it needs the same explicit choice as a project server.
    delegate: Option<&'static str>,
}

const SERVERS: &[ServerSpec] = &[
    ServerSpec {
        id: "typescript",
        label: "TypeScript",
        program: "typescript-language-server",
        args: &["--stdio"],
        node_package: true,
        // EXT-33 E0.3 (V3): the server runs the workspace's own `tsserver.js` when the project
        // ships one, even if the server program itself is installed. That JavaScript is the code
        // that executes, so the approval binds to it.
        delegate: Some("node_modules/typescript/lib/tsserver.js"),
    },
    ServerSpec {
        id: "pyright",
        label: "Pyright",
        program: "pyright-langserver",
        args: &["--stdio"],
        node_package: true,
        delegate: None,
    },
    ServerSpec {
        id: "pylsp",
        label: "Python LSP",
        program: "pylsp",
        args: &[],
        node_package: false,
        delegate: None,
    },
    ServerSpec {
        id: "rust-analyzer",
        label: "rust-analyzer",
        program: "rust-analyzer",
        args: &[],
        node_package: false,
        delegate: None,
    },
    ServerSpec {
        id: "gopls",
        label: "gopls",
        program: "gopls",
        args: &[],
        node_package: false,
        delegate: None,
    },
    ServerSpec {
        id: "clangd",
        label: "clangd",
        program: "clangd",
        args: &[],
        node_package: false,
        delegate: None,
    },
    ServerSpec {
        id: "json",
        label: "JSON",
        program: "vscode-json-language-server",
        args: &["--stdio"],
        node_package: true,
        delegate: None,
    },
    ServerSpec {
        id: "css",
        label: "CSS",
        program: "vscode-css-language-server",
        args: &["--stdio"],
        node_package: true,
        delegate: None,
    },
    ServerSpec {
        id: "html",
        label: "HTML",
        program: "vscode-html-language-server",
        args: &["--stdio"],
        node_package: true,
        delegate: None,
    },
    ServerSpec {
        id: "yaml",
        label: "YAML",
        program: "yaml-language-server",
        args: &["--stdio"],
        node_package: true,
        delegate: None,
    },
    ServerSpec {
        id: "bash",
        label: "Bash",
        program: "bash-language-server",
        args: &["start"],
        node_package: true,
        delegate: None,
    },
];

fn find(id: &str) -> Option<&'static ServerSpec> {
    SERVERS.iter().find(|server| server.id == id)
}

/// Every language server Yavin started, by session number.
#[derive(Default)]
pub struct LspSessions {
    next: AtomicU32,
    live: ide_workspace::lsp_process::Running,
}

impl LspSessions {
    /// The pid of every language server still running (WS-9.2), for the Ports view's guard.
    pub fn pids(&self) -> Vec<u32> {
        self.live.pids()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerAvailability {
    id: String,
    label: String,
    /// Where it would run from; `None` when it is not installed.
    program: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LspServers {
    /// False in Restricted Mode: no server is started, whatever is installed.
    trusted: bool,
    servers: Vec<ServerAvailability>,
}

/// The servers this folder could use, and whether each is installed. In Restricted Mode none
/// is offered (and none would start).
#[tauri::command]
pub async fn lsp_servers(
    app: AppHandle,
    state: State<'_, Workspace>,
    trust: State<'_, Trust>,
) -> Result<LspServers, String> {
    let trusted = is_trusted(&app, &state, &trust)?;
    let root = with_workspace(&state, |manager| Ok(manager.root().to_path_buf()))?;
    let path = std::env::var_os("PATH");
    Ok(LspServers {
        trusted,
        servers: SERVERS
            .iter()
            .map(|server| ServerAvailability {
                id: server.id.into(),
                label: server.label.into(),
                program: if trusted {
                    resolve_program(server.program, server.node_package, &root, path.clone())
                        .map(|program| program.to_string_lossy().into_owned())
                } else {
                    None
                },
            })
            .collect(),
    })
}

#[derive(Clone, Serialize)]
struct Message {
    session: u32,
    message: String,
}

#[derive(Clone, Serialize)]
struct Log {
    session: u32,
    line: String,
}

#[derive(Clone, Serialize)]
struct Exit {
    session: u32,
    code: Option<i32>,
    error: Option<String>,
}

struct Emitting {
    app: AppHandle,
    session: u32,
}

impl ServerEvents for Emitting {
    fn message(&self, message: String) {
        // Every file this server names, it may be asked to show: Go to Definition into a
        // dependency or a standard library is a path outside the folder the user opened, and
        // reading one was refused, so the jump ended in an error banner. Recorded as readable,
        // never as writable (ED-2).
        self.app
            .state::<crate::ExternalFiles>()
            .note_reported(&message);
        let _ = self.app.emit(
            "lsp-message",
            Message {
                session: self.session,
                message,
            },
        );
    }
    fn log(&self, line: String) {
        let _ = self.app.emit(
            "lsp-log",
            Log {
                session: self.session,
                line,
            },
        );
    }
    fn exit(&self, code: Option<i32>, error: Option<String>) {
        self.app.state::<LspSessions>().live.ended(self.session);
        let _ = self.app.emit(
            "lsp-exit",
            Exit {
                session: self.session,
                code,
                error,
            },
        );
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Started {
    session: u32,
    program: String,
}

/// Starts server `server` for the folder `root` (inside the workspace). Its messages arrive as
/// `lsp-message` events, its log as `lsp-log`, its end as `lsp-exit`.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn lsp_start(
    app: AppHandle,
    state: State<'_, Workspace>,
    trust: State<'_, Trust>,
    sessions: State<'_, LspSessions>,
    projects: State<'_, ProjectServers>,
    server: String,
    root: String,
) -> Result<Started, String> {
    require_trust(&app, &state, &trust)?;
    let spec = find(&server).ok_or_else(|| format!("No language server named {server}."))?;
    let folder = with_workspace(&state, |manager| manager.validate_path(&root))?;
    if !folder.is_dir() {
        return Err(format!("{root} is not a folder."));
    }
    let resolved = resolve_program(
        spec.program,
        spec.node_package,
        &folder,
        std::env::var_os("PATH"),
    )
    .ok_or_else(|| {
        format!(
            "not-installed: The {} language server ({}) is not installed.",
            spec.label, spec.program
        )
    })?;
    // EXT-33 E0.1 (F-L1): a server the project provides runs only as the user chose.
    let workspace = with_workspace(&state, |manager| Ok(manager.root().to_path_buf()))?;
    let program = with_choices(&app, &projects, |choices| {
        chosen_program(
            choices,
            spec,
            &workspace,
            &folder,
            resolved,
            std::env::var_os("PATH"),
        )
    })??;
    let session = sessions.next.fetch_add(1, Ordering::Relaxed) + 1;
    let process = ServerProcess::spawn(
        &program,
        spec.args,
        &folder,
        Arc::new(Emitting {
            app: app.clone(),
            session,
        }),
    )?;
    sessions.live.add(session, process);
    Ok(Started {
        session,
        program: program.to_string_lossy().into_owned(),
    })
}

/// EXT-33 E0.1 (F-L1): records the user's choice for the server `server` this project
/// provides in `root`: `project` (run that very file -- resolved and hashed here, never named by
/// the window) or `installed` (the one on `PATH`, never the project's). Needs the folder trusted.
#[tauri::command]
pub async fn lsp_choose_program(
    app: AppHandle,
    state: State<'_, Workspace>,
    trust: State<'_, Trust>,
    projects: State<'_, ProjectServers>,
    server: String,
    root: String,
    choice: String,
) -> Result<(), String> {
    require_trust(&app, &state, &trust)?;
    let spec = find(&server).ok_or_else(|| format!("No language server named {server}."))?;
    let folder = with_workspace(&state, |manager| manager.validate_path(&root))?;
    let workspace = with_workspace(&state, |manager| Ok(manager.root().to_path_buf()))?;
    let record = match choice.as_str() {
        "project" => {
            let resolved = resolve_program(
                spec.program,
                spec.node_package,
                &folder,
                std::env::var_os("PATH"),
            )
            .ok_or("The project's language server is no longer there.")?;
            // EXT-33 E0.3: the identity binds to the project artifact -- the code that actually
            // runs (the server program, or a workspace file it loads such as TypeScript's
            // `tsserver.js`), and to the package it comes from -- re-derived and hashed here,
            // never named by the window.
            let artifact = project_artifact(spec, &workspace, &folder, &resolved)
                .ok_or("This project does not provide its own language server.")?;
            ProjectServerChoice {
                root: clean_path_str(&workspace),
                server: spec.id.into(),
                choice: "project".into(),
                program: Some(clean_path_str(&artifact)),
                sha256: Some(artifact_identity(&artifact)?),
                fingerprint: artifact_fingerprint(&artifact).ok(),
            }
        }
        "installed" => ProjectServerChoice {
            root: clean_path_str(&workspace),
            server: spec.id.into(),
            choice: "installed".into(),
            program: None,
            sha256: None,
            fingerprint: None,
        },
        other => {
            return Err(format!(
                "\"{other}\" is not a choice (project or installed)."
            ))
        }
    };
    let file = choices_file(&app)?;
    with_choices(&app, &projects, |choices| {
        choices.retain(|c| !(c.root == record.root && c.server == record.server));
        choices.push(record);
        ide_workspace::durable::write_json(&file, choices)
    })?
}

fn live(sessions: &LspSessions, session: u32) -> Result<Arc<ServerProcess>, String> {
    sessions
        .live
        .get(session)
        .ok_or_else(|| "The language server has stopped.".to_string())
}

/// Sends one JSON-RPC message (the body; framing is added here).
#[tauri::command(async)]
pub fn lsp_send(
    sessions: State<'_, LspSessions>,
    session: u32,
    message: String,
) -> Result<(), String> {
    live(&sessions, session)?.send(&message)
}

/// Ends a server's process and everything it started. The renderer asks the server to shut
/// down first; this is the end of that, or what happens when it does not.
#[tauri::command(async)]
pub fn lsp_stop(sessions: State<'_, LspSessions>, session: u32) -> Result<(), String> {
    if let Ok(process) = live(&sessions, session) {
        process.stop();
    }
    Ok(())
}

/// Ends every server: the window is closing, or the workspace changing.
pub fn stop_all(sessions: &LspSessions) {
    for process in sessions.live.take_all() {
        process.stop();
    }
}

#[tauri::command(async)]
pub fn lsp_stop_all(sessions: State<'_, LspSessions>) -> Result<(), String> {
    stop_all(&sessions);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_listed_server_can_be_started() {
        // The allow-list is the security story, as for the checkers: no program can be named.
        assert!(find("typescript").is_some());
        assert!(find("rust-analyzer").is_some());
        for id in [
            "",
            "cmd",
            "bash -c",
            "typescript; rm -rf /",
            "../typescript",
        ] {
            assert!(find(id).is_none(), "{id}");
        }
    }

    #[test]
    fn every_server_has_a_fixed_command_line_and_a_registry_entry() {
        let registry = include_str!("../../src/services/lsp/registry.ts");
        for server in SERVERS {
            assert!(
                registry.contains(&format!("id: \"{}\"", server.id)),
                "no registry entry for {}",
                server.id
            );
            assert!(
                !server.program.contains(['/', '\\', ' ']),
                "{}",
                server.program
            );
            for argument in server.args {
                assert!(
                    !argument.is_empty() && !argument.contains(char::is_whitespace),
                    "{}: argument {argument:?} should be a single fixed token",
                    server.id
                );
            }
        }
    }
}

/// EXT-33 E0.1 (F-L1): a server the project provides runs only as the user chose it.
#[cfg(test)]
mod project_server_tests {
    use super::*;
    use crate::test_scratch::Scratch;

    const SPEC: ServerSpec = ServerSpec {
        id: "probe",
        label: "Probe",
        program: "yavin-e01-probe-server",
        args: &[],
        node_package: true,
        delegate: None,
    };

    /// A server that, like TypeScript, auto-loads a file from the workspace.
    const DELEGATING: ServerSpec = ServerSpec {
        id: "probe-ts",
        label: "Probe TS",
        program: "yavin-e01-probe-server",
        args: &[],
        node_package: true,
        delegate: Some("node_modules/probe/lib/server.js"),
    };

    /// What a launcher launches is what runs: the identity of a `.bin` shim covers the package
    /// whose code it starts, so replacing that code is a change the user is asked about.
    #[test]
    fn a_launchers_identity_is_the_package_it_launches() {
        let root = std::env::temp_dir().join(format!("yavin-identity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let root = Scratch::new(root);
        let modules = root.join("node_modules");
        let package = modules.join("probe-server");
        std::fs::create_dir_all(package.join("lib")).unwrap();
        std::fs::create_dir_all(modules.join(".bin")).unwrap();
        std::fs::write(package.join("lib/cli.js"), "// the code that runs\n").unwrap();
        std::fs::write(package.join("package.json"), r#"{"version":"1.0.0"}"#).unwrap();
        let shim = modules.join(".bin/probe-server.cmd");
        // What npm writes: fixed text naming the file it runs.
        std::fs::write(
            &shim,
            "@IF EXIST \"%~dp0\\node.exe\" (\r\n  \"%~dp0\\node.exe\"  \"%~dp0\\..\\probe-server\\lib\\cli.js\" %*\r\n)\r\n",
        )
        .unwrap();

        assert_eq!(
            launched_by(&shim).as_deref(),
            Some(package.join("lib/cli.js").as_path()),
            "the shim names the file it runs"
        );
        assert_eq!(
            package_of(&package.join("lib/cli.js")),
            Some(package.clone())
        );
        assert_eq!(package_of(&shim), None, "`.bin` holds launchers, not code");

        let before = artifact_identity(&shim).unwrap();
        // The shim is untouched; the code it launches is replaced. The identity moves.
        std::fs::write(package.join("lib/cli.js"), "// someone else's code\n").unwrap();
        assert_ne!(artifact_identity(&shim).unwrap(), before);

        // So does a file added beside it, which the code could load.
        std::fs::write(package.join("lib/cli.js"), "// the code that runs\n").unwrap();
        assert_eq!(artifact_identity(&shim).unwrap(), before, "and back again");
        std::fs::write(package.join("lib/extra.js"), "// new\n").unwrap();
        assert_ne!(artifact_identity(&shim).unwrap(), before);

        // A scoped package is a package, and its scope is not.
        let scoped = modules.join("@scope").join("name");
        std::fs::create_dir_all(scoped.join("lib")).unwrap();
        std::fs::write(scoped.join("lib/index.js"), "// scoped\n").unwrap();
        assert_eq!(package_of(&scoped.join("lib/index.js")), Some(scoped));

        // A file in no package keeps its own hash, which is what it had before.
        let loose = root.join("loose.js");
        std::fs::write(&loose, "// not in a package\n").unwrap();
        assert_eq!(
            artifact_identity(&loose).unwrap(),
            crate::extension_package::sha256_file(&loose).unwrap()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A dependency installed once for several packages sits in a parent folder's
    /// `node_modules`, and that is the copy the server loads -- so that is the copy the choice is
    /// about. Nothing outside the workspace counts as the project's.
    #[test]
    fn a_hoisted_copy_is_the_project_code_too() {
        let root = std::env::temp_dir().join(format!("yavin-hoist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let root = Scratch::new(root);
        let inner = root.join("packages").join("app");
        std::fs::create_dir_all(&inner).unwrap();
        let hoisted = root.join("node_modules").join("probe").join("lib");
        std::fs::create_dir_all(&hoisted).unwrap();
        std::fs::write(hoisted.join("server.js"), "// hoisted\n").unwrap();

        // Started in the inner folder, the delegate is found where Node would find it.
        assert_eq!(
            project_artifact(
                &DELEGATING,
                &root,
                &inner,
                Path::new("C:/elsewhere/server.cmd")
            ),
            Some(hoisted.join("server.js"))
        );
        // The copy in the folder itself wins, as it does for Node.
        let near = inner.join("node_modules").join("probe").join("lib");
        std::fs::create_dir_all(&near).unwrap();
        std::fs::write(near.join("server.js"), "// nearer\n").unwrap();
        assert_eq!(
            project_artifact(
                &DELEGATING,
                &root,
                &inner,
                Path::new("C:/elsewhere/server.cmd")
            ),
            Some(near.join("server.js"))
        );
        // And a workspace with no copy of its own has no project artifact, whatever sits above
        // it: the search stops at the workspace.
        let bare = root.join("packages").join("bare");
        std::fs::create_dir_all(&bare).unwrap();
        assert_eq!(
            project_artifact(
                &DELEGATING,
                &bare,
                &bare,
                Path::new("C:/elsewhere/server.cmd")
            ),
            None
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn workspace(name: &str) -> (Scratch, PathBuf) {
        let root = std::env::temp_dir().join(format!("yavin-e01-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let root = Scratch::new(root);
        let bin = root.join("node_modules").join(".bin");
        std::fs::create_dir_all(&bin).unwrap();
        let program = bin.join("yavin-e01-probe-server.cmd");
        std::fs::write(&program, "@rem the project's own server\r\n").unwrap();
        (root, program)
    }

    fn choice(root: &Path, kind: &str, program: Option<&Path>) -> ProjectServerChoice {
        // EXT-33 E0.3: the identity is the artifact's selected location (not canonicalised), so a
        // symlinked `node_modules/.bin` entry is keyed by where the project put it, not its target.
        ProjectServerChoice {
            root: clean_path_str(root),
            server: "probe".into(),
            choice: kind.into(),
            program: program.map(clean_path_str),
            sha256: program.map(|p| artifact_identity(p).unwrap()),
            fingerprint: None,
        }
    }

    #[test]
    fn a_program_installed_elsewhere_runs_as_resolved() {
        let (root, _) = workspace("installed");
        let elsewhere = std::env::temp_dir().join("yavin-e01-elsewhere.exe");
        std::fs::write(&elsewhere, "").unwrap();
        let elsewhere = Scratch::new(elsewhere);
        let chosen =
            chosen_program(&[], &SPEC, &root, &root, elsewhere.to_path_buf(), None).unwrap();
        assert_eq!(
            chosen,
            elsewhere.to_path_buf(),
            "nothing to choose for a program outside the project"
        );
    }

    #[test]
    fn a_project_server_is_refused_until_chosen_then_runs_only_while_unchanged() {
        let (root, program) = workspace("project");
        // Trusting the folder is not choosing its server: refused, saying which file.
        let refused = chosen_program(&[], &SPEC, &root, &root, program.clone(), None).unwrap_err();
        assert!(refused.starts_with(NEEDS_APPROVAL), "{refused}");
        assert!(refused.contains("yavin-e01-probe-server.cmd"), "{refused}");
        // Chosen: that very file runs (the selected path, as resolved).
        let chosen = [choice(&root, "project", Some(&program))];
        let ran = chosen_program(&chosen, &SPEC, &root, &root, program.clone(), None).unwrap();
        assert_eq!(ran, program);
        // Replaced after the choice: asked again, never run.
        std::fs::write(&program, "@rem replaced\r\n").unwrap();
        let changed =
            chosen_program(&chosen, &SPEC, &root, &root, program.clone(), None).unwrap_err();
        assert!(
            changed.starts_with(NEEDS_APPROVAL) && changed.contains("changed"),
            "{changed}"
        );
        // A choice for another workspace or another server does not apply here.
        let other_root = [choice(&std::env::temp_dir(), "project", Some(&program))];
        assert!(chosen_program(&other_root, &SPEC, &root, &root, program.clone(), None).is_err());
        let mut other_server = choice(&root, "project", Some(&program));
        other_server.server = "typescript".into();
        assert!(
            chosen_program(&[other_server], &SPEC, &root, &root, program.clone(), None).is_err()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn choosing_the_installed_server_never_runs_the_projects() {
        let (root, program) = workspace("prefer-installed");
        let chosen = [choice(&root, "installed", None)];
        // Not on PATH in the test: not installed -- and never the project's file.
        match chosen_program(&chosen, &SPEC, &root, &root, program.clone(), None) {
            Ok(path) => assert_ne!(
                std::fs::canonicalize(&path).ok(),
                std::fs::canonicalize(&program).ok(),
                "the project's file ran"
            ),
            Err(error) => assert!(error.starts_with("not-installed:"), "{error}"),
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// EXT-33 E0.3 (V3): a workspace that ships its own `tsserver.js` but no `.bin` shim. The
    /// server program resolves to an installed one (outside the workspace), yet it would load the
    /// project's JavaScript, so it is refused until chosen -- keyed to that `.js` file, not the
    /// server program -- and a change to the `.js` asks again.
    #[test]
    fn a_server_that_loads_a_workspace_file_needs_a_choice_keyed_to_that_file() {
        let root = std::env::temp_dir().join(format!("yavin-e03-ts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let root = Scratch::new(root);
        let lib = root.join("node_modules").join("probe").join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        let tsserver = lib.join("server.js");
        std::fs::write(&tsserver, "// the project's own server code\n").unwrap();
        // The server program is installed elsewhere (outside the workspace), on `PATH` under the
        // name the spec resolves, so the "installed" choice can re-resolve it.
        let elsewhere = std::env::temp_dir().join(format!("yavin-e03-bin-{}", std::process::id()));
        std::fs::create_dir_all(&elsewhere).unwrap();
        let elsewhere = Scratch::new(elsewhere);
        let name = if cfg!(windows) {
            "yavin-e01-probe-server.cmd"
        } else {
            "yavin-e01-probe-server"
        };
        let installed = elsewhere.join(name);
        std::fs::write(&installed, "").unwrap();
        let path = Some(std::env::join_paths([&elsewhere]).unwrap());

        // Unchosen: refused, naming the `.js` the server would run -- not the installed program.
        let refused =
            chosen_program(&[], &DELEGATING, &root, &root, installed.clone(), None).unwrap_err();
        assert!(refused.starts_with(NEEDS_APPROVAL), "{refused}");
        // Keyed to the workspace `.js` the server loads, not the installed program's own path.
        assert!(refused.contains("server.js"), "{refused}");
        assert!(
            !refused.contains(&clean_path_str(&installed)),
            "names the js, not the installed program path: {refused}"
        );

        // Chosen "project": the installed program runs (it is what loads the approved `.js`).
        let chosen = ProjectServerChoice {
            root: clean_path_str(&root),
            server: "probe-ts".into(),
            choice: "project".into(),
            program: Some(clean_path_str(&tsserver)),
            sha256: Some(artifact_identity(&tsserver).unwrap()),
            fingerprint: None,
        };
        let ran = chosen_program(
            std::slice::from_ref(&chosen),
            &DELEGATING,
            &root,
            &root,
            installed.clone(),
            None,
        )
        .unwrap();
        assert_eq!(
            ran, installed,
            "the entry program runs; the approved artifact is the .js"
        );

        // The `.js` changes after the choice: asked again.
        // The cheap look says "untouched" only while it is: a chosen record carries one, and
        // the hashes decide whenever it does not match.
        let fingerprinted = ProjectServerChoice {
            fingerprint: artifact_fingerprint(&tsserver).ok(),
            ..chosen.clone()
        };
        assert!(still_the_chosen_code(&fingerprinted, &tsserver));
        std::fs::write(lib.join("later.js"), "// added\n").unwrap();
        assert!(
            !still_the_chosen_code(&fingerprinted, &tsserver),
            "a file added to the package is not the chosen code"
        );
        std::fs::remove_file(lib.join("later.js")).unwrap();
        // A record from an older Yavin has no cheap look at all, and is hashed.
        assert!(still_the_chosen_code(&chosen, &tsserver));

        // The cheap look reads the entry file every time, so its bytes changing is caught even
        // when its length and times are put back exactly as they were.
        let was = std::fs::metadata(&tsserver).unwrap().modified().unwrap();
        let before = std::fs::read(&tsserver).unwrap();
        let same_length: Vec<u8> = before.iter().map(|_| b'x').collect();
        std::fs::write(&tsserver, &same_length).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&tsserver)
            .unwrap()
            .set_modified(was)
            .unwrap();
        assert!(
            !still_the_chosen_code(&fingerprinted, &tsserver),
            "the entry file's bytes are read, not just its size and time"
        );
        std::fs::write(&tsserver, &before).unwrap();

        // A file beside it changes -- the loader is untouched, the code it loads is not. The
        // identity covers the package, so this is asked about too.
        std::fs::write(lib.join("beside.js"), "// added later\n").unwrap();
        let beside = chosen_program(
            std::slice::from_ref(&chosen),
            &DELEGATING,
            &root,
            &root,
            installed.clone(),
            None,
        )
        .unwrap_err();
        assert!(
            beside.starts_with(NEEDS_APPROVAL) && beside.contains("changed"),
            "{beside}"
        );
        std::fs::remove_file(lib.join("beside.js")).unwrap();

        // And the artifact itself changing is asked about, as before.
        std::fs::write(&tsserver, "// swapped\n").unwrap();
        let changed = chosen_program(
            std::slice::from_ref(&chosen),
            &DELEGATING,
            &root,
            &root,
            installed.clone(),
            None,
        )
        .unwrap_err();
        assert!(
            changed.starts_with(NEEDS_APPROVAL) && changed.contains("changed"),
            "{changed}"
        );

        // Chosen "installed", but the installed server would STILL load the project's `.js`:
        // refused rather than run project code unchosen.
        let prefer = [ProjectServerChoice {
            root: clean_path_str(&root),
            server: "probe-ts".into(),
            choice: "installed".into(),
            program: None,
            sha256: None,
            fingerprint: None,
        }];
        let still = chosen_program(
            &prefer,
            &DELEGATING,
            &root,
            &root,
            installed.clone(),
            path.clone(),
        )
        .unwrap_err();
        assert!(
            still.starts_with(NEEDS_APPROVAL) && still.contains("would still run"),
            "{still}"
        );

        // With no workspace `.js`, the installed server is fine and runs as resolved from PATH.
        std::fs::remove_dir_all(root.join("node_modules")).unwrap();
        let ok =
            chosen_program(&prefer, &DELEGATING, &root, &root, installed.clone(), path).unwrap();
        assert_eq!(ok, installed);

        let _ = std::fs::remove_dir_all(elsewhere);
        let _ = std::fs::remove_dir_all(root);
    }

    /// EXT-33 E0.3 (V5): a `PATH` directory inside the workspace must not let "installed" run a
    /// program from the workspace without a choice.
    #[test]
    fn an_installed_path_inside_the_workspace_is_still_the_projects() {
        let root = std::env::temp_dir().join(format!("yavin-e03-pathin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let root = Scratch::new(root);
        let tools = root.join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        let name = if cfg!(windows) {
            "yavin-e01-probe-server.cmd"
        } else {
            "yavin-e01-probe-server"
        };
        let on_path = tools.join(name);
        std::fs::write(&on_path, "").unwrap();
        // The project also provides the server in node_modules/.bin, so a choice is required.
        let bin = root.join("node_modules").join(".bin");
        std::fs::create_dir_all(&bin).unwrap();
        let provided = bin.join(name);
        std::fs::write(&provided, "").unwrap();

        // "installed" re-resolves on PATH only -- but PATH here is a workspace folder, so that
        // program is itself the project's: refused, not run.
        let prefer = [choice(&root, "installed", None)];
        let path_var = Some(std::env::join_paths([&tools]).unwrap());
        // `resolved` is the project's `.bin` copy (what lsp_start would have found first).
        let refused =
            chosen_program(&prefer, &SPEC, &root, &root, provided.clone(), path_var).unwrap_err();
        assert!(
            refused.starts_with(NEEDS_APPROVAL) && refused.contains("would still run"),
            "a PATH entry inside the workspace must not run unchosen: {refused}"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// EXT-33 E0.3 (V6): a program selected from inside the workspace counts as the project's by
    /// its selected location, even if that location is a link -- `within_workspace` is lexical.
    #[test]
    fn a_program_selected_inside_the_workspace_is_the_projects_by_location() {
        let root = std::env::temp_dir().join(format!("yavin-e03-loc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let root = Scratch::new(root);
        let bin = root.join("node_modules").join(".bin");
        std::fs::create_dir_all(&bin).unwrap();
        let selected = bin.join("srv.cmd");
        // The selected location is inside the workspace: project-provided, whatever it points at.
        assert!(within_workspace(&root, &selected));
        assert_eq!(
            project_artifact(&SPEC, &root, &root, &selected),
            Some(selected.clone()),
            "keyed to the selected location, not a canonical target"
        );
        // A path wholly outside the workspace is not the project's.
        let outside = std::env::temp_dir().join("yavin-e03-outside.exe");
        assert!(!within_workspace(&root, &outside));
        assert_eq!(project_artifact(&SPEC, &root, &root, &outside), None);
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod identity_cost_tests {
    use super::*;

    /// Checking a real package's identity costs a fraction of a server's start-up. Run against
    /// this repository's own `typescript` (about 23 MiB), which is as large as these get.
    #[test]
    #[ignore = "measures a real node_modules; run with --ignored"]
    fn checking_a_real_package_is_quick() {
        let package = Path::new("../node_modules/typescript");
        if !package.is_dir() {
            eprintln!("skipped: node_modules/typescript is not there");
            return;
        }
        let file = package.join("lib/tsserver.js");
        let started = std::time::Instant::now();
        let identity = artifact_identity(&file).unwrap();
        let took = started.elapsed();
        assert_eq!(identity.len(), 64);
        assert_ne!(
            identity,
            crate::extension_package::sha256_file(&file).unwrap(),
            "the package, not the loader"
        );
        let cheap = std::time::Instant::now();
        artifact_fingerprint(&file).unwrap();
        let looked = cheap.elapsed();
        eprintln!(
            "{} MiB: {took:?} to hash, {looked:?} to look at",
            crate::extension_package::tree_size(package).unwrap() >> 20
        );
        assert!(looked * 5 < took, "the cheap look is the cheap one");
        assert!(took < std::time::Duration::from_secs(5), "took {took:?}");
    }
}
