use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/GlueMyRide.ico");
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=build.rs");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let ico = manifest_dir.join("assets/GlueMyRide.ico");
    if !ico.is_file() {
        panic!("Missing icon: {}", ico.display());
    }

    // Prefer windres (MinGW/WinLibs) — reliable for embedding ICON resources.
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let icon_obj = out_dir.join("gluemyride_icon.o");
    let rc = manifest_dir.join("app.rc");

    let windres = env::var("WINDRES").unwrap_or_else(|_| "windres".into());
    let status = Command::new(&windres)
        .current_dir(&manifest_dir)
        .args([
            rc.to_str().unwrap(),
            "-O",
            "coff",
            "-o",
            icon_obj.to_str().unwrap(),
        ])
        .status();

    match status {
        Ok(s) if s.success() => {
            println!("cargo:rustc-link-arg={}", icon_obj.display());
            println!("cargo:warning=Embedded app icon via windres: {}", ico.display());
        }
        Ok(s) => {
            // Fallback: winresource
            eprintln!("windres failed ({s}), trying winresource…");
            let mut res = winresource::WindowsResource::new();
            res.set_icon(ico.to_str().unwrap());
            res.set("ProductName", "GlueMyRide");
            res.set("FileDescription", "GlueMyRide");
            res.compile()
                .unwrap_or_else(|e| panic!("Icon embed failed (windres + winresource): {e}"));
        }
        Err(e) => {
            let mut res = winresource::WindowsResource::new();
            res.set_icon(ico.to_str().unwrap());
            res.set("ProductName", "GlueMyRide");
            res.set("FileDescription", "GlueMyRide");
            res.compile()
                .unwrap_or_else(|e2| panic!("Icon embed failed (no windres: {e}; winresource: {e2})"));
        }
    }
}
