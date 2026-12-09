//! TrueType outlines in a delta-friendly form (layer `0x80`, the `fonts` feature).
//!
//! A TrueType font keeps its glyphs in the `glyf` table, each one's coordinates as deltas in
//! one or two bytes whose meaning its flags give, and their offsets in `loca`: a glyph that
//! grows moves every offset after it, and a new glyph's coordinates compress badly as bytes.
//! Both sides here turn `glyf` and `loca` into streams by field, as WOFF2 (W3C, 2018) does:
//! contour and point counts, one flag byte per point with the coordinate pair packed by size
//! ("triplets"), bounding boxes only where the points do not give them, instructions,
//! composite glyphs as they are. `loca` is dropped where the glyph lengths rebuild it.
//!
//! The transform must give back the font byte for byte. A glyph's flags and coordinates are
//! written again the way TrueType compilers write them: runs of equal flags folded with the
//! repeat bit from two or from three on (one of the two per font, found by trying), a
//! coordinate delta of 0 as "same", below 256 as one byte. A glyph that does not come out
//! the same is kept as it is (a "raw" glyph). The transform runs its own inverse before it
//! is used, so a font it cannot give back is left alone.

// The format packs fields into bytes and 16-bit words whose ranges the parsing checks.
#![allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss, clippy::many_single_char_names)]

use crate::grow::Grow;
use crate::prelude::*;

use crate::{Error, read_varint, write_varint};

/// First byte of a delta whose new data (and base, if it is a TrueType font too) went through
/// this transform; then the new data's length, a varint for the base (0: not transformed; 2 or
/// 3: transformed with that repeat threshold; 4 or 5: version 2, glyph runs copied from the
/// base, [`V2_MODE`]; 1, the threshold found by probing, is retired) and the inner delta.
pub(crate) const FONT_BYTE: u8 = 0x80;

/// Glyphs tried with each repeat threshold before the font's is chosen.
const PROBE_GLYPHS: usize = 256;

/// Fonts smaller than this are left alone.
const MIN_FONT: usize = 4 << 10;

/// The tables the transform needs.
struct Sfnt {
    glyf: (usize, usize),
    loca: (usize, usize),
    long_loca: bool,
    glyphs: usize,
}

fn u16_at(d: &[u8], at: usize) -> Option<usize> {
    Some(usize::from(u16::from_be_bytes(*d.get(at..)?.first_chunk()?)))
}

fn u32_at(d: &[u8], at: usize) -> Option<usize> {
    usize::try_from(u32::from_be_bytes(*d.get(at..)?.first_chunk()?)).ok()
}

fn i16_at(d: &[u8], at: usize) -> Option<i32> {
    Some(i32::from(i16::from_be_bytes(*d.get(at..)?.first_chunk()?)))
}

/// The `glyf`, `loca` and `head` facts of a TrueType font (sfnt version 1.0 or `true`).
fn sfnt(d: &[u8]) -> Option<Sfnt> {
    if !matches!(d.get(..4)?, [0, 1, 0, 0] | b"true") {
        return None;
    }
    let tables = u16_at(d, 4)?;
    let (mut glyf, mut loca, mut head) = (None, None, None);
    for k in 0..tables {
        let at = 12 + 16 * k;
        let tag = d.get(at..at + 4)?;
        let place = (u32_at(d, at + 8)?, u32_at(d, at + 12)?);
        if place.0.checked_add(place.1)? > d.len() {
            return None;
        }
        match tag {
            b"glyf" => glyf = Some(place),
            b"loca" => loca = Some(place),
            b"head" => head = Some(place),
            _ => {}
        }
    }
    let (glyf, loca, head) = (glyf?, loca?, head?);
    // The two tables must not overlap.
    if glyf.0 < loca.0 + loca.1 && loca.0 < glyf.0 + glyf.1 {
        return None;
    }
    let long_loca = match i16_at(d, head.0 + 50)? {
        0 => false,
        1 => true,
        _ => return None,
    };
    let entry = if long_loca { 4 } else { 2 };
    // At most 65,535 glyphs (a 16-bit count, as the rebuild takes): a `loca` declaring more (a
    // 1 GiB one, 2^28 glyphs) passed, and their tables past what a `Vec` holds on 32-bit targets
    // panicked (council round 16, Neon H2).
    let glyphs = (loca.1 / entry).checked_sub(1).filter(|&g| u16::try_from(g).is_ok())?;
    Some(Sfnt { glyf, loca, long_loca, glyphs })
}

/// WOFF2's 255UInt16: one byte below 253, else a code and one or two bytes.
#[allow(clippy::disallowed_methods)] // encoder: the transform's streams, stopped past `transformed_limit` (C21)
fn put_u255(out: &mut Vec<u8>, v: usize) {
    if v < 253 {
        out.push(v as u8);
    } else if v < 506 {
        out.extend_from_slice(&[255, (v - 253) as u8]);
    } else if v < 762 {
        out.extend_from_slice(&[254, (v - 506) as u8]);
    } else {
        out.push(253);
        out.extend_from_slice(&(v as u16).to_be_bytes());
    }
}

/// A stream being read.
#[derive(Clone, Copy)]
struct Reader<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, at: 0 }
    }

    fn byte(&mut self) -> Result<u8, Error> {
        let b = *self.data.get(self.at).ok_or(Error::Corrupt)?;
        self.at += 1;
        Ok(b)
    }

    fn bytes(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self.at.checked_add(n).ok_or(Error::Corrupt)?;
        let b = self.data.get(self.at..end).ok_or(Error::Corrupt)?;
        self.at = end;
        Ok(b)
    }

    fn u255(&mut self) -> Result<usize, Error> {
        Ok(match self.byte()? {
            253 => usize::from(u16::from_be_bytes([self.byte()?, self.byte()?])),
            254 => usize::from(self.byte()?) + 506,
            255 => usize::from(self.byte()?) + 253,
            b => usize::from(b),
        })
    }

    fn varint(&mut self) -> Result<usize, Error> {
        usize::try_from(self.raw()?).map_err(|_| Error::Corrupt)
    }

    /// A varint of the transformed form: data the inner delta rebuilt, not the delta, so one cut
    /// short is corrupt there, as every other fault of the form (truncated is for deltas). Out of
    /// line: a copy at each of its sites cost the decoder about 500 bytes.
    #[inline(never)]
    fn field(&mut self) -> Result<usize, Error> {
        self.varint().map_err(|e| if e == Error::Truncated { Error::Corrupt } else { e })
    }

    /// A varint as read, whatever the target's `usize`.
    fn raw(&mut self) -> Result<u64, Error> {
        let (v, used) = read_varint(self.data.get(self.at..).ok_or(Error::Corrupt)?)?;
        self.at += used;
        Ok(v)
    }

    fn done(&self) -> bool {
        self.at == self.data.len()
    }
}

/// The streams of the transformed `glyf`.
#[derive(Default)]
struct Streams {
    /// Per glyph: 0 empty, 1 simple, 2 simple whose first flag has the overlap bit, 3
    /// composite, 4 raw.
    kinds: Vec<u8>,
    /// Contour counts of simple and composite glyphs (big-endian i16).
    contours: Vec<u8>,
    /// Points per contour (255UInt16).
    points: Vec<u8>,
    /// One per point: off-curve bit and the triplet class.
    flags: Vec<u8>,
    triplets: Vec<u8>,
    /// Per simple glyph: whether its bounding box is stored (1) or computed (0).
    box_bits: Vec<u8>,
    boxes: Vec<u8>,
    instruction_lengths: Vec<u8>,
    instructions: Vec<u8>,
    /// Composite glyphs after their header, as they are.
    composites: Vec<u8>,
    /// Raw glyphs: length (varint) and bytes.
    raw: Vec<u8>,
    /// Per non-empty glyph: padding length, and the padding bytes.
    pad_lengths: Vec<u8>,
    pads: Vec<u8>,
}

impl Streams {
    fn all_mut(&mut self) -> [&mut Vec<u8>; 13] {
        [
            &mut self.kinds,
            &mut self.contours,
            &mut self.points,
            &mut self.flags,
            &mut self.triplets,
            &mut self.box_bits,
            &mut self.boxes,
            &mut self.instruction_lengths,
            &mut self.instructions,
            &mut self.composites,
            &mut self.raw,
            &mut self.pad_lengths,
            &mut self.pads,
        ]
    }

    fn all(&self) -> [&Vec<u8>; 13] {
        [
            &self.kinds,
            &self.contours,
            &self.points,
            &self.flags,
            &self.triplets,
            &self.box_bits,
            &self.boxes,
            &self.instruction_lengths,
            &self.instructions,
            &self.composites,
            &self.raw,
            &self.pad_lengths,
            &self.pads,
        ]
    }
}

/// A simple glyph's points: on-curve bits and coordinate deltas.
struct Outline {
    contours: Vec<usize>,
    instructions: (usize, usize),
    on: Vec<bool>,
    dx: Vec<i32>,
    dy: Vec<i32>,
    overlap: bool,
    /// Where the flags start and end in the glyph.
    flags: (usize, usize),
    /// Where the glyph's data ends (before padding).
    end: usize,
    /// The box of the points ([`bounds`]).
    bounds: [i32; 4],
    /// Scratch of [`Outline::canonical`]: the points' flags, folded in place.
    computed: Vec<u8>,
}

impl Outline {
    fn new() -> Self {
        Self { contours: Vec::new(), instructions: (0, 0), on: Vec::new(), dx: Vec::new(), dy: Vec::new(), overlap: false, flags: (0, 0), end: 0, bounds: [0; 4], computed: Vec::new() }
    }

    /// Parses a simple glyph `g` with `n` contours into `self` (`flags` a scratch buffer).
    #[allow(clippy::disallowed_methods)] // one glyph: at most 65,536 points
    fn parse(&mut self, g: &[u8], n: usize, flags: &mut Vec<u8>) -> Option<()> {
        let mut p = 10;
        self.contours.clear();
        let mut last = None::<usize>;
        for _ in 0..n {
            let e = u16_at(g, p)?;
            // End points must increase: each contour has a point.
            let count = match last {
                Some(l) if e <= l => return None,
                Some(l) => e - l,
                None => e + 1,
            };
            self.contours.push(count);
            last = Some(e);
            p += 2;
        }
        let points = last.map_or(0, |l| l + 1);
        let il = u16_at(g, p)?;
        self.instructions = (p + 2, il);
        p += 2 + il;
        let flags_at = p;
        flags.clear();
        while flags.len() < points {
            let f = *g.get(p)?;
            p += 1;
            let mut run = 1;
            if f & 8 != 0 {
                run += usize::from(*g.get(p)?);
                p += 1;
            }
            flags.extend(core::iter::repeat_n(f, run));
        }
        if flags.len() != points {
            return None;
        }
        self.flags = (flags_at, p);
        // The box of the points with them, axis by axis ([`bounds`]).
        let mut b = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
        for (k, (axis, short, same)) in [(&mut self.dx, 2u8, 16u8), (&mut self.dy, 4, 32)].into_iter().enumerate() {
            axis.clear();
            axis.resize(points, 0);
            let (mut at, mut low, mut high) = (0i32, i32::MAX, i32::MIN);
            for (v, &f) in axis.iter_mut().zip(flags.iter()) {
                *v = if f & short != 0 {
                    let b = i32::from(*g.get(p)?);
                    p += 1;
                    if f & same != 0 { b } else { -b }
                } else if f & same != 0 {
                    0
                } else {
                    let v = i16_at(g, p)?;
                    p += 2;
                    v
                };
                at += *v;
                low = low.min(at);
                high = high.max(at);
            }
            (b[k], b[k + 2]) = (low, high);
        }
        self.bounds = b;
        self.on.clear();
        self.on.extend(flags.iter().map(|f| f & 1 != 0));
        self.overlap = flags.first().is_some_and(|f| f & 0x40 != 0);
        self.end = p;
        Some(())
    }
}

impl Outline {
    /// The flag of point `k` as compilers write it ([`glyphs_back`]), without the repeat bit.
    fn flag(&self, k: usize) -> u8 {
        let axis = |v: i32, short: u8, same: u8| match v {
            0 => same,
            -255..=-1 => short,
            1..=255 => short | same,
            _ => 0,
        };
        u8::from(self.on[k]) | if k == 0 && self.overlap { 0x40 } else { 0 } | axis(self.dx[k], 2, 16) | axis(self.dy[k], 4, 32)
    }

    /// Whether [`glyphs_back`] gives the points of the glyph `g` this parsed back as they are
    /// (it does exactly when the flags are its own: the coordinates follow from them), without
    /// writing them: its flags folded as it folds them ([`fold_flags`]) are the glyph's. Each
    /// point's flag is worked out once (walking the runs worked them out about twice: 34% of a
    /// font-layer decode was the base's transform).
    fn canonical(&mut self, g: &[u8], min_run: usize) -> bool {
        let mut flags = core::mem::take(&mut self.computed);
        flags.clear();
        flags.extend((0..self.on.len()).map(|k| self.flag(k)));
        let folded = fold_flags(&mut flags, min_run);
        let same = g.get(self.flags.0..self.flags.1) == Some(&flags[..folded]);
        self.computed = flags;
        same
    }
}

/// The flags and coordinates of `o` as a compiler writes them, runs of equal flags from
/// `min_run` on folded with the repeat bit.
#[cfg(test)]
fn encode_points(o: &Outline, min_run: usize, out: &mut Vec<u8>, flags: &mut Vec<u8>) {
    let n = o.on.len();
    flags.clear();
    flags.reserve(n);
    // Bytes of the coordinates: one for short values, none for zeros, two otherwise.
    let mut coords = 0;
    for k in 0..n {
        let mut f = u8::from(o.on[k]);
        if k == 0 && o.overlap {
            f |= 0x40;
        }
        let (x, y) = (o.dx[k], o.dy[k]);
        if x == 0 {
            f |= 16;
        } else if x.abs() < 256 {
            f |= 2 | if x > 0 { 16 } else { 0 };
            coords += 1;
        } else {
            coords += 2;
        }
        if y == 0 {
            f |= 32;
        } else if y.abs() < 256 {
            f |= 4 | if y > 0 { 32 } else { 0 };
            coords += 1;
        } else {
            coords += 2;
        }
        flags.push(f);
    }
    out.reserve(n + coords);
    let mut k = 0;
    while k < n {
        let mut run = 1;
        while k + run < n && flags[k + run] == flags[k] && run < 256 {
            run += 1;
        }
        if run >= min_run {
            out.push(flags[k] | 8);
            out.push((run - 1) as u8);
            k += run;
        } else {
            out.push(flags[k]);
            k += 1;
        }
    }
    for (axis, short, same) in [(&o.dx, 2u8, 16u8), (&o.dy, 4, 32)] {
        for (&f, &v) in flags.iter().zip(axis.iter()) {
            if f & short != 0 {
                out.push(v.unsigned_abs() as u8);
            } else if f & same == 0 {
                out.extend_from_slice(&(v as i16).to_be_bytes());
            }
        }
    }
}

