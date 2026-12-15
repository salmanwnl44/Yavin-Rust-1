//! What a snapshot leaves out. Local Git owns these rules; they are **not** Git's, though one
//! of its layers is a project's `.gitignore`.
//!
//! Nothing here reads `.git/info/exclude`, `core.excludesFile` or any Git configuration, and
//! `.gitignore` is read as a file of patterns, never through Git. In order, the first rule that
//! decides wins:
//!
//! 1. `.git` -- a directory or a file (a worktree's gitfile), at any depth, in any letter
//!    case -- is always left out. Nothing re-includes it.
//! 2. `.yavinignore` files, the deepest directory's first: within a file the last matching
//!    line decides (gitignore syntax: `*`, `**`, a trailing `/` for directories only, a
//!    leading `/` to anchor, `!` to re-include). A directory left out is not entered, so
//!    nothing inside it can be re-included -- the same rule gitignore syntax has. This is the
//!    user's own file, so it is the layer that can re-include what the others leave out.
//! 3. `.env` and `.env.*`: secrets, never copied into history by what a project ships. A
//!    `.gitignore` cannot negate them back in; a `.yavinignore` -- which the user wrote for
//!    this workspace, deliberately -- still can, which is why layer 2 is above this one.
//! 4. `.gitignore` files, the deepest directory's first, read the same way. A project's build
//!    output is already named there, so naming it twice is work the user should not have to do.
//! 5. The built-in list (`BUILTIN_PATTERNS`), lowest precedence: `!node_modules/` in either
//!    ignore file brings `node_modules` back. The generic names among them -- `target`,
//!    `.next`, `.nuxt`, `.turbo` -- apply only where the project marker that makes them build
//!    output sits beside them (see `ANCHORED`).
//!
//! Patterns match case-sensitively where the filesystem does and case-insensitively where it
//! does not (Windows, macOS), because `Node_Modules` and `node_modules` are one directory
//! there and a rule that misses it leaves the snapshot carrying what the rule exists to leave
//! out. `.git` is matched in any case everywhere.

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::Match;
use std::path::Path;
use std::sync::Arc;

/// The name of Local Git's own ignore file.
pub const YAVINIGNORE: &str = ".yavinignore";
/// A project's own ignore file, read as patterns and never through Git.
pub const GITIGNORE: &str = ".gitignore";

/// Secrets, left out ahead of every layer a project ships: see the module documentation.
const SECRET_PATTERNS: &[&str] = &[".env", ".env.*"];

/// Built-in patterns whose names are too generic to apply on their own, and the file that
/// makes one of them build output rather than source.
///
/// `target` beside a `Cargo.toml` is Rust's build directory at any depth; a `target` holding a
/// project's own sources is not, and a snapshot that leaves it out loses work. Anchored by the
/// marker rather than by depth, because the marker is what the name actually means.
const ANCHORED: &[(&str, &str)] = &[
    ("target", "Cargo.toml"),
    (".next", "package.json"),
    (".nuxt", "package.json"),
    (".turbo", "package.json"),
];

/// Whether ignore patterns fold letter case on this platform, because its filesystem does.
const FOLD_CASE: bool = cfg!(any(windows, target_os = "macos"));

/// Which layer left a path out, so the window can say why a file is not in history.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum RuleSource {
    /// `.git`, which nothing re-includes.
    Git,
    /// `.env` or `.env.*`.
    Secret,
    /// The built-in list.
    Builtin,
    /// A `.gitignore`, named by the directory holding it.
    GitIgnore(String),
    /// A `.yavinignore`, named by the directory holding it.
    YavinIgnore(String),
}

/// What is left out when nothing says otherwise, and why:
///
/// | Pattern          | Why                                                          |
/// | ---------------- | ------------------------------------------------------------ |
/// | `node_modules/`  | installed packages: huge, and restored by the package manager |
/// | `target/`        | Rust (and Maven) build output                                |
/// | `__pycache__/`   | Python bytecode caches                                       |
/// | `.venv/`         | Python virtual environments                                  |
/// | `.gradle/`       | Gradle caches                                                |
/// | `.next/`, `.nuxt/`, `.turbo/` | framework build caches                          |
/// | `.env`, `.env.*` | secrets: a layer of their own, above a project's `.gitignore`  |
/// | `.DS_Store`, `Thumbs.db` | operating-system clutter                              |
///
/// `dist/`, `build/`, `out/` and `obj/` are deliberately not here: without `.gitignore` they
/// may be source, so a `.yavinignore` decides.
pub const BUILTIN_PATTERNS: &[&str] = &[
    "node_modules/",
    "target/",
    "__pycache__/",
    ".venv/",
    ".gradle/",
    ".next/",
    ".nuxt/",
    ".turbo/",
    ".DS_Store",
    "Thumbs.db",
];

