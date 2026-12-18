//! Hostile deltas (decoder hardening before the format freeze, exec round HARDEN, from the second
//! independent review): each is refused, never a panic, a stack overflow or a huge allocation,
//! and every entry point gives the same answer.

#![cfg(feature = "std")]
#![allow(clippy::unwrap_used)]

/// A reader giving at most `chunk` bytes a call.
struct Chunked<'a> {
    data: &'a [u8],
    chunk: usize,
}

impl std::io::Read for Chunked<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(self.chunk).min(self.data.len());
        buf[..n].copy_from_slice(&self.data[..n]);
        self.data = &self.data[n..];
        Ok(n)
    }
}

fn error(e: &std::io::Error) -> ndelta::Error {
    *e.get_ref().and_then(|e| e.downcast_ref::<ndelta::Error>()).unwrap_or_else(|| panic!("not an ndelta error: {e}"))
}

/// What every decoder entry point makes of `delta` against `base` with `options` (decode on one
/// and two threads, `Decoder`, both stream decoders reading 7 bytes a call, `decode_mapped_mut`):
/// they must agree; returns their answer.
fn decoded(base: &[u8], delta: &[u8], options: ndelta::DecodeOptions) -> Result<Vec<u8>, ndelta::Error> {
    let mut results = vec![
        ("decode, 1 thread", ndelta::decode_with(base, delta, options.threads(1))),
        ("decode, 2 threads", ndelta::decode_with(base, delta, options.threads(2))),
    ];
    let mut out = Vec::new();
    results.push(("Decoder", ndelta::Decoder::new().decode_into(base, delta, options, &mut out).map(|()| out)));
    let mut out = Vec::new();
    results.push(("decode_stream", ndelta::decode_stream(base, Chunked { data: delta, chunk: 7 }, &mut out, options).map(|_| out).map_err(|e| error(&e))));
    let mut out = Vec::new();
    let stream_mut = ndelta::decode_stream_mut(&mut base.to_vec(), Chunked { data: delta, chunk: 7 }, &mut out, options);
    results.push(("decode_stream_mut", stream_mut.map(|_| out).map_err(|e| error(&e))));
    let mut out = Vec::new();
    results.push(("decode_mapped_mut", ndelta::decode_mapped_mut(&mut base.to_vec(), delta, &mut out, options).map(|_| out).map_err(|e| error(&e))));
    for (name, r) in &results[1..] {
        assert!(*r == results[0].1, "{name}: {:?}, decode: {:?}", r.as_ref().map(Vec::len), results[0].1.as_ref().map(Vec::len));
    }
    results.swap_remove(0).1
}

/// [`decoded`] with no output limit, and `decoded_len` and `describe` agreeing on a refusal.
fn refused(base: &[u8], delta: &[u8], expected: ndelta::Error) {
    assert_eq!(decoded(base, delta, ndelta::DecodeOptions::default()), Err(expected));
    assert_eq!(ndelta::decoded_len(base.len(), delta), Err(expected), "decoded_len");
    assert_eq!(ndelta::describe(base.len(), delta).map(|d| d.2), Err(expected), "describe");
}

/// A core delta rebuilding "x" from the empty base.
fn core() -> Vec<u8> {
    ndelta::encode(&b""[..], b"x")
}

/// Layers nested deeper than the grammar allows (each kind once on the way to the core delta)
/// are refused before anything recurses (review 2, finding 3: stack overflows).
#[test]
fn deep_nesting_is_refused_without_recursing() {
    for (unit, n) in [(&[0x70u8, 0, 0][..], 50_000), (&[0x80, 0, 0][..], 50_000), (&[0x40, 0, 0, 0][..], 50_000), (&[0x20, 8, 0, 0x08, 1, 0][..], 50_000)] {
        let mut delta = unit.repeat(n);
        delta.extend_from_slice(&core());
        let d = decoded(b"", &delta, ndelta::DecodeOptions::default());
        assert!(d.is_err(), "{unit:x?}");
        assert!(ndelta::decoded_len(0, &delta).is_err() && ndelta::describe(0, &delta).is_err());
    }
    let mut chain = [0x20u8, 1].repeat(100_000);
    chain.extend_from_slice(&core());
    refused(b"", &chain, ndelta::Error::Corrupt);
}

/// A layer kind twice on the way to the core delta, a history layer or a checked delta inside a
/// layer, filter 8 inside filter 14: corrupt to every entry point (findings 3, 11).
#[test]
fn layers_follow_the_grammar() {
    let core = core();
    let with = |head: &[u8], inner: &[u8]| [head, inner].concat();
    let checked = with(&[0xb0], &with(&core, &[0, 0, 0, 0]));
    for head in [&[0x70u8, 0, 0][..], &[0x80, 0, 0], &[0xa0, 0], &[0x40, 0, 0, 0], &[0x20, 8, 0], &[0x20, 14, 0]] {
        refused(b"", &with(head, &checked), ndelta::Error::Corrupt);
        refused(b"", &with(head, &with(&[0x04], &core)), ndelta::Error::Corrupt);
        refused(b"", &with(head, &with(head, &core)), ndelta::Error::Corrupt);
    }
    refused(b"", &with(&[0x20, 14, 0, 0x20, 8, 0], &core), ndelta::Error::Corrupt);
    // Filter 14 wrapping a valid filter 8 (1 table over a 64-byte core delta) with a valid rows
    // delta ([0] = 0 tables): only the grammar rule forbids filter 8 below filter 14 (DEC-02).
    let padded_core = ndelta::encode(&b""[..], &[0u8; 64]);
    let valid_signed = with(&[0x20, 8, 1, 0, 1, 0, 12], &padded_core);
    assert_eq!(ndelta::decoded_len(0, &valid_signed), Ok(64));
    assert!(decoded(b"", &valid_signed, ndelta::DecodeOptions::default()).is_ok());
    let valid_rows = ndelta::encode(&b""[..], &[0u8]);
    let mut f14_around_f8 = vec![0x20, 14];
    varint(&mut f14_around_f8, valid_rows.len() as u64);
    f14_around_f8.extend_from_slice(&valid_rows);
    f14_around_f8.extend_from_slice(&valid_signed);
    refused(b"", &f14_around_f8, ndelta::Error::Corrupt);
    // A simple filter or word layer wraps a core delta only (finding 11a, DEC-04): also when
    // nested inside an outer layer whose header declares its own length so `decoded_len` and
    // `describe` rely on `layers::check_from`'s `core_only`.
    refused(b"", &[0x20, 8, 0, 0x20, 1, 0x04], ndelta::Error::Corrupt);
    refused(b"", &with(&[0x20, 1], &valid_signed), ndelta::Error::Corrupt);
    #[cfg(feature = "base64")]
    {
        // Valid base64 header: new_len=256 (0x80,0x02), count=1, gap=0, plain=192 (0xc0,0x01), line=0, code=0.
        let b64_head = [0x70u8, 0x80, 0x02, 1, 0, 0xc0, 0x01, 0, 0];
        let valid_base64 = with(&b64_head, &core);
        assert_eq!(ndelta::decoded_len(0, &valid_base64), Ok(256));
        refused(b"", &with(&[0x20, 1], &valid_base64), ndelta::Error::Corrupt);
        refused(b"", &with(&b64_head, &with(&[0x20, 1], &valid_signed)), ndelta::Error::Corrupt);
        #[cfg(feature = "fonts")]
        {
            let valid_font = with(&[0x80, 1, 0], &core);
            assert_eq!(ndelta::decoded_len(0, &valid_font), Ok(1));
            refused(b"", &with(&[0x20, 1], &valid_font), ndelta::Error::Corrupt);
            refused(b"", &with(&b64_head, &with(&[0x20, 1], &valid_font)), ndelta::Error::Corrupt);
            #[cfg(feature = "words")]
            refused(b"", &with(&b64_head, &with(&[0xa0, 0], &valid_font)), ndelta::Error::Corrupt);
        }
        #[cfg(feature = "words")]
        refused(b"", &with(&b64_head, &with(&[0xa0, 0], &valid_signed)), ndelta::Error::Corrupt);
    }
}

/// A history reference wraps any delta but another history layer or reference, as the history
/// layer does (finding 14), and a reference alone (a revert) is described (finding 11c).
#[test]
fn references_wrap_no_history() {
    let delta = [&[0x04u8, 0x08, 1, 0][..], &core()].concat();
    let history = [ndelta::Version::Data(b""), ndelta::Version::Data(b"")];
    assert_eq!(ndelta::decode(&history[..], &delta), Err(ndelta::Error::Corrupt));
    assert_eq!(ndelta::describe(0, &delta).map(|d| d.2), Err(ndelta::Error::Corrupt));
    let (layers, _, back) = ndelta::describe(0, &[0x04]).unwrap();
    assert_eq!((layers.len(), back), (1, 2));
}

/// What every entry point makes of `delta` (as [`decoded`], without asserting they agree: a delta
/// that declares more than can be had and is broken too may be refused for either, depending
/// on whether an entry point holds the whole output).
fn every(base: &[u8], delta: &[u8], options: ndelta::DecodeOptions) -> Vec<Result<u64, ndelta::Error>> {
    let mut results = vec![ndelta::decode_with(base, delta, options.threads(1)).map(|d| d.len() as u64), ndelta::decode_with(base, delta, options.threads(2)).map(|d| d.len() as u64)];
    let mut out = Vec::new();
    results.push(ndelta::Decoder::new().decode_into(base, delta, options, &mut out).map(|()| out.len() as u64));
    results.push(ndelta::decode_stream(base, Chunked { data: delta, chunk: 7 }, std::io::sink(), options).map_err(|e| error(&e)));
    results.push(ndelta::decode_stream_mut(&mut base.to_vec(), Chunked { data: delta, chunk: 7 }, std::io::sink(), options).map_err(|e| error(&e)));
    results.push(ndelta::decode_mapped_mut(&mut base.to_vec(), delta, std::io::sink(), options).map_err(|e| error(&e)));
    results
}

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(u8::try_from(v & 0x7f).unwrap() | 0x80);
        v >>= 7;
    }
    out.push(u8::try_from(v).unwrap());
}

/// The least `max_memory` with which `delta` decodes against `base` (bisected, under
/// `max_output`), checked as the boundary on every decoder: `want` there, `Error::TooLarge` one
/// byte below it.
fn least_memory(base: &[u8], delta: &[u8], max_output: usize, want: &[u8]) -> usize {
    let opts = |m| ndelta::DecodeOptions::default().max_output(max_output).max_memory(Some(m));
    let (mut lo, mut hi) = (0usize, 1usize.checked_shl(32).unwrap_or(usize::MAX));
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match ndelta::decode_with(base, delta, opts(mid).threads(1)) {
            Ok(_) => hi = mid,
            Err(ndelta::Error::TooLarge) => lo = mid + 1,
            Err(e) => panic!("max_memory {mid}: {e:?}"),
        }
    }
    assert_eq!(decoded(base, delta, opts(lo)).as_deref(), Ok(want), "at the least max_memory {lo}");
    if lo > 0 {
        for r in every(base, delta, opts(lo - 1)) {
            assert_eq!(r, Err(ndelta::Error::TooLarge), "one byte below the least max_memory {lo}");
        }
    }
    lo
}

/// Lengths a few bytes declare are not allocated before the delta has produced them (finding 5):
/// a word layer and a base64 layer around a whole copy of the base declaring 2^63 bytes, a
/// segmented level 0 delta declaring 2^62 bytes in one empty segment, filter 8 around a delta
/// declaring 2^40 bytes (its page hashes once took 33 bytes a page before anything decoded).
/// Each is refused (too large, or for its body), never a panic or an abort.
#[test]
fn declared_lengths_are_not_allocated() {
    let base = b"hello world hello world";
    let mut words = vec![0xa0];
    varint(&mut words, (i64::MAX as u64 - 23) << 1);
    words.push(0x15);
    let mut base64 = vec![0x70];
    varint(&mut base64, u64::MAX >> 1);
    base64.extend_from_slice(&[0, 0x15]);
    let mut raw = vec![0x60];
    varint(&mut raw, ((1u64 << 62) - 23) << 1);
    for v in [1, 1 << 62, 0] {
        varint(&mut raw, v);
    }
    // Filter 8, one table: start 0, limit 2^39, gap 0, pages of 4 KiB; the inner delta a fast-layout
    // core delta declaring 2^40 bytes, its body garbage.
    let mut signed = vec![0x20, 8, 1, 0];
    for v in [1 << 39, 0, 12] {
        varint(&mut signed, v);
    }
    varint(&mut signed, (((1u64 << 40) - 23) << 1) << 4 | 3 << 2 | 0b10);
    signed.extend_from_slice(&[0x55; 16]);
    for delta in [&words, &base64, &raw, &signed] {
        for r in every(base, delta, ndelta::DecodeOptions::default()) {
            assert!(r.is_err(), "{delta:x?}: {r:?}");
        }
        for r in every(base, delta, ndelta::DecodeOptions::default().max_output(1 << 20)) {
            assert_eq!(r, Err(ndelta::Error::TooLarge), "{delta:x?}");
        }
    }
}

/// A container delta (scan flags PNG and zlib) of `new_len` bytes from nothing whose streams are
/// PNG pieces (kind 4, no gap, no plain text) with these own bytes.
fn png_delta(new_len: u64, pieces: &[Vec<u8>]) -> Vec<u8> {
    let mut delta = vec![0x40, 12];
    for v in [new_len, pieces.len() as u64] {
        varint(&mut delta, v);
    }
    for piece in pieces {
        delta.extend_from_slice(&[0, 4, 0]);
        varint(&mut delta, piece.len() as u64);
    }
    delta.extend_from_slice(&ndelta::encode_with(&b""[..], &pieces.concat(), ndelta::Options::level(1)));
    delta
}

/// A PNG piece's own bytes: `count` IDAT chunks, all empty but the last of `last` bytes, a zlib
/// header and zlib's default settings (the empty plain text deflated).
fn png_piece(count: u64, last: u64) -> Vec<u8> {
    let mut piece = Vec::new();
    varint(&mut piece, count << 1 | 1);
    varint(&mut piece, 0);
    varint(&mut piece, last);
    piece.extend_from_slice(&[0x78, 0x9c, 0x06, 0x67]);
    piece
}

/// PNG chunk framing (12 bytes a chunk, never in the delta) is allocated only within the declared
/// length, and pieces whose framing adds up to more than it are refused before any is rebuilt
/// (finding 2: one piece of about 2^60 empty chunks overflowed a capacity, a release panic; eight
/// pieces each of the output limit's worth were rebuilt, 8 GiB, before their total was compared).
/// The last chunk's length is tried over every length an empty zlib stream may take.
#[cfg(feature = "containers")]
#[test]
fn png_framing_fits_the_declared_length() {
    let huge = usize::MAX as u64 - 12;
    let limit = 1u64 << 30;
    for last in 6..=16 {
        for r in every(b"", &png_delta(huge, &[png_piece(huge / 12 - 1, last)]), ndelta::DecodeOptions::default()) {
            assert!(r.is_err(), "{last}: {r:?}");
        }
        let eight = png_delta(limit, &vec![png_piece(limit / 12 - 1, last); 8]);
        for r in every(b"", &eight, ndelta::DecodeOptions::default().max_output(1 << 30)) {
            assert_eq!(r, Err(ndelta::Error::Corrupt), "{last}");
        }
    }
}

