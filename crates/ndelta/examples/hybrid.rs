//! Research estimate for the core text plan (TASKS): how many bytes a context-mixing model
//! trained on every byte of base and new (lpaq1-like: orders 1-4 and 6, a word model, a match
//! model, a mixer and two APMs; floating point, measurement only) needs for the new data,
//! (a) all of it, (b) all but the bytes of long copies of a parse, which stay copies.
//! Usage: `hybrid STEM OPS [LONG] [COPY_BITS]`: STEM.base / STEM.new, OPS a `DUMP_OPS` file of
//! the parse (stats example, `NDOPS=1`); copies of at least LONG bytes (default 32) stay copies
//! at COPY_BITS each (default 24), plus 2 bits per switch between copies and modelled bytes.

#![allow(
    clippy::print_stdout,
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::many_single_char_names,
    clippy::bool_to_int_with_if,
    clippy::needless_range_loop,
    clippy::doc_markdown
)]

const ORDERS: [usize; 5] = [1, 2, 3, 4, 6];
const TABLE_BITS: u32 = 22;
const INPUTS: usize = ORDERS.len() + 3; // orders, word, match, bias
const MIN_MATCH: usize = 6;

fn squash(x: f32) -> f32 {
    1.0 / (1.0 + (-x).exp())
}
fn stretch(p: f32) -> f32 {
    let p = p.clamp(1e-4, 1.0 - 1e-4);
    (p / (1.0 - p)).ln()
}

struct Counter {
    p: Vec<u16>,
    n: Vec<u8>,
}

impl Counter {
    fn new(bits: u32) -> Self {
        Self { p: vec![32768; 1 << bits], n: vec![0; 1 << bits] }
    }
    fn get(&self, i: usize) -> f32 {
        f32::from(self.p[i]) / 65536.0
    }
    fn update(&mut self, i: usize, bit: bool, limit: u8) {
        let n = self.n[i];
        let target = if bit { 65535.0 } else { 0.0 };
        let p = f32::from(self.p[i]);
        self.p[i] = (p + (target - p) / (f32::from(n) + 1.5)).clamp(32.0, 65503.0) as u16;
        if n < limit {
            self.n[i] = n + 1;
        }
    }
}

struct Model {
    tables: Vec<Counter>,
    word: Counter,
    mm: Counter,
    hashes: [u64; ORDERS.len()],
    word_hash: u64,
    weights: Vec<[f32; INPUTS]>,
    apm1: Vec<f32>,
    apm2: Vec<f32>,
    hist: Vec<u8>,
    last: Vec<u32>,
    ptr: usize,
    len: usize,
}

const APM_N: usize = 33;

impl Model {
    fn new() -> Self {
        let apm_row: Vec<f32> = (0..APM_N).map(|j| squash((j as f32 - 16.0) / 2.0)).collect();
        Self {
            tables: ORDERS.iter().map(|_| Counter::new(TABLE_BITS)).collect(),
            word: Counter::new(TABLE_BITS),
            mm: Counter::new(16),
            hashes: [0; ORDERS.len()],
            word_hash: 0,
            weights: vec![[0.3; INPUTS]; 256 * 4],
            apm1: apm_row.iter().copied().cycle().take(APM_N * 256).collect(),
            apm2: apm_row.iter().copied().cycle().take(APM_N * 65536).collect(),
            hist: Vec::new(),
            last: vec![u32::MAX; 1 << 22],
            ptr: 0,
            len: 0,
        }
    }

    fn begin_byte(&mut self) {
        let n = self.hist.len();
        for (k, &o) in ORDERS.iter().enumerate() {
            let mut h = (o as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            for j in 1..=o.min(n) {
                h = (h ^ u64::from(self.hist[n - j])).wrapping_mul(0x0000_0100_0000_01B3);
            }
            self.hashes[k] = h;
        }
        let mut w = 0x1234_5678u64;
        for &b in self.hist.iter().rev().take(24).take_while(|b| b.is_ascii_alphanumeric() || **b >= 0x80) {
            w = (w ^ u64::from(b.to_ascii_lowercase())).wrapping_mul(0x0000_0100_0000_01B3);
        }
        let prev = self.hist.iter().rev().skip_while(|b| b.is_ascii_alphanumeric()).find(|b| !b.is_ascii_whitespace()).copied().unwrap_or(0);
        self.word_hash = (w ^ u64::from(prev) << 40).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }

    fn slot(h: u64, c0: usize) -> usize {
        ((h ^ (c0 as u64).wrapping_mul(0xD6E8_FEB8_6659_FD93)).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - TABLE_BITS)) as usize
    }

