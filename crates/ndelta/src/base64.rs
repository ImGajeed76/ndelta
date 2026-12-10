//! The base64 layer: long runs of base64 text (images in notebooks and HTML, e-mail
//! attachments, embedded files) are decoded in place before the delta and written again, byte
//! for byte, after it. A changed image is then a change of its bytes (which the container
//! layer may expand further) instead of a change of every character after it.
//!
//! A run is found the same way in the base by encoder and decoder ([`runs`]); the new data's
//! runs are listed in the delta, each with how its text was laid out.

use crate::prelude::*;
use crate::{Error, Options, read_varint, write_varint};

/// First byte of a delta of this layer.
pub(crate) const BASE64_BYTE: u8 = crate::BASE64_BYTE;
/// Runs of fewer characters stay text (a SHA-512 integrity hash is 88).
const MIN_RUN: usize = 256;
/// The fewest bytes a run decodes to: `MIN_RUN` characters.
const MIN_PLAIN: usize = MIN_RUN / 4 * 3;
/// The layer is tried when the new data has at least this many characters in runs that look
/// encoded ([`looks_encoded`]) and that the base does not hold as they are, and they are at
/// least 1 / `share` of it ([`crate::Limits::base64_share`], default 32). Trying costs a second whole encode. Where the layer paid
/// (notebooks, SVG images; 392 pairs, level 3) such runs were 15-100% of the new data; in
/// executables and large JSON at most 0.6%, and their 1-8% "gains" came from shifted segment
/// boundaries (yq: +-6% from zero padding alone). Runs the base holds as they are cost the plain
/// delta a copy each: of 103 pairs that tried the layer (20 from text sets, 83 notebooks), all
/// 48 whose encoded runs were all in the base lost with it (bip-0174: 34 against 358 bytes),
/// and all 49 wins had 6-3,092 KB of runs the base did not hold.
const MIN_TOTAL: usize = 4096;
/// Bits per character (order 0) from which a run looks like encoded data: base64 of binary
/// data is near 6 (notebooks 5.7-6.0, SVG images 5.9, JSON 5.4-6.0), while the string tables
/// of executables that happen to be canonical base64 (`StructPtrHeadOmitEmpty...`, lists of
/// digits, upper-case codes) are mostly 3.7-4.6.
const MIN_BITS: f64 = 5.0;
/// Lines of a multi-line run are at least this long (MIME writes 76, PEM 64).
const MIN_LINE: usize = 16;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
/// The value of each base64 character, `INVALID` for other bytes.
static VALUES: [u8; 256] = values();
const INVALID: u8 = 0xff;

const fn values() -> [u8; 256] {
    let mut v = [INVALID; 256];
    let mut i = 0;
    while i < 64 {
        #[allow(clippy::cast_possible_truncation)]
        {
            v[ALPHABET[i] as usize] = i as u8;
        }
        i += 1;
    }
    v
}

#[inline]
fn is_char(b: u8) -> bool {
    VALUES[usize::from(b)] != INVALID
}

/// What separates the lines of a run.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Separator {
    /// One line.
    None = 0,
    Lf = 1,
    CrLf = 2,
    /// `\n` escaped in a JSON or JavaScript string.
    Escaped = 3,
}

impl Separator {
    const fn bytes(self) -> &'static [u8] {
        match self {
            Self::None => b"",
            Self::Lf => b"\n",
            Self::CrLf => b"\r\n",
            Self::Escaped => b"\\n",
        }
    }

    /// The separator at `at`, if any.
    fn at(data: &[u8], at: usize) -> Option<Self> {
        let rest = data.get(at..)?;
        [Self::CrLf, Self::Lf, Self::Escaped]
            .into_iter()
            .find(|s| rest.starts_with(s.bytes()))
    }

    fn from_code(code: u64) -> Result<Self, Error> {
        Ok(match code {
            0 => Self::None,
            1 => Self::Lf,
            2 => Self::CrLf,
            3 => Self::Escaped,
            _ => return Err(Error::UnsupportedVersion),
        })
    }
}

/// A run of base64 text: where it is, how its lines are laid out, and its decoded bytes.
#[derive(Debug)]
struct Run {
    start: usize,
    end: usize,
    /// Characters per line (padding included); 0 for one line.
    line: usize,
    separator: Separator,
    padded: bool,
    plain: Vec<u8>,
}

/// The length of the base64 line at `at`: its characters, then `=` or `==` (only at the end of
/// a group of four). Returns the characters and the padding.
fn line_at(data: &[u8], at: usize) -> (usize, usize) {
    let mut end = at;
    while end < data.len() && is_char(data[end]) {
        end += 1;
    }
    let chars = end - at;
    let mut pad = 0;
    while pad < 2 && data.get(end + pad) == Some(&b'=') {
        pad += 1;
    }
    if pad > 0 && !(chars + pad).is_multiple_of(4) {
        pad = 0;
    }
    (chars, pad)
}

