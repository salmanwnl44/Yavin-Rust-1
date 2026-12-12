use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

pub const MAX_EDITOR_FILE_SIZE: u64 = 10 * 1024 * 1024; // 10 MB limit

/// The largest image a Markdown preview shows.
pub const MAX_IMAGE_SIZE: u64 = 20 * 1024 * 1024;

/// The image types a Markdown preview shows, by extension (compared case-insensitively).
pub const IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "ico", "avif",
];
pub const BINARY_CHECK_BYTES: usize = 8192; // Inspect first 8 KB

/// Normalizes path to forward slashes `/` and strips Windows extended-length prefixes (`\\?\`, `//?/`, `\??\`).
pub fn clean_path_str<P: AsRef<Path>>(path: P) -> String {
    let s = path.as_ref().to_string_lossy().replace('\\', "/");
    if let Some(unc) = s.strip_prefix("//?/UNC/") {
        return format!("//{unc}");
    }
    let trimmed = if let Some(stripped) = s.strip_prefix("//?/") {
        stripped
    } else if let Some(stripped) = s.strip_prefix("/??/") {
        stripped
    } else if let Some(stripped) = s.strip_prefix("\\\\?\\") {
        stripped
    } else {
        &s
    };
    trimmed.to_string()
}

/// Recursive representation of a file or directory in the workspace.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileNode {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: Option<u64>,
    pub readonly: bool,
    pub children: Option<Vec<FileNode>>,
}

/// Centralized manager for workspace security, path boundaries, and operations.
#[derive(Debug, Clone)]
pub struct WorkspaceManager {
    root: PathBuf,
}

impl WorkspaceManager {
    /// Creates a new WorkspaceManager with canonicalized root directory.
    pub fn new<P: AsRef<Path>>(root: P) -> Result<Self, String> {
        let path = root.as_ref();
        let canonical_root = path
            .canonicalize()
            .map_err(|e| format!("Invalid workspace root '{}': {}", path.display(), e))?;

        if !canonical_root.is_dir() {
            return Err(format!(
                "Workspace root is not a directory: {}",
                canonical_root.display()
            ));
        }

        Ok(Self {
            root: canonical_root,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Validates that a target path lies strictly within the workspace root.
    /// Traversal sequences like `..` and external symlinks are strictly rejected.
    pub fn validate_path<P: AsRef<Path>>(&self, target: P) -> Result<PathBuf, String> {
        let p = target.as_ref();
        let absolute = if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.root.join(p)
        };

        // Lexical normalization resolving . and ..
        let mut normalized = PathBuf::new();
        for component in absolute.components() {
            match component {
                std::path::Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
                std::path::Component::RootDir => {
                    normalized.push(std::path::MAIN_SEPARATOR.to_string())
                }
                std::path::Component::CurDir => {}
                std::path::Component::ParentDir => {
                    if !normalized.pop() {
                        return Err(format!(
                            "Security rejection: Path '{}' escapes root via parent traversal",
                            p.display()
                        ));
                    }
                }
                std::path::Component::Normal(c) => normalized.push(c),
            }
        }

        // Canonicalize existing ancestors to prevent symlink escapes
        let final_path = if fs::symlink_metadata(&normalized).is_ok() {
            normalized.canonicalize().map_err(|e| e.to_string())?
        } else {
            let mut current = normalized.as_path();
            let mut suffix = Vec::new();
            while !fs::symlink_metadata(current).is_ok() {
                if let Some(name) = current.file_name() {
                    suffix.push(name);
                }
                if let Some(parent) = current.parent() {
                    current = parent;
                } else {
                    break;
                }
            }
            if fs::symlink_metadata(current).is_ok() {
                let mut canonical_ancestor = current.canonicalize().map_err(|e| e.to_string())?;
                for part in suffix.into_iter().rev() {
                    canonical_ancestor.push(part);
                }
                canonical_ancestor
            } else {
                normalized
            }
        };

        // Security check: Target must start with workspace root
        if !final_path.starts_with(&self.root) {
            return Err(format!(
                "Security rejection: Path '{}' is outside the workspace root '{}'",
                p.display(),
                self.root.display()
            ));
        }

        Ok(final_path)
    }

    /// Validates a path whose final component is operated on itself (delete, rename):
    /// the parent is resolved, but a final symbolic link is not followed to its target.
    pub fn validate_entry<P: AsRef<Path>>(&self, target: P) -> Result<PathBuf, String> {
        let p = target.as_ref();
        let name = p
            .file_name()
            .ok_or_else(|| format!("Invalid path: {}", p.display()))?;
        let parent = p.parent().unwrap_or(Path::new(""));
        let entry = self.validate_path(parent)?.join(name);
        if entry == self.root {
            return Err("Security rejection: Cannot modify the workspace root directory".into());
        }
        Ok(entry)
    }

    /// Lists a workspace directory. Directories deeper than `max_depth` have `children: None`,
    /// meaning they have not been loaded yet.
    pub fn list_directory<P: AsRef<Path>>(
        &self,
        path: P,
        max_depth: usize,
    ) -> Result<FileNode, String> {
        let validated = self.validate_path(path)?;
        list_directory_inner(&validated, 0, max_depth, &self.root)
    }

    /// Reads a file from disk with size and binary classification guards.
    pub fn read_file<P: AsRef<Path>>(&self, path: P) -> Result<String, String> {
        let validated = self.validate_path(path)?;
        read_file_content_guarded(&validated)
    }

    /// The bytes of an image in the workspace, for a Markdown preview. Only image files, by
    /// extension, and none over `MAX_IMAGE_SIZE`: this is not a general way to read any file.
    pub fn read_image<P: AsRef<Path>>(&self, path: P) -> Result<Vec<u8>, String> {
        let validated = self.validate_path(path)?;
        let extension = validated
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if !IMAGE_EXTENSIONS.contains(&extension.as_str()) {
            return Err(format!("Not an image: {}", validated.display()));
        }
        let metadata = fs::metadata(&validated).map_err(|e| e.to_string())?;
        if !metadata.is_file() {
            return Err(format!("Not a file: {}", validated.display()));
        }
        if metadata.len() > MAX_IMAGE_SIZE {
            return Err(format!(
                "The image is too large to show ({} MB; the limit is {} MB).",
                metadata.len() / (1024 * 1024),
                MAX_IMAGE_SIZE / (1024 * 1024)
            ));
        }
        fs::read(&validated).map_err(|e| e.to_string())
    }

    /// Whether a file is marked read-only on disk: the read-only attribute on Windows, no write
    /// permission on Unix. What an editor shows it as; the write itself is still what decides.
    pub fn is_read_only<P: AsRef<Path>>(&self, path: P) -> Result<bool, String> {
        let validated = self.validate_path(path)?;
        let metadata = fs::metadata(&validated).map_err(|e| e.to_string())?;
        Ok(metadata.permissions().readonly())
    }

    /// Safely and atomically writes content to a file.
    pub fn write_file<P: AsRef<Path>>(&self, path: P, content: &str) -> Result<(), String> {
        self.write_file_with(path, content, temp_nonce())
    }

    /// `write_file` through the temporary file `temp_path_for(<validated path>, nonce)`, so a
    /// caller that needs to know that file in advance can.
    pub fn write_file_with<P: AsRef<Path>>(
        &self,
        path: P,
        content: &str,
        nonce: u128,
    ) -> Result<(), String> {
        if content.len() as u64 > MAX_EDITOR_FILE_SIZE {
            return Err("Content exceeds the editor's 10 MB file size limit".into());
        }
        let validated = self.validate_path(path)?;
        atomic_write_file_via(&validated, &temp_path_for(&validated, nonce), content)
    }

    /// `write_file_with` of a file the caller is holding open, so that nothing can write to it
    /// between the check that it is what the editor opened and this write (WS-2).
    pub fn write_file_held<P: AsRef<Path>>(
        &self,
        path: P,
        content: &str,
        nonce: u128,
        held: &mut File,
    ) -> Result<(), String> {
        if content.len() as u64 > MAX_EDITOR_FILE_SIZE {
            return Err("Content exceeds the editor's 10 MB file size limit".into());
        }
        let validated = self.validate_path(path)?;
        atomic_write_file_held(&validated, &temp_path_for(&validated, nonce), content, held)
    }

    /// Creates a new empty file inside the workspace.
    pub fn create_file<P: AsRef<Path>>(&self, path: P) -> Result<(), String> {
        let validated = self.validate_path(path)?;
        if validated.exists() {
            return Err(format!("File already exists: {}", validated.display()));
        }
        validate_new_components(&validated)?;
        if let Some(parent) = validated.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&validated)
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Creates a new file holding `content`, refusing -- without touching it -- if anything
    /// is already at `path`. Flushed to disk before returning; a file that could not be
    /// written completely is removed again (it was this call's own, created a moment before).
    pub fn create_file_with<P: AsRef<Path>>(&self, path: P, content: &str) -> Result<(), String> {
        if content.len() as u64 > MAX_EDITOR_FILE_SIZE {
            return Err("Content exceeds the editor's 10 MB file size limit".into());
        }
        let validated = self.validate_path(path)?;
        validate_new_components(&validated)?;
        if let Some(parent) = validated.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&validated)
            .map_err(|error| {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    format!("File already exists: {}", validated.display())
                } else {
                    error.to_string()
                }
            })?;
        let written = file
            .write_all(content.as_bytes())
            .and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = written {
            let _ = fs::remove_file(&validated);
            return Err(format!("Failed to write the new file: {error}"));
        }
        Ok(())
    }

