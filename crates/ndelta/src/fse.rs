//! Table-based ANS (tANS, as in Yann Collet's FSE) over static distributions.
//!
//! All tables share one state space of `1 << LOG` states, so a single state can code
//! symbols from different tables in any agreed order, and raw bits can sit between them in
//! the same bitstream. The encoder runs backwards over the symbols and writes bits forwards;
//! the decoder reads the bits backwards, from a marker bit at the end, so it sees symbols
//! in their original order. The final state costs only `LOG` bits.

use crate::prelude::*;

use crate::Error;
use core::sync::atomic::{AtomicU16, AtomicU32, Ordering};

pub(crate) const LOG: u32 = 10;
pub(crate) const SIZE: usize = 1 << LOG;

/// States of every prefix of 16 spread positions, without pointers into the table.
static PREFIX_STATES: [[u64; SIZE / 64]; SIZE / 16 + 1] = {
    let mut prefixes = [[0; SIZE / 64]; SIZE / 16 + 1];
    let mut c = 0;
    while c < SIZE {
        let mut set = prefixes[c / 16];
        let end = c + 16;
        while c < end {
            let u = (c * STEP) & (SIZE - 1);
            set[u / 64] |= 1 << (u % 64);
            c += 1;
        }
        prefixes[c / 16] = set;
    }
    prefixes
};

#[inline(always)]
fn transition_states(first: usize, f: usize) -> [u64; SIZE / 64] {
    let end = first + f;
    let mut set = [0; SIZE / 64];
    if f >= 64 {
        for (i, word) in set.iter_mut().enumerate() {
            *word = PREFIX_STATES[end / 16][i] ^ PREFIX_STATES[first / 16][i];
        }
        for c in (first / 16 * 16..first).chain(end / 16 * 16..end) {
            let u = (c * STEP) & (SIZE - 1);
            set[u / 64] ^= 1 << (u % 64);
        }
    } else {
        for c in first..end {
            let u = (c * STEP) & (SIZE - 1);
            set[u / 64] |= 1 << (u % 64);
        }
    }
    set
}

/// One static distribution, ready for coding.
#[derive(Debug)]
pub(crate) struct Table {
    /// Per state: symbol (bits 0..16), bits to read (16..20), next state base (20..32).
    decode: Vec<u32>,
    /// Per symbol: `(delta_bits, delta_state)` as in FSE; frequency 0 symbols cannot be coded.
    encode: Vec<(u32, i32)>,
    freq: Vec<u16>,
    /// Encoder state transitions, indexed by `(state >> bits) + delta_state`.
    next: Vec<u16>,
    /// The same, for tables made by [`Table::for_static_encoding`]: each symbol's own
    /// transitions are filled when it is first coded, with its entry in `coding` (0 until then;
    /// see [`packed`]), from where its states start in `start`.
    lazy: Vec<AtomicU16>,
    coding: Vec<AtomicU32>,
    start: Vec<u16>,
    /// A decoding table's frequencies `(symbol, frequency)`, the last apart (see [`index`]),
    /// and their [`Index`]: its states are built when first asked for, and until then single
    /// entries can be computed without them ([`Table::entry`]).
    pairs: Vec<(u16, u16)>,
    last: (u16, u16),
    index: Index,
    built: Built,
}

impl Table {
    /// Builds a table from frequencies that sum to `1 << LOG`, for coding and decoding (tests:
    /// the coders build one direction each).
    #[cfg(test)]
    pub(crate) fn new(freq: &[u16]) -> Self {
        let spread = spread(freq);
        let mut table = Self::encoder(freq, &spread[..]);
        table.decode = decode_states(freq, &spread);
        table
    }

    /// A table that can only code.
    pub(crate) fn for_encoding(freq: &[u16]) -> Self {
        Self::encoder(freq, &spread(freq)[..])
    }

    /// [`Table::for_encoding`] for a table kept for the whole process, of which a delta codes
    /// a few symbols: each symbol's entry and transitions are made when it is first coded
    /// (light text deltas used 19-55 static tables, and building them took a tenth of the
    /// encode).
    pub(crate) fn for_static_encoding(freq: &[u16]) -> Self {
        let mut at = 0u16;
        let start = freq
            .iter()
            .map(|&f| {
                let s = at;
                at = at.wrapping_add(f);
                s
            })
            .collect();
        Self {
            freq: freq.to_vec(),
            start,
            lazy: (0..SIZE).map(|_| AtomicU16::new(0)).collect(),
            coding: freq.iter().map(|_| AtomicU32::new(0)).collect(),
            ..Self::empty()
        }
    }

    fn empty() -> Self {
        Self {
            decode: Vec::new(),
            encode: Vec::new(),
            freq: Vec::new(),
            next: Vec::new(),
            lazy: Vec::new(),
            coding: Vec::new(),
            start: Vec::new(),
            pairs: Vec::new(),
            last: (0, 0),
            index: [(0, 0); BUCKETS],
            built: Built(crate::sync::Once::new()),
        }
    }

    /// The coding entry of `symbol`, of a lazy table made with its transitions if it is the
    /// symbol's first.
    #[inline]
    fn coding_entry(&self, symbol: u16) -> (u32, i32) {
        let symbol = usize::from(symbol);
        if self.lazy.is_empty() {
            return self.encode[symbol];
        }
        let mut packed = self.coding[symbol].load(Ordering::Acquire);
        if packed == 0 {
            packed = self.make_transitions(symbol);
        }
        unpacked(packed)
    }

    /// The state after transition `index`.
    #[inline]
    fn next_state(&self, index: usize) -> u32 {
        if self.lazy.is_empty() {
            return u32::from(self.next[index]);
        }
        u32::from(self.lazy[index].load(Ordering::Relaxed))
    }

