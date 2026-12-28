//! Native file picker. The window is modal to the app while it is open.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use windows::Win32::Foundation::ERROR_CANCELLED;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FILEOPENDIALOGOPTIONS, FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_OVERWRITEPROMPT,
    FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog, FileSaveDialog, IFileOpenDialog, IFileSaveDialog, IModalWindow,
    IShellItem, SIGDN_FILESYSPATH,
};
use windows::core::PCWSTR;

use crate::system::shell_apartment;

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Show the Windows open-file dialog and return the selected paths. Cancelling is an empty list.
pub fn pick_files(title: &str) -> Result<Vec<PathBuf>, String> {
    pick(
        title,
        FOS_ALLOWMULTISELECT | FOS_FILEMUSTEXIST | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST,
    )
}

/// Show the folder picker, returning the chosen folder. Cancelling is `None`.
pub fn pick_folder(title: &str) -> Result<Option<PathBuf>, String> {
    let paths = pick(title, FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)?;
    Ok(paths.into_iter().next())
}

/// Show the Windows save-file dialog and return the chosen path. Cancelling is `None`.
pub fn save_file(
    title: &str,
    default_name: &str,
    filter_name: &str,
    pattern: &str,
    default_extension: &str,
) -> Result<Option<PathBuf>, String> {
    let _apartment = shell_apartment()?;
    let title_wide = wide(title);
    let name_wide = wide(default_name);
    let filter_name_wide = wide(filter_name);
    let pattern_wide = wide(pattern);
    let extension_wide = wide(default_extension);
    let filters = [COMDLG_FILTERSPEC {
        pszName: PCWSTR(filter_name_wide.as_ptr()),
        pszSpec: PCWSTR(pattern_wide.as_ptr()),
    }];
    // SAFETY: the dialog is created on the COM-initialized UI thread.
    let dialog: IFileSaveDialog =
        unsafe { CoCreateInstance(&FileSaveDialog, None::<&windows::core::IUnknown>, CLSCTX_ALL) }
            .map_err(|error| format!("Windows could not open the save dialog: {}", error.message()))?;
    // SAFETY: the interface methods are used on the owning thread.
    unsafe {
        let options = dialog
            .GetOptions()
            .map_err(|error| format!("The save dialog could not be prepared: {}", error.message()))?;
        dialog
            .SetOptions(options | FOS_OVERWRITEPROMPT | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)
            .map_err(|error| format!("The save dialog could not be prepared: {}", error.message()))?;
        dialog
            .SetTitle(PCWSTR(title_wide.as_ptr()))
            .map_err(|error| format!("The save dialog could not be prepared: {}", error.message()))?;
        dialog
            .SetFileName(PCWSTR(name_wide.as_ptr()))
            .map_err(|error| format!("The save dialog could not be prepared: {}", error.message()))?;
        dialog
            .SetDefaultExtension(PCWSTR(extension_wide.as_ptr()))
            .map_err(|error| format!("The save dialog could not be prepared: {}", error.message()))?;
        dialog
            .SetFileTypes(&filters)
            .map_err(|error| format!("The save dialog could not be prepared: {}", error.message()))?;
    }
    if !show(&dialog)? {
        return Ok(None);
    }
    let item = unsafe { dialog.GetResult() }
        .map_err(|error| format!("The chosen path could not be read: {}", error.message()))?;
    selected_path(&item).map(Some)
}

fn pick(title: &str, extra: FILEOPENDIALOGOPTIONS) -> Result<Vec<PathBuf>, String> {
    let _apartment = shell_apartment()?;
    let title_wide = wide(title);
    // SAFETY: the dialog is created on the COM-initialized UI thread.
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None::<&windows::core::IUnknown>, CLSCTX_ALL) }
            .map_err(|error| format!("Windows could not open the file dialog: {}", error.message()))?;
    // SAFETY: the interface methods are used on the owning thread.
    unsafe {
        let options = dialog
            .GetOptions()
            .map_err(|error| format!("The file dialog could not be prepared: {}", error.message()))?;
        dialog
            .SetOptions(options | extra)
            .map_err(|error| format!("The file dialog could not be prepared: {}", error.message()))?;
        dialog
            .SetTitle(PCWSTR(title_wide.as_ptr()))
            .map_err(|error| format!("The file dialog could not be prepared: {}", error.message()))?;
    }
    if !show(&dialog)? {
        return Ok(Vec::new());
    }
    // SAFETY: results live while the dialog object is alive.
    let results = unsafe { dialog.GetResults() }
        .map_err(|error| format!("The selected files could not be read: {}", error.message()))?;
    let count = unsafe { results.GetCount() }
        .map_err(|error| format!("The selected files could not be read: {}", error.message()))?;
    let mut paths = Vec::with_capacity(count as usize);
    for index in 0..count {
        // SAFETY: the index is below the returned count.
        let item = unsafe { results.GetItemAt(index) }
            .map_err(|error| format!("A selected file could not be read: {}", error.message()))?;
        paths.push(selected_path(&item)?);
    }
    Ok(paths)
}

fn show(dialog: &IModalWindow) -> Result<bool, String> {
    // Never make another application's foreground window modal when focus just changed.
    let owner = unsafe { GetActiveWindow() };
    match unsafe { dialog.Show((!owner.0.is_null()).then_some(owner)) } {
        Ok(()) => Ok(true),
        Err(error) if error.code() == ERROR_CANCELLED.to_hresult() => Ok(false),
        Err(error) => Err(format!("The file dialog closed with an error: {}", error.message())),
    }
}

fn selected_path(item: &IShellItem) -> Result<PathBuf, String> {
    let name = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }
        .map_err(|error| format!("The chosen path could not be read: {}", error.message()))?;
    if name.is_null() {
        return Err("The chosen path is unavailable.".into());
    }
    // SAFETY: Shell returns a NUL-terminated CoTaskMem string. Preserve unpaired UTF-16
    // surrogates: lossy conversion could select a different file.
    let path = OsString::from_wide(unsafe { name.as_wide() });
    unsafe { CoTaskMemFree(Some(name.0.cast())) };
    Ok(path.into())
}
