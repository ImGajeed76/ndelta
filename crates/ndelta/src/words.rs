//! The word layer (levels 5 and 6): the base's own vocabulary is a dictionary that costs
//! nothing to send. Words (runs of `[A-Za-z0-9_]` at least `MIN_WORD` long, without digits) that occur at
//! least twice in the base, most frequent first, get codes made of byte values the base never
//! uses: one byte, then a prefix byte and any byte. Base and new are both rewritten and the
//! inner delta codes the rewritten new against the rewritten base, so new text made of the
//! base's words codes as short literals (a few bits each) rather than as short copies.
//!
//! Layer: `WORDS_BYTE`, the size difference as in a core header (zigzag varint), the inner
//! delta. A byte of the new data that is a code byte is written after the escape byte.

use crate::prelude::*;

use crate::{Error, Options, read_varint, write_varint};

/// First byte of a delta of the word layer.
pub(crate) const WORDS_BYTE: u8 = 0xA0;

/// Shortest word with a code (two-letter words gain nothing from a one-byte code that a
/// two-byte literal pair does not already have).
const MIN_WORD: usize = 3;
/// Prefix bytes of two-byte codes.
const PREFIXES: usize = 8;
/// Fewest free byte values for the layer.
const MIN_FREE: usize = 16;
/// Whether data of `len` bytes is too long for the layer: offsets in the dictionary are 32 bits
/// (never on 32-bit targets).
fn too_long(len: usize) -> bool {
    u32::try_from(len).is_err()
}

/// The byte values that may become code bytes, in the order they do: those that are never in
/// UTF-8 text, control characters but tab and line breaks, then the bytes of UTF-8 sequences,
/// rarest in text first. Printable ASCII never does: new text often brings a character the
/// base lacks, and each costs an escape.
#[allow(clippy::cast_possible_truncation)] // byte values
pub(crate) const CODE_ORDER: [u8; 158] = {
    let mut order = [0u8; 158];
    let mut n = 0;
    let mut b = 0usize;
    while b < 256 {
        if b == 0xc0 || b == 0xc1 || b >= 0xf5 {
            order[n] = b as u8;
            n += 1;
        }
        b += 1;
    }
    b = 0;
    while b < 0x80 {
        if (b < 0x20 && b != 9 && b != 10 && b != 13) || b == 0x7f {
            order[n] = b as u8;
            n += 1;
        }
        b += 1;
    }
    let ranges = [(0xf0, 0xf5), (0xe0, 0xf0), (0xc2, 0xe0), (0x80, 0xc0)];
    let mut r = 0;
    while r < ranges.len() {
        b = ranges[r].0;
        while b < ranges[r].1 {
            order[n] = b as u8;
            n += 1;
            b += 1;
        }
        r += 1;
    }
    assert!(n == 158);
    order
};

const HASH_MUL: u64 = 0x9e37_79b9_7f4a_7c15;

/// Eight bytes of `text` at `at`, little-endian.
#[inline]
fn load(text: &[u8], at: usize) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&text[at..at + 8]);
    u64::from_le_bytes(bytes)
}

/// The key of the word `text[s..e]`: up to eight bytes, the word itself (little-endian; word
/// bytes are ASCII and never 0, so the key is never 0 and gives the length); a longer word, a
/// hash of its first and last eight bytes and its length with the top bit set (no short word's
/// key has it; words with one key are told apart by their bytes).
#[allow(clippy::inline_always)] // once per word, else not inlined: 4% of the layer's decoding
#[inline(always)]
fn key(text: &[u8], s: usize, e: usize) -> u64 {
    let len = e - s;
    if s + 8 > text.len() {
        // Shorter than eight bytes.
        return text[s..e].iter().rev().fold(0, |h, &b| h << 8 | u64::from(b));
    }
    let head = load(text, s);
    if len <= 8 {
        return head & (u64::MAX >> (64 - 8 * len));
    }
    let h = (head ^ load(text, e - 8).rotate_left(29) ^ len as u64).wrapping_mul(HASH_MUL);
    (h ^ h >> 29) | 1 << 63
}

/// The key [`Table`] files the word `text[s..e]` of key `k` ([`key`]) under: a word of more than
/// 16 bytes with its other bytes mixed in. Words of one [`key`] (their first and last eight bytes
/// and length) were compared with each other on every lookup, time quadratic in them (C25, sweep
/// W145). Its value moves a word in the table only.
#[inline]
fn whole(text: &[u8], (s, e): (usize, usize), k: u64) -> u64 {
    if e - s <= 16 { k } else { whole_long(text, (s, e), k) }
}

/// [`whole`] of a word of more than 16 bytes (out of line: few are).
#[inline(never)]
fn whole_long(text: &[u8], (s, e): (usize, usize), k: u64) -> u64 {
    (s + 8..e - 8).step_by(8).fold(k, |h, at| (h ^ load(text, at)).wrapping_mul(HASH_MUL).rotate_left(29) | 1 << 63)
}

#[cfg(any(test, not(all(target_arch = "x86_64", target_feature = "sse2"))))]
const ONES: u64 = u64::MAX / 255;
#[cfg(any(test, not(all(target_arch = "x86_64", target_feature = "sse2"))))]
const HIGH: u64 = ONES * 0x80;

/// The top bit of each byte of `y` (bytes below `0x80`) from `lo` to `hi`.
#[cfg(any(test, not(all(target_arch = "x86_64", target_feature = "sse2"))))]
const fn within(y: u64, lo: u64, hi: u64) -> u64 {
    y.wrapping_add(ONES * (0x80 - lo)) & !y.wrapping_add(ONES * (0x7f - hi)) & HIGH
}

/// The top bit of each byte of `x` that is a word byte, and of each that is a digit.
#[cfg(any(test, not(all(target_arch = "x86_64", target_feature = "sse2"))))]
const fn classes(x: u64) -> (u64, u64) {
    let y = x & !HIGH;
    let ascii = !x & HIGH;
    let digits = within(y, 0x30, 0x39) & ascii;
    ((within(y | (ONES * 0x20), 0x61, 0x7a) | eq(y, b'_')) & ascii | digits, digits)
}

/// Gathers the top bits of the bytes of `x` into the low eight bits (byte `i` to bit `i`).
#[cfg(any(test, not(all(target_arch = "x86_64", target_feature = "sse2"))))]
const fn gather(x: u64) -> u64 {
    (x >> 7).wrapping_mul(0x0102_0408_1020_4080) >> 56
}

/// Bytes of a block of the scan: one bit each in a mask.
const BLOCK: usize = 64;

/// Masks of the word bytes, the digits and the bytes that are not printable ASCII of a block
/// (bit `i`: byte `i`).
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
#[inline]
fn masks(bytes: &[u8]) -> (u64, u64, u64) {
    let (mut w, mut d, mut o) = (0, 0, 0);
    for k in 0..BLOCK / 16 {
        let (words, digits, odd) = masks16(bytes, 16 * k);
        w |= words << (16 * k);
        d |= digits << (16 * k);
        o |= odd << (16 * k);
    }
    (w, d, o)
}

