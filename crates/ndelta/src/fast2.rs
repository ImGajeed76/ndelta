//! The fast layout's second form, for large deltas of structured text: every table fitted to
//! the delta, finer length codes, codes for older and near target distances, literal-run
//! contexts by the byte before the run, and the first literal after a copy in the context of
//! the byte that follows the copy's source (where a row copied from the row before differs,
//! its byte there predicts the new one). A 4.2 MB CSV: 259 → 187 KB (simulated), decoded as fast.

use crate::Error;
use crate::codec::{DIAGONAL, NEAR_MIN_DIST, REPS, Src, State};
use crate::fast::{FastState, Ops};
use crate::fast::{Item, Table};

/// Lengths below `EXACT` have codes of their own; each power of two above is split into
/// `1 << SUB_BITS` codes.
const EXACT: usize = 1 << EXACT_LOG;
const EXACT_LOG: u32 = 6;
const SUB_BITS: u32 = 3;
const LEN_CODES: usize = EXACT + (64 - EXACT_LOG as usize) * (1 << SUB_BITS);

fn len_code(v: u64) -> (usize, u32) {
    if v < EXACT as u64 {
        #[allow(clippy::cast_possible_truncation)]
        return (v as usize, 0);
    }
    let b = v.ilog2();
    #[allow(clippy::cast_possible_truncation)]
    let sub = ((v >> (b - SUB_BITS)) & ((1 << SUB_BITS) - 1)) as usize;
    (EXACT + ((b - EXACT_LOG) as usize) * (1 << SUB_BITS) + sub, b - SUB_BITS)
}

fn len_value(code: usize, extra: u64) -> u64 {
    if code < EXACT {
        return code as u64;
    }
    let b = (code - EXACT) / (1 << SUB_BITS) + EXACT_LOG as usize;
    let sub = ((code - EXACT) % (1 << SUB_BITS)) as u64;
    (1 << b) | (sub << (b - SUB_BITS as usize)) | extra
}

fn extra_bits(code: usize) -> u32 {
    if code < EXACT {
        0
    } else {
        u32::try_from((code - EXACT) / (1 << SUB_BITS)).unwrap_or(0) + EXACT_LOG - SUB_BITS
    }
}

/// Source codes: as in the fast layout up to the last target distance again (6), then the
/// older target distances, then near ones (per recent distance, below or above it, the
/// difference 1 to `NEAR_GAP`), then distances as in the fast layout.
const SRC_REPEAT_DELTA: usize = 5;
const SRC_REPEAT_TARGET: usize = 6;
const SRC_OLDER: usize = 7;
const SRC_NEAR: usize = SRC_OLDER + 3;
const NEAR_GAP: usize = 4;
const SRC_DISTANCES: usize = SRC_NEAR + 4 * 2 * NEAR_GAP;
const SRC_CODES: usize = SRC_DISTANCES + 3 * crate::fast::LEN_CODES;

const RUNS: usize = 0;
const SOURCES: usize = 1;
const LENGTHS: usize = 2;
const LITERALS: usize = 3;
const GROUPS: usize = 4;
/// Byte classes of the byte before a literal run.
const CLASSES: usize = 5;
/// Contexts: runs by the last copy's kind and the byte before; sources as in the fast layout;
/// lengths by kind, a repeated target distance apart; literals by the byte before, the first
/// after a copy by the byte after its source (256 more).
const CONTEXTS: [usize; GROUPS] = [6 * CLASSES, 7, 7, 512];
const ALPHABETS: [usize; GROUPS] = [LEN_CODES, SRC_CODES, LEN_CODES, 256];
/// Deltas with at least this many items have their symbol groups in streams of their own.
const STREAMS_MIN_ITEMS: usize = 1 << 16;

/// Contexts with fewer symbols share their group's table.
const OWN_MIN: u32 = 24;

fn class(b: u8) -> usize {
    usize::from(CLASS[usize::from(b)])
}

