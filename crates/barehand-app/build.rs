//! Link the Windows executable and embed its icon and version resource.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn search_rc() -> Option<PathBuf> {
    if let Some(path) = env::var_os("BAREHAND_RC").map(PathBuf::from)
        && path.is_file()
    {
        return Some(path);
    }
    let mut roots = Vec::new();
    if let Some(dir) = env::var_os("WindowsSdkDir").map(PathBuf::from) {
        roots.push(dir.join("bin"));
    }
    roots.push(PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin"));
    roots.push(PathBuf::from(r"C:\Program Files\Windows Kits\10\bin"));
    for root in roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        let mut versions: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        versions.sort();
        for version in versions.into_iter().rev() {
            let candidate = version.join("x64").join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn sdk_includes(rc: &Path) -> Vec<PathBuf> {
    let Some(version_dir) = rc.parent().and_then(Path::parent) else {
        return Vec::new();
    };
    let Some(version) = version_dir.file_name() else {
        return Vec::new();
    };
    let Some(sdk) = version_dir.parent().and_then(Path::parent) else {
        return Vec::new();
    };
    let include = sdk.join("Include").join(version);
    vec![include.join("um"), include.join("shared")]
}

fn main() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    println!("cargo:rerun-if-changed=assets/barehand.rc");
    println!("cargo:rerun-if-changed=assets/barehand.ico");
    let rc = search_rc().unwrap_or_else(|| {
        panic!("rc.exe was not found. Install the Windows SDK or set BAREHAND_RC to the resource compiler.")
    });
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR is set")).join("barehand.res");
    let mut command = Command::new(&rc);
    command.arg("/nologo").arg("/fo").arg(&out);
    for include in sdk_includes(&rc) {
        if include.is_dir() {
            command.arg("/I").arg(include);
        }
    }
    command.arg("assets/barehand.rc");
    command.current_dir(env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is set"));
    let status = command.status().expect("rc.exe can be started");
    assert!(status.success(), "rc.exe failed to compile assets/barehand.rc");
    println!("cargo:rustc-link-arg-bins={}", out.display());

    // Keep the MSVC startup code and VCRuntime static, but import Windows 11's UCRT.
    // Limit this choice to the shipped EXE, not build tools or dependencies.
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
        && env::var("CARGO_CFG_TARGET_FEATURE").is_ok_and(|features| features.split(',').any(|f| f == "crt-static"))
    {
        println!("cargo:rustc-link-arg-bin=barehand=/NODEFAULTLIB:libucrt.lib");
        println!("cargo:rustc-link-arg-bin=barehand=/DEFAULTLIB:ucrt.lib");
    }
}
