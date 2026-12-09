//! The fast layout: operations as a few symbols each, coded with static tables.
//!
//! A copy becomes a literal-run code, a source code and a length code (zstd-style: exact
//! below 16, then two codes per power of two, the rest as raw bits), and literals are coded
//! in a context chosen by the byte before them. All symbols share one rANS stream whose
//! frequencies are fixed, learned from real file histories (`fast_tables.rs`), so decoding
//! needs no model setup and one table lookup per symbol. Symbols a table has never seen
//! are sent as an escape followed by raw bits.

use crate::prelude::*;

use crate::sync::Once as OnceLock;

use crate::Error;
use crate::codec::{
    DIAGONAL, EARLIER_CLASSES, OLDER_TARGETS, REPS, Src, State, earlier_class, lit_context,
};

/// Values of [`lit_context`].
const LIT_CONTEXT_VALUES: usize = 256 * EARLIER_CLASSES;
use crate::fast_tables::{LITERAL_CONTEXTS, SETS};

mod write;
mod price;
mod read;
// The parts above, split by topic: their items are used here and by each other as in one file.
#[allow(clippy::wildcard_imports)]
pub(crate) use self::{write::*, price::*, read::*};

/// One set of trained frequencies (symbol, frequency) per context of each group.
#[derive(Debug)]
pub(crate) struct TableSet {
    /// Literal context of each [`lit_context`] value (byte before, class of the byte two
    /// before): clusters of values that tend to be followed by the same bytes.
    pub(crate) literal_context: [u8; LIT_CONTEXT_VALUES],
    pub(crate) runs: &'static [&'static [(u16, u16)]],
    pub(crate) sources: &'static [&'static [(u16, u16)]],
    pub(crate) lengths: &'static [&'static [(u16, u16)]],
    pub(crate) literals: &'static [&'static [(u16, u16)]],
}

/// Bits that select the table set.
pub(crate) const SET_BITS: u32 = SETS.len().next_power_of_two().trailing_zeros();

pub(crate) const SCALE_BITS: u32 = crate::fse::LOG;
pub(crate) const SCALE: u32 = 1 << SCALE_BITS;
const ESC_FREQ: u16 = 1;

/// Each power of two above 16 is split into `1 << SUB_BITS` codes.
const SUB_BITS: u32 = 1;
pub(crate) const LEN_CODES: usize = 16 + (64 - 4) * (1 << SUB_BITS);
/// The copy-length code after the others: the copy runs to the end of the output (its length is
/// implied). 299 of 300 real small deltas end with such a copy, whose length took a code and
/// ~13 raw bits. Outside the approximate layout it is the last symbol decoded and reads no state
/// bits: it costs nothing (its frequency, 8 of 1024 in every trained length table, costs ~0.01
/// bit per other length).
const LEN_REST: usize = LEN_CODES;
/// Copy lengths' alphabet: the length codes and [`LEN_REST`].
const COPY_LEN_CODES: usize = LEN_CODES + 1;
/// A copy to the end takes [`LEN_REST`] where its length code has at least this many raw bits
/// (shorter ones cost about as much coded), or else outside the approximate layout in a delta
/// whose length tables are static: there it costs nothing, where in a fitted table it would be
/// one more symbol to describe.
const REST_FROM_BITS: u32 = 3;
/// Source codes: the four repeats, the diagonal, the last base copy's distance from the
/// cursor again, the last target distance again, then distance codes.
const SRC_REPEAT_DELTA: usize = 5;
const SRC_REPEAT_TARGET: usize = 6;
const SRC_DISTANCES: usize = 7;
const SRC_CODES: usize = SRC_DISTANCES + 3 * LEN_CODES;
/// The source code after the others: the copy is the base's end, to the end of the output (its
/// length implied, none follows). Most small deltas end with such a copy, whose source took a
/// code and raw distance bits. Outside the approximate layout it is the last symbol decoded and
/// reads no state bits: it costs nothing (frequency 1 of 1024 in every trained source table).
const SRC_SUFFIX: usize = SRC_CODES;
/// Copy sources' alphabet: the source codes and [`SRC_SUFFIX`].
const SRC_SYMBOLS: usize = SRC_CODES + 1;
const LEN_ESC_BITS: u32 = 8;
const SRC_ESC_BITS: u32 = 9;
const LIT_ESC_BITS: u32 = 8;

/// Code of a length-like value and how many raw bits follow it: exact below 16, then the
/// power of two and the next `SUB_BITS` bits.
#[allow(clippy::cast_possible_truncation)]
pub(crate) const fn len_code(v: u64) -> (usize, u32) {
    if v < 16 {
        return (v as usize, 0);
    }
    let b = v.ilog2();
    let sub = ((v >> (b - SUB_BITS)) & ((1 << SUB_BITS) - 1)) as usize;
    (16 + ((b as usize - 4) << SUB_BITS) + sub, b - SUB_BITS)
}

/// The value with code `code` whose raw bits are `extra`.
pub(crate) fn len_value(code: usize, extra: u64) -> u64 {
    if code < 16 {
        return code as u64;
    }
    let b = ((code - 16) >> SUB_BITS) + 4;
    let sub = ((code - 16) & ((1 << SUB_BITS) - 1)) as u64;
    (1 << b) | (sub << (b - SUB_BITS as usize)) | extra
}

pub(crate) fn extra_bits(code: usize) -> u32 {
    if code < 16 {
        0
    } else {
        u32::try_from(((code - 16) >> SUB_BITS) + 4).unwrap_or(0) - SUB_BITS
    }
}

/// Kind of the copy `src` is, as the contexts after it see it (see [`State::kind`]).
pub(crate) const fn kind_of(src: Src) -> usize {
    match src {
        Src::Rep(0) => 1,
        Src::Rep(DIAGONAL) => 3,
        Src::Rep(_) => 2,
        Src::Base(_) => 4,
        Src::Target(_) => 5,
    }
}

/// One context's static distribution: a tANS table over the alphabet plus an escape.
pub(crate) struct Table {
    pub(crate) fse: crate::fse::Table,
    pub(crate) escape: usize,
}

/// Frequencies of a trained table over `alphabet` symbols plus the escape.
#[allow(clippy::disallowed_methods)] // a trained table's alphabet: at most 256 symbols and a set's words
#[allow(clippy::cast_possible_truncation)]
fn trained_freq(trained: Packed<'_>, alphabet: usize) -> Vec<u16> {
    let mut freq = vec![0u16; alphabet + 1];
    for (symbol, f) in trained.iter() {
        freq[usize::from(symbol)] = f;
    }
    freq[alphabet] = escape_of(trained.freqs.is_empty(), alphabet).1;
    freq
}

impl Table {
    /// A table for coding only: decoding goes through [`Static::entry`] / [`Static::decoding`].
    fn for_encoding(trained: Packed<'_>, alphabet: usize) -> Self {
        Self {
            fse: crate::fse::Table::for_static_encoding(&trained_freq(trained, alphabet)),
            escape: alphabet,
        }
    }

    fn freq(&self, symbol: usize) -> u16 {
        self.fse.freq(symbol)
    }
}

/// A static table, built when first used: for coding, or for decoding only (a
/// small delta's decode built all of them both ways, half its time and most of its page
/// faults).
struct Static {
    trained: Packed<'static>,
    alphabet: usize,
    /// Filled as lookups need it, as few tables decode without states (a decode of the set
    /// builds all its `Static`s).
    index: crate::fse::LazyIndex,
    // Boxed: a decode builds the `Static`s of its set (67), and their size is memory new to
    // the process.
    full: OnceLock<Box<Table>>,
    decoding: OnceLock<Box<[u32; crate::fse::SIZE]>>,
    /// Symbols this process decoded without the decoding states.
    lazily: core::sync::atomic::AtomicU32,
}

