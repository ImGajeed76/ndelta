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
