//! FSE on the encoding side, choosing as libzstd 1.5.7 does: table accuracy, normalized counts
//! (both of its methods), the table description, encoding tables, and cost estimates.

use alloc::vec;
use alloc::vec::Vec;

use super::Bits;

/// Smallest and largest table accuracy.
pub(crate) const MIN_LOG: u32 = 5;
pub(crate) const MAX_LOG: u32 = 12;
/// Accuracy when none is asked for.
const DEFAULT_LOG: u32 = 11;

/// Why counts could not be normalized (libzstd's `GENERIC` error).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Failed;

/// The highest set bit of `v` (nonzero).
pub(crate) fn high_bit(v: u32) -> u32 {
    v.ilog2()
}

/// The accuracy needed to represent a distribution of `total` symbols up to `max_symbol`.
fn min_log(total: usize, max_symbol: u32) -> u32 {
    let from_total = high_bit(total as u32) + 1;
    let from_symbols = high_bit(max_symbol) + 2;
    from_total.min(from_symbols)
}

/// The accuracy for `total` symbols up to `max_symbol`, at most `max_log`, lowered by
/// `minus` bits of the total's size (libzstd's `FSE_optimalTableLog_internal`).
pub(crate) fn optimal_log_minus(max_log: u32, total: usize, max_symbol: u32, minus: u32) -> u32 {
    // The subtraction wraps for tiny totals, as libzstd's unsigned arithmetic does.
    let from_total = high_bit((total - 1) as u32).wrapping_sub(minus);
    let mut log = if max_log == 0 { DEFAULT_LOG } else { max_log };
    let least = min_log(total, max_symbol);
    if from_total < log {
        log = from_total;
    }
    if least > log {
        log = least;
    }
    log.clamp(MIN_LOG, MAX_LOG)
}

/// [`optimal_log_minus`] with libzstd's usual two bits.
pub(crate) fn optimal_log(max_log: u32, total: usize, max_symbol: u32) -> u32 {
    optimal_log_minus(max_log, total, max_symbol, 2)
}

/// Thresholds of the fractional part above which a small probability rounds up.
const ROUND_UP: [u64; 8] = [0, 473_195, 504_333, 520_860, 550_000, 700_000, 750_000, 830_000];

/// Normalizes `count` (of `total` symbols, up to `max_symbol`) to sum to `1 << log`; rare
/// symbols get −1 when `low_prob` holds, else 1. Returns `None` when one symbol is all of them.
#[allow(clippy::disallowed_methods)] // tables of 2^9 states and 256 counts at most
pub(crate) fn normalize(count: &[u32], total: usize, max_symbol: u32, log: u32, low_prob: bool) -> Result<Option<Vec<i16>>, Failed> {
    let log = if log == 0 { DEFAULT_LOG } else { log };
    if !(MIN_LOG..=MAX_LOG).contains(&log) || log < min_log(total, max_symbol) {
        return Err(Failed);
    }
    let rare: i16 = if low_prob { -1 } else { 1 };
    let scale = 62 - log;
    // No symbols (a total of 0) return below before the step is used.
    let step = (1u64 << 62) / (total as u64).max(1);
    let v_step = 1u64 << (scale - 20);
    let mut left = 1i32 << log;
    let mut largest = 0usize;
    let mut largest_p = 0i16;
    let low = (total >> log) as u32;
    let mut norm = vec![0i16; max_symbol as usize + 1];
    for (s, (&c, n)) in count[..=max_symbol as usize].iter().zip(&mut norm).enumerate() {
        if c as usize == total {
            return Ok(None);
        }
        if c == 0 {
            continue;
        }
        if c <= low {
            *n = rare;
            left -= 1;
        } else {
            let scaled = u64::from(c).wrapping_mul(step);
            let mut p = (scaled >> scale) as i16;
            if p < 8 {
                let beat = v_step * ROUND_UP[p as usize % 8];
                p += i16::from(scaled - ((p as u64) << scale) > beat);
            }
            if p > largest_p {
                largest_p = p;
                largest = s;
            }
            *n = p;
            left -= i32::from(p);
        }
    }
    if -left >= i32::from(norm[largest] >> 1) {
        normalize_slow(&mut norm, log, count, total, max_symbol, rare)?;
    } else {
        norm[largest] += left as i16;
    }
    Ok(Some(norm))
}

