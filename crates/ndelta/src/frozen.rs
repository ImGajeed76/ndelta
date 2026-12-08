//! The frozen corpus (`tests/data/frozen`): deltas today's decoder accepts, which every later
//! decoder must decode to the same bytes, and deltas it refuses, with the error each gets. The
//! files are never rewritten (there is no bless path): MANIFEST holds the sha256 of each, CASES
//! says what each delta decodes to, REFUSED which error each refused delta gets, and VALUES lists
//! every value the decoder accepts, each of which some stored delta must use. Later format
//! additions only append files and lines, and FREEZE holds the corpus to that: what it pins of the
//! day of the freeze stays as it was.
//!
//! A unit test, not an integration test, so that it can see which values each decode reads
//! ([`crate::trace`], test builds only).
#![allow(clippy::disallowed_methods)] // C21 roll-out: this module's growth is not yet through crate::grow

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
    /// The inputs: one base, or a history's versions, each whole or (`d:` in CASES) as the delta
    /// that rebuilds it after those before it.
    inputs: Vec<(bool, Vec<u8>)>,
    delta: Vec<u8>,
    expect: Expect,
    needs: Vec<String>,
    /// For a refused delta, what `decoded_len` and `describe` answer (they read the layers'
    /// headers, not the data inside, so a delta refused for its data may have a length).
    headers: Option<(String, String)>,
    /// The output limit every entry point decodes with (`limit=` in REFUSED; else none): where
    /// the declared length's check against it comes before another fault.
    limit: usize,
}

impl Case {
    fn base(&self) -> &[u8] {
        self.inputs.first().map_or(&[][..], |i| &i.1)
    }

    fn history(&self) -> Vec<Version<'_>> {
        self.inputs.iter().map(|(delta, v)| if *delta { Version::Delta(v) } else { Version::Data(v) }).collect()
    }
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
            assert!((6..=8).contains(&f.len()), "{line}");
            let input = |name: &str| name.strip_prefix("d:").map_or_else(|| (false, data(name)), |name| (true, data(name)));
            let inputs = if f[2] == "-" { Vec::new() } else { f[2].split(',').map(input).collect() };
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
            let headers = f.get(6).map(|h| {
                let (len, describe) = h.strip_prefix("headers=").and_then(|h| h.split_once('/')).unwrap_or_else(|| panic!("{line}"));
                (len.to_string(), describe.to_string())
            });
            let limit = f.get(7).map_or(usize::MAX, |l| l.strip_prefix("limit=").and_then(|l| l.parse().ok()).unwrap_or_else(|| panic!("{line}")));
            Case { name: f[0].to_string(), history: f[1] == "history", inputs, delta: data(f[3]), expect, needs, headers, limit }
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
    let threads = |n| DecodeOptions::default().threads(n).max_output(case.limit);
    // `decode` has no options: with a limit, `decode_with` and the default threads stand for it.
    let limited = case.limit != usize::MAX;
    let mut out = Vec::new();
    if case.history {
        let history = case.history();
        out.push(("decode", if limited { crate::decode_with(&history[..], &case.delta, threads(0)) } else { crate::decode(&history[..], &case.delta) }));
        out.push(("1 thread", crate::decode_with(&history[..], &case.delta, threads(1))));
        out.push(("8 threads", crate::decode_with(&history[..], &case.delta, threads(8))));
        let mut buf = Vec::new();
        out.push(("Decoder", decoder.decode_into(&history[..], &case.delta, threads(0), &mut buf).map(|()| buf)));
        out.push(("Chain", crate::Chain::after(&history, crate::Options::default(), threads(0)).and_then(|mut c| c.read(&case.delta, threads(0)))));
        return out;
    }
    let base = case.base();
    out.push(("decode", if limited { crate::decode_with(base, &case.delta, threads(0)) } else { crate::decode(base, &case.delta) }));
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

fn packaged() -> bool {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml.orig").exists()
}

/// Every stored file is listed in MANIFEST with its sha256, and every listed file is there.
#[test]
fn frozen_files_are_as_stored() {
    if packaged() {
        return;
    }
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
    if packaged() {
        return;
    }
    let cases = cases();
    let mut decoder = crate::Decoder::new();
    let mut failures = Vec::new();
    for (k, case) in cases.iter().enumerate() {
        let missing = missing(case);
        let back = crate::describe(0, &case.delta).map_or(1, |d| d.2);
        for (how, got) in everywhere(case, &mut decoder, 1 + k % 5) {
            // A chain keeps the versions its encoder looks at (an API policy, not the format):
            // a delta reaching further back is refused with the count it needs, nearer it decodes.
            if how == "Chain" && back > crate::history_window(crate::Options::default()) && got == Err(Error::NeedsEarlier(back)) {
                continue;
            }
            if !answers(case, &missing, &got) {
                failures.push(std::format!("{} ({how}): {:?}{}", case.name, got.map(|d| d.len()), if missing.is_empty() { String::new() } else { std::format!(" without {missing:?}") }));
            }
        }
        failures.extend(headers(case, &missing));
    }
    // A decoder that keeps memory from earlier decodes answers alike whatever came before: the
    // cases again, in the other order.
    let mut decoder = crate::Decoder::new();
    for case in cases.iter().rev() {
        let mut buf = Vec::new();
        let got = if case.history {
            decoder.decode_into(&case.history()[..], &case.delta, DecodeOptions::default().max_output(case.limit), &mut buf)
        } else {
            decoder.decode_into(case.base(), &case.delta, DecodeOptions::default().max_output(case.limit), &mut buf)
        };
        if !answers(case, &missing(case), &got.map(|()| buf)) {
            failures.push(std::format!("{} (Decoder, cases in reverse)", case.name));
        }
    }
    // All of them at once, so that an intended change of an error kind (before the freeze) is
    // one look at the list.
    assert!(failures.is_empty(), "{} frozen decodes differ:\n{}", failures.len(), failures.join("\n"));
}

