//! The core encoder: the parse of the new data against the base and itself, and the codings of
//! its operations. Parts: [`config`] (what a level does), [`index`] (hash indexes), [`pool`]
//! (memory reused across encodes), [`parse`] (the parsers), [`shared`] (one encode's shared
//! state and its segments), [`ops`] (operations after the parse), [`classify`] (what data looks
//! like), [`price`] (choosing a coding by size and decoding time), [`write`] (the layouts).

use crate::prelude::*;
use crate::codec::{
    DIAGONAL, InlineModels, LiteralMode, MIN_BASE_COPY, MIN_TARGET_COPY, Model, OLDER_TARGETS, PricedModel, REPS, Src,
    State,
};
use crate::model::LitCoder;
use crate::rc::Encoder;

mod config;
mod index;
mod pool;
mod parse;
mod shared;
mod ops;
mod classify;
mod price;
mod write;
// The parts above, split by topic: their items are used here and by each other as in one file.
#[allow(clippy::wildcard_imports)]
pub(crate) use self::{config::*, index::*, pool::*, parse::*, shared::*, ops::*, classify::*, price::*, write::*};

const BASE_HASH_LEN: usize = 6;

#[inline]
fn read_u64(data: &[u8], at: usize) -> u64 {
    if let Some(bytes) = data.get(at..at + 8) {
        return u64::from_le_bytes(bytes.try_into().unwrap_or_default());
    }
    let mut word = [0u8; 8];
    let end = (at + 8).min(data.len());
    word[..end - at].copy_from_slice(&data[at..end]);
    u64::from_le_bytes(word)
}

