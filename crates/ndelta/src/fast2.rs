//! The fast layout's second form, for large deltas of structured text: every table fitted to
//! the delta, finer length codes, codes for older and near target distances, literal-run
//! contexts by the byte before the run, and the first literal after a copy in the context of
//! the byte that follows the copy's source (where a row copied from the row before differs,
//! its byte there predicts the new one). A 4.2 MB CSV: 259 → 187 KB (simulated), decoded as fast.

use crate::prelude::*;

use crate::Error;
use crate::codec::{DIAGONAL, NEAR_MIN_DIST, REPS, Src, State};
use crate::fast::{FastState, Ops};
use crate::fast::{Item, Kind, Start, Table};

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
/// Dictionary words' ranks ([`len_code`]): a group after the others where the delta has words.
const RANKS: usize = 4;
const WORD_GROUPS: usize = 5;
/// Rank codes: ranks below 4096.
const RANK_CODES: usize = EXACT + (12 - EXACT_LOG as usize) * (1 << SUB_BITS);
/// Literal symbols with dictionary words: the bytes, then a word in each form.
const WORD_LITERALS: usize = 256 + crate::dict::FORMS;
/// Byte classes of the byte before a literal run.
const CLASSES: usize = 5;
/// Contexts: runs by the last copy's kind and the byte before; sources as in the fast layout;
/// lengths by kind, a repeated target distance apart; literals by the byte before, the first
/// after a copy by the byte after its source (256 more).
pub(crate) const CONTEXTS: [usize; WORD_GROUPS] = [6 * CLASSES, 7, 7, 512, 1];
pub(crate) const ALPHABETS: [usize; WORD_GROUPS] = [LEN_CODES, SRC_CODES, LEN_CODES, 256, RANK_CODES];

/// A group's alphabet in a delta with dictionary words or without.
const fn alphabet(group: usize, words: bool) -> usize {
    if words && group == LITERALS { WORD_LITERALS } else { ALPHABETS[group] }
}

const fn groups(words: bool) -> usize {
    if words { WORD_GROUPS } else { GROUPS }
}
/// Deltas with at least this many items have their symbol groups in streams of their own.
const STREAMS_MIN_ITEMS: usize = 1 << 16;

/// The literal group's entry count that marks a delta with dictionary words.
const WORDS_MARK: usize = ALPHABETS[LITERALS] + 2;

/// Contexts with fewer symbols share their group's table.
const OWN_MIN: u32 = 24;

/// Clusters [`fit_clustered`] merges at once before merging the survivors.
const CLUSTER_BATCH: usize = 32;

fn class(b: u8) -> usize {
    usize::from(CLASS[usize::from(b)])
}

