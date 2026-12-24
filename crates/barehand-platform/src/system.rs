//! The few Windows preference queries the host needs before its first frame.

use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, REG_ROUTINE_FLAGS, RegGetValueW};
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::Shell::{SHOpenFolderAndSelectItems, SHParseDisplayName, UrlCreateFromPathW};
use windows::Win32::UI::WindowsAndMessaging::{
    MB_ICONASTERISK, SPI_GETCLIENTAREAANIMATION, SPI_GETWHEELSCROLLLINES, SW_SHOWNORMAL,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};
use windows::core::{PCWSTR, w};

/// Whether the current user's Windows apps are set to the dark theme.
pub fn prefers_dark() -> bool {
    let mut value: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // AppsUseLightTheme is 1 for light, 0 for dark. RRF_RT_REG_DWORD is 0x10.
    // SAFETY: the registry value is a DWORD; the buffers are valid for their declared sizes.
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            REG_ROUTINE_FLAGS(0x10),
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    if result.0 != 0 {
        return false;
    }
    value == 0
}

/// Windows Settings → Accessibility → Visual effects → "Always show scroll bars".
///
/// The accessibility preference is the per-user `DynamicScrollbars` DWORD under
/// `Control Panel\Accessibility`; `0` means always show and a missing or non-zero value means the
/// Windows 11 default of showing scroll bars while scrolling. A failed query takes the default.
pub fn always_show_scrollbars() -> bool {
    let mut value: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: the registry value is read into a live u32 buffer whose size is passed alongside it.
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Control Panel\\Accessibility"),
            w!("DynamicScrollbars"),
            REG_ROUTINE_FLAGS(0x10),
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    let queried = (result.0 == 0).then_some(value);
    dynamic_scrollbars_mean_always(queried)
}

fn dynamic_scrollbars_mean_always(value: Option<u32>) -> bool {
    value == Some(0)
}

/// How many lines one mouse-wheel notch scrolls, from Windows' mouse settings.
///
/// The usual value is three. Windows returns `WHEEL_PAGESCROLL` (`u32::MAX`) when the user chose
/// "one screen at a time"; that mode has no line count, so callers should use their own default.
pub fn wheel_scroll_lines() -> Option<u32> {
    let mut lines: u32 = 0;
    // SAFETY: SPI_GETWHEELSCROLLLINES writes one UINT into pvParam and needs no other input.
    unsafe {
        SystemParametersInfoW(
            SPI_GETWHEELSCROLLLINES,
            0,
            Some((&mut lines as *mut u32).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .ok()?;
    Some(lines)
}

/// Whether the system's animation-effects setting is on. The splash and other brand motion are
/// all-or-nothing, so this is the one gate the shell consults.
///
/// `BAREHAND_REDUCED_MOTION` can force either branch for a self-check. A failed query defaults to
/// animations on, which is the reference's own default.
pub fn animations_enabled() -> bool {
    if let Ok(value) = std::env::var("BAREHAND_REDUCED_MOTION") {
        return !matches!(value.trim().to_ascii_lowercase().as_str(), "1" | "yes" | "true" | "on");
    }
    system_animations_enabled().unwrap_or(true)
}

fn system_animations_enabled() -> Option<bool> {
    let mut enabled = windows::core::BOOL(0);
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes a BOOL to pvParam. The function's return value
    // reports success, NOT the preference itself; passing null cannot query that preference.
    unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut enabled as *mut windows::core::BOOL).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .ok()?;
    Some(enabled.as_bool())
}

/// The local wall-clock hour and minute for a Unix timestamp, as `HH:MM`.
///
/// The reply footer in FreeHand is shown in local time. The conversion is done by Windows so it
/// follows the current daylight-saving rule instead of a fixed offset baked into the app.
pub fn local_hhmm(unix_seconds: f64) -> String {
    local_time(unix_seconds, false, true)
}

/// The local calendar date for a Unix timestamp, as `YYYY-MM-DD`.
pub fn local_date(unix_seconds: f64) -> String {
    local_time(unix_seconds, true, false)
}

/// The local date and time for a Unix timestamp, as `YYYY-MM-DD HH:MM`.
///
/// Callers that show both ask once instead of converting the timestamp twice.
pub fn local_datetime(unix_seconds: f64) -> String {
    local_time(unix_seconds, true, true)
}

/// Format the requested parts of the timestamp's local time; empty when it has no local form.
fn local_time(unix_seconds: f64, date: bool, time: bool) -> String {
    let Some(local) = local_system_time(unix_seconds) else {
        return String::new();
    };
    match (date, time) {
        (true, true) => format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute
        ),
        (false, true) => format!("{:02}:{:02}", local.wHour, local.wMinute),
        _ => format!("{:04}-{:02}-{:02}", local.wYear, local.wMonth, local.wDay),
    }
}

/// The current local date. The first-message environment block should show the person's day, not
/// the UTC day.
pub fn local_today() -> String {
    local_date(barehand_core::time::now_unix())
}

/// Open an `http` or `https` address in the person's default browser.
pub fn open_url(url: &str) -> Result<(), String> {
    let wide: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is a live NUL-terminated UTF-16 address; the operation name is a static
    // string. ShellExecuteW returns a value above 32 on success, per its documented contract.
    let result = unsafe { ShellExecuteW(None, w!("open"), PCWSTR(wide.as_ptr()), None, None, SW_SHOWNORMAL) };
    if result.0 as isize > 32 {
        Ok(())
    } else {
        Err("Windows could not open the browser.".to_owned())
    }
}

/// `UrlCreateFromPathW` is the Windows answer for a local-file URL. The old helper reimplemented
/// that encoding in Rust; this one does not have to know which characters the shell considers
/// reserved.
pub fn path_url(path: &Path) -> Result<String, String> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut url = vec![0u16; 4096];
    let mut length = url.len() as u32;
    // SAFETY: `wide` is live and NUL-terminated; `url` is a writable wide buffer whose capacity
    // is passed in `length`, and the function writes at most that many units.
    let result = unsafe {
        UrlCreateFromPathW(
            PCWSTR(wide.as_ptr()),
            windows::core::PWSTR(url.as_mut_ptr()),
            &mut length,
            0,
        )
    };
    if result.is_err() {
        return Err("Windows could not create a file URL.".to_owned());
    }
    let text = String::from_utf16_lossy(&url[..length as usize]);
    Ok(text)
}

