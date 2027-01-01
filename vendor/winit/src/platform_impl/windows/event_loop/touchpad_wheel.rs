//! Windows 11 precision touchpad input. Feed complete contact frames to the OS
//! recognizer OR to DefWindowProc, never both. Only the former has unambiguous
//! contact, pinch and inertia boundaries. No legacy wheel timing heuristics.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::{mem, ptr};

use windows_sys::Win32::Foundation::{BOOL, HWND};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows_sys::Win32::UI::Controls::{POINTER_TYPE_INFO, POINTER_TYPE_INFO_0};
use windows_sys::Win32::UI::Input::Pointer::{SkipPointerFrameMessages, POINTER_FLAG_INCONTACT, POINTER_TOUCH_INFO};
use windows_sys::Win32::UI::InteractionContext::*;
use windows_sys::Win32::UI::WindowsAndMessaging::PT_TOUCHPAD;

use super::{
    Event, MouseScrollDelta, PhysicalPosition, RootWindowId, TouchPhase, WindowData, WindowEvent, WindowId, DEVICE_ID,
};
use crate::event::TouchpadWheelSource::{self, Momentum, Touchpad};

// The pinned Windows bindings predate these functions. Use documented exports,
// including the ordinal-only ninput entry on Windows 11 builds without its name.
// https://learn.microsoft.com/windows/win32/input-precisiontouchpad/processpointerframesinteractioncontext2
type Frames = unsafe extern "system" fn(u32, *mut u32, *mut u32, *mut POINTER_TOUCH_INFO) -> BOOL;
type Process = unsafe extern "system" fn(HINTERACTIONCONTEXT, u32, u32, *const POINTER_TYPE_INFO) -> i32;
type Report = unsafe extern "system" fn(HWND, BOOL) -> BOOL;

pub(super) const WM_STOPINERTIA: u32 = 0x023B;
pub(super) const WM_ENDINERTIA: u32 = 0x023C;

thread_local! {
    // A precision touchpad has a single manipulation target at a time. The
    // recognizer and all callbacks live on the registering event-loop thread.
    static DRIVER: RefCell<Option<Driver>> = const { RefCell::new(None) };
}

#[derive(Clone, Copy, Default, Debug)]
struct Motion {
    x: f32,
    y: f32,
    zoom: f64,
    rotation: f32,
    flags: u32,
}

impl Motion {
    fn in_inertia(self) -> bool {
        self.flags & (INTERACTION_FLAG_INERTIA | INTERACTION_FLAG_END | INTERACTION_FLAG_CANCEL)
            == INTERACTION_FLAG_INERTIA
    }
}

// ninput can emit BEGIN and one or more updates from a single history.
// Preserve their order (especially reversals), without allocating per paint.
#[derive(Default)]
struct Batch {
    first: Option<Motion>,
    more: Vec<Motion>,
}

impl Batch {
    fn push(&mut self, motion: Motion) {
        if self.first.is_none() {
            self.first = Some(motion);
        } else {
            self.more.push(motion);
        }
    }

    fn last(&self) -> Option<Motion> {
        self.more.last().copied().or(self.first)
    }

    fn iter(&self) -> impl Iterator<Item = Motion> + '_ {
        self.first.into_iter().chain(self.more.iter().copied())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Contact(HWND),
    Glide(HWND),
    // DefWindowProc must receive either the whole gesture or none of it.
    System,
    Discard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Recognize,
    Forward,
    Consume,
}

impl Phase {
    fn route(self, window: HWND, down: bool, primary: bool) -> Route {
        match self {
            Self::System if !(down && primary) => Route::Forward,
            Self::Discard if !(down && primary) => Route::Consume,
            Self::Contact(owner) if owner == window => Route::Recognize,
            _ if down => Route::Recognize,
            Self::Glide(owner) if owner == window => Route::Consume,
            _ => Route::Forward,
        }
    }
}

struct Driver {
    context: HINTERACTIONCONTEXT,
    frames: Frames,
    process: Process,
    report: Report,
    output: Box<Cell<Batch>>,
    contacts: Vec<POINTER_TOUCH_INFO>,
    packets: Vec<POINTER_TYPE_INFO>,
    phase: Phase,
}

