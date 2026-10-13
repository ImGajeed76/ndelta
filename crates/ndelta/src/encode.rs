use crate::codec::{MIN_BASE_COPY, MIN_TARGET_COPY, Model, REPS, Src, State};
use crate::rc::Encoder;

const BASE_HASH_LEN: usize = 6;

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

#[inline]
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn common_suffix(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let (a, b) = (&a[a.len() - n..], &b[b.len() - n..]);
    let mut len = 0;
    while len + 8 <= n {
        let x = u64::from_le_bytes(a[n - len - 8..n - len].try_into().unwrap_or_default())
            ^ u64::from_le_bytes(b[n - len - 8..n - len].try_into().unwrap_or_default());
        if x != 0 {
            #[allow(clippy::cast_possible_truncation)]
            return len + (x.leading_zeros() / 8) as usize;
        }
        len += 8;
    }
    len + a[..n - len].iter().rev().zip(b[..n - len].iter().rev()).take_while(|(x, y)| x == y).count()
}

fn hash(word: u64, len: usize, bits: u32) -> usize {
    let masked = word << (64 - 8 * len as u32);
    (masked.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - bits)) as usize
}

/// Hash of the next `LEN` bytes to the last `WAYS` positions seen with it.
struct Index<const LEN: usize> {
    slots: Vec<u32>,
    bits: u32,
    ways: usize,
}

impl<const LEN: usize> Index<LEN> {
    fn new(span: usize, ways: usize) -> Self {
        let bits = (usize::BITS - span.max(1).leading_zeros()).clamp(8, 28) - 1;
        Self {
            slots: vec![0; ways << bits],
            bits,
            ways,
        }
    }

    fn build(data: &[u8], start: usize, end: usize, stride: usize, ways: usize) -> Self {
        let mut index = Self::new(end.saturating_sub(start) / stride, ways);
        if end >= start + LEN {
            for pos in (start..=end - LEN).step_by(stride) {
                index.insert(data, pos);
            }
        }
        index
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn insert(&mut self, data: &[u8], pos: usize) {
        if pos + LEN <= data.len() {
            let h = hash(read_u64(data, pos), LEN, self.bits);
            let bucket = &mut self.slots[h * self.ways..(h + 1) * self.ways];
            bucket.copy_within(0..self.ways - 1, 1);
            bucket[0] = pos as u32 + 1;
        }
    }

    #[inline]
    fn bucket(&self, data: &[u8], pos: usize) -> impl Iterator<Item = usize> + '_ {
        let h = hash(read_u64(data, pos), LEN, self.bits);
        self.slots[h * self.ways..(h + 1) * self.ways]
            .iter()
            .map_while(|&slot| (slot as usize).checked_sub(1))
    }
}

type BaseIndex = Index<BASE_HASH_LEN>;
type TargetIndex = Index<{ MIN_TARGET_COPY + 1 }>;

const NICE: usize = 128;
const WINDOW: usize = 1 << 12;
const ALL_LENGTHS: usize = 24;
const INF: u32 = u32::MAX;

#[derive(Clone, Copy, Debug)]
struct Cand {
    src: Src,
    len: usize,
    back: usize,
}

#[derive(Clone, Copy, Debug)]
struct Node {
    cost: u32,
    from: u32,
    src: Option<Src>,
    len: u32,
    st: State,
}

const EMPTY: Node = Node {
    cost: INF,
    from: 0,
    src: None,
    len: 0,
    st: State::new(),
};

struct Parser<'a> {
    base: &'a [u8],
    new: &'a [u8],
    model: Model,
    st: State,
    enc: Encoder,
    base_index: BaseIndex,
    target_index: TargetIndex,
    nodes: Vec<Node>,
    cands: Vec<Cand>,
    path: Vec<(Option<Src>, usize)>,
    sa: Option<crate::sa::SaIndex>,
    sa_buf: std::cell::RefCell<Vec<(usize, usize)>>,
    sa_side: usize,
    sa_steps: usize,
    use_hash: bool,
}