/// Open a file or folder with the shell's registered handler. This replaces the `cmd /C start`
/// process launch (and its quoting rules) with the same shell the Start menu uses.
pub fn open_path(path: &Path) -> Result<(), String> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is live and NUL-terminated; all other parameters are static/null.
    let result = unsafe { ShellExecuteW(None, w!("open"), PCWSTR(wide.as_ptr()), None, None, SW_SHOWNORMAL) };
    if result.0 as isize > 32 {
        Ok(())
    } else {
        Err("Windows could not open this path.".to_owned())
    }
}

/// Reveal a file or folder in Explorer and select it. `SHParseDisplayName` +
/// `SHOpenFolderAndSelectItems` is the supported shell path; `explorer.exe /select` was a
/// hand-built command line with its own quoting and waiting behaviour.
pub fn reveal_path(path: &Path) -> Result<(), String> {
    let parent = path.parent().unwrap_or(path);
    let mut folder: *mut ITEMIDLIST = std::ptr::null_mut();
    let mut item: *mut ITEMIDLIST = std::ptr::null_mut();
    // SAFETY: every pointer is either null or points to a live NUL-terminated UTF-16 path; the
    // shell owns the returned PIDLs, which are released through `CoTaskMemFree` below.
    unsafe {
        let folder_wide: Vec<u16> = parent.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        SHParseDisplayName(PCWSTR(folder_wide.as_ptr()), None, &mut folder, 0, None)
            .map_err(|error| format!("Windows could not parse the folder: {error}"))?;
        let item_wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        let parsed = SHParseDisplayName(PCWSTR(item_wide.as_ptr()), None, &mut item, 0, None);
        let result = if parsed.is_ok() {
            SHOpenFolderAndSelectItems(folder, Some(&[item as *const _]), 0)
        } else {
            parsed
        };
        if !item.is_null() {
            CoTaskMemFree(Some(item.cast()));
        }
        if !folder.is_null() {
            CoTaskMemFree(Some(folder.cast()));
        }
        result.map_err(|error| format!("Windows could not reveal this path: {error}"))
    }
}