/// Decodes `text` (characters only, no padding) if it is a canonical encoding: no lone
/// character in the last group, unused bits zero.
#[allow(clippy::disallowed_methods)] // within its room: 3 bytes a 4 characters held
fn decode_chars(text: &[u8]) -> Option<Vec<u8>> {
    if text.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(text.len() / 4 * 3 + 2);
    let (groups, rest) = text.as_chunks::<4>();
    for g in groups {
        let v = u32::from(VALUES[usize::from(g[0])]) << 18
            | u32::from(VALUES[usize::from(g[1])]) << 12
            | u32::from(VALUES[usize::from(g[2])]) << 6
            | u32::from(VALUES[usize::from(g[3])]);
        out.extend_from_slice(&v.to_be_bytes()[1..]);
    }
    let v = |k: usize| u32::from(VALUES[usize::from(rest[k])]);
    match rest.len() {
        2 => {
            let x = v(0) << 18 | v(1) << 12;
            if x & 0xffff != 0 {
                return None;
            }
            out.push(x.to_be_bytes()[1]);
        }
        3 => {
            let x = v(0) << 18 | v(1) << 12 | v(2) << 6;
            if x & 0xff != 0 {
                return None;
            }
            out.extend_from_slice(&x.to_be_bytes()[1..3]);
        }
        _ => {}
    }
    Some(out)
}

/// Writes `plain` as base64 characters (without padding) to `out`.
fn encode_chars(plain: &[u8], out: &mut Vec<u8>) {
    let (groups, rest) = plain.as_chunks::<3>();
    for g in groups {
        let v = u32::from(g[0]) << 16 | u32::from(g[1]) << 8 | u32::from(g[2]);
        out.extend([18, 12, 6, 0].map(|s| ALPHABET[(v >> s & 63) as usize]));
    }
    match *rest {
        [a] => {
            let v = u32::from(a) << 16;
            out.extend([18, 12].map(|s| ALPHABET[(v >> s & 63) as usize]));
        }
        [a, b] => {
            let v = u32::from(a) << 16 | u32::from(b) << 8;
            out.extend([18, 12, 6].map(|s| ALPHABET[(v >> s & 63) as usize]));
        }
        _ => {}
    }
}

/// Writes the text of a run of `plain` laid out as `line`, `separator` and `padded` say: the
/// characters straight into `out`, then the lines moved apart for their separators, back to front
/// (no copy of the text besides: [`text_len`] bytes in all).
#[inline(never)]
#[allow(clippy::disallowed_methods)] // a run's text: 4 characters a 3 bytes held and its line breaks (the decoder checks it against `new_len` first)
fn write_run(plain: &[u8], line: usize, separator: Separator, padded: bool, out: &mut Vec<u8>) {
    let start = out.len();
    encode_chars(plain, out);
    if padded {
        out.resize(start + (out.len() - start).next_multiple_of(4), b'=');
    }
    let text = out.len() - start;
    let sep = separator.bytes();
    if line == 0 || text <= line {
        return;
    }
    let lines = text.div_ceil(line);
    out.resize(start + text + (lines - 1) * sep.len(), 0);
    for k in (1..lines).rev() {
        let from = start + k * line;
        let to = from + k * sep.len();
        out.copy_within(from..from + line.min(text - k * line), to);
        out[to - sep.len()..to].copy_from_slice(sep);
    }
}

/// The bytes [`write_run`] writes for `plain` bytes laid out as `line`, `separator` and
/// `padded` say.
fn text_len(plain: usize, line: usize, separator: Separator, padded: bool) -> usize {
    let text = if padded { plain.div_ceil(3).saturating_mul(4) } else { (plain / 3).saturating_mul(4).saturating_add([0, 2, 3][plain % 3]) };
    if line == 0 || text <= line { text } else { text.saturating_add((text.div_ceil(line) - 1).saturating_mul(separator.bytes().len())) }
}

/// Bit `k` for byte `at + k` of `data`, `k` below 64: set for a base64 character (clear past
/// the end). The test per byte is branch-free, so vectorized (a letter is `b | 0x20` in a-z; `/`
/// and the digits are adjacent), and a multiplication gathers the bits of 8 bytes: it moves bit
/// `8j + 7` to bit `56 + j`.
fn char_bits(data: &[u8], at: usize) -> u64 {
    let mut padded = [0; 64];
    let chunk = if let Some(chunk) = data.get(at..at + 64) {
        chunk
    } else {
        let rest = data.get(at..).unwrap_or_default();
        padded[..rest.len()].copy_from_slice(rest);
        &padded
    };
    let mut high = [0u8; 64];
    for (h, &b) in high.iter_mut().zip(chunk) {
        let miss = (b | 0x20).wrapping_sub(b'a').saturating_sub(25).min(b.wrapping_sub(b'/').saturating_sub(10)).min(b ^ b'+');
        *h = if miss == 0 { 0x80 } else { 0 };
    }
    high.as_chunks::<8>().0.iter().enumerate().fold(0, |bits, (k, &word)| {
        bits | (u64::from_le_bytes(word).wrapping_mul(0x0002_0408_1020_4081) >> 56) << (8 * k)
    })
}

