//! Deflate streams for ndelta's container layer, without third-party code.
//!
//! - [`inflate`]: RFC 1951 decoding, optionally recording the blocks, code lengths and
//!   literals/copies a stream is made of.
//! - [`zlib`]: a deflate that makes the same decisions as zlib 1.3.1 for every level,
//!   memory level, window size and strategy, so that it writes the same bytes: a stream zlib
//!   wrote is stored as its plain text and a few bytes of settings ([`zlib::find`]).
//! - [`correct`]: corrections that rebuild any other deflate stream from its plain text,
//!   coding where it differs from a zlib-like prediction.
//!
//! ```
//! use ndelta_deflate::zlib::{Settings, Strategy, deflate};
//! let plain = b"one two three, one two three, one two three".repeat(20);
//! let stream = deflate(&plain, Settings::default());
//! assert_eq!(ndelta_deflate::inflate::inflate(&stream, 1 << 20).map(|s| s.plain.into_owned()), Ok(plain));
//! ```
//!
//! The crate is `no_std` (it needs `alloc`). Research builds (`RUSTFLAGS="--cfg ndelta_knobs"`,
//! not a Cargo feature) add a switch read from the environment, `NDCHOOSE`, which prints the
//! corrections' choices to standard error: a library that reads the environment would surprise.

#![no_std]
// Growth the input decides goes through this crate's fallible helpers, or says what bounds it (C22,
// `clippy.toml`): the plain forms refused here.
#![cfg_attr(not(test), deny(clippy::disallowed_methods))]

extern crate alloc;
#[cfg(any(ndelta_knobs, test))]
extern crate std;

/// Prints research output (`NDCHOOSE`) to standard error; nothing without `ndelta_knobs`.
#[cfg(feature = "correct")]
macro_rules! research_print {
    ($($arg:tt)*) => {
        #[cfg(ndelta_knobs)]
        std::eprintln!($($arg)*);
    };
}

/// Whether the research switch `name` is set in the environment (never without `ndelta_knobs`, where
/// it is a constant and the research code folds away).
#[cfg(feature = "correct")]
pub(crate) fn research_switch(name: &str) -> bool {
    #[cfg(ndelta_knobs)]
    return std::env::var_os(name).is_some();
    #[cfg(not(ndelta_knobs))]
    return {
        let _ = name;
        false
    };
}

#[cfg(feature = "correct")]
pub mod correct;
pub mod inflate;
#[cfg(kani)]
mod proofs;
#[cfg(feature = "correct")]
mod rc;
mod trees;
pub mod zlib;

/// Makes room in `out` for `n` items more: as writing them would (`Vec`'s doubling), else by
/// half its capacity up to what a `Vec` holds, else by half that and so on (so that growth stays
/// amortized where a reallocation copies, up to what the allocator gives), else for the `n`
/// alone; `None` where it cannot grow. A write's own growth panics past what a `Vec` holds
/// ("capacity overflow": on 32-bit targets, doubling past 1 GiB) and aborts where the memory is
/// not given (C17). The half step alone asked past 4/3 GiB for more than a `Vec` holds, and
/// musl's `malloc` refuses 2 GiB less 4 KiB: every write then grew exactly (council round 13).
pub(crate) fn make_room<T>(out: &mut alloc::vec::Vec<T>, n: usize) -> Option<()> {
    #[cfg(test)]
    if faults::due() {
        return None;
    }
    if out.try_reserve(n).is_err() {
        let most = isize::MAX.unsigned_abs() / size_of::<T>().max(1);
        let mut more = (out.capacity() / 2).min(most.saturating_sub(out.len()));
        while more > n && out.try_reserve_exact(more).is_err() {
            more /= 2;
        }
        if more <= n {
            out.try_reserve_exact(n).ok()?;
        }
    }
    Some(())
}

/// Fault injection for the unit tests: the `k`-th [`make_room`] on this thread after
/// [`faults::fail`] fails, as where a stream's tokens cannot be held (C21).
#[cfg(test)]
pub(crate) mod faults {
    use core::cell::Cell;

    std::thread_local! {
        static LEFT: Cell<usize> = const { Cell::new(usize::MAX) };
    }

    /// Fails the `k`-th [`super::make_room`] from now on this thread (0: the next).
    pub(crate) fn fail(k: usize) {
        LEFT.with(|l| l.set(k));
    }

    pub(super) fn due() -> bool {
        LEFT.with(|l| match l.get() {
            usize::MAX => false,
            0 => {
                l.set(usize::MAX);
                true
            }
            k => {
                l.set(k - 1);
                false
            }
        })
    }
}

/// Why a stream could not be inflated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// The data ends inside the stream.
    Truncated,
    /// The data is not a deflate stream.
    Corrupt,
    /// The plain text would exceed the limit given, or the memory for it cannot be allocated.
    Limit,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::Truncated => "deflate stream truncated",
            Self::Corrupt => "not a deflate stream",
            Self::Limit => "deflate output exceeds limit or out of memory",
        })
    }
}

impl core::error::Error for Error {}

#[cfg(all(test, feature = "correct"))]
mod tests {
    /// The environment is read only with `knobs` (PATH is set wherever tests run).
    #[test]
    fn research_switches_read_the_environment_only_with_knobs() {
        assert_eq!(super::research_switch("PATH"), cfg!(ndelta_knobs));
    }
}
