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
            #[cfg(feature = "knobs")]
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
        items.push(Item::bits(value, count));
    }
}

#[cold]
#[inline(never)]
fn push_long(items: &mut Vec<Item>, value: u64, count: u32) {
    items.push(Item::bits(value >> 32, count - 32));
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

/// Collects symbols and raw bits in decoding order.
struct Writer {
    items: Vec<Item>,
    /// Whether the items have dictionary words.
    words: bool,
}

impl Writer {
    fn put_bits(&mut self, value: u64, count: u32) {
        if count > 0 {
            push_bits(&mut self.items, value & mask(count), count);
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    fn symbol(&mut self, group: usize, ctx: usize, symbol: usize) {
        self.items.push(Item::symbol(group as u8, ctx as u16, symbol as u16));
    }

    fn length(&mut self, group: usize, ctx: usize, value: u64) {
        let (code, extra) = len_code(value);
        self.symbol(group, ctx, code);
        self.put_bits(value, extra);
    }
}

fn mask(count: u32) -> u64 {
    if count >= 64 {
        u64::MAX
    } else {
        (1u64 << count) - 1
    }
}

/// Frequencies summing to `SCALE` for the symbols counted in `counts`.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn normalize(counts: &[u32]) -> Vec<u16> {
    let total: u64 = counts.iter().map(|&c| u64::from(c)).sum();
    let scaled = |c: u32| u64::from(c) * u64::from(SCALE);
    let mut freq: Vec<u16> = counts
        .iter()
        .map(|&c| {
            if c == 0 {
                0
            } else {
                (scaled(c) / total).max(1) as u16
            }
        })
        .collect();
    let mut sum: i64 = freq.iter().map(|&f| i64::from(f)).sum();
    if let Ok(left) = usize::try_from(i64::from(SCALE) - sum) {
        // The units left go to the largest remainders.
        // Largest remainder first, ties by symbol (a stable sort's order), through the crate's
        // one `(u64, u32)` sort.
        let mut order: Vec<(u64, u32)> = (0..freq.len()).filter(|&i| counts[i] > 0).map(|i| (!(scaled(counts[i]) % total), i as u32)).collect();
        order.sort_unstable();
        for &(_, i) in order.iter().cycle().take(left) {
            freq[i as usize] += 1;
        }
        sum = i64::from(SCALE);
    }
    while sum != i64::from(SCALE) {
        let big = (0..freq.len()).max_by_key(|&i| freq[i]).unwrap_or(0);
        let fix = (i64::from(SCALE) - sum).max(1 - i64::from(freq[big]));
        freq[big] = u16::try_from(i64::from(freq[big]) + fix).unwrap_or(1);
        sum += fix;
    }
    freq
}

/// Variable-length number as raw bits: 7 bits per group, then a continuation bit.
pub(crate) fn put_number(items: &mut Vec<Item>, mut value: u64) {
    loop {
        let more = value >= 0x80;
        items.push(Item::bits((value & 0x7f) | (u64::from(more) << 7), 8));
        value >>= 7;
        if !more {
            break;
        }
    }
}

/// Description of a fitted table: entry count, then per present symbol the gap to the
/// previous one and its frequency minus one.
fn describe(freq: &[u16], items: &mut Vec<Item>) {
    let present: Vec<(usize, u16)> = freq
        .iter()
        .copied()
        .enumerate()
        .filter(|&(_, f)| f > 0)
        .collect();
    put_number(items, present.len() as u64);
    let mut next = 0;
    for (symbol, f) in present {
        put_number(items, (symbol - next) as u64);
        put_number(items, u64::from(f) - 1);
        next = symbol + 1;
    }
}

/// Bits [`describe`] writes for `freq`.
fn description_bits(freq: &[u16]) -> u64 {
    let groups = |value: u64| u64::from((64 - value.leading_zeros()).max(1).div_ceil(7));
    let mut count = 0u64;
    let mut items = 0;
    let mut next = 0;
    for (symbol, &f) in freq.iter().enumerate().filter(|&(_, &f)| f > 0) {
        items += groups((symbol - next) as u64) + groups(u64::from(f) - 1);
        count += 1;
        next = symbol + 1;
    }
    (items + groups(count)) * 8
}

/// `log2` of every frequency up to the scale (made at compile time: at run time it took 2%
/// of a small text encode, once per process).
pub(crate) fn log2_of() -> &'static [f64] {
    #[allow(clippy::cast_precision_loss)]
    static LOG2: [f64; SCALE as usize + 1] = {
        let mut table = [0.0; SCALE as usize + 1];
        let mut f = 0;
        while f <= SCALE as usize {
            table[f] = crate::math::log2(f as f64);
            f += 1;
        }
        table
    };
    &LOG2
}

/// Contexts per group.
pub(crate) const CONTEXTS: [usize; GROUPS] = [6, 7, 6, LITERAL_CONTEXTS];

/// Tables a delta brings for itself: one for a whole group, or some for single contexts.
#[derive(Default)]
struct Fitted {
    single: [Option<Table>; GROUPS],
    per_context: [Vec<Option<Table>>; GROUPS],
}

impl Fitted {
    /// How many tables it holds.
    fn count(&self) -> usize {
        self.single.iter().flatten().count() + self.per_context.iter().flatten().flatten().count()
    }

    /// The tables' decoding work of a coding of `len` bytes whose contexts decode `counts`
    /// symbols each.
    fn work(&self, counts: &[Vec<u64>; GROUPS], len: usize) -> TableWork {
        let mut work = TableWork::default();
        for (g, row) in counts.iter().enumerate() {
            // A group's single table is built once, when the first of its contexts needs it.
            let mut single = false;
            for (c, &n) in row.iter().enumerate() {
                if self.single[g].is_some() {
                    single |= work.add_shared(n, len);
                } else {
                    work.add(n, self.per_context[g].get(c).is_some_and(Option::is_some), len);
                }
            }
            work.fitted_built += u64::from(single);
            work.fitted += u64::from(self.single[g].is_some())
                + self.per_context[g].iter().filter(|t| t.is_some()).count() as u64;
        }
        work
    }

    fn table<'t>(&'t self, (t, words): (&'t Tables, bool), group: usize, ctx: usize) -> &'t Table {
        self.single[group]
            .as_ref()
            .or_else(|| self.per_context[group].get(ctx).and_then(Option::as_ref))
            .unwrap_or_else(|| static_full(t, words, group, ctx))
    }
}

/// A fitted table for `counts` and its cost in price units: symbols plus description.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn fit(counts: &[u32]) -> (Vec<u16>, u64) {
    let freq = normalize(counts);
    let log2 = log2_of();
    let bits: f64 = counts
        .iter()
        .zip(&freq)
        .filter(|&(&c, _)| c > 0)
        .map(|(&c, &f)| f64::from(c) * (f64::from(SCALE_BITS) - log2[usize::from(f)]))
        .sum::<f64>()
        + description_bits(&freq) as f64;
    let cost = (bits * f64::from(1u32 << crate::rc::PRICE_FRAC)) as u64;
    (freq, cost)
}

/// A cost no fitted table for `counts` can come below, in [`fit`]'s units, at least: the
/// counts' own entropy (no table codes them in fewer bits) plus a byte for the entry count
/// and two per present symbol in the description. Fitting costs time for every context of
/// every delta; where this bound already loses to the static tables, it is not tried.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss
)]
fn fit_lower_bound(counts: &[u32]) -> u64 {
    let (mut n, mut present, mut sum) = (0u64, 0u64, 0.0f64);
    for &c in counts.iter().filter(|&&c| c > 0) {
        n += u64::from(c);
        present += 1;
        sum += f64::from(c) * crate::math::log2(f64::from(c));
    }
    if n == 0 {
        return 0;
    }
    let entropy = n as f64 * crate::math::log2(n as f64) - sum;
    let bits = entropy.max(0.0) + ((1 + 2 * present) * 8) as f64;
    // Rounding in the bound's favour: it must never exceed the fitted cost.
    (bits * f64::from(1u32 << crate::rc::PRICE_FRAC) * (1.0 - 1e-9)) as u64
}

/// A fitted table, for coding with.
fn table_from(freq: &[u16], alphabet: usize) -> Table {
    let mut with_escape = freq.to_vec();
    with_escape.push(0);
    Table {
        fse: crate::fse::Table::for_encoding(&with_escape),
        escape: alphabet,
    }
}

/// Symbol counts per group, context and symbol, for the groups that `fits` (with dictionary
/// words if `words`), and their cost with the static tables per group and context.
type Counts = (Vec<Vec<Vec<u32>>>, Vec<Vec<u64>>);

fn empty_counts(fits: [bool; GROUPS], words: bool) -> Counts {
    let counts = (0..GROUPS)
        .map(|g| vec![vec![0; alphabet(g, words)]; if fits[g] { CONTEXTS[g] } else { 0 }])
        .collect();
    (counts, CONTEXTS.iter().map(|&n| vec![0; n]).collect())
}

/// Adds the symbols of `items` in the groups that `fits` to `counts`, by the contexts of
/// static table set `set`.
fn count_symbols(items: &[Item], set: usize, fits: [bool; GROUPS], words: bool, (counts, static_cost): &mut Counts) {
    let static_tables = set_tables(set);
    let static_prices = &all_prices()[set];
    let word_prices = (words && fits[LITERALS_GROUP]).then(|| word_prices_of(set));
    for item in items {
        if let Kind::Symbol { group, ctx, symbol } = item.get()
            && usize::from(group) < GROUPS
        {
            let (g, c, s) = (usize::from(group), usize::from(ctx), usize::from(symbol));
            if fits[g] {
                let cost = u64::from(match word_prices {
                    Some(p) if g == LITERALS_GROUP => p.symbol(c, s),
                    _ => static_prices.symbol(g, c, s),
                });
                let c = static_tables.context(g, c);
                counts[g][c][s] += 1;
                static_cost[g][c] += cost;
            }
        }
    }
}

const GROUP_STATIC: u64 = 0;
const GROUP_SINGLE: u64 = 1;
const GROUP_PER_CONTEXT: u64 = 2;
/// The mode value that says the delta has dictionary words: as the literal group's, the
/// group's own mode follows; as the runs' group's, every table is static and no other modes
/// follow.
const GROUP_WORDS: u64 = 3;

/// The static table set under which `items` (with dictionary words if `words`), in chunks
/// summed on up to `threads` threads, cost least, and the symbols per group.
fn choose_set(items: &[Vec<Item>], words: bool, threads: usize) -> (usize, [u64; GROUPS]) {
    let mut cost = [0u64; SETS.len()];
    let mut used = [0u64; GROUPS];
    for (c, u) in crate::parallel(items.len(), threads, |k| set_costs(&items[k], words)) {
        cost.iter_mut().zip(c).for_each(|(total, c)| *total += c);
        used.iter_mut().zip(u).for_each(|(total, u)| *total += u);
    }
    let set = (0..SETS.len()).min_by_key(|&k| (cost[k], k)).unwrap_or(0);
    (set, used)
}

/// What `items` cost under each static table set, and the symbols per group.
fn set_costs(items: &[Item], words: bool) -> ([u64; SETS.len()], [u64; GROUPS]) {
    let prices = all_prices();
    let mut cost = [0u64; SETS.len()];
    let mut used = [0u64; GROUPS];
    for item in items {
        if let Kind::Symbol { group, ctx, symbol } = item.get()
            && usize::from(group) < GROUPS
        {
            let (g, c, s) = (usize::from(group), usize::from(ctx), usize::from(symbol));
            used[g] += 1;
            for (k, (total, p)) in cost.iter_mut().zip(prices).enumerate() {
                *total += u64::from(if words && g == LITERALS_GROUP && s >= 256 {
                    word_price(k, usize::from(LITERAL_CONTEXT[k][c]), s - 256)
                } else {
                    p.symbol(g, c, s)
                });
            }
        }
    }
    (cost, used)
}

/// Codes the collected items, in chunks (with dictionary words if `words`), fitting tables to
/// the delta where that is smaller; the chunks are priced and counted on up to `threads`
/// threads.
fn finish(items: &[Vec<Item>], out: &mut Vec<u8>, words: bool, threads: usize) -> TableWork {
    finish_with(items, out, None, words, threads)
}

/// What a fast-layout coding's tables cost to decode: contexts that decode with a static
/// table and those tables built, fitted tables described and built, and symbols decoded
/// before their context's table is built; and whether it is the second form, whose decoder
/// costs differ.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TableWork {
    pub(crate) indexed: u64,
    pub(crate) built: u64,
    pub(crate) fitted: u64,
    pub(crate) fitted_built: u64,
    pub(crate) slow: u64,
    pub(crate) second: bool,
}

impl TableWork {
    /// Adds a context that decodes `n` symbols of a `len`-byte coding, from a fitted table
    /// or a static one.
    pub(crate) fn add(&mut self, n: u64, fitted: bool, len: usize) {
        if n == 0 {
            return;
        }
        let after = u64::from(after_at_most(len, MODELED_BUILD_AFTER));
        self.slow += n.min(after);
        let built = u64::from(n > after);
        if fitted {
            self.fitted_built += built;
        } else {
            self.indexed += 1;
            self.built += built;
        }
    }

