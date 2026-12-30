//! One CF_UNICODETEXT drag source for local and cross-window drops.

use std::mem::{ManuallyDrop, size_of};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows::Win32::Foundation::{
    COLORREF, DATA_S_SAMEFORMATETC, DV_E_FORMATETC, E_INVALIDARG, E_NOTIMPL, E_OUTOFMEMORY, GlobalFree, HGLOBAL, HWND,
    POINT, RECT as BaseRect, S_FALSE, S_OK, SIZE, STG_E_MEDIUMFULL,
};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateCompatibleDC, CreatePen, CreateSolidBrush, DEFAULT_GUI_FONT, DeleteDC, DeleteObject,
    DrawTextW, FillRect, GetDC, GetStockObject, HBITMAP, HDC, NULL_BRUSH, NULL_PEN, PS_SOLID, ReleaseDC, RoundRect,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::Com::{
    DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC,
    IEnumFORMATETC_Impl, IEnumSTATDATA, STGMEDIUM, STGMEDIUM_0, TYMED_GDI, TYMED_HGLOBAL, TYMED_ISTREAM, TYMED_MFPICT,
};
use windows::Win32::System::Memory::GLOBAL_ALLOC_FLAGS;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{
    CF_UNICODETEXT, CLIPBOARD_FORMAT, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, DoDragDrop, IDropSource,
    IDropSource_Impl, OleDuplicateData, OleInitialize, OleUninitialize, ReleaseStgMedium,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetCursorPos, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
    SetWindowPos, ShowWindow, ULW_COLORKEY, UpdateLayeredWindow, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{BOOL, HRESULT, Result as WinResult, implement};

const DRAGDROP_S_DROP: HRESULT = HRESULT(0x0004_0100);
const DRAGDROP_S_CANCEL: HRESULT = HRESULT(0x0004_0101);
const DRAGDROP_S_USEDEFAULTCURSORS: HRESULT = HRESULT(0x0004_0102);

/// Theme colors in 0xRRGGBB order.
#[derive(Clone, Copy, Debug)]
pub struct DragStyle {
    pub raised: u32,
    pub ink: u32,
    pub hair: u32,
    pub violet: u32,
}

/// Collapse line breaks without changing the visible spacing of the selection.
pub fn preview_text(text: &str) -> String {
    // Bound preview work even when the selection spans a whole conversation.
    let text = text.trim_start();
    let text = text[..text.floor_char_boundary(1024)].trim_end();
    let mut flat = String::with_capacity(text.len());
    for (i, line) in text.lines().enumerate() {
        if i != 0 {
            flat.push(' ');
        }
        flat.push_str(line.trim_end());
    }
    flat
}

fn color_ref(rgb: u32) -> COLORREF {
    // COLORREF stores 0x00BBGGRR.
    COLORREF(((rgb >> 16) & 0xFF) | (rgb & 0x0000_FF00) | ((rgb & 0xFF) << 16))
}

/// Runs OLE's modal loop on the window thread. Cancellation is not an error.
pub fn drag_text(text: String, preview: String, style: DragStyle) -> Result<(), String> {
    if text.is_empty() {
        return Err("There is no selected text to drag.".to_owned());
    }

    // SAFETY: `drag_text` runs on the UI thread. OleInitialize enables OLE drag and drop and
    // selects the single-threaded apartment; every successful call (including S_FALSE, when the
    // thread is already initialized) is balanced by `OleSession`'s Drop impl.
    unsafe { OleInitialize(None) }
        .map_err(|error| format!("Text drag and drop needs a single-threaded COM apartment: {error}"))?;
    let _ole = OleSession;

    let data_object: IDataObject = TextDataObject {
        text,
        drag_data: Mutex::new(Vec::new()),
    }
    .into();
    let drop_source: IDropSource = TextDropSource {
        ghost: GhostWindow::new(&preview, style),
    }
    .into();
    let mut effect = DROPEFFECT_NONE;

    // Only the originating editor can safely perform a move. Other targets get a copy.
    let outcome = unsafe { DoDragDrop(&data_object, &drop_source, DROPEFFECT_COPY, &mut effect) };
    if outcome.is_ok() {
        Ok(())
    } else {
        Err(format!("Windows could not drag the text: {}", outcome.message()))
    }
}

struct DragImage {
    memory: HDC,
    bitmap: HBITMAP,
    old_bitmap: windows::Win32::Graphics::Gdi::HGDIOBJ,
    size: SIZE,
    key: COLORREF,
}

impl DragImage {
    fn new(preview: &str, style: DragStyle, scale: f32) -> Option<Self> {
        if preview.is_empty() {
            return None;
        }
        let text_units = (preview.chars().count() as f32 * 7.5 + 39.0).clamp(72.0, 280.0);
        let image_w = (text_units * scale) as i32;
        let image_h = (32.0 * scale) as i32;
        let radius = (8.0f32 * scale).round() as i32;

        // SAFETY: GDI handles are created and released symmetrically below; the image is only
        // used while its memory DC and bitmap are alive.
        unsafe {
            let screen = GetDC(None);
            if screen.is_invalid() {
                return None;
            }
            let memory = CreateCompatibleDC(Some(screen));
            let bitmap = CreateCompatibleBitmap(screen, image_w, image_h);
            ReleaseDC(None, screen);
            if memory.is_invalid() || bitmap.is_invalid() {
                if !bitmap.is_invalid() {
                    let _ = DeleteObject(bitmap.into());
                }
                if !memory.is_invalid() {
                    let _ = DeleteDC(memory);
                }
                return None;
            }
            let old_bitmap = SelectObject(memory, bitmap.into());
            if old_bitmap.is_invalid() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(memory);
                return None;
            }
            let key = COLORREF(0x00FF_00FF);
            let background = CreateSolidBrush(key);
            let full = BaseRect {
                left: 0,
                top: 0,
                right: image_w,
                bottom: image_h,
            };
            FillRect(memory, &full, background);
            let fill = CreateSolidBrush(color_ref(style.raised));
            let border = CreatePen(PS_SOLID, 1, color_ref(style.hair));
            SelectObject(memory, border.into());
            SelectObject(memory, fill.into());
            let _ = RoundRect(memory, 0, 0, image_w, image_h, radius, radius);
            SelectObject(memory, GetStockObject(NULL_PEN));
            let grip = CreateSolidBrush(color_ref(style.violet));
            let grip_rect = BaseRect {
                left: (10.0 * scale) as i32,
                top: (12.0 * scale) as i32,
                right: (12.0 * scale) as i32,
                bottom: (20.0 * scale) as i32,
            };
            FillRect(memory, &grip_rect, grip);
            SelectObject(memory, GetStockObject(DEFAULT_GUI_FONT));
            SetBkMode(memory, TRANSPARENT);
            SetTextColor(memory, color_ref(style.ink));
            let mut text_rect = BaseRect {
                left: (29.0 * scale) as i32,
                top: 0,
                right: image_w - (10.0 * scale) as i32,
                bottom: image_h,
            };
            let mut units: Vec<u16> = preview.encode_utf16().collect();
            DrawTextW(
                memory,
                &mut units,
                &mut text_rect,
                windows::Win32::Graphics::Gdi::DT_SINGLELINE
                    | windows::Win32::Graphics::Gdi::DT_NOPREFIX
                    | windows::Win32::Graphics::Gdi::DT_VCENTER
                    | windows::Win32::Graphics::Gdi::DT_END_ELLIPSIS,
            );
            SelectObject(memory, GetStockObject(NULL_BRUSH));
            let _ = DeleteObject(background.into());
            let _ = DeleteObject(fill.into());
            let _ = DeleteObject(border.into());
            let _ = DeleteObject(grip.into());
            Some(Self {
                memory,
                bitmap,
                old_bitmap,
                size: SIZE {
                    cx: image_w,
                    cy: image_h,
                },
                key,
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
        }
    }
}

/// Windows keeps the layered bitmap. Follow OLE feedback instead of polling
/// the cursor on a second thread or maintaining a second in-app preview.
struct GhostWindow {
    hwnd: HWND,
    offset: POINT,
}

impl GhostWindow {
    fn new(preview: &str, style: DragStyle) -> Option<Self> {
        let scale = unsafe { GetDpiForSystem() } as f32 / 96.0;
        let image = DragImage::new(preview, style, scale)?;
        let offset = POINT {
            x: (14.0 * scale) as i32,
            y: (18.0 * scale) as i32,
        };
        let ex_style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        // SAFETY: the static control owns no Rust data. UpdateLayeredWindow copies
        // the DC while it is valid, and the source destroys the window on this STA.
        unsafe {
            let hwnd = CreateWindowExW(
                ex_style,
                windows::core::w!("STATIC"),
                None,
                WS_POPUP,
                0,
                0,
                image.size.cx,
                image.size.cy,
                None,
                None,
                None,
                None,
            )
            .ok()?;
            let ghost = Self { hwnd, offset };
            UpdateLayeredWindow(
                hwnd,
                None,
                None,
                Some(&image.size),
                Some(image.memory),
                Some(&POINT::default()),
                image.key,
                None,
                ULW_COLORKEY,
            )
            .ok()?;
            ghost.follow();
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            Some(ghost)
        }
    }

    fn follow(&self) {
        let mut cursor = POINT::default();
        unsafe {
            if GetCursorPos(&mut cursor).is_ok() {
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    cursor.x + self.offset.x,
                    cursor.y + self.offset.y,
                    0,
                    0,
                    SWP_NOZORDER | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }
}

impl Drop for GhostWindow {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_card_preserves_indentation_and_literal_ampersands() {
        assert_eq!(preview_text(&"中".repeat(10000)), "中".repeat(341));
        assert_eq!(preview_text(" \r\n  a & b  \r\n\r\n  你好\t\n"), "a & b    你好");
        assert_eq!(preview_text("\r\n \t"), "");
    }

    #[test]
    fn get_data_here_keeps_the_callers_buffer_and_checks_capacity() {
        let text = "🖐️你好".repeat(32);
        let object: IDataObject = TextDataObject {
            text: text.clone(),
            drag_data: Mutex::default(),
        }
        .into();
        let format = text_format();
        let space = "x".repeat(512);
        for enough in [false, true] {
            let memory = allocate_text(if enough { &space } else { "x" }).unwrap();
            let mut medium = StoredMedium {
                cf_format: format.cfFormat,
                medium: STGMEDIUM {
                    tymed: format.tymed,
                    u: STGMEDIUM_0 { hGlobal: memory },
                    ..Default::default()
                },
            };
            // A private in-process data object and allocation, not the system clipboard.
            unsafe {
                let result = object.GetDataHere(&format, &mut medium.medium);
                assert_eq!(medium.medium.u.hGlobal, memory);
                if enough {
                    result.unwrap();
                } else {
                    assert_eq!(result.unwrap_err().code(), STG_E_MEDIUMFULL);
                }
                let pointer = GlobalLock(memory).cast::<u16>();
                assert!(!pointer.is_null());
                let expected: Vec<u16> = (if enough { &text } else { "x" }).encode_utf16().chain([0]).collect();
                assert_eq!(std::slice::from_raw_parts(pointer, expected.len()), expected);
                let _ = GlobalUnlock(memory);
            }
        }
    }

    #[test]
    fn ole_enumerator_fills_the_requested_batch() {
        let mut other = text_format();
        other.cfFormat += 1;
        let formats: IEnumFORMATETC = TextFormatEnumerator::new(vec![text_format(), other]).into();
        let mut out = [FORMATETC::default(); 2];
        let mut fetched = 0;
        unsafe {
            assert_eq!(formats.Next(&mut out, Some(&mut fetched)), S_OK);
            assert_eq!(fetched, 2);
            assert_eq!(out[1].cfFormat, other.cfFormat);
            assert_eq!(formats.Next(&mut out, Some(&mut fetched)), S_FALSE);
            assert_eq!(fetched, 0);
        }

        unsafe {
            let formats: IEnumFORMATETC = TextFormatEnumerator::new(vec![text_format(), other]).into();
            formats.Skip(1).unwrap();
            let cloned = formats.Clone().unwrap();
            let mut single = [FORMATETC::default(); 1];
            assert_eq!(formats.Next(&mut single, Some(&mut fetched)), S_OK);
            assert_eq!(fetched, 1);
            assert_eq!(single[0].cfFormat, other.cfFormat);
            assert_eq!(formats.Next(&mut single, Some(&mut fetched)), S_FALSE);
            assert_eq!(fetched, 0);
            // The clone kept its own cursor at position 1.
            assert_eq!(cloned.Next(&mut single, Some(&mut fetched)), S_OK);
            assert_eq!(single[0].cfFormat, other.cfFormat);

            formats.Reset().unwrap();
            formats.Skip(u32::MAX).unwrap();
            assert_eq!(formats.Next(&mut single, Some(&mut fetched)), S_FALSE);
            assert_eq!(fetched, 0);
        }
    }

    #[test]
    fn drag_image_is_a_visible_card_bitmap() {
        let style = DragStyle {
            raised: 0x181818,
            ink: 0xededed,
            hair: 0x272727,
            violet: 0xa48bff,
        };
        let image = DragImage::new("alpha beta gamma delta", style, 1.0).expect("drag image");
        assert!(image.size.cx > 100);
        assert!(image.size.cy > 30);
        assert_eq!(image.key.0, 0x00FF_00FF);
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
        && format.lindex == -1
        && (format.tymed & (TYMED_HGLOBAL.0 as u32)) != 0
}

/// Copy `text` into a null-terminated UTF-16 `HGLOBAL`. On success the handle is owned by the
/// caller, which hands it to OLE inside the `STGMEDIUM`; OLE's `ReleaseStgMedium` frees it.
fn allocate_text(text: &str) -> WinResult<HGLOBAL> {
    let size = (text.encode_utf16().count() + 1) * size_of::<u16>();
    // SAFETY: `size` is the exact byte length needed for the UTF-16 string, and `GMEM_MOVEABLE`
    // memory may be handed to OLE as an HGLOBAL medium.
    let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, size) }?;
    if let Err(error) = unsafe { write_text(memory, text) } {
        let _ = unsafe { GlobalFree(Some(memory)) };
        return Err(error);
    }
    Ok(memory)
}

/// Caller must own a writable HGLOBAL with space for all UTF-16 units and the terminator.
unsafe fn write_text(memory: HGLOBAL, text: &str) -> WinResult<()> {
    let units = text.encode_utf16().chain([0]);
    let pointer = unsafe { GlobalLock(memory) };
    if pointer.is_null() {
        return Err(E_OUTOFMEMORY.into());
    }
    // SAFETY: the count, including the terminator, fits this locked HGLOBAL. Initialize
    // the units in place rather than building a second copy of the selection.
    unsafe {
        for (i, unit) in units.enumerate() {
            pointer.cast::<u16>().add(i).write(unit);
        }
        // GlobalUnlock reports FALSE when the lock count reaches zero, which is success here.
        let _ = GlobalUnlock(memory);
    }
    Ok(())
}

/// The `IDataObject` side of the drag: one `CF_UNICODETEXT` item, produced on demand.
#[implement(IDataObject)]
struct TextDataObject {
    text: String,
    /// Formats written by the shell drag-image manager (including its private clipboard
    /// format). It reads them back during the drag, so a text-only data object is not enough.
    drag_data: Mutex<Vec<StoredMedium>>,
}

struct StoredMedium {
    cf_format: u16,
    medium: STGMEDIUM,
}

impl StoredMedium {
    fn matches(&self, format: &FORMATETC) -> bool {
        self.cf_format == format.cfFormat && self.medium.tymed & format.tymed != 0
    }
}

impl Drop for StoredMedium {
    fn drop(&mut self) {
        // OLE knows how to release nested metafiles and custom pUnkForRelease owners.
        unsafe { ReleaseStgMedium(&mut self.medium) };
    }
}

fn duplicate_medium(format: u16, medium: &STGMEDIUM) -> WinResult<STGMEDIUM> {
    let tymed = medium.tymed;
    // SAFETY: SetData accepts only single, supported TYMED discriminants. Stream clones
    // acquire an independent reference; other media use OLE's format-specific copy.
    let u = unsafe {
        if tymed == TYMED_ISTREAM.0 as u32 {
            let stream = medium.u.pstm.as_ref().ok_or(E_INVALIDARG)?;
            STGMEDIUM_0 {
                pstm: ManuallyDrop::new(Some(stream.clone())),
            }
        } else {
            let raw = if tymed == TYMED_HGLOBAL.0 as u32 {
                medium.u.hGlobal.0
            } else if tymed == TYMED_GDI.0 as u32 {
                medium.u.hBitmap.0
            } else if tymed == TYMED_MFPICT.0 as u32 {
                medium.u.hMetaFilePict
            } else {
                return Err(E_NOTIMPL.into());
            };
            if raw.is_null() {
                return Err(E_INVALIDARG.into());
            }
            let copy = OleDuplicateData(
                windows::Win32::Foundation::HANDLE(raw),
                CLIPBOARD_FORMAT(format),
                GLOBAL_ALLOC_FLAGS(0),
            );
            if copy.is_invalid() {
                return Err(E_OUTOFMEMORY.into());
            }
            if tymed == TYMED_GDI.0 as u32 {
                STGMEDIUM_0 {
                    hBitmap: HBITMAP(copy.0),
                }
            } else if tymed == TYMED_MFPICT.0 as u32 {
                STGMEDIUM_0 { hMetaFilePict: copy.0 }
            } else {
                STGMEDIUM_0 {
                    hGlobal: HGLOBAL(copy.0),
                }
            }
        }
    };
    Ok(STGMEDIUM {
        tymed,
        u,
        pUnkForRelease: ManuallyDrop::new(None),
    })
}

impl IDataObject_Impl for TextDataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> WinResult<STGMEDIUM> {
        if pformatetcin.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: OLE passes a valid FORMATETC for this call; it is only read here.
        let format = unsafe { *pformatetcin };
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
        let Some(stored) = data.iter().find(|medium| medium.matches(&format)) else {
            return Err(DV_E_FORMATETC.into());
        };
        duplicate_medium(stored.cf_format, &stored.medium)
    }

    fn GetDataHere(&self, pformatetc: *const FORMATETC, pmedium: *mut STGMEDIUM) -> WinResult<()> {
        if pformatetc.is_null() || pmedium.is_null() {
            return Err(E_INVALIDARG.into());
        }
        // GetDataHere must not replace the caller's medium or change its ownership.
        unsafe {
            if !is_text_format(&*pformatetc) || (*pmedium).tymed != TYMED_HGLOBAL.0 as u32 {
                return Err(DV_E_FORMATETC.into());
            }
            let memory = (*pmedium).u.hGlobal;
            if self.text.encode_utf16().count() + 1 > GlobalSize(memory) / size_of::<u16>() {
                return Err(STG_E_MEDIUMFULL.into());
            }
            write_text(memory, &self.text)
        }
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        if pformatetc.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: the caller passes a valid FORMATETC; it is only read here.
        let format = unsafe { *pformatetc };
        if is_text_format(&format)
            || self
                .drag_data
                .lock()
                .ok()
                .is_some_and(|data| data.iter().any(|medium| medium.matches(&format)))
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
        if !is_text_format(&format)
            && self
                .drag_data
                .lock()
                .ok()
                .is_none_or(|data| !data.iter().any(|medium| medium.matches(&format)))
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
        if ![TYMED_HGLOBAL, TYMED_GDI, TYMED_MFPICT, TYMED_ISTREAM]
            .iter()
            .any(|t| t.0 as u32 == tymed)
        {
            return Err(E_NOTIMPL.into());
        }
        // All supported union arms carry a pointer. Reject null before accepting ownership.
        if unsafe { (*pmedium).u.hGlobal.0.is_null() } {
            return Err(E_INVALIDARG.into());
        }
        let mut data = self
            .drag_data
            .lock()
            .map_err(|_| windows::core::Error::from(E_OUTOFMEMORY))?;
        let medium = if frelease.as_bool() {
            // SAFETY: on success SetData takes the complete medium, including its release owner.
            unsafe { std::ptr::read(pmedium) }
        } else {
            duplicate_medium(format, unsafe { &*pmedium })?
        };
        let previous = data
            .iter()
            .position(|m| m.cf_format == format)
            .map(|i| data.swap_remove(i));
        data.push(StoredMedium {
            cf_format: format,
            medium,
        });
        // Releasing a custom owner can call back into this object.
        drop(data);
        drop(previous);
        Ok(())
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> WinResult<IEnumFORMATETC> {
        let mut formats = Vec::new();
        if dwdirection == DATADIR_GET.0 as u32 {
            formats.push(text_format());
        }
        if let Ok(data) = self.drag_data.lock() {
            for medium in data.iter() {
                let format = FORMATETC {
                    cfFormat: medium.cf_format,
                    ptd: std::ptr::null_mut(),
                    dwAspect: DVASPECT_CONTENT.0,
                    lindex: -1,
                    tymed: medium.medium.tymed,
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

/// The `IDropSource` side of the drag: the standard mouse/Escape cancellation policy and the
/// standard OLE drop cursors.
#[implement(IDropSource)]
struct TextDropSource {
    ghost: Option<GhostWindow>,
}

impl IDropSource_Impl for TextDropSource_Impl {
    fn QueryContinueDrag(&self, fescapepressed: BOOL, grfkeystate: MODIFIERKEYS_FLAGS) -> HRESULT {
        if fescapepressed.as_bool() {
            DRAGDROP_S_CANCEL
        } else if (grfkeystate.0 & MK_LBUTTON.0) == 0 && unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } >= 0 {
            // The user let go of the button. OLE then asks the target to drop and tells us
            // whether the target accepted the text.
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }

    fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
        if let Some(ghost) = &self.ghost {
            ghost.follow();
        }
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
        if rgelt.is_null() || (celt != 1 && pceltfetched.is_null()) {
            return E_INVALIDARG;
        }
        // Claim a disjoint slice of the batch position atomically so concurrent Next calls
        // never hand out the same element twice.
        let (index, count) = loop {
            let position = self.position.load(Ordering::Relaxed);
            let index = position.min(self.formats.len());
            let count = (self.formats.len() - index).min(celt as usize);
            if self
                .position
                .compare_exchange_weak(position, index + count, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                break (index, count);
            }
        };
        // SAFETY: OLE provides space for celt entries and `count` <= celt. All stored formats
        // have null ptd, and `rgelt` is non-null (for count == 0 copy_nonoverlapping still needs
        // non-null aligned pointers, which FORMATETC's caller supplies).
        unsafe { std::ptr::copy_nonoverlapping(self.formats.as_ptr().add(index), rgelt, count) };
        if !pceltfetched.is_null() {
            // SAFETY: a non-null `pceltfetched` points at writable storage for the count.
            unsafe { *pceltfetched = count as u32 };
        }
        if count == celt as usize { S_OK } else { S_FALSE }
    }

    fn Skip(&self, celt: u32) -> WinResult<()> {
        let celt = celt as usize;
        let _ = self
            .position
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |position| {
                Some(position.saturating_add(celt))
            });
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
