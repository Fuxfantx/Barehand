//! Frameless-window styling for the custom title bar: resize frame, shadow and Windows 11 corners.

use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::size_of_val;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{ERROR_SUCCESS, GetLastError, HWND, LPARAM, LRESULT, POINT, SetLastError, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAK, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{InvalidateRect, ScreenToClient};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, SetFocus, TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent, VK_RBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallWindowProcW, DefWindowProcW, GWL_STYLE, GWLP_WNDPROC, GetClientRect, GetWindowLongPtrW,
    GetWindowThreadProcessId, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTLEFT, HTMAXBUTTON, HTRIGHT,
    HTTOP, HTTOPLEFT, HTTOPRIGHT, IsChild, PostMessageW, SW_MAXIMIZE, SW_RESTORE, SWP_FRAMECHANGED, SWP_NOMOVE,
    SWP_NOSIZE, SWP_NOZORDER, SetWindowLongPtrW, SetWindowPos, ShowWindow, WM_CLOSE, WM_LBUTTONDOWN, WM_MBUTTONDOWN,
    WM_MOUSEMOVE, WM_NCDESTROY, WM_NCHITTEST, WM_NCLBUTTONDBLCLK, WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSELEAVE,
    WM_NCMOUSEMOVE, WM_NCRBUTTONDOWN, WM_NCRBUTTONUP, WM_POINTERDOWN, WM_RBUTTONDOWN, WNDPROC, WS_MAXIMIZEBOX,
    WS_MINIMIZEBOX, WS_SYSMENU, WS_THICKFRAME,
};

const WM_TEXT_DRAG: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;

type PendingDrag = (HWND, Box<dyn FnOnce()>);
type CaptionRect = (i32, i32, i32, i32);

// GWLP_WNDPROC is per HWND and callbacks run on its creating thread. Do not depend
// on the named subclass helpers, which require a common-controls v6 manifest.
thread_local! {
    static PENDING_DRAG: RefCell<Option<PendingDrag>> = const { RefCell::new(None) };
    static ORIGINALS: RefCell<Vec<(HWND, WNDPROC)>> = const { RefCell::new(Vec::new()) };
}

static CAPTION_RECTS: Mutex<Vec<CaptionRect>> = Mutex::new(Vec::new());
static MAXIMIZE_BUTTON: Mutex<Option<CaptionRect>> = Mutex::new(None);
static MAXIMIZE_SNAP_BUTTON: Mutex<Option<CaptionRect>> = Mutex::new(None);
static TITLEBAR_RIGHT_CLICKS: Mutex<Vec<(i32, i32)>> = Mutex::new(Vec::new());
static MAXIMIZE_HOVER: AtomicBool = AtomicBool::new(false);

/// Whether the client-relative point is inside the rectangle.
fn inside(point: POINT, (left, top, right, bottom): CaptionRect) -> bool {
    point.x >= left && point.x < right && point.y >= top && point.y < bottom
}

// As with GET_X_LPARAM/GET_Y_LPARAM, coordinates on monitors left of or above the
// primary monitor are negative. Hit testing must use the event, not a newer cursor sample.
fn screen_point(lparam: LPARAM) -> POINT {
    POINT {
        x: lparam.0 as i16 as i32,
        y: (lparam.0 >> 16) as i16 as i32,
    }
}

fn point_in_maximize(point: POINT) -> bool {
    MAXIMIZE_BUTTON
        .lock()
        .map(|rect| rect.is_some_and(|rect| inside(point, rect)))
        .unwrap_or(false)
}

/// Enter OLE after returning from winit's handler. Its modal loop can then
/// deliver IDropTarget events and WM_PAINT back to the same application.
pub fn post_text_drag(hwnd: isize, start: impl FnOnce() + 'static) -> bool {
    let hwnd = HWND(hwnd as *mut c_void);
    if !ORIGINALS.with_borrow(|entries| entries.iter().any(|(window, _)| *window == hwnd)) {
        return false;
    }
    PENDING_DRAG.with_borrow_mut(|pending| {
        if pending.is_some() || unsafe { PostMessageW(Some(hwnd), WM_TEXT_DRAG, WPARAM(0), LPARAM(0)) }.is_err() {
            return false;
        }
        *pending = Some((hwnd, Box::new(start)));
        true
    })
}

fn take_text_drag(hwnd: HWND) -> Option<Box<dyn FnOnce()>> {
    PENDING_DRAG.with_borrow_mut(|pending| pending.take_if(|(target, _)| *target == hwnd).map(|(_, run)| run))
}