/// [`class`] of every byte: a lookup, as branches on text bytes mispredict (a tenth of a
/// copy-dense decode).
pub(crate) const CLASS: [u8; 256] = {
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
#[allow(clippy::disallowed_methods)] // encoder: the items of one stream, at most 48 bytes a byte (`crate::stream_held`)
fn symbol(items: &mut Vec<Item>, group: usize, ctx: usize, symbol: usize) {
    items.push(Item::symbol(group as u8, ctx as u16, symbol as u16));
}

fn bits(items: &mut Vec<Item>, value: u64, count: u32) {
    if count > 0 {
        let mask = if count >= 64 { u64::MAX } else { (1 << count) - 1 };
        crate::fast::push_bits(items, value & mask, count);
    }
}

fn length(items: &mut Vec<Item>, group: usize, ctx: usize, value: u64) {
    let (code, extra) = len_code(value);
    symbol(items, group, ctx, code);
    bits(items, value, extra);
}

/// The items of `ops` from `start` up to operation `end` (`ops.len()`, or one after a copy) in
/// decoding order, and whether they have dictionary words.
#[allow(clippy::disallowed_methods)] // encoder: the items of one stream, at most 48 bytes a byte (`crate::stream_held`)
fn write_ops(base: &[u8], new: &[u8], ops: &[(Option<Src>, usize)], start: &Start, end: usize, room: Vec<Item>) -> (Vec<Item>, bool) {
    let Start { mut k, mut i, mut st, last, .. } = *start;
    // Literals have an item each: room for them at once rather than grown into.
    let literals: usize = ops[k..end].iter().filter(|op| op.0.is_none()).map(|op| op.1).sum();
    let mut items = room;
    items.clear();
    items.reserve((end - k) * 4 + literals);
    let mut words = false;
    let mut after = last.and_then(|(st, src, at, len)| after_copy(&st, src, at, len));
    while k < end || end == ops.len() && i < new.len() {
        // A literal run holds the dictionary words among its literals.
        let mut run = 0;
        let from = k;
        while let Some(&(src, len)) = ops.get(k)
            && src.is_none_or(|s| crate::codec::word_ref(s).is_some())
        {
            run += len;
            k += 1;
        }
        let before = if i == 0 { 0 } else { new[i - 1] };
        length(&mut items, RUNS, run_context(&st, before), run as u64);
        let m = matched(after, base, &new[..i]);
        let mut p = i;
        for &(src, len) in &ops[from..k] {
            let before = if p == 0 { 0 } else { new[p - 1] };
            if let Some((rank, form)) = src.and_then(crate::codec::word_ref) {
                words = true;
                symbol(&mut items, LITERALS, literal_context(p - i, before, m), 256 + usize::from(form));
                let (code, extra) = len_code(u64::from(rank));
                symbol(&mut items, RANKS, 0, code);
                bits(&mut items, u64::from(rank), extra);
            } else {
                for q in p..p + len {
                    let before = if q == 0 { 0 } else { new[q - 1] };
                    symbol(&mut items, LITERALS, literal_context(q - i, before, m), usize::from(new[q]));
                }
            }
            p += len;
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
        #[cfg(ndelta_research)]
        if crate::tune::get("SRCDUMP", 0) == 1 {
            eprintln!("src {ctx} {code} {value} {extra}");
        }
        symbol(&mut items, SOURCES, ctx, code);
        bits(&mut items, value, extra);
        length(&mut items, LENGTHS, length_context(&st, src), len as u64 - 1);
        after = after_copy(&st, src, i, len);
        st.apply(src, len);
        i += len;
    }
    (items, words)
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
    crate::fast::compact_bits(freq) << 16
}

#[allow(clippy::disallowed_methods)] // encoder: tables of at most 2^16 symbols, a few a group
fn encoding(freq: &[u16]) -> Table {
    let mut with_escape = freq.to_vec();
    with_escape.push(0);
    Table {
        fse: crate::fse::Table::for_encoding(&with_escape),
        escape: usize::MAX,
    }
}

/// A group's tables, and per context the one it codes with (none where it has no symbols).
struct Group {
    tables: Vec<Table>,
    of: Vec<Option<u16>>,
}

impl Group {
    fn table(&self, ctx: usize) -> Option<&Table> {
        self.of[ctx].map(|t| &self.tables[usize::from(t)])
    }
}

type Tables = Vec<Group>;

/// A group's fit: its header items, its tables' frequencies and each context's table.
struct Fit {
    header: Vec<Item>,
    freqs: Vec<Vec<u16>>,
    of: Vec<Option<u16>>,
}

impl Fit {
    /// Header and coded bits (in 1/65536 bits).
    fn bits(&self, rows: &[Vec<u32>]) -> u64 {
        let head: u64 = self.header.iter().map(|i| if let Kind::Bits(_, n) = i.get() { u64::from(n) } else { 0 }).sum();
        (head << 16) + self.coded(rows)
    }

    /// The symbols' coded bits by their tables' frequencies (in 1/65536 bits).
    fn coded(&self, rows: &[Vec<u32>]) -> u64 {
        rows.iter()
            .zip(&self.of)
            .filter_map(|(row, t)| Some(coded_bits(row, &self.freqs[usize::from((*t)?)])))
            .sum()
    }

    fn group(self) -> Group {
        Group { tables: self.freqs.iter().map(|f| encoding(f)).collect(), of: self.of }
    }
}

/// Fits the tables of `items` (in chunks, counted on up to `threads` threads), describing them in `header`: per group whether it has a shared
/// table and that table, then per context whether it has its own and that table. A context
/// gets its own where that is smaller than coding its symbols with the shared one. The literal
/// group may instead have its contexts clustered ([`fit_clustered`]), where that is smaller.
/// With dictionary words (`words`), the literal group's description starts with a shared-table
/// flag and an entry count of 258 (more than its alphabet without them has) and is then that
/// of its tables over the words' larger alphabet; the ranks' group follows the others. Also
/// the items' size by those frequencies, raw bits included (in 1/65536 bits).
#[allow(clippy::disallowed_methods)] // encoder: tables of at most 2^16 symbols, a few a group, and a header of a few items a table
fn fit(items: &[Vec<Item>], header: &mut Vec<Item>, (cluster, words): (bool, bool), threads: usize) -> (Vec<Fit>, u64) {
    let alphabets: Vec<usize> = (0..groups(words)).map(|g| alphabet(g, words)).collect();
    let chunks = crate::parallel(items.len(), threads, |k| count(&items[k], &alphabets, words));
    let mut chunks = chunks.into_iter();
    let (mut counts, mut sums, mut raw) = chunks.next().unwrap_or_else(|| count(&[], &alphabets, words));
    for (chunk_counts, chunk_sums, chunk_raw) in chunks {
        for (rows, chunk_rows) in counts.iter_mut().zip(chunk_counts) {
            for (row, chunk_row) in rows.iter_mut().zip(chunk_rows).filter(|(_, r)| !r.is_empty()) {
                if row.is_empty() {
                    *row = chunk_row;
                } else {
                    row.iter_mut().zip(chunk_row).for_each(|(n, k)| *n += k);
                }
            }
        }
        for (row, chunk_row) in sums.iter_mut().zip(chunk_sums) {
            row.iter_mut().zip(chunk_row).for_each(|(n, k)| *n += k);
        }
        raw += chunk_raw;
    }
    #[cfg(ndelta_research)]
    if crate::tune::get("FITDUMP", 0) == 1 {
        eprintln!("fit");
        for (g, rows) in counts.iter().enumerate() {
            for (c, row) in rows.iter().enumerate().filter(|(_, r)| r.iter().any(|&x| x > 0)) {
                eprintln!("{g} {c} {row:?}");
            }
        }
    }
    let mut fits = Vec::with_capacity(groups(words));
    let mut size = raw << 16;
    for ((g, rows), sums) in counts.iter().enumerate().zip(&sums) {
        let mut best = fit_plain(rows, sums, alphabets[g]);
        if g == LITERALS && words {
            header.push(Item::bits(1, 1));
            crate::fast::put_gamma(header, WORDS_MARK as u64);
        }
        if g == LITERALS && cluster && crate::tune::get("CLUSTER", 1) == 1
            && let Some(clustered) = fit_clustered(rows, sums, alphabet(g, words))
        {
            #[cfg(ndelta_research)]
            #[allow(clippy::cast_precision_loss)]
            if crate::tune::get("CLUSTERSTATS", 0) == 1 {
                let head = |f: &Fit| f.header.iter().map(|i| if let Kind::Bits(_, n) = i.get() { u64::from(n) } else { 0 }).sum::<u64>();
                eprintln!(
                    "literals: plain tables {} header {:.0} B coded {:.0} B; clustered tables {} header {:.0} B coded {:.0} B",
                    best.freqs.len(), head(&best) as f64 / 8.0, ((best.bits(rows) >> 16) - head(&best)) as f64 / 8.0,
                    clustered.freqs.len(), head(&clustered) as f64 / 8.0, ((clustered.bits(rows) >> 16) - head(&clustered)) as f64 / 8.0,
                );
            }
            if clustered.bits(rows) < best.bits(rows) {
                best = clustered;
            }
        }
        header.extend_from_slice(&best.header);
        size += best.coded(rows);
        fits.push(best);
    }
    (fits, size)
}

/// Symbol counts per group, context and symbol (empty where none), per group and context, and
/// raw bits ([`count`]).
type Counted = (Vec<Vec<Vec<u32>>>, Vec<Vec<u32>>, u64);

/// Each context's symbols of `items` per symbol where it has any (most of the literal contexts
/// have none, and clearing and passing over their counts took most of the fitting) and in all,
/// and their raw bits.
#[allow(clippy::disallowed_methods)] // encoder: tables of at most 2^16 symbols, a few a group
fn count(items: &[Item], alphabets: &[usize], words: bool) -> Counted {
    let mut counts: Vec<Vec<Vec<u32>>> = (0..groups(words)).map(|g| vec![Vec::new(); CONTEXTS[g]]).collect();
    let mut sums: Vec<Vec<u32>> = (0..groups(words)).map(|g| vec![0; CONTEXTS[g]]).collect();
    let mut raw = 0u64;
    for item in items {
        match item.get() {
            Kind::Symbol { group, ctx, symbol } => {
                let (g, c) = (usize::from(group), usize::from(ctx));
                let row = &mut counts[g][c];
                if row.is_empty() {
                    *row = vec![0; alphabets[g]];
                }
                row[usize::from(symbol)] = row[usize::from(symbol)].saturating_add(1);
                sums[g][c] = sums[g][c].saturating_add(1);
            }
            Kind::Bits(_, n) => raw += u64::from(n),
        }
    }
    (counts, sums, raw)
}

/// The shared table and the contexts' own ones, as [`fit`] describes, for contexts with
/// `sums` symbols each (the others' counts may be left empty) over `alphabet` symbols.
#[allow(clippy::cast_possible_truncation)]
#[allow(clippy::disallowed_methods)] // encoder: tables of at most 2^16 symbols, a few a group
fn fit_plain(rows: &[Vec<u32>], sums: &[u32], alphabet: usize) -> Fit {
    let merged = |own: &[Option<Vec<u16>>]| {
        let mut sum = vec![0u32; alphabet];
        for ((row, _), _) in rows.iter().zip(own).zip(sums).filter(|((_, o), n)| o.is_none() && **n > 0) {
            for (s, &c) in sum.iter_mut().zip(row) {
                *s = s.saturating_add(c);
            }
        }
        sum
    };
    let all = merged(&vec![None; rows.len()]);
    let shared_all = sums.iter().any(|&n| n > 0).then(|| crate::fast::normalize(&all));
    // The contexts that get tables of their own, with them.
    let mut own: Vec<Option<Vec<u16>>> = rows
        .iter()
        .zip(sums)
        .map(|(row, &n)| {
            if n < OWN_MIN {
                return None;
            }
            let freq = crate::fast::normalize(row);
            let alone = coded_bits(row, &freq) + description_bits(&freq) + (1 << 16);
            shared_all.as_ref().is_none_or(|shared| alone < coded_bits(row, shared)).then_some(freq)
        })
        .collect();
    let rest = merged(&own);
    let shared = rest.iter().any(|&c| c > 0).then(|| crate::fast::normalize(&rest));
    let mut fit = Fit { header: Vec::new(), freqs: Vec::new(), of: Vec::with_capacity(rows.len()) };
    fit.header.push(Item::bits(u64::from(shared.is_some()), 1));
    if let Some(freq) = shared {
        crate::fast::describe_compact(&freq, &mut fit.header);
        fit.freqs.push(freq);
    }
    for (o, &n) in own.iter_mut().zip(sums) {
        fit.header.push(Item::bits(u64::from(o.is_some()), 1));
        if let Some(freq) = o.take() {
            crate::fast::describe_compact(&freq, &mut fit.header);
            fit.of.push(Some(fit.freqs.len() as u16));
            fit.freqs.push(freq);
        } else {
            // The shared table, if the context has symbols (then there is one).
            fit.of.push((n > 0).then_some(0));
        }
    }
    fit
}

/// The contexts of `rows` clustered, brotli-style: contexts with at least `OWN_MIN` symbols
/// start as clusters of their own, the others as one; the pair whose merge saves most (coded
/// bits by entropy, description by its gamma codes) is merged until none saves. Described as
/// a shared table whose entry count is the escape `alphabet + 1`, then the cluster count, the
/// clusters' tables and per context its table (0: none, else 1 + index) moved to front and
/// gamma coded.
#[allow(clippy::cast_possible_truncation)]
#[allow(clippy::disallowed_methods)] // encoder: tables of at most 2^16 symbols, a few a group
fn fit_clustered(rows: &[Vec<u32>], sums: &[u32], alphabet: usize) -> Option<Fit> {
    let used: Vec<usize> = (0..rows.len()).filter(|&c| sums[c] > 0).collect();
    if used.len() < 3 {
        return None;
    }
    // Clusters: counts and member contexts.
    let mut clusters: Vec<Cluster> = Vec::new();
    let mut small = (vec![0u32; alphabet], Vec::new());
    for &c in &used {
        if sums[c] >= OWN_MIN {
            clusters.push((rows[c].clone(), vec![c]));
        } else {
            for (s, &x) in small.0.iter_mut().zip(&rows[c]) {
                *s = s.saturating_add(x);
            }
            small.1.push(c);
        }
    }
    if !small.1.is_empty() {
        clusters.push(small);
    }
    // In batches first, then the survivors together (brotli's way): the pairs' savings cost
    // the square of the clusters merged at once.
    let batch = crate::tune::get("CLUSTERBATCH", CLUSTER_BATCH).max(2);
    let mut survivors = Vec::new();
    while !clusters.is_empty() {
        let rest = clusters.split_off(clusters.len().saturating_sub(batch));
        survivors.extend(merge(rest, alphabet));
    }
    let clusters = merge(survivors, alphabet);
    let mut members: Vec<Vec<usize>> = clusters.into_iter().map(|c| c.1).collect();
    // Each context then moves to the table that codes it in the fewest bits, and the tables
    // are fitted again to their new members (brotli's remapping).
    for _ in 0..crate::tune::get("REMAP", 1) {
        let freqs: Vec<Vec<u16>> = members.iter().map(|m| crate::fast::normalize(&summed(rows, m, alphabet))).collect();
        let mut moved: Vec<Vec<usize>> = vec![Vec::new(); members.len()];
        for &c in &used {
            let best = (0..freqs.len()).min_by_key(|&k| coded_bits_strict(&rows[c], &freqs[k])).expect("a cluster");
            moved[best].push(c);
        }
        moved.retain(|m| !m.is_empty());
        members = moved;
    }
    let mut fit = Fit { header: Vec::new(), freqs: Vec::new(), of: vec![None; rows.len()] };
    fit.header.push(Item::bits(1, 1));
    crate::fast::put_gamma(&mut fit.header, alphabet as u64 + 1);
    crate::fast::put_gamma(&mut fit.header, members.len() as u64);
    for m in &members {
        let freq = crate::fast::normalize(&summed(rows, m, alphabet));
        crate::fast::describe_compact(&freq, &mut fit.header);
        for &c in m {
            fit.of[c] = Some(fit.freqs.len() as u16);
        }
        fit.freqs.push(freq);
    }
    let mut order: Vec<u16> = (0..=members.len() as u16).collect();
    for t in &fit.of {
        let v = t.map_or(0, |t| t + 1);
        let rank = order.iter().position(|&o| o == v).expect("in the list");
        order.remove(rank);
        order.insert(0, v);
        crate::fast::put_gamma(&mut fit.header, rank as u64 + 1);
    }
    Some(fit)
}

/// A cluster's counts and member contexts.
type Cluster = (Vec<u32>, Vec<usize>);

/// `clusters` merged greedily: the pair whose merge saves most ([`estimate`]) until none saves.
#[allow(clippy::disallowed_methods)] // encoder: tables of at most 2^16 symbols, a few a group
fn merge(mut clusters: Vec<Cluster>, alphabet: usize) -> Vec<Cluster> {
    let n = clusters.len();
    let mut cost: Vec<f64> = clusters.iter().map(|(c, _)| estimate(c)).collect();
    // Savings of merging each pair (i < j), kept up to date as clusters merge.
    let mut save = vec![f64::NEG_INFINITY; n * n];
    let mut sum = vec![0u32; alphabet];
    for i in 0..n {
        for j in i + 1..n {
            for ((s, &a), &b) in sum.iter_mut().zip(&clusters[i].0).zip(&clusters[j].0) {
                *s = a.saturating_add(b);
            }
            save[i * n + j] = cost[i] + cost[j] - estimate(&sum);
        }
    }
    let mut alive = vec![true; n];
    // Per cluster its best partner after it: (saving, partner).
    let row_best = |save: &[f64], alive: &[bool], i: usize| {
        (i + 1..n).filter(|&j| alive[j]).map(|j| (save[i * n + j], j)).fold((f64::NEG_INFINITY, usize::MAX), |a, b| if b.0 > a.0 { b } else { a })
    };
    let mut best: Vec<(f64, usize)> = (0..n).map(|i| row_best(&save, &alive, i)).collect();
    while let Some(i) = (0..n).filter(|&i| alive[i]).max_by(|&a, &b| best[a].0.total_cmp(&best[b].0)) {
        let (gain, j) = best[i];
        if gain <= 0.0 {
            break;
        }
        let (counts, members) = core::mem::take(&mut clusters[j]);
        for (s, &x) in clusters[i].0.iter_mut().zip(&counts) {
            *s = s.saturating_add(x);
        }
        clusters[i].1.extend(members);
        alive[j] = false;
        cost[i] = estimate(&clusters[i].0);
        for k in (0..n).filter(|&k| alive[k] && k != i) {
            for ((s, &a), &b) in sum.iter_mut().zip(&clusters[i].0).zip(&clusters[k].0) {
                *s = a.saturating_add(b);
            }
            let (lo, hi) = (i.min(k), i.max(k));
            save[lo * n + hi] = cost[i] + cost[k] - estimate(&sum);
        }
        for r in (0..n).filter(|&r| alive[r]) {
            if r == i || best[r].1 == i || best[r].1 == j {
                best[r] = row_best(&save, &alive, r);
            } else if r < i && save[r * n + i] > best[r].0 {
                best[r] = (save[r * n + i], i);
            }
        }
    }
    clusters.into_iter().zip(alive).filter_map(|(c, a)| a.then_some(c)).collect()
}

/// The counts of the contexts `members` of `rows`, summed.
#[allow(clippy::disallowed_methods)] // encoder: tables of at most 2^16 symbols, a few a group
fn summed(rows: &[Vec<u32>], members: &[usize], alphabet: usize) -> Vec<u32> {
    let mut sum = vec![0u32; alphabet];
    for &c in members {
        for (s, &x) in sum.iter_mut().zip(&rows[c]) {
            *s = s.saturating_add(x);
        }
    }
    sum
}

/// [`coded_bits`], with symbols the table lacks priced out of reach.
fn coded_bits_strict(counts: &[u32], freq: &[u16]) -> u64 {
    if counts.iter().zip(freq).any(|(&c, &f)| c > 0 && f == 0) {
        return u64::MAX;
    }
    coded_bits(counts, freq)
}

/// Bits to code `counts` with their own table: entropy plus the description's gamma codes
/// (the gaps between present symbols and their frequencies).
#[allow(clippy::cast_possible_truncation)]
fn estimate(counts: &[u32]) -> f64 {
    let total: u32 = counts.iter().copied().fold(0u32, u32::saturating_add);
    if total == 0 {
        return 0.0;
    }
    // A frequency's gamma code by the bit lengths of the count and the total.
    let (mut coded, mut described, mut next, mut present) = (xlog2(total), 0u32, 0usize, 0u32);
    for (symbol, &c) in counts.iter().enumerate().filter(|(_, c)| **c > 0) {
        coded -= xlog2(c);
        let freq_bits = (c.ilog2() + crate::fast::SCALE_BITS).saturating_sub(total.ilog2());
        described += 2 * ((symbol - next + 1) as u32).ilog2() + 2 * freq_bits + 2;
        next = symbol + 1;
        present += 1;
    }
    coded + f64::from(described) + f64::from(2 * present.ilog2() + 1)
}

/// `c * log2(c)`, from a table below `XLOG2_TABLE`.
fn xlog2(c: u32) -> f64 {
    static TABLE: crate::sync::Once<Vec<f64>> = crate::sync::Once::new();
    let table = TABLE.get_or_init(|| (0..XLOG2_TABLE).map(|c| f64::from(c) * crate::math::log2(f64::from(c).max(1.0))).collect());
    match table.get(c as usize) {
        Some(&v) => v,
        None => f64::from(c) * crate::math::log2(f64::from(c)),
    }
}

const XLOG2_TABLE: u32 = 1 << 12;

/// Codes recorded operations (literal runs as `None`) in the second form of the fast layout,
/// with the literal contexts clustered where that is smaller if `cluster`.
#[cfg(test)]
pub(crate) fn encode(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    cluster: bool,
) -> (Vec<u8>, crate::fast::TableWork) {
    let mut work = crate::fast::TableWork::default();
    let coded = encode_in(base, new, ops, (cursor, cluster), (None, Vec::new(), None), Some(&mut work), 1).expect("no limit").0;
    (coded, work)
}

/// Codes recorded operations (literal runs as `None`) in the second form of the fast layout,
/// with the literal contexts clustered where that is smaller if `cluster` and its items in
/// `room` (emptied first), unless the coding's size by its tables' frequencies is at least
/// `limit` bytes: the coder comes a few bytes above that size (2,112 codings of the tuning
/// text: 1 byte to 0.13% above), so the coding would not be smaller than one of `limit` bytes,
/// and its tables are not built nor its items coded. Where the first form is smaller, that
/// coding was most of the second form's time.
pub(crate) fn encode_below(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    (cursor, cluster): (usize, bool),
    room: Vec<Item>,
    limit: usize,
) -> Option<(Vec<u8>, crate::fast::TableWork)> {
    let mut work = crate::fast::TableWork::default();
    let coded = encode_in(base, new, ops, (cursor, cluster), (None, room, Some(limit)), Some(&mut work), 1)?.0;
    Some((coded, work))
}

/// [`encode_below`] without a limit, its items written, counted and coded in chunks on up to
/// `threads` threads; also its size estimate in bytes, which `encode_below` compares with its
/// limit.
pub(crate) fn encode_estimated(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    (cursor, cluster): (usize, bool),
    threads: usize,
) -> ((Vec<u8>, crate::fast::TableWork), usize) {
    let mut work = crate::fast::TableWork::default();
    let (coded, estimate) = encode_in(base, new, ops, (cursor, cluster), (None, Vec::new(), None), Some(&mut work), threads).expect("no limit");
    ((coded, work), estimate)
}

/// [`encode_below`], with the symbol groups in streams of their own or not (`None`: by size),
/// and without a limit if `limit` is `None`; on up to `threads` threads. Also the estimate.
#[allow(clippy::too_many_arguments)]
#[allow(clippy::disallowed_methods)] // encoder: the items of one stream, at most 48 bytes a byte (`crate::stream_held`)
fn encode_in(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    (cursor, cluster): (usize, bool),
    (streams, room, limit): (Option<bool>, Vec<Item>, Option<usize>),
    work: Option<&mut crate::fast::TableWork>,
    threads: usize,
) -> Option<(Vec<u8>, usize)> {
    let starts = if threads > 1 { crate::fast::chunk_starts(new.len(), ops, cursor, threads) } else { vec![Start::at(cursor)] };
    let end = |c: usize| starts.get(c + 1).map_or(ops.len(), |s| s.k);
    let room = crate::sync::Lock::new(Some(room));
    let written = crate::parallel(starts.len(), threads, |c| {
        let room = if c == 0 { room.lock().take().unwrap_or_default() } else { Vec::new() };
        write_ops(base, new, ops, &starts[c], end(c), room)
    });
    let words = written.iter().any(|w| w.1);
    let items: Vec<Vec<Item>> = written.into_iter().map(|w| w.0).collect();
    let mut header = vec![
        Item::bits(crate::fast::APPROX_SET as u64, crate::fast::SET_BITS),
        Item::bits(crate::fast::APPROX_SET as u64, crate::fast::SET_BITS),
    ];
    let (fits, size) = fit(&items, &mut header, (cluster, words), threads);
    // In bytes, with the header and the streams flag.
    let head: u64 = header.iter().map(|i| if let Kind::Bits(_, n) = i.get() { u64::from(n) } else { 0 }).sum();
    #[allow(clippy::cast_possible_truncation)]
    let estimate = (((size >> 16) + head + 1) / 8) as usize;
    // Research: `NDT_F2SKIP=0` codes it anyway.
    #[cfg(ndelta_knobs)]
    let limit = limit.filter(|_| crate::tune::get("F2SKIP", 1) == 1);
    if limit.is_some_and(|limit| estimate >= limit) {
        return None;
    }
    let tables: Tables = fits.into_iter().map(Fit::group).collect();
    #[cfg(ndelta_research)]
    if crate::tune::get("FASTSTATS", 0) == 1 {
        stats(&items, &tables, &header);
    }
    // The streams' sizes and final states cost about 12 bytes: only for deltas large enough
    // to decode measurably faster (godot ru.po 0->4: 5-8% fewer cycles).
    let len: usize = items.iter().map(Vec::len).sum();
    let streams = streams.unwrap_or(
        crate::tune::get("STREAMS", usize::from(len >= STREAMS_MIN_ITEMS)) == 1,
    );
    header.push(Item::bits(u64::from(streams), 1));
    let mut out = Vec::with_capacity(16 + len);
    if streams {
        code_streams(&items, &tables, header, &mut out, threads);
    } else {
        let mut enc = crate::fse::Encoder::new();
        for chunk in items.iter().rev() {
            code_into(&mut enc, chunk.iter(), &tables);
        }
        code_into(&mut enc, header.iter(), &tables);
        enc.finish(&mut out);
    }
    if let Some(work) = work {
        *work = table_work(&items, &tables, out.len());
    }
    Some((out, estimate))
}

/// The tables' decoding work of `items` coded in `len` bytes with `tables`.
#[allow(clippy::disallowed_methods)] // encoder: tables of at most 2^16 symbols, a few a group
fn table_work(items: &[Vec<Item>], tables: &Tables, len: usize) -> crate::fast::TableWork {
    let mut counts: Vec<Vec<u64>> = tables.iter().map(|g| vec![0; g.of.len()]).collect();
    for item in items.iter().flat_map(|c| c.iter()) {
        if let Kind::Symbol { group, ctx, .. } = item.get()
            && let Some(n) = counts.get_mut(usize::from(group)).and_then(|row| row.get_mut(usize::from(ctx)))
        {
            *n += 1;
        }
    }
    let mut work = crate::fast::TableWork::default();
    // Contexts share tables, each built once (when the first of its contexts needs it).
    for (group, row) in tables.iter().zip(&counts) {
        let mut built = vec![false; group.tables.len()];
        for (&n, of) in row.iter().zip(&group.of) {
            if work.add_shared(n, len)
                && let Some(t) = of
            {
                built[usize::from(*t)] = true;
            }
        }
        work.fitted_built += built.iter().filter(|&&b| b).count() as u64;
    }
    work.fitted = tables.iter().map(|g| g.tables.len() as u64).sum();
    work.second = true;
    work
}

/// Codes the header and `items` (in chunks) with the sources, lengths and literals in streams
/// of their own, each on a thread of its own (of up to `threads`).
#[allow(clippy::disallowed_methods)] // encoder: the items of one stream, at most 48 bytes a byte (`crate::stream_held`), and the coded bytes, fewer
fn code_streams(items: &[Vec<Item>], tables: &Tables, mut header: Vec<Item>, out: &mut Vec<u8>, threads: usize) {
    // Sources, lengths and literals in streams of their own (each symbol's raw bits with
    // it), in front of the main one (header, runs) that gives their sizes: the decoder's
    // symbol chains then overlap instead of waiting on one bit position. A chunk starts with
    // a run's symbol.
    let mut coded = if threads > 1 { coded_in_parts(items, tables, threads) } else { coded_in_one_pass(items, tables) };
    for (_, stream) in &coded[SOURCES..] {
        crate::fast::put_number(&mut header, stream.len() as u64);
        out.extend_from_slice(stream);
    }
    let mut enc = coded.swap_remove(RUNS).0.unwrap_or_else(crate::fse::Encoder::new);
    code_into(&mut enc, header.iter(), tables);
    enc.finish(out);
}

/// The groups' streams of [`code_streams`] (the runs' as its encoder, to which the header is
/// added): each chunk's items sorted out by group, each group coded on a thread of its own.
#[allow(clippy::disallowed_methods)] // encoder: the items of one stream, at most 48 bytes a byte (`crate::stream_held`)
fn coded_in_parts(items: &[Vec<Item>], tables: &Tables, threads: usize) -> Vec<(Option<crate::fse::Encoder>, Vec<u8>)> {
    let parts: Vec<[Vec<Item>; GROUPS]> = crate::parallel(items.len(), threads, |k| {
        let mut parts: [Vec<Item>; GROUPS] = core::array::from_fn(|_| Vec::new());
        let mut last = RUNS;
        for &item in &items[k] {
            if let Kind::Symbol { group, .. } = item.get() {
                // Ranks go with the words' literal symbols.
                last = usize::from(group).min(LITERALS);
            }
            parts[last].push(item);
        }
        parts
    });
    // The main stream's runs are coded with the others, its header (which gives their sizes)
    // after.
    crate::parallel(GROUPS, threads, |g| {
        let mut enc = crate::fse::Encoder::new();
        for chunk in parts.iter().rev() {
            code_into(&mut enc, chunk[g].iter(), tables);
        }
        if g == RUNS {
            return (Some(enc), Vec::new());
        }
        let mut out = Vec::new();
        enc.finish(&mut out);
        (None, out)
    })
}

/// [`coded_in_parts`] on one thread: the items go to their groups' encoders in one pass from
/// the end, without the sorted copy of them all (a 7.6 MB text at level 1: 47 MB peak RSS, not
/// 63). A symbol's raw bits follow it, so going back they wait for it.
fn coded_in_one_pass(items: &[Vec<Item>], tables: &Tables) -> Vec<(Option<crate::fse::Encoder>, Vec<u8>)> {
    let mut encs: [crate::fse::Encoder; GROUPS] = core::array::from_fn(|_| crate::fse::Encoder::new());
    for chunk in items.iter().rev() {
        // The symbol at `k` and the raw bits up to `end` go together.
        let mut end = chunk.len();
        for k in (0..end).rev() {
            if let Kind::Symbol { group, .. } = chunk[k].get() {
                // Ranks go with the words' literal symbols.
                code_into(&mut encs[usize::from(group).min(LITERALS)], chunk[k..end].iter(), tables);
                end = k;
            }
        }
        // A chunk starts with a run's symbol; raw bits before any go with the runs.
        code_into(&mut encs[RUNS], chunk[..end].iter(), tables);
    }
    encs.into_iter()
        .enumerate()
        .map(|(g, enc)| {
            if g == RUNS {
                return (Some(enc), Vec::new());
            }
            let mut out = Vec::new();
            enc.finish(&mut out);
            (None, out)
        })
        .collect()
}

/// Codes `items` (in decoding order) as one tANS stream appended to `out`.
#[cfg(test)]
fn code_items<'i>(
    items: impl DoubleEndedIterator<Item = &'i Item>,
    tables: &Tables,
    out: &mut Vec<u8>,
) {
    let mut enc = crate::fse::Encoder::new();
    code_into(&mut enc, items, tables);
    enc.finish(out);
}

/// Codes `items` (in decoding order) with `enc`, which codes the items before them next.
fn code_into<'i>(
    enc: &mut crate::fse::Encoder,
    items: impl DoubleEndedIterator<Item = &'i Item>,
    tables: &Tables,
) {
    for item in items.rev() {
        match item.get() {
            Kind::Bits(value, count) => enc.bits(value, count),
            Kind::Symbol { group, ctx, symbol } => {
                let table = tables[usize::from(group)]
                    .table(usize::from(ctx))
                    .expect("every context in use has a table");
                enc.symbol(&table.fse, symbol);
            }
        }
    }
}

