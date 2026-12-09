//! Longest-match search over `base ‖ new` with a suffix array.
//!
//! Every position before the current one in the concatenation (all of the base and the
//! already coded part of the target) is a legal copy source, so the best matches for a
//! target suffix are its nearest such neighbours in suffix order. Their match lengths fall
//! with the distance in suffix order, so a search compares bytes only at the neighbours it
//! offers and stops at the first too short (no array of common prefix lengths: building one
//! took about as long as sorting, and 2 bytes per position).

use crate::encode::prefetch;
use crate::prelude::*;

/// About 9 bytes of memory per input byte are needed; larger inputs use hashing only: the
/// default of [`crate::Limits::suffix_array_max`]. The levels may hold the array to less
/// (`Config::sa_max`).
pub(crate) const MAX_INPUT: usize = 1 << 28;

/// Inputs from this size on start loading a search's lines early ([`SaIndex::prefetch`]):
/// below it the arrays stay in the near caches and the prefetches only cost.
const PREFETCH_FROM: usize = 1 << 17;

/// Steps ahead that [`prefix_lengths`] starts loading a neighbour's text (and twice that, its
/// array slot and length).
const LCP_AHEAD: usize = 16;

pub(crate) struct SaIndex {
    sa: Vec<u32>,
    /// Where the array holds all of the new data: common prefix lengths, saturated (callers
    /// use at most a few hundred bytes of a match). Else empty, and lengths are compared.
    lcp: Vec<u16>,
    /// Where it leaves stretches out: the text after the base (the held stretches of the new
    /// data, joined). Else empty.
    held_text: Vec<u8>,
    /// The ranks of the held new positions, in order.
    rank: Vec<u32>,
    base_len: usize,
    /// The new data's stretches the array holds, in order: start, end, and where they start
    /// among the held positions (the text after the base).
    held: Vec<(usize, usize, usize)>,
    /// The stretches it leaves out, which equal the base along one diagonal: start, end, and
    /// the base position of the start; in order of the base positions.
    twins: Vec<(usize, usize, usize)>,
}

/// New stretches that equal the base are left out of the array but for this many bytes at each
/// end inside the data ([`unchanged`]): the parse also searches away from the changes, where it
/// follows another copy of repeating data. On 182 tuning text pairs at level 4, against the whole
/// array: 256 bytes left 133 deltas as they were (worst +6.0%, total +0.16%), 1,024 144 (+1.45%,
/// +0.01%), 2,048 151 (+0.89%, 0.00%) for encode instructions 0.600, 0.615 and 0.638 at the
/// median, 4,096 159 (+0.44%) for 0.691.
const EDGE: usize = 2048;

/// Content-defined anchors: positions whose 8 bytes hash below [`ANCHOR_LIMIT`], one in
/// `1 << ANCHOR_BITS`; base and new data agree on them where they agree.
const ANCHOR_BITS: u32 = 6;
const ANCHOR_LIMIT: u64 = 1 << (64 - ANCHOR_BITS);

