//! LH-6.2: what the exclusion rules leave out when they are applied to a real tree -- a
//! project's own `.gitignore`, a built-in name that needs its project marker beside it, and
//! letter case where the filesystem folds it.
//!
//! The rules themselves are unit-tested in `src/exclude.rs`, against paths and nothing else.
//! These go through a scan, because the questions here are about files on disk: whether a
//! marker is beside a directory, and whether the scan reads the ignore files at all.

mod common;

use common::*;
use ide_localgit::exclude::{RuleSource, Rules};
use ide_localgit::*;
use std::sync::Mutex;

fn setup(label: &str) -> (Fixture, Mutex<Repository>, SnapshotEngine) {
    let f = Fixture::new(label);
    let repo = Mutex::new(f.open().unwrap());
    let engine = engine_for(&repo, &f.project);
    (f, repo, engine)
}

/// The point of the layer: a project already names its build output, and Local History reads
/// that instead of making the user name it a second time.
#[test]
fn a_directory_a_projects_gitignore_names_is_not_snapshotted() {
    let (f, repo, engine) = setup("exclude-gitignore");
    write(&f.project.join(".gitignore"), "dist/\n*.log\n");
    write(&f.project.join("src.ts"), "kept");
    write(&f.project.join("noisy.log"), "left out");
    std::fs::create_dir_all(f.project.join("dist")).unwrap();
    write(&f.project.join("dist/bundle.js"), "left out");

    let snap = persist(&engine, &repo);
    let recorded: Vec<String> = disk_listing(&repo, &snap).into_keys().collect();
    assert_eq!(recorded, [".gitignore", "src.ts"]);
    assert!(snap.problems.is_empty());
}

/// `.yavinignore` is the inner layer, so the user's own file brings back what the project's
/// does not want -- which is why Local History has a file of its own at all.
#[test]
fn a_yavinignore_brings_back_what_the_gitignore_left_out() {
    let (f, repo, engine) = setup("exclude-both-files");
    write(&f.project.join(".gitignore"), "dist/\n");
    write(&f.project.join(".yavinignore"), "!dist/\n");
    std::fs::create_dir_all(f.project.join("dist")).unwrap();
    write(&f.project.join("dist/bundle.js"), "kept after all");

    let snap = persist(&engine, &repo);
    let recorded: Vec<String> = disk_listing(&repo, &snap).into_keys().collect();
    assert!(
        recorded.contains(&"dist/bundle.js".to_string()),
        "{recorded:?}"
    );
}

/// A nested `.gitignore` decides for its own directory, the deepest first, exactly as the
/// syntax says -- and the scan has to read it to know that.
#[test]
fn a_nested_gitignore_decides_for_its_own_directory() {
    let (f, repo, engine) = setup("exclude-nested-gitignore");
    write(&f.project.join(".gitignore"), "*.tmp\n");
    std::fs::create_dir_all(f.project.join("keep")).unwrap();
    write(&f.project.join("keep/.gitignore"), "!*.tmp\n");
    write(&f.project.join("a.tmp"), "left out");
    write(&f.project.join("keep/b.tmp"), "kept");

    let snap = persist(&engine, &repo);
    let recorded: Vec<String> = disk_listing(&repo, &snap).into_keys().collect();
    assert!(!recorded.contains(&"a.tmp".to_string()), "{recorded:?}");
    assert!(recorded.contains(&"keep/b.tmp".to_string()), "{recorded:?}");
}

/// A secret stays out however a project's ignore file is written: nothing it ships can pull
/// one into the store.
#[test]
fn a_gitignore_that_negates_a_secret_does_not_bring_it_back() {
    let (f, repo, engine) = setup("exclude-secret");
    write(&f.project.join(".gitignore"), "!.env\n!.env.*\n");
    write(&f.project.join(".env"), "TOKEN=secret");
    write(&f.project.join(".env.local"), "TOKEN=secret");
    write(&f.project.join("app.ts"), "kept");

    let snap = persist(&engine, &repo);
    let recorded: Vec<String> = disk_listing(&repo, &snap).into_keys().collect();
    assert_eq!(recorded, [".gitignore", "app.ts"]);
}

