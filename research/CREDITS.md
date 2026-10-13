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
- **Zucchini/Courgette** (Google Chrome): reference and label correction for executables.
- **Asymmetric numeral systems (rANS)**: Jarek Duda. Interleaved rANS as popularized by
  Fabian Giesen (ryg_rans). Used for the separated literal stream.
- **divsufsort**: Yuta Mori (suffix array construction); Rust port by Amos Wenger.
- **Longest previous factor via suffix array and LCP**: Crochemore, Ilie and others.
- **Adaptive-rate probability counters**: PAQ/LPAQ family (Matt Mahoney and contributors),
  LZMA (Igor Pavlov).
- **Repeat offsets**: LZMA rep0–rep3 and zstd repcodes. The diagonal rep here is the delta
  analogue of zstd's offset repeat.
- **Skip acceleration over incompressible data**: LZ4 (Yann Collet).
- **BCJ x86 filter** (tried; negative here): xz/LZMA SDK (Igor Pavlov, Lasse Collin).
- **deltabench** corpus and harness: Oliver Seifert.
- **tANS / FSE**: Jarek Duda (ANS); Yann Collet (FSE, the table construction and the
  backward bitstream used by the fast layout).
- **Sequences of literal-run, offset and match-length codes with raw extra bits, and
  predefined tables for small inputs**: zstd (Yann Collet, Nick Terrell and contributors).
  ndelta's fast layout follows that structure with its own source alphabet and contexts.
- **Training corpora**: tokio, rust-analyzer, mdn/content, React, pandas, Rails and
  PostgreSQL histories (their respective authors and licences).