/// [`masks`] of the sixteen bytes at `at` (SSE2; not inlined: four copies took 0.5 KB).
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
#[inline(never)]
#[allow(unsafe_code)]
fn masks16(bytes: &[u8], at: usize) -> (u64, u64, u64) {
    // SAFETY: built only where the target enables SSE2 (every x86-64 OS target does).
    unsafe { masks_sse2(bytes, at) }
}

/// See [`masks16`].
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
#[target_feature(enable = "sse2")]
fn masks_sse2(bytes: &[u8], at: usize) -> (u64, u64, u64) {
    use core::arch::x86_64::{_mm_and_si128, _mm_cmpeq_epi8, _mm_cmpgt_epi8, _mm_movemask_epi8, _mm_or_si128, _mm_set_epi64x, _mm_set1_epi8};
    #[allow(clippy::cast_possible_wrap)] // byte values as SSE2 takes them
    let set = |b: u8| _mm_set1_epi8(b as i8);
    #[allow(clippy::cast_possible_wrap)]
    let x = _mm_set_epi64x(load(bytes, at + 8) as i64, load(bytes, at) as i64);
    // Signed compares: bytes from 0x80 are below all others.
    let lower = _mm_or_si128(x, set(0x20));
    let letters = _mm_and_si128(_mm_cmpgt_epi8(lower, set(b'a' - 1)), _mm_cmpgt_epi8(set(b'z' + 1), lower));
    let digits = _mm_and_si128(_mm_cmpgt_epi8(x, set(b'0' - 1)), _mm_cmpgt_epi8(set(b'9' + 1), x));
    let words = _mm_or_si128(_mm_or_si128(letters, digits), _mm_cmpeq_epi8(x, set(b'_')));
    let odd = _mm_or_si128(_mm_cmpgt_epi8(set(0x20), x), _mm_cmpeq_epi8(x, set(0x7f)));
    #[allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)] // sixteen bits
    let bits = |m| u64::from(_mm_movemask_epi8(m) as u16);
    (bits(words), bits(digits), bits(odd))
}

/// [`masks`] eight bytes at a time.
#[cfg(not(all(target_arch = "x86_64", target_feature = "sse2")))]
#[inline]
fn masks(bytes: &[u8]) -> (u64, u64, u64) {
    masks_swar(bytes)
}

/// [`masks`] without SSE2.
#[cfg(any(test, not(all(target_arch = "x86_64", target_feature = "sse2"))))]
#[inline]
fn masks_swar(bytes: &[u8]) -> (u64, u64, u64) {
    let (mut words, mut digits, mut odd) = (0, 0, 0);
    for k in 0..BLOCK / 8 {
        let x = load(bytes, 8 * k);
        let (word_bytes, digit_bytes) = classes(x);
        let low = x & !HIGH;
        words |= gather(word_bytes) << (8 * k);
        digits |= gather(digit_bytes) << (8 * k);
        odd |= gather((x | within(low, 0, 0x1f) | eq(low, 0x7f)) & HIGH) << (8 * k);
    }
    (words, digits, odd)
}

/// The bytes of `text[at..at + 16]` that may be code bytes (bit `i`: byte `at + i`): not
/// printable ASCII, tab or a line break.
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
#[inline]
#[allow(unsafe_code)]
fn specials(text: &[u8], at: usize) -> u32 {
    // SAFETY: as in `masks`.
    unsafe { specials_sse2(text, at) }
}

/// See [`specials`].
#[cfg(all(target_arch = "x86_64", target_feature = "sse2"))]
#[target_feature(enable = "sse2")]
fn specials_sse2(text: &[u8], at: usize) -> u32 {
    use core::arch::x86_64::{_mm_andnot_si128, _mm_cmpeq_epi8, _mm_cmpgt_epi8, _mm_movemask_epi8, _mm_or_si128, _mm_set_epi64x, _mm_set1_epi8};
    #[allow(clippy::cast_possible_wrap)]
    let set = |b: u8| _mm_set1_epi8(b as i8);
    #[allow(clippy::cast_possible_wrap)]
    let x = _mm_set_epi64x(load(text, at + 8) as i64, load(text, at) as i64);
    let odd = _mm_or_si128(_mm_cmpgt_epi8(set(0x20), x), _mm_cmpeq_epi8(x, set(0x7f)));
    let breaks = _mm_or_si128(_mm_or_si128(_mm_cmpeq_epi8(x, set(b'\t')), _mm_cmpeq_epi8(x, set(b'\n'))), _mm_cmpeq_epi8(x, set(b'\r')));
    #[allow(clippy::cast_sign_loss)]
    let mask = _mm_movemask_epi8(_mm_andnot_si128(breaks, odd)) as u32;
    mask
}

/// [`specials`] eight bytes at a time.
#[cfg(not(all(target_arch = "x86_64", target_feature = "sse2")))]
#[inline]
fn specials(text: &[u8], at: usize) -> u32 {
    specials_swar(text, at)
}

/// [`specials`] without SSE2.
#[cfg(any(test, not(all(target_arch = "x86_64", target_feature = "sse2"))))]
#[inline]
fn specials_swar(text: &[u8], at: usize) -> u32 {
    let half = |x: u64| {
        let y = x & !HIGH;
        let breaks = eq(y, b'\t') | eq(y, b'\n') | eq(y, b'\r');
        #[allow(clippy::cast_possible_truncation)]
        let bits = gather((x | (within(y, 0, 0x1f) & !breaks) | eq(y, 0x7f)) & HIGH) as u32;
        bits
    };
    half(load(text, at)) | half(load(text, at + 8)) << 8
}

/// Calls `word` with the start and end of each word of `text`, in order, and `odd` with each
/// byte that is not printable ASCII (code bytes are among them), in order but before the words
/// of its block. Words are found 64 bytes at a time, from masks of the word bytes and the
/// digits ([`masks`]).
#[inline]
fn scan(text: &[u8], mut word: impl FnMut(usize, usize), mut odd: impl FnMut(u8)) {
    // Where the last run that went past its block ends.
    let mut next = 0usize;
    let mut block = 0;
    let mut tail = [0u8; BLOCK];
    while block < text.len() {
        let bytes = if block + BLOCK <= text.len() {
            &text[block..block + BLOCK]
        } else {
            // The last block, padded with zeros (neither word bytes nor odd ones).
            tail[..text.len() - block].copy_from_slice(&text[block..]);
            &tail[..]
        };
        let (w, d, mut o) = masks(bytes);
        while o != 0 {
            let i = o.trailing_zeros() as usize;
            if block + i < text.len() {
                odd(bytes[i]);
            }
            o &= o - 1;
        }
        // Runs start where a word byte follows another byte, from the end of the last one.
        let skip = next.saturating_sub(block);
        let mut starts = w & !(w << 1) & if skip < 64 { u64::MAX << skip } else { 0 };
        while starts != 0 {
            let i = starts.trailing_zeros() as usize;
            let len = (!(w >> i)).trailing_zeros() as usize;
            let (end, is_word) = if i + len < 64 {
                (block + i + len, len >= MIN_WORD && (d >> i) & ((1 << len) - 1) == 0)
            } else {
                let (end, digit) = run_on(text, block + 64);
                next = end;
                (end, end - block - i >= MIN_WORD && digit | (d >> i) == 0)
            };
            if is_word {
                word(block + i, end);
            }
            starts &= starts - 1;
        }
        block += BLOCK;
    }
}

