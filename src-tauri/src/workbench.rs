use crate::{
    expecting_operation, made_folders, with_file, with_workspace, ExternalFiles, Planned, Watch,
    Workspace,
};
use ide_workspace::file_tree::{temp_nonce, temp_path_for};
use ide_workspace::process::ToolOutput;
use ide_workspace::recovery::{DiskState, Role};
use ide_workspace::resource_events::{Expectation, OperationKind};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use tauri::{Manager, State};

#[derive(Default)]
pub struct Jobs(pub Mutex<HashMap<String, Arc<AtomicBool>>>);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchOptions {
    query: String,
    case_sensitive: bool,
    whole_word: bool,
    regex: bool,
    hidden: bool,
    ignored: bool,
    include: Vec<String>,
    exclude: Vec<String>,
    folder: String,
    buffer: Option<String>,
    files_only: bool,
}

#[tauri::command]
pub fn cancel_search(jobs: State<'_, Jobs>, id: String) -> Result<(), String> {
    if let Some(job) = jobs.0.lock().map_err(|e| e.to_string())?.get(&id) {
        job.store(true, Ordering::Relaxed);
    }
    Ok(())
}

/// The folder a search runs in, once the request is known to be about the workspace that is
/// open now (a search started for another one is refused) and within the supported sizes.
fn search_scope(
    manager: &ide_workspace::file_tree::WorkspaceManager,
    workspace: &str,
    options: &SearchOptions,
) -> Result<std::path::PathBuf, String> {
    if manager.validate_path(workspace)? != manager.root() {
        return Err("Workspace changed; search again".into());
    }
    let folder = manager.validate_path(&options.folder)?;
    if !folder.is_dir() {
        return Err("Search scope must be a directory".into());
    }
    if options.query.len() > MAX_QUERY
        || options
            .buffer
            .as_ref()
            .is_some_and(|b| b.len() > MAX_BUFFER)
    {
        return Err("Search input exceeds supported size".into());
    }
    Ok(folder)
}

/// The longest query, and the largest unsaved buffer, a search accepts.
const MAX_QUERY: usize = 16384;
const MAX_BUFFER: usize = 10 * 1024 * 1024;
/// How many searches may run at once (each a ripgrep process).
const MAX_JOBS: usize = 16;

/// Registers a search under its caller-chosen `id`, for `cancel_search` to reach it.
fn register_job(jobs: &Jobs, id: &str) -> Result<Arc<AtomicBool>, String> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut entries = jobs.0.lock().map_err(|e| e.to_string())?;
    if entries.len() >= MAX_JOBS {
        return Err("Too many searches; wait for cancellation".into());
    }
    if entries.contains_key(id) {
        return Err("Duplicate search request".into());
    }
    entries.insert(id.to_string(), cancelled.clone());
    Ok(cancelled)
}

/// ripgrep's arguments for a request. Nothing in the request becomes part of a command line
/// except as one argument: the query follows `--regexp`, globs follow `--glob`.
fn search_args(options: &SearchOptions) -> Vec<String> {
    let mut args: Vec<String> = [
        "--no-config",
        "--no-follow",
        "--max-filesize",
        "10M",
        "--glob",
        "!.git/**",
        "--glob",
        "!**/.git/**",
    ]
    .map(String::from)
    .to_vec();
    if options.files_only {
        args.extend(["--files", "--null"].map(String::from));
    } else {
        args.extend(["--json", "--encoding", "utf-8", "--color", "never"].map(String::from));
        if !options.regex {
            args.push("--fixed-strings".into());
        }
        if !options.case_sensitive {
            args.push("--ignore-case".into());
        }
        if options.whole_word {
            args.push("--word-regexp".into());
        }
    }
    if options.hidden {
        args.push("--hidden".into());
    }
    if options.ignored {
        args.push("--no-ignore".into());
    }
    for glob in &options.include {
        args.extend(["--glob".to_string(), glob.clone()]);
    }
    for glob in &options.exclude {
        args.extend(["--glob".to_string(), format!("!{glob}")]);
    }
    // Hard exclusions come last so user globs cannot reinclude repository metadata.
    args.extend(["--glob", "!.git/**", "--glob", "!**/.git/**"].map(String::from));
    if !options.files_only {
        args.extend(["--regexp".to_string(), options.query.clone()]);
    }
    args.push("--".into());
    args.push(if options.buffer.is_some() { "-" } else { "." }.into());
    args
}

/// One match's capture groups, as a regex replacement needs them (ED-3).
#[derive(Serialize, Debug, PartialEq)]
pub struct Captures {
    /// Group 0 (the whole match) first; `None` for a group that took no part.
    groups: Vec<Option<String>>,
    /// Named groups that took part, by name.
    names: std::collections::BTreeMap<String, String>,
}

/// The most matched texts one call resolves, and the longest each may be.
const MAX_CAPTURE_TEXTS: usize = 20_000;
const MAX_CAPTURE_TEXT: usize = 64 * 1024;

