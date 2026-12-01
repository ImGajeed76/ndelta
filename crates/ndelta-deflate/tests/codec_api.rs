//! The published API's promises: constructors that promise an `Option` return one for any
//! input, settings out of range are refused where they are packed, and every public type
//! prints something with `{:?}`.

use ndelta_deflate::inflate::{STORED, inflate_tokens};
use ndelta_deflate::zlib::{Following, Settings, Strategy, Tool, deflate};

fn stream_of(plain: &[u8]) -> Vec<u8> {
    deflate(plain, Settings::default())
}

#[cfg(feature = "correct")]
#[test]
fn corrections_base_takes_any_block_ranges() {
    let plain: Vec<u8> = (0..20_000u32).flat_map(|i| format!("line {} of {}\n", i % 97, i % 13).into_bytes()).collect();
    let mut stream = inflate_tokens(&stream_of(&plain), usize::MAX).expect("inflates");
    assert!(ndelta_deflate::correct::Base::new(&stream).is_some());
    // A block whose tokens reach past the stream's: no base, no panic.
    let k = stream.blocks.iter().position(|b| !b.tokens.is_empty()).expect("a block with tokens");
    let len = stream.tokens.len();
    stream.blocks[k].tokens = len..len + 1;
    assert!(ndelta_deflate::correct::Base::new(&stream).is_none());
    stream.blocks[k].tokens = 0..len + 1;
    assert!(ndelta_deflate::correct::Base::new(&stream).is_none());
}

#[test]
fn settings_pack_only_in_range() {
    for s in [Settings::default(), Settings { level: 9, mem_level: 9, window_bits: 15, strategy: Strategy::Default, tool: Tool::Gzip }] {
        assert_eq!(Settings::from_bytes(s.to_bytes()), Some(s));
    }
    for bad in [
        Settings { level: 12, ..Settings::default() },
        Settings { mem_level: 0, ..Settings::default() },
        Settings { window_bits: 8, ..Settings::default() },
        Settings { tool: Tool::Chromium, mem_level: 9, ..Settings::default() },
    ] {
        assert!(std::panic::catch_unwind(|| bad.to_bytes()).is_err(), "{bad:?}");
    }
}

#[test]
fn opaque_types_print() {
    let plain = b"abcabcabcabc".repeat(100);
    let len = u32::try_from(plain.len()).expect("1200 bytes");
    let following = Following::new(&plain, vec![STORED | len]).expect("tokens make the text");
    let shown = format!("{following:?}");
    assert!(shown.starts_with("Following") && shown.len() < 64, "{shown}");
    let plain: Vec<u8> = (0..50_000u32).flat_map(|i| format!("{} ", i % 1013).into_bytes()).collect();
    let tokens = inflate_tokens(&stream_of(&plain), usize::MAX).expect("inflates").tokens;
    let shown = std::sync::Mutex::new(Vec::new());
    let stream = ndelta_deflate::zlib::write_tokens(&plain, Settings::default(), &tokens, false, |n, f| {
        let pieces: Vec<_> = (0..n).map(f).collect();
        shown.lock().expect("not poisoned").extend(pieces.iter().map(|p| format!("{p:?}")));
        pieces
    });
    assert_eq!(stream, stream_of(&plain));
    let shown = shown.into_inner().expect("not poisoned");
    assert!(!shown.is_empty() && shown.iter().all(|p| p.starts_with("Piece") && p.len() < 64), "{shown:?}");
}
