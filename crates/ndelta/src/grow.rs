//! Growth whose size the input decides, fallible by type (C21): a `Vec` that grows by what the
//! base, the new data or the delta holds grows through [`Grow`] (or is made by [`collected`]), and
//! a count they declare is reserved through [`crate::room`]. Clippy refuses the plain forms in the
//! library (`clippy.toml`); a growth bounded otherwise (a constant, a buffer already held) says
//! why where it stays plain.
//!
//! On 64-bit targets no such growth can pass what a `Vec` holds: it would take more memory than
//! the address space has. [`Full`] has no values there, these are the plain operations, and a `?`
//! on them compiles away. On 32-bit targets a `Vec` holds less than 2 GiB, and a growth past it,
//! or past what the system gives, is [`Full`] (the caller's [`Error::TooLarge`]), never a panic or
//! an abort. The unit tests build the 32-bit form on every target, with [`faults`] to fail the
//! `k`-th growth: every path from a failed growth must end in `TooLarge` or a smaller delta,
//! never in other output.

use crate::Error;
use alloc::vec::Vec;

/// A growth past what a `Vec` holds or the system gives (32-bit targets).
#[cfg(all(target_pointer_width = "64", not(test)))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Full {}

/// A growth past what a `Vec` holds or the system gives (32-bit targets).
#[cfg(any(not(target_pointer_width = "64"), test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Full;

impl From<Full> for Error {
    #[inline(always)]
    fn from(full: Full) -> Self {
        #[cfg(all(target_pointer_width = "64", not(test)))]
        match full {}
        #[cfg(any(not(target_pointer_width = "64"), test))]
        {
            let Full = full;
            Error::TooLarge
        }
    }
}

/// `Vec` growth as [`Full`] where it cannot be had: on 64-bit targets the plain operations.
pub(crate) trait Grow<T> {
    /// `push`, growing as it does.
    fn grown(&mut self, value: T) -> Result<(), Full>;
    /// `extend` from an iterator, growing as it does.
    fn grown_from(&mut self, values: impl IntoIterator<Item = T>) -> Result<(), Full>;
    /// Room for `more` elements as `reserve` makes it, where that can fail (32-bit targets): the
    /// pushes and extends after it, within it, need no check of their own. On 64-bit targets
    /// nothing (the growth that follows reserves as it did).
    #[cfg_attr(all(target_pointer_width = "64", not(test), not(feature = "fonts")), allow(dead_code))] // fonts' and 32-bit targets' only
    fn room_for(&mut self, more: usize) -> Result<(), Full>;
}

impl<T> Grow<T> for Vec<T> {
    #[inline(always)]
    fn grown(&mut self, value: T) -> Result<(), Full> {
        #[cfg(all(test, feature = "std"))]
        faults::check()?;
        #[cfg(any(not(target_pointer_width = "64"), test))]
        if self.len() == self.capacity() {
            // As `push` grows (amortized), refused instead of a panic or an abort.
            self.try_reserve(1).map_err(|_| Full)?;
        }
        #[allow(clippy::disallowed_methods)]
        self.push(value);
        Ok(())
    }

    #[inline(always)]
    fn grown_from(&mut self, values: impl IntoIterator<Item = T>) -> Result<(), Full> {
        #[cfg(all(target_pointer_width = "64", not(test)))]
        #[allow(clippy::disallowed_methods)]
        self.extend(values);
        #[cfg(any(not(target_pointer_width = "64"), test))]
        for value in values {
            self.grown(value)?;
        }
        Ok(())
    }

    #[inline(always)]
    fn room_for(&mut self, more: usize) -> Result<(), Full> {
        #[cfg(all(test, feature = "std"))]
        faults::check()?;
        #[cfg(any(not(target_pointer_width = "64"), test))]
        self.try_reserve(more).map_err(|_| Full)?;
        #[cfg(all(target_pointer_width = "64", not(test)))]
        let _ = more;
        Ok(())
    }
}

/// Room in `map` for `more` entries where that can fail (32-bit targets; there `stream`'s
/// index of a zip by name is made so, and on 64-bit targets by `collect`).
#[cfg(all(feature = "std", any(not(target_pointer_width = "64"), test)))]
#[inline(always)]
pub(crate) fn map_room<K: Eq + core::hash::Hash, V, S: core::hash::BuildHasher>(map: &mut std::collections::HashMap<K, V, S>, more: usize) -> Result<(), Full> {
    #[cfg(all(test, feature = "std"))]
    faults::check()?;
    map.try_reserve(more).map_err(|_| Full)
}