// Collect synchronously, then dispatch *after* returning from ninput and
// releasing the borrow. A winit handler can re-enter the window procedure.
unsafe extern "system" fn collect(data: *const c_void, output: *const INTERACTION_CONTEXT_OUTPUT) {
    // SAFETY: client data points at the stable Cell until DestroyInteractionContext.
    // The output and its active union arm live for this callback only.
    let (slot, event) = unsafe { (&*data.cast::<Cell<Batch>>(), &*output) };
    if event.interactionId != INTERACTION_ID_MANIPULATION {
        return;
    }
    let delta = unsafe { event.arguments.manipulation.delta };
    let mut batch = slot.take();
    batch.push(Motion {
        x: delta.translationX,
        y: delta.translationY,
        zoom: if delta.scale > 0.0 && delta.scale != 1.0 {
            f64::from(delta.scale).ln()
        } else {
            0.0
        },
        rotation: -delta.rotation.to_degrees(),
        flags: event.interactionFlags,
    });
    slot.set(batch);
}

impl Driver {
    fn new() -> Option<Self> {
        // SAFETY: user32 and ninput are statically imported by this module. The
        // extra entry points are optional and resolved with their Win32 ABI.
        unsafe {
            let user = GetModuleHandleA(b"user32.dll\0".as_ptr());
            let input = GetModuleHandleA(b"ninput.dll\0".as_ptr());
            let frames = GetProcAddress(user, b"GetPointerFrameTouchpadInfoHistory\0".as_ptr())?;
            let report = GetProcAddress(user, b"ReportWindowContentInertia\0".as_ptr())?;
            let process = GetProcAddress(input, b"ProcessPointerFramesInteractionContext2\0".as_ptr())
                .or_else(|| GetProcAddress(input, 2507usize as *const u8))?;
            let mut context = 0;
            if CreateInteractionContext(&mut context) < 0 {
                return None;
            }
            let driver = Self {
                context,
                frames: mem::transmute::<_, Frames>(frames),
                process: mem::transmute::<_, Process>(process),
                report: mem::transmute::<_, Report>(report),
                output: Box::default(),
                contacts: Vec::new(),
                packets: Vec::new(),
                phase: Phase::Idle,
            };
            let config = INTERACTION_CONTEXT_CONFIGURATION {
                interactionId: INTERACTION_ID_MANIPULATION,
                enable: INTERACTION_CONFIGURATION_FLAG_MANIPULATION
                    | INTERACTION_CONFIGURATION_FLAG_MANIPULATION_TRANSLATION_X
                    | INTERACTION_CONFIGURATION_FLAG_MANIPULATION_TRANSLATION_Y
                    | INTERACTION_CONFIGURATION_FLAG_MANIPULATION_RAILS_X
                    | INTERACTION_CONFIGURATION_FLAG_MANIPULATION_RAILS_Y
                    | INTERACTION_CONFIGURATION_FLAG_MANIPULATION_SCALING
                    | INTERACTION_CONFIGURATION_FLAG_MANIPULATION_ROTATION
                    | INTERACTION_CONFIGURATION_FLAG_MANIPULATION_TRANSLATION_INERTIA,
            };
            let slot = ptr::from_ref(&*driver.output).cast();
            // Screen units: ninput applies the user's pan direction, acceleration,
            // rails and display scaling. egui-winit divides by pixels_per_point once.
            if RegisterOutputCallbackInteractionContext(context, Some(collect), slot) < 0
                || SetInteractionConfigurationInteractionContext(context, 1, &config) < 0
                || SetPropertyInteractionContext(context, INTERACTION_CONTEXT_PROPERTY_MEASUREMENT_UNITS, 1) < 0
                || SetPropertyInteractionContext(context, INTERACTION_CONTEXT_PROPERTY_FILTER_POINTERS, 0) < 0
            {
                return None;
            }
            Some(driver)
        }
    }

