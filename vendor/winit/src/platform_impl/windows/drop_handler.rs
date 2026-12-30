use std::ffi::{c_void, OsString};
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows_sys::core::{IUnknown, GUID, HRESULT};
use windows_sys::Win32::Foundation::{E_NOINTERFACE, E_POINTER, HWND, POINT, POINTL, S_OK};
use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
use windows_sys::Win32::System::Com::{IDataObject, DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows_sys::Win32::System::Ole::{
    CF_HDROP, CF_UNICODETEXT, DROPEFFECT_COPY, DROPEFFECT_NONE, ReleaseStgMedium,
};
use windows_sys::Win32::UI::Shell::{DragQueryFileW, HDROP};

use crate::platform_impl::platform::definitions::{
    IDataObjectVtbl, IDropTarget, IDropTargetVtbl, IUnknownVtbl,
};
use crate::platform_impl::platform::WindowId;

use crate::dpi::PhysicalPosition;
use crate::event::{Event, WindowEvent};
use crate::window::WindowId as RootWindowId;

#[repr(C)]
pub struct FileDropHandlerData {
    pub interface: IDropTarget,
    refcount: AtomicUsize,
    window: HWND,
    send_event: Box<dyn Fn(Event<()>)>,
    cursor_effect: u32,
    hovered_text: bool,
}

pub struct FileDropHandler {
    pub data: *mut FileDropHandlerData,
}

#[allow(non_snake_case)]
impl FileDropHandler {
    pub fn new(window: HWND, send_event: Box<dyn Fn(Event<()>)>) -> FileDropHandler {
        let data = Box::new(FileDropHandlerData {
            interface: IDropTarget { lpVtbl: &DROP_TARGET_VTBL as *const IDropTargetVtbl },
            refcount: AtomicUsize::new(1),
            window,
            send_event,
            cursor_effect: DROPEFFECT_NONE,
            hovered_text: false,
        });
        FileDropHandler { data: Box::into_raw(data) }
    }

    pub unsafe extern "system" fn QueryInterface(
        this: *mut IUnknown,
        riid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        if out.is_null() || riid.is_null() {
            return E_POINTER;
        }
        // IUnknown and IDropTarget share a vtable and the COM base GUID suffix.
        let iid = unsafe { *riid };
        if matches!(iid.data1, 0 | 0x122)
            && iid.data2 == 0
            && iid.data3 == 0
            && iid.data4 == [0xc0, 0, 0, 0, 0, 0, 0, 0x46]
        {
            unsafe {
                Self::AddRef(this);
                *out = this.cast();
            }
            S_OK
        } else {
            unsafe { *out = ptr::null_mut() };
            E_NOINTERFACE
        }
    }

    pub unsafe extern "system" fn AddRef(this: *mut IUnknown) -> u32 {
        let drop_handler_data = unsafe { Self::from_interface(this) };
        let count = drop_handler_data.refcount.fetch_add(1, Ordering::Release) + 1;
        count as u32
    }

    pub unsafe extern "system" fn Release(this: *mut IUnknown) -> u32 {
        let drop_handler = unsafe { Self::from_interface(this) };
        let count = drop_handler.refcount.fetch_sub(1, Ordering::Release) - 1;
        if count == 0 {
            // Destroy the underlying data
            drop(unsafe { Box::from_raw(drop_handler as *mut FileDropHandlerData) });
        }
        count as u32
    }

    pub unsafe extern "system" fn DragEnter(
        this: *mut IDropTarget,
        pDataObj: *const IDataObject,
        _grfKeyState: u32,
        pt: POINTL,
        pdwEffect: *mut u32,
    ) -> HRESULT {
        let drop_handler = unsafe { Self::from_interface(this) };
        unsafe { drop_handler.send_pointer(pt) };
        let files = unsafe {
            Self::iterate_filenames(pDataObj, |filename| {
                drop_handler.send_window_event(WindowEvent::HoveredFile(filename));
            })
        };
        // DragOver only carries a position. Announce the format once, without asking the
        // source to render (and us to decode) the entire selection until it is dropped.
        drop_handler.hovered_text = !files && unsafe {
            let query = (*(*pDataObj).cast::<IDataObjectVtbl>()).QueryGetData;
            query(pDataObj as *mut _, &Self::text_format()) == S_OK
        };
        if drop_handler.hovered_text {
            drop_handler.send_window_event(WindowEvent::HoveredText(true));
        }
        drop_handler.cursor_effect = if files || drop_handler.hovered_text {
            DROPEFFECT_COPY
        } else {
            DROPEFFECT_NONE
        };
        unsafe {
            *pdwEffect = drop_handler.cursor_effect;
        }

        S_OK
    }

    pub unsafe extern "system" fn DragOver(
        this: *mut IDropTarget,
        _grfKeyState: u32,
        pt: POINTL,
        pdwEffect: *mut u32,
    ) -> HRESULT {
        let drop_handler = unsafe { Self::from_interface(this) };
        if drop_handler.cursor_effect != DROPEFFECT_NONE {
            unsafe { drop_handler.send_pointer(pt) };
        }
        unsafe {
            *pdwEffect = drop_handler.cursor_effect;
        }

        S_OK
    }

    pub unsafe extern "system" fn DragLeave(this: *mut IDropTarget) -> HRESULT {
        let drop_handler = unsafe { Self::from_interface(this) };
        if drop_handler.hovered_text {
            drop_handler.send_window_event(WindowEvent::HoveredText(false));
        } else if drop_handler.cursor_effect != DROPEFFECT_NONE {
            drop_handler.send_window_event(WindowEvent::HoveredFileCancelled);
        }

        S_OK
    }

    pub unsafe extern "system" fn Drop(
        this: *mut IDropTarget,
        pDataObj: *const IDataObject,
        _grfKeyState: u32,
        pt: POINTL,
        pdwEffect: *mut u32,
    ) -> HRESULT {
        let drop_handler = unsafe { Self::from_interface(this) };
        unsafe { drop_handler.send_pointer(pt) };
        let effect = if drop_handler.hovered_text {
            if let Some(text) = unsafe { Self::get_text(pDataObj) } {
                drop_handler.send_window_event(WindowEvent::DroppedText(text));
                DROPEFFECT_COPY
            } else {
                drop_handler.send_window_event(WindowEvent::HoveredText(false));
                DROPEFFECT_NONE
            }
        } else if unsafe {
            Self::iterate_filenames(pDataObj, |filename| {
                drop_handler.send_window_event(WindowEvent::DroppedFile(filename));
            })
        } {
            DROPEFFECT_COPY
        } else {
            drop_handler.send_window_event(WindowEvent::HoveredFileCancelled);
            DROPEFFECT_NONE
        };
        unsafe { *pdwEffect = effect };
        S_OK
    }

    unsafe fn from_interface<'a, InterfaceT>(this: *mut InterfaceT) -> &'a mut FileDropHandlerData {
        unsafe { &mut *(this as *mut _) }
    }

    unsafe fn iterate_filenames<F>(data_obj: *const IDataObject, callback: F) -> bool
    where
        F: Fn(PathBuf),
    {
        let drop_format = FORMATETC {
            cfFormat: CF_HDROP,
            ptd: ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT,
            lindex: -1,
            tymed: TYMED_HGLOBAL as u32,
        };

        let mut medium = unsafe { std::mem::zeroed() };
        let get_data_fn = unsafe { (*(*data_obj).cast::<IDataObjectVtbl>()).GetData };
        let get_data_result = unsafe { get_data_fn(data_obj as *mut _, &drop_format, &mut medium) };
        if get_data_result < 0 {
            return false;
        }
        let hdrop = unsafe { medium.u.hGlobal as HDROP };
        let count = unsafe { DragQueryFileW(hdrop, u32::MAX, ptr::null_mut(), 0) };
        let mut path = Vec::new();
        for i in 0..count {
            let len = unsafe { DragQueryFileW(hdrop, i, ptr::null_mut(), 0) };
            path.resize(len as usize + 1, 0);
            let written = unsafe { DragQueryFileW(hdrop, i, path.as_mut_ptr(), len + 1) };
            if written > 0 {
                callback(OsString::from_wide(&path[..written as usize]).into());
            }
        }
        // Both DragEnter and Drop obtained a medium owned by the data object.
        unsafe { ReleaseStgMedium(&mut medium) };
        count > 0
    }

    fn text_format() -> FORMATETC {
        FORMATETC {
            cfFormat: CF_UNICODETEXT,
            ptd: ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT,
            lindex: -1,
            tymed: TYMED_HGLOBAL as u32,
        }
    }

    unsafe fn get_text(data_obj: *const IDataObject) -> Option<String> {
        let drop_format = Self::text_format();
        let mut medium = unsafe { std::mem::zeroed() };
        let get_data_fn = unsafe { (*(*data_obj).cast::<IDataObjectVtbl>()).GetData };
        let result = unsafe { get_data_fn(data_obj as *mut _, &drop_format, &mut medium) };
        if result < 0 {
            return None;
        }
        if medium.tymed != TYMED_HGLOBAL as u32 {
            unsafe { ReleaseStgMedium(&mut medium) };
            return None;
        }
        let hglobal = unsafe { medium.u.hGlobal };
        let locked = unsafe { GlobalLock(hglobal) } as *const u16;
        let text = if locked.is_null() {
            None
        } else {
            let capacity = unsafe { GlobalSize(hglobal) } / std::mem::size_of::<u16>();
            let wide = unsafe { std::slice::from_raw_parts(locked, capacity) };
            let len = wide.iter().position(|&unit| unit == 0).unwrap_or(capacity);
            let text = String::from_utf16_lossy(&wide[..len]);
            unsafe {
                let _ = GlobalUnlock(hglobal);
            }
            (!text.is_empty()).then_some(text)
        };
        unsafe { ReleaseStgMedium(&mut medium) };
        text
    }
}

impl FileDropHandlerData {
    /// OLE owns capture. Forward its screen point before each hover/drop event.
    unsafe fn send_pointer(&self, pt: POINTL) {
        let mut location = POINT { x: pt.x, y: pt.y };
        if unsafe { ScreenToClient(self.window, &mut location) } == false.into() {
            return;
        }
        let position = PhysicalPosition::new(location.x as f64, location.y as f64);
        self.send_window_event(WindowEvent::CursorMoved { device_id: super::DEVICE_ID, position });
    }

    fn send_window_event(&self, event: WindowEvent) {
        (self.send_event)(Event::WindowEvent { window_id: RootWindowId(WindowId(self.window)), event });
    }
}

impl Drop for FileDropHandler {
    fn drop(&mut self) {
        unsafe {
            FileDropHandler::Release(self.data as *mut IUnknown);
        }
    }
}

static DROP_TARGET_VTBL: IDropTargetVtbl = IDropTargetVtbl {
    parent: IUnknownVtbl {
        QueryInterface: FileDropHandler::QueryInterface,
        AddRef: FileDropHandler::AddRef,
        Release: FileDropHandler::Release,
    },
    DragEnter: FileDropHandler::DragEnter,
    DragOver: FileDropHandler::DragOver,
    DragLeave: FileDropHandler::DragLeave,
    Drop: FileDropHandler::Drop,
};
