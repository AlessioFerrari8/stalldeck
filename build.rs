//! Sets `cfg(stalltop)` where stalltop is built: the `stalltop` feature is on (it is by
//! default) and the target is a Unix, the only family stalltop compiles for (spec §4.6.8).
//! Code that names stalltop sits behind that cfg, so a plain `cargo build` works elsewhere.

fn main() {
    println!("cargo::rustc-check-cfg=cfg(stalltop)");
    println!("cargo::rerun-if-changed=build.rs");
    let feature = std::env::var_os("CARGO_FEATURE_STALLTOP").is_some();
    // A comma-separated list: `unix`, or `unix,wasm` on a target in both families.
    let family = std::env::var("CARGO_CFG_TARGET_FAMILY").unwrap_or_default();
    if feature && family.split(',').any(|f| f == "unix") {
        println!("cargo::rustc-cfg=stalltop");
    }
}
