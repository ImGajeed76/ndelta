//! Threads, locks and values built on first use. With `std` they are the standard library's;
//! without it there is one thread, and the lock and the lazy value are built on atomics.

use alloc::vec::Vec;

use crate::Error;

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

    /// The lock, held. Not `Sync` by its marker (`Cell` is `Send`, not `Sync`) but where `T` is:
    /// a shared `&Guard` hands out `&T` on any thread that holds it.
    pub(crate) struct Guard<'a, T>(&'a Spin<T>, core::marker::PhantomData<core::cell::Cell<()>>);

    // SAFETY: `&Guard` reaches the value only as `&T` (`Deref`), which may be shared across
    // threads where `T: Sync`, as `std`'s `MutexGuard`.
    unsafe impl<T: Sync> Sync for Guard<'_, T> {}

    impl<T> Spin<T> {
        pub(crate) const fn new(value: T) -> Self {
            Self { held: AtomicBool::new(false), value: UnsafeCell::new(value) }
        }

        pub(crate) fn lock(&self) -> Guard<'_, T> {
            while self.held.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
                core::hint::spin_loop();
            }
            Guard(self, core::marker::PhantomData)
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

/// The memory a decode call may take besides its output, the base and what the base's streams
/// expand to, and each thread's fixed state ([`crate::DecodeOptions::max_memory`]): what a delta
/// asks for is taken from it whole before it is allocated and given back when dropped.
///
/// A step whose need does not fit beside what its own layers hold fails with
/// [`Error::TooLarge`], whatever other threads hold: the same on any number of threads. One that
/// fits waits until other threads give back enough. Waiting cannot deadlock: memory layers hold
/// while their inner deltas decode (which may take more) is held by one chain of layers at a
/// time, the *holder* (others wait for its place holding nothing), and the rest take only what
/// they give back without taking more.
pub(crate) struct Budget {
    /// The most taken at once (`usize::MAX`: no limit, nothing taken).
    limit: usize,
    /// What is taken, and whether a chain of layers is the holder.
    #[cfg(feature = "std")]
    taken: std::sync::Mutex<(usize, bool)>,
    #[cfg(not(feature = "std"))]
    taken: Lock<(usize, bool)>,
    #[cfg(feature = "std")]
    freed: std::sync::Condvar,
}

/// The budget of decodes without a memory limit.
static NO_BUDGET: Budget = Budget::new(usize::MAX);

/// The memory an output of `len` bytes takes, as the decoders make room for it: 64 bytes past
/// its end for their fixed-size copies, and 2 MiB more from 1 MiB on for a huge page to fit
/// (`codec::decode_into_room`).
pub(crate) const fn room(len: usize) -> usize {
    let room = len.saturating_add(64);
    if room >= 1 << 20 { room.saturating_add(2 << 20) } else { room }
}

/// What a layer of a decode holds from its [`Budget`], in the chain of layers it is inside.
pub(crate) struct Mem<'a> {
    budget: &'a Budget,
    /// The layer outside this one.
    outer: Option<&'a Mem<'a>>,
    /// What this layer holds: taken when it began, and the outputs of inner decodes charged to it.
    own: core::sync::atomic::AtomicUsize,
    /// Where the outputs of decodes with this are charged, if anywhere: this layer (it keeps
    /// them), or one outside.
    charge: Option<&'a Mem<'a>>,
    /// Whether this layer's chain is the budget's holder, and whether this layer made it so.
    holder: bool,
    made_holder: bool,
    /// Whether the base of decodes with this, and the layer's own, were made by a layer.
    made: Made,
    /// The hold this layer is, as [`watch`] knows it (debug builds).
    #[cfg(all(feature = "std", debug_assertions))]
    opened: Option<watch::Opened>,
}

