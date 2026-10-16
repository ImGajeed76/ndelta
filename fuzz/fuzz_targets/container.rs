#![no_main]

use libfuzzer_sys::fuzz_target;

/// A gzip member of `plain`, or a zip local entry when `zip`, at a compression level.
fn wrap(plain: &[u8], level: u8, zip: bool) -> Vec<u8> {
    let data = miniz_oxide::deflate::compress_to_vec(plain, level);
    if zip {
        let mut out = b"PK\x03\x04".to_vec();
        out.extend_from_slice(&[20, 0, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        out.extend_from_slice(&u32::try_from(data.len()).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(&u32::try_from(plain.len()).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(&[5, 0, 0, 0]);
        out.extend_from_slice(b"a.txt");
        out.extend_from_slice(&data);
        out
    } else {
        let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        out.extend_from_slice(&data);
        out.extend_from_slice(&[0; 8]);
        out
    }
}

// The first bytes choose the compression levels, the container kind and an edit of the plain
// text; the rest is the base's plain text (repeated to give the compressor matches). Every
// level must give back exactly the new container.
fuzz_target!(|data: &[u8]| {
    let [a, b, kind, at, len, rest @ ..] = data else { return };
    if rest.is_empty() {
        return;
    }
    let old: Vec<u8> = rest.iter().copied().cycle().take(rest.len() * 8).collect();
    let mut new = old.clone();
    let at = usize::from(*at) * new.len() / 256;
    let end = (at + usize::from(*len)).min(new.len());
    new.splice(at..end, rest.iter().rev().copied().take(usize::from(*len) / 2));
    let zip = kind & 1 == 1;
    let base = [wrap(&old, a % 10, zip), b"x".repeat(usize::from(kind >> 4))].concat();
    let target = [wrap(&new, b % 10, zip), b"tail".to_vec()].concat();
    for level in [1, 3, 5] {
        let delta = ndelta::encode_with(&base, &target, ndelta::Options::level(level).threads(2));
        assert_eq!(
            ndelta::decode(&base, &delta).as_deref(),
            Ok(target.as_slice()),
            "level {level}"
        );
    }
});
