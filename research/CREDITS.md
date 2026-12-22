# Credits

Ideas this work builds on, and who they come from. Details and links are in
[literature.md](literature.md).

- **Gdelta**: Haoliang Tan et al., GEAR-hash delta encoding; Rust port by Oliver Seifert.
- **xpatch**: Oliver Seifert. Specialized encodings for single insertions and removals, and tags
  for choosing the base.
- **LZMA** (range coder, matched literals, rep distances, optimal parser): Igor Pavlov.
- **Relative Lempel-Ziv**: S. Kuruppu, S. J. Puglisi, J. Zobel (SPIRE 2010, ACSC 2011).
- **zdelta**: D. Trendafilov, N. Memon, T. Suel (2002). Reference pointers into the base.
- **bsdiff**: Colin Percival (2003). Suffix sorting, approximate matches with add-diffs.
- **zstd `--patch-from`**: Yann Collet, Nick Terrell, Bimal Kumar Dhakal (Meta). Reference
  prefix plus long-distance matching; the main baseline.
- **Bit-optimal LZ77**: P. Ferragina, I. Nitto, R. Venturini (SODA 2009).
- **Zucchini/Courgette** (Google Chrome): reference and label correction for executables; the
  target-shift lists and the page maps of reference targets are reference deltas without
  disassembly, and the ARM64 and PE work followed Zucchini's choice of reference types.
- **Asymmetric numeral systems (rANS)**: Jarek Duda. Interleaved rANS as popularized by
  Fabian Giesen (ryg_rans). Used for the separated literal stream.
- **divsufsort**: Yuta Mori (suffix array construction); Rust port by Amos Wenger.
- **Longest previous factor via suffix array and LCP**: Crochemore, Ilie and others.
- **Adaptive-rate probability counters**: PAQ/LPAQ family (Matt Mahoney and contributors),
  LZMA (Igor Pavlov).
- **Repeat offsets**: LZMA rep0–rep3 and zstd repcodes. The diagonal rep here is the delta
  analogue of zstd's offset repeat.
- **Skip acceleration over incompressible data**: LZ4 (Yann Collet).
- **BCJ filters** (xz/LZMA SDK, Igor Pavlov and Lasse Collin): the ARM64 filter layer (`0x44`,
  BL and ADRP made absolute) follows xz's ARM64 BCJ; the x86 BCJ was tried and was negative here.
- **Code signatures** (filter 8): the layout of Mach-O embedded signatures and code
  directories as Apple's xnu `cs_blobs.h` and `codesign` describe them; SHA-256 (FIPS 180-4)
  with the x86 SHA extensions as in Intel's white paper (Gulley, Gopal, Yap, Feghali, Guilford,
  Wolrich, 2013) and with the ARMv8 cryptographic extension's SHA2 instructions.
- **deltabench** corpus and harness: Oliver Seifert.
- **tANS / FSE**: Jarek Duda (ANS); Yann Collet (FSE, the table construction and the
  backward bitstream used by the fast layout).
- **Sequences of literal-run, offset and match-length codes with raw extra bits, and
  predefined tables for small inputs**: zstd (Yann Collet, Nick Terrell and contributors).
  ndelta's fast layout follows that structure with its own source alphabet and contexts.
- **libzstd's compressor** (Yann Collet, Nick Terrell and the zstd contributors, Meta; BSD):
  `ndelta-zstd`'s encoder makes the same decisions as libzstd 1.5.7 and 1.5.6 (FSE and
  Huffman table building, optimal parser and its statistics, block splitters, the tool's
  multithreaded framing), so that zstd frames in the container layer are rebuilt byte for
  byte; written after reading libzstd's source, see that crate's CREDITS.md.
- **brotli's static dictionary** (RFC 7932; Jyrki Alakuijala, Zoltán Szabadka and the Brotli
  Authors, Google; MIT): ndelta's static dictionary of new text is 3,902 of its words and
  brotli's word forms (case and spaces) in part; the words were ranked by how much brotli -q11
  saved with them on files independent of every benchmark set (Rust crates' READMEs and
  sources, /usr/share/doc, language standard libraries). Licence in `crates/ndelta/CREDITS.md`.
- **Training corpora**: tokio, rust-analyzer, mdn/content, React, pandas, Rails and
  PostgreSQL histories (their respective authors and licences).
- **preflate**: Dirk Steinke (original C++ preflate); Microsoft's Rust port `preflate-rs`
  (Kristof Roomp), whose prediction-plus-correction design inspired `ndelta-deflate`'s
  bit-exact deflate stream reconstruction (`preflate-rs` is used only in `research/examples`
  for comparison, not as a runtime dependency). The idea of delta-coding inside compressed
  containers also appears in precomp (Christian Schneider) and in Google's archive-patcher
  for APKs.
- **miniz_oxide** (Frommi, oyvindln and contributors): used in differential tests for
  `ndelta-deflate`'s inflate implementation.
- **memchr** (Andrew Gallant): used in differential tests for `ndelta-memmem`'s SIMD
  substring search.
- **Windows exception tables (.pdata) as deltas of starts and lengths**: the idea of coding
  tables of sorted addresses by differences is old (e.g. delta-coding of relocation tables in
  Courgette and in executable packers), applied here to `RUNTIME_FUNCTION`.