impl Parser<'_> {
    fn prev(&self, i: usize) -> u8 {
        if i == 0 { 0 } else { self.new[i - 1] }
    }

    fn push_cand(cands: &mut Vec<Cand>, src: Src, len: usize, back: usize) {
        if let Some(c) = cands.iter_mut().find(|c| c.src == src && c.back == back) {
            c.len = c.len.max(len);
        } else {
            cands.push(Cand { src, len, back });
        }
    }

    /// Collects copy candidates at `i`, longest per source.
    fn candidates(&self, st: &State, i: usize, floor: usize, cands: &mut Vec<Cand>) {
        cands.clear();
        let rest = &self.new[i..];
        for k in 0..REPS {
            let p = st.reps[k];
            if st.reps[..k].contains(&p) || p >= self.base.len() {
                continue;
            }
            let len = match_len(&self.base[p..], rest);
            if len > 0 {
                cands.push(Cand { src: Src::Rep(k), len, back: 0 });
            }
        }
        let base_cand = |p: usize, cands: &mut Vec<Cand>| {
            if p >= self.base.len() || st.reps.contains(&p) {
                return;
            }
            let len = match_len(&self.base[p..], rest);
            if len >= MIN_BASE_COPY {
                let back = self.base[..p]
                    .iter()
                    .rev()
                    .zip(self.new[floor..i].iter().rev())
                    .take_while(|(a, b)| a == b)
                    .count();
                Self::push_cand(cands, Src::Base(p - back), len + back, back);
            }
        };
        if let Some(p) = (i + self.base.len()).checked_sub(self.new.len()) {
            base_cand(p, cands);
        }
        if let Some(sa) = &self.sa {
            let mut found = std::mem::take(&mut *self.sa_buf.borrow_mut());
            found.clear();
            sa.matches(i, MIN_TARGET_COPY, self.sa_side, self.sa_steps, &mut found);
            for &(p, len) in &found {
                if p < self.base.len() {
                    if len.min(self.base.len() - p) >= MIN_BASE_COPY {
                        base_cand(p, cands);
                    }
                } else {
                    let p = p - self.base.len();
                    Self::push_cand(cands, Src::Target(i - p), len, 0);
                }
            }
            *self.sa_buf.borrow_mut() = found;
        }
        if self.use_hash && rest.len() >= BASE_HASH_LEN {
            for p in self.base_index.bucket(self.new, i) {
                base_cand(p, cands);
            }
        }
        if self.use_hash && rest.len() > MIN_TARGET_COPY {
            for p in self.target_index.bucket(self.new, i) {
                if p >= i {
                    continue;
                }
                let len = match_len(&self.new[p..], rest);
                if len >= MIN_TARGET_COPY {
                    Self::push_cand(cands, Src::Target(i - p), len, 0);
                }
            }
        }
    }

    fn min_len(src: Src) -> usize {
        match src {
            Src::Rep(_) => 1,
            Src::Base(_) => MIN_BASE_COPY,
            Src::Target(_) => MIN_TARGET_COPY,
        }
    }

    /// Finds the cheapest parse from `start` up to a point every path passes through,
    /// then encodes it. Returns the position reached.
    #[allow(clippy::cast_possible_truncation)]
    fn optimal_block(&mut self, start: usize) -> usize {
        let n = self.new.len();
        let limit = WINDOW.min(n - start);
        self.nodes.clear();
        self.nodes.resize(limit + 1, EMPTY);
        self.nodes[0] = Node {
            cost: 0,
            st: self.st,
            ..EMPTY
        };
        let mut cands = std::mem::take(&mut self.cands);
        let mut furthest = 0;
        let mut end = limit;
        let mut j = 0;
        while j < limit {
            if j > 0 && j == furthest {
                end = j;
                break;
            }
            let node = self.nodes[j];
            let i = start + j;
            if node.cost != INF {
                self.target_index.insert(self.new, i);
                let st = node.st;
                let lit = node.cost
                    + self.model.literal_price(&st, self.prev(i), self.new[i], self.base);
                if lit < self.nodes[j + 1].cost {
                    let mut next = st;
                    next.push_literal();
                    self.nodes[j + 1] = Node {
                        cost: lit,
                        from: j as u32,
                        src: None,
                        len: 1,
                        st: next,
                    };
                }
                furthest = furthest.max(j + 1);
                self.candidates(&st, i, start, &mut cands);
                cands.retain(|c| c.back == 0 || self.nodes[j - c.back].cost != INF);
                if let Some(c) = cands.iter().filter(|c| c.len - c.back >= NICE).max_by_key(|c| c.len - c.back) {
                    let c = *c;
                    self.path_to(j - c.back);
                    let src = self.nodes[j - c.back].st.canonical(c.src);
                    self.path.push((Some(src), c.len));
                    self.cands = cands;
                    self.emit_path(start);
                    return i - c.back + c.len;
                }
                for &c in &cands {
                    let from = j - c.back;
                    let len = c.len.min(limit - from);
                    let lo = Self::min_len(c.src);
                    if len < lo {
                        continue;
                    }
                    let origin = self.nodes[from];
                    let src = origin.st.canonical(c.src);
                    let head = origin.cost + self.model.src_price(&origin.st, src);
                    let relax = |l: usize, nodes: &mut Vec<Node>| {
                        let cost = head + self.model.len_price(src, l);
                        if cost < nodes[from + l].cost {
                            let mut next = origin.st;
                            next.apply(src, l);
                            nodes[from + l] = Node {
                                cost,
                                from: from as u32,
                                src: Some(src),
                                len: l as u32,
                                st: next,
                            };
                        }
                    };
                    for l in lo.max(c.back + 1)..=len.min(ALL_LENGTHS) {
                        relax(l, &mut self.nodes);
                    }
                    if len > ALL_LENGTHS {
                        relax(len, &mut self.nodes);
                    }
                    furthest = furthest.max(from + len);
                }
            }
            j += 1;
        }
        self.cands = cands;
        self.path_to(end);
        self.emit_path(start);
        start + end
    }

    fn path_to(&mut self, end: usize) {
        self.path.clear();
        let mut j = end;
        while j > 0 {
            let node = self.nodes[j];
            self.path.push((node.src, node.len as usize));
            j = node.from as usize;
        }
        self.path.reverse();
    }

    fn emit_path(&mut self, start: usize) {
        let mut i = start;
        for k in 0..self.path.len() {
            let (src, len) = self.path[k];
            match src {
                None => {
                    stats::add(0, self.model.literal_price(&self.st, self.prev(i), self.new[i], self.base));
                    if std::env::var_os("NDTRACE").is_some() { eprintln!("{i} lit {:?}", self.new[i] as char); }
                    let prev = self.prev(i);
                    self.model
                        .encode_literal(&mut self.enc, &mut self.st, prev, self.new[i], self.base);
                }
                Some(src) => {
                    debug_assert!(
                        match src {
                            Src::Target(d) => self.new[i - d..i - d + len] == self.new[i..i + len],
                            _ => {
                                let o = self.st.base_offset(src).unwrap_or(usize::MAX);
                                self.base.get(o..o + len) == Some(&self.new[i..i + len])
                            }
                        },
                        "bad copy at {i}: {src:?} len {len} reps {:?}",
                        self.st.reps
                    );
                    let edge = crate::tune::get("TEDGE", usize::MAX / 4);
                    for p in (i + 1..i + len).filter(|&p| p < i + edge || p + edge >= i + len) {
                        self.target_index.insert(self.new, p);
                    }
                    let parts = self.model.copy_price_parts(&self.st, src, len);
                    let kind = match src { Src::Rep(0) => 1, Src::Rep(_) => 2, Src::Base(_) => 3, Src::Target(_) => 4 };
                    stats::add(kind * 3 + 2, parts[0]);
                    stats::add(kind * 3 + 3, parts[1]);
                    stats::add(kind * 3 + 4, parts[2]);
                    stats::add(1, 1 << crate::rc::PRICE_FRAC);
                    stats::add(16 + kind, 1 << crate::rc::PRICE_FRAC);
                    if std::env::var_os("NDTRACE").is_some() { eprintln!("{i} copy {src:?} len {len} reps {:?}", self.st.reps); }
                    self.model.encode_copy(&mut self.enc, &mut self.st, src, len);
                }
            }
            i += len;
        }
    }

    fn run(&mut self) {
        let mut i = 0;
        while i < self.new.len() {
            i = self.optimal_block(i);
        }
    }
}

