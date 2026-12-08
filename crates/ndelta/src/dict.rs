//! A static dictionary for new text: 3,902 words of brotli's dictionary (MIT; see
//! research/CREDITS.md), the 32 KiB of them that saved brotli -q11 the most on files
//! independent of every benchmark set (`research/tools/dict`), most often used first. A
//! reference names a word by its rank and one of [`FORMS`] forms: an optional space before,
//! the word as it is, with its first letter in upper case or all in upper case, and an
//! optional space after.
#![allow(clippy::disallowed_methods)] // C21 roll-out: this module's growth is not yet through crate::grow


/// Each word as a length byte and its bytes (4 to 24), in rank order: for building the tables
/// below at compile time; the decoder holds it as [`PACKED`] and [`ESCAPES`], the encoder as
/// [`LIST`] too.
const BYTES: &[u8] = include_bytes!("dict.bin");
static LIST: &[u8] = BYTES;

/// The 31 bytes most frequent in the words (98% of them), by their 5-bit codes; code 31 stands
/// for a byte in [`ESCAPE_BYTES`].
const ALPHABET: &[u8; 31] = b"etioan rslcdhupmfgbywvkx,.q0\nIT";

/// The 5-bit code of byte `at` of [`BYTES`]: a length byte as it is (below 31), a word's byte
/// its place in [`ALPHABET`] or 31.
#[allow(clippy::cast_possible_truncation)]
const fn code_at(at: usize, length: bool) -> u8 {
    if length {
        return BYTES[at];
    }
    let mut k = 0;
    while k < ALPHABET.len() {
        if ALPHABET[k] == BYTES[at] {
            return k as u8;
        }
        k += 1;
    }
    31
}

/// [`BYTES`] as 5-bit codes, little-endian from bit 0 (23 KB of 36.7 KB, with [`ESCAPES`]
/// 24.7 KB), and 8 bytes more for reading codes as part of a 64-bit word.
#[allow(clippy::cast_possible_truncation)]
static PACKED: [u8; (5 * BYTES.len()).div_ceil(8) + 8] = {
    let mut packed = [0; (5 * BYTES.len()).div_ceil(8) + 8];
    let (mut at, mut next_length) = (0, 0);
    while at < BYTES.len() {
        let code = code_at(at, at == next_length) as u32;
        if at == next_length {
            next_length += 1 + BYTES[at] as usize;
        }
        let bit = 5 * at;
        packed[bit / 8] |= (code << (bit % 8)) as u8;
        packed[bit / 8 + 1] |= (code << (bit % 8) >> 8) as u8;
        at += 1;
    }
    packed
};

/// How many bytes of [`BYTES`] are coded 31.
const ESCAPED: usize = {
    let (mut at, mut next_length, mut n) = (0, 0, 0);
    while at < BYTES.len() {
        if at == next_length {
            next_length += 1 + BYTES[at] as usize;
        } else if code_at(at, false) == 31 {
            n += 1;
        }
        at += 1;
    }
    n
};

/// The places in [`BYTES`] of the bytes coded 31, rising, and the bytes ([`ESCAPE_BYTES`]).
#[allow(clippy::cast_possible_truncation)]
static ESCAPES: [u16; ESCAPED] = {
    let mut escapes = [0; ESCAPED];
    let (mut at, mut next_length, mut n) = (0, 0, 0);
    while at < BYTES.len() {
        if at == next_length {
            next_length += 1 + BYTES[at] as usize;
        } else if code_at(at, false) == 31 {
            escapes[n] = at as u16;
            n += 1;
        }
        at += 1;
    }
    escapes
};

static ESCAPE_BYTES: [u8; ESCAPED] = {
    let mut bytes = [0; ESCAPED];
    let mut n = 0;
    while n < ESCAPED {
        bytes[n] = BYTES[ESCAPES[n] as usize];
        n += 1;
    }
    bytes
};

/// The code of byte `at` of [`BYTES`].
#[inline(always)]
fn code(at: usize) -> usize {
    let bit = 5 * at;
    let word = PACKED.get(bit / 8..).and_then(<[u8]>::first_chunk::<2>).map_or(0, |w| u16::from_le_bytes(*w));
    usize::from(word >> (bit % 8)) & 31
}

/// A word of [`word`]: up to 24 bytes.
#[derive(Clone, Copy, Default)]
pub(crate) struct Word {
    bytes: [u8; 24],
    len: usize,
}