#[cfg(ndelta_research)]
fn stats(items: &[Vec<Item>], tables: &Tables, header: &[Item]) {
    let log2 = crate::fast::log2_of();
    let (mut bits, mut n, mut raw) = ([0f64; GROUPS], [0u64; GROUPS], 0f64);
    for item in items.iter().flatten() {
        match item.get() {
            Kind::Bits(_, c) => raw += f64::from(c),
            Kind::Symbol { group, ctx, symbol } => {
                let t = tables[usize::from(group)].table(usize::from(ctx)).expect("table");
                let f = t.fse.freq(usize::from(symbol)).max(1);
                bits[usize::from(group)] += f64::from(crate::fast::SCALE_BITS) - log2[usize::from(f)];
                n[usize::from(group)] += 1;
            }
        }
    }
    let head: u32 = header.iter().map(|i| if let Kind::Bits(_, c) = i.get() { c } else { 0 }).sum();
    eprintln!(
        "fast2: runs {:.1} B/{} sources {:.1}/{} lengths {:.1}/{} literals {:.1}/{} raw {:.1} tables {:.1}",
        bits[0] / 8.0, n[0], bits[1] / 8.0, n[1], bits[2] / 8.0, n[2], bits[3] / 8.0, n[3], raw / 8.0, f64::from(head) / 8.0
    );
}