/// [`class`] of every byte: a lookup, as branches on text bytes mispredict (a tenth of a
/// copy-dense decode).
const CLASS: [u8; 256] = {
    let mut classes = [4u8; 256];
    let mut b = 0;
    while b < 256 {
        #[allow(clippy::cast_possible_truncation)]
        let byte = b as u8;
        classes[b] = match byte {
            b'0'..=b'9' => 0,
            b'a'..=b'z' | b'A'..=b'Z' => 1,
            b',' | b';' | b'\t' | b'|' => 2,
            b'\n' => 3,
            _ => 4,
        };
        b += 1;
    }
    classes
};

fn run_context(st: &impl Ops, before: u8) -> usize {
    st.kind() * CLASSES + class(before)
}

fn length_context(st: &impl Ops, src: Src) -> usize {
    match src {
        Src::Target(d) if d == st.target_dist() => 6,
        _ => crate::fast::kind_of(src),
    }
}

/// The recent target distances (the last one first): near codes refer to them.
fn recent(st: &impl Ops) -> [usize; 4] {
    let o = st.older_targets();
    [st.target_dist(), o[0], o[1], o[2]]
}

/// Source code of a copy, the value its raw bits refine and how many there are.
fn source_code(st: &State, src: Src) -> (usize, u64, u32) {
    match src {
        Src::Rep(DIAGONAL) => (4, 0, 0),
        Src::Rep(k) => (k, 0, 0),
        Src::Base(offset) if Some(offset) == st.repeat_delta() => (SRC_REPEAT_DELTA, 0, 0),
        Src::Target(dist) if dist == st.target_dist() => (SRC_REPEAT_TARGET, 0, 0),
        Src::Base(offset) => {
            let cursor = st.reps[0];
            let value = offset.abs_diff(cursor) as u64 - 1;
            let (code, extra) = crate::fast::len_code(value);
            let back = usize::from(offset < cursor);
            (SRC_DISTANCES + back * crate::fast::LEN_CODES + code, value, extra)
        }
        Src::Target(dist) => {
            let r = recent(st);
            if let Some(k) = r[1..].iter().position(|&d| d == dist) {
                return (SRC_OLDER + k, 0, 0);
            }
            let near = r
                .iter()
                .enumerate()
                .filter(|&(_, &d)| d >= NEAR_MIN_DIST)
                .map(|(k, &d)| (d.abs_diff(dist), k, dist < d))
                .filter(|&(gap, _, _)| (1..=NEAR_GAP).contains(&gap))
                .min();
            if let Some((gap, k, below)) = near {
                return (SRC_NEAR + (k * 2 + usize::from(below)) * NEAR_GAP + gap - 1, 0, 0);
            }
            let value = dist as u64 - 1;
            let (code, extra) = crate::fast::len_code(value);
            (SRC_DISTANCES + 2 * crate::fast::LEN_CODES + code, value, extra)
        }
    }
}

/// Where the byte after a copy's source is: in the new data (a target copy) or the base.
#[derive(Clone, Copy)]
enum After {
    New(usize),
    Base(usize),
}

fn after_copy(st: &impl Ops, src: Src, at: usize, len: usize) -> Option<After> {
    match src {
        Src::Target(dist) => Some(After::New(at + len - dist)),
        _ => st.base_offset(src).map(|o| After::Base(o + len)),
    }
}

/// The byte `after` points to, if it exists yet.
fn matched(after: Option<After>, base: &[u8], new: &[u8]) -> Option<u8> {
    match after? {
        After::New(p) => new.get(p).copied(),
        After::Base(p) => base.get(p).copied(),
    }
}

fn literal_context(k: usize, before: u8, matched: Option<u8>) -> usize {
    match matched {
        Some(m) if k == 0 => 256 + usize::from(m),
        _ => usize::from(before),
    }
}

#[allow(clippy::cast_possible_truncation)]
fn symbol(items: &mut Vec<Item>, group: usize, ctx: usize, symbol: usize) {
    items.push(Item::Symbol {
        group: group as u8,
        ctx: ctx as u16,
        symbol: symbol as u16,
    });
}

