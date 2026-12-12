//! Compressed containers: gzip members and zip entries are deltas of their contents.
//!
//! A small change inside a deflate stream changes its compressed bytes from there on, so the
//! raw bytes of two versions of a `.tar.gz`, `.jar` or `.apk` have little in common. Both
//! sides inflate every deflate stream they find in the base and append the plain texts to it.
//! The new data's streams that the base does not hold verbatim are replaced by their plain
//! text, plus what it takes to deflate them again to exactly the same bytes: for streams that
//! zlib's deflate writes with some setting (most of them: libpng, `LibreOffice`, Java's jar
//! tool, Android's zip tools), two bytes naming the setting (`ndelta_deflate::zlib`); for the
//! others, corrections to a zlib-like prediction of their tokens (`ndelta_deflate::correct`,
//! after Dirk Steinke's preflate). The expanded new data is then an ordinary delta against the
//! expanded base. Streams the base holds verbatim stay as they are.
//!
//! PNG images: the zlib stream that their IDAT chunks hold between them is one stream; its
//! corrections also record the chunk sizes and the zlib header, from which the decoder frames
//! the rebuilt stream again (lengths, CRCs and the Adler-32 checksum computed).
//!
//! DEX files among the streams (the code of an `.apk`): each expanded new one is paired with a
//! base one, whose plain text in the expanded base is rewritten into the new one's numbering
//! ([`crate::dex`]); the maps go in front, in the filter layer (filter 5).

use crate::prelude::*;

use alloc::collections::BTreeMap;

use crate::{Error, Options, read_varint, write_varint};
use ndelta_deflate::zlib::Recipe;
#[cfg(feature = "corrections")]
use ndelta_deflate::correct;
#[cfg(not(feature = "corrections"))]
use crate::correct_stub as correct;

mod png;
mod scan;
mod xz_zstd;
mod remap;
mod encoding;
mod weigh;
mod rebuild;
mod decoding;
// The parts above, split by topic: their items are used here and by each other as in one file.
#[allow(clippy::wildcard_imports)]
pub(crate) use self::{scan::*, remap::*, encoding::*, decoding::*};
#[allow(clippy::wildcard_imports)]
use self::{png::*, xz_zstd::*, weigh::*, rebuild::*};

/// First byte of a container delta, its scan named by a varint of flags after it (version 3):
/// [`Scan::XZ`], [`Scan::PDF`], [`Scan::PNG`]. Versions 1 (`0x10`, flags 0) and 2 (`0x30`, xz
/// only) are retired: decoders refuse them as an unsupported version, and the bytes stay unused.
pub(crate) const CONTAINER_SCAN_BYTE: u8 = 0x40;

/// Whether `delta` starts with a container layer.
pub(crate) fn is_layer(delta: &[u8]) -> bool {
    delta.first() == Some(&CONTAINER_SCAN_BYTE)
}

/// What the scan for streams includes besides gzip members and zip entries.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct Scan {
    xz: bool,
    pdf: bool,
    png: bool,
    /// Whether the manifest may name streams zlib's settings rebuild ([`Kind::Zlib`]).
    zlib: bool,
    /// Whether it may name streams rebuilt from `ndelta_deflate::correct` corrections
    /// ([`Kind::Corrected`]).
    correct: bool,
    /// Whether it may name streams whose corrections also guess from a base stream
    /// ([`Kind::Followed`]).
    follow: bool,
    /// Whether zstd frames are expanded ([`Kind::Zstd`]).
    zstd: bool,
    /// Whether streams of up to `MAX_STREAM_PLAIN_BIG` plain bytes are expanded (a stream's
    /// changed archive entry, where one stream may be a 1.7 GB tar).
    big: bool,
    /// Whether the header lists ranges of the base the scan passes over: base streams the new
    /// data holds byte for byte, left compressed ([`skipped`]).
    skips: bool,
}

impl Scan {
    const XZ: u64 = 1;
    const PDF: u64 = 2;
    const PNG: u64 = 4;
    const ZLIB: u64 = 8;
    const CORRECT: u64 = 16;
    const FOLLOW: u64 = 32;
    const ZSTD: u64 = 64;
    const BIG: u64 = 128;
    const SKIPS: u64 = 256;

    fn flags(self) -> u64 {
        (u64::from(self.xz) * Self::XZ)
            | (u64::from(self.pdf) * Self::PDF)
            | (u64::from(self.png) * Self::PNG)
            | (u64::from(self.zlib) * Self::ZLIB)
            | (u64::from(self.correct) * Self::CORRECT)
            | (u64::from(self.follow) * Self::FOLLOW)
            | (u64::from(self.zstd) * Self::ZSTD)
            | (u64::from(self.big) * Self::BIG)
            | (u64::from(self.skips) * Self::SKIPS)
    }

    fn from_flags(flags: u64) -> Result<Self, Error> {
        if flags & !(Self::XZ | Self::PDF | Self::PNG | Self::ZLIB | Self::CORRECT | Self::FOLLOW | Self::ZSTD | Self::BIG | Self::SKIPS) != 0 {
            return Err(Error::UnsupportedVersion);
        }
        for bit in 0..9 {
            if flags >> bit & 1 == 1 {
                trace!("scan flag", 1 << bit);
            }
        }
        Ok(Self {
            xz: flags & Self::XZ != 0,
            pdf: flags & Self::PDF != 0,
            png: flags & Self::PNG != 0,
            zlib: flags & Self::ZLIB != 0,
            correct: flags & Self::CORRECT != 0,
            follow: flags & Self::FOLLOW != 0,
            zstd: flags & Self::ZSTD != 0,
            big: flags & Self::BIG != 0,
            skips: flags & Self::SKIPS != 0,
        })
    }
}

// The flags `inspect` reads in every build ([`crate::SCAN_NEEDS`]) are the scan's.
const _: () = assert!(
    crate::SCAN_NEEDS[0].0 == Scan::XZ && crate::SCAN_NEEDS[1].0 == Scan::ZSTD && crate::SCAN_NEEDS[2].0 == Scan::CORRECT | Scan::FOLLOW
);

/// Where the raw deflate data of a PDF stream at `i` starts: the keyword `stream`, an end of
/// line, and a zlib header without a preset dictionary.
fn pdf_zlib_start(data: &[u8], i: usize) -> Option<usize> {
    let rest = data.get(i..)?;
    let mut p = 6;
    if !rest.starts_with(b"stream") {
        return None;
    }
    if rest.get(p) == Some(&b'\r') {
        p += 1;
    }
    if rest.get(p) != Some(&b'\n') {
        return None;
    }
    let (cmf, flg) = (*rest.get(p + 1)?, *rest.get(p + 2)?);
    zlib_header(cmf, flg).then_some(i + p + 3)
}

/// Whether `cmf` and `flg` are a zlib header of deflate data without a preset dictionary.
fn zlib_header(cmf: u8, flg: u8) -> bool {
    let header = u16::from(cmf) << 8 | u16::from(flg);
    cmf & 0x0f == 8 && cmf >> 4 <= 7 && header % 31 == 0 && flg & 0x20 == 0
}

#[cfg(any(all(test, feature = "std"), ndelta_research))]
static IDAT_STEPS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// The data whose PNG chunk reads [`IDAT_STEPS`] counts, by address (0: any data), so that a
/// test counts its own scan's steps while other tests scan theirs.
#[cfg(any(all(test, feature = "std"), ndelta_research))]
static IDAT_WATCH: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

#[cfg(any(all(test, feature = "std"), ndelta_research))]
fn count_idat_step(data: &[u8]) {
    let watch = IDAT_WATCH.load(core::sync::atomic::Ordering::Relaxed);
    if watch == 0 || watch == data.as_ptr() as usize {
        IDAT_STEPS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
}

/// Resets the PNG chunk read counter (a step-count oracle for fuzzing: each read of an `IDAT`
/// chunk's length while scanning a base counts one).
#[cfg(ndelta_research)]
pub fn reset_idat_steps() {
    IDAT_STEPS.store(0, core::sync::atomic::Ordering::Relaxed);
}

/// The PNG chunk reads counted since [`reset_idat_steps`].
#[cfg(ndelta_research)]
pub fn take_idat_steps() -> usize {
    IDAT_STEPS.swap(0, core::sync::atomic::Ordering::Relaxed)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::cast_possible_truncation)]
mod tests {
    use crate::prelude::*;
    use miniz_oxide::deflate::compress_to_vec;

    /// Signatures past what the streams found ahead can hold in a `Vec` are not tried ahead: the
    /// scan finds them in turn (32-bit targets: 40 M zstd signatures, 160 MB, asked for their
    /// slots, 56 bytes each, and panicked with "capacity overflow"; council round 14, Neon L5).
    /// About 0.4 GB.
    /// A skip list whose marks pass what a `Vec` holds is not made: nothing is skipped (32-bit
    /// targets: 2^27 + 1 gzip headers inside a skipped stream doubled to 2 GiB and panicked;
    /// council round 14 sweep). About 1.6 GB: run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "1.6 GB: run alone"]
    fn skip_lists_past_what_a_vec_holds_are_not_made() {
        let base = [0x1f, 0x8b, 8, 0].repeat((1 << 27) + 8);
        let stream = super::Stream { start: 0, len: base.len(), plain: Vec::new(), kind: super::Kind::Deflate, name: None, pdf: false, scanned: 0..base.len() };
        assert!(super::skip_list(&base, super::Scan::default(), &[stream], &[true]).is_none());
    }

    #[cfg(all(target_pointer_width = "32", feature = "zstd"))]
    #[test]
    fn signatures_past_what_a_vec_holds_are_found_in_turn() {
        let data = super::ZSTD_MAGIC.repeat(40 << 20);
        let scan = super::Scan { zstd: true, ..super::Scan::default() };
        assert_eq!(super::streams_within(&data, scan, 2, None, &[], usize::MAX).map(|s| s.len()), Ok(0));
    }

    /// Empty zstd frames (9 bytes: no window, one empty last raw block) are streams of no plain
    /// text: every one found, the scan's list of them its only growth (C20 sweep N2).
    #[cfg(feature = "zstd")]
    fn empty_zstd_frames(count: usize) -> Vec<u8> {
        [0x28, 0xb5, 0x2f, 0xfd, 0, 0, 1, 0, 0].repeat(count)
    }

    /// A growth of the scan's streams failing (as on a 32-bit target out of room) makes the scan
    /// too large, never a panic or another list (C21; C20 sweep N2).
    #[cfg(all(feature = "zstd", feature = "std"))]
    #[test]
    fn scans_whose_streams_cannot_be_held_are_too_large() {
        let scan = super::Scan { zstd: true, ..super::Scan::default() };
        let data = empty_zstd_frames(16);
        assert_eq!(super::streams_within(&data, scan, 1, None, &[], usize::MAX).map(|s| s.len()), Ok(16));
        crate::grow::faults::fail(3);
        assert_eq!(super::streams_within(&data, scan, 1, None, &[], usize::MAX).map(|s| s.len()), Err(crate::Error::TooLarge));
    }

    /// 2^25 + 1 empty zstd frames (288 MiB) are more streams than a `Vec` holds on 32-bit targets
    /// (44 bytes each): too large, as the encoder's scan and the decoder's (they doubled to 2.8
    /// GiB and panicked with "capacity overflow"; C20 sweep N2). Run alone (`--ignored`).
    #[cfg(all(target_pointer_width = "32", feature = "zstd"))]
    #[test]
    #[ignore = "288 MiB, 1.4 GiB before the fix: run alone"]
    fn empty_zstd_frames_past_what_a_vec_holds_are_too_large() {
        let data = empty_zstd_frames((1 << 25) + 1);
        let scan = super::Scan { zstd: true, ..super::Scan::default() };
        assert_eq!(super::streams_within(&data, scan, 1, None, &[], usize::MAX).map(|s| s.len()), Err(crate::Error::TooLarge));
    }

