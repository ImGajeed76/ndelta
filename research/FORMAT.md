# ndelta delta format, version 1, frozen 2026-12-22

A delta turns a *base* into a *new* byte string. The decoder knows the base. All integers
called *varint* are unsigned LEB128 (7 bits per byte, least significant group first,
high bit = more follows), in their shortest form (a varint of more than one byte does not end
with a 0 byte), at most 10 bytes and below 2^64 (a 10th byte of 1); data that ends inside
one is truncated, a longer one, one past 64 bits or one not in its shortest form is corrupt.
(Varints in a literal block's frequency table (Separated layout, *Literal blocks*) are read
as 32 bits: at most 5 bytes, a 5th byte of at most 15. The fast layout's 8-bit varint groups
and a zlib recipe's piece size are shortest too.)

**Errors.** Where a delta is refused, this version's decoder names it so (the kinds are the
library's API, outside the freeze's promise: "Compatibility"): a value kept
for later versions or retired (below) is an *unsupported version*; a value the format allows but
not where it stands (a layer the grammar of layers inside layers refuses, a varint past 64 bits
or not in its shortest form, a byte after a delta's end) is *corrupt*; a delta the decoder reads
past the end of is *truncated*; a declared length past the caller's limit, past the address
space, or past a transforming layer's bound on its inner data (**Limits**, below) is *too large*.
So a delta cut short is truncated where the decoder then reads past its end, and corrupt where
what is left breaks a rule first: a cut zstd frame (`0x90`, whose frame is the
rest of the delta) is corrupt, a cut range-coded stream (whose missing bytes read as zero)
either, as "Inline layout" says (truncated only where, about to decode an operation, the decoder
has read more than 8 bytes past its end); without a check value a cut or damaged delta can even
decode, to wrong data.
There are two allowances. On 32-bit targets a count or length past the address space is corrupt
(too large, for a declared output length) where a 64-bit decoder reads on and finds the delta
truncated or a value kept for later versions further on (unsupported version): no valid delta
holds such a count. A 64-bit decoder reads on whatever the length, one whose end would pass 2^64
included (a byte length up to 2^64 − 1 is past the end of any delta: truncated). A delta that declares more output than a decoder can hold and is
damaged as well may be too large to decoders that hold the whole output and corrupt or truncated
to stream decoders, which meet the damage first.

The other errors: *mismatch*, a checked delta whose data has another check value (below); *needs
earlier*, with a count, a delta made after more versions than the decoder was given (history layer,
below); *missing feature*, with the name of the cargo feature a decoder was built without where the
delta needs it, at the point its decoder meets it in the order below: `containers` at a container
layer's first byte or filter 5's filter number (its first byte, `0x20`, is every filter's), `fonts`, `base64`, `zstd` and `words` at those layers' first
bytes, `xz`, `zstd` and `corrections` at the container header's scan flags (bits 0, 6, and 4 or 5)
and `xz` at a manifest entry of kind 1, `jvm` at filter 5's and filter 10's maps, `cm` at the
separated layout's model flags (bit 4, context mixing). A decoder with every feature never names
one. **Limits:** the caller's output limit bounds the length each layer declares; the data a
transforming layer rebuilds on the way is bounded by that layer, not by the caller's limit: the
container layer's inner delta by `max(64 KiB, new_len + min(max_plain, Σplain + Σextra))` (saturating, where `max_plain` is the scan's plain-text limit), the font
layer's by twice its length plus 64 KiB, the word layer's by twice its length, the base64
layer's by its length, an archive entry's delta (segmented layout) by its group's bytes. These
bounds are the format's, the same for every decoder: an inner delta declaring more than its layer's
bound is too large, as one past the caller's limit is, though a larger limit does not change it. No
encoder writes one: the font layer is written only where the transformed font fits its bound (a
font that does not is coded as it is), and the word layer's rewritten text (an escape before a byte
at most), the base64 layer's expanded data (decoded runs) and an archive entry's delta (of exactly
its group's bytes) fit theirs by construction. A caller's limit bounds them in turn, through the declared
length they are computed from.

**Order.** Where a delta breaks more than one rule, the error is that of the first check its
decoders make, in this order. Each layer reads its header field by field (a field cut short is
truncated where it is read, a value is checked as it is read), compares its declared length with the
limit (too large) as soon as that length is read, walks its inner delta's grammar (a layer that may
wrap any delta; a core-only layer checks only its inner delta's first byte: "Layers inside layers"),
does its own work on the base, decodes its inner delta (whose errors are its own) and checks what it
rebuilds. Four rules follow from it, numbered so that they can be cited:
- **P1.** In every layer the limit is compared right after the length is read: in a core delta's
  header (a splice: after its header bits), level 0 and the word layer (after the size difference),
  the container layer (after `new_len`, before the manifest), the font layer (after the length,
  before the base value, where the caller set a limit: see "Font layer"), the base64 layer (after
  `new_len`, before the run table) and a zstd frame (after its frame header).
- **P2.** An inner delta that is absent (the layer's header ends the delta) is truncated everywhere,
  where it must be a core delta too (ordinary filters, filter 10, the word layer, filter 14's rows):
  its first byte is read past the end.
- **P3.** A nested layer of a kind already open is refused by its first byte (for filters 5, 8 and
  14, its filter number) before its header is read: corrupt, even where that header does not read (a
  container inside a container whose header is cut short).
- **P4.** These declared counts of entries are compared with the bytes left right after each is
  read, each entry taking a byte at least, and a count they cannot hold is truncated: a
  container's skip list, a PNG piece's chunk sizes, a history layer's selectors and level 0's
  segments. Other counts are checked as their sections say (filter 8's `count`, for one, against
  its range 1 to 64 first: corrupt).

The sections give each layer's order.

**Canonical forms** (2026-11-23, decision D15). Syntax is canonical where this document states
it; the parse, the tables and the layout are the encoder's choice. Where one structure has several
byte forms and ndelta's encoder writes only one, decoders refuse the others as corrupt, and the
sections state each rule:
- splice padding and form ("Header");
- level 0 operations and segments ("Level 0");
- separated mode 7 and the segmented `log` ("Separated layout", "Segmented layout");
- tANS and rANS end states, rANS stored blocks and zero runs, and escapes ("Fast layout",
  "Literal blocks");
- the precedence of copy forms ("Inline layout", "Fast layout", "Second form");
- font streams, `loca`, glyph-map runs ("Font layer");
- filter 5, 8 and 14 counts and filter 8's slots ("Filter layer");
- base64 runs, the word layer's escape and the history layer's single-version forms;
- the `0x90` frame header and blocks;
- container manifests, scan bits 3 to 5, class maps, zlib recipes and skip lists ("Version 3").

Non-canonical by design (several forms, all valid, because the encoder writes more than one of
them, or because refusing the others would cost a recount or more decoder than it is worth):
- level 0 base copies that go on from the one before (the encoder writes a base copy at the cursor
  right after one), and target copies repeating the distance before;
- container scan bits 0, 1, 2, 6 and 7 with no effect on the decode (the encoder sets them for
  streams found in the new data only, bit 7 for every archive entry);
- in the fast layout's first form, a copy coded with a full distance code where the one-symbol
  code 5 (the repeat delta's position) or 6 (the target distance) would do: checking it cost that
  form's decoding more than it is worth; the same rules stay in force for the inline and separated
  layouts and the second form;
- skip list form 0 where form 1 would be shorter, and form 1 where it is no shorter than form 0;
- corrections parameters giving the lengths of one of zlib's levels outright (that level's byte
  names them);
- class-map values 0 and 1 (both "no counterpart");
- range-coded streams whose end drops 5 to 8 zero bytes (the encoder drops up to 8): another
  stream may decode to the same data ("Range coder");
- the contents of entropy tables (frequencies a different count would also give);
- a filter on a base that lacks what it rewrites (filters 1, 6, 7, 11, 12, 13 and 16 and the
  +32, +64 and +128 bits; the encoder writes a filter only where both sides have its tables): the
  filter finds nothing to rewrite in the base and decodes as specified all the same; refusing it
  would take the decoder to the limit of its size budget;
- the order of filter 8's tables (the encoder writes a universal binary's order, not ascending
  starts);
- a zlib recipe in pieces whose piece size equals its plain text;
- zstd's choice between RLE and raw blocks.

## Compatibility

Version 1 is frozen, with one promise: every byte string the version 1 decoder accepts on the day
of the freeze, every later decoder accepts too, and decodes to the same output. Accepted means
what this document allows: the canonical forms ("Canonical forms", above) and the forms it lists
as non-canonical by design. Two things are outside the promise:
- **Crashes, hangs and other bugs.** A delta that crashes or hangs a decoder was never accepted,
  and a delta a decoder takes or decodes as it does only because of a bug is not covered either.
- **Error kinds.** Which error a refused delta gets (the Errors paragraph's kinds, and *missing
  feature*) is the library's API, not the format: a normal release may change it. That the delta
  is refused does not change.

So a later decoder refuses nothing the version 1 decoder accepts, and accepts nothing
differently: every delta decodes to the same output as before. A later decoder may:
- fix a crash, a hang or another bug (a crash was never an acceptance);
- give a refused delta another error kind.

How the format may grow, within that promise:
- **Growth** takes only values this document keeps for later versions (first bytes, filter
  numbers, scan flags, manifest kinds, inline model values from 128, the others listed below at
  their fields). The version 1 decoder refuses them (as an *unsupported version*, a newer
  encoder), so nothing it accepts changes meaning.
- **Retired values** (first bytes `0x10` and `0x30`; filters 2, 3, 4 and 9; filter 5's map
  kinds 0 and 2; manifest kinds 0 and 2; font base value 1) stay refused and are never reused.
- **Rebuilt compressed streams** are the reference crates' at this tag ("Conformance"): what they
  write for a manifest kind and its parameters never changes; another output (a later libzstd
  release, a later liblzma) takes a new value (the next libzstd release index, a new manifest
  kind).
- **Built-in data** (`research/format-data`, its SHA-256 under "Static dictionary") never
  changes.

The frozen corpus (`crates/ndelta/tests/data/frozen`, tested by `crates/ndelta/src/frozen.rs`)
checks the promise on every build:
- deltas that must decode to the stored bytes by every entry point;
- deltas that must be refused, and every value the decoder accepts read by a stored delta;
- `REFERENCE`, naming the cases that need a reference-crate layer.

Its cases are never removed and their bytes never change; later versions append. Each refusal
also pins today's error kind (and the `decoded_len` and `describe` answers), so that every entry
point agrees. A release that changes an error kind updates those pins; an accepted case never
changes.

## Conformance

A conforming decoder decodes every delta this document allows to the bytes it defines, and
refuses every other with the error the Errors paragraph gives, except for the *reference-crate
layers*. Those rebuild compressed streams byte for byte as particular encoders write them, which
this document names but does not define step by step:
- the container layer (`0x40`, and filter 5, whose inner delta is a container delta): its rebuilt
  deflate, zlib, gzip, zip, PNG and PDF streams (manifest kinds 3, 4 and 10, by the zlib recipes;
  5 to 8, by corrections), xz streams (kind 1) and zstd frames (kind 9);
- the zstd frame after the base (`0x90`), whose compressed blocks follow RFC 8878.
A decoder may leave them out. It then refuses a delta that needs one exactly as ndelta built
without that cargo feature does, with *missing feature* and the feature's name, at the points
the Errors paragraph lists: `containers` (the container layer, filter 5; also the zlib-recipe
kinds), `corrections` (scan bits 4 and 5), `xz` (scan bit 0, manifest kind 1) and `zstd` (scan
bit 6, `0x90`). Everything else (every core layout, level 0, filters 1, 6 to 8, 10 to 14 and 16
on, the history layer, references, base64, font and word layers, checked deltas) is defined here
and in `research/format-data`, and a conforming decoder implements it.

**Reference crates.** Where this document says how a reference-crate layer rebuilds a stream
(by a tool's release, a function of `ndelta_deflate`, `ndelta_xz` or `ndelta_zstd`), the
definition is the bytes those crates write, at the tag of this version:

| crate | version | source tree SHA-256 |
|---|---|---|
| `ndelta-deflate` | 0.1.0 | `605dbfef4460929d0633499dbc3e91641ae1e8a5e2724d18be8987f2fdb57fa4` |
| `ndelta-xz` | 0.1.0 | `813bb500b2f6a56b8d8ea2b79d0438634b6195e1cd7385c9997fbc4e50698470` |
| `ndelta-zstd` | 0.1.0 | `8984f8c94befe7276a8f10f73ab61bcac638b8a96a038f44c8a07345ef0d4c68` |

A crate's source tree SHA-256 is the SHA-256 of a listing of every file git tracks under
`crates/<crate>/` at the tag: one line per file, the SHA-256 of its bytes in lower-case hex, two
spaces, its path relative to `crates/<crate>/` (`/` separators, no leading `./`), and a newline,
the lines sorted by path in byte order. From a checkout: `cd crates/<crate> && git ls-files -z |
LC_ALL=C sort -z | xargs -0 sha256sum | sha256sum`; from git alone,
`research/tools/reference-crates/crate-hash.sh <tag>`. The frozen corpus's cases that need these
layers are listed in its `REFERENCE` file: they hold ndelta to the crates, and a decoder without
the layers answers them with *missing feature*.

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

An earlier layout, never released, started every delta with a separate version byte; this one
packs the tag into the header (single edits of 119 text files: 4.03 instead of 6.37 bytes for a
one-character replacement, 2.00 instead of 4.69 for a truncation). Where this document says a layer's inner
delta "starts with the version byte", read: is a core delta.

## Checked deltas (`0xB0`)

`0xB0`, then a delta (any other kind, from its first byte), then 4 bytes: the low 32 bits of
XXH64 (seed 0) of the data the delta rebuilds, little-endian (the content checksum of zstd
frames, RFC 8878). The decoder decodes the inner delta, which ends 4 bytes before the end,
and refuses the result if its check value differs (a different base, or a damaged delta) as a
*mismatch* (an error of the inner delta's own comes first and is reported as it is);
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
the same rule). Filter 14's rows' delta is on that way too: its archive entries are checked with
filter 14 open, and the kinds open above it (its decoder walks them once the rows' delta's first
byte is checked, before decoding it). The other filters (filter 10 included) and the word layer wrap a core delta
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
versions or retired included), that is the grammar's: corrupt. Where a layer's inner delta has
no bytes at all (the delta cut short after the layer's header), the walk stops there as at a
header that does not read, and the layer's decoder finds it truncated (it reads the first byte
past the end), core-only layers included. A layer's kind is held against the kinds open above
it by its first byte (and, for filters, its filter number) before its header is read: a layer of
an open kind is corrupt even where its header does not read (a font layer inside a font layer
with a base varint kept for later versions, a base64 layer inside base64 cut after its first
byte). A delta of an archive entry whose
first byte is kept for later versions or retired passes the walk and is refused when the entry
is decoded (unsupported version). The layers that may wrap any delta (filters 8 and 14, the
container layer and filter 5, the base64 and font layers, and an archive entry) walk their inner
delta, its archive entries included, before they decode it: below such a layer a later archive
entry's grammar fault is named before an earlier entry's own fault (in its payload or its delta's
header). A segmented delta that stands alone, under the history layer or a check, or under a
core-only layer (an ordinary filter, filter 10, the word layer: they check only their inner
delta's first byte) is not walked ahead: decoders decode its entries in order and walk each
entry's delta as they decode it, so a fault an earlier entry meets is named before a later
entry's grammar fault. `decoded_len` and `describe` walk the whole delta first and name the
grammar fault.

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
  `base[..prefix] + inserted + base[prefix + removed..]`. A splice must be the one its new data
  calls for, else the delta is corrupt: kind 0 inserts at least one byte; kinds 1 and 3 leave at
  least one base byte after the region and, without the remove bit, insert at least one byte; kind
  1 has a prefix of at least 1; the prefix is the longest common prefix of the base and the new
  data (where `prefix < base_len` and `prefix < new_len`, `new[prefix] ≠ base[prefix]`); and a
  replacement's last inserted byte differs from `base[prefix + removed - 1]`. Decoders read the fields in this
  order and check as they go: a bit past the delta's end is truncated; an Exp-Golomb code with
  more than 62 zero bits, or a value past 64 bits, is corrupt; the removed region must lie in the
  base (`prefix + removed <= base_len`, `removed <= base_len` at the end), checked before the
  inserted count is read (corrupt); then the padding and the kind against the counts (corrupt);
  then the new length against the output limit (too large), then the inserted bytes (missing
  ones: truncated; bytes after them: corrupt), then the prefix and the replacement's last byte
  against the base (corrupt; `decoded_len` and `describe` check the counts only). The padding bits must be 0, else the delta is corrupt. The inserted bytes must end
  the delta exactly: a cut delta is refused rather than decoded short (the count costs 0.4-1.0 bytes on
  the single insertions of 119 text files, nothing on removals). (1,582 single-region edits of git histories: 4.20 header bytes each; varint fields
  took 5.15.)
- Lowest bits `10`: a **coded** delta: the bytes are a varint `h`. `(h >> 2) & 3` is the layout,
  `h >> 4` the size difference:
  - `0` inline, `1` separated, `2` segmented, `3` fast.

  The size difference is zigzag-coded `new_len - base_len` (`(d << 1) ^ (d >> 63)`), so the
  decoder knows the output length before reading anything else.

## Shared operation model

Every coded layout describes the new data as literals and copies. Decoding keeps a small
state, which starts, for a stream whose base cursor starts at `cursor` (0 unless the layout
or segment header gives one), as:

- `reps = [cursor, 0, 0, 0]`: base cursors. `reps[0]` is *the* cursor: where the last
  aligned copy ended. The other three start at 0 whatever `cursor` is.
- `last_end = cursor`: where the last base copy ended, aligned or not.
- `run = 0`: literals (and dictionary words) since the last copy.
- `kind = 0`: kind of the last copy (0 none, 1 cursor, 2 other repeat, 3 diagonal, 4 base,
  5 target); only the fast layout's contexts read it.
- `ctx = 0`: the *operation context*, the classes of the last two operations, `ctx =
  5·older + newer` (0 to 24), with the classes 0 literal, 1 cursor or diagonal copy, 2 other
  repeat, 3 base copy (fresh or at the repeat delta), 4 target copy or dictionary word. Its
  *last class* is `ctx mod 5`. Pushing class `c` sets `ctx = 5·(ctx mod 5) + c`, and for
  `c ≠ 0` also `run = 0`.
- `target_dist = 0`: the previous target distance; `older = [0, 0, 0]`: the three target
  distances used before it, most recent first (0: none). Only distances below 2^32 are kept
  in `older`: a larger one enters it as 0.
- `delta = 0`: the last `Base` copy's signed offset from the cursor it was coded against.
  The *repeat delta* position `reps[0] + delta` exists when `delta ≠ 0` and it is at least 0.
- `removed = (0, 0)`: a range of the base (start, length; length 0: none): what the last
  edit removed.
- `pos = 0`: bytes of output in this stream so far; `target_at = none`: `pos` where the last
  target copy started. The *again* distance is `pos − target_at`, where `target_at` is not
  none and that differs from `target_dist`.
- `after_word = false`: the last operation was a dictionary word.

(`pos mod 4` is the *phase*, read by ARM64 binary contexts.) The fast layout's two forms read
only `reps`, `last_end`, `run`, `kind`, `delta` and the target distances.

Copy sources:

| source | reads from |
|---|---|
| `Rep(0)` | `base[reps[0]..]` |
| `Rep(1..=3)` | `base[reps[k]..]` |
| `Rep(4)`, the diagonal | `base[last_end + run..]`, valid only when `run > 0` |
| `Base(d)` | `base[reps[0] ± d..]` (signed distance from the cursor) |
| `Target(d)` | the output `d` bytes back; overlapping copies repeat bytes |

Literals and words move the state as follows (no other field changes):

```
literals(n):            # n ≥ 1 literals at once
    pos += n; run += n; push(0)
word(n):                # a dictionary word of n bytes
    pos += n; ctx = 5·(ctx mod 5) + 4; run += n; after_word = true
```

A word thus counts as `n` literals for every field but the operation context, which sees a
target copy (`run` is not reset). The inline layout pushes one literal per literal byte; the
separated layout pushes one literal class per nonzero literal run, whatever its length.

A copy of `n` bytes from `src` (not a word), with `o` its base start for a base-sourced copy
(`Rep(k)`: `reps[k]`; the diagonal `Rep(4)`: `last_end + run`; `Base`: its offset):

```
anchors(o, n) = n ≥ 32 or |o − reps[0]| ≤ 64
apply(src, n):
    after_word = false
    if src is base-sourced and last_end < o ≤ last_end + 64:
        removed = (last_end, o − last_end)
    if src is Target: target_at = pos
    pos += n
    kind = 1 for Rep(0), 3 for Rep(4), 2 for Rep(1..3), 4 for Base, 5 for Target
    Rep(0):  reps[0] += n; last_end = reps[0]; push(1)
    Rep(4):  s = last_end + run
             if last_end == reps[0] or anchors(s, n): reps[0] = s + n
             else: reps[1] = s + n                   # no other cursor moves
             last_end = s + n; push(1)
    Rep(k), k = 1..3:
             e = reps[k] + n; last_end = e
             others = [reps[j] for j in 1, 2, 3 if j ≠ k]        # two, in order
             if anchors(reps[k], n): reps = [e, reps[0]] + others
             else:                   reps = [reps[0], e] + others
             push(2)
    Base(o): delta = o − reps[0]; last_end = o + n
             if anchors(o, n): reps = [o + n, reps[0], reps[1], reps[2]]
             else:             reps = [reps[0], o + n, reps[1], reps[2]]
             push(3)
    Target(d):
             if d ≠ target_dist:
                 t = target_dist if target_dist < 2^32 else 0
                 if d ≠ 0 and d in older: remove the first entry equal to d from older
                 else: remove older[2]
                 older = [t] + older                         # three again
             target_dist = d; last_end += run + n; push(4)
```

So a repeat (`Rep(1..3)`) always takes its slot out of the list, anchored or not; a fresh
base copy drops `reps[3]`; the diagonal overwrites `reps[1]` when it does not anchor. (In the
anchoring test the distance is to `reps[0]` before the copy.) A target copy counts as a
same-length substitution on the diagonal, like literals.

Every copy must lie within the base or the output produced so far, and end within the
stream's new length; a decoder rejects anything else as corrupt (in the order given with
each layout's operations).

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
the literal prior, the operation model's priors, filter 10's DEX instruction table and the smaller
tables below are part of the format, byte for byte; deltas name no version of them. They are published as plain text in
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
| `research/format-data/small-tables.tsv` | `a7003a8708d8c29f6f44a9ba7e35a6a769f973f9f11e5285028accb273cbe6f1` |
| `research/format-data/dex-opcodes.tsv` | `4bb170ef9c17007ec0330328b36415f5c86ad6f95ad184a01bdc93fc5d664121` |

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
(`cm.SQUASH_POINTS`, `cm.APM_START`); the word layer's code order (`words.CODE_ORDER`); the fast
approximate layout's fractions (`fast_approx.FRACTION`) and the x86-64 opcodes with a RIP-relative
field (`filter.RIP_OPS`, `filter.RIP_OPS_0F`). Data
trained again later takes a new table set behind a new first byte or the inline model values
kept for later versions, never a change to these.

## Inline layout (adaptive)

An adaptive binary range coder (LZMA-style carry propagation, 12-bit probabilities). The delta,
or its segment's body, ends with the stream, and the stream ends exactly as the encoder ends it
(`rc::Encoder::finish`): after the last operation, with the coder's interval `[low, low +
range)`, the final value is `round_up(low, 2^s)` for the first `s` of 32, 24, 16, 8, 0 for
which that is below `low + range` (the interval's point with the most trailing zero bytes); it
is flushed by five byte shifts with carry propagation, the stream's first byte (always 0, the
empty initial cache) is left out, and then zero bytes at its end are dropped, up to 8 of them
(none past its start). A decoder reads bytes past the end as 0. So a stream is valid exactly
when, its operations decoded: the decoder has read every byte of the stream (unread bytes are
corrupt) and `t` bytes past its end, `0 ≤ t ≤ 8`, counting the four reads of its initialization
(Range coder, below); the stream's last byte is not 0 unless `t = 8` (or the stream is empty);
and the last four bytes it read (those past the end as 0), as a big-endian number `v`, equal
the final value above modulo 2^32 for `low = (v - code) mod 2^32` and the decoder's `code` and
`range` at that point. Otherwise the delta is corrupt. For the operations decoded, this makes
the stream exactly the encoder's bytes (the last four bytes read, past the end as 0, pin the
final value; with `code < range`, which the test implies, it lies in the interval); another
stream that decodes other operations to the same data is a different coding, not a different
end. (The separated layout's operation stream and the fast layout's decision stream end alike.)

A decoder that, about to decode an operation (the inline layout: before its copy flag; the
separated layout's operation stream: before its literal run), has already read more than 8
bytes past the stream's end stops there: the delta is truncated. That is the only place an
inline stream or a separated operation stream is found truncated; an overlong read found only
after the last operation fails the end test above (corrupt), and a rule an operation breaks
while it is decoded (below) is corrupt where it is met.

The coder's primitives are defined in **Range coder**, the operation model's cells and
their starting values in **Operation cells**, and the order of reads in **Operations**,
below. Every stream (each segment's too) starts with a fresh model.

Per position a copy flag (Operations, below) says whether a copy or a literal comes next.

**Literals.** A literal (a copy flag of 0) is coded as 8 bits, most significant first, down a
binary tree: node 1 first, a node `v`'s bit 0 leads to node `2v` and its bit 1 to `2v + 1`;
after 8 bits the byte is `v − 256`. Each bit is `bit` (Range coder, below) on a *cell* of the
literal's *table*. A table has 768 cells: the *plain* cells `v` (1–255) and the *matched* cells
`256 + 256·b + v` (`b` 0 or 1). Which table a literal uses depends on its *key*. The key is the
byte before (the stream's last output byte, 0 at the start of the stream's output); with binary
contexts (model flag bit 1, separated layout) it is instead `s·256` inside an x86-64 field slot
`s` (1–8), and `(i mod 4 + 1)·256 + the byte before` in ARM64 code (both under bit 1, below).
Each key has its own table. All tables of a stream (a segment's body is a stream of its own)
start with every cell *unvisited*, and a cell gets its start value at its first visit (below).

*Matched literal.* A literal right after a copy that is not a dictionary word (the last
operation's class is not a literal; none at the start of the stream) has a match byte `m`:
after a base copy (cursor, repeat, diagonal or base) `base[last_end]`, none if `last_end` is not
below the base length; after a target copy, the output byte at the previous target distance
back. Every other literal has none. Decoding, with `cell(i)` the `bit` on cell `i` of the
literal's table:

    v = 1
    if m exists:
        for i in 7, 6, ..., 0:
            b = (m >> i) & 1
            bit = cell(256 + 256*b + v)
            v = 2*v + bit
            if bit != b: break          # the cell that differs is still the matched one
    while v < 256:
        v = 2*v + cell(v)
    byte = v - 256

*Seeding.* The order-1 model learns from a *sample* of the base, made once per stream. With
`L` the base length, `K` chunks and `aligned`:

    def chunks(base, K, aligned):
        if L <= 1024*K: return [base] if L > 0 else []      # the whole base
        step = L // K                                       # at least 1024 here
        if aligned: step = step & ~3
        return [base[s : min(s + 1024, L)] for s in range(0, L, step)]

(so `K` chunks of 1 KiB, and one more of fewer than 4 bytes, 16 if aligned, where `step` does
not divide `L`). The plain model takes `K = 4`, `aligned` in ARM64 code; with order-2 contexts
(bit 2) the *wide sample* `K = 64`, unaligned. Then:

- the *pair sample*: the byte pairs `(c[i], c[i+1])` within a chunk, chunk after chunk, the
  first `P` of them (`P` = 1024; 65,534 for the wide sample);
- byte counts `n[x]`: every byte of every chunk; in ARM64 code without bit 2 also `n_l[x]`,
  the bytes at offset `j` of their chunk with `j mod 4 = l`;
- the followers `F_c`: the second bytes of the pair sample's pairs whose first byte is `c`;
- the prior's weight: of the first 256 pairs of the pair sample (`pairs` of them, fewer if
  the sample has fewer), `common` are common in `literal-prior-common.tsv` (the digit of row
  `a`, column `b` is 1 for the pair `(a, b)`); `s_prior` = 14 if
  `common · 100 < pairs · 92`, else 16.

Cumulative weights over byte values `x` (0..256), with `N` the sum of the counts:

    S = 2^52 // (2*N + 256)
    O[x] = sum over y < x of 128 * (((2*n[y] + 1) * S) >> 32)      # O_l[x] alike from n_l
    W_key(x) = own(x) << (20 - s_own)  +  O_key(x)  +  prior[c][x] << s_prior

where `c = key & 255`, `own(x)` is the number of followers in `F_c` below `x`, `s_own` = 0
(2 with the wide sample: a follower then counts a quarter), `prior[c][x]` is the sum of the
counts of row `c` of `literal-prior.tsv` for the bytes below `x` (the counts as the file gives
them: a row sums to 4,006 to 4,140, not to 4,096, and nothing rescales it; `prior[c][256]` is
that row's sum), and `O_key` is
`O_l` for an ARM64 key `(l + 1)·256 + c` where the per-place counts exist, else `O`.

A plain cell `v` (and a matched cell `256 + 256·b + v` with `v` < 128) starts at:

    d = floor(log2(v)); w = 256 >> d; lo = (v - 2^d) * w
    Z = W(lo + w/2) - W(lo); A = max(W(lo + w) - W(lo), 1)
    p = trunc(clamp(f32(Z) / f32(A) * 4096, 48, 4048))     # IEEE 754 binary32
    start (p, 4)

`f32(x)` is `x` rounded to binary32 (to nearest, ties to even). The division is a binary32
division rounded to nearest; the product by 4096 is exact. A double-precision division of the
two binary32 values, rounded to binary32, gives the same result. Exact rational arithmetic
does not: it differs in a few cases in 10^4. A matched cell `256 + 256·b + v` with `v ≥ 128`
(the eighth bit after seven bits equal to `m`'s) starts at `(64, 4)` if `b = 0` and `(4032, 4)`
if `b = 1`: the bit equal to `m`'s starts at 1/64.

### Range coder

The decoder's state is a 32-bit `range`, a 32-bit `code` and the read position `pos` in the
stream. Bytes past the stream's end read as 0 (and still count in `pos`).

```
init:       range = 2^32 − 1; code = 0; pos = 0
            repeat 4 times: code = u32(code·256 + next())
next():     b = stream[pos] if pos < len(stream) else 0; pos += 1; return b
normalize:  while range < 2^24: range = range·256; code = u32(code·256 + next())
decide(bound):      # 0 < bound < range
            if code ≥ bound: code −= bound; range −= bound; return 1
            else: range = bound; return 0
```

(`u32` keeps the low 32 bits; on a damaged stream `code` can reach `range` or more, and the
arithmetic above stays as written.) Every bit below is `decide` on a `bound`, then the
cell's update if it has one, then `normalize`.

**Cells** (12-bit). A cell is `(p, n)`: `p`, 1 to 4095, the probability of a 0 bit in
1/4096, and `n`, 0 to 15, how often it was updated. `½` means `(2048, 0)`.

```
bit(cell):      b = decide((range >> 12)·p); update(cell, b); normalize; return b
update(cell, b):
    rate = 131072 // min(2n + 3, 32)        # 65536/(n + 1.5); n = 15: 4096 = 1/16
    if b == 0: p += ((4096 − p)·rate) >> 16
    else:      p −= (p·rate) >> 16
    n = min(n + 1, 15)
```

(`p` stays within 1 to 4095.) A *k-bit tree* is `2^k − 1` cells indexed by node `1 ..
2^k − 1`; it reads `k` bits, most significant first: `node = 1`, `k` times `node = 2·node +
bit(tree[node])`; its value is `node − 2^k`.

**Fixed probabilities.** `bit_at(p)` (`p` 1 to 4095, of a 0, in 1/4096; the mixed literal
models' bits) is `decide((range >> 12)·p)`, `normalize`; `static_bit(z)` (`z` 1 to 65535, in
1/65536; the fast layout's approximate copies) is `decide((range >> 16)·z)`, `normalize`.
Neither has a cell to update.

**Fine cells** (approximate copies). A fine cell is `(p, n)`: `p`, 0 to 2^22 − 1, the
probability of a 0 bit in 1/2^22, and `n`, 0 to 12 (a larger `n` counts as 12). `½` means
`(2^21, 0)`.

```
fine_bit(cell): b = decide((range >> 16)·clamp(p >> 6, 1, 65535)); fine_update(cell, b)
                normalize; return b
fine_update(cell, b):
    rate = 131072 // (2·min(n, 12) + 3)      # n = 12: 4854, 1/13.5
    if b == 0: p += ((2^22 − 1 − p)·rate) >> 16
    else:      p −= ceil(p·rate / 65536)
    n = min(n + 1, 12)
```

A fine k-bit tree is a k-bit tree of fine cells read with `fine_bit`.

**Raw bits.** `direct(c)` reads a `c`-bit value, most significant first, in pieces of 16
bits and a last shorter piece:

```
direct(c):
    v = 0
    while c > 0:
        t = min(c, 16); c −= t
        range = range >> t
        x = min(code // range, 2^t − 1)
        code −= x·range
        v = v·2^t + x
        normalize
    return v
```

(So a 20-bit value is a 16-bit piece, then a 4-bit one; pieces are not single bits.)
`uniform(m)` (`m ≥ 1`; the fast layout's approximate copies) is 0 if `m = 1`; else, with
`k = floor(log2 m)` and `short = 2^(k+1) − m`: `x = direct(k)`; the value is `x` if `x <
short`, else `min(2x + direct(1) − short, m − 1)`.

**Frequencies** (soft sources). For a symbol among cumulative frequencies of total `T` (at
most 2^16): `r = range // T`, the point `min(code // r, T − 1)`; the caller picks the symbol
`k` whose `[cum_k, cum_k + f_k)` holds the point, then `code −= r·cum_k`, `range = r·f_k`,
`normalize`.

### Operation cells

All cells are 12-bit. `s` is the operation context (0 to 24), `l = s mod 5` its last class.
A *number* is a set of cells: a 6-bit tree `slot` and, per slot `0..63`, a 4-bit tree
`mant[slot]` (1,023 cells). It reads:

```
number(N):
    slot = tree(N.slot, 6)                 # 0..63
    m = min(slot, 4); raw = slot − m
    node = 1; repeat m times: node = 2·node + bit(N.mant[slot][node])
    v = 2^slot + (node − 2^m)·2^raw + direct(raw)
    return v − 1                           # 0 .. 2^64 − 2
```

(A slot below 4 uses only the top `slot` levels of its tree.) With soft sources (model flag
bit 6) a fresh distance reads `number_above(N)`: as `number`, but with `q = min(raw, 4)` it
reads `direct(raw − q)` and returns `lo = 2^slot + (node − 2^m)·2^raw + direct(raw − q)·2^q`
(not less one); if `q = 0` the distance is `lo`, else `lo + k` for the candidate `k` that
bit 6 codes (model flag bit 6, Separated layout; none live: corrupt).

The cells:

| cells | count | read by |
|---|---|---|
| `copy_flag[f][s]`, `f` = class of the byte before: 0 `a`–`z` `A`–`Z` `_`, 1 `0`–`9`, 2 space, tab, newline, 3 other | 4 × 25 | copy flag |
| `copy_flag_bin[k][s]`, `k` 0 to 24 (model flag bit 1) | 25 × 25 | copy flag |
| `is_rep0[s]`, `is_rep[s]`, `is_target[s]`, `is_delta_rep[s]` | 25 each | copy kind |
| `rep_index[l]` | 5 2-bit trees | repeat index |
| `sign[0]`, `sign[1]` | 2 | fresh base copy |
| `base_dist`, `target_dist` | numbers | fresh distances |
| `len[0..3]` (cursor, other repeat, base, target) and `len_target_rep` | numbers | lengths |
| `lit_run[l]` | 5 numbers | separated literal runs |
| `is_target_rep[s]`, `is_target_again[s]`, `is_target_old[s]`, `is_target_near[s]` | 25 each | target distance |
| `target_old_index`, `target_near_index` | 2-bit trees | target distance |
| `target_near_below` | 1 | target distance |
| `target_near_gap` | 4-bit tree | target distance |
| `len_rest[c]`, `len_predicted[i][c]` (`c`: 0 cursor, 1 other repeat incl. the diagonal, 2 base; `i`: prediction 0 or 1) | 3, 2 × 3 | predicted lengths |
| `is_word[s]`, `word_rank` (number), `word_form` (4-bit tree) | | words (bit 5) |

Starting values: the trained priors, `operation-priors.tsv` (12,546 values, by index), go to these
cells in this order, each tree's cells by node `1 ..`, each number's `slot` tree then
`mant[0]` to `mant[63]`: `copy_flag[0][0..25]`, `is_rep0`, `is_rep`, `is_target`,
`rep_index[0..5]`, `sign[0]`, `sign[1]`, `base_dist`, `target_dist`, `len[0..4]`,
`lit_run[0..5]`, `is_target_rep`, `is_delta_rep`, `copy_flag[1]`, `copy_flag[2]`,
`copy_flag[3]`, `is_target_old`, `target_old_index`, `len_target_rep`. A value `v ≠ 0` makes
the cell `(v, 2)`; `v = 0` leaves it at `½` (`(2048, 0)`). Then every `copy_flag_bin[k]`
starts as a copy of `copy_flag[3]` (the flags after "other" bytes, counts included);
`is_target_again[*]` at `(3950, 2)`; `is_target_near[*]` at `(3900, 2)`;
`len_predicted[*][*]` at `(3800, 2)`; `len_rest[*]` at `(4064, 2)`. `target_near_index`,
`target_near_below`, `target_near_gap`, `is_word`, `word_rank` and `word_form` start at `½`.

### Operations

Setup for a stream of `new_len` bytes (model flags `F`: 0 for the inline layout, the literal
count for the separated layout's inline modes): `binary = F bit 1`; `arm64 = binary` and the
base is ARM64 code (as for approximate copies); `near = not F bit 3`; `words = F bit 5`;
`soft = F bit 6`; `approx` = the separated mode is 5 or 6; `predicting = not approx and not
binary and near`; `rest_on = true`. The state starts as in Shared operation model.

```
inline stream:
    while len(out) < new_len:
        if pos > len(stream) + 8: truncated
        b1 = out[-1] if out else 0;  b2 = out[-2] if len(out) ≥ 2 else 0
        if binary:
            k = 5·BC(b1) + (st.pos mod 4 if arm64 else BC(b2))
            flag = copy_flag_bin[k][st.ctx]
        else:
            flag = copy_flag[f(b1)][st.ctx]
        if bit(flag):
            copy()
            if approx and the copy was base-sourced: its approximate part (Approximate copies,
                modes 2 to 6)
        else:
            a literal (Literals, above); st.literals(1)
    the end test (above)
```

`BC` is the binary class (`small-tables.tsv` `codec.BINARY_CLASS`): 0 `00`; 1 `FF`; 2 `01`–`0F`; 3 `10`–`7F`; 4 `80`–`FE`. `f` is the
class of the `copy_flag` table. The bytes before are this stream's output only (0 at its
start). A literal's matched byte (Literals, above) is, in the state's terms: none if
`after_word` or the last class is 0; for last class 4, the output byte `target_dist` back;
else `base[last_end]` (none past the base).

A copy, in both layouts (`s = st.ctx`, `l = s mod 5`, `rem = new_len − len(out)`):

```
copy():
    if bit(is_rep0[s]):
        src = Rep(0); o = reps[0]
        n = predicted(o, 0, 1);  if n is none: n = number(len[0]) + 1
    elif bit(is_rep[s]):
        i = tree(rep_index[l], 2) + 1                   # 1..4
        if i == 4 and run == 0: corrupt
        src = Rep(i); o = reps[i] if i < 4 else last_end + run
        n = predicted(o, 1, 1);  if n is none: n = number(len[1]) + 1
    elif bit(is_target[s]):
        if words and bit(is_word[s]):
            rank = number(word_rank); form = tree(word_form, 4)
            if rank has no word, form does not exist for it (Static dictionary),
               or the word is longer than rem: corrupt
            append the word; st.word(its length); return
        d = target_distance()
        if d ≠ 0 and d == target_dist: n = number(len_target_rep) + 1
        else:                          n = number(len[3]) + 3
        if d == 0 or d > len(out) or n > rem: corrupt
        append n bytes copied from d back (overlapping copies repeat bytes)
        st.apply(Target(d), n); return
    elif the repeat delta position exists and bit(is_delta_rep[s]):
        o = reps[0] + delta; src = Base(o)
        n = predicted(o, 2, 4);  if n is none: n = number(len[2]) + 4
    else:
        back = bit(sign[1 if l == 0 else 0])            # 1: before the cursor
        dist = number_above(base_dist) with soft, else number(base_dist) + 1
        if back: if dist > reps[0]: corrupt;  o = reps[0] − dist
        else: o = reps[0] + dist
        if the repeat delta position exists and o is it: corrupt    # is_delta_rep codes it
        src = Base(o)
        n = predicted(o, 2, 4);  if n is none: n = number(len[2]) + 4
    if n > rem: corrupt
    if o + n > len(base): corrupt
    append base[o .. o + n]; st.apply(src, n)
```

The length coder follows the distance's value, not how it was coded: a fresh, older or near
distance equal to `target_dist` takes `len_target_rep`. With soft sources the base candidates
are those of bit 6 from `reps[0]` in direction `back`.

```
target_distance():
    if bit(is_target_rep[s]): return target_dist
    if the again distance a exists and bit(is_target_again[s]): return a
    if older[0] ≠ 0 and bit(is_target_old[s]):
        k = tree(target_old_index, 2)
        if k == 3 or older[k] == 0 or older[k] is the again distance: corrupt
        return older[k]
    if near and target_dist ≠ 0 and bit(is_target_near[s]):
        k = tree(target_near_index, 2)
        below = bit(target_near_below)
        g = tree(target_near_gap, 4) + 1
        r = target_dist if k == 0 else older[k − 1]
        if r == 0: corrupt
        if below: if g > r: corrupt;  return r − g      # 0 is corrupt after the length
        return r + g
    if soft: d = number_above(target_dist)               # candidates of bit 6 in the output
    else: d = number(target_dist) + 1
    (a near code's value, r ∓ g, is then d too)
    if d == target_dist or d is the again distance
       or (older[0] ≠ 0 and d is in older)
       or (near and target_dist ≠ 0 and near_target(d) is not the code read: (k, g − 1, below)
           for a near code, none for a fresh distance): corrupt
    return d
```

A target distance takes the first form in the order repeat, again, older, near, fresh that is
available and codes it: an older code equal to the again distance is corrupt, and so is a near
or fresh distance equal to `target_dist`, to the again distance or (with `older[0] ≠ 0`) to an
older one. `near_target(d)` is the recent distance `r` (`target_dist`, then `older[0..2]`, index
`k` 0 to 3) of at least 1024 with `1 ≤ |r − d| ≤ 16`, the smallest `|r − d|` and then the lowest
`k`; a near code is valid only where it is that one, and a fresh distance only where there is
none.

**Predicted lengths.** `predicted(o, c, m)` is read for every base-sourced copy from `o`,
after its source and before its length (`c` its class: 0 cursor, 1 other repeat or diagonal,
2 base; `m` its least length: 1 for repeats, 4 for base copies):

```
predicted(o, c, m):
    rest = new_len − st.pos
    if rest_on and rest ≥ 16 and bit(len_rest[c]): return rest
    if not predicting: return none
    r = (last_end, o − last_end) if last_end < o ≤ last_end + 64
        else removed if removed's length > 0 else none
    if r is none: return none
    for i, x in (0, 0), (1, 4):            # prediction i, with x bytes before the removed text
        if i == 0 and r.length < 2: continue
        if r.start < x or r.start + r.length > len(base): continue
        f = o + max(m − x, 0); t = min(f + 65536, len(base))
        if f ≥ t: continue
        if bit(len_predicted[i][c]):
            key = base[r.start − x .. r.start + r.length]
            j = the least j ≥ f with j + len(key) ≤ t and base[j .. j + len(key)] == key
            if there is none: corrupt
            return j + x − o
    return none
```

Where `rest_on` and `rest ≥ 16` and `len_rest[c]` read 0, a copy whose length (predicted or
coded) is `rest` is corrupt.

The removed text `r` is what `removed` would become for this copy: the copy ends where that
text (with `x` bytes before it) occurs next, so an edit made again further on costs one flag.
Whether a prediction exists does not depend on the search; a decoder searches only for a
prediction whose flag is set. `rest_on` (the flag that the copy runs to the end of the
stream) holds in the inline layout and the separated layout's inline modes, whatever the
model flags, approximate copies included; it is off in the separated layout's other modes.
`predicting` holds in the inline layout and the inline modes where model flag bits 1 and 3
are clear and the mode is not 5 or 6, and in the separated layout's mode 0; it is off in
modes 1 to 4.

## Separated layout

A varint `h` (a varint as everywhere, up to 64 bits); the mode is `h mod 8`, `c = h >> 3`. In
the inline modes (5, 6, 7) `c` holds the model flags (below) and the rest of the delta (or
segment body) is an inline stream with them. In the other modes `c` is the literal count (more
than the new length: corrupt), and the `c` literals follow at once as *literal blocks*
(Literal blocks, below; none when `c` is 0). The blocks have no length field: where they end
is known only by decoding them. All blocks are decoded before the operation stream starts, so
a block's error comes before any error in the operations. A block reads from the rest of the
body and nothing else, so it is truncated only where it reads past the body's end. The rest
of the body, from the byte after the last block's last byte read (or right after the varint
when `c` is 0), is the operation stream, to the end: a range-coded stream like the inline one
(same coder, cells, starting values and end test), with no copy flag and no words, soft
sources or binary contexts, `rest_on` off, near codes and predictions only in mode 0. Each
copy is preceded by the length of the literal run before it:

```
separated operation stream (literals L, read from index next = 0):
    while len(out) < new_len:
        if pos > len(stream) + 8: truncated
        run = number(lit_run[st.ctx mod 5])
        if next + run > len(L): corrupt
        if len(out) + run > new_len: corrupt
        mode 1: append (L[next + k] + B(st.last_end + st.run + k)) mod 256, k = 0 .. run − 1,
                B(q) = base[q], 0 past the base
        else:   append L[next .. next + run]
        next += run
        if run > 0: st.literals(run)
        if len(out) == new_len: break
        copy()                                  # as in the inline layout's Operations
        modes 2 to 4, after a base-sourced copy: its approximate part (Approximate copies,
            modes 2 to 6)
    if next ≠ len(L): corrupt
    the end test (Inline layout)
```

So the stream ends with the copy or the literal run that reaches the new length: a run that
reaches it is coded (the final run), and no run of 0 follows a copy that reaches it. A new
length of 0 reads nothing. Modes:

- `0`: the literals are the bytes.
- `1`: the k-th literal of a run is stored as `byte - base[last_end + run + k]` (wrapping; 0
  past the end of the base): bsdiff's add bytes, for recompiled code whose addresses moved.
- `2` and `3`: raw literals, and base copies are *approximate* (see "Approximate copies,
  modes 2 to 6" below); mode 3's flags also look at the base byte after.
- `4`: as `2`, with *clusters* (records that change in the same places, e.g. archive
  headers), without the "predicting" bit, page maps or words (see "Approximate copies, modes 2
  to 6").

- `5` and `6`: approximate copies as in `2` and `3`, but no literals are stored separately
  and the rest is coded like the inline layout (copy flags, literals in their order-1 model),
  with each base copy's approximate part (exact bit, flags, differences, words) right after
  it. For heavily changed code, whose many literals the separate order-0 stream codes poorly.
- `7`: the inline layout as it is, behind this header, with at least one model flag: mode 7
  with flags 0 is corrupt (that is the inline layout, `0` in the coded header).

In the inline modes (`5`, `6`, `7`) the literal count holds model flags. A count of 128 and
above is an unsupported version: such counts are kept for later versions, the literal coder's
one way to grow without a new first byte. Bit 2 or bit 4 without bit 0 is corrupt, and so are
flags 0 in mode 7. A decoder
without context mixing reports bit 4 as a missing feature. Their effects on the operation
stream are given in Operations (Inline layout): bit 1 the copy flag's cells and `predicting`,
bit 3 `near` and `predicting`, bit 5 words, bit 6 `number_above`; bits 0, 2 and 4 change only
the literal model. Every model below starts afresh with each stream:

- bit 6, **soft sources** (encoders set it at levels 4-6): a fresh base distance (after its
  sign) and a fresh target distance (the number coder's case, not repeat, again, older or
  near) read the slot, the modeled mantissa bits and the raw bits but the lowest `m = min(raw,
  4)` as before. If `m = 0` that is the distance and nothing below happens. Otherwise
  let `lo` be the distance with its lowest `m` bits 0. The distance is `lo + k`, where
  candidate `k` (0 to `2^m − 1`) is coded as follows. Candidate `k`'s position is `q_k = pos −
  (lo + k)` in the output for a target copy (`pos` the stream's output so far), live if `q_k ≥
  0`; and `q_k = cursor − (lo + k)` (sign backward) or `cursor + (lo + k)` (forward) in the
  base for a base copy, live if `0 ≤ q_k <` base length. Each live candidate has a cell (0 to
  97) from its source (the output or the base):

      b1 = source[q_k - 1] if q_k > 0 else 0x0A
      cell = 49*(b1 == before) + 7*cls(b1) + cls(source[q_k])

  where `before` is the stream's last output byte (0x0A at the start) and `cls` is 0 for
  `a`-`z`, 1 `A`-`Z`, 2 `0`-`9`, 3 space or tab, 4 0x0A, 5 0x80-0xFF, 6 any other byte
  (`small-tables.tsv` `soft.CLASS`; `soft.CLASS7` is 7 times it). With
  `w_k` the weight of candidate `k`'s cell (0 if not live), `c_k = w_0 + … + w_{k−1}` and `W =
  c_{2^m}` (`W = 0`: corrupt), `k` is read as the symbol whose `[c_k, c_k + w_k)` holds the
  point among frequencies of total `W` (Frequencies, in Range coder).

  Target distances and base distances each have a set of state: per cell `s[c] = n[c] = 16`,
  `weight[c] = 256`, and a counter `coded = 0`. After a candidate is decoded, with live
  candidates `a..b−1` (a run of consecutive `k`):

      for k in a .. b-1:                      # increasing k
          n[cell_k] += 1
          if n[cell_k] == 65536: n[cell_k] //= 2; s[cell_k] = (s[cell_k] + 1) // 2
      q = cell of the decoded candidate
      s[q] += b - a
      coded += 1
      for c in (all 98 cells if coded % 16 == 0 else [q]):
          weight[c] = clamp(s[c] * 256 // n[c], 1, 4095)

- bit 5, **dictionary words** (encoders set it for text with at least 8 words; fewer did not
  pay for the 2 header bytes): target copies may be words (see the inline layout).

- bit 3, **exact target distances**: no near codes for target distances (encoders set it for
  binary data, whose near distances cost more than they saved).

- bit 1, **binary contexts** (encoders use them in heavily changed binary segments):
  - the copy flag is `copy_flag_bin[5·BC(b1) + BC(b2)][ctx]` (Operations: `b1`, `b2` the bytes
    one and two before, 0 before the start; `BC` 0 `00`, 1 `FF`, 2 `01`–`0F`, 3 `10`–`7F`, 4
    `80`–`FE`). These flags start from the trained flags after "other" bytes.
  - a literal at a position inside an x86-64 32-bit field has the key `s·256` of its field
    slot `s` instead of the byte before (see Literals): its tree is shared by the slot, and
    seeded as the order-1 tree after byte 0 is. The slot of a position `i`: `k` (1–4) for the
    smallest `k` where the byte at `i − k` is `E8` or `E9`, or is `80`–`8F` with `0F` before
    it; else `4 + k` for the smallest `k` (1–4) where the byte at `i − k` has `(b & C7) == 05`
    and the byte before it is one of `01 03 0B 10 11 12 13 23 28 29 2A 2B 2E 2F 33 38 39 3A 3B
    54 57 58 59 5C 5E 63 6F 7F 80 81 83 85 87 88 89 8A 8B 8D B6 B7 C6 C7 FF`; else 0 (the key
    is the byte before). Bytes before the start of the stream's output count as 0. With the
    mixed model the slot's tree takes the order-1 tree's place; the second tree is unchanged.
  - in ARM64 code (the base is an AArch64 ELF or ARM64 Mach-O image, as for approximate
    copies), both instead use the place `p = i mod 4` of position `i` in its four-byte
    instruction (`i` counted from the start of the segment): the copy flag's class pair is
    the class of the byte before and `p` (`p` in place of the second class: `k = 5·BC(b1) +
    p`, with `p = pos mod 4` of the stream; classes with second part 4 are not used), and a
    literal has the key `(p + 1)·256 + the byte before` (1024 trees) instead of an x86-64
    slot. Without bit 2 the sample is aligned (its chunks start at multiples of four) and
    these trees start from the byte counts of place `p` (`O_p`, see Literals). With bit 2
    they start from all of the wide sample's counts.
- bit 0, the **mixed binary literal model** (levels 5+ use it for binary segments where it
  is smaller; it decodes more slowly). A second tree of 768 cells (the same plain and matched
  cells) per context `5·b2 + class(b1)` (1280 contexts; `b1` the byte before, `b2` the byte
  two before, 0 before the start of the stream's output; `class`: 0 for `00`, 1 `FF`, 2
  `01`–`0F`, 3 `10`–`7F`, 4 `80`–`FE`: `small-tables.tsv` `model.MIX_CLASS`), and a table `M` of 512
  16-bit values,
  `M[g·256 + a·16 + b]` starting at `(((a·256 + 128) + (b·256 + 128)) >> 1) << 4`. A literal
  walks its order-1 table's cells as in Literals (the same node order and match byte), and
  each cell `i` visited codes its bit as follows, where `T[i]` is the order-1 table's cell and
  `U[j]` the second tree's cell:

      p1 = T[i].p                      # T[i] seeded first, as in Literals
      j = i                            # i & 255 with order-2 contexts (bit 2)
      if U[j] unvisited: U[j] = seed2(i, p1)
      p2 = U[j].p
      g = 1 if i >= 256 else 0
      k = g*256 + (p1 >> 8)*16 + (p2 >> 8)
      bit = bit_at(clamp(((M[k] >> 4) + ((p1 + p2) >> 1)) >> 1, 1, 4095))
      M[k] = M[k] + ((65535 - M[k]) >> 6) if bit == 0 else M[k] - (M[k] >> 6)
      update(T[i], bit); update(U[j], bit)

  Without bit 2, `seed2(i, p1)` is `(p1, 0)`.
- bit 2, **order-2 contexts** for the mixed model (level 5 uses them for text in large,
  heavily changed segments, level 6 for all text): the second tree's context is the pair
  `(b1, b2)` (65,536 contexts) instead of `5·b2 + class(b1)`. It has only the 256 plain cells:
  a matched cell `i` uses the plain cell `i & 255`. Both trees learn from the wide sample
  (Literals: `K = 64`, its pairs counted at a quarter). The order-2 followers `G(b2, b1)` are
  the bytes `c[i+2]` of the wide sample's triples `(c[i], c[i+1], c[i+2])` within a chunk with
  `c[i] = b2`, `c[i+1] = b1`, counting the first 65,534 triples, chunk after chunk. A
  second-tree cell first visited from cell `i` with order-1 probability `p1` starts at:

      def seed2(i, p1):
          v = i & 255
          if i >= 256 and v >= 128: return (p1, 0)   # matched eighth bit
          d = floor(log2(v)); w = 256 >> d; lo = (v - 2^d) * w
          t = number of x in G(b2, b1) with lo <= x < lo + w
          z = number of x in G(b2, b1) with lo <= x < lo + w/2
          if t == 0: return (p1, 0)
          return (clamp((z*4096 + p1) // (t + 1), 32, 4064), min(t, 2))

  (A plain cell first visited from a matched cell takes that cell's `i` and `p1`.)
- bit 4, **context mixing** (level 6; only with bit 0): each bit is `bit_at` a probability
  mixed from four models, instead of the table `M`. Per stream, with `L` the stream's new
  length:

      B = clamp(ceil(log2(max(L, 1))) + 5, 16, 22)
      O3[2^B], WD[2^B]: cells, all unvisited
      Wt[48][5]: each set [21845, 21845, 21845, 0, 0]     # 32-bit signed, wrapping
      A[256][33]: A[v][j] = squash((j - 16)*128) * 16      # small-tables.tsv cm.APM_START[j]: 16*P[j], 65520 at 32

  `squash` and `stretch`, with `P` the 33 values of `small-tables.tsv` `cm.SQUASH_POINTS`:

      def squash(x):                       # x in 1/256 units
          if x > 2047: return 4095
          if x < -2047: return 1
          w = x & 127; j = (x >> 7) + 16
          return (P[j]*(128 - w) + P[j+1]*w + 64) >> 7
      stretch(p) = least x in -2047..2047 with squash(x) >= p; 2047 if none (p = 4095)

  Per literal, with `b1`, `b2`, `b3` … `b10` the bytes 1 to 10 before (0 before the start of
  the stream's output):

      c3 = ((b1 | b2 << 8 | b3 << 16) + 1) * 0x2545F491  mod 2^32
      h = 0
      for b in b1, b2, ..., b10:            # nearest first
          if b is not in '0'..'9', 'A'..'Z', 'a'..'z' and b < 0x80: break
          h = ((h ^ lower(b)) * 0x01000193)  mod 2^32    # lower: ASCII A-Z only
      cw = ((h + 0x9E3779B9) * 0x2545F491)  mod 2^32

  Per cell `i` visited (as for bit 0: `p1` from the order-1 cell, `p2` from the second-tree
  cell, both seeded first), with `v = i & 255` and `d = floor(log2(v))`:

      if d < 4: half = 0; id = v
      else:     half = v >> (d - 4); id = (v mod 2^(d-4)) | 2^(d-4)
      a3 = ((((c3 ^ half) * 0x9E3779B1) mod 2^32) >> (36 - B)) * 16 + id
      aw = ((((cw ^ half) * 0x9E3779B1) mod 2^32) >> (36 - B)) * 16 + id
      if O3[a3] unvisited: O3[a3] = seed3(i, p2)
      (p3, n3) = O3[a3]
      if WD[aw] unvisited: WD[aw] = (p3, 0)
      p4 = WD[aw].p
      st = [stretch(p1), stretch(p2), stretch(p3), 256, stretch(p4)]
      set = d + 8*(1 if i >= 256 else 0) + 16*(0 if n3 == 0 else 1 if n3 <= 2 else 2)
      dot = sum of st[k] * Wt[set][k]                  # exact (64 bits suffice)
      pm = squash(clamp(dot >> 16, -2047, 2047))
      s = (stretch(pm) + 2048) * 32; lo = s >> 12; wt = s & 4095
      pa = (A[v][lo]*(4096 - wt) + A[v][lo+1]*wt) >> 16
      bit = bit_at(clamp((pm + 3*pa + 2) >> 2, 1, 4095))
      update O3[a3], WD[aw], the order-1 cell and the second-tree cell with the bit
      z = 1 if bit == 0 else 0
      for k in 0..4: Wt[set][k] = wrap32(Wt[set][k] + ((st[k] * ((z << 12) - pm)) >> 11))
      j = lo + (1 if wt >= 2048 else 0)
      A[v][j] += ((z * 65662) - A[v][j]) >> 7

  The weights are 32-bit two's complement: `wrap32(x)` is `x` reduced modulo 2^32 into
  −2^31 .. 2^31 − 1, on every target and in every build (a decoder must wrap here, never trap or
  saturate); the step itself and the dot product are exact (each step is below 2^12 in size,
  and `dot` fits in 64 bits).

  Matched and plain cells of the same node share the cells of `O3`, `WD` and `A` (keyed by
  `v`). The weight set tells them apart. Cells in different contexts whose hashes meet are the
  same cell; a cell is visited once anything has been coded at its index in this stream.
  `seed3` is `seed2` with `p2` in place of `p1` and the order-3 followers `H(b3, b2, b1)` in
  place of `G`: the bytes `c[i+2]` of the counted wide-sample triples with `i ≥ 1` (a byte
  before them in their chunk), `c[i−1] = b3`, `c[i] = b2`, `c[i+1] = b1`. Without bit 2 there
  is no wide sample: `H` is empty, so `seed3(i, p2) = (p2, 0)`.

### Literal blocks (`rans.rs`)

`n` literals are coded as `ceil(n / 131072)` blocks of `m` literals each: 131072 for every
block but the last, which takes the rest (`n = 0`: no block). Each block is independent.
It is read forwards from one byte cursor, and it ends after the last byte its decoding
reads. No length or end mark is written, and the next block, or whatever follows the blocks,
starts at the next byte. A block is a mode byte, then:

- `0`, *stored*: the `m` literals as they are; corrupt if they are all one byte (that is mode
  `2`), so a stored block of one literal is corrupt.
- `2`, *single byte*: one byte, which every one of the `m` literals equals.
- `1`, *rANS*: a frequency table, four 32-bit states, then the renormalisation bytes,
  decoded by static order-0 rANS with a 12-bit table (`M = 4096`) and four interleaved
  states: literal `i` of the block (from 0) uses state `i mod 4`, and all four share one
  byte stream.
- any other value: corrupt.

**Frequency table.** It covers symbols 0 to 255 in order. A varint `f` (32-bit, see below):
if `f > 0`, it is the next symbol's frequency. If `f = 0`, one plain byte `r` follows, and
the next `r + 1` symbols have frequency 0. The table ends once 256 or more symbols are
covered. It is corrupt if it covers more than 256 (a zero run past symbol 255), if the
frequencies do not sum to exactly 4096, or if one symbol has all 4096 (one distinct byte is
mode `2`). It is also corrupt the moment the running sum passes `2^32 - 1`, before
anything more is read. A sum above 4096 that has not wrapped is refused only once the table
is complete. A zero run is whole: one that ends below symbol 256 followed by `f = 0` is
corrupt. Symbols with a nonzero frequency need not occur in the block.

A table varint is read as 32 bits. It is LEB128 of 1 to 5 bytes and must be in its
shortest form: a varint of more than one byte must not end in a 0 byte, and a 5th byte must
be at most 15 with its high bit clear. Data that ends inside one is truncated. Any other
breach is corrupt.

**Slots.** With `cum[b]` the sum of the frequencies of the symbols below `b`, slot `t`
(0 to 4095) belongs to the symbol `b` with `cum[b] <= t < cum[b] + freq[b]`.

**States.** Four little-endian 32-bit words follow, for states 0 to 3. Each must lie in
`[2^23, 2^31)` or the block is corrupt. All four are read and checked even when `m < 4`.

**Decoding.** All arithmetic is on unsigned 32-bit integers and never wraps: a state stays
in `[2^23, 2^31)` between literals, and a step leaves it at least `2^11`, so at most two
bytes renormalise it.

```
def byte():                         # the block's next byte; none left: Truncated

def varint32():                     # table varints only
    v = 0
    for i in 0..4:
        c = byte()
        v |= (c & 0x7F) << (7*i)
        if c < 0x80:
            if (i > 0 and c == 0) or (i == 4 and c > 15): Corrupt
            return v
    Corrupt                         # 5th byte with its high bit set

def block(m):                       # 1 <= m <= 131072
    mode = byte()
    if mode == 0:
        d = m bytes                 # fewer than m left: Truncated
        if all d equal d[0]: Corrupt
        return d
    if mode == 2: return [byte()] * m
    if mode != 1: Corrupt
    freq = [0] * 256; s = 0; total = 0
    while s < 256:
        f = varint32()
        if f == 0:
            s += byte() + 1
            if s < 256 and the next byte is 0: Corrupt
        else:
            freq[s] = f; s += 1
            total += f
            if total > 2^32 - 1: Corrupt
    if s != 256 or total != 4096: Corrupt
    if any(freq[b] == 4096): Corrupt
    x = [0] * 4
    for j in 0..3:
        x[j] = next 4 bytes, little-endian   # fewer than 4 left: Truncated
        if not (2^23 <= x[j] < 2^31): Corrupt
    out = []
    for i in 0..m-1:
        j = i % 4
        t = x[j] & 4095
        b = the symbol of slot t
        x[j] = freq[b] * (x[j] >> 12) + t - cum[b]
        while x[j] < 2^23:
            x[j] = (x[j] << 8) | byte()
        out.append(b)
    if x != [2^23] * 4: Corrupt
    return out

def blocks(n):
    out = []
    while n > 0:
        m = min(n, 131072); out += block(m); n -= m
    return out
```

After the block's last literal every state must be `2^23` (each state starts there in the
encoder, which codes the block from its last literal back; states of lanes no literal uses
included), else the block is corrupt. Nothing requires that a following byte be left unread
or be read: the callers' end tests (the operation stream here, the `C` bytes in the fast
layout's approximate form) check that.

Informative, the encoder: a block is rANS unless it has one distinct byte (mode `2`) or the
stored form is no larger (mode `0`). The fast layout's approximate form stores a block unless
rANS saves at least `1 / JOIN_MARGIN` of it. Frequencies are `max(1, count * 4096 / m)`
rounded down, and the most frequent byte (the first one on a tie) takes up the difference
to 4096. When it cannot give up the whole excess, passes in symbol order lower each
frequency above 1 by 1 (that byte's own included) until it can. Any table that meets the
rules above decodes.

### Approximate copies, modes 2 to 6

In modes 2 to 6 every base copy (a copy that is not a target copy or a word) is followed in the
range-coded stream, right after its operation (in modes 2 to 4 the separated stream's copy,
in modes 5 and 6 the inline layout's), by its *approximate part*. One model per
stream, set up when the stream starts; all of its state carries from copy to copy (exact
copies, literals and target copies leave it as it is). Notation: `src` is the copy's base
position, `at` its output position counted from the first byte this stream rebuilds (in a
segmented delta, from its segment's first byte), `len` its length, `shift = (at − src) mod
2^32`; copy offset `k` is base position `q = src + k` and output position `p = at + k`.
`out` is the output so far: the copy's base bytes are in place when its part is decoded.
`u32(x, i)` is the little-endian 32-bit word at `x[i..i+4]`; `s32(v)` is `v` as a signed 32-bit
number; `>>` of a signed number rounds down.

**Bits.** Flags, tree nodes and difference bits here are fine bits (Fine cells, in Range
coder): `fine(x)` is `fine_bit` on fine cell `x`, and `tree2`, `tree4`, `tree7`, `tree8` read
fine k-bit trees. The "predicting" and "exact" bits are 12-bit adaptive cells (`bit12`: `bit`
on a cell, Range coder), not fine ones; `predicting_prob`, `exact_prob[0]` and
`exact_prob[1]` start at ½.

**State.** All fine cells at ½ (`(2^21, 0)`); `last_exact`, `started`, `predicting`, `last_hit`,
`last_relative`, `last_mapped`, `prev_changed` false; `prev_diff = lead_diff = 0`; the last
three change positions `c0 = c1 = c2 = 0`; `pending` none; two lists of 128 32-bit values, all
0 (index 0 the newest); the page maps empty (below). Tables of fine cells:

    changed[4096·C]      flags; C = 13 if the base is ARM64 (ARM64 bases) with code ranges,
                         else 5 if it has x86-64 code ranges, else 1; mode 4: changed[4096·16]
    diff[768]            8-bit trees
    word_hit[2], word_align (2-bit tree), word_index[2] (7-bit trees), word_relative[512],
    word_mapped[8], word_which[2], word_exact[2], corr_sign[2], corr_length[2] (4-bit trees),
    corr_bits[512]
    mode 4 also: same[2], as_predicted; a number of its own (a *number* as in Operation
    cells, Inline layout; its 12-bit cells at ½); cluster_start none; cluster[256],
    prev_cluster[256], history[256] all 0; key none

**Contexts.** With `before = base[q−1]` (0 if `q = 0`) and `after = base[q+1]` (0 past the
base's end):

    flag(k):  a      = before                                  (modes 2, 4, 5)
                       (before & 0xF0) | (after >> 4)          (modes 3, 6)
              g      = p − c0
              period = 2·(g == c0 − c1) + (g == c1 − c2)
              pred   = predicting and a page map predicts a change of the word at q (below)
              cls    = the field class of q (x86-64 bases, ARM64 bases; 0 without code ranges)
              return ((2a + prev_changed)·4 + period) + 2048·pred + 4096·cls
    diff_ctx(q): if prev_changed: 2·prev_diff + (before + prev_diff > 255)
                 else:            512 + ((lead_diff & 0xF0) | (before >> 4))
    record(p, d):                     # after every byte the model codes, d its difference
        if d != 0:
            if c0 + 1 != p: lead_diff = d
            (c0, c1, c2) = (p, c0, c1); prev_diff = d
        prev_changed = (d != 0)

"Previous byte" is the last byte the model coded, in whatever copy (so at a copy's start
`prev_changed` is the state the last inexact copy left). At the first copies `c0 = c1 = c2 = 0`
are not changes: a byte at `p = 0` has `period = 3`, and a change at `p = 1` before any other
keeps `lead_diff = 0`.

**A copy's part** (modes 2, 3, 5, 6; mode 4 below):

    if not started: started = true; predicting = bit12(predicting_prob)     # not in mode 4
    e = bit12(exact_prob[last_exact]); last_exact = e
    if e: done
    pending = none; k = 0
    while k < len:
        learn(k)
        if prev_changed:
            ch = fine(changed[flag(k)])
        else:
            while k < len and not fine(changed[flag(k)]): k += 1    # nothing else changes
            if k == len: break
            ch = true
            learn(k)
        d = 0
        if ch:
            if not prev_changed:                     # the first change of a field
                hit = fine(word_hit[last_hit]); last_hit = hit
                if hit:
                    a = tree2(word_align); s = k − a
                    if s < 0 or s + 4 > len: corrupt
                    w = word_difference(src + s)
                    maps_learn(src + s, w)
                    W = (u32(base, src + s) + w) mod 2^32
                    x = u32(out, at + s) XOR W       # the output as it is now
                    if x == 0 or (lowest set bit of x) // 8 != a: corrupt
                    out[at+s .. at+s+4] = W little-endian
                    for j in k .. s+3: record(at + j, (out[at+j] − base[src+j]) mod 256)
                    k = s + 4; continue
                pending = k                          # replaces an earlier one not yet learned
            d = tree8(diff[diff_ctx(q)])
            if d == 0: corrupt
            out[p] = (out[p] + d) mod 256
        record(p, d); k += 1
    learn(len)

    learn(m):  if pending = s and s + 4 <= m:
                   pending = none
                   d = (u32(out, at + s) − u32(base, src + s)) mod 2^32
                   push(0, d)
                   push(1, t) for the target shift t: (d + shift) mod 2^32; on ARM64 bases the
                       branch target shift (ARM64 bases), none for other words
                   maps_learn(src + s, d)
    push(l, x): remove the first entry x of list l if there is one, else its entry 127; then
                insert x at index 0

A field whose word does not end within its copy is never learned, nor is one whose word is
not complete when the next field coded byte by byte starts.

    word_difference(q):              # q = src + s; r, b the page maps' predictions (below)
        if (r or b) and fine(word_mapped[4·(r is some) + 2·(b is some) + last_mapped]):
            last_mapped = true
            m = fine(word_which[last_relative]) if r and b else (b is some)    # 1: absolute
            v = b if m else r
            if fine(word_exact[m]): return v
            neg = fine(corr_sign[m]); n = tree4(corr_length[m])
            mag = 1
            for i = n−1 down to 0: mag = 2·mag + fine(corr_bits[(16m + n)·16 + i])
            return (v − mag if neg else v + mag) mod 2^32
        last_mapped = false
        rb  = base[q−1] (0 if q = 0); on ARM64 bases base[q+3]
        rel = fine(word_relative[2·rb + last_relative]); last_relative = rel
        i   = tree7(word_index[rel]); t = entry i of list rel; move it to index 0
        if not rel: return t
        return (t − shift) mod 2^32;  on ARM64 bases the branch word difference for t
               (ARM64 bases), or 0 if none (the word then comes out unchanged: corrupt)

**Page maps** (after Zucchini's reference tables). `E` is the base length, or an x86-64 base's
target end (x86-64 bases). The relative map `rel` has `(E >> 12) + 2` entries, each unset or a
32-bit value; the absolute map `abs` has 4096 slots, each empty or `(page, d)`. For the base
word `v = u32(base, q)` (no prediction and no learning if `q + 4` exceeds the base), on a copy
with `shift`, with `T = q + 4 + s32(v)`, `page = (v >> 12) + 1` (unsigned) and `slot = ((page ·
0x9E3779B1) mod 2^32) >> 20`:

    relative prediction: if T >= 0, T >> 12 <= E >> 12 and rel[T >> 12] holds t:
                         (t − shift) mod 2^32 if that is not 0, else none
    absolute prediction: d if abs[slot] = (page, d) and d != 0, else none
    maps_learn(q, d):    if T >= 0 and T >> 12 <= E >> 12: rel[T >> 12] = (d + shift) mod 2^32
                         abs[slot] = (page, d)

ARM64 bases replace the relative prediction and learning (ARM64 bases); the absolute map is the
same. `pred` in `flag` is 1 if either prediction exists for the word at `q` with `shift = (p −
q) mod 2^32` (the copy's).

**Mode 4: clusters.** No "predicting" bit, page maps, words or field classes; the copy's part,
after its "exact" bit:

    k = 0
    while k < len:
        p = at + k
        if cluster_start is none or p − cluster_start >= 256:
            g = predicted_gap(q, len − k)
            if g is some and fine(as_predicted): gap = g
            else:
                n = number(own number coder)
                if n == 0: break                     # no further change in this copy
                gap = n − 1
            if gap >= len − k: corrupt
            if gap > 0: prev_changed = false
            k += gap
            d = change(src + k, cluster[0] if cluster_start is some else 0)
            out[at+k] = (out[at+k] + d) mod 256
            for o in 0..255: history[o] = ((history[o] << 1) | (prev_cluster[o] != 0)) & 7
            prev_cluster = cluster; cluster = all 0; cluster_start = at + k; cluster[0] = d
            record(at + k, d)
            key = base[src+k−4 .. src+k+4] if src + k >= 4 and src + k + 4 <= base length,
                  else none
            k += 1; continue
        o = p − cluster_start
        ch = fine(changed[16·flag(k) + 2·history[o] + (prev_cluster[o] != 0)])
        d = 0
        if ch:
            d = change(q, prev_cluster[o]); out[p] = (out[p] + d) mod 256; cluster[o] = d
        record(p, d); k += 1

    change(q, g):  if g != 0 and fine(same[prev_changed]): return g
                   d = tree8(diff[diff_ctx(q)]); if d == 0: corrupt; return d
    predicted_gap(q, left): none if key is none; else the first m with
                   max(q, 4) <= m < min(q + min(left, 65536), base length − 4)
                   and base[m−4 .. m+4] = key: m − q; none if there is no such m

`flag` here has `pred = cls = 0` and `a = before`.

## Fast layout (static tables)

The body of a fast-layout delta (the bytes after the coded header's varint; for a segment, its
body) is one or more tANS streams (`fse.rs`). Where the new data is empty the body is empty (any
byte there is corrupt) and nothing below applies.

**Streams and the backward reader.** A stream of `L` bytes `d[0..L)` has bits numbered
`j = 0 .. 8L − 1`, bit `j` being `(d[j >> 3] >> (j & 7)) & 1` (least significant bit of the first
byte first). The encoder writes fields forwards, each value's bit `i` at stream bit `p + i`, and
ends with one marker bit `1` and zero bits to the byte. The decoder reads backwards from the
marker:

    open(d):                          # d: the stream's bytes
        if L == 0: raise Truncated
        if d[L-1] == 0: raise Corrupt
        R = 8*(L-1) + floor(log2(d[L-1]))     # bits 0..R-1 are unread; the marker is bit R
        overrun = false
        state = read(10)
        if overrun: raise Truncated
    read(n):                          # n <= 64
        if n > R: overrun = true; R = 0; return 0     # the whole field reads as 0, see Errors
        R -= n
        return sum(bit(R + i) << i for i in 0..n)     # bit R+n-1 is the field's top bit
    ended(): return not overrun and R == 0 and state == 0

A field of `n` bits therefore keeps its bit significance: read backwards, its most significant
bit comes first. (A field longer than 32 bits is written as its low 32 bits, then the rest; read
backwards, high part first, it is the same as one `n`-bit field.)

**Tables.** All tables have 1024 states. A table is a list of `(symbol, f)` pairs in ascending
symbol order, every `f >= 1`, the `f` summing to 1024. Its decoding rows:

    place = 0
    for (s, f) in pairs:                      # ascending symbols
        for c in place .. place + f - 1:
            spread[(c * 643) & 1023] = s      # 643 = 512 + 128 + 3; every symbol alike,
        place += f                            # frequency 1 included (no special states)
    count[s] = f for each pair
    for u in 0 .. 1023:                       # states in ascending order
        s = spread[u]; x = count[s]; count[s] += 1          # f <= x < 2f
        nb = 10 - floor(log2(x))
        row[u] = (s, nb, (x << nb) - 1024)                 # symbol, bits, next-state base

Decoding a symbol with table `T`:

    (s, nb, base) = T.row[state]
    state = base + read(nb)
    return s

There is no other state arithmetic: one `state` (0..1023) per stream is shared by every table
read from that stream, and raw bits lie between symbols in the same stream. A stream must end in
the state encoders start from: after its last symbol `state` must be 0, else corrupt. A stream
ends where every bit is read: `ended()` must hold at the end (below).

**Header.** After `open`, in this order:

    set = read(2); approximate = false
    if set == 3:
        set = read(2)
        if set == 3: decode the second form (below) from here, same stream; stop
        approximate = true                      # "Approximate copies in the fast layout"
    (fitted, words) = read_groups()
    if approximate:
        if words: raise Corrupt
        read the approximate header ("Approximate copies in the fast layout")

Groups `g` (0 runs, 1 sources, 2 lengths, 3 literals), their contexts, alphabets (symbols
`0 .. A − 1`), escape symbol `A`, and the escape's raw width:

| g | group | contexts | alphabet A | escape | escape bits |
|---|---|---|---|---|---|
| 0 | runs | 6 | 136 | 136 | 8 |
| 1 | sources | 7 | 416 | 416 | 9 |
| 2 | lengths | 6 | 137 | 137 | 8 |
| 3 | literals | 48 | 256 (268 with words) | 256 (268) | 8 |

With words, rank codes use one more static table, of 32 codes (escape 32, never valid).

    read_groups():
        fitted = none for every group; words = false
        if read(1) == 0: return (fitted, false)
        mode[0] = read(2)
        if mode[0] == 3: return (fitted, true)  # words; every table static
        mode[1] = read(2); mode[2] = read(2); mode[3] = read(2)
        if mode[3] == 3: words = true; mode[3] = read(2)
        for g in 0..3:
            A = alphabet of g (268 for literals if words)
            if mode[g] == 0: pass                       # static tables
            elif mode[g] == 1: fitted[g][all contexts] = read_table(A)
            elif mode[g] == 2:
                for c in 0 .. contexts(g) - 1:
                    if read(1) == 1: fitted[g][c] = read_table(A)   # else: static
            else: raise Corrupt                         # 3 here
        return (fitted, words)

    number():                                   # 8-bit varint groups
        v = 0
        for shift in 0, 7, 14, ..., 56:         # at most 9 groups
            b = read(8)
            v |= (b & 0x7f) << shift
            if b & 0x80 == 0:
                if shift > 0 and b == 0: raise Corrupt          # not the shortest form
                return v                        # (a value past the address space: Corrupt)
        raise Corrupt

    read_table(A):                              # a fitted table: no escape
        n = number(); if n == 0 or n > A: raise Corrupt
        next = 0; sum = 0; pairs = []
        repeat n times:
            s = next + number()                 # gap from the previous symbol + 1 (from 0)
            f = number() + 1
            if s >= A or f > 1024: raise Corrupt
            pairs.append((s, f)); sum += f; next = s + 1
        if sum != 1024 or overrun: raise Corrupt
        return pairs

**Static tables.** Table set `set` (0, 1, 2) gives per group and context a list of trained
pairs, ascending, summing to 1023 or empty: the records of `fast-frequencies.tsv` with that
`set`, `group` and `context` (none listed: empty). Its static
table is those pairs, then `(A, 1)` (the escape), or `(A, 1024)` alone for an empty list (only
lengths context 0, which no copy uses). With words the static literal table of context `c` is
instead: the trained byte pairs, each `f` replaced by `max(1, (f * F) >> 16)` with `F = ((1023
− W) << 16) // 1023` and `W` the sum of the 12 word frequencies `WORDS[set][c][k]` of
`fast-word-frequencies.tsv` (`set`, `context` `c`, `form` `k`), except that the first pair (lowest symbol) with the largest replaced value
takes `1023 − W − (sum of the other replaced values)`; then `(256 + k, WORDS[set][c][k])` for
forms `k = 0..11` (every one at least 1); then `(268, 1)`. The rank table is
`fast-word-ranks.tsv` (32 pairs `(code, frequency)`) then `(32, 1)`. The table a context decodes with is its
fitted table if `read_groups` gave one, else its static one; ranks are always static.

**Values.** Runs, lengths, distances and ranks are *length-like*: a code, then raw bits.

    extra(code) = 0 if code < 16 else ((code - 16) >> 1) + 3
    value(code, raw) = code if code < 16 else
                       (1 << b) | (((code - 16) & 1) << (b - 1)) | raw,  b = ((code - 16) >> 1) + 4
    escaped(table, A, w):  s = symbol(table); return read(w) if s == A else s
                           # the value read: Corrupt if a pair (v, f) of the table lists it

An escape stands only for a symbol its table cannot code: a raw value after an escape that the
table lists is corrupt (here and at every `read(8|9) if s == escape` below).

Operation state: the shared operation model's `reps`, `last_end`, `run`, `kind`, `delta`,
target distance and older target distances, starting as that section says (`reps[0]` the
stream's starting cursor, 0 for an unsegmented delta). A copy's `kind_of` is 1 for `Rep(0)`, 3 the
diagonal, 2 another repeat, 4 a base copy, 5 a target copy. `out` is this stream's output so far.
`last` is true outside the approximate layout.

    left = new_len
    while left > 0:
        if overrun: raise Truncated
        code = escaped(runs[kind], 136, 8)
        if code >= 136: raise Corrupt
        run = value(code, read(extra(code)))
        if run > left: raise Corrupt
        if run > 0:
            literals(run)                       # approximate layout: from its literal stream
            st.run += run; left -= run
        if left == 0: break
        ctx = 0 if run > 0 else 1 + kind
        (s, nb, base) = sources[ctx].row[state]
        if last and s == 415:                   # not taken: its bits, zeros, are not stored
            state = base; copy base[len(base) - left ..] (Corrupt if left > len(base)); break
        state = base + read(nb)                 # the symbol is taken
        code = read(9) if s == 416 else s       # read(9): Corrupt if sources[ctx] lists it
        if code < 4: src = Rep(code)
        elif code == 4: src = diagonal (Corrupt if run == 0)
        elif code == 5: src = Base(reps[0] + delta) (Corrupt if delta == 0 or that is below 0)
        elif code == 6: src = Target(target distance) (Corrupt if it is 0)
        elif code < 415:
            k, lc = divmod(code - 7, 136)
            v = value(lc, read(extra(lc))) + 1
            src = Base(reps[0] + v) if k == 0 else Base(reps[0] - v) if k == 1 else Target(v)
                                                # reps[0] - v below 0: Corrupt
        elif code == 415 and last: copy as above; break     # an escaped 415
        else: raise Corrupt                     # 415 in the approximate layout, 417..511
        (s, nb, base) = lengths[kind_of(src)].row[state]
        copies += 1                             # copies decoded, from 0, this one included
        if last and s == 136: len = left; state = base   # not taken: its bits, zeros, are not stored
        else:
            state = base + read(nb)
            code = read(8) if s == 137 else s   # read(8): Corrupt if the table lists it
            if code == 136: len = left
            elif code < 136: len = value(code, read(extra(code))) + 1
            else: raise Corrupt
        rest_code = left > 16 or (last and copies < 256)
        if 136 was read (either way) and not rest_code: raise Corrupt
        if an explicit len == left and rest_code: raise Corrupt
        if len > left: raise Corrupt
        if last and len == left and src is a base copy from len(base) - left: raise Corrupt   # 415 codes it
        copy len bytes from src                 # Target(d): 1 <= d <= len(out), else Corrupt;
                                                # base copy: within the base, else Corrupt
        (approximate layout: its decisions and fields for a base copy, before the update)
        update the state for (src, len) as in the shared operation model; left -= len
    if overrun: raise Truncated
    if not ended() (or, approximate, its other parts not ended): raise Corrupt

Literals without words, each in turn:

    ctx = literal_context[set][earlier_class(e) * 256 + b]   # fast-literal-contexts.tsv; b, e: the bytes 1 and 2
                                                             # before in out, 0 where none
    s = symbol(literals[ctx]); byte = read(8) if s == 256 else s   # read(8): Corrupt if listed

`earlier_class` (`small-tables.tsv` `codec.EARLIER_CLASS`): ASCII letters 0, space and tab 1,
newline 3, digits 4, any other byte 2. A byte that is not there (before the first or second byte
of the output; an entry of a segmented delta has an output of its own, so this holds at each
entry's start) is byte 0: `b` is 0 and `e`'s class is `earlier_class(0)` = 2, not class 0. The
same holds for the word literals' contexts.

**Dictionary words.** A delta has words where `read_groups` says so (runs mode 3: all tables
static; or literal mode 3, then the literal group's own mode). Then a run of `run` bytes is
decoded as:

    end = len(out) + run
    while len(out) < end:
        ctx as for a literal (from the last two bytes of out)
        s = symbol(literals[ctx])               # alphabet 268, escape 268
        if s < 256: append s
        elif s == 268: append read(8)          # Corrupt if literals[ctx] lists it
        else:
            code = symbol(rank table); if code >= 32: raise Corrupt     # its escape: no bits
            rank = value(code, read(extra(code)))
            append the word of rank `rank` in form s - 256 ("Static dictionary"; no such word
            or form: Corrupt); if len(out) > end: raise Corrupt

The words count in `run` as literals do.

**Errors.** A read past a stream's first bit returns 0 for the whole field (the bits that were
left are dropped) and marks the stream overrun; decoding goes on with those zeros. Checked in
this order:

1. new data empty: a nonempty body is corrupt;
2. `open`: an empty body is truncated, a last byte 0 corrupt, fewer than 10 bits before the
   marker truncated;
3. the header: a table description that ends with the stream overrun, or any rule it breaks
   (a zero group after others, a count 0, symbols past the alphabet, a sum other than 1024),
   is corrupt; a group mode 3 where it has no meaning is corrupt, at that group's turn;
4. the operations: at the start of every operation (before its run code), an overrun stream is
   truncated; within an operation a rule broken by what was decoded (zeros included) is corrupt
   and comes first;
5. after the last operation: an overrun stream is truncated, then a stream with bits left
   unread is corrupt.

So a body cut at its front is truncated if the operation that runs out breaks no rule before the
next operation starts, and corrupt if it does. Encoders use 415 for every final copy that ends
at the base's end and 136 for every copy to the end there; every trained source table gives 415
frequency 1 and every trained length table 136 frequency 8.

### Second form (table set 3, twice)

For large deltas of structured text (encoders use it where smaller, from 2048 operations).
After table set value 3 a second 3 marks it. All tables are fitted to the delta; none has an
escape. Groups, in order:

| g | group | contexts | alphabet A | clustered mark |
|---|---|---|---|---|
| 0 | runs | 30 | 528 | 529 |
| 1 | sources | 7 | 450 | 451 |
| 2 | lengths | 7 | 528 | 529 |
| 3 | literals | 512 | 256 (268 with words) | 257 (269) |
| 4 | ranks (only with words) | 1 | 112 | 113 |

    gamma():                                    # Elias gamma, below 2^32
        n = 0
        while read(1) == 0:
            n += 1
            if n > 31 or overrun: raise Corrupt
        return (1 << n) | read(n)

    compact(A, n):                              # n entries
        if n > A: raise Corrupt
        next = 0; sum = 0; pairs = []
        for k in 0 .. n-1:
            s = next + gamma() - 1              # skipped symbols + 1, from the first unused
            if s >= A: raise Corrupt
            f = gamma() if k < n-1 else 1024 - sum
            if f == 0 or f > 1024 - sum: raise Corrupt
            pairs.append((s, f)); sum += f; next = s + 1
        if sum != 1024 or overrun: raise Corrupt
        return pairs

    words = false; g = 0
    while g < (5 if words else 4):
        A = alphabet(g) (268 for literals if words); shared = none
        if read(1) == 1:
            n = gamma()
            if g == 3 and not words and n == 258: words = true; continue   # group 3 again
            if n == A + 1:                      # clustered
                k = gamma(); if k > contexts(g): raise Corrupt
                tables = [compact(A, gamma()) for i in 0..k-1]
                mtf = [0, 1, ..., k]
                for c in 0 .. contexts(g)-1:
                    r = gamma() - 1; if r > k: raise Corrupt
                    v = mtf.pop(r); mtf.insert(0, v)
                    table[g][c] = none if v == 0 else tables[v-1]
                g += 1; continue
            shared = compact(A, n)
        for c in 0 .. contexts(g)-1:
            table[g][c] = compact(A, gamma()) if read(1) == 1 else shared
        g += 1

A context whose table is `none` has no symbols: decoding one there is corrupt (no bits read).

**Streams.** Then `split = read(1)`. If 0, everything below is read from this stream. If 1:

    sizes = [number(), number(), number()]      # sources, lengths, literals; 8-bit varint groups
    total = sum(sizes)
    if total > L or R < 8*total or overrun: raise Corrupt   # the front must be wholly unread
    the first `total` bytes leave this stream (L -= total, R -= 8*total) and are, in order,
    the sources', lengths' and literals' streams; open() each in that order (an empty one is
    truncated, as is one with fewer than 10 bits; a last byte 0 is corrupt)

Each group's symbols, and the raw bits that follow each (a source's distance bits, a length's,
a run's, a word rank's code bits), are read from its stream: runs from the main stream,
sources, lengths and literals (with words also ranks) from theirs.

**Values.** `value2(code, raw) = code` below 64, else `(1 << b) | (((code − 64) & 7) << (b − 3))
| raw` with `b = ((code − 64) >> 3) + 6`; `extra2(code)`, its raw bits, is 0 below 64, else
`b − 3`. Runs and ranks are `value2`,
lengths `value2 + 1`; distance codes use the first form's `value` (exact below 16) plus 1.

**Contexts.** `class(b)` (`small-tables.tsv` `fast2.CLASS`): `0`–`9` 0; ASCII letters 1; `,` `;`
TAB `|` 2; newline 3; any other
byte 4. Runs `kind * 5 + class(b)`, `b` the last byte of out (0, class 4, at the start).
Sources `0` if `run > 0`, else `1 + kind`. Lengths: 6 for a target copy whose distance equals
the current target distance (by value, whatever its code), else `kind_of` of the copy (context 0
unused). Literals: `256 + m` for the first byte of each run where `m` exists, else the byte
before (0 at the start); `m` is the byte after the last copy's source, read when the run starts:
`out[at + len − d]` for a target copy of distance `d` that started at `at`, `base[o + len]` for a
base copy from `o` (none past the base's end, none before the first copy).

**Operations.**

    recent = [target distance, older[0], older[1], older[2]]
    while len(out) < new_len:
        if any stream overrun: raise Truncated
        code = symbol(runs[kind * 5 + class(last byte)]); if code >= 528: raise Corrupt
        run = value2(code, read(extra2(code)))
        if run > new_len - len(out): raise Corrupt
        for each byte (with words: each symbol, as in the first form but with no escape:
                       268 and above corrupt; the rank code from the ranks table, 112 and
                       above corrupt, raw bits `value2`'s): literal contexts above
        st.run += run
        if len(out) == new_len: break
        code = symbol(sources[0 if run > 0 else 1 + kind])
        0..3 Rep(code); 4 diagonal (Corrupt if run == 0); 5 Base(reps[0] + delta) as in the
        first form; 6..9: d = recent[code - 6], Corrupt if 0, Target(d);
        10..41: w, gap = divmod(code - 10, 4); d = recent[w // 2]; Corrupt if d == 0;
                Target(d - gap - 1) if w odd (Corrupt if below 0) else Target(d + gap + 1);
                Corrupt unless short(that distance) == code
        42..449: k, lc = divmod(code - 42, 136); v = value(lc, read(extra(lc))) + 1;
                Base(reps[0] + v) / Base(reps[0] - v) / Target(v) for k = 0 / 1 / 2;
                Target(v): Corrupt if short(v) exists; Base(o): Corrupt if o is the repeat
                delta position (5 codes it)
        anything else: Corrupt
        code = symbol(lengths[length context]); if code >= 528: raise Corrupt
        len = value2(code, read(extra2(code))) + 1
        if len > new_len - len(out): raise Corrupt
        copy (bounds as in the first form); m's position from this copy
        update the state as in the shared operation model
    if any stream overrun: raise Truncated
    if not every stream ended(): raise Corrupt

A target copy takes code 6, else 7 to 9, else the near code, else a distance code, whichever
first codes its distance: `short(d)` is 6 if `d == recent[0]`, else `7 + k` for the first
`k` with `recent[1 + k] == d`, else the near code of the recent distance of at least 1024 with
`1 ≤ |r − d| ≤ 4`, the smallest gap and then the lowest index, else none. A near code is valid
only where it is `short` of its distance, a distance code for a target copy only where `short`
gives none; anything else is corrupt. Errors take
the first form's order (its list, steps 2–5, the main stream's `open` included).

Dictionary words: where the literal group's shared-table flag is set and its entry count is 258
the delta has words (the literal group's description then starts again from its flag, over 268
symbols, and the ranks group follows the four). Encoders cluster only the literal group, from
level 2 (brotli's way: the contexts with at least 24 symbols start alone, the rest together, the
pair whose merge saves most is merged until none saves, in batches of 32 and then all
survivors; each context then moves to the table that codes it in fewest bits), and only where
the delta comes out smaller. Encoders use streams from 65,536 items (they cost about 12 bytes;
with them the symbol chains of the groups overlap: godot ru.po 0→4 decodes in 5–8% fewer
cycles).

### Approximate copies in the fast layout (table set 3)

Machine code at the fastest level. The table set value 3 marks this variant; the real table
set (2 bits), the flag and the groups' tables follow as above (a group mode of 3, words, is
corrupt here). Then, in the tANS stream:

1. the stride repeats `R` (1 to 4) as a gamma code (`gamma()`, Second form), or 5: fields
   are placed by *gaps* (below; `R` counts as 4); above 5 is corrupt;
2. the hot bytes: a gamma code of their count plus one, then per hot byte, ascending, a gamma
   code of `b − next + 1`, `next` 0 for the first and the previous hot byte plus one after (a
   byte above 255 is corrupt). `H` is their number; a byte's *rank* is its index among them in
   ascending order, `H` for a byte that is not hot;
3. per decision context, `34 + 10·(H + 1)` of them in order, a bit "used" and for a used one a
   9-bit code `c`: with `q = c & 255`, `rare = clamp((F[q & 15] >> (q >> 4)) >> 1, 1, 32768)`
   (`F[0..16]` = 65536, 62757, 60097, 57549, 55109, 52773, 50535, 48393, 46341, 44376, 42495,
   40693, 38968, 37316, 35734, 34219: `round(65536 · 2^(−j/16))`; bundle entry
   `fast_approx.FRACTION`), and `P(0) =
   65536 − rare` if `c >> 8` is 1, else `rare`. An unused context has `P(0) = 32768`;
4. the field tables, per group in this order and per context in order (fields: 17 symbols,
   contexts 0-2, or with gaps contexts 3-12, the others having no bit; indexes: 128 symbols, 2
   contexts; differences: 256 symbols, 7 contexts; with gaps only, gaps: 140 symbols, 5
   contexts), a bit "present" and for a present one its table: a gamma code of the entry count
   (at most the alphabet), then per entry a gamma code of `symbol − next + 1` (`next` 0 for the
   first, the previous symbol plus one after; below the alphabet) and, except for the last, a
   gamma code of its frequency; the last frequency is 1024 less the others; each frequency at
   least 1, their sum 1024, else corrupt. A context without a table holds no symbol: decoding
   one there is corrupt. The tables are tANS tables as the fast layout's;
5. 8-bit varint groups as for table descriptions: `D`, `L`, `C`.

**The header, in reading order** (after `read_groups`, same stream):

    r = gamma(); if r > 5: raise Corrupt        # R = min(r, 4); gaps if r == 5
    H = gamma() - 1; next = 0
    repeat H times: b = next + gamma() - 1; if b > 255: raise Corrupt; b is hot; next = b + 1
    repeat 34 + 10 * (H + 1) times: code = read(9) if read(1) == 1 else unused
    for (group, contexts, alphabet) in (fields, 13, 17), (indexes, 2, 128),
                                       (differences, 7, 256), and with gaps (gaps, 5, 140):
        for c in 0 .. contexts-1:
            if group is fields and (c >= 3) != gaps: no table, no bit
            elif read(1) == 1: table = compact(alphabet, gamma())
    D = number(); L = number(); C = number()
    if D + C > len(stream) or the stream's unread bits < 8 * (D + C) or overrun: raise Corrupt
    the first D bytes are the decision stream, the next C the literals' coding; the tANS stream
    is the rest (its unread bits less 8 * (D + C))
    if L > new_len: raise Corrupt

The delta's first `D` bytes are the *decision stream*, the next `C` bytes the `L` literals
as literal blocks (Separated layout, *Literal blocks*: `ceil(L / 131072)` blocks, the last
one shorter), and the tANS stream is the rest. The blocks read only those `C` bytes. A block
that reads past them is truncated, even though the delta goes on. A block is decoded when a
run first needs one of its literals, after everything decoded before that point and before
the rest of that run's literals are placed. A run of 0 decodes nothing. A run that needs a
literal after the `L`-th is corrupt. At the end, after the tANS stream's own tests, the
decision stream must have ended (as below), all `L` literals must have been placed (so
every block has been decoded), and the last block must have ended exactly at the `C`-th
byte. Otherwise the delta is corrupt, and `L = 0` therefore requires `C = 0`. The decision
stream is the range decoder of the inline layout (Range coder: four bytes to start, direct
bits, normalization; ending as the inline stream ends) with no cells. A *decision* in context
`x` is `static_bit(P(0))` (Range coder) with that context's `P(0)`; a *uniform* value below
`n` is `uniform(n)` (Range coder).

Sequences are coded as above except that literals are not in the tANS stream: a run takes the
next literals of the literal stream. After every copy from the base (any source but a target
copy; the base's-end source 415 is corrupt here), from base position `src` to output position
`at` (counted from the first byte this stream rebuilds), `len` bytes, its tANS codes read, with
`shift = (at − src) mod 2^32`, its *approximate part* follows: a decision in context `1` if the
last such copy was exact, else `0` (also before the first): 1 says the copy differs from the
base. If it differs (`out` the output, the copy's base bytes in place; a "field symbol in group
`g`, context `x`" is read from the tANS stream with that context's table):

    pending = none; k = 0
    if not gaps:
        while k < len:
            learn(k)
            reps[j] = c0 + cj − c(j+1) − at for j < R    (c0, c1, ...: the starts of the last
                                                          five fields, newest first, initially 0;
                                                          a negative value matches nothing)
            from = k
            loop:
                c = candidate(from); n = c − from
                if c == len:
                    if n == 0 or decision(18 + cls(n)) == 0: go to end
                    f = from + uniform(n); fc = 0; break
                if n > 0 and decision(2 + cls(n)) == 1:
                    f = from + uniform(n); fc = 0; break
                idx    = rank of base[src + c − 1] (H if src + c = 0)
                period = 1 + the first j with reps[j] = c, else 0
                if decision(34 + 10·idx + 2·period + pred(c)) == 1:
                    f = c; fc = 1 + pred(c); break
                from = c + 1
            k = field(f, fc)
    else:
        G = 0
        loop:
            learn(k)
            y = field symbol in group 3, context G
            if y >= 136:
                f = the (y − 135)th copy offset c, k <= c < min(len, k + 16384), with
                    src + c >= 1, base[src + c − 1] hot and pred(c) = 1 (none: corrupt)
            else:
                g = y if y < 16, else 2^b + ((y − 16) mod 2)·2^(b−1) + uniform(2^(b−1))
                    with b = (y − 16) // 2 + 4  (the first form's length code)
                f = k + g
                if f > len: corrupt
                if f == len: go to end
            k = field(f, 3 + 2G + pred(f))
            G = 1 if last symbol 0; 2 if 1..8; 3 if 9, 11, 13, 15; 4 if 10, 12, 14, 16
    end: learn(len)

    cls(n)       = min(floor(log2 n), 15)
    candidate(from): the first offset c >= from that is a repeat (some reps[j] = c), or has
                 src + c >= 1 with base[src + c − 1] hot, below min(from + 256, len); else
                 min(from + 256, len)
    pred(c)      = 1 if c + 4 <= len and the relative map predicts for the word at src + c a
                 shift other than shift (rel_shift below); on ARM64 bases, if the ARM64 relative
                 prediction for it exists (ARM64 bases); else 0

    field(f, fc):
        y = field symbol in group 0, context fc
        if y > 0:
            a = ((y − 1) mod 8) // 2; s = f − a
            if s < 0 or s + 4 > len: corrupt
            v = u32(base, src + s)
            if y >= 9 and y odd:                   # 9 + 2a: relative prediction
                d = (rel_shift(src + s) − shift) mod 2^32; ARM64: the ARM64 relative prediction
            elif y >= 9:                           # 10 + 2a: absolute prediction
                d = abs_diff(src + s)
            else:                                  # 1 + 2a + l
                l = (y − 1) mod 2
                i = field symbol in group 1, context l
                t = entry i of list l (0 the newest); move it to index 0
                d = t if l = 0, else (t − shift) mod 2^32; ARM64: the branch word difference
                    for t, or 0 if none (ARM64 bases)
            (none of a prediction: corrupt)
            W = (v + d) mod 2^32
            z = trailing zero bits of u32(out, at + s) XOR W   (32 if equal)
            if not 8a <= z < 8a + 8: corrupt               # bytes s..f−1 as they are, f changed
            out[at+s .. at+s+4] = W little-endian
            if not gaps: c0..c4 = at + f, c0..c3
            unless gaps and ARM64 and y = 9 + 2a: map_learn(src + s, d)
            return s + 4
        b = field symbol in group 2, context 0; if b == 0: corrupt
        out[at+f] += b (mod 256); if not gaps: c0..c4 = at + f, c0..c3
        j = f + 1; prev = b
        while j < len:
            x = field symbol in group 2, context 1 + 2·(0 if prev = 1, 1 if prev = 255, else 2)
                + (base[src + j − 1] + prev > 255)
            if x == 0: break                       # byte j unchanged
            out[at+j] += x (mod 256); prev = x; j += 1
        pending = f                                # replaces one not yet learned
        return min(j + 1, len)

    learn(m): if pending = s and s + 4 <= m:
                  pending = none
                  d = (u32(out, at + s) − u32(base, src + s)) mod 2^32
                  map_learn(src + s, d)
                  push d to list 0; push (d + shift) mod 2^32 to list 1 (ARM64: the branch
                  target shift, nothing if none)

The two lists hold 128 32-bit values each, initially 0, index 0 the newest; a push inserts at
index 0 and drops index 127 (no search for an equal entry). Every name of a predicted
difference reads the maps as they are at that point; they learn only in `map_learn`. With `E`
the base length, or an x86-64 base's target end (x86-64 bases), `rel` has `(E >> 12) + 1`
entries (ARM64: two halves, ARM64 bases), each unset or a 32-bit value, and `abs` 4096 slots,
each empty or `(page, d)`, all initially unset or empty. For the base word `v` at `q` (nothing
if `q + 4` exceeds the base), `T = q + 4 + s32(v)`, `page = (v >> 12) + 1`, `slot = ((page ·
0x9E3779B1) mod 2^32) >> 20`:

    rel_shift(q) = rel[T >> 12] if 0 <= T < E and that entry is set, else none
    abs_diff(q)  = d if abs[slot] = (page, d), else none     (d may be 0: then the word does
                                                              not change, which is corrupt)
    map_learn(q, d): if 0 <= T < E: rel[T >> 12] = (d + shift) mod 2^32
                     abs[slot] = (page, d)
                     (ARM64: rel per ARM64 bases; abs the same)

`R` is 5 (gaps): the walk codes no decisions but the copy's first ("differs"); fields are not
recorded as repeats. The hot bytes are listed as for candidates (encoders list none on ARM64
bases). Encoders choose per stream: level 2 codes both ways and keeps gaps unless candidates
are smaller by more than 0.15 bytes per decision they code (their decoding time at 100
Mbit/s), level 1 always places by gaps. On ELF arm64 caddy 2.11.6 → 2.11.7 at level 2: 1.53 →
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

With code ranges, the changed flag's context (modes 2, 3, 5 and 6; not mode 4) adds `4096 ×`
the *field class* of `q` (5 classes): 0 if no code range holds `q`; else, with `start` the
first range in the order above (program headers, sections, load commands) that holds `q`, `k +
1` for the smallest `k` in 0..3 with `q − k > start` such that a field starts at `f = q − k`;
else 0. A field starts at `f` if `f + 4` is at most the base length, the target `f + 4 +
s32(v)` (`v` the little-endian word at `f`) is at least 0 and below the base's *target end*
`E`, and the bytes before `f` (read from the base wherever they lie) are `E8` or `E9` (call,
jmp), or `0F` then `80`–`8F` (conditional jump), or a `ModRM` byte with `(b & C7) = 05`
(RIP-relative) after one of the opcodes `01 03 09 0B 21 23 29 2B 31 33 39 3B 63 85 89 8B 8D FF`,
or after `0F` and one of `10 11 28 29 6F 7F B6 B7 BE BF` (bundle entries `filter.RIP_OPS`,
`filter.RIP_OPS_0F`). (A decoder may test `base[f − 1]` first: one of `E8`, `E9`,
`80`–`8F` or `(b & C7) = 05`; that is implied by the patterns, not a table of its own.) Nothing
in the delta says so. `E` is the base length, except for an ELF base (as above, with a base
length of at least 20): with `c = p_vaddr - p_offset` (u64 at 16 and 8, wrapping) of the first
`PT_LOAD` header with `PF_X`, and `m` the largest `p_vaddr + p_memsz` (u64 at 40; saturating)
over all `PT_LOAD` headers, `E = m - c` if there is such a header and `m >= c` (none if a
header field read lies past the end), at most `2 × length + 2^26`, and at least the length:
targets in data segments that lie further from the code in memory than in the file, and in
`.bss`. The relative map then has `(E >> 12) + 2` entries. Bases without code ranges (other
kinds, fat Mach-O) have class 0 everywhere; ARM64 bases have classes of their own (next
section).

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
  each unused): byte targets `T >> 12`, and ADRP target pages `P`. An entry is empty (all
  start so) or holds a 32-bit target shift (the first half: the target's new position minus
  its old one; the second: its new page minus its old one); a shift of 0 is held like any other.
- Prediction and learning, with `H = (base length >> 12) + 2` entries per half, `shift` the
  copy's, exact integer arithmetic on targets and pages (`>>` rounding down):

      kind(q, v): none unless q mod 4 = 0; else, tested in this order: B/BL (26 bits, imm the
                  sign-extended v & 0x3FFFFFF), B.cond or CBZ/CBNZ (19 bits, (v >> 5) & 0x7FFFF),
                  TBZ/TBNZ (14 bits, (v >> 5) & 0x3FFF), ADRP (21 bits,
                  ((v >> 5) & 0x7FFFF) << 2 | (v >> 29) & 3); other words none
      with(v, delta): v with imm replaced by (imm + delta) mod 2^bits, other bits kept
      entry(q, v): P = (q + 4·imm) >> 12 (branch) or (q >> 12) + imm (ADRP); none unless
                  0 <= P < H − 1; rel[P] for a branch, rel[H + P] for an ADRP
      lo12(q, v): none unless q mod 4 = 0 and v is an ADD immediate (scale 0) or a load or
                  store with an unsigned offset (scale v >> 30): imm12 = (v >> 10) & 0xFFF,
                  rn = (v >> 5) & 31
      pair_before(q, v): the first j in 1..4 (q − 4j >= 0) where w = u32(base, q − 4j) is an
                  ADRP (kind) with w & 31 = rn: (q1 = q − 4j,
                  T = ((q1 >> 12) + imm(w))·4096 + (imm12 << scale)); else none
      pair_after(q, v): the first j in 1..4 with q2 = q + 4j, q2 + 4 <= base length,
                  w = u32(base, q2), lo12(q2, w) with rn = v & 31 and pair_before(q2, w)
                  giving q1 = q: its T; else none
      byte_shift(T): s32(rel[T >> 12]) if 0 <= T >> 12 < H − 1 and that entry is set, else none
      moved(q) = ((q + s32(shift)) >> 12) − (q >> 12)

      predict(q, v):                     # the relative prediction: a nonzero difference or none
          if lo12(q, v):
              (q1, T) = pair_before(q, v);  t = byte_shift(T)          (either none: none)
              o = (T + t) mod 4096;  none if o mod 2^scale != 0
              w = v with imm12 = o >> scale
          else:
              kind(q, v) and entry(q, v) must both exist, else none
              if ADRP:
                  T = pair_after(q, v); t = byte_shift(T) if T is some
                  if t is some: delta = ((T + t) >> 12) − ((q + s32(shift)) >> 12) − imm
                  elif the entry is set: delta = s32(entry) − moved(q)
                  else: none
              else:
                  none if the entry is unset
                  b = s32((entry − shift) mod 2^32); none if b mod 4 != 0; delta = b / 4
              w = with(v, delta)
          d = (w − v) mod 2^32;  none if d = 0

      learn(q, v, d):                    # w = (v + d) mod 2^32
          if lo12(q, v):
              (q1, T) = pair_before(q, v), else nothing
              nothing if v and w differ outside bits 10..21
              a  = the remembered ADRP's new word if its position is q1, else u32(base, q1)
              T2 = (((q1 + s32(shift)) >> 12) + imm(a))·4096 + (imm12(w) << scale)
              if 0 <= T >> 12 < H − 1: rel[T >> 12] = (T2 − T) mod 2^32
          else:
              nothing unless kind(q, v) exists and v, w are equal outside its field
              delta = imm(w) − imm(v), taken into −2^(bits−1) .. 2^(bits−1) − 1 (mod 2^bits)
              nothing unless entry(q, v) exists
              ADRP:   entry = (delta + moved(q)) mod 2^32; remember (q, w) as the last ADRP
              branch: entry = (4·delta + shift) mod 2^32

  The remembered ADRP starts as none and carries over across copies. The absolute map
  predicts and learns as before. `predict` is the relative prediction of the page maps (modes
  2, 3, 5, 6) and, in the fast layout, of `pred` and symbol `9 + 2a`; `learn` replaces the
  relative map's learning in both.
- The target-shift list: the *branch target shift* of a word `v` at `q` changed by `d` is, for a
  branch (not ADRP) whose bits outside its field are unchanged, `(4·delta + shift) mod 2^32`
  (`delta` as in `learn`); other words push none. The *branch word difference* for a list value
  `t`: none unless `kind(q, v)` is a branch (not ADRP); `b = s32((t − shift) mod 2^32)`; none
  if `b mod 4 != 0`; else `(with(v, b / 4) − v) mod 2^32` (0 leaves the word unchanged: corrupt).
  The "relative" context's byte is the word's own last byte, `base[q + 3]`.
- The changed flag's field class (modes 2, 3, 5 and 6, as for x86-64 bases; 13 classes, so
  13 times as many contexts): the code ranges are those of filter 1 (the executable segments
  after the headers, see "Filter layer"). For `q` in no code range the class is 0; else, with
  `w = q - q mod 4` and `v` the word at `w`: 0 if `w + 4` exceeds the base, `5 + q mod 4` if
  `v` is a branch (B/BL, B.cond, CBZ/CBNZ, TBZ/TBNZ: the masks above), `9 + q mod 4` if it
  is an ADRP, else `1 + q mod 4`.

## Segmented layout

A varint `log`, 16 to 40, and either 16 or with `new_len > 2^(log−1)`; other values are corrupt
(checked right after `log`; `decoded_len` and `describe` do not check it): one segment takes the
least `log` that holds the new data, and empty new data is not segmented. The new data is split
into segments of `1 << log` bytes. Then per entry: varint starting cursor (at most the base's length), varint
`(body_len << 2) | layout`, and the body in that layout
(inline, separated or fast), for one segment. Layout `2` marks an entry for a group of
segments coded as one stream: two more varints follow, the number of segments it covers (no more
than are left, checked as it is read) and the body's layout (0, 1 or 3; an archive entry's 2,
below), then the body. The number is checked against the layout once both are read: at least 2,
or at least 1 for an archive entry (corrupt otherwise; a delta cut at the layout is truncated). Entries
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
`base[cursor..cursor + length]`, with the group's bytes as its output limit (its errors are its own:
a first byte kept for later versions is an unsupported version, see "Layers inside layers"). It
must rebuild exactly the group's bytes: a delta declaring more is refused as too large as soon as
its length is read ("Limits", P1), whatever the caller's limit, and one rebuilding fewer is
corrupt. Encoders use it for a deflated zip entry whose counterpart lies in that slice, with a
container-layer delta inside.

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
GiB of plain text has been found. If rejected candidates in a scan read, join, and inflate more
than 16 times the scanned data plus 4 MiB in all, the scan refuses with too large. The reference
decoder counts, for each rejected candidate, its decoded bytes and input read — deflate through its
bit-buffer cursor (including refill look-ahead), xz through each complete block header, LZMA2 chunk,
block padding, and block check (leaving the cursor at the last completed block through index and
footer validation), zstd through each block header, raw/RLE/compressed body, content checksum, and
the failing compressed block's initialized literal and output-scratch buffers (excluding
sequence-copy slack) — plus, for PNG, the bytes copied when materializing a chain of `IDAT` chunks
(zero when continuing the previously joined chain, the full chain length including any reused tail
otherwise). Because refill look-ahead and cache hits depend on the decoder, the exact byte count at
this refusal boundary is implementation-defined; normal inputs stay far below it.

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

**Delta:** `0x20`, varint filter (1, 5, 6, 7, 8, 10, 11, 12, 13, 14, 16, 17, 22, 23, 27, 28, 29, or
6 or 11 plus any non-empty combination of 16, 32 and 64, or 6 or 11 plus 128 as above; the retired
2, 3, 4 and 9 and every other number are refused as an unsupported version), for filter 10 its maps
(a varint length in bytes, then filter 3's five tables and the offset map, below: the length counts
them all), for filters with 16 added two varints (the offsets of Go's header in the base and in the
new data, see filter 16), then the inner delta of the filtered new data against the filtered base: a
core delta, except for filters 5, 8 and 14, whose inner deltas are as their sections and "Layers
inside layers" say (filter 5 holds a container delta after its own header). Decoders read the filter
number (retired or kept for later versions: unsupported version) and, with 16, the two offsets; then
filter 5 its maps and the container delta ("Version 3"); filter 8 its tables (field by field, as its
section says), the inner delta's grammar, the inner delta, then the tables against the result; filter 14 its rows delta's length
(past the delta: truncated), the inner delta's grammar, the inner delta, then the rows delta (a core
delta: absent, truncated; another first byte, corrupt), decoded against the base's rows, and the tables rebuilt; filter 10 its maps'
length (past the delta: truncated) and the maps against the base, then the inner delta, which must
be a core delta (absent: truncated; another first byte: corrupt); the other filters that the inner delta is a
core delta (as filter 10), then the inner delta against the filtered base, then the filter undone.
Decoding: filter the base, decode the inner delta against it, and undo the filter on the result,
which has the length the inner delta gives. Both filters leave the headers they read unchanged, so
the result locates the same ranges as the original.

**Filter 6 (ELF relocations)**: in a file starting `7F 45 4C 46 02 01` (little-endian ELF64),
the section headers (`e_shoff` u64 at 0x28, `e_shentsize` u16 at 0x3a, at least 0x40,
`e_shnum` u16 at 0x3c; the table within the file, at or after 0x40) name the tables: sections
of type 4 (`SHT_RELA`, u32 at +4) with entry size 24 (u64 at +0x38), from `sh_offset` (u64 at
+0x18), at least 0x40, over the whole entries of `sh_size` (u64 at +0x20), ending within the
file, not overlapping the section header table. Taken by start and, among tables starting at
the same offset, by end (the shortest first), a table starting before the end of the last one
taken is skipped: of tables starting together the shortest is taken, and a repeated table counts
once. In each table, entry by entry, the offset (u64 at +0) and the addend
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
0x3c, optional header magic 0x20b, optional header size at least 160, more than 5 directories;
the directory's RVA and size at optional header + 152 and + 156), located in the file through
the first section in header order whose virtual range (the larger of its virtual and raw sizes)
holds the RVA and yields a nonempty file range after cutting to that section's raw data and the
file and starting no earlier than the end of the section table. Blocks from its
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
at address `A` = the low 32 bits of `sh_addr` (u64 at +0x10). Both tables must not overlap the
first 0x40 bytes, each other, the section header table or the names' range (where ranges
`[a, a + m)` and `[b, b + n)` are apart when `a + m <= b` or `b + n <= a`, so an empty range
strictly inside another overlaps it, one at its start or end — including offset 0 or 0x40 — does
not);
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
segment `__TEXT` (16 bytes at +16) named `__unwind_info`, the first named `__eh_frame`, and
the first named `__gcc_except_tab` (16 bytes at +0): `addr` u64 at +32, file range from
`offset` (u32 at +48) over `size` (u64 at +40). Each of the three found must lie within the
file at or after the load commands (and every field read must lie in the file), a
`__unwind_info` and `B` are needed, else the image stays as it is (even though
`__gcc_except_tab` is not rewritten by filter 12); an `__eh_frame` overlapping `__unwind_info`
is left out, and for call-site tables a `__gcc_except_tab` overlapping `__unwind_info` or any
kept `__eh_frame` is left out (using the same interval test as filter 11: `[a, a + m)` and
`[b, b + n)` are apart when `a + m <= b` or `b + n <= a`).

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
filter 7, then the unwind data. *Layout*: in an image filter 2 applies to (its exception table
`pdata.0 .. pdata.1` as there, cut to whole 12-byte entries so it has `E = (pdata.1 - pdata.0) / 12`
entries), with the section table as for filter 2 (`S` = `NumberOfSections` 40-byte entries, all
lying in the file; each section's raw size cut to `min(SizeOfRawData, file_len - PointerToRawData)`,
0 if `PointerToRawData >= file_len`), let `start` be the smallest `PointerToRawData` among
sections without `IMAGE_SCN_MEM_EXECUTE` (`0x20000000`) whose cut raw size is nonzero and whose
`PointerToRawData < pdata.1`. If there is no exception table or no such section, that side has
*no unwind layout*: its unwind data stays as it is (only filter 7 applies), and none of the
unwind work checks below run on that side (except the filter 16 base check below). Else its *span* is `min(start, pdata.0) .. pdata.1`,
of length `L = span.1 - span.0`. An address range of `len` bytes at RVA `r` lies in the file at
`PointerToRawData + r - VirtualAddress` of the first section without `IMAGE_SCN_MEM_EXECUTE`
whose `VirtualAddress <= r < VirtualAddress +` cut raw size, if all of it lies in that section's
cut raw data and ends no later than `pdata.1`; else it is *not found*. The *fixed ranges* are the
headers (offset 0 to the end of the section table), the exception table and the base relocation
directory (as for filter 7, if any). Two ranges *overlap* if both are non-empty and they share a
byte (for record-piece and candidate-header overlap lookups, if any range in that set starts at or
above `2^32` — the queried range itself included — every lookup in that set counts as overlapping).

*Records*: the exception table's entries' unwind RVAs (u32 at +8), distinct, in increasing
order, each with the start (u32 at +0) of the first entry naming it; at its 4 bytes found at
offset `o`: flags `b[o] >> 3`, code count `n = b[o + 2]`, `q = o + 4 + 2 * ((n + 1) & ~1)`, and
`x` = 8 bytes (handler RVA, handler data word) if `flags & 3`, else 12 (a chained entry) if
`flags & 4`, else 0. If its `q - o + x` bytes from its RVA are found, the record is *kept* with
*piece* `o .. q + x`; otherwise it is not kept (neither stepped nor naming a FuncInfo), and its
4-byte header `o .. o + 4` still enters the *record pieces* set. *FuncInfo candidates*: for each kept record with `x = 8`, in order,
the data word `w` (u32 at `q + 4`) if its 40 bytes are found (at `f`); every found candidate
enters the *headers* set as `f .. f + 40` (each distinct once) and advances the running maximum
`last` (initialized to `0`), even if its magic does not match. A candidate is *rewritten* if
`w > last` (so `w > 0` and `w` is greater than every earlier found candidate's word, including
any whose magic failed) and the u32 at `f` is `0x19930520`, `0x19930521` or `0x19930522` (a
`__CxxFrameHandler3` FuncInfo), with the record's start `s`.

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

*Deterministic acceptance checks* (enforced unconditionally, even without a caller memory limit;
failure is too large, `TooLarge`):
- *Section-lookup limit*: on either side that has an unwind layout, `S * E <= L` must hold
  (counting all `S` sections, including code and empty sections, and the `E` whole 12-byte
  exception entries, with saturating multiplication).
- *Base side (checked before applying the forward filter to the base and before decoding the
  inner delta)*: if the base has an unwind layout, (1) when combined with filter 16 (filter
  `16 + 13 = 29`), the base's Go `pcHeader` offset must satisfy `go[0] >= span.1`; and (2) a
  forward dry pass runs on the unfiltered base: `S * E <= L` must hold, and across all
  rewritten FuncInfos whose header (`f .. f + 40`) overlaps no record piece, no other candidate
  header and no fixed range, every non-empty range among each such FuncInfo's header, its found
  maps (unwind, IP-to-state and try-block) and its first 16 try-block entries' found handler
  arrays is collected into one global list; every collected range must start below `2^32` and
  all collected ranges must be pairwise disjoint (sorted by start, each `start >=` previous
  `end`). When combined with filter 16 (filter `16 + 13 = 29`) and the unfiltered base has no
  unwind layout, if applying filter 16's forward pass at `go[0]` would introduce an unwind
  layout, decoding likewise fails as too large (`TooLarge`) before any unwind work (rolling back
  filter 16 on mutable bases; since filter 16 writes only at offsets `>= go[0] + 72`, any layout
  it introduces necessarily violates `go[0] >= span.1`).
- *Output side (checked after decoding the inner delta and restoring filter 7; the base dry pass
  and `go >= span.1` check are not repeated on output)*: if the output has an unwind layout,
  (1) `S * E <= L` must hold, and (2) the reverse FuncInfo walk tracks a byte budget initialized
  to `left = L`. Each rewritten FuncInfo whose header (`f .. f + 40`) overlaps no record piece,
  no other candidate header and no fixed range charges `24` bytes, plus — when its maps, handler
  arrays and header all lie apart from each other and from the fixed ranges and none of its maps
  or handler arrays overlaps any record piece or candidate header — the full byte lengths
  (`end - start`) of its found unwind map, IP-to-state map and handler arrays (the try-block
  descriptor map has no rewritten field and contributes 0; a FuncInfo skipped by the header
  overlap check contributes 0). If an applicable FuncInfo's charge exceeds `left`, its maps are
  not rewritten and decoding fails as too large (`TooLarge`).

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
so the result finds the same table. With filter 1, 6, 7, 11, 12 or 13 (filter 16 plus its
number): forward this filter first, then the other; undone the other first.

**Filter 8 (page hashes)**: `0x20`, varint 8, varint `count` (1 to 64; corrupt otherwise), then per table four
varints: `start`, `limit` (not 0), `gap` and `page_log` (12 to 16), each checked as it is read
(a `limit` of 0 or a `page_log` outside 12 to 16 is corrupt before the fields after it are read;
`start + limit + gap` past what the decoder can address is too large after `gap`), then the inner
delta: any delta
of this format against the same base except another filter 8 one (its first bytes `0x20` and varint
8 are refused) or another the grammar of layers inside layers refuses. Decoding: decode the inner
delta; in its result, table `k` has `n = ceil(limit / 2^page_log)` slots of 32 bytes from `slots =
start + limit + gap`, and slot `i` becomes the SHA-256 of the bytes from `start + i * 2^page_log` to
the next page or to `start + limit`, whichever comes first. The slots' bytes in the inner
delta's result must be 0 (corrupt otherwise). The data hashed and the slots of all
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
`count` (at least 1; corrupt otherwise), `count` varints (each the gap from the index after the previous one, the first from 0: the
indices, rising, of the tables taken among the result's call-site tables), then the taken tables'
rows. Decoding: decode the inner delta; list the call-site tables of the result and of the base;
decode the rows' delta against the base's rows (at most 10 + the sum over the result's tables of 4
times their length plus 10 bytes); write the rows into the taken tables in order, each filled
exactly to its end, the rows ending with the last. Else the delta is corrupt: every fault in the
decoded rows is, a varint they cut short included (they are rebuilt data, not the delta). The
indices are all read before any is compared with the result's tables (one past them: corrupt).
The rows' delta's
first byte is checked when the rows are decoded, after the inner delta (a rows' delta of no
bytes is truncated, another first byte corrupt), so a fault of the inner delta is named first.

*Call-site tables* of a little-endian ELF64 file (`7F 45 4C 46 02 01`, section headers and their
names as for filter 11): the first sections named `.eh_frame` and `.gcc_except_table`, each with
data in the file, apart from the first 0x40 bytes, each other, the section header table and the
names' range (using filter 11's interval test); addresses are their `sh_addr`'s low 32 bits. `.eh_frame` is walked as for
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
  within the file (else the item is skipped), walked from the first while a code unit is left.
  Each instruction's opcode is its first byte, and `research/format-data/dex-opcodes.tsv`
  gives its size in code units and its index operand: the table and the width (16 or 32 bits,
  little-endian, at code unit 1). Opcodes the format does not name have size 1 and no operand.
  Opcode `0` with a high byte 1, 2 or 3 is a switch or array payload instead, of `size * 2 + 4`,
  `size * 4 + 2` or `(count * width + 1) / 2 + 4` units (`size` or `width` the u16 at +2, `count`
  the u32 at +4). These fields are read from the file even past the item; one past the file's
  end, or a size that overflows, ends the walk. An operand is read from the original base and
  rewritten in the copy, where it lies inside the file (even past the item's end). The operands:
  `const-string` (strings), `const-string/jumbo` (strings, 32 bits), `const-class`,
  `check-cast`, `instance-of`, `new-instance`, `new-array`, `filled-new-array(/range)`
  (types), `iget`..`sput-short` 0x52..0x6d (fields), `invoke-*` 0x6e..0x72, 0x74..0x78, 0xfa,
  0xfb (methods), `const-method-type` (protos). Malformed parts are left as they are.
- Order: the rewrites read the original base and write the copy in this order. A later write
  wins where two hit the same bytes, which only crafted files make happen:
  1. the type, proto, field and method entries;
  2. the class definitions;
  3. the type lists, by ascending offset, each once;
  4. the code items, by ascending offset, each once;
  5. (filter 10) the offset moves of the ID entries, class definitions, code items and class
     data (Filter 10's list below, but for the sections filter 9 walks);
  6. (filter 9's rewriting) the values walk below; with filter 10 it also moves the offsets of
     the sections it walks, each where it reaches it (Filter 10, last item).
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
is at most `o`, modulo 2^32, and stays if no run starts at or below it. Every non-zero u32
offset among these is replaced by where it moves, read in the original base and written into the
copy as every rewrite of filter 3's is: all but the last item in step 5 of filter 3's order,
before filter 9's values walk, and the last item's during that walk (step 6), item by item as the
walk reaches them and in byte order within an item (a directory's class annotations at +0, then
per entry its index, then its annotation offset), interleaved with the walk's index rewrites. A
later write wins where two hit the same bytes (only crafted files have such overlaps):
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

**Filter 5 (DEX and Java classes in containers)**: as filter 4, with a `count` of at least 1
(a count of 0 is corrupt) and one byte after each gap naming the kind of maps: 1 Java class, 3 DEX rewritten as filter 10, its maps as filter 10's.
Kinds 0 (DEX: filter 3's maps and rewriting) and 2 (DEX rewritten as filter 9, without an
offset map) are retired (2026-11-19): decoders refuse them as an unsupported version (as other
kinds, kept for later versions), encoders have written only 3 for DEX since 2026-11-06, and the
numbers are not reused. M15's APK/AAR deltas with DEX
maps no longer decode. The
container delta starts with `0x40` (`0x10` and `0x30` are retired). Encoders write filter 5;
filter 4 is retired.

*Java class maps* (`jclass.rs`), read against the base stream's plain text, which must be a
class file (`ca fe ba be`): a varint count of runs, then per run a varint length and a varint
value, covering the constant pool's indexes 0 to count − 1 exactly (index 0 and the slot after
each long and double included; a pool count of 0 has the one index 0). The value is 0 for an
entry without a counterpart, else the zigzagged shift (new index minus base index) plus one. No
run may be empty, no two adjacent runs may have the same value, the value at a slot that is no
entry (index 0, the slot after a long or double) must be 0, and a table whose every value is 0
or 1 (changing no index) is corrupt. Rewriting a base class keeps its length. Every constant-pool index whose entry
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
u32 at 0x3c reads `PE\0\0` with machine `0x8664`, the optional header magic `0x20b`, optional
header size at least 144, and at least 4 data directories, the count a u32 at optional header
+ 108): the exception table is data directory 3 (RVA and size, u32 at optional header + 136
and + 140). Its file
range: the first section in header order (40-byte entries after the optional header, whose size
is the u16 at PE header + 20; section count the u16 at PE header + 6) whose virtual address
(u32 at +12) is at most the RVA, whose `max(virtual size (+8), raw size (+16))` exceeds the
difference, and whose clipped file range — starting at `max(raw offset (+20) + difference, end
of section table)` and ending at the least of `raw offset + difference + size`, the section's
raw end, and the data's end — is nonempty; that range is then cut down to whole 12-byte
entries. Each entry is three u32 (start, end, unwind
data); forward, with `e` and `u` the previous entry's end and unwind (0 before the
first): start becomes `start - e`, end becomes `end - start`, unwind becomes `unwind - u`
(32-bit wrapping). Back reverses this in order.

**Filter 1 (ARM64)**, for data that is an ARM64 image: its code ranges are the executable
segments, each starting no earlier than the end of the headers:
- ELF: program headers at `e_phoff` (u64 at 0x20), `e_phnum` (u16 at 0x38) entries of
  `e_phentsize` (u16 at 0x36) bytes; segments of type 1 (`PT_LOAD`) with flag bit 0
  (`PF_X`): file range `p_offset` (u64 at +8), length `p_filesz` (u64 at +32). The headers
  end at the largest of 64, `e_phoff + e_phnum * e_phentsize`, and the end of every field read
  from a program header (+4, +8 for `PT_LOAD`, +40 for executable `PT_LOAD`).
- Mach-O: `ncmds` (u32 at 16) load commands of `sizeofcmds` (u32 at 20) bytes from offset
  32 (at most 4096 commands, stopping at one shorter than 8 bytes); `LC_SEGMENT_64` (0x19)
  commands with bit 2 of `initprot` (u32 at +60): file range `fileoff` (u64 at +40), length
  `filesize` (u64 at +48). The headers end at the largest of `32 + sizeofcmds` and the end of
  every field read from a load command (+8, +64 for `LC_SEGMENT_64`).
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
  instead of 1 GiB (32-bit decoders refuse with too large if a candidate or the total crosses what one allocation holds). Positions where decoding fails are passed over as with deflate.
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

How each kind's stream is rebuilt byte for byte, which the sections below describe by the tools
and functions that write it, is defined by the reference crates ("Conformance"); a decoder may
leave the container layer out and refuse it as a missing feature.

The scan flags say which streams of the base the decoder expands (bits 0, 1, 2, 6, with bits 7
and 8 changing how) and which manifest kinds a delta may use (bits 3 to 6); a kind its flag does
not allow is corrupt. A stream of the new data needs no scan flag of its kind: an xz stream (kind 1)
with none, a PNG stream (kinds 4, 6, 8) without bit 2.

`0x40`, a varint of flags, a varint `new_len`, a varint `count` (at least 1: a layer that expands
no stream is corrupt), then `count` manifest entries (a varint `gap`, a kind byte, a varint `plain`, a varint `extra`: the length of the entry's extra
bytes), then, with bit 8, the skip list (below), then the inner delta, to the end of the delta.
The extra bytes are not in the header: as in version 1, the inner delta rebuilds the *expanded
new data*, which is, for each entry in order, `gap` bytes as they are and `plain` bytes of plain
text; then the rest of the new data as it is; then every entry's extra bytes, concatenated in
manifest order (`extra` bytes each; a plain text reaching into them is corrupt). Decoders check
in this order (filter 5 first reads its own fields, then this from the first byte): the first
byte (`0x40`; none at all, filter 5's maps ending the delta: truncated; else corrupt); the flags (bits kept for later versions: unsupported version; a
feature left out: missing feature); `new_len`, then the limit (too large); the manifest, entry by
entry and field by field (a count of 0: corrupt, as read; a kind byte retired or kept for later
versions: unsupported version; a kind its flag does not allow: corrupt), then bits 3 to 5 against
the entries (corrupt); the skip list; the inner delta's grammar; the base's
streams (expanded as the scan finds them) and filter 5's maps; the inner delta (its own errors);
then the entries' places in the expanded new data (a plain text past the extras: corrupt), every
entry's extra bytes for values kept for later versions (unsupported version), the raw parts and
framing within `new_len` (corrupt), each stream rebuilt (one that does not rebuild: corrupt), and
the total length (corrupt).
Bit 0 (1) adds xz streams to the scan, as in version 2. Bit 1 (2) adds the zlib streams of
PDFs: at a position holding `stream`, then an optional `\r`, then `\n`, then a zlib header (CMF
with method 8 and window bits ≤ 7, `(CMF·256 + FLG) mod 31 = 0`, no preset dictionary), the raw
deflate data starts after the header. It is a deflate stream as in version 1, with the same
limits, and its Adler-32 trailer stays as it is. Bit 2 (4) adds the zlib streams of PNG
images: at a position `i` holding `IDAT` whose chunk has a length of at least 2 bytes, the chunks
from `i − 4` on while their type is `IDAT` (each a big-endian 32-bit length, the type, the data
and a CRC, all within the data), whose data joined is a zlib header as above, a complete raw
deflate stream and 4 more bytes.
The stream spans the chunks (from the first one's length to the last one's CRC); its plain
text is the deflate stream's, with the deflate limits. Otherwise the scan goes on at `i + 1`.
Bit 3 (8) allows manifest kinds 3, 4 and 10, bit 4 (16) kinds 5 and 6, bit 5 (32) kinds 7 and 8
(below); they do not change the scan. Bits 3, 4 and 5 are set only where an entry needs them: bit 3
with an entry of kind 3, 4 or 10, bit 4 with one of kinds 5 to 8, bit 5 with one of kinds 7 or 8;
otherwise the layer is corrupt (checked once the manifest is read). Bit 6 (64) adds zstd frames to the scan and allows
manifest kind 9 (below). Bit 7 (128) raises the deflate limits to 4 GiB of plain text over
all (32-bit decoders refuse with too large if a candidate or the total crosses what one
allocation holds); a zip entry's stream (at `PK 03 04`) may then have as much plain text as its
local header states (the 32-bit size, or the ZIP64 extra field's when that is `0xffffffff`), at
most 4 GiB, a PNG stream up to 4 GiB, and other deflate streams 256 MiB as before. Encoders set it for a stream's archive entries (segmented layout). Bit 8 (256) adds a skip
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

A kept index of `n` or more, form 1 runs adding up to `n` or more, an empty run after the first,
form 1 with no run, and a list that skips no candidate are corrupt; either form is accepted
whatever its length. Decoders check in this order: the varint
`(count << 1) | form` (cut short: truncated); then `count` against the bytes left after it, each
entry taking a byte at least: a larger `count` is truncated before any entry is read (nothing is
held for a count the delta cannot hold); then form 1 with a count of 0 (corrupt); then the entries
in order (one cut short: truncated; a varint not in its shortest form, a sum past the address
space, or in form 1 an empty run after the first: corrupt, as read); then, against the base's
candidates, a kept index of `n` or more, form 1 runs reaching `n` and a list that skips nothing
(corrupt). The scan
of the base (not of the new data) tries a stream only at its kept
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
for later piece kinds; other values are invalid. Of the valid settings encoders write only these,
and the others are corrupt (each writes the same stream as one of these): level 0 only as `00 67`
(memLevel 8, windowBits 15, default strategy, zlib) and without pieces; Huffman-only and RLE only at
level 1; filtered only at levels 4–9. A recipe with pieces must have a piece size no larger than
the plain text; else the stream is corrupt. The decoder deflates the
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
be `new_len` bytes. The padding (where `padded`) is counted in the characters cut into lines.
`count` is at least 1, and each run is one the scan could find: its decoded length at least 192
(256 characters), `padded` only where the decoded length is not a multiple of 3, a line length (if
not 0) below the run's text length (characters and padding), and a gap of 0 after the first run
only after a padded run (all corrupt otherwise, as read). A decoder checks these, that the separator
is 0 exactly when the line length is 0, that each run lies within the decoded new data and that the
result has `new_len` bytes (corrupt otherwise; a separator kept for later versions is an unsupported
version). In order: `new_len`, then the limit (too large), `count` (0 corrupt), the runs field by
field (a separator kept for later versions, or one that is 0 where the line length is not or the
other way, as read; then the run's length, padding, line length and gap rules), the inner delta's
grammar, the base's runs (found by the scan), the inner delta (at most `new_len` bytes; its own
errors), each run placed, and the length. The encoder uses the layer from level 2 when runs make up at
least 4096 characters of the new data, and only if it gives the smaller delta.

## Word layer (`0xA0`)

Text is rewritten with the base's own vocabulary, and the delta is taken of the rewritten
text: words the base uses often become one- or two-byte codes, so new text made of them codes
as short literals rather than short copies. The dictionary is built from the base, by the
decoder exactly as by the encoder (this is part of the format), and costs nothing to send.
The layer is defined for bases of fewer than 2^32 bytes: the dictionary records word positions,
lengths and counts in 32 bits. Against a base of 2^32 bytes or more it is corrupt, and encoders
do not write it there. (A 32-bit dictionary keeps the layer's decoding memory at about five
times the base; with 64-bit fields it would grow by about a further base's size for prose. A
base past 2^32 bytes would need over 20 GB to decode this way.)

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
header), then a core delta (any version byte above that names a core delta) of the rewritten new
data against the rewritten base. The decoder rewrites the base, decodes the inner delta (at most `2
* new_len` bytes), and reads it back: a one-byte code is its word, a prefix and the next byte the
word of that rank (a rank without a word is refused), the escape and the next byte that byte, any
other byte itself. The result must be `new_len` bytes. All of these refusals are corrupt, as is an
escape or a prefix with no byte after it (the inner delta's own errors are its own). In order: the
size difference, the limit (too large), the inner delta, which must be a core delta (absent: truncated;
another first byte: corrupt), the base's code bytes and dictionary (a base of 2^32 bytes or more, fewer than 16 code bytes, or
no word twice: corrupt), the inner delta decoded, and the read-back. The byte after the escape must be a
code byte (corrupt otherwise).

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
same `dist`. The operations must be the encoder's, else the delta is corrupt: a kind-2 offset `d`
is not 0 (that copy is kind 1); no literal operation follows a literal operation; a copy of 1 byte
is the last operation; and the last operation, where it is a copy, is of 1 byte (a copy that
reaches `new_len` is written as one that goes on). These are checked as the operations are read:
after a copy of 1 byte with bytes left in the delta, the next operation's `t` is read (cut short:
truncated) and refused by its kind (corrupt), before its payload; a copy of more bytes that ends
the delta short of `new_len` is truncated (the next `t` is read past the end); one that reaches
`new_len` is corrupt. A base copy may continue the one right before
it (kind 1 right after a base copy), and a copy from the output may repeat the `dist` of the one
right before it. Almost every delta ends with a copy of
the common suffix, whose length took 2-3 varint bytes. (The encoder writes other one-byte base
copies as literals, so that a delta cut after an operation is refused.)