/// Whether the base of decodes with a [`Mem`] may be one a layer made (a copy, a transform, a
/// join, rows, versions rebuilt, the caller's bytes changed in place), not the caller's bytes
/// untouched: what its streams expand to is not in `E`. Set by every hold and take, as a layer
/// takes memory for the base it makes; a layer whose inner decodes have its own base says so
/// ([`Hold::base_kept`]), so one that forgets is charged, never let past the limit.
#[derive(Clone, Copy)]
struct Made {
    /// The base of decodes with the [`Mem`].
    base: bool,
    /// The layer's own base (the chain's outside its hold): what [`Hold::base_kept`] keeps.
    own: bool,
}

impl Made {
    /// For the decodes inside a hold or take of a chain whose base is `outer`'s.
    const fn inside(outer: Self) -> Self {
        Self { base: true, own: outer.base }
    }
}

/// No memory held, from no budget.
static NO_MEM: Mem<'static> = Mem::root(&NO_BUDGET);

/// Tests: the readers of [`Lim::made`] (a container's scan, the call-site layer's base
/// tables), what they saw, on which thread.
#[cfg(all(test, feature = "std"))]
pub(crate) static SEEN_MADE: std::sync::Mutex<Vec<(std::thread::ThreadId, &'static str, bool)>> = std::sync::Mutex::new(Vec::new());

/// Tests: notes what the reader `at` saw ([`SEEN_MADE`]).
#[cfg(all(test, feature = "std"))]
pub(crate) fn seen_made(at: &'static str, lim: Lim<'_>) {
    SEEN_MADE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push((std::thread::current().id(), at, lim.made()));
}

/// The limits of a decode as its layers pass them down: the most output, and the memory its
/// layers hold.
#[derive(Clone, Copy)]
pub struct Lim<'a> {
    pub(crate) out: usize,
    mem: &'a Mem<'a>,
}

impl core::fmt::Debug for Lim<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Lim").field("out", &self.out).finish_non_exhaustive()
    }
}

/// Memory a layer holds from a decode's budget until dropped ([`Lim::hold`]).
pub(crate) struct Hold<'a> {
    mem: Mem<'a>,
}

impl Budget {
    pub(crate) const fn new(limit: usize) -> Self {
        #[cfg(feature = "std")]
        return Self { limit, taken: std::sync::Mutex::new((0, false)), freed: std::sync::Condvar::new() };
        #[cfg(not(feature = "std"))]
        Self { limit, taken: Lock::new((0, false)) }
    }

    /// What is taken, and whether a chain of layers is the holder.
    #[cfg(feature = "std")]
    fn taken(&self) -> std::sync::MutexGuard<'_, (usize, bool)> {
        self.taken.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(not(feature = "std"))]
    fn taken(&self) -> impl core::ops::DerefMut<Target = (usize, bool)> + '_ {
        self.taken.lock()
    }

    /// Takes `bytes` for a chain of layers holding `held`, and the holder's place if `holder`.
    #[cold]
    #[inline(never)]
    fn take(&self, held: usize, bytes: usize, holder: bool) -> Result<(), Error> {
        if held.saturating_add(bytes) > self.limit {
            return Err(Error::TooLarge);
        }
        let mut taken = self.taken();
        // What the chain holds fits, so what is missing other threads hold and give back (or,
        // for the holder's place, the holder: other chains wait for it holding nothing).
        #[cfg(feature = "std")]
        while taken.0.saturating_add(bytes) > self.limit || (holder && taken.1) {
            taken = self.freed.wait(taken).unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        // One thread: nothing else holds anything.
        #[cfg(not(feature = "std"))]
        if taken.0.saturating_add(bytes) > self.limit || (holder && taken.1) {
            return Err(Error::TooLarge);
        }
        taken.0 += bytes;
        taken.1 |= holder;
        Ok(())
    }

    /// Gives back `bytes`, and the holder's place if `holder`.
    #[cold]
    #[inline(never)]
    fn give(&self, bytes: usize, holder: bool) {
        let mut taken = self.taken();
        taken.0 -= bytes;
        taken.1 &= !holder;
        drop(taken);
        #[cfg(feature = "std")]
        self.freed.notify_all();
    }
}