    /// Fills the transitions of `symbol` in a lazy table, its states in ascending order as
    /// [`Table::encoder`] finds them going through all of them, and then its entry, which it
    /// returns [`packed`]. Threads that race here store the same values.
    #[cold]
    #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
    fn make_transitions(&self, symbol: usize) -> u32 {
        let f = usize::from(self.freq[symbol]);
        let first = usize::from(self.start[symbol]);
        // Its states as a set, read out in order.
        let set = transition_states(first, f);
        let mut slots = self.lazy[first..first + f].iter();
        for (k, &word) in set.iter().enumerate() {
            let mut bits = word;
            while bits != 0 {
                if let Some(slot) = slots.next() {
                    slot.store((SIZE + 64 * k + bits.trailing_zeros() as usize) as u16, Ordering::Relaxed);
                }
                bits &= bits - 1;
            }
        }
        let packed = packed(entry_of(self.freq[symbol], first as i32));
        self.coding[symbol].store(packed, Ordering::Release);
        packed
    }

    /// A table that can only decode, from its symbols' frequencies `(symbol, frequency)` in
    /// ascending symbol order (none zero; they sum to `SIZE`). It knows no frequencies.
    pub(crate) fn for_decoding_pairs(pairs: &[(u16, u16)]) -> Self {
        #[cfg(ndelta_knobs)]
        crate::tune::work::add("tables", &[("fitted", 1)]);
        let (last, front) = pairs.split_last().map_or(((0, 0), &[][..]), |(l, f)| (*l, f));
        Self {
            pairs: front.to_vec(),
            last,
            index: index(front, last),
            ..Self::empty()
        }
    }

    /// Whether the decoding states are not built yet (and [`Table::entry`] applies).
    pub(crate) fn lazy(&self) -> bool {
        self.decode.is_empty() && self.built.0.get().is_none() && self.last.1 > 0
    }

    /// The decoding entry of `state` of a table made by [`Table::for_decoding_pairs`],
    /// without building its states.
    pub(crate) fn entry(&self, state: usize) -> u32 {
        entry_without_table(&self.pairs[..], self.last, &self.index, state)
    }

    #[allow(clippy::cast_possible_truncation)]
    fn encoder(freq: &[u16], spread: &[u16]) -> Self {
        // Where each symbol's transitions start, then the next one to fill.
        #[allow(clippy::disallowed_methods)] // one a symbol of the alphabet
        let mut fill = vec![0u32; freq.len() + 1];
        for (s, &f) in freq.iter().enumerate() {
            fill[s + 1] = fill[s] + u32::from(f);
        }
        #[allow(clippy::disallowed_methods)] // `SIZE`, a constant
        let mut next = vec![0u16; SIZE];
        for (u, &s) in spread.iter().enumerate() {
            let s = usize::from(s);
            next[fill[s] as usize] = (SIZE + u) as u16;
            fill[s] += 1;
        }
        Self {
            encode: encode_entries(freq),
            freq: freq.to_vec(),
            next,
            ..Self::empty()
        }
    }

    pub(crate) fn freq(&self, symbol: usize) -> u16 {
        self.freq[symbol]
    }

    /// The decoding table, for [`Reader::symbol_in`]; `None` for a table built only for coding.
    pub(crate) fn states(&self) -> Option<&[u32; SIZE]> {
        if let Some(states) = self.decode.first_chunk() {
            return Some(states);
        }
        (self.last.1 > 0).then(|| {
            &**self.built.0.get_or_init(|| {
                #[cfg(ndelta_knobs)]
                crate::tune::work::add("tables", &[("fbuilt", 1)]);
                decoding_states(self.pairs.iter().copied().chain(core::iter::once(self.last)))
            })
        })
    }
}

/// The coding entries `(delta_bits, delta_state)` of each symbol, as in FSE.
fn encode_entries(freq: &[u16]) -> Vec<(u32, i32)> {
    let mut cumul = 0i32;
    freq.iter()
        .map(|&f| {
            let at = cumul;
            cumul += i32::from(f);
            entry_of(f, at)
        })
        .collect()
}

/// The coding entry of a symbol of frequency `f` whose states start at `at`.
#[allow(clippy::cast_possible_truncation)]
const fn entry_of(f: u16, at: i32) -> (u32, i32) {
    match f {
        0 => (0, 0),
        1 => ((LOG << 16) - SIZE as u32, at - 1),
        _ => {
            let max_bits = LOG - (f as u32 - 1).ilog2();
            let min_state_plus = (f as u32) << max_bits;
            ((max_bits << 16).wrapping_sub(min_state_plus), at - f as i32)
        }
    }
}

/// A coding entry of a frequency above 0 in one word that is never 0: `delta_bits` (below
/// `2^20`) in the low 20 bits, `delta_state + SIZE` (below `2 * SIZE`) above.
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss)]
const fn packed((delta_bits, delta_state): (u32, i32)) -> u32 {
    delta_bits | ((delta_state + SIZE as i32) as u32) << 20
}

#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
const fn unpacked(packed: u32) -> (u32, i32) {
    (packed & 0xf_ffff, (packed >> 20) as i32 - SIZE as i32)
}

/// The symbol of each state: symbols in order, each spread over its share of the states.
#[allow(clippy::cast_possible_truncation)]
fn spread(freq: &[u16]) -> Box<[u16; SIZE]> {
    debug_assert_eq!(freq.iter().map(|&f| usize::from(f)).sum::<usize>(), SIZE);
    let mut spread = Box::new([0u16; SIZE]);
    let mut k = 0;
    for (s, &f) in freq.iter().enumerate() {
        for c in k..k + usize::from(f) {
            spread[(c * STEP) & (SIZE - 1)] = s as u16;
        }
        k += usize::from(f);
    }
    spread
}

/// The spreading step's inverse modulo `SIZE`: state `u` holds the symbol at place
/// `u * STEP_INVERSE` of the symbols laid out in order.
const STEP_INVERSE: usize = {
    let mut inv = 1;
    while (inv * STEP) % SIZE != 1 {
        inv += 2;
    }
    inv
};

/// Bits to read (16..20) and next state base (20..32) of a decoding state whose symbol's
/// counter is `x` (below `2 * SIZE`; 0 for 0), as [`decode_states`] computes them.
#[allow(clippy::cast_possible_truncation)]
fn after(x: usize) -> u32 {
    let x = (x & (2 * SIZE - 1)) as u32;
    if x == 0 {
        return 0;
    }
    let bits = LOG - x.ilog2();
    (bits << 16) | ((x << bits).wrapping_sub(SIZE as u32) << 20)
}

