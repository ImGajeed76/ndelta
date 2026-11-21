//! The frozen corpus (`tests/data/frozen`): deltas today's decoder accepts, which every later
//! decoder must decode to the same bytes, and deltas it refuses, with the error each gets. The
//! files are never rewritten (there is no bless path): MANIFEST holds the sha256 of each, CASES
//! says what each delta decodes to, REFUSED which error each refused delta gets, and VALUES lists
//! every value the decoder accepts, each of which some stored delta must use. Later format
//! additions only append files and lines.
//!
//! A unit test, not an integration test, so that it can see which values each decode reads
//! ([`crate::trace`], test builds only).

#![allow(clippy::unwrap_used, clippy::panic)]

use crate::prelude::*;
use crate::{DecodeOptions, Error, Version};
use std::collections::BTreeSet;
use std::io::Read;
use std::string::{String, ToString};

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/frozen/");

/// The cargo features a stored delta may need, and whether this build has each.
const FEATURES: [(&str, bool); 9] = [
    ("containers", cfg!(feature = "containers")),
    ("corrections", cfg!(feature = "corrections")),
    ("xz", cfg!(feature = "xz")),
    ("zstd", cfg!(feature = "zstd")),
    ("jvm", cfg!(feature = "jvm")),
    ("fonts", cfg!(feature = "fonts")),
    ("base64", cfg!(feature = "base64")),
    ("words", cfg!(feature = "words")),
    ("cm", cfg!(feature = "cm")),
];

fn hex(data: &[u8]) -> String {
    use core::fmt::Write as _;
    data.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// A stored file's bytes as stored.
fn raw(name: &str) -> Vec<u8> {
    std::fs::read(std::format!("{DIR}{name}")).unwrap_or_else(|e| panic!("{name}: {e}"))
}

/// A stored file's data (`.z`: zlib-compressed, inflated by `miniz_oxide`, not by this crate).
fn data(name: &str) -> Vec<u8> {
    let stored = raw(name);
    if std::path::Path::new(name).extension().is_some_and(|e| e == "z") {
        miniz_oxide::inflate::decompress_to_vec_zlib(&stored).unwrap_or_else(|e| panic!("{name}: {e:?}"))
    } else {
        stored
    }
}

/// Lines of a stored text file, without comments.
fn lines(name: &str) -> Vec<String> {
    String::from_utf8(raw(name)).unwrap().lines().filter(|l| !l.starts_with('#') && !l.is_empty()).map(ToString::to_string).collect()
}

enum Expect {
    /// The new data, or its sha256 and length.
    Data(Option<Vec<u8>>, String, usize),
    Refused(Error),
}

struct Case {
    name: String,
    history: bool,
    inputs: Vec<Vec<u8>>,
    delta: Vec<u8>,
    expect: Expect,
    needs: Vec<String>,
}

fn error(text: &str) -> Error {
    match text {
        "Truncated" => Error::Truncated,
        "Corrupt" => Error::Corrupt,
        "TooLarge" => Error::TooLarge,
        "UnsupportedVersion" => Error::UnsupportedVersion,
        "Mismatch" => Error::Mismatch,
        _ => {
            let n = text.strip_prefix("NeedsEarlier(").and_then(|t| t.strip_suffix(')')).unwrap_or_else(|| panic!("error {text}"));
            Error::NeedsEarlier(n.parse().unwrap())
        }
    }
}

/// The cases of CASES (decoded) and REFUSED.
fn cases() -> Vec<Case> {
    let mut all = lines("CASES");
    all.extend(lines("REFUSED"));
    all.iter()
        .map(|line| {
            let f: Vec<&str> = line.split('\t').collect();
            assert_eq!(f.len(), 6, "{line}");
            let inputs = if f[2] == "-" { Vec::new() } else { f[2].split(',').map(data).collect() };
            let expect = if let Some(e) = f[4].strip_prefix("error=") {
                Expect::Refused(error(e))
            } else if let Some(file) = f[4].strip_prefix("new=") {
                let new = data(file);
                Expect::Data(Some(new.clone()), hex(&ndelta_sha256::sha256(&new)), new.len())
            } else {
                let (sha, len) = f[4].strip_prefix("sha256=").and_then(|s| s.split_once(",len=")).unwrap_or_else(|| panic!("{line}"));
                Expect::Data(None, sha.to_string(), len.parse().unwrap())
            };
            let needs = if f[5] == "-" { Vec::new() } else { f[5].split(',').map(ToString::to_string).collect() };
            Case { name: f[0].to_string(), history: f[1] == "history", inputs, delta: data(f[3]), expect, needs }
        })
        .collect()
}

/// A reader giving at most `chunk` bytes a call.
struct Chunked<'a> {
    data: &'a [u8],
    chunk: usize,
}