/// The end of the run of word bytes going on at `at` in `text`, and whether it has a digit
/// there (as a word: 0 if not).
#[cold]
#[inline(never)]
fn run_on(text: &[u8], mut at: usize) -> (usize, u64) {
    let mut digit = 0;
    while let Some(&b) = text.get(at).filter(|b| b.is_ascii_alphanumeric() || **b == b'_') {
        digit |= u64::from(b.is_ascii_digit());
        at += 1;
    }
    (at, digit)
}

/// The top bit of each byte of `y` (bytes below `0x80`) that is `b`.
#[cfg(any(test, not(all(target_arch = "x86_64", target_feature = "sse2"))))]
const fn eq(y: u64, b: u8) -> u64 {
    let z = y ^ (ONES * b as u64);
    !(z.wrapping_add(!HIGH) | z) & HIGH
}

/// Calls `word` with the start and end of each word of `text`.
#[inline]
fn for_words(text: &[u8], word: impl FnMut(usize, usize)) {
    scan(text, word, |_| ());
}

/// A word of the base: where it first is, its length, how often it occurs, and its code
/// (`code_len` 0: none).
#[derive(Clone, Copy)]
struct Entry {
    start: u32,
    len: u32,
    count: u32,
    code: [u8; 2],
    code_len: u8,
}

/// Open-addressing table of the base's words (keys, and the entry of each), the entries in
/// the order the words first occur.
struct Table {
    keys: Vec<u64>,
    slots: Vec<u32>,
    shift: u32,
    entries: Vec<Entry>,
}

impl Table {
    #[allow(clippy::disallowed_methods)] // sized by `within`'s charge
    fn with_capacity(capacity: usize) -> Self {
        let size = (capacity * 2).next_power_of_two().max(64);
        Self { keys: vec![0; size], slots: vec![0; size], shift: 64 - size.trailing_zeros(), entries: Vec::new() }
    }

    /// The entry of the word `text[s..e]` (key `k`), or the free slot for it; `usize::MAX` past
    /// [`crate::PROBES`] probes.
    #[allow(clippy::inline_always)] // as `key`
    #[inline(always)]
    fn find(&self, base: &[u8], text: &[u8], (s, e): (usize, usize), k: u64) -> Result<usize, usize> {
        let mask = self.keys.len() - 1;
        #[allow(clippy::cast_possible_truncation)]
        let mut i = (k.wrapping_mul(HASH_MUL) >> self.shift) as usize;
        for _ in 0..crate::PROBES {
            let key = self.keys[i];
            if key == k {
                let index = self.slots[i] as usize;
                // A short word is its key; a long one is compared.
                let entry = &self.entries[index];
                if k >> 63 == 0 || (entry.len as usize == e - s && base[entry.start as usize..(entry.start + entry.len) as usize] == text[s..e]) {
                    return Ok(index);
                }
            } else if key == 0 {
                return Err(i);
            }
            i = (i + 1) & mask;
        }
        Err(usize::MAX)
    }

    #[allow(clippy::disallowed_methods)] // doubled within `within`'s room, charged before
    fn grow(&mut self) {
        let size = self.keys.len() * 2;
        let (keys, slots) = (core::mem::replace(&mut self.keys, vec![0; size]), core::mem::replace(&mut self.slots, vec![0; size]));
        self.shift -= 1;
        let mask = size - 1;
        for (&k, &slot) in keys.iter().zip(&slots).filter(|(k, _)| **k != 0) {
            #[allow(clippy::cast_possible_truncation)]
            let mut i = (k.wrapping_mul(HASH_MUL) >> self.shift) as usize;
            while self.keys[i] != 0 {
                i = (i + 1) & mask;
            }
            self.keys[i] = k;
            self.slots[i] = slot;
        }
    }
}

/// Slack after the end of restored and rewritten text: words and plain bytes are copied in
/// pieces of fixed length (without calls to `memcpy`), past the end of what they write.
const SLACK: usize = 16;

/// Copies `src` to `out[at..]`, writing up to `SLACK` bytes past its end where `src` is
/// followed by enough bytes in `text` (`src` = `text[s..e]`).
#[inline]
fn put(out: &mut [u8], at: usize, text: &[u8], (s, e): (usize, usize)) {
    if e - s <= SLACK && s + SLACK <= text.len() {
        out[at..at + SLACK].copy_from_slice(&text[s..s + SLACK]);
    } else {
        out[at..at + e - s].copy_from_slice(&text[s..e]);
    }
}

/// The dictionary of a base: the code of each word, and the code bytes.
pub(crate) struct Dict<'a> {
    base: &'a [u8],
    table: Table,
    /// Per byte value: 1 one-byte code, 2 prefix, 3 escape, 0 plain.
    kind: [u8; 256],
    escape: u8,
    /// The word (start, length) of each code: one-byte codes by their byte, two-byte codes at
    /// `256 + 256 * prefix index + second byte`.
    words: Vec<(u32, u32)>,
    prefix_index: [u8; 256],
    /// Two-byte codes given.
    two: usize,
}

impl<'a> Dict<'a> {
    /// The dictionary of `base`, if it has enough free byte values and repeated words, and the
    /// base rewritten with it.
    pub(crate) fn new(base: &'a [u8]) -> Option<(Self, Vec<u8>)> {
        Self::within(base, usize::MAX).ok().flatten()
    }