/// [`after`] of every counter, built on first use (8 KB a decoder needs only once it builds
/// a table).
#[allow(clippy::cast_possible_truncation)]
fn after_table() -> &'static [u32; 2 * SIZE] {
    static TABLE: crate::sync::Once<Box<[u32; 2 * SIZE]>> = crate::sync::Once::new();
    TABLE.get_or_init(|| {
        let mut t = Box::new([0; 2 * SIZE]);
        // Counters `2^m..2^(m+1)` read `LOG - m` bits.
        for m in 0..=LOG {
            let bits = LOG - m;
            for x in 1u32 << m..2 << m {
                t[x as usize] = (bits << 16) | ((x << bits).wrapping_sub(SIZE as u32) << 20);
            }
        }
        t
    })
}

/// [`decode_states`] without a spread table: the symbols are laid out in order (eight at a
/// time, so that few loops end unpredictably), and state `u` takes the one at place
/// `u * STEP_INVERSE`, which is where [`spread`] put it. Each symbol's counter carries the
/// symbol in its high half, and the rest of the entry comes from [`after_table`]. Same result in
/// about 60% of the time.
#[cfg(test)]
fn decode_states_from(pairs: impl Iterator<Item = (u16, u16)>) -> Vec<u32> {
    let mut out = Box::new([0u32; SIZE]);
    decode_states_into(pairs, &mut out);
    out.to_vec()
}

/// [`decode_states_from`] into `out`, every state written.
#[allow(clippy::cast_possible_truncation)]
fn decode_states_into(pairs: impl Iterator<Item = (u16, u16)>, out: &mut [u32; SIZE]) {
    // Places hold an index into `next`, so that the counters are few and dense.
    let mut places = [0u16; SIZE + 8];
    let mut next = [0u32; SIZE];
    let mut pos = 0usize;
    for (n, (s, f)) in pairs.enumerate() {
        let f = usize::from(f);
        if f == 0 || pos + f > SIZE || n == SIZE {
            debug_assert!(false, "frequencies must be positive and sum to SIZE");
            break;
        }
        let k = n as u16;
        let mut i = 0;
        while i < f {
            places[pos + i..pos + i + 8].fill(k);
            i += 8;
        }
        next[n] = f as u32 | u32::from(s) << 16;
        pos += f;
    }
    debug_assert_eq!(pos, SIZE);
    let after = after_table();
    let mut c = 0usize;
    for slot in out.iter_mut() {
        let k = usize::from(places[c]) & (SIZE - 1);
        c = (c + STEP_INVERSE) & (SIZE - 1);
        let v = next[k];
        next[k] = v + 1;
        *slot = (v >> 16) | after[(v as usize) & (2 * SIZE - 1)];
    }
}

/// The spreading step of [`spread`].
const STEP: usize = (SIZE >> 1) + (SIZE >> 3) + 3;

/// Places `lo..hi` whose state is below `u`.
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss)]
fn states_below(lo: usize, hi: usize, u: usize) -> usize {
    // Sixteen places at a time in 16-bit lanes, each lane's state advancing by its own step.
    const LANES: usize = 16;
    const MASK: i16 = SIZE as i16 - 1;
    let u = u as i16;
    let mut state: [i16; LANES] = core::array::from_fn(|i| (((lo + i) * STEP) & (SIZE - 1)) as i16);
    let advance = ((LANES * STEP) & (SIZE - 1)) as i16;
    let mut count = [0i16; LANES];
    let mut c = lo;
    while c + LANES <= hi {
        for (n, s) in count.iter_mut().zip(&mut state) {
            *n += i16::from(*s < u);
            *s = (*s + advance) & MASK;
        }
        c += LANES;
    }
    let tail = (hi - c) as i16;
    for (i, (n, s)) in count.iter_mut().zip(&state).enumerate() {
        *n += i16::from(*s < u && (i as i16) < tail);
    }
    count.iter().map(|&n| n as usize).sum()
}

/// Places per bucket of an [`Index`].
const BUCKET: usize = SIZE / BUCKETS;
pub(crate) const BUCKETS: usize = 32;

/// Where to start looking for a place's symbol: per bucket of places, the index of the
/// symbol at its first place and that symbol's first place.
pub(crate) type Index = [(u16, u16); BUCKETS];

/// A table's `(symbol, frequency)` pairs as [`index`] and [`entry_without_table`] read them.
pub(crate) trait Pairs {
    fn len(&self) -> usize;
    /// The symbol of pair `i` (below the length).
    fn symbol(&self, i: usize) -> u16;
    /// The frequency of pair `i`, if there is one.
    fn freq(&self, i: usize) -> Option<u16>;
}

impl Pairs for [(u16, u16)] {
    #[inline(always)]
    fn len(&self) -> usize {
        self.len()
    }

    #[inline(always)]
    fn symbol(&self, i: usize) -> u16 {
        self.get(i).map_or(0, |&(s, _)| s)
    }

    #[inline(always)]
    fn freq(&self, i: usize) -> Option<u16> {
        self.get(i).map(|&(_, f)| f)
    }
}

/// The [`Index`] of a table's frequencies: `pairs` as for [`decoding_states`],
/// then `last`.
pub(crate) fn index<P: Pairs + ?Sized>(pairs: &P, last: (u16, u16)) -> Index {
    let mut index = [(0u16, 0u16); BUCKETS];
    index_buckets(pairs, last, (0, 0), 0..BUCKETS, |b, at| index[b] = at);
    index
}

/// Hands `put` the [`Index`] entries of buckets `buckets` (to the last, or until the
/// frequencies end) of `pairs` then `last`, searching from pair `i`, which starts at place
/// `start`, at or before the first bucket's first place.
#[allow(clippy::cast_possible_truncation)]
#[inline(always)]
fn index_buckets<P: Pairs + ?Sized>(
    pairs: &P,
    last: (u16, u16),
    (mut i, mut start): (usize, usize),
    buckets: core::ops::Range<usize>,
    mut put: impl FnMut(usize, (u16, u16)),
) {
    for b in buckets {
        // The symbol whose places cover the bucket's first place.
        while let Some(f) = pairs.freq(i) {
            if start + usize::from(f) > b * BUCKET {
                break;
            }
            start += usize::from(f);
            i += 1;
        }
        if i == pairs.len() && start + usize::from(last.1) <= b * BUCKET {
            // Frequencies that do not cover the place (never for valid tables).
            break;
        }
        put(b, (i as u16, start as u16));
    }
}