/// libzstd's second method, for when rounding took too much from the most frequent symbol.
fn normalize_slow(norm: &mut [i16], log: u32, count: &[u32], total: usize, max_symbol: u32, rare: i16) -> Result<(), Failed> {
    const UNSET: i16 = -2;
    let mut total = total;
    let mut given = 0u32;
    let low = (total >> log) as u32;
    let mut low_one = ((total * 3) >> (log + 1)) as u32;
    let count = &count[..=max_symbol as usize];
    let norm = &mut norm[..count.len()];
    for (&c, n) in count.iter().zip(norm.iter_mut()) {
        if c == 0 {
            *n = 0;
        } else if c <= low {
            *n = rare;
            given += 1;
            total -= c as usize;
        } else if c <= low_one {
            *n = 1;
            given += 1;
            total -= c as usize;
        } else {
            *n = UNSET;
        }
    }
    let mut to_give = (1u32 << log) - given;
    if to_give == 0 {
        return Ok(());
    }
    if (total / to_give as usize) as u64 > u64::from(low_one) {
        low_one = ((total * 3) / (to_give as usize * 2)) as u32;
        for (&c, n) in count.iter().zip(norm.iter_mut()) {
            if *n == UNSET && c <= low_one {
                *n = 1;
                given += 1;
                total -= c as usize;
            }
        }
        to_give = (1u32 << log) - given;
    }
    if given == max_symbol + 1 {
        // Everything is rare: the rest goes to the most frequent symbol (the first of them).
        let (mut best, mut best_count) = (0usize, 0u32);
        for (s, &c) in count.iter().enumerate() {
            if c > best_count {
                best = s;
                best_count = c;
            }
        }
        if let Some(n) = norm.get_mut(best) {
            *n += to_give as i16;
        }
        return Ok(());
    }
    if total == 0 {
        while to_give > 0 {
            for n in norm.iter_mut().filter(|n| **n > 0) {
                if to_give == 0 {
                    break;
                }
                to_give -= 1;
                *n += 1;
            }
        }
        return Ok(());
    }
    let v_log = 62 - u64::from(log);
    let mid = (1u64 << (v_log - 1)) - 1;
    let r_step = ((1u64 << v_log).wrapping_mul(u64::from(to_give)).wrapping_add(mid)) / u64::from(total as u32);
    let mut acc = mid;
    for (&c, n) in count.iter().zip(norm.iter_mut()) {
        if *n == UNSET {
            let end = acc.wrapping_add(u64::from(c).wrapping_mul(r_step));
            let weight = (end >> v_log) as u32 - (acc >> v_log) as u32;
            if weight < 1 {
                return Err(Failed);
            }
            *n = weight as i16;
            acc = end;
        }
    }
    Ok(())
}

/// Writes the description of `norm` (accuracy `log`) as zstd's table headers have it.
pub(crate) fn write_counts(out: &mut Vec<u8>, norm: &[i16], log: u32) {
    let mut w = Bits::new();
    let alphabet = norm.len();
    w.add(u64::from(log - MIN_LOG), 4);
    let mut remaining = (1i32 << log) + 1;
    let mut threshold = 1i32 << log;
    let mut bits = log + 1;
    let mut symbol = 0usize;
    let mut previous_zero = false;
    while symbol < alphabet && remaining > 1 {
        if previous_zero {
            let mut start = symbol;
            while symbol < alphabet && norm[symbol] == 0 {
                symbol += 1;
            }
            if symbol == alphabet {
                break;
            }
            while symbol >= start + 24 {
                start += 24;
                w.add(0xFFFF, 16);
            }
            while symbol >= start + 3 {
                start += 3;
                w.add(3, 2);
            }
            w.add((symbol - start) as u64, 2);
        }
        // Below `alphabet` (the loop's test, or the zeros skipped short of it).
        let Some(&n) = norm.get(symbol) else { break };
        let mut c = i32::from(n);
        symbol += 1;
        let max = 2 * threshold - 1 - remaining;
        remaining -= c.abs();
        c += 1;
        if c >= threshold {
            c += max;
        }
        w.add(c as u64, bits - u32::from(c < max));
        previous_zero = c == 1;
        while remaining < threshold {
            bits -= 1;
            threshold >>= 1;
        }
    }
    w.finish_plain(out);
}