/// Container deltas enforce `max_output` (`LIM-06`) and refuse inconsistent manifests or
/// over-expanding correction pieces (release review 1 RB-2; exact byte allocation bounds are
/// measured in `tests/alloc_bounds.rs` without concurrent test noise).
#[cfg(feature = "containers")]
#[test]
fn container_respects_max_output_and_manifest_bounds() {
    // LIM-06: container declaring new_len > max_output returns Err(TooLarge) immediately.
    let mut big_header = vec![0x40, 8];
    for v in [2u64 << 20, 1, 0, 3, 0, 2] {
        varint(&mut big_header, v);
    }
    big_header.extend_from_slice(&[0x50, 4, 0x80, 0x06, 0x67]);
    for r in every(b"", &big_header, ndelta::DecodeOptions::default().max_output(1 << 20)) {
        assert_eq!(r, Err(ndelta::Error::TooLarge));
    }

    // Valid 9-byte level-0 raw delta decoding to 128 MiB of zeros (literal 0x00 + trailing dist-1 copy).
    let target = 128u64 << 20;
    let mut path_a_inner = vec![0x50];
    varint(&mut path_a_inner, target << 1);
    path_a_inner.extend_from_slice(&[0x00, 0x00, 0x03, 0x01]);

    for (flags, new_len, plain, corr) in [
        (8u64, 0u64, 0u64, 2u64),
        (8 | 128, 0, 0, 2),
        (8 | 128, 64, 0, 2),
        (8 | 128, 64, target, 2),
        (8 | 128, 64, 0, target),
    ] {
        let mut delta = vec![0x40];
        varint(&mut delta, flags);
        for v in [new_len, 1, 0, 3, plain, corr] {
            varint(&mut delta, v);
        }
        delta.extend_from_slice(&path_a_inner);
        let opts = ndelta::DecodeOptions::default().max_output(64).max_memory(Some(64 << 10));
        for r in every(b"", &delta, opts) {
            assert_eq!(r, Err(ndelta::Error::TooLarge), "flags={flags} new_len={new_len} plain={plain} corr={corr}");
        }
    }

    #[cfg(feature = "corrections")]
    {
        let pieces = 64usize;
        let corr = [1u8, 1, 0, 15, 15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let body = ndelta::encode_with(b"", &corr.repeat(pieces), ndelta::Options::level(1));
        let mut delta = vec![0x40, 16];
        varint(&mut delta, (2 * pieces) as u64);
        varint(&mut delta, pieces as u64);
        for _ in 0..pieces {
            delta.extend_from_slice(&[0, 5, 0]);
            varint(&mut delta, corr.len() as u64);
        }
        delta.extend_from_slice(&body);
        for r in every(b"", &delta, ndelta::DecodeOptions::default().max_output(2 * pieces)) {
            assert_eq!(r, Err(ndelta::Error::Corrupt));
        }
    }
}

/// Valid mixed `Kind::Xz` + deflate container deltas decode cleanly, exact `max_memory` boundary
/// holds, and FORMAT.md's check order (`Truncated` from the inner delta, `UnsupportedVersion` from
/// reserved extra values) is kept when `max_memory` is unset.
#[cfg(feature = "containers")]
#[test]
fn container_v1_conformance_and_error_order() {
    // Valid 36-byte mixed container: 32-byte empty Kind::Xz + 4-byte raw deflate expanding to
    // 259 zero bytes (Kind::Corrected). Must decode unlimited, at exact max_output(36), and with
    // the least max_memory that holds its inner output, and fail with TooLarge one byte below.
    #[cfg(all(feature = "xz", feature = "corrections"))]
    {
        let xz_empty = ndelta_xz::encode(b"", ndelta_xz::Params { level: 6, extreme: false, check: 4, block_size: 0 }).unwrap();
        assert_eq!(xz_empty.len(), 32);
        let raw_deflate = [0x63u8, 0x18, 0x05, 0x00];
        let corr = ndelta_deflate::correct::corrections(&raw_deflate, 1024).unwrap();
        let expected = [xz_empty.as_slice(), &raw_deflate].concat();
        assert_eq!(expected.len(), 36);

        let mut inner_plain = vec![0u8; 259];
        inner_plain.extend_from_slice(&[6, 4, 0]);
        inner_plain.extend_from_slice(&corr);
        let body = ndelta::encode_with(b"", &inner_plain, ndelta::Options::level(1));

        let mut delta = vec![0x40, 16]; // Scan::CORRECT; Kind::Xz needs no scan flag.
        for v in [36u64, 2, 0, 1, 0, 3, 0, 5, 259, corr.len() as u64] {
            varint(&mut delta, v);
        }
        delta.extend_from_slice(&body);
        for opts in [ndelta::DecodeOptions::default(), ndelta::DecodeOptions::default().max_output(36)] {
            assert_eq!(ndelta::decode_with(b"", &delta, opts).as_deref(), Ok(expected.as_slice()));
            for r in every(b"", &delta, opts) {
                assert_eq!(r, Ok(expected.len() as u64));
            }
        }
        // The inner delta's output is held while the streams are rebuilt (at most three times
        // the 36 bytes they fill, and their tables: none for an empty xz stream).
        let needed = least_memory(b"", &delta, 36, &expected);
        assert!((inner_plain.len()..inner_plain.len() + 4096).contains(&needed), "needed {needed} for an inner output of {}", inner_plain.len());
    }

    // f2a_trunc: huge declared plain with a 1-byte truncated inner delta [0x50] -> Truncated
    // per FORMAT.md check order (inner delta checked before manifest plain/extra bounds).
    let f2a_cases: &[(u64, u64)] = &[
        (8, 3),
        #[cfg(feature = "xz")]
        (0, 1),
    ];
    for &(flags, kind) in f2a_cases {
        let mut f2a = vec![0x40];
        varint(&mut f2a, flags);
        for v in [64u64, 1, 0, kind, 1u64 << 30, 0] {
            varint(&mut f2a, v);
        }
        f2a.push(0x50);
        for opts in [
            ndelta::DecodeOptions::default(),
            ndelta::DecodeOptions::default().max_output(64),
            ndelta::DecodeOptions::default().max_output(64).max_memory(Some(64 << 10)),
        ] {
            for r in every(b"", &f2a, opts) {
                assert_eq!(r, Err(ndelta::Error::Truncated));
            }
        }
    }

    // f2c_unsup: large declared plain with Kind::Zstd extra holding reserved libzstd release 99
    // -> UnsupportedVersion unlimited and under max_output(64) alone (per FORMAT.md), TooLarge
    // under tight max_memory.
    #[cfg(feature = "zstd")]
    {
        let plain_len = 100_000usize;
        let mut inner_plain = vec![0u8; plain_len];
        inner_plain.extend_from_slice(&[3, 99]);
        let body = ndelta::encode_with(b"", &inner_plain, ndelta::Options::level(1));
        let mut f2c = vec![0x40, 64]; // Scan::ZSTD
        for v in [64u64, 1, 0, 9, plain_len as u64, 2] {
            varint(&mut f2c, v);
        }
        f2c.extend_from_slice(&body);
        for opts in [ndelta::DecodeOptions::default(), ndelta::DecodeOptions::default().max_output(64)] {
            for r in every(b"", &f2c, opts) {
                assert_eq!(r, Err(ndelta::Error::UnsupportedVersion));
            }
        }
        let tight = ndelta::DecodeOptions::default().max_output(64).max_memory(Some(64 << 10));
        for r in every(b"", &f2c, tight) {
            assert_eq!(r, Err(ndelta::Error::TooLarge));
        }
    }
}

/// Regression test for the removed `32 * L` heuristic in `1b2f7871`: a valid container delta of a
/// highly compressible gzip (`plain > 100x compressed`) must decode with `max_output(new.len())`
/// and no memory limit, and obey the exact `max_memory` boundary.
#[cfg(feature = "containers")]
#[test]
fn container_high_ratio_gzip_decodes_with_exact_max_output() {
    let gzip = |plain: &[u8]| {
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        out.extend_from_slice(&miniz_oxide::deflate::compress_to_vec(plain, 6));
        out.extend_from_slice(&[0; 8]);
        out
    };
    let mut base_plain = Vec::new();
    for i in 0..80u32 {
        base_plain.extend_from_slice(format!("entry-{i:04}: status=ok seq={}\n", i.wrapping_mul(2_654_435_761)).as_bytes());
    }
    let mut new_plain = base_plain.clone();
    new_plain[10] = b'X';
    new_plain.resize(new_plain.len() + (512 << 10), 0);
    let base = gzip(&base_plain);
    let new = gzip(&new_plain);
    assert!(new_plain.len() > new.len() * 100, "need >100x ratio: plain={} compressed={}", new_plain.len(), new.len());
    let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(3));
    assert_eq!(delta[0], 0x40, "expected container delta");
    let opts = ndelta::DecodeOptions::default().max_output(new.len());
    assert_eq!(ndelta::decode_with(&base, &delta, opts), Ok(new.clone()));
    for r in every(&base, &delta, opts) {
        assert_eq!(r, Ok(new.len() as u64));
    }
    // Find the exact memory budget (body + piece working tables) and assert exact boundary:
    // `needed` decodes, `needed - 1` returns TooLarge.
    let (mut lo, mut hi) = (new_plain.len(), new_plain.len() * 10 + (1 << 20));
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if ndelta::decode_with(&base, &delta, opts.max_memory(Some(mid))).is_ok() {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    let needed = lo;
    assert_eq!(ndelta::decode_with(&base, &delta, opts.max_memory(Some(needed))), Ok(new.clone()));
    assert_eq!(ndelta::decode_with(&base, &delta, opts.max_memory(Some(needed - 1))), Err(ndelta::Error::TooLarge));
    for r in every(&base, &delta, opts.max_memory(Some(needed - 1))) {
        assert_eq!(r, Err(ndelta::Error::TooLarge));
    }
}

/// `DecodeOptions::max_memory` also bounds intermediate buffers in transform/filter layers
/// (`words`, `font`, `base64`), inside segmented `archive_entry` groups (including multi-threaded
/// and streaming paths), and inside history deltas.
#[test]
fn max_memory_bounds_non_container_layers_and_nested_entries() {
    // 1. Words layer (0xA0): escaped code bytes make the rewritten text (twice the new data's
    // length) exceed max_output; it is charged to max_memory: the least limit grows by as much as
    // it does.
    #[cfg(feature = "words")]
    {
        let base = b"hello world hello world foo bar foo bar\n";
        let rewritten = b"\xfb \xfc \xfb \xfc \xfd \xfe \xfd \xfe\n";
        let least = |n: usize| {
            let (new_rewritten, new) = (vec![0xc0u8; 2 * n], vec![0xc0u8; n]);
            let diff = i64::try_from(new.len()).unwrap() - i64::try_from(base.len()).unwrap();
            let zz = ((diff << 1) ^ (diff >> 63)).cast_unsigned();
            let mut delta = vec![0xA0];
            varint(&mut delta, zz);
            delta.extend_from_slice(&ndelta::encode(&rewritten[..], &new_rewritten[..]));
            assert_eq!(ndelta::decode_with(base, &delta, ndelta::DecodeOptions::default().max_output(new.len())), Ok(new.clone()));
            least_memory(base, &delta, new.len(), &new)
        };
        // (From 64 bytes on the rewritten text's room, not the dictionary's making, sets the
        // least limit: the dictionary is charged as made.)
        let (small, large) = (least(64), least(2048));
        assert!(large - small >= 2 * (2048 - 64), "rewritten text not charged: {small} -> {large}");
    }

    // 2. Font layer (0x80): v1 oversized transformed buffer.
    #[cfg(feature = "fonts")]
    {
        let target = 32u64 << 10;
        let mut inner = vec![0x50];
        varint(&mut inner, target << 1);
        inner.extend_from_slice(&[0x00, 0x00, 0x03, 0x01]);
        // Font layer header: 0x80, len=64, base_run=0 (base not transformed), inner.
        let mut delta = vec![0x80];
        varint(&mut delta, 64);
        varint(&mut delta, 0);
        delta.extend_from_slice(&inner);
        assert_eq!(ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(64)), Err(ndelta::Error::Corrupt));
        let opts = ndelta::DecodeOptions::default().max_output(64).max_memory(Some(1024));
        for r in every(b"", &delta, opts) {
            assert_eq!(r, Err(ndelta::Error::TooLarge));
        }
    }

    // 3. Base64 layer (0x70): valid 1-run base64 deltas (3 plain bytes for 4 of output); the
    // inner delta's output (the decoded runs) is charged to max_memory: the least limit grows by
    // as much as it does.
    #[cfg(feature = "base64")]
    {
        let least = |n: usize| {
            let plain = vec![0x42u8; n];
            let inner = ndelta::encode(b"", &plain);
            // Base64 layer: 0x70, new_len, count=1, gap=0, plain, line=0, code=0, inner.
            let mut delta = vec![0x70];
            for v in [n as u64 / 3 * 4, 1, 0, n as u64, 0, 0] {
                varint(&mut delta, v);
            }
            delta.extend_from_slice(&inner);
            let expected = ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default()).unwrap();
            assert_eq!(expected.len(), n / 3 * 4);
            least_memory(b"", &delta, n / 3 * 4, &expected)
        };
        let (small, large) = (least(3072), least(30_720));
        assert!(small >= 3072 && large - small >= 30_720 - 3072, "decoded runs not charged: {small} -> {large}");
    }

    // 4. Segmented delta wrapping a container bomb inside an archive_entry group: max_memory must
    // reach worker threads in both in-memory and streaming decoders.
    #[cfg(feature = "containers")]
    {
        let target = 128u64 << 20;
        let mut path_a_inner = vec![0x50];
        varint(&mut path_a_inner, target << 1);
        path_a_inner.extend_from_slice(&[0x00, 0x00, 0x03, 0x01]);
        let mut container = vec![0x40, 8];
        for v in [64u64, 1, 0, 3, target, 2] {
            varint(&mut container, v);
        }
        container.extend_from_slice(&path_a_inner);
        // Segmented core delta (version 2, layout=2 segmented): two groups so threads=2 actually
        // runs on worker threads. Group 1 is a 64 KiB literal segment; group 2 is an archive_entry
        // wrapping the 64-byte container bomb (128 MiB declared inner body).
        let seg1_len = 64usize << 10;
        let seg1_delta = ndelta::encode(b"", &vec![0u8; seg1_len]);
        let entry1 = [&[0u8][..], &seg1_delta].concat();
        let entry2 = [&[0u8][..], &container].concat();
        let total_len = (seg1_len + 64) as u64;
        let mut seg = Vec::new();
        for v in [(total_len * 2) << 4 | (2 << 2) | 0b10, 16] {
            varint(&mut seg, v);
        }
        for e in [&entry1, &entry2] {
            varint(&mut seg, 0); // cursor delta
            varint(&mut seg, ((e.len() as u64) << 2) | 2);
            varint(&mut seg, 1);
            varint(&mut seg, 2);
            seg.extend_from_slice(e);
        }

        for threads in [1, 2] {
            let opts = ndelta::DecodeOptions::default().max_output(seg1_len + 64).max_memory(Some(64 << 10)).threads(threads);
            for r in every(b"", &seg, opts) {
                assert_eq!(r, Err(ndelta::Error::TooLarge), "threads={threads}");
            }
        }

        // 5. History delta containing a container bomb in an earlier Version::Delta.
        let history = [ndelta::Version::Data(b""), ndelta::Version::Delta(&container)];
        let d2 = ndelta::encode(b"x", b"y");
        let opts = ndelta::DecodeOptions::default().max_output(64).max_memory(Some(64 << 10));
        assert_eq!(ndelta::decode_with(&history, &d2, opts), Err(ndelta::Error::TooLarge));
    }
}

#[cfg(feature = "fonts")]
fn sfnt_with_glyphs(glyphs: &[Vec<u8>]) -> Vec<u8> {
    let (mut glyf, mut offsets) = (Vec::new(), vec![0usize]);
    for g in glyphs {
        glyf.extend_from_slice(g);
        if glyf.len() % 2 == 1 {
            glyf.push(0);
        }
        offsets.push(glyf.len());
    }
    let mut loca = Vec::with_capacity(offsets.len() * 4);
    for o in offsets {
        loca.extend_from_slice(&u32::try_from(o).unwrap().to_be_bytes());
    }
    let mut head = vec![0u8; 54];
    head[51] = 1; // indexToLocFormat = long
    let tables: [(&[u8; 4], &Vec<u8>); 3] = [(b"glyf", &glyf), (b"head", &head), (b"loca", &loca)];
    let mut out = vec![0, 1, 0, 0, 0, 3, 0, 32, 0, 1, 0, 16];
    let mut at = 12 + 16 * tables.len();
    for (tag, t) in tables {
        out.extend_from_slice(&tag[..]);
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&u32::try_from(at).unwrap().to_be_bytes());
        out.extend_from_slice(&u32::try_from(t.len()).unwrap().to_be_bytes());
        at += t.len().next_multiple_of(4);
    }
    for (_, t) in tables {
        out.extend_from_slice(t);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    out
}

/// `DecodeOptions::max_memory` bounds the font v2 (`0x80`, `mode >= 3`) layer's transformed base
/// and transformed new font: the least limit decodes on every decoder, one byte less does not.
#[cfg(feature = "fonts")]
#[test]
fn max_memory_bounds_font_v2() {
    let simple_glyph = |k: usize, n_pts: usize| -> Vec<u8> {
        let (mut dxs, mut dys) = (Vec::with_capacity(n_pts), Vec::with_capacity(n_pts));
        let (mut x, mut y) = (0i16, 0i16);
        let (mut x_min, mut y_min, mut x_max, mut y_max) = (i16::MAX, i16::MAX, i16::MIN, i16::MIN);
        let mut s = (k as u64).wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        for _ in 0..n_pts {
            s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            let (dx, dy) = (1 + ((s >> 40) % 200) as u8, 1 + ((s >> 48) % 200) as u8);
            (x, y) = (x.wrapping_add(i16::from(dx)), y.wrapping_add(i16::from(dy)));
            (x_min, y_min, x_max, y_max) = (x_min.min(x), y_min.min(y), x_max.max(x), y_max.max(y));
            dxs.push(dx);
            dys.push(dy);
        }
        let mut g = Vec::with_capacity(14 + 3 * n_pts);
        for v in [1i16, x_min, y_min, x_max, y_max] {
            g.extend_from_slice(&v.to_be_bytes());
        }
        g.extend_from_slice(&u16::try_from(n_pts - 1).unwrap().to_be_bytes());
        g.extend_from_slice(&0u16.to_be_bytes());
        g.extend((0..n_pts).map(|i| if i % 2 == 0 { 0x37 } else { 0x36 }));
        g.extend_from_slice(&dxs);
        g.extend_from_slice(&dys);
        g
    };
    let mut gs: Vec<Vec<u8>> = (0..500).map(|k| simple_glyph(k, 20 + (k % 12))).collect();
    let base_font = sfnt_with_glyphs(&gs);
    for (idx, seed) in [(50, 9001), (150, 9002), (250, 9003), (350, 9004)] {
        gs[idx] = simple_glyph(seed, 38);
    }
    let new_font = sfnt_with_glyphs(&gs);
    let v2_delta = ndelta::encode_with(&base_font, &new_font, ndelta::Options::level(4).threads(1));
    assert_eq!(v2_delta[0], 0x80, "expected font layer");
    let read_v = |buf: &[u8], pos: &mut usize| -> u64 {
        let (mut v, mut shift) = (0u64, 0u32);
        loop {
            let b = buf[*pos];
            *pos += 1;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return v;
            }
            shift += 7;
        }
    };
    let mut pos = 1;
    assert_eq!(read_v(&v2_delta, &mut pos), new_font.len() as u64);
    let mode = read_v(&v2_delta, &mut pos);
    assert!(mode >= 3, "expected font v2 mode >= 3, got {mode}");
    // The transformed base and the transformed new font decoded against it (at most twice its
    // length and 64 KiB) are charged. The base's: three times its streams (its `glyf`, `loca`,
    // 11 bytes a glyph, a byte a contour and 3 a point), the font, 8 bytes a glyph and 2 MiB.
    let table = |tag: &[u8]| (0..3).map(|k| &base_font[12 + 16 * k..28 + 16 * k]).find(|r| &r[..4] == tag).map(|r| u32::from_be_bytes(r[12..16].try_into().unwrap()) as usize).unwrap();
    let points: usize = (0..500).map(|k| 1 + 3 * (20 + k % 12)).sum();
    let streams = table(b"glyf") + table(b"loca") + 11 * 500 + points;
    let charge = 3 * streams + base_font.len() + 8 * 500 + (2 << 20);
    let needed = least_memory(&base_font, &v2_delta, new_font.len(), &new_font);
    let most = charge + 2 * new_font.len() + (1 << 16) + 64;
    assert!((charge..=most).contains(&needed), "font v2 needed {needed}, from {charge} to {most}");
}

fn callsite_elf_for_test(n: u32, from: u32, shift: u32) -> Vec<u8> {
    let uleb = |mut v: u32, out: &mut Vec<u8>| loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        out.push(if v == 0 { b } else { b | 0x80 });
        if v == 0 {
            break;
        }
    };
    let addr = |at: usize| 0x40_0000u32 + u32::try_from(at).unwrap();
    let frames = 0x40usize;
    let mut d = vec![0u8; frames];
    d[..6].copy_from_slice(b"\x7fELF\x02\x01");
    d.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 1, b'z', b'L', b'R', 0, 1, 0x78, 16, 2, 0x1b, 0x1b, 0, 0, 0, 0, 0]);
    let mut lsdas = Vec::new();
    for k in 0..n {
        let extra = if k >= from { shift } else { 0 };
        let mut table = Vec::new();
        let mut sites = vec![(4 + extra, 8, 0, 0), (20 + extra, 6, 60 + extra, 1), (40 + extra, 12, 70 + extra, 0)];
        if k >= from && k % 2 == 0 {
            sites.insert(1, (14 + extra, 3, 50 + extra, 2));
        }
        for (start, len, pad, action) in sites {
            for v in [start + k % 3, len, pad, action] {
                uleb(v, &mut table);
            }
        }
        let mut lsda = vec![0xff, 0xff, 1];
        uleb(u32::try_from(table.len()).unwrap(), &mut lsda);
        lsda.extend_from_slice(&table);
        lsdas.push(lsda);
    }
    let fdes = d.len();
    let except = fdes + 28 * n as usize + 4;
    let mut at = except;
    for (k, lsda) in lsdas.iter().enumerate() {
        let here = d.len();
        let fields = [24u32, u32::try_from(here + 4 - frames).unwrap(), (0x1000 + 128 * u32::try_from(k).unwrap()).wrapping_sub(addr(here + 8)), 100];
        d.extend(fields.iter().flat_map(|v| v.to_le_bytes()));
        d.push(4);
        d.extend_from_slice(&addr(at).wrapping_sub(addr(here + 17)).to_le_bytes());
        d.extend_from_slice(&[0; 7]);
        at += lsda.len().next_multiple_of(4);
    }
    d.extend_from_slice(&[0; 4]);
    for lsda in &lsdas {
        d.extend_from_slice(lsda);
        d.resize(d.len().next_multiple_of(4), 0);
    }
    let names = d.len();
    d.extend_from_slice(b"\0.eh_frame\0.gcc_except_table\0.shstrtab\0");
    let shoff = d.len();
    d[0x28..0x30].copy_from_slice(&(shoff as u64).to_le_bytes());
    d[0x3a..0x40].copy_from_slice(&[0x40, 0, 4, 0, 3, 0]);
    d.extend_from_slice(&[0u8; 0x40]);
    for (name, start, end, kind) in [(1u32, frames, except, 1u32), (11, except, names, 1), (30, names, shoff, 3)] {
        let mut header = [0u8; 0x40];
        header[..4].copy_from_slice(&name.to_le_bytes());
        header[4..8].copy_from_slice(&kind.to_le_bytes());
        let fields = [u64::from(addr(start)), start as u64, (end - start) as u64];
        header[0x10..0x28].copy_from_slice(&fields.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>());
        d.extend_from_slice(&header);
    }
    d
}