    /// Adds a context that decodes `n` symbols of a `len`-byte coding from a fitted table it
    /// shares with other contexts (the decoder builds a table once): whether this one needs it
    /// built.
    pub(crate) fn add_shared(&mut self, n: u64, len: usize) -> bool {
        let after = u64::from(after_at_most(len, MODELED_BUILD_AFTER));
        self.slow += n.min(after);
        n > after
    }
}

/// [`finish`], for the approximate layout when `approx` is given: its header items (after
/// the groups' tables), its field tables, and the range-coded stream that goes in front.
fn finish_with(items: &[Vec<Item>], out: &mut Vec<u8>, approx: Option<ApproxParts>, words: bool, threads: usize) -> TableWork {
    let (set, used) = choose_set(items, words, threads);
    let static_tables = set_tables(set);
    // Only groups with enough symbols may get tables of their own.
    let fits = used.map(|n| n >= FIT_MIN_GROUP);
    let (mut counts, mut static_cost) = empty_counts(fits, words);
    if fits.contains(&true) {
        let chunks = crate::parallel(items.len(), threads, |k| {
            let mut sums = empty_counts(fits, words);
            count_symbols(&items[k], set, fits, words, &mut sums);
            sums
        });
        for (chunk, chunk_cost) in chunks {
            for (rows, chunk_rows) in counts.iter_mut().zip(chunk) {
                for (row, chunk_row) in rows.iter_mut().zip(chunk_rows) {
                    row.iter_mut().zip(chunk_row).for_each(|(n, k)| *n += k);
                }
            }
            for (row, chunk_row) in static_cost.iter_mut().zip(chunk_cost) {
                row.iter_mut().zip(chunk_row).for_each(|(n, k)| *n += k);
            }
        }
    }
    let flag = 1u64 << crate::rc::PRICE_FRAC;
    let mut modes = [GROUP_STATIC; GROUPS];
    let mut descriptions = Vec::new();
    let mut fitted = Fitted::default();
    for g in (0..GROUPS).filter(|&g| fits[g]) {
        let whole_static: u64 = static_cost[g].iter().sum();
        let mut merged = vec![0u32; alphabet(g, words)];
        for row in &counts[g] {
            for (m, &c) in merged.iter_mut().zip(row) {
                *m += c;
            }
        }
        // A single table that cannot beat the static ones is never chosen: its cost only
        // matters when it is below them.
        let (single_freq, single_cost) = if fit_lower_bound(&merged) >= whole_static {
            (Vec::new(), u64::MAX)
        } else {
            fit(&merged)
        };
        let per: Vec<Option<(Vec<u16>, u64)>> = counts[g]
            .iter()
            .zip(&static_cost[g])
            .map(|(row, &stat)| {
                let n: u64 = row.iter().map(|&c| u64::from(c)).sum();
                (n >= FIT_MIN_SYMBOLS && fit_lower_bound(row) < stat)
                    .then(|| fit(row))
                    .filter(|&(_, cost)| cost < stat)
            })
            .collect();
        let per_cost: u64 = per
            .iter()
            .zip(&static_cost[g])
            .map(|(f, &stat)| f.as_ref().map_or(stat, |(_, cost)| *cost) + flag)
            .sum();
        if single_cost <= per_cost && single_cost < whole_static {
            modes[g] = GROUP_SINGLE;
            describe(&single_freq, &mut descriptions);
            fitted.single[g] = Some(table_from(&single_freq, alphabet(g, words)));
        } else if per_cost < whole_static {
            modes[g] = GROUP_PER_CONTEXT;
            fitted.per_context[g] = per
                .iter()
                .map(|f| {
                    descriptions.push(Item::bits(u64::from(f.is_some()), 1));
                    f.as_ref().map(|(freq, _)| {
                        describe(freq, &mut descriptions);
                        table_from(freq, alphabet(g, words))
                    })
                })
                .collect();
        }
    }
    let mut header = Vec::with_capacity(2 + GROUPS);
    let approx_layout = approx.is_some();
    if approx_layout {
        header.push(Item::bits(APPROX_SET as u64, SET_BITS));
    }
    header.push(Item::bits(set as u64, SET_BITS));
    put_modes(&mut header, modes, descriptions, words);
    let mut field_tables = Vec::new();
    if let Some(parts) = approx {
        header.extend(parts.header);
        field_tables = parts.tables;
        out.extend_from_slice(&parts.front);
    }
    let start = out.len();
    let (counts, ranks) = write(&header, items, (static_tables, words), &fitted, &field_tables, approx_layout, out);
    let mut work = fitted.work(&counts, out.len() - start);
    work.add(ranks, false, out.len() - start);
    work
}

/// The groups' modes and fitted tables' descriptions after the table set, with dictionary words
/// if `words`.
fn put_modes(header: &mut Vec<Item>, modes: [u64; GROUPS], descriptions: Vec<Item>, words: bool) {
    let any = words || modes.iter().any(|&m| m != GROUP_STATIC);
    header.push(Item::bits(u64::from(any), 1));
    if words && modes.iter().all(|&m| m == GROUP_STATIC) {
        // Dictionary words with every table static: the runs' mode is `GROUP_WORDS`.
        header.push(Item::bits(GROUP_WORDS, 2));
    } else if any {
        // Dictionary words: the literal group's mode is `GROUP_WORDS`, and its own follows.
        header.extend(modes.iter().enumerate().map(|(g, &m)| {
            Item::bits(if words && g == LITERALS_GROUP { GROUP_WORDS } else { m }, 2)
        }));
        if words {
            header.push(Item::bits(modes[LITERALS_GROUP], 2));
        }
        header.extend(descriptions);
    }
}

/// Whether field context `ctx` of field group `g` is in use (has a table description) where
/// fields are placed by gaps or not: field kinds have contexts of their own for each.
fn field_context_in(g: usize, ctx: usize, gaps: bool) -> bool {
    g != 0 || (ctx >= crate::fast_approx::CANDIDATE_FIELD_CONTEXTS) == gaps
}

/// The repeats value of an approximate layout whose fields are placed by gaps.
const GAPS_MARK: usize = crate::fast_approx::REPEATS + 1;

/// The table set value that marks the approximate layout (then the real set follows).
pub(crate) const APPROX_SET: usize = 3;

/// Field groups of the approximate layout, after the four groups of operations; always
/// fitted per context.
const FIELD_GROUP: usize = GROUPS;
/// Field groups: field kinds, list indexes, byte differences, and (where fields are placed
/// by gaps) gaps.
const FIELD_GROUPS: usize = 4;
pub(crate) const FIELD_ALPHABETS: [usize; FIELD_GROUPS] =
    [crate::fast_approx::FIELD_SYMBOLS, 1 << 7, 256, crate::fast_approx::GAP_SYMBOLS];
pub(crate) const FIELD_CONTEXTS: [usize; FIELD_GROUPS] = [
    crate::fast_approx::FIELD_CONTEXTS,
    crate::fast_approx::INDEX_CONTEXTS,
    crate::fast_approx::DIFF_CONTEXTS,
    crate::fast_approx::GAP_CONTEXTS,
];

/// What the approximate layout adds to the fast layout's coding.
struct ApproxParts {
    header: Vec<Item>,
    /// Per field group and context, the fitted table.
    tables: Vec<Vec<Option<Table>>>,
    /// The range-coded decisions, in front of the tANS stream.
    front: Vec<u8>,
}

/// Codes `header` and `items` (in chunks) with the static tables `t` (with the word tables, if
/// the delta has dictionary words) where `fitted` brings none; `approx` for the approximate
/// layout. Returns the symbols per context, and the ranks.
#[allow(clippy::too_many_arguments)]
fn write(
    header: &[Item],
    items: &[Vec<Item>],
    (t, words): (&Tables, bool),
    fitted: &Fitted,
    field_tables: &[Vec<Option<Table>>],
    approx: bool,
    out: &mut Vec<u8>,
) -> ([Vec<u64>; GROUPS], u64) {
    let mut counts: [Vec<u64>; GROUPS] = core::array::from_fn(|g| vec![0; CONTEXTS[g]]);
    // Each context's table looked up when first used: a static table is built on its first
    // use in the process, and a small delta uses a few of the 67.
    let mut runs: [Option<&Table>; CONTEXTS[RUNS_GROUP]] = [None; CONTEXTS[RUNS_GROUP]];
    let mut sources: [Option<&Table>; CONTEXTS[SOURCES_GROUP]] = [None; CONTEXTS[SOURCES_GROUP]];
    let mut lengths: [Option<&Table>; CONTEXTS[LENGTHS_GROUP]] = [None; CONTEXTS[LENGTHS_GROUP]];
    let mut literals: [Option<&Table>; CONTEXTS[LITERALS_GROUP]] = [None; CONTEXTS[LITERALS_GROUP]];
    #[cfg(feature = "research")]
    if crate::tune::get("FASTSTATS", 0) == 1 {
        let mut bits = [0f64; 6];
        let mut n = [0u64; 6];
        for item in items.iter().flatten() {
            match item.get() {
                Kind::Bits(_, count) => {
                    bits[5] += f64::from(count);
                    n[5] += 1;
                }
                Kind::Symbol { group, ctx, symbol } => {
                    let g = usize::from(group);
                    if g >= FIELD_GROUP {
                        continue;
                    }
                    let table = fitted.table((t, words), g, t.context(g, usize::from(ctx)));
                    let f = table.freq(usize::from(symbol)).max(1);
                    bits[g] += f64::from(SCALE_BITS) - crate::math::log2(f64::from(f));
                    n[g] += 1;
                }
            }
        }
        let head: u32 = header.iter().map(|i| if let Kind::Bits(_, c) = i.get() { c } else { 0 }).sum();
        eprintln!(
            "fast: runs {:.1} B/{} sources {:.1}/{} lengths {:.1}/{} literals {:.1}/{} raw {:.1}/{} tables {:.1}",
            bits[0] / 8.0, n[0], bits[1] / 8.0, n[1], bits[2] / 8.0, n[2], bits[3] / 8.0, n[3], bits[5] / 8.0, n[5], f64::from(head) / 8.0
        );
    }
    let mut enc = crate::fse::Encoder::new();
    let mut ranks = 0;
    // In reverse decoding order: the last item decoded first.
    let parts: Vec<&[Item]> = items.iter().rev().map(Vec::as_slice).chain([header]).collect();
    let mut first = true;
    for part in &parts {
        for item in part.iter().rev() {
            let last = core::mem::replace(&mut first, false);
            match item.get() {
                Kind::Bits(value, count) => enc.bits(value, count),
                Kind::Symbol { group, ctx, symbol } => {
                    let g = usize::from(group);
                    if g == RANKS_GROUP {
                        let table = rank_table().full();
                        enc.symbol(&table.fse, symbol);
                        ranks += 1;
                        continue;
                    }
                    if g >= FIELD_GROUP {
                        let table = field_tables[g - FIELD_GROUP][usize::from(ctx)]
                            .as_ref()
                            .expect("every field context in use has a table");
                        enc.symbol(&table.fse, symbol);
                        continue;
                    }
                    let c = t.context(g, usize::from(ctx));
                    counts[g][c] += 1;
                    let slot = match g {
                        RUNS_GROUP => &mut runs[c],
                        SOURCES_GROUP => &mut sources[c],
                        LENGTHS_GROUP => &mut lengths[c],
                        _ => &mut literals[c],
                    };
                    let table = *slot.get_or_insert_with(|| fitted.table((t, words), g, c));
                    if table.freq(usize::from(symbol)) == 0 {
                        enc.bits(u64::from(symbol), ESCAPE_BITS[g]);
                        #[allow(clippy::cast_possible_truncation)]
                        enc.symbol(&table.fse, table.escape as u16);
                    } else if last
                        && !approx
                        && (g == LENGTHS_GROUP && usize::from(symbol) == LEN_REST
                            || g == SOURCES_GROUP && usize::from(symbol) == SRC_SUFFIX)
                    {
                        // A copy to the end, the last symbol decoded (see `LEN_REST`, `SRC_SUFFIX`).
                        enc.last_symbol(&table.fse, symbol);
                    } else {
                        enc.symbol(&table.fse, symbol);
                    }
                }
            }
        }
    }
    enc.finish(out);
    (counts, ranks)
}

/// Groups with fewer symbols always use the static tables.
const FIT_MIN_SYMBOLS: u64 = 32;
/// Groups with fewer symbols in all are not worth describing a table for.
const FIT_MIN_GROUP: u64 = 256;

/// Deltas with fewer operations keep the fast layout's first form: its static tables cost no
/// description.
const SECOND_FORM_MIN_OPS: usize = 2048;

