//! Approximate copies: base bytes plus sparse byte differences, as in bsdiff, for recompiled
//! code where many addresses move by the same amount.
//!
//! Each base copy first says whether it is exact. Otherwise every byte carries a flag,
//! "changed", whose context is the base byte before it (in the look-ahead variant, the high
//! halves of the base bytes before and after), whether the previous byte changed, and
//! whether the distance since the last change repeats one of the previous two gaps (fields
//! at a fixed stride in tables and instruction streams). A changed byte then codes its
//! difference from the base byte: inside a field in the context of the previous difference
//! and its carry, so a pointer moved by a constant costs almost nothing past its first byte;
//! at the start of a field in the context of the last field's first difference. All of it
//! uses finely adapting probabilities ([`FineProb`]), since most flags are near-certain.
//! A field may instead name a recent difference of a whole 32-bit word: every absolute
//! pointer into code that moved changes by the same amount. Relative calls change by their
//! target's shift minus their own, and their own is the copy's diagonal, so a second list
//! keeps target shifts: calls into a moved function match from any caller. A reference then
//! costs a few bits instead of a byte or two (after Zucchini's reference deltas, without
//! parsing the code). Better still, the targets in one page of the base mostly moved
//! together: maps from a word's target page to the last shift seen for it (relative
//! references) or to the last difference of a pointer into it (absolute ones) predict most
//! words outright. The encoder names a word only where that is cheaper.
//!
//! The cluster variant is for records of a fixed layout that change in the same places,
//! such as the headers of an archive's members (name, modification time, checksum). A change
//! opens a cluster of 256 bytes (a tar header's changes span about 160); inside it each
//! byte's flag also knows which of the last four clusters changed the byte at the same offset,
//! and a changed byte first says whether it repeats the previous cluster's difference there.
//! Outside a cluster, the distance to the next change is coded as a number instead of a flag
//! per byte, so unchanged stretches cost neither bits nor decoding time. Usually it needs no
//! number: the next record starts where the base next holds the bytes around the last
//! cluster's first change (in a tar, the next header), and one bit says so.

use crate::prelude::*;

use crate::Error;
use crate::model::NumCoder;
use crate::rc::{Decoder, Encoder, FineProb, Prob, fine_price};

const PERIODS: usize = 4;
const PLAIN_CONTEXTS: usize = 256 * 2 * PERIODS;
const FLAG_CONTEXTS: usize = PLAIN_CONTEXTS * 2;
/// Within a cluster, whether the previous cluster changed the byte at the same offset.
const CLUSTER_STATES: usize = 16;
/// Changes further apart than this start a new cluster; clusters span at most this many
/// bytes.
const CLUSTER_SPAN: usize = 256;
/// How far ahead the base is searched for the next record like the last cluster's.
const RECORD_SEARCH: usize = 64 << 10;
/// Base bytes before and after a cluster's first change that identify its record.
const KEY_SIDE: usize = 4;
/// The search for the next record scans this far; past it, where searches keep missing
/// (records that do not repeat their keys), it may use a [`KeyIndex`] of the window.
const RECORD_SCAN: usize = 1 << 10;
/// Instructions (in sixteenths) of a scanned byte, a stop at the searched byte and a position
/// linked in the index, measured.
const SCAN_BYTE: u64 = 7;
const SCAN_STOP: u64 = 960;
const LINK: u64 = 288;
const KEY_BITS: u32 = 15;
/// The index links this many positions at a time, so that a near match costs little.
const LINK_STEP: usize = 1 << 10;
const NONE: u32 = u32::MAX;
/// Difference contexts: previous difference and carry inside a field, then the start of a
/// field.
const DIFF_CONTEXTS: usize = 512 + 256;
/// Recent 32-bit differences, most recent first: references into code that moved by the
/// same amount change by the same amount.
const WORD_BITS: u32 = 7;
const WORDS: usize = 1 << WORD_BITS;
const WORD: usize = 4;
/// Base pages whose references move together.
const PAGE_BITS: u32 = 12;
/// Slots of the hash table of absolute pointer targets.
const ABS_BITS: u32 = 12;
/// Corrections of a map's prediction are below this in magnitude.
const CORRECTION_BITS: u32 = 16;

/// How a field names its 32-bit difference.
#[derive(Clone, Copy)]
enum Named {
    /// Predicted from the page of the word's target: relative (a call's target) or absolute,
    /// and what to add to the prediction (32-bit wrapping, below `CORRECTION` either way).
    Mapped(bool, u32),
    /// An entry of a recent-difference list: its index, and whether it is a target shift.
    Listed(usize, bool),
}

#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct Approx {
    /// Whether flags look at the base byte after as well as the one before.
    ahead: bool,
    exact: [Prob; 2],
    changed: Vec<FineProb>,
    diff: Vec<[FineProb; 256]>,
    last_exact: bool,
    /// Output positions of the last three changed bytes, newest first.
    changes: [usize; 3],
    prev_changed: bool,
    prev_diff: u8,
    /// Difference of the first changed byte of the last changed field.
    lead_diff: u8,
    /// Whether changes are also predicted from the previous cluster of changes.
    clusters: bool,
    /// Output position of the first change of the current cluster.
    cluster_start: usize,
    /// Differences at each offset of the current and the previous cluster (0: unchanged).
    cluster: [u8; CLUSTER_SPAN],
    prev_cluster: [u8; CLUSTER_SPAN],
    /// Per offset, whether each of the three clusters before the previous one changed it.
    history: [u8; CLUSTER_SPAN],
    /// Whether a change repeats the previous cluster's difference, after a change or not.
    same: [FineProb; 2],
    /// Distances from the end of a cluster's span to the next change.
    gaps: NumCoder,
    /// The base bytes around the last cluster's first change, and its base position.
    key: Option<[u8; 2 * KEY_SIDE]>,
    key_at: usize,
    /// Whether the next change is where the base next has those bytes.
    as_predicted: FineProb,
    /// Byte frequencies in a sample of the base, to search for a record's rarest byte.
    byte_counts: Option<[u32; 256]>,
    /// Where the last search past [`RECORD_SCAN`] that missed started, what scanning the run
    /// of such misses close one after the other cost, and the index they use.
    last_miss: usize,
    missed: u64,
    keys: Option<Box<KeyIndex>>,
    /// A done model's index, reset when this model first needs one.
    spare_keys: Option<Box<KeyIndex>>,
    /// Recent differences, and recent target shifts of relative references.
    words: [[u32; WORDS]; 2],
    /// Whether a field's word difference is a recent one, after a field that was or not.
    word_hit: [FineProb; 2],
    last_hit: bool,
    word_align: [FineProb; WORD],
    word_index: [[FineProb; WORDS]; 2],
    /// Whether a hit names the difference itself or, relative to this copy's diagonal, the
    /// shift of the word's target (relative references), after which kind the last was.
    word_relative: Vec<FineProb>,
    last_relative: bool,
    /// Copy offset of the last field's word that missed, to learn its difference once known.
    pending: Option<usize>,
    /// Per base page, the last shift of a relative reference's target in it, plus one (0:
    /// none). For ARM64 code, followed by as many entries for ADRP references: per target
    /// page, the last shift of its page number, plus one.
    relative_map: Vec<u64>,
    /// Whether the base is ARM64 code (ELF or Mach-O): relative references are the
    /// instructions' immediate fields rather than 32-bit displacements.
    arm: bool,
    /// The base position and new word of the last ADRP reference learned from.
    adrp_new: (usize, u32),
    /// Absolute pointer targets: (page + 1, difference); page 0 is an empty slot.
    absolute_map: Vec<(u32, u32)>,
    /// Whether a hit is predicted by a map, by which maps predict a change and the last hit.
    word_mapped: [FineProb; 8],
    last_mapped: bool,
    /// Which map, when both predict a change.
    word_which: [FineProb; 2],
    /// Per map: whether its prediction is exact; else the correction's sign, bit length and
    /// lower bits (by bit length and position).
    word_exact: [FineProb; 2],
    correction_sign: [FineProb; 2],
    correction_length: [[FineProb; 16]; 2],
    correction_bits: Vec<FineProb>,
    /// Whether flags also know if the maps predict a change of the word they start (slower
    /// to decode), and whether the first copy said so yet.
    predicting: bool,
    started: bool,
    predicting_bit: Prob,
    /// The file ranges of the base's x86-64 or ARM64 code (their [`zones`]), if any: there flags
    /// also know which byte of a 32-bit reference field ([`crate::filter::x86_field_at`]) or of a
    /// branch or ADRP word ([`arm_class`]) they are on.
    code: Option<Vec<(usize, usize)>>,
    /// Where the targets of the base's x86-64 references may lie ([`crate::filter::x86_target_end`]).
    target_end: usize,
    /// The decoding work of the copies coded so far (the encoder's estimate of decoding time).
    pub(crate) work: Work,
}

/// What approximate copies cost to decode, as counted by the encoder and the decoder alike.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Work {
    /// Copies that are not exact, and their bytes (outside clusters each carries a flag).
    pub(crate) inexact: u64,
    pub(crate) inexact_bytes: u64,
    /// Changed bytes (each codes its difference).
    pub(crate) changed: u64,
    /// Clusters opened, and their bytes (each with a flag, or in a run of unchanged ones).
    pub(crate) clusters: u64,
    pub(crate) cluster_bytes: u64,
    /// Base positions linked in the record index.
    pub(crate) linked: u64,
    /// Searches for the next record (clusters), and the base bytes they look at.
    pub(crate) searches: u64,
    pub(crate) searched: u64,
    /// Whether the copies are of x86-64 code, their flags in reference-field classes (the
    /// encoder's estimate only: [`Approx::encoder_work`]).
    pub(crate) x86_code: bool,
}

/// The memory of an [`Approx`]: what [`Approx::renewed`] keeps.
struct Tables {
    changed: Vec<FineProb>,
    diff: Vec<[FineProb; 256]>,
    spare_keys: Option<Box<KeyIndex>>,
    word_relative: Vec<FineProb>,
    relative_map: Vec<u64>,
    absolute_map: Vec<(u32, u32)>,
    correction_bits: Vec<FineProb>,
}

/// Flag contexts of a model with clusters or without.
const fn flag_contexts(clusters: bool) -> usize {
    FLAG_CONTEXTS * if clusters { CLUSTER_STATES } else { 1 }
}

/// `vec![x; n]` in the memory of `v` if it has any.
#[allow(clippy::disallowed_methods)] // its callers' tables: constants, or a page of the base's code each (under 0.005 bytes a base byte)
fn refilled<T: Clone>(mut v: Vec<T>, n: usize, x: T) -> Vec<T> {
    if v.capacity() == 0 {
        return vec![x; n];
    }
    v.clear();
    v.resize(n, x);
    v
}

/// The difference trees `diff` back to zeros: only those a coding wrote, which is each tree
/// whose root is not zero (every write goes down from the root, and an update leaves a count
/// in it).
fn cleared(mut diff: Vec<[FineProb; 256]>) -> Vec<[FineProb; 256]> {
    if diff.len() != DIFF_CONTEXTS {
        return refilled(diff, DIFF_CONTEXTS, [0; 256]);
    }
    for tree in diff.iter_mut().filter(|tree| tree[1] != 0) {
        *tree = [0; 256];
    }
    diff
}

impl Approx {
    #[allow(clippy::disallowed_methods)] // constant tables
    pub(crate) fn new(ahead: bool, clusters: bool) -> Self {
        let tables = Tables {
            changed: vec![0; flag_contexts(clusters)],
            diff: vec![[0; 256]; DIFF_CONTEXTS],
            spare_keys: None,
            word_relative: vec![0; 512],
            relative_map: Vec::new(),
            absolute_map: Vec::new(),
            correction_bits: vec![0; 2 * 16 * 16],
        };
        Self::with_tables(ahead, clusters, tables)
    }

    /// [`Approx::new`] in the memory of this model, which is done (an encoder's kept one,
    /// [`crate::encode`]): its tables cleared instead of allocated again.
    pub(crate) fn renewed(self, ahead: bool, clusters: bool) -> Self {
        let mut relative_map = self.relative_map;
        let mut absolute_map = self.absolute_map;
        relative_map.clear();
        absolute_map.clear();
        let tables = Tables {
            changed: refilled(self.changed, flag_contexts(clusters), 0),
            diff: cleared(self.diff),
            spare_keys: self.keys.or(self.spare_keys),
            word_relative: refilled(self.word_relative, 512, 0),
            relative_map,
            absolute_map,
            correction_bits: refilled(self.correction_bits, 2 * 16 * 16, 0),
        };
        Self::with_tables(ahead, clusters, tables)
    }

    fn with_tables(ahead: bool, clusters: bool, tables: Tables) -> Self {
        Self {
            ahead,
            exact: [0; 2],
            changed: tables.changed,
            diff: tables.diff,
            last_exact: false,
            changes: [0; 3],
            prev_changed: false,
            prev_diff: 0,
            lead_diff: 0,
            clusters,
            cluster_start: usize::MAX,
            cluster: [0; CLUSTER_SPAN],
            prev_cluster: [0; CLUSTER_SPAN],
            history: [0; CLUSTER_SPAN],
            same: [0; 2],
            gaps: NumCoder::new(),
            key: None,
            key_at: 0,
            as_predicted: 0,
            byte_counts: None,
            last_miss: usize::MAX,
            missed: 0,
            keys: None,
            spare_keys: tables.spare_keys,
            words: [[0; WORDS]; 2],
            word_hit: [0; 2],
            last_hit: false,
            word_align: [0; WORD],
            word_index: [[0; WORDS]; 2],
            word_relative: tables.word_relative,
            last_relative: false,
            pending: None,
            relative_map: tables.relative_map,
            arm: false,
            adrp_new: (usize::MAX, 0),
            absolute_map: tables.absolute_map,
            word_mapped: [0; 8],
            last_mapped: false,
            word_which: [0; 2],
            word_exact: [0; 2],
            correction_sign: [0; 2],
            correction_length: [[0; 16]; 2],
            correction_bits: tables.correction_bits,
            predicting: false,
            started: false,
            predicting_bit: 0,
            code: None,
            target_end: 0,
            work: Work::default(),
        }
    }

    /// Adds the counted decode work to [`crate::tune::work`] (`binary`: in the loop with binary
    /// contexts, counted apart; all by flag kind: predicted from the maps, look-ahead).
    #[cfg(ndelta_knobs)]
    pub(crate) fn report_work(&self, binary: bool) {
        let w = self.work;
        crate::tune::work::add(
            match (self.clusters, binary, self.predicting, self.ahead) {
                (true, ..) => "apxc",
                (false, true, true, _) => "apxbp",
                (false, true, false, _) => "apxb",
                (false, false, true, _) => "apxp",
                (false, false, false, true) => "apxa",
                (false, false, false, false) => "apx",
            },
            &[
                ("inexact", w.inexact),
                ("inexact_bytes", w.inexact_bytes),
                ("changed", w.changed),
                ("clusters", w.clusters),
                ("cluster_bytes", w.cluster_bytes),
                ("linked", w.linked),
                ("searches", w.searches),
                ("searched", w.searched),
            ],
        );
    }

    /// The decoding work of the copies coded so far, as the encoder prices it.
    pub(crate) fn encoder_work(&self) -> Work {
        Work { x86_code: !self.arm && self.code.is_some(), ..self.work }
    }

    /// Lets flags know whether the maps predict a change (not with clusters).
    pub(crate) fn predicting(mut self, on: bool) -> Self {
        self.predicting = on && !self.clusters;
        self
    }

    /// Sizes the maps for `base` at the first copy that is not exact: a model codes against one
    /// base (each such copy read its program headers again, up to 65,535: C26, sweep W033).
    fn size_maps(&mut self, base: &[u8]) {
        if self.relative_map.is_empty() {
            self.make_maps(base);
        }
    }

    /// [`Approx::size_maps`] at the first copy (out of line: once a model).
    #[inline(never)]
    fn make_maps(&mut self, base: &[u8]) {
        let end = if is_arm64(base) { base.len() } else { crate::filter::x86_target_end(base) };
        let pages = (end >> PAGE_BITS) + 2;
        self.arm = is_arm64(base);
        self.target_end = end;
        self.relative_map = refilled(core::mem::take(&mut self.relative_map), pages * if self.arm { 2 } else { 1 }, 0);
        self.absolute_map = refilled(core::mem::take(&mut self.absolute_map), 1 << ABS_BITS, (0, 0));
        if !self.clusters {
            let (code, classes) = if self.arm {
                (crate::filter::code_ranges(base), ARM_CLASSES)
            } else {
                (crate::filter::x86_code_ranges(base), FIELD_CLASSES)
            };
            if !code.is_empty() {
                self.changed = refilled(core::mem::take(&mut self.changed), FLAG_CONTEXTS * classes, 0);
                self.code = Some(zones(&code));
            }
        }
    }