    /// The new data written over the body keeps no more memory than its room (A9 audit E-1:
    /// the body's capacity, every stream's plain text, stayed with a history's versions).
    #[test]
    fn assembled_in_place_keeps_only_its_room() {
        let plain = 1usize << 20;
        let mut body = vec![7u8; 3];
        body.resize(3 + plain, 0);
        let pieces = [(0..3, super::Kind::Deflate, 3..3 + plain, 0..0)];
        let streams = [vec![1u8; 10]];
        let out = super::assemble(body, &pieces, &streams, 3 + plain..3 + plain, 13);
        assert_eq!(out, [7, 7, 7, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1]);
        assert!(out.capacity() <= crate::sync::room(13), "capacity {}", out.capacity());
    }

    fn text(seed: u32, len: usize) -> Vec<u8> {
        let words = [
            "delta", "base", "stream", "copy", "field", "record", "page", "word",
        ];
        let mut state = seed;
        let mut out = Vec::new();
        while out.len() < len {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
            out.extend_from_slice(words[(state >> 16) as usize % words.len()].as_bytes());
            out.push(if state.is_multiple_of(7) { b'\n' } else { b' ' });
        }
        out
    }

    #[cfg(feature = "corrections")]
    fn gzip(plain: &[u8], level: u8) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        out.extend_from_slice(&compress_to_vec(plain, level));
        out.extend_from_slice(&[0; 8]);
        out
    }

    fn zip_entry_with(name: &[u8], plain: &[u8], data: &[u8]) -> Vec<u8> {
        let mut out = b"PK\x03\x04".to_vec();
        out.extend_from_slice(&[20, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(plain.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(name);
        out.extend_from_slice(data);
        out
    }

    fn zip_entry(name: &[u8], plain: &[u8]) -> Vec<u8> {
        zip_entry_with(name, plain, &compress_to_vec(plain, 6))
    }

    fn zip_entry_zlib(name: &[u8], plain: &[u8]) -> Vec<u8> {
        zip_entry_with(name, plain, &ndelta_deflate::zlib::deflate(plain, ndelta_deflate::zlib::Settings::default()))
    }

    /// A gzip member of `plain` deflated as zlib does with `settings`.
    fn gzip_with(plain: &[u8], settings: ndelta_deflate::zlib::Settings) -> Vec<u8> {
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        out.extend_from_slice(&ndelta_deflate::zlib::deflate(plain, settings));
        out.extend_from_slice(&[0; 8]);
        out
    }

    /// The kind of the first stream in a container delta's manifest.
    fn first_kind(delta: &[u8]) -> u8 {
        assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE);
        let mut pos = 1;
        for _ in 0..4 {
            super::read_varint_at(delta, &mut pos).unwrap();
        }
        delta[pos]
    }

    // A stream zlib wrote, much like the base's: rebuilt following the base stream's tokens at
    // levels 2 to 4 (kind 10), by its settings alone at level 5 unless it needs no exceptions.
    #[test]
    fn control_bytes_found_anywhere() {
        assert!(!super::has_control_bytes(b""));
        // With escapes and without: blocks of 256 bytes are tested by their bytes or at once.
        for chars in [&b"text\t\r\n\x0c\x1b\xc3\xa9"[..], b"text\t\r\n\x0c\xc3\xa9"] {
            let text: Vec<u8> = (0..600).map(|k| chars[k % chars.len()]).collect();
            assert!(!super::has_control_bytes(&text));
            for b in 0..=255u8 {
                for at in [0, 7, 63, 64, 130, 255, 256, 300, 511, 512, 599] {
                    let mut data = text.clone();
                    data[at] = b;
                    let control = b < 0x20 && !matches!(b, 0x09..=0x0d | 0x1b);
                    assert_eq!(super::has_control_bytes(&data), control, "{b} at {at}");
                }
            }
        }
    }

    #[test]
    fn zlib_streams_follow_the_base() {
        use ndelta_deflate::zlib::{Settings, Tool};
        let old = text(3, 3_000_000);
        let mut new = old.clone();
        for k in 0..40 {
            let at = 1000 + k * 70_000;
            new.splice(at..at, b"inserted words here".iter().copied());
            new[at + 30_000] = b'#';
        }
        for tool in [Tool::Zlib, Tool::Chromium] {
            let settings = Settings { level: 9, tool, ..Settings::default() };
            let (base, target) = (gzip_with(&old, settings), gzip_with(&new, settings));
            // Level 2 weighs the container by its decoding time first (level 9's following
            // decodes ~250x as slowly as the plain delta here), from level 1's inner delta, which
            // on this made-up text is ~20x level 2's: it may keep the plain delta.
            let two = crate::encode_one(&base, &target, crate::Options::level(2));
            assert!(two[0] != super::CONTAINER_SCAN_BYTE || first_kind(&two) == 10, "{tool:?} level 2");
            assert_eq!(crate::decode(&base, &two).unwrap(), target, "{tool:?} level 2");
            for level in [3u8, 5] {
                let delta = crate::encode_one(&base, &target, crate::Options::level(level));
                let kind = first_kind(&delta);
                assert!(if level < 5 { kind == 10 } else { matches!(kind, 3 | 10) }, "{tool:?} level {level}: kind {kind}");
                assert_eq!(crate::decode(&base, &delta).unwrap(), target, "{tool:?} level {level}");
            }
        }
    }

    // An explicit switch wins over the level: containers at level 1, none at level 3; xz streams
    // at level 3 with `xz_high`.
    #[cfg(feature = "corrections")]
    #[test]
    fn container_switches_win_over_the_level() {
        let old = text(1, 200_000);
        let mut new = old.clone();
        new.splice(1000..1000, b"inserted words here".iter().copied());
        let (base, target) = (gzip(&old, 6), gzip(&new, 6));
        let expanded = |options: crate::Options| {
            let delta = crate::encode_one(&base, &target, options);
            assert_eq!(crate::decode(&base, &delta).unwrap(), target);
            delta[0] == super::CONTAINER_SCAN_BYTE
        };
        assert!(!expanded(crate::Options::level(1)));
        assert!(expanded(crate::Options::level(1).containers(true)));
        assert!(expanded(crate::Options::level(3)));
        assert!(!expanded(crate::Options::level(3).containers(false)));
        #[cfg(feature = "xz")]
        {
            use super::{XzParams, xz_deflate};
            let params = XzParams { preset: 3, check: 1, block_size: 0 };
            let (base, target) = (xz_deflate(&old, params, 1, (usize::MAX, usize::MAX)).unwrap(), xz_deflate(&new, params, 1, (usize::MAX, usize::MAX)).unwrap());
            let xz = |options: crate::Options| {
                let delta = crate::encode_one(&base, &target, options);
                assert_eq!(crate::decode(&base, &delta).unwrap(), target);
                delta[0] == super::CONTAINER_SCAN_BYTE && crate::read_varint(&delta[1..]).unwrap().0 & super::Scan::XZ != 0
            };
            assert!(!xz(crate::Options::level(3)));
            assert!(xz(crate::Options::level(3).xz_high(true)));
            assert!(!xz(crate::Options::level(6).xz_high(false)));
        }
    }

    // With no stream analysed past zlib's settings read from it
    // (`Limits::deflate_analysis_max`), a stream miniz_oxide made stays compressed.
    #[cfg(feature = "corrections")]
    #[test]
    fn deflate_analysis_follows_its_limit() {
        let old = text(1, 200_000);
        let mut new = old.clone();
        new.splice(1000..1000, b"inserted words here".iter().copied());
        let (base, target) = (gzip(&old, 6), gzip(&new, 6));
        let delta = |limits: crate::Limits| crate::encode_one(&base, &target, crate::Options::default().limits(limits));
        let (analysed, direct) = (delta(crate::Limits::new()), delta(crate::Limits::new().deflate_analysis_max(Some(0))));
        assert!(analysed.len() * 20 < direct.len(), "{} vs {}", analysed.len(), direct.len());
        assert_eq!(crate::decode(&base, &direct).unwrap(), target);
        // `Options::corrections(false)` leaves non-zlib deflate streams compressed (ENC-10).
        let has_corr = |d: &[u8]| d.first() == Some(&super::CONTAINER_SCAN_BYTE) && crate::read_varint(&d[1..]).unwrap().0 & super::Scan::CORRECT != 0;
        let no_corr = crate::encode_with(&base, &target, crate::Options::level(3).corrections(false));
        assert!(analysed.len() * 20 < no_corr.len(), "{} vs {}", analysed.len(), no_corr.len());
        assert!(has_corr(&analysed));
        assert!(!has_corr(&no_corr));
        assert_eq!(crate::decode(&base, &no_corr).unwrap(), target);
        // `Limits::corrections_full_max` reaches the corrections trial path and still round-trips.
        for cap in [Some(0), Some(1 << 20), None] {
            let capped = delta(crate::Limits::new().corrections_full_max(cap));
            assert!(has_corr(&capped));
            assert_eq!(crate::decode(&base, &capped).unwrap(), target);
        }
    }

    // Streams made by miniz_oxide: rebuilt from corrections.
    #[cfg(feature = "corrections")]
    #[test]
    fn gzip_contents_are_delta_coded() {
        let old = text(1, 200_000);
        let mut new = old.clone();
        new.splice(1000..1000, b"inserted words here".iter().copied());
        new[150_000] = b'#';
        let (base, target) = (gzip(&old, 6), gzip(&new, 6));
        let delta = crate::encode(&base, &target);
        let plain = crate::encode_one(&base, &target, crate::Options::default().containers(false));
        assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE);
        assert!(matches!(delta[1], 16 | 48), "{}", delta[1]);
        assert!(
            delta.len() * 20 < plain.len(),
            "{} vs {}",
            delta.len(),
            plain.len()
        );
        assert_eq!(crate::decode(&base, &delta).unwrap(), target);
        assert_eq!(
            crate::decoded_len(base.len(), &delta).unwrap(),
            target.len()
        );
    }

    // Streams made by miniz_oxide: rebuilt from corrections.
    #[cfg(feature = "corrections")]
    #[test]
    fn streams_found_ahead_are_those_found_in_order() {
        use super::{BaseStreams, Scan, Stream, streams};
        // Zip entries, gzip members between some, and a signature with no stream after it.
        let parts: Vec<Vec<u8>> = (0..12).map(|k| text(k, 9_000 + 700 * k as usize)).collect();
        let mut data = Vec::new();
        for (k, p) in parts.iter().enumerate() {
            data.extend_from_slice(&zip_entry(format!("{k}.txt").as_bytes(), p));
            if k % 4 == 1 {
                data.extend_from_slice(b"PK\x03\x04 not an entry");
                data.extend_from_slice(&gzip(p, 1 + k as u8 % 9));
            }
        }
        let scan = Scan { pdf: true, ..Scan::default() };
        let key = |s: &Stream| (s.start, s.len, s.plain.clone(), s.kind as u8, s.name.clone(), s.pdf);
        let serial: Vec<_> = streams(&data, scan, 1, None, &[]).iter().map(key).collect();
        assert_eq!(serial.len(), 15);
        for threads in [2, 5] {
            assert_eq!(streams(&data, scan, threads, None, &[]).iter().map(key).collect::<Vec<_>>(), serial);
        }
        let base_streams = streams(&data, scan, 1, None, &[]);
        let known = BaseStreams::new(&data, &base_streams);
        let found = streams(&data, scan, 3, Some(&|data, limit| known.plain(data, limit)), &[]);
        assert_eq!(found.iter().map(key).collect::<Vec<_>>(), serial);
    }

    /// `n` deflate streams of 256 bytes alike but their last two, each named by 256 bytes alike
    /// but their last two (`at` and its index), the plain text of each a few bytes.
    fn alike_streams(n: usize, at: usize) -> (Vec<u8>, Vec<super::Stream>) {
        let (mut data, mut streams) = (Vec::new(), Vec::new());
        for k in 0..n {
            let start = data.len();
            data.extend_from_slice(&[b'x'; 254]);
            data.extend_from_slice(&((at + k) as u16).to_le_bytes());
            let name = data.len();
            data.extend_from_slice(&[b'n'; 254]);
            data.extend_from_slice(&((at + k) as u16).to_le_bytes());
            let plain = vec![0; 64 + k % 7];
            streams.push(super::Stream { start, len: 256, plain, kind: super::Kind::Deflate, name: Some(name..name + 256), pdf: false, scanned: start..start + 256 });
        }
        (data, streams)
    }

    /// Counterparts by name and length, and streams the other side holds, are found in time
    /// n log n in the streams (C26, sweep W117, W118, W121, W122: each new stream walked the
    /// base's names, each base stream the new ones of its length, compared byte for byte).
    #[test]
    fn counterparts_and_held_streams_are_found_in_n_log_n() {
        use super::{Kind, Scan, counterparts, skipped};
        // As each was found before: the first of a name, else the first of the least distance
        // in length of the same kind (and method unless any).
        let (base, mut base_streams) = alike_streams(40, 0);
        let (new, mut found) = alike_streams(40, 20);
        for (k, s) in base_streams.iter_mut().enumerate() {
            s.kind = [Kind::Deflate, Kind::Png, Kind::Zstd][k % 3];
            s.plain = vec![0; k * 7 % 23];
        }
        for (k, s) in found.iter_mut().enumerate() {
            s.kind = [Kind::Deflate, Kind::Png][k % 2];
            s.plain = vec![0; k * 5 % 29];
            if k % 4 == 0 {
                s.name = None;
            }
        }
        let changed: Vec<usize> = (0..found.len()).collect();
        for any in [false, true] {
            let want: Vec<Option<usize>> = found
                .iter()
                .map(|s| {
                    let name = s.name.clone().map(|n| &new[n]);
                    let named = name.and_then(|name| base_streams.iter().position(|b| b.name.clone().is_some_and(|n| &base[n] == name)));
                    named.or_else(|| {
                        (0..base_streams.len())
                            .filter(|&k| base_streams[k].kind.png() == s.kind.png() && (any || !base_streams[k].kind.other_method()))
                            .min_by_key(|&k| base_streams[k].plain.len().abs_diff(s.plain.len()))
                    })
                })
                .collect();
            assert_eq!(counterparts((&base, &base_streams), (&new, &found), &changed, any), want, "{any}");
        }
        let time = |n: usize| {
            let (base, mut base_streams) = alike_streams(n, 0);
            let (new, found) = alike_streams(n, n);
            let changed: Vec<usize> = (0..n).collect();
            let start = std::time::Instant::now();
            let (list, _) = skipped((&base, &mut base_streams), (&new, &found), &changed, Scan::default());
            assert_eq!(list, []);
            start.elapsed()
        };
        let (one, eight) = ((0..3).map(|_| time(1024)).min().unwrap(), (0..3).map(|_| time(8192)).min().unwrap());
        // 8,192 streams each comparing 8,192 names and bytes of 256: 64 times the work of 1,024
        // (n log n of keys alike but their ends: about 10 times; 14.5 seen on i686).
        assert!(eight.as_nanos() <= 24 * one.as_nanos() + 20_000_000, "{one:?} for 1,024, {eight:?} for 8,192");
    }

    /// Base streams of one start are compared with the new data's candidates up to four times the
    /// base's bytes and 64 MiB, then the candidates are inflated, which gives the same (C26, sweep
    /// W123: each candidate compared all of them, byte for byte).
    #[test]
    fn known_streams_of_one_start_are_compared_in_linear_time() {
        use super::BaseStreams;
        let (base, streams) = alike_streams(16, 0);
        let known = BaseStreams::new(&base, &streams);
        assert_eq!(known.plain(&base[256 * 2 * 5..], usize::MAX).map(|f| f.0), Some(256));
        assert_eq!(known.plain(&base[256 * 2 * 5..], 63), None);
        let time = |n: usize| {
            let (base, streams) = alike_streams(n, 0);
            let (new, _) = alike_streams(n, n);
            let known = BaseStreams::new(&base, &streams);
            let start = std::time::Instant::now();
            assert!((0..n).all(|k| known.plain(&new[512 * k..], usize::MAX).is_none()));
            start.elapsed()
        };
        let (one, eight) = ((0..3).map(|_| time(1024)).min().unwrap(), (0..3).map(|_| time(8192)).min().unwrap());
        // 8,192 candidates each comparing 8,192 streams of 256 bytes: 64 times the work of 1,024.
        assert!(eight.as_nanos() <= 8 * one.as_nanos() + 20_000_000, "{one:?} for 1,024, {eight:?} for 8,192");
    }

    /// DEX files are paired in time linear in them, or past a million pairs weighed not at all
    /// (C26, sweep W125: each new one weighed all those of the base left).
    #[test]
    fn dex_files_are_paired_in_linear_time() {
        let dex = |n: usize| -> Vec<Vec<u8>> { (0..n).map(|k| [&b"dex\n035\0"[..], &vec![0; 0x68 + k % 300]].concat()).collect() };
        let few = dex(40);
        let few: Vec<&[u8]> = few.iter().map(Vec::as_slice).collect();
        assert!(super::dex_pairs(&few, &few, 1).is_empty(), "no numbering changed");
        let time = |n: usize| {
            let (base, new) = (dex(n), dex(n));
            let (base, new): (Vec<&[u8]>, Vec<&[u8]>) = (base.iter().map(Vec::as_slice).collect(), new.iter().map(Vec::as_slice).collect());
            let start = std::time::Instant::now();
            let _ = super::dex_pairs(&base, &new, 1);
            start.elapsed()
        };
        let (one, eight) = ((0..3).map(|_| time(2048)).min().unwrap(), (0..3).map(|_| time(16_384)).min().unwrap());
        // 16,384 DEX files each weighing those left of 16,384: 64 times the work of 2,048.
        assert!(eight.as_nanos() <= 8 * one.as_nanos() + 20_000_000, "{one:?} for 2,048, {eight:?} for 16,384");
    }

    /// Many small streams of one large counterpart do not each code it to weigh the container
    /// (C26, sweep W119; W120 as well, for the trials of expanding them): past four times the
    /// streams' and the base's plain text and 64 MiB, level 2 does not weigh it.
    #[test]
    fn many_streams_of_one_counterpart_are_weighed_in_linear_time() {
        let big = text(1, 1 << 20);
        let base_streams = vec![super::Stream { start: 0, len: 16, plain: big.clone(), kind: super::Kind::Deflate, name: None, pdf: false, scanned: 0..16 }];
        let base = vec![0u8; 16];
        let time = |n: usize| {
            let found: Vec<super::Stream> = (0..n).map(|k| super::Stream { start: k, len: 1, plain: big[k * 64..k * 64 + 64].to_vec(), kind: super::Kind::Deflate, name: None, pdf: false, scanned: k..k + 1 }).collect();
            let new = vec![0u8; n];
            let start = std::time::Instant::now();
            let _ = super::weigh_early(Some((1 << 30, u64::MAX)), (&base, &base_streams), (&new, &found, (0..n).collect()), crate::Options::level(2));
            start.elapsed()
        };
        let (one, eight) = ((0..3).map(|_| time(64)).min().unwrap(), (0..3).map(|_| time(512)).min().unwrap());
        // 512 small streams each coded against 1 MiB: 8 times the work of 64 for about as much data.
        assert!(eight.as_nanos() <= 2 * one.as_nanos() + 20_000_000, "{one:?} for 64, {eight:?} for 512");
    }

    // The decoder's scan, passing over the ranges the encoder lists, finds exactly the base
    // streams the encoder kept: on one thread and ahead on several.
    #[cfg(feature = "corrections")]
    #[test]
    fn skipped_streams_leave_the_others_found() {
        use super::{Scan, Stream, read_skips, scan_both, skipped, streams};
        let parts: Vec<Vec<u8>> = (0..16).map(|k| text(k, 9_000 + 700 * k as usize)).collect();
        let build = |changed: &[usize]| {
            let mut data = Vec::new();
            for (k, p) in parts.iter().enumerate() {
                let mut p = p.clone();
                if changed.contains(&k) {
                    p[100] ^= 1;
                }
                data.extend_from_slice(&zip_entry(format!("{k}.txt").as_bytes(), &p));
                if k % 5 == 2 {
                    data.extend_from_slice(b"PK\x03\x04 not an entry");
                    data.extend_from_slice(&gzip(&p, 1 + k as u8 % 9));
                }
            }
            data
        };
        let base = build(&[]);
        let new = build(&[3, 4, 9, 15]);
        let key = |s: &Stream| (s.start, s.len, s.plain.clone(), s.kind as u8, s.name.clone(), s.pdf);
        for threads in [1, 3] {
            let (found, mut base_streams, scan) = scan_both(&base, &new, Scan { pdf: true, ..Scan::default() }, threads);
            let all = base_streams.len();
            let changed: Vec<usize> = (0..found.len()).filter(|&k| base_streams.iter().all(|b| base[b.start..b.start + b.len] != new[found[k].start..found[k].start + found[k].len])).collect();
            assert_eq!(changed.len(), 4);
            let (list, ..) = skipped((&base, &mut base_streams), (&new, &found), &changed, scan);
            let skips = read_skips(&list, &mut 0, &base, scan).unwrap();
            // The changed entries' counterparts are kept, the rest skipped in runs between them.
            assert!(skips.len() >= 3 && base_streams.len() < all, "{skips:?} {}", base_streams.len());
            for scan_threads in [1, 3] {
                let again = streams(&base, Scan { skips: true, ..scan }, scan_threads, None, &skips);
                assert_eq!(again.iter().map(key).collect::<Vec<_>>(), base_streams.iter().map(key).collect::<Vec<_>>());
            }
        }
    }

    // Versions 1 and 2 of the container layer (0x10, 0x30) are retired: the encoder writes 0x40
    // with flags, and a delta starting with either old tag is refused as unsupported, never
    // decoded.
    #[test]
    fn retired_container_tags_are_refused() {
        let base = [zip_entry_zlib(b"a.txt", &text(1, 4_000)), zip_entry_zlib(b"b.txt", &text(2, 4_000))].concat();
        let mut changed = text(2, 4_000);
        changed[100] ^= 1;
        let new = [zip_entry_zlib(b"a.txt", &text(1, 4_000)), zip_entry_zlib(b"b.txt", &changed)].concat();
        let delta = crate::encode(&base, &new);
        assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE);
        for tag in [0x10u8, 0x30] {
            let mut old = delta.clone();
            old[0] = tag;
            assert!(matches!(crate::decode(&base, &old), Err(crate::Error::UnsupportedVersion)), "{tag:#x}");
            assert!(crate::decoded_len(base.len(), &old).is_err(), "{tag:#x}");
        }
    }

    /// Manifest kinds and scan flags kept for later versions are refused as an unsupported
    /// version; a kind its scan flag does not allow stays corrupt.
    #[test]
    fn values_kept_for_later_versions_are_unsupported() {
        use super::{Kind, Scan, read_scan, read_usize, reserved};
        let base = [zip_entry_zlib(b"a.txt", &text(1, 4_000)), zip_entry_zlib(b"b.txt", &text(2, 4_000))].concat();
        let mut changed = text(2, 4_000);
        changed[100] ^= 1;
        let new = [zip_entry_zlib(b"a.txt", &text(1, 4_000)), zip_entry_zlib(b"b.txt", &changed)].concat();
        let delta = crate::encode(&base, &new);
        let (scan, mut pos) = read_scan(&delta).unwrap();
        assert!(!scan.zstd);
        for _ in 0..3 {
            read_usize(&delta, &mut pos).unwrap();
        }
        for (kind, error) in [(11, crate::Error::UnsupportedVersion), (255, crate::Error::UnsupportedVersion), (9, crate::Error::Corrupt)] {
            let mut bad = delta.clone();
            bad[pos] = kind;
            assert_eq!(crate::decode(&base, &bad), Err(error), "kind {kind}");
        }
        assert!(matches!(Scan::from_flags(512), Err(crate::Error::UnsupportedVersion)));
        assert!(Scan::from_flags(256).is_ok());
        // A piece's own bytes: libzstd release; corrections version and way (after the base
        // stream followed, and a PNG's one chunk size and zlib header); zlib tool and recipe flag.
        for (case, (kind, these, kept)) in [
            (Kind::Zstd, &[3, 1][..], false),
            (Kind::Zstd, &[3, 2], true),
            (Kind::Corrected, &[1, 0], false),
            (Kind::Corrected, &[3, 0], true),
            (Kind::Followed, &[5, 2, 1], false),
            (Kind::Followed, &[5, 2, 2], true),
            (Kind::CorrectedPng, &[2, 40, 0x78, 0x9c, 1], false),
            (Kind::CorrectedPng, &[2, 40, 0x78, 0x9c, 3], true),
            (Kind::FollowedPng, &[0, 2, 40, 0x78, 0x9c, 2, 2], true),
            (Kind::Zlib, &[6, 7], false),
            (Kind::Zlib, &[6, 14], true),
            (Kind::Zlib, &[6, 7, 1, 0x80, 0x80, 4], false),
            (Kind::Zlib, &[6, 7, 2, 0x80, 0x80, 4], true),
            (Kind::ZlibPng, &[2, 40, 0x78, 0x9c, 6, 15], true),
            (Kind::ZlibFollowed, &[0, 6, 7, 2], false),
            (Kind::ZlibFollowed, &[0, 6, 13], false),
            (Kind::ZlibFollowed, &[0, 6, 14], true),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(reserved(kind, these, 1000), kept, "case {case}: {these:?}");
        }
    }

    // The candidates are the signatures `may_start` accepts, gzip headers with names, comments
    // and extra fields included, at every kind of scan and near the data's end.
    #[test]
    fn candidates_are_where_streams_may_start() {
        use super::{Candidates, Scan, Signatures, may_start};
        let mut data = Vec::new();
        for (k, flags) in [0u8, 4, 8, 16, 24, 28, 2, 0x20, 30].into_iter().enumerate() {
            data.extend_from_slice(&[0x1f, 0x8b, 8, flags, 0, 0, 0, 0, 0, 3]);
            data.extend_from_slice(&[(k * 7) as u8, 0, b'n', b'a', b'm', b'e', 0, b'c', 0, 1, 2, 3, 4, 5]);
        }
        data.extend_from_slice(&zip_entry(b"a.txt", &text(1, 500)));
        data.extend_from_slice(b"PK\x03\x04\x14\x00\x00\x00\x00\x00");
        data.extend_from_slice(b"stream\r\n\x78\x9c..stream\n\x78\x01..stream\n\x00\x00 IDAT\x78\x9c IDAT\x00\x01");
        data.extend_from_slice(super::XZ_MAGIC);
        data.extend_from_slice(super::ZSTD_MAGIC);
        data.extend_from_slice(&[0x1f, 0x8b, 8, 8, 0, 0, 0, 0, 0, 3, b'x']);
        let scans = [Scan::default(), Scan { pdf: true, png: true, xz: true, zstd: true, ..Scan::default() }, Scan { png: true, ..Scan::default() }];
        for scan in scans {
            for cut in [data.len(), data.len() - 3, data.len() - 20, 40, 17] {
                let data = &data[..cut];
                let mut signatures = Signatures::new(data, scan);
                let mut want = Vec::new();
                let mut from = 0;
                while let Some(i) = signatures.at_or_after(from) {
                    if may_start(data, i, scan) {
                        want.push(i);
                    }
                    from = i + 1;
                }
                assert_eq!(Candidates::new(data, scan).collect::<Vec<_>>(), want, "{} {cut}", scan.flags());
            }
        }
    }

    // A base of nothing but gzip signatures with names that never end, and one of NULs between
    // names: the candidates are found in time and memory linear in the base (searched to its end
    // at each, the first would take about 10^12 steps), and a skip list over them reads back.
    #[test]
    fn candidates_of_a_hostile_base() {
        use super::{Candidates, Scan, read_skips};
        let named = [0x1f, 0x8b, 8, 8].repeat(1 << 19);
        assert_eq!(Candidates::new(&named, Scan::default()).count(), 0);
        // Extra fields of 64 KiB, then a name: NULs held for each candidate, at most 64 KiB's.
        let ended = [0x1f, 0x8b, 8, 12, 0, 0, 0, 0, 0, 3, 0xff, 0xff, 0].repeat(1 << 17);
        let want = (0..ended.len()).filter(|&i| ended[i..].starts_with(&[0x1f, 0x8b, 8]) && super::may_start(&ended, i, Scan::default())).count();
        assert!(want > 120_000, "{want}");
        assert_eq!(Candidates::new(&ended, Scan::default()).count(), want);
        // Every other candidate kept and the rest skipped from the 2,000th on (form 0); the first 1,000
        // skipped (form 1).
        let mut list = Vec::new();
        crate::write_varint(&mut list, 1000 << 1);
        list.extend_from_slice(&[1u8; 1000]);
        let ranges = read_skips(&list, &mut 0, &ended, Scan::default()).unwrap();
        assert_eq!(ranges.len(), 1001);
        assert_eq!(ranges.last().unwrap(), &(2000 * 13..ended.len()));
        let ranges = read_skips(&[2 << 1 | 1, 0, 0xe8, 7], &mut 0, &ended, Scan::default()).unwrap();
        assert_eq!(ranges, Vec::from_iter(core::iter::once(0..1000 * 13)));
    }

    // Damaged or hostile skip lists fail cleanly; a list skipping nothing, form 1 without runs or
    // with a run ending at the last candidate, and form 1 no shorter than form 0 are corrupt.
    #[test]
    fn skip_lists_read_back_or_fail() {
        use super::{Scan, read_skips};
        use crate::Error;
        let base = [zip_entry(b"a", &text(1, 300)), zip_entry(b"b", &text(2, 300)), zip_entry(b"c", &text(3, 300))].concat();
        let starts: Vec<usize> = super::Candidates::new(&base, Scan::default()).collect();
        assert_eq!(starts.len(), 3);
        let read = |list: &[u8]| read_skips(list, &mut 0, &base, Scan::default());
        let one = |r: core::ops::Range<usize>| Vec::from_iter(core::iter::once(r));
        // Form 0: none kept (all skipped); the middle one kept; an index past the last.
        assert_eq!(read(&[0]).unwrap(), one(starts[0]..base.len()));
        assert_eq!(read(&[1 << 1, 1]).unwrap(), [starts[0]..starts[1], starts[2]..base.len()]);
        assert_eq!(read(&[1 << 1, 2]).unwrap(), one(starts[0]..starts[2]));
        assert!(matches!(read(&[1 << 1, 3]), Err(Error::Corrupt)));
        assert!(matches!(read(&[2 << 1, 1, 1]), Err(Error::Corrupt)));
        // Form 0: the first kept; the first and the last kept; all kept (skipping nothing).
        assert_eq!(read(&[1 << 1, 0]).unwrap(), one(starts[1]..base.len()));
        assert_eq!(read(&[2 << 1, 0, 1]).unwrap(), one(starts[1]..starts[2]));
        assert!(matches!(read(&[3 << 1, 0, 0, 0]), Err(Error::Corrupt)));
        // Form 1: none (all kept); skipped from the first; runs to the end; past it; a later empty
        // run; kept, skipped, kept.
        assert!(matches!(read(&[1]), Err(Error::Corrupt)));
        assert!(matches!(super::skip_flips(&[1], &mut 0), Err(Error::Corrupt)));
        assert_eq!(read(&[1 << 1 | 1, 0]).unwrap(), one(starts[0]..base.len()));
        assert!(matches!(read(&[2 << 1 | 1, 1, 2]), Err(Error::Corrupt)));
        assert!(matches!(read(&[2 << 1 | 1, 1, 3]), Err(Error::Corrupt)));
        assert!(matches!(read(&[3 << 1 | 1, 1, 0, 1]), Err(Error::Corrupt)));
        assert_eq!(read(&[2 << 1 | 1, 1, 1]).unwrap(), one(starts[1]..starts[2]));
        // A count past the bytes left, and a count beyond any delta, allocate nothing.
        assert!(matches!(read(&[9 << 1, 1, 1]), Err(Error::Truncated)));
        assert!(read(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f]).is_err());
        assert!(read(&[1 << 1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1]).is_err());
    }

    #[cfg(feature = "corrections")]
    #[test]
    fn zip_entries_changed_and_unchanged() {
        let a = text(2, 50_000);
        let b = text(3, 80_000);
        let mut b2 = b.clone();
        b2[40_000] = b'!';
        let base = [zip_entry(b"a.txt", &a), zip_entry(b"b.txt", &b)].concat();
        let new = [
            zip_entry(b"a.txt", &a),
            zip_entry(b"b.txt", &b2),
            b"tail".to_vec(),
        ]
        .concat();
        let delta = crate::encode(&base, &new);
        // The unchanged entry is left compressed (level 3 skips: scan flag 256).
        assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE);
        assert_eq!(crate::read_varint(&delta[1..]).unwrap().0, 16 | 32 | super::Scan::SKIPS);
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
    }

    // A zip whose other entries did not change: level 2 leaves them compressed (scan flag 256),
    // the decoder passes over them, and a damaged header fails cleanly.
    #[test]
    fn unchanged_entries_stay_compressed() {
        let parts: Vec<Vec<u8>> = (0..12).map(|k| text(20 + k, 30_000)).collect();
        let mut changed = parts[5].clone();
        changed[10_000] = b'!';
        let zip_of = |five: &[u8]| -> Vec<u8> {
            parts.iter().enumerate().flat_map(|(k, p)| zip_entry_zlib(format!("{k}.txt").as_bytes(), if k == 5 { five } else { p })).collect()
        };
        let (base, new) = (zip_of(&parts[5]), zip_of(&changed));
        let delta = crate::encode_with(&base, &new, crate::Options::level(2));
        assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE);
        let (flags, _) = crate::read_varint(&delta[1..]).unwrap();
        assert!(flags & super::Scan::SKIPS != 0, "{flags}");
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
        // Level 3 writes them too, without weighing them; level 5 writes none.
        let other = crate::encode_with(&base, &new, crate::Options::level(3));
        assert!(crate::read_varint(&other[1..]).unwrap().0 & super::Scan::SKIPS != 0);
        assert_eq!(crate::decode(&base, &other).unwrap(), new);
        let other = crate::encode_with(&base, &new, crate::Options::level(5));
        assert_eq!(crate::read_varint(&other[1..]).unwrap().0 & super::Scan::SKIPS, 0);
        for i in 1..delta.len().min(48) {
            for flip in [1u8, 0x80, 0xff] {
                let mut bad = delta.clone();
                bad[i] ^= flip;
                if let Ok(out) = crate::decode(&base, &bad) {
                    assert_eq!(out.len(), crate::decoded_len(base.len(), &bad).unwrap());
                }
            }
        }
    }

    // Streams made by miniz_oxide: rebuilt from corrections.
    #[cfg(feature = "corrections")]
    #[test]
    fn damaged_container_deltas_fail_cleanly() {
        let old = text(4, 30_000);
        let mut new = old.clone();
        new[20_000] = b'%';
        let (base, target) = (gzip(&old, 9), gzip(&new, 9));
        let delta = crate::encode(&base, &target);
        assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE);
        assert!(matches!(delta[1], 16 | 48), "{}", delta[1]);
        for i in 1..delta.len() {
            for flip in [1u8, 0x80, 0xff] {
                let mut bad = delta.clone();
                bad[i] ^= flip;
                if let Ok(out) = crate::decode(&base, &bad) {
                    assert_eq!(out.len(), crate::decoded_len(base.len(), &bad).unwrap());
                }
            }
            assert!(crate::decode(&base, &delta[..i]).is_err(), "truncated at {i}");
        }
    }
    #[cfg(feature = "zstd")]
    #[test]
    fn zstd_high_frames_are_delta_coded_at_level_6_or_when_asked() {
        let old = text(9, 400_000);
        let mut new = old.clone();
        new.splice(7_000..7_000, b"an inserted line\n".iter().copied());
        new[300_000] = b'@';
        for (level, version) in [(20, ndelta_zstd::Libzstd::V1_5_7), (19, ndelta_zstd::Libzstd::V1_5_6), (16, ndelta_zstd::Libzstd::V1_5_7)] {
            let base = ndelta_zstd::compress_stream(&old, level, version).unwrap();
            let target = ndelta_zstd::compress_stream(&new, level, version).unwrap();
            let delta = crate::encode_one(&base, &target, crate::Options::level(6));
            assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE, "level {level}");
            let asked = crate::encode_one(&base, &target, crate::Options::level(4).zstd_high(true));
            assert_eq!(asked[0], super::CONTAINER_SCAN_BYTE, "level {level}");
            assert_eq!(crate::decode(&base, &asked).unwrap(), target);
            // Level 5 leaves them alone unless asked.
            let five = crate::encode_one(&base, &target, crate::Options::level(5));
            assert!(five.len() > 10 * delta.len(), "level {level}: {}", five.len());
            assert_eq!(crate::decode(&base, &five).unwrap(), target);
            assert!(delta.len() < 1_000, "level {level}: {}", delta.len());
            assert_eq!(crate::decode(&base, &delta).unwrap(), target);
            assert_eq!(crate::decoded_len(base.len(), &delta).unwrap(), target.len());
            // The default level leaves zstd frames alone, as does `Options::zstd(false)`.
            let quick = crate::encode(&base, &target);
            assert_eq!(crate::decode(&base, &quick).unwrap(), target);
            assert!(quick.len() > 10 * delta.len());
            let without = crate::encode_one(&base, &target, crate::Options::level(5).zstd(false));
            assert!(!matches!(without[0], super::CONTAINER_SCAN_BYTE));
            assert_eq!(crate::decode(&base, &without).unwrap(), target);
            for i in (1..delta.len()).step_by(11) {
                let mut bad = delta.clone();
                bad[i] ^= 0x5a;
                let _ = crate::decode(&base, &bad);
                assert!(crate::decode(&base, &delta[..i]).is_err(), "truncated at {i}");
            }
        }
        // The tool's default level rebuilds fast: expanded from level 2 (both releases).
        for version in [ndelta_zstd::Libzstd::V1_5_7, ndelta_zstd::Libzstd::V1_5_6] {
            let base = ndelta_zstd::compress_stream(&old, 3, version).unwrap();
            let target = ndelta_zstd::compress_stream(&new, 3, version).unwrap();
            for level in [2, 3] {
                let delta = crate::encode_one(&base, &target, crate::Options::level(level));
                assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE, "level {level} {version:?}");
                assert!(delta.len() < 1_000, "level {level}: {}", delta.len());
                assert_eq!(crate::decode(&base, &delta).unwrap(), target);
            }
        }
        // A frame the zstd tool did not write stays as it is.
        let other = ndelta_zstd::compress_stream(&old, 18, ndelta_zstd::Libzstd::V1_5_7).unwrap();
        let mut odd = other.clone();
        odd[4] = 0x00;
        let delta = crate::encode_one(&other, &odd, crate::Options::level(5));
        assert_eq!(crate::decode(&other, &delta).unwrap(), odd);
    }

    #[cfg(feature = "xz")]
    #[test]
    fn xz_contents_are_delta_coded_at_level_6_or_from_level_4_when_asked() {
        use super::{XzParams, xz_deflate};
        let old = text(7, 300_000);
        let mut new = old.clone();
        new.splice(5_000..5_000, b"an inserted line\n".iter().copied());
        new[200_000] = b'@';
        for params in [
            XzParams {
                preset: 0x86,
                check: 4,
                block_size: 0,
            },
            XzParams {
                preset: 3,
                check: 1,
                block_size: 64 << 10,
            },
        ] {
            let base = xz_deflate(&old, params, 2, (crate::limits::XZ_MEMORY, usize::MAX)).unwrap();
            let target = xz_deflate(&new, params, 2, (crate::limits::XZ_MEMORY, usize::MAX)).unwrap();
            let delta = crate::encode_one(&base, &target, crate::Options::level(4).xz_high(true));
            let xz = |d: &[u8]| d[0] == super::CONTAINER_SCAN_BYTE && crate::read_varint(&d[1..]).unwrap().0 & super::Scan::XZ != 0;
            assert!(xz(&delta), "{params:?}");
            assert!(xz(&crate::encode_one(&base, &target, crate::Options::level(5).xz_high(true))), "{params:?}");
            let six = crate::encode_one(&base, &target, crate::Options::level(6));
            assert!(xz(&six), "{params:?}");
            assert_eq!(crate::decode(&base, &six).unwrap(), target);
            // Levels 4 and 5 leave them alone unless asked (the stream unexpanded: a delta of
            // the compressed bytes, many times larger).
            for level in [4, 5] {
                let plain = crate::encode_one(&base, &target, crate::Options::level(level));
                assert!(!xz(&plain), "level {level} {params:?}");
                assert!(plain.len() > 5 * delta.len(), "level {level} {params:?}: {}", plain.len());
                assert_eq!(crate::decode(&base, &plain).unwrap(), target);
            }
            assert!(delta.len() < 2_000, "{params:?}: {}", delta.len());
            assert_eq!(crate::decode(&base, &delta).unwrap(), target);
            assert_eq!(
                crate::decoded_len(base.len(), &delta).unwrap(),
                target.len()
            );
            // The default level leaves xz streams alone.
            let quick = crate::encode(&base, &target);
            assert!(!xz(&quick));
            assert_eq!(crate::decode(&base, &quick).unwrap(), target);
            // So does `Options::xz(false)`, for receivers without the `xz` feature.
            let without = crate::encode_one(&base, &target, crate::Options::level(5).xz_high(true).xz(false));
            assert_ne!(without[0], super::CONTAINER_SCAN_BYTE);
            assert_eq!(crate::decode(&base, &without).unwrap(), target);
            for i in (1..delta.len()).step_by(7) {
                let mut bad = delta.clone();
                bad[i] ^= 0x5a;
                let _ = crate::decode(&base, &bad);
                assert!(crate::decode(&base, &delta[..i]).is_err(), "truncated at {i}");
            }
        }
    }
    // Streams made by miniz_oxide: rebuilt from corrections.
    #[cfg(feature = "corrections")]
    #[test]
    fn pdf_streams_are_delta_coded() {
        let pdf = |pages: &[Vec<u8>]| {
            let mut out = b"%PDF-1.5\n".to_vec();
            for (k, page) in pages.iter().enumerate() {
                let data = miniz_oxide::deflate::compress_to_vec_zlib(page, 6);
                out.extend_from_slice(
                    format!(
                        "{k} 0 obj << /Length {} /Filter /FlateDecode >>\nstream\r\n",
                        data.len()
                    )
                    .as_bytes(),
                );
                out.extend_from_slice(&data);
                out.extend_from_slice(b"\r\nendstream\nendobj\n");
            }
            out.extend_from_slice(b"%%EOF\n");
            out
        };
        let pages: Vec<Vec<u8>> = (0..4).map(|k| text(20 + k, 40_000)).collect();
        let mut changed = pages.clone();
        changed[2].splice(500..500, b"a new sentence ".iter().copied());
        let (base, new) = (pdf(&pages), pdf(&changed));
        let delta = crate::encode(&base, &new);
        // The unchanged pages' streams are left compressed (level 3 skips: scan flag 256).
        assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE);
        assert_eq!(crate::read_varint(&delta[1..]).unwrap().0, 2 | 16 | super::Scan::SKIPS);
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
        assert_eq!(crate::decoded_len(base.len(), &delta).unwrap(), new.len());
        let plain = crate::encode_one(&base, &new, crate::Options::default().containers(false));
        assert!(
            delta.len() * 5 < plain.len(),
            "{} vs {}",
            delta.len(),
            plain.len()
        );
        for i in (1..delta.len()).step_by(3) {
            let mut bad = delta.clone();
            bad[i] ^= 0x24;
            let _ = crate::decode(&base, &bad);
        }
    }

    /// A PNG of `rows` (each a filter byte and its pixels) with IDAT chunks of `chunk` bytes.
    fn png(rows: &[u8], chunk: usize) -> Vec<u8> {
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut put = |kind: &[u8], data: &[u8]| {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&super::crc32(&[kind, data]).to_be_bytes());
        };
        put(b"IHDR", &[0, 0, 1, 0, 0, 0, 1, 0, 8, 0, 0, 0, 0]);
        for part in miniz_oxide::deflate::compress_to_vec_zlib(rows, 6).chunks(chunk) {
            put(b"IDAT", part);
        }
        put(b"IEND", &[]);
        out
    }

    // Streams made by miniz_oxide: rebuilt from corrections.
    #[cfg(feature = "corrections")]
    #[test]
    fn png_image_data_is_delta_coded_through_its_chunks() {
        let rows = text(31, 120_000);
        let mut changed = rows.clone();
        changed[60_000..60_040].copy_from_slice(&[7; 40]);
        let (base, new) = (png(&rows, 8192), png(&changed, 8192));
        let delta = crate::encode(&base, &new);
        assert_eq!(&delta[..2], &[super::CONTAINER_SCAN_BYTE, 4 | 16 | 32]);
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
        let plain = crate::encode_one(&base, &new, crate::Options::default().containers(false));
        assert!(delta.len() * 5 < plain.len(), "{} vs {}", delta.len(), plain.len());
        for i in (1..delta.len()).step_by(3) {
            let mut bad = delta.clone();
            bad[i] ^= 0x24;
            let _ = crate::decode(&base, &bad);
        }
    }

    #[test]
    fn png_with_a_wrong_crc_keeps_its_chunks() {
        let rows = text(32, 60_000);
        let mut changed = rows.clone();
        changed[30_000] ^= 1;
        let base = png(&rows, 4096);
        let mut new = png(&changed, 4096);
        let at = ndelta_memmem::find(&new, b"IDAT").unwrap() + 4 + 4096;
        new[at] ^= 0xff;
        let delta = crate::encode(&base, &new);
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
    }

    #[test]
    fn idat_sizes_roundtrip() {
        for sizes in [vec![5], vec![8192, 8192, 100], vec![10, 20, 30], vec![7, 7], vec![125; 71]] {
            let mut out = Vec::new();
            super::write_idat_sizes(&mut out, &sizes);
            let mut pos = 0;
            let read = super::read_idat_sizes(&out, &mut pos, 100).unwrap();
            assert_eq!(read.iter().collect::<Vec<_>>(), sizes);
            assert_eq!((read.count(), read.total()), (sizes.len(), Some(sizes.iter().sum())));
            assert_eq!(pos, out.len());
        }
    }

    #[cfg(feature = "std")]
    static IDAT_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The PNG chunk reads of `run` scanning `data` (see `IDAT_WATCH`).
    #[cfg(feature = "std")]
    fn steps_on(data: &[u8], run: &dyn Fn(&[u8])) -> usize {
        use core::sync::atomic::Ordering::Relaxed;
        super::IDAT_WATCH.store(data.as_ptr() as usize, Relaxed);
        super::IDAT_STEPS.store(0, Relaxed);
        run(data);
        let steps = super::IDAT_STEPS.load(Relaxed);
        super::IDAT_WATCH.store(0, Relaxed);
        steps
    }

    /// Consecutive 0-byte `IDAT` chunks must scan in linear time in both `Candidates` and
    /// `streams` (and during `decode_with` with a skip-list delta), whether or not their CRC
    /// starts with a valid zlib header.
    #[cfg(feature = "std")]
    #[test]
    fn zero_byte_idat_chunks_scan_linearly() {
        type Runner<'a> = (&'static str, &'a dyn Fn(&[u8]));
        let _guard = IDAT_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let scan = super::Scan::from_flags(super::Scan::PNG | super::Scan::SKIPS).unwrap();
        // Minimal skip-list container delta (`flags = PNG | SKIPS`, `new_len = 16`, 1 entry,
        // skip list keeping candidate 0 only: `form 0, count 1, idx 0` = `[0x02, 0x00]`,
        // truncated inner delta). Reaches `Candidates` before failing.
        let skip_delta = [super::CONTAINER_SCAN_BYTE, 0x84, 0x02, 16, 1, 0, 1, 0, 0, 0x02, 0x00, 0x50];
        for chunk in [b"\x00\x00\x00\x00IDAT\x00\x00\x00\x00", b"\x00\x00\x00\x00IDAT\x78\x9c\x00\x00"] {
            let small: Vec<u8> = chunk.iter().copied().cycle().take(chunk.len() * 256).collect();
            let large: Vec<u8> = chunk.iter().copied().cycle().take(chunk.len() * 2048).collect();
            let runs: [Runner<'_>; 3] = [
                ("candidates", &|d| { let _ = super::Candidates::new(d, scan).count(); }),
                ("streams", &|d| { let _ = super::streams(d, scan, 1, None, &[]); }),
                ("decode_with", &|d| { let _ = crate::decode_with(d, &skip_delta, crate::DecodeOptions::new().max_output(64)); }),
            ];
            for (name, measure) in runs {
                let s_small = steps_on(&small, measure);
                let s_large = steps_on(&large, measure);
                assert!(s_small > 0 && s_small <= 3 * 256, "{name}: small steps = {s_small}");
                // 8x input size: linear is 8x, O(N^2) would be ~64x.
                assert!(s_large <= 10 * s_small, "{name}: steps grew superlinearly ({s_small} -> {s_large})");
            }
        }
    }

    /// Consecutive `>= 2`-byte `IDAT` chunks starting with a valid zlib header (`78 9c`) must
    /// scan in linear time in `streams` (single- and multi-threaded) and `decode_with`, without
    /// changing `Candidates` positions or streams found on valid PNGs (even 2-byte-chunked PNGs or
    /// a bogus `IDAT` right before a real PNG's `IDAT`s).
    #[cfg(feature = "std")]
    #[test]
    fn two_byte_zlib_idat_chunks_scan_linearly() {
        type Runner<'a> = (&'static str, &'a dyn Fn(&[u8]));
        let _guard = IDAT_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let scan = super::Scan::from_flags(super::Scan::PNG).unwrap();
        // Minimal 9-byte `flags = PNG | zlib` container delta with truncated inner delta (reaches
        // `streams(base)` in `decode_body` before failing).
        let delta = [super::CONTAINER_SCAN_BYTE, 12, 64, 1, 0, 3, 0, 0, 0x50];
        let cases: &[(&str, &[u8])] = &[
            ("2B_78_9c_stored_bad_nlen", b"\x00\x00\x00\x02IDAT\x78\x9c\x00\x00\x00\x00"),
            ("3B_78_9c_btype3", b"\x00\x00\x00\x03IDAT\x78\x9c\x06\x00\x00\x00\x00"),
            ("3B_78_9c_fixed_corrupt", b"\x00\x00\x00\x03IDAT\x78\x9c\x02\x00\x00\x00\x00"),
            ("3B_78_9c_fixed_literals", b"\x00\x00\x00\x03IDAT\x78\x9c\x12\x00\x00\x00\x00"),
            ("4B_78_9c_fixed_early_end", b"\x00\x00\x00\x04IDAT\x78\x9c\x03\x00\x00\x00\x00\x00"),
            ("7B_78_9c_stored_len_65535", b"\x00\x00\x00\x07IDAT\x78\x9c\x00\xff\xff\x00\x00\x00\x00\x00\x00"),
        ];
        for &(label, chunk) in cases {
            let small: Vec<u8> = chunk.iter().copied().cycle().take(chunk.len() * 256).collect();
            let large: Vec<u8> = chunk.iter().copied().cycle().take(chunk.len() * 2048).collect();
            assert_eq!(super::Candidates::new(&small, scan).count(), 256, "{label}");
            assert_eq!(super::Candidates::new(&large, scan).count(), 2048, "{label}");
            let runs: [Runner<'_>; 2] = [
                ("streams", &|d| { assert!(super::streams(d, scan, 1, None, &[]).is_empty()); }),
                ("decode_with", &|d| { let _ = crate::decode_with(d, &delta, crate::DecodeOptions::new().max_output(64)); }),
            ];
            for (name, measure) in runs {
                let s_small = steps_on(&small, measure);
                let s_large = steps_on(&large, measure);
                assert!(s_small > 0, "{label}/{name}: zero steps");
                // 8x input size: linear is ~8x, O(N^2) would be ~64x.
                assert!(s_large <= 10 * s_small, "{label}/{name}: steps grew superlinearly ({s_small} -> {s_large})");
            }
        }
        // Truncated chain tail: failed run is also cached so every chunk in the chain is walked once.
        {
            let chunk = b"\x00\x00\x00\x07IDAT\x78\x9c\x00\xff\xff\x00\x00\x00\x00\x00\x00";
            let trunc_tail = b"\x00\x01\x00\x00IDAT\x78\x9c";
            let make = |k| {
                let mut v: Vec<u8> = chunk.iter().copied().cycle().take(chunk.len() * k).collect();
                v.extend_from_slice(trunc_tail);
                v
            };
            let s_small = steps_on(&make(256), &|d| assert!(super::streams(d, scan, 1, None, &[]).is_empty()));
            let s_large = steps_on(&make(2048), &|d| assert!(super::streams(d, scan, 1, None, &[]).is_empty()));
            assert!(s_large <= 10 * s_small, "truncated chain grew superlinearly ({s_small} -> {s_large})");
        }
        // Parallel `found_ahead` (>= 64 KiB, threads = 4) shares `IdatRun` and stays linear.
        {
            let chunk = b"\x00\x00\x00\x07IDAT\x78\x9c\x00\xff\xff\x00\x00\x00\x00\x00\x00";
            let par: Vec<u8> = chunk.iter().copied().cycle().take(chunk.len() * 4096).collect();
            assert!(par.len() >= super::PARALLEL_SCAN);
            let steps = steps_on(&par, &|d| assert!(super::streams(d, scan, 4, None, &[]).is_empty()));
            // At most 4 threads racing once + O(1) lookup per chunk (~4 * 4096 + 4096 << 4096^2 / 2).
            assert!(steps <= 12 * 4096, "parallel IDAT scan steps = {steps}");
        }
        // Identity on valid PNGs: a PNG split into 2-byte IDAT chunks, and a bogus 2-byte IDAT
        // immediately followed by a real PNG's IDATs, still yield the exact same streams.
        let plain = text(61, 4_000);
        let raw = ndelta_deflate::zlib::deflate(&plain, ndelta_deflate::zlib::Settings::default());
        let zlib = [&[0x78u8, 0x9c][..], &raw[..], &super::adler32(&plain).to_be_bytes()[..]].concat();
        let mut two_byte_png = Vec::new();
        for part in zlib.chunks(2) {
            two_byte_png.extend_from_slice(&u32::try_from(part.len()).unwrap().to_be_bytes());
            two_byte_png.extend_from_slice(b"IDAT");
            two_byte_png.extend_from_slice(part);
            two_byte_png.extend_from_slice(&super::crc32(&[b"IDAT", part]).to_be_bytes());
        }
        let found = super::streams(&two_byte_png, scan, 1, None, &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].plain, plain);
        let bogus = b"\x00\x00\x00\x02IDAT\x78\x9c\x00\x00\x00\x00";
        let glued = [&bogus[..], &two_byte_png[..]].concat();
        let found_glued = super::streams(&glued, scan, 1, None, &[]);
        assert_eq!(found_glued.len(), 1);
        assert_eq!(found_glued[0].start, bogus.len());
        assert_eq!(found_glued[0].plain, plain);
    }

    /// B-5 adversarial layouts: truncated IDAT prefix (`5a`), nested IDATs inside an outer IDAT
    /// (`5b`), converging nested IDATs sharing a long 0-byte IDAT tail, and parallel `found_ahead`
    /// with nested IDATs must all execute strictly linearly (`steps <= c * data.len()`).
    #[cfg(feature = "std")]
    #[test]
    fn idat_table_linear_on_adversarial_layouts() {
        let _guard = IDAT_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let scan = super::Scan { png: true, ..super::Scan::default() };
        let chunk_2b = b"\x00\x00\x00\x02IDAT\x78\x9c\x00\x00\x00\x00";
        let chunk_3b = b"\x00\x00\x00\x03IDAT\x78\x9c\x12\x00\x00\x00\x00";

        // 5a: truncated IDAT prefix followed by K 2-byte / 3-byte IDAT chunks.
        for &(label, chunk) in &[("5a_2b", &chunk_2b[..]), ("5a_3b", &chunk_3b[..])] {
            let make = |k| {
                let mut v = b"\x01\x00\x00\x00IDAT\x78\x9c\x00\x00\x00\x00".to_vec();
                for _ in 0..k {
                    v.extend_from_slice(chunk);
                }
                v
            };
            let small = make(256);
            let large = make(2048);
            let s_small = steps_on(&small, &|d| assert!(super::streams(d, scan, 1, None, &[]).is_empty()));
            let s_large = steps_on(&large, &|d| assert!(super::streams(d, scan, 1, None, &[]).is_empty()));
            assert!(s_large <= 10 * s_small, "{label}: superlinear ({s_small} -> {s_large})");
            assert!(s_large <= 2 * large.len(), "{label}: steps {s_large} > 2 * len {}", large.len());
        }

        // 5b: outer IDAT chunk wrapping K inner IDAT chunks (serial + parallel >= 64 KiB).
        for &(label, chunk) in &[("5b_2b", &chunk_2b[..]), ("5b_3b", &chunk_3b[..])] {
            let make = |k| {
                let mut inner = vec![0x78, 0x9c, 0x07, 0x00];
                for _ in 0..k {
                    inner.extend_from_slice(chunk);
                }
                let mut v = Vec::new();
                v.extend_from_slice(&u32::try_from(inner.len()).unwrap().to_be_bytes());
                v.extend_from_slice(b"IDAT");
                v.extend_from_slice(&inner);
                v.extend_from_slice(&[0; 4]);
                v
            };
            let small = make(256);
            let large = make(2048);
            let s_small = steps_on(&small, &|d| assert!(super::streams(d, scan, 1, None, &[]).is_empty()));
            let s_large = steps_on(&large, &|d| assert!(super::streams(d, scan, 1, None, &[]).is_empty()));
            assert!(s_large <= 10 * s_small, "{label}: superlinear ({s_small} -> {s_large})");
            assert!(s_large <= 2 * large.len(), "{label}: steps {s_large} > 2 * len {}", large.len());
            // Parallel `found_ahead` (>= 64 KiB, threads = 4) with nested outer IDAT + trailing chain.
            let mut par = make(4600);
            for _ in 0..512 {
                par.extend_from_slice(chunk);
            }
            assert!(par.len() >= super::PARALLEL_SCAN);
            let s_par = steps_on(&par, &|d| assert!(super::streams(d, scan, 4, None, &[]).is_empty()));
            assert!(s_par <= 2 * par.len(), "{label}_par: steps {s_par} > 2 * len {}", par.len());
        }

        // Converging nested IDATs: K nested outer candidates all ending at the exact same offset T,
        // where T starts a chain of M IDAT chunks (both 0-byte and non-empty, including >= 64 KiB
        // on threads 1, 2, 4, 8 so `found_ahead` runs).
        for (label, tail) in [("empty_tail", &b"\x00\x00\x00\x00IDAT\x00\x00\x00\x00"[..]), ("nonempty_tail", &b"\x00\x00\x00\x02IDAT\x00\x00\x00\x00\x00\x00"[..])] {
            let make = |k: usize, m: usize| {
                let stride = 12usize;
                let tail_at = k * stride + 8;
                let mut v = vec![0u8; tail_at];
                for j in 0..k {
                    let at = j * stride;
                    let len = tail_at - (at + 12);
                    v[at..at + 4].copy_from_slice(&u32::try_from(len).unwrap().to_be_bytes());
                    v[at + 4..at + 8].copy_from_slice(b"IDAT");
                    v[at + 8] = 0x78;
                    v[at + 9] = 0x9c;
                }
                for _ in 0..m {
                    v.extend_from_slice(tail);
                }
                v
            };
            let small = make(64, 256);
            let large = make(512, 2048);
            let s_small = steps_on(&small, &|d| assert!(super::streams(d, scan, 1, None, &[]).is_empty()));
            let s_large = steps_on(&large, &|d| assert!(super::streams(d, scan, 1, None, &[]).is_empty()));
            assert!(s_large <= 10 * s_small, "converging {label}: superlinear ({s_small} -> {s_large})");
            assert!(s_large <= 2 * large.len(), "converging {label}: steps {s_large} > 2 * len {}", large.len());
            let par = make(2_000, 4_000);
            assert!(par.len() >= super::PARALLEL_SCAN);
            for threads in [1, 2, 4, 8] {
                let s_par = steps_on(&par, &|d| assert!(super::streams(d, scan, threads, None, &[]).is_empty()));
                assert!(s_par <= 2 * par.len(), "converging {label} threads={threads}: steps {s_par} > 2 * len {}", par.len());
            }
        }
    }

    /// Straightforward reference implementation of the `FORMAT.md` PNG IDAT scan rule (no caching,
    /// no precomputed table): differential oracle for [`super::streams`] and [`super::Candidates`].
    #[cfg(feature = "std")]
    #[allow(clippy::too_many_lines)]
    #[test]
    fn idat_table_matches_format_md_reference() {
        let _guard = IDAT_TEST_LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let ref_png_at = |data: &[u8], i: usize, limit: usize| -> Option<(usize, usize, Vec<u8>)> {
            let mut at = i.checked_sub(4)?;
            let first_len = usize::try_from(u32::from_be_bytes(*data.get(at..)?.first_chunk()?)).ok()?;
            if first_len < 2 || !data.get(i + 4..i + 6).is_some_and(|h| super::zlib_header(h[0], h[1])) {
                return None;
            }
            let mut joined = Vec::new();
            while data.get(at + 4..at + 8) == Some(b"IDAT") {
                let len = usize::try_from(u32::from_be_bytes(*data.get(at..)?.first_chunk()?)).ok()?;
                let next = (at + 8).checked_add(len)?.checked_add(4).filter(|&e| e <= data.len())?;
                joined.extend_from_slice(&data[at + 8..at + 8 + len]);
                at = next;
            }
            if joined.len() < 6 + super::MIN_STREAM || !super::zlib_header(joined[0], joined[1]) {
                return None;
            }
            let (used, plain) = super::inflate(&joined[2..], limit, None, &mut false)?;
            (used + 6 == joined.len()).then_some((i - 4, at, plain))
        };
        let ref_streams = |data: &[u8]| -> Vec<(usize, usize, Vec<u8>)> {
            let (stream_max, max_plain) = super::limits(super::Scan { png: true, ..super::Scan::default() });
            let mut out = Vec::new();
            let mut total = 0usize;
            let mut i = 0usize;
            while i < data.len() && total < max_plain {
                if data[i..].starts_with(b"IDAT") {
                    let left = max_plain - total;
                    if let Some((start, end, plain)) = ref_png_at(data, i, stream_max.min(left)) {
                        total += plain.len();
                        out.push((start, end - start, plain));
                        i = end;
                        continue;
                    }
                }
                i += 1;
            }
            out
        };
        let ref_cands = |data: &[u8]| -> Vec<usize> {
            (0..data.len())
                .filter(|&i| {
                    data[i..].starts_with(b"IDAT")
                        && data.get(i + 4..i + 6).is_some_and(|h| super::zlib_header(h[0], h[1]))
                })
                .collect()
        };

        let scan = super::Scan { png: true, ..super::Scan::default() };
        let check = |label: &str, data: &[u8]| {
            assert_eq!(super::Candidates::new(data, scan).collect::<Vec<_>>(), ref_cands(data), "{label} cands");
            let want = ref_streams(data);
            for threads in [1, 4] {
                let got: Vec<_> = super::streams(data, scan, threads, None, &[])
                    .into_iter()
                    .filter(|s| s.kind == super::Kind::Png)
                    .map(|s| (s.start, s.len, s.plain))
                    .collect();
                assert_eq!(got, want, "{label} streams (threads={threads})");
            }
        };

        // Build a couple of valid multi-chunk zlib streams for embedding in adversarial/random inputs.
        let p1 = text(71, 600);
        let z1 = [&[0x78u8, 0x9c][..], &ndelta_deflate::zlib::deflate(&p1, ndelta_deflate::zlib::Settings::default()), &super::adler32(&p1).to_be_bytes()].concat();
        let p2 = text(72, 1200);
        let z2 = [&[0x78u8, 0x9c][..], &ndelta_deflate::zlib::deflate(&p2, ndelta_deflate::zlib::Settings::default()), &super::adler32(&p2).to_be_bytes()].concat();
        let make_idat = |parts: &[&[u8]]| -> Vec<u8> {
            let mut out = Vec::new();
            for part in parts {
                out.extend_from_slice(&u32::try_from(part.len()).unwrap().to_be_bytes());
                out.extend_from_slice(b"IDAT");
                out.extend_from_slice(part);
                out.extend_from_slice(&[0xaa, 0xbb, 0xcc, 0xdd]);
            }
            out
        };

        // 1. Valid PNG nested inside a bogus outer IDAT chunk (both single-chunk and multi-chunk).
        let valid_multi = make_idat(&[&z1[..2], b"", b"", &z1[2..10], &z1[10..]]);
        let mut nested_valid = Vec::new();
        let outer_payload = [&[0x78u8, 0x9c, 0x07, 0x00][..], &valid_multi].concat();
        nested_valid.extend_from_slice(&make_idat(&[&outer_payload]));
        check("nested_valid_inside_bad_outer", &nested_valid);

        // 2. Valid PNG nested inside a 2-chunk outer IDAT whose second chunk is valid_multi's tail (converging!).
        let valid_tail = make_idat(&[&z1[10..]]);
        let mut converging_valid = Vec::new();
        let prefix_part = make_idat(&[&z1[..10]]);
        let outer_len = 4 + prefix_part.len();
        converging_valid.extend_from_slice(&u32::try_from(outer_len).unwrap().to_be_bytes());
        converging_valid.extend_from_slice(b"IDAT");
        converging_valid.extend_from_slice(&[0x78, 0x9c, 0x12, 0x00]);
        converging_valid.extend_from_slice(&prefix_part);
        converging_valid.extend_from_slice(&[0; 4]);
        converging_valid.extend_from_slice(&valid_tail);
        check("converging_valid_outer_and_inner", &converging_valid);

        // 3. Truncated prefix + valid multi-chunk PNG + truncated tail after another valid PNG.
        let mut trunc_mix = b"\x01\x00\x00\x00IDAT\x78\x9c\x00\x00\x00\x00".to_vec();
        trunc_mix.extend_from_slice(&valid_multi);
        trunc_mix.extend_from_slice(b"XXXX");
        trunc_mix.extend_from_slice(&make_idat(&[&z2[..5], &z2[5..]]));
        trunc_mix.extend_from_slice(b"\x00\x01\x00\x00IDAT\x78\x9c");
        check("trunc_prefix_and_tail_mix", &trunc_mix);

        // 4. 0-byte / 1-byte leading IDATs + overlapping length/CRC + stored-block PNGs.
        let stored_png = make_idat(&[&z1]);
        let mut edge = Vec::new();
        edge.extend_from_slice(b"IDAT\x78\x9c"); // i < 4
        edge.extend_from_slice(&make_idat(&[b"", &[0x78], &z1[..2], b"", &z1[2..]]));
        edge.extend_from_slice(&stored_png);
        check("edge_short_and_i_lt_4", &edge);

        // 5. Pseudo-random soup of valid chunks, bogus chunks, 0-byte chunks, truncated headers,
        // nested wrappers, and noise (64 seeds).
        let mut rng = 0x517c_c1b7_2722_0a95u64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for seed in 0..64 {
            let mut buf = Vec::new();
            let pieces = 4 + (next() as usize % 20);
            for _ in 0..pieces {
                match next() % 9 {
                    0 => buf.extend_from_slice(&make_idat(&[&z1[..2], b"", &z1[2..]])),
                    1 => buf.extend_from_slice(&make_idat(&[&z2])),
                    2 => buf.extend_from_slice(b"\x00\x00\x00\x02IDAT\x78\x9c\x00\x00\x00\x00"),
                    3 => buf.extend_from_slice(b"\x00\x00\x00\x03IDAT\x78\x9c\x12\x00\x00\x00\x00"),
                    4 => buf.extend_from_slice(b"\x00\x00\x00\x00IDAT\x00\x00\x00\x00"),
                    5 => buf.extend_from_slice(b"\x00\x00\x00\x01IDAT\x78\x9c\x00\x00\x00"),
                    6 => buf.extend_from_slice(b"\x00\x10\x00\x00IDAT\x78\x9c\x01\x02"),
                    7 => {
                        // Wrap current buffer inside an outer IDAT with a zlib header.
                        let inner = core::mem::take(&mut buf);
                        let mut payload = vec![0x78, 0x9c, (next() & 0xff) as u8, (next() & 0xff) as u8];
                        payload.extend_from_slice(&inner);
                        buf = make_idat(&[&payload]);
                    }
                    _ => {
                        let n = (next() as usize) % 7;
                        for _ in 0..n {
                            buf.push((next() & 0xff) as u8);
                        }
                    }
                }
            }
            check(&format!("rand_{seed}"), &buf);
        }
    }

    /// A stray 1-byte `IDAT` chunk whose 4-byte CRC starts with a zlib header (`78 9c`) is still
    /// a skip-list candidate (matching `b146b444` / `FORMAT.md`) while `idat_chunks` rejects it as
    /// a stream, so `b146b444` skip-list deltas (`04 00 02` keeping candidates 0 and 3) encode and
    /// decode identically.
    #[cfg(feature = "corrections")]
    #[test]
    fn stray_one_byte_idat_matches_v1_skip_list() {
        let r1 = text(51, 30_000);
        let mut r1_ed = r1.clone();
        r1_ed[10_000] ^= 1;
        let r2 = text(52, 30_000);
        let r3 = text(53, 30_000);
        let mut r3_ed = r3.clone();
        r3_ed[10_000] ^= 1;
        let p1 = png(&r1, 4096);
        let p1_ed = png(&r1_ed, 4096);
        let stray = b"\x00\x00\x00\x01IDAT\x78\x9c\x00\x00\x00\x00\x00\x00\x00IEND\xae\x42\x60\x82";
        let p2 = png(&r2, 4096);
        let p3 = png(&r3, 4096);
        let p3_ed = png(&r3_ed, 4096);
        let base = [&p1[..], stray, &p2, &p3].concat();
        let new = [&p1_ed[..], stray, &p2, &p3_ed].concat();

        let png_scan = super::Scan::from_flags(super::Scan::PNG).unwrap();
        assert_eq!(super::Candidates::new(&base, png_scan).count(), 4);
        assert_eq!(super::streams(&base, png_scan, 1, None, &[]).len(), 3);

        let delta = crate::encode(&base, &new);
        assert_eq!(delta[0], super::CONTAINER_SCAN_BYTE);
        let (flags, mut pos) = crate::read_varint(&delta[1..]).unwrap();
        pos += 1;
        assert_ne!(flags & super::Scan::SKIPS, 0, "expected skip list in delta");
        let (_new_len, n) = crate::read_varint(&delta[pos..]).unwrap();
        pos += n;
        let (count, n) = crate::read_varint(&delta[pos..]).unwrap();
        pos += n;
        for _ in 0..count {
            let (_, n) = crate::read_varint(&delta[pos..]).unwrap();
            pos += n;
            pos += 1; // kind byte
            let (_, n) = crate::read_varint(&delta[pos..]).unwrap();
            pos += n;
            let (_, n) = crate::read_varint(&delta[pos..]).unwrap();
            pos += n;
        }
        // Form 0, 2 kept candidates: index 0 and index 3 (delta 3 - 0 - 1 = 2) -> [0x04, 0x00, 0x02].
        assert_eq!(&delta[pos..pos + 3], &[0x04, 0x00, 0x02]);
        assert_eq!(crate::decode(&base, &delta).unwrap(), new);
    }

    /// PNGs whose first `IDAT` chunk has 0 or 1 bytes (splitting the 2-byte zlib header) are not
    /// expanded as PNG streams and round-trip losslessly as raw bytes; a 0-byte `IDAT` followed by
    /// a `>= 2`-byte `IDAT` holding the zlib header scans cleanly at the second chunk.
    #[test]
    fn short_first_idat_pngs_round_trip_as_raw_bytes() {
        let make_png = |rows: &[u8], splits: &[usize]| -> Vec<u8> {
            let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
            let mut put = |kind: &[u8], data: &[u8]| {
                out.extend_from_slice(&(data.len() as u32).to_be_bytes());
                out.extend_from_slice(kind);
                out.extend_from_slice(data);
                out.extend_from_slice(&super::crc32(&[kind, data]).to_be_bytes());
            };
            put(b"IHDR", &[0, 0, 1, 0, 0, 0, 1, 0, 8, 0, 0, 0, 0]);
            let z = miniz_oxide::deflate::compress_to_vec_zlib(rows, 6);
            let mut at = 0;
            for &len in splits {
                put(b"IDAT", &z[at..at + len]);
                at += len;
            }
            put(b"IDAT", &z[at..]);
            put(b"IEND", &[]);
            out
        };
        let rows = text(61, 8000);
        let mut edited = rows.clone();
        edited[1000] ^= 1;
        let png_scan = super::Scan::from_flags(super::Scan::PNG).unwrap();

        for splits in [&[1usize][..], &[0, 1][..]] {
            let base = make_png(&rows, splits);
            let new = make_png(&edited, splits);
            assert!(super::streams(&base, png_scan, 1, None, &[]).is_empty(), "splits {splits:?} must not scan as PNG");
            for level in [2, 3, 5] {
                let delta = crate::encode_with(&base, &new, crate::Options::level(level));
                assert_eq!(crate::decode(&base, &delta).unwrap(), new);
            }
        }
        // Leading 0-byte IDAT followed by a >= 2-byte IDAT holding the full zlib stream scans at chunk 2.
        let base_zero = make_png(&rows, &[0]);
        let new_zero = make_png(&edited, &[0]);
        assert_eq!(super::streams(&base_zero, png_scan, 1, None, &[]).len(), 1);
        for level in [2, 3, 5] {
            let delta = crate::encode_with(&base_zero, &new_zero, crate::Options::level(level));
            assert_eq!(crate::decode(&base_zero, &delta).unwrap(), new_zero);
        }
    }

    /// A base of 2^26 + 1 empty IDAT chunks (768 MiB): its chunk index cannot be held on 32-bit
    /// targets, so no container is coded against it, no stream found either side (the base's
    /// scan failed, its streams were taken as none while the new data's PNG streams set the
    /// flag, and the decoder, scanning the base the same way, refused the delta as too large;
    /// council round 15, Sol S1). 2 GB: run alone (`--ignored`).
    #[cfg(target_pointer_width = "32")]
    #[test]
    #[ignore = "2 GB: run alone"]
    fn bases_whose_png_chunks_cannot_be_held_are_not_scanned_for_images() {
        let mut base = vec![0u8; 8 + 12 * ((1 << 26) + 1)];
        base[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        for chunk in base[8..].as_chunks_mut::<12>().0 {
            chunk[4..8].copy_from_slice(b"IDAT");
        }
        let new = png(&text(31, 120_000), 8192);
        let (found, base_streams, scan) = super::scan_both(&base, &new, super::Scan { png: true, ..Default::default() }, 1);
        assert!(found.is_empty() && base_streams.is_empty(), "{} streams, PNG flag {}", found.len(), scan.png);
    }

    /// Every growth of a decode failed in turn, as on a 32-bit target out of room: on this thread
    /// (the count reservations of `crate::room` and `held` too) and, a growth at a time, on each
    /// worker the decode starts. Each decode gives its data back or `TooLarge`, never other output,
    /// another error or a panic (council round 16, Opus O2: the reservations and the workers were
    /// not reached). A zip of texts, data coded in segments, a text at level 5.
    #[cfg(feature = "std")]
    #[test]
    fn failed_growths_anywhere_give_the_data_or_too_large() {
        use crate::grow::faults;
        let (t1, t2) = (text(1, 300_000), text(2, 300_000));
        let mut t1b = t1.clone();
        t1b.splice(1000..1000, *b"inserted words ");
        let zips = (
            [zip_entry_zlib(b"a.txt", &t1), zip_entry_zlib(b"b.txt", &t2)].concat(),
            [zip_entry_zlib(b"a.txt", &t1b), zip_entry_zlib(b"b.txt", &t2)].concat(),
        );
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let noise: Vec<u8> = (0..(3usize << 20))
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x.to_le_bytes()[0]
            })
            .collect();
        let mut changed = noise.clone();
        changed.splice(1 << 20..1 << 20, noise[..5000].iter().copied());
        let cases = [(zips.0, zips.1, crate::Options::level(3)), (noise, changed, crate::Options::level(1).threads(2)), (t1, t1b, crate::Options::level(5))];
        let four = crate::DecodeOptions::default().threads(4);
        for (case, (base, new, options)) in cases.into_iter().enumerate() {
            let delta = crate::encode_with(&base[..], &new, options);
            faults::fail(usize::MAX);
            assert_eq!(crate::decode_with(&base[..], &delta, four).as_ref(), Ok(&new));
            // (Data coded in segments grows on the workers only.)
            let (seen, _) = faults::seen();
            for k in 0..seen {
                faults::fail(k);
                let r = crate::decode_with(&base[..], &delta, four);
                faults::fail(usize::MAX);
                assert!(r.as_ref() == Ok(&new) || r == Err(crate::Error::TooLarge), "case {case}: growth {k} of {seen}: {:?}", r.map(|d| d.len()));
            }
            for k in 0..32 {
                faults::fail_workers(k);
                let r = crate::decode_with(&base[..], &delta, four);
                faults::fail_workers(usize::MAX);
                assert!(r.as_ref() == Ok(&new) || r == Err(crate::Error::TooLarge), "case {case}: growth {k} of each worker: {:?}", r.map(|d| d.len()));
            }
        }
    }
}

