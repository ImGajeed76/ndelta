//! What sampled data looks like: text, structured records, padding.
#![allow(clippy::disallowed_methods)] // C21 roll-out: this module's growth is not yet through crate::grow

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// Whether `data` looks like text, ignoring zero bytes (archive headers are mostly
/// padding): at least `TEXT_SHARE`% of the other bytes, sampled across the data, are
/// printable ASCII or line breaks.
pub(crate) fn looks_textual(data: &[u8]) -> bool {
    // Research: `NDT_FORCETEXT=1` takes everything as text.
    #[cfg(ndelta_knobs)]
    if crate::tune::get("FORCETEXT", 0) == 1 {
        return true;
    }
    printable_at_least(data, TEXT_SHARE)
}

/// Whether at least `share`% of the non-zero bytes of a sample of `data` are printable.
/// Bytes of UTF-8 sequences count as printable (text in other scripts: a Russian translation
/// file, coded as binary, was 13% larger at level 5), checked only in the chunks that can still
/// change the answer: validating every sampled chunk that held such a byte was up to 15% of
/// small text encodes at levels 0 and 1.
pub(super) fn printable_at_least(data: &[u8], share: usize) -> bool {
    let step = (data.len() / TEXT_SAMPLE_CHUNK / TEXT_SAMPLE_CHUNKS).max(1);
    let (mut printable, mut all) = (0, 0);
    // The sampled chunks with bytes from 0x80 up, and how many.
    let mut high = Vec::new();
    for chunk in data.chunks(TEXT_SAMPLE_CHUNK).step_by(step) {
        let (text, zero, h) = byte_classes(chunk);
        printable += text;
        all += chunk.len() - zero;
        if h > 0 {
            high.push((chunk, h));
        }
    }
    let mut most = printable + high.iter().map(|&(_, h)| h).sum::<usize>();
    for &(chunk, h) in &high {
        if printable * 100 >= share * all || most * 100 < share * all {
            break;
        }
        if utf8(chunk) {
            printable += h;
        } else {
            most -= h;
        }
    }
    printable * 100 >= share * all
}

/// The printable ASCII bytes and line breaks, the zero bytes and the bytes from 0x80 up in
/// `chunk`, counted in byte lanes of 16 (vector compares, no branches).
#[allow(clippy::needless_bitwise_bool)]
fn byte_classes(chunk: &[u8]) -> (usize, usize, usize) {
    let class = |b: u8| {
        let shown = b.wrapping_sub(0x20) < 0x5f;
        [shown | (b == b'\t') | (b == b'\n') | (b == b'\r'), b == 0, b >= 0x80].map(u8::from)
    };
    // The sum of 16 byte lanes, in two words of four 16-bit lanes.
    let lanes = |v: [u8; 16]| {
        let (a, b) = (u64::from_le_bytes(*v.first_chunk().unwrap_or(&[0; 8])), u64::from_le_bytes(*v.last_chunk().unwrap_or(&[0; 8])));
        let m = 0x00ff_00ff_00ff_00ff;
        let pairs = (a & m) + (a >> 8 & m) + (b & m) + (b >> 8 & m);
        usize::try_from(pairs.wrapping_mul(0x0001_0001_0001_0001) >> 48).unwrap_or_default()
    };
    let (blocks, rest) = chunk.as_chunks::<16>();
    let mut counts = [0; 3];
    // Up to 255 blocks at a time, so that the lanes cannot overflow.
    for group in blocks.chunks(255) {
        let mut sums = [[0u8; 16]; 3];
        for block in group {
            for k in 0..16 {
                let c = class(block[k]);
                for (sum, c) in sums.iter_mut().zip(c) {
                    sum[k] += c;
                }
            }
        }
        for (count, sum) in counts.iter_mut().zip(sums) {
            *count += lanes(sum);
        }
    }
    for &b in rest {
        for (count, c) in counts.iter_mut().zip(class(b)) {
            *count += usize::from(c);
        }
    }
    (counts[0], counts[1], counts[2])
}

/// Random-looking binary data up to this size is still parsed optimally at level 5 (about
/// 2 MB/s, as level 5 parses other binaries).
pub(crate) const RANDOM_PARSED_MAX: usize = 8 << 20;

/// [`Config::structured_nice`] at level 5, and the share of digits and structure (`"`, `,`,
/// `:`, brackets, braces, `<>=;|`, tab) from which it applies: JSON, CSV and YAML data has
/// 12–28% (quartiles), documents 4–8%, source code 4–11%; JSON of prose (MITRE CTI) 13%.
pub(super) const STRUCTURED_NICE: usize = 512;
pub(super) const STRUCTURED_SHARE: usize = 12;

/// Percentage of digits and structural punctuation in a sample of `data`.
pub(super) fn structured_share(data: &[u8]) -> usize {
    const STRUCTURE: [bool; 256] = {
        let mut table = [false; 256];
        let marks = b"\",:{}[]<>=;|\t0123456789";
        let mut k = 0;
        while k < marks.len() {
            table[marks[k] as usize] = true;
            k += 1;
        }
        table
    };
    let step = (data.len() / TEXT_SAMPLE_CHUNK / TEXT_SAMPLE_CHUNKS).max(1);
    let (mut marked, mut all) = (0usize, 0usize);
    for chunk in data.chunks(TEXT_SAMPLE_CHUNK).step_by(step) {
        marked += chunk.iter().filter(|&&b| STRUCTURE[usize::from(b)]).count();
        all += chunk.len();
    }
    marked * 100 / all.max(1)
}

/// Whether `chunk` is UTF-8, but for sequences cut off at its ends.
pub(super) fn utf8(chunk: &[u8]) -> bool {
    let start = chunk
        .iter()
        .take(3)
        .take_while(|&&b| b & 0xc0 == 0x80)
        .count();
    match core::str::from_utf8(&chunk[start..]) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none(),
    }
}

/// Whether the chunks [`printable_at_least`] samples hold zero bytes.
pub(super) fn padded(data: &[u8]) -> bool {
    let step = (data.len() / TEXT_SAMPLE_CHUNK / TEXT_SAMPLE_CHUNKS).max(1);
    data.chunks(TEXT_SAMPLE_CHUNK)
        .step_by(step)
        .any(|chunk| chunk.contains(&0))
}

pub(super) const TEXT_SAMPLE_CHUNK: usize = 1024;
pub(super) const TEXT_SAMPLE_CHUNKS: usize = 16;
const TEXT_SHARE: usize = 70;
/// Below this share, text-like data may be machine code with strings in it.
pub(super) const PURE_TEXT_SHARE: usize = 90;