    /// The target shift a relative reference at base position `q` names when the word there
    /// changes by `d` on a copy with `shift`.
    fn target_shift(&self, base: &[u8], q: usize, d: u32, shift: u32) -> Option<u32> {
        if self.arm {
            arm_target_shift(base, q, d, shift)
        } else {
            Some(d.wrapping_add(shift))
        }
    }

    /// The difference of the word at base position `q` whose reference's target moved by
    /// `target` on a copy with `shift` (none if no such word).
    fn shift_word(&self, base: &[u8], q: usize, target: u32, shift: u32) -> Option<u32> {
        if self.arm {
            arm_shift_word(base, q, target, shift)
        } else {
            Some(target.wrapping_sub(shift))
        }
    }

    /// The differences the maps predict for the base word at `q` on a copy with `shift`, if
    /// they predict a change: relative, absolute.
    fn mapped(&self, base: &[u8], q: usize, shift: u32) -> [Option<u32>; 2] {
        if q + WORD > base.len() {
            return [None; 2];
        }
        let v = read_word(base, q);
        #[allow(clippy::cast_possible_wrap)]
        let relative = if self.arm {
            arm_predict(&self.relative_map, base, q, v, shift)
        } else {
            (q + WORD)
                .checked_add_signed(v as i32 as isize)
                .and_then(|target| self.relative_map.get(target >> PAGE_BITS))
                .filter(|&&entry| entry != 0)
                .map(|&entry| {
                    #[allow(clippy::cast_possible_truncation)]
                    ((entry - 1) as u32).wrapping_sub(shift)
                })
        };
        let page = (v >> PAGE_BITS) + 1;
        let (tag, diff) = self.absolute_map[absolute_slot(page)];
        let absolute = (tag == page).then_some(diff);
        [relative.filter(|&d| d != 0), absolute.filter(|&d| d != 0)]
    }

    /// Learns from the base word at `q` that changed by `d` on a copy with `shift`.
    fn learn_maps(&mut self, base: &[u8], q: usize, d: u32, shift: u32) {
        if q + WORD > base.len() {
            return;
        }
        let v = read_word(base, q);
        if self.arm {
            let adrp = self.adrp_new;
            if let Some(learned) = arm_learn(&mut self.relative_map, base, q, (v, d, shift), adrp) {
                self.adrp_new = learned;
            }
            let page = (v >> PAGE_BITS) + 1;
            self.absolute_map[absolute_slot(page)] = (page, d);
            return;
        }
        // The last entry stays unset: it stands for all targets outside.
        let pages = self.relative_map.len() - 1;
        #[allow(clippy::cast_possible_wrap)]
        if let Some(entry) = (q + WORD)
            .checked_add_signed(v as i32 as isize)
            .map(|target| target >> PAGE_BITS)
            .filter(|&page| page < pages)
            .and_then(|page| self.relative_map.get_mut(page))
        {
            *entry = u64::from(d.wrapping_add(shift)) + 1;
        }
        let page = (v >> PAGE_BITS) + 1;
        self.absolute_map[absolute_slot(page)] = (page, d);
    }

    fn mapped_context(&self, mapped: [Option<u32>; 2]) -> usize {
        usize::from(mapped[0].is_some()) * 4
            + usize::from(mapped[1].is_some()) * 2
            + usize::from(self.last_mapped)
    }

    /// The previous cluster's difference at this offset of the current one, if `p` lies
    /// within the current cluster's span.
    #[inline]
    fn predicted(&self, p: usize) -> Option<u8> {
        self.cluster_offset(p)
            .map(|offset| self.prev_cluster[offset])
    }

    /// Where `p` lies in the open cluster, if one is open there.
    #[inline]
    fn cluster_offset(&self, p: usize) -> Option<usize> {
        p.checked_sub(self.cluster_start)
            .filter(|&offset| offset < CLUSTER_SPAN)
    }

    #[inline]
    fn cluster_context(&self, base: &[u8], q: usize, p: usize, predicted: u8) -> usize {
        let older = self
            .cluster_offset(p)
            .map_or(0, |offset| usize::from(self.history[offset]) << 1);
        self.context(base, q, p) * CLUSTER_STATES + older + usize::from(predicted != 0)
    }

    /// The distance from base position `q` to where the base next holds the bytes around the
    /// last cluster's first change: records of a fixed layout repeat there. At most `limit`.
    fn predicted_gap(&mut self, base: &[u8], q: usize, limit: usize) -> Option<usize> {
        let key = self.key?;
        let counts = self
            .byte_counts
            .get_or_insert_with(|| sample_byte_counts(base));
        // Searching for the key's rarest byte stops least often; any byte finds the same match.
        let pivot = (0..2 * KEY_SIDE)
            .min_by_key(|&j| counts[usize::from(key[j])])
            .unwrap_or(KEY_SIDE);
        let start = q.max(KEY_SIDE);
        let end = (q + limit.min(RECORD_SEARCH)).min(base.len().saturating_sub(KEY_SIDE));
        let near = end.min(start + RECORD_SCAN);
        self.work.searches += 1;
        let stops = match find_key(base, key, pivot, start, near) {
            Ok(m) => {
                self.work.searched += (m - start) as u64;
                return Some(m - q);
            }
            Err(stops) => stops,
        };
        self.work.searched += near.saturating_sub(start) as u64;
        if near >= end {
            return None;
        }
        // Scanning the whole window per change made such data decode at 400+ instructions a
        // byte. The index links each base position once: it pays where linking up to the
        // window's end costs less than scanning it, as dear as its first part was. A new
        // index, linked from where the key was taken, once a run of misses closer together
        // than that has cost as much in scans: at most twice the cheaper of the two.
        let wide = |n: usize| n as u64;
        let scan = wide(end - near) * (SCAN_BYTE * wide(RECORD_SCAN) + SCAN_STOP * wide(stops));
        let link = |positions: usize| wide(positions) * LINK * wide(RECORD_SCAN);
        let dense = near
            .checked_sub(self.last_miss)
            .is_some_and(|d| d < RECORD_SEARCH && link(d) < scan);
        let at = self.key_at;
        // The index finds the key from where it was taken, within its ring.
        let use_index = at < near
            && end - at <= RING
            && match self.keys.as_ref().filter(|keys| keys.covers(at)) {
                Some(keys) => link(end.saturating_sub(keys.hi)) < scan,
                None => dense && self.missed >= link(end - at),
            };
        let found = if use_index {
            let spare = &mut self.spare_keys;
            let keys = self.keys.get_or_insert_with(|| match spare.take() {
                Some(mut keys) => {
                    keys.reset();
                    keys
                }
                None => Box::new(KeyIndex::new()),
            });
            let (lo, hi) = (keys.lo, keys.hi);
            let found = keys.find(base, key, at, (near, end));
            self.work.linked += (keys.hi - if keys.lo == lo { hi } else { keys.lo }) as u64;
            found
        } else {
            let found = find_key(base, key, pivot, near, end).ok();
            self.work.searched += (found.unwrap_or(end) - near) as u64;
            found
        };
        if found.is_none() {
            self.missed = if dense && !use_index { self.missed.saturating_add(scan) } else { 0 };
            self.last_miss = near;
        }
        found.map(|m| m - q)
    }

    fn set_key(&mut self, base: &[u8], q: usize) {
        self.key = base
            .get(q.wrapping_sub(KEY_SIDE)..q + KEY_SIDE)
            .and_then(|bytes| bytes.try_into().ok());
        self.key_at = q;
    }

    /// The first difference of the last cluster, to guess a new cluster's first one.
    fn cluster_lead(&self) -> Option<u8> {
        (self.cluster_start != usize::MAX).then_some(self.cluster[0])
    }

    #[inline]
    fn record_cluster(&mut self, p: usize, diff: u8) {
        if diff != 0 {
            let offset = self.cluster_offset(p).unwrap_or_else(|| {
                for (h, &d) in self.history.iter_mut().zip(&self.prev_cluster) {
                    *h = ((*h << 1) | u8::from(d != 0)) & 7;
                }
                self.prev_cluster = self.cluster;
                self.cluster = [0; CLUSTER_SPAN];
                self.cluster_start = p;
                self.work.clusters += 1;
                0
            });
            self.cluster[offset] = diff;
        }
        self.record(p, diff);
    }

    /// The changed flag's context at base position `q` and output position `p`, in clusters
    /// (which know no code: field class 0).
    #[inline(never)]
    fn context(&self, base: &[u8], q: usize, p: usize) -> usize {
        self.context_in(base, q, p, 0)
    }

    /// [`Approx::context`] for a byte of field class `class`.
    #[inline(never)]
    fn context_in(&self, base: &[u8], q: usize, p: usize, class: usize) -> usize {
        let before = if q > 0 { base[q - 1] } else { 0 };
        let around = if self.ahead {
            (before & 0xf0) | (base.get(q + 1).copied().unwrap_or(0) >> 4)
        } else {
            before
        };
        let gap = p - self.changes[0];
        let period = usize::from(gap == self.changes[0] - self.changes[1]) * 2
            + usize::from(gap == self.changes[1] - self.changes[2]);
        let predicted = self.predicting
            && predicts(
                (&self.relative_map, &self.absolute_map, self.arm),
                base,
                q,
                diagonal_shift(q, p),
            );
        (usize::from(around) * 2 + usize::from(self.prev_changed)) * PERIODS
            + period
            + usize::from(predicted) * PLAIN_CONTEXTS
            + class * FLAG_CONTEXTS
    }

    /// Inside a changing field, the previous difference and whether adding it carried into
    /// this byte (addresses moved by a constant); at the start of a field, the last field's
    /// first difference and the base byte before.
    #[inline]
    fn diff_context(&self, base: &[u8], q: usize) -> usize {
        let before = if q > 0 { base[q - 1] } else { 0 };
        if self.prev_changed {
            let carry = u16::from(before) + u16::from(self.prev_diff) > 255;
            usize::from(self.prev_diff) * 2 + usize::from(carry)
        } else {
            512 + usize::from((self.lead_diff & 0xf0) | (before >> 4))
        }
    }

    #[inline]
    fn record(&mut self, p: usize, diff: u8) {
        if diff != 0 {
            self.work.changed += 1;
            if self.changes[0] + 1 != p {
                self.lead_diff = diff;
            }
            self.changes = [p, self.changes[0], self.changes[1]];
            self.prev_diff = diff;
        }
        self.prev_changed = diff != 0;
    }

    /// Codes the copy of `base[src..]` that produced `new` at output position `at`.
    pub(crate) fn encode(
        &mut self,
        enc: &mut Encoder,
        base: &[u8],
        src: usize,
        new: &[u8],
        at: usize,
    ) {
        if !self.started && !self.clusters {
            self.started = true;
            enc.bit(&mut self.predicting_bit, self.predicting);
        }
        let source = &base[src..src + new.len()];
        let exact = source == new;
        enc.bit(&mut self.exact[usize::from(self.last_exact)], exact);
        self.last_exact = exact;
        if exact {
            return;
        }
        self.work.inexact += 1;
        self.work.inexact_bytes += new.len() as u64;
        if self.clusters {
            self.encode_clusters(enc, base, src, new, at);
            return;
        }
        self.pending = None;
        self.size_maps(base);
        // The field classes of the copy's bytes, as the decoder works them out.
        let code = self.code.take();
        let mut classes = Classes::over(code.as_deref(), self.arm, self.target_end);
        self.encode_inexact(enc, base, (src, at), new, &mut classes);
        self.code = code;
    }

    /// [`Approx::encode`] of a copy that is not exact.
    fn encode_inexact(
        &mut self,
        enc: &mut Encoder,
        base: &[u8],
        (src, at): (usize, usize),
        new: &[u8],
        classes: &mut Classes<'_>,
    ) {
        let source = &base[src..src + new.len()];
        let mut k = 0;
        while k < new.len() {
            self.learn_word(base, src, at, new, k);
            // The decoder finds a change after unchanged bytes before it learns what the
            // field before completed.
            let c = if self.prev_changed {
                self.context_in(base, src + k, at + k, classes.at(base, src + k))
            } else {
                let change = k + crate::encode::match_len(&new[k..], &source[k..]);
                self.encode_unchanged(enc, base, (src, at), (k, change), classes);
                if change == new.len() {
                    break;
                }
                k = change;
                let c = self.context_in(base, src + k, at + k, classes.at(base, src + k));
                self.learn_word(base, src, at, new, k);
                c
            };
            let diff = new[k].wrapping_sub(source[k]);
            #[cfg(ndelta_research)]
            stats::add(usize::from(diff != 0), || {
                crate::rc::fine_cost(self.changed[c], diff != 0)
            });
            enc.fine_bit(&mut self.changed[c], diff != 0);
            if diff != 0 && !self.prev_changed {
                let hit = self
                    .find_word(base, src, at, new, k)
                    .filter(|&hit| self.hit_pays(base, (src, at), new, k, hit, classes));
                #[cfg(ndelta_research)]
                stats::add(3, || {
                    f64::from(self.word_price(base, (src, at), k, hit))
                        / f64::from(1u32 << crate::rc::PRICE_FRAC)
                });
                enc.fine_bit(
                    &mut self.word_hit[usize::from(self.last_hit)],
                    hit.is_some(),
                );
                self.last_hit = hit.is_some();
                if let Some((align, named)) = hit {
                    self.encode_word(enc, base, (src, at), new, k, (align, named));
                    let s = k - align;
                    let end = s + WORD;
                    for j in k..end {
                        self.record(at + j, new[j].wrapping_sub(source[j]));
                    }
                    k = end;
                    continue;
                }
                self.pending = Some(k);
            }
            if diff != 0 {
                let dc = self.diff_context(base, src + k);
                let tree = &mut self.diff[dc];
                let mut node = 1;
                for i in (0..8).rev() {
                    let bit = (diff >> i) & 1;
                    #[cfg(ndelta_research)]
                    stats::add(2, || crate::rc::fine_cost(tree[node], bit != 0));
                    enc.fine_bit(&mut tree[node], bit != 0);
                    node = (node << 1) | usize::from(bit);
                }
            }
            self.record(at + k, diff);
            k += 1;
        }
        self.learn_word(base, src, at, new, new.len());
    }

    /// Codes which word difference names the field at copy offset `k`, and learns it.
    #[allow(clippy::too_many_arguments)]
    fn encode_word(
        &mut self,
        enc: &mut Encoder,
        base: &[u8],
        (src, at): (usize, usize),
        new: &[u8],
        k: usize,
        (align, named): (usize, Named),
    ) {
        code_tree(enc, &mut self.word_align, align, 2);
        let s = k - align;
        let shift = diagonal_shift(src, at);
        let mapped = self.mapped(base, src + s, shift);
        if mapped.iter().any(Option::is_some) {
            let mc = self.mapped_context(mapped);
            enc.fine_bit(&mut self.word_mapped[mc], matches!(named, Named::Mapped(..)));
        }
        match named {
            Named::Mapped(absolute, correction) => {
                self.last_mapped = true;
                if mapped.iter().all(Option::is_some) {
                    enc.fine_bit(
                        &mut self.word_which[usize::from(self.last_relative)],
                        absolute,
                    );
                }
                self.encode_correction(enc, usize::from(absolute), correction);
            }
            Named::Listed(index, relative) => {
                self.last_mapped = false;
                let rc = self.relative_context(base, src + s);
                enc.fine_bit(&mut self.word_relative[rc], relative);
                self.last_relative = relative;
                let r = usize::from(relative);
                code_tree(enc, &mut self.word_index[r], index, WORD_BITS);
                self.words[r][..=index].rotate_right(1);
            }
        }
        let d = word_diff(base, src + s, &new[s..s + WORD]);
        self.learn_maps(base, src + s, d, shift);
    }

    fn encode_correction(&mut self, enc: &mut Encoder, map: usize, correction: u32) {
        enc.fine_bit(&mut self.word_exact[map], correction == 0);
        if correction == 0 {
            return;
        }
        let (negative, magnitude) = split_correction(correction);
        enc.fine_bit(&mut self.correction_sign[map], negative);
        let length = magnitude.ilog2();
        code_tree(enc, &mut self.correction_length[map], length as usize, 4);
        let bits = &mut self.correction_bits[(map * 16 + length as usize) * 16..][..16];
        for i in (0..length).rev() {
            enc.fine_bit(&mut bits[i as usize], (magnitude >> i) & 1 != 0);
        }
    }

