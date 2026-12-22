# ndelta

Delta compression built for text, usable for anything.

**[Documentation](https://github.com/ImGajeed76/ndelta/tree/main/docs)** · [Quickstart](https://github.com/ImGajeed76/ndelta/blob/main/docs/quickstart.md) · [CLI reference](https://github.com/ImGajeed76/ndelta/blob/main/docs/reference/cli.md) · [Rust API](https://github.com/ImGajeed76/ndelta/blob/main/docs/reference/rust-api.md)

Given an old version of a file (the *base*) and a new one, `ndelta` produces a small patch
that rebuilds the new version from the base. It is designed around how people actually edit
text: single-character fixes, scattered word and line changes, inserted and moved blocks,
rewrites. It also handles binaries, data files, executables and compressed archives.

> **Written by AI.** All of ndelta, the code, the benchmarks and this README, was written by AI
> (Claude), with a person directing the work. Everything was checked and tested carefully: every
> result here is measured on held-out files never used while tuning, every decoded file is
> compared with the original, and the format is fuzzed and pinned by stored deltas. Still, things
> can be wrong, so take it with a grain of salt, as you would any repository. That is not special
> to AI: people make mistakes too. Having seen how much testing and checking went into this, I
> think it holds up very well.
>
> - Oliver

- **Rust, no dependencies.** No third-party crates and no C code. Suffix arrays, substring
  search, SHA-256, deflate, xz and zstd are ndelta's own crates in this workspace.
- **Runs everywhere Rust does.** It runs on 64-bit and 32-bit targets and on wasm32, and with
  `no_std` too. Every target writes the same deltas.
- **Seven levels**, from raw copies that decode in about 1.6 times a memcpy of the output to
  context mixing for the smallest deltas.
- **Histories.** A delta can draw on any earlier version given, not only the one before.

## Quick start

Command line:

```bash
cargo install --git https://github.com/ImGajeed76/ndelta ndelta-cli
ndelta encode old.txt new.txt -o patch.nd       # -0 … -6, default -3
ndelta decode old.txt patch.nd -o rebuilt.txt
cmp new.txt rebuilt.txt && echo "identical"
ndelta info old.txt patch.nd
ndelta --help                                   # and ndelta <command> --help
```

Rust library (`ndelta = { git = "https://github.com/ImGajeed76/ndelta" }` in `Cargo.toml`):

```rust
let base = b"fn main() {\n    println!(\"hello\");\n}\n";
let new = b"fn main() {\n    println!(\"hello, world\");\n}\n";
let delta = ndelta::encode(base, new);
assert_eq!(ndelta::decode(base, &delta).unwrap(), new);

let small = ndelta::encode_with(base, new, ndelta::Options::level(5));
```

### Levels

The decoder does not need to know the level.

| level | what it is for |
|---|---|
| 0 | fastest decode: uncompressed raw copies and literals (near `memcpy` speed) |
| 1 | fastest compressed encode and decode; leaves archives compressed |
| 2 | faster decode than level 3 (about 3× faster on executables, ~1.2× larger); expands archives (including pipe-written default zstd) only where recompression pays for its decode time |
| 3 | the default: balanced size and speed; expands gzip, zip, PNG/PDF, and pipe-written default zstd wherever smaller |
| 4 | level 5's deeper parse with level 3's literal coding (~1.5× level 5's encode speed on text) |
| 5 | small deltas; adds base-vocabulary text rewriting and ARM64 branch rewriting |
| 6 | smallest deltas, slowest decode: adds context mixing on text (and heavy binary changes), and expands recognized `.xz` streams and pipe-written high-level zstd frames (`16`-`21`). For faster decoding, use level 5 |

## Usage

### Command line

- **Outputs are written whole, then put in place.** `-o FILE` normally writes a temporary file
  beside it and renames it over FILE only once complete, so a failed or interrupted run (Ctrl+C,
  SIGTERM) leaves no partial file and keeps any existing FILE intact. This is interrupt-safe, not
  crash-safe: nothing is synced to disk (a power loss right after a run may lose the new file). A
  read-only FILE is refused; in a folder that denies creating temporary files, an allowed
  overwrite writes FILE in place (unless it is one of the inputs), where a mid-write failure can
  leave a partial target. Without `-o` the output goes to stdout, which is refused when stdout is
  a terminal; `-o -` writes to stdout anyway.
- **An existing file is not replaced silently.** At a terminal the tool asks
  (`'x' already exists. Overwrite? [y/N]`); elsewhere (and for `--list` items) it refuses with
  exit status 1 and the hint to add `-f`. `-f`/`--force` replaces without asking, also an input:
  `ndelta decode -f a.txt patch.nd -o a.txt` updates `a.txt` in place safely.
  **Scripts and `--list` runs that overwrite existing outputs need `-f`** (or remove the file
  first). `-o -` is unaffected. Nothing ever prompts when stdin is not a terminal.
- **stdin and stdout.** DELTA (decode) or NEW (encode) may be `-` to read it from stdin; BASE is
  always a file. A reader that closes stdout early (`| head`) ends the run quietly.
- **Exit status:** 0 done, 1 failed (an input, the delta or the output), 2 usage error. Usage
  errors (an unknown option or command, a missing path) are one line naming the problem, with
  the nearest option or command if it looks like a slip. Another command's option (`decode -3`)
  is accepted and ignored with a note.
- **Messages.** One summary line on stderr (`wrote patch.nd: 3 B (0.00023% of 1.2 MiB) in 12 ms`)
  where stderr is a terminal, or with `-v`; `-q` silences it and the notes. Errors say
  what failed and what to run next, and a missing file's name is matched to the nearest one in
  its folder. On a terminal, errors start `error:` and wrap at word boundaries to its width; in
  pipes and logs each message is one line starting `ndelta:`. Runs longer than half a second show
  a progress line on a terminal's stderr, cleared when done. `-vv` (or `NDELTA_LOG=debug`) also
  prints what the tool does and why: inputs and how they were read, the settings in effect, the
  delta's layers, and the time of each step.
- **JSON.** `--json` prints one JSON object on stdout, errors too: `ndelta info --json`
  (`delta_bytes`, `rebuilds_bytes`, `checked`, `layers`, `features`, `versions_needed`),
  single-file encode/decode summaries (`output`, the sizes, `seconds`, plus `ratio` and `level`
  for encode, requiring `-o PATH`), and `--list --json` (`items`, `failed`, `seconds`).
- **Color** only where a person reads it: `--color=always|never|auto` (default auto), else
  `NO_COLOR` (none) or `CLICOLOR_FORCE` (color), else color where the stream is a terminal and
  `TERM` is not `dumb`. Never in JSON, and never in an error written to a pipe or log (one plain
  `ndelta:` line, as above). Help is 79 columns wide.
- **Environment:** `NDELTA_COLOR` (as `--color`), `NDELTA_THREADS` (as `--threads`),
  `NDELTA_LOG=debug` (as `-vv`); options win. There is no config file: what a command does never
  depends on hidden per-user settings.
- `--` ends the options, value options also take `--name=value`, short flags combine (`-qf`), and
  paths need not be UTF-8. Hidden `ndelta completions bash|zsh|fish` and `ndelta manpage` print a
  completion script and a man page, made from the same table as the help.

<details><summary>Command reference (the tool's own help, checked by a test)</summary>

<!-- help help -->
```text
ndelta: encode, decode, and inspect small deltas between file versions.

Usage: ndelta <command> [options] ...

Commands:
  encode BASE NEW -o DELTA   create a delta from BASE to NEW
  decode BASE DELTA -o NEW   rebuild NEW from BASE and DELTA
  info [BASE] DELTA          show size, format, and requirements

Examples:
  ndelta encode old.txt new.txt -o patch.nd   # default level -3 (-0 to -6)
  ndelta decode old.txt patch.nd -o new.txt   # rebuild new.txt
  ndelta decode --list items.txt              # batch from a list (also encode)

History: Pass multiple earlier versions in place of BASE (oldest first).

Environment: NO_COLOR, NDELTA_COLOR, NDELTA_THREADS, NDELTA_LOG=debug (flags
override env).

Exit status: 0 ok, 1 error, 2 usage error.

Run 'ndelta <command> --help' for command options.
```
<!-- /help -->

<!-- help encode -->
```text
Usage: ndelta encode [options] BASE NEW [-o DELTA]
       ndelta encode [options] EARLIER... NEW [-o DELTA]
       ndelta encode [options] --list FILE

Create a delta from BASE to NEW, or after a version history.

Examples:
  ndelta encode old.txt new.txt -o patch.nd       # default level -3
  ndelta encode -5 v1.tar v2.tar -o v2.nd         # smaller, slower encode
  ndelta encode v1.txt -d v2.nd v3.txt -o v3.nd   # from version history
  ndelta encode --list items.txt                  # batch from TSV/JSON
  ndelta encode old.bin - -o patch.nd < new.bin   # read NEW from stdin

Levels (-0 to -6, or --level N):
  -0   fastest decode, largest deltas (uncompressed)
  -1   fastest compressed encode and decode
  -2   faster decode than -3 (especially binaries and archives)
  -3   balanced size and speed (default)
  -4   smaller than -3; faster decode than -5 on fonts and images
  -5   smaller than -4, slower to encode
  -6   smallest deltas, slowest to decode (expands xz and high-level zstd)

History: Pass EARLIER versions oldest first (each a full file, or -d DELTA).

Options:
  -o PATH         write output atomically to PATH (- or piped: stdout)
  -f, --force     overwrite existing output without asking (required to
                  overwrite when not in a terminal, and for --list)
  -d DELTA        pass an earlier version as a delta instead of a full file
  --check         append a 5-byte integrity check verified on decode
  --threads N     use up to N threads (default: all cores; output is identical
                  for any N)
  --list FILE     batch-encode from a TSV (BASE<TAB>NEW<TAB>DELTA) or
                  JSON/JSONL manifest (FILE or -); requires -f to overwrite
  --stream        encode NEW in bounded-memory windows for huge files (NEW must
                  be a regular file)
  --json          print a JSON summary on stdout, including errors (requires -o
                  PATH, except with --list)
  -q              suppress summary, progress, and notes
  -v              print summary even when stderr is not a terminal (-vv for
                  debug trace)
  --color WHEN    color output: always, never, or auto (default: auto)
  -h, --help      show this help
  --help-all      show tuning, history limits, feature switches, and --limit

Exit status: 0 ok, 1 error (input, delta, or output), 2 usage error.
```
<!-- /help -->

<!-- help decode -->
```text
Usage: ndelta decode [options] BASE DELTA [-o NEW]
       ndelta decode [options] EARLIER... DELTA [-o NEW]
       ndelta decode [options] --list FILE

Rebuild NEW from BASE and DELTA, or after a version history.

Examples:
  ndelta decode old.txt patch.nd -o new.txt
  ndelta decode v1.txt -d v2.nd v3.nd -o v3.txt   # from version history
  ndelta decode --list items.txt                  # batch from TSV/JSON
  ndelta decode old.bin - -o new.bin < patch.nd   # read DELTA from stdin

History: Pass EARLIER versions oldest first (each a full file, or -d DELTA).
Only versions referenced by DELTA are rebuilt; run 'ndelta info' to check.

Options:
  -o PATH             write output atomically to PATH (- or piped: stdout)
  -f, --force         overwrite existing output without asking (required to
                      overwrite when not in a terminal, and for --list)
  -d DELTA            pass an earlier version as a delta instead of a full file
  --threads N         use up to N threads (default: auto, up to all cores)
  --max-output SIZE   refuse deltas rebuilding more than SIZE (K/M/G/T =
                      KiB..TiB; default: unlimited)
  --max-memory SIZE   cap extra decode memory to SIZE (K/M/G/T; default:
                      unlimited; pair with --max-output for untrusted deltas)
  --list FILE         batch-decode from a TSV (BASE<TAB>NEW<TAB>DELTA) or
                      JSON/JSONL manifest (FILE or -); requires -f to overwrite
  --json              print a JSON summary on stdout, including errors
                      (requires -o PATH, except with --list)
  -q                  suppress summary, progress, and notes
  -v                  print summary even when stderr is not a terminal (-vv for
                      debug trace)
  --color WHEN        color output: always, never, or auto (default: auto)
  -h, --help          show this help

Exit status: 0 ok, 1 error (input, delta, or output), 2 usage error.
```
<!-- /help -->

<!-- help info -->
```text
Usage: ndelta info [options] [BASE] DELTA
       ndelta info --decode [options] EARLIER... DELTA

Show the size DELTA rebuilds, its format, and what a decoder needs. Fast and
header-only by default (BASE is optional); pass --decode to decode a history.

Examples:
  ndelta info patch.nd                         # inspect delta headers alone
  ndelta info old.txt patch.nd                 # also compute rebuilt size
  ndelta info --json patch.nd                  # one JSON object, for scripts
  ndelta info --decode v1.txt -d v2.nd v3.nd   # decode history for exact size

Options:
  --decode            decode DELTA (and earlier versions) to compute exact
                      rebuilt size
  --json              print one JSON object on stdout, including errors
  -vv                 print debug trace on stderr (same as NDELTA_LOG=debug)
  --color WHEN        color output: always, never, or auto (default: auto)
  -h, --help          show this help

With --decode:
  -d DELTA            pass an earlier version as a delta instead of a full file
  --threads N         use up to N threads (default: auto, up to all cores)
  --max-output SIZE   refuse deltas rebuilding more than SIZE (K/M/G/T;
                      default: unlimited)
  --max-memory SIZE   cap extra decode memory to SIZE (K/M/G/T; default:
                      unlimited)

Exit status: 0 ok, 1 error (input or delta), 2 usage error.
```
<!-- /help -->

</details>

### Many deltas in one process

```
ndelta encode --list items.txt      # TSV (BASE<TAB>NEW<TAB>DELTA) or JSON/JSONL, or --list - for stdin
ndelta decode --list items.txt      # same manifest on a target machine (add -f to overwrite existing NEW files)
```

For small files, most of a process's time goes on starting it and setting up encoder/decoder
tables. `--list` processes every item with `--threads N` workers (default: one per core), each
reusing one `Encoder` or `Decoder`. Simple manifests can be plain TSV (`BASE<TAB>NEW<TAB>DELTA`);
for multi-version histories, `-d` delta entries, or paths with tabs, use JSONL (one object per
line) or a JSON array:

```json
{"base": "a_v1.bin", "new": "a_v2.bin", "delta": "a_d2.nd"}
{"earlier": ["b_v1.bin", {"delta": "b_d2.nd"}], "new": "b_v3.bin", "delta": "b_d3.nd"}
```

Both `encode --list` and `decode --list` take the exact same manifest so it needs no rewriting
between encoding and decoding (note that decoding with `-f` on the same manifest overwrites the
`NEW` files in place; point `NEW` to fresh paths if you want to keep originals). Independent
items run in parallel across all cores; if a later item reads an earlier item's output, it waits
automatically. Existing outputs are refused unless `-f` is passed. Every valid item is tried;
each failure is reported on stderr as `LIST:LINE: ERROR` (with `(item N)` for JSON arrays) and
that item's output is not written. The exit status is 1 if any item failed.

### Histories

A delta can be made *after a history*: the earlier versions, oldest first, each given whole or as
the delta that rebuilds it. The encoder considers every version given and copies from those that
hold parts the previous version lacks, such as the other parent of a merge or text that came back; a
delta may name versions at any distance. Its limits are defaults a caller can change: the versions
considered (all; `Options::history_window`, `--history-window`), the bytes of them (1 GiB, nearest
first, which bounds memory; `Options::history_bytes`, `--history-bytes`), and the versions a delta
names besides the one before (7; `Options::history_refs`, `--history-refs`). A `Chain` keeps what
these limits allow when it reads too: one reading another encoder's deltas needs limits at least as
large. Each delta records how far back it reaches, and decoding rebuilds only the versions it needs.
A chain of ordinary deltas is already a history.

```rust
use ndelta::Version;
let history = [Version::Data(&v1), Version::Delta(&d2), Version::Data(&v3)];
let d4 = ndelta::encode(&history, &v4)?;      // one version or a history: same functions
assert_eq!(ndelta::decode(&history, &d4)?, v4);
```

```
ndelta encode v1.txt -d d2 v3.txt v4.txt -o d4.nd    # earlier versions: files, or -d DELTA
ndelta decode v1.txt -d d2 v3.txt d4.nd -o v4-rebuilt.txt
```

Here is how much smaller per-file git histories get at level 3 than deltas against the previous
version alone (every commit touching the file, oldest first):

- lix 0.86x, rust-analyzer 0.92x, rails 0.98x, tokio 0.99x, and never larger;
- merge commits, coded against both parents: 0.21x a delta against the first parent (median per
  file 0.38x).

A store that adds versions one at a time can keep a `Chain`. It remembers the versions the
encoder looks back at instead of rebuilding them from the history on every call. The deltas are
the same: 100 versions of 1 MB encode in 1.2 s instead of 4.3 s, and decoding them all in order
takes 22 ms.

```rust
let mut writer = ndelta::Chain::new(ndelta::Options::default());
let deltas: Vec<Vec<u8>> = versions.iter().map(|v| writer.push(v)).collect();
let mut reader = ndelta::Chain::new(ndelta::Options::default());
for d in &deltas { let version = reader.read(d, ndelta::DecodeOptions::default())?; }
```

### Reusing a decoder or encoder

A program that decodes many deltas in a row can keep one `Decoder` per thread. What one decode
sets up stays for the next, such as the models of level 4-6 deltas, whose tables are sized for
megabytes. Output goes into a buffer the decoder reuses, and the results are the same as
`decode`'s. On 562 text pairs decoded in a loop, this took 0.68x the cycles at level 5 (0.07x
the page faults), 0.73x at level 1 and 0.97x at level 3 (0.84x for pairs under 40 KB).

```rust
let mut decoder = ndelta::Decoder::new();
let mut out = Vec::new();
for (base, delta) in &pairs {
    decoder.decode_into(base, delta, ndelta::DecodeOptions::default(), &mut out)?;   // or a history, as `decode`
}
```

An `Encoder` does the same for encodes in a repacker, archiver or backup tool. It keeps the
models and hash tables its encodes set up, and the deltas are the same as `encode_with`'s. How
much it saves depends on the allocator. On musl, a loop of small text encodes takes 0.58-0.94x
the page faults at level 3 and 0.71-0.80x at level 5. glibc already reuses freed blocks, so
there it is about the same at level 3 and 0.89-0.98x at level 5.

```rust
let mut encoder = ndelta::Encoder::new();
let mut delta = Vec::new();
for (base, new) in &pairs {
    encoder.encode_into(base, new, ndelta::Options::level(3), &mut delta)?;   // or a history
}
```

### Untrusted deltas

A few bytes of delta can describe gigabytes of output, as with any compressed format. For deltas
from untrusted sources, set both an output limit and a memory limit:
`DecodeOptions::default().max_output(bytes).max_memory(Some(bytes))` for `decode_with`,
`decode_stream` and the others in the library, or `--max-output` and `--max-memory` on the command
line (`ndelta decode --max-output 2G --max-memory 256M …`). These refuse an oversized delta, or one
that needs more memory than allowed, before decoding or allocating it.

```rust
let options = ndelta::DecodeOptions::default()
    .max_output(256 << 20)
    .max_memory(Some(256 << 20));
match ndelta::decode_with(&base, &received, options) {
    Ok(data) => install(data),
    Err(ndelta::Error::TooLarge) => reject("too large"),
    Err(e) => reject(&e.to_string()),   // truncated, corrupt, wrong base, a newer format, ...
}
```

The limits bound the output and the memory, not the time. Decoding takes about as long as
the output is large, except where the delta has the decoder compress data again as the tool that
made it did: zstd frames of that tool's high levels and xz streams go at a few MB/s. A delta near a
limit of gigabytes can keep a decoder busy for minutes, so a server should also bound the time it
gives one.
A delta decoded against the wrong file usually fails (as truncated or corrupt), but one that only
splices the base can decode to wrong data. Deltas stored or sent without a hash of their own can
carry a check value of the new data (`Options::check`, `--check`; 5 bytes, off by default):
decoded against the wrong file or damaged, they fail (`Error::Mismatch` where nothing else finds
it). A stream decoder finds that at the end, after writing the data, which must then be
discarded (the CLI then leaves no file). The check costs a decode about 0.05 ms per MB.

### Limits and switches

None of the encoder's limits is the format's: each bounds encoding time or memory, and is a
documented default that can be raised, lowered or removed. In the library they are `Limits`,
given to `Options::limits` (`Limits` builds in `const`); on the command line `--limit NAME=VALUE` (repeatable; sizes with K, M,
G or T, `none` where a limit can be removed), and `ndelta encode --help-all` lists every name with its
default. Among them: the suffix array's input (256 MiB at levels 4-6, and at levels 2-3 for text), the index tables (2^26
positions each), the stream encoder's window and segments (2 GiB, 8 MiB), binary data parsed as one
stream (32 MiB), and the memory for rebuilding xz streams on several threads (1 GiB). A value
outside a limit's range is a usage error (the library's builders clamp to it; 32-bit builds have
narrower ranges for the index tables and segments).

