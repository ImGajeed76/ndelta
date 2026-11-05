# Static dictionary (helper core, rounds 6-7, 2026-11-05)

The static dictionary of new text (`crates/ndelta/src/dict.bin`, `dict.rs`; format in
research/FORMAT.md, "Static dictionary") and how it was made. Every step uses files independent
of every benchmark set: Rust crates' READMEs and sources in ~/.cargo/registry, /usr/share/doc,
Python, Perl, C headers, Rust std; at most two files per project (239 documents, 500 sources).

- `brotli-research.patch`: brotli 1.2.0 (github.com/google/brotli, d89c4b1) with environment
  hooks: `BR_NODICT=1` no static dictionary matches, `BR_IDONLY=1` identity transforms only,
  `BR_ALLOW=<file>` a byte per word (dictionary order) allowing it, `BR_LOG=1` the decoder
  prints each dictionary reference (`D len word transform outlen`). Built with
  `gcc -O2 -Ic/include c/common/*.c c/enc/*.c c/dec/*.c c/tools/brotli.c -lm`.
- `brlog.py`: brotli -q11 on the training files (no base), logs the references used.
- `mkdict.py`: ranks brotli's words by that use (words used in at least 2 files, by bytes
  saved) and writes the word list: `--kb 32` keeps the top 32 KiB of word bytes, most often used
  first (`dict.bin`: 3,902 words).
- `worddump.py` and `gen_word_tables.py`: the fast layout's static frequencies of words per
  table set, literal context and form, and of their ranks' codes (`fast_words.rs`), counted
  from level-3 encodes of the training files from an empty base (research build,
  `NDT_WORDDUMP=1`).
- `dv.py`, `sim3.py`: round 6's variant sizes per pair and offline estimates (research knobs
  of round 6, no longer in the library).