    fn correction_price(&self, map: usize, correction: u32) -> u32 {
        let exact = fine_price(self.word_exact[map], correction == 0);
        if correction == 0 {
            return exact;
        }
        let (negative, magnitude) = split_correction(correction);
        let length = magnitude.ilog2();
        let bits = &self.correction_bits[(map * 16 + length as usize) * 16..][..16];
        exact
            + fine_price(self.correction_sign[map], negative)
            + tree_price(&self.correction_length[map], length as usize, 4)
            + (0..length)
                .map(|i| fine_price(bits[i as usize], (magnitude >> i) & 1 != 0))
                .sum::<u32>()
    }

    fn decode_correction(&mut self, dec: &mut Decoder<'_>, map: usize) -> u32 {
        if dec.fine_bit(&mut self.word_exact[map]) {
            return 0;
        }
        let negative = dec.fine_bit(&mut self.correction_sign[map]);
        let length = decode_tree(dec, &mut self.correction_length[map], 4);
        let bits = &mut self.correction_bits[(map * 16 + length) * 16..][..16];
        let mut magnitude = 1u32;
        for i in (0..length).rev() {
            magnitude = (magnitude << 1) | u32::from(dec.fine_bit(&mut bits[i]));
        }
        if negative { magnitude.wrapping_neg() } else { magnitude }
    }

    /// The alignment, cache index and kind of a recent difference that turns the base word
    /// at copy offset `k - align` into the new one, for a field starting at `k`. The copy
    /// starts at base position `src` and output position `at`.
    fn find_word(
        &self,
        base: &[u8],
        src: usize,
        at: usize,
        new: &[u8],
        k: usize,
    ) -> Option<(usize, Named)> {
        let shift = diagonal_shift(src, at);
        let diff = |align: usize| {
            let s = k - align;
            Some(word_diff(base, src + s, new.get(s..s + WORD)?))
        };
        let mapped = (0..WORD.min(k + 1)).find_map(|align| {
            let d = diff(align)?;
            let [relative, absolute] = self.mapped(base, src + k - align, shift);
            if relative == Some(d) {
                Some((align, Named::Mapped(false, 0)))
            } else {
                (absolute == Some(d)).then_some((align, Named::Mapped(true, 0)))
            }
        });
        mapped
            .or_else(|| {
                (0..WORD.min(k + 1)).find_map(|align| {
                    let d = diff(align)?;
                    let raw =
                        find_word_in(&self.words[0], d).map(|i| (align, Named::Listed(i, false)));
                    raw.or_else(|| {
                        let target = self.target_shift(base, src + k - align, d, shift)?;
                        let i = find_word_in(&self.words[1], target)?;
                        Some((align, Named::Listed(i, true)))
                    })
                })
            })
            .or_else(|| {
                // The nearest prediction, if near enough to correct.
                (0..WORD.min(k + 1))
                    .filter_map(|align| {
                        let d = diff(align)?;
                        let predictions = self.mapped(base, src + k - align, shift);
                        let (map, correction) = predictions
                            .iter()
                            .enumerate()
                            .filter_map(|(map, p)| Some((map, d.wrapping_sub((*p)?))))
                            .min_by_key(|&(_, c)| split_correction(c).1)?;
                        (split_correction(correction).1 < 1 << CORRECTION_BITS)
                            .then_some((align, Named::Mapped(map == 1, correction)))
                    })
                    .min_by_key(|&(_, named)| match named {
                        Named::Mapped(_, c) => split_correction(c).1,
                        Named::Listed(..) => u32::MAX,
                    })
            })
    }

    /// Once the word of the last missed field is complete (`k` bytes of the copy known),
    /// makes its difference and its target shift the most recent.
    #[inline]
    fn learn_word(&mut self, base: &[u8], src: usize, at: usize, new: &[u8], k: usize) {
        if let Some(s) = self.pending
            && s + WORD <= k
        {
            self.learn_pending(base, (src, at), &new[s..s + WORD], s);
        }
    }

    /// [`Approx::learn_word`] for the missed field's complete word `word` at copy offset `s`.
    #[inline(never)]
    fn learn_pending(&mut self, base: &[u8], (src, at): (usize, usize), word: &[u8], s: usize) {
        self.pending = None;
        let d = word_diff(base, src + s, word);
        let shift = diagonal_shift(src, at);
        self.push_word(0, d);
        if let Some(target) = self.target_shift(base, src + s, d, shift) {
            self.push_word(1, target);
        }
        self.learn_maps(base, src + s, d, shift);
    }

    /// The base byte before the word at base position `q` (an opcode, for references in
    /// code) and the kind of the last hit.
    fn relative_context(&self, base: &[u8], q: usize) -> usize {
        // An ARM64 instruction's opcode is in its own last byte.
        let before = if self.arm {
            base.get(q + WORD - 1).copied().unwrap_or(0)
        } else if q > 0 {
            base[q - 1]
        } else {
            0
        };
        usize::from(before) * 2 + usize::from(self.last_relative)
    }

    /// Whether naming the word is cheaper than coding its bytes from `k` on one by one.
    fn hit_pays(
        &mut self,
        base: &[u8],
        (src, at): (usize, usize),
        new: &[u8],
        k: usize,
        (align, named): (usize, Named),
        classes: &mut Classes<'_>,
    ) -> bool {
        let hit = self.word_price(base, (src, at), k, Some((align, named)));
        let mut bytes = self.word_price(base, (src, at), k, None);
        let saved = (
            self.changes,
            self.prev_changed,
            self.prev_diff,
            self.lead_diff,
            self.work,
        );
        for j in k..k - align + WORD {
            let diff = new[j].wrapping_sub(base[src + j]);
            if j > k {
                let c = self.context_in(base, src + j, at + j, classes.at(base, src + j));
                bytes += fine_price(self.changed[c], diff != 0);
            }
            if diff != 0 {
                let tree = &self.diff[self.diff_context(base, src + j)];
                bytes += tree_price(tree, usize::from(diff), 8);
            }
            self.record(at + j, diff);
            if bytes > hit {
                break;
            }
        }
        (
            self.changes,
            self.prev_changed,
            self.prev_diff,
            self.lead_diff,
            self.work,
        ) = saved;
        hit < bytes
    }

    /// The price of saying, for the field at copy offset `k`, that it names no word or which.
    fn word_price(
        &self,
        base: &[u8],
        (src, at): (usize, usize),
        k: usize,
        hit: Option<(usize, Named)>,
    ) -> u32 {
        let last = usize::from(self.last_hit);
        let Some((align, named)) = hit else {
            return fine_price(self.word_hit[last], false);
        };
        let s = k - align;
        let mapped = self.mapped(base, src + s, diagonal_shift(src, at));
        let mut price =
            fine_price(self.word_hit[last], true) + tree_price(&self.word_align, align, 2);
        if mapped.iter().any(Option::is_some) {
            price += fine_price(
                self.word_mapped[self.mapped_context(mapped)],
                matches!(named, Named::Mapped(..)),
            );
        }
        price
            + match named {
                Named::Mapped(absolute, correction) => {
                    let which = if mapped.iter().all(Option::is_some) {
                        fine_price(self.word_which[usize::from(self.last_relative)], absolute)
                    } else {
                        0
                    };
                    which + self.correction_price(usize::from(absolute), correction)
                }
                Named::Listed(index, relative) => {
                    fine_price(
                        self.word_relative[self.relative_context(base, src + s)],
                        relative,
                    ) + tree_price(&self.word_index[usize::from(relative)], index, WORD_BITS)
                }
            }
    }

    fn push_word(&mut self, kind: usize, value: u32) {
        let words = &mut self.words[kind];
        let i = find_word_in(words, value).unwrap_or(WORDS - 1);
        words[..=i].rotate_right(1);
        words[0] = value;
    }

    /// Applies the differences to `out[at..]`, which holds the copied `base[src..]`.
    pub(crate) fn decode(
        &mut self,
        dec: &mut Decoder<'_>,
        base: &[u8],
        src: usize,
        out: &mut [u8],
        at: usize,
    ) -> Result<(), Error> {
        if !self.started && !self.clusters {
            self.started = true;
            self.predicting = dec.bit(&mut self.predicting_bit);
        }
        let exact = dec.bit(&mut self.exact[usize::from(self.last_exact)]);
        self.last_exact = exact;
        if exact {
            return Ok(());
        }
        self.work.inexact += 1;
        self.work.inexact_bytes += (out.len() - at) as u64;
        if self.clusters {
            return self.decode_clusters(dec, base, src, out, at);
        }
        self.pending = None;
        self.size_maps(base);
        // The field classes of the copy's bytes, each base byte tested once.
        let code = self.code.take();
        let mut classes = Classes::over(code.as_deref(), self.arm, self.target_end);
        let decoded = self.decode_inexact(dec, base, (src, at), out, &mut classes);
        self.code = code;
        decoded
    }

    /// [`Approx::decode`] of a copy that is not exact.
    fn decode_inexact(
        &mut self,
        dec: &mut Decoder<'_>,
        base: &[u8],
        (src, at): (usize, usize),
        out: &mut [u8],
        classes: &mut Classes<'_>,
    ) -> Result<(), Error> {
        let len = out.len() - at;
        let mut k = 0;
        while k < len {
            self.learn_word(base, src, at, &out[at..], k);
            let changed = if self.prev_changed {
                let c = self.context_in(base, src + k, at + k, classes.at(base, src + k));
                dec.fine_bit(&mut self.changed[c])
            } else {
                match self.unchanged_run(dec, base, (src, at), k, len, classes) {
                    Some(change) => {
                        k = change;
                        self.learn_word(base, src, at, &out[at..], k);
                        true
                    }
                    None => break,
                }
            };
            let mut diff = 0;
            if changed {
                if !self.prev_changed {
                    let hit = dec.fine_bit(&mut self.word_hit[usize::from(self.last_hit)]);
                    self.last_hit = hit;
                    if hit {
                        let align = decode_tree(dec, &mut self.word_align, 2);
                        let start = k.checked_sub(align).ok_or(Error::Corrupt)?;
                        let end = start + WORD;
                        if end > len {
                            return Err(Error::Corrupt);
                        }
                        let shift = diagonal_shift(src, at);
                        let d = self.decode_word(dec, base, src + start, shift);
                        self.learn_maps(base, src + start, d, shift);
                        let word = read_word(base, src + start).wrapping_add(d);
                        let copy = &mut out[at + start..at + end];
                        // The word's first changed byte must be the one the flag said.
                        if (read_word(copy, 0) ^ word).trailing_zeros() as usize / 8 != align {
                            return Err(Error::Corrupt);
                        }
                        copy.copy_from_slice(&word.to_le_bytes());
                        for j in k..end {
                            self.record(at + j, out[at + j].wrapping_sub(base[src + j]));
                        }
                        k = end;
                        continue;
                    }
                    self.pending = Some(k);
                }
                let dc = self.diff_context(base, src + k);
                let tree = &mut self.diff[dc];
                let node = dec.fine_tree(tree, 8);
                #[allow(clippy::cast_possible_truncation)]
                {
                    diff = node as u8;
                }
                if diff == 0 {
                    return Err(Error::Corrupt);
                }
                out[at + k] = out[at + k].wrapping_add(diff);
            }
            self.record(at + k, diff);
            k += 1;
        }
        self.learn_word(base, src, at, &out[at..], len);
        Ok(())
    }

    /// Decodes which word difference a field names, for the base word at `q`.
    fn decode_word(&mut self, dec: &mut Decoder<'_>, base: &[u8], q: usize, shift: u32) -> u32 {
        let mapped = self.mapped(base, q, shift);
        if mapped.iter().any(Option::is_some)
            && dec.fine_bit(&mut self.word_mapped[self.mapped_context(mapped)])
        {
            self.last_mapped = true;
            let absolute = if mapped.iter().all(Option::is_some) {
                dec.fine_bit(&mut self.word_which[usize::from(self.last_relative)])
            } else {
                mapped[1].is_some()
            };
            let correction = self.decode_correction(dec, usize::from(absolute));
            return mapped[usize::from(absolute)]
                .unwrap_or_default()
                .wrapping_add(correction);
        }
        self.last_mapped = false;
        let context = self.relative_context(base, q);
        let relative = dec.fine_bit(&mut self.word_relative[context]);
        self.last_relative = relative;
        let kind = usize::from(relative);
        let index = decode_tree(dec, &mut self.word_index[kind], WORD_BITS);
        // A target shift no reference at `q` can name leaves the word unchanged, which the
        // caller rejects.
        let d = if relative {
            self.shift_word(base, q, self.words[kind][index], shift)
                .unwrap_or(0)
        } else {
            self.words[kind][index]
        };
        self.words[kind][..=index].rotate_right(1);
        d
    }

