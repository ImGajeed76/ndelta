//! Frames and the block loop as libzstd 1.5.7 runs them: block sizes, the raw / RLE /
//! compressed choice per block, and what carries over between blocks.

use alloc::vec::Vec;

use super::block::{BlockState, Seq, Strategy, compress_block_body};
use super::split;

/// What a match finder returns for a block: its sequences and literals.
pub(crate) struct Parsed {
    pub(crate) seqs: Vec<Seq>,
    pub(crate) literals: Vec<u8>,
}

// Used once frames are written whole (next step).
#[allow(dead_code)]
/// Writes a frame header: window log (when not single segment), content size, checksum flag.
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
pub(crate) struct Blocks {
    pub(crate) state: BlockState,
    pub(crate) strategy: Strategy,
    pub(crate) literals_disabled: bool,
    pub(crate) first_block: bool,
    /// Input bytes minus output bytes so far (libzstd's split savings).
    pub(crate) savings: i64,
    /// Whether full blocks may be cut by the pre-splitter (libzstd's default).
    pub(crate) presplit: bool,
}

impl Blocks {
    pub(crate) fn new(strategy: Strategy, literals_disabled: bool) -> Self {
        Self { state: BlockState::new(), strategy, literals_disabled, first_block: true, savings: 0, presplit: true }
    }

    /// Compresses `src` as blocks (the last one marked if `last`); `parse` finds a block's
    /// sequences (given its start in `src`, its size and the repeat offsets to update).
    pub(crate) fn compress(
        &mut self,
        src: &[u8],
        last: bool,
        out: &mut Vec<u8>,
        parse: &mut impl FnMut(usize, usize, &mut [u32; 3]) -> Parsed,
    ) {
        let mut at = 0;
        while at < src.len() {
            let savings = if self.presplit { self.savings } else { 0 };
            let size = split::block_size(&src[at..], crate::BLOCK_MAX, self.strategy, savings);
            let is_last = last && at + size == src.len();
            let block = &src[at..at + size];
            let start = out.len();
            match self.compress_block(at, block, parse) {
                Some(body) if body.len() == 1 => {
                    out.extend_from_slice(&(u32::from(is_last) + (1 << 1) + ((size as u32) << 3)).to_le_bytes()[..3]);
                    out.push(body[0]);
                }
                Some(body) => {
                    out.extend_from_slice(&(u32::from(is_last) + (2 << 1) + ((body.len() as u32) << 3)).to_le_bytes()[..3]);
                    out.extend_from_slice(&body);
                }
                None => {
                    out.extend_from_slice(&(u32::from(is_last) + ((size as u32) << 3)).to_le_bytes()[..3]);
                    out.extend_from_slice(block);
                }
            }
            self.savings += size as i64 - (out.len() - start) as i64;
            self.first_block = false;
            at += size;
        }
    }

    /// One block's body: compressed, a single byte (RLE), or `None` (raw).
    fn compress_block(&mut self, at: usize, block: &[u8], parse: &mut impl FnMut(usize, usize, &mut [u32; 3]) -> Parsed) -> Option<Vec<u8>> {
        // Blocks this small are not even parsed.
        if block.len() < 7 {
            return None;
        }
        let mut next = self.state.clone();
        let parsed = parse(at, block.len(), &mut next.reps);
        let body = compress_block_body(
            &parsed.literals,
            &parsed.seqs,
            block.len(),
            &self.state.entropy,
            &mut next.entropy,
            self.strategy,
            self.literals_disabled,
        );
        let size = body.as_ref().map_or(0, Vec::len);
        if !self.first_block && size < 25 && block.iter().all(|&b| b == block[0]) {
            return Some(alloc::vec![block[0]]);
        }
        if size > 1 {
            self.state = next;
        }
        body
    }
}
