# Local packaging and artwork

Build Barehand on Windows 11 using the [Windows build prerequisites](development.md#set-up-once). For personal use, run the executable produced by Cargo. Compression, signing and creating an archive are optional.

## 1. Build for your PC

Choose the first command for Windows on Arm or the second for Intel and AMD PCs. The executable is `target\<target>\release\barehand.exe`.

```powershell
cargo build --locked --release -p barehand-app --target aarch64-pc-windows-msvc
cargo build --locked --release -p barehand-app --target x86_64-pc-windows-msvc
```

The release profile uses optimization level 3, full (`fat`) LTO, one code generation unit, abort-on-panic and stripped symbols. Incremental compilation is off. Avoid `target-cpu=native` when distributing the binary to other machines.

Keep `+crt-static` on both MSVC targets, including when setting `RUSTFLAGS` (which overrides Cargo config). [build.rs](../crates/barehand-app/build.rs) switches only the `barehand` binary from `libucrt.lib` to the Windows 11 `ucrt.lib` import library, keeping VCRuntime static. Before packing, check `dumpbin /dependents` on the linker output for `api-ms-win-crt-*` imports and no `VCRUNTIME*.dll` or `MSVCP*.dll`.

Check `icacls .` before running a build from a restricted workspace. A directory with an inheritable `Low Mandatory Level` can label every new executable **Low**, even after signing. The program then cannot update a normal `%USERPROFILE%\.barehand` (Windows error 5). Build and test with `--target-dir "$env:LOCALAPPDATA\BarehandBuild"` and publish to a normal user directory instead. Do not relax the profile ACL or run as administrator.

## 2. Optional compression

Keep the linker output intact. Use a new staging directory and UPX with support for the target architecture. This example uses ARM64; substitute the x64 target and file names for an x64 build.

```powershell
New-Item -ItemType Directory -Force dist | Out-Null
upx --ultra-brute -o dist\barehand-arm64-packed.exe target\aarch64-pc-windows-msvc\release\barehand.exe
if ($LASTEXITCODE) { throw 'Compression failed' }
upx -t dist\barehand-arm64-packed.exe
if ($LASTEXITCODE) { throw 'Packed file failed its integrity check' }
```

## 3. Optional Authenticode signing

If your organization operates a private code-signing CA, run [SIGN-BUILD.ps1](../SIGN-BUILD.ps1) from the repository root to sign a local build. Use a trusted Windows host with OpenSSL 3, the Windows SDK's SignTool and an existing trust policy for that CA. No signing identity is included in this repository. Do not install a root certificate just to run Barehand.

Supply your own CA certificate, private key and OpenSSL request profile from a protected location. The profile needs a non-interactive `[req]` section with your signing identity and a `[v3_leaf]` extension section with `CA:FALSE`, `digitalSignature` and `codeSigning`. Set `$fingerprint` to the independently verified SHA-256 digest of the CA certificate's DER bytes (64 hex digits without separators).

```powershell
.\SIGN-BUILD.ps1 -InputExe .\dist\barehand-arm64-packed.exe `
    -OutputExe .\dist\barehand-arm64-signed.exe `
    -RootCertificate $caCertificate -RootKey $caKey -LeafProfile $profilePath -RootSha256 $fingerprint
```

The script issues a 24-hour RSA-3072 leaf, signs a copy, requests a DigiCert RFC 3161 timestamp and verifies the result. It does not change the Windows trust store. SignTool receives a temporary PFX password as a process argument, so use a private host without command tracing. Sign after compression: repacking invalidates the signature.

## 4. Check a portable copy

1. Verify the PE architecture, version resource and Authenticode timestamp where applicable. Run `--help` and an ACP `initialize` exchange **from the final location** with a temporary `BAREHAND_HOME` in a normal user directory. Exercise `session/new`, `session/list` and `session/delete`; verify the session moved from `sessions` to `trash`. Initialization alone does not test write access.
2. Include `barehand.exe`, [LICENSE-MIT](../LICENSE-MIT), [NOTICE](../NOTICE), [ATTRIBUTION.md](../ATTRIBUTION.md), [LICENSES/](../LICENSES/) and the applicable third-party license texts. Keep credentials and user data out of the archive.
3. Extract the archive into a fresh directory. Compare the executable's SHA-256 hash with the original and launch it on the target PC.
4. Keep SHA-256 checksums for the final files beside the archive. Do not commit the archive, executable, signing key or temporary credentials to the repository.

## Updating the artwork

Use the same Rust renderer as the welcome screen. The lockup, lettering and icon are derived from geometry, not a locally installed logo font.

```powershell
# Regenerate the executable icon
cargo run --locked -p barehand-ui --example brand_icon
# Regenerate the light and dark README headers
cargo run --locked -p barehand-ui --example brand_tagline_barehand -- --readme
# Export just the transparent tagline
cargo run --locked -p barehand-ui --example brand_tagline_barehand
```

The renderer uses the vector paths in [brand_data.rs](../crates/barehand-ui/src/brand_data.rs) and the colors and transforms in [brand.rs](../crates/barehand-ui/src/brand.rs). The symbol is mirrored together with its gradients, while the lettering retains its original orientation. Check both light and dark variants after regenerating the headers. See [attribution](../ATTRIBUTION.md) for the artwork's origins and license.