/// An [`Index`] of a table that decodes without its states, filled from the first bucket up
/// as far as lookups have needed: a table that decodes a symbol or two (most static tables
/// in a small delta) searches only the frequencies below its places, one that decodes more
/// never searches more than the whole [`index`] would. Threads that race to fill it store the
/// same values.
#[derive(Debug, Default)]
pub(crate) struct LazyIndex {
    /// Per bucket, its entry: pair index, then its first place above 16 bits.
    buckets: [AtomicU32; BUCKETS],
    /// The buckets below this are filled.
    filled: AtomicU32,
}

impl LazyIndex {
    pub(crate) const fn new() -> Self {
        Self { buckets: [const { AtomicU32::new(0) }; BUCKETS], filled: AtomicU32::new(0) }
    }

    /// The decoding entry of state `u` of the table whose frequencies are `pairs` then
    /// `last`, as [`entry_without_table`] finds it.
    #[inline]
    pub(crate) fn entry<P: Pairs + ?Sized>(&self, pairs: &P, last: (u16, u16), u: usize) -> u32 {
        let u = u & (SIZE - 1);
        let place = (u * STEP_INVERSE) & (SIZE - 1);
        let b = place / BUCKET;
        let at = if b < self.filled.load(Ordering::Acquire) as usize {
            self.buckets[b].load(Ordering::Relaxed)
        } else {
            self.fill(pairs, last, b)
        };
        entry_from(pairs, last, (at as usize & 0xFFFF, at as usize >> 16), u, place)
    }

    /// Fills the buckets up to `b` and returns its entry.
    #[cold]
    #[inline(never)]
    #[allow(clippy::cast_possible_truncation)]
    fn fill<P: Pairs + ?Sized>(&self, pairs: &P, last: (u16, u16), b: usize) -> u32 {
        let filled = self.filled.load(Ordering::Acquire) as usize;
        let from = match filled.checked_sub(1) {
            Some(k) => self.buckets[k].load(Ordering::Relaxed),
            None => 0,
        };
        let from = (from as usize & 0xFFFF, from as usize >> 16);
        index_buckets(pairs, last, from, filled..b + 1, |k, (i, start)| {
            self.buckets[k].store(u32::from(i) | u32::from(start) << 16, Ordering::Relaxed);
        });
        self.filled.fetch_max(b as u32 + 1, Ordering::Release);
        self.buckets[b].load(Ordering::Relaxed)
    }
}

/// The decoding entry of state `u` (as in [`decode_states`]) of the table whose symbols'
/// frequencies are `pairs` then `last` (as for [`index`], which made `index`), without
/// building the table: for tables that decode few symbols, building costs more (and its
/// memory, new to the process, more again). `u` is at place `u * STEP_INVERSE`; its
/// symbol's counter there is its frequency plus the number of the symbol's states below
/// `u` (or, for a frequent symbol, `u` less the other symbols' states below it).
pub(crate) fn entry_without_table<P: Pairs + ?Sized>(
    pairs: &P,
    last: (u16, u16),
    index: &Index,
    u: usize,
) -> u32 {
    let u = u & (SIZE - 1);
    let place = (u * STEP_INVERSE) & (SIZE - 1);
    let (i, start) = index[place / BUCKET];
    entry_from(pairs, last, (usize::from(i), usize::from(start)), u, place)
}

/// [`entry_without_table`] of state `u` at place `place`, searching from pair `i`, which
/// starts at place `start` (the entry of the place's bucket).
#[inline(always)]
fn entry_from<P: Pairs + ?Sized>(
    pairs: &P,
    last: (u16, u16),
    (mut i, mut start): (usize, usize),
    u: usize,
    place: usize,
) -> u32 {
    #[cfg(ndelta_knobs)]
    crate::tune::work::SLOW.fetch_add(1, Ordering::Relaxed);
    loop {
        let f = match pairs.freq(i) {
            Some(f) => f,
            None if i == pairs.len() => last.1,
            // Frequencies that do not cover the place (never for valid tables): what a
            // built table holds there, symbol 0 with counter 0.
            None => return after(0),
        };
        let f = usize::from(f);
        if place < start + f {
            let s = if i < pairs.len() { pairs.symbol(i) } else { last.0 };
            let below = if 2 * f <= SIZE {
                states_below(start, start + f, u)
            } else {
                u - states_below(0, start, u) - states_below(start + f, SIZE, u)
            };
            return u32::from(s) | after(f + below);
        }
        start += f;
        i += 1;
    }
}

/// The decoding states of the table whose symbols' frequencies are `pairs`: `(symbol,
/// frequency)` in ascending symbol order, none zero, summing to `SIZE`.
pub(crate) fn decoding_states(pairs: impl Iterator<Item = (u16, u16)>) -> Box<[u32; SIZE]> {
    let mut states = spare_states().unwrap_or_else(|| {
        #[allow(clippy::disallowed_methods)] // `SIZE`, a constant
        let fresh: Box<[u32]> = vec![0; SIZE].into_boxed_slice();
        fresh.try_into().unwrap_or_else(|_| Box::new([0; SIZE]))
    });
    decode_states_into(pairs, &mut states);
    states
}

// Memory of the decoding states of tables dropped on this thread, for the next ones built
// ([`decoding_states`] writes every state): a [`crate::Decoder`] or any thread decoding delta
// after delta builds its tables in memory already touched instead of faulting in fresh pages
// (a 3.8 MB text's level 1 delta builds about 200, 0.8 MB). At most `SPARE_STATES` kept.
#[cfg(feature = "std")]
std::thread_local! {
    static STATES: core::cell::RefCell<Vec<Box<[u32; SIZE]>>> = const { core::cell::RefCell::new(Vec::new()) };
}

