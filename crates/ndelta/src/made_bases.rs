//! rerev-a11 B-1: which bases a decode's layers treat as made ([`crate::sync::Lim::made`]), as
//! the two readers of the mark see it (a container's scan, the call-site layer's base tables),
//! for every layer that hands an inner decode a base other than the caller's bytes untouched
//! (made) and every one that passes its own base through (kept). Without the mark, a container
//! inside a made base expands its streams outside the memory limit.
#![allow(clippy::disallowed_methods)] // C21 roll-out: this module's growth is not yet through crate::grow

use crate::Version;
use crate::prelude::*;

/// What the readers of the mark saw on this thread while `f` ran: ("container" or "call
/// sites", made).
fn seen(f: impl FnOnce()) -> Vec<(&'static str, bool)> {
    let me = std::thread::current().id();
    let take = || {
        let mut all = crate::sync::SEEN_MADE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (mine, others) = core::mem::take(&mut *all).into_iter().partition::<Vec<_>, _>(|e| e.0 == me);
        *all = others;
        mine.into_iter().map(|e| (e.1, e.2)).collect::<Vec<_>>()
    };
    take();
    f();
    take()
}

fn varint(out: &mut Vec<u8>, v: u64) {
    crate::write_varint(out, v);
}

/// A container delta of no streams (gzip scanned) rebuilding `len` bytes: it scans its base.
fn container_of(len: u64) -> Vec<u8> {
    let mut d = vec![0x40u8];
    for v in [8u64, len, 1, 0, 3, 0, 0] {
        varint(&mut d, v);
    }
    d.push(0x50);
    d
}

fn container() -> Vec<u8> {
    container_of(64)
}

/// A segmented core delta of `new_len` bytes after a base of `base_len`, one segment: an
/// archive entry of the base's first `slice` bytes and `entry`.
fn archive(base_len: usize, slice: usize, new_len: usize, entry: &[u8]) -> Vec<u8> {
    let diff = i64::try_from(new_len).unwrap_or(0) - i64::try_from(base_len).unwrap_or(0);
    let mut body = Vec::new();
    varint(&mut body, slice as u64);
    body.extend_from_slice(entry);
    let mut d = Vec::new();
    varint(&mut d, ((diff << 1) ^ (diff >> 63)).cast_unsigned() << 4 | 2 << 2 | 0b10);
    varint(&mut d, 16);
    varint(&mut d, 0);
    varint(&mut d, (body.len() as u64) << 2 | 2);
    varint(&mut d, 1);
    varint(&mut d, 2);
    d.extend_from_slice(&body);
    d
}

/// A call-site layer whose rows' delta is `rows` and inner delta `inner`.
fn call_sites(rows: &[u8], inner: &[u8]) -> Vec<u8> {
    let mut d = vec![crate::filter::FILTER_BYTE, 14];
    varint(&mut d, rows.len() as u64);
    d.extend_from_slice(rows);
    d.extend_from_slice(inner);
    d
}

fn with(head: &[u8], inner: &[u8]) -> Vec<u8> {
    [head, inner].concat()
}

fn opts() -> crate::DecodeOptions {
    crate::DecodeOptions::default().threads(1)
}

std::thread_local! {
    /// The cases that failed, all named at the end.
    static FAILED: core::cell::RefCell<Vec<String>> = const { core::cell::RefCell::new(Vec::new()) };
}