```
ndelta encode -6 --limit suffix-array-max=1000M --limit index-bits=28 old.img new.img -o d.nd
```

Levels cap a delta's modelled decoding time against the fastest candidate's (1.25x at levels 1-3,
1.5x at 4, 4x at 5, 10x at 6): `Options::max_slowdown`, `--max-slowdown PCT`, where `none` removes
the cap (archive expansion, the font layer, and level 6's binary context mixing are not governed by
this cap). Levels 1-3 also price a slower coding against its size, which defines them; for the
smallest delta whatever its decoding time, use `-6 --max-slowdown none`. Layers that a level
switches on or off follow an explicit switch: `--xz-high` and `--no-xz-high` (from `-2`),
`--zstd-high` and `--no-zstd-high` (from `-2`), `--words` (from `-1`), `--zstd-after` (from `-1`),
`--big-streams` (compressed streams up to 4 GiB of plain text), and in the library also
`Options::containers`, `::fonts`, `::base64`, `::codesign`, `::call_sites` and `::search_depth`.

### Features

`std` is on by default. It adds threads, the streaming functions (`encode_stream`,
`decode_stream`) and runtime CPU detection. Without it the crate is `no_std` with `alloc` and runs
on one thread. It is built for `x86_64-unknown-none` and `wasm32` in this mode, and the deltas are
the same either way.

