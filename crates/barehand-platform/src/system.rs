//! The few Windows preference queries the host needs before its first frame.

use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{FILETIME, RPC_E_CHANGED_MODE, SYSTEMTIME};
use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Com::{COINIT, COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize};
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW};
use windows::Win32::UI::Shell::{SHOpenFolderAndSelectItems, SHParseDisplayName, UrlCreateFromPathW};
use windows::Win32::UI::WindowsAndMessaging::{
    MB_ICONASTERISK, SPI_GETCLIENTAREAANIMATION, SPI_GETWHEELSCROLLLINES, SW_SHOWNORMAL,
    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};
use windows::core::{PCWSTR, w};

/// A successful CoInitializeEx must be balanced on the same thread, even for S_FALSE.
pub(crate) struct ShellApartment(std::marker::PhantomData<std::rc::Rc<()>>);

impl Drop for ShellApartment {
    fn drop(&mut self) {
        // SAFETY: the !Send guard is only constructed after CoInitializeEx succeeds.
        unsafe { CoUninitialize() };
    }
}

pub(crate) fn shell_apartment() -> Result<Option<ShellApartment>, String> {
    apartment(COINIT_APARTMENTTHREADED)
}

pub(crate) fn apartment(model: COINIT) -> Result<Option<ShellApartment>, String> {
    let status = unsafe { CoInitializeEx(None, model) };
    if status == RPC_E_CHANGED_MODE {
        // Already initialized with a different model; do not uninitialize the caller's COM.
        return Ok(None);
    }
    status
        .ok()
        .map_err(|error| format!("Windows could not initialize COM: {error}"))?;
    Ok(Some(ShellApartment(std::marker::PhantomData)))
}

pub(crate) fn wide_path(path: &Path) -> Result<Vec<u16>, String> {
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err("A Windows path cannot contain a NUL character.".into());
    }
    wide.push(0);
    Ok(wide)
}

/// Publish a staged sibling without overwriting an existing name. Unlike a
/// hard link this also works on removable FAT/exFAT volumes.
pub fn move_if_absent(from: &Path, to: &Path) -> Result<bool, String> {
    use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};
    use windows::Win32::Storage::FileSystem::MoveFileW;
    let from = wide_path(from)?;
    let to = wide_path(to)?;
    // SAFETY: both paths are live NUL-terminated UTF-16 buffers.
    match unsafe { MoveFileW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr())) } {
        Ok(()) => Ok(true),
        Err(e) if e.code() == ERROR_ALREADY_EXISTS.to_hresult() || e.code() == ERROR_FILE_EXISTS.to_hresult() => {
            Ok(false)
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Explorer consumes DOS/UNC display names, not the verbatim paths returned by
/// `canonicalize`. Preserve the original UTF-16, including non-Unicode file names;
/// don't strip other device namespaces (e.g. volume GUIDs).
pub(crate) fn shell_path(path: &Path) -> Result<Vec<u16>, String> {
    use std::path::{Component, Prefix};
    let mut wide = wide_path(path)?;
    if let Some(Component::Prefix(prefix)) = path.components().next() {
        match prefix.kind() {
            Prefix::VerbatimDisk(_) => {
                wide.drain(..4);
            }
            Prefix::VerbatimUNC(..) => {
                wide.drain(2..8);
            }
            _ => {}
        }
    }
    Ok(wide)
}

fn user_dword(key: PCWSTR, name: PCWSTR) -> Option<u32> {
    let mut value: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: the registry value is a DWORD; the buffers are valid for their declared sizes.
    let result = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            name,
            RRF_RT_REG_DWORD,
            None,
            Some((&mut value as *mut u32).cast()),
            Some(&mut size),
        )
    };
    (result.is_ok() && size == 4).then_some(value)
}

/// Whether the current user's Windows apps are set to the dark theme.
pub fn prefers_dark() -> bool {
    user_dword(
        w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
        w!("AppsUseLightTheme"),
    ) == Some(0)
}