/// `DecodeOptions::max_memory` bounds the callsite filter (`0x20`, filter 14): the base's rows and
/// the rows stream decoded against them are charged, at a boundary every decoder keeps.
#[test]
fn max_memory_bounds_callsite_filter() {
    let least = |from: u32| {
        let (base_elf, new_elf) = (callsite_elf_for_test(80, 80, 0), callsite_elf_for_test(80, from, 40));
        let cs_delta = ndelta::encode_with(&base_elf, &new_elf, ndelta::Options::level(3).threads(1));
        assert_eq!(&cs_delta[..2], &[0x20, 14], "expected callsite filter 14");
        let (mut rows_len, mut shift, mut pos) = (0usize, 0u32, 2usize);
        loop {
            let b = cs_delta[pos];
            pos += 1;
            rows_len |= usize::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        let stream = ndelta::decoded_len(80 * 3 * 16, &cs_delta[pos..pos + rows_len]).unwrap();
        (stream, least_memory(&base_elf, &cs_delta, new_elf.len(), &new_elf))
    };
    // Tables with more call sites: a longer rows stream, charged as it is decoded (both cases
    // past the 3 bytes a frame byte the tables are found in).
    let ((short, small), (long, large)) = (least(10), least(0));
    assert!(long > short && small >= short && large - small >= long - short, "rows stream {short} -> {long}, least {small} -> {large}");
}

/// A thin x86-64 Mach-O image whose `__TEXT,__unwind_info` (40 bytes, version 1) has a
/// one-entry first-level index (function offset 0, no page) whose LSDA index offset is `lsda`.
fn macho_unwind_info(lsda: u32) -> Vec<u8> {
    let commands = 72 + 80u32;
    let info_at = 32 + commands as usize;
    let mut d = vec![0u8; info_at + 40];
    d[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
    d[4..8].copy_from_slice(&0x0100_0007u32.to_le_bytes());
    for (at, v) in [(16, 1), (20, commands), (32, 0x19), (36, commands), (96, 1)] {
        d[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    d[40..46].copy_from_slice(b"__TEXT");
    d[104..117].copy_from_slice(b"__unwind_info");
    d[120..126].copy_from_slice(b"__TEXT");
    d[144..152].copy_from_slice(&40u64.to_le_bytes());
    d[152..156].copy_from_slice(&u32::try_from(info_at).unwrap().to_le_bytes());
    for (k, v) in [1u32, 28, 0, 28, 0, 28, 1, 0, 0, lsda].iter().enumerate() {
        d[info_at + 4 * k..info_at + 4 * k + 4].copy_from_slice(&v.to_le_bytes());
    }
    d
}

/// Filter 12 undone on data whose `__unwind_info` locates a table outside it (an empty LSDA
/// index past its end): the table is left alone, not sliced out of bounds (finding 1). The base
/// has the table (the filter needs it there), the inner delta copies nothing from it.
#[test]
fn unwind_tables_outside_their_section_are_left_alone() {
    let base = macho_unwind_info(28);
    for lsda in [28, 40, 41, 99_999, u32::MAX] {
        let image = macho_unwind_info(lsda);
        let literal = ndelta::encode_with(&vec![0xee; base.len()][..], &image, ndelta::Options::level(1));
        let delta = [&[0x20u8, 12][..], &literal].concat();
        let out = decoded(&base, &delta, ndelta::DecodeOptions::default()).unwrap();
        assert_eq!(out, image, "lsda {lsda}");
        let mut other = image.clone();
        other.extend_from_slice(b"more");
        assert_eq!(ndelta::decode(&image[..], &ndelta::encode(&image[..], &other)).unwrap(), other);
    }
}

/// `lines` lines of words picked by a xorshift from `seed`.
fn text(seed: u64, lines: usize) -> Vec<u8> {
    const WORDS: [&str; 16] = ["delta", "base", "the", "of", "new", "data", "segment", "copy", "literal", "stream", "range", "coder", "and", "a", "byte", "end"];
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut out = Vec::new();
    for _ in 0..lines {
        for _ in 0..8 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            out.extend_from_slice(WORDS[usize::try_from(x % 16).unwrap()].as_bytes());
            out.push(b' ');
        }
        out.push(b'\n');
    }
    out
}

/// A level 0 delta's implicit last copy (the operations end inside a copy of one byte from the
/// base: it goes on to the end) past the end of the base is corrupt on every path, including the
/// parallel and streamed ones, and its length cannot wrap on 32-bit targets (finding 4).
#[test]
fn level0_tail_copies_stay_in_the_base() {
    let tail = |new_len: u64| {
        let mut delta = vec![0x50];
        varint(&mut delta, (new_len - 3) << 1);
        delta.extend_from_slice(&[2, 4]);
        delta
    };
    for new_len in [5, 8 << 20] {
        assert_eq!(decoded(b"abc", &tail(new_len), ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt), "{new_len}");
    }
    // 2^32 - 1 bytes: in memory too large for a 32-bit target, corrupt to its streams.
    let r = every(b"abc", &tail(u64::from(u32::MAX)), ndelta::DecodeOptions::default());
    assert!(r[..3].iter().all(|r| matches!(r, Err(ndelta::Error::Corrupt | ndelta::Error::TooLarge))), "{r:?}");
    assert!(r[3..].iter().all(|r| *r == Err(ndelta::Error::Corrupt)), "{r:?}");
}

/// A level 0 delta, and a fast-layout delta of nothing, end with their operations: bytes after
/// them are corrupt, as after a segmented level 0 delta's (finding 9).
#[test]
fn level0_and_empty_fast_deltas_end_with_their_operations() {
    let (base, new) = (&text(1, 400)[..], &text(2, 400)[..]);
    let level0 = ndelta::encode_with(base, new, ndelta::Options::level(0));
    assert_eq!(level0[0], 0x50);
    assert_eq!(decoded(base, &level0, ndelta::DecodeOptions::default()).unwrap(), new);
    // Nothing from three bytes: level 0, and the fast layout (head: size difference -3, layout 3).
    for delta in [&[0x50u8, 5][..], &[0x5e]] {
        assert_eq!(decoded(b"abc", delta, ndelta::DecodeOptions::default()).unwrap(), b"");
    }
    for delta in [&level0[..], &[0x50, 5], &[0x5e]] {
        for tail in [&[0u8][..], b"TRAILING GARBAGE"] {
            let base = if delta.len() > 2 { base } else { &b"abc"[..] };
            assert_eq!(decoded(base, &[delta, tail].concat(), ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt));
        }
    }
}

/// Bytes after a range-coded stream (the inline and separated layouts, and a segmented delta's
/// entries in them) that its decoder never reads are corrupt to every entry point (finding 9).
#[test]
fn range_coded_streams_end_where_their_decoder_does() {
    let base = text(3, 3000);
    let mut new = base.clone();
    new.splice(10_000..10_400, text(4, 40));
    new.extend_from_slice(&text(5, 300));
    let mut layouts = std::collections::BTreeSet::new();
    for level in 1..=6 {
        let delta = ndelta::encode_with(&base[..], &new[..], ndelta::Options::level(level));
        let (layers, ..) = ndelta::describe(base.len(), &delta).unwrap();
        layouts.insert(format!("{layers:?}"));
        assert_eq!(decoded(&base, &delta, ndelta::DecodeOptions::default()).unwrap(), new);
        let tailed = [&delta[..], b"TRAILING GARBAGE"].concat();
        assert_eq!(decoded(&base, &tailed, ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt), "level {level}");
    }
    assert!(layouts.len() > 1, "{layouts:?}");
}

/// A `0x90` delta is one zstd frame as FORMAT.md has it, to every entry point: a skippable frame,
/// a frame without its content size or with a dictionary ID field is corrupt, inside filter 8
/// too (where streams read the inner delta's length first); a frame larger than the output limit
/// is too large (finding 6).
#[cfg(feature = "zstd")]
#[test]
fn zstd_layers_are_one_frame_with_its_size() {
    // Magic, single segment with a one-byte content size of 10, one raw block (last) of 10 bytes.
    let frame = |descriptor: &[u8]| [&[0x28u8, 0xb5, 0x2f, 0xfd][..], descriptor, &[10, 0x51, 0, 0], b"0123456789"].concat();
    let good = [&[0x90u8][..], &frame(&[0x20])].concat();
    assert_eq!(decoded(b"", &good, ndelta::DecodeOptions::default()).unwrap(), b"0123456789");
    assert_eq!(ndelta::decoded_len(0, &good), Ok(10));
    assert_eq!(decoded(b"", &good, ndelta::DecodeOptions::default().max_output(5)), Err(ndelta::Error::TooLarge));
    let skippable = [0x90u8, 0x50, 0x2a, 0x4d, 0x18, 0, 0, 0, 0];
    let sizeless = [0x90u8, 0x28, 0xb5, 0x2f, 0xfd, 0, 0, 1, 0, 0];
    let dictionary = [&[0x90u8][..], &frame(&[0x21, 0])].concat();
    for delta in [&skippable[..], &sizeless, &dictionary] {
        refused(b"", delta, ndelta::Error::Corrupt);
        refused(b"", &[&[0x20, 8, 0][..], delta].concat(), ndelta::Error::Corrupt);
    }
}

/// A segmented delta's entry body longer than its cap (`2 * (1 << log) + 2^20` bytes a segment)
/// is corrupt to every entry point (finding 7: the cap held in streams only).
#[test]
fn segment_bodies_are_capped_on_every_path() {
    for extra in [0usize, 1] {
        // Rebuilds 1 byte from nothing: segments of 2^16 bytes, one inline entry at cursor 0.
        let len = 2 * (1 << 16) + (1 << 20) + extra;
        let mut delta = Vec::new();
        varint(&mut delta, 2 << 4 | 2 << 2 | 0b10);
        varint(&mut delta, 16);
        varint(&mut delta, 0);
        varint(&mut delta, (len as u64) << 2);
        delta.resize(delta.len() + len, 0x55);
        assert_eq!(decoded(b"", &delta, ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt), "{extra}");
    }
}

/// `describe` refuses what `decoded_len` refuses (finding 11b): a filter 5 layer whose container
/// wraps a checked delta, a splice whose header does not parse.
#[test]
fn describe_refuses_what_decoded_len_refuses() {
    let checked = [&[0xb0u8][..], &core(), &[0, 0, 0, 0]].concat();
    #[cfg(feature = "containers")]
    refused(b"", &[&[0x20u8, 5, 0, 0x40, 0, 1, 0][..], &checked].concat(), ndelta::Error::Corrupt);
    // A splice replacing a region at a prefix past the base.
    for delta in [&[0b0000_0001u8, 0xff][..], &[0x01]] {
        let len = ndelta::decoded_len(0, delta);
        assert!(len.is_err());
        assert_eq!(ndelta::describe(0, delta).map(|d| d.2), len.map(|_| 1));
    }
    let _ = checked;
}

/// Bytes from bits, least significant first.
fn bits_to_bytes(bits: &[u8]) -> Vec<u8> {
    bits.chunks(8).map(|c| c.iter().enumerate().fold(0, |b, (k, &bit)| b | bit << k)).collect()
}

/// Numbers read from a delta never wrap or drop bits (findings 10, 13): a splice whose inserted
/// count's Exp-Golomb code is past 64 bits (it wrapped to 0), varints of more than 10 bytes or
/// past 64 bits are corrupt to every entry point; data ending inside a varint is truncated.
#[test]
fn numbers_past_64_bits_are_corrupt() {
    // Splice at the end, nothing removed; the inserted count: 62 zeros, a one, 62 bits (2^62 + 1
    // with the leading one), 2 low bits: ((2^62 + 1) - 1) << 2 = 2^64.
    let mut bits = vec![1, 0, 1, 0];
    bits.extend([0; 62]);
    bits.push(1);
    bits.push(1);
    bits.extend([0; 61]);
    bits.extend([0, 0]);
    refused(b"", &bits_to_bytes(&bits), ndelta::Error::Corrupt);
    // A core header: 12 bytes with the high bit, and 10 bytes whose last is 2.
    refused(b"", &[0x82; 12], ndelta::Error::Corrupt);
    refused(b"", &[&[0x82; 9][..], &[2]].concat(), ndelta::Error::Corrupt);
    refused(b"", &[0x82; 9], ndelta::Error::Truncated);
}

/// A font delta's declared length is held against the caller's output limit as soon as it is
/// read, before the base value (clean-room round 2, class LV: a reserved base value after a length
/// over the limit was an unsupported version); with no limit set, a length past the address space
/// is too large on 32-bit targets only after the header, so a reserved base value is that on any
/// target, whatever the length (finding 15).
#[cfg(feature = "fonts")]
#[test]
fn font_lengths_and_versions_read_alike_on_every_target() {
    let core = core();
    for (base, limited, expected) in [(0u8, true, ndelta::Error::TooLarge), (9, true, ndelta::Error::TooLarge), (9, false, ndelta::Error::UnsupportedVersion)] {
        let options = if limited { ndelta::DecodeOptions::default().max_output(1 << 20) } else { ndelta::DecodeOptions::default() };
        let mut delta = vec![0x80];
        varint(&mut delta, 1 << 40);
        delta.push(base);
        delta.extend_from_slice(&core);
        assert_eq!(decoded(b"", &delta, options), Err(expected), "base {base}");
        // Cut after the length: too large to a limited decode as well (before: truncated).
        if limited {
            let cut = &delta[..delta.len() - 1 - core.len()];
            assert_eq!(decoded(b"", cut, options), Err(ndelta::Error::TooLarge));
        }
    }
}

/// A font v2 glyph map whose base glyph is past 63 bits is corrupt, not an overflow (finding 16:
/// it panicked in debug builds), also where the map is read without a base font (the check of
/// layers inside layers reads it before the base is looked at).
#[cfg(feature = "fonts")]
#[test]
fn glyph_map_positions_do_not_overflow() {
    // Version 2 (base field 4), 10 glyphs, one run: one glyph on, base glyph 1 + (2^63 - 1).
    let mut delta = vec![0x80, 10, 4, 10, 1, 1];
    varint(&mut delta, u64::MAX - 1);
    delta.push(1);
    delta.extend_from_slice(&core());
    // decoded_len too, on every target (review 3, finding 7: it read the map against any count).
    refused(b"", &delta, ndelta::Error::Corrupt);
}

/// A reserved map kind of filter 5 is an unsupported version, whatever stream it names
/// (finding 12: one past the base's streams gave Corrupt).
#[cfg(feature = "containers")]
#[test]
fn reserved_map_kinds_are_unsupported() {
    for kind in [0u8, 2, 4, 99, 255] {
        for k in [0u8, 50] {
            refused(b"", &[0x20, 5, 1, k, kind, 0, 0x40, 0, 0, 0, 0x02], ndelta::Error::UnsupportedVersion);
        }
    }
}

/// A segmented delta rebuilding one byte from nothing with one archive entry: an empty base slice
/// and `inner`, the entry's delta.
fn archive_of(inner: &[u8]) -> Vec<u8> {
    let entry = [&[0u8][..], inner].concat();
    let mut delta = Vec::new();
    for v in [2 << 4 | 2 << 2 | 0b10, 16, 0, (entry.len() as u64) << 2 | 2, 1, 2] {
        varint(&mut delta, v);
    }
    delta.extend_from_slice(&entry);
    delta
}

/// The grammar holds below ordinary filters, filter 10 and the word layer too: a segmented core
/// delta's archive entries are walked wherever it stands (review 3, finding 1: filter 1 around an
/// archive entry around filter 1, nested deep, overflowed the stack; filter 8 inside filter 8
/// across filter 1 and an archive entry decoded).
#[test]
fn archive_entries_below_simple_layers_follow_the_grammar() {
    // Filter 1 on an ARM64 base (it needs one), its archive entry's slice the whole base.
    let arm = arm64_base();
    let x = ndelta::encode(&arm[..], b"x");
    let filter1 = |inner: &[u8]| [&[0x20u8, 1][..], &archive_over(&arm, inner)].concat();
    // 5,000 deep: far past a test thread's stack before (each level a few nested decodes).
    let mut deep = x.clone();
    for _ in 0..5_000 {
        deep = filter1(&deep);
    }
    refused(&arm, &deep, ndelta::Error::Corrupt);
    refused(&arm, &filter1(&filter1(&x)), ndelta::Error::Corrupt);
    let table = [0x20u8, 8, 1, 0, 1, 0, 12];
    let signed = [&table[..], &filter1(&[&table[..], &x].concat())].concat();
    refused(&arm, &signed, ndelta::Error::Corrupt);
    let checked = [&[0xb0u8][..], &x, &[0, 0, 0, 0]].concat();
    refused(&arm, &filter1(&checked), ndelta::Error::Corrupt);
    let checked = [&[0xb0u8][..], &core(), &[0, 0, 0, 0]].concat();
    for head in [&[0x20, 10, 0][..], &[0xa0, 0]] {
        refused(b"a", &[head, &archive_of(&checked)].concat(), ndelta::Error::Corrupt);
    }
    // One archive entry below a simple filter, as allowed, decodes.
    assert_eq!(decoded(&arm, &filter1(&x), ndelta::DecodeOptions::default()).unwrap(), b"x");
}

/// The 64-byte header of a little-endian ARM64 ELF64 image (what filter 1 needs in the base).
fn arm64_base() -> Vec<u8> {
    let mut arm = vec![0u8; 64];
    arm[..6].copy_from_slice(b"\x7fELF\x02\x01");
    arm[18] = 183;
    arm
}

/// A segmented delta rebuilding one byte after `base` with one archive entry: the whole base as
/// its slice and `inner`, the entry's delta against it.
fn archive_over(base: &[u8], inner: &[u8]) -> Vec<u8> {
    let mut entry = Vec::new();
    varint(&mut entry, base.len() as u64);
    entry.extend_from_slice(inner);
    let mut delta = Vec::new();
    // The size difference 1 - base length, zigzagged.
    for v in [(2 * base.len() as u64 - 3) << 4 | 2 << 2 | 0b10, 16, 0, (entry.len() as u64) << 2 | 2, 1, 2] {
        varint(&mut delta, v);
    }
    delta.extend_from_slice(&entry);
    delta
}

/// zstd raw and RLE blocks are held to the frame's declared content size, as compressed blocks
/// are (review 3, finding 2: a frame declaring 0 bytes allocated up to the output limit, 3 GiB from
/// 100 KB of RLE blocks).
#[cfg(feature = "zstd")]
#[test]
fn zstd_blocks_stay_within_the_content_size() {
    // Magic, a 4-byte content size of 0 and a window of 128 KiB; RLE blocks of 128 KiB, then a raw one.
    let mut rle = vec![0x90, 0x28, 0xb5, 0x2f, 0xfd, 0x80, 0x38, 0, 0, 0, 0];
    for last in [0u32, 0, 1] {
        rle.extend_from_slice(&((128 << 10 << 3) | 1 << 1 | last).to_le_bytes()[..3]);
        rle.push(0x41);
    }
    // Single segment (as encoders write it), a content size of 2, RLE blocks of 2.
    let mut single = vec![0x90, 0x28, 0xb5, 0x2f, 0xfd, 0x20, 2];
    for last in [0u8, 0, 1] {
        single.extend_from_slice(&[0x12 | last, 0, 0, 0x41]);
    }
    let raw = [0x90u8, 0x28, 0xb5, 0x2f, 0xfd, 0x20, 2, 0x19, 0, 0, b'a', b'b', b'c'];
    for delta in [&rle[..], &single, &raw] {
        for options in [ndelta::DecodeOptions::default(), ndelta::DecodeOptions::default().max_output(1 << 20)] {
            assert_eq!(decoded(b"", delta, options), Err(ndelta::Error::Corrupt));
        }
    }
}

/// A range-coded stream ends exactly as the encoder ends one (review 3, finding 3: the decoder
/// having read to the end let 1-4 arbitrary bytes follow, as the encoder trims at least 3 zero
/// bytes it reads past the end, and up to 8 zeros): no byte may follow a real delta's stream, nor
/// a zero the encoder would have trimmed, nor can an empty stream hold any byte.
#[test]
fn range_coded_streams_end_exactly() {
    let base = text(6, 3000);
    let mut new = base.clone();
    new.splice(20_000..20_300, text(7, 30));
    for level in 3..=6 {
        let delta = ndelta::encode_with(&base[..], &new[..], ndelta::Options::level(level));
        assert_eq!(decoded(&base, &delta, ndelta::DecodeOptions::default()).unwrap(), new);
        for tail in [&[0x01u8][..], &[0xff], &[0], &[0, 0], &[0; 9], &[0xde, 0xad], &[0xde, 0xad, 0xbe], &[0xde, 0xad, 0xbe, 0xef]] {
            assert!(decoded(&base, &[&delta[..], tail].concat(), ndelta::DecodeOptions::default()).is_err(), "level {level} {tail:x?}");
        }
    }
    // Inline and separated layouts of nothing, followed by bytes.
    for delta in [&[0x02u8, 0xde, 0xad, 0xbe, 0xef][..], &[0x02, 0xde], &[0x02, 0], &[0x06, 0, 0, 0xde, 0xad, 0xbe, 0xef]] {
        assert_eq!(decoded(b"", delta, ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt), "{delta:x?}");
    }
}

/// `decode_mapped_mut` maps a delta cut short inside filter 8 to `Truncated`, as the other
/// entry points do (review 3, finding 4: it gave a raw `UnexpectedEof`).
#[test]
fn mapped_filter8_cut_short_is_truncated() {
    // One table (a page of 1 byte from 0), then the inner delta cut inside its first varint.
    assert_eq!(decoded(&[0x55; 248], &[0x20, 0x08, 0x01, 0x00, 0x01, 0x00, 0x0c, 0xda], ndelta::DecodeOptions::default()), Err(ndelta::Error::Truncated));
}

/// A delta reaching further back than the history given asks for the count it needs, the
/// furthest version back, on every path (review 3, finding 5: decode named the first missing one).
#[test]
fn missing_versions_are_counted_alike() {
    // History layer: versions 4 and 6 back.
    let delta = [&[0x08u8, 2, 3, 1][..], &core()].concat();
    let history = [ndelta::Version::Data(b""); 3];
    for threads in [1, 2] {
        assert_eq!(ndelta::decode_with(&history[..], &delta, ndelta::DecodeOptions::default().threads(threads)), Err(ndelta::Error::NeedsEarlier(6)));
    }
    assert_eq!(ndelta::decoded_len(0, &delta), Err(ndelta::Error::NeedsEarlier(6)));
}

/// `describe` agrees with the decoders (review 3, finding 6): a valid word-layer delta below a
/// history reference is described (its size difference was read against the wrong base), and a
/// checked delta inside filter 5's container below a reference is corrupt to it as to the decoders.
#[test]
fn describe_agrees_with_the_decoders() {
    let v0: Vec<u8> = (0..200).flat_map(|i| format!("implementation configuration specification documentation verification architecture {i}\n").into_bytes()).collect();
    let v2: Vec<u8> = (0..140).flat_map(|i| format!("verification architecture implementation documentation configuration specification {i}\n").into_bytes()).collect();
    let words = ndelta::encode_with(&v0[..], &v2[..], ndelta::Options::level(5));
    let delta = [&[0x04u8][..], &words].concat();
    let history = [ndelta::Version::Data(&v0[..]), ndelta::Version::Data(b"tiny")];
    assert_eq!(ndelta::decode(&history[..], &delta).unwrap(), v2);
    let (layers, _, back) = ndelta::describe(4, &delta).unwrap();
    assert_eq!((layers.len(), layers[1].as_str(), back), (2, "word layer", 2), "{layers:?}");
    let checked = [&[0xb0u8][..], &core(), &[0, 0, 0, 0]].concat();
    // Filter 5 with one map (stream 0, class maps of no bytes), then a container whose header reads
    // (scan flags 8, one kind 3 entry), the checked delta inside.
    let container = [&[0x04u8, 0x20, 5, 1, 0, 1, 0, 0x40, 8, 1, 1, 0, 3, 0, 0][..], &checked].concat();
    assert_eq!(ndelta::decode(&history[..], &container), Err(ndelta::Error::Corrupt));
    assert_eq!(ndelta::describe(0, &container).map(|d| d.2), Err(ndelta::Error::Corrupt));
}

/// `describe` lists a layer this build leaves out rather than refusing it (review 3, finding 6b:
/// built without default features it gave `MissingFeature`): a version 1 font delta, a zstd frame.
#[test]
fn describe_lists_layers_left_out() {
    let font = [&[0x80u8, 1, 0][..], &core()].concat();
    let zstd = [0x90u8, 0x28, 0xb5, 0x2f, 0xfd, 0x20, 1, 0x09, 0, 0, b'x'];
    for (delta, feature) in [(&font[..], "fonts"), (&zstd[..], "zstd")] {
        let (_, features, _) = ndelta::describe(0, delta).unwrap();
        assert!(features.contains(&feature), "{features:?}");
    }
}

/// Every entry point meets a delta's faults in the same order (review 3, finding 7): a container
/// header's scan flags before its length; a segmented delta's entries before bytes after the last
/// one; filter 8's inner delta before its tables (stream decoders checked them first).
#[test]
fn faults_are_met_in_the_same_order() {
    refused(b"", &[0x40, 0x80, 0x80, 0x40], ndelta::Error::UnsupportedVersion);
    // One segment, an archive entry (empty base slice) whose delta has a retired first byte, then a byte more.
    let mut segmented = Vec::new();
    for v in [2 << 4 | 2 << 2 | 0b10, 16, 0, 2 << 2 | 2, 1, 2] {
        varint(&mut segmented, v);
    }
    segmented.extend_from_slice(&[0, 0x10, 0x55]);
    assert_eq!(decoded(b"", &segmented, ndelta::DecodeOptions::default()), Err(ndelta::Error::UnsupportedVersion));
    // The same below filter 1, on an ARM64 base (as the filter needs).
    let arm = arm64_base();
    let mut filtered = vec![0x20u8, 1];
    for v in [(2 * arm.len() as u64 - 3) << 4 | 2 << 2 | 0b10, 16, 0, 2 << 2 | 2, 1, 2] {
        varint(&mut filtered, v);
    }
    filtered.extend_from_slice(&[0, 0x10, 0x55]);
    assert_eq!(decoded(&arm, &filtered, ndelta::DecodeOptions::default()), Err(ndelta::Error::UnsupportedVersion));
    // Filter 8, a table of 1 MiB from 0, around a fast-layout delta of 10 bytes cut after its
    // header: the inner delta's fault first (the tables are checked against what it rebuilds).
    let mut signed = vec![0x20, 8, 1, 0];
    for v in [1 << 20, 0, 12, 20 << 4 | 3 << 2 | 0b10] {
        varint(&mut signed, v);
    }
    assert_eq!(decoded(b"", &signed, ndelta::DecodeOptions::default()), Err(ndelta::Error::Truncated));
    // The same around a whole inner delta of 10 bytes: the tables do not fit it.
    let mut whole = vec![0x20, 8, 1, 0];
    for v in [1 << 20, 0, 12] {
        varint(&mut whole, v);
    }
    whole.extend_from_slice(&ndelta::encode(&b""[..], &[7; 10]));
    assert_eq!(decoded(b"", &whole, ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt));
}

/// Varints are in their shortest form: one ending in a 0 byte after others is corrupt to every
/// entry point, wherever it stands (a core header, a level 0 header, a segmented delta's segment
/// size, which stream decoders read from the reader), as the encoder never writes one.
#[test]
fn varints_are_in_their_shortest_form() {
    refused(b"", &[0x82, 0x00], ndelta::Error::Corrupt);
    refused(b"abc", &[0x50, 0x80, 0x00], ndelta::Error::Corrupt);
    let mut segmented = Vec::new();
    varint(&mut segmented, 2 << 4 | 2 << 2 | 0b10);
    segmented.extend_from_slice(&[0x90, 0x00]);
    segmented.extend_from_slice(&archive_of(&core())[2..]);
    assert_eq!(decoded(b"", &segmented, ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt));
}

/// The fast layout's tANS streams end at their first bit, read backwards: bytes in front of
/// one (after the header), never read, are corrupt to every entry point (review 4, finding 2:
/// 16 bytes inserted after the header of any L1 or L2 delta decoded to the same output).
#[test]
fn fast_streams_end_at_their_first_bit() {
    let base = text(8, 3000);
    let mut new = base.clone();
    new.splice(9_000..9_200, text(9, 20));
    let mut fast = 0;
    for level in [1, 2] {
        let delta = ndelta::encode_with(&base[..], &new[..], ndelta::Options::level(level));
        if ndelta::describe(base.len(), &delta).unwrap().0 != ["fast layout"] {
            continue;
        }
        fast += 1;
        let head = delta.iter().position(|&b| b < 0x80).unwrap() + 1;
        let padded = [&delta[..head], b"LEADING_GARBAGE!", &delta[head..]].concat();
        assert_eq!(decoded(&base, &padded, ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt), "level {level}");
    }
    assert!(fast > 0);
}

/// Segmented stream decoders name a delta's first fault whatever their thread count (review 4,
/// finding 3: on two threads they read entries ahead and named a later entry cut short before an
/// earlier entry's fault).
#[test]
fn segmented_streams_name_the_first_fault_on_any_thread_count() {
    for (delta, expected) in [
        (&[0x8a, 0xcc, 0xed, 0x01, 0x10, 0x00, 0x0e, 0x01, 0x02, 0x00, 0x00, 0x3d][..], ndelta::Error::UnsupportedVersion),
        (&[0xca, 0xf7, 0xee, 0x01, 0x10, 0x00, 0x12, 0x01, 0x02, 0x00, 0x06, 0x00, 0x00], ndelta::Error::Corrupt),
    ] {
        for threads in [1, 2, 8] {
            assert_eq!(decoded(b"", delta, ndelta::DecodeOptions::default().threads(threads)), Err(expected), "{delta:x?} {threads}");
        }
    }
}

/// The walk of layers inside layers refuses the grammar only: a header it cannot read (here a
/// filter number kept for later versions) is left to that layer's decoder, as the doc says, so
/// `decoded_len` and `describe` do not name it before the decoders meet an earlier fault (review 4,
/// finding 4: bytes after a segmented delta's last entry, a font or container whose base does not
/// fit, gave `UnsupportedVersion` there and `Corrupt` or `Truncated` to every decoder).
#[test]
fn the_grammar_walk_leaves_headers_to_the_decoders() {
    let reserved = [0x20u8, 99];
    // No segments (nothing from nothing), then an archive entry holding the reserved filter.
    let mut segmented = vec![0x0a, 16, 0];
    varint(&mut segmented, 3 << 2 | 2);
    segmented.extend_from_slice(&[1, 2, 0]);
    segmented.extend_from_slice(&reserved);
    let font = [&[0x80u8, 10, 2][..], &reserved].concat();
    // Scan flags zlib and skips, one kind 3 entry, a skip list keeping candidate 5 (an empty base
    // has none: corrupt to the decoders).
    let container = [&[0x40u8, 0x88, 0x02, 0, 1, 0, 3, 0, 0, 2, 5][..], &reserved].concat();
    for delta in [&segmented, &font, &container] {
        let refused = decoded(b"", delta, ndelta::DecodeOptions::default());
        assert!(matches!(refused, Err(ndelta::Error::Corrupt | ndelta::Error::Truncated)), "{delta:x?}: {refused:?}");
        assert_ne!(ndelta::decoded_len(0, delta), Err(ndelta::Error::UnsupportedVersion), "{delta:x?}");
        assert_ne!(ndelta::describe(0, delta).map(|d| d.2), Err(ndelta::Error::UnsupportedVersion), "{delta:x?}");
    }
}

/// A container scan naming xz: built without xz, `describe` lists it (review 4, finding 5: the
/// grammar walk's header read gave `MissingFeature`); with it, the container is described.
#[cfg(feature = "containers")]
#[test]
fn describe_lists_a_scan_feature_left_out() {
    // Scan flags xz and zlib, one kind 3 entry (a manifest names a stream, and bit 3 an entry).
    let (_, features, _) = ndelta::describe(0, &[0x40, 0x09, 0, 1, 0, 3, 0, 0, 0x02]).unwrap();
    assert!(features.contains(&"containers") && (cfg!(feature = "xz") || features.contains(&"xz")), "{features:?}");
}

/// A delta in the history reaching further back than the history asks for the count needed, the
/// furthest it reaches (review 4, finding 6: the version rebuild named the first it lacked).
#[test]
fn history_rebuilds_count_what_they_lack() {
    // Version 0 a history delta reaching 2 and 10 back; the new delta its reference.
    let history = [ndelta::Version::Delta(&[0x08, 2, 1, 7, 0x02]), ndelta::Version::Data(b"x")];
    assert_eq!(ndelta::decode(&history[..], &[0x04]), Err(ndelta::Error::NeedsEarlier(12)));
}

/// A zstd frame whose block passes the content size it declares is corrupt whatever the output
/// limit (review 4, finding 7: at a limit equal to the size it was too large).
#[cfg(feature = "zstd")]
#[test]
fn zstd_past_its_content_size_is_corrupt_at_any_limit() {
    // Single segment, content size 2, one raw block of 3 bytes.
    let delta = [0x90u8, 0x28, 0xb5, 0x2f, 0xfd, 0x20, 2, 0x19, 0, 0, b'a', b'b', b'c'];
    for limit in [2, 3, 1 << 20] {
        assert_eq!(decoded(b"", &delta, ndelta::DecodeOptions::default().max_output(limit)), Err(ndelta::Error::Corrupt), "{limit}");
    }
}

/// A splice declaring more than the output limit is too large before its inserted bytes are
/// read, inside filter 8 as alone, to every entry point (review 4, finding 8: in memory it was
/// truncated where the stream decoders said too large, the documented allowance reversed).
/// (Its padding bits are 0: nonzero ones are corrupt, checked before the limit.)
#[test]
fn oversized_splices_are_too_large_first() {
    let delta = [0x20, 0x08, 0x01, 0x00, 0x01, 0x00, 0x0c, 0x71, 0x25, 0x00, 0x00, 0x00, 0x74, 0x61, 0x69, 0x0c, 0, 0, 0, 0, 0, 0, 0, 0];
    assert_eq!(decoded(&[0x55; 248], &delta, ndelta::DecodeOptions::default().max_output(256 << 10)), Err(ndelta::Error::TooLarge));
}

/// A container stream of manifest kind 1 (xz) needs no scan flag: a build without the xz
/// feature refuses it as missing that feature, not as corrupt (lib, frozen case
/// xz-without-scan-flag.hand: its stream became a failed rebuild, Corrupt).
#[cfg(feature = "containers")]
#[test]
fn xz_entries_without_a_scan_flag_need_the_xz_feature() {
    // Scan flags 0, nothing new, one stream: gap 0, kind 1, no plain text, no own bytes.
    let delta = [&[0x40u8, 0, 0, 1, 0, 1, 0, 0][..], &core()].concat();
    let refused = decoded(b"", &delta, ndelta::DecodeOptions::default());
    if cfg!(feature = "xz") {
        assert!(refused.as_ref().is_err_and(|e| !matches!(e, ndelta::Error::MissingFeature(_))), "{refused:?}");
    } else {
        assert_eq!(refused, Err(ndelta::Error::MissingFeature("xz")));
        assert_eq!(ndelta::decoded_len(0, &delta), Err(ndelta::Error::MissingFeature("xz")));
    }
}

/// A segmented delta under a filter names its first fault in segment order on any thread count,
/// every time (review 5: on 2+ threads the segment that finished first was named, Corrupt or
/// Truncated by the run).
#[test]
fn filtered_segments_name_the_first_fault_every_time() {
    // Filter 1 around 8 segments of 2^16 bytes against 512 KiB of zeros, enough work for several
    // threads: segment 0 a separated delta of 65,536 stored literals and a range-coded stream that
    // does not end (corrupt, after the literals), segment 1 cut short (truncated at once), the
    // others as segment 0.
    let base = vec![0u8; 512 << 10];
    let mut slow = Vec::new();
    varint(&mut slow, 65_536 << 3);
    slow.push(0);
    slow.extend(std::iter::repeat_n(b'A', 65_536));
    slow.extend_from_slice(&[0xff; 5]);
    let mut delta = vec![0x20, 1, 0x0a, 16];
    for k in 0..8 {
        let body = if k == 1 { &[0x80][..] } else { &slow[..] };
        varint(&mut delta, 0);
        varint(&mut delta, (body.len() as u64) << 2 | 1);
        delta.extend_from_slice(body);
    }
    for _ in 0..20 {
        for threads in [1, 2, 4] {
            let mut out = Vec::new();
            let got = ndelta::decode_mapped_mut(&mut base.clone(), &delta, &mut out, ndelta::DecodeOptions::default().threads(threads)).map_err(|e| error(&e));
            assert_eq!(got.map(|_| ()), Err(ndelta::Error::Corrupt), "{threads} threads");
        }
    }
    assert_eq!(decoded(&base, &delta, ndelta::DecodeOptions::default().threads(2)), Err(ndelta::Error::Corrupt));
}

/// A layer cut short right after its header, its inner delta missing, is truncated at every
/// entry point: the first byte of the delta it wraps is read past the end (clean-room round 2,
/// classes W and T: the word layer, ordinary filters, filter 5 and filter 14's rows answered
/// corrupt, taking the missing byte for a wrong one; base64 and font layers answered truncated).
#[test]
fn layers_cut_after_their_header_are_truncated() {
    let base = b"a base with words, words and words again".repeat(4);
    // Filter 7, and filter 27 after Go's two offsets.
    refused(&base, &[0x20, 0x07], ndelta::Error::Truncated);
    refused(&base, &[0x20, 0x1b, 0x01, 0x02], ndelta::Error::Truncated);
    // Filter 14: a rows' delta of no bytes, read after the inner delta.
    let mut delta = vec![0x20, 0x0e, 0x00];
    delta.extend_from_slice(&ndelta::encode(&base[..], &base));
    assert_eq!(decoded(&base, &delta, ndelta::DecodeOptions::default()), Err(ndelta::Error::Truncated));
    // A wrong first byte is still the grammar's.
    refused(&base, &[0x20, 0x07, 0x40], ndelta::Error::Corrupt);
    #[cfg(feature = "words")]
    refused(&base, &[0xa0, 0x00], ndelta::Error::Truncated);
    #[cfg(feature = "containers")]
    refused(&base, &[0x20, 0x05, 0x01, 0x00, 0x01, 0x00], ndelta::Error::Truncated);
}

/// Filter 8's tables are checked field by field as they are read: a limit of 0 or a page size's
/// log outside 12 to 16 is corrupt where the header is cut short after it, and before the inner
/// delta is read (clean-room round 2: truncated, or the inner delta's answer, before).
#[test]
fn filter8_fields_are_checked_as_they_are_read() {
    // Two tables; the first's page log 9 (or its limit 0), then the header cut short.
    refused(b"", &[0x20, 0x08, 0x02, 0x00, 0x01, 0x00, 0x09], ndelta::Error::Corrupt);
    refused(b"", &[0x20, 0x08, 0x02, 0x00, 0x00], ndelta::Error::Corrupt);
    // One table with page log 9, then an inner delta with a first byte kept for later versions.
    refused(b"", &[0x20, 0x08, 0x01, 0x00, 0x01, 0x00, 0x09, 0x00], ndelta::Error::Corrupt);
    // A good table cut short is truncated still.
    refused(b"", &[0x20, 0x08, 0x02, 0x00, 0x01, 0x00, 0x0c], ndelta::Error::Truncated);
}

/// A layer of a kind open above it is refused by its first byte, before its header is read
/// (clean-room round 2, classes N and RF; lib's P3): a font layer inside a font layer whose base
/// value is kept for later versions, and a base64 layer inside base64 cut after its first byte,
/// are corrupt (before: the inner header's own error, unsupported version or truncated).
#[cfg(all(feature = "fonts", feature = "base64"))]
#[test]
fn open_kinds_are_refused_by_their_first_byte() {
    refused(b"", &[0x80, 10, 0, 0x80, 1, 0x57], ndelta::Error::Corrupt);
    refused(b"", &[0x70, 10, 0, 0x70], ndelta::Error::Corrupt);
}

/// A base64 layer's length is held against the output limit as soon as it is read, before its
/// run table (clean-room round 2, base64 LV and L; lib's P1): a reserved separator or a cut run
/// table after a length over the limit is too large (before: unsupported version, truncated).
#[cfg(feature = "base64")]
#[test]
fn base64_lengths_meet_the_limit_before_the_runs() {
    let limited = ndelta::DecodeOptions::default().max_output(1 << 20);
    let mut delta = vec![0x70];
    varint(&mut delta, 1 << 30);
    // One run: gap 0, 3 bytes, line 76, separator code 9 (kept for later versions).
    delta.extend_from_slice(&[1, 0, 3, 76, 9]);
    delta.extend_from_slice(&core());
    assert_eq!(decoded(b"", &delta, limited), Err(ndelta::Error::TooLarge));
    assert_eq!(decoded(b"", &delta[..6], limited), Err(ndelta::Error::TooLarge));
    // Within the limit the separator is what is refused.
    assert_eq!(decoded(b"", &delta, ndelta::DecodeOptions::default()), Err(ndelta::Error::UnsupportedVersion));
}

/// A declared count is checked against the bytes left right after it is read, each entry taking
/// a byte at least, and is truncated where they cannot hold it (FORMAT.md, "Errors", P4: history's
/// selectors and level 0's segments were checked against the delta's length and corrupt).
#[test]
fn counts_past_the_bytes_left_are_truncated() {
    // A history layer naming 5 versions with 1 byte left.
    refused(b"", &[0x08, 0x05, 0x00], ndelta::Error::Truncated);
    // Level 0 in 5 segments with nothing left (decoded_len reads only level 0's size difference).
    assert_eq!(decoded(b"", &[0x60, 0x00, 0x05], ndelta::DecodeOptions::default()), Err(ndelta::Error::Truncated));
    // A count of 0 is a value the format does not allow, not data cut short.
    refused(b"", &[0x08, 0x00, 0x00], ndelta::Error::Corrupt);
}

/// A splice whose padding bits after the header are not 0 is corrupt to every entry point.
/// Never written by the encoder: its bit writer starts every byte at 0 and only ORs header bits in.
/// Clean-room/REVIEW5 row 1.
#[test]
fn splice_padding_bits_are_zero() {
    // The unchanged data with bit 7 set, and a replacement of "cd" by "XY" with bit 12 set.
    refused(b"abc", &[0x95], ndelta::Error::Corrupt);
    refused(b"abcdef", &[0xd1, 0x1a, b'X', b'Y'], ndelta::Error::Corrupt);
    assert_eq!(decoded(b"abc", &[0x15], ndelta::DecodeOptions::default()).unwrap(), b"abc");
    assert_eq!(decoded(b"abcdef", &[0xd1, 0x0a, b'X', b'Y'], ndelta::DecodeOptions::default()).unwrap(), b"abXYef");
}

/// A delta corrupt in what only decoding reads (its body, or a splice's bytes against the base):
/// every decoder entry point refuses it, while `decoded_len` and `describe`, which read headers
/// only, answer as for a valid one.
fn refused_in_body(base: &[u8], delta: &[u8]) {
    assert_eq!(decoded(base, delta, ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt), "{delta:x?}");
    assert!(ndelta::decoded_len(base.len(), delta).is_ok(), "decoded_len {delta:x?}");
    assert!(ndelta::describe(base.len(), delta).is_ok(), "describe {delta:x?}");
}

fn rebuilds(base: &[u8], delta: &[u8], new: &[u8]) {
    assert_eq!(decoded(base, delta, ndelta::DecodeOptions::default()).as_deref(), Ok(new), "{delta:x?}");
}

/// A splice not in the encoder's form is corrupt: a kind its counts do not call for (an insertion
/// of nothing at the start, at a prefix of 0, a replacement inserting nothing), a prefix shorter
/// than the longest common one, or a replacement whose last inserted byte is the last removed one.
/// Never written by the encoder: `splice()` takes the full common prefix and suffix and picks the
/// kind from the counts. Clean-room/REVIEW5 row 11.
#[test]
fn splice_canonical_form() {
    refused(b"abc", &[0x17], ndelta::Error::Corrupt);
    refused(b"abc", &[0x43, 0x00], ndelta::Error::Corrupt);
    refused(b"abc", &[0x21, 0x01], ndelta::Error::Corrupt);
    rebuilds(b"abc", &[0x15], b"abc");
    rebuilds(b"abc", &[0x1f], b"bc");
    // A removal at the start of "aab" (the common prefix is 1): at the prefix 1.
    refused_in_body(b"aab", &[0x1f]);
    rebuilds(b"aab", &[0x5b, 0x00], b"ab");
    // "b" inserted after "a" of "ab": at the end.
    refused_in_body(b"ab", &[0xd3, 0x00, b'b']);
    rebuilds(b"ab", &[0x35, b'b'], b"abb");
    // "bc" replaced by "Xc": "b" by "X".
    refused_in_body(b"abc", &[0x69, 0x05, b'X', b'c']);
    rebuilds(b"abc", &[0x29, 0x03, b'X'], b"aXc");
    rebuilds(b"", &[0x15], b"");
    rebuilds(b"abc", &[0x5d], b"");
}

/// Level 0 (`0x50`) operations not in the encoder's form are corrupt: a kind-2 offset of 0, a copy
/// of 1 byte before another operation (the going-on copy split), a last copy of more than 1 byte
/// (an explicit final copy), a literal operation after a literal operation. A base copy at the
/// cursor right after a base copy, and a copy from the output repeating the distance before, stay
/// valid (the encoder writes both). Never written by the encoder: `raw::Writer` writes offset 0 as
/// kind 1, merges adjacent literals, writes 1-byte copies only last and the last copy as 1 byte
/// going on. Clean-room/REVIEW5 row 12.
#[test]
fn level0_operations_canonical() {
    let base = b"abcdef";
    for delta in [
        &[0x50, 0x00, 0x02, 0x00][..],
        &[0x50, 0x00, 0x16, 0x00],
        &[0x50, 0x00, 0x15],
        &[0x50, 0x00, 0x01, 0x01],
        &[0x50, 0x00, 0x01, 0x10, b'b', b'c', b'd', b'e', b'f'],
        &[0x50, 0x00, 0x00, b'a', 0x10, b'b', b'c', b'd', b'e', b'f'],
    ] {
        refused_in_body(base, delta);
    }
    rebuilds(base, &[0x50, 0x00, 0x01], base);
    rebuilds(base, &[0x50, 0x00, 0x14, b'a', b'b', b'c', b'd', b'e', b'f'], base);
    rebuilds(base, &[0x50, 0x00, 0x0d, 0x01], base);
    rebuilds(b"", &[0x50, 0x0c, 0x00, b'a', 0x0b, 0x01, 0x03, 0x01], b"aaaaaa");
    // Outputs of 8 MiB, decoded on several threads and as pieces by the stream decoders.
    let n: usize = 8 << 20;
    let base: Vec<u8> = (0..n).map(|i| u8::try_from(i * 7 % 251).unwrap()).collect();
    let mut whole = vec![0x50, 0x00];
    varint(&mut whole, ((u64::try_from(n).unwrap() - 1) << 2) | 1);
    for delta in [&[0x50, 0x00, 0x02, 0x00][..], &[0x50, 0x00, 0x01, 0x01], &whole, &[0x50, 0x00, 0x00, 1, 0x00, 2, 0x01]] {
        refused_in_body(&base, delta);
    }
    rebuilds(&base, &[0x50, 0x00, 0x01], &base);
    rebuilds(&base, &[0x50, 0x00, 0x0d, 0x01], &base);
}

/// Segmented level 0 (`0x60`) not in the encoder's form is corrupt: fewer than 2 segments, an
/// empty segment, and within a segment a kind-2 offset of 0 or a literal operation after a literal
/// operation. Copies of 1 byte anywhere and a last copy of any length stay valid (the encoder
/// writes both in segments). Never written by the encoder: it writes `0x60` only for 2 parts or
/// more, each a non-empty window, each with its own `raw::Writer` (offset 0 as kind 1, literals
/// merged). Clean-room/REVIEW5 row 12 (`0x60`) and k4.
#[test]
fn level0_segments_canonical() {
    let base = b"abcdef";
    refused_in_body(b"", &[0x60, 0x00, 0x00]);
    rebuilds(b"", &[0x15], b"");
    for delta in [
        &[0x60, 0x00, 0x03, 0x00, 0x00, 0x06, 0x01, 0x00, 0x00, 0x15][..],
        &[0x60, 0x00, 0x01, 0x06, 0x01, 0x15],
        &[0x60, 0x00, 0x02, 0x03, 0x02, 0x03, 0x02, 0x0a, 0x00, 0x0a, 0x06],
        &[0x60, 0x00, 0x02, 0x03, 0x05, 0x03, 0x02, 0x00, b'a', 0x04, b'b', b'c', 0x0a, 0x06],
    ] {
        refused_in_body(base, delta);
    }
    rebuilds(base, &[0x60, 0x00, 0x02, 0x03, 0x01, 0x03, 0x02, 0x09, 0x0a, 0x06], base);
    rebuilds(base, &[0x60, 0x00, 0x02, 0x03, 0x04, 0x03, 0x02, 0x08, b'a', b'b', b'c', 0x0a, 0x06], base);
    rebuilds(base, &[0x60, 0x00, 0x02, 0x03, 0x03, 0x03, 0x02, 0x01, 0x01, 0x01, 0x0a, 0x06], base);
}

/// A separated layout in mode 7 (the inline layout behind the header) with model flags 0 is
/// corrupt: that is the inline layout itself. Never written by the encoder: `inline_header` writes
/// the mode 7 header only when a model flag is set. Clean-room/REVIEW5 row 16.
#[test]
fn separated_mode7_names_a_model() {
    refused_in_body(b"", &[0x06, 0x07]);
    rebuilds(b"", &[0x02], b"");
    rebuilds(b"", &[0x06, 0x0f], b"");
}

/// A segmented delta whose `log` is not the least that holds its one segment, or that rebuilds
/// nothing, is corrupt: a `log` above 16 must leave more than half a segment of new data. Never
/// written by the encoder: it segments only data of two segments or more, and where it groups
/// them all into one it takes `log` = `ceil(log2 new_len)`. Clean-room/REVIEW5 row 18 and k4.
#[test]
fn segmented_log_is_the_least() {
    // One archive-entry group (1 segment, inner layout 2) holding the unchanged "a".
    refused_in_body(b"a", &[0x0a, 0x11, 0x00, 0x0a, 0x01, 0x02, 0x01, 0x15]);
    refused_in_body(b"a", &[0x0a, 0x28, 0x00, 0x0a, 0x01, 0x02, 0x01, 0x15]);
    rebuilds(b"a", &[0x0a, 0x10, 0x00, 0x0a, 0x01, 0x02, 0x01, 0x15], b"a");
    // Empty new data, segmented.
    refused_in_body(b"", &[0x0a, 0x10]);
    refused_in_body(b"", &[0x0a, 0x28]);
    refused_in_body(b"abc", &[0x5a, 0x10]);
    rebuilds(b"", &[0x15], b"");
    rebuilds(b"abc", &[0x5d], b"");
}

/// A stored file of the frozen corpus (`.z`: zlib-compressed).
#[cfg(feature = "corrections")]
fn frozen(name: &str) -> Vec<u8> {
    let data = std::fs::read(format!("{}/tests/data/frozen/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
    if std::path::Path::new(name).extension().is_some_and(|e| e == "z") { miniz_oxide::inflate::decompress_to_vec_zlib(&data).unwrap() } else { data }
}

/// A `0x90` frame header other than `compress_after`'s (a content size in a wider field, not
/// single segment, a checksum, descriptor bit 4) is corrupt to every entry point, `decoded_len`
/// and `describe` too. Never written by the encoder: `frame::header` writes one shape, single
/// segment (its window covers base and new data), no checksum, libzstd's field width.
/// Clean-room/REVIEW5 rows 10, 13a, 13d.
#[cfg(feature = "zstd")]
#[test]
fn zstd_after_header_is_the_one_the_encoder_writes() {
    let magic = [0x90u8, 0x28, 0xb5, 0x2f, 0xfd];
    let delta = |rest: &[u8]| [&magic[..], rest].concat();
    // Single segment, content size 1, one last raw block "A".
    let good = delta(&[0x20, 0x01, 0x09, 0x00, 0x00, 0x41]);
    assert_eq!(decoded(b"", &good, ndelta::DecodeOptions::default()).unwrap(), b"A");
    assert_eq!(ndelta::decoded_len(0, &good), Ok(1));
    for rest in [
        // The content size in 4 bytes.
        &[0xa0, 0x01, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x41][..],
        // Not single segment (a window of 1 KiB, a 4-byte content size).
        &[0x80, 0x00, 0x01, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x41],
        // A checksum (XXH64("A") low 32 bits).
        &[0x24, 0x01, 0x09, 0x00, 0x00, 0x41, 0x84, 0xb6, 0x95, 0xd0],
        // Descriptor bit 4.
        &[0x30, 0x01, 0x09, 0x00, 0x00, 0x41],
    ] {
        refused(b"", &delta(rest), ndelta::Error::Corrupt);
    }
    // Content sizes of 256 and up in 2 bytes (less 256), as libzstd writes them.
    let mut two = delta(&[0x60, 0x2c, 0x00, 0x61, 0x09, 0x00]);
    two.extend_from_slice(&[b'z'; 300]);
    assert_eq!(decoded(b"", &two, ndelta::DecodeOptions::default()).unwrap(), [b'z'; 300]);
    two[5] = 0xa0;
    two.splice(6..8, [0x2c, 0x01, 0x00, 0x00]);
    refused(b"", &two, ndelta::Error::Corrupt);
}

/// A `0x90` block that gives no byte (an empty raw block, RLE block or compressed block) is
/// corrupt, but the one last raw block of an empty frame. Never written by the encoder:
/// `Blocks::compress` cuts blocks of at least one byte, `compress_after` writes `01 00 00` only
/// for empty new data. Clean-room/REVIEW5 row k7 (13b).
#[cfg(feature = "zstd")]
#[test]
fn zstd_after_blocks_give_a_byte() {
    let magic = [0x90u8, 0x28, 0xb5, 0x2f, 0xfd, 0x20];
    let delta = |rest: &[u8]| [&magic[..], rest].concat();
    assert_eq!(decoded(b"", &delta(&[0x00, 0x01, 0x00, 0x00]), ndelta::DecodeOptions::default()).unwrap(), b"");
    for rest in [
        // An empty raw block first, an empty last raw block after the content.
        &[0x01, 0x00, 0x00, 0x00, 0x09, 0x00, 0x00, 0x41][..],
        &[0x01, 0x08, 0x00, 0x00, 0x41, 0x01, 0x00, 0x00],
        // An empty RLE block first, and an empty frame's last block as RLE.
        &[0x01, 0x02, 0x00, 0x00, 0x41, 0x09, 0x00, 0x00, 0x41],
        &[0x00, 0x03, 0x00, 0x00, 0x41],
    ] {
        let delta = delta(rest);
        assert_eq!(decoded(b"", &delta, ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt), "{delta:x?}");
    }
}

/// A container layer whose manifest names no stream is corrupt to every entry point. Never
/// written by the encoder: `encode_with` gives up where it expands no stream. Clean-room/REVIEW5
/// row k3.
#[cfg(feature = "containers")]
#[test]
fn container_manifests_name_a_stream() {
    let inner = ndelta::encode(&b"abc"[..], b"xyz");
    assert_eq!(decoded(b"abc", &inner, ndelta::DecodeOptions::default()).unwrap(), b"xyz");
    refused(b"abc", &[&[0x40u8, 0x00, 0x03, 0x00][..], &inner].concat(), ndelta::Error::Corrupt);
    // With a skip list too.
    refused(b"abc", &[&[0x40u8, 0x80, 0x02, 0x03, 0x00, 0x00][..], &inner].concat(), ndelta::Error::Corrupt);
}

#[cfg(any(feature = "corrections", feature = "fonts"))]
fn packaged() -> bool {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml.orig").exists()
}

/// Container scan bits 3, 4 and 5 (zlib, corrections, followed corrections) without a manifest
/// entry that uses them are corrupt to every entry point. Never written by the encoder:
/// `encode_with` sets each only while pushing an entry of those kinds. Clean-room/REVIEW5 row k6b.
#[cfg(feature = "corrections")]
#[test]
fn container_scan_bits_name_their_entries() {
    if packaged() {
        eprintln!("skipping container_scan_bits_name_their_entries: tests/data/frozen is excluded from packaged crate");
        return;
    }
    // Frozen case corrections-kind-5.hand: scan flags 16, one kind 5 entry.
    let (delta, new) = (frozen("corrections-kind-5.hand.delta"), frozen("x-5e5c41a04a744e02"));
    assert_eq!(decoded(b"", &delta, ndelta::DecodeOptions::default()).unwrap(), new);
    for flags in [0x18, 0x30] {
        let mut bad = delta.clone();
        assert_eq!(bad[1], 0x10);
        bad[1] = flags;
        refused(b"", &bad, ndelta::Error::Corrupt);
    }
}

/// Java class maps with an empty run, two adjacent runs of the same value, or a value at index 0
/// (no pool entry) are corrupt to every decoder. Never written by the encoder: `write_maps` merges
/// equal values into runs of at least one, and a slot with no entry has no key (value 0).
/// Clean-room/REVIEW5 row 21.
#[cfg(all(feature = "corrections", feature = "jvm"))]
#[test]
fn class_map_runs_are_as_the_encoder_merges_them() {
    if packaged() {
        eprintln!("skipping class_map_runs_are_as_the_encoder_merges_them: tests/data/frozen is excluded from packaged crate");
        return;
    }
    // Frozen case jar.L3: filter 5, one pair (k 0, kind 1), a table of 88 bytes and 43 runs, the
    // first (1, 0) and (39, 1).
    let (base, new, delta) = (frozen("x-2fcf54a8f67e9a31"), frozen("x-0a0978d818258fee"), frozen("jar.L3.delta"));
    assert_eq!(delta[..11], [0x20, 0x05, 0x01, 0x00, 0x01, 0x58, 0x2b, 0x01, 0x00, 0x27, 0x01]);
    assert_eq!(decoded(&base, &delta, ndelta::DecodeOptions::default()).unwrap(), new);
    let with = |head: &[u8]| [&[0x20u8, 0x05, 0x01, 0x00, 0x01][..], head, &delta[11..]].concat();
    for bad in [
        // An empty run first.
        with(&[0x5a, 0x2c, 0x00, 0x05, 0x01, 0x00, 0x27, 0x01]),
        // (1, 0), (1, 1), (38, 1).
        with(&[0x5a, 0x2c, 0x01, 0x00, 0x01, 0x01, 0x26, 0x01]),
        // (40, 1): index 0 mapped.
        with(&[0x56, 0x2a, 0x28, 0x01]),
    ] {
        assert_eq!(decoded(&base, &bad, ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt));
    }
}

/// A zlib recipe with settings the encoder never tries (Huffman-only above level 1, level 0 at
/// another memory level), or pieces larger than the plain text, is corrupt to every decoder.
/// Never written by the encoder: recipes come from `candidates()` at levels 1-9, the stored-only
/// `00 67`, and pieces sized at a marker inside the plain text. Clean-room/REVIEW5 row 22.
#[cfg(feature = "containers")]
#[test]
fn zlib_recipes_are_among_the_encoders() {
    // Scan flags 8, one kind 3 entry of empty plain text whose extra is the recipe.
    let delta = |recipe: &[u8], new_len: u8| {
        let inner = ndelta::encode(&b""[..], recipe);
        [&[0x40u8, 0x08, new_len, 0x01, 0x00, 0x03, 0x00, u8::try_from(recipe.len()).unwrap()][..], &inner].concat()
    };
    for (bad, twin, stream) in [
        (&[0x29u8, 0x67][..], &[0x21u8, 0x67][..], &[0x03u8, 0x00][..]),
        (&[0x00, 0x68], &[0x00, 0x67], &[0x01, 0x00, 0x00, 0xff, 0xff]),
        (&[0x06, 0x67, 0x00, 0x80, 0x80, 0x04], &[0x06, 0x67], &[0x03, 0x00]),
    ] {
        let len = u8::try_from(stream.len()).unwrap();
        assert_eq!(decoded(b"", &delta(twin, len), ndelta::DecodeOptions::default()).unwrap(), stream);
        assert_eq!(decoded(b"", &delta(bad, len), ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt), "{bad:x?}");
    }
}

/// A skip list in form 1 with no run is corrupt to every entry point; form 1 as long as form 0
/// stays valid (that rule is not taken: decoder size). Never written by the encoder: `skip_list`
/// writes a list only to skip a stream.
/// Clean-room/REVIEW5 row 24.
#[cfg(feature = "corrections")]
#[test]
fn skip_lists_are_as_the_encoder_writes_them() {
    if packaged() {
        eprintln!("skipping skip_lists_are_as_the_encoder_writes_them: tests/data/frozen is excluded from packaged crate");
        return;
    }
    // Frozen case zip-skipped.L3: its skip list `02 00` (form 0, candidate 0 kept).
    let (base, delta) = (frozen("x-74508a2c1fab28fb.z"), frozen("zip-skipped.L3.delta"));
    assert_eq!(delta[..15], [0x40, 0xb0, 0x02, 0x8a, 0xd4, 0x1a, 0x01, 0x23, 0x07, 0xe9, 0xfa, 0x0b, 0x3a, 0x02, 0x00]);
    assert_eq!(decoded(&base, &delta, ndelta::DecodeOptions::default()).map(|d| d.len()), Ok(436_746));
    let with = |list: &[u8]| [&delta[..13], list, &delta[15..]].concat();
    refused(&base, &with(&[0x01]), ndelta::Error::Corrupt);
    // The same marks in runs (form 1, as long as form 0): either form is accepted.
    assert_eq!(decoded(&base, &with(&[0x03, 0x01]), ndelta::DecodeOptions::default()).map(|d| d.len()), Ok(436_746));
}

/// A 4,096-byte TrueType font (`glyf`, `head`, short `loca`) of two glyphs: a simple glyph of 24
/// bytes and an empty one (clean-room round 5, Neon's leniency test 5).
#[cfg(feature = "fonts")]
fn tiny_font() -> Vec<u8> {
    let mut font = vec![0u8; 4096];
    font[0..6].copy_from_slice(&[0, 1, 0, 0, 0, 3]);
    // One contour of 3 points, no instructions, the flags and coordinates, a pad byte.
    let glyph = [0, 1, 0, 10, 0, 20, 0, 50, 0, 60, 0, 2, 0, 0, 0x37, 0x36, 0x37, 10, 20, 20, 20, 20, 20, 0];
    font[256..280].copy_from_slice(&glyph);
    font[128..134].copy_from_slice(&[0, 0, 0, 12, 0, 12]);
    for (i, (tag, at, len)) in [(b"glyf", 256u32, 24u32), (b"head", 60, 54), (b"loca", 128, 6)].into_iter().enumerate() {
        let p = 12 + 16 * i;
        font[p..p + 4].copy_from_slice(tag);
        font[p + 8..p + 12].copy_from_slice(&at.to_be_bytes());
        font[p + 12..p + 16].copy_from_slice(&len.to_be_bytes());
    }
    font
}

/// A v1 font delta from the empty base: [`tiny_font`]'s transformed form with `glyphs` glyphs,
/// the flags `flags` and the 13 `streams`, coded by a level 0 delta.
#[cfg(feature = "fonts")]
fn font_v1(glyphs: u64, flags: u64, streams: &[Vec<u8>; 13]) -> Vec<u8> {
    let font = tiny_font();
    let mut form = Vec::new();
    for v in [4096, 256, 24, 128, 6, glyphs, flags] {
        varint(&mut form, v);
    }
    form.extend_from_slice(&font[..128]);
    form.extend_from_slice(&font[134..256]);
    form.extend_from_slice(&font[280..]);
    for s in streams {
        varint(&mut form, s.len() as u64);
    }
    for s in streams {
        form.extend_from_slice(s);
    }
    let mut delta = vec![0x80];
    varint(&mut delta, 4096);
    delta.push(0);
    delta.extend_from_slice(&ndelta::encode_with(&b""[..], &form, ndelta::Options::level(0)));
    delta
}

/// [`tiny_font`]'s streams: glyph 0 raw (kind 4), glyph 1 empty, `loca` rebuilt (flags 10).
#[cfg(feature = "fonts")]
fn tiny_font_streams() -> [Vec<u8>; 13] {
    let mut streams: [Vec<u8>; 13] = Default::default();
    streams[0] = vec![4, 0];
    streams[10] = [&[24u8][..], &tiny_font()[256..280]].concat();
    streams
}

/// Font v1: a stream holding more bytes than the glyphs read (any but the kinds and raw
/// streams, which were checked already) is corrupt, as in v2.
/// Never written by the encoder: each glyph adds to each stream exactly what the rebuild reads.
/// Clean-room/REVIEW5 row 6.
#[cfg(feature = "fonts")]
#[test]
fn font_v1_streams_end_exactly() {
    let font = tiny_font();
    let streams = tiny_font_streams();
    assert_eq!(decoded(b"", &font_v1(2, 10, &streams), ndelta::DecodeOptions::default()), Ok(font));
    for k in (1..13).filter(|&k| k != 10) {
        let mut more = streams.clone();
        more[k].push(0xde);
        assert_eq!(decoded(b"", &font_v1(2, 10, &more), ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt), "stream {k}");
    }
}

/// Font v1: flag bit 1 clear (`loca` stored after the raw glyphs) while the stored `loca` is the
/// one the glyphs give is corrupt.
/// Never written by the encoder: it stores `loca` only where the glyphs' lengths do not give it.
/// Clean-room/REVIEW5 row 20b.
#[cfg(feature = "fonts")]
#[test]
fn font_v1_stored_loca_differs_from_the_rebuilt_one() {
    let mut streams = tiny_font_streams();
    streams[10].extend_from_slice(&[0, 0, 0, 12, 0, 12]);
    assert_eq!(decoded(b"", &font_v1(2, 8, &streams), ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt));
    assert_eq!(decoded(b"", &font_v1(2, 10, &tiny_font_streams()), ndelta::DecodeOptions::default()), Ok(tiny_font()));
}

/// Font v2: a run with gap 0 and the same base offset as the run before (one run split in two)
/// is corrupt.
/// Never written by the encoder: its runs are the longest from their first glyph.
/// Clean-room/REVIEW5 row 20a.
#[cfg(feature = "fonts")]
#[test]
fn font_v2_runs_that_go_on_are_one_run() {
    let font = tiny_font();
    // The reduced forms of no glyphs (both glyphs copied), the inner delta their identity.
    let mut form = Vec::new();
    for v in [4096, 256, 24, 128, 6, 0, 10] {
        varint(&mut form, v);
    }
    form.extend_from_slice(&font[..128]);
    form.extend_from_slice(&font[134..256]);
    form.extend_from_slice(&font[280..]);
    form.extend_from_slice(&[0; 13]);
    let inner = ndelta::encode_with(&form[..], &form, ndelta::Options::level(0));
    // Version 2 (base field 4), 2 glyphs: runs (gap 0, offset 0, 1 glyph) twice, or one of 2.
    let head = [0x80, 0x80, 0x20, 4, 2];
    refused(&font, &[&head[..], &[2, 0, 0, 1, 0, 0, 1], &inner].concat(), ndelta::Error::Corrupt);
    assert_eq!(decoded(&font, &[&head[..], &[1, 0, 0, 2], &inner].concat(), ndelta::DecodeOptions::default()), Ok(font));
}

/// Filter 8: a slot byte that is not 0 in the inner delta's result (the slots the decoder fills
/// with page hashes) is corrupt, in memory and streaming alike.
/// Never written by the encoder: it zeroes every slot of the tables it writes before coding.
/// Clean-room/REVIEW5 row 7.
#[test]
fn filter8_slots_are_zero_before_hashing() {
    // One table: a 16-byte page from 0 and its slot right after it.
    let signed = |slot: u8| {
        let mut data = vec![7u8; 16];
        data.extend_from_slice(&[slot; 32]);
        [&[0x20, 0x08, 0x01, 0x00, 0x10, 0x00, 0x0c][..], &ndelta::encode(&b""[..], &data)].concat()
    };
    assert_eq!(decoded(b"", &signed(0xaa), ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt));
    let mut back = vec![7u8; 16];
    back.extend_from_slice(&ndelta_sha256::sha256(&[7u8; 16]));
    assert_eq!(decoded(b"", &signed(0), ndelta::DecodeOptions::default()), Ok(back));
}

/// Filters 5, 8 and 14 with a count of 0 (no map, no table, no call-site table taken) are
/// corrupt.
/// Never written by the encoder: it writes each only where it remaps, signs or takes something.
/// Clean-room/REVIEW5 row k1.
#[test]
fn filters_5_8_14_take_at_least_one() {
    let (base, core) = (&b"abc"[..], [0xa1, 0x07, 0x78, 0x79, 0x7a]);
    assert_eq!(decoded(base, &core, ndelta::DecodeOptions::default()), Ok(b"xyz".to_vec()));
    refused(base, &[&[0x20, 0x08, 0x00][..], &core].concat(), ndelta::Error::Corrupt);
    // Filter 14's count is in its rows' delta's result (`35 00`: one byte, 0).
    assert_eq!(decoded(base, &[&[0x20, 0x0e, 0x02, 0x35, 0x00][..], &core].concat(), ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt));
    #[cfg(feature = "containers")]
    {
        let container = [&[0x40, 0x08, 0x03, 0x01, 0x00, 0x03, 0x00, 0x00][..], &core].concat();
        refused(base, &[&[0x20, 0x05, 0x00][..], &container].concat(), ndelta::Error::Corrupt);
    }
}

/// Base64: a header the scan could not have found is corrupt: no runs, a run of fewer than 192
/// bytes (256 characters), padding where the length needs none, a line length not below the
/// run's text, a run right at the end of an unpadded one (one run split in two).
/// Never written by the encoder: it writes the runs its scan finds, and only where some are.
/// Clean-room/REVIEW5 rows 8 and k2.
#[cfg(feature = "base64")]
#[test]
fn base64_runs_are_ones_the_scan_finds() {
    let zeros = |n: usize| ndelta::encode(&b""[..], &vec![0u8; n]);
    let a = |n: usize| vec![b'A'; n];
    let four = ndelta::encode(&b""[..], b"AAAA");
    assert_eq!(decoded(b"", &four, ndelta::DecodeOptions::default()), Ok(a(4)));
    // No runs; a run of 0 bytes.
    refused(b"", &[&[0x70, 0x04, 0x00][..], &four].concat(), ndelta::Error::Corrupt);
    refused(b"", &[&[0x70, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00][..], &four].concat(), ndelta::Error::Corrupt);
    // 192 bytes: padded, or one line of 256 cut into lines of 256, or as they are.
    refused(b"", &[&[0x70, 0x80, 0x02, 0x01, 0x00, 0xc0, 0x01, 0x00, 0x01][..], &zeros(192)].concat(), ndelta::Error::Corrupt);
    refused(b"", &[&[0x70, 0x80, 0x02, 0x01, 0x00, 0xc0, 0x01, 0x80, 0x02, 0x02][..], &zeros(192)].concat(), ndelta::Error::Corrupt);
    // A run of fewer than 192 bytes, in a run table the limit holds.
    refused(b"", &[&[0x70, 0xff, 0x01, 0x01, 0x00, 0xbf, 0x01, 0x00, 0x00][..], &zeros(191)].concat(), ndelta::Error::Corrupt);
    let one = [&[0x70, 0x80, 0x02, 0x01, 0x00, 0xc0, 0x01, 0x00, 0x00][..], &zeros(192)].concat();
    assert_eq!(decoded(b"", &one, ndelta::DecodeOptions::default()), Ok(a(256)));
    // 384 bytes as two runs of 192 with no gap, or one.
    refused(b"", &[&[0x70, 0x80, 0x04, 0x02, 0x00, 0xc0, 0x01, 0x00, 0x00, 0x00, 0xc0, 0x01, 0x00, 0x00][..], &zeros(384)].concat(), ndelta::Error::Corrupt);
    let one = [&[0x70, 0x80, 0x04, 0x01, 0x00, 0x80, 0x03, 0x00, 0x00][..], &zeros(384)].concat();
    assert_eq!(decoded(b"", &one, ndelta::DecodeOptions::default()), Ok(a(512)));
    // No gap after a padded run (193 bytes, 258 characters and `==`): as the scan finds them.
    let two = [&[0x70, 0x84, 0x04, 0x02, 0x00, 0xc1, 0x01, 0x00, 0x01, 0x00, 0xc0, 0x01, 0x00, 0x00][..], &zeros(385)].concat();
    let mut back = a(258);
    back.extend_from_slice(b"==");
    back.extend_from_slice(&a(256));
    assert_eq!(decoded(b"", &two, ndelta::DecodeOptions::default()), Ok(back));
}

/// Word layer: an escape before a byte that is no code byte is corrupt.
/// Never written by the encoder: it escapes only code bytes (others stand as they are).
/// Clean-room/REVIEW5 row 9.
#[cfg(feature = "words")]
#[test]
fn word_escapes_come_before_code_bytes() {
    // Code bytes: the escape 0xC0, prefixes 0xC1 and 0xF5-0xFA, then the words' codes 0xFB-0xFE
    // (hello, world, foo, bar); a space is never one.
    let base = b"hello world hello world foo bar foo bar\n";
    let rewritten = b"\xfb \xfc \xfb \xfc \xfd \xfe \xfd \xfe\n";
    let delta = |text: &[u8]| {
        // The size difference 3 - 40, zigzagged, then the rewritten text's delta.
        let mut d = vec![0xa0, 0x49];
        d.extend_from_slice(&ndelta::encode(&rewritten[..], text));
        d
    };
    assert_eq!(decoded(base, &delta(b"x\xc0 y"), ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt));
    assert_eq!(decoded(base, &delta(b"x y"), ndelta::DecodeOptions::default()), Ok(b"x y".to_vec()));
}

/// A tANS stream that ends in another state than the one encoders start from: the fast layout's
/// stream with its last-read bit set decodes the same output. Never written by the encoder: it
/// starts every stream at the state decoded as 0, so each stream ends there. Clean-room/REVIEW5
/// row 2.
#[test]
fn tans_streams_end_in_the_start_state() {
    let line = |i: usize, alpha: usize| format!("item_{i:04}: alpha={alpha} beta=67890 gamma=abcdef\n");
    let base: String = (0..2500).map(|i| line(i, 12345)).collect();
    let new: String = (0..2500).map(|i| line(i, 12345 + i % 97)).collect();
    let delta = ndelta::encode_with(base.as_bytes(), new.as_bytes(), ndelta::Options::level(1));
    assert_eq!(&delta[..3], [0x0e, 0x00, 0x04], "a fast layout delta, second form");
    assert_eq!(decoded(base.as_bytes(), &delta, ndelta::DecodeOptions::default()).as_deref(), Ok(new.as_bytes()));
    // The stream's first bit, read last, is the last symbol's: set, it ends in state 1.
    let mut alias = delta.clone();
    alias[1] |= 1;
    assert_eq!(decoded(base.as_bytes(), &alias, ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt));
}

/// A stored literal block whose literals are all one byte: the separated layout's one literal
/// "A" stored (mode 0) instead of as one byte (mode 2). Never written by the encoder: a block of
/// one distinct byte always takes mode 2. Clean-room/REVIEW5 row 17.
#[test]
fn stored_rans_blocks_are_not_one_byte() {
    assert_eq!(decoded(b"", &[0x26, 0x08, 0x02, 0x41, 0x04], ndelta::DecodeOptions::default()).as_deref(), Ok(&b"A"[..]));
    assert_eq!(decoded(b"", &[0x26, 0x08, 0x00, 0x41, 0x04], ndelta::DecodeOptions::default()), Err(ndelta::Error::Corrupt));
}

/// History: a layer naming one version 1 to 33 back (`08 01 g`, g below 33) is corrupt: the
/// version before is an ordinary delta, 2 to 33 back a reference byte.
/// Never written by the encoder: it names one version only with a reference byte.
/// Clean-room/REVIEW5 row 19a.
#[test]
fn history_single_versions_have_their_own_forms() {
    let (v0, v1) = (&b"version zero data"[..], &b"version one data"[..]);
    let inner = ndelta::encode(v1, b"two");
    refused(v1, &[&[0x08, 0x01, 0x00][..], &inner].concat(), ndelta::Error::Corrupt);
    assert_eq!(decoded(v1, &inner, ndelta::DecodeOptions::default()), Ok(b"two".to_vec()));
    let history = [ndelta::Version::Data(v0), ndelta::Version::Data(v1)];
    let inner = ndelta::encode(v0, b"tw");
    assert_eq!(ndelta::decode(&history[..], &[&[0x08, 0x01, 0x01][..], &inner].concat()), Err(ndelta::Error::Corrupt));
    assert_eq!(ndelta::describe(v1.len(), &[&[0x08, 0x01, 0x01][..], &inner].concat()).map(|d| d.2), Err(ndelta::Error::Corrupt));
    assert_eq!(ndelta::decode(&history[..], &[&[0x04][..], &inner].concat()), Ok(b"tw".to_vec()));
}

/// History: a reference byte followed by an inner delta that rebuilds the version it names is
/// corrupt (the byte alone says it).
/// Never written by the encoder: it writes the byte alone wherever a version it can name is the new data.
/// Clean-room/REVIEW5 row 19b.
#[test]
fn history_references_that_give_the_version_back_are_the_byte_alone() {
    let history = [ndelta::Version::Data(b"abc"), ndelta::Version::Data(b"xyz")];
    let same = ndelta::encode(&b"abc"[..], b"abc");
    assert_eq!(ndelta::decode(&history[..], &[&[0x04][..], &same].concat()), Err(ndelta::Error::Corrupt));
    assert_eq!(ndelta::decode(&history[..], &[0x04]), Ok(b"abc".to_vec()));
    let other = ndelta::encode(&b"abc"[..], b"abd");
    assert_eq!(ndelta::decode(&history[..], &[&[0x04][..], &other].concat()), Ok(b"abd".to_vec()));
}

/// The word layer is defined for bases below 2^32 bytes (FORMAT.md, word layer): against a larger
/// base it is corrupt when the dictionary is built, while `decoded_len` (which does not build it)
/// answers the length. The base is allocated zeroed and never touched (the size is checked first).
#[cfg(all(feature = "words", target_pointer_width = "64"))]
#[test]
fn word_layer_bases_are_below_4_gib() {
    let base = vec![0u8; 1 << 32];
    // Size difference 0, then a core delta (the unchanged data).
    let delta = [0xa0, 0x00, 0x15];
    assert_eq!(ndelta::decode_with(&base[..], &delta, ndelta::DecodeOptions::default().threads(1)), Err(ndelta::Error::Corrupt));
    assert_eq!(ndelta::decoded_len(base.len(), &delta), Ok(1 << 32));
}

/// A transforming layer's inner delta declaring more than the layer's bound (FORMAT.md, Errors:
/// limits) is too large to every entry point, whatever the caller's limit: the font layer's twice
/// its length plus 64 KiB, the word layer's twice its length.
#[test]
fn transforming_layers_bound_their_inner_data() {
    #[cfg(feature = "fonts")]
    {
        let level0 = |declared: u64| {
            let mut d = vec![0x50];
            varint(&mut d, declared << 1);
            d
        };
        // A font of 4,096 bytes, the base as it is (empty): the inner delta may rebuild at most
        // 2 * 4096 + 65536 bytes.
        let mut delta = vec![0x80];
        varint(&mut delta, 4096);
        delta.push(0);
        delta.extend_from_slice(&level0(2 * 4096 + 65_536 + 1));
        assert_eq!(decoded(b"", &delta, ndelta::DecodeOptions::default()), Err(ndelta::Error::TooLarge));
        let mut at = vec![0x80];
        varint(&mut at, 4096);
        at.push(0);
        at.extend_from_slice(&level0(2 * 4096 + 65_536));
        assert_ne!(decoded(b"", &at, ndelta::DecodeOptions::default()), Err(ndelta::Error::TooLarge));
    }
    #[cfg(feature = "words")]
    {
        // The same length as the base (138 bytes with words twice): the inner delta may rebuild
        // at most 276 bytes, here 1,200 at least (the rewritten base's length plus 1,200).
        // The inner delta is a core one: a coded delta (inline layout) whose header declares 1,200
        // bytes more than the rewritten base.
        let base = b"alpha beta gamma delta alpha beta gamma delta ".repeat(3);
        let mut delta = vec![0xa0, 0x00];
        varint(&mut delta, ((1200 << 1) << 4) | 2);
        assert_eq!(decoded(&base[..], &delta, ndelta::DecodeOptions::default()), Err(ndelta::Error::TooLarge));
    }
}

/// A byte length whose end would pass 2^64 (filter 10's maps, 2^64 − 1 bytes): a 64-bit decoder
/// reads on and finds the delta truncated, whatever the length; a 32-bit one refuses a length past
/// its address space as corrupt (FORMAT.md, "Errors"; clean room round 4, Q4-8).
#[test]
fn filter10_map_length_reads_on_to_2_pow_64() {
    let expected = if cfg!(target_pointer_width = "64") { ndelta::Error::Truncated } else { ndelta::Error::Corrupt };
    // 2^64 − 1, and the largest length whose end still fits in 64 bits (truncated before too).
    for len in [u64::MAX, u64::MAX - 11] {
        let mut delta = vec![0x20, 10];
        varint(&mut delta, len);
        delta.push(1);
        refused(&[], &delta, expected);
    }
}

/// Splits a single delta's head: its length change, layout and kind, and the body after it.
fn single_parts(delta: &[u8]) -> (u64, u64, &[u8]) {
    let (mut head, mut used) = (0u64, 0);
    for (i, &b) in delta.iter().enumerate() {
        head |= u64::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            used = i + 1;
            break;
        }
    }
    (head >> 4, head >> 2 & 3, &delta[used..])
}

/// A dictionary word that does not fit its segment is refused (release review 1, RB-1): a segment
/// has no room after its end, so the word's write fails; the word forms once read the byte that
/// was never written (a panic), or went on with nothing written (a loop that never ended).
/// Every layout a level writes words with, its body moved into a one-segment delta of 1-8 bytes.
#[test]
fn words_past_a_segment_end_are_refused() {
    let mut text = Vec::new();
    for i in 0..80 {
        text.extend_from_slice(format!("Data information system world number {i} and more text about the data. ").as_bytes());
    }
    // The fast second form: approximate copies of a base with a byte changed every 13.
    let mut edited = text.clone();
    for i in (5..edited.len()).step_by(13) {
        edited[i] ^= 1;
    }
    let mut layouts = std::collections::BTreeSet::new();
    for (level, base, new) in (1..=6).map(|l| (l, &b""[..], &text)).chain((1..=3).map(|l| (l, &text[..], &edited))) {
        let delta = ndelta::encode_with(base, new, ndelta::Options::level(level));
        let (_, layout, body) = single_parts(&delta);
        if layout == 2 {
            continue;
        }
        layouts.insert(layout);
        for new_len in 1..=8u64 {
            let mut seg = Vec::new();
            let change = i64::try_from(new_len).unwrap() - i64::try_from(base.len()).unwrap();
            varint(&mut seg, ((change << 1) ^ (change >> 63)).cast_unsigned() << 4 | 2 << 2 | 0b10);
            varint(&mut seg, 16);
            varint(&mut seg, 0);
            varint(&mut seg, (body.len() as u64) << 2 | layout);
            seg.extend_from_slice(body);
            assert_eq!(
                decoded(base, &seg, ndelta::DecodeOptions::default()),
                Err(ndelta::Error::Corrupt),
                "level {level}, {new_len} bytes"
            );
        }
    }
    assert!(layouts.contains(&1) && layouts.contains(&3), "{layouts:?}");
}

/// A v2 font glyph map whose run length overflows `n + run` is corrupt, not an overflow panic
/// (found by `fuzz/decode`: `GlyphMap::read` checked `b.checked_add(run)` after unchecked `n + run`).
#[cfg(feature = "fonts")]
#[test]
fn font_v2_glyph_map_run_overflow_is_corrupt() {
    if packaged() {
        eprintln!("skipping font_v2_glyph_map_run_overflow_is_corrupt: tests/data/golden is excluded from packaged crate");
        return;
    }
    let base = std::fs::read(format!("{}/tests/data/golden/font-v2-base.ttf", env!("CARGO_MANIFEST_DIR"))).unwrap();
    let mut delta = vec![0x80u8];
    for v in [
        1024u64,       // new_len
        5,             // v2 mode
        10,            // glyphs
        2,             // count
        0,             // run 0: gap = 0 -> n = 0
        0,             // z = 0 -> b = 0
        1,             // run = 1 -> end = 1
        0,             // run 1: gap = 0 -> n = 1
        2,             // z = 2 -> offset = 1 -> b = 2
        usize::MAX as u64, // run overflows n + run
    ] {
        varint(&mut delta, v);
    }
    assert_eq!(
        decoded(&base, &delta, ndelta::DecodeOptions::default()),
        Err(ndelta::Error::Corrupt)
    );
}


/// A segmented core delta of `new_len` bytes after `base_len`, one segment: an archive entry of
/// the base's first `slice` bytes and `entry`.
fn one_entry(base_len: usize, slice: usize, new_len: usize, entry: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    varint(&mut body, slice as u64);
    body.extend_from_slice(entry);
    let diff = i64::try_from(new_len).unwrap() - i64::try_from(base_len).unwrap();
    let mut d = Vec::new();
    varint(&mut d, ((diff << 1) ^ (diff >> 63)).cast_unsigned() << 4 | 2 << 2 | 0b10);
    for v in [16, 0, (body.len() as u64) << 2 | 2, 1, 2] {
        varint(&mut d, v);
    }
    d.extend_from_slice(&body);
    d
}

/// A filter 14 delta of the rows' delta `rows` and the inner delta `inner`.
fn call_sites(rows: &[u8], inner: &[u8]) -> Vec<u8> {
    let mut d = vec![0x20u8, 14];
    varint(&mut d, rows.len() as u64);
    d.extend_from_slice(rows);
    d.extend_from_slice(inner);
    d
}

/// rerev-a11 B-2: filter 14's rows' delta is on the way to a core delta too: its archive entries
/// are walked with filter 14 and the kinds above it open, so filter 14 nested through its rows
/// (which recursed once per 15 bytes of delta until the stack overflowed: 8,000 deep aborted a
/// 2 MiB thread), an archive entry or filter 8 inside them, or a kind open above it, is corrupt
/// to every entry point, `decoded_len` and `describe` too, at once and on a small stack.
#[test]
fn call_site_rows_nest_no_deeper_than_the_grammar() {
    let empty = ndelta::encode_with(b"", b"", ndelta::Options::level(1).check(false).containers(false));
    let nested = |depth: usize| (0..depth).fold(empty.clone(), |inner, _| call_sites(&one_entry(0, 0, 1, &inner), &empty));
    let signed = [&[0x20u8, 8, 1, 0, 1, 0, 12][..], &ndelta::encode(&b""[..], &[0u8; 64])].concat();
    let mut cases = vec![
        ("call sites in the rows' archive entry", nested(2)),
        ("call sites 8,000 deep through the rows", nested(8000)),
        ("call sites 40,000 deep through the rows", nested(40_000)),
        ("an archive entry's call sites, an archive entry in the rows", one_entry(0, 0, 1, &call_sites(&one_entry(0, 0, 1, &empty), &empty))),
        ("filter 8 in the rows' archive entry", call_sites(&one_entry(0, 0, 1, &signed), &empty)),
    ];
    #[cfg(feature = "containers")]
    {
        let container = |inner: &[u8]| [&[0x40u8, 8, 1, 1, 0, 3, 0, 0][..], inner].concat();
        cases.push(("a container's call sites, a container in the rows", container(&call_sites(&one_entry(0, 0, 1, &container(&empty)), &empty))));
    }
    let checked = std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            for (label, delta) in &cases {
                let t0 = std::time::Instant::now();
                refused(b"", delta, ndelta::Error::Corrupt);
                let limited = ndelta::DecodeOptions::default().max_output(64).max_memory(Some(4 << 20));
                assert_eq!(decoded(b"", delta, limited), Err(ndelta::Error::Corrupt), "{label}, limited");
                let history = [ndelta::Version::Data(b"")];
                assert_eq!(ndelta::decode(&history[..], delta), Err(ndelta::Error::Corrupt), "{label}, after a history");
                let took = t0.elapsed();
                eprintln!("B-2 {label}: {} bytes, every entry point Corrupt in {took:?}", delta.len());
                assert!(took < std::time::Duration::from_secs(2), "{label}: {took:?}");
            }
        })
        .unwrap()
        .join();
    assert!(checked.is_ok(), "a case failed");
}

/// Every entry point (`decode`, `decode_with`, `Decoder`, `decode_stream`, `decode_stream_mut`,
/// `decode_mapped_mut`) agrees on error precedence when:
/// - an in-place filter's base check fails (`TooLarge`) ahead of a cut or negative inner core
///   header (directly or inside Filter 8), while absent / non-core first bytes still fail first;
/// - Filter 8 wraps Filter 10 (`DEX_OFFSETS`) whose base remap fails (`Corrupt`) ahead of a cut
///   core header;
/// - Filter 8's streaming slot check (`Corrupt`) defers to later inner segment errors across both
///   segmented core deltas and in-place filtered segmented deltas (council r26, Opus F1/F2/S1,
///   Astra F3/F4).
#[test]
#[allow(clippy::too_many_lines)]
fn filtered_stream_error_order_matches_decode() {
    const SEG: usize = 65_536;
    let opts = ndelta::DecodeOptions::default();

    let make_pe = |n_sections: u16, pdata_len: u32, pdata_off: u32| {
        let mut base = vec![0u8; 0x2000];
        base[0..2].copy_from_slice(b"MZ");
        let p = 0x80usize;
        base[0x3c..0x40].copy_from_slice(&u32::try_from(p).unwrap().to_le_bytes());
        base[p..p + 4].copy_from_slice(b"PE\0\0");
        base[p + 4..p + 6].copy_from_slice(&0x8664u16.to_le_bytes());
        base[p + 6..p + 8].copy_from_slice(&n_sections.to_le_bytes());
        base[p + 20..p + 22].copy_from_slice(&240u16.to_le_bytes());
        let opt = p + 24;
        base[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes());
        base[opt + 108..opt + 112].copy_from_slice(&16u32.to_le_bytes());
        base[opt + 136..opt + 140].copy_from_slice(&0x20000u32.to_le_bytes());
        base[opt + 140..opt + 144].copy_from_slice(&pdata_len.to_le_bytes());
        let sh = opt + 240;
        base[sh + 8..sh + 12].copy_from_slice(&pdata_len.to_le_bytes());
        base[sh + 12..sh + 16].copy_from_slice(&0x20000u32.to_le_bytes());
        base[sh + 16..sh + 20].copy_from_slice(&pdata_len.to_le_bytes());
        base[sh + 20..sh + 24].copy_from_slice(&pdata_off.to_le_bytes());
        for i in 1..usize::from(n_sections) {
            let s = sh + i * 40;
            base[s + 36..s + 40].copy_from_slice(&0x2000_0000u32.to_le_bytes());
        }
        base[pdata_off as usize..pdata_off as usize + 4].copy_from_slice(&1u32.to_le_bytes());
        base
    };

    let wrap_filter8 = |start: u64, limit: u64, gap: u64, page_log: u64, inner: &[u8]| {
        let mut d = vec![0x20u8, 8, 1];
        for v in [start, limit, gap, page_log] {
            varint(&mut d, v);
        }
        d.extend_from_slice(inner);
        d
    };

    // 1. Ordinary PE32+ base + Filter 29 (16 + 13), `go = [0, 0]`, cut core varint `0x82`:
    // base check (`go[0] < span.1`) -> `TooLarge` before reading the cut inner header.
    let ordinary_pe = make_pe(1, 24, 0x1000);
    let f29_cut = [0x20u8, 29, 0, 0, 0x82];
    assert_eq!(decoded(&ordinary_pe, &f29_cut, opts), Err(ndelta::Error::TooLarge));
    assert_eq!(decoded(&ordinary_pe, &wrap_filter8(0, 4096, 0, 12, &f29_cut), opts), Err(ndelta::Error::TooLarge));

    // Confirm mutable stream & mapped decoders leave caller's base intact on refusal.
    let mut b_stream = ordinary_pe.clone();
    assert!(ndelta::decode_stream_mut(&mut b_stream, &f29_cut[..], std::io::sink(), opts).is_err());
    assert_eq!(b_stream, ordinary_pe);
    let mut b_mapped = ordinary_pe.clone();
    assert!(ndelta::decode_mapped_mut(&mut b_mapped, &f29_cut, std::io::sink(), opts).is_err());
    assert_eq!(b_mapped, ordinary_pe);

    // 2. PE32+ base failing `S * E <= L` (`S = 14, E = 1, L = 12`) + Filter 13:
    // - cut core varint `0x82` -> `TooLarge`
    // - segmented header with negative declared length (`diff = -(base.len() + 1)`) -> `TooLarge`
    // - absent or non-core first byte -> `Truncated` / `Corrupt` ahead of base check
    let bad_pe = make_pe(14, 12, 0x1000);
    let f13_cut = [0x20u8, 13, 0x82];
    assert_eq!(decoded(&bad_pe, &f13_cut, opts), Err(ndelta::Error::TooLarge));
    let neg_diff = -(i64::try_from(bad_pe.len()).unwrap() + 1);
    let mut f13_neg_seg = vec![0x20u8, 13];
    varint(&mut f13_neg_seg, ((neg_diff << 1) ^ (neg_diff >> 63)).cast_unsigned() << 4 | 2 << 2 | 0b10);
    assert_eq!(decoded(&bad_pe, &f13_neg_seg, opts), Err(ndelta::Error::TooLarge));
    assert_eq!(decoded(&bad_pe, &wrap_filter8(0, 4096, 0, 12, &f13_neg_seg), opts), Err(ndelta::Error::TooLarge));
    assert_eq!(decoded(&bad_pe, &[0x20, 13], opts), Err(ndelta::Error::Truncated));
    assert_eq!(decoded(&bad_pe, &[0x20, 13, 0x40], opts), Err(ndelta::Error::Corrupt));

    // 3. Filter 8 around Filter 10 (DEX_OFFSETS) on non-DEX base with cut core header (Opus S1)
    // and with oversized valid core header under `max_output`: remap fails ahead of core checks
    // (`Corrupt` with `jvm`, `MissingFeature("jvm")` without `jvm`; council r27, Astra F3).
    #[cfg(feature = "jvm")]
    let f10_err = ndelta::Error::Corrupt;
    #[cfg(not(feature = "jvm"))]
    let f10_err = ndelta::Error::MissingFeature("jvm");
    let f8_f10_cut = wrap_filter8(0, 16, 0, 12, &[0x20, 10, 0, 0x82]);
    assert_eq!(decoded(b"", &f8_f10_cut, opts), Err(f10_err));
    let valid_inner = ndelta::encode_with(b"", &[0u8; 64], ndelta::Options::level(1).check(false).containers(false));
    let mut f10_valid = vec![0x20u8, 10, 0];
    f10_valid.extend_from_slice(&valid_inner);
    let f8_f10_big = wrap_filter8(0, 16, 0, 12, &f10_valid);
    assert_eq!(decoded(b"", &f8_f10_big, opts.max_output(1)), Err(f10_err));

    // 4. Filter 8 streaming slot refusal vs later inner segment `UnsupportedVersion` across all
    // entry points (both segmented core and Filter 7 around segmented core).
    let mut seg0 = vec![0u8; SEG];
    seg0[4096..4128].fill(0xAA); // non-zero slot in segment 0
    let seg_zero = vec![0u8; SEG];

    let read_varint = |data: &[u8]| -> (u64, usize) {
        let (mut v, mut s) = (0u64, 0u32);
        for (i, &b) in data.iter().enumerate() {
            v |= u64::from(b & 0x7f) << s;
            if b & 0x80 == 0 {
                return (v, i + 1);
            }
            s += 7;
        }
        unreachable!()
    };
    let build_segmented = |inner_filter: Option<u64>, segs: &[&[u8]], bad_last: bool| {
        let total = segs.len() * SEG;
        let mut d = Vec::new();
        if let Some(f) = inner_filter {
            d.push(0x20);
            varint(&mut d, f);
        }
        let diff = i64::try_from(total).unwrap();
        varint(&mut d, ((diff << 1) ^ (diff >> 63)).cast_unsigned() << 4 | 2 << 2 | 0b10);
        d.push(16);
        for (k, seg) in segs.iter().enumerate() {
            if bad_last && k + 1 == segs.len() {
                let body = [0u8, 0x10]; // archive entry with retired first byte -> UnsupportedVersion
                varint(&mut d, 0);
                varint(&mut d, ((body.len() as u64) << 2) | 2);
                varint(&mut d, 1);
                varint(&mut d, 2);
                d.extend_from_slice(&body);
            } else {
                let enc = ndelta::encode_with(b"", seg, ndelta::Options::level(1).check(false).containers(false));
                let (head, used) = read_varint(&enc);
                let layout = (head >> 2) & 3;
                let body = &enc[used..];
                varint(&mut d, 0);
                varint(&mut d, ((body.len() as u64) << 2) | layout);
                d.extend_from_slice(body);
            }
        }
        wrap_filter8(0, 4096, 0, 12, &d)
    };

    let seg_core_bad = build_segmented(None, &[&seg0, &seg_zero], true);
    let seg_core_ctrl = build_segmented(None, &[&seg0, &seg_zero], false);
    assert_eq!(decoded(b"", &seg_core_bad, opts), Err(ndelta::Error::UnsupportedVersion));
    assert_eq!(decoded(b"", &seg_core_ctrl, opts), Err(ndelta::Error::Corrupt));

    let seg_f7_bad = build_segmented(Some(7), &[&seg0, &seg_zero, &seg_zero], true);
    let seg_f7_ctrl = build_segmented(Some(7), &[&seg0, &seg_zero, &seg_zero], false);
    assert_eq!(decoded(b"", &seg_f7_bad, opts), Err(ndelta::Error::UnsupportedVersion));
    assert_eq!(decoded(b"", &seg_f7_ctrl, opts), Err(ndelta::Error::Corrupt));
}

/// Filter 13 must preserve non-fitting 4-byte unwind discovery headers across forward and inverse
/// passes: both the small 3-entry witness (`decode_stream_mut` / `decode_mapped_mut` on cut and
/// splice deltas, directly and inside Filter 8) and the encoder-reachable 65-entry 2-section
/// witness (`encode_with` / `encode_with_mut` with `check(false)` and `check(true)`) must leave
/// mutable caller buffers intact and decode to exact original bytes (council r27, Astra F1).
#[test]
#[allow(clippy::too_many_lines)]
fn pe_unwind_discovery_header_roundtrip_and_mut_preservation() {
    let put16 = |b: &mut [u8], o: usize, v: u16| b[o..o + 2].copy_from_slice(&v.to_le_bytes());
    let put32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    let wrap_f8 = |start: u64, limit: u64, gap: u64, page_log: u64, inner: &[u8]| {
        let mut d = vec![0x20u8, 8];
        for v in [1u64, start, limit, gap, page_log] {
            varint(&mut d, v);
        }
        d.extend_from_slice(inner);
        d
    };
    let rec = [0x08u8, 0, 0, 0, 0, 0, 0xff, 0, 0, 0, 0, 0];

    // 1. Small 3-entry PE32+ witness.
    let mut small = vec![0u8; 0x400];
    small[0..2].copy_from_slice(b"MZ");
    put32(&mut small, 0x3c, 0x80);
    small[0x80..0x84].copy_from_slice(b"PE\0\0");
    put16(&mut small, 0x84, 0x8664);
    put16(&mut small, 0x86, 1);
    put16(&mut small, 0x94, 240);
    put16(&mut small, 0x98, 0x20b);
    put32(&mut small, 0x98 + 108, 16);
    put32(&mut small, 0x98 + 136, 0x11c0);
    put32(&mut small, 0x98 + 140, 36);
    let sh = 0x98 + 240;
    put32(&mut small, sh + 8, 0x200);
    put32(&mut small, sh + 12, 0x1000);
    put32(&mut small, sh + 16, 0x200);
    put32(&mut small, sh + 20, 0x200);
    put32(&mut small, 0x3c8, 0x1160);
    put32(&mut small, 0x3d4, 0x1180);
    put32(&mut small, 0x3e0, 0x1184);
    small[0x360..0x36c].copy_from_slice(&rec);
    small[0x380..0x38c].copy_from_slice(&rec);

    let opts = ndelta::DecodeOptions::default();
    let cut = [0x20u8, 0x0d, 0x82];
    let splice = [0x20u8, 0x0d, 0x15];
    let cut_f8 = wrap_f8(0, 16, 0, 12, &cut);
    // Filter 8 table covering bytes [0, 16) with zeroed slot at [0x310, 0x330) inside `small`.
    let splice_f8 = wrap_f8(0, 16, 0x300, 12, &splice);

    for delta in [&cut[..], &cut_f8[..]] {
        assert_eq!(decoded(&small, delta, opts), Err(ndelta::Error::Truncated));
        let mut b_stream = small.clone();
        let err = ndelta::decode_stream_mut(&mut b_stream, delta, std::io::sink(), opts).unwrap_err();
        assert_eq!(err.get_ref().and_then(|e| e.downcast_ref::<ndelta::Error>()), Some(&ndelta::Error::Truncated));
        assert_eq!(b_stream, small, "decode_stream_mut must restore base after error");
        let mut b_mapped = small.clone();
        let err = ndelta::decode_mapped_mut(&mut b_mapped, delta, std::io::sink(), opts).unwrap_err();
        assert_eq!(err.get_ref().and_then(|e| e.downcast_ref::<ndelta::Error>()), Some(&ndelta::Error::Truncated));
        assert_eq!(b_mapped, small, "decode_mapped_mut must restore base after error");
    }

    for (delta, has_f8) in [(&splice[..], false), (&splice_f8[..], true)] {
        let direct = decoded(&small, delta, opts).unwrap();
        assert_eq!(direct[0x386], 0xff);
        if has_f8 {
            assert_eq!(&direct[..0x310], &small[..0x310]);
            assert_eq!(&direct[0x330..], &small[0x330..]);
        } else {
            assert_eq!(direct, small);
        }
        let mut b_stream = small.clone();
        let mut out_stream = Vec::new();
        ndelta::decode_stream_mut(&mut b_stream, delta, &mut out_stream, opts).unwrap();
        assert_eq!(out_stream, direct);
        assert_eq!(b_stream, small, "decode_stream_mut must restore base after success");
        let mut b_mapped = small.clone();
        let mut out_mapped = Vec::new();
        ndelta::decode_mapped_mut(&mut b_mapped, delta, &mut out_mapped, opts).unwrap();
        assert_eq!(out_mapped, direct);
        assert_eq!(b_mapped, small, "decode_mapped_mut must restore base after success");
    }

    // 2. Encoder-reachable 65-entry / 2-section PE32+ witness.
    let mut base_orig = vec![0u8; 0x90c];
    base_orig[0..2].copy_from_slice(b"MZ");
    put32(&mut base_orig, 0x3c, 0x80);
    base_orig[0x80..0x84].copy_from_slice(b"PE\0\0");
    put16(&mut base_orig, 0x84, 0x8664);
    put16(&mut base_orig, 0x86, 2);
    put16(&mut base_orig, 0x94, 240);
    put16(&mut base_orig, 0x98, 0x20b);
    put32(&mut base_orig, 0x98 + 108, 16);
    put32(&mut base_orig, 0x98 + 136, 0x2000);
    put32(&mut base_orig, 0x98 + 140, 65 * 12);
    // Section 0: VA 0x1000, raw [0x200, 0x600)
    put32(&mut base_orig, sh + 8, 0x400);
    put32(&mut base_orig, sh + 12, 0x1000);
    put32(&mut base_orig, sh + 16, 0x400);
    put32(&mut base_orig, sh + 20, 0x200);
    // Section 1: VA 0x2000, raw [0x600, 0x90c) (.pdata)
    put32(&mut base_orig, sh + 40 + 8, 65 * 12);
    put32(&mut base_orig, sh + 40 + 12, 0x2000);
    put32(&mut base_orig, sh + 40 + 16, 65 * 12);
    put32(&mut base_orig, sh + 40 + 20, 0x600);
    for i in 0..64usize {
        let off = 0x200 + 16 * i;
        base_orig[off..off + 12].copy_from_slice(&rec);
        put32(&mut base_orig, 0x600 + 12 * i + 8, u32::try_from(0x1000 + 16 * i).unwrap());
    }
    // Entry 65 names 0x13f4 (inside the 64th handler at raw 0x5f4..0x5f8).
    put32(&mut base_orig, 0x600 + 12 * 64 + 8, 0x13f4);

    let mut new_orig = base_orig.clone();
    new_orig[0x40] ^= 0x5a;

    for check in [false, true] {
        let enc_opts = ndelta::Options::level(3)
            .check(check)
            .containers(false)
            .fonts(false)
            .base64(false)
            .words(false)
            .call_sites(false)
            .codesign(false);
        let d_copy = ndelta::encode_with(&base_orig[..], &new_orig, enc_opts);
        let mut b_mut = base_orig.clone();
        let mut n_mut = new_orig.clone();
        let d_mut = ndelta::encode_with_mut(&mut b_mut, &mut n_mut, enc_opts);
        assert_eq!(b_mut, base_orig, "encode_with_mut must preserve base (check={check})");
        assert_eq!(n_mut, new_orig, "encode_with_mut must preserve new (check={check})");
        assert_eq!(d_copy, d_mut, "encode_with and encode_with_mut must emit identical deltas (check={check})");
        if !check {
            assert_eq!(&d_copy[..2], &[0x20, 13], "witness must select Filter 13");
        }
        for delta in [&d_copy, &d_mut] {
            assert_eq!(decoded(&base_orig, delta, opts).unwrap(), new_orig);
            let mut b_s = base_orig.clone();
            let mut out_s = Vec::new();
            ndelta::decode_stream_mut(&mut b_s, &delta[..], &mut out_s, opts).unwrap();
            assert_eq!(out_s, new_orig);
            assert_eq!(b_s, base_orig);
            let mut b_m = base_orig.clone();
            let mut out_m = Vec::new();
            ndelta::decode_mapped_mut(&mut b_m, delta, &mut out_m, opts).unwrap();
            assert_eq!(out_m, new_orig);
            assert_eq!(b_m, base_orig);
        }
    }
}

/// Filter 29 (`PE_UNWIND | GO_FUNCS`) must refuse a base when stepping Go's function table first
/// would introduce a PE unwind layout where none existed before Go (council r28, Astra F1),
/// returning `TooLarge` across every decode entry point (with and without `max_memory`) while
/// leaving mutable caller bases bit-for-bit intact; ordinary no-layout Go and already-disjoint
/// PE+Go (`go >= span.1`) controls must keep decoding cleanly.
#[test]
#[allow(clippy::too_many_lines)]
fn filter29_go_introduced_pe_layout_refused_across_entry_points() {
    let put16 = |b: &mut [u8], o: usize, v: u16| b[o..o + 2].copy_from_slice(&v.to_le_bytes());
    let put32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    let put64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());

    // Astra R28 F1 witness: directory 3 at 0x120 starts unmapped (RVA 0x21c0, size 24),
    // and Go functab at 0x118 (header at 0xa0) turns it into mapped RVA 0x11c0 ([0x3c0, 0x3d8)).
    let mut img = vec![0u8; 0x400];
    img[0..2].copy_from_slice(b"MZ");
    put32(&mut img, 0x3c, 0x80);
    img[0x80..0x84].copy_from_slice(b"PE\0\0");
    put16(&mut img, 0x84, 0x8664);
    put16(&mut img, 0x86, 1);
    put16(&mut img, 0x94, 240);
    put16(&mut img, 0x98, 0x20b);
    put32(&mut img, 0x98 + 108, 16);
    img[0xa0..0xa8].copy_from_slice(&[0xf1, 0xff, 0xff, 0xff, 0, 0, 1, 8]);
    put64(&mut img, 0xa0 + 8, 1);
    for k in 0..5 {
        put64(&mut img, 0xa0 + 32 + 8 * k, 0x78);
    }
    put32(&mut img, 0x118, 0x1000);
    put32(&mut img, 0x11c, 0);
    put32(&mut img, 0x120, 0x21c0);
    put32(&mut img, 0x124, 24);
    let sh = 0x98 + 240;
    put32(&mut img, sh + 8, 0x200);
    put32(&mut img, sh + 12, 0x1000);
    put32(&mut img, sh + 16, 0x200);
    put32(&mut img, sh + 20, 0x200);
    put32(&mut img, 0x3c8, 0x1160);
    put32(&mut img, 0x3d4, 0x1180);
    let rec = [0x08u8, 0, 0, 0, 0, 0, 0xff, 0, 0, 0, 0, 0];
    img[0x360..0x36c].copy_from_slice(&rec);
    img[0x380..0x38c].copy_from_slice(&rec);

    // 1. Astra's exact splice delta `20 1d a0 01 00 1f` (and cut inner `20 1d a0 01 00 82`,
    //    plus segmented inner delta hitting the streaming segmented mutable path).
    let splice = [0x20u8, 0x1d, 0xa0, 0x01, 0x00, 0x1f];
    let cut = [0x20u8, 0x1d, 0xa0, 0x01, 0x00, 0x82];
    let mut seg = vec![0x20u8, 0x1d, 0xa0, 0x01, 0x00];
    let seg_out = [0u8; 16];
    let enc = ndelta::encode_with(b"", &seg_out, ndelta::Options::level(1).check(false).containers(false));
    let (mut enc_head, mut enc_used) = (0u64, 0usize);
    for &b in &enc {
        enc_head |= u64::from(b & 0x7f) << (7 * enc_used);
        enc_used += 1;
        if b < 0x80 {
            break;
        }
    }
    let enc_layout = (enc_head >> 2) & 3;
    let enc_body = &enc[enc_used..];
    let diff = i64::try_from(seg_out.len()).unwrap() - i64::try_from(img.len()).unwrap();
    varint(&mut seg, (((diff << 1) ^ (diff >> 63)).cast_unsigned() << 4) | (2 << 2) | 0b10);
    seg.push(16); // segment size = 64 KiB (1 part covering 16 bytes)
    varint(&mut seg, 0); // base cursor
    varint(&mut seg, ((enc_body.len() as u64) << 2) | enc_layout);
    seg.extend_from_slice(enc_body);

    for opts in [ndelta::DecodeOptions::default(), ndelta::DecodeOptions::default().max_memory(Some(1 << 20))] {
        for delta in [&splice[..], &cut[..], &seg[..]] {
            assert_eq!(decoded(&img, delta, opts), Err(ndelta::Error::TooLarge));
            let mut b_stream = img.clone();
            let err = ndelta::decode_stream_mut(&mut b_stream, Chunked { data: delta, chunk: 7 }, std::io::sink(), opts).unwrap_err();
            assert_eq!(error(&err), ndelta::Error::TooLarge);
            assert_eq!(b_stream, img, "decode_stream_mut must leave base unchanged on Filter 29 refusal");
            let mut b_mapped = img.clone();
            let err = ndelta::decode_mapped_mut(&mut b_mapped, delta, std::io::sink(), opts).unwrap_err();
            assert_eq!(error(&err), ndelta::Error::TooLarge);
            assert_eq!(b_mapped, img, "decode_mapped_mut must leave base unchanged on Filter 29 refusal");
        }
    }

    // 2. Positive controls: Filter 29 with ordinary no-layout Go buffer and already-disjoint PE+Go.
    let mut plain_go = vec![0u8; 0x200];
    plain_go[0x40..0x48].copy_from_slice(&[0xf1, 0xff, 0xff, 0xff, 0, 0, 1, 8]);
    put64(&mut plain_go, 0x40 + 8, 1);
    for k in 0..5 {
        put64(&mut plain_go, 0x40 + 32 + 8 * k, 0x48);
    }
    put32(&mut plain_go, 0x88, 0x100);
    put32(&mut plain_go, 0x8c, 16);
    put32(&mut plain_go, 0x90, 0x200);
    put32(&mut plain_go, 0x94, 56);
    let plain_delta = [0x20u8, 0x1d, 0x40, 0x40, 0x15];
    assert_eq!(decoded(&plain_go, &plain_delta, ndelta::DecodeOptions::default()).unwrap(), plain_go);

    let mut disjoint = vec![0u8; 0x600];
    disjoint[..0x400].copy_from_slice(&img);
    disjoint[0xa0..0x104].fill(0);
    disjoint[0x118..0x120].fill(0);
    put32(&mut disjoint, 0x120, 0x11c0);
    put32(&mut disjoint, 0x124, 24);
    disjoint[0x400..0x408].copy_from_slice(&[0xf1, 0xff, 0xff, 0xff, 0, 0, 1, 8]);
    put64(&mut disjoint, 0x400 + 8, 1);
    for k in 0..5 {
        put64(&mut disjoint, 0x400 + 32 + 8 * k, 0x48);
    }
    put32(&mut disjoint, 0x448, 0x100);
    put32(&mut disjoint, 0x44c, 16);
    put32(&mut disjoint, 0x450, 0x200);
    put32(&mut disjoint, 0x454, 56);
    let mut disjoint_delta = vec![0x20u8, 0x1d];
    varint(&mut disjoint_delta, 0x400);
    varint(&mut disjoint_delta, 0x400);
    disjoint_delta.push(0x15);
    assert_eq!(decoded(&disjoint, &disjoint_delta, ndelta::DecodeOptions::default()).unwrap(), disjoint);
    let mut b_mut = disjoint.clone();
    let mut out = Vec::new();
    ndelta::decode_mapped_mut(&mut b_mut, &disjoint_delta, &mut out, ndelta::DecodeOptions::default()).unwrap();
    assert_eq!(out, disjoint);
    assert_eq!(b_mut, disjoint);
}

/// On `ELF_TABLES | GO_FUNCS` (Filter 27 = `11 | 16`), if `go_funcs` introduces a valid
/// `.eh_frame_hdr` / `.eh_frame` layout whose unwind scratch exceeds `max_memory`, every decode
/// entry point must refuse with `TooLarge` and mutable entry points must roll back Go so caller
/// bases stay intact.
#[test]
fn pre_table_go_enforces_max_memory_and_restores_base() {
    let put16 = |b: &mut [u8], o: usize, v: u16| b[o..o + 2].copy_from_slice(&v.to_le_bytes());
    let put32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    let put64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());

    let mut img = vec![0u8; 0x20400];
    img[0..6].copy_from_slice(b"\x7fELF\x02\x01");
    put64(&mut img, 0x28, 0x200);
    put16(&mut img, 0x3a, 0x40);
    put16(&mut img, 0x3c, 4);
    put16(&mut img, 0x3e, 1);
    put32(&mut img, 0x240 + 4, 3);
    put64(&mut img, 0x240 + 0x18, 0x300);
    put64(&mut img, 0x240 + 0x20, 0x40);
    img[0x300..0x319].copy_from_slice(b"\0.eh_frame_hdr\0.eh_frame\0");
    put32(&mut img, 0x280, 1);
    put32(&mut img, 0x280 + 4, 1);
    put64(&mut img, 0x280 + 0x10, 0x1000);
    put64(&mut img, 0x280 + 0x18, 0x120);
    put64(&mut img, 0x280 + 0x20, 0x40);
    put32(&mut img, 0x2c0, 15);
    put32(&mut img, 0x2c0 + 4, 1);
    put64(&mut img, 0x2c0 + 0x10, 0x2000);
    put64(&mut img, 0x2c0 + 0x18, 0x400);
    put64(&mut img, 0x2c0 + 0x20, 0x20000);
    img[0x60..0x68].copy_from_slice(&[0xf1, 0xff, 0xff, 0xff, 0, 0, 1, 8]);
    put64(&mut img, 0x60 + 8, 1);
    for k in 0..5 {
        put64(&mut img, 0x60 + 32 + 8 * k, 0xb8);
    }
    put32(&mut img, 0x118, 0x1000_0000);
    put32(&mut img, 0x120, u32::from_le_bytes([1, 0x1b, 0x03, 0x3b]).wrapping_add(0x1000_0000));

    let splice = [0x20u8, 27, 0x60, 0x60, 0x15];
    let tight = ndelta::DecodeOptions::default().max_memory(Some(64 * 1024));
    assert_eq!(decoded(&img, &splice, tight), Err(ndelta::Error::TooLarge));
    let mut b_stream = img.clone();
    let err = ndelta::decode_stream_mut(&mut b_stream, &splice[..], std::io::sink(), tight).unwrap_err();
    assert_eq!(error(&err), ndelta::Error::TooLarge);
    assert_eq!(b_stream, img, "decode_stream_mut must restore base on Filter 27 post-pre scratch refusal");
    let mut b_mapped = img.clone();
    let err = ndelta::decode_mapped_mut(&mut b_mapped, &splice, std::io::sink(), tight).unwrap_err();
    assert_eq!(error(&err), ndelta::Error::TooLarge);
    assert_eq!(b_mapped, img, "decode_mapped_mut must restore base on Filter 27 post-pre scratch refusal");

    // With sufficient memory budget, the exact same delta round-trips cleanly.
    let ample = ndelta::DecodeOptions::default().max_memory(Some(4 << 20));
    assert_eq!(decoded(&img, &splice, ample).unwrap(), img);
}

