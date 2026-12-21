//! Emit the BBC wasm memory maximum and stack size even if a caller forgets
//! `.cargo/config.toml`. The VM rejects modules that omit a declared memory max.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if arch == "wasm32" {
        println!("cargo:rustc-link-arg=--max-memory=4194304");
        println!("cargo:rustc-link-arg=-zstack-size=65536");
    }
}