/// Room for `count` elements, a count of things the input holds (a declared one goes through
/// [`crate::room`], fallible on every target).
#[inline(always)]
#[allow(clippy::unnecessary_wraps)] // fallible on 32-bit targets
pub(crate) fn with_room<T>(count: usize) -> Result<Vec<T>, Full> {
    #[cfg(all(target_pointer_width = "64", not(test)))]
    #[allow(clippy::disallowed_methods)]
    return Ok(Vec::with_capacity(count));
    #[cfg(any(not(target_pointer_width = "64"), test))]
    {
        #[cfg(all(test, feature = "std"))]
        faults::check()?;
        let mut v = Vec::new();
        v.try_reserve_exact(count).map_err(|_| Full)?;
        Ok(v)
    }
}

/// `values` collected, as [`Grow::grown_from`] grows.
#[inline(always)]
#[allow(clippy::unnecessary_wraps)] // fallible on 32-bit targets
pub(crate) fn collected<T>(values: impl IntoIterator<Item = T>) -> Result<Vec<T>, Full> {
    #[cfg(all(target_pointer_width = "64", not(test)))]
    #[allow(clippy::disallowed_methods)]
    return Ok(values.into_iter().collect());
    #[cfg(any(not(target_pointer_width = "64"), test))]
    {
        let mut v = Vec::new();
        v.grown_from(values)?;
        Ok(v)
    }
}

/// Fault injection for the unit tests: the `k`-th growth on this thread after [`faults::fail`]
/// fails as on a 32-bit target out of room (one growth, then they succeed again); with
/// [`faults::fail_workers`], the `k`-th on each worker thread this one starts ([`crate::parallel`],
/// [`crate::run_all`]). Growths are [`Grow`]'s, [`with_room`], [`collected`], [`map_room`] and
/// the count reservations of [`crate::room`] and [`crate::held`] (council round 16, Opus O2: those
/// and the workers' were not reached).
#[cfg(all(test, feature = "std"))]
pub(crate) mod faults {
    use super::Full;
    use core::cell::Cell;

    std::thread_local! {
        /// Growths before the one that fails (`usize::MAX`: none), and those seen since.
        static LEFT: Cell<(usize, usize)> = const { Cell::new((usize::MAX, 0)) };
        /// The growth that fails on each worker this thread starts (`usize::MAX`: none).
        static WORKERS: Cell<usize> = const { Cell::new(usize::MAX) };
    }

    /// Fails the `k`-th growth on each worker thread this one starts from now on (`usize::MAX`:
    /// none).
    pub(crate) fn fail_workers(k: usize) {
        WORKERS.with(|w| w.set(k));
    }

    /// What a worker this thread starts is to fail ([`fail_workers`]): taken before it starts.
    pub(crate) fn for_workers() -> usize {
        WORKERS.with(Cell::get)
    }

    /// Fails the `k`-th growth from now on this thread (0: the next).
    pub(crate) fn fail(k: usize) {
        LEFT.with(|l| l.set((k, 0)));
    }

    /// The growths seen on this thread since [`fail`], and whether the one it named came.
    pub(crate) fn seen() -> (usize, bool) {
        LEFT.with(|l| {
            let (left, seen) = l.get();
            (seen, left == usize::MAX)
        })
    }

    /// `f` with no growth failing (counted still), the one named after it as before.
    pub(crate) fn none<R>(f: impl FnOnce() -> R) -> R {
        let (left, _) = LEFT.with(Cell::get);
        LEFT.with(|l| l.set((usize::MAX, l.get().1)));
        let r = f();
        LEFT.with(|l| l.set((left, l.get().1)));
        r
    }

    pub(crate) fn check() -> Result<(), Full> {
        LEFT.with(|l| {
            let (left, seen) = l.get();
            match left {
                usize::MAX => {
                    l.set((left, seen + 1));
                    Ok(())
                }
                0 => {
                    l.set((usize::MAX, seen + 1));
                    Err(Full)
                }
                _ => {
                    l.set((left - 1, seen + 1));
                    Ok(())
                }
            }
        })
    }
}
