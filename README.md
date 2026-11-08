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

// Levels: 0 (fastest to decode), 1 (fastest compressed), 2 (as 3, text decodes faster),
// 3 (default), 4 (level 5's parse once), 5 (small), 6 (smallest; text decodes more slowly).
let small = ndelta::encode_with(base, new, ndelta::Options::level(5));
```

Command line:

```
cargo install --path crates/ndelta-cli
ndelta encode old.txt new.txt -o patch     # -0 fastest decode, -1, -2, -3 default, -4, -5, -6 smallest
ndelta decode old.txt patch -o new.txt
ndelta info old.txt patch
ndelta encode --threads 4 --no-containers -q old.bin new.bin -o patch
ndelta decode --max-output 2G old.bin patch -o new.bin   # refuse deltas that rebuild more
ndelta decode --list items.txt    # many deltas in one process: BASE<TAB>DELTA<TAB>OUT per line
ndelta --help
```

**Many deltas at once.** `decode --list FILE` (or `--list -` for stdin) decodes every line
`BASE<TAB>DELTA<TAB>OUT` in one process, by `--threads N` workers (default one per core) that
each reuse one decoder: for small files most of a process's time is starting it, so an updater
or a sync tool applying many per-file deltas saves most of it (50 deltas of 10-50 KB text: a
sixth of the cycles per item). Every item is tried; each failure is reported on stderr as
`LINE: PATH: ERROR`, the failed item's output is not written, and the exit status is non-zero if
any item failed.

**Histories.** A delta can also be made *after a history*: the earlier versions, oldest
first, each given whole or as the delta that rebuilds it. The encoder looks at the last 16 and
copies from any that hold parts of the new version the one before lacks (the other parent of a
merge, text that came back); each delta records how far back it reaches, and decoding rebuilds
only the versions it needs. An ordinary delta is one after the version before it, so a chain of
deltas is already a history.

```rust
use ndelta::Version;
let history = [Version::Data(&v1), Version::Delta(&d2), Version::Data(&v3)];
let d4 = ndelta::encode(&history, &v4)?;      // one version or a history: same functions
assert_eq!(ndelta::decode(&history, &d4)?, v4);
```

```
ndelta encode v1.txt -d d2 v3.txt v4.txt -o d4    # earlier versions: files, or -d DELTA
ndelta decode v1.txt -d d2 v3.txt d4 -o v4.txt
```

A store that adds versions one at a time can keep a `Chain`, which remembers the versions the
encoder looks back at instead of rebuilding them from the history on every call (same deltas;
100 versions of 1 MB: 1.2 s instead of 4.3 s, and decoding them all in order 22 ms):

```rust
let mut writer = ndelta::Chain::new(ndelta::Options::default());
let deltas: Vec<Vec<u8>> = versions.iter().map(|v| writer.push(v)).collect();
let mut reader = ndelta::Chain::new(ndelta::Options::default());
for d in &deltas { let version = reader.read(d)?; }
```

A program that decodes many deltas one after another (a store reading files and their
histories) can keep a `Decoder` per thread: what a decode sets up (the models of level 4-6
deltas, whose tables are reserved for megabytes) stays with it for the next, and the output goes
into a buffer it reuses. Same results as `decode`; 562 text pairs decoded in a loop took 0.68x
the cycles at level 5 (page faults 0.07x), 0.73x at level 1, 0.97x at level 3 (0.84x for those
under 40 KB):

```rust
let mut decoder = ndelta::Decoder::new();
let mut out = Vec::new();
for (base, delta) in &pairs {
    decoder.decode_into(base, delta, usize::MAX, &mut out)?;   // or a history, as `decode`
}
```

An `Encoder` does the same for encodes (a repacker, archiver or backup): the models its codings
and parses set up and its hash tables stay with it, and are dropped with it (plain encodes keep
spare hash tables per thread). Same deltas as `encode_with`. What it saves depends on the
allocator: on musl a loop of small text encodes takes 0.58-0.94x the page faults at level 3 and
0.71-0.80x at level 5; glibc, which already serves freed blocks again, about the same at level 3
and 0.89-0.98x at level 5:

```rust
let mut encoder = ndelta::Encoder::new();
let mut delta = Vec::new();
for (base, new) in &pairs {
    encoder.encode_into(base, new, ndelta::Options::level(3), &mut delta)?;   // or a history
}
```

Per-file git histories (every commit touching the file, oldest first, level 3): 0.86x the bytes
of deltas against the version before (lix), 0.92x (rust-analyzer), 0.98x (rails), 0.99x (tokio),
never larger; merge commits against both parents 0.21x (median per file 0.38x) of a delta against
the first parent (2026-11-03).

A few bytes of delta can describe gigabytes of output, as with any compressed format: for
deltas from untrusted sources use `decode_with_limit` / `decode_stream_with_limit` in the
library and `--max-output` on the command line, which refuse such deltas before decoding.

For a binary to distribute (no symbols, static, relocations packed, the code short runs use
placed together; starts about 0.3 ms sooner and faults in less code, which matters on small files;
the packing needs binutils 2.38 or lld 15, the order lld, Rust's default linker on this target):

```
RUSTFLAGS="-C target-feature=+crt-static -C link-arg=-Wl,-z,pack-relative-relocs \
  -C link-arg=-Wl,--symbol-ordering-file=research/tools/textorder/order.txt \
  -C link-arg=-Wl,--no-warn-symbol-ordering" \
  cargo build --profile dist --bin ndelta --target x86_64-unknown-linux-gnu
