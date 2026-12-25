# Benchmark results

The full benchmark suite, raw measurement data (1,092,031 runs across 1,256 held-out pairs and 50 multi-version histories), file manifests with SHA-256 checksums, harness scripts, methodology, and caveats live in the companion repository:

- **[ImGajeed76/ndelta-bench](https://github.com/ImGajeed76/ndelta-bench)**
- Full tables and charts: [RESULTS.md](https://github.com/ImGajeed76/ndelta-bench/blob/main/RESULTS.md)
- Machine, tool versions, exact commands, and repeatability checks: [METHOD.md](https://github.com/ImGajeed76/ndelta-bench/blob/main/METHOD.md)

## Summary (`ndelta 0.1.0`, commit `b58a7246`)

Measured on an AMD Ryzen AI MAX+ PRO 395 fixed at 2.8 GHz (boost and SMT off, inputs and outputs in RAM), with `--check` enabled and every decoded output verified by SHA-256. Patch size is total patch bytes divided by total new-file bytes.

| File type (pairs) | Best other tool | ndelta `-1` | ndelta `-3` | ndelta `-5` | ndelta `-6` |
| --- | --- | ---: | ---: | ---: | ---: |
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

\* With `--zstd-high`, `ndelta -5` reaches **27.04%** on zstd packages. On Apps and ZIP files with `--no-containers`, `ndelta -3` is 35.80% (matching `hdiffz`).

See [docs/explanation/benchmarks.md](../docs/explanation/benchmarks.md) and [ndelta-bench](https://github.com/ImGajeed76/ndelta-bench) for multi-version history results, transfer-speed scenarios, 1-core and 8-core timings, peak memory, and benchmark limits.
