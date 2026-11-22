# ndelta delta format, version 2 (draft, not frozen)

A delta turns a *base* into a *new* byte string. The decoder knows the base. All integers
called *varint* are unsigned LEB128 (7 bits per byte, least significant group first,
high bit = more follows), in their shortest form (a varint of more than one byte does not end
with a 0 byte), at most 10 bytes and below 2^64 (a 10th byte of 1); data that ends inside
one is truncated, a longer one, one past 64 bits or one not in its shortest form is corrupt.
(Varints of the literals' rANS blocks are read as 32 bits: at most 5 bytes, a 5th byte of at
most 15. The fast layout's 8-bit varint groups and a zlib recipe's piece size are shortest too.)

**Errors.** Where a delta is refused, which error names it is part of the format: a value kept
for later versions or retired (below) is an *unsupported version*; a value the format allows but
not where it stands (a layer the grammar of layers inside layers refuses, a varint past 64 bits
or not in its shortest form, a byte after a delta's end) is *corrupt*; a delta the decoder reads
past the end of is *truncated*; a declared length past the caller's limit or the address space
is *too large*. So a delta cut short is truncated where the decoder then reads past its end, and
corrupt where what is left breaks a rule first: a cut zstd frame (`0x90`, whose frame is the
rest of the delta) is corrupt, a cut range-coded stream (whose missing bytes read as zero,
below) either; without a check value a cut or damaged delta can even decode, to wrong data.
There are two allowances. On 32-bit targets a count or length past the address space is corrupt
(too large, for a declared output length) where a 64-bit decoder reads on and finds the delta
truncated or a value kept for later versions further on (unsupported version): no valid delta
holds such a count. A delta that declares more output than a decoder can hold and is
damaged as well may be too large to decoders that hold the whole output and corrupt or truncated
to stream decoders, which meet the damage first.

The other errors: *mismatch*, a checked delta whose data has another check value (below); *needs
earlier*, with a count, a delta made after more versions than the decoder was given (history layer,
below); *missing feature*, with the name of the cargo feature a decoder was built without where the
delta needs it, at the point its decoder meets it in the order below: `containers` at a container
layer's or filter 5's first byte, `fonts`, `base64`, `zstd` and `words` at those layers' first
bytes, `xz`, `zstd` and `corrections` at the container header's scan flags (bits 0, 6, and 4 or 5)
and `xz` at a manifest entry of kind 1, `jvm` at filter 5's and filter 10's maps, `cm` at the
separated layout's model flags (bit 4, context mixing). A decoder with every feature never names
one. **Limits:** the caller's output limit bounds the length each layer declares, checked when its
header is read (too large) and before what follows it; the data a transforming layer rebuilds on the
way is bounded by that layer, not by the caller's limit: the container layer's inner delta by the
scan's plain-text limit plus the new length, the font layer's by twice its length plus 64 KiB, the
word layer's by twice its length, the base64 layer's by its length.

## First byte

A delta's first byte says what it is, by its lowest set bit, and shares the byte with what
follows (a small delta pays no separate version byte). Values not listed are refused (a newer
version, or not an ndelta delta); `0x00` is kept for a longer tag in later versions.

**Values kept for later versions** (2026-11-21). Wherever this document lists the values a
field takes, every other value is either kept for a later version or retired (an earlier
encoder's, never reused), and decoders refuse both as an *unsupported version*, not as corrupt
data: first bytes, filter numbers, filter 5's map kinds, container scan flags and manifest
kinds, a zstd piece's libzstd release, corrections versions and ways of following, zlib tools
and recipe flags, font layer base values, base64 separators and inline model values. A value
the format allows but not where it stands (a manifest kind its scan flag does not allow, an
inline model bit pair the list below excludes) is corrupt.

| first byte | what |
|---|---|
| `xxxxxxx1` | core delta, a splice: the byte starts its bit-packed header (below) |
| `xxxxxx10` | core delta, coded: the byte starts its varint header (below) |
| `xxxxx100` | history reference: one version `2 + (byte >> 3)` back (2-33), then any delta, or nothing (below) |
| `0x08` | history layer: several earlier versions (below) |
| `0x10` | retired (container layer, version 1): refused as an unsupported version, never reused |
| `0x20` | filter layer, version 1 (below) |
| `0x30` | retired (container layer, version 2): refused as an unsupported version, never reused |
| `0x40` | container layer, version 3: scan named by flags (below) |
| `0x50` | level 0, raw operations (below) |
| `0x60` | level 0, raw operations in segments (below) |
| `0x70` | base64 layer, version 1 (below) |
| `0x80` | font layer, versions 1 and 2: TrueType outlines (below) |
| `0x90` | zstd frame after the base (below) |
| `0xA0` | word layer, version 1: text rewritten with the base's vocabulary (below) |
| `0xB0` | checked delta (optional): any other delta, then a check value of the data it rebuilds (below) |

Format version 1 started every delta with a separate version byte; version 2 packs the tag
into the header (single edits of 119 text files: 4.03 instead of 6.37 bytes for a one-character
replacement, 2.00 instead of 4.69 for a truncation). Where this document says a layer's inner
delta "starts with the version byte", read: is a core delta.

## Checked deltas (`0xB0`)

`0xB0`, then a delta (any other kind, from its first byte), then 4 bytes: the low 32 bits of
XXH64 (seed 0) of the data the delta rebuilds, little-endian (the content checksum of zstd
frames, RFC 8878). The decoder decodes the inner delta, which ends 4 bytes before the end,
and refuses the result if its check value differs (a different base, or a damaged delta) as a
*mismatch*;
a checked delta inside a checked delta or inside any layer is corrupt, and one shorter than 6
bytes (its delta takes a byte at least) truncated. A history
delta is checked as a whole (its references inside): each delta checks the version it
rebuilds, also where it rebuilds an earlier version of a history. Layers' inner deltas are
never checked deltas. A decoder that streams its output finds a mismatch only at the end,
after writing the data.

Checked deltas are optional: encoders write one where asked (`Options::check`, `--check`;
off by default), for any size of new data, and never otherwise. They are for deltas stored or
sent without a hash of their own: 5 bytes, and 0.05 ms per MB of output to decode. The value is
at the end so that an encoder reading the new data once, as it codes it, can write it.

## Layers inside layers

A layer's inner delta (the delta it wraps) is any delta this document lists, except: a checked
delta (above); a history layer or reference (those stand outside every other layer, below); and
a layer of a kind that already wraps it. On the way from a delta to its innermost core delta
each of these kinds stands at most once: filter 8, filter 14 (never around filter 8), the
container layer (filter 5 and the container delta it holds count as one), the base64 layer, the
font layer, and an archive entry of a segmented delta (whose delta is a delta of its own under
the same rule). The other filters (filter 10 included) and the word layer wrap a core delta
only (a segmented one's archive entries are walked there too), and level 0, the zstd frame and
core deltas wrap nothing. A delta that breaks this is corrupt. Decoders check it, with the same
reading of each layer's header, before they decode an inner delta, so that no nesting can take
more than a fixed depth. The check refuses the grammar only: where a layer's header does not
read (cut short, a value kept for later versions, a feature left out), it stops there, and that
layer's decoder refuses the header in its own order; `decoded_len` reads the outermost headers
and the grammar, not the headers below them. Such a header stops the walk of its own branch only
(the delta below it); the other archive entries of a segmented delta are still walked. An
archive entry's delta is checked as any inner delta, with the kinds open above it still open:
the core-only rule of an ordinary filter or the word layer is about the delta it wraps (a
segmented core delta may be one) and does not reach into that delta's archive entries. Where a
core-only layer wraps a delta whose first byte is not a core delta's (a value kept for later
versions or retired included), that is the grammar's: corrupt. A delta of an archive entry whose
first byte is kept for later versions or retired passes the walk and is refused when the entry
is decoded (unsupported version). Decoders walk each layer's inner delta before they decode it,
and decode a segmented delta's entries in order, so a fault an earlier entry meets is named
before a later entry's grammar fault; `decoded_len` and `describe` walk the whole delta first
and name the grammar fault.

Encoders write a layer's inner delta with that layer, and every layer around it, switched off,
so what they write nests at most this deep: checked delta, history, filter 8, filter 14, an
archive entry, the container layer, the base64 layer, the font layer, the word layer or a
filter, and the core delta; in practice three or four.

## Header

A core delta's first byte tells the two kinds apart.

- Lowest bit set: a **splice**, one region changed, with a bit-packed header. Bits are read
  least significant first, starting at that set bit; after the header comes padding to the byte,
  then the inserted bytes. The header:
  - 2 bits, the kind: `0` replacement at a prefix, `1` insertion or removal at a prefix, `2` at
    the end, `3` at the start;
  - for kinds 1-3, 1 bit: set if the region is removed (nothing inserted), clear if inserted
    (nothing removed);
  - for kinds 0 and 1, the prefix in `w` bits, `w` the bit length of the base's length (0 for an
    empty base);
  - where something is removed, the removed count less one in Exp-Golomb with `k = 2`: `n` zero
    bits, a one, `n` bits (`q` without its top bit, least significant first), `k` bits; the value
    is `((q - 1) << k) | low`, `q = 2^n | those n bits`;
  - where something is inserted (kind 0, or the remove bit clear), the inserted count in the same
    code (not less one: an empty insertion at the end is the unchanged data).

  At the end, the prefix is `base_len - removed`; at the start, 0. The new data is
  `base[..prefix] + inserted + base[prefix + removed..]`. Decoders read the fields in this
  order and check as they go: a bit past the delta's end is truncated; an Exp-Golomb code with
  more than 62 zero bits, or a value past 64 bits, is corrupt; the removed region must lie in the
  base (`prefix + removed <= base_len`, `removed <= base_len` at the end), checked before the
  inserted count is read (corrupt); then the new length against the output limit (too large),
  then the inserted bytes (missing ones: truncated; bytes after them: corrupt). The padding bits
  are not read: today a decoder takes any value there (whether they must be 0 is part of the
  pending decision on canonical forms, D15). The inserted bytes must end the delta
  exactly: a cut delta is refused rather than decoded short (the count costs 0.4-1.0 bytes on
  the single insertions of 119 text files, nothing on removals). (1,582 single-region edits of git histories: 4.20 header bytes each; varint fields
  took 5.15.)
- Lowest bits `10`: a **coded** delta: the bytes are a varint `h`. `(h >> 2) & 3` is the layout,
  `h >> 4` the size difference:
  - `0` inline, `1` separated, `2` segmented, `3` fast.

  The size difference is zigzag-coded `new_len - base_len` (`(d << 1) ^ (d >> 63)`), so the
  decoder knows the output length before reading anything else.

## Shared operation model

Every coded layout describes the new data as literals and copies. Decoding keeps a small
state:

- `reps[0..4]`: base cursors. `reps[0]` is *the* cursor: where the last aligned copy ended.
- `last_end`: where the last base copy ended, aligned or not (starts at the cursor).
- `run`: literals since the last copy; `kind`: kind of the last copy (0 none, 1 cursor,
  2 other repeat, 3 diagonal, 4 base, 5 target).
- the previous target distance (0 before the first), and the three distinct target
  distances used before it, most recent first (0: none). A target copy at another
  distance moves the previous one to the front of the three; one at an older distance is
  taken out of them first.
- `delta`: the last `Base(d)` copy's signed offset from the cursor it was coded against
  (0 before the first); `reps[0] + delta` is the *repeat delta* position.
- `removed`: a range of the base (start, length; length 0 before the first): what the last
  edit removed. A base-sourced copy (any but `Target`) from `o` with `last_end < o ≤
  last_end + 64` sets it to `(last_end, o − last_end)` before the copy's own effects.
- `pos`: bytes of output in this stream so far; `target_at`: `pos` where the last target copy
  started (none before the first). A target copy sets `target_at` to `pos` before `pos`
  advances; literals and every copy advance `pos` by their length. The *again* distance is
  `pos − target_at`, if there was a target copy and it differs from the previous target
  distance.

Copy sources:

| source | reads from |
|---|---|
| `Rep(0)` | `base[reps[0]..]` |
| `Rep(1..=3)` | `base[reps[k]..]` |
| `Rep(4)`, the diagonal | `base[last_end + run..]`, valid only when `run > 0` |
| `Base(d)` | `base[reps[0] ± d..]` (signed distance from the cursor) |
| `Target(d)` | the output `d` bytes back; overlapping copies repeat bytes |

After a copy of `len` bytes:

- `Rep(0)`: `reps[0] += len`.
- Diagonal starting at `s = last_end + run`: if `last_end == reps[0]` or the copy anchors,
  `reps[0] = s + len`; otherwise `reps[1] = s + len`. No other cursor moves.
- `Rep(k)` and `Base`: if the copy *anchors* (`len >= 32` or it starts within 64 bytes of
  `reps[0]`), its end becomes `reps[0]` and the others shift down; otherwise its end goes to
  `reps[1]` and `reps[0]` stays (short borrowed phrases do not lose the alignment).
- Every base copy sets `last_end` to its end. A target copy adds `run + len` to it: like
  literals, it counts as a same-length substitution on the diagonal.

Every copy must lie within the base or the output produced so far; a decoder must reject
anything else.

## Static dictionary

New text may refer to the words of a static dictionary: 3,902 words (`dict.bin`: per word, in
rank order, a length byte and its bytes, 4 to 24 of them; 32,760 bytes of words in all). They
are words of brotli's dictionary (RFC 7932, MIT; research/CREDITS.md): the 32 KiB of them that
saved brotli -q11 the most on files independent of any benchmark set, most often used first
(`research/tools/dict`). A *word* names one by its rank and one of 12 *forms*
`f = 6·b + 2·c + a`: `b` a space before it, `a` a space after it, and `c` its case: 0 as it
is, 1 its first byte in upper case (only words starting with a lower-case ASCII letter), 2
every ASCII letter in upper case (only words with a lower-case one). A form that does not
exist, a rank without a word, or a word that does not fit (in the output, or in the literal
run that holds it) is corrupt.

A word of `n` bytes moves the operation state as `n` literals do (`pos` and `run` advance;
cursors, `last_end`, target distances and `kind` stay), except that the inline layout's
operation context sees a target copy and a literal right after it has no matched byte (below).
Which layouts have words, and how they say so: the inline layout behind model flag bit 5, the
fast layout's two forms by a group mode and an entry count (below); deltas without words are as
they were before there was a dictionary.

**Built-in data.** The dictionary, the fast layout's tables, its dictionary words' frequencies,
the literal prior, the operation model's priors and the smaller tables below are part of the
format, byte for byte; deltas name no version of them. They are published as plain text in
`research/format-data` (its README gives each file's form), dated 2026-11-23:

| file | sha256 |
|---|---|
| `research/format-data/dictionary.tsv` | `da6a51d4d776733fcbb22cd278bbb4c8f4457b8f17af29509db679443a26a133` |
| `research/format-data/operation-priors.tsv` | `99dbe40fb7ea1a406310f116e5d5d31ee1c1f34a139d3d27b3ea8019f86e5a0b` |
| `research/format-data/literal-prior.tsv` | `0c996124f9322c10b3ca567bdf1cd8e610277749f1c1a02d2e4e7d86b4649d7f` |
| `research/format-data/literal-prior-common.tsv` | `fdde76bd5001419dbce062199c815572599ab513a14c42f53dcf5001e740d839` |
| `research/format-data/fast-literal-contexts.tsv` | `066166488fede4f5fe883c72775dd16d5205ff1f0cbd543790ffad086d0bf1e5` |
| `research/format-data/fast-frequencies.tsv` | `cb4eb012aea26134500e4b2ed61d8b5067e41f99f8c9a8cee6fb13e21b1cd584` |
| `research/format-data/fast-word-frequencies.tsv` | `54c20e7ed589b7b46416c674456cac102ff0c912c6b1c1a09340e9d2c4f0faff` |
| `research/format-data/fast-word-ranks.tsv` | `5638680502b010d40ca330a727a96ad388d5435659c7715b0e9dcd7a590462e4` |
| `research/format-data/small-tables.tsv` | `673c09c2de0461c400e6e10977dd645ba6057fa6c5b40320ab5bcec9469d1ce6` |

The decoder holds its own copies (packed; `dict.bin`, `lit_prior.pack`, `lit_prior_common.bin`,
`fast_tables.rs`, `fast_words.rs`, `priors.rs` and constants in the modules below), and a test
holds the files above, and this table, to them byte for byte. The smaller tables are in
`small-tables.tsv`, named by the source's module and constant: the byte classes of the inline
and separated models (`codec.BINARY_CLASS`, `codec.EARLIER_CLASS`, `codec.X86`,
`codec.X86_FARTHER`), of soft sources (`soft.CLASS`, `soft.CLASS7`), of the mixed literal model
(`model.MIX_CLASS`) and of the fast layout's second form (`fast2.CLASS`, `fast2.CONTEXTS`,
`fast2.ALPHABETS`); the fast layout's groups (`fast.ALPHABETS`, `fast.ESCAPE_BITS`,
`fast.CONTEXTS`, `fast.FIELD_ALPHABETS`, `fast.FIELD_CONTEXTS`, `fast.FIELD_OFFSETS`); the record
fields of approximate copies (`approx.FIELD_LEAD`); context mixing's squash points and APM start
(`cm.SQUASH_POINTS`, `cm.APM_START`); the word layer's code order (`words.CODE_ORDER`). Data
trained again later takes a new table set behind a new first byte or the inline model values
kept for later versions, never a change to these.

## Inline layout (adaptive)

