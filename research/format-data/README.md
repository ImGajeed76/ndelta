# The format's built-in data

The tables an ndelta decoder needs besides research/FORMAT.md, as plain text a decoder in any
language can read. They are normative: FORMAT.md lists each file's SHA-256 ("Built-in data"),
and the test `format_data_is_the_codes_tables` (crates/ndelta/src/format_data.rs) holds every
file, and those SHA-256 lines, to the tables the decoder itself uses, byte for byte. The decoder
keeps its own copies, packed; these files are not in the library.

## Common form

UTF-8 text, lines ending in `\n`. Lines starting with `# ` are comments (each file starts with
a line saying what it holds and one naming its columns). Every other line is one record of
tab-separated fields; numbers are decimal, without signs unless negative. Records are in the
order of their key fields (numbers ascending), and a table has a record for every key in its
range unless its section says otherwise.

## Files

**`dictionary.tsv`** (FORMAT.md, "Static dictionary"). One record per word, ranks 0 to 3,901:
`rank`, then the word's bytes as lower-case hex (4 to 24 bytes; 32,760 in all).

**`operation-priors.tsv`** (FORMAT.md, "Inline layout": the operation model's priors). One
record per cell, indexes 0 to 12,545: `index`, `prior`, a 12-bit probability (out of 4,096) of a
0 bit, or 0 for a cell with no prior. Which model cell each index is, FORMAT.md's model text says.

**`literal-prior.tsv`** (FORMAT.md, "Inline layout": the literal prior). One record per byte
before, 0 to 255: the byte, then 256 counts, how often each byte 0 to 255 followed it. A row
sums to about 4,096 (4,006 to 4,140: the training's rounding); the model takes the counts as
they are.

**`literal-prior-common.tsv`** (the literal prior's common pairs). One record per byte before,
0 to 255: the byte, then 256 digits, `1` where that pair is common (some context of the prior
gives the byte after the byte before at least 16/4,096), else `0`.

**`fast-literal-contexts.tsv`** (FORMAT.md, "Fast layout"). One record per table set (0 to 2)
and literal-context value (0 to 1,279: 256 values of the byte before for each of the 5 classes
of the byte two before, `codec.EARLIER_CLASS`): `set`, `value`, `context`, the literal context (0 to 47).

**`fast-frequencies.tsv`** (FORMAT.md, "Fast layout"). The static frequencies of the fast
layout's groups: `set` (0 to 2), `group` (`runs`, `sources`, `lengths` or `literals`), `context`,
`symbol`, `frequency`. Only symbols with a frequency are listed, in the order the tables give
them (symbols ascending); a context's frequencies and the escape's frequency of 1 sum to 1,024.

**`fast-word-frequencies.tsv`** (FORMAT.md, "Fast layout": dictionary words). `set` (0 to 2),
`context` (literal context 0 to 47), `form` (0 to 11, as FORMAT.md numbers word forms),
`frequency`, out of 1,024.

**`fast-word-ranks.tsv`**. The 32 rank codes of dictionary words in the fast layout: `code`,
`frequency`; with the escape's frequency of 1 they sum to 1,024.

**`small-tables.tsv`** (FORMAT.md, "Built-in data": the smaller tables). `table`, `index`,
`value`: every entry of each table, booleans as 0 and 1. Tables are named by the source's module
and constant, which FORMAT.md's sections use:

| table | entries | what |
|---|---|---|
| `codec.BINARY_CLASS` | 256 | classes of a byte in binary data for the copy flag: zero, `FF`, below `10`, other ASCII, other high |
| `codec.EARLIER_CLASS` | 256 | classes of the byte two before a literal, in its context |
| `codec.X86`, `codec.X86_FARTHER` | 256, 8 | x86-64 byte properties (bits: 1 rel32 opcode, 2 Jcc, 4 RIP-relative ModRM, 8 RIP opcode); the next distance to an opcode 1-4 bytes back after one more byte |
| `soft.CLASS`, `soft.CLASS7` | 256 each | byte classes of soft sources: lower case, upper case, digit, space or tab, newline, high, other; and that class times 7 |
| `model.MIX_CLASS` | 256 | classes of the byte before for the mixed literal model: zero, `FF`, below `10`, other ASCII, other high |
| `fast2.CLASS` | 256 | the fast layout's second form: byte classes |
| `fast2.CONTEXTS`, `fast2.ALPHABETS` | 5 each | its groups' context counts and alphabet sizes |
| `fast.ALPHABETS`, `fast.ESCAPE_BITS`, `fast.CONTEXTS` | 4 each | the first form's groups: alphabet sizes, escape widths, context counts |
| `fast.FIELD_ALPHABETS`, `fast.FIELD_CONTEXTS`, `fast.FIELD_OFFSETS` | 4 each | the approximate layout's field groups |
| `approx.FIELD_LEAD` | 256 | bytes that can come right before a reference field: `E8`, `E9`, a conditional jump's second byte, RIP-relative ModRM bytes |
| `cm.SQUASH_POINTS`, `cm.APM_START` | 33 each | context mixing's squash points and APM start |
| `words.CODE_ORDER` | 158 | the word layer's code order |
| `fast_approx.FRACTION` | 16 | the fast approximate layout's `2^(-j/16)` in 16 bits, `j` 0 to 15 |
| `filter.RIP_OPS`, `filter.RIP_OPS_0F` | 18, 10 | x86-64 opcodes whose `ModRM` byte can have a RIP-relative field, alone and after `0F` |

**`dex-opcodes.tsv`** (FORMAT.md, "Filter 3's rewriting": filter 10's instruction walk). One
record per opcode, 0 to 255: `opcode`, `units` (the instruction's size in 16-bit code units, 1 to
5; 1 for opcodes the DEX format leaves unused; payloads, opcode 0 with a high byte 1 to 3, are
sized by FORMAT.md's rule instead), `table` (the ID table the index operand at code unit 1 refers
to: `strings`, `types`, `protos`, `fields`, `methods`, or `-` for none) and `bits` (that
operand's width, `16` or `32`, or `-`).

## Regenerating

Never needed for the format (the tables do not change); when a table is added, run
`cargo test -p ndelta --lib format_data::write_format_data -- --ignored`, which writes the files
and prints the SHA-256 lines for FORMAT.md.