/// The most decoding states a thread keeps for reuse (1 MiB).
#[cfg(feature = "std")]
const SPARE_STATES: usize = 256;

/// Memory for a table's decoding states given back on this thread, if any.
fn spare_states() -> Option<Box<[u32; SIZE]>> {
    #[cfg(feature = "std")]
    return STATES.try_with(|s| s.borrow_mut().pop()).ok().flatten();
    #[cfg(not(feature = "std"))]
    None
}

/// A [`Table`]'s decoding states, built when first asked for; their memory goes to this
/// thread's spare ([`spare_states`]) when the table is dropped.
#[derive(Debug)]
struct Built(crate::sync::Once<Box<[u32; SIZE]>>);

impl Drop for Built {
    fn drop(&mut self) {
        #[cfg(feature = "std")]
        if let Some(states) = self.0.take() {
            let _ = STATES.try_with(|s| {
                let mut spare = s.borrow_mut();
                if spare.len() < SPARE_STATES {
                    #[allow(clippy::disallowed_methods)] // at most `SPARE_STATES`
                    spare.push(states);
                }
            });
        }
    }
}

/// Per state: symbol (bits 0..16), bits to read (16..20), next state base (20..32).
#[cfg(test)]
#[allow(clippy::cast_possible_truncation)]
fn decode_states(freq: &[u16], spread: &[u16; SIZE]) -> Vec<u32> {
    // One per symbol: alphabets go beyond 512 (the second form's 528 length codes).
    let mut next_state: Vec<u32> = freq.iter().map(|&f| u32::from(f)).collect();
    spread
        .iter()
        .map(|&s| {
            let x = &mut next_state[usize::from(s)];
            let bits = LOG - x.ilog2();
            let entry = u32::from(s) | (bits << 16) | (((*x << bits) - SIZE as u32) << 20);
            *x += 1;
            entry
        })
        .collect()
}

/// Bits appended least significant first; finished with a marker bit.
#[derive(Debug, Default)]
pub(crate) struct BitWriter {
    out: Vec<u8>,
    acc: u64,
    count: u32,
}

impl BitWriter {
    #[inline]
    pub(crate) fn put(&mut self, value: u64, count: u32) {
        debug_assert!(count <= 32);
        self.acc |= (value & ((1u64 << count) - 1)) << self.count;
        self.count += count;
        if self.count >= 32 {
            #[allow(clippy::cast_possible_truncation)]
            #[allow(clippy::disallowed_methods)] // encoder: the coded bits, fewer bytes than the symbols coded
            self.out.extend_from_slice(&(self.acc as u32).to_le_bytes());
            self.acc >>= 32;
            self.count -= 32;
        }
    }

    /// Up to 64 bits, as two halves the reader takes high half first.
    pub(crate) fn put_long(&mut self, value: u64, count: u32) {
        if count <= 32 {
            self.put(value, count);
        } else {
            self.put(value, 32);
            self.put(value >> 32, count - 32);
        }
    }

    #[allow(clippy::disallowed_methods)] // encoder: the coded bits, held, copied
    pub(crate) fn finish(mut self, out: &mut Vec<u8>) {
        self.put(1, 1);
        let bytes = self.count.div_ceil(8) as usize;
        self.out.extend_from_slice(&self.acc.to_le_bytes()[..bytes]);
        out.extend_from_slice(&self.out);
    }
}

/// Codes `symbols` (each with its table) and the raw `extras` between them. `events` lists,
/// in decoding order, either a symbol index into `symbols` or raw bits.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum Event<'t> {
    Symbol(&'t Table, u16),
    Bits(u64, u32),
}

#[cfg(test)]
pub(crate) fn encode(events: &[Event<'_>], out: &mut Vec<u8>) {
    let mut enc = Encoder::new();
    for event in events.iter().rev() {
        match *event {
            Event::Bits(value, count) => enc.bits(value, count),
            Event::Symbol(table, symbol) => enc.symbol(table, symbol),
        }
    }
    enc.finish(out);
}

/// Codes symbols and raw bits given in reverse decoding order.
#[derive(Debug)]
pub(crate) struct Encoder {
    w: BitWriter,
    state: u32,
}

impl Encoder {
    #[allow(clippy::cast_possible_truncation)]
    pub(crate) fn new() -> Self {
        Self {
            w: BitWriter::default(),
            state: SIZE as u32,
        }
    }

    #[inline]
    pub(crate) fn bits(&mut self, value: u64, count: u32) {
        self.w.put_long(value, count);
    }

    #[inline]
    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
    pub(crate) fn symbol(&mut self, table: &Table, symbol: u16) {
        let (delta_bits, delta_state) = table.coding_entry(symbol);
        let bits = self.state.wrapping_add(delta_bits) >> 16;
        self.w.put(u64::from(self.state), bits);
        let index = (i64::from(self.state >> bits) + i64::from(delta_state)) as usize;
        self.state = table.next_state(index);
    }

    /// [`Encoder::symbol`] for the first symbol coded, the last decoded, where the decoder knows
    /// it is the last: its bits (zeros, the low bits of the start state) are not written.
    #[inline]
    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
    pub(crate) fn last_symbol(&mut self, table: &Table, symbol: u16) {
        debug_assert_eq!(self.state, SIZE as u32);
        let (delta_bits, delta_state) = table.coding_entry(symbol);
        let bits = self.state.wrapping_add(delta_bits) >> 16;
        let index = (i64::from(self.state >> bits) + i64::from(delta_state)) as usize;
        self.state = table.next_state(index);
    }

    pub(crate) fn finish(mut self, out: &mut Vec<u8>) {
        self.w.put(u64::from(self.state) - SIZE as u64, LOG);
        self.w.finish(out);
    }
}

/// The first `end` (at most 8) bytes of `data` as a little-endian word. A function of its own,
/// taking no reader, so that a reader's fields can stay in registers.
#[cold]
#[inline(never)]
fn first_word(data: &[u8], end: usize) -> u64 {
    let mut word = [0u8; 8];
    word[..end].copy_from_slice(&data[..end]);
    u64::from_le_bytes(word)
}

/// Marks the path that calls it as rarely taken.
#[cold]
#[inline(never)]
fn cold() {}

/// Reads the bitstream backwards from its marker bit. Reading past its start yields zero
/// bits and is reported by [`Reader::overrun`].
#[derive(Debug)]
pub(crate) struct Reader<'a> {
    data: &'a [u8],
    /// Bits not yet read: they are `data`'s bits `0..remaining`. Bit positions are 64-bit: 8
    /// times a `usize` of bytes passed 32 bits past 512 MiB on 32-bit targets (council round 13,
    /// Neon L2).
    remaining: u64,
    /// 64 bits of `data` starting at bit `window_start`, which is at most `remaining`.
    window: u64,
    window_start: u64,
    state: usize,
    overrun: bool,
}

