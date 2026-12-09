//! Block entropy coder for literal streams: static order-0 rANS with four interleaved
//! states, or the bytes stored as they are when that is smaller.
//!
//! Block layout: a mode byte, then for rANS the frequency table, the four final states and
//! the renormalization bytes, read forwards by the decoder.

use crate::prelude::*;

use crate::Error;

const SCALE_BITS: u32 = 12;
const SCALE: u32 = 1 << SCALE_BITS;
const LOWER: u32 = 1 << 23;
const LANES: usize = 4;
pub(crate) const BLOCK: usize = 1 << 17;

const MODE_STORED: u8 = 0;
const MODE_RANS: u8 = 1;
const MODE_SINGLE: u8 = 2;

#[allow(clippy::disallowed_methods)] // encoder: five bytes a value
fn write_varint(out: &mut Vec<u8>, mut value: u32) {
    while value >= 0x80 {
        #[allow(clippy::cast_possible_truncation)]
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    #[allow(clippy::cast_possible_truncation)]
    out.push(value as u8);
}

fn read_varint(data: &[u8], pos: &mut usize) -> Result<u32, Error> {
    let mut value = 0u32;
    for shift in (0..35).step_by(7) {
        let byte = *data.get(*pos).ok_or(Error::Truncated)?;
        *pos += 1;
        value |= u32::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            // Past 32 bits is corrupt, as past 64 for other varints; so is one not minimal.
            return if (shift > 0 && byte == 0) || (shift == 28 && byte > 15) { Err(Error::Corrupt) } else { Ok(value) };
        }
    }
    Err(Error::Corrupt)
}

/// Scales byte counts to frequencies summing to `SCALE`, every present byte at least 1.
#[allow(clippy::cast_possible_truncation)]
fn normalize(counts: &[u32; 256], total: usize) -> [u32; 256] {
    let mut freqs = [0u32; 256];
    let mut sum = 0u32;
    let mut largest = 0;
    for (b, &c) in counts.iter().enumerate() {
        if c > 0 {
            let f = ((u64::from(c) * u64::from(SCALE)) / total as u64).max(1) as u32;
            freqs[b] = f;
            sum += f;
            if f > freqs[largest] {
                largest = b;
            }
        }
    }
    // Rounding leaves the sum off by a little; the most frequent byte absorbs the difference,
    // taking from the others first if it would drop too low.
    while sum > SCALE {
        let excess = sum - SCALE;
        if freqs[largest] > excess {
            freqs[largest] -= excess;
            sum = SCALE;
        } else {
            for f in &mut freqs {
                if *f > 1 && sum > SCALE {
                    *f -= 1;
                    sum -= 1;
                }
            }
        }
    }
    freqs[largest] += SCALE - sum;
    freqs
}

/// One block: rANS coded, or stored unless that saves more than `keep` bytes.
#[allow(clippy::disallowed_methods)] // encoder: a block coded, fewer bytes than the block held
fn encode_block(data: &[u8], out: &mut Vec<u8>, keep: usize) {
    let start = out.len();
    let mut counts = [0u32; 256];
    for &b in data {
        counts[usize::from(b)] += 1;
    }
    let distinct = counts.iter().filter(|&&c| c > 0).count();
    if distinct == 1 {
        out.push(MODE_SINGLE);
        out.push(data[0]);
        return;
    }
    let freqs = normalize(&counts, data.len());
    let mut cum = [0u32; 257];
    for b in 0..256 {
        cum[b + 1] = cum[b] + freqs[b];
    }
    out.push(MODE_RANS);
    write_table(&freqs, out);

    let mut states = [LOWER; LANES];
    let mut emitted = Vec::with_capacity(data.len());
    for (i, &b) in data.iter().enumerate().rev() {
        let lane = i % LANES;
        let f = freqs[usize::from(b)];
        let x_max = ((LOWER >> SCALE_BITS) << 8) * f;
        let x = &mut states[lane];
        while *x >= x_max {
            #[allow(clippy::cast_possible_truncation)]
            emitted.push(*x as u8);
            *x >>= 8;
        }
        *x = ((*x / f) << SCALE_BITS) + (*x % f) + cum[usize::from(b)];
    }
    for x in states {
        out.extend_from_slice(&x.to_le_bytes());
    }
    out.extend(emitted.iter().rev());
    if out.len() - start + keep > data.len() {
        out.truncate(start);
        out.push(MODE_STORED);
        out.extend_from_slice(data);
    }
}