/// Windows Settings → Accessibility → Visual effects → "Always show scroll bars".
///
/// The accessibility preference is the per-user `DynamicScrollbars` DWORD under
/// `Control Panel\Accessibility`; `0` means always show and a missing or non-zero value means the
/// Windows 11 default of showing scroll bars while scrolling. A failed query takes the default.
pub fn always_show_scrollbars() -> bool {
    let queried = user_dword(w!("Control Panel\\Accessibility"), w!("DynamicScrollbars"));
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

/// Calendar day for local history grouping, without formatting or parsing a date string.
pub fn local_day_number(unix_seconds: f64) -> Option<i64> {
    let local = local_system_time(unix_seconds)?;
    Some(barehand_core::time::days_from_civil(
        local.wYear.into(),
        local.wMonth.into(),
        local.wDay.into(),
    ))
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
    if !is_web_address(url) {
        return Err("Only HTTP and HTTPS addresses can be opened in the browser.".to_owned());
    }
    let wide: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    launch(w!("open"), &wide, None, None).map_err(|error| format!("Windows could not open the browser: {error}"))
}

/// Worker-only: a drive letter can also refer to a mapped network share.
pub fn is_local_drive(letter: u8) -> bool {
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: root is a NUL-terminated drive root, live for the call.
    let kind = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
    matches!(kind, 2 | 3 | 6) // DRIVE_REMOVABLE, DRIVE_FIXED, DRIVE_RAMDISK
}

pub fn is_web_address(url: &str) -> bool {
    if url.chars().any(char::is_control) {
        return false;
    }
    ["http://", "https://"].into_iter().any(|scheme| {
        url.get(..scheme.len()).is_some_and(|p| p.eq_ignore_ascii_case(scheme))
            && url[scheme.len()..].chars().next().is_some_and(|c| c != '/')
    })
}

/// Resolve WebView2's UTF-8 escapes exactly once. PathCreateFromUrlW treats
/// escaped bytes as single characters, which corrupts non-ASCII file names.
pub fn file_path(uri: &str) -> Result<PathBuf, String> {
    file_url_path(uri)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| "Invalid absolute file URL.".into())
}

/// Decode a local Markdown destination. Scheme and root checks belong to the caller.
pub fn decode_link_path(raw: &str) -> Option<PathBuf> {
    if raw.get(..5).is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:")) {
        return file_url_path(raw);
    }
    let decoded = percent_decode(raw.split(['#', '?']).next()?)?;
    (!decoded.is_empty()).then(|| PathBuf::from(decoded))
}

fn file_url_path(url: &str) -> Option<PathBuf> {
    if !url.get(..5)?.eq_ignore_ascii_case("file:") {
        return None;
    }
    let rest = &url[5..];
    let rest = rest.split(['#', '?']).next().unwrap_or(rest);
    if rest.is_empty() {
        return None;
    }
    if let Some(after) = rest.strip_prefix("//") {
        let (host, path) = match after.find('/') {
            Some(index) => (&after[..index], &after[index..]),
            None => (after, "/"),
        };
        if host.len() == 2 && host.as_bytes()[0].is_ascii_alphabetic() && host.as_bytes()[1] == b':' {
            return percent_decode(&format!("{host}{path}")).map(PathBuf::from);
        }
        if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
            let host = percent_decode(host)?;
            if host.contains(['/', '\\', ':', '?']) {
                return None;
            }
            let path = percent_decode(path)?;
            return Some(PathBuf::from(format!("\\\\{host}{}", path.replace('/', "\\"))));
        }
        return local_file_url_path(path);
    }
    local_file_url_path(rest)
}