impl<'a> Reader<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Result<Self, Error> {
        let last = *data.last().ok_or(Error::Truncated)?;
        if last == 0 {
            return Err(Error::Corrupt);
        }
        let remaining = (data.len() as u64 - 1) * 8 + u64::from(last.ilog2());
        let mut r = Self {
            data,
            remaining,
            window: 0,
            window_start: 0,
            state: 0,
            overrun: false,
        };
        r.refill();
        r.state = usize::try_from(r.bits_cold(LOG)).map_err(|_| Error::Corrupt)?;
        if r.overrun {
            return Err(Error::Truncated);
        }
        Ok(r)
    }

    /// Loads the 8 bytes ending at the byte holding the next unread bit.
    #[inline(always)]
    fn refill(&mut self) {
        // At most the data's length: a `usize`.
        #[allow(clippy::cast_possible_truncation)]
        let end = self.remaining.div_ceil(8).min(self.data.len() as u64) as usize;
        if let Some(word) = end
            .checked_sub(8)
            .and_then(|start| self.data.get(start..end))
            .and_then(|word| word.first_chunk::<8>())
        {
            self.window = u64::from_le_bytes(*word);
            self.window_start = end as u64 * 8 - 64;
        } else {
            self.window = first_word(self.data, end);
            self.window_start = 0;
        }
    }

    /// Makes `count` bits available as zeros: the stream holds fewer.
    #[inline(always)]
    fn run_over(&mut self, count: u64) {
        cold();
        self.overrun = true;
        self.remaining = count;
        self.window = 0;
        self.window_start = 0;
    }

    /// Takes the first `n` bytes away from the stream, which must not reach into them, and
    /// returns them: another stream may lie in front of this one.
    pub(crate) fn split_front(&mut self, n: usize) -> Result<&'a [u8], Error> {
        if n > self.data.len() || self.remaining < n as u64 * 8 || self.overrun {
            return Err(Error::Corrupt);
        }
        let (front, rest) = self.data.split_at(n);
        self.data = rest;
        self.remaining -= n as u64 * 8;
        // An empty window: the next read loads one.
        self.window = 0;
        self.window_start = self.remaining;
        Ok(front)
    }

    /// Bytes of the stream not yet read.
    #[allow(clippy::cast_possible_truncation)] // at most the data's length
    pub(crate) fn remaining_bytes(&self) -> usize {
        (self.remaining / 8) as usize
    }

    /// Whether more bits were read than the stream holds.
    pub(crate) fn overrun(&self) -> bool {
        self.overrun
    }

    /// Whether every bit of the stream was read, and no more: read backwards from the marker,
    /// a stream ends at its first bit (bytes in front of it, unread, are not the encoder's),
    /// and in the state the encoder starts from (`SIZE`, decoded as 0: [`Encoder::new`]).
    pub(crate) fn ended(&self) -> bool {
        !self.overrun && self.remaining == 0 && self.state == 0
    }

    /// The next `count` (at most 32) bits without taking them, if the stream holds them.
    #[inline]
    pub(crate) fn peek(&mut self, count: u32) -> Option<u64> {
        let count = u64::from(count);
        if count > self.remaining {
            return None;
        }
        if count > self.remaining - self.window_start {
            self.refill();
        }
        let shift = self.remaining - count - self.window_start;
        Some((self.window >> shift) & ((1u64 << count) - 1))
    }

    /// The next `count` (at most 32) bits.
    #[inline(always)]
    pub(crate) fn bits(&mut self, count: u32) -> u64 {
        let count = u64::from(count);
        if count > self.remaining - self.window_start {
            if count > self.remaining {
                self.run_over(count);
            } else {
                self.refill();
            }
        }
        self.remaining -= count;
        (self.window >> (self.remaining - self.window_start)) & ((1u64 << count) - 1)
    }

    /// [`Reader::bits`] out of line: for headers, read once a delta.
    #[inline(never)]
    pub(crate) fn bits_cold(&mut self, count: u32) -> u64 {
        self.bits(count)
    }

    #[inline(always)]
    pub(crate) fn bits_long(&mut self, count: u32) -> u64 {
        if count <= 32 {
            return self.bits(count);
        }
        let high = self.bits(count - 32);
        (high << 32) | self.bits(32)
    }

    #[cfg(test)]
    pub(crate) fn symbol(&mut self, table: &Table) -> usize {
        self.symbol_in(table.states().unwrap_or(&[0; SIZE]))
    }

    /// The next symbol of the table whose decoding states are `states`.
    #[cfg(test)]
    #[inline(always)]
    pub(crate) fn symbol_in(&mut self, states: &[u32; SIZE]) -> usize {
        self.take(states[self.state & (SIZE - 1)])
    }

    #[cfg(test)]
    pub(crate) fn symbol_entry(&self, table: &Table) -> u32 {
        table.states().unwrap_or(&[0; SIZE])[self.state & (SIZE - 1)]
    }

    /// The decoding state, which picks the entry of the next symbol.
    #[inline(always)]
    pub(crate) fn state(&self) -> usize {
        self.state & (SIZE - 1)
    }

    /// The stream's last symbol, whose decoding entry is `entry`, where the encoder coded it
    /// with [`Encoder::last_symbol`]: its bits, the start state's low bits (zeros), are not
    /// stored, and none are read.
    #[inline]
    pub(crate) fn take_last(&mut self, entry: u32) -> usize {
        self.state = (entry >> 20) as usize;
        (entry & 0xffff) as usize
    }

    /// The next symbol, whose decoding entry for [`Reader::state`] is `entry`.
    #[inline(always)]
    pub(crate) fn take(&mut self, entry: u32) -> usize {
        let bits = (entry >> 16) & 0xf;
        #[allow(clippy::cast_possible_truncation)]
        let read = self.bits(bits) as usize;
        self.state = (entry >> 20) as usize + read;
        (entry & 0xffff) as usize
    }
}