    /// Creates a new directory inside the workspace.
    pub fn create_directory<P: AsRef<Path>>(&self, path: P) -> Result<(), String> {
        let validated = self.validate_path(path)?;
        if validated.exists() {
            return Err(format!("Directory already exists: {}", validated.display()));
        }
        validate_new_components(&validated)?;
        fs::create_dir_all(&validated).map_err(|e| e.to_string())
    }

    /// Renames a file or directory within the workspace without overwriting existing files.
    /// A symbolic link is renamed itself; a case-only rename is allowed.
    pub fn rename_path<P: AsRef<Path>>(&self, old_path: P, new_path: P) -> Result<(), String> {
        let old_val = self.validate_entry(&old_path)?;
        let new_val = self.validate_entry(&new_path)?;

        if fs::symlink_metadata(&old_val).is_err() {
            return Err(format!("Source does not exist: {}", old_val.display()));
        }
        if fs::symlink_metadata(&new_val).is_ok() && !is_case_only_rename(&old_val, &new_val) {
            return Err(format!("Destination already exists: {}", new_val.display()));
        }
        // The new name only: a file that already has a name Windows cannot handle is renamed
        // away from it this way.
        validate_final_name(&new_val)?;

        fs::rename(&old_val, &new_val).map_err(|e| e.to_string())
    }

    /// Deletes a file or directory inside the workspace. Protects the root directory.
    /// A symbolic link or junction is removed itself, never its target.
    ///
    /// `permanent` says which of two different acts this is (ED-4.1). Without it the entry
    /// goes to the Recycle Bin, where the user can put it back; with it the entry is gone for
    /// good. Where there is no recycle bin -- a network share, some removable volumes -- the
    /// recycling delete is refused and says why, rather than quietly deleting the entry for
    /// good: being able to get the file back is the whole point of going through the bin.
    pub fn delete_path<P: AsRef<Path>>(
        &self,
        path: P,
        recursive: bool,
        permanent: bool,
    ) -> Result<(), String> {
        self.delete_entry(path, recursive, permanent, recycle)
    }

    /// `delete_path`, with the move to the Recycle Bin supplied. A test stands in for a
    /// filesystem that has no bin by supplying one that refuses (the reason is the `Err`).
    fn delete_entry<P: AsRef<Path>>(
        &self,
        path: P,
        recursive: bool,
        permanent: bool,
        recycle: impl FnOnce(&Path) -> Result<(), String>,
    ) -> Result<(), String> {
        let validated = self.validate_entry(path)?;
        let metadata = fs::symlink_metadata(&validated)
            .map_err(|_| format!("Path does not exist: {}", validated.display()))?;

        if !permanent {
            // What `recursive: false` means must not depend on which act this is: the shell
            // recycles a whole tree, so an unasked-for recursive delete is refused here.
            if metadata.is_dir() && !recursive && !is_empty_dir(&validated)? {
                return Err(format!("Directory is not empty: {}", validated.display()));
            }
            return recycle(&validated).map_err(|reason| {
                format!(
                    "{} was not moved to the Recycle Bin: {reason}. Nothing was deleted; \
                     delete it permanently if you mean to lose it for good.",
                    validated.display()
                )
            });
        }

        if metadata.file_type().is_symlink() {
            // Directory links and Windows junctions need remove_dir.
            fs::remove_file(&validated)
                .or_else(|_| fs::remove_dir(&validated))
                .map_err(|e| e.to_string())
        } else if metadata.is_dir() {
            if recursive {
                fs::remove_dir_all(&validated).map_err(|e| e.to_string())
            } else {
                fs::remove_dir(&validated).map_err(|e| e.to_string())
            }
        } else {
            fs::remove_file(&validated).map_err(|e| e.to_string())
        }
    }
}

/// Whether a directory holds nothing.
fn is_empty_dir(path: &Path) -> Result<bool, String> {
    Ok(fs::read_dir(path)
        .map_err(|e| e.to_string())?
        .next()
        .is_none())
}

/// Moves an entry to the Recycle Bin, or says why it could not (ED-4.1).
///
/// The `trash` crate asks the Windows shell to delete the entry with `FOF_ALLOWUNDO` and
/// `FOF_WANTNUKEWARNING`, which is what makes this a move rather than a delete: where the
/// entry cannot be recycled -- no bin on the drive, too large for the bin, a path too deep
/// for it -- the shell refuses the item instead of destroying it, and that refusal arrives
/// here as an error. Only the final component is resolved against the filesystem, so a
/// symbolic link or a junction is recycled itself and its target is left alone, the same
/// discipline `validate_entry` keeps.
fn recycle(entry: &Path) -> Result<(), String> {
    trash::delete(entry).map_err(|error| match error {
        // The description is the one sentence worth showing; the rest of the variant is
        // repetition of what the caller already says.
        trash::Error::Os { description, .. } | trash::Error::Unknown { description } => description,
        other => format!("{other:?}"),
    })
}

/// Reads file content with size limit (10MB) and binary detection guards.
pub fn read_file_content_guarded(path: &Path) -> Result<String, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    read_text_from(&file)
}

/// `read_file_content_guarded` of a file the caller already holds open (WS-2).
///
/// A guarded save checks that the file is still what the editor opened, and then replaces it.
/// Reading that text through the handle it is about to replace -- rather than opening the path
/// a second time -- is what makes the check and the write about one and the same file.
pub fn read_text_from(held: &File) -> Result<String, String> {
    let metadata = held.metadata().map_err(|e| e.to_string())?;

    if metadata.len() > MAX_EDITOR_FILE_SIZE {
        return Err(format!(
            "File is too large to open in text editor ({} MB exceeds 10 MB limit)",
            metadata.len() / (1024 * 1024)
        ));
    }

    // From the start: the handle may have been read from already.
    let mut file = held;
    {
        use std::io::Seek;
        (&mut file)
            .seek(std::io::SeekFrom::Start(0))
            .map_err(|e| e.to_string())?;
    }
    let mut buffer = Vec::new();
    file.take(MAX_EDITOR_FILE_SIZE + 1)
        .read_to_end(&mut buffer)
        .map_err(|e| e.to_string())?;

    if buffer.len() as u64 > MAX_EDITOR_FILE_SIZE {
        return Err("File grew beyond the editor size limit".into());
    }
    let sample_len = buffer.len().min(BINARY_CHECK_BYTES);
    if buffer[..sample_len].contains(&0) {
        return Err("Binary file cannot be opened as text in editor".to_string());
    }

    String::from_utf8(buffer).map_err(|_| {
        "File contains invalid UTF-8 encoding (binary or unsupported charset)".to_string()
    })
}

/// A fresh value for `temp_path_for`, never the same twice in one process: the clock alone is
/// not enough -- Windows advances it in 100 ns steps, so two saves of one file in the same step
/// would pick the same temporary name, and the second would fail to create it. A per-process
/// sequence number in the low bits keeps every nonce distinct; the time keeps them distinct
/// across processes and restarts.
pub fn temp_nonce() -> u128 {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    (nanos << 32) | u128::from(sequence as u32)
}

/// The temporary file an atomic write of `path` goes through: a hidden sibling, so the final
/// rename stays on one volume. Derived from `nonce` so a caller can know it before writing.
pub fn temp_path_for(path: &Path, nonce: u128) -> PathBuf {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    path.with_file_name(format!(".{name}.tmp.{nonce}"))
}

/// The folders above `path` that do not exist yet -- what creating `path` with its parents
/// would make -- outermost first. No I/O beyond checking each for existence.
pub fn missing_ancestors(path: &Path) -> Vec<PathBuf> {
    let mut missing: Vec<PathBuf> = path
        .ancestors()
        .skip(1)
        .take_while(|ancestor| !ancestor.as_os_str().is_empty() && !ancestor.exists())
        .map(Path::to_path_buf)
        .collect();
    missing.reverse();
    missing
}

