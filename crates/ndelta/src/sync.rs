//! Threads, locks and values built on first use. With `std` they are the standard library's;
//! without it there is one thread, and the lock and the lazy value are built on atomics.

use alloc::vec::Vec;

#[cfg(feature = "std")]
pub(crate) use std::sync::OnceLock as Once;

/// A value built on first use, as `std::sync::OnceLock`. Threads that race to build it each
/// build one; the first stored is kept and the others are dropped.
#[cfg(not(feature = "std"))]
pub(crate) struct Once<T> {
    value: core::sync::atomic::AtomicPtr<T>,
    owns: core::marker::PhantomData<alloc::boxed::Box<T>>,
}

#[cfg(not(feature = "std"))]
#[allow(unsafe_code)]
mod once {
    use super::Once;
    use alloc::boxed::Box;
    use core::sync::atomic::{AtomicPtr, Ordering};

    // SAFETY: `&Once<T>` hands out `&T` to any thread and the value is dropped by whichever
    // thread drops the `Once`, as `OnceLock`'s bounds.
    unsafe impl<T: Send + Sync> Sync for Once<T> {}

    impl<T> Once<T> {
        pub(crate) const fn new() -> Self {
            Self { value: AtomicPtr::new(core::ptr::null_mut()), owns: core::marker::PhantomData }
        }

        pub(crate) fn get(&self) -> Option<&T> {
            let ptr = self.value.load(Ordering::Acquire);
            // SAFETY: a non-null pointer came from `Box::into_raw` and lives as long as `self`.
            (!ptr.is_null()).then(|| unsafe { &*ptr })
        }

        pub(crate) fn get_or_init(&self, make: impl FnOnce() -> T) -> &T {
            if let Some(value) = self.get() {
                return value;
            }
            let built = Box::into_raw(Box::new(make()));
            let kept = match self.value.compare_exchange(
                core::ptr::null_mut(),
                built,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => built,
                Err(other) => {
                    // SAFETY: `built` came from `Box::into_raw` and was never shared.
                    drop(unsafe { Box::from_raw(built) });
                    other
                }
            };
            // SAFETY: as in `get`.
            unsafe { &*kept }
        }
    }

    impl<T> Drop for Once<T> {
        fn drop(&mut self) {
            let ptr = *self.value.get_mut();
            if !ptr.is_null() {
                // SAFETY: the pointer came from `Box::into_raw` and is dropped once, here.
                drop(unsafe { Box::from_raw(ptr) });
            }
        }
    }

    impl<T> Default for Once<T> {
        fn default() -> Self {
            Self::new()
        }
    }

    impl<T: core::fmt::Debug> core::fmt::Debug for Once<T> {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_tuple("Once").field(&self.get()).finish()
        }
    }
}

/// A lock around `T`: `std::sync::Mutex` (a panic while it is held does not poison it), or a
/// spin lock without `std`.
#[derive(Debug, Default)]
pub(crate) struct Lock<T>(#[cfg(feature = "std")] std::sync::Mutex<T>, #[cfg(not(feature = "std"))] spin::Spin<T>);

impl<T> Lock<T> {
    pub(crate) const fn new(value: T) -> Self {
        #[cfg(feature = "std")]
        return Self(std::sync::Mutex::new(value));
        #[cfg(not(feature = "std"))]
        return Self(spin::Spin::new(value));
    }

    pub(crate) fn lock(&self) -> impl core::ops::DerefMut<Target = T> + '_ {
        #[cfg(feature = "std")]
        return self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        #[cfg(not(feature = "std"))]
        return self.0.lock();
    }
}

#[cfg(not(feature = "std"))]
#[allow(unsafe_code)]
mod spin {
    use core::cell::UnsafeCell;
    use core::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    pub(crate) struct Spin<T> {
        held: AtomicBool,
        value: UnsafeCell<T>,
    }

    // SAFETY: the value is reached only through a guard, and one guard exists at a time.
    unsafe impl<T: Send> Sync for Spin<T> {}

