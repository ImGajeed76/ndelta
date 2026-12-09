//! Memory reused across encodes: dropped index tables kept per thread, and the models and
//! vectors a [`Kept`] lends to an encode ([`lending`]).

#[allow(clippy::wildcard_imports)] // a part of the parent module, split by topic
use super::*;

/// Dropped index tables, reused so that a new one is cleared in memory already mapped
/// instead of faulting in fresh zeroed pages; each with a bound on the slot values it holds
/// and its tags' mask.
type Spare = Vec<(Vec<u32>, u32, u32)>;

#[cfg(feature = "std")]
std::thread_local! {
    /// This thread's spare tables.
    static SPARE_SLOTS: core::cell::RefCell<Spare> = const { core::cell::RefCell::new(Vec::new()) };
    /// Whether this thread keeps spare tables up to [`KEPT_SPARE_SLOTS`] ([`LargeSpares`]).
    static LARGE_SPARES: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// While it lives, this thread keeps spare tables up to [`KEPT_SPARE_SLOTS`]: a stream encode
/// and its workers, which build indexes of the same size round after round.
#[cfg(feature = "std")]
pub(crate) struct LargeSpares(bool);

#[cfg(feature = "std")]
impl LargeSpares {
    pub(crate) fn on() -> Self {
        Self(LARGE_SPARES.replace(true))
    }
}

#[cfg(feature = "std")]
impl Drop for LargeSpares {
    fn drop(&mut self) {
        LARGE_SPARES.set(self.0);
    }
}

/// The most slots a spare table of this thread may have.
pub(super) fn spare_max_slots() -> usize {
    #[cfg(feature = "std")]
    let large = LARGE_SPARES.get();
    #[cfg(not(feature = "std"))]
    let large = false;
    if large || lent() { KEPT_SPARE_SLOTS } else { SPARE_MAX_SLOTS }
}

/// Drops this thread's spare tables (a stream's workers before an archive entry is coded in
/// memory: eight workers kept up to 4 GiB of them).
#[cfg_attr(not(feature = "std"), allow(dead_code))] // streams (std) only
pub(crate) fn clear_spare() {
    with_spare(|spare| *spare = Vec::new());
}

/// Runs `f` on the spare tables: this thread's with `std`, else the program's.
pub(super) fn with_spare<R>(f: impl FnOnce(&mut Spare) -> R) -> R {
    #[cfg(feature = "std")]
    return SPARE_SLOTS.with_borrow_mut(f);
    #[cfg(not(feature = "std"))]
    {
        static SPARE: crate::sync::Lock<Spare> = crate::sync::Lock::new(Vec::new());
        f(&mut SPARE.lock())
    }
}

/// Index tables up to this many slots (16 MiB) are kept for reuse, at most `SPARE_TABLES` per
/// thread (many encodes on a thread: level 1 +24% speed, LOG 2026-10-14).
pub(super) const SPARE_MAX_SLOTS: usize = 4 << 20;
pub(super) const SPARE_TABLES: usize = 4;
/// Up to this many slots (128 MiB) in a stream encode and in an [`crate::Encoder`]'s encodes,
/// which build indexes that large again: up to 16 MiB, the target index of every 8 MiB stream
/// segment (32 M slots) was allocated and zeroed afresh, a third of the time of a 20 GB
/// streamed encode. Elsewhere one encode builds few such tables and reuses hardly any: kept,
/// they stood beside the rest of its work (a 233 MB tar at level 3 on one thread: 1,223 MiB
/// peak RSS against 1,031) and stayed with the thread after it (up to 446 MiB).
const KEPT_SPARE_SLOTS: usize = 32 << 20;

/// What a [`crate::Encoder`] keeps from one encode for the next: what it lends each encode
/// ([`Pool`]) and its spare index tables.
#[derive(Debug, Default)]
pub(crate) struct Kept {
    pool: Pool,
    slots: Spare,
}

/// The memory an encode on a [`crate::Encoder`] takes from it and gives back ([`lending`]):
/// the models its codings and parses dropped (their literal tables are reserved for all
/// contexts, 2.6 MB, and at level 5 the second model's 2 MB: an encode's largest allocations),
/// approximate copies' models (their difference tables, 0.8 MB), and the vectors of the work
/// the size of the inputs (suffix arrays, history fingerprints) that it gave back. Without it
/// these mid-size blocks are mapped and cleared afresh by every encode under allocators that
/// return them at once (musl), and under glibc in a program that freed no larger block.
#[derive(Debug, Default)]
pub(crate) struct Pool {
    models: Vec<LitCoder>,
    approx: Vec<crate::approx::Approx>,
    bytes: Vec<Vec<u8>>,
    halves: Vec<Vec<u16>>,
    words: Vec<Vec<u32>>,
    longs: Vec<Vec<u64>>,
    sizes: Vec<Vec<usize>>,
    cuts: Vec<Vec<(usize, u64)>>,
    places: Vec<Vec<(usize, u32)>>,
}

/// Models kept at most (their literal coders): as many as one encode holds at once.
const KEPT_MODELS: usize = 4;
/// Approximate copies' models kept at most: an encode codes with one at a time.
const KEPT_APPROX: usize = 2;
/// Vectors of each type kept at most (of more, the smallest are dropped).
const KEPT_VECS: usize = 2;
/// Vectors of more bytes than this are not kept: what an encoder holds stays bounded whatever
/// the largest input it saw (kept vectors take the size of the largest use: 10 MB for the
/// joined bases of a 10 MB history), and mapping a block this large afresh costs little beside
/// the encode's work over the data it is for (a page fault per 4 KiB).
const KEPT_VEC_BYTES: usize = 4 << 20;

#[cfg(feature = "std")]
std::thread_local! {
    /// Whether a [`Kept`] is lent to this thread's encode: apart from `LENT`, so that threads
    /// that never lend do not register its destructor (~1,500 instructions a process).
    static LENDING: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
    /// The pool of the [`Kept`] lent to this thread's encode, if one is.
    static LENT: core::cell::RefCell<Option<Pool>> = const { core::cell::RefCell::new(None) };
}

/// Runs `f` on the lent pool: this thread's with `std`, else the program's.
fn with_lent<R>(f: impl FnOnce(&mut Option<Pool>) -> R) -> R {
    #[cfg(feature = "std")]
    return LENT.with_borrow_mut(f);
    #[cfg(not(feature = "std"))]
    {
        static LENT: crate::sync::Lock<Option<Pool>> = crate::sync::Lock::new(None);
        f(&mut LENT.lock())
    }
}

/// Runs `f` on the lent pool if one is lent to this thread's encode.
fn with_pool<R>(f: impl FnOnce(&mut Pool) -> R) -> Option<R> {
    if lent() { with_lent(|lent| lent.as_mut().map(f)) } else { None }
}

/// Runs `encode` with what `kept` holds lent to this thread: the codings and parses on it take
/// their models and work vectors from it and give them back, and index tables come from and go
/// to its spare tables instead of the thread's. Encodes on other threads (`Options::threads`)
/// set up their own, as without it. Without `std` the program has one slot for it (no thread
/// knows its own): an encode that finds it taken (another `Encoder`'s, on another thread) runs
/// without lending, and `kept` stays as it is (lending it too took the other's place: one lost
/// its memory, or the two exchanged it).
pub(crate) fn lending<R>(kept: &mut Kept, encode: impl FnOnce() -> R) -> R {
    /// Takes everything back into `kept` also if `encode` panics.
    struct Back<'k>(&'k mut Kept);
    impl Drop for Back<'_> {
        fn drop(&mut self) {
            #[cfg(feature = "std")]
            LENDING.set(false);
            // The tables back first: the slot, once free, may be another encode's at once.
            with_spare(|spare| core::mem::swap(spare, &mut self.0.slots));
            #[cfg(all(test, not(feature = "std")))]
            between_tests::run();
            self.0.pool = with_lent(Option::take).unwrap_or_default();
        }
    }
    #[cfg(not(feature = "std"))]
    let taken = with_lent(|lent| {
        if lent.is_some() {
            return true;
        }
        *lent = Some(core::mem::take(&mut kept.pool));
        false
    });
    #[cfg(not(feature = "std"))]
    if taken {
        return encode();
    }
    #[cfg(feature = "std")]
    with_lent(|lent| *lent = Some(core::mem::take(&mut kept.pool)));
    with_spare(|spare| core::mem::swap(spare, &mut kept.slots));
    #[cfg(feature = "std")]
    LENDING.set(true);
    let _back = Back(kept);
    encode()
}