/// A point delta as WOFF2 packs it: its flag byte (without the on-curve bit), and its data
/// written at the start of `out` (room for 4 bytes), with how many bytes that took.
fn triplet(dx: i32, dy: i32, out: &mut [u8]) -> (u8, usize) {
    let (ax, ay) = (dx.unsigned_abs(), dy.unsigned_abs());
    let xs = u8::from(dx >= 0);
    let ys = u8::from(dy >= 0);
    let signs = xs + 2 * ys;
    if dx == 0 && ay < 1280 {
        out[0] = ay as u8;
        (((ay & 0xF00) >> 7) as u8 + ys, 1)
    } else if dy == 0 && ax < 1280 {
        out[0] = ax as u8;
        (10 + ((ax & 0xF00) >> 7) as u8 + xs, 1)
    } else if ax < 65 && ay < 65 {
        out[0] = ((((ax - 1) & 0xF) << 4) | ((ay - 1) & 0xF)) as u8;
        (20 + ((ax - 1) & 0x30) as u8 + (((ay - 1) & 0x30) >> 2) as u8 + signs, 1)
    } else if ax < 769 && ay < 769 {
        out[..2].copy_from_slice(&[(ax - 1) as u8, (ay - 1) as u8]);
        (84 + 12 * (((ax - 1) & 0x300) >> 8) as u8 + (((ay - 1) & 0x300) >> 6) as u8 + signs, 2)
    } else if ax < 4096 && ay < 4096 {
        out[..3].copy_from_slice(&[(ax >> 4) as u8, (((ax & 0xF) << 4) | (ay >> 8)) as u8, ay as u8]);
        (120 + signs, 3)
    } else {
        out[..4].copy_from_slice(&[(ax >> 8) as u8, ax as u8, (ay >> 8) as u8, ay as u8]);
        (124 + signs, 4)
    }
}

/// The point delta of flag `flag` (without the on-curve bit) from its data `d`
/// ([`TRIPLET_BYTES`] of them).
fn untriplet(flag: u8, d: &[u8]) -> (i32, i32) {
    let sign = |bit: u8, v: u32| if bit & 1 != 0 { v as i32 } else { -(v as i32) };
    let byte = |k: usize| u32::from(d[k]);
    if flag < 10 {
        (0, sign(flag, ((u32::from(flag) & 0x0E) << 7) + byte(0)))
    } else if flag < 20 {
        (sign(flag, (((u32::from(flag) - 10) & 0x0E) << 7) + byte(0)), 0)
    } else if flag < 84 {
        let b0 = u32::from(flag - 20);
        let b1 = byte(0);
        (sign(flag, 1 + (b0 & 0x30) + (b1 >> 4)), sign(flag >> 1, 1 + ((b0 & 0x0C) << 2) + (b1 & 0x0F)))
    } else if flag < 120 {
        let b0 = u32::from(flag - 84);
        (sign(flag, 1 + ((b0 / 12) << 8) + byte(0)), sign(flag >> 1, 1 + (((b0 % 12) >> 2) << 8) + byte(1)))
    } else if flag < 124 {
        let (a, b, c) = (byte(0), byte(1), byte(2));
        (sign(flag, (a << 4) + (b >> 4)), sign(flag >> 1, ((b & 0x0F) << 8) + c))
    } else {
        (sign(flag, (byte(0) << 8) + byte(1)), sign(flag >> 1, (byte(2) << 8) + byte(3)))
    }
}

/// The bounding box of points given as deltas from 0 ([`Outline::parse`]'s reference).
#[cfg(test)]
fn bounds(dx: &[i32], dy: &[i32]) -> [i32; 4] {
    let (mut x, mut y) = (0, 0);
    let mut b = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
    for (&a, &c) in dx.iter().zip(dy) {
        x += a;
        y += c;
        b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
    }
    b
}

/// The length of a composite glyph's components (and instructions, if one asks for them) at
/// the start of `c`.
fn components_len(c: &[u8]) -> Option<usize> {
    let mut p = 0;
    let mut instructions = false;
    loop {
        let flags = u16_at(c, p)?;
        p += 4 + if flags & 1 != 0 { 4 } else { 2 };
        p += if flags & 8 != 0 {
            2
        } else if flags & 0x40 != 0 {
            4
        } else if flags & 0x80 != 0 {
            8
        } else {
            0
        };
        instructions |= flags & 0x100 != 0;
        if flags & 0x20 == 0 {
            break;
        }
    }
    if instructions {
        p += 2 + u16_at(c, p)?;
    }
    (p <= c.len()).then_some(p)
}

/// [`streams_within`] of any length.
#[cfg(test)]
fn streams(d: &[u8], s: &Sfnt, min_run: usize, glyphs: usize, threads: usize) -> Option<(Streams, Vec<usize>)> {
    streams_within(d, s, min_run, glyphs, threads, usize::MAX)
}

/// The glyphs of `d` as streams, with simple glyphs written again with runs from `min_run`:
/// in pieces of `STREAM_PIECE` glyphs on all threads, joined stream by stream (each glyph's
/// part depends on it alone; a 15.7 MB CJK font's base took 14% of its level 4 decoding). None
/// past `most` bytes of triplets (a byte a point at least) on all threads together, counted as
/// they are written, pieces started past it stopping at once: a degenerate font's points made its
/// streams 600 times its size (C18 open item 2), and each thread took `most` of its own (council
/// round 16, Neon H2: whether a font transformed depended on the threads). The other streams take
/// at most a few bytes a byte of the glyphs (within what a `Vec` holds: [`font_held`]).
#[allow(clippy::disallowed_methods)] // the streams of a font within `font_held` (32-bit targets), one length a glyph (at most 65,535: `sfnt`)
fn streams_within(d: &[u8], s: &Sfnt, min_run: usize, glyphs: usize, threads: usize, most: usize) -> Option<(Streams, Vec<usize>)> {
    let piece = crate::tune::get("GLYPHPIECE", STREAM_PIECE);
    let pieces = glyphs.div_ceil(piece);
    let written = (core::sync::atomic::AtomicUsize::new(0), most);
    if pieces < 2 || threads < 2 {
        let mut st = Streams::default();
        return streams_of(d, s, min_run, 0..glyphs, &mut st, &written).map(|lengths| (st, lengths));
    }
    let parts = crate::parallel(pieces, threads, |k| {
        if written.0.load(core::sync::atomic::Ordering::Relaxed) > most {
            return None;
        }
        let mut st = Streams::default();
        let lengths = streams_of(d, s, min_run, k * piece..((k + 1) * piece).min(glyphs), &mut st, &written)?;
        Some((st, lengths))
    });
    let mut parts = parts.into_iter();
    let (mut st, mut lengths) = parts.next()??;
    for part in parts {
        let (mut more, more_lengths) = part?;
        for (to, from) in st.all_mut().into_iter().zip(more.all_mut()) {
            to.append(from);
        }
        lengths.extend_from_slice(&more_lengths);
    }
    Some((st, lengths))
}

/// Glyphs per piece of [`streams`] and [`glyphs_back_parallel`]: a 1 MB CJK font's 3 KB delta
/// at level 4 decoded in 6.7 ms with pieces of 128, 16.7 ms with 2048 (ultlf, 540 KB: 4.5 and
/// 6.3 ms; a 26 MB CJK font 99 and 103 ms; 64 no faster).
const STREAM_PIECE: usize = 128;

/// [`streams_within`] of the glyphs `range`, appended to `st`; their lengths. None once the
/// triplets `written` counts (with these) pass its most, or where they cannot be held (32-bit
/// targets: doubled past 1 GiB they panicked; council round 16, Neon H2).
#[allow(clippy::disallowed_methods)] // the transform's streams, stopped past `transformed_limit` (C21; on all threads together, C23), of a font within `font_held` (32-bit targets)
fn streams_of(d: &[u8], s: &Sfnt, min_run: usize, range: core::ops::Range<usize>, st: &mut Streams, (written, most): &(core::sync::atomic::AtomicUsize, usize)) -> Option<Vec<usize>> {
    let entry = if s.long_loca { 4 } else { 2 };
    let offset = |k: usize| -> Option<usize> {
        let at = s.loca.0 + entry * k;
        Some(if s.long_loca { u32_at(d, at)? } else { u16_at(d, at)? * 2 })
    };
    let mut lengths = Vec::with_capacity(range.len());
    let (mut scratch, mut o) = (Vec::new(), Outline::new());
    for k in range {
        let (a, b) = (offset(k)?, offset(k + 1)?);
        if b < a || b > s.glyf.1 {
            return None;
        }
        let g = &d[s.glyf.0 + a..s.glyf.0 + b];
        lengths.push(g.len());
        if g.is_empty() {
            st.kinds.push(0);
            continue;
        }
        let n = if g.len() >= 10 { i16_at(g, 0)? } else { -2 };
        let (kind, end) = if n > 0 {
            match o.parse(g, n as usize, &mut scratch) {
                Some(()) => {
                    let b = o.bounds;
                    let points_at = o.instructions.0 + o.instructions.1;
                    // At most 65,535 points, as the rebuild takes (FORMAT.md, Glyphs of a font).
                    if o.on.len() <= 0xFFFF && o.canonical(g, min_run) && b.iter().all(|v| i16::try_from(*v).is_ok()) {
                        st.contours.extend_from_slice(&g[..2]);
                        for &c in &o.contours {
                            put_u255(&mut st.points, c);
                        }
                        // Written by index into room made at once (a push per byte took a
                        // tenth of a font-layer decode with the rebuild's).
                        let n = o.on.len();
                        let (t0, f0) = (st.triplets.len(), st.flags.len());
                        st.triplets.resize(t0 + 4 * n, 0);
                        st.flags.resize(f0 + n, 0);
                        let (room, flags) = (&mut st.triplets[t0..], &mut st.flags[f0..]);
                        let mut at = 0;
                        for (k, flag) in flags.iter_mut().enumerate() {
                            let (f, used) = triplet(o.dx[k], o.dy[k], &mut room[at..]);
                            at += used;
                            *flag = f | if o.on[k] { 0 } else { 128 };
                        }
                        st.triplets.truncate(t0 + at);
                        if written.fetch_add(at, core::sync::atomic::Ordering::Relaxed).saturating_add(at) > *most {
                            return None;
                        }
                        let mut computed = [0u8; 8];
                        for (k, v) in b.iter().enumerate() {
                            computed[2 * k..2 * k + 2].copy_from_slice(&(*v as i16).to_be_bytes());
                        }
                        if computed[..] == g[2..10] {
                            st.box_bits.push(0);
                        } else {
                            st.box_bits.push(1);
                            st.boxes.extend_from_slice(&g[2..10]);
                        }
                        put_u255(&mut st.instruction_lengths, o.instructions.1);
                        st.instructions.extend_from_slice(&g[o.instructions.0..points_at]);
                        (if o.overlap { 2 } else { 1 }, o.end)
                    } else {
                        (4, g.len())
                    }
                }
                None => (4, g.len()),
            }
        } else if n < 0 && n != -2 {
            match components_len(&g[10..]).map(|n| 10 + n) {
                Some(end) => {
                    st.contours.extend_from_slice(&g[..2]);
                    st.boxes.extend_from_slice(&g[2..10]);
                    st.composites.extend_from_slice(&g[10..end]);
                    (3, end)
                }
                None => (4, g.len()),
            }
        } else {
            (4, g.len())
        };
        st.kinds.push(kind);
        if kind == 4 {
            write_varint(&mut st.raw, g.len() as u64);
            st.raw.extend_from_slice(g);
        } else {
            // Padding, usually zeros to an even or a 4-byte length.
            let pad = g.len() - end;
            st.pad_lengths.push(u8::try_from(pad).ok()?);
            st.pads.extend_from_slice(&g[end..]);
        }
    }
    Some(lengths)
}

/// The font `d` in transformed form, if it is a TrueType font the transform gives back.
/// Whether `d` has a TrueType font's table directory with `glyf`, `loca` and `head` (cheap: no
/// glyph is read).
pub(crate) fn may_be_font(d: &[u8]) -> bool {
    d.len() >= MIN_FONT && sfnt(d).is_some()
}

#[cfg(test)]
pub(crate) fn transform(d: &[u8]) -> Option<Vec<u8>> {
    transform_threads(d, crate::decode_cores(), usize::MAX)
}

/// [`transform`] on `threads` threads, none where its triplets pass `most` bytes.
fn transform_threads(d: &[u8], threads: usize, most: usize) -> Option<Vec<u8>> {
    let out = transform_with(d, None, threads, most)?;
    (rebuild(&out, d.len(), None, threads).ok()? == d).then_some(out)
}

/// [`transform`] without the check that it gives the font back (the decoder's, for a base the
/// encoder checked: the same bytes either way).
#[cfg(test)]
fn transform_unchecked(d: &[u8]) -> Option<Vec<u8>> {
    transform_with(d, None, crate::decode_cores(), usize::MAX)
}