/// Where stretches of at least `MIN_LINE` characters start, in order: where a run can start, as
/// a shorter first line and its padding are under `MIN_RUN`. It holds the character bits of the
/// 64 bytes from `at` and of the 64 after them and finds starts with a few operations on them:
/// 2.7 instructions a byte of text (3,495 files of the tuning pairs) against 5.9 testing aligned
/// blocks of 8 characters and the bytes around them.
struct LineStarts<'a> {
    data: &'a [u8],
    /// A multiple of 64.
    at: usize,
    bits: u64,
    next: u64,
    /// Whether the byte before `at` is a character.
    before: bool,
}

impl<'a> LineStarts<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0, bits: char_bits(data, 0), next: char_bits(data, 64), before: false }
    }

    fn advance(&mut self) {
        self.before = self.bits >> 63 != 0;
        self.bits = self.next;
        self.at += 64;
        self.next = char_bits(self.data, self.at + 64);
    }

    /// The first start at or after `from` (a stretch that started before `from` does not count).
    #[allow(clippy::cast_possible_truncation)]
    fn from(&mut self, from: usize) -> Option<usize> {
        const _: () = assert!(MIN_LINE == 16 && MIN_LINE + 2 < MIN_RUN);
        if from >= self.data.len() {
            return None;
        }
        let chunk = from - from % 64;
        if chunk == self.at + 64 {
            self.advance();
        } else if chunk != self.at {
            self.at = chunk;
            self.before = chunk > 0 && is_char(self.data[chunk - 1]);
            self.bits = char_bits(self.data, chunk);
            self.next = char_bits(self.data, chunk + 64);
        }
        let mut skip = from - chunk;
        loop {
            // Bit `k` of `long`: bytes `k` to `k + 15` are characters.
            let both = u128::from(self.bits) | u128::from(self.next) << 64;
            let mut long = both & both >> 1;
            long &= long >> 2;
            long &= long >> 4;
            long &= long >> 8;
            let starts = (long & !(both << 1 | u128::from(self.before))) as u64 & u64::MAX << skip;
            if starts != 0 {
                return Some(self.at + starts.trailing_zeros() as usize);
            }
            if self.at + 64 >= self.data.len() {
                return None;
            }
            self.advance();
            skip = 0;
        }
    }
}

/// The base64 runs of `data`: maximal, at least `MIN_RUN` characters, lines of equal length
/// (a shorter last one) joined by one kind of separator, canonical, and written again exactly
/// as found. The decoder finds the base's runs with this too: it is part of the format.
#[allow(clippy::disallowed_methods)] // a run's text, held, copied, and one entry a run of 64 bytes at least
fn runs(data: &[u8]) -> Vec<Run> {
    let mut found = Vec::new();
    let mut starts = LineStarts::new(data);
    let mut i = 0;
    while let Some(start) = starts.from(i) {
        let (chars, pad) = line_at(data, start);
        let mut end = start + chars + pad;
        // The lines: every one but the last `chars` characters long, `step` bytes apart (no
        // table of them: one for 16-character lines took a byte a byte of the base).
        let (mut count, mut last) = (1, chars);
        let mut padded = pad > 0;
        let (mut line, mut separator) = (0, Separator::None);
        if !padded
            && chars % 4 == 0
            && let Some(sep) = Separator::at(data, end)
        {
            let mut at = end;
            while !padded && Separator::at(data, at) == Some(sep) {
                let next = at + sep.bytes().len();
                let (n, p) = line_at(data, next);
                // The next line holds characters and is no longer than the first.
                if n == 0 || n + p > chars {
                    break;
                }
                (count, last) = (count + 1, n);
                at = next + n + p;
                padded = p > 0;
                if n + p < chars {
                    break;
                }
            }
            if count > 1 {
                (line, separator, end) = (chars, sep, at);
            }
        }
        i = end.max(start + 1);
        if (count - 1) * chars + last < MIN_RUN {
            continue;
        }
        let step = chars + separator.bytes().len();
        let mut text = Vec::with_capacity(end - start);
        for k in 0..count {
            let at = start + k * step;
            text.extend_from_slice(&data[at..at + if k + 1 == count { last } else { chars }]);
        }
        let Some(plain) = decode_chars(&text) else {
            continue;
        };
        drop(text);
        let mut again = Vec::with_capacity(end - start);
        write_run(&plain, line, separator, padded, &mut again);
        if again != data[start..end] {
            continue;
        }
        found.push(Run { start, end, line, separator, padded, plain });
    }
    // Only what the runs take beside their plain bytes (the decoder holds twice the base).
    found.shrink_to_fit();
    found
}