/// A model as [`Model::new`] makes it: in the memory of a lent one if there is one.
pub(crate) fn model() -> Model {
    Model::reusing(with_pool(|pool| pool.models.pop()).flatten())
}

/// Whether a pool is lent to this thread's encode ([`lending`]).
pub(crate) fn lent() -> bool {
    #[cfg(feature = "std")]
    return LENDING.get();
    #[cfg(not(feature = "std"))]
    with_lent(|lent| lent.is_some())
}

/// Gives the literal tables of `model`, which is done, back to the lent pool if one is lent
/// ([`give_lit`]).
pub(super) fn give(model: &mut Model) {
    if lent() {
        give_lit(model.take_lit());
    }
}

/// [`give`] for a model's literal tables.
pub(super) fn give_lit(lit: LitCoder) {
    let left = with_lent(|lent| match lent {
        Some(pool) if pool.models.len() < KEPT_MODELS => {
            #[allow(clippy::disallowed_methods)] // at most `KEPT_MODELS`
            pool.models.push(lit);
            None
        }
        _ => Some(lit),
    });
    drop(left);
}

/// The model of approximate copies of `mode`, if it has them: in the memory of a lent one if
/// there is one (taken only then: a coding without them dropped the kept one).
pub(super) fn approx_model(mode: LiteralMode) -> Option<crate::approx::Approx> {
    if !mode.approximates() {
        return None;
    }
    mode.approximate_reusing(with_pool(|pool| pool.approx.pop()).flatten())
}