The format layers are features too, all on by default (the CLI has them all), so a library user
can build only what their files need:

| feature | what it adds | decoder size |
|---|---|---|
| `containers` | expands gzip, zip, PNG and PDF streams that zlib wrote | 386 KB with the three below |
| `corrections` | also deflate streams other compressors wrote (rebuilt from corrections) | 67 KB |
| `xz` | recognized xz streams, rebuilt as liblzma 5.8 writes them | 81 KB |
| `zstd` | pipe-written zstd frames, rebuilt as the zstd tool writes them (e.g. `makepkg` / `tar --zstd` / `.pkg.tar.zst`) | 122 KB |
| `jvm` | DEX and Java class files renumbered before the delta | 42 KB |
| `base64` | long base64 runs (notebook images, e-mail attachments) decoded first | 8 KB |
| `fonts` | TrueType outlines split into streams by field (as WOFF2 does) before the delta | 43 KB |
| `cm` | level 6's context-mixing literal coder (without it level 6 codes literals as level 5 does) | 17 KB |
| `words` | text rewritten with the base's own vocabulary before the delta (levels 5 and 6) | about 9 KB |

The core is always built: levels 0-6 and the filters for executables. It takes ~0.52 MB of decoder
with `std` and ~0.42 MB without. With every feature, the decoder is ~1.08 MB and encoder plus
decoder ~2.11 MB (`research/tools/sizecheck/check.sh`). A wasm32 build without `std` and with
every feature is a 0.87 MB decoder (0.37 MB gzipped).