impl Read for Chunked<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(self.chunk).min(self.data.len());
        buf[..n].copy_from_slice(&self.data[..n]);
        self.data = &self.data[n..];
        Ok(n)
    }
}

fn library_error(e: &std::io::Error) -> Error {
    *e.get_ref().and_then(|e| e.downcast_ref::<Error>()).unwrap_or_else(|| panic!("not a library error: {e}"))
}

/// What every entry point makes of the case's delta: `decode`, `decode_with` on 1 and 8 threads,
/// a [`crate::Decoder`] reused across cases; for one base also `decode_stream` and
/// `decode_stream_mut` (whole, and `chunk` bytes at a time) and `decode_mapped_mut`; after a
/// history also a [`crate::Chain`] continuing it. Each result with the entry point's name.
fn everywhere(case: &Case, decoder: &mut crate::Decoder, chunk: usize) -> Vec<(&'static str, Result<Vec<u8>, Error>)> {
    let threads = |n| DecodeOptions::default().threads(n);
    let mut out = Vec::new();
    if case.history {
        let history: Vec<Version> = case.inputs.iter().map(|v| Version::Data(v)).collect();
        out.push(("decode", crate::decode(&history[..], &case.delta)));
        out.push(("1 thread", crate::decode_with(&history[..], &case.delta, threads(1))));
        out.push(("8 threads", crate::decode_with(&history[..], &case.delta, threads(8))));
        let mut buf = Vec::new();
        out.push(("Decoder", decoder.decode_into(&history[..], &case.delta, threads(0), &mut buf).map(|()| buf)));
        out.push(("Chain", crate::Chain::after(&history, crate::Options::default(), threads(0)).and_then(|mut c| c.read(&case.delta, threads(0)))));
        return out;
    }
    let base = case.inputs.first().map_or(&[][..], Vec::as_slice);
    out.push(("decode", crate::decode(base, &case.delta)));
    out.push(("1 thread", crate::decode_with(base, &case.delta, threads(1))));
    out.push(("8 threads", crate::decode_with(base, &case.delta, threads(8))));
    let mut buf = Vec::new();
    out.push(("Decoder", decoder.decode_into(base, &case.delta, threads(0), &mut buf).map(|()| buf)));
    for (name, chunk) in [("stream", usize::MAX), ("stream, chunked", chunk)] {
        let mut buf = Vec::new();
        let done = crate::decode_stream(base, Chunked { data: &case.delta, chunk }, &mut buf, threads(0));
        out.push((name, done.map(|_| buf).map_err(|e| library_error(&e))));
    }
    let mut buf = Vec::new();
    let done = crate::decode_stream_mut(&mut base.to_vec(), Chunked { data: &case.delta, chunk }, &mut buf, threads(8));
    out.push(("stream_mut, chunked", done.map(|_| buf).map_err(|e| library_error(&e))));
    let mut buf = Vec::new();
    let done = crate::decode_mapped_mut(&mut base.to_vec(), &case.delta, &mut buf, threads(1));
    out.push(("mapped", done.map(|_| buf).map_err(|e| library_error(&e))));
    out
}

/// Every stored file is listed in MANIFEST with its sha256, and every listed file is there.
#[test]
fn frozen_files_are_as_stored() {
    let mut listed = BTreeSet::new();
    for line in lines("MANIFEST") {
        let (sha, name) = line.split_once("  ").unwrap_or_else(|| panic!("{line}"));
        assert_eq!(hex(&ndelta_sha256::sha256(&raw(name))), sha, "{name}: a frozen file changed");
        listed.insert(name.to_string());
    }
    for entry in std::fs::read_dir(DIR).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        assert!(name == "MANIFEST" || listed.contains(&name), "{name}: not in MANIFEST");
    }
}