    /// [`Dict::new`] taking at most `room` bytes as it is made (`usize::MAX`: no limit), else
    /// too large: its tables as they grow, the occurrences (with a limit room made for all a base
    /// may hold: a word of 3 bytes and a byte between, no table grown), the ranked words and the
    /// rewritten base.
    #[allow(clippy::cast_possible_truncation, clippy::too_many_lines)]
    #[allow(clippy::disallowed_methods)] // each table charged against the room (`taken`) before it grows, within what a `Vec` holds (above); the rewritten base the base and `SLACK`
    pub(crate) fn within(base: &'a [u8], room: usize) -> Result<Option<(Self, Vec<u8>)>, Error> {
        if too_long(base.len()) {
            return Ok(None);
        }
        let limited = room != usize::MAX;
        let capacity = base.len() / 32 + 64;
        // Without a limit room for a word every 8 bytes, grown by doubling (to 4 times that at
        // most), unless that passes what a `Vec` holds (32-bit targets, 512 MiB of text and more:
        // doubling panicked with "capacity overflow", council round 14, Neon M2): then room for
        // half of all a base may hold (a word of 3 bytes and a byte between), which one doubling
        // holds, and past what that doubling holds in a `Vec` (1 GiB of text), all, made once,
        // else too large. Round 14's room for all from 512 MiB on refused texts that the doubling
        // from a word every 8 bytes held (council round 15, Sol M4).
        let all = base.len() / (MIN_WORD + 1) + 1;
        let most = if limited || all >= isize::MAX.unsigned_abs() / 8 {
            all
        } else if base.len() / 8 > isize::MAX.unsigned_abs() / 32 {
            all.div_ceil(2)
        } else {
            base.len() / 8
        };
        // Keys and slots, 12 bytes a slot, and the occurrences.
        let mut taken = (capacity * 2).next_power_of_two().max(64).saturating_mul(12).saturating_add(most.saturating_mul(8));
        if taken > room || most > isize::MAX.unsigned_abs() / 8 {
            return Err(Error::TooLarge);
        }
        let mut table = Table::with_capacity(capacity);
        // Where each word of the base is and its entry, for rewriting the base without looking
        // its words up again. Code bytes are never word bytes: only the others count as used.
        let mut occurrences: Vec<(u32, u32)> = Vec::with_capacity(most);
        // Past 256 MiB of text (32-bit targets) the tables grow within the caller's room and,
        // beyond what they took first, within what a `Vec` holds: past 2^26 words the entries'
        // doubling and past 2^27 slots the keys' panicked (council round 14, Neon M2). Round 14
        // charged all the room against what one `Vec` holds, which refused texts the caller's room
        // held (council round 15, Sol M4). Below, the most words a text holds keep each table in
        // it and the charges in 32 bits.
        let room = if base.len() > isize::MAX.unsigned_abs() / 8 { room.min(taken.saturating_add(isize::MAX.unsigned_abs())) } else { room };
        let mut used = [false; 256];
        let mut over = false;
        scan(
            base,
            #[inline(always)]
            |at, end| {
                let k = whole(base, (at, end), key(base, at, end));
                let index = match table.find(base, base, (at, end), k) {
                    Ok(index) => {
                        table.entries[index].count += 1;
                        index
                    }
                    // Past the room nothing more is entered (the table never fills up); a run
                    // past `PROBES`, crafted, is too large (C26, sweep W145).
                    Err(i) if over || i == usize::MAX => {
                        over = true;
                        return;
                    }
                    Err(i) => {
                        let index = table.entries.len();
                        // The tables grow by doubling, each moved while both are held: checked
                        // against the room before.
                        if index == table.entries.capacity() {
                            let more = index.max(4);
                            if taken.saturating_add(16 * (index + more)) > room {
                                over = true;
                                return;
                            }
                            table.entries.reserve_exact(more);
                            taken += 16 * more;
                        }
                        table.keys[i] = k;
                        table.slots[i] = index as u32;
                        table.entries.push(Entry { start: at as u32, len: (end - at) as u32, count: 1, code: [0; 2], code_len: 0 });
                        if table.entries.len() * 2 > table.keys.len() {
                            let size = table.keys.len();
                            if taken.saturating_add(24 * size) > room {
                                over = true;
                                return;
                            }
                            table.grow();
                            taken += 12 * size;
                        }
                        index
                    }
                };
                occurrences.push((at as u32, index as u32));
            },
            |b| used[usize::from(b)] = true,
        );
        if over {
            return Err(Error::TooLarge);
        }
        let (mut free, mut n) = ([0u8; CODE_ORDER.len()], 0);
        for &b in &CODE_ORDER {
            free[n] = b;
            n += usize::from(!used[usize::from(b)]);
        }
        if n < MIN_FREE {
            return Ok(None);
        }
        // The ranked words and their sort's copy, the codes' words and the rewritten base.
        if taken.saturating_add(16 * table.entries.len() + 8 * (256 + 256 * PREFIXES)).saturating_add(base.len() + SLACK) > room {
            return Err(Error::TooLarge);
        }
        let (escape, prefixes, ones) = (free[0], &free[1..=PREFIXES], &free[PREFIXES + 1..n]);
        let capacity = ones.len() + PREFIXES * 256;
        // Most frequent first, then by first occurrence: the words occurring twice or more, in
        // the order they first occur, sorted stably by count (a radix sort: the library's sorts
        // took 16 KB of the decoder).
        let mut ranked: Vec<u64> = Vec::with_capacity(table.entries.len());
        ranked.extend(table.entries.iter().enumerate().filter(|(_, e)| e.count >= 2).map(|(k, e)| u64::from(u32::MAX - e.count) << 32 | k as u64));
        if ranked.is_empty() {
            return Ok(None);
        }
        sort_high(&mut ranked);
        ranked.truncate(capacity);
        let mut kind = [0u8; 256];
        kind[usize::from(escape)] = 3;
        let mut prefix_index = [0u8; 256];
        for (i, &p) in prefixes.iter().enumerate() {
            kind[usize::from(p)] = 2;
            prefix_index[usize::from(p)] = i as u8;
        }
        for &o in ones {
            kind[usize::from(o)] = 1;
        }
        let mut words = vec![(0u32, 0u32); 256 + 256 * PREFIXES];
        for (rank, &k) in ranked.iter().enumerate() {
            let e = &mut table.entries[k as u32 as usize];
            if rank < ones.len() {
                e.code = [ones[rank], 0];
                e.code_len = 1;
                words[usize::from(ones[rank])] = (e.start, e.len);
            } else {
                let j = rank - ones.len();
                e.code = [prefixes[j / 256], (j % 256) as u8];
                e.code_len = 2;
                words[256 + j] = (e.start, e.len);
            }
        }
        let two = ranked.len().saturating_sub(ones.len());
        // The base has no code bytes to escape.
        let mut rewritten = vec![0; base.len() + SLACK];
        let (mut last, mut len) = (0, 0);
        for &(start, index) in &occurrences {
            let entry = &table.entries[index as usize];
            if entry.code_len > 0 {
                put(&mut rewritten, len, base, (last, start as usize));
                len += start as usize - last;
                rewritten[len..len + 2].copy_from_slice(&entry.code);
                len += usize::from(entry.code_len);
                last = (start + entry.len) as usize;
            }
        }
        rewritten.truncate(len);
        rewritten.extend_from_slice(&base[last..]);
        Ok(Some((Self { base, table, kind, escape, words, prefix_index, two }, rewritten)))
    }

    /// The memory the dictionary keeps.
    fn memory(&self) -> usize {
        12 * self.table.keys.len() + 16 * self.table.entries.capacity() + 8 * self.words.len()
    }

    /// The entry of the word `text[s..e]`, if the base has it.
    #[inline]
    fn entry(&self, text: &[u8], s: usize, e: usize) -> Option<&Entry> {
        self.table.find(self.base, text, (s, e), whole(text, (s, e), key(text, s, e))).ok().map(|k| &self.table.entries[k])
    }

