//! Parsed operations after the parse: the memo of parses, the canonical form, merged
//! diagonals and copies extended forward.

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// `chosen`, or the fast layout's coding of `word_ops` (`ops` with their dictionary words) where
/// smaller ([`Config::fast_trial`]).
pub(super) fn fast_if_smaller((base, new): (&[u8], &[u8]), ops: &[(Option<Src>, usize)], word_ops: &[(Option<Src>, usize)], cursor: usize, chosen: Chosen) -> Coded {
    let (fast, tables) = crate::fast::encode_smaller(base, new, word_ops, cursor, true, 1);
    if fast.len() >= chosen.0.0.len() {
        return timed(chosen);
    }
    let work = Work { tables, ..Work::of(ops, base.len(), new.len()).with_layout(CostLayout::Fast) };
    let time = work.segment_cost(fast.len());
    ((fast, Layout::Fast), Some(Timed { time, without: None }))
}

/// Adaptive codings up to this size are also tried in the fast layout where the level asks for
/// it ([`Config::fast_trial`]). Its static tables cost nothing to learn: level 4's parse coded
/// so was smaller on 1,098 of 5,650 tuning pairs (fair12-14, histories), deltas under 100 bytes
/// 3.5% smaller in total, and none larger; all but 8 of those deltas were under 1 KiB, and the
/// 8 large ones (segments) saved 0.009% of their size.
pub(super) const FAST_TRIAL_MAX: usize = 1 << 10;

/// Longest stretch between two copies on one base diagonal that [`merge_diagonals`] always
/// bridges.
const MERGE_GAP: usize = 32;

/// Longest stretch it bridges when at least half of the bytes along the diagonal match.
const MERGE_SIMILAR_GAP: usize = 1 << 16;

/// Percent of a stretch that must match along the diagonal for [`merge_diagonals`] to bridge
/// it beyond `MERGE_GAP`: in binary data, and in text.
pub(super) const MERGE_SIMILAR: usize = 70;
pub(super) const TEXT_MERGE_SIMILAR: usize = 90;

/// Base copies back [`merge_diagonals`] looks for one on the same diagonal.
pub(super) const MERGE_RECENT: usize = 4;

/// The same for the cluster variants: an archive member's header may be built from several
/// copies from elsewhere before the member's content returns to the diagonal.
pub(super) const MERGE_RECENT_RECORDS: usize = 32;

/// Merges that make [`merge_diagonals`] worth trying as a separate candidate.
pub(super) const MIN_JOINS: usize = 8;

/// The fastest level does not look for approximate copies in deltas with fewer operations.
pub(super) const QUICK_MIN_OPS: usize = 1024;

/// Approximate copies are tried only if chaining along diagonals removes at least one
/// operation in this many; at the fastest level, in `QUICK_CHAINED_SHARE`.
pub(super) const CHAINED_SHARE: usize = 16;
pub(super) const QUICK_CHAINED_SHARE: usize = 12;

/// How far [`extend_forward`] looks past the best extension found so far.
const EXTEND_SLACK: i64 = 512;

pub(crate) type Ops = Vec<(Option<Src>, usize)>;

/// The parses of one encode, kept for the other bodies of its level chain that parse alike:
/// level 5 codes level 4's body ([`Config::single`]) from its own parse where that is the
/// same parse. A parse depends on the settings [`ParseKey`] holds and on the shared indexes,
/// which those settings and the data determine, so a body finds only what it would parse
/// itself (exact). At most [`PARSE_MEMO_BYTES`] of operations are kept, each until a body
/// finds it: it is moved out then, not copied (a body that parses it again parses it itself).
pub(crate) struct ParseMemo(crate::sync::Lock<(usize, Vec<MemoEntry>)>);

type MemoEntry = (ParseKey, Ops, (bool, bool), Option<Vec<u8>>);

/// A parse a [`ParseMemo`] gives back: operations, the parse's (inexact, followed) flags, and its
/// inline coding.
type Remembered = (Ops, (bool, bool), Option<Vec<u8>>);

/// Operations a [`ParseMemo`] keeps at most (bytes).
const PARSE_MEMO_BYTES: usize = 64 << 20;