fn bits(items: &mut Vec<Item>, value: u64, count: u32) {
    if count > 0 {
        let mask = if count >= 64 { u64::MAX } else { (1 << count) - 1 };
        items.push(Item::Bits(value & mask, count));
    }
}

fn length(items: &mut Vec<Item>, group: usize, ctx: usize, value: u64) {
    let (code, extra) = len_code(value);
    symbol(items, group, ctx, code);
    bits(items, value, extra);
}

/// The items of `ops` in decoding order.
fn write_ops(base: &[u8], new: &[u8], ops: &[(Option<Src>, usize)], cursor: usize) -> Vec<Item> {
    let mut items = Vec::with_capacity(ops.len() * 4);
    let mut st = State::at(cursor);
    let (mut i, mut k) = (0, 0);
    let mut after = None;
    while k < ops.len() || i < new.len() {
        let mut run = 0;
        while let Some(&(None, len)) = ops.get(k) {
            run += len;
            k += 1;
        }
        let before = if i == 0 { 0 } else { new[i - 1] };
        length(&mut items, RUNS, run_context(&st, before), run as u64);
        let m = matched(after, base, &new[..i]);
        for p in i..i + run {
            let before = if p == 0 { 0 } else { new[p - 1] };
            symbol(&mut items, LITERALS, literal_context(p - i, before, m), usize::from(new[p]));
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
        let (code, value, extra) = source_code(&st, src);
        #[cfg(feature = "research")]
        if crate::tune::get("OPSTATS", 0) == 1 {
            let cat = match code {
                0 => "rep0", 1..=3 => "rep1-3", 4 => "diag", SRC_REPEAT_DELTA => "repdelta",
                SRC_REPEAT_TARGET => "reptarget", SRC_OLDER..SRC_NEAR => "older", SRC_NEAR..SRC_DISTANCES => "near",
                _ if code < SRC_DISTANCES + crate::fast::LEN_CODES => "basefwd",
                _ if code < SRC_DISTANCES + 2 * crate::fast::LEN_CODES => "baseback",
                _ => "target",
            };
            eprintln!("op {cat} {} {} {} {run}", extra, len, value);
        }
        symbol(&mut items, SOURCES, ctx, code);
        bits(&mut items, value, extra);
        length(&mut items, LENGTHS, length_context(&st, src), len as u64 - 1);
        after = after_copy(&st, src, i, len);
        st.apply(src, len);
        i += len;
    }
    items
}

/// Bits of `counts` coded with frequencies `freq`, in `1 / 2^16` bits.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn coded_bits(counts: &[u32], freq: &[u16]) -> u64 {
    let log2 = crate::fast::log2_of();
    let bits: f64 = counts
        .iter()
        .zip(freq)
        .filter(|&(&c, _)| c > 0)
        .map(|(&c, &f)| f64::from(c) * (f64::from(crate::fast::SCALE_BITS) - log2[usize::from(f)]))
        .sum();
    (bits * 65536.0) as u64
}

fn description_bits(freq: &[u16]) -> u64 {
    let mut items = Vec::new();
    crate::fast::describe_compact(freq, &mut items);
    let bits: u64 = items
        .iter()
        .map(|item| match *item {
            Item::Bits(_, n) => u64::from(n),
            Item::Symbol { .. } => 0,
        })
        .sum();
    bits << 16
}

fn encoding(freq: &[u16]) -> Table {
    let mut with_escape = freq.to_vec();
    with_escape.push(0);
    Table {
        fse: crate::fse::Table::for_encoding(&with_escape),
        escape: usize::MAX,
    }
}

/// Per group, the shared table (for contexts without their own) and each context's own.
type Tables = Vec<(Option<Table>, Vec<Option<Table>>)>;