impl<'a> Mem<'a> {
    /// The memory of a decode from `budget`, nothing held yet.
    pub(crate) const fn root(budget: &'a Budget) -> Self {
        Mem {
            budget,
            outer: None,
            own: core::sync::atomic::AtomicUsize::new(0),
            charge: None,
            holder: false,
            made_holder: false,
            made: Made { base: false, own: false },
            #[cfg(all(feature = "std", debug_assertions))]
            opened: None,
        }
    }

    /// Limits of at most `out` bytes of output with this memory.
    pub(crate) const fn lim(&'a self, out: usize) -> Lim<'a> {
        Lim { out, mem: self }
    }

    /// What the chain of layers to this one holds.
    fn held(&self) -> usize {
        let mut held = 0usize;
        let mut at = Some(self);
        while let Some(m) = at {
            held = held.saturating_add(m.own.load(core::sync::atomic::Ordering::Relaxed));
            at = m.outer;
        }
        held
    }
}

impl<'a> Lim<'a> {
    /// No memory limit, at most `out` bytes of output.
    pub(crate) const fn none(out: usize) -> Lim<'static> {
        Lim { out, mem: &NO_MEM }
    }

    /// These limits with at most `out` bytes of output.
    pub(crate) const fn with_out(self, out: usize) -> Self {
        Self { out, ..self }
    }

    /// Whether the decode has a memory limit.
    pub(crate) fn limited(self) -> bool {
        self.mem.budget.limit != usize::MAX
    }

    /// Whether a chain of layers holding memory decodes with these: work it would spread over
    /// threads that may hold memory of their own stays on this one.
    pub(crate) fn holding(self) -> bool {
        self.mem.holder
    }

    /// Whether the base of a decode with these was made by a layer ([`Made`]).
    pub(crate) fn made(self) -> bool {
        self.mem.made.base
    }

    /// What this chain of layers may still take from the budget (the same on any number of
    /// threads: what others hold they give back).
    #[cfg(any(feature = "containers", feature = "jvm", feature = "words"))]
    pub(crate) fn avail(self) -> usize {
        self.mem.budget.limit.saturating_sub(self.mem.held())
    }

    /// Checks an output of `len` bytes against the limit before it is allocated, and charges the
    /// room it takes ([`room`]) to the layer that keeps it ([`Hold::keeper`]).
    #[inline(never)]
    pub(crate) fn output(self, len: usize) -> Result<(), Error> {
        if len > self.out {
            return Err(Error::TooLarge);
        }
        if let Some(to) = self.mem.charge {
            #[cfg(all(feature = "std", debug_assertions))]
            watch::check(self.mem);
            let room = room(len);
            self.mem.budget.take(self.mem.held(), room, false)?;
            to.own.fetch_add(room, core::sync::atomic::Ordering::Relaxed);
        }
        Ok(())
    }

    /// Charges `bytes` directly to an active hold `to` in this chain (such as streaming Filter 8
    /// page hashes) against the decode's memory budget before allocating them.
    #[cfg(feature = "std")]
    #[inline(never)]
    pub(crate) fn charge(self, to: &Hold<'_>, bytes: usize) -> Result<(), Error> {
        if self.limited() && bytes > 0 {
            #[cfg(debug_assertions)]
            watch::check(self.mem);
            self.mem.budget.take(self.mem.held(), bytes, false)?;
            to.mem.own.fetch_add(bytes, core::sync::atomic::Ordering::Relaxed);
        }
        Ok(())
    }