/// Research (`ndelta_knobs`): each rebuilt piece's model inputs as the encoder priced them (printed in
/// the manifest's order with `NDT_PIECEPRINT=1`), and each decoded piece's time.
#[cfg(ndelta_knobs)]
pub(crate) mod research {
    use super::{Deflating, Kind};

    /// Research (`NDT_RESIDPRINT=1`, hist round 45): a coded container pass's residual check:
    /// whether it expanded PNG images and kept skip ranges, the compressed bytes and count of the
    /// changed streams it could expand (before their analysis), and its delta's size (the layer's
    /// header and the inner delta, then the inner delta alone).
    pub(crate) fn print_residual((png, skips): (bool, bool), (compressed, streams): (usize, usize), (header, inner): (usize, usize)) {
        if crate::tune::get("RESIDPRINT", 0) == 1 {
            std::eprintln!("NDTRESID {} {} {compressed} {streams} {} {inner}", u8::from(png), u8::from(skips), header + inner);
        }
    }
    use alloc::collections::BTreeMap;
    use alloc::string::String;
    use alloc::vec::Vec;

    static NOTED: std::sync::Mutex<BTreeMap<usize, String>> = std::sync::Mutex::new(BTreeMap::new());
    pub(crate) static PIECES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    std::thread_local! {
        static DEFLATED: core::cell::Cell<usize> = const { core::cell::Cell::new(usize::MAX) };
    }