    fn read(&mut self, id: u32) -> Option<Batch> {
        let (mut frames, mut fingers) = (0, 0);
        // SAFETY: query dimensions first. The second call receives the exact
        // capacity for this history. Initialize the POD buffer before exposing it.
        unsafe {
            if (self.frames)(id, &mut frames, &mut fingers, ptr::null_mut()) == 0 {
                return None;
            }
            let count = frames.checked_mul(fingers)? as usize;
            if count == 0 {
                return None;
            }
            self.contacts
                .try_reserve(count.saturating_sub(self.contacts.len()))
                .ok()?;
            self.contacts.resize(count, mem::zeroed());
            if (self.frames)(id, &mut frames, &mut fingers, self.contacts.as_mut_ptr()) == 0 {
                return None;
            }
        }
        let count = frames.checked_mul(fingers)? as usize;
        if count == 0 || count > self.contacts.len() {
            return None;
        }
        let motion = self.recognize(frames, fingers)?;
        // SAFETY: skip duplicates only after accepting the *entire* history.
        unsafe { SkipPointerFrameMessages(id) };
        Some(motion)
    }

    fn recognize(&mut self, frames: u32, fingers: u32) -> Option<Batch> {
        let history = self.contacts.get(..frames.checked_mul(fingers)? as usize)?;
        self.packets.clear();
        self.packets.try_reserve(history.len()).ok()?;
        self.packets.extend(history.iter().map(|&touch| POINTER_TYPE_INFO {
            r#type: PT_TOUCHPAD,
            Anonymous: POINTER_TYPE_INFO_0 { touchInfo: touch },
        }));
        // SAFETY: ninput consumes the same newest-first frame layout as user32 returns.
        let hr = unsafe { (self.process)(self.context, frames, fingers, self.packets.as_ptr()) };
        (hr >= 0).then(|| self.output.take())
    }

    fn set_deceleration(&self, value: f32) -> bool {
        // SAFETY: the owning thread holds this live recognizer. A failed override
        // must never hand an already accepted gesture back to DefWindowProc.
        unsafe {
            SetInertiaParameterInteractionContext(self.context, INERTIA_PARAMETER_TRANSLATION_DECELERATION, value) >= 0
        }
    }

    fn advance(&mut self) -> Option<Batch> {
        // SAFETY: called only during the inertia phase of this live context.
        if unsafe { ProcessInertiaInteractionContext(self.context) } < 0 {
            self.stop();
            return None;
        }
        let batch = self.output.take();
        if batch.last().is_some_and(|motion| !motion.in_inertia()) {
            self.transition(Phase::Idle);
        }
        Some(batch)
    }

    fn transition(&mut self, phase: Phase) {
        let old = mem::replace(&mut self.phase, phase);
        if old == phase {
            return;
        }
        // SAFETY: report only the gesture's own window on its owning thread.
        unsafe {
            if let Phase::Glide(window) = old {
                (self.report)(window, 0);
            }
            if let Phase::Glide(window) = phase {
                (self.report)(window, 1);
            }
        }
    }

    fn stop(&mut self) {
        self.transition(Phase::Idle);
        // SAFETY: the context is alive. Stop preserves the recognition settings.
        unsafe { StopInteractionContext(self.context) };
        self.output.take();
        self.contacts.clear();
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.transition(Phase::Idle);
        // SAFETY: the driver uniquely owns the context and still owns the callback slot.
        unsafe { DestroyInteractionContext(self.context) };
    }
}

pub(super) fn init() {
    DRIVER.with(|slot| slot.replace(Driver::new()));
}

pub(super) fn shutdown() {
    DRIVER.with(|slot| slot.take());
}

fn wheel(window: HWND, data: &WindowData, source: TouchpadWheelSource, phase: TouchPhase, x: f32, y: f32) {
    data.send_event(Event::WindowEvent {
        window_id: RootWindowId(WindowId(window)),
        event: WindowEvent::MouseWheel {
            device_id: DEVICE_ID,
            delta: MouseScrollDelta::PixelDelta(PhysicalPosition::new(x.into(), y.into())),
            phase,
            source: Some(source),
        },
    });
}

// User32 calls may dispatch a nested window message. Never borrow the same
// recognizer twice, or call through to the application while it is borrowed.
fn with_driver<T>(f: impl FnOnce(&mut Driver) -> Option<T>) -> Option<T> {
    DRIVER.with(|slot| f(slot.try_borrow_mut().ok()?.as_mut()?))
}