    /// [`Approx::context`] at copy offset `k` for the stretch of unchanged bytes that
    /// follows an unchanged byte, with what stays fixed over the stretch worked out once,
    /// outside code (field class 0).
    fn run_context<'b>(
        &self,
        maps: &'b (Vec<u64>, Vec<(u32, u32)>),
        base: &'b [u8],
        src: usize,
        at: usize,
    ) -> impl Fn(usize) -> usize + 'b {
        let predicting = self.predicting;
        let arm = self.arm;
        let [c0, c1, c2] = self.changes;
        // Output positions where the gap since the last change repeats one of the last two.
        let (repeat1, repeat2) = (2 * c0 - c1, c0 + c1 - c2);
        let ahead = self.ahead;
        move |k| {
            let (q, p) = (src + k, at + k);
            let before = if q > 0 { base[q - 1] } else { 0 };
            let around = if ahead {
                (before & 0xf0) | (base.get(q + 1).copied().unwrap_or(0) >> 4)
            } else {
                before
            };
            let period = usize::from(p == repeat1) * 2 + usize::from(p == repeat2);
            let predicted =
                predicting && predicts((&maps.0, &maps.1, arm), base, q, diagonal_shift(q, p));
            usize::from(around) * 2 * PERIODS
                + period
                + usize::from(predicted) * PLAIN_CONTEXTS
        }
    }

    /// Codes the flags of copy offsets `k..end`, all unchanged, after an unchanged byte.
    #[inline(never)]
    fn encode_unchanged(
        &mut self,
        enc: &mut Encoder,
        base: &[u8],
        (src, at): (usize, usize),
        (k, end): (usize, usize),
        classes: &mut Classes<'_>,
    ) {
        #[cfg(ndelta_research)]
        let counting = stats::enabled();
        #[cfg(not(ndelta_research))]
        let counting = false;
        // Predicted flags go block by block as the decoder's do, also outside code.
        if classes.code.is_some() || (self.predicting && !counting) {
            self.encode_code_run(enc, base, (src, at), (k, end), classes);
            return;
        }
        let maps = (
            core::mem::take(&mut self.relative_map),
            core::mem::take(&mut self.absolute_map),
        );
        {
            let context = self.run_context(&maps, base, src, at);
            if counting {
                #[cfg(ndelta_research)]
                for k in k..end {
                    let c = context(k);
                    stats::add(0, || crate::rc::fine_cost(self.changed[c], false));
                    enc.fine_bit(&mut self.changed[c], false);
                }
            } else {
                self.encode_unpredicted(enc, base, (src, at), (k, end), context);
            }
        }
        (self.relative_map, self.absolute_map) = maps;
    }

    /// [`Approx::encode_unchanged`] without predicted flags: between the two positions that
    /// can have a gap context, the context is the base byte(s) around alone.
    fn encode_unpredicted(
        &mut self,
        enc: &mut Encoder,
        base: &[u8],
        (src, at): (usize, usize),
        (k, end): (usize, usize),
        context: impl Fn(usize) -> usize,
    ) {
        let [c0, c1, c2] = self.changes;
        let repeats = [2 * c0 - c1, c0 + c1 - c2].map(|p| p.wrapping_sub(at));
        let mut k = k;
        while k < end {
            let next = repeats
                .into_iter()
                .filter(|&r| (k..end).contains(&r))
                .min()
                .unwrap_or(end);
            let (from, to) = (src + k, src + next);
            if from < to {
                // The first byte may have none before it.
                let lead = usize::from(from == 0);
                if lead == 1 {
                    enc.fine_zeros(&mut self.changed, core::iter::once(context(k)));
                }
                let before = &base[from + lead - 1..to - 1];
                if self.ahead {
                    let after = base.get(from + lead + 1..).unwrap_or_default();
                    let after = after.iter().copied().chain(core::iter::repeat(0));
                    let contexts = before
                        .iter()
                        .zip(after)
                        .map(|(&b, a)| usize::from((b & 0xf0) | (a >> 4)) * 2 * PERIODS);
                    enc.fine_zeros(&mut self.changed, contexts);
                } else {
                    let contexts = before.iter().map(|&b| usize::from(b) * 2 * PERIODS);
                    enc.fine_zeros(&mut self.changed, contexts);
                }
            }
            if next < end {
                enc.fine_zeros(&mut self.changed, core::iter::once(context(next)));
            }
            k = next + 1;
        }
    }

    /// [`Approx::encode_unchanged`] in a base with code or with predicted flags: block by block
    /// with the classes the decoder works out ([`Approx::unchanged_run`],
    /// [`Approx::run_predicted`]).
    #[inline(never)]
    #[allow(clippy::needless_bitwise_bool)]
    fn encode_code_run(
        &mut self,
        enc: &mut Encoder,
        base: &[u8],
        (src, at): (usize, usize),
        (k, end): (usize, usize),
        classes: &mut Classes<'_>,
    ) {
        let [c0, c1, c2] = self.changes;
        // The base positions where the gap since the last change repeats one of the last two.
        let marks = [2 * c0 - c1, c0 + c1 - c2].map(|p| p.wrapping_sub(at).wrapping_add(src));
        let period = |q: usize| usize::from(q == marks[0]) * 2 + usize::from(q == marks[1]);
        let shift = diagonal_shift(src, at);
        let maps = (&self.relative_map[..], &self.absolute_map[..], self.arm);
        let predicted = |q: usize| usize::from(self.predicting && predicts(maps, base, q, shift)) * PLAIN_CONTEXTS;
        let (high, low) = if self.ahead { (0xf0, 0x0f) } else { (0xff, 0) };
        let mut k = k;
        while k < end {
            let q = src + k;
            let (zone, zone_end) = classes.zone(q);
            if let Some(contexts) = classes.block_contexts(base, q, zone_end, (high, low)) {
                let from = q / BLOCK * BLOCK;
                let (lo, hi) = (q - from, (from + BLOCK).min(src + end) - from);
                let contexts = &*contexts;
                // The flags' contexts first, then their coding (two plain loops take fewer
                // instructions than one doing both).
                let mut all = [0; BLOCK];
                let window = base.get(from..).and_then(<[u8]>::first_chunk::<{ BLOCK + WORD - 1 }>);
                let absolute = <&[(u32, u32); 1 << ABS_BITS]>::try_from(maps.1).ok();
                match (self.predicting, window, absolute) {
                    (false, ..) => {
                        for j in lo..hi {
                            all[j] = usize::from(contexts[j]);
                        }
                    }
                    // The words from the block's bytes, the table's size fixed
                    // ([`Approx::run_predicted`]).
                    (true, Some(window), Some(absolute)) => {
                        let word = |j: usize| window[j..].first_chunk::<WORD>().map_or(0, |w| u32::from_le_bytes(*w));
                        let absolute = |v: u32| {
                            let page = (v >> PAGE_BITS) + 1;
                            let (tag, diff) = absolute[absolute_slot(page)];
                            (tag == page) & (diff != 0)
                        };
                        if maps.2 {
                            for j in lo..hi {
                                let v = word(j);
                                let predicted = absolute(v) || arm_predicts(maps.0, base, from + j, v, shift);
                                all[j] = usize::from(contexts[j]) + usize::from(predicted) * PLAIN_CONTEXTS;
                            }
                        } else {
                            for j in lo..hi {
                                let v = word(j);
                                let predicted = relative_predicts(maps.0, from + j, v, shift) | absolute(v);
                                all[j] = usize::from(contexts[j]) + usize::from(predicted) * PLAIN_CONTEXTS;
                            }
                        }
                    }
                    (true, ..) => {
                        for j in lo..hi {
                            all[j] = usize::from(contexts[j]) + predicted(from + j);
                        }
                    }
                }
                for (mark, term) in marks.into_iter().zip([2, 1]) {
                    if let Some(c) = all[lo..hi].get_mut(mark.wrapping_sub(from + lo)) {
                        *c += term;
                    }
                }
                enc.fine_zeros(&mut self.changed, all[lo..hi].iter().copied());
                k = from + hi - src;
            } else if zone == Zone::Plain && q > 0 && q + 1 < base.len() {
                let stop = (zone_end.min(base.len() - 1) - src).min(end);
                enc.fine_zeros(
                    &mut self.changed,
                    (src + k..src + stop).map(|q| {
                        let around = (base[q - 1] & high) | ((base[q + 1] >> 4) & low);
                        usize::from(around) * 2 * PERIODS + period(q) + predicted(q)
                    }),
                );
                k = stop;
            } else {
                // Near the base's ends and a code range's edges: byte by byte.
                let c = self.context_in(base, q, at + k, classes.at(base, q));
                enc.fine_zeros(&mut self.changed, core::iter::once(c));
                k += 1;
            }
        }
    }

    /// Decodes the flags of copy offsets from `k` on while they say unchanged, after an
    /// unchanged byte; returns the offset of the first changed byte. Unchanged bytes need
    /// none of the per-byte state updates.
    #[inline(never)]
    fn unchanged_run(
        &mut self,
        dec: &mut Decoder<'_>,
        base: &[u8],
        (src, at): (usize, usize),
        k: usize,
        len: usize,
        classes: &mut Classes<'_>,
    ) -> Option<usize> {
        if self.predicting {
            // Two instances: the ARM64 code in the other one's loop slows it down.
            return if self.arm {
                self.run_predicted::<true>(dec, base, (src, at), k, len, classes)
            } else {
                self.run_predicted::<false>(dec, base, (src, at), k, len, classes)
            };
        }
        let [c0, c1, c2] = self.changes;
        // The base positions where the gap since the last change repeats one of the last two.
        let [repeat1, repeat2] = [2 * c0 - c1, c0 + c1 - c2].map(|p| p.wrapping_sub(at).wrapping_add(src));
        let (high, low) = if self.ahead { (0xf0, 0x0f) } else { (0xff, 0) };
        let mut k = k;
        while k < len {
            let q = src + k;
            let (zone, zone_end) = classes.zone(q);
            // The period term, worked out only at the next position that can have one.
            let after = |q: usize| [repeat1, repeat2].into_iter().filter(|&r| r > q).min();
            let mut next = after(q.wrapping_sub(1)).unwrap_or(usize::MAX);
            let mut period = |q: usize| {
                if q != next {
                    return 0;
                }
                next = after(q).unwrap_or(usize::MAX);
                usize::from(q == repeat1) * 2 + usize::from(q == repeat2)
            };
            let one;
            if let Some(contexts) = classes.block_contexts(base, q, zone_end, (high, low)) {
                // The block's contexts with the period terms added for the run, then as they were.
                let from = q / BLOCK * BLOCK;
                let (lo, hi) = (q - from, (from + BLOCK).min(src + len) - from);
                let marks = [repeat1, repeat2].map(|r| r.wrapping_sub(from)).map(|r| (lo..hi).contains(&r).then_some(r));
                for (mark, term) in marks.into_iter().zip([2, 1]) {
                    if let Some(r) = mark {
                        contexts[r] += term;
                    }
                }
                one = dec.fine_until_one_in(&mut self.changed, &contexts[lo..hi]).map(|j| from + lo + j - src);
                let contexts = classes.contexts_mut();
                for (mark, term) in marks.into_iter().zip([2, 1]) {
                    if let Some(r) = mark {
                        contexts[r] -= term;
                    }
                }
                k = from + hi - src;
            } else if zone == Zone::Plain && q > 0 && q + 1 < base.len() {
                let end = (zone_end.min(base.len() - 1) - src).min(len);
                one = dec.fine_until_one(&mut self.changed, (k, end), |k| {
                    let q = src + k;
                    let around = (base[q - 1] & high) | ((base[q + 1] >> 4) & low);
                    usize::from(around) * 2 * PERIODS + period(q)
                });
                k = end;
            } else {
                // Near the base's ends and a code range's edges: byte by byte.
                let c = self.context_in(base, q, at + k, classes.at(base, q));
                one = dec.fine_bit_rare(&mut self.changed[c]).then_some(k);
                k += 1;
            }
            if one.is_some() {
                return one;
            }
        }
        None
    }

    /// [`Approx::unchanged_run`] with predicted flags: block by block as there, plus the maps'
    /// prediction at each position.
    #[inline(never)]
    #[allow(clippy::needless_bitwise_bool)]
    fn run_predicted<const ARM: bool>(
        &mut self,
        dec: &mut Decoder<'_>,
        base: &[u8],
        (src, at): (usize, usize),
        k: usize,
        len: usize,
        classes: &mut Classes<'_>,
    ) -> Option<usize> {
        let [c0, c1, c2] = self.changes;
        let (repeat1, repeat2) = (2 * c0 - c1, c0 + c1 - c2);
        // The same as base positions.
        let marks = [repeat1, repeat2].map(|p| p.wrapping_sub(at).wrapping_add(src));
        let shift = diagonal_shift(src, at);
        let maps = (&self.relative_map[..], &self.absolute_map[..], ARM);
        let ahead = self.ahead;
        let (high, low) = if ahead { (0xf0, 0x0f) } else { (0xff, 0) };
        let mut k = k;
        while k < len {
            let q = src + k;
            let (_, zone_end) = classes.zone(q);
            let from = q / BLOCK * BLOCK;
            let one;
            if let Some(contexts) = classes.block_contexts(base, q, zone_end, (high, low)) {
                // The block's contexts with the period terms added for the run, then as they were.
                let (lo, hi) = (q - from, (from + BLOCK).min(src + len) - from);
                let marks = marks.map(|r| r.wrapping_sub(from)).map(|r| (lo..hi).contains(&r).then_some(r));
                for (mark, term) in marks.into_iter().zip([2, 1]) {
                    if let Some(r) = mark {
                        contexts[r] += term;
                    }
                }
                let contexts = &*contexts;
                let window = base.get(from..).and_then(<[u8]>::first_chunk::<{ BLOCK + WORD - 1 }>);
                let absolute = <&[(u32, u32); 1 << ABS_BITS]>::try_from(maps.1).ok();
                one = match (window, absolute) {
                    // The words from the block's bytes, the table's size fixed.
                    (Some(window), Some(absolute)) => {
                        dec.fine_until_one(&mut self.changed, (lo, hi), |j| {
                            let j = j % BLOCK;
                            let v = window[j..].first_chunk::<WORD>().map_or(0, |w| u32::from_le_bytes(*w));
                            let page = (v >> PAGE_BITS) + 1;
                            let (tag, diff) = absolute[absolute_slot(page)];
                            let absolute = (tag == page) & (diff != 0);
                            // ARM64: only whole instructions are references.
                            let predicted = if ARM {
                                absolute || arm_predicts(maps.0, base, from + j, v, shift)
                            } else {
                                relative_predicts(maps.0, from + j, v, shift) | absolute
                            };
                            usize::from(contexts[j]) + usize::from(predicted) * PLAIN_CONTEXTS
                        })
                    }
                    _ => dec.fine_until_one(&mut self.changed, (lo, hi), |j| {
                        usize::from(contexts[j % BLOCK])
                            + usize::from(predicts(maps, base, from + j, shift)) * PLAIN_CONTEXTS
                    }),
                }
                .map(|j| from + j - src);
                let contexts = classes.contexts_mut();
                for (mark, term) in marks.into_iter().zip([2, 1]) {
                    if let Some(r) = mark {
                        contexts[r] -= term;
                    }
                }
                k = from + hi - src;
            } else {
                // Near the base's ends and a zone's edges: byte by byte, to the block's end.
                let end = (from + BLOCK - src).min(len);
                one = dec.fine_until_one(&mut self.changed, (k, end), |k| {
                    let (q, p) = (src + k, at + k);
                    let before = if q > 0 { base[q - 1] } else { 0 };
                    let around = if ahead {
                        (before & 0xf0) | (base.get(q + 1).copied().unwrap_or(0) >> 4)
                    } else {
                        before
                    };
                    let period = usize::from(p == repeat1) * 2 + usize::from(p == repeat2);
                    let predicted = predicts(maps, base, q, shift);
                    usize::from(around) * 2 * PERIODS
                        + period
                        + usize::from(predicted) * PLAIN_CONTEXTS
                        + classes.at(base, q) * FLAG_CONTEXTS
                });
                k = end;
            }
            if one.is_some() {
                return one;
            }
        }
        None
    }

    fn encode_diff(&mut self, enc: &mut Encoder, base: &[u8], q: usize, diff: u8) {
        let dc = self.diff_context(base, q);
        let tree = &mut self.diff[dc];
        let mut node = 1;
        for i in (0..8).rev() {
            let bit = (diff >> i) & 1;
            enc.fine_bit(&mut tree[node], bit != 0);
            node = (node << 1) | usize::from(bit);
        }
    }

    fn decode_diff(&mut self, dec: &mut Decoder<'_>, base: &[u8], q: usize) -> Result<u8, Error> {
        let dc = self.diff_context(base, q);
        let tree = &mut self.diff[dc];
        let node = dec.fine_tree(tree, 8);
        #[allow(clippy::cast_possible_truncation)]
        match node as u8 {
            0 => Err(Error::Corrupt),
            diff => Ok(diff),
        }
    }

    /// Codes a changed byte's difference, first as "repeats `guess`" when there is one.
    fn encode_change(&mut self, enc: &mut Encoder, base: &[u8], q: usize, diff: u8, guess: u8) {
        if guess != 0 {
            enc.fine_bit(
                &mut self.same[usize::from(self.prev_changed)],
                guess == diff,
            );
            if guess == diff {
                return;
            }
        }
        self.encode_diff(enc, base, q, diff);
    }

    fn decode_change(
        &mut self,
        dec: &mut Decoder<'_>,
        base: &[u8],
        q: usize,
        guess: u8,
    ) -> Result<u8, Error> {
        if guess != 0 && dec.fine_bit(&mut self.same[usize::from(self.prev_changed)]) {
            return Ok(guess);
        }
        self.decode_diff(dec, base, q)
    }

    /// As the loop in `encode`, with clusters: outside one, the distance to the next change
    /// (or that there is none in this copy) instead of a flag per byte; inside one, flags
    /// that also know what the previous cluster changed. Kept apart so the common modes'
    /// loop stays as the compiler likes it.
    #[inline(never)]
    fn encode_clusters(
        &mut self,
        enc: &mut Encoder,
        base: &[u8],
        src: usize,
        new: &[u8],
        at: usize,
    ) {
        let source = &base[src..src + new.len()];
        let mut k = 0;
        while k < new.len() {
            let p = at + k;
            let Some(predicted) = self.predicted(p) else {
                let same = crate::encode::match_len(&new[k..], &source[k..]);
                let next = (k + same < new.len()).then_some(same);
                let predicted = self.predicted_gap(base, src + k, new.len() - k);
                if let Some(predicted) = predicted {
                    enc.fine_bit(&mut self.as_predicted, next == Some(predicted));
                }
                if predicted.is_none() || next != predicted {
                    self.gaps.encode(enc, next.map_or(0, |g| g as u64 + 1));
                }
                let Some(gap) = next else { break };
                if gap > 0 {
                    self.prev_changed = false;
                }
                k += gap;
                let diff = new[k].wrapping_sub(source[k]);
                let guess = self.cluster_lead().unwrap_or(0);
                self.encode_change(enc, base, src + k, diff, guess);
                self.record_cluster(at + k, diff);
                self.set_key(base, src + k);
                k += 1;
                continue;
            };
            self.work.cluster_bytes += 1;
            let diff = new[k].wrapping_sub(source[k]);
            let c = self.cluster_context(base, src + k, p, predicted);
            enc.fine_bit(&mut self.changed[c], diff != 0);
            if diff != 0 {
                self.encode_change(enc, base, src + k, diff, predicted);
            }
            self.record_cluster(p, diff);
            k += 1;
        }
    }

    #[inline(never)]
    fn decode_clusters(
        &mut self,
        dec: &mut Decoder<'_>,
        base: &[u8],
        src: usize,
        out: &mut [u8],
        at: usize,
    ) -> Result<(), Error> {
        let len = out.len() - at;
        let mut k = 0;
        while k < len {
            let p = at + k;
            let Some(predicted) = self.predicted(p) else {
                let predicted = self.predicted_gap(base, src + k, len - k);
                let gap = match predicted {
                    Some(gap) if dec.fine_bit(&mut self.as_predicted) => gap,
                    _ => match self.gaps.decode(dec) {
                        0 => break,
                        next => usize::try_from(next - 1).map_err(|_| Error::Corrupt)?,
                    },
                };
                if gap >= len - k {
                    return Err(Error::Corrupt);
                }
                if gap > 0 {
                    self.prev_changed = false;
                }
                k += gap;
                let guess = self.cluster_lead().unwrap_or(0);
                let diff = self.decode_change(dec, base, src + k, guess)?;
                out[at + k] = out[at + k].wrapping_add(diff);
                self.record_cluster(at + k, diff);
                self.set_key(base, src + k);
                k += 1;
                continue;
            };
            let changed = if self.prev_changed {
                self.work.cluster_bytes += 1;
                let c = self.cluster_context(base, src + k, p, predicted);
                dec.fine_bit(&mut self.changed[c])
            } else {
                let end = (self.cluster_start + CLUSTER_SPAN - at).min(len);
                let Some(one) = self.cluster_run(dec, base, (src, at), k, end) else {
                    self.work.cluster_bytes += (end - k) as u64;
                    k = end;
                    continue;
                };
                self.work.cluster_bytes += (one - k + 1) as u64;
                k = one;
                true
            };
            let p = at + k;
            let mut diff = 0;
            if changed {
                let predicted = self.prev_cluster[p - self.cluster_start];
                diff = self.decode_change(dec, base, src + k, predicted)?;
                out[p] = out[p].wrapping_add(diff);
            }
            self.record_cluster(p, diff);
            k += 1;
        }
        Ok(())
    }

    /// As [`Approx::unchanged_run`], inside the open cluster up to copy offset `end`.
    #[inline(never)]
    fn cluster_run(
        &mut self,
        dec: &mut Decoder<'_>,
        base: &[u8],
        (src, at): (usize, usize),
        k: usize,
        end: usize,
    ) -> Option<usize> {
        let [c0, c1, c2] = self.changes;
        // Output positions where the gap since the last change repeats one of the last two.
        let (repeat1, repeat2) = (2 * c0 - c1, c0 + c1 - c2);
        let (ahead, start) = (self.ahead, self.cluster_start);
        let (prev, history) = (&self.prev_cluster, &self.history);
        dec.fine_until_one(&mut self.changed, (k, end), |k| {
            let (q, p) = (src + k, at + k);
            let before = if q > 0 { base[q - 1] } else { 0 };
            let around = if ahead {
                (before & 0xf0) | (base.get(q + 1).copied().unwrap_or(0) >> 4)
            } else {
                before
            };
            let period = usize::from(p == repeat1) * 2 + usize::from(p == repeat2);
            let offset = (p - start) % CLUSTER_SPAN;
            (usize::from(around) * 2 * PERIODS + period) * CLUSTER_STATES
                + (usize::from(history[offset]) << 1)
                + usize::from(prev[offset] != 0)
        })
    }
}

