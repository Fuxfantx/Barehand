# Building and testing Barehand

Build on **Windows 11**, using either an x64 or an ARM64 host. The desktop app is native Windows software. A Linux Rust toolchain in WSL alone is not sufficient. All checks below run locally. The repository does not run GitHub Actions or distribute binary releases.

## Set up once

1. Install [Rust with rustup](https://rustup.rs/). The [toolchain file](../rust-toolchain.toml) selects Rust 1.100.1, Clippy, rustfmt and both Windows MSVC targets. Run `rustc --version` from this checkout to activate it.
2. Install Visual Studio Build Tools with the C++ tools, the MSVC libraries for the target architectures and a Windows SDK. If the build cannot find `rc.exe`, set `BAREHAND_RC` to its full path. The [resource build script](../crates/barehand-app/build.rs) looks under `WindowsSdkDir` and the standard Windows Kits directories.
3. Install [Git for Windows](https://git-scm.com/download/win). Shell tests use an installed PowerShell 7 or Windows PowerShell 5.1. The system WebView2 Runtime is needed to try the browser tabs.
4. Run `cargo fetch --locked` to populate the Cargo cache. Add `--offline` on later runs if needed. UPX, OpenSSL and signing credentials are **not** build prerequisites.

## Build and run

```powershell
# Native host, debug profile
cargo build --locked -p barehand-app
$env:BAREHAND_HOME = Join-Path $env:TEMP ('barehand-dev-' + [guid]::NewGuid())
.\target\debug\barehand.exe
```

Use a new PowerShell window for the test. The environment variable redirects files, not Windows Credential Manager. Close any running Barehand GUI first: a normal second launch focuses the existing window even with a different data directory. For repeatable visual tests, set `$env:BAREHAND_QA_DPR = '1'` before starting a debug build. This forces 1:1 scaling, skips the splash and uses a separate QA window mutex. Unset it when testing native DPI and monitor changes.

To cross-build or to build both targets:

```powershell
cargo build --locked -p barehand-app --target aarch64-pc-windows-msvc --target x86_64-pc-windows-msvc
```

With an explicit target, the output is `target/<target>/debug/barehand.exe`. On both MSVC targets, `barehand.exe` links VCRuntime statically and imports the Windows 11 UCRT. The repository leaves build concurrency to Cargo. See [local packaging](packaging-and-brand.md) for an optimized build.

## Fiatlux (opt-in)

Plain `cargo build` selects the `barehand-*` workspace members. The app depends on the private `fiatlux` crate only when the feature is enabled. `--workspace` includes the crate for checks but does not enable the app feature. `--all-features` **does** enable it. Leave it off for ordinary releases.

```powershell
cargo test --locked -p fiatlux
cargo test --locked -p barehand-app --features fiatlux
cargo run --locked -p barehand-app --features fiatlux
```

In Settings → Barehand → Fiatlux, select a local folder to discover supported GGUF files. Preferences live in `fiatlux.json` under the Barehand data root, not in provider configuration. General → Side Chat adds Local, and automatic naming can use the local default. The default model and Skel folders are `models` and `skels` under the same root. Load opens and indexes the shards for on-demand reads, Cancel stops the job, and Eject releases the files. Local favourites use the picker’s existing star. CPU, GPU and NPU busy times are system-wide; RAM is the app working set. Power is the Windows Energy Meter SoC/package reading in watts, or a dash when unavailable. The Snapdragon NPU switch saves a preference only. Local inference is not available: the app shows a toast instead of forwarding a local request. Neither build requires models or an SDK.

## Test the layer you changed

```powershell
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked -p egui -p winit --lib
```

The first command runs workspace tests, including real PowerShell children, temporary Git repositories and local loopback HTTP fixtures. It requires no live model credentials. The third command covers the patched UI dependencies excluded from the workspace. To narrow the loop, run a single suite, for example `cargo test --locked -p barehand-app --lib gui::markdown::tests`.

| Change | Extra checks |
| --- | --- |
| Text, layout or input | Try 100%, 125%, 150% and 200% scaling. Mix Latin paths, CJK, underscores and descenders. Check selection and links after wrapping. For touchpad changes test repeated pulls at both ends, recontact and streaming output. |
| Session or transcript I/O | Use temporary data. Cover an existing turn, interrupted writes, invalid UTF-8, concurrent edits, failed branch creation, Trash and restore. |
| Transport or provider | Exercise delayed headers, split UTF-8, cancellation, incomplete events, a lost connection both before and after visible output, and response limits. Do not call a live model in automated tests. |
| Windows integration | Build for the other target. `cargo check --locked -p barehand-app --target aarch64-pc-windows-msvc` checks the ARM64 code on x64; it is not a device test. |

Some tests need an interactive Windows session, a specific device, or extra time. Select them explicitly rather than running every ignored test; some ignored entries are helper processes started by their parent test.

```powershell
# Precision touchpad present, pan and zoom enabled
cargo test --locked -p winit --lib native_pan_recontact_and_pinch -- --ignored
# Real pseudoconsole sessions
cargo test --locked -p barehand-terminal --test pty -- --ignored --test-threads=1
cargo test --locked -p barehand-app --lib -- shell_shared::tests workbench::tests --ignored --test-threads=1
# Headless text/layout fixtures, not desktop GPU frame times
cargo test --locked -p barehand-app --lib menubar_frame_cost_at_twenty_thousand -- --ignored --nocapture --test-threads=1
cargo test --locked -p barehand-app --lib -- twenty_thousand_turns_only structural_cache_reuses_twenty --nocapture --test-threads=1
cargo test --locked -p barehand-app --lib perf10_code_block_render -- --ignored --nocapture
# Search budgets, appended journals and cancellation; reviewed rewind vs. explicit restore
cargo test --locked -p barehand-app --lib -- gui::search::tests rewind::tests
cargo test --locked -p barehand-snapshot --lib restore::tests
```

For timing comparisons, build both revisions with the same test profile, use independent binaries and alternate their runs on the same host. Separate first layout from steady scrolling. Check row geometry, hit counts and skipped rows before comparing times. A faster frame with missing content is a regression. The debug-only `BAREHAND_QA_TEX_REPORT` accepts a file path for a one-shot allocator and texture inventory; clear the variable for ordinary runs.

## Dependencies and review

The workspace depends on local SolidCraft crates by path. It patches egui and winit through the root manifest. Do not replace these directories with `cargo vendor`; follow the [vendor guide](../vendor/README-solidcraft.md). Keep changes to generated outlines, theme tables and upstream formatting out of unrelated diffs. For a single hand-written file use `rustfmt --edition 2024 --config skip_children=true --check` followed by its path.

The [dependency policy](../deny.toml) rejects wildcard requirements, unapproved sources and licenses, and native OpenSSL and SQLite dependencies. Run `cargo deny check` with a current advisory database, or `cargo deny --offline --locked check licenses bans sources` for the checks that do not require one. Multiple versions of a transitive dependency are warnings to review, not a reason to replace a fork automatically.

Barehand is not currently accepting external pull requests. You can [report a bug](../CONTRIBUTING.md#reporting-a-bug) or [work on your own copy](../CONTRIBUTING.md#working-on-your-own-copy).