/// The bits in which two 16-byte blocks differ.
#[inline(always)]
fn diff16(a: &[u8], b: &[u8]) -> u128 {
    u128::from_le_bytes(a.try_into().unwrap_or_default()) ^ u128::from_le_bytes(b.try_into().unwrap_or_default())
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn match_len(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut len = 0;
    // A short first word decides most calls; long matches go on 32 bytes at a time.
    if n >= 8 {
        let x = u64::from_le_bytes(a[..8].try_into().unwrap_or_default())
            ^ u64::from_le_bytes(b[..8].try_into().unwrap_or_default());
        if x != 0 {
            return (x.trailing_zeros() / 8) as usize;
        }
        len = 8;
        let (wa, _) = a[8..n].as_chunks::<32>();
        let (wb, _) = b[8..n].as_chunks::<32>();
        for (x, y) in wa.iter().zip(wb) {
            let (lo, hi) = (diff16(&x[..16], &y[..16]), diff16(&x[16..], &y[16..]));
            if lo | hi != 0 {
                let at = if lo == 0 { 128 + hi.trailing_zeros() } else { lo.trailing_zeros() };
                return len + (at / 8) as usize;
            }
            len += 32;
        }
    }
    while len + 8 <= n {
        let x = u64::from_le_bytes(a[len..len + 8].try_into().unwrap_or_default())
            ^ u64::from_le_bytes(b[len..len + 8].try_into().unwrap_or_default());
        if x != 0 {
            return len + (x.trailing_zeros() / 8) as usize;
        }
        len += 8;
    }
    while len < n && a[len] == b[len] {
        len += 1;
    }
    len
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn common_suffix(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let (a, b) = (&a[a.len() - n..], &b[b.len() - n..]);
    let mut len = 0;
    if n >= 8 {
        let x = u64::from_le_bytes(a[n - 8..].try_into().unwrap_or_default())
            ^ u64::from_le_bytes(b[n - 8..].try_into().unwrap_or_default());
        if x != 0 {
            return (x.leading_zeros() / 8) as usize;
        }
        len = 8;
        let (_, wa) = a[..n - 8].as_rchunks::<32>();
        let (_, wb) = b[..n - 8].as_rchunks::<32>();
        for (x, y) in wa.iter().rev().zip(wb.iter().rev()) {
            let (lo, hi) = (diff16(&x[..16], &y[..16]), diff16(&x[16..], &y[16..]));
            if lo | hi != 0 {
                let at = if hi == 0 { 128 + lo.leading_zeros() } else { hi.leading_zeros() };
                return len + (at / 8) as usize;
            }
            len += 32;
        }
    }
    while len + 8 <= n {
        let x = u64::from_le_bytes(a[n - len - 8..n - len].try_into().unwrap_or_default())
            ^ u64::from_le_bytes(b[n - len - 8..n - len].try_into().unwrap_or_default());
        if x != 0 {
            return len + (x.leading_zeros() / 8) as usize;
        }
        len += 8;
    }
    len + a[..n - len]
        .iter()
        .rev()
        .zip(b[..n - len].iter().rev())
        .take_while(|(x, y)| x == y)
        .count()
}

#[cfg(ndelta_research)]
#[doc(hidden)]
#[allow(clippy::format_collect, clippy::cast_possible_wrap)]
pub mod stats {
    use crate::prelude::*;
    use core::cell::RefCell;

    thread_local! {
        static BITS: RefCell<[u64; 32]> = const { RefCell::new([0; 32]) };
    }

    thread_local! {
        static PROBS: RefCell<Vec<(u64, u64)>> = const { RefCell::new(Vec::new()) };
    }

    /// Accumulates the probabilities a model ended with, for training priors.
    pub(crate) fn record_probs(probs: &[u16]) {
        PROBS.with(|acc| {
            let mut acc = acc.borrow_mut();
            #[allow(clippy::disallowed_methods)] // research builds only: one a probability of a model
            acc.resize(probs.len(), (0, 0));
            for (a, &p) in acc.iter_mut().zip(probs) {
                let count = u64::from(p >> 12);
                if count > 0 {
                    a.0 += u64::from((p & 0xfff) ^ 0x800) * count;
                    a.1 += count;
                }
            }
        });
    }

    /// Weighted mean of the recorded probabilities, 0 where nothing was seen.
    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub fn take_priors() -> Vec<u16> {
        PROBS.with(|acc| {
            acc.borrow()
                .iter()
                .map(|&(sum, n)| {
                    if n >= 8 {
                        (sum / n).clamp(32, 4064) as u16
                    } else {
                        0
                    }
                })
                .collect()
        })
    }

    thread_local! {
        static LITERALS: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    thread_local! {
        static OPS: RefCell<String> = const { RefCell::new(String::new()) };
    }

    /// Records the chosen operations as text lines: `L <run> <byte before> <hex bytes> <byte
    /// before that>` for literal runs,
    /// `C <kind> <len> <signed distance> <base offset> <byte before>` for copies, kind being
    /// r0..r3, d (diagonal), b (base, distance from the cursor) or t (target, distance back),
    /// and `E <last byte>` at the end.
    pub(crate) fn dump_ops(new: &[u8], ops: &[(Option<crate::codec::Src>, usize)], cursor: usize) {
        use crate::codec::{DIAGONAL, Src, State};
        use core::fmt::Write;
        let mut st = State::at(cursor);
        let mut text = String::new();
        let mut i = 0;
        for &(src, len) in ops {
            match src {
                None => {
                    let hex: String = new[i..i + len].iter().map(|b| format!("{b:02x}")).collect();
                    let before = if i == 0 { 0 } else { new[i - 1] };
                    let earlier = if i < 2 { 0 } else { new[i - 2] };
                    let _ = writeln!(text, "L {len} {before:02x} {hex} {earlier:02x}");
                    for _ in 0..len {
                        st.push_literal();
                    }
                }
                Some(src) => {
                    let (kind, dist) = match src {
                        Src::Rep(DIAGONAL) => ("d".to_owned(), 0i64),
                        Src::Rep(k) => (format!("r{k}"), 0),
                        Src::Base(o) => ("b".to_owned(), o as i64 - st.reps[0] as i64),
                        Src::Target(d) => ("t".to_owned(), d as i64),
                    };
                    let at = st.base_offset(src).map_or(-1, |o| o as i64);
                    let before = if i == 0 { 0 } else { new[i - 1] };
                    let _ = writeln!(text, "C {kind} {len} {dist} {at} {before:02x}");
                    st.apply(src, len);
                }
            }
            i += len;
        }
        let _ = writeln!(text, "E {:02x}", new.last().copied().unwrap_or(0));
        #[allow(clippy::disallowed_methods)] // research builds only: the operations traced
        OPS.with(|o| o.borrow_mut().push_str(&text));
    }

    /// Operation lines recorded since the last call.
    #[must_use]
    pub fn take_ops() -> String {
        OPS.with(|o| core::mem::take(&mut *o.borrow_mut()))
    }

    thread_local! {
        static OP_LOG: RefCell<Vec<(u32, u32, f32)>> = const { RefCell::new(Vec::new()) };
    }

    /// Records an inline coding's operation: position, copy length (0: a literal) and coded
    /// bits; `u32::MAX` and the new data's length start a coding.
    pub(crate) fn op_log(at: u32, len: u32, bits: f64) {
        #[allow(clippy::cast_possible_truncation)]
        #[allow(clippy::disallowed_methods)] // research builds only: a record a piece, op or symbol traced
        OP_LOG.with(|l| l.borrow_mut().push((at, len, bits as f32)));
    }

    /// Operations `op_log` recorded since the last call.
    #[must_use]
    pub fn take_op_log() -> Vec<(u32, u32, f32)> {
        OP_LOG.with(|l| core::mem::take(&mut *l.borrow_mut()))
    }

    pub(crate) fn literal_byte(b: u8) {
        #[allow(clippy::disallowed_methods)] // research builds only: a record a piece, op or symbol traced
        LITERALS.with(|l| l.borrow_mut().push(b));
    }

    /// Literal bytes emitted since the last call.
    #[must_use]
    pub fn take_literals() -> Vec<u8> {
        LITERALS.with(|l| core::mem::take(&mut *l.borrow_mut()))
    }

    pub(crate) fn add(slot: usize, price: u32) {
        BITS.with(|b| b.borrow_mut()[slot] += u64::from(price));
    }

    /// Accumulated price statistics in bits: literals, copies, then per copy kind
    /// (rep0, rep, base, target) flags/distance/length, then copy counts per kind.
    #[must_use]
    pub fn take() -> [u64; 32] {
        BITS.with(|b| core::mem::take(&mut *b.borrow_mut()).map(|x| x >> crate::rc::PRICE_FRAC))
    }
}

#[cfg(test)]
mod tests {
    use crate::prelude::*;
    use super::{BaseIndex, Config, MAX_INDEXED, MAX_SLOTS_LOG2, MIN_BASE_COPY, NEAR_BATCH, REPEAT_LEN, SA_BUDGET, TargetIndex};

    /// Inside a layer that expanded its input, levels 4-6 (the configurations with the suffix
    /// array) build it over at most the input and `SA_BUDGET` more; plain inputs and the text
    /// array of levels 2 and 3 keep the whole limit.
    #[test]
    fn an_expansion_bounds_the_suffix_array() {
        let whole = crate::sa::MAX_INPUT;
        for level in [5, 6] {
            assert_eq!(Config::level(level).with_expansion(0, SA_BUDGET).sa_max(), whole);
            assert_eq!(Config::level(level).with_expansion(1 << 20, SA_BUDGET).sa_max(), (1 << 20) + SA_BUDGET);
            assert_eq!(Config::level(level).with_expansion((3 << 20) - 1, SA_BUDGET).sa_max(), (2 << 20) + SA_BUDGET);
            assert_eq!(Config::level(level).with_expansion(whole, SA_BUDGET).sa_max(), whole);
        }
        assert_eq!(Config::level(3).with_expansion(1 << 20, SA_BUDGET).sa_max(), whole);
    }

    /// Level 4 refuses a smaller body beyond its cap of the fastest, unless it is the default
    /// level's (`chosen_body_with`): lazydocker x64's level 3 body at 1.66x level 4's own.
    #[test]
    fn the_default_levels_body_is_never_refused_for_its_time() {
        let cfg = Config::level(5).single();
        let bodies = [(290_267, 107_620_341), (98_098, 178_522_814)];
        assert_eq!(cfg.chosen_body(&bodies, 0), Some(0));
        assert_eq!(cfg.chosen_body_with(&bodies, 0, Some(1)), Some(1));
        // A smaller body that is not the default level's stays refused.
        assert_eq!(cfg.chosen_body_with(&bodies, 0, Some(0)), Some(0));
    }

    /// `repeats_before` finds a sample's bytes copied to any earlier start, whatever its
    /// distance from the positions read, and nothing in data that does not repeat.
    #[test]
    fn repeats_found_at_any_start() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut data: Vec<u8> = (0..1 << 16)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[0]
            })
            .collect();
        let fresh: Vec<usize> = (0..40).map(|k| 1000 + k * 1500).collect();
        assert_eq!(super::repeats_before(&data, &fresh, REPEAT_LEN), 0);
        // Each sample's bytes copied before it, to starts of every remainder.
        let samples: Vec<usize> = (0..40).map(|k| 4000 + k * 1500).collect();
        for (k, &i) in samples.iter().enumerate() {
            let from = 100 + k * 97;
            data.copy_within(i..i + REPEAT_LEN, from);
        }
        assert_eq!(super::repeats_before(&data, &samples, REPEAT_LEN), samples.len());
        // A copy one byte short is not a repeat.
        data[100 + REPEAT_LEN - 1] ^= 1;
        assert_eq!(super::repeats_before(&data, &samples, REPEAT_LEN), samples.len() - 1);
        assert_eq!(super::repeats_before(&data, &samples[..1], REPEAT_LEN), 0);
    }

    /// Direct inserts fill a table exactly as batched ones and one position at a time do:
    /// strides with and without the `far` positions left out, tags, all bucket widths.
    #[test]
    fn direct_inserts_match() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let data: Vec<u8> = (0..20_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                b"abcdefgh"[(state % 8) as usize]
            })
            .collect();
        let same_slots = |a: &BaseIndex, b: &BaseIndex| {
            let (ma, mb) = (a.value_mask(), b.value_mask());
            a.slots.len() == b.slots.len()
                && a.slots.iter().zip(&b.slots).all(|(&sa, &sb)| {
                    let va = (sa & ma).checked_sub(a.floor).filter(|&v| v > 0).map(|v| (sa & a.tag_mask, v));
                    let vb = (sb & mb).checked_sub(b.floor).filter(|&v| v > 0).map(|v| (sb & b.tag_mask, v));
                    va == vb
                })
        };
        for (dense, far) in [(1, 8), (1, 2), (4, 16), (3, 10), (2, usize::MAX), (5, 7)] {
            for tags in [false, true] {
                for (start, end) in [(0, 512), (513, 4000), (19_000, 20_000), (7, 7)] {
                    let mut direct = BaseIndex::with_tags(4096, 4, data.len(), tags, MAX_SLOTS_LOG2);
                    let mut batched = BaseIndex::with_tags(4096, 4, data.len(), tags, MAX_SLOTS_LOG2);
                    assert!(direct.insert_direct(&data, (start, end), dense, far));
                    for from in (start..end).step_by(NEAR_BATCH * dense) {
                        batched.insert_block(&data, (from, (from + NEAR_BATCH * dense).min(end)), dense, far);
                    }
                    let same = (0..data.len() - 8).all(|p| direct.bucket(&data, p).eq(batched.bucket(&data, p)));
                    assert!(same, "{dense} {far} {tags} {start}");
                    for span in [4096, 1 << 17] {
                        let mut spaced = BaseIndex::with_tags(span, 4, data.len(), tags, MAX_SLOTS_LOG2);
                        let mut batched = BaseIndex::with_tags(span, 4, data.len(), tags, MAX_SLOTS_LOG2);
                        assert!(spaced.insert_spaced(&data, (start, end), dense, far));
                        for from in (start..end).step_by(NEAR_BATCH * dense) {
                            batched.insert_block(&data, (from, (from + NEAR_BATCH * dense).min(end)), dense, far);
                        }
                        assert!(same_slots(&spaced, &batched), "{dense} {far} {tags} {start} {span}");
                    }
                }
            }
        }
        for (ways, span) in [1, 2, 4, 8].into_iter().flat_map(|ways| [(ways, 2048), (ways, 1 << 17)]) {
            let mut direct = TargetIndex::new(span, ways, data.len(), MAX_SLOTS_LOG2);
            let mut single = TargetIndex::new(span, ways, data.len(), MAX_SLOTS_LOG2);
            for range in [(1, 300), (300, 301), (5000, 4000), (19_990, 20_000)] {
                super::insert_path_range(&mut direct, &data, range);
                for p in range.0..range.1 {
                    single.insert(&data, p);
                }
            }
            let same = direct.slots.len() == single.slots.len()
                && direct.slots.iter().zip(&single.slots).all(|(&sa, &sb)| {
                    sa.checked_sub(direct.floor).filter(|&v| v > 0) == sb.checked_sub(single.floor).filter(|&v| v > 0)
                });
            assert!(same, "{ways} {span}");
        }
    }

    /// Filling a table puts every position where inserting them one at a time does: tables in
    /// cache and larger, all bucket widths, tags, runs that reach the end of the data, data
    /// shorter than a key.
    #[test]
    fn fills_match_inserts() {
        let mut state = 0x6a09_e667_f3bc_c908u64;
        let data: Vec<u8> = (0..30_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                b"abcdefgh"[(state % 8) as usize]
            })
            .collect();
        let n = data.len();
        let runs = [(0, 3, 9000), (5, 1, 200), (n - 300, 1, 300), (n - 40, 7, 6)];
        for len in [n, 7, 3] {
            let data = &data[..len];
            for (ways, span, tags) in [1, 2, 4, 8, 3]
                .into_iter()
                .flat_map(|ways| [(ways, 1 << 10, false), (ways, 1 << 10, true), (ways, 1 << 17, false), (ways, 1 << 17, true)])
            {
                let mut filled = BaseIndex::with_tags(span, ways, len, tags, MAX_SLOTS_LOG2);
                let mut single = BaseIndex::with_tags(span, ways, len, tags, MAX_SLOTS_LOG2);
                filled.fill(data, &runs, 1);
                for &(start, step, count) in &runs {
                    for k in 0..count {
                        single.insert(data, start + k * step);
                    }
                }
                let (mf, ms) = (filled.value_mask(), single.value_mask());
                let same = filled.slots.len() == single.slots.len()
                    && filled.slots.iter().zip(&single.slots).all(|(&sa, &sb)| {
                        let va = (sa & mf).checked_sub(filled.floor).filter(|&v| v > 0).map(|v| (sa & filled.tag_mask, v));
                        let vb = (sb & ms).checked_sub(single.floor).filter(|&v| v > 0).map(|v| (sb & single.tag_mask, v));
                        va == vb
                    });
                assert!(same, "{len} {ways} {span} {tags}");
            }
        }
    }

    /// The share test is that of counting every sampled byte, UTF-8 validated in each sampled
    /// chunk: ASCII, other scripts, broken sequences, zero padding, sizes around the sampling.
    #[test]
    fn printable_share_is_exact() {
        use super::{TEXT_SAMPLE_CHUNK, TEXT_SAMPLE_CHUNKS};
        fn share(data: &[u8]) -> usize {
            let step = (data.len() / TEXT_SAMPLE_CHUNK / TEXT_SAMPLE_CHUNKS).max(1);
            let (mut printable, mut other) = (0, 0);
            for chunk in data.chunks(TEXT_SAMPLE_CHUNK).step_by(step) {
                let text = chunk.iter().filter(|&&b| (0x20..0x7f).contains(&b) || b"\t\n\r".contains(&b)).count();
                let high = chunk.iter().filter(|&&b| b >= 0x80).count();
                let text = if high > 0 && super::utf8(chunk) { text + high } else { text };
                printable += text;
                other += chunk.len() - text - chunk.iter().map(|&b| usize::from(b == 0)).sum::<usize>();
            }
            (printable * 100).checked_div(printable + other).unwrap_or(100)
        }
        let mut state = 0x243f_6a88_85a3_08d3u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let pieces: [&[u8]; 6] = ["Привет, мир! ".as_bytes(), b"plain text, line\n", b"\0\0\0\0", b"\xff\xfe\x80", "日本語".as_bytes(), b"\x01\x02\x7f\t"];
        for len in [0, 1, 700, 1023, 1024, 1025, 5000, 16 * 1024 + 7, 40_000, 300_001] {
            for mix in 0..12u64 {
                let mut data = Vec::with_capacity(len);
                while data.len() < len {
                    let r = next();
                    // Mostly one kind of text per sample, with some of the others in it.
                    let k = if r % 8 < 6 { (mix % 6) as usize } else { (r >> 8) as usize % 6 };
                    data.extend_from_slice(pieces[k]);
                }
                data.truncate(len);
                let want = share(&data);
                for at_least in [0, 1, 50, 69, 70, 71, 89, 90, 91, 100] {
                    assert_eq!(super::printable_at_least(&data, at_least), want >= at_least, "{len} {mix} {at_least} {want}");
                }
            }
        }
    }

    /// A reused table finds only what was inserted since, also once its floor would pass
    /// the largest slot value and it is cleared instead, with tags or without.
    #[test]
    fn reused_tables_start_empty() {
        let data: Vec<u8> = (0..4096u32).map(|i| (i * 7 % 251) as u8).collect();
        for len in [data.len(), MAX_INDEXED / 3, MAX_INDEXED / 300] {
            for round in 0..12 {
                let mut index = BaseIndex::with_tags(1024, 4, len, round % 3 != 0, MAX_SLOTS_LOG2);
                assert!(
                    (0..data.len() - 8).all(|p| index.bucket(&data, p).next().is_none()
                        && index.bucket_tagged(&data, p).next().is_none()),
                    "round {round}"
                );
                index.insert(&data, 100 + round);
                let found: Vec<usize> = index.bucket(&data, 100 + round).collect();
                assert_eq!(found, [100 + round]);
                assert!(index.bucket_tagged(&data, 100 + round).eq([100 + round]));
            }
        }
    }

    /// A tagged index holds the same positions as a plain one, alternating reused tables of
    /// both kinds, and its tagged lookups pass over only candidates that match fewer than
    /// `MIN_BASE_COPY` bytes, also in tables of fewer than 16 bits of buckets, whose
    /// candidates can start with the same `MIN_BASE_COPY` bytes.
    #[test]
    fn tags_keep_every_match() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        // Random bytes from a small alphabet: many repeats, many bucket collisions.
        let data: Vec<u8> = (0..1 << 16)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                b"abcdefghijklmnop"[(state >> 32) as usize % 16]
            })
            .collect();
        let runs = [(0, 3, (data.len() - 8) / 3)];
        let (mut kept, mut passed) = (0, 0);
        for (round, span) in [1 << 10, 1 << 10, 1 << 17, 1 << 17].into_iter().enumerate() {
            let mut plain = BaseIndex::new(span, 4, data.len(), MAX_SLOTS_LOG2);
            let mut tagged = BaseIndex::with_tags(span, 4, data.len(), round % 2 == 1, MAX_SLOTS_LOG2);
            plain.fill(&data, &runs, 1);
            tagged.fill(&data, &runs, 1);
            for i in (0..data.len() - 8).step_by(5) {
                let all: Vec<usize> = plain.bucket(&data, i).collect();
                assert_eq!(all, tagged.bucket(&data, i).collect::<Vec<_>>());
                let some: Vec<usize> = tagged.bucket_tagged(&data, i).collect();
                let matching = |p: &&usize| data[**p..**p + MIN_BASE_COPY] == data[i..i + MIN_BASE_COPY];
                assert!(all.iter().filter(matching).all(|p| some.contains(p)));
                assert!(some.iter().all(|p| all.contains(p)));
                kept += some.len();
                passed += all.len() - some.len();
            }
        }
        assert!(passed > kept / 4, "{passed} {kept}");
    }
}
