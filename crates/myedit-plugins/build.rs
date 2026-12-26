//! Compiles the SEH trampolines (`src/win/seh.c`) on Windows/MSVC: every
//! call into plug-in code goes through a `__try/__except` barrier.

fn main() {
    println!("cargo:rerun-if-changed=src/win/seh.c");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os == "windows" && env == "msvc" {
        cc::Build::new()
            .file("src/win/seh.c")
            .warnings(true)
            .compile("myedit_plugins_seh");
        println!("cargo:rustc-link-lib=comctl32");
    }
}