impl Static {
    const fn new(trained: Packed<'static>, alphabet: usize) -> Self {
        Self {
            trained,
            alphabet,
            index: crate::fse::LazyIndex::new(),
            full: OnceLock::new(),
            decoding: OnceLock::new(),
            lazily: core::sync::atomic::AtomicU32::new(0),
        }
    }

    fn full(&self) -> &Table {
        self.full.get_or_init(|| Box::new(Table::for_encoding(self.trained, self.alphabet)))
    }

    fn escape(&self) -> (u16, u16) {
        escape_of(self.trained.freqs.is_empty(), self.alphabet)
    }

    /// Whether the process has decoded [`BUILD_AFTER`] symbols without the decoding states,
    /// counting this one: as many as one delta decodes before building them. A process that
    /// decodes many small deltas (a version store reading history) builds the tables they use
    /// once instead of paying for them symbol by symbol in every delta (level 3, deltas of
    /// changed text under 4 KB: most of the decoding instructions).
    fn decoded_enough(&self) -> bool {
        self.lazily.fetch_add(1, core::sync::atomic::Ordering::Relaxed) >= BUILD_AFTER
    }

    /// The decoding entry of `state`, without building the table.
    fn entry(&self, state: usize) -> u32 {
        self.index.entry(&self.trained, self.escape(), state)
    }

    /// The decoding states, built when first asked for.
    fn decoding(&self) -> &[u32; crate::fse::SIZE] {
        let escape = self.escape();
        self.decoding.get_or_init(|| {
            #[cfg(ndelta_knobs)]
            crate::tune::work::add("tables", &[("built", 1)]);
            crate::fse::decoding_states(self.trained.iter().chain(core::iter::once(escape)))
        })
    }
}

/// The escape of a trained table over `alphabet` symbols (`empty` if it has no others),
/// with its frequency.
#[allow(clippy::cast_possible_truncation)]
const fn escape_of(empty: bool, alphabet: usize) -> (u16, u16) {
    (alphabet as u16, if empty { SCALE as u16 } else { ESC_FREQ })
}

/// A group's trained tables, one per context.
type Trained = &'static [&'static [(u16, u16)]];

/// A table's pairs as the binary holds them: the frequencies in a byte each ([`WIDE`] and above
/// stand for [`Packed::wide`]), the symbols' low bytes, and the first pair whose symbol is 256
/// or more (alphabets are below 512).
#[derive(Clone, Copy)]
struct Packed<'a> {
    freqs: &'a [u8],
    symbols: &'a [u8],
    high: u16,
    /// The table's frequencies of [`WIDE`] or more, in order: a table has at most two.
    wide: [u16; 2],
}

/// Frequency bytes from this up stand for a table's [`Packed::wide`] frequencies.
const WIDE: u8 = 254;

/// A frequency byte of a table whose wide frequencies are `wide`.
#[inline(always)]
fn widened(f: u8, wide: [u16; 2]) -> u16 {
    if f >= WIDE { wide[usize::from(f & 1)] } else { u16::from(f) }
}

impl crate::fse::Pairs for Packed<'_> {
    #[inline(always)]
    fn len(&self) -> usize {
        self.freqs.len()
    }

    #[inline(always)]
    fn symbol(&self, i: usize) -> u16 {
        self.symbols.get(i).map_or(0, |&low| u16::from(low) | if i >= usize::from(self.high) { 0x100 } else { 0 })
    }

    #[inline(always)]
    fn freq(&self, i: usize) -> Option<u16> {
        self.freqs.get(i).map(|&f| widened(f, self.wide))
    }
}

impl Packed<'_> {
    fn iter(self) -> impl Iterator<Item = (u16, u16)> {
        let (high, wide) = (usize::from(self.high), self.wide);
        self.freqs.iter().zip(self.symbols).enumerate().map(move |(i, (&f, &low))| {
            (u16::from(low) | if i >= high { 0x100 } else { 0 }, widened(f, wide))
        })
    }
}

/// The trained tables of [`SETS`] as the binary holds them ([`Packed`]; 35 KB instead of
/// 73 KB, and no pointers to relocate). Table `t` (in set order, groups in order) has pairs
/// `PACKED_STARTS[t]..PACKED_STARTS[t + 1]`.
static PACKED_FREQS: [u8; pack(&mut [], &mut [], &mut [])] = {
    let mut freqs = [0; pack(&mut [], &mut [], &mut [])];
    pack(&mut freqs, &mut [], &mut []);
    freqs
};

/// The tables' symbols (low bytes), each table's once where tables share them (2.4 KB of the
/// 18.4 KB), table `t`'s from `SYMBOL_STARTS[t]` on.
static PACKED_SYMBOLS: [u8; pack_symbols(&mut [], &mut [])] = {
    let mut symbols = [0; pack_symbols(&mut [], &mut [])];
    pack_symbols(&mut symbols, &mut []);
    symbols
};

static SYMBOL_STARTS: [u16; SETS.len() * SET_CONTEXTS] = {
    let mut starts = [0; SETS.len() * SET_CONTEXTS];
    pack_symbols(&mut [], &mut starts);
    starts
};

/// Writes [`PACKED_SYMBOLS`] and [`SYMBOL_STARTS`] (each if long enough) and returns how many
/// symbol bytes there are: a table whose symbols' low bytes are an earlier one's takes its.
#[allow(clippy::cast_possible_truncation)]
const fn pack_symbols(symbols: &mut [u8], starts: &mut [u16]) -> usize {
    let mut tables: [&[(u16, u16)]; SETS.len() * SET_CONTEXTS] = [&[]; SETS.len() * SET_CONTEXTS];
    let mut placed = [0usize; SETS.len() * SET_CONTEXTS];
    let (mut n, mut t, mut set) = (0, 0, 0);
    while set < SETS.len() {
        let groups = [SETS[set].runs, SETS[set].sources, SETS[set].lengths, SETS[set].literals];
        let mut group = 0;
        while group < GROUPS {
            let mut ctx = 0;
            while ctx < groups[group].len() {
                let table = groups[group][ctx];
                tables[t] = table;
                // An earlier table with the same symbols' low bytes.
                let mut u = 0;
                while u < t && !same_low_bytes(tables[u], table) {
                    u += 1;
                }
                placed[t] = if u < t { placed[u] } else { n };
                if u == t {
                    let mut k = 0;
                    while k < table.len() {
                        if n + k < symbols.len() {
                            symbols[n + k] = table[k].0 as u8;
                        }
                        k += 1;
                    }
                    n += table.len();
                }
                if t < starts.len() {
                    starts[t] = placed[t] as u16;
                }
                t += 1;
                ctx += 1;
            }
            group += 1;
        }
        set += 1;
    }
    assert!(n < 1 << 16);
    n
}

/// Whether the symbols of `a` and `b` have the same low bytes.
const fn same_low_bytes(a: &[(u16, u16)], b: &[(u16, u16)]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut k = 0;
    while k < a.len() {
        if a[k].0 & 0xff != b[k].0 & 0xff {
            return false;
        }
        k += 1;
    }
    true
}

static PACKED_STARTS: [u16; SETS.len() * SET_CONTEXTS + 1] = {
    let mut starts = [0; SETS.len() * SET_CONTEXTS + 1];
    pack(&mut [], &mut starts, &mut []);
    starts
};

