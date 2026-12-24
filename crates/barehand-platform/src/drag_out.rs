//! OLE text drag source: drag selected text out of the app.
//!
//! `DoDragDrop` runs OLE's modal drag loop on the calling thread and blocks until the user
//! drops the text on another window or cancels. The payload is a single `CF_UNICODETEXT`
//! item in an `HGLOBAL`, the format every Windows text editor understands.

use std::mem::{ManuallyDrop, size_of};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use windows::Win32::Foundation::{
    COLORREF, DATA_S_SAMEFORMATETC, DV_E_FORMATETC, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY,
    GlobalFree, HGLOBAL, HWND, POINT, RECT as BaseRect, S_FALSE, S_OK, SIZE, WPARAM, LPARAM,
    LRESULT, HINSTANCE,
};
use windows::Win32::System::Com::{
    DATADIR_GET, DVASPECT_CONTENT, FORMATETC,
    IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumFORMATETC_Impl,
    IEnumSTATDATA, IStream, STGMEDIUM, STGMEDIUM_0, TYMED_GDI, TYMED_HGLOBAL,
    TYMED_ISTREAM, TYMED_MFPICT,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{
    CF_UNICODETEXT, CLIPBOARD_FORMAT, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_MOVE, DROPEFFECT_NONE,
    DoDragDrop, IDropSource, IDropSource_Impl, OleDuplicateData, OleInitialize,
    OleUninitialize, ReleaseStgMedium,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::System::Memory::GLOBAL_ALLOC_FLAGS;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateCompatibleDC, CreatePen, CreateSolidBrush,
    DEFAULT_GUI_FONT, DeleteDC, DeleteObject, DrawTextW, FillRect, GetDC, GetStockObject,
    BitBlt, HBITMAP, HDC, NULL_BRUSH, NULL_PEN, PS_SOLID, ReleaseDC, RoundRect, SRCCOPY, UpdateWindow,
    BeginPaint, EndPaint, PAINTSTRUCT,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows::Win32::UI::Shell::SHDRAGIMAGE;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetWindowLongPtrW, LWA_COLORKEY, MSG, PM_REMOVE,
    PeekMessageW, PostQuitMessage,
    RegisterClassW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOSIZE, SetLayeredWindowAttributes,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, WM_DESTROY,
    WM_PAINT, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP, GWLP_USERDATA, HWND_TOPMOST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::core::{BOOL, HRESULT, Result as WinResult, implement};

/// `DRAGDROP_S_DROP`, `DRAGDROP_S_CANCEL` and `DRAGDROP_S_USEDEFAULTCURSORS` are not generated
/// by the `windows` crate's metadata, so they are declared here. All three are success
/// `HRESULT`s (`0x00040100`, `0x00040101`, `0x00040102`).
const DRAGDROP_S_DROP: HRESULT = HRESULT(0x0004_0100);
const DRAGDROP_S_CANCEL: HRESULT = HRESULT(0x0004_0101);
const DRAGDROP_S_USEDEFAULTCURSORS: HRESULT = HRESULT(0x0004_0102);

fn drag_log(line: std::fmt::Arguments<'_>) {
    if std::env::var_os("BAREHAND_SELECTION_LOG").is_none() {
        return;
    }
    use std::io::Write as _;
    let path = std::env::temp_dir().join("barehand-selection.log");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

/// Drag `text` out of the app as Unicode text.
///
/// This calls `DoDragDrop`, which runs OLE's modal drag loop, so it blocks the calling thread
/// until the user drops the text on a target or cancels with Escape or by releasing the left
/// button outside a target. It must be called on the UI thread, with a message queue, and
/// briefly takes a single-threaded COM apartment for the drag. A cancelled drag is not an
/// error: the text simply was not dropped anywhere.
/// Colors the drag card uses so its native copy matches the in-window egui ghost.
#[derive(Clone, Copy, Debug)]
pub struct DragStyle {
    pub raised: u32,
    pub ink: u32,
    pub hair: u32,
    pub violet: u32,
}

/// Collapse line breaks without changing the visible spacing of the selection.
pub fn preview_text(text: &str) -> String {
    text.lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_owned()
}

impl Default for DragStyle {
    fn default() -> Self {
        Self {
            raised: 0x1C_18_18,
            ink: 0xED_ED_EF,
            hair: 0x2D_27_27,
            violet: 0xA4_8B_FF,
        }
    }
}

fn color_ref(rgb: u32) -> COLORREF {
    // COLORREF stores 0x00BBGGRR.
    COLORREF(
        ((rgb >> 16) & 0xFF) | (rgb & 0x0000_FF00) | ((rgb & 0xFF) << 16),
    )
}

pub fn drag_text(
    text: String,
    preview: String,
    style: DragStyle,
) -> Result<(), String> {
    if text.is_empty() {
        return Err("There is no selected text to drag.".to_owned());
    }
    drag_log(format_args!("[ole] start chars={}", text.chars().count()));
    drag_log(format_args!(
        "[ole] style raised={:#06x} ink={:#06x} hair={:#06x} violet={:#06x}",
        style.raised, style.ink, style.hair, style.violet
    ));

    // SAFETY: `drag_text` runs on the UI thread. OleInitialize enables OLE drag and drop and
    // selects the single-threaded apartment; every successful call (including S_FALSE, when the
    // thread is already initialized) is balanced by `OleSession`'s Drop impl.
    unsafe { OleInitialize(None) }
        .map_err(|error| format!("Text drag and drop needs a single-threaded COM apartment: {error}"))?;
    let _ole = OleSession;

    // The ghost lives in its own layered window so it keeps following the pointer while the UI
    // thread is inside OLE's modal loop. It replaces OLE's drag image, keeping one consistent
    // card inside and outside the window.
    let _ghost = GhostWindow::start(&preview, style);
    let data_object: IDataObject = TextDataObject {
        text,
        drag_data: Mutex::new(Vec::new()),
    }
    .into();
    let drop_source: IDropSource = TextDropSource.into();
    let mut effect = DROPEFFECT_NONE;

    // SAFETY: both COM objects are alive for the duration of the call, the out-parameter is a
    // valid stack slot, and DoDragDrop is called on the OLE-initialized UI thread, where it
    // pumps its own message loop until the drag ends.
    let outcome = unsafe {
        DoDragDrop(
            &data_object,
            &drop_source,
            DROPEFFECT_COPY | DROPEFFECT_MOVE,
            &mut effect,
        )
    };
    drag_log(format_args!("[ole] outcome={outcome:?} effect={effect:?}"));

    // DRAGDROP_S_DROP and DRAGDROP_S_CANCEL are both success codes; any failure is reported.
    if outcome.is_ok() {
        Ok(())
    } else {
        Err(format!("Windows could not drag the text: {}", outcome.message()))
    }
}

struct DragImage {
    screen: HDC,
    memory: HDC,
    bitmap: HBITMAP,
    old_bitmap: windows::Win32::Graphics::Gdi::HGDIOBJ,
    image: SHDRAGIMAGE,
}

impl DragImage {
    fn new(preview: &str, style: DragStyle) -> Option<Self> {
        let scale = unsafe { GetDpiForSystem() } as f32 / 96.0;
        if preview.is_empty() {
            return None;
        }
        let text_units =
            (preview.chars().count() as f32 * 7.5 + 39.0).clamp(72.0, 280.0);
        let card_w = (text_units * scale) as i32;
        let card_h = (32.0 * scale) as i32;
        let offset_x = (14.0 * scale) as i32;
        let offset_y = (18.0 * scale) as i32;
        let image_w = card_w + offset_x + (8.0 * scale) as i32;
        let image_h = card_h + offset_y + (8.0 * scale) as i32;
        let radius = (8.0f32 * scale).round() as i32;

        // SAFETY: GDI handles are created and released symmetrically below; the image is only
        // used while its memory DC and bitmap are alive.
        unsafe {
            let screen = GetDC(None);
            let memory = CreateCompatibleDC(Some(screen));
            let bitmap = CreateCompatibleBitmap(screen, image_w, image_h);
            let old_bitmap = SelectObject(memory, bitmap.into());
            let key = COLORREF(0x00FF_00FF);
            let background = CreateSolidBrush(key);
            let full = BaseRect {
                left: 0,
                top: 0,
                right: image_w,
                bottom: image_h,
            };
            FillRect(memory, &full, background);
            let card_left = offset_x;
            let card_top = offset_y;
            let card_right = card_left + card_w;
            let card_bottom = card_top + card_h;
            let fill = CreateSolidBrush(color_ref(style.raised));
            let border = CreatePen(PS_SOLID, 1, color_ref(style.hair));
            SelectObject(memory, border.into());
            SelectObject(memory, fill.into());
            let _ = RoundRect(
                memory,
                card_left,
                card_top,
                card_right,
                card_bottom,
                radius,
                radius,
            );
            SelectObject(memory, GetStockObject(NULL_PEN));
            let grip = CreateSolidBrush(color_ref(style.violet));
            let grip_rect = BaseRect {
                left: card_left + (10.0 * scale) as i32,
                top: card_top + (12.0 * scale) as i32,
                right: card_left + (12.0 * scale) as i32,
                bottom: card_top + (20.0 * scale) as i32,
            };
            FillRect(memory, &grip_rect, grip);
            SelectObject(memory, GetStockObject(DEFAULT_GUI_FONT));
            SetBkMode(memory, TRANSPARENT);
            SetTextColor(memory, color_ref(style.ink));
            let mut text_rect = BaseRect {
                left: card_left + (29.0 * scale) as i32,
                top: card_top,
                right: card_right - (10.0 * scale) as i32,
                bottom: card_bottom,
            };
            let mut units: Vec<u16> = preview.encode_utf16().collect();
            DrawTextW(
                memory,
                &mut units,
                &mut text_rect,
                windows::Win32::Graphics::Gdi::DT_SINGLELINE
                    | windows::Win32::Graphics::Gdi::DT_VCENTER
                    | windows::Win32::Graphics::Gdi::DT_END_ELLIPSIS,
            );
            SelectObject(memory, GetStockObject(NULL_BRUSH));
            let _ = DeleteObject(background.into());
            let _ = DeleteObject(fill.into());
            let _ = DeleteObject(border.into());
            let _ = DeleteObject(grip.into());
            // The shell drag-image manager reads the bitmap through GDI; a bitmap that is
            // still selected into our memory DC is not a valid drag source.
            SelectObject(memory, old_bitmap);
            Some(Self {
                screen,
                memory,
                bitmap,
                old_bitmap,
                image: SHDRAGIMAGE {
                    sizeDragImage: SIZE {
                        cx: image_w,
                        cy: image_h,
                    },
                    ptOffset: POINT {
                        x: offset_x,
                        y: offset_y,
                    },
                    hbmpDragImage: bitmap,
                    crColorKey: key,
                },
            })
        }
    }
}

impl Drop for DragImage {
    fn drop(&mut self) {
        // SAFETY: every handle was created by `DragImage::new` on this thread.
        unsafe {
            SelectObject(self.memory, self.old_bitmap);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.memory);
            ReleaseDC(None, self.screen);
        }
    }
}

/// The drag card shown while the pointer moves over any window.
///
/// It is a layered, click-through top-level window owned by a separate thread. OLE's modal loop
/// blocks the UI thread, so an egui overlay could not follow the pointer once the drag started.
struct GhostWindow {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct GhostPaint {
    memory: HDC,
    width: i32,
    height: i32,
}

impl GhostWindow {
    fn start(preview: &str, style: DragStyle) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let preview = preview.to_owned();
        let thread = std::thread::Builder::new()
            .name("barehand-drag-ghost".to_owned())
            .spawn(move || ghost_thread(&preview, style, &thread_stop))
            .ok();
        if thread.is_none() {
            drag_log(format_args!("[ghost] thread could not start"));
        }
        Self { stop, thread }
    }
}

impl Drop for GhostWindow {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn ghost_thread(preview: &str, style: DragStyle, stop: &AtomicBool) {
    let Some(image) = DragImage::new(preview, style) else {
        return;
    };
    let size = image.image.sizeDragImage;
    let offset = image.image.ptOffset;
    let memory = unsafe { CreateCompatibleDC(None) };
    let old = unsafe { SelectObject(memory, image.bitmap.into()) };
    let paint = GhostPaint {
        memory,
        width: size.cx,
        height: size.cy,
    };

    let instance = HINSTANCE(unsafe { GetModuleHandleW(None) }.unwrap_or_default().0);
    let class_name = windows::core::w!("BarehandDragGhost");
    let class = WNDCLASSW {
        lpfnWndProc: Some(ghost_window_proc),
        hInstance: instance,
        lpszClassName: class_name,
        ..Default::default()
    };
    unsafe {
        RegisterClassW(&class);
    }
    let mut cursor = POINT::default();
    unsafe { GetCursorPos(&mut cursor) }.ok();
    let ex_style = WS_EX_LAYERED
        | WS_EX_TRANSPARENT
        | WS_EX_NOACTIVATE
        | WS_EX_TOOLWINDOW
        | WS_EX_TOPMOST;
    let Ok(window) = (unsafe {
        CreateWindowExW(
            ex_style,
            class_name,
            windows::core::w!("Barehand Drag Ghost"),
            WS_POPUP,
            cursor.x - offset.x,
            cursor.y - offset.y,
            size.cx,
            size.cy,
            None,
            None,
            Some(instance),
            None,
        )
    }) else {
        unsafe {
            SelectObject(memory, old);
            let _ = DeleteDC(memory);
        }
        return;
    };
    unsafe {
        SetWindowLongPtrW(window, GWLP_USERDATA, &paint as *const GhostPaint as isize);
        let _ = SetLayeredWindowAttributes(window, COLORREF(0x00FF_00FF), 0, LWA_COLORKEY);
        let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        let _ = UpdateWindow(window);
    }
    drag_log(format_args!("[ghost] shown {}x{}", size.cx, size.cy));

    let mut message = MSG::default();
    while !stop.load(Ordering::Relaxed) {
        unsafe {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            if GetCursorPos(&mut cursor).is_ok() {
                let _ = SetWindowPos(
                    window,
                    Some(HWND_TOPMOST),
                    cursor.x - offset.x,
                    cursor.y - offset.y,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(8));
    }
    unsafe {
        let _ = DestroyWindow(window);
        SelectObject(memory, old);
        let _ = DeleteDC(memory);
    }
    // The shared bitmap belongs to `image`; both are released together here.
    drop(image);
    drag_log(format_args!("[ghost] closed"));
}

unsafe extern "system" fn ghost_window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_PAINT => {
            let paint =
                unsafe { GetWindowLongPtrW(window, GWLP_USERDATA) } as *const GhostPaint;
            let mut state = PAINTSTRUCT::default();
            let device = unsafe { BeginPaint(window, &mut state) };
            if !paint.is_null() {
                let paint = unsafe { &*paint };
                unsafe {
                    let _ = BitBlt(
                        device,
                        0,
                        0,
                        paint.width,
                        paint.height,
                        Some(paint.memory),
                        0,
                        0,
                        SRCCOPY,
                    );
                }
            }
            unsafe {
                let _ = EndPaint(window, &state);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_image_is_a_visible_card_bitmap() {
        let image = DragImage::new("alpha beta gamma delta", DragStyle::default())
            .expect("drag image");
        assert!(image.image.sizeDragImage.cx > 100);
        assert!(image.image.sizeDragImage.cy > 30);
        assert_eq!(image.image.crColorKey.0, 0x00FF_00FF);
    }

}

/// Balances the `OleInitialize` in `drag_text`, including on early returns and panics.
struct OleSession;

impl Drop for OleSession {
    fn drop(&mut self) {
        // SAFETY: an OleSession exists only after a successful OleInitialize on this thread,
        // and it is dropped after the COM objects created for the drag.
        unsafe { OleUninitialize() };
    }
}

/// The single presentation this data object offers: content as Unicode text in an HGLOBAL.
fn text_format() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_UNICODETEXT.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

fn is_text_format(format: &FORMATETC) -> bool {
    format.cfFormat == CF_UNICODETEXT.0
        && format.dwAspect == DVASPECT_CONTENT.0
        && (format.tymed & (TYMED_HGLOBAL.0 as u32)) != 0
}

/// Copy `text` into a null-terminated UTF-16 `HGLOBAL`. On success the handle is owned by the
/// caller, which hands it to OLE inside the `STGMEDIUM`; OLE's `ReleaseStgMedium` frees it.
fn allocate_text(text: &str) -> WinResult<HGLOBAL> {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);
    let size = units.len() * size_of::<u16>();

    // SAFETY: `size` is the exact byte length needed for the UTF-16 string, and `GMEM_MOVEABLE`
    // memory may be handed to OLE as an HGLOBAL medium.
    let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, size) }?;
    // SAFETY: `memory` is a live HGLOBAL returned by GlobalAlloc above.
    let pointer = unsafe { GlobalLock(memory) };
    if pointer.is_null() {
        // SAFETY: freeing our allocation after a lock failure; the handle is not shared yet.
        let _ = unsafe { GlobalFree(Some(memory)) };
        return Err(E_OUTOFMEMORY.into());
    }

    // SAFETY: GlobalLock returned a non-null pointer to at least `size` writable bytes, which
    // matches the UTF-16 units copied into it.
    unsafe {
        std::slice::from_raw_parts_mut(pointer.cast::<u16>(), units.len()).copy_from_slice(&units);
        // GlobalUnlock reports FALSE when the lock count reaches zero, which is success here.
        let _ = GlobalUnlock(memory);
    }
    Ok(memory)
}

/// The `IDataObject` side of the drag: one `CF_UNICODETEXT` item, produced on demand.
#[implement(IDataObject)]
struct TextDataObject {
    text: String,
    /// Formats written by the shell drag-image manager (including its private clipboard
    /// format). It reads them back during the drag, so a text-only data object is not enough.
    drag_data: Mutex<Vec<StoredMedium>>,
}

enum StoredMedium {
    Handle {
        cf_format: u16,
        tymed: u32,
        handle: isize,
    },
    Stream {
        cf_format: u16,
        stream: IStream,
    },
}

impl StoredMedium {
    fn cf_format(&self) -> u16 {
        match self {
            Self::Handle { cf_format, .. } | Self::Stream { cf_format, .. } => *cf_format,
        }
    }
}

fn free_medium(medium: StoredMedium) {
    let StoredMedium::Handle {
        tymed, handle, ..
    } = medium
    else {
        return;
    };
    // SAFETY: the stored handle is either an HGLOBAL or a GDI bitmap that this data object owns.
    unsafe {
        if tymed & (TYMED_GDI.0 as u32) != 0 {
            let _ = DeleteObject(
                windows::Win32::Graphics::Gdi::HBITMAP(handle as *mut _).into(),
            );
        } else if tymed & (TYMED_HGLOBAL.0 as u32) != 0
            || tymed & (TYMED_MFPICT.0 as u32) != 0
        {
            let _ = GlobalFree(Some(windows::Win32::Foundation::HGLOBAL(
                handle as *mut _,
            )));
        }
    }
}

impl IDataObject_Impl for TextDataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> WinResult<STGMEDIUM> {
        if pformatetcin.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: OLE passes a valid FORMATETC for this call; it is only read here.
        let format = unsafe { *pformatetcin };
        drag_log(format_args!("[ole] GetData fmt={}", format.cfFormat));
        if is_text_format(&format) {
            let memory = allocate_text(&self.text)?;
            return Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: memory },
                // No owner object needs to run when OLE releases the medium.
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        let data = self.drag_data.lock().ok().ok_or(DV_E_FORMATETC)?;
        let Some(stored) = data
            .iter()
            .find(|medium| medium.cf_format() == format.cfFormat)
        else {
            return Err(DV_E_FORMATETC.into());
        };
        match stored {
            StoredMedium::Stream { stream, .. } => Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(stream.clone())),
                },
                pUnkForRelease: ManuallyDrop::new(None),
            }),
            StoredMedium::Handle { tymed, handle, .. } => {
                let copy = unsafe {
                    OleDuplicateData(
                        windows::Win32::Foundation::HANDLE(*handle as *mut _),
                        CLIPBOARD_FORMAT(format.cfFormat),
                        GLOBAL_ALLOC_FLAGS(0),
                    )
                };
                if copy.is_invalid() {
                    return Err(E_OUTOFMEMORY.into());
                }
                let handle = if *tymed & (TYMED_GDI.0 as u32) != 0 {
                    STGMEDIUM_0 {
                        hBitmap: windows::Win32::Graphics::Gdi::HBITMAP(copy.0),
                    }
                } else if *tymed & (TYMED_MFPICT.0 as u32) != 0 {
                    STGMEDIUM_0 {
                        hMetaFilePict: copy.0,
                    }
                } else {
                    STGMEDIUM_0 {
                        hGlobal: windows::Win32::Foundation::HGLOBAL(copy.0),
                    }
                };
                Ok(STGMEDIUM {
                    tymed: *tymed,
                    u: handle,
                    pUnkForRelease: ManuallyDrop::new(None),
                })
            }
        }
    }

    fn GetDataHere(&self, pformatetc: *const FORMATETC, pmedium: *mut STGMEDIUM) -> WinResult<()> {
        if pmedium.is_null() {
            return Err(E_INVALIDARG.into());
        }
        let medium = self.GetData(pformatetc)?;
        drag_log(format_args!("[ole] GetDataHere ok"));
        // SAFETY: the caller supplied writable storage for one medium; ownership of the
        // duplicated data moves into it.
        unsafe { *pmedium = medium };
        Ok(())
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        if pformatetc.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: the caller passes a valid FORMATETC; it is only read here.
        let format = unsafe { *pformatetc };
        drag_log(format_args!("[ole] QueryGetData fmt={}", format.cfFormat));
        if is_text_format(&format)
            || self
                .drag_data
                .lock()
                .ok()
                .is_some_and(|data| data.iter().any(|medium| medium.cf_format() == format.cfFormat))
        {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }

    fn GetCanonicalFormatEtc(&self, pformatectin: *const FORMATETC, pformatectout: *mut FORMATETC) -> HRESULT {
        if pformatectin.is_null() || pformatectout.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: the caller passes a valid input FORMATETC; it is only read here.
        let mut format = unsafe { *pformatectin };
        drag_log(format_args!("[ole] Canonical fmt={}", format.cfFormat));
        if !is_text_format(&format)
            && self
                .drag_data
                .lock()
                .ok()
                .is_none_or(|data| {
                    !data
                        .iter()
                        .any(|medium| medium.cf_format() == format.cfFormat)
                })
        {
            return DV_E_FORMATETC;
        }
        // The text format is device-independent, so the canonical form is the same format.
        format.ptd = std::ptr::null_mut();
        // SAFETY: the caller provides writable storage for one FORMATETC.
        unsafe { *pformatectout = format };
        DATA_S_SAMEFORMATETC
    }

    fn SetData(&self, pformatetc: *const FORMATETC, pmedium: *const STGMEDIUM, frelease: BOOL) -> WinResult<()> {
        if pformatetc.is_null() || pmedium.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: both structures are supplied by the caller of SetData and are only read.
        let tymed = unsafe { (*pmedium).tymed };
        let format = unsafe { (*pformatetc).cfFormat };
        drag_log(format_args!(
            "[ole] SetData fmt={format} tymed={tymed} release={}",
            frelease.as_bool()
        ));
        let raw = if tymed & (TYMED_HGLOBAL.0 as u32) != 0 {
            unsafe { (*pmedium).u.hGlobal.0 }
        } else if tymed & (TYMED_GDI.0 as u32) != 0 {
            unsafe { (*pmedium).u.hBitmap.0 }
        } else if tymed & (TYMED_MFPICT.0 as u32) != 0 {
            unsafe { (*pmedium).u.hMetaFilePict }
        } else if tymed & (TYMED_ISTREAM.0 as u32) != 0 {
            // SAFETY: the pstm arm is valid when TYMED_ISTREAM is set, and cloning the interface
            // only adds a reference.
            let stream = unsafe { std::ops::Deref::deref(&(*pmedium).u.pstm).clone() };
            let Some(stream) = stream else {
                return Err(E_INVALIDARG.into());
            };
            if frelease.as_bool() {
                // The caller transferred ownership of this medium to us; the stream clone above
                // keeps our reference while OLE releases the transferred one.
                let mut medium = unsafe { std::ptr::read(pmedium) };
                unsafe { ReleaseStgMedium(&mut medium) };
            }
            let mut data = self
                .drag_data
                .lock()
                .map_err(|_| windows::core::Error::from(E_OUTOFMEMORY))?;
            if let Some(index) = data
                .iter()
                .position(|medium| medium.cf_format() == format)
            {
                free_medium(data.remove(index));
            }
            data.push(StoredMedium::Stream {
                cf_format: format,
                stream,
            });
            drag_log(format_args!("[ole] SetData stored stream fmt={format}"));
            return Ok(());
        } else {
            drag_log(format_args!("[ole] SetData unsupported tymed"));
            return Err(E_NOTIMPL.into());
        };
        if raw.is_null() {
            drag_log(format_args!("[ole] SetData null raw"));
            return Err(E_INVALIDARG.into());
        }
        let handle = if frelease.as_bool() {
            raw
        } else {
            unsafe { OleDuplicateData(
                windows::Win32::Foundation::HANDLE(raw),
                CLIPBOARD_FORMAT(format),
                GLOBAL_ALLOC_FLAGS(0),
            ) }
            .0
        };
        if handle.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        let mut data = self
            .drag_data
            .lock()
            .map_err(|_| windows::core::Error::from(E_OUTOFMEMORY))?;
        if let Some(index) = data
            .iter()
            .position(|medium| medium.cf_format() == format)
        {
            let previous = data.remove(index);
            free_medium(previous);
        }
        data.push(StoredMedium::Handle {
            cf_format: format,
            tymed,
            handle: handle as isize,
        });
        drag_log(format_args!(
            "[ole] SetData stored fmt={format} tymed={tymed} handle={}",
            handle as isize
        ));
        Ok(())
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> WinResult<IEnumFORMATETC> {
        drag_log(format_args!("[ole] EnumFormatEtc dir={dwdirection}"));
        let mut formats = Vec::new();
        if dwdirection == DATADIR_GET.0 as u32 {
            formats.push(text_format());
        }
        if let Ok(data) = self.drag_data.lock() {
            for medium in data.iter() {
                let format = FORMATETC {
                    cfFormat: medium.cf_format(),
                    ptd: std::ptr::null_mut(),
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: -1,
                    tymed: match medium {
                        StoredMedium::Handle { tymed, .. } => *tymed,
                        StoredMedium::Stream { .. } => TYMED_ISTREAM.0 as u32,
                    },
                };
                if !formats.iter().any(|existing| existing.cfFormat == format.cfFormat) {
                    formats.push(format);
                }
            }
        }
        Ok(TextFormatEnumerator::new(formats).into())
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: windows::core::Ref<IAdviseSink>,
    ) -> WinResult<u32> {
        Err(E_NOTIMPL.into())
    }

    fn DUnadvise(&self, _dwconnection: u32) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumDAdvise(&self) -> WinResult<IEnumSTATDATA> {
        Err(E_NOTIMPL.into())
    }
}

impl Drop for TextDataObject {
    fn drop(&mut self) {
        if let Ok(mut data) = self.drag_data.lock() {
            for medium in data.drain(..) {
                free_medium(medium);
            }
        }
    }
}

/// The `IDropSource` side of the drag: the standard mouse/Escape cancellation policy and the
/// standard OLE drop cursors.
#[implement(IDropSource)]
struct TextDropSource;

impl IDropSource_Impl for TextDropSource_Impl {
    fn QueryContinueDrag(&self, fescapepressed: BOOL, grfkeystate: MODIFIERKEYS_FLAGS) -> HRESULT {
        if fescapepressed.as_bool() {
            DRAGDROP_S_CANCEL
        } else if (grfkeystate.0 & MK_LBUTTON.0) == 0
            && unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } >= 0
        {
            // The user let go of the button. OLE then asks the target to drop and tells us
            // whether the target accepted the text.
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }

    fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
        // Let OLE draw its standard copy/move/no-drop cursors; overriding them would require
        // loading and positioning custom cursors here.
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// A minimal `IEnumFORMATETC` over the text format and any formats the drag-image manager
/// attached to the data object.
#[implement(IEnumFORMATETC)]
struct TextFormatEnumerator {
    position: AtomicUsize,
    formats: Vec<FORMATETC>,
}

impl TextFormatEnumerator {
    fn new(formats: Vec<FORMATETC>) -> Self {
        Self {
            position: AtomicUsize::new(0),
            formats,
        }
    }
}

impl IEnumFORMATETC_Impl for TextFormatEnumerator_Impl {
    fn Next(&self, celt: u32, rgelt: *mut FORMATETC, pceltfetched: *mut u32) -> HRESULT {
        if celt == 0 {
            if !pceltfetched.is_null() {
                // SAFETY: a non-null `pceltfetched` points at writable storage for the count.
                unsafe { *pceltfetched = 0 };
            }
            return S_OK;
        }
        if rgelt.is_null() {
            return E_INVALIDARG;
        }
        let index = self.position.load(Ordering::Relaxed);
        if index >= self.formats.len() {
            if !pceltfetched.is_null() {
                // SAFETY: a non-null `pceltfetched` points at writable storage for the count.
                unsafe { *pceltfetched = 0 };
            }
            return S_FALSE;
        }
        // SAFETY: the caller asks for at least one entry and `rgelt` is non-null.
        unsafe { *rgelt = self.formats[index] };
        self.position.store(index + 1, Ordering::Relaxed);
        if !pceltfetched.is_null() {
            // SAFETY: a non-null `pceltfetched` points at writable storage for the count.
            unsafe { *pceltfetched = 1 };
        }
        if celt == 1 { S_OK } else { S_FALSE }
    }

    fn Skip(&self, celt: u32) -> WinResult<()> {
        let next = self.position.load(Ordering::Relaxed).saturating_add(celt as usize);
        self.position.store(next, Ordering::Relaxed);
        Ok(())
    }

    fn Reset(&self) -> WinResult<()> {
        self.position.store(0, Ordering::Relaxed);
        Ok(())
    }

    fn Clone(&self) -> WinResult<IEnumFORMATETC> {
        let position = self.position.load(Ordering::Relaxed);
        Ok(TextFormatEnumerator {
            position: AtomicUsize::new(position),
            formats: self.formats.clone(),
        }
        .into())
    }
}