/// What a parse depends on: the settings of [`Shared::config_for`] without the three that no
/// parse reads (the decoding-time cap, the fast trial, and mixed literals, which enter only
/// through [`Shared::parses_mixed`] and the greedy setting of random data, both held), whether
/// it may give up early, and the segment.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ParseKey {
    cfg: Config,
    mixed: bool,
    abandons: bool,
    span: (usize, usize, usize),
}

impl ParseKey {
    pub(super) fn of(shared: &Shared<'_>, cfg: Config, new: &[u8], start: usize, cursor: usize) -> Self {
        Self {
            cfg: Config { slowdown_cap: 0, fast_trial: false, mixed_literals: false, ..cfg },
            mixed: shared.parses_mixed(cfg, new),
            abandons: shared.abandon.is_some(),
            span: (start, cursor, new.len()),
        }
    }
}

impl ParseMemo {
    pub(crate) const fn new() -> Self {
        Self(crate::sync::Lock::new((0, Vec::new())))
    }

    pub(super) fn find(&self, key: &ParseKey) -> Option<Remembered> {
        let mut kept = self.0.lock();
        let at = kept.1.iter().position(|e| e.0 == *key)?;
        let (_, ops, flags, inline) = kept.1.swap_remove(at);
        kept.0 -= memo_bytes(&ops, inline.as_ref());
        Some((ops, flags, inline))
    }

    #[allow(clippy::disallowed_methods)] // at most `PARSE_MEMO_BYTES` of operations kept
    pub(super) fn keep(&self, key: &ParseKey, (ops, cfg, inline): &(Ops, Config, Option<Vec<u8>>)) {
        let bytes = memo_bytes(ops, inline.as_ref());
        let mut kept = self.0.lock();
        if kept.0 + bytes <= PARSE_MEMO_BYTES && !kept.1.iter().any(|e| e.0 == *key) {
            kept.0 += bytes;
            kept.1.push((*key, ops.clone(), (cfg.approx_parse, cfg.approx_copies), inline.clone()));
        }
    }
}

/// The bytes a [`ParseMemo`] counts for a parse's operations and inline coding.
fn memo_bytes(ops: &Ops, inline: Option<&Vec<u8>>) -> usize {
    ops.len() * size_of::<(Option<Src>, usize)>() + inline.map_or(0, Vec::len)
}

/// The two codings of windows parsed separately.
pub(crate) struct Windows {
    /// All operations as one stream.
    pub(crate) joined: (Vec<u8>, Layout),
    /// Each window's operations as an independent segment.
    pub(crate) segments: Vec<(Vec<u8>, Layout)>,
    /// Their modelled decoding times where the level prices joining ([`Shared::join_weights`]).
    pub(crate) times: (Option<u64>, Option<u64>),
}

/// The coding of one or more consecutive segments: body, layout, the cursor it starts from
/// and how many segments it covers.
pub(crate) type Part = (Vec<u8>, Layout, usize, usize);

/// Codings of segments, the shift by which the segments are larger than asked, and their
/// modelled decoding time where the level prices decoding time.
pub(crate) type Segments = (Vec<Part>, u32, Option<u64>);

/// A segment's parse: its operations, the settings used, and their inline coding if the
/// parser made it (taken by the first coding of them).
pub(crate) type Parsed = (Ops, Config, crate::sync::Lock<Option<Vec<u8>>>);

/// `ops` with every base source as an absolute `Src::Base` offset.
pub(super) fn absolute_ops(ops: &[(Option<Src>, usize)], cursor: usize) -> Ops {
    let mut st = State::at(cursor);
    ops.iter()
        .map(|&(src, len)| match src {
            None => {
                st.push_literals(len);
                (None, len)
            }
            Some(src) => {
                let abs = st.base_offset(src).map_or(src, Src::Base);
                st.apply(src, len);
                (Some(abs), len)
            }
        })
        .collect()
}