/// The capture groups of `query` in each of `texts`, where a text is the exact span a search for
/// `query` matched. `None` for a text the pattern does not match whole: the caller refuses the
/// replacement, it never guesses.
///
/// This is the same engine, with the same settings, that found the match -- ripgrep's search is
/// Rust's `regex` with Unicode classes and Unicode case folding. Working the groups out a second
/// time with JavaScript's `RegExp` (ASCII `\w`, other folding) disagreed on text such as `héllo`:
/// the second match failed, every group became empty, and the file was written that way.
pub fn captures_of(
    query: &str,
    case_sensitive: bool,
    texts: &[String],
) -> Result<Vec<Option<Captures>>, String> {
    if texts.len() > MAX_CAPTURE_TEXTS {
        return Err(format!(
            "Too many matches to replace at once ({}); select fewer.",
            texts.len()
        ));
    }
    let pattern = regex::RegexBuilder::new(&format!(r"\A(?:{query})\z"))
        .case_insensitive(!case_sensitive)
        // As ripgrep sets them: `^` and `$` are line anchors.
        .multi_line(true)
        .build()
        .map_err(|error| format!("The pattern could not be read: {error}"))?;
    let names: Vec<Option<&str>> = pattern.capture_names().collect();
    Ok(texts
        .iter()
        .map(|text| {
            if text.len() > MAX_CAPTURE_TEXT {
                return None;
            }
            let found = pattern.captures(text)?;
            let groups: Vec<Option<String>> = found
                .iter()
                .map(|group| group.map(|group| group.as_str().to_string()))
                .collect();
            let named = names
                .iter()
                .enumerate()
                .filter_map(|(index, name)| {
                    Some(((*name)?.to_string(), groups.get(index)?.clone()?))
                })
                .collect();
            Some(Captures {
                groups,
                names: named,
            })
        })
        .collect())
}

/// `captures_of`, for the window: what a regex replace-in-files expands its template with.
#[tauri::command(async)]
pub fn search_captures(
    query: String,
    case_sensitive: bool,
    texts: Vec<String>,
) -> Result<Vec<Option<Captures>>, String> {
    captures_of(&query, case_sensitive, &texts)
}

/// How long a search may run before it is stopped, and the number the window tells the user
/// (WS-5.2). Search's own, not the runner's: a search of a very large tree is legitimate work
/// where a two-minute Git command has hung, and the two deadlines move for different reasons.
/// The message names this many seconds, so there is one place to change.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(120);

/// A search's output, and whether it ran out of time (WS-5.2).
///
/// `stopped_after_seconds` is set only when the search was stopped at its deadline: then
/// `output` holds the records it had written by then -- whole records, never half of one --
/// and the search is a success with less in it, not a failure. A search killed after two
/// minutes of work has usually found most of what the user was looking for, and reporting it
/// as an error threw all of that away and said "no results" for a search that had plenty.
#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SearchOutput {
    #[serde(flatten)]
    output: ToolOutput,
    stopped_after_seconds: Option<u64>,
}

/// What separates one of a search's records from the next: a `--json` search writes one record
/// per line, a file listing (`--files --null`) a NUL after each name.
fn record_separator(options: &SearchOptions) -> char {
    if options.files_only {
        '\0'
    } else {
        '\n'
    }
}

/// Cuts `output` back to the end of its last whole record, for output that was stopped
/// part-way through one.
///
/// Nothing at all is kept when there is no whole record: half of a JSON record is not a
/// smaller answer but an unparseable one, and the reader that meets it discards the entire
/// search rather than the one record. (The runner keeps a cut first line, which is the right
/// choice for output a person reads; a record a parser reads is different.)
fn to_last_record(output: &mut String, separator: char) {
    match output.rfind(separator) {
        Some(at) => output.truncate(at + separator.len_utf8()),
        None => output.clear(),
    }
}

/// Runs `search` (ripgrep) until it ends, `timeout` passes or `cancelled` is set, reading its
/// output as records ending in `separator`.
fn capture_search(
    search: Command,
    buffer: Option<String>,
    cancelled: Arc<AtomicBool>,
    timeout: Duration,
    separator: char,
) -> Result<SearchOutput, String> {
    use ide_workspace::process::{capture_with, Caps, CaptureError};
    let caps = Caps {
        // Records, not text: output cut at the byte its limit fell on leaves half a JSON
        // record that nothing can read. A file listing's names are NUL-separated, so its
        // last name is cut back by the window instead (`parseFileList`).
        line_oriented: separator == '\n',
        ..Caps::default()
    };
    match capture_with(search, buffer, cancelled, Some(timeout), caps) {
        Ok(output) => Ok(SearchOutput {
            output,
            stopped_after_seconds: None,
        }),
        Err(CaptureError::Cancelled) => Err("Cancelled".to_string()),
        // Out of time, not failed: what it had written is the answer, and the window says it
        // is a short one. The runner hands over the buffers as they stood when it killed the
        // search, so the last record is as likely as not to be half-written.
        Err(CaptureError::TimedOut(mut partial)) => {
            to_last_record(&mut partial.stdout, separator);
            Ok(SearchOutput {
                output: *partial,
                stopped_after_seconds: Some(timeout.as_secs()),
            })
        }
        Err(CaptureError::Failed(error)) => Err(error),
    }
}