An adaptive binary range coder (LZMA-style carry propagation, 12-bit probabilities). The delta,
or its segment's body, ends with the stream, and the stream ends exactly as the encoder ends
it (`rc::Encoder::finish`): after the last operation, with the coder's interval `[low, low +
range)`, the final value is `round_up(low, 2^s)` for the first `s` of 32, 24, 16, 8, 0 for
which that is below `low + range` (the interval's point with the most trailing zero bytes);
it is flushed by five byte shifts with carry propagation, the stream's first byte (always 0,
the empty initial cache) is left out, and then zero bytes at its end are dropped, up to 8 of
them (none past its start). A decoder reads bytes past the end as 0. So a stream is valid
exactly when, its operations decoded: the decoder has read `t` bytes past the stream's end with
`t <= 8`; the stream's last byte is not 0 unless `t = 8` (or the stream is empty); and the last
four bytes it read (those past the end as 0), as a big-endian number `v`, equal the final value
above modulo 2^32 for `low = (v - code) mod 2^32` and the decoder's `code` and `range` at that
point. Otherwise the delta is corrupt. For the operations decoded, this makes the stream exactly
the encoder's bytes (the last four bytes read, past the end as 0, pin the final value; with
`code < range`, which the test implies, it lies in the interval); another stream that decodes
other operations to the same data is a different coding, not a different end. (The separated
layout's operation stream and the fast layout's decision stream end alike.)
Each probability carries a 4-bit update count and adapts at rate `1/(count + 1.5)`, settling
at 1/16. All operation probabilities start from trained priors (`priors.rs`).

Per position: a copy flag in a context of the last two operation classes and the class of
the byte before (letter or `_`, digit, space/tab/newline, other). (Inline modes of the separated layout may
use other models; see there.) Literals use an order-1
bit tree whose first visit to each node is seeded from a sample of the base (byte
frequencies over four spread 1 KiB chunks as 128 observations, what followed the byte
before in the first 1 KiB of them) and a trained order-1 prior (`lit_prior.pack`: per byte,
how often each byte followed it, 256 counts out of 4,096, packed as `lit_prior.rs` reads it) as
256 observations, or 64 when fewer than 92% of the first 256 byte pairs of that sample are
common in the prior (`lit_prior_common.bin`; base64, binaries).
The byte the last copy would have continued with steers the first bits (matched literal):
`base[last_end]` after a base copy, the output byte at the target distance after a target
copy; a matched node is seeded like the plain node at the same position,
except at the eighth bit after seven matching ones, where the matching value starts at
probability 1/64.
Copies: cursor / repeat / base / target flags, repeat index, sign and distance (log-slot
plus 4 modeled mantissa bits plus raw bits), length the same way. A base copy first codes
whether it starts at the repeat delta position (only when `delta != 0`); if so, no sign or
distance follows. A target copy that does not repeat the previous distance codes, where the again distance
exists, whether it is the again distance (flag per operation context, starting at 3950/4096
of not, update count 2; if so, nothing more about the distance follows), then, if an
older target distance exists, whether it is one of them, and then a 2-bit index into them
instead of a distance. Otherwise, where near codes are on (below) and the previous target
distance is not 0, a flag says whether the distance is near a recent one: then a 2-bit index
(0 the previous target distance, 1–3 the older ones; the distance it names must not be 0), a
flag whether the distance is below it, and the difference minus one in a 4-bit tree (1 to 16)
follow instead of the distance; a distance below it must stay at least 1, else the delta is
corrupt. Encoders use near codes only for recent distances of at least 1024; decoders take any.
The near flag starts at probability 3900/4096 of not near (update count 2); the others at ½.
Near codes are on in the inline layout and the separated layout's mode `0`, and in the
inline modes unless model flag bit 3 is set; off in the other separated modes.
A target copy at the previous target distance may be 1 or 2 bytes
long; its length minus one has its own number coder (other target copies: length minus 3).
With dictionary words (model flag bit 5), the target flag, if set, is followed by a word
flag (per operation context, starting at ½); if set, the copy is a word: its rank in a number
coder of its own (a modeled bit length, 4 modeled mantissa bits, raw bits; starting at ½) and
its form in a 4-bit tree (starting at ½; values 12–15 are corrupt), and nothing more.

**Predicted lengths.** In the inline layout and the separated layout's ops stream, except
where the copy flags are in binary contexts, base copies are approximate or target distances
are exact only (bit 3 of the inline models; the separated layout's modes other than raw), a base-sourced
copy from `o` codes, after its source and before its length, whether its length is a
predicted one. The removed text `r` is what `removed` would become for this copy (`(last_end,
o − last_end)` if `last_end < o ≤ last_end + 64`, else `removed` as it is; none if its length
is 0). With `m` the copy's least length (1 for repeats, 4 for other base copies), the
prediction for context `c` exists if `r.start ≥ c` and `f = o + max(m − c, 0)` is below the
base length; it searches the base for the bytes `base[r.start − c .. r.end]` within
`f .. min(f + 65536, base length)`; found at `f + j`, the predicted length is `f + j + c − o`:
the copy ends where the removed text (with `c` bytes before it) occurs next. The first
prediction (`c = 0`) exists only if `r` is at least 2 bytes long, the second (`c = 4`) as
said. Whether a prediction exists does not depend on the search: a decoder searches only for
a prediction whose flag is set, and a set flag whose bytes do not occur in the window is
corrupt.
First, where the stream still has at least 16 bytes to come (`rest`, the stream's length less
the output so far; inline layout only, not the separated layout's ops stream), a flag says
whether the copy runs to the end (its length is `rest`; per copy class, starting at probability
4064/4096 of not, update count 2); if set, nothing more is coded for the length. Then each
existing prediction in turn codes a flag (per prediction and copy class: cursor, other
repeat, other base copy; starting at probability 3800/4096 of not the predicted length,
update count 2); a set flag gives the length, and nothing more is coded for it.

## Separated layout

A varint `(literal count << 3) | mode`, the literals as rANS blocks (`rans.rs`: per 128 KiB
block a mode byte, stored / single byte / order-0 rANS with a 12-bit table), then a
range-coded stream like the inline one, where each copy is preceded by the length of the
literal run before it. Modes:

- `0`: the literals are the bytes.
- `1`: the k-th literal of a run is stored as `byte - base[last_end + run + k]` (wrapping; 0
  past the end of the base): bsdiff's add bytes, for recompiled code whose addresses moved.
- `2` and `3`: raw literals, and base copies are *approximate* (`approx.rs`). After each
  base copy's operation: before the first base copy's, a bit "predicting" (its own
  context); then an "exact" bit (context: the previous copy's bit). If not exact, per
  copied byte at base position `q` and output position `p`:
  - a changed flag. Context: a byte `a` (mode 2: `base[q-1]`; mode 3: the high nibble of
    `base[q-1]` and the high nibble of `base[q+1]`), whether the previous byte changed,
    two bits saying whether `p - c0` equals `c0 - c1` and whether it equals `c1 - c2`,
    where `c0, c1, c2` are the output positions of the last three changes (initially 0),
    and, if "predicting" was set, whether the page maps (below) predict a change of the
    base word at `q` with `shift = p - q`: the relative map's entry for it is set and
    differs from `shift`, or the absolute map holds a nonzero difference for it (0 if
    `q + 4` exceeds the base), and the field class of `q` (0 unless the base is an x86-64
    or ARM64 image: see x86-64 bases and ARM64 bases below).
  - if changed, the nonzero difference `new - base` as an 8-bit bit tree. Context: if the
    previous byte changed, its difference `d` and the carry `base[q-1] + d > 255`; else
    the high nibble of the first difference of the last changed field (a run of adjacent
    changes) and the high nibble of `base[q-1]`.
  - at the first changed byte of a field (the previous byte unchanged), before its
    difference: a fine bit "word" (context: the previous such bit). The model keeps two
    lists of 128 32-bit values, most recent first (initially 0): recent differences and
    recent target shifts. If set: a 2-bit tree gives an alignment `a` (the word starts at
    copy offset `s = k - a`, `k` the current offset, `s + 4` at most the copy's length).
    Then the two page maps (below) are asked for the base word at `src + s`, with
    `shift = at - src` (32-bit wrapping; `at` and `src` the copy's output and base starts):
    each gives a predicted difference or none, and a prediction of 0 counts as none. If
    either predicts, a fine bit "mapped" (context: whether the relative map predicts,
    whether the absolute map predicts, the previous mapped bit; initially clear). If set:
    when both predict, a fine bit "which" (context: the previous relative bit) picks the
    absolute map's; then, per map, a fine bit "exact". The difference `w` is the
    prediction, plus a correction if not exact: a fine sign bit (per map), a 4-bit tree
    (per map) giving a length `n`, and `n` fine bits, most significant first (context:
    map, `n` and the bit's position), below a leading 1: magnitude `m` in `2^n..2^(n+1)`,
    and the correction is `m` or `-m` (32-bit wrapping). If not set (or neither
    predicts): a fine bit "relative" (context: the base byte before the word,
    `base[src + s - 1]` or 0, and the previous relative bit); a 7-bit tree (one per list)
    an index `i` into list `relative`. The difference is `w = list[i]` for a plain hit; for
    a relative one `w = list[i] - shift`, since a relative reference changes by its
    target's shift minus its own; the entry moves to the front of its list. Either way the
    4 bytes at `s` are the little-endian `base word + w`; bytes `s..k` must come out
    unchanged and byte `k` changed; the maps learn `w` for the word at `src + s`; and
    coding resumes at offset `s + 4`.
    If clear, the field's difference is coded as above, and once the copy's bytes up to
    `k + 4` are known (within this copy), the 32-bit difference `d` at `k` goes to the front
    of the first list and `d + shift` to the front of the second (each removed first if
    already there, else the last entry drops out), and the maps learn `d` for the word at
    `src + k`.
  - Page maps (after Zucchini's reference tables): for the base word `v` at base position
    `q` (none if `q + 4` exceeds the base), the relative map predicts `rel[T >> 12] - shift`
    where `T = q + 4 + v` (`v` as signed 32-bit) is at least 0, `T >> 12` at most
    `E >> 12` (`E` the base length, or an x86-64 base's target end: see x86-64 bases), and
    that entry is set; the
    absolute map predicts `d` from slot `(page * 0x9E3779B1 mod 2^32) >> 20` of 4096, for
    `page = (v >> 12) + 1` (unsigned), if the slot holds `(page, d)`. Learning `d` for the
    word at `q`: if `T` is in that range, `rel[T >> 12] = d + shift`; the slot of `page`
    becomes `(page, d)`. Both maps start empty.
  Flags and difference bits use fine probabilities: 22-bit precision coded with 16 bits,
  rate `1/(n + 1.5)` down to 1/13.5. All of this state carries over across copies.
- `4`: as `2`, with *clusters* (records that change in the same places, e.g. archive
  headers), without the "predicting" bit, page maps or words. State: the output position `s` where the current cluster started (initially
  none) and the differences per offset `0..256` of the current and the previous cluster
  (0 = unchanged). After a copy's "exact" bit, for its bytes in order, at output position
  `p`:
  - if no cluster is open (none yet, or `p - s ≥ 256`): the distance to the next change.
    Prediction: let `k` be the 8 base bytes `base[c-4..c+4]` around the base position `c`
    of the last cluster's first change (none before the first cluster, or if they do not
    exist). Searching from the current base position `q` (`m ≥ max(q, 4)`), below
    `q + min(64 KiB, bytes left in this copy)` and below `len(base) - 4`, the first `m`
    with `base[m-4..m+4] = k` predicts that the next change is `m - q` bytes ahead. If there
    is a prediction, a fine bit says whether it is right; if there is none or it is wrong, a
    number `g` (the operation stream's number coder, own model): 0 means no further change
    in this copy; otherwise the next `g - 1` bytes are unchanged and the byte after them
    changed. That change opens a cluster
    (`s` = its position; the current cluster becomes the previous one). Its difference is
    coded as below with guess = the last cluster's difference at offset 0.
  - inside a cluster: a changed flag in mode 2's context times 16, plus 2 times the
    history of offset `p - s`, plus 1 if the previous cluster changed it. The history holds
    3 bits, whether each of the three clusters before the previous one changed the offset
    (newest lowest); when a cluster opens, each offset's history shifts up by one and takes
    whether the cluster that now becomes the previous-but-one changed it. If changed, its difference with guess = the previous
    cluster's difference at `p - s`.
  - a difference with a nonzero guess `g` first codes a fine bit "equals `g`" (context:
    whether the previous byte changed); otherwise, or if that bit is 0, the 8-bit tree of
    mode 2.

- `5` and `6`: approximate copies as in `2` and `3`, but no literals are stored separately
  and the rest is coded like the inline layout (copy flags, literals in their order-1 model),
  with each base copy's approximate part (exact bit, flags, differences, words) right after
  it. For heavily changed code, whose many literals the separate order-0 stream codes poorly.
- `7`: the inline layout as it is, behind this header.

In the inline modes (`5`, `6`, `7`) the literal count holds model flags (0 to 127; bit 2 and
bit 4 only with bit 0; 128 and above are kept for later versions, the literal coder's one
way to grow without a new first byte):

- bit 6, **soft sources** (encoders set it at levels 4-6): a fresh base distance (after its
  sign) and a fresh target distance (the number coder's case, not repeat, again, older or
  near) code the slot, the modeled mantissa bits and all raw bits but the lowest
  `m = min(raw, 4)` as before; the lowest `m` pick candidate `k` of the `2^m` distances
  `lo + k` that share the higher bits (`lo` the distance with those bits 0). Candidate `k`'s
  source position is `pos - (lo + k)` for a target copy (`pos` the output so far; none if
  negative) and `cursor ∓ (lo + k)` in the base for a base copy (minus if the sign says
  backward; none outside the base). Each live candidate has a cell (98): 49 if the byte before
  its position (a newline before position 0) equals the byte before the copy (the output's
  last, a newline at the start), plus 7 × the class of that byte before plus the class of the
  position's byte, classes 0 `a`-`z`, 1 `A`-`Z`, 2 `0`-`9`, 3 space or tab, 4 newline,
  5 `80`-`FF`, 6 other. With `w_k` the cell's weight (0 for no candidate), `W` their sum (none
  live: corrupt) and `c_k` the sum before `k`, `k` is coded as a range-coder frequency: `r =
  range / W`; the encoder adds `r × c_k` to low and sets range to `r × w_k`; the decoder takes
  the first `k` with `code / r` (at most `W - 1`) below `c_{k+1}`, subtracts `r × c_k` from
  code and sets range to `r × w_k`; both then normalize as after a bit. Weights, one set for
  target and one for base distances, start at 256 with counts `s = n = 16` per cell. After each
  such distance, every live candidate in turn adds 1 to its cell's `n` (a cell whose `n` reaches
  65536 halves it and makes its `s` `⌈s/2⌉`), then the source's cell adds the number of live
  candidates to its `s`, and the source cell's weight (every 16th such distance of the set, every
  cell's) becomes `clamp(s × 256 / n, 1, 4095)`.

- bit 5, **dictionary words** (encoders set it for text with at least 8 words; fewer did not
  pay for the 2 header bytes): target copies may be words (see the inline layout).

- bit 3, **exact target distances**: no near codes for target distances (encoders set it for
  binary data, whose near distances cost more than they saved).

- bit 1, **binary contexts** (encoders use them in heavily changed binary segments):
  - the copy flag's byte class (above) is replaced by the pair of classes of the byte before
    and the byte two before (0 before the start), each one of 0; `FF`; `01`–`0F`; `10`–`7F`;
    `80`–`FE` (25 classes × 25 operation contexts). These flags start from the trained flags
    after "other" bytes.
  - a literal at a position inside an x86-64 32-bit field is coded with a tree of its own per
    field slot instead of the order-1 tree of the byte before. The slot of a position `i`:
    `k` (1–4) for the smallest `k` where the byte at `i - k` is `E8` or `E9`, or is `80`–`8F`
    with `0F` before it; else `4 + k` for the smallest `k` (1–4) where the byte at `i - k` has
    `(b & C7) == 05` and the byte before it is one of `01 03 0B 10 11 12 13 23 28 29 2A 2B 2E
    2F 33 38 39 3A 3B 54 57 58 59 5C 5E 63 6F 7F 80 81 83 85 87 88 89 8A 8B 8D B6 B7 C6 C7
    FF`; else 0 (the order-1 tree as usual). Bytes before the segment count as 0. A slot's
    tree is seeded like the order-1 tree after byte 0. With the mixed model, the slot's tree
    takes the order-1 tree's place; the second model is unchanged.
  - in ARM64 code (the base is an AArch64 ELF or ARM64 Mach-O image, as for approximate
    copies), both instead use the place `p = i mod 4` of position `i` in its four-byte
    instruction (`i` counted from the start of the segment): the copy flag's class pair is
    the class of the byte before and `p` (`p` in place of the second class), and a literal
    has a tree per pair of `p` and the byte before (1024 trees, seeded like the order-1 tree
    of that byte, except that the byte frequencies are those of the sample's bytes at place
    `p`) instead of the x86-64 slots. The sample's chunks then start at multiples of four:
    the spacing `len / 4` rounded down to one.
- bit 0, the **mixed binary literal model** (levels 5+ use it for binary segments where it
  is smaller; it decodes more slowly). Each literal bit then has two probabilities of a zero
(12-bit, as above): `p1` from the order-1 tree, and `p2` from a second tree of the same shape
(plain and matched cells, the same node indices) in the context of the byte two before and the
class of the byte before (0; `FF`; `01`–`0F`; `10`–`7F`; `80`–`FE`), 1280 contexts. A
second-tree node visited for the first time starts at `p1` with update count 0. A table of
2 × 16 × 16 16-bit cells, indexed by whether the bit is a matched-literal node, `p1 >> 8` and
`p2 >> 8`, starts at `((i1·256 + 128) + (i2·256 + 128)) / 2 << 4` and moves 1/64 of the way to
0 (bit 1) or 65535 (bit 0) after each bit. The bit is coded at `p = ((t >> 4) + ((p1 + p2) >> 1))
>> 1`, clamped to 1..4095, with no update of `p` itself; both trees' nodes update as usual.
Bytes before the start of the segment count as 0.
- bit 2, **order-2 contexts** for the mixed model (level 5 uses them for text in large,
  heavily changed segments, level 6 for all text): the second tree's context is the byte
  before and the byte two before (65,536 contexts) instead of the byte two before and the
  class of the byte before, and it has only the 256 plain cells: a matched-literal node uses
  the plain cell of the same node (`index & 0xFF`). Both trees learn from a **wide sample**
  of the base: the first 1 KiB of each piece `base[k·s ..]` of `s = len / 64` bytes (the
  last, shorter piece included), or the whole base when it is at most 64 KiB. The order-1
  tree is seeded as above but with byte frequencies over all of the sample, followers from
  all of it (at most 65,534 byte pairs, within each piece), and each follower counting a
  quarter of an observation. A second-tree node visited for the first time in context
  (`b1` before, `b2` two before) starts from the counts `c[x]` of bytes `x` that follow
  `b2 b1` within a piece of the sample (the first 65,534 such byte triples): for the node's range of byte values, with `t`
  followers in all and `z` of them in the lower half, it starts at
  `(z·4096 + p1) / (t + 1)` clamped to 32..4064 with update count `min(t, 2)`; with no
  followers, and at a matched-literal node's eighth bit, it starts at `p1` with count 0.
- bit 4, **context mixing** (level 6; only with bit 0): the bit's probability comes from
  the order-1 tree's `p1`, the second tree's `p2` (cells start as for bits 0 and 2) and an order-3
  tree `p3` instead of the table. The order-3 cells are 2^B probabilities in slots of 16, with
  `B = clamp(log2(L) + 5, 16, 22)` for `L` the stream's new length rounded up to a power of two:
  with `c = ((b1 | b2 << 8 | b3 << 16) + 1) · 0x2545F491` (`b3` the byte three before; 0 before
  the segment; arithmetic mod 2^32), a node at depth `d` < 4 is cell `node` of slot
  `(c · 0x9E3779B1) >> (36 − B)`, and one at depth `d` ≥ 4 cell `(node mod 2^(d−4)) | 2^(d−4)` of slot
  `((c XOR (node >> (d − 4))) · 0x9E3779B1) >> (36 − B)`; a cell found at 0 starts like an order-2 cell, from the
  wide sample's followers of `b3 b2 b1` within a piece (the first 65,534 triples, each with the
  byte before it in its piece) and `p2` in place of `p1` (at a matched node's eighth bit, and
  without bit 2, where there is no sample: `p2`, count 0). A word model adds `p4`: 2^B cells in slots of 16 as for order 3,
  with `c` the FNV-style hash `h = (h XOR lower(b)) · 0x01000193` (from 0) over the bytes before,
  nearest first, while they are ASCII letters or digits or ≥ 0x80 (at most ten), then
  `c = (h + 0x9E3779B9) · 0x2545F491`; a cell found at 0 starts at `p3`, count 0. Stretch `st(p) = ln(p / (1 − p))` and squash are lpaq1's (33 points, 1/256
  units, ±2047, 12-bit probabilities; stretch is squash's inverse by table). The mixer: 48
  weight sets (the bit's depth 0..7, + 8 for a matched-literal node, + 16 × the order-3 cell's
  update count class 0 / 1–2 / 3+) over the inputs `st(p1), st(p2), st(p3), 256, st(p4)`; weights
  (16.16) start at 65536/3 for the three orders and 0 for the bias and the word model; `pm = squash(clamp(Σ wᵢ·stᵢ >> 16, ±2047))`. An APM of 256
  contexts (the node: the bits of the byte so far) × 33 points starting at `squash((j − 16)·128)·16`: with
  `s = (st(pm) + 2048)·32`, `lo = s >> 12`, `wt = s & 4095`, `pa = (t[lo]·(4096 − wt) +
  t[lo+1]·wt) >> 16`; the bit is coded at `p = clamp((pm + 3·pa + 2) >> 2, 1, 4095)`. After the
  bit: the four models' cells update as usual; each weight `wᵢ += (stᵢ · ((z << 12) − pm)) >> 11`
  (`z` = 1 for a zero bit); the APM point nearer `s` (`lo + (wt ≥ 2048)`) moves toward
  `(z << 16) + (z << 7) − 2z` by 1/128.

## Fast layout (static tables)

One tANS bitstream (`fse.rs`), written forwards and read backwards from a final marker bit
(the highest set bit of its last byte; the bits above it 0) to its first bit: every bit is
read, and a bit left unread at the end of the decode (bytes in front of what was read) is
corrupt, as is reading past its first bit; nothing at all where the new data is empty (any
byte there is corrupt),
with 1024 states (10 bits; every table's frequencies sum to 1024). It starts with the final
state, then:

1. the table set (2 bits; sets trained on source code, documents and structured data);
2. a flag; if set, a 2-bit mode per symbol group (runs, sources, lengths, literals): static
   tables, one fitted table for the group, or fitted tables per context, followed by the
   fitted tables' descriptions (entry count, then symbol gap and frequency minus one, as
   8-bit varint groups).

Then per sequence:

- literal-run code in context `kind`, then each literal in the context the table set assigns
  to its `codec::lit_context` value (byte before, class of the byte two before): 48
  clusters, `literal_context` in `fast_tables.rs`; with dictionary words, the run's bytes are
  literals and words (below);
- unless the output is complete: source code, in context `0` if `run > 0`, else
  `1 + kind`; then a length code in context of the copy's kind. Source codes: 0–3 the
  repeats, 4 the diagonal, 5 a base copy at the repeat delta position (valid when
  `delta != 0`), 6 a target copy at the previous target distance (valid when it is not 0),
  then base forward, base backward and target distance codes, and last 415: the copy is the
  base's end to the end of the output (`base[base_len - rest..]`, `rest` the output still to
  come; corrupt if `rest > base_len`), with no length code after it.

**Dictionary words.** A group mode of 3 says the delta has words: as the runs group's, every
table is static and no further modes or descriptions follow; as the literal group's, the
literal group's own mode follows in 2 more bits (then the descriptions). With words, literal
symbols 256–267 are a word in form `symbol − 256` (fitted literal tables have 268 symbols, the
escape is 268), each followed by its rank as a length-like value: a code from the rank table
(`fast_words.rs`: one static table of 32 codes, with the escape, which is corrupt here) and the
code's raw bits. The static literal tables of a delta with words are the table set's with the
words' frequencies of `fast_words.rs` (per set, context and form) in them: each byte's trained
frequency `f` becomes `max(1, ⌊f · F / 2^16⌋)`, `F = ⌊(1023 − W) · 2^16 / 1023⌋` for `W` the
words' sum, and the first byte with the largest result takes what makes the bytes sum to
`1023 − W` (the escape keeps 1).

Run, length and distance values use zstd-style codes: exact below 16, then two codes per
power of two, the remaining low bits raw. A symbol a table cannot code is an escape
followed by its raw value. Copy lengths (length minus one) have one more code after those,
136: the copy runs to the end of the output (its length is implied; every trained length table
gives it frequency 8, taken from its most frequent code; the escape is 137). Outside the
approximate layout (table set 3) it is the last symbol of the delta, and its decoding entry
reads no state bits: the decoder takes its entry and stops (an escaped 136 reads its raw bits as
any escape). Encoders use it for every copy to the end there; in the approximate layout, where
the copy's fields follow it, for a copy to the end whose length code has at least 3 raw bits.
Source code 415 (the base's end) is the same outside the approximate layout: every trained
source table gives it frequency 1, taken from its most frequent code (the escape is 416); it is
the last symbol of the delta and its entry reads no state bits (an escaped 415 reads its raw
bits as any escape). In the approximate layout it is corrupt. Encoders use it for every final
copy that ends at the base's end (most small edits end with one: their final copy's source had
taken a code and raw distance bits).

### Second form (table set 3, twice)

For large deltas of structured text (encoders use it where smaller, from 2048 operations).
After table set value 3 a second 3 (instead of a real table set) marks it. All tables are
fitted to the delta; per group (runs, sources, lengths, literals) a flag and, if set, the
group's shared table, then per context a flag and, if set, the context's own table (which
replaces the shared one there). Tables are described as in the approximate variant's field
tables (gamma codes: entry count, then per symbol its gap plus one and, but for the last,
its frequency; the last takes what the others leave). There are no escapes.

A group's contexts may instead be *clustered*: its flag is set and the shared table's entry
count is the group's alphabet size plus one (more entries than a table can have). Then
follow a gamma code of the table count `k`, the `k` tables, and per context in order its
table: a value 0 (none: the context has no symbols) or `1 + i` for table `i`, kept in a
move-to-front list of the values `0..=k` (initially in order) and written as a gamma code of
its rank plus one. Encoders cluster only the literal group, from level 2 (brotli's way: the
contexts with at least 24 symbols start alone, the rest together, the pair whose merge saves
most is merged until none saves, in batches of 32 and then all survivors; each context then
moves to the table that codes it in fewest bits), and only where the delta comes out smaller.

**Dictionary words.** Where the literal group's shared-table flag is set and its entry count is
258 (more than it has without words), the delta has words: the literal group's description
starts again from its flag, over 268 symbols (256–267 a word in that form, as in the first
form), and after the four groups a fifth follows, the words' ranks (one context; 112 codes, this
form's length codes), described as the others. Each word symbol is followed by its rank's code
and raw bits (in the literals' stream, where the groups have streams).

After the tables a bit says whether the groups have *streams* of their own. If 0, all
symbols and raw bits follow in this stream. If 1, three 8-bit varint groups give the byte
sizes of the sources', lengths' and literals' streams, which lie in front of this stream, in
that order; each is a tANS stream as this one (its own final state first, read backwards from
its marker bit to its first bit, every bit read) holding its group's symbols in order, each followed by its raw bits (a
source's distance bits, a length's low bits); this stream holds the runs and theirs.
Encoders use streams from 65,536 items (they cost about 12 bytes; with them the symbol
chains of the groups overlap: godot ru.po 0→4 decodes in 5–8% fewer cycles).

Contexts: literal runs `kind * 5 + class` of the byte before the run (digit; letter; one of
`, ; TAB |`; newline; other; 0 at the start), 30; sources as in the first form (7); lengths
the copy's kind, but 6 for a target copy at the previous target distance (7); literals the
byte before (256), except the first literal after a copy: `256 +` the byte after the copy's
source (in the output for a target copy, in the base for the others, where it exists).

Run and length values: exact below 64, then eight codes per power of two (`64 + 8·(b − 6) +`
the three bits after the leading one; `b − 3` raw bits). Source codes 0–6 as in the first
form; 7–9 the first to third older target distance (valid when not 0); 10–41 near target
distances, `10 + (2r + below)·4 + gap − 1` for recent distance `r` (0 the previous target
distance, 1–3 the older ones; not 0), `gap` 1–4 below or above it; then base forward, base
backward and target distance codes as in the first form (its codes, exact below 16).

### Approximate copies in the fast layout (table set 3)

Machine code at the fastest level. The table set value 3 marks this variant; the real table
set (2 bits), the flag and the groups' tables follow as above. Then, in the tANS stream:

1. the stride repeats `R` (1 to 4) as an Elias gamma code (`n` zero bits, then the value's
   `n + 1` bits, most significant first), or 5: fields are placed by *gaps* (below), and the
   stride repeats are 4;
2. the hot bytes: their count plus one, then for each, ascending, the gap to the previous
   one (or to 0) plus one, all gamma codes;
3. per decision context (`34 + 10 * (H + 1)` of them, `H` the number of hot bytes) a bit
   "used" and for a used one a 9-bit code `c`: with `q = c & 255`, the rare outcome has
   probability `rare = clamp((F[q & 15] >> (q >> 4)) >> 1, 1, 32768) / 65536`, where
   `F[j] = round(65536 * 2^(-j/16))` (65536, 62757, 60097, 57549, 55109, 52773, 50535,
   48393, 46341, 44376, 42495, 40693, 38968, 37316, 35734, 34219); `P(0) = 65536 - rare`
   if `c >> 8` is 1, else `rare`. Unused contexts have `P(0) = 32768`;
4. per field group and context (fields: contexts 0–2 of 17 symbols, or with gaps contexts
   3–12; indexes: 2 of 128; differences: 7 of 256; with gaps also gaps: 5 of 140) a bit
   "present" and for a present one its table: the entry count,
   then per present symbol the gap to the previous one plus one and, except for the last,
   its frequency, all gamma codes (the last frequency is what the others leave of 1024);
5. 8-bit varint groups as for table descriptions: `D`, `L`, `C`.

The delta's first `D` bytes are the *decision stream*, the next `C` bytes the `L` literals
coded as by `rans.rs` (blocks that take exactly those `C` bytes, all `L` literals placed),
and the tANS stream is the rest. The decision stream is the range coder of the inline layout,
ending as that one ends, with fixed probabilities (`bound = (range >> 16) * P(0)`) and
*uniform* values below `n`: with `k = floor(log2 n)` and `u = 2^(k+1) - n`, `k` direct bits
`x`; if `x >= u`, one more direct bit `b` and the value is `2x + b - u` (nothing for
`n <= 1`).

Sequences are coded as above except that literals are not in the tANS stream: a run takes
the next literals of the literal stream. After every copy from the base (any source but a
target copy), from base position `src` to output position `at`, `len` bytes, with
`shift = (at - src) mod 2^32`:

- a decision in context 1 if the last such copy was exact, else 0 (also before the first),
  says whether the copy differs from the base (1) or not.
- If it differs, the changed *fields* are found walking the copy from offset `k = 0`. Before
  each step, a field coded bytewise at offset `s` with `s + 4 <= k` is *learned* (see
  below). The *repeats* are the offsets `c0 + cj - c(j+1) - at` for `j < R`, where `c0, c1,
  ...` are the output positions where the last five fields started, newest first
  (initially 0). From `from = k`, the next *candidate* `c` is the first offset at or after
  `from` that is a repeat, or whose base byte before (`base[src + c - 1]`, `src + c >= 1`)
  is hot, or `min(from + 256, len)`. With `n = c - from` and `class(n) = min(floor(log2 n),
  15)`:
  - if `c = len`: nothing more if `n = 0`; else a decision in context `18 + class(n)`: 0
    ends the copy, 1 places a field at `from + uniform(n)`, field context 0;
  - else, if `n > 0`, a decision in context `2 + class(n)`: 1 places a field at
    `from + uniform(n)`, field context 0; otherwise a decision in context
    `34 + 10 * idx + 2 * period + pred`: `idx` the hot byte's rank among the hot bytes (`H`
    if `base[src + c - 1]` is not hot or `src + c = 0`), `period` 0 or `1 + j` for the first
    repeat `j` equal to `c`, and `pred` 1 if `c + 4 <= len` and the relative map (below)
    predicts a shift other than `shift` for the word at base position `src + c`. A 1 places
    a field at `c`, field context `1 + pred`; a 0 continues from `c + 1`.
- A field at offset `f` starts with a symbol of the field group in its context:
  - 0: bytes. A difference symbol in context 0 (nonzero) is added to the byte at `f`; then
    for each next byte `j` of the copy, a difference symbol in context
    `1 + 2 * cls + carry` (`cls` 0, 1 or 2 for a previous difference of 1, 255 or other;
    `carry` whether `base[src + j - 1]` plus it exceeds 255): 0 ends the field (byte `j`
    unchanged, the walk goes on at `j + 1`), anything else is added. The field's word at
    `f` is learned once the bytes up to `f + 4` are known (or at the copy's end, if within
    it): its difference `d` (new word minus base word) goes to the front of list 0 and
    `d + shift` to the front of list 1, and the maps learn it.
  - `1 + 2a + l`: a word at `s = f - a` whose difference is in list `l`: an index symbol `i`
    in context `l` names the entry `i` places from the newest, which moves to the front;
    `d` is it, minus `shift` for list 1.
  - `9 + 2a + m`: a word at `s = f - a` whose difference the map predicts: relative (`m =
    0`) `d = rel[T >> 12] - shift`, `T = src + s + 4 + v` (`v` the base word at `src + s` as
    a signed 32-bit number, `T` at least 0 and below `E`); absolute (`m = 1`) the difference stored
    for page `(v >> 12) + 1` (unsigned `v`).
  For a word, the output's bytes `s..f` must stay as they are and byte `f` must change;
  the word becomes the base word plus `d` (32-bit, little-endian), the maps learn it, and
  the walk goes on at `s + 4`. Every field's start `at + f` becomes `c0`.
- Words are 4 bytes and must lie within the copy. The two lists hold 128 32-bit values
  each, initially zeros, the newest first (a new value pushes the oldest out). `E` is the
  base length, or an x86-64 ELF base's target end (see "x86-64 bases"). *Learning*
  the word at base position `q` with difference `d`: if `T = q + 4 + v` is at least 0 and
  below `E`, `rel[T >> 12] = d + shift`; the absolute map, 4096 slots indexed by
  `(page * 0x9E3779B1 mod 2^32) >> 20` for `page = (v >> 12) + 1`, keeps `(page, d)` (a
  lookup needs the same page).

**Gaps.** Where `R` is 5, the walk of a copy that differs has no candidates and codes no
decisions but the copy's first ("differs"). From `k = 0`, a symbol of the gap group is a
*gap* `g` (symbols 0–135: a length code of the first form, exact below 16, then two codes per
power of two, whose raw bits, if any, are a uniform value below `2^bits` in the decision
stream) or names a *predicted position* (136–139, `j = symbol − 136`): the field is at the
`1 + j`th copy offset `c >= k` whose base byte before is hot and where a reference predicts
a change (`p` below), searching at most 16,384 offsets on (none found: invalid; with no hot
bytes there are none). If `k + g` is the copy's length the copy ends (more is invalid);
else a field starts at `f = k + g` (or the predicted position) and
is coded as above, in field context `3 + 2 * G + p`, `p` 1 if the reference at `f` predicts
a change (as `pred` above: `f + 4 <= len` and the map predicts a shift other than `shift`, or
on ARM64 a change), and the walk goes on at the offset after it (fields are learned as
above, except that on ARM64 bases a field coded as a predicted relative difference is not
learned). The gap context `G` is 0 at a copy's start, else by the last field's symbol: 1
bytes, 2 a recent difference, 3 and 4 a predicted relative and absolute difference.
The hot bytes are listed as for candidates (encoders list none on ARM64 bases).
Encoders choose per stream: level 2 codes both ways and keeps gaps unless candidates are
smaller by more than 0.15 bytes per decision they code (their decoding time at 100 Mbit/s),
level 1 always places by gaps. On ELF arm64 caddy 2.11.6 → 2.11.7 at level 2: 1.53 →
1.42 MB, decoded in 2.3 times fewer user cycles.

### x86-64 bases (approximate copies, modes 2, 3, 5 and 6)

If the base is an x86-64 image, its *code ranges* (file ranges, each cut at the base's end,
empty ones dropped; none at all if a header field read for them lies past the end) are:

- ELF (`7f 45 4c 46`, class 2 at offset 4, `e_machine` 62 at offset 18): per program header
  (`e_phnum` u16 at 0x38 of `e_phentsize` u16 at 0x36 bytes each, from `e_phoff` u64 at
  0x20) of type `PT_LOAD` (1) with `PF_X` (flag bit 0), `p_offset .. p_offset + p_filesz`
  (u64 at 8 and 32), starting no earlier than the end of the headers
  `max(64, e_phoff + e_phentsize × e_phnum)`.
- PE32+ (`MZ`, `PE\0\0` at the u32 at 0x3c, machine `0x8664` after it): per section (count
  u16 at `pe + 6`, table at `pe + 24 +` the optional header's size, u16 at `pe + 20`; 40
  bytes each) with `IMAGE_SCN_MEM_EXECUTE` (`0x20000000` in the u32 at 36),
  `PointerToRawData .. + SizeOfRawData` (u32 at 20 and 16).
- thin 64-bit Mach-O (`cf fa ed fe`, CPU type `0x01000007`): per section of each
  `LC_SEGMENT_64` load command (cmd `0x19`; at most 4096 commands from offset 32, `ncmds` u32
  at 16; the section count u32 at 64 of the command, at most `(cmdsize − 72) / 80`; 80-byte
  sections from offset 72) whose flags (u32 at 64) have `S_ATTR_PURE_INSTRUCTIONS`
  (`0x80000000`) or `S_ATTR_SOME_INSTRUCTIONS` (`0x400`), `offset .. offset + size` (u32 at
  48, u64 at 40). A command with `cmdsize` below 8 ends the walk.

With code ranges, the changed flag's context (modes 2, 3, 5 and 6; not mode 4) has a fifth
part, the *field class* of `q`, five times as many contexts: 0 if `q` is in no code range;
else, with `start` the first range holding `q`, `k + 1` for the smallest `k` in 0..4 with
`q > start + k` where `base[q − k − 1]` can lead a field (`E8`, `E9`, `80`–`8F`, or
`(b & C7) = 05`) and a 32-bit reference field starts at `f = q − k`; else 0. A field starts
at `f` if `f + 4` is at most the base length, the target `f + 4 + v` (`v` the signed
little-endian word at `f`) is at least 0 and below the base's *target end* `E`, and the
bytes before `f` are `E8` or `E9`
(call, jmp), or `0F` then `80`–`8F` (conditional jump), or a `ModRM` byte with
`(b & C7) = 05` (RIP-relative) after an opcode `01 03 09 0B 21 23 29 2B 31 33 39 3B 63 85 89
8B 8D FF`, or after `0F` and one of `10 11 28 29 6F 7F B6 B7 BE BF`. Nothing in the delta says
so. `E` is the base length, except for an ELF base (as above, with a base length of at least
20): with `c = p_vaddr - p_offset` (u64 at 16 and 8, wrapping) of the first `PT_LOAD` header
with `PF_X`, and `m` the largest `p_vaddr + p_memsz` (u64 at 40; saturating) over all
`PT_LOAD` headers, `E = m - c` if there is such a header and `m >= c` (none if a header field
read lies past the end), at most `2 × length + 2^26`, and at least the length: targets in
data segments that lie further from the code in memory than in the file, and in `.bss`. The
relative map then has `(E >> 12) + 2` entries. Bases without code ranges (other kinds, fat Mach-O) have class 0 everywhere; ARM64
bases have classes of their own (next section).

### ARM64 bases (both approximate-copy codings)

If the base starts with an ELF header for AArch64 (`7f 45 4c 46`, class 2, little-endian,
`e_machine` 183 at offset 18) or a 64-bit Mach-O header for ARM64 (`cf fa ed fe`, CPU type
`0x0100000c`), relative references are ARM64 instruction fields instead of 32-bit
displacements. Nothing in the delta says so. The coding is as above with these changes,
for a base word `v` (little-endian) at base position `q`:

- Reference words, only at `q` a multiple of 4: B/BL (`v & 0x7c000000 = 0x14000000`, a
  26-bit field in bits 0..26), B.cond (`v & 0xff000010 = 0x54000000`) and CBZ/CBNZ
  (`v & 0x7e000000 = 0x34000000`, both a 19-bit field in bits 5..24), TBZ/TBNZ
  (`v & 0x7e000000 = 0x36000000`, 14 bits in 5..19): signed immediates `imm` in words,
  target `T = q + 4 * imm`; ADRP (`v & 0x9f000000 = 0x90000000`, a 21-bit field from bits
  5..24 as the high 19 bits and 29..31 as the low 2): `imm` in pages, target page
  `P = (q >> 12) + imm`. Page-offset words: ADD immediate (`v & 0xffc00000 =
  0x91000000`, scale 0) and loads and stores with an unsigned offset
  (`v & 0x3f000000 = 0x39000000`, scale `v >> 30`), with offset `imm12 << scale`
  (`imm12` bits 10..22) and base register bits 5..10; such a word is *paired* with the
  nearest ADRP among the 4 words before it whose destination register (bits 0..5) is
  that register, forming the target `T = P * 4096 + offset`.
- The relative map has two halves of `(base length >> 12) + 2` entries each (the last of
  each unused): byte targets `T >> 12`, and ADRP target pages `P`. An entry holds a target
  shift plus one (the first half: the target's new position minus its old one; the
  second: its new page minus its old one).
- Prediction for `v` (a difference of 0 counts as none): a branch, if `rel[T >> 12]` is set
  with value `t` and `t - shift` is a multiple of 4: `imm` grows by `(t - shift) / 4`
  (wrapping within the field, the other bits kept). An ADRP: if it pairs with a
  page-offset word after it (the first of the 4 after it reading its destination register
  whose own pairing finds it) and `rel` holds a shift `t` for that target's byte page: the
  new page is `(T + t) >> 12` and `imm` becomes it minus `(q + shift) >> 12`; otherwise, if
  the ADRP half holds `t` for `P`: `imm` grows by `t - ((q + shift) >> 12 - q >> 12)`. A
  paired page-offset word: if `rel` holds `t` for `T >> 12`, the new offset is
  `(T + t) mod 4096`, which must be a multiple of `1 << scale`; `imm12` becomes it shifted
  down. The absolute map is unchanged. In the fast layout, `pred` and symbol `9 + 2a`
  use this prediction.
- Learning `d` for `v` at `q` (`w = v + d`): a branch or ADRP whose bits outside its field
  are unchanged sets its entry: for a branch `4 * delta + shift`, for an ADRP
  `delta + ((q + shift) >> 12) - (q >> 12)`, `delta` the field's change taken as a signed
  number of the field's width; the ADRP's position and `w` are remembered. A paired
  page-offset word with only `imm12` changed sets `rel[T >> 12]` to its new target minus
  `T`, the new target formed with the remembered ADRP word if it is the paired one (else the
  base word there) and the new page counted from `(paired position + shift) >> 12`. The
  absolute map learns as before.
- The target-shift list: a branch word's entry is `4 * delta + shift` (other words push
  none); naming entry `t` gives the branch's difference for `t` (none if `t - shift` is not
  a multiple of 4: then the word is left unchanged, which is invalid). The "relative"
  context's byte is the word's own last byte, `base[q + 3]`.
- The changed flag's field class (modes 2, 3, 5 and 6, as for x86-64 bases; 13 classes, so
  13 times as many contexts): the code ranges are those of filter 1 (the executable segments
  after the headers, see "Filter layer"). For `q` in no code range the class is 0; else, with
  `w = q - q mod 4` and `v` the word at `w`: 0 if `w + 4` exceeds the base, `5 + q mod 4` if
  `v` is a branch (B/BL, B.cond, CBZ/CBNZ, TBZ/TBNZ: the masks above), `9 + q mod 4` if it
  is an ADRP, else `1 + q mod 4`.

## Segmented layout

A varint `log`, 16 to 40 (other values are corrupt); the new data is split into segments of
`1 << log` bytes. Then per entry: varint starting cursor (at most the base's length), varint
`(body_len << 2) | layout`, and the body in that layout
(inline, separated or fast), for one segment. Layout `2` marks an entry for a group of
segments coded as one stream: two more varints follow, the number of segments it covers (at
least 2, no more than are left) and the body's layout (0, 1 or 3), then the body. Entries
cover the segments in order, and the delta ends with the last one. An entry's body takes at
most `2 * (1 << log) + 2^20` bytes per segment it covers (more is corrupt): a decoder that
streams holds a body before it decodes it, and no coding of a segment takes more. Entries are
independent (target copies stay within their entry), so they can be decoded in parallel or
streamed.

The format leaves the split to the encoder. ndelta's encoder cuts segments, windows and stream
rounds for a fixed number of logical jobs (8), never for its worker count, so a delta does not
depend on the thread count or the machine that wrote it (from 2026-11-12).

**Archive entries.** A group whose inner layout is `2` holds a changed archive entry; unlike other
groups it may cover a single segment (at least one, no more than are left): its cursor is the start
of a base slice, its body a varint, the slice's length, then a complete delta (from its version byte
on) of the group's bytes against that slice. It is decoded as a delta of its own against
`base[cursor..cursor + length]` (its errors are its own: a first byte kept for later versions is an
unsupported version, see "Layers inside layers"); encoders use it for a deflated zip entry whose
counterpart lies in that slice, with a container-layer delta inside.

## Container layer (`0x40`; versions 1 and 2, `0x10` and `0x30`, retired)

Encoders write version 3 (`0x40`, below) with its flags, `0` included; decoders refuse a delta
starting with `0x10` or `0x30` as an unsupported version. Versions 1 and 2 stay described here
because version 3 is defined by its differences from them.

Deltas of the contents of compressed containers: gzip members and zip entries (as in `.tar.gz`,
`.jar`, `.apk`, `.docx`, `.whl`). Optional: decoders built without it refuse `0x40`.

**Deflate streams of a byte string.** Scanning from position 0, at each position `i` holding
`1f 8b 08` with flag bits 5–7 clear (gzip), or `PK 03 04` with compression method 8 (zip local
header), the deflate data starts after the header:

- gzip: 10 bytes, plus `2 + xlen` if `FEXTRA`, a zero-terminated name if `FNAME`, a
  zero-terminated comment if `FCOMMENT`, 2 bytes if `FHCRC`;
- zip: `30 + name length + extra length`.

If the raw deflate data there inflates completely, its compressed length is at least 32 bytes,
and its plain text is at most 256 MiB (and at most what is left of 1 GiB over all streams found
so far; scan flag 128 changes these, see version 3), it is a stream: the scan continues after its last compressed byte. Otherwise the scan
continues at `i + 1`. Only positions holding `1f` or `P` are tried, and the scan stops once 1
GiB of plain text has been found.

**Expanded base:** the base followed by the plain texts of its streams, in order.

**Delta:** `0x10`, varint `new_len`, varint `count`, then `count` triples of varints
`(gap, plain, corrections)`, then an ordinary delta (from its version byte on) whose output is
the *expanded new data* when applied to the expanded base. The expanded new data is: for each
triple in order, `gap` bytes copied as they are, then `plain` bytes of plain text; then the
rest of the bytes as they are; then all corrections, concatenated (their lengths sum to the
total of the third fields).

**Rebuilding:** each plain text was deflated again with preflate's reconstruction
(`recreate_whole_deflate_stream` of `preflate-rs` 0.7.6) from its corrections. Decoders no
longer rebuild preflate's corrections: they refuse version 1 deltas and manifest kinds 0 and
2 (as an unsupported version; the kinds are never reused); encoders write version 3 with kinds
3–6 instead.

The encoder expands only the streams of the new data whose compressed bytes the base does not
hold as one of its own streams, and only those it can rebuild exactly; it keeps the plain
delta if that is smaller.

## Filter layer (`0x20`)

Base and new rewritten by a reversible filter that makes them diff better. Filter 1:
ARM64 code with its BL and ADRP targets made absolute (as xz's ARM64 filter does), so that
moved functions match their old bytes; the encoder of the levels above the default tries it
when both base and new are ARM64 images (see "ARM64 bases") and keeps it if smaller.
Filters 2, 3, 4 and 9 are retired: decoders refuse them as an unsupported version, encoders do
not write them, and their numbers are not reused. Their rewritings, described below under their
numbers, remain parts of filters 7 (filter 2's), 10 (filters 3's and 9's) and 5 (filter 4's
layout). Filter 15 is free, as are 0 and every number not listed (with the flags below, every
combination not listed): decoders refuse them as an unsupported version. (A filter of the
pointers x86-64 PE images list in their base relocations was measured and not kept, LOG
2026-11-20; were one added, it would be a flag on filters 7 and 13, not number 15.)
Filter 10: DEX files, at every level when both are DEX files and their ID tables do not all
keep their indices or only their offsets moved (and, below 4096 bytes, only if smaller than
the delta without it): filter 3's rewriting, then filter 9's (the references of annotations
and encoded arrays), with an offset map that moves the base's offsets into its data section
too (below). Filter 6: the
relocation tables of ELF64 files (below), at every level from 1 when both base and new have
at least 64 entries in them. Filter 7: filter 2's rewriting and then the base relocations of
PE32+ images (below), at every level when both base and new have an exception table or a base
relocation directory. Filter 11: filter 6 and then the
unwind tables of ELF64 files (below), at every level from 1 when both base and new have an
unwind table index of at least 64 entries (above the default level ARM64 images without
relocation tables get filter 1 instead where smaller); encoders write filter 6 only where they
do not. Filter 12: the unwind tables of Mach-O images (below), at every level from 1 when
both base and new have more than 64 functions in `__unwind_info` (above the default level
ARM64 images get filter 1 instead where smaller). Filter 13: the unwind data of x86-64 PE
images and then filter 7 (below), from the default level on when both base and new have at
least 64 unwind records with handlers; encoders write filter 7 where they do not.
Filter 16: Go's function table (below), at levels 1 to 3 when both base and new are
executables (ELF, PE or Mach-O) with one; alone, or plus filter 1, 6, 7, 11, 12 or 13 (17,
22, 23, 27, 28, 29), which then comes after it. Filters 6 and 11 plus 32, 64 or 96 (38, 70,
102, 43, 75, 107; plus 16 for Go's table: 54, 86, 118, 59, 91, 123): the words of the base's
(32), the new data's (64) or both sides' RELATIVE relocations first coded as the difference
from their addends (below), on the sides where more of those words hold their addend than
zero and at least 64 do (GNU ld writes the addend there, lld zero). Filters 6 and 11 plus 128
(134, 139; also with 32, 64 or 96 added): filter 1's rewriting of the code too (below), after the
table filter and the addends, undone before them; never with 16. Encoders write it for ARM64 ELF
images at levels 5 and 6, coded against the delta without it and kept only where smaller.
Filter 14: the call-site
tables of ELF and Mach-O images' exception records coded against the base's apart from the rest
(below), around any other delta. Filter 8: the
page hashes of code signatures (signed Mach-O images) left to the decoder, around any other
delta (below).

**Delta:** `0x20`, varint filter (1, 5, 6, 7, 8, 10, 11, 12, 13, 14, 16, 17, 22, 23, 27, 28,
29, or 6 or 11 plus any non-empty combination of 16, 32 and 64, or 6 or 11 plus 128 as above;
the retired 2, 3, 4 and 9 and every other number are refused as an unsupported version), for
filter 10 its maps (a varint length in bytes, then filter 3's five tables and the offset map,
below: the length counts them all), for filters with 16 added two varints (the offsets of
Go's header in the base and in the new data, see filter 16), then the inner delta of the
filtered new data against the filtered base: a core delta, except for filters 5, 8 and 14,
whose inner deltas are as their sections and "Layers inside layers" say (filter 5 holds a
container delta after its own header). Decoding: filter the base, decode the
inner delta against it, and undo the filter on the result, which has the length the inner
delta gives. Both filters leave the headers they read unchanged, so the result locates the
same ranges as the original.

**Filter 6 (ELF relocations)**: in a file starting `7F 45 4C 46 02 01` (little-endian ELF64),
the section headers (`e_shoff` u64 at 0x28, `e_shentsize` u16 at 0x3a, at least 0x40,
`e_shnum` u16 at 0x3c; the table within the file, at or after 0x40) name the tables: sections
of type 4 (`SHT_RELA`, u32 at +4) with entry size 24 (u64 at +0x38), from `sh_offset` (u64 at
+0x18), at least 0x40, over the whole entries of `sh_size` (u64 at +0x20), ending within the
file, not overlapping the section header table. Taken by start, a table overlapping an
earlier one is skipped. In each table, entry by entry, the offset (u64 at +0) and the addend
(u64 at +16) become their difference from the previous entry's (wrapping; the first entry's
from 0); the info field stays. Undone by summing.

**Addends (32, 64)**, on filter 6 or 11, for a side with its bit: in an ELF64 file as filter 6
reads it with `e_machine` (u16 at 0x12) 62 (x86-64, relocation type 8) or 183 (`AArch64`,
type 1027), the writable data are the sections, in header order, whose flags (u64 at +8) have
bit 0 (`SHF_WRITE`) and whose type is 1, 14, 15 or 16 (`PROGBITS` and the array kinds), with
`sh_offset + sh_size` within the file, each kept only if its `sh_addr` is at or after the end
(`sh_addr + sh_size`) of the last one kept. Through filter 6's tables in order (plain, before
filter 6 rewrites them), each entry whose info field's low 32 bits are the machine's type and
whose offset field lies in a kept section with 8 bytes before its end (by address: the last
kept section starting at or below it) names the word at that section's `sh_offset` plus the
offset's distance from its `sh_addr`, if that word starts at or after the end of the last
table, and of the last word named, and lies apart from the section header table. Forward, each
named u64 word becomes its difference from the entry's addend (wrapping), before filter 6 (and
11's unwind tables); undone after them, by adding.

**Filter 7 (PE tables)**: filter 2's rewriting of the exception table (if the image has one),
then the base relocations: data directory 5 of a PE32+ image (`MZ`, `PE\0\0` at the u32 at
0x3c, optional header magic 0x20b, more than 5 directories; the directory's RVA and size at
optional header + 152 and + 156), located in the file through the section whose virtual
range (the larger of its virtual and raw sizes) holds the RVA, cut to that section's raw data
and the file, and starting no earlier than the end of the section table. Blocks from its
start: u32 page, u32 block size (at least 8, ending within the directory, else the walk
stops), then u16 entries to the block's end (a last odd byte stays). Each block's page becomes
its difference from the previous block's (wrapping, the first from 0); in each entry the low
12 bits (the offset in the page) become their difference from the previous entry's offset in
the block, modulo 4096 (the first from 0), and the top 4 bits (the type) stay. Undone in the
reverse order: relocations, then the exception table.

**Filter 11 (ELF tables)**: filter 6's rewriting of the relocation tables, then the unwind
tables. In a file starting `7F 45 4C 46 02 01`, with section headers as for filter 6 and
`e_shstrndx` (u16 at 0x3e) below `e_shnum`, the section names are the file range of that
section (`sh_offset`, `sh_size`, ending within the file), and a section's name the bytes at
its `sh_name` (u32 at +0) in that range. The first section named `.eh_frame_hdr` and the first
named `.eh_frame` (names compared with their NUL, which must lie in the range) are the tables,
each over `sh_offset` to `sh_offset + sh_size` (within the file; not of type 8, `SHT_NOBITS`)
at address `A` = the low 32 bits of `sh_addr` (u64 at +0x10). Both tables must start at or
after 0x40 and not overlap each other, the section header table or the names' range;
`.eh_frame_hdr` must be at least 12 bytes and start `01 1B 03 3B` (version 1, a 32-bit
PC-relative `.eh_frame` pointer, a u32 count, a table of 32-bit offsets from the section's
start). Else the unwind tables stay as they are. Its table: from byte 12, `n` = the smaller
of the count (u32 at +8) and `(sh_size - 12) / 8` entries of a u32 code offset and a u32 FDE
offset; entry `k`'s code address `loc(k)` is `A_hdr + ` its code offset, and its FDE's offset
in `.eh_frame` is `A_hdr + ` its FDE offset `- A_eh` (32-bit wrapping arithmetic throughout).
Forward, `.eh_frame` first, with the table as it is: records from its start, each a u32 length
`L` and `L` bytes, the walk stopping at a length of 0 or `FFFFFFFF` or one that ends past the
section. A record shorter than 4 bytes is skipped; one whose u32 id (after the length) is 0 is
a CIE and stays. A CIE's FDEs have PC-relative 32-bit code addresses if it has version 1 or 3,
an augmentation string (from its byte 9 to a NUL) starting `z`, and, after code and data
alignment (LEB128), the return address register (a byte in version 1, a ULEB128 else) and the
augmentation length (ULEB128), augmentation data in which, for the string's letters after `z`
in order, `R` holds the encoding byte `1B`; `L` gives the LSDA encoding byte (the same
condition, `1B`, for LSDA pointers), `P` an encoding byte and a pointer (8 bytes for low
nibble 0, 4 or C, 2 for 2 or A, 4 for 3 or B, a LEB128 for 1 or 9; any other ends the
reading), `S` and `B` nothing, and any other letter ends the reading (LEB128s here are at most
5 bytes). Other records are FDEs: with `p` the id's offset in the section plus 1 and `v` the id,
`t = p - v`, and the id becomes `t`, or `p` if `t` is 0 (back: `t` is the coded id, or 0 if
that is `p`, and `v = p - t`). The CIE is the record starting `v` bytes before the id, if one
seen before is there; if its FDEs have PC-relative code addresses and the record is at least 16
bytes long: the code address `b` (`A_eh` + offset of the field + the u32 at +8) and the
length (u32 at +12); if an entry points to this record (the first such entry), with `k` that
entry, the field at +8 becomes `b - loc(k)`, and, if `k + 1 < n`, the length becomes
`loc(k + 1) - b - length`. Then, if the CIE gives LSDA pointers, the augmentation length (a
ULEB128 at +16) is at least 4 and 4 bytes after it lie in the record: the LSDA pointer there,
its address `l` (as for the code address), becomes `l - l'`, with `l'` the last FDE's `l` (0
before the first). After the walk, each table entry's code and FDE offsets become their
differences from the previous entry's (the first's from 0). Back: the table first, by summing,
then the walk with it. The section headers, the names and `.eh_frame_hdr`'s first 12 bytes
stay, so the result finds the same tables. Undone as a whole: the unwind tables, then the
relocation tables.

**Filter 12 (Mach-O unwind tables)**: in a thin 64-bit Mach-O image (`CF FA ED FE`, CPU type
`0x01000007`, x86-64, or `0x0100000C`, ARM64), the load commands (`ncmds` u32 at 16, at most
4096 read; from offset 32 to `32 + sizeofcmds`, u32 at 20, which must lie in the file; a
command shorter than 8 bytes or ending past them ends the walk) give, through `LC_SEGMENT_64`
commands (0x19, at least 72 bytes): the base address `B`, `vmaddr` (u64 at +24) of the first
segment named `__TEXT` (16 bytes at +8, NUL-padded), and, among each command's sections
(count u32 at +64, at most `(cmdsize - 72) / 80`, 80 bytes each from +72), the first of
segment `__TEXT` (16 bytes at +16) named `__unwind_info` and the first named `__eh_frame` (16
bytes at +0): `addr` u64 at +32, file range from `offset` (u32 at +48) over `size` (u64 at
+40). Each of the two found must lie within the file at or after the load commands (and every
field read must lie in the file), a `__unwind_info` and `B` are needed, else the image stays
as it is; an `__eh_frame` overlapping `__unwind_info` is left out.

`__unwind_info` (offsets from its start, u32 fields): if its version (at 0) is 1 and its
first-level index (offset at 20, count `c` at 24, 12-byte entries: function offset, page
offset, LSDA index offset) starts at or after 28 and ends within the section, the index is
rewritten; further, the *layout* is taken from the index as it is unfiltered: the common
encodings (offset at 4, count at 8, u32 each); for each entry but the last with a nonzero page
offset `g`, a page of kind `u32 at g`: kind 3 (compressed: u16 entry offset, count, encodings
offset, count at `g + 4` to `g + 10`; header 12 bytes, u32 entries, u32 encodings from `g +` the
offsets), kind 2 (regular: u16 entry offset and count at `g + 4`, `g + 6`; header 8 bytes,
8-byte entries of function offset and encoding), any other kind its 4 bytes only; the LSDA
index from the first entry's LSDA offset `a` to the last entry's `b`, `(b - a) / 8` (0 if
`b < a`) entries of function and LSDA offset. These ranges, the 28-byte header and the index
must all lie in the section, empty ones too (one starting past its end leaves the layout
unused, as do offsets past the address space), without overlapping (empty ones aside), else the
layout is unused. An encoding *names an FDE* if `(e & 0x0F000000)` is `0x04000000` (x86-64) or
`0x03000000` (ARM64); the FDE's offset in `__eh_frame` is its low 24 bits. The *functions*,
read from the unfiltered section with the layout, are each page's entries in index order
(compressed: address `B +` the entry's function offset `+` its low 24 bits, encoding the
common encoding of its top 8 bits if there are that many, else the page's encoding at that
index minus the common count; regular: `B +` its function offset, its encoding), then the
address `B +` the last index entry's function offset with encoding 0.

Forward: first `__eh_frame`, as filter 11's walk with encoding `10` in place of `1B` (code and
LSDA pointers 8 bytes; the code length 8 bytes at +16, the augmentation length at +24; FDEs of
at least 24 bytes; an LSDA augmentation of at least 8 bytes), 64-bit wrapping arithmetic,
addresses from the section's `addr`, and in place of the table's entries the functions whose
encoding names an FDE: each FDE the first such function (in function order) naming it
matches; its code address becomes the difference from that function's address, its code
length the next function's address minus the code address minus the length. Then
`__unwind_info`, with the layout: in the common encodings, then per page the page's
encodings (compressed) or each entry's encoding (regular), each encoding naming an FDE gets
its low 24 bits as their difference from the previous such encoding's (modulo 2^24, the
first from 0; the top 8 bits stay); per page, the entries' function offsets (compressed:
their low 24 bits, modulo 2^24) become their difference from the previous entry's in the
page (the first from 0); the LSDA index's function and LSDA offsets become their differences
from the previous entry's. Last, the first-level index's three offsets become their
differences from the previous entry's (the first's from 0), with or without the layout.
Back: the index first, then the rest of `__unwind_info` with the layout read from it, then
`__eh_frame` with the functions read from the restored section. The load commands and
`__unwind_info`'s header stay.

**Filter 13 (PE unwind data)**: forward, the unwind data (below), then filter 7; back,
filter 7, then the unwind data. In an image filter 2 applies to (its exception table as
there), with the section table as for filter 2, an address range of `len` bytes at RVA `r`
lies in the file at `PointerToRawData + r - VirtualAddress` of the first section without
`IMAGE_SCN_MEM_EXECUTE` whose `VirtualAddress <= r < VirtualAddress + SizeOfRawData` (the raw
size cut to the file), if all of it lies in that section's raw data and ends no later than
the exception table; else it is *not found*. The *fixed ranges* are the headers (offset 0 to
the end of the section table), the exception table and the base relocation directory (as
for filter 7, if any). Two ranges *overlap* if both are non-empty and they share a byte.

*Records*: the exception table's entries' unwind RVAs (u32 at +8), distinct, in increasing
order, each with the start (u32 at +0) of the first entry naming it; at its 4 bytes found at
offset `o`: flags `b[o] >> 3`, code count `n = b[o + 2]`, `q = o + 4 + 2 * ((n + 1) & ~1)`, and
`x` = 8 bytes (handler RVA, handler data word) if `flags & 3`, else 12 (a chained entry) if
`flags & 4`, else 0; the record is kept if its `q - o + x` bytes from its RVA are found. Its
*piece* is `o .. q + x`. *FuncInfo candidates*: for each kept record with `x = 8`, in order,
the data word `w` (u32 at `q + 4`) if its 40 bytes are found (at `f`); the *headers* are their
ranges `f .. f + 40`, each distinct once. A candidate is *rewritten* if `w` is greater than
every earlier candidate's word and the u32 at `f` is `0x19930520`, `0x19930521` or
`0x19930522` (a `__CxxFrameHandler3` FuncInfo), with the record's start `s`.

*Relative coding* of a u32 `v` against `t` (a reference that is 0 or an address): 0 stays 0,
`v = t` becomes `0 - t`, any other `v` becomes `v - t`; back: 0 stays 0, `0 - t` becomes
`t`, any other `c` becomes `c + t` (32-bit wrapping).

*A rewritten FuncInfo* at `f` with word `w` and start `s`, if its header overlaps no record
piece, no header but itself and no fixed range: its three map offsets at `f + 8`, `f + 16`,
`f + 24` are coded relative to `w`; with them as they are unfiltered, its *maps* are the
unwind map (`u32 at f + 4` entries of 8 bytes at the offset at `f + 8`, the field at +4: the
action), the IP-to-state map (`u32 at f + 20` entries of 8 bytes at `f + 24`, the field at
+0: the IP) and the try-block map (`u32 at f + 12` entries of 20 bytes at `f + 16`, no field);
each count above 65536 counts as 65536, and a map not found is left out. For the first 16
entries of the try-block map (if found), the handler array of `u32 at +12` entries of 20
bytes at the offset at +16 (the field at +12: the handler's address), if found. If the
maps, the handler arrays and the header lie apart from each other and from the fixed
ranges, and none overlaps a record piece or a header, every field of every entry of the
unwind map, the IP-to-state map and the handler arrays is coded relative to `s`.

*Record words*: for each kept record with `x > 0` whose piece overlaps no other record piece
(one equal to it counts as overlapping) and no fixed range, in order, its `x / 4` words after
`q` become their difference from the same word of the last such record with the same `x`
(the handler RVA and the data word, or the chained entry's three words; the first's from 0).

Forward: the rewritten FuncInfos in order (each: the maps' fields from the offsets as they
are, then the offsets), then the record words. Back: the record words first (by summing),
then the FuncInfos found with the restored words, in the opposite order (each: the offsets,
then the maps' fields through them).

**Filter 16 (Go function table)**, Go 1.20 and later: the table is found through the
`pcHeader` at the offset the delta gives for that side (the encoder writes the first one in
the file at an offset that is a multiple of 8): the bytes `F1 FF FF FF 00 00`, a byte 1, 2 or
4 (the instruction size quantum) and a byte 8 (pointer size), then u64 fields: function count
`nfunc` (at +8, not 0) and, at +32 to +64, the offsets of the function name, compile unit,
file, pc and function tables, rising (each at least the one before), the first at least 72;
the function table (at header + the last of them) of `nfunc + 1` entries of 8 bytes must end
within the file. If the header there fails any of these, the filter leaves that side as it is.
Entries: u32 code offset, u32 record offset (from the table's start). Forward, the records
first, through the entries as they are: for each of the first `nfunc` entries in order, the
record at the table's start + its record offset, if it starts at or after the end of the last
record rewritten (the first: of the table) and 40 bytes from there lie in the file (else it
stays, and is skipped), has six u32 fields, at +0 (code offset), +4 (name offset), +16, +20,
+24 (pc-table offsets: pcsp, pcfile, pcln) and +36 (first line), each replaced by its
difference from the same field of the last record rewritten (wrapping; the first one's from
0); the record ends 40 bytes on. Then the entries: the code and the record offset of each of
the `nfunc + 1` become their difference from the entry before's (the first's from 0). Undone
in the reverse order: the entries by summing, then the records through them. The header stays,
so the result finds the same table. With filter 1, 6, 7 or 11 (filter 16 plus its number): forward
this filter first, then the other; undone the other first.

**Filter 8 (page hashes)**: `0x20`, varint 8, varint `count` (at most 64), then per table four
varints: `start`, `limit` (not 0), `gap` and `page_log` (12 to 16), then the inner delta: any delta
of this format against the same base except another filter 8 one (its first bytes `0x20` and varint
8 are refused) or another the grammar of layers inside layers refuses. Decoding: decode the inner
delta; in its result, table `k` has `n = ceil(limit / 2^page_log)` slots of 32 bytes from `slots =
start + limit + gap`, and slot `i` becomes the SHA-256 of the bytes from `start + i * 2^page_log` to
the next page or to `start + limit`, whichever comes first. The data hashed and the slots of all
tables must lie within the result and apart from each other (no two of the `2 * count` ranges
overlap), so no slot depends on another and the work is bounded by the result's size; else the delta
is corrupt. The pages are independent: a decoder may hash them on several threads. The encoder
writes it for the code directories of a thin or universal Mach-O image's `LC_CODE_SIGNATURE` (load
command 0x1d: u32 data offset and size; the embedded signature, big-endian: magic `FA DE 0C C0`,
length, count, then `count` (type, offset) pairs; a code directory: magic `FA DE 0C 02`, at +16 the
hash offset, +28 the number of code slots, +32 the code limit (+56 a u64 one from version 0x20300,
if not 0), +36 hash size 32, +37 hash type 2 (SHA-256), +39 the page size's log; no scatter vector)
whose slots all hold the hashes of their pages, with those slots zeroed in the new data it codes:
`start` is the slice's offset (0 for a thin image), `slots` the directory's offset in the file plus
its hash offset. Levels 0-2 do not write it; level 3 where `size * (1 + (s - 1) / 20)` is smaller
than the delta with the hashes, `s` the modelled slowdown of hashing (about 12 cycles a byte on one
core); levels 4-6 always.

**Filter 14 (call-site tables)**: `0x20`, varint 14, varint `len`, `len` bytes: the rows' delta,
then the inner delta: any delta of this format against the same base except a filter 8 or 14 one or
another the grammar of layers inside layers refuses. It may stand inside filter 8 (whose hashes are
of the final data), never around it. The rows' delta is a core delta (its first byte's low bit set,
or low bits `10`) against the rows of all the base's call-site tables (below); it gives varint
`count`, `count` varints (each the gap from the index after the previous one, the first from 0: the
indices, rising, of the tables taken among the result's call-site tables), then the taken tables'
rows. Decoding: decode the inner delta; list the call-site tables of the result and of the base;
decode the rows' delta against the base's rows (at most 10 + the sum over the result's tables of 4
times their length plus 10 bytes); write the rows into the taken tables in order, each filled
exactly to its end, the rows ending with the last. Else the delta is corrupt.

*Call-site tables* of a little-endian ELF64 file (`7F 45 4C 46 02 01`, section headers and their
names as for filter 11): the first sections named `.eh_frame` and `.gcc_except_table`, each with
data in the file, starting at or after 0x40, apart from each other, the section header table
and the names' range; addresses are their `sh_addr`'s low 32 bits. `.eh_frame` is walked as for
filter 11 (records from its start to a length of 0, `FFFFFFFF`, below 4 or past the section; a
CIE id of 0 marks a CIE, else the CIE is at the id field's offset minus the id, and must be one
read before). A CIE's augmentation (version 1 or 3, a string starting `z`; code and data
alignment, return register (a byte for version 1, else ULEB128), the augmentation length, then a
byte for each of `R` and `L` and the encoding and pointer for `P` (2, 4 or 8 bytes by its low
nibble, ULEB128 for 1 or 9), `S` and `B` with no data, reading stopping at any other letter)
must give `R` and `L` encodings of PC-relative (0x10) or absolute (0x00) application and 4-byte
(low nibble 3 or B) or 8-byte (0, 4 or C) form; no `R` is encoding 0. An FDE of such a CIE has
its code address and range in `R`'s width each after its CIE pointer, then the ULEB128
augmentation length (at least the LSDA pointer's width, the pointer within the record) and the
LSDA pointer; the LSDA's address is the low 32 bits of the pointer, plus the field's address if
PC-relative, and it lies at that minus the section's address in `.gcc_except_table` (if below the
section's size). LSDAs are taken in file order, each once (the same offset named twice is one);
an LSDA starting before the end of the last table taken is skipped. An LSDA: byte `FF` (no
landing-pad base), a type-table encoding byte (unless `FF`, followed by a ULEB128 offset), byte
`01` (ULEB128 call sites), the table's length as ULEB128 (up to 5 bytes, bits past 32 dropped),
then the table, which must end within the section. Its rows are four ULEB128 numbers: start,
length, landing pad, action, each below 2^32.

*Rows*, 16 bytes each, four u32: the start minus the end (start + length) of the row before in
the same table (the first: minus 0), the length, the landing pad coded against the last nonzero
landing pad `p` of the table (0 at its start): 0 for 0, `-p` (mod 2^32) for `p`, else the
difference; the action. Undone: start = the end before + the first; a landing pad of 0 for 0,
`p` for `-p`, else `p` + the value. The base's rows are those of each of its tables that is
whole rows of numbers in ULEB128's shortest form (others give none). Written back, each number
takes that form; encoders take only tables whose numbers are in it, that appear nowhere among
the base's tables byte for byte, from the default level on (the rows' delta at the default
level, above it at level 5 or the level if higher), and above the default level keep the layer
only where it is smaller than the delta without it.

*Call-site tables* of a thin 64-bit Mach-O image (`CF FA ED FE`, x86-64 or ARM64; `__TEXT`, its
address, `__unwind_info` and `__eh_frame` as filter 12 finds them, and likewise the first
`__TEXT,__gcc_except_tab` section, apart from `__unwind_info` and `__eh_frame`): LSDAs named by
`__unwind_info`'s LSDA index (version 1; the first-level index at the header's u32 at +20, its
count at +24, 12-byte entries; the index runs from the first entry's LSDA-index offset (u32 at +8)
to the last entry's, 8-byte entries whose second u32 is the LSDA's offset from `__TEXT`'s address)
and by `__eh_frame`'s FDEs as in ELF files, at their address (low 32 bits) minus the section's in
`__gcc_except_tab`; then taken and read as in ELF files.

**Filter 3's rewriting (DEX; retired as a filter, part of filter 10)** changes only the base: both sides rewrite the base's references into the
new file's numbering, given maps, and the inner delta is of the new file against that base;
nothing is undone after decoding. A DEX file starts with `dex\n`, three ASCII digits and a 0
byte, and is at least 0x70 bytes long. Its ID tables, as (count, offset) u32 pairs from
0x38: strings (4-byte entries: data offset), types (4: string index), protos (12: shorty
string, return type, parameter type list offset), fields (8: u16 class type, u16 type, u32
name string), methods (8: u16 class type, u16 proto, u32 name string), then class
definitions (count and offset at 0x60, 32-byte entries); every table must lie within the
file.
- Maps: a varint length in bytes, then for strings, types, protos, fields and methods in
  turn: a varint count of runs, then per run a varint length and a varint value: 0 for
  entries with no counterpart, else the shift (new index minus base index) zigzagged, plus
  one. The runs of a table cover exactly its base count; the bytes must be used up.
- Rewriting (a reference whose map entry is set is replaced by it; a 16-bit field keeps its
  old value if the new one does not fit): type entries' string; proto entries' shorty
  (string) and return type; field entries' class and type (types, 16-bit) and name
  (string); method entries' class (type) and proto (16-bit) and name (string); class
  definitions' class (u32 at +0) and superclass (at +8, unless `0xffffffff`) types and
  source file string (at +16, unless `0xffffffff`); every type list (u32 count, then u16
  types) named by a proto (+8) or a class definition's interfaces (+12), once each; and in
  every code item named by the class data of a class definition (u32 at +24, if not 0:
  ULEB128 counts of static fields, instance fields, direct and virtual methods; two ULEB128
  per field; three per method, the third the code offset, if not 0), once each, the
  instructions: code units from the item's offset + 16, `insns_size` (u32 at + 12) of them
  within the file, walked by opcode size (opcode `0` with a high byte 1, 2 or 3 is a switch
  or array payload: `size * 2 + 4`, `size * 4 + 2` or `(count * width + 1) / 2 + 4` units),
  rewriting the operand in code unit 1 of: `const-string` (strings), `const-string/jumbo`
  (strings, 32 bits), `const-class`, `check-cast`, `instance-of`, `new-instance`,
  `new-array`, `filled-new-array(/range)` (types), `iget`..`sput-short` 0x52..0x6d
  (fields), `invoke-*` 0x6e..0x72, 0x74..0x78, 0xfa, 0xfb (methods), `const-method-type`
  (protos). Malformed parts are left as they are.
- The encoder matches entries by content: strings by their bytes, types by their string,
  protos by return and parameter types, fields by class, type and name, methods by class,
  proto and name (the first new entry with the key).

**Filter 9's rewriting (DEX with values; retired as a filter, part of filter 10)**: as filter 3's, and after its rewriting the sections the map list
names (its offset a u32 at 0x34: a u32 count, then 12-byte entries of a u16 type, two unused
bytes, a u32 count and a u32 offset; at most 64 entries read) are walked, each from its offset,
its items one after another, reading the base and rewriting the copy:
- method handles (type 0x0008, 8-byte items): the u16 at +4, a field if the u16 at +0 is at
  most 3, else a method;
- annotation items (0x2004): a visibility byte, then an encoded annotation;
- encoded array items (0x2005): an encoded array;
- annotation directories (0x2006, each from the next multiple of 4): u32 class annotations,
  u32 field count, u32 method count, u32 parameter count, then per field, method and parameter
  annotation 8 bytes whose first u32 is a field (fields) or method index.
An encoded annotation is a ULEB128 type, a ULEB128 count, then per element a ULEB128 name
(string) and an encoded value; an encoded array a ULEB128 count and that many values. An
encoded value is a byte (type in its low 5 bits, `a` in its high 3), then for an array (0x1c)
an encoded array and for an annotation (0x1d) an encoded annotation (8 levels deep at most;
deeper ones end the section), nothing for null (0x1e) and boolean (0x1f), and `a + 1` bytes
for the others: little-endian proto (0x15), string (0x17), type (0x18), field (0x19, 0x1b) or
method (0x1a) indices, or numbers and method handles (0x00, 0x02-0x04, 0x06, 0x10, 0x11, 0x16).
Any other type, or an item reaching past the file, ends its section. An index in an encoded
value is replaced if the new one needs exactly `a + 1` bytes, a ULEB128 one if the new one has
as many bytes, a fixed one if the new one fits.

**Filter 10 (DEX with offsets)**: as filter 9's rewriting; the maps' bytes go on after the five tables
with the offset map: a varint count of runs, then per run a varint gap (its start minus the
previous run's start; the first's is its start) and a varint `z`, the zigzagged difference of
its shift from the previous run's (the first's from 0): the shift is the previous one plus
`(z >> 1) ^ -(z & 1)`, modulo 2^32. Starts must stay below 2^32, `z` must fit 32 bits, and the
bytes must be used up. An offset `o` moves to `o` plus the shift of the last run whose start
is at most `o`, modulo 2^32, and stays if no run starts at or below it. After filter 9's
rewriting, every non-zero u32 offset among these is replaced by where it moves (all read in
the base):
- string ID entries (string data);
- proto entries' parameter list (+8);
- class definitions' interfaces (+12), annotations directory (+20), class data (+24) and
  static values (+28);
- code items' debug info (+8), each code item named by class data once;
- in the class data of each class definition, every method's code offset (a ULEB128, not 0)
  if its new value takes exactly as many bytes;
- in the sections filter 9 walks: annotation directories' class annotations (+0) and each
  field, method and parameter annotation's offset (the second u32 of its 8 bytes); and two
  more section types, walked as filter 9 walks its own: annotation sets (0x1003) and
  annotation set lists (0x1002), each item from the next multiple of 4, a u32 count and that
  many u32 offsets, all replaced (an item reaching past the file ends its section).
The encoder pairs the items of both files through the matched entries (strings by their
index maps; protos; class definitions by their class; within those, methods by index for
code items and debug info, annotation directory entries by field or method, and annotation
sets and set lists, entry by entry where they are as long), keeps for each base offset the
new offset paired with it most often (the smallest of a tie: d8 shares one debug info item
among many code items), and starts a run at each base offset, in increasing order, whose shift
differs from the run before.

**Filter 4 (DEX in containers; retired, refused: the layout filter 5 extends)**: `0x20`, varint 4, varint `count`, then per remapped base
stream a varint gap (its index among the base's deflate streams, as the container layer
finds them, minus the previous one's index plus one; the first's is its index), a varint
length and that many bytes of maps (as for filter 3, read against that stream's plain
text, which must be a DEX file); then a container delta (from its `0x10` byte on). Decoding:
build the expanded base, rewrite each listed stream's plain text in place as filter 3
rewrites a base (its length stays), and decode the container delta against that expanded
base. The encoder pairs each expanded new stream that is a DEX file with a base DEX stream,
the largest new ones first, each taking the unpaired base one closest in size, and lists
the pairs whose maps are not all identity.

**Filter 5 (DEX and Java classes in containers)**: as filter 4, with one byte after each gap
naming the kind of maps: 1 Java class, 3 DEX rewritten as filter 10, its maps as filter 10's.
Kinds 0 (DEX: filter 3's maps and rewriting) and 2 (DEX rewritten as filter 9, without an
offset map) are retired (2026-11-19): decoders refuse them as an unsupported version (as other
kinds, kept for later versions), encoders have written only 3 for DEX since 2026-11-06, and the
numbers are not reused. M15's APK/AAR deltas with DEX
maps no longer decode. The
container delta starts with `0x40` (`0x10` and `0x30` are retired). Encoders write filter 5;
filter 4 is retired.

*Java class maps* (`jclass.rs`), read against the base stream's plain text, which must be a
class file (`ca fe ba be`): a varint count of runs, then per run a varint length and a varint
value, covering the constant pool's entries 1..count−1 (long and double take two slots). The
value is 0 for an entry without a counterpart, else the zigzagged shift (new index minus base
index) plus one. Rewriting a base class keeps its length. Every constant-pool index whose entry
has a counterpart is replaced by the new index (an `ldc` operand only if the new index fits in
8 bits):
- in the pool's own references;
- in the class header (this, super, interfaces);
- in the names and descriptors of fields and methods;
- in bytecode operands (ldc, ldc_w, ldc2_w, field and method instructions, invokeinterface,
  invokedynamic, new, anewarray, checkcast, instanceof, multianewarray);
- in these attributes: ConstantValue, Code, StackMapTable, Exceptions, InnerClasses,
  EnclosingMethod, Signature, SourceFile, LocalVariableTable, LocalVariableTypeTable, the
  Runtime(In)Visible(Parameter|Type)Annotations, AnnotationDefault, BootstrapMethods,
  MethodParameters, NestHost, NestMembers, PermittedSubclasses, Record, ModulePackages and
  ModuleMainClass, including their nested attributes (annotation values to a fixed depth).

Unknown attributes, and anything malformed, stay as they are.

Pairing: class entries pair by zip entry name (the name in each local header), and DEX streams
as in filter 4. Entries are matched by content: UTF-8 strings by bytes, numbers by value, and the
other kinds by their tag and the contents of the entries they name.


**Filter 2's rewriting (`.pdata`; retired as a filter, part of filter 7)**, for data that is an x86-64 PE32+ image (`MZ`, the PE header at the
u32 at 0x3c reads `PE\0\0` with machine `0x8664`, the optional header magic `0x20b`, and
at least 4 data directories, the count a u32 at optional header + 108): the exception
table is data directory 3 (RVA and size, u32 at optional header + 136 and + 140). Its file
range: the first section (40-byte entries after the optional header, whose size is the u16
at PE header + 20; section count the u16 at PE header + 6) whose virtual address (u32 at
+12) is at most the RVA and whose `max(virtual size (+8), raw size (+16))` exceeds the
difference, at raw offset (+20) plus the difference; it ends at the size, the section's
raw end or the data's end, whichever comes first, cut to whole 12-byte entries, and starts
no earlier than the end of the section table. Each entry is three u32 (start, end, unwind
data); forward, with `e` and `u` the previous entry's end and unwind (0 before the
first): start becomes `start - e`, end becomes `end - start`, unwind becomes `unwind - u`
(32-bit wrapping). Back reverses this in order.

**Filter 1 (ARM64)**, for data that is an ARM64 image: its code ranges are the executable
segments, each starting no earlier than the end of the headers:
- ELF: program headers at `e_phoff` (u64 at 0x20), `e_phnum` (u16 at 0x38) entries of
  `e_phentsize` (u16 at 0x36) bytes; segments of type 1 (`PT_LOAD`) with flag bit 0
  (`PF_X`): file range `p_offset` (u64 at +8), length `p_filesz` (u64 at +32). The headers
  end at `max(64, e_phoff + e_phnum * e_phentsize)`.
- Mach-O: `ncmds` (u32 at 16) load commands of `sizeofcmds` (u32 at 20) bytes from offset
  32 (at most 4096 commands, stopping at one shorter than 8 bytes); `LC_SEGMENT_64` (0x19)
  commands with bit 2 of `initprot` (u32 at +60): file range `fileoff` (u64 at +40), length
  `filesize` (u64 at +48). The headers end at `32 + sizeofcmds`.
Ranges are clipped to the data; within each, every 4-byte little-endian word at a file
offset `pc` that is a multiple of 4 (with the whole word in the range): a BL (`v >> 26 =
0x25`) gets `imm26 + (pc >> 2)` (forward) or `imm26 - (pc >> 2)` (back), modulo `2^26`; an
ADRP (`v & 0x9f000000 = 0x90000000`) gets its 21-bit page field (low 2 bits at 29..31,
high 19 at 5..24) plus or minus `pc >> 12`, modulo `2^21`. Other bits are kept, so the
headers and the code ranges read the same before and after.

### Version 2: xz streams (`0x30`)

As version 1, with these differences:

- **Scan.** At positions holding the xz magic `fd 37 7a 58 5a 00`, a complete xz stream (one
  stream, decoded as liblzma's stream decoder does, without concatenation) is a stream too. Its
  plain text may be up to 2 GiB, and the scan stops at 4 GiB of plain text over all streams
  instead of 1 GiB (on 32-bit targets at 2 GiB − 1). Positions where decoding fails are passed over as with deflate.
- **Manifest.** Each entry is `(gap, kind, plain, extra)`: varint, one byte, varint, varint.
  Kind 0 is deflate, and `extra` bytes of preflate corrections follow as before. Kind 1 is xz,
  and the `extra` bytes are the parameters: a preset byte (bits 0–6 the preset 0–9, bit 7
  *extreme*), the integrity check ID of the xz format (0 none, 1 CRC32, 4 CRC64, 10 SHA-256),
  and a varint block size.
- **Rebuilding an xz stream.** With block size 0, the bytes liblzma's easy encoder writes at
  the preset and check. Otherwise, those of liblzma's multithreaded stream encoder at the
  preset, check and block size (they don't depend on the thread count). This is liblzma
  5.8.x's output; ndelta's own `ndelta-xz` crate writes it byte for byte (tested and fuzzed
  against liblzma 5.8 as bundled by the `liblzma-sys` crate 0.4.9). The parameters name no
  liblzma release, and decoders keep writing 5.8.x's output for them; were a later liblzma
  to write other bytes for some preset, its streams would take a new manifest kind (11 and up
  are free), and existing deltas would not change meaning.

Encoders wrote version 2 when some stream of either side was an xz stream, above the default
level. Version 3 (below) expands xz streams at level 6, and at levels 4 and 5 where asked
(`Options::xz_high`, `--xz-high`; level 4 is level 5's parse once). The encoder finds the parameters by trying the presets on a 2.5 MiB prefix (the block
size comes from the stream's index), then verifies a full rebuild where the preset's dictionary size is the one the stream's block header names (another never rebuilds it).

### Version 3: a scan named by flags (`0x40`)

**Manifest kinds** (normative; the sections below define each, some by the layouts of retired
kinds):

| kind | stream | scan flag needed | `extra` |
|---|---|---|---|
| 0, 2 | retired (preflate's corrections): unsupported version | | |
| 1 | xz | none | preset, check, block size |
| 3 | deflate | bit 3 | zlib recipe |
| 4 | PNG (`IDAT` chunks) | bit 3 | chunk sizes, zlib header, zlib recipe |
| 5 | deflate | bit 4 | corrections (version 1) |
| 6 | PNG | bit 4 | chunk sizes, zlib header, corrections (version 1) |
| 7 | deflate | bit 5 | base stream index, corrections (version 1 or 2) |
| 8 | PNG | bit 5 | base stream index, chunk sizes, zlib header, corrections (version 1 or 2) |
| 9 | zstd frame | bit 6 | level, libzstd release |
| 10 | deflate | bit 3 | base stream index, zlib settings, exceptions |
| 11 and up | kept for later versions: unsupported version | | |

The scan flags say which streams of the base the decoder expands (bits 0, 1, 2, 6, with bits 7
and 8 changing how) and which manifest kinds a delta may use (bits 3 to 6); a kind its flag does
not allow is corrupt. A stream of the new data needs no scan flag of its kind: an xz stream (kind 1)
with none, a PNG stream (kinds 4, 6, 8) without bit 2.

`0x40`, a varint of flags, a varint `new_len`, a varint `count`, then `count` manifest entries
(a varint `gap`, a kind byte, a varint `plain`, a varint `extra`: the length of the entry's extra
bytes), then, with bit 8, the skip list (below), then the inner delta, to the end of the delta.
The extra bytes are not in the header: as in version 1, the inner delta rebuilds the *expanded
new data*, which is, for each entry in order, `gap` bytes as they are and `plain` bytes of plain
text; then the rest of the new data as it is; then every entry's extra bytes, concatenated in
manifest order (`extra` bytes each; a plain text reaching into them is corrupt).
Bit 0 (1) adds xz streams to the scan, as in version 2. Bit 1 (2) adds the zlib streams of
PDFs: at a position holding `stream`, then an optional `\r`, then `\n`, then a zlib header (CMF
with method 8 and window bits ≤ 7, `(CMF·256 + FLG) mod 31 = 0`, no preset dictionary), the raw
deflate data starts after the header. It is a deflate stream as in version 1, with the same
limits, and its Adler-32 trailer stays as it is. Bit 2 (4) adds the zlib streams of PNG
images: at a position `i` holding `IDAT`, the chunks from `i − 4` on while their type is
`IDAT` (each a big-endian 32-bit length, the type, the data and a CRC, all within the data),
whose data joined is a zlib header as above, a complete raw deflate stream and 4 more bytes.
The stream spans the chunks (from the first one's length to the last one's CRC); its plain
text is the deflate stream's, with the deflate limits. Otherwise the scan goes on at `i + 1`.
Bit 3 (8) allows manifest kinds 3, 4 and 10, bit 4 (16) kinds 5 and 6, bit 5 (32) kinds 7 and 8
(below); they do not change the scan. Bit 6 (64) adds zstd frames to the scan and allows
manifest kind 9 (below). Bit 7 (128) raises the deflate limits to 4 GiB of plain text over
all (64-bit decoders; others keep the version 1 limits); a zip entry's stream (at `PK 03 04`)
may then have as much plain text as its local header states (the 32-bit size, or the ZIP64
extra field's when that is `0xffffffff`), at most 4 GiB, and other streams 256 MiB as before.
Encoders set it for a stream's archive entries (segmented layout). Bit 8 (256) adds a skip
list: base streams the scan of the base (not of the new data) passes over without inflating
them. It names them among the base's *candidates*: the positions where the scan would try a
stream and its tests before inflating pass, numbered 0 to `n - 1` in order of position. They
are `1f 8b 08` at least 18 bytes before the base's end, with flag bits 5-7 clear and a gzip
header (as in version 1) that ends before the base does; `PK 03 04` at least 30 bytes before
the base's end, with method 8 and a local header that ends before the base does; with bit 0
the xz magic; with bit 6 the zstd magic; with bit 1 `stream`, an optional `\r`, `\n` and a
zlib header; with bit 2 `IDAT` followed by a zlib header (the first two bytes of that chunk's
data). Listing them takes no inflating. After the manifest comes a varint `(count << 1) | form`, then `count`
varints:

- form 0, the kept candidates: the first one's index, then each next one's index less the
  previous one's, less 1; every other candidate is skipped.
- form 1, runs: the lengths of runs of candidates, alternately kept and skipped, starting with
  kept; the first run may be empty, the others are not. The candidates after the runs
  written take the mark the next run would have.

A kept index of `n` or more, runs adding up to more than `n`, or an empty run after the first
are invalid. The scan of the base (not of the new data) tries a stream only at its kept
candidates. A position that is not a candidate never starts a stream (its tests come before
any inflating), so the skipped streams are neither inflated nor in the expanded base, and
stream indexes (filters 4 and 5, kinds 7, 8 and 10) count the streams found. (A decoder may pass
over each run of skipped candidates as one range of the base, up to the next kept candidate,
and need not list the candidates after the one past the last the list names.)

Encoders skip base streams the new data holds byte for byte, never one a changed stream takes
as its counterpart, and only where the scan's plain text limits did not bind, so that it finds
the same streams elsewhere. A candidate inside a skipped stream is skipped. A candidate whose
mark changes no stream found (the scan tries it and finds none, or it is inside a stream the
scan takes) takes whichever mark codes shorter, and encoders write the form with fewer bytes
(form 0 on a tie). Level 2 writes a skip list where its rule weighs the decoding time saved
above the list's bytes, level 3 wherever there are such streams.
Other bits are kept for later versions. Encoders write version 3 whatever the flags (versions 1
and 2 are retired). Manifest kinds 11 and up are kept for later versions too.

**zstd frames (bit 6).** At a position holding `28 B5 2F FD`, a zstd frame (RFC 8878, no
dictionary, window at most 2 GiB) that decodes completely within the plain-text limits (at
most 2 GiB per frame, 4 GiB over all streams, as with xz) is a stream: its plain text is the
frame's content, and the scan goes on after it; otherwise at `i + 1`. Kind 9 is such a frame
rebuilt by compressing its plain text again; its `extra` is 2 bytes, the level (3, 4 or 16–21)
and the libzstd release (0: 1.5.7, 1: 1.5.6; others kept for later versions), all bytes used.
Each release's frames stay rebuilt as that release writes them; a later release that writes
other bytes takes the next number, and existing deltas keep their meaning. The decoder writes the frame the zstd
tool (`zstd -<level> -T<n>`, n ≥ 1) of that release writes reading the plain text from a pipe:
a header with a checksum and no content size (content size 0 for empty plain text), blocks
of libzstd's choosing at that level for an unknown source size, the XXH64 checksum's low 32
bits; `ndelta_zstd::compress_stream`, tested against libzstd's multithreaded streaming
(bundled by the `zstd-sys` crate 2.1.1), including its jobs of `1 << (windowLog + 2)` bytes
(16 MiB to 256 MiB by level) for larger plain texts. Encoders scan for zstd frames from level 2 and write kind 9 where a frame's header names a
window of one of those levels and the rebuild gives back its bytes: levels 3 and 4 (the
tool's default) from level 2, levels 16–21 (3–6 MB/s to rebuild) from level 4.

A PNG stream had manifest kind 2 in versions 1 and 2 (retired: version 3 refuses it, and its layout
is kept here because kinds 4, 6 and 8 build on it); its `extra` bytes are: a varint `(count << 1) |
uniform`, the chunk sizes (if `uniform`, one varint for all but the last, else a varint for each but
the last; then the last's), the 2 zlib header bytes, then preflate corrections of the deflate
stream. The decoder recreates the deflate stream, adds the header before it and the plain text's
Adler-32 (big-endian) after it, and cuts the result into chunks of those sizes, each with its
length, type `IDAT` and CRC-32 (of type and data, as PNG defines it). Encoders expand a PNG only
where this gives back its chunks exactly.

**zlib settings (bit 3).** Kind 3 is a deflate stream (as kind 0) whose `extra` is a zlib
recipe, kind 4 a PNG stream (as kind 2) whose header bytes are followed by a recipe instead of
preflate corrections. A recipe is 2 bytes of settings, optionally followed by pieces: a flags
byte (0 or 1: dictionary) and a varint piece size (at least 65,536), all bytes of `extra`
used. Byte 0: `level | strategy << 4` (level 0–9; strategy 0
default, 1 filtered, 2 Huffman only, 3 RLE, 4 fixed), byte 1: `(memLevel − 1) | (windowBits −
9) << 4` (memLevel 1–9, windowBits 9–15), or with low nibble 9 GNU gzip's deflate, 10 GNU
gzip's with `--rsyncable` and 11 that of earlier gzip builds (below; level 1–9, strategy 0,
windowBits 15 only), 12 Chromium's zlib and 13 its earlier variant (below; memLevel 8, any
level, strategy and windowBits); low nibbles 14 and 15 are kept for later tools, flags above 1
for later piece kinds; other values are invalid. The decoder deflates the
plain text as zlib 1.3.1's `deflateInit2(level, Z_DEFLATED, −windowBits, memLevel,
strategy)` and `deflate(Z_FINISH)` with all input and output at once write it (the raw deflate
data, no zlib header): `ndelta_deflate::zlib::deflate`, which makes zlib's decisions in each of
these settings; at level 0 a stored block of 65,535 bytes at a time, the last one marked. With
pieces, the plain text is cut into pieces of that size (the last one shorter), each deflated by
a fresh `deflateInit2` with these settings, after `deflateSetDictionary` with the 32,768 plain
bytes before it (fewer at the start) if the dictionary flag is set and it is not the first, and
`deflate(Z_SYNC_FLUSH)` (a block with what is left, if anything, then an empty stored block),
the last piece `deflate(Z_FINISH)`; the pieces' bytes are concatenated (as `LibreOffice`'s
threaded deflater writes zip entries of more than 128 KiB, with dictionaries). GNU gzip's deflate
(gzip 1.13 `-1` … `-9`, which zlib's came from) is zlib's at memLevel 9 except that the hash has
15 bits (zlib's at memLevel 8) and, at levels 3–9, a block also ends after a symbol whose count
in the block is a multiple of 4,096 when fewer than half of the block's symbols are copies and
`(8·symbols + Σ copies·(5 + extra distance bits)) / 8` (integer division) is less than half
of the plain bytes from the block's start to one past the symbol's first byte (at level 3,
which matches without laziness, to it), integer halves (gzip's `ct_tally`). With `--rsyncable`
a sync point is a position p ≥ 4,096 where the sum of the 4,096 plain bytes p − 4,095 … p is a
multiple of 4,096 (with 8,192 for each 4,096 in the earlier builds' variant), counted only from the first byte after the symbol that ended the last
synced block: the block ends after the symbol that holds the first such p (with lazy matching,
not after a literal at the last position, which only the end writes), followed by an empty
stored block unless the stream is then at a byte boundary. Chromium's zlib (as Node.js
bundles it, which writes npm's packages: 18.20 and 20 to 24 checked) is zlib's at memLevel 8 except for
the hash chains: a position's hash is `((v · 66521 + 66521) mod 2³²) >> 16` of the
little-endian 32-bit value v of its four bytes, masked to 15 bits; the last position inserted
(three bytes before the end) reads one byte past the input, the window's byte there (0 until
the window first slides, then the plain byte one window size before it); and pending positions
after a dictionary are inserted only while more than three bytes are at hand (zlib: three).
The earlier variant (Chromium's zlib before 2022: Node.js 14.21, 16.20 and 18.12 checked, on CPUs with CRC
instructions) hashes with the CRC-32C (Castagnoli, from 0, not inverted: SSE 4.2's `crc32`)
of v, of its low three bytes from level 6 on, to 15 bits; a slide moves the whole upper half of
the window (zlib: only the bytes read), and pending positions after a dictionary are never
inserted. Encoders write
kinds 3 and 4 wherever some recipe rebuilds the stream exactly, kinds 5 and 6 elsewhere.

**zlib's settings following a base stream (bit 3).** Kind 10 is a deflate stream (as kind 0)
whose `extra` is a varint, the index of a deflate stream among the base's (as the scan finds
them, from 0; not a PNG's), the 2 bytes of zlib settings (as kind 3's, lazy matching only:
level 4–9, strategy default, filtered or fixed), a varint count of exceptions and that many
varints, each the gap from the exception before (the first from 0): plain positions in
increasing order, all bytes used. The decoder inflates the base stream again with its tokens
(a stored block counts as a token none follows) and rebuilds the stream from its tokens and
the stream's plain text P: the tokens zlib's deflate makes with these settings, found as
`ndelta_deflate::zlib::deflate_following` finds them, then blocks as for kind 3 from the
tokens alone (where each ends, and whether stored, as one deflate decides them). Finding the
tokens: P is cut into pieces of `max(2^18, ⌈|P| / 64⌉)` bytes (one if shorter), each parsed on
its own from a fresh start at its first byte k (zlib's lazy matching with the 32,768 bytes
before as its window and every position of them in the hash chains, as one deflate of all of
P holds them there; its own end is the first step at or after the next piece's start). A
parse, at a step that starts right after a copy (or at its start), having made at least 128
tokens since it started (or last found a base token), looks up the base token whose start q is keyed (as
kind 7's table, with `b = clamp(log2 of the next power of two of ⌊base tokens / 2⌋, 10, 24)`,
entering in order the tokens that start right after a copy, at index 128 or more, a later
one replacing an earlier) by the 8 plain bytes before and the 8 from its position p; it
joins if the 16 bytes around q are those around p, none of the 128 base tokens before is a
stored block, and they equal its last 128 tokens. Joined, it takes base tokens from q's on
while: the token is not a stored block and starts before the piece's end; P from p on is the
base's text from q on as far as the token's last byte plus 262; a copy's source starts at or
after a = p − (the number of bytes before p equal to those before q, up to 32,768), or else
is the same bytes as the base's source at the same distance; and the token's position is not
the next exception of this piece. It then keeps those up to the last copy taken (dropping the
literals after it), goes on from there (deflating, with the window of P there; strings of the
skipped text all in the hash chains), and tries no join before: one past the exception, if
one stopped it; else the first byte that differs, if the text did; else where it stopped.
Pieces are joined in order: the parse coming from the one before runs on step by step from
its end (deflating) until a step that starts right after a copy, within 65,536 bytes of the
next piece's start, is at a position where that piece's tokens end with a copy (or at its
start): the piece's tokens from there on are taken, and its parse goes on; with no such step,
the parse from before runs through the piece to its end. At the end of P a literal waiting is
written. A piece's exceptions are those within its bytes; every exception must be met, or the
delta is corrupt. Encoders find the exceptions from the stream's own tokens (a base token not
the stream's at that position stops there), where the stream's settings are the base's, and
write kind 10 where it gives the stream back at levels 2–4, at levels 5 and 6 only where it
needs no exceptions; level 2 then charges the decoder's work as the plain bytes deflated plus
an eighth of the stream's.

**Corrections (bit 4).** Kind 5 is a deflate stream (as kind 0) whose `extra` are corrections
of `ndelta_deflate::correct`, kind 6 a PNG stream (as kind 2) whose header bytes are followed
by them. Corrections rebuild any deflate stream (one complete stream, all its bits) from its
plain text, given as `rebuild(plain, corrections)`; the encoder checks that they do. They are a
version byte (1), the predictor's settings (a byte: zlib's level 1–9 whose good, lazy and
nice lengths and chain length they are, or 0 and those four as little-endian 16-bit values,
nice 3–258, lazy and good at most 258, chain 1–8192; a flags byte: bit 0 TOO_FAR, bit 1
filtered, bit 2 four-byte hashes, bit 3 lazy matching (as the level's, if one is named), bit 4
miniz's hash, bit 5 wrong guesses coded by flags rather than runs, bit 6 three-byte
matches dropped from 8192 back rather than 4096, bit 7 the chain counted as miniz counts
probes (the chain length is then miniz's probe number `n`: `1 + (n + 2) / 3` probes, of
`n / 4` from the good length on, each a candidate whose two bytes at the end of the best match
agree, or three chain steps); hash bits 8–16, bit 7 of their byte set for miniz's fastest
level (below); window bits 9–16, bit 7 of their byte set where the dynamic headers are guessed
as miniz builds them), then a binary adaptive range
coder's bytes (LZMA's
coder with 15-bit probabilities moved a 32nd of the way; the first output byte, always 0, is
left out). After the last coded value the coder's low end is flushed whole (five byte shifts
with carry propagation) and nothing is dropped: the decoder ends having read exactly the
stream's bytes, with a code of 0 (the value read is the low end); anything else is corrupt.

The predictor guesses, at each token's start, the token zlib's deflate would take with those
lengths and chain: its longest match by hash chains of every earlier position (three bytes
hashed as zlib does, as miniz does, or four bytes multiplied by 0x9E3779B1 and shifted;
without lazy matching the strings inside matches longer than the lazy length are left out),
no farther than `2^windowBits − 262` (window bits 16: 32,768, all of deflate's window), a literal where none is at least 3 (4) bytes long, where
lazy matching finds a longer match at the next position, or where a filter drops it (three
bytes farther than 4096, or five bytes or less when filtered). The coded sequence
is, per block: its kind (0 stored, 1 fixed, 2 dynamic), whether it is the last; a stored block's
length (or the previous one's again) and the value of the bits before its byte boundary; a
compressed block's token count (or the previous one's again), then its tokens, then for a
dynamic block its header. Tokens are coded as runs: the number of right guesses before the next
wrong one (or a flag per token in the context of why the guess is what it is), then that
one: whether it is a literal, else its length (or the guessed one), its
distance (the guessed one, or its place among the chain's candidates with a match of that
length and then those of a second chain of every position by its three bytes, or the distance
itself in 15 bits). A dynamic header is zlib's (or miniz's: `tdefl_start_dynamic_block`, its code lengths from 16-bit
symbol counts by `tdefl_optimize_huffman_table`, both codes' lengths run-coded together) for
the block's symbol frequencies, or its own
code lengths (each in the context of the guessed one), code-length symbols (unless the guessed
run coding of those lengths) and code-length code (unless the guessed one for those symbols). After the last block, the
bits that fill its last byte. `ndelta_deflate::correct` is the reference: its predictor and
models define the bytes.

miniz's fastest level (hash byte bit 7; not with lazy matching or probes): strings are entered
as without lazy matching (the lazy length below 3: at each token's start only), and the guess
is one probe of the table: the distance `(pos − p) mod 65536` from the position `p` the
table holds for the hash (0 where it holds none), if it is not 0 and at most `pos` and
`32768 − (r − pos)`, a match of the bytes there (at most `min(258, r − pos)` of them) if
that is at least 4 long, or 3 from less than 8192 back, else a literal; the table holds the
last position entered with each hash however far back. `r` is how far miniz has read: at each
token's start where `r < pos + 4`, `r` becomes `min(pos + 4096, plain length)` (from 0 at the
start); no match where `pos + 4 > r`.

**Corrections that guess from a base stream (bit 5).** Kind 7 is a deflate stream whose `extra` is a
varint, the index of a stream among the base's (as the scan finds them, from 0), then corrections of
version 2 (or of version 1, which follows nothing; encoders write 2); kind 8 a PNG stream whose
`extra` is that varint and then as kind 6's, with corrections of version 2 (or 1). Kinds 5 and 6
take corrections of version 1 only. That base stream (a kind 8's must be a PNG's, a kind 7's not) is
inflated again with its tokens (a PNG's from its chunks' zlib stream; its stored blocks count as
tokens that never fit), and the corrections take guesses from it (`rebuild_reusing(plain,
corrections, base)`). Version 2 is the version byte (2), a byte for the way of following (0 loose, 1
strict; other ways, and versions above 2, are kept for later versions), then as version 1; the
guesses differ as follows. Every base token at plain position `q` with `q ≥ 32` and `q + 16 ≤` its
plain length is entered, in order (a later one replacing an earlier), into a table of `2^b` entries,
`b = clamp(log2 of the next power of two of 2·(tokens + stored blocks), 10, 24)`, at `(h ·
0x165667B19E3779F9) >> (64 − b)` (64-bit wrapping), where `h = (x · 0x9E3779B97F4A7C15) xor rotl(y ·
0xC2B2AE3D27D4EB4F, 29)`, `x` the 8 plain bytes before `q` and `y` the 8 from `q` (little-endian).
At each token's start `pos`, if the last token's look at the base found token `j` fitting (taken or
not) and was that token, base token `j + 1` is looked at; otherwise the table at the same key of the
new plain text at `pos` (if `pos ≥ 32` and 16 bytes follow), whose token is looked at only if the 32
plain bytes before and 16 from its start `q` are those around `pos`; `since` is then `pos` less the
number of bytes before `pos` that are those before `q` (counted back up to 33,026 of them, or the
start of either text). A looked-at token fits if it is a literal of the byte at `pos`, or a copy
within the text (distance at most `pos`) whose bytes match. It is taken as the guess, instead of the
predictor's (which then guesses nothing), if it fits and is: loosely, a copy whose distance is at
most `pos − since`, or a literal once `pos − since ≥ 4096`; strictly, a copy whose distance is at
most `pos − since` and whose length is at least the nice length or `pos − since ≥ 32768`, or a
literal once `pos − since ≥ 32768`. A taken guess codes as any other, with its flag (when wrong
guesses are coded by flags) in a seventh context; the chains are filled up to `pos` before a wrong
one's candidates are counted. Encoders write kinds 7 and 8 where that makes the corrections smaller,
or where at least an eighth of the tokens are so guessed and the corrections grow by at most 2%
(plus 8 bytes), trying strict following and (for plain texts up to 8 MiB) loose following; the base
stream is the zip entry of the same name, else the base's stream of the same kind (PNG or not, not
xz) closest in plain length. Decoders skip the predictor's search for the taken guesses.

## Base64 layer (`0x70`)

Long runs of base64 text (images in Jupyter notebooks and HTML, e-mail attachments, embedded
files) are decoded in place, in base and new data, and the delta is taken of the decoded
data; the decoder writes each run of the new data again, byte for byte. Optional: decoders
built without the `base64` feature refuse `0x70`.

**Runs** (found in the base by the decoder exactly as by the encoder; this is part of the
format). Characters are `A–Z a–z 0–9 + /`. A run starts at a character that does not follow a
character. Its first line is the characters from there, then `=` or `==` if that completes a
group of four. If the first line has no padding, a multiple of four and at least 16
characters, and a separator follows (`\r\n`, else `\n`, else the two bytes `\` `n`), further
lines join while the same separator precedes them: each next line (characters, then padding
as above) must start with a character and be no longer than the first; a line with padding or shorter
than the first is the last. With fewer than two lines the run is the first line alone. The
run is used if its characters (padding and separators left out) number at least 256, decode
canonically (not one character more than a multiple of four; unused bits of the last
character zero), and writing the decoded bytes again in the run's layout gives exactly its
text. The scan goes on after the run (after a rejected candidate too), and after a single
character otherwise.

**Writing a run:** the decoded bytes in base64 (groups of three bytes as four characters, a
last group of one byte as two, of two as three), `=` to a multiple of four if padded, cut
into lines of the line length joined by the separator (one line if the length is 0).

**Delta:** `0x70`, varint `new_len`, varint `count`, then `count` quadruples of varints: bytes of
the new data before the run since the previous run's end, decoded length, line length (0: one line),
`separator << 1 | padded` (separator 0 none, 1 `\n`, 2 `\r\n`, 3 `\` `n`, others kept for later
versions; 0 exactly when the line length is 0). Then a delta of the decoded new data against the
decoded base (any delta "Layers inside layers" allows here). Decoding: rebuild the decoded new data,
then copy its bytes between runs and write each run's decoded bytes in its layout; the result must
be `new_len` bytes. The run rules above are the scan's, of the base: the runs a delta declares
are written as declared, of any decoded length (0 writes nothing) and any line length, the
padding (where `padded`) counted in the characters cut into lines. A decoder checks only that
the separator is 0 exactly when the line length is 0, that each run lies within the decoded new
data and that the result has `new_len` bytes (corrupt otherwise; a separator kept for later
versions is an unsupported version). Today `padded` is taken also where the length makes no
padding, and a run of 0 bytes, or 0 runs, are taken (part of the pending decision on canonical
forms, D15). The encoder uses the layer from level 2 when runs make up at least 4096
characters of the new data, and only if it gives the smaller delta.

## Word layer (`0xA0`)

Text is rewritten with the base's own vocabulary, and the delta is taken of the rewritten
text: words the base uses often become one- or two-byte codes, so new text made of them codes
as short literals rather than short copies. The dictionary is built from the base, by the
decoder exactly as by the encoder (this is part of the format), and costs nothing to send.

**Words:** maximal runs of `A–Z a–z 0–9 _` at least 3 bytes long without a digit (a run with
a digit is no word, and none of its parts is).

**Code bytes:** the byte values the base does not contain, taken in this order: `0xC0`, `0xC1`,
`0xF5`–`0xFF`; `0x00`–`0x1F` but `0x09`, `0x0A`, `0x0D`, then `0x7F`; `0xF0`–`0xF4`;
`0xE0`–`0xEF`; `0xC2`–`0xDF`; `0x80`–`0xBF` (each range ascending). Printable ASCII is never
one. Fewer than 16: the layer is refused. The first is the *escape*, the next 8 are *prefixes*
(prefix index 0-7 in this order), the others (`m` of them) are *one-byte codes*.

**Dictionary:** the words occurring at least twice in the base, ranked by occurrences (most first),
ties by first occurrence (earliest first). Rank `r < m` is coded as the `r`-th one-byte code; rank
`r` from `m` to `m + 2047` as prefix `(r - m) >> 8` followed by the byte `(r - m) & 255`. Ranks from
`m + 2048` on (the words used least) have no code. No word occurring twice: the layer is refused.

**Rewriting** a text (the base, and the new data on the encoder's side): each word with a
code is replaced by it; other words stay as they are; every other byte that is a code byte is
written after the escape.

**Delta:** `0xA0`, the size difference `new_len - base_len` as a zigzag varint (as in a core
header), then a core delta (any version byte above that names a core delta) of the rewritten
new data against the rewritten base. The decoder rewrites the base, decodes the inner delta
(at most `2 * new_len` bytes), and reads it back: a one-byte code is its word, a prefix and
the next byte the word of that rank (a rank without a word is refused), the escape and the
next byte that byte, any other byte itself. The result must be `new_len` bytes. All of these
refusals are corrupt, as is an escape or a prefix with no byte after it (the inner delta's own
errors are its own). Today a decoder takes any byte after the escape, a code byte or not (whether
it must be one is part of the pending decision on canonical forms, D15).

## Level 0: raw operations (`0x50`)

`0x50`, a varint with the zigzagged size difference `new_len - base_len` (as in a coded
delta's header), then operations until `new_len` bytes are written; the delta ends with them
(a byte after them is corrupt). Each starts with a varint
`t`: `len = (t >> 2) + 1`, kind `t & 3`:
- 0: `len` literal bytes follow;
- 1: copy `len` bytes from the base at the cursor;
- 2: a zigzagged varint `d` follows; copy from the base at `cursor + d`;
- 3: a varint `dist ≥ 1` follows; copy `len` bytes from `dist` bytes back in the output
  (overlapping copies repeat).

The cursor starts at 0 and moves to the end of every base copy. An operation may not write
past `new_len`. Where the operations end before `new_len` bytes are written, the last one must
be a copy (kinds 1-3) of 1 byte (`t >> 2 = 0`), and that copy goes on to the end: base copies at
the cursor (all of it in the base, or the delta is corrupt), copies from the output with the
same `dist`. Almost every delta ends with a copy of
the common suffix, whose length took 2-3 varint bytes. (The encoder writes other one-byte base
copies as literals, so that a delta cut after an operation is refused.)

### In segments (`0x60`)

`0x60`, the zigzagged size difference as above, a varint `count`, then for each segment a varint
`len` (the bytes it rebuilds) and a varint `size` (the bytes of its operations), then the segments'
operations one after another. The `len`s add up to `new_len` and the `size`s to the rest of the
delta. Each segment's operations are as above for its own `len` bytes, all of them (no copy goes on
past the operations), with its own cursor starting at 0, and copies from the output reach only
within the segment, so segments decode independently (in parallel). Each must use exactly its `size`
bytes. A segment may be empty (`len` 0, `size` 0), and `count` 0 is the empty new data. Decoders
check in this order: the new length against the output limit (too large); `count` at most the
delta's length (else corrupt); the table, read whole (cut: truncated); then the sums (corrupt where
the `len`s miss `new_len` or the `size`s the rest of the delta); then the segments, a fault named in
segment order. Written when level 0 parses an input in windows (cut for the encoder's logical jobs,
not its threads; see the segmented layout).


## zstd frame after the base (`0x90`)

**Delta:** `0x90`, then one zstd frame (RFC 8878; magic `28 b5 2f fd`, not a skippable frame)
of the new data, to the end of the delta, with its content size declared and no dictionary ID
field (`Dictionary_ID_flag` 0), whose matches may reach back past the frame's start into the
base: the frame is decoded as if the base were output already, and the new data is what it
appends (as `zstd --patch-from` writes; libzstd decodes it with the base as reference prefix).
Matches may reach back to the start of the base whatever window the frame declares, and within
the new data as far as its start (ndelta's encoder writes single-segment frames, whose window is
the content size alone); a frame declaring a window above 2 GiB (none does: a window field
appears only in frames that are not single-segment) is corrupt, as is any frame a zstd decoder
refuses. Level 2 writes it for mostly new binary data
of 1 to 32 MiB where it is clearly smaller than the coded delta. Optional: decoders built
without the `zstd` feature refuse `0x90`.

## History layer (`0x08`)

A delta can be decoded *after a history*: the earlier versions of the data, oldest first,
each given whole or as a delta that rebuilds it after the versions before it. Versions are
named by how far back they are from the delta: 1 is the version just before it. Every delta
without this layer is a delta against version 1 back (its base), so a chain of ordinary deltas
is a history as it stands.

**Delta:** `0x08`, a varint `c ≥ 1`, then `c` varints `g_1 … g_c`; the versions it was made against
are `b_1 = g_1 + 1` and `b_i = b_{i-1} + g_i + 1` back (increasing). Then the inner delta: any delta
but this layer, a reference or a checked delta, against those versions joined end to end in that
order (nearest first). A delta starting with a reference byte (`j << 3 | 0b100`, `j` 0-31) is one
against the single version `j + 2` back, and its inner delta (any delta but a history layer, a
reference or a checked delta) follows. The byte alone (nothing after it): the new data is that
version itself. A decoder given fewer than `b_c` versions before the delta refuses it and reports
`b_c`; it rebuilds only the versions the delta needs, and those their deltas need. The selector
table: `c = 0`, or a `c` larger than the delta's length in bytes, is corrupt, as is a sum past
the address space; a table cut short is truncated. Decoders check in this order: the selectors
(or the reference byte) and that the inner delta is not a history layer or a reference
(corrupt); then the versions given (needs earlier); then they rebuild the versions needed, where
a version given as a delta that reaches past the history counts from the delta being decoded
(a version `k` back whose delta reaches `b` back from it needs `k + b`; the most over all such
is reported); then the inner delta, with its own grammar (a checked delta inside is corrupt
only once the versions are there). `describe` walks the whole grammar first.

The encoder names version 1 back and the earlier versions (of the last 16) that hold
content-defined fingerprints of the new data that version 1 back lacks, greedily by how many
each adds, at most 7 (fingerprint: a hash of the 16 bytes before each position where a gear
hash has its top 4 bits zero). It keeps the smaller of this and the ordinary delta against
version 1 back. The fingerprints are the encoder's choice, not part of the format.

## Font layer (`0x80`)

`0x80`, a varint of the new data's length, a varint for the base (0: as it is; 2 or 3:
transformed too, with that repeat threshold; 4 or 5: version 2, below; 1, transformed with
the threshold chosen as the encoder chooses it, is retired (2026-11-21, never written); others
are kept for later versions), then a delta ("Layers inside layers" says which) of the
transformed new data against the transformed base (or the base as it is). The decoder
transforms the base as below (it must be a font the transform takes), decodes the inner delta
to the transformed new data and turns that back into the font, which must be exactly the length
declared (in version 2 as well; a font of another length is corrupt). Encoders write 0, 2 or 3 here,
and 4 or 5 where version 2 (below) comes out smaller.

**Which fonts.** At least 4,096 bytes, sfnt version `00 01 00 00` or `true`, with tables
`glyf`, `loca` and `head` inside the data and `glyf` and `loca` not overlapping;
`indexToLocFormat` (i16 at `head` + 50) 0 (short offsets: u16 halves) or 1 (u32); glyph count
= `loca` length / entry size − 1.

**The transformed form.** Varints: the font's length, `glyf` offset and length, `loca`
offset and length, glyph count, flags (bit 0: long offsets; bit 1: `loca` is rebuilt; bits
2–3: the repeat threshold, 2 or 3); then the font without the bytes of `glyf` and `loca` (in
their order in the file); then 13 varint stream lengths and the streams:

1. kinds, a byte per glyph: 0 empty (no bytes), 1 simple, 2 simple whose first flag has bit 6
   (overlap) set, 3 composite, 4 raw;
2. contour counts of simple and composite glyphs (big-endian i16);
3. points per contour of simple glyphs (WOFF2's 255UInt16);
4. a flag byte per point: bit 7 set if off-curve, bits 0–6 the class of its coordinate delta
   pair as WOFF2's glyf transform encodes it ("triplet" flags, W3C WOFF2 5.2);
5. the pairs' data bytes for those classes;
6. per simple glyph, 1 if its bounding box is stored, 0 if it is the box of its points;
7. stored boxes (8 bytes each; composites always store theirs);
8. instruction lengths of simple glyphs (255UInt16);
9. instructions;
10. composite glyphs after their 10-byte header: components and, if one has flag 0x100, an
    instruction length and instructions (the component flags 1, 8, 0x40, 0x80 and 0x20 say
    how long each is);
11. raw glyphs (varint length, bytes), then, if `loca` is not rebuilt, `loca` as it is;
12. per non-empty, non-raw glyph its padding length (a byte);
13. the padding bytes.

A simple glyph is its contour count, box, end points (running sums of the points per contour,
minus one), instruction length (u16) and instructions, then its flags and coordinates as
TrueType compilers write them: per point a flag of the on-curve bit, 0x40 on the first point
of kind 2, and per axis a delta of 0 as "same" (0x10 for x, 0x20 for y), one of magnitude
below 256 as "short" (0x02 / 0x04) with the "same" bit as the sign (set: positive), else two
bytes; runs of equal flags of at least the threshold (and at most 256) are written as the flag
with 0x08 and the run length − 1, others one by one; then the x bytes, then the y bytes. Then
its padding. A glyph the encoder cannot write back so is raw. With `loca` rebuilt, each
glyph's offset is the sum of the lengths before it (halved for short offsets). The encoder
chooses the threshold with fewer raw glyphs among the first 256 glyphs, and writes the layer
only where the transform gives the font back exactly and the delta comes out smaller (from
level 3).

### Font layer, version 2 (base varint 4 or 5)

Version 2 copies the glyphs the new font shares with the base and transforms only the others.
After the base varint (4 + the base's repeat threshold − 2):

1. a varint: the new font's glyph count (at most 65,535);
2. a varint: the number of runs (at most the glyph count); per run, in order: a varint gap (its
   first new glyph minus the end of the run before, 0 for the first from glyph 0), a varint of
   its base glyph minus its new glyph, zigzag-coded (`(d << 1) ^ (d >> 63)`), and a varint
   length (at least 1). A run's glyphs are the base's glyphs `base .. base + length` byte for
   byte (their `glyf` bytes as `loca` delimits them). Runs end inside both fonts;
3. a delta (as for version 1) of the new font's reduced transformed form against the base's.

The **reduced transformed form** of a font for a set of its glyphs is the transformed form above
with the glyph count field set to the number of glyphs in the set, `loca` rebuilt (flag bit 1
set), and the 13 streams of the set's glyphs only, in glyph order. The new font's set is the
glyphs outside every run; the base's set is the base glyphs no run copies (none of these is
written: both follow from the map). The decoder transforms the base's set with the base's
repeat threshold, decodes the inner delta to the new font's reduced form, then writes the new
`glyf`: glyph by glyph in order, a run's glyphs copied from the base, the others rebuilt from
the reduced form's streams; `loca` follows from the glyphs' lengths (halved for short offsets,
which must be even). The reduced form's glyph count plus the runs' lengths must be the glyph
count, its `loca` length (glyph count + 1) entries, every stream read to its end, `glyf` its
declared length and the font its declared length; anything else is corrupt.

Encoders write version 2 where it comes out smaller than version 1 and the new font's `loca`
is rebuilt; runs are found greedily (from each new glyph the longest run among at most 64
base glyphs with its bytes).