A decoder built without a feature refuses deltas that need it with `Error::MissingFeature`. To
write deltas for such a decoder, switch the feature off in the encoder: `Options::containers`,
`::corrections`, `::xz`, `::zstd`, `::jvm`, `::base64`, `::cm`, `::fonts` and `::words`, or
the matching `--no-…` switch on the command line (`--no-containers` … `--no-words`, one for each). Research builds
(the compiler switch `ndelta_knobs`, not a Cargo feature) read switches from `NDT_*` environment variables.

### Platforms

64-bit, 32-bit (i686) and wasm32 builds all write the same deltas and decode each other's. On
32-bit targets, a version must fit the address space (about 1.3 GB at level 1, 0.9 GB at
level 3, 0.2 GB at level 5). Larger inputs are refused with `Error::TooLarge` instead of being
truncated.

Deltas are reproducible: the same base, new file, level and options give the same bytes at every
thread count and on every machine. Large inputs are split into segments for a fixed number of jobs
(8), and the threads only run them, so `--threads 1` and `--threads 16` write the same delta; a
wasm32 build without threads runs the same jobs in turn.

### A binary to distribute

This build is static and stripped, with packed relocations and the code and tables that short runs
use placed together. It starts about 0.3 ms sooner and faults in less code, which matters on small
files. The packing needs binutils 2.38 or lld 15, and the symbol ordering needs lld, Rust's
default linker on this target. The command-line tool's build script adds the ordering itself
(`--symbol-ordering-file` and `sections.ld` from `research/tools/textorder`) to every `dist` build
for this target, so the flags below are all a build needs:

```
RUSTFLAGS="-C target-feature=+crt-static -C link-arg=-Wl,-z,pack-relative-relocs" \
  cargo build --profile dist --bin ndelta --target x86_64-unknown-linux-gnu
```

## Results

**Milestone 16** (2026-11-09, ndelta `91e848fc`). The run used milestone 13's held-out sets
(files never used while tuning) with ndelta at every level and the other tools' rows from the
fair re-run, on the same files and machine:

- c = ndelta's total size ÷ the smallest other tool's (below 1: ndelta smaller);
- s = the fastest other tool's encode or decode time ÷ ndelta's (above 1: ndelta faster);
- all cores.

| group (pairs) | level 1: c / s encode / s decode | level 3 | level 5 |
|---|---|---|---|
| data (368) | 1.18 / 1.07 / 1.24 | 0.91 / 0.34 / 1.19 | 0.79 / 0.04 / 0.70 |
| documents (320) | 1.18 / 1.03 / 1.15 | 1.00 / 0.36 / 1.09 | 0.90 / 0.14 / 0.67 |
| source (1,068) | 1.18 / 1.20 / 1.20 | 1.00 / 0.49 / 1.14 | 0.87 / 0.15 / 0.74 |
| fonts (148) | 1.32 / 1.03 / 1.07 | 0.94 / 0.12 / 0.62 | 0.79 / 0.02 / 0.40 |
| images (364) | 1.05 / 1.05 / 1.18 | 0.80 / 0.04 / 0.74 | 0.47 / 0.01 / 0.23 |
| Linux x64 executables (66) | 0.99 / 0.73 / 1.01 | 0.81 / 0.07 / 0.56 | 0.80 / 0.01 / 0.40 |
| Windows x64 executables (63) | 1.14 / 0.71 / 0.96 | 0.92 / 0.07 / 0.53 | 0.92 / 0.01 / 0.41 |
| Arch packages (144) | 1.00 / 0.86 / 1.11 | 1.00 / 0.04 / 1.02 | 1.00 / 0.01 / 1.01 |