/// Gives the model of approximate copies `approx`, which is done, back to the lent pool if one
/// is lent.
pub(super) fn give_approx(approx: Option<crate::approx::Approx>) {
    if let Some(approx) = approx {
        let left = with_lent(|lent| match lent {
            Some(pool) if pool.approx.len() < KEPT_APPROX => {
                #[allow(clippy::disallowed_methods)] // at most `KEPT_APPROX`
                pool.approx.push(approx);
                None
            }
            _ => Some(approx),
        });
        drop(left);
    }
}

/// A vector type the lent pool keeps ([`vec_for`], [`give_vec`]).
pub(crate) trait Pooled: Sized {
    fn kept(pool: &mut Pool) -> &mut Vec<Vec<Self>>;
}

macro_rules! pooled {
    ($($t:ty => $field:ident),*) => {
        $(impl Pooled for $t {
            fn kept(pool: &mut Pool) -> &mut Vec<Vec<Self>> {
                &mut pool.$field
            }
        })*
    };
}
pooled!(u8 => bytes, u16 => halves, u32 => words, u64 => longs, usize => sizes, (usize, u64) => cuts, (usize, u32) => places);

/// An empty vector with room for `n`: the smallest of the lent pool's that has it, if one is
/// lent, else a new one.
pub(crate) fn vec_for<T: Pooled>(n: usize) -> Vec<T> {
    let take = |pool: &mut Pool| {
        let kept = T::kept(pool);
        let fits = (0..kept.len()).filter(|&k| kept[k].capacity() >= n).min_by_key(|&k| kept[k].capacity());
        fits.map(|k| kept.swap_remove(k))
    };
    #[allow(clippy::disallowed_methods)] // an encoder table sized by its caller: a stream's at most, held (`crate::stream_held`)
    with_pool(take).flatten().unwrap_or_else(|| Vec::with_capacity(n))
}

