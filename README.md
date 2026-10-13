# ndelta

Delta compression built for text, usable for anything. *(Working name.)*

Given an old version of a file (the *base*) and a new one, `ndelta` produces a small patch
that rebuilds the new version from the base. It is designed around how people actually edit
text: single-character fixes, scattered word and line changes, inserted and moved blocks,
rewrites. It still works on binaries, data files and archives.

```rust
let base = b"fn main() {\n    println!(\"hello\");\n}\n";
let new = b"fn main() {\n    println!(\"hello, world\");\n}\n";
let delta = ndelta::encode(base, new);
assert_eq!(ndelta::decode(base, &delta).unwrap(), new);

// Levels 1 (fastest) to 6 (smallest) produce the same format.
let small = ndelta::encode_with(base, new, ndelta::Options::level(4));
```

Command line:

```
cargo install --path crates/ndelta
ndelta encode old.txt new.txt -o patch     # -1 (fastest) .. -6 (smallest), default -3
ndelta decode old.txt patch -o new.txt
ndelta info old.txt patch
```

## Results so far

Real file histories: 643 held-out (old, new) pairs from tokio, rust-analyzer and mdn/content,
7.5 MB of new data. Total delta size (smaller is better); speeds are single-threaded on this
machine, and decode is the average time per pair:

| tool | bytes | encode | decode / pair |
|---|---|---|---|
| gdelta | 136,882 | ~5.7 GB/s | — |
| xpatch | 92,626 | ~1.0 GB/s | — |
| zstd --patch-from -3 | 78,945 | ~0.8 GB/s | ~2.5 µs |
| zstd --patch-from -19 | 65,136 | ~25 MB/s | ~2.5 µs |
| **ndelta -1** | **61,149** | ~0.5 GB/s | **2.0 µs** |
| **ndelta -2** | **55,762** | ~180 MB/s | 3.8 µs |
| **ndelta -3 (default)** | **49,142** | ~70 MB/s | 3.5 µs |
| **ndelta -4** | **48,208** | ~70 MB/s | 11.6 µs |
| **ndelta -5** | **47,285** | ~12 MB/s | 11.0 µs |

On [deltabench](https://github.com/ImGajeed76/deltabench), ndelta has the smallest deltas
in every text group, typically 5–35% below `zstd -19`. Examples:

- WordPress 5.3.1→5.3.2 (46 MB, the zstd patch-from benchmark pair): 4,583 bytes, against
  11,260 for `zstd -19 --long`.
- Recompiled binaries, where bsdiff used to be the tool to beat: Go toolchain 1.22.0→1.22.1
  (233 MB) 1.09 MB at level 5 (bsdiff 1.39 MB, `zstd -19` 4.40 MB), decoded in 0.25 s; jq
  1.7→1.7.1 32 KB (bsdiff 49 KB); node 20.11→20.12 6.9 MB (bsdiff 8.1 MB). bsdiff stays
  ahead on node 20.11.0→20.11.1 by about 1%.
- ripgrep binary (6.6 MB): 1.15 MB at level 5, against 1.19 MB for `zstd -19` and 1.69 MB
  for bsdiff.
- Linux 5.8→5.9-rc7 tarball (1 GB): 4.1 MB, encoded in 8 s on 8 threads, decoded in 0.2 s.

See `research/LOG.md` for every experiment, including the ones that failed.

## How it works

**Cursor-relative copies.** The decoder keeps a cursor into the base, where the last copy
ended. Most edits continue right there, so "copy from the cursor" costs a few bits.
Other sources are:

- earlier cursors;
- a *diagonal* cursor that steps over a same-length substitution;
- a signed distance from the cursor;
- an earlier part of the new file.

Short phrases borrowed from elsewhere do not move the cursor (the *anchor* rule), so the
alignment survives them.

**Two coders, one format.** The *fast layout* (levels 1–3) codes each copy as three
symbols (literal run, source, length) plus raw bits, with static tANS tables trained on real
file histories. Decoding needs no setup and one table lookup per symbol. A delta can carry
fitted tables of its own when that is smaller, which is how data and binaries stay compact. A
segment falls back to the adaptive coder when that is clearly smaller.

**Adaptive binary range coding with trained priors** (levels 4–6, and the fallback). Every decision is coded with
probabilities that adapt as the delta is decoded, at a rate of about `1/(n+1.5)` for a
probability updated `n` times, so they learn quickly from a few samples. They start from
priors trained on real file histories rather than from even odds. Small patches, which are
most patches, do not pay to warm up a model.

**Literals predicted from the base.** Bytes that must be sent literally are coded with an
order-1 context model whose tables start from the base's own byte and byte-pair statistics.
Both sides compute these from a sample of the base. After a copy, the byte the copy would
have continued with steers the first bits (LZMA's matched literal). Literal-heavy deltas can
instead put their literals in a separate block stream coded with interleaved rANS, which
decodes much faster.

**Optimal parsing.** The encoder finds matches with hash buckets and, from level 4, a suffix
array over base and new. It chooses operations by dynamic programming over the live model
prices. Unchanged stretches are taken as one long copy, so the expensive search only
happens around edits. Level 1 uses a greedy parser instead.

**Large inputs and streaming.** Inputs of 64 MiB or more are split into independent segments,
encoded and decoded in parallel against one shared index of the whole base. `encode_stream` /
`decode_stream` index the base first and then stream the new data window by window, so memory
stays bounded while matches can still come from anywhere in the base.

**Approximate copies for binaries.** Recompiled code moves addresses, so long stretches
match the old file except for scattered bytes. As in bsdiff, such a stretch is one copy
plus byte differences. Unlike bsdiff, the differences are not left to a generic
compressor: a context model codes per byte whether it changed. It looks at the surrounding
old bytes, at whether changes repeat at a fixed stride, and at the carry when an address
moved by a constant.

**Choosing the representation.** Single-hunk edits are stored as a bare splice (a few bytes
for a one-character change). Incompressible input falls back to a splice of the changed
region, so a delta never grows past the input by more than a few bytes.

## Format

Every delta starts with a version byte (`0xD1`: magic nibble `0xD`, format version 1), so a
decoder can recognise ndelta deltas and refuse versions it does not know. Then a varint header
holds the size difference and the mode:

- **coded**, with literals either inline or as a separate rANS block stream;
- **splice**, which is prefix length, removed length and inserted bytes;
- **insert-or-remove**.

The range-coded body has no further framing and is trimmed to the bytes it needs. The format
is not yet frozen.

## Safety

The library has no `unsafe` code (`unsafe_code = "deny"`) and is lint-clean under
`clippy::pedantic`. Decoding validates every operation against the base and the output
size. Randomized roundtrip tests and corruption tests (bit flips, truncation, random
garbage) run with `cargo test`, and the decoder returns an error rather than panicking.

## License

MIT. See [LICENSE](LICENSE). The format is described in [research/FORMAT.md](research/FORMAT.md). Ideas this work builds on are credited in
[research/CREDITS.md](research/CREDITS.md).
