use crate::{
    expecting_operation, made_folders, with_file, with_workspace, ExternalFiles, Planned, Watch,
    Workspace,
};
use ide_workspace::file_tree::{temp_nonce, temp_path_for};
use ide_workspace::process::ToolOutput;
use ide_workspace::recovery::{DiskState, Role};
use ide_workspace::resource_events::{Expectation, OperationKind};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    process::Command,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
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

/// Runs ripgrep (`binary`) in `folder` for `options`, until it ends or `cancelled` is set.
fn run_search(
    binary: &std::path::Path,
    folder: &std::path::Path,
    options: SearchOptions,
    cancelled: Arc<AtomicBool>,
) -> Result<ToolOutput, String> {
    let mut cmd = Command::new(binary);
    cmd.current_dir(folder).args(search_args(&options));
    use ide_workspace::process::{capture_classified, CaptureError, DEFAULT_TIMEOUT};
    capture_classified(cmd, options.buffer, cancelled, DEFAULT_TIMEOUT).map_err(|error| match error {
        CaptureError::Cancelled => "Cancelled".to_string(),
        // Its own words: the shared runner's are written for Git.
        CaptureError::TimedOut(_) => format!(
            "The search was stopped after {} seconds. Narrow it with a folder or a file pattern and search again.",
            DEFAULT_TIMEOUT.as_secs()
        ),
        CaptureError::Failed(error) => error,
    })
}

#[tauri::command]
pub async fn search_project(
    app: tauri::AppHandle,
    state: State<'_, Workspace>,
    jobs: State<'_, Jobs>,
    workspace: String,
    id: String,
    options: SearchOptions,
) -> Result<ToolOutput, String> {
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

#[tauri::command(async)]
pub fn write_file_guarded(
    state: State<'_, Workspace>,
    external: State<'_, ExternalFiles>,
    watch: State<'_, Watch>,
    path: String,
    expected: String,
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
        let on_disk = ide_workspace::file_tree::read_text_from(&held)?;
        if on_disk != expected {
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

    /// A test's workspace folder, removed when the test ends -- passed or failed. Removal is
    /// retried briefly: on Windows a file ripgrep just read can stay locked for a moment.
    struct TempRoot(PathBuf);

    impl std::ops::Deref for TempRoot {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl AsRef<Path> for TempRoot {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            for _ in 0..40 {
                if std::fs::remove_dir_all(&self.0).is_ok() || !self.0.exists() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }

    /// A small workspace: ordinary, hidden, ignored, binary and repository-metadata files.
    fn workspace(name: &str) -> TempRoot {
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
        TempRoot(root)
    }

    fn run(root: &Path, request: SearchOptions) -> ToolOutput {
        run_search(&ripgrep(), root, request, Arc::new(AtomicBool::new(false))).unwrap()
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
