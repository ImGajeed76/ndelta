# Contributing to ndelta

Bug reports, odd files that compress badly, documentation fixes, and code are all welcome.

For anything larger than a small fix, please open an issue first. Some ideas have already been tried, and it is better to find out before you write the code.

## Set up

You need Rust 1.94 or newer. The library and CLI have no third-party dependencies; tests use a few crates to compare against.

```bash
git clone https://github.com/ImGajeed76/ndelta
cd ndelta
cargo build --release
```

## Check your change

CI runs these on Linux, macOS, and Windows:

```bash
cargo test --profile gate --locked
cargo clippy --all-targets -- -D warnings
```

The `gate` profile is optimized but keeps overflow checks and debug assertions on. A first run takes several minutes.

If you touch `bindings/c`, run Clippy there too:

```bash
cargo clippy --manifest-path bindings/c/Cargo.toml --all-targets -- -D warnings
```

Please do not run `cargo fmt` over existing files. The code is not formatted with rustfmt, and the diff would hide your change.

## Rules that matter here

**The format is frozen.** Every delta that a version 1 decoder accepts must decode to the same bytes forever. Stored test deltas in `crates/ndelta/tests/data/frozen` are never changed or removed. [FORMAT.md](../research/FORMAT.md#compatibility) says how the format may still grow.

**Output does not depend on the machine.** Every platform and thread count must write the same bytes.

**No new runtime dependencies.** Development dependencies are fine when a test needs something to compare against.

**No tuning to one file.** A change to compression has to help that kind of data in general:

- Measure many files, and report the median per file. One big file can decide a total.
- Report the costs as well as the gains: patch size, encode time, decode time, and memory.
- Do not tune on the files in [ndelta-bench](https://github.com/ImGajeed76/ndelta-bench). They are kept apart so that its results stay honest.

**The reference crates are pinned.** Changing any file in `ndelta-deflate`, `ndelta-xz`, or `ndelta-zstd` changes a hash listed in FORMAT.md, and CI will fail. Please open an issue before you change them.

## Pull requests

- Keep each pull request to one topic. It is squashed into one commit when merged.
- Add a test that fails without your change, where that is possible.
- Update the docs if behavior changes.
- AI-assisted code is welcome; much of ndelta was written that way. You are responsible for understanding and testing what you submit.

Contributions are licensed under the [MIT License](../LICENSE).

Security problems go through the [security policy](SECURITY.md), not public issues.