/// An encoding table: next states by symbol, and each symbol's transform.
#[derive(Clone, Debug)]
pub(crate) struct CTable {
    pub(crate) log: u32,
    /// The largest symbol it was built for.
    pub(crate) max_symbol: u32,
    states: Vec<u16>,
    /// (bits-out delta, find-state delta) per symbol.
    transform: Vec<(u32, i32)>,
}

impl CTable {
    /// The table of `norm` at accuracy `log`.
    #[allow(clippy::disallowed_methods)] // tables of 2^9 states and 256 counts at most
    pub(crate) fn new(norm: &[i16], log: u32) -> Self {
        let size = 1usize << log;
        let mask = size - 1;
        let step = (size >> 1) + (size >> 3) + 3;
        let mut symbols = vec![0u8; size];
        let mut cumul = vec![0usize; norm.len() + 1];
        let mut high = size - 1;
        for (s, &n) in norm.iter().enumerate() {
            if n == -1 {
                cumul[s + 1] = cumul[s] + 1;
                symbols[high] = s as u8;
                high = high.wrapping_sub(1);
            } else {
                cumul[s + 1] = cumul[s] + n as usize;
            }
        }
        let mut pos = 0usize;
        for (s, &n) in norm.iter().enumerate() {
            for _ in 0..n.max(0) {
                symbols[pos] = s as u8;
                pos = (pos + step) & mask;
                while pos > high && high != usize::MAX {
                    pos = (pos + step) & mask;
                }
            }
        }
        let mut states = vec![0u16; size];
        for (u, &s) in symbols.iter().enumerate() {
            let at = &mut cumul[usize::from(s)];
            states[*at] = (size + u) as u16;
            *at += 1;
        }
        let mut transform = vec![(0u32, 0i32); norm.len()];
        let mut total = 0i32;
        for (s, &n) in norm.iter().enumerate() {
            transform[s] = match n {
                0 => (((log + 1) << 16).wrapping_sub(1 << log), 0),
                -1 | 1 => {
                    let t = ((log << 16) - (1 << log), total - 1);
                    total += 1;
                    t
                }
                _ => {
                    let max_bits_out = log - high_bit(n as u32 - 1);
                    let min_state_plus = (n as u32) << max_bits_out;
                    let t = ((max_bits_out << 16).wrapping_sub(min_state_plus), total - i32::from(n));
                    total += i32::from(n);
                    t
                }
            };
        }
        Self { log, max_symbol: norm.len() as u32 - 1, states, transform }
    }

    /// The table of one symbol (RLE mode).
    #[allow(clippy::disallowed_methods)] // tables of 2^9 states and 256 counts at most
    pub(crate) fn rle(symbol: u8) -> Self {
        let mut transform = vec![(0u32, 0i32); usize::from(symbol) + 1];
        transform[usize::from(symbol)] = (0, 0);
        Self { log: 0, max_symbol: u32::from(symbol), states: vec![0, 0], transform }
    }

    /// The state that encodes `symbol` first (read last) at the least cost.
    pub(crate) fn first_state(&self, symbol: u8) -> u32 {
        let (delta_bits, delta_state) = self.transform[usize::from(symbol)];
        let bits_out = (delta_bits + (1 << 15)) >> 16;
        let value = (bits_out << 16).wrapping_sub(delta_bits);
        u32::from(self.states[((value >> bits_out) as i32 + delta_state) as usize])
    }