/// Per table, [`Packed::high`] and [`Packed::wide`].
static PACKED_HIGH: [(u16, [u16; 2]); SETS.len() * SET_CONTEXTS] = {
    let mut high = [(0, [0; 2]); SETS.len() * SET_CONTEXTS];
    pack(&mut [], &mut [], &mut high);
    high
};

/// Contexts of a table set.
const SET_CONTEXTS: usize = CONTEXTS[0] + CONTEXTS[1] + CONTEXTS[2] + CONTEXTS[3];

/// Writes the trained tables' [`PACKED_FREQS`], [`PACKED_STARTS`] and [`PACKED_HIGH`] (each if
/// long enough) and returns how many pairs there are.
#[allow(clippy::cast_possible_truncation)]
const fn pack(freqs: &mut [u8], starts: &mut [u16], high: &mut [(u16, [u16; 2])]) -> usize {
    let (mut pairs, mut table) = (0, 0);
    let mut set = 0;
    while set < SETS.len() {
        let groups = [SETS[set].runs, SETS[set].sources, SETS[set].lengths, SETS[set].literals];
        let mut group = 0;
        while group < GROUPS {
            assert!(groups[group].len() == CONTEXTS[group]);
            let mut ctx = 0;
            while ctx < groups[group].len() {
                if table < starts.len() {
                    starts[table] = pairs as u16;
                }
                let first_high = pack_table(groups[group][ctx], freqs, &mut [], pairs);
                if table < high.len() {
                    high[table] = first_high;
                }
                pairs += groups[group][ctx].len();
                table += 1;
                ctx += 1;
            }
            group += 1;
        }
        set += 1;
    }
    if table < starts.len() {
        starts[table] = pairs as u16;
    }
    assert!(pairs < 1 << 16);
    pairs
}

/// Writes `pairs` (in ascending symbol order, below 512) to `freqs` and `symbols` from `n`
/// (as far as they are long enough); returns the first pair whose symbol is 256 or more, and
/// the [`Packed::wide`] frequencies.
#[allow(clippy::cast_possible_truncation)]
const fn pack_table(pairs: &[(u16, u16)], freqs: &mut [u8], symbols: &mut [u8], n: usize) -> (u16, [u16; 2]) {
    let mut high = pairs.len();
    let (mut wide, mut wides) = ([0; 2], 0);
    let mut k = 0;
    while k < pairs.len() {
        let (symbol, f) = pairs[k];
        assert!(symbol < 0x200 && (k == 0 || symbol > pairs[k - 1].0));
        if symbol >= 0x100 && high == pairs.len() {
            high = k;
        }
        let f = narrowed(f, &mut wide, &mut wides);
        if n + k < freqs.len() {
            freqs[n + k] = f;
        }
        if n + k < symbols.len() {
            symbols[n + k] = symbol as u8;
        }
        k += 1;
    }
    (high as u16, wide)
}

/// The byte of frequency `f` in a table with `wides` [`Packed::wide`] frequencies so far.
#[allow(clippy::cast_possible_truncation)]
const fn narrowed(f: u16, wide: &mut [u16; 2], wides: &mut usize) -> u8 {
    if f < WIDE as u16 {
        return f as u8;
    }
    assert!(*wides < 2);
    wide[*wides] = f;
    *wides += 1;
    WIDE - 1 + *wides as u8
}

/// Table `t` of the trained tables.
fn packed(t: usize) -> Packed<'static> {
    let (from, to) = (usize::from(PACKED_STARTS[t]), usize::from(PACKED_STARTS[t + 1]));
    let (high, wide) = PACKED_HIGH[t];
    let symbols = usize::from(SYMBOL_STARTS[t]);
    Packed { freqs: &PACKED_FREQS[from..to], symbols: &PACKED_SYMBOLS[symbols..symbols + to - from], high, wide }
}

/// Each table set's [`TableSet::literal_context`].
static LITERAL_CONTEXT: [[u8; LIT_CONTEXT_VALUES]; SETS.len()] = {
    let mut contexts = [[0; LIT_CONTEXT_VALUES]; SETS.len()];
    let mut set = 0;
    while set < SETS.len() {
        contexts[set] = SETS[set].literal_context;
        set += 1;
    }
    contexts
};

struct Tables {
    set: usize,
    literal_context: &'static [u8; LIT_CONTEXT_VALUES],
    runs: Vec<Static>,
    sources: Vec<Static>,
    lengths: Vec<Static>,
    literals: Vec<Static>,
}

impl Tables {
    /// Context index within `group` of a symbol recorded with `ctx` (for literals, the byte
    /// before).
    fn context(&self, group: usize, ctx: usize) -> usize {
        if group == LITERALS_GROUP {
            usize::from(self.literal_context[ctx])
        } else {
            ctx
        }
    }
}

/// The coding tables of table set `set` (below `SETS.len()`), built on first use: a delta
/// needs only one set.
fn set_tables(set: usize) -> &'static Tables {
    static TABLES: [OnceLock<Tables>; SETS.len()] = [const { OnceLock::new() }; SETS.len()];
    TABLES[set].get_or_init(|| {
        let mut first = set * SET_CONTEXTS;
        let mut group = |g: usize| -> Vec<Static> {
            let tables: Vec<Static> = (first..first + CONTEXTS[g]).map(|t| Static::new(packed(t), ALPHABETS[g])).collect();
            first += CONTEXTS[g];
            tables
        };
        Tables {
            set,
            literal_context: &LITERAL_CONTEXT[set],
            runs: group(RUNS_GROUP),
            sources: group(SOURCES_GROUP),
            lengths: group(LENGTHS_GROUP),
            literals: group(LITERALS_GROUP),
        }
    })
}

/// Symbol groups; each may replace its static tables with one table fitted to the delta.
const GROUPS: usize = 4;
const RUNS_GROUP: usize = 0;
const SOURCES_GROUP: usize = 1;
const LENGTHS_GROUP: usize = 2;
const LITERALS_GROUP: usize = 3;
pub(crate) const ALPHABETS: [usize; GROUPS] = [LEN_CODES, SRC_SYMBOLS, COPY_LEN_CODES, 256];
pub(crate) const ESCAPE_BITS: [u32; GROUPS] = [LEN_ESC_BITS, SRC_ESC_BITS, LEN_ESC_BITS, LIT_ESC_BITS];

/// A symbol or raw bits, before tables are chosen, in 8 bytes ([`Kind`] unpacked): a coding's
/// items were most of its memory (several per operation, one per literal outside the
/// approximate layout; 1.8 bytes per byte of heavily changed executables at level 1). Each
/// field in whole bytes, which read as loads: a symbol's group in the low byte, its context in
/// bytes 2-3 and the symbol in bytes 4-5; raw bits marked by `BITS` in the low byte, their count
/// in byte 1 and their value above.
#[derive(Clone, Copy)]
pub(crate) struct Item(u64);

/// An [`Item`] unpacked.
pub(crate) enum Kind {
    Symbol { group: u8, ctx: u16, symbol: u16 },
    Bits(u64, u32),
}

impl Item {
    /// Raw bits' values in one item have at most this many bits.
    const MAX_BITS: u32 = 48;
    /// The low byte of raw bits (no group).
    const BITS: u8 = u8::MAX;

    pub(crate) const fn symbol(group: u8, ctx: u16, symbol: u16) -> Self {
        Self(((symbol as u64) << 32) | ((ctx as u64) << 16) | group as u64)
    }

    /// `count` raw bits of `value`, a value of at most [`Item::MAX_BITS`] bits: longer ones go
    /// through [`push_bits`].
    pub(crate) const fn bits(value: u64, count: u32) -> Self {
        debug_assert!(count < 256 && value >> Self::MAX_BITS == 0);
        Self((value << 16) | ((count as u64) << 8) | Self::BITS as u64)
    }

