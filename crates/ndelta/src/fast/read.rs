//! Reading the fast layout: its tables, then the operations decoded straight into the output.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// Reads which tables the delta brings for itself, and those tables; and whether it has
/// dictionary words.
#[allow(clippy::disallowed_methods)] // constant tables: `CONTEXTS` a group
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
#[allow(clippy::disallowed_methods)] // at most `alphabet` entries (checked above)
pub(super) fn read_table(r: &mut crate::fse::Reader<'_>, alphabet: usize) -> Result<Table, Error> {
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
pub(super) const BUILD_AFTER: u32 = 64;

/// The [`BUILD_AFTER`] the encoder's model of decoding work assumes ([`TableWork`]): the one
/// its costs were measured with (decoders build sooner, which the model leaves out).
pub(super) const MODELED_BUILD_AFTER: u32 = 128;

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
pub(super) fn after_at_most(len: usize, after: u32) -> u32 {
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
    #[cfg(ndelta_knobs)]
    crate::tune::work::add(if approx_layout { "fapx" } else { "fast" }, &[("words", u64::from(words)), ("fitted", fitted.count() as u64)]);
    #[cfg(ndelta_knobs)]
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
        #[allow(clippy::disallowed_methods)] // encoder: items of one stream (`crate::stream_held`)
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
#[allow(clippy::disallowed_methods)] // at most `alphabet` entries (checked above)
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
#[allow(clippy::disallowed_methods)] // constant tables, and one a decision context: at most 256 hot bytes read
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
        #[allow(clippy::disallowed_methods)] // at most `rans::BLOCK`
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
    // Always: in builds of many codegen units (a library user's release profile) the hint alone
    // left it out of line in `fast_approx::Model::decode`, a call per field (+4-8% of an
    // executable's level-1 decode).
    #[inline(always)]
    fn symbol(&mut self, group: usize, ctx: usize) -> Result<usize, Error> {
        let slot = self
            .slots
            .get_mut(FIELD_OFFSETS[group] + ctx)
            .ok_or(Error::Corrupt)?;
        Ok(slot.symbol(self.r))
    }
}