/// Decoding states per group and context (no table: states that decode as invalid).
/// Research: the decoded symbols, appended to the file `NDT_SYMDUMP_OUT` names (u32 records
/// group << 28 | ctx << 16 | symbol; a stream starts with `u32::MAX`).
#[cfg(ndelta_research)]
mod dump {
    use crate::prelude::*;
    use std::cell::{Cell, RefCell};
    use std::io::Write;
    std::thread_local! {
        static RECORDS: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
        static LAST: Cell<usize> = const { Cell::new(0) };
    }
    pub(super) fn set_last(code: usize) {
        LAST.with(|l| l.set(code));
    }
    pub(super) fn last() -> usize {
        LAST.with(Cell::get)
    }
    fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("NDT_SYMDUMP_OUT").is_some())
    }
    #[allow(clippy::cast_possible_truncation)]
    pub(super) fn push(group: usize, ctx: usize, symbol: usize) {
        if on() {
            #[allow(clippy::disallowed_methods)] // research builds only: a record a piece, op or symbol traced
            RECORDS.with(|r| r.borrow_mut().push((group as u32) << 28 | (ctx as u32) << 16 | symbol as u32));
        }
    }
    pub(super) fn flush() {
        let Some(path) = std::env::var_os("NDT_SYMDUMP_OUT") else { return };
        let records = RECORDS.with(|r| core::mem::take(&mut *r.borrow_mut()));
        let mut bytes = u32::MAX.to_le_bytes().to_vec();
        bytes.extend(records.iter().flat_map(|r| r.to_le_bytes()));
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path).expect("dump file");
        f.write_all(&bytes).expect("dump written");
    }
}