fn local_file_url_path(path: &str) -> Option<PathBuf> {
    let decoded = percent_decode(path)?;
    if decoded.is_empty() {
        return None;
    }
    if let Some(rest) = decoded.strip_prefix('/')
        && rest.len() >= 2
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest.as_bytes()[1] == b':'
    {
        return Some(PathBuf::from(rest));
    }
    Some(PathBuf::from(decoded))
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) = (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            out.push((high << 4) | low);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(out)
        .ok()
        .filter(|text| !text.contains(['\0', '\r', '\n']))
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Encode a local path using Windows shell URL escaping.
pub fn path_url(path: &Path) -> Result<String, String> {
    let wide = shell_path(path)?;
    let mut url = vec![0u16; (wide.len() * 3 + 16).clamp(256, 65_536)];
    loop {
        let capacity = url.len();
        let mut length = capacity as u32;
        // SAFETY: `wide` is live and NUL-terminated; `url` is a writable wide buffer whose
        // capacity is passed in `length`, and the function writes at most that many units.
        let result = unsafe {
            UrlCreateFromPathW(
                PCWSTR(wide.as_ptr()),
                windows::core::PWSTR(url.as_mut_ptr()),
                &mut length,
                0,
            )
        };
        if result.is_ok() {
            if length as usize > url.len() {
                return Err("Windows returned an invalid file URL length.".to_owned());
            }
            // UrlCreateFromPathW does not count the trailing NUL in `length` on success, but trim
            // it if a caller or shim ever does.
            let slice = &url[..length as usize];
            let slice = slice.strip_suffix(&[0]).unwrap_or(slice);
            return String::from_utf16(slice).map_err(|_| "The file URL is not valid Unicode.".into());
        }
        // A too-small buffer reports the required size through `length`. Retry once if Windows
        // gave us a plausible larger size; otherwise surface the failure.
        if (length as usize) <= url.len() || (length as usize) > 65_536 {
            return Err("Windows could not create a file URL.".to_owned());
        }
        url.resize(length as usize + 1, 0);
    }
}

/// Quote one path argument for `ShellExecuteExW`'s single command-line string, following
/// `CommandLineToArgvW` rules where a backslash before the closing quote must be doubled.
fn quote_parameter(path: &Path) -> Result<Vec<u16>, String> {
    let mut params: Vec<u16> = Vec::with_capacity(path.as_os_str().len() + 3);
    params.push(b'"' as u16);
    let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.contains(&0) {
        return Err("A Windows path cannot contain a NUL character.".into());
    }
    params.extend_from_slice(&wide);
    let trailing = wide.iter().rev().take_while(|&&unit| unit == b'\\' as u16).count();
    for _ in 0..trailing {
        params.push(b'\\' as u16);
    }
    params.push(b'"' as u16);
    params.push(0);
    Ok(params)
}

/// Programs that load resources relative to their working directory must start beside
/// their executable, not in Barehand's own working directory. Documents keep their association.
fn program_directory(path: &Path) -> Option<&Path> {
    let extension = path.extension()?;
    if extension.eq_ignore_ascii_case("exe") || extension.eq_ignore_ascii_case("com") {
        path.parent()
    } else {
        None
    }
}

/// Use the shell's default verb. The target and directory are separate, unquoted Windows paths,
/// never a command line (not even for executables with spaces in their names).
pub fn open_path(path: &Path) -> Result<(), String> {
    let path = std::path::absolute(path).map_err(|error| error.to_string())?;
    shell_execute(&path, PCWSTR::null(), program_directory(&path))
}

/// Never invoke the default file handler if a directory link changes after validation.
pub fn open_folder(path: &Path) -> Result<(), String> {
    shell_execute(path, w!("explore"), None)
}

fn shell_execute(path: &Path, verb: PCWSTR, directory: Option<&Path>) -> Result<(), String> {
    let wide = shell_path(path)?;
    let directory = directory.map(shell_path).transpose()?;
    launch(verb, &wide, None, directory.as_deref())
}

/// A short-lived worker has no message loop to complete an asynchronous Shell handoff.
/// Wait for dispatch (not process exit) and report errors in-app, never in an unowned dialog.
fn launch(verb: PCWSTR, file: &[u16], parameters: Option<&[u16]>, directory: Option<&[u16]>) -> Result<(), String> {
    let _apartment = shell_apartment()?;
    let ptr = |s: &[u16]| PCWSTR(s.as_ptr());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: verb,
        lpFile: ptr(file),
        lpParameters: parameters.map_or(PCWSTR::null(), ptr),
        lpDirectory: directory.map_or(PCWSTR::null(), ptr),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: the verb is null or static. All arguments are live NUL-terminated UTF-16 buffers.
    unsafe { ShellExecuteExW(&mut info) }.map_err(|error| error.to_string())
}

/// Reveal a file or folder in Explorer and select it. `SHParseDisplayName` +
/// `SHOpenFolderAndSelectItems` is the supported shell path; `explorer.exe /select` was a
/// hand-built command line with its own quoting and waiting behaviour.
pub fn reveal_path(path: &Path) -> Result<(), String> {
    let wide = shell_path(path)?;
    let _apartment = shell_apartment()?;
    let mut item: *mut ITEMIDLIST = std::ptr::null_mut();
    // With cidl == 0, the Shell expects one absolute item PIDL. Passing this absolute
    // PIDL as a child of the parent instead would incorrectly treat it as relative.
    unsafe {
        SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut item, 0, None)
            .map_err(|error| format!("Windows could not parse this path: {error}"))?;
        let result = SHOpenFolderAndSelectItems(item, None, 0);
        CoTaskMemFree(Some(item.cast()));
        result.map_err(|error| format!("Windows could not reveal this path: {error}"))
    }
}

