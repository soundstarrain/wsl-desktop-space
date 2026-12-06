use std::env;
use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets/app.manifest");
    println!("cargo:rerun-if-changed={}", manifest.display());
    if env::var("TARGET").as_deref() == Ok("x86_64-pc-windows-msvc") {
        for binary in ["wsldesk", "wsldesk-diag"] {
            println!("cargo:rustc-link-arg-bin={binary}=/MANIFEST:EMBED");
            println!(
                "cargo:rustc-link-arg-bin={binary}=/MANIFESTINPUT:{}",
                manifest.display()
            );
        }
    }
}
