//! The fast layout: operations as a few symbols each, coded with static tables.
//!
//! A copy becomes a literal-run code, a source code and a length code (zstd-style: exact
//! below 16, then two codes per power of two, the rest as raw bits), and literals are coded
//! by the class of the byte before them. All symbols share one rANS stream whose
//! frequencies are fixed, learned from real file histories (`fast_tables.rs`), so decoding
//! needs no model setup and one table lookup per symbol. Symbols a table has never seen
//! are sent as an escape followed by raw bits.

use std::sync::OnceLock;

use crate::Error;
use crate::codec::{DIAGONAL, REPS, Src, State};
use crate::fast_tables::{LENGTHS, LITERALS, RUNS, SOURCES};

const SCALE_BITS: u32 = 12;
const SCALE: u32 = 1 << SCALE_BITS;
const LOWER: u32 = 1 << 23;
const ESC_FREQ: u16 = 4;

const LEN_CODES: usize = 136;
const SRC_CODES: usize = 5 + 3 * LEN_CODES;
const LEN_ESC_BITS: u32 = 8;
const SRC_ESC_BITS: u32 = 9;
const LIT_ESC_BITS: u32 = 8;

/// Code of a length-like value and how many raw bits follow it.
#[allow(clippy::cast_possible_truncation)]
fn len_code(v: u64) -> (usize, u32) {
    if v < 16 {
        return (v as usize, 0);
    }
    let b = v.ilog2();
    let sub = ((v >> (b - 1)) & 1) as usize;
    (16 + (b as usize - 4) * 2 + sub, b - 1)
}

/// The value with code `code` whose raw bits are `extra`.
fn len_value(code: usize, extra: u64) -> u64 {
    if code < 16 {
        return code as u64;
    }
    let b = (code - 16) / 2 + 4;
    let sub = ((code - 16) % 2) as u64;
    (1 << b) | (sub << (b - 1)) | extra
}

fn extra_bits(code: usize) -> u32 {
    if code < 16 { 0 } else { u32::try_from((code - 16) / 2 + 3).unwrap_or(0) }
}

/// Context kinds: what the previous operation was.
const KIND_START: usize = 0;

fn kind_of(src: Src) -> usize {
    match src {
        Src::Rep(0) => 1,
        Src::Rep(DIAGONAL) => 3,
        Src::Rep(_) => 2,
        Src::Base(_) => 4,
        Src::Target(_) => 5,
    }
}

/// Class of the byte before a literal, the literal's context.
pub(crate) const fn lit_class(b: u8) -> usize {
    match b {
        b'a'..=b'z' => 0,
        b'A'..=b'Z' => 1,
        b'0'..=b'9' => 2,
        b' ' => 3,
        b'\n' => 4,
        b'\t' | b'\r' => 5,
        b'(' | b'[' | b'{' | b'<' => 6,
        b')' | b']' | b'}' | b'>' => 7,
        b'.' | b',' | b';' | b':' => 8,
        b'"' | b'\'' | b'`' => 9,
        b'_' | b'-' => 10,
        b'=' | b'+' | b'*' | b'/' | b'%' | b'&' | b'|' | b'!' | b'^' | b'~' => 11,
        b'#' | b'@' | b'$' | b'\\' => 12,
        128..=255 => 13,
        0 => 14,
        _ => 15,
    }
}

/// One context's static distribution, ready for coding.
struct Table {
    /// Frequency and cumulative start per symbol of the alphabet (0 frequency: escaped);
    /// the escape is the last entry.
    freq: Vec<u16>,
    start: Vec<u16>,
    /// Symbol for each of the `SCALE` slots.
    slot: Vec<u16>,
}