/// Fits the tables of `items`, describing them in `header`: per group whether it has a shared
/// table and that table, then per context whether it has its own and that table. A context
/// gets its own where that is smaller than coding its symbols with the shared one.
fn fit(items: &[Item], header: &mut Vec<Item>) -> Tables {
    let mut counts: Vec<Vec<Vec<u32>>> =
        (0..GROUPS).map(|g| vec![vec![0; ALPHABETS[g]]; CONTEXTS[g]]).collect();
    for item in items {
        if let Item::Symbol { group, ctx, symbol } = *item {
            counts[usize::from(group)][usize::from(ctx)][usize::from(symbol)] += 1;
        }
    }
    let mut tables = Vec::with_capacity(GROUPS);
    for rows in &counts {
        let merged = |own: &[bool]| {
            let mut sum = vec![0u32; rows[0].len()];
            for (row, _) in rows.iter().zip(own).filter(|(_, o)| !**o) {
                for (s, &c) in sum.iter_mut().zip(row) {
                    *s += c;
                }
            }
            sum
        };
        let all = merged(&vec![false; rows.len()]);
        let shared_all = all.iter().any(|&c| c > 0).then(|| crate::fast::normalize(&all));
        let own: Vec<bool> = rows
            .iter()
            .map(|row| {
                if row.iter().sum::<u32>() < OWN_MIN {
                    return false;
                }
                let freq = crate::fast::normalize(row);
                let alone = coded_bits(row, &freq) + description_bits(&freq) + (1 << 16);
                shared_all.as_ref().is_none_or(|shared| alone < coded_bits(row, shared))
            })
            .collect();
        let rest = merged(&own);
        let shared = rest.iter().any(|&c| c > 0).then(|| crate::fast::normalize(&rest));
        header.push(Item::Bits(u64::from(shared.is_some()), 1));
        if let Some(freq) = &shared {
            crate::fast::describe_compact(freq, header);
        }
        let own_tables = rows
            .iter()
            .zip(&own)
            .map(|(row, &o)| {
                header.push(Item::Bits(u64::from(o), 1));
                o.then(|| {
                    let freq = crate::fast::normalize(row);
                    crate::fast::describe_compact(&freq, header);
                    encoding(&freq)
                })
            })
            .collect();
        tables.push((shared.map(|f| encoding(&f)), own_tables));
    }
    tables
}

/// Codes recorded operations (literal runs as `None`) in the second form of the fast layout.
pub(crate) fn encode(base: &[u8], new: &[u8], ops: &[(Option<Src>, usize)], cursor: usize) -> Vec<u8> {
    encode_in(base, new, ops, cursor, None)
}

/// [`encode`], with the symbol groups in streams of their own or not (`None`: by size).
fn encode_in(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    streams: Option<bool>,
) -> Vec<u8> {
    let items = write_ops(base, new, ops, cursor);
    let mut header = vec![
        Item::Bits(crate::fast::APPROX_SET as u64, crate::fast::SET_BITS),
        Item::Bits(crate::fast::APPROX_SET as u64, crate::fast::SET_BITS),
    ];
    let tables = fit(&items, &mut header);
    #[cfg(feature = "research")]
    if crate::tune::get("FASTSTATS", 0) == 1 {
        stats(&items, &tables, &header);
    }
    // The streams' sizes and final states cost about 12 bytes: only for deltas large enough
    // to decode measurably faster (godot ru.po 0->4: 5-8% fewer cycles).
    let streams = streams.unwrap_or(
        crate::tune::get("STREAMS", usize::from(items.len() >= STREAMS_MIN_ITEMS)) == 1,
    );
    header.push(Item::Bits(u64::from(streams), 1));
    let mut out = Vec::with_capacity(16 + items.len());
    if !streams {
        code_items(header.iter().chain(&items), &tables, &mut out);
        return out;
    }
    // Sources, lengths and literals in streams of their own (each symbol's raw bits with
    // it), in front of the main one (header, runs) that gives their sizes: the decoder's
    // symbol chains then overlap instead of waiting on one bit position.
    let mut parts: [Vec<Item>; GROUPS] = std::array::from_fn(|_| Vec::new());
    let mut last = RUNS;
    for &item in &items {
        if let Item::Symbol { group, .. } = item {
            last = usize::from(group);
        }
        parts[last].push(item);
    }
    let mut sizes = Vec::new();
    for part in &parts[SOURCES..] {
        let start = out.len();
        code_items(part.iter(), &tables, &mut out);
        sizes.push(out.len() - start);
    }
    for size in sizes {
        crate::fast::put_number(&mut header, size as u64);
    }
    code_items(header.iter().chain(&parts[RUNS]), &tables, &mut out);
    out
}

