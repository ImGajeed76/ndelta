//! Real deflate streams from preflate-rs's samples (`tests/preflate-samples`, Apache-2.0):
//! every stream in them must come back bit for bit from its plain text and the corrections.
//! With `NDELTA_PREFLATE_SAMPLES` naming a directory (all of preflate-rs's `samples/`), its
//! files are checked too.
#![allow(clippy::unwrap_used, missing_docs, clippy::print_stderr)]

use ndelta_deflate::correct::{corrections, rebuild};
use ndelta_deflate::inflate::inflate;

/// Where raw deflate streams start in `data`: the whole of a `.deflate` file, else after gzip
/// headers, zip local headers (method 8) and zlib headers, wherever they inflate.
fn streams(name: &str, data: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let take = |start: usize, out: &mut Vec<Vec<u8>>| -> usize {
        match inflate(&data[start..], 1 << 28) {
            Ok(s) if s.consumed >= 2 => {
                out.push(data[start..start + s.consumed].to_vec());
                s.consumed
            }
            _ => 1,
        }
    };
    if std::path::Path::new(name).extension().is_some_and(|e| e.eq_ignore_ascii_case("deflate")) {
        take(0, &mut out);
        return out;
    }
    let mut i = 0;
    while i + 4 <= data.len() {
        let rest = &data[i..];
        let start = if rest.starts_with(&[0x1f, 0x8b, 8]) && rest.len() >= 10 && rest[3] == 0 {
            Some(i + 10)
        } else if rest.starts_with(b"PK\x03\x04") && rest.len() >= 30 && rest[8] == 8 {
            Some(i + 30 + usize::from(u16::from_le_bytes([rest[26], rest[27]])) + usize::from(u16::from_le_bytes([rest[28], rest[29]])))
        } else if (u16::from(rest[0]) << 8 | u16::from(rest[1])) % 31 == 0 && rest[0] & 0x8f == 0x08 && rest[1] & 0x20 == 0 {
            Some(i + 2)
        } else {
            None
        };
        match start.filter(|&s| s < data.len()) {
            Some(s) => {
                let used = take(s, &mut out);
                i = if used > 1 { s + used } else { i + 1 };
            }
            None => i += 1,
        }
    }
    out
}

fn check_dir(dir: &std::path::Path) -> usize {
    let mut checked = 0;
    let mut names: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    names.sort();
    for path in names {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name.starts_with("LICENSE") || std::path::Path::new(&name).extension().is_some_and(|e| e.eq_ignore_ascii_case("md")) {
            continue;
        }
        let data = std::fs::read(&path).unwrap();
        for raw in streams(&name, &data) {
            let plain = inflate(&raw, 1 << 28).unwrap().plain;
            let c = corrections(&raw, 1 << 28).unwrap_or_else(|| panic!("{name}: no corrections"));
            assert_eq!(rebuild(&plain, &c).as_deref(), Ok(raw.as_slice()), "{name}");
            checked += 1;
        }
    }
    checked
}

#[test]
fn preflate_samples_come_back() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/preflate-samples");
    assert!(check_dir(&dir) >= 15);
    if let Some(all) = std::env::var_os("NDELTA_PREFLATE_SAMPLES") {
        let n = check_dir(std::path::Path::new(&all));
        eprintln!("{n} streams of {}", all.to_string_lossy());
    }
}

/// A corrections stream ends where its range coder's flush does: bytes after it, or one cut off
/// it, are refused, not decoded with the rest ignored or read as zeros (review 4, finding 2).
#[test]
fn corrections_end_where_their_coder_does() {
    use ndelta_deflate::zlib::{Settings, deflate};
    let plain: Vec<u8> = (0..20_000u32).flat_map(|i| format!("{} {}\n", i % 97, i * 31 % 1013).into_bytes()).collect();
    let raw = deflate(&plain, Settings { level: 3, ..Settings::default() });
    let c = corrections(&raw, 1 << 24).unwrap();
    assert_eq!(rebuild(&plain, &c).unwrap(), raw);
    for tail in [&b"\0"[..], b"\x01", b"TRAILING_GARBAGE_1234567890_ABCDEF"] {
        assert!(rebuild(&plain, &[&c[..], tail].concat()).is_err(), "{tail:x?}");
    }
    for cut in 1..=4 {
        assert!(rebuild(&plain, &c[..c.len() - cut]).is_err(), "{cut}");
    }
}