    /// Holds `bytes` while inner decodes run, as the budget's holder (waiting for its place): the
    /// memory a layer keeps while its inner delta decodes, which may take more. The outputs of
    /// decodes with the hold's limits are charged where these charge them.
    #[inline(never)]
    pub(crate) fn hold(self, bytes: usize) -> Result<Hold<'a>, Error> {
        let mem = self.mem;
        let limited = self.limited();
        #[cfg(all(feature = "std", debug_assertions))]
        watch::check(mem);
        if limited {
            mem.budget.take(mem.held(), bytes, !mem.holder)?;
        }
        let own = core::sync::atomic::AtomicUsize::new(if limited { bytes } else { 0 });
        let holder = limited || mem.holder;
        Ok(Hold {
            mem: Mem {
                budget: mem.budget,
                outer: Some(mem),
                own,
                charge: mem.charge,
                holder,
                made_holder: holder && !mem.holder,
                made: Made::inside(mem.made),
                #[cfg(all(feature = "std", debug_assertions))]
                opened: watch::open(mem.budget),
            },
        })
    }

    /// Memory for decodes against the base of these limits' layer changed in place (the
    /// caller's bytes filtered, no memory of their own): the same chain, its base made
    /// ([`crate::Filtered`]).
    #[cfg(any(feature = "std", feature = "containers"))]
    pub(crate) fn changed(self) -> Mem<'a> {
        let m = self.mem;
        Mem {
            budget: m.budget,
            outer: Some(m),
            own: core::sync::atomic::AtomicUsize::new(0),
            charge: m.charge,
            holder: m.holder,
            made_holder: false,
            made: Made::inside(m.made),
            #[cfg(all(feature = "std", debug_assertions))]
            opened: None,
        }
    }

    /// Takes `bytes` given back before this chain takes more (a step's tables): taken by any
    /// thread, not only the holder's.
    #[inline(never)]
    pub(crate) fn take(self, bytes: usize) -> Result<Hold<'a>, Error> {
        let mem = self.mem;
        let limited = self.limited();
        #[cfg(all(feature = "std", debug_assertions))]
        watch::check(mem);
        if limited {
            mem.budget.take(mem.held(), bytes, false)?;
        }
        let own = core::sync::atomic::AtomicUsize::new(if limited { bytes } else { 0 });
        Ok(Hold {
            mem: Mem {
                budget: mem.budget,
                outer: Some(mem),
                own,
                charge: None,
                holder: mem.holder,
                made_holder: false,
                made: Made::inside(mem.made),
                #[cfg(all(feature = "std", debug_assertions))]
                opened: watch::open(mem.budget),
            },
        })
    }
}

impl Mem<'_> {
    /// If `kept`, the base of decodes with this is the layer's own, unchanged (a slice of it at
    /// most): made only if that one is ([`Made`]).
    pub(crate) fn base_kept(mut self, kept: bool) -> Self {
        if kept {
            self.made.base = self.made.own;
        }
        self
    }
}

impl<'a> Hold<'a> {
    /// [`Mem::base_kept`] for decodes with this hold's limits.
    pub(crate) fn base_kept(&mut self, kept: bool) {
        if kept {
            self.mem.made.base = self.mem.made.own;
        }
    }

    /// Limits for inner decodes while this is held: at most `out` bytes of output, charged where
    /// the layer's own output is.
    pub(crate) fn lim(&'a self, out: usize) -> Lim<'a> {
        self.mem.lim(out)
    }

    /// Whether the decode has a memory limit.
    pub(crate) fn limited(&self) -> bool {
        self.mem.budget.limit != usize::MAX
    }

    /// Gives back `bytes` of the outputs charged to this hold ([`Hold::keeper`]), freed before it
    /// is dropped.
    #[inline(never)]
    pub(crate) fn give(&self, bytes: usize) {
        if self.limited() {
            self.mem.own.fetch_sub(bytes, core::sync::atomic::Ordering::Relaxed);
            self.mem.budget.give(bytes, false);
        }
    }

    /// Memory for the inner decodes of a layer that keeps their outputs (an inner delta's output
    /// it rebuilds its own from): [`Lim::output`] charges them to this hold.
    #[inline(never)]
    pub(crate) fn keeper(&'a self) -> Mem<'a> {
        let m = &self.mem;
        let charge = (m.budget.limit != usize::MAX).then_some(m);
        Mem {
            budget: m.budget,
            outer: Some(m),
            own: core::sync::atomic::AtomicUsize::new(0),
            charge,
            holder: m.holder,
            made_holder: false,
            made: m.made,
            #[cfg(all(feature = "std", debug_assertions))]
            opened: None,
        }
    }
}

impl Drop for Hold<'_> {
    #[inline(never)]
    fn drop(&mut self) {
        let m = &mut self.mem;
        if m.budget.limit != usize::MAX {
            m.budget.give(*m.own.get_mut(), m.made_holder);
        }
    }
}

/// Debug builds (the test gate's): checks that no step of a decode can wait in [`Budget::take`]
/// for memory, or the holder's place, that its own thread holds, or a thread waiting for it.
/// Every take, hold and charged output is made inside each hold of the same budget open on its
/// thread, and on the threads that started it ([`Workers`]: they wait for it), as they are when
/// it takes. A take beside one of them sees only its own chain's bytes, so once the two do not
/// fit together it waits for the other forever (rerev-a8 H-1, rerev-a10 B-1); this fails at the
/// first such take, whatever the limit and the timing.
#[cfg(all(feature = "std", debug_assertions))]
mod watch {
    use super::{Budget, Mem, NO_BUDGET};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::vec::Vec;