/// Codes recorded operations (literal runs as `None`) in whichever form of the fast layout
/// is smaller (the second with its literal contexts clustered if `cluster`: slower to encode).
/// With fewer than [`crate::encode::FEW_WORDS`] dictionary words, the first form is also coded
/// without them.
pub(crate) fn encode_smaller(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    cluster: bool,
    threads: usize,
) -> (Vec<u8>, TableWork) {
    let plain = crate::encode::without_few_words(ops);
    let plain = plain.as_deref();
    let second = ops.len() >= SECOND_FORM_MIN_OPS;
    let literals: usize = ops.iter().filter(|op| op.0.is_none()).map(|op| op.1).sum();
    if threads > 1 && second && literals + 4 * ops.len() >= 2 * CHUNK_ITEMS {
        // On several threads the forms are coded at the same time, each in chunks on its
        // share of them: the second form whole, then dropped where its estimate shows the
        // first smaller, as one thread does without coding it.
        let jobs = 2 + usize::from(plain.is_some());
        let each = (threads / jobs).max(1);
        let codings = crate::parallel(jobs, threads, |j| match j {
            0 => (encode_with((base.len(), new), ops, cursor, Vec::new(), each).0, 0),
            1 => crate::fast2::encode_estimated(base, new, ops, (cursor, cluster), each),
            _ => (encode_with((base.len(), new), plain.unwrap_or_default(), cursor, Vec::new(), each).0, 0),
        });
        let mut codings = codings.into_iter();
        let (Some((mut first, _)), Some((second, estimate))) = (codings.next(), codings.next()) else {
            unreachable!("every job ran");
        };
        if let Some((without, _)) = codings.next()
            && without.0.len() <= first.0.len()
        {
            first = without;
        }
        return if estimate < first.0.len() && second.0.len() < first.0.len() { second } else { first };
    }
    // Each coding's items go into the memory of the one before (fresh memory is paged in).
    let (mut first, mut room) = encode_with((base.len(), new), ops, cursor, Vec::new(), 1);
    if let Some(plain) = plain {
        let without;
        (without, room) = encode_with((base.len(), new), plain, cursor, room, 1);
        if without.0.len() <= first.0.len() {
            first = without;
        }
    }
    if !second {
        return first;
    }
    // Only a smaller coding is wanted: not coded where its estimate shows it is not.
    match crate::fast2::encode_below(base, new, ops, (cursor, cluster), room, first.0.len()) {
        Some(second) if second.0.len() < first.0.len() => second,
        _ => first,
    }
}

/// [`encode_with`] in fresh memory.
#[cfg(test)]
pub(crate) fn encode(new: &[u8], ops: &[(Option<Src>, usize)], cursor: usize) -> (Vec<u8>, TableWork) {
    encode_with((0, new), ops, cursor, Vec::new(), 1).0
}

/// Codes recorded operations (literal runs as `None`, dictionary words among them) in the fast
/// layout, with their items in `room` (emptied first), which it gives back; their items written,
/// counted and priced in chunks on up to `threads` threads ([`chunk_starts`]).
fn encode_with(
    (base_len, new): (usize, &[u8]),
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    room: Vec<Item>,
    threads: usize,
) -> ((Vec<u8>, TableWork), Vec<Item>) {
    let starts = if threads > 1 { chunk_starts(new.len(), ops, cursor, threads) } else { vec![Start::at(cursor)] };
    let end = |c: usize| starts.get(c + 1).map_or(ops.len(), |s| s.k);
    let room = crate::sync::Lock::new(Some(room));
    let written = crate::parallel(starts.len(), threads, |c| {
        let room = if c == 0 { room.lock().take().unwrap_or_default() } else { Vec::new() };
        write_ops((base_len, new), ops, &starts[c], end(c), None, room)
    });
    let words = written.iter().any(|w| w.words);
    let mut items: Vec<Vec<Item>> = written.into_iter().map(|w| w.items).collect();
    #[cfg(feature = "research")]
    if words && crate::tune::get("WORDDUMP", 0) == 1 {
        dump_words(&items.concat());
    }
    let len: usize = items.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(16 + len);
    let work = finish(&items, &mut out, words, threads);
    ((out, work), items.swap_remove(0))
}

/// Research: the literals and words per literal-context value and the rank codes of `items`,
/// as a JSON line (`research/tools/dict/gen_word_tables.py` reads them).
#[cfg(feature = "research")]
fn dump_words(items: &[Item]) {
    let mut lits = std::collections::BTreeMap::<u16, u64>::new();
    let mut words = std::collections::BTreeMap::<u16, [u64; crate::dict::FORMS]>::new();
    let mut ranks = [0u64; RANK_CODES];
    for item in items {
        if let Kind::Symbol { group, ctx, symbol } = item.get() {
            match usize::from(group) {
                LITERALS_GROUP if symbol < 256 => *lits.entry(ctx).or_default() += 1,
                LITERALS_GROUP => words.entry(ctx).or_default()[usize::from(symbol) - 256] += 1,
                RANKS_GROUP => ranks[usize::from(symbol)] += 1,
                _ => {}
            }
        }
    }
    let lits: Vec<String> = lits.iter().map(|(c, n)| format!("\"{c}\": {n}")).collect();
    let words: Vec<String> = words.iter().map(|(c, n)| format!("\"{c}\": {n:?}")).collect();
    eprintln!("{{\"lits\": {{{}}}, \"words\": {{{}}}, \"ranks\": {ranks:?}}}", lits.join(", "), words.join(", "));
}

/// Codes `ops` (literal runs as `None`) in the fast layout with approximate base copies: the
/// copies may differ from `base`, and the differences are coded after each.
/// With `weigh`, fields are placed both ways and the cheaper kept (size and decoding time);
/// else by gaps (level 1: on x86-64 up to 1.6% larger than by candidates, but 7–29% fewer
/// decoding cycles and coded faster; on ARM64 as small).
pub(crate) fn encode_approx(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    weigh: bool,
) -> Vec<u8> {
    match crate::tune::get("GAPS", 2) {
        0 => return encode_approx_in(base, new, ops, cursor, false),
        1 => return encode_approx_in(base, new, ops, cursor, true),
        _ if !weigh => return encode_approx_in(base, new, ops, cursor, true),
        _ => {}
    }
    let gaps = encode_approx_in(base, new, ops, cursor, true);
    let candidates = encode_approx_in(base, new, ops, cursor, false);
    // Each candidate decision costs decoding time (about 12 ns), so candidates are kept only
    // where smaller by `1/JOIN_MARGIN`, the near-tie every coding that decodes more slowly must
    // beat.
    if gaps.len() <= candidates.len() + candidates.len().checked_div(crate::tune::get("GAPTIE", crate::JOIN_MARGIN)).unwrap_or(0) {
        gaps
    } else {
        candidates
    }
}

/// [`encode_approx`] with fields placed by gaps or by candidates.
fn encode_approx_in(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    gaps: bool,
) -> Vec<u8> {
    let (hot, repeats) = if gaps && crate::approx::is_arm64(base) {
        ([false; 256], crate::fast_approx::REPEATS)
    } else {
        let (hot, repeats) = crate::fast_approx::candidates(base, base_copies(new, ops, cursor));
        (hot, if gaps { crate::fast_approx::REPEATS } else { repeats })
    };
    let mut model = crate::fast_approx::Model::new(crate::filter::x86_target_end(base), hot, repeats)
        .arm64(crate::approx::is_arm64(base))
        .gaps(gaps)
        .with_filter();
    let mut decisions = Vec::new();
    let w = write_ops((base.len(), new), ops, &Start::at(cursor), ops.len(), Some((base, &mut model, &mut decisions)), Vec::new());
    let mut header = Vec::new();
    // The repeats, then the hot bytes: their count, then the gaps between them.
    // A value beyond the repeats marks fields placed by gaps.
    put_gamma(&mut header, if gaps { GAPS_MARK } else { repeats } as u64);
    let hot_bytes: Vec<usize> = (0..256).filter(|&b| hot[b]).collect();
    put_gamma(&mut header, hot_bytes.len() as u64 + 1);
    let mut next = 0;
    for &b in &hot_bytes {
        put_gamma(&mut header, (b - next) as u64 + 1);
        next = b + 1;
    }
    let front = code_decisions(&decisions, model.decisions(), &mut header);
    let tables = field_tables(&w.items, &mut header, gaps);
    // The literals, order-0 rANS coded (or stored) after the decisions.
    let mut literals = Vec::new();
    let mut i = 0;
    for &(src, len) in ops {
        if src.is_none() {
            literals.extend_from_slice(&new[i..i + len]);
        }
        i += len;
    }
    put_number(&mut header, front.len() as u64);
    put_number(&mut header, literals.len() as u64);
    let mut front = front;
    let decisions_len = front.len();
    crate::rans::encode_fast(&literals, &mut front);
    put_number(&mut header, (front.len() - decisions_len) as u64);
    let mut out = Vec::with_capacity(16 + front.len() + w.items.len());
    finish_with(
        &[w.items],
        &mut out,
        Some(ApproxParts {
            header,
            tables,
            front,
        }),
        false,
        1,
    );
    out
}

/// The range-coded stream of `decisions` with fixed probabilities fitted to them, which go
/// to `header` (per context whether used, then its 9-bit code).
fn code_decisions(
    decisions: &[crate::fast_approx::Decision],
    contexts: usize,
    header: &mut Vec<Item>,
) -> Vec<u8> {
    let mut counts = vec![[0u64; 2]; contexts];
    for d in decisions {
        if let crate::fast_approx::Decision::Bit(ctx, bit) = *d {
            counts[usize::from(ctx)][usize::from(bit)] += 1;
        }
    }
    let probs: Vec<u32> = counts
        .iter()
        .map(|&[zeros, ones]| {
            let used = zeros + ones > 0;
            header.push(Item::bits(u64::from(used), 1));
            if used {
                let code = crate::fast_approx::best_code(zeros, ones);
                header.push(Item::bits(u64::from(code), 9));
                crate::fast_approx::code_probability(code)
            } else {
                1 << 15
            }
        })
        .collect();
    let mut rc = crate::rc::Encoder::new(Vec::with_capacity(decisions.len() / 8));
    for d in decisions {
        match *d {
            crate::fast_approx::Decision::Bit(ctx, bit) => {
                rc.static_bit(probs[usize::from(ctx)], bit);
            }
            crate::fast_approx::Decision::Uniform(value, n) => {
                rc.uniform(u64::from(value), u64::from(n));
            }
        }
    }
    rc.finish(0)
}

/// Tables fitted to the field symbols of `items`, per group and context in use, described
/// in `header`.
fn field_tables(items: &[Item], header: &mut Vec<Item>, gaps: bool) -> Vec<Vec<Option<Table>>> {
    let groups = FIELD_GROUPS - 1 + usize::from(gaps);
    let mut counts: Vec<Vec<Vec<u32>>> = (0..groups)
        .map(|g| vec![vec![0; FIELD_ALPHABETS[g]]; FIELD_CONTEXTS[g]])
        .collect();
    for item in items {
        if let Kind::Symbol { group, ctx, symbol } = item.get()
            && usize::from(group) >= FIELD_GROUP
            && let Some(rows) = counts.get_mut(usize::from(group) - FIELD_GROUP)
        {
            rows[usize::from(ctx)][usize::from(symbol)] += 1;
        }
    }
    counts
        .iter()
        .enumerate()
        .map(|(g, rows)| {
            rows.iter()
                .enumerate()
                .map(|(ctx, row)| {
                    if !field_context_in(g, ctx, gaps) {
                        return None;
                    }
                    let used = row.iter().any(|&c| c > 0);
                    header.push(Item::bits(u64::from(used), 1));
                    used.then(|| {
                        let mut freq = normalize(row);
                        describe_compact(&freq, header);
                        freq.push(0);
                        Table {
                            fse: crate::fse::Table::for_encoding(&freq),
                            escape: usize::MAX,
                        }
                    })
                })
                .collect()
        })
        .collect()
}

/// The base copies of `ops` (base position, the new bytes they produce).
fn base_copies<'a>(
    new: &'a [u8],
    ops: &'a [(Option<Src>, usize)],
    cursor: usize,
) -> impl Iterator<Item = (usize, &'a [u8])> + 'a {
    let mut st = State::at(cursor);
    let mut i = 0;
    ops.iter().filter_map(move |&(src, len)| {
        let at = i;
        i += len;
        match src {
            None => {
                st.push_literals(len);
                None
            }
            Some(src) => {
                let offset = st.base_offset(src);
                st.apply(src, len);
                offset.map(|o| (o, &new[at..at + len]))
            }
        }
    })
}

type ApproxWriter<'w> = (
    &'w [u8],
    &'w mut crate::fast_approx::Model,
    &'w mut Vec<crate::fast_approx::Decision>,
);

/// Where a chunk of a coding's items starts (see [`chunk_starts`]): the operation, the position
/// in the new data, the state there and the copies before it, and the last copy before it with
/// its position and the state it was coded in.
#[derive(Clone, Copy)]
pub(crate) struct Start {
    pub(crate) k: usize,
    pub(crate) i: usize,
    pub(crate) st: State,
    copies: u64,
    pub(crate) last: Option<(State, Src, usize, usize)>,
}