type States<'t> = Vec<Vec<crate::fast::Slot<'t>>>;

/// The groups' tables, and whether the delta has dictionary words.
#[allow(clippy::disallowed_methods)] // tables read from a header: at most 2^16 entries
fn read_tables(r: &mut crate::fse::Reader<'_>) -> Result<(Tables, bool), Error> {
    let mut groups = Vec::with_capacity(WORD_GROUPS);
    let mut words = false;
    let mut g = 0;
    while g < groups_of(words) {
        let mut group = Group { tables: Vec::new(), of: Vec::with_capacity(CONTEXTS[g]) };
        let mut shared = None;
        if r.bits_cold(1) == 1 {
            let entries = crate::fast::read_gamma(r)?;
            if g == LITERALS && !words && entries == WORDS_MARK {
                words = true;
                continue;
            }
            if entries == alphabet(g, words) + 1 {
                read_clusters(r, g, words, &mut group)?;
                groups.push(group);
                g += 1;
                continue;
            }
            shared = Some(0);
            group.tables.push(crate::fast::read_compact_entries(r, alphabet(g, words), entries)?);
        }
        for _ in 0..CONTEXTS[g] {
            group.of.push(if r.bits_cold(1) == 1 {
                group.tables.push(crate::fast::read_compact_table(r, alphabet(g, words))?);
                Some(u16::try_from(group.tables.len() - 1).map_err(|_| Error::Corrupt)?)
            } else {
                shared
            });
        }
        groups.push(group);
        g += 1;
    }
    Ok((groups, words))
}

