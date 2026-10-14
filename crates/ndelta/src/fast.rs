//! The fast layout: operations as a few symbols each, coded with static tables.
//!
//! A copy becomes a literal-run code, a source code and a length code (zstd-style: exact
//! below 16, then two codes per power of two, the rest as raw bits), and literals are coded
//! in a context chosen by the byte before them. All symbols share one rANS stream whose
//! frequencies are fixed, learned from real file histories (`fast_tables.rs`), so decoding
//! needs no model setup and one table lookup per symbol. Symbols a table has never seen
//! are sent as an escape followed by raw bits.

use std::sync::OnceLock;

use crate::Error;
use crate::codec::{DIAGONAL, EARLIER_CLASSES, REPS, Src, State, earlier_class, lit_context};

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
const SET_BITS: u32 = SETS.len().next_power_of_two().trailing_zeros();

const SCALE_BITS: u32 = crate::fse::LOG;
const SCALE: u32 = 1 << SCALE_BITS;
const ESC_FREQ: u16 = 1;

/// Each power of two above 16 is split into `1 << SUB_BITS` codes.
const SUB_BITS: u32 = 1;
const LEN_CODES: usize = 16 + (64 - 4) * (1 << SUB_BITS);
/// Source codes: the four repeats, the diagonal, the last base copy's distance from the
/// cursor again, the last target distance again, then distance codes.
const SRC_REPEAT_DELTA: usize = 5;
const SRC_REPEAT_TARGET: usize = 6;
const SRC_DISTANCES: usize = 7;
const SRC_CODES: usize = SRC_DISTANCES + 3 * LEN_CODES;
const LEN_ESC_BITS: u32 = 8;
const SRC_ESC_BITS: u32 = 9;
const LIT_ESC_BITS: u32 = 8;

/// Code of a length-like value and how many raw bits follow it: exact below 16, then the
/// power of two and the next `SUB_BITS` bits.
#[allow(clippy::cast_possible_truncation)]
fn len_code(v: u64) -> (usize, u32) {
    if v < 16 {
        return (v as usize, 0);
    }
    let b = v.ilog2();
    let sub = ((v >> (b - SUB_BITS)) & ((1 << SUB_BITS) - 1)) as usize;
    (16 + ((b as usize - 4) << SUB_BITS) + sub, b - SUB_BITS)
}

/// The value with code `code` whose raw bits are `extra`.
fn len_value(code: usize, extra: u64) -> u64 {
    if code < 16 {
        return code as u64;
    }
    let b = ((code - 16) >> SUB_BITS) + 4;
    let sub = ((code - 16) & ((1 << SUB_BITS) - 1)) as u64;
    (1 << b) | (sub << (b - SUB_BITS as usize)) | extra
}

fn extra_bits(code: usize) -> u32 {
    if code < 16 {
        0
    } else {
        u32::try_from(((code - 16) >> SUB_BITS) + 4).unwrap_or(0) - SUB_BITS
    }
}

/// Kind of the copy `src` is, as the contexts after it see it (see [`State::kind`]).
const fn kind_of(src: Src) -> usize {
    match src {
        Src::Rep(0) => 1,
        Src::Rep(DIAGONAL) => 3,
        Src::Rep(_) => 2,
        Src::Base(_) => 4,
        Src::Target(_) => 5,
    }
}

/// One context's static distribution: a tANS table over the alphabet plus an escape.
struct Table {
    fse: crate::fse::Table,
    escape: usize,
}

/// Frequencies of a trained table over `alphabet` symbols plus the escape.
#[allow(clippy::cast_possible_truncation)]
fn trained_freq(trained: &[(u16, u16)], alphabet: usize) -> Vec<u16> {
    let mut freq = vec![0u16; alphabet + 1];
    if trained.is_empty() {
        freq[alphabet] = SCALE as u16;
    } else {
        for &(symbol, f) in trained {
            freq[usize::from(symbol)] = f;
        }
        freq[alphabet] = ESC_FREQ;
    }
    freq
}