impl Start {
    pub(crate) const fn at(cursor: usize) -> Self {
        Self { k: 0, i: 0, st: State::at(cursor), copies: 0, last: None }
    }
}

/// Items a chunk of a coding has at least ([`chunk_starts`]): the threads' start and the passes
/// over their results cost about as much as coding a few thousand.
pub(crate) const CHUNK_ITEMS: usize = 1 << 16;

/// Starts of up to `chunks` chunks of the items of `ops` (for `new` from `cursor`), of about
/// equal size and at least [`CHUNK_ITEMS`] each, each after a copy: the writers' loops start
/// an operation there with the state that the operations before left. Each chunk's items can
/// then be written, counted and priced on a thread of its own; all of it adds up to the same.
pub(crate) fn chunk_starts(new_len: usize, ops: &[(Option<Src>, usize)], cursor: usize, chunks: usize) -> Vec<Start> {
    let mut starts = vec![Start::at(cursor)];
    // A literal has an item, a copy about four.
    let weight = |&(src, len): &(Option<Src>, usize)| match src {
        Some(s) if crate::codec::word_ref(s).is_none() => 4,
        Some(_) => 3,
        None => len,
    };
    let total: usize = ops.iter().map(weight).sum();
    let size = (total / chunks.max(1)).max(CHUNK_ITEMS);
    if total < 2 * size {
        return starts;
    }
    let mut at = Start::at(cursor);
    let (mut run, mut done) = (0, 0);
    for (k, op) in ops.iter().enumerate() {
        done += weight(op);
        match *op {
            (Some(src), len) if crate::codec::word_ref(src).is_none() => {
                if run > 0 {
                    at.st.push_literals(run);
                    run = 0;
                }
                at.copies += 1;
                at.last = Some((at.st, src, at.i, len));
                at.st.apply(src, len);
                at.i += len;
                if done >= size * starts.len() && total - done >= size / 2 && at.i < new_len && k + 1 < ops.len() {
                    starts.push(Start { k: k + 1, ..at });
                }
            }
            (_, len) => {
                run += len;
                at.i += len;
            }
        }
    }
    starts
}

/// The items of `ops` from `start` up to operation `end` (`ops.len()`, or one after a copy) in
/// `room` (emptied first), with each base copy's differences if `approx` is given.
fn write_ops(
    (base_len, new): (usize, &[u8]),
    ops: &[(Option<Src>, usize)],
    start: &Start,
    end: usize,
    mut approx: Option<ApproxWriter<'_>>,
    room: Vec<Item>,
) -> Writer {
    let Start { mut k, mut i, mut st, mut copies, .. } = *start;
    // Literals have an item each: room for them at once rather than grown into.
    let literals: usize = if approx.is_none() { ops[k..end].iter().filter(|op| op.0.is_none()).map(|op| op.1).sum() } else { 0 };
    let mut items = room;
    items.clear();
    items.reserve((end - k) * 5 + literals);
    let mut w = Writer { items, words: false };
    let mut fields = Vec::new();
    while k < end || end == ops.len() && i < new.len() {
        // A literal run holds the dictionary words among its literals.
        let mut run = 0;
        let from = k;
        while let Some(&(src, len)) = ops.get(k)
            && src.is_none_or(|s| crate::codec::word_ref(s).is_some())
        {
            run += len;
            k += 1;
        }
        w.length(RUNS_GROUP, st.kind(), run as u64);
        // The approximate layout has its literals in a stream of their own.
        if approx.is_none() {
            let mut p = i;
            for &(src, len) in &ops[from..k] {
                if let Some((rank, form)) = src.and_then(crate::codec::word_ref) {
                    w.words = true;
                    w.symbol(LITERALS_GROUP, usize::from(lit_context(new, p)), 256 + usize::from(form));
                    let (code, extra) = len_code(u64::from(rank));
                    w.symbol(RANKS_GROUP, 0, code);
                    w.put_bits(u64::from(rank), extra);
                } else {
                    for q in p..p + len {
                        w.symbol(LITERALS_GROUP, usize::from(lit_context(new, q)), usize::from(new[q]));
                    }
                }
                p += len;
            }
        }
        i += run;
        if run > 0 {
            st.push_literals(run);
        }
        let Some(&(Some(src), len)) = ops.get(k) else {
            break;
        };
        k += 1;
        let ctx = if run > 0 { 0 } else { 1 + st.kind() };
        if approx.is_none()
            && i + len == new.len()
            && base_len.checked_sub(len).is_some_and(|end| st.base_offset(src) == Some(end))
        {
            w.symbol(SOURCES_GROUP, ctx, SRC_SUFFIX);
            break;
        }
        let (code, value) = source_code(&st, src);
        w.symbol(SOURCES_GROUP, ctx, code);
        if code >= SRC_DISTANCES {
            w.put_bits(value, len_code(value).1);
        }
        copies += 1;
        if i + len == new.len()
            && (len_code(len as u64 - 1).1 >= REST_FROM_BITS || (approx.is_none() && copies < FIT_MIN_GROUP))
        {
            w.symbol(LENGTHS_GROUP, kind_of(src), LEN_REST);
        } else {
            w.length(LENGTHS_GROUP, kind_of(src), len as u64 - 1);
        }
        if let Some((base, model, decisions)) = approx.as_mut()
            && let Some(offset) = st.base_offset(src)
        {
            model.encode(base, offset, &new[i..i + len], i, decisions, &mut fields);
            for (g, ctx, symbol) in fields.drain(..) {
                w.symbol(FIELD_GROUP + g, ctx, symbol);
            }
        }
        st.apply(src, len);
        i += len;
        if i == new.len() {
            break;
        }
    }
    w
}

/// Source code of a copy and the value its extra bits refine (0 for repeats).
fn source_code(st: &State, src: Src) -> (usize, u64) {
    match src {
        Src::Rep(DIAGONAL) => (4, 0),
        Src::Rep(k) => (k, 0),
        Src::Base(offset) if Some(offset) == st.repeat_delta() => (SRC_REPEAT_DELTA, 0),
        Src::Target(dist) if dist == st.target_dist() => (SRC_REPEAT_TARGET, 0),
        Src::Base(offset) => {
            let cursor = st.reps[0];
            let back = offset < cursor;
            let value = offset.abs_diff(cursor) as u64 - 1;
            let (code, _) = len_code(value);
            (SRC_DISTANCES + usize::from(back) * LEN_CODES + code, value)
        }
        Src::Target(dist) => {
            let value = dist as u64 - 1;
            let (code, _) = len_code(value);
            (SRC_DISTANCES + 2 * LEN_CODES + code, value)
        }
    }
}

/// Exact static prices, in `1 / 2^PRICE_FRAC` bits, for parsing towards the fast layout (made
/// at compile time: building all sets' rows was ~4% of a small light encode). Without pointers,
/// so that the tables stay out of the data the loader relocates at start-up.
pub(crate) struct Prices {
    literal_context: [u8; LIT_CONTEXT_VALUES],
    runs: [[u16; LEN_CODES]; CONTEXTS[RUNS_GROUP]],
    sources: [[u16; SRC_SYMBOLS]; CONTEXTS[SOURCES_GROUP]],
    lengths: [[u16; COPY_LEN_CODES]; CONTEXTS[LENGTHS_GROUP]],
    literals: [[u16; 256]; LITERAL_CONTEXTS],
}

/// Price of each symbol of a trained table, escaped ones including their raw bits.
#[allow(clippy::cast_possible_truncation)]
const fn symbol_prices<const N: usize>(cost: &[u32], trained: &[(u16, u16)], escape_bits: u32) -> [u16; N] {
    let (_, escape_freq) = escape_of(trained.is_empty(), N);
    let escape = cost[escape_freq as usize] + (escape_bits << crate::rc::PRICE_FRAC);
    assert!(escape <= u16::MAX as u32);
    let mut prices = [escape as u16; N];
    let mut k = 0;
    while k < trained.len() {
        let (symbol, f) = trained[k];
        if f > 0 {
            prices[symbol as usize] = cost[f as usize] as u16;
        }
        k += 1;
    }
    prices
}

const fn group_prices<const N: usize, const C: usize>(
    cost: &[u32],
    trained: Trained,
    escape_bits: u32,
) -> [[u16; N]; C] {
    assert!(trained.len() == C);
    let mut rows = [[0; N]; C];
    let mut c = 0;
    while c < C {
        rows[c] = symbol_prices(cost, trained[c], escape_bits);
        c += 1;
    }
    rows
}

/// The price of a symbol of each frequency up to the scale, in `1 / 2^PRICE_FRAC` bits.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
const fn price_of() -> [u32; SCALE as usize + 1] {
    let scale = (1u32 << crate::rc::PRICE_FRAC) as f64;
    // A zero frequency has no price (log2 of 0 is -inf); no symbol is priced with it.
    let mut table = [u32::MAX; SCALE as usize + 1];
    let mut f = 1;
    while f <= SCALE as usize {
        table[f] = crate::math::round_u64((SCALE_BITS as f64 - crate::math::log2(f as f64)) * scale) as u32;
        f += 1;
    }
    table
}

const fn set_prices(cost: &[u32], t: &TableSet) -> Prices {
    Prices {
        literal_context: t.literal_context,
        runs: group_prices(cost, t.runs, LEN_ESC_BITS),
        sources: group_prices(cost, t.sources, SRC_ESC_BITS),
        lengths: group_prices(cost, t.lengths, LEN_ESC_BITS),
        literals: group_prices(cost, t.literals, LIT_ESC_BITS),
    }
}

fn all_prices() -> &'static [Prices; SETS.len()] {
    static PRICES: [Prices; SETS.len()] = {
        let cost = price_of();
        let sets = [set_prices(&cost, &SETS[0]), set_prices(&cost, &SETS[1]), set_prices(&cost, &SETS[2])];
        assert!(
            continuations_dominated(&sets[0]),
            "the parse prices must make a copy's continuation dominated"
        );
        sets
    };
    &PRICES
}

/// Copy lengths up to which [`continuations_dominated`] holds for the parse's prices (the
/// parser offers each length up to 128 at the levels that price with them).
pub(crate) const CONTINUED_MAX: usize = 128;

/// Whether in `p` continuing a copy by the copy that goes on from its end (with no literal
/// between: the repeat its end became, or its target distance again) never pays: for lengths
/// `k` and `m` with `k + m <= CONTINUED_MAX`, a copy of `k + m` bytes costs less than one of
/// `k` and the continuation's head and length `m`. The parser then leaves out offering it
/// ([`State::continuation`]).
#[allow(clippy::cast_lossless)] // `u32::from` is not `const`
const fn continuations_dominated(p: &Prices) -> bool {
    let mut length = [[0u32; CONTINUED_MAX + 1]; 6];
    let mut kind = 1;
    while kind <= 5 {
        let mut l = 1;
        while l <= CONTINUED_MAX {
            let (code, extra) = len_code(l as u64 - 1);
            length[kind][l] = p.lengths[kind][code] as u32 + (extra << crate::rc::PRICE_FRAC);
            l += 1;
        }
        kind += 1;
    }
    let mut kind = 1;
    while kind <= 5 {
        let mut x = 0;
        while x < if kind == 5 { 1 } else { REPS } {
            let (code, next) = if kind == 5 {
                (SRC_REPEAT_TARGET, kind_of(Src::Target(1)))
            } else {
                (x, kind_of(Src::Rep(x)))
            };
            let head = p.runs[kind][0] as u32 + p.sources[1 + kind][code] as u32;
            let (this, next) = (&length[kind], &length[next]);
            let mut k = 1;
            while k < CONTINUED_MAX {
                let mut m = 1;
                while k + m <= CONTINUED_MAX {
                    if this[k + m] >= this[k] + head + next[m] {
                        return false;
                    }
                    m += 1;
                }
                k += 1;
            }
            x += 1;
        }
        kind += 1;
    }
    true
}

/// Prices the parser plans with: the first table set's.
pub(crate) fn prices() -> &'static Prices {
    &all_prices()[0]
}

/// Static prices of a delta with dictionary words: its literal tables' and its ranks'.
pub(crate) struct WordPrices {
    literal_context: &'static [u8; LIT_CONTEXT_VALUES],
    literals: Vec<[u16; WORD_LITERALS]>,
}

/// What each byte of a literal context of the first table set costs more in a delta with
/// dictionary words: the share of the context its words take.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
static WORD_SHARE_PRICE: [u16; LITERAL_CONTEXTS] = {
    let mut prices = [0; LITERAL_CONTEXTS];
    let bytes = (SCALE - ESC_FREQ as u32) as f64;
    let mut c = 0;
    while c < LITERAL_CONTEXTS {
        let mut words = 0;
        let mut t = 0;
        while t < crate::dict::FORMS {
            words += crate::fast_words::WORDS[0][c][t] as u32;
            t += 1;
        }
        let left = bytes - words as f64;
        prices[c] = crate::math::round_u64(
            (crate::math::log2(bytes) - crate::math::log2(left)) * (1u32 << crate::rc::PRICE_FRAC) as f64,
        ) as u16;
        c += 1;
    }
    prices
};