/// [`transform`] without the check, with the repeat threshold `min_run` if known (else found
/// by probing the first glyphs); none where the triplets pass `most` bytes.
#[allow(clippy::disallowed_methods)] // the loca table and output exactly their room (`form_room`)
fn transform_with(d: &[u8], min_run: Option<usize>, threads: usize, most: usize) -> Option<Vec<u8>> {
    if d.len() < MIN_FONT || !font_held(d.len()) {
        return None;
    }
    let s = sfnt(d)?;
    // The repeat threshold the font's compiler used: the one with fewer raw glyphs among the
    // first ones (fonts keep to one).
    let probe = s.glyphs.min(PROBE_GLYPHS);
    let min_run = match min_run {
        Some(m) => m,
        None => [3usize, 2]
            .into_iter()
            .filter_map(|m| streams_within(d, &s, m, probe, threads, most).map(|(st, _)| (st.raw.len(), m)))
            .min()?
            .1,
    };
    let (mut st, lengths) = streams_within(d, &s, min_run, s.glyphs, threads, most)?;
    // `loca` from the lengths, where that gives it back.
    let mut loca = Vec::with_capacity(s.loca.1);
    let mut at = 0usize;
    let rebuilt = (|| {
        for &len in lengths.iter().chain(core::iter::once(&0)) {
            if s.long_loca {
                loca.extend_from_slice(&u32::try_from(at).ok()?.to_be_bytes());
            } else {
                if !at.is_multiple_of(2) {
                    return None;
                }
                loca.extend_from_slice(&u16::try_from(at / 2).ok()?.to_be_bytes());
            }
            at += len;
        }
        Some(())
    })()
    .is_some()
        && loca == d[s.loca.0..s.loca.0 + s.loca.1];
    drop(loca);
    if !rebuilt {
        st.raw.extend_from_slice(&d[s.loca.0..s.loca.0 + s.loca.1]);
    }
    let mut out = form_room(d, &s, &st);
    write_varint(&mut out, d.len() as u64);
    for v in [s.glyf.0, s.glyf.1, s.loca.0, s.loca.1, s.glyphs] {
        write_varint(&mut out, v as u64);
    }
    write_varint(&mut out, u64::from(s.long_loca) | u64::from(rebuilt) << 1 | ((min_run as u64) << 2));
    // Everything but the two tables, in order.
    let mut cuts = [s.glyf, s.loca];
    cuts.sort_unstable();
    let mut from = 0;
    for (start, len) in cuts {
        out.extend_from_slice(&d[from..start]);
        from = start + len;
    }
    out.extend_from_slice(&d[from..]);
    for stream in st.all() {
        write_varint(&mut out, stream.len() as u64);
    }
    for stream in st.all() {
        out.extend_from_slice(stream);
    }
    Some(out)
}

/// Room for the transformed form of `d` with the streams `st`: its header's varints (at most 10
/// bytes each), the font without `glyf` and `loca`, the streams and their lengths.
#[allow(clippy::disallowed_methods)] // exactly the transformed font's room
fn form_room(d: &[u8], s: &Sfnt, st: &Streams) -> Vec<u8> {
    let streams = st.all().iter().map(|v| v.len() + 10).sum::<usize>();
    Vec::with_capacity(70 + d.len().saturating_sub(s.glyf.1 + s.loca.1) + streams)
}

/// What the streams of the simple glyphs of `d` take beyond their bytes, as their headers give
/// their contours and points (cheap: no outline is read): a byte a contour (a count of up to 3
/// bytes for an end point of 2), and 3 a point (its flag, and a triplet up to 2 bytes longer
/// than its coordinates). Summed as `u64`, all the address space past it (32-bit targets: glyphs
/// sharing their bytes wrapped the sum; C21 sweep).
fn point_bytes(d: &[u8], s: &Sfnt) -> usize {
    let bytes: u64 = (0..s.glyphs)
        .filter_map(|k| {
            let g = glyph_of(d, s, k)?;
            let n = usize::try_from(i16_at(g, 0)?).ok().filter(|&n| n > 0)?;
            Some((n + 3 * (u16_at(g, 8 + 2 * n)? + 1)) as u64)
        })
        .sum();
    usize::try_from(bytes).unwrap_or(usize::MAX)
}

