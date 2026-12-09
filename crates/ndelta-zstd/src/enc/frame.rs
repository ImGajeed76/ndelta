//! Frames and the block loop as libzstd 1.5.7 runs them: block sizes, the raw / RLE /
//! compressed choice per block, and what carries over between blocks.

use alloc::vec::Vec;

use super::block::{BlockState, Seq, Strategy, compress_block_body};
use super::{postsplit, split};

/// What a match finder returns for a block: its sequences and literals.
pub(crate) struct Parsed {
    pub(crate) seqs: Vec<Seq>,
    pub(crate) literals: Vec<u8>,
}

/// Writes a frame header: window log (when not single segment), content size, checksum flag.
#[allow(clippy::disallowed_methods)] // a frame header: 18 bytes at most
pub(crate) fn header(out: &mut Vec<u8>, window_log: u32, content_size: Option<u64>, checksum: bool) {
    out.extend_from_slice(&crate::MAGIC.to_le_bytes());
    let window = 1u64 << window_log;
    let single = content_size.is_some_and(|s| window >= s);
    let fcs_code = match content_size {
        None => 0u8,
        Some(s) => u8::from(s >= 256) + u8::from(s >= 65536 + 256) + u8::from(s >= 0xFFFF_FFFF),
    };
    out.push((u8::from(checksum) << 2) + (u8::from(single) << 5) + (fcs_code << 6));
    if !single {
        out.push(((window_log - 10) << 3) as u8);
    }
    match (fcs_code, content_size) {
        (0, Some(s)) if single => out.push(s as u8),
        (1, Some(s)) => out.extend_from_slice(&((s - 256) as u16).to_le_bytes()),
        (2, Some(s)) => out.extend_from_slice(&(s as u32).to_le_bytes()),
        (3, Some(s)) => out.extend_from_slice(&s.to_le_bytes()),
        _ => {}
    }
}

/// The blocks of one chunk of a frame and the state they carry.
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct Blocks {
    pub(crate) state: BlockState,
    pub(crate) strategy: Strategy,
    pub(crate) literals_disabled: bool,
    pub(crate) first_block: bool,
    /// Input bytes minus output bytes so far (libzstd's split savings).
    pub(crate) savings: i64,
    /// Whether full blocks may be cut by the pre-splitter (libzstd's default).
    pub(crate) presplit: bool,
    /// Whether parsed blocks may be split (btopt and up, windows of 128 KiB or more).
    pub(crate) post_split: bool,
    /// The largest block: 128 KiB, or the window if smaller.
    pub(crate) block_max: usize,
    /// Whether a block was left out (or cut short): the output could not grow ([`emit`]).
    pub(crate) short: bool,
}

impl Blocks {
    pub(crate) fn new(strategy: Strategy, literals_disabled: bool) -> Self {
        Self {
            state: BlockState::new(),
            strategy,
            literals_disabled,
            first_block: true,
            savings: 0,
            presplit: true,
            post_split: false,
            block_max: crate::BLOCK_MAX,
            short: false,
        }
    }

    /// Compresses `data[begin..end]` as blocks (the last one marked if `last`); `parse` finds
    /// a block's sequences (given its start in `data`, its size and the repeat offsets to
    /// update). A block `out` cannot hold sets `short`, and the blocks go on: their loop has no
    /// exit for it (one changed the matcher's code inlined here: 2% more instructions on a 25 MB
    /// frame, C17); the caller gives the frame up.
    pub(crate) fn compress(
        &mut self,
        data: &[u8],
        (begin, end): (usize, usize),
        last: bool,
        out: &mut Vec<u8>,
        parse: &mut impl FnMut(usize, usize, &mut [u32; 3]) -> Parsed,
    ) {
        let mut at = begin;
        while at < end {
            let savings = if self.presplit { self.savings } else { 0 };
            let size = split::block_size(&data[at..end], self.block_max, self.strategy, savings);
            let is_last = last && at + size == end;
            let block = &data[at..at + size];
            let start = out.len();
            if block.len() < 7 {
                // Blocks this small are not even parsed.
                self.short |= emit(out, None, block, is_last).is_none();
            } else {
                let mut next = self.state.clone();
                let parsed = parse(at, block.len(), &mut next.reps);
                if self.post_split {
                    self.compress_split(parsed, next, block, is_last, out);
                } else {
                    let body = self.compress_part(&parsed.literals, &parsed.seqs, block, &mut next);
                    self.short |= emit(out, body.as_deref(), block, is_last).is_none();
                }
            }
            self.savings += size as i64 - (out.len() - start) as i64;
            self.first_block = false;
            at += size;
        }
    }

