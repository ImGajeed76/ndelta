---
title: Benchmarks and comparisons
description: How ndelta is benchmarked against other delta compressors across file types, transfer scenarios, and version histories (awaiting M18 measurements).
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

!!! warning "Pending Milestone 18 measurements"
    Published benchmark charts will be populated from the upcoming **Milestone 18 (M18)** run. Earlier milestone numbers are intentionally omitted here because they predate recent encoder and decoder changes.

## Methodology

- **Held-out corpora:** Pairs excluded from tuning across eight groups: source code, documents, structured data, fonts, images, Linux and Windows x64 executables, and Arch Linux packages.
- **Verified round-trips:** Every decoded output is verified byte-for-byte against the target.
- **Compared tools and threading:** `gdelta`, `xpatch`, `xdelta3`, `zstd --patch-from`, `bsdiff`, `HDiffPatch`, `brotli -D`, and `Zucchini + xz`, measured on the same machine and files at fast and slow settings. Timings measure wall-clock time on all available cores (with multi-threading enabled where a tool supports it; single-threaded tools run on one core). Exact command lines, timeout rules, and memory limits live in `research/RESULTS.md` in the repository.
- **Frontier charts:** Each point is one tool's median per-pair ratio: delta size vs. smallest (y-axis) and encode or decode time vs. fastest (x-axis). **Lower-left is better** (`1.0` means best on at least half of pairs). A blue line connects `ndelta` levels `0`–`6`; a dashed line traces the competitor Pareto frontier.

## Overall size vs. speed frontier

<!-- PLACEHOLDER(M18): Insert overall frontier chart (light/dark SVG pair: overall-light.svg / overall-dark.svg) plotting median normalized delta size vs. decode time and vs. encode time across all held-out pairs (each tool as a point, ndelta levels 0-6 connected, competitor Pareto frontier dashed). Include M18 commit SHA, run date, hardware spec, thread mode (all cores), total pair count, and handling of timed-out tools. -->

!!! note "Placeholder — M18 overall frontier chart"
    **Needs from M18:** Overall size-vs-decode-time and size-vs-encode-time frontier charts (tools as points), commit SHA, run date, hardware spec, thread mode (all cores), total held-out pair count, and peak-memory / timeout notes.

## Per-file-type frontiers

M18 publishes separate decode- and encode-time frontiers per group, excluding tools or levels completing under 90% of a group's pairs within the timeout.

<!-- PLACEHOLDER(M18): Insert per-group decode-time frontier chart (groups-decode-light.svg / groups-decode-dark.svg) and encode-time frontier chart (groups-encode-light.svg / groups-encode-dark.svg) across all 8 groups, with per-group pair counts, exclusion/timeout notes (e.g., level 6 timeouts on the largest executables), and a compact summary table for levels 1, 3, and 5 (size ratio c, encode speed ratio s_enc, decode speed ratio s_dec). -->

!!! note "Placeholder — M18 per-group frontier charts"
    **Needs from M18:** Decode-time and encode-time frontier charts for all 8 file groups (tools as points), per-group pair counts, exclusion/timeout notes (e.g., level 6 on the largest executables), and summary ratios for levels 1, 3, and 5.

## Transfer scenarios

The scenario matrix tests file groups across multiple link speeds, measuring both live (encode + transfer + decode) and encode-once/download-many update latency where CPU time dominates fast links.

<!-- PLACEHOLDER(M18): Insert M18 scenario-matrix dimensions (file groups x link speeds x transfer modes), win count (X of N cells won), and exact margin/opponent for any lost cells. -->

!!! note "Placeholder — M18 transfer scenario summary"
    **Needs from M18:** Matrix axes (file groups, link speeds, and live vs. download-many modes), `ndelta` win count out of total cells, and exact margin/opponent for any lost cells.

## Multi-version histories

History benchmarks give `ndelta` 16 prior versions natively and compare against the best single-base competitor given those same versions concatenated, plus `ndelta` two-parent merge deltas compared against single-parent (`parent-1`) deltas.

<!-- PLACEHOLDER(M18): Insert M18 16-version history total size ratios (level 3 and level 5 vs. best competing tool on concatenated versions, across tested repositories) and merge-commit size ratios (total and median per file vs. parent-1 alone). -->

!!! note "Placeholder — M18 history benchmark results"
    **Needs from M18:** Level 3 and level 5 total-byte ratios on 16-version chains across tested repositories (vs. best competitor on concatenated versions), plus two-parent merge total and median per-file ratios (vs. `parent-1` alone).

## Reproducing results

Scripts, exact tool command lines, historical milestone logs, and plotting code live in `research/RESULTS.md`, `research/LOG.md`, and `research/tools/` in the repository.