/// The glyphs from the streams `r`: `count` of them appended to `glyf` (at most `glyf_len`
/// bytes of them), each one's start (from where they begin in `glyf`) in `offsets`.
#[allow(clippy::disallowed_methods)] // one glyph's points (at most 65,535, checked before); its bytes in the room `fits` made; one offset a glyph
fn glyphs_back(r: &mut [Reader<'_>; 13], count: usize, min_run: usize, glyf: &mut Vec<u8>, offsets: &mut Vec<usize>, glyf_len: usize) -> Result<(), Error> {
    let start = glyf.len();
    let [kinds, contours, points, point_flags, triplets, box_bits, boxes, ins_len, ins, comps, raw, pad_len, pads] = r;
    // A glyph's end points, flags and coordinates, written as `encode_points` (the tests'
    // reference) writes them.
    let (mut ends, mut flags, mut xs, mut ys) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for _ in 0..count {
        offsets.push(glyf.len() - start);
        let kind = kinds.byte()?;
        match kind {
            0 => continue,
            1 | 2 => {
                let n_bytes = contours.bytes(2)?;
                let n = usize::try_from(i16::from_be_bytes([n_bytes[0], n_bytes[1]])).map_err(|_| Error::Corrupt)?;
                ends.clear();
                let mut total = 0usize;
                for _ in 0..n {
                    total = total.checked_add(points.u255()?).ok_or(Error::Corrupt)?;
                    ends.push(total.checked_sub(1).ok_or(Error::Corrupt)?);
                }
                // At most 65,535 points, before they are read and written out (5 bytes a point).
                if total > 0xFFFF {
                    return Err(Error::Corrupt);
                }
                let point_classes = point_flags.bytes(total)?;
                let data_len = point_classes.iter().map(|&f| usize::from(TRIPLET_BYTES[usize::from(f & 0x7F)])).sum();
                let data = triplets.bytes(data_len)?;
                // One pass: each point's flag and coordinate bytes, and the box of the points.
                let (b, wide) = points_back(point_classes, data, kind == 2, (&mut flags, &mut xs, &mut ys));
                if wide {
                    return Err(Error::Corrupt);
                }
                let given = (box_bits.byte()? != 0).then(|| boxes.bytes(8)).transpose()?;
                let il = ins_len.u255()?;
                let instructions = ins.bytes(il)?;
                let folded = fold_flags(&mut flags, min_run);
                // The glyph's bytes, all of them faults past `glyf`'s length (any fault here is
                // corrupt): checked before they are written, into the room the font has.
                fits(glyf, start, glyf_len, 12 + 2 * n + il + folded + xs.len() + ys.len())?;
                glyf.extend_from_slice(n_bytes);
                if let Some(given) = given {
                    glyf.extend_from_slice(given);
                } else {
                    for v in b {
                        glyf.extend_from_slice(&(v as i16).to_be_bytes());
                    }
                }
                for &e in &ends {
                    glyf.extend_from_slice(&(e as u16).to_be_bytes());
                }
                glyf.extend_from_slice(&(il as u16).to_be_bytes());
                glyf.extend_from_slice(instructions);
                glyf.extend_from_slice(&flags[..folded]);
                glyf.extend_from_slice(&xs);
                glyf.extend_from_slice(&ys);
            }
            3 => {
                let (head, bbox) = (contours.bytes(2)?, boxes.bytes(8)?);
                let n = components_len(&comps.data[comps.at..]).ok_or(Error::Corrupt)?;
                fits(glyf, start, glyf_len, 10 + n)?;
                glyf.extend_from_slice(head);
                glyf.extend_from_slice(bbox);
                glyf.extend_from_slice(comps.bytes(n)?);
            }
            4 => {
                let n = raw.field()?;
                let bytes = raw.bytes(n)?;
                fits(glyf, start, glyf_len, n)?;
                glyf.extend_from_slice(bytes);
                continue;
            }
            _ => return Err(Error::Corrupt),
        }
        let pad = usize::from(pad_len.byte()?);
        let bytes = pads.bytes(pad)?;
        fits(glyf, start, glyf_len, pad)?;
        glyf.extend_from_slice(bytes);
    }
    Ok(())
}

/// Whether `more` bytes appended to `glyf` keep the glyphs from `start` on within `glyf_len`,
/// and room for them (too large where it cannot be had: on 32-bit targets, unlimited, a piece's
/// glyphs doubled past what a `Vec` holds; C20 sweep N4).
fn fits(glyf: &mut Vec<u8>, start: usize, glyf_len: usize, more: usize) -> Result<(), Error> {
    if (glyf.len() - start).saturating_add(more) > glyf_len {
        return Err(Error::Corrupt);
    }
    Ok(glyf.room_for(more)?)
}

/// A simple glyph's points from their classes and triplet data (`overlap`: the first point's
/// flag has the overlap bit): each point's flag, x and y bytes as a compiler writes them, the box
/// of the points, and whether any delta does not fit 16 bits.
#[allow(clippy::disallowed_methods)] // one glyph's points: at most 65,535 (checked before)
fn points_back(point_classes: &[u8], mut data: &[u8], overlap: bool, (flags, xs, ys): (&mut Vec<u8>, &mut Vec<u8>, &mut Vec<u8>)) -> ([i32; 4], bool) {
    let total = point_classes.len();
    // Written by index into room made at once, as `fold_flags`.
    flags.clear();
    flags.resize(total, 0);
    xs.clear();
    xs.resize(2 * total, 0);
    ys.clear();
    ys.resize(2 * total, 0);
    let (mut xn, mut yn) = (0, 0);
    let (mut x, mut y, mut wide) = (0i32, 0i32, false);
    let mut b = [i32::MAX, i32::MAX, i32::MIN, i32::MIN];
    for (k, &f) in point_classes.iter().enumerate() {
        let class = f & 0x7F;
        let used = usize::from(TRIPLET_BYTES[usize::from(class)]);
        let (dx, dy) = untriplet(class, &data[..used]);
        data = &data[used..];
        wide |= i16::try_from(dx).is_err() || i16::try_from(dy).is_err();
        let mut flag = u8::from(f & 0x80 == 0) | if k == 0 && overlap { 0x40 } else { 0 };
        for (v, out, n, short, same) in [(dx, &mut *xs, &mut xn, 2u8, 16u8), (dy, &mut *ys, &mut yn, 4, 32)] {
            match v {
                0 => flag |= same,
                -255..=-1 => {
                    flag |= short;
                    out[*n] = v.unsigned_abs() as u8;
                    *n += 1;
                }
                1..=255 => {
                    flag |= short | same;
                    out[*n] = v as u8;
                    *n += 1;
                }
                _ => {
                    out[*n..*n + 2].copy_from_slice(&(v as i16).to_be_bytes());
                    *n += 2;
                }
            }
        }
        flags[k] = flag;
        (x, y) = (x.wrapping_add(dx), y.wrapping_add(dy));
        b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
    }
    xs.truncate(xn);
    ys.truncate(yn);
    (b, wide)
}

/// A simple glyph's point `flags`, runs of equal ones from `min_run` on folded with the repeat
/// bit, in place (folded, they take at most as many bytes, and each is written where those read
/// already were); their length. By index: a push per byte was a sixth of the function's
/// instructions.
fn fold_flags(flags: &mut [u8], min_run: usize) -> usize {
    let (mut k, mut at) = (0, 0);
    while k < flags.len() {
        // Eight flags none equal to the next: eight runs of one, written as they are (most of a
        // glyph's runs are one flag long; runs from `min_run` on are at least two).
        if let (Some(a), Some(b)) = (flags.get(k..k + 8), flags.get(k + 1..k + 9)) {
            let word = |w: &[u8]| <[u8; 8]>::try_from(w).map_or(0, u64::from_le_bytes);
            let x = word(a) ^ word(b);
            if x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080 == 0 {
                flags.copy_within(k..k + 8, at);
                at += 8;
                k += 8;
                continue;
            }
        }
        let mut run = 1;
        while k + run < flags.len() && flags[k + run] == flags[k] && run < 256 {
            run += 1;
        }
        if run >= min_run {
            flags[at] = flags[k] | 8;
            flags[at + 1] = (run - 1) as u8;
            at += 2;
            k += run;
        } else {
            flags[at] = flags[k];
            at += 1;
            k += 1;
        }
    }
    at
}

/// Moves the streams `r` past one glyph, as [`glyphs_back`] reads it.
fn skip_glyph(r: &mut [Reader<'_>; 13]) -> Result<(), Error> {
    let [kinds, contours, points, point_flags, triplets, box_bits, boxes, ins_len, ins, comps, raw, pad_len, pads] = r;
    match kinds.byte()? {
        0 => return Ok(()),
        1 | 2 => {
            let n_bytes = contours.bytes(2)?;
            let n = usize::try_from(i16::from_be_bytes([n_bytes[0], n_bytes[1]])).map_err(|_| Error::Corrupt)?;
            let mut total = 0usize;
            for _ in 0..n {
                total = total.checked_add(points.u255()?).ok_or(Error::Corrupt)?;
            }
            let flags = point_flags.bytes(total)?;
            triplets.bytes(flags.iter().map(|&f| usize::from(TRIPLET_BYTES[usize::from(f & 0x7F)])).sum())?;
            if box_bits.byte()? != 0 {
                boxes.bytes(8)?;
            }
            let il = ins_len.u255()?;
            ins.bytes(il)?;
        }
        3 => {
            contours.bytes(2)?;
            boxes.bytes(8)?;
            let n = components_len(&comps.data[comps.at..]).ok_or(Error::Corrupt)?;
            comps.bytes(n)?;
        }
        4 => {
            let n = raw.field()?;
            raw.bytes(n)?;
            return Ok(());
        }
        _ => return Err(Error::Corrupt),
    }
    let pad = usize::from(pad_len.byte()?);
    pads.bytes(pad)?;
    Ok(())
}

/// Bytes after each triplet flag ([`untriplet`]).
const TRIPLET_BYTES: [u8; 128] = {
    let mut t = [0u8; 128];
    let mut f = 0;
    while f < 128 {
        t[f] = if f < 84 {
            1
        } else if f < 120 {
            2
        } else if f < 124 {
            3
        } else {
            4
        };
        f += 1;
    }
    t
};

/// [`glyphs_back`] for all `glyphs`: in pieces of `GLYPH_PIECE` glyphs on all threads, each
/// piece's place in the streams found by a first pass that only skips (rebuilding the glyphs
/// of a 15.7 MB CJK font took over a third of its level 4 decoding on one thread). Appended to
/// `glyf` (the font being rebuilt: no copy of the table of its own); the glyphs' starts from
/// where they begin there.
#[allow(clippy::disallowed_methods)] // at most 65,535 glyphs, pieces of `GLYPH_PIECE`; a piece's bytes within `fits`
fn glyphs_back_parallel(
    r: &mut [Reader<'_>; 13],
    glyphs: usize,
    min_run: usize,
    glyf_len: usize,
    glyf: &mut Vec<u8>,
    threads: usize,
) -> Result<Vec<usize>, Error> {
    let piece = crate::tune::get("GLYPHPIECE", GLYPH_PIECE);
    let pieces = glyphs.div_ceil(piece);
    let start = glyf.len();
    let mut offsets = Vec::with_capacity(glyphs + 1);
    if pieces < 2 || threads < 2 {
        glyphs_back(r, glyphs, min_run, glyf, &mut offsets, glyf_len)?;
        return Ok(offsets);
    }
    let mut starts = Vec::with_capacity(pieces + 1);
    let mut at = *r;
    for k in 0..pieces {
        starts.push(at);
        for _ in k * piece..((k + 1) * piece).min(glyphs) {
            skip_glyph(&mut at)?;
        }
    }
    starts.push(at);
    let parts = crate::parallel(pieces, threads, |k| {
        let mut here = starts[k];
        let count = ((k + 1) * piece).min(glyphs) - k * piece;
        let (mut g, mut o) = (Vec::new(), Vec::with_capacity(count));
        glyphs_back(&mut here, count, min_run, &mut g, &mut o, glyf_len)?;
        // Each piece must end where the next one starts.
        if here.iter().zip(&starts[k + 1]).any(|(a, b)| a.at != b.at) {
            return Err(Error::Corrupt);
        }
        Ok((g, o))
    });
    for part in parts {
        let (g, o) = part?;
        let shift = glyf.len() - start;
        offsets.extend(o.into_iter().map(|x| x + shift));
        // Checked first: never past the room made for the output.
        if shift.saturating_add(g.len()) > glyf_len {
            return Err(Error::Corrupt);
        }
        #[allow(clippy::disallowed_methods)] // within `glyf_len`, checked just above, in the room `rebuild` made
        glyf.extend_from_slice(&g);
    }
    *r = at;
    Ok(offsets)
}

/// Glyphs per piece of [`glyphs_back_parallel`] (as [`STREAM_PIECE`]).
const GLYPH_PIECE: usize = STREAM_PIECE;

/// The font a transformed form `t` gives back, at most `limit` bytes.
#[cfg(test)]
pub(crate) fn untransform(t: &[u8], limit: usize) -> Result<Vec<u8>, Error> {
    rebuild(t, limit, None, crate::decode_cores())
}

/// The glyphs a v2 delta copies ([`decode_v2`]): from `base` (its tables `sb`), the runs, and
/// how many glyphs the transformed form holds besides them.
type Copies<'a> = (&'a [u8], &'a Sfnt, &'a [(usize, usize, usize)], usize);

/// The font of a transformed form `t` ([`untransform`]); with `copies`, of a v2 delta's reduced
/// form (FORMAT.md, font layer v2): the runs' glyphs copied from the base between the rebuilt
/// ones, `loca` rebuilt, every stream read to its end.
#[allow(clippy::too_many_lines)]
#[allow(clippy::disallowed_methods)] // within the room for `len` (`try_reserve_exact`): the parts add up to it; one offset a glyph
fn rebuild(t: &[u8], limit: usize, copies: Option<Copies<'_>>, threads: usize) -> Result<Vec<u8>, Error> {
    // The form is data the inner delta rebuilt, not the delta: a varint it cuts short is corrupt
    // there, as every other fault of it (truncated is for deltas cut short).
    let mut h = Reader::new(t);
    let len = h.field()?;
    if len > limit {
        return Err(Error::TooLarge);
    }
    let (glyf_at, glyf_len, loca_at, loca_len, held) = (h.field()?, h.field()?, h.field()?, h.field()?, h.field()?);
    let flags = h.field()?;
    let (long_loca, rebuilt, min_run) = (flags & 1 != 0, flags & 2 != 0, flags >> 2);
    if !(2..=3).contains(&min_run) || flags >> 4 != 0 {
        return Err(Error::Corrupt);
    }
    let runs = copies.map_or(&[][..], |c| c.2);
    let glyphs = match copies {
        // The runs' glyphs and the form's add up to the glyph count, `loca` has its entries.
        Some((_, _, _, others)) if held != others || !rebuilt || loca_len != (if long_loca { 4 } else { 2 }) * (held + runs.iter().map(|r| r.2).sum::<usize>() + 1) => return Err(Error::Corrupt),
        Some(_) => held + runs.iter().map(|r| r.2).sum::<usize>(),
        None => held,
    };
    // A font has at most 65,535 glyphs and a `loca` of 2 or 4 bytes for each and one more.
    if glyphs > usize::from(u16::MAX) || loca_len > 4 * (glyphs + 1) {
        return Err(Error::Corrupt);
    }
    let rest_len = len.checked_sub(glyf_len).and_then(|l| l.checked_sub(loca_len)).ok_or(Error::Corrupt)?;
    let rest = h.bytes(rest_len)?;
    let mut sizes = [0usize; 13];
    for s in &mut sizes {
        *s = h.field()?;
    }
    let mut readers = [Reader::new(&[]); 13];
    for (r, &s) in readers.iter_mut().zip(&sizes) {
        *r = Reader::new(h.bytes(s)?);
    }
    if !h.done() {
        return Err(Error::Corrupt);
    }
    // The two tables back in their places: the glyphs rebuilt where they go, `loca` (which
    // follows from them) written into its place after.
    // By offset, `glyf` first where the offsets are equal (FORMAT.md, the transformed form).
    let parts = if loca_at < glyf_at { [(loca_at, false), (glyf_at, true)] } else { [(glyf_at, true), (loca_at, false)] };
    // Reserved whole: `len` is the length the delta declares, within the caller's limit (as the
    // decoders reserve their outputs), and a font with a larger `glyf` grew it by doubling.
    let mut out = Vec::new();
    out.try_reserve_exact(len).map_err(|_| Error::TooLarge)?;
    let (mut from, mut offsets, mut loca_place) = (0usize, Vec::new(), 0);
    for (at, glyf) in parts {
        let take = at.checked_sub(out.len()).ok_or(Error::Corrupt)?;
        let end = from.checked_add(take).ok_or(Error::Corrupt)?;
        out.extend_from_slice(rest.get(from..end).ok_or(Error::Corrupt)?);
        from = end;
        if glyf {
            let start = out.len();
            let (mut i, mut next) = (0, 0);
            while i < glyphs {
                if let (Some(&(n, b, run)), Some((base, sb, ..))) = (runs.get(next).filter(|r| r.0 == i), copies) {
                    next += 1;
                    for g in b..b + run {
                        let glyph = glyph_of(base, sb, g).ok_or(Error::Corrupt)?;
                        if glyph.len() > glyf_len - (out.len() - start) {
                            return Err(Error::Corrupt);
                        }
                        offsets.push(out.len() - start);
                        out.extend_from_slice(glyph);
                    }
                    i = n + run;
                } else {
                    let stop = runs.get(next).map_or(glyphs, |r| r.0);
                    let shift = out.len() - start;
                    let more = glyphs_back_parallel(&mut readers, stop - i, min_run, glyf_len - shift, &mut out, threads)?;
                    offsets.extend(more.into_iter().map(|x| x + shift));
                    i = stop;
                }
                if out.len() - start > glyf_len {
                    return Err(Error::Corrupt);
                }
            }
            if out.len() - start != glyf_len {
                return Err(Error::Corrupt);
            }
            offsets.push(glyf_len);
        } else {
            loca_place = out.len();
            out.resize(loca_place + loca_len, 0);
        }
    }
    out.extend_from_slice(rest.get(from..).ok_or(Error::Corrupt)?);
    let [.., raw, _, _] = &mut readers;
    let loca = &mut out[loca_place..loca_place + loca_len];
    if rebuilt {
        let entry = if long_loca { 4 } else { 2 };
        if offsets.len() * entry != loca_len {
            return Err(Error::Corrupt);
        }
        for (o, place) in offsets.into_iter().zip(loca.chunks_exact_mut(entry)) {
            if long_loca {
                place.copy_from_slice(&u32::try_from(o).map_err(|_| Error::Corrupt)?.to_be_bytes());
            } else if o % 2 == 0 {
                place.copy_from_slice(&u16::try_from(o / 2).map_err(|_| Error::Corrupt)?.to_be_bytes());
            } else {
                // Short offsets are halves: an odd one has none (in either version).
                return Err(Error::Corrupt);
            }
        }
    } else {
        let stored = raw.bytes(loca_len)?;
        // `loca` goes as it is only where the glyphs do not give it (flag bit 1 clear).
        if loca_given(&offsets, stored, long_loca) {
            return Err(Error::Corrupt);
        }
        loca.copy_from_slice(stored);
    }
    // Every stream read to its end, in both versions (FORMAT.md, the transformed form).
    if readers.iter().any(|r| !r.done()) || out.len() != len {
        return Err(Error::Corrupt);
    }
    Ok(out)
}

/// Whether `stored`, a `loca` table (long offsets or halved short ones), is the one the glyph
/// offsets `offsets` give.
fn loca_given(offsets: &[usize], stored: &[u8], long_loca: bool) -> bool {
    let entry = if long_loca { 4 } else { 2 };
    offsets.len() * entry == stored.len()
        && offsets.iter().zip(stored.chunks_exact(entry)).all(|(&o, s)| {
            if long_loca {
                u32::try_from(o).is_ok_and(|o| o.to_be_bytes() == s)
            } else {
                o.is_multiple_of(2) && u16::try_from(o / 2).is_ok_and(|o| o.to_be_bytes() == s)
            }
        })
}

/// A delta of `new` against `base` through the transform, if `new` is a TrueType font it gives
/// back (`inner` codes the transformed forms).
#[allow(clippy::disallowed_methods)] // encoder: a header and the inner delta held
pub(crate) fn encode(base: &[u8], new: &[u8], inner: crate::Options) -> Option<Vec<u8>> {
    let threads = inner.thread_count();
    // Transforms past what the decoder takes are not made: their streams stop there (a degenerate
    // font's took 600 times its bytes; C18 open item 2). Such a base is coded as it is, as a base
    // that does not transform.
    let t_new = transform_threads(new, threads, transformed_limit(new.len())).filter(|t| t.len() <= transformed_limit(new.len()))?;
    let t_base = transform_threads(base, threads, transformed_limit(base.len()));
    let mut out = vec![FONT_BYTE];
    write_varint(&mut out, new.len() as u64);
    // The base's repeat threshold, so that the decoder need not probe for it.
    write_varint(&mut out, t_base.as_deref().map_or(Some(0), min_run_of)? as u64);
    // The inner delta's codings are weighed on the whole decode, the transforms included.
    let glyf = |d: &[u8]| sfnt(d).map_or(0, |s| s.glyf.1) as u64;
    let base_glyf = if t_base.is_some() { glyf(base) } else { 0 };
    let [per_base, per_new, per_byte] = TRANSFORM_WORK;
    let transforms = (per_base * base_glyf + per_new * glyf(new) + per_byte * new.len() as u64) / 10;
    out.extend_from_slice(&crate::encode_one(t_base.as_deref().unwrap_or(base), &t_new, inner.outer_work(transforms)));
    // Glyphs copied whole from the base cost the v2 form neither transform (FORMAT.md, font layer
    // v2): kept where smaller (`with_fonts` then weighs the smaller against the plain delta).
    match t_base.as_deref().and_then(|t_base| encode_v2(base, new, (t_base, &t_new), inner)) {
        Some(v2) if v2.len() < out.len() => Some(v2),
        _ => Some(out),
    }
}

/// The font layer's first v2 mode (FORMAT.md, font layer v2): 4 + the base's repeat threshold
/// minus 2.
const V2_MODE: usize = 4;

/// Runs of `new`'s glyphs equal byte for byte to consecutive glyphs of `base`: (new start, base
/// start, length), in order, from each new glyph the longest run of at most `RUN_CANDIDATES`
/// base glyphs with its bytes (hashed, then compared).
#[allow(clippy::disallowed_methods)] // at most 65,535 glyphs
fn glyph_runs(base: &[u8], sb: &Sfnt, new: &[u8], sn: &Sfnt) -> Option<Vec<(usize, usize, usize)>> {
    let hash = |g: &[u8]| g.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    let base_glyphs: Vec<&[u8]> = (0..sb.glyphs).map(|i| glyph_of(base, sb, i)).collect::<Option<_>>()?;
    let new_glyphs: Vec<&[u8]> = (0..sn.glyphs).map(|i| glyph_of(new, sn, i)).collect::<Option<_>>()?;
    let mut by_hash: Vec<(u64, usize)> = base_glyphs.iter().enumerate().map(|(j, g)| (hash(g), j)).collect();
    by_hash.sort_unstable();
    let mut runs = Vec::new();
    let mut i = 0;
    while i < new_glyphs.len() {
        let h = hash(new_glyphs[i]);
        let from = by_hash.partition_point(|e| e.0 < h);
        let mut best = (0, 0);
        for &(_, j) in by_hash[from..].iter().take_while(|e| e.0 == h).take(RUN_CANDIDATES) {
            let n = new_glyphs[i..].iter().zip(&base_glyphs[j..]).take_while(|(a, b)| a == b).count();
            if n > best.0 {
                best = (n, j);
            }
        }
        if best.0 == 0 {
            i += 1;
        } else {
            runs.push((i, best.1, best.0));
            i += best.0;
        }
    }
    Some(runs)
}

/// Base glyphs [`glyph_runs`] tries for each new glyph: empty glyphs (all alike) would make
/// every lookup scan them all.
const RUN_CANDIDATES: usize = 64;

/// Glyph `i`'s bytes in font `d`.
fn glyph_of<'a>(d: &'a [u8], s: &Sfnt, i: usize) -> Option<&'a [u8]> {
    let at = |k: usize| if s.long_loca { u32_at(d, s.loca.0 + 4 * k) } else { u16_at(d, s.loca.0 + 2 * k).map(|x| 2 * x) };
    let (from, to) = (at(i)?, at(i + 1)?);
    d.get(s.glyf.0..)?.get(from..to)
}

