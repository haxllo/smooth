//! Gives the program its icon, its manifest and what Explorer says about it.
use std::path::{Path, PathBuf};
use std::{env, fs};

fn copy_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Copies the optional HTML wallpaper helper beside the built executable.
fn bundle_renderer() {
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let source = workspace.join("wallpaper-renderer");
    let main = source.join("main.cjs");
    println!("cargo:rerun-if-changed={}", main.display());
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let Some(profile) = out.ancestors().nth(3) else { return };
    let dest = profile.join("wallpaper-renderer");
    if main.is_file() {
        let _ = fs::create_dir_all(&dest);
        let _ = fs::copy(main, dest.join("main.cjs"));
    }
    if profile.file_name().is_some_and(|p| p == "release") {
        let runtime = source.join("node_modules/electron/dist");
        if runtime.is_dir() && !dest.join("runtime/electron.exe").exists() {
            if let Err(e) = copy_dir(&runtime, &dest.join("runtime")) {
                println!("cargo:warning=could not bundle HTML wallpaper renderer: {e}");
            }
        }
    }
}

fn main() {
    println!("cargo:rerun-if-changed=res");
    let mut r = winresource::WindowsResource::new();
    r.set_icon("res/smooth.ico")
        .set_manifest_file("res/smooth.manifest")
        .set("ProductName", "Smooth")
        .set("FileDescription", "Smooth")
        .set("CompanyName", "Smooth contributors")
        .set("OriginalFilename", "smooth.exe")
        .set("InternalName", "smooth")
        .set("LegalCopyright", "Smooth contributors, GPL-3.0");
    if let Err(e) = r.compile() {
        // The program works without it, for those who build without the resource compiler.
        println!("cargo:warning=no icon: {e}");
    }
    bundle_renderer();
}