/// The price of a symbol of each frequency (see [`price_of`]).
static FREQ_PRICE: [u32; SCALE as usize + 1] = price_of();

/// The price of a word symbol of form `form` in context `ctx` of table set `set` (its
/// frequency is the trained one), and that of a rank.
fn word_price(set: usize, ctx: usize, form: usize) -> u32 {
    FREQ_PRICE[usize::from(crate::fast_words::WORDS[set][ctx][form])]
}

fn rank_price(rank: u32) -> u32 {
    let (code, extra) = len_code(u64::from(rank));
    FREQ_PRICE[usize::from(crate::fast_words::RANKS[code].1)] + (extra << crate::rc::PRICE_FRAC)
}

fn word_prices_of(set: usize) -> &'static WordPrices {
    static PRICES: [OnceLock<WordPrices>; SETS.len()] = [const { OnceLock::new() }; SETS.len()];
    PRICES[set].get_or_init(|| {
        WordPrices {
            literal_context: &LITERAL_CONTEXT[set],
            literals: (0..LITERAL_CONTEXTS)
                .map(|c| symbol_prices(&FREQ_PRICE, &word_literals(set, c).trained.iter().collect::<Vec<_>>(), LIT_ESC_BITS))
                .collect(),
        }
    })
}

/// The prices the parser plans dictionary words with, at a position whose literal context
/// is `ctx`: the first table set's.
pub(crate) fn word_prices(ctx: u16) -> WordPrice {
    WordPrice { ctx: usize::from(LITERAL_CONTEXT[0][usize::from(ctx)]) }
}

#[derive(Clone, Copy)]
pub(crate) struct WordPrice {
    ctx: usize,
}

impl WordPrice {
    /// A word of rank `rank` in form `form`.
    pub(crate) fn price(self, form: u8, rank: u32) -> u32 {
        word_price(0, self.ctx, usize::from(form)) + rank_price(rank)
    }
}

impl WordPrices {
    /// The static price of a literal-group symbol recorded with `ctx`.
    fn symbol(&self, ctx: usize, symbol: usize) -> u32 {
        u32::from(self.literals[usize::from(self.literal_context[ctx])][symbol])
    }
}

impl Prices {
    /// Static price of `symbol` in context `ctx` of `group` (for literals, the byte before),
    /// escape bits included.
    fn symbol(&self, group: usize, ctx: usize, symbol: usize) -> u32 {
        let table: &[u16] = match group {
            RUNS_GROUP => &self.runs[ctx],
            SOURCES_GROUP => &self.sources[ctx],
            LENGTHS_GROUP => &self.lengths[ctx],
            _ => &self.literals[usize::from(self.literal_context[ctx])],
        };
        u32::from(table[symbol])
    }

    fn value(table: &[u16], value: u64) -> u32 {
        let (code, extra) = len_code(value);
        u32::from(table[code]) + (extra << crate::rc::PRICE_FRAC)
    }

    /// A literal `byte` following `before`.
    #[inline]
    pub(crate) fn literal(&self, ctx: u16, byte: u8) -> u32 {
        u32::from(self.literals[usize::from(self.literal_context[usize::from(ctx)])][usize::from(byte)])
    }

    /// [`Prices::literal`] in a delta with dictionary words: more by the words' share of the
    /// context (the parser's prices are the first table set's).
    #[inline]
    pub(crate) fn word_literal(&self, ctx: u16, byte: u8) -> u32 {
        let c = usize::from(self.literal_context[usize::from(ctx)]);
        u32::from(self.literals[c][usize::from(byte)]) + u32::from(WORD_SHARE_PRICE[c])
    }

    /// Everything a copy from `src` costs except its length: the literal run before it and
    /// its source.
    pub(crate) fn head(&self, st: &State, src: Src) -> u32 {
        let run = Self::value(&self.runs[st.kind()], st.run() as u64);
        let ctx = if st.run() > 0 { 0 } else { 1 + st.kind() };
        let (code, value) = source_code(st, src);
        let extra = if code >= SRC_DISTANCES {
            len_code(value).1
        } else {
            0
        };
        run + u32::from(self.sources[ctx][code]) + (extra << crate::rc::PRICE_FRAC)
    }

    /// Length prices for copies from `src`, for [`Prices::length_in`].
    #[inline]
    pub(crate) fn lengths_for(&self, src: Src) -> &[u16] {
        &self.lengths[kind_of(src)]
    }

    /// The length of a copy whose length prices are `table`.
    #[inline]
    pub(crate) fn length_in(table: &[u16], len: usize) -> u32 {
        Self::value(table, len as u64 - 1)
    }
}

/// Reads which tables the delta brings for itself, and those tables; and whether it has
/// dictionary words.
fn read_tables(r: &mut crate::fse::Reader<'_>) -> Result<(Fitted, bool), Error> {
    let mut fitted = Fitted::default();
    if r.bits_cold(1) == 0 {
        return Ok((fitted, false));
    }
    let mut modes = [0u64; GROUPS];
    modes[RUNS_GROUP] = r.bits_cold(2);
    if modes[RUNS_GROUP] == GROUP_WORDS {
        trace!("fast words", 1);
        return Ok((fitted, true));
    }
    for mode in &mut modes[RUNS_GROUP + 1..] {
        *mode = r.bits_cold(2);
    }
    let words = modes[LITERALS_GROUP] == GROUP_WORDS;
    if words {
        trace!("fast words", 2);
        modes[LITERALS_GROUP] = r.bits_cold(2);
    }
    for (g, &mode) in modes.iter().enumerate() {
        trace!("fast group mode", mode);
        match mode {
            GROUP_STATIC => {}
            GROUP_SINGLE => fitted.single[g] = Some(read_table(r, alphabet(g, words))?),
            GROUP_PER_CONTEXT => {
                let mut tables = Vec::with_capacity(CONTEXTS[g]);
                for _ in 0..CONTEXTS[g] {
                    tables.push(if r.bits_cold(1) == 1 {
                        Some(read_table(r, alphabet(g, words))?)
                    } else {
                        None
                    });
                }
                fitted.per_context[g] = tables;
            }
            _ => return Err(Error::Corrupt),
        }
    }
    Ok((fitted, words))
}

pub(crate) fn read_number(r: &mut crate::fse::Reader<'_>) -> Result<usize, Error> {
    let mut value = 0u64;
    for shift in (0..63).step_by(7) {
        let byte = r.bits_cold(8);
        value |= (byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            // A last group of 0 after others is not the shortest form: corrupt, as varints.
            if shift > 0 && byte == 0 {
                return Err(Error::Corrupt);
            }
            return usize::try_from(value).map_err(|_| Error::Corrupt);
        }
    }
    Err(Error::Corrupt)
}

#[allow(clippy::cast_possible_truncation)]
fn read_table(r: &mut crate::fse::Reader<'_>, alphabet: usize) -> Result<Table, Error> {
    let entries = read_number(r)?;
    if entries == 0 || entries > alphabet {
        return Err(Error::Corrupt);
    }
    let mut pairs = Vec::with_capacity(entries);
    let mut next = 0usize;
    let mut sum = 0usize;
    for _ in 0..entries {
        // Checked: on 32-bit targets a number may be up to 2^32 - 1 (it wrapped: a frequency of 0).
        let symbol = next.checked_add(read_number(r)?).ok_or(Error::Corrupt)?;
        let f = read_number(r)?.checked_add(1).ok_or(Error::Corrupt)?;
        if symbol >= alphabet || f > SCALE as usize {
            return Err(Error::Corrupt);
        }
        pairs.push((symbol as u16, f as u16));
        sum += f;
        next = symbol + 1;
    }
    if sum != SCALE as usize || r.overrun() {
        return Err(Error::Corrupt);
    }
    Ok(Table {
        fse: crate::fse::Table::for_decoding_pairs(&pairs),
        escape: alphabet,
    })
}

/// Symbols a static context decodes from its trained frequencies before its table is built,
/// at most, in one delta and in all of a process's deltas together. Building costs about 1 µs (as much as 25 symbols without it) and its 4 KB, new
/// to the process, a page fault (1–2 µs here); a small delta used 40–50 static tables, many
/// for a few symbols. Source and document tuning pairs (fair3, 260): 64–256 alike, 32 and
/// 512 slower. Of those, the low end, for a process that reads a history (a fresh process per
/// read of the last of 21 records, 119 chains; 128 -> 64): level 1 -8% instructions (p10
/// -12%, page faults +12 of 324), level 3 -0.4% (p10 -11%); single decodes of 583 text pairs
/// at levels 1-3 alike (median 1.000, p90 +0.1..+2.7%, total -0.4..-2.3%).
const BUILD_AFTER: u32 = 64;

/// The [`BUILD_AFTER`] the encoder's model of decoding work assumes ([`TableWork`]): the one
/// its costs were measured with (decoders build sooner, which the model leaves out).
const MODELED_BUILD_AFTER: u32 = 128;

/// A larger delta builds its tables sooner: after [`BUILD_AFTER`] symbols, but at most this
/// over its length (most of its contexts decode many symbols; 59 KB of a 365 KB long jump
/// took 0.8 M more user cycles with 128). Sources and documents: 2–4 MiB and unbounded
/// alike, 1 MiB slower, 0 (no decoding without tables) 30–50% slower on commits.
const BUILD_AFTER_BYTES: usize = 4 << 20;

/// Symbols a static context of a `len`-byte delta decodes before its table is built.
pub(crate) fn build_after(len: usize) -> u32 {
    after_at_most(len, BUILD_AFTER)
}

/// [`build_after`] with `after` symbols at most.
fn after_at_most(len: usize, after: u32) -> u32 {
    u32::try_from(BUILD_AFTER_BYTES / len.max(1)).map_or(after, |b| b.min(after))
}

/// A context's decoding: its table, or, until it has decoded [`build_after`] symbols, a
/// static table's frequencies.
#[derive(Clone, Copy)]
pub(crate) struct Slot<'t> {
    states: Option<&'t [u32; crate::fse::SIZE]>,
    lazy: Lazy<'t>,
    /// Symbols still to decode without the table.
    left: u32,
}

/// Where a [`Slot`] without its states takes them from.
#[derive(Clone, Copy)]
enum Lazy<'t> {
    None,
    Static(&'t Static),
    Fitted(&'t crate::fse::Table),
}

/// The table `fitted` brings for `ctx` of `group`.
fn fitted_table(fitted: &Fitted, group: usize, ctx: usize) -> Option<&Table> {
    fitted.single[group]
        .as_ref()
        .or_else(|| fitted.per_context[group].get(ctx).and_then(Option::as_ref))
}

/// The slots of `group`'s contexts: the static tables of `t`, then (looked up only in a group
/// `fitted` brings some for) its fitted ones.
#[inline(never)]
fn fill_slots<'t>(slots: &mut [Slot<'t>], fitted: &'t Fitted, t: &'t Tables, group: usize, left: u32) {
    for (ctx, slot) in slots.iter_mut().enumerate() {
        *slot = Slot::of_static(static_table(t, group, ctx), left);
    }
    if fitted.single[group].is_some() || !fitted.per_context[group].is_empty() {
        for (ctx, slot) in slots.iter_mut().enumerate() {
            if let Some(table) = fitted_table(fitted, group, ctx) {
                *slot = Slot::fitted(&table.fse, left);
            }
        }
    }
}

impl<'t> Slot<'t> {

    fn of_static(lazy: &'t Static, left: u32) -> Self {
        // Built by an earlier delta of this process.
        let states = lazy.decoding.get().map(|t| &**t);
        Self { states, lazy: Lazy::Static(lazy), left }
    }

    /// The slot of a fitted table (one made by `fse::Table::for_decoding_pairs`).
    pub(crate) fn fitted(table: &'t crate::fse::Table, left: u32) -> Self {
        if table.lazy() {
            Self { states: None, lazy: Lazy::Fitted(table), left }
        } else {
            Self { states: table.states(), lazy: Lazy::None, left: 0 }
        }
    }

    /// [`Slot::fitted`] of `table`'s, or [`Slot::none`].
    #[inline(never)]
    pub(crate) fn fitted_or_none(table: Option<&'t Table>, left: u32) -> Self {
        table.map_or_else(Self::none, |t| Self::fitted(&t.fse, left))
    }

    /// A slot that decodes only symbols out of range.
    pub(crate) fn none() -> Self {
        Self { states: None, lazy: Lazy::None, left: 0 }
    }

    /// The next symbol.
    #[inline(always)]
    pub(crate) fn symbol(&mut self, r: &mut crate::fse::Reader<'_>) -> usize {
        let entry = self.entry_at(r);
        r.take(entry)
    }