pub(super) fn pointer(window: HWND, data: &WindowData, id: u32, down: bool, primary: bool) -> bool {
    let outcome = with_driver(|driver| {
        match driver.phase.route(window, down, primary) {
            Route::Forward => return None,
            Route::Consume => return Some((false, true, Batch::default())),
            Route::Recognize => (),
        }
        let continuing = driver.phase == Phase::Contact(window) && !(down && primary);
        let interrupted = driver.phase == Phase::Glide(window);
        if !continuing {
            driver.stop();
        }
        let Some(batch) = driver.read(id) else {
            // A rejected initial frame can fall back. After accepting a frame
            // the system converter has no matching down, so cancel instead.
            driver.stop();
            driver.phase = if continuing { Phase::Discard } else { Phase::System };
            return Some((continuing || interrupted, continuing, Batch::default()));
        };
        driver.transition(match batch.last() {
            Some(m) if m.in_inertia() => Phase::Glide(window),
            Some(m) if m.flags & (INTERACTION_FLAG_END | INTERACTION_FLAG_CANCEL) != 0 => Phase::Idle,
            _ => Phase::Contact(window),
        });
        Some((interrupted, true, batch))
    });
    let Some((cancel, consume, batch)) = outcome else {
        return false;
    };
    if cancel {
        wheel(window, data, Touchpad, TouchPhase::Cancelled, 0.0, 0.0);
    }
    for motion in batch.iter() {
        dispatch(window, data, motion);
    }
    consume
}

fn dispatch(window: HWND, data: &WindowData, motion: Motion) {
    if motion.flags & INTERACTION_FLAG_CANCEL != 0 {
        wheel(window, data, Touchpad, TouchPhase::Cancelled, 0.0, 0.0);
        return;
    }
    if motion.flags & INTERACTION_FLAG_BEGIN != 0 {
        super::update_modifiers(window, data);
        wheel(window, data, Touchpad, TouchPhase::Started, 0.0, 0.0);
    }
    // The history batch itself may already contain the first inertia
    // displacement. End contact before it, just as for a later inertia tick.
    let inertia = motion.flags & INTERACTION_FLAG_INERTIA != 0;
    if inertia {
        wheel(window, data, Touchpad, TouchPhase::Ended, 0.0, 0.0);
    }
    if motion.x != 0.0 || motion.y != 0.0 {
        let source = if inertia { Momentum } else { Touchpad };
        wheel(window, data, source, TouchPhase::Moved, motion.x, motion.y);
    }
    if motion.zoom != 0.0 {
        data.send_event(Event::WindowEvent {
            window_id: RootWindowId(WindowId(window)),
            event: WindowEvent::PinchGesture {
                device_id: DEVICE_ID,
                delta: motion.zoom,
                phase: TouchPhase::Moved,
            },
        });
    }
    if motion.rotation != 0.0 && motion.rotation.is_finite() {
        data.send_event(Event::WindowEvent {
            window_id: RootWindowId(WindowId(window)),
            event: WindowEvent::RotationGesture {
                device_id: DEVICE_ID,
                delta: motion.rotation,
                phase: TouchPhase::Moved,
            },
        });
    }
    if !inertia && motion.flags & INTERACTION_FLAG_END != 0 {
        wheel(window, data, Touchpad, TouchPhase::Ended, 0.0, 0.0);
    }
}

/// Advance at most once per requested display frame, never on a polling timer.
pub(super) fn paint(window: HWND, data: &WindowData) {
    let output = with_driver(|driver| {
        if driver.phase != Phase::Glide(window) {
            return None;
        }
        Some((driver.advance()?, driver.phase == Phase::Glide(window)))
    });
    if let Some((batch, running)) = output {
        if running {
            data.window_state_lock().redraw_requested = true;
        }
        for motion in batch.iter() {
            if motion.flags & INTERACTION_FLAG_CANCEL == 0 && (motion.x != 0.0 || motion.y != 0.0) {
                wheel(window, data, Momentum, TouchPhase::Moved, motion.x, motion.y);
            }
        }
    }
}

pub(super) enum Stop {
    Window,
    Inertia,
    Capture(u32),
}