    /// `text` with the dictionary's words replaced by their codes and code bytes escaped.
    #[allow(clippy::disallowed_methods)] // encoder: at most 2 bytes a byte of the text held (each code byte escaped)
    pub(crate) fn rewrite(&self, text: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(text.len() + text.len() / 64);
        // Bytes from `plain` on are not written yet, those to `at` are checked for code bytes.
        let (mut at, mut plain) = (0, 0);
        let escape = |out: &mut Vec<u8>, at: usize, end: usize, plain: &mut usize| {
            for (i, &b) in text[at..end].iter().enumerate() {
                if self.kind[usize::from(b)] != 0 {
                    out.extend_from_slice(&text[*plain..at + i]);
                    out.push(self.escape);
                    *plain = at + i;
                }
            }
        };
        for_words(text, |s, e| {
            if let Some(entry) = self.entry(text, s, e).filter(|entry| entry.code_len > 0) {
                escape(&mut out, at, s, &mut plain);
                out.extend_from_slice(&text[plain..s]);
                out.extend_from_slice(&entry.code[..usize::from(entry.code_len)]);
                (at, plain) = (e, e);
            }
        });
        escape(&mut out, at, text.len(), &mut plain);
        out.extend_from_slice(&text[plain..]);
        out
    }

    /// The text `rewritten` stands for, which must be `len` bytes long.
    fn restore(&self, rewritten: &[u8], len: usize) -> Result<Vec<u8>, Error> {
        let mut out = crate::zeroed(len.checked_add(SLACK).ok_or(Error::TooLarge)?)?;
        let (mut i, mut at) = (0, 0);
        loop {
            // Sixteen bytes at a time up to the first that may be a code byte, copied as
            // sixteen; then a byte at a time.
            while i + 16 <= rewritten.len() {
                let mask = specials(rewritten, i);
                let n = if mask == 0 { 16 } else { mask.trailing_zeros() as usize };
                if at + n > len {
                    return Err(Error::Corrupt);
                }
                out[at..at + 16].copy_from_slice(&rewritten[i..i + 16]);
                at += n;
                i += n;
                if n < 16 {
                    break;
                }
            }
            let Some(&b) = rewritten.get(i) else { break };
            let kind = self.kind[usize::from(b)];
            if kind == 0 {
                if at == len {
                    return Err(Error::Corrupt);
                }
                out[at] = b;
                at += 1;
                i += 1;
                continue;
            }
            let next = if kind == 1 { 0 } else { *rewritten.get(i + 1).ok_or(Error::Corrupt)? };
            let word = match kind {
                1 => {
                    i += 1;
                    self.words[usize::from(b)]
                }
                2 => {
                    i += 2;
                    let k = 256 * usize::from(self.prefix_index[usize::from(b)]) + usize::from(next);
                    if k >= self.two {
                        return Err(Error::Corrupt);
                    }
                    self.words[256 + k]
                }
                _ => {
                    i += 2;
                    // Only code bytes are escaped (FORMAT.md, word layer).
                    if at == len || self.kind[usize::from(next)] == 0 {
                        return Err(Error::Corrupt);
                    }
                    out[at] = next;
                    at += 1;
                    continue;
                }
            };
            // A one-byte code without a word (fewer repeated words than codes) is refused.
            let (start, n) = (word.0 as usize, word.1 as usize);
            if n == 0 || at + n > len {
                return Err(Error::Corrupt);
            }
            put(&mut out, at, self.base, (start, start + n));
            at += n;
        }
        if at == len {
            out.truncate(len);
            Ok(out)
        } else {
            Err(Error::Corrupt)
        }
    }
}

/// Sorts `keys` by their upper 32 bits, keeping the order of equal ones (a radix sort, a byte
/// at a time from the lowest).
#[allow(clippy::disallowed_methods)] // a copy of the keys held
fn sort_high(keys: &mut Vec<u64>) {
    let mut sorted = vec![0u64; keys.len()];
    for shift in [32, 40, 48, 56] {
        let mut starts = [0usize; 257];
        for &k in keys.iter() {
            starts[((k >> shift) & 255) as usize + 1] += 1;
        }
        if starts.contains(&keys.len()) {
            continue;
        }
        for i in 1..257 {
            starts[i] += starts[i - 1];
        }
        for &k in keys.iter() {
            let digit = ((k >> shift) & 255) as usize;
            sorted[starts[digit]] = k;
            starts[digit] += 1;
        }
        core::mem::swap(keys, &mut sorted);
    }
}

/// The layer's header: the tag and the size difference.
fn header(base_len: usize, new_len: usize) -> Vec<u8> {
    let mut out = vec![WORDS_BYTE];
    let diff = new_len as i128 - base_len as i128;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    write_varint(&mut out, ((diff << 1) ^ (diff >> 127)) as u64);
    out
}

/// The word layer's delta, if the options allow it, the new data looks like text and the
/// layer is worth trying ([`trial`]); against the plain delta where that is not clear. With its
/// modelled decoding time where known.
#[allow(clippy::disallowed_methods)] // encoder: a header and the inner delta held
pub(crate) fn with_words(base: &[u8], new: &[u8], options: Options) -> Option<(Vec<u8>, Option<u64>)> {
    // The rewrite of `new` holds at most 2 bytes a byte, grown by doubling: within what a `Vec`
    // holds below a quarter of it (32-bit targets: 1 GiB of text panicked; council round 16, Neon M5).
    if !options.words || options.text || too_long(new.len()) || new.len() > isize::MAX.unsigned_abs() / 4 || !crate::encode::looks_textual(new) {
        return None;
    }
    let changed = changed(base, new);
    let mut words = 0;
    for_words(changed, |_, _| words += 1);
    if words < MIN_FRESH {
        return None;
    }
    let (dict, rewritten_base) = Dict::new(base)?;
    let trial = trial(&dict, changed);
    if trial == Trial::Skip {
        return None;
    }
    let inner = Options { words: false, text: true, ..options.base64(false) };
    // With its modelled decoding time: the inner delta's and the layer's own.
    let layered = || {
        let (inner, time) = crate::encode_text_timed(&rewritten_base, &dict.rewrite(new), inner);
        // The layer holds a core delta only.
        inner.first().is_some_and(|&b| crate::is_core(b)).then(|| {
            let mut out = header(base.len(), new.len());
            out.extend_from_slice(&inner);
            (out, time.map(|t| t + crate::encode::words_cost(base.len(), new.len())))
        })
    };
    if trial == Trial::Alone {
        return layered();
    }
    let plain = Options { words: false, ..options };
    let level = options.tuned().level;
    let mut both = crate::parallel(2, options.job_threads(new.len(), &[level, level]), |k| match k {
        0 => layered(),
        _ => Some(crate::encode_text_timed(base, new, plain)),
    });
    let plain = both.pop()??;
    let Some(layered) = both.pop()? else {
        return Some(plain);
    };
    // Where both decoding times are modelled, the level's cap between them, as between the
    // bodies of its levels ([`crate::encode::Config::chosen_body`]); else the smaller.
    let chosen = match (layered.1, plain.1) {
        (Some(lt), Some(pt)) => options.tuned().config().chosen_body(&[(layered.0.len(), lt), (plain.0.len(), pt)], base.len()),
        _ => None,
    };
    let layered_kept = chosen.map_or(layered.0.len() < plain.0.len(), |k| k == 0);
    Some(if layered_kept { layered } else { plain })
}

