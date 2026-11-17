//! The dist profile's link order on x86-64 Linux (research/tools/textorder, see the workspace's Cargo.toml): the code
//! and tables short runs use placed first, so a process faults in fewer 64 KiB windows of its binary. Linked without
//! it (RUSTFLAGS without the order, as the final benchmark of 2026-11-16 built every build) a small decode peaked 932
//! KiB higher and main looked 252 KiB above M16, which only its unordered layout was. Added here, it no longer depends
//! on each script's RUSTFLAGS; skipped where those already name the files, where the tree has none (a packaged
//! crate), and with `NDELTA_NO_ORDER` set (textorder/regen.sh profiles the linker's own order).

fn main() {
    println!("cargo::rerun-if-env-changed=NDELTA_NO_ORDER");
    let out = std::env::var("OUT_DIR").unwrap_or_default();
    let dist = std::path::Path::new(&out).components().any(|c| c.as_os_str() == "dist");
    if !dist || std::env::var("TARGET").as_deref() != Ok("x86_64-unknown-linux-gnu") || std::env::var_os("NDELTA_NO_ORDER").is_some() {
        return;
    }
    let flags = std::env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../research/tools/textorder");
    for (file, args) in [("order.txt", "--symbol-ordering-file="), ("sections.ld", "-T,")] {
        let path = dir.join(file);
        println!("cargo::rerun-if-changed={}", path.display());
        if !path.exists() || flags.contains(file) {
            continue;
        }
        println!("cargo::rustc-link-arg-bins=-Wl,{args}{}", path.display());
        if file == "order.txt" {
            println!("cargo::rustc-link-arg-bins=-Wl,--no-warn-symbol-ordering");
        }
    }
}