#[cfg(test)]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::many_single_char_names
)]
mod tests {
    use super::*;

    #[test]
    fn transition_sets_match_every_interval() {
        for first in 0..=SIZE {
            let mut expected = [0; SIZE / 64];
            for end in first..=SIZE {
                assert_eq!(transition_states(first, end - first), expected, "{first} {end}");
                if end < SIZE {
                    let u = (end * STEP) & (SIZE - 1);
                    expected[u / 64] |= 1 << (u % 64);
                }
            }
        }
    }

    fn normalized(counts: &[u32]) -> Vec<u16> {
        let total: u32 = counts.iter().sum();
        let mut freq: Vec<u16> = counts
            .iter()
            .map(|&c| {
                if c == 0 {
                    0
                } else {
                    ((c as usize * SIZE) / total as usize).max(1) as u16
                }
            })
            .collect();
        let sum: i32 = freq.iter().map(|&f| i32::from(f)).sum();
        let big = (0..freq.len()).max_by_key(|&i| freq[i]).unwrap_or(0);
        freq[big] = (i32::from(freq[big]) + SIZE as i32 - sum) as u16;
        freq
    }

    /// Tables whose transitions are made symbol by symbol code exactly as tables made whole.
    #[test]
    fn lazy_tables_code_as_whole_ones() {
        let mut rng = 0x9e37_79b9_u64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for alphabet in [2, 7, 40, 257, 600] {
            let counts: Vec<u32> = (0..alphabet).map(|_| if next() % 5 == 0 { 0 } else { (next() % 1000) as u32 + 1 }).collect();
            let freq = normalized(&counts);
            let (whole, lazy) = (Table::for_encoding(&freq), Table::for_static_encoding(&freq));
            let used: Vec<u16> = (0..alphabet as u16).filter(|&s| freq[usize::from(s)] > 0).collect();
            let (mut a, mut b) = (Encoder::new(), Encoder::new());
            for _ in 0..5000 {
                let s = used[(next() % used.len() as u64) as usize];
                a.symbol(&whole, s);
                b.symbol(&lazy, s);
            }
            let (mut x, mut y) = (Vec::new(), Vec::new());
            a.finish(&mut x);
            b.finish(&mut y);
            assert_eq!(x, y, "{alphabet}");
            // Every symbol's entry and transitions, those coded above and the rest.
            for &s in &used {
                assert_eq!(lazy.coding_entry(s), whole.encode[usize::from(s)], "{alphabet} {s}");
            }
            let lazy: Vec<u16> = lazy.lazy.iter().map(|t| t.load(Ordering::Relaxed)).collect();
            assert_eq!(lazy, whole.next, "{alphabet}");
        }
    }

    #[test]
    fn roundtrip_mixed_tables_and_bits() {
        let a = Table::new(&normalized(&[50, 30, 10, 5, 3, 1, 1]));
        let b = Table::new(&normalized(&[1, 1, 1, 4000, 2, 0, 90]));
        let mut rng = 0x1234_5678_u64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        let mut events = Vec::new();
        for _ in 0..50_000 {
            let r = next();
            match r % 3 {
                0 => events.push(Event::Symbol(&a, (r >> 8) as u16 % 7)),
                1 => {
                    let s = [0u16, 1, 2, 3, 4, 6][(r >> 8) as usize % 6];
                    events.push(Event::Symbol(&b, s));
                }
                _ => {
                    let count = ((r >> 8) % 63) as u32;
                    events.push(Event::Bits(next() & ((1u64 << count) - 1), count));
                }
            }
        }
        let mut out = Vec::new();
        encode(&events, &mut out);
        let mut r = Reader::new(&out).unwrap_or_else(|_| panic!("reader"));
        for e in &events {
            match *e {
                Event::Symbol(t, s) => assert_eq!(r.symbol(t), usize::from(s)),
                Event::Bits(v, c) => assert_eq!(r.bits_long(c), v),
            }
        }
        assert_eq!(r.remaining, 0);
        assert!(!r.overrun());
    }

    #[test]
    fn symbols_beyond_512_decode_apart_from_the_low_ones() {
        let mut counts = vec![0u32; 530];
        for (s, c) in [(8, 300), (520, 500), (3, 200), (529, 24)] {
            counts[s] = c;
        }
        let table = Table::new(&normalized(&counts));
        let symbols = [8u16, 520, 3, 529, 520, 8, 8, 3, 529, 520];
        let events: Vec<Event<'_>> = symbols.iter().map(|&s| Event::Symbol(&table, s)).collect();
        let mut out = Vec::new();
        encode(&events, &mut out);
        let mut r = Reader::new(&out).unwrap_or_else(|_| panic!("reader"));
        for &s in &symbols {
            assert_eq!(r.symbol(&table), usize::from(s));
        }
    }

    #[test]
    fn single_symbol_tables_and_tiny_streams() {
        let only = Table::new(&normalized(&[0, 7]));
        let events = vec![Event::Symbol(&only, 1); 5];
        let mut out = Vec::new();
        encode(&events, &mut out);
        assert!(out.len() <= 3);
        let mut r = Reader::new(&out).unwrap_or_else(|_| panic!("reader"));
        for _ in 0..5 {
            assert_eq!(r.symbol(&only), 1);
        }
    }