/// `data` with its runs replaced by their decoded bytes.
#[allow(clippy::disallowed_methods)] // the data held, its runs no longer decoded: within its room
fn expand(data: &[u8], runs: &[Run]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut at = 0;
    for r in runs {
        out.extend_from_slice(&data[at..r.start]);
        out.extend_from_slice(&r.plain);
        at = r.end;
    }
    out.extend_from_slice(&data[at..]);
    out
}

/// Data from which [`may_have_enough`] samples instead of reading it all.
const SAMPLE_FROM: usize = 1 << 20;
/// Stretches of characters it counts are at least this long: base64 comes in lines of 64 or
/// 76 characters or in one line, while long identifiers and paths are 16-31 (the WHATWG HTML
/// source: 1.8 times the share that passes from 16 characters, 0.06 from 32; notebooks 50-63
/// either way).
const SAMPLE_STRETCH: usize = 32;
/// It reads one block of `SAMPLE_BLOCK` bytes in every `SAMPLE_STRIDE`.
const SAMPLE_BLOCK: usize = 4096;
const SAMPLE_STRIDE: usize = 1 << 16;

/// Whether `data` may have enough base64 for the layer: false when blocks sampled from large
/// data hold less than half of `1 / share` in stretches of `SAMPLE_STRETCH` characters.
/// Finding runs reads every byte on one thread before the encode (about 0.5 GB/s on text);
/// where the layer paid, encoded runs were at least 15% of the data, elsewhere below 1%.
fn may_have_enough(data: &[u8], share: usize) -> bool {
    if data.len() < SAMPLE_FROM || share == usize::MAX {
        return true;
    }
    let (mut sampled, mut inside) = (0, 0);
    for block in data.chunks(SAMPLE_STRIDE).map(|c| &c[..c.len().min(SAMPLE_BLOCK)]) {
        sampled += block.len();
        let mut stretch = 0;
        for &b in block {
            if is_char(b) {
                stretch += 1;
            } else {
                if stretch >= SAMPLE_STRETCH {
                    inside += stretch;
                }
                stretch = 0;
            }
        }
        if stretch >= SAMPLE_STRETCH {
            inside += stretch;
        }
    }
    inside.saturating_mul(2).saturating_mul(share) >= sampled
}

/// The bytes a run can hold: characters, padding and the separators'.
static IN_RUN: [bool; 256] = {
    let (values, mut table) = (values(), [false; 256]);
    let mut b = 0;
    while b < 256 {
        #[allow(clippy::cast_possible_truncation)]
        let c = b as u8;
        table[b] = values[b] != INVALID || matches!(c, b'=' | b'\r' | b'\n' | b'\\');
        b += 1;
    }
    table
};

/// The blocks [`may_reach`] tests.
const REACH_BLOCK: usize = 64;

/// Whether the runs of `data` may hold `total` bytes: false when the stretches of bytes a run
/// can hold ([`IN_RUN`]) of at least `MIN_RUN` bytes are shorter in all, as each run lies in
/// one. Such a stretch covers three whole aligned blocks of `REACH_BLOCK` bytes, so one of
/// every three blocks is tested, a test that ends at the first other byte (on text mostly
/// within a word): finding no runs read every byte of every text file below `SAMPLE_FROM`, at
/// 2.5-4.6 instructions a byte.
fn may_reach(data: &[u8], total: usize) -> bool {
    const _: () = assert!(MIN_RUN >= 4 * REACH_BLOCK - 1);
    let in_run = |b: &&u8| IN_RUN[usize::from(**b)];
    // Bytes before `free` are in a stretch counted already.
    let (mut sum, mut free) = (0, 0);
    for at in (0..data.len().saturating_sub(REACH_BLOCK - 1)).step_by(3 * REACH_BLOCK) {
        if at < free || !data[at..at + REACH_BLOCK].iter().all(|b| in_run(&b)) {
            continue;
        }
        let start = at - data[..at].iter().rev().take_while(in_run).count();
        let end = at + REACH_BLOCK + data[at + REACH_BLOCK..].iter().take_while(in_run).count();
        if end - start >= MIN_RUN {
            sum += end - start;
            if sum >= total {
                return true;
            }
        }
        free = end;
    }
    false
}