/// Runs ripgrep (`binary`) in `folder` for `options`, until it ends, its deadline passes or
/// `cancelled` is set.
fn run_search(
    binary: &std::path::Path,
    folder: &std::path::Path,
    options: SearchOptions,
    cancelled: Arc<AtomicBool>,
) -> Result<SearchOutput, String> {
    run_search_within(binary, folder, options, cancelled, SEARCH_TIMEOUT)
}

/// `run_search` with the deadline given, so a test can watch one pass without waiting out
/// search's own.
fn run_search_within(
    binary: &std::path::Path,
    folder: &std::path::Path,
    options: SearchOptions,
    cancelled: Arc<AtomicBool>,
    timeout: Duration,
) -> Result<SearchOutput, String> {
    let mut cmd = Command::new(binary);
    cmd.current_dir(folder).args(search_args(&options));
    let separator = record_separator(&options);
    capture_search(cmd, options.buffer, cancelled, timeout, separator)
}

#[tauri::command]
pub async fn search_project(
    app: tauri::AppHandle,
    state: State<'_, Workspace>,
    jobs: State<'_, Jobs>,
    workspace: String,
    id: String,
    options: SearchOptions,
) -> Result<SearchOutput, String> {
    let folder = with_workspace(&state, |m| search_scope(m, &workspace, &options))?;
    let binary = if cfg!(debug_assertions) {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("resources/search/rg.exe")
    } else {
        app.path()
            .resource_dir()
            .map_err(|e| e.to_string())?
            .join("resources/search/rg.exe")
    };
    if !binary.is_file() {
        return Err("Search tool is missing. Run scripts/setup-search.ps1 and rebuild.".into());
    }
    let cancelled = register_job(&jobs, &id)?;
    let result = tauri::async_runtime::spawn_blocking(move || {
        run_search(&binary, &folder, options, cancelled)
    })
    .await
    .map_err(|e| e.to_string());
    jobs.0.lock().map_err(|e| e.to_string())?.remove(&id);
    result?
}

/// REL-9.3: the third-party notices, read out of the bundle so the About dialog can show them.
///
/// The notice has to be reachable in the product and not only inside the installer: a licence that
/// requires its text be distributed is not satisfied by a file nobody can open. The same two-branch
/// resource lookup as `search_project` above -- the manifest directory in a development build,
/// `resource_dir` in a packaged one -- because in development the file sits in the source tree and
/// after packaging it sits beside the executable.
///
/// Capped: the dialog renders this into the window, and the file grows with the dependency tree.
/// At 4 MB the cap is some six times today's 650 KB, so it bounds a pathological case without
/// truncating a real one -- and a truncated notice is worse than an honest refusal, so the cap
/// refuses rather than trims.
#[tauri::command]
pub fn read_notices(app: tauri::AppHandle) -> Result<String, String> {
    const MAX_NOTICES: u64 = 4 * 1024 * 1024;
    let path = if cfg!(debug_assertions) {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("resources/notices/THIRD_PARTY_NOTICES.txt")
    } else {
        app.path()
            .resource_dir()
            .map_err(|e| e.to_string())?
            .join("resources/notices/THIRD_PARTY_NOTICES.txt")
    };
    let size = std::fs::metadata(&path)
        .map_err(|_| {
            "The third-party notices are not in this build. Run scripts/notices.mjs and rebuild."
                .to_string()
        })?
        .len();
    if size > MAX_NOTICES {
        return Err(format!(
            "The third-party notices are {size} bytes, over the {MAX_NOTICES} this dialog shows."
        ));
    }
    std::fs::read_to_string(&path).map_err(|e| format!("The notices cannot be read: {e}"))
}

/// What a guarded save says the file still holds, and proves before it writes.
///
/// A save sends `Fingerprint`: the SHA-256 of the bytes the editor read, in lowercase hex. It
/// used to send the whole previous document, so every save of a 10 MB file put a second copy
/// of it across the IPC and compared it here byte for byte -- all to answer one question, "is
/// this still the file I read?", which a hash answers at a fixed cost.
///
/// `Text` stays for the caller that holds the text it expects and not the file that text was
/// read from: the applier of a workspace edit, which replaces files no editor is showing.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Expected {
    Fingerprint(String),
    Text(String),
}