/// Whether the maps predict a change of the base word at `q` on a copy with `shift`.
/// Without branches: `relative` ends with an entry that is never set, for targets outside.
#[inline(always)]
#[allow(clippy::needless_bitwise_bool)]
fn predicts(
    (relative, absolute, arm): (&[u64], &[(u32, u32)], bool),
    base: &[u8],
    q: usize,
    shift: u32,
) -> bool {
    let Some(word) = base.get(q..).and_then(<[u8]>::first_chunk::<WORD>) else {
        return false;
    };
    let v = u32::from_le_bytes(*word);
    let page = (v >> PAGE_BITS) + 1;
    let (tag, diff) = absolute.get(absolute_slot(page)).copied().unwrap_or_default();
    let absolute = (tag == page) & (diff != 0);
    if arm {
        // Only whole instructions are references.
        return absolute || arm_predicts(relative, base, q, v, shift);
    }
    relative_predicts(relative, q, v, shift) | absolute
}

/// The relative part of [`predicts`] for ARM64 code: only whole instructions are references.
#[inline(always)]
fn arm_predicts(relative: &[u64], base: &[u8], q: usize, v: u32, shift: u32) -> bool {
    q.is_multiple_of(WORD) && arm_reads(v) && arm_predict(relative, base, q, v, shift).is_some()
}

/// The relative part of [`predicts`] for x86-64 code, for the word `v` at `q`.
#[inline(always)]
#[allow(clippy::needless_bitwise_bool)]
fn relative_predicts(relative: &[u64], q: usize, v: u32, shift: u32) -> bool {
    #[allow(clippy::cast_possible_wrap)]
    let target = (q + WORD).wrapping_add_signed(v as i32 as isize);
    let outside = relative.len().saturating_sub(1);
    let entry = relative.get((target >> PAGE_BITS).min(outside)).copied().unwrap_or(0);
    #[allow(clippy::cast_possible_truncation)]
    {
        (entry != 0) & ((entry.wrapping_sub(1)) as u32 != shift)
    }
}

/// Whether a nonzero correction is negative, and its magnitude.
/// ARM64 PC-relative reference fields: B/BL imm26, B.cond/CBZ/CBNZ imm19, TBZ/TBNZ imm14
/// (in words), ADRP imm21 (in pages).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ArmRef {
    Imm26,
    Imm19,
    Imm14,
    Adrp,
}

/// The low 32 bits of `x`, as two's complement.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
const fn low32(x: i64) -> u32 {
    x as u32
}

/// The shift of the target of the ARM64 branch at base position `q` whose word changes by
/// `d` on a copy with `shift` (none for other words).
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn arm_target_shift(base: &[u8], q: usize, d: u32, shift: u32) -> Option<u32> {
    let v = read_word(base, q);
    let (kind, delta) = arm_delta(q, v, v.wrapping_add(d))?;
    (kind != ArmRef::Adrp).then(|| low32(delta.wrapping_mul(4)).wrapping_add(shift))
}

/// The difference of the ARM64 branch word at base position `q` whose target moved by
/// `target` on a copy with `shift` (none if no branch there can).
pub(crate) fn arm_shift_word(base: &[u8], q: usize, target: u32, shift: u32) -> Option<u32> {
    let v = read_word(base, q);
    let kind = arm_ref(q, v).filter(|&k| k != ArmRef::Adrp)?;
    let moved = target.wrapping_sub(shift).cast_signed();
    (moved % 4 == 0).then(|| arm_with(kind, v, i64::from(moved / 4)).wrapping_sub(v))
}

/// Which byte (1–4) of a 32-bit reference field in the x86-64 code ranges `code` of `base`
/// position `q` is, or 0.
#[cfg(test)]
pub(crate) fn field_class(base: &[u8], code: &[(usize, usize)], q: usize) -> usize {
    let Some(&(start, _)) = code.iter().find(|r| (r.0..r.1).contains(&q)) else {
        return 0;
    };
    class_in(base, start, q, crate::filter::x86_target_end(base))
}

/// [`field_end_in`] of the code ranges `code` themselves (the tests).
#[cfg(test)]
pub(crate) fn field_end(base: &[u8], (code, targets): (&[(usize, usize)], usize), q: usize) -> Option<usize> {
    field_end_in(base, (&zones(code), targets), q)
}

/// Where the 32-bit reference field of the x86-64 code ranges of `base` (their [`zones`];
/// targets before `targets`) that position `q` lies in ends, if it does, no further than its
/// code range or the next one's start: every position from `q` up to there has a nonzero
/// [`field_class`].
#[inline]
pub(crate) fn field_end_in(base: &[u8], (zones, targets): (&[(usize, usize)], usize), q: usize) -> Option<usize> {
    // Outside the code the start is `usize::MAX`: class 0.
    let (start, end) = zone_of(zones, q);
    match class_in(base, start, q, targets) {
        0 => None,
        class => Some((q + 5 - class).min(end)),
    }
}

/// The code ranges `code` (start before end) as [`Classes`] and [`field_end_in`] look them up,
/// built once a base in n log n (C26, sweep W033/W034: crafted images name a range up to 65,535
/// times, and each lookup walked them all): zones in order of their ends (the last at
/// `usize::MAX`; a zone may be listed more than once), each with the start of the first listed
/// range that holds it (`usize::MAX`: none). A zone ends where that range ends or another starts, so the zone of `q` gives what
/// [`field_class`] takes from the ranges: the first that holds `q`, and the next start after
/// `q`. None for no ranges.
#[inline(never)]
pub(crate) fn zones(code: &[(usize, usize)]) -> Vec<(usize, usize)> {
    // Where zones may start: 0 and each range's ends, twice over, plus one where no range starts
    // (positions are below `isize::MAX`). Pieces from a point to the next are empty between equal
    // points, and alike: each range holds all or none of them.
    let mut points: Vec<usize> = code.iter().flat_map(|&(start, end)| [1, start << 1, end << 1 | 1]).collect();
    crate::sort_indices(&mut points);
    let at = |p: usize| points.partition_point(|&x| x >> 1 < p);
    // Per piece: the first listed range holding it, by painting the pieces each range holds in
    // list order, and the next piece not painted (paths halved).
    let mut zones: Vec<(usize, usize)> = (0..points.len()).map(|i| (usize::MAX, i)).collect();
    for (k, &(start, end)) in code.iter().enumerate() {
        let (mut i, end) = (at(start), at(end));
        loop {
            while zones[i].1 != i {
                zones[i].1 = zones[zones[i].1].1;
                i = zones[i].1;
            }
            if i >= end {
                break;
            }
            zones[i] = (k, i + 1);
        }
    }
    // Each piece's zone, by the next start after it: the ends increase, and the pieces of one
    // zone are alike.
    let mut after = usize::MAX;
    for (zone, &p) in zones.iter_mut().zip(&points).rev() {
        *zone = code.get(zone.0).map_or((usize::MAX, after), |&(start, end)| (start, end.min(after)));
        if p & 1 == 0 {
            after = p >> 1;
        }
    }
    zones
}

/// The zone of [`zones`] that holds `q` (the first one ending after it): the start of the first
/// code range holding it (`usize::MAX`: none), and where the zone ends.
#[inline(never)]
fn zone_of(zones: &[(usize, usize)], q: usize) -> (usize, usize) {
    zones.get(zones.partition_point(|z| z.1 <= q)).copied().unwrap_or((usize::MAX, usize::MAX))
}

/// The flag class of base position `q` in the code ranges `code`: [`arm_class`] on ARM64
/// bases, else [`field_class`].
#[cfg(test)]
fn class_of(base: &[u8], code: &[(usize, usize)], arm: bool, q: usize) -> usize {
    if !arm {
        field_class(base, code, q)
    } else if code.iter().any(|r| (r.0..r.1).contains(&q)) {
        arm_class(base, q)
    } else {
        0
    }
}

/// The flag class of base position `q` in ARM64 code, by the instruction word it is in and
/// its place there (`q mod 4`): 1 to 4 in a word that is no reference, 5 to 8 in a branch (B,
/// BL, B.cond, CBZ, CBNZ, TBZ, TBNZ), 9 to 12 in an ADRP; 0 if the word is not all in the base.
#[inline]
fn arm_class(base: &[u8], q: usize) -> usize {
    let w = q & !(WORD - 1);
    base.get(w..).and_then(<[u8]>::first_chunk::<WORD>).map_or(0, |v| arm_kind(u32::from_le_bytes(*v)) as usize + q % WORD)
}

/// [`arm_class`] of the first byte of the instruction word `v`, without branches: the masks
/// of [`arm_ref`].
#[allow(clippy::needless_bitwise_bool)]
fn arm_kind(v: u32) -> u32 {
    let branch = (v & 0x7c00_0000 == 0x1400_0000)
        | (v & 0xff00_0010 == 0x5400_0000)
        | (v & 0x7e00_0000 == 0x3400_0000)
        | (v & 0x7e00_0000 == 0x3600_0000);
    let adrp = v & 0x9f00_0000 == 0x9000_0000;
    1 + 4 * u32::from(branch) + 8 * u32::from(adrp)
}


/// [`field_class`] for `q` inside the code range that starts at `start`.
#[inline(always)]
fn class_in(base: &[u8], start: usize, q: usize, end: usize) -> usize {
    let mut k = 0;
    while k < 4 && q > start + k {
        if FIELD_LEAD[usize::from(base[q - k - 1])] && crate::filter::x86_field_at(base, q - k, end) {
            return k + 1;
        }
        k += 1;
    }
    0
}

/// The bytes that can come right before a reference field: E8, E9, the second byte of a
/// conditional jump, and RIP-relative `ModRM` bytes.
pub(crate) const FIELD_LEAD: [bool; 256] = {
    let mut lead = [false; 256];
    let mut b = 0;
    while b < 256 {
        lead[b] = b == 0xe8 || b == 0xe9 || (b >= 0x80 && b <= 0x8f) || b & 0xc7 == 5;
        b += 1;
    }
    lead
};

/// Field classes ([`Classes::at`]) over a stretch of base positions.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Zone {
    /// Outside every code range: class 0.
    Plain,
    /// In a code range.
    Code,
}

/// Base positions whose flag contexts [`Classes::block_contexts`] works out at once.
const BLOCK: usize = 64;

/// [`field_class`] along increasing positions, remembering the code range the last one was in.
struct Classes<'c> {
    /// The base position of the block [`Classes::block_contexts`] worked out last, plus one
    /// (0: none), and its contexts.
    block: usize,
    contexts: [u16; BLOCK],
    /// The [`zones`] of the code ranges.
    code: Option<&'c [(usize, usize)]>,
    /// Whether the code is ARM64 ([`arm_class`]), else x86-64.
    arm: bool,
    /// Where x86-64 reference targets may lie ([`crate::filter::x86_target_end`]).
    end: usize,
    /// The last zone found: its kind, the start and end of its zone of the code, and the
    /// positions it was found for.
    zone: (Zone, (usize, usize), (usize, usize)),
    /// The zone of the code of the last position asked for (its first range's start), and the
    /// positions from it on in that zone.
    range: (usize, usize),
    span: (usize, usize),
    /// Bit k: a field starts k bytes before the last position asked for.
    starts: u8,
    last: usize,
    /// The code block whose field starts [`Classes::add_fields`] found last (its base position
    /// plus one), and they (bit j: at its position j).
    fields: (usize, u64),
}

#[cfg(test)]
impl Classes<'static> {
    /// [`Classes::over`] the code ranges `code` themselves (the tests: their zones are kept for
    /// the rest of the run, a few bytes).
    fn new(code: Option<&[(usize, usize)]>, arm: bool, end: usize) -> Self {
        Self::over(code.map(|code| &*zones(code).leak()), arm, end)
    }
}

impl<'c> Classes<'c> {
    /// The classes in the code of the [`zones`] `code`.
    fn over(code: Option<&'c [(usize, usize)]>, arm: bool, end: usize) -> Self {
        Self {
            code,
            arm,
            end,
            block: 0,
            contexts: [0; BLOCK],
            zone: (Zone::Plain, (0, 0), (0, 0)),
            range: (0, 0),
            span: (0, 0),
            starts: 0,
            last: usize::MAX,
            fields: (0, 0),
        }
    }

    /// The zone at `q` and where it ends at the latest. As [`field_class`], a position is in
    /// the first code range that holds it.
    fn zone(&mut self, q: usize) -> (Zone, usize) {
        let Some(code) = self.code else {
            return (Zone::Plain, usize::MAX);
        };
        let (zone, _, (from, end)) = self.zone;
        if (from..end).contains(&q) {
            return (zone, end);
        }
        let r = zone_of(code, q);
        self.zone = (if r.0 == usize::MAX { Zone::Plain } else { Zone::Code }, r, (q, r.1));
        (self.zone.0, r.1)
    }

    /// [`Approx::context`] after an unchanged byte, less the period term, for the block of
    /// base positions that holds `q`, the base byte(s) around as `high` and `low` select: if
    /// the block lies in the zone at `q` (which ends at `end`) with a base byte before and after
    /// it, and in a [`Zone::Code`] from its fifth byte on, with six base bytes before it and
    /// three after. Positions asked for only increase, so a block of the plain zone may start
    /// in the code before it. Fields are tested only after a byte that can lead one.
    #[inline]
    fn block_contexts(&mut self, base: &[u8], q: usize, end: usize, around: (u8, u8)) -> Option<&mut [u16; BLOCK]> {
        // A block worked out before fit the zone of a position before `q`, which is the zone at `q`.
        if self.block == q / BLOCK * BLOCK + 1 {
            return Some(&mut self.contexts);
        }
        self.new_block(base, q, end, around)
    }

