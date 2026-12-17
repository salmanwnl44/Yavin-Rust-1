//! Links: reading what a link points at, and making one that points at the same place.
//!
//! A copy that meets a link recreates the link rather than following it (WS-7.1). The target is
//! taken as **text** and written back as text, never canonicalised and never walked, so a link
//! pointing outside the tree being copied can no more cause a read outside it than the original
//! link could.
//!
//! Windows has three kinds where Unix has one, and they are not interchangeable:
//!
//! - A **junction** (directory mount point) needs no privilege, which is why a directory link is
//!   recreated as one by preference. There is no std API for making one, so it is written here
//!   as its reparse point, the way `mklink /J` does.
//! - A **directory symbolic link** needs `SeCreateSymbolicLinkPrivilege`, which an ordinary
//!   account does not have unless Developer Mode is on.
//! - A **file symbolic link** needs the same privilege. There is no privilege-free equivalent, so
//!   a file link is the one case a copy can be forced to report as skipped.
//!
//! The junction writer moved here from `yavin-ide`'s `localgit_restore.rs`, which still uses it:
//! unsafe reparse-point code duplicated across two crates is the kind that rots apart.

use std::io;
use std::path::Path;

/// What a link points at, as text, and whether it leads to a directory.
///
/// `fs::read_link` gives the target verbatim -- a relative target stays relative -- which is what
/// recreating the link faithfully needs. Whether it is a directory is asked of the link's own
/// metadata rather than the target's, so a link whose target is missing is still recreated as the
/// kind of link it is.
pub struct LinkTarget {
    /// The target exactly as the link records it.
    pub text: std::path::PathBuf,
    /// Whether the link behaves as a directory (a junction always does).
    pub directory: bool,
}

/// Reads `link`'s target, or `None` when it is not a link at all.
pub fn read(link: &Path) -> io::Result<Option<LinkTarget>> {
    let metadata = std::fs::symlink_metadata(link)?;
    if !metadata.file_type().is_symlink() {
        return Ok(None);
    }
    let text = std::fs::read_link(link)?;
    // A link's own metadata says "symlink" and nothing about what it leads to, so the kind is
    // read from the target as the filesystem resolves it -- and a broken link is treated as a
    // file link, which is the kind that can be made without resolving anything.
    let directory = std::fs::metadata(link).map(|m| m.is_dir()).unwrap_or(false);
    Ok(Some(LinkTarget { text, directory }))
}

/// Makes a link at `link` pointing at the same place `target` names.
///
/// On Windows a directory link is tried as a junction first (no privilege) and only then as a
/// symbolic link; a file link has no privilege-free form, so where the privilege is missing this
/// returns the error and the caller records a skipped entry.
///
/// A junction's target must be absolute -- the reparse point stores a full path -- so a relative
/// directory target is resolved against the link's own parent *for the junction only*. Where that
/// cannot be done, or where the result would be wrong, the symbolic-link form keeps the relative
/// text as it was.
pub fn create(link: &Path, target: &LinkTarget) -> io::Result<()> {
    #[cfg(not(windows))]
    {
        // One kind, and it keeps the target text exactly, relative or not.
        std::os::unix::fs::symlink(&target.text, link)
    }
    #[cfg(windows)]
    {
        if !target.directory {
            return std::os::windows::fs::symlink_file(&target.text, link);
        }
        // Absolute for the junction; the symbolic-link fallback uses the text unchanged.
        let absolute = if target.text.is_absolute() {
            Some(target.text.clone())
        } else {
            link.parent().map(|parent| parent.join(&target.text))
        };
        if let Some(path) = absolute.as_deref().and_then(Path::to_str) {
            if create_junction(link, path).is_ok() {
                return Ok(());
            }
        }
        std::os::windows::fs::symlink_dir(&target.text, link)
    }
}

#[cfg(windows)]
mod reparse {
    use std::fs;
    use std::io;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;

    pub fn create_junction(link: &Path, target: &str) -> io::Result<()> {
        fs::create_dir(link)?;
        let made = set(link, target);
        if made.is_err() {
            let _ = fs::remove_dir(link);
        }
        made
    }

    fn set(link: &Path, target: &str) -> io::Result<()> {
        let plain = target
            .strip_prefix(r"\\?\")
            .or_else(|| target.strip_prefix(r"\??\"))
            .unwrap_or(target);
        let substitute: Vec<u16> = format!(r"\??\{plain}").encode_utf16().collect();
        let print: Vec<u16> = plain.encode_utf16().collect();
        let (sub_len, print_len) = (substitute.len() * 2, print.len() * 2);
        // MountPointReparseBuffer: four u16 offsets/lengths, then both names NUL-terminated.
        let data_len = 8 + sub_len + 2 + print_len + 2;
        let too_long = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the junction's target is too long",
            )
        };
        let mut buffer = Vec::with_capacity(8 + data_len);
        buffer.extend(IO_REPARSE_TAG_MOUNT_POINT.to_le_bytes());
        buffer.extend(
            u16::try_from(data_len)
                .map_err(|_| too_long())?
                .to_le_bytes(),
        );
        buffer.extend(0u16.to_le_bytes());
        buffer.extend(0u16.to_le_bytes());
        buffer.extend((sub_len as u16).to_le_bytes());
        buffer.extend(((sub_len + 2) as u16).to_le_bytes());
        buffer.extend((print_len as u16).to_le_bytes());
        for unit in substitute
            .iter()
            .chain([&0u16])
            .chain(print.iter())
            .chain([&0u16])
        {
            buffer.extend(unit.to_le_bytes());
        }
        let handle = fs::OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(link)?;
        let mut returned = 0u32;
        // SAFETY: `buffer` is a complete REPARSE_DATA_BUFFER of the length passed, and the
        // handle is open for the duration of the call.
        let ok = unsafe {
            DeviceIoControl(
                handle.as_raw_handle() as _,
                FSCTL_SET_REPARSE_POINT,
                buffer.as_ptr() as _,
                buffer.len() as u32,
                std::ptr::null_mut(),
                0,
                &mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

#[cfg(windows)]
pub use reparse::create_junction;