/// Whether the base64 characters of `text` carry at least `MIN_BITS` each (order 0).
fn looks_encoded(text: &[u8]) -> bool {
    let mut count = [0u32; 64];
    let mut n = 0u32;
    for &c in text {
        let v = VALUES[usize::from(c)];
        if v != INVALID {
            count[usize::from(v)] += 1;
            n += 1;
        }
    }
    let n = f64::from(n.max(1));
    let bits: f64 = count
        .iter()
        .filter(|&&k| k > 0)
        .map(|&k| {
            let p = f64::from(k) / n;
            -p * crate::math::log2(p)
        })
        .sum();
    bits >= MIN_BITS
}

/// The runs of both inputs, where the layer is worth trying ([`plan`]).
pub(crate) struct Plan {
    new_runs: Vec<Run>,
    base_runs: Vec<Run>,
}

/// The runs of `base` and `new` if `new` has enough encoded runs the base does not hold: at
/// least 1 / `share` of it ([`crate::Limits::base64_share`]; `usize::MAX`: any share).
pub(crate) fn plan(base: &[u8], new: &[u8], share: usize) -> Option<Plan> {
    // The runs are part of `new`.
    if new.len() < MIN_TOTAL || !may_have_enough(new, share) || !may_reach(new, MIN_TOTAL.max(new.len() / share)) {
        return None;
    }
    let enough = |chars: usize| chars >= MIN_TOTAL && chars >= new.len() / share;
    let new_runs = runs(new);
    let encoded: Vec<&[u8]> = new_runs
        .iter()
        .map(|r| &new[r.start..r.end])
        .filter(|text| looks_encoded(text))
        .collect();
    if !enough(encoded.iter().map(|text| text.len()).sum()) {
        return None;
    }
    let base_runs = runs(base);
    // Inserted one by one: collecting sorts them first, with a sort of its own (code size).
    let mut in_base = alloc::collections::BTreeSet::new();
    for r in &base_runs {
        #[allow(clippy::disallowed_methods)] // encoder: one a run of the base, runs apart
        in_base.insert(&base[r.start..r.end]);
    }
    if !enough(encoded.iter().filter(|text| !in_base.contains(*text)).map(|text| text.len()).sum()) {
        return None;
    }
    Some(Plan { new_runs, base_runs })
}

/// The layer's delta of `new` against `base` along `plan`: the new data's runs (gap of other
/// bytes before each, decoded length, layout), then an ordinary delta of the expanded new data
/// against the expanded base, coded with `options`.
#[allow(clippy::disallowed_methods)] // encoder: the delta's header, a varint or five a run, and the inner delta held
pub(crate) fn encode_planned(base: &[u8], new: &[u8], plan: &Plan, options: Options) -> Vec<u8> {
    let Plan { new_runs, base_runs } = plan;
    let inner = crate::encode_one(&expand(base, base_runs), &expand(new, new_runs), options);
    let mut out = vec![BASE64_BYTE];
    write_varint(&mut out, new.len() as u64);
    write_varint(&mut out, new_runs.len() as u64);
    let mut at = 0;
    for r in new_runs {
        write_varint(&mut out, (r.start - at) as u64);
        write_varint(&mut out, r.plain.len() as u64);
        write_varint(&mut out, r.line as u64);
        write_varint(&mut out, (r.separator as u64) << 1 | u64::from(r.padded));
        at = r.end;
    }
    out.extend_from_slice(&inner);
    out
}

/// The run list of a delta of this layer and where the inner delta starts.
struct Header {
    new_len: usize,
    /// Gap before the run, decoded length, line length, separator, padding.
    runs: Vec<(usize, usize, usize, Separator, bool)>,
    inner: usize,
}

/// The header of a delta of this layer, each field checked as it is read: the new length against
/// the decode's limits before the run table (FORMAT.md, Errors: limits).
fn header(delta: &[u8], lim: crate::Lim<'_>) -> Result<Header, Error> {
    let mut pos = 1;
    let mut raw = || -> Result<u64, Error> {
        let (v, used) = read_varint(delta.get(pos..).ok_or(Error::Truncated)?)?;
        pos += used;
        Ok(v)
    };
    let size = |v: u64| usize::try_from(v).map_err(|_| Error::Corrupt);
    // Past the address space (32-bit targets): too large here.
    let new_len = usize::try_from(raw()?).map_err(|_| Error::TooLarge)?;
    lim.output(new_len)?;
    let count = size(raw()?)?;
    // At least one run, each one the scan could find in the new data (FORMAT.md, base64 layer).
    if count == 0 {
        return Err(Error::Corrupt);
    }
    // Room for the runs the bytes left can hold, 4 at least a run: on 32-bit targets a count
    // up to the delta's length, 16 bytes a run, asked a 128 MiB delta for 2 GiB and panicked
    // (council round 14, Neon L4); within the `64` bytes a delta byte of `DecodeOptions::max_memory`.
    let mut runs = crate::held(count.min(delta.len() / 4))?;
    // The first run may start the data; a later one right at the end of the one before only
    // after padding (a character ends an unpadded run).
    let mut after_padding = true;
    for _ in 0..count {
        let (gap, plain, line) = (size(raw()?)?, size(raw()?)?, size(raw()?)?);
        // The separator's code as read, on any target: codes above 3 are kept for later versions.
        let code = raw()?;
        let separator = Separator::from_code(code >> 1)?;
        trace!("base64 separator", code >> 1);
        trace!("base64 padded", code & 1);
        if (line == 0) != (separator == Separator::None) {
            return Err(Error::Corrupt);
        }
        // `MIN_RUN` characters at least, padding only where the last group is short, more text
        // than one line, as the scan finds runs.
        let padded = code & 1 == 1;
        let chars = (plain / 3).saturating_mul(4).saturating_add([0, 2, 3][plain % 3]);
        let text = if padded { plain.div_ceil(3).saturating_mul(4) } else { chars };
        if plain < MIN_PLAIN || (padded && plain % 3 == 0) || (line != 0 && line >= text) || (gap == 0 && !after_padding) {
            return Err(Error::Corrupt);
        }
        after_padding = padded;
        #[allow(clippy::disallowed_methods)] // within its room: a run 4 bytes of the header at least (`held` above)
        runs.push((gap, plain, line, separator, padded));
    }
    Ok(Header { new_len, runs, inner: pos })
}