/// The reduced transformed form of font `d` (FORMAT.md, font layer v2): the transformed form's
/// fields with the glyph count of the glyphs `keep` marks, `loca` rebuilt, the font without
/// `glyf` and `loca`, and those glyphs' streams only.
#[allow(clippy::disallowed_methods)] // encoder: the transform's streams, stopped past `transformed_limit` (C21); the output exactly its room (`form_room`)
fn transform_subset(d: &[u8], s: &Sfnt, min_run: usize, keep: &[bool]) -> Option<Vec<u8>> {
    if !font_held(d.len()) {
        return None;
    }
    let mut st = Streams::default();
    // Within the encoder's cap, as the whole font's transform (the decoder's too: council round 16,
    // Neon H2).
    let written = (core::sync::atomic::AtomicUsize::new(0), transformed_limit(d.len()));
    let (mut kept, mut k) = (0, 0);
    while k < s.glyphs {
        if !keep[k] {
            k += 1;
            continue;
        }
        let from = k;
        while k < s.glyphs && keep[k] {
            k += 1;
        }
        streams_of(d, s, min_run, from..k, &mut st, &written)?;
        kept += k - from;
    }
    let mut out = form_room(d, s, &st);
    write_varint(&mut out, d.len() as u64);
    for v in [s.glyf.0, s.glyf.1, s.loca.0, s.loca.1, kept] {
        write_varint(&mut out, v as u64);
    }
    write_varint(&mut out, u64::from(s.long_loca) | 2 | ((min_run as u64) << 2));
    let mut cuts = [s.glyf, s.loca];
    cuts.sort_unstable();
    let mut from = 0;
    for (start, len) in cuts {
        out.extend_from_slice(d.get(from..start)?);
        from = start + len;
    }
    out.extend_from_slice(d.get(from..)?);
    for stream in st.all() {
        write_varint(&mut out, stream.len() as u64);
    }
    for stream in st.all() {
        out.extend_from_slice(stream);
    }
    Some(out)
}

/// The v2 font delta of `new` against `base` (FORMAT.md, font layer v2), from both fonts'
/// transformed forms (`t_base`, `t_new`: their repeat thresholds, and whether `loca` follows
/// from the glyphs): `None` where no glyph runs, `loca` is not rebuilt, or the delta does not
/// give the font back.
#[allow(clippy::disallowed_methods)] // at most 65,535 glyphs; a header and the inner delta held
fn encode_v2(base: &[u8], new: &[u8], (t_base, t_new): (&[u8], &[u8]), inner: crate::Options) -> Option<Vec<u8>> {
    let (sb, sn) = (sfnt(base)?, sfnt(new)?);
    let (base_run, new_flags) = (min_run_of(t_base)?, flags_of(t_new)?);
    if new_flags & 2 == 0 {
        return None;
    }
    let runs = glyph_runs(base, &sb, new, &sn)?;
    if runs.is_empty() {
        return None;
    }
    let (mut outside, mut touched) = (vec![true; sb.glyphs], vec![true; sn.glyphs]);
    for &(n, b, len) in &runs {
        outside[b..b + len].fill(false);
        touched[n..n + len].fill(false);
    }
    let bytes = |d: &[u8], s: &Sfnt, keep: &[bool]| (0..s.glyphs).filter(|&i| keep[i]).map(|i| glyph_of(d, s, i).map_or(0, <[u8]>::len) as u64).sum::<u64>();
    let t_base = transform_subset(base, &sb, base_run, &outside)?;
    let t_new = transform_subset(new, &sn, new_flags >> 2, &touched)?;
    let mut out = vec![FONT_BYTE];
    write_varint(&mut out, new.len() as u64);
    write_varint(&mut out, (V2_MODE + base_run - 2) as u64);
    write_varint(&mut out, sn.glyphs as u64);
    write_varint(&mut out, runs.len() as u64);
    let mut end = 0;
    for &(n, b, len) in &runs {
        write_varint(&mut out, (n - end) as u64);
        let offset = b as i64 - n as i64;
        write_varint(&mut out, ((offset << 1) ^ (offset >> 63)) as u64);
        write_varint(&mut out, len as u64);
        end = n + len;
    }
    let [per_base, per_new, per_byte] = TRANSFORM_WORK;
    let transforms = (per_base * bytes(base, &sb, &outside) + per_new * bytes(new, &sn, &touched) + per_byte * new.len() as u64) / 10;
    // Kept only where the reduced form and the runs give the font back, as the transform is
    // checked (the inner delta is the inner codec's).
    let copied: usize = runs.iter().map(|r| r.2).sum();
    if rebuild(&t_new, new.len(), Some((base, &sb, &runs, sn.glyphs - copied)), inner.thread_count()).ok()? != new {
        return None;
    }
    out.extend_from_slice(&crate::encode_one(&t_base, &t_new, inner.outer_work(transforms)));
    Some(out)
}

/// Rebuilds the new font of a v2 font delta (FORMAT.md, font layer v2): `data` after the mode
/// (the glyph map, then the inner delta), the base's repeat threshold `base_run`.
#[allow(clippy::disallowed_methods)] // at most 65,535 glyphs
fn decode_v2(base: &[u8], data: &[u8], (len, base_run): (usize, usize), spare: &mut crate::codec::Spare, hold: &crate::sync::Hold<'_>, threads: usize) -> Result<Vec<u8>, Error> {
    let sb = sfnt(base).ok_or(Error::Corrupt)?;
    let map = GlyphMap::read(data, sb.glyphs)?;
    let (glyphs, runs) = (map.glyphs, &map.runs);
    let mut outside = vec![true; sb.glyphs];
    let mut copied = 0;
    for &(_, b, run) in runs {
        outside[b..b + run].fill(false);
        copied += run;
    }
    let t_base = transform_subset(base, &sb, base_run, &outside).ok_or(Error::Corrupt)?;
    crate::layers::check_inner(crate::layers::Kind::Font, &data[map.len..])?;
    let keep = hold.keeper();
    let t = crate::decode_one_with(&t_base, &data[map.len..], keep.lim(transformed_limit(len)), spare)?;
    drop(t_base);
    let font = rebuild(&t, len, Some((base, &sb, runs, glyphs - copied)), threads)?;
    if font.len() != len {
        return Err(Error::Corrupt);
    }
    Ok(font)
}


/// The transforms' decoding work in tenths of a cycle: per byte of the base's glyph data
/// transformed again, per byte of the new font's rebuilt, and per byte of the font. Fitted with
/// the binary contexts' decoding costs to one-thread decoding cycles of 130 font-layer deltas
/// among 805 deltas of every binary kind (LOG 2026-11-07 "layers in the decode model"): font-layer
/// deltas predicted/measured 0.51 -> 0.80 in the median, mean |log| error 1.40 -> 0.29 out of fold.
const TRANSFORM_WORK: [u64; 3] = [211, 47, 12];

/// Modelled decoding time (nanoseconds, as [`crate::delta_work`]) of `delta`, a font delta of
/// `new` against `base`: its inner delta's, and the transforms' of both fonts' glyph data
/// (`GLYF_WORK`).
pub(crate) fn delta_work(base: &[u8], new: &[u8], delta: &[u8]) -> u64 {
    let Ok((_, mode, mut inner)) = header(delta, None) else {
        return u64::MAX;
    };
    let glyf = |d: &[u8]| sfnt(d).map_or(0, |s| s.glyf.1) as u64;
    // A v2 delta transforms only what its runs do not copy: the glyph data of both fonts less
    // the runs' (as in the new font), copied at no modelled cost.
    let mut copied = 0u64;
    if mode >= V2_MODE {
        let (Some(sb), Some(sn)) = (sfnt(base), sfnt(new)) else {
            return u64::MAX;
        };
        let Ok(map) = GlyphMap::read(inner, sb.glyphs) else {
            return u64::MAX;
        };
        for &(n, _, run) in &map.runs {
            copied += (n..n + run).map(|i| glyph_of(new, &sn, i).map_or(0, <[u8]>::len) as u64).sum::<u64>();
        }
        inner = &inner[map.len..];
    }
    let transformed = (glyf(base) + glyf(new)).saturating_sub(2 * copied);
    crate::delta_work(inner, base.len(), new.len()) + crate::tune::get("GLYFWORK", GLYF_WORK as usize) as u64 * transformed / 1000
}

/// A v2 delta's glyph map (FORMAT.md, font layer v2): the new font's glyph count, its runs
/// (new start, base start, length) and the map's length in bytes.
struct GlyphMap {
    glyphs: usize,
    runs: Vec<(usize, usize, usize)>,
    len: usize,
}

impl GlyphMap {
    /// Reads the map at the start of `data` against a base of `base_glyphs` glyphs: runs in order
    /// and apart (gaps from the last one's end), at least a glyph each, inside both fonts.
    #[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
    #[allow(clippy::disallowed_methods)] // within its room: `count`, at most the glyphs (checked first)
    fn read(data: &[u8], base_glyphs: usize) -> Result<Self, Error> {
        let mut r = Reader::new(data);
        let glyphs = r.varint()?;
        let count = r.varint()?;
        // At least one run: a delta copying no glyph is a v1 delta (FORMAT.md, font layer v2).
        if glyphs > usize::from(u16::MAX) || count == 0 || count > glyphs {
            return Err(Error::Corrupt);
        }
        let (mut runs, mut end, mut last_z) = (Vec::with_capacity(count), 0usize, None);
        for _ in 0..count {
            let gap = r.varint()?;
            let n = end.checked_add(gap).ok_or(Error::Corrupt)?;
            let z = r.varint()? as u64;
            // A run that goes on from the one before (no gap, the same offset) is part of it.
            if gap == 0 && last_z == Some(z) {
                return Err(Error::Corrupt);
            }
            last_z = Some(z);
            let b = usize::try_from(n as i128 + (i128::from(z >> 1) ^ -i128::from(z & 1))).map_err(|_| Error::Corrupt)?;
            let run = r.varint()?;
            let next = n.checked_add(run).ok_or(Error::Corrupt)?;
            if run == 0 || next > glyphs || b.checked_add(run).is_none_or(|e| e > base_glyphs) {
                return Err(Error::Corrupt);
            }
            runs.push((n, b, run));
            end = next;
        }
        Ok(Self { glyphs, runs, len: r.at })
    }
}

/// Nanoseconds the decoder's transforms take per 1000 bytes of `glyf` data (base and new), for
/// the decode-time cap: light edits of 31 fonts (everyday2 tuning pairs at level 3, the layer's
/// delta against the plain one, cycles:u at 4.4 GHz) took 4.7-33 cycles a byte more, a median
/// 20. Over the 49 tuning pairs that took the layer, 1,500-2,500 made the same choices (26
/// kept, worst 1.64x the plain delta's decode, none refused that decoded faster); 1,000 kept
/// 6.2x slower ones, 4,500 refused four that decoded faster. Research: `NDT_GLYFWORK`.
const GLYF_WORK: u64 = 2_500;

/// The flags a transformed form `t` was written with.
fn flags_of(t: &[u8]) -> Option<usize> {
    let mut r = Reader::new(t);
    for _ in 0..6 {
        r.varint().ok()?;
    }
    r.varint().ok()
}

/// The repeat threshold a transformed form `t` was written with.
fn min_run_of(t: &[u8]) -> Option<usize> {
    let mut r = Reader::new(t);
    for _ in 0..6 {
        r.varint().ok()?;
    }
    Some(r.varint().ok()? >> 2)
}

/// Splits a font delta: the new data's length, the base's varint (whether it is transformed,
/// and with which repeat threshold), the inner delta.
/// The new length, the base varint and the rest of a font delta's header: each field checked as
/// it is read, the length against the caller's `limit` (if one) before the base varint
/// (FORMAT.md, Errors: limits).
fn header(delta: &[u8], limit: Option<usize>) -> Result<(usize, usize, &[u8]), Error> {
    let mut r = Reader::new(delta.get(1..).ok_or(Error::Truncated)?);
    let len = r.raw()?;
    if limit.is_some_and(|limit| u64::try_from(limit).is_ok_and(|limit| len > limit)) {
        return Err(Error::TooLarge);
    }
    // Checked as read, so that a value kept for later versions is that on any target.
    let base = r.raw()?;
    if base == 1 || base > V2_MODE as u64 + 1 {
        return Err(Error::UnsupportedVersion);
    }
    trace!("font base", base);
    // Past the address space (32-bit targets): too large here.
    let len = usize::try_from(len).map_err(|_| Error::TooLarge)?;
    Ok((len, base as usize, &r.data[r.at..]))
}

/// The length of the data a font delta rebuilds.
pub(crate) fn decoded_len(delta: &[u8]) -> Result<usize, Error> {
    crate::layers::check_inner(crate::layers::Kind::Font, inner(delta)?)?;
    Ok(header(delta, None)?.0)
}

/// The inner delta of a font delta (after version 2's glyph map, read without the base: the
/// map's length is its syntax's).
pub(crate) fn inner(delta: &[u8]) -> Result<&[u8], Error> {
    let (_, base, inner) = header(delta, None)?;
    if base < V2_MODE {
        return Ok(inner);
    }
    // Fonts hold at most 65,535 glyphs (the decoder holds the map to the base's count).
    Ok(&inner[GlyphMap::read(inner, usize::from(u16::MAX))?.len..])
}

