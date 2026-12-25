---
title: Limits and how to change them
description: Encoder size, memory, and time limits in ndelta, their defaults, when to raise or lower them, and how to override them via --limit or ndelta::Limits.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/reference/limits
  type: reference
  applies_to:
    - ndelta >= 0.1
    - rust >= 1.92
  language: en
  difficulty: intermediate
  time_estimate: 6m
  status: published
  aliases:
    - ndelta limits
    - limit flags
    - memory limits
    - encoder limits
    - max-slowdown
  prev: ./rust/errors-and-info.md
  next: ./cargo-features.md
---

# Limits and how to change them

Every encoder limit in `ndelta` is a default that bounds **encoding memory** or **encoding time**, never a wire-format cap. Raising a limit spends more RAM or CPU and may shrink deltas; lowering one bounds resource use on smaller machines. Decoders never need to know which encoder limits were used.

## How to set limits

- **CLI:** Pass repeatable `--limit NAME=VALUE` to `ndelta encode`. Size values take bytes or a case-insensitive `K`, `M`, `G`, or `T` suffix (1024-based: KiB to TiB; `KiB`/`MiB`/`GiB`/`TiB` are rejected). Pass lowercase `none` to remove limits marked *removable*. Invalid names, out-of-range values, or `none` on non-removable limits exit `2`. Pass `-vv` (or `NDELTA_LOG=debug`) to log active overrides.
- **Rust:** Build a `ndelta::Limits` value (const builders clamp into range) and pass it by value to `Options::limits`, or use `Limits::set` (which takes pre-parsed `Option<u64>`, validates ranges, and returns `Result<Limits, LimitError>`) for runtime configuration. Sizes are stored in whole KiB (rounded down), `suffix_array_max` in whole MiB; the encoder also uses `one-stream-max`, `self-stream-max`, and `random-parse-max` in whole MiB (rounded down).

## Encoder limits (`--limit` / `Limits`)

