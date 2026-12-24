//! Frameless-window styling for the custom title bar: resize frame, shadow and Windows 11 corners.

use std::ffi::c_void;
use std::mem::size_of_val;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    RDW_ALLCHILDREN, RDW_INVALIDATE, RDW_UPDATENOW, RedrawWindow, ScreenToClient,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, GWL_STYLE, GWLP_WNDPROC, GetClientRect, GetCursorPos,
    GetWindowLongPtrW, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT,
    HTCAPTION, HTCLIENT, HTLEFT, HTMAXBUTTON, HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT,
    PostMessageW, SetWindowLongPtrW, SetWindowPos, ShowWindow, SW_MAXIMIZE, SW_RESTORE, WNDPROC,
    WM_CLOSE, WM_NCHITTEST, WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP,
    WM_NCMOUSELEAVE, WM_NCMOUSEMOVE, WM_NCRBUTTONDOWN, WM_NCRBUTTONUP, WS_MAXIMIZEBOX,
    WS_MINIMIZEBOX,
    WS_SYSMENU, WS_THICKFRAME, SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_RBUTTON};
use windows::Win32::UI::Input::KeyboardAndMouse::GetKeyState;

type CaptionRect = (i32, i32, i32, i32);

static ORIGINAL_WNDPROC: AtomicIsize = AtomicIsize::new(0);
static CAPTION_RECTS: OnceLock<Mutex<Vec<CaptionRect>>> = OnceLock::new();
static MAXIMIZE_BUTTON: OnceLock<Mutex<Option<CaptionRect>>> = OnceLock::new();
static MAXIMIZE_SNAP_BUTTON: OnceLock<Mutex<Option<CaptionRect>>> = OnceLock::new();
static TITLEBAR_RIGHT_CLICKS: OnceLock<Mutex<Vec<(i32, i32)>>> = OnceLock::new();
static MAXIMIZE_HOVER: AtomicBool = AtomicBool::new(false);

fn cursor_over_maximize(hwnd: HWND) -> bool {
    // SAFETY: the caller passes a live top-level HWND on its UI thread.
    unsafe {
        let mut point = POINT::default();
        if GetCursorPos(&mut point).is_err() || !ScreenToClient(hwnd, &mut point).as_bool() {
            return false;
        }
        MAXIMIZE_BUTTON
            .get_or_init(|| Mutex::new(None))
            .lock()
            .map(|rect| rect.is_some_and(|rect| point_in_maximize_rect(point, rect)))
            .unwrap_or(false)
    }
}

/// Whether the client-relative point is inside the rectangle.
fn inside(point: POINT, (left, top, right, bottom): CaptionRect) -> bool {
    point.x >= left && point.x < right && point.y >= top && point.y < bottom
}

fn point_in_maximize_rect(point: POINT, rect: CaptionRect) -> bool {
    inside(point, rect)
}

/// The upper part of the maximize button, where Windows opens its snap flyout.
fn point_in_maximize(point: POINT) -> bool {
    MAXIMIZE_BUTTON
        .get_or_init(|| Mutex::new(None))
        .lock()
        .map(|rect| rect.is_some_and(|rect| inside(point, rect)))
        .unwrap_or(false)
}

/// Ask a window to close through the standard Windows `WM_CLOSE` route. This is the same request
/// made by Alt+F4, the taskbar, Win+Tab, the title-bar system menu and the native Close button, so
/// every close path reaches winit's single `CloseRequested` gate instead of the app having to
/// duplicate the confirmation policy per chrome button.
pub fn request_close(hwnd: isize) -> bool {
    // SAFETY: the caller passes a live top-level HWND; WM_CLOSE changes no pointers or buffers.
    unsafe {
        PostMessageW(
            Some(HWND(hwnd as *mut c_void)),
            WM_CLOSE,
            WPARAM(0),
            LPARAM(0),
        )
        .is_ok()
    }
}

/// Repaint once when the pointer enters or leaves the maximize button, so the title bar can
/// follow the hover between two frames.
fn set_maximize_hover(hwnd: HWND, hover: bool) {
    if MAXIMIZE_HOVER.swap(hover, Ordering::Relaxed) == hover {
        return;
    }
    // SAFETY: the caller passes its live window; the repaint uses no pointer outputs.
    unsafe {
        let _ = RedrawWindow(
            Some(hwnd),
            None,
            None,
            RDW_INVALIDATE | RDW_UPDATENOW | RDW_ALLCHILDREN,
        );
    }
}

