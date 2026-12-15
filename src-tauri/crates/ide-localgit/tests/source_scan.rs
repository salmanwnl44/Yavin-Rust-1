//! Local Git's own code never runs a process (no `git`, nothing else), never names `.git`
//! except to leave it out of snapshots, and never reads Git's *own* ignore files or
//! configuration -- `.git/info/exclude`, `core.excludesFile`, the global ignore file: the
//! separation from real Git is structural, not a matter of being careful.
//!
//! A project's `.gitignore` is read, as a file of patterns and nothing else (LH-6.2). Its name
//! may appear in exactly one place, the constant `exclude.rs` declares, so that no other file
//! can begin reaching for Git's files under cover of the same word.

use std::fs;

/// The one place `.git` may be named: the rule that leaves it out of every snapshot.
const GIT_RULE: &str = r#"name.eq_ignore_ascii_case(".git")"#;

/// The one place `.gitignore` may be named: the constant for a project's own ignore file,
/// which is read as patterns (LH-6.2). Everywhere else the word stays forbidden.
const GITIGNORE_NAME: &str = r#"pub const GITIGNORE: &str = ".gitignore";"#;

#[test]
fn the_crate_never_runs_a_process_or_touches_dot_git() {
    let src = concat!(env!("CARGO_MANIFEST_DIR"), "/src");
    let mut checked = 0;
    for entry in fs::read_dir(src).unwrap() {
        let path = entry.unwrap().path();
        let text = fs::read_to_string(&path).unwrap();
        // Code only: comments may explain what the crate does not do, and unit tests may build
        // paths containing `.git` to prove it is left out.
        let text = match text.find("#[cfg(test)]\nmod tests") {
            Some(at) => &text[..at],
            None => &text[..],
        };
        let mut code: String = text
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        if path.ends_with("exclude.rs") {
            assert_eq!(code.matches(GIT_RULE).count(), 1, "the .git rule moved");
            code = code.replace(GIT_RULE, "");
            assert_eq!(
                code.matches(GITIGNORE_NAME).count(),
                1,
                "the .gitignore constant moved"
            );
            code = code.replace(GITIGNORE_NAME, "");
        }
        for forbidden in [
            "Command::new",
            "process::Command",
            r#"".git"#,
            "/.git",
            r"\\.git",
            // Git's own ignore files and configuration are never read: not
            // `.git/info/exclude`, not `core.excludesFile`, not the global ignore file. The
            // `ignore` crate is used as a pattern compiler, never as a reader: `add_line` on
            // text this crate read itself, never `add` or `WalkBuilder`, which would go to
            // Git's files. `.gitignore` is named only by the constant above.
            ".gitignore",
            "excludesfile",
            "excludesFile",
            "info/exclude",
            "WalkBuilder",
            "git_global",
            "git_exclude",
            "add_ignore",
            "builder.add(",
            "GIT_CONFIG",
        ] {
            assert!(
                !code.contains(forbidden),
                "{} contains {forbidden:?}",
                path.display()
            );
        }
        checked += 1;
    }
    assert!(checked >= 14, "only {checked} files were scanned");
}