    /// Plain bytes the last following deflated (on this thread).
    pub(crate) fn set_deflated(n: usize) {
        DEFLATED.with(|d| d.set(n));
    }

    pub(super) fn note_piece(start: usize, kind: Kind, (level, steps): Deflating, plain: usize, these: usize, time: u64) {
        if crate::tune::get("PIECEPRINT", 0) == 0 {
            return;
        }
        let deflated = if kind == Kind::ZlibFollowed { DEFLATED.with(core::cell::Cell::get) } else { plain };
        let line = alloc::format!("{kind:?} {level} {plain} {these} {} {deflated} {time}", steps.map_or(-1, |s| i64::try_from(s).unwrap_or(-1)));
        #[allow(clippy::disallowed_methods)] // knobs builds only: one line a piece printed
        NOTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(start, line);
    }

    pub(crate) fn print_piece(start: usize) {
        if let Some(line) = NOTED.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&start) {
            std::eprintln!("PIECE {line}");
        }
    }

    /// The decoded pieces so far (`kind plain these ns` each), then cleared.
    pub(crate) fn take_pieces() -> Vec<String> {
        core::mem::take(&mut *PIECES.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }
}

#[cfg(kani)]
pub(crate) mod kani_access {
    use super::*;

    pub(crate) fn idat_chunks_check(data: &[u8], i: usize) -> Option<(usize, Vec<usize>, Vec<u8>)> {
        idat_chunks(data, i)
    }

