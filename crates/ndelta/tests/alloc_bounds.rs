//! Dedicated counting-allocator integration test binary measuring exact heap allocations under
//! `DecodeOptions::max_output` and adversarial inputs, with tests serialized via `SERIAL` to avoid
//! cross-test noise (release review 1 RB-2, SF-1, SF-2, NIT-2).

#![cfg(all(feature = "std", feature = "containers"))]
#![allow(clippy::unwrap_used)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct CountingAlloc;

static ALLOCATED_BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);

fn record_live(live: usize) {
    let mut peak = PEAK_BYTES.load(Ordering::Relaxed);
    while live > peak {
        match PEAK_BYTES.compare_exchange_weak(peak, live, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(cur) => peak = cur,
        }
    }
}

fn reset_peak() -> usize {
    let baseline = LIVE_BYTES.load(Ordering::Relaxed);
    PEAK_BYTES.store(baseline, Ordering::Relaxed);
    baseline
}

fn peak_delta(baseline: usize) -> usize {
    PEAK_BYTES.load(Ordering::Relaxed).saturating_sub(baseline)
}

// SAFETY: forwards directly to std::alloc::System while recording requested and peak live bytes.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCATED_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        let live = LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        record_live(live);
        // SAFETY: delegated to System with identical layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: delegated to System with identical pointer and layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        ALLOCATED_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        let live = LIVE_BYTES.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
        record_live(live);
        // SAFETY: delegated to System with identical layout.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCATED_BYTES.fetch_add(new_size, Ordering::Relaxed);
        // Counted as an allocator that moves the block: the old one and the new one, then the
        // new one alone.
        record_live(LIVE_BYTES.load(Ordering::Relaxed) + new_size);
        if new_size >= layout.size() {
            LIVE_BYTES.fetch_add(new_size - layout.size(), Ordering::Relaxed);
        } else {
            LIVE_BYTES.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
        }
        // SAFETY: delegated to System with identical arguments.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push(u8::try_from(v & 0x7f).unwrap() | 0x80);
        v >>= 7;
    }
    out.push(u8::try_from(v).unwrap());
}

static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A small manifest and output cannot justify a large inner body, even without
/// a memory limit. Keep the sizes modest so a regression is cheap to run.
#[test]
fn container_checks_large_reservations_against_its_manifest() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut delta = vec![0x40, 8, 64, 1, 0, 3, 1, 2, 0x50];
    varint(&mut delta, (8 << 20) << 1);
    delta.extend_from_slice(&[0, 0, 3, 1]);
    let opts = ndelta::DecodeOptions::default().max_output(64).threads(1);
    let before = ALLOCATED_BYTES.load(Ordering::Relaxed);
    let result = ndelta::decode_with(b"", &delta, opts);
    let used = ALLOCATED_BYTES.load(Ordering::Relaxed).wrapping_sub(before);
    assert!(used < 64 << 10, "allocated {used} bytes");
    assert_eq!(result, Err(ndelta::Error::TooLarge));
}

#[test]
fn container_max_memory_and_max_output_bound_heap_allocations() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // Path A: 18-byte container delta with small new_len and inner 128 MiB L0 delta (or forged
    // manifest plain/corrections lengths). Under max_memory(Some(64 KiB)), must reject with
    // TooLarge and < 64 KiB allocated before allocating the inner buffer.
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
        let opts = ndelta::DecodeOptions::default().max_output(64).max_memory(Some(64 << 10)).threads(1);
        let before = ALLOCATED_BYTES.load(Ordering::Relaxed);
        let r = ndelta::decode_with(b"", &delta, opts);
        let used = ALLOCATED_BYTES.load(Ordering::Relaxed).wrapping_sub(before);
        assert_eq!(r, Err(ndelta::Error::TooLarge), "flags={flags} new_len={new_len} plain={plain} corr={corr}");
        assert!(
            used < 64 << 10,
            "Path A allocated {used} bytes under max_memory(64 KiB) for flags={flags} new_len={new_len} plain={plain} corr={corr}"
        );
    }

    // Reviewer's Kind::Xz (flags = 0) and Kind::Zstd (flags = 64) expansion bombs: 20- and
    // 22-byte deltas claiming 12-180 MiB of plain text.
    // 1. Under max_memory(Some(64 KiB)): must reject with TooLarge and < 64 KiB allocated.
    // 2. Under max_output alone (no max_memory): behaves as valid-or-truncated deltas would,
    //    with allocations bounded by what the inner delta really produces (no hidden 32*L rule).
    let bomb_cases: &[(&str, u64, u64, u64, u64, u64, usize)] = &[
        #[cfg(feature = "xz")]
        ("xz-20B", 0, 1, 64, 12 << 20, 3, 32 << 20),
        #[cfg(feature = "xz")]
        ("xz-22B", 0, 1, 2600, 180 << 20, 3, 224 << 20),
        #[cfg(feature = "zstd")]
        ("zstd-22B", 64, 9, 2600, 80 << 20, 2, 96 << 20),
    ];
    for &(label, flags, kind, new_len, plain, extra, max_unbounded_alloc) in bomb_cases {
        let mut inner = vec![0x50];
        varint(&mut inner, (plain + extra) << 1);
        inner.extend_from_slice(&[0x00, 0x00, 0x03, 0x01]);
        let mut delta = vec![0x40];
        varint(&mut delta, flags);
        for v in [new_len, 1, 0, kind, plain, extra] {
            varint(&mut delta, v);
        }
        delta.extend_from_slice(&inner);

        let bounded_opts = ndelta::DecodeOptions::default()
            .max_output(usize::try_from(new_len).unwrap())
            .max_memory(Some(64 << 10))
            .threads(1);
        let before = ALLOCATED_BYTES.load(Ordering::Relaxed);
        let r = ndelta::decode_with(b"", &delta, bounded_opts);
        let used = ALLOCATED_BYTES.load(Ordering::Relaxed).wrapping_sub(before);
        assert_eq!(r, Err(ndelta::Error::TooLarge), "{label} with max_memory");
        assert!(used < 64 << 10, "{label} allocated {used} bytes under max_memory(64 KiB)");

        // Truncated inner delta under max_output alone: rejects as Truncated with < 64 KiB.
        let mut trunc = delta[..delta.len() - inner.len()].to_vec();
        trunc.push(0x50);
        let output_only = ndelta::DecodeOptions::default().max_output(usize::try_from(new_len).unwrap()).threads(1);
        let before = ALLOCATED_BYTES.load(Ordering::Relaxed);
        let r = ndelta::decode_with(b"", &trunc, output_only);
        let used = ALLOCATED_BYTES.load(Ordering::Relaxed).wrapping_sub(before);
        assert_eq!(r, Err(ndelta::Error::Truncated), "{label} truncated under max_output alone");
        assert!(used < 64 << 10, "{label} truncated allocated {used} bytes under max_output alone");

        // Full bomb under max_output alone (no max_memory): decodes the inner delta and rejects
        // as Corrupt once rebuild fails / exceeds new_len, bounded by what the inner delta produces.
        let baseline = reset_peak();
        let before = ALLOCATED_BYTES.load(Ordering::Relaxed);
        let r = ndelta::decode_with(b"", &delta, output_only);
        let used = ALLOCATED_BYTES.load(Ordering::Relaxed).wrapping_sub(before);
        let peak = peak_delta(baseline);
        assert_eq!(r, Err(ndelta::Error::Corrupt), "{label} under max_output alone");
        assert!(
            used < max_unbounded_alloc && peak < max_unbounded_alloc,
            "{label} under max_output alone: used={used} peak={peak} cap={max_unbounded_alloc}"
        );
    }
}

#[test]
fn container_empty_zstd_and_corrected_path_b_bound_heap_allocations() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    // Empty Kind::Zstd at level 21 must not allocate MatchState tables (hundreds of MiB).
    #[cfg(feature = "zstd")]
    {
        let expected = ndelta_zstd::compress_stream(b"", 21, ndelta_zstd::Libzstd::V1_5_7).unwrap();
        let body = ndelta::encode_with(b"", &[21, 1], ndelta::Options::level(1));
        let mut delta = vec![0x40, 64];
        for v in [expected.len() as u64, 1, 0, 9, 0, 2] {
            varint(&mut delta, v);
        }
        delta.extend_from_slice(&body);
        let before = ALLOCATED_BYTES.load(Ordering::Relaxed);
        let got = ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(64).threads(1)).unwrap();
        let used = ALLOCATED_BYTES.load(Ordering::Relaxed).wrapping_sub(before);
        assert_eq!(got, expected);
        assert!(used < 64 << 10, "empty zstd -21 allocated {used} bytes");
    }

    // Path B: 64 zero-plain Kind::Corrected pieces emitting empty stored deflate blocks.
    // Unbounded rebuild allocated ~33.7 MiB; bounded rebuild + fail-fast budget stops at < 2 MiB.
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
        for threads in [1, 2] {
            let before = ALLOCATED_BYTES.load(Ordering::Relaxed);
            let r = ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(2 * pieces).threads(threads));
            let used = ALLOCATED_BYTES.load(Ordering::Relaxed).wrapping_sub(before);
            assert_eq!(r, Err(ndelta::Error::Corrupt));
            assert!(
                used < 2 << 20,
                "Path B (threads={threads}) allocated {used} bytes under max_output({})",
                2 * pieces
            );
        }
    }
}

/// Release review 1 SF-1: aliased Java class constant-pool entries (`MethodHandle` -> `Methodref`
/// -> 16 KiB `Utf8`) and aliased DEX `type_list` / `class_data_item` offsets must not blow up
/// quadratically in memory during encode or decode.
#[cfg(all(feature = "jvm", feature = "corrections"))]
fn build_aliased_class_jar(prepend_extra: bool) -> Vec<u8> {
    let handles = 2000u16;
    let shift = u16::from(prepend_extra);
    let count = 5 + shift + handles;
    let mut cls = vec![0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 55];
    cls.extend_from_slice(&count.to_be_bytes());
    if prepend_extra {
        cls.push(1);
        cls.extend_from_slice(&3u16.to_be_bytes());
        cls.extend_from_slice(b"pad");
    }
    cls.push(1);
    cls.extend_from_slice(&16_000u16.to_be_bytes());
    cls.resize(cls.len() + 16_000, b'A');
    let utf = 1 + shift;
    let cidx = 2 + shift;
    let nat = 3 + shift;
    let mref = 4 + shift;
    cls.push(7);
    cls.extend_from_slice(&utf.to_be_bytes());
    cls.push(12);
    cls.extend_from_slice(&utf.to_be_bytes());
    cls.extend_from_slice(&utf.to_be_bytes());
    cls.push(10);
    cls.extend_from_slice(&cidx.to_be_bytes());
    cls.extend_from_slice(&nat.to_be_bytes());
    for _ in 0..handles {
        cls.push(15);
        cls.push(6);
        cls.extend_from_slice(&mref.to_be_bytes());
    }
    cls.extend_from_slice(&[0, 1]);
    cls.extend_from_slice(&cidx.to_be_bytes());
    cls.extend_from_slice(&[0u8; 10]);

    let data = miniz_oxide::deflate::compress_to_vec(&cls, 6);
    let name = b"Bomb.class";
    let mut out = b"PK\x03\x04".to_vec();
    out.extend_from_slice(&[20, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    out.extend_from_slice(&u32::try_from(data.len()).unwrap().to_le_bytes());
    out.extend_from_slice(&u32::try_from(cls.len()).unwrap().to_le_bytes());
    out.extend_from_slice(&u16::try_from(name.len()).unwrap().to_le_bytes());
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(name);
    out.extend_from_slice(&data);
    out
}

#[cfg(all(feature = "jvm", feature = "corrections"))]
fn build_aliased_dex(extra_string: bool) -> Vec<u8> {
    let str_count = if extra_string { 3usize } else { 2 };
    let type_count = 2usize;
    let proto_count = 3000usize;
    let class_count = 2000usize;
    let mut out = vec![0u8; 0x70];
    out[..8].copy_from_slice(b"dex\n035\0");
    let str_ids_off = out.len();
    out.resize(out.len() + str_count * 4, 0);
    let type_ids_off = out.len();
    out.resize(out.len() + type_count * 4, 0);
    let proto_ids_off = out.len();
    out.resize(out.len() + proto_count * 12, 0);
    let class_defs_off = out.len();
    out.resize(out.len() + class_count * 32, 0);

    let put32 = |buf: &mut [u8], at: usize, v: usize| {
        buf[at..at + 4].copy_from_slice(&u32::try_from(v).unwrap().to_le_bytes());
    };
    let strs: &[&[u8]] = if extra_string { &[b"AA", b"LA;", b"LB;"] } else { &[b"LA;", b"LB;"] };
    for (i, s) in strs.iter().enumerate() {
        let off = out.len();
        out.push(u8::try_from(s.len()).unwrap());
        out.extend_from_slice(s);
        out.push(0);
        put32(&mut out, str_ids_off + 4 * i, off);
    }
    let s_shift = usize::from(extra_string);
    put32(&mut out, type_ids_off, s_shift);
    put32(&mut out, type_ids_off + 4, s_shift + 1);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    let tlist_off = out.len();
    out.extend_from_slice(&2000u32.to_le_bytes());
    for k in 0..2000u16 {
        out.extend_from_slice(&(k & 1).to_le_bytes());
    }
    for i in 0..proto_count {
        let e = proto_ids_off + 12 * i;
        put32(&mut out, e, s_shift);
        put32(&mut out, e + 4, i & 1);
        put32(&mut out, e + 8, tlist_off);
    }
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    let code_off = out.len();
    out.extend_from_slice(&[0u8; 12]);
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&[0u8; 2]);
    let cdata_off = out.len();
    varint(&mut out, 0);
    varint(&mut out, 0);
    varint(&mut out, 500);
    varint(&mut out, 0);
    for m in 0..500u64 {
        varint(&mut out, u64::from(m > 0));
        varint(&mut out, 1);
        varint(&mut out, code_off as u64);
    }
    for i in 0..class_count {
        let e = class_defs_off + 32 * i;
        put32(&mut out, e, i & 1);
        put32(&mut out, e + 8, 0xffff_ffff);
        put32(&mut out, e + 16, 0xffff_ffff);
        put32(&mut out, e + 24, cdata_off);
    }
    put32(&mut out, 0x38, str_count);
    put32(&mut out, 0x3c, str_ids_off);
    put32(&mut out, 0x40, type_count);
    put32(&mut out, 0x44, type_ids_off);
    put32(&mut out, 0x48, proto_count);
    put32(&mut out, 0x4c, proto_ids_off);
    put32(&mut out, 0x60, class_count);
    put32(&mut out, 0x64, class_defs_off);
    out
}

#[cfg(all(feature = "jvm", feature = "corrections"))]
#[test]
fn jvm_remaps_bound_allocations_on_aliased_tables() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    let base_jar = build_aliased_class_jar(false);
    let new_jar = build_aliased_class_jar(true);
    let base = reset_peak();
    let delta = ndelta::encode_with(&base_jar, &new_jar, ndelta::Options::level(5).threads(1));
    let peak_jar = peak_delta(base);
    assert_eq!(ndelta::decode(&base_jar, &delta).unwrap(), new_jar);
    assert!(
        peak_jar < 32 << 20,
        "jclass::maps peaked at {peak_jar} live bytes on a {} B jar",
        base_jar.len()
    );

    let base_dex = build_aliased_dex(false);
    let new_dex = build_aliased_dex(true);
    let base = reset_peak();
    let delta = ndelta::encode_with(&base_dex, &new_dex, ndelta::Options::level(5).threads(1));
    let peak_enc = peak_delta(base);
    let base = reset_peak();
    let back = ndelta::decode(&base_dex, &delta).unwrap();
    let peak_dec = peak_delta(base);
    assert_eq!(back, new_dex);
    assert!(
        peak_enc < 32 << 20,
        "dex encode peaked at {peak_enc} live bytes on a {} B dex",
        base_dex.len()
    );
    assert!(
        peak_dec < 8 << 20,
        "dex decode peaked at {peak_dec} live bytes on a {} B dex",
        base_dex.len()
    );
}

/// Self-check (SF-1): `peak_delta` must subtract the pre-call baseline, not post-call live bytes,
/// so a retained 16 MiB allocation is caught even while still alive.
#[test]
fn peak_delta_measures_retained_allocations() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let base = reset_peak();
    let retained = std::hint::black_box(vec![1u8; 16 << 20]);
    let peak = peak_delta(base);
    assert!(peak >= 16 << 20, "peak_delta hid retained 16 MiB buffer: got {peak}");
    drop(retained);
}

/// Release review 1 SF-2: an untrusted declared uncompressed size (in `inflate_sized` or a ZIP
/// header) must not cause an upfront multi-megabyte allocation before reading any deflate bits.
#[test]
fn inflate_sized_caps_upfront_reservation_on_declared_size() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    // 64 KiB of reserved deflate block type 3 (0x06) fails on bit 0, yet declares 64 MiB.
    let bad = vec![0x06u8; 64 << 10];
    let base = reset_peak();
    let res = ndelta_deflate::inflate::inflate_sized(&bad, 64 << 20, 64 << 20);
    let peak = peak_delta(base);
    assert_eq!(res, Err(ndelta_deflate::Error::Corrupt));
    assert!(peak < 4 << 20, "inflate_sized allocated {peak} live bytes before failing on bit 0");

    // Same through the public encoder on a crafted ZIP local header declaring 64 MiB.
    let mut zip = b"PK\x03\x04".to_vec();
    zip.extend_from_slice(&[20, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    zip.extend_from_slice(&(64u32 << 10).to_le_bytes()); // compressed
    zip.extend_from_slice(&(64u32 << 20).to_le_bytes()); // declared uncompressed
    zip.extend_from_slice(&4u16.to_le_bytes()); // name len
    zip.extend_from_slice(&[0, 0]);
    zip.extend_from_slice(b"bad!");
    zip.extend_from_slice(&bad);
    let mut zip2 = zip.clone();
    zip2[zip.len() - 1] ^= 1;
    let base = reset_peak();
    let delta = ndelta::encode_with(&zip, &zip2, ndelta::Options::level(3).threads(1));
    let peak_zip = peak_delta(base);
    assert_eq!(ndelta::decode(&zip, &delta).unwrap(), zip2);
    assert!(peak_zip < 16 << 20, "zip scan allocated {peak_zip} live bytes on a 64 KiB invalid entry");
}

/// Release review 1 NIT-2: a v2 font delta whose base-glyph run totals far more than the declared
/// `glyf_len` (and `limit`) must stop inside the run loop rather than copying the entire `base`
/// `glyf` table into `out` first.
#[cfg(feature = "fonts")]
#[test]
fn font_decode_v2_checks_glyf_len_per_glyph() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);

    // Build a valid SFNT base with 1024 glyphs of 4 KiB each (~4 MiB `glyf`), long `loca`.
    let glyphs = 1024usize;
    let gsize = 4096usize;
    let glyf_len = glyphs * gsize;
    let loca_len = (glyphs + 1) * 4;
    let head_len = 54usize;
    let maxp_len = 6usize;
    // 12-byte offset table + 4 table records (64 bytes) = 76 bytes.
    let head_off = 76usize;
    let maxp_off = head_off + head_len;
    let loca_off = maxp_off + maxp_len;
    let glyf_off = loca_off + loca_len;
    let mut base = vec![0u8; glyf_off + glyf_len];
    base[..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    base[4..6].copy_from_slice(&4u16.to_be_bytes()); // 4 tables
    let mut put_rec = |idx: usize, tag: &[u8; 4], off: usize, len: usize| {
        let p = 12 + idx * 16;
        base[p..p + 4].copy_from_slice(tag);
        base[p + 8..p + 12].copy_from_slice(&u32::try_from(off).unwrap().to_be_bytes());
        base[p + 12..p + 16].copy_from_slice(&u32::try_from(len).unwrap().to_be_bytes());
    };
    put_rec(0, b"glyf", glyf_off, glyf_len);
    put_rec(1, b"head", head_off, head_len);
    put_rec(2, b"loca", loca_off, loca_len);
    put_rec(3, b"maxp", maxp_off, maxp_len);
    // head: indexToLocFormat = 1 (long loca) at offset 50.
    base[head_off + 50..head_off + 52].copy_from_slice(&1i16.to_be_bytes());
    // maxp: numGlyphs at offset 4.
    base[maxp_off + 4..maxp_off + 6].copy_from_slice(&u16::try_from(glyphs).unwrap().to_be_bytes());
    for i in 0..=glyphs {
        let off = u32::try_from(i * gsize).unwrap();
        base[loca_off + i * 4..loca_off + i * 4 + 4].copy_from_slice(&off.to_be_bytes());
    }

    // Build a reduced transformed form declaring a tiny `glyf_len = 16` with `held = 0` (all
    // 1024 glyphs come from a single base run) and `loca_len = (1024 + 1) * 4`.
    let tiny_glyf = 16usize;
    let rest_len = 80usize;
    let new_len = rest_len + loca_len + tiny_glyf;
    let mut form = Vec::new();
    varint(&mut form, new_len as u64);
    varint(&mut form, (rest_len + loca_len) as u64); // glyf_at
    varint(&mut form, tiny_glyf as u64); // glyf_len
    varint(&mut form, rest_len as u64); // loca_at
    varint(&mut form, loca_len as u64); // loca_len
    varint(&mut form, 0); // held = 0 (all glyphs copied by run)
    varint(&mut form, 1 | 2 | (2 << 2)); // long_loca | rebuilt | min_run=2
    form.resize(form.len() + rest_len, 0);
    for _ in 0..13 {
        varint(&mut form, 0); // 13 empty glyph streams
    }
    // Compute `t_base`'s exact byte length so the 0x50 raw delta encodes the right length delta.
    let mut tb_hdr = Vec::new();
    for v in [base.len(), glyf_off, glyf_len, loca_off, loca_len, 0, 1 | 2 | (2 << 2)] {
        varint(&mut tb_hdr, v as u64);
    }
    let t_base_len = tb_hdr.len() + loca_off + 13;
    let inner = ndelta::encode_with(&vec![0xffu8; t_base_len], &form, ndelta::Options::level(0).check(false));

    // Wrap as a v2 font delta: FONT_BYTE (0x80), new_len, mode=4 (V2_MODE, base_run=2),
    // glyphs=1024, count=1, run=(gap=0, zigzag_offset=0, len=1024), inner.
    let mut delta = vec![0x80];
    varint(&mut delta, new_len as u64);
    varint(&mut delta, 4);
    varint(&mut delta, glyphs as u64);
    varint(&mut delta, 1);
    varint(&mut delta, 0);
    varint(&mut delta, 0);
    varint(&mut delta, glyphs as u64);
    delta.extend_from_slice(&inner);

    assert_eq!(ndelta::decoded_len(base.len(), &delta), Ok(new_len));
    let baseline = reset_peak();
    let res = ndelta::decode_with(&base, &delta, ndelta::DecodeOptions::new().max_output(new_len));
    let peak = peak_delta(baseline);
    assert_eq!(res, Err(ndelta::Error::Corrupt));
    assert!(
        peak < 1 << 20,
        "font v2 decode allocated {peak} live bytes for a {new_len}-byte output (glyf_len={tiny_glyf})"
    );
}