/// Safely writes file to disk via atomic temp file swap.
pub fn atomic_write_file(path: &Path, content: &str) -> Result<(), String> {
    atomic_write_file_via(path, &temp_path_for(path, temp_nonce()), content)
}

/// `atomic_write_file` through a given temporary file (see `temp_path_for`).
pub fn atomic_write_file_via(path: &Path, temp_path: &Path, content: &str) -> Result<(), String> {
    make_room(path)?;
    // A file with other names is written where it is: a rename, or a replace, would leave
    // those names pointing at the file as it was (WS-2).
    if let Some(mut file) = open_if_hard_linked(path) {
        return write_in_place(&mut file, content.as_bytes());
    }
    write_through_temporary(path, temp_path, content)
}

/// `atomic_write_file_via` of a file the caller is holding open (WS-2).
///
/// The hold is what makes a guarded save safe: nothing else can write to the file between the
/// check that it is still what the editor opened and the moment the new bytes are in place.
/// The write therefore cannot open the file for writing itself -- that would need the sharing
/// the hold exists to refuse -- so when the file has other names, and the write must stay in
/// the file to keep them, it goes through the caller's handle.
pub fn atomic_write_file_held(
    path: &Path,
    temp_path: &Path,
    content: &str,
    held: &mut File,
) -> Result<(), String> {
    make_room(path)?;
    if keeps_other_names(path, held) {
        return write_in_place(held, content.as_bytes());
    }
    write_through_temporary(path, temp_path, content)
}

/// The folder the file goes in, made if it is not there yet.
fn make_room(path: &Path) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Missing parent directory".to_string())?;
    if !parent.exists() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Whether the file behind `held` has other names, and `path` names that file rather than a
/// link to it: the question `open_if_hard_linked` answers, asked of a handle the caller
/// already holds.
///
/// A path that is a symbolic link is never written through -- that would write wherever it
/// leads, and not to the path the command validated -- so it is left to the replace, which
/// replaces the link exactly as the rename always did. When the answer cannot be told, it is
/// `false`: that chooses the replace, which is the gentler way to save.
fn keeps_other_names(path: &Path, held: &File) -> bool {
    if fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_symlink())
        .unwrap_or(true)
    {
        return false;
    }
    #[cfg(windows)]
    {
        windows_link_count(held).is_some_and(|count| count > 1)
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt;
        held.metadata().map(|m| m.nlink() > 1).unwrap_or(false)
    }
}

/// Writes `content` into a temporary file beside `path` and puts that in its place.
fn write_through_temporary(path: &Path, temp_path: &Path, content: &str) -> Result<(), String> {
    let temp_path = temp_path.to_path_buf();
    let mut temp_file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp_path)
        .map_err(|e| e.to_string())?;
    let written = temp_file
        .write_all(content.as_bytes())
        .and_then(|()| temp_file.flush())
        .and_then(|()| temp_file.sync_all());
    // What the filesystem records about the file being replaced, carried on to the file that
    // replaces it (WS-2.1). Through the handle, while it is still open, so nothing can take the
    // temporary file's place between its mode being set and the rename that puts it in place.
    #[cfg(unix)]
    let carried = if written.is_ok() {
        carry_over_metadata(&temp_file, path)
    } else {
        Ok(())
    };
    // Closed before anything else: Windows refuses to remove a file that is still open, so a
    // failed write used to leave its temporary file behind.
    drop(temp_file);
    if let Err(error) = written {
        let _ = fs::remove_file(&temp_path);
        return Err(format!("Failed to write the saved file: {error}"));
    }
    #[cfg(unix)]
    if let Err(error) = carried {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }

    put_in_place(&temp_path, path).inspect_err(|_| {
        let _ = fs::remove_file(&temp_path);
    })?;

    Ok(())
}

/// Carries the mode and, where it can, the owner of the file at `destination` on to `temp`,
/// which is about to be renamed over it (WS-2.1).
///
/// The temporary file is created fresh, so without this a save hands the file the saving user's
/// umask: an executable script comes back un-runnable, and a file somebody deliberately kept at
/// `0600` comes back readable by everyone. On Windows nothing is needed here -- `ReplaceFileW`
/// keeps the ACLs, the attributes, the creation time and the alternate data streams of the file
/// it replaces, which is why that arm replaces rather than renames.
///
/// Mode is carried; owner is attempted. An ordinary editor is not privileged enough to give a
/// file away, and refusing to save over `EPERM` would be worse than saving a file whose owner is
/// the person who saved it -- which is what every editor without privileges does.
#[cfg(unix)]
fn carry_over_metadata(temp: &File, destination: &Path) -> Result<(), String> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    // Nothing there to carry anything from: a new file gets the umask, which is right for it.
    let Ok(metadata) = fs::symlink_metadata(destination) else {
        return Ok(());
    };
    // A symbolic link's own mode is `0777` on every filesystem that has one and says nothing
    // about the file that will stand where the link stood. Carrying it would be the one way
    // this function could make a file *more* open than the umask left it.
    if metadata.file_type().is_symlink() {
        return Ok(());
    }

    let mode = metadata.permissions().mode() & 0o7777;
    if let Err(error) = temp.set_permissions(fs::Permissions::from_mode(mode)) {
        // A filesystem that will not take a mode cannot be losing one either: on FAT and the
        // like every file's mode comes from how the volume was mounted, and is the same after
        // the rename as before it. What must not happen quietly is a file somebody kept private
        // coming back readable, so that -- and only that -- fails the save.
        let widened = temp
            .metadata()
            .map(|is| is.permissions().mode() & 0o777 & !mode)
            .unwrap_or(0);
        if widened != 0 {
            return Err(format!(
                "Failed to save with the file's own permissions ({mode:o}): {error}"
            ));
        }
    }
    // Best effort, and deliberately not reported: see above.
    let _ = std::os::unix::fs::fchown(temp, Some(metadata.uid()), Some(metadata.gid()));
    Ok(())
}

/// Writes `bytes` into an already-open file, keeping the file itself: every name it has, and
/// everything the filesystem records about it, still describes the file the user saved (WS-2).
///
/// Not atomic -- an interrupted write leaves the file half-written, which the save's crash
/// recovery record is there to settle. Used only where a rename would do worse: break the
/// file's other names. The caller passes the handle it has already vetted, so nothing can be
/// put in the file's place between the vetting and the write.
fn write_in_place(file: &mut fs::File, bytes: &[u8]) -> Result<(), String> {
    use std::io::Seek;
    file.set_len(0)
        .and_then(|()| file.rewind())
        .map_err(|e| format!("Failed to write the saved file: {e}"))?;
    file.write_all(bytes)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("Failed to write the saved file: {e}"))
}

/// Puts the temporary file's bytes in `path`'s place.
///
/// A plain rename gives the saved file the temporary one's identity, and so loses what the
/// filesystem knew about the file the user was editing: on Windows its hidden and read-only
/// attributes, its explicit permissions, its alternate data streams and the time it was
/// created. `ReplaceFileW` keeps all of that, and is as atomic as the rename (WS-2). Where
/// there is nothing to keep -- a file being created -- the rename is the whole job.
fn put_in_place(temp_path: &Path, path: &Path) -> Result<(), String> {
    let rename = || fs::rename(temp_path, path).map_err(|e| format!("Failed atomic write: {}", e));
    if !path.exists() {
        return rename();
    }
    #[cfg(windows)]
    {
        // It cannot replace across volumes, and a filesystem may not support it at all; the
        // rename is still a correct save, only without what the old file knew about itself.
        if windows_replace(temp_path, path) {
            announce(path);
            return Ok(());
        }
    }
    rename()
}

/// The file at `path`, open for writing, when it has other names (hard links) and is itself a
/// file -- not a link to one somewhere else. `None` otherwise, and whenever that cannot be
/// told: the answer only ever chooses the gentler way to save.
///
/// One handle answers both questions and then takes the write, so nothing can be put in the
/// file's place in between. Writing through a reparse point (a symbolic link, a junction)
/// would write wherever it leads, which is not the path the command validated, so a reparse
/// point is left to the replace -- which replaces the link, as the rename always did.
fn open_if_hard_linked(path: &Path) -> Option<fs::File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        /// `FILE_FLAG_OPEN_REPARSE_POINT`: open the link, never what it points at.
        const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        let file = fs::OpenOptions::new()
            .write(true)
            .custom_flags(OPEN_REPARSE_POINT)
            .open(path)
            .ok()?;
        if file.metadata().ok()?.file_type().is_symlink() {
            return None;
        }
        (windows_link_count(&file)? > 1).then_some(file)
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt;
        // The link itself, not its target: a symbolic link has one name of its own, so a
        // path that is a link is never written through.
        if fs::symlink_metadata(path).ok()?.nlink() <= 1 {
            return None;
        }
        fs::OpenOptions::new().write(true).open(path).ok()
    }
}

