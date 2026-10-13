# Delta Compression: Literature and State-of-the-Art Survey

Scope: the techniques we can use for **ndelta**, a Rust delta compressor. It is text-first (source code, markdown, configs) but also general purpose, including binaries. The goal is patches clearly smaller than xdelta3/VCDIFF, bsdiff, `zstd --patch-from` (even at `-19/--ultra --long`), xpatch and gdelta, at similar encode/decode speed.

Compiled 2026-10-13. Numbers carry their source. Numbers marked **[mem]** come from my memory of the cited paper or source because the primary PDF couldn't be fetched. Treat them as approximate and verify before quoting them externally.

---

## 0. Executive framing

A delta compressor has to make five independent decisions. Every tool below is a point in this space:

| Axis | Options seen in the literature |
|---|---|
| **A. Match discovery** | rolling-hash block index (rsync, xdelta, fossil, git, open-vcdiff), Gear/CDC word index (Ddelta/Edelta/Gdelta), hash chains / binary trees (zstd, LZMA), suffix array of the base (bsdiff, HDiffPatch, RLZ), line diff (Myers/histogram/patience), structure-aware disassembly (Courgette/Zucchini) |
| **B. Parsing** | greedy (xdelta, gdelta), lazy (zstd mid levels), price-based optimal DP (LZMA, zstd btopt/btultra, bit-optimal LZ77) |
| **C. Addressing of source copies** | absolute (git, fossil, zstd dictionary offsets), address caches (VCDIFF near/same/here), cursor-relative "seek" (bsdiff, Zucchini delta-encoded src skips, RLZ "relative pointers"), repcodes (zstd/LZMA/brotli) |
| **D. Residual representation** | literals (all), byte-wise subtraction "add/diff" stream over approximate matches (bsdiff, Zucchini raw deltas), "matched/delta literals" (LZMA literal-after-match, Oodle sub-literals), symbolic reference correction (Courgette/Zucchini) |
| **E. Entropy coding** | none (git, fossil, VCDIFF uncompressed), external general-purpose (bsdiff+bzip2, xdelta3 secondary DJW/LZMA, git zlib, HDiffPatch zstd/lzma), integrated static (zstd FSE/Huffman), integrated adaptive (LZMA binary RC, CM) |

**The main lever for text.** Small source-code edits in a large file have two cost components: (1) the cost of re-synchronizing after each edit, meaning the offset and length of the next copy, and (2) the cost of the inserted or changed bytes. `zstd --patch-from` does (2) well with Huffman literals, but it does (1) badly. After an insertion of k bytes, the next copy's offset changes by k, so repcodes don't fire, and zstd pays a full `log2(window)`-bit offset (≈20–27 bits plus FSE overhead) at nearly every edit. bsdiff, VCDIFF HERE-mode, Zucchini and RLZ-relative-pointer schemes all address this with *cursor-relative* source addressing. No mainstream tool combines cursor-relative addressing with optimal parsing, good literal modeling and adaptive entropy coding. That gap is the opportunity.

**Decode speed is cheap to buy for literal modeling.** For a typical text delta the patch is 0.1–3% of the output. Decode time is dominated by memcpy of copied ranges, which runs at multi-GB/s. A CM-style literal coder running at only 5–20 MB/s over the *patch's* literal bytes adds less than 1 ms per 10 KB of literals. Heavier per-literal modeling is therefore affordable, which is not true for a general compressor. Keep a fast path for patches that are mostly literals, such as new files.

---

## 1. Classic delta encoders

### 1.1 VCDIFF (RFC 3284), xdelta3, open-vcdiff

**Format (RFC 3284, Korn, MacDonald, Mogul, Vo 2002).** The target is split into *windows*. Each window has a source segment (from the source file or from earlier target data) and three sections: **data** (ADD/RUN bytes), **instructions**, and **addresses**. The instructions are ADD, RUN and COPY. A 256-entry *code table* maps one opcode byte to one or two instructions with small sizes embedded. The default table packs common pairs such as ADD(1–4)+COPY(4–6) and COPY(4)+ADD(1) into a single byte.

**Address cache (worth studying).** A COPY address is encoded in one of several modes:
- `VCD_SELF`: absolute.
- `VCD_HERE`: `here - addr`, so backwards relative to the current position.
- *near cache*: s_near=4 recent addresses, address = near[i] + small offset.
- *same cache*: s_same=3 × 256 slots hashed on `addr mod (256*3)`, exact repeat, address sent as 1 byte.

The mode is folded into the opcode. This is a crude form of cursor-relative addressing: "near" with a recent copy end approximates "continue after the last copy".

**xdelta3 (Josh MacDonald).**
- Matching: a large-block rolling hash over the source (checksum on `-B` source window, default 64 MB) plus a small-block hash over target history. Greedy/lazy matching with compression levels -1..-9.
- Optional secondary compression of the three sections: `-S djw` (static Huffman, multi-table), `-S fgk` (adaptive Huffman), or `-S lzma`.
- Weaknesses: misses matches beyond the source window (`-B` must be set to the file size); the parse is greedy and not cost-based; and with the VCDIFF instruction/address coding, plain section compression can't model cross-field correlations.

**open-vcdiff (Google).** Bentley–McIlroy block fingerprints, fixed block size 16 bytes in the source dictionary, then target scanning with extension. No secondary compression, and it relies on gzip/brotli transport compression. Used in Google SDCH (dead).