fn anchor_hash(word: u64) -> u64 {
    word.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

fn word_at(data: &[u8], p: usize) -> u64 {
    data.get(p..).and_then(<[u8]>::first_chunk::<8>).map_or(0, |w| u64::from_le_bytes(*w))
}

/// The anchor hashes of the eight positions from `i` on, if their bytes lie in `data[..end]`.
fn block_hashes(data: &[u8], i: usize, end: usize) -> Option<[u64; 8]> {
    let w = data.get(i..end)?.first_chunk::<15>()?;
    Some(core::array::from_fn(|k| anchor_hash(u64::from_le_bytes(w[k..k + 8].try_into().unwrap_or_default()))))
}

/// Whether one of eight anchor hashes is an anchor's: only their smallest is compared.
fn any_anchor(h: &[u64; 8]) -> bool {
    h[0].min(h[1]).min(h[2].min(h[3])).min(h[4].min(h[5]).min(h[6].min(h[7]))) < ANCHOR_LIMIT
}

/// The first anchor from `i` on whose 8 bytes lie in `data[..end]`.
fn next_anchor(data: &[u8], i: usize, end: usize) -> Option<usize> {
    let mut i = i;
    while let Some(h) = block_hashes(data, i, end) {
        if any_anchor(&h) {
            return h.iter().position(|&h| h < ANCHOR_LIMIT).map(|k| i + k);
        }
        i += 8;
    }
    (i..end.checked_sub(7)?).find(|&p| anchor_hash(word_at(data, p)) < ANCHOR_LIMIT)
}

/// The first position in the base of each anchor's bytes, in a table open by address.
struct Anchors {
    /// Bytes and position; `u32::MAX` marks a free slot.
    slots: Vec<(u64, u32)>,
    bits: u32,
    entries: usize,
}

impl Anchors {
    #[allow(clippy::cast_possible_truncation)]
    #[allow(clippy::disallowed_methods)] // encoder: at most 4096 slots to start
    fn new(base: &[u8]) -> Self {
        // Insert distinct anchors directly into the table, growing on demand up to a cap of
        // `base.len() / 16` distinct entries (4x the expected 1/64 density). Repeating patterns
        // only occupy their distinct words, and adversarial all-anchor inputs stay O(base.len()).
        let init_bits = (base.len() / 32).clamp(2, 1 << 12).next_power_of_two().trailing_zeros();
        let max_entries = (base.len() / 16).max(1024);
        let mut anchors = Self { slots: vec![(0, u32::MAX); 1 << init_bits], bits: init_bits, entries: 0 };
        let mut previous = None;
        let mut take = |a: usize| -> bool {
            let w = word_at(base, a);
            if previous.replace(w) != Some(w) {
                return anchors.insert(w, a as u32, max_entries);
            }
            true
        };
        // Eight positions at a time, each block's anchors from its hashes.
        let mut p = 0;
        let mut full = false;
        while !full && let Some(h) = block_hashes(base, p, base.len()) {
            if any_anchor(&h) {
                for (k, &hash) in h.iter().enumerate() {
                    if hash < ANCHOR_LIMIT && !take(p + k) {
                        full = true;
                        break;
                    }
                }
            }
            p += 8;
        }
        while !full && let Some(a) = next_anchor(base, p, base.len()) {
            if !take(a) {
                break;
            }
            p = a + 1;
        }
        anchors
    }

    /// Inserts `(w, pos)` if `w` is not yet present; returns `false` once `max_entries` distinct
    /// anchors have been stored.
    fn insert(&mut self, w: u64, pos: u32, max_entries: usize) -> bool {
        let mut s = self.slot(w);
        while self.slots[s].1 != u32::MAX {
            if self.slots[s].0 == w {
                return true;
            }
            s = (s + 1) & (self.slots.len() - 1);
        }
        if self.entries >= max_entries {
            return false;
        }
        if (self.entries + 1) * 2 > self.slots.len() {
            self.grow();
            s = self.slot(w);
            while self.slots[s].1 != u32::MAX {
                s = (s + 1) & (self.slots.len() - 1);
            }
        }
        self.slots[s] = (w, pos);
        self.entries += 1;
        true
    }

    #[allow(clippy::disallowed_methods)] // encoder: slots doubled at half load, entries at most a 16th of the base, within `isize::MAX / 4` (`indexed`): at most `isize::MAX / 16` slots of 16 bytes at most
    fn grow(&mut self) {
        self.bits += 1;
        let old = core::mem::replace(&mut self.slots, vec![(0, u32::MAX); 1 << self.bits]);
        let mask = self.slots.len() - 1;
        for (w, p) in old {
            if p != u32::MAX {
                let mut s = self.slot(w);
                while self.slots[s].1 != u32::MAX {
                    s = (s + 1) & mask;
                }
                self.slots[s] = (w, p);
            }
        }
    }

    /// The first slot to look in for the anchor bytes `w` (whose hash's top bits are zero).
    #[allow(clippy::cast_possible_truncation)]
    fn slot(&self, w: u64) -> usize {
        (anchor_hash(w) >> (64 - ANCHOR_BITS - self.bits)) as usize & (self.slots.len() - 1)
    }

    /// The first base position of the anchor bytes `w`.
    fn find(&self, w: u64) -> Option<usize> {
        let mut s = self.slot(w);
        loop {
            let (bytes, p) = self.slots[s];
            if p == u32::MAX {
                return None;
            }
            if bytes == w {
                return Some(p as usize);
            }
            s = (s + 1) & (self.slots.len() - 1);
        }
    }
}

/// Whether `len` bytes of base and new data are within what the suffix array is built over: the
/// caller's `max_input`, the builder's own bound, and what a `Vec` of 4 bytes a byte holds (on
/// 32-bit targets 512 MiB).
fn indexed(len: usize, max_input: usize) -> bool {
    len <= max_input.min(crate::limits::SUFFIX_ARRAY_MAX).min(isize::MAX.unsigned_abs() / 4)
}

// The anchors' slots, `isize::MAX / 16` at most, are within what a `Vec` holds on every target.
const _: () = assert!(size_of::<(u64, u32)>() <= 16);

/// The stretches of `new` that equal `base` along one diagonal, found from content-defined
/// anchors and the common `prefix` and `suffix`, less `EDGE` bytes at each end inside the data
/// (start, end, base position of the start): the parse searches only near changes, and what
/// such a stretch holds its base twin holds too. None unless they leave out at least half of
/// `new`: where much changed, the array holds all of it. Not past what the array is built over
/// ([`indexed`]: on 32-bit targets its anchors' slots, 16 bytes each on wasm32 and arm32, asked
/// for 2 GiB and panicked; council round 16, Neon M6).
#[allow(clippy::disallowed_methods)] // encoder: one an unchanged run of `2 * EDGE` bytes at least
pub(crate) fn unchanged(base: &[u8], new: &[u8], (prefix, suffix): (usize, usize), max_input: usize) -> Vec<(usize, usize, usize)> {
    let mut found = Vec::new();
    if prefix > 0 {
        found.push((0, prefix, 0));
    }
    // What the stretches leave out, and the most the rest of the scan could add.
    let mut left_out = prefix.saturating_sub(EDGE) + suffix.saturating_sub(EDGE);
    let (from, to) = (prefix, new.len() - suffix);
    let enough = |left_out: usize, rest: usize| 2 * (left_out + rest) >= new.len();
    // Larger inputs get no array (and base positions fit in 32 bits).
    if indexed(base.len() + new.len(), max_input) && to - from > 2 * EDGE && base.len() >= 8 && enough(left_out, to - from) {
        let anchors = Anchors::new(base);
        let mut i = from;
        let mut last = from;
        while enough(left_out, to - i)
            && let Some(k) = next_anchor(new, i, to)
        {
            i = k;
            let mut step = 1;
            if let Some(b) = anchors.find(word_at(new, i)) {
                let back = crate::encode::common_suffix(&base[..b], &new[last..i]);
                let ahead = crate::encode::match_len(&base[b..], &new[i..to]);
                if back + ahead > 2 * EDGE {
                    left_out += back + ahead - 2 * EDGE;
                    found.push((i - back, i + ahead, b - back));
                    last = i + ahead;
                }
                // Anchors further along the match find no other stretch along it.
                step = ahead.max(1);
            }
            i += step;
        }
    }
    if suffix > 0 {
        found.push((new.len() - suffix, new.len(), base.len() - suffix));
    }
    let mut left = Vec::new();
    for (s, e, b) in found {
        let inner = (if s == 0 { 0 } else { s + EDGE }, if e == new.len() { e } else { e.saturating_sub(EDGE) });
        if inner.0 < inner.1 {
            left.push((inner.0, inner.1, b + inner.0 - s));
        }
    }
    if left.iter().map(|s| s.1 - s.0).sum::<usize>() * 2 < new.len() {
        return Vec::new();
    }
    left
}

/// The common prefix lengths of neighbours in the suffix array `sa` (Kasai et al.) of the text
/// `a` followed by `b`, saturated; `rank` is the inverse of `sa`. Each comparison runs inside
/// the pieces the two suffixes start in, byte by byte without bounds checks (most stop within a
/// few bytes); only one that reaches the end of a piece goes on across the join.
#[allow(clippy::cast_possible_truncation, clippy::many_single_char_names)]
fn prefix_lengths(sa: &[u32], rank: &[u32], (a, b): (&[u8], &[u8])) -> Vec<u16> {
    let n = sa.len();
    debug_assert_eq!(a.len() + b.len(), n);
    let from = |i: usize| if i < a.len() { &a[i..] } else { &b[i - a.len()..] };
    let byte = |i: usize| if i < a.len() { a[i] } else { b[i - a.len()] };
    let mut lcp = crate::encode::filled(n, 0u16);
    let mut h = 0usize;
    // Each step reads the array and the text at a neighbour's position, both random: on large
    // inputs started early, two levels deep (the neighbour's slot and its length's further
    // ahead, its text once that slot is likely in). The lengths are the same (core round 39:
    // 1.4-1.6x faster on executables of 11-33 MB at level 4).
    let ahead = n >= PREFETCH_FROM;
    let text_at = |q: usize| if q < a.len() { prefetch(a, q) } else { prefetch(b, q - a.len()) };
    for (p, &r) in rank.iter().enumerate() {
        if ahead {
            if let Some(&r2) = rank.get(p + 2 * LCP_AHEAD) {
                prefetch(sa, (r2 as usize).wrapping_sub(1));
                prefetch(&lcp, r2 as usize);
            }
            if let Some(&r1) = rank.get(p + LCP_AHEAD)
                && let Some(&q1) = sa.get((r1 as usize).wrapping_sub(1))
            {
                text_at(q1 as usize);
            }
        }
        let r = r as usize;
        if r == 0 {
            h = 0;
            continue;
        }
        let q = sa[r - 1] as usize;
        let (x, y) = (from(p), from(q));
        let m = x.len().min(y.len());
        while h < m && x[h] == y[h] {
            h += 1;
        }
        // A length carried over may reach past the piece already: it goes on across the join too.
        if h >= m {
            while p + h < n && q + h < n && byte(p + h) == byte(q + h) {
                h += 1;
            }
        }
        lcp[r] = u16::try_from(h).unwrap_or(u16::MAX);
        h = h.saturating_sub(1);
    }
    lcp
}

/// An encoder's lent pool keeps the arrays ([`crate::encode::give_vec`]).
impl Drop for SaIndex {
    fn drop(&mut self) {
        crate::encode::give_vec(core::mem::take(&mut self.sa));
        crate::encode::give_vec(core::mem::take(&mut self.lcp));
        crate::encode::give_vec(core::mem::take(&mut self.held_text));
        crate::encode::give_vec(core::mem::take(&mut self.rank));
    }
}

impl SaIndex {
    /// Builds the index over the base and the new data but the stretches `left` (as
    /// [`unchanged`] finds them, in order), or returns `None` if the input is larger than
    /// `max_input` (at most [`crate::limits::SUFFIX_ARRAY_MAX`], the builder's own bound, and
    /// what a `Vec` of 4 bytes a byte holds: on 32-bit targets 512 MiB panicked with "capacity
    /// overflow", council round 14, Sol L2).
    #[allow(clippy::cast_possible_truncation)]
    #[allow(clippy::disallowed_methods)] // encoder: the suffix array's text, base and new within `isize::MAX / 4` (checked above), and one range a part left
    pub(crate) fn build(base: &[u8], new: &[u8], left: &[(usize, usize, usize)], max_input: usize) -> Option<Self> {
        if !indexed(base.len() + new.len(), max_input) {
            return None;
        }
        let mut held = Vec::with_capacity(left.len() + 1);
        let mut text = crate::encode::vec_for(base.len() + new.len());
        text.extend_from_slice(base);
        let mut at = 0;
        for (lo, hi) in left.iter().map(|s| (s.0, s.1)).chain([(new.len(), new.len())]) {
            if at < lo {
                held.push((at, lo, text.len() - base.len()));
                text.extend_from_slice(&new[at..lo]);
            }
            at = hi;
        }
        let new_held = text.len() - base.len();
        let mut twins = left.to_vec();
        twins.sort_unstable_by_key(|s| s.2);
        let n = text.len();
        let sa = ndelta_sais::suffix_array(&text);
        let mut rank = crate::encode::filled(n, 0u32);
        for (r, &p) in sa.iter().enumerate() {
            rank[p as usize] = r as u32;
        }
        // Where all of the new data is held, a search near every position of much changed data
        // reads prefix lengths: comparing bytes there cost 2% more than finding them first.
        // Where stretches are left out, searches are few: the text after the base is kept to
        // compare (the base is the parsers'), and no lengths are found (they took as long as
        // the sorting at level 5).
        let (lcp, held_text) = if twins.is_empty() {
            crate::encode::give_vec(text);
            (prefix_lengths(&sa, &rank, (base, new)), Vec::new())
        } else {
            let mut held_text = crate::encode::vec_for(new_held);
            held_text.extend_from_slice(&text[base.len()..]);
            crate::encode::give_vec(text);
            (Vec::new(), held_text)
        };
        rank.drain(..base.len());
        if !crate::encode::lent() {
            rank.shrink_to_fit();
        }
        debug_assert_eq!(rank.len(), new_held);
        Some(Self {
            sa,
            lcp,
            held_text,
            rank,
            base_len: base.len(),
            held,
            twins,
        })
    }

    /// Starts loading the lines [`SaIndex::matches`] reads first for new position `i`.
    #[inline]
    pub(crate) fn prefetch(&self, i: usize) {
        if self.sa.len() >= PREFETCH_FROM
            && let Some(&r) = if self.twins.is_empty() { self.rank.get(i) } else { self.held_at(i).and_then(|(c, _)| self.rank.get(c)) }
        {
            let r = r as usize;
            for at in [r.saturating_sub(8), r + 8] {
                prefetch(&self.sa, at);
                prefetch(&self.lcp, at);
            }
        }
    }

    /// The text from position `x` (`base` and then the held new data), as two pieces.
    #[inline]
    fn text_from<'t>(&'t self, base: &'t [u8], x: usize) -> (&'t [u8], &'t [u8]) {
        match base.get(x..) {
            Some(b) => (b, &self.held_text),
            None => (self.held_text.get(x - base.len()..).unwrap_or_default(), &[]),
        }
    }

    /// The common prefix of the text's suffixes at `x` and `y`, up to `cap` bytes.
    #[allow(clippy::many_single_char_names)]
    fn common(&self, base: &[u8], x: usize, y: usize, cap: usize) -> usize {
        let (mut a, a_next) = self.text_from(base, x);
        let (mut b, b_next) = self.text_from(base, y);
        let (mut a_next, mut b_next) = (Some(a_next), Some(b_next));
        let mut len = 0;
        loop {
            let k = a.len().min(b.len()).min(cap - len);
            let m = crate::encode::match_len(&a[..k], &b[..k]);
            len += m;
            if m < k || len == cap {
                return len;
            }
            // A piece ended: the next one goes on.
            if a.len() == k {
                let Some(next) = a_next.take() else { return len };
                a = next;
            } else {
                a = &a[k..];
            }
            if b.len() == k {
                let Some(next) = b_next.take() else { return len };
                b = next;
            } else {
                b = &b[k..];
            }
        }
    }

    /// The index among the held positions of new position `i`, and where its held stretch
    /// ends.
    #[inline]
    fn held_at(&self, i: usize) -> Option<(usize, usize)> {
        let w = self.held.partition_point(|h| h.0 <= i).checked_sub(1)?;
        let (lo, hi, at) = self.held[w];
        (lo..hi).contains(&i).then(|| (at + i - lo, hi))
    }

    /// The new position at index `c` among the held ones, and where its held stretch ends.
    fn held_position(&self, c: usize) -> (usize, usize) {
        let w = self.held.partition_point(|h| h.2 <= c) - 1;
        let (lo, hi, at) = self.held[w];
        (lo + c - at, hi)
    }

    /// The new twin of base position `p` in a stretch left out, and where the stretch ends.
    fn twin(&self, p: usize) -> Option<(usize, usize)> {
        let w = self.twins.partition_point(|t| t.2 <= p).checked_sub(1)?;
        let (lo, hi, b) = self.twins[w];
        (p - b < hi - lo).then_some((lo + p - b, hi))
    }

    /// Pushes `(concat_position, len)` for the closest earlier suffixes in both directions,
    /// up to `per_side` each, with lengths of at least `min_len` (where the array leaves
    /// stretches out, told up to `cap`, at least `min_len`: a longer match may be told as `cap`
    /// long); nothing for a new position the array leaves out. Positions it leaves out are offered as the twins of their base
    /// positions, as the next suffix along.
    /// Target positions before `target_floor` (relative to the new data) are not offered;
    /// `new` is the new data from there on, `base` the whole base.
    #[allow(clippy::too_many_arguments, clippy::many_single_char_names)]
    #[allow(clippy::disallowed_methods)] // encoder: the matches of one position, at most a few a side
    pub(crate) fn matches(
        &self,
        (base, new): (&[u8], &[u8]),
        i: usize,
        target_floor: usize,
        (min_len, cap): (usize, usize),
        per_side: usize,
        steps: usize,
        out: &mut Vec<(usize, usize)>,
    ) {
        debug_assert!(cap >= min_len);
        if self.twins.is_empty() {
            self.matches_all(i, target_floor, min_len, (per_side, steps), out);
            return;
        }
        let Some((c, end)) = self.held_at(i) else {
            return;
        };
        let here = self.base_len + c;
        // In the text, the held stretch of `i` goes on with the next one: new matches end with it.
        let real = end - i;
        // Offers the suffix at text position `t` (`len` long as far as `cap`), then the twin of
        // a base position; whether the side has all it takes.
        let mut visit = |t: usize, len: usize, twin: Option<(usize, usize)>, found: &mut usize, k: &mut usize| {
            let twin = if t < self.base_len {
                out.push((t, len));
                *found += 1;
                if *found == per_side {
                    return true;
                }
                match twin {
                    Some(twin) if *k < steps => {
                        *k += 1;
                        twin
                    }
                    Some(_) => return true,
                    None => return false,
                }
            } else {
                twin.unwrap_or_default()
            };
            // A match as long as the array can tell goes on as far as the bytes agree, up to
            // the saturated lengths a whole array would tell.
            let (u, cut) = (twin.0, (twin.1 - twin.0).min(real));
            if u >= i || u < target_floor {
                return *found == per_side;
            }
            let mut len = len.min(cut);
            if len == cut {
                let from = |p: usize| new.get(p - target_floor + len..).unwrap_or_default();
                len = (len + crate::encode::match_len(from(u), from(i))).min(usize::from(u16::MAX));
            }
            if len >= min_len {
                out.push((self.base_len + u, len));
                *found += 1;
            }
            *found == per_side
        };
        // The neighbour at text position `t`: its length (if it can be offered) and twin. Lengths
        // fall with the distance from `here`, so one too short ends the side.
        let neighbour = |t: usize| -> Option<Neighbour> {
            if t < self.base_len {
                let len = self.common(base, here, t, cap);
                return (len >= min_len).then(|| (Some(len), self.twin(t)));
            }
            let held = self.held_position(t - self.base_len);
            if held.0 < i && held.0 >= target_floor {
                let len = self.common(base, here, t, cap);
                return (len >= min_len).then_some((Some(len), Some(held)));
            }
            Some((None, None))
        };
        for side in [false, true] {
            let (mut found, mut k) = (0, 0);
            for at in r_side(self.rank[c] as usize, side, self.sa.len()) {
                if k >= steps {
                    break;
                }
                let t = self.sa[at] as usize;
                let Some((len, twin)) = neighbour(t) else { break };
                k += 1;
                if let Some(len) = len
                    && visit(t, len, twin, &mut found, &mut k)
                {
                    break;
                }
            }
        }
    }

    /// [`SaIndex::matches`] where the array holds all of the new data.
    #[allow(clippy::disallowed_methods)] // encoder: the matches of one position, at most `per_side` a side
    fn matches_all(&self, i: usize, target_floor: usize, min_len: usize, (per_side, steps): (usize, usize), out: &mut Vec<(usize, usize)>) {
        let here = self.base_len + i;
        let floor = self.base_len + target_floor;
        let usable = |p: usize| p < here && (p < self.base_len || p >= floor);
        let r = self.rank[i] as usize;
        let mut len = usize::MAX;
        let mut found = 0;
        for (k, s) in (0..r).rev().enumerate() {
            len = len.min(self.lcp[s + 1] as usize);
            if len < min_len || k >= steps {
                break;
            }
            let p = self.sa[s] as usize;
            if usable(p) {
                out.push((p, len));
                found += 1;
                if found == per_side {
                    break;
                }
            }
        }
        len = usize::MAX;
        found = 0;
        for (k, s) in (r + 1..self.sa.len()).enumerate() {
            len = len.min(self.lcp[s] as usize);
            if len < min_len || k >= steps {
                break;
            }
            let p = self.sa[s] as usize;
            if usable(p) {
                out.push((p, len));
                found += 1;
                if found == per_side {
                    break;
                }
            }
        }
    }
}