/// Encodes `new` against `base`, appending the coded stream to `out`.
pub(crate) fn encode_into(base: &[u8], new: &[u8], out: Vec<u8>) -> Vec<u8> {
    let start = out.len();
    let base_index = BaseIndex::build(base, 0, base.len(), crate::tune::get("BSTRIDE", 1), crate::tune::get("BWAYS", 4));
    let mut parser = Parser {
        base,
        new,
        model: Model::new(),
        st: State::new(),
        enc: Encoder::new(out),
        base_index,
        target_index: TargetIndex::new(new.len(), crate::tune::get("TWAYS", 4)),
        nodes: Vec::new(),
        cands: Vec::new(),
        path: Vec::new(),
        sa: (crate::tune::get("SA", 1) == 1).then(|| crate::sa::SaIndex::build(base, new)).flatten(),
        sa_buf: std::cell::RefCell::new(Vec::new()),
        sa_side: crate::tune::get("SA_SIDE", 4),
        sa_steps: crate::tune::get("SA_STEPS", 64),
        use_hash: crate::tune::get("HASH", 1) == 1,
    };
    parser.run();
    parser.enc.finish(start)
}

#[doc(hidden)]
pub mod stats {
    use std::cell::RefCell;

    thread_local! {
        static BITS: RefCell<[u64; 24]> = const { RefCell::new([0; 24]) };
    }

    pub(crate) fn add(slot: usize, price: u32) {
        BITS.with(|b| b.borrow_mut()[slot] += u64::from(price));
    }

    /// Accumulated price statistics in bits: literals, copies, then per copy kind
    /// (rep0, rep, base, target) flags/distance/length, then copy counts per kind.
    #[must_use]
    pub fn take() -> [u64; 24] {
        BITS.with(|b| std::mem::take(&mut *b.borrow_mut()).map(|x| x >> crate::rc::PRICE_FRAC))
    }
}
