//! Encode worker counts must not change delta bytes.

#![cfg(feature = "std")]

const THREADS: [usize; 4] = [1, 2, 3, 8];
// Bound memory even when several guards are enabled under a parallel test harness.
static CASE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn check(name: &str, base: &[u8], new: &[u8]) {
    let _case = CASE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let start = std::time::Instant::now();
    let mut differences = Vec::new();
    for level in 0..=6 {
        let options = ndelta::Options::level(level).threads(THREADS[0]);
        let reference = ndelta::encode_with(base, new, options);
        for threads in THREADS.into_iter().skip(1) {
            let delta = ndelta::encode_with(base, new, options.threads(threads));
            if delta != reference {
                differences.push((level, threads, reference.len(), delta.len()));
            }
        }
    }
    eprintln!("{name}: {:?}", start.elapsed());
    assert!(differences.is_empty(), "{name}: (level, threads, serial bytes, parallel bytes) {differences:?}");
}

fn text(len: usize) -> Vec<u8> {
    let mut data = Vec::with_capacity(len);
    for row in 0.. {
        data.extend_from_slice(format!("record {row:08}: name=value; enabled=true; count={}\n", row % 997).as_bytes());
        if data.len() >= len {
            data.truncate(len);
            return data;
        }
    }
    unreachable!()
}

fn binary(len: usize) -> Vec<u8> {
    let mut state = 0x1234_5678_9abc_def0u64;
    let mut data = Vec::with_capacity(len);
    while data.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        data.extend_from_slice(&state.to_le_bytes());
    }
    data.truncate(len);
    data
}

fn edits(base: &[u8], stride: usize) -> Vec<u8> {
    let mut new = base.to_vec();
    for at in (127..new.len()).step_by(stride) {
        new[at] ^= 1;
    }
    new
}

// core r32 (windows/joins); keep the input above two 1 MiB parse windows.
#[test]
#[ignore = "core r32: canonical text windows and joins"]
fn text_windows() {
    let base = text((2 << 20) + 257);
    let new = edits(&base, 257);
    check("text windows", &base, &new);
}

// core r32; L3 uses 1 MiB segments, higher levels also try whole bodies.
// At L0 this also guards exec r64's raw whole/segmented framing.
#[test]
#[ignore = "core r32 and exec r64: canonical binary and raw plans"]
fn binary_segments() {
    let base = binary((2 << 20) + 257);
    let new = edits(&base, 8191);
    check("binary segments", &base, &new);
}

// exec r64: a few operations compete with the coded body at L2. Two distant edits
// avoid the small-splice shortcut without adding a large literal workload.
#[test]
#[ignore = "exec r64: canonical L2 raw alternative"]
fn raw_alternative() {
    let base = binary((2 << 20) + 257);
    let mut new = base.clone();
    new[127] ^= 1;
    let last = new.len() - 129;
    new[last] ^= 1;
    check("L2 raw alternative", &base, &new);
}

// core r32: L4's own body is stable, but its cap-triggered L3 fallback uses
// different windows with several workers (codex-speed r10). Keep it above 2 MiB.
#[test]
#[ignore = "core r32: canonical lower-body fallbacks"]
fn lower_body_fallbacks() {
    let mut base = binary((2 << 20) + 257);
    for (at, byte) in base.iter_mut().enumerate() {
        *byte = if at % 64 == 63 { b'\n' } else { b'a' + *byte % 26 };
    }
    let new = edits(&base, 257);
    check("lower-body fallbacks", &base, &new);
}

#[cfg(feature = "containers")]
fn zlib(plain: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x9c];
    out.extend(ndelta_deflate::zlib::deflate(plain, ndelta_deflate::zlib::Settings::default()));
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in plain {
        a = (a + u32::from(byte)) % 65521;
        b = (b + a) % 65521;
    }
    out.extend_from_slice(&((b << 16) | a).to_be_bytes());
    out
}

#[cfg(feature = "containers")]
fn pdf(plain: &[u8]) -> Vec<u8> {
    let data = zlib(plain);
    let mut out = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n".to_vec();
    out.extend_from_slice(format!("2 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n", data.len()).as_bytes());
    out.extend_from_slice(&data);
    out.extend_from_slice(b"\nendstream\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n");
    out
}

// hist's container-probe fix following codex-speed r8: above the existing 512 KiB
// probe floor, with different match-search work in the prefix and suffix. Use the
// library's own zlib writer in a minimal PDF (as in golden.rs), so the scanner
// recognizes it and the recipe finder can reproduce the stream exactly.
#[cfg(feature = "containers")]
#[test]
#[ignore = "hist: canonical container probe, budget and model work (codex-speed r8)"]
fn container_probe() {
    let mut base = text((1 << 20) + 257);
    base[..512 << 10].fill(b'a');
    let new = edits(&base, 8191);
    check("container probe", &pdf(&base), &pdf(&new));
}

/// Streamed encodes of a base larger than the stream's base window: the rounds (their segments,
/// the window they place) come from the plan, not the workers (core round 33). Real windows are
/// 2 GiB; with the knobs build's `NDT_STREAMWIN` / `NDT_STREAMROUNDS` small (16 MiB, 1), a 96 MiB
/// base takes the same located, windowed path. Run with them set and `NDT_PLAN` 1 or 2.
#[cfg(feature = "knobs")]
#[test]
#[ignore = "core r33: streaming rounds from the plan; set NDT_STREAMWIN=16777216 NDT_STREAMROUNDS=1"]
fn streaming_rounds() {
    let _case = CASE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let base = binary(96 << 20);
    let mut new = Vec::with_capacity(40 << 20);
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    // Base slices out of order, edited every few KiB, with new bytes between them.
    while new.len() < 40 << 20 {
        let at = usize::try_from(next() % (90 << 20)).expect("fits");
        let len = (1 << 20) + usize::try_from(next() % (3 << 20)).expect("fits");
        let start = new.len();
        new.extend_from_slice(&base[at..at + len]);
        for k in (start..new.len()).step_by(4093) {
            new[k] ^= 0x5a;
        }
        new.extend((0..512).flat_map(|_| next().to_le_bytes()));
    }
    new.truncate(40 << 20);
    let mut differences = Vec::new();
    for level in [1, 3] {
        let encode = |threads| {
            let mut delta = Vec::new();
            ndelta::encode_stream(&base, &new[..], new.len() as u64, &mut delta, ndelta::Options::level(level).threads(threads)).expect("encode");
            delta
        };
        let reference = encode(1);
        let parallel = encode(8);
        if parallel != reference {
            differences.push((level, reference.len(), parallel.len()));
        }
        let mut back = Vec::new();
        ndelta::decode_stream(&base, &reference[..], &mut back, ndelta::DecodeOptions::default()).expect("decode");
        assert!(back == new, "level {level}: round trip");
    }
    assert!(differences.is_empty(), "streaming_rounds: (level, one worker, eight) {differences:?}");
}