/// Start the configured editor with a path, using ShellExecuteExW rather than a `cmd /C start`
/// child. The path is quoted because ShellExecute's parameter string is a single command line.
pub fn open_with(program: &str, path: &Path) -> Result<(), String> {
    if program.is_empty() || program.contains('\0') {
        return Err("The program path is invalid.".to_owned());
    }
    let program_wide: Vec<u16> = program.encode_utf16().chain(std::iter::once(0)).collect();
    let params = quote_parameter(path)?;
    launch(w!("open"), &program_wide, Some(&params), None)
        .map_err(|error| format!("Windows could not start the editor: {error}"))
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

fn filetime_ticks(unix_seconds: f64) -> Option<u64> {
    if !unix_seconds.is_finite() {
        return None;
    }
    // FILETIME starts in 1601. Add the epoch offset before converting to unsigned;
    // FileTimeToSystemTime rejects values with the high bit set.
    let ticks = (unix_seconds * 10_000_000.0).floor() as i64;
    ticks.checked_add(116_444_736_000_000_000)?.try_into().ok()
}

fn local_system_time(unix_seconds: f64) -> Option<SYSTEMTIME> {
    let filetime = filetime_ticks(unix_seconds)?;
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
    let wide = wide_path(path).ok()?;
    let mut available: u64 = 0;
    // SAFETY: `wide` is a NUL-terminated UTF-16 path; the output pointer is valid for the call.
    unsafe {
        GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&mut available), None, None).ok()?;
    }
    Some(available)
}