/// Each stored delta decodes to its new data, or is refused with its error, by every entry
/// point (stream decoders reading 1 to 5 bytes at a time as well); a build without a feature a
/// delta needs says it is missing.
#[test]
fn frozen_deltas_decode_everywhere() {
    let mut decoder = crate::Decoder::new();
    let mut failures = Vec::new();
    for (k, case) in cases().iter().enumerate() {
        let missing: Vec<&str> = FEATURES.iter().filter(|(f, on)| !on && case.needs.iter().any(|n| n == f)).map(|f| f.0).collect();
        for (how, got) in everywhere(case, &mut decoder, 1 + k % 5) {
            let name = &case.name;
            // A chain keeps the versions its encoder looks at (an API policy, not the format):
            // a delta reaching further back needs them given.
            if how == "Chain" && matches!(got, Err(Error::NeedsEarlier(_))) {
                continue;
            }
            let fine = if missing.is_empty() {
                match (&case.expect, &got) {
                    (Expect::Data(Some(new), _, _), Ok(got)) => got == new,
                    (Expect::Data(None, sha, len), Ok(got)) => got.len() == *len && hex(&ndelta_sha256::sha256(got)) == *sha,
                    (Expect::Refused(e), Err(got)) => got == e,
                    _ => false,
                }
            } else {
                matches!(got, Err(Error::MissingFeature(f)) if missing.contains(&f))
            };
            if !fine {
                failures.push(std::format!("{name} ({how}): {:?}{}", got.map(|d| d.len()), if missing.is_empty() { String::new() } else { std::format!(" without {missing:?}") }));
            }
        }
        if let (true, false, Expect::Data(_, _, len)) = (case.needs.is_empty() || FEATURES.iter().all(|f| f.1), case.history, &case.expect) {
            let base = case.inputs.first().map_or(0, Vec::len);
            if crate::decoded_len(base, &case.delta) != Ok(*len) {
                failures.push(std::format!("{} (decoded_len): {:?}", case.name, crate::decoded_len(base, &case.delta)));
            }
        }
    }
    // All of them at once, so that an intended change of an error kind (before the freeze) is
    // one look at the list.
    assert!(failures.is_empty(), "{} frozen decodes differ:\n{}", failures.len(), failures.join("\n"));
}

/// Every value the decoder accepts (VALUES) is read by some stored delta, and no stored delta
/// reads one VALUES leaves out: a value the decoder starts to accept needs a frozen delta, and
/// one it stops accepting fails here.
#[cfg(all(feature = "containers", feature = "corrections", feature = "xz", feature = "zstd", feature = "jvm", feature = "fonts", feature = "base64", feature = "words", feature = "cm"))]
#[test]
fn every_accepted_value_has_a_frozen_delta() {
    let listed: BTreeSet<(String, u64)> = lines("VALUES")
        .iter()
        .map(|l| {
            let (what, value) = l.split_once('\t').unwrap();
            (what.to_string(), value.parse().unwrap())
        })
        .collect();
    let mut seen = BTreeSet::new();
    for case in cases() {
        if matches!(case.expect, Expect::Refused(_)) {
            continue;
        }
        let one = DecodeOptions::default().threads(1);
        let (decoded, values) = crate::trace::recording(|| {
            if case.history {
                let history: Vec<Version> = case.inputs.iter().map(|v| Version::Data(v)).collect();
                crate::decode_with(&history[..], &case.delta, one)
            } else {
                crate::decode_with(case.inputs.first().map_or(&[][..], Vec::as_slice), &case.delta, one)
            }
        });
        assert!(decoded.is_ok(), "{}", case.name);
        seen.extend(values.into_iter().map(|(what, value)| (what.to_string(), value)));
    }
    let unread: Vec<_> = listed.difference(&seen).collect();
    let unlisted: Vec<_> = seen.difference(&listed).collect();
    assert!(unread.is_empty(), "values no frozen delta reads: {unread:?}");
    assert!(unlisted.is_empty(), "values frozen deltas read that VALUES leaves out: {unlisted:?}");
}