// The memory contract of `DecodeOptions::max_memory` (its documentation): a decode call's peak
// heap is at most `M + T * W + E + O`, measured here by the counting allocator on the reviews'
// repros (rerev-a3, rerev-a4, rerev-a5) and on deltas the encoder writes, on 1 and 8 threads.

/// `W`: a thread's fixed state, without the context-mixing model.
const W: usize = 8 << 20;
/// `W` of a thread decoding segments with the context-mixing model (level 6).
const W_CM: usize = 64 << 20;

/// The room a decoder makes for an output of `len` bytes: 64 bytes past its end, 2 MiB more
/// from 1 MiB on.
const fn room(len: usize) -> usize {
    let r = len + 64;
    if r >= 1 << 20 { r + (2 << 20) } else { r }
}

/// What a decode's `E` and `T` are made of besides the base and the delta.
#[derive(Clone, Copy, Default)]
struct Shape {
    /// What the base's compressed streams expand to (a container layer's scan): up to three
    /// times that while their buffers grow.
    expanded: usize,
    /// Segments with archive entries: their threads besides the other segments' (`T` up to
    /// twice the threads less one).
    archive: bool,
    /// Segments with the context-mixing model.
    cm: bool,
    /// A base and a delta that declare few entries (streams, chunks, segments, pieces): their
    /// tables take at most 1 MiB, a stricter bound than the contract's for any delta.
    few: bool,
}

/// `M + T * W + E + O` for `threads` threads and output room for `out` bytes (`streamed`: a
/// stream decoder's segments in flight, two a thread and one, instead of the output, and the
/// delta read whole).
fn bound(limit: usize, threads: usize, (base, delta): (&[u8], &[u8]), shape: Shape, (out, streamed): (usize, bool)) -> usize {
    let decoding = if shape.archive { 2 * threads - 1 } else { threads };
    let fixed = if shape.cm { W_CM } else { W };
    let tables = if shape.few { 1 << 20 } else { 33 * base.len() + 64 * delta.len() };
    let found = 3 * shape.expanded + tables;
    // Streamed: the segments in flight, and a layered delta read whole (growing: up to three
    // times its length as it is moved).
    let output = if streamed { (2 * threads + 2) * room(out) + 3 * delta.len() } else { room(out) };
    limit + decoding * fixed + found + output
}

/// Decodes `delta` under `max_output(out).max_memory(Some(m))` on 1 and 8 threads, in memory and
/// streamed (with no look-ahead beyond the threads'), checking each peak against [`bound`] and
/// that every result is the same; returns it.
fn within_contract(label: &str, base: &[u8], delta: &[u8], shape: Shape, (out, m): (usize, usize)) -> Result<Vec<u8>, ndelta::Error> {
    let mut results: Vec<Result<Vec<u8>, ndelta::Error>> = Vec::new();
    for threads in [1, 8] {
        let opts = ndelta::DecodeOptions::default().max_output(out).max_memory(Some(m)).threads(threads);
        let baseline = reset_peak();
        let r = ndelta::decode_with(base, delta, opts);
        let peak = peak_delta(baseline);
        let most = bound(m, threads, (base, delta), shape, (out, false));
        eprintln!("contract {label}: threads {threads}, max_memory {m}: peak {peak}, bound {most}, {:?}", r.as_ref().map(Vec::len));
        assert!(peak <= most, "{label}: {threads} threads, max_memory {m}: peak {peak} > {most} ({:?})", r.as_ref().map(Vec::len));
        let sink = std::io::sink();
        let baseline = reset_peak();
        let streamed = ndelta::decode_stream(base, delta, sink, opts.stream_ahead(Some(0)));
        let peak = peak_delta(baseline);
        let most = bound(m, threads, (base, delta), shape, (out, true));
        eprintln!("contract {label}: streamed, threads {threads}, max_memory {m}: peak {peak}, bound {most}");
        assert!(peak <= most, "{label}: streamed, {threads} threads, max_memory {m}: peak {peak} > {most} ({streamed:?})");
        let kind = |e: &std::io::Error| e.get_ref().and_then(|e| e.downcast_ref::<ndelta::Error>()).copied();
        match (&r, streamed) {
            (Ok(data), Ok(n)) => assert_eq!(data.len() as u64, n, "{label}: streamed length"),
            (Err(e), Err(s)) => assert_eq!(Some(*e), kind(&s), "{label}: streamed error {s}"),
            (r, s) => panic!("{label}: in memory {:?}, streamed {s:?}", r.as_ref().map(Vec::len)),
        }
        results.push(r);
    }
    assert!(results[0] == results[1], "{label}: 1 thread {:?}, 8 threads {:?}", results[0].as_ref().map(Vec::len), results[1].as_ref().map(Vec::len));
    results.swap_remove(0)
}

/// A container delta (no base) whose inner level-0 delta rebuilds the pieces' plain texts and
/// extra bytes, each piece of `kind`.
#[cfg(any(feature = "zstd", feature = "xz", feature = "corrections"))]
fn pieces_delta(flags: u64, kind: u64, pieces: &[(&[u8], &[u8])], new_len: usize) -> Vec<u8> {
    let mut body = Vec::new();
    for (plain, _) in pieces {
        body.extend_from_slice(plain);
    }
    for (_, extra) in pieces {
        body.extend_from_slice(extra);
    }
    let inner = ndelta::encode_with(b"", &body, ndelta::Options::level(0).check(false));
    let mut delta = vec![0x40];
    for v in [flags, new_len as u64, pieces.len() as u64] {
        varint(&mut delta, v);
    }
    for (plain, extra) in pieces {
        for v in [0, kind, plain.len() as u64, extra.len() as u64] {
            varint(&mut delta, v);
        }
    }
    delta.extend_from_slice(&inner);
    delta
}

/// A segmented core delta (layout 2) of `new_len` bytes after a base of `base_len`, in segments
/// of 64 KiB each an archive entry: the base slice from 0 of `slice` bytes and the entry's
/// delta against it.
#[cfg(all(feature = "zstd", feature = "xz"))]
fn archive_entries(base_len: usize, entries: &[Vec<u8>], (slice, new_len): (usize, usize)) -> Vec<u8> {
    archive_entries_of(16, base_len, entries, (slice, new_len))
}

/// [`archive_entries`] in segments of `1 << log` bytes.
#[cfg(all(feature = "zstd", feature = "xz"))]
fn archive_entries_of(log: u64, base_len: usize, entries: &[Vec<u8>], (slice, new_len): (usize, usize)) -> Vec<u8> {
    let diff = i64::try_from(new_len).unwrap() - i64::try_from(base_len).unwrap();
    let zigzag = ((diff << 1) ^ (diff >> 63)).cast_unsigned();
    let mut delta = Vec::new();
    varint(&mut delta, zigzag << 4 | 2 << 2 | 0b10);
    varint(&mut delta, log);
    for entry in entries {
        let mut body = Vec::new();
        varint(&mut body, slice as u64);
        body.extend_from_slice(entry);
        // From the base's start, one segment, archive entry.
        varint(&mut delta, 0);
        varint(&mut delta, (body.len() as u64) << 2 | 2);
        varint(&mut delta, 1);
        varint(&mut delta, 2);
        delta.extend_from_slice(&body);
    }
    delta
}

/// rerev-a3 B-1, rerev-a4 B-1: xz and zstd pieces whose compressor tables (64-320 MiB) dwarf
/// their output, alone and four at a time, and xz blocks of one byte (a block's records and
/// framing for each byte of plain text): within the contract on any number of threads, the
/// tables refused before they are allocated.
#[cfg(all(feature = "zstd", feature = "xz"))]
#[test]
fn contract_holds_for_compressor_table_bombs() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let z7 = ndelta_zstd::compress_stream(b"0123456", 21, ndelta_zstd::Libzstd::V1_5_6).unwrap();
    let z1 = ndelta_zstd::compress_stream(b"a", 21, ndelta_zstd::Libzstd::V1_5_6).unwrap();
    let xz9 = |plain: &[u8]| ndelta_xz::encode(plain, ndelta_xz::Params { level: 9, extreme: false, check: ndelta_xz::checks::CRC64, block_size: 0 }).unwrap();
    for n in [1, 4] {
        // Short pieces need no tables: their frames, in a few KiB.
        for (label, flags, kind, plain, extra, frame) in
            [("zstd -21, 1 byte", 64, 9, &b"a"[..], &[21u8, 1][..], z1.clone()), ("xz -9, 1 byte", 0, 1, &b"a"[..], &[9, 4, 0][..], xz9(b"a"))]
        {
            let delta = pieces_delta(flags, kind, &vec![(plain, extra); n], frame.len() * n);
            let got = within_contract(&format!("{label} x{n}"), b"", &delta, Shape::default(), (256, 1024));
            assert_eq!(got, Ok(frame.repeat(n)), "{label} x{n}");
        }
        // Pieces whose tables do not fit: refused, then rebuilt once the limit holds them.
        for (label, flags, kind, plain, extra, frame) in
            [("zstd -21, 7 bytes", 64, 9, &b"0123456"[..], &[21u8, 1][..], z7.clone()), ("xz -9, 6 bytes", 0, 1, &b"012345"[..], &[9, 4, 0][..], xz9(b"012345"))]
        {
            let delta = pieces_delta(flags, kind, &vec![(plain, extra); n], frame.len() * n);
            assert_eq!(within_contract(&format!("{label} x{n}"), b"", &delta, Shape::default(), (256, 1024)), Err(ndelta::Error::TooLarge));
            assert_eq!(within_contract(&format!("{label} x{n}"), b"", &delta, Shape::default(), (256, 400 << 20)), Ok(frame.repeat(n)));
        }
    }
    // xz blocks of 1 byte with SHA-256 checks: 1 MiB of plain text in 1 Mi blocks.
    let plain = vec![0u8; 1 << 20];
    let params = ndelta_xz::Params { level: 0, extreme: false, check: 10, block_size: 1 };
    let stream = ndelta_xz::encode(&plain, params).unwrap();
    let delta = pieces_delta(0, 1, &[(&plain, &[0, 10, 1])], stream.len());
    for (out, m) in [(64, plain.len() + 64), (stream.len(), 4 << 20), (stream.len(), 256 << 20)] {
        let got = within_contract("xz, 1-byte blocks", b"", &delta, Shape::default(), (out, m));
        assert!(got == Ok(stream.clone()) || got == Err(ndelta::Error::TooLarge), "{out} {m}: {:?}", got.map(|g| g.len()));
    }
}

/// rerev-a4 B-2 (BOMB-B, BOMB-C), rerev-a5 B-3: segmented deltas whose archive entries each
/// rebuild an xz stream, expand an 8 MiB container body, expand a gzip base of 16 MiB, copy a 4 MiB
/// base for a zstd frame after it or for a filter: the entries' memory is taken one entry at a
/// time, within the contract on 1 and 8 threads.
#[cfg(all(feature = "zstd", feature = "xz"))]
#[test]
fn contract_holds_for_archive_entry_fan_out() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let segment = 64 << 10;
    let archive = Shape { archive: true, ..Shape::default() };
    // BOMB-B: an xz -4 stream and raw bytes in each 64 KiB entry.
    let xz4 = ndelta_xz::encode(b"hello xz level 4", ndelta_xz::Params { level: 4, extreme: false, check: ndelta_xz::checks::CRC64, block_size: 0 }).unwrap();
    let mut entry = pieces_delta(0, 1, &[(b"hello xz level 4", &[4, 4, 0])], segment);
    let tail = vec![0u8; segment - xz4.len()];
    entry = {
        // The raw tail after the stream: a container whose inner output is plain, tail, extra.
        let mut body = b"hello xz level 4".to_vec();
        body.extend_from_slice(&tail);
        body.extend_from_slice(&[4, 4, 0]);
        let inner = ndelta::encode_with(b"", &body, ndelta::Options::level(3).check(false).containers(false));
        let mut d = vec![0x40];
        for v in [0u64, segment as u64, 1, 0, 1, 16, 3] {
            varint(&mut d, v);
        }
        d.extend_from_slice(&inner);
        drop(entry);
        d
    };
    let want = [&xz4[..], &tail].concat().repeat(6);
    let delta = archive_entries(0, &vec![entry; 6], (0, 6 * segment));
    for m in [1 << 20, 9 << 20, 64 << 20] {
        let got = within_contract("xz -4 entries", b"", &delta, archive, (6 * segment, m));
        assert!(got == Ok(want.clone()) || got == Err(ndelta::Error::TooLarge), "max_memory {m}");
    }
    // BOMB-C: an 8 MiB body of zeros deflated into each entry.
    let zeros = vec![0u8; 8 << 20];
    let gz = ndelta_deflate::zlib::deflate(&zeros, ndelta_deflate::zlib::Settings::default());
    let settings = ndelta_deflate::zlib::Settings::default().to_bytes();
    let tail = vec![0u8; segment - gz.len()];
    let mut body = zeros.clone();
    body.extend_from_slice(&tail);
    body.extend_from_slice(&settings);
    let inner = ndelta::encode_with(b"", &body, ndelta::Options::level(3).check(false).containers(false));
    let mut entry = vec![0x40];
    for v in [8u64, segment as u64, 1, 0, 3, zeros.len() as u64, settings.len() as u64] {
        varint(&mut entry, v);
    }
    entry.extend_from_slice(&inner);
    let want = [&gz[..], &tail].concat().repeat(4);
    let delta = archive_entries(0, &vec![entry; 4], (0, 4 * segment));
    for m in [1 << 20, 9 << 20, 40 << 20] {
        let got = within_contract("8 MiB bodies", b"", &delta, archive, (4 * segment, m));
        assert!(got == Ok(want.clone()) || got == Err(ndelta::Error::TooLarge), "max_memory {m}");
    }
    // Entries of 1 MiB each a core delta: each entry's output is taken until it is in its place,
    // so 64 KiB hold none of them.
    let mib: Vec<u8> = (0..1u32 << 20).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    let entry = ndelta::encode_with(b"", &mib, ndelta::Options::level(0).check(false));
    let delta = archive_entries_of(20, 0, &vec![entry; 8], (0, 8 << 20));
    assert_eq!(within_contract("1 MiB entries", b"", &delta, Shape { few: true, ..archive }, (8 << 20, 64 << 10)), Err(ndelta::Error::TooLarge));
    let got = within_contract("1 MiB entries", b"", &delta, Shape { few: true, ..archive }, (8 << 20, 4 << 20));
    assert!(got == Ok(mib.repeat(8)), "{:?}", got.map(|g| g.len()));
    // rerev-a5 4c: a gzip base of 16 MiB of zeros, expanded by each entry's container scan (the
    // encoder's delta of a gzip member one byte apart, in a 64 KiB entry).
    let gzip = |plain: &[u8]| {
        let mut g = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        g.extend_from_slice(&ndelta_deflate::zlib::deflate(plain, ndelta_deflate::zlib::Settings::default()));
        g.extend_from_slice(&[0; 8]);
        g
    };
    let mut zeros = vec![0u8; 16 << 20];
    let base = gzip(&zeros);
    zeros[5000] = 7;
    let mut new = gzip(&zeros);
    drop(zeros);
    new.resize(segment, 0);
    let entry = ndelta::encode_with(&base, &new, ndelta::Options::level(3).check(false));
    assert_eq!(entry[0], 0x40, "a container delta");
    let delta = archive_entries(base.len(), &vec![entry; 8], (base.len(), 8 * segment));
    let shape = Shape { expanded: 16 << 20, ..archive };
    // Each entry's inner output holds the new member's 16 MiB of plain text: 1 MiB do not hold it.
    assert_eq!(within_contract("gzip base entries", &base, &delta, shape, (8 * segment, 1 << 20)), Err(ndelta::Error::TooLarge));
    let got = within_contract("gzip base entries", &base, &delta, shape, (8 * segment, 40 << 20));
    assert!(got == Ok(new.repeat(8)), "{:?}", got.map(|g| g.len()));
    // rerev-a5 4a, 4b: a 4 MiB base copied by each entry, for a zstd frame after it and for a
    // filter around its core delta.
    let base: Vec<u8> = (0..4u32 << 20).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    let frame = ndelta_zstd::compress_after(&base, &new, 16).unwrap();
    let after = [&[0x90u8][..], &frame].concat();
    let filtered = [&[0x20u8, 1][..], &ndelta::encode_with(&base[..], &new, ndelta::Options::level(1).check(false))].concat();
    for (label, entry) in [("zstd after the base", after), ("filtered base", filtered)] {
        let delta = archive_entries(base.len(), &vec![entry; 8], (base.len(), 8 * segment));
        // The copy (4 MiB) is taken: 1 MiB holds the entries' outputs but not it.
        for m in [64 << 10, 1 << 20] {
            assert_eq!(within_contract(label, &base, &delta, archive, (8 * segment, m)), Err(ndelta::Error::TooLarge), "{label} at {m}");
        }
        let got = within_contract(label, &base, &delta, archive, (8 * segment, 64 << 20));
        assert!(got == Ok(new.repeat(8)), "{label}: {:?}", got.map(|g| g.len()));
    }
}

/// rerev-a5 B-1, B-2, B-4: the literal coders (2-4 MiB a thread), the approximate copies'
/// tables (1.2 MiB) and the deflaters of zlib pieces (0.6 MiB) are each thread's fixed state:
/// within `T * W` on 1 and 8 threads, whatever the limit.
#[test]
fn contract_holds_for_fixed_state() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut x = 7u64;
    let noise: Vec<u8> = (0..512 << 10)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 56) as u8
        })
        .collect();
    for level in [1u8, 2, 3, 4] {
        let delta = ndelta::encode_with(b"", &noise, ndelta::Options::level(level).threads(8));
        let got = within_contract(&format!("noise, level {level}"), b"", &delta, Shape::default(), (noise.len(), 1024));
        assert!(got.as_ref() == Ok(&noise), "level {level}: {:?}", got.map(|g| g.len()));
    }
    #[cfg(feature = "corrections")]
    {
        // 16 one-byte zlib pieces at memory level 9.
        let settings = ndelta_deflate::zlib::Settings { mem_level: 9, ..ndelta_deflate::zlib::Settings::default() };
        let one = ndelta_deflate::zlib::deflate(b"a", settings);
        let extra = settings.to_bytes();
        let delta = pieces_delta(8, 3, &vec![(&b"a"[..], &extra[..]); 16], one.len() * 16);
        assert_eq!(within_contract("16 zlib pieces", b"", &delta, Shape::default(), (one.len() * 16, 1024)), Ok(one.repeat(16)));
    }
}

/// rerev-a3 SF-3, rerev-a4 SF-1, rerev-a5 B-5: bases of thousands of IDAT chunks of 2, 3 and 7
/// bytes that a container scan reads (a PNG stream at each), behind a cut-off chunk or inside
/// another: within `E`'s tables of the base, linear in it.
#[test]
fn contract_holds_for_idat_chains() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let delta = [0x40, 12, 64, 1, 0, 3, 0, 0, 0x50];
    let chunks: [&[u8]; 3] = [b"\x00\x00\x00\x02IDAT\x78\x9c\x00\x00\x00\x00", b"\x00\x00\x00\x03IDAT\x78\x9c\x12\x00\x00\x00\x00", b"\x00\x00\x00\x07IDAT\x78\x9c\x00\xff\xff\x00\x00\x00\x00\x00\x00"];
    for chunk in chunks {
        let chain = chunk.repeat(8192);
        let cut = [&b"\x01\x00\x00\x00IDAT\x78\x9c\x00\x00\x00\x00"[..], &chain].concat();
        let mut inside = (u32::try_from(chain.len() + 4).unwrap()).to_be_bytes().to_vec();
        inside.extend_from_slice(b"IDAT\x78\x9c\x07\x00");
        inside.extend_from_slice(&chain);
        inside.extend_from_slice(&[0; 4]);
        for base in [chain, cut, inside] {
            assert!(within_contract("IDAT chain", &base, &delta, Shape::default(), (64, 1024)).is_err());
        }
    }
}