    /// Encodes `symbol` from `state`, writing the bits it shifts out.
    #[inline]
    pub(crate) fn encode(&self, w: &mut Bits, state: &mut u32, symbol: u8) {
        let (delta_bits, delta_state) = self.transform[usize::from(symbol)];
        let bits_out = (state.wrapping_add(delta_bits)) >> 16;
        w.add(u64::from(*state), bits_out);
        *state = u32::from(self.states[((*state >> bits_out) as i32 + delta_state) as usize]);
    }

    /// Writes a final `state`.
    pub(crate) fn flush(&self, w: &mut Bits, state: u32) {
        w.add(u64::from(state), self.log);
    }

    /// The approximate cost of `symbol` in bits with `accuracy` fractional bits.
    fn bit_cost(&self, symbol: usize, accuracy: u32) -> u32 {
        let delta_bits = self.transform[symbol].0;
        let min_bits = delta_bits >> 16;
        let threshold = (min_bits + 1) << 16;
        let size = 1u32 << self.log;
        let from_threshold = threshold.wrapping_sub(delta_bits.wrapping_add(size));
        let normalized = (from_threshold << accuracy) >> self.log;
        (min_bits + 1) * (1 << accuracy) - normalized
    }
}

/// The cost in bits of coding `count` (up to `max`) with `table`, or `None` where the table
/// cannot code a symbol (libzstd's `ZSTD_fseBitCost`).
pub(crate) fn table_cost(table: &CTable, count: &[u32], max: u32) -> Option<usize> {
    const ACCURACY: u32 = 8;
    if table.max_symbol < max {
        return None;
    }
    let bad = (table.log + 1) << ACCURACY;
    let mut cost = 0usize;
    for (s, &n) in count[..=max as usize].iter().enumerate() {
        if n == 0 {
            continue;
        }
        let c = table.bit_cost(s, ACCURACY);
        if c >= bad {
            return None;
        }
        cost += n as usize * c as usize;
    }
    Some(cost >> ACCURACY)
}

/// −log2(x / 256) · 256, rounded down, for x in 0..256 (0 for 0).
static INVERSE_LOG: [u32; 256] = inverse_log_table();

const fn inverse_log_table() -> [u32; 256] {
    // floor(256 · log2(256 / x)) with exact integer arithmetic: the largest k with
    // 2^(k/256) ≤ 256/x, i.e. x^256 · 2^k ≤ 2^2048, compared through fixed-point logs.
    let mut t = [0u32; 256];
    let mut x = 1;
    while x < 256 {
        t[x] = 2048 - log2_fixed(x as u64);
        x += 1;
    }
    t
}

/// ceil(256 · log2(x)) for 1 ≤ x < 256, so that 2048 − it is floor(256 · log2(256 / x)).
const fn log2_fixed(x: u64) -> u32 {
    // Bit by bit: 256·log2(x) = 256·e + fraction bits from repeated squaring of the mantissa,
    // in 1.62 fixed point, with the rounding direction tracked through the remainder.
    let e = x.ilog2();
    if x == 1 << e {
        return e * 256;
    }
    // Mantissa m in [1, 2) as a fixed point number with 60 fractional bits.
    let mut m: u128 = (x as u128) << (60 - e);
    let mut frac = 0u32;
    let mut bit = 128u32;
    while bit > 0 {
        m = (m * m) >> 60;
        if m >= 2u128 << 60 {
            m >>= 1;
            frac |= bit;
        }
        bit >>= 1;
    }
    // The truncated squarings give floor; x is not a power of two, so the log is irrational
    // and its ceiling is the floor plus one.
    e * 256 + frac + 1
}

/// The cost in bits of coding `count` (of `total`) at its own probabilities in 1/256.
pub(crate) fn entropy_cost(count: &[u32], max: u32, total: usize) -> usize {
    let mut cost = 0u64;
    for &c in &count[..=max as usize] {
        let mut norm = (256 * c as usize / total) as u32;
        if c != 0 && norm == 0 {
            norm = 1;
        }
        // A symbol that is all of them (256) costs nothing: modulo 256 it reads 0.
        cost += u64::from(c) * u64::from(INVERSE_LOG[norm as usize % 256]);
    }
    // libzstd sums in 32 bits.
    (cost as u32 >> 8) as usize
}

