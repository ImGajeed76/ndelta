---
title: Benchmarks and comparisons
description: Held-out benchmark results and methodology comparing ndelta against zstd, hdiffz, xdelta3, brotli, bsdiff, and zucchini across 10 file types and 50 histories.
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
  status: published
  aliases:
    - benchmarks
    - ndelta performance
    - delta comparison
    - pareto frontier
  prev: ./how-ndelta-works.md
  next: ./known-issues.md
---

# Benchmarks and comparisons

The results below are measured on `ndelta 0.1.0` (commit `b58a7246`) across **1,256 held-out file pairs** spanning 10 file types and **50 multi-version histories** (1,092,031 measurements total). All test files were collected after `b58a7246` was finished, so `ndelta` was never tuned on them.

All raw measurement CSVs, file lists with source URLs and SHA-256 checksums, exact commands, and harness code live in [ndelta-bench](https://github.com/ImGajeed76/ndelta-bench).

## Overview

![Patch size against time to make and apply patches across all 10 file types (light)](../assets/charts/overview-light.svg){ .light-only }
![Patch size against time to make and apply patches across all 10 file types (dark)](../assets/charts/overview-dark.svg){ .dark-only }

Across all 10 file types, higher `ndelta` levels shrink patch size at the cost of encode time, decode time, and memory.

## Methodology

- **Machine:** HP ZBook Ultra G1a (AMD Ryzen AI MAX+ PRO 395, 16 cores, 128 GB RAM, Linux 7.3.8), fixed at 2.8 GHz with boost and hyper-threading disabled. All inputs and outputs stayed in RAM.
- **Compared tools:** `zstd` 1.6.0 (`-3`, `-9`, `-19`, `-22` with `--patch-from`), `hdiffz`/`hpatchz` 5.1.3 (`fast`, `default`, `max`, `window`), `xdelta3` 3.2.2 (`fast`, `default`, `max`), `brotli` 1.2.1 (`-q5`, `-q9`, `-q11` with `-D`), `bsdiff` 4.3, `zucchini` (packed with `xz`), standalone whole-file `zstd`/`xz`, and an "unpack, diff, repack" baseline for compressed archives.
- **Verification and fairness:** `ndelta` ran with `--check` enabled (matching `zstd`'s default checksum). Every decoded output matched the target file by SHA-256. Every job ran on 1 core (plus 8 cores for multithreaded tools), in randomized order per group. When a tool skipped or could not handle a file (for example, `brotli` over 48 MB), that file counted as standalone `zstd -19` so totals stayed comparable.
- **Timing threshold:** Re-timing 4,764 random jobs the next day shifted most runtimes by up to 10% (patch sizes were identical). Timing differences under 10% therefore count as ties.

## By file type

![Patch size of ndelta compared with the best other tool across all 10 file types (light)](../assets/charts/by-kind-light.svg){ .light-only }
![Patch size of ndelta compared with the best other tool across all 10 file types (dark)](../assets/charts/by-kind-dark.svg){ .dark-only }

Total patch size as a share of total new-file bytes (and best competing tool on that group):

| File type (pairs) | Best other | `-1` | `-3` | `-5` | `-6` |
| --- | --- | --- | --- | --- | --- |
| Source code (320) | 3.20% (`brotli -q11`) | 4.28% | 3.18% | 2.72% | **2.65%** |
| Documents (320) | 3.41% (`brotli -q11`) | 4.17% | 3.36% | 2.91% | **2.81%** |
| Data files (320) | 1.91% (`brotli -q11`) | 2.36% | 1.86% | 1.62% | **1.59%** |
| Linux programs (60) | 10.36% (`zucchini`) | 10.30% | 8.39% | 8.05% | **7.97%** |
| Windows programs, Go (36) | 9.74% (`zucchini`) | 10.15% | 8.75% | 8.47% | **8.41%** |
| ARM programs, Go (40) | 11.89% (`hdiffz window`) | 11.84% | 9.62% | 9.21% | **9.12%** |
| PDFs, fonts, images (60) | 75.88% (`brotli -q11`) | 77.72% | 67.99% | 66.44% | **65.42%** |
| Apps and ZIP files (30) | 35.70% (`hdiffz window`) | 36.33% | 7.78% | **6.74%** | 7.07% |
| zstd packages (40) | 29.26% (unpack/repack) | 82.05% | 81.83% | 81.64%* | **26.83%** |
| Debian pkgs and tarballs (30) | 65.58% (unpack/repack) | 89.79% | 71.17% | 70.91% | **17.77%** |

\* With `--zstd-high`, `ndelta -5` drops zstd packages from 81.64% to **27.04%**. On Apps and ZIP files with `--no-containers`, `ndelta -3` is 35.80%, matching `hdiffz`.

Full 1-core and 8-core timings and peak memory tables for every tool and preset are in [`ndelta-bench/RESULTS.md`](https://github.com/ImGajeed76/ndelta-bench/blob/main/RESULTS.md).

## Multi-version histories

![Average patch size in multi-version histories (light)](../assets/charts/histories-light.svg){ .light-only }
![Average patch size in multi-version histories (dark)](../assets/charts/histories-dark.svg){ .dark-only }

- **45 text histories (30 versions each):** Referencing up to 16 earlier versions shrinks `ndelta -5` patches by **8%** compared with using only the previous version (252 B vs. 273 B; `ndelta -6` reaches 242 B) and leaves them **24% smaller** than `brotli -q11` given the same 16 versions concatenated (330 B).
- **5 binary and archive histories (10 versions each, previous version only):** `ndelta -5` averages 825 KB and `-3` averages 887 KB, compared with `hdiffz max` at 1.62 MB and `zstd -19` at 2.1 MB.

## Sending updates

The transfer grids below estimate total update time from patch size, tool CPU time, and link speed (without network latency or protocol overhead). Differences under 10% count as ties.

=== "8 cores"
    ![Fastest tool when many people download, 8 cores (light)](../assets/charts/send-many-8-cores-light.svg){ .light-only }
    ![Fastest tool when many people download, 8 cores (dark)](../assets/charts/send-many-8-cores-dark.svg){ .dark-only }

    ![Fastest tool for sending one update, 8 cores (light)](../assets/charts/send-once-8-cores-light.svg){ .light-only }
    ![Fastest tool for sending one update, 8 cores (dark)](../assets/charts/send-once-8-cores-dark.svg){ .dark-only }

=== "1 core"
    ![Fastest tool when many people download, 1 core (light)](../assets/charts/send-many-light.svg){ .light-only }
    ![Fastest tool when many people download, 1 core (dark)](../assets/charts/send-many-dark.svg){ .dark-only }

    ![Fastest tool for sending one update, 1 core (light)](../assets/charts/send-once-light.svg){ .light-only }
    ![Fastest tool for sending one update, 1 core (dark)](../assets/charts/send-once-dark.svg){ .dark-only }

- **Encode once, download many (8 cores):** `ndelta` wins **20** cells, ties **19**, and loses **11** of 50. Losses happen on fast links (100 Mbit/s to 10 Gbit/s) where CPU decode time outweighs transfer time and `brotli` or sending the uncompressed whole file finishes sooner.
- **Encode once, send once:** On slow links (1 to 10 Mbit/s), `ndelta` wins or ties most file types; on fast links (100 Mbit/s to 10 Gbit/s), `zstd -3` or sending the uncompressed whole file finishes sooner because encode CPU dominates wall time.

## Limits and caveats

These limits came up during the benchmark and affect how broadly the numbers generalize:

- **Go-heavy executable sets:** All Windows and ARM executables tested are Go binaries, along with half of the Linux ones (10 of 20). On the 10 Linux C/C++ binaries alone, `ndelta -3` is 9% smaller than the best other tool, while `ndelta -1` is 34% larger.
- **No other ZIP-unpacking tool tested:** The Apps and ZIP group shows the benefit of lossless container expansion against non-unpacking delta tools, not against other ZIP-aware patchers.
- **Cross-day timing drift:** Re-running 4,764 jobs the next day shifted apply times by up to 10% (mostly Linux kernel time on programs); patch sizes were byte-identical.
- **Single machine and file sizes:** Everything ran on one laptop fixed at 2.8 GHz, and the largest file in the dataset is 79 MB.

## Reproducing results

The complete dataset (`data/main.csv.zst`, `data/second-timing.csv.zst`, `data/library.csv`), file manifests (`files/`), harness (`harness/`), and chart/report scripts (`report/make_report.py`) are published in [ndelta-bench](https://github.com/ImGajeed76/ndelta-bench).