/// On plain Filter 11 (`ELF_TABLES`), an `SHT_RELA` table overlapping `.eh_frame_hdr` can expose
/// a large `.eh_frame` only after `rela(true)` runs (R29 F1). Using an empty-output inner delta
/// and a budget larger than the base copy (`256 KiB` > `129 KiB` base, < `768 KiB` unwind scratch)
/// ensures every entry point refuses specifically on the base's post-`rela` scratch check and
/// mutable entry points restore the caller's base bit for bit.
#[test]
fn elf_tables_rela_enforces_max_memory_and_restores_base() {
    let put16 = |b: &mut [u8], o: usize, v: u16| b[o..o + 2].copy_from_slice(&v.to_le_bytes());
    let put32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    let put64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());

    let mut img = vec![0u8; 0x20400];
    img[0..6].copy_from_slice(b"\x7fELF\x02\x01");
    put64(&mut img, 0x28, 0x200);
    put16(&mut img, 0x3a, 0x40);
    put16(&mut img, 0x3c, 5);
    put16(&mut img, 0x3e, 1);
    put32(&mut img, 0x240 + 4, 3);
    put64(&mut img, 0x240 + 0x18, 0x340);
    put64(&mut img, 0x240 + 0x20, 0x40);
    img[0x340..0x359].copy_from_slice(b"\0.eh_frame_hdr\0.eh_frame\0");
    put32(&mut img, 0x280, 1);
    put32(&mut img, 0x280 + 4, 1);
    put64(&mut img, 0x280 + 0x10, 0x1000);
    put64(&mut img, 0x280 + 0x18, 0x100);
    put64(&mut img, 0x280 + 0x20, 0x40);
    put32(&mut img, 0x2c0, 15);
    put32(&mut img, 0x2c0 + 4, 1);
    put64(&mut img, 0x2c0 + 0x10, 0x2000);
    put64(&mut img, 0x2c0 + 0x18, 0x400);
    put64(&mut img, 0x2c0 + 0x20, 0x20000);
    put32(&mut img, 0x300 + 4, 4);
    put64(&mut img, 0x300 + 0x18, 0xe8);
    put64(&mut img, 0x300 + 0x20, 48);
    put64(&mut img, 0x300 + 0x38, 24);
    put64(&mut img, 0xe8, 1);
    put64(&mut img, 0x100, u64::from(u32::from_le_bytes([1, 0x1b, 0x03, 0x3b])) + 1);

    let mut delta = vec![0x20u8, 11];
    delta.extend_from_slice(&ndelta::encode(&img, b""));

    // Explicitly segmented inner delta (LAYOUT_SEGMENTED) so `decode_stream_mut` and
    // `decode_mapped_mut` directly enter `stream.rs::decode_filtered`'s `filter_base` preflight.
    let seg_inner = ndelta::encode_with(b"", b"A", ndelta::Options::level(1).check(false).containers(false));
    let mut seg_delta = vec![0x20u8, 11];
    seg_delta.extend_from_slice(&one_entry(img.len(), 0, 1, &seg_inner));

    let tight = ndelta::DecodeOptions::default().max_memory(Some(256 * 1024));
    let ample = ndelta::DecodeOptions::default().max_memory(Some(2 << 20));
    for (d, expected, kind) in [(&delta, &b""[..], "splice"), (&seg_delta, &b"A"[..], "segmented")] {
        assert_eq!(decoded(&img, d, tight), Err(ndelta::Error::TooLarge), "{kind}");
        let mut b_stream = img.clone();
        let err = ndelta::decode_stream_mut(&mut b_stream, &d[..], std::io::sink(), tight).unwrap_err();
        assert_eq!(error(&err), ndelta::Error::TooLarge, "{kind}");
        assert_eq!(b_stream, img, "decode_stream_mut must restore base on Filter 11 ({kind}) post-rela refusal");
        let mut b_mapped = img.clone();
        let err = ndelta::decode_mapped_mut(&mut b_mapped, d, std::io::sink(), tight).unwrap_err();
        assert_eq!(error(&err), ndelta::Error::TooLarge, "{kind}");
        assert_eq!(b_mapped, img, "decode_mapped_mut must restore base on Filter 11 ({kind}) post-rela refusal");

        assert_eq!(decoded(&img, d, ample).unwrap(), expected, "{kind}");
        let mut b_stream = img.clone();
        let mut out_stream = Vec::new();
        ndelta::decode_stream_mut(&mut b_stream, &d[..], &mut out_stream, ample).unwrap();
        assert_eq!(out_stream, expected, "{kind}");
        assert_eq!(b_stream, img, "{kind}");
        let mut b_mapped = img.clone();
        let mut out_mapped = Vec::new();
        ndelta::decode_mapped_mut(&mut b_mapped, d, &mut out_mapped, ample).unwrap();
        assert_eq!(out_mapped, expected, "{kind}");
        assert_eq!(b_mapped, img, "{kind}");
    }
}

