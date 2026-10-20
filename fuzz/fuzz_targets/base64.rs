#![no_main]

use libfuzzer_sys::fuzz_target;

/// Base64 text of `plain` in lines of `line` characters (0: one line) joined by `sep`.
fn text(plain: &[u8], line: usize, sep: &[u8], padded: bool) -> Vec<u8> {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut chars = Vec::new();
    for g in plain.chunks(3) {
        let v = g.iter().enumerate().fold(0u32, |v, (k, &b)| v | u32::from(b) << (16 - 8 * k));
        for k in 0..=g.len() {
            chars.push(A[(v >> (18 - 6 * k) & 63) as usize]);
        }
    }
    if padded {
        chars.resize(chars.len().next_multiple_of(4), b'=');
    }
    if line == 0 {
        return chars;
    }
    let mut out = Vec::new();
    for (k, c) in chars.chunks(line).enumerate() {
        if k > 0 {
            out.extend_from_slice(sep);
        }
        out.extend_from_slice(c);
    }
    out
}

// Documents with base64 runs in every layout, near the thresholds, edited between base and new
// (bytes of the encoded data, then characters of the text: runs that stop being base64 or
// change layout): every level must roundtrip.
fuzz_target!(|data: &[u8]| {
    if data.len() < 8 {
        return;
    }
    let (head, rest) = data.split_at(8);
    let seps: [&[u8]; 4] = [b"", b"\n", b"\r\n", b"\\n"];
    let mut docs = [Vec::new(), Vec::new()];
    for (k, doc) in docs.iter_mut().enumerate() {
        let h = head[4 * k..4 * k + 4].to_vec();
        let sep = seps[usize::from(h[0] & 3)];
        let line = if sep.is_empty() { 0 } else { 16 + 4 * usize::from(h[1] & 31) };
        let len = 150 + usize::from(h[2]) * 16;
        let plain: Vec<u8> = rest.iter().cycle().take(len).enumerate().map(|(i, &b)| b ^ (i as u8).wrapping_mul(h[3] | 1)).collect();
        doc.extend_from_slice(b"{\"a\": \"note\", \"image\": \"");
        doc.extend(text(&plain, line, sep, h[3] & 1 == 0));
        doc.extend_from_slice(b"\\n\"}\n");
        doc.extend(text(&plain[..plain.len() / 2], 0, b"", true));
        doc.push(b'\n');
    }
    // Character edits from the input's tail.
    let [base, mut new] = docs;
    for pair in rest.chunks(2).take(4) {
        if let [at, byte] = *pair {
            let at = usize::from(at) * new.len() / 256;
            new[at] = byte;
        }
    }
    for level in [2, 3, 5] {
        let delta = ndelta::encode_with(&base, &new, ndelta::Options::level(level));
        let back = ndelta::decode(&base, &delta).expect("own delta must decode");
        assert_eq!(back, new, "level {level}");
    }
});