/// Rebuilds the new data of a font delta, at most `limit` bytes.
pub(crate) fn decode(base: &[u8], delta: &[u8], lim: crate::Lim<'_>, spare: &mut crate::codec::Spare) -> Result<Vec<u8>, Error> {
    // The caller's limit, if one is set ("any size" is `usize::MAX`: a length past the address
    // space is too large after the header, so a reserved base value reads alike on every target).
    let (len, base_run, inner) = header(delta, (lim.out != usize::MAX).then_some(lim.out))?;
    lim.output(len)?;
    // A base this target does not transform ([`font_held`]): too large here.
    if base_run != 0 && !font_held(base.len()) {
        return Err(Error::TooLarge);
    }
    // The transformed base, and the transformed new font (charged as it is decoded). With a
    // memory limit the glyphs are rebuilt on one thread, each piece's not held apart first.
    let hold = lim.hold(if base_run == 0 || !lim.limited() { 0 } else { transform_memory(base) })?;
    let threads = if lim.limited() { 1 } else { crate::decode_cores() };
    if base_run >= V2_MODE {
        return decode_v2(base, inner, (len, base_run - V2_MODE + 2), spare, &hold, threads);
    }
    #[cfg(ndelta_knobs)]
    let base_original = base;
    // The transformed base is let go before the font is rebuilt: one copy of the font less at
    // the decode's peak.
    let (t, t_base_len) = {
        let t_base;
        let base = if base_run == 0 {
            base
        } else {
            // Within the encoder's cap, with a memory limit or without: a base transforming past it
            // has no transformed form (a degenerate font's took 600 times its bytes; council round
            // 16, Neon H2).
            t_base = transform_with(base, Some(base_run), threads, transformed_limit(base.len())).ok_or(Error::Corrupt)?;
            &t_base[..]
        };
        crate::layers::check_inner(crate::layers::Kind::Font, inner)?;
        let keep = hold.keeper().base_kept(base_run == 0);
        (crate::decode_one_with(base, inner, keep.lim(transformed_limit(len)), spare)?, base.len())
    };
    #[cfg(not(ndelta_knobs))]
    let _ = t_base_len;
    // The declared length is the font's, as in version 2 (not only a bound on it).
    let font = rebuild(&t, len, None, threads).and_then(|font| if font.len() == len { Ok(font) } else { Err(Error::Corrupt) });
    #[cfg(ndelta_knobs)]
    {
        let glyf = |d: &[u8]| sfnt(d).map_or((0, 0), |s| (s.glyf.1 as u64, s.glyphs as u64));
        let (bglyf, bglyphs) = if base_run == 0 { (0, 0) } else { glyf(base_original) };
        let (nglyf, nglyphs) = font.as_deref().map_or((0, 0), glyf);
        crate::tune::work::add(
            "font",
            &[
                ("decodes", 1),
                ("base", if base_run == 0 { 0 } else { base_original.len() as u64 }),
                ("bglyf", bglyf),
                ("bglyphs", bglyphs),
                ("tbase", t_base_len as u64),
                ("tnew", t.len() as u64),
                ("out", len as u64),
                ("nglyf", nglyf),
                ("nglyphs", nglyphs),
            ],
        );
    }
    font
}

/// Whether a font of `len` bytes transforms on this target: on 32-bit ones up to `isize::MAX / 8`
/// (256 MiB) only, where its streams (the triplets within [`transformed_limit`], the others a few
/// bytes a byte of the glyphs), as they grow by doubling, and its transformed form are within what
/// a `Vec` holds (the triplets of a 550 MiB font doubled past 1 GiB and panicked; council round
/// 16, Neon H2). 64-bit targets transform any.
const fn font_held(len: usize) -> bool {
    usize::BITS > 32 || len <= isize::MAX as usize / 8
}

/// The most a font of `len` bytes may take transformed: a little more than the font for real
/// ones (triplets, counts), but repeated flags and zero coordinates of a degenerate one cost
/// a byte a point there; the encoder codes such a font as it is.
fn transformed_limit(len: usize) -> usize {
    len.saturating_mul(2).saturating_add(1 << 16)
}

/// The most memory transforming the base font `base` takes ([`transform_memory_of`]).
fn transform_memory(base: &[u8]) -> usize {
    sfnt(base).map_or(base.len(), |s| transform_memory_of(base.len(), (s.glyf.1, s.loca.1), s.glyphs, point_bytes(base, &s)))
}

/// The most memory transforming a font of `len` bytes takes, its tables `glyf` and `loca` that
/// long, of `glyphs` glyphs whose points take `points` bytes more in streams ([`point_bytes`]):
/// its streams `S` (`glyf`, those bytes, `loca` where it does not follow from the glyphs, and 11
/// bytes a glyph of kinds, counts and lengths) three times as they grow, the form (the font
/// with `S` for its two tables), the glyphs' lengths and an outline's tables (2 MiB).
const fn transform_memory_of(len: usize, (glyf, loca): (usize, usize), glyphs: usize, points: usize) -> usize {
    let streams = points.saturating_add(glyf).saturating_add(loca).saturating_add(glyphs.saturating_mul(11));
    streams.saturating_mul(3).saturating_add(len).saturating_add(glyphs.saturating_mul(8)).saturating_add(2 << 20)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::cast_possible_truncation)]
mod tests {
    /// A transformed form (FORMAT.md, font layer): the header's varints, the font without its two
    /// tables, the 13 streams with their lengths.
    fn form(len: usize, glyf: (usize, usize), loca: (usize, usize), glyphs: usize, rest: &[u8], streams: [&[u8]; 13]) -> Vec<u8> {
        let mut t = Vec::new();
        // Short offsets, `loca` rebuilt, repeat threshold 2.
        for v in [len, glyf.0, glyf.1, loca.0, loca.1, glyphs, 2 | 2 << 2] {
            write_varint(&mut t, v as u64);
        }
        t.extend_from_slice(rest);
        for s in streams {
            write_varint(&mut t, s.len() as u64);
        }
        for s in streams {
            t.extend_from_slice(s);
        }
        t
    }

    /// `glyf` and `loca` overlap where their byte ranges share a byte or an empty one lies strictly
    /// inside the other (`a < b + n && b < a + m`): such a font is not transformed (clean-room
    /// round 2, the one accepted difference: a decoder must refuse the form that would place it,
    /// below). At the other table's start or end an empty one does not overlap.
    #[test]
    fn an_empty_glyf_inside_loca_overlaps_it() {
        // No glyphs: an empty `glyf`, a `loca` of one short offset at 116 (after `head`).
        let mut d = font(&[], false);
        assert_eq!(sfnt(&d).map(|s| s.loca), Some((116, 2)));
        for (at, taken) in [(115, true), (116, true), (117, false), (118, true)] {
            d[20..24].copy_from_slice(&(at as u32).to_be_bytes());
            assert_eq!(sfnt(&d).is_some(), taken, "glyf at {at}");
        }
    }

    /// The decoder puts the two tables back by offset, `glyf` first where the offsets are equal,
    /// and refuses a table starting before the one put back before it ends: an empty `glyf` inside
    /// `loca` (which no encoder writes, above) is corrupt, one at its start or end is not.
    #[test]
    fn tables_go_back_by_offset() {
        let rest: Vec<u8> = (1..=10).collect();
        let none: [&[u8]; 13] = [&[]; 13];
        let mut want = rest[..8].to_vec();
        want.extend_from_slice(&[0, 0]);
        want.extend_from_slice(&rest[8..]);
        for (glyf_at, ok) in [(8, true), (9, false), (10, true)] {
            let t = form(12, (glyf_at, 0), (8, 2), 0, &rest, none);
            assert_eq!(untransform(&t, 12).ok(), ok.then(|| want.clone()), "glyf at {glyf_at}");
        }
    }

    /// Short offsets are halves of even offsets: a rebuilt `loca` whose glyph ends at an odd offset
    /// is corrupt in version 1 as in version 2 (before, version 1 wrote the offset halved and
    /// rounded down: a font that is not the one encoded, since no encoder rebuilds such a `loca`).
    #[test]
    fn odd_short_offsets_are_corrupt() {
        let rest = [7u8; 8];
        for (glyph, ok) in [(&[1u8, 2, 3][..], false), (&[1, 2, 3, 4][..], true)] {
            let n = glyph.len();
            let mut raw = vec![n as u8];
            raw.extend_from_slice(glyph);
            let mut streams: [&[u8]; 13] = [&[]; 13];
            streams[0] = &[4];
            streams[10] = &raw;
            let t = form(8 + n + 4, (8, n), (8 + n, 4), 1, &rest, streams);
            let font = untransform(&t, 64);
            assert_eq!(font.is_ok(), ok, "{n}-byte glyph: {font:?}");
            if ok {
                assert_eq!(font.unwrap()[8 + n..], [0, 0, 0, n as u8 / 2]);
            }
        }
    }

    /// A transformed form is data the inner delta rebuilt: a varint it cuts short is corrupt, as
    /// any other fault of it (before: truncated, which names a delta cut short).
    #[test]
    fn forms_cut_inside_a_varint_are_corrupt() {
        let rest: Vec<u8> = (1..=10).collect();
        let t = form(12, (8, 0), (8, 2), 0, &rest, [&[]; 13]);
        assert!(untransform(&t, 12).is_ok());
        for cut in [&[0x80u8][..], &t[..2], &[12, 0x80]] {
            assert_eq!(untransform(cut, 12), Err(Error::Corrupt), "{cut:02x?}");
        }
    }

    /// The forward transform, which a decoder runs on the base, keeps a glyph of more than 65,535
    /// points raw, as the rebuild takes at most that many (FORMAT.md, Glyphs of a font): one
    /// contour of 65,536 points (last end point 65,535) is raw, one of 65,535 simple, and a zero
    /// delta takes a set sign bit (class 1 for dx = dy = 0).
    #[test]
    fn base_outlines_of_65536_points_are_raw() {
        let glyph = |points: usize| {
            let last = u16::try_from(points - 1).unwrap().to_be_bytes();
            let mut g = vec![0, 1, 0, 0, 0, 0, 0, 0, 0, 0, last[0], last[1], 0, 0];
            // Points on the curve, both deltas 0 ("same"), as repeated flags (runs of 256).
            let mut left = points;
            while left > 0 {
                let run = left.min(256);
                g.extend_from_slice(&if run > 1 { vec![0x39, u8::try_from(run - 1).unwrap()] } else { vec![0x31] });
                left -= run;
            }
            g
        };
        for (points, kind) in [(65_536, 4), (65_535, 1)] {
            let d = font(&[glyph(points)], false);
            let s = sfnt(&d).unwrap();
            let (st, _) = streams(&d, &s, 2, s.glyphs, 1).unwrap();
            assert_eq!(st.kinds, [kind], "{points} points");
            if kind == 1 {
                assert_eq!(st.points, [253, 0xff, 0xff]);
                assert!(st.flags.len() == points && st.flags.iter().all(|&f| f == 1), "class 1, on the curve");
            }
        }
    }

    /// The base varint's retired value 1 and the values above version 2's are refused as an
    /// unsupported version.
    #[test]
    fn retired_and_later_base_values_are_unsupported() {
        for (base, ok) in [(0, true), (1, false), (2, true), (3, true), (4, true), (5, true), (6, false), (200, false)] {
            let mut delta = vec![FONT_BYTE, 10];
            write_varint(&mut delta, base);
            let header = header(&delta, None);
            assert_eq!(header.is_ok(), ok, "{base}");
            if !ok {
                assert_eq!(header, Err(Error::UnsupportedVersion), "{base}");
            }
        }
    }

    use super::*;

    /// Declared lengths a font cannot have are refused before anything is reserved (with no
    /// output limit, a corrupt transform could ask for any size).
    #[test]
    #[cfg_attr(miri, ignore = "reserves a petabyte, which fails as TooLarge; Miri stops at an allocation that large instead of failing it")]
    fn impossible_tables_are_refused() {
        for (glyf_len, loca_len, glyphs) in [(1u64 << 50, 8u64, 1u64), (100, 8, 70_000), (100, 1 << 40, 10)] {
            let mut t = Vec::new();
            for v in [glyf_len + loca_len, 0, glyf_len, 0, loca_len, glyphs, 2 << 2] {
                write_varint(&mut t, v);
            }
            // The thirteen streams' sizes, all empty: the glyphs are rebuilt, and fail.
            t.extend_from_slice(&[0; 13]);
            assert!(untransform(&t, usize::MAX).is_err());
        }
    }

    /// A deterministic generator.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// A simple glyph compiled as a TrueType compiler would (runs from `min_run`).
    fn simple_glyph(r: &mut Rng, min_run: usize, overlap: bool) -> Vec<u8> {
        let contours = 1 + r.below(4) as usize;
        let mut sizes = Vec::new();
        for _ in 0..contours {
            sizes.push(1 + r.below(30) as usize);
        }
        let n: usize = sizes.iter().sum();
        let mut o = Outline { contours: sizes.clone(), instructions: (0, 0), on: Vec::new(), dx: Vec::new(), dy: Vec::new(), overlap, flags: (0, 0), end: 0, bounds: [0; 4], computed: Vec::new() };
        for _ in 0..n {
            o.on.push(r.below(3) != 0);
            // Every size class: 0, short, medium, long.
            let mut v = || match r.below(5) {
                0 => 0,
                1 => r.below(255) as i32 - 127,
                2 => r.below(1500) as i32 - 750,
                3 => r.below(9000) as i32 - 4500,
                _ => 5,
            };
            let (x, y) = (v(), v());
            o.dx.push(x);
            o.dy.push(y);
        }
        let b = bounds(&o.dx, &o.dy);
        let mut g = Vec::new();
        g.extend_from_slice(&(contours as i16).to_be_bytes());
        for v in b {
            g.extend_from_slice(&(v as i16).to_be_bytes());
        }
        let mut end = 0usize;
        for s in sizes {
            end += s;
            g.extend_from_slice(&((end - 1) as u16).to_be_bytes());
        }
        let il = r.below(6) as usize;
        g.extend_from_slice(&(il as u16).to_be_bytes());
        g.extend((0..il).map(|k| k as u8 * 7));
        encode_points(&o, min_run, &mut g, &mut Vec::new());
        g
    }

    fn composite_glyph() -> Vec<u8> {
        let mut g = vec![0xFF, 0xFF, 0, 1, 0, 2, 0, 3, 0, 4];
        // Two components: words as arguments, a scale, then one with instructions.
        g.extend_from_slice(&[0x00, 0x29, 0, 5, 0, 10, 0, 20, 0x40, 0]);
        g.extend_from_slice(&[0x01, 0x00, 0, 6, 3, 4]);
        g.extend_from_slice(&[0, 2, 0xB0, 0x01]);
        g
    }