const fn groups_of(words: bool) -> usize {
    groups(words)
}

/// A clustered group's tables and context map ([`fit_clustered`]).
#[allow(clippy::disallowed_methods)] // tables read from a header: at most 2^16 entries
fn read_clusters(r: &mut crate::fse::Reader<'_>, g: usize, words: bool, group: &mut Group) -> Result<(), Error> {
    let count = crate::fast::read_gamma(r)?;
    if count > CONTEXTS[g] {
        return Err(Error::Corrupt);
    }
    for _ in 0..count {
        group.tables.push(crate::fast::read_compact_table(r, alphabet(g, words))?);
    }
    #[allow(clippy::cast_possible_truncation)]
    let mut order: Vec<u16> = (0..=count as u16).collect();
    for _ in 0..CONTEXTS[g] {
        let rank = crate::fast::read_gamma(r)? - 1;
        if rank > count {
            return Err(Error::Corrupt);
        }
        let v = order.remove(rank);
        order.insert(0, v);
        group.of.push(v.checked_sub(1));
    }
    Ok(())
}

fn states(tables: &Tables, left: u32) -> States<'_> {
    tables
        .iter()
        .map(|group| {
            (0..group.of.len()).map(|ctx| crate::fast::Slot::fitted_or_none(group.table(ctx), left)).collect()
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
    #[cfg(ndelta_research)]
    dump::set_last(code);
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
            let v = if which % 2 == 1 { d.checked_sub(gap).ok_or(Error::Corrupt)? } else { d + gap };
            if short_target_code(&recent, v) != Some(code) {
                return Err(Error::Corrupt);
            }
            Src::Target(v)
        }
        SRC_DISTANCES..SRC_CODES => {
            let rel = code - SRC_DISTANCES;
            let (group, lc) = (rel / crate::fast::LEN_CODES, rel % crate::fast::LEN_CODES);
            let value = crate::fast::len_value(lc, r.bits_long(crate::fast::extra_bits(lc)))
                .checked_add(1)
                .ok_or(Error::Corrupt)?;
            let value = usize::try_from(value).map_err(|_| Error::Corrupt)?;
            let offset = match group {
                0 => st.cursor().checked_add(value).ok_or(Error::Corrupt)?,
                1 => st.cursor().checked_sub(value).ok_or(Error::Corrupt)?,
                _ if short_target_code(&recent, value).is_some() => return Err(Error::Corrupt),
                _ => return Ok(Src::Target(value)),
            };
            // The repeat delta's position is code 5 (`source_code`).
            if Some(offset) == st.repeat_delta() {
                return Err(Error::Corrupt);
            }
            Src::Base(offset)
        }
        _ => return Err(Error::Corrupt),
    })
}

/// The code short of a distance code that [`source_code`] gives a target copy at `d`, if any:
/// 6 for the target distance, 7 to 9 for an older one, else the closest near code (the
/// smallest gap, then the lowest index). A distance or near code for a target copy is valid
/// only where this gives none, or that very near code.
#[cold]
#[inline(never)]
fn short_target_code(recent: &[usize; 4], d: usize) -> Option<usize> {
    if d == recent[0] {
        return Some(SRC_REPEAT_TARGET);
    }
    // A plain loop, not an iterator chain: a cold check, kept small.
    let mut near = None;
    for (k, &r) in recent.iter().enumerate() {
        if k > 0 && r == d {
            return Some(SRC_OLDER + k - 1);
        }
        let gap = r.abs_diff(d);
        // The smallest gap, then the lowest index (the first met).
        if r >= NEAR_MIN_DIST && (1..=NEAR_GAP).contains(&gap) && near.is_none_or(|(g, _)| gap < g) {
            near = Some((gap, SRC_NEAR + (k * 2 + usize::from(d < r)) * NEAR_GAP + gap - 1));
        }
    }
    near.map(|(_, code)| code)
}