    /// The holds open on a thread (an id and its budget), and the context of the thread that
    /// started it and waits for it.
    pub(super) struct Ctx {
        open: Mutex<Vec<(u64, usize)>>,
        parent: Option<Arc<Ctx>>,
    }

    std::thread_local! {
        static CTX: core::cell::RefCell<Option<Arc<Ctx>>> = const { core::cell::RefCell::new(None) };
    }

    /// This thread's context.
    pub(super) fn current() -> Arc<Ctx> {
        CTX.with(|c| Arc::clone(c.borrow_mut().get_or_insert_with(|| Arc::new(Ctx { open: Mutex::default(), parent: None }))))
    }

    /// Makes a new context, inside `parent`, this thread's until the returned one is put back.
    pub(super) fn enter(parent: &Arc<Ctx>) -> Option<Arc<Ctx>> {
        let ctx = Arc::new(Ctx { open: Mutex::default(), parent: Some(Arc::clone(parent)) });
        CTX.with(|c| c.replace(Some(ctx)))
    }

    /// Puts back the context [`enter`] replaced.
    pub(super) fn leave(was: Option<Arc<Ctx>>) {
        CTX.with(|c| c.replace(was));
    }

    /// A hold open on a thread's context, closed when dropped.
    pub(super) struct Opened {
        id: u64,
        ctx: Arc<Ctx>,
    }

    fn key(budget: &Budget) -> Option<usize> {
        // Holds of the shared unlimited budget (`Lim::none`) take nothing from any decode's.
        (!core::ptr::eq(budget, &raw const NO_BUDGET)).then_some(core::ptr::from_ref(budget) as usize)
    }

    /// Notes a hold of `budget` opened on this thread.
    pub(super) fn open(budget: &Budget) -> Option<Opened> {
        static NEXT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);
        let key = key(budget)?;
        let id = NEXT.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let ctx = current();
        #[allow(clippy::disallowed_methods)] // one a budget open on this thread: they nest a few deep
        ctx.open.lock().unwrap_or_else(PoisonError::into_inner).push((id, key));
        Some(Opened { id, ctx })
    }

    impl Drop for Opened {
        fn drop(&mut self) {
            self.ctx.open.lock().unwrap_or_else(PoisonError::into_inner).retain(|&(id, _)| id != self.id);
        }
    }

    /// Panics if a hold of `mem`'s budget open on this thread, or on one waiting for it, is not
    /// in `mem`'s chain of layers.
    pub(super) fn check(mem: &Mem<'_>) {
        let Some(key) = key(mem.budget) else { return };
        let mut chain = Vec::new();
        let mut at = Some(mem);
        while let Some(m) = at {
            chain.extend(m.opened.as_ref().map(|o| o.id));
            at = m.outer;
        }
        let mut ctx = Some(current());
        while let Some(c) = ctx.take() {
            let beside = c.open.lock().unwrap_or_else(PoisonError::into_inner).iter().any(|&(id, k)| k == key && !chain.contains(&id));
            assert!(!beside, "a decode step takes memory beside a hold of its own thread, or of one waiting for it: it could wait for it forever (sync::watch)");
            ctx.clone_from(&c.parent);
        }
    }
}

