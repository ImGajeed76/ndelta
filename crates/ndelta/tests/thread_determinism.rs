//! Encode worker counts must not change delta bytes: the plan is cut for a fixed number of
//! logical jobs (thread policy D, core round 36), so 1 to 16 workers write the same delta, and it
//! decodes back.

#![cfg(feature = "std")]

const THREADS: [usize; 3] = [1, 2, 8];
// Bound memory even when several guards are enabled under a parallel test harness.
static CASE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn assert_bytes_eq(got: &[u8], want: &[u8], context: &str) {
    if got == want {
        return;
    }
    let at = got.iter().zip(want).position(|(a, b)| a != b).unwrap_or(got.len().min(want.len()));
    let got_slice = &got[at..got.len().min(at + 16)];
    let want_slice = &want[at..want.len().min(at + 16)];
    panic!(
        "{context}: bytes differ at offset {at} (got {} B, want {} B; got {got_slice:02x?}, want {want_slice:02x?})",
        got.len(),
        want.len()
    );
}

fn check(name: &str, base: &[u8], new: &[u8]) {
    let _case = CASE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let start = std::time::Instant::now();
    let mut differences = Vec::new();
    for level in 0..=6 {
        let options = ndelta::Options::level(level).threads(THREADS[0]);
        let reference = ndelta::encode_with(base, new, options);
        assert_bytes_eq(
            &ndelta::decode(base, &reference).expect("decode"),
            new,
            &format!("{name}: level {level} round trip"),
        );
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
fn text_windows() {
    let base = text((2 << 20) + 257);
    let new = edits(&base, 257);
    check("text windows", &base, &new);
}

// core r32; L3 uses 1 MiB segments, higher levels also try whole bodies.
// At L0 this also guards exec r64's raw whole/segmented framing.
#[test]
fn binary_segments() {
    let base = binary((2 << 20) + 257);
    let new = edits(&base, 8191);
    check("binary segments", &base, &new);
}

// exec r64: a few operations compete with the coded body at L2. Two distant edits
// avoid the small-splice shortcut without adding a large literal workload.
#[test]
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
fn container_probe() {
    let mut base = text((1 << 20) + 257);
    base[..512 << 10].fill(b'a');
    let new = edits(&base, 8191);
    check("container probe", &pdf(&base), &pdf(&new));
}

/// Level-0 raw framing (`encode_raw`) cuts segments from `RAW_PLAN_JOBS`, not the worker count:
/// heavily changed text above 2 MiB makes `work_threads` ask for >1 job so `split` depends on the
/// plan, not on `threads`.
#[test]
fn raw_split_plan() {
    let _case = CASE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let base = text((2 << 20) + 257);
    let mut new = Vec::with_capacity(base.len());
    for row in 0.. {
        new.extend_from_slice(format!("entry {row:08}: alpha=beta; active=false; score={}\n", (row * 13) % 991).as_bytes());
        if new.len() >= base.len() {
            new.truncate(base.len());
            break;
        }
    }
    let reference = ndelta::encode_with(&base, &new, ndelta::Options::level(0).threads(1));
    assert_bytes_eq(&ndelta::decode(&base, &reference).expect("decode"), &new, "raw_split_plan round trip");
    for threads in [2, 8] {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(0).threads(threads));
        assert_bytes_eq(&delta, &reference, &format!("raw_split_plan threads={threads}"));
    }
}

/// Level-3 self-repeating binary input with > `SEGMENTS_PER_THREAD` segments (9 MiB > 8 MiB with
/// raised `self_stream_max`): `binary_segments`'s `one_stream` join margin must use `plan`, not
/// `threads`, so 1 and 8 threads make the same join decision.
#[test]
fn binary_one_stream_margin() {
    static LIMITS: ndelta::Limits = ndelta::Limits::new().self_stream_max(Some(16 << 20));
    let _case = CASE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    // 9 segments of 1 MiB each: mostly identical 64 KiB blocks so `self_share >= 10%` and
    // `one_stream` is true at level 3, with a few per-segment edits so one-stream beats
    // segments slightly when unpenalized (parallel == 1) and is sensitive to `parallel > 1`.
    let base = binary(1 << 16);
    let mut new = Vec::with_capacity((8 << 20) + (1 << 19));
    let mut state = 0xfeed_face_cafe_babe_u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut chunk = binary(1 << 16);
    while new.len() < (8 << 20) + (1 << 19) {
        let at = new.len();
        if (at >> 16) % 4 == 0 {
            new.extend_from_slice(&chunk);
        } else {
            // Mix copied prefix with fresh noise so one-stream vs segmented stays close.
            let mut block = chunk.clone();
            for b in block.iter_mut().step_by(97) {
                *b ^= (next() & 0xff) as u8;
            }
            new.extend_from_slice(&block);
        }
        chunk[0] ^= 1;
    }
    new.truncate((8 << 20) + (1 << 19));
    let options = ndelta::Options::level(3).limits(&LIMITS);
    let reference = ndelta::encode_with(&base, &new, options.threads(1));
    assert_bytes_eq(&ndelta::decode(&base, &reference).expect("decode"), &new, "binary_one_stream_margin round trip");
    let parallel = ndelta::encode_with(&base, &new, options.threads(8));
    assert_bytes_eq(&parallel, &reference, "binary_one_stream_margin threads=8");
}

/// Streamed encodes of a base larger than the stream's base window: the rounds (their segments,
/// the window they place) come from the plan, not the workers (core round 33). Uses small
/// `Limits` (64 KiB segments, 1 MiB base window) so a 4 MiB base and 2 MiB new take the exact
/// same windowed `Placer` path in <1 s on every commit.
#[test]
fn streaming_rounds() {
    static LIMITS: ndelta::Limits = ndelta::Limits::new()
        .stream_segment_log(16)
        .stream_window(Some(1 << 20));
    let _case = CASE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let base = binary(4 << 20);
    let mut new = Vec::with_capacity(2 << 20);
    let mut x = 0x2545_f491_4f6c_dd1du64;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    // Base slices out of order, edited every few KiB, with new bytes between them.
    while new.len() < (2 << 20) {
        let at = usize::try_from(next() % (3 << 20)).expect("fits");
        let len = (64 << 10) + usize::try_from(next() % (192 << 10)).expect("fits");
        let start = new.len();
        new.extend_from_slice(&base[at..at + len]);
        for k in (start..new.len()).step_by(4093) {
            new[k] ^= 0x5a;
        }
        new.extend((0..512).flat_map(|_| next().to_le_bytes()));
    }
    new.truncate(2 << 20);
    let mut differences = Vec::new();
    for level in [1, 3] {
        let encode = |threads| {
            let mut delta = Vec::new();
            ndelta::encode_stream(
                &base,
                &new[..],
                new.len() as u64,
                &mut delta,
                ndelta::Options::level(level).threads(threads).limits(&LIMITS),
            )
            .expect("encode");
            delta
        };
        let reference = encode(1);
        let parallel = encode(8);
        if parallel != reference {
            differences.push((level, reference.len(), parallel.len()));
        }
        let mut back = Vec::new();
        ndelta::decode_stream(&base, &reference[..], &mut back, ndelta::DecodeOptions::default()).expect("decode");
        assert_bytes_eq(&back, &new, &format!("streaming_rounds level {level}: round trip"));
    }
    assert!(differences.is_empty(), "streaming_rounds: (level, one worker, eight) {differences:?}");
}