/// Ask a window to close through the standard Windows `WM_CLOSE` route. This is the same request
/// made by Alt+F4, the taskbar, Win+Tab, the title-bar system menu and the native Close button, so
/// every close path reaches winit's single `CloseRequested` gate instead of the app having to
/// duplicate the confirmation policy per chrome button.
pub fn request_close(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    // SAFETY: the caller passes a live top-level HWND; WM_CLOSE changes no pointers or buffers.
    unsafe { PostMessageW(Some(HWND(hwnd as *mut c_void)), WM_CLOSE, WPARAM(0), LPARAM(0)).is_ok() }
}

/// Repaint once when the pointer enters or leaves the maximize button, so the title bar can
/// follow the hover between two frames.
fn set_maximize_hover(hwnd: HWND, hover: bool) {
    if MAXIMIZE_HOVER.swap(hover, Ordering::Relaxed) == hover {
        return;
    }
    if hover {
        // winit tracks client leaves only. Request the matching non-client exit
        // so moving straight from the snap target off the window clears its wash.
        let mut tracking = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_NONCLIENT | TME_LEAVE,
            hwndTrack: hwnd,
            ..Default::default()
        };
        let _ = unsafe { TrackMouseEvent(&mut tracking) };
    }
    // Coalesce WM_PAINT instead of synchronously repainting the whole child tree
    // (which can include a WebView2 controller on another STA) in a mouse handler.
    let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
}

/// Keep a top-level HWND out of the compositor while Win32 changes its show state.
pub fn cloak(hwnd: isize, hidden: bool) -> Result<(), String> {
    let value = windows::core::BOOL::from(hidden);
    // SAFETY: DWM copies this BOOL synchronously and validates the window handle.
    unsafe {
        if !hidden {
            // Present queues work. Let the compositor consume the first swap-chain frame
            // before revealing it. A lost compositor must not leave the window cloaked.
            let _ = windows::Win32::Graphics::Dwm::DwmFlush();
        }
        DwmSetWindowAttribute(
            HWND(hwnd as *mut c_void),
            DWMWA_CLOAK,
            &value as *const _ as *const c_void,
            size_of_val(&value) as u32,
        )
        .map_err(|error| error.to_string())
    }
}

