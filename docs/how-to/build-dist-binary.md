---
title: Build a static release binary
description: Build the optimized, stripped, statically linked ndelta distribution binary with packed relocations and symbol ordering on x86-64 Linux.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/how-to/build-dist-binary
  type: how-to
  applies_to:
    - ndelta >= 0.1
    - rust >= 1.92
  language: en
  difficulty: intermediate
  time_estimate: 4m
  status: published
  aliases:
    - dist binary
    - static binary
    - profile dist
    - pack-relative-relocs
  prev: ./script-with-ndelta.md
  next: ../explanation/how-ndelta-works.md
---

# Build a static release binary

Build a stripped, statically linked `ndelta` CLI binary with the workspace `dist` profile (`lto = "fat"`, `strip = true`, `panic = "abort"`).

## x86-64 Linux

Requires Rust 1.92+ (whose default linker on `x86_64-unknown-linux-gnu` is `rust-lld` 15+) and static glibc libraries (`libc6-dev` / `glibc-static`). The repository defines no `.cargo/config.toml` `rustflags`, so setting `RUSTFLAGS` will not drop repo flags. From a checkout of `ndelta`:

```bash
# Static x86-64 Linux release build
RUSTFLAGS="-C target-feature=+crt-static -C link-arg=-Wl,-z,pack-relative-relocs" \
  cargo build --profile dist --bin ndelta --target x86_64-unknown-linux-gnu # (1)!
```

1. Links glibc statically (`+crt-static`) with packed relative relocations (`RELR`) under the `dist` profile (`lto = "fat"`, `strip = true`, `panic = "abort"`), and `build.rs` automatically applies `order.txt` and `sections.ld` on `x86_64-unknown-linux-gnu`.

Output: `target/x86_64-unknown-linux-gnu/dist/ndelta` (a static-PIE binary). On this target, `crates/ndelta-cli/build.rs` automatically passes `research/tools/textorder/order.txt` (`--symbol-ordering-file`) and `sections.ld` (`-T`) to `lld`.

Verify static linking and smoke-test in CI:

```bash
file target/x86_64-unknown-linux-gnu/dist/ndelta
target/x86_64-unknown-linux-gnu/dist/ndelta --version
```

## Opt out of symbol and section ordering

If your environment forces GNU `ld` (requires GNU `binutils` 2.38+ for packed relocations; GNU `ld` does not support `--symbol-ordering-file`) or you are profiling a fresh layout, set `NDELTA_NO_ORDER=1` to skip both `order.txt` and `sections.ld`:

```bash
NDELTA_NO_ORDER=1 \
RUSTFLAGS="-C target-feature=+crt-static -C link-arg=-Wl,-z,pack-relative-relocs" \
  cargo build --profile dist --bin ndelta --target x86_64-unknown-linux-gnu
```

## Other targets

- **Other Linux architectures** (for example `aarch64-unknown-linux-gnu`): pass the same `RUSTFLAGS` with `--target <triple>`; `build.rs` skips x86-64 ordering automatically.
- **macOS and Windows:** drop the Linux linker flags and run:

```bash
cargo build --profile dist --bin ndelta
```

Output: `target/dist/ndelta` (or `target/dist/ndelta.exe` on Windows).