/// The threads a decode step starts and waits for ([`watch`] in debug builds: their takes are
/// made inside the holds of the thread that starts them). Nothing in other builds.
#[cfg(feature = "std")]
pub(crate) struct Workers {
    #[cfg(debug_assertions)]
    starter: std::sync::Arc<watch::Ctx>,
}

/// A thread working as one of [`Workers`] until dropped.
#[cfg(feature = "std")]
pub(crate) struct Working {
    #[cfg(debug_assertions)]
    was: Option<std::sync::Arc<watch::Ctx>>,
}

#[cfg(feature = "std")]
impl Workers {
    /// Workers this thread starts and waits for.
    pub(crate) fn here() -> Self {
        Self {
            #[cfg(debug_assertions)]
            starter: watch::current(),
        }
    }

    /// This thread works as one of these (the thread that started them too, for the work it
    /// shares with them: what it holds for that is its own, not theirs).
    pub(crate) fn enter(&self) -> Working {
        Working {
            #[cfg(debug_assertions)]
            was: watch::enter(&self.starter),
        }
    }
}

#[cfg(all(feature = "std", debug_assertions))]
impl Drop for Working {
    fn drop(&mut self) {
        watch::leave(self.was.take());
    }
}

/// Whether the environment variable `name` is set (research switches).
#[cfg(ndelta_research)]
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

/// Threads worth starting for `work` units of which each should take `least` at least: at
/// most `threads` (any count a caller asked for) and one per `least` units, at least one. For
/// the sites that cut shares or size buffers by the thread count: there the work, not the
/// count asked for, bounds the threads.
pub(crate) fn threads_for(threads: usize, work: usize, least: usize) -> usize {
    threads.min(work / least.max(1)).max(1)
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
    let asked = crate::asked();
    let workers = Workers::here();
    #[cfg(test)]
    let faults = crate::grow::faults::for_workers();
    let work = || {
        let _working = workers.enter();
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
        // Threads the system does not start leave their share to those running and this one
        // (the indices are taken as they come: the same results).
        let mut started = Vec::new();
        for _ in 1..threads.min(count) {
            let Ok(thread) = std::thread::Builder::new().spawn_scoped(scope, move || {
                #[cfg(test)]
                crate::grow::faults::fail(faults);
                work();
            }) else {
                break;
            };
            #[allow(clippy::disallowed_methods)] // one a thread started: at most the threads asked for
            started.push(thread);
        }
        let working = workers.enter();
        job(0);
        drop(working);
        work();
        for w in started {
            w.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        }
    });
}

/// Runs every job, each on a thread of its own with `std` (the last on this one, which also runs
/// those whose thread the system does not start); returns their results in order.
pub(crate) fn run_all<R: Send, F: FnOnce() -> R + Send>(jobs: Vec<F>) -> Vec<R> {
    #[cfg(feature = "std")]
    if THREADS && jobs.len() > 1 {
        // Each job and its result in slots, so that the threads' code is one function for every
        // caller ([`run_each`]).
        type Slot<T> = std::sync::Mutex<Option<T>>;
        let take = |slot: Slot<R>| slot.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner).expect("every job ran");
        let jobs: Vec<Slot<F>> = jobs.into_iter().map(|job| std::sync::Mutex::new(Some(job))).collect();
        let results: Vec<Slot<R>> = jobs.iter().map(|_| std::sync::Mutex::new(None)).collect();
        run_each(jobs.len(), &|k| {
            let job = jobs[k].lock().unwrap_or_else(std::sync::PoisonError::into_inner).take().expect("each job runs once");
            *results[k].lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(job());
        });
        return results.into_iter().map(take).collect();
    }
    jobs.into_iter().map(|job| job()).collect()
}

