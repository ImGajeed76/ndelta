# Credits

ndelta-xz is ndelta's own code, written to give the same bytes as liblzma.

- **XZ Utils / liblzma** by Lasse Collin and the XZ Utils contributors (liblzma is 0BSD).
  An encoder can only write liblzma's exact output by making liblzma's decisions. The
  match finders (hash chains and binary trees with their hashes, depths and position
  offsets), the fast and normal parsers, the price tables, the range encoder's byte output,
  the LZMA2 chunking, and the block and stream framing of the single- and multithreaded
  encoders therefore follow liblzma 5.8's source closely, written anew in Rust from reading
  it. One detail matters and is easy to miss: liblzma queues a symbol's bits and applies their
  probability updates after the symbol, so a length price table refreshed in the middle of a
  symbol sees the probabilities from before it.
- The decoder follows the LZMA/LZMA2 and .xz file format specifications (.xz format by
  Lasse Collin and Igor Pavlov; LZMA by Igor Pavlov).
- liblzma (through the `liblzma` crate) is the reference in this crate's tests and fuzz
  targets only.
- `tests/files/` are XZ Utils 5.8.1's test files, unchanged (0BSD; see `tests/files/README`):
  valid, broken and unsupported streams the decoder must handle as liblzma does.
- `tests/xz_utils_inputs.rs` generates the inputs of XZ Utils' compression tests
  (`tests/create_compress_files.c`: abc, random, text) and encodes them at every preset.