/// On Filter 139 (`ELF_TABLES | ARM64_CODE`), an aligned `BL`-shaped word at the end of
/// `.eh_frame_hdr\0` in `.shstrtab` hides the unwind tables in the filtered output until
/// `arm64(false)` runs on output undo (R29 F2). Every entry point must charge the post-`arm64`
/// unwind scratch against `max_memory` and refuse with `TooLarge` against any base.
#[test]
fn elf_tables_arm64_undo_enforces_max_memory() {
    let put16 = |b: &mut [u8], o: usize, v: u16| b[o..o + 2].copy_from_slice(&v.to_le_bytes());
    let put32 = |b: &mut [u8], o: usize, v: u32| b[o..o + 4].copy_from_slice(&v.to_le_bytes());
    let put64 = |b: &mut [u8], o: usize, v: u64| b[o..o + 8].copy_from_slice(&v.to_le_bytes());

    let mut plain = vec![0u8; 0x20400];
    plain[0..6].copy_from_slice(b"\x7fELF\x02\x01");
    put16(&mut plain, 0x12, 183);
    put64(&mut plain, 0x20, 0x40);
    put64(&mut plain, 0x28, 0x200);
    put16(&mut plain, 0x36, 56);
    put16(&mut plain, 0x38, 1);
    put16(&mut plain, 0x3a, 0x40);
    put16(&mut plain, 0x3c, 4);
    put16(&mut plain, 0x3e, 1);
    put32(&mut plain, 0x40, 1);
    put32(&mut plain, 0x40 + 4, 1);
    put64(&mut plain, 0x40 + 8, 0x80);
    put64(&mut plain, 0x40 + 0x20, 0x20380);
    put32(&mut plain, 0x240 + 4, 3);
    put64(&mut plain, 0x240 + 0x18, 0x300);
    put64(&mut plain, 0x240 + 0x20, 0x40);
    plain[0x301..0x30f].copy_from_slice(b".eh_frame_hdr\0");
    plain[0x30f] = 0x94;
    plain[0x320..0x32a].copy_from_slice(b".eh_frame\0");
    put32(&mut plain, 0x280, 1);
    put32(&mut plain, 0x280 + 4, 1);
    put64(&mut plain, 0x280 + 0x10, 0x1000);
    put64(&mut plain, 0x280 + 0x18, 0x100);
    put64(&mut plain, 0x280 + 0x20, 0x40);
    plain[0x100..0x104].copy_from_slice(&[1, 0x1b, 0x03, 0x3b]);
    put32(&mut plain, 0x2c0, 0x20);
    put32(&mut plain, 0x2c0 + 4, 1);
    put64(&mut plain, 0x2c0 + 0x10, 0x2000);
    put64(&mut plain, 0x2c0 + 0x18, 0x400);
    put64(&mut plain, 0x2c0 + 0x20, 0x20000);

    // Forward-code the single aligned BL word at 0x30c: pc = 0x30c >> 2 = 0xc3, c = 1.
    let mut filtered = plain.clone();
    let v = u32::from_le_bytes(plain[0x30c..0x310].try_into().unwrap());
    let coded = (v & 0xfc00_0000) | (v.wrapping_add(0x30c >> 2) & 0x03ff_ffff);
    filtered[0x30c..0x310].copy_from_slice(&coded.to_le_bytes());

    let mut delta = vec![0x20u8, 0x8b, 0x01]; // Filter 139 = ELF_TABLES | ARM64_CODE
    delta.extend_from_slice(&ndelta::encode(b"", &filtered));

    // Explicitly segmented inner delta (LAYOUT_SEGMENTED, 64 KiB segment stride: two 64 KiB
    // segments plus a 1 KiB tail) so streaming/mapped entry points enter `decode_filtered` ->
    // `Undo::plan` (declines ARM64_CODE) -> whole-output `apply_limited` fallback (while
    // `decode_with`/`Decoder` enforce the same guard via `decoding.rs`).
    let read_varint = |b: &[u8]| -> (u64, usize) {
        let (mut v, mut s) = (0u64, 0u32);
        for (i, &byte) in b.iter().enumerate() {
            v |= u64::from(byte & 0x7f) << s;
            if byte & 0x80 == 0 {
                return (v, i + 1);
            }
            s += 7;
        }
        unreachable!()
    };
    let mut seg_delta = vec![0x20u8, 0x8b, 0x01];
    let diff = i64::try_from(filtered.len()).unwrap();
    varint(&mut seg_delta, ((diff << 1) ^ (diff >> 63)).cast_unsigned() << 4 | 2 << 2 | 0b10);
    seg_delta.push(16);
    for chunk in filtered.chunks(65_536) {
        let enc = ndelta::encode_with(b"", chunk, ndelta::Options::level(1).check(false).containers(false));
        let (head, used) = read_varint(&enc);
        let layout = (head >> 2) & 3;
        let body = &enc[used..];
        varint(&mut seg_delta, 0);
        varint(&mut seg_delta, ((body.len() as u64) << 2) | layout);
        seg_delta.extend_from_slice(body);
    }

    let tight = ndelta::DecodeOptions::default().max_memory(Some(384 * 1024));
    let ample = ndelta::DecodeOptions::default().max_memory(Some(2 << 20));
    for (d, kind) in [(&delta, "ordinary"), (&seg_delta, "segmented")] {
        assert_eq!(decoded(b"", d, tight), Err(ndelta::Error::TooLarge), "{kind}");
        assert_eq!(decoded(b"", d, ample).unwrap(), plain, "{kind}");
    }
}