    /// Codes one byte bit by bit; returns its cost in bits (all learned either way).
    fn code_byte(&mut self, byte: u8) -> f64 {
        self.begin_byte();
        let expected = (self.len > 0).then(|| self.hist[self.ptr]);
        let mut c0 = 1usize;
        let mut cost = 0.0;
        let mut matching = expected.is_some();
        let c1 = self.hist.last().copied().unwrap_or(0) as usize;
        for i in (0..8).rev() {
            let bit = (byte >> i) & 1 == 1;
            let mut st = [0f32; INPUTS];
            let mut at = [0usize; ORDERS.len()];
            for k in 0..ORDERS.len() {
                at[k] = Self::slot(self.hashes[k], c0);
                st[k] = stretch(self.tables[k].get(at[k]));
            }
            let wat = Self::slot(self.word_hash, c0);
            st[ORDERS.len()] = stretch(self.word.get(wat));
            let mm_at = if matching {
                let e = expected.unwrap();
                let ebit = (e >> i) & 1;
                Some((self.len.min(31) << 1 | usize::from(ebit)) << 8 | c0 & 0xff)
            } else {
                None
            };
            st[ORDERS.len() + 1] = mm_at.map_or(0.0, |a| stretch(self.mm.get(a)));
            st[ORDERS.len() + 2] = 0.3;
            let lenb = if !matching { 0 } else if self.len < 16 { 1 } else if self.len < 32 { 2 } else { 3 };
            let set = c0 << 2 | lenb;
            let w = self.weights[set];
            let dot: f32 = st.iter().zip(w).map(|(s, w)| s * w).sum();
            let pm = squash(dot);
            // APMs on order 0 and order 1.
            let s = (stretch(pm).clamp(-7.999, 7.999) + 8.0) * 2.0;
            let lo = s.floor() as usize;
            let fr = s - lo as f32;
            let r1 = c0 * APM_N + lo;
            let r2 = (c0 | c1 << 8) * APM_N + lo;
            let a1 = self.apm1[r1] * (1.0 - fr) + self.apm1[r1 + 1] * fr;
            let a2 = self.apm2[r2] * (1.0 - fr) + self.apm2[r2 + 1] * fr;
            let p = (pm * 2.0 + a1 + a2) / 4.0;
            let p = p.clamp(1.0 / 4096.0, 1.0 - 1.0 / 4096.0);
            cost -= f64::from(if bit { p } else { 1.0 - p }).log2();
            // Learn.
            let err = f32::from(u8::from(bit)) - pm;
            let w = &mut self.weights[set];
            for (w, s) in w.iter_mut().zip(st) {
                *w += 0.004 * err * s;
            }
            let t = f32::from(u8::from(bit));
            let k = if fr < 0.5 { 0 } else { 1 };
            self.apm1[r1 + k] += (t - self.apm1[r1 + k]) * 0.02;
            self.apm2[r2 + k] += (t - self.apm2[r2 + k]) * 0.02;
            for k in 0..ORDERS.len() {
                self.tables[k].update(at[k], bit, 60);
            }
            self.word.update(wat, bit, 60);
            if let Some(a) = mm_at {
                self.mm.update(a, bit, 255);
                if (expected.unwrap() >> i) & 1 != u8::from(bit) {
                    matching = false;
                }
            }
            c0 = c0 << 1 | usize::from(bit);
        }
        self.push(byte);
        cost
    }

    fn push(&mut self, byte: u8) {
        if self.len > 0 {
            if self.hist[self.ptr] == byte {
                self.ptr += 1;
                self.len += 1;
            } else {
                self.len = 0;
            }
        }
        self.hist.push(byte);
        let n = self.hist.len();
        if n >= MIN_MATCH {
            // Match model: keep following the match, else take the last time these bytes came.
            let s = ctx_slot(&self.hist[n - MIN_MATCH..]);
            if self.len == 0 && self.last[s] != u32::MAX {
                self.ptr = self.last[s] as usize;
                self.len = 1;
            }
            self.last[s] = n as u32;
        }
    }
}

fn ctx_slot(bytes: &[u8]) -> usize {
    let h = bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01B3));
    (h.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 42) as usize
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let base = std::fs::read(format!("{}.base", args[1])).unwrap();
    let new = std::fs::read(format!("{}.new", args[1])).unwrap();
    let ops = std::fs::read_to_string(&args[2]).unwrap();
    let long: usize = args.get(3).map_or(32, |a| a.parse().unwrap());
    let copy_bits: f64 = args.get(4).map_or(24.0, |a| a.parse().unwrap());
    // Which new bytes lie in long copies.
    let mut in_long = Vec::with_capacity(new.len());
    let mut long_copies = 0usize;
    for line in ops.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        match f.first() {
            Some(&"L") => in_long.extend(core::iter::repeat_n(false, f[1].parse().unwrap())),
            Some(&"C") => {
                let n: usize = f[2].parse().unwrap();
                in_long.extend(core::iter::repeat_n(n >= long, n));
                long_copies += usize::from(n >= long);
            }
            _ => {}
        }
    }
    assert_eq!(in_long.len(), new.len(), "ops do not cover the new data");
    let t = std::time::Instant::now();
    let mut m = Model::new();
    for &b in &base {
        m.code_byte(b);
    }
    let primed = t.elapsed();
    let (mut all, mut rest, mut switches) = (0.0, 0.0, 0usize);
    for (i, &b) in new.iter().enumerate() {
        let c = m.code_byte(b);
        all += c;
        if !in_long[i] {
            rest += c;
        }
        if i > 0 && in_long[i] != in_long[i - 1] {
            switches += 1;
        }
    }
    let total = t.elapsed();
    let hybrid = rest + copy_bits * long_copies as f64 + 2.0 * switches as f64;
    println!(
        "new {} pure {:.0} B hybrid {:.0} B (modelled {:.0} B, {} long copies) base {} B primed in {:.2?}, {:.2} MB/s",
        new.len(),
        all / 8.0,
        hybrid / 8.0,
        rest / 8.0,
        long_copies,
        base.len(),
        primed,
        (base.len() + new.len()) as f64 / total.as_secs_f64() / 1e6
    );
}