#[cfg(windows)]
fn wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

/// `ReplaceFileW`: the destination's content becomes the source's, and everything else about
/// the destination stays as it was. `false` if it could not be done.
#[cfg(windows)]
fn windows_replace(source: &Path, destination: &Path) -> bool {
    use windows_sys::Win32::Storage::FileSystem::{ReplaceFileW, REPLACEFILE_IGNORE_MERGE_ERRORS};
    let (source, destination) = (wide(source), wide(destination));
    // SAFETY: both names are NUL-terminated wide strings owned by this frame, so they outlive
    // the call. The two null pointers are what this API documents as "no backup file" -- the
    // editor's own temporary file is the only copy it needs -- and "no reserved parameter".
    unsafe {
        ReplaceFileW(
            destination.as_ptr(),
            source.as_ptr(),
            std::ptr::null(),
            REPLACEFILE_IGNORE_MERGE_ERRORS,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        ) != 0
    }
}

/// Says, to anything watching, that this file has just changed.
///
/// `ReplaceFileW` is reported as a change to the folder and never to the file:
/// `ReadDirectoryChangesW` names the directory alone. Without this, another window, the
/// local-history scanner and this window's own open documents would never hear that the file
/// they are showing was written. Setting the last-write time -- which the save has made new
/// anyway -- is the plainest way to say it, and every watcher already understands it.
#[cfg(windows)]
fn announce(path: &Path) {
    use std::os::windows::io::AsRawHandle;
    use std::time::{SystemTime, UNIX_EPOCH};
    use windows_sys::Win32::Foundation::{FILETIME, HANDLE};
    use windows_sys::Win32::Storage::FileSystem::SetFileTime;
    let Ok(file) = fs::OpenOptions::new().write(true).open(path) else {
        return;
    };
    let Ok(since_epoch) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return;
    };
    // A file time counts 100-nanosecond intervals from 1601-01-01, 11644473600 seconds before
    // the Unix epoch.
    let ticks = (since_epoch.as_secs() + 11_644_473_600) * 10_000_000
        + u64::from(since_epoch.subsec_nanos() / 100);
    let written = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    // SAFETY: the handle is borrowed from `file`, which is open and in scope for the whole
    // call, and `written` is a FILETIME this frame owns. The two null pointers leave the
    // creation and access times alone. Nothing is done if it fails -- the file is saved either
    // way.
    unsafe {
        SetFileTime(
            file.as_raw_handle() as HANDLE,
            std::ptr::null(),
            std::ptr::null(),
            &written,
        );
    }
}

/// How many names this open file has, if it can be asked.
#[cfg(windows)]
fn windows_link_count(file: &fs::File) -> Option<u32> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    // SAFETY: `BY_HANDLE_FILE_INFORMATION` is a plain structure of integers, for which all
    // zeroes is a valid value; it is an out-parameter the call overwrites.
    let mut information = unsafe { std::mem::zeroed::<BY_HANDLE_FILE_INFORMATION>() };
    // SAFETY: the handle is borrowed from `file`, which is open for the whole call, and
    // `information` is a correctly sized out-parameter this frame owns. The returned count is
    // read only when the call reports success.
    let asked = unsafe {
        GetFileInformationByHandle(file.as_raw_handle() as HANDLE, &mut information) != 0
    };
    asked.then_some(information.nNumberOfLinks)
}

/// On case-insensitive filesystems `Foo` and `foo` name the same entry. Allow renaming to
/// such an alias only when no entry with exactly the new name exists.
fn is_case_only_rename(from: &Path, to: &Path) -> bool {
    let (Some(from_name), Some(to_name), Some(parent)) =
        (from.file_name(), to.file_name(), to.parent())
    else {
        return false;
    };
    from.parent() == Some(parent)
        && from_name != to_name
        && from_name.to_string_lossy().to_lowercase() == to_name.to_string_lossy().to_lowercase()
        && fs::read_dir(parent)
            .map(|entries| !entries.flatten().any(|entry| entry.file_name() == to_name))
            .unwrap_or(false)
}

fn list_directory_inner(
    path: &Path,
    current_depth: usize,
    max_depth: usize,
    workspace_root: &Path,
) -> Result<FileNode, String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    let is_dir = metadata.is_dir();
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path.to_str().unwrap_or("."))
        .to_string();

    let size = if is_dir { 0 } else { metadata.len() };
    let modified = metadata
        .modified()
        .ok()
        .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64);
    let readonly = metadata.permissions().readonly();
    let normalized_path = clean_path_str(path);

    // `None` for a directory means "not loaded yet"; an empty directory is `Some(vec![])`.
    let children = if !is_dir || current_depth >= max_depth {
        None
    } else {
        match fs::read_dir(path) {
            Err(error) if current_depth == 0 => {
                return Err(format!("Cannot read {}: {error}", normalized_path));
            }
            // A nested unreadable directory stays unloaded, so expanding it reports the error.
            Err(_) => None,
            Ok(read_dir) => {
                let mut entries = Vec::new();
                for entry in read_dir.flatten() {
                    let entry_path = entry.path();
                    let entry_name = entry.file_name().to_string_lossy().to_string();

                    if entry_name == ".git" {
                        continue;
                    }
                    if entry.file_type().map(|t| t.is_symlink()).unwrap_or(false) {
                        if let Ok(target) = entry_path.canonicalize() {
                            if !target.starts_with(workspace_root) {
                                continue;
                            }
                        }
                    }

                    // Large generated folders are listed but only loaded when expanded.
                    let depth = if entry_name == "node_modules" || entry_name == "target" {
                        max_depth
                    } else {
                        current_depth + 1
                    };
                    if let Ok(child_node) =
                        list_directory_inner(&entry_path, depth, max_depth, workspace_root)
                    {
                        entries.push(child_node);
                    }
                }

                entries.sort_by(|a, b| match (a.is_dir, b.is_dir) {
                    (true, false) => std::cmp::Ordering::Less,
                    (false, true) => std::cmp::Ordering::Greater,
                    _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                });
                Some(entries)
            }
        }
    };

    Ok(FileNode {
        name,
        path: normalized_path,
        is_dir,
        size,
        modified,
        readonly,
        children,
    })
}

/// The path a duplicate of `path_str` is copied to: the first free `_copy` name beside it.
/// Separate so a caller can know the destination before anything is written.
pub fn duplicate_destination(path_str: &str) -> Result<String, String> {
    let p = Path::new(path_str);
    if !p.exists() {
        return Err(format!("Path does not exist: {}", path_str));
    }

    let parent = p.parent().unwrap_or_else(|| Path::new("."));
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("file");
    let ext = p.extension().and_then(|e| e.to_str());

    let mut counter = 1;
    loop {
        let new_name = match ext {
            Some(e) => {
                if counter == 1 {
                    format!("{}_copy.{}", stem, e)
                } else {
                    format!("{}_copy_{}.{}", stem, counter, e)
                }
            }
            None => {
                if counter == 1 {
                    format!("{}_copy", stem)
                } else {
                    format!("{}_copy_{}", stem, counter)
                }
            }
        };

        let candidate = parent.join(&new_name);
        if !candidate.exists() {
            return Ok(clean_path_str(&candidate));
        }
        counter += 1;
    }
}