/// Calls `job` for every index below `count` (at least 2), each on a thread of its own, the last
/// on this one; from the first thread the system does not start, those left run here too.
#[cfg(feature = "std")]
#[inline(never)]
fn run_each(count: usize, job: &(dyn Fn(usize) + Sync)) {
    let asked = crate::asked();
    let others = Workers::here();
    #[cfg(test)]
    let faults = crate::grow::faults::for_workers();
    std::thread::scope(|scope| {
        let (mut started, mut here) = (Vec::new(), count - 1);
        for k in 0..count - 1 {
            let others = &others;
            let spawned = std::thread::Builder::new().spawn_scoped(scope, move || {
                #[cfg(test)]
                crate::grow::faults::fail(faults);
                let _working = others.enter();
                let _scope = crate::ThreadsScope::new(asked);
                job(k);
            });
            let Ok(thread) = spawned else {
                here = k;
                break;
            };
            #[allow(clippy::disallowed_methods)] // one a thread started: at most the threads asked for
            started.push(thread);
        }
        let working = others.enter();
        (here..count).for_each(job);
        drop(working);
        for w in started {
            w.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::boxed::Box;
    use alloc::vec::Vec;
    use core::sync::atomic::{AtomicUsize, Ordering};

    #[cfg(not(feature = "std"))]
    extern crate std;

    #[test]
    fn once_initializes_races_and_drops_cleanly() {
        struct Tracked<'a> {
            id: usize,
            live: &'a AtomicUsize,
        }
        impl Drop for Tracked<'_> {
            fn drop(&mut self) {
                self.live.fetch_sub(1, Ordering::AcqRel);
            }
        }

        // Single-threaded init, reuse, and drop.
        let live = AtomicUsize::new(0);
        {
            let cell = Once::new();
            assert!(cell.get().is_none());
            let mut calls = 0usize;
            let first = cell.get_or_init(|| {
                calls += 1;
                live.fetch_add(1, Ordering::AcqRel);
                Tracked { id: 42, live: &live }
            });
            assert_eq!(first.id, 42);
            let second = cell.get_or_init(|| {
                calls += 1;
                live.fetch_add(1, Ordering::AcqRel);
                Tracked { id: 99, live: &live }
            });
            assert!(core::ptr::eq(first, second));
            assert_eq!(calls, 1);
            assert_eq!(live.load(Ordering::Acquire), 1);
        }
        assert_eq!(live.load(Ordering::Acquire), 0);

        // Panic during init leaves Once empty so a subsequent init succeeds.
        {
            let cell: Once<usize> = Once::new();
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = cell.get_or_init(|| panic!("init failure"));
            }));
            assert!(res.is_err());
            assert!(cell.get().is_none());
            assert_eq!(*cell.get_or_init(|| 7), 7);
        }

        // Concurrent racing init: all threads see the same winner, losers are dropped,
        // and the winner is dropped once when `cell` drops.
        #[cfg(not(target_family = "wasm"))]
        {
            let live = AtomicUsize::new(0);
            {
                let cell: Once<Tracked<'_>> = Once::new();
                let threads = 8usize;
                let barrier = std::sync::Barrier::new(threads);
                let winners: Vec<usize> = std::thread::scope(|scope| {
                    let (barrier, cell, live) = (&barrier, &cell, &live);
                    let handles: Vec<_> = (0..threads)
                        .map(|id| {
                            scope.spawn(move || {
                                barrier.wait();
                                let v = cell.get_or_init(|| {
                                    live.fetch_add(1, Ordering::AcqRel);
                                    Tracked { id, live }
                                });
                                v.id
                            })
                        })
                        .collect();
                    handles.into_iter().map(|h| h.join().expect("thread")).collect()
                });
                assert!(winners.iter().all(|&w| w == winners[0]), "{winners:?}");
                assert_eq!(live.load(Ordering::Acquire), 1);
            }
            assert_eq!(live.load(Ordering::Acquire), 0);
        }
    }

    #[test]
    fn lock_enforces_mutual_exclusion_and_recovers_from_panic() {
        let lock = Lock::new(0usize);
        #[cfg(not(target_family = "wasm"))]
        {
            let threads = 4usize;
            let iters = 2_000usize;
            let barrier = std::sync::Barrier::new(threads);
            std::thread::scope(|scope| {
                for _ in 0..threads {
                    scope.spawn(|| {
                        barrier.wait();
                        for _ in 0..iters {
                            let mut guard = lock.lock();
                            *guard += 1;
                        }
                    });
                }
            });
            assert_eq!(*lock.lock(), threads * iters);
        }
        // Panic while holding the lock must not poison or deadlock subsequent acquisitions.
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut guard = lock.lock();
            *guard += 1;
            panic!("intentional panic while holding Lock");
        }));
        assert!(res.is_err());
        let expected = if cfg!(target_family = "wasm") { 1 } else { 8_001 };
        assert_eq!(*lock.lock(), expected);
    }

    #[test]
    fn parallel_and_run_all_preserve_order() {
        for threads in [1, 4] {
            for count in [0usize, 1, 2, 37] {
                let got = parallel(count, threads, |i| i.wrapping_mul(31) ^ 0x5a);
                let want: Vec<usize> = (0..count).map(|i| i.wrapping_mul(31) ^ 0x5a).collect();
                assert_eq!(got, want, "threads={threads} count={count}");
            }
        }
        for count in [0usize, 1, 6] {
            let jobs: Vec<Box<dyn FnOnce() -> usize + Send>> = (0..count).map(|i| Box::new(move || i * i + 3) as _).collect();
            let got = run_all(jobs);
            let want: Vec<usize> = (0..count).map(|i| i * i + 3).collect();
            assert_eq!(got, want, "run_all count={count}");
        }
    }

    #[test]
    fn budget_take_near_usize_max_saturates() {
        let budget = Budget::new(usize::MAX - 1);
        let root = Mem::root(&budget);
        let half = usize::MAX / 2 + 1;
        let hold = root.lim(usize::MAX).hold(half).expect("first half fits");
        assert_eq!(hold.lim(usize::MAX).take(half).err(), Some(Error::TooLarge));
        drop(hold);
        // Two threads each taking half: the second must wait rather than overflow `taken.0 + bytes`.
        #[cfg(all(feature = "std", not(target_family = "wasm")))]
        {
            let ready = std::sync::Barrier::new(2);
            std::thread::scope(|s| {
                let first = s.spawn(|| {
                    let h = root.lim(usize::MAX).take(half).expect("thread 1 takes half");
                    ready.wait();
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    drop(h);
                });
                ready.wait();
                let h2 = root.lim(usize::MAX).take(half).expect("thread 2 waits cleanly");
                drop(h2);
                first.join().expect("thread 1 ok");
            });
        }
    }
}