    #[test]
    fn decode_states_without_spread_table() {
        let mut rng = 7u64;
        for n in [1usize, 2, 3, 17, 100, 257, 529] {
            let counts: Vec<u32> = (0..n)
                .map(|_| {
                    rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    let r = (rng >> 33) as u32;
                    if r.is_multiple_of(4) { 0 } else { r % 1000 + 1 }
                })
                .collect();
            if counts.iter().all(|&c| c == 0) {
                continue;
            }
            let freq = normalized(&counts);
            let pairs = freq
                .iter()
                .enumerate()
                .filter(|&(_, &f)| f > 0)
                .map(|(s, &f)| (s as u16, f));
            assert_eq!(
                decode_states(&freq, &spread(&freq)),
                decode_states_from(pairs)
            );
        }
    }

    #[test]
    fn entries_without_tables() {
        let mut rng = 11u64;
        for n in [1usize, 2, 5, 40, 257, 529] {
            let counts: Vec<u32> = (0..n)
                .map(|i| {
                    rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    let r = (rng >> 33) as u32;
                    if i == 0 { 5000 } else if r.is_multiple_of(3) { 0 } else { r % 300 + 1 }
                })
                .collect();
            let freq = normalized(&counts);
            let pairs = || {
                freq.iter()
                    .enumerate()
                    .filter(|&(_, &f)| f > 0)
                    .map(|(s, &f)| (s as u16, f))
            };
            let table = decode_states_from(pairs());
            let all: Vec<(u16, u16)> = pairs().collect();
            let (last, front) = all.split_last().unwrap_or_else(|| panic!("pairs"));
            let index = index(front, *last);
            for (u, &entry) in table.iter().enumerate() {
                assert_eq!(entry_without_table(front, *last, &index, u), entry);
            }
        }
    }

    /// A stream must end in the state the encoder starts from (0): one with another end state
    /// decodes the same symbols but is not the encoder's. Never written by the encoder: it
    /// starts every stream at `SIZE`. Clean-room/REVIEW5 row 2.
    #[test]
    fn streams_end_in_the_start_state() {
        let table = Table::new(&[512, 512]);
        let mut e = Encoder::new();
        e.symbol(&table, 0);
        let mut out = Vec::new();
        e.finish(&mut out);
        assert_eq!(out, [0x00, 0x08]);
        let mut r = Reader::new(&out).unwrap_or_else(|_| panic!("reader"));
        assert_eq!(r.symbol(&table), 0);
        assert!(r.ended());
        // The same symbol 0 from the row below: the bit it reads leaves state 1.
        let alias = [0x01, 0x08];
        let mut r = Reader::new(&alias).unwrap_or_else(|_| panic!("reader"));
        assert_eq!(r.symbol(&table), 0);
        assert!(!r.ended());
        // An empty stream: only the start state is the encoder's.
        let mut out = Vec::new();
        Encoder::new().finish(&mut out);
        assert_eq!(out, [0x00, 0x04]);
        assert!(Reader::new(&out).is_ok_and(|r| r.ended()));
        assert!(Reader::new(&[0x01, 0x04]).is_ok_and(|r| !r.ended()));
        // A last symbol whose bits are not stored ends at its row's base.
        let mut e = Encoder::new();
        e.last_symbol(&table, 1);
        let mut out = Vec::new();
        e.finish(&mut out);
        let mut r = Reader::new(&out).unwrap_or_else(|_| panic!("reader"));
        let entry = r.symbol_entry(&table);
        assert_eq!(r.take_last(entry), 1);
        assert!(r.ended());
    }

    #[test]
    fn garbage_does_not_panic() {
        let t = Table::new(&normalized(&[5, 9, 1, 0, 3]));
        let mut rng = 99u64;
        for len in 0..200 {
            let data: Vec<u8> = (0..len)
                .map(|_| {
                    rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    (rng >> 56) as u8
                })
                .collect();
            if let Ok(mut r) = Reader::new(&data) {
                for _ in 0..300 {
                    r.symbol(&t);
                    r.bits_long(40);
                }
            }
        }
    }

    /// A stream of more than 512 MiB is read: its bit count, 8 times its bytes in a `usize`,
    /// passed 32 bits there (a panic with overflow checks, else a wrong position, and a valid
    /// unchunked fast delta of that size failed; council round 13, Neon L2). Address space only:
    /// only the bytes read are written.
    #[cfg(target_pointer_width = "32")]
    #[test]
    fn streams_past_512_mib_are_read() {
        let len = (1 << 29) + 64;
        let mut data = alloc::vec![0u8; len];
        let (near, far) = (0x9e37_79b9u32, 0x0123_4567_89ab_cdefu64);
        data[len - 1] = 1;
        data[len - 5..len - 1].copy_from_slice(&near.to_le_bytes());
        data[len - 13..len - 5].copy_from_slice(&far.to_le_bytes());
        let mut r = Reader::new(&data).unwrap_or_else(|_| panic!("reader"));
        // The start state is the first `LOG` bits below the marker.
        assert_eq!(r.state, (near >> (32 - LOG)) as usize);
        assert_eq!(r.bits(32 - LOG), u64::from(near) & ((1 << (32 - LOG)) - 1));
        assert_eq!(r.remaining_bytes(), len - 5);
        assert_eq!(r.split_front(len - 13).map(<[u8]>::len), Ok(len - 13));
        assert_eq!(r.bits(32), far >> 32);
        assert_eq!(r.bits(32), far & 0xffff_ffff);
        assert!(!r.overrun() && r.remaining_bytes() == 0);
    }
}

#[cfg(kani)]
pub(crate) mod kani_access {
    use super::{after, entry_of, packed, unpacked};

    pub(crate) const fn entry_of_check(f: u16, at: i32) -> (u32, i32) {
        entry_of(f, at)
    }

    pub(crate) const fn packed_check(e: (u32, i32)) -> u32 {
        packed(e)
    }

    pub(crate) const fn unpacked_check(p: u32) -> (u32, i32) {
        unpacked(p)
    }

    pub(crate) fn after_check(x: usize) -> u32 {
        after(x)
    }

    pub(crate) fn index_buckets_check(pairs: &[(u16, u16)], last: (u16, u16)) -> [(u16, u16); 4] {
        let mut out = [(0u16, 0u16); 4];
        super::index_buckets(pairs, last, (0, 0), 0..4, |b, at| out[b] = at);
        out
    }
}
