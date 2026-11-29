//! The test files of XZ Utils 5.8.1 (`tests/files`, 0BSD; see `files/README`): every stream
//! liblzma refuses is refused, every stream it decodes decodes the same, but for filters this
//! crate does not support (refused).

use liblzma::stream::{Action, Status, Stream};

/// liblzma's decoding of the first stream in `data` (as ndelta decodes: no concatenation).
fn liblzma_decode(data: &[u8]) -> Option<Vec<u8>> {
    let mut stream = Stream::new_stream_decoder(u64::MAX, 0).ok()?;
    let mut out = Vec::with_capacity(1 << 16);
    loop {
        if out.len() == out.capacity() {
            out.reserve(1 << 16);
        }
        let (read, made) = (stream.total_in(), out.len());
        let status = stream.process_vec(&data[usize::try_from(read).ok()?..], &mut out, Action::Finish).ok()?;
        if status == Status::StreamEnd {
            return Some(out);
        }
        if stream.total_in() == read && out.len() == made && out.len() < out.capacity() {
            return None;
        }
    }
}

#[test]
#[cfg_attr(miri, ignore = "calls liblzma (C) through FFI, which Miri cannot run")]
fn xz_utils_test_files() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/files");
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .expect("tests/files")
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| std::path::Path::new(n).extension().is_some_and(|e| e.eq_ignore_ascii_case("xz")))
        .collect();
    names.sort();
    assert!(names.len() > 60, "{} files", names.len());
    // Filters other than LZMA2 (BCJ, delta) are not supported.
    let other_filter = |n: &str| {
        ["delta", "x86", "powerpc", "ia64", "arm", "sparc", "riscv", "bcj", "lzma1"].iter().any(|f| n.contains(f))
    };
    let mut failures = Vec::new();
    for name in &names {
        let data = std::fs::read(dir.join(name)).expect("read");
        let ours = ndelta_xz::decode(&data, 1 << 30).map(|d| d.1);
        let theirs = liblzma_decode(&data);
        let fine = match (&ours, &theirs) {
            (Some(o), Some(t)) => o == t,
            (Some(_), None) => false,
            (None, None) => true,
            // Refused where liblzma decodes: only for filters or checks we do not support.
            (None, Some(_)) => other_filter(name) || name.starts_with("unsupported-"),
        };
        if !fine {
            failures.push(format!("{name}: ours {:?} liblzma {:?}", ours.as_ref().map(Vec::len), theirs.as_ref().map(Vec::len)));
        }
        // The good files without other filters decode.
        if name.starts_with("good-") && !other_filter(name) && ours.is_none() {
            failures.push(format!("{name}: refused"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
