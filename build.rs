use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CC");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();

    // ONNX Runtime's CoreML execution provider is Objective-C++ and uses `@available`, which
    // clang lowers to calls to `___isPlatformVersionAtLeast` from its compiler-rt archive.
    // rustc does not link that archive, so linking the statically embedded ONNX Runtime fails
    // with "Undefined symbols: ___isPlatformVersionAtLeast" on macOS release builds.
    if target_os == "macos" && std::env::var_os("CARGO_FEATURE_LOCAL_EMBEDDER").is_some() {
        link_macos_compiler_rt();
    }

    // Windows: embed a manifest enabling Common Controls v6 and Per-Monitor V2 DPI awareness,
    // plus the application icon compiled by the Windows resource compiler (`rc.exe`).
    // Milestone 4 ships the actual Win32 GUI; the hooks live here so both resources are part
    // of every Windows binary.
    if target_os == "windows" {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let manifest = manifest_dir.join("build/windows-app.manifest");
        if manifest.is_file() {
            println!("cargo:rerun-if-changed={}", manifest.display());
            println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
            println!(
                "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
                manifest.display()
            );
        }

        let rc_file = manifest_dir.join("build/yania.rc");
        let icon = manifest_dir.join("assets/yania.ico");
        if rc_file.is_file() && icon.is_file() {
            println!("cargo:rerun-if-changed={}", rc_file.display());
            println!("cargo:rerun-if-changed={}", icon.display());
            compile_windows_icon(&rc_file);
        }
    }
}

fn link_macos_compiler_rt() {
    let cc = std::env::var("CC").unwrap_or_else(|_| "cc".to_string());
    let Ok(output) = Command::new(&cc)
        .arg("--print-file-name=libclang_rt.osx.a")
        .output()
    else {
        println!(
            "cargo:warning=yania: could not run `{cc}` to locate libclang_rt.osx.a; \
             linking the embedded ONNX Runtime may fail with undefined ___isPlatformVersionAtLeast"
        );
        return;
    };

    let reported = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let path = Path::new(&reported);
    if !output.status.success() || !path.is_file() {
        println!(
            "cargo:warning=yania: libclang_rt.osx.a not found via `{cc}`; \
             linking the embedded ONNX Runtime may fail with undefined ___isPlatformVersionAtLeast"
        );
        return;
    }

    // `rustc-link-arg` lands after all rlibs on the linker command line, so the archive is
    // scanned while the ONNX Runtime symbol is still undefined (archive order matters).
    println!("cargo:rustc-link-arg={}", path.display());
}

/// Compile `build/yania.rc` (application icon, resource ID 1) into `$OUT_DIR/yania.res` and
/// link the resource into the binary. Uses the Windows SDK `rc.exe` directly: no extra crate.
///
/// `rc.exe` relative paths in the `.rc` file have historically anchored at the process working
/// directory rather than the `.rc` file's directory, so the compiler is invoked with the
/// `.rc` file's directory as its working directory (`../assets/yania.ico` then resolves
/// correctly under either interpretation). A missing `rc.exe` is a warning, not an error, so
/// local cross-checks without a Windows SDK still progress.
fn compile_windows_icon(rc_file: &Path) {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default());
    let res_file = out_dir.join("yania.res");

    let Some(rc_exe) = find_rc_exe() else {
        println!(
            "cargo:warning=yania: rc.exe not found; the executable will use the default \
             application icon (install the Windows SDK or add rc.exe to PATH)"
        );
        return;
    };

    let work_dir = rc_file.parent().unwrap_or_else(|| Path::new("."));
    let output = Command::new(&rc_exe)
        .current_dir(work_dir)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_file)
        .arg(rc_file)
        .output();

    match output {
        Ok(output) if output.status.success() && res_file.is_file() => {
            // .res files are valid linker inputs; adding one embeds the icon resource.
            println!("cargo:rustc-link-arg-bins={}", res_file.display());
        }
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let stdout = String::from_utf8_lossy(&output.stdout);
            println!(
                "cargo:warning=yania: rc.exe failed to compile {} (status {}); the executable \
                 will use the default application icon: {}{}",
                rc_file.display(),
                output.status,
                stdout.trim(),
                stderr.trim()
            );
        }
        Err(error) => {
            println!(
                "cargo:warning=yania: failed to run rc.exe ({}); the executable will use the \
                 default application icon",
                error
            );
        }
    }
}

/// Locate `rc.exe`: the `RC` environment override, then `PATH`, then the Windows SDK.
fn find_rc_exe() -> Option<PathBuf> {
    if let Some(rc) = std::env::var_os("RC") {
        let path = PathBuf::from(rc);
        if path.is_file() {
            return Some(path);
        }
    }

    if let Ok(output) = Command::new("where").arg("rc.exe").output() {
        if output.status.success() {
            let found = String::from_utf8_lossy(&output.stdout);
            if let Some(line) = found.lines().map(str::trim).find(|line| !line.is_empty()) {
                let path = PathBuf::from(line);
                if path.is_file() {
                    return Some(path);
                }
            }
        }
    }

    // Standard Windows SDK layout: <Kits>\10\bin\<version>\x64\rc.exe (newest version wins).
    let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut versions: Vec<PathBuf> = std::fs::read_dir(kits)
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    versions.sort();
    versions.reverse();
    versions
        .into_iter()
        .map(|version| version.join("x64").join("rc.exe"))
        .find(|candidate| candidate.is_file())
}