pub(super) fn cancel(window: HWND, data: &WindowData, reason: Stop) -> bool {
    let active = with_driver(|driver| {
        let contact = driver.phase == Phase::Contact(window);
        if !contact && driver.phase != Phase::Glide(window) {
            return None;
        }
        match reason {
            Stop::Inertia if contact => return None,
            Stop::Capture(id) => {
                // A late capture notification for an already lifted finger
                // must not kill a glide or a new gesture in the same window.
                let newest = driver.contacts.first()?.pointerInfo.frameId;
                let lost = driver
                    .contacts
                    .iter()
                    .map(|t| &t.pointerInfo)
                    .take_while(|p| p.frameId == newest)
                    .find(|p| p.pointerId == id)?;
                if !contact || lost.pointerFlags & POINTER_FLAG_INCONTACT == 0 {
                    return None;
                }
            }
            _ => (),
        }
        driver.stop();
        if contact {
            driver.phase = Phase::Discard;
        }
        Some(())
    })
    .is_some();
    if active {
        wheel(window, data, Touchpad, TouchPhase::Cancelled, 0.0, 0.0);
    }
    active
}

pub(crate) fn set_touchpad_deceleration(window: RootWindowId, value: f32) {
    with_driver(|driver| {
        if matches!(driver.phase, Phase::Contact(hwnd) if window == RootWindowId(WindowId(hwnd)))
            && value.is_finite()
            && value > 0.0
        {
            driver.set_deceleration(value);
        }
        Some(())
    });
}

