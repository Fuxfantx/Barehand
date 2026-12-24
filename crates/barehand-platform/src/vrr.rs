//! Variable-refresh-rate plumbing that belongs to the host, not to egui.
//!
//! Barehand follows the FreeHand 14 rules: disable DXGI's vblank virtualization once before the
//! swap chain exists, and request the DWM compositor boost only while the pointer is being
//! dragged or the wheel is turning. The host pairs every request with a release and has a
//! watchdog for a missing release; this module only exposes the two native calls.

use windows::Win32::Graphics::DirectComposition::DCompositionBoostCompositorClock;
use windows::Win32::Graphics::Dxgi::DXGIDisableVBlankVirtualization;

/// Turn off vblank virtualization for this process. Call once before creating the swap chain.
pub fn disable_vblank_virtualization() -> Result<(), String> {
    // SAFETY: the call has no pointer arguments and is process-wide.
    unsafe { DXGIDisableVBlankVirtualization() }.map_err(|error| error.message())
}

/// Ask DWM to boost its compositor clock for interactive input.
pub fn set_compositor_boost(enable: bool) -> Result<(), String> {
    // SAFETY: the call takes only a boolean and is process-wide.
    unsafe { DCompositionBoostCompositorClock(enable) }.map_err(|error| error.message())
}
