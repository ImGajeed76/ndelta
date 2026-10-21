# Credits

ndelta-zstd is ndelta's own code, written from the format's specification.

- **Zstandard** by Yann Collet and the zstd contributors (Meta); the format is described in
  RFC 8878 ("Zstandard Compression and the 'application/zstd' Media Type", Collet and
  Kucherawy, 2021) and in the zstd repository's `doc/zstd_compression_format.md`. zstd is
  BSD-licensed (or GPLv2); no code of it is in this crate.
- **The encoder** (`src/enc`) reproduces libzstd 1.5.7's output byte for byte, so it follows
  the decisions of libzstd's compressor: FSE normalization and table building, Huffman tree
  building with its depth limit and sort order, table modes and their cost estimates, block
  pre-splitting. It was written after reading libzstd's source (BSD licence, Copyright (c)
  Meta Platforms, Inc. and affiliates), not translated from it; the numeric constants those
  decisions use (rounding thresholds, the −log2 table, splitting thresholds) are libzstd's,
  as matching output requires.
- **xxHash** (XXH64, for the frame checksum) by Yann Collet, BSD 2-clause; written here from
  its specification.