/// Codes `items` (in decoding order) as one tANS stream appended to `out`.
fn code_items<'i>(
    items: impl DoubleEndedIterator<Item = &'i Item>,
    tables: &Tables,
    out: &mut Vec<u8>,
) {
    let mut enc = crate::fse::Encoder::new();
    for item in items.rev() {
        match *item {
            Item::Bits(value, count) => enc.bits(value, count),
            Item::Symbol { group, ctx, symbol } => {
                let (shared, own) = &tables[usize::from(group)];
                let table = own[usize::from(ctx)]
                    .as_ref()
                    .or(shared.as_ref())
                    .expect("every context in use has a table");
                enc.symbol(&table.fse, symbol);
            }
        }
    }
    enc.finish(out);
}

#[cfg(feature = "research")]
fn stats(items: &[Item], tables: &Tables, header: &[Item]) {
    let log2 = crate::fast::log2_of();
    let (mut bits, mut n, mut raw) = ([0f64; GROUPS], [0u64; GROUPS], 0f64);
    for item in items {
        match *item {
            Item::Bits(_, c) => raw += f64::from(c),
            Item::Symbol { group, ctx, symbol } => {
                let (shared, own) = &tables[usize::from(group)];
                let t = own[usize::from(ctx)].as_ref().or(shared.as_ref()).expect("table");
                let f = t.fse.freq(usize::from(symbol)).max(1);
                bits[usize::from(group)] += f64::from(crate::fast::SCALE_BITS) - log2[usize::from(f)];
                n[usize::from(group)] += 1;
            }
        }
    }
    let head: u32 = header.iter().map(|i| if let Item::Bits(_, c) = i { *c } else { 0 }).sum();
    eprintln!(
        "fast2: runs {:.1} KB/{} sources {:.1}/{} lengths {:.1}/{} literals {:.1}/{} raw {:.1} tables {:.1}",
        bits[0] / 8e3, n[0], bits[1] / 8e3, n[1], bits[2] / 8e3, n[2], bits[3] / 8e3, n[3], raw / 8e3, f64::from(head) / 8e3
    );
}

/// Decoding states per group and context (no table: states that decode as invalid).
type States<'t> = Vec<Vec<crate::fast::Slot<'t>>>;

fn read_tables(r: &mut crate::fse::Reader<'_>) -> Result<Tables, Error> {
    let mut tables = Vec::with_capacity(GROUPS);
    for g in 0..GROUPS {
        let shared = if r.bits(1) == 1 {
            Some(crate::fast::read_compact_table(r, ALPHABETS[g])?)
        } else {
            None
        };
        let mut own = Vec::with_capacity(CONTEXTS[g]);
        for _ in 0..CONTEXTS[g] {
            own.push(if r.bits(1) == 1 {
                Some(crate::fast::read_compact_table(r, ALPHABETS[g])?)
            } else {
                None
            });
        }
        tables.push((shared, own));
    }
    Ok(tables)
}

fn states(tables: &Tables, left: u32) -> States<'_> {
    tables
        .iter()
        .map(|(shared, own)| {
            own.iter()
                .map(|t| {
                    t.as_ref()
                        .or(shared.as_ref())
                        .map_or_else(crate::fast::Slot::none, |t| {
                            crate::fast::Slot::fitted(&t.fse, left)
                        })
                })
                .collect()
        })
        .collect()
}

#[inline(always)]
fn read_length(r: &mut crate::fse::Reader<'_>, slot: &mut crate::fast::Slot<'_>) -> Result<u64, Error> {
    let code = slot.symbol(r);
    if code >= LEN_CODES {
        return Err(Error::Corrupt);
    }
    Ok(len_value(code, r.bits_long(extra_bits(code))))
}