/// Keep a frameless window resizable, snappable and shadowed, with the contemporary rounded corners.
/// The caller must pass the HWND of a live top-level window on this UI thread.
pub fn prepare_frameless(hwnd: isize) -> Result<(), String> {
    // SAFETY: the caller passes a live HWND on this thread; all buffers live for the calls.
    unsafe {
        let handle = HWND(hwnd as *mut c_void);
        // Zero can also be a valid old style. Clear the thread error before each
        // call so a stale error doesn't turn a successful operation into failure.
        SetLastError(ERROR_SUCCESS);
        let style = GetWindowLongPtrW(handle, GWL_STYLE);
        if style == 0 {
            GetLastError().ok().map_err(|error| error.to_string())?;
        }
        let extra = (WS_THICKFRAME.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0 | WS_SYSMENU.0) as isize;
        SetLastError(ERROR_SUCCESS);
        if SetWindowLongPtrW(handle, GWL_STYLE, style | extra) == 0 {
            GetLastError().ok().map_err(|error| error.to_string())?;
        }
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
    let handle = HWND(hwnd as *mut c_void);
    if unsafe { GetWindowThreadProcessId(handle, None) != GetCurrentThreadId() } {
        return Err("The custom title bar needs the window's UI thread.".into());
    }
    if ORIGINALS.with_borrow(|entries| entries.iter().any(|(window, _)| *window == handle)) {
        return Ok(());
    }
    unsafe { SetLastError(ERROR_SUCCESS) };
    let previous = unsafe { SetWindowLongPtrW(handle, GWLP_WNDPROC, barehand_wndproc as *const () as isize) };
    if previous == 0 {
        return Err(format!(
            "Windows could not install the title bar: {}",
            windows_core::Error::from_thread().message()
        ));
    }
    // SAFETY: only pass the previous procedure returned by Windows to CallWindowProcW.
    let previous: WNDPROC = unsafe { std::mem::transmute(previous) };
    ORIGINALS.with_borrow_mut(|entries| entries.push((handle, previous)));
    Ok(())
}

/// Replace the captions/drag strips for the current frame. Coordinates are physical client
/// pixels; the app scales its logical layout before calling this.
pub fn set_caption_rects(rects: impl IntoIterator<Item = (i32, i32, i32, i32)>) {
    if let Ok(mut current) = CAPTION_RECTS.lock() {
        current.clear();
        current.extend(rects);
    }
}

/// The physical client rect of the custom maximize/restore button. Windows uses
/// `HTMAXBUTTON` here to open the Windows 11 snap-layout flyout on hover.
pub fn set_maximize_button_rect(rect: Option<(i32, i32, i32, i32)>) {
    if let Ok(mut current) = MAXIMIZE_BUTTON.lock() {
        *current = rect;
    }
}

/// The upper part of the maximize button that Windows treats as `HTMAXBUTTON` and uses for
/// the snap flyout. The rest stays a normal client button so its lower half remains clickable.
pub fn set_maximize_snap_rect(rect: Option<(i32, i32, i32, i32)>) {
    if let Ok(mut current) = MAXIMIZE_SNAP_BUTTON.lock() {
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
        .lock()
        .map(|mut clicks| std::mem::take(&mut *clicks))
        .unwrap_or_default()
}

unsafe extern "system" fn barehand_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // Release the borrow before any Win32 call that could re-enter this procedure.
    let previous = ORIGINALS.try_with(|entries| {
        let entries = entries.borrow();
        entries.iter().find(|(window, _)| *window == hwnd).map(|entry| entry.1)
    });
    let Ok(Some(original)) = previous else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    match msg {
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_POINTERDOWN => unsafe {
            // A WebView2 child can own keyboard focus while the top-level window is
            // already active. Reclaim it before winit delivers this press to egui.
            if IsChild(hwnd, GetFocus()).as_bool() {
                let _ = SetFocus(Some(hwnd));
            }
        },
        WM_TEXT_DRAG => {
            if let Some(start) = take_text_drag(hwnd) {
                start();
            }
            return LRESULT(0);
        }
        WM_NCDESTROY => {
            drop(take_text_drag(hwnd));
            // Restore the original procedure before tearing down our state: DefWindowProc and
            // window destruction can send re-entrant messages before the HWND stops being a
            // window, and those must still reach winit's procedure rather than skipping it.
            unsafe {
                let original_addr = original.map_or(0, |proc| proc as *const () as isize);
                SetWindowLongPtrW(hwnd, GWLP_WNDPROC, original_addr);
            }
            ORIGINALS.with_borrow_mut(|entries| entries.retain(|(window, _)| *window != hwnd));
            MAXIMIZE_HOVER.store(false, Ordering::Relaxed);
            set_caption_rects(Vec::new());
            set_maximize_button_rect(None);
            set_maximize_snap_rect(None);
            let _ = take_titlebar_right_clicks();
            return unsafe { CallWindowProcW(original, hwnd, msg, wparam, lparam) };
        }
        WM_NCMOUSEMOVE => {
            let mut point = screen_point(lparam);
            if unsafe { ScreenToClient(hwnd, &mut point).as_bool() } {
                set_maximize_hover(hwnd, point_in_maximize(point));
            }
        }
        WM_NCMOUSELEAVE if maximize_button_hovered() => {
            // Leave tracking is one-shot. Once another window (including Snap) owns
            // the pointer there may be no further events here. egui handles client hover.
            set_maximize_hover(hwnd, false);
        }
        WM_MOUSEMOVE => {
            // The maximize button's upper half is HTMAXBUTTON (non-client) and its lower half is
            // client area. Moving between them sends WM_MOUSEMOVE whose lParam is already in
            // client coordinates: keep the wash while still inside the full button rectangle.
            set_maximize_hover(hwnd, point_in_maximize(screen_point(lparam)));
        }
        WM_NCLBUTTONDOWN if wparam.0 == HTMAXBUTTON as usize => {
            let maximized = unsafe { windows::Win32::UI::WindowsAndMessaging::IsZoomed(hwnd) }.as_bool();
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
            let mut point = screen_point(lparam);
            if msg == WM_NCRBUTTONDOWN
                && unsafe { ScreenToClient(hwnd, &mut point).as_bool() }
                && let Ok(mut clicks) = TITLEBAR_RIGHT_CLICKS.lock()
            {
                clicks.push((point.x, point.y));
            }
            return LRESULT(0);
        }
        WM_NCHITTEST => {
            let mut point = screen_point(lparam);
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
                if unsafe { GetClientRect(hwnd, &mut client) }.is_err() {
                    return unsafe { CallWindowProcW(original, hwnd, msg, wparam, lparam) };
                }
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
                .lock()
                .map(|rect| rect.is_some_and(|rect| inside(point, rect)))
                .unwrap_or(false);
            if snap {
                return LRESULT(HTMAXBUTTON as isize);
            }
            let captioned = CAPTION_RECTS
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressing_the_host_reclaims_focus_from_a_nested_browser_child() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, SendMessageW, WS_CHILD, WS_POPUP,
        };
        unsafe {
            let create = |parent: Option<HWND>| {
                CreateWindowExW(
                    Default::default(),
                    windows_core::w!("STATIC"),
                    windows_core::w!(""),
                    if parent.is_none() { WS_POPUP } else { WS_CHILD },
                    0,
                    0,
                    32,
                    32,
                    parent,
                    None,
                    None,
                    None,
                )
                .unwrap()
            };
            let window = create(None);
            install_custom_titlebar(window.0 as isize).unwrap();
            let viewport = create(Some(window));
            let page = create(Some(viewport));
            let _ = SetFocus(Some(page));
            assert_eq!(GetFocus(), page);
            SendMessageW(window, WM_MOUSEMOVE, None, None);
            assert_eq!(GetFocus(), page);
            SendMessageW(window, WM_LBUTTONDOWN, None, None);
            assert_eq!(GetFocus(), window);
            DestroyWindow(window).unwrap();
        }
    }

    #[test]
    fn titlebar_subclass_is_per_window_and_survives_recreation() {
        use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, HWND_MESSAGE};

        // A hidden, message-only control never takes focus or appears on the desktop.
        for _ in 0..2 {
            unsafe {
                let window = CreateWindowExW(
                    Default::default(),
                    windows_core::w!("STATIC"),
                    windows_core::w!(""),
                    Default::default(),
                    0,
                    0,
                    0,
                    0,
                    Some(HWND_MESSAGE),
                    None,
                    None,
                    None,
                )
                .unwrap();
                install_custom_titlebar(window.0 as isize).unwrap();
                install_custom_titlebar(window.0 as isize).unwrap();
                assert_eq!(
                    GetWindowLongPtrW(window, GWLP_WNDPROC),
                    barehand_wndproc as *const () as isize
                );
                assert_eq!(ORIGINALS.with_borrow(Vec::len), 1);
                DestroyWindow(window).unwrap();
                assert!(ORIGINALS.with_borrow(Vec::is_empty));
            }
        }
    }

    #[test]
    fn native_drag_starts_once_outside_the_frame_and_not_after_destroy() {
        use std::cell::Cell;
        use std::rc::Rc;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, MSG, PM_REMOVE, PeekMessageW,
        };

        let called = Rc::new(Cell::new(false));
        unsafe {
            let window = CreateWindowExW(
                Default::default(),
                windows_core::w!("STATIC"),
                None,
                Default::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
            .unwrap();
            let id = window.0 as isize;
            install_custom_titlebar(id).unwrap();
            let started = called.clone();
            assert!(post_text_drag(id, move || started.set(true)));
            assert!(!post_text_drag(id, || {}));
            assert!(!called.get());
            let mut message = MSG::default();
            assert!(PeekMessageW(&mut message, Some(window), WM_TEXT_DRAG, WM_TEXT_DRAG, PM_REMOVE).as_bool());
            DispatchMessageW(&message);
            assert!(called.get());
            assert!(post_text_drag(id, || {}));
            DestroyWindow(window).unwrap();
            assert!(take_text_drag(window).is_none());
        }
    }

    #[test]
    fn nonclient_events_keep_signed_virtual_desktop_coordinates() {
        for (x, y) in [(-1920i16, 0i16), (200, -900), (i16::MIN, i16::MAX), (-1, -1)] {
            let point = screen_point(LPARAM((x as u16 as isize) | ((y as u16 as isize) << 16)));
            assert_eq!((point.x, point.y), (x as i32, y as i32));
        }
    }

    #[test]
    fn nc_destroy_restores_the_base_procedure_before_forwarding() {
        use std::sync::atomic::{AtomicIsize, Ordering};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, HWND_MESSAGE, RegisterClassW, WM_NCDESTROY, WNDCLASSW,
        };

        static SEEN_DURING_NC_DESTROY: AtomicIsize = AtomicIsize::new(0);
        unsafe extern "system" fn base_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
            if msg == WM_NCDESTROY {
                SEEN_DURING_NC_DESTROY.store(unsafe { GetWindowLongPtrW(hwnd, GWLP_WNDPROC) }, Ordering::Relaxed);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        let class_name = windows_core::w!("BarehandWndprocRestoreTest");
        let class = WNDCLASSW {
            lpfnWndProc: Some(base_proc),
            lpszClassName: class_name,
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&class);
            let window = CreateWindowExW(
                Default::default(),
                class_name,
                windows_core::w!(""),
                Default::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
            .unwrap();
            let base = GetWindowLongPtrW(window, GWLP_WNDPROC);
            install_custom_titlebar(window.0 as isize).unwrap();
            assert_ne!(GetWindowLongPtrW(window, GWLP_WNDPROC), base);
            SEEN_DURING_NC_DESTROY.store(0, Ordering::Relaxed);
            DestroyWindow(window).unwrap();
            assert_eq!(SEEN_DURING_NC_DESTROY.load(Ordering::Relaxed), base);
            assert_eq!(GetWindowLongPtrW(window, GWLP_WNDPROC), 0); // HWND is gone
            assert!(ORIGINALS.with_borrow(Vec::is_empty));
        }
    }
}
