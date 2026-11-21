//! Hostile deltas (decoder hardening before the format freeze, exec round HARDEN, from the second
//! independent review): each is refused, never a panic, a stack overflow or a huge allocation,
//! and every entry point gives the same answer.

#![cfg(feature = "std")]
#![allow(clippy::unwrap_used)]

/// A reader giving at most `chunk` bytes a call.
struct Chunked<'a> {
    data: &'a [u8],
    chunk: usize,
}

impl std::io::Read for Chunked<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = buf.len().min(self.chunk).min(self.data.len());
        buf[..n].copy_from_slice(&self.data[..n]);
        self.data = &self.data[n..];
        Ok(n)
    }
}

fn error(e: &std::io::Error) -> ndelta::Error {
    *e.get_ref().and_then(|e| e.downcast_ref::<ndelta::Error>()).unwrap_or_else(|| panic!("not an ndelta error: {e}"))
}

/// What every decoder entry point makes of `delta` against `base` with `options` (decode on one
/// and two threads, `Decoder`, both stream decoders reading 7 bytes a call, `decode_mapped_mut`):
/// they must agree; returns their answer.
fn decoded(base: &[u8], delta: &[u8], options: ndelta::DecodeOptions) -> Result<Vec<u8>, ndelta::Error> {
    let mut results = vec![
        ("decode, 1 thread", ndelta::decode_with(base, delta, options.threads(1))),
        ("decode, 2 threads", ndelta::decode_with(base, delta, options.threads(2))),
    ];
    let mut out = Vec::new();
    results.push(("Decoder", ndelta::Decoder::new().decode_into(base, delta, options, &mut out).map(|()| out)));
    let mut out = Vec::new();
    results.push(("decode_stream", ndelta::decode_stream(base, Chunked { data: delta, chunk: 7 }, &mut out, options).map(|_| out).map_err(|e| error(&e))));
    let mut out = Vec::new();
    let stream_mut = ndelta::decode_stream_mut(&mut base.to_vec(), Chunked { data: delta, chunk: 7 }, &mut out, options);
    results.push(("decode_stream_mut", stream_mut.map(|_| out).map_err(|e| error(&e))));
    let mut out = Vec::new();
    results.push(("decode_mapped_mut", ndelta::decode_mapped_mut(&mut base.to_vec(), delta, &mut out, options).map(|_| out).map_err(|e| error(&e))));
    for (name, r) in &results[1..] {
        assert!(*r == results[0].1, "{name}: {:?}, decode: {:?}", r.as_ref().map(Vec::len), results[0].1.as_ref().map(Vec::len));
    }
    results.swap_remove(0).1
}

/// [`decoded`] with no output limit, and `decoded_len` and `describe` agreeing on a refusal.
fn refused(base: &[u8], delta: &[u8], expected: ndelta::Error) {
    assert_eq!(decoded(base, delta, ndelta::DecodeOptions::default()), Err(expected));
    assert_eq!(ndelta::decoded_len(base.len(), delta), Err(expected), "decoded_len");
    assert_eq!(ndelta::describe(base.len(), delta).map(|d| d.2), Err(expected), "describe");
}

/// A core delta rebuilding "x" from the empty base.
fn core() -> Vec<u8> {
    ndelta::encode(&b""[..], b"x")
}

/// Layers nested deeper than the grammar allows (each kind once on the way to the core delta)
/// are refused before anything recurses (review 2, finding 3: stack overflows).
#[test]
fn deep_nesting_is_refused_without_recursing() {
    for (unit, n) in [(&[0x70u8, 0, 0][..], 50_000), (&[0x80, 0, 0][..], 50_000), (&[0x40, 0, 0, 0][..], 50_000), (&[0x20, 8, 0, 0x08, 1, 0][..], 50_000)] {
        let mut delta = unit.repeat(n);
        delta.extend_from_slice(&core());
        let d = decoded(b"", &delta, ndelta::DecodeOptions::default());
        assert!(d.is_err(), "{unit:x?}");
        assert!(ndelta::decoded_len(0, &delta).is_err() && ndelta::describe(0, &delta).is_err());
    }
    let mut chain = [0x20u8, 1].repeat(100_000);
    chain.extend_from_slice(&core());
    refused(b"", &chain, ndelta::Error::Corrupt);
}

/// A layer kind twice on the way to the core delta, a history layer or a checked delta inside a
/// layer, filter 8 inside filter 14: corrupt to every entry point (findings 3, 11).
#[test]
fn layers_follow_the_grammar() {
    let core = core();
    let with = |head: &[u8], inner: &[u8]| [head, inner].concat();
    let checked = with(&[0xb0], &with(&core, &[0, 0, 0, 0]));
    for head in [&[0x70u8, 0, 0][..], &[0x80, 0, 0], &[0xa0, 0], &[0x40, 0, 0, 0], &[0x20, 8, 0], &[0x20, 14, 0]] {
        refused(b"", &with(head, &checked), ndelta::Error::Corrupt);
        refused(b"", &with(head, &with(&[0x04], &core)), ndelta::Error::Corrupt);
        refused(b"", &with(head, &with(head, &core)), ndelta::Error::Corrupt);
    }
    refused(b"", &with(&[0x20, 14, 0, 0x20, 8, 0], &core), ndelta::Error::Corrupt);
    // A simple filter wraps a core delta only (finding 11a: a reference inside gave NeedsEarlier
    // to some entry points, Corrupt to others).
    refused(b"", &[0x20, 8, 0, 0x20, 1, 0x04], ndelta::Error::Corrupt);
}

/// A history reference wraps any delta but another history layer or reference, as the history
/// layer does (finding 14), and a reference alone (a revert) is described (finding 11c).
#[test]
fn references_wrap_no_history() {
    let delta = [&[0x04u8, 0x08, 1, 0][..], &core()].concat();
    let history = [ndelta::Version::Data(b""), ndelta::Version::Data(b"")];
    assert_eq!(ndelta::decode(&history[..], &delta), Err(ndelta::Error::Corrupt));
    assert_eq!(ndelta::describe(0, &delta).map(|d| d.2), Err(ndelta::Error::Corrupt));
    let (layers, _, back) = ndelta::describe(0, &[0x04]).unwrap();
    assert_eq!((layers.len(), back), (1, 2));
}
