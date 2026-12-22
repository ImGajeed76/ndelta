# Credits

This crate's code is written for ndelta. What it does was learned from reading:

- **zlib** 1.3.1 by Jean-loup Gailly and Mark Adler (zlib licence). The deflate in
  `src/zlib.rs` and `src/trees.rs` makes the same decisions as zlib's `deflate.c` and
  `trees.c` (hash chains, the level table, lazy matching, block ends, Huffman tree building
  with its tie-breaking and length overflow fix-up), so that it writes the same bytes.
  zlib's licence:

  > This software is provided 'as-is', without any express or implied warranty. In no event
  > will the authors be held liable for any damages arising from the use of this software.
  >
  > Permission is granted to anyone to use this software for any purpose, including
  > commercial applications, and to alter it and redistribute it freely, subject to the
  > following restrictions:
  >
  > 1. The origin of this software must not be misrepresented; you must not claim that you
  >    wrote the original software. If you use this software in a product, an acknowledgment
  >    in the product documentation would be appreciated but is not required.
  > 2. Altered source versions must be plainly marked as such, and must not be
  >    misrepresented as being the original software.
  > 3. This notice may not be removed or altered from any source distribution.
  >
  > Jean-loup Gailly, Mark Adler

- **preflate** by Dirk Steinke, and its Rust port **preflate-rs** by Microsoft (Apache
  License 2.0). The corrections in `src/correct.rs` follow their idea: predict each token of a
  stream with a deflate-like match finder, record only where the stream differs (block
  types and token counts, literals or matches where a match or literal was guessed, other
  lengths, the distance as a place on the hash chain, Huffman trees against the ones a zlib
  builder would make), and code that with an adaptive binary arithmetic coder; the
  predictor's settings come from trying them on the stream; hash variants as forks use
  (four bytes, as Chromium's zlib). The code is ndelta's own. The test files in
  `tests/preflate-samples` are preflate-rs's, under its licence (Apache License 2.0,
  `tests/preflate-samples/LICENSE`). `preflate-rs` is not a dependency of this crate; it is used
  only in the workspace's `research/examples` for comparison.

- **RFC 1951** (DEFLATE Compressed Data Format Specification 1.3, P. Deutsch) for inflate.
