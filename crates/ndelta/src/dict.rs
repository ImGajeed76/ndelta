//! A static dictionary for new text: 3,902 words of brotli's dictionary (MIT; see
//! research/CREDITS.md), the 32 KiB of them that saved brotli -q11 the most on files
//! independent of every benchmark set (`research/tools/dict`), most often used first. A
//! reference names a word by its rank and one of [`FORMS`] forms: an optional space before,
//! the word as it is, with its first letter in upper case or all in upper case, and an
//! optional space after.


/// Each word as a length byte and its bytes (4 to 24), in rank order: for building the tables
/// below at compile time, and once in the binary as [`LIST`].
const BYTES: &[u8] = include_bytes!("dict.bin");
static LIST: &[u8] = BYTES;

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

/// The word of rank `rank`.
#[inline]
pub(crate) fn word(rank: usize) -> Option<&'static [u8]> {
    if rank >= WORDS {
        return None;
    }
    let mut at = usize::from(STARTS[rank / STRIDE]);
    for _ in 0..rank % STRIDE {
        at += 1 + usize::from(LIST[at]);
    }
    Some(&LIST[at + 1..at + 1 + usize::from(LIST[at])])
}

/// Appends form `form` of `word` to `out`; false (nothing appended) where the form does not
/// exist: case forms only of words that start with, or hold, a lower-case letter.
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
    if space_before {
        out.push(b' ');
    }
    let at = out.len();
    out.extend_from_slice(word);
    match case {
        1 => out[at] = out[at].to_ascii_uppercase(),
        2 => out[at..].make_ascii_uppercase(),
        _ => {}
    }
    if space_after {
        out.push(b' ');
    }
    true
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
        let w = word(usize::from(rank)).unwrap_or_default();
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
            assert!(put_form(word(rank as usize).expect("a word"), usize::from(form), &mut out));
            assert_eq!(out, &text[i..i + len]);
        }
        let data = (0..WORDS).find(|&r| word(r) == Some(b"data")).and_then(|r| u32::try_from(r).ok()).expect("data");
        assert!(hits.contains(&(4, data, 0, 4)));
        assert!(hits.contains(&(10, data, 4, 4)));
        assert!(hits.contains(&(9, data, 10, 5)));
        assert!(hits.contains(&(19, data, 7, 6)));
    }
}
