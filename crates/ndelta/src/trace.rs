//! Test builds only: the format values decodes read on this thread, for the frozen corpus's
//! coverage (`frozen.rs`): every value the decoder accepts must come up in a stored delta.
#![allow(clippy::disallowed_methods)] // C21 roll-out: this module's growth is not yet through crate::grow

use std::cell::RefCell;
use std::collections::BTreeSet;

std::thread_local! {
    static SEEN: RefCell<Option<BTreeSet<(&'static str, u64)>>> = const { RefCell::new(None) };
}

/// Notes that a decode read `value` for `what` (while [`recording`]).
pub(crate) fn note(what: &'static str, value: u64) {
    SEEN.with(|seen| {
        if let Some(seen) = seen.borrow_mut().as_mut() {
            seen.insert((what, value));
        }
    });
}

/// What `f` returns, and the values decodes on this thread noted meanwhile.
// The coverage test, the only user, needs every feature.
#[cfg_attr(not(all(feature = "containers", feature = "corrections", feature = "xz", feature = "zstd", feature = "jvm", feature = "fonts", feature = "base64", feature = "words", feature = "cm")), allow(dead_code))]
pub(crate) fn recording<T>(f: impl FnOnce() -> T) -> (T, BTreeSet<(&'static str, u64)>) {
    SEEN.with(|seen| *seen.borrow_mut() = Some(BTreeSet::new()));
    let out = f();
    (out, SEEN.with(|seen| seen.borrow_mut().take().unwrap_or_default()))
}
