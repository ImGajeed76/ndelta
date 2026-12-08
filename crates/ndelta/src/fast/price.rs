//! What the fast layout's symbols cost, for the parser ([`Prices`]).
#![allow(clippy::disallowed_methods)] // C21 roll-out: this module's growth is not yet through crate::grow

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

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

pub(super) fn all_prices() -> &'static [Prices; SETS.len()] {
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
pub(super) fn word_price(set: usize, ctx: usize, form: usize) -> u32 {
    FREQ_PRICE[usize::from(crate::fast_words::WORDS[set][ctx][form])]
}

fn rank_price(rank: u32) -> u32 {
    let (code, extra) = len_code(u64::from(rank));
    FREQ_PRICE[usize::from(crate::fast_words::RANKS[code].1)] + (extra << crate::rc::PRICE_FRAC)
}

pub(super) fn word_prices_of(set: usize) -> &'static WordPrices {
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
    pub(super) fn symbol(&self, ctx: usize, symbol: usize) -> u32 {
        u32::from(self.literals[usize::from(self.literal_context[ctx])][symbol])
    }
}

impl Prices {
    /// Static price of `symbol` in context `ctx` of `group` (for literals, the byte before),
    /// escape bits included.
    pub(super) fn symbol(&self, group: usize, ctx: usize, symbol: usize) -> u32 {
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
