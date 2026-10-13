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
use crate::fse::Event;

const SCALE_BITS: u32 = crate::fse::LOG;
const SCALE: u32 = 1 << SCALE_BITS;
const ESC_FREQ: u16 = 4;

/// Each power of two above 16 is split into `1 << SUB_BITS` codes.
const SUB_BITS: u32 = 1;
const LEN_CODES: usize = 16 + (64 - 4) * (1 << SUB_BITS);
const SRC_CODES: usize = 5 + 3 * LEN_CODES;
const LEN_ESC_BITS: u32 = 8;
const SRC_ESC_BITS: u32 = 9;
const LIT_ESC_BITS: u32 = 8;

/// Code of a length-like value and how many raw bits follow it: exact below 16, then the
/// power of two and the next `SUB_BITS` bits.
#[allow(clippy::cast_possible_truncation)]
fn len_code(v: u64) -> (usize, u32) {
    if v < 16 {
        return (v as usize, 0);
    }
    let b = v.ilog2();
    let sub = ((v >> (b - SUB_BITS)) & ((1 << SUB_BITS) - 1)) as usize;
    (16 + ((b as usize - 4) << SUB_BITS) + sub, b - SUB_BITS)
}

/// The value with code `code` whose raw bits are `extra`.
fn len_value(code: usize, extra: u64) -> u64 {
    if code < 16 {
        return code as u64;
    }
    let b = ((code - 16) >> SUB_BITS) + 4;
    let sub = ((code - 16) & ((1 << SUB_BITS) - 1)) as u64;
    (1 << b) | (sub << (b - SUB_BITS as usize)) | extra
}

fn extra_bits(code: usize) -> u32 {
    if code < 16 {
        0
    } else {
        u32::try_from(((code - 16) >> SUB_BITS) + 4).unwrap_or(0) - SUB_BITS
    }
}

