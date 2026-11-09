# Results

Every published benchmark of ndelta, newest first. The README shows the latest milestone; this file keeps
the earlier ones as they were written at the time (numbers are of the commit named in each, not of today's
ndelta). `research/LOG.md` has every experiment behind them, including the ones that failed;
`research/tools/` has the scripts.

Rules for every milestone: held-out sets (files never used while tuning, each looked at once), every other
tool on every pair, same machine, every decoded file compared with the new one. c = ndelta's total size ÷ the
smallest other tool's; s = the fastest other tool's time ÷ ndelta's (above 1: ndelta faster); scenario
cells = ndelta's time ÷ the fastest other tool's for the whole update (1:1 = encode + transfer + decode,
1:many = transfer + decode, chain = decode). The cells are a check, not the goal.

## Milestone 15 (2026-11-05)

**Milestone 15** (2026-11-05, ndelta `74e26aca`; milestone 13's held-out sets, ndelta at every level, the
other tools' rows from the fair re-run below, same files and machine; c = ndelta's total size ÷ the
smallest other tool's, s = the fastest other tool's encode or decode time ÷ ndelta's, all cores):

| group (pairs) | level 1: c / s encode / s decode | level 3 | level 5 |
|---|---|---|---|
| data (368) | 1.19 / 0.97 / 1.15 | 0.90 / 0.20 / 1.07 | 0.81 / 0.03 / 0.65 |
| documents (320) | 1.21 / 0.92 / 1.11 | 1.00 / 0.23 / 1.01 | 0.93 / 0.13 / 0.62 |
| source (1,068) | 1.22 / 1.11 / 1.15 | 0.99 / 0.30 / 1.05 | 0.92 / 0.13 / 0.71 |
| fonts (148) | 1.33 / 1.16 / 1.13 | 0.82 / 0.12 / 0.41 | 0.77 / 0.02 / 0.35 |
| images (364) | 1.05 / 0.94 / 1.11 | 0.52 / 0.03 / 0.22 | 0.48 / 0.01 / 0.21 |
| Linux x64 executables (66) | 1.08 / 0.81 / 1.29 | 0.85 / 0.06 / 0.35 | 0.80 / 0.01 / 0.23 |
| Windows x64 executables (63) | 1.23 / 0.78 / 0.92 | 0.96 / 0.06 / 0.31 | 0.92 / 0.01 / 0.22 |
| Arch packages (144) | 1.00 / 0.95 / 1.29 | 1.00 / 0.04 / 1.06 | 1.00 / 0.01 / 1.13 |

94 of the 96 scenario cells are won (the two lost: a full update over 1 Mbit/s of documents, 1.025, and
of source files, 1.003, both against brotli -q11). Against the fair re-run's ndelta on the same pairs, every
level encodes and decodes faster (text: encode 0.71-0.88x, decode 0.87-0.93x per pair) with the same median
size per pair; level 5 and 6 text are 3-4% smaller in total (the word layer). Level 1 now encodes source files
faster than `zstd -3 --patch-from`, and levels 1-3 decode text faster than every other tool. With a history
(16 earlier versions), level 5 stores the 120 version chains in 0.64-0.80x and level 3 in 0.74-0.89x the bytes
of the best other tool given the same versions joined. Every decoded file matched.

## Fair re-run with the fast presets (2026-11-04)

**Fair re-run of milestone 13's sets with the fast settings of the other tools** (2026-11-04,
ndelta `bc0f293c`; zstd `--patch-from` -3 and -9, brotli -D -q5 and -q9 and xdelta3 -1 added to
the tools below, every ndelta level, and ndelta on one core next to all cores; the other tools'
rows from milestone 13, same files and machine). c = ndelta's total size ÷ the smallest other
tool's; s = the fastest other tool's encode or decode time ÷ ndelta's (above 1: ndelta faster);
all cores:

| group (pairs) | level 1: c / s encode / s decode | level 3 | level 5 |
|---|---|---|---|
| data (368) | 1.19 / 0.82 / 1.04 | 0.90 / 0.20 / 0.93 | 0.84 / 0.03 / 0.68 |
| documents (320) | 1.21 / 0.71 / 1.02 | 1.01 / 0.23 / 0.87 | 0.97 / 0.11 / 0.63 |
| source (1,068) | 1.22 / 0.86 / 1.07 | 0.99 / 0.29 / 0.95 | 0.95 / 0.11 / 0.74 |
| fonts (148) | 1.33 / 1.00 / 1.07 | 0.82 / 0.12 / 0.37 | 0.77 / 0.02 / 0.32 |
| images (364) | 1.05 / 0.76 / 1.03 | 0.52 / 0.03 / 0.21 | 0.48 / 0.01 / 0.20 |
| Linux x64 executables (66) | 1.08 / 0.77 / 1.26 | 0.85 / 0.06 / 0.33 | 0.80 / 0.01 / 0.22 |
| Windows x64 executables (63) | 1.23 / 0.69 / 0.87 | 0.96 / 0.06 / 0.28 | 0.92 / 0.01 / 0.21 |
| Arch packages (144) | 1.00 / 0.86 / 1.21 | 1.00 / 0.04 / 1.00 | 1.00 / 0.01 / 1.06 |