/// Decodes a delta written by [`encode_below`], whose header `r` has read up to the tables.
pub(crate) fn decode(
    base: &[u8],
    mut r: crate::fse::Reader<'_>,
    new_len: usize,
    cursor: usize,
    out: &mut crate::codec::Buf<'_>,
) -> Result<(), Error> {
    #[cfg(ndelta_knobs)]
    crate::tune::work::add("fast2", &[("bytes", r.remaining_bytes() as u64)]);
    let (tables, words) = read_tables(&mut r)?;
    let s = states(&tables, crate::fast::build_after(r.remaining_bytes()));
    if r.bits_cold(1) == 0 {
        return decode_ops(base, One(r), s, (new_len, cursor, words), out);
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
    decode_ops(base, streams, s, (new_len, cursor, words), out)
}

/// The bitstreams of a delta's symbol groups: one for all, or one each.
trait Streams<'a> {
    fn get(&mut self, group: usize) -> &mut crate::fse::Reader<'a>;
    fn overrun(&self) -> bool;
    /// Whether every stream was read to its first bit.
    fn ended(&self) -> bool;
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
    fn ended(&self) -> bool {
        self.0.ended()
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
    fn ended(&self) -> bool {
        self.0.iter().all(crate::fse::Reader::ended)
    }
}

/// `run` bytes of literals and dictionary words, the byte before them `before`, the byte after
/// the last copy's source `m`.
fn decode_word_literals(
    lr: &mut crate::fse::Reader<'_>,
    s: &mut States<'_>,
    out: &mut crate::codec::Buf<'_>,
    (run, mut before, m): (usize, u8, Option<u8>),
) -> Result<(), Error> {
    let (start, end) = (out.len(), out.len() + run);
    while out.len() < end {
        let symbol = s[LITERALS][literal_context(out.len() - start, before, m)].symbol(lr);
        #[allow(clippy::cast_possible_truncation)]
        if symbol < 256 {
            out.push(symbol as u8);
        } else if symbol < WORD_LITERALS {
            let code = s[RANKS][0].symbol(lr);
            if code >= RANK_CODES {
                return Err(Error::Corrupt);
            }
            let rank = len_value(code, lr.bits_long(extra_bits(code)));
            let word = usize::try_from(rank).ok().and_then(crate::dict::word).ok_or(Error::Corrupt)?;
            if !crate::dict::put_form(&word, symbol - 256, out) || out.len() > end {
                return Err(Error::Corrupt);
            }
        } else {
            return Err(Error::Corrupt);
        }
        before = out[out.len() - 1];
    }
    Ok(())
}

fn decode_ops<'a>(
    base: &[u8],
    mut r: impl Streams<'a>,
    mut s: States<'_>,
    (new_len, cursor, words): (usize, usize, bool),
    out: &mut crate::codec::Buf<'_>,
) -> Result<(), Error> {
    out.clear();
    out.prepare(new_len);
    let mut st = FastState::at(cursor);
    let mut after = None;
    let mut tally = crate::tune::Tally::default();
    while out.len() < new_len {
        if r.overrun() {
            return Err(Error::Truncated);
        }
        let before = out.last().copied().unwrap_or(0);
        let run = read_length(r.get(RUNS), &mut s[RUNS][run_context(&st, before)])?;
        #[cfg(ndelta_research)]
        dump::push(RUNS, run_context(&st, before), len_code(run).0);
        let run = usize::try_from(run).map_err(|_| Error::Corrupt)?;
        if run > new_len - out.len() {
            return Err(Error::Corrupt);
        }
        if run > 0 && words {
            let m = matched(after, base, out);
            decode_word_literals(r.get(LITERALS), &mut s, out, (run, before, m))?;
            st.push_literals(run);
            tally.literals(run);
        } else if run > 0 {
            let m = matched(after, base, out);
            let mut before = before;
            let lr = r.get(LITERALS);
            for k in 0..run {
                let byte = s[LITERALS][literal_context(k, before, m)].symbol(lr);
                #[cfg(ndelta_research)]
                dump::push(LITERALS, literal_context(k, before, m), byte);
                let byte = u8::try_from(byte).map_err(|_| Error::Corrupt)?;
                out.push(byte);
                before = byte;
            }
            st.push_literals(run);
            tally.literals(run);
        }
        if out.len() == new_len {
            break;
        }
        tally.copy();
        let ctx = if run > 0 { 0 } else { 1 + st.kind() };
        let src = read_source(r.get(SOURCES), &mut s[SOURCES][ctx], &st)?;
        #[cfg(ndelta_research)]
        dump::push(SOURCES, ctx, dump::last());
        let len = read_length(r.get(LENGTHS), &mut s[LENGTHS][length_context(&st, src)])?
            .saturating_add(1);
        #[cfg(ndelta_research)]
        dump::push(LENGTHS, length_context(&st, src), len_code(len - 1).0);
        let len = usize::try_from(len).map_err(|_| Error::Corrupt)?;
        if len > new_len - out.len() {
            return Err(Error::Corrupt);
        }
        let at = out.len();
        crate::codec::copy_from(out, base, st.base_offset(src), src, len)?;
        after = after_copy(&st, src, at, len);
        st.apply(src, len);
    }
    if r.overrun() {
        return Err(Error::Truncated);
    }
    // Every stream read to its first bit (fse::Reader::ended).
    if !r.ended() {
        return Err(Error::Corrupt);
    }
    tally.report("fast2", out.len(), 0);
    #[cfg(ndelta_research)]
    dump::flush();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The items `write_ops` writes for `ops` from `base`, after `edit`, coded as `encode_in`
    /// codes them in one stream.
    fn coded_with(base: &[u8], new: &[u8], ops: &[(Option<Src>, usize)], edit: impl FnOnce(&mut Vec<Item>)) -> Vec<u8> {
        let (mut items, words) = write_ops(base, new, ops, &Start::at(0), ops.len(), Vec::new());
        edit(&mut items);
        let items = vec![items];
        let set = Item::bits(crate::fast::APPROX_SET as u64, crate::fast::SET_BITS);
        let mut header = vec![set, set];
        let (fits, _) = fit(&items, &mut header, (false, words), 1);
        let tables: Tables = fits.into_iter().map(Fit::group).collect();
        header.push(Item::bits(0, 1));
        let mut enc = crate::fse::Encoder::new();
        code_into(&mut enc, items[0].iter(), &tables);
        code_into(&mut enc, header.iter(), &tables);
        let mut out = Vec::new();
        enc.finish(&mut out);
        out
    }

    /// The `n`th source symbol of `items`: where it is, its context and code, and how many raw
    /// bits items follow it.
    fn nth_source(items: &[Item], n: usize) -> (usize, u16, usize, usize) {
        let (k, ctx, code) = items
            .iter()
            .enumerate()
            .filter_map(|(k, i)| match i.get() {
                Kind::Symbol { group, ctx, symbol } if usize::from(group) == SOURCES => Some((k, ctx, usize::from(symbol))),
                _ => None,
            })
            .nth(n)
            .unwrap_or_else(|| panic!("no such source"));
        let bits = items[k + 1..].iter().take_while(|i| matches!(i.get(), Kind::Bits(..))).count();
        (k, ctx, code, bits)
    }

    /// A target copy's source code `code` (raw bits none) or its distance code for `dist`.
    #[allow(clippy::cast_possible_truncation)]
    fn source(ctx: u16, code: Option<usize>, kind: usize, v: u64) -> Vec<Item> {
        if let Some(code) = code {
            return vec![Item::symbol(SOURCES as u8, ctx, code as u16)];
        }
        let (code, extra) = crate::fast::len_code(v);
        let mut items = vec![Item::symbol(SOURCES as u8, ctx, (SRC_DISTANCES + kind * crate::fast::LEN_CODES + code) as u16)];
        bits(&mut items, v, extra);
        items
    }

    /// Asserts that `ops` from `base` decode as written, and that source `n` replaced by
    /// `replace` (given its context) does not; returns the source's code as written.
    fn refuses(base: &[u8], ops: &[(Option<Src>, usize)], n: usize, replace: impl Fn(u16) -> Vec<Item>) -> usize {
        let new = rebuilt(base, ops);
        let canonical = coded_with(base, &new, ops, |_| {});
        assert_eq!(Some(canonical.clone()), encode_in(base, &new, ops, (0, false), (Some(false), Vec::new(), None), None, 1).map(|c| c.0));
        assert_eq!(crate::fast::decode(base, &canonical, new.len(), 0).ok(), Some(new.clone()));
        let mut written = 0;
        let alias = coded_with(base, &new, ops, |items| {
            let (k, ctx, code, bits) = nth_source(items, n);
            written = code;
            items.splice(k..=k + bits, replace(ctx));
        });
        assert_ne!(alias, canonical);
        assert_eq!(crate::fast::decode(base, &alias, new.len(), 0), Err(Error::Corrupt));
        written
    }

    /// The output of `ops` (literals `L` bytes of noise) from `base`.
    fn rebuilt(base: &[u8], ops: &[(Option<Src>, usize)]) -> Vec<u8> {
        let (mut out, mut st, mut x) = (Vec::new(), State::at(0), 0x9e37_79b9_7f4a_7c15u64);
        for &(src, len) in ops {
            match src {
                None => {
                    for _ in 0..len {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        out.push((x >> 56) as u8);
                    }
                    st.push_literals(len);
                }
                Some(Src::Target(d)) => {
                    (0..len).for_each(|_| out.push(out[out.len() - d]));
                    st.apply(Src::Target(d), len);
                }
                Some(src) => {
                    let o = st.base_offset(src).unwrap_or_else(|| panic!("a base copy"));
                    out.extend_from_slice(&base[o..o + len]);
                    st.apply(src, len);
                }
            }
        }
        out
    }

    /// Target distances coded in a later form than the first that codes them: a distance code
    /// for the target distance or for one a near code gives, a near code that is not the closest
    /// (a tie goes to the lowest index) or from a recent distance below 1024. Never written by
    /// the encoder: `source_code` takes 6, 7 to 9, the closest near code, a distance code, in
    /// that order. Clean-room/REVIEW5 row 13.
    #[test]
    fn target_distances_take_the_first_code() {
        let t = |d| Some(Src::Target(d));
        let near = |k: usize, below: bool, gap: usize| Some(SRC_NEAR + (k * 2 + usize::from(below)) * NEAR_GAP + gap - 1);
        // Code 6 as a distance code.
        let written = refuses(b"", &[(None, 3), (t(3), 3), (None, 1), (t(3), 3)], 1, |ctx| source(ctx, None, 2, 2));
        assert_eq!(written, SRC_REPEAT_TARGET);
        // An older distance as a distance code.
        let ops = [(None, 3), (t(3), 3), (None, 1), (t(4), 4), (None, 1), (t(3), 3)];
        assert_eq!(refuses(b"", &ops, 2, |ctx| source(ctx, None, 2, 2)), SRC_OLDER);
        // Near (0, above, 2) as a distance code.
        let ops = [(None, 1100), (t(1050), 8), (None, 1), (t(1052), 8)];
        assert_eq!(Some(refuses(b"", &ops, 1, |ctx| source(ctx, None, 2, 1051))), near(0, false, 2));
        // Recents [1056, 1050]: 1053 is 3 from both; the lower index is the code.
        let ops = [(None, 1100), (t(1050), 8), (None, 1), (t(1056), 8), (None, 1), (t(1053), 8)];
        assert_eq!(Some(refuses(b"", &ops, 2, |ctx| source(ctx, near(1, false, 3), 0, 0))), near(0, true, 3));
        // A near code from 1000, below 1024.
        let ops = [(None, 1100), (t(1000), 8), (None, 1), (t(1002), 8)];
        assert!(refuses(b"", &ops, 1, |ctx| source(ctx, near(0, false, 2), 0, 0)) >= SRC_DISTANCES);
    }

    /// A base copy from the repeat delta's position by a distance code. Never written by the
    /// encoder: `source_code` codes it 5. Clean-room/REVIEW5 row 14.
    #[test]
    fn repeat_delta_positions_take_code_5() {
        let base: Vec<u8> = (0..100).collect();
        let ops = [(Some(Src::Base(10)), 4), (None, 1), (Some(Src::Base(24)), 4)];
        let mut st = State::at(0);
        st.apply(Src::Base(10), 4);
        st.push_literals(1);
        assert_eq!(st.repeat_delta(), Some(24));
        let v = (24 - st.reps[0] - 1) as u64;
        assert_eq!(refuses(&base, &ops, 1, |ctx| source(ctx, None, 0, v)), SRC_REPEAT_DELTA);
    }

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
            let delta = encode_in(&base, &new, &ops, (0, true), (Some(streams), Vec::new(), None), None, 1).expect("no limit").0;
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

    /// Literal contexts in four families of distributions are clustered, and the header gives
    /// every context its table back.
    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn chunks_on_threads_code_the_same() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: usize| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as usize
        };
        let base: Vec<u8> = (0..200_000).map(|i| b"0123456789,abc\n"[i * 7 % 15]).collect();
        let (mut new, mut ops) = (Vec::new(), Vec::new());
        while new.len() < 1_500_000 {
            let run = next(24);
            new.extend((0..run).map(|_| b"abcdefgh ,\n0123"[next(15)]));
            if run > 0 {
                ops.push((None, run));
            }
            let len = 1 + next(40);
            if next(2) == 0 || new.len() < 6000 {
                let o = next(base.len() - len);
                new.extend_from_slice(&base[o..o + len]);
                ops.push((Some(Src::Base(o)), len));
            } else {
                let d = 1 + next(5000);
                let start = new.len() - d;
                for k in 0..len {
                    new.push(new[start + k]);
                }
                ops.push((Some(Src::Target(d)), len));
            }
        }
        assert_eq!(crate::fast::chunk_starts(new.len(), &ops, 0, 4).len(), 4);
        for streams in [false, true] {
            let one = encode_in(&base, &new, &ops, (0, true), (Some(streams), Vec::new(), None), None, 1);
            assert_eq!(one, encode_in(&base, &new, &ops, (0, true), (Some(streams), Vec::new(), None), None, 4));
        }
        let one = crate::fast::encode_smaller(&base, &new, &ops, 0, true, 1);
        assert_eq!(one, crate::fast::encode_smaller(&base, &new, &ops, 0, true, 8));
        assert_eq!(crate::fast::decode(&base, &one.0, new.len(), 0), Ok(new));
    }

    #[test]
    #[allow(clippy::cast_possible_truncation)]
    fn clustered_tables_come_back() {
        let mut items = Vec::new();
        for ctx in 0..160usize {
            let family = ctx % 4;
            for symbol in 0..256usize {
                let weight = (symbol * (family + 3)) % 17 + usize::from(symbol % (family + 2) == 0) * 20;
                for _ in 0..weight * (1 + ctx % 3) {
                    items.push(Item::symbol(LITERALS as u8, ctx as u16, symbol as u16));
                }
            }
        }
        let rows: Vec<Vec<u32>> = (0..CONTEXTS[LITERALS])
            .map(|ctx| {
                let mut row = vec![0u32; 256];
                for item in &items {
                    if let Kind::Symbol { ctx: c, symbol, .. } = item.get()
                        && usize::from(c) == ctx
                    {
                        row[usize::from(symbol)] += 1;
                    }
                }
                row
            })
            .collect();
        let sums: Vec<u32> = rows.iter().map(|row| row.iter().sum()).collect();
        let clustered = fit_clustered(&rows, &sums, 256).expect("clusters");
        assert!(clustered.bits(&rows) < fit_plain(&rows, &sums, 256).bits(&rows));
        assert!(clustered.freqs.len() <= 8, "{} tables", clustered.freqs.len());
        let mut header = Vec::new();
        let tables: Tables = fit(&[items], &mut header, (true, false), 1).0.into_iter().map(Fit::group).collect();
        let mut out = Vec::new();
        code_items(header.iter(), &tables, &mut out);
        let mut r = crate::fse::Reader::new(&out).expect("a stream");
        let back = read_tables(&mut r).expect("tables").0;
        for (a, b) in tables.iter().zip(&back) {
            assert_eq!(a.of, b.of);
            assert_eq!(a.tables.len(), b.tables.len());
        }
        assert!(tables[LITERALS].tables.len() <= 8);
    }
}
