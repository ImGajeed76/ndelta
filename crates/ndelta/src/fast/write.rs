//! Writing the fast layout: operations turned into symbols, the tables fitted to them or the
//! trained ones, and the rANS stream.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// Collects symbols and raw bits in decoding order.
pub(super) struct Writer {
    pub(super) items: Vec<Item>,
    /// Whether the items have dictionary words.
    pub(super) words: bool,
}

impl Writer {
    fn put_bits(&mut self, value: u64, count: u32) {
        if count > 0 {
            push_bits(&mut self.items, value & mask(count), count);
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    #[allow(clippy::disallowed_methods)] // encoder: the items of one stream, at most 48 bytes a byte (`crate::stream_held`)
    fn symbol(&mut self, group: usize, ctx: usize, symbol: usize) {
        self.items.push(Item::symbol(group as u8, ctx as u16, symbol as u16));
    }

    fn length(&mut self, group: usize, ctx: usize, value: u64) {
        let (code, extra) = len_code(value);
        self.symbol(group, ctx, code);
        self.put_bits(value, extra);
    }
}

pub(super) fn mask(count: u32) -> u64 {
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
#[allow(clippy::disallowed_methods)] // encoder: the items of one stream, at most 48 bytes a byte (`crate::stream_held`)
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
pub(super) struct Fitted {
    pub(super) single: [Option<Table>; GROUPS],
    pub(super) per_context: [Vec<Option<Table>>; GROUPS],
}

impl Fitted {
    /// How many tables it holds.
    pub(super) fn count(&self) -> usize {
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
#[allow(clippy::disallowed_methods)] // a table of the alphabet: at most 256 symbols and a set's words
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

#[allow(clippy::disallowed_methods)] // constant tables: one a group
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

pub(super) const GROUP_STATIC: u64 = 0;
pub(super) const GROUP_SINGLE: u64 = 1;
pub(super) const GROUP_PER_CONTEXT: u64 = 2;
/// The mode value that says the delta has dictionary words: as the literal group's, the
/// group's own mode follows; as the runs' group's, every table is static and no other modes
/// follow.
pub(super) const GROUP_WORDS: u64 = 3;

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
pub(super) fn finish(items: &[Vec<Item>], out: &mut Vec<u8>, words: bool, threads: usize) -> TableWork {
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
#[allow(clippy::disallowed_methods)] // encoder: the items of one stream, at most 48 bytes a byte (`crate::stream_held`), and the coded bytes, fewer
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
#[allow(clippy::disallowed_methods)] // a header: a few items a group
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
pub(super) fn field_context_in(g: usize, ctx: usize, gaps: bool) -> bool {
    g != 0 || (ctx >= crate::fast_approx::CANDIDATE_FIELD_CONTEXTS) == gaps
}

/// The repeats value of an approximate layout whose fields are placed by gaps.
pub(super) const GAPS_MARK: usize = crate::fast_approx::REPEATS + 1;

/// The table set value that marks the approximate layout (then the real set follows).
pub(crate) const APPROX_SET: usize = 3;

/// Field groups of the approximate layout, after the four groups of operations; always
/// fitted per context.
pub(super) const FIELD_GROUP: usize = GROUPS;
/// Field groups: field kinds, list indexes, byte differences, and (where fields are placed
/// by gaps) gaps.
pub(super) const FIELD_GROUPS: usize = 4;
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
#[allow(clippy::disallowed_methods)] // encoder: the items of one stream, at most 48 bytes a byte (`crate::stream_held`)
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
    #[cfg(ndelta_research)]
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
pub(super) const FIT_MIN_GROUP: u64 = 256;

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
#[allow(clippy::disallowed_methods)] // encoder: the items of one stream, at most 48 bytes a byte (`crate::stream_held`)
pub(super) fn encode_with(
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
    #[cfg(ndelta_research)]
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
#[cfg(ndelta_research)]
#[allow(clippy::disallowed_methods)] // research builds only: one count a context (2^16 at most)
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
#[allow(clippy::disallowed_methods)] // encoder: the items of one stream, at most 48 bytes a byte (`crate::stream_held`)
pub(super) fn encode_approx_in(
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
#[allow(clippy::disallowed_methods)] // encoder: the items of one stream, at most 48 bytes a byte (`crate::stream_held`)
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
#[allow(clippy::disallowed_methods)] // encoder: the items of one stream, at most 48 bytes a byte (`crate::stream_held`)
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
#[allow(clippy::disallowed_methods)] // encoder: one start a chunk: `chunks`, a few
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
#[allow(clippy::disallowed_methods)] // encoder: the items of one stream, at most 48 bytes a byte (`crate::stream_held`)
pub(super) fn write_ops(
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
pub(super) fn source_code(st: &State, src: Src) -> (usize, u64) {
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
