//! Put the prebuilt transcribe.cpp bundle (Vulkan + per-CPU backends, from the
//! `@transcribe-cpp/win32-x64-cpu-vulkan` npm package of the same version) next
//! to the executable on Windows. It replaces the CPU-only DLLs the source build
//! copies there, so the GPU works without installing the Vulkan SDK.
//! Fetch it with `scripts/fetch-native.ps1`.

#[cfg(windows)]
#[path = "src/icon.rs"]
#[allow(dead_code)]
mod icon;

#[cfg(windows)]
fn main() {
    use std::path::PathBuf;

    println!("cargo:rerun-if-changed=native/package");
    println!("cargo:rerun-if-changed=src/icon.rs");
    // The exe icon, generated from the same drawing code as the tray/window icon.
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let ico = out_dir.join("speakerss.ico");
    std::fs::write(&ico, icon::ico(&[16, 20, 24, 32, 40, 48, 64, 256])).unwrap();
    let rc = out_dir.join("speakerss.rc");
    let ico_path = ico.display().to_string().replace('\\', "/");
    std::fs::write(&rc, format!("1 ICON \"{ico_path}\"\n")).unwrap();
    embed_resource::compile(&rc, embed_resource::NONE).manifest_optional().unwrap();
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let src = manifest.join("native").join("package");
    // OUT_DIR = target/<profile>/build/<pkg>-<hash>/out -> target/<profile>
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let target = out.ancestors().nth(3).unwrap().to_path_buf();
    let Ok(entries) = std::fs::read_dir(&src) else {
        println!("cargo:warning=native/package is missing: GPU acceleration unavailable. Run scripts/fetch-native.ps1");
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "dll") {
            let dest = target.join(entry.file_name());
            if let Err(e) = std::fs::copy(&path, &dest) {
                println!("cargo:warning=copying {}: {e}", path.display());
            }
        }
    }
    // The source build's monolithic CPU backend would be scanned as a second CPU module.
    let _ = std::fs::remove_file(target.join("ggml-cpu.dll"));
}

#[cfg(not(windows))]
fn main() {}