/// Absolute operations with every base copy that differs from the base split into its
/// matching stretches of at least `MIN_BASE_COPY` bytes and literals between them.
#[allow(clippy::disallowed_methods)] // encoder: operations of one stream, at most one a byte (`crate::stream_held`)
pub(super) fn exact_runs(base: &[u8], new: &[u8], absolute: &[(Option<Src>, usize)]) -> Ops {
    let mut out: Ops = Vec::with_capacity(absolute.len());
    let mut o = 0;
    for &(src, len) in absolute {
        let Some(Src::Base(q)) = src else {
            out.push((src, len));
            o += len;
            continue;
        };
        let (from, to) = (&base[q..q + len], &new[o..o + len]);
        let mut k = 0;
        while k < len {
            let run = match_len(&from[k..], &to[k..]);
            if run >= MIN_BASE_COPY {
                out.push((Some(Src::Base(q + k)), run));
                k += run;
            } else {
                let start = k;
                k += run.max(1);
                while k < len && match_len(&from[k..], &to[k..]) < MIN_BASE_COPY {
                    k += 1;
                }
                out.push((None, k - start));
            }
        }
        o += len;
    }
    out
}

/// Absolute operations back in their cheapest form, with adjacent literal runs joined.
#[allow(clippy::disallowed_methods)] // encoder: operations of one stream, at most one a byte (`crate::stream_held`)
pub(super) fn canonical_ops(absolute: &[(Option<Src>, usize)], cursor: usize) -> Ops {
    let mut st = State::at(cursor);
    let mut out: Ops = Vec::with_capacity(absolute.len());
    for &(src, len) in absolute {
        push_canonical(&mut st, &mut out, src, len);
    }
    out
}

/// [`canonical_ops`] of absolute operations it is given, in their own memory: each makes at
/// most one, so the list is rewritten from its front (a stored zip's level 3 encode held the
/// absolute and the canonical list of its 160 MB of operations at once).
pub(super) fn canonical_owned(mut ops: Ops, cursor: usize) -> Ops {
    #[cfg(debug_assertions)]
    let want = canonical_ops(&ops, cursor);
    let mut st = State::at(cursor);
    let mut kept = 0;
    for k in 0..ops.len() {
        let (src, len) = ops[k];
        // As `push_canonical`, into the list's front.
        let src = src.map(|src| st.canonical(src)).filter(|&src| len >= st.min_len(src));
        match src {
            None => {
                st.push_literals(len);
                if kept > 0 && ops[kept - 1].0.is_none() {
                    ops[kept - 1].1 += len;
                    continue;
                }
            }
            Some(src) => st.apply(src, len),
        }
        ops[kept] = (src, len);
        kept += 1;
    }
    ops.truncate(kept);
    #[cfg(debug_assertions)]
    debug_assert!(ops == want, "canonical_owned differs from canonical_ops");
    ops
}

/// [`canonical_ops`] of the absolute operations of consecutive windows, without that list of
/// absolute operations between, as large as this one (a quarter of a joined group's memory in
/// heavily changed executables at level 1).
#[allow(clippy::disallowed_methods)] // encoder: operations of one stream, at most one a byte (`crate::stream_held`)
pub(super) fn joined_ops(windows: &[Window<'_>], cursor: usize) -> Ops {
    let mut st = State::at(cursor);
    let mut out: Ops = Vec::with_capacity(windows.iter().map(|w| w.0.len()).sum());
    for &(ops, at) in windows {
        let mut from = State::at(at);
        for &(src, len) in ops {
            let Some(src) = src else {
                from.push_literals(len);
                push_canonical(&mut st, &mut out, None, len);
                continue;
            };
            let abs = from.base_offset(src).map_or(src, Src::Base);
            from.apply(src, len);
            push_canonical(&mut st, &mut out, Some(abs), len);
        }
    }
    out
}

/// A window's operations and the cursor they start from.
type Window<'o> = (&'o [(Option<Src>, usize)], usize);

/// Appends the absolute operation `(src, len)` to `out` in its cheapest form after the state
/// `st`.
#[inline]
#[allow(clippy::disallowed_methods)] // encoder: operations of one stream, at most one a byte (`crate::stream_held`)
fn push_canonical(st: &mut State, out: &mut Ops, src: Option<Src>, len: usize) {
    let src = src.map(|src| st.canonical(src));
    // A short repeat may have lost its repeat slot; it cannot be coded as a distance.
    let src = src.filter(|&src| len >= st.min_len(src));
    match src {
        None => {
            st.push_literals(len);
            match out.last_mut() {
                Some((None, run)) => *run += len,
                _ => out.push((None, len)),
            }
        }
        Some(src) => {
            st.apply(src, len);
            out.push((Some(src), len));
        }
    }
}