    #[inline(always)]
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) const fn get(self) -> Kind {
        if self.0 as u8 == Self::BITS {
            Kind::Bits(self.0 >> 16, (self.0 >> 8) as u8 as u32)
        } else {
            Kind::Symbol { group: self.0 as u8, ctx: (self.0 >> 16) as u16, symbol: (self.0 >> 32) as u16 }
        }
    }
}

/// Appends `count` raw bits of `value` (as many as it has) to `items`: more than an item holds
/// as two, high half first, which the coder writes as it writes one (see
/// [`crate::fse::Encoder::bits`]).
#[inline]
pub(crate) fn push_bits(items: &mut Vec<Item>, value: u64, count: u32) {
    if count > Item::MAX_BITS {
        push_long(items, value, count);
    } else {
        #[allow(clippy::disallowed_methods)] // encoder: items of one stream (`crate::stream_held`)
        items.push(Item::bits(value, count));
    }
}

#[cold]
#[inline(never)]
fn push_long(items: &mut Vec<Item>, value: u64, count: u32) {
    #[allow(clippy::disallowed_methods)] // encoder: items of one stream (`crate::stream_held`)
    items.push(Item::bits(value >> 32, count - 32));
    #[allow(clippy::disallowed_methods)] // encoder: items of one stream (`crate::stream_held`)
    items.push(Item::bits(value & 0xffff_ffff, 32));
}

fn static_table(t: &Tables, group: usize, ctx: usize) -> &Static {
    match group {
        RUNS_GROUP => &t.runs[ctx],
        SOURCES_GROUP => &t.sources[ctx],
        LENGTHS_GROUP => &t.lengths[ctx],
        _ => &t.literals[ctx],
    }
}

/// The static table of `ctx` in `group` for coding, in a delta with dictionary words if
/// `words`.
fn static_full(t: &Tables, words: bool, group: usize, ctx: usize) -> &Table {
    match group {
        RANKS_GROUP => rank_table().full(),
        LITERALS_GROUP if words => word_literals(t.set, ctx).full(),
        _ => static_table(t, group, ctx).full(),
    }
}

/// Literal symbols of a delta with dictionary words: the bytes, then a word in each form
/// (its rank follows in the ranks group).
const WORD_LITERALS: usize = 256 + crate::dict::FORMS;
/// The ranks of dictionary words, as length codes ([`len_code`]) and raw bits.
const RANKS_GROUP: usize = FIELD_GROUP + FIELD_GROUPS;
const RANK_CODES: usize = crate::fast_words::RANK_CODES;

/// A group's alphabet in a delta with dictionary words or without.
const fn alphabet(group: usize, words: bool) -> usize {
    if words && group == LITERALS_GROUP { WORD_LITERALS } else { ALPHABETS[group] }
}

/// A trained byte frequency in a literal table with dictionary words: `f * factor / 2^16`
/// ([`word_factor`]), at least 1.
#[inline]
const fn scaled(f: u16, factor: u32) -> u16 {
    let f = (f as u32 * factor) >> 16;
    #[allow(clippy::cast_possible_truncation)]
    if f == 0 { 1 } else { f as u16 }
}

/// The share of a literal table the bytes keep beside the words' trained frequencies `words`,
/// in units of `2^-16`.
const fn word_factor(words: &[u8; crate::dict::FORMS]) -> u32 {
    let mut taken = 0;
    let mut k = 0;
    while k < words.len() {
        taken += words[k] as u32;
        k += 1;
    }
    // The trained frequencies sum to the scale less the escape's.
    ((SCALE - ESC_FREQ as u32 - taken) << 16) / (SCALE - ESC_FREQ as u32)
}

/// Per table set and literal context: which byte's frequency is the largest when scaled (the
/// first of them), and what it is instead: what the others leave of the bytes' share.
#[allow(clippy::cast_possible_truncation)]
static WORD_TOPS: [[(u16, u16); LITERAL_CONTEXTS]; SETS.len()] = {
    let mut tops = [[(0, 0); LITERAL_CONTEXTS]; SETS.len()];
    let mut set = 0;
    while set < SETS.len() {
        let mut c = 0;
        while c < LITERAL_CONTEXTS {
            let (trained, words) = (SETS[set].literals[c], &crate::fast_words::WORDS[set][c]);
            let mut left = SCALE - ESC_FREQ as u32;
            let mut k = 0;
            while k < words.len() {
                left -= words[k] as u32;
                k += 1;
            }
            let factor = word_factor(words);
            let (mut sum, mut big, mut most) = (0u32, 0, 0u32);
            k = 0;
            while k < trained.len() {
                let f = scaled(trained[k].1, factor) as u32;
                if k == 0 || f > most {
                    (big, most) = (k, f);
                }
                sum += f;
                k += 1;
            }
            tops[set][c] = (big as u16, (most + left - sum) as u16);
            // The table's frequencies fit its bytes and [`Packed::wide`].
            let mut wides = 0;
            k = 0;
            while k < trained.len() + words.len() {
                let f = if k == big {
                    tops[set][c].1
                } else if k < trained.len() {
                    scaled(trained[k].1, factor)
                } else {
                    words[k - trained.len()] as u16
                };
                wides += (f >= WIDE as u16) as usize;
                k += 1;
            }
            assert!(wides <= 2);
            c += 1;
        }
        set += 1;
    }
    tops
};

/// Table set `set`'s literal table of context `ctx` in a delta with dictionary words: the
/// bytes keep their shares of what the words leave ([`scaled`], [`WORD_TOPS`]), the words'
/// trained frequencies follow (`fast_words.rs`). Made at compile time but for the scaling of
/// each byte: whole tables would be 33-67 KB of the decoder, and finding the sum and the
/// largest at run time cost more than a small delta decodes with the table.
#[allow(clippy::cast_possible_truncation)]
#[allow(clippy::disallowed_methods)] // a trained table's symbols and words: at most 256 and a set's words
fn word_table(set: usize, ctx: usize) -> Packed<'static> {
    let (trained, words) = (set_tables(set).literals[ctx].trained, &crate::fast_words::WORDS[set][ctx]);
    let (big, top) = WORD_TOPS[set][ctx];
    let factor = word_factor(words);
    let n = trained.freqs.len();
    let (mut wide, mut wides) = ([0; 2], 0);
    let mut freqs = Vec::with_capacity(n + words.len());
    freqs.extend(
        trained
            .iter()
            .enumerate()
            .map(|(k, (_, f))| if k == usize::from(big) { top } else { scaled(f, factor) })
            .chain(words.iter().map(|&w| u16::from(w)))
            .map(|f| narrowed(f, &mut wide, &mut wides)),
    );
    // The bytes' symbols, then the words' from 256.
    let mut symbols = Vec::with_capacity(n + words.len());
    symbols.extend_from_slice(trained.symbols);
    symbols.extend((0..words.len()).map(|form| form as u8));
    Packed {
        freqs: Box::leak(freqs.into_boxed_slice()),
        symbols: Box::leak(symbols.into_boxed_slice()),
        high: n as u16,
        wide,
    }
}

/// The static literal table of context `ctx` of table set `set` in a delta with dictionary
/// words (made on first use, as a small delta uses a few).
fn word_literals(set: usize, ctx: usize) -> &'static Static {
    // Each set's row of cells is allocated when first used (static, its cells were 29 KB of
    // the decoder), and each table's frequencies live as long as the process, as the static
    // tables' do.
    static TABLES: [OnceLock<Box<[OnceLock<Static>]>>; SETS.len()] = [const { OnceLock::new() }; SETS.len()];
    TABLES[set].get_or_init(|| (0..LITERAL_CONTEXTS).map(|_| OnceLock::new()).collect())[ctx]
        .get_or_init(|| Static::new(word_table(set, ctx), WORD_LITERALS))
}