    impl<T> core::fmt::Debug for Spin<T> {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("Spin")
        }
    }

    pub(crate) struct Guard<'a, T>(&'a Spin<T>);

    impl<T> Spin<T> {
        pub(crate) const fn new(value: T) -> Self {
            Self { held: AtomicBool::new(false), value: UnsafeCell::new(value) }
        }

        pub(crate) fn lock(&self) -> Guard<'_, T> {
            while self.held.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
                core::hint::spin_loop();
            }
            Guard(self)
        }
    }

    impl<T> core::ops::Deref for Guard<'_, T> {
        type Target = T;
        fn deref(&self) -> &T {
            // SAFETY: this guard holds the lock.
            unsafe { &*self.0.value.get() }
        }
    }

    impl<T> core::ops::DerefMut for Guard<'_, T> {
        fn deref_mut(&mut self) -> &mut T {
            // SAFETY: this guard holds the lock.
            unsafe { &mut *self.0.value.get() }
        }
    }

    impl<T> Drop for Guard<'_, T> {
        fn drop(&mut self) {
            self.0.held.store(false, Ordering::Release);
        }
    }
}

/// Whether the environment variable `name` is set (research switches).
#[cfg(feature = "research")]
pub(crate) fn env(name: &str) -> bool {
    std::env::var_os(name).is_some()
}

/// Whether this target runs threads: not WebAssembly without atomics (`wasm32-wasip1`,
/// `wasm32-unknown-unknown`), where `std` has none and spawning one panics. There the work a
/// number of threads would share is done by this one, split the same way, so that deltas are
/// the same as where it runs on threads.
pub(crate) const THREADS: bool = !cfg!(all(target_family = "wasm", not(target_feature = "atomics")));

/// Threads to use: those available with `std`, one without.
pub(crate) fn threads_available() -> usize {
    #[cfg(feature = "std")]
    {
        static THREADS: Once<usize> = Once::new();
        *THREADS.get_or_init(|| std::thread::available_parallelism().map_or(1, core::num::NonZero::get))
    }
    #[cfg(not(feature = "std"))]
    1
}

/// Runs `work` for every index below `count` on up to `threads` threads, in any order; returns
/// the results by index.
pub(crate) fn parallel<T: Send>(count: usize, threads: usize, work: impl Fn(usize) -> T + Sync) -> Vec<T> {
    #[cfg(feature = "std")]
    if THREADS && threads.min(count) > 1 {
        // Each result in its own slot: the threads' loop below is one function for every
        // caller (it was generic, with a sort of the results, at each call site: code size).
        let slots: Vec<std::sync::Mutex<Option<T>>> = (0..count).map(|_| std::sync::Mutex::new(None)).collect();
        run_indexed(count, threads, &|i| {
            let result = work(i);
            *slots[i].lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(result);
        });
        return slots
            .into_iter()
            .map(|slot| slot.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner).expect("every index ran"))
            .collect();
    }
    let _ = threads;
    (0..count).map(work).collect()
}

/// Calls `job` for every index below `count` on up to `threads` threads, each taking the next
/// index as it finishes one. This thread is one of them and takes index 0 first, with its warm
/// caches and spare index tables.
#[cfg(feature = "std")]
#[inline(never)]
fn run_indexed(count: usize, threads: usize, job: &(dyn Fn(usize) + Sync)) {
    let next = core::sync::atomic::AtomicUsize::new(1);
    // The decode threads asked for, as in the thread that starts these.
    let asked = crate::asked_threads();
    let work = || {
        let _scope = crate::ThreadsScope::new(asked);
        loop {
            let i = next.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            if i >= count {
                break;
            }
            job(i);
        }
    };
    std::thread::scope(|scope| {
        let workers: Vec<_> = (1..threads.min(count)).map(|_| scope.spawn(work)).collect();
        job(0);
        work();
        for w in workers {
            w.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        }
    });
}

/// Runs every job, each on a thread of its own with `std` (the last on this one); returns
/// their results in order.
pub(crate) fn run_all<R: Send, F: FnOnce() -> R + Send>(jobs: Vec<F>) -> Vec<R> {
    #[cfg(feature = "std")]
    if THREADS && jobs.len() > 1 {
        let mut jobs = jobs;
        let last = jobs.pop();
        let asked = crate::asked_threads();
        return std::thread::scope(|scope| {
            let workers: Vec<_> = jobs
                .into_iter()
                .map(|job| {
                    scope.spawn(move || {
                        let _scope = crate::ThreadsScope::new(asked);
                        job()
                    })
                })
                .collect();
            let last = last.map(|job| job());
            let mut results: Vec<R> = workers
                .into_iter()
                .map(|w| w.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
                .collect();
            results.extend(last);
            results
        });
    }
    jobs.into_iter().map(|job| job()).collect()
}