pub(crate) fn stop_touchpad_inertia(window: RootWindowId) {
    with_driver(|driver| {
        if matches!(driver.phase, Phase::Glide(hwnd) if window == RootWindowId(WindowId(hwnd))) {
            driver.stop();
        }
        Some(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::{HANDLE, POINT};
    use windows_sys::Win32::UI::Controls::{POINTER_DEVICE_INFO, POINTER_DEVICE_TYPE_TOUCH_PAD};
    use windows_sys::Win32::UI::Input::Pointer::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetDesktopWindow;

    #[test]
    fn a_gesture_has_one_converter_even_when_a_frame_is_rejected() {
        for (phase, route) in [(Phase::System, Route::Forward), (Phase::Discard, Route::Consume)] {
            assert_eq!(phase.route(1, false, false), route);
            assert_eq!(phase.route(1, true, false), route);
            assert_eq!(phase.route(1, true, true), Route::Recognize);
        }
        assert_eq!(Phase::Glide(1).route(1, false, false), Route::Consume);
        assert_eq!(Phase::Glide(1).route(2, true, true), Route::Recognize);
        assert_eq!(Phase::Contact(1).route(2, false, false), Route::Forward);
    }

    #[test]
    fn grouped_reversal_is_not_a_net_delta_or_a_single_phase() {
        let mut batch = Batch::default();
        for (flags, y) in [
            (INTERACTION_FLAG_BEGIN, -100.0),
            (0, 15.0),
            (INTERACTION_FLAG_INERTIA, 0.0),
        ] {
            batch.push(Motion {
                flags,
                y,
                ..Motion::default()
            });
        }
        assert_eq!(batch.iter().map(|m| m.y).collect::<Vec<_>>(), [-100.0, 15.0, 0.0]);
        assert!(batch.last().unwrap().in_inertia());
        batch.push(Motion {
            flags: INTERACTION_FLAG_INERTIA | INTERACTION_FLAG_END,
            ..Motion::default()
        });
        assert!(!batch.last().unwrap().in_inertia());
    }

    #[test]
    fn nested_entry_does_not_reborrow_a_running_recognizer() {
        DRIVER.with(|slot| {
            let _owned = slot.borrow_mut();
            assert!(with_driver(|_| Some(())).is_none());
            stop_touchpad_inertia(RootWindowId(WindowId(1)));
        });
    }

    fn device() -> Option<HANDLE> {
        let mut count = 0;
        // SAFETY: local metadata query only. No input injection, window or focus change.
        unsafe {
            if GetPointerDevices(&mut count, ptr::null_mut()) == 0 {
                return None;
            }
            let mut devices = vec![mem::zeroed::<POINTER_DEVICE_INFO>(); count as usize];
            if GetPointerDevices(&mut count, devices.as_mut_ptr()) == 0 {
                return None;
            }
            devices
                .iter()
                .find(|d| d.pointerDeviceType == POINTER_DEVICE_TYPE_TOUCH_PAD)
                .map(|d| d.device)
        }
    }

    /// Run against ninput itself, never through the desktop input queue. Windows
    /// validates the source device in each packet, so this requires a PTP host.
    #[test]
    #[ignore = "requires Win11 with a precision touchpad and pan/zoom enabled"]
    fn native_pan_recontact_and_pinch() {
        assert!(super::super::set_touchpad_thread(true));
        let mut driver = Driver::new().expect("Win11 touchpad recognition");
        let device = device().expect("precision touchpad");
        let mut direction = 0.0;
        for round in 0..13 {
            let pinch = round == 12;
            let sign = if round % 2 == 0 { 1 } else { -1 };
            let mut total = Motion::default();
            for i in 0..=12 {
                for finger in 0..2 {
                    // SAFETY: all-zero is valid for this POD structure.
                    let mut touch: POINTER_TOUCH_INFO = unsafe { mem::zeroed() };
                    let p = &mut touch.pointerInfo;
                    p.pointerType = PT_TOUCHPAD;
                    p.sourceDevice = device;
                    p.hwndTarget = unsafe { GetDesktopWindow() };
                    p.pointerId = finger + 1;
                    p.frameId = 1 + round * 20 + i;
                    p.dwTime = 10000 + p.frameId * 10;
                    p.historyCount = 1;
                    p.pointerFlags = POINTER_FLAG_CONFIDENCE
                        | match i {
                            0 => POINTER_FLAG_NEW | POINTER_FLAG_DOWN | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
                            12 => POINTER_FLAG_UP,
                            _ => POINTER_FLAG_UPDATE | POINTER_FLAG_INRANGE | POINTER_FLAG_INCONTACT,
                        };
                    if finger == 0 {
                        p.pointerFlags |= POINTER_FLAG_PRIMARY;
                    }
                    let delta = sign * i.min(11) as i32 * 100;
                    let side = if finger == 0 { -1 } else { 1 };
                    p.ptPixelLocation = POINT { x: 640, y: 480 };
                    p.ptPixelLocationRaw = p.ptPixelLocation;
                    p.ptHimetricLocation = POINT {
                        x: 5000 + side * (1900 + if pinch { delta } else { 0 }),
                        y: 3000 + if pinch { 0 } else { delta },
                    };
                    p.ptHimetricLocationRaw = p.ptHimetricLocation;
                    driver.contacts.insert(finger as usize, touch);
                }
                // A lift is a separate WM_POINTERUP, not part of an UPDATE history.
                if round % 2 == 1 && i < 11 && i % 3 != 0 {
                    continue;
                }
                let batch = driver
                    .recognize(driver.contacts.len() as u32 / 2, 2)
                    .unwrap_or_else(|| panic!("history rejected in round {round}, frame {i}"));
                driver.contacts.clear();
                // Match the host: change the profile after recognition starts,
                // without restarting the contacts or manufacturing momentum.
                if i == 6 && !pinch {
                    assert!(driver.set_deceleration(if round % 2 == 0 { 0.0013 } else { 0.00264 }));
                }
                for motion in batch.iter() {
                    total.flags |= motion.flags;
                    total.y += motion.y;
                    total.zoom += motion.zoom;
                    assert_eq!(motion.x, 0.0);
                }
            }
            assert_ne!(total.flags & INTERACTION_FLAG_BEGIN, 0);
            if pinch {
                assert!(total.zoom > 0.0 && total.y == 0.0, "{total:?}");
            } else {
                assert_ne!(total.flags & INTERACTION_FLAG_INERTIA, 0, "{total:?}");
                assert!(total.y.abs() > 10.0 && total.zoom == 0.0, "{total:?}");
                if round > 0 {
                    assert!(total.y * direction < 0.0, "{total:?}");
                }
                direction = total.y;
            }
            if round == 0 {
                // Tick the native engine to completion without reporting any
                // inertia for another application's window or injecting input.
                let mut coast = 0.0;
                let start = std::time::Instant::now();
                loop {
                    assert!(start.elapsed().as_secs() < 5, "inertia did not end");
                    std::thread::sleep(std::time::Duration::from_millis(12));
                    let batch = driver.advance().expect("valid inertia clock");
                    coast += batch.iter().map(|m| m.y).sum::<f32>();
                    if batch.last().is_some_and(|m| !m.in_inertia()) {
                        break;
                    }
                }
                assert!(coast * direction > 0.0);
            }
            driver.stop();
            assert!(driver.output.take().last().is_none());
        }
        assert!(super::super::set_touchpad_thread(false));
    }
}