    /// An sfnt with `head`, `loca` and `glyf` (short or long offsets), its glyphs padded to
    /// even lengths.
    fn font(glyphs: &[Vec<u8>], long: bool) -> Vec<u8> {
        let mut glyf = Vec::new();
        let mut offsets = vec![0usize];
        for g in glyphs {
            glyf.extend_from_slice(g);
            if glyf.len() % 2 == 1 {
                glyf.push(0);
            }
            offsets.push(glyf.len());
        }
        let mut loca = Vec::new();
        for o in offsets {
            if long {
                loca.extend_from_slice(&(o as u32).to_be_bytes());
            } else {
                loca.extend_from_slice(&((o / 2) as u16).to_be_bytes());
            }
        }
        let mut head = vec![0u8; 54];
        head[51] = u8::from(long);
        let tables: [(&[u8; 4], &Vec<u8>); 3] = [(b"glyf", &glyf), (b"head", &head), (b"loca", &loca)];
        let mut out = vec![0, 1, 0, 0, 0, 3, 0, 32, 0, 1, 0, 16];
        let mut at = 12 + 16 * tables.len();
        for (tag, t) in tables {
            out.extend_from_slice(&tag[..]);
            out.extend_from_slice(&[0; 4]);
            out.extend_from_slice(&(at as u32).to_be_bytes());
            out.extend_from_slice(&(t.len() as u32).to_be_bytes());
            at += t.len().next_multiple_of(4);
        }
        for (_, t) in tables {
            out.extend_from_slice(t);
            out.resize(out.len().next_multiple_of(4), 0);
        }
        out
    }

    fn glyphs(seed: u64, n: usize, min_run: usize) -> Vec<Vec<u8>> {
        let mut r = Rng(seed);
        (0..n)
            .map(|k| match k % 17 {
                0 => Vec::new(),
                5 => composite_glyph(),
                // A glyph no compiler writes so: kept raw.
                9 => {
                    let mut g = simple_glyph(&mut r, min_run, false);
                    let flags_at = 10 + 2 * usize::from(g[1]);
                    let il = usize::from(u16::from_be_bytes([g[flags_at], g[flags_at + 1]]));
                    g[flags_at + 2 + il] |= 0x80;
                    g
                }
                12 => simple_glyph(&mut r, min_run, true),
                _ => simple_glyph(&mut r, min_run, false),
            })
            .collect()
    }

    #[test]
    fn canonical_points_are_the_ones_encode_points_gives_back() {
        let mut r = Rng(0x9E37_79B9_7F4A_7C15);
        let (mut o, mut scratch, mut seen) = (Outline::new(), Vec::new(), [0usize; 2]);
        for k in 0..20_000 {
            // Runs folded from 1 to 4 (2 and 3 are compilers'), some glyphs then damaged.
            let mut g = simple_glyph(&mut r, 1 + k % 4, k % 7 == 0);
            if k % 3 == 0 {
                let at = 10 + r.below((g.len() - 10) as u64) as usize;
                g[at] ^= 1 << r.below(8);
            }
            let n = i16::from_be_bytes([g[0], g[1]]);
            if n <= 0 || o.parse(&g, n as usize, &mut scratch).is_none() {
                continue;
            }
            assert_eq!(o.bounds, bounds(&o.dx, &o.dy));
            for min_run in [2, 3] {
                let mut again = Vec::new();
                encode_points(&o, min_run, &mut again, &mut scratch);
                let same = again[..] == g[o.flags.0..o.end];
                assert_eq!(o.canonical(&g, min_run), same, "glyph {k}, runs from {min_run}");
                seen[usize::from(same)] += 1;
            }
        }
        assert!(seen.iter().all(|&n| n > 1000), "{seen:?}");
    }