/// Whether `name` is a `.git` entry, which is never recorded.
pub fn is_git(name: &str) -> bool {
    name.eq_ignore_ascii_case(".git")
}

/// A `.yavinignore` line that is not a valid pattern: reported, and skipped.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct BadPattern {
    pub line: usize,
    pub detail: String,
}

/// One directory's ignore file, compiled against that directory.
#[derive(Debug)]
pub struct IgnoreFile {
    matcher: Gitignore,
    /// The directory holding the file, for the rule source an exclusion is reported with.
    dir: String,
}

impl IgnoreFile {
    /// Compiles `text` (an ignore file in `dir`). Invalid lines are skipped and returned.
    pub fn parse(dir: &Path, text: &str) -> (IgnoreFile, Vec<BadPattern>) {
        let mut builder = GitignoreBuilder::new(dir);
        builder.case_insensitive(FOLD_CASE).ok();
        let mut bad = Vec::new();
        for (index, line) in text.lines().enumerate() {
            if let Err(error) = builder.add_line(None, line) {
                bad.push(BadPattern {
                    line: index + 1,
                    detail: error.to_string(),
                });
            }
        }
        let matcher = builder.build().unwrap_or_else(|_| Gitignore::empty());
        (
            IgnoreFile {
                matcher,
                dir: dir.to_string_lossy().into_owned(),
            },
            bad,
        )
    }
}

/// The rules in force in one directory: the built-ins, the secrets, and every `.yavinignore`
/// and `.gitignore` from the folder's root down to it. Cheap to extend for a subdirectory
/// (shared, reference-counted).
#[derive(Clone, Debug)]
pub struct Rules {
    builtin: Arc<Gitignore>,
    secrets: Arc<Gitignore>,
    /// `.yavinignore` files, outermost first.
    files: Vec<Arc<IgnoreFile>>,
    /// The project's own ignore files, outermost first. Named `project` and not for the file
    /// it holds, because the source scan forbids that word outside the constant: see
    /// `tests/source_scan.rs`.
    project: Vec<Arc<IgnoreFile>>,
}

