//! `--version`'s commit (below), and the dist profile's link order on x86-64 Linux (research/tools/textorder, see the workspace's Cargo.toml): the code
//! and tables short runs use placed first, so a process faults in fewer 64 KiB windows of its binary. Linked without
//! it (RUSTFLAGS without the order, as the final benchmark of 2026-11-16 built every build) a small decode peaked 932
//! KiB higher and main looked 252 KiB above M16, which only its unordered layout was. Added here, it no longer depends
//! on each script's RUSTFLAGS; skipped where those already name the files, where the tree has none (a packaged
//! crate), and with `NDELTA_NO_ORDER` set (textorder/regen.sh profiles the linker's own order).

fn main() {
    commit();
    println!("cargo::rerun-if-env-changed=NDELTA_NO_ORDER");
    let out = std::env::var("OUT_DIR").unwrap_or_default();
    // OUT_DIR is .../<profile>/build/<pkg-hash>/out: check the exact profile component, not any
    // ancestor folder that happens to be named `dist`.
    let mut rev = std::path::Path::new(&out).components().rev();
    let dist = matches!(
        (rev.next(), rev.next(), rev.next(), rev.next()),
        (Some(c0), Some(_), Some(c2), Some(c3))
            if c0.as_os_str() == "out" && c2.as_os_str() == "build" && c3.as_os_str() == "dist"
    );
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

/// `--version`'s commit: its short hash and date (the commit's, not the build's: two builds of
/// one commit stay byte for byte the same), from git where this workspace is the top of a
/// checkout (a copy vendored into another repository does not report that one's commit); a
/// packaged crate shows the version alone. No "-dirty" mark: a build script runs again only
/// when what it watches changes, not on every edit, so the mark would go stale.
fn commit() {
    let dir = env!("CARGO_MANIFEST_DIR");
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    let workspace = std::path::Path::new(dir).join("../..").canonicalize().ok();
    let top = git(&["rev-parse", "--show-toplevel"]).and_then(|t| std::path::Path::new(&t).canonicalize().ok());
    if workspace.is_none() || top != workspace {
        return;
    }
    let (Some(hash), Some(date)) = (git(&["rev-parse", "--short=8", "HEAD"]), git(&["log", "-1", "--format=%cs"])) else {
        return;
    };
    println!("cargo::rustc-env=NDELTA_COMMIT={hash} {date}");
    // Built again when HEAD moves: HEAD itself, the branch it names, and the packed refs (a
    // branch's commit is there after `git pack-refs`; watched only where the file exists, as a
    // missing file would make every build run this again).
    let mut watched = vec!["HEAD".to_owned(), "packed-refs".to_owned()];
    watched.extend(git(&["symbolic-ref", "-q", "HEAD"]));
    for name in watched {
        if let Some(path) = git(&["rev-parse", "--git-path", &name]) {
            let path = std::path::Path::new(dir).join(path);
            if path.exists() {
                println!("cargo::rerun-if-changed={}", path.display());
            }
        }
    }
}
