---
title: Benchmarks and comparisons
description: Milestone 16 benchmark results and methodology comparing ndelta against zstd, xdelta3, brotli, bsdiff, HDiffPatch, gdelta, xpatch, and Zucchini + xz.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/explanation/benchmarks
  type: explanation
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: beginner
  time_estimate: 5m
  status: draft
  aliases:
    - benchmarks
    - ndelta performance
    - delta comparison
    - pareto frontier
  prev: ./how-ndelta-works.md
  next: ./known-issues.md
---

# Benchmarks and comparisons

The tables and figures below report **Milestone 16** (2026-11-09, `ndelta` commit `91e848fc`, `dist` profile), measured on held-out corpora never used during tuning.

!!! note "Dated snapshot"
    These numbers are from Milestone 16 (`91e848fc`, 2026-11-09). Later encoder tuning and CLI polish postdate this run and will be refreshed in the next full benchmark milestone; see [`research/RESULTS.md`](https://github.com/ImGajeed76/ndelta/blob/main/research/RESULTS.md) for every historical milestone.

## Methodology

- **Held-out corpora (2,541 pairs across 8 groups):** Source code (1,068), documents (320), structured data (368), fonts (148), images (364), Linux x64 executables (66), Windows x64 executables (63), and Arch Linux packages (144), all excluded from tuning.
- **Verified round-trips:** Every decoded output (34,049 held-out rows) matched the target byte for byte.
- **Compared tools and threading:** `gdelta`, `xpatch`, `xdelta3`, `zstd --patch-from`, `bsdiff`, `HDiffPatch`, `brotli -D`, and `Zucchini + xz`, at fast and slow presets on the same machine (8 cores) and files. Timings measure wall-clock time on all available cores (with multi-threading enabled where a tool supports it; single-threaded tools run on one core). A tool finishing fewer than 90% of a group's pairs within the timeout (such as `ndelta -6` on the largest executables) is omitted from that group's frontier.
- **Metrics:**
  - `c` = `ndelta` total size ÷ smallest other tool's total size (below `1.0`: `ndelta` smaller).
  - `s` = fastest other tool's encode or decode time ÷ `ndelta`'s time (above `1.0`: `ndelta` faster).
  - In the frontier plots, each point is one tool's **median per-pair ratio** (size ÷ smallest, time ÷ fastest). Lower-left is better; `1.0` on an axis means best on at least half the pairs.

## Per-file-type results (Milestone 16)

| Group | Level 1 | Level 3 | Level 5 |
| --- | --- | --- | --- |
| Data (368) | 1.18 | 0.91 | 0.79 |
| Documents (320) | 1.18 | 1.00 | 0.90 |
| Source code (1,068) | 1.18 | 1.00 | 0.87 |
| Fonts (148) | 1.32 | 0.94 | 0.79 |
| Images (364) | 1.05 | 0.80 | 0.47 |
| Linux x64 executables (66) | 0.99 | 0.81 | 0.80 |
| Windows x64 executables (63) | 1.14 | 0.92 | 0.92 |
| Arch packages (144) | 1.00 | 1.00 | 1.00 |

{ .chart type=bar horizontal title="Delta size ratio c vs. smallest competitor (lower is better; 1.0 = tie)" }

Full `c` (size ratio) / `s` encode / `s` decode table:

| Group (pairs) | Level 1 (`c` / `s` enc / `s` dec) | Level 3 (`c` / `s` enc / `s` dec) | Level 5 (`c` / `s` enc / `s` dec) |
| --- | --- | --- | --- |
| Data (368) | 1.18 / 1.07 / 1.24 | 0.91 / 0.34 / 1.19 | 0.79 / 0.04 / 0.70 |
| Documents (320) | 1.18 / 1.03 / 1.15 | 1.00 / 0.36 / 1.09 | 0.90 / 0.14 / 0.67 |
| Source code (1,068) | 1.18 / 1.20 / 1.20 | 1.00 / 0.49 / 1.14 | 0.87 / 0.15 / 0.74 |
| Fonts (148) | 1.32 / 1.03 / 1.07 | 0.94 / 0.12 / 0.62 | 0.79 / 0.02 / 0.40 |
| Images (364) | 1.05 / 1.05 / 1.18 | 0.80 / 0.04 / 0.74 | 0.47 / 0.01 / 0.23 |
| Linux x64 executables (66) | 0.99 / 0.73 / 1.01 | 0.81 / 0.07 / 0.56 | 0.80 / 0.01 / 0.40 |
| Windows x64 executables (63) | 1.14 / 0.71 / 0.96 | 0.92 / 0.07 / 0.53 | 0.92 / 0.01 / 0.41 |
| Arch packages (144) | 1.00 / 0.86 / 1.11 | 1.00 / 0.04 / 1.02 | 1.00 / 0.01 / 1.01 |

- **Speed:** Level 1 encodes source files faster than `zstd -3 --patch-from`, and levels 1-3 decode text faster than every other tested tool.
- **Arch packages:** Levels 0-5 leave high-level zstd frames compressed; the smallest deltas come from tools that unpack zstd frames (`ndelta -6` or `zstd -19` on unpacked files and repacked). Everything else sits near 2.6× their size.
- **Frontier plots:** Light and dark SVGs for the overall and per-group decode/encode frontiers are published in the repository (`research/plots/overall-light.svg`, `groups-decode-light.svg`, `groups-encode-light.svg`) and rendered in [`README.md`](https://github.com/ImGajeed76/ndelta#results).

## Transfer scenarios

The scenario matrix tests all 8 file groups across link speeds and update modes (1:1 live encode + transfer + decode, 1:many encode-once / download-many, storage, and chains), 96 cells total:

- `ndelta` wins **92 of 96 cells** using its best level per cell.
- All 4 losses are against `zstd --patch-from` on executables for live 1:1 updates over 1 Gbit/s and 10 Gbit/s links (Linux `1.005` and `1.050`; Windows `1.019` and `1.073`), where encode and decode CPU time dominate transfer time.

## Multi-version histories

- **16-version chains (120 real git histories, 20-50 versions each):** Given 16 earlier versions natively, `ndelta` level 5 stores the chains in **0.62-0.78×** the total bytes of the best competing tool given the same versions concatenated, and level 3 in **0.78-0.97×**.
- **Per-file git histories at level 3 (vs. previous version alone):** `lix` 0.86×, `rust-analyzer` 0.92×, `rails` 0.98×, `tokio` 0.99× (never larger).
- **Two-parent merge commits (vs. first parent alone):** **0.21×** total size (**0.38×** median per file).

## Reproducing results

Scripts, exact tool command lines, historical milestone logs, and plotting code live in [`research/RESULTS.md`](https://github.com/ImGajeed76/ndelta/blob/main/research/RESULTS.md) and `research/tools/plots/` in the repository.