/// Kind of the copy `src` is, as the contexts after it see it.
fn kind_of(src: Src) -> usize {
    let mut st = State::new();
    st.apply(src, 0);
    st.kind()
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

/// One context's static distribution: a tANS table over the alphabet plus an escape.
struct Table {
    fse: crate::fse::Table,
    escape: usize,
}

impl Table {
    #[allow(clippy::cast_possible_truncation)]
    fn new(trained: &[(u16, u16)], alphabet: usize) -> Self {
        let mut freq = vec![0u16; alphabet + 1];
        if trained.is_empty() {
            freq[alphabet] = SCALE as u16;
        } else {
            for &(symbol, f) in trained {
                freq[usize::from(symbol)] = f;
            }
            freq[alphabet] = ESC_FREQ;
        }
        Self {
            fse: crate::fse::Table::new(&freq),
            escape: alphabet,
        }
    }

    fn freq(&self, symbol: usize) -> u16 {
        self.fse.freq(symbol)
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

/// Collects symbols and raw bits in decoding order for the tANS coder.
struct Writer<'t> {
    events: Vec<Event<'t>>,
}

impl<'t> Writer<'t> {
    fn put_bits(&mut self, value: u64, count: u32) {
        if count > 0 {
            self.events.push(Event::Bits(value & mask(count), count));
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    fn symbol(&mut self, table: &'t Table, symbol: usize, escape_bits: u32) {
        if table.freq(symbol) == 0 {
            self.events.push(Event::Symbol(&table.fse, table.escape as u16));
            self.put_bits(symbol as u64, escape_bits);
        } else {
            self.events.push(Event::Symbol(&table.fse, symbol as u16));
        }
    }

    fn length(&mut self, table: &'t Table, value: u64) {
        let (code, extra) = len_code(value);
        self.symbol(table, code, LEN_ESC_BITS);
        self.put_bits(value, extra);
    }

    fn finish(self, out: &mut Vec<u8>) {
        crate::fse::encode(&self.events, out);
    }
}

fn mask(count: u32) -> u64 {
    if count >= 64 { u64::MAX } else { (1u64 << count) - 1 }
}

/// Codes recorded operations (literal runs as `None`) in the fast layout.
pub(crate) fn encode(new: &[u8], ops: &[(Option<Src>, usize)], cursor: usize) -> Vec<u8> {
    let t = tables();
    let mut w = Writer {
        events: Vec::with_capacity(ops.len() * 5),
    };
    let mut st = State::at(cursor);
    let mut i = 0;
    let mut k = 0;
    while k < ops.len() || i < new.len() {
        let mut run = 0;
        while let Some(&(None, len)) = ops.get(k) {
            run += len;
            k += 1;
        }
        w.length(&t.runs[st.kind()], run as u64);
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
        let ctx = if run > 0 { 0 } else { 1 + st.kind() };
        let (code, value) = source_code(&st, src);
        w.symbol(&t.sources[ctx], code, SRC_ESC_BITS);
        if code >= 5 {
            w.put_bits(value, len_code(value).1);
        }
        w.length(&t.lengths[kind_of(src)], len as u64 - 1);
        st.apply(src, len);
        i += len;
    }
    let mut out = Vec::with_capacity(16 + w.events.len());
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

/// Exact static prices, in `1 / 2^PRICE_FRAC` bits, for parsing towards the fast layout.
pub(crate) struct Prices {
    runs: Vec<Vec<u32>>,
    sources: Vec<Vec<u32>>,
    lengths: Vec<Vec<u32>>,
    literals: Vec<Vec<u32>>,
}

/// Price of each symbol of `table`, escaped ones including their raw bits.
fn symbol_prices(table: &Table, escape_bits: u32) -> Vec<u32> {
    let frac = crate::rc::PRICE_FRAC;
    let cost = |f: u16| -> u32 {
        let bits = f64::from(SCALE_BITS) - f64::from(f).log2();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let scaled = (bits * f64::from(1u32 << frac)).round() as u32;
        scaled
    };
    let escape = cost(table.freq(table.escape)) + (escape_bits << frac);
    (0..table.escape)
        .map(|s| match table.freq(s) {
            0 => escape,
            f => cost(f),
        })
        .collect()
}

pub(crate) fn prices() -> &'static Prices {
    static PRICES: OnceLock<Prices> = OnceLock::new();
    PRICES.get_or_init(|| {
        let t = tables();
        Prices {
            runs: t.runs.iter().map(|x| symbol_prices(x, LEN_ESC_BITS)).collect(),
            sources: t.sources.iter().map(|x| symbol_prices(x, SRC_ESC_BITS)).collect(),
            lengths: t.lengths.iter().map(|x| symbol_prices(x, LEN_ESC_BITS)).collect(),
            literals: t.literals.iter().map(|x| symbol_prices(x, LIT_ESC_BITS)).collect(),
        }
    })
}

impl Prices {
    fn value(table: &[u32], value: u64) -> u32 {
        let (code, extra) = len_code(value);
        table[code] + (extra << crate::rc::PRICE_FRAC)
    }

    /// A literal `byte` following `before`.
    #[inline]
    pub(crate) fn literal(&self, before: u8, byte: u8) -> u32 {
        self.literals[lit_class(before)][usize::from(byte)]
    }

    /// Everything a copy from `src` costs except its length: the literal run before it and
    /// its source.
    pub(crate) fn head(&self, st: &State, src: Src) -> u32 {
        let run = Self::value(&self.runs[st.kind()], st.run() as u64);
        let ctx = if st.run() > 0 { 0 } else { 1 + st.kind() };
        let (code, value) = source_code(st, src);
        let extra = if code >= 5 { len_code(value).1 } else { 0 };
        run + self.sources[ctx][code] + (extra << crate::rc::PRICE_FRAC)
    }

    /// The length of a copy from `src`.
    #[inline]
    pub(crate) fn length(&self, src: Src, len: usize) -> u32 {
        Self::value(&self.lengths[kind_of(src)], len as u64 - 1)
    }
}

/// Reads symbols and raw bits in coding order.
struct Reader<'a> {
    inner: crate::fse::Reader<'a>,
}

impl Reader<'_> {
    #[inline]
    fn bits(&mut self, count: u32) -> Result<u64, Error> {
        self.inner.bits_long(count)
    }

    #[inline]
    fn escaped(&mut self, table: &Table, bits: u32) -> Result<usize, Error> {
        let s = self.inner.symbol(&table.fse)?;
        if s == table.escape {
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
        Ok(len_value(code, self.bits(extra_bits(code))?))
    }
}

/// Decodes a delta written by [`encode`].
pub(crate) fn decode(base: &[u8], data: &[u8], new_len: usize, cursor: usize) -> Result<Vec<u8>, Error> {
    let t = tables();
    if new_len == 0 {
        return Ok(Vec::new());
    }
    let mut r = Reader {
        inner: crate::fse::Reader::new(data)?,
    };
    let mut out = Vec::with_capacity(new_len.min(base.len().saturating_add(data.len() << 6).saturating_add(1 << 16)));
    let mut st = State::at(cursor);
    while out.len() < new_len {
        let run = usize::try_from(r.length(&t.runs[st.kind()])?).map_err(|_| Error::Corrupt)?;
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
        let ctx = if run > 0 { 0 } else { 1 + st.kind() };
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
        let len = r.length(&t.lengths[kind_of(src)])?.saturating_add(1);
        let len = usize::try_from(len).map_err(|_| Error::Corrupt)?;
        if len > new_len - out.len() {
            return Err(Error::Corrupt);
        }
        crate::codec::copy_into(&mut out, base, &st, src, len)?;
        st.apply(src, len);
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
            let total: u32 = (0..=table.escape).map(|s| u32::from(table.freq(s))).sum();
            assert_eq!(total, SCALE);
        }
    }
}