/// Frequencies as varints with runs of absent bytes collapsed.
#[allow(clippy::disallowed_methods)] // encoder: a table of 256 frequencies
fn write_table(freqs: &[u32; 256], out: &mut Vec<u8>) {
    let mut b = 0;
    while b < 256 {
        if freqs[b] == 0 {
            let run = freqs[b..].iter().take_while(|&&f| f == 0).count();
            out.push(0);
            #[allow(clippy::cast_possible_truncation)]
            out.push((run - 1) as u8);
            b += run;
        } else {
            write_varint(out, freqs[b]);
            b += 1;
        }
    }
}

fn read_table(data: &[u8], pos: &mut usize) -> Result<[u32; 256], Error> {
    let mut freqs = [0u32; 256];
    let mut b = 0;
    let mut sum = 0u32;
    while b < 256 {
        let f = read_varint(data, pos)?;
        if f == 0 {
            let run = usize::from(*data.get(*pos).ok_or(Error::Truncated)?) + 1;
            *pos += 1;
            b += run;
            // A run is written whole (`write_table`): a zero run right after one is not the
            // encoder's. (A varint whose first byte is 0 is the value 0.)
            if b < 256 && data.get(*pos) == Some(&0) {
                return Err(Error::Corrupt);
            }
        } else {
            freqs[b] = f;
            sum = sum.checked_add(f).ok_or(Error::Corrupt)?;
            b += 1;
        }
    }
    if b != 256 || sum != SCALE {
        return Err(Error::Corrupt);
    }
    Ok(freqs)
}

/// Whether a stored block's bytes are all one (or none): the encoder codes those as one byte
/// (mode 2), so a stored block of them is not its. Stored blocks are bytes rANS does not make
/// smaller, which differ early.
fn all_alike(bytes: &[u8]) -> bool {
    bytes.iter().all(|&b| Some(&b) == bytes.first())
}

/// Where the `len` bytes of the block at `pos` in `data` are, if it stores them as they are
/// (`pos` then moved past it; else left at the block).
pub(crate) fn stored_block(data: &[u8], pos: &mut usize, len: usize) -> Result<Option<usize>, Error> {
    if data.get(*pos) != Some(&MODE_STORED) {
        return Ok(None);
    }
    let at = *pos + 1;
    let end = at.checked_add(len).ok_or(Error::Corrupt)?;
    let bytes = data.get(at..end).ok_or(Error::Truncated)?;
    if all_alike(bytes) {
        return Err(Error::Corrupt);
    }
    *pos = end;
    Ok(Some(at))
}

/// Appends the `len` bytes of the block at `pos` in `data` to `out`, `pos` moved past it.
#[allow(clippy::disallowed_methods)] // the block's `len` within the output's room (checked by the caller)
pub(crate) fn decode_block(data: &[u8], pos: &mut usize, len: usize, out: &mut Vec<u8>) -> Result<(), Error> {
    let mode = *data.get(*pos).ok_or(Error::Truncated)?;
    *pos += 1;
    match mode {
        MODE_STORED => {
            let bytes = data.get(*pos..*pos + len).ok_or(Error::Truncated)?;
            if all_alike(bytes) {
                return Err(Error::Corrupt);
            }
            out.extend_from_slice(bytes);
            *pos += len;
            Ok(())
        }
        MODE_SINGLE => {
            let b = *data.get(*pos).ok_or(Error::Truncated)?;
            *pos += 1;
            out.resize(out.len() + len, b);
            Ok(())
        }
        MODE_RANS => {
            #[cfg(ndelta_knobs)]
            crate::tune::work::add("rans", &[("coded", len as u64)]);
            decode_rans(data, pos, len, out)
        }
        _ => Err(Error::Corrupt),
    }
}

