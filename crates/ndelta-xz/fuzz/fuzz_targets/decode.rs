//! Decoding arbitrary bytes never panics, and accepts a stream only where liblzma decodes it
//! to the same contents.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let ours = ndelta_xz::decode(data, 1 << 20);
    if let Some((used, plain)) = ours {
        let mut stream = liblzma::stream::Stream::new_stream_decoder(u64::MAX, 0).expect("decoder");
        let mut out = Vec::with_capacity(plain.len() + 1);
        let status = stream.process_vec(&data[..used], &mut out, liblzma::stream::Action::Finish);
        assert!(matches!(status, Ok(liblzma::stream::Status::StreamEnd)), "liblzma refuses a stream we accept");
        assert_eq!(out, plain);
    }
});