```

Features: `std` (default) adds threads, the streaming functions (`encode_stream`,
`decode_stream`) and runtime CPU detection through the standard library. Without it the crate
is `no_std` with `alloc` (built for `x86_64-unknown-none` and `wasm32`) and runs on one thread;
deltas are the same either way. The format layers are features too, all on by default (the
CLI has them all), so a library user builds only what their files need:

| feature | what it adds | decoder size |
|---|---|---|
| `containers` | expands gzip, zip, PNG and PDF streams that zlib wrote | 386 KB with the three below |
| `corrections` | also deflate streams other compressors wrote (rebuilt from corrections) | 67 KB |
| `xz` | xz streams, rebuilt as liblzma 5.8 writes them | 81 KB |
| `zstd` | zstd frames, rebuilt as the zstd tool writes them (e.g. `.pkg.tar.zst`) | 122 KB |
| `jvm` | DEX and Java class files renumbered before the delta | 42 KB |
| `base64` | long base64 runs (notebook images, e-mail attachments) decoded first | 8 KB |
| `fonts` | TrueType outlines turned into streams by field (as WOFF2 does) before the delta | 43 KB |
| `cm` | level 6's context-mixing literal coder (without it level 6 codes them as level 5) | 17 KB |

A decoder built without a feature refuses deltas that need it with `Error::MissingFeature`;
encoders for such decoders switch it off (`Options::containers`, `::corrections`, `::xz`,
`::zstd`, `::jvm`, `::base64`, `::cm`, `::fonts`; CLI `--no-...`). The core (levels 0–6, the filters for
executables) is always built: 0.52 MB of decoder with `std`, 0.42 MB without; with every
feature 0.99 MB (measured by `research/tools/sizecheck/check.sh`, 2026-10-29). Off by default:
`knobs` (research switches read from `NDT_*` environment variables).

## Results

**Milestone 15** (2026-11-05, ndelta `74e26aca`; milestone 13's held-out sets, ndelta at every level, the
other tools' rows from the fair re-run below, same files and machine; c = ndelta's total size ÷ the
smallest other tool's, s = the fastest other tool's encode or decode time ÷ ndelta's, all cores):

| group (pairs) | level 1: c / s encode / s decode | level 3 | level 5 |
|---|---|---|---|
| data (368) | 1.19 / 0.97 / 1.15 | 0.90 / 0.20 / 1.07 | 0.81 / 0.03 / 0.65 |
| documents (320) | 1.21 / 0.92 / 1.11 | 1.00 / 0.23 / 1.01 | 0.93 / 0.13 / 0.62 |
| source (1,068) | 1.22 / 1.11 / 1.15 | 0.99 / 0.30 / 1.05 | 0.92 / 0.13 / 0.71 |
| fonts (148) | 1.33 / 1.16 / 1.13 | 0.82 / 0.12 / 0.41 | 0.77 / 0.02 / 0.35 |
| images (364) | 1.05 / 0.94 / 1.11 | 0.52 / 0.03 / 0.22 | 0.48 / 0.01 / 0.21 |
| Linux x64 executables (66) | 1.08 / 0.81 / 1.29 | 0.85 / 0.06 / 0.35 | 0.80 / 0.01 / 0.23 |
| Windows x64 executables (63) | 1.23 / 0.78 / 0.92 | 0.96 / 0.06 / 0.31 | 0.92 / 0.01 / 0.22 |
| Arch packages (144) | 1.00 / 0.95 / 1.29 | 1.00 / 0.04 / 1.06 | 1.00 / 0.01 / 1.13 |

94 of the 96 scenario cells are won (the two lost: a full update over 1 Mbit/s of documents, 1.025, and
of source files, 1.003, both against brotli -q11). Against the fair re-run's ndelta on the same pairs, every
level encodes and decodes faster (text: encode 0.71-0.88x, decode 0.87-0.93x per pair) with the same median
size per pair; level 5 and 6 text are 3-4% smaller in total (the word layer). Level 1 now encodes source files
faster than `zstd -3 --patch-from`, and levels 1-3 decode text faster than every other tool. With a history
(16 earlier versions), level 5 stores the 120 version chains in 0.64-0.80x and level 3 in 0.74-0.89x the bytes
of the best other tool given the same versions joined. Every decoded file matched.

**Fair re-run of milestone 13's sets with the fast settings of the other tools** (2026-11-04,
ndelta `bc0f293c`; zstd `--patch-from` -3 and -9, brotli -D -q5 and -q9 and xdelta3 -1 added to
the tools below, every ndelta level, and ndelta on one core next to all cores; the other tools'
rows from milestone 13, same files and machine). c = ndelta's total size ÷ the smallest other
tool's; s = the fastest other tool's encode or decode time ÷ ndelta's (above 1: ndelta faster);
all cores:

| group (pairs) | level 1: c / s encode / s decode | level 3 | level 5 |
|---|---|---|---|
| data (368) | 1.19 / 0.82 / 1.04 | 0.90 / 0.20 / 0.93 | 0.84 / 0.03 / 0.68 |
| documents (320) | 1.21 / 0.71 / 1.02 | 1.01 / 0.23 / 0.87 | 0.97 / 0.11 / 0.63 |
| source (1,068) | 1.22 / 0.86 / 1.07 | 0.99 / 0.29 / 0.95 | 0.95 / 0.11 / 0.74 |
| fonts (148) | 1.33 / 1.00 / 1.07 | 0.82 / 0.12 / 0.37 | 0.77 / 0.02 / 0.32 |
| images (364) | 1.05 / 0.76 / 1.03 | 0.52 / 0.03 / 0.21 | 0.48 / 0.01 / 0.20 |
| Linux x64 executables (66) | 1.08 / 0.77 / 1.26 | 0.85 / 0.06 / 0.33 | 0.80 / 0.01 / 0.22 |
| Windows x64 executables (63) | 1.23 / 0.69 / 0.87 | 0.96 / 0.06 / 0.28 | 0.92 / 0.01 / 0.21 |
| Arch packages (144) | 1.00 / 0.86 / 1.21 | 1.00 / 0.04 / 1.00 | 1.00 / 0.01 / 1.06 |

With the fast presets in the comparison, ndelta wins 90 of the 96 scenario cells (milestone 13's
108 of 108 were against the slow presets only). The fast end is on par, not ahead: against
`zstd -3 --patch-from` on source files, level 0 is 1.26x its size at 0.83x its encode time and
level 1 0.90x at 1.16x (level 1 sits on about zstd -9's size/encode front); ndelta decodes
faster. Arch packages: only level 6, which rebuilds the zstd -19/-20 frames, is clearly smaller
(146.8 MB against 231.1 MB for decompress, zstd --patch-from, recompress; 4,513 s against 1,492 s
to encode).

**Histories: a version after several earlier ones** (2026-11-04). 120 files' own git histories
(20-50 versions each, one file per repository, from the held-out text set's projects), stored as
the first version plus one delta per version, every version checked. ndelta gets the last 16
versions as a history; the other tools get them joined into one base (the best other tool in
every kind is `brotli -q11 -D` that way). Storage ÷ the best other tool, total / median per file:

| kind (chains, versions) | ndelta -5, history | ndelta -3, history | ndelta -3, previous version only | zstd -19, joined |
|---|---|---|---|---|
| data (39, 1,826) | 0.80 / 0.89 | 0.89 / 0.94 | 1.08 / 0.97 | 1.04 / 1.11 |
| documents (40, 1,764) | 0.81 / 0.80 | 0.87 / 0.84 | 1.03 / 0.88 | 1.08 / 1.13 |
| source (40, 1,894) | 0.66 / 0.75 | 0.74 / 0.79 | 0.84 / 0.84 | 1.13 / 1.11 |

Level 3 encodes 3-5x faster than brotli -q11 here and reads the newest version from the first
version and all deltas in one call. On the held-out text set's cases (last version after all
earlier ones, every tool), level 3 is 0.83 / 0.89 / 0.86 of the best other tool on data /
documents / source, against 0.90 / 1.01 / 0.99 with one base.

**Milestone 13: four fresh held-out sets and the release tarballs** (2026-11-01, ndelta `f4668636`,
every other tool on every pair, each set looked at once, same tools and command lines as below; c = ndelta's total
size ÷ the smallest other tool's, the scenario columns = ndelta's time ÷ the fastest other
tool's for the whole update; pairs above 1 MiB timed once). The tarball group is not held out:
the GNU gzip recipes were measured on these same 57 pairs. ndelta ran on the machine's 8 cores,
the other tools with their default settings, mostly one thread; fast settings of zstd and brotli
were not in the run. Each cell takes ndelta's best level, so the cells together are not one
level's result:

| set | pairs | c at -5 / -6 (smallest other) | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| source files (267 files) | 1,068 | 0.95 / 0.90 (brotli -q11 -D) | 0.50–0.54 | 0.89–0.96 |
| documents (80) | 320 | 0.97 / 0.91 (brotli -q11 -D) | 0.51–0.55 | 0.91–0.991 |
| data (92) | 368 | 0.84 / – (zstd -19 --patch-from; brotli -q11 -D missed 4 pairs over its size limit and is left out: against it on the other 364, 0.88 in total, 0.95 per file) | 0.45–0.51 | 0.84–0.88 |
| fonts (37) | 148 | 0.77 / 0.75 (Zucchini + xz -9e) | 0.45–0.56 | 0.75–0.95 |
| images (91) | 364 | 0.48 / 0.46 (brotli -q11 -D) | 0.34–0.50 | 0.46–0.982 |
| Linux x64 executables (22 programs) | 66 | 0.80 / – (Zucchini + xz -9e) | 0.45–0.52 | 0.70–0.87 |
| Windows x64 executables (21) | 63 | 0.92 / – (Zucchini + xz -9e) | 0.44–0.52 | 0.67–0.92 |
| Arch packages (48) | 144 | 1.00 / – (Zucchini + xz -9e) | 0.55–0.96 | 0.78–0.999 |
| release tarballs, `.tar.gz` (57) | 57 | 0.19 / – (brotli -q11 -D) | 0.57–0.95 | 0.19–0.997 |

ndelta wins all 108 scenario cells with its best level in each; one level for every cell wins
fewer (level 0: 59, level 1: 73, level 3: 34, level 5: 30). The cells are a check, not the goal,
and some are ties:
packages (1:1 at 1 Mbit/s 0.9997, storage 0.999, 1:many at 1–100 Mbit/s 0.996–0.999), where
levels 0–5 code about as small as the best other tools (median 1.00 per package), tarballs
1:many at 100 Mbit/s (0.997) and documents 1:many at 10 Mbit/s (0.991). This run follows the
overfit audit (research/TASKS.md), which removed or re-judged changes made for single cells.
Per file at level 5 against the smallest other tool (median): source 0.93, documents 0.97, data
0.89, fonts 0.80, images 0.85, Linux executables 0.78, Windows 0.92, packages 1.00, tarballs
0.06 (the gzip streams are expanded and rebuilt exactly; 56 of 57 smaller). Level 2 is at or
above the smallest tool per file on text, fonts, images and Windows executables (median
1.00–1.09). Level 6 and brotli -D left out where they did not finish every pair (files over
30 MiB). Every decoded file matched.

**Milestone 12: four fresh held-out sets** (2026-10-31, ndelta `be45a1f5`, every other tool on
every pair, each set looked at once, same tools and command lines as below; c = ndelta's total
size ÷ the smallest other tool's, the scenario columns = ndelta's time ÷ the fastest other
tool's for the whole update; pairs above 1 MiB timed once):

| set | pairs | c at -5 / -6 (smallest other) | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| source files (202 files) | 808 | 0.96 / 0.90 (brotli -q11 -D) | 0.51–0.54 | 0.89–0.96 |
| documents (81) | 324 | 0.98 / 0.92 (brotli -q11 -D) | 0.51–0.56 | 0.90–0.983 |
| data (80) | 320 | 0.90 / 0.87 (brotli -q11 -D) | 0.46–0.55 | 0.80–0.93 |
| fonts (42) | 168 | 0.83 / 0.82 (brotli -q11 -D) | 0.40–0.55 | 0.82–0.95 |
| images (73) | 292 | 0.50 / 0.48 (zstd -19 --patch-from) | 0.37–0.49 | 0.48–0.965 |
| Linux x64 executables (27 programs) | 81 | 0.77 / 0.76 (Zucchini + xz -9e) | 0.57–0.68 | 0.67–0.89 |
| Windows x64 executables (27) | 81 | 0.90 / – (Zucchini + xz -9e) | 0.56–0.68 | 0.67–0.93 |
| Arch packages (57) | 171 | 1.00 / 0.41 (brotli -q11 -D) | 0.49–0.92 | 0.41–0.999 |

ndelta wins all 96 scenario cells, but the cells are a check, not the goal, and several are
ties: packages 1:many at 10 and 100 Mbit/s (0.999, 0.998) and 1:1 at 1 Mbit/s (0.999), where
levels 0–5 code about as small as brotli -D (median 1.00 per package; only level 6, which
rebuilds the zstd frames, is clearly smaller). Per file at the best level, documents are at
parity with brotli -D (median 0.99), source and data 0.94, fonts 0.83, images 0.76, Linux
executables 0.75 and Windows executables 0.90 of the smallest other tool. Levels 0–2 are larger
than the smallest tool on most text and Windows executables (level 2 median 1.03–1.13). Some
changes behind this result were made to win single cells; they are being re-judged on their
general merits (research/TASKS.md, overfit audit). Level 6 was skipped on executables over 30
MiB. Every decoded file matched.

**Milestone 11: four fresh held-out sets** (2026-10-31, ndelta `2c712518`, every other tool on
every pair, each set looked at once, same tools and command lines as below; c = ndelta's total
size ÷ the smallest other tool's, the scenario columns = ndelta's time ÷ the fastest other
tool's for the whole update; pairs above 1 MiB timed once):

| set | pairs | c at -5 / -6 (smallest other) | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| source files (284 files) | 1,136 | 0.95 / 0.90 (brotli -q11 -D) | 0.53–0.56 | 0.90–0.96 |
| documents (74) | 296 | 0.99 / 0.93 (brotli -q11 -D) | 0.51–0.56 | 0.90–**1.007** |
| data (45) | 180 | 0.95 / 0.94 (brotli -q11 -D) | 0.54–0.58 | 0.87–0.96 |
| fonts (46) | 184 | 0.88 / 0.86 (brotli -q11 -D) | 0.39–0.56 | 0.86–**1.024** |
| images (64) | 256 | 0.46 / 0.44 (zstd -19 --patch-from) | 0.37–0.65 | 0.44–0.9995 |
| Linux x64 executables (24 programs) | 72 | 0.80 / – (Zucchini + xz -9e) | 0.54–0.63 | 0.70–0.90 |
| Windows x64 executables (24) | 72 | 0.90 / – (Zucchini + xz -9e) | 0.55–0.69 | 0.69–0.93 |
| Arch packages (69) | 207 | 1.00 / 0.37 (brotli -q11 -D) | 0.38–0.84 | 0.37–0.999 |

ndelta wins 94 of the 96 scenario cells. It loses documents 1:many at 10 Mbit/s to brotli -D
again (1.007, the fast layout's coding) and fonts 1:many at 10 Mbit/s (1.024): level 4's font
deltas are 9% smaller than brotli's, but the font layer's fixed decode cost makes them decode
in about twice brotli's time. Both image cells milestone 10 lost are won on new images. Level 6
was skipped on executables over 30 MiB, so their cells compare levels 0–5. Every decoded file
matched.

**Milestone 10: four fresh held-out sets** (2026-10-30, ndelta `3418e16c`, every other tool on
every pair, each set looked at once, same tools and command lines as below; c = ndelta's total
size ÷ the smallest other tool's, the scenario columns = ndelta's time ÷ the fastest other
tool's for the whole update; pairs above 1 MiB timed once):

| set | pairs | c at -5 / -6 (smallest other) | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| source files (324 files) | 1,296 | 0.96 / 0.91 (brotli -q11 -D) | 0.55–0.57 | 0.91–0.97 |
| documents (35) | 140 | 0.98 / 0.90 (brotli -q11 -D) | 0.46–0.53 | 0.90–**1.018** |
| data (40) | 160 | 0.91 / 0.88 (brotli -q11 -D) | 0.48–0.59 | 0.85–0.96 |
| fonts (37) | 148 | 0.82 / 0.80 (Zucchini + xz -9e) | 0.41–0.58 | 0.80–0.99 |
| images (29) | 116 | 0.66 / 0.64 (brotli -q11 -D) | 0.41–0.79 | 0.64–**1.065** |
| Linux x64 executables (22 programs) | 66 | 0.88 / 0.86 (Zucchini + xz -9e) | 0.57–0.66 | 0.71–0.92 |
| Windows x64 executables (22) | 66 | 0.93 / 0.92 (Zucchini + xz -9e) | 0.61–0.70 | 0.69–0.94 |
| Arch packages (53) | 159 | 1.00 / 0.41 (brotli -q11 -D) | 0.37–0.83 | 0.41–0.998 |

ndelta wins 93 of the 96 scenario cells. It loses documents 1:many at 10 Mbit/s to brotli -D
(1.018: level 5's deltas are a little smaller, its decodes slower; at milestone 9 the 1 Mbit/s
cell lost for the same reason) and two image cells, 1:1 at 10 Mbit/s (1.028) and 1:many at
100 Mbit/s (1.065). Both image cells come from one animated PNG (3.9 MB, eight frames of fast
deflate) whose repeats levels 0–2 do not find: every other tool makes it 2.43 MB, ndelta's
fast levels 3.85 MB (level 4 2.44 MB); without its two pairs both are won. Every decoded file
matched.

**Milestone 9: four fresh held-out sets** (2026-10-30, ndelta `f0838745`, every other tool on
every pair, each set looked at once, same tools and command lines as below; c = ndelta's total
size ÷ the smallest other tool's, the scenario columns = ndelta's time ÷ the fastest other
tool's for the whole update; pairs above 1 MiB timed once):

| set | pairs | c at -5 / -6 (smallest other) | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| source files (326 files) | 1,303 | 0.94 / 0.88 (brotli -q11 -D) | 0.54–0.57 | 0.88–0.95 |
| documents (35) | 140 | 1.00 / 0.92 (brotli -q11 -D) | 0.53–0.57 | 0.91–**1.002** |
| data (43) | 172 | 0.89 / 0.85 (brotli -q11 -D) | 0.46–0.52 | 0.83–0.91 |
| fonts (38) | 140 | 0.89 / 0.87 (brotli -q11 -D) | 0.46–0.63 | 0.82–**1.02** |
| images (28) | 101 | 0.61 / 0.58 (brotli -q11 -D) | 0.34–0.65 | 0.58–0.99 |
| Linux x64 executables (27 programs) | 81 | 0.85 / 0.84 (Zucchini + xz -9e) | 0.64–0.75 | 0.67–0.92 |
| Windows x64 executables (27) | 81 | 0.93 / 0.92 (Zucchini + xz -9e) | 0.64–0.77 | 0.66–0.98 |
| Arch packages (50) | 150 | 1.00 / 0.40 (brotli -q11 -D) | 0.42–0.88 | 0.40–0.998 |

ndelta wins 93 of the 96 scenario cells. It loses three 1:many cells to brotli -D: documents
at 1 Mbit/s (1.002: ndelta's deltas are 0.2% smaller, its decodes 22 ms slower over 140 pairs),
fonts at 10 Mbit/s (1.007) and 100 Mbit/s (1.017). Both font cells come from one 6 MB CFF font
(SF Pro Display Black), whose deltas brotli makes 4–20% smaller than ndelta (levels 5 to 2); without it both are won.
Every decoded file matched. One source pair with an empty base is left out (bsdiff and Zucchini
refuse it).

**Milestone 8: four fresh held-out sets** (2026-10-29, ndelta `dc999c10`, every other tool on
every pair, each set looked at once; c = ndelta's total size ÷ the smallest other tool's, the
scenario columns = ndelta's time ÷ the fastest other tool's for the whole update; pairs above
1 MiB timed once):

| set | pairs | c at -5 / -6 (smallest other) | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| source files (257 files) | 1,028 | 0.96 / 0.90 (brotli -q11 -D) | 0.55–0.58 | 0.90–0.96 |
| documents (38) | 152 | 0.96 / 0.90 (brotli -q11 -D) | 0.52–0.55 | 0.90–0.99 |
| data (57) | 228 | 0.93 / – (brotli -q11 -D) | 0.54–0.65 | 0.93–0.99 |
| fonts (23) | 91 | 0.72 / 0.70 (brotli -q11 -D) | 0.40–0.59 | 0.70–**1.01** |
| images (29) | 105 | 0.34 / 0.33 (zstd -19 --patch-from) | 0.37–0.66 | 0.33–**1.00** |
| Linux x64 executables (19 programs) | 57 | 0.83 / 0.83 (Zucchini + xz -9e) | 0.58–0.62 | 0.69–0.90 |
| Windows x64 executables (19) | 57 | 0.93 / 0.92 (Zucchini + xz -9e) | 0.59–0.65 | 0.69–0.95 |
| Arch packages (49) | 147 | 1.00 / 0.38 (brotli -q11 -D) | 0.39–0.85 | 0.38–**1.00** |

ndelta wins 93 of the 96 scenario cells. It loses three 1:many cells at 100 Mbit/s against
hdiffz, which decodes small deltas faster: fonts 1.014, images 1.0005, packages 1.0003. Data's
level 6 is left out (its 44 MB JSON is over the run's level 6 bound). Packages are delta-coded
as the `.zst` files they are up to level 5; level 6 rebuilds the zstd frames exactly.
A recheck of ndelta alone after two decode-speed commits (`cf42099e`: inputs mapped from 64 KiB,
small decodes' output pages populated at once; same sets and machine, the other tools' rows
from the milestone) won all 96: fonts 0.988, images 0.991, packages 0.998.

Tools, versions and exact command lines (`{b}` base, `{n}` new, `{d}` delta, `{o}` output, `{w}`
the base size clamped to 64 MiB–2 GiB); each runs as `/usr/bin/time -f %M sh -c CMD` and every
decoded file is compared with the new one (`research/tools/bigcorpus/bench.py`):

| tool | version | encode | decode |
|---|---|---|---|
| ndelta -0 … -6 | static `dist` build | `ndelta encode -L {b} {n} -o {d}` | `ndelta decode {b} {d} -o {o}` |
| gdelta, gdelta + zstd | 0.2.1 | `gdelta encode -q -f [-c zstd] {b} {n} -o {d}` | `gdelta decode -q -f {b} {d} -o {o}` |
| xpatch | 0.4.2 | `xpatch encode -q -f -y -z {b} {n} -o {d}` | `xpatch decode -q -f -y {b} {d} -o {o}` |
| xdelta3 (also `-9 -S lzma`) | 3.0.11 | `xdelta3 -e -f -D -R -B {w} -s {b} {n} {d}` | `xdelta3 -d -f -D -R -B {w} -s {b} {d} {o}` |
| zstd --patch-from | 1.5.7 | `zstd -q -f -19 --long=31 --patch-from={b} {n} -o {d}` | `zstd -d -q -f --long=31 --memory=2048MB --patch-from={b} {d} -o {o}` |
| bsdiff | 4.3 (Debian 4.3-23) | `bsdiff {b} {n} {d}` | `bspatch {b} {o} {d}` |
| hdiffz | HDiffPatch 5.1.3 | `hdiffz -f -d -c-zstd {b} {n} {d}` | `hpatchz -f {b} {d} {o}` |
| brotli -D | 1.1.0 | `brotli -q 11 --large_window=30 -f -D {b} -o {d} {n}` | `brotli -d --large_window=30 -f -D {b} -o {o} {d}` |
| Zucchini + xz | Mozilla CI build, xz 5.8.1 | `zucchini -gen {b} {n} {d}.raw && xz -9e -c {d}.raw > {d}` | `xz -d -c {d} > {d}.raw && zucchini -apply {b} {d}.raw {o}` |

**Milestone 4: three fresh held-out sets** (2026-10-21, ndelta `004e737f`, all other tools on
every pair, each set looked at once; c = ndelta's total size ÷ the smallest other tool's, the
scenario columns = ndelta's time ÷ the fastest other tool's for the whole update):

Text (`fair.py` table FAIR6: 157 files from projects in none of the earlier sets, 628 pairs):

| set | pairs | c at -5 / -6 (smallest other) | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| source files (89 files) | 356 | 0.92 / 0.86 (brotli -q11 -D) | 0.63–0.64 | 0.86–0.93 |
| documents (37) | 148 | 0.90 / 0.85 | 0.54–0.59 | 0.85–0.98 |
| data (31) | 124 | 0.98 / 0.96 | 0.52–0.55 | 0.87–0.98 |

Fonts and images (table EVERYDAY3: 69 files, 258 pairs):

| set | pairs | c at -5 / -6 | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| fonts (31 files) | 119 | 0.97 / 0.96 (brotli -q11 -D) | 0.45–0.64 | 0.78–**1.04** |
| images (38) | 139 | 0.47 / 0.45 (brotli -q11 -D) | 0.29–0.65 | 0.45–**1.00** |

Executables (33 programs, 99 pairs of consecutive releases):

| platform | pairs | c at -5 / -6 | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| Linux x64 (11 programs) | 33 | 0.71 / 0.70 (hdiffz) | 0.37–0.45 | 0.70–0.83 |
| Linux arm64 (11) | 33 | 0.69 / 0.68 (hdiffz) | 0.39–0.48 | 0.68–0.85 |
| Windows x64 (11) | 33 | 0.86 / 0.84 (Zucchini + xz -9e) | 0.37–0.43 | 0.74–0.85 |

ndelta wins 94 of the 96 scenario cells; it loses fonts 1:many at 10 Mbit/s (1.04 against
brotli: level 5 decodes fonts more slowly) and ties images 1:many at 100 Mbit/s (1.00 against
hdiffz: rebuilding PNG streams). Data is closer than on the fifth set (0.98 against 0.87) because
of its files: lockfiles' fresh hashes cost every tool the same; the previous build writes the
same deltas on this set.

**Fifth held-out set** (`research/tools/bigcorpus/fair.py`, table FAIR5: 190 files from 129
repositories in none of the earlier sets, 760 pairs; TypeScript, Python, Rust, Go, C, Java, Ruby,
C#, Zig, Swift and shell; Markdown, MDX, AsciiDoc, R Markdown, Bikeshed and reStructuredText
documents and gettext catalogs; JSON, YAML, CSV, XML and lockfiles as data; same method; ndelta
`19859d85`, all ten other tools on every pair):

| set | pairs | ndelta -5 / -6 size vs smallest other | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many and chain decode |
|---|---|---|---|---|
| source files (72 files) | 288 | 0.94 / 0.88 (brotli -q11 -D) | 0.60–0.62 | 0.90–0.95 |
| documents (63) | 252 | 0.96 / 0.90 | 0.58–0.61 | 0.90–0.97 |
| data (55) | 220 | 0.87 / 0.82 | 0.49–0.56 | 0.88–0.94 |

ndelta wins all 36 scenario cells; the closest is documents 1:many at 1 Mbit/s (0.97 against
brotli). Per file, level 5 is smaller than every other tool on 68 of 72 source files, 50 of 63
documents and 53 of 55 data files; level 6 on all source files and documents and 54 of 55 data
files (it decodes about 3× slower than level 5, so it only wins storage).

**Fourth held-out set** (`research/tools/bigcorpus/fair.py`, table FAIR4: 144 files from 80
projects in none of the earlier sets, 576 pairs; Go, JavaScript, C, C++, PHP, Ruby, Haskell,
Racket, Scala, C#, Python, Java, Swift, Elixir, Zig, Rust and shell; Markdown, reStructuredText,
HTML, Bikeshed and LaTeX documents; YAML, CSV, JSON, GeoJSON, SQL, lockfiles, `go.sum` and
blocklists as data; same method; ndelta `166325d`):

| set | pairs | ndelta -5 size vs smallest other | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many and chain decode |
|---|---|---|---|---|
| source files (58 files) | 232 | 0.95 (brotli -q11 -D) | 0.55–0.58 | 0.96–**1.04** |
| documents (42) | 168 | 0.97 | 0.71–0.73 | 0.94–0.99 |
| data (44) | 176 | 0.79 (hdiffz) | 0.46–0.53 | 0.80–0.86 |

ndelta wins 35 of the 36 scenario cells; it loses source 1:many at 100 Mbit/s (1.04), where
hdiffz decodes small deltas faster than level 2 and level 0's deltas are larger. Per file, level
5 is smaller than every other tool on 57 of 58 source files, 32 of 42 documents and all 44 data
files.

**Third held-out set, command line against command line** (`research/tools/bigcorpus/fair.py`:
102 files from about 100 projects never used while tuning, 408 pairs; documents in Markdown,
reStructuredText, AsciiDoc, LaTeX, HTML and translations; data as datasets, lockfiles, API
descriptions, registries and test output; source in many languages; every tool run as a
program, median of 5 runs, all decodes verified; ndelta `7df128b`, static `dist` CLI):

| set | pairs | ndelta -5 size vs smallest other | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many and chain decode |
|---|---|---|---|---|
| source files (39 files) | 156 | 0.95 (brotli -q11 -D) | 0.53–0.56 | 0.91–0.98 |
| documents (27) | 108 | 0.90 | 0.54–0.56 | 0.90–0.97 |
| data (36) | 144 | 0.95 | 0.44–0.53 | 0.83–0.96 |

Scenario columns are ndelta's best level divided by the best other tool (below 1: ndelta is
faster end to end); 1:1 = encode + transfer + decode, 1:many = transfer + decode, chain = decode.
ndelta wins every scenario cell of this set. Per file, level 5 is smaller than every other
tool on 34 of 39 source files, 21 of 27 documents and 33 of 36 data files (worst: a
Kubernetes Markdown page, 1.06).

**Everyday files, held-out half** (`research/tools/bigcorpus`: Wikipedia revisions and
translations in 14 scripts, arXiv paper versions, office files saved by LibreOffice and pandoc
from real text and data histories, fonts, images; same method):

| type | pairs | ndelta -5 size vs smallest other | scenario cells not won (of 12) |
|---|---|---|---|
| docx / odt / pptx | 76 | 0.14 / 0.42 / 0.22 | none |
| ods | 24 | 0.15 | 1:many 100 Mbit/s (1.01) |
| PDFs saved from office files | 28 | 0.38 | 1:1 10 Mbit/s (1.02) |
| arXiv PDFs | 48 | 0.62 | 1:1 10M 1.01, 1:many 100M 1.00, 1G 1.02 |
| Unicode text: CJK, Greek, Indic, Thai, Latin | 92 | 0.86–0.93 | none |
| Unicode text: Arabic/Hebrew/Persian, Cyrillic | 44 | 0.88, 0.94 | 1:many 100M 1.01, 1.04; Cyrillic 1G 1.01 |
| fonts (2 files) | 8 | 1.00 | 1:many 100M 1.16, storage 1.00 |
| images | 14 | 0.99 | 1:1 1M 1.02, 1:many 10M 1.02, 100M 1.00 |

Where ndelta loses it is mostly decoding time on fast networks: rebuilding the compressed
streams of PDFs, and decoding fonts. This run also found an encoder panic on one xlsx file
(fixed in `8bce05d`); its xlsx rows are being measured again.

**Executables, held-out programs** (54 programs never used while tuning, 162 pairs of
consecutive releases from GitHub: ELF x64 and arm64, Mach-O x64 and arm64, PE x64, .NET; all
tools as programs, Zucchini + xz -9e the smallest other; ndelta `7df128b`):

| platform | pairs | ndelta -5 size vs smallest other | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| ELF x64 (11 programs) | 33 | 0.95 | 0.33–0.63 | 0.79–0.99 |
| ELF arm64 (10) | 30 | 0.90 | 0.42–0.58 | 0.72–**1.01** |
| Mach-O x64 (11) | 33 | 0.82 | 0.38–0.50 | 0.76–0.90 |
| Mach-O arm64 (10) | 30 | 0.80 | 0.68–0.86 | 0.70–0.96 |
| PE x64 (11) | 33 | 0.96 | 0.40–0.49 | 0.71–0.96 |
| .NET (1) | 3 | 0.98 | 0.69–0.84 | 0.64–0.98 |

ndelta wins 71 of the 72 scenario cells; it loses ELF arm64 1:many at 1 Gbit/s (1.01, level 2
against zstd). All 2,385 decodes verified.

**Earlier held-out sets.** The first, command line against command line (`research/tools/bigcorpus`, the half
never used for tuning: 69 cases, 258 pairs; every tool run as a program on files, each run's
output deleted before the next, median of 5 runs (1 above 30 MB), all decodes verified;
ndelta `e3c8067`, static `dist` CLI; details in `research/LOG.md`):

| set | pairs | ndelta -5 size vs smallest other | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many and chain decode |
|---|---|---|---|---|
| source files, 36 files from many repositories and languages, real commits | 144 | 0.95 (brotli -q11 -D) | 0.52–0.54 | 0.90–0.96 |
| documents (Markdown docs of large projects) | 24 | 0.99 | 0.65–0.67 | 0.90–0.99 |
| data (JSON, YAML, CSV) | 36 | 1.00 | 0.52–0.60 | 0.90–1.13 |
| Linux binaries (Arch packages: Blender, Firefox libxul, Electron, Mesa, Go, Zig, …) | 54 | 0.81 (Zucchini + xz -9e) | 0.34–0.44 | 0.70–0.83 |

ndelta wins every 1:1, 1:many and chain cell for source, documents and binaries. Data loses
1:many at 100 Mbit/s (1.13 against `hdiffz`) and ties storage and 1:many at 1–10 Mbit/s
(1.00 against `brotli -q11 -D`). Two fixes after this run (`66fd74c`, `b25225d`: new text kept
in larger segments; mixed literals for large new text at level 5) take data's level 3 from
1.21 to 1.12 and level 5 to 0.98 of brotli's size on the same pairs.

**Second held-out set** (58 new cases, 217 pairs: qemu, ghostscript, poppler, ImageMagick,
Wireshark, Ruby, PHP, Tesseract, OpenCV, mpv, nginx, Valkey, ripgrep, Neovim, Terraform;
source from 10 more repositories in Rust, Python, Kotlin, Crystal, Nim, D, OCaml, C, JS/TS;
Docker and VS Code docs; country codes, World Cup and COVID data; same method, binaries at
`2caa5eb`, text at `adc5a2f`):

| set | pairs | ndelta -5 size vs smallest other | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many and chain decode |
|---|---|---|---|---|
| source files | 120 | 0.97 (brotli -q11 -D) | 0.63–0.65 | 0.89–0.96 |
| documents | 24 | 1.00 | 0.63–0.65 | 0.90–0.99 |
| data (CSV, JSON) | 28 | 0.94 | 0.44–0.57 | 0.81–1.17 |
| Linux binaries | 45 | 0.80 (Zucchini + xz -9e) | 0.30–0.36 | 0.71–0.88 |

Data loses 1:many at 10 and 100 Mbit/s (1.04, 1.17) on a 6 MB CSV that ndelta now codes as
one stream (smaller than brotli's, but decoded on one thread).

**Against Zucchini** (Chrome's patcher), 108 pairs of executables (fzf, gh, hugo, uv, ruff,
starship, just, zellij, k9s, deno, Electron, Chrome 154/155; Linux x64, Linux arm64, Windows
x64), sizes against Zucchini + xz -9e (ndelta `c535eb9`, all cores):

| platform | pairs | ndelta -3 | ndelta -5 |
|---|---|---|---|
| all | 108 | 0.95 | 0.85 |
| Linux x64 | 30 | 0.84 | 0.76 |
| Linux arm64 | 30 | 0.93 | 0.79 |
| Windows x64 | 27 | 1.02 | 0.93 |
| Electron | 9 | 0.80 | 0.66 |
| Chrome (Linux and Windows) | 12 | 1.06 | 1.01 |

macOS builds (Mach-O) of nine of these programs, 54 pairs (ndelta `9f59ac2`): x64 0.82 at
level 3 and 0.74 at level 5, arm64 0.87 and 0.74.

Linux Chrome deltas are smaller than Zucchini's (0.93–1.00 at level 3); Windows `chrome.dll`
ones are 10–17% larger. Zucchini disassembles the code and maps references between versions;
ndelta models x86-64 references in its near-copies, delta-codes ELF and PE relocation tables,
and is 3–6× faster to encode at level 3 (Zucchini needed 150–300 s per Chrome pair).

Earlier held-out benchmark (library calls through deltabench): 48 (old, new) pairs from 16 projects that were never used while developing
ndelta (dust, bottom, lazygit, helm; git, haproxy and openssl source tarballs; matplotlib,
Prometheus and Godot source files; Wikipedia France and Japan, the ESLint changelog; the GitHub
REST API description, a Cargo.lock and a CSV time series), run with
[deltabench](https://github.com/ImGajeed76/deltabench) on an idle AMD Ryzen AI Max+ 395 pinned to
8 cores, every delta verified. Size is the total delta as a share of the new data; "vs best" is
that size divided by the smallest any other tool achieved; speeds are MB/s of new data
(ndelta 0.1, commit `00c966b`).

| group | ndelta -1 | ndelta -3 (default) | ndelta -5 | best other tool | zstd --patch-from (library, level 3) |
|---|---|---|---|---|---|
| binaries, 278 MB | 1.14× best, 254 / 771 MB/s | **0.85×**, 19 / 802 MB/s | **0.83×** | Zucchini + zstd -19, 5.7 / 236 MB/s | 3.34×, 478 / 1,716 MB/s |
| data, 56 MB | 1.32×, 727 / 6,250 | **0.82×**, 112 / 5,496 | **0.77×** | brotli -q11 -D, 13 / 1,061 | 1.91×, 1,174 / 9,346 |
| documents, 5 MB | 1.10×, 525 / 2,302 | **0.94×**, 137 / 4,800 | **0.90×** | brotli -q11 -D, 29 / 509 | 1.34×, 1,081 / 11,049 |
| source files, 3 MB | 1.17×, 221 / 863 | **0.92×**, 40 / 1,757 | **0.89×** | brotli -q11 -D, 9.7 / 319 | 1.38×, 774 / 5,931 |
| source tarballs, 426 MB | 1.11×, 692 / 8,430 | **0.78×**, 184 / 8,794 | **0.79×** | Zucchini + zstd -19, 3.8 / 273 | 2.93×, 978 / 2,835 |

(encode / decode)

- On these 48 pairs level 3 made the smallest deltas of every tool in every group (6–22% below
  the best other tool); on the broad corpora above that holds for binaries but not for text,
  where level 3 is level with brotli -D and level 5 is 4–7% smaller.
- **Level 1** is smaller than zstd's library everywhere (1.2–2.9× smaller) at 0.3–0.7 of its encode
  speed. Closing that speed gap is the current work.
- Level 5 is never larger than level 3: it also tries the levels below it.
- Runs on other Linux x86-64 machines give byte-identical sizes.

**Compressed archives and other machine code** (held-out pairs, all tools, Linux x86-64,
8 cores, level 3; later than the table above):

| group | ndelta -3 | best other tool |
|---|---|---|
| `.tgz`, `.tar.gz`, `.jar` (6 pairs, 5.4 MB new) | 234 KB | brotli -q11 -D, 3.46 MB (every other tool 3.46–3.54 MB) |
| ARM64 Linux binaries (3 pairs) | 2.35 MB (level 5: 1.92 MB) | Zucchini + zstd -19, 2.95 MB |
| Windows x86-64 executables (3 pairs) | 2.21 MB | measured on the tuning set only: Zucchini 12.06 MB vs ndelta 10.74 MB over 10 pairs |
| Android `.dex` files (8 pairs) | 2.64 MB | measured on the tuning set only: Zucchini + zstd 15.18 MB vs ndelta 6.85 MB over 29 pairs |
| Android `.apk` (3 pairs) | 3.23 MB | tuning set: Zucchini 71.6 MB vs ndelta 9.64 MB over 13 pairs |
| Linux kernel 6.6.50 → 6.6.51 `.tar.xz` (140 MB) | level 5: 116 KB | every other tool about 140 MB |

Archives decode more slowly than plain deltas: the changed entries are compressed again,
byte for byte, at about the speed of `gzip -9`.

`research/LOG.md` has every experiment, including the ones that failed; `research/tools/` has the
scripts and the deltabench patch used for these numbers.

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

**Level 0: raw operations.** Level 1's parse written with literal runs as bytes and copies as a
varint or two. Decoding only copies, like gdelta's, at about 1.6x the time of a plain memcpy of
the output, while the delta is about half of gdelta's size (fresh3 small text: 18.4 KB against
34.6 KB).

**Two coders, one format.** The *fast layout* (levels 1–3) codes each copy as three
symbols (literal run, source, length) plus raw bits, with static tANS tables trained on real
file histories. Decoding needs no setup and one table lookup per symbol. A delta can carry
fitted tables of its own when that is smaller, which is how data and binaries stay compact. A
segment falls back to the adaptive coder when that is clearly smaller.

**Adaptive binary range coding with trained priors** (level 5, and the fallback). Every decision is coded with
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

**Optimal parsing.** The encoder finds matches with hash buckets and, at levels 4 and 5 (for
text also at levels 2 and 3), a suffix array over base and new. It chooses operations by dynamic programming over the live model
prices. Unchanged stretches are taken as one long copy, so the expensive search only
happens around edits. Level 1 uses a greedy parser instead, and for binaries a leaner scan
that codes one approximate-copy variant chosen by estimate rather than trying several.

**Large inputs and streaming.** Inputs larger than a few MiB are split into windows (2 MiB and up
for text, 1 MiB for binaries) that are parsed in parallel against one shared index of the whole
base. Binary windows are coded as independent segments, which also decode in parallel; text
windows are additionally coded as one stream whose model keeps learning across them, and that
stream is kept when it is smaller. `encode_stream` / `decode_stream` index all of the base first
and then stream the new data window by window, so memory stays bounded while matches can still
come from anywhere in the base.

**Approximate copies for binaries.** Recompiled code moves addresses, so long stretches
match the old file except for scattered bytes. As in bsdiff, such a stretch is one copy
plus byte differences. Unlike bsdiff, the differences are not left to a generic
compressor: a context model codes per byte whether it changed. It looks at the surrounding
old bytes, at whether changes repeat at a fixed stride, and at the carry when an address
moved by a constant. A changed field can also name one of the last 128 differences of a whole
32-bit word, or one of the last 128 *target shifts*: a relative call changes by how far its
target moved minus how far the call itself moved, and the second part is known from the copy's
position, so calls into one moved function match from any caller (after Zucchini's reference
deltas, without parsing the machine code). Archives get a variant for records that change in the
same places, such as tar headers: each byte's change flag also knows which of the last four
headers changed it.

**Machine code beyond x86 ELF.** Bases that are ARM64 images (ELF or Mach-O) use ARM64
instruction fields as references (BL/B, conditional branches, ADRP with the ADD or load that
completes it), so the same target-page maps predict them; at level 5, the encoder also tries
the code with branch targets made absolute (an xz-style BCJ filter), which lets moved functions
match exactly. Windows x86-64 executables get their exception table (`.pdata`) rewritten as gaps
and lengths, so functions that only moved read the same.

**Renumbered tables: Android DEX and Java classes.** A recompiled `.dex` or `.class` file
renumbers its string, type, field and method tables (or its constant pool), so every reference
after an insertion changes. The encoder matches the table entries of both versions by content
and sends where each base entry went, as runs of equal shifts. Both sides then rewrite the base's
references into the new numbering before the delta, which then finds unchanged code unchanged.
This applies to bare `.dex` files and to the `.dex` and `.class` files inside `.apk` and `.jar`
archives.

**Compressed archives.** A small change inside a `.tar.gz`, `.jar`, `.apk` or `.docx` changes
the compressed bytes from that point on. Both sides inflate the gzip members and zip entries of
the base; changed entries of the new file are delta-coded as plain text, plus what it takes to
compress them again to exactly the original bytes: two bytes naming the setting for the
streams zlib, the `gzip` tool (also `--rsyncable`) or Chromium's zlib (Node.js, so npm)
writes (most of them; 111 of 122 release tarballs, 492 of 500 npm packages), corrections to a zlib-like prediction of their tokens for the others (after [preflate](https://github.com/microsoft/preflate-rs)), both from ndelta's own
`ndelta-deflate` crate. Entries the base holds verbatim stay as they are. Where the new
stream and its counterpart in the base were written with the same settings, the decoder does
not deflate all of it again: it takes the base stream's tokens wherever the text is the same,
deflating only around the changes (on all threads, in pieces), with a few bytes from the
encoder naming where the base's tokens would be wrong. Levels 2 to 6 do this. Level 2 keeps an expanded stream only
where the delta's size times its decode time is smaller than without it, by a model of the
decoder's time fitted on measured decodes (a fixed 0.9 ms, plus time per output byte and per
byte compressed again), and leaves the streams inside executables compressed. Level 1 leaves
archives compressed, since recompressing costs more time than it saves on fast networks. At level 5, `.xz` streams are expanded too: the encoder finds the
xz preset, check and block size that rebuild a stream exactly (Linux kernel tarballs are
`xz -6e`) and the decoder compresses the changed streams again. That makes a kernel `.tar.xz`
update 1,200× smaller, but decoding it takes about as long as running `xz -6e` (about a minute
and a half on 8 cores). zstd frames that the zstd tool wrote at levels 16 to 21 (Arch Linux
packages are `zstd -T0 --ultra -20`) are expanded the same way, rebuilt byte for byte by
ndelta's own libzstd-exact encoder (`ndelta-zstd`), at level 6 or with `--zstd-high`
(`Options::zstd_high`): on 20 Arch package updates the deltas are half the size (13.7 MB →
7.1 MB), but the decoder compresses the frames again at 1–6 MB/s, which pays only on links
slower than about 10 Mbit/s.

**Choosing the representation.** Single-hunk edits are stored as a bare splice (a few bytes
for a one-character change). Incompressible input falls back to a splice of the changed
region, so a delta never grows past the input by more than a few bytes.

## Format

A delta's first byte names what it is and also starts its header, so a small delta pays no
separate version byte (format version 2; `research/FORMAT.md`). Decoders refuse first bytes they
do not know. A core delta is either

- **coded**: a varint header with the size difference and layout, then literals inline or as a
  separate rANS block stream;
- **a splice**: one changed region, its header bit-packed (where: at a position, the end or
  the start; insert or remove; the position in as many bits as the base's length needs; the
  removed count in an Exp-Golomb code), then the inserted bytes. A one-character change in a
  text file takes about 4 bytes, a truncation 2.

History deltas name the earlier versions they use: one byte for a single version up to 33 back
(that byte alone: the new data is that version), else a short list. Optional layers wrap an
ordinary delta: containers for compressed archives (which streams of the new file were expanded
and how to rebuild them: zip, gzip, PNG, PDF, xz, zstd) and filters (ARM64 branches, PE exception
tables, DEX and Java class renumbering).

The range-coded body has no further framing and is trimmed to the bytes it needs. The format
is not yet frozen.

## Safety

`unsafe_code` is denied in every crate and allowed only where named:

- prefetch hints (`_mm_prefetch`, reading nothing) in the encoder's index fill and in SA-IS;
- `ndelta-memmem`'s SIMD loads (SSE2, AVX2 after runtime detection, NEON) on bounds-checked
  offsets;
- without `std`: an atomic once-cell and a spin lock in `ndelta`, and the fixed Huffman tables
  of `ndelta-deflate`, built once through an atomic pointer;
- the CLI's memory maps of base files (`mmap`, `CreateFileMappingW`, copy-on-write).

The code is lint-clean under `clippy::pedantic`. Decoding validates every operation against
the base and the output size. Randomized roundtrip tests, corruption tests (bit flips,
truncation, random garbage) and a synthetic recompiled-binary stress test run with `cargo test`
and the examples, and `fuzz/` has cargo-fuzz targets for decoding arbitrary bytes, roundtrips
at every level, histories, containers, inflate, deflate and corrections; the decoder returns an
error rather than panicking, and a delta cut short is refused rather than decoded short.
`tests/golden.rs` keeps 94 stored deltas (every kind of delta and every layer: edits, coded
levels 0-6, histories, zip, gzip, xz, zstd, PNG, PDF, ELF and PE relocations, Java classes, DEX,
base64, fonts, segmented and streamed deltas) that every build must decode and write again byte
for byte, so a change to the format cannot slip in unnoticed.

## License

MIT. See [LICENSE](LICENSE). Suffix arrays, substring search, SHA-256, deflate, xz and zstd streams
are ndelta's own crates in this workspace (`ndelta-sais`, `ndelta-memmem`, `ndelta-sha256`,
`ndelta-deflate`, `ndelta-xz`, `ndelta-zstd`); there are no third-party dependencies and no C code. The compiled
library is about 1.5 MB (encoder and decoder with the default features; the decoder alone
1.04 MB). The format is described in [research/FORMAT.md](research/FORMAT.md). Ideas this work builds on are credited in
[research/CREDITS.md](research/CREDITS.md). The static dictionary's words are brotli's (MIT; its notice is in
[crates/ndelta/CREDITS.md](crates/ndelta/CREDITS.md)).