    /// [`Classes::block_contexts`] of a block not worked out last.
    #[inline(never)]
    fn new_block(&mut self, base: &[u8], q: usize, end: usize, (high, low): (u8, u8)) -> Option<&mut [u16; BLOCK]> {
        let from = q / BLOCK * BLOCK;
        let code = self.zone.0 == Zone::Code && self.code.is_some();
        let fits = if code {
            from >= (self.zone.1.0 + 4).max(6) && from + BLOCK + 3 <= base.len()
        } else {
            from > 0 && from + BLOCK < base.len()
        };
        if !fits || from + BLOCK > end {
            return None;
        }
        let (Some(before), Some(after)) = (base[from - 1..].first_chunk::<BLOCK>(), base[from + 1..].first_chunk::<BLOCK>()) else {
            return None;
        };
        self.block = from + 1;
        for ((c, &b), &a) in self.contexts.iter_mut().zip(before).zip(after) {
            // At most 255 * 8.
            #[allow(clippy::cast_possible_truncation)]
            {
                *c = u16::from((b & high) | ((a >> 4) & low)) * (2 * PERIODS) as u16;
            }
        }
        if code && self.arm {
            // The classes of the block's bytes ([`arm_class`]), a word at a time.
            let words = base[from..].first_chunk::<BLOCK>().unwrap_or(after);
            for (word, contexts) in words.as_chunks::<WORD>().0.iter().zip(self.contexts.as_chunks_mut::<WORD>().0) {
                let kind = arm_kind(u32::from_le_bytes(*word));
                for (c, place) in contexts.iter_mut().zip(0..) {
                    // At most 255 * 8 + 12 * 4096.
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        *c += ((kind + place) * FLAG_CONTEXTS as u32) as u16;
                    }
                }
            }
        } else if code {
            self.add_fields(base, from);
        }
        Some(&mut self.contexts)
    }

    /// The contexts [`Classes::block_contexts`] worked out last.
    fn contexts_mut(&mut self) -> &mut [u16; BLOCK] {
        &mut self.contexts
    }

    /// Adds the field classes to the contexts of the code block at `from`: on the four bytes
    /// from a field's start on, one plus the distance to the nearest start before.
    #[allow(clippy::needless_bitwise_bool)]
    fn add_fields(&mut self, base: &[u8], from: usize) {
        let len = self.end;
        // The bytes from - 6 to from + BLOCK + 3, which the block's fields and those of the three
        // positions before it are tested on (the caller checked that they are in the base).
        let Some(bytes) = base.get(from - 6..).and_then(<[u8]>::first_chunk::<{ BLOCK + 9 }>) else {
            return;
        };
        // Whether a field starts at position from - 3 + i.
        let field = |i: usize| {
            let window = bytes[i % (BLOCK + 3)..].first_chunk::<7>().copied().unwrap_or_default();
            crate::filter::x86_field_in(&window, from - 3 + i, len)
        };
        // Bit j: whether a field can, then does, start at position from + j.
        let mut fields = bytes[4..].first_chunk::<{ BLOCK + 1 }>().map_or(0, lead_mask);
        let mut leads = fields;
        while leads != 0 {
            let j = leads.trailing_zeros() as usize;
            leads &= leads - 1;
            fields &= !(u64::from(!field(j + 3)) << j);
        }
        // Bit j: whether a field starts at position from - 3 + j (the last three of the code
        // block before, if it was the last one).
        let early = if self.fields.0 + BLOCK == from + 1 {
            self.fields.1 >> (BLOCK - 3)
        } else {
            (0..3)
                .filter(|&j| can_lead(bytes[1 + j], bytes[2 + j]))
                .fold(0, |bits, j| bits | u64::from(field(j)) << j)
        };
        self.fields = (from + 1, fields);
        // Bit i: whether a field starts at position from - 3 + i. Nearer starts come later and
        // overwrite; the contexts hold no class before (they are below FLAG_CONTEXTS).
        let mut starts = u128::from(early) | u128::from(fields) << 3;
        while starts != 0 {
            let start = starts.trailing_zeros() as usize;
            starts &= starts - 1;
            for (k, class) in (1..=4).enumerate() {
                if let Some(c) = self.contexts.get_mut((start + k).wrapping_sub(3)) {
                    // At most 255 * 8 + 4 * 4096.
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        *c = (*c & (FLAG_CONTEXTS as u16 - 1)) + class * FLAG_CONTEXTS as u16;
                    }
                }
            }
        }
    }

    /// Whether a field starts at `f`, inside the code range that starts at `start`.
    #[inline(always)]
    fn starts_at(base: &[u8], (start, end): (usize, usize), f: usize) -> bool {
        f > start
            && base.get(f - 1).is_some_and(|&lead| FIELD_LEAD[usize::from(lead)])
            && crate::filter::x86_field_at(base, f, end)
    }

    /// Finds the code range of `q` for [`Classes::at`]: the first range that holds it, as
    /// `field_class` (FORMAT.md; with overlapping ranges, crafted images, the range found last was
    /// kept for positions an earlier listed range also holds), and the positions from `q` on where
    /// it stays the first (its zone). False where no range holds `q`. Out of line: a cold path of
    /// a function inlined into every context loop.
    #[inline(never)]
    fn find(&mut self, q: usize) -> bool {
        let Some(code) = self.code else { return false };
        let r = zone_of(code, q);
        if r.0 == usize::MAX {
            return false;
        }
        self.range = r;
        self.span = (q, r.1);
        self.last = usize::MAX;
        true
    }

    /// The field class of `q`: along increasing positions each is tested once as a field start.
    #[inline(always)]
    fn at(&mut self, base: &[u8], q: usize) -> usize {
        if self.code.is_none() || !(self.span.0..self.span.1).contains(&q) && !self.find(q) {
            return 0;
        }
        if self.arm {
            return arm_class(base, q);
        }
        let start = (self.range.0, self.end);
        if q.wrapping_sub(self.last).wrapping_sub(1) < 4 {
            // A few positions on: each one in between is tested once.
            for f in self.last + 1..=q {
                self.starts = ((self.starts << 1) | u8::from(Self::starts_at(base, start, f))) & 0xf;
            }
        } else if q != self.last {
            self.starts = 0;
            for k in (0..4).rev() {
                let here = q >= k && Self::starts_at(base, start, q - k);
                self.starts = (self.starts << 1) | u8::from(here);
            }
        }
        self.last = q;
        if self.starts == 0 {
            0
        } else {
            self.starts.trailing_zeros() as usize + 1
        }
    }
}

/// Whether a reference field can start after the bytes `prev` and `b`: `b` is a
/// [`FIELD_LEAD`], and a conditional jump's second byte comes after 0F.
fn can_lead(prev: u8, b: u8) -> bool {
    FIELD_LEAD[usize::from(b)] && (b & 0xf0 != 0x80 || prev == 0x0f)
}

/// Bit j: [`can_lead`] of `bytes[j]` and `bytes[j + 1]`, sixteen bytes at a time (in code most
/// bytes 80-8F are opcodes of moves and arithmetic, not after 0F).
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
#[inline]
#[allow(unsafe_code)]
fn lead_mask(bytes: &[u8; BLOCK + 1]) -> u64 {
    // SAFETY: built only where the target enables SSE2 (every x86-64 OS target does).
    unsafe { lead_mask_sse2(bytes) }
}

/// Without SSE2 (other targets, and x86-64 without it: soft-float bare metal), the portable form.
#[cfg(not(all(target_arch = "x86_64", target_feature = "sse2")))]
use lead_mask_swar as lead_mask;

/// See [`lead_mask`].
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
#[target_feature(enable = "sse2")]
fn lead_mask_sse2(bytes: &[u8; BLOCK + 1]) -> u64 {
    use core::arch::x86_64::{__m128i, _mm_and_si128, _mm_cmpeq_epi8, _mm_movemask_epi8, _mm_or_si128, _mm_set_epi64x, _mm_set1_epi8};
    let word = |at: usize| bytes[at..].first_chunk::<8>().map_or(0, |w| i64::from_le_bytes(*w));
    let load = |at: usize| _mm_set_epi64x(word(at + 8), word(at));
    #[allow(clippy::cast_possible_wrap)] // byte values as SSE2 takes them
    let set = |b: u8| _mm_set1_epi8(b as i8);
    let is = |x: __m128i, keep: u8, value: u8| _mm_cmpeq_epi8(_mm_and_si128(x, set(keep)), set(value));
    let mut mask = 0;
    for k in 0..BLOCK / 16 {
        let (prev, x) = (load(16 * k), load(16 * k + 1));
        let jumps = _mm_and_si128(is(x, 0xf0, 0x80), is(prev, 0xff, 0x0f));
        let leads = _mm_or_si128(_mm_or_si128(is(x, 0xfe, 0xe8), jumps), is(x, 0xc7, 0x05));
        #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)] // sixteen bits
        let bits = u64::from(_mm_movemask_epi8(leads) as u16);
        mask |= bits << (16 * k);
    }
    mask
}

/// [`lead_mask`] eight bytes at a time, without SSE2.
#[cfg(any(test, not(all(target_arch = "x86_64", target_feature = "sse2"))))]
fn lead_mask_swar(bytes: &[u8; BLOCK + 1]) -> u64 {
    const ONES: u64 = u64::from_le_bytes([1; 8]);
    // The top bit of each byte of `x` that is zero.
    let zeros = |x: u64| !((x & (0x7f * ONES)).wrapping_add(0x7f * ONES) | x | (0x7f * ONES));
    let mut mask = 0;
    for i in 0..BLOCK / 8 {
        let word = |at: usize| bytes[at..].first_chunk::<8>().map_or(0, |w| u64::from_le_bytes(*w));
        let (prev, w) = (word(8 * i), word(8 * i + 1));
        let leads = zeros((w & (0xfe * ONES)) ^ (0xe8 * ONES))
            | (zeros((w & (0xf0 * ONES)) ^ (0x80 * ONES)) & zeros(prev ^ (0x0f * ONES)))
            | zeros((w & (0xc7 * ONES)) ^ (0x05 * ONES));
        // Each byte's top bit gathered into bit 56 + its index.
        mask |= ((leads >> 7).wrapping_mul(0x0102_0408_1020_4080) >> 56) << (8 * i);
    }
    mask
}

/// Flag contexts per field class: outside a field, or on its first to fourth byte.
const FIELD_CLASSES: usize = 5;
/// The same for [`arm_class`].
const ARM_CLASSES: usize = 13;

pub(crate) fn is_arm64(base: &[u8]) -> bool {
    let elf = base.len() >= 20
        && base[..4] == *b"\x7fELF"
        && base[4] == 2
        && base[5] == 1
        && u16::from_le_bytes([base[18], base[19]]) == 183;
    let macho = base.len() >= 8
        && base[..4] == [0xcf, 0xfa, 0xed, 0xfe]
        && base[4..8] == [0x0c, 0x00, 0x00, 0x01];
    elf || macho
}

/// The reference kind of the instruction word `v` at base position `q`, if any.
fn arm_ref(q: usize, v: u32) -> Option<ArmRef> {
    if !q.is_multiple_of(WORD) {
        None
    } else if v & 0x7c00_0000 == 0x1400_0000 {
        Some(ArmRef::Imm26)
    } else if v & 0xff00_0010 == 0x5400_0000 || v & 0x7e00_0000 == 0x3400_0000 {
        Some(ArmRef::Imm19)
    } else if v & 0x7e00_0000 == 0x3600_0000 {
        Some(ArmRef::Imm14)
    } else if v & 0x9f00_0000 == 0x9000_0000 {
        Some(ArmRef::Adrp)
    } else {
        None
    }
}

/// The field's bit width and its mask in the word.
const fn arm_field(kind: ArmRef) -> (u32, u32) {
    match kind {
        ArmRef::Imm26 => (26, 0x03ff_ffff),
        ArmRef::Imm19 => (19, 0x7ffff << 5),
        ArmRef::Imm14 => (14, 0x3fff << 5),
        ArmRef::Adrp => (21, (0x7ffff << 5) | (3 << 29)),
    }
}

/// The signed immediate of the reference word `v`.
fn arm_imm(kind: ArmRef, v: u32) -> i64 {
    let (bits, _) = arm_field(kind);
    let raw = match kind {
        ArmRef::Imm26 => v & 0x03ff_ffff,
        ArmRef::Imm19 => (v >> 5) & 0x7ffff,
        ArmRef::Imm14 => (v >> 5) & 0x3fff,
        ArmRef::Adrp => (((v >> 5) & 0x7ffff) << 2) | ((v >> 29) & 3),
    };
    i64::from((raw << (32 - bits)).cast_signed() >> (32 - bits))
}

/// `v` with its immediate moved by `delta`, wrapping within the field.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn arm_with(kind: ArmRef, v: u32, delta: i64) -> u32 {
    let (bits, mask) = arm_field(kind);
    let raw = (arm_imm(kind, v) + delta) as u32 & ((1u32 << bits) - 1);
    let field = match kind {
        ArmRef::Imm26 => raw,
        ArmRef::Imm19 | ArmRef::Imm14 => raw << 5,
        ArmRef::Adrp => ((raw >> 2) << 5) | ((raw & 3) << 29),
    };
    (v & !mask) | field
}

/// The kind of reference whose immediate alone changes from `v` (at base position `q`) to
/// `w`, and by how much (wrapping within the field).
fn arm_delta(q: usize, v: u32, w: u32) -> Option<(ArmRef, i64)> {
    let kind = arm_ref(q, v)?;
    let (bits, mask) = arm_field(kind);
    if v & !mask != w & !mask {
        return None;
    }
    let delta = arm_imm(kind, w) - arm_imm(kind, v);
    let half = 1i64 << (bits - 1);
    Some((kind, (delta + half).rem_euclid(1 << bits) - half))
}

/// The base page `q` lies in once moved by `shift` (wrapping), minus the one it lies in.
#[allow(clippy::cast_possible_wrap)]
fn page_moved(q: usize, shift: u32) -> i64 {
    let moved = (q as i64).wrapping_add(i64::from(shift.cast_signed()));
    (moved >> PAGE_BITS) - ((q as i64) >> PAGE_BITS)
}

/// The target of the reference word `v` at `q` and the map entry index for it: a byte
/// position's page, or (ADRP) a page in the second half of the map.
#[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
fn arm_slot(map_len: usize, q: usize, v: u32) -> Option<(ArmRef, usize)> {
    let kind = arm_ref(q, v)?;
    let pages = map_len / 2;
    let imm = arm_imm(kind, v);
    let page = if kind == ArmRef::Adrp {
        ((q >> PAGE_BITS) as i64).checked_add(imm)?
    } else {
        (q as i64).checked_add(imm * 4)? >> PAGE_BITS
    };
    // The last entry of each half stays unset: it stands for all targets outside.
    let page = usize::try_from(page).ok().filter(|&p| p < pages - 1)?;
    Some((kind, if kind == ArmRef::Adrp { pages + page } else { page }))
}

/// Whether the instruction word `v` is one [`arm_predict`] can predict a change of: a
/// reference ([`arm_ref`]) or a page offset ([`arm_lo12`]).
#[allow(clippy::needless_bitwise_bool)]
fn arm_reads(v: u32) -> bool {
    (v & 0x7c00_0000 == 0x1400_0000)
        | (v & 0xff00_0010 == 0x5400_0000)
        | (v & 0x7c00_0000 == 0x3400_0000)
        | (v & 0x9f00_0000 == 0x9000_0000)
        | (v & 0xffc0_0000 == 0x9100_0000)
        | (v & 0x3f00_0000 == 0x3900_0000)
}

/// Words an ADRP's page offset may follow it by.
const ADRP_REACH: usize = 4;

/// The page offset the word `v` at `q` adds to an ADRP's page (an ADD or a load or store
/// with an unsigned offset), its scale, and the register it reads.
fn arm_lo12(q: usize, v: u32) -> Option<(u32, u32, u32)> {
    if !q.is_multiple_of(WORD) {
        return None;
    }
    let scale = if v & 0xffc0_0000 == 0x9100_0000 {
        0
    } else if v & 0x3f00_0000 == 0x3900_0000 {
        v >> 30
    } else {
        return None;
    };
    Some(((v >> 10) & 0xfff, scale, (v >> 5) & 31))
}

/// For the page-offset word `v` at `q`: the ADRP before it that sets its register, and the
/// target they form in the base.
#[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
fn arm_pair_before(base: &[u8], q: usize, v: u32) -> Option<(usize, i64)> {
    let (imm12, scale, rn) = arm_lo12(q, v)?;
    (1..=ADRP_REACH).find_map(|j| {
        let q1 = q.checked_sub(j * WORD)?;
        let w = read_word(base, q1);
        (arm_ref(q1, w) == Some(ArmRef::Adrp) && w & 31 == rn).then(|| {
            let page = ((q1 >> PAGE_BITS) as i64) + arm_imm(ArmRef::Adrp, w);
            (q1, (page << PAGE_BITS) + i64::from(imm12 << scale))
        })
    })
}

/// For the ADRP word `v` at `q`: the target it forms with the page-offset word after it.
fn arm_pair_after(base: &[u8], q: usize, v: u32) -> Option<i64> {
    let rd = v & 31;
    (1..=ADRP_REACH).find_map(|j| {
        let q2 = q + j * WORD;
        let w = base.get(q2..q2 + WORD).map(|_| read_word(base, q2))?;
        arm_lo12(q2, w)
            .filter(|&(_, _, rn)| rn == rd)
            .and_then(|_| arm_pair_before(base, q2, w))
            .filter(|&(q1, _)| q1 == q)
            .map(|(_, target)| target)
    })
}