/// Deltas the encoder writes, of text, an executable-like binary, gzip and zip containers, xz
/// and zstd streams, at levels 1, 3 and 6: within the contract at the least limit that decodes
/// them, at half of it (refused), and with room to spare, on 1 and 8 threads alike.
#[cfg(all(feature = "zstd", feature = "xz"))]
#[test]
fn contract_holds_for_encoded_deltas() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let text = |seed: u32, n: usize| -> Vec<u8> {
        let mut out = Vec::new();
        let mut i = seed;
        while out.len() < n {
            i = i.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            out.extend_from_slice(format!("line {} value={} name=item{}\n", out.len(), i >> 16, i % 97).as_bytes());
        }
        out.truncate(n);
        out
    };
    let gzip = |plain: &[u8]| {
        let mut g = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        g.extend_from_slice(&ndelta_deflate::zlib::deflate(plain, ndelta_deflate::zlib::Settings::default()));
        g.extend_from_slice(&[0; 8]);
        g
    };
    let (old, mut new) = (text(1, 300_000), text(1, 300_000));
    new.splice(1000..1000, text(2, 5000));
    new.truncate(300_000);
    let xz = |p: &[u8]| ndelta_xz::encode(p, ndelta_xz::Params { level: 3, extreme: false, check: ndelta_xz::checks::CRC64, block_size: 0 }).unwrap();
    let zstd = |p: &[u8]| ndelta_zstd::compress_stream(p, 19, ndelta_zstd::Libzstd::V1_5_7).unwrap();
    let pairs: [(&str, Vec<u8>, Vec<u8>, usize); 4] = [
        ("text", old.clone(), new.clone(), 0),
        ("gzip", gzip(&old), gzip(&new), old.len()),
        ("xz", xz(&old), xz(&new), old.len()),
        ("zstd", zstd(&old), zstd(&new), old.len()),
    ];
    for (name, base, target, expanded) in pairs {
        for level in [1u8, 3, 6] {
            let delta = ndelta::encode_with(&base, &target, ndelta::Options::level(level));
            let shape = Shape { expanded, cm: level == 6, ..Shape::default() };
            let fits = |m| ndelta::decode_with(&base, &delta, ndelta::DecodeOptions::default().max_memory(Some(m)).threads(1)).is_ok();
            let (mut lo, mut hi) = (0usize, 1 << 31);
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                if fits(mid) { hi = mid } else { lo = mid + 1 }
            }
            let label = format!("{name}, level {level}");
            for m in [lo, 2 * lo + (1 << 20)] {
                let got = within_contract(&label, &base, &delta, shape, (target.len(), m));
                assert!(got.as_ref() == Ok(&target), "{label} at {m}: {:?}", got.map(|g| g.len()));
            }
            if lo > 0 {
                assert_eq!(within_contract(&label, &base, &delta, shape, (target.len(), lo / 2)), Err(ndelta::Error::TooLarge), "{label}");
            }
        }
    }
}

/// A zlib piece of 16 MiB of noise that the declared length leaves no room for: its rebuild stops
/// once past what is left, not after 16 MiB more of stream; a history whose delta names eight
/// rebuilt versions of 1.5 MiB: each held with the room its decode makes (2 MiB more each), and
/// freed, not kept for reuse, once done.
#[cfg(feature = "corrections")]
#[test]
#[allow(clippy::too_many_lines)]
fn contract_holds_for_rebuilt_streams_and_versions() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut x = 11u64;
    let mut noise = |n: usize| -> Vec<u8> {
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 56) as u8
            })
            .collect()
    };
    // Noise repeating every 64 KiB: a short delta, but out of deflate's 32 KiB window.
    let plain = noise(64 << 10).repeat(256);
    let extra = ndelta_deflate::zlib::Settings::default().to_bytes();
    let mut body = plain.clone();
    body.extend_from_slice(&extra);
    let inner = ndelta::encode_with(b"", &body, ndelta::Options::level(3).check(false));
    let mut delta = vec![0x40];
    for v in [8u64, 64, 1, 0, 3, plain.len() as u64, extra.len() as u64] {
        varint(&mut delta, v);
    }
    delta.extend_from_slice(&inner);
    let few = Shape { few: true, ..Shape::default() };
    for m in [1 << 20, 24 << 20, 64 << 20] {
        let got = within_contract("zlib piece past the new data", b"", &delta, few, (64, m));
        assert!(matches!(got, Err(ndelta::Error::Corrupt | ndelta::Error::TooLarge)), "max_memory {m}: {got:?}");
    }
    // An xz piece (preset 0: a 256 KiB dictionary) and a zstd piece (level 3: a 2 MiB window) of
    // noise repeating past their windows: their compressors stop once past what is left.
    #[cfg(all(feature = "xz", feature = "zstd"))]
    for (label, flags, kind, period, extra) in [("xz piece past the new data", 0u64, 1u64, 1 << 20, &[0u8, 4, 0][..]), ("zstd piece past the new data", 64, 9, 4 << 20, &[3, 1][..])] {
        let plain = noise(period).repeat((16 << 20) / period);
        let mut body = plain.clone();
        body.extend_from_slice(extra);
        let inner = ndelta::encode_with(b"", &body, ndelta::Options::level(3).check(false));
        let mut delta = vec![0x40];
        for v in [flags, 64, 1, 0, kind, plain.len() as u64, extra.len() as u64] {
            varint(&mut delta, v);
        }
        delta.extend_from_slice(&inner);
        for m in [24 << 20, 64 << 20] {
            let got = within_contract(label, b"", &delta, few, (64, m));
            assert!(matches!(got, Err(ndelta::Error::Corrupt | ndelta::Error::TooLarge)), "{label}, max_memory {m}: {got:?}");
        }
    }
    let mut versions = vec![noise(1_500_000)];
    for k in 1..9 {
        let mut v = versions[0].clone();
        v[k * 1000..k * 1000 + 100].copy_from_slice(&noise(100));
        versions.push(v);
    }
    let mut deltas = Vec::new();
    for k in 1..9 {
        let history: Vec<ndelta::Version> = versions[..k].iter().map(|v| ndelta::Version::Data(v)).collect();
        deltas.push(ndelta::encode_with(&history[..], &versions[k], ndelta::Options::level(1).history_refs(Some(8))).unwrap());
    }
    let mut merged = versions[8].clone();
    for (k, v) in versions.iter().enumerate().skip(1) {
        merged.extend_from_slice(&v[k * 1000..k * 1000 + 100]);
    }
    let history: Vec<ndelta::Version> = std::iter::once(ndelta::Version::Data(&versions[0])).chain(deltas.iter().map(|d| ndelta::Version::Delta(d))).collect();
    let all: Vec<ndelta::Version> = versions.iter().map(|v| ndelta::Version::Data(v)).collect();
    let delta = ndelta::encode_with(&all[..], &merged, ndelta::Options::level(1).history_refs(Some(8))).unwrap();
    let fits = |m| ndelta::decode_with(&history[..], &delta, ndelta::DecodeOptions::default().max_memory(Some(m)).threads(1)).is_ok();
    let (mut lo, mut hi) = (0usize, 1 << 31);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) { hi = mid } else { lo = mid + 1 }
    }
    // The eight versions it names are held at once.
    assert!(lo >= 8 * versions[1].len(), "least max_memory {lo}");
    for threads in [1, 8] {
        for m in [lo - 1, lo, 2 * lo] {
            let opts = ndelta::DecodeOptions::default().max_memory(Some(m)).threads(threads);
            let baseline = reset_peak();
            let got = ndelta::decode_with(&history[..], &delta, opts);
            let peak = peak_delta(baseline);
            let most = m + threads * W + room(merged.len()) + (1 << 20);
            eprintln!("contract history: threads {threads}, max_memory {m}: peak {peak}, bound {most}, {:?}", got.as_ref().map(Vec::len));
            assert!(peak <= most, "history: {threads} threads, max_memory {m}: peak {peak} > {most}");
            assert!(if m < lo { got == Err(ndelta::Error::TooLarge) } else { got.as_ref() == Ok(&merged) }, "max_memory {m}: {:?}", got.map(|g| g.len()));
        }
    }
    // A version of 64 MiB done with before a step that takes as much again (a word layer's 64 MiB
    // of rewritten text): freed for it, not kept for reuse while the budget counts it as given.
    #[cfg(feature = "words")]
    {
        let small = b"hello world hello world foo bar foo bar\n".to_vec();
        let big = noise(64 << 20);
        let (d1, d2) = (ndelta::encode_with(&small[..], &big, ndelta::Options::level(0)), ndelta::encode_with(&big[..], &small, ndelta::Options::level(0)));
        drop(big);
        let n = 32 << 20;
        let diff = i64::try_from(n).unwrap() - i64::try_from(small.len()).unwrap();
        let mut words = vec![0xA0];
        varint(&mut words, ((diff << 1) ^ (diff >> 63)).cast_unsigned());
        words.extend_from_slice(&ndelta::encode(&b"\xfb \xfc \xfb \xfc \xfd \xfe \xfd \xfe\n"[..], &vec![0xc0u8; 2 * n][..]));
        let history = [ndelta::Version::Data(&small), ndelta::Version::Delta(&d1), ndelta::Version::Delta(&d2)];
        let fits = |m| ndelta::decode_with(&history[..], &words, ndelta::DecodeOptions::default().max_memory(Some(m)).threads(1)).is_ok();
        let (mut lo, mut hi) = (0usize, 1 << 31);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if fits(mid) { hi = mid } else { lo = mid + 1 }
        }
        let baseline = reset_peak();
        let got = ndelta::decode_with(&history[..], &words, ndelta::DecodeOptions::default().max_memory(Some(lo)).threads(1));
        let peak = peak_delta(baseline);
        let most = lo + W + room(n) + (1 << 20);
        eprintln!("contract history, version freed: max_memory {lo}: peak {peak}, bound {most}, {:?}", got.as_ref().map(Vec::len));
        assert!(got.as_ref().is_ok_and(|g| g.len() == n && g.iter().all(|&b| b == 0xc0)), "{:?}", got.map(|g| g.len()));
        assert!(peak <= most, "history, version freed: peak {peak} > {most}");
    }
}

/// A9 B-6: converging nested PNG IDAT heads ending at a shared non-empty tail chain (>= 64 KiB)
/// must stay linear in IDAT steps on every thread count (1, 2, 4, 8) and within the memory contract.
#[cfg(feature = "containers")]
#[test]
fn contract_holds_for_converging_idat_threads() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let n_head = 3_000usize;
    let n_tail = 8_000usize;
    let stride = 12usize;
    let tail_at = n_head * stride + 8;
    let mut base = vec![0u8; tail_at];
    for j in 0..n_head {
        let at = j * stride;
        let len = tail_at - (at + 12);
        base[at..at + 4].copy_from_slice(&u32::try_from(len).unwrap().to_be_bytes());
        base[at + 4..at + 8].copy_from_slice(b"IDAT");
        base[at + 8] = 0x78;
        base[at + 9] = 0x9c;
    }
    // Non-empty (2-byte) tail chunks so `next != NO_CHUNK` on every chunk.
    for _ in 0..n_tail {
        base.extend_from_slice(b"\x00\x00\x00\x02IDAT\x00\x00\x00\x00\x00\x00");
    }
    assert!(base.len() >= 1 << 16, "must exceed PARALLEL_SCAN");
    let delta = [0x40u8, 12, 64, 1, 0, 3, 0, 0, 0x50];
    #[cfg(ndelta_research)]
    {
        let limit = 2 * base.len() + 16;
        for threads in [1, 2, 4, 8] {
            ndelta::reset_idat_steps();
            let opts = ndelta::DecodeOptions::default().max_output(64).threads(threads);
            let r = ndelta::decode_with(&base, &delta, opts);
            let steps = ndelta::take_idat_steps();
            eprintln!("A9 B-6 converging IDAT: threads {threads}, base_len {}, steps {steps}, limit {limit}, {r:?}", base.len());
            assert!(steps <= limit, "B-6 converging IDAT: threads {threads}: steps {steps} > {limit}");
        }
    }
    let _ = within_contract("A9 B-6 converging IDAT", &base, &delta, Shape::default(), (64, 1024));
}

/// A9 B-4 & SF-2: zstd `decode_after` must not double the prefix buffer, and
/// `compress_stream_threads` must enforce `limit` on both 1 and multi-thread runs.
#[cfg(feature = "zstd")]
#[test]
fn contract_holds_for_zstd_after_prefix() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let prefix = vec![0u8; 32 << 20];
    let target = vec![0u8; 128 << 10];
    let d1 = ndelta::encode_with(b"", &prefix, ndelta::Options::level(3).check(false).containers(false));
    let frame = ndelta_zstd::compress_after(&prefix, &target, 16).unwrap();
    drop(prefix);
    let d2 = [&[0x90u8][..], &frame].concat();
    let history = [ndelta::Version::Data(b""), ndelta::Version::Delta(&d1)];
    let fits = |m| ndelta::decode_with(&history[..], &d2, ndelta::DecodeOptions::default().max_memory(Some(m)).threads(1)).is_ok();
    let (mut lo, mut hi) = (0usize, 1 << 30);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) { hi = mid } else { lo = mid + 1 }
    }
    for threads in [1, 8] {
        let opts = ndelta::DecodeOptions::default().max_memory(Some(lo)).threads(threads);
        let baseline = reset_peak();
        let got = ndelta::decode_with(&history[..], &d2, opts);
        let peak = peak_delta(baseline);
        let most = lo + threads * W + (1 << 20) + room(target.len());
        eprintln!("A9 B-4 zstd-after prefix: threads {threads}, max_memory {lo}: peak {peak}, bound {most}, {:?}", got.as_ref().map(Vec::len));
        assert!(got.as_ref() == Ok(&target), "got {:?}", got.map(|v| v.len()));
        assert!(peak <= most, "B-4 zstd-after prefix: threads {threads}: peak {peak} > {most}");
    }
    // SF-2: `compress_stream_threads` must bail out on `limit` on both 1 and 4 threads.
    let mut noise = vec![0u8; 10 << 20];
    let mut s = 0x1234_5678_9abc_def0u64;
    for b in &mut noise {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        *b = s.to_le_bytes()[0];
    }
    for threads in [1, 4] {
        assert!(
            ndelta_zstd::compress_stream_threads(&noise, 3, ndelta_zstd::Libzstd::V1_5_7, (threads, 64)).is_none(),
            "SF-2: compress_stream_threads(threads={threads}, limit=64) must return None"
        );
    }
}

/// A9 B-5: `font::rebuild` must not double `out` past 64 MiB on a valid >64 MiB TrueType font.
#[cfg(feature = "fonts")]
#[test]
fn contract_holds_for_large_font_rebuild() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let n_glyphs = 65_000usize;
    let glyf_per = 1050usize; // 65,000 * 1,050 = 68,250,000 B (~65.09 MiB)
    let mut one_glyph = vec![0u8; glyf_per];
    let instr_len = glyf_per - 16;
    one_glyph[0..2].copy_from_slice(&1i16.to_be_bytes());
    one_glyph[10..12].copy_from_slice(&0u16.to_be_bytes());
    one_glyph[12..14].copy_from_slice(&u16::try_from(instr_len).unwrap().to_be_bytes());
    one_glyph[14 + instr_len] = 0x31; // on-curve, x-same, y-same
    let glyf_len = n_glyphs * glyf_per;
    let mut loca = Vec::with_capacity((n_glyphs + 1) * 4);
    for i in 0..=n_glyphs {
        loca.extend_from_slice(&u32::try_from(i * glyf_per).unwrap().to_be_bytes());
    }
    let mut head = vec![0u8; 54];
    head[51] = 1; // long loca
    let mut font = vec![0, 1, 0, 0, 0, 3, 0, 32, 0, 1, 0, 16];
    let mut at = 12 + 16 * 3;
    for (tag, len) in [(b"glyf", glyf_len), (b"head", head.len()), (b"loca", loca.len())] {
        font.extend_from_slice(tag);
        font.extend_from_slice(&[0; 4]);
        font.extend_from_slice(&u32::try_from(at).unwrap().to_be_bytes());
        font.extend_from_slice(&u32::try_from(len).unwrap().to_be_bytes());
        at += len.next_multiple_of(4);
    }
    for _ in 0..n_glyphs {
        font.extend_from_slice(&one_glyph);
    }
    font.resize(font.len().next_multiple_of(4), 0);
    font.extend_from_slice(&head);
    font.resize(font.len().next_multiple_of(4), 0);
    font.extend_from_slice(&loca);
    font.resize(font.len().next_multiple_of(4), 0);
    let font_len = font.len();
    let delta = ndelta::encode_with(b"", &font, ndelta::Options::level(3).check(false).containers(false));
    assert_eq!(delta[0], 0x80, "expected font layer 0x80, got 0x{:02x}", delta[0]);
    drop(font);
    let fits = |m| ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(font_len).max_memory(Some(m)).threads(1)).is_ok();
    let (mut lo, mut hi) = (0usize, 1 << 30);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) { hi = mid } else { lo = mid + 1 }
    }
    let opts = ndelta::DecodeOptions::default().max_output(font_len).max_memory(Some(lo)).threads(1);
    let baseline = reset_peak();
    let got = ndelta::decode_with(b"", &delta, opts);
    let peak = peak_delta(baseline);
    let most = lo + W + (1 << 20) + room(font_len);
    eprintln!("A9 B-5 large font rebuild: threads 1, max_memory {lo}: peak {peak}, bound {most}, {:?}", got.as_ref().map(Vec::len));
    assert_eq!(got.as_ref().map(Vec::len), Ok(font_len));
    assert!(peak <= most, "B-5 large font rebuild: peak {peak} > {most}");
}

/// A9 B-2: `Kind::Corrected` single-block `tokens` vector must fail fast on impossible bit counts
/// (`new_len = 64`) and reserve its `Token` (6 B) capacity through `piece_memory` when valid.
#[cfg(all(feature = "containers", feature = "corrections"))]
#[test]
fn contract_holds_for_corrected_tokens() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let plain_len = 16usize << 20;
    let mut raw = Vec::with_capacity(plain_len + 4);
    let mut bits = 0b011u64; // BFINAL=1, BTYPE=01
    let mut have = 3u32;
    for _ in 0..plain_len {
        bits |= 0x0cu64 << have;
        have += 8;
        raw.push(bits.to_le_bytes()[0]);
        bits >>= 8;
        have -= 8;
    }
    have += 7;
    while have > 0 {
        raw.push(bits.to_le_bytes()[0]);
        bits >>= 8;
        have = have.saturating_sub(8);
    }
    let raw_len = raw.len();
    let corr = ndelta_deflate::correct::corrections(&raw, plain_len).expect("corrections");
    drop(raw);
    let mut body = vec![0u8; plain_len];
    body.extend_from_slice(&corr);
    let inner = ndelta::encode_with(b"", &body, ndelta::Options::level(3).check(false).containers(false));
    drop(body);
    // Case 1 (REVIEW.md B-2): new_len = 64, M = 20 MiB -> rejected by count / 8 > max_out before allocating tokens.
    let mut delta_small = vec![0x40u8];
    for v in [16u64, 64, 1, 0, 5, plain_len as u64, corr.len() as u64] {
        varint(&mut delta_small, v);
    }
    delta_small.extend_from_slice(&inner);
    let r = within_contract("A9 B-2 corrected tokens (new_len=64)", b"", &delta_small, Shape { few: true, ..Shape::default() }, (64, 20 << 20));
    assert_eq!(r, Err(ndelta::Error::Corrupt));
    // Case 2: valid new_len = raw_len (~16 MiB), M = 68 MiB (enough for body + rebuilds = 64 MiB,
    // not enough for 96 MiB tokens) -> rejected by piece_memory before calling correct::rebuild.
    let mut delta_valid = vec![0x40u8];
    for v in [16u64, raw_len as u64, 1, 0, 5, plain_len as u64, corr.len() as u64] {
        varint(&mut delta_valid, v);
    }
    delta_valid.extend_from_slice(&inner);
    let r = within_contract("A9 B-2 corrected tokens (valid, tight M)", b"", &delta_valid, Shape { few: true, ..Shape::default() }, (raw_len, 68 << 20));
    assert_eq!(r, Err(ndelta::Error::TooLarge));
    // Case 3: valid with enough M (168 MiB) -> decodes Ok within contract.
    let r = within_contract("A9 B-2 corrected tokens (valid, Ok)", b"", &delta_valid, Shape { few: true, ..Shape::default() }, (raw_len, 168 << 20));
    assert_eq!(r.map(|v| v.len()), Ok(raw_len));
}

/// A9 B-3: `PE_UNWIND` filter allocates tables proportional to output (~6x `|out|`) and must
/// reserve its scratch through `max_memory` before allocating.
#[test]
fn contract_holds_for_pe_unwind_tables() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let put = |data: &mut [u8], at: usize, bytes: &[u8]| data[at..at + bytes.len()].copy_from_slice(bytes);
    let header_size = 0x400usize;
    let n_records = 1_400_000usize;
    let pdata_start = header_size + 0x100;
    let pdata_len = n_records * 12;
    let total_len = pdata_start + pdata_len;
    let mut pe = vec![0u8; total_len];
    put(&mut pe, 0, b"MZ");
    pe[0x3c] = 0x40;
    put(&mut pe, 0x40, b"PE\0\0");
    put(&mut pe, 0x44, &0x8664u16.to_le_bytes());
    pe[0x46] = 1;
    pe[0x54] = 0xf0;
    let opt = 0x58;
    put(&mut pe, opt, &0x20bu16.to_le_bytes());
    pe[opt + 108] = 16;
    // Exception directory (#3) -> pdata.
    put(&mut pe, opt + 112 + 8 * 3, &u32::try_from(pdata_start).unwrap().to_le_bytes());
    put(&mut pe, opt + 116 + 8 * 3, &u32::try_from(pdata_len).unwrap().to_le_bytes());
    // One non-code section covering [0x400 .. total_len].
    let sec_size = u32::try_from(total_len - header_size).unwrap();
    let header_u32 = u32::try_from(header_size).unwrap();
    let sec = opt + 0xf0;
    for (k, v) in [sec_size, header_u32, sec_size, header_u32].iter().enumerate() {
        put(&mut pe, sec + 8 + 4 * k, &v.to_le_bytes());
    }
    // Distinct unwind_info RVAs pointing into the section so every record is kept.
    for i in 0..n_records {
        let e = pdata_start + 12 * i;
        let begin = u32::try_from(0x1000 + i * 4).unwrap();
        let rva = u32::try_from(header_size + (i * 4) % (total_len - header_size - 16)).unwrap();
        put(&mut pe, e, &begin.to_le_bytes());
        put(&mut pe, e + 4, &(begin + 4).to_le_bytes());
        put(&mut pe, e + 8, &rva.to_le_bytes());
    }
    // Filtered image delta with 0x20, 13 (PE_UNWIND).
    let inner = ndelta::encode_with(b"", &pe, ndelta::Options::level(3).check(false).containers(false));
    drop(pe);
    let mut delta = vec![0x20u8, 13];
    delta.extend_from_slice(&inner);
    let r = within_contract("A9 B-3 PE_UNWIND", b"", &delta, Shape { few: true, ..Shape::default() }, (total_len, 1024));
    assert_eq!(r, Err(ndelta::Error::TooLarge));
    // The least limit it decodes with (one thread), and the bound there on 1 and 8 threads.
    let fits = |m| ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(total_len).max_memory(Some(m)).threads(1)).is_ok();
    let (mut lo, mut hi) = (0usize, 1 << 30);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) { hi = mid } else { lo = mid + 1 }
    }
    let r = within_contract("A9 B-3 PE_UNWIND (least)", b"", &delta, Shape { few: true, ..Shape::default() }, (total_len, lo));
    assert_eq!(r.map(|v| v.len()), Ok(total_len));
}