/// The cost in bits of coding `count` with the predefined distribution `norm` of accuracy
/// `log`.
pub(crate) fn cross_entropy_cost(norm: &[i16], log: u32, count: &[u32], max: u32) -> usize {
    let shift = 8 - log;
    let mut cost = 0usize;
    for (&n, &c) in norm.iter().zip(count).take(max as usize + 1) {
        let n = if n == -1 { 1 } else { n as u32 };
        cost += c as usize * INVERSE_LOG[(n << shift) as usize % 256] as usize;
    }
    cost >> 8
}

/// The size of the table description `count` would get (libzstd's `ZSTD_NCountCost`).
#[allow(clippy::disallowed_methods)] // tables of 2^9 states and 256 counts at most
pub(crate) fn counts_cost(count: &[u32], max: u32, total: usize, max_log: u32) -> Result<usize, Failed> {
    let log = optimal_log(max_log, total, max);
    let norm = normalize(count, total, max, log, total >= 2048)?;
    let mut out = Vec::new();
    // A single symbol normalizes to nothing; libzstd then describes its zeroed counts.
    let norm = norm.unwrap_or_else(|| vec![0; max as usize + 1]);
    write_counts(&mut out, &norm, log);
    Ok(out.len())
}

/// Compresses `src` (at least three symbols) with `table` in two interleaved states, as the
/// Huffman weights are; returns `None` where libzstd declines.
pub(crate) fn compress(src: &[u8], table: &CTable, out: &mut Vec<u8>) -> Option<usize> {
    if src.len() <= 2 {
        return None;
    }
    let mut w = Bits::new();
    let mut i = src.len();
    let (mut s1, mut s2);
    if src.len() & 1 == 1 {
        s1 = table.first_state(src[i - 1]);
        s2 = table.first_state(src[i - 2]);
        table.encode(&mut w, &mut s1, src[i - 3]);
        i -= 3;
    } else {
        s2 = table.first_state(src[i - 1]);
        s1 = table.first_state(src[i - 2]);
        i -= 2;
    }
    // The rest (even) in fours from the end, after a pair when it is 2 modulo 4.
    let (quads, pair) = src[..i].as_chunks::<4>();
    if let [a, b] = *pair {
        table.encode(&mut w, &mut s2, b);
        table.encode(&mut w, &mut s1, a);
    }
    for &[a, b, c, d] in quads.iter().rev() {
        table.encode(&mut w, &mut s2, d);
        table.encode(&mut w, &mut s1, c);
        table.encode(&mut w, &mut s2, b);
        table.encode(&mut w, &mut s1, a);
    }
    table.flush(&mut w, s2);
    table.flush(&mut w, s1);
    let start = out.len();
    w.finish(out);
    Some(out.len() - start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inverse_log_matches_known_values() {
        assert_eq!(INVERSE_LOG[1], 2048);
        assert_eq!(INVERSE_LOG[2], 1792);
        assert_eq!(INVERSE_LOG[3], 1642);
        assert_eq!(INVERSE_LOG[128], 256);
        assert_eq!(INVERSE_LOG[255], 1);
        for x in 1..256u32 {
            // At a power of two the value is an integer, 256 · (8 − log2 x), which a `log2` a few
            // units in the last place low (Rust leaves its precision to the platform; Miri varies
            // it) would floor one lower: computed exactly there. Elsewhere it is irrational and
            // far enough from an integer for the floor not to depend on the last bits.
            let value = -libm_log2(f64::from(x) / 256.0) * 256.0;
            let exact = if x.is_power_of_two() {
                256 * (8 - x.ilog2())
            } else {
                assert!((value - value.round()).abs() > 1e-9, "{x}: {value} too close to an integer");
                value.floor() as u32
            };
            assert_eq!(INVERSE_LOG[x as usize], exact, "{x}");
        }
    }

    fn libm_log2(v: f64) -> f64 {
        v.log2()
    }
}