**Numbers.**
- zstd wiki: "patch sizes comparable across zstd, SmartVersion and Xdelta, Xdelta slightly behind". Xdelta is faster at creating patches on text, zstd on binary, and zstd is fastest at extraction ([zstd wiki](https://github.com/facebook/zstd/wiki/Zstandard-as-a-patching-engine)).
- 2019 corpus (binaries + emacs/gcc sources): xdelta3-9 had the smallest total on "hand-modified sources" (2.39 MB vs bsdiff 2.86 MB). bsdiff won on recompiled binaries (0.49 MB vs 1.24 MB) ([zork.net 2019](https://zork.net/~st/jottings/delta-compression-tests-2019.html)).
- HDiffPatch author's APK benchmark: zstd --patch-from 53.15% vs xdelta3 54.51% average ([HDiffPatch](https://github.com/sisong/HDiffPatch)).
- xpatch article (git histories, median per-file delta): vcdiff 97 B vs gdelta 69 B on tokio, and 50 B vs 26 B on mdn/content. Most of the VCDIFF cost on tiny deltas is header and window overhead ([dev.to](https://dev.to/imgajeed76/i-got-obsessed-with-2-byte-deltas-and-built-a-delta-compressor-that-actually-hits-them-4332)).

**Steal:** the separate instruction/address/data streams; the address-mode family (HERE / near / same), generalized to a context-modeled choice; and the paired-instruction opcodes (ADD+COPY in one symbol), which matter for tiny edits.
**Avoid:** per-window headers, greedy parsing, and non-adaptive secondary compression.

Refs: [RFC 3284](https://www.rfc-editor.org/rfc/rfc3284), [xdelta](https://github.com/jmacd/xdelta), [open-vcdiff](https://github.com/google/open-vcdiff).

### 1.2 zdelta (Trendafilov, Memon, Suel 2002)

- A modified zlib: LZ77 where matches can point into the reference *or* into already-coded target.
- It keeps **multiple pointers**, including a pointer into the reference that follows the last match. Each match is coded relative to one of these pointers (target-pointer, two reference pointers), with the pointer choice and sign folded into the length/flag Huffman codes.
- Huffman codes come from deflate.
- This was effectively early "cursor-relative addressing + entropy coding", and it beat vcdiff/xdelta on the classic gcc/emacs data.

**Numbers [mem]** (Suel & Memon delta-compression chapter, gcc 2.7.0→2.7.1 and emacs 19.28→19.29 tarballs, about 27 MB each):

| Tool | gcc | emacs |
|---|---|---|
| gzip | ≈7.5 MB | ≈8.2 MB |
| xdelta | ≈461 KB | ≈2.1 MB |
| vcdiff | ≈289 KB | ≈1.8 MB |
| zdelta | ≈250 KB | ≈1.47 MB |

So zdelta was about 15–20% better than vcdiff, mainly due to the reference-pointer addressing and Huffman coding.

**Steal:** multiple moving reference pointers with entropy-coded selection. This is the direct ancestor of what we want.

Refs: [TR-CIS-2002-02](https://cse.engineering.nyu.edu/tr/tr-cis-2002-02.pdf), [Suel delta chapter](https://research.engineering.nyu.edu/~suel/papers/delta-chap.pdf).

### 1.3 bsdiff (Percival 2003) and descendants

**Mechanism.**
1. Suffix-sort the old file with qsufsort (Larsson–Sadakane), O(n log n), about 17n memory for the encoder.
2. Scan the new file. At each position, binary search the suffix array for the longest exact match.
3. Extend into **approximate matches**. Forward and backward extension accept a region as long as more than about 50% of bytes agree (score `2*matches - len` is maximized). Overlaps between consecutive regions are resolved by choosing the split that maximizes matched bytes.
4. Emit control triples `(add_len, copy_len, seek)`:
   - `add_len` bytes are coded as `new[i] - old[j]` (byte-wise subtraction, the **diff/add stream**).
   - `copy_len` bytes are inserted verbatim (the **extra stream**).
   - `seek` moves the old cursor **relative** to the current position.
5. Three streams, each bzip2-compressed.

**Why it works on binaries.** Recompiled code differs in scattered pointer/offset bytes. Inside an approximate match the subtraction stream is mostly zeros with small repeated deltas (e.g. +0x10 everywhere a shifted address appears), which bzip2/BWT compresses well.

**Why it is weaker on text.** Text edits change lengths, so alignment breaks and the "approximate match" regions are short. The add stream then carries real content without a literal model, and `seek` values are full varints. 2019 corpus: on hand-modified sources bsdiff lost to xdelta3-9 (2.86 MB vs 2.39 MB). Encoding memory and speed are poor: the zstd wiki says level 1 `--patch-from` is more than 200× faster, and the Arch thread reports bspatch needing about 16× the file size in some builds.

**Numbers.**
- Ubuntu/Percival: 50–80% smaller than Xdelta on executables.
- Blender binary: xdelta3 10.4 MB, xdelta3 -9 9.9 MB, bsdiff 4.7 MB ([pacman-dev](https://lists.archlinux.org/pipermail/pacman-dev/2014-March/018941.html)).
- 2019 corpus totals: bsdiff 7.93 MB vs xdelta3-9 9.79 MB.
- Brevo marketing-email HTML: bsdiff 49.4 KB vs go-delta 59.5 KB ([Brevo](https://engineering.brevo.com/delta-compression/)).

**Variants.**
- *qbsdiff* (Rust, ≈22 MB/s per the gdelta docs, which also give "84% space saved" on their mixed set vs xdelta3 81%, xpatch 75%, gdelta 63%).
- *bidiff* (Rust, divvun): ADD/COPY/SEEK with varints and zstd.
- Endsley bsdiff (streaming).
- Google's Android `bsdiff` with brotli and `imgdiff`/`puffin` (decompress deflate streams before diffing).
- Courgette's modified bsdiff with varints.
- HDiffPatch (below).

**Steal:**
- A suffix array of the base for exhaustive longest-match queries. These are cheap to build with SA-IS/libsais, which runs at roughly 50–150 MB/s single-thread [mem].
- The **subtraction residual** as an *option* inside a copy: a "copy-with-patch" op for same-length substitutions.
- **Cursor-relative seek.**

Refs: [bsdiff paper (Wayback)](https://webcf.waybackmachine.org/web/20220506035757/https://www.daemonology.net/papers/bsdiff.pdf), [bidiff](https://github.com/divvun/bidiff).

### 1.4 HDiffPatch / sfpatcher (sisong)

- Suffix-array match finding on the old file with a "cover" selection, i.e. bsdiff-style approximate covers with a cost-aware filter that drops covers which don't pay for themselves.
- The output streams (covers, new data) are compressed with zstd/lzma2/zlib/bzip2.
- Supports directories, streaming patch with O(1)-ish memory (`-s` mode uses a rolling-hash index instead of SA), and bsdiff4/VCDIFF-compatible output.
- sfpatcher targets APKs, diffing *decompressed* zip entries and re-compressing deterministically.
- Reported as among the smallest patches in an IoT firmware study ([arXiv 2505.13764](https://arxiv.org/pdf/2505.13764)). The author reports "much faster than bsdiff, smaller patches".
- **Steal:** the cost filter on covers (a cover must save more than it costs) and stream-separated secondary compression.

Ref: [HDiffPatch](https://github.com/sisong/HDiffPatch).

### 1.5 Courgette and Zucchini (Chrome)

**Courgette (2009).**
1. Disassemble the x86 PE.
2. Replace absolute/relative address operands with **labels** (indices into address tables).
3. Align the old and new label assignments so the same function gets the same label.
4. Run bsdiff on the label-ized form, compress with lzma.
5. Reassemble on the client.

Famous example [mem]: a Chrome update was 10,385,920 B full, 704,512 B with bsdiff, and 78,848 B with Courgette, about 9× smaller than bsdiff.

**Zucchini (≈2018+, replaced Courgette).** A generalized version of the same idea ([README](https://chromium.googlesource.com/chromium/src/+/HEAD/components/zucchini/README.md)):
- Disassemblers for PE/ELF/DEX across x86/x64/ARM/AArch64/Dalvik extract *references* (location, target, type), grouped into target *pools*.
- *Equivalences* (src_off, dst_off, len) are found on a projected image. Targets in matching positions are *associated* and receive the same *label*. Each reference is replaced by its label, which yields an "encoded image" where moved code compares equal.
- The patch contains:
  - equivalences (delta-encoded src skips, dst skips, lengths);
  - extra data (raw new bytes);
  - **raw deltas** (bsdiff-like bytewise corrections inside equivalences, offsets delta-coded with bias -1);
  - **reference deltas** (signed corrections in label space);
  - extra targets.
- Everything is varint-coded and then 7z/LZMA-compressed.
- Generation takes about 15–20 min and 1 GB RAM for Chrome; apply is cheap.

**Text analogue.** The "reference" in source code is the *identifier*. Renames are the textual analogue of relocated addresses: `foo` becomes `bar` in 40 places, so 40 literal edits. A token-level rename/substitution model (Section 9, idea #9) is the Zucchini idea for text.

**Steal:** delta-coded (src_skip, dst_skip, len) equivalences, separating "where copies come from" from "what changed inside them", and preprocessing/normalization so that semantically unchanged content compares byte-equal.

### 1.6 git pack deltas

- Format (`diff-delta.c`, `patch-delta.c`):
  - header: varint src_size, varint dst_size;
  - COPY op: `1xxxxxxx`, where the low 7 bits are flags for which offset bytes (4) and size bytes (3) follow; size 0 means 0x10000;
  - INSERT op: `0nnnnnnn`, then 1–127 literal bytes.
- Match finding: Rabin fingerprint over **16-byte** windows (RABIN_WINDOW=16) of the source, indexed at non-overlapping block boundaries, hash buckets capped to bound worst case. Greedy extension forward and backward (backward extension can absorb preceding inserts).
- The whole delta object is then **zlib-compressed** in the pack.
- Base selection in `pack-objects`: sort by type, path-name hash, then size; sliding window `--window=10`; chain depth `--depth=50`. Candidates are tried and the smallest delta is kept. Reverse deltas: newest objects are stored whole.
- **Steal:** *base selection* by trying multiple candidates, and the observation that tiny formats + deflate are hard to beat for tiny edits. git's cost per small edit is roughly 2–5 B COPY + 1 B INSERT header + literals, and zlib then removes little.

### 1.7 Fossil delta

- Format: text-safe. Base-64 integers, `<len>\n` header, ops `<cnt>@<offset>,` (copy) and `<cnt>:<bytes>` (insert), trailing `<checksum>;`.
- Encoder ([algorithm doc](https://www2.fossil-scm.org/home/doc/tip/www/delta_encoder_algorithm.wiki), [delta.c](https://fossil-scm.org/home/doc/tip/src/delta.c)):
  - rsync-like Adler-ish rolling hash over NHASH=16-byte windows, sampled every 16 bytes of the source;
  - the target is scanned with the rolling window, matches are extended backward and forward;
  - a copy is emitted only if it is cheaper than inserting the literal.
- No entropy coding; Fossil zlib-compresses the stored artifact.
- **Steal:** "emit copy only if it's cheaper" (a primitive cost model). Otherwise it is a baseline only.

### 1.8 rsync / librsync

- Two-party protocol. The receiver sends per-block weak (Adler-32-like rolling) and strong (MD4/MD5/BLAKE2) signatures. The sender rolls over the new file and emits block-copy or literal.
- Block size is roughly √n by default (rsync uses ≈700 B minimum).
- Compression ratio is bounded by block granularity: edits cost at least one block of literals.
- The librsync delta format is a simple command stream.
- Relevance: only if ndelta ever needs *remote* deltas without the base. Otherwise the block granularity is a ratio cap.

Refs: [rsync tech report](https://rsync.samba.org/tech_report/), [librsync](https://github.com/librsync/librsync).

### 1.9 Dedup-oriented fast delta: Ddelta, Edelta, Gdelta; resemblance detection (Finesse, Odess)

**Ddelta (Xia et al., Performance 2014).**
- Gear-based content-defined chunking into small "words" (about 32 B average).
- Words are fingerprinted with SpookyHash, and base words are indexed in a hash table.
- Target words are looked up, then matches extend over adjacent words.
- 2.5–8× faster encode than Xdelta/Zdelta, at a lower ratio.

**Edelta (HotStorage 2015).** Exploits *word-content locality*: after one matched word, greedily byte-compare forward ("word enlarging"), skipping chunking, hashing and indexing of the following words. 3–10× faster than Ddelta/Xdelta/Zdelta with little ratio loss ([paper](https://ranger.uta.edu/~jiang/publication/Conferences/2015/2015-hotstorage15-Edelta-%20A%20Word-Enlarging%20Based%20Fast%20Delta%20Compression%20Approach.pdf)).

**Gdelta (Tan et al., IEEE 2020 / ACM TOS 2024).**
- Fast Gear rolling hash over fine-grained words.
- An array-based index of base words, with *sampling indexing* (index every k-th word) and *skipping unmatched words*.
- Prefix/suffix matching.
- Then batch-compression of the residual (e.g. +zstd).
- Reported: 3.5–25× faster encode/decode than Xdelta/Zdelta, with 10–240% better ratio than Ddelta/Edelta ([IEEE](https://ieeexplore.ieee.org/document/9229609), [TOS summary](https://www.storagenewsletter.com/?p=286453)).
- Rust crate `gdelta` on a Ryzen 7800X3D:
  - encode 370–1080 MiB/s, decode 2.0–10.6 GiB/s;
  - mixed-set space saved: gdelta 63%, gdelta+zstd 70%, xpatch 75%, xdelta3 81%, qbsdiff 84% ([docs.rs](https://docs.rs/crate/gdelta/latest)).
- So gdelta is *fast but clearly worse in ratio* than suffix-array approaches.

**Finesse (FAST 2019)** and **Odess (ACM TOS 2023).**
- Finesse divides a chunk into fixed sub-chunks, computes per-sub-chunk features and groups them into super-features.
- Odess uses SIMD sub-window-parallel rolling (SWPR) Gear hashing plus content-defined sampling, and reports being about 31× faster than N-transform and about 8× faster than Finesse at resemblance detection ([Finesse](https://ranger.uta.edu/~jiang/publication/Conferences/2019/2019-FAST-Finesse.pdf), [Odess DOI](https://api.crossref.org/works/10.1145%2F3584663)).
- Relevance: **base selection** among many candidates (multi-version stores, directory diffs where files are renamed or moved).

**Steal:**
- Gear hash for fast anchoring. It is one table lookup plus shift-add per byte and SIMD-able.
- Edelta's "after a hit, just memcmp forward" (in text, matched regions are long, so this is the right fast path).
- Gdelta's sampled index for low-cost base indexing.
- Odess-style super-features if we do multi-file/dir mode.

### 1.10 xpatch (ImGajeed76, Rust, 2025)

- Classifies each change as ContinuousAdd, ContinuousRemove or Complex, using a common-prefix scan with AVX2.
- Tries the specialized encodings and keeps the smallest:
  - **Chars**: varint pos + raw bytes.
  - **Remove**: pos + len.
  - **Tokens**: a 2^14-word static frequency-sorted dictionary, greedy longest-match trie.
  - **Repetition**: pattern × count.
  - **gdelta** and **gdelta+zstd** for the Complex class.
- A 1-byte header packs 3 bits algorithm, 1 flag bit and 4 bits tag. The *tag* selects the base among the last N=16 versions, so reverts cost about 2 bytes.
- Median per-file deltas on git history:
  - tokio: xpatch_tags 2 B, sequential 68 B, gdelta 69 B, vcdiff 97 B;
  - mdn/content: 23 / 25 / 26 / 50 B.
- The author admits it is vcdiff-class on large structural rewrites ([article](https://dev.to/imgajeed76/i-got-obsessed-with-2-byte-deltas-and-built-a-delta-compressor-that-actually-hits-them-4332), [repo](https://github.com/ImGajeed76/xpatch)).
- License: AGPL/commercial.

**Steal:**
- **Near-zero header overhead.** For many-small-delta workloads the header dominates. zstd's frame header (≥6 B) + block header (3 B) + optional checksum (4 B) already costs 9–13 B, larger than xpatch's median.
- **Specialized fast path for single contiguous insert/delete.**
- **Multi-base selection** with a tiny tag.

xpatch is beatable by anything with a real entropy model on "Complex" edits, which is where most bytes are.

### 1.11 Other relevant formats

- **MS-PATCH / LZX DELTA** (Microsoft): LZX where the reference is prepended to the window; documents offset formatting with "aligned offset" bits and repeated-offset slots ([MS-PATCH](https://msopenspecs.microsoft.com/files/MS-PATCH/%5bMS-PATCH%5d-210817.docx)). Same model as zstd --patch-from.
- **Android update_engine `lz4diff`/`puffdiff`**: decompress then diff then recompress. Lesson: diff in the *uncompressed* domain. Same for **Donag** (ACM TOS 2022), which diffs inside compressed archives and reports 10–89% smaller than bsdiff/xdelta3 ([ACM](https://dl.acm.org/doi/10.1145/3507919)).
- **Ajtai, Burns, Fagin, Long, "Compactly encoding unstructured inputs with differential compression"** (JACM 2002):
  - one-pass and 1.5-pass linear-time differencing using footprint hashing + "correction" (tail-correction/checkpointing replaces earlier bad greedy encodings when a better match is found).
  - The "correcting" idea is a cheap approximation of optimal parsing.
- **Burns & Long, in-place reconstruction**: reorder copies to allow patching in place (memory-constrained targets).
- **Bentley & McIlroy (DCC 1999), "Data compression using long common strings"**: fingerprint every b-th position; the long-range pre-pass behind zstd LDM / open-vcdiff.
- **RangerDiff** (2025, hobby): on a markdown slide edit, `zstd -19 --patch-from` produced 73 B, beating xdelta3/bsdiff/git and RangerDiff (89 B) ([PR](https://github.com/terotests/RangerDiff/pull/3)). zstd is a strong baseline on small text edits; header and literal efficiency matter.

---

## 2. Dictionary / LZ approaches

### 2.1 zstd `--patch-from`

**Mechanism.** The old file is loaded as a *raw-content dictionary* via `ZSTD_CCtx_refPrefix`. Unlike a trained dictionary there is no entropy table preload, and the content is not indexed lazily: it is fully indexed by the match finder for the level. The window is raised to cover dict + src (dictionary limit raised from 32 MB to 2 GB in 1.4.6), and **LDM** (long-distance matching) is enabled automatically for large inputs. Matches are just ordinary zstd sequences with offsets reaching back into the prefix. Since 1.4.7 the optimal parser (`btopt/btultra/btultra2`, levels 16–22) handles the dictionary region properly, which gave a large ratio jump ([wiki](https://github.com/facebook/zstd/wiki/Zstandard-as-a-patching-engine)).

**zstd sequence coding.**
- Sequences are (literal_length, match_length, offset).
- Each is FSE-coded via a code + extra bits, with 3 interleaved FSE states (LL, ML, OF) decoded from a single backward bitstream.
- Literals use Huffman with 1 or 4 streams.
- Offsets: `OF code = floor(log2(offset))` + that many raw bits. So an offset into a 1 MB dictionary costs about 20 raw bits + the FSE symbol, whatever its predictability.
- **Repcodes**: 3 recent offsets (rep0, rep1, rep2, plus rep0-1 when LL=0). They help only when the *same distance* repeats, e.g. a same-length substitution or "skip a few changed bytes then continue". After an insertion or deletion of k bytes, the offset to continue in the base changes by k, and zstd must send a new full offset.

**LDM.** A Gear rolling hash; positions are inserted when the hash hits a mask (once per 2^hashRateLog bytes); `minMatchLength` default 64; bucketed hash table (bucketSizeLog) ([zstd_ldm.c](https://codebrowser.dev/linux/linux/lib/zstd/compress/zstd_ldm.c.html)). LDM sequences are fed as pre-seeded matches to the regular parser.

**Numbers.**
- Wiki: level 19 is comparable to bsdiff in size and better on larger patches; level 1 is more than 200× faster than bsdiff, level 3 more than 100×.
- HDiffPatch APK bench: zstd 53.15% vs xdelta3 54.51%.
- Cloudflare JS bundle (272 KB): gzip 92.1 KB vs delta-zstd against the previous version 2.6 KB ([Cloudflare changelog](https://developers.cloudflare.com/changelog/product/speed/)).

**Weaknesses on text deltas (our targets).**
1. Offset cost per resync (above). Typical source-code edits produce one resync per hunk, at about 3–4 bytes of offset+length overhead each.
2. Huffman literals are order-0, while inserted code is highly predictable from the base: same identifiers, same indentation, and often near-duplicates of nearby lines.
3. Static per-block table headers: a Huffman table description for a tiny literal set can cost about 10–60 B. zstd falls back to raw or RLE literals for tiny blocks.
4. Minimum match length 3, but the cost of a dictionary match with a fresh offset means short matches into the base (4–8 bytes) are rejected, so identifiers get coded as literals.
5. The frame/block overhead is fixed.

**Steal:** the three-stream sequence model; repcodes, *generalized*; LDM-style sparse anchoring; and the btultra2 two-pass approach (pass 1 to collect statistics, pass 2 to price with them).

### 2.2 Brotli with custom/shared dictionaries; Compression Dictionary Transport (RFC 9842)

**Brotli internals relevant here.**
- **Literal context modeling.** Each literal's context is derived from the previous 2 bytes via one of 4 context modes (LSB6, MSB6, UTF8, signed), giving 64 contexts per block type. These map through a context map to a small number of Huffman tables.
- **Block splitting / block types**: commands, literals and distances each have their own block-type switch stream.
- **Distance coding**: 16 "short codes" mean last, second-last, ... *and last±1..3*, e.g. "last distance + 2". This is a cheap hedge for small offset perturbations, and conceptually what we need but with a cursor-relative base.
- Large-window brotli supports up to 2^30.
- Static 122 KB dictionary with word transforms.

**Shared dictionaries.**
- "Shared Brotli" (draft) allows a custom LZ77 prefix dictionary, optionally plus serialized context maps/transforms.
- **RFC 9842** (Sept 2025, Meenan & Weiss) standardizes HTTP negotiation: `Use-As-Dictionary`, `Available-Dictionary` (SHA-256 of the dictionary), and the content-encodings `dcb` (dictionary-compressed brotli) and `dcz` (dictionary-compressed zstd) ([RFC 9842](https://www.rfc-editor.org/rfc/rfc9842.html)).
- Shipped in Chrome/Edge 130+, with Cloudflare passthrough beta in 2026.

**Numbers.** Google Search result page: 107 KB `br` vs 60 KB `dcb` on reload, about 44% smaller ([Chrome blog](https://developer.chrome.com/blog/search-compression-dictionaries)). Chrome cites "90% or better" for frequently updated code ([Chrome blog](https://developer.chrome.com/blog/shared-dictionary-compression)).

**Steal:**
- context-mixed literal tables (prev-byte classes, with a UTF-8-aware mode for text);
- **distance short codes "last ± k"**, generalized to "expected base cursor ± k";
- block splitting for heterogeneous patches (code vs data).

### 2.3 LZMA / xz with preset dictionary

- liblzma raw LZMA1/LZMA2 accept `preset_dict`. The xz CLI doesn't expose it, but the library does, and 7-Zip/LZMA SDK can.
- An LZMA encoder with the old file as preset dictionary is effectively "LZMA --patch-from". Its window is the dictionary size, up to 1.5 GB.

**Key LZMA mechanisms (very relevant).**
- **Adaptive binary range coder**, 11-bit probabilities, shift-5 adaptation: no table headers at all, so it is ideal for small patches.
- **Context-dependent literal coding**: `lc` high bits of the previous byte plus `lp` position bits select a 0x300-entry literal coder.
- **Matched literal ("literal after match")**. Right after a match, the next literal is coded bitwise *using the byte at distance rep0 (`matchByte`) as context*, until the first bit mismatch. When the new byte equals or nearly equals the byte "where the copy would have continued", it costs very few bits. For deltas this is exactly the "substitution inside an aligned region" case. It is a soft version of bsdiff's add stream.
- **State machine** (12 states) tracking the recent literal/match/rep history, used as context for every flag bit.
- **4 rep distances** plus `SHORTREP` (1-byte match at rep0, i.e. "this byte is the same as the base at the cursor").
- Lengths: low/mid/high binary trees conditioned on `pos_state`.
- Distances: 6-bit slot conditioned on length class, then reverse-bit-tree low bits with align bits.

**LZMA optimum parser.**
- Price tables are derived from the current adaptive probabilities.
- A forward DP over up to `nice_len` = 273 positions ("optimum" array), considering literal, all matches from the BT4 match finder, rep0–3 matches, and combos `match + literal + rep0` (look-ahead combos).
- States are tracked along each path so prices stay context-correct.
- Speed: roughly 1–3 MB/s at -9 encode [mem]; decode 50–150 MB/s for general data [mem].

**Numbers (patch use)**: no authoritative published patch benchmark. By design it should beat zstd -19 by roughly 3–10% on patch size, because of the adaptive coding, matched literals and finer distance modeling, at about 10× slower encode and 5–10× slower decode [mem / inference].

**Steal:** essentially the whole entropy-coding design for the *small* patch streams:
- the adaptive binary coder (no headers, adapts within a few hundred symbols);
- matched-literal coding against the base cursor;
- the SHORTREP / rep machinery;
- state-conditioned flag bits;
- price-based optimal parse.

### 2.4 Oodle (Kraken / Mermaid / Selkie / Leviathan) — design ideas [mem]

Oodle is proprietary; the details below are from Charles Bloom's blog ([cbloomrants](https://cbloomrants.blogspot.com/)).

- High decode speed comes from tANS/Huffman multi-stream entropy, branchless "packed" literal-run/match-length commands and large decode-side tables.
- **Sub-literals / delta literals**: a literal can be sent as `lit - byte_at(rep0)` (Kraken "lit sub" mode, selected per block). This is useful for binary structured data and for deltas where the base is aligned.
- Leviathan uses order-1-ish literal contexts and richer rep handling. Ratio is near LZMA, decode about 1 GB/s.
- Encoder: optimal parse with iterated statistics ("multi-pass"); parse-time cost model updated from the previous pass's statistics.
- Bloom has discussed patching with LZ dictionaries: the main loss is offset cost after shifts; the fix is "relative to aligned position" modeling. I could not retrieve the exact posts; flagged [mem].

**Steal:** per-block choice between raw and sub-literal coding; multi-pass optimal parse; and fast table-driven decode for large-literal patches.

---

## 3. Context modeling / CM approaches

### 3.1 PAQ family (paq8, lpaq, paq8px), cmix, zpaq

**Architecture.**
- Bitwise prediction from many models (order-n hashed contexts, word models, sparse/skip contexts, record/column models, indirect models, **match model**).
- Combined by a **logistic mixer**: a neural net in the stretch domain `st(p)=ln(p/(1-p))`, weights updated by `w += lr * err * st_i`, with weight sets selected by a small context.
- Refined by **APM/SSE** stages (adaptive probability maps interpolating over a quantized stretched input, conditioned on a small context).
- Coded with a 32-bit binary arithmetic coder.

**Match model.**
- Find the longest previous occurrence of the current context (hash of the last MINLEN bytes) and predict that the next bit equals the bit following that occurrence.
- Confidence is a function of match length (and recent success), fed as a stretched input plus as a mixer-selector context.
- When a match breaks, recovery searches again.
- paq8px has multiple match candidates and a "recover" mode.
- **For deltas, the base is just "prior data" in the history.** CM on `base ++ target` with the match model gets most of the gain automatically. That is how `paq8 -`, `cmix` and `zpaq` with a prepended file behave.

**Speeds** [mem]: lpaq1 about 1.5–2 MB/s; paq8px about 0.02–0.1 MB/s; cmix about 2–5 KB/s; zpaq method 3–5 about 1–10 MB/s. Symmetric: decode is as slow as encode.

**Why plain CM-on-concatenation is wrong for us.**
- Cost scales with |base|+|target|, because CM must "read" the base to prime its models. Priming over a 10 MB base at 2 MB/s takes 5 s on *both* sides.
- We need to code only the target and should treat the base as a *random-access oracle*, not something to stream through the models.
- The right design: an LZ/copy layer handles the 99% of bytes that are copied (no modeling cost per copied byte); CM-style modeling is applied only to *literals and the command stream*, with contexts drawn from:
  - the bytes preceding the literal in the target (order-1/2/3 hashed);
  - **the base byte(s) at the predicted cursor position** (matched-literal context, à la LZMA, but with a full mixer);
  - a match model whose candidates are looked up in a base+target index *at literal positions only*;
  - a word/token model (the current identifier prefix) for text.

  Cost is O(#literals × #models), which is fine (Section 0).

**SSE/APM, mixer, state machines (nonstationary bit-history states from paq/lpaq, "StateMap").** These are standard pieces, well documented in Mahoney's *Data Compression Explained* ([DCE](https://mattmahoney.net/dc/dce.html)). A 2–4 input mixer + 1 APM gives most of the gain at about 30–60 cycles per bit, so roughly 5–20 MB/s of literal throughput.

**zpaq.** Its configurable model language (ICM, ISSE chains, MIX, SSE, MATCH) is a neat design reference for a configurable literal model. Its journaling archiver uses content-defined dedup (rolling hash fragments of about 64 KB average) across versions, not deltas ([zpaq spec](https://mattmahoney.net/dc/zpaq206.pdf)).

### 3.2 Bellard: nncp, ts_zip [mem]

- **nncp**: LSTM/Transformer CM; top of Large Text Compression Benchmark but around 1–10 KB/s.
- **ts_zip**: a small LLM (RWKV) as predictor at about 1 MB/s on GPU.
- For deltas, an LM could predict inserted code extremely well. That is out of our speed envelope, but it is a useful **lower bound**: "how many bits *should* the inserted literals cost?" Consider an optional "max" level using a tiny n-gram/token model trained on the base.

Refs: [nncp](https://bellard.org/nncp/), [ts_zip](https://bellard.org/ts_zip/).

### 3.3 CM/PPM specifically for deltas / diff compression

- I found no strong published work on a *fast* PAQ-style delta coder that conditions on aligned base position. The search turned up only the generic copy-as-LZ framing (Suel survey) and zpaq's model flexibility.
- Practical precedents:
  - LZMA matched literals (3.1);
  - bsdiff's subtraction stream + bzip2 (the BWT acts as a context model over residuals);
  - **Relative Lempel-Ziv (RLZ)** for genome and web collections (Kuruppu, Puglisi, Zobel SPIRE 2010; optimized RLZ ACSC 2011);
  - RLZAP;
  - hierarchical RLZ ([2208.11371](https://ar5iv.labs.arxiv.org/html/2208.11371)).
- **RLZ results** (relevant):
  - non-greedy parsing improves compression;
  - **coding a factor's reference position *relative to the expected aligned position* gave about 50% gains over the original absolute encoding** ([CRPIT abstract](https://crpit.scem.westernsydney.edu.au/abstracts/CRPITV113Kuruppu.html));
  - RLZAP adds "relative pointers + run-length" for short indel/substitution runs ([1605.04421](https://ar5iv.labs.arxiv.org/html/1605.04421)).

  This is the closest empirical evidence for cursor-relative addressing. It is a big win on near-identical sequences, which is exactly code revision data.
- **Line-based diff + compression.** `diff -u | xz` is a common baseline. Unified diffs carry context lines and line-granularity replacement, which wastes bytes on intra-line edits. Compressing an *ed-script* (`diff -e`) with a strong compressor is surprisingly competitive for small text edits. However, line granularity makes a 1-char change cost a whole line of literals before compression. The compressor can recover much of it only if the old line is in its window (it isn't, in a standalone patch). Lesson: **line diff for alignment, byte/token-level coding for content.**
- **dbDedup** (Xu, Pavlo et al., SIGMOD 2017) [mem]: database record dedup via similarity sketches + delta (xDelta-like) with "hop encoding" to bound chain depth and a lossless *reverse* delta scheme for hot records. Lesson: chain management and base choice matter as much as the encoder.

---

## 4. Diff algorithms for alignment

| Algorithm | Mechanism | Complexity | Notes for us |
|---|---|---|---|
| **Myers O(ND)** (1986) | greedy furthest-reaching D-paths in the edit graph; linear-space divide & conquer variant | O((N+M)·D) | minimal edit script, but can align on frequent lines (`}`, blank), producing semantically wrong anchors |
| **Patience** (Bram Cohen) | take lines unique in both files, LIS over them as anchors, recurse between anchors, fall back to Myers | O(N log N) | robust anchors on code; fails when there are few unique lines |
| **Histogram** (JGit, git ≥1.7.7) | extends patience: pick the *lowest-occurrence* common line as split point (not only unique), recurse; fall back to Myers if occurrences are >64 | ~O(N) typical | Nugroho et al. (EMSE 2020): histogram judged better in 40.3% of files vs Myers 10.9%; **recommended for code** ([arXiv 1902.02467](https://arxiv.org/abs/1902.02467v3)) |
| **diff-match-patch** (Fraser) | Myers bisect at char level + prefix/suffix trimming + **semantic cleanup** (shift edits to word/line boundaries, merge small equalities) | O(ND) with timeout | char-level diffs for prose |
| **Token-level diffs** (wdiff, `git diff --word-diff`, difftastic tree diff, GumTree AST diff) | tokenize, then LCS over tokens; AST matching for moves | varies | token-LCS gives substitution pairs (old_tok, new_tok) for a rename model |
| **Tichy block-move** (1984) | maximal block moves via suffix structures; handles moved blocks (LCS can't) | O(N+M) with suffix tree | delta = copy-from-anywhere, i.e. LZ framing |

**Rust implementations.**
- `imara-diff` (Myers + histogram, heavily optimized; claims multiple-× speedups vs `similar`, with interned tokens).
- `similar` (Myers/patience/LCS, ergonomic).

**How to use for compression.**
1. Histogram diff on *lines* (interned hashes) gives an anchor map and a monotone alignment `old_line → new_line`. Cost is microseconds per KB.
2. From the alignment, derive the **expected base cursor** for every target byte position. In unchanged runs it is exact; in changed hunks, interpolate from the hunk boundaries.
3. Run the byte-level LZ/optimal parser using *the expected cursor* as an addressing origin and as a context for literals.
4. Moved blocks are still found via the global base index (suffix array/hash), at a higher "far copy" cost.

---

## 5. Optimal parsing for LZ

- **LZMA optimum parser**: described in 2.3. Price-driven, adaptive-probability-aware, with limited look-ahead and greedy fallback for long matches (`nice_len`). Reference implementation: LzmaEnc.c `GetOptimum`.
- **zstd opt (`btopt`, `btultra`, `btultra2`)** (zstd_opt.c):
  - Binary-tree match finder returns all candidate (len, off) pairs (longest per offset class).
  - A forward DP over a block-sized window ("opt" array up to ZSTD_OPT_NUM = 4096 in newer versions), pricing literal runs (Huffman/stat estimates), LL/ML/OF codes, and repcodes with correct rep-history tracking along the chosen path.
  - `btultra2` runs a **first pass to gather statistics, then re-parses** with those prices.
  - Prices are fractional-bit (`BITCOST_ACCURACY=8`).
- **Bit-optimal LZ77** (Ferragina, Nitto, Venturini, SODA 2009 / SICOMP 2013):
  - For a fixed, variable-length integer encoder of lengths and distances, compute the parse minimizing total bits.
  - Key observations: the graph of all parses can be pruned to "maximal edges" per cost class of the distance/length encoder. For each position and each distance-cost class, only the longest match matters, giving O(n·#classes) edges.
  - This yields optimal parsing in O(n log n)-ish time and O(n) space ([arXiv 0802.0835](https://arxiv.org/abs/0802.0835)).
  - The "Bicriteria data compression" follow-up (Farruggia, Ferragina, Frangioni, Venturini, [1307.3872](https://ar5iv.arxiv.org/html/1307.3872)) optimizes size subject to a *decompression time* budget. That is interesting for a "ratio vs decode speed" knob.
- **Ajtai et al. correcting 1.5-pass** (1.11): cheap approximation of optimal parsing.

**Takeaways for the delta case.**
- The distance-cost classes collapse dramatically with cursor-relative addressing. Most candidate copies are at "cursor + small k" (cheap class) or "anywhere" (expensive class). A bit-optimal parse over *two or three cost classes* (cursor-relative small, rep, far) is cheap and close to exact.
- The match set should include **the best match per cost class** (the FNV insight): the longest match at small cursor-relative displacement plus the longest match anywhere (suffix array), not just the longest.
- Iterate 2 passes (btultra2/Oodle): parse, gather statistics, re-parse with adaptive-model prices.
- For text, edits are local and sparse. Run the DP only inside "dirty" regions (hunks + margins) and emit long exact copies for clean runs directly. This is the Edelta insight applied to optimal parsing: most of the file needs no parsing work.

---

## 6. Entropy coders (speed and fit)

Approximate single-thread figures on modern x86. They come from the cited sources where available; otherwise from memory and benchmark folklore [mem].

| Coder | Adaptivity | Decode speed | Header cost | Fit for patches |
|---|---|---|---|---|
| **Huffman, 4-stream (huff0 / zstd)** | static per block | ~1–2 GB/s ([zune-entropy bench](https://github.com/etemesi254/zune-entropy): FSE-huff0 ~1.05 GB/s on Zen2 laptop) | table description ~10–60 B | great for large literal blocks; bad for tiny ones |
| **tANS / FSE** | static per block | ~0.4–0.7 GB/s scalar (FSE demo: 370 MB/s decode on book1 per [sserangecoding](https://github.com/richgel999/sserangecoding)); zune tANS ~1 GB/s | normalized counts header | zstd sequences; fractional bits matter for skewed sources |
| **rANS interleaved (ryg_rans)** | static or periodically rebuilt; adaptive possible | 2-way interleave ~1.6× over single; 8-way SIMD/AVX2 ~1–1.5 GB/s [mem]; ([Giesen 1402.3392](https://arxiv.org/pdf/1402.3392)) | freq table | best static coder for multi-symbol alphabets at speed |
| **Adaptive multi-symbol rANS/AC** (e.g. nibble-based adaptive models, "adaptive rANS with SIMD CDF update") | adaptive | ~100–400 MB/s [mem] | none | small/medium streams |
| **Adaptive binary range coding (LZMA rc)** | adaptive (shift-based) | ~30–80 M bits/s ≈ 50–150 MB/s for LZMA decode overall [mem] | none | small patch streams; exact |
| **SSE range coder (Geldreich)** | adaptive (vectorized) | 550–700 MiB/s ([sserangecoding](https://github.com/richgel999/sserangecoding)) | none | interesting middle ground: adaptive yet fast |
| **CM (2–4 input mixer + APM)** | fully adaptive | ~5–20 MB/s of coded bytes [mem] | none | only for literals of small patches (affordable, see §0) |

**Recommendations.**
- Small patches (< ~64 KB of streams): adaptive binary/nibble coding for everything. There are no tables to pay for, and adaptation within a few hundred symbols beats any static code plus its header.
- Large patches (new files, big rewrites): switch per stream to static Huffman (literals) / tANS-rANS (commands) for GB/s decode, or keep adaptive coding if the level asks for ratio.
- Decode bottleneck analysis: output = copies + literals. Copies run at memcpy speed. Literal decode at ≥100 MB/s is never the bottleneck unless literals are more than about 10% of the output.

---

## 7. Recent work (2020–2026)

- **Gdelta (2020/2024)**, **Odess (2023)**: see 1.9. Storage-oriented, speed-first.
- **xpatch (2025)**: see 1.10. Micro-edit focus, multi-base tags.
- **RFC 9842 Compression Dictionary Transport (2025)**: see 2.2. Industry adoption of LZ-dictionary deltas (`dcb`, `dcz`).
- **ML checkpoints/models**:
  - ZipLLM/BitX (NSDI '26): XOR of fine-tuned vs base weights, then zstd/pcodec; 54% storage reduction across HF model families ([arXiv 2505.06252](https://arxiv.org/html/2505.06252v3)).
  - FM-Delta (NeurIPS 2024): integer-mapped bit-level delta of fine-tuned vs base ([paper](https://proceedings.neurips.cc/paper_files/paper/2024/file/7b75a7339dfb256ee4b4bec028a6890b-Paper-Conference.pdf)).
  - Intel BF16 checkpoint XOR + exponent/mantissa split ([2508.19263](https://arxiv.org/html/2508.19263v1)).
  - Lesson for binaries: **typed transforms** (XOR/subtract on aligned fixed-width fields, byte-plane splitting) massively beat generic LZ on numeric data. For ndelta this is a possible binary filter, and the bsdiff add-stream is its 1-byte case.
- **Donag (ACM TOS 2022)**: patches for compressed archives (decompress-diff-recompress), 10–89% smaller than bsdiff/xdelta3.
- **IoT firmware delta (arXiv 2505.13764, 2025)**: HDiffPatch among the best for constrained devices; bsdiff output needs an external compressor.
- **Hierarchical RLZ (2022)** and **RLZ with relative pointers**: reference-relative factorization for collections.
- **Nugroho et al. (EMSE 2020)**: histogram diff is better for code alignment.
- **"Toward Interactive Optimization of Source Code Differences" (arXiv 2409.13590, 2024)**: diff quality for code (alignment choices), relevant to anchor selection.
- I found no 2024–2026 head-to-head benchmark of xdelta3 vs bsdiff vs zstd --patch-from vs HDiffPatch on *source-code text*. **We need to build our own corpus**: git histories of several languages, markdown docs, configs; per-commit file pairs + release tarball pairs; plus binary controls.

---

## 8. Synthesis: where the bits go in a text delta, and what each tool spends

A typical source-code commit touches a 30 KB file with 3 hunks, each about 2 lines changed and about 60 B inserted. Rough per-hunk cost model:

| Component | zstd -19 --patch-from | bsdiff+bz2 | xdelta3 -9 | Target for ndelta |
|---|---|---|---|---|
| resync copy after hunk (offset) | ~20–24 bits (full offset) | seek varint ~2–3 B pre-bz2 | VCDIFF addr ~2–3 B | **~2–6 bits** (cursor-relative, small displacement = hunk size difference, often predictable from the line diff) |
| copy length | ~6–10 bits | 1 varint | in opcode | ~6–10 bits, or less with *line-aligned lengths* |
| inserted literals (60 B code) | Huffman order-0 ≈ 4.5–5.5 bits/B | bz2 ≈ 3–4 bits/B (poor on small) | DJW/raw ≈ 5–8 bits/B | **~1.5–3 bits/B** with a base-conditioned CM (matched literal, order-2, word model, match model into base) |
| frame/header | 9–13 B | 32 B header + 3 bz2 streams (~40 B each!) | ~10–20 B | **1–3 B** |

So on small text deltas, 30–60% smaller than zstd -19 is plausible: headers + resync + literal model each contribute.
On large rewrites or new files, literal modeling dominates. Beating zstd there needs order-2+ CM / LZMA-class coding. Expect 5–15% gains there at slower speed, configurable by level.

---

## 9. Ranked ideas: most promising for a text-first delta compressor that beats `zstd --patch-from`

Ranked by (expected ratio gain on text deltas) × (feasibility at near-zstd speed).

1. **Cursor-relative source addressing ("aligned position" coding).**
   - Maintain an *expected base cursor* (the end of the last copy, plus the alignment drift from the line diff).
   - Code copy sources as a small signed displacement from it, with entropy-coded classes: `0`, `±small`, rep-k, far-absolute.
   - Justification: this removes the dominant per-hunk overhead in zstd (a ~20+ bit fresh offset after every indel). RLZ reports about 50% gains from exactly this ([CRPIT 2011](https://crpit.scem.westernsydney.edu.au/abstracts/CRPITV113Kuruppu.html)). zdelta's reference pointers, VCDIFF HERE/near, bsdiff seek and Zucchini src-skips all point the same way.
   - Cheap to decode.

2. **Adaptive (headerless) entropy coding of all streams, with cross-stream contexts.**
   - Use a binary/nibble adaptive range coder or adaptive rANS, LZMA-style, with flags conditioned on a small state machine (last op types).
   - Justification: for small patches, zstd/xdelta3/bsdiff lose tens of bytes to table headers and stream framing. Adaptive coding needs no tables and learns within the patch.
   - Decode cost is irrelevant at patch sizes (§0).

3. **Base-conditioned literal model ("matched literal" generalized into a small CM).**
   - For each inserted/changed byte, mix:
     - (a) order-1/2 target context;
     - (b) the byte at the expected base cursor, plus its neighbors (LZMA matchByte, extended to continue *after* the first mismatch);
     - (c) a match-model prediction from the longest match of the current target suffix anywhere in base+target (looked up only at literal positions);
     - (d) a word/identifier-prefix context.
   - Use a 3–5 input logistic mixer + one APM.
   - Justification: inserted code is mostly re-used identifiers and indentation. zstd's order-0 Huffman pays about 5 bits/B where CM gets about 2. Decode at 5–20 MB/s of literals is invisible.

4. **Exhaustive match discovery over the base with a suffix array (libsais-class) + target hash chains, collecting the best match per cost class.**
   - Classes: cursor-near, rep, far. This is the Ferragina–Nitto–Venturini "maximal edge per cost class" insight.
   - Justification: hash-based finders (xdelta/git/fossil/gdelta) miss short far matches and pick the longest match instead of the cheapest. The SA also gives moved-block detection.
   - Build cost: SA-IS at roughly 50–150 MB/s; use the sparse Gear index (LDM/Gdelta-style) at fast levels.

5. **Price-based optimal parsing restricted to dirty regions, with 2-pass statistics.**
   - btultra2/LZMA-style DP using the real adaptive-model prices, run only within ±N bytes of mismatches; clean regions become single long copies.
   - Justification: optimal parsing is where zstd -19 gets its ratio. Restricting it to edits keeps encode near memcpy speed for text (most bytes unchanged).

6. **Line-level histogram diff as the alignment backbone (imara-diff-style, interned lines).**
   - Justification: gives robust anchors for idea #1's expected cursor, resolves repeated lines (`}`) sensibly (Nugroho et al.), and runs at microseconds per KB.
   - Byte-level coding then handles intra-line edits, so we keep line-diff robustness without paying line-granularity literals.

7. **Minimal framing: 1–3 byte header, optional checksum, varint sizes, no per-block headers for small patches.**
   - Justification: xpatch shows median git deltas of 2–70 B. At that scale zstd's 9–13 B frame overhead is 15–50% of the patch.
   - Free win; matters for the per-file deltas in VCS-like use.

8. **Copy-with-residual ("approximate copy") as a first-class op, bsdiff/Zucchini raw-delta style.**
   - Within an aligned copy, allow sparse same-length substitutions: positions coded as gaps, replacement bytes coded with the matched-literal CM, so the base byte is context.
   - Justification: the dominant binary win of bsdiff. In text it covers digit changes, version bumps, single-char typo fixes and same-length renames, without breaking the copy and paying resync.
   - Optimal parse decides when to use it.

9. **Token substitution / rename model (Zucchini labels for text).**
   - Learn `(old_token → new_token)` mappings as the patch is decoded. When a copy-with-residual or literal run replaces token X at the cursor with Y, and X→Y has been seen before, code it as "apply known substitution" (a few bits).
   - Justification: refactors and renames produce dozens of identical edits. zstd and bsdiff pay each one in full; a 10–100× saving on rename-heavy commits.
   - Implementation: tokenization by character class (ident/number/space/punct); a substitution table keyed on the old token; an MTF/adaptive index.

10. **Repcodes generalized to "rep displacement" and "rep edit".**
    - Besides recent offsets, keep the recent *drifts* (cursor displacement after each edit) and recent `(delete_len, insert_len)` patterns. Brotli's "last±k" short codes are a precedent.
    - Justification: edits in code are repetitive, e.g. adding the same parameter to N call sites. Combined with #9, it captures systematic edits.

11. **Multi-base / reference selection** (git window, xpatch tags, Odess super-features).
    - Allow the encoder to reference several bases (previous N versions, or other files in a dir delta) with an entropy-coded base id per copy, or per-file base choice.
    - Justification: reverts and file splits/merges/renames. xpatch's tags cut the tokio median from 68 B to 2 B.
    - For dir/tarball mode, Gear super-feature resemblance plus path heuristics picks bases quickly.

12. **Fast anchoring path for speed levels: Gear hash anchors + Edelta word-enlarging.**
    - Sparse Gear-sampled index of the base (Gdelta: sampled indexing, skip unmatched words); on a hit, memcmp forward and backward.
    - Justification: gives gdelta-class encode speed (≥400 MB/s) as level 1 while still feeding the same entropy back-end (#1–#3), which is where gdelta loses ratio.

13. **Two-pass / iterated statistics in the encoder (btultra2, Oodle multi-pass) + parameter search.**
    - Parse once, compute model statistics, re-parse. At high levels, also try a few model configurations (e.g. literal model order, mixer learning rate) and signal the choice in 1–2 header bits.
    - Justification: adaptive models start cold. Tuned initial probabilities (or "model priming" from the base's statistics, which the decoder can compute too) and parse-cost accuracy give several % more.

14. **Decoder-side model priming from the base (cheap version).**
    - Both sides compute order-0/1 literal statistics and the token vocabulary (identifier frequency table) from the base in one fast pass (about 1 GB/s histogramming), and initialize the literal models and #9's token dictionary with them.
    - Justification: replaces "CM over the whole base" (too slow) with an O(|base|) histogram pass. It fixes cold start on small patches, where adaptive coders otherwise waste bits learning the alphabet.
    - Restrict to small contexts so priming stays at ≥1 GB/s.

15. **Domain transforms for binaries (general-purpose path).**
    - Decompress-diff-recompress for deflate/zip/gzip (puffin/Donag/sfpatcher).
    - x86 BCJ/E8E9 branch normalization (Courgette-lite).
    - Fixed-width field XOR/subtract transforms with byte-plane splitting for numeric/tensor data (BitX/ZipNN).
    - Justification: not text-first, but needed to beat bsdiff/zstd on binaries. bsdiff's advantage on recompiled code is exactly a weak form of these. Implement as optional pre-filters selected by detection.

**Not recommended / low priority.**
- Full CM over base+target (paq/cmix-style priming): too slow, scales with |base|.
- rsync-style block signatures: block-granularity ratio cap.
- Line-granular patch formats (unified/ed-scripts) as the final encoding: intra-line edits cost whole lines.
- LLM predictors: an informative lower bound, but orders of magnitude too slow.

**Suggested baseline matrix for our benchmark harness.**
- `zstd -19 --long=31 --patch-from` and `zstd --ultra -22 --long=31 --patch-from`.
- `xdelta3 -9 -S lzma -B <size>` and `xdelta3 -9 -S djw`.
- `bsdiff` (bz2) and `qbsdiff`/`bidiff` (zstd).
- `hdiffz -m -SD -c-zstd-21` and `-c-lzma2-9`.
- `xpatch`, `gdelta`, `gdelta+zstd`.
- `git` pack delta (`git pack-objects --window=250 --depth=50`, measured per-object).
- An LZMA-preset-dict baseline (via liblzma raw `preset_dict`) to separate "better entropy coding" from "better addressing".
- Corpora:
  - per-commit file pairs from tokio, linux (subset), react, rust-lang/rust docs, mdn/content;
  - config files (k8s yaml, package-lock.json);
  - release tarball pairs (as in the zstd wiki: zstd, WordPress, LLVM, linux);
  - binary controls (recompiled ELF, sqlite db, PNG/zip).
- Report total and median patch bytes, encode and decode MB/s (of target), and peak RSS.

---

## Sources (consolidated)

- zstd as a patching engine: https://github.com/facebook/zstd/wiki/Zstandard-as-a-patching-engine
- zstd LDM source: https://codebrowser.dev/linux/linux/lib/zstd/compress/zstd_ldm.c.html
- RFC 3284 (VCDIFF): https://www.rfc-editor.org/rfc/rfc3284
- RFC 9842 (Compression Dictionary Transport): https://www.rfc-editor.org/rfc/rfc9842.html
- Chrome shared dictionary blog posts: https://developer.chrome.com/blog/shared-dictionary-compression, https://developer.chrome.com/blog/search-compression-dictionaries
- Cloudflare shared dictionary changelog: https://developers.cloudflare.com/changelog/product/speed/
- bsdiff paper (Wayback): https://webcf.waybackmachine.org/web/20220506035757/https://www.daemonology.net/papers/bsdiff.pdf
- bidiff: https://github.com/divvun/bidiff
- HDiffPatch: https://github.com/sisong/HDiffPatch
- Zucchini README: https://chromium.googlesource.com/chromium/src/+/HEAD/components/zucchini/README.md
- Fossil delta encoder: https://www2.fossil-scm.org/home/doc/tip/www/delta_encoder_algorithm.wiki, https://fossil-scm.org/home/doc/tip/src/delta.c
- zdelta TR: https://cse.engineering.nyu.edu/tr/tr-cis-2002-02.pdf
- Suel delta compression chapter: https://research.engineering.nyu.edu/~suel/papers/delta-chap.pdf
- Edelta (HotStorage'15): https://ranger.uta.edu/~jiang/publication/Conferences/2015/2015-hotstorage15-Edelta-%20A%20Word-Enlarging%20Based%20Fast%20Delta%20Compression%20Approach.pdf
- Gdelta: https://ieeexplore.ieee.org/document/9229609, https://www.storagenewsletter.com/?p=286453, https://docs.rs/crate/gdelta/latest
- Finesse (FAST'19): https://ranger.uta.edu/~jiang/publication/Conferences/2019/2019-FAST-Finesse.pdf
- Odess (TOS 2023): https://api.crossref.org/works/10.1145%2F3584663
- Chunk-context resemblance detection: https://arxiv.org/pdf/2106.01273
- xpatch: https://github.com/ImGajeed76/xpatch, https://dev.to/imgajeed76/i-got-obsessed-with-2-byte-deltas-and-built-a-delta-compressor-that-actually-hits-them-4332
- Delta compression tests 2019: https://zork.net/~st/jottings/delta-compression-tests-2019.html
- Brevo delta compression: https://engineering.brevo.com/delta-compression/
- RangerDiff comparison: https://github.com/terotests/RangerDiff/pull/3
- Arch pacman-dev xdelta3 vs bsdiff: https://lists.archlinux.org/pipermail/pacman-dev/2014-March/018941.html
- MS-PATCH (LZX DELTA): https://msopenspecs.microsoft.com/files/MS-PATCH/%5bMS-PATCH%5d-210817.docx
- Donag: https://dl.acm.org/doi/10.1145/3507919
- IoT firmware delta study: https://arxiv.org/pdf/2505.13764
- Bit-optimal LZ77: https://arxiv.org/abs/0802.0835 ; Bicriteria compression: https://ar5iv.arxiv.org/html/1307.3872
- Interleaved entropy coders (Giesen): https://arxiv.org/pdf/1402.3392
- Recoil (parallel rANS): https://arxiv.org/pdf/2306.12141
- SSE range coder: https://github.com/richgel999/sserangecoding
- zune-entropy benchmarks: https://github.com/etemesi254/zune-entropy
- RLZ: https://www.github.com/skuruppu/RLZ, https://crpit.scem.westernsydney.edu.au/abstracts/CRPITV113Kuruppu.html, https://arxiv.org/pdf/1106.3791, https://ar5iv.labs.arxiv.org/html/1605.04421, https://ar5iv.labs.arxiv.org/html/2208.11371
- Diff algorithms study (Nugroho et al.): https://arxiv.org/abs/1902.02467v3
- Source diff optimization study: https://arxiv.org/pdf/2409.13590
- Data Compression Explained (Mahoney): https://mattmahoney.net/dc/dce.html ; zpaq spec: https://mattmahoney.net/dc/zpaq206.pdf
- Bellard nncp / ts_zip: https://bellard.org/nncp/, https://bellard.org/ts_zip/
- ZipLLM/BitX: https://arxiv.org/html/2505.06252v3 ; FM-Delta: https://proceedings.neurips.cc/paper_files/paper/2024/file/7b75a7339dfb256ee4b4bec028a6890b-Paper-Conference.pdf ; BF16 checkpoint XOR: https://arxiv.org/html/2508.19263v1
- cbloom rants (Oodle design notes): https://cbloomrants.blogspot.com/