Every `Limits` builder method in Rust uses the matching `snake_case` name (for example `suffix-array-max` maps to `Limits::suffix_array_max`). Pass `none` (or `None` in Rust) where allowed to disable a limit. See [Options and DecodeOptions](./rust/options.md#limits-limit-and-limiterror) for exact parameter types.

### Search and index memory

| Limit | Default & range | Protects & when to change |
| --- | --- | --- |
| `suffix-array-max` | `256M` (`1M`-`1G`, stored <= `1023M`) | Bounds suffix-array RAM (~10 B/B peak, ~2.5 GiB at default) at levels 4-6 and levels 2-3 for text. Raise up to `1G` on large hosts; lower (e.g. `64M`) to cap RAM. |
| `suffix-array-budget` | `96M` (any, `none`) | Caps suffix arrays inside expanded layers at `input_size + budget` so small archives cannot spike RAM. Raise or set `none` for smaller archive deltas; lower to keep container RAM tight. |
| `index-bits` | `26` (`16`-`30`; 32-bit: `26`) | Each hashed index table holds `2^N` positions (`2^N × 4` B/table, up to 3 tables; 256 MiB each at `26`). Raise (`27`-`28`) for > 128 MiB files on big hosts; lower (e.g. `22`, 16 MiB/table) on small runners. |

### Streaming

| Limit | Default & range | Protects & when to change |
| --- | --- | --- |
| `stream-window` | `2G` (>= `1M`, `none`) | Bases up to this size are indexed whole; larger bases use a sliding window around `NEW`, missing farther moves. Raise or set `none` to match across multi-GiB bases; lower to shrink streaming index RAM. |
| `stream-segment-log` | `23` / 8 MiB (`16`-`30`; 32-bit: `25`) | Splits `NEW` into `2^N`-byte parallel segments (`NEW` shorter than `2 × 2^N`, 16 MiB default, encodes in memory). Raise to copy across wider spans; lower to reduce per-thread RAM. |
| `archive-stream-from` | `1G` (any, `none`) | Archives at or above this size with groupable changed entries route through the stream encoder (bypassed by `--big-streams`). Lower to save heap on mid-sized archives; set `none` to keep full in-memory expansion. |
| `archive-max-plain` | `2G` (`0`-`4G`) | Stream encoder expands changed zip entries whose old and new plain sizes are each at most this cap (~4 B/B plain RAM). Raise up to `4G` for huge entries; lower to bound heap or set `0` to skip streamed zip expansion. |

### Archives and containers

| Limit | Default & range | Protects & when to change |
| --- | --- | --- |
| `corrections-full-max` | `8M` (any, `none`) | Non-zlib deflate streams up to this plain size try the top three predictor settings in full and loose base-following; larger streams code the top one only. Raise for smaller non-zlib deltas; lower for faster archive encoding. |
| `deflate-analysis-max` | `256M` (any, `none`) | Deflate streams above this plain size skip recipe search, base-following, and corrections, using only zlib's stream settings (only `--big-streams` exceeds the default). Raise or set `none` with `--big-streams` for full analysis on huge streams. |
| `xz-memory` | `1G` (any, `none`) | RAM budget for parallel threads rebuilding `.xz` streams during encode (~700 MiB/thread at `xz -9`, at least 1 thread; identical output for any count). Raise (e.g. `4G`) or set `none` on big hosts for faster xz encoding. |

### Encode-time caps

| Limit | Default & range | Protects & when to change |
| --- | --- | --- |
| `one-stream-max` | `32M` (any, `none`) | Binary `NEW` up to this size may parse as one stream (~1 MB/s at level 3; single-threaded decode) instead of parallel windows. Raise for smaller self-similar binary deltas; lower (or `0`) to keep multi-threaded encode and decode. |
| `self-stream-max` | `8M` (any, `none`, <= `one-stream-max`) | At level 3, codes self-repeating binary data (such as PNG rows) up to this size as one stream. Raise for larger repetitive images; lower to favor parallel encode/decode. |
| `random-parse-max` | `8M` (any, `none`) | Caps full search over unmatched random-looking (compressed/encrypted) data at levels 5-6; larger inputs fall back to a fast scan. Lower to speed up level 5-6 encodes of incompressible blobs. |
| `zstd-after-max` | `8M` (any, `none`, <= `1G`) | Caps `base + new` size for trying a standalone zstd frame (~0.2 s/MiB; `-2` default, or `--zstd-after` from `-1`). Raise (e.g. `32M`) for large fonts with new outlines; lower or set `0` to skip the extra trial. |
| `base64-share` | `32` (>= `1`, `none`) | Tries the base64 layer where base64 runs are at least `1/N` of `NEW` and >= 4 KiB (sampled on >= 1 MiB files). Raise `N` (e.g. `128`) or set `none` to catch small base64 blobs; lower `N` (e.g. `4`) to skip unless base64 dominates. |

## Related speed, stream, history, and decode caps

These options control sibling caps outside `Limits` (see [CLI reference](./cli.md) and [Rust API reference](./rust-api.md)):

| Control | Default | What it bounds |
| --- | --- | --- |
| `--max-slowdown` / `Options::max_slowdown` | by level | Refuses slower codings whose modelled decode time exceeds `PCT`% of the fastest candidate (`-1`..`-3`: `125`, `-4`: `150`, `-5`: `400`, `-6`: `1000`; `100`-`65535` or `none`). Does not limit archive expansion, the font layer, or level 6 binary context mixing. |
| `--big-streams` / `Options::big_streams` | off | Raises container-layer compressed-stream cap from 256 MiB per stream / 1 GiB total to 4 GiB / 4 GiB total (32-bit stays 256 MiB); bypasses `archive-stream-from`. |
| `Options::search_depth` *(Rust)* | `1` (`1`-`16`) | Multiplies parser search effort (index ways, suffix-array candidates, match depth) for slightly smaller deltas on repetitive data at proportional encode time and index RAM; decode speed is unchanged. |
| `--history-window`, `--history-bytes`, `--history-refs` | `all`, `1G`, `7` | Bounds earlier versions inspected, retained RAM (`Chain` too), and references named in multi-version histories (`Options::history_*` in Rust). |
| `--max-output` / `DecodeOptions::max_output` | unlimited | Refuses deltas rebuilding more than `SIZE` bytes before decoding. Always pair with `--max-memory` / `DecodeOptions::max_memory` for untrusted deltas ([Decode untrusted deltas safely](../how-to/untrusted-deltas.md)). |
| `--max-memory` / `DecodeOptions::max_memory` | unlimited | Refuses deltas needing more than `SIZE` bytes of extra decode memory before allocating it (expanded containers, `xz`/`zstd` recompression tables, layer-rewritten base copies, history versions). See [`DecodeOptions::max_memory`](./rust/options.md#peak-heap-accounting) for the exact peak-heap formula. |
| `DecodeOptions::stream_ahead` *(Rust)* | `64 MiB` | Decoded bytes a stream decoder buffers ahead of writing beyond one segment per thread (`None`: one extra segment per thread). |
| `DecodeOptions::xz_memory` *(Rust)* | `1 GiB` | Decoder-side RAM budget for parallel threads rebuilding `.xz` streams (at least 1 thread; stored in whole MiB; reaches worker threads). |

## Worked example: cap level-5 encoder RAM

To run `-5` on a memory-constrained CI runner where the default 256 MiB suffix array (~2.5 GiB peak) and `2^26` index tables (256 MiB each, up to 3 tables) are too large, lower `suffix-array-max` to `64M` (~640 MiB peak) and `index-bits` to `22` (16 MiB per table).

The commands below reuse `handbook-v1.md` and `handbook-v2.md` from [Quickstart](../quickstart.md):

??? note "Create handbook-v1.md and handbook-v2.md"
    ```bash
    cat <<'EOF' > handbook-v1.md
    # Operations Handbook

    ## Deploy checklist

    1. Run the test suite on the release branch.
    2. Tag the release as `v1.4.0`.
    3. Build the release binary and upload checksums.
    4. Notify `#ops` before rolling out to eu-west.
    5. Watch error rates for 15 minutes after rollout.

    ## On-call rotation

    Primary: Maya Chen (maya@example.com)
    Secondary: Jonas Weber (jonas@example.com)
    Escalation window: 15 minutes.
    EOF

    cat <<'EOF' > handbook-v2.md
    # Operations Handbook

    ## Deploy checklist

    1. Run the test suite on the release branch.
    2. Tag the release as `v1.5.0`.
    3. Build the release binary, sign it, and upload checksums.
    4. Notify `#ops` before rolling out to eu-west.
    5. Watch error rates for 15 minutes after rollout.

    ## On-call rotation

    Primary: Maya Chen (maya@example.com)
    Secondary: Jonas Weber (jonas@example.com)
    Escalation window: 10 minutes.
    EOF
    ```

Encode with the lowered limits (`-vv` confirms the active overrides), then decode without any limit flags:

=== "CLI"
    ```bash
    ndelta encode -5 -vv \
      --limit suffix-array-max=64M \
      --limit index-bits=22 \
      handbook-v1.md handbook-v2.md -o v2-ci.nd # (1)!
    ```

    1. Caps the suffix array to 64 MiB (~640 MiB peak) and each hashed index table to 2^22 positions (16 MiB/table); `-vv` prints active overrides on stderr.

    !!! output
        ![Terminal output of ndelta encode -5 -vv with lowered suffix-array-max and index-bits limits showing debug trace and wrote v2-ci.nd: 15 B (3.6% of 414 B)](../assets/terminal/limits-encode-light.png){ .light-only }
        ![Terminal output of ndelta encode -5 -vv with lowered suffix-array-max and index-bits limits showing debug trace and wrote v2-ci.nd: 15 B (3.6% of 414 B)](../assets/terminal/limits-encode-dark.png){ .dark-only }

    Decode normally (the delta is standard format version 1):

    ```bash
    ndelta decode handbook-v1.md v2-ci.nd -o rebuilt-ci.md
    ```

    !!! output
        ![Terminal output: wrote rebuilt-ci.md: 414 B from 15 B delta](../assets/terminal/limits-decode-light.png){ .light-only }
        ![Terminal output: wrote rebuilt-ci.md: 414 B from 15 B delta](../assets/terminal/limits-decode-dark.png){ .dark-only }

=== "Rust"
    Build fixed limits with `const` builders, or call `Limits::set` (passing values you parsed from your own CLI or config) and pass the `Limits` value directly to `Options::limits`:

    ```rust title="src/main.rs"
    use ndelta::{LimitError, Limits, Options};

    const CI_LIMITS: Limits = Limits::new() // (1)!
        .suffix_array_max(64 << 20)
        .index_bits(22);

    fn parse_runtime_limits(pairs: &[(&str, Option<u64>)]) -> Result<Limits, LimitError> {
        let mut limits = Limits::new();
        for &(name, value) in pairs {
            limits = limits.set(name, value)?; // (2)!
        }
        Ok(limits)
    }

    fn main() -> Result<(), Box<dyn std::error::Error>> {
        let base = std::fs::read("handbook-v1.md")?;
        let new = std::fs::read("handbook-v2.md")?;

        let delta = ndelta::encode_with(&base, &new, Options::level(5).limits(CI_LIMITS));
        assert_eq!(ndelta::decode(&base, &delta)?, new);
        println!("const limits delta: {} bytes", delta.len());

        let rt = parse_runtime_limits(&[
            ("suffix-array-max", Some(64 << 20)),
            ("index-bits", Some(22)),
        ])?;
        let delta2 = ndelta::encode_with(&base, &new, Options::level(5).limits(rt));
        assert_eq!(delta, delta2); // (3)!
        println!("runtime limits delta: {} bytes (identical)", delta2.len());
        Ok(())
    }
    ```

    1. `const` builders clamp out-of-range values at compile time.
    2. `Limits::set` validates ranges at runtime and returns `LimitError` on unknown names, out-of-range values, or `None` on non-removable limits.
    3. Both approaches produce byte-identical deltas.

    !!! output
        ![Terminal output of cargo run --quiet showing const limits delta: 15 bytes and runtime limits delta: 15 bytes (identical)](../assets/terminal/limits-rust-light.png){ .light-only }
        ![Terminal output of cargo run --quiet showing const limits delta: 15 bytes and runtime limits delta: 15 bytes (identical)](../assets/terminal/limits-rust-dark.png){ .dark-only }