/// The byte-shift entry of the map for target `target`, if any.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn byte_shift(map: &[u64], target: i64) -> Option<u32> {
    let pages = map.len() / 2;
    let page = usize::try_from(target >> PAGE_BITS).ok().filter(|&p| p < pages - 1)?;
    let entry = map[page];
    (entry != 0).then(|| (entry - 1) as u32)
}

/// The difference the map predicts for the ARM64 reference word `v` at `q` on a copy with
/// `shift`, if it predicts a change.
#[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
pub(crate) fn arm_predict(map: &[u64], base: &[u8], q: usize, v: u32, shift: u32) -> Option<u32> {
    let w = if let Some((imm12, scale, _)) = arm_lo12(q, v) {
        let (_, target) = arm_pair_before(base, q, v)?;
        let moved = target + i64::from(byte_shift(map, target)?.cast_signed());
        let lo12 = (moved & 0xfff) as u32;
        if lo12 & ((1 << scale) - 1) != 0 {
            return None;
        }
        let _ = imm12;
        (v & !(0xfff << 10)) | ((lo12 >> scale) << 10)
    } else {
        let (kind, slot) = arm_slot(map.len(), q, v)?;
        let delta = if kind == ArmRef::Adrp {
            let exact = arm_pair_after(base, q, v).and_then(|target| {
                let moved = target + i64::from(byte_shift(map, target)?.cast_signed());
                let here = (q as i64 + i64::from(shift.cast_signed())) >> PAGE_BITS;
                Some((moved >> PAGE_BITS) - here - arm_imm(kind, v))
            });
            if let Some(delta) = exact {
                delta
            } else {
                let entry = map[slot];
                if entry == 0 {
                    return None;
                }
                #[allow(clippy::cast_possible_truncation)]
                let moved = (entry - 1) as u32;
                i64::from(moved.cast_signed()) - page_moved(q, shift)
            }
        } else {
            let entry = map[slot];
            if entry == 0 {
                return None;
            }
            #[allow(clippy::cast_possible_truncation)]
            let moved = (entry - 1) as u32;
            let bytes = moved.wrapping_sub(shift).cast_signed();
            if bytes % 4 != 0 {
                return None;
            }
            i64::from(bytes / 4)
        };
        arm_with(kind, v, delta)
    };
    let d = w.wrapping_sub(v);
    (d != 0).then_some(d)
}

/// Learns from the ARM64 word `v` at `q` that changed by `d` on a copy with `shift`; `adrp`
/// is the last ADRP learned from (base position, new word). Returns this one if it is an
/// ADRP.
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
pub(crate) fn arm_learn(
    map: &mut [u64],
    base: &[u8],
    q: usize,
    (v, d, shift): (u32, u32, u32),
    adrp: (usize, u32),
) -> Option<(usize, u32)> {
    let w = v.wrapping_add(d);
    if let Some((_, scale, _)) = arm_lo12(q, v) {
        let (q1, target) = arm_pair_before(base, q, v)?;
        if v & !(0xfff << 10) != w & !(0xfff << 10) {
            return None;
        }
        let new_adrp = if adrp.0 == q1 { adrp.1 } else { read_word(base, q1) };
        let here = (q1 as i64 + i64::from(shift.cast_signed())) >> PAGE_BITS;
        let page = here + arm_imm(ArmRef::Adrp, new_adrp);
        let moved = (page << PAGE_BITS) + i64::from(((w >> 10) & 0xfff) << scale);
        let pages = map.len() / 2;
        let slot = usize::try_from(target >> PAGE_BITS).ok().filter(|&p| p < pages - 1)?;
        map[slot] = u64::from(low32(moved - target)) + 1;
        return None;
    }
    let (kind, delta) = arm_delta(q, v, w)?;
    let (_, slot) = arm_slot(map.len(), q, v)?;
    if kind == ArmRef::Adrp {
        map[slot] = u64::from(low32(delta + page_moved(q, shift))) + 1;
        return Some((q, w));
    }
    map[slot] = u64::from(low32(delta * 4).wrapping_add(shift)) + 1;
    None
}

fn split_correction(correction: u32) -> (bool, u32) {
    let signed = correction.cast_signed();
    (signed < 0, signed.unsigned_abs())
}

fn absolute_slot(page: u32) -> usize {
    (page.wrapping_mul(0x9E37_79B1) >> (32 - ABS_BITS)) as usize
}

/// Byte frequencies over up to 64 spread 1 KiB chunks of `data`.
fn sample_byte_counts(data: &[u8]) -> [u32; 256] {
    let mut counts = [0u32; 256];
    let step = (data.len() / 1024 / 64).max(1);
    for chunk in data.chunks(1024).step_by(step) {
        for &b in chunk {
            counts[usize::from(b)] += 1;
        }
    }
    counts
}

/// The first `m` in `from..end` where `base[m - KEY_SIDE..m + KEY_SIDE]` is `key`, searching
/// for its byte `pivot` (the rarest stops least often; any finds the same match); else how
/// often it stopped.
fn find_key(base: &[u8], key: [u8; 2 * KEY_SIDE], pivot: usize, from: usize, end: usize) -> Result<usize, usize> {
    let (mut m, mut stops) = (from, 0);
    while m < end {
        let at = m - KEY_SIDE + pivot;
        let Some(skip) = find_byte(&base[at..end - KEY_SIDE + pivot], key[pivot]) else {
            break;
        };
        m += skip;
        if base[m - KEY_SIDE..m + KEY_SIDE] == key {
            return Ok(m);
        }
        m += 1;
        stops += 1;
    }
    Err(stops)
}

/// The base's keys ([`KEY_SIDE`] bytes either side of a position) from `lo` to `hi`: each
/// position linked to the next with the same hash, through a ring of slots (position modulo
/// the ring), so a key is found from where it was taken.
#[derive(Debug)]
struct KeyIndex {
    lo: usize,
    hi: usize,
    /// Per hash, the last position with it, less `lo`.
    last: Box<[u32; 1 << KEY_BITS]>,
    next: Box<[u32; RING]>,
}

const RING: usize = 2 * RECORD_SEARCH;

/// A boxed array of [`NONE`], built on the heap.
#[allow(clippy::disallowed_methods)] // `N`, a constant
fn unset<const N: usize>() -> Box<[u32; N]> {
    vec![NONE; N].into_boxed_slice().try_into().unwrap_or_else(|_| unreachable!())
}

impl KeyIndex {
    fn new() -> Self {
        Self {
            lo: usize::MAX,
            hi: 0,
            last: unset(),
            next: unset(),
        }
    }

    /// Back to the state [`KeyIndex::new`] makes.
    fn reset(&mut self) {
        (self.lo, self.hi) = (usize::MAX, 0);
        self.last.fill(NONE);
        self.next.fill(NONE);
    }

    /// Whether position `at` is linked.
    fn covers(&self, at: usize) -> bool {
        (self.lo..self.hi).contains(&at) && self.hi - at <= RING
    }

    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn hash(key: [u8; 2 * KEY_SIDE]) -> usize {
        (u64::from_le_bytes(key).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - KEY_BITS)) as usize
    }

    /// As [`find_key`] over `from..end`, following the links from `at` (before `from`, at
    /// most [`RING`] before `end`), where the base holds `key`. Links only as far as needed.
    fn find(&mut self, base: &[u8], key: [u8; 2 * KEY_SIDE], at: usize, (from, end): (usize, usize)) -> Option<usize> {
        if !self.covers(at) || end - self.lo >= NONE as usize {
            self.last.fill(NONE);
            (self.lo, self.hi) = (at, at);
        }
        let mut m = at;
        loop {
            while m >= self.hi || self.next[m % RING] == NONE {
                if self.hi >= end {
                    return None;
                }
                self.link(base, end.min(self.hi + LINK_STEP));
            }
            m += (self.next[m % RING] as usize).wrapping_sub(m) % RING;
            if m >= end {
                return None;
            }
            if m >= from && base[m - KEY_SIDE..m + KEY_SIDE] == key {
                return Some(m);
            }
        }
    }

    /// Links the positions from `hi` to `to`.
    #[allow(clippy::cast_possible_truncation)]
    fn link(&mut self, base: &[u8], to: usize) {
        let lo = self.lo;
        for (m, key) in (self.hi..to).zip(base[self.hi - KEY_SIDE..to + KEY_SIDE].windows(2 * KEY_SIDE)) {
            let h = Self::hash(key.try_into().unwrap_or_default());
            self.next[m % RING] = NONE;
            let last = self.last[h] as usize;
            if last != NONE as usize && m - (lo + last) < RING {
                self.next[(lo + last) % RING] = (m % RING) as u32;
            }
            self.last[h] = (m - lo) as u32;
        }
        self.hi = to;
    }
}

/// The position of the first `byte` in `hay`, 32 bytes at a time.
fn find_byte(hay: &[u8], byte: u8) -> Option<usize> {
    // Compares of fixed-size chunks folded into a mask become vector compares.
    let (chunks, rest) = hay.as_chunks::<32>();
    for (i, chunk) in chunks.iter().enumerate() {
        let mut mask = 0u32;
        for (j, &b) in chunk.iter().enumerate() {
            mask |= u32::from(b == byte) << j;
        }
        if mask != 0 {
            return Some(i * 32 + mask.trailing_zeros() as usize);
        }
    }
    rest.iter()
        .position(|&b| b == byte)
        .map(|j| chunks.len() * 32 + j)
}

/// The first index of `value` in `words`, compared 16 at a time (vector compares): this
/// runs for every changed field of an approximate copy, twice per alignment tried.
fn find_word_in(words: &[u32; WORDS], value: u32) -> Option<usize> {
    let (chunks, _) = words.as_chunks::<16>();
    for (c, chunk) in chunks.iter().enumerate() {
        let mut mask = 0u32;
        for (j, &w) in chunk.iter().enumerate() {
            mask |= u32::from(w == value) << j;
        }
        if mask != 0 {
            return Some(c * 16 + mask.trailing_zeros() as usize);
        }
    }
    None
}

/// Output position minus base position along a copy, as a 32-bit integer: a relative
/// reference's difference plus this is how far its target moved.
#[allow(clippy::cast_possible_truncation)]
fn diagonal_shift(src: usize, at: usize) -> u32 {
    at.wrapping_sub(src) as u32
}

fn read_word(base: &[u8], q: usize) -> u32 {
    u32::from_le_bytes(base[q..q + WORD].try_into().unwrap_or_default())
}

/// The difference between the new word and the base word at `q`, as 32-bit integers.
fn word_diff(base: &[u8], q: usize, new: &[u8]) -> u32 {
    u32::from_le_bytes(new.try_into().unwrap_or_default()).wrapping_sub(read_word(base, q))
}

fn tree_price(tree: &[FineProb], value: usize, bits: u32) -> u32 {
    let mut node = 1;
    let mut price = 0;
    for i in (0..bits).rev() {
        let bit = (value >> i) & 1;
        price += fine_price(tree[node], bit != 0);
        node = (node << 1) | bit;
    }
    price
}

/// Codes the low `bits` bits of `value` with a bit tree.
fn code_tree(enc: &mut Encoder, tree: &mut [FineProb], value: usize, bits: u32) {
    let mut node = 1;
    for i in (0..bits).rev() {
        let bit = (value >> i) & 1;
        enc.fine_bit(&mut tree[node], bit != 0);
        node = (node << 1) | bit;
    }
}

fn decode_tree<const N: usize>(dec: &mut Decoder<'_>, tree: &mut [FineProb; N], bits: u32) -> usize {
    dec.fine_tree(tree, bits) - (1 << bits)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::cast_possible_truncation)]
mod tests {
    use crate::prelude::*;
    use super::{
        Approx, BLOCK, Classes, FLAG_CONTEXTS, KEY_SIDE, PERIODS, RECORD_SCAN, RECORD_SEARCH, arm_lo12, arm_reads, arm_ref, can_lead,
        field_class, lead_mask, lead_mask_swar,
    };
    use crate::rc::{Decoder, Encoder};

    /// Bytes rich in x86-64 reference leads (E8, E9, 0F 8x, RIP-relative `ModRM` bytes after
    /// their opcodes), with small displacements so that many targets lie inside.
    fn code_like(len: usize) -> Vec<u8> {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let picks = [0xe8, 0xe9, 0x0f, 0x85, 0x8b, 0x8d, 0x05, 0x0d, 0x15, 0x10, 0x28, 0xb6, 0x00, 0xff];
        (0..len)
            .map(|_| {
                let r = next();
                if r % 3 == 0 { picks[(r >> 8) as usize % picks.len()] } else { (r >> 16) as u8 % 8 }
            })
            .collect()
    }