Not everything improved since milestone 15: a few levels got slower or bigger in places (level 1 on
executables decodes slower; level 4 is often bigger than level 3 on executables; some fonts and
images got bigger at level 3 in exchange for faster decoding). The details are in
`research/LOG.md` (2026-11-09).

Each dot below is one tool's median over every held-out pair. Its size is divided by the
smallest delta any tool made for that pair, and its time by the fastest. Lower left is better,
and 1 on an axis means best on at least half the pairs. The blue line joins ndelta's levels. The dashed line
joins the other tools that no other tool beats on both size and time; points on it are the best
the others offer at that speed.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/ImGajeed76/ndelta/main/research/plots/overall-dark.svg">
  <img alt="Delta size against decode time and against encode time for ndelta's levels and the other tools, all held-out pairs of milestone 16" src="https://raw.githubusercontent.com/ImGajeed76/ndelta/main/research/plots/overall-light.svg">
</picture>

<details>
<summary>The same per kind of file: decode time</summary>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/ImGajeed76/ndelta/main/research/plots/groups-decode-dark.svg">
  <img alt="Delta size against decode time per kind of file: source code, documents, data, fonts, images, Linux and Windows executables, Arch packages" src="https://raw.githubusercontent.com/ImGajeed76/ndelta/main/research/plots/groups-decode-light.svg">
</picture>
</details>

<details>
<summary>The same per kind of file: encode time</summary>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/ImGajeed76/ndelta/main/research/plots/groups-encode-dark.svg">
  <img alt="Delta size against encode time per kind of file: source code, documents, data, fonts, images, Linux and Windows executables, Arch packages" src="https://raw.githubusercontent.com/ImGajeed76/ndelta/main/research/plots/groups-encode-light.svg">
</picture>
</details>

A tool that finished fewer than 90% of a group's pairs is left out of that group (level 6 on the
largest executables). For Arch packages, the smallest deltas come from tools that unpack the zstd
frames: ndelta's level 6, and zstd -19 run on the unpacked files and repacked. Everything else
sits together near 2.6x their size. The plots come from `research/tools/plots/readme_plots.py`.

The other tools are gdelta, xpatch, xdelta3, zstd `--patch-from`, bsdiff, HDiffPatch, brotli -D
and Zucchini + xz, at both fast and slow settings.

- **Speed.** Level 1 encodes source files faster than `zstd -3 --patch-from`, and levels 1-3
  decode text faster than every other tool.
- **Scenarios.** ndelta wins 92 of the 96 cells. The four losses are all against zstd
  `--patch-from` on executables, a full update over 1 and 10 Gbit/s (Linux 1.005 and 1.050,
  Windows 1.019 and 1.073), where encode and decode time decide.
- **Histories.** Given 16 earlier versions, level 5 stores the 120 version chains in 0.62-0.78x
  the bytes of the best other tool given the same versions joined, and level 3 in 0.78-0.97x.
- Every decoded file matched.

[research/RESULTS.md](https://github.com/ImGajeed76/ndelta/blob/main/research/RESULTS.md) has every earlier milestone, the tools' exact command
lines and the history benchmark. `research/LOG.md` has every experiment, including the ones that
failed, and `research/tools/` has the scripts.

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

**Level 0: raw operations.** Level 0 writes level 1's parse with literal runs as plain bytes
and copies as a varint or two. Decoding only copies, as gdelta's does, at about 1.6 times the
time of a plain memcpy of the output, and the delta is about half of gdelta's size (small text:
18.4 KB against 34.6 KB).