/// The files that list the others (MANIFEST's lines for them change with every append).
const INDEX_FILES: [&str; 6] = ["MANIFEST", "CASES", "REFUSED", "VALUES", "REFERENCE", "FREEZE"];

/// A stored text file's lines with their numbers, without comments; MANIFEST's without its lines
/// for the index files, which FREEZE holds by their own sections.
fn numbered(name: &str) -> Vec<(usize, String)> {
    String::from_utf8(raw(name))
        .unwrap()
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.starts_with('#') && !l.is_empty())
        .filter(|(_, l)| name != "MANIFEST" || !INDEX_FILES.contains(&l.split_once("  ").map_or("", |x| x.1)))
        .map(|(k, l)| (k + 1, l.to_string()))
        .collect()
}

/// A line as FREEZE pins it. A REFUSED line is pinned without the columns that hold error kinds,
/// which are the library's API, not the format's (FORMAT.md, "Compatibility"): `error=`, the
/// features whose absence it names (*missing feature*), and the `decoded_len` and `describe`
/// answers (`headers=`). What is refused (name, inputs, delta, limit) and that it is refused stay.
/// A release that changes an error kind updates those columns, and
/// `frozen_deltas_decode_everywhere` holds them to the decoder.
fn pinned_form(name: &str, line: &str) -> String {
    let mut fields: Vec<&str> = line.split('\t').collect();
    if name == "REFUSED" && fields.len() >= 7 && fields[4].starts_with("error=") && fields[6].starts_with("headers=") {
        fields[4] = "error=";
        fields[5] = "";
        fields[6] = "headers=";
    }
    fields.join("\t")
}

/// The corpus only grows (FORMAT.md, "Compatibility"). Every line FREEZE pins of MANIFEST, CASES,
/// REFUSED and VALUES is still there, unchanged and in its place: later lines are appended.
/// REFERENCE, kept sorted, keeps every pinned line in the same order. So an accepted case is
/// never removed or changed, a refused one never removed or turned accepted, a stored file never
/// rewritten. REFUSED's error kinds may change: they are left out of its pins ([`pinned_form`]). The built-in data's files
/// (research/format-data) are unchanged. The first line that breaks this is named for each file.
#[test]
fn frozen_corpus_only_grows() {
    if packaged() {
        return;
    }
    let freeze = lines("FREEZE");
    let mut rows = freeze.iter();
    let mut wrong = Vec::new();
    while let Some(row) = rows.next() {
        let fields: Vec<&str> = row.split('\t').collect();
        match fields[..] {
            [mode @ ("grows" | "keeps"), name, count, sha] => {
                let count: usize = count.parse().unwrap();
                let pinned: Vec<&String> = rows.by_ref().take(count).collect();
                let now: Vec<(usize, String, String)> = numbered(name).into_iter().map(|(n, l)| (n, pinned_form(name, &l), l)).collect();
                let line_hash = |l: &str| hex(&ndelta_sha256::sha256(l.as_bytes()))[..16].to_string();
                // The lines now standing for the pinned ones: the first `count` (grows), or the
                // pinned ones found in order (keeps).
                let mut kept: Vec<&str> = Vec::new();
                let mut at = 0;
                for (k, p) in pinned.iter().enumerate() {
                    let found = if mode == "grows" {
                        now.get(k).filter(|(_, l, _)| line_hash(l) == **p)
                    } else {
                        now[at..].iter().position(|(_, l, _)| line_hash(l) == **p).map(|i| {
                            at += i + 1;
                            &now[at - 1]
                        })
                    };
                    if let Some((_, l, _)) = found {
                        kept.push(l);
                        continue;
                    }
                    wrong.push(match (mode, now.get(k)) {
                        ("grows", Some((n, _, l))) => std::format!("{name}: the freeze's line {} is changed or removed (line {n} now: {l})", k + 1),
                        ("grows", None) => std::format!("{name}: {} lines, the freeze had {count}: its line {} is gone", now.len(), k + 1),
                        _ => std::format!("{name}: the freeze's line {} is gone or out of order", k + 1),
                    });
                    break;
                }
                let mut all = String::new();
                for l in &kept {
                    all.push_str(l);
                    all.push('\n');
                }
                if kept.len() == count && hex(&ndelta_sha256::sha256(all.as_bytes())) != sha {
                    wrong.push(std::format!("{name}: the freeze's lines differ from its SHA-256"));
                }
            }
            ["data", name, sha] => {
                let path = std::format!("{}/../../research/format-data/{name}", env!("CARGO_MANIFEST_DIR"));
                match std::fs::read(&path) {
                    Ok(data) if hex(&ndelta_sha256::sha256(&data)) == sha => {}
                    Ok(_) => wrong.push(std::format!("research/format-data/{name} changed since the freeze")),
                    Err(e) => wrong.push(std::format!("research/format-data/{name}: {e}")),
                }
            }
            _ => panic!("FREEZE: {row}"),
        }
    }
    assert!(wrong.is_empty(), "the frozen corpus may only grow:\n{}", wrong.join("\n"));
}