/// The device names Windows reserves in every folder, with or without an extension.
const RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Whether `name` may be given to a new file or folder (WS-8).
///
/// Paths reach the file system in their verbatim form, which switches off the name rules
/// Windows otherwise applies. So "notes.txt " or "report." was created exactly as typed, and
/// "nul" or "con.txt" became a real file: names that Explorer, Git and most tools can then
/// neither open nor delete. A name with a colon created an alternate data stream on another
/// file instead of a file. Only a *new* name is checked: a file that already has such a name
/// can still be opened, renamed and deleted.
pub fn validate_new_name(name: &str) -> Result<(), String> {
    let refuse = |why: &str| Err(format!("\"{name}\" cannot be used as a name: {why}."));
    if name.is_empty() || name == "." || name == ".." {
        return refuse("it is empty or a folder reference");
    }
    if name.contains(['/', '\0']) {
        return refuse("it contains a character no file name may have");
    }
    if !cfg!(windows) {
        return Ok(());
    }
    if let Some(bad) = name
        .chars()
        .find(|c| matches!(c, '<' | '>' | ':' | '"' | '\\' | '|' | '?' | '*') || c.is_control())
    {
        return if bad.is_control() {
            refuse("it contains a control character")
        } else {
            refuse(&format!("it contains {bad}"))
        };
    }
    if name.ends_with(' ') || name.ends_with('.') {
        return refuse("a name cannot end with a space or a full stop");
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    if RESERVED_NAMES
        .iter()
        .any(|reserved| reserved.eq_ignore_ascii_case(stem))
    {
        return refuse("Windows reserves it for a device");
    }
    if name.encode_utf16().count() > 255 {
        return refuse("it is longer than 255 characters");
    }
    Ok(())
}

/// Checks every part of `path` that does not exist yet: the new file or folder, and any
/// folder that would be created on the way to it.
fn validate_new_components(path: &Path) -> Result<(), String> {
    let mut current = path;
    while fs::symlink_metadata(current).is_err() {
        let Some(name) = current.file_name() else {
            break;
        };
        validate_new_name(&name.to_string_lossy())?;
        match current.parent() {
            Some(parent) => current = parent,
            None => break,
        }
    }
    Ok(())
}

/// Checks the last part of `path` alone, for an operation that names its destination.
fn validate_final_name(path: &Path) -> Result<(), String> {
    match path.file_name() {
        Some(name) => validate_new_name(&name.to_string_lossy()),
        None => Err("The destination has no name.".into()),
    }
}

/// Copies file or directory recursively.
pub fn copy_path(src: &str, dest: &str) -> Result<(), String> {
    let s = Path::new(src);
    let d = Path::new(dest);
    validate_final_name(d)?;
    if !s.exists() {
        return Err(format!("Source does not exist: {}", src));
    }
    if d.exists() {
        return Err("Copy destination already exists".into());
    }
    if d.starts_with(s) {
        return Err("Cannot copy a directory into itself".into());
    }
    if fs::symlink_metadata(s)
        .map_err(|e| e.to_string())?
        .file_type()
        .is_symlink()
    {
        return Err("Copying symbolic links is not supported".into());
    }
    if s.is_file() {
        if let Some(parent) = d.parent() {
            if !parent.exists() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
        }
        fs::copy(s, d).map_err(|e| format!("Failed to copy file: {}", e))?;
        Ok(())
    } else {
        copy_dir_recursive(s, d)
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    if !dst.exists() {
        fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    }
    for entry in fs::read_dir(src).map_err(|e| e.to_string())?.flatten() {
        let entry_path = entry.path();
        if entry.file_type().map_err(|e| e.to_string())?.is_symlink() {
            return Err("Copying symbolic links is not supported".into());
        }
        let target_path = dst.join(entry.file_name());
        if entry_path.is_dir() {
            copy_dir_recursive(&entry_path, &target_path)?;
        } else {
            fs::copy(&entry_path, &target_path).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Reveals path in the native file explorer.
pub fn reveal_in_os_explorer(path: &str) -> Result<(), String> {
    let p = Path::new(path);
    if !p.exists() {
        return Err(format!("Path does not exist: {}", path));
    }

    #[cfg(target_os = "windows")]
    {
        use std::process::Command;
        let canonical = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        // One process created at a time, Yavin-wide: see `process::creating_a_process`.
        let _creating = crate::process::creating_a_process();
        if p.is_dir() {
            Command::new("explorer")
                .arg(&canonical)
                .spawn()
                .map_err(|e| e.to_string())?;
        } else {
            Command::new("explorer")
                .arg(format!("/select,{}", canonical.to_string_lossy()))
                .spawn()
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        use std::process::Command;
        let parent = if p.is_dir() {
            p
        } else {
            p.parent().unwrap_or(Path::new("."))
        };
        Command::new("xdg-open")
            .arg(parent)
            .spawn()
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// Native folder picker.
pub fn pick_workspace_folder() -> Result<Option<String>, String> {
    let folder = rfd::FileDialog::new()
        .set_title("Open Workspace Folder")
        .pick_folder();

    Ok(folder.map(clean_path_str))
}

/// Native file picker.
pub fn pick_file() -> Result<Option<String>, String> {
    let file = rfd::FileDialog::new().set_title("Open File").pick_file();

    Ok(file.map(clean_path_str))
}

/// Native save file picker, opening in `directory` when given.
pub fn pick_save_file(
    default_name: Option<String>,
    directory: Option<&Path>,
) -> Result<Option<String>, String> {
    let mut dialog = rfd::FileDialog::new().set_title("Save File As");
    if let Some(name) = default_name {
        dialog = dialog.set_file_name(&name);
    }
    if let Some(directory) = directory {
        dialog = dialog.set_directory(directory);
    }
    let file = dialog.save_file();
    Ok(file.map(clean_path_str))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_scratch::Scratch;
    use std::env;

    #[test]
    fn test_clean_path_str() {
        let p1 = Path::new("//?/C:/Users/test/file.rs");
        assert_eq!(clean_path_str(p1), "C:/Users/test/file.rs");

        let p2 = Path::new(r"\\?\D:\Projects\app\src\main.rs");
        assert_eq!(clean_path_str(p2), "D:/Projects/app/src/main.rs");
        assert_eq!(
            clean_path_str(r"\\?\UNC\server\share\file.ts"),
            "//server/share/file.ts"
        );
    }

    #[test]
    fn test_workspace_security_path_validation() {
        let tmp_dir = env::temp_dir().join(format!(
            "yavin_sec_test_{}",
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp_dir).unwrap();
        let _scratch = Scratch::new(tmp_dir.clone());

        let mgr = WorkspaceManager::new(&tmp_dir).unwrap();

        let allowed = mgr.validate_path("src/main.rs");
        assert!(allowed.is_ok());

        let traversal = mgr.validate_path("../../outside.txt");
        assert!(traversal.is_err());
        assert!(traversal.unwrap_err().contains("Security rejection"));

        let system_path = if cfg!(windows) {
            "C:\\Windows\\System32\\cmd.exe"
        } else {
            "/etc/passwd"
        };
        let rejected = mgr.validate_path(system_path);
        assert!(rejected.is_err());

        // The root is refused whichever act is asked for.
        assert!(mgr.delete_path(&tmp_dir, true, false).is_err());
        assert!(mgr.delete_path(&tmp_dir, true, true).is_err());
        assert!(mgr
            .rename_path(&tmp_dir, &tmp_dir.join("new_root"))
            .is_err());

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn only_images_in_the_workspace_are_read_as_images() {
        let tmp_dir = env::temp_dir().join(format!("yavin-image-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();
        let _scratch = Scratch::new(tmp_dir.clone());
        let mgr = WorkspaceManager::new(tmp_dir.clone()).unwrap();
        let png = tmp_dir.join("Logo.PNG");
        fs::write(&png, [0x89, b'P', b'N', b'G', 0, 1, 2]).unwrap();
        assert_eq!(
            mgr.read_image(&png).unwrap(),
            vec![0x89, b'P', b'N', b'G', 0, 1, 2]
        );

        // Not an image by its name: refused, whatever it holds.
        let secret = tmp_dir.join("secret.txt");
        fs::write(&secret, "token").unwrap();
        assert!(mgr
            .read_image(&secret)
            .unwrap_err()
            .contains("Not an image"));
        // Outside the workspace, or a folder: refused.
        assert!(mgr.read_image(env::temp_dir().join("x.png")).is_err());
        fs::create_dir_all(tmp_dir.join("dir.png")).unwrap();
        assert!(mgr.read_image(tmp_dir.join("dir.png")).is_err());
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn a_read_only_file_is_reported_as_such() {
        let tmp_dir = env::temp_dir().join(format!("yavin-readonly-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();
        let _scratch = Scratch::new(tmp_dir.clone());
        let mgr = WorkspaceManager::new(tmp_dir.clone()).unwrap();
        let path = tmp_dir.join("locked.txt");
        fs::write(&path, "text").unwrap();
        assert!(!mgr.is_read_only(&path).unwrap());

        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&path, permissions.clone()).unwrap();
        assert!(mgr.is_read_only(&path).unwrap());

        // Outside the workspace is refused, as for every other operation.
        assert!(mgr
            .is_read_only(env::temp_dir().join("elsewhere.txt"))
            .is_err());

        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(&path, permissions).unwrap();
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn a_file_that_is_not_utf8_is_refused_and_left_untouched() {
        let tmp_dir = env::temp_dir().join(format!("yavin-latin1-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();
        let _scratch = Scratch::new(tmp_dir.clone());
        let mgr = WorkspaceManager::new(tmp_dir.clone()).unwrap();
        // "café" in Latin-1: not binary (no NUL), but not UTF-8 either. Never decoded lossily --
        // that text, saved back, would destroy the original bytes.
        let path = tmp_dir.join("latin1.txt");
        fs::write(&path, [b'c', b'a', b'f', 0xE9]).unwrap();
        let read = mgr.read_file(&path);
        assert!(read.unwrap_err().contains("invalid UTF-8"));
        assert_eq!(fs::read(&path).unwrap(), [b'c', b'a', b'f', 0xE9]);
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_binary_and_large_file_guards() {
        let tmp_dir = env::temp_dir().join(format!(
            "yavin_guard_test_{}",
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp_dir).unwrap();
        let _scratch = Scratch::new(tmp_dir.clone());

        let mgr = WorkspaceManager::new(&tmp_dir).unwrap();

        let text_path = tmp_dir.join("hello.txt");
        mgr.write_file(&text_path, "Hello, Yavin!").unwrap();
        let read = mgr.read_file(&text_path).unwrap();
        assert_eq!(read, "Hello, Yavin!");

        let binary_path = tmp_dir.join("image.png");
        fs::write(&binary_path, [0x89, 0x50, 0x4E, 0x47, 0x00, 0x00, 0x00]).unwrap();
        let bin_res = mgr.read_file(&binary_path);
        assert!(bin_res.is_err());
        assert!(bin_res.unwrap_err().contains("Binary file"));

        let large_path = tmp_dir.join("large.txt");
        File::create(&large_path)
            .unwrap()
            .set_len(MAX_EDITOR_FILE_SIZE + 1)
            .unwrap();
        assert!(mgr.read_file(&large_path).is_err());
        assert!(mgr
            .write_file(&text_path, &"x".repeat(MAX_EDITOR_FILE_SIZE as usize + 1))
            .is_err());
        assert_eq!(mgr.read_file(&text_path).unwrap(), "Hello, Yavin!");

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    /// WS-2: while a save holds the file, nothing else can write to it, and the save still
    /// replaces it -- including a file with other names, which is written where it is.
    #[test]
    fn a_held_save_shuts_other_writers_out_and_still_puts_its_bytes_in_place() {
        let dir = unique_temp_dir("held-save");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("notes.txt");
        fs::write(&file, "what the editor opened").unwrap();

        let mut held = crate::recovery::hold_for_save(&file).unwrap();
        // The text to compare against comes through the handle that holds the file, so the
        // check and the write are about one and the same file.
        assert_eq!(read_text_from(&held).unwrap(), "what the editor opened");
        #[cfg(windows)]
        {
            // The window this closes: another writer can no longer get in at all. (Off
            // Windows nothing can promise this -- POSIX has no mandatory locks -- which is
            // why `hold_for_save` says so.)
            assert!(
                fs::OpenOptions::new().write(true).open(&file).is_err(),
                "another program could still open the held file for writing"
            );
            // Reading is still allowed, because `ReplaceFileW` reads what it replaces.
            assert!(fs::read_to_string(&file).is_ok());
        }
        atomic_write_file_held(&file, &temp_path_for(&file, 7), "what was saved", &mut held)
            .unwrap();
        drop(held);
        assert_eq!(fs::read_to_string(&file).unwrap(), "what was saved");
        assert!(
            !temp_path_for(&file, 7).exists(),
            "the temporary file is not left behind"
        );

        // A file with other names keeps them: the save goes through the held handle rather
        // than replacing the file, so the other name still describes what was saved.
        let linked = dir.join("linked.txt");
        let other = dir.join("other-name.txt");
        fs::write(&linked, "one copy, two names").unwrap();
        fs::hard_link(&linked, &other).unwrap();
        let mut held = crate::recovery::hold_for_save(&linked).unwrap();
        atomic_write_file_held(&linked, &temp_path_for(&linked, 8), "saved once", &mut held)
            .unwrap();
        drop(held);
        assert_eq!(fs::read_to_string(&linked).unwrap(), "saved once");
        assert_eq!(
            fs::read_to_string(&other).unwrap(),
            "saved once",
            "the file's other name no longer describes the file that was saved"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// WS-2: a symbolic link is replaced, never written through -- writing through it would
    /// write wherever it leads, which is not the path the command validated.
    #[test]
    fn a_link_is_not_mistaken_for_a_file_with_other_names() {
        let dir = unique_temp_dir("held-link");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("real.txt");
        fs::write(&file, "the file itself").unwrap();
        let held = crate::recovery::hold_for_save(&file).unwrap();
        assert!(
            !keeps_other_names(&file, &held),
            "a file with one name is replaced, not written through"
        );
        drop(held);

        let other = dir.join("second-name.txt");
        fs::hard_link(&file, &other).unwrap();
        let held = crate::recovery::hold_for_save(&file).unwrap();
        assert!(keeps_other_names(&file, &held));
        drop(held);

        // A symbolic link needs a privilege Windows does not give every account, so where it
        // cannot be made there is nothing to check.
        let link = dir.join("link.txt");
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(&file, &link).is_ok();
        #[cfg(not(windows))]
        let made = std::os::unix::fs::symlink(&file, &link).is_ok();
        if made {
            let held = crate::recovery::hold_for_save(&link).unwrap();
            assert!(
                !keeps_other_names(&link, &held),
                "a link was taken for the file it leads to"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// The Recycle Bin's item for `path`, if the bin holds one: its name and the folder it
    /// came from, as the bin itself records them.
    #[cfg(any(windows, target_os = "linux"))]
    fn bin_item(path: &Path) -> Option<trash::TrashItem> {
        let parent = clean_path_str(path.parent().unwrap());
        let name = path.file_name().unwrap();
        trash::os_limited::list()
            .unwrap()
            .into_iter()
            .find(|item| item.name == name && clean_path_str(&item.original_parent) == parent)
    }

    /// ED-4.1: a delete the user can take back. Not that the call returned `Ok` -- that was
    /// true of the delete that lost the file for good -- but that the file is in the bin,
    /// under the name and in the folder it had, and that putting it back brings its text.
    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_deleted_file_can_be_put_back_from_the_recycle_bin() {
        let tmp_dir = unique_temp_dir("recycle");
        let mgr = WorkspaceManager::new(&tmp_dir).unwrap();
        let file = mgr.root().join("notes.txt");
        fs::write(&file, "the only copy").unwrap();

        mgr.delete_path(&file, false, false).unwrap();
        assert!(
            fs::symlink_metadata(&file).is_err(),
            "the file left the workspace"
        );

        let item = bin_item(&file).expect("the deleted file is in the Recycle Bin");
        trash::os_limited::restore_all([item]).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "the only copy");

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    /// A folder and everything in it comes back together.
    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_deleted_folder_comes_back_with_what_was_inside_it() {
        let tmp_dir = unique_temp_dir("recycle-dir");
        let mgr = WorkspaceManager::new(&tmp_dir).unwrap();
        let folder = mgr.root().join("src");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("main.rs"), "fn main() {}").unwrap();

        mgr.delete_path(&folder, true, false).unwrap();
        assert!(fs::symlink_metadata(&folder).is_err());

        let item = bin_item(&folder).expect("the deleted folder is in the Recycle Bin");
        trash::os_limited::restore_all([item]).unwrap();
        assert_eq!(
            fs::read_to_string(folder.join("main.rs")).unwrap(),
            "fn main() {}"
        );

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    /// The other act: gone, and not in the bin either.
    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_permanent_delete_leaves_nothing_in_the_recycle_bin() {
        let tmp_dir = unique_temp_dir("permanent");
        let mgr = WorkspaceManager::new(&tmp_dir).unwrap();
        let file = mgr.root().join("notes.txt");
        fs::write(&file, "gone for good").unwrap();

        mgr.delete_path(&file, false, true).unwrap();
        assert!(fs::symlink_metadata(&file).is_err());
        assert!(
            bin_item(&file).is_none(),
            "a permanent delete does not go through the bin"
        );

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    /// ED-4.1: the bug this exists to remove is the silent fall-through to a delete the user
    /// cannot undo. Where there is no recycle bin the delete is refused, and the file stays.
    #[test]
    fn a_delete_with_no_recycle_bin_is_refused_and_deletes_nothing() {
        let tmp_dir = unique_temp_dir("no-bin");
        let mgr = WorkspaceManager::new(&tmp_dir).unwrap();
        let file = mgr.root().join("notes.txt");
        fs::write(&file, "the only copy").unwrap();

        let refusal = mgr
            .delete_entry(&file, false, false, |_| {
                Err("the Recycle Bin is not available on this drive".into())
            })
            .unwrap_err();

        assert!(
            refusal.contains("the Recycle Bin is not available on this drive"),
            "the refusal names the reason: {refusal}"
        );
        assert!(
            refusal.contains("Nothing was deleted"),
            "the refusal says nothing was deleted: {refusal}"
        );
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "the only copy",
            "the unrecoverable delete was not taken instead"
        );

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    /// `recursive` means the same thing for both acts.
    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn a_folder_with_something_in_it_is_not_recycled_unasked() {
        let tmp_dir = unique_temp_dir("recycle-shallow");
        let mgr = WorkspaceManager::new(&tmp_dir).unwrap();
        let folder = mgr.root().join("src");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("main.rs"), "fn main() {}").unwrap();

        assert!(mgr.delete_path(&folder, false, false).is_err());
        assert_eq!(
            fs::read_to_string(folder.join("main.rs")).unwrap(),
            "fn main() {}"
        );
        assert!(bin_item(&folder).is_none());

        // An empty one goes, either way.
        let empty = mgr.root().join("empty");
        fs::create_dir(&empty).unwrap();
        mgr.delete_path(&empty, false, false).unwrap();
        assert!(fs::symlink_metadata(&empty).is_err());
        if let Some(item) = bin_item(&empty) {
            let _ = trash::os_limited::purge_all([item]);
        }

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    fn unique_temp_dir(label: &str) -> Scratch {
        let dir = env::temp_dir().join(format!(
            "yavin_{label}_{}",
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        Scratch::new(dir)
    }

    /// WS-2: a save replaces a file's content and nothing else about it. The saved file used
    /// to be the editor's temporary file renamed into its place, and so arrived with none of
    /// what the filesystem knew about the file being edited.
    #[cfg(windows)]
    #[test]
    fn a_save_keeps_what_the_filesystem_knows_about_the_file() {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN;
        let dir = unique_temp_dir("save-keeps");
        let file = dir.join("notes.txt");
        let mut opened = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .attributes(FILE_ATTRIBUTE_HIDDEN)
            .open(&file)
            .unwrap();
        opened.write_all(b"before").unwrap();
        drop(opened);
        // An alternate data stream: a downloaded file's zone, another tool's bookmarks.
        let stream = format!("{}:zone", file.display());
        fs::write(&stream, b"keep me").unwrap();
        let created = fs::metadata(&file).unwrap().created().unwrap();

        atomic_write_file(&file, "after").unwrap();

        assert_eq!(fs::read_to_string(&file).unwrap(), "after");
        let after = fs::metadata(&file).unwrap();
        assert_ne!(
            after.file_attributes() & FILE_ATTRIBUTE_HIDDEN,
            0,
            "the file is still hidden"
        );
        assert_eq!(
            fs::read(&stream).unwrap(),
            b"keep me",
            "its stream is still there"
        );
        assert_eq!(after.created().unwrap(), created, "and it is the same file");
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            1,
            "no temporary file left behind"
        );
        fs::remove_dir_all(&dir).ok();
    }

    /// WS-2: a file the user has given a second name to (a hard link). Replacing it would
    /// leave that other name on the file as it was before the save.
    #[test]
    fn a_save_of_a_file_with_another_name_keeps_both_names() {
        let dir = unique_temp_dir("save-links");
        let one = dir.join("one.txt");
        let two = dir.join("two.txt");
        fs::write(&one, "before").unwrap();
        fs::hard_link(&one, &two).unwrap();
        assert!(
            open_if_hard_linked(&one).is_some(),
            "two names for one file"
        );

        atomic_write_file(&one, "after").unwrap();

        assert_eq!(fs::read_to_string(&one).unwrap(), "after");
        assert_eq!(
            fs::read_to_string(&two).unwrap(),
            "after",
            "the other name is still the same file"
        );
        assert!(open_if_hard_linked(&two).is_some());
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            2,
            "no temporary file left behind"
        );
        fs::remove_dir_all(&dir).ok();
    }

    /// WS-2: a path that is a link is not the file it names. Writing through it would write
    /// wherever it leads, outside the folder the command validated; the replace leaves the
    /// link exactly as a rename did.
    #[cfg(windows)]
    #[test]
    fn a_link_is_never_written_through() {
        let dir = unique_temp_dir("save-link-target");
        let target = dir.join("target.txt");
        let other = dir.join("other-name.txt");
        fs::write(&target, "before").unwrap();
        // Two names, so the only thing keeping the link from the in-place write is that it
        // is a link.
        fs::hard_link(&target, &other).unwrap();
        let link = dir.join("link.txt");
        if std::os::windows::fs::symlink_file(&target, &link).is_err() {
            // Making one needs the privilege or developer mode; nothing to test without it.
            fs::remove_dir_all(&dir).ok();
            return;
        }
        assert!(
            open_if_hard_linked(&link).is_none(),
            "a link is left to the replace"
        );
        atomic_write_file(&link, "after").unwrap();
        assert_eq!(fs::read_to_string(&link).unwrap(), "after");
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "before",
            "what the link pointed at is untouched"
        );
        fs::remove_dir_all(&dir).ok();
    }

    /// A file being created has nothing to keep: the temporary file becomes it.
    #[test]
    fn a_save_that_creates_a_file_still_arrives_whole() {
        let dir = unique_temp_dir("save-new");
        let file = dir.join("made/new.txt");
        atomic_write_file(&file, "fresh").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "fresh");
        assert!(
            open_if_hard_linked(&file).is_none(),
            "one name: nothing to write around"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_lazy_listing_marks_unloaded_directories() {
        let tmp_dir = unique_temp_dir("lazy");
        fs::create_dir_all(tmp_dir.join("src/deep")).unwrap();
        fs::create_dir_all(tmp_dir.join(".git")).unwrap();
        fs::create_dir_all(tmp_dir.join("node_modules/pkg")).unwrap();
        fs::create_dir(tmp_dir.join("empty")).unwrap();
        fs::write(tmp_dir.join("src/main.rs"), "").unwrap();
        let mgr = WorkspaceManager::new(&tmp_dir).unwrap();

        let root = mgr.list_directory(&tmp_dir, 1).unwrap();
        let children = root.children.unwrap();
        let names: Vec<_> = children.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["empty", "node_modules", "src"]);
        assert!(children.iter().all(|n| n.is_dir && n.children.is_none()));

        let src = mgr.list_directory(tmp_dir.join("src"), 1).unwrap();
        let src_children = src.children.unwrap();
        assert_eq!(src_children[0].name, "deep");
        assert!(src_children[0].children.is_none());
        assert!(!src_children[1].is_dir && src_children[1].children.is_none());

        let empty = mgr.list_directory(tmp_dir.join("empty"), 1).unwrap();
        assert_eq!(empty.children, Some(Vec::new()));

        let deep = mgr.list_directory(&tmp_dir, 3).unwrap();
        let node_modules = &deep.children.unwrap()[1];
        assert_eq!(node_modules.name, "node_modules");
        assert!(node_modules.children.is_none());

        assert!(mgr.list_directory(tmp_dir.join("missing"), 1).is_err());
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn a_new_name_windows_cannot_handle_is_refused() {
        for good in [
            "a.txt",
            ".gitignore",
            "con1.txt",
            "nulls",
            "a b.txt",
            "résumé.md",
        ] {
            assert!(validate_new_name(good).is_ok(), "{good}");
        }
        for bad in ["", ".", "..", "a/b"] {
            assert!(validate_new_name(bad).is_err(), "{bad:?}");
        }
        if cfg!(windows) {
            for bad in [
                "notes.txt ",
                "report.",
                "nul",
                "NUL",
                "con.txt",
                "Com1.log",
                "lpt9",
                "a.txt:x",
                "a<b",
                "a>b",
                "a|b",
                "a?b",
                "a*b",
                "a\"b",
                "tab\tname",
            ] {
                assert!(validate_new_name(bad).is_err(), "{bad:?}");
            }
            assert!(validate_new_name(&"x".repeat(256)).is_err());
            assert!(validate_new_name(&"x".repeat(255)).is_ok());
        }
    }

    #[test]
    #[cfg(windows)]
    fn creating_or_renaming_to_an_unusable_name_changes_nothing() {
        let root = unique_temp_dir("names");
        fs::create_dir_all(&root).unwrap();
        let manager = WorkspaceManager::new(&root).unwrap();
        let at = |name: &str| root.join(name);

        assert!(manager.create_file(at("report.")).is_err());
        assert!(manager.create_file(at("nul")).is_err());
        assert!(manager.create_file_with(at("notes.txt "), "x").is_err());
        assert!(manager.create_directory(at("aux")).is_err());
        // A folder made on the way is checked too.
        assert!(manager.create_file(at("con").join("a.txt")).is_err());
        assert_eq!(
            fs::read_dir(&root).unwrap().count(),
            0,
            "nothing was created"
        );

        // A colon would have made an alternate data stream on a.txt, not a file.
        manager.create_file_with(at("a.txt"), "body").unwrap();
        assert!(manager.create_file_with(at("a.txt:x"), "stream").is_err());
        assert!(manager.rename_path(at("a.txt"), at("prn.txt")).is_err());
        assert!(copy_path(&clean_path_str(at("a.txt")), &clean_path_str(at("b.txt."))).is_err());
        assert_eq!(fs::read_to_string(at("a.txt")).unwrap(), "body");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);

        // An ordinary name still works, in a new folder too.
        manager.create_file(at("src").join("ok.txt")).unwrap();
        manager.rename_path(at("a.txt"), at("b.txt")).unwrap();
        assert!(at("b.txt").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn test_case_only_rename() {
        let tmp_dir = unique_temp_dir("case");
        let mgr = WorkspaceManager::new(&tmp_dir).unwrap();
        fs::write(tmp_dir.join("Case.txt"), "x").unwrap();
        mgr.rename_path(&tmp_dir.join("Case.txt"), &tmp_dir.join("case.txt"))
            .unwrap();
        let names: Vec<_> = fs::read_dir(&tmp_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["case.txt"]);

        fs::write(tmp_dir.join("other.txt"), "keep").unwrap();
        assert!(mgr
            .rename_path(&tmp_dir.join("case.txt"), &tmp_dir.join("other.txt"))
            .is_err());
        assert_eq!(
            fs::read_to_string(tmp_dir.join("other.txt")).unwrap(),
            "keep"
        );
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_link_operations_never_touch_the_target() {
        let tmp_dir = unique_temp_dir("link");
        let target = tmp_dir.join("real");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep.txt"), "keep").unwrap();
        let link = tmp_dir.join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .unwrap()
            .status
            .success());
        let mgr = WorkspaceManager::new(&tmp_dir).unwrap();

        let renamed = tmp_dir.join("renamed");
        mgr.rename_path(&link, &renamed).unwrap();
        assert!(fs::symlink_metadata(&renamed)
            .unwrap()
            .file_type()
            .is_symlink());
        mgr.delete_path(&renamed, true, true).unwrap();
        assert!(fs::symlink_metadata(&renamed).is_err());
        assert_eq!(fs::read_to_string(target.join("keep.txt")).unwrap(), "keep");

        // The same of a delete to the Recycle Bin (ED-4.1): the link goes, its target and
        // everything inside the target stay.
        let second = tmp_dir.join("second");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &second).unwrap();
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&second)
            .arg(&target)
            .output()
            .unwrap()
            .status
            .success());
        mgr.delete_path(&second, true, false).unwrap();
        assert!(fs::symlink_metadata(&second).is_err());
        assert!(target.is_dir(), "the link's target survives");
        assert_eq!(fs::read_to_string(target.join("keep.txt")).unwrap(), "keep");
        #[cfg(any(windows, target_os = "linux"))]
        if let Some(item) = bin_item(&second) {
            let _ = trash::os_limited::purge_all([item]);
        }

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_atomic_saving_and_crud() {
        let tmp_dir = env::temp_dir().join(format!(
            "yavin_crud_test_{}",
            std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp_dir).unwrap();
        let _scratch = Scratch::new(tmp_dir.clone());

        let mgr = WorkspaceManager::new(&tmp_dir).unwrap();

        let file_path = tmp_dir.join("code.rs");
        mgr.create_file(&file_path).unwrap();
        mgr.write_file(&file_path, "fn hello() {}").unwrap();
        assert_eq!(mgr.read_file(&file_path).unwrap(), "fn hello() {}");
        mgr.write_file(&file_path, "replacement").unwrap();
        assert_eq!(mgr.read_file(&file_path).unwrap(), "replacement");

        let destination = tmp_dir.join("existing.txt");
        fs::write(&destination, "keep me").unwrap();
        assert!(copy_path(&clean_path_str(&file_path), &clean_path_str(&destination)).is_err());
        assert_eq!(fs::read_to_string(&destination).unwrap(), "keep me");
        assert!(copy_path(
            &clean_path_str(&tmp_dir),
            &clean_path_str(tmp_dir.join("nested"))
        )
        .is_err());

        let directory = tmp_dir.join("directory");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("keep.txt"), "unchanged").unwrap();
        assert!(mgr
            .write_file(&directory, "must not replace directory")
            .is_err());
        assert_eq!(
            fs::read_to_string(directory.join("keep.txt")).unwrap(),
            "unchanged"
        );

        assert!(mgr.create_file(&file_path).is_err());

        let renamed = tmp_dir.join("code_renamed.rs");
        mgr.rename_path(&file_path, &renamed).unwrap();
        assert!(!file_path.exists());
        assert!(renamed.exists());

        mgr.delete_path(&renamed, false, true).unwrap();
        assert!(!renamed.exists());

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    /// WS-2.1: what the filesystem records about a file outlives a save of it.
    ///
    /// Yavin ships on Windows, where `ReplaceFileW` keeps all of this by itself. These run on
    /// the Unix arm, which renames a freshly created temporary file into place -- so without
    /// `carry_over_metadata` a save hands the file the saving user's umask.
    #[cfg(unix)]
    mod unix_metadata {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        fn scratch(name: &str) -> Scratch {
            let dir = env::temp_dir().join(format!("yavin-ws21-{name}-{}", temp_nonce()));
            fs::create_dir_all(&dir).unwrap();
            Scratch::new(dir)
        }

        fn save(path: &Path, text: &str) -> Result<(), String> {
            atomic_write_file_via(path, &temp_path_for(path, temp_nonce()), text)
        }

        fn mode_of(path: &Path) -> u32 {
            fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
        }

        fn at_mode(path: &Path, mode: u32) {
            fs::write(path, "before\n").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(mode_of(path), mode, "the fixture itself is at {mode:o}");
        }

        #[test]
        fn an_executable_script_can_still_be_run_after_it_is_saved() {
            let dir = scratch("exec");
            let script = dir.join("build.sh");
            at_mode(&script, 0o755);

            save(&script, "#!/bin/sh\necho hello\n").unwrap();

            assert_eq!(mode_of(&script), 0o755, "still executable");
            assert_eq!(
                fs::read_to_string(&script).unwrap(),
                "#!/bin/sh\necho hello\n"
            );
        }

        #[test]
        fn a_file_kept_private_is_still_private_after_it_is_saved() {
            // The one that matters: a save that widened this would publish whatever is in it to
            // every user on the machine, and nothing in the editor would say so.
            let dir = scratch("private");
            let secret = dir.join("credentials");
            at_mode(&secret, 0o600);

            save(&secret, "token = 2\n").unwrap();

            assert_eq!(mode_of(&secret), 0o600, "still readable by its owner alone");
        }

        #[test]
        fn a_file_that_was_not_there_is_created_at_the_umask_like_any_other() {
            // Compared with a file the standard library creates in the same folder, so the
            // assertion holds whatever the umask of the machine running it is.
            let dir = scratch("new");
            let saved = dir.join("new.txt");
            save(&saved, "one\n").unwrap();

            let ordinary = dir.join("ordinary.txt");
            File::create(&ordinary).unwrap();

            assert_eq!(mode_of(&saved), mode_of(&ordinary));
        }

        #[test]
        fn a_symbolic_link_does_not_give_its_own_mode_to_the_file_that_replaces_it() {
            // A link's own mode is 0777, and a save replaces the link with a regular file (the
            // rename always did, and writing through it would write outside the path that was
            // validated). Carrying 0777 over would be the one way this could leave a file more
            // open than the umask would have.
            let dir = scratch("link");
            let target = dir.join("target.txt");
            fs::write(&target, "elsewhere\n").unwrap();
            let link = dir.join("link.txt");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert_eq!(mode_of(&link), 0o777, "the link itself is 0777");

            save(&link, "saved\n").unwrap();

            let ordinary = dir.join("ordinary.txt");
            File::create(&ordinary).unwrap();
            assert!(!fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(mode_of(&link), mode_of(&ordinary), "the umask, not 0777");
            assert_eq!(
                fs::read_to_string(&target).unwrap(),
                "elsewhere\n",
                "and what the link led to is untouched"
            );
        }

        #[test]
        fn the_mode_is_taken_from_the_file_being_replaced_and_not_from_the_folder() {
            // A folder is 0755 and the file inside it 0640: a save that read the wrong one
            // would pass the two tests above and still be wrong.
            let dir = scratch("folder");
            fs::set_permissions(&*dir, fs::Permissions::from_mode(0o755)).unwrap();
            let file = dir.join("notes.md");
            at_mode(&file, 0o640);

            save(&file, "text\n").unwrap();

            assert_eq!(mode_of(&file), 0o640);
        }
    }
}
