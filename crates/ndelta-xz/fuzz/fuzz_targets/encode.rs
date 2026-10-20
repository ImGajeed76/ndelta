//! Encoding gives liblzma's bytes at every preset, check and block size; the first input
//! bytes choose them, the rest is the text.
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let [a, b, rest @ ..] = data else {
        return;
    };
    let level = a % 10;
    let extreme = a & 0x80 != 0;
    let check = [0, 1, 4, 10][usize::from(b & 3)];
    let block_size = [0u64, 1, 7, 4096, 65_536][usize::from(b >> 2) % 5];
    let ours = ndelta_xz::encode(rest, ndelta_xz::Params { level, extreme, check, block_size }).expect("encode");
    let preset = u32::from(level) | if extreme { 1 << 31 } else { 0 };
    let check = match check {
        0 => liblzma::stream::Check::None,
        1 => liblzma::stream::Check::Crc32,
        4 => liblzma::stream::Check::Crc64,
        _ => liblzma::stream::Check::Sha256,
    };
    let mut stream = if block_size == 0 {
        liblzma::stream::Stream::new_easy_encoder(preset, check).expect("encoder")
    } else {
        liblzma::stream::MtStreamBuilder::new().preset(preset).check(check).block_size(block_size).threads(1).encoder().expect("encoder")
    };
    let mut theirs = Vec::with_capacity(rest.len() * 2 + 4096);
    loop {
        let read = usize::try_from(stream.total_in()).unwrap_or(0);
        if theirs.len() == theirs.capacity() {
            theirs.reserve(4096);
        }
        if stream.process_vec(&rest[read..], &mut theirs, liblzma::stream::Action::Finish).expect("encode")
            == liblzma::stream::Status::StreamEnd
        {
            break;
        }
    }
    assert!(ours == theirs, "differs from liblzma");
    assert_eq!(ndelta_xz::decode(&ours, rest.len()).map(|d| d.1), Some(rest.to_vec()));
});