/// bsdiff's approximate copies in this format: where two base copies lie on one diagonal
/// with a few bytes between them (or more, if at least half of them match the base), the
/// operations between become literals, which the separated layout codes as differences
/// from the base. With `chain`, the copies and everything between them become one
/// approximate copy instead. Works on absolute operations; returns `None` when too few
/// stretches merge to matter.
#[allow(clippy::disallowed_methods)] // encoder: operations of one stream, at most one a byte (`crate::stream_held`)
pub(super) fn merge_diagonals(
    base: &[u8],
    new: &[u8],
    absolute: &[(Option<Src>, usize)],
    chain: bool,
    min_joins: usize,
    depth: usize,
    similar: usize,
) -> Option<Ops> {
    let mut merged: Ops = Vec::with_capacity(absolute.len());
    let mut joins = 0;
    // Output and base end of the last few base copies (extended over chained copies), their
    // indices in `merged`, and where their literals start.
    let mut recent: Vec<(usize, usize, usize, usize)> = Vec::with_capacity(depth + 1);
    let mut o = 0;
    for &(src, len) in absolute {
        if let Some(Src::Base(offset)) = src {
            let on_diagonal = recent.iter().rev().copied().find(|&(o_end, b_end, _, _)| {
                let gap = o - o_end;
                gap > 0
                    && offset.checked_sub(b_end) == Some(gap)
                    && (gap <= MERGE_GAP
                        || (chain
                            && gap <= MERGE_SIMILAR_GAP
                            && similar_enough(&new[o_end..o], &base[b_end..offset], similar)))
            });
            if let Some((_, _, at, copy_end)) = on_diagonal
                && (chain || merged[at + 1..].iter().any(|op| op.0.is_some()))
            {
                merged.truncate(at + 1);
                recent.retain(|r| r.2 <= at);
                joins += 1;
                if chain {
                    merged[at].1 += o + len - copy_end;
                    if let Some(r) = recent.last_mut() {
                        *r = (o + len, offset + len, at, o + len);
                    }
                    o += len;
                    continue;
                }
                merged.push((None, o - copy_end));
            }
            merged.push((src, len));
            if recent.len() == depth {
                recent.remove(0);
            }
            recent.push((o + len, offset + len, merged.len() - 1, o + len));
        } else {
            merged.push((src, len));
        }
        o += len;
    }
    (joins >= min_joins).then_some(merged)
}

/// How many bytes of `a` differ from those of `b` at the same place (equal lengths), eight
/// at a time.
pub(super) fn differing_bytes(a: &[u8], b: &[u8]) -> usize {
    const LOW: u64 = 0x7f7f_7f7f_7f7f_7f7f;
    let (wa, ra) = a.as_chunks::<8>();
    let (wb, rb) = b.as_chunks::<8>();
    let mut changed = 0;
    for (x, y) in wa.iter().zip(wb) {
        let d = u64::from_le_bytes(*x) ^ u64::from_le_bytes(*y);
        changed += ((((d & LOW) + LOW) | d) & !LOW).count_ones() as usize;
    }
    changed + ra.iter().zip(rb).filter(|(x, y)| x != y).count()
}

/// Whether at least `similar` percent of the bytes of `a` and `b` (equal lengths) are the
/// same, compared in blocks that stop early once too many differ.
fn similar_enough(a: &[u8], b: &[u8], similar: usize) -> bool {
    const BLOCK: usize = 256;
    let allowed = a.len() * (100 - similar) / 100;
    let mut changed = 0;
    for (x, y) in a.chunks(BLOCK).zip(b.chunks(BLOCK)) {
        changed += differing_bytes(x, y);
        if changed > allowed {
            return false;
        }
    }
    true
}

