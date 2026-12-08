//! Structured inputs for the encoder targets: DEX files, TrueType fonts and archives whose tables
//! and offsets the fuzzer's bytes choose, so that the encoder's format analyses (DEX anchors and
//! class data, font transforms, container scans) see crafted structures, not only random bytes.

/// Bytes read from the fuzzer's input in turn, zeros past its end.
pub struct Bytes<'a>(pub &'a [u8]);

impl Bytes<'_> {
    pub fn byte(&mut self) -> u8 {
        let Some((&b, rest)) = self.0.split_first() else {
            return 0;
        };
        self.0 = rest;
        b
    }
    pub fn u16(&mut self) -> usize {
        usize::from(self.byte()) | usize::from(self.byte()) << 8
    }
    pub fn take(&mut self, n: usize) -> &[u8] {
        let (a, b) = self.0.split_at(n.min(self.0.len()));
        self.0 = b;
        a
    }
}

fn put(d: &mut [u8], at: usize, v: usize) {
    d[at..at + 4].copy_from_slice(&(v as u32).to_le_bytes());
}

/// A DEX file of `n` strings, types, fields and methods ("nameNN"), one proto, and classes whose
/// type, interfaces, annotations, class data and static values offsets point into a blob the
/// input gives (each a 16-bit offset into it, 0: none): annotation directories, set lists, sets
/// and class data whatever the bytes say.
pub fn dex(b: &mut Bytes<'_>) -> Vec<u8> {
    let n = 8 + usize::from(b.byte() % 32);
    let classes = 1 + usize::from(b.byte() % 64);
    let (str_off, type_off) = (0x70, 0x70 + 4 * n);
    let (proto_off, field_off) = (type_off + 4 * n, type_off + 4 * n + 12);
    let (method_off, class_off) = (field_off + 8 * n, field_off + 16 * n);
    let mut d = vec![0u8; class_off + 32 * classes];
    d[..8].copy_from_slice(b"dex\n035\0");
    let tables = [
        (n, str_off),
        (n, type_off),
        (1, proto_off),
        (n, field_off),
        (n, method_off),
        (classes, class_off),
    ];
    for (k, (count, off)) in tables.into_iter().enumerate() {
        put(&mut d, 0x38 + 8 * k, count);
        put(&mut d, 0x3c + 8 * k, off);
    }
    for i in 0..n {
        let at = d.len();
        put(&mut d, str_off + 4 * i, at);
        d.extend_from_slice(format!("\x06name{i:02}\0").as_bytes());
        put(&mut d, type_off + 4 * i, i);
        d[field_off + 8 * i..field_off + 8 * i + 2].copy_from_slice(&(i as u16).to_le_bytes());
        put(&mut d, field_off + 8 * i + 4, i);
        d[method_off + 8 * i..method_off + 8 * i + 2].copy_from_slice(&(i as u16).to_le_bytes());
        put(&mut d, method_off + 8 * i + 4, i);
    }
    d.resize(d.len().next_multiple_of(4), 0);
    let blob = d.len();
    let fields: Vec<[usize; 5]> = (0..classes)
        .map(|_| [b.byte().into(), b.u16(), b.u16(), b.u16(), b.u16()])
        .collect();
    d.extend_from_slice(b.take(1 << 16));
    let len = d.len() - blob;
    for (c, f) in fields.iter().enumerate() {
        let e = class_off + 32 * c;
        put(&mut d, e, f[0] % n);
        for (k, at) in [12, 20, 24, 28].into_iter().enumerate() {
            let off = f[k + 1];
            put(
                &mut d,
                e + at,
                if off == 0 || len == 0 {
                    0
                } else {
                    blob + off % len
                },
            );
        }
    }
    d
}

/// A TrueType font (`glyf`, `head`, `loca` with long offsets) whose glyphs are the input's
/// bytes, cut where it says (offsets in order, as the font's loca must be).
pub fn font(b: &mut Bytes<'_>) -> Vec<u8> {
    let glyphs = 1 + usize::from(b.byte());
    let mut cuts: Vec<usize> = (0..glyphs).map(|_| b.u16()).collect();
    let glyf = b.take(1 << 16).to_vec();
    for c in &mut cuts {
        *c = if glyf.is_empty() {
            0
        } else {
            *c % (glyf.len() + 1)
        };
    }
    cuts.sort_unstable();
    let mut loca = 0u32.to_be_bytes().to_vec();
    for c in cuts {
        loca.extend_from_slice(&(c as u32).to_be_bytes());
    }
    let mut head = vec![0u8; 54];
    head[51] = 1;
    let tables: [(&[u8; 4], &Vec<u8>); 3] = [(b"glyf", &glyf), (b"head", &head), (b"loca", &loca)];
    let mut out = vec![0, 1, 0, 0, 0, 3, 0, 32, 0, 1, 0, 16];
    let mut at = 12 + 16 * tables.len();
    for (tag, t) in tables {
        out.extend_from_slice(&tag[..]);
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(at as u32).to_be_bytes());
        out.extend_from_slice(&(t.len() as u32).to_be_bytes());
        at += t.len().next_multiple_of(4);
    }
    for (_, t) in tables {
        out.extend_from_slice(t);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    // The font layer takes fonts of 4 KiB and more.
    out.resize(out.len().max(4 << 10), 0);
    out
}

/// A gzip member of `plain` (named if `named`), or `plain`'s bytes repeated in stored and
/// deflated zip entries, as the input picks.
pub fn archive(b: &mut Bytes<'_>) -> Vec<u8> {
    let kind = b.byte();
    let copies = 1 + usize::from(b.byte() % 16);
    let plain = b.take(1 << 14).repeat(copies);
    let level = kind % 10;
    let data = miniz_oxide::deflate::compress_to_vec(&plain, level);
    let mut out = Vec::new();
    if kind & 0x10 == 0 {
        out.extend_from_slice(&[
            0x1f,
            0x8b,
            8,
            if kind & 0x20 != 0 { 8 } else { 0 },
            0,
            0,
            0,
            0,
            0,
            3,
        ]);
        if kind & 0x20 != 0 {
            out.extend_from_slice(b"name\0");
        }
        out.extend_from_slice(&data);
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(&(plain.len() as u32).to_le_bytes());
    } else {
        for (k, (method, body)) in [(8u16, &data[..]), (0, &plain[..])].into_iter().enumerate() {
            out.extend_from_slice(b"PK\x03\x04");
            out.extend_from_slice(&[20, 0, 0, 0]);
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&[0; 8]);
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(&(plain.len() as u32).to_le_bytes());
            out.extend_from_slice(&5u16.to_le_bytes());
            out.extend_from_slice(&[0, 0]);
            out.extend_from_slice(format!("e{k}.tx").as_bytes());
            out.extend_from_slice(body);
        }
    }
    out
}