/// A neighbour in the array: its length (if it can be offered) and its twin, or the new
/// position it stands for.
type Neighbour = (Option<usize>, Option<(usize, usize)>);

/// The ranks on one side of `r` among `n`, nearest first: below it, or (`after`) above it.
fn r_side(r: usize, after: bool, n: usize) -> impl Iterator<Item = usize> {
    let (below, above) = if after { (0..0, r + 1..n) } else { (0..r, 0..0) };
    below.rev().chain(above)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An input whose arrays (4 bytes a byte) pass what a `Vec` holds is left without the index
    /// (32-bit targets: 512 MiB, within the configurable 1023 MiB; it panicked with "capacity
    /// overflow"). Address space only.
    #[cfg(target_pointer_width = "32")]
    #[test]
    fn inputs_whose_arrays_a_vec_cannot_hold_have_no_index() {
        assert!(SaIndex::build(&alloc::vec![0; 1 << 29], &[], &[], usize::MAX).is_none());
    }

    #[test]
    fn anchors_as_scanned_one_by_one() {
        let mut state = 0x1234_5678_9abc_def1u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for letters in [2, 4, 256] {
            let mut data: Vec<u8> = (0..20_000).map(|_| (next() % letters).to_le_bytes()[0]).collect();
            data[5_000..6_000].fill(0);
            let one = |p: usize| anchor_hash(word_at(&data, p)) < ANCHOR_LIMIT;
            for end in [data.len(), 9_999, 7] {
                for i in 0..end.min(3_000) {
                    assert_eq!(next_anchor(&data, i, end), (i..end.saturating_sub(7)).find(|&p| one(p)), "{i} {end}");
                }
            }
            let anchors = Anchors::new(&data);
            for p in (0..data.len() - 7).filter(|&p| one(p)) {
                let first = data.windows(8).position(|w| w == &data[p..p + 8]);
                assert_eq!(anchors.find(word_at(&data, p)), first);
            }
        }
    }

    /// [`SaIndex::matches`] as it was with an array of common prefix lengths (`lcp[s]`: of the
    /// suffixes at ranks `s - 1` and `s`, saturated), for comparison.
    #[allow(clippy::too_many_arguments)]
    fn with_prefix_lengths(sa: &SaIndex, lcp: &[u16], new: &[u8], i: usize, target_floor: usize, min_len: usize, (per_side, steps): (usize, usize)) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        if sa.twins.is_empty() {
            let here = sa.base_len + i;
            let floor = sa.base_len + target_floor;
            let usable = |p: usize| p < here && (p < sa.base_len || p >= floor);
            let r = sa.rank[i] as usize;
            for side in [false, true] {
                let (mut len, mut found) = (usize::MAX, 0);
                for (k, s) in r_side(r, side, sa.sa.len()).enumerate() {
                    len = len.min(lcp[if side { s } else { s + 1 }] as usize);
                    if len < min_len || k >= steps {
                        break;
                    }
                    let p = sa.sa[s] as usize;
                    if usable(p) {
                        out.push((p, len));
                        found += 1;
                        if found == per_side {
                            break;
                        }
                    }
                }
            }
            return out;
        }
        let Some((c, end)) = sa.held_at(i) else { return out };
        let real = end - i;
        let mut visit = |t: usize, len: usize, found: &mut usize, k: &mut usize| {
            let twin = if t < sa.base_len {
                out.push((t, len));
                *found += 1;
                if *found == per_side {
                    return true;
                }
                match sa.twin(t) {
                    Some(twin) if *k < steps => {
                        *k += 1;
                        twin
                    }
                    Some(_) => return true,
                    None => return false,
                }
            } else {
                sa.held_position(t - sa.base_len)
            };
            let (u, cut) = (twin.0, (twin.1 - twin.0).min(real));
            let mut len = len.min(cut);
            if len == cut && u < i && u >= target_floor {
                let from = |p: usize| new.get(p - target_floor + len..).unwrap_or_default();
                len = (len + crate::encode::match_len(from(u), from(i))).min(usize::from(u16::MAX));
            }
            if u < i && u >= target_floor && len >= min_len {
                out.push((sa.base_len + u, len));
                *found += 1;
            }
            *found == per_side
        };
        let r = sa.rank[c] as usize;
        for side in [false, true] {
            let (mut len, mut found, mut k) = (usize::MAX, 0, 0);
            for s in r_side(r, side, sa.sa.len()) {
                len = len.min(lcp[if side { s } else { s + 1 }] as usize);
                if len < min_len || k >= steps {
                    break;
                }
                k += 1;
                if visit(sa.sa[s] as usize, len, &mut found, &mut k) {
                    break;
                }
            }
        }
        out
    }

    /// Searches comparing bytes offer what searches over an array of prefix lengths offered,
    /// with the lengths the callers read (up to the cap): on random, two-letter, periodic and
    /// edited texts, with and without stretches left out, from window floors on.
    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn matches_as_with_prefix_lengths() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut texts: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for letters in [256u64, 8, 2] {
            let base: Vec<u8> = (0..20_000).map(|_| (next() % letters) as u8).collect();
            let mut new = base.clone();
            for at in [3_000, 9_000, 15_000] {
                for b in &mut new[at..at + 30] {
                    *b = (next() % letters) as u8;
                }
            }
            texts.push((base, new));
        }
        let periodic: Vec<u8> = b"abcabcabd".iter().cycle().take(15_000).copied().collect();
        texts.push((periodic.clone(), periodic.iter().rev().copied().collect()));
        for (base, new) in &texts {
            let prefix = crate::encode::match_len(base, new);
            let suffix = crate::encode::common_suffix(&base[prefix..], &new[prefix..]);
            for left in [Vec::new(), unchanged(base, new, (prefix, suffix), MAX_INPUT)] {
                let sa = SaIndex::build(base, new, &left, MAX_INPUT).expect("a small input");
                // The text as the array holds it, and its prefix lengths.
                let held: &[u8] = if left.is_empty() { new } else { &sa.held_text };
                let text: Vec<u8> = base.iter().chain(held).copied().collect();
                let lcp: Vec<u16> = (0..sa.sa.len())
                    .map(|s| {
                        if s == 0 {
                            return 0;
                        }
                        let (x, y) = (&text[sa.sa[s - 1] as usize..], &text[sa.sa[s] as usize..]);
                        u16::try_from(crate::encode::match_len(x, y)).unwrap_or(u16::MAX)
                    })
                    .collect();
                if left.is_empty() {
                    assert_eq!(sa.lcp, lcp, "prefix lengths are the bytes' (also across the join)");
                }
                let mut out = Vec::new();
                for floor in [0, 7_777] {
                    for (min_len, cap) in [(4, 4), (6, 16), (3, 300)] {
                        for (per_side, steps) in [(1, 8), (4, 64)] {
                            for i in (floor..new.len()).step_by(7) {
                                out.clear();
                                sa.matches((base, &new[floor..]), i, floor, (min_len, cap), per_side, steps, &mut out);
                                let was = with_prefix_lengths(&sa, &lcp, &new[floor..], i, floor, min_len, (per_side, steps));
                                let cut = |v: &[(usize, usize)]| v.iter().map(|&(p, len)| (p, len.min(cap))).collect::<Vec<_>>();
                                assert_eq!(cut(&out), cut(&was), "{i} {floor} {min_len} {cap} {per_side} {} held", left.len());
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn matches_without_unchanged_stretches_hold() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        // Few letters, so that matches cross the edits and the stretches left out.
        let base: Vec<u8> = (0..60_000).map(|_| b"abcdefgh"[(next() % 8) as usize]).collect();
        let mut new = base.clone();
        for at in [9_000, 30_000, 47_000] {
            for b in &mut new[at..at + 40] {
                *b = b'x' + (next() % 3) as u8;
            }
        }
        let prefix = crate::encode::match_len(&base, &new);
        let suffix = crate::encode::common_suffix(&base[prefix..], &new[prefix..]);
        let left = unchanged(&base, &new, (prefix, suffix), MAX_INPUT);
        assert!(left.len() >= 3, "{left:?}");
        let sa = SaIndex::build(&base, &new, &left, MAX_INPUT).expect("a small input");
        let mut out = Vec::new();
        let mut targets = 0;
        for i in 0..new.len() {
            out.clear();
            sa.matches((&base, &new), i, 0, (4, 64), 4, 64, &mut out);
            for &(p, len) in &out {
                assert!(len >= 4);
                if p >= base.len() {
                    let p = p - base.len();
                    assert!(p < i && new[p..p + len] == new[i..i + len], "{i} {p} {len}");
                    targets += 1;
                }
            }
        }
        assert!(targets > 0);
    }

    /// Release review 1 SF-6: inputs crafted so every 8-byte window hashes below `ANCHOR_LIMIT`
    /// (both repeating patterns and distinct words) must keep `Anchors` memory bounded rather than
    /// sizing the table to `O(base.len())` slots (16 bytes each).
    #[test]
    fn anchors_bound_table_size_on_dense_inputs() {
        // 1. Find a 2-byte pattern [a, b] where both 8-byte rotations are anchors.
        let (a, b) = (0u8..=255)
            .flat_map(|x| (0u8..=255).map(move |y| (x, y)))
            .find(|&(x, y)| {
                x != y
                    && anchor_hash(u64::from_le_bytes([x, y, x, y, x, y, x, y])) < ANCHOR_LIMIT
                    && anchor_hash(u64::from_le_bytes([y, x, y, x, y, x, y, x])) < ANCHOR_LIMIT
            })
            .expect("pair with both rotations hashing below ANCHOR_LIMIT");
        let repeating: Vec<u8> = [a, b].into_iter().cycle().take(1 << 18).collect();
        let rep_anchors = Anchors::new(&repeating);
        assert!(
            rep_anchors.slots.len() <= repeating.len() / 8,
            "repeating 2-byte anchor pattern allocated {} slots for {} B",
            rep_anchors.slots.len(),
            repeating.len()
        );
        // Both distinct anchor words must still be found at their first occurrences (0 and 1).
        assert_eq!(rep_anchors.find(word_at(&repeating, 0)), Some(0));
        assert_eq!(rep_anchors.find(word_at(&repeating, 1)), Some(1));

        // 2. Build a 128 KiB buffer where every sliding 8-byte window hashes below ANCHOR_LIMIT
        //    and almost all windows are distinct.
        let mut dense = vec![0u8; 8];
        let mut seed = 1u32;
        while dense.len() < 1 << 17 {
            let tail = &dense[dense.len() - 7..];
            let mut chosen = None;
            for step in 0..256u32 {
                let cand = ((seed.wrapping_add(step)) & 0xff) as u8;
                let w = u64::from_le_bytes([tail[0], tail[1], tail[2], tail[3], tail[4], tail[5], tail[6], cand]);
                if anchor_hash(w) < ANCHOR_LIMIT {
                    chosen = Some(cand);
                    break;
                }
            }
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            dense.push(chosen.unwrap_or(0));
        }
        let dense_anchors = Anchors::new(&dense);
        assert!(
            dense_anchors.slots.len() <= dense.len() / 4,
            "dense distinct anchors allocated {} slots for {} B",
            dense_anchors.slots.len(),
            dense.len()
        );
    }
}