**Two coders, one format.** The *fast layout* (levels 1-3) codes each copy as three symbols
(literal run, source, length) plus raw bits, with static tANS tables trained on real file
histories. Decoding needs no setup and one table lookup per symbol. A delta can carry fitted
tables of its own when that is smaller, which is how data and binaries stay compact. A segment
falls back to the adaptive coder when that is clearly smaller.

**Adaptive binary range coding with trained priors** (levels 4-6, and the fallback). Every
decision is coded with probabilities that adapt as the delta is decoded, at a rate of about
`1/(n+1.5)` for a probability updated `n` times, so they learn quickly from a few samples. They
start from priors trained on real file histories rather than from even odds, so small patches,
which are most patches, do not pay to warm up a model.

**Literals predicted from the base.** Bytes that must be sent literally are coded with an
order-1 context model whose tables start from the base's own byte and byte-pair statistics.
Both sides compute these from a sample of the base. After a copy, the byte the copy would
have continued with steers the first bits (LZMA's matched literal). Literal-heavy deltas can
instead put their literals in a separate block stream coded with interleaved rANS, which
decodes much faster.

**Optimal parsing.** The encoder finds matches with hash buckets and, at levels 4-6 (for text
also at levels 2 and 3), a suffix array over base and new. It chooses operations by dynamic
programming over the live model prices. Unchanged stretches are taken as one long copy, so the
expensive search only happens around edits. Level 1 uses a greedy parser instead. For binaries
it uses a leaner scan that codes one approximate-copy variant, chosen by estimate, instead of
trying several.

**Large inputs and streaming.** Inputs larger than a few MiB are split into windows (2 MiB and
up for text, 1 MiB for binaries), which are parsed in parallel against one shared index of the
whole base. Binary windows are coded as independent segments, which also decode in parallel.
Text windows are also coded as one stream whose model keeps learning across them, and that
stream is kept when it is smaller. `encode_stream` and `decode_stream` index all of the base
first and then stream the new data window by window, so memory stays bounded while matches can
still come from anywhere in the base.

**Approximate copies for binaries.** Recompiled code moves addresses, so long stretches match
the old file except for scattered bytes. As in bsdiff, such a stretch is one copy plus byte
differences. Unlike bsdiff, ndelta does not leave the differences to a generic compressor:
a context model codes, per byte, whether it changed. The model looks at the surrounding old
bytes, at whether changes repeat at a fixed stride, and at the carry when an address moved by a
constant. A changed field can also name one of the last 128 differences of a whole 32-bit word,
or one of the last 128 *target shifts*. A relative call changes by how far its target moved
minus how far the call itself moved, and the second part is known from the copy's position, so
calls into one moved function match from any caller. This follows Zucchini's reference deltas,
but without parsing the machine code. Archives get a variant for records that change in the
same places, such as tar headers: each byte's change flag also knows which of the last four
headers changed it.

**Machine code beyond x86 ELF.** For ARM64 images (ELF or Mach-O), ARM64 instruction fields
serve as references (BL/B, conditional branches, ADRP with the ADD or load that completes it),
so the same target-page maps predict them. At level 5 the encoder also tries the code with
branch targets made absolute (an xz-style BCJ filter), which lets moved functions match exactly.
Windows x86-64 executables get their exception table (`.pdata`) rewritten as gaps and lengths,
so functions that only moved read the same.

**Renumbered tables: Android DEX and Java classes.** A recompiled `.dex` or `.class` file
renumbers its string, type, field and method tables (or its constant pool), so every reference
after an insertion changes. The encoder matches the table entries of both versions by content
and sends where each base entry went, as runs of equal shifts. Both sides then rewrite the
base's references into the new numbering, so the delta finds unchanged code unchanged. This
applies to bare `.dex` files and to the `.dex` and `.class` files inside `.apk` and `.jar`
archives.

**Compressed archives.** A small change inside a `.tar.gz`, `.jar`, `.apk` or `.docx` changes
the compressed bytes from that point on. Both sides inflate the gzip members and zip entries of
the base. Changed entries of the new file are delta-coded as plain data, plus what it takes to
compress them again to exactly the original bytes:

- for streams that zlib, the `gzip` tool (also `--rsyncable`) or Chromium's zlib (Node.js, so
  npm) wrote, two bytes naming the setting. That covers most streams: 111 of 122 release
  tarballs and 492 of 500 npm packages;