/// `vec![x; n]`, in the memory of a lent vector if one is lent ([`vec_for`]).
#[allow(clippy::disallowed_methods)] // an encoder table sized by its caller: a stream's at most, held (`crate::stream_held`)
pub(crate) fn filled<T: Pooled + Clone>(n: usize, x: T) -> Vec<T> {
    if lent() {
        let mut v = vec_for(n);
        v.resize(n, x);
        v
    } else {
        vec![x; n]
    }
}

/// Gives `v`, which is done, to the lent pool if one is lent (of more than [`KEPT_VECS`], the
/// smallest is dropped; one of more than [`KEPT_VEC_BYTES`] is dropped at once).
pub(crate) fn give_vec<T: Pooled>(mut v: Vec<T>) {
    if v.capacity() == 0 || v.capacity() > KEPT_VEC_BYTES / size_of::<T>() {
        return;
    }
    let left = with_pool(|pool| {
        v.clear();
        let kept = T::kept(pool);
        if kept.len() < KEPT_VECS {
            #[allow(clippy::disallowed_methods)] // at most `KEPT_VECS`
            kept.push(v);
            return None;
        }
        let k = (0..kept.len()).min_by_key(|&k| kept[k].capacity()).expect("kept vectors");
        Some(if kept[k].capacity() < v.capacity() { core::mem::replace(&mut kept[k], v) } else { v })
    });
    drop(left);
}

#[cfg(all(test, not(feature = "std")))]
mod lent_slot_tests {
    extern crate std;
    use super::*;

    /// Two `Encoder`s' encodes overlapping on two threads without `std` (one program-wide slot):
    /// each keeps its own memory (council round 2: Neon #11). Before, the second took the slot
    /// from the first, which lost its pool.
    ///
    /// It runs alone in a process of its own (this test program run again for this test only), as
    /// `an_encode_lending_meanwhile_keeps_its_own_tables` does: without `std` the program has one
    /// slot, and another test's encode on another thread that found it taken gave its vectors to
    /// the pool lent in it, the first's (C7: `[1000, 32771]`). The process is given 10 minutes.
    #[test]
    fn overlapping_encoders_keep_their_own_memory() {
        const ALONE: &str = "NDELTA_TEST_OVERLAP_ALONE";
        if std::env::var_os(ALONE).is_none() {
            let name = std::format!("{}::overlapping_encoders_keep_their_own_memory", module_path!().split_once("::").map_or("", |(_, m)| m));
            let mut child = std::process::Command::new(std::env::current_exe().expect("this test program"))
                .args([name.as_str(), "--exact", "--test-threads=1"])
                .env(ALONE, "1")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("the test program run again");
            let start = std::time::Instant::now();
            while child.try_wait().expect("the test's process").is_none() {
                if start.elapsed() > std::time::Duration::from_secs(600) {
                    let _ = child.kill();
                    panic!("the test's process did not end in 10 minutes");
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let out = child.wait_with_output().expect("the test's output");
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && said.contains("1 passed"), "{}{said}{}", out.status, String::from_utf8_lossy(&out.stderr));
            return;
        }
        let mut first = Kept::default();
        first.pool.bytes.push(Vec::with_capacity(1000));
        let mut second = Kept::default();
        second.pool.bytes.push(Vec::with_capacity(2000));
        let both = std::sync::Barrier::new(2);
        let mut slot = None;
        std::thread::scope(|s| {
            s.spawn(|| {
                lending(&mut first, || {
                    slot = with_lent(|lent| lent.as_ref().map(|pool| pool.bytes.iter().map(Vec::capacity).collect::<Vec<_>>()));
                    both.wait();
                    both.wait();
                });
            });
            both.wait();
            lending(&mut second, || {});
            both.wait();
        });
        // The slot was the first's: the second's encode found it taken.
        assert_eq!(slot, Some(vec![1000]), "the pool lent in the slot");
        let capacities = |kept: &Kept| kept.pool.bytes.iter().map(Vec::capacity).collect::<Vec<_>>();
        assert_eq!((capacities(&first), capacities(&second)), (vec![1000], vec![2000]));
    }
}

/// Another encode's lending started between the two steps of [`lending`]'s giving back, and
/// ended after it (without `std` the program has one slot, which any thread's encode may take).
#[cfg(all(test, not(feature = "std")))]
mod between_tests {
    extern crate std;
    use super::*;
    use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