With the fast presets in the comparison, ndelta wins 90 of the 96 scenario cells (milestone 13's
108 of 108 were against the slow presets only). The fast end is on par, not ahead: against
`zstd -3 --patch-from` on source files, level 0 is 1.26x its size at 0.83x its encode time and
level 1 0.90x at 1.16x (level 1 sits on about zstd -9's size/encode front); ndelta decodes
faster. Arch packages: only level 6, which rebuilds the zstd -19/-20 frames, is clearly smaller
(146.8 MB against 231.1 MB for decompress, zstd --patch-from, recompress; 4,513 s against 1,492 s
to encode).

## Histories (2026-11-04)

**Histories: a version after several earlier ones** (2026-11-04). 120 files' own git histories
(20-50 versions each, one file per repository, from the held-out text set's projects), stored as
the first version plus one delta per version, every version checked. ndelta gets the last 16
versions as a history; the other tools get them joined into one base (the best other tool in
every kind is `brotli -q11 -D` that way). Storage ÷ the best other tool, total / median per file:

| kind (chains, versions) | ndelta -5, history | ndelta -3, history | ndelta -3, previous version only | zstd -19, joined |
|---|---|---|---|---|
| data (39, 1,826) | 0.80 / 0.89 | 0.89 / 0.94 | 1.08 / 0.97 | 1.04 / 1.11 |
| documents (40, 1,764) | 0.81 / 0.80 | 0.87 / 0.84 | 1.03 / 0.88 | 1.08 / 1.13 |
| source (40, 1,894) | 0.66 / 0.75 | 0.74 / 0.79 | 0.84 / 0.84 | 1.13 / 1.11 |

Level 3 encodes 3-5x faster than brotli -q11 here and reads the newest version from the first
version and all deltas in one call. On the held-out text set's cases (last version after all
earlier ones, every tool), level 3 is 0.83 / 0.89 / 0.86 of the best other tool on data /
documents / source, against 0.90 / 1.01 / 0.99 with one base.

## Milestone 13 (2026-11-01)

**Milestone 13: four fresh held-out sets and the release tarballs** (2026-11-01, ndelta `f4668636`,
every other tool on every pair, each set looked at once, same tools and command lines as below; c = ndelta's total
size ÷ the smallest other tool's, the scenario columns = ndelta's time ÷ the fastest other
tool's for the whole update; pairs above 1 MiB timed once). The tarball group is not held out:
the GNU gzip recipes were measured on these same 57 pairs. ndelta ran on the machine's 8 cores,
the other tools with their default settings, mostly one thread; fast settings of zstd and brotli
were not in the run. Each cell takes ndelta's best level, so the cells together are not one
level's result:

| set | pairs | c at -5 / -6 (smallest other) | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| source files (267 files) | 1,068 | 0.95 / 0.90 (brotli -q11 -D) | 0.50–0.54 | 0.89–0.96 |
| documents (80) | 320 | 0.97 / 0.91 (brotli -q11 -D) | 0.51–0.55 | 0.91–0.991 |
| data (92) | 368 | 0.84 / – (zstd -19 --patch-from; brotli -q11 -D missed 4 pairs over its size limit and is left out: against it on the other 364, 0.88 in total, 0.95 per file) | 0.45–0.51 | 0.84–0.88 |
| fonts (37) | 148 | 0.77 / 0.75 (Zucchini + xz -9e) | 0.45–0.56 | 0.75–0.95 |
| images (91) | 364 | 0.48 / 0.46 (brotli -q11 -D) | 0.34–0.50 | 0.46–0.982 |
| Linux x64 executables (22 programs) | 66 | 0.80 / – (Zucchini + xz -9e) | 0.45–0.52 | 0.70–0.87 |
| Windows x64 executables (21) | 63 | 0.92 / – (Zucchini + xz -9e) | 0.44–0.52 | 0.67–0.92 |
| Arch packages (48) | 144 | 1.00 / – (Zucchini + xz -9e) | 0.55–0.96 | 0.78–0.999 |
| release tarballs, `.tar.gz` (57) | 57 | 0.19 / – (brotli -q11 -D) | 0.57–0.95 | 0.19–0.997 |

ndelta wins all 108 scenario cells with its best level in each; one level for every cell wins
fewer (level 0: 59, level 1: 73, level 3: 34, level 5: 30). The cells are a check, not the goal,
and some are ties:
packages (1:1 at 1 Mbit/s 0.9997, storage 0.999, 1:many at 1–100 Mbit/s 0.996–0.999), where
levels 0–5 code about as small as the best other tools (median 1.00 per package), tarballs
1:many at 100 Mbit/s (0.997) and documents 1:many at 10 Mbit/s (0.991). This run follows the
overfit audit (research/TASKS.md), which removed or re-judged changes made for single cells.
Per file at level 5 against the smallest other tool (median): source 0.93, documents 0.97, data
0.89, fonts 0.80, images 0.85, Linux executables 0.78, Windows 0.92, packages 1.00, tarballs
0.06 (the gzip streams are expanded and rebuilt exactly; 56 of 57 smaller). Level 2 is at or
above the smallest tool per file on text, fonts, images and Windows executables (median
1.00–1.09). Level 6 and brotli -D left out where they did not finish every pair (files over
30 MiB). Every decoded file matched.

## Milestone 12 (2026-10-31)

**Milestone 12: four fresh held-out sets** (2026-10-31, ndelta `be45a1f5`, every other tool on
every pair, each set looked at once, same tools and command lines as below; c = ndelta's total
size ÷ the smallest other tool's, the scenario columns = ndelta's time ÷ the fastest other
tool's for the whole update; pairs above 1 MiB timed once):

| set | pairs | c at -5 / -6 (smallest other) | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| source files (202 files) | 808 | 0.96 / 0.90 (brotli -q11 -D) | 0.51–0.54 | 0.89–0.96 |
| documents (81) | 324 | 0.98 / 0.92 (brotli -q11 -D) | 0.51–0.56 | 0.90–0.983 |
| data (80) | 320 | 0.90 / 0.87 (brotli -q11 -D) | 0.46–0.55 | 0.80–0.93 |
| fonts (42) | 168 | 0.83 / 0.82 (brotli -q11 -D) | 0.40–0.55 | 0.82–0.95 |
| images (73) | 292 | 0.50 / 0.48 (zstd -19 --patch-from) | 0.37–0.49 | 0.48–0.965 |
| Linux x64 executables (27 programs) | 81 | 0.77 / 0.76 (Zucchini + xz -9e) | 0.57–0.68 | 0.67–0.89 |
| Windows x64 executables (27) | 81 | 0.90 / – (Zucchini + xz -9e) | 0.56–0.68 | 0.67–0.93 |
| Arch packages (57) | 171 | 1.00 / 0.41 (brotli -q11 -D) | 0.49–0.92 | 0.41–0.999 |

ndelta wins all 96 scenario cells, but the cells are a check, not the goal, and several are
ties: packages 1:many at 10 and 100 Mbit/s (0.999, 0.998) and 1:1 at 1 Mbit/s (0.999), where
levels 0–5 code about as small as brotli -D (median 1.00 per package; only level 6, which
rebuilds the zstd frames, is clearly smaller). Per file at the best level, documents are at
parity with brotli -D (median 0.99), source and data 0.94, fonts 0.83, images 0.76, Linux
executables 0.75 and Windows executables 0.90 of the smallest other tool. Levels 0–2 are larger
than the smallest tool on most text and Windows executables (level 2 median 1.03–1.13). Some
changes behind this result were made to win single cells; they are being re-judged on their
general merits (research/TASKS.md, overfit audit). Level 6 was skipped on executables over 30
MiB. Every decoded file matched.

## Milestone 11 (2026-10-31)

**Milestone 11: four fresh held-out sets** (2026-10-31, ndelta `2c712518`, every other tool on
every pair, each set looked at once, same tools and command lines as below; c = ndelta's total
size ÷ the smallest other tool's, the scenario columns = ndelta's time ÷ the fastest other
tool's for the whole update; pairs above 1 MiB timed once):

| set | pairs | c at -5 / -6 (smallest other) | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| source files (284 files) | 1,136 | 0.95 / 0.90 (brotli -q11 -D) | 0.53–0.56 | 0.90–0.96 |
| documents (74) | 296 | 0.99 / 0.93 (brotli -q11 -D) | 0.51–0.56 | 0.90–**1.007** |
| data (45) | 180 | 0.95 / 0.94 (brotli -q11 -D) | 0.54–0.58 | 0.87–0.96 |
| fonts (46) | 184 | 0.88 / 0.86 (brotli -q11 -D) | 0.39–0.56 | 0.86–**1.024** |
| images (64) | 256 | 0.46 / 0.44 (zstd -19 --patch-from) | 0.37–0.65 | 0.44–0.9995 |
| Linux x64 executables (24 programs) | 72 | 0.80 / – (Zucchini + xz -9e) | 0.54–0.63 | 0.70–0.90 |
| Windows x64 executables (24) | 72 | 0.90 / – (Zucchini + xz -9e) | 0.55–0.69 | 0.69–0.93 |
| Arch packages (69) | 207 | 1.00 / 0.37 (brotli -q11 -D) | 0.38–0.84 | 0.37–0.999 |

ndelta wins 94 of the 96 scenario cells. It loses documents 1:many at 10 Mbit/s to brotli -D
again (1.007, the fast layout's coding) and fonts 1:many at 10 Mbit/s (1.024): level 4's font
deltas are 9% smaller than brotli's, but the font layer's fixed decode cost makes them decode
in about twice brotli's time. Both image cells milestone 10 lost are won on new images. Level 6
was skipped on executables over 30 MiB, so their cells compare levels 0–5. Every decoded file
matched.

## Milestone 10 (2026-10-30)

**Milestone 10: four fresh held-out sets** (2026-10-30, ndelta `3418e16c`, every other tool on
every pair, each set looked at once, same tools and command lines as below; c = ndelta's total
size ÷ the smallest other tool's, the scenario columns = ndelta's time ÷ the fastest other
tool's for the whole update; pairs above 1 MiB timed once):

| set | pairs | c at -5 / -6 (smallest other) | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| source files (324 files) | 1,296 | 0.96 / 0.91 (brotli -q11 -D) | 0.55–0.57 | 0.91–0.97 |
| documents (35) | 140 | 0.98 / 0.90 (brotli -q11 -D) | 0.46–0.53 | 0.90–**1.018** |
| data (40) | 160 | 0.91 / 0.88 (brotli -q11 -D) | 0.48–0.59 | 0.85–0.96 |
| fonts (37) | 148 | 0.82 / 0.80 (Zucchini + xz -9e) | 0.41–0.58 | 0.80–0.99 |
| images (29) | 116 | 0.66 / 0.64 (brotli -q11 -D) | 0.41–0.79 | 0.64–**1.065** |
| Linux x64 executables (22 programs) | 66 | 0.88 / 0.86 (Zucchini + xz -9e) | 0.57–0.66 | 0.71–0.92 |
| Windows x64 executables (22) | 66 | 0.93 / 0.92 (Zucchini + xz -9e) | 0.61–0.70 | 0.69–0.94 |
| Arch packages (53) | 159 | 1.00 / 0.41 (brotli -q11 -D) | 0.37–0.83 | 0.41–0.998 |

ndelta wins 93 of the 96 scenario cells. It loses documents 1:many at 10 Mbit/s to brotli -D
(1.018: level 5's deltas are a little smaller, its decodes slower; at milestone 9 the 1 Mbit/s
cell lost for the same reason) and two image cells, 1:1 at 10 Mbit/s (1.028) and 1:many at
100 Mbit/s (1.065). Both image cells come from one animated PNG (3.9 MB, eight frames of fast
deflate) whose repeats levels 0–2 do not find: every other tool makes it 2.43 MB, ndelta's
fast levels 3.85 MB (level 4 2.44 MB); without its two pairs both are won. Every decoded file
matched.

## Milestone 9 (2026-10-30)

**Milestone 9: four fresh held-out sets** (2026-10-30, ndelta `f0838745`, every other tool on
every pair, each set looked at once, same tools and command lines as below; c = ndelta's total
size ÷ the smallest other tool's, the scenario columns = ndelta's time ÷ the fastest other
tool's for the whole update; pairs above 1 MiB timed once):

| set | pairs | c at -5 / -6 (smallest other) | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| source files (326 files) | 1,303 | 0.94 / 0.88 (brotli -q11 -D) | 0.54–0.57 | 0.88–0.95 |
| documents (35) | 140 | 1.00 / 0.92 (brotli -q11 -D) | 0.53–0.57 | 0.91–**1.002** |
| data (43) | 172 | 0.89 / 0.85 (brotli -q11 -D) | 0.46–0.52 | 0.83–0.91 |
| fonts (38) | 140 | 0.89 / 0.87 (brotli -q11 -D) | 0.46–0.63 | 0.82–**1.02** |
| images (28) | 101 | 0.61 / 0.58 (brotli -q11 -D) | 0.34–0.65 | 0.58–0.99 |
| Linux x64 executables (27 programs) | 81 | 0.85 / 0.84 (Zucchini + xz -9e) | 0.64–0.75 | 0.67–0.92 |
| Windows x64 executables (27) | 81 | 0.93 / 0.92 (Zucchini + xz -9e) | 0.64–0.77 | 0.66–0.98 |
| Arch packages (50) | 150 | 1.00 / 0.40 (brotli -q11 -D) | 0.42–0.88 | 0.40–0.998 |

ndelta wins 93 of the 96 scenario cells. It loses three 1:many cells to brotli -D: documents
at 1 Mbit/s (1.002: ndelta's deltas are 0.2% smaller, its decodes 22 ms slower over 140 pairs),
fonts at 10 Mbit/s (1.007) and 100 Mbit/s (1.017). Both font cells come from one 6 MB CFF font
(SF Pro Display Black), whose deltas brotli makes 4–20% smaller than ndelta (levels 5 to 2); without it both are won.
Every decoded file matched. One source pair with an empty base is left out (bsdiff and Zucchini
refuse it).

## Milestone 8 (2026-10-29)

**Milestone 8: four fresh held-out sets** (2026-10-29, ndelta `dc999c10`, every other tool on
every pair, each set looked at once; c = ndelta's total size ÷ the smallest other tool's, the
scenario columns = ndelta's time ÷ the fastest other tool's for the whole update; pairs above
1 MiB timed once):

| set | pairs | c at -5 / -6 (smallest other) | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| source files (257 files) | 1,028 | 0.96 / 0.90 (brotli -q11 -D) | 0.55–0.58 | 0.90–0.96 |
| documents (38) | 152 | 0.96 / 0.90 (brotli -q11 -D) | 0.52–0.55 | 0.90–0.99 |
| data (57) | 228 | 0.93 / – (brotli -q11 -D) | 0.54–0.65 | 0.93–0.99 |
| fonts (23) | 91 | 0.72 / 0.70 (brotli -q11 -D) | 0.40–0.59 | 0.70–**1.01** |
| images (29) | 105 | 0.34 / 0.33 (zstd -19 --patch-from) | 0.37–0.66 | 0.33–**1.00** |
| Linux x64 executables (19 programs) | 57 | 0.83 / 0.83 (Zucchini + xz -9e) | 0.58–0.62 | 0.69–0.90 |
| Windows x64 executables (19) | 57 | 0.93 / 0.92 (Zucchini + xz -9e) | 0.59–0.65 | 0.69–0.95 |
| Arch packages (49) | 147 | 1.00 / 0.38 (brotli -q11 -D) | 0.39–0.85 | 0.38–**1.00** |

ndelta wins 93 of the 96 scenario cells. It loses three 1:many cells at 100 Mbit/s against
hdiffz, which decodes small deltas faster: fonts 1.014, images 1.0005, packages 1.0003. Data's
level 6 is left out (its 44 MB JSON is over the run's level 6 bound). Packages are delta-coded
as the `.zst` files they are up to level 5; level 6 rebuilds the zstd frames exactly.
A recheck of ndelta alone after two decode-speed commits (`cf42099e`: inputs mapped from 64 KiB,
small decodes' output pages populated at once; same sets and machine, the other tools' rows
from the milestone) won all 96: fonts 0.988, images 0.991, packages 0.998.

## Milestone 4 (2026-10-21)

**Milestone 4: three fresh held-out sets** (2026-10-21, ndelta `004e737f`, all other tools on
every pair, each set looked at once; c = ndelta's total size ÷ the smallest other tool's, the
scenario columns = ndelta's time ÷ the fastest other tool's for the whole update):

Text (`fair.py` table FAIR6: 157 files from projects in none of the earlier sets, 628 pairs):

| set | pairs | c at -5 / -6 (smallest other) | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| source files (89 files) | 356 | 0.92 / 0.86 (brotli -q11 -D) | 0.63–0.64 | 0.86–0.93 |
| documents (37) | 148 | 0.90 / 0.85 | 0.54–0.59 | 0.85–0.98 |
| data (31) | 124 | 0.98 / 0.96 | 0.52–0.55 | 0.87–0.98 |

Fonts and images (table EVERYDAY3: 69 files, 258 pairs):

| set | pairs | c at -5 / -6 | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| fonts (31 files) | 119 | 0.97 / 0.96 (brotli -q11 -D) | 0.45–0.64 | 0.78–**1.04** |
| images (38) | 139 | 0.47 / 0.45 (brotli -q11 -D) | 0.29–0.65 | 0.45–**1.00** |

Executables (33 programs, 99 pairs of consecutive releases):

| platform | pairs | c at -5 / -6 | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| Linux x64 (11 programs) | 33 | 0.71 / 0.70 (hdiffz) | 0.37–0.45 | 0.70–0.83 |
| Linux arm64 (11) | 33 | 0.69 / 0.68 (hdiffz) | 0.39–0.48 | 0.68–0.85 |
| Windows x64 (11) | 33 | 0.86 / 0.84 (Zucchini + xz -9e) | 0.37–0.43 | 0.74–0.85 |

ndelta wins 94 of the 96 scenario cells; it loses fonts 1:many at 10 Mbit/s (1.04 against
brotli: level 5 decodes fonts more slowly) and ties images 1:many at 100 Mbit/s (1.00 against
hdiffz: rebuilding PNG streams). Data is closer than on the fifth set (0.98 against 0.87) because
of its files: lockfiles' fresh hashes cost every tool the same; the previous build writes the
same deltas on this set.

## Earlier held-out sets (before milestone 4)

**Fifth held-out set** (`research/tools/bigcorpus/fair.py`, table FAIR5: 190 files from 129
repositories in none of the earlier sets, 760 pairs; TypeScript, Python, Rust, Go, C, Java, Ruby,
C#, Zig, Swift and shell; Markdown, MDX, AsciiDoc, R Markdown, Bikeshed and reStructuredText
documents and gettext catalogs; JSON, YAML, CSV, XML and lockfiles as data; same method; ndelta
`19859d85`, all ten other tools on every pair):

| set | pairs | ndelta -5 / -6 size vs smallest other | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many and chain decode |
|---|---|---|---|---|
| source files (72 files) | 288 | 0.94 / 0.88 (brotli -q11 -D) | 0.60–0.62 | 0.90–0.95 |
| documents (63) | 252 | 0.96 / 0.90 | 0.58–0.61 | 0.90–0.97 |
| data (55) | 220 | 0.87 / 0.82 | 0.49–0.56 | 0.88–0.94 |

ndelta wins all 36 scenario cells; the closest is documents 1:many at 1 Mbit/s (0.97 against
brotli). Per file, level 5 is smaller than every other tool on 68 of 72 source files, 50 of 63
documents and 53 of 55 data files; level 6 on all source files and documents and 54 of 55 data
files (it decodes about 3× slower than level 5, so it only wins storage).

**Fourth held-out set** (`research/tools/bigcorpus/fair.py`, table FAIR4: 144 files from 80
projects in none of the earlier sets, 576 pairs; Go, JavaScript, C, C++, PHP, Ruby, Haskell,
Racket, Scala, C#, Python, Java, Swift, Elixir, Zig, Rust and shell; Markdown, reStructuredText,
HTML, Bikeshed and LaTeX documents; YAML, CSV, JSON, GeoJSON, SQL, lockfiles, `go.sum` and
blocklists as data; same method; ndelta `166325d`):

| set | pairs | ndelta -5 size vs smallest other | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many and chain decode |
|---|---|---|---|---|
| source files (58 files) | 232 | 0.95 (brotli -q11 -D) | 0.55–0.58 | 0.96–**1.04** |
| documents (42) | 168 | 0.97 | 0.71–0.73 | 0.94–0.99 |
| data (44) | 176 | 0.79 (hdiffz) | 0.46–0.53 | 0.80–0.86 |

ndelta wins 35 of the 36 scenario cells; it loses source 1:many at 100 Mbit/s (1.04), where
hdiffz decodes small deltas faster than level 2 and level 0's deltas are larger. Per file, level
5 is smaller than every other tool on 57 of 58 source files, 32 of 42 documents and all 44 data
files.

**Third held-out set, command line against command line** (`research/tools/bigcorpus/fair.py`:
102 files from about 100 projects never used while tuning, 408 pairs; documents in Markdown,
reStructuredText, AsciiDoc, LaTeX, HTML and translations; data as datasets, lockfiles, API
descriptions, registries and test output; source in many languages; every tool run as a
program, median of 5 runs, all decodes verified; ndelta `7df128b`, static `dist` CLI):

| set | pairs | ndelta -5 size vs smallest other | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many and chain decode |
|---|---|---|---|---|
| source files (39 files) | 156 | 0.95 (brotli -q11 -D) | 0.53–0.56 | 0.91–0.98 |
| documents (27) | 108 | 0.90 | 0.54–0.56 | 0.90–0.97 |
| data (36) | 144 | 0.95 | 0.44–0.53 | 0.83–0.96 |

Scenario columns are ndelta's best level divided by the best other tool (below 1: ndelta is
faster end to end); 1:1 = encode + transfer + decode, 1:many = transfer + decode, chain = decode.
ndelta wins every scenario cell of this set. Per file, level 5 is smaller than every other
tool on 34 of 39 source files, 21 of 27 documents and 33 of 36 data files (worst: a
Kubernetes Markdown page, 1.06).

**Everyday files, held-out half** (`research/tools/bigcorpus`: Wikipedia revisions and
translations in 14 scripts, arXiv paper versions, office files saved by LibreOffice and pandoc
from real text and data histories, fonts, images; same method):

| type | pairs | ndelta -5 size vs smallest other | scenario cells not won (of 12) |
|---|---|---|---|
| docx / odt / pptx | 76 | 0.14 / 0.42 / 0.22 | none |
| ods | 24 | 0.15 | 1:many 100 Mbit/s (1.01) |
| PDFs saved from office files | 28 | 0.38 | 1:1 10 Mbit/s (1.02) |
| arXiv PDFs | 48 | 0.62 | 1:1 10M 1.01, 1:many 100M 1.00, 1G 1.02 |
| Unicode text: CJK, Greek, Indic, Thai, Latin | 92 | 0.86–0.93 | none |
| Unicode text: Arabic/Hebrew/Persian, Cyrillic | 44 | 0.88, 0.94 | 1:many 100M 1.01, 1.04; Cyrillic 1G 1.01 |
| fonts (2 files) | 8 | 1.00 | 1:many 100M 1.16, storage 1.00 |
| images | 14 | 0.99 | 1:1 1M 1.02, 1:many 10M 1.02, 100M 1.00 |

Where ndelta loses it is mostly decoding time on fast networks: rebuilding the compressed
streams of PDFs, and decoding fonts. This run also found an encoder panic on one xlsx file
(fixed in `8bce05d`); its xlsx rows are being measured again.

**Executables, held-out programs** (54 programs never used while tuning, 162 pairs of
consecutive releases from GitHub: ELF x64 and arm64, Mach-O x64 and arm64, PE x64, .NET; all
tools as programs, Zucchini + xz -9e the smallest other; ndelta `7df128b`):

| platform | pairs | ndelta -5 size vs smallest other | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many, storage and chain |
|---|---|---|---|---|
| ELF x64 (11 programs) | 33 | 0.95 | 0.33–0.63 | 0.79–0.99 |
| ELF arm64 (10) | 30 | 0.90 | 0.42–0.58 | 0.72–**1.01** |
| Mach-O x64 (11) | 33 | 0.82 | 0.38–0.50 | 0.76–0.90 |
| Mach-O arm64 (10) | 30 | 0.80 | 0.68–0.86 | 0.70–0.96 |
| PE x64 (11) | 33 | 0.96 | 0.40–0.49 | 0.71–0.96 |
| .NET (1) | 3 | 0.98 | 0.69–0.84 | 0.64–0.98 |

ndelta wins 71 of the 72 scenario cells; it loses ELF arm64 1:many at 1 Gbit/s (1.01, level 2
against zstd). All 2,385 decodes verified.

**Earlier held-out sets.** The first, command line against command line (`research/tools/bigcorpus`, the half
never used for tuning: 69 cases, 258 pairs; every tool run as a program on files, each run's
output deleted before the next, median of 5 runs (1 above 30 MB), all decodes verified;
ndelta `e3c8067`, static `dist` CLI; details in `research/LOG.md`):

| set | pairs | ndelta -5 size vs smallest other | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many and chain decode |
|---|---|---|---|---|
| source files, 36 files from many repositories and languages, real commits | 144 | 0.95 (brotli -q11 -D) | 0.52–0.54 | 0.90–0.96 |
| documents (Markdown docs of large projects) | 24 | 0.99 | 0.65–0.67 | 0.90–0.99 |
| data (JSON, YAML, CSV) | 36 | 1.00 | 0.52–0.60 | 0.90–1.13 |
| Linux binaries (Arch packages: Blender, Firefox libxul, Electron, Mesa, Go, Zig, …) | 54 | 0.81 (Zucchini + xz -9e) | 0.34–0.44 | 0.70–0.83 |

ndelta wins every 1:1, 1:many and chain cell for source, documents and binaries. Data loses
1:many at 100 Mbit/s (1.13 against `hdiffz`) and ties storage and 1:many at 1–10 Mbit/s
(1.00 against `brotli -q11 -D`). Two fixes after this run (`66fd74c`, `b25225d`: new text kept
in larger segments; mixed literals for large new text at level 5) take data's level 3 from
1.21 to 1.12 and level 5 to 0.98 of brotli's size on the same pairs.

**Second held-out set** (58 new cases, 217 pairs: qemu, ghostscript, poppler, ImageMagick,
Wireshark, Ruby, PHP, Tesseract, OpenCV, mpv, nginx, Valkey, ripgrep, Neovim, Terraform;
source from 10 more repositories in Rust, Python, Kotlin, Crystal, Nim, D, OCaml, C, JS/TS;
Docker and VS Code docs; country codes, World Cup and COVID data; same method, binaries at
`2caa5eb`, text at `adc5a2f`):

| set | pairs | ndelta -5 size vs smallest other | 1:1 update, 100 Mbit/s – 10 Gbit/s | 1:many and chain decode |
|---|---|---|---|---|
| source files | 120 | 0.97 (brotli -q11 -D) | 0.63–0.65 | 0.89–0.96 |
| documents | 24 | 1.00 | 0.63–0.65 | 0.90–0.99 |
| data (CSV, JSON) | 28 | 0.94 | 0.44–0.57 | 0.81–1.17 |
| Linux binaries | 45 | 0.80 (Zucchini + xz -9e) | 0.30–0.36 | 0.71–0.88 |

Data loses 1:many at 10 and 100 Mbit/s (1.04, 1.17) on a 6 MB CSV that ndelta now codes as
one stream (smaller than brotli's, but decoded on one thread).

## Against Zucchini

**Against Zucchini** (Chrome's patcher), 108 pairs of executables (fzf, gh, hugo, uv, ruff,
starship, just, zellij, k9s, deno, Electron, Chrome 154/155; Linux x64, Linux arm64, Windows
x64), sizes against Zucchini + xz -9e (ndelta `c535eb9`, all cores):

| platform | pairs | ndelta -3 | ndelta -5 |
|---|---|---|---|
| all | 108 | 0.95 | 0.85 |
| Linux x64 | 30 | 0.84 | 0.76 |
| Linux arm64 | 30 | 0.93 | 0.79 |
| Windows x64 | 27 | 1.02 | 0.93 |
| Electron | 9 | 0.80 | 0.66 |
| Chrome (Linux and Windows) | 12 | 1.06 | 1.01 |

macOS builds (Mach-O) of nine of these programs, 54 pairs (ndelta `9f59ac2`): x64 0.82 at
level 3 and 0.74 at level 5, arm64 0.87 and 0.74.

Linux Chrome deltas are smaller than Zucchini's (0.93–1.00 at level 3); Windows `chrome.dll`
ones are 10–17% larger. Zucchini disassembles the code and maps references between versions;
ndelta models x86-64 references in its near-copies, delta-codes ELF and PE relocation tables,
and is 3–6× faster to encode at level 3 (Zucchini needed 150–300 s per Chrome pair).

## Library calls through deltabench

An early held-out benchmark: 48 (old, new) pairs from 16 projects that were never used while developing
ndelta (dust, bottom, lazygit, helm; git, haproxy and openssl source tarballs; matplotlib,
Prometheus and Godot source files; Wikipedia France and Japan, the ESLint changelog; the GitHub
REST API description, a Cargo.lock and a CSV time series), run with
[deltabench](https://github.com/ImGajeed76/deltabench) on an idle AMD Ryzen AI Max+ 395 pinned to
8 cores, every delta verified. Size is the total delta as a share of the new data; "vs best" is
that size divided by the smallest any other tool achieved; speeds are MB/s of new data
(ndelta 0.1, commit `00c966b`).

| group | ndelta -1 | ndelta -3 (default) | ndelta -5 | best other tool | zstd --patch-from (library, level 3) |
|---|---|---|---|---|---|
| binaries, 278 MB | 1.14× best, 254 / 771 MB/s | **0.85×**, 19 / 802 MB/s | **0.83×** | Zucchini + zstd -19, 5.7 / 236 MB/s | 3.34×, 478 / 1,716 MB/s |
| data, 56 MB | 1.32×, 727 / 6,250 | **0.82×**, 112 / 5,496 | **0.77×** | brotli -q11 -D, 13 / 1,061 | 1.91×, 1,174 / 9,346 |
| documents, 5 MB | 1.10×, 525 / 2,302 | **0.94×**, 137 / 4,800 | **0.90×** | brotli -q11 -D, 29 / 509 | 1.34×, 1,081 / 11,049 |
| source files, 3 MB | 1.17×, 221 / 863 | **0.92×**, 40 / 1,757 | **0.89×** | brotli -q11 -D, 9.7 / 319 | 1.38×, 774 / 5,931 |
| source tarballs, 426 MB | 1.11×, 692 / 8,430 | **0.78×**, 184 / 8,794 | **0.79×** | Zucchini + zstd -19, 3.8 / 273 | 2.93×, 978 / 2,835 |

(encode / decode)

- On these 48 pairs level 3 made the smallest deltas of every tool in every group (6–22% below
  the best other tool); on the broad corpora above that holds for binaries but not for text,
  where level 3 is level with brotli -D and level 5 is 4–7% smaller.
- **Level 1** is smaller than zstd's library everywhere (1.2–2.9× smaller) at 0.3–0.7 of its encode
  speed. Closing that speed gap is the current work.
- Level 5 is never larger than level 3: it also tries the levels below it.
- Runs on other Linux x86-64 machines give byte-identical sizes.

## Archives and other machine code

**Compressed archives and other machine code** (held-out pairs, all tools, Linux x86-64,
8 cores, level 3; later than the table above):

| group | ndelta -3 | best other tool |
|---|---|---|
| `.tgz`, `.tar.gz`, `.jar` (6 pairs, 5.4 MB new) | 234 KB | brotli -q11 -D, 3.46 MB (every other tool 3.46–3.54 MB) |
| ARM64 Linux binaries (3 pairs) | 2.35 MB (level 5: 1.92 MB) | Zucchini + zstd -19, 2.95 MB |
| Windows x86-64 executables (3 pairs) | 2.21 MB | measured on the tuning set only: Zucchini 12.06 MB vs ndelta 10.74 MB over 10 pairs |
| Android `.dex` files (8 pairs) | 2.64 MB | measured on the tuning set only: Zucchini + zstd 15.18 MB vs ndelta 6.85 MB over 29 pairs |
| Android `.apk` (3 pairs) | 3.23 MB | tuning set: Zucchini 71.6 MB vs ndelta 9.64 MB over 13 pairs |
| Linux kernel 6.6.50 → 6.6.51 `.tar.xz` (140 MB) | level 5: 116 KB | every other tool about 140 MB |

Archives decode more slowly than plain deltas: the changed entries are compressed again,
byte for byte, at about the speed of `gzip -9`.

## Tools and command lines

Milestones 8 and later ran these tools with these command lines; the fast presets added at the fair
re-run (zstd `--patch-from` -3 and -9, brotli -D -q5 and -q9, xdelta3 -1) differ only in the level.
`{b}` is the base, `{n}` the new file, `{d}` the delta, `{o}` the output and `{w}` the base size
clamped to 64 MiB–2 GiB. Each runs as `/usr/bin/time -f %M sh -c CMD`, and every decoded file is
compared with the new one (`research/tools/bigcorpus/bench.py`).

| tool | version | encode | decode |
|---|---|---|---|
| ndelta -0 … -6 | static `dist` build | `ndelta encode -L {b} {n} -o {d}` | `ndelta decode {b} {d} -o {o}` |
| gdelta, gdelta + zstd | 0.2.1 | `gdelta encode -q -f [-c zstd] {b} {n} -o {d}` | `gdelta decode -q -f {b} {d} -o {o}` |
| xpatch | 0.4.2 | `xpatch encode -q -f -y -z {b} {n} -o {d}` | `xpatch decode -q -f -y {b} {d} -o {o}` |
| xdelta3 (also `-9 -S lzma`) | 3.0.11 | `xdelta3 -e -f -D -R -B {w} -s {b} {n} {d}` | `xdelta3 -d -f -D -R -B {w} -s {b} {d} {o}` |
| zstd --patch-from | 1.5.7 | `zstd -q -f -19 --long=31 --patch-from={b} {n} -o {d}` | `zstd -d -q -f --long=31 --memory=2048MB --patch-from={b} {d} -o {o}` |
| bsdiff | 4.3 (Debian 4.3-23) | `bsdiff {b} {n} {d}` | `bspatch {b} {o} {d}` |
| hdiffz | HDiffPatch 5.1.3 | `hdiffz -f -d -c-zstd {b} {n} {d}` | `hpatchz -f {b} {d} {o}` |
| brotli -D | 1.1.0 | `brotli -q 11 --large_window=30 -f -D {b} -o {d} {n}` | `brotli -d --large_window=30 -f -D {b} -o {o} {d}` |
| Zucchini + xz | Mozilla CI build, xz 5.8.1 | `zucchini -gen {b} {n} {d}.raw && xz -9e -c {d}.raw > {d}` | `xz -d -c {d} > {d}.raw && zucchini -apply {b} {d}.raw {o}` |