    /// A block (or partition) body: compressed, one byte (RLE), or `None` (raw); a compressed
    /// one makes `next` the state.
    fn compress_part(&mut self, literals: &[u8], seqs: &[Seq], src: &[u8], next: &mut BlockState) -> Option<Vec<u8>> {
        let body = compress_block_body(literals, seqs, src.len(), &self.state.entropy, &mut next.entropy, self.strategy, self.literals_disabled);
        let size = body.as_ref().map_or(0, Vec::len);
        if let Some(&first) = src.first()
            && !self.first_block
            && size < 25
            && src.iter().all(|&b| b == first)
        {
            return Some(alloc::vec![first]);
        }
        if size > 1 {
            core::mem::swap(&mut self.state, next);
        }
        body
    }

    /// A parsed block through libzstd's splitter after parsing (`short` set as by
    /// [`Blocks::compress`]).
    fn compress_split(&mut self, mut parsed: Parsed, mut next: BlockState, block: &[u8], is_last: bool, out: &mut Vec<u8>) {
        let cuts = postsplit::splits(&parsed.seqs, &parsed.literals, &self.state.entropy, self.strategy);
        if cuts.is_empty() {
            let body = self.compress_part(&parsed.literals, &parsed.seqs, block, &mut next);
            self.short |= emit(out, body.as_deref(), block, is_last).is_none();
            return;
        }
        let mut d_rep = self.state.reps;
        let mut c_rep = self.state.reps;
        let parts = postsplit::partitions(&parsed.seqs, &parsed.literals, &cuts);
        let mut at = 0;
        let count = parts.len();
        for (k, (s0, s1, l0, l1)) in parts.into_iter().enumerate() {
            let last_part = k + 1 == count;
            let mut size = postsplit::covered(&parsed.seqs[s0..s1]);
            if last_part {
                size = block.len() - at;
            }
            let src = &block[at..at + size];
            let d_original = d_rep;
            postsplit::resolve_offsets(&mut d_rep, &mut c_rep, &mut parsed.seqs[s0..s1]);
            let mut part_next = next.clone();
            let body = self.compress_part(&parsed.literals[l0..l1], &parsed.seqs[s0..s1], src, &mut part_next);
            if body.as_ref().is_none_or(|b| b.len() == 1) {
                d_rep = d_original;
            }
            self.short |= emit(out, body.as_deref(), src, is_last && last_part).is_none();
            next = part_next;
            at += size;
        }
        self.state.reps = d_rep;
    }
}

/// Writes a block: compressed `body`, RLE (a body of one byte) or raw (`None`); `None` where
/// `out` cannot grow (its writes grow it as [`put`] does).
#[must_use]
pub(crate) fn emit(out: &mut Vec<u8>, body: Option<&[u8]>, src: &[u8], last: bool) -> Option<()> {
    let last = u32::from(last);
    match body {
        Some(b) if b.len() == 1 => {
            put(out, &(last + (1 << 1) + ((src.len() as u32) << 3)).to_le_bytes()[..3])?;
            put(out, &b[..1])
        }
        Some(b) => {
            put(out, &(last + (2 << 1) + ((b.len() as u32) << 3)).to_le_bytes()[..3])?;
            put(out, b)
        }
        None => {
            put(out, &(last + ((src.len() as u32) << 3)).to_le_bytes()[..3])?;
            put(out, src)
        }
    }
}

/// Writes `bytes` to `out`, growing it as writing them would (`Vec`'s doubling, the same as a
/// push of one byte), else as [`crate::make_room`] does; `None` where it cannot grow (on 32-bit
/// targets a frame doubled past 1 GiB panicked, "capacity overflow", C17).
#[must_use]
#[allow(clippy::disallowed_methods)] // within the room `make_room` made just before
pub(crate) fn put(out: &mut Vec<u8>, bytes: &[u8]) -> Option<()> {
    crate::make_room(out, bytes.len())?;
    out.extend_from_slice(bytes);
    Some(())
}

#[cfg(all(test, target_pointer_width = "32"))]
mod growth_tests {
    use super::*;

    /// On a 32-bit target, a block written to a frame of 1 GiB is kept: doubling the frame asks
    /// for more than a `Vec` holds ("capacity overflow"), so it grows by half (C17; council
    /// round 12, Sol M2; address space only: nothing but the block is written).
    #[test]
    fn blocks_past_1_gib_are_written() {
        let mut out = alloc::vec![0u8; 1 << 30];
        emit(&mut out, None, &[7; 100], false).expect("room");
        assert_eq!(out.len(), (1 << 30) + 103);
        assert_eq!(out[1 << 30..][..4], [0x20, 0x03, 0, 7]);
        assert_eq!(out.capacity(), (1 << 30) + (1 << 29));
    }
}