    /// ARM64-like words: top bytes of branches, ADRPs, page-offset words and others.
    fn arm_like(len: usize) -> Vec<u8> {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let tops = [0x14, 0x17, 0x94, 0x97, 0x54, 0x55, 0x34, 0xb5, 0x36, 0xb7, 0x90, 0xb0, 0xd0, 0xf0, 0x91, 0xf9, 0x39, 0xaa];
        (0..len / 4)
            .flat_map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let top = if state.is_multiple_of(4) { (state >> 40) as u8 } else { tops[(state >> 8) as usize % tops.len()] };
                let low = (state >> 16) as u32 & 0x00ff_ffff;
                (u32::from(top) << 24 | low).to_le_bytes()
            })
            .collect()
    }

    #[test]
    fn arm_reads_what_arm_predict_reads() {
        let mut v = 0x9e37_79b9u32;
        for _ in 0..1 << 20 {
            v ^= v << 13;
            v ^= v >> 17;
            v ^= v << 5;
            for w in [v, v & 0xff00_001f | 0x5400_0000, v & 0x9fff_ffff | 0x9000_0000, v & 0x3fff_ffff | 0x3900_0000] {
                assert_eq!(arm_reads(w), arm_ref(0, w).is_some() || arm_lo12(0, w).is_some(), "{w:#x}");
            }
        }
    }

    #[test]
    fn arm_block_contexts_match_arm_classes() {
        let base = arm_like(1 << 14);
        let code = [(1002, 9000), (12004, 16000)];
        for (high, low) in [(0xff, 0), (0xf0, 0x0f)] {
            let mut classes = Classes::new(Some(&code), true, base.len());
            let mut checked = 0;
            for q in 0..base.len() {
                let (_, end) = classes.zone(q);
                let want = super::class_of(&base, &code, true, q);
                let Some(contexts) = classes.block_contexts(base.as_slice(), q, end, (high, low)) else {
                    assert_eq!(classes.at(&base, q), want, "{q}");
                    continue;
                };
                let around = (base[q - 1] & high) | ((base[q + 1] >> 4) & low);
                assert_eq!(usize::from(contexts[q % BLOCK]), usize::from(around) * 2 * PERIODS + want * FLAG_CONTEXTS, "{q}");
                checked += 1;
            }
            assert!(checked > 12000, "{checked}");
        }
        // Every kind of word is there, at every place.
        let found = (0..base.len()).map(|q| super::arm_class(&base, q)).fold(0u32, |m, c| m | 1 << c);
        assert_eq!(found, 0x1ffe);
    }

    #[test]
    fn branch_free_field_test_matches() {
        let base = code_like(1 << 16);
        for f in 3..base.len() - 4 {
            let window = base[f - 3..f + 4].first_chunk::<7>().copied().unwrap_or_default();
            assert_eq!(
                crate::filter::x86_field_in(&window, f, base.len()),
                crate::filter::x86_field_at(&base, f, base.len()),
                "{f}"
            );
        }
    }

    #[test]
    fn lead_mask_is_can_lead() {
        // Every byte after 0F, after itself and after 0x80.
        let bytes: Vec<u8> = (0..=255u8).flat_map(|b| [0x0f, b, b, b, 0x80, b]).collect();
        for at in (0..bytes.len() - BLOCK).step_by(BLOCK - 5) {
            let Some(window) = bytes[at..].first_chunk::<{ BLOCK + 1 }>() else { continue };
            let want = (0..BLOCK).fold(0u64, |m, j| m | u64::from(can_lead(window[j], window[j + 1])) << j);
            assert_eq!(lead_mask(window), want, "{at}");
            assert_eq!(lead_mask_swar(window), want, "{at}");
        }
    }

    #[test]
    fn field_ends_are_field_classes() {
        let mut base = code_like(1 << 14);
        // Calls every 13 bytes, some of them across the ranges' edges.
        for k in (64..base.len() - 8).step_by(13) {
            base[k] = 0xe8;
            base[k + 1..k + 5].copy_from_slice(&0x100u32.to_le_bytes());
        }
        for code in [vec![(1000, 9000), (8990, 12000), (12003, 16000)], vec![(5000, 6000), (1000, 9000)]] {
            let mut fields = 0;
            for q in 0..base.len() {
                let end = super::field_end(&base, (&code, base.len()), q);
                assert_eq!(end.is_some(), field_class(&base, &code, q) != 0, "{q}");
                if let Some(end) = end {
                    assert!(end > q && end <= q + 4, "{q}");
                    assert!((q..end).all(|x| field_class(&base, &code, x) != 0), "{q}");
                    fields += 1;
                }
            }
            assert!(fields > 1000, "{fields}");
        }
    }

    /// A crafted x86-64 ELF image whose two executable segments overlap (the first listed,
    /// 4000..6000, lies inside the second, 1000..9000), its bytes `code_like` past the headers.
    fn overlapping_elf(len: usize) -> Vec<u8> {
        let mut base = code_like(len);
        base[..64].fill(0);
        base[..4].copy_from_slice(b"\x7fELF");
        base[4] = 2;
        base[18] = 62;
        base[0x20..0x28].copy_from_slice(&64u64.to_le_bytes());
        base[0x36..0x38].copy_from_slice(&56u16.to_le_bytes());
        base[0x38..0x3a].copy_from_slice(&2u16.to_le_bytes());
        for (k, (offset, size)) in [(4000u64, 2000u64), (1000, 8000)].into_iter().enumerate() {
            let at = 64 + 56 * k;
            base[at..at + 56].fill(0);
            base[at..at + 4].copy_from_slice(&1u32.to_le_bytes());
            base[at + 4..at + 8].copy_from_slice(&5u32.to_le_bytes());
            base[at + 8..at + 16].copy_from_slice(&offset.to_le_bytes());
            base[at + 32..at + 40].copy_from_slice(&size.to_le_bytes());
        }
        base
    }

    /// Field classes follow the first code range that holds a position, whatever positions were
    /// asked before (FORMAT.md, "x86-64 bases"): on a crafted image whose second executable
    /// segment holds its first, a position just inside the first took the class of the second's
    /// fields (one starting before the first range) when the second range was asked first.
    #[test]
    fn field_classes_take_the_first_range_in_any_order() {
        let mut base = overlapping_elf(16 << 10);
        base[3996] = 0xe8;
        base[3997..4001].copy_from_slice(&16u32.to_le_bytes());
        let code = crate::filter::x86_code_ranges(&base);
        assert_eq!(code, [(4000, 6000), (1000, 9000)]);
        let mut x = 0x9e37_79b9u64;
        let mut orders: [Vec<usize>; 3] = [(3900..4100).collect(), (3990..4010).rev().collect(), Vec::new()];
        for _ in 0..2000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            orders[2].push(3950 + (x % 120) as usize);
        }
        for order in &orders {
            let mut classes = Classes::new(Some(&code), false, crate::filter::x86_target_end(&base));
            for &q in order {
                assert_eq!(classes.at(&base, q), field_class(&base, &code, q), "{q}");
            }
        }
        // Relinked: call and jump displacements move, a few bytes are inserted near the ranges'
        // edges; every level round-trips.
        let mut new = base.clone();
        let mut i = 1000;
        while i + 5 < new.len() {
            if new[i] == 0xe8 || new[i] == 0xe9 {
                let v = u32::from_le_bytes(new[i + 1..i + 5].try_into().unwrap()).wrapping_add(7);
                new[i + 1..i + 5].copy_from_slice(&v.to_le_bytes());
                i += 5;
            } else {
                i += 1;
            }
        }
        new.splice(3990..3990, [0x90; 3]);
        for level in [3, 5, 6] {
            let delta = crate::encode_one(&base, &new, crate::Options::level(level).threads(1));
            assert_eq!(crate::decode(&base, &delta).unwrap(), new, "level {level}");
        }
    }

    /// A crafted x86-64 ELF image of `len` bytes whose program headers (of 0 bytes: one, named
    /// `len / 16` times) all name its code, `code_like` past the headers, and its code relinked
    /// (each call and jump displacement moved) in blocks of 64 bytes, shuffled: an approximate
    /// copy each.
    fn aliased_elf(len: usize) -> (Vec<u8>, Vec<u8>) {
        let mut base = code_like(len);
        base[..120].fill(0);
        base[..4].copy_from_slice(b"\x7fELF");
        base[4] = 2;
        base[18] = 62;
        base[0x20..0x28].copy_from_slice(&64u64.to_le_bytes());
        base[0x38..0x3a].copy_from_slice(&((len / 16).min(65_535) as u16).to_le_bytes());
        base[64..72].copy_from_slice(&[1, 0, 0, 0, 5, 0, 0, 0]);
        base[96..104].copy_from_slice(&(len as u64).to_le_bytes());
        assert_eq!(crate::filter::x86_code_ranges(&base), [(64, len)].repeat((len / 16).min(65_535)));
        let mut new = base.clone();
        let mut i = 120;
        while i + 5 < new.len() {
            if new[i] == 0xe8 || new[i] == 0xe9 {
                let v = u32::from_le_bytes(new[i + 1..i + 5].try_into().unwrap()).wrapping_add(7);
                new[i + 1..i + 5].copy_from_slice(&v.to_le_bytes());
                i += 5;
            } else {
                i += 1;
            }
        }
        let blocks = (len - 128) / 64;
        let new = (0..blocks).flat_map(|b| new[128 + b * 7919 % blocks * 64..][..64].to_vec()).collect();
        (base, new)
    }

    /// Each position's zone gives what the code ranges give: the start of the first that holds
    /// it, and up to where that stays so (its end or the next start), on ranges that overlap, nest,
    /// repeat and come in any order.
    #[test]
    fn zones_answer_as_the_ranges_do() {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n) as usize
        };
        for case in 0..2000 {
            let mut code = Vec::new();
            for _ in 0..next(8) {
                let start = next(60);
                code.push((start, start + 1 + next(if case % 2 == 0 { 8 } else { 40 })));
            }
            let zones = super::zones(&code);
            assert_eq!(zones.is_empty(), code.is_empty());
            for q in 0..120 {
                let next_start = code.iter().map(|r| r.0).filter(|&s| s > q).min().unwrap_or(usize::MAX);
                let want = code.iter().find(|r| (r.0..r.1).contains(&q)).map_or((usize::MAX, next_start), |r| (r.0, r.1.min(next_start)));
                let want = if code.is_empty() { (usize::MAX, usize::MAX) } else { want };
                assert_eq!(super::zone_of(&zones, q), want, "{code:?} at {q}");
            }
        }
    }

    /// Approximate copies against code named again and again take time linear in it (C26, sweep
    /// W033/W034): each copy's zones (both sides) and each mismatch's field end (the encoder)
    /// walked all the code ranges.
    #[test]
    fn approximate_copies_in_code_named_many_times_take_linear_time() {
        let time = |len: usize| {
            let (base, new) = aliased_elf(len);
            let start = std::time::Instant::now();
            let delta = crate::encode_one(&base, &new, crate::Options::level(3).threads(1));
            let encode = start.elapsed();
            let start = std::time::Instant::now();
            assert_eq!(crate::decode_with(&base, &delta, crate::DecodeOptions::new().threads(1)).unwrap(), new);
            (encode, start.elapsed(), delta.len())
        };
        let least = |len: usize| (0..3).map(|_| time(len)).reduce(|a, b| (a.0.min(b.0), a.1.min(b.1), b.2)).unwrap();
        let (one, eight) = (least(1 << 15), least(1 << 18));
        // 8 times the copies, each walking 8 times the ranges: 64 times the work of 32 KiB.
        assert!(eight.0.as_nanos() <= 24 * one.0.as_nanos() + 20_000_000, "encode: {one:?} for 32 KiB, {eight:?} for 256 KiB");
        assert!(eight.1.as_nanos() <= 24 * one.1.as_nanos() + 20_000_000, "decode: {one:?} for 32 KiB, {eight:?} for 256 KiB");
    }

    #[test]
    fn block_contexts_match_field_classes() {
        let base = code_like(1 << 14);
        let code = [(1000, 9000), (8990, 12000), (12003, 16000)];
        for (high, low) in [(0xff, 0), (0xf0, 0x0f)] {
            // Without code, every block but the first and last.
            let mut classes = Classes::new(None, false, base.len());
            let mut checked = 0;
            for q in 0..base.len() {
                let (_, end) = classes.zone(q);
                let Some(contexts) = classes.block_contexts(base.as_slice(), q, end, (high, low)) else {
                    continue;
                };
                let around = (base[q - 1] & high) | ((base[q + 1] >> 4) & low);
                assert_eq!(usize::from(contexts[q % BLOCK]), usize::from(around) * 2 * PERIODS, "{q}");
                checked += 1;
            }
            assert_eq!(checked, base.len() - 2 * BLOCK);
            let mut classes = Classes::new(Some(&code), false, base.len());
            let mut checked = 0;
            for q in 0..base.len() {
                let (_, end) = classes.zone(q);
                let Some(contexts) = classes.block_contexts(base.as_slice(), q, end, (high, low)) else {
                    continue;
                };
                let around = (base[q - 1] & high) | ((base[q + 1] >> 4) & low);
                let want = usize::from(around) * 2 * PERIODS + field_class(&base, &code, q) * FLAG_CONTEXTS;
                assert_eq!(usize::from(contexts[q % BLOCK]), want, "{q}");
                checked += 1;
            }
            assert!(checked > 12000, "{checked}");
        }
    }

    /// Copies of records whose changes repeat, starting right at the first output byte.
    #[test]
    fn clusters_roundtrip_from_the_first_byte() {
        let base: Vec<u8> = (0..4096u32).map(|i| (i * 7 % 251) as u8).collect();
        let mut new = base.clone();
        for record in (0..4096).step_by(512) {
            new[record + 3] ^= 0x10;
            new[record + 20] = new[record + 20].wrapping_add(5);
        }
        let copies = [(0, 1000), (1000, 3096)];
        let mut enc = Encoder::new(Vec::new());
        let mut model = Approx::new(false, true);
        for &(at, len) in &copies {
            model.encode(&mut enc, &base, at, &new[at..at + len], at);
        }
        let data = enc.finish(0);
        let mut dec = Decoder::new(&data);
        let mut model = Approx::new(false, true);
        let mut out = Vec::new();
        for &(at, len) in &copies {
            out.extend_from_slice(&base[at..at + len]);
            model.decode(&mut dec, &base, at, &mut out, at).unwrap();
        }
        assert_eq!(out, new);
    }

    /// The search for the next record finds what a scan of its whole window finds, also
    /// where the index slides, starts over or is left for a scan: on digits whose keys
    /// rarely repeat, short and long records of a fixed layout and zeros; also in a renewed
    /// model's memory.
    #[test]
    fn record_search_matches_a_scan() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as usize % n
        };
        let mut base: Vec<u8> = (0..400_000).map(|_| b'0' + next(10) as u8).collect();
        for (i, b) in base[100_000..200_000].iter_mut().enumerate() {
            if i % 37 != 5 {
                *b = b"2020-01-03,00-04,3988681,0,0,0,0\n,,,,"[i % 37];
            }
        }
        base[250_000..280_000].fill(0);
        for i in 300_000..base.len() {
            base[i] = base[i - 2900];
        }
        let mut model = Approx::new(false, true);
        for round in 0..2 {
            if round == 1 {
                model = model.renewed(false, true);
                assert!(model.keys.is_none() && model.spare_keys.is_some());
            }
            searches_match_a_scan(&mut model, &base, &mut next);
        }
    }

    fn searches_match_a_scan(model: &mut Approx, base: &[u8], next: &mut impl FnMut(usize) -> usize) {
        let (mut q, mut hits) = (0usize, 0);
        for _ in 0..3000 {
            q = match next(40) {
                0 => q.saturating_sub(next(80_000)),
                1 => next(base.len()),
                _ => q + next(1500),
            } % (base.len() - 16);
            let at = match next(20) {
                0 => q + next(100),
                1 => q.saturating_sub(next(150_000)),
                _ => q.saturating_sub(next(600)),
            };
            model.set_key(base, at.clamp(KEY_SIDE, base.len() - KEY_SIDE));
            let key = model.key.unwrap();
            let limit = next(100_000);
            let end = (q + limit.min(RECORD_SEARCH)).min(base.len() - KEY_SIDE);
            let want = (q.max(KEY_SIDE)..end)
                .find(|&m| base[m - KEY_SIDE..m + KEY_SIDE] == key)
                .map(|m| m - q);
            assert_eq!(model.predicted_gap(base, q, limit), want, "{q} {at} {limit}");
            hits += usize::from(want.is_some_and(|m| m > RECORD_SCAN));
        }
        assert!(hits > 100 && model.keys.is_some(), "{hits}");
    }

    /// A renewed model codes as a new one, with and without clusters, after codings of
    /// either kind.
    #[test]
    fn renewed_models_code_as_new_ones() {
        let base: Vec<u8> = (0..8192u32).map(|i| (i * 13 % 241) as u8).collect();
        let changed = |step: usize, by: u8| {
            let mut new = base.clone();
            for at in (3..8192).step_by(step) {
                new[at] = new[at].wrapping_add(by.wrapping_mul(at as u8 | 1));
            }
            new
        };
        let code = |model: &mut Approx, new: &[u8]| {
            let mut enc = Encoder::new(Vec::new());
            model.encode(&mut enc, &base, 0, new, 0);
            enc.finish(0)
        };
        for (first, then) in [(false, true), (true, false), (true, true), (false, false)] {
            let mut model = Approx::new(false, first);
            code(&mut model, &changed(5, 3));
            let mut model = model.renewed(false, then);
            let new = changed(11, 7);
            assert_eq!(code(&mut model, &new), code(&mut Approx::new(false, then), &new), "{first} {then}");
        }
    }

    /// Words moved by a few recurring amounts, at every alignment, up to the copy's end.
    #[test]
    fn word_differences_roundtrip() {
        let base: Vec<u8> = (0..8192u32).map(|i| (i * 13 % 241) as u8).collect();
        let mut new = base.clone();
        let deltas = [0x40u32, 0x1234, 0xffff_ff00, 7];
        for (n, at) in (5..8188).step_by(37).enumerate() {
            let word = u32::from_le_bytes(new[at..at + 4].try_into().unwrap());
            let moved = word.wrapping_add(deltas[n % deltas.len()]);
            new[at..at + 4].copy_from_slice(&moved.to_le_bytes());
        }
        new[8191] ^= 1;
        let copies = [(0, 3001), (3001, 5191)];
        let mut enc = Encoder::new(Vec::new());
        let mut model = Approx::new(true, false);
        for &(at, len) in &copies {
            model.encode(&mut enc, &base, at, &new[at..at + len], at);
        }
        let data = enc.finish(0);
        assert!(data.len() < 600, "{}", data.len());
        let mut dec = Decoder::new(&data);
        let mut model = Approx::new(true, false);
        let mut out = Vec::new();
        for &(at, len) in &copies {
            out.extend_from_slice(&base[at..at + len]);
            model.decode(&mut dec, &base, at, &mut out, at).unwrap();
        }
        assert_eq!(out, new);
    }
}

/// Bits spent on unchanged flags, changed flags and differences, for research.
#[cfg(ndelta_research)]
#[doc(hidden)]
pub mod stats {
    use core::cell::RefCell;

    std::thread_local! {
        static BITS: RefCell<[f64; 4]> = const { RefCell::new([0.0; 4]) };
        static COUNTS: RefCell<[u64; 4]> = const { RefCell::new([0; 4]) };
    }

    static ON: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

    /// Starts counting; until then counting costs nothing.
    pub fn enable() {
        ON.store(true, core::sync::atomic::Ordering::Relaxed);
    }

    /// Whether counting is on.
    pub(crate) fn enabled() -> bool {
        ON.load(core::sync::atomic::Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn add(kind: usize, bits: impl FnOnce() -> f64) {
        if ON.load(core::sync::atomic::Ordering::Relaxed) {
            let bits = bits();
            BITS.with(|b| b.borrow_mut()[kind] += bits);
            COUNTS.with(|c| c.borrow_mut()[kind] += 1);
        }
    }

    /// Bytes and events per kind since the last call: unchanged flags, changed flags,
    /// difference bits, word bits (events: hits).
    #[must_use]
    pub fn take() -> [(f64, u64); 4] {
        let bits = BITS.with(|b| core::mem::take(&mut *b.borrow_mut()));
        let counts = COUNTS.with(|c| core::mem::take(&mut *c.borrow_mut()));
        core::array::from_fn(|k| (bits[k] / 8.0, counts[k]))
    }
}