### In segments (`0x60`)

`0x60`, the zigzagged size difference as above, a varint `count`, then for each segment a varint
`len` (the bytes it rebuilds) and a varint `size` (the bytes of its operations), then the segments'
operations one after another. The `len`s add up to `new_len` and the `size`s to the rest of the
delta. Each segment's operations are as above for its own `len` bytes, all of them (no copy goes on
past the operations), with its own cursor starting at 0, and copies from the output reach only
within the segment, so segments decode independently (in parallel). Each must use exactly its `size`
bytes. `count` must be at least 2 and every `len` at least 1, else the delta is corrupt. Within a
segment the operations follow `0x50`'s offset and literal rules (a kind-2 `d` is not 0, no literal
operation follows a literal operation; else corrupt); copies of 1 byte anywhere, and a last copy of
any length, are valid there. Decoders check in this order: the new length against the output limit
(too large); `count` at most the bytes left after it (else truncated, each segment taking a byte at
least), then at least 2 (corrupt); the table, read whole (cut: truncated); then the sums and the
`len`s of 0 (corrupt where a `len` is 0, the `len`s miss `new_len` or the `size`s the rest of the
delta); then the segments, a fault named in segment order. Written when level 0 parses an input in
windows (cut for the encoder's logical jobs, not its threads; see the segmented layout).


## zstd frame after the base (`0x90`)

**Delta:** `0x90`, then one zstd frame (RFC 8878; magic `28 b5 2f fd`, not a skippable frame)
of the new data, to the end of the delta, with its content size declared and no dictionary ID
field (`Dictionary_ID_flag` 0), whose matches may reach back past the frame's start into the
base: the frame is decoded as if the base were output already, and the new data is what it
appends (as `zstd --patch-from` writes; libzstd decodes it with the base as reference prefix).
The frame is single segment (descriptor bit 5 set), with no checksum (bit 2 clear), bit 4 clear,
no dictionary ID, and its content size `S` in the field libzstd picks: 1 byte below 256,
2 bytes (`S − 256`) below 65,792, 4 bytes below 2^32 − 1, else 8; the descriptor is thus `0x20`,
`0x60`, `0xA0` or `0xE0`, and any other is corrupt. Every block gives at least one byte, but the
one last raw block of an empty frame; any other block is corrupt, as is any frame a zstd decoder
refuses. Matches may reach back to the start of the base, and within the new data as far as its
start. Level 2 writes it for mostly new binary data
of 1 to 32 MiB where it is clearly smaller than the coded delta. Optional: decoders built
without the `zstd` feature refuse `0x90`.

## History layer (`0x08`)

A delta can be decoded *after a history*: the earlier versions of the data, oldest first,
each given whole or as a delta that rebuilds it after the versions before it. Versions are
named by how far back they are from the delta: 1 is the version just before it. Every delta
without this layer is a delta against version 1 back (its base), so a chain of ordinary deltas
is a history as it stands.

**Delta:** `0x08`, a varint `c ≥ 1`, then `c` varints `g_1 … g_c`; the versions it was made against
are `b_1 = g_1 + 1` and `b_i = b_{i-1} + g_i + 1` back (increasing). With `c = 1`, `b_1` is at
least 34 (version 1 back is an ordinary delta, 2-33 back a reference byte; corrupt otherwise). Then the inner delta: any delta
but this layer, a reference or a checked delta, against those versions joined end to end in that
order (nearest first). A delta starting with a reference byte (`j << 3 | 0b100`, `j` 0-31) is one
against the single version `j + 2` back, and its inner delta (any delta but a history layer, a
reference or a checked delta) follows. The byte alone (nothing after it): the new data is that
version itself. An inner delta after a reference byte that rebuilds that version is corrupt. A decoder given fewer than `b_c` versions before the delta refuses it and reports
`b_c`; it rebuilds only the versions the delta needs, and those their deltas need. The selector
table: `c = 0` is corrupt, as are `c = 1` with `b_1` below 34 (checked after the selectors are
read) and a sum past the address space; a `c` larger than the bytes left
after it (each selector takes a byte at least) is truncated as soon as it is read, and so is a
table cut short. Decoders check in this order: the selectors
(or the reference byte) and that the inner delta is not a history layer or a reference
(corrupt); then the versions given (needs earlier); then they rebuild the versions needed, where
a version given as a delta that reaches past the history counts from the delta being decoded
(a version `k` back whose delta reaches `b` back from it needs `k + b`; the most over all such
is reported); then the inner delta, with its own grammar (a checked delta inside is corrupt
only once the versions are there). `describe` walks the whole grammar first.

The encoder names version 1 back and the earlier versions that hold content-defined fingerprints of
the new data that version 1 back lacks, greedily by how many each adds (fingerprint: a hash of the
16 bytes before each position where a gear hash has its top 4 bits zero). It keeps the smaller of
this and the ordinary delta against version 1 back. The fingerprints are the encoder's choice, not
part of the format, and so are its limits: by default it considers every version given, within 1 GiB
of earlier versions (nearest first), and names at most 7 besides version 1 back; a caller can change
or remove each (the format names versions at any distance).

## Font layer (`0x80`)

`0x80`, a varint of the new data's length, a varint for the base (0: as it is; 2 or 3:
transformed too, with that repeat threshold; 4 or 5: version 2, below; 1, transformed with
the threshold chosen as the encoder chooses it, is retired (2026-11-21, never written); others
are kept for later versions), then a delta ("Layers inside layers" says which) of the
transformed new data against the transformed base (or the base as it is). The decoder
transforms the base as below (it must be a font the transform takes), decodes the inner delta
to the transformed new data and turns that back into the font, which must be exactly the length
declared (in version 2 as well; a font of another length is corrupt). Encoders write 0, 2 or 3 here,
and 4 or 5 where version 2 (below) comes out smaller. Where the caller set an output limit, the
length is held against it as soon as it is read, before the base value (too large). With no limit
set, a length past what the decoder can address is too large only after the base value, so a value
kept for later versions there reads alike on every target. Decoders check in this order: the
length and the caller's limit (too large), the base value (1 or above 5: unsupported version), a
length past the address space (too large); in version 1 the
base transformed (where the value is 2 or 3; a base the transform does not take: corrupt), the
inner delta's grammar, the inner delta, then the font turned back and its length; in version 2
the base read as a font (corrupt if it is not one), the glyph map against its glyph count, the
base's set transformed, the inner delta's grammar, the inner delta, then the font rebuilt and
its length.