/// A gzip member of `n` zero bytes (one fixed-Huffman block: a literal, then copies of 258),
/// built in O(n / 258); its CRC is not checked by the container scan.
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
    // Literal 0 (0x0c reversed), then length 258 (symbol 285) at distance 1, then literals.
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
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&u32::try_from(n).unwrap().to_le_bytes());
    out
}

/// A container delta of no streams (`flags`) rebuilding `new_len` bytes: it scans the base.
fn scan_only(flags: u64, new_len: u64) -> Vec<u8> {
    let mut d = vec![0x40u8];
    for v in [flags, new_len, 1, 0, 3, 0, 0] {
        varint(&mut d, v);
    }
    d.push(0x50);
    d
}

/// Peak of `decode_with` against `history` on `threads`, checked against `M + T * W + 1 MiB +
/// room(out)` (an empty caller base: no `E` but tables).
fn history_peak(label: &str, history: &[ndelta::Version<'_>], delta: &[u8], (out, m): (usize, usize), threads: usize) -> Result<Vec<u8>, ndelta::Error> {
    let opts = ndelta::DecodeOptions::default().max_output(out).max_memory(Some(m)).threads(threads);
    let baseline = reset_peak();
    let r = ndelta::decode_with(history, delta, opts);
    let peak = peak_delta(baseline);
    let most = m + threads * W + (1 << 20) + room(out);
    eprintln!("A9 B-1 {label}: threads {threads}, max_memory {m}: peak {peak}, bound {most}, {:?}", r.as_ref().map(Vec::len));
    assert!(peak <= most, "B-1 {label}: threads {threads}: peak {peak} > {most} ({:?})", r.as_ref().map(Vec::len));
    r
}

/// A9 B-1: base streams a container expands from a base another layer made (a history's
/// version, base64's) are taken from the budget; a stream the scan gives up on in a caller's
/// base counts in `E` up to the scan's limit for one, scanned one at a time under a limit.
#[cfg(feature = "containers")]
#[test]
fn contract_holds_for_base_stream_inflation() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // B-1a: a 64 MiB gzip member in the history's version 1, the caller's base empty.
    let gz = zero_gzip(64 << 20);
    let d1 = ndelta::encode_with(b"", &gz, ndelta::Options::level(0).check(false));
    let history = [ndelta::Version::Data(b""), ndelta::Version::Delta(&d1)];
    for threads in [1, 8] {
        let r = history_peak("history->container", &history, &scan_only(8, 64), (gz.len(), 1 << 20), threads);
        assert_eq!(r, Err(ndelta::Error::TooLarge));
    }
    // With `Scan::big` (a stream may hold 4 GiB): 300 MiB.
    #[cfg(target_pointer_width = "64")]
    {
        let gz = zero_gzip(300 << 20);
        let d1 = ndelta::encode_with(b"", &gz, ndelta::Options::level(0).check(false));
        let history = [ndelta::Version::Data(b""), ndelta::Version::Delta(&d1)];
        let r = history_peak("history->container (big)", &history, &scan_only(136, 64), (gz.len(), 4 << 20), 1);
        assert_eq!(r, Err(ndelta::Error::TooLarge));
    }
    // A container delta the encoder writes against a version holding a 4 MiB gzip member,
    // decoded at the least limit it decodes with: within the bound there.
    {
        let text = |seed: u32, n: usize| -> Vec<u8> {
            let (mut out, mut i) = (Vec::new(), seed);
            while out.len() < n {
                i = i.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                out.extend_from_slice(format!("line {} value={} name=item{}\n", out.len(), i >> 16, i % 97).as_bytes());
            }
            out.truncate(n);
            out
        };
        let gzip = |plain: &[u8]| {
            let mut g = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
            g.extend_from_slice(&ndelta_deflate::zlib::deflate(plain, ndelta_deflate::zlib::Settings::default()));
            g.extend_from_slice(&[0; 8]);
            g
        };
        let (old, mut new) = (text(1, 4 << 20), text(1, 4 << 20));
        new.splice(1000..1000, text(2, 5000));
        let (v1, v2) = (gzip(&old), gzip(&new));
        let d1 = ndelta::encode_with(b"", &v1, ndelta::Options::level(0).check(false));
        let d2 = ndelta::encode_with(&v1, &v2, ndelta::Options::level(3).check(false));
        assert_eq!(d2[0], 0x40, "a container delta");
        let history = [ndelta::Version::Data(b""), ndelta::Version::Delta(&d1)];
        let fits = |m| ndelta::decode_with(&history[..], &d2, ndelta::DecodeOptions::default().max_output(v2.len()).max_memory(Some(m)).threads(1)).is_ok();
        let (mut lo, mut hi) = (0usize, 1 << 30);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if fits(mid) { hi = mid } else { lo = mid + 1 }
        }
        for threads in [1, 8] {
            let r = history_peak("history->container (least)", &history, &d2, (v2.len(), lo), threads);
            assert!(r.as_ref() == Ok(&v2), "{:?}", r.map(|v| v.len()));
        }
    }
    // B-1a: base64 -> container, the member in base64 text (no stream in the caller's base).
    #[cfg(feature = "base64")]
    {
        const TAB: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut b64 = Vec::with_capacity(gz.len().div_ceil(3) * 4);
        for chunk in gz.chunks(3) {
            let v = u32::from(chunk[0]) << 16 | u32::from(*chunk.get(1).unwrap_or(&0)) << 8 | u32::from(*chunk.get(2).unwrap_or(&0));
            b64.extend([18, 12, 6, 0].map(|s| TAB[(v >> s & 63) as usize]));
            if chunk.len() < 3 {
                let n = b64.len();
                b64[n - (3 - chunk.len())..].fill(b'=');
            }
        }
        let mut delta = vec![0x70u8];
        for v in [256u64, 1, 0, 192, 0, 0] {
            varint(&mut delta, v);
        }
        delta.extend_from_slice(&scan_only(8, 192));
        let r = within_contract("A9 B-1a base64->container", &b64, &delta, Shape::default(), (256, 2 << 20));
        assert_eq!(r, Err(ndelta::Error::TooLarge));
    }
    // B-1b: a member past the scan's limit (256 MiB + 1 B) in the caller's base, once and four
    // times: E counts it to the limit; under a limit the scan runs on one thread.
    #[cfg(target_pointer_width = "64")]
    {
        let gz = zero_gzip((256 << 20) + 1);
        let shape = Shape { expanded: 256 << 20, ..Shape::default() };
        let _ = within_contract("A9 B-1b rejected x1", &gz, &scan_only(8, 64), shape, (64, 1024));
        let _ = within_contract("A9 B-1b rejected x4", &gz.repeat(4), &scan_only(8, 64), shape, (64, 1024));
    }
}

/// A10 E-4: a base64 run declared as one-character lines with CRLF separators writes three times
/// its characters; it is checked against the declared length before it is written, so the output
/// stays in the room reserved for it (no copy of the run's text besides).
#[cfg(feature = "base64")]
#[test]
fn contract_holds_for_base64_run_layout() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let plain = vec![0u8; 6 << 20];
    let chars = plain.len() / 3 * 4;
    let inner = ndelta::encode_with(b"", &plain, ndelta::Options::level(3).check(false).containers(false));
    // new_len, one run: gap 0, the plain bytes, lines of 1 character, CRLF (code 2), unpadded.
    let mut delta = vec![0x70u8];
    for v in [chars as u64, 1, 0, plain.len() as u64, 1, 2 << 1] {
        varint(&mut delta, v);
    }
    delta.extend_from_slice(&inner);
    let r = within_contract("A10 E-4 base64 CRLF lines of 1", b"", &delta, Shape::default(), (chars, 9 << 20));
    assert_eq!(r, Err(ndelta::Error::Corrupt));
}

/// A10 E-5: base64 runs of a base a history's version made (no `E`): a run of 16-character
/// lines takes no table of its lines, and its text, plain bytes and the text written again are
/// within the layer's hold of twice the base.
#[cfg(feature = "base64")]
#[test]
fn contract_holds_for_base64_runs_of_a_made_base() {
    const TAB: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // 6 MiB less a little of plain bytes as 16-character lines.
    let plain: Vec<u8> = (0..(6 << 20) - 3000).map(|k: usize| u8::try_from(k * 7 % 251).unwrap()).collect();
    let mut chars = Vec::with_capacity(plain.len() / 3 * 4);
    for g in plain.chunks(3) {
        let v = u32::from(g[0]) << 16 | u32::from(g[1]) << 8 | u32::from(g[2]);
        chars.extend([18, 12, 6, 0].map(|s| TAB[(v >> s & 63) as usize]));
    }
    let mut v1 = b"x\n".to_vec();
    for line in chars.chunks(16) {
        v1.extend_from_slice(line);
        v1.push(b'\n');
    }
    let d1 = ndelta::encode_with(b"", &v1, ndelta::Options::level(1).check(false).containers(false));
    let history = [ndelta::Version::Data(b""), ndelta::Version::Delta(&d1)];
    // The inner delta (its length relative to the expanded base: "x\n", the plain bytes, "\n")
    // rebuilds one byte, too few for the run declared: corrupt once the base is expanded.
    let inner = ndelta::encode_with(&vec![0; plain.len() + 3], b"y", ndelta::Options::level(0).check(false));
    let mut delta = vec![0x70u8];
    for v in [400u64, 1, 0, 192, 0, 0] {
        varint(&mut delta, v);
    }
    delta.extend_from_slice(&inner);
    // `max_output` lets the version through; the output is 400 bytes at most (its room in the
    // bound). The least limit it gets past the layer's hold with (one thread), and the bound there.
    let opts = |m, threads| ndelta::DecodeOptions::default().max_output(v1.len()).max_memory(Some(m)).threads(threads);
    let fits = |m| ndelta::decode_with(&history[..], &delta, opts(m, 1)) != Err(ndelta::Error::TooLarge);
    let (mut lo, mut hi) = (0usize, 1 << 30);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) { hi = mid } else { lo = mid + 1 }
    }
    for threads in [1, 8] {
        let baseline = reset_peak();
        let r = ndelta::decode_with(&history[..], &delta, opts(lo, threads));
        let peak = peak_delta(baseline);
        let most = lo + threads * W + (1 << 20) + room(400);
        eprintln!("A10 E-5 base64 runs (made base, version {} B): threads {threads}, max_memory {lo}: peak {peak}, bound {most}, {r:?}", v1.len());
        assert!(peak <= most, "E-5: threads {threads}: peak {peak} > {most}");
        assert_eq!(r, Err(ndelta::Error::Corrupt));
    }
}

/// A TrueType font of `glyphs` (each padded to 4 bytes): tables `head` (long `loca`), `loca` and
/// `glyf`, `glyf` last in the file.
#[cfg(feature = "fonts")]
fn font_of(glyphs: &[&[u8]]) -> Vec<u8> {
    let mut glyf = Vec::new();
    let mut loca = Vec::new();
    for g in glyphs {
        loca.extend_from_slice(&u32::try_from(glyf.len()).unwrap().to_be_bytes());
        glyf.extend_from_slice(g);
        glyf.resize(glyf.len().next_multiple_of(4), 0);
    }
    loca.extend_from_slice(&u32::try_from(glyf.len()).unwrap().to_be_bytes());
    let mut head = vec![0u8; 54];
    head[51] = 1;
    let (head_at, loca_at) = (60, 116);
    let glyf_at = loca_at + loca.len().next_multiple_of(4);
    let mut font = vec![0, 1, 0, 0, 0, 3, 0, 32, 0, 1, 0, 16];
    for (tag, at, len) in [(b"glyf", glyf_at, glyf.len()), (b"head", head_at, head.len()), (b"loca", loca_at, loca.len())] {
        font.extend_from_slice(tag);
        font.extend_from_slice(&[0; 4]);
        font.extend_from_slice(&u32::try_from(at).unwrap().to_be_bytes());
        font.extend_from_slice(&u32::try_from(len).unwrap().to_be_bytes());
    }
    font.extend_from_slice(&head);
    font.resize(loca_at, 0);
    font.extend_from_slice(&loca);
    font.resize(glyf_at, 0);
    font.extend_from_slice(&glyf);
    font
}

/// A simple glyph of 65,535 points all at the origin, its flags folded (526 bytes): the most
/// points a glyph's bytes can give.
#[cfg(feature = "fonts")]
fn degenerate_glyph() -> Vec<u8> {
    let mut g = vec![0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xfe, 0, 0];
    for _ in 0..255 {
        g.extend_from_slice(&[0x39, 255]);
    }
    g.extend_from_slice(&[0x39, 254]);
    g
}

/// A10 E-2: transforming a base font is charged by its points (two bytes of streams each), not
/// its bytes: 100 glyphs of 65,535 points in 53 KB, refused at 2 MiB, and within the contract at
/// the least limit that transforms them.
#[cfg(feature = "fonts")]
#[test]
fn contract_holds_for_font_transform_by_points() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let g = degenerate_glyph();
    let base = font_of(&vec![&g[..]; 100]);
    // A font delta (version 1, repeat threshold 3) whose inner delta is 1 TiB shorter than the
    // transformed base: corrupt once the base is transformed.
    let mut delta = vec![0x80u8];
    for v in [4096u64, 3, ((1u64 << 41) - 1) << 4 | 0b10] {
        varint(&mut delta, v);
    }
    let r = within_contract("A10 E-2 font transform (2 MiB)", &base, &delta, Shape::default(), (4096, 2 << 20));
    assert_eq!(r, Err(ndelta::Error::TooLarge));
    let fits = |m| ndelta::decode_with(&base, &delta, ndelta::DecodeOptions::default().max_output(4096).max_memory(Some(m)).threads(1)) != Err(ndelta::Error::TooLarge);
    let (mut lo, mut hi) = (0usize, 1 << 30);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) { hi = mid } else { lo = mid + 1 }
    }
    let r = within_contract("A10 E-2 font transform (least)", &base, &delta, Shape::default(), (4096, lo));
    assert_eq!(r, Err(ndelta::Error::Corrupt));
}

/// A10 E-7: a valid font whose last table is `glyf` and whose last glyph has 65,535 points at
/// the origin (flags folded 128 to 1): its glyphs are rebuilt into the font's exact room, the
/// flags folded before they are written.
#[cfg(feature = "fonts")]
#[test]
fn contract_holds_for_font_glyphs_in_their_room() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut long = vec![0u8; 1049];
    long[1] = 1;
    long[12..14].copy_from_slice(&1034u16.to_be_bytes());
    long[1048] = 0x31;
    let last = degenerate_glyph();
    let mut glyphs = vec![&long[..]; 16_000];
    glyphs.push(&last);
    let font = font_of(&glyphs);
    let delta = ndelta::encode_with(b"", &font, ndelta::Options::level(3).check(false).containers(false));
    assert_eq!(delta[0], 0x80, "expected font layer 0x80, got 0x{:02x}", delta[0]);
    let fits = |m| ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(font.len()).max_memory(Some(m)).threads(1)).is_ok();
    let (mut lo, mut hi) = (0usize, 1 << 30);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) { hi = mid } else { lo = mid + 1 }
    }
    let r = within_contract("A10 E-7 font glyphs (least)", b"", &delta, Shape { few: true, ..Shape::default() }, (font.len(), lo));
    assert!(r.as_ref() == Ok(&font), "{:?}", r.map(|v| v.len()));
}

/// A10 E-8: an xz piece in blocks of 8 MiB of incompressible bytes whose second block takes the
/// stream past the room the new data leaves it: given up on before it is appended.
#[cfg(feature = "xz")]
#[test]
fn contract_holds_for_xz_blocks_past_the_room() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut x = 0x9e37_79b9_7f4a_7c15_u64;
    let noise: Vec<u8> = (0..16 << 20)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[0]
        })
        .collect();
    // Preset 0, CRC32, blocks of 8 MiB (XzParams: preset, check, block size).
    let mut these = vec![0u8, 1];
    varint(&mut these, 8 << 20);
    let delta = pieces_delta(0, 1, &[(&noise, &these)], (8 << 20) + 4096);
    let few = Shape { few: true, ..Shape::default() };
    let fits = |m| ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output((8 << 20) + 4096).max_memory(Some(m)).threads(1)) != Err(ndelta::Error::TooLarge);
    let (mut lo, mut hi) = (0usize, 1 << 30);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) { hi = mid } else { lo = mid + 1 }
    }
    let r = within_contract("A10 E-8 xz blocks past the room (least)", b"", &delta, few, ((8 << 20) + 4096, lo));
    assert_eq!(r, Err(ndelta::Error::Corrupt));
}

/// A10 E-11: an xz stream of 2^20 + 16 blocks of one byte in a history's version, scanned by a
/// container (a made base: no `E`): its index is checked without a table of its blocks.
#[cfg(feature = "xz")]
#[test]
fn contract_holds_for_xz_index_of_a_made_base() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let zeros = vec![0u8; (1 << 20) + 16];
    let v1 = ndelta_xz::encode(&zeros, ndelta_xz::Params { level: 0, extreme: false, check: ndelta_xz::checks::NONE, block_size: 1 }).unwrap();
    let d1 = ndelta::encode_with(b"", &v1, ndelta::Options::level(1).check(false).containers(false));
    let history = [ndelta::Version::Data(b""), ndelta::Version::Delta(&d1)];
    let delta = scan_only(1 | 8, 64);
    let opts = |m, threads| ndelta::DecodeOptions::default().max_output(v1.len()).max_memory(Some(m)).threads(threads);
    let fits = |m| ndelta::decode_with(&history[..], &delta, opts(m, 1)) != Err(ndelta::Error::TooLarge);
    let (mut lo, mut hi) = (0usize, 1 << 30);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) { hi = mid } else { lo = mid + 1 }
    }
    for threads in [1, 8] {
        let baseline = reset_peak();
        let r = ndelta::decode_with(&history[..], &delta, opts(lo, threads));
        let peak = peak_delta(baseline);
        let most = lo + threads * W + (1 << 20) + room(64);
        eprintln!("A10 E-11 xz index (made base, version {} B): threads {threads}, max_memory {lo}: peak {peak}, bound {most}, {:?}", v1.len(), r.as_ref().map(Vec::len));
        assert!(peak <= most, "E-11: threads {threads}: peak {peak} > {most}");
    }
}

/// The segment length of a segmented core delta `inner` (its header's log).
fn segment_of(inner: &[u8]) -> usize {
    let mut pos = 0;
    let mut read = || {
        let (mut v, mut shift) = (0u64, 0);
        loop {
            let b = inner[pos];
            pos += 1;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return v;
            }
            shift += 7;
        }
    };
    let head = read();
    assert_eq!(head & 0b1111, 2 << 2 | 0b10, "a segmented core delta");
    1 << read()
}

/// Decodes `delta` streamed against a base it may filter in place (`decode_stream_mut`, as the
/// command-line tool decodes) under `max_memory(Some(m))` on 1 and 8 threads (no look-ahead
/// beyond the threads'), checking each peak against a stream decoder's bound with its segments counted
/// one by one: `M + T * W + E`, the output's room (a filter undone at the end holds it all), the
/// segments decoding and decoded ahead (two a thread and one, and the threads' look-ahead: three
/// a thread and two) and the delta read whole.
fn streamed_within(label: &str, base: &[u8], delta: &[u8], (out, segment, m): (usize, usize, usize)) -> Vec<u64> {
    let mut written = Vec::new();
    for threads in [1, 8] {
        let opts = ndelta::DecodeOptions::default().max_output(out).max_memory(Some(m)).threads(threads).stream_ahead(Some(0));
        let mut base = base.to_vec();
        let baseline = reset_peak();
        let r = ndelta::decode_stream_mut(&mut base, delta, std::io::sink(), opts);
        let peak = peak_delta(baseline);
        let most = m + threads * W + 33 * base.len() + 64 * delta.len() + room(out) + (3 * threads + 2) * room(segment) + 3 * delta.len();
        eprintln!("{label}: streamed, threads {threads}, max_memory {m}, segments of {segment}, delta {}: peak {peak}, bound {most}, {r:?}", delta.len());
        assert!(peak <= most, "{label}: streamed, {threads} threads: peak {peak} > {most}");
        written.push(r.unwrap());
    }
    written
}

/// `len` bytes of a 64 KiB block repeated (a delta of it is a few KiB).
fn pattern(len: usize) -> Vec<u8> {
    let block: Vec<u8> = (0..1usize << 16).map(|k| u8::try_from(((k / 7) ^ (k / 1009)) % 251).unwrap()).collect();
    block.iter().copied().cycle().take(len).collect()
}

/// A10 E-6: a stream decoder undoing a filter at the end (ARM64: rewritten throughout) gathers
/// the segments into the room it reserved for all, which no longer goes into the segment pool.
#[test]
fn contract_holds_for_stream_undo_at_the_end() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let new = pattern(64 << 20);
    let inner = ndelta::encode_with(b"", &new, ndelta::Options::level(1).check(false).containers(false));
    let segment = segment_of(&inner);
    let mut delta = vec![0x20u8, 1];
    delta.extend_from_slice(&inner);
    let written = streamed_within("A10 E-6 stream undo at the end", b"", &delta, (new.len(), segment, 1 << 20));
    assert!(written.iter().all(|&n| n == new.len() as u64));
}