/// Keep a frameless window resizable, snappable and shadowed, with the contemporary rounded corners.
/// The caller must pass the HWND of a live top-level window on this UI thread.
pub fn prepare_frameless(hwnd: isize) -> Result<(), String> {
    // SAFETY: the caller passes a live HWND on this thread; all buffers live for the calls.
    unsafe {
        let handle = HWND(hwnd as *mut c_void);
        let style = GetWindowLongPtrW(handle, GWL_STYLE);
        let extra = (WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0 | WS_SYSMENU.0) as isize;
        SetWindowLongPtrW(handle, GWL_STYLE, style | extra);
        SetWindowPos(
            handle,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
        )
        .map_err(|error| error.to_string())?;
        let preference = DWMWCP_ROUND;
        DwmSetWindowAttribute(
            handle,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &preference as *const _ as *const c_void,
            size_of_val(&preference) as u32,
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Keep the window a normal titled window for Windows (snap, shake, native resize/move) while
/// the client area draws its own title bar. Only the explicit title-bar blanks are `HTCAPTION`;
/// everything else stays client area.
pub fn install_custom_titlebar(hwnd: isize) -> Result<(), String> {
    // SAFETY: the caller passes a live top-level HWND on its UI thread.
    unsafe {
        if ORIGINAL_WNDPROC.load(Ordering::Relaxed) != 0 {
            return Ok(());
        }
        let handle = HWND(hwnd as *mut c_void);
        let original = GetWindowLongPtrW(handle, GWLP_WNDPROC);
        ORIGINAL_WNDPROC.store(original, Ordering::Relaxed);
        SetWindowLongPtrW(
            handle,
            GWLP_WNDPROC,
            barehand_wndproc as *const () as isize,
        );
    }
    Ok(())
}

/// Replace the captions/drag strips for the current frame. Coordinates are physical client
/// pixels; the app scales its logical layout before calling this.
pub fn set_caption_rects(rects: Vec<(i32, i32, i32, i32)>) {
    if let Ok(mut current) = CAPTION_RECTS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
    {
        *current = rects;
    }
}

/// The physical client rect of the custom maximize/restore button. Windows uses
/// `HTMAXBUTTON` here to open the Windows 11 snap-layout flyout on hover.
pub fn set_maximize_button_rect(rect: Option<(i32, i32, i32, i32)>) {
    if let Ok(mut current) = MAXIMIZE_BUTTON
        .get_or_init(|| Mutex::new(None))
        .lock()
    {
        *current = rect;
    }
}

/// The upper part of the maximize button that Windows treats as `HTMAXBUTTON` and uses for
/// the snap flyout. The rest stays a normal client button so its lower half remains clickable.
pub fn set_maximize_snap_rect(rect: Option<(i32, i32, i32, i32)>) {
    if let Ok(mut current) = MAXIMIZE_SNAP_BUTTON
        .get_or_init(|| Mutex::new(None))
        .lock()
    {
        *current = rect;
    }
}

/// True while the pointer is over the custom maximize button. Because that button is
/// returned as `HTMAXBUTTON`, egui does not receive pointer moves over it; the window
/// procedure tracks them and invalidates the client for repaint.
pub fn maximize_button_hovered() -> bool {
    MAXIMIZE_HOVER.load(Ordering::Relaxed)
}

/// Right clicks that landed on the native caption, in physical client pixels. The app turns
/// them into its own title-bar menu; relying on a replayed client message would lose the
/// pointer position that egui needs to place the menu.
pub fn take_titlebar_right_clicks() -> Vec<(i32, i32)> {
    TITLEBAR_RIGHT_CLICKS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .map(|mut clicks| std::mem::take(&mut *clicks))
        .unwrap_or_default()
}

/// Physical client-relative cursor position at the time of a drop.
pub fn client_cursor_position(hwnd: isize) -> Option<(f32, f32)> {
    // SAFETY: the caller passes a live HWND on the UI thread.
    unsafe {
        let handle = HWND(hwnd as *mut c_void);
        let mut point = POINT::default();
        GetCursorPos(&mut point).ok()?;
        if ScreenToClient(handle, &mut point).as_bool() {
            Some((point.x as f32, point.y as f32))
        } else {
            None
        }
    }
}

unsafe extern "system" fn barehand_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let original = ORIGINAL_WNDPROC.load(Ordering::Relaxed);
    if original == 0 {
        // SAFETY: forwarded from the original window procedure.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // SAFETY: the stored value came from `GetWindowLongPtrW(GWLP_WNDPROC)`.
    let original: WNDPROC = unsafe { std::mem::transmute(original) };

    match msg {
        WM_NCMOUSEMOVE => {
            let mut point = POINT {
                x: (lparam.0 as i32) & 0xffff,
                y: ((lparam.0 as i32) >> 16) & 0xffff,
            };
            if unsafe { ScreenToClient(hwnd, &mut point).as_bool() } {
                set_maximize_hover(hwnd, point_in_maximize(point));
            }
        }
        WM_NCMOUSELEAVE => {
            // When the snap flyout opens it can sit over the lower part of the maximize
            // button and take the pointer away from this window. Keep the button's rounded
            // hover wash while the cursor is still inside the button's rectangle.
            set_maximize_hover(hwnd, cursor_over_maximize(hwnd));
        }
        WM_NCLBUTTONDOWN if wparam.0 == HTMAXBUTTON as usize => {
            let maximized =
                unsafe { windows::Win32::UI::WindowsAndMessaging::IsZoomed(hwnd) }.as_bool();
            // SAFETY: `hwnd` is a live top-level window; the maximize/restore command is the
            // same one Windows would apply to a native caption button.
            unsafe {
                let _ = ShowWindow(hwnd, if maximized { SW_RESTORE } else { SW_MAXIMIZE });
            }
            return LRESULT(0);
        }
        WM_NCLBUTTONUP | WM_NCLBUTTONDBLCLK if wparam.0 == HTMAXBUTTON as usize => {
            // The down event already toggled. Swallow the matching up/double-click so the
            // default caption button logic cannot toggle a second time.
            return LRESULT(0);
        }
        // A right click that Windows routed to a native caption is recorded for the app's
        // title-bar menu instead of opening the (unavailable) native system menu. Keeping the
        // client position here is what lets the menu open exactly where the pointer is.
        WM_NCRBUTTONDOWN | WM_NCRBUTTONUP => {
            let mut point = POINT {
                x: (lparam.0 as i32) & 0xffff,
                y: ((lparam.0 as i32) >> 16) & 0xffff,
            };
            if msg == WM_NCRBUTTONDOWN
                && unsafe { ScreenToClient(hwnd, &mut point).as_bool() }
                && let Ok(mut clicks) = TITLEBAR_RIGHT_CLICKS
                    .get_or_init(|| Mutex::new(Vec::new()))
                    .lock()
            {
                clicks.push((point.x, point.y));
            }
            return LRESULT(0);
        }
        WM_NCHITTEST => {
            let mut point = POINT::default();
            let _ = unsafe { GetCursorPos(&mut point) };
            let ok = unsafe { ScreenToClient(hwnd, &mut point).as_bool() };
            if !ok {
                return LRESULT(HTCLIENT as isize);
            }
            // Right clicks stay client-side so the app's own header menu owns them; the native
            // system menu would otherwise appear before egui sees the button.
            if unsafe { GetKeyState(VK_RBUTTON.0 as i32) } < 0 {
                return LRESULT(HTCLIENT as isize);
            }
            let maximized = unsafe { windows::Win32::UI::WindowsAndMessaging::IsZoomed(hwnd) }.as_bool();
            if !maximized {
                let mut client = windows::Win32::Foundation::RECT::default();
                let _ = unsafe { GetClientRect(hwnd, &mut client) };
                const BORDER: i32 = 7;
                let left = point.x < BORDER;
                let right = point.x >= client.right - BORDER;
                let top = point.y < BORDER;
                let bottom = point.y >= client.bottom - BORDER;
                let result = match (left, right, top, bottom) {
                    (true, _, true, _) => HTTOPLEFT,
                    (_, true, true, _) => HTTOPRIGHT,
                    (true, _, _, true) => HTBOTTOMLEFT,
                    (_, true, _, true) => HTBOTTOMRIGHT,
                    (true, _, _, _) => HTLEFT,
                    (_, true, _, _) => HTRIGHT,
                    (_, _, true, _) => HTTOP,
                    (_, _, _, true) => HTBOTTOM,
                    _ => HTCLIENT,
                };
                if result != HTCLIENT {
                    return LRESULT(result as isize);
                }
            }
            let snap = MAXIMIZE_SNAP_BUTTON
                .get_or_init(|| Mutex::new(None))
                .lock()
                .map(|rect| rect.is_some_and(|rect| inside(point, rect)))
                .unwrap_or(false);
            if snap {
                return LRESULT(HTMAXBUTTON as isize);
            }
            let captioned = CAPTION_RECTS
                .get_or_init(|| Mutex::new(Vec::new()))
                .lock()
                .map(|rects| rects.iter().any(|rect| inside(point, *rect)))
                .unwrap_or(false);
            return LRESULT(if captioned {
                HTCAPTION as isize
            } else {
                HTCLIENT as isize
            });
        }
        _ => {}
    }
    // SAFETY: forwarding every other message preserves winit's own window procedure.
    unsafe { CallWindowProcW(original, hwnd, msg, wparam, lparam) }
}