/// How the layer is tried.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Trial {
    Skip,
    /// The layer and the plain delta, keeping the smaller.
    Both,
    /// The layer only.
    Alone,
}

/// Words of the new data with a code that follow another word than in the base: new text
/// made of the base's words, the layer's gain (each about a tenth of a byte, on the tuning
/// pairs). Fewer than this, a few bytes to gain, do not pay for a second encode: the layer is
/// not tried.
const MIN_FRESH: usize = 32;
/// From this many such words, and at most one code byte of the new data (each costs an
/// escape) per two of them, the layer alone is coded.
const ALONE_FRESH: usize = 256;

/// Bytes around the changed part of the new data where its words may still be fresh (the
/// words at its edges).
const EDGE: usize = 64;

/// The part of `new` that differs from the base and the words at its edges: outside it, words
/// follow the words they follow in the base.
fn changed<'a>(base: &[u8], new: &'a [u8]) -> &'a [u8] {
    let prefix = crate::encode::match_len(base, new);
    let suffix = crate::encode::common_suffix(&base[prefix..], &new[prefix..]);
    &new[prefix.saturating_sub(EDGE)..(new.len() - suffix + EDGE).min(new.len())]
}

/// How to try the layer for `new`, the changed part of the new data.
fn trial(dict: &Dict<'_>, new: &[u8]) -> Trial {
    let (fresh, escapes) = fresh_words(dict, new);
    if fresh < MIN_FRESH {
        Trial::Skip
    } else if fresh >= ALONE_FRESH && escapes * 2 <= fresh {
        Trial::Alone
    } else {
        Trial::Both
    }
}

/// A word's key with all its bits mixed (a short word's key is the word).
fn mixed(k: u64) -> u64 {
    if k >> 63 != 0 {
        return k;
    }
    let len = u64::from(8 - k.leading_zeros() / 8);
    let h = (len ^ k).wrapping_mul(HASH_MUL).rotate_left(29);
    h ^ (h >> 31)
}

/// The words of `new` with a code that follow another word than in the base (by a filter of
/// the base's word pairs), and its code bytes.
#[allow(clippy::disallowed_methods)] // a bit filter: at most 2^29 bits (64 MiB) on 32-bit targets
fn fresh_words(dict: &Dict<'_>, new: &[u8]) -> (usize, usize) {
    let base = dict.base;
    let pairs: usize = dict.table.entries.iter().map(|e| e.count as usize).sum();
    let max_bits = if usize::BITS <= 32 { 1 << 29 } else { (usize::MAX >> 1) + 1 };
    let bits = pairs.saturating_mul(16).clamp(64, max_bits).next_power_of_two();
    let mut filter = vec![0u64; bits / 64];
    let mask = bits as u64 - 1;
    let probes = |prev: u64, h: u64| {
        let k = (prev.rotate_left(17) ^ h).wrapping_mul(HASH_MUL);
        (k & mask, (k >> 32) & mask)
    };
    let mut prev = u64::MAX;
    for_words(base, |s, e| {
        let h = mixed(key(base, s, e));
        let (a, b) = probes(prev, h);
        filter[(a >> 6) as usize] |= 1 << (a & 63);
        filter[(b >> 6) as usize] |= 1 << (b & 63);
        prev = h;
    });
    let (mut fresh, mut escapes) = (0usize, 0usize);
    prev = u64::MAX;
    for_words(new, |s, e| {
        let k = key(new, s, e);
        let (a, b) = probes(prev, mixed(k));
        let seen = filter[(a >> 6) as usize] & (1 << (a & 63)) != 0 && filter[(b >> 6) as usize] & (1 << (b & 63)) != 0;
        if !seen && dict.table.find(base, new, (s, e), whole(new, (s, e), k)).is_ok_and(|k| dict.table.entries[k].code_len > 0) {
            fresh += 1;
        }
        prev = mixed(k);
    });
    for &b in new {
        escapes += usize::from(dict.kind[usize::from(b)] != 0);
    }
    (fresh, escapes)
}

pub(crate) fn decoded_len(base_len: usize, delta: &[u8]) -> Result<usize, Error> {
    let (zigzag, _) = read_varint(delta.get(1..).ok_or(Error::Truncated)?)?;
    crate::len_after(base_len, zigzag)
}

/// The inner delta of a delta of this layer (after its size difference).
pub(crate) fn inner(delta: &[u8]) -> Result<&[u8], Error> {
    let (_, used) = read_varint(delta.get(1..).ok_or(Error::Truncated)?)?;
    Ok(&delta[1 + used..])
}

/// Decodes a delta of this layer against `base`.
pub(crate) fn decode(base: &[u8], delta: &[u8], lim: crate::Lim<'_>, spare: &mut crate::codec::Spare) -> Result<Vec<u8>, Error> {
    let len = decoded_len(base.len(), delta)?;
    lim.output(len)?;
    let inner = inner(delta)?;
    // The inner delta is a core delta (the layer is not nested).
    crate::core_inner(inner)?;
    // With a limit, all the chain may take is held while the dictionary is made, what it keeps
    // with the rewritten base after.
    let room = if lim.limited() { lim.avail() } else { usize::MAX };
    let hold = lim.hold(if lim.limited() { room } else { 0 })?;
    let (dict, rewritten_base) = Dict::within(base, room)?.ok_or(Error::Corrupt)?;
    if lim.limited() {
        hold.give(room.saturating_sub(dict.memory() + rewritten_base.capacity()));
    }
    // Each byte of the new data takes at most two of the rewritten text.
    let keep = hold.keeper();
    let rewritten = crate::decode_one_with(&rewritten_base, inner, keep.lim(len.saturating_mul(2)), spare)?;
    dict.restore(&rewritten, len)
}

/// Research: the layer's delta, whatever its size.
#[cfg(ndelta_research)]
#[must_use]
#[allow(clippy::disallowed_methods)] // research builds only: a header and the inner delta
pub fn research_encode(base: &[u8], new: &[u8], options: Options) -> Option<Vec<u8>> {
    let (dict, rewritten_base) = Dict::new(base)?;
    let inner = Options { words: false, text: true, ..options.base64(false) };
    let mut out = header(base.len(), new.len());
    out.extend_from_slice(&crate::encode_one(&rewritten_base, &dict.rewrite(new), inner));
    Some(out)
}

/// Research: builds the dictionary of `base` (`what` 0), and restores the rewritten base (1).
#[cfg(ndelta_research)]
#[must_use]
pub fn research_dict(base: &[u8], what: u8) -> usize {
    let Some((dict, rewritten)) = Dict::new(base) else { return 0 };
    if what == 1 {
        return dict.restore(&rewritten, base.len()).map_or(0, |r| r.len());
    }
    rewritten.len()
}