    /// The next symbol's decoding entry, before it is taken.
    #[inline(always)]
    fn entry_at(&mut self, r: &crate::fse::Reader<'_>) -> u32 {
        match self.states {
            Some(states) => states[r.state()],
            None => self.entry(r.state()),
        }
    }

    /// Whether this slot's table codes `value` as a symbol of its own: an escape stands only
    /// for one it does not (`write`: `table.freq(symbol) == 0`); only static tables have one.
    #[cold]
    #[inline(never)]
    fn codes(&self, value: usize) -> bool {
        use crate::fse::Pairs as _;
        let Lazy::Static(t) = self.lazy else { return false };
        // Pairs are in ascending symbol order.
        let (mut lo, mut hi) = (0, t.trained.len());
        while lo < hi {
            let mid = usize::midpoint(lo, hi);
            match usize::from(t.trained.symbol(mid)).cmp(&value) {
                core::cmp::Ordering::Less => lo = mid + 1,
                core::cmp::Ordering::Greater => hi = mid,
                core::cmp::Ordering::Equal => return t.trained.freq(mid).is_some_and(|f| f > 0),
            }
        }
        false
    }

    #[inline(never)]
    fn entry(&mut self, state: usize) -> u32 {
        if self.left > 0 {
            self.left -= 1;
            match self.lazy {
                Lazy::Static(table) if !table.decoded_enough() => return table.entry(state),
                Lazy::Static(_) => self.left = 0,
                Lazy::Fitted(table) => return table.entry(state),
                Lazy::None => return NO_ENTRY,
            }
        }
        let states = match self.lazy {
            Lazy::Static(table) => table.decoding(),
            Lazy::Fitted(table) => match table.states() {
                Some(states) => states,
                None => return NO_ENTRY,
            },
            Lazy::None => return NO_ENTRY,
        };
        self.states = Some(states);
        states[state]
    }
}

/// A symbol, or the raw value that follows its escape `escape`.
#[inline(always)]
fn escaped(r: &mut crate::fse::Reader<'_>, slot: &mut Slot<'_>, escape: usize, bits: u32) -> usize {
    let s = slot.symbol(r);
    if s == escape { escaped_value(r, slot, bits) } else { s }
}

/// The raw value after an escape of `slot`'s table: `usize::MAX` (refused by the callers) for
/// one the table codes, which the encoder does not escape.
#[cold]
#[inline(never)]
fn escaped_value(r: &mut crate::fse::Reader<'_>, slot: &Slot<'_>, bits: u32) -> usize {
    #[allow(clippy::cast_possible_truncation)]
    let raw = r.bits(bits) as usize;
    if slot.codes(raw) { usize::MAX } else { raw }
}

/// A length-like value: its code, then the code's raw bits.
#[inline(always)]
fn read_length(r: &mut crate::fse::Reader<'_>, slot: &mut Slot<'_>) -> Result<u64, Error> {
    let code = escaped(r, slot, LEN_CODES, LEN_ESC_BITS);
    if code >= LEN_CODES {
        return Err(Error::Corrupt);
    }
    Ok(len_value(code, r.bits_long(extra_bits(code))))
}

/// A copy's length: its code and raw bits, or [`LEN_REST`]: `rest`, the output still to come
/// (where `last`, the last symbol: its state bits are not read). `copies` counts the copies
/// decoded, this one included.
#[inline(always)]
fn read_copy_length(
    r: &mut crate::fse::Reader<'_>,
    slot: &mut Slot<'_>,
    rest: usize,
    (last, copies): (bool, u64),
) -> Result<usize, Error> {
    let entry = slot.entry_at(r);
    if last && (entry & 0xffff) as usize == LEN_REST {
        if !rest_takes_code(rest, last, copies) {
            return Err(Error::Corrupt);
        }
        r.take_last(entry);
        return Ok(rest);
    }
    let s = r.take(entry);
    #[allow(clippy::cast_possible_truncation)]
    let code = if s == COPY_LEN_CODES { escaped_value(r, slot, LEN_ESC_BITS) } else { s };
    match code {
        LEN_REST if rest_takes_code(rest, last, copies) => Ok(rest),
        code if code < LEN_CODES => {
            let len = usize::try_from(len_value(code, r.bits_long(extra_bits(code))))
                .ok()
                .and_then(|v| v.checked_add(1))
                .ok_or(Error::Corrupt)?;
            if len == rest && rest_takes_code(rest, last, copies) {
                return Err(Error::Corrupt);
            }
            Ok(len)
        }
        _ => Err(Error::Corrupt),
    }
}

/// Whether a copy of `rest` bytes to the end of the output takes [`LEN_REST`] rather than its
/// length (`write_ops`): where its length's code has [`REST_FROM_BITS`] raw bits or more, and,
/// outside the approximate layout (`last`), among its first [`FIT_MIN_GROUP`] copies.
#[cold]
fn rest_takes_code(rest: usize, last: bool, copies: u64) -> bool {
    len_code(rest as u64 - 1).1 >= REST_FROM_BITS || (last && copies < FIT_MIN_GROUP)
}

/// A copy's source, from its code and raw bits; `None` for [`SRC_SUFFIX`] (where `last`, the
/// last symbol: its state bits are not read).
#[inline(always)]
fn read_source(
    r: &mut crate::fse::Reader<'_>,
    slot: &mut Slot<'_>,
    st: &FastState,
    last: bool,
) -> Result<Option<Src>, Error> {
    let entry = slot.entry_at(r);
    if last && (entry & 0xffff) as usize == SRC_SUFFIX {
        r.take_last(entry);
        return Ok(None);
    }
    let s = r.take(entry);
    let code = if s == SRC_SYMBOLS { escaped_value(r, slot, SRC_ESC_BITS) } else { s };
    Ok(Some(match code {
        0..REPS => Src::Rep(code),
        4 => {
            if st.diagonal().is_none() {
                return Err(Error::Corrupt);
            }
            Src::Rep(DIAGONAL)
        }
        SRC_REPEAT_DELTA => Src::Base(st.repeat_delta().ok_or(Error::Corrupt)?),
        SRC_REPEAT_TARGET => {
            if st.target_dist() == 0 {
                return Err(Error::Corrupt);
            }
            Src::Target(st.target_dist())
        }
        _ if code < SRC_CODES => {
            let rel = code - SRC_DISTANCES;
            let (group, lc) = (rel / LEN_CODES, rel % LEN_CODES);
            let value = len_value(lc, r.bits_long(extra_bits(lc)))
                .checked_add(1)
                .ok_or(Error::Corrupt)?;
            let value = usize::try_from(value).map_err(|_| Error::Corrupt)?;
            // A distance code where code 5 or 6 would do is valid here (FORMAT.md, "Canonical
            // forms": checking it cost the first form's decoding more than it is worth).
            let offset = match group {
                0 => st.reps[0].checked_add(value).ok_or(Error::Corrupt)?,
                1 => st.reps[0].checked_sub(value).ok_or(Error::Corrupt)?,
                _ => return Ok(Some(Src::Target(value))),
            };
            Src::Base(offset)
        }
        SRC_SUFFIX if last => return Ok(None),
        _ => return Err(Error::Corrupt),
    }))
}

/// The part of [`State`] the fast layout's codes depend on, for decoding: it moves exactly as
/// `State` does there, without the other layouts' contexts and histories.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FastState {
    reps: [usize; REPS],
    last_end: usize,
    target_dist: usize,
    /// As `State::older_targets` (the second form's codes read them).
    older_targets: [u32; OLDER_TARGETS],
    base_delta: isize,
    run: usize,
    kind: usize,
}

/// What the fast layout's codes read of the operation state: [`State`] when coding,
/// [`FastState`] when decoding.
pub(crate) trait Ops {
    fn kind(&self) -> usize;
    fn target_dist(&self) -> usize;
    fn older_targets(&self) -> [usize; OLDER_TARGETS];
    fn repeat_delta(&self) -> Option<usize>;
    fn diagonal(&self) -> Option<usize>;
    fn cursor(&self) -> usize;
    fn base_offset(&self, copy: Src) -> Option<usize>;
}

impl Ops for State {
    fn kind(&self) -> usize {
        State::kind(self)
    }
    fn target_dist(&self) -> usize {
        State::target_dist(self)
    }
    fn older_targets(&self) -> [usize; OLDER_TARGETS] {
        State::older_targets(self)
    }
    fn repeat_delta(&self) -> Option<usize> {
        State::repeat_delta(self)
    }
    fn diagonal(&self) -> Option<usize> {
        State::diagonal(self)
    }
    fn cursor(&self) -> usize {
        self.reps[0]
    }
    fn base_offset(&self, copy: Src) -> Option<usize> {
        State::base_offset(self, copy)
    }
}

impl Ops for FastState {
    #[inline(always)]
    fn kind(&self) -> usize {
        self.kind
    }
    #[inline(always)]
    fn target_dist(&self) -> usize {
        self.target_dist
    }
    #[inline(always)]
    fn older_targets(&self) -> [usize; OLDER_TARGETS] {
        self.older_targets.map(|d| d as usize)
    }
    #[inline(always)]
    fn repeat_delta(&self) -> Option<usize> {
        FastState::repeat_delta(self)
    }
    #[inline(always)]
    fn diagonal(&self) -> Option<usize> {
        FastState::diagonal(self)
    }
    #[inline(always)]
    fn cursor(&self) -> usize {
        self.reps[0]
    }
    #[inline(always)]
    fn base_offset(&self, copy: Src) -> Option<usize> {
        FastState::base_offset(self, copy)
    }
}

/// See `codec::State::anchors`.
const ANCHOR_LEN: usize = 32;
const ANCHOR_NEAR: usize = 64;

impl FastState {
    pub(crate) const fn at(cursor: usize) -> Self {
        Self {
            reps: [cursor, 0, 0, 0],
            last_end: cursor,
            target_dist: 0,
            older_targets: [0; OLDER_TARGETS],
            base_delta: 0,
            run: 0,
            kind: 0,
        }
    }

    const fn kind(&self) -> usize {
        self.kind
    }

    pub(crate) fn push_literals(&mut self, count: usize) {
        self.run += count;
    }

    fn diagonal(&self) -> Option<usize> {
        (self.run > 0).then(|| self.last_end + self.run)
    }

    fn repeat_delta(&self) -> Option<usize> {
        self.reps[0]
            .checked_add_signed(self.base_delta)
            .filter(|_| self.base_delta != 0)
    }

    const fn target_dist(&self) -> usize {
        self.target_dist
    }

    fn anchors(&self, offset: usize, len: usize) -> bool {
        len >= ANCHOR_LEN || offset.abs_diff(self.reps[0]) <= ANCHOR_NEAR
    }

    fn base_offset(&self, copy: Src) -> Option<usize> {
        match copy {
            Src::Rep(DIAGONAL) => self.diagonal(),
            Src::Rep(i) => Some(self.reps[i]),
            Src::Base(offset) => Some(offset),
            Src::Target(_) => None,
        }
    }

    /// As `State::apply`.
    #[inline(always)]
    pub(crate) fn apply(&mut self, copy: Src, len: usize) {
        self.kind = kind_of(copy);
        match copy {
            Src::Rep(0) => {
                self.reps[0] += len;
                self.last_end = self.reps[0];
            }
            Src::Rep(DIAGONAL) => {
                let start = self.last_end + self.run;
                if self.last_end == self.reps[0] || self.anchors(start, len) {
                    self.reps[0] = start + len;
                } else {
                    self.reps[1] = start + len;
                }
                self.last_end = start + len;
            }
            Src::Rep(i) => {
                let cursor = self.reps[i] + len;
                self.last_end = cursor;
                let r = self.reps;
                let (a, b) = if self.anchors(r[i], len) {
                    (cursor, r[0])
                } else {
                    (r[0], cursor)
                };
                self.reps = [
                    a,
                    b,
                    if i >= 2 { r[1] } else { r[2] },
                    if i >= 3 { r[2] } else { r[3] },
                ];
            }
            Src::Base(offset) => {
                #[allow(clippy::cast_possible_wrap)]
                {
                    self.base_delta = offset.wrapping_sub(self.reps[0]) as isize;
                }
                self.last_end = offset + len;
                let r = self.reps;
                self.reps = if self.anchors(offset, len) {
                    [offset + len, r[0], r[1], r[2]]
                } else {
                    [r[0], offset + len, r[1], r[2]]
                };
            }
            Src::Target(dist) => {
                if dist != self.target_dist {
                    let k = self
                        .older_targets
                        .iter()
                        .position(|&d| d as usize == dist && dist != 0)
                        .unwrap_or(OLDER_TARGETS - 1);
                    let o = self.older_targets;
                    self.older_targets = [
                        // Distances beyond 32 bits are not remembered.
                        u32::try_from(self.target_dist).unwrap_or(0),
                        if k >= 1 { o[0] } else { o[1] },
                        if k >= 2 { o[1] } else { o[2] },
                    ];
                }
                self.target_dist = dist;
                self.last_end += self.run + len;
            }
        }
        self.run = 0;
    }
}