/// A10 U-2: a stream decoder reading an ELF image's section headers from its last segment (a
/// filter undone in pieces) holds the segments before as they are decoded; with a limit, past
/// those decoded ahead the filter is undone at the end, the data in one buffer.
#[test]
fn contract_holds_for_stream_headers_at_the_end() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut new = pattern(64 << 20);
    let shoff = new.len() - 4 * 0x40;
    new[..0x40].fill(0);
    new[..6].copy_from_slice(b"\x7fELF\x02\x01");
    new[0x28..0x30].copy_from_slice(&(shoff as u64).to_le_bytes());
    new[0x3a..0x40].copy_from_slice(&[0x40, 0, 4, 0, 3, 0]);
    new[shoff..].fill(0);
    let inner = ndelta::encode_with(b"", &new, ndelta::Options::level(1).check(false).containers(false));
    let segment = segment_of(&inner);
    // ELF_RELA (6): the RELA tables the section headers name (none here).
    let mut delta = vec![0x20u8, 6];
    delta.extend_from_slice(&inner);
    let written = streamed_within("A10 U-2 stream headers at the end", b"", &delta, (new.len(), segment, 1 << 20));
    assert!(written.iter().all(|&n| n == new.len() as u64));
}

/// A little-endian ELF64 file whose `.eh_frame` is `frames` and whose `.gcc_except_table` is
/// `except` (with `.shstrtab`), as the call-site filter finds them.
fn elf_of(frames: &[u8], except: &[u8]) -> Vec<u8> {
    let mut d = vec![0u8; 0x40];
    d[..6].copy_from_slice(b"\x7fELF\x02\x01");
    let (f, e) = (d.len(), d.len() + frames.len());
    d.extend_from_slice(frames);
    d.extend_from_slice(except);
    let names = d.len();
    d.extend_from_slice(b"\0.eh_frame\0.gcc_except_table\0.shstrtab\0");
    let shoff = d.len();
    d[0x28..0x30].copy_from_slice(&(shoff as u64).to_le_bytes());
    d[0x3a..0x40].copy_from_slice(&[0x40, 0, 4, 0, 3, 0]);
    d.extend_from_slice(&[0u8; 0x40]);
    for (name, start, end, kind) in [(1u32, f, e, 1u32), (11, e, names, 1), (30, names, shoff, 3)] {
        let mut header = [0u8; 0x40];
        header[..8].copy_from_slice(&[name.to_le_bytes(), kind.to_le_bytes()].concat());
        let fields = [0x40_0000 + start as u64, start as u64, (end - start) as u64];
        header[0x10..0x28].copy_from_slice(&fields.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<u8>>());
        d.extend_from_slice(&header);
    }
    d
}

/// A10 E-15: the call-site layer's tables of an ELF image whose `.eh_frame` is 2^21 + 1 CIEs of
/// 19 bytes (16 bytes of table each, growing): within what it takes, three bytes a byte.
#[test]
fn contract_holds_for_call_site_cies() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // Version 1, "zLR", alignments, return register, LSDA and code pointers 32-bit PC-relative.
    let cie = [15u8, 0, 0, 0, 0, 0, 0, 0, 1, b'z', b'L', b'R', 0, 1, 0x78, 16, 2, 0x1b, 0x1b];
    let elf = elf_of(&cie.repeat((1 << 21) + 1), &[0; 4]);
    let rows = ndelta::encode_with(b"", b"x", ndelta::Options::level(0).check(false));
    let mut delta = vec![0x20u8, 14];
    varint(&mut delta, rows.len() as u64);
    delta.extend_from_slice(&rows);
    delta.extend_from_slice(&ndelta::encode_with(b"", &elf, ndelta::Options::level(3).check(false).containers(false)));
    let few = Shape { few: true, ..Shape::default() };
    let fits = |m| ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(elf.len()).max_memory(Some(m)).threads(1)) != Err(ndelta::Error::TooLarge);
    let (mut lo, mut hi) = (0usize, 1 << 30);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) { hi = mid } else { lo = mid + 1 }
    }
    let r = within_contract("A10 E-15 call-site CIEs (least)", b"", &delta, few, (elf.len(), lo));
    assert_eq!(r, Err(ndelta::Error::Corrupt));
}

/// A10 E-10: a container's stream following a base stream of a history's version (a made base:
/// no `E`), a gzip member of 4 KiB of plain text after 2^21 + 100,000 empty stored blocks (a
/// token each): its packed tokens and match table are charged by the stream's length, not only
/// its plain text.
#[cfg(feature = "corrections")]
#[test]
fn contract_holds_for_followed_stream_tables() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let tail = zero_gzip(4096);
    let mut v1 = tail[..10].to_vec();
    for _ in 0..(1 << 21) + 100_000 {
        v1.extend_from_slice(&[0, 0, 0, 0xff, 0xff]);
    }
    v1.extend_from_slice(&tail[10..]);
    let d1 = ndelta::encode_with(b"", &v1, ndelta::Options::level(1).check(false).containers(false));
    let history = [ndelta::Version::Data(b""), ndelta::Version::Delta(&d1)];
    // One followed piece (kind 7) of 512 bytes, its bytes the base stream's index and 16 bytes
    // of corrections that rebuild nothing: corrupt once the base stream's tables are made.
    let mut body = vec![0u8; 512];
    body.extend_from_slice(&[0, 1]);
    body.extend_from_slice(&[0x55; 15]);
    let inner = ndelta::encode_with(&vec![0xaa; v1.len() + 4096], &body, ndelta::Options::level(1).check(false).containers(false));
    let mut delta = vec![0x40u8];
    for v in [32u64, 1024, 1, 0, 7, 512, 17] {
        varint(&mut delta, v);
    }
    delta.extend_from_slice(&inner);
    let opts = |m, threads| ndelta::DecodeOptions::default().max_output(v1.len()).max_memory(Some(m)).threads(threads);
    let fits = |m| ndelta::decode_with(&history[..], &delta, opts(m, 1)) != Err(ndelta::Error::TooLarge);
    let (mut lo, mut hi) = (0usize, 1 << 30);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) { hi = mid } else { lo = mid + 1 }
    }
    for threads in [1, 8] {
        let baseline = reset_peak();
        let r = ndelta::decode_with(&history[..], &delta, opts(lo, threads));
        let peak = peak_delta(baseline);
        let most = lo + threads * W + (1 << 20) + room(1024);
        eprintln!("A10 E-10 followed stream tables (made base, version {} B): threads {threads}, max_memory {lo}: peak {peak}, bound {most}, {:?}", v1.len(), r.as_ref().map(Vec::len));
        assert!(peak <= most, "E-10: threads {threads}: peak {peak} > {most}");
        assert_eq!(r, Err(ndelta::Error::Corrupt));
    }
}

/// A PE32+ image of `n_records` exception records (12 bytes each) naming distinct unwind data
/// in one section after the headers, as `contract_holds_for_pe_unwind_tables` builds it.
#[cfg(feature = "xz")]
fn pe_with_pdata(n_records: usize) -> Vec<u8> {
    let put = |data: &mut [u8], at: usize, bytes: &[u8]| data[at..at + bytes.len()].copy_from_slice(bytes);
    let header_size = 0x400usize;
    let pdata_start = header_size + 0x100;
    let total_len = pdata_start + n_records * 12;
    let mut pe = vec![0u8; total_len];
    put(&mut pe, 0, b"MZ");
    pe[0x3c] = 0x40;
    put(&mut pe, 0x40, b"PE\0\0");
    put(&mut pe, 0x44, &0x8664u16.to_le_bytes());
    pe[0x46] = 1;
    pe[0x54] = 0xf0;
    let opt = 0x58;
    put(&mut pe, opt, &0x20bu16.to_le_bytes());
    pe[opt + 108] = 16;
    put(&mut pe, opt + 112 + 8 * 3, &u32::try_from(pdata_start).unwrap().to_le_bytes());
    put(&mut pe, opt + 116 + 8 * 3, &u32::try_from(n_records * 12).unwrap().to_le_bytes());
    let sec_size = u32::try_from(total_len - header_size).unwrap();
    let header_u32 = u32::try_from(header_size).unwrap();
    let sec = opt + 0xf0;
    for (k, v) in [sec_size, header_u32, sec_size, header_u32].iter().enumerate() {
        put(&mut pe, sec + 8 + 4 * k, &v.to_le_bytes());
    }
    for i in 0..n_records {
        let e = pdata_start + 12 * i;
        let begin = u32::try_from(0x1000 + i * 4).unwrap();
        let rva = u32::try_from(header_size + (i * 4) % (total_len - header_size - 16)).unwrap();
        put(&mut pe, e, &begin.to_le_bytes());
        put(&mut pe, e + 4, &(begin + 4).to_le_bytes());
        put(&mut pe, e + 8, &rva.to_le_bytes());
    }
    pe
}

/// Peak of `decode_with` against `history` on 1 and 8 threads at the least limit it gets past its
/// charges with (one thread), checked against `M + T * W + 1 MiB + room(out)` (an empty caller
/// base, no `E`; `max_output` lets the versions through).
fn made_base_at_least(label: &str, history: &[ndelta::Version<'_>], delta: &[u8], (versions, out): (usize, usize)) -> Result<Vec<u8>, ndelta::Error> {
    let opts = |m, threads| ndelta::DecodeOptions::default().max_output(versions.max(out)).max_memory(Some(m)).threads(threads);
    let fits = |m| ndelta::decode_with(history, delta, opts(m, 1)) != Err(ndelta::Error::TooLarge);
    let (mut lo, mut hi) = (0usize, 1 << 31);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) { hi = mid } else { lo = mid + 1 }
    }
    let mut results = Vec::new();
    for threads in [1, 8] {
        let baseline = reset_peak();
        let r = ndelta::decode_with(history, delta, opts(lo, threads));
        let peak = peak_delta(baseline);
        let most = lo + threads * W + (1 << 20) + room(out);
        eprintln!("{label}: threads {threads}, max_memory {lo}: peak {peak}, bound {most}, {:?}", r.as_ref().map(Vec::len));
        assert!(peak <= most, "{label}: threads {threads}: peak {peak} > {most}");
        results.push(r);
    }
    assert!(results[0] == results[1], "{label}: 1 thread {:?}, 8 threads {:?}", results[0].as_ref().map(Vec::len), results[1].as_ref().map(Vec::len));
    results.swap_remove(0)
}

/// A10 E-12: a container's inner delta that filters the expanded base in place (`PE_UNWIND`),
/// the base a history's version (no `E`): the filter's scratch is held while the base is
/// filtered, so undoing it after the inner delta is charged too.
#[cfg(feature = "xz")]
#[test]
fn contract_holds_for_in_place_filter_restore() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let v1 = pe_with_pdata(350_000);
    let d1 = ndelta::encode_with(b"", &v1, ndelta::Options::level(1).check(false).containers(false));
    let history = [ndelta::Version::Data(b""), ndelta::Version::Delta(&d1)];
    // The container's body: 64 raw bytes, then 64 MiB of corrections of one xz piece that
    // rebuilds nothing (no room left: corrupt once the body is decoded).
    let corrections = 64 << 20;
    let body = vec![0u8; 64 + corrections];
    let mut inner = vec![0x20u8, 13];
    inner.extend_from_slice(&ndelta::encode_with(&vec![0xaa; v1.len()], &body, ndelta::Options::level(1).check(false).containers(false)));
    let mut delta = vec![0x40u8];
    for v in [0u64, 64, 1, 64, 1, 0, corrections as u64] {
        varint(&mut delta, v);
    }
    delta.extend_from_slice(&inner);
    let r = made_base_at_least("A10 E-12 in-place filter restore (made base)", &history, &delta, (v1.len(), 64));
    assert_eq!(r, Err(ndelta::Error::Corrupt));
}

/// A10 E-16: a container's scan of a history's version of 32 MiB holding a gzip member of 64
/// KiB (no `E`): the copy of the version the member's plain text is appended to is moved as it
/// grows, counted twice.
#[test]
fn contract_holds_for_made_base_scan_copy() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut v1 = pattern(32 << 20);
    v1.extend_from_slice(&zero_gzip(64 << 10));
    let d1 = ndelta::encode_with(b"", &v1, ndelta::Options::level(1).check(false).containers(false));
    let history = [ndelta::Version::Data(b""), ndelta::Version::Delta(&d1)];
    let _ = made_base_at_least("A10 E-16 made base scan copy", &history, &scan_only(8, 64), (v1.len(), 64));
}

/// A10 E-13: the words layer's dictionary of a base a history's version made (no `E`): 2^20 + 16
/// distinct words of 5 letters (a table entry, slot and occurrence each, the table doubling at
/// the last) and a few repeated ones, taken as they are made.
#[cfg(feature = "words")]
#[test]
fn contract_holds_for_words_dictionary_of_a_made_base() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut v1 = Vec::with_capacity(7 << 20);
    for k in 0..(1u32 << 20) + 16 {
        let (mut word, mut x) = ([b'a'; 5], k);
        for c in word.iter_mut().rev() {
            *c = b'a' + u8::try_from(x % 26).unwrap();
            x /= 26;
        }
        v1.extend_from_slice(&word);
        v1.push(b' ');
    }
    let repeats = v1[..6000].to_vec();
    v1.extend_from_slice(&repeats);
    let d1 = ndelta::encode_with(b"", &v1, ndelta::Options::level(1).check(false).containers(false));
    let history = [ndelta::Version::Data(b""), ndelta::Version::Delta(&d1)];
    // A words delta of 64 bytes whose inner delta is 1 TiB shorter than the rewritten base:
    // corrupt once the dictionary is made.
    let diff = 64 - i64::try_from(v1.len()).unwrap();
    let mut delta = vec![0xa0u8];
    varint(&mut delta, ((diff << 1) ^ (diff >> 63)).cast_unsigned());
    varint(&mut delta, ((1u64 << 41) - 1) << 4 | 0b10);
    let opts = |m, threads| ndelta::DecodeOptions::default().max_output(v1.len()).max_memory(Some(m)).threads(threads);
    let fits = |m| ndelta::decode_with(&history[..], &delta, opts(m, 1)) != Err(ndelta::Error::TooLarge);
    let (mut lo, mut hi) = (0usize, 1 << 30);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) { hi = mid } else { lo = mid + 1 }
    }
    for threads in [1, 8] {
        let baseline = reset_peak();
        let r = ndelta::decode_with(&history[..], &delta, opts(lo, threads));
        let peak = peak_delta(baseline);
        let most = lo + threads * W + (1 << 20) + room(64);
        eprintln!("A10 E-13 words dictionary (made base, version {} B): threads {threads}, max_memory {lo}: peak {peak}, bound {most}, {r:?}", v1.len());
        assert!(peak <= most, "E-13: threads {threads}: peak {peak} > {most}");
        assert_eq!(r, Err(ndelta::Error::Corrupt));
    }
}

/// A10 E-3: a separated layout's literals in single-symbol blocks (128 KiB in two bytes each):
/// room made for all of them at once, taken from the budget before.
#[test]
fn contract_holds_for_separated_literals() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let new_len = 16usize << 20;
    // The separated layout (1) of 16 MiB after an empty base, raw literals of that count, in
    // blocks of one symbol; no operations follow (the delta ends there).
    let mut delta = Vec::new();
    varint(&mut delta, (new_len as u64) << 5 | 1 << 2 | 0b10);
    varint(&mut delta, (new_len as u64) << 3);
    for _ in 0..new_len >> 17 {
        delta.extend_from_slice(&[2, b'A']);
    }
    let r = within_contract("A10 E-3 separated literals (1 MiB)", b"", &delta, Shape::default(), (new_len, 1 << 20));
    assert_eq!(r, Err(ndelta::Error::TooLarge));
    let fits = |m| ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(new_len).max_memory(Some(m)).threads(1)) != Err(ndelta::Error::TooLarge);
    let (mut lo, mut hi) = (0usize, 1 << 30);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) { hi = mid } else { lo = mid + 1 }
    }
    let r = within_contract("A10 E-3 separated literals (least)", b"", &delta, Shape::default(), (new_len, lo));
    assert!(matches!(r, Err(ndelta::Error::Corrupt | ndelta::Error::Truncated)), "{:?}", r.map(|v| v.len()));
}

/// A10 (A9.7 item 3, SF-2): zstd's stream compression on four threads under a limit gives each
/// job the limit left and starts none past it: four jobs' tables and the limit's room, not every
/// job's whole output (256 MiB of incompressible bytes, about 32 jobs).
#[cfg(feature = "zstd")]
#[test]
fn zstd_stream_stops_at_the_limit() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut x = 0x9e37_79b9_7f4a_7c15_u64;
    let noise: Vec<u8> = (0..256 << 20)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[0]
        })
        .collect();
    let limit = 64 << 10;
    let baseline = reset_peak();
    let r = ndelta_zstd::compress_stream_threads(&noise, 3, ndelta_zstd::Libzstd::V1_5_6, (4, limit));
    let peak = peak_delta(baseline);
    let most = 4 * (ndelta_zstd::stream_memory(noise.len(), 3).unwrap() + 3 * (limit + (1 << 20)));
    eprintln!("A10 SF-2 zstd stream past the limit: peak {peak}, at most {most}, {:?}", r.as_ref().map(Vec::len));
    assert!(r.is_none());
    assert!(peak <= most, "SF-2: peak {peak} > {most}");
}

/// A little-endian ELF64 file of the sections `sections` (name and bytes, after the ELF
/// header), `.shstrtab` and the section headers.
fn elf_with(sections: &[(&str, &[u8])]) -> Vec<u8> {
    let mut d = vec![0u8; 0x40];
    d[..6].copy_from_slice(b"\x7fELF\x02\x01");
    let mut names = b"\0".to_vec();
    let mut headers = Vec::new();
    for (name, bytes) in sections {
        // `.rela*`: a RELA table (type 4) of 24-byte entries, as the RELA filter finds them.
        let kind = if name.starts_with(".rela") { 4u32 } else { 1 };
        headers.push((names.len(), d.len(), bytes.len(), kind));
        names.extend_from_slice(name.as_bytes());
        names.push(0);
        d.extend_from_slice(bytes);
    }
    headers.push((names.len(), d.len(), 0, 3));
    names.extend_from_slice(b".shstrtab\0");
    let names_at = d.len();
    d.extend_from_slice(&names);
    let last = headers.len() - 1;
    headers[last].2 = names.len();
    let shoff = d.len();
    let count = u16::try_from(headers.len() + 1).unwrap();
    d[0x28..0x30].copy_from_slice(&(shoff as u64).to_le_bytes());
    d[0x3a..0x3c].copy_from_slice(&0x40u16.to_le_bytes());
    d[0x3c..0x3e].copy_from_slice(&count.to_le_bytes());
    d[0x3e..0x40].copy_from_slice(&(count - 1).to_le_bytes());
    d.extend_from_slice(&[0u8; 0x40]);
    for (k, &(name, at, len, kind)) in headers.iter().enumerate() {
        let at = if k == last { names_at } else { at };
        let mut header = [0u8; 0x40];
        header[..4].copy_from_slice(&u32::try_from(name).unwrap().to_le_bytes());
        header[4..8].copy_from_slice(&kind.to_le_bytes());
        for (f, v) in [0x40_0000 + at as u64, at as u64, len as u64].into_iter().enumerate() {
            header[0x10 + 8 * f..0x18 + 8 * f].copy_from_slice(&v.to_le_bytes());
        }
        if kind == 4 {
            header[0x38..0x40].copy_from_slice(&24u64.to_le_bytes());
        }
        d.extend_from_slice(&header);
    }
    d
}

/// A10 (A9.7 item 3): the ELF unwind filter's tables (`ELF_TABLES`, 16 bytes an entry of
/// `.eh_frame_hdr` and 6 a byte of `.eh_frame`) within the contract at the least limit: 2^20
/// entries, and 2^21 + 1 CIEs of 8 bytes (a 16-byte table entry each, growing).
#[test]
fn contract_holds_for_elf_unwind_tables() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let n = 1usize << 20;
    let mut hdr = vec![1u8, 0x1b, 0x03, 0x3b, 0, 0, 0, 0];
    hdr.extend_from_slice(&u32::try_from(n).unwrap().to_le_bytes());
    hdr.resize(12 + 8 * n, 0);
    let frames = [4u8, 0, 0, 0, 0, 0, 0, 0].repeat((1 << 21) + 1);
    let elf = elf_with(&[(".eh_frame_hdr", &hdr), (".eh_frame", &frames)]);
    let mut delta = vec![0x20u8, 11];
    delta.extend_from_slice(&ndelta::encode_with(b"", &elf, ndelta::Options::level(3).check(false).containers(false)));
    let fits = |m| ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(elf.len()).max_memory(Some(m)).threads(1)).is_ok();
    let (mut lo, mut hi) = (0usize, 1 << 30);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) { hi = mid } else { lo = mid + 1 }
    }
    // The inner delta rebuilds the image as it is: the filter undone on it gives other bytes of
    // its length.
    let r = within_contract("A10 ELF unwind tables (least)", b"", &delta, Shape { few: true, ..Shape::default() }, (elf.len(), lo));
    assert_eq!(r.map(|v| v.len()), Ok(elf.len()));
}

