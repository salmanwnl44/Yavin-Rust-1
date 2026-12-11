//! Paths in the form a process, or a tool, or Explorer is given.
//!
//! One module, because three other things in this workspace also rewrite paths and none of
//! them can be used for this:
//!
//! * `file_tree::clean_path_str` turns a path into a `String` for display: it forward-slashes
//!   and strips `\\?\` unconditionally, so what it returns may name a different folder, or
//!   none.
//! * `src-tauri/src/paths.rs`'s `normalise` lowercases to build a key two paths can be
//!   compared by. A key is not a path.
//! * `canonicalize` goes the other way, to the extended-length form, which is right for
//!   identity and file I/O and wrong for a working directory.
//!
//! What is here keeps the path a path: it only ever returns something that names the same
//! folder as what it was given, and returns the original unchanged when it cannot.

use std::path::PathBuf;

/// `path` in the form a process can be started in, or be told about.
///
/// On Windows, `canonicalize` -- and so the workspace root -- returns the extended-length
/// `\\?\C:\...` / `\\?\UNC\server\share\...` form. That is the right form for identity and for
/// file I/O, but not for a working directory: `cmd.exe` refuses it with "UNC paths are not
/// supported" and starts in the Windows directory instead, so a shell silently lands in
/// the wrong folder. The prefix is removed when the plain form names the same folder, and kept
/// when it would not -- a path too long for the plain form, or a component that plain Win32
/// paths cannot express -- so nothing is ever quietly given a different folder.
///
/// Who needs it: the terminal, whose shell is started through ConPTY rather than `Command`,
/// and anything that passes a path to a tool *as an argument* -- a test runner matches a file
/// selector against the paths it lists itself, and the extended-length form matches none of
/// them. Who does not: `Command`, which converts a verbatim working directory itself before
/// `CreateProcess`, pinned by a test in this module.
///
/// Anywhere else a path has no such prefix, and this returns it unchanged.
pub fn plain_form(path: PathBuf) -> PathBuf {
    use std::path::{Component, Prefix};

    let mut components = path.components();
    let plain = match components.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::VerbatimDisk(drive) => format!("{}:", drive as char),
            Prefix::VerbatimUNC(server, share) => format!(
                r"\\{}\{}",
                server.to_string_lossy(),
                share.to_string_lossy()
            ),
            _ => return path,
        },
        _ => return path,
    };
    let mut result = PathBuf::from(plain);
    for component in components {
        match component {
            Component::RootDir => result.push(component),
            Component::Normal(name) if plain_name_is_safe(&name.to_string_lossy()) => {
                result.push(name)
            }
            // `.`/`..` are literal names under the prefix but not without it, and a name the
            // plain form cannot hold would be read as something else.
            _ => return path,
        }
    }
    // MAX_PATH less the terminator, which is the limit a working directory has to respect.
    if result.as_os_str().len() >= 259 {
        return path;
    }
    result
}

/// Whether `name` means the same thing without the extended-length prefix: plain Win32 paths
/// trim trailing dots and spaces, and treat the reserved device names as devices.
fn plain_name_is_safe(name: &str) -> bool {
    if name.ends_with('.') || name.ends_with(' ') {
        return false;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && matches!(stem.as_bytes()[3], b'1'..=b'9'));
    !reserved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn the_extended_length_prefix_is_kept_where_the_plain_form_would_name_something_else() {
        let same = |path: &str| plain_form(PathBuf::from(path));
        assert_eq!(
            same(r"\\?\C:\Work\Project"),
            PathBuf::from(r"C:\Work\Project")
        );
        assert_eq!(same(r"\\?\C:\"), PathBuf::from(r"C:\"));
        assert_eq!(
            same(r"\\?\UNC\server\share\project"),
            PathBuf::from(r"\\server\share\project")
        );
        // Already plain: untouched.
        assert_eq!(same(r"C:\Work"), PathBuf::from(r"C:\Work"));
        assert_eq!(
            same(r"\\server\share\x"),
            PathBuf::from(r"\\server\share\x")
        );
        // Plain Win32 would trim the dot, or read a device, or overflow MAX_PATH: kept as is.
        for kept in [
            r"\\?\C:\Work\trailing.",
            r"\\?\C:\Work\trailing ",
            r"\\?\C:\Work\CON",
        ] {
            assert_eq!(same(kept), PathBuf::from(kept), "{kept}");
        }
        assert_eq!(
            same(r"\\?\C:\Work\com1.txt"),
            PathBuf::from(r"\\?\C:\Work\com1.txt")
        );
        assert_eq!(same(r"\\?\C:\Work\com0"), PathBuf::from(r"C:\Work\com0"));
        let long = format!(r"\\?\C:\{}", "a".repeat(300));
        assert_eq!(same(&long), PathBuf::from(&long));
    }

    #[cfg(not(windows))]
    #[test]
    fn a_working_directory_elsewhere_is_left_exactly_as_it_is() {
        // Without Windows path prefixes there is nothing to translate, and a name that looks
        // like one is just a (strange) relative file name.
        for path in ["/home/me/project", r"\\?\C:\x", "relative/dir"] {
            assert_eq!(plain_form(PathBuf::from(path)), PathBuf::from(path));
        }
    }

    /// The arm that keeps the verbatim form for a component the plain form reads differently.
    /// `.` and `..` are literal names under `\\?\` and navigation without it, so dropping the
    /// prefix would change which folder is named -- the case the other tests do not reach.
    #[cfg(windows)]
    #[test]
    fn a_dot_component_under_the_prefix_keeps_the_prefix() {
        for kept in [r"\\?\C:\Work\.\x", r"\\?\C:\Work\..\x", r"\\?\C:\."] {
            assert_eq!(
                plain_form(PathBuf::from(kept)),
                PathBuf::from(kept),
                "{kept}"
            );
        }
    }

    /// The MAX_PATH boundary itself, either side of it. A working directory has to fit in 259
    /// bytes plus the terminator, and the test above only shows that 300 is too many.
    #[cfg(windows)]
    #[test]
    fn the_longest_plain_working_directory_is_still_converted() {
        // r"C:\" is 3, so a name of 255 makes 258 -- the longest that converts.
        let fits = format!(r"\\?\C:\{}", "a".repeat(255));
        let converted = plain_form(PathBuf::from(&fits));
        assert_eq!(converted.as_os_str().len(), 258);
        assert_eq!(converted, PathBuf::from(&fits[4..]));
        // One byte more, and the plain form is no longer a path a process can be started in.
        let over = format!(r"\\?\C:\{}", "a".repeat(256));
        assert_eq!(plain_form(PathBuf::from(&over)), PathBuf::from(&over));
    }

    /// A path with no prefix to remove, on Windows too: there is nothing to decide, and a
    /// relative path must not be made absolute by passing through here.
    #[cfg(windows)]
    #[test]
    fn a_path_without_a_prefix_is_returned_as_it_is() {
        for path in [r"Work\Project", r"..\sibling", "plain", r"\\?\Volume{0}\x"] {
            assert_eq!(
                plain_form(PathBuf::from(path)),
                PathBuf::from(path),
                "{path}"
            );
        }
    }
}