/// The literal contexts of a delta: per byte pair, its context; per context, its decoding.
struct Literals<'t> {
    context: &'static [u8; LIT_CONTEXT_VALUES],
    slots: [Slot<'t>; CONTEXTS[LITERALS_GROUP]],
}

/// Decodes literals into `out`, each in the context of the two bytes before it, the first
/// one's being `before` and `earlier`. A function of its own, so that the decoder's state
/// stays in registers. Returns whether an escape stood for a byte its table codes (corrupt).
#[inline(never)]
fn decode_literals(
    r: &mut crate::fse::Reader<'_>,
    literals: &mut Literals<'_>,
    out: &mut [u8],
    mut before: u8,
    mut earlier: u8,
) -> bool {
    for slot in out {
        let ctx = usize::from(literals.context[usize::from(earlier_class(earlier) << 8 | u16::from(before))]);
        let symbol = literals.slots[ctx].symbol(r);
        #[allow(clippy::cast_possible_truncation)]
        let byte = if symbol < 256 {
            symbol as u8
        } else {
            let v = escaped_value(r, &literals.slots[ctx], LIT_ESC_BITS);
            if v == usize::MAX {
                return true;
            }
            v as u8
        };
        *slot = byte;
        earlier = before;
        before = byte;
    }
    false
}

/// The literal contexts of a delta with dictionary words, their decodings made when first
/// used (a small delta uses a few), and the words' ranks.
struct WordLiterals<'t> {
    context: &'static [u8; LIT_CONTEXT_VALUES],
    set: usize,
    fitted: &'t Fitted,
    left: u32,
    slots: [Option<Slot<'t>>; CONTEXTS[LITERALS_GROUP]],
    ranks: Slot<'t>,
}

impl<'t> WordLiterals<'t> {
    fn new(set: usize, fitted: &'t Fitted, left: u32) -> Self {
        let context = &LITERAL_CONTEXT[set];
        let ranks = Slot::of_static(rank_table(), left);
        Self { context, set, fitted, left, slots: [None; CONTEXTS[LITERALS_GROUP]], ranks }
    }

    fn slot(&mut self, ctx: usize) -> &mut Slot<'t> {
        let (set, fitted, left) = (self.set, self.fitted, self.left);
        self.slots[ctx].get_or_insert_with(|| match fitted_table(fitted, LITERALS_GROUP, ctx) {
            Some(table) => Slot::fitted(&table.fse, left),
            None => Slot::of_static(word_literals(set, ctx), left),
        })
    }
}

/// [`decode_literals`] for a delta with dictionary words: `run` bytes of literals and words.
#[inline(never)]
fn decode_word_literals(
    r: &mut crate::fse::Reader<'_>,
    literals: &mut WordLiterals<'_>,
    out: &mut crate::codec::Buf<'_>,
    run: usize,
) -> Result<(), Error> {
    let end = out.len() + run;
    while out.len() < end {
        let at = out.len();
        let before = if at == 0 { 0 } else { out[at - 1] };
        let earlier = if at < 2 { 0 } else { out[at - 2] };
        let ctx = usize::from(literals.context[usize::from(earlier_class(earlier) << 8 | u16::from(before))]);
        let symbol = literals.slot(ctx).symbol(r);
        #[allow(clippy::cast_possible_truncation)]
        if symbol < 256 {
            out.push(symbol as u8);
        } else if symbol >= WORD_LITERALS {
            let v = escaped_value(r, literals.slot(ctx), LIT_ESC_BITS);
            if v == usize::MAX {
                return Err(Error::Corrupt);
            }
            out.push(v as u8);
        } else {
            let code = literals.ranks.symbol(r);
            if code >= RANK_CODES {
                return Err(Error::Corrupt);
            }
            let rank = len_value(code, r.bits_long(extra_bits(code)));
            let word = usize::try_from(rank).ok().and_then(crate::dict::word).ok_or(Error::Corrupt)?;
            if !crate::dict::put_form(&word, symbol - 256, out) || out.len() > end {
                return Err(Error::Corrupt);
            }
        }
    }
    Ok(())
}

/// Decodes a delta written by [`encode`].
#[cfg(test)]
pub(crate) fn decode(
    base: &[u8],
    data: &[u8],
    new_len: usize,
    cursor: usize,
) -> Result<Vec<u8>, Error> {
    crate::codec::decode_plain(Vec::new(), new_len, |out| decode_output(base, data, new_len, cursor, out))
}

/// Decodes a delta written by [`encode`] into an [`crate::codec::Out`].
#[allow(clippy::too_many_lines)] // one loop over the operations, with its slots in locals
pub(crate) fn decode_output(
    base: &[u8],
    data: &[u8],
    new_len: usize,
    cursor: usize,
    out: &mut crate::codec::Out<'_>,
) -> Result<(), Error> {
    out.buf.clear();
    if new_len == 0 {
        // Nothing to rebuild takes no bytes (the encoder writes none).
        return if data.is_empty() { Ok(()) } else { Err(Error::Corrupt) };
    }
    let mut r = crate::fse::Reader::new(data)?;
    let mut set = usize::try_from(r.bits_cold(SET_BITS)).map_err(|_| Error::Corrupt)?;
    let approx_layout = set == APPROX_SET;
    if approx_layout {
        set = usize::try_from(r.bits_cold(SET_BITS)).map_err(|_| Error::Corrupt)?;
        if set == APPROX_SET {
            trace!("fast second form", 1);
            return crate::fast2::decode(base, r, new_len, cursor, &mut out.buf);
        }
    }
    trace!(if approx_layout { "fast approximate set" } else { "fast set" }, set as u64);
    let mut tally = crate::tune::Tally::default();
    let (fitted, words, mut approx) = read_header(&mut r, base, set, approx_layout, new_len)?;
    let field_tables = approx
        .as_mut()
        .map(|a| core::mem::take(&mut a.tables))
        .unwrap_or_default();
    let mut field_slots = field_slots(&field_tables, build_after(data.len()));
    let (t, left) = (set_tables(set), build_after(data.len()));
    let mut runs = [Slot::none(); CONTEXTS[RUNS_GROUP]];
    fill_slots(&mut runs, &fitted, t, RUNS_GROUP, left);
    let mut sources = [Slot::none(); CONTEXTS[SOURCES_GROUP]];
    fill_slots(&mut sources, &fitted, t, SOURCES_GROUP, left);
    let mut lengths = [Slot::none(); CONTEXTS[LENGTHS_GROUP]];
    fill_slots(&mut lengths, &fitted, t, LENGTHS_GROUP, left);
    let mut literals = Literals { context: t.literal_context, slots: [Slot::none(); CONTEXTS[LITERALS_GROUP]] };
    fill_slots(&mut literals.slots, &fitted, t, LITERALS_GROUP, left);
    let mut word_slots = words.then(|| WordLiterals::new(set, &fitted, left));
    // Approximate copies too: an exact one may be a hole, one with differences is placed in
    // `buf` (below).
    out.start(base, data.len(), new_len, true);
    let mut st = FastState::at(cursor);
    // Bytes still to decode (the output's length may count holes).
    let mut left = new_len;
    // Copies decoded: whether a short copy to the end takes 136 depends on it.
    let mut copies = 0u64;
    while left > 0 {
        if r.overrun() {
            return Err(Error::Truncated);
        }
        let run =
            usize::try_from(read_length(&mut r, &mut runs[st.kind()])?).map_err(|_| Error::Corrupt)?;
        if run > left {
            return Err(Error::Corrupt);
        }
        if run > 0 {
            let buf = &mut out.buf;
            if let Some(a) = approx.as_mut() {
                a.place_literals(buf, run)?;
            } else if let Some(words) = word_slots.as_mut() {
                decode_word_literals(&mut r, words, buf, run)?;
            } else {
                let at = buf.len();
                let before = if at == 0 { 0 } else { buf[at - 1] };
                let earlier = if at < 2 { 0 } else { buf[at - 2] };
                if decode_literals(&mut r, &mut literals, buf.zeroed(run), before, earlier) {
                    return Err(Error::Corrupt);
                }
            }
            st.push_literals(run);
            tally.literals(run);
            left -= run;
        }
        if left == 0 {
            break;
        }
        tally.copy();
        let ctx = if run > 0 { 0 } else { 1 + st.kind() };
        let Some(src) = read_source(&mut r, &mut sources[ctx], &st, !approx_layout)? else {
            // The base's end, to the end of the output.
            let from = base.len().checked_sub(left).ok_or(Error::Corrupt)?;
            out.extend_from_base(&base[from..], from);
            break;
        };
        copies += 1;
        let len = read_copy_length(&mut r, &mut lengths[kind_of(src)], left, (!approx_layout, copies))?;
        if len > left {
            return Err(Error::Corrupt);
        }
        // A base copy with differences is placed in `buf`, where they are applied; an exact one
        // (its first decision says so, read first: nothing is read between) as any base copy.
        let offset = st.base_offset(src);
        // A copy of the base's end to the end of the output is code 415 (`write_ops`), outside
        // the approximate layout.
        if !approx_layout && len == left && offset.is_some() && offset == base.len().checked_sub(left) {
            return Err(Error::Corrupt);
        }
        let changed = match (approx.as_mut(), offset) {
            (Some(a), Some(_)) => !a.model.exact(&a.probs, &mut a.rc),
            _ => false,
        };
        match (approx.as_mut(), offset) {
            (Some(a), Some(offset)) if changed => {
                let (at, position) = (out.buf.len(), out.len());
                out.copy_from_plain(base, Some(offset), src, len)?;
                let mut fields = FieldReader {
                    r: &mut r,
                    slots: &mut field_slots,
                };
                a.model.decode(
                    base,
                    offset,
                    &mut out.buf[at..],
                    position,
                    (&a.probs, &mut a.rc),
                    &mut fields,
                )?;
            }
            (_, offset) => out.copy_from(base, offset, src, len)?,
        }
        st.apply(src, len);
        left -= len;
    }
    if r.overrun() {
        return Err(Error::Truncated);
    }
    // Every stream read to its end as written: the tANS stream to its first bit, the approximate
    // layout's range-coded decisions (`rc::Decoder::ended`) and literal blocks to theirs.
    if !r.ended() || approx.as_ref().is_some_and(|a| !a.ended()) {
        return Err(Error::Corrupt);
    }
    tally.report(if approx_layout { "fapx" } else { "fast" }, out.len(), data.len());
    #[cfg(feature = "knobs")]
    crate::tune::work::add(if approx_layout { "fapx" } else { "fast" }, &[("words", u64::from(words)), ("fitted", fitted.count() as u64)]);
    #[cfg(feature = "knobs")]
    if let Some((literals, coded)) = approx_literals(data) {
        crate::tune::work::add("fapx", &[("aplits", literals as u64), ("apcoded", coded as u64)]);
    }
    Ok(())
}

/// Writes `value` (at least 1) as an Elias gamma code: as many zero bits as it has bits
/// after its leading one, then all of its bits.
pub(crate) fn put_gamma(items: &mut Vec<Item>, value: u64) {
    let n = value.ilog2();
    if n > 0 {
        items.push(Item::bits(0, n));
    }
    push_bits(items, value, n + 1);
}

/// A value written by [`put_gamma`] (below `2^32`).
pub(crate) fn read_gamma(r: &mut crate::fse::Reader<'_>) -> Result<usize, Error> {
    // Codes of up to 31 bits at once: the zeros counted in the next 32 bits (a table
    // description is thousands of them, and a loop per bit mispredicts at its end).
    if let Some(next) = r.peek(32).filter(|&v| v != 0) {
        let n = next.leading_zeros() - 32;
        if n <= 15 {
            #[allow(clippy::cast_possible_truncation)]
            return Ok(r.bits(2 * n + 1) as usize);
        }
    }
    let mut n = 0;
    while r.bits(1) == 0 {
        n += 1;
        if n > 31 || r.overrun() {
            return Err(Error::Corrupt);
        }
    }
    let value = (1u64 << n) | r.bits(n);
    usize::try_from(value).map_err(|_| Error::Corrupt)
}

/// A fitted table's description in gamma codes: the entry count, then per present symbol the
/// gap to the previous one and its frequency; the last frequency is what the others leave.
pub(crate) fn describe_compact(freq: &[u16], items: &mut Vec<Item>) {
    let present: Vec<(usize, u16)> = freq
        .iter()
        .copied()
        .enumerate()
        .filter(|&(_, f)| f > 0)
        .collect();
    put_gamma(items, present.len() as u64);
    let mut next = 0;
    for (k, &(symbol, f)) in present.iter().enumerate() {
        put_gamma(items, (symbol - next) as u64 + 1);
        if k + 1 < present.len() {
            put_gamma(items, u64::from(f));
        }
        next = symbol + 1;
    }
}