/// The static table of the words' rank codes.
fn rank_table() -> &'static Static {
    const RANKS: &[(u16, u16)] = &crate::fast_words::RANKS;
    static FREQS: [u8; RANKS.len()] = {
        let mut freqs = [0; RANKS.len()];
        pack_table(RANKS, &mut freqs, &mut [], 0);
        freqs
    };
    static SYMBOLS: [u8; RANKS.len()] = {
        let mut symbols = [0; RANKS.len()];
        pack_table(RANKS, &mut [], &mut symbols, 0);
        symbols
    };
    const HIGH: (u16, [u16; 2]) = pack_table(RANKS, &mut [], &mut [], 0);
    static TABLE: Static =
        Static::new(Packed { freqs: &FREQS, symbols: &SYMBOLS, high: HIGH.0, wide: HIGH.1 }, RANK_CODES);
    &TABLE
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fitted table's numbers do not wrap on 32-bit targets (review 2, finding 8): a frequency
    /// of 2^32 (one more than the number read) and a symbol gap of 2^32 - 1 are refused, as on
    /// 64-bit targets, not read as a frequency of 0 or a symbol listed twice.
    #[test]
    fn table_numbers_do_not_wrap() {
        let number = |mut v: u64| {
            let mut groups = Vec::new();
            while v >= 0x80 {
                groups.push(v & 0x7f | 0x80);
                v >>= 7;
            }
            groups.push(v);
            groups
        };
        let max = u64::from(u32::MAX);
        for entries in [[(0, max), (0, 1023)], [(0, 511), (max, 511)]] {
            // Read in this order: the entry count, then per entry the symbol gap and frequency - 1.
            let mut groups = number(2);
            for (gap, f) in entries {
                groups.extend(number(gap));
                groups.extend(number(f));
            }
            let mut e = crate::fse::Encoder::new();
            for &g in groups.iter().rev() {
                e.bits(g, 8);
            }
            let mut data = Vec::new();
            e.finish(&mut data);
            let Ok(mut r) = crate::fse::Reader::new(&data) else { panic!("no stream") };
            assert!(matches!(read_table(&mut r, 256), Err(Error::Corrupt)), "{entries:?}");
        }
    }

    /// An escape standing for a symbol its static table codes: the first literal (or the run
    /// code) of a run of literals coded as the escape and its raw bits. Never written by the
    /// encoder: it escapes only a symbol of frequency 0 (`write`). Clean-room/REVIEW5 row 15.
    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn escapes_stand_for_uncoded_symbols() {
        let t = set_tables(0);
        let runs = static_table(t, RUNS_GROUP, FastState::at(0).kind()).full();
        let run = (1..16).find(|&r| runs.freq(r) > 0).unwrap_or_else(|| panic!("a coded run"));
        let table_at = |out: &[u8]| {
            let k = out.len();
            let (before, earlier) = (if k > 0 { out[k - 1] } else { 0 }, if k > 1 { out[k - 2] } else { 0 });
            let ctx = usize::from(t.literal_context[usize::from(earlier_class(earlier) << 8 | u16::from(before))]);
            static_table(t, LITERALS_GROUP, ctx).full()
        };
        // `first`, then each literal the first byte its context's table codes.
        let literals = |first: u8| {
            let mut out = vec![first];
            while out.len() < run {
                let table = table_at(&out);
                out.push((0..=255u8).find(|&s| table.freq(usize::from(s)) > 0).unwrap_or_else(|| panic!("a coded byte")));
            }
            out
        };
        // Items in reverse decoding order: the literals (the first escaped if `escape_first`),
        // the run, no fitted tables, set 0.
        let delta = |out: &[u8], escape_run: bool, escape_first: bool| {
            let mut e = crate::fse::Encoder::new();
            for k in (0..run).rev() {
                let table = table_at(&out[..k]);
                if k == 0 && escape_first {
                    e.bits(u64::from(out[0]), LIT_ESC_BITS);
                    e.symbol(&table.fse, 256);
                } else {
                    e.symbol(&table.fse, u16::from(out[k]));
                }
            }
            if escape_run {
                e.bits(run as u64, LEN_ESC_BITS);
                e.symbol(&runs.fse, LEN_CODES as u16);
            } else {
                e.symbol(&runs.fse, run as u16);
            }
            e.bits(0, 1);
            e.bits(0, SET_BITS);
            let mut data = Vec::new();
            e.finish(&mut data);
            data
        };
        let first = table_at(&[]);
        let coded = (0..=255u8).find(|&s| first.freq(usize::from(s)) > 0).unwrap_or_else(|| panic!("a coded byte"));
        let out = literals(coded);
        assert_eq!(decode(b"", &delta(&out, false, false), run, 0).ok(), Some(out.clone()));
        assert!(matches!(decode(b"", &delta(&out, false, true), run, 0), Err(Error::Corrupt)));
        assert!(matches!(decode(b"", &delta(&out, true, false), run, 0), Err(Error::Corrupt)));
        // A byte the table does not code is escaped.
        let uncoded = (0..=255u8).find(|&u| first.freq(usize::from(u)) == 0);
        if let Some(u) = uncoded {
            let out = literals(u);
            assert_eq!(decode(b"", &delta(&out, false, true), run, 0).ok(), Some(out));
        }
    }

    /// The items `write_ops` writes for `ops` from `base`, after `edit`, coded as `encode_with`
    /// codes them.
    fn coded_with(base: &[u8], new: &[u8], ops: &[(Option<Src>, usize)], edit: impl FnOnce(&mut Vec<Item>)) -> Vec<u8> {
        let w = write_ops((base.len(), new), ops, &Start::at(0), ops.len(), None, Vec::new());
        let mut items = w.items;
        edit(&mut items);
        let mut out = Vec::new();
        finish(&[items], &mut out, w.words, 1);
        out
    }

    /// Where the `n`th symbol of `group` is in `items`, its context and the symbol.
    fn nth_symbol(items: &[Item], group: usize, n: usize) -> (usize, u16, usize) {
        items
            .iter()
            .enumerate()
            .filter_map(|(k, i)| match i.get() {
                Kind::Symbol { group: g, ctx, symbol } if usize::from(g) == group => Some((k, ctx, usize::from(symbol))),
                _ => None,
            })
            .nth(n)
            .unwrap_or_else(|| panic!("no such symbol"))
    }

    /// A length-like value's items in `group`: its code `base + code`, then its raw bits.
    #[allow(clippy::cast_possible_truncation)]
    fn coded_value(group: usize, ctx: u16, base: usize, v: u64) -> Vec<Item> {
        let (code, extra) = len_code(v);
        let mut items = vec![Item::symbol(group as u8, ctx, (base + code) as u16)];
        if extra > 0 {
            push_bits(&mut items, v & mask(extra), extra);
        }
        items
    }

    /// Asserts that `ops` from `base` decode as written, and as `edit` leaves their items do not.
    fn refuses(base: &[u8], ops: &[(Option<Src>, usize)], new: &[u8], edit: impl FnOnce(&mut Vec<Item>)) {
        let canonical = coded_with(base, new, ops, |_| {});
        assert_eq!(canonical, encode_with((base.len(), new), ops, 0, Vec::new(), 1).0.0);
        assert_eq!(decode(base, &canonical, new.len(), 0).ok().as_deref(), Some(new));
        let alias = coded_with(base, new, ops, edit);
        assert_ne!(alias, canonical);
        assert!(matches!(decode(base, &alias, new.len(), 0), Err(Error::Corrupt)));
    }

    /// A copy of the base's end to the end of the output by a distance code and 136. Never
    /// written by the encoder: outside the approximate layout `write_ops` codes it 415.
    /// Clean-room/REVIEW5 row 14 (the base's-end form).
    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn copies_of_the_base_end_take_code_415() {
        let base: Vec<u8> = (100..140).collect();
        let ops = [(None, 1), (Some(Src::Base(30)), 10)];
        let new = [b"X", &base[30..]].concat();
        refuses(&base, &ops, &new, |items| {
            let (k, ctx, code) = nth_symbol(items, SOURCES_GROUP, 0);
            assert_eq!(code, SRC_SUFFIX);
            let mut copy = coded_value(SOURCES_GROUP, ctx, SRC_DISTANCES, 29);
            copy.push(Item::symbol(LENGTHS_GROUP as u8, kind_of(Src::Base(30)) as u16, LEN_REST as u16));
            items.splice(k..=k, copy);
        });
    }

    /// A copy to the end of the output of more than 16 bytes by its length. Never written by
    /// the encoder: `write_ops` codes it 136. Clean-room/REVIEW5 row 14.
    #[test]
    fn copies_to_the_end_take_code_136() {
        let base: Vec<u8> = (100..164).collect();
        let ops = [(None, 1), (Some(Src::Rep(0)), 20)];
        let new = [b"X", &base[..20]].concat();
        refuses(&base, &ops, &new, |items| {
            let (k, ctx, code) = nth_symbol(items, LENGTHS_GROUP, 0);
            assert_eq!(code, LEN_REST);
            items.splice(k..=k, coded_value(LENGTHS_GROUP, ctx, 0, 19));
        });
        // The approximate layout codes a copy to the end of 16 bytes or fewer by its length.
        let ops = [(None, 1), (Some(Src::Rep(0)), 8)];
        let new = [b"X", &base[..8]].concat();
        let delta = encode_approx(&base, &new, &ops, 0, false);
        assert_eq!(decode(&base, &delta, new.len(), 0).ok(), Some(new));
    }

    /// A copy to the end of the output of 16 bytes or fewer by its length among the first 256
    /// copies, or by 136 after them (outside the approximate layout). Never written by the
    /// encoder: `write_ops` codes the first 136, the others by their length (`FIT_MIN_GROUP`).
    /// Clean-room/REVIEW5 row 14.
    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn short_copies_to_the_end_follow_the_copy_count() {
        let base: Vec<u8> = (0..4096u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
        let ops = [(None, 1), (Some(Src::Rep(0)), 8)];
        let new = [b"X", &base[..8]].concat();
        refuses(&base, &ops, &new, |items| {
            let (k, ctx, code) = nth_symbol(items, LENGTHS_GROUP, 0);
            assert_eq!(code, LEN_REST);
            items.splice(k..=k, coded_value(LENGTHS_GROUP, ctx, 0, 7));
        });
        // 301 copies, the last 8 bytes to the end.
        let (mut ops, mut new) = (Vec::new(), Vec::new());
        for i in 1..=300 {
            let o = i * 37 % 4000;
            ops.extend([(None, 1), (Some(Src::Base(o)), 4)]);
            new.push(b'X');
            new.extend_from_slice(&base[o..o + 4]);
        }
        ops.push((Some(Src::Base(100)), 8));
        new.extend_from_slice(&base[100..108]);
        refuses(&base, &ops, &new, |items| {
            let k = items
                .iter()
                .rposition(|i| matches!(i.get(), Kind::Symbol { group, .. } if usize::from(group) == LENGTHS_GROUP))
                .unwrap_or_else(|| panic!("a length"));
            let Kind::Symbol { ctx, symbol, .. } = items[k].get() else { unreachable!() };
            assert_eq!(usize::from(symbol), 7);
            items[k] = Item::symbol(LENGTHS_GROUP as u8, ctx, LEN_REST as u16);
        });
    }

    #[test]
    fn compact_bits_counts_the_description() {
        let rows: [&[u32]; 4] = [&[5], &[0, 3, 0, 0, 900, 1], &[1; 256], &[7, 0, 0, 0, 0, 0, 0, 0, 0, 2, 40_000]];
        for row in rows {
            let freq = normalize(row);
            let mut items = Vec::new();
            describe_compact(&freq, &mut items);
            let bits: u64 = items.iter().map(|i| if let Kind::Bits(_, n) = i.get() { u64::from(n) } else { 0 }).sum();
            assert_eq!(compact_bits(&freq), bits);
        }
    }

    /// Machine-code-like data: random bytes with relative calls (E8 + rel32) and a table of
    /// absolute pointers, then the same after 100 bytes were inserted in the middle, with
    /// every reference moved as a linker would.
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    fn recompiled() -> (Vec<u8>, Vec<u8>) {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let (len, cut, inserted) = (1usize << 16, 30_000usize, 100usize);
        let mut base: Vec<u8> = (0..len).map(|_| next() as u8).collect();
        let mut calls = Vec::new();
        let mut p = 16;
        while p + 5 < 50_000 {
            let target = (next() % (len as u64 - 16)) as usize;
            base[p] = 0xe8;
            let rel = target as i64 - (p + 5) as i64;
            base[p + 1..p + 5].copy_from_slice(&(rel as i32).to_le_bytes());
            calls.push((p, target));
            p += 8 + (next() % 40) as usize;
        }
        for k in 0..1000 {
            let target = 0x40_0000 + (next() % len as u64) as u32;
            base[52_000 + 8 * k..52_000 + 8 * k + 4].copy_from_slice(&target.to_le_bytes());
        }
        let moved = |x: usize| if x >= cut { x + inserted } else { x };
        let mut new = base[..cut].to_vec();
        new.extend((0..inserted).map(|_| next() as u8));
        new.extend_from_slice(&base[cut..]);
        for &(p, target) in &calls {
            let rel = moved(target) as i64 - (moved(p) + 5) as i64;
            new[moved(p) + 1..moved(p) + 5].copy_from_slice(&(rel as i32).to_le_bytes());
        }
        for k in 0..1000 {
            let at = moved(52_000 + 8 * k);
            let target = u32::from_le_bytes(new[at..at + 4].try_into().unwrap_or_default());
            let target = moved((target - 0x40_0000) as usize) as u32 + 0x40_0000;
            new[at..at + 4].copy_from_slice(&target.to_le_bytes());
        }
        (base, new)
    }

    /// Writes approximate-layout deltas against the decode fuzzer's base to the directory
    /// `NDT_FUZZ_SEEDS` names, as a seed corpus.
    #[test]
    #[ignore = "writes files; run by hand"]
    #[allow(clippy::cast_possible_truncation)]
    fn write_fuzz_seeds() {
        let Ok(dir) = std::env::var("NDT_FUZZ_SEEDS") else {
            return;
        };
        let pattern = b"fn main() { let x = 1; }\n";
        let base: Vec<u8> = pattern.iter().copied().cycle().take(4096).collect();
        for (k, step) in [5usize, 9, 25, 61].into_iter().enumerate() {
            let mut new = base.clone();
            for p in (step..4000).step_by(step * 3) {
                let word = u32::from_le_bytes(new[p..p + 4].try_into().unwrap_or_default());
                new[p..p + 4]
                    .copy_from_slice(&word.wrapping_add(0x10 * k as u32 + 1).to_le_bytes());
            }
            let ops = [
                (Some(Src::Rep(0)), 2000),
                (None, 7),
                (Some(Src::Rep(DIAGONAL)), 2089),
            ];
            for (gaps, name) in [(false, "approx"), (true, "gaps")] {
                let mut delta = Vec::new();
                crate::write_varint(&mut delta, 3 << 2 | 0b10);
                delta.extend(encode_approx_in(&base, &new, &ops, 0, gaps));
                assert_eq!(crate::decode(&base, &delta).ok(), Some(new.clone()));
                std::fs::write(format!("{dir}/seed-{name}-{k}"), &delta).unwrap_or_default();
            }
        }
    }

    /// Text of dictionary words in various forms with bytes between them, after a copy of
    /// `base`'s start: the new data and its operations.
    fn words_text(base: &[u8], words: usize) -> (Vec<u8>, Vec<(Option<Src>, usize)>) {
        let mut new = base[..600].to_vec();
        let mut ops = vec![(Some(Src::Rep(0)), 600)];
        let mut x = 0x9e37_79b9u32;
        for k in 0..words {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let rank = (x >> 16) as usize % if k % 3 == 0 { 40 } else { crate::dict::WORDS };
            let word = crate::dict::word(rank).unwrap_or_default();
            let form = [0, 1, 7, 2, 6, 5, 10, 0, 1][k % 9];
            let at = new.len();
            if crate::dict::put_form(&word, form, &mut new) {
                #[allow(clippy::cast_possible_truncation)]
                ops.push((Some(crate::codec::word_src(rank as u32, form as u8)), new.len() - at));
            }
            let gap: &[u8] = [b"".as_slice(), b", ", b".\n", b" (", b") ", b"_x"][k % 6];
            new.extend_from_slice(gap);
            if !gap.is_empty() {
                ops.push((None, gap.len()));
            }
        }
        (new, ops)
    }

    /// A word past the end of a segment (no room after it) is corrupt, never a panic or a loop
    /// (release review 1, RB-1): both fast forms' bodies in one-segment deltas of 1-8 bytes.
    #[test]
    fn words_past_a_segment_end_are_corrupt() {
        let pattern = b"fn main() { let x = 1; }\n";
        let base: Vec<u8> = pattern.iter().copied().cycle().take(4096).collect();
        let (new, ops) = words_text(&base, 1200);
        for body in [encode(&new, &ops, 0).0, crate::fast2::encode(&base, &new, &ops, 0, true).0] {
            for new_len in 1..=8i64 {
                let d = new_len - i64::try_from(base.len()).unwrap_or(0);
                let mut delta = Vec::new();
                #[allow(clippy::cast_sign_loss)]
                crate::write_varint(&mut delta, (((d << 1) ^ (d >> 63)) as u64) << 4 | 2 << 2 | 0b10);
                crate::write_varint(&mut delta, 16);
                crate::write_varint(&mut delta, 0);
                crate::write_varint(&mut delta, (body.len() as u64) << 2 | 3);
                delta.extend_from_slice(&body);
                assert_eq!(crate::decode(&base, &delta), Err(Error::Corrupt), "{new_len}");
            }
        }
    }

    #[test]
    fn dictionary_words_roundtrip_and_survive_corruption() {
        let pattern = b"fn main() { let x = 1; }\n";
        let base: Vec<u8> = pattern.iter().copied().cycle().take(4096).collect();
        let header = |new: &[u8]| {
            let d = i64::try_from(new.len()).unwrap_or(0) - i64::try_from(base.len()).unwrap_or(0);
            let mut delta = Vec::new();
            #[allow(clippy::cast_sign_loss)]
            crate::write_varint(&mut delta, (((d << 1) ^ (d >> 63)) as u64) << 4 | 3 << 2 | 0b10);
            delta
        };
        let mut seeds = Vec::new();
        for (name, words) in [("dict-words-fast-static", 6), ("dict-words-fast-fitted", 1200)] {
            let (new, ops) = words_text(&base, words);
            let body = encode(&new, &ops, 0).0;
            let mut delta = header(&new);
            delta.extend_from_slice(&body);
            assert_eq!(crate::decode(&base, &delta).ok(), Some(new.clone()), "{name}");
            corrupt(&base, &body, new.len());
            seeds.push((name, delta));
        }
        let (new, ops) = words_text(&base, 1200);
        let mut delta = header(&new);
        delta.extend(crate::fast2::encode(&base, &new, &ops, 0, true).0);
        assert_eq!(crate::decode(&base, &delta).ok(), Some(new.clone()), "second form");
        seeds.push(("dict-words-fast2", delta));
        let delta = crate::encode_with(&base[..], &new, crate::Options::level(5));
        assert_eq!(crate::decode(&base, &delta).ok(), Some(new.clone()), "level 5");
        // An inline coding with dictionary words: the separated layout's inline mode, model
        // flag bit 5.
        let (h, used) = crate::read_varint(&delta).unwrap_or_default();
        assert_eq!(h >> 2 & 3, 1);
        assert_eq!(crate::read_varint(&delta[used..]).map(|(m, _)| m & 7 | (m >> 3) & 32).ok(), Some(7 | 32));
        seeds.push(("dict-words-l5", delta));
        if let Ok(dir) = std::env::var("NDT_FUZZ_SEEDS") {
            for (name, delta) in seeds {
                std::fs::write(format!("{dir}/{name}"), &delta).unwrap_or_default();
            }
        }
    }

    #[test]
    fn approximate_copies_roundtrip_and_survive_corruption() {
        let (base, new) = recompiled();
        let ops = [
            (Some(Src::Rep(0)), 30_000),
            (None, 100),
            (Some(Src::Rep(0)), base.len() - 30_000),
        ];
        for gaps in [false, true] {
            let delta = encode_approx_in(&base, &new, &ops, 0, gaps);
            assert!(delta.len() < 4000, "{gaps} {}", delta.len());
            let got = decode(&base, &delta, new.len(), 0);
            assert!(got.as_ref().is_ok_and(|g| *g == new), "{gaps} {:?}", got.err());
            assert_eq!(approx_literals(&delta).map(|l| l.0), Some(100), "{gaps}");
            corrupt(&base, &delta, new.len());
        }
        let both = encode_approx(&base, &new, &ops, 0, true);
        assert_eq!(decode(&base, &both, new.len(), 0).ok(), Some(new));
    }

    /// Decoded with holes (for a writer), approximate copies give what decoding in memory gives:
    /// a copy with differences is placed whole, exact ones are left out as holes, and a copy from
    /// the new data reads back over them.
    #[cfg(feature = "std")]
    #[test]
    #[allow(clippy::manual_assert_eq)] // hundreds of KB
    fn approximate_layout_leaves_exact_copies_out() {
        let (base, recompiled) = recompiled();
        let rest = base.len() - 30_000;
        let mut new = recompiled[..30_100].to_vec();
        let mut ops = vec![(Some(Src::Rep(0)), 30_000), (None, 100)];
        for k in 0..8 {
            new.extend_from_slice(&base[30_000..]);
            ops.push((Some(if k == 0 { Src::Rep(0) } else { Src::Base(30_000) }), rest));
        }
        // From inside the first exact copy, which is a hole.
        let from = 40_100;
        ops.push((Some(Src::Target(new.len() - from)), 5000));
        new.extend_from_within(from..from + 5000);
        new.extend_from_slice(&recompiled[..60]);
        ops.push((None, 60));
        for gaps in [false, true] {
            let delta = encode_approx_in(&base, &new, &ops, 0, gaps);
            assert_eq!(decode(&base, &delta, new.len(), 0).ok().as_ref(), Some(&new), "{gaps}");
            let mut output = crate::codec::Output::new(true);
            crate::codec::decode_in(&mut output, new.len(), |out| decode_output(&base, &delta, new.len(), 0, out))
                .unwrap_or_else(|e| panic!("{gaps}: {e:?}"));
            // The eight exact copies are holes but for their last 64 bytes; the first is not.
            assert!(output.buf.len() <= 30_100 + 8 * 64 + 5000 + 60, "{gaps}: {}", output.buf.len());
            assert!(output.pieces(&base).concat() == new, "{gaps}");
        }
    }

    /// Literals coded in less than a bit each (a run of one byte) decode.
    #[test]
    fn approximate_layout_takes_literals_below_a_bit() {
        let (base, _) = recompiled();
        let mut new = base[..30_000].to_vec();
        new.resize(34_000, 0);
        new.extend_from_slice(&base[30_000..]);
        let ops = [
            (Some(Src::Rep(0)), 30_000),
            (None, 4000),
            (Some(Src::Rep(0)), base.len() - 30_000),
        ];
        let delta = encode_approx_in(&base, &new, &ops, 0, false);
        assert!(approx_literals(&delta).is_some_and(|(n, coded)| n == 4000 && coded < 4000));
        assert_eq!(decode(&base, &delta, new.len(), 0).ok(), Some(new));
    }

    /// Literals over several blocks of their coding, stored (noise) and range coded (few byte
    /// values), in runs that cross the blocks' ends: placed block by block as decoded.
    #[test]
    fn approximate_literals_cross_their_blocks() {
        let (base, _) = recompiled();
        let block = crate::rans::BLOCK;
        let mut state = 3u64;
        let mut noise = |n: usize, values: u64| -> Vec<u8> {
            (0..n)
                .map(|_| {
                    state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    u8::try_from((state >> 33) % values).unwrap_or(0)
                })
                .collect()
        };
        for values in [256, 4] {
            // Runs of 1.5 blocks and of 7 bytes between short copies: some end past a block's end.
            let mut new = Vec::new();
            let mut ops = Vec::new();
            for (k, run) in [block + block / 2, 7, block, 7, 3 * block / 2 + 1].into_iter().enumerate() {
                new.extend_from_slice(&noise(run, values));
                ops.push((None, run));
                let at = 1000 * (k + 1);
                new.extend_from_slice(&base[at..at + 100]);
                ops.push((Some(Src::Base(at)), 100));
            }
            let delta = encode_approx_in(&base, &new, &ops, 0, false);
            assert!(approx_literals(&delta).is_some_and(|(n, _)| n > 3 * block), "{values}");
            assert_eq!(decode(&base, &delta, new.len(), 0).ok(), Some(new.clone()), "{values}");
            corrupt(&base, &delta, new.len());
        }
    }

    /// Decodes damaged and cut copies of `delta`, which must not panic.
    fn corrupt(base: &[u8], delta: &[u8], new_len: usize) {
        let mut state = 7u64;
        for _ in 0..2000 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let mut bad = delta.to_vec();
            let at = (state >> 33) as usize % bad.len();
            bad[at] ^= 1 << (state >> 61);
            let _ = decode(base, &bad, new_len, 0);
            assert!(decode(base, &bad[..at], new_len, 0).is_err(), "strict prefix {at} must fail");
        }
    }

    #[test]
    fn length_codes_roundtrip() {
        for v in (0..5000u64).chain([1 << 20, (1 << 33) + 12345, u64::MAX >> 1, u64::MAX]) {
            let (code, extra) = len_code(v);
            assert!(code < LEN_CODES);
            assert_eq!(extra, extra_bits(code));
            assert_eq!(len_value(code, v & ((1u64 << extra) - 1)), v, "value {v}");
        }
    }

    #[test]
    fn trained_tables_are_in_symbol_order() {
        for set in &SETS {
            for t in set.runs.iter().chain(set.sources).chain(set.lengths).chain(set.literals) {
                assert!(t.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 > 0));
            }
        }
    }

    #[test]
    fn packed_tables_hold_the_trained_ones() {
        let mut t = 0;
        for set in &SETS {
            for table in set.runs.iter().chain(set.sources).chain(set.lengths).chain(set.literals) {
                assert_eq!(packed(t).iter().collect::<Vec<_>>(), *table);
                t += 1;
            }
        }
        assert_eq!(t + 1, PACKED_STARTS.len());
        assert_eq!(usize::from(PACKED_STARTS[t]), PACKED_FREQS.len());
    }

    #[test]
    fn static_entries_without_tables() {
        for (k, set) in SETS.iter().enumerate() {
            assert_eq!(set.runs.len(), CONTEXTS[RUNS_GROUP]);
            assert_eq!(set.sources.len(), CONTEXTS[SOURCES_GROUP]);
            assert_eq!(set.lengths.len(), CONTEXTS[LENGTHS_GROUP]);
            assert_eq!(set.literals.len(), CONTEXTS[LITERALS_GROUP]);
            let t = set_tables(k);
            for s in t.runs.iter().chain(&t.sources).chain(&t.lengths).chain(&t.literals) {
                let states = s.decoding();
                for (u, &entry) in states.iter().enumerate() {
                    assert_eq!(s.entry(u), entry);
                }
            }
        }
    }

    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn word_tables_cover_the_scale() {
        for (set, tables) in SETS.iter().enumerate() {
            for ctx in 0..LITERAL_CONTEXTS {
                // The compile-time scales make what scaling the trained table at run time made.
                let (trained, words) = (tables.literals[ctx], &crate::fast_words::WORDS[set][ctx]);
                let left = SCALE - u32::from(ESC_FREQ) - words.iter().map(|&w| u32::from(w)).sum::<u32>();
                let factor = (left << 16) / (SCALE - u32::from(ESC_FREQ));
                let mut made: Vec<(u16, u16)> =
                    trained.iter().map(|&(b, f)| (b, ((u32::from(f) * factor) >> 16).max(1) as u16)).collect();
                let sum: u32 = made.iter().map(|&(_, f)| u32::from(f)).sum();
                let big = (0..made.len()).rev().max_by_key(|&k| made[k].1).unwrap_or(0);
                made[big].1 = (u32::from(made[big].1) + left - sum) as u16;
                made.extend(words.iter().enumerate().map(|(form, &w)| ((256 + form) as u16, u16::from(w))));
                assert_eq!(word_literals(set, ctx).trained.iter().collect::<Vec<_>>(), made);
                let table = word_literals(set, ctx).full();
                let total: u32 = (0..=table.escape).map(|s| u32::from(table.freq(s))).sum();
                assert_eq!(total, SCALE);
                assert!((256..WORD_LITERALS).all(|s| table.freq(s) > 0));
            }
        }
        let ranks = rank_table().full();
        assert_eq!((0..=ranks.escape).map(|s| u32::from(ranks.freq(s))).sum::<u32>(), SCALE);
        assert!((0..RANK_CODES).all(|s| ranks.freq(s) > 0));
        assert!(len_code(crate::dict::WORDS as u64 - 1).0 < RANK_CODES);
    }

    #[test]
    fn tables_cover_the_scale() {
        for t in (0..SETS.len()).map(set_tables) {
            for table in t
                .runs
                .iter()
                .chain(&t.sources)
                .chain(&t.lengths)
                .chain(&t.literals)
                .map(Static::full)
            {
                let total: u32 = (0..=table.escape).map(|s| u32::from(table.freq(s))).sum();
                assert_eq!(total, SCALE);
            }
        }
    }
}