impl Table {
    fn new(trained: &[(u16, u16)], alphabet: usize) -> Self {
        Self {
            fse: crate::fse::Table::new(&trained_freq(trained, alphabet)),
            escape: alphabet,
        }
    }

    fn freq(&self, symbol: usize) -> u16 {
        self.fse.freq(symbol)
    }
}

struct Tables {
    literal_context: &'static [u8; LIT_CONTEXT_VALUES],
    runs: Vec<Table>,
    sources: Vec<Table>,
    lengths: Vec<Table>,
    literals: Vec<Table>,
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
    let trained = &SETS[set];
    TABLES[set].get_or_init(|| Tables {
        literal_context: &trained.literal_context,
        runs: trained
            .runs
            .iter()
            .map(|t| Table::new(t, LEN_CODES))
            .collect(),
        sources: trained
            .sources
            .iter()
            .map(|t| Table::new(t, SRC_CODES))
            .collect(),
        lengths: trained
            .lengths
            .iter()
            .map(|t| Table::new(t, LEN_CODES))
            .collect(),
        literals: trained
            .literals
            .iter()
            .map(|t| Table::new(t, 256))
            .collect(),
    })
}

/// Symbol groups; each may replace its static tables with one table fitted to the delta.
const GROUPS: usize = 4;
const RUNS_GROUP: usize = 0;
const SOURCES_GROUP: usize = 1;
const LENGTHS_GROUP: usize = 2;
const LITERALS_GROUP: usize = 3;
const ALPHABETS: [usize; GROUPS] = [LEN_CODES, SRC_CODES, LEN_CODES, 256];
const ESCAPE_BITS: [u32; GROUPS] = [LEN_ESC_BITS, SRC_ESC_BITS, LEN_ESC_BITS, LIT_ESC_BITS];

/// A symbol or raw bits, before tables are chosen.
#[derive(Clone, Copy)]
enum Item {
    Symbol { group: u8, ctx: u16, symbol: u16 },
    Bits(u64, u32),
}

fn static_table(t: &Tables, group: usize, ctx: usize) -> &Table {
    match group {
        RUNS_GROUP => &t.runs[ctx],
        SOURCES_GROUP => &t.sources[ctx],
        LENGTHS_GROUP => &t.lengths[ctx],
        _ => &t.literals[ctx],
    }
}

/// Collects symbols and raw bits in decoding order.
struct Writer {
    items: Vec<Item>,
}