impl Table {
    #[allow(clippy::cast_possible_truncation)]
    fn new(trained: &[(u16, u16)], alphabet: usize) -> Self {
        let mut freq = vec![0u16; alphabet + 1];
        let mut start = vec![0u16; alphabet + 1];
        let mut slot = vec![0u16; SCALE as usize];
        let mut at = 0usize;
        let entries = trained.iter().copied().chain(std::iter::once((alphabet as u16, ESC_FREQ)));
        let entries: Vec<(u16, u16)> = if trained.is_empty() {
            vec![(alphabet as u16, SCALE as u16)]
        } else {
            entries.collect()
        };
        for (symbol, f) in entries {
            let s = usize::from(symbol);
            freq[s] = f;
            start[s] = at as u16;
            slot[at..at + usize::from(f)].fill(symbol);
            at += usize::from(f);
        }
        debug_assert_eq!(at, SCALE as usize);
        Self { freq, start, slot }
    }

    fn escape(&self) -> usize {
        self.freq.len() - 1
    }
}

struct Tables {
    runs: Vec<Table>,
    sources: Vec<Table>,
    lengths: Vec<Table>,
    literals: Vec<Table>,
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| Tables {
        runs: RUNS.iter().map(|t| Table::new(t, LEN_CODES)).collect(),
        sources: SOURCES.iter().map(|t| Table::new(t, SRC_CODES)).collect(),
        lengths: LENGTHS.iter().map(|t| Table::new(t, LEN_CODES)).collect(),
        literals: LITERALS.iter().map(|t| Table::new(t, 256)).collect(),
    })
}

/// Collects symbols in coding order; rANS then codes them backwards.
struct Writer<'t> {
    symbols: Vec<(&'t Table, u16)>,
    bits: u64,
    bit_count: u32,
    raw: Vec<u8>,
}