/// REFERENCE lists exactly the cases that need a reference-crate layer (FORMAT.md, "Conformance"):
/// those whose features include containers, corrections, xz or zstd.
#[test]
fn reference_crate_cases_are_listed() {
    if packaged() {
        return;
    }
    let layers = ["containers", "corrections", "xz", "zstd"];
    let mut needing: Vec<String> = cases().into_iter().filter(|c| c.needs.iter().any(|n| layers.contains(&n.as_str()))).map(|c| c.name).collect();
    needing.sort();
    assert_eq!(lines("REFERENCE"), needing, "REFERENCE and the cases' features differ");
}

/// The features `case` needs that this build leaves out.
fn missing(case: &Case) -> Vec<&'static str> {
    FEATURES.iter().filter(|(f, on)| !on && case.needs.iter().any(|n| n == f)).map(|f| f.0).collect()
}

/// Whether `got` is the case's answer: its new data or its error, or a missing feature it needs.
fn answers(case: &Case, missing: &[&str], got: &Result<Vec<u8>, Error>) -> bool {
    if !missing.is_empty() {
        return matches!(got, Err(Error::MissingFeature(f)) if missing.contains(f));
    }
    match (&case.expect, got) {
        (Expect::Data(Some(new), _, _), Ok(got)) => got == new,
        (Expect::Data(None, sha, len), Ok(got)) => got.len() == *len && hex(&ndelta_sha256::sha256(got)) == *sha,
        (Expect::Refused(e), Err(got)) => got == e,
        _ => false,
    }
}

/// `decoded_len` and `describe`, which read the layers' headers: for a delta decoded, its length
/// (after a history, from the last version, or the versions it needs) and a description naming
/// the versions it needs; for a refused one, the answers stored with it.
fn headers(case: &Case, missing: &[&str]) -> Vec<String> {
    if !missing.is_empty() {
        return Vec::new();
    }
    let base_len = case.inputs.last().map_or(0, |i| if i.0 { 0 } else { i.1.len() });
    let len = crate::decoded_len(base_len, &case.delta);
    let described = crate::describe(base_len, &case.delta);
    let mut wrong = Vec::new();
    match (&case.expect, &case.headers) {
        (Expect::Data(_, _, new_len), _) => {
            let back = described.as_ref().map_or(0, |d| d.2);
            let expected = if back == 1 { Ok(*new_len) } else { Err(Error::NeedsEarlier(back)) };
            // Inputs given as deltas have no length to read from: only the description counts.
            let len_known = case.inputs.last().is_none_or(|i| !i.0);
            if described.is_err() || (len_known && len != expected) {
                wrong.push(std::format!("{} (decoded_len, describe): {len:?}, {:?}", case.name, described.map(|d| d.2)));
            }
        }
        (Expect::Refused(_), Some((want_len, want_describe))) => {
            let shown = |r: Result<usize, Error>| r.map_or_else(|e| std::format!("{e:?}"), |_| "Ok".to_string());
            let (got_len, got_describe) = (shown(len), shown(described.map(|d| d.2)));
            if got_len != *want_len || got_describe != *want_describe {
                wrong.push(std::format!("{} (decoded_len, describe): headers={got_len}/{got_describe}", case.name));
            }
        }
        (Expect::Refused(_), None) => wrong.push(std::format!("{}: no headers= answers stored", case.name)),
    }
    wrong
}

/// Every value the decoder accepts (VALUES) is read by some stored delta, and no stored delta
/// reads one VALUES leaves out: a value the decoder starts to accept needs a frozen delta, and
/// one it stops accepting fails here.
#[cfg(all(feature = "containers", feature = "corrections", feature = "xz", feature = "zstd", feature = "jvm", feature = "fonts", feature = "base64", feature = "words", feature = "cm"))]
#[test]
fn every_accepted_value_has_a_frozen_delta() {
    if packaged() {
        return;
    }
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
                crate::decode_with(&case.history()[..], &case.delta, one)
            } else {
                crate::decode_with(case.base(), &case.delta, one)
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
