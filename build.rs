use std::path::Path;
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

    // Windows: embed a manifest enabling Common Controls v6 and Per-Monitor V2 DPI awareness.
    // Milestone 4 ships the actual Win32 GUI; the hook lives here so the manifest is part of
    // every Windows binary from the first wave.
    if target_os == "windows" {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("build/windows-app.manifest");
        if manifest.is_file() {
            println!("cargo:rerun-if-changed={}", manifest.display());
            println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
            println!(
                "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
                manifest.display()
            );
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