/// Every reader saw `made`, and there was one at least.
fn all(label: &str, seen: &[(&'static str, bool)], made: bool) {
    let fault = if seen.is_empty() {
        Some(format!("{label}: no reader of the mark reached"))
    } else if seen.iter().any(|e| e.1 != made) {
        Some(format!("{label}: {seen:?}, expected made = {made}"))
    } else {
        None
    };
    if let Some(fault) = fault {
        std::eprintln!("FAILED {fault}");
        FAILED.with(|f| f.borrow_mut().push(fault));
    } else {
        std::eprintln!("ok {label}: made = {made}");
    }
}

#[test]
fn derived_bases_are_made_and_kept_bases_kept() {
    let base: Vec<u8> = (0..8192u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    let empty = crate::encode_with(b"", b"", crate::Options::level(1).check(false).containers(false));
    let probe = archive(base.len(), base.len(), 64, &container());

    // Kept: an archive entry's base is a slice of the caller's.
    let s = seen(|| drop(crate::decode_with(&base[..], &probe, opts())));
    all("archive entry of the caller's base", &s, false);
    let s = seen(|| drop(crate::decode_stream(&base[..], &probe[..], std::io::sink(), opts())));
    all("archive entry, streamed", &s, false);

    // Made: an ordinary filter's copy (filter 1, ARM64, also in place).
    let arm64 = with(&[crate::filter::FILTER_BYTE, 1], &probe);
    let s = seen(|| drop(crate::decode_with(&base[..], &arm64, opts())));
    all("filtered copy (rerev-a11 B-1 site 1)", &s, true);
    let s = seen(|| drop(crate::decode_stream(&base[..], &arm64[..], std::io::sink(), opts())));
    all("filtered copy, streamed", &s, true);
    // Made: filtered in place, whole (`decode_one_mut`) and by segments (`decode_filtered`).
    let mut b = base.clone();
    let s = seen(|| drop(crate::decode_one_mut(&mut b, &arm64, crate::Lim::none(usize::MAX))));
    all("filtered in place (site 2)", &s, true);
    assert!(b == base, "the base put back");
    let s = seen(|| drop(crate::decode_stream_mut(&mut b, &arm64[..], std::io::sink(), opts())));
    all("filtered in place by segments (site 4)", &s, true);
    let s = seen(|| drop(crate::decode_mapped_mut(&mut b, &call_sites(&empty, &arm64), std::io::sink(), opts())));
    all("filtered in place inside call sites", &s, true);
    assert!(b == base, "the base put back");

    // Made: filter 10's remapped copy of a DEX file.
    let mut dex = vec![0u8; 0x200];
    dex[..8].copy_from_slice(b"dex\n035\0");
    let table = [0u8; 6];
    let mut remap = vec![crate::filter::FILTER_BYTE, 10];
    varint(&mut remap, table.len() as u64);
    remap.extend_from_slice(&table);
    let remap = with(&remap, &archive(dex.len(), dex.len(), 64, &container()));
    let s = seen(|| drop(crate::decode_with(&dex[..], &remap, opts())));
    all("DEX remapped copy (site 3)", &s, true);

    // Made: the word layer's rewritten base.
    #[cfg(feature = "words")]
    {
        let text: Vec<u8> = b"the quick brown fox jumps over the lazy dog again and again ".repeat(150);
        let diff = 64 - i64::try_from(text.len()).unwrap_or(0);
        let mut words = vec![crate::words::WORDS_BYTE];
        varint(&mut words, ((diff << 1) ^ (diff >> 63)).cast_unsigned());
        let rewritten = crate::words::Dict::new(&text).map_or(0, |d| d.1.len());
        let words = with(&words, &archive(rewritten, 0, 64, &container()));
        let s = seen(|| drop(crate::decode_with(&text[..], &words, opts())));
        all("rewritten words (site 5)", &s, true);
    }

    // Made: the call-site layer's rows (any base: its rows are made from its tables).
    let base_rows = crate::callsite::all_rows(&base).len();
    let rows = call_sites(&archive(base_rows, base_rows, 1, &container_of(1)), &empty);
    let s = seen(|| drop(crate::decode_with(&base[..], &rows, opts())));
    assert_eq!(s.first(), Some(&("call sites", false)), "the call-site layer's own base");
    all("call-site rows (site 6)", &s[1..], true);

    // History: versions joined (site 7) and rebuilt are made; one given version is kept.
    let (a, b2) = base.split_at(4000);
    let joined = with(&[crate::history::HISTORY_BYTE, 2, 0, 0], &container());
    let s = seen(|| drop(crate::decode_with(&[Version::Data(b2), Version::Data(a)][..], &joined, opts())));
    all("history versions joined (site 7)", &s, true);
    // One version, the one before the last (a reference byte: the version before alone is a
    // plain delta).
    let one = with(&[0b100], &container());
    let s = seen(|| drop(crate::decode_with(&[Version::Data(&base), Version::Data(a)][..], &one, opts())));
    all("history, one given version", &s, false);
    let s = seen(|| drop(crate::decode_with(&[Version::Data(&base), Version::Data(a)][..], &with(&[0b100], &probe), opts())));
    all("history, archive entry of one given version", &s, false);
    let rebuilt = crate::encode_with(b"", &base, crate::Options::level(1).check(false).containers(false));
    let s = seen(|| drop(crate::decode_with(&[Version::Delta(&rebuilt), Version::Data(a)][..], &one, opts())));
    all("history, a rebuilt version", &s, true);

    // Made: base64's expanded base.
    #[cfg(feature = "base64")]
    {
        let mut b64 = vec![crate::BASE64_BYTE];
        for v in [64u64, 1, 0, 256 / 4 * 3 + 1, 0, 1] {
            varint(&mut b64, v);
        }
        let s = seen(|| drop(crate::decode_with(&base[..], &with(&b64, &container()), opts())));
        all("base64 expanded base", &s, true);
    }

    // Kept: a font delta of an untransformed base (base value 0).
    #[cfg(feature = "fonts")]
    {
        let mut font = vec![crate::font::FONT_BYTE];
        varint(&mut font, 64);
        varint(&mut font, 0);
        let s = seen(|| drop(crate::decode_with(&base[..], &with(&font, &container()), opts())));
        all("font, untransformed base", &s, false);
    }

    // A container's base: its own copied unchanged without streams, made with streams expanded.
    let mut cont = vec![0x40u8];
    for v in [8u64, 64, 1, 0, 3, 0, 0] {
        varint(&mut cont, v);
    }
    let cont = with(&cont, &call_sites(&empty, &empty));
    let s = seen(|| drop(crate::decode_with(&base[..], &cont, opts())));
    all("container without streams, call sites inside", &s, false);
    let mut gz = base.clone();
    gz.extend_from_slice(&zero_gzip(4096));
    let s = seen(|| drop(crate::decode_with(&gz[..], &cont, opts())));
    assert_eq!(s.first(), Some(&("container", false)), "the container's own base");
    all("container with a stream expanded, call sites inside", &s[1..], true);
    let failed = FAILED.with(|f| core::mem::take(&mut *f.borrow_mut()));
    assert!(failed.is_empty(), "{} cases failed:\n{}", failed.len(), failed.join("\n"));
}

/// rerev-a11 B-2 (a): the deepest nesting the grammar allows, every wrapping kind once on the
/// longest way down (a checked delta, a history joining versions, filter 8, filter 14, its rows'
/// archive entry, base64, a font, a container, an ordinary filter, the core delta), reaches its
/// innermost layers on a 2 MiB thread through every decoder (the stack it takes is measured in
/// the A12 report). Each layer's header is one its decoder reads as far as its inner delta.
#[test]
fn deepest_legal_nesting_decodes_on_a_small_stack() {
    let base: Vec<u8> = (0..8192u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    let empty = crate::encode_with(b"", b"", crate::Options::level(1).check(false).containers(false));
    // Innermost: a container (scanning its base) whose inner delta is filtered.
    let core = crate::encode_with(b"", b"x", crate::Options::level(1).check(false).containers(false));
    let mut cont = vec![0x40u8];
    for v in [8u64, 8, 1, 0, 3, 0, 0] {
        varint(&mut cont, v);
    }
    let cont = with(&cont, &with(&[crate::filter::FILTER_BYTE, 1], &core));
    let mut font = vec![crate::font::FONT_BYTE];
    varint(&mut font, 9);
    varint(&mut font, 0);
    let font = with(&font, &cont);
    let mut b64 = vec![crate::BASE64_BYTE];
    for v in [10u64, 1, 0, 256 / 4 * 3 + 1, 0, 1] {
        varint(&mut b64, v);
    }
    let b64 = with(&b64, &font);
    let rows_of = |base: &[u8]| crate::callsite::all_rows(base).len();
    let sites = |base: &[u8]| call_sites(&archive(rows_of(base), rows_of(base), 10, &b64), &empty);
    let signed = |base: &[u8]| with(&[crate::filter::FILTER_BYTE, 8, 1, 0, 1, 0, 12], &sites(base));
    let (older, newer) = (base[4000..].to_vec(), base[..4000].to_vec());
    let history = with(&[crate::history::HISTORY_BYTE, 2, 0, 0], &signed(&base));
    let checked = with(&[crate::check::CHECK_BYTE], &with(&history, &[0, 0, 0, 0]));
    let filtered = signed(&base);
    let whole = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let reached = |label: &str, s: &[(&'static str, bool)]| {
                // The call-site layer, then the container below its rows' archive entry, base64
                // and the font.
                let names: Vec<_> = s.iter().map(|e| e.0).collect();
                assert_eq!(names, ["call sites", "container"], "{label}: {s:?}");
                std::eprintln!("deepest nesting, {label}: reached {s:?}");
            };
            let versions = [Version::Data(&older), Version::Data(&newer)];
            let s = seen(|| drop(crate::decode_with(&versions[..], &checked, opts())));
            reached("checked history, decode", &s);
            let s = seen(|| drop(crate::decode_with(&versions[..], &history, opts().max_output(1 << 20).max_memory(Some(64 << 20)))));
            reached("history, decode, limited", &s);
            let s = seen(|| drop(crate::decode_with(&base[..], &filtered, opts())));
            reached("filter 8, decode", &s);
            let s = seen(|| drop(crate::decode_stream(&base[..], &filtered[..], std::io::sink(), opts())));
            reached("filter 8, decode_stream", &s);
            let mut mutable = base.clone();
            let s = seen(|| drop(crate::decode_stream_mut(&mut mutable, &filtered[..], std::io::sink(), opts())));
            reached("filter 8, decode_stream_mut", &s);
            let s = seen(|| drop(crate::decode_mapped_mut(&mut mutable, &filtered, std::io::sink(), opts())));
            reached("filter 8, decode_mapped_mut", &s);
        })
        .and_then(|t| t.join().map_err(|_| std::io::Error::other("panicked")));
    assert!(whole.is_ok(), "a decoder did not reach the innermost layers");
}

/// A gzip member of `n` zero bytes (fixed Huffman codes: a literal, then copies of 258).
fn zero_gzip(n: usize) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
    let (mut bits, mut have) = (0u64, 0u32);
    let mut put = |val: u64, count: u32, out: &mut Vec<u8>| {
        bits |= val << have;
        have += count;
        while have >= 8 {
            out.push(bits.to_le_bytes()[0]);
            bits >>= 8;
            have -= 8;
        }
    };
    put(0b011, 3, &mut out);
    put(0x0c, 8, &mut out);
    let mut left = n - 1;
    while left >= 258 {
        put(0xa3, 8, &mut out);
        put(0, 5, &mut out);
        left -= 258;
    }
    for _ in 0..left {
        put(0x0c, 8, &mut out);
    }
    put(0, 7, &mut out);
    if have > 0 {
        out.push(bits.to_le_bytes()[0]);
    }
    // No CRC-32 (the scan does not check it), then the length.
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&u32::try_from(n).unwrap_or(0).to_le_bytes());
    out
}