- for the others, corrections to a zlib-like prediction of their tokens (after
  [preflate](https://github.com/microsoft/preflate-rs)).

Both come from ndelta's own `ndelta-deflate` crate. Entries the base holds verbatim stay as
they are. Where the new stream and its counterpart in the base were written with the same
settings, the decoder does not deflate all of it again. It takes the base stream's tokens
wherever the text is the same and deflates only around the changes, on all threads, in pieces.
A few bytes from the encoder name where the base's tokens would be wrong.

Levels 2 to 6 expand archives. Level 2 keeps an expanded stream only where it pays for its
slower decode, by a model of the decoder's time fitted on measured decodes; levels 3 to 6 keep
any expanded stream that makes the delta smaller. Level 1 leaves archives compressed, since
recompressing costs more time than it saves on fast networks.

At level 6, recognized `.xz` streams are expanded too, and from level 2 on with `--xz-high`
(`Options::xz_high`). The encoder finds the xz preset, check and block size that rebuild a stream
exactly (Linux kernel tarballs are `xz -6e`), and the decoder compresses the changed streams
again. That makes a kernel `.tar.xz` update 1,200 times smaller, but decoding takes about as long
as running `xz -6e`: about a minute and a half on 8 cores. On 40 `.tar.xz` updates at level 4 the
deltas are a tenth of the size (median per pair 0.09x), decoded in 196 s instead of 0.2 s.

Pipe-written zstd frames (omitting a content size in the frame header, as `makepkg`, `tar --zstd`,
and `zstd < file` write them, not `zstd file.tar`) at levels 16 to 21 are expanded the same way at
level 6, or with `--zstd-high` (`Options::zstd_high`). Arch Linux packages are
`zstd -T0 --ultra -20`. ndelta's own libzstd-exact encoder (`ndelta-zstd`) rebuilds the frames
byte for byte. On 20 Arch package updates the deltas are half the size (13.7 MB → 7.1 MB), but
the decoder compresses the frames again at 1-6 MB/s, which pays only on links slower than about
10 Mbit/s. Run `ndelta info` and look for `containers` in `format` to confirm a top-level
container layer was used.

**Choosing the representation.** Single-hunk edits are stored as a bare splice, a few bytes for
a one-character change. Incompressible input falls back to a splice of the changed region, so a
delta never grows past the input by more than a few bytes.

## Format

A delta's first byte names what it is and also starts its header, so a small delta pays no
separate version byte (format version 1; [research/FORMAT.md](https://github.com/ImGajeed76/ndelta/blob/main/research/FORMAT.md)). Decoders
refuse first bytes they do not know. A core delta is either

- **coded**: a varint header with the size difference and layout, then literals inline or as a
  separate rANS block stream;
- **a splice**: one changed region with a bit-packed header, then the inserted bytes. The header
  holds where the change is (at a position, the end or the start), whether it inserts or
  removes, the position in as many bits as the base's length needs, and the removed count in an
  Exp-Golomb code. A one-character change in a text file takes about 4 bytes, a truncation 2.

History deltas name the earlier versions they use: one byte for a single version up to 33 back,
or a short list otherwise. That byte alone means the new data is that version. A delta may end
with a check value of the new data (XXH64's low 32 bits, where asked for), behind a first byte
of its own. Optional layers wrap an ordinary delta:

- containers for compressed archives, which record which streams of the new file were expanded
  and how to rebuild them (zip, gzip, PNG, PDF, xz, zstd);
- filters (ARM64 branches, PE exception tables, call-site tables, DEX and Java class
  renumbering).

The range-coded body has no further framing and is trimmed to the bytes it needs. The format,
version 1, is frozen (research/FORMAT.md, "Compatibility"). Every delta the version 1 decoder
accepts on the day of the freeze, every later decoder implementing those layers accepts too and
decodes to the same output; a stored corpus of deltas checks this. Crashes and other bugs are not
covered, and the error a refused delta gets may change in a release.

## Safety

`unsafe_code` is denied in every crate and allowed only in these places:

- prefetch hints (`_mm_prefetch`, which reads nothing) in the encoder's index fill and in SA-IS;
- SIMD loops (SSE2, AVX2, SHA-NI, NEON, SHA2, after runtime detection where not baseline) on
  bounds-checked offsets in `ndelta` (`approx`, `fast_approx`, `words`), `ndelta-memmem`, and
  `ndelta-sha256`;
- writing the decoded output directly into an uninitialised buffer (`set_len` once written, or
  `alloc_zeroed` for zero-filled tables) in `ndelta`'s decoder;
- without `std`: an atomic once-cell and a spin lock in `ndelta`, and the fixed Huffman tables
  of `ndelta-deflate`, built once through an atomic pointer;
- research builds only (the compiler switch `ndelta_knobs`): Linux `perf_event_open` counters in `phases.rs`;
- the CLI's OS integration in `ndelta-cli/src/sys.rs` (copy-on-write memory maps, signal and
  Windows exception handling, terminal queries, and `madvise`).

The code is lint-clean under `clippy::pedantic`. Decoding validates every operation against the
base and the output size. The decoder returns an error rather than panicking, and refuses a
delta that is cut short rather than decoding it short. Tests cover:

- `cargo test` runs randomized roundtrip tests, corruption tests (bit flips, truncation, random
  garbage) and a synthetic recompiled-binary stress test;
- `fuzz/` has cargo-fuzz targets for decoding arbitrary bytes, roundtrips at every level,
  histories, containers, inflate, deflate, corrections, base64 and zstd;
- `tests/golden.rs` keeps stored encoder regression deltas covering every kind of delta and
  every layer (every build decodes and re-encodes them byte for byte), alongside the frozen
  decoder compatibility corpus in `crates/ndelta/tests/data/frozen` (`crates/ndelta/src/frozen.rs`);
- every merge is also tested and linted on i686 and checked for wasm32.

## License

MIT. See [LICENSE](https://github.com/ImGajeed76/ndelta/blob/main/LICENSE). Ideas this work builds on are credited in
[research/CREDITS.md](https://github.com/ImGajeed76/ndelta/blob/main/research/CREDITS.md). The static dictionary's words are brotli's (MIT;
its notice is in [crates/ndelta/CREDITS.md](https://github.com/ImGajeed76/ndelta/blob/main/crates/ndelta/CREDITS.md)).
