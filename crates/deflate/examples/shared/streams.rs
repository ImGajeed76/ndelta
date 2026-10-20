//! Deflate streams in files, found as ndelta's container layer finds them (research
//! examples only).
#![allow(dead_code, unreachable_pub, clippy::unwrap_used, clippy::many_single_char_names)]

pub const LIMIT: usize = 256 << 20;

pub struct Found {
    pub kind: &'static str,
    pub raw: Vec<u8>,
    pub name: String,
    pub hint: String,
}

fn u16_at(d: &[u8], i: usize) -> usize {
    usize::from(d[i]) | usize::from(d[i + 1]) << 8
}

fn zlib_header(cmf: u8, flg: u8) -> bool {
    (u16::from(cmf) << 8 | u16::from(flg)) % 31 == 0 && cmf & 15 == 8 && cmf >> 4 <= 7 && flg & 0x20 == 0
}

fn find_all(d: &[u8], pat: &[u8], from: usize) -> Option<usize> {
    d.get(from..)?.windows(pat.len()).position(|w| w == pat).map(|p| p + from)
}

pub fn streams(d: &[u8]) -> Vec<Found> {
    let mut out = Vec::new();
    let sigs: [&[u8]; 4] = [b"\x1f\x8b\x08", b"PK\x03\x04", b"IDAT", b"stream"];
    let mut next: Vec<Option<usize>> = sigs.iter().map(|s| find_all(d, s, 0)).collect();
    let mut i = 0;
    loop {
        for (n, s) in next.iter_mut().zip(sigs) {
            if n.is_some_and(|p| p < i) {
                *n = find_all(d, s, i);
            }
        }
        let Some(at) = next.iter().flatten().min().copied() else { break };
        i = at;
        let rest = &d[i..];
        let mut advance = 1;
        if rest.starts_with(b"IDAT") && i >= 4 {
            let mut p = i - 4;
            let mut joined = Vec::new();
            let mut chunks = 0;
            while d.get(p + 4..p + 8) == Some(b"IDAT") {
                let n = u32::from_be_bytes(d[p..p + 4].try_into().unwrap()) as usize;
                let Some(c) = d.get(p + 8..p + 8 + n) else { break };
                joined.extend_from_slice(c);
                chunks += 1;
                p += 12 + n;
            }
            if joined.len() > 6 && zlib_header(joined[0], joined[1])
                && let Ok(s) = ndelta_deflate::inflate::inflate(&joined[2..], LIMIT)
                && s.consumed + 6 == joined.len()
            {
                out.push(Found {
                    kind: "png",
                    hint: format!("hdr={:02x}{:02x} chunks={chunks}", joined[0], joined[1]),
                    raw: joined[2..2 + s.consumed].to_vec(),
                    name: String::new(),
                });
                advance = p.saturating_sub(i).max(1);
            }
        } else if rest.starts_with(b"stream") {
            let mut p = 6;
            if rest.get(p) == Some(&b'\r') {
                p += 1;
            }
            if rest.get(p) == Some(&b'\n') && rest.len() > p + 3 && zlib_header(rest[p + 1], rest[p + 2])
                && let Ok(s) = ndelta_deflate::inflate::inflate(&rest[p + 3..], LIMIT)
                && s.consumed >= 32
            {
                out.push(Found {
                    kind: "pdf",
                    hint: format!("hdr={:02x}{:02x}", rest[p + 1], rest[p + 2]),
                    raw: rest[p + 3..p + 3 + s.consumed].to_vec(),
                    name: String::new(),
                });
                advance = p + 3 + s.consumed;
            }
        } else {
            let (start, kind, name, hint) = if rest.starts_with(b"PK\x03\x04") {
                if rest.len() < 30 || u16_at(rest, 8) != 8 {
                    (None, "zip", String::new(), String::new())
                } else {
                    let nl = u16_at(rest, 26);
                    let name = String::from_utf8_lossy(&rest[30..(30 + nl).min(rest.len())]).into_owned();
                    let hint = format!("ver={} flags={:x}", u16_at(rest, 4), u16_at(rest, 6));
                    (Some(30 + nl + u16_at(rest, 28)), "zip", name, hint)
                }
            } else {
                let mut p = 10;
                let ok = rest.len() >= 18 && rest[3] & 0xe0 == 0;
                if ok {
                    let fl = rest[3];
                    if fl & 4 != 0 {
                        p += 2 + u16_at(rest, p);
                    }
                    for f in [8u8, 16] {
                        if fl & f != 0 {
                            p += rest.get(p..).and_then(|r| r.iter().position(|&b| b == 0)).map_or(rest.len(), |z| z + 1);
                        }
                    }
                    if fl & 2 != 0 {
                        p += 2;
                    }
                }
                let hint = if ok { format!("xfl={} os={}", rest[8], rest[9]) } else { String::new() };
                (ok.then_some(p), "gzip", String::new(), hint)
            };
            if let Some(st) = start.filter(|&s| s < rest.len())
                && let Ok(s) = ndelta_deflate::inflate::inflate(&rest[st..], LIMIT)
                && s.consumed >= 32
            {
                out.push(Found { kind, raw: rest[st..st + s.consumed].to_vec(), name, hint });
                advance = st + s.consumed;
            }
        }
        i += advance;
    }
    out
}