impl Writer {
    fn put_bits(&mut self, value: u64, count: u32) {
        if count > 0 {
            self.items.push(Item::Bits(value & mask(count), count));
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    fn symbol(&mut self, group: usize, ctx: usize, symbol: usize) {
        self.items.push(Item::Symbol {
            group: group as u8,
            ctx: ctx as u16,
            symbol: symbol as u16,
        });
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
fn normalize(counts: &[u32]) -> Vec<u16> {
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
        let mut order: Vec<usize> = (0..freq.len()).filter(|&i| counts[i] > 0).collect();
        order.sort_by_key(|&i| std::cmp::Reverse(scaled(counts[i]) % total));
        for &i in order.iter().cycle().take(left) {
            freq[i] += 1;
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
fn put_number(items: &mut Vec<Item>, mut value: u64) {
    loop {
        let more = value >= 0x80;
        items.push(Item::Bits((value & 0x7f) | (u64::from(more) << 7), 8));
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

/// `log2` of every frequency up to the scale.
fn log2_of() -> &'static [f64] {
    static LOG2: OnceLock<Vec<f64>> = OnceLock::new();
    LOG2.get_or_init(|| (0..=SCALE).map(|f| f64::from(f).log2()).collect())
}

/// Contexts per group.
const CONTEXTS: [usize; GROUPS] = [6, 7, 6, LITERAL_CONTEXTS];

/// Tables a delta brings for itself: one for a whole group, or some for single contexts.
#[derive(Default)]
struct Fitted {
    single: [Option<Table>; GROUPS],
    per_context: [Vec<Option<Table>>; GROUPS],
}

impl Fitted {
    fn table<'t>(&'t self, t: &'t Tables, group: usize, ctx: usize) -> &'t Table {
        self.single[group]
            .as_ref()
            .or_else(|| self.per_context[group].get(ctx).and_then(Option::as_ref))
            .unwrap_or_else(|| static_table(t, group, ctx))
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
        sum += f64::from(c) * f64::from(c).log2();
    }
    if n == 0 {
        return 0;
    }
    let entropy = n as f64 * (n as f64).log2() - sum;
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

const GROUP_STATIC: u64 = 0;
const GROUP_SINGLE: u64 = 1;
const GROUP_PER_CONTEXT: u64 = 2;

/// The static table set under which `items` cost least, and the symbols per group.
fn choose_set(items: &[Item]) -> (usize, [u64; GROUPS]) {
    let prices = all_prices();
    let mut cost = [0u64; SETS.len()];
    let mut used = [0u64; GROUPS];
    for item in items {
        if let Item::Symbol { group, ctx, symbol } = *item {
            let (g, c, s) = (usize::from(group), usize::from(ctx), usize::from(symbol));
            used[g] += 1;
            for (total, p) in cost.iter_mut().zip(prices) {
                *total += u64::from(p.symbol(g, c, s));
            }
        }
    }
    let set = (0..SETS.len()).min_by_key(|&k| (cost[k], k)).unwrap_or(0);
    (set, used)
}

/// Codes the collected items, fitting tables to the delta where that is smaller.
fn finish(items: &[Item], out: &mut Vec<u8>) {
    let (set, used) = choose_set(items);
    let static_tables = set_tables(set);
    let static_prices = &all_prices()[set];
    // Only groups with enough symbols may get tables of their own.
    let fits = used.map(|n| n >= FIT_MIN_GROUP);
    let mut counts: Vec<Vec<Vec<u32>>> = (0..GROUPS)
        .map(|g| vec![vec![0; ALPHABETS[g]]; if fits[g] { CONTEXTS[g] } else { 0 }])
        .collect();
    let mut static_cost: Vec<Vec<u64>> = CONTEXTS.iter().map(|&n| vec![0; n]).collect();
    if fits.contains(&true) {
        for item in items {
            if let Item::Symbol { group, ctx, symbol } = *item {
                let (g, c, s) = (usize::from(group), usize::from(ctx), usize::from(symbol));
                if fits[g] {
                    let cost = u64::from(static_prices.symbol(g, c, s));
                    let c = static_tables.context(g, c);
                    counts[g][c][s] += 1;
                    static_cost[g][c] += cost;
                }
            }
        }
    }
    let flag = 1u64 << crate::rc::PRICE_FRAC;
    let mut modes = [GROUP_STATIC; GROUPS];
    let mut descriptions = Vec::new();
    let mut fitted = Fitted::default();
    for g in (0..GROUPS).filter(|&g| fits[g]) {
        let whole_static: u64 = static_cost[g].iter().sum();
        let mut merged = vec![0u32; ALPHABETS[g]];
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
            fitted.single[g] = Some(table_from(&single_freq, ALPHABETS[g]));
        } else if per_cost < whole_static {
            modes[g] = GROUP_PER_CONTEXT;
            fitted.per_context[g] = per
                .iter()
                .map(|f| {
                    descriptions.push(Item::Bits(u64::from(f.is_some()), 1));
                    f.as_ref().map(|(freq, _)| {
                        describe(freq, &mut descriptions);
                        table_from(freq, ALPHABETS[g])
                    })
                })
                .collect();
        }
    }
    let mut header = Vec::with_capacity(2 + GROUPS);
    header.push(Item::Bits(set as u64, SET_BITS));
    let any = modes.iter().any(|&m| m != GROUP_STATIC);
    header.push(Item::Bits(u64::from(any), 1));
    if any {
        header.extend(modes.iter().map(|&m| Item::Bits(m, 2)));
        header.extend(descriptions);
    }
    write(&header, items, static_tables, &fitted, out);
}

/// Codes `header` and `items` with the static tables `t` where `fitted` brings none.
fn write(header: &[Item], items: &[Item], t: &Tables, fitted: &Fitted, out: &mut Vec<u8>) {
    let runs: [&Table; CONTEXTS[RUNS_GROUP]] =
        std::array::from_fn(|ctx| fitted.table(t, RUNS_GROUP, ctx));
    let sources: [&Table; CONTEXTS[SOURCES_GROUP]] =
        std::array::from_fn(|ctx| fitted.table(t, SOURCES_GROUP, ctx));
    let lengths: [&Table; CONTEXTS[LENGTHS_GROUP]] =
        std::array::from_fn(|ctx| fitted.table(t, LENGTHS_GROUP, ctx));
    let literals: [&Table; CONTEXTS[LITERALS_GROUP]] =
        std::array::from_fn(|ctx| fitted.table(t, LITERALS_GROUP, ctx));
    let mut enc = crate::fse::Encoder::new();
    for item in items.iter().rev().chain(header.iter().rev()) {
        match *item {
            Item::Bits(value, count) => enc.bits(value, count),
            Item::Symbol { group, ctx, symbol } => {
                let g = usize::from(group);
                let table = match g {
                    RUNS_GROUP => runs[usize::from(ctx)],
                    SOURCES_GROUP => sources[usize::from(ctx)],
                    LENGTHS_GROUP => lengths[usize::from(ctx)],
                    _ => literals[usize::from(t.literal_context[usize::from(ctx)])],
                };
                if table.freq(usize::from(symbol)) == 0 {
                    enc.bits(u64::from(symbol), ESCAPE_BITS[g]);
                    #[allow(clippy::cast_possible_truncation)]
                    enc.symbol(&table.fse, table.escape as u16);
                } else {
                    enc.symbol(&table.fse, symbol);
                }
            }
        }
    }
    enc.finish(out);
}

/// Groups with fewer symbols always use the static tables.
const FIT_MIN_SYMBOLS: u64 = 32;
/// Groups with fewer symbols in all are not worth describing a table for.
const FIT_MIN_GROUP: u64 = 256;

/// Codes recorded operations (literal runs as `None`) in the fast layout.
pub(crate) fn encode(new: &[u8], ops: &[(Option<Src>, usize)], cursor: usize) -> Vec<u8> {
    let mut w = Writer {
        items: Vec::with_capacity(ops.len() * 5),
    };
    let mut st = State::at(cursor);
    let mut i = 0;
    let mut k = 0;
    while k < ops.len() || i < new.len() {
        let mut run = 0;
        while let Some(&(None, len)) = ops.get(k) {
            run += len;
            k += 1;
        }
        w.length(RUNS_GROUP, st.kind(), run as u64);
        for p in i..i + run {
            w.symbol(
                LITERALS_GROUP,
                usize::from(lit_context(new, p)),
                usize::from(new[p]),
            );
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
        let (code, value) = source_code(&st, src);
        w.symbol(SOURCES_GROUP, ctx, code);
        if code >= SRC_DISTANCES {
            w.put_bits(value, len_code(value).1);
        }
        w.length(LENGTHS_GROUP, kind_of(src), len as u64 - 1);
        st.apply(src, len);
        i += len;
    }
    let mut out = Vec::with_capacity(16 + w.items.len());
    finish(&w.items, &mut out);
    out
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

/// Exact static prices, in `1 / 2^PRICE_FRAC` bits, for parsing towards the fast layout.
pub(crate) struct Prices {
    literal_context: &'static [u8; LIT_CONTEXT_VALUES],
    runs: Vec<Vec<u32>>,
    sources: Vec<Vec<u32>>,
    lengths: Vec<Vec<u32>>,
    literals: Vec<Vec<u32>>,
}

/// Price of each symbol of a trained table, escaped ones including their raw bits.
fn symbol_prices(trained: &[(u16, u16)], alphabet: usize, escape_bits: u32) -> Vec<u32> {
    let frac = crate::rc::PRICE_FRAC;
    let cost = |f: u16| -> u32 {
        let bits = f64::from(SCALE_BITS) - f64::from(f).log2();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let scaled = (bits * f64::from(1u32 << frac)).round() as u32;
        scaled
    };
    let freq = trained_freq(trained, alphabet);
    let escape = cost(freq[alphabet]) + (escape_bits << frac);
    freq[..alphabet]
        .iter()
        .map(|&f| if f == 0 { escape } else { cost(f) })
        .collect()
}

fn all_prices() -> &'static [Prices] {
    static PRICES: OnceLock<Vec<Prices>> = OnceLock::new();
    PRICES.get_or_init(|| {
        let group = |tables: &[&[(u16, u16)]], alphabet: usize, escape_bits: u32| {
            tables
                .iter()
                .map(|t| symbol_prices(t, alphabet, escape_bits))
                .collect()
        };
        SETS.iter()
            .map(|t| Prices {
                literal_context: &t.literal_context,
                runs: group(t.runs, LEN_CODES, LEN_ESC_BITS),
                sources: group(t.sources, SRC_CODES, SRC_ESC_BITS),
                lengths: group(t.lengths, LEN_CODES, LEN_ESC_BITS),
                literals: group(t.literals, 256, LIT_ESC_BITS),
            })
            .collect()
    })
}

/// Prices the parser plans with: the first table set's.
pub(crate) fn prices() -> &'static Prices {
    &all_prices()[0]
}

impl Prices {
    /// Static price of `symbol` in context `ctx` of `group` (for literals, the byte before),
    /// escape bits included.
    fn symbol(&self, group: usize, ctx: usize, symbol: usize) -> u32 {
        let table = match group {
            RUNS_GROUP => &self.runs[ctx],
            SOURCES_GROUP => &self.sources[ctx],
            LENGTHS_GROUP => &self.lengths[ctx],
            _ => &self.literals[usize::from(self.literal_context[ctx])],
        };
        table[symbol]
    }

    fn value(table: &[u32], value: u64) -> u32 {
        let (code, extra) = len_code(value);
        table[code] + (extra << crate::rc::PRICE_FRAC)
    }

    /// A literal `byte` following `before`.
    #[inline]
    pub(crate) fn literal(&self, ctx: u16, byte: u8) -> u32 {
        self.literals[usize::from(self.literal_context[usize::from(ctx)])][usize::from(byte)]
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
        run + self.sources[ctx][code] + (extra << crate::rc::PRICE_FRAC)
    }

    /// Length prices for copies from `src`, for [`Prices::length_in`].
    #[inline]
    pub(crate) fn lengths_for(&self, src: Src) -> &[u32] {
        &self.lengths[kind_of(src)]
    }

    /// The length of a copy whose length prices are `table`.
    #[inline]
    pub(crate) fn length_in(table: &[u32], len: usize) -> u32 {
        Self::value(table, len as u64 - 1)
    }
}

/// Reads which tables the delta brings for itself, and those tables.
fn read_tables(r: &mut crate::fse::Reader<'_>) -> Result<Fitted, Error> {
    let mut fitted = Fitted::default();
    if r.bits(1) == 0 {
        return Ok(fitted);
    }
    let mut modes = [0u64; GROUPS];
    for mode in &mut modes {
        *mode = r.bits(2);
    }
    for (g, &mode) in modes.iter().enumerate() {
        match mode {
            GROUP_STATIC => {}
            GROUP_SINGLE => fitted.single[g] = Some(read_table(r, ALPHABETS[g])?),
            GROUP_PER_CONTEXT => {
                let mut tables = Vec::with_capacity(CONTEXTS[g]);
                for _ in 0..CONTEXTS[g] {
                    tables.push(if r.bits(1) == 1 {
                        Some(read_table(r, ALPHABETS[g])?)
                    } else {
                        None
                    });
                }
                fitted.per_context[g] = tables;
            }
            _ => return Err(Error::Corrupt),
        }
    }
    Ok(fitted)
}

fn read_number(r: &mut crate::fse::Reader<'_>) -> Result<usize, Error> {
    let mut value = 0u64;
    for shift in (0..63).step_by(7) {
        let byte = r.bits(8);
        value |= (byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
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
    let mut freq = vec![0u16; alphabet + 1];
    let mut next = 0;
    let mut sum = 0usize;
    for _ in 0..entries {
        let symbol = next + read_number(r)?;
        let f = read_number(r)? + 1;
        if symbol >= alphabet || f > SCALE as usize {
            return Err(Error::Corrupt);
        }
        freq[symbol] = f as u16;
        sum += f;
        next = symbol + 1;
    }
    if sum != SCALE as usize || r.overrun() {
        return Err(Error::Corrupt);
    }
    Ok(Table {
        fse: crate::fse::Table::for_decoding(&freq),
        escape: alphabet,
    })
}

/// A table's decoding states and its escape symbol.
type Decoding<'t> = (&'t [u32; crate::fse::SIZE], usize);

fn decoding(table: &Table) -> Result<Decoding<'_>, Error> {
    Ok((table.fse.states().ok_or(Error::Corrupt)?, table.escape))
}

/// A symbol, or the raw value that follows its escape.
#[inline(always)]
fn escaped(r: &mut crate::fse::Reader<'_>, (states, escape): Decoding<'_>, bits: u32) -> usize {
    let s = r.symbol_in(states);
    if s == escape {
        #[allow(clippy::cast_possible_truncation)]
        let raw = r.bits(bits) as usize;
        raw
    } else {
        s
    }
}

/// A length-like value: its code, then the code's raw bits.
#[inline(always)]
fn read_length(r: &mut crate::fse::Reader<'_>, table: Decoding<'_>) -> Result<u64, Error> {
    let code = escaped(r, table, LEN_ESC_BITS);
    if code >= LEN_CODES {
        return Err(Error::Corrupt);
    }
    Ok(len_value(code, r.bits_long(extra_bits(code))))
}

/// A copy's source, from its code and raw bits.
#[inline(always)]
fn read_source(
    r: &mut crate::fse::Reader<'_>,
    table: Decoding<'_>,
    st: &State,
) -> Result<Src, Error> {
    let code = escaped(r, table, SRC_ESC_BITS);
    Ok(match code {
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
            let value = len_value(lc, r.bits_long(extra_bits(lc))) + 1;
            let value = usize::try_from(value).map_err(|_| Error::Corrupt)?;
            match group {
                0 => Src::Base(st.reps[0].checked_add(value).ok_or(Error::Corrupt)?),
                1 => Src::Base(st.reps[0].checked_sub(value).ok_or(Error::Corrupt)?),
                _ => Src::Target(value),
            }
        }
        _ => return Err(Error::Corrupt),
    })
}

/// `f` of every index of an array, or its first error.
fn try_array<T: Copy, const N: usize>(
    f: impl Fn(usize) -> Result<T, Error>,
) -> Result<[T; N], Error> {
    let mut out = [f(0)?; N];
    for (k, slot) in out.iter_mut().enumerate().skip(1) {
        *slot = f(k)?;
    }
    Ok(out)
}

/// The literal decoding states of every literal context value, so that the next table is
/// one load from the byte just decoded.
fn literal_states<'t>(
    t: &Tables,
    table: impl Fn(usize) -> Result<Decoding<'t>, Error>,
) -> Result<Vec<&'t [u32; crate::fse::SIZE]>, Error> {
    let by_context: [Decoding<'t>; CONTEXTS[LITERALS_GROUP]] = try_array(table)?;
    Ok(t.literal_context
        .iter()
        .map(|&c| by_context[usize::from(c)].0)
        .collect())
}

/// [`literal_states`] of the static tables of set `set`, built once.
fn static_literals(set: usize) -> Result<&'static [&'static [u32; crate::fse::SIZE]], Error> {
    static STATES: [OnceLock<Vec<&'static [u32; crate::fse::SIZE]>>; SETS.len()] =
        [const { OnceLock::new() }; SETS.len()];
    let t = set_tables(set);
    if let Some(states) = STATES[set].get() {
        return Ok(states);
    }
    let states = literal_states(t, |ctx| decoding(&t.literals[ctx]))?;
    Ok(STATES[set].get_or_init(|| states))
}

/// Decodes literals into `out`, each in the context of the two bytes before it, the first
/// one's being `before` and `earlier`. A function of its own, so that the decoder's state
/// stays in registers.
#[inline(never)]
fn decode_literals(
    r: &mut crate::fse::Reader<'_>,
    literals: &[&[u32; crate::fse::SIZE]],
    out: &mut [u8],
    mut before: u8,
    mut earlier: u8,
) {
    for slot in out {
        let states = literals[usize::from(earlier_class(earlier) << 8 | u16::from(before))];
        let symbol = r.symbol_in(states);
        #[allow(clippy::cast_possible_truncation)]
        let byte = if symbol < 256 {
            symbol as u8
        } else {
            r.bits(LIT_ESC_BITS) as u8
        };
        *slot = byte;
        earlier = before;
        before = byte;
    }
}

/// Decodes a delta written by [`encode`].
pub(crate) fn decode(
    base: &[u8],
    data: &[u8],
    new_len: usize,
    cursor: usize,
) -> Result<Vec<u8>, Error> {
    if new_len == 0 {
        return Ok(Vec::new());
    }
    let mut r = crate::fse::Reader::new(data)?;
    let set = usize::try_from(r.bits(SET_BITS)).map_err(|_| Error::Corrupt)?;
    if set >= SETS.len() {
        return Err(Error::Corrupt);
    }
    let t = set_tables(set);
    let fitted = read_tables(&mut r)?;
    let group = |g: usize, ctx: usize| decoding(fitted.table(t, g, ctx));
    let runs: [Decoding<'_>; CONTEXTS[RUNS_GROUP]] = try_array(|ctx| group(RUNS_GROUP, ctx))?;
    let sources: [Decoding<'_>; CONTEXTS[SOURCES_GROUP]] =
        try_array(|ctx| group(SOURCES_GROUP, ctx))?;
    let lengths: [Decoding<'_>; CONTEXTS[LENGTHS_GROUP]] =
        try_array(|ctx| group(LENGTHS_GROUP, ctx))?;
    let own_literals;
    let literals: &[&[u32; crate::fse::SIZE]] = if fitted.single[LITERALS_GROUP].is_none()
        && fitted.per_context[LITERALS_GROUP].is_empty()
    {
        static_literals(set)?
    } else {
        own_literals = literal_states(t, |ctx| group(LITERALS_GROUP, ctx))?;
        &own_literals
    };
    let mut out = Vec::with_capacity(
        new_len.min(
            base.len()
                .saturating_add(data.len() << 6)
                .saturating_add(1 << 16),
        ),
    );
    let mut st = State::at(cursor);
    while out.len() < new_len {
        if r.overrun() {
            return Err(Error::Truncated);
        }
        let run =
            usize::try_from(read_length(&mut r, runs[st.kind()])?).map_err(|_| Error::Corrupt)?;
        if run > new_len - out.len() {
            return Err(Error::Corrupt);
        }
        if run > 0 {
            let at = out.len();
            let before = if at == 0 { 0 } else { out[at - 1] };
            let earlier = if at < 2 { 0 } else { out[at - 2] };
            out.resize(at + run, 0);
            decode_literals(&mut r, literals, &mut out[at..], before, earlier);
            st.push_literals(run);
        }
        if out.len() == new_len {
            break;
        }
        let ctx = if run > 0 { 0 } else { 1 + st.kind() };
        let src = read_source(&mut r, sources[ctx], &st)?;
        let len = read_length(&mut r, lengths[kind_of(src)])?.saturating_add(1);
        let len = usize::try_from(len).map_err(|_| Error::Corrupt)?;
        if len > new_len - out.len() {
            return Err(Error::Corrupt);
        }
        crate::codec::copy_into(&mut out, base, &st, src, len)?;
        st.apply(src, len);
    }
    if r.overrun() {
        return Err(Error::Truncated);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn tables_cover_the_scale() {
        for t in (0..SETS.len()).map(set_tables) {
            for table in t
                .runs
                .iter()
                .chain(&t.sources)
                .chain(&t.lengths)
                .chain(&t.literals)
            {
                let total: u32 = (0..=table.escape).map(|s| u32::from(table.freq(s))).sum();
                assert_eq!(total, SCALE);
            }
        }
    }
}