#[inline(always)]
fn read_source(
    r: &mut crate::fse::Reader<'_>,
    slot: &mut crate::fast::Slot<'_>,
    st: &FastState,
) -> Result<Src, Error> {
    let code = slot.symbol(r);
    let recent = recent(st);
    Ok(match code {
        0..REPS => Src::Rep(code),
        4 => {
            st.diagonal().ok_or(Error::Corrupt)?;
            Src::Rep(DIAGONAL)
        }
        SRC_REPEAT_DELTA => Src::Base(st.repeat_delta().ok_or(Error::Corrupt)?),
        SRC_REPEAT_TARGET..SRC_NEAR => match recent[code - SRC_REPEAT_TARGET] {
            0 => return Err(Error::Corrupt),
            d => Src::Target(d),
        },
        SRC_NEAR..SRC_DISTANCES => {
            let rel = code - SRC_NEAR;
            let (which, gap) = (rel / NEAR_GAP, rel % NEAR_GAP + 1);
            let d = recent[which / 2];
            if d == 0 {
                return Err(Error::Corrupt);
            }
            Src::Target(if which % 2 == 1 {
                d.checked_sub(gap).ok_or(Error::Corrupt)?
            } else {
                d + gap
            })
        }
        SRC_DISTANCES..SRC_CODES => {
            let rel = code - SRC_DISTANCES;
            let (group, lc) = (rel / crate::fast::LEN_CODES, rel % crate::fast::LEN_CODES);
            let value = crate::fast::len_value(lc, r.bits_long(crate::fast::extra_bits(lc)))
                .checked_add(1)
                .ok_or(Error::Corrupt)?;
            let value = usize::try_from(value).map_err(|_| Error::Corrupt)?;
            match group {
                0 => Src::Base(st.cursor().checked_add(value).ok_or(Error::Corrupt)?),
                1 => Src::Base(st.cursor().checked_sub(value).ok_or(Error::Corrupt)?),
                _ => Src::Target(value),
            }
        }
        _ => return Err(Error::Corrupt),
    })
}

/// Decodes a delta written by [`encode`], whose header `r` has read up to the tables.
pub(crate) fn decode(
    base: &[u8],
    mut r: crate::fse::Reader<'_>,
    new_len: usize,
    cursor: usize,
    out: Vec<u8>,
) -> Result<Vec<u8>, Error> {
    let tables = read_tables(&mut r)?;
    let s = states(&tables, crate::fast::build_after(r.remaining_bytes()));
    if r.bits(1) == 0 {
        return decode_ops(base, One(r), s, (new_len, cursor), out);
    }
    let mut sizes = [0usize; GROUPS - 1];
    for size in &mut sizes {
        *size = crate::fast::read_number(&mut r)?;
    }
    let total = sizes
        .iter()
        .try_fold(0usize, |a, &b| a.checked_add(b))
        .ok_or(Error::Corrupt)?;
    let front = r.split_front(total)?;
    let (sources, rest) = front.split_at(sizes[0]);
    let (lengths, literals) = rest.split_at(sizes[1]);
    let streams = Many([
        r,
        crate::fse::Reader::new(sources)?,
        crate::fse::Reader::new(lengths)?,
        crate::fse::Reader::new(literals)?,
    ]);
    decode_ops(base, streams, s, (new_len, cursor), out)
}

/// The bitstreams of a delta's symbol groups: one for all, or one each.
trait Streams<'a> {
    fn get(&mut self, group: usize) -> &mut crate::fse::Reader<'a>;
    fn overrun(&self) -> bool;
}

struct One<'a>(crate::fse::Reader<'a>);

impl<'a> Streams<'a> for One<'a> {
    #[inline(always)]
    fn get(&mut self, _: usize) -> &mut crate::fse::Reader<'a> {
        &mut self.0
    }
    fn overrun(&self) -> bool {
        self.0.overrun()
    }
}

struct Many<'a>([crate::fse::Reader<'a>; GROUPS]);

impl<'a> Streams<'a> for Many<'a> {
    #[inline(always)]
    fn get(&mut self, group: usize) -> &mut crate::fse::Reader<'a> {
        &mut self.0[group]
    }
    fn overrun(&self) -> bool {
        self.0.iter().any(crate::fse::Reader::overrun)
    }
}