/// The size of the data a delta of this layer rebuilds.
pub(crate) fn decoded_len(delta: &[u8]) -> Result<usize, Error> {
    let h = header(delta, crate::Lim::none(usize::MAX))?;
    crate::layers::check_inner(crate::layers::Kind::Base64, &delta[h.inner..])?;
    Ok(h.new_len)
}

/// The inner delta of a delta of this layer.
pub(crate) fn inner(delta: &[u8]) -> Result<&[u8], Error> {
    Ok(&delta[header(delta, crate::Lim::none(usize::MAX))?.inner..])
}

/// Decodes a delta of this layer against `base`.
pub(crate) fn decode(base: &[u8], delta: &[u8], lim: crate::Lim<'_>, spare: &mut crate::codec::Spare) -> Result<Vec<u8>, Error> {
    let h = header(delta, lim)?;
    crate::layers::check_inner(crate::layers::Kind::Base64, &delta[h.inner..])?;
    // The base's runs decoded, then the base with them expanded (at most its size each), and
    // the inner delta's output.
    let hold = lim.hold(base.len().saturating_mul(2))?;
    let expanded_base = expand(base, &runs(base));
    let keep = hold.keeper();
    let expanded = crate::decode_one_with(&expanded_base, &delta[h.inner..], keep.lim(h.new_len), spare)?;
    let mut out = crate::room(h.new_len)?;
    let mut at = 0usize;
    for &(gap, plain, line, separator, padded) in &h.runs {
        let gap_end = at.checked_add(gap).ok_or(Error::Corrupt)?;
        let plain_end = gap_end.checked_add(plain).ok_or(Error::Corrupt)?;
        let bytes = expanded.get(at..plain_end).ok_or(Error::Corrupt)?;
        // The gap and the run's text whole against the length, before they are written into
        // the room reserved for it.
        if out.len().saturating_add(gap).saturating_add(text_len(plain, line, separator, padded)) > h.new_len {
            return Err(Error::Corrupt);
        }
        #[allow(clippy::disallowed_methods)] // within the room for `new_len` (checked above)
        out.extend_from_slice(&bytes[..gap]);
        write_run(&bytes[gap..], line, separator, padded, &mut out);
        at = plain_end;
    }
    if out.len().saturating_add(expanded.len() - at) != h.new_len {
        return Err(Error::Corrupt);
    }
    #[allow(clippy::disallowed_methods)] // within the room for `new_len` (checked above)
    out.extend_from_slice(&expanded[at..]);
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::cast_possible_truncation)]
mod tests {
    /// Separator codes above 3 are kept for later versions.
    #[test]
    fn later_separators_are_unsupported() {
        assert!(Separator::from_code(3).is_ok());
        assert!(matches!(Separator::from_code(4), Err(Error::UnsupportedVersion)));
    }

    use super::*;

    fn b64(plain: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write_run(plain, 0, Separator::None, true, &mut out);
        out
    }