/// A PE32+ image of `n` exception records, each naming its own unwind data with a handler
/// (flags 1, no codes), whose handler data names its own `FuncInfo` (magic `0x1993_0520`): every
/// table `pe_unwind_in` makes as large as a record makes it.
fn pe_with_handlers(n: usize) -> Vec<u8> {
    let put = |data: &mut [u8], at: usize, bytes: &[u8]| data[at..at + bytes.len()].copy_from_slice(bytes);
    let header_size = 0x400usize;
    let pdata = header_size;
    let unwind = pdata + 12 * n;
    let infos = unwind + 12 * n;
    let total_len = infos + 40 * n;
    let mut pe = vec![0u8; total_len];
    put(&mut pe, 0, b"MZ");
    pe[0x3c] = 0x40;
    put(&mut pe, 0x40, b"PE\0\0");
    put(&mut pe, 0x44, &0x8664u16.to_le_bytes());
    pe[0x46] = 1;
    pe[0x54] = 0xf0;
    let opt = 0x58;
    put(&mut pe, opt, &0x20bu16.to_le_bytes());
    pe[opt + 108] = 16;
    let u32_of = |v: usize| u32::try_from(v).unwrap().to_le_bytes();
    put(&mut pe, opt + 112 + 8 * 3, &u32_of(pdata));
    put(&mut pe, opt + 116 + 8 * 3, &u32_of(12 * n));
    // One section of file offsets as addresses after the headers.
    let sec = opt + 0xf0;
    for (k, v) in [total_len - header_size, header_size, total_len - header_size, header_size].into_iter().enumerate() {
        put(&mut pe, sec + 8 + 4 * k, &u32_of(v));
    }
    for k in 0..n {
        let (e, u, f) = (pdata + 12 * k, unwind + 12 * k, infos + 40 * k);
        put(&mut pe, e, &u32_of(0x10_0000 + 16 * k));
        put(&mut pe, e + 4, &u32_of(0x10_0000 + 16 * k + 8));
        put(&mut pe, e + 8, &u32_of(u));
        // Version 1, flags 1 (exception handler), no codes; the handler, then its data's RVA.
        pe[u] = 1 | (1 << 3);
        put(&mut pe, u + 4, &u32_of(0x2000));
        put(&mut pe, u + 8, &u32_of(f));
        put(&mut pe, f, &0x1993_0520u32.to_le_bytes());
    }
    pe
}

/// A10 (A9.7 item 2): `PE_UNWIND`'s scratch is taken at 9 bytes for each byte of the exception
/// table, its tables made in room for every record: within the contract at the least limit, the
/// records each naming unwind data with a handler and a `FuncInfo`.
#[test]
fn contract_holds_for_pe_unwind_handlers() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let pe = pe_with_handlers(400_000);
    let inner = ndelta::encode_with(b"", &pe, ndelta::Options::level(3).check(false).containers(false));
    let mut delta = vec![0x20u8, 13];
    delta.extend_from_slice(&inner);
    let fits = |m| ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(pe.len()).max_memory(Some(m)).threads(1)).is_ok();
    let (mut lo, mut hi) = (0usize, 1 << 30);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) { hi = mid } else { lo = mid + 1 }
    }
    // The inner delta rebuilds the image as it is: the filter undone on it gives other bytes of
    // its length.
    let r = within_contract("A10 PE_UNWIND with handlers (least)", b"", &delta, Shape { few: true, ..Shape::default() }, (pe.len(), lo));
    assert_eq!(r.map(|v| v.len()), Ok(pe.len()));
}

/// The layout and body of a one-segment core delta of `new` against `base` (level `level`).
fn core_body(base: &[u8], new: &[u8], level: u8) -> (u64, Vec<u8>) {
    let d = ndelta::encode_with(base, new, ndelta::Options::level(level).check(false).containers(false));
    assert_eq!(d[0] & 3, 0b10, "a core delta");
    let (mut head, mut shift, mut pos) = (0u64, 0, 0);
    loop {
        let b = d[pos];
        pos += 1;
        head |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    let layout = (head >> 2) & 3;
    assert_ne!(layout, 2, "one segment");
    (layout, d[pos..].to_vec())
}

/// `f`'s result, or a failure naming `label` if it gives none in 120 s (a decode waiting
/// forever) or panics.
fn within_deadline<T: Send + 'static>(label: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    match rx.recv_timeout(std::time::Duration::from_secs(120)) {
        Ok(r) => r,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => panic!("{label}: no result in 120 s"),
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => panic!("{label}: panicked"),
    }
}

/// A segment's layout and body.
type Body<'a> = (u64, &'a [u8]);

/// rerev-a10 B-1: a stream decoder undoing a filter in pieces holds its tables' memory once it
/// has read the headers; the segments decoded after that (a separated layout's literals, an
/// archive entry's hold) are decoded inside that hold. Beside it they waited for it forever, on
/// one thread (this thread's own hold) and on eight (the workers for this thread's hold, this
/// thread for the workers): RELA tables of 3 MiB in the first of 32 segments of 1 MiB, the others
/// separated, at 4,800,000 B (the tables and a segment's literals do not fit together: `TooLarge`,
/// as in memory) and 16 MiB; ELF unwind tables before 19 archive entries, at 1 GiB. Each decode
/// under a deadline, its peak within a stream decoder's bound.
#[test]
fn stream_undo_decodes_segments_inside_its_hold() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut x = 0xdead_beef_1234_5678u64;
    let mut noise = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x.to_le_bytes()[0]
    };
    // The base: `new`'s ELF parts with the last 8 KiB of each segment changed; the delta: the
    // filter, a segmented core delta of `segments` of 2^log bytes, `bodies` first, `rest` after.
    let filtered = |filter: u8, new: &[u8], log: u64, segments: usize, (bodies, rest): (&[(u64, Vec<u8>)], Body<'_>)| {
        let mut delta = vec![0x20u8, filter];
        varint(&mut delta, (((segments << log) - new.len()) as u64) << 5 | 2 << 2 | 0b10);
        varint(&mut delta, log);
        for (k, (layout, body)) in bodies.iter().enumerate() {
            varint(&mut delta, (k as u64) << log);
            varint(&mut delta, (body.len() as u64) << 2 | layout);
            delta.extend_from_slice(body);
        }
        for _ in bodies.len()..segments {
            varint(&mut delta, 0);
            varint(&mut delta, (rest.1.len() as u64) << 2 | rest.0);
            if rest.0 == 2 {
                // A group of one unit, an archive entry.
                delta.extend_from_slice(&[1, 2]);
            }
            delta.extend_from_slice(rest.1);
        }
        delta
    };
    let parts_of = |new: &[u8], base: &mut [u8], log: u32| -> Vec<(u64, Vec<u8>)> {
        let size = 1usize << log;
        (0..new.len() / size)
            .map(|k| {
                let (mut b, mut n) = (base[k * size..(k + 1) * size].to_vec(), new[k * size..(k + 1) * size].to_vec());
                (b[0], n[0]) = (0, 0);
                core_body(&b, &n, 1)
            })
            .collect()
    };
    let changed = |new: &[u8], log: u32, noise: &mut dyn FnMut() -> u8| -> Vec<u8> {
        let mut base = new.to_vec();
        for end in (1..=new.len() >> log).map(|k| k << log) {
            base[end - 8192..end].iter_mut().for_each(|b| *b ^= noise() | 1);
        }
        base
    };
    let mut cases = Vec::new();
    // A: ELF_RELA (6), 3 MiB of RELA entries.
    let mut elf = elf_with(&[(".rela.dyn", &vec![0u8; 24 * 131_072])]);
    elf.resize(elf.len().next_multiple_of(1 << 20), 0);
    let mut base = changed(&elf, 20, &mut noise);
    let bodies = parts_of(&elf, &mut base, 20);
    let letters: Vec<u8> = (0..1 << 20).map(|_| b'a' + (noise() & 15)).collect();
    let (layout, separated) = core_body(b"", &letters, 6);
    assert_eq!(layout, 1, "the separated layout");
    let delta = filtered(6, &elf, 20, 32, (&bodies, (1, &separated)));
    cases.push(("B-1 separated literals inside the undoing's hold", base.clone(), delta.clone(), (32 << 20, 1 << 20), 4_800_000, Some(ndelta::Error::TooLarge)));
    cases.push(("B-1 separated literals inside the undoing's hold", base, delta, (32 << 20, 1 << 20), 16 << 20, None));
    // B: ELF_TABLES (11), archive entries of 64 KiB of `Z` after an empty base.
    let mut hdr = vec![1u8, 0x1b, 0x03, 0x3b, 0, 0, 0, 0];
    hdr.extend_from_slice(&1u32.to_le_bytes());
    hdr.resize(20, 0);
    let mut elf = elf_with(&[(".eh_frame_hdr", &hdr), (".eh_frame", &[0u8; 64])]);
    elf.resize(1 << 16, 0);
    let mut base = changed(&elf, 16, &mut noise);
    let bodies = parts_of(&elf, &mut base, 16);
    let mut entry = vec![0];
    entry.extend_from_slice(&ndelta::encode_with(b"", &vec![b'Z'; 1 << 16], ndelta::Options::level(0).check(false)));
    let delta = filtered(11, &elf, 16, 20, (&bodies, (2, &entry)));
    cases.push(("B-1 archive entries inside the undoing's hold", base, delta, (20 << 16, 1 << 16), 1 << 30, None));
    for (label, base, delta, (out, segment), m, refused) in cases {
        let opts = ndelta::DecodeOptions::default().max_output(out).max_memory(Some(m));
        let in_memory = ndelta::decode_with(&base, &delta, opts.threads(1));
        assert_eq!(in_memory.as_ref().err().copied(), refused, "{label}: in memory at {m}");
        for threads in [1, 8] {
            let most = m + threads * W + 33 * base.len() + 64 * delta.len() + room(out) + (3 * threads + 2) * room(segment) + 3 * delta.len();
            let (base, delta) = (base.clone(), delta.clone());
            let baseline = reset_peak();
            let r = within_deadline(&format!("{label}: {threads} threads, max_memory {m}"), move || {
                let mut base = base;
                ndelta::decode_stream_mut(&mut base, &delta[..], std::io::sink(), opts.threads(threads).stream_ahead(Some(0)))
                    .map_err(|e| e.get_ref().and_then(|e| e.downcast_ref::<ndelta::Error>()).copied())
            });
            let peak = peak_delta(baseline);
            eprintln!("{label}: streamed, threads {threads}, max_memory {m}: peak {peak}, bound {most}, {r:?}");
            assert_eq!(r.err().flatten(), refused, "{label}: {threads} threads, max_memory {m}");
            assert!(peak <= most, "{label}: {threads} threads, max_memory {m}: peak {peak} > {most}");
        }
    }
}

/// The least `max_memory` (bisected below 1 GiB, one thread) whose decode of `delta` against
/// `base` (at most `out` bytes) `passes`.
fn least_limit(base: &[u8], delta: &[u8], out: usize, passes: impl Fn(&Result<Vec<u8>, ndelta::Error>) -> bool) -> usize {
    let (mut lo, mut hi) = (0usize, 1 << 30);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if passes(&ndelta::decode_with(base, delta, ndelta::DecodeOptions::default().max_output(out).max_memory(Some(mid)).threads(1))) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}

/// rerev-a10 B-2: a simple glyph whose contours' points add up past 65,535 is refused before its
/// points are written out (5 bytes a point, not charged): one glyph of 1,024 contours of 32,768
/// points in a 32 MiB font's form, at the least limit the form gets past.
#[cfg(feature = "fonts")]
#[test]
fn contract_holds_for_glyph_points_past_their_count() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let len = 32usize << 20;
    let (contours, each) = (1024usize, 32_768usize);
    let total = contours * each;
    // The transformed form: the font's length, glyf (at 16, all but the 16 bytes of the rest
    // and loca), loca (8 bytes at 8), one glyph, long loca and rebuilt, runs of 2; 8 bytes of
    // the rest; the 13 streams' lengths, then the streams (a simple glyph, its contours, their
    // point counts, a point class of 0 each and their 1-byte triplets).
    let mut form = Vec::new();
    for v in [len, 16, len - 16, 8, 8, 1, 1 | 2 | 2 << 2] {
        varint(&mut form, v as u64);
    }
    form.extend_from_slice(&[0; 8]);
    let mut points = Vec::new();
    for _ in 0..contours {
        points.push(253);
        points.extend_from_slice(&u16::try_from(each).unwrap().to_be_bytes());
    }
    for s in [1, 2, points.len(), total, total, 0, 0, 0, 0, 0, 0, 0, 0] {
        varint(&mut form, s as u64);
    }
    form.push(1);
    form.extend_from_slice(&i16::try_from(contours).unwrap().to_be_bytes());
    form.extend_from_slice(&points);
    form.resize(form.len() + 2 * total, 0);
    let inner = ndelta::encode_with(b"", &form, ndelta::Options::level(1).check(false).containers(false));
    drop(form);
    let mut delta = vec![0x80u8];
    varint(&mut delta, len as u64);
    varint(&mut delta, 0);
    delta.extend_from_slice(&inner);
    let lo = least_limit(b"", &delta, len, |r| *r != Err(ndelta::Error::TooLarge));
    let r = within_contract("rerev-a10 B-2 glyph points past 65,535 (least)", b"", &delta, Shape::default(), (len, lo));
    assert_eq!(r, Err(ndelta::Error::Corrupt));
}

/// rerev-a10 B-3: base64's gaps and tail are checked against the declared length before they are
/// written, as its runs are (past it they grew the output, doubling it, before the length was
/// checked): one run of 16,777,218 bytes in lines of 1 character with CRLF fills the declared
/// 67,108,870 bytes and leaves the rest of the inner output as a tail, or a gap before a second
/// run, each at the least limit.
#[cfg(feature = "base64")]
#[test]
fn contract_holds_for_base64_tail_past_the_length() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let plain = 3usize * 5_592_406;
    let new_len = 4 * plain - 2;
    let inner = ndelta::encode_with(b"", &vec![0u8; new_len], ndelta::Options::level(1).check(false).containers(false));
    let mut delta = vec![0x70u8];
    // One run: no gap, the plain bytes, lines of 1, CRLF unpadded.
    for v in [new_len, 1, 0, plain, 1, 2 << 1] {
        varint(&mut delta, v as u64);
    }
    delta.extend_from_slice(&inner);
    let lo = least_limit(b"", &delta, new_len, |r| *r != Err(ndelta::Error::TooLarge));
    let r = within_contract("rerev-a10 B-3 base64 tail (least)", b"", &delta, Shape::default(), (new_len, lo));
    assert_eq!(r, Err(ndelta::Error::Corrupt));
    // A gap past the declared length: the same run, then one of 192 bytes (no lines) after a gap
    // of 32 MiB.
    let mut delta = vec![0x70u8];
    for v in [new_len, 2, 0, plain, 1, 2 << 1, 32 << 20, 192, 0, 0] {
        varint(&mut delta, v as u64);
    }
    delta.extend_from_slice(&inner);
    let lo = least_limit(b"", &delta, new_len, |r| *r != Err(ndelta::Error::TooLarge));
    let r = within_contract("rerev-a10 B-3 base64 gap (least)", b"", &delta, Shape::default(), (new_len, lo));
    assert_eq!(r, Err(ndelta::Error::Corrupt));
}

/// A thin x86-64 Mach-O image's header: one `__TEXT` segment (address 2^32) whose sections are
/// `__unwind_info`, `__gcc_except_tab` and, with `frames`, `__eh_frame`, at the file ranges given.
fn macho_header(info: (usize, usize), except: (usize, usize), frames: Option<(usize, usize)>) -> Vec<u8> {
    let sections: Vec<(&[u8; 16], (usize, usize))> =
        [(b"__unwind_info\0\0\0", info), (b"__gcc_except_tab", except)].into_iter().chain(frames.map(|f| (b"__eh_frame\0\0\0\0\0\0", f))).collect();
    let size = 72 + 80 * sections.len();
    let mut h = vec![0u8; 32 + size];
    h[..4].copy_from_slice(&[0xcf, 0xfa, 0xed, 0xfe]);
    h[4..8].copy_from_slice(&0x0100_0007u32.to_le_bytes());
    h[16..20].copy_from_slice(&1u32.to_le_bytes());
    h[20..24].copy_from_slice(&u32::try_from(size).unwrap().to_le_bytes());
    h[32..36].copy_from_slice(&0x19u32.to_le_bytes());
    h[36..40].copy_from_slice(&u32::try_from(size).unwrap().to_le_bytes());
    h[40..46].copy_from_slice(b"__TEXT");
    h[56..64].copy_from_slice(&(1u64 << 32).to_le_bytes());
    h[96..100].copy_from_slice(&u32::try_from(sections.len()).unwrap().to_le_bytes());
    for (k, (name, (at, end))) in sections.into_iter().enumerate() {
        let (s, len) = (104 + 80 * k, end - at);
        h[s..s + 16].copy_from_slice(name);
        h[s + 16..s + 22].copy_from_slice(b"__TEXT");
        h[s + 32..s + 40].copy_from_slice(&((1u64 << 32) + at as u64).to_le_bytes());
        h[s + 40..s + 48].copy_from_slice(&(len as u64).to_le_bytes());
        h[s + 48..s + 52].copy_from_slice(&u32::try_from(at).unwrap().to_le_bytes());
    }
    h
}

/// `__unwind_info` with no pages and an LSDA index of `n` entries, each naming the LSDA at
/// `except` (offsets from the image's base): the call-site filter's LSDAs.
fn lsda_info(n: usize, except: usize) -> Vec<u8> {
    let (start, end) = (52usize, 52 + 8 * n);
    let mut info = vec![0u8; end];
    let mut put = |at: usize, v: usize| info[at..at + 4].copy_from_slice(&u32::try_from(v).unwrap().to_le_bytes());
    // Version 1; a first-level index of two entries at 28, their LSDA offsets the index's ends.
    for (at, v) in [(0, 1), (20, 28), (24, 2), (36, start), (48, end)] {
        put(at, v);
    }
    for k in 0..n {
        put(start + 8 * k + 4, except);
    }
    info
}

/// rerev-a10 B-4: a container's inner call-site layer over a caller's base whose streams it
/// expanded charges the base's tables (it took them as the caller's base's, in `E`, but they are
/// the expanded base's): a 64 KiB Mach-O image with a gzip member of 32 MiB of `__unwind_info`
/// LSDA entries (one a byte of 8 KiB more than its base), the inner delta a call-site layer, at
/// 1 MiB and at the least limit.
#[cfg(feature = "containers")]
#[test]
fn contract_holds_for_call_site_tables_of_an_expanded_base() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let base_len = 64usize << 10;
    let mut plain = lsda_info((1 << 22) + 1, base_len + 52 + 8 * ((1 << 22) + 1));
    let info_len = plain.len();
    plain.extend_from_slice(&[0; 4]);
    let deflated = ndelta_deflate::zlib::deflate(&plain, ndelta_deflate::zlib::Settings { level: 6, ..ndelta_deflate::zlib::Settings::default() });
    // The expanded base is the base, then the streams' plain texts: `__unwind_info` the member's.
    let mut base = macho_header((base_len, base_len + info_len), (base_len + info_len, base_len + info_len + 4), None);
    base.extend_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff]);
    base.extend_from_slice(&deflated);
    base.extend_from_slice(&[0; 4]);
    base.extend_from_slice(&u32::try_from(plain.len()).unwrap().to_le_bytes());
    assert!(base.len() <= base_len);
    base.resize(base_len, 0);
    let expanded = plain.len();
    drop(plain);
    let rows = ndelta::encode_with(b"", b"x", ndelta::Options::level(0).check(false));
    let mut inner = vec![0x20u8, 14];
    varint(&mut inner, rows.len() as u64);
    inner.extend_from_slice(&rows);
    inner.extend_from_slice(&ndelta::encode_with(&vec![0u8; base_len + expanded], &[0u8; 2], ndelta::Options::level(0).check(false)));
    // A container (scan bit 3: deflate streams) of 64 bytes, one zlib piece of 3 bytes after 1.
    let mut delta = vec![0x40u8, 8];
    for v in [64u64, 1, 0, 3, 0, 2] {
        varint(&mut delta, v);
    }
    delta.extend_from_slice(&inner);
    let shape = Shape { expanded, ..Shape::default() };
    let r = within_contract("rerev-a10 B-4 call-site tables of an expanded base (1 MiB)", &base, &delta, shape, (64, 1 << 20));
    assert_eq!(r, Err(ndelta::Error::TooLarge));
    let lo = least_limit(&base, &delta, 64, |r| *r != Err(ndelta::Error::TooLarge));
    let r = within_contract("rerev-a10 B-4 call-site tables of an expanded base (least)", &base, &delta, shape, (64, lo));
    assert_eq!(r, Err(ndelta::Error::Corrupt));
}

/// rerev-a10 SF-3: Mach-O call-site tables (`0x20 14`): 2^21 + 1 LSDAs of 4 bytes in a 24 MiB
/// image, within the contract at the least limit.
#[test]
fn contract_holds_for_macho_call_site_tables() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let n = (1usize << 21) + 1;
    let info_at = 32 + 72 + 2 * 80;
    let info = lsda_info(n, info_at + 52 + 8 * n);
    let except = (info_at + info.len(), info_at + info.len() + 4 * n);
    let mut macho = macho_header((info_at, info_at + info.len()), except, None);
    macho.extend_from_slice(&info);
    macho.resize(except.1, 0);
    let rows = ndelta::encode_with(b"", b"x", ndelta::Options::level(0).check(false));
    let mut delta = vec![0x20u8, 14];
    varint(&mut delta, rows.len() as u64);
    delta.extend_from_slice(&rows);
    delta.extend_from_slice(&ndelta::encode_with(b"", &macho, ndelta::Options::level(1).check(false).containers(false)));
    let lo = least_limit(b"", &delta, macho.len(), |r| *r != Err(ndelta::Error::TooLarge));
    let r = within_contract("rerev-a10 SF-3 Mach-O call-site tables (least)", b"", &delta, Shape { few: true, ..Shape::default() }, (macho.len(), lo));
    assert_eq!(r, Err(ndelta::Error::Corrupt));
}