#[allow(clippy::cast_possible_truncation)]
#[allow(clippy::disallowed_methods)] // constant tables, and the block's `len` within the output's room
fn decode_rans(data: &[u8], pos: &mut usize, len: usize, out: &mut Vec<u8>) -> Result<(), Error> {
    let freqs = read_table(data, pos)?;
    // Per slot: the symbol (bits 0..8), the slot's offset in its symbol's range (8..20) and
    // the symbol's frequency (20..32); a single symbol of frequency 4096 is coded as one.
    let mut entries = vec![0u32; SCALE as usize];
    let mut at = 0usize;
    for (b, &f) in freqs.iter().enumerate() {
        if f >= SCALE {
            return Err(Error::Corrupt);
        }
        for (k, entry) in entries[at..at + f as usize].iter_mut().enumerate() {
            *entry = b as u32 | (k as u32) << 8 | f << 20;
        }
        at += f as usize;
    }
    let mut states = [0u32; LANES];
    for x in &mut states {
        let bytes = data.get(*pos..*pos + 4).ok_or(Error::Truncated)?;
        *x = u32::from_le_bytes(bytes.try_into().map_err(|_| Error::Corrupt)?);
        if !(LOWER..LOWER << 8).contains(x) {
            return Err(Error::Corrupt);
        }
        *pos += 4;
    }
    let stream = &data[*pos..];
    let mut read = 0usize;
    let start = out.len();
    out.resize(start + len, 0);
    let mut step = |x: &mut u32| -> Result<u8, Error> {
        let entry = entries[(*x & (SCALE - 1)) as usize];
        *x = (entry >> 20) * (*x >> SCALE_BITS) + ((entry >> 8) & (SCALE - 1));
        // At most two bytes renormalize: the state stays at least 2^11. Where two are left,
        // taken without branches (how many a symbol takes is close to random).
        if let Some(&[b0, b1]) = stream.get(read..read + 2) {
            for b in [b0, b1] {
                let take = *x < LOWER;
                *x = if take { (*x << 8) | u32::from(b) } else { *x };
                read += usize::from(take);
            }
            // A second byte is taken only after the first.
            return Ok(entry as u8);
        }
        while *x < LOWER {
            let byte = *stream.get(read).ok_or(Error::Truncated)?;
            *x = (*x << 8) | u32::from(byte);
            read += 1;
        }
        Ok(entry as u8)
    };
    let (groups, rest) = out[start..].as_chunks_mut::<LANES>();
    let [mut x0, mut x1, mut x2, mut x3] = states;
    for group in groups {
        group[0] = step(&mut x0)?;
        group[1] = step(&mut x1)?;
        group[2] = step(&mut x2)?;
        group[3] = step(&mut x3)?;
    }
    states = [x0, x1, x2, x3];
    for (b, x) in rest.iter_mut().zip(&mut states) {
        *b = step(x)?;
    }
    // The encoder starts each lane at LOWER and codes the block from its last literal back
    // (`encode_block`): it ends there, lanes no literal uses included.
    if states != [LOWER; LANES] {
        return Err(Error::Corrupt);
    }
    *pos += read;
    Ok(())
}

/// Codes `data` as a sequence of independent blocks.
pub(crate) fn encode(data: &[u8], out: &mut Vec<u8>) {
    for block in data.chunks(BLOCK) {
        encode_block(block, out, 0);
    }
}

/// [`encode`] for layouts decoded for speed: a block is stored unless rANS saves at least
/// `1 / JOIN_MARGIN` of it, the near-tie every coding that decodes more slowly must beat
/// (compressed data such as PNG pixels saves 0.1-0.3%: stored, those decode as copies).
pub(crate) fn encode_fast(data: &[u8], out: &mut Vec<u8>) {
    for block in data.chunks(BLOCK) {
        encode_block(block, out, block.len().checked_div(crate::tune::get("FASTSAVE", crate::JOIN_MARGIN)).unwrap_or(0));
    }
}