    /// `fold_flags` (in place, eight runs of one copied at a time) writes what the plain run
    /// loop writes: random flags with runs of 1-300 and stretches without any.
    #[test]
    fn flags_are_written_as_the_run_loop_writes_them() {
        fn reference(flags: &[u8], min_run: usize, out: &mut Vec<u8>) {
            let mut k = 0;
            while k < flags.len() {
                let mut run = 1;
                while k + run < flags.len() && flags[k + run] == flags[k] && run < 256 {
                    run += 1;
                }
                if run >= min_run {
                    out.extend_from_slice(&[flags[k] | 8, (run - 1) as u8]);
                    k += run;
                } else {
                    out.push(flags[k]);
                    k += 1;
                }
            }
        }
        let mut seed = 0x2545_f491_u32;
        let mut next = |m: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed % m
        };
        for case in 0..3000 {
            let mut flags = Vec::new();
            while flags.len() < 1 + case % 700 {
                let f = [0x01, 0x37, 0x11, 0x21, 0x31, 0x00, 0x36][next(7) as usize];
                let run = [1, 1, 1, 2, 3, 4, 9, 255, 256, 257, 300][next(11) as usize];
                flags.extend(core::iter::repeat_n(f, run));
            }
            for min_run in [2, 3] {
                let (mut a, mut b) = (flags.clone(), Vec::new());
                let folded = fold_flags(&mut a, min_run);
                a.truncate(folded);
                reference(&flags, min_run, &mut b);
                assert_eq!(a, b, "case {case}, runs from {min_run}");
            }
        }
    }

    #[test]
    fn fonts_come_back_byte_for_byte() {
        for (seed, long, min_run) in [(1, false, 3), (2, true, 3), (3, false, 2), (4, true, 2)] {
            let f = font(&glyphs(seed, 400, min_run), long);
            let t = transform(&f).expect("a transformable font");
            assert_eq!(untransform(&t, f.len()).unwrap(), f);
            assert_eq!(transform_unchecked(&f).unwrap(), t);
        }
    }

    #[test]
    fn font_deltas_are_smaller_and_round_trip() {
        let mut g = glyphs(7, 600, 3);
        let base = font(&g, false);
        // New glyphs in the middle and one changed: every offset after them moves.
        let mut more = glyphs(8, 40, 3);
        g.splice(300..300, more.drain(..));
        g[100] = glyphs(9, 2, 3).pop().unwrap();
        let new = font(&g, false);
        // Level 3 keeps the plain delta where the transforms would slow decoding more than the
        // cap allows (`Config::capped`); level 5 takes the layer wherever smaller.
        let third = crate::encode_one(&base, &new, crate::Options::level(3));
        assert_eq!(crate::decode(&base, &third).unwrap(), new);
        let delta = crate::encode_one(&base, &new, crate::Options::level(5));
        assert_eq!(delta[0], FONT_BYTE);
        let plain = crate::encode_one(&base, &new, crate::Options::level(5).fonts(false));
        assert!(delta.len() < plain.len(), "{} vs {}", delta.len(), plain.len());
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
        assert_eq!(crate::decoded_len(base.len(), &delta).unwrap(), new.len());
        // A base that is not a font.
        let other = crate::encode_one(b"not a font at all", &new, crate::Options::level(3));
        assert_eq!(crate::decode(b"not a font at all", &other).unwrap(), new);
        for i in (1..delta.len()).step_by(13) {
            let mut bad = delta.clone();
            bad[i] ^= 0x5a;
            let _ = crate::decode(&base, &bad);
            assert!(crate::decode(&base, &delta[..i]).is_err(), "truncated at {i}");
        }
    }

    /// A version 1 delta's declared length is the rebuilt font's: a larger one, which only
    /// bounded the font before (any decoded the same), is corrupt (review 5, row 5).
    #[test]
    fn v1_declared_length_is_the_fonts() {
        let mut g = glyphs(7, 600, 3);
        let base = font(&g, false);
        let mut more = glyphs(8, 40, 3);
        g.splice(300..300, more.drain(..));
        g[100] = glyphs(9, 2, 3).pop().unwrap();
        let new = font(&g, false);
        let delta = crate::encode_one(&base, &new, crate::Options::level(5));
        let (len, base_run, inner) = header(&delta, None).unwrap();
        assert!(base_run < V2_MODE && len == new.len(), "a version 1 delta of the font");
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
        for declared in [len + 1, len + 1000] {
            let mut other = vec![FONT_BYTE];
            write_varint(&mut other, declared as u64);
            write_varint(&mut other, base_run as u64);
            other.extend_from_slice(inner);
            assert_eq!(crate::decode(&base, &other), Err(Error::Corrupt), "{declared}");
        }
    }

    /// Golden deltas of the font layer (see tests/golden.rs): stored, decoded, written again.
    #[test]
    fn stored_font_deltas_decode_and_are_written_again() {
        if std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml.orig").exists() {
            return;
        }
        let mut g = glyphs(17, 300, 3);
        let base = font(&g, false);
        let mut more = glyphs(18, 20, 3);
        g.splice(150..150, more.drain(..));
        let new = font(&g, false);
        for level in [3, 5] {
            let delta = crate::encode_one(&base, &new, crate::Options::level(level).threads(1));
            let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!("tests/data/golden/font-{level}.delta"));
            assert_eq!(delta[0], FONT_BYTE);
            if std::env::var_os("NDELTA_BLESS").is_some() {
                std::fs::write(&path, &delta).unwrap();
            }
            let stored = std::fs::read(&path).unwrap();
            assert_eq!(stored[0], FONT_BYTE);
            assert!(stored == delta, "font level {level}: the encoder now writes other bytes (if intended: NDELTA_BLESS=1)");
            assert_eq!(crate::decode(&base, &stored).unwrap(), new);
        }
    }

    /// A degenerate font (thousands of points that do not move, a byte of flags per 128) that
    /// transforms to more than its decoder accepts is coded as it is, and decodes.
    #[test]
    fn fonts_transforming_too_large_are_coded_as_they_are() {
        let glyph = |n: usize, il: usize| {
            let o = Outline { contours: vec![n], instructions: (0, 0), on: vec![true; n], dx: vec![0; n], dy: vec![0; n], overlap: false, flags: (0, 0), end: 0, bounds: [0; 4], computed: Vec::new() };
            let mut g = Vec::new();
            g.extend_from_slice(&1i16.to_be_bytes());
            g.extend_from_slice(&[0; 8]);
            g.extend_from_slice(&((n - 1) as u16).to_be_bytes());
            g.extend_from_slice(&(il as u16).to_be_bytes());
            g.extend((0..il).map(|k| k as u8));
            encode_points(&o, 3, &mut g, &mut Vec::new());
            g
        };
        let base = font(&(0..60).map(|k| glyph(20_000 + k, 0)).collect::<Vec<_>>(), true);
        let new = font(&(0..60).map(|k| glyph(20_000 + k, k % 3)).collect::<Vec<_>>(), true);
        let t = transform(&new).expect("a transformable font");
        assert!(t.len() > transformed_limit(new.len()), "{} of {}", t.len(), new.len());
        let delta = crate::encode_one(&base, &new, crate::Options::level(3));
        assert_eq!(crate::decode(&base, &delta).ok(), Some(new));
    }

    /// Fonts of several pieces ([`STREAM_PIECE`], [`GLYPH_PIECE`]) come back, and damage
    /// within any piece fails cleanly.
    #[test]
    fn large_fonts_in_pieces() {
        let f = font(&glyphs(21, 5000, 3), true);
        let t = transform(&f).expect("a transformable font");
        assert_eq!(untransform(&t, f.len()).unwrap(), f);
        assert_eq!(transform_unchecked(&f).unwrap(), t);
        for i in (0..t.len()).step_by(t.len() / 97) {
            let mut bad = t.clone();
            bad[i] ^= 0x41;
            if let Ok(back) = untransform(&bad, f.len() * 2) {
                assert_ne!(back, f);
            }
            let _ = untransform(&t[..i], f.len());
        }
    }

    /// The font layer as asked, whatever the level: at level 2 with `fonts(true)`, never with
    /// `fonts(false)`.
    #[test]
    fn font_switch_wins_over_the_level() {
        let (base, new) = light_edit();
        let layered = |options: crate::Options| {
            let delta = crate::encode_one(&base, &new, options.threads(1));
            assert_eq!(crate::decode(&base, &delta).unwrap(), new);
            delta[0] == FONT_BYTE
        };
        assert!(!layered(crate::Options::level(2)));
        assert!(layered(crate::Options::level(2).fonts(true)));
        assert!(layered(crate::Options::level(3)));
        assert!(!layered(crate::Options::level(3).fonts(false)));
    }

    /// A light edit of a large font: a few glyphs changed, the rest copied whole.
    fn light_edit() -> (Vec<u8>, Vec<u8>) {
        let mut g = glyphs(31, 1000, 3);
        let base = font(&g, true);
        for (k, i) in [200, 500, 501, 900].into_iter().enumerate() {
            g[i] = glyphs(40 + k as u64, 1, 3).pop().unwrap();
        }
        (base, font(&g, true))
    }

    /// The v2 form's parts: everything up to the map (font byte, length, mode), the map, the
    /// inner delta.
    fn v2_parts(delta: &[u8]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let mut r = Reader::new(&delta[1..]);
        r.varint().unwrap();
        assert!(r.varint().unwrap() >= V2_MODE, "a v2 delta");
        let head = 1 + r.at;
        let map = GlyphMap::read(&delta[head..], usize::from(u16::MAX)).unwrap();
        (delta[..head].to_vec(), delta[head..head + map.len].to_vec(), delta[head + map.len..].to_vec())
    }

    /// A run's base glyph past 63 bits is corrupt, not an overflow (review 2, finding 16: it
    /// panicked in debug builds).
    #[test]
    fn glyph_map_base_past_63_bits_is_corrupt() {
        let mut m = Vec::new();
        for v in [10, 1, 1, u64::MAX - 1, 1] {
            write_varint(&mut m, v);
        }
        assert!(matches!(GlyphMap::read(&m, 1000), Err(Error::Corrupt)));
    }

    fn map_bytes(glyphs: usize, runs: &[(usize, i64, usize)]) -> Vec<u8> {
        let mut m = Vec::new();
        write_varint(&mut m, glyphs as u64);
        write_varint(&mut m, runs.len() as u64);
        for &(gap, offset, len) in runs {
            write_varint(&mut m, gap as u64);
            write_varint(&mut m, ((offset << 1) ^ (offset >> 63)) as u64);
            write_varint(&mut m, len as u64);
        }
        m
    }

    /// A light edit is coded in the v2 form (glyph runs copied, only touched glyphs transformed),
    /// smaller than the plain delta, and comes back; damage fails cleanly.
    #[test]
    fn v2_deltas_copy_glyph_runs_and_round_trip() {
        let (base, new) = light_edit();
        for level in [3, 4, 6] {
            let delta = crate::encode_one(&base, &new, crate::Options::level(level).threads(1));
            let (_, map, _) = v2_parts(&delta);
            let m = GlyphMap::read(&map, 1000).unwrap();
            // Changed glyphs may equal other base glyphs: those are copied too.
            assert!(m.glyphs == 1000 && m.runs.iter().map(|r| r.2).sum::<usize>() >= 996, "level {level}");
            assert_eq!(crate::decode(&base, &delta).unwrap(), new);
            assert_eq!(crate::decoded_len(base.len(), &delta).unwrap(), new.len());
            let plain = crate::encode_one(&base, &new, crate::Options::level(level).fonts(false));
            assert!(delta.len() < plain.len(), "level {level}: {} vs {}", delta.len(), plain.len());
            for i in (1..delta.len()).step_by(7) {
                let mut bad = delta.clone();
                bad[i] ^= 0x5a;
                if let Ok(back) = crate::decode(&base, &bad) {
                    assert_ne!(back, new, "byte {i}");
                }
                assert!(crate::decode(&base, &delta[..i]).is_err(), "truncated at {i}");
            }
        }
    }

    /// The golden v2 delta (tests/data/golden/font-v2-4.delta): stored, decoded, written again.
    #[test]
    fn stored_v2_font_delta_decodes_and_is_written_again() {
        let (base, new) = light_edit();
        let delta = crate::encode_one(&base, &new, crate::Options::level(4).threads(1));
        if std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml.orig").exists() {
            let _ = v2_parts(&delta);
            assert_eq!(crate::decode(&base, &delta).unwrap(), new);
            return;
        }
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/golden/font-v2-4.delta");
        if std::env::var_os("NDELTA_BLESS").is_some() {
            std::fs::write(&path, &delta).unwrap();
        }
        let stored = std::fs::read(&path).unwrap();
        assert!(stored == delta, "font v2 level 4: the encoder now writes other bytes (if intended: NDELTA_BLESS=1)");
        let _ = v2_parts(&stored);
        assert_eq!(crate::decode(&base, &stored).unwrap(), new);
    }

    /// A v2 glyph map of no runs is corrupt: the delta copies no glyph, a v1 delta's work. Never
    /// written by the encoder: it writes v2 only where some glyphs run (clean-room/REVIEW5 row
    /// 20a, the extra rule). The alias (both fonts' reduced forms of all their glyphs) is built
    /// from the encoder's pieces; the encoder's own delta of the same fonts is its twin.
    #[test]
    fn v2_maps_have_runs() {
        let (base, new) = light_edit();
        let delta = crate::encode_one(&base, &new, crate::Options::level(4).threads(1));
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
        let (head, _, _) = v2_parts(&delta);
        let (sb, sn) = (sfnt(&base).unwrap(), sfnt(&new).unwrap());
        let base_run = min_run_of(&transform(&base).unwrap()).unwrap();
        let new_run = flags_of(&transform(&new).unwrap()).unwrap() >> 2;
        let t_base = transform_subset(&base, &sb, base_run, &vec![true; sb.glyphs]).unwrap();
        let t_new = transform_subset(&new, &sn, new_run, &vec![true; sn.glyphs]).unwrap();
        let inner = crate::encode_one(&t_base, &t_new, crate::Options::level(3).threads(1));
        let alias = [&head[..], &map_bytes(sn.glyphs, &[]), &inner].concat();
        assert_eq!(crate::decode(&base, &alias), Err(Error::Corrupt));
        assert_eq!(crate::decoded_len(base.len(), &alias), Err(Error::Corrupt));
    }

    /// Glyph maps that break the v2 rules (FORMAT.md, font layer v2) are refused, never followed:
    /// zero-length or overlong runs, base ranges outside the base, more runs than glyphs, glyph
    /// counts that do not add up, copies that do not fit the declared glyph data, other modes.
    /// They are kept as fuzz seeds (`NDELTA_BLESS=1` writes them, and the fuzz target's base).
    #[test]
    fn hostile_v2_maps_fail_cleanly() {
        let (base, new) = light_edit();
        let delta = crate::encode_one(&base, &new, crate::Options::level(4).threads(1));
        let (head, map, inner) = v2_parts(&delta);
        let m = GlyphMap::read(&map, 1000).unwrap();
        let first = m.runs[0];
        let as_gaps = |runs: &[(usize, usize, usize)]| {
            let mut end = 0;
            runs.iter().map(|&(n, b, len)| { let g = (n - end, b as i64 - n as i64, len); end = n + len; g }).collect::<Vec<_>>()
        };
        let good = as_gaps(&m.runs);
        let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();
        cases.push(("zero-run", map_bytes(1000, &[(0, 0, 0)])));
        cases.push(("run-past-glyphs", map_bytes(1000, &[(0, 0, 1001)])));
        cases.push(("gap-overflow", map_bytes(1000, &[(usize::MAX >> 2, 0, 1)])));
        cases.push(("base-out-of-range", map_bytes(1000, &[(first.0, 5000, first.2)])));
        cases.push(("base-negative", map_bytes(1000, &[(10, -20, 5)])));
        cases.push(("more-runs-than-glyphs", { let mut b = map_bytes(3, &[]); b[1] = 9; b }));
        cases.push(("glyph-count-off", map_bytes(999, &good[..good.len() - 1])));
        cases.push(("counts-do-not-add-up", map_bytes(1000, &good[1..])));
        let mut shifted = good.clone();
        shifted[0].1 += 1;
        cases.push(("copies-do-not-fit-glyf", map_bytes(1000, &shifted)));
        for (name, bad_map) in &cases {
            let mut bad = head.clone();
            bad.extend_from_slice(bad_map);
            bad.extend_from_slice(&inner);
            assert!(crate::decode(&base, &bad).is_err(), "{name}");
        }
        let mut mode = delta.clone();
        mode[head.len() - 1] = 6;
        assert!(crate::decode(&base, &mode).is_err(), "mode 6");
        if std::env::var_os("NDELTA_BLESS").is_some() {
            let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            std::fs::write(root.join("tests/data/golden/font-v2-base.ttf"), &base).unwrap();
            let seeds = root.join("../../fuzz/corpus/decode");
            std::fs::write(seeds.join("font-v2-l4"), &delta).unwrap();
            for (name, bad_map) in &cases {
                let mut bad = head.clone();
                bad.extend_from_slice(bad_map);
                bad.extend_from_slice(&inner);
                std::fs::write(seeds.join(format!("font-v2-{name}")), &bad).unwrap();
            }
        }
    }

    #[test]
    fn damaged_transforms_fail_cleanly() {
        let f = font(&glyphs(11, 120, 3), true);
        let t = transform(&f).unwrap();
        for i in 0..t.len() {
            let mut bad = t.clone();
            bad[i] ^= 0x41;
            let _ = untransform(&bad, f.len() * 2);
        }
        for i in (0..t.len()).step_by(3) {
            let _ = untransform(&t[..i], f.len());
        }
    }

    /// Each growth of a font delta's decode failed in turn, as on a 32-bit target out of room
    /// ([`crate::grow::faults`]): the decoder gives the font or `TooLarge`, never other output
    /// (C21; C20 sweep N4: the rebuilt glyphs' room).
    #[cfg(feature = "std")]
    #[test]
    fn failed_growths_give_too_large_or_the_font() {
        use crate::grow::faults;
        let (base, new) = (font(&glyphs(3, 400, 3), true), font(&glyphs(4, 400, 3), true));
        let delta = crate::encode_with(&base[..], &new, crate::Options::level(3).threads(1));
        assert_eq!(delta.first(), Some(&FONT_BYTE));
        let one = crate::DecodeOptions::default().threads(1);
        faults::fail(usize::MAX);
        assert_eq!(crate::decode_with(&base[..], &delta, one).as_ref(), Ok(&new));
        let (growths, _) = faults::seen();
        assert!(growths > 0);
        for k in 0..growths {
            faults::fail(k);
            let r = crate::decode_with(&base[..], &delta, one);
            assert!(faults::seen().1, "growth {k} not reached");
            assert!(r.as_ref() == Ok(&new) || r == Err(Error::TooLarge), "growth {k} failed: {r:?}");
        }
        faults::fail(usize::MAX);
    }

    /// The points of 25,000 glyphs sharing one glyph's bytes of 65,536 points (`loca` going back
    /// and forth) count past 4 GiB as on 64-bit targets, or as all the address space (32-bit
    /// targets: their sum wrapped, and a memory limit was charged a few bytes for them; C21
    /// sweep).
    #[test]
    fn point_bytes_past_4_gib_do_not_wrap() {
        let mut g = vec![0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0, 0];
        g.extend_from_slice(&[0x39, 0xff].repeat(256));
        let glyphs = 50_000;
        let mut d = font(&[g.clone()], true);
        let s = sfnt(&d).unwrap();
        // `loca` again, longer: 0, the glyph's end, 0, ..., at the end of the font.
        let loca = d.len();
        for k in 0..=glyphs {
            d.extend_from_slice(&(if k % 2 == 0 { 0 } else { g.len() as u32 }).to_be_bytes());
        }
        let s = Sfnt { loca: (loca, 4 * (glyphs + 1)), glyphs, ..s };
        assert_eq!(glyph_of(&d, &s, 0), Some(&g[..]));
        let each = 1 + 3 * 65_536u64;
        assert_eq!(point_bytes(&d, &s), usize::try_from(each * 25_000).unwrap_or(usize::MAX));
    }

    /// A `loca` offset near 4 GiB gives no glyph, as on 64-bit targets (32-bit targets: `glyf`'s
    /// start plus it wrapped, and the glyph was read from before `glyf`, so a font delta the
    /// 64-bit decoder refuses rebuilt other bytes; a checked build panicked; C21, Neon B1).
    #[test]
    fn glyph_offsets_past_the_address_space_give_no_glyph() {
        let mut d = vec![0u8; 0x500];
        d[0x300..0x304].copy_from_slice(&0xFFFF_FD00u32.to_be_bytes());
        d[0x304..0x308].copy_from_slice(&0x50u32.to_be_bytes());
        let s = Sfnt { glyf: (0x400, 0x100), loca: (0x300, 8), long_loca: true, glyphs: 1 };
        assert_eq!(glyph_of(&d, &s, 0), None);
    }

    /// A degenerate glyph: `n` points that do not move (a byte of flags per 256), canonical at
    /// repeat threshold 3.
    fn still_glyph(n: usize) -> Vec<u8> {
        let o = Outline { contours: vec![n], instructions: (0, 0), on: vec![true; n], dx: vec![0; n], dy: vec![0; n], overlap: false, flags: (0, 0), end: 0, bounds: [0; 4], computed: Vec::new() };
        let mut g = Vec::new();
        g.extend_from_slice(&1i16.to_be_bytes());
        g.extend_from_slice(&[0; 8]);
        g.extend_from_slice(&((n - 1) as u16).to_be_bytes());
        g.extend_from_slice(&0u16.to_be_bytes());
        encode_points(&o, 3, &mut g, &mut Vec::new());
        g
    }

    /// A `loca` declaring more than 65,535 glyphs is not a font's (a 1 GiB one declared 2^28,
    /// whose tables passed what a `Vec` holds on 32-bit targets; council round 16, Neon H2).
    #[test]
    fn more_than_65535_glyphs_are_not_a_font() {
        let f = font(&vec![Vec::new(); 65_535], true);
        assert_eq!(sfnt(&f).map(|s| s.glyphs), Some(65_535));
        let f = font(&vec![Vec::new(); 65_536], true);
        assert!(sfnt(&f).is_none());
    }

    /// The transform's cap holds for the triplets of all threads together: a font transforms on
    /// any number of threads exactly where it does on one (each thread took the whole cap, so a
    /// font past it transformed on several; council round 16, Neon H2).
    #[test]
    fn transforms_past_the_cap_are_refused_on_any_number_of_threads() {
        let f = font(&(0..1000).map(|k| still_glyph(200 + k % 7)).collect::<Vec<_>>(), true);
        let s = sfnt(&f).expect("a font");
        let total = streams(&f, &s, 3, s.glyphs, 1).expect("streams").0.triplets.len();
        for most in [total - 1, total] {
            for threads in [1, 2, 4] {
                assert_eq!(streams_within(&f, &s, 3, s.glyphs, threads, most).is_some(), most >= total, "{most} of {total}, {threads} threads");
            }
        }
    }

    /// On 32-bit targets fonts past `isize::MAX / 8` bytes do not transform, and a delta against
    /// such a base transformed is too large: their streams stay within what a `Vec` holds (the
    /// triplets of 550 MiB doubled past 1 GiB and panicked; council round 16, Neon H2). Address
    /// space only (zero pages).
    #[cfg(target_pointer_width = "32")]
    #[test]
    fn fonts_past_what_their_streams_hold_are_too_large() {
        let base = vec![0u8; isize::MAX as usize / 8 + 1];
        let mut delta = vec![FONT_BYTE, 10, 3];
        delta.extend(crate::encode_one(&[], b"x", crate::Options::level(0)));
        assert_eq!(crate::decode(&base, &delta), Err(Error::TooLarge));
        assert!(transform_with(&base, Some(3), 1, usize::MAX).is_none());
    }
}

#[cfg(kani)]
pub(crate) fn kani_header(delta: &[u8], limit: Option<usize>) -> Result<(usize, usize, &[u8]), Error> {
    header(delta, limit)
}

#[cfg(kani)]
pub(crate) fn kani_transformed_limit(len: usize) -> usize {
    transformed_limit(len)
}

#[cfg(kani)]
pub(crate) const fn kani_transform_memory(len: usize, tables: (usize, usize), glyphs: usize, points: usize) -> usize {
    transform_memory_of(len, tables, glyphs, points)
}