/// Bits [`describe_compact`] writes for `freq`.
pub(crate) fn compact_bits(freq: &[u16]) -> u64 {
    let gamma = |value: u64| u64::from(2 * value.ilog2() + 1);
    let (mut bits, mut present, mut next, mut last) = (0, 0, 0, 0);
    for (symbol, &f) in freq.iter().enumerate().filter(|&(_, &f)| f > 0) {
        bits += gamma((symbol - next) as u64 + 1) + gamma(u64::from(f));
        present += 1;
        next = symbol + 1;
        last = gamma(u64::from(f));
    }
    // The last frequency is implied.
    bits + gamma(present) - last
}

#[allow(clippy::cast_possible_truncation)]
pub(crate) fn read_compact_table(r: &mut crate::fse::Reader<'_>, alphabet: usize) -> Result<Table, Error> {
    let entries = read_gamma(r)?;
    read_compact_entries(r, alphabet, entries)
}

/// [`read_compact_table`] after its entry count `entries`.
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn read_compact_entries(r: &mut crate::fse::Reader<'_>, alphabet: usize, entries: usize) -> Result<Table, Error> {
    if entries > alphabet {
        return Err(Error::Corrupt);
    }
    let mut pairs = Vec::with_capacity(entries);
    let mut next = 0usize;
    let mut sum = 0usize;
    for k in 0..entries {
        let symbol = next.checked_add(read_gamma(r)? - 1).ok_or(Error::Corrupt)?;
        if symbol >= alphabet {
            return Err(Error::Corrupt);
        }
        let f = if k + 1 < entries {
            read_gamma(r)?
        } else {
            (SCALE as usize).checked_sub(sum).ok_or(Error::Corrupt)?
        };
        if f == 0 || f > SCALE as usize - sum {
            return Err(Error::Corrupt);
        }
        pairs.push((symbol as u16, f as u16));
        sum += f;
        next = symbol + 1;
    }
    if sum != SCALE as usize || r.overrun() {
        return Err(Error::Corrupt);
    }
    Ok(Table {
        fse: crate::fse::Table::for_decoding_pairs(&pairs),
        escape: alphabet,
    })
}

/// The approximate layout's decoding state.
struct ApproxDecoder<'a> {
    model: crate::fast_approx::Model,
    /// Probability of each decision context.
    probs: Vec<u32>,
    tables: Vec<Vec<Option<Table>>>,
    rc: crate::rc::Decoder<'a>,
    /// The literals' coding ([`crate::rans`] blocks), where the next block starts in it, and the
    /// literals not decoded yet.
    coded: &'a [u8],
    coded_at: usize,
    left: usize,
    /// The block decoded last, and its next literal to be placed. One block at a time: decoded
    /// all at once, the literals were a second copy of most of a heavily changed output (a
    /// package's 2.2 of 4.0 MB at level 1, held with the output to the end of the decode).
    literals: Vec<u8>,
    next_literal: usize,
    /// Where the current block is stored as it is: its place in `coded` (placed from there,
    /// `literals` unused).
    stored: Option<usize>,
    block_len: usize,
}

/// After the table set `set`: the fitted tables and, in the approximate layout, its decoding
/// state.
fn read_header<'a>(
    r: &mut crate::fse::Reader<'a>,
    base: &[u8],
    set: usize,
    approx_layout: bool,
    new_len: usize,
) -> Result<(Fitted, bool, Option<ApproxDecoder<'a>>), Error> {
    if set >= SETS.len() {
        return Err(Error::Corrupt);
    }
    let (fitted, words) = read_tables(r)?;
    let approx = if approx_layout {
        if words {
            return Err(Error::Corrupt);
        }
        Some(read_approx(r, base, new_len)?)
    } else {
        None
    };
    Ok((fitted, words, approx))
}

impl ApproxDecoder<'_> {
    /// Whether the decisions' stream ended as the encoder ends one and every literal, and
    /// every block of their coding, was placed.
    fn ended(&self) -> bool {
        self.rc.ended() && self.left == 0 && self.next_literal == self.block_len && self.coded_at == self.coded.len()
    }

    /// Appends the next `run` literals to `out`.
    #[inline(always)]
    fn place_literals(&mut self, out: &mut crate::codec::Buf<'_>, run: usize) -> Result<(), Error> {
        let from = self.next_literal;
        let end = from + run;
        if end <= self.block_len {
            let source = match self.stored {
                Some(at) => self.coded.get(at + from..at + end),
                None => self.literals.get(from..end),
            };
            out.extend_from_slice(source.ok_or(Error::Corrupt)?);
            self.next_literal = end;
            return Ok(());
        }
        self.place_across(out, run)
    }

    /// [`ApproxDecoder::place_literals`] for a run that goes past the current block.
    #[cold]
    #[inline(never)]
    fn place_across(&mut self, out: &mut crate::codec::Buf<'_>, mut run: usize) -> Result<(), Error> {
        while run > 0 {
            if self.next_literal == self.block_len {
                self.next_block()?;
            }
            let from = self.next_literal;
            let n = run.min(self.block_len - from);
            let source = match self.stored {
                Some(at) => &self.coded[at + from..at + from + n],
                None => &self.literals[from..from + n],
            };
            out.extend_from_slice(source);
            self.next_literal += n;
            run -= n;
        }
        Ok(())
    }

    /// Makes the next block of literals the current one: stored ones placed from the coding,
    /// others decoded into `literals`.
    fn next_block(&mut self) -> Result<(), Error> {
        if self.left == 0 {
            return Err(Error::Corrupt);
        }
        // The block before this one is placed: if it was stored, its literals are not read again.
        if let Some(part) = self.stored.and_then(|at| self.coded.get(at..at + self.block_len)) {
            crate::release_input(part);
        }
        let take = self.left.min(crate::rans::BLOCK);
        let start = self.coded_at;
        self.stored = crate::rans::stored_block(self.coded, &mut self.coded_at, take)?;
        if self.stored.is_none() {
            self.literals.clear();
            crate::rans::decode_block(self.coded, &mut self.coded_at, take, &mut self.literals)?;
            // Decoded into `literals`: its coding is not read again.
            crate::release_input(&self.coded[start..self.coded_at]);
        }
        self.left -= take;
        self.block_len = take;
        self.next_literal = 0;
        Ok(())
    }
}

/// Decoding states of each field context, flat; contexts without a table decode only
/// symbols out of range.
fn field_slots(tables: &[Vec<Option<Table>>], left: u32) -> Vec<Slot<'_>> {
    tables
        .iter()
        .flatten()
        .map(|t| Slot::fitted_or_none(t.as_ref(), left))
        .collect()
}

/// The approximate layout's header: the repeats, whether fields are placed by gaps, the hot
/// bytes, each decision context's probability, the field tables, and the sizes of the
/// range-coded decisions, of the literals and of their rANS coding.
struct ApproxHeader {
    repeats: usize,
    gaps: bool,
    hot: [bool; 256],
    probs: Vec<u32>,
    tables: Vec<Vec<Option<Table>>>,
    decisions: usize,
    literals: usize,
    coded: usize,
}

/// Reads [`ApproxHeader`].
fn read_approx_header(r: &mut crate::fse::Reader<'_>) -> Result<ApproxHeader, Error> {
    let repeats = read_gamma(r)?;
    let gaps = repeats == GAPS_MARK;
    if repeats > crate::fast_approx::REPEATS && !gaps {
        return Err(Error::Corrupt);
    }
    let repeats = repeats.min(crate::fast_approx::REPEATS);
    let mut hot = [false; 256];
    let count = read_gamma(r)? - 1;
    let mut next = 0usize;
    for _ in 0..count {
        let b = next.checked_add(read_gamma(r)? - 1).ok_or(Error::Corrupt)?;
        *hot.get_mut(b).ok_or(Error::Corrupt)? = true;
        next = b + 1;
    }
    let contexts = crate::fast_approx::decision_count(count);
    let mut probs = Vec::with_capacity(contexts);
    for _ in 0..contexts {
        probs.push(if r.bits_cold(1) == 1 {
            #[allow(clippy::cast_possible_truncation)]
            crate::fast_approx::code_probability(r.bits_cold(9) as u32)
        } else {
            1 << 15
        });
    }
    let mut tables = Vec::with_capacity(FIELD_GROUPS);
    for g in 0..FIELD_GROUPS - 1 + usize::from(gaps) {
        let mut group = Vec::with_capacity(FIELD_CONTEXTS[g]);
        for ctx in 0..FIELD_CONTEXTS[g] {
            group.push(if field_context_in(g, ctx, gaps) && r.bits_cold(1) == 1 {
                Some(read_compact_table(r, FIELD_ALPHABETS[g])?)
            } else {
                None
            });
        }
        tables.push(group);
    }
    let decisions = read_number(r)?;
    let literals = read_number(r)?;
    let coded = read_number(r)?;
    Ok(ApproxHeader { repeats, gaps, hot, probs, tables, decisions, literals, coded })
}

/// The literals of `data`, a fast-layout body, and the bytes of their coding, where it is of
/// the approximate layout (they are coded apart, [`read_approx`]).
pub(crate) fn approx_literals(data: &[u8]) -> Option<(usize, usize)> {
    match form(data)? {
        Form::Approx { literals, coded } => Some((literals, coded)),
        _ => None,
    }
}

/// Which form a fast-layout body is in, from its header, with what its decoding time follows.
pub(crate) enum Form {
    /// Static or fitted tables: whether literals are coded with the base's words, and how many
    /// tables the header fits.
    Plain { words: bool, fitted: usize },
    /// The approximate form: its literals and the bytes of their coding ([`read_approx`]).
    Approx { literals: usize, coded: usize },
    /// The second form ([`crate::fast2`]).
    Second,
}

/// The [`Form`] of `data`, a fast-layout body.
pub(crate) fn form(data: &[u8]) -> Option<Form> {
    let mut r = crate::fse::Reader::new(data).ok()?;
    let mut set = usize::try_from(r.bits_cold(SET_BITS)).ok()?;
    let approx = set == APPROX_SET;
    if approx {
        set = usize::try_from(r.bits_cold(SET_BITS)).ok()?;
        if set == APPROX_SET {
            return Some(Form::Second);
        }
    }
    if set >= SETS.len() {
        return None;
    }
    let (fitted, words) = read_tables(&mut r).ok()?;
    if !approx {
        return Some(Form::Plain { words, fitted: fitted.count() });
    }
    if words {
        return None;
    }
    let h = read_approx_header(&mut r).ok()?;
    Some(Form::Approx { literals: h.literals, coded: h.coded })
}

/// Reads the approximate layout's header and splits its range-coded stream off the front.
fn read_approx<'a>(
    r: &mut crate::fse::Reader<'a>,
    base: &[u8],
    new_len: usize,
) -> Result<ApproxDecoder<'a>, Error> {
    let ApproxHeader { repeats, gaps, hot, probs, tables, decisions, literals: count, coded } = read_approx_header(r)?;
    let model = crate::fast_approx::Model::new(crate::filter::x86_target_end(base), hot, repeats)
        .arm64(crate::approx::is_arm64(base))
        .gaps(gaps);
    let front = r.split_front(decisions.checked_add(coded).ok_or(Error::Corrupt)?)?;
    let (decisions, coded) = front.split_at(decisions);
    // Each literal is a byte of the output. (Not "at least a bit each": rANS codes a run of
    // one byte in less, and pe-x64 dasel 3.11.0 -> 3.11.1 at -2 on 8 threads had a segment
    // with 481 literals in 40 bytes, which that bound refused.)
    if count > new_len {
        return Err(Error::Corrupt);
    }
    Ok(ApproxDecoder {
        model,
        probs,
        tables,
        rc: crate::rc::Decoder::new(decisions),
        coded,
        coded_at: 0,
        left: count,
        literals: Vec::with_capacity(count.min(crate::rans::BLOCK)),
        next_literal: 0,
        stored: None,
        block_len: 0,
    })
}

/// The decoding entry of contexts without a table: an out-of-range symbol, no bits.
const NO_ENTRY: u32 = 0xffff;

/// Where each field group's contexts start among the flat decoding states.
pub(crate) const FIELD_OFFSETS: [usize; FIELD_GROUPS] = [
    0,
    FIELD_CONTEXTS[0],
    FIELD_CONTEXTS[0] + FIELD_CONTEXTS[1],
    FIELD_CONTEXTS[0] + FIELD_CONTEXTS[1] + FIELD_CONTEXTS[2],
];

/// Field symbols from the tANS stream.
struct FieldReader<'r, 'a, 't> {
    r: &'r mut crate::fse::Reader<'a>,
    slots: &'r mut [Slot<'t>],
}

impl crate::fast_approx::Symbols for FieldReader<'_, '_, '_> {
    #[inline]
    fn symbol(&mut self, group: usize, ctx: usize) -> Result<usize, Error> {
        let slot = self
            .slots
            .get_mut(FIELD_OFFSETS[group] + ctx)
            .ok_or(Error::Corrupt)?;
        Ok(slot.symbol(self.r))
    }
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
