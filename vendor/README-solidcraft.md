# Vendored UI dependencies

Barehand uses the Windows parts of [SolidCraft](https://github.com/tangency-labs/solidcraft) and its egui and winit forks. The snapshot comes from `42ca4890`. The kit is not published as a self-contained crates.io dependency: its path dependencies and workspace patches must resolve together. Barehand therefore checks in the required sources, uses explicit paths for SolidCraft and applies the egui and winit overrides in the [workspace manifest](../Cargo.toml).

| Tree | Contents | License | Why it differs from upstream |
| --- | --- | --- | --- |
| [solidcraft](solidcraft/) | `color`, `theme`, `ui-registry`, `ui-intent`, `panel-layout`, `icon-svg`, `ui-text`, `ui-text-macros`, `space-mouse`, `ui-kit` | MIT or Apache-2.0 | Standalone manifests; no CAD renderer or brand assets. |
| [egui](egui/) | `egui` 0.37, `egui-winit`, `egui-wgpu`, `epaint`, `epaint_default_fonts`, `emath`, `ecolor` | MIT or Apache-2.0 | Reduced workspace, native input routing, text layout, selection, motion and memory patches. |
| [winit](winit/) | Windowing fork 0.30.13 | Apache-2.0 | Windows gesture recognition and event source tags. Upstream examples and standalone tests are not part of this copy. |

The original licenses and notices are kept alongside the source and in [LICENSES](../LICENSES/). SolidCraft's `LICENSE-BRAND` artwork, application icon and theme masters are not distributed. See [attribution](../ATTRIBUTION.md) for the origin of Barehand's artwork.

## Integration contracts

### SolidCraft and rendering

- Workspace-inherited versions and paths are made explicit. The kit does not need the CAD viewport, GPU blur or scene renderer. Barehand owns its wgpu device and uses the non-blurring UI path. The kit's clipboard dependency is text-only; Barehand handles image paste in its Windows layer.
- Barehand loads installed Windows text faces rather than enabling the kit's `default_fonts`. The `experimental` egui feature exposes the widget-style API for the text-field theme. Keep the kit's generated tables separate from application styling.
- In epaint, read-only font blobs, lazy face loading and the single-channel coverage atlas avoid copying whole system fonts. Color glyphs can promote the atlas to RGBA. Borrowed plain text and owned layout jobs share the same cache key, including wrapping, line height and format. The galley cache enforces entry and estimated byte budgets on insertion. A translation-only `TextShape` transform must not clone a shared galley.
- `TextFormat::baseline_from_center` is optional and participates in hashing. `text_layout.rs` snaps the section baseline before tessellating glyphs, underlines and strikes. `egui/src/widget_text.rs` leaves the override unset for ordinary widgets. Markdown reuses source row meshes; do not move glyph quads after layout or align code to the ink bounds of individual words.
- `emath::easing::ui_standard`, area and popup transitions, and scrollbars share the UI motion curve. Keep popup transforms out of hit testing. Label selection, delayed copy and the animated caret depend on consistent row geometry across passes.

### Windows input and scroll areas

- `winit/src/event.rs` adds `MouseWheel::source`; backend constructors without precise phase data leave it unset. The Windows event loop supports quiet window moves and explicit touchpad registration. Only warnings and errors are retained from tracing in release builds.
- `platform_impl/windows/event_loop/touchpad_wheel.rs` feeds complete touchpad frame histories to [Windows Interaction Context](https://learn.microsoft.com/en-us/windows/win32/input-precisiontouchpad/precision-touchpad-guide). The `windows-sys` interaction-context feature provides the basic bindings. Newer exports are optional. Advance inertia on requested paints and report its state to Windows. On the compatibility path, forward the **whole** gesture to `DefWindowProc`. Never skip a frame and then ask the default converter to reconstruct that gesture.
- On Windows, `egui-winit` only emits keyboard text when Windows supplies characters. Never fall back to a printable logical key on an IME-consumed keystroke; composition commits are separate. The host reserves Win+Space for the system input switcher.
- `egui-winit` carries packet timestamps and distinguishes native finger input from system momentum. Momentum keeps the finger gesture’s axis; changing devices or losing focus must not carry over a scroll tail. A native release must not start a second synthetic glide. When a viewport absorbs inertia, only its own window may stop the driver. Cover capture loss, recontact, pinch and ordinary mouse input when changing this path.
- `input_state`, `context.rs`, `containers/scroll_area.rs` and `scroll_physics.rs` handle ordered packets, nested wheel priority, fractional offsets, bounded rubber bands and follow intent. Layout, clipping and hit testing must use the same offset. Discard passes reuse input without advancing physics twice. Spring return and unwinding cannot contribute free coasting velocity.
- `containers/scroll_area.rs` exposes `scroll_bar_hold_until` and `scroll_bar_fade` so a hand-scrolled list's own bar (the sidebar's) keeps the same visible interval and the same fade as egui's bars: one affordance, one implementation. The 0.34 s fade and 1.02 s idle hold stay the single source.
- Windows mouse button messages carry signed client coordinates even without a preceding move. Forward those coordinates before the button. In egui, resolve each press against the previous widget registry, independently of the last hover or release in the batch. Resolve touch-only scrolling and mouse selection at hit time, not from the device's lifetime touch history.
- Label selection uses the previous pass's visible galleys to resolve both endpoints before walking the new layout in document order. Virtualized blocks reserve stable auto IDs. Keep the selected span available for copying when it leaves the viewport, without widening the paint clip or registering off-screen hit targets.
- `text_selection/visuals.rs` fills each connected, rounded selection by walking its two sides top to bottom. Dragging only splits the fill at the hovered row's colour boundaries. A short line or newline must leave the same empty margin before and after release.
- Single-line fields clip both glyph passes to the text slot. The selection shares the multi-line outline but uses its own mesh and the field's visible padding, so the optically lifted top and final rounded corner are not cut off at the text atom. A selection continuing beyond the viewport stays clipped. The caret retains its own edge allowance.

## Updating the snapshot

1. Compare a clean upstream checkout at the recorded revision with this tree. Keep the original license files. Do not run `cargo vendor` over this directory.
2. Bring over only required crates. Review manifests, code generation inputs and target-specific dependencies; the parent workspace owns the patches. Reapply integrations by contract, not by blindly replaying old diffs. Inspect changes to `Cargo.lock` separately.
3. Run these commands from the project root on Windows:

   ```powershell
   cargo test --locked --workspace
   cargo test --locked -p egui -p winit --lib
   cargo test --locked -p barehand-app --lib gui::markdown::tests
   cargo test --locked -p barehand-app --lib gui::conversation::tests
   ```

   On a Windows 11 computer with a precision touchpad, also run `cargo test --locked -p winit --lib native_pan_recontact_and_pinch -- --ignored`. For epaint’s Windows font and layout fixtures run `cargo test --manifest-path vendor/egui/Cargo.toml -p epaint --lib` in a disposable copy. The nested workspace has separate lockfile resolution.
4. Check both Windows architectures locally, refresh these notes and verify [packaging notices](../docs/packaging-and-brand.md). A diff against the previous Barehand commit alone is not a provenance check.