impl core::ops::Deref for Word {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

pub(crate) const WORDS: usize = 3902;

/// Forms of a word: `space_before * 6 + case * 2 + space_after`, case 0 as it is, 1 first
/// letter upper, 2 all upper.
pub(crate) const FORMS: usize = 12;

/// Words per entry of [`STARTS`].
const STRIDE: usize = 8;

/// Where every [`STRIDE`]th word's length byte is in [`LIST`] (made at compile time).
#[allow(clippy::cast_possible_truncation)]
static STARTS: [u16; WORDS.div_ceil(STRIDE)] = {
    let mut starts = [0; WORDS.div_ceil(STRIDE)];
    let (mut at, mut rank) = (0, 0);
    while at < BYTES.len() {
        if rank % STRIDE == 0 {
            starts[rank / STRIDE] = at as u16;
        }
        at += 1 + BYTES[at] as usize;
        rank += 1;
    }
    assert!(rank == WORDS);
    starts
};

/// The encoder's word of rank `rank` (below [`WORDS`]), from [`LIST`]: its matching reads every
/// word starting where the text does, too often to unpack them (text at level 3: +0.7% median
/// encode instructions).
#[inline]
fn listed(rank: usize) -> &'static [u8] {
    let mut at = usize::from(STARTS[rank / STRIDE]);
    for _ in 0..rank % STRIDE {
        at += 1 + usize::from(LIST[at]);
    }
    &LIST[at + 1..at + 1 + usize::from(LIST[at])]
}

/// The word of rank `rank`.
#[inline]
pub(crate) fn word(rank: usize) -> Option<Word> {
    if rank >= WORDS {
        return None;
    }
    let mut at = usize::from(STARTS[rank / STRIDE]);
    for _ in 0..rank % STRIDE {
        at += 1 + code(at);
    }
    let mut out = Word { len: code(at).min(24), ..Word::default() };
    // The codes from a 64-bit word at a time: 11 or more from each.
    let (mut done, mut bit) = (0, 5 * (at + 1));
    while done < out.len {
        let window = PACKED.get(bit / 8..).and_then(<[u8]>::first_chunk::<8>).map_or(0, |w| u64::from_le_bytes(*w));
        let mut codes = window >> (bit % 8);
        let n = ((64 - bit % 8) / 5).min(out.len - done);
        for byte in &mut out.bytes[done..done + n] {
            #[allow(clippy::cast_possible_truncation)]
            let next = (codes & 31) as usize;
            codes >>= 5;
            *byte = match ALPHABET.get(next) {
                Some(&known) => known,
                None => ESCAPES.binary_search_by_key(&(at + 1 + done), |&e| usize::from(e)).map_or(0, |i| ESCAPE_BYTES[i]),
            };
            done += 1;
        }
        bit += 5 * n;
    }
    Some(out)
}

/// Appends form `form` of `word` to `out`; false where the form does not exist (nothing
/// appended): case forms only of words that start with, or hold, a lower-case letter; or where
/// it does not fit `out`.
pub(crate) fn put_form(word: &[u8], form: usize, out: &mut impl crate::codec::Sink) -> bool {
    let (space_before, case, space_after) = (form / 6 == 1, form / 2 % 3, form % 2 == 1);
    if form >= FORMS
        || match case {
            1 => !word[0].is_ascii_lowercase(),
            2 => !word.iter().any(u8::is_ascii_lowercase),
            _ => false,
        }
    {
        return false;
    }
    let start = out.len();
    if space_before {
        out.push(b' ');
    }
    let at = out.len();
    out.extend_from_slice(word);
    if space_after {
        out.push(b' ');
    }
    // A full [`crate::codec::Buf`] takes nothing more: false where the form did not fit.
    let Some(written) = out.get_mut(at..at + word.len()) else { return false };
    match case {
        1 => written[0].make_ascii_uppercase(),
        2 => written.make_ascii_uppercase(),
        _ => {}
    }
    out.len() == start + usize::from(space_before) + word.len() + usize::from(space_after)
}

/// Whether a word may start at `i` of `text`: not inside a word (a space before it is taken
/// by the forms with one).
#[inline]
pub(crate) fn starts_word(text: &[u8], i: usize) -> bool {
    i == 0 || !is_word_byte(text[i - 1]) || text[i] == b' '
}

const fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

const BUCKET_BITS: u32 = 12;
const BUCKETS: usize = 1 << BUCKET_BITS;

/// The encoder's lookup (made at compile time): word ranks in buckets of the hash of their
/// first four bytes in lower case.
struct Lookup {
    /// Where each bucket starts in `ranks`, and the end.
    first: [u16; BUCKETS + 1],
    ranks: [u16; WORDS],
}

const fn folded(b: &[u8]) -> u32 {
    u32::from_le_bytes([
        b[0].to_ascii_lowercase(),
        b[1].to_ascii_lowercase(),
        b[2].to_ascii_lowercase(),
        b[3].to_ascii_lowercase(),
    ])
}

const fn bucket(key: u32) -> usize {
    (key.wrapping_mul(0x9E37_79B1) >> (32 - BUCKET_BITS)) as usize
}