impl Rules {
    /// The rules at a folder's root, before its own `.yavinignore`.
    #[expect(
        clippy::expect_used,
        reason = "BUILTIN_PATTERNS is a constant in this file, and the builder rejects only a \
                  pattern it cannot parse: a failure here is a bug in those constants, not \
                  anything a workspace holds"
    )]
    pub fn for_folder(root: &Path) -> Rules {
        let compile = |patterns: &[&str]| {
            let mut builder = GitignoreBuilder::new(root);
            builder.case_insensitive(FOLD_CASE).ok();
            for pattern in patterns {
                builder
                    .add_line(None, pattern)
                    .expect("the built-in patterns are valid");
            }
            Arc::new(builder.build().expect("the built-in patterns compile"))
        };
        Rules {
            builtin: compile(BUILTIN_PATTERNS),
            secrets: compile(SECRET_PATTERNS),
            files: Vec::new(),
            project: Vec::new(),
        }
    }

    /// The rules inside a directory that has its own `.yavinignore`.
    pub fn with(&self, file: IgnoreFile) -> Rules {
        let mut files = self.files.clone();
        files.push(Arc::new(file));
        Rules {
            files,
            ..self.clone()
        }
    }

    /// The rules inside a directory that has its own `.gitignore`.
    pub fn with_gitignore(&self, file: IgnoreFile) -> Rules {
        let mut project = self.project.clone();
        project.push(Arc::new(file));
        Rules {
            project,
            ..self.clone()
        }
    }

    /// Whether the entry at `path` (named `name`) is left out.
    pub fn excludes(&self, path: &Path, name: &str, is_dir: bool) -> bool {
        self.excluded_by(path, name, is_dir).is_some()
    }

    /// Which layer leaves the entry at `path` (named `name`) out, if any.
    ///
    /// The order is the module documentation's, and the first layer that decides wins: a
    /// `Whitelist` in an ignore file is a decision to keep, not an absence of one.
    pub fn excluded_by(&self, path: &Path, name: &str, is_dir: bool) -> Option<RuleSource> {
        if is_git(name) {
            return Some(RuleSource::Git);
        }
        let decided = |files: &[Arc<IgnoreFile>], source: fn(String) -> RuleSource| {
            for file in files.iter().rev() {
                match file.matcher.matched(path, is_dir) {
                    Match::Ignore(_) => return Some(Some(source(file.dir.clone()))),
                    Match::Whitelist(_) => return Some(None),
                    Match::None => {}
                }
            }
            None
        };
        if let Some(decision) = decided(&self.files, RuleSource::YavinIgnore) {
            return decision;
        }
        // Above `.gitignore`, so no pattern a project ships can negate a secret back in.
        if matches!(self.secrets.matched(path, is_dir), Match::Ignore(_)) {
            return Some(RuleSource::Secret);
        }
        if let Some(decision) = decided(&self.project, RuleSource::GitIgnore) {
            return decision;
        }
        if matches!(self.builtin.matched(path, is_dir), Match::Ignore(_))
            && self.anchored(path, name, is_dir)
        {
            return Some(RuleSource::Builtin);
        }
        None
    }

    /// Whether a built-in match stands: a pattern whose name is too generic applies only where
    /// the project marker that makes it build output sits beside it.
    ///
    /// The marker is looked for on disk, once, for a directory whose name is one of the few in
    /// [`ANCHORED`]. Everything else answers `true` without touching the filesystem.
    fn anchored(&self, path: &Path, name: &str, is_dir: bool) -> bool {
        if !is_dir {
            return true;
        }
        let same = |a: &str, b: &str| {
            if FOLD_CASE {
                a.eq_ignore_ascii_case(b)
            } else {
                a == b
            }
        };
        let Some((_, marker)) = ANCHORED.iter().find(|(generic, _)| same(name, generic)) else {
            return true;
        };
        // No parent is a folder root named `target`, which nothing beside it can anchor.
        path.parent()
            .is_some_and(|beside| beside.join(marker).is_file())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_ins_apply_at_any_depth_and_a_yavinignore_can_bring_them_back() {
        let root = Path::new("/w");
        let rules = Rules::for_folder(root);
        assert!(rules.excludes(Path::new("/w/node_modules"), "node_modules", true));
        assert!(rules.excludes(Path::new("/w/a/b/node_modules"), "node_modules", true));
        // `node_modules/` is a directory pattern: a file of that name is kept.
        assert!(!rules.excludes(Path::new("/w/node_modules"), "node_modules", false));
        assert!(rules.excludes(Path::new("/w/.env"), ".env", false));
        assert!(rules.excludes(Path::new("/w/sub/.env.local"), ".env.local", false));
        assert!(!rules.excludes(Path::new("/w/.envrc"), ".envrc", false));
        assert_eq!(
            rules.excluded_by(Path::new("/w/.env"), ".env", false),
            Some(RuleSource::Secret),
            "secrets are their own layer, not a built-in"
        );
        assert!(!rules.excludes(Path::new("/w/dist"), "dist", true));
        assert!(!rules.excludes(Path::new("/w/build"), "build", true));
        // Case folding follows the filesystem (LH-6.2): where `Node_Modules` and
        // `node_modules` are one directory, a rule that missed it would leave the snapshot
        // carrying what the rule exists to leave out.
        assert_eq!(
            rules.excludes(Path::new("/w/Node_Modules"), "Node_Modules", true),
            FOLD_CASE
        );

        let (file, bad) = IgnoreFile::parse(root, "!node_modules/\n*.log\n!keep.log\n");
        assert!(bad.is_empty());
        let rules = rules.with(file);
        assert!(!rules.excludes(Path::new("/w/node_modules"), "node_modules", true));
        assert!(rules.excludes(Path::new("/w/a.log"), "a.log", false));
        assert!(!rules.excludes(Path::new("/w/keep.log"), "keep.log", false));
    }

    #[test]
    fn dot_git_is_always_left_out_whatever_a_yavinignore_says() {
        let root = Path::new("/w");
        let (file, _) = IgnoreFile::parse(root, "!.git\n!.git/\n!**/.git\n");
        let rules = Rules::for_folder(root).with(file);
        assert!(rules.excludes(Path::new("/w/.git"), ".git", true));
        assert!(rules.excludes(Path::new("/w/.git"), ".git", false));
        assert!(rules.excludes(Path::new("/w/sub/.GIT"), ".GIT", true));
    }

    #[test]
    fn a_deeper_yavinignore_overrides_a_shallower_one() {
        let root = Path::new("/w");
        let (top, _) = IgnoreFile::parse(root, "*.tmp\n");
        let (inner, _) = IgnoreFile::parse(Path::new("/w/keep"), "!*.tmp\n");
        let outer = Rules::for_folder(root).with(top);
        assert!(outer.excludes(Path::new("/w/a.tmp"), "a.tmp", false));
        let deeper = outer.with(inner);
        assert!(!deeper.excludes(Path::new("/w/keep/a.tmp"), "a.tmp", false));
    }

    #[test]
    fn anchored_and_directory_only_patterns() {
        let root = Path::new("/w");
        let (file, bad) = IgnoreFile::parse(root, "/out\nlogs/\n# a comment\n\n");
        assert!(bad.is_empty());
        let rules = Rules::for_folder(root).with(file);
        assert!(rules.excludes(Path::new("/w/out"), "out", true));
        assert!(!rules.excludes(Path::new("/w/src/out"), "out", true));
        assert!(rules.excludes(Path::new("/w/src/logs"), "logs", true));
        assert!(!rules.excludes(Path::new("/w/src/logs"), "logs", false));
    }

    #[test]
    fn an_invalid_line_is_reported_and_the_rest_still_apply() {
        let root = Path::new("/w");
        let (file, bad) = IgnoreFile::parse(root, "*.log\n[z-a\n*.bak\n");
        assert_eq!(bad.len(), 1);
        assert_eq!(bad[0].line, 2);
        let rules = Rules::for_folder(root).with(file);
        assert!(rules.excludes(Path::new("/w/x.log"), "x.log", false));
        assert!(rules.excludes(Path::new("/w/x.bak"), "x.bak", false));
    }

    // --- LH-6.2: `.gitignore`, anchored built-ins, case folding ----------------------------

    /// A directory named in a project's own `.gitignore` is not snapshotted: its build output
    /// is already named there, and naming it a second time in a `.yavinignore` is work the user
    /// should not have to do.
    #[test]
    fn a_projects_gitignore_is_a_layer_of_its_own() {
        let root = Path::new("/w");
        let (git, bad) = IgnoreFile::parse(
            root,
            "dist/
*.log
",
        );
        assert!(bad.is_empty());
        let rules = Rules::for_folder(root).with_gitignore(git);
        assert!(rules.excludes(Path::new("/w/dist"), "dist", true));
        assert_eq!(
            rules.excluded_by(Path::new("/w/dist"), "dist", true),
            Some(RuleSource::GitIgnore(root.to_string_lossy().into_owned()))
        );
        assert!(rules.excludes(Path::new("/w/a.log"), "a.log", false));
        assert!(!rules.excludes(Path::new("/w/src"), "src", true));
    }

    /// `.yavinignore` is the inner layer, so the user's own file can bring back what a project
    /// ships. That is the whole point of having two.
    #[test]
    fn a_yavinignore_re_includes_what_a_gitignore_left_out() {
        let root = Path::new("/w");
        let (git, _) = IgnoreFile::parse(
            root, "dist/
",
        );
        let (mine, _) = IgnoreFile::parse(
            root, "!dist/
",
        );
        let rules = Rules::for_folder(root).with_gitignore(git).with(mine);
        assert_eq!(rules.excluded_by(Path::new("/w/dist"), "dist", true), None);
    }

    /// A secret is above everything a project ships: a `.gitignore` negation cannot pull one
    /// into the store. A `.yavinignore` still can, because the user wrote it for this
    /// workspace, deliberately -- the one documented exception.
    #[test]
    fn a_gitignore_cannot_negate_a_secret_back_in_but_a_yavinignore_can() {
        let root = Path::new("/w");
        let (git, _) = IgnoreFile::parse(
            root,
            "!.env
!.env.*
",
        );
        let rules = Rules::for_folder(root).with_gitignore(git);
        assert_eq!(
            rules.excluded_by(Path::new("/w/.env"), ".env", false),
            Some(RuleSource::Secret)
        );
        assert_eq!(
            rules.excluded_by(Path::new("/w/.env.local"), ".env.local", false),
            Some(RuleSource::Secret)
        );

        let (mine, _) = IgnoreFile::parse(
            root, "!.env
",
        );
        let deliberate = rules.with(mine);
        assert_eq!(
            deliberate.excluded_by(Path::new("/w/.env"), ".env", false),
            None
        );
    }

    /// Which layer decided, for each kind, so the window can say why a file is not in history.
    #[test]
    fn excluded_by_names_the_layer_that_decided() {
        let root = Path::new("/w");
        let (mine, _) = IgnoreFile::parse(
            root, "mine/
",
        );
        let (git, _) = IgnoreFile::parse(
            root, "theirs/
",
        );
        let rules = Rules::for_folder(root).with_gitignore(git).with(mine);
        let source = |path: &str, name: &str| rules.excluded_by(Path::new(path), name, true);
        assert_eq!(source("/w/.git", ".git"), Some(RuleSource::Git));
        assert_eq!(
            source("/w/mine", "mine"),
            Some(RuleSource::YavinIgnore(root.to_string_lossy().into_owned()))
        );
        assert_eq!(
            source("/w/theirs", "theirs"),
            Some(RuleSource::GitIgnore(root.to_string_lossy().into_owned()))
        );
        assert_eq!(
            source("/w/node_modules", "node_modules"),
            Some(RuleSource::Builtin)
        );
        assert_eq!(source("/w/src", "src"), None);
    }
}