/// bsdiff's forward extension: each base copy grows along its diagonal to the length that
/// maximizes `2 * matching bytes - length`, taking over (and trimming) the operations it
/// covers. Works on absolute operations.
#[allow(clippy::disallowed_methods)] // encoder: operations of one stream, at most one a byte (`crate::stream_held`)
pub(super) fn extend_forward(base: &[u8], new: &[u8], ops: &[(Option<Src>, usize)]) -> Ops {
    let mut out: Ops = Vec::with_capacity(ops.len());
    let mut pending: alloc::collections::VecDeque<(Option<Src>, usize)> =
        ops.iter().copied().collect();
    let mut o = 0;
    while let Some((src, len)) = pending.pop_front() {
        out.push((src, len));
        o += len;
        let Some(Src::Base(offset)) = src else {
            continue;
        };
        let mut b_end = offset + len;
        loop {
            // Absorb following copies that continue the diagonal exactly.
            while let Some(&(Some(Src::Base(next)), next_len)) = pending.front()
                && next == b_end
            {
                pending.pop_front();
                if let Some(last) = out.last_mut() {
                    last.1 += next_len;
                }
                o += next_len;
                b_end += next_len;
            }
            let best_len = best_extension(&new[o..], &base[b_end..]);
            if best_len == 0 {
                break;
            }
            if let Some(last) = out.last_mut() {
                last.1 += best_len;
            }
            o += best_len;
            b_end += best_len;
            let mut covered = best_len;
            while covered > 0 {
                let Some((next_src, next_len)) = pending.pop_front() else {
                    break;
                };
                if next_len <= covered {
                    covered -= next_len;
                    continue;
                }
                let rest = next_len - covered;
                let trimmed = match next_src {
                    Some(Src::Base(at)) if rest >= MIN_BASE_COPY => Some(Src::Base(at + covered)),
                    Some(Src::Target(d)) if rest >= MIN_TARGET_COPY => Some(Src::Target(d)),
                    _ => None,
                };
                pending.push_front((trimmed, rest));
                covered = 0;
            }
            if !matches!(pending.front(), Some(&(Some(Src::Base(next)), _)) if next == b_end) {
                break;
            }
        }
    }
    out
}

/// The length up to which `new` matching `base` maximizes `2 * matching bytes - length`,
/// looking at most `EXTEND_SLACK` past the best so far.
fn best_extension(new: &[u8], base: &[u8]) -> usize {
    let limit = new.len().min(base.len());
    let (mut score, mut best, mut best_len) = (0i64, 0i64, 0usize);
    let mut k = 0;
    while k < limit {
        if k + 8 <= limit {
            let a: [u8; 8] = new[k..k + 8].try_into().unwrap_or_default();
            let b: [u8; 8] = base[k..k + 8].try_into().unwrap_or_default();
            // Equal words only raise the score, so only their end can be a new best.
            if a == b {
                score += 8;
                if score > best {
                    best = score;
                    best_len = k + 8;
                }
                k += 8;
                continue;
            }
            // Away from the cutoff no byte of the word can stop the search, and a new best
            // within it is where its running score first peaks: a table gives both.
            if score - 8 >= best - EXTEND_SLACK {
                let mut same = 0usize;
                for j in 0..8 {
                    same |= usize::from(a[j] == b[j]) << j;
                }
                let (total, peak, at) = EXTEND_STEPS[same];
                if score + i64::from(peak) > best {
                    best = score + i64::from(peak);
                    best_len = k + usize::from(at);
                }
                score += i64::from(total);
                if score < best - EXTEND_SLACK {
                    break;
                }
                k += 8;
                continue;
            }
        }
        score += if new[k] == base[k] { 1 } else { -1 };
        if score > best {
            best = score;
            best_len = k + 1;
        } else if score < best - EXTEND_SLACK {
            break;
        }
        k += 1;
    }
    best_len
}

/// For each set of equal bytes in a word (bit j: byte j equal), the score change over the
/// word (+1 per equal byte, -1 per other), its highest running value, and the first length
/// reaching that.
const EXTEND_STEPS: [(i8, i8, u8); 256] = {
    let mut table = [(0i8, 0i8, 0u8); 256];
    let mut mask = 0;
    while mask < 256 {
        let (mut score, mut peak, mut at) = (0i8, i8::MIN, 0u8);
        let mut j = 0u8;
        while j < 8 {
            score += if mask >> j & 1 == 1 { 1 } else { -1 };
            if score > peak {
                peak = score;
                at = j + 1;
            }
            j += 1;
        }
        table[mask] = (score, peak, at);
        mask += 1;
    }
    table
};