impl<'t> Writer<'t> {
    fn put_bits(&mut self, value: u64, count: u32) {
        let mut value = value;
        let mut count = count;
        while count > 0 {
            let take = count.min(32);
            let part = value & ((1u64 << take) - 1);
            self.bits |= part << self.bit_count;
            self.bit_count += take;
            value >>= take.min(63);
            count -= take;
            while self.bit_count >= 8 {
                #[allow(clippy::cast_possible_truncation)]
                self.raw.push(self.bits as u8);
                self.bits >>= 8;
                self.bit_count -= 8;
            }
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    fn symbol(&mut self, table: &'t Table, symbol: usize, escape_bits: u32) {
        if table.freq[symbol] == 0 {
            self.symbols.push((table, table.escape() as u16));
            self.put_bits(symbol as u64, escape_bits);
        } else {
            self.symbols.push((table, symbol as u16));
        }
    }

    fn length(&mut self, table: &'t Table, value: u64) {
        let (code, extra) = len_code(value);
        self.symbol(table, code, LEN_ESC_BITS);
        self.put_bits(value & ((1u64 << extra) - 1), extra);
    }

    fn finish(mut self, out: &mut Vec<u8>) {
        let mut state = LOWER;
        let mut emitted = Vec::with_capacity(self.symbols.len());
        for &(table, symbol) in self.symbols.iter().rev() {
            let s = usize::from(symbol);
            let f = u32::from(table.freq[s]);
            let x_max = ((LOWER >> SCALE_BITS) << 8) * f;
            while state >= x_max {
                #[allow(clippy::cast_possible_truncation)]
                emitted.push(state as u8);
                state >>= 8;
            }
            state = ((state / f) << SCALE_BITS) + (state % f) + u32::from(table.start[s]);
        }
        if self.bit_count > 0 {
            #[allow(clippy::cast_possible_truncation)]
            self.raw.push(self.bits as u8);
            self.bit_count = 0;
        }
        let coded = 4 + emitted.len();
        crate::write_varint(out, coded as u64);
        out.extend_from_slice(&state.to_le_bytes());
        out.extend(emitted.iter().rev());
        out.extend_from_slice(&self.raw);
    }
}

/// Codes recorded operations (literal runs as `None`) in the fast layout.
pub(crate) fn encode(new: &[u8], ops: &[(Option<Src>, usize)], cursor: usize) -> Vec<u8> {
    let t = tables();
    let mut w = Writer {
        symbols: Vec::with_capacity(ops.len() * 3),
        bits: 0,
        bit_count: 0,
        raw: Vec::new(),
    };
    let mut st = State::at(cursor);
    let mut prev = KIND_START;
    let mut i = 0;
    let mut k = 0;
    while k < ops.len() || i < new.len() {
        let mut run = 0;
        while let Some(&(None, len)) = ops.get(k) {
            run += len;
            k += 1;
        }
        w.length(&t.runs[prev], run as u64);
        for p in i..i + run {
            let before = if p == 0 { 0 } else { new[p - 1] };
            w.symbol(&t.literals[lit_class(before)], usize::from(new[p]), LIT_ESC_BITS);
        }
        i += run;
        if run > 0 {
            st.push_literals(run);
        }
        let Some(&(Some(src), len)) = ops.get(k) else {
            break;
        };
        k += 1;
        let ctx = if run > 0 { 0 } else { 1 + prev };
        let (code, value) = source_code(&st, src);
        w.symbol(&t.sources[ctx], code, SRC_ESC_BITS);
        if code >= 5 {
            let (_, extra) = len_code(value);
            w.put_bits(value & ((1u64 << extra) - 1), extra);
        }
        let kind = kind_of(src);
        w.length(&t.lengths[kind], len as u64 - 1);
        st.apply(src, len);
        prev = kind;
        i += len;
    }
    let mut out = Vec::with_capacity(16 + w.raw.len() + w.symbols.len());
    w.finish(&mut out);
    out
}

/// Source code of a copy and the value its extra bits refine (0 for repeats).
fn source_code(st: &State, src: Src) -> (usize, u64) {
    match src {
        Src::Rep(DIAGONAL) => (4, 0),
        Src::Rep(k) => (k, 0),
        Src::Base(offset) => {
            let cursor = st.reps[0];
            let back = offset < cursor;
            let value = offset.abs_diff(cursor) as u64 - 1;
            let (code, _) = len_code(value);
            (5 + usize::from(back) * LEN_CODES + code, value)
        }
        Src::Target(dist) => {
            let value = dist as u64 - 1;
            let (code, _) = len_code(value);
            (5 + 2 * LEN_CODES + code, value)
        }
    }
}

/// Reads symbols forwards from the rANS part and raw bits from the rest.
struct Reader<'a> {
    state: u32,
    coded: &'a [u8],
    pos: usize,
    raw: &'a [u8],
    raw_pos: usize,
    bits: u64,
    bit_count: u32,
}

impl Reader<'_> {
    #[inline]
    fn symbol(&mut self, table: &Table) -> Result<usize, Error> {
        let slot = self.state & (SCALE - 1);
        let s = usize::from(table.slot[slot as usize]);
        self.state = u32::from(table.freq[s]) * (self.state >> SCALE_BITS) + slot - u32::from(table.start[s]);
        while self.state < LOWER {
            let byte = *self.coded.get(self.pos).ok_or(Error::Truncated)?;
            self.pos += 1;
            self.state = (self.state << 8) | u32::from(byte);
        }
        Ok(s)
    }

    #[inline]
    fn bits(&mut self, count: u32) -> Result<u64, Error> {
        let mut value = 0u64;
        let mut got = 0;
        while got < count {
            if self.bit_count == 0 {
                let byte = *self.raw.get(self.raw_pos).ok_or(Error::Truncated)?;
                self.raw_pos += 1;
                self.bits = u64::from(byte);
                self.bit_count = 8;
            }
            let take = (count - got).min(self.bit_count);
            value |= (self.bits & ((1 << take) - 1)) << got;
            self.bits >>= take;
            self.bit_count -= take;
            got += take;
        }
        Ok(value)
    }

    fn escaped(&mut self, table: &Table, bits: u32) -> Result<usize, Error> {
        let s = self.symbol(table)?;
        if s == table.escape() {
            usize::try_from(self.bits(bits)?).map_err(|_| Error::Corrupt)
        } else {
            Ok(s)
        }
    }

    fn length(&mut self, table: &Table) -> Result<u64, Error> {
        let code = self.escaped(table, LEN_ESC_BITS)?;
        if code >= LEN_CODES {
            return Err(Error::Corrupt);
        }
        let extra = extra_bits(code);
        Ok(len_value(code, self.bits(extra)?))
    }
}