    /// `write_run` writes what it wrote with a copy of the text, chunked into lines, for any
    /// line length (a delta may declare one that is no multiple of 4) and separator; `text_len`
    /// is its length.
    #[test]
    fn runs_written_in_place_as_chunked() {
        let plain: Vec<u8> = (0..1000u32).map(|k| (k * 37 % 256) as u8).collect();
        for len in [0, 1, 2, 3, 4, 191, 192, 193, 194, 999] {
            for line in [0, 1, 2, 3, 4, 5, 7, 16, 63, 64, 76, 1400] {
                for separator in [Separator::None, Separator::Lf, Separator::CrLf, Separator::Escaped] {
                    for padded in [false, true] {
                        let mut text = Vec::new();
                        encode_chars(&plain[..len], &mut text);
                        if padded {
                            text.resize(text.len().next_multiple_of(4), b'=');
                        }
                        let mut want = b"before".to_vec();
                        if line == 0 {
                            want.extend_from_slice(&text);
                        } else {
                            for (k, chunk) in text.chunks(line).enumerate() {
                                if k > 0 {
                                    want.extend_from_slice(separator.bytes());
                                }
                                want.extend_from_slice(chunk);
                            }
                        }
                        let mut got = b"before".to_vec();
                        write_run(&plain[..len], line, separator, padded, &mut got);
                        assert_eq!(got, want, "{len} {line} {separator:?} {padded}");
                        assert_eq!(text_len(len, line, separator, padded), want.len() - 6, "{len} {line} {separator:?} {padded}");
                    }
                }
            }
        }
    }

    #[test]
    fn known_encodings() {
        assert_eq!(b64(b""), b"");
        assert_eq!(b64(b"f"), b"Zg==");
        assert_eq!(b64(b"fo"), b"Zm8=");
        assert_eq!(b64(b"foo"), b"Zm9v");
        assert_eq!(b64(b"foobar"), b"Zm9vYmFy");
        assert_eq!(decode_chars(b"Zm9vYmE").as_deref(), Some(&b"fooba"[..]));
        // Non-zero unused bits are not canonical.
        assert_eq!(decode_chars(b"Zh"), None);
        assert_eq!(decode_chars(b"Z"), None);
    }

