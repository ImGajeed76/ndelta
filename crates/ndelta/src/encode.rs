use crate::codec::{MIN_BASE_COPY, MIN_TARGET_COPY, Model, REPS, Src, State};
use crate::rc::{Encoder, PRICE_FRAC};

const BASE_HASH_LEN: usize = 6;
const WAYS: usize = 4;
const TAKE_NOW: usize = 64;

#[inline]
fn read_u64(data: &[u8], at: usize) -> u64 {
    let mut word = [0u8; 8];
    let end = (at + 8).min(data.len());
    word[..end - at].copy_from_slice(&data[at..end]);
    u64::from_le_bytes(word)
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn match_len(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut len = 0;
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

fn common_suffix(a: &[u8], b: &[u8]) -> usize {
    a.iter().rev().zip(b.iter().rev()).take_while(|(x, y)| x == y).count()
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
fn hash(word: u64, len: usize, bits: u32) -> usize {
    let masked = word << (64 - 8 * len as u32);
    (masked.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - bits)) as usize
}

struct BaseIndex {
    slots: Vec<u32>,
    bits: u32,
}

impl BaseIndex {
    #[allow(clippy::cast_possible_truncation)]
    fn build(base: &[u8], start: usize, end: usize) -> Self {
        let span = end.saturating_sub(start).max(1);
        let bits = (usize::BITS - span.leading_zeros()).clamp(8, 28) - 1;
        let mut index = Self {
            slots: vec![0; WAYS << bits],
            bits,
        };
        if end >= start + BASE_HASH_LEN {
            for pos in start..=end - BASE_HASH_LEN {
                index.insert(base, pos);
            }
        }
        index
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn insert(&mut self, base: &[u8], pos: usize) {
        let h = hash(read_u64(base, pos), BASE_HASH_LEN, self.bits);
        let bucket = &mut self.slots[h * WAYS..(h + 1) * WAYS];
        bucket.copy_within(0..WAYS - 1, 1);
        bucket[0] = pos as u32 + 1;
    }

    #[inline]
    fn bucket(&self, word: u64) -> &[u32] {
        let h = hash(word, BASE_HASH_LEN, self.bits);
        &self.slots[h * WAYS..(h + 1) * WAYS]
    }
}

struct TargetIndex {
    head: Vec<u32>,
    bits: u32,
}

impl TargetIndex {
    fn new(len: usize) -> Self {
        let bits = (usize::BITS - len.max(1).leading_zeros()).clamp(10, 22);
        Self {
            head: vec![0; 1 << bits],
            bits,
        }
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn insert(&mut self, data: &[u8], pos: usize) {
        if pos + MIN_TARGET_COPY <= data.len() {
            let h = hash(read_u64(data, pos), MIN_TARGET_COPY + 1, self.bits);
            self.head[h] = pos as u32 + 1;
        }
    }

    #[inline]
    fn get(&self, data: &[u8], pos: usize) -> Option<usize> {
        let h = hash(read_u64(data, pos), MIN_TARGET_COPY + 1, self.bits);
        self.head[h].checked_sub(1).map(|p| p as usize)
    }
}

#[derive(Clone, Copy, Debug)]
struct Candidate {
    src: Src,
    len: usize,
    gain: i64,
}

struct Parser<'a> {
    base: &'a [u8],
    new: &'a [u8],
    model: Model,
    st: State,
    enc: Encoder,
    base_index: BaseIndex,
    target_index: TargetIndex,
}

impl Parser<'_> {
    fn prev(&self, i: usize) -> u8 {
        if i == 0 { 0 } else { self.new[i - 1] }
    }

    fn gain(&self, st: &State, i: usize, src: Src, len: usize) -> i64 {
        const EXACT: usize = 24;
        let exact = len.min(EXACT);
        let lits = i64::from(self.model.literals_price(st, self.new, i, i + exact, self.base));
        let per_byte = lits / i64::try_from(exact).unwrap_or(1);
        let rest = i64::try_from(len - exact).unwrap_or(i64::MAX / 4);
        lits + per_byte.max(1) * rest - i64::from(self.model.copy_price(st, src, len))
    }

    fn consider(&self, st: &State, i: usize, src: Src, len: usize, best: &mut Option<Candidate>) {
        if best.is_some_and(|b| b.len >= len && b.gain > 0 && len < 8) {
            return;
        }
        let gain = self.gain(st, i, src, len);
        if gain > 0 && best.is_none_or(|b| gain > b.gain) {
            *best = Some(Candidate { src, len, gain });
        }
    }

    fn best_at(&self, st: &State, i: usize) -> Option<Candidate> {
        let rest = &self.new[i..];
        let mut best = None;
        for k in 0..REPS {
            let p = st.reps[k];
            if st.reps[..k].contains(&p) || p >= self.base.len() {
                continue;
            }
            let len = match_len(&self.base[p..], rest);
            if len > 0 {
                if k == 0 && len >= TAKE_NOW {
                    return Some(Candidate {
                        src: Src::Rep(0),
                        len,
                        gain: i64::MAX,
                    });
                }
                self.consider(st, i, Src::Rep(k), len, &mut best);
            }
        }
        if let Some(p) = (i + self.base.len()).checked_sub(self.new.len())
            && p < self.base.len()
            && !st.reps.contains(&p)
        {
            let len = match_len(&self.base[p..], rest);
            if len >= MIN_BASE_COPY {
                self.consider(st, i, Src::Base(p), len, &mut best);
            }
        }
        if rest.len() >= BASE_HASH_LEN {
            let word = read_u64(self.new, i);
            for &slot in self.base_index.bucket(word) {
                let Some(p) = (slot as usize).checked_sub(1) else {
                    break;
                };
                if st.reps.contains(&p) {
                    continue;
                }
                let len = match_len(&self.base[p..], rest);
                if len >= MIN_BASE_COPY {
                    self.consider(st, i, Src::Base(p), len, &mut best);
                }
            }
        }
        if rest.len() > MIN_TARGET_COPY
            && let Some(p) = self.target_index.get(self.new, i)
            && p < i
        {
            let len = match_len(&self.new[p..], rest);
            if len >= MIN_TARGET_COPY {
                self.consider(st, i, Src::Target(i - p), len, &mut best);
            }
        }
        best
    }

    fn literal(&mut self, i: usize) {
        let prev = self.prev(i);
        self.model
            .encode_literal(&mut self.enc, &mut self.st, prev, self.new[i], self.base);
        self.target_index.insert(self.new, i);
    }

    fn run(&mut self) {
        let n = self.new.len();
        let mut i = 0;
        while i < n {
            let Some(cand) = self.best_at(&self.st.clone(), i) else {
                self.literal(i);
                i += 1;
                continue;
            };
            if cand.len < TAKE_NOW && i + 1 < n {
                let mut st = self.st;
                let lit = i64::from(self.model.literal_price(&st, self.prev(i), self.new[i], self.base));
                st = advance_literal(st);
                if let Some(next) = self.best_at(&st, i + 1)
                    && next.gain - lit > cand.gain + (1 << PRICE_FRAC)
                {
                    self.literal(i);
                    i += 1;
                    continue;
                }
            }
            self.target_index.insert(self.new, i);
            self.model.encode_copy(&mut self.enc, &mut self.st, cand.src, cand.len);
            i += cand.len;
        }
    }
}

fn advance_literal(st: State) -> State {
    let mut st = st;
    st.push_literal();
    st
}

/// Encodes `new` against `base`, appending the coded stream to `out`.
pub(crate) fn encode_into(base: &[u8], new: &[u8], out: Vec<u8>) -> Vec<u8> {
    let start = out.len();
    let prefix = match_len(base, new);
    let suffix = common_suffix(&base[prefix..], &new[prefix..]);
    let index_end = base.len() - suffix;
    let mut base_index = BaseIndex::build(base, prefix, index_end);
    for pos in index_end..(index_end + 8).min(base.len().saturating_sub(BASE_HASH_LEN - 1)) {
        base_index.insert(base, pos);
    }
    let mut parser = Parser {
        base,
        new,
        model: Model::new(),
        st: State::new(),
        enc: Encoder::new(out),
        base_index,
        target_index: TargetIndex::new(new.len()),
    };
    parser.run();
    parser.enc.finish(start)
}