#[allow(clippy::cast_possible_truncation)]
static LOOKUP: Lookup = {
    let mut first = [0u16; BUCKETS + 1];
    let mut buckets = [0u16; WORDS];
    let (mut at, mut rank) = (0, 0);
    while rank < WORDS {
        let b = bucket(folded(BYTES.split_at(at + 1).1));
        buckets[rank] = b as u16;
        first[b + 1] += 1;
        at += 1 + BYTES[at] as usize;
        rank += 1;
    }
    let mut b = 0;
    while b < BUCKETS {
        first[b + 1] += first[b];
        b += 1;
    }
    let mut next = first;
    let mut ranks = [0u16; WORDS];
    rank = 0;
    while rank < WORDS {
        let b = buckets[rank] as usize;
        ranks[next[b] as usize] = rank as u16;
        next[b] += 1;
        rank += 1;
    }
    Lookup { first, ranks }
};

/// Calls `found(rank, form, len)` for each form of a word that `text[i..]` starts with, `len`
/// its length.
#[inline]
pub(crate) fn find(text: &[u8], i: usize, mut found: impl FnMut(u32, u8, usize)) {
    find_at(text, i, false, &mut found);
    if text[i] == b' ' {
        find_at(text, i + 1, true, &mut found);
    }
}

/// [`find`] of the words at `s`; the test for an empty bucket inline (most are: a call
/// cost more than the test).
#[inline(always)]
fn find_at(text: &[u8], s: usize, space_before: bool, found: &mut impl FnMut(u32, u8, usize)) {
    let Some(head) = text.get(s..s + 4) else {
        return;
    };
    let key = folded(head);
    let b = bucket(key);
    let (first, end) = (LOOKUP.first[b], LOOKUP.first[b + 1]);
    if first < end {
        find_in(text, s, space_before, (key, first, end), found);
    }
}

/// [`find_at`] in the non-empty bucket of the words with the folded first bytes `key`, at
/// `first..end` of the ranks.
#[inline(never)]
fn find_in(text: &[u8], s: usize, space_before: bool, (key, first, end): (u32, u16, u16), found: &mut impl FnMut(u32, u8, usize)) {
    for &rank in &LOOKUP.ranks[usize::from(first)..usize::from(end)] {
        let w = listed(usize::from(rank));
        let Some(t) = text.get(s..s + w.len()) else {
            continue;
        };
        if folded(w) != key {
            continue;
        }
        let as_is = t == w;
        let first_upper = w[0].is_ascii_lowercase()
            && t[0] == w[0].to_ascii_uppercase()
            && t[1..] == w[1..];
        let all_upper = w.iter().any(u8::is_ascii_lowercase)
            && t.iter().zip(w).all(|(&a, &b)| a == b.to_ascii_uppercase());
        for (case, hit) in [as_is, first_upper, all_upper].into_iter().enumerate() {
            if !hit {
                continue;
            }
            #[allow(clippy::cast_possible_truncation)]
            let form = (usize::from(space_before) * 6 + case * 2) as u8;
            let len = w.len() + usize::from(space_before);
            found(u32::from(rank), form, len);
            if text.get(s + w.len()) == Some(&b' ') {
                found(u32::from(rank), form + 1, len + 1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prelude::*;

    /// The packed words are the list's, every one.
    #[test]
    fn packed_words_are_the_list() {
        let mut at = 0;
        for rank in 0..WORDS {
            let len = usize::from(BYTES[at]);
            assert_eq!(word(rank).as_deref(), Some(&BYTES[at + 1..at + 1 + len]), "{rank}");
            at += 1 + len;
        }
        assert_eq!(at, BYTES.len());
        assert!(word(WORDS).is_none());
    }

    #[test]
    fn list_and_forms() {
        let total: usize = (0..WORDS).map(|r| word(r).expect("a word").len()).sum();
        assert!(total <= 32 << 10);
        assert!((0..WORDS).all(|r| word(r).is_some_and(|w| (4..=24).contains(&w.len()))));
        assert!((WORDS..WORDS + 2 * STRIDE).all(|r| word(r).is_none()));
        let text = b"The data, DATA and  data file";
        let mut hits = Vec::new();
        for i in 0..text.len() {
            if starts_word(text, i) {
                find(text, i, |rank, form, len| hits.push((i, rank, form, len)));
            }
        }
        for &(i, rank, form, len) in &hits {
            let mut out = Vec::new();
            assert!(put_form(&word(rank as usize).expect("a word"), usize::from(form), &mut out));
            assert_eq!(out, &text[i..i + len]);
        }
        let data = (0..WORDS).find(|&r| word(r).as_deref() == Some(&b"data"[..])).and_then(|r| u32::try_from(r).ok()).expect("data");
        assert!(hits.contains(&(4, data, 0, 4)));
        assert!(hits.contains(&(10, data, 4, 4)));
        assert!(hits.contains(&(9, data, 10, 5)));
        assert!(hits.contains(&(19, data, 7, 6)));
    }
}