    pub(crate) fn read_scan_check(delta: &[u8]) -> Result<usize, Error> {
        let (_scan, pos) = read_scan(delta)?;
        Ok(pos)
    }

    pub(crate) fn deflate_start_check(data: &[u8], i: usize) -> Option<usize> {
        deflate_start(data, i)
    }

    pub(crate) fn pdf_zlib_start_check(data: &[u8], i: usize) -> Option<usize> {
        pdf_zlib_start(data, i)
    }

    pub(crate) fn xz_params_read_check(data: &[u8]) -> Result<(u8, u8, u64), Error> {
        let p = XzParams::read(data)?;
        Ok((p.preset, p.check, p.block_size))
    }

    pub(crate) fn follow_memory_check(place: (usize, usize, bool, usize), own: bool) -> usize {
        follow_memory(place, own)
    }

    pub(crate) fn piece_memory_check(kind_id: u8, lens: (usize, usize), these: &[u8], place: Option<((usize, usize, bool, usize), bool)>) -> usize {
        let kind = match kind_id {
            0 => Kind::Corrected,
            1 => Kind::CorrectedPng,
            2 => Kind::Followed,
            3 => Kind::FollowedPng,
            4 => Kind::ZlibFollowed,
            #[cfg(feature = "zstd")]
            5 => Kind::Zstd,
            _ => Kind::Deflate,
        };
        match place {
            Some((p, own)) => {
                let single = [(p, own.then_some(&[][..]))];
                piece_memory(kind, lens, these, &single)
            }
            None => piece_memory(kind, lens, these, &[]),
        }
    }
}