    fn sample(n: usize, seed: u32) -> Vec<u8> {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
                (x >> 16) as u8
            })
            .collect()
    }

    #[test]
    fn bits_of_characters() {
        for b in 0..=255u8 {
            for len in [1, 9, 63, 64, 65, 128, 200] {
                for at in [0, 7, 63, 64, 100, 127].into_iter().filter(|&at| at < len) {
                    let mut data = vec![b'Q'; len];
                    data[at] = b;
                    for from in [0, 64, 128] {
                        let want = (0..64).fold(0u64, |w, k| w | u64::from(data.get(from + k).is_some_and(|&c| is_char(c))) << k);
                        assert_eq!(char_bits(&data, from), want, "{b} at {at} of {len} from {from}");
                    }
                }
            }
        }
    }

    #[test]
    fn line_starts_are_every_long_stretch() {
        // Text with stretches of characters of every length around `MIN_LINE`.
        let mut x = 5u32;
        let mut data = Vec::new();
        for _ in 0..4000 {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let len = (x >> 16) as usize % 40;
            data.extend((0..len).map(|k| ALPHABET[(k * 7 + len) % 64]));
            data.push(b" \n=-"[(x >> 8) as usize % 4]);
        }
        // One finder for all: later searches start before where the earlier ones ended.
        let mut starts = LineStarts::new(&data);
        for from in [0, 1, 7, 8, 9, 100, 1001] {
            let naive: Vec<usize> = (from..data.len())
                .filter(|&i| is_char(data[i]) && (i == 0 || !is_char(data[i - 1])))
                .filter(|&i| data[i..].iter().take_while(|&&b| is_char(b)).count() >= MIN_LINE)
                .collect();
            let mut fast = Vec::new();
            let mut at = from;
            while let Some(start) = starts.from(at) {
                fast.push(start);
                at = start + 1 + start % 70;
            }
            let mut at = from;
            let naive_jumps: Vec<usize> = naive
                .iter()
                .filter(|&&start| {
                    let keep = start >= at;
                    if keep {
                        at = start + 1 + start % 70;
                    }
                    keep
                })
                .copied()
                .collect();
            assert_eq!(fast, naive_jumps, "{from}");
        }
    }

    #[test]
    fn runs_in_every_layout() {
        let plain = sample(3000, 7);
        for (line, separator) in [(0, Separator::None), (76, Separator::CrLf), (64, Separator::Lf), (76, Separator::Escaped)] {
            for padded in [true, false] {
                let mut text = b"{\"image/png\": \"".to_vec();
                let start = text.len();
                write_run(&plain[..2999], line, separator, padded, &mut text);
                let end = text.len();
                text.extend_from_slice(b"\\n\"}\n");
                let found = runs(&text);
                assert_eq!(found.len(), 1, "{line} {separator:?} {padded}");
                assert_eq!((found[0].start, found[0].end), (start, end), "{line} {separator:?} {padded}");
                assert_eq!(found[0].plain, &plain[..2999]);
            }
        }
    }

    /// The prefilter passes wherever the runs reach a total: runs of all layouts and lengths
    /// around `MIN_RUN`, at every alignment to its blocks, among words and stretches of
    /// characters, padding and separators that are no runs.
    #[test]
    fn prefilter_passes_every_run() {
        let plain = sample(4000, 3);
        let mut x = 11u32;
        let mut rand = |n: usize| {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (x >> 8) as usize % n
        };
        let layouts = [(0, Separator::None), (76, Separator::CrLf), (64, Separator::Lf), (76, Separator::Escaped)];
        let mut tested = 0;
        for _ in 0..300 {
            let mut data = Vec::new();
            for _ in 0..=rand(6) {
                match rand(4) {
                    0 => data.extend_from_slice(&b"words and more words, ".repeat(rand(40))),
                    1 => data.extend((0..rand(400)).map(|k| b"Ab9+/=\n\r\\"[(k * 5 + rand(3)) % 9])),
                    _ => {
                        let (line, separator) = layouts[rand(4)];
                        let len = [150, 189, 190, 191, 192, 250, 3000][rand(7)];
                        write_run(&plain[..len], line, separator, rand(2) == 0, &mut data);
                        data.extend_from_slice(&b" \"\n"[rand(3)..][..1]);
                    }
                }
            }
            let found = runs(&data);
            assert!(found.iter().all(|r| data[r.start..r.end].iter().all(|&b| IN_RUN[usize::from(b)])));
            let total: usize = found.iter().map(|r| r.end - r.start).sum();
            if total > 0 {
                assert!(may_reach(&data, total), "{total}");
                tested += 1;
            }
        }
        assert!(tested > 100, "{tested}");
        assert!(!may_reach(&b"the quick brown fox ".repeat(100), 1));
        assert!(!may_reach(&[b'A'; 255], 1) && may_reach(&[b'A'; 256], 256) && !may_reach(&[b'A'; 256], 257));
    }

    #[test]
    fn short_and_odd_text_is_left_alone() {
        assert!(runs(b"sha512-abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789+/abcdefghijklmnopqrstuvwxyz==").is_empty());
        let words = b"the quick brown fox ".repeat(100);
        assert!(runs(&words).is_empty());
    }

    /// The base64 layer at level 1 when asked for, and not at level 3 when turned off.
    #[test]
    fn base64_switch_wins_over_the_level() {
        let image = sample(60_000, 1);
        let mut changed = image.clone();
        for i in (0..changed.len()).step_by(997) {
            changed[i] ^= 0x55;
        }
        let doc = |img: &[u8]| {
            let mut d = b"{\"outputs\": {\"image/png\": \"".to_vec();
            write_run(img, 76, Separator::Escaped, true, &mut d);
            d.extend_from_slice(b"\"}}\n");
            d
        };
        let (base, new) = (doc(&image), doc(&changed));
        let layered = |options: Options| {
            let delta = crate::encode_one(&base, &new, options);
            assert_eq!(crate::decode(&base, &delta).unwrap(), new);
            delta[0] == BASE64_BYTE
        };
        assert!(!layered(Options::level(1)));
        assert!(layered(Options::level(1).base64(true)));
        assert!(layered(Options::level(3)));
        assert!(!layered(Options::level(3).base64(false)));
    }

    #[test]
    fn layer_roundtrips_and_shrinks_changed_images() {
        let image = sample(60_000, 1);
        let mut changed = image.clone();
        for i in (0..changed.len()).step_by(997) {
            changed[i] ^= 0x55;
        }
        let doc = |img: &[u8], note: &str| {
            let mut d = format!("{{\"cells\": [\"{note}\"], \"outputs\": {{\"image/png\": \"").into_bytes();
            write_run(img, 76, Separator::Escaped, true, &mut d);
            d.extend_from_slice(b"\"}}\n");
            d
        };
        let (base, new) = (doc(&image, "first"), doc(&changed, "second"));
        let options = Options::level(3);
        let layered = encode_planned(&base, &new, &plan(&base, &new, crate::limits::BASE64_SHARE).unwrap(), options.base64(false));
        assert_eq!(layered[0], BASE64_BYTE);
        assert_eq!(decoded_len(&layered), Ok(new.len()));
        assert_eq!(decode(&base, &layered, crate::Lim::none(usize::MAX), &mut crate::codec::Spare::default()).unwrap(), new);
        let plain = crate::encode_one(&base, &new, options.base64(false));
        assert!(layered.len() < plain.len(), "{} vs {}", layered.len(), plain.len());
        // Through the public functions.
        let delta = crate::encode_one(&base, &new, options);
        assert_eq!(delta.len(), layered.len());
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
        // Truncated or damaged deltas fail cleanly.
        for cut in [1, 5, layered.len() / 2] {
            assert!(decode(&base, &layered[..cut], crate::Lim::none(usize::MAX), &mut crate::codec::Spare::default()).is_err());
        }
    }
}