/// Research: the test's counts for a pair (fresh words, escapes, code bytes, words with a
/// code), empty without a dictionary.
#[cfg(ndelta_research)]
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn research_features(base: &[u8], new: &[u8]) -> Vec<f64> {
    let Some((dict, _)) = Dict::new(base) else { return Vec::new() };
    let (fresh, escapes) = fresh_words(&dict, changed(base, new));
    let free = dict.kind.iter().filter(|&&k| k != 0).count();
    let coded = dict.table.entries.iter().filter(|e| e.code_len > 0).count();
    vec![fresh as f64, escapes as f64, free as f64, coded as f64]
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// A text of 512 MiB of 2^27 + 1 short words has its dictionary on 32-bit targets: its
    /// occurrences start at half of all a text may hold and double once within what a `Vec`
    /// holds (doubled from a word every 8 bytes, they asked for 2 GiB and panicked with
    /// "capacity overflow", council round 14, Neon M2; round 14 then refused the dictionary,
    /// council round 15, Sol M4). About 2.3 GB: run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "2.3 GB: run alone"]
    fn texts_of_512_mib_of_short_words_have_their_dictionary() {
        let words = (1 << 27) + 1;
        let base = b"aaa ".repeat(words);
        let (dict, rewritten) = Dict::within(&base, usize::MAX).expect("held").expect("a dictionary");
        assert_eq!((dict.two, rewritten.len()), (0, 2 * words));
    }

    /// Bytes of words: 1 letters and `_`, 2 digits (a run with a digit is no word: numbers,
    /// versions and hashes change in place, and a code would turn a changed digit into a changed
    /// word).
    #[allow(clippy::cast_possible_truncation)] // byte values
    const WORD: [u8; 256] = {
        let mut table = [0u8; 256];
        let mut b = 0;
        while b < 256 {
            let c = b as u8;
            table[b] = if c.is_ascii_alphabetic() || c == b'_' {
                1
            } else if c.is_ascii_digit() {
                2
            } else {
                0
            };
            b += 1;
        }
        table
    };

    /// `n` distinct words of 20 bytes with the same first and last eight bytes, each twice.
    fn alike_words(n: usize) -> Vec<u8> {
        let mut text = Vec::new();
        for k in 0..2 * n {
            let m = k % n;
            text.extend_from_slice(b"aaaaaaaa");
            #[allow(clippy::cast_possible_truncation)]
            text.extend([m / 17_576, m / 676 % 26, m / 26 % 26, m % 26].map(|d| b'a' + d as u8));
            text.extend_from_slice(b"zzzzzzzz ");
        }
        text
    }

    /// Words of one [`key`] are filed apart ([`whole`]): their dictionary in time linear in them
    /// (each lookup compared the word with all before of its key: 32,768 such took seconds; C25,
    /// sweep W145), each word its own entry.
    #[test]
    fn words_of_one_key_are_found_in_linear_time() {
        let text = alike_words(64);
        let (dict, _) = Dict::new(&text).unwrap();
        assert_eq!(dict.table.entries.len(), 64);
        assert!(dict.table.entries.iter().all(|e| e.count == 2));
        let time = |n: usize| {
            let text = alike_words(n);
            let start = std::time::Instant::now();
            let _ = Dict::within(&text, usize::MAX);
            start.elapsed()
        };
        let (one, eight) = ((0..3).map(|_| time(4096)).min().unwrap(), (0..3).map(|_| time(32_768)).min().unwrap());
        assert!(eight.as_nanos() <= 8 * one.as_nanos() + 20_000_000, "{one:?} for 4,096 words, {eight:?} for 32,768");
    }

    /// `n` distinct words of eight letters whose slots in the table ([`Table::find`]) all lie in its
    /// first 1/1024: a short word's key is its bytes, so crafted text chooses its slot.
    fn one_run(n: usize) -> Vec<u8> {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut text = Vec::new();
        while text.len() < 9 * n {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let word: [u8; 8] = core::array::from_fn(|i| b'a' + ((x >> (5 * i)) % 26) as u8);
            if u64::from_le_bytes(word).wrapping_mul(HASH_MUL) >> 54 == 0 {
                text.extend_from_slice(&word);
                text.push(b' ');
            }
        }
        text
    }

    /// Words whose slots make one run are refused, in time linear in them (C26, sweep W145: each
    /// insertion walked the run, time quadratic in the base on the decoder's side): the decoder's
    /// table is too large, the encoder makes none (the layer is not used).
    #[test]
    fn words_of_one_slot_run_are_refused_in_linear_time() {
        let (few, many) = (one_run(4096), one_run(32_768));
        let time = |text: &[u8]| {
            let start = std::time::Instant::now();
            let _ = Dict::within(text, usize::MAX);
            start.elapsed()
        };
        let (one, eight) = ((0..3).map(|_| time(&few)).min().unwrap(), (0..3).map(|_| time(&many)).min().unwrap());
        // 32,768 insertions each walking the run of those before: 64 times the work of 4,096.
        assert!(eight.as_nanos() <= 8 * one.as_nanos() + 20_000_000, "{one:?} for 4,096 words, {eight:?} for 32,768");
        assert!(Dict::within(&one_run(64), usize::MAX).is_ok());
        assert_eq!(Dict::within(&many, usize::MAX).err(), Some(Error::TooLarge));
        assert!(Dict::new(&many).is_none());
    }

    #[test]
    fn masks_agree() {
        // The SSE2 masks and the eight-byte ones, against a byte at a time.
        let mut state = 3u64;
        for _ in 0..2000 {
            let bytes: Vec<u8> = (0..BLOCK + 16)
                .map(|_| {
                    state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                    (state >> 56) as u8
                })
                .collect();
            let (mut w, mut d, mut o) = (0, 0, 0);
            for (i, &b) in bytes[..BLOCK].iter().enumerate() {
                w |= u64::from(WORD[usize::from(b)] != 0) << i;
                d |= u64::from(WORD[usize::from(b)] == 2) << i;
                o |= u64::from(!(0x20..0x7f).contains(&b)) << i;
            }
            assert_eq!(masks(&bytes), (w, d, o));
            assert_eq!(masks_swar(&bytes), (w, d, o));
            #[allow(clippy::cast_possible_truncation)]
            let special = (o & 0xffff) as u32 & !bytes[..16].iter().enumerate().fold(0, |m, (i, &b)| m | u32::from(b"\t\n\r".contains(&b)) << i);
            assert_eq!(specials(&bytes, 0), special);
            assert_eq!(specials_swar(&bytes, 0), special);
        }
    }

    #[test]
    fn rewrite_restores() {
        let base = b"the quick brown fox jumps over the lazy dog; the fox, the dog, quick quick".repeat(3);
        let (dict, rewritten_base) = Dict::new(&base).unwrap();
        assert_eq!(rewritten_base, dict.rewrite(&base));
        // Code bytes (unused in the base) in the new data are escaped.
        let mut new = b"the dog and the fox: quick! \x01\x02\xff the lazy cat".to_vec();
        new.extend_from_slice(&base);
        let rewritten = dict.rewrite(&new);
        assert!(rewritten.len() < new.len());
        assert_eq!(dict.restore(&rewritten, new.len()).unwrap(), new);
        assert_eq!(dict.restore(&rewritten_base, base.len()).unwrap(), base);
    }

    #[test]
    fn layer_round_trip() {
        let base = b"fn main() { let value = compute(input); println!(\"{value}\"); }\n".repeat(20);
        let mut new = base.clone();
        // New lines of the base's words in other orders.
        let words = ["main", "value", "compute", "input", "println", "let"];
        let mut line = Vec::new();
        for k in 0..200 {
            line.extend_from_slice(words[k * 7 % words.len()].as_bytes());
            line.push(if k % 9 == 8 { b'\n' } else { b' ' });
        }
        new.splice(300..300, line.iter().copied());
        let (dict, _) = Dict::new(&base).unwrap();
        assert_ne!(trial(&dict, &new), Trial::Skip);
        let delta = with_words(&base, &new, Options::level(5)).unwrap().0;
        assert_eq!(delta[0], WORDS_BYTE);
        assert_eq!(crate::decode_one(&base, &delta, crate::Lim::none(usize::MAX)).unwrap(), new);
        assert_eq!(crate::decoded_len(base.len(), &delta).unwrap(), new.len());
        // Small edits do not try it.
        let mut edit = base.clone();
        edit[100] = b'#';
        assert_eq!(trial(&dict, &edit), Trial::Skip);
    }

    #[test]
    fn scan_finds_words() {
        // Against a byte at a time, on texts of bytes from a small set, runs across blocks.
        let set = b"aZ_9 \n\t\x01\x7f\xc3\xffxyz";
        let mut state = 7u64;
        for len in (0..300).chain([1000, 4099]) {
            for _ in 0..4 {
                let text: Vec<u8> = (0..len)
                    .map(|_| {
                        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                        let r = (state >> 33) as usize;
                        // Long runs of letters as often as the rest.
                        if r.is_multiple_of(3) { b"abc"[r / 3 % 3] } else { set[r / 3 % set.len()] }
                    })
                    .collect();
                let (mut words, mut odd) = (Vec::new(), Vec::new());
                scan(&text, |s, e| words.push((s, e)), |b| odd.push(b));
                let (mut expected, mut at) = (Vec::new(), 0);
                while at < text.len() {
                    let end = at + text[at..].iter().take_while(|&&b| WORD[usize::from(b)] != 0).count();
                    if end - at >= MIN_WORD && text[at..end].iter().all(|&b| WORD[usize::from(b)] == 1) {
                        expected.push((at, end));
                    }
                    at = end.max(at + 1);
                }
                assert_eq!(words, expected);
                let mut odd_expected: Vec<u8> = text.iter().copied().filter(|&b| !(0x20..0x7f).contains(&b)).collect();
                odd.sort_unstable();
                odd_expected.sort_unstable();
                assert_eq!(odd, odd_expected);
            }
        }
    }

    #[test]
    fn word_classes() {
        for b in 0..=255u8 {
            for at in 0..8 {
                let mut bytes = *b"abcdefgh";
                bytes[at] = b;
                let (word, digit) = classes(u64::from_le_bytes(bytes));
                let bit = 0x80u64 << (8 * at);
                assert_eq!(word & bit != 0, WORD[usize::from(b)] != 0, "{b}");
                assert_eq!(digit & bit != 0, WORD[usize::from(b)] == 2, "{b}");
                assert_eq!((word | bit) ^ bit, HIGH ^ bit, "{b}");
            }
        }
    }

    #[test]
    fn corrupt_layers_are_refused() {
        let base = b"alpha beta gamma delta alpha beta gamma delta\n".repeat(10);
        let (dict, _) = Dict::new(&base).unwrap();
        let one = (0..=255u8).find(|&b| dict.kind[usize::from(b)] == 1).unwrap();
        let prefix = (0..=255u8).find(|&b| dict.kind[usize::from(b)] == 2).unwrap();
        // A code at the end, a cut prefix or escape, a rank without a word, a wrong length.
        assert_eq!(dict.restore(&[b'x', one], 1 + dict.words[usize::from(one)].1 as usize).is_ok(), dict.words[usize::from(one)].1 > 0);
        assert!(dict.restore(&[prefix], 1).is_err());
        assert!(dict.restore(&[dict.escape], 1).is_err());
        assert!(dict.restore(&[prefix, 255], 10).is_err());
        assert!(dict.restore(b"abc", 4).is_err());
    }

    /// A text of 768 MiB of long words, fewer than one every 8 bytes, has its dictionary on
    /// 32-bit targets, as it had before council round 14: its occurrences start at a word every
    /// 8 bytes and grow at most once within what a `Vec` holds, and the caller's room is the
    /// tables' (round 14's fix refused it, reserving room for a word every 4 bytes and charging
    /// all the tables against what one `Vec` holds; council round 15, Sol M4). 3 GB of address
    /// space, 0.9 GB written: run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "3 GB of address space: run alone"]
    fn long_words_past_512_mib_have_their_dictionary() {
        let sentence: Vec<u8> = (0..100u32).flat_map(|k| (0..60u32).map(move |i| b'a' + ((k * 7 + i) % 26) as u8).chain(*b" ")).collect();
        let base = sentence.repeat((768 << 20) / sentence.len());
        let made = Dict::within(&base, usize::MAX);
        assert!(matches!(made, Ok(Some(_))), "{:?}", made.map(|d| d.is_some()));
    }

    /// 32-bit targets: new text past a quarter of what a `Vec` holds is not rewritten (its rewrite,
    /// at most two bytes a byte grown by doubling, of 1 GiB of text panicked with "capacity
    /// overflow"; council round 16, Neon M5). 1 GiB written: run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "1 GiB written: run alone"]
    fn text_past_what_its_rewrite_holds_has_no_layer() {
        let (base, new) = shuffled_words(1010 << 20);
        assert_eq!(with_words(&base, &new, Options::level(5).threads(1)).map(|d| d.0.len()), None);
    }

    /// A base of 300 lines of words of a vocabulary, and `len` bytes of new text of the same
    /// words in other orders with a code byte (an "é") a line: text the layer is tried on.
    #[cfg(target_pointer_width = "32")]
    fn shuffled_words(len: usize) -> (Vec<u8>, Vec<u8>) {
        let vocabulary: Vec<Vec<u8>> = (0..500usize).map(|k| (0..4 + k % 5).map(|j| b"etaoinshrdlucmfwyp"[(k * 7 + j * 11) % 18]).collect()).collect();
        let text = |seed: u64, lines: usize, accent: bool| {
            let mut x = seed;
            let mut out = Vec::new();
            for _ in 0..lines {
                for _ in 0..8 {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    out.extend_from_slice(&vocabulary[(x % 500) as usize]);
                    out.push(b' ');
                }
                if accent {
                    out.extend_from_slice("\u{e9}".as_bytes());
                }
                out.push(b'\n');
            }
            out
        };
        let base = text(1, 300, false);
        let lines = text(2, 20_000, true);
        (base, lines.iter().copied().cycle().take(len).collect())
    }
}
