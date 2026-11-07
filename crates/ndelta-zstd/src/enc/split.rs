//! libzstd 1.5.7's pre-splitter: where a full 128 KiB block is cut before match finding, from
//! byte statistics of its chunks (or, for the fast strategy, of its borders).

use alloc::boxed::Box;

use super::block::Strategy;

const CHUNK: usize = 8 << 10;
const PENALTY_RATE: u64 = 16;
const THRESHOLD_BASE: u64 = PENALTY_RATE - 2;
const SEGMENT: usize = 512;

struct Fingerprint {
    events: [u32; 1024],
    count: u64,
}

impl Fingerprint {
    fn new() -> Box<Self> {
        Box::new(Self { events: [0; 1024], count: 0 })
    }

    /// Counts hashes of byte pairs every `rate` bytes, in `1 << log` buckets.
    fn record(&mut self, src: &[u8], rate: usize, log: u32) {
        self.events[..1 << log].fill(0);
        self.count = 0;
        let limit = src.len() - 1;
        let mut n = 0;
        while n < limit {
            let h = if log == 8 {
                usize::from(src[n])
            } else {
                (u32::from(u16::from_le_bytes([src[n], src[n + 1]])).wrapping_mul(0x9e37_79b9) >> (32 - log)) as usize
            };
            // Below `1 << log`, at most 1024 (modulo, a no-op).
            self.events[h % 1024] += 1;
            n += rate;
        }
        self.count += (limit / rate) as u64;
    }
}

fn distance(a: &Fingerprint, b: &Fingerprint, log: u32) -> u64 {
    let mut d = 0u64;
    for (&ea, &eb) in a.events.iter().zip(&b.events).take(1 << log) {
        let x = i64::from(ea) * b.count as i64 - i64::from(eb) * a.count as i64;
        d = d.wrapping_add(x.unsigned_abs());
    }
    d
}

fn differ(r: &Fingerprint, n: &Fingerprint, penalty: u64, log: u32) -> bool {
    let p50 = r.count * n.count;
    distance(r, n, log) >= p50 * (THRESHOLD_BASE + penalty) / PENALTY_RATE
}

fn by_chunks(block: &[u8], level: usize) -> usize {
    const RATES: [usize; 4] = [43, 11, 5, 1];
    const LOGS: [u32; 4] = [8, 9, 10, 10];
    let (rate, log) = (RATES[level % 4], LOGS[level % 4]);
    let mut past = Fingerprint::new();
    let mut new = Fingerprint::new();
    let mut penalty = 3u64;
    past.record(&block[..CHUNK], rate, log);
    let mut pos = CHUNK;
    while pos <= block.len() - CHUNK {
        new.record(&block[pos..pos + CHUNK], rate, log);
        if differ(&past, &new, penalty, log) {
            return pos;
        }
        for k in 0..1024 {
            past.events[k] += new.events[k];
        }
        past.count += new.count;
        penalty = penalty.saturating_sub(1);
        pos += CHUNK;
    }
    block.len()
}

fn from_borders(block: &[u8]) -> usize {
    let histogram = |part: &[u8]| {
        let mut f = Fingerprint::new();
        for &b in part {
            f.events[usize::from(b)] += 1;
        }
        f.count = SEGMENT as u64;
        f
    };
    let n = block.len();
    let begin = histogram(&block[..SEGMENT]);
    let end = histogram(&block[n - SEGMENT..]);
    if !differ(&begin, &end, 0, 8) {
        return n;
    }
    let middle = histogram(&block[n / 2 - SEGMENT / 2..n / 2 + SEGMENT / 2]);
    let from_begin = distance(&begin, &middle, 8);
    let from_end = distance(&end, &middle, 8);
    if (from_begin as i64 - from_end as i64).unsigned_abs() < (SEGMENT * SEGMENT / 3) as u64 {
        return 64 << 10;
    }
    if from_begin > from_end { 32 << 10 } else { 96 << 10 }
}

/// The size of the next block of `src` (libzstd's `ZSTD_optimalBlockSize` with the default
/// split level), given the bytes saved so far.
pub(crate) fn block_size(src: &[u8], max: usize, strategy: Strategy, savings: i64) -> usize {
    const LEVELS: [usize; 10] = [0, 0, 1, 2, 2, 3, 3, 4, 4, 4];
    if src.len() < 128 << 10 || max < 128 << 10 {
        return src.len().min(max);
    }
    if savings < 3 {
        return 128 << 10;
    }
    let block = &src[..max];
    match LEVELS[strategy as usize] {
        0 => from_borders(block),
        level => by_chunks(block, level - 1),
    }
}
