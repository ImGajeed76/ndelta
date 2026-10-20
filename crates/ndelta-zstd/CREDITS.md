# Credits

ndelta-zstd is ndelta's own code, written from the format's specification.

- **Zstandard** by Yann Collet and the zstd contributors (Meta); the format is described in
  RFC 8878 ("Zstandard Compression and the 'application/zstd' Media Type", Collet and
  Kucherawy, 2021) and in the zstd repository's `doc/zstd_compression_format.md`. zstd is
  BSD-licensed (or GPLv2); no code of it is in this crate.
- **xxHash** (XXH64, for the frame checksum) by Yann Collet, BSD 2-clause; written here from
  its specification.