/// A thin x86-64 Mach-O image as the Mach-O unwind filter (`0x20 12`) writes it: `__unwind_info`
/// of `pages` compressed second-level pages of `per` functions each, every one with the common
/// encoding `0x0400_0000` (DWARF), its first-level index as steps from the entry before; and,
/// with `frames`, an `__eh_frame` of 64 zero bytes (no records). Undoing the filter finds every
/// function and, with `frames`, indexes each one by its FDE. With `shared`, every index entry
/// names the first page (one page in all: the layout refused, after its tables are made).
fn macho_unwind_image(pages: usize, per: usize, (frames, shared): (bool, bool)) -> Vec<u8> {
    let head = 32 + 72 + 80 * (2 + usize::from(frames));
    let index = 32usize;
    let mut info = vec![0u8; index + 12 * (pages + 1)];
    let put = |info: &mut [u8], at: usize, v: u32| info[at..at + 4].copy_from_slice(&v.to_le_bytes());
    // Version 1, one common encoding at 28, the index at 32.
    for (at, v) in [(0, 1), (4, 28), (8, 1), (20, 32), (24, u32::try_from(pages + 1).unwrap()), (28, 0x0400_0000)] {
        put(&mut info, at, v);
    }
    let mut rows: Vec<[u32; 2]> = Vec::new();
    let mut function = 0x1000u32;
    for k in 0..pages {
        if shared && k > 0 {
            rows.push([function, rows[0][1]]);
            continue;
        }
        let page = u32::try_from(info.len()).unwrap();
        // Kind 3: entries at 12, `per` of them, no encodings of its own.
        info.extend_from_slice(&3u32.to_le_bytes());
        for v in [12u16, u16::try_from(per).unwrap(), 12, 0] {
            info.extend_from_slice(&v.to_le_bytes());
        }
        for k in 0..per {
            info.extend_from_slice(&(u32::try_from(k).unwrap() * 4).to_le_bytes());
        }
        rows.push([function, page]);
        function += u32::try_from(per).unwrap() * 4;
    }
    rows.push([function, 0]);
    // The LSDA index empty, at the end; every row's column as its step from the row before.
    let lsda = u32::try_from(info.len()).unwrap();
    let mut last = [0u32; 3];
    for (k, row) in rows.iter().enumerate() {
        for (c, v) in [row[0], row[1], lsda].into_iter().enumerate() {
            put(&mut info, index + 12 * k + 4 * c, v.wrapping_sub(last[c]));
            last[c] = v;
        }
    }
    let info_end = head + info.len();
    let frames_at = frames.then_some((info_end, info_end + 64));
    let except_at = frames_at.map_or(info_end, |f| f.1);
    let mut image = macho_header((head, info_end), (except_at, except_at + 4), frames_at);
    image.extend_from_slice(&info);
    image.resize(except_at + 4, 0);
    image
}

/// rerev-a10 SF-3: the Mach-O unwind filter's tables, within the contract at the least limit
/// (2^20 functions in 1,024 pages, all pointing to FDEs: the functions and their FDE index, 36
/// bytes a byte of `__unwind_info` at most), and without `__eh_frame` charged by its first-level
/// index only (16 bytes a byte of it: the pages and their ranges, all the filter then makes),
/// not by all of `__unwind_info`; 2^18 index entries naming one page are the most such tables.
#[test]
fn contract_holds_for_macho_unwind_tables() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for (frames, shared) in [(true, false), (false, false), (false, true)] {
        let image = if shared { macho_unwind_image(1 << 18, 16, (false, true)) } else { macho_unwind_image(1024, 1024, (frames, false)) };
        let mut delta = vec![0x20u8, 12];
        delta.extend_from_slice(&ndelta::encode_with(b"", &image, ndelta::Options::level(1).check(false).containers(false)));
        let lo = least_limit(b"", &delta, image.len(), Result::is_ok);
        let label = match (frames, shared) {
            (true, _) => "rerev-a10 SF-3 Mach-O unwind tables (least)",
            (false, false) => "rerev-a10 SF-3 Mach-O unwind tables without frames (least)",
            (false, true) => "rerev-a10 SF-3 Mach-O unwind index of one page (least)",
        };
        let r = within_contract(label, b"", &delta, Shape { few: true, ..Shape::default() }, (image.len(), lo));
        assert_eq!(r.map(|v| v.len()), Ok(image.len()));
        if !frames && !shared {
            // The index (1,025 entries of 12 bytes), not the 4 MiB of pages.
            assert!(lo < 1 << 20, "least max_memory {lo} without frames");
        }
    }
}

/// rerev-a10 N-1 (A10 E-14): a level-0 delta streamed is written as the pieces of base and delta
/// it consists of, its tables (operations and pieces, 208 bytes a delta byte) taken from the
/// limit first. Where they fit the output is never held: the peak is within `M + T·W` and the
/// delta's bytes (64 a byte for its tables, 3 as it is read whole). Below them the data is built
/// in memory (`O`). The same bytes as without a limit, on 1 and 8 threads.
#[test]
fn contract_holds_for_level0_stream_pieces() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // 16 MiB of base, and new data of its 4 KiB blocks in another order, each after 16 new bytes.
    let base = pattern(16 << 20);
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    let mut new = Vec::with_capacity(base.len() + (base.len() >> 8));
    for k in 0..base.len() >> 12 {
        let j = usize::try_from((k as u64 * 2_654_435_761) % (base.len() as u64 >> 12)).unwrap();
        for _ in 0..16 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            new.push(x.to_le_bytes()[0]);
        }
        new.extend_from_slice(&base[j << 12..(j + 1) << 12]);
    }
    let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(0).check(false));
    assert_eq!(delta[0], 0x50, "a level-0 delta without copies from the new data");
    let mut want = Fnv(0xcbf2_9ce4_8422_2325);
    std::io::Write::write_all(&mut want, &new).unwrap();
    let tables = 208 * delta.len();
    for (m, held) in [(tables + (1 << 20), false), (tables / 2, true)] {
        for threads in [1, 8] {
            let opts = ndelta::DecodeOptions::default().max_output(new.len()).max_memory(Some(m)).threads(threads);
            let mut out = Fnv(0xcbf2_9ce4_8422_2325);
            let baseline = reset_peak();
            let r = ndelta::decode_stream(&base, &delta[..], &mut out, opts);
            let peak = peak_delta(baseline);
            let most = m + threads * W + 67 * delta.len() + if held { room(new.len()) } else { 0 };
            eprintln!("N-1 level-0 pieces: threads {threads}, max_memory {m}: peak {peak}, bound {most}, {r:?}");
            assert_eq!(r.ok(), Some(new.len() as u64));
            assert_eq!(out.0, want.0, "N-1: the same bytes at {m}");
            assert!(peak <= most, "N-1: {threads} threads, max_memory {m}: peak {peak} > {most}");
            // Within the tables' limit, written as pieces: not built in memory.
            assert!(held || peak < new.len() / 2, "N-1: {threads} threads, max_memory {m}: peak {peak}, built in memory");
        }
    }
}

/// A writer keeping only the FNV-1a hash of what it is given (no memory of its own).
struct Fnv(u64);

impl std::io::Write for Fnv {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        for &b in data {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x100_0000_01b3);
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The CRC-32 of the bytes of `parts` (PNG chunks').
fn crc32(parts: &[&[u8]]) -> u32 {
    let mut c = !0u32;
    for &b in parts.iter().flat_map(|p| p.iter()) {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 == 1 { 0xedb8_8320 ^ (c >> 1) } else { c >> 1 };
        }
    }
    !c
}

/// A PNG image whose one IDAT chunk holds `plain` deflated as zlib does by default.
fn png_of(plain: &[u8]) -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    let chunk = |png: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]| {
        png.extend_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
        png.extend_from_slice(kind);
        png.extend_from_slice(data);
        png.extend_from_slice(&crc32(&[kind, data]).to_be_bytes());
    };
    // 1024 wide, 8-bit gray: a filter byte and 1024 bytes a row.
    let mut ihdr = 1024u32.to_be_bytes().to_vec();
    ihdr.extend_from_slice(&u32::try_from(plain.len() / 1025).unwrap().to_be_bytes());
    ihdr.extend_from_slice(&[8, 0, 0, 0, 0]);
    chunk(&mut png, b"IHDR", &ihdr);
    let mut zlib = vec![0x78, 0x9c];
    zlib.extend_from_slice(&ndelta_deflate::zlib::deflate(plain, ndelta_deflate::zlib::Settings::default()));
    let (mut a, mut b) = (1u32, 0u32);
    for &x in plain {
        a = (a + u32::from(x)) % 65_521;
        b = (b + a) % 65_521;
    }
    zlib.extend_from_slice(&(b << 16 | a).to_be_bytes());
    chunk(&mut png, b"IDAT", &zlib);
    chunk(&mut png, b"IEND", &[]);
    png
}

/// rerev-a10 open item (A9.7 item 5): a container's PNG scan of a version a history made charges
/// the chunk index by the IDAT chunks it finds, not 32 bytes for each byte of the version: the
/// encoder's container delta of a PNG changed in a 16 MiB version, at the least limit.
#[cfg(feature = "containers")]
#[test]
fn contract_holds_for_png_scan_of_a_made_base() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let rows = |seed: u32| -> Vec<u8> {
        let mut i = seed;
        (0..256 * 1025)
            .map(|k| {
                i = i.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                if k % 1025 == 0 { 0 } else { u8::try_from((k % 1025) / 8 + ((i >> 16) as usize & 3)).unwrap() }
            })
            .collect()
    };
    let mut v1 = pattern(16 << 20);
    v1.extend_from_slice(&png_of(&rows(1)));
    let mut v2 = pattern(16 << 20);
    let mut changed = rows(1);
    changed[100_000..101_000].copy_from_slice(&rows(2)[100_000..101_000]);
    v2.extend_from_slice(&png_of(&changed));
    let d1 = ndelta::encode_with(b"", &v1, ndelta::Options::level(0).check(false));
    let d2 = ndelta::encode_with(&v1, &v2, ndelta::Options::level(3).check(false));
    assert_eq!(d2[0], 0x40, "a container delta");
    let history = [ndelta::Version::Data(b""), ndelta::Version::Delta(&d1)];
    let r = made_base_at_least("PNG scan of a made base (least)", &history, &d2, (v1.len(), v2.len()));
    assert!(r.as_ref() == Ok(&v2), "{:?}", r.map(|v| v.len()));
}

/// A zstd frame of `plain` zero bytes in RLE blocks (one segment, a 4-byte content size).
#[cfg(feature = "zstd")]
fn zstd_rle_frame(plain: usize) -> Vec<u8> {
    let mut out = vec![0x28, 0xb5, 0x2f, 0xfd, 0xa0];
    out.extend_from_slice(&u32::try_from(plain - 256).unwrap().to_le_bytes());
    let mut left = plain;
    while left > 0 {
        let block = left.min(1 << 17);
        left -= block;
        let header = u32::try_from(block).unwrap() << 3 | 1 << 1 | u32::from(left == 0);
        out.extend_from_slice(&header.to_le_bytes()[..3]);
        out.push(0);
    }
    out
}

/// A segmented core delta of `new_len` bytes after `base_len`, one segment: an archive entry of
/// the whole base and `entry`.
#[cfg(feature = "zstd")]
fn one_archive_entry(base_len: usize, new_len: usize, entry: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    varint(&mut body, base_len as u64);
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

/// A container delta scanning for zstd streams (`Scan::big`), one stream declared, rebuilding
/// `new_len` bytes with the core delta `inner`.
#[cfg(feature = "zstd")]
fn zstd_scan(new_len: usize, inner: &[u8]) -> Vec<u8> {
    let mut d = vec![0x40u8];
    for v in [64 | 128, new_len as u64, 1, 0, 9, 0, 2] {
        varint(&mut d, v);
    }
    d.extend_from_slice(inner);
    d
}

/// Peak of `decode` checked against the contract's bound for a caller's base of no streams.
#[cfg(feature = "zstd")]
fn peak_within(label: &str, most: usize, decode: impl FnOnce() -> String) {
    let baseline = reset_peak();
    let r = decode();
    let peak = peak_delta(baseline);
    eprintln!("{label}: peak {peak}, bound {most}, {r}");
    assert!(peak <= most, "{label}: peak {peak} > {most} ({r})");
}

/// rerev-a11 B-1: a container inside a base a layer derived from the caller's (filtered, in a
/// copy or in place; the call-site layer's rows; versions joined), the caller's base holding no
/// compressed stream (no `E`): the 256 MiB zstd frame the derived base holds is expanded within
/// the limit (it was outside it, 256 MiB for a 1 MiB limit). Every decoder: in memory, streamed,
/// streamed in place, mapped in place.
#[cfg(feature = "zstd")]
#[test]
fn contract_holds_for_containers_in_derived_bases() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let m = 1 << 20;
    let inner = ndelta::encode_with(&[0u8; 64], &[0u8; 64], ndelta::Options::level(1).check(false).containers(false));
    let scan = zstd_scan(64, &inner);

    // Filter 1 (ARM64): one branch word filtered into the zstd magic's last byte, a frame of
    // 0x1000_9500 bytes (its content size holds the branch opcode).
    let frame = zstd_rle_frame(0x1000_9500);
    let (code, pc) = (0x80usize, 0x100usize);
    let mut elf = vec![0u8; (pc - 3 + frame.len()).next_multiple_of(16)];
    elf[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    for (at, v, n) in [(16, 2u64, 2), (18, 183, 2), (20, 1, 4), (32, 64, 8), (52, 64, 2), (54, 56, 2), (56, 1, 2), (64, 1, 4), (68, 5, 4)] {
        elf[at..at + n].copy_from_slice(&v.to_le_bytes()[..n]);
    }
    let size = (elf.len() - code) as u64;
    for (at, v) in [(72, code as u64), (80, 0x40_0000 + code as u64), (88, 0x40_0000 + code as u64), (96, size), (104, size), (112, 0x1000)] {
        elf[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }
    elf[pc - 3..pc - 3 + frame.len()].copy_from_slice(&frame);
    let word = u32::from_le_bytes(elf[pc..pc + 4].try_into().unwrap());
    assert_eq!(word >> 26, 0x25, "a branch");
    let before = (word & 0xfc00_0000) | (word.wrapping_sub(u32::try_from(pc >> 2).unwrap()) & 0x03ff_ffff);
    elf[pc..pc + 4].copy_from_slice(&before.to_le_bytes());
    assert!(!elf.windows(4).any(|w| w == [0x28, 0xb5, 0x2f, 0xfd]), "no stream in the caller's base");
    let filtered = [&[0x20u8, 1][..], &one_archive_entry(elf.len(), 64, &scan)].concat();
    for threads in [1, 8] {
        let opts = ndelta::DecodeOptions::default().max_output(64).max_memory(Some(m)).threads(threads);
        let most = bound(m, threads, (&elf, &filtered), Shape::default(), (64, false));
        peak_within(&format!("B-1 filtered copy, threads {threads}"), most, || format!("{:?}", ndelta::decode_with(&elf, &filtered, opts)));
        let most = bound(m, threads, (&elf, &filtered), Shape::default(), (64, true));
        peak_within(&format!("B-1 filtered copy streamed, threads {threads}"), most, || format!("{:?}", ndelta::decode_stream(&elf, &filtered[..], std::io::sink(), opts)));
        let mut b = elf.clone();
        peak_within(&format!("B-1 filtered in place streamed, threads {threads}"), most, || format!("{:?}", ndelta::decode_stream_mut(&mut b, &filtered[..], std::io::sink(), opts)));
        assert!(b == elf, "the base put back");
        // Inside the call-site layer: the whole delta filtered in place.
        let empty_rows = ndelta::encode_with(b"", b"x", ndelta::Options::level(0).check(false));
        let mut sites = vec![0x20u8, 14];
        varint(&mut sites, empty_rows.len() as u64);
        sites.extend_from_slice(&empty_rows);
        sites.extend_from_slice(&filtered);
        let most = bound(m, threads, (&elf, &sites), Shape::default(), (64, true));
        peak_within(&format!("B-1 filtered in place mapped, threads {threads}"), most, || format!("{:?}", ndelta::decode_mapped_mut(&mut b, &sites, std::io::sink(), opts)));
        assert!(b == elf, "the base put back");
    }

    // The call-site layer's rows: an LSDA's ULEB128 rows that are the frame's words.
    let mut frame = zstd_rle_frame(256 << 20);
    frame.resize(frame.len().next_multiple_of(16), 0);
    let (mut table, mut last_end, mut pad) = (Vec::new(), 0u32, 0u32);
    for row in frame.as_chunks::<16>().0 {
        let w = |k: usize| u32::from_le_bytes(row[4 * k..4 * k + 4].try_into().unwrap());
        let start = last_end.wrapping_add(w(0));
        let landing = if w(2) == 0 { 0 } else if w(2) == pad.wrapping_neg() { pad } else { pad.wrapping_add(w(2)) };
        for v in [start, w(1), landing, w(3)] {
            varint(&mut table, u64::from(v));
        }
        last_end = start.wrapping_add(w(1));
        if landing != 0 {
            pad = landing;
        }
    }
    let mut except = vec![0xff, 0xff, 0x01];
    varint(&mut except, table.len() as u64);
    except.extend_from_slice(&table);
    // A CIE ("zLR", both pointers udata4) and an FDE naming the LSDA at the first section.
    let mut frames = Vec::new();
    let cie = [0u8, 0, 0, 0, 1, b'z', b'L', b'R', 0, 1, 1, 0, 2, 3, 3, 0];
    frames.extend_from_slice(&16u32.to_le_bytes());
    frames.extend_from_slice(&cie);
    let mut fde = (u32::try_from(frames.len()).unwrap() + 4).to_le_bytes().to_vec();
    for v in [0x40_0000u32, 0x100] {
        fde.extend_from_slice(&v.to_le_bytes());
    }
    fde.push(4);
    fde.extend_from_slice(&0x40_0040u32.to_le_bytes());
    fde.extend_from_slice(&[0, 0, 0]);
    frames.extend_from_slice(&u32::try_from(fde.len()).unwrap().to_le_bytes());
    frames.extend_from_slice(&fde);
    frames.extend_from_slice(&0u32.to_le_bytes());
    let base = elf_with(&[(".gcc_except_table", &except), (".eh_frame", &frames)]);
    assert!(!base.windows(4).any(|w| w == [0x28, 0xb5, 0x2f, 0xfd]), "no stream in the caller's base");
    let two = ndelta::encode_with(&[0u8; 2], &[0u8; 2], ndelta::Options::level(1).check(false).containers(false));
    let rows = one_archive_entry(frame.len(), 2, &zstd_scan(2, &two));
    let mut sites = vec![0x20u8, 14];
    varint(&mut sites, rows.len() as u64);
    sites.extend_from_slice(&rows);
    sites.extend_from_slice(&ndelta::encode_with(&base, b"", ndelta::Options::level(1).check(false).containers(false)));
    let r = within_contract("B-1 call-site rows", &base, &sites, Shape::default(), (64, m));
    assert!(r.is_err());

    // Two given versions joined across the frame's magic.
    let frame = zstd_rle_frame(256 << 20);
    let history = [ndelta::Version::Data(&frame[2..]), ndelta::Version::Data(&frame[..2])];
    let joined = [&[0x08u8, 2, 0, 0][..], &scan].concat();
    for threads in [1, 8] {
        let opts = ndelta::DecodeOptions::default().max_output(64).max_memory(Some(m)).threads(threads);
        let most = bound(m, threads, (&frame, &joined), Shape::default(), (64, false));
        peak_within(&format!("B-1 versions joined, threads {threads}"), most, || format!("{:?}", ndelta::decode_with(&history[..], &joined, opts)));
    }
}

/// Council round 7 (Sol M1, Neon M1): an xz piece of 4 MiB in blocks of one byte rebuilt on
/// several threads under a small `max_output` alone, and the same stream asked of
/// `ndelta_xz::encode_threads`: its blocks (20 bytes each in the stream at least) cannot fit the
/// limit, refused before a table of them (24 bytes a block on 64-bit targets, 96 MiB here).
#[cfg(feature = "xz")]
#[test]
fn xz_blocks_past_the_limit_take_no_table() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let plain = vec![0u8; 4 << 20];
    // Preset 0, no check, blocks of one byte (XzParams: preset, check, block size).
    let these = [0u8, 0, 1];
    let delta = pieces_delta(0, 1, &[(&plain, &these)], 2600);
    for threads in [2, 8] {
        let baseline = reset_peak();
        let r = ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(2600).threads(threads));
        let peak = peak_delta(baseline);
        eprintln!("xz blocks of one byte, threads {threads}: peak {peak}, {:?}", r.as_ref().map(Vec::len));
        assert_eq!(r, Err(ndelta::Error::Corrupt));
        assert!(peak < 3 * plain.len(), "decode on {threads} threads: peak {peak}");

        let params = ndelta_xz::Params { level: 0, extreme: false, check: ndelta_xz::checks::NONE, block_size: 1 };
        let baseline = reset_peak();
        let r = ndelta_xz::encode_threads(&plain, params, (threads, usize::MAX), 2600);
        let peak = peak_delta(baseline);
        eprintln!("encode_threads, threads {threads}: peak {peak}");
        assert_eq!(r, None);
        assert!(peak < 1 << 20, "encode_threads on {threads} threads: peak {peak}");
    }
}

/// Council round 8 (Sol M3): a block takes 22 bytes of the stream at least (20 in the blocks, two
/// of its index record), so 1 Mi blocks of one byte cannot fit a limit of 21 bytes a block: the
/// stream is refused before its index records (16 bytes a block) and the threads' table are
/// allocated. A stream that fits is the same under a limit of its own length, and refused under
/// one byte less. On a 32-bit target, Sol's own case.
#[cfg(feature = "xz")]
#[test]
fn xz_index_records_past_the_limit_take_no_table() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let params = ndelta_xz::Params { level: 0, extreme: false, check: ndelta_xz::checks::NONE, block_size: 1 };
    // Sol's case on a 32-bit target, where the records alone were past what a `Vec` holds (a
    // capacity overflow): 140 MiB in blocks of one byte, under 3,000,000,000 bytes or no limit.
    #[cfg(target_pointer_width = "32")]
    {
        let plain = vec![0u8; 140 << 20];
        for (threads, limit) in [(1, 3_000_000_000), (2, 3_000_000_000), (1, usize::MAX), (2, usize::MAX)] {
            assert_eq!(ndelta_xz::encode_threads(&plain, params, (threads, usize::MAX), limit), None);
        }
    }
    let plain = vec![0u8; 1 << 20];
    let limit = 21 * plain.len();
    for threads in [1, 2] {
        let baseline = reset_peak();
        let r = ndelta_xz::encode_threads(&plain, params, (threads, usize::MAX), limit);
        let peak = peak_delta(baseline);
        eprintln!("encode_threads, blocks of one byte, threads {threads}: peak {peak}");
        assert_eq!(r, None);
        assert!(peak < 1 << 20, "encode_threads on {threads} threads: peak {peak}");
    }
    let plain = &plain[..1000];
    for threads in [1, 2] {
        let whole = ndelta_xz::encode_threads(plain, params, (threads, usize::MAX), usize::MAX).unwrap();
        assert_eq!(ndelta_xz::encode_threads(plain, params, (threads, usize::MAX), whole.len()).as_ref(), Some(&whole));
        assert_eq!(ndelta_xz::encode_threads(plain, params, (threads, usize::MAX), whole.len() - 1), None);
    }
}

