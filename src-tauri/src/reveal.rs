//! Showing a path in the OS file manager, with the item itself selected (WS-11.2).
//!
//! Split from `ide_workspace::file_tree::reveal_in_os_explorer`, which keeps the path
//! preparation, because the shell API needs the `windows` crate's `Win32_System_Com` and
//! `Win32_UI_Shell` features -- enabled for this package and not for `ide-workspace`, which has
//! no `windows` dependency at all. It is also the right seam: the path logic is testable and the
//! shell call is not.

#[cfg(target_os = "windows")]
use std::path::Path;

/// Selects `path` in Explorer, returning whether the shell accepted it.
///
/// `explorer.exe /select,<path>` is a command line, and Explorer splits its own command line on
/// commas: a file called `report,final.txt` selected nothing and opened the wrong folder. The
/// shell API takes the path as data, so there is nothing to split, quote or escape.
///
/// **Files only.** Reveal on a folder opens *that folder*, which is what `explorer <dir>` does
/// and what the Explorer context menu's own Reveal does; the shell call would instead open the
/// parent with the folder selected. That is a different, unrequested behaviour, so a directory
/// is left to the caller's existing path.
///
/// `false` means "not done" rather than "failed": the caller falls back to the command line,
/// which still reveals the containing folder. Reveal is a convenience, and a user who asked for
/// it should get the folder even when the selection could not be arranged.
#[cfg(target_os = "windows")]
pub fn shell_reveal(path: &Path) -> bool {
    if path.is_dir() {
        return false;
    }
    use windows::core::HSTRING;
    use windows::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{
        Common::ITEMIDLIST, SHOpenFolderAndSelectItems, SHParseDisplayName,
    };

    // Explorer is a COM server and both calls below need an initialised apartment. A thread that
    // is already initialised answers `RPC_E_CHANGED_MODE` or `S_FALSE`; in the first case this
    // thread did not initialise it, so it must not uninitialise it either -- hence the flag.
    //
    // SAFETY: a plain initialisation call with no arguments to hand over.
    let initialised = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();

    let mut list: *mut ITEMIDLIST = std::ptr::null_mut();
    // SAFETY: `path` outlives the call, and `list` is an out-parameter this frame owns. The
    // pointer is read only when the call reports success, and freed on every path out below.
    let parsed =
        unsafe { SHParseDisplayName(&HSTRING::from(path.as_os_str()), None, &mut list, 0, None) };

    let shown = if parsed.is_ok() && !list.is_null() {
        // The item's own absolute id list with no item list: documented to open the item's
        // parent folder with the item selected, which is exactly what Reveal means. Passing the
        // same list as both folder and item -- the shape this was first written as -- asks
        // Explorer to find the file *inside itself*.
        //
        // SAFETY: `list` is a shell id list the call above just produced and this frame owns
        // for the duration of the call.
        unsafe { SHOpenFolderAndSelectItems(list, None, 0) }.is_ok()
    } else {
        false
    };

    if !list.is_null() {
        // SAFETY: allocated by `SHParseDisplayName` from the task allocator, which is what frees
        // it, and it is not used again.
        unsafe { CoTaskMemFree(Some(list.cast())) };
    }
    if initialised {
        // SAFETY: balances the successful `CoInitializeEx` above, on the same thread.
        unsafe { CoUninitialize() };
    }
    shown
}

/// Nothing to do away from Windows: `open -R` and `xdg-open` are the whole story there, and
/// `reveal_in_os_explorer` already runs them.
#[cfg(not(target_os = "windows"))]
pub fn shell_reveal(_path: &std::path::Path) -> bool {
    false
}