/// `target` beside a `Cargo.toml` is Rust's build directory at any depth; a `target` holding
/// someone's sources is not, and leaving it out would lose their work.
#[test]
fn a_generic_built_in_name_applies_only_beside_its_project_marker() {
    let (f, repo, engine) = setup("exclude-anchored");
    std::fs::create_dir_all(f.project.join("crate/target")).unwrap();
    write(&f.project.join("crate/Cargo.toml"), "[package]");
    write(&f.project.join("crate/target/debug.bin"), "build output");
    std::fs::create_dir_all(f.project.join("src/target")).unwrap();
    write(&f.project.join("src/target/aim.ts"), "someone's source");
    std::fs::create_dir_all(f.project.join("web/.next")).unwrap();
    write(&f.project.join("web/package.json"), "{}");
    write(&f.project.join("web/.next/cache.bin"), "build output");
    std::fs::create_dir_all(f.project.join("docs/.next")).unwrap();
    write(&f.project.join("docs/.next/notes.md"), "not a build");

    let snap = persist(&engine, &repo);
    let recorded: Vec<String> = disk_listing(&repo, &snap).into_keys().collect();
    assert!(
        !recorded
            .iter()
            .any(|path| path.starts_with("crate/target/")),
        "{recorded:?}"
    );
    assert!(
        recorded.contains(&"src/target/aim.ts".to_string()),
        "a directory of sources named `target` is kept: {recorded:?}"
    );
    assert!(
        !recorded.iter().any(|path| path.starts_with("web/.next/")),
        "{recorded:?}"
    );
    assert!(
        recorded.contains(&"docs/.next/notes.md".to_string()),
        "{recorded:?}"
    );

    // And the rule says which layer decided, for each.
    let rules = Rules::for_folder(&f.project);
    assert_eq!(
        rules.excluded_by(&f.project.join("crate/target"), "target", true),
        Some(RuleSource::Builtin)
    );
    assert_eq!(
        rules.excluded_by(&f.project.join("src/target"), "target", true),
        None
    );
}

/// Where the filesystem folds letter case, the rules fold it too: `Node_Modules` and
/// `node_modules` are one directory there, and a rule that missed it would leave the snapshot
/// carrying what the rule exists to leave out.
#[test]
fn letter_case_is_folded_where_the_filesystem_folds_it() {
    let (f, repo, engine) = setup("exclude-case");
    std::fs::create_dir_all(f.project.join("Node_Modules")).unwrap();
    write(&f.project.join("Node_Modules/pkg.js"), "installed");
    write(&f.project.join("app.ts"), "kept");

    let snap = persist(&engine, &repo);
    let recorded: Vec<String> = disk_listing(&repo, &snap).into_keys().collect();
    let folded = cfg!(any(windows, target_os = "macos"));
    assert_eq!(
        !recorded
            .iter()
            .any(|path| path.starts_with("Node_Modules/")),
        folded,
        "{recorded:?}"
    );
    assert!(recorded.contains(&"app.ts".to_string()));
}

/// An unreadable or invalid ignore file is reported by its own name, not by the other's.
#[test]
fn an_invalid_gitignore_line_is_reported_against_that_file() {
    let (f, repo, engine) = setup("exclude-invalid");
    write(&f.project.join(".gitignore"), "*.log\n[z-a\n");
    write(&f.project.join("a.log"), "left out");
    write(&f.project.join("app.ts"), "kept");

    let snap = persist(&engine, &repo);
    let reported: Vec<&Problem> = snap
        .problems
        .iter()
        .filter(|problem| matches!(problem, Problem::InvalidIgnorePattern { .. }))
        .collect();
    assert_eq!(reported.len(), 1, "{:?}", snap.problems);
    match reported[0] {
        Problem::InvalidIgnorePattern { path, line, .. } => {
            assert_eq!(path, ".gitignore");
            assert_eq!(*line, 2);
        }
        other => panic!("{other:?}"),
    }
    // And the lines around it still apply.
    let recorded: Vec<String> = disk_listing(&repo, &snap).into_keys().collect();
    assert!(!recorded.contains(&"a.log".to_string()), "{recorded:?}");
}