#[cfg(test)]
mod threads_for_tests {
    use super::threads_for;

    /// Any count asked for is bounded by the work, never below one thread.
    #[test]
    fn work_bounds_the_threads() {
        assert_eq!(threads_for(usize::MAX, 48, 1 << 10), 1);
        assert_eq!(threads_for(usize::MAX, 1 << 24, 1 << 16), 256);
        assert_eq!(threads_for(100_000, 1 << 23, 1 << 10), 8192);
        assert_eq!(threads_for(8, 1 << 24, 1 << 16), 8);
        assert_eq!(threads_for(0, 1 << 24, 1 << 16), 1);
        assert_eq!(threads_for(usize::MAX, usize::MAX, 1), usize::MAX);
        assert_eq!(threads_for(3, 0, 0), 1);
    }
}

#[cfg(all(test, not(feature = "std")))]
mod guard_tests {
    use super::spin::Guard;
    use core::cell::Cell;
    use core::marker::PhantomData;

    /// `Probe::<T>::SYNC`: whether `T` is `Sync` (the inherent constant where it is, else the
    /// trait's).
    struct Probe<T>(PhantomData<T>);
    trait NotSync {
        const SYNC: bool = false;
    }
    impl<T> NotSync for Probe<T> {}
    impl<T: Sync> Probe<T> {
        const SYNC: bool = true;
    }

    /// A guard is shared across threads only where its value may be.
    #[test]
    fn guard_is_sync_only_for_sync_values() {
        assert!(Probe::<Guard<'static, u32>>::SYNC);
        assert!(!Probe::<Guard<'static, Cell<u32>>>::SYNC);
    }
}
