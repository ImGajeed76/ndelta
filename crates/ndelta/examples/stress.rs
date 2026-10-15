//! Round trips synthetic recompiled binaries: code-like data whose 32-bit references move by a
//! few recurring amounts, with inserted, deleted and edited stretches; some large cases are
//! text with such a binary in it (text is parsed in windows, also coded as one stream), and
//! the thread count varies. Runs until a mismatch or the given number of cases.

#![allow(
    clippy::print_stdout,
    clippy::unwrap_used,
    clippy::cast_possible_truncation
)]

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn code(rng: &mut Rng, len: usize) -> Vec<u8> {
    code_with(rng, len, 4)
}

/// Code-like data with a call (E8 and a 32-bit reference) every `calls` instructions.
fn code_with(rng: &mut Rng, len: usize, calls: usize) -> Vec<u8> {
    let alphabet: Vec<u8> = (0..24).map(|_| rng.next() as u8).collect();
    let mut data = Vec::with_capacity(len + 8);
    while data.len() < len {
        if rng.below(calls) == 0 {
            data.push(0xe8);
            data.extend_from_slice(&(rng.below(1 << 20) as u32).to_le_bytes());
        } else {
            data.push(alphabet[rng.below(alphabet.len())]);
        }
    }
    data.truncate(len);
    data
}

fn text(rng: &mut Rng, len: usize) -> Vec<u8> {
    const WORDS: &[&str] = &[
        "fn ", "let ", "value", " = ", "return ", "self.", "delta", "base", "(", ");\n", "{\n",
        "}\n", "    ", "0x", "42", ", ",
    ];
    let mut data = Vec::with_capacity(len + 16);
    while data.len() < len {
        data.extend_from_slice(WORDS[rng.below(WORDS.len())].as_bytes());
    }
    data.truncate(len);
    data
}

/// Text around a binary with few references: the new text keeps the old with a few edits,
/// then repeats a new stretch around the recompiled binary, which favors one stream.
fn mixed(rng: &mut Rng) -> (Vec<u8>, Vec<u8>) {
    let window = 2 << 20;
    let len = 2 * window + rng.below(window);
    let old = text(rng, len);
    let len = (window >> 1) + rng.below(window >> 1);
    let binary = code_with(rng, len, 16);
    let mut kept = old.clone();
    for _ in 0..rng.below(50) {
        let at = rng.below(kept.len());
        let end = (at + rng.below(100)).min(kept.len());
        let len = rng.below(100);
        let inserted = text(rng, len);
        kept.splice(at..end, inserted);
    }
    let len = (64 << 10) + rng.below(192 << 10);
    let fresh = text(rng, len);
    let recompiled = recompile(rng, &binary);
    let base = [old, binary].concat();
    let new = [kept, fresh.clone(), recompiled, fresh.clone(), fresh].concat();
    (base, new)
}

fn recompile(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let deltas: Vec<u32> = (0..=rng.below(40))
        .map(|_| rng.next() as u32 >> rng.below(32))
        .collect();
    let mut new = base.to_vec();
    let mut at = 0;
    while at + 5 <= new.len() {
        if new[at] == 0xe8 && rng.below(3) != 0 {
            let word = u32::from_le_bytes(new[at + 1..at + 5].try_into().unwrap());
            let moved = word.wrapping_add(deltas[rng.below(deltas.len())]);
            new[at + 1..at + 5].copy_from_slice(&moved.to_le_bytes());
            at += 5;
        } else {
            at += 1;
        }
    }
    for _ in 0..rng.below(20) {
        let at = rng.below(new.len() + 1);
        match rng.below(3) {
            0 => {
                let end = (at + rng.below(4096)).min(new.len());
                new.drain(at..end);
            }
            1 => {
                let len = rng.below(4096);
                let inserted = code(rng, len);
                new.splice(at..at, inserted);
            }
            _ => {
                if let Some(byte) = new.get_mut(at) {
                    *byte ^= 1 + rng.below(255) as u8;
                }
            }
        }
    }
    new
}

fn main() {
    let cases: usize = std::env::args().nth(1).map_or(200, |n| n.parse().unwrap());
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15 ^ u64::from(std::process::id()));
    for case in 0..cases {
        let (base, new) = if rng.below(12) == 0 {
            mixed(&mut rng)
        } else {
            let max = if rng.below(8) == 0 {
                6 << 20
            } else {
                256 << 10
            };
            let len = 1 + rng.below(max);
            let base = code(&mut rng, len);
            let new = recompile(&mut rng, &base);
            (base, new)
        };
        // 0: all available.
        let threads = rng.below(4);
        for level in [1, 3, 5] {
            let options = ndelta::Options::level(level).threads(threads);
            let delta = ndelta::encode_with(&base, &new, options);
            let out = ndelta::decode(&base, &delta).unwrap();
            if out != new {
                std::fs::write("stress.base", &base).unwrap();
                std::fs::write("stress.new", &new).unwrap();
                panic!("case {case} level {level} threads {threads}: mismatch, pair written");
            }
            if level == 3 && case % 20 == 0 {
                println!(
                    "case {case}: {} -> {} bytes, delta {}",
                    base.len(),
                    new.len(),
                    delta.len()
                );
            }
        }
    }
    println!("{cases} cases ok");
}
