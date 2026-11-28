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
        let live = if new_size >= layout.size() {
            let diff = new_size - layout.size();
            LIVE_BYTES.fetch_add(diff, Ordering::Relaxed) + diff
        } else {
            let diff = layout.size() - new_size;
            LIVE_BYTES.fetch_sub(diff, Ordering::Relaxed) - diff
        };
        record_live(live);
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

#[test]
fn container_max_output_bounds_heap_allocations() {
    let _guard = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // Path A: 18-byte container delta with small new_len and inner 128 MiB L0 delta (or forged
    // manifest plain/corrections lengths). Must reject with < 64 KiB allocated.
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
        let before = ALLOCATED_BYTES.load(Ordering::Relaxed);
        let r = ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(64).threads(1));
        let used = ALLOCATED_BYTES.load(Ordering::Relaxed) - before;
        assert_eq!(r, Err(ndelta::Error::TooLarge), "flags={flags} new_len={new_len} plain={plain} corr={corr}");
        assert!(
            used < 64 << 10,
            "Path A allocated {used} bytes under max_output(64) for flags={flags} new_len={new_len} plain={plain} corr={corr}"
        );
    }

    // Kind::Xz (flags = 0) and Kind::Zstd (flags = 64) expansion bombs: 20- and 22-byte deltas
    // claiming 12-180 MiB of plain text under small max_output must reject with TooLarge and
    // < 64 KiB allocated before allocating the inner buffer.
    let bomb_cases: &[(&str, u64, u64, u64, u64, u64)] = &[
        #[cfg(feature = "xz")]
        ("xz-20B", 0, 1, 64, 12 << 20, 3),
        #[cfg(feature = "xz")]
        ("xz-22B", 0, 1, 2600, 180 << 20, 3),
        #[cfg(feature = "zstd")]
        ("zstd-22B", 64, 9, 2600, 80 << 20, 2),
    ];
    for &(label, flags, kind, new_len, plain, extra) in bomb_cases {
        let mut inner = vec![0x50];
        varint(&mut inner, (plain + extra) << 1);
        inner.extend_from_slice(&[0x00, 0x00, 0x03, 0x01]);
        let mut delta = vec![0x40];
        varint(&mut delta, flags);
        for v in [new_len, 1, 0, kind, plain, extra] {
            varint(&mut delta, v);
        }
        delta.extend_from_slice(&inner);
        let before = ALLOCATED_BYTES.load(Ordering::Relaxed);
        let r = ndelta::decode_with(b"", &delta, ndelta::DecodeOptions::default().max_output(usize::try_from(new_len).unwrap()).threads(1));
        let used = ALLOCATED_BYTES.load(Ordering::Relaxed) - before;
        assert_eq!(r, Err(ndelta::Error::TooLarge), "{label}");
        assert!(used < 64 << 10, "{label} allocated {used} bytes under max_output({new_len})");
    }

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
        let used = ALLOCATED_BYTES.load(Ordering::Relaxed) - before;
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
            let used = ALLOCATED_BYTES.load(Ordering::Relaxed) - before;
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