/// Decodes `len` bytes written by [`encode`], advancing `pos`.
/// About how many of the `len` symbols coded from `data[pos..]` are in rANS blocks, which cost
/// their decoding per symbol (stored and single-symbol blocks next to nothing): those blocks are
/// skipped over, and from the first rANS block on, whose coded length is not known without
/// decoding it, all are taken to be.
pub(crate) fn coded_symbols(data: &[u8], mut pos: usize, len: usize) -> usize {
    let mut left = len;
    while left > 0 {
        let take = left.min(BLOCK);
        match data.get(pos) {
            Some(&MODE_STORED) => pos += 1 + take,
            Some(&MODE_SINGLE) => pos += 2,
            _ => return left,
        }
        left -= take;
    }
    0
}

#[allow(clippy::disallowed_methods)] // at most the output's `len`, reserved already by the caller
pub(crate) fn decode(data: &[u8], pos: &mut usize, len: usize) -> Result<Vec<u8>, Error> {
    // Room for all at once (`len` is at most the output's, which is reserved already): growing,
    // single-symbol blocks of 128 KiB in 2 bytes each took three times that.
    let mut out = Vec::with_capacity(len);
    let mut left = len;
    while left > 0 {
        let take = left.min(BLOCK);
        decode_block(data, pos, take, &mut out)?;
        left -= take;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(data: &[u8]) -> usize {
        let mut out = Vec::new();
        encode(data, &mut out);
        let mut pos = 0;
        let back = decode(&out, &mut pos, data.len()).unwrap_or_default();
        assert_eq!(back, data);
        assert_eq!(pos, out.len());
        out.len()
    }

    #[test]
    fn shapes() {
        roundtrip(b"");
        roundtrip(b"a");
        roundtrip(&[7; 1000]);
        roundtrip(b"abababababababababababababababab");
        let mut state = 1u64;
        let noise: Vec<u8> = (0..300_000)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                (state >> 56) as u8
            })
            .collect();
        assert!(roundtrip(&noise) <= noise.len() + 4);
        let text: Vec<u8> = (0..400_000u32)
            .map(|i| b"the quick brown fox "[(i * 7 % 20) as usize])
            .collect();
        assert!(roundtrip(&text) < text.len() / 2);
        let skewed: Vec<u8> = (0..50_000u32)
            .map(|i| if i % 97 == 0 { (i % 251) as u8 } else { b' ' })
            .collect();
        roundtrip(&skewed);
    }

    /// The block the encoder's step makes for "AB" from table A = B = 2048, with `lanes` as its
    /// four final states: mode, table, states, no renormalization bytes.
    fn ab_block(table: &[u8], lanes: [[u8; 4]; LANES]) -> Vec<u8> {
        [&[MODE_RANS][..], table, lanes.as_flattened()].concat()
    }

    const AB_TABLE: [u8; 8] = [0x00, 0x40, 0x80, 0x10, 0x80, 0x10, 0x00, 0xbc];
    const AB_LANES: [[u8; 4]; LANES] = [[0, 0, 0, 1], [0, 8, 0, 1], [0, 0, 0x80, 0], [0, 0, 0x80, 0]];

    /// Lanes that end above 2^23, the state each starts from in the encoder: "AB" coded from
    /// 2^23 + 1 in lane 0, or an unused lane 2 at 2^23 + 1. Never written by the encoder: it
    /// starts every lane at 2^23 and codes the block from its last literal back. Clean-room/
    /// REVIEW5 row 3.
    #[test]
    fn rans_lanes_end_at_2_23() {
        let blk = ab_block(&AB_TABLE, AB_LANES);
        assert_eq!(decode(&blk, &mut 0, 2), Ok(b"AB".to_vec()));
        let mut lanes = AB_LANES;
        lanes[0] = [1, 0, 0, 1];
        assert_eq!(decode(&ab_block(&AB_TABLE, lanes), &mut 0, 2), Err(Error::Corrupt));
        let mut lanes = AB_LANES;
        lanes[2] = [1, 0, 0x80, 0];
        assert_eq!(decode(&ab_block(&AB_TABLE, lanes), &mut 0, 2), Err(Error::Corrupt));
    }

    /// A zero run followed by another below symbol 256: the "AB" table with its leading run of
    /// 65 split 1 + 64, or its trailing run of 189 split 188 + 1. Never written by the encoder:
    /// `write_table` writes each run whole. Clean-room/REVIEW5 row 17.
    #[test]
    fn rans_zero_runs_are_whole() {
        let split_leading = [0x00, 0x00, 0x00, 0x3f, 0x80, 0x10, 0x80, 0x10, 0x00, 0xbc];
        assert_eq!(decode(&ab_block(&split_leading, AB_LANES), &mut 0, 2), Err(Error::Corrupt));
        let split_trailing = [0x00, 0x40, 0x80, 0x10, 0x80, 0x10, 0x00, 0xbb, 0x00, 0x00];
        assert_eq!(decode(&ab_block(&split_trailing, AB_LANES), &mut 0, 2), Err(Error::Corrupt));
        // A run reaching 256 is followed by the states, whatever their first byte.
        let mut lanes = AB_LANES;
        lanes[0] = [0, 0, 0, 1];
        assert_eq!(decode(&ab_block(&AB_TABLE, lanes), &mut 0, 2), Ok(b"AB".to_vec()));
    }

    /// A stored block whose literals are all one byte: one literal, or many alike, stored.
    /// Never written by the encoder: a block of one distinct byte takes mode 2. Clean-room/
    /// REVIEW5 row 17.
    #[test]
    fn rans_stored_blocks_hold_two_bytes() {
        for data in [&b"A"[..], b"AAAA", b"AB"] {
            let blk = [&[MODE_STORED][..], data].concat();
            let alike = data.iter().all(|&b| b == data[0]);
            let expected = if alike { Err(Error::Corrupt) } else { Ok(data.to_vec()) };
            assert_eq!(decode(&blk, &mut 0, data.len()), expected, "{data:?}");
            let stored = stored_block(&blk, &mut 0, data.len());
            assert_eq!(stored, if alike { Err(Error::Corrupt) } else { Ok(Some(1)) }, "{data:?}");
        }
        let mut single = Vec::new();
        encode(b"AAAA", &mut single);
        assert_eq!(single, [MODE_SINGLE, b'A']);
    }

    #[test]
    fn corrupt_input_is_an_error() {
        let text: Vec<u8> = (0..5000u32)
            .map(|i| b"hello world"[(i % 11) as usize])
            .collect();
        let mut out = Vec::new();
        encode(&text, &mut out);
        // Invalid mode byte is always Corrupt.
        let mut bad_mode = out.clone();
        bad_mode[0] = 0xff;
        assert_eq!(decode(&bad_mode, &mut 0, text.len()), Err(Error::Corrupt));
        // Empty input is Truncated.
        assert_eq!(decode(&[], &mut 0, text.len()), Err(Error::Truncated));
        let mut state = 9u64;
        for _ in 0..3000 {
            let mut bad = out.clone();
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let i = (state >> 33) as usize % bad.len();
            bad[i] ^= 1 << (state % 8);
            let mut pos = 0;
            if let Ok(got) = decode(&bad, &mut pos, text.len()) {
                assert_ne!(got, text, "flipped byte {i} decoded unchanged");
            }
            let mut pos = 0;
            assert!(
                decode(&bad[..i], &mut pos, text.len()).is_err(),
                "strict prefix of length {i} must fail"
            );
        }
    }
}

#[cfg(kani)]
pub(crate) const KANI_SCALE: u32 = SCALE;

#[cfg(kani)]
pub(crate) fn kani_read_varint(data: &[u8], pos: &mut usize) -> Result<u32, Error> {
    read_varint(data, pos)
}

#[cfg(kani)]
pub(crate) fn kani_write_varint(out: &mut Vec<u8>, value: u32) {
    write_varint(out, value);
}

#[cfg(kani)]
pub(crate) fn kani_read_table(data: &[u8], pos: &mut usize) -> Result<[u32; 256], Error> {
    read_table(data, pos)
}