/// Start the configured editor with a path, using ShellExecuteW rather than a `cmd /C start`
/// child. The path is quoted because ShellExecute's parameter string is a single command line.
pub fn open_with(program: &str, path: &Path) -> Result<(), String> {
    let program_wide: Vec<u16> = program.encode_utf16().chain(std::iter::once(0)).collect();
    let mut params: Vec<u16> = Vec::new();
    params.push(b'"' as u16);
    params.extend(path.as_os_str().encode_wide());
    params.push(b'"' as u16);
    params.push(0);
    // SAFETY: both wide buffers are live and NUL-terminated; the operation name is static.
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(program_wide.as_ptr()),
            PCWSTR(params.as_ptr()),
            None,
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize > 32 {
        Ok(())
    } else {
        Err("Windows could not start the editor.".to_owned())
    }
}

/// `count` cryptographically random bytes as lowercase hex.
pub fn random_hex(count: usize) -> Result<String, String> {
    let mut bytes = vec![0u8; count];
    // SAFETY: `bytes` is a live mutable buffer; the system RNG needs no algorithm handle.
    let status = unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    if status.0 < 0 {
        return Err(format!("Windows could not generate a random token ({status:?})."));
    }
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

/// Play the system's short notice sound when a reply finishes out of sight.
pub fn notice_sound() {
    // SAFETY: MessageBeep takes only a static flag and holds no pointers.
    let _ = unsafe { MessageBeep(MB_ICONASTERISK) };
}

fn local_system_time(unix_seconds: f64) -> Option<SYSTEMTIME> {
    if !unix_seconds.is_finite() {
        return None;
    }
    // Windows FILETIME counts 100 ns intervals from 1601-01-01. The constant is the gap to 1970.
    let filetime = (unix_seconds * 10_000_000.0) as u64 + 116_444_736_000_000_000u64;
    let utc_file = FILETIME {
        dwLowDateTime: filetime as u32,
        dwHighDateTime: (filetime >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    // SAFETY: the input and output pointers refer to initialized, correctly sized values.
    if unsafe { FileTimeToSystemTime(&utc_file, &mut utc) }.is_err() {
        return None;
    }
    let mut local = SYSTEMTIME::default();
    // SAFETY: passing no timezone selects the current system timezone; both structs are valid.
    if unsafe { SystemTimeToTzSpecificLocalTime(None, &utc, &mut local) }.is_err() {
        return None;
    }
    Some(local)
}

/// Bytes available to the current user on the volume containing `path`.
pub fn free_space(path: &Path) -> Option<u64> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let mut available: u64 = 0;
    // SAFETY: `wide` is a NUL-terminated UTF-16 path; the output pointer is valid for the call.
    unsafe {
        GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut available), None, None).ok()?;
    }
    Some(available)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_time_is_formatted() {
        let text = local_hhmm(1_700_000_000.0);
        assert_eq!(text.len(), 5, "{text}");
        assert_eq!(&text[2..3], ":");
        let date = local_date(1_700_000_000.0);
        assert_eq!(date.len(), 10);
        assert_eq!(local_today().len(), 10);
        // The combined form is exactly the date followed by the time.
        assert_eq!(local_datetime(1_700_000_000.0), format!("{date} {text}"));
    }

    #[test]
    fn a_local_path_becomes_a_windows_url() {
        let path = std::env::temp_dir().join("barehand file.txt");
        let url = path_url(&path).expect("shell URL");
        assert!(url.starts_with("file:"), "{url}");
        assert!(url.contains("%20"), "{url}");
    }

    #[test]
    fn dynamic_scrollbars_zero_means_always_show_and_a_missing_value_means_auto_hide() {
        assert!(super::dynamic_scrollbars_mean_always(Some(0)));
        assert!(!super::dynamic_scrollbars_mean_always(Some(1)));
        assert!(!super::dynamic_scrollbars_mean_always(None));
    }
}

#[cfg(test)]
mod animation_tests {
    #[test]
    fn windows_animation_query_returns_the_preference_not_a_null_buffer_error() {
        assert!(
            super::system_animations_enabled().is_some(),
            "Windows 11 should accept a BOOL output buffer"
        );
    }
}