/// Visit the directory once after arming, then only on changes. Re-arm *before* visiting:
/// writes racing the callback must signal the next pass, including atomic replacements.
pub fn watch_directory(path: &Path, cancel: &barehand_core::CancelToken, mut visit: impl FnMut() -> bool) {
    use std::time::Duration;
    use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::Storage::FileSystem::{
        FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
        FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
    };
    use windows::Win32::System::Threading::WaitForSingleObject;

    struct Notification(HANDLE);
    impl Drop for Notification {
        fn drop(&mut self) {
            // SAFETY: the successful FindFirst call transferred this handle to us.
            unsafe {
                let _ = FindCloseChangeNotification(self.0);
            }
        }
    }

    let path = wide_path(path).ok();
    let filter = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_SIZE;
    while !cancel.is_cancelled() {
        let watch = path.as_ref().and_then(|path| {
            // SAFETY: path stays NUL-terminated and live for the synchronous call.
            unsafe { FindFirstChangeNotificationW(PCWSTR(path.as_ptr()), false, filter) }
                .ok()
                .map(Notification)
        });
        if !visit() {
            return;
        }
        let Some(watch) = watch else {
            // A new session's directory may not exist yet. Retry without waking the UI.
            cancel.wait_timeout(Duration::from_secs(1));
            continue;
        };
        while !cancel.is_cancelled() {
            // SAFETY: only this thread owns the notification. Timeouts check cancellation only.
            match unsafe { WaitForSingleObject(watch.0, 500) } {
                WAIT_TIMEOUT => continue,
                WAIT_OBJECT_0 if unsafe { FindNextChangeNotification(watch.0) }.is_ok() => {
                    if !visit() {
                        return;
                    }
                }
                _ => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_before_unix_epoch_and_outside_windows_range() {
        assert_eq!(filetime_ticks(-11_644_473_600.0), Some(0));
        assert_eq!(filetime_ticks(-0.5), Some(116_444_735_995_000_000));
        for invalid in [-11_644_473_601.0, f64::MAX, f64::MIN, f64::NAN, f64::INFINITY] {
            assert!(local_datetime(invalid).is_empty());
        }
    }

    #[test]
    fn programs_start_in_their_own_folder_but_documents_keep_the_default() {
        let folder = Path::new(r"\\?\C:\folder with spaces\地");
        for name in ["my app.ExE", "test.COM"] {
            assert_eq!(program_directory(&folder.join(name)), Some(folder));
        }
        assert_eq!(program_directory(&folder.join("not.exe.txt")), None);
        assert_eq!(program_directory(folder), None);
    }

    #[test]
    fn explorer_uses_display_names_for_canonical_paths() {
        for (input, output) in [
            (r"\\?\C:\x y\地.html", r"C:\x y\地.html"),
            (r"\\?\UNC\srv\share\x", r"\\srv\share\x"),
            (r"\\srv\share\x", r"\\srv\share\x"),
            (r"\\?\Volume{abc}\x", r"\\?\Volume{abc}\x"),
        ] {
            assert_eq!(
                shell_path(Path::new(input)).unwrap(),
                wide_path(Path::new(output)).unwrap()
            );
        }
        // Exercise the failing Shell call without opening an Explorer window.
        let _apartment = shell_apartment().unwrap();
        let wide = shell_path(&std::env::current_exe().unwrap().canonicalize().unwrap()).unwrap();
        let mut item = std::ptr::null_mut();
        unsafe {
            SHParseDisplayName(PCWSTR(wide.as_ptr()), None, &mut item, 0, None).unwrap();
            CoTaskMemFree(Some(item.cast()));
        }
    }

    #[test]
    fn paths_with_a_nul_are_not_silently_truncated() {
        assert!(wide_path(Path::new("one\0two")).is_err());
    }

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
    fn file_urls_become_local_paths() {
        assert_eq!(
            file_url_path("file:///C:/Users/A%20B/doc.md"),
            Some(PathBuf::from("C:/Users/A B/doc.md"))
        );
        assert_eq!(
            file_url_path("file://localhost/C:/Users/doc.md"),
            Some(PathBuf::from("C:/Users/doc.md"))
        );
        assert_eq!(
            file_url_path("file://example/share/doc.md"),
            Some(PathBuf::from("\\\\example\\share\\doc.md"))
        );
    }

    #[test]
    fn percent_decoding_is_utf8_and_leaves_bad_escapes_alone() {
        assert_eq!(percent_decode("A%20B").as_deref(), Some("A B"));
        assert_eq!(percent_decode("%E4%B8%AD%E6%96%87").as_deref(), Some("中文"));
        assert_eq!(percent_decode("100%").as_deref(), Some("100%"));
        assert_eq!(percent_decode("%ZZ").as_deref(), Some("%ZZ"));
        assert_eq!(percent_decode("%FF"), None);
    }

    #[test]
    fn webview_utf8_escapes_are_not_ansi_or_decoded_twice() {
        let url = "file:///C:/%E6%B5%8B%E8%AF%95/a%20%23%20%2520.md?unused#anchor";
        assert_eq!(file_path(url).unwrap(), Path::new(r"C:\测试\a # %20.md"));
        for invalid in [
            "file:relative.md",
            "https://example.test",
            "file:///C:/%00.md",
            "file:///C:/%FF",
        ] {
            assert!(file_path(invalid).is_err());
        }
    }

    #[test]
    fn a_local_path_becomes_a_windows_url() {
        let path = std::env::temp_dir().join("barehand file.txt");
        let url = path_url(&path).expect("shell URL");
        assert!(url.starts_with("file:"), "{url}");
        assert!(url.contains("%20"), "{url}");
        let long = format!("C:\\{}\\report #1.txt", "长路径".repeat(35));
        let url = path_url(Path::new(&long)).expect("a long Unicode path must still fit");
        assert!(
            url.starts_with("file:") && url.ends_with("1.txt") && !url.contains('\0'),
            "{url}"
        );
    }

    #[test]
    fn dynamic_scrollbars_zero_means_always_show_and_a_missing_value_means_auto_hide() {
        assert!(super::dynamic_scrollbars_mean_always(Some(0)));
        assert!(!super::dynamic_scrollbars_mean_always(Some(1)));
        assert!(!super::dynamic_scrollbars_mean_always(None));
    }

    #[test]
    fn browser_urls_are_limited_to_clean_http_and_https() {
        for valid in ["https://example.com/a?b=1", "HTTP://localhost:8080", "http://[::1]:80"] {
            assert!(is_web_address(valid), "{valid}");
            assert!(open_url("ms-settings:").is_err());
        }
        for invalid in [
            "file:///C:/Windows/system32/calc.exe",
            "javascript:alert(1)",
            "search-ms:query=x",
            "https://a\0b",
            "https://a\nb",
            "https://",
            "https:///path",
            "http://",
            "http:/missing-slash",
        ] {
            assert!(!is_web_address(invalid), "{invalid}");
        }
        assert!(open_url("file:///C:/test.txt").is_err());
    }

    #[test]
    fn shell_parameter_quoting_handles_spaces_and_trailing_backslashes() {
        let quoted = quote_parameter(Path::new(r"C:\Program Files\editor\")).unwrap();
        let text = String::from_utf16(&quoted[..quoted.len() - 1]).unwrap();
        assert_eq!(text, r#""C:\Program Files\editor\\""#);
        let plain = quote_parameter(Path::new(r"C:\tools\note.exe")).unwrap();
        assert_eq!(
            String::from_utf16(&plain[..plain.len() - 1]).unwrap(),
            r#""C:\tools\note.exe""#
        );
        assert!(quote_parameter(Path::new("a\0b")).is_err());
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