/// The fingerprint of `bytes`: the function the renderer runs over the bytes it read, so that
/// the two sides compute one number and neither needs to know the other's code.
fn fingerprint_of(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Whether the file is still the one the editor expects to replace.
///
/// `on_disk` is what `read_text_from` returned for the handle the save holds, and that is a
/// plain UTF-8 decode of everything in the file: its bytes are the file's bytes, byte order
/// mark and `\r\n` included, and the fingerprint is of those. Hashing the editor's *text*
/// instead would hash a mark-less, LF-only round trip of the file -- not what the file holds --
/// and a CRLF file, or one with a byte order mark, would never match its own fingerprint.
fn still_expected(on_disk: &str, expected: &Expected) -> bool {
    match expected {
        Expected::Text(text) => on_disk == text,
        Expected::Fingerprint(hash) => {
            fingerprint_of(on_disk.as_bytes()).eq_ignore_ascii_case(hash)
        }
    }
}

#[tauri::command(async)]
pub fn write_file_guarded(
    state: State<'_, Workspace>,
    external: State<'_, ExternalFiles>,
    watch: State<'_, Watch>,
    path: String,
    expected: Expected,
    content: String,
) -> Result<u64, String> {
    // Inside the workspace, or a file outside it that the user picked in a dialog (ED-2).
    with_file(&state, &external, &path, |manager| {
        // One operation: the temporary file the bytes are written to first (gone again, or
        // holding exactly them), the rename onto the target, and the target's final bytes.
        let target = manager.validate_path(&path)?;
        // The file is held open from here until the save has finished (WS-2). Checking that it
        // is still what the editor opened and then writing used to be two separate visits to
        // the path, and whatever a formatter, a `git checkout` or another editor wrote in
        // between was overwritten without a word. Nothing can write to it while it is held.
        let mut held = ide_workspace::recovery::hold_for_save(&target).map_err(|error| {
            format!(
                "Cannot save {}: {error}",
                target.file_name().unwrap_or_default().to_string_lossy()
            )
        })?;
        // Still the file the editor read -- proved against the bytes behind the handle that is
        // about to be written, not against the path, and not against a hash taken earlier.
        let on_disk = ide_workspace::file_tree::read_text_from(&held)?;
        if !still_expected(&on_disk, &expected) {
            return Err(
                "File changed on disk. Reopen or review its current contents before saving.".into(),
            );
        }
        let nonce = temp_nonce();
        let new = content.as_bytes();
        // Recovery's record of the file before the save: its exact bytes on disk (just shown
        // to be what the editor opened, through the handle that still holds it), so an
        // interrupted save can be finished only if the file is still exactly that.
        let before = DiskState::file(on_disk.as_bytes());
        let mut plan = made_folders(&target);
        plan.push(
            Planned::new(
                temp_path_for(&target, nonce),
                Expectation::transient(new),
                DiskState::file(new),
            )
            .pre(DiskState::Absent)
            .role(Role::Temporary),
        );
        plan.push(
            Planned::new(target, Expectation::content(new), DiskState::file(new)).pre(before),
        );
        // The operation's id goes back to the document that saved, which recognises the
        // watcher's report of this write by it.
        expecting_operation(&watch, OperationKind::Save, plan, || {
            manager.write_file_held(&path, &content, nonce, &mut held)
        })
        .map(|(id, ())| id)
    })
}

#[cfg(test)]
mod search_tests {
    use super::*;
    use crate::test_scratch::Scratch;
    use ide_workspace::file_tree::WorkspaceManager;
    use std::path::{Path, PathBuf};

    fn options(query: &str) -> SearchOptions {
        SearchOptions {
            query: query.into(),
            case_sensitive: false,
            whole_word: false,
            regex: false,
            hidden: false,
            ignored: false,
            include: vec![],
            exclude: vec![],
            folder: String::new(),
            buffer: None,
            files_only: false,
        }
    }

    /// The packaged ripgrep (`scripts/setup-search.ps1`), which CI installs before the tests.
    fn ripgrep() -> PathBuf {
        let binary = Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/search/rg.exe");
        assert!(
            binary.is_file(),
            "run scripts/setup-search.ps1: the search tool is part of the product"
        );
        binary
    }

    /// A small workspace: ordinary, hidden, ignored, binary and repository-metadata files.
    fn workspace(name: &str) -> Scratch {
        let root = std::env::temp_dir().join(format!("yavin-search-{name}-{}", std::process::id()));
        for dir in ["src", ".hidden", "build", ".git", "nested/.git"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        let write = |path: &str, text: &[u8]| std::fs::write(root.join(path), text).unwrap();
        write(
            "src/a.ts",
            b"const Needle = 1;\nneedle();\nneedles everywhere\n",
        );
        write("src/b.rs", b"fn needle() {}\r\n");
        write(".hidden/c.txt", b"needle in hiding\n");
        write(".gitignore", b"build/\n");
        write("build/out.js", b"needle built\n");
        write("blob.bin", b"needle\x00\x01\x02 binary");
        write(".git/config", b"needle in the repository\n");
        write("nested/.git/HEAD", b"needle nested\n");
        Scratch::new(root)
    }

    fn run(root: &Path, request: SearchOptions) -> ToolOutput {
        run_search(&ripgrep(), root, request, Arc::new(AtomicBool::new(false)))
            .unwrap()
            .output
    }

    /// The files with a match, relative and sorted.
    fn matched(output: &ToolOutput) -> Vec<String> {
        let mut files: Vec<String> = output
            .stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|event| event["type"] == "match")
            .filter_map(|event| event["data"]["path"]["text"].as_str().map(String::from))
            .map(|path| path.replace('\\', "/").trim_start_matches("./").to_string())
            .collect();
        files.sort();
        files.dedup();
        files
    }

    fn count(output: &ToolOutput) -> usize {
        output
            .stdout
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|event| event["type"] == "match")
            .map(|event| event["data"]["submatches"].as_array().map_or(0, Vec::len))
            .sum()
    }

    #[test]
    fn arguments_follow_the_request_and_keep_repository_metadata_out_last() {
        let mut request = options("a.b");
        let args = search_args(&request);
        assert!(args.contains(&"--fixed-strings".into()));
        assert!(args.contains(&"--ignore-case".into()));
        assert!(!args.contains(&"--word-regexp".into()));
        // The query is one argument, after --regexp; never part of anything else.
        let at = args.iter().position(|a| a == "--regexp").unwrap();
        assert_eq!(args[at + 1], "a.b");
        assert_eq!(&args[args.len() - 2..], ["--", "."]);

        request.regex = true;
        request.case_sensitive = true;
        request.whole_word = true;
        request.hidden = true;
        request.ignored = true;
        request.include = vec!["*.ts".into()];
        request.exclude = vec!["src/**".into()];
        request.buffer = Some("text".into());
        let args = search_args(&request);
        for absent in ["--fixed-strings", "--ignore-case"] {
            assert!(!args.contains(&absent.into()), "{absent}");
        }
        for present in ["--word-regexp", "--hidden", "--no-ignore"] {
            assert!(args.contains(&present.into()), "{present}");
        }
        // User globs first, then the hard exclusions, so `.git` cannot be re-included.
        let include = args.iter().position(|a| a == "*.ts").unwrap();
        let exclude = args.iter().position(|a| a == "!src/**").unwrap();
        let hard = args.iter().rposition(|a| a == "!**/.git/**").unwrap();
        assert!(include < hard && exclude < hard);
        assert_eq!(&args[args.len() - 2..], ["--", "-"]); // the buffer, on stdin

        request.files_only = true;
        let args = search_args(&request);
        assert!(args.contains(&"--files".into()) && !args.contains(&"--regexp".into()));
    }

    #[test]
    fn a_request_for_another_workspace_or_outside_it_is_refused() {
        let root = workspace("scope");
        let manager = WorkspaceManager::new(&root).unwrap();
        let workspace = root.to_string_lossy().into_owned();
        let mut request = options("x");
        request.folder = root.join("src").to_string_lossy().into_owned();
        assert_eq!(
            search_scope(&manager, &workspace, &request).unwrap(),
            manager.validate_path(root.join("src")).unwrap()
        );
        // Another workspace (it changed while the search was on its way).
        let other = root.join("src").to_string_lossy().into_owned();
        assert_eq!(
            search_scope(&manager, &other, &request).unwrap_err(),
            "Workspace changed; search again"
        );
        // A scope outside the workspace, or not a folder.
        request.folder = root
            .join("..")
            .join("elsewhere")
            .to_string_lossy()
            .into_owned();
        assert!(search_scope(&manager, &workspace, &request).is_err());
        request.folder = root.join("src/a.ts").to_string_lossy().into_owned();
        assert_eq!(
            search_scope(&manager, &workspace, &request).unwrap_err(),
            "Search scope must be a directory"
        );
        // Too large to search.
        request.folder = workspace.clone();
        request.query = "q".repeat(MAX_QUERY + 1);
        assert!(search_scope(&manager, &workspace, &request).is_err());
        request.query = "q".into();
        request.buffer = Some("b".repeat(MAX_BUFFER + 1));
        assert!(search_scope(&manager, &workspace, &request).is_err());
    }

    #[test]
    fn capture_groups_come_from_the_engine_that_searched() {
        let texts = |list: &[&str]| list.iter().map(|text| text.to_string()).collect::<Vec<_>>();
        // `\w` is Unicode, as it is in the search: the whole word is group 1. (JavaScript's `\w`
        // is ASCII: it did not match this text at all, and group 1 was written as nothing.)
        let found = captures_of(r"(\w+)_x", true, &texts(&["héllo_x", "plain_x"])).unwrap();
        assert_eq!(
            found[0].as_ref().unwrap().groups,
            [Some("héllo_x".to_string()), Some("héllo".to_string())]
        );
        assert_eq!(
            found[1].as_ref().unwrap().groups[1].as_deref(),
            Some("plain")
        );
        // Named groups, and one that took no part.
        let found = captures_of(
            r"(?P<key>\w+)=(?P<value>\d+)?",
            true,
            &texts(&["n=", "n=42"]),
        )
        .unwrap();
        let first = found[0].as_ref().unwrap();
        assert_eq!(first.groups[2], None);
        assert_eq!(first.names.get("key").map(String::as_str), Some("n"));
        assert!(!first.names.contains_key("value"));
        assert_eq!(
            found[1]
                .as_ref()
                .unwrap()
                .names
                .get("value")
                .map(String::as_str),
            Some("42")
        );
        // Unicode case folding, as `--ignore-case` does it.
        assert!(captures_of("straße", false, &texts(&["STRAßE"])).unwrap()[0].is_some());
        assert!(captures_of("straße", true, &texts(&["STRAßE"])).unwrap()[0].is_none());
        // A text the pattern does not match whole is refused, never guessed at.
        let found = captures_of(r"(\d+)", true, &texts(&["12", "12a", ""])).unwrap();
        assert!(found[0].is_some() && found[1].is_none() && found[2].is_none());
        // A pattern that cannot be read is an error, and so is an unreasonable request.
        assert!(captures_of("(", true, &texts(&["x"])).is_err());
        assert!(captures_of("x", true, &vec!["x".to_string(); MAX_CAPTURE_TEXTS + 1]).is_err());
    }

    #[test]
    fn searches_are_registered_once_each_and_bounded() {
        let jobs = Jobs::default();
        let first = register_job(&jobs, "one").unwrap();
        assert_eq!(
            register_job(&jobs, "one").unwrap_err(),
            "Duplicate search request"
        );
        for i in 1..MAX_JOBS {
            register_job(&jobs, &format!("job-{i}")).unwrap();
        }
        assert!(register_job(&jobs, "one-too-many").is_err());
        // Cancelling reaches the search by its id.
        jobs.0.lock().unwrap()["one"].store(true, Ordering::Relaxed);
        assert!(first.load(Ordering::Relaxed));
    }

    #[test]
    fn literal_regex_case_and_whole_word_search_as_asked() {
        let root = workspace("match");
        // Literal and case-insensitive by default: `Needle`, `needle`, `needles` all count.
        assert_eq!(count(&run(&root, options("needle"))), 4);
        let mut request = options("needle");
        request.case_sensitive = true;
        assert_eq!(count(&run(&root, request)), 3);
        let mut request = options("needle");
        request.whole_word = true;
        assert_eq!(count(&run(&root, request)), 3); // not `needles`
                                                    // A regex only when asked: as a literal, `need.e` matches nothing.
        assert_eq!(count(&run(&root, options("need.e"))), 0);
        let mut request = options("need.e");
        request.regex = true;
        assert_eq!(count(&run(&root, request)), 4);
    }

    #[test]
    fn globs_hidden_and_ignored_files_and_repository_metadata() {
        let root = workspace("files");
        assert_eq!(
            matched(&run(&root, options("needle"))),
            ["src/a.ts", "src/b.rs"]
        );
        let mut request = options("needle");
        request.include = vec!["*.rs".into()];
        assert_eq!(matched(&run(&root, request)), ["src/b.rs"]);
        let mut request = options("needle");
        request.exclude = vec!["*.rs".into()];
        assert_eq!(matched(&run(&root, request)), ["src/a.ts"]);
        // Hidden and ignored files on request -- and `.git` never, even asked for by a glob.
        let mut request = options("needle");
        request.hidden = true;
        request.ignored = true;
        request.include = vec![".git/**".into(), "**".into()];
        let everything = matched(&run(&root, request));
        assert!(everything.contains(&".hidden/c.txt".to_string()));
        assert!(everything.contains(&"build/out.js".to_string()));
        assert!(
            !everything.iter().any(|path| path.contains(".git/")),
            "{everything:?}"
        );
        // A binary file is not reported as a text match.
        assert!(!everything.contains(&"blob.bin".to_string()));
    }

    #[test]
    fn an_unsaved_buffer_is_searched_from_stdin_and_a_listing_names_files() {
        let root = workspace("buffer");
        let mut request = options("unsaved");
        request.buffer = Some("first line\nan unsaved edit\n".into());
        let output = run(&root, request);
        assert_eq!(count(&output), 1);
        assert!(output.stdout.contains("\"line_number\":2"));
        let mut request = options("");
        request.files_only = true;
        let output = run(&root, request);
        let mut names: Vec<String> = output
            .stdout
            .split('\0')
            .filter(|name| !name.is_empty())
            .map(|name| name.replace('\\', "/").trim_start_matches("./").to_string())
            .collect();
        names.sort();
        assert_eq!(names, ["blob.bin", "src/a.ts", "src/b.rs"]);
    }

    /// EXT-33 E0: an extension's `workspace.findFiles`, as the window asks for it -- hidden and
    /// ignored files found (as VS Code's), repository metadata never; a glob is only ever a glob.
    #[test]
    fn a_listing_for_an_extension_finds_hidden_and_ignored_files_never_git_and_globs_stay_globs() {
        let root = workspace("find");
        let names = |include: &[&str], exclude: &[&str]| {
            let mut request = options("");
            request.files_only = true;
            request.hidden = true;
            request.ignored = true;
            request.include = include.iter().map(|g| g.to_string()).collect();
            request.exclude = exclude.iter().map(|g| g.to_string()).collect();
            let output = run(&root, request);
            let mut names: Vec<String> = output
                .stdout
                .split('\0')
                .filter(|name| !name.is_empty())
                .map(|name| name.replace('\\', "/").trim_start_matches("./").to_string())
                .collect();
            names.sort();
            (names, output.stdout, output.stderr)
        };
        let (all, _, _) = names(&["**"], &[]);
        assert_eq!(
            all,
            [
                ".gitignore",
                ".hidden/c.txt",
                "blob.bin",
                "build/out.js",
                "src/a.ts",
                "src/b.rs"
            ]
        );
        assert_eq!(names(&["**/*.ts"], &[]).0, ["src/a.ts"]);
        assert_eq!(names(&["src/**"], &["**/*.rs"]).0, ["src/a.ts"]);
        // Values that look like ripgrep's options are its glob's value: nothing matches, and
        // ripgrep neither prints its version nor runs a preprocessor.
        for hostile in ["--version", "--pre=whoami", "-uuu"] {
            let (found, stdout, stderr) = names(&[hostile], &[]);
            assert!(found.is_empty(), "{hostile}: {found:?}");
            assert!(
                !stdout.contains("ripgrep") && !stderr.contains("ripgrep "),
                "{hostile}: {stdout} {stderr}"
            );
        }
    }

    /// A stand-in for ripgrep that writes `records`, one per line, then `half` with no line
    /// ending at all, and then never ends -- the shape of a search killed at its deadline with
    /// output already in the pipe and one record only part-way written.
    fn a_search_that_never_ends(root: &Path, name: &str, records: &[&str], half: &str) -> Command {
        let script = root.join(format!("{name}.cmd"));
        let mut text = String::from("@echo off\r\n");
        for record in records {
            text.push_str(&format!("echo {record}\r\n"));
        }
        // Written without a line ending, as a record cut off part-way through arrives.
        text.push_str(&format!("<nul set /p ={half}\r\n"));
        // Long enough that only the deadline can end it; the runner kills the whole tree.
        text.push_str("ping -n 60 127.0.0.1 >nul\r\n");
        std::fs::write(&script, text).unwrap();
        let mut cmd = Command::new("cmd");
        cmd.current_dir(root)
            .args(["/c", &script.to_string_lossy()]);
        cmd
    }

    fn records_of(output: &SearchOutput) -> Vec<serde_json::Value> {
        output
            .output
            .stdout
            .lines()
            .map(|line| {
                serde_json::from_str(line)
                    .unwrap_or_else(|error| panic!("not a whole record: {line:?} ({error})"))
            })
            .collect()
    }

    /// WS-5.2: a search that runs out of time keeps the matches it found. It used to be an
    /// error with no payload, so every match the machine had already paid for was thrown away
    /// and the user was told the search had failed.
    #[test]
    fn a_search_stopped_at_its_deadline_returns_the_matches_it_found() {
        let root = workspace("deadline");
        let found = |path: &str| {
            format!(
                r#"{{"type":"match","data":{{"path":{{"text":"{path}"}},"lines":{{"text":"needle"}},"line_number":1,"submatches":[{{"start":0,"end":6}}]}}}}"#
            )
        };
        let cmd = a_search_that_never_ends(
            &root,
            "slow",
            &[&found("src/a.ts"), &found("src/b.rs")],
            r#"{"type":"match","data":{"path":{"text":"src/c.cut"#,
        );
        let output = capture_search(
            cmd,
            None,
            Arc::new(AtomicBool::new(false)),
            Duration::from_millis(1500),
            '\n',
        )
        .expect("a search out of time is a smaller answer, not a failure");
        // It says it was cut short, in search's own seconds.
        assert_eq!(output.stopped_after_seconds, Some(1));
        // And it is neither a failure nor empty: the matches it had are here.
        let records = records_of(&output);
        assert_eq!(records.len(), 2, "{:?}", output.output.stdout);
        assert_eq!(records[0]["data"]["path"]["text"], "src/a.ts");
        assert_eq!(records[1]["data"]["path"]["text"], "src/b.rs");
        // Whole records only: the one the kill landed inside is gone, not half-reported.
        assert!(
            output.output.stdout.ends_with('\n') && !output.output.stdout.contains("src/c.cut"),
            "{:?}",
            output.output.stdout
        );
    }

    /// A file listing's records are NUL-separated names, not lines: the form the request asks
    /// for decides where its output may be cut.
    #[test]
    fn a_file_listing_is_cut_between_names_and_a_search_between_lines() {
        let mut request = options("needle");
        assert_eq!(record_separator(&request), '\n');
        request.files_only = true;
        assert_eq!(record_separator(&request), '\0');
        // And a real listing out of time is a result too, whose names are whole ones.
        let root = workspace("deadline-list");
        let output = run_search_within(
            &ripgrep(),
            &root,
            request,
            Arc::new(AtomicBool::new(false)),
            Duration::from_millis(1),
        )
        .expect("a listing out of time is a smaller answer, not a failure");
        assert_eq!(output.stopped_after_seconds, Some(0));
        let listed = &output.output.stdout;
        assert!(
            listed.is_empty() || listed.ends_with('\0'),
            "{listed:?} ends part-way through a name"
        );
    }

    /// Cutting back to the last whole record, for each of the two record forms.
    #[test]
    fn partial_output_is_cut_back_to_its_last_whole_record() {
        let cut = |text: &str, separator: char| {
            let mut text = text.to_string();
            to_last_record(&mut text, separator);
            text
        };
        assert_eq!(cut("{\"a\":1}\n{\"b\"", '\n'), "{\"a\":1}\n");
        assert_eq!(cut("{\"a\":1}\n", '\n'), "{\"a\":1}\n");
        assert_eq!(cut("a.ts\0b.t", '\0'), "a.ts\0");
        // No whole record at all: nothing, rather than half of one for a parser to choke on.
        assert_eq!(cut("{\"a\"", '\n'), "");
        assert_eq!(cut("", '\n'), "");
    }

    /// The real search, through the deadline it is given: stopped, but not an error -- and a
    /// search that finishes says nothing about a deadline at all.
    #[test]
    fn the_real_search_past_its_deadline_is_a_result_not_an_error() {
        let root = workspace("deadline-rg");
        let stopped = run_search_within(
            &ripgrep(),
            &root,
            options("needle"),
            Arc::new(AtomicBool::new(false)),
            Duration::from_millis(1),
        )
        .expect("a search out of time is a smaller answer, not a failure");
        assert_eq!(stopped.stopped_after_seconds, Some(0));
        let finished = run_search(
            &ripgrep(),
            &root,
            options("needle"),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        assert_eq!(finished.stopped_after_seconds, None);
        assert_eq!(count(&finished.output), 4);
    }

    #[test]
    fn a_cancelled_search_ends_without_results() {
        let root = workspace("cancel");
        let error = run_search(
            &ripgrep(),
            &root,
            options("needle"),
            Arc::new(AtomicBool::new(true)),
        )
        .unwrap_err();
        assert_eq!(error, "Cancelled");
    }
}

#[cfg(test)]
mod guard_tests {
    use super::*;
    use crate::test_scratch::Scratch;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicU64;

    fn temp(label: &str) -> Scratch {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "yavin-guard-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch::new(dir)
    }

    /// A file holding exactly `raw`.
    fn file(dir: &Path, raw: &str) -> PathBuf {
        let path = dir.join("a.ts");
        std::fs::write(&path, raw).unwrap();
        path
    }

    /// What a save sends for a file the editor read as `raw`: a fingerprint of those bytes.
    fn sent(raw: &str) -> Expected {
        Expected::Fingerprint(fingerprint_of(raw.as_bytes()))
    }

    /// The file as the guard sees it: held open for the save, and read through that handle.
    fn read_held(path: &Path) -> String {
        let held = ide_workspace::recovery::hold_for_save(path).unwrap();
        ide_workspace::file_tree::read_text_from(&held).unwrap()
    }

    /// Both sides hash the same bytes with the same function, so neither can be ahead of the
    /// other: this is the function, pinned to the published SHA-256 of "abc" (FIPS 180-4).
    #[test]
    fn the_fingerprint_is_the_sha_256_of_the_bytes() {
        assert_eq!(
            fingerprint_of(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn a_fingerprint_of_the_bytes_on_disk_is_what_the_save_expects() {
        let dir = temp("match");
        let path = file(&dir, "export const a = 1;\n");
        assert!(still_expected(
            &read_held(&path),
            &sent("export const a = 1;\n")
        ));
    }

    /// The point of the hash: a file changed underneath the editor is still caught, and not
    /// by its size. These two differ in one byte and not at all in length.
    #[test]
    fn a_change_of_the_very_same_length_is_refused() {
        let opened = "export const a = 1;\n";
        let changed = "export const a = 2;\n";
        assert_eq!(opened.len(), changed.len(), "the same number of bytes");
        assert_ne!(
            fingerprint_of(opened.as_bytes()),
            fingerprint_of(changed.as_bytes())
        );
        let dir = temp("same-length");
        let path = file(&dir, changed);
        assert!(
            !still_expected(&read_held(&path), &sent(opened)),
            "a file changed under the editor is not the file it read"
        );
    }

    /// The fingerprint is of the file, not of the document: a document's text has no byte
    /// order mark and only LF endings, whatever the file holds.
    #[test]
    fn the_fingerprint_is_of_the_file_and_not_of_the_editor_s_text() {
        let dir = temp("bom-crlf");
        let raw = "\u{feff}a\r\nb\r\n";
        let path = file(&dir, raw);
        let on_disk = read_held(&path);
        assert_eq!(on_disk, raw, "read through the handle, byte for byte");
        assert!(still_expected(&on_disk, &sent(raw)));
        assert!(
            !still_expected(&on_disk, &sent("a\nb\n")),
            "the text the editor shows is not what the file holds"
        );
    }

    /// The applier of a workspace edit holds the text it expects and not the file it came
    /// from, so the whole text stays an expectation the command accepts.
    #[test]
    fn the_whole_previous_text_is_still_an_expectation() {
        let dir = temp("text");
        let path = file(&dir, "before\n");
        let on_disk = read_held(&path);
        assert!(still_expected(&on_disk, &Expected::Text("before\n".into())));
        assert!(!still_expected(
            &on_disk,
            &Expected::Text("beforf\n".into())
        ));
    }

    /// The two shapes the renderer sends, read as the command reads them -- and a bare string
    /// is not one of them, so no caller can go back to shipping the whole document unasked.
    #[test]
    fn the_command_reads_the_shapes_the_renderer_sends() {
        let fingerprint: Expected = serde_json::from_str(r#"{"fingerprint":"abcd"}"#).unwrap();
        assert!(matches!(fingerprint, Expected::Fingerprint(hash) if hash == "abcd"));
        let text: Expected = serde_json::from_str(r#"{"text":"before\n"}"#).unwrap();
        assert!(matches!(text, Expected::Text(raw) if raw == "before\n"));
        assert!(serde_json::from_str::<Expected>(r#""before\n""#).is_err());
    }
}