/// Council round 9 (Sol M1): a block takes 22 bytes of the stream and its check at least (54 with
/// SHA-256), so 8 Mi blocks of one byte with SHA-256 cannot fit a limit of 176 MiB, though they
/// fit 22 bytes a block: refused before the index records (128 MiB) and the threads' table
/// (192 MiB) are allocated and the blocks coded and held. Each check under a limit of a byte a
/// block less than its blocks take, on the direct API and in a container's rebuild. On a 32-bit
/// target, limits past what a `Vec` holds, where 40 Mi blocks with SHA-256 cannot be represented.
#[cfg(feature = "xz")]
#[test]
fn xz_blocks_past_the_limit_with_their_check_take_no_table() {
    use ndelta_xz::checks::{CRC32, CRC64, SHA256};
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let params = |check| ndelta_xz::Params { level: 0, extreme: false, check, block_size: 1 };
    let encoded_within = |label: &str, plain: &[u8], check, (threads, limit): (usize, usize), most: usize| {
        let baseline = reset_peak();
        let r = ndelta_xz::encode_threads(plain, params(check), (threads, usize::MAX), limit);
        let peak = peak_delta(baseline);
        eprintln!("{label}, check {check}, threads {threads}, limit {limit}: peak {peak}, {:?}", r.as_ref().map(Vec::len));
        assert_eq!(r, None, "{label}, check {check}, threads {threads}, limit {limit}");
        assert!(peak < most, "{label}, check {check}, threads {threads}, limit {limit}: peak {peak}");
    };
    // Sol's case: 8 MiB in blocks of one byte, SHA-256, a limit of 176 MiB.
    let plain = vec![0u8; 8 << 20];
    for threads in [1, 2] {
        encoded_within("Sol's case", &plain, SHA256, (threads, 176 << 20), 1 << 20);
    }
    // Each check: 1 Mi blocks of one byte under a byte a block less than they take.
    let plain = &plain[..1 << 20];
    for (check, floor) in [(CRC32, 26), (CRC64, 30), (SHA256, 54)] {
        for threads in [1, 2] {
            encoded_within("1 Mi blocks", plain, check, (threads, (floor - 1) * plain.len()), 1 << 20);
        }
    }
    // A container's rebuild of the same stream, SHA-256 (XzParams: preset, check, block size).
    let new_len = 53 * plain.len();
    let delta = pieces_delta(0, 1, &[(plain, &[0, SHA256, 1])], new_len);
    for threads in [2, 8] {
        let baseline = reset_peak();
        let r = ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(new_len).threads(threads));
        let peak = peak_delta(baseline);
        eprintln!("container, SHA-256, threads {threads}: peak {peak}, {:?}", r.as_ref().map(Vec::len));
        assert_eq!(r, Err(ndelta::Error::Corrupt));
        // The piece's text and the core decoder's own (about 2 MiB).
        assert!(peak < plain.len() + (3 << 20), "container on {threads} threads: peak {peak}");
    }
    // 40 Mi blocks with SHA-256 take over 2 GiB (`isize::MAX`), within 22 bytes a block of it.
    #[cfg(target_pointer_width = "32")]
    {
        let plain = vec![0u8; 40 << 20];
        for (threads, limit) in [(1, usize::MAX), (2, usize::MAX), (1, 3_000_000_000), (2, 3_000_000_000)] {
            encoded_within("32-bit", &plain, SHA256, (threads, limit), 1 << 20);
        }
    }
}

/// Council round 10 (Sol M1): a block of at most 5 bytes is stored, its LZMA2 data 4 bytes more
/// than its text, so a block of 5 bytes with SHA-256 takes 58 bytes of the stream (a header of 12,
/// data of 9 padded to 12, the check of 32, its index record of 2), more than the floor of 54 for
/// every length: 8 Mi such blocks cannot fit a limit of 432 MiB, and are refused before the index
/// records (128 MiB) and the threads' table (192 MiB) are allocated and the blocks coded and held.
/// Each check under a limit of a byte a block less than its blocks of 5 bytes take, blocks of 64
/// bytes (coded: 12 bytes of data at least) with SHA-256, on the direct API and in a container's
/// rebuild. On a 32-bit target, Sol's case past what a `Vec` holds: 37 Mi blocks of 5 bytes with
/// SHA-256, within 54 bytes a block of `isize::MAX`.
#[cfg(feature = "xz")]
#[test]
fn xz_blocks_past_the_limit_by_their_length_take_no_table() {
    use ndelta_xz::checks::{CRC32, CRC64, NONE, SHA256};
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let encoded_within = |label: &str, plain: &[u8], (check, block_size): (u8, u64), (threads, limit): (usize, usize)| {
        let params = ndelta_xz::Params { level: 0, extreme: false, check, block_size };
        let baseline = reset_peak();
        let r = ndelta_xz::encode_threads(plain, params, (threads, usize::MAX), limit);
        let peak = peak_delta(baseline);
        eprintln!("{label}, check {check}, blocks of {block_size}, threads {threads}, limit {limit}: peak {peak}, {:?}", r.as_ref().map(Vec::len));
        assert_eq!(r, None, "{label}, check {check}, threads {threads}, limit {limit}");
        assert!(peak < 1 << 20, "{label}, check {check}, threads {threads}, limit {limit}: peak {peak}");
    };
    // Sol's case: 40 MiB in blocks of 5 bytes, SHA-256, a limit of 432 MiB.
    let plain = vec![0u8; 40 << 20];
    for threads in [1, 2] {
        encoded_within("Sol's case", &plain, (SHA256, 5), (threads, 432 << 20));
    }
    // Each check: 1 Mi blocks of 5 bytes under a byte a block less than they take.
    let fives = &plain[..5 << 20];
    for (check, takes) in [(NONE, 26), (CRC32, 30), (CRC64, 34), (SHA256, 58)] {
        for threads in [1, 2] {
            encoded_within("1 Mi blocks of 5 bytes", fives, (check, 5), (threads, (takes - 1) * (1 << 20)));
        }
    }
    // Blocks of 64 bytes: 256 Ki of them, a header of 12, data of 12 at least, SHA-256, a record of 2.
    for threads in [1, 2] {
        encoded_within("256 Ki blocks of 64 bytes", &plain[..16 << 20], (SHA256, 64), (threads, 57 << 18));
    }
    // A container's rebuild of 1 Mi blocks of 5 bytes, SHA-256 (XzParams: preset, check, block size).
    let new_len = 57 << 20;
    let delta = pieces_delta(0, 1, &[(fives, &[0, SHA256, 5])], new_len);
    for threads in [2, 8] {
        let baseline = reset_peak();
        let r = ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(new_len).threads(threads));
        let peak = peak_delta(baseline);
        eprintln!("container, blocks of 5 bytes, SHA-256, threads {threads}: peak {peak}, {:?}", r.as_ref().map(Vec::len));
        assert_eq!(r, Err(ndelta::Error::Corrupt));
        // The piece's text and the core decoder's own (about 2 MiB).
        assert!(peak < fives.len() + (3 << 20), "container on {threads} threads: peak {peak}");
    }
    #[cfg(target_pointer_width = "32")]
    {
        drop(plain);
        let plain = vec![0u8; 185 << 20];
        for (threads, limit) in [(1, usize::MAX), (2, usize::MAX), (1, 3_000_000_000), (2, 3_000_000_000)] {
            encoded_within("32-bit", &plain, (SHA256, 5), (threads, limit));
        }
    }
}

/// Council round 11: the least of a stream counted what its blocks take at the least of a coded
/// chunk of 11 bytes, a header of 12 for every block and none of the stream's own bytes. A coded
/// first chunk is 12 bytes at least (Neon M1: the range coder shifts once after its first literal,
/// before its flush of 5), so a block of 9 bytes or more with SHA-256 takes 62 bytes, not 58; the
/// stream's header, index (its indicator, the blocks' count and its CRC) and footer take 29 bytes
/// and the count's (Sol M1); a block of 128 bytes or more has a header of 16 at least, its sizes
/// two bytes each on both of its paths (Sol M1). Streams past the limit by those bytes alone are
/// refused before the index records and the threads' table are allocated and the blocks coded:
/// Sol's 8 Mi blocks of 5 bytes under 58 bytes a block, Neon's 8 Mi blocks of 9 bytes under 58 and
/// 62 bytes a block less 1 MiB, each check under a byte a block less than blocks of 9 bytes take
/// and under exactly what they take, blocks of 128 bytes with SHA-256 under 62 and 66 bytes a
/// block, a container's rebuild of blocks of 9 bytes; on a 32-bit target, Neon's 35 Mi blocks of
/// 9 bytes with SHA-256, within 58 bytes a block of `isize::MAX`.
#[cfg(feature = "xz")]
#[test]
fn xz_streams_past_the_limit_by_their_own_bytes_take_no_table() {
    use ndelta_xz::checks::{CRC32, CRC64, NONE, SHA256};
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let encoded_within = |label: &str, plain: &[u8], (check, block_size): (u8, u64), (threads, limit): (usize, usize)| {
        let params = ndelta_xz::Params { level: 0, extreme: false, check, block_size };
        let baseline = reset_peak();
        let r = ndelta_xz::encode_threads(plain, params, (threads, usize::MAX), limit);
        let peak = peak_delta(baseline);
        eprintln!("{label}, check {check}, blocks of {block_size}, threads {threads}, limit {limit}: peak {peak}, {:?}", r.as_ref().map(Vec::len));
        assert_eq!(r, None, "{label}, check {check}, threads {threads}, limit {limit}");
        assert!(peak < 1 << 20, "{label}, check {check}, threads {threads}, limit {limit}: peak {peak}");
    };
    let plain = vec![0u8; 128 << 20];
    for threads in [1, 2] {
        // Sol's case: 8 Mi blocks of 5 bytes with SHA-256 take 464 MiB, and the stream 36 bytes more.
        encoded_within("8 Mi blocks of 5 bytes", &plain[..40 << 20], (SHA256, 5), (threads, 464 << 20));
        // Neon's case: 8 Mi blocks of 9 bytes with SHA-256 take 496 MiB.
        for limit in [464 << 20, 495 << 20] {
            encoded_within("8 Mi blocks of 9 bytes", &plain[..72 << 20], (SHA256, 9), (threads, limit));
        }
        // Each check: 1 Mi blocks of 9 bytes under a byte a block less than they take, and under
        // what they take without the stream's own bytes.
        for (check, takes) in [(NONE, 30), (CRC32, 34), (CRC64, 38), (SHA256, 62)] {
            for limit in [(takes - 1) << 20, takes << 20] {
                encoded_within("1 Mi blocks of 9 bytes", &plain[..9 << 20], (check, 9), (threads, limit));
            }
        }
        // Sol's case: 1 Mi blocks of 128 bytes with SHA-256 take 67 MiB (a header of 16).
        for limit in [62 << 20, 66 << 20] {
            encoded_within("1 Mi blocks of 128 bytes", &plain, (SHA256, 128), (threads, limit));
        }
    }
    // Neon's container: a rebuild of 1 Mi blocks of 9 bytes with SHA-256 under 61 MiB.
    let nines = &plain[..9 << 20];
    let new_len = 61 << 20;
    let delta = pieces_delta(0, 1, &[(nines, &[0, SHA256, 9])], new_len);
    for threads in [2, 8] {
        let baseline = reset_peak();
        let r = ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(new_len).threads(threads));
        let peak = peak_delta(baseline);
        eprintln!("container, blocks of 9 bytes, SHA-256, threads {threads}: peak {peak}, {:?}", r.as_ref().map(Vec::len));
        assert_eq!(r, Err(ndelta::Error::Corrupt));
        // The piece's text and the core decoder's own (about 2 MiB).
        assert!(peak < nines.len() + (3 << 20), "container on {threads} threads: peak {peak}");
    }
    #[cfg(target_pointer_width = "32")]
    {
        drop(plain);
        let plain = vec![0u8; 315 << 20];
        for (threads, limit) in [(1, usize::MAX), (2, usize::MAX), (1, 3_000_000_000), (2, 3_000_000_000)] {
            encoded_within("32-bit", &plain, (SHA256, 9), (threads, limit));
        }
    }
}

/// Council round 11 (Neon M1): on a 32-bit target, a stream whose least fits `isize::MAX` but
/// whose blocks take more, under a limit past it (`usize::MAX`, plain `encode`, or 3,000,000,000),
/// had every block coded and held on the threads, past what a `Vec` holds, then its assembly
/// overflowed a `Vec`'s capacity (or ran out of memory). The limit is at most `isize::MAX`, so
/// the threads stop once the blocks coded with the least of the rest are past it: 34,636,832
/// blocks of 13 bytes with SHA-256 take 62 bytes each at least (zeros: exactly that), the stream
/// 2,147,483,617 bytes, 30 under `isize::MAX`; the first 256 blocks are noise, stored in 17
/// bytes, 4 bytes more each.
#[cfg(all(feature = "xz", target_pointer_width = "32"))]
#[test]
fn xz_streams_past_what_a_vec_holds_stop_the_threads() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let count = (isize::MAX.unsigned_abs() - 33) / 62;
    let mut plain = vec![0u8; count * 13];
    let mut x = 0x2545_f491_4f6c_dd1d_u64;
    for b in &mut plain[..256 * 13] {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = x.to_le_bytes()[5];
    }
    let params = ndelta_xz::Params { level: 0, extreme: false, check: ndelta_xz::checks::SHA256, block_size: 13 };
    for limit in [usize::MAX, 3_000_000_000] {
        let baseline = reset_peak();
        let r = ndelta_xz::encode_threads(&plain, params, (2, usize::MAX), limit);
        let peak = peak_delta(baseline);
        eprintln!("{count} blocks of 13 bytes, SHA-256, limit {limit}: peak {peak}, {:?}", r.as_ref().map(Vec::len));
        assert_eq!(r, None, "limit {limit}");
        // The index records' table and the threads' (16 and 12 bytes a block), the two threads'
        // encoders (about 1.2 MiB each) and the few blocks coded before the threads stop.
        assert!(peak < count * 28 + (4 << 20), "limit {limit}: peak {peak}");
    }
}

/// Council round 27 (Astra F2): streaming Filter 8 must charge its live page-hash cache (including
/// map overhead) against `max_memory` deterministically across thread counts, and on signature
/// validation refusal must clear the cache and prevent further hash accumulation while inner
/// validation finishes. Unlike `streamed_within`, this checks the strict incremental streaming
/// bound without adding `room(out)`.
#[test]
#[allow(clippy::too_many_lines)]
fn contract_holds_for_streaming_filter8_hashes() {
    const SEG_LOG: u64 = 19;
    const SEG: usize = 1 << SEG_LOG;
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let write_varint = |out: &mut Vec<u8>, mut v: u64| loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    };
    // Astra F2's 21-byte fast-layout body: emits one literal byte (`0x00` or `0x01`) then copies
    // at distance 1 to fill a 512 KiB segment (`log = 19`).
    let fast_zero: [u8; 21] = [
        0x07, 0xff, 0x00, 0x01, 0x07, 0xff, 0x01, 0x88, 0x01, 0x07, 0xff, 0x02, 0x97, 0x01, 0x07,
        0xff, 0x01, 0x01, 0x55, 0x01, 0x20,
    ];
    let mut fast_ones = fast_zero;
    fast_ones[2] = 0x01;

    let build_f8_fast = |tables: &[(u64, u64, u64, u64)], segs: usize, ones_first: bool| -> (Vec<u8>, usize) {
        let total = segs * SEG;
        let mut d = vec![0x20u8, 8];
        write_varint(&mut d, tables.len() as u64);
        for &(start, limit, gap, page_log) in tables {
            for v in [start, limit, gap, page_log] {
                write_varint(&mut d, v);
            }
        }
        let diff = i64::try_from(total).unwrap();
        write_varint(&mut d, ((diff << 1) ^ (diff >> 63)).cast_unsigned() << 4 | 2 << 2 | 0b10);
        write_varint(&mut d, SEG_LOG);
        for k in 0..segs {
            d.push(0x00); // cursor = 0
            d.push(0x57); // (21 << 2) | 3 (LAYOUT_FAST)
            d.extend_from_slice(if ones_first && k == 0 { &fast_ones } else { &fast_zero });
        }
        (d, total)
    };

    // 1. Valid large-table witness: on 64-bit, Astra's exact 8 GiB (2^33) table with 16,513
    // 512 KiB segments under `max_memory(1 MiB)` (~380 KB delta; 67 MiB raw hashes unfixed).
    // On 32-bit, a 256 MiB table under `max_memory(64 KiB)`.
    #[cfg(target_pointer_width = "64")]
    let (valid_delta, valid_total, valid_m) = {
        let (d, t) = build_f8_fast(&[(0, 1u64 << 33, 0, 12)], 16_384 + 128 + 1, false);
        (d, t, 1usize << 20)
    };
    #[cfg(target_pointer_width = "32")]
    let (valid_delta, valid_total, valid_m) = {
        let (d, t) = build_f8_fast(&[(0, 256u64 << 20, 0, 12)], 512 + 4 + 1, false);
        (d, t, 64usize << 10)
    };

    for threads in [1usize, 2, 8] {
        let opts = ndelta::DecodeOptions::default()
            .max_output(valid_total)
            .max_memory(Some(valid_m))
            .threads(threads)
            .stream_ahead(Some(0));
        let baseline = reset_peak();
        let err_stream = ndelta::decode_stream_mut(&mut [], &valid_delta[..], std::io::sink(), opts)
            .expect_err("valid large-table Filter 8 stream must hit TooLarge");
        let peak_stream = peak_delta(baseline);
        assert_eq!(err_stream.get_ref().and_then(|e| e.downcast_ref::<ndelta::Error>()), Some(&ndelta::Error::TooLarge));
        let most = valid_m + threads * W + 67 * valid_delta.len() + (3 * threads + 2) * room(SEG);
        eprintln!(
            "F2 valid large-table stream ({} B delta): threads {threads}, max_memory {valid_m}: peak {peak_stream}, bound {most}",
            valid_delta.len()
        );
        assert!(peak_stream <= most, "F2 valid stream ({threads} threads): peak {peak_stream} > {most}");

        let baseline = reset_peak();
        let err_mapped = ndelta::decode_mapped_mut(&mut [], &valid_delta, std::io::sink(), opts)
            .expect_err("valid large-table Filter 8 mapped must hit TooLarge");
        let peak_mapped = peak_delta(baseline);
        assert_eq!(err_mapped.get_ref().and_then(|e| e.downcast_ref::<ndelta::Error>()), Some(&ndelta::Error::TooLarge));
        assert!(peak_mapped <= most, "F2 valid mapped ({threads} threads): peak {peak_mapped} > {most}");
    }

    // 2. Refusal witness: table 0 `(0, 1, 0, 12)` refuses on segment 0's non-zero slot `[1..33)`,
    // followed by a 256 MiB table (65,536 pages -> ~6.9 MiB live BTreeMap unfixed). After refusal
    // the cache stays empty, inner validation finishes and reports `Corrupt` across all thread
    // counts, and peak heap stays well below both the streaming bound and the unfixed hash map.
    let (refuse_delta, refuse_total) = build_f8_fast(
        &[(0, 1, 0, 12), (SEG as u64, 256u64 << 20, 0, 12)],
        1 + 512 + 4,
        true,
    );
    let refuse_m = 1usize << 20;
    for threads in [1usize, 2, 8] {
        let opts = ndelta::DecodeOptions::default()
            .max_output(refuse_total)
            .max_memory(Some(refuse_m))
            .threads(threads)
            .stream_ahead(Some(0));
        let baseline = reset_peak();
        let err = ndelta::decode_stream_mut(&mut [], &refuse_delta[..], std::io::sink(), opts)
            .expect_err("refusal witness must return Corrupt");
        let peak = peak_delta(baseline);
        assert_eq!(err.get_ref().and_then(|e| e.downcast_ref::<ndelta::Error>()), Some(&ndelta::Error::Corrupt));
        let most = refuse_m + threads * W + 67 * refuse_delta.len() + (3 * threads + 2) * room(SEG);
        eprintln!(
            "F2 refusal stream ({} B delta): threads {threads}, max_memory {refuse_m}: peak {peak}, bound {most}",
            refuse_delta.len()
        );
        assert!(peak <= most, "F2 refusal ({threads} threads): peak {peak} > {most}");
        assert!(peak < 4 << 20, "F2 refusal ({threads} threads): peak {peak} accumulated post-refusal hashes");
    }

    // 3. Valid small control: 2-segment signed stream (table = 1 segment = 128 pages -> 16,896 B)
    // succeeds under `max_memory(64 KiB)` identically across thread counts and matches `decode`.
    let (ctrl_delta, ctrl_total) = build_f8_fast(&[(0, SEG as u64, 0, 12)], 2, false);
    let expected = ndelta::decode(b"", &ctrl_delta).unwrap();
    for threads in [1usize, 2, 8] {
        let opts = ndelta::DecodeOptions::default()
            .max_output(ctrl_total)
            .max_memory(Some(64 << 10))
            .threads(threads)
            .stream_ahead(Some(0));
        let mut out = Vec::new();
        let n = ndelta::decode_stream_mut(&mut [], &ctrl_delta[..], &mut out, opts).unwrap();
        assert_eq!(n, ctrl_total as u64);
        assert_eq!(out, expected);
    }
}