**Which fonts.** At least 4,096 bytes and sfnt version `00 01 00 00` or `true`. The table
directory is read in full: a u16 table count at 4, then that many 16-byte records from 12 (tag,
checksum, u32 offset, u32 length, big-endian), each readable and its range inside the data (a
record that is not: not a font); tables `glyf`, `loca` and `head` present (where a tag repeats,
its last record counts); `glyf` and `loca` not overlapping, where ranges `[a, a + m)` and
`[b, b + n)` overlap when `a < b + n` and `b < a + m` (so an empty table strictly inside the other
overlaps it, one at its start or end does not); `indexToLocFormat` (an i16 at `head` + 50, inside
the data) 0 (short offsets: u16 halves) or 1 (u32), any other value: not a font; glyph count =
`loca` length / entry size − 1 (a `loca` shorter than one entry: not a font).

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

The decoder reads the header's varints in order: a font length above the layer's declared
length is too large; then it refuses, as corrupt, a repeat threshold
other than 2 or 3 or a flag above bit 3; more than 65,535 glyphs or a `loca` longer than 4 bytes
per glyph and one; a font length below the two tables' lengths. Then come the rest (the font
length minus the two tables' lengths, in bytes), the 13 stream lengths and the streams, which end
the form. It puts the two tables back by offset, `glyf` first where the offsets are equal: the
rest's bytes up to the first table's offset, that table, the rest's bytes up to the second's
offset (which must not lie before the first table's end), the second table, then the rest of the
rest. An offset beyond what the rest holds is corrupt. A font whose tables overlap (above) is
never transformed, and this order puts back any font that is. The form is data the inner delta
rebuilt, not the delta: any fault in it is corrupt (a varint it cuts short included), as is
reading past the end of a stream. Every stream must be read to its end (as in version 2); a
stream that holds more is corrupt.

**Glyphs of a font.** Glyph `k` is the bytes of `glyf` from `loca[k]` to `loca[k + 1]` (short
offsets doubled). An entry below the one before it, or past `glyf`'s length, makes the font one
the transform does not take. Bytes of `glyf` outside every glyph (before `loca[0]`, after the
last entry) are in no stream: the transformed form leaves them out. Such a font does not give
itself back, so encoders do not transform it. A decoder transforming a base (base varint 2 to
5) runs the transform below as it is and does not check that it gives the base back. Glyph by
glyph:
- 0 bytes: empty (kind 0).
- fewer than 10 bytes, or a contour count (i16 at 0) of 0 or −2: raw (kind 4).
- a contour count `n > 0`: simple if it parses and is canonical, else raw.
  - It parses when:
    - `n` end points (u16 from byte 10) rise strictly (`points` = the last + 1);
    - the instruction length (u16) and the instructions follow;
    - the flags (a byte each; bit 3 set: the next byte repeats the flag that many more times)
      give exactly `points` flags (a repeat running past them: raw);
    - the coordinates follow, all x then all y, per flag and axis: with the short bit (x `0x02`,
      y `0x04`) a byte, negative unless the same bit (x `0x10`, y `0x20`) is set; else with the
      same bit 0; else an i16.

    Reading past the glyph: raw.
  - It is canonical when its flag bytes are exactly those written back from its points (the
    simple glyph paragraph below) and the box of its points (the least and greatest running sums
    of x and of y from 0) fits i16 on every side.
  - It is kind 2 when its first flag has bit 6, else 1. Its data ends after the y coordinates.
  - A glyph of more than 65,535 points (its last end point 65,535: one point more than the
    rebuild takes) is raw, however it parses.
- a contour count below 0 other than −2: composite (kind 3) if its components end inside the
  glyph, else raw. Its data ends after them. *Components* from byte 10: each a u16 flag word,
  2 bytes (the glyph index), its arguments (4 bytes with flag 1, else 2), then its transform (2
  bytes with flag 8, else 4 with `0x40`, else 8 with `0x80`, else none). Another component
  follows while flag `0x20` is set. If any had flag `0x100`, a u16 instruction length and that
  many bytes follow the last.

A non-raw glyph's padding (the bytes after its data) must be under 256 bytes. If any is longer,
the transform does not take the font at all, so a base like that is corrupt to the decoder.
`loca` is rebuilt (flag bit 1) when it equals the offsets the glyphs' lengths give: running sums
from 0, one more than the glyph count, each as a u32, or for short offsets halved as a u16 (every
sum even and below 2^17). Otherwise it goes as it is after the raw glyphs. A form with bit 1
clear whose stored `loca` equals the rebuilt one is corrupt.

**Points.** Points per contour and instruction lengths are 255UInt16 (W3C WOFF2, 5.1):
- a byte `b` below 253 is `b`;
- 255 and a byte `x`: 253 + `x`;
- 254 and a byte `x`: 506 + `x`;
- 253 and a big-endian u16: that value.

Encoders write the shortest form: 253 + `x` from 253 to 505, 506 + `x` from 506 to 761, the
u16 from 762. Decoders take every form. A point's flag byte holds bit 7, set if the point is
off-curve, and in bits 0–6 its class `c`. The class says how many data bytes the point takes and
what its delta `(dx, dy)` is. Signs: the x sign bit is bit 0 of `c`, the y sign bit is bit 1, and
a set bit means `+`, a clear one `−`. `b0`, `b1`, ... are the point's data bytes. These are
WOFF2's 128 triplet encodings:

| class | bytes | dx | dy |
|---|---|---|---|
| 0–9 | 1 | 0 | ±(`((c & 0x0E) << 7) + b0`), sign bit 0 |
| 10–19 | 1 | ±(`(((c − 10) & 0x0E) << 7) + b0`), sign bit 0 | 0 |
| 20–83 (`g = c − 20`) | 1 | ±(`1 + (g & 0x30) + (b0 >> 4)`) | ±(`1 + ((g & 0x0C) << 2) + (b0 & 0x0F)`) |
| 84–119 (`g = c − 84`) | 2 | ±(`1 + ((g / 12) << 8) + b0`) | ±(`1 + (((g % 12) >> 2) << 8) + b1`) |
| 120–123 | 3 | ±(`(b0 << 4) + (b1 >> 4)`) | ±(`((b1 & 0x0F) << 8) + b2`) |
| 124–127 | 4 | ±(`(b0 << 8) + b1`) | ±(`(b2 << 8) + b3`) |

A delta of −0 is 0. The encoder takes the first row whose condition holds:
1. `dx = 0` and `|dy| < 1280`;
2. `dy = 0` and `|dx| < 1280`;
3. both magnitudes below 65;
4. both below 769;
5. both below 4,096;
6. otherwise the last row.

Where a row's formula adds 1, the bits it stores are of the magnitude − 1. A delta of 0 takes a
set sign bit (it counts as positive) wherever its axis has one. Only classes 0–19 and 120–127
hold a 0: class 1 for `dx = dy = 0` (the y sign set), and in classes 120–127 a 0 beside a
magnitude of at least 1,280.

A simple glyph is its contour count, box, end points (running sums of the points per contour,
minus one), instruction length (u16) and instructions, then its flags and coordinates as
TrueType compilers write them: per point a flag of the on-curve bit, 0x40 on the first point
of kind 2, and per axis a delta of 0 as "same" (0x10 for x, 0x20 for y), one of magnitude
below 256 as "short" (0x02 / 0x04) with the "same" bit as the sign (set: positive), else two
bytes; runs of equal flags of at least the threshold (and at most 256) are written as the flag
with 0x08 and the run length − 1, others one by one; then the x bytes, then the y bytes. Then
its padding. A glyph the encoder cannot write back so is raw. The decoder rebuilds a glyph of
kind 1 or 2 from:
- its contour count, an i16 (below 0: corrupt);
- per contour its points, as a running sum (a sum of 0 at any contour, or one above 65,535 at
  the end, is corrupt), the end points being the sums minus one;
- per point a flag byte and its data;
- its box bit (any byte but 0 means stored) and then either the stored box (8 bytes) or the box
  of its points: least x, least y, greatest x, greatest y of the running sums from 0, each as its
  low 16 bits (a glyph without points writes `FF FF FF FF 00 00 00 00`);
- its instruction length (255UInt16) and instructions.

A delta that does not fit an i16 is corrupt. A composite glyph is its contour count and box as
they are (streams 2 and 7), then its components (stream 10, as long as the rule above makes
them). A raw glyph is its bytes. Kinds above 4 are corrupt. Every non-raw glyph then takes its
padding (its length from stream 12, the bytes from 13). With `loca` rebuilt, each glyph's offset
is the sum of the lengths before it, halved for short offsets: an odd sum is corrupt there, in
either version. The encoder
chooses the threshold with fewer raw glyphs among the first 256 glyphs, and writes the layer
only where the transform gives the font back exactly and the delta comes out smaller (from
level 3).

### Font layer, version 2 (base varint 4 or 5)

Version 2 copies the glyphs the new font shares with the base and transforms only the others.
After the base varint (4 + the base's repeat threshold − 2):

1. a varint: the new font's glyph count (at most 65,535);
2. a varint: the number of runs (at least 1, at most the glyph count); per run, in order: a varint gap (its
   first new glyph minus the end of the run before, 0 for the first from glyph 0), a varint of
   its base glyph minus its new glyph, zigzag-coded (`(d << 1) ^ (d >> 63)`), and a varint
   length (at least 1). A run's glyphs are the base's glyphs `base .. base + length` byte for
   byte (their `glyf` bytes as `loca` delimits them). Runs end inside both fonts. A run with
   gap 0 after another must not have the same base offset as it (the two are one run; corrupt);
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