/// Decodes a delta written by [`encode`].
pub(crate) fn decode(base: &[u8], data: &[u8], new_len: usize, cursor: usize) -> Result<Vec<u8>, Error> {
    let t = tables();
    let (coded_len, used) = crate::read_varint(data)?;
    let coded_len = usize::try_from(coded_len).map_err(|_| Error::Corrupt)?;
    let coded = data.get(used..used.saturating_add(coded_len)).ok_or(Error::Truncated)?;
    let state = u32::from_le_bytes(coded.get(..4).ok_or(Error::Truncated)?.try_into().map_err(|_| Error::Corrupt)?);
    if !(LOWER..LOWER << 8).contains(&state) {
        return Err(Error::Corrupt);
    }
    let mut r = Reader {
        state,
        coded,
        pos: 4,
        raw: &data[used + coded_len..],
        raw_pos: 0,
        bits: 0,
        bit_count: 0,
    };
    let mut out = Vec::with_capacity(new_len.min(base.len().saturating_add(data.len() << 6).saturating_add(1 << 16)));
    let mut st = State::at(cursor);
    let mut prev = KIND_START;
    while out.len() < new_len {
        let run = usize::try_from(r.length(&t.runs[prev])?).map_err(|_| Error::Corrupt)?;
        if run > new_len - out.len() {
            return Err(Error::Corrupt);
        }
        for _ in 0..run {
            let before = out.last().copied().unwrap_or(0);
            let b = r.escaped(&t.literals[lit_class(before)], LIT_ESC_BITS)?;
            out.push(u8::try_from(b).map_err(|_| Error::Corrupt)?);
        }
        if run > 0 {
            st.push_literals(run);
        }
        if out.len() == new_len {
            break;
        }
        let ctx = if run > 0 { 0 } else { 1 + prev };
        let code = r.escaped(&t.sources[ctx], SRC_ESC_BITS)?;
        let src = match code {
            0..REPS => Src::Rep(code),
            4 => {
                if st.diagonal().is_none() {
                    return Err(Error::Corrupt);
                }
                Src::Rep(DIAGONAL)
            }
            _ if code < SRC_CODES => {
                let rel = code - 5;
                let (group, lc) = (rel / LEN_CODES, rel % LEN_CODES);
                let value = len_value(lc, r.bits(extra_bits(lc))?) + 1;
                let value = usize::try_from(value).map_err(|_| Error::Corrupt)?;
                match group {
                    0 => Src::Base(st.reps[0].checked_add(value).ok_or(Error::Corrupt)?),
                    1 => Src::Base(st.reps[0].checked_sub(value).ok_or(Error::Corrupt)?),
                    _ => Src::Target(value),
                }
            }
            _ => return Err(Error::Corrupt),
        };
        let kind = kind_of(src);
        let len = r.length(&t.lengths[kind])?.saturating_add(1);
        let len = usize::try_from(len).map_err(|_| Error::Corrupt)?;
        if len > new_len - out.len() {
            return Err(Error::Corrupt);
        }
        crate::codec::copy_into(&mut out, base, &st, src, len)?;
        st.apply(src, len);
        prev = kind;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_codes_roundtrip() {
        for v in (0..5000u64).chain([1 << 20, (1 << 33) + 12345, u64::MAX >> 1, u64::MAX]) {
            let (code, extra) = len_code(v);
            assert!(code < LEN_CODES);
            assert_eq!(extra, extra_bits(code));
            assert_eq!(len_value(code, v & ((1u64 << extra) - 1)), v, "value {v}");
        }
    }

    #[test]
    fn tables_cover_the_scale() {
        let t = tables();
        for table in t.runs.iter().chain(&t.sources).chain(&t.lengths).chain(&t.literals) {
            let total: u32 = table.freq.iter().map(|&f| u32::from(f)).sum();
            assert_eq!(total, SCALE);
        }
    }
}