fn decode_ops<'a>(
    base: &[u8],
    mut r: impl Streams<'a>,
    mut s: States<'_>,
    (new_len, cursor): (usize, usize),
    out: Vec<u8>,
) -> Result<Vec<u8>, Error> {
    let mut out = out;
    out.clear();
    crate::codec::reserve_output(&mut out, new_len);
    let mut st = FastState::at(cursor);
    let mut after = None;
    while out.len() < new_len {
        if r.overrun() {
            return Err(Error::Truncated);
        }
        let before = out.last().copied().unwrap_or(0);
        let run = read_length(r.get(RUNS), &mut s[RUNS][run_context(&st, before)])?;
        let run = usize::try_from(run).map_err(|_| Error::Corrupt)?;
        if run > new_len - out.len() {
            return Err(Error::Corrupt);
        }
        if run > 0 {
            let m = matched(after, base, &out);
            let mut before = before;
            let lr = r.get(LITERALS);
            for k in 0..run {
                let byte = s[LITERALS][literal_context(k, before, m)].symbol(lr);
                let byte = u8::try_from(byte).map_err(|_| Error::Corrupt)?;
                out.push(byte);
                before = byte;
            }
            st.push_literals(run);
        }
        if out.len() == new_len {
            break;
        }
        let ctx = if run > 0 { 0 } else { 1 + st.kind() };
        let src = read_source(r.get(SOURCES), &mut s[SOURCES][ctx], &st)?;
        let len = read_length(r.get(LENGTHS), &mut s[LENGTHS][length_context(&st, src)])?
            .saturating_add(1);
        let len = usize::try_from(len).map_err(|_| Error::Corrupt)?;
        if len > new_len - out.len() {
            return Err(Error::Corrupt);
        }
        let at = out.len();
        crate::codec::copy_from(&mut out, base, st.base_offset(src), src, len)?;
        after = after_copy(&st, src, at, len);
        st.apply(src, len);
    }
    if r.overrun() {
        return Err(Error::Truncated);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn random_operations_roundtrip() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut next = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        let base: Vec<u8> = (0..300_000).map(|i| b"0123456789,abc\n"[i * 7 % 15]).collect();
        let mut new = Vec::new();
        let mut ops = Vec::new();
        let mut dists = [2000usize, 3000, 5000];
        while new.len() < 400_000 {
            let run = next(4);
            for _ in 0..run {
                new.push(next(256) as u8);
            }
            if run > 0 {
                ops.push((None, run));
            }
            let len = 1 + next(80);
            if next(3) == 0 || new.len() < 6000 {
                let o = next(base.len() - len);
                new.extend_from_slice(&base[o..o + len]);
                ops.push((Some(Src::Base(o)), len));
            } else {
                // The last distance again, an older one, or one near them.
                let d = dists[next(3)] + [0, 0, 1, 2, 3, 4, 9].get(next(9)).copied().unwrap_or(0);
                let d = if next(2) == 0 { d } else { d.saturating_sub(next(5)).max(1) };
                if !dists.contains(&d) {
                    dists[next(3)] = d;
                }
                let start = new.len() - d;
                for k in 0..len {
                    new.push(new[start + k]);
                }
                ops.push((Some(Src::Target(d)), len));
            }
        }
        for streams in [false, true] {
            let delta = encode_in(&base, &new, &ops, 0, Some(streams));
            assert_eq!(crate::fast::decode(&base, &delta, new.len(), 0), Ok(new.clone()));
            for cut in [1, delta.len() / 2] {
                assert_ne!(crate::fast::decode(&base, &delta[cut..], new.len(), 0), Ok(new.clone()));
            }
            let mut state = 5u64;
            for _ in 0..300 {
                state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                let mut bad = delta.clone();
                let at = (state >> 33) as usize % bad.len();
                bad[at] ^= 1 << (state >> 61);
                let _ = crate::fast::decode(&base, &bad, new.len(), 0);
            }
        }
    }
}
