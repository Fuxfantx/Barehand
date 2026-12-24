//! Native file picker. The window is modal to the app while it is open.

use std::path::PathBuf;

use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FILEOPENDIALOGOPTIONS, FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
    FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS, FileOpenDialog, FileSaveDialog,
    IFileOpenDialog, IFileSaveDialog, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use windows::core::{PCWSTR, PWSTR};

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
    let paths = pick(
        title,
        FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST,
    )?;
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
    // SAFETY: COM is initialized for this UI thread for the lifetime of the dialog.
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let uninitialize = hr.0 >= 0;
    if !uninitialize && hr.0 != (0x8001_0106_u32 as i32) {
        return Err(format!("Windows could not start the file dialog: {hr:?}"));
    }
    let result = save_inner(
        title,
        default_name,
        filter_name,
        pattern,
        default_extension,
    );
    if uninitialize {
        // SAFETY: paired with the successful CoInitializeEx above, after the dialog objects drop.
        unsafe { CoUninitialize() };
    }
    result
}

fn save_inner(
    title: &str,
    default_name: &str,
    filter_name: &str,
    pattern: &str,
    default_extension: &str,
) -> Result<Option<PathBuf>, String> {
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
    let dialog: IFileSaveDialog = unsafe {
        CoCreateInstance(
            &FileSaveDialog,
            None::<&windows::core::IUnknown>,
            CLSCTX_ALL,
        )
    }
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
    let owner = unsafe { GetForegroundWindow() };
    let owner = if owner.0.is_null() { None } else { Some(owner) };
    // SAFETY: the dialog is modal and owns its message loop while open.
    match unsafe { dialog.Show(owner) } {
        Ok(()) => {}
        // ERROR_CANCELLED is the ordinary close button, not a failure.
        Err(error) if error.code().0 == (0x8007_04C7_u32 as i32) => return Ok(None),
        Err(error) => {
            return Err(format!("The save dialog closed with an error: {}", error.message()));
        }
    }
    let item = unsafe { dialog.GetResult() }
        .map_err(|error| format!("The chosen path could not be read: {}", error.message()))?;
    // SAFETY: the display name is a COM string, copied and released in pwstr_to_string.
    let name = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }
        .map_err(|error| format!("The chosen path could not be read: {}", error.message()))?;
    Ok(Some(PathBuf::from(unsafe { pwstr_to_string(name) })))
}

fn pick(title: &str, extra: FILEOPENDIALOGOPTIONS) -> Result<Vec<PathBuf>, String> {
    // SAFETY: COM is initialized for this UI thread for the lifetime of the dialog.
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    let uninitialize = hr.0 >= 0;
    if !uninitialize && hr.0 != (0x8001_0106_u32 as i32) {
        return Err(format!("Windows could not start the file dialog: {hr:?}"));
    }
    let result = pick_inner(title, extra);
    if uninitialize {
        // SAFETY: paired with the successful CoInitializeEx above, after the dialog objects drop.
        unsafe { CoUninitialize() };
    }
    result
}

fn pick_inner(title: &str, extra: FILEOPENDIALOGOPTIONS) -> Result<Vec<PathBuf>, String> {
    let title_wide = wide(title);
    // SAFETY: the dialog is created on the COM-initialized UI thread.
    let dialog: IFileOpenDialog = unsafe {
        CoCreateInstance(
            &FileOpenDialog,
            None::<&windows::core::IUnknown>,
            CLSCTX_ALL,
        )
    }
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
    let owner = unsafe { GetForegroundWindow() };
    let owner = if owner.0.is_null() { None } else { Some(owner) };
    // SAFETY: the dialog is modal and owns its message loop while open.
    match unsafe { dialog.Show(owner) } {
        Ok(()) => {}
        // ERROR_CANCELLED is the ordinary close button, not a failure.
        Err(error) if error.code().0 == (0x8007_04C7_u32 as i32) => return Ok(Vec::new()),
        Err(error) => return Err(format!("The file dialog closed with an error: {}", error.message())),
    }
    // SAFETY: results live while the dialog object is alive.
    let results = unsafe { dialog.GetResults() }
        .map_err(|error| format!("The selected files could not be read: {}", error.message()))?;
    let count = unsafe { results.GetCount() }
        .map_err(|error| format!("The selected files could not be read: {}", error.message()))?;
    let mut paths = Vec::new();
    for index in 0..count {
        // SAFETY: the index is below the returned count.
        let item = unsafe { results.GetItemAt(index) }
            .map_err(|error| format!("A selected file could not be read: {}", error.message()))?;
        // SAFETY: the display name is a COM string, copied and released in pwstr_to_string.
        let name = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }
            .map_err(|error| format!("A selected file could not be read: {}", error.message()))?;
        paths.push(PathBuf::from(unsafe { pwstr_to_string(name) }));
    }
    Ok(paths)
}

/// Copy a NUL-terminated COM string, then release it with the matching allocator.
unsafe fn pwstr_to_string(value: PWSTR) -> String {
    let mut len = 0usize;
    // SAFETY: the pointer is a NUL-terminated string returned by the shell.
    while unsafe { *value.0.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: the string has `len` UTF-16 code units before the terminator.
    let text = unsafe { String::from_utf16_lossy(std::slice::from_raw_parts(value.0, len)) };
    // SAFETY: the shell allocated this string with CoTaskMemAlloc.
    unsafe { CoTaskMemFree(Some(value.0 as *const core::ffi::c_void)) };
    text
}