    static ARMED: AtomicBool = AtomicBool::new(false);
    /// 1: the first encode is between its steps; 2: the second is lending; 3: the first is done.
    static STAGE: AtomicU8 = AtomicU8::new(0);

    fn wait_for(stage: u8) {
        while STAGE.load(Ordering::Acquire) != stage {
            core::hint::spin_loop();
        }
    }

    /// In the first encode's giving back: lets the second start, and waits until it lends.
    pub(super) fn run() {
        if ARMED.swap(false, Ordering::AcqRel) {
            STAGE.store(1, Ordering::Release);
            wait_for(2);
        }
    }

    /// An encode that starts lending while the first gives back keeps its own spare tables, and
    /// the first its own (council round 3: Neon L2). Before, the slot was free before the tables
    /// were back: the two exchanged them.
    ///
    /// It runs alone in a process of its own (this test program run again for this test only):
    /// without `std` the program has one slot, and another test's encode that held it when the
    /// hook was armed ran the hook in its own giving back and took the stages over: this test then
    /// waited for ever (council round 4: Sol M1). The process is given 10 minutes.
    #[test]
    fn an_encode_lending_meanwhile_keeps_its_own_tables() {
        const ALONE: &str = "NDELTA_TEST_LENDING_ALONE";
        if std::env::var_os(ALONE).is_none() {
            let name = std::format!("{}::an_encode_lending_meanwhile_keeps_its_own_tables", module_path!().split_once("::").map_or("", |(_, m)| m));
            let mut child = std::process::Command::new(std::env::current_exe().expect("this test program"))
                .args([name.as_str(), "--exact", "--test-threads=1"])
                .env(ALONE, "1")
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("the test program run again");
            let start = std::time::Instant::now();
            while child.try_wait().expect("the test's process").is_none() {
                if start.elapsed() > std::time::Duration::from_secs(600) {
                    let _ = child.kill();
                    panic!("the test's process did not end in 10 minutes");
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let out = child.wait_with_output().expect("the test's output");
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && said.contains("1 passed"), "{}{said}{}", out.status, String::from_utf8_lossy(&out.stderr));
            return;
        }
        let mut first = Kept::default();
        first.slots.push((Vec::with_capacity(100), 1, 1));
        let mut second = Kept::default();
        second.slots.push((Vec::with_capacity(200), 2, 2));
        ARMED.store(true, Ordering::Release);
        std::thread::scope(|s| {
            s.spawn(|| {
                wait_for(1);
                lending(&mut second, || {
                    STAGE.store(2, Ordering::Release);
                    wait_for(3);
                });
            });
            lending(&mut first, || {});
            STAGE.store(3, Ordering::Release);
        });
        let tables = |kept: &Kept| kept.slots.iter().map(|t| (t.0.capacity(), t.1)).collect::<Vec<_>>();
        assert_eq!((tables(&first), tables(&second)), (vec![(100, 1)], vec![(200, 2)]));
    }

    /// The test above ends while another encode holds the slot (council round 4: Sol M1). Before,
    /// its first encode then ran without lending and the hook never ran for it: it waited for ever.
    #[test]
    fn the_lending_test_ends_while_another_encode_holds_the_slot() {
        let (held, done) = (AtomicBool::new(false), AtomicBool::new(false));
        let mut other = Kept::default();
        std::thread::scope(|s| {
            s.spawn(|| {
                lending(&mut other, || {
                    held.store(true, Ordering::Release);
                    while !done.load(Ordering::Acquire) {
                        std::thread::yield_now();
                    }
                });
            });
            while !held.load(Ordering::Acquire) {
                std::thread::yield_now();
            }
            let ended = std::panic::catch_unwind(an_encode_lending_meanwhile_keeps_its_own_tables);
            done.store(true, Ordering::Release);
            if let Err(panic) = ended {
                std::panic::resume_unwind(panic);
            }
        });
    }
}
