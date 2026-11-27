
use crate::prelude::*;
use crate::codec::{
    DIAGONAL, InlineModels, LiteralMode, MIN_BASE_COPY, MIN_TARGET_COPY, Model, OLDER_TARGETS, PricedModel, REPS, Src,
    State,
};
use crate::model::LitCoder;
use crate::rc::Encoder;

const BASE_HASH_LEN: usize = 6;

#[inline]
fn read_u64(data: &[u8], at: usize) -> u64 {
    if let Some(bytes) = data.get(at..at + 8) {
        return u64::from_le_bytes(bytes.try_into().unwrap_or_default());
    }
    let mut word = [0u8; 8];
    let end = (at + 8).min(data.len());
    word[..end - at].copy_from_slice(&data[at..end]);
    u64::from_le_bytes(word)
}

/// The bits in which two 16-byte blocks differ.
#[inline(always)]
fn diff16(a: &[u8], b: &[u8]) -> u128 {
    u128::from_le_bytes(a.try_into().unwrap_or_default()) ^ u128::from_le_bytes(b.try_into().unwrap_or_default())
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn match_len(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let mut len = 0;
    // A short first word decides most calls; long matches go on 32 bytes at a time.
    if n >= 8 {
        let x = u64::from_le_bytes(a[..8].try_into().unwrap_or_default())
            ^ u64::from_le_bytes(b[..8].try_into().unwrap_or_default());
        if x != 0 {
            return (x.trailing_zeros() / 8) as usize;
        }
        len = 8;
        let (wa, _) = a[8..n].as_chunks::<32>();
        let (wb, _) = b[8..n].as_chunks::<32>();
        for (x, y) in wa.iter().zip(wb) {
            let (lo, hi) = (diff16(&x[..16], &y[..16]), diff16(&x[16..], &y[16..]));
            if lo | hi != 0 {
                let at = if lo == 0 { 128 + hi.trailing_zeros() } else { lo.trailing_zeros() };
                return len + (at / 8) as usize;
            }
            len += 32;
        }
    }
    while len + 8 <= n {
        let x = u64::from_le_bytes(a[len..len + 8].try_into().unwrap_or_default())
            ^ u64::from_le_bytes(b[len..len + 8].try_into().unwrap_or_default());
        if x != 0 {
            return len + (x.trailing_zeros() / 8) as usize;
        }
        len += 8;
    }
    while len < n && a[len] == b[len] {
        len += 1;
    }
    len
}

#[inline]
#[allow(clippy::cast_possible_truncation)]
pub(crate) fn common_suffix(a: &[u8], b: &[u8]) -> usize {
    let n = a.len().min(b.len());
    let (a, b) = (&a[a.len() - n..], &b[b.len() - n..]);
    let mut len = 0;
    if n >= 8 {
        let x = u64::from_le_bytes(a[n - 8..].try_into().unwrap_or_default())
            ^ u64::from_le_bytes(b[n - 8..].try_into().unwrap_or_default());
        if x != 0 {
            return (x.leading_zeros() / 8) as usize;
        }
        len = 8;
        let (_, wa) = a[..n - 8].as_rchunks::<32>();
        let (_, wb) = b[..n - 8].as_rchunks::<32>();
        for (x, y) in wa.iter().rev().zip(wb.iter().rev()) {
            let (lo, hi) = (diff16(&x[..16], &y[..16]), diff16(&x[16..], &y[16..]));
            if lo | hi != 0 {
                let at = if hi == 0 { 128 + lo.leading_zeros() } else { hi.leading_zeros() };
                return len + (at / 8) as usize;
            }
            len += 32;
        }
    }
    while len + 8 <= n {
        let x = u64::from_le_bytes(a[n - len - 8..n - len].try_into().unwrap_or_default())
            ^ u64::from_le_bytes(b[n - len - 8..n - len].try_into().unwrap_or_default());
        if x != 0 {
            return len + (x.leading_zeros() / 8) as usize;
        }
        len += 8;
    }
    len + a[..n - len]
        .iter()
        .rev()
        .zip(b[..n - len].iter().rev())
        .take_while(|(x, y)| x == y)
        .count()
}

/// The bucket of the `LEN` bytes at `pos`: up to 8 bytes hashed directly, longer keys (up to 16)
/// folded from two words.
#[inline]
fn slot_hash<const LEN: usize>(data: &[u8], pos: usize, bits: u32) -> usize {
    if LEN <= 8 {
        hash(read_u64(data, pos), LEN, bits)
    } else {
        let tail = read_u64(data, pos + LEN - 8).rotate_left(23);
        hash(
            read_u64(data, pos) ^ tail.wrapping_mul(0xFF51_AFD7_ED55_8CCD),
            8,
            bits,
        )
    }
}

/// Hash values are below `1 << bits`, at most 28 bits, so the casts cannot truncate.
#[allow(clippy::cast_possible_truncation)]
fn hash(word: u64, len: usize, bits: u32) -> usize {
    (product(word, len) >> (64 - bits)) as usize
}

#[inline(always)]
#[allow(clippy::cast_possible_truncation)]
fn product(word: u64, len: usize) -> u64 {
    (word << (64 - 8 * len as u32)).wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

/// [`slot_hash`] and 32 more bits of the same product, whose top ones tag a slot
/// ([`Index::tag_mask`]): the bits just below the bucket, but no higher than those that
/// depend on the first `MIN` bytes alone. The key's bytes enter the product from bit
/// `64 - 8 * LEN` up, and the bits of a product below some bit depend only on the factors'
/// bits below it: keys that start with the same `MIN` bytes have the same tag, so a candidate
/// with another tag matches fewer than `MIN` bytes.
#[inline(always)]
#[allow(clippy::cast_possible_truncation)]
fn slot_hash_tag<const LEN: usize, const MIN: usize>(data: &[u8], pos: usize, bits: u32) -> (usize, u32) {
    if LEN <= 8 {
        split_product::<LEN, MIN>(product(read_u64(data, pos), LEN), bits)
    } else {
        // Longer keys are folded from two words: their tag is the product of the first `MIN`
        // bytes alone.
        (slot_hash::<LEN>(data, pos, bits), (product(read_u64(data, pos), MIN) >> 32) as u32)
    }
}

/// The bucket and the tag bits ([`slot_hash_tag`]) of a key's hash product (keys of up to
/// eight bytes: [`Index::with_tags`] checks).
#[inline(always)]
#[allow(clippy::cast_possible_truncation)]
fn split_product<const LEN: usize, const MIN: usize>(product: u64, bits: u32) -> (usize, u32) {
    let below = 64u32.saturating_sub(8 * LEN.saturating_sub(MIN) as u32).min(64 - bits);
    ((product >> (64 - bits)) as usize, (product << (64 - below) >> 32) as u32)
}

/// How much more data than the input itself levels 4-6 build the suffix array over inside a
/// layer that expanded it ([`Config::with_expansion`]), bytes: the array takes about 10 bytes
/// of memory a byte at its peak (the array, the ranks and the prefix lengths at once), so an
/// expansion adds at most about 1 GiB to it (user's decision 8, 2026-11-10). On the L4/L5
/// tuning sample's pairs over 250 MB (46, levels 4-6) no delta changed but three PDF pairs that
/// needed over 1.5 GB (2.2-2.3 GB: 1.9-2.0 MB PDFs expanding to about 177 MB) and now take
/// 0.45-0.86 GB; plain inputs are not bounded (a coreutils tar, 66 MB, keeps its 2.0 GB and its
/// delta: a flat 96 MiB made it 4.7-11% larger, texinfo's 11-17%) (LOG hist round 36).
pub(crate) const SA_BUDGET: usize = 96 << 20;

/// A size limit in whole MiB as [`Config`] keeps it, `u16::MAX` for none (or 64 GiB and more).
#[allow(clippy::cast_possible_truncation)]
const fn mib(bytes: usize) -> u16 {
    let m = bytes >> 20;
    if bytes == usize::MAX || m >= u16::MAX as usize { u16::MAX } else { m as u16 }
}

/// [`mib`]'s size back in bytes (`usize::MAX`: none).
const fn bytes(mib: u16) -> usize {
    if mib == u16::MAX { usize::MAX } else { (mib as usize) << 20 }
}

/// [`crate::sa::MAX_INPUT`] in MiB ([`Config::sa_max_mib`]).
#[allow(clippy::cast_possible_truncation)]
const SA_WHOLE_MIB: u16 = (crate::sa::MAX_INPUT >> 20) as u16;

/// Tags take at most this many of a slot's high bits.
const TAG_BITS: u32 = 8;

/// Index tables hold at most `1 << MAX_SLOTS_LOG2` positions (256 MiB at 4 bytes each); larger
/// inputs overwrite older entries instead of growing memory further.
pub(crate) const MAX_SLOTS_LOG2: u32 = 26;
/// [`Config::limited`] at the defaults.
const DEFAULT_LIMITED: u64 = Config::limited_of(MAX_SLOTS_LOG2, [mib(ONE_STREAM_MAX), mib(SELF_STREAM_MAX), mib(RANDOM_PARSED_MAX)]);

/// Indexes of at least this many positions are filled by several threads. Below, one
/// thread was faster: the positions handed over between threads fill buffers as large as the
/// index, paged in anew for every encode (data, 3 MB: 12 ms on 3 threads, 7 ms on one).
const PARALLEL_INDEX_MIN: usize = 1 << 25;

/// Positions an index takes in one round of [`Index::fill`] (8 bytes each while buffered).
const FILL_ROUND: usize = 1 << 24;

/// The positions one thread of [`Index::fill`] hashed in a round, by the range of buckets they
/// go to: (bucket within the range, value).
type Sorted = Vec<Vec<Vec<(u32, u32)>>>;


/// Positions are stored as `u32`, up to this many; longer data is indexed at multiples of a
/// power of two ([`index_shift`]).
const MAX_INDEXED: usize = u32::MAX as usize - 1;

/// The power of two that positions of data `len` bytes long are divided by in an index: 0 up
/// to `MAX_INDEXED` bytes. Before, an index reached only the first 4 GiB: zips of 20 GB that
/// differ in one file came to a 1.99 GB delta (xdelta3: 8.5 MB), the rest found only by reps.
/// Such data is indexed every few hundred bytes anyway, so rounding the positions down costs
/// nothing.
const fn index_shift(len: usize) -> u32 {
    let mut shift = 0;
    while len >> shift >= MAX_INDEXED {
        shift += 1;
    }
    shift
}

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
fn spare_max_slots() -> usize {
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
fn with_spare<R>(f: impl FnOnce(&mut Spare) -> R) -> R {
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
const SPARE_MAX_SLOTS: usize = 4 << 20;
const SPARE_TABLES: usize = 4;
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
/// set up their own, as without it.
pub(crate) fn lending<R>(kept: &mut Kept, encode: impl FnOnce() -> R) -> R {
    /// Takes everything back into `kept` also if `encode` panics.
    struct Back<'k>(&'k mut Kept);
    impl Drop for Back<'_> {
        fn drop(&mut self) {
            #[cfg(feature = "std")]
            LENDING.set(false);
            self.0.pool = with_lent(Option::take).unwrap_or_default();
            with_spare(|spare| core::mem::swap(spare, &mut self.0.slots));
        }
    }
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
fn give(model: &mut Model) {
    if lent() {
        give_lit(model.take_lit());
    }
}

/// [`give`] for a model's literal tables.
fn give_lit(lit: LitCoder) {
    let left = with_lent(|lent| match lent {
        Some(pool) if pool.models.len() < KEPT_MODELS => {
            pool.models.push(lit);
            None
        }
        _ => Some(lit),
    });
    drop(left);
}

/// The model of approximate copies of `mode`, if it has them: in the memory of a lent one if
/// there is one (taken only then: a coding without them dropped the kept one).
fn approx_model(mode: LiteralMode) -> Option<crate::approx::Approx> {
    if !mode.approximates() {
        return None;
    }
    mode.approximate_reusing(with_pool(|pool| pool.approx.pop()).flatten())
}

/// Gives the model of approximate copies `approx`, which is done, back to the lent pool if one
/// is lent.
fn give_approx(approx: Option<crate::approx::Approx>) {
    if let Some(approx) = approx {
        let left = with_lent(|lent| match lent {
            Some(pool) if pool.approx.len() < KEPT_APPROX => {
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
    with_pool(take).flatten().unwrap_or_else(|| Vec::with_capacity(n))
}

/// `vec![x; n]`, in the memory of a lent vector if one is lent ([`vec_for`]).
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
            kept.push(v);
            return None;
        }
        let k = (0..kept.len()).min_by_key(|&k| kept[k].capacity()).expect("kept vectors");
        Some(if kept[k].capacity() < v.capacity() { core::mem::replace(&mut kept[k], v) } else { v })
    });
    drop(left);
}

/// The greedy parser's choice among the candidates offered at one position `i`.
/// `RAW`: copies are priced in level 0's raw operations.
struct Pick<'s, const RAW: bool> {
    base: &'s [u8],
    new: &'s [u8],
    i: usize,
    /// The first eight bytes at `i`, and how many bytes a match may count.
    here: u64,
    limit: usize,
    /// Literals before `i` that a base match may extend back over.
    room: usize,
    st: &'s State,
    anchor: Option<usize>,
    /// [`Parser::returns`].
    returns: (u32, u32),
    /// What covering each of the `skipped` positions before `i` adds to a score, for the lazy
    /// step's look-ahead: a copy there extended back over them leaves none of them a literal.
    ease: i64,
    skipped: usize,
    /// The best score so far (before the first, the least that counts) and its candidate
    /// (length 0: none).
    score: i64,
    best: Cand,
    /// The longest match offered, usable or not.
    longest: usize,
}

impl<const RAW: bool> Pick<'_, RAW> {
    #[inline(always)]
    fn offer(&mut self, src: Src, len: usize, back: usize) {
        self.offer_as(src, len, back, false);
    }

    /// [`Pick::offer`], for a copy that costs a repeat's symbol if `repeat`.
    #[inline(always)]
    fn offer_as(&mut self, src: Src, len: usize, back: usize, repeat: bool) {
        self.longest = self.longest.max(len);
        if len < Parser::min_len(src) {
            return;
        }
        if RAW {
            self.offer_raw(src, len, back);
            return;
        }
        let len_bits = 2 * i64::from(usize::BITS - len.leading_zeros());
        #[allow(clippy::cast_possible_wrap)]
        let gain = len as i64 * 8 + self.covered(back);
        // No source costs less than the cursor's three bits.
        if gain - len_bits - 3 < self.score {
            return;
        }
        let st = self.st;
        let named = st.canonical(src);
        // Leaving the anchored alignment for a far source costs coming back too.
        let leave = match named {
            Src::Base(p) if self.anchor.is_some_and(|a| p.abs_diff(a) > ANCHOR_NEAR) => {
                Parser::source_bits(st, named)
            }
            _ => 0,
        };
        let source = Parser::source_bits(st, if repeat { Src::Rep(1) } else { named });
        let score = gain - source - len_bits - leave;
        if score >= self.score {
            self.score = score;
            self.best = Cand { src, len, back };
        }
    }

    /// [`Pick::offer`] priced in level 0's raw operations, which name a source by its offset
    /// from the cursor (no repeats) in whole bytes: the operation (its length, and its offset or
    /// distance), the header of the literal run it splits, and for a base copy far from the
    /// anchored alignment, its offset again to come back (repeats too: raw names none) times the
    /// share of the parse's detours that came back ([`Parser::returns`]).
    #[inline(always)]
    fn offer_raw(&mut self, src: Src, len: usize, back: usize) {
        #[allow(clippy::cast_possible_wrap)]
        let gain = len as i64 * 8 + self.covered(back);
        #[allow(clippy::cast_possible_wrap)]
        let head = 8 * (crate::raw::op_len(len) + 1) as i64;
        if gain - head < self.score {
            return;
        }
        let st = self.st;
        let bits = match (st.base_offset(src), src) {
            (Some(from), _) => {
                let own = crate::raw::offset_len(from, st.last_end());
                let far = self.anchor.is_some_and(|a| from.abs_diff(a) > ANCHOR_NEAR);
                let (back, seen) = if far { self.returns } else { (0, 1) };
                8 * own as u64 * u64::from(seen + back) / u64::from(seen)
            }
            (None, Src::Target(dist)) => 8 * crate::raw::varint_len(dist as u64) as u64,
            (None, _) => 0,
        };
        #[allow(clippy::cast_possible_wrap)]
        let score = gain - head - bits as i64;
        if score >= self.score {
            self.score = score;
            self.best = Cand { src, len, back };
        }
    }

    /// What covering `back` positions before `i` adds to a score ([`Pick::ease`]).
    #[inline(always)]
    #[allow(clippy::cast_possible_wrap)]
    fn covered(&self, back: usize) -> i64 {
        self.ease * back.min(self.skipped) as i64
    }

    /// Offers the base at `p`, if it is no repeat, extended back over the literals before.
    #[inline(always)]
    fn base_at(&mut self, p: usize) {
        if p < self.base.len() && !self.st.reps.contains(&p) {
            let len = word_match(self.base, p, self.new, self.i, self.here, self.limit);
            if len >= MIN_BASE_COPY {
                let k = p.min(self.room);
                let back = common_suffix(&self.base[p - k..p], &self.new[self.i - k..self.i]);
                self.offer(Src::Base(p - back), len + back, back);
            }
        }
    }

    /// As [`Pick::base_at`], without extending back or scoring a candidate that could not
    /// beat the best so far even with every literal before it: the same pick, for the index
    /// buckets, after which `longest` is not read.
    #[inline(always)]
    fn base_candidate(&mut self, p: usize) {
        if p < self.base.len() {
            let len = word_match(self.base, p, self.new, self.i, self.here, self.limit);
            if len >= MIN_BASE_COPY && !self.st.reps.contains(&p) {
                let k = p.min(self.room);
                #[allow(clippy::cast_possible_wrap)]
                let most = (len + k) as i64 * 8 - 2 * i64::from(usize::BITS - len.leading_zeros()) - 3;
                if most < self.score {
                    return;
                }
                let back = common_suffix(&self.base[p - k..p], &self.new[self.i - k..self.i]);
                self.offer(Src::Base(p - back), len + back, back);
            }
        }
    }

    /// Offers the output `dist` bytes back, the last target distance, if it matches at least
    /// `min` bytes: from [`REPEAT_TARGET_MIN`] bytes priced as a repeat, the symbol the fast
    /// layouts name it with (shorter lengths are escaped there).
    #[inline(always)]
    fn target_at(&mut self, dist: usize, min: usize) {
        let len = word_match(
            self.new,
            self.i - dist,
            self.new,
            self.i,
            self.here,
            self.limit,
        );
        if len >= min {
            self.offer_as(Src::Target(dist), len, 0, len >= REPEAT_TARGET_MIN);
        }
    }

    /// The target index's candidate at `p`, extended back over the literals before (the
    /// distance stays) as base candidates are, without scoring one that could not beat the
    /// best so far even with every literal before it. The greedy parse finds repeats of new
    /// text late where a common bucket evicted the start or the search skips positions (levels
    /// 0 and 1 on fair12-14 tuning text, median per file -0.3% to -1.1% and totals -3.6% to
    /// -4.4% at level 0, -0.2% to -0.8% and -2.0% to -2.3% at level 1, p90 1.0000; executables
    /// -0.5% / -0.8%; encode instructions +6.4% / +3.1%, decode -1% / -1.9%).
    #[inline(always)]
    fn target_candidate(&mut self, p: usize) {
        let len = word_match(self.new, p, self.new, self.i, self.here, self.limit);
        if len < MIN_TARGET_COPY {
            return;
        }
        let k = p.min(self.room);
        #[allow(clippy::cast_possible_wrap)]
        let most = (len + k) as i64 * 8 - 2 * i64::from(usize::BITS - len.leading_zeros()) - 3;
        if most < self.score {
            return;
        }
        let back = common_suffix(&self.new[p - k..p], &self.new[self.i - k..self.i]);
        self.offer(Src::Target(self.i - p), len + back, back);
    }
}

/// How far `src[p..]` matches `new[i..]`, whose first eight bytes are `here`, up to `limit`
/// bytes.
#[inline(always)]
fn word_match(src: &[u8], p: usize, new: &[u8], i: usize, here: u64, limit: usize) -> usize {
    let same = (read_u64(src, p) ^ here).trailing_zeros() as usize / 8;
    let len = if same == 8 && limit > 8 {
        8 + match_len(&src[(p + 8).min(src.len())..], &new[i + 8..i + limit])
    } else {
        same
    };
    len.min(limit).min(src.len() - p)
}

/// Hash of the next `LEN` bytes to the last `WAYS` positions seen with it.
///
/// A slot holds a position plus `floor + 1`; values up to `floor` are empty. A reused table
/// starts with its floor above every value it held, so it needs no clearing: for a small edit
/// in a large file, clearing took longer than the rest of the encode. Data longer than
/// `MAX_INDEXED` holds positions divided by `1 << shift`, inserted at multiples of it.
///
/// With `TAG_MIN` above 0 the slots' free high bits hold tags ([`Index::tag_mask`]) that rule
/// out candidates matching fewer than `TAG_MIN` bytes ([`slot_hash_tag`]).
struct Index<const LEN: usize, const TAG_MIN: usize = 0> {
    slots: Vec<u32>,
    bits: u32,
    ways: usize,
    floor: u32,
    shift: u32,
    /// Positions below this are not offered (a stream's sliding base window has left them).
    low: usize,
    /// Bound on the values this table may hold: `floor` plus the data length plus one.
    top: u32,
    /// The high bits of each slot that hold a tag of its bytes' hash rather than the value
    /// (0: none; at most `TAG_BITS`, as many as the data's length leaves free, so that the
    /// same length always has the same tags; a reused table goes on above the values it held
    /// while they fit below the tags, and is cleared otherwise): [`Index::bucket_tagged`]
    /// passes over the candidates whose tag differs, which cannot match, without reading them
    /// (in a large base each such read was a cache miss, and most searches of binary data match
    /// none). Each bit counts: two bits fewer above 4 M positions made level 1 3.5% slower on
    /// executables.
    tag_mask: u32,
    /// Whether the parse fills it only where it goes ([`Index::new`]).
    sparse: bool,
}

impl<const LEN: usize, const TAG_MIN: usize> Drop for Index<LEN, TAG_MIN> {
    fn drop(&mut self) {
        // A large table the parse fills only where it goes is not kept: the next one is taken
        // zeroed and faults in only the pages it uses, where this one's pages, touched segment
        // after segment, stayed with the thread (8 stream workers each held up to 192 MiB).
        if self.slots.capacity() <= spare_max_slots() && !(self.sparse && self.slots.capacity() > SPARE_MAX_SLOTS) {
            let table = (core::mem::take(&mut self.slots), self.top, self.tag_mask);
            with_spare(|spare| {
                if spare.len() < SPARE_TABLES {
                    spare.push(table);
                } else if let Some(k) = (0..spare.len()).min_by_key(|&k| spare[k].0.capacity())
                    && spare[k].0.capacity() < table.0.capacity()
                {
                    spare[k] = table;
                }
            });
        }
    }
}

impl<const LEN: usize, const TAG_MIN: usize> Index<LEN, TAG_MIN> {
    const TAGS: bool = TAG_MIN > 0;

    /// An empty index for `span` positions of data `len` bytes long, which the parse fills
    /// only where it goes (a target index).
    fn new(span: usize, ways: usize, len: usize, max_log2: u32) -> Self {
        Self::made(span, ways, len, false, true, max_log2)
    }

    /// [`Index::new`], filled whole, with tags if `tags` and the type keeps them.
    fn with_tags(span: usize, ways: usize, len: usize, tags: bool, max_log2: u32) -> Self {
        Self::made(span, ways, len, tags, false, max_log2)
    }

    /// [`Index::new`] (`sparse`) or [`Index::with_tags`].
    fn made(span: usize, ways: usize, len: usize, tags: bool, sparse: bool, max_log2: u32) -> Self {
        const { assert!(TAG_MIN <= LEN && TAG_MIN <= 8) };
        // At most `2^max_log2` positions ([`crate::Limits::index_bits`]); research
        // (`NDT_SLOTSLOG2`, 8-30): another largest size; at least 256 slots a way.
        let slots_log2 = crate::tune::get("SLOTSLOG2", max_log2 as usize).clamp(8, 30);
        let cap = u32::try_from(slots_log2).unwrap_or(max_log2).saturating_sub(ways.next_power_of_two().ilog2()).max(8);
        let bits = (usize::BITS - span.max(1).leading_zeros()).clamp(8, cap + 1) - 1;
        let size = ways << bits;
        let (mut slots, used, used_mask) = with_spare(|spare| {
            // The smallest table that is large enough, else the largest.
            let fits = (0..spare.len())
                .filter(|&k| spare[k].0.capacity() >= size)
                .min_by_key(|&k| spare[k].0.capacity());
            let pick = fits.or_else(|| (0..spare.len()).max_by_key(|&k| spare[k].0.capacity()));
            pick.map(|k| spare.swap_remove(k)).unwrap_or_default()
        });
        let shift = index_shift(len);
        let indexed = (len >> shift).min(MAX_INDEXED);
        #[allow(clippy::cast_possible_truncation)]
        let tag_mask = if Self::TAGS && tags {
            let free = (indexed as u32 + 1).leading_zeros().min(TAG_BITS);
            !(u32::MAX >> free)
        } else {
            0
        };
        // A reused table's values are at most `used` only under tags as wide as its own (else
        // its tags read as values). In 64 bits: on 32-bit targets the sum may not fit `usize`
        // either.
        let fits = used_mask == tag_mask && u64::from(used) + (indexed as u64) < u64::from(!tag_mask);
        let floor = if fits && slots.capacity() >= size {
            slots.truncate(size);
            slots.resize(size, 0);
            used
        } else if sparse && slots.capacity() == 0 && size > SPARE_MAX_SLOTS {
            // A large table the parse fills only where it goes, with no spare to clear, is
            // taken zeroed from the allocator, not written with zeros: freshly mapped, its pages
            // fault in only where positions go in (a stream segment like its base: at the ends
            // of its long copies; 8 threads streaming a 357 MB zip held 1,638 MiB, not 2,860).
            // Not a table filled whole: each page it reads before writing faulted twice (the
            // zero page, then its own), 46% more faults for a base index. A spare too small is
            // still grown, its pages kept.
            slots = vec![0; size];
            0
        } else {
            slots.clear();
            slots.resize(size, 0);
            0
        };
        #[allow(clippy::cast_possible_truncation)]
        let top = floor + indexed as u32 + 1;
        Self {
            slots,
            bits,
            ways,
            floor,
            shift,
            low: 0,
            top,
            tag_mask,
            sparse,
        }
    }

    /// Whether the slots hold tags.
    #[inline(always)]
    fn tagged(&self) -> bool {
        Self::TAGS && self.tag_mask != 0
    }

    /// The bucket of the `LEN` bytes at `pos` and their tag in a table of `1 << bits`
    /// buckets with tags `tag_mask`.
    #[inline(always)]
    fn hash_tag<const TAGGED: bool>(data: &[u8], pos: usize, bits: u32, tag_mask: u32) -> (usize, u32) {
        if Self::TAGS && TAGGED {
            let (h, tag) = slot_hash_tag::<LEN, TAG_MIN>(data, pos, bits);
            (h, tag & tag_mask)
        } else {
            (slot_hash::<LEN>(data, pos, bits), 0)
        }
    }

    /// The mask of a slot's value.
    #[inline(always)]
    fn value_mask(&self) -> u32 {
        if Self::TAGS { !self.tag_mask } else { u32::MAX }
    }

    /// Stops offering positions below `low`.
    #[cfg_attr(not(feature = "std"), allow(dead_code))] // streams (std) only
    fn set_low(&mut self, low: usize) {
        self.low = low;
    }

    /// The slot value of `pos` (a multiple of `1 << shift`).
    #[inline]
    #[allow(clippy::cast_possible_truncation)]
    fn value(floor: u32, shift: u32, pos: usize) -> u32 {
        (pos >> shift) as u32 + floor + 1
    }

    #[inline]
    fn insert(&mut self, data: &[u8], pos: usize) {
        let pos = pos >> self.shift << self.shift;
        if pos + LEN <= data.len() && pos >> self.shift < MAX_INDEXED {
            let (h, tag) = if self.tagged() {
                Self::hash_tag::<true>(data, pos, self.bits, self.tag_mask)
            } else {
                Self::hash_tag::<false>(data, pos, self.bits, 0)
            };
            let at = h * self.ways;
            push_front(&mut self.slots[at..at + self.ways], Self::value(self.floor, self.shift, pos) | tag);
        }
    }

    /// Inserts the positions from `start` below `end` that are multiples of `dense` but not
    /// of `far`, in order, as `insert` would (at most `NEAR_BATCH` of them), asking for all
    /// their buckets first: a parser's dense index is larger than the cache.
    #[inline]
    fn insert_block(&mut self, data: &[u8], range: (usize, usize), dense: usize, far: usize) {
        if self.tagged() {
            self.insert_block_with::<true>(data, range, dense, far);
        } else {
            self.insert_block_with::<false>(data, range, dense, far);
        }
    }

    /// [`Index::insert_block`], with tags or without.
    #[inline]
    fn insert_block_with<const TAGGED: bool>(
        &mut self,
        data: &[u8],
        (start, end): (usize, usize),
        dense: usize,
        far: usize,
    ) {
        let mut batch = [(0u32, 0u32); NEAR_BATCH];
        let mut n = 0;
        let stop = end
            .min((data.len() + 1).saturating_sub(LEN))
            .min(MAX_INDEXED.saturating_mul(1 << self.shift));
        let mut pos = start.next_multiple_of(dense);
        // `pos % far`, kept up to date without dividing.
        let mut rem = pos % far;
        while pos < stop && n < NEAR_BATCH {
            if rem != 0 {
                let at = pos >> self.shift << self.shift;
                let (h, tag) = Self::hash_tag::<TAGGED>(data, at, self.bits, self.tag_mask);
                prefetch(&self.slots, h * self.ways);
                let value = Self::value(self.floor, self.shift, at) | tag;
                #[allow(clippy::cast_possible_truncation)]
                {
                    batch[n] = (h as u32, value);
                }
                n += 1;
            }
            pos += dense;
            rem += dense;
            while rem >= far {
                rem -= far;
            }
        }
        for &(h, value) in &batch[..n] {
            let at = h as usize * self.ways;
            push_front(&mut self.slots[at..at + self.ways], value);
        }
    }

    /// Inserts the positions from `start` below `end` that are multiples of `dense` but not
    /// of `far`, in order, as `insert` would, into a table of buckets of 4 slots without a
    /// shift: those whose hashed bytes lie inside the data in one loop
    /// ([`Index::insert_spaced_inside`]), the few others one at a time. Returns whether it did.
    fn insert_spaced(&mut self, data: &[u8], (start, end): (usize, usize), dense: usize, far: usize) -> bool {
        if self.shift != 0 || self.ways != 4 {
            return false;
        }
        let stop = end.min((data.len() + 1).saturating_sub(LEN.max(8))).min(MAX_INDEXED);
        let keys = (self.bits, self.tag_mask, self.floor);
        let range = (start, stop);
        match (self.tagged(), self.slots.len() >= PREFETCH_MIN_SLOTS) {
            (true, true) => Self::insert_spaced_inside::<true, 4, true>(&mut self.slots, data, range, dense, far, keys),
            (true, false) => Self::insert_spaced_inside::<true, 4, false>(&mut self.slots, data, range, dense, far, keys),
            (false, true) => Self::insert_spaced_inside::<false, 4, true>(&mut self.slots, data, range, dense, far, keys),
            (false, false) => Self::insert_spaced_inside::<false, 4, false>(&mut self.slots, data, range, dense, far, keys),
        }
        let mut pos = start.max(stop).next_multiple_of(dense);
        while pos < end {
            if pos % far != 0 {
                self.insert(data, pos);
            }
            pos += dense;
        }
        true
    }

    /// [`Index::insert_spaced`] of the positions below `stop`, whose hashed bytes lie inside
    /// `data`, into buckets of `WAYS` slots (`keys`: bits, tag mask, floor). With `AHEAD`, the
    /// buckets of `NEAR_BATCH` positions are asked for before any of them is written (tables
    /// larger than the cache).
    #[inline(never)]
    fn insert_spaced_inside<const TAGGED: bool, const WAYS: usize, const AHEAD: bool>(
        slots: &mut [u32],
        data: &[u8],
        (start, stop): (usize, usize),
        dense: usize,
        far: usize,
        (bits, tag_mask, floor): (u32, u32, u32),
    ) {
        let key = LEN.max(8);
        let (buckets, _) = slots.as_chunks_mut::<WAYS>();
        // `1 << bits` buckets, so masking the hash only drops the bounds check.
        let mask = buckets.len() - 1;
        let push = |bucket: &mut [u32; WAYS], value: u32| {
            bucket.copy_within(..WAYS - 1, 1);
            bucket[0] = value;
        };
        let mut batch = [(0, 0); NEAR_BATCH];
        let mut n = 0;
        let mut pos = start.next_multiple_of(dense);
        // The first multiple of `far` from `pos` on.
        let mut next_far = pos.div_ceil(far).saturating_mul(far);
        while pos < stop {
            let run = next_far.min(stop);
            while pos < run {
                let (h, tag) = Self::hash_tag::<TAGGED>(&data[pos..pos + key], 0, bits, tag_mask);
                let value = Self::value(floor, 0, pos) | tag;
                if AHEAD {
                    prefetch(buckets, h & mask);
                    batch[n % NEAR_BATCH] = (h & mask, value);
                    n += 1;
                    if n == NEAR_BATCH {
                        for &(h, value) in &batch {
                            push(&mut buckets[h & mask], value);
                        }
                        n = 0;
                    }
                } else {
                    push(&mut buckets[h & mask], value);
                }
                pos += dense;
            }
            if pos == next_far {
                pos += dense;
            }
            while next_far < pos {
                next_far = next_far.saturating_add(far);
            }
        }
        for &(h, value) in &batch[..n] {
            push(&mut buckets[h & mask], value);
        }
    }

    /// Inserts the positions from `start` below `end` that are multiples of `dense` but not
    /// of `far`, in order, as `insert_block` would, if the table is small enough to stay in
    /// cache and holds every position: one loop with neither prefetches nor a batch. Returns
    /// whether it did.
    #[inline(always)]
    fn insert_direct(&mut self, data: &[u8], range: (usize, usize), dense: usize, far: usize) -> bool {
        if self.shift != 0 || self.slots.len() >= PREFETCH_MIN_SLOTS {
            return false;
        }
        match (self.tagged(), self.ways) {
            (true, 4) => self.insert_direct_with::<true, 4>(data, range, dense, far),
            (false, 1) => self.insert_direct_with::<false, 1>(data, range, dense, far),
            (false, 2) => self.insert_direct_with::<false, 2>(data, range, dense, far),
            (false, 4) => self.insert_direct_with::<false, 4>(data, range, dense, far),
            _ => return false,
        }
        true
    }

    /// [`Index::insert_direct`] into buckets of `WAYS` slots, with tags or without.
    #[inline]
    fn insert_direct_with<const TAGGED: bool, const WAYS: usize>(
        &mut self,
        data: &[u8],
        (start, end): (usize, usize),
        dense: usize,
        far: usize,
    ) {
        let (bits, tag_mask, floor) = (self.bits, self.tag_mask, self.floor);
        let (buckets, _) = self.slots.as_chunks_mut::<WAYS>();
        // `1 << bits` buckets, so masking the hash only drops the bounds check.
        let mask = buckets.len() - 1;
        let stop = end.min((data.len() + 1).saturating_sub(LEN)).min(MAX_INDEXED);
        let mut pos = start.next_multiple_of(dense);
        // The first multiple of `far` from `pos` on.
        let mut next_far = pos.div_ceil(far).saturating_mul(far);
        while pos < stop {
            let run = next_far.min(stop);
            while pos < run {
                let (h, tag) = Self::hash_tag::<TAGGED>(data, pos, bits, tag_mask);
                let bucket = &mut buckets[h & mask];
                bucket.copy_within(..WAYS - 1, 1);
                bucket[0] = Self::value(floor, 0, pos) | tag;
                pos += dense;
            }
            if pos == next_far {
                pos += dense;
            }
            while next_far < pos {
                next_far = next_far.saturating_add(far);
            }
        }
    }

    /// Inserts every position of `runs` in order, as repeated `insert` calls would, at most
    /// `FILL_ROUND` positions at a time: the positions handed between threads are buffered,
    /// and over a 20 GB base the long index's took 20 GB. The buffers are kept from one round
    /// to the next.
    fn fill(&mut self, data: &[u8], runs: &[Run], threads: usize) {
        let total: usize = runs.iter().map(|r| r.2).sum();
        let threads = if total >= PARALLEL_INDEX_MIN { threads } else { 1 };
        let mut buffers = Vec::new();
        let mut round: Vec<Run> = Vec::new();
        let mut room = FILL_ROUND;
        for &(mut start, step, mut count) in runs {
            while count > 0 {
                let take = count.min(room);
                round.push((start, step, take));
                start += take * step;
                count -= take;
                room -= take;
                if room == 0 {
                    self.fill_round(data, &round, threads, &mut buffers);
                    round.clear();
                    room = FILL_ROUND;
                }
            }
        }
        if !round.is_empty() {
            self.fill_round(data, &round, threads, &mut buffers);
        }
    }

    /// [`Index::fill`] in one go. With several threads, each hashes a share of the
    /// positions, sorted out by the range of buckets they fall in (into `buffers`, one set a
    /// thread), and each range is then filled by one thread.
    fn fill_round(&mut self, data: &[u8], runs: &[Run], threads: usize, buffers: &mut Sorted) {
        if self.tagged() {
            self.fill_round_with::<true>(data, runs, threads, buffers);
        } else {
            self.fill_round_with::<false>(data, runs, threads, buffers);
        }
    }

    /// [`Index::fill_round`], with tags or without.
    fn fill_round_with<const TAGGED: bool>(&mut self, data: &[u8], runs: &[Run], threads: usize, buffers: &mut Sorted) {
        let total: usize = runs.iter().map(|r| r.2).sum();
        let parts = threads.next_power_of_two().min(1 << self.bits);
        let (ways, bits, floor, shift) = (self.ways, self.bits, self.floor, self.shift);
        let tag_mask = self.tag_mask;
        let hashed = move |pos: usize| {
            let pos = pos >> shift << shift;
            (pos + LEN <= data.len() && pos >> shift < MAX_INDEXED).then(|| {
                let (h, tag) = Self::hash_tag::<TAGGED>(data, pos, bits, tag_mask);
                (h, Self::value(floor, shift, pos) | tag)
            })
        };
        if parts <= 1 && shift == 0 {
            // Positions whose hashed bytes lie inside the data first, read without the
            // checks for the end; then the rest.
            for &(start, step, count) in runs {
                let body = Self::inside(data, (start, step, count));
                let ahead = self.slots.len() >= PREFETCH_MIN_SLOTS;
                let keys = (bits, tag_mask, floor);
                if !Self::fill_inside_with::<TAGGED>(&mut self.slots, ways, data, (start, step, body), keys, ahead) {
                    let body_run = (0..body).map(|k| start + k * step);
                    fill_slots(&mut self.slots, ways, body_run.filter_map(hashed));
                }
                let run = (body..count).map(|k| start + k * step);
                fill_slots(&mut self.slots, ways, run.filter_map(hashed));
            }
            return;
        }
        let shift = bits - parts.ilog2();
        let share = total.div_ceil(threads);
        let held: Vec<_> = core::mem::take(buffers).into_iter().map(crate::sync::Lock::new).collect();
        #[allow(clippy::cast_possible_truncation)]
        let sorted: Sorted = crate::parallel(threads, threads, |t| {
            let mut out = held.get(t).map(|h| core::mem::take(&mut *h.lock())).unwrap_or_default();
            out.resize_with(parts, Vec::new);
            for part in &mut out {
                part.clear();
                part.reserve(share / parts + 64);
            }
            let (mut skip, mut left) = (t * share, share);
            for &(start, step, count) in runs {
                let from = skip.min(count);
                let to = count.min(from + left);
                skip -= from;
                left -= to - from;
                for (h, value) in (from..to).filter_map(|k| hashed(start + k * step)) {
                    out[h >> shift].push(((h & ((1 << shift) - 1)) as u32, value));
                }
            }
            out
        });
        let by_thread = &sorted;
        let jobs: Vec<_> = self
            .slots
            .chunks_mut(ways << shift)
            .enumerate()
            .map(|(part, slots)| {
                let mine = by_thread
                    .iter()
                    .flat_map(move |by_part| by_part[part].iter())
                    .map(|&(h, value)| (h as usize, value));
                move || fill_slots(slots, ways, mine)
            })
            .collect();
        crate::sync::run_all(jobs);
        *buffers = sorted;
    }

    /// How many of the first positions of `run` have all their hashed bytes inside `data`
    /// (and are below `MAX_INDEXED`).
    fn inside(data: &[u8], (start, step, count): Run) -> usize {
        match data.len().checked_sub(LEN.max(8)) {
            Some(last) if start <= last.min(MAX_INDEXED - 1) => ((last.min(MAX_INDEXED - 1) - start) / step + 1).min(count),
            _ => 0,
        }
    }

    /// [`Index::fill_inside`] for buckets of `ways` slots, `false` for widths it lacks.
    fn fill_inside_with<const TAGGED: bool>(
        slots: &mut [u32],
        ways: usize,
        data: &[u8],
        run: Run,
        keys: (u32, u32, u32),
        ahead: bool,
    ) -> bool {
        match (ways, ahead) {
            (1, false) => Self::fill_inside::<TAGGED, 1, false>(slots, data, run, keys),
            (1, true) => Self::fill_inside::<TAGGED, 1, true>(slots, data, run, keys),
            (2, false) => Self::fill_inside::<TAGGED, 2, false>(slots, data, run, keys),
            (2, true) => Self::fill_inside::<TAGGED, 2, true>(slots, data, run, keys),
            (4, false) => Self::fill_inside::<TAGGED, 4, false>(slots, data, run, keys),
            (4, true) => Self::fill_inside::<TAGGED, 4, true>(slots, data, run, keys),
            (8, false) => Self::fill_inside::<TAGGED, 8, false>(slots, data, run, keys),
            (8, true) => Self::fill_inside::<TAGGED, 8, true>(slots, data, run, keys),
            _ => return false,
        }
        true
    }

    /// Puts each position of `run` first in its bucket of `WAYS` slots, in order, as
    /// [`fill_slots`] does, in a table of `1 << bits` buckets (`keys`: bits, tag mask, floor)
    /// without a shift, where every position's hashed bytes lie inside `data`
    /// ([`Index::inside`]): one loop that reads each key without checking for the end. With
    /// `AHEAD`, the buckets of `FILL_AHEAD` positions are asked for before any of them is
    /// written (tables larger than the cache).
    #[inline(never)]
    #[allow(clippy::cast_possible_truncation)]
    fn fill_inside<const TAGGED: bool, const WAYS: usize, const AHEAD: bool>(
        slots: &mut [u32],
        data: &[u8],
        (start, step, count): Run,
        (bits, tag_mask, floor): (u32, u32, u32),
    ) {
        if count == 0 {
            return;
        }
        let key = LEN.max(8);
        let window = &data[start..start + (count - 1) * step + key];
        let (buckets, _) = slots.as_chunks_mut::<WAYS>();
        // `1 << bits` buckets, so masking the hash only drops the bounds check.
        let mask = buckets.len() - 1;
        let push = |bucket: &mut [u32; WAYS], value: u32| {
            bucket.copy_within(..WAYS - 1, 1);
            bucket[0] = value;
        };
        // Positions are below `MAX_INDEXED`: `at` fits.
        let first = Self::value(floor, 0, start);
        let mut at = 0;
        if !AHEAD {
            while let Some(bytes) = window.get(at..at + key) {
                let (h, tag) = Self::hash_tag::<TAGGED>(bytes, 0, bits, tag_mask);
                push(&mut buckets[h & mask], (first + at as u32) | tag);
                at += step;
            }
            return;
        }
        let mut batch = [(0, 0); FILL_AHEAD];
        loop {
            let mut n = 0;
            while n < FILL_AHEAD
                && let Some(bytes) = window.get(at..at + key)
            {
                let (h, tag) = Self::hash_tag::<TAGGED>(bytes, 0, bits, tag_mask);
                prefetch(buckets, h & mask);
                batch[n] = (h & mask, (first + at as u32) | tag);
                n += 1;
                at += step;
            }
            for &(h, value) in &batch[..n] {
                push(&mut buckets[h & mask], value);
            }
            if n < FILL_AHEAD {
                return;
            }
        }
    }

    /// Starts loading the bucket of `pos` into the cache.
    #[inline]
    fn prefetch(&self, data: &[u8], pos: usize) {
        prefetch(
            &self.slots,
            slot_hash::<LEN>(data, pos, self.bits) * self.ways,
        );
    }

    #[inline]
    fn bucket(&self, data: &[u8], pos: usize) -> impl Iterator<Item = usize> + '_ {
        self.bucket_at(slot_hash::<LEN>(data, pos, self.bits))
    }

    #[inline]
    fn bucket_at(&self, h: usize) -> impl Iterator<Item = usize> + '_ {
        let (floor, shift, low, mask) = (self.floor as usize + 1, self.shift, self.low, self.value_mask());
        self.slots[h * self.ways..(h + 1) * self.ways]
            .iter()
            .map_while(move |&slot| ((slot & mask) as usize).checked_sub(floor).map(|p| p << shift))
            .filter(move |&p| p >= low)
    }

    /// [`Index::bucket`] without the candidates whose tag shows they match fewer than
    /// `TAG_MIN` bytes at `pos` (all of them if the index keeps no tags).
    #[inline(always)]
    fn bucket_tagged(&self, data: &[u8], pos: usize) -> impl Iterator<Item = usize> + '_ {
        let (h, tag) = Self::hash_tag::<true>(data, pos, self.bits, self.tag_mask);
        self.tagged_at(h, tag)
    }

    /// The candidates of bucket `h` with the tag bits `tag`.
    #[inline(always)]
    fn tagged_at(&self, h: usize, tag: u32) -> impl Iterator<Item = usize> + '_ {
        let (floor, shift, low, mask) = (self.floor as usize + 1, self.shift, self.low, self.value_mask());
        self.slots[h * self.ways..(h + 1) * self.ways]
            .iter()
            .map_while(move |&slot| {
                ((slot & mask) as usize).checked_sub(floor).map(|p| (slot & !mask == tag, p << shift))
            })
            .filter_map(move |(same, p)| (same && p >= low).then_some(p))
    }

    /// [`Index::bucket_tagged`] of a short key already loaded in `word`.
    #[inline(always)]
    fn tagged_bucket_of(&self, word: u64) -> impl Iterator<Item = usize> + '_ {
        const { assert!(LEN <= 8) };
        let (h, tag) = if Self::TAGS {
            split_product::<LEN, TAG_MIN>(product(word, LEN), self.bits)
        } else {
            (hash(word, LEN, self.bits), 0)
        };
        self.tagged_at(h, tag & self.tag_mask)
    }

    /// [`Index::bucket`] of the bytes whose first eight (zero past the end) are `word`, in a
    /// table without tags (the greedy parser's: text), whose values need no mask (the mask
    /// cost level 1 0.8% more instructions on mostly new text).
    #[inline]
    fn untagged_bucket_of(&self, word: u64) -> impl Iterator<Item = usize> + '_ {
        const { assert!(LEN <= 8) };
        debug_assert!(!self.tagged());
        let (floor, shift, low) = (self.floor as usize + 1, self.shift, self.low);
        self.slots[hash(word, LEN, self.bits) * self.ways..][..self.ways]
            .iter()
            .map_while(move |&slot| (slot as usize).checked_sub(floor).map(|p| p << shift))
            .filter(move |&p| p >= low)
    }
}

/// Evenly spaced positions: first, step and count.
type Run = (usize, usize, usize);

/// The positions from `first` up to `last` that step by `dense` within `lo..hi` and by `far`
/// elsewhere, as runs.
fn stepped_runs(
    first: usize,
    last: usize,
    (lo, hi): (usize, usize),
    dense: usize,
    far: usize,
) -> Vec<Run> {
    let mut runs = Vec::with_capacity(3);
    let mut pos = first;
    while pos <= last {
        let (step, end) = if pos < lo {
            (far, lo)
        } else if pos < hi {
            (dense, hi)
        } else {
            (far, usize::MAX)
        };
        let count = (end.min(last + 1) - pos).div_ceil(step);
        runs.push((pos, step, count));
        pos += count * step;
    }
    runs
}

/// Insertions [`fill_slots`] looks ahead: about the latency of a memory access.
const FILL_AHEAD: usize = 64;

/// Tables smaller than this many slots (1 MiB) stay in cache and are filled directly.
const PREFETCH_MIN_SLOTS: usize = 1 << 18;

/// Puts each position first in its bucket (`(bucket, position)` pairs, in order), asking for
/// every bucket `FILL_AHEAD` insertions before writing it: index tables are mostly larger than
/// the cache, and waiting for one bucket at a time made filling them memory-bound.
fn fill_slots(slots: &mut [u32], ways: usize, hashed: impl Iterator<Item = (usize, u32)>) {
    match ways {
        1 => fill_buckets::<1>(slots, hashed),
        2 => fill_buckets::<2>(slots, hashed),
        4 => fill_buckets::<4>(slots, hashed),
        8 => fill_buckets::<8>(slots, hashed),
        _ => {
            for (h, value) in hashed {
                push_front(&mut slots[h * ways..(h + 1) * ways], value);
            }
        }
    }
}

/// [`fill_slots`] for buckets of `WAYS` slots.
fn fill_buckets<const WAYS: usize>(slots: &mut [u32], hashed: impl Iterator<Item = (usize, u32)>) {
    let push = |bucket: &mut [u32; WAYS], value: u32| {
        bucket.copy_within(..WAYS - 1, 1);
        bucket[0] = value;
    };
    let (buckets, _) = slots.as_chunks_mut::<WAYS>();
    if buckets.len() * WAYS < PREFETCH_MIN_SLOTS {
        for (h, value) in hashed {
            push(&mut buckets[h], value);
        }
        return;
    }
    let mut ring = [(0, 0); FILL_AHEAD];
    let mut n = 0;
    for (h, value) in hashed {
        prefetch(buckets, h);
        let (old_h, old_value) = core::mem::replace(&mut ring[n % FILL_AHEAD], (h, value));
        if n >= FILL_AHEAD {
            push(&mut buckets[old_h], old_value);
        }
        n += 1;
    }
    for k in n.saturating_sub(FILL_AHEAD)..n {
        let (h, value) = ring[k % FILL_AHEAD];
        push(&mut buckets[h], value);
    }
}

/// Inserts the positions `start..end` of `data` into `index` in order.
#[inline(always)]
fn insert_range<const LEN: usize, const TAG_MIN: usize>(
    index: &mut Index<LEN, TAG_MIN>,
    data: &[u8],
    (start, end): (usize, usize),
) {
    if !index.insert_direct(data, (start, end), 1, usize::MAX) {
        for p in start..end {
            index.insert(data, p);
        }
    }
}

/// [`insert_range`] for the optimal parser's path, whose ranges include long copies: into a
/// table without a shift, the positions whose hashed bytes lie inside the data in one loop out
/// of line ([`Index::fill_inside`]; level 5 took 6-11% fewer instructions on light edits of
/// medium-size text), the rest one at a time. Also into tables that fit the cache: the inline
/// loop took 36 instructions a position of the long target index, this one 20. The greedy
/// parser keeps [`insert_range`]: with this in it, heavily edited text took up to 1.2% more
/// instructions at level 0, also where the loop never ran.
#[inline(always)]
fn insert_path_range<const LEN: usize, const TAG_MIN: usize>(
    index: &mut Index<LEN, TAG_MIN>,
    data: &[u8],
    range: (usize, usize),
) {
    if index.shift == 0 {
        insert_range_large(index, data, range);
    } else {
        insert_range(index, data, range);
    }
}

/// [`insert_path_range`] into a table without a shift.
#[inline(never)]
fn insert_range_large<const LEN: usize, const TAG_MIN: usize>(
    index: &mut Index<LEN, TAG_MIN>,
    data: &[u8],
    (start, end): (usize, usize),
) {
    if start >= end {
        return;
    }
    let body = Index::<LEN, TAG_MIN>::inside(data, (start, 1, end - start));
    let keys = (index.bits, index.tag_mask, index.floor);
    let done = if index.tagged() {
        Index::<LEN, TAG_MIN>::fill_inside_with::<true>(&mut index.slots, index.ways, data, (start, 1, body), keys, false)
    } else {
        Index::<LEN, TAG_MIN>::fill_inside_with::<false>(&mut index.slots, index.ways, data, (start, 1, body), keys, false)
    };
    let from = if done { start + body } else { start };
    for p in from..end {
        index.insert(data, p);
    }
}

/// Starts loading `slots[at]` into the cache without waiting for it.
#[inline(always)]
#[allow(unsafe_code)]
pub(crate) fn prefetch<T>(slots: &[T], at: usize) {
    #[cfg(target_arch = "x86_64")]
    if let Some(slot) = slots.get(at) {
        // SAFETY: a prefetch only hints the cache; it neither reads into the program nor
        // faults, and the address is that of a live element anyway.
        unsafe {
            core::arch::x86_64::_mm_prefetch::<{ core::arch::x86_64::_MM_HINT_T0 }>(
                core::ptr::from_ref(slot).cast(),
            );
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (slots, at);
}

/// Puts slot value `value` first in `bucket`, shifting older entries down and dropping the
/// oldest.
#[inline]
fn push_front(bucket: &mut [u32], value: u32) {
    match bucket {
        [a, b] => *b = *a,
        [a, b, c, d] => {
            *d = *c;
            *c = *b;
            *b = *a;
        }
        _ => bucket.copy_within(..bucket.len() - 1, 1),
    }
    bucket[0] = value;
}

type BaseIndex = Index<BASE_HASH_LEN, MIN_BASE_COPY>;
/// Long strings of the base at every `LONG_STRIDE`th position: matches that the short index
/// loses among many repeats of common strings. Tagged as the short index (binary data): the
/// strings searched for are mostly not in the base, and without tags 93-95% of the long index's
/// candidates in heavily changed executables were other strings in the same bucket, each read
/// a cache miss.
type LongIndex = Index<LONG_HASH_LEN, MIN_BASE_COPY>;
const LONG_HASH_LEN: usize = 16;
const LONG_STRIDE: usize = 8;

/// The long index's stride over `len` bytes of base: `LONG_STRIDE` up to 512 MiB (with tables
/// of `2^index_bits` positions, the default [`MAX_SLOTS_LOG2`]), beyond that no more positions
/// than its table holds (more were overwritten, after costing the time).
const fn long_stride(len: usize, index_bits: u32) -> usize {
    let fit = len >> index_bits;
    if fit > LONG_STRIDE { fit } else { LONG_STRIDE }
}
/// Changed regions of the base from this size on get the long index.
const LONG_MIN_REGION: usize = 1 << 20;
type TargetIndex = Index<{ MIN_TARGET_COPY + 1 }>;
/// Long strings of the new data, for repeats the short target index loses among recent
/// occurrences of common strings (records of structured data, repeated blocks of code).
type LongTargetIndex = Index<LONG_TARGET_LEN>;
const LONG_TARGET_LEN: usize = 12;
const LONG_TARGET_WAYS: usize = 2;

/// The values of a [`Config`] that [`crate::Options::config`] sets from the options' limits, search
/// depth and cap on decoding time ([`Config::tunable`], [`Config::tuned`]).
#[derive(Clone, Copy)]
pub(crate) struct Tunable {
    pub(crate) slowdown_cap: u16,
    sa_max_mib: u16,
    limited: u64,
    pub(crate) depth: usize,
}

impl Tunable {
    /// `limits` applied ([`crate::Limits`]), within an expansion of `expanded_from` bytes: the
    /// suffix array's bound, the index tables' size, and the one-stream and random-data cut-offs.
    /// A limit left at its default leaves the level's value (and a research knob's) alone.
    #[allow(clippy::cast_possible_truncation)] // below 1 GiB: 1023 MiB at most; bits at most 30
    pub(crate) fn limit(&mut self, limits: &crate::Limits, expanded_from: usize) {
        use crate::limits::at;
        let field = |at: usize, k: u32, own: u64| if limits.changed(at) { u64::from(mib(limits.get(at))) } else { (own >> k) & 0xffff };
        let own = self.limited;
        let bits = if limits.changed(at::INDEX_BITS) { limits.get(at::INDEX_BITS) as u64 } else { own & 0xff };
        self.limited = bits | field(at::ONE_STREAM_MAX, 8, own) << 8 | field(at::SELF_STREAM_MAX, 24, own) << 24 | field(at::RANDOM_PARSE_MAX, 40, own) << 40;
        if limits.changed(at::SUFFIX_ARRAY_MAX) {
            // Within an expansion's bound as [`Config::with_expansion`] gives it.
            let mib = (limits.get(at::SUFFIX_ARRAY_MAX) >> 20) as u16;
            let bound = expanded_from.saturating_add(limits.get(at::SUFFIX_ARRAY_BUDGET)) >> 20;
            self.sa_max_mib = if expanded_from == 0 { mib } else { mib.min(u16::try_from(bound).unwrap_or(u16::MAX)) };
        }
    }
}

/// Encoder effort settings derived from a compression level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct Config {
    dense_stride: usize,
    far_stride: usize,
    margin: usize,
    base_ways: usize,
    target_ways: usize,
    target_edge: usize,
    /// Like `target_edge`, for copies taken from the base, whose content the base index
    /// already finds.
    base_copy_edge: usize,
    suffix_array: bool,
    /// Whether text gets the suffix array (with `sa_side` and `sa_steps`) even without
    /// `suffix_array`: the hashed index missed most long repeats of large, heavily changed
    /// text (godot ru.po 0→4 at level 2: 1,548,472 → 1,411,338 bytes; fair3 tuning documents
    /// at level 2 3.15 → 2.90 MB, about brotli -D's size), for about twice the encode time
    /// of such text. Levels 2 and 3 (level 3 on fair12+13 tuning text: 212 of 1,608 pairs
    /// smaller, one larger, -2.0..-2.6% in total; encode +14..+25% in total, +1..+3% the median
    /// file).
    text_suffix_array: bool,
    /// The most base and new data the suffix array is built over, MiB: [`crate::sa::MAX_INPUT`]'s,
    /// less inside a layer that expanded the input ([`Config::with_expansion`]). Research:
    /// `NDT_SAMAX` (bytes, rounded down to MiB).
    sa_max_mib: u16,
    sa_side: usize,
    sa_steps: usize,
    nice: usize,
    /// Copies are offered at every length up to this, and at their whole length: with only
    /// 24, long copies were split into 24-byte repeat copies (fair3 tuning L5 at 128: documents
    /// −1.16%, source −1.08%, for 2–5% more encode instructions).
    all_lengths: usize,
    skip_after: usize,
    /// The largest search step ([`skip_step`]): [`SKIP_MAX`], or `random_skip_max` in data
    /// that looks random ([`Shared::config_for`]).
    skip_max: usize,
    random_skip_max: u8,
    greedy: bool,
    /// The greedy parse prices copies in level 0's raw operations' bytes ([`Pick::offer_raw`])
    /// instead of level 1's coded bits (level 0 on fair12-14 tuning text and 3,320 history
    /// pairs: median per file -0.05% data, -0.27% documents, -0.47% source, totals -0.4% to
    /// -1.0%; 2.8% fewer decode and 0.9% more encode instructions). Leaving the anchored
    /// alignment is priced as often as the parse's short detours came back ([`Parser::returns`]):
    /// with no price, larger deltas came out 1-2% smaller, but deltas under 100 bytes 25% larger
    /// at p99 (short far matches taken just before a long one could reach back over them).
    raw_prices: bool,
    /// Whether operations are coded in the fast layout (static tables).
    fast: bool,
    /// How a slower-decoding coding pays where this level weighs decoding time: it is kept
    /// where `size (1 + (s - 1) / slowdown_price)` beats the faster one's size, `s` its modelled
    /// slowdown ([`Work::cost`]), of the whole delta also where it is coded in segments
    /// ([`price_segments`]); 0: not weighed.
    slowdown_price: usize,
    /// Percent of the fastest candidate's modelled decoding time a coding that
    /// `slowdown_price` weighs may take at most ([`Price::cap`]); 0: no cap.
    slowdown_cap: u16,
    /// The limits a level's coding follows ([`crate::Limits`]), in one field (four took 2.7 KB
    /// of code more): bits 0-7 the index tables' largest size, log2 of positions
    /// ([`crate::Limits::index_bits`]); 8-23, 24-39 and 40-55 the one-stream, self-stream and
    /// random-parse bounds in MiB (`u16::MAX`: none; [`crate::Limits::one_stream_max`] and the
    /// others).
    limited: u64,
    /// Modelled cycles (thousands) of the decoding around this delta that every coding of it
    /// shares (a layer's own work: the container layer's inflating and rebuilding,
    /// `Options::outer_work`), which the cap counts on both sides: it caps the whole decode.
    outer_work: u32,
    /// Whether all of [`approximate`]'s choices are weighed by `slowdown_price` and
    /// `slowdown_cap`: difference literals too, and every variant is tried, not only where the
    /// first coding comes within a tenth of the best one. That pruning also kept slow codings
    /// out where nothing priced them (levels 4-6 without it: 17-19 of 5,650 tuning text deltas
    /// 3-41% smaller for 1.4x to 37x the decode instructions, LOG 2026-11-06).
    approx_priced: bool,
    /// Whether text coded with the mixed literal models must also pay for decoding more slowly
    /// than without them, as `slowdown_price` weighs it ([`Shared::code_ops_mixed`]); the
    /// level's cap holds either way.
    mixed_priced: bool,
    /// Whether the choices between a joined stream and the segments it replaces also weigh
    /// their modelled decoding times as `slowdown_price` does ([`Shared::join_weights`]): up to
    /// `SEGMENTS_PER_THREAD` segments a joined stream gives up no decoding thread, but text
    /// joined from windows decoded ~10% more slowly at the median on one core (up to 1.9x;
    /// LOG 2026-11-05).
    price_joins: bool,
    /// Whether the parse prices with the adaptive model although the fast layout is tried
    /// (large changes, see [`Config::for_changed`]).
    adaptive_prices: bool,
    /// Percent by which the fast layout may be larger than the adaptive one and still win;
    /// [`FAST_ALWAYS`]: kept without coding the adaptive one.
    fast_slack: u16,
    /// Whether this is a lower level's body for a higher level, which keeps the smallest
    /// (`Options::fallback`): the fast/adaptive layout choice by size alone.
    fallback: bool,
    /// Whether the greedy parser looks one position ahead before taking a match.
    lazy: bool,
    /// Percent by which a separated-literal delta may be larger and still be preferred.
    separate_slack: u16,
    /// Whether the base away from the edits is indexed too.
    far: bool,
    /// Whether long strings of the base are indexed too.
    long: bool,
    /// Whether long strings of the new data are indexed too, for target copies.
    long_target: bool,
    /// Whether the parser tries the older repeated target distances.
    older_targets: bool,
    /// The base index has `1 << index_shrink` times fewer buckets than indexed positions
    /// would suggest: smaller tables stay in cache while filling.
    index_shrink: u8,
    /// Whether binary data is parsed by [`Parser::scan`] and coded by [`scan_coding`].
    scan: bool,
    /// Whether approximate copies of machine code are tried in every variant, rather than
    /// the two that estimates pick.
    approx_search: bool,
    /// Whether the shared base index is sparse (`far_stride`) everywhere and each parser
    /// indexes the base densely only around where its parse leaves a diagonal.
    touch: bool,
    /// Whether segments of binary data may code their literals with the second, slower to
    /// decode model ([`crate::model::LitCoder::mix_binary`]), where that is smaller.
    mixed_literals: bool,
    /// Whether approximate copies' change flags also know whether the maps of reference
    /// targets predict a change there (smaller, slower to decode).
    predicted_flags: bool,
    /// Whether large binary data is coded in segments of the level's smallest size
    /// (`min_binary_segment_log`) on any thread count rather than about two per thread: the
    /// optimal parse spends most of its time where the data changed most, and with large
    /// segments the threads waited for the slowest; each segment also picks its own coding of
    /// approximate copies (fresh3 binaries at level 3, 2 threads: -4.3% size, 1.16x faster).
    small_binary_segments: bool,
    /// Text segments cover at least `1 << text_segment_log` bytes: smaller ones decode (and
    /// encode) on more threads, larger ones are smaller. Level 3 at 20 rather than 21: data
    /// tuning (48 pairs) decode 1.18× faster, encode 2.3×, 2.5% larger; level 5 keeps 21.
    text_segment_log: u32,
    /// Text is parsed and coded as one stream on one thread, not in windows on all threads:
    /// windows parsed apart cannot copy from each other, which new text needs (a 6 MB CSV of
    /// recomputed numbers: 289,618 bytes in windows, 254,306 as one stream; brotli -D 261,424).
    text_one_stream: bool,
    /// Binary data whose segments would decode on one thread anyway (at most
    /// `SEGMENTS_PER_THREAD` of them) is also coded as one stream, kept where smaller (see
    /// [`Shared::one_stream`]).
    binary_one_stream: bool,
    /// Binary data up to `SELF_STREAM_MAX` (at levels 2-3 at most `SEGMENTS_PER_THREAD` segments,
    /// decoded on one thread anyway) that repeats itself across its segments is also coded as
    /// one stream, kept where smaller: the fast levels' share of [`Shared::one_stream`]'s rule
    /// (see `BINARY_SELF_STREAM`).
    binary_self_stream: bool,
    /// Text literals of every segment are coded with the mixed model's seeded order-2
    /// contexts ([`crate::model::LitCoder::seed_from`]), wherever smaller.
    text_order2: bool,
    /// Whether level 6's literals may be coded by context mixing (the `cm` feature,
    /// `Options::cm`).
    cm: bool,
    /// Whether inline codings weigh the lowest raw bits of fresh distances by their
    /// candidates' content ([`crate::soft`]).
    soft_sources: bool,
    /// Whether the new data is text whatever its bytes look like: the word layer's rewritten
    /// text, whose code bytes are not printable.
    text: bool,
    /// The `nice` length for text that is mostly digits and structure (JSON, CSV, YAML; at
    /// least `STRUCTURED_SHARE`%), whose long repeats the optimal parse codes better than
    /// taking them whole (fair3 tuning data L5 at 512: −0.37% for 9% more instructions, 8 MB
    /// of new JSON −2.0%; documents, whose share is lower, took twice as long for nothing).
    /// 0: never.
    structured_nice: usize,
    /// Text windows (parsed on all threads) see the new data before them: copies from it, and
    /// only the joined stream is coded (a 6 MB CSV of recomputed numbers at level 3: 392,433
    /// bytes in windows parsed apart, 284,243 as one stream).
    text_window_prefix: bool,
    /// Also binary data in at most `SEGMENTS_PER_THREAD` segments, heavily changed, where
    /// smaller than its segments (see `binary_segments` in lib.rs). Level 3 only: it parses
    /// such data twice, and at level 2 that cost 14-37% more encode time on large binaries
    /// for at most 0.2% (tuning sets, 2026-11-02 LOG).
    binary_window_prefix: bool,
    /// [`Parser::scan`] extends a base copy along its diagonal as an approximate copy while
    /// at least this many bytes of each `FOLLOW_BLOCK` match there (0: never).
    follow: usize,
    /// Whether the scan parse's binary segments are also coded in the separated layout,
    /// which is kept where the fast layout is `RACE_MARGIN`% larger. Off at level 1 since
    /// b4b4135: binary tuning half (53 pairs) 7% larger, 1.4× faster to decode, 1:many at
    /// 1 Gbit/s 1.25 → 1.01 against zstd, 1:1 at 100 Mbit/s 0.49 → 0.42, at 10 Mbit/s 0.51 →
    /// 0.53 (that cell is level 1's too).
    race: bool,
    /// The optimal parse of heavily changed binary data takes a stretch along the diagonal
    /// that matches in most places, at least this long, as one approximate copy instead of
    /// parsing it (0: never).
    approximate_runs: usize,
    /// In x86-64 code, the shortest run along a diagonal whose differing bytes all lie in
    /// reference fields that the optimal parse takes as one approximate copy (0: never).
    field_runs: usize,
    /// Set on a parse that took approximate copies: it can only be coded as such.
    approx_parse: bool,
    /// Set on a scan parse that followed a diagonal approximately (`follow`): only the fast
    /// layout's approximate variant ([`scan_coding`]) codes its copies.
    approx_copies: bool,
    /// Copy candidates of this length end the optimal parser's block a few nodes later,
    /// with the one of them that reaches furthest for its source (0: never; see
    /// `GOOD_MAX_LEN`).
    good: usize,
    /// Price added to every copy the optimal parse offers, in `1 / 2^PRICE_FRAC` bits.
    /// Level 2 at 2 bits for text: the second form's fitted tables made copies dearer than
    /// the parse priced them (fair3 tuning at level 2: documents -0.31%, data -0.18%, source
    /// +0.20%; 4 bits: -0.30%, +0.07%, +0.82%). Binary data has none (`Shared::config_for`).
    copy_price: u32,
    /// A repeat or diagonal candidate this long ends the search for a position (see
    /// `REP_ENOUGH`). Level 2 at 32: fair3 tuning documents -0.11%, data -0.32% (an
    /// Oxford covid policy CSV 1->2, rows of commas: 22,433 -> 15,943 bytes), source +0.00%;
    /// bigcorpus binaries -0.45%, fonts -0.23%.
    rep_enough: usize,
    /// `rep_enough` for text (0: the same): inside a copy that goes on for a few more bytes,
    /// a new one rarely starts that the parse would rather take (see `TEXT_REP_ENOUGH`).
    text_rep_enough: usize,
    /// Whether target candidates the target index finds in text are extended back over the
    /// bytes before them that match too, as base candidates are: the index holds the starts
    /// of copied stretches only near their edges, and the parse does not look at every
    /// position (`rep_enough`), so it often finds a repeat of new text a few bytes in (level 3,
    /// fair12-14 tuning text: -0.70% in total, 300 of 2,330 pairs 1% smaller and 28 larger,
    /// for 4% more encode instructions). Not the long index's or the suffix array's candidates:
    /// with the long index's -0.75% but more pairs larger (p90 +0.16%, not +0.01%), with the
    /// suffix array's -0.58% (p90 +0.20%).
    target_back: bool,
    /// New text may refer to the static dictionary's words ([`crate::dict`]).
    words: bool,
    /// Offers words after underscores and at ASCII case transitions.
    word_parts: bool,
    /// Whether small codings of text parsed for the adaptive coder are also tried in the fast
    /// layout, kept where smaller (level 4: [`FAST_TRIAL_MAX`]).
    fast_trial: bool,
    /// The modelled one-thread work of parsing text (nanoseconds per 1000 bytes of new data):
    /// fixed, and per mille of samples unmatched (see [`Shared::work_threads`]); `(0, 0)`: not
    /// modelled, as many threads as asked.
    parse_work: (u64, u64),
    /// Whether text gets the parsers' own dense indexes around where they leave diagonals
    /// (`touch`), a shared index of every `TEXT_FAR_STRIDE`th position, and target copies
    /// indexed only at their edges (`TEXT_TARGET_EDGE`). The parsers' indexes add ways near
    /// the edits: smaller and faster (level 3, see `TEXT_FAR_STRIDE`).
    text_touch: bool,
}

pub(crate) const MAX_LEVEL: u8 = 6;

/// After `skip_after` positions without a match, the search step grows by one every
/// `1 << SKIP_SHIFT` further misses, so incompressible stretches are crossed quickly.
const SKIP_SHIFT: u32 = 5;

/// The search step after `beyond` misses past `skip_after`, at most `SKIP_MAX`. Unbounded,
/// it crossed hundreds of kilobytes of compressed data in kilobyte steps and missed the
/// matches between its frames (Arch packages at level 2: sdl2 1,015,404 → 1,008,465 bytes,
/// hdiffz 1,008,701; packages2 L1/L2 −2.6%/−0.16%, executables L1 −0.6…−0.9%, L2 −0.12…−0.15%,
/// fonts L1 −2.0%, text identical).
fn skip_step(beyond: usize, max: usize) -> usize {
    (1 + (beyond >> SKIP_SHIFT)).min(max)
}

/// See [`skip_step`]. Odd, so that the searched positions move through every alignment: 16
/// sampled one phase of aligned machine code and missed a moved copy for 40 KB (the arm64
/// insertion test at level 1: 40,819 bytes, 7,636 with 15).
const SKIP_MAX: u8 = 15;

/// Levels 0 and 1 cross random-looking data (compressed packages) in steps of up to this:
/// the lookups every 15 bytes, each a cache miss in a large index, were most of their encode
/// time (thunderbird's 86 MB package at level 0: 1.13 s CPU, 0.21 s with unbounded steps).
/// Sweep over 237 package pairs: 31, 63, 255 made the deltas 0.10/0.23/0.62% larger for
/// 0.56/0.37/0.24x the CPU at level 0 (level 1 0.08/0.19/0.49%, 0.70/0.50/0.38x); executables
/// and fonts gained little time from any cap. Odd, as [`SKIP_MAX`].
const RANDOM_SKIP_MAX: u8 = 63;

/// [`RANDOM_SKIP_MAX`] applies to new data of at least this size (all of it, not the segment:
/// level 1 parses a 2 MiB package in 128 KiB segments): in small PNGs and
/// office files (medians 70 and 150 KiB) it cost 0.2-0.4% at levels 0/1 for 1.03-1.05x the
/// speed, while packages under 1 MiB gained 0.11 s over 69 pairs.
const RANDOM_SKIP_MIN: usize = 1 << 20;

/// Positions outside the changed region the target index is sized for: the parser indexes
/// those only at the edges of copies. Clearing a table sized for all of the new data took
/// longer than the rest of a single edit's encode.
const TARGET_SPAN_SLACK: usize = 1 << 18;

/// The levels that index the new data only at the edges of copies size the target index for
/// this fraction of it: a quarter made a table larger than the cache for no gain (L1 sizes
/// within +-0.05%, tarballs 1.07x faster with a sixteenth). Small data keeps a quarter, up
/// to `TARGET_SPAN_SMALL` positions.
const TARGET_SPAN_DIV: usize = 16;
const TARGET_SPAN_SMALL: usize = 1 << 16;

/// From this many changed bytes on, the optimal parser prices adaptively even at the levels
/// that use the static tables for small edits. Until 2026-11 such deltas were also only coded
/// adaptively (the rule predates the fast layout's second form); level 3 now keeps the fast
/// layout there too where its slack allows: fair12-14 tuning pairs (3->4, 0->4), 168 of 2,330
/// changed, those +1.6% median (within the slack; 22 smaller), decoded in 0.21x the
/// instructions (median); all pairs +0.51% in total, decode instructions -19%, encode +2.9%.
const ADAPTIVE_MIN_CHANGED: usize = 64 << 10;

/// Positions [`Shared::unmatched_reaches`] samples, and the bytes it looks up at each.
const UNMATCHED_SAMPLES: usize = 1024;
const UNMATCHED_LEN: usize = 8;
/// Positions [`Shared::missing_share`] looks a sample up from, and, where at least
/// `REPEAT_MIN` per mille of samples are unmatched, the bytes after a sample that must occur
/// earlier in the new data for it to count as found, read at every `REPEAT_STRIDE`th
/// position ([`repeats_before`]). Fitted with [`Config::parse_work`] (see [`OPTIMAL_WORK`]):
/// from 16, 32, 64, 128, 256, 512, 1,024 and 2,048 positions and repeats of 0, 16, 32, 64,
/// 128 and 256 bytes, 256 and 64 were within 0.02 of the best mean |log| error at every
/// level (levels 0-3, look 256 without repeats: 0.33, 0.38, 0.42, 0.43; with 64-byte
/// repeats 0.29, 0.35, 0.39, 0.40), and asked of `EXTEND_SAMPLES` of the samples not found
/// from their own positions, 0.31, 0.36, 0.39, 0.41 (32: 0.35, 0.36, 0.39, 0.41) for a
/// fraction of the lookups. Below `REPEAT_MIN` the share hardly moves the modelled work, and
/// the scan over the new data would cost light edits at level 0 up to a sixth of their
/// encode.
const SHARE_LOOK: usize = 256;
const EXTEND_SAMPLES: usize = 64;
const REPEAT_LEN: usize = 64;
const REPEAT_STRIDE: usize = 48;
const REPEAT_MIN: usize = 10;
/// Bytes a key of [`repeats_before`] hashes, and the table entries it may visit a position
/// read on average.
const REPEAT_KEY: usize = 16;
const REPEAT_VISITS: usize = 4;
/// Compares of a sample's bytes at one distance that may fail before [`repeats_before`] stops
/// asking there.
const REPEAT_TRIES: u8 = 4;

/// Binary segments where at least this percentage of samples is unmatched count as heavily
/// changed: there the parse prices literals with the mixed model, and copy flags are in the
/// contexts of binary bytes. Elsewhere either reshaped the parse at a loss (fewer copies to
/// chain into approximate ones).
const HEAVY_CHANGE_UNMATCHED: usize = 40;

/// Segments of binary data coded in fewer than this many bytes on average are joined into
/// groups coded in about `JOIN_SEGMENTS_TARGET` bytes each: each segment pays for its own
/// models and tables. Sparse changes (one byte in every 4 KB of 50 MB at level 3, 8 threads):
/// 22,165 -> 14,212 bytes, decoding on fewer threads (38 -> 68 ms); l1/bin -0.18%, the
/// other binary tuning sets unchanged.
const JOIN_SEGMENTS_BELOW: usize = 1024;
const JOIN_SEGMENTS_TARGET: usize = 4096;

/// Large binary deltas also code groups of segments, about `JOIN_GROUPS` of them, as one
/// stream each, kept where smaller: each segment's models start afresh, which costs most in
/// large binaries changed throughout.
const JOIN_GROUPS: usize = 16;
/// Bytes a joined group's entry is assumed to take beyond a segment's.
const JOINED_ENTRY: usize = 4;

/// The log2 size of the blocks [`Parser::dead_end`] judges (research
/// `NDT_STRETCHLOG`).
const STRETCH_LOG: usize = 12;

/// The order-0 entropy (bits in all) from which an `n`-byte block counts as random: 8 bits a byte
/// less twice the bias of the estimate on uniformly random bytes, `(256 - 1) / (2 n ln 2)` a byte
/// (0.045 bits at 4 KiB, 0.18 at 1 KiB; the estimate's spread is a tenth of that).
fn random_block_bits(n: usize) -> f64 {
    let n = f64::from(u32::try_from(n).unwrap_or(u32::MAX));
    8.0 * n - 255.0 / core::f64::consts::LN_2
}

/// Binary segments that look random and where at least this percentage of samples is
/// unmatched get the fastest level's scan: no tuning-set segment comes close. Research
/// (`NDT_UNMATCHEDGREEDY`, hist round 45): another percentage.
const UNMATCHED_GREEDY: usize = 99;

/// [`Config::binary_one_stream`] from level 4 on (`NDT_BINJOIN=0` off, `=1` on at every
/// level). Fonts and images of 2-32 MiB
/// from the earlier sets (170 pairs): level 4 0.6% smaller, encode 8% longer, decode 5% faster;
/// level 5 0.6%, encode 5%; level 3 3.4% smaller but encode 2.5x and decode 23% longer, level 2
/// 1.9%, 2.6x, 27% (LOG 2026-10-30).
const BINARY_ONE_STREAM: bool = true;

/// [`Config::binary_self_stream`] at level 3 (`NDT_SELFSTREAM=0` off, `=1` on at every level).
/// Overfit audit (2026-10-31, tuning sets of every category): at level 3 it codes
/// PNG screenshots' repeating pixel rows as one stream: 93 of 380 image pairs (29 files)
/// smaller, median -2.4% of those, images -0.42% in total without the animated PNG it was
/// made for, decode 0.94x, encode +12% on images (+1.3% at the median); text, packages and
/// executables unchanged. At levels 1 and 2 it changed only that animated PNG (and three fonts
/// at level 1) for 3-6% more encode time on all fonts and packages at level 1: off there.
const BINARY_SELF_STREAM: bool = true;
/// [`Config::binary_self_stream`] applies up to this size of new data: eight of level 2's
/// segments (level 1's are a quarter of that, decoded on up to four threads; one stream there
/// decoded the changed pairs of 2-8 MiB 9% slower).
pub(crate) const SELF_STREAM_MAX: usize = 8 << 20;

/// See [`Shared::one_stream`].
const ONE_STREAM_UNMATCHED: usize = 75;
const ONE_STREAM_SELF: usize = 10;

/// Whether `found` fails for at least `percent` percent of `UNMATCHED_SAMPLES` positions
/// spread below `last` (none: only for 0), where it holds for those `kept` holds for without
/// being asked. Decided as soon as the positions left cannot change the answer: where most are
/// missed, after the first `percent` percent of them (a lookup that misses tries every way of
/// every position it may be found from), and the kept ones count from the start.
fn misses_reach(
    last: usize,
    (share, of): (usize, usize),
    kept: impl Fn(usize) -> bool,
    mut found: impl FnMut(usize) -> bool,
) -> bool {
    let samples = (0..last).step_by((last / UNMATCHED_SAMPLES).max(1));
    // `missed * of / tried >= share`, in whole numbers.
    let need = share * samples.len();
    let asked = samples.filter(|&i| !kept(i));
    let (mut left, mut missed) = (asked.clone().count(), 0);
    for i in asked {
        if missed * of >= need || (missed + left) * of < need {
            break;
        }
        left -= 1;
        missed += usize::from(!found(i));
    }
    missed * of >= need && (last > 0 || share == 0)
}

/// How many of `samples` (ascending positions of `new`, each followed by at least `len` bytes,
/// `len` at least `REPEAT_STRIDE + REPEAT_KEY - 1`) have their next `len` bytes also at an
/// earlier start in `new`. The samples' keys (hashes of `REPEAT_KEY` bytes) at each of their
/// first `REPEAT_STRIDE` positions go into a table, and `new` is read at every
/// `REPEAT_STRIDE`th position up to the last sample: an earlier occurrence starting anywhere
/// has one of its first `REPEAT_STRIDE` positions there, holding the key of the sample's at
/// the same distance. Gives up (the samples not found so far count as not repeated) after
/// `REPEAT_VISITS` table entries a position read, so that keys many samples share cannot make
/// it slow, and asks a sample at one distance no more after `REPEAT_TRIES` failed compares.
/// (Slots are below the table size.)
#[allow(clippy::cast_possible_truncation)]
fn repeats_before(new: &[u8], samples: &[usize], len: usize) -> usize {
    let Some(&last) = samples.last() else {
        return 0;
    };
    let key = |p: usize| {
        let (words, _) = new[p..p + REPEAT_KEY].as_chunks::<8>();
        words
            .iter()
            .fold(0u64, |h, w| (h ^ u64::from_le_bytes(*w)).wrapping_mul(0x9e37_79b9_7f4a_7c15))
    };
    let bits = (samples.len() * REPEAT_STRIDE * 4).next_power_of_two().ilog2();
    let mask = (1usize << bits) - 1;
    // Per slot: the key's high 32 bits, and the sample number times `REPEAT_STRIDE` plus the
    // distance, plus one (0: empty); linear probing.
    let mut table = vec![(0u32, 0u32); 1 << bits];
    for (n, &i) in samples.iter().enumerate() {
        // A key once a sample: in a run of one repeated pattern all distances have the same.
        let mut keys = [0u64; REPEAT_STRIDE];
        for j in 0..REPEAT_STRIDE {
            let k = key(i + j);
            keys[j] = k;
            if keys[..j].contains(&k) {
                continue;
            }
            let mut at = (k >> (64 - bits)) as usize;
            while table[at].1 != 0 {
                at = (at + 1) & mask;
            }
            table[at] = ((k >> 32) as u32, (n * REPEAT_STRIDE + j + 1) as u32);
        }
    }
    let mut found = vec![false; samples.len()];
    // Compares that failed per slot: a key common in the data (indentation, a table rule)
    // would otherwise be compared at each of its occurrences (8 MB of Markdown: 73 M
    // instructions, the encode's own 65 M).
    let mut failed = vec![0u8; 1 << bits];
    let mut count = 0;
    let mut budget = (last / REPEAT_STRIDE + 1) * REPEAT_VISITS;
    let mut at_new = 0;
    while at_new < last + REPEAT_STRIDE && count < samples.len() {
        let k = key(at_new);
        let mut at = (k >> (64 - bits)) as usize;
        while let (tag, id @ 1..) = table[at] {
            budget = match budget.checked_sub(1) {
                Some(left) => left,
                None => return count,
            };
            let (n, j) = ((id as usize - 1) / REPEAT_STRIDE, (id as usize - 1) % REPEAT_STRIDE);
            let i = samples[n];
            if tag == (k >> 32) as u32 && !found[n] && failed[at] < REPEAT_TRIES && at_new >= j && at_new - j < i {
                if new[at_new - j..at_new - j + len] == new[i..i + len] {
                    found[n] = true;
                    count += 1;
                } else {
                    failed[at] += 1;
                }
            }
            at = (at + 1) & mask;
        }
        at_new += REPEAT_STRIDE;
    }
    count
}

/// Percentage of `UNMATCHED_SAMPLES` positions of `new` whose next 16 bytes occur earlier in
/// `new`, before the window of `segment` bytes they are in: what windows parsed apart cannot
/// copy. Positions at multiples of 8 are kept in a table, first occurrences only, so a
/// sample's 16 bytes are found through the 8-byte key at one of its first 8 positions.
/// (Slots are below the table size; positions fit 32 bits: longer data, past any default
/// [`crate::Limits::one_stream_max`], is not measured.)
#[allow(clippy::cast_possible_truncation)]
fn self_share(new: &[u8], segment: usize) -> usize {
    let last = new.len().saturating_sub(16);
    if last == 0 || segment == 0 || new.len() >= u32::MAX as usize {
        return 0;
    }
    let key = |p: usize| new[p..].first_chunk::<8>().map_or(0, |k| u64::from_le_bytes(*k));
    let bits = (new.len() / 8 * 2).max(2).next_power_of_two().ilog2();
    let slot = |k: u64| (k.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - bits)) as usize;
    let mask = (1usize << bits) - 1;
    // Positions plus one (0: empty), with linear probing.
    let mut table = vec![0u32; 1 << bits];
    let mut p = 0;
    while p + 8 <= new.len() {
        let k = key(p);
        let mut at = slot(k);
        loop {
            match table[at] {
                0 => {
                    table[at] = (p + 1) as u32;
                    break;
                }
                q if key(q as usize - 1) == k => break,
                _ => at = (at + 1) & mask,
            }
        }
        p += 8;
    }
    let first = |k: u64| {
        let mut at = slot(k);
        loop {
            match table[at] {
                0 => return None,
                q if key(q as usize - 1) == k => return Some(q as usize - 1),
                _ => at = (at + 1) & mask,
            }
        }
    };
    let step = (last / UNMATCHED_SAMPLES).max(1);
    let (mut tried, mut found) = (0, 0);
    for i in (0..last).step_by(step) {
        let start = i / segment * segment;
        tried += 1;
        let hit = (0..8).any(|j| {
            first(key(i + j))
                .is_some_and(|q| q >= j && q - j < start && new[q - j..q - j + 16] == new[i..i + 16])
        });
        found += usize::from(hit);
    }
    found * 100 / tried
}

/// Percentage of sampled places of new text that the base must miss for level 2 to
/// build the suffix array (see `Config::text_suffix_array`, `Shared::missing_reaches`). Over
/// 4,400 level-2 text pairs of the matrix, the array saved by missing share: 0–19% 0.05–0.15%,
/// 20–29% 0.35%, 30–39% 1.2%, 40–49% 5.4% (godot uk.po 0→4, 49%: 1,627,204 → 1,474,366).
const TEXT_SA_UNMATCHED: usize = 30;
/// Per mille of sampled places of the new data that the base must miss for levels 4-6 to build
/// the suffix array ([`Shared::with_missing_sa`]; `NDT_SAMISS` with `knobs`, 0: always). The
/// array costs time by the bytes between the common prefix and suffix, however little changed
/// there, and finds more only where the hashed index leaves much unmatched: on 144 text pairs at
/// level 4, where the parse visited under 0.5% of the new bytes the array saved nothing for 20
/// times level 3's whole encode; above 6%, 2% for 0.45 of one. At 100 (core round 34, 860 text
/// tuning pairs) level 4 of text encodes in 0.79 of the time for +0.01% total size, and fonts,
/// images, pdf, office, executables and packages keep their bytes up to 200.
const SA_MISSING_PER_MILLE: usize = 100;
/// The match a sample of [`SA_MISSING_PER_MILLE`] needs to count as found (`NDT_SAMISSLEN`): in
/// repetitive binary data eight bytes ([`UNMATCHED_LEN`]) match somewhere by chance, where the
/// array still finds the longer copy (at 8 bytes, images and text tables lost 1% at level 4).
const SA_MISSING_LEN: usize = 32;
/// The shortest match the suffix array adds for text: shorter ones it finds far away cost
/// more than they save (owid co2 csv 0->4 at level 2: 3,323,271 bytes without the suffix
/// array, 3,403,418 with all its matches from 3 bytes, 3,328,409 from 12; ru.po 0->4
/// 1,548,467, 1,415,721 and 1,411,338). 12 until the structured-text rule below kept the array
/// from such tables: from 6, fair12-14 tuning pairs (3->4, 0->4) at level 3 changed in 573 of
/// 2,330, those median -0.73% (15 larger, at most +2.6%), encode +2.6%; all -0.72% in total
/// (documents -1.2%), encode +2.0%; level 2 -0.49%, encode +1.7%.
const TEXT_SA_MIN: usize = 6;
/// Text with at least this share of digits and structure (`structured_share`) gets no
/// suffix array: in CSV tables of numbers it cost encode time and size (owid co2 0->4 at
/// level 2 +0.2% in 1.7x the time, the Pokemon encounters +0.7%), where JSON (jsdelivr
/// package-lock -2.5%, 31% structure) and C++ (15%) gained. The owid table is 83%,
/// the encounters 96%.
const TEXT_SA_STRUCTURED: usize = 50;
/// Binary data larger than this keeps its windows on all threads (one thread parses about
/// 1 MB/s at that level).
pub(crate) const ONE_STREAM_MAX: usize = 32 << 20;

/// Whether the byte frequencies over a sample of `data` are nearly uniform: at least
/// `RANDOM_BITS` bits of order-0 entropy per byte (random 1 MiB: 7.99).
#[allow(clippy::cast_precision_loss)]
pub(crate) fn looks_random(data: &[u8]) -> bool {
    let mut counts = [0u32; 256];
    let step = (data.len() / TEXT_SAMPLE_CHUNK / RANDOM_SAMPLE_CHUNKS).max(1);
    let mut n = 0u32;
    for chunk in data.chunks(TEXT_SAMPLE_CHUNK).step_by(step) {
        for &b in chunk {
            counts[usize::from(b)] += 1;
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            n += chunk.len() as u32;
        }
    }
    if n == 0 {
        return false;
    }
    let total = f64::from(n);
    let bits: f64 = counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = f64::from(c) / total;
            -p * crate::math::log2(p)
        })
        .sum();
    bits >= RANDOM_BITS
}

const RANDOM_SAMPLE_CHUNKS: usize = 64;
const RANDOM_BITS: f64 = 7.9;

/// A repeat, diagonal or proportional candidate this long skips the index search.
const REP_ENOUGH: usize = 16;

/// `rep_enough` for text at levels 2 and 3: a repeat that goes on for as long as the shortest
/// base copy. Most of the optimal parse's nodes lie inside copies it already holds; searching
/// the indexes there rarely found a copy it would rather start (fair12-14 tuning text, 2,330
/// pairs, level 3, one thread, with `target_back`; size total / encode instructions total /
/// median per pair: 16 -0.70% / 1.04 / 1.03, 8 -0.62% / 0.93 / 0.98, 6 -0.57% / 0.88 / 0.95, 4
/// -0.47% / 0.83 / 0.93, 3 -0.28% / 0.80 / 0.92). Level 2 had 32: with 4 -0.51%, 0.76 / 0.90.
const TEXT_REP_ENOUGH: usize = MIN_BASE_COPY;

/// Base copies at least this long anchor the greedy parser: the position aligned with them
/// stays a candidate after it wanders off to short matches elsewhere.
const ANCHOR_LEN: usize = 32;

/// Base sources this close to the anchored position do not count as leaving it.
const ANCHOR_NEAR: usize = 64;

/// Estimated bits by which the next position's match must beat the current one for the lazy
/// parser to emit a literal first.
const LAZY_MARGIN: i64 = 12;

/// The shortest copy from the last target distance the greedy prices as a repeat
/// ([`Pick::target_at`]).
const REPEAT_TARGET_MIN: usize = 4;

impl Config {
    /// The settings for `changed` bytes of new data between the common prefix and suffix:
    /// the static tables price small edits well and quickly, large ones badly, so those are
    /// priced with the adaptive model (the fast layout is still tried).
    pub(crate) fn for_changed(self, changed: usize) -> Self {
        Self {
            adaptive_prices: self.fast
                && !self.greedy
                && changed >= crate::tune::get("ADAPTMIN", ADAPTIVE_MIN_CHANGED),
            ..self
        }
    }

    /// Whether the parse prices with the fast layout's static tables.
    const fn fast_prices(self) -> bool {
        self.fast && !self.adaptive_prices
    }

    /// The settings with text literals coded in seeded order-2 contexts wherever smaller
    /// (level 6, on its own parse and on those of the levels below that it tries: the fair3
    /// tuning L4 parse of a few new sentences was smaller than L5's).
    pub(crate) const fn without_mixed_literals(self) -> Self {
        Self { mixed_literals: false, ..self }
    }

    /// The same with small text codings also tried in the fast layout ([`Config::fast_trial`]).
    pub(crate) const fn with_fast_trial(self) -> Self {
        Self { fast_trial: true, ..self }
    }

    /// [`Config::limited`] of index bits and the three bounds in MiB.
    const fn limited_of(bits: u32, [one, own, random]: [u16; 3]) -> u64 {
        bits as u64 | (one as u64) << 8 | (own as u64) << 24 | (random as u64) << 40
    }

    /// The index tables' largest size, log2 ([`crate::Limits::index_bits`]).
    #[allow(clippy::cast_possible_truncation)] // a field of 8 bits
    pub(crate) const fn index_bits(self) -> u32 {
        (self.limited & 0xff) as u32
    }

    /// The one-stream, self-stream and random-parse bounds in bytes (`usize::MAX`: none).
    #[allow(clippy::cast_possible_truncation)] // fields of 16 bits
    pub(crate) const fn stream_maxima(self) -> (usize, usize, usize) {
        (bytes((self.limited >> 8) as u16), bytes((self.limited >> 24) as u16), bytes((self.limited >> 40) as u16))
    }

    /// The cap on decoding time (tests).
    #[cfg(test)]
    pub(crate) const fn slowdown_cap(self) -> u16 {
        self.slowdown_cap
    }

    /// The values [`crate::Options::config`] tunes ([`Tunable`]).
    pub(crate) const fn tunable(&self) -> Tunable {
        Tunable { slowdown_cap: self.slowdown_cap, sa_max_mib: self.sa_max_mib, limited: self.limited, depth: 1 }
    }

    /// The same with `t` (from [`Config::tunable`]): its cap, suffix array bound and limits, and
    /// searching `t.depth` times as far ([`crate::Options::search_depth`]): ways in the hashed
    /// indexes, the suffix array's candidates on each side and steps, the match length that ends
    /// a search, and the misses before the parser skips ahead.
    pub(crate) const fn with_tunable(self, t: Tunable) -> Self {
        Self {
            slowdown_cap: t.slowdown_cap,
            sa_max_mib: t.sa_max_mib,
            limited: t.limited,
            base_ways: self.base_ways.saturating_mul(t.depth),
            target_ways: self.target_ways.saturating_mul(t.depth),
            sa_side: self.sa_side.saturating_mul(t.depth),
            sa_steps: self.sa_steps.saturating_mul(t.depth),
            nice: self.nice.saturating_mul(t.depth),
            skip_after: self.skip_after.saturating_mul(t.depth),
            ..self
        }
    }

    /// The same with words offered at identifier parts.
    pub(crate) fn with_word_parts(self, word_parts: bool) -> Self {
        Self { word_parts: crate::tune::get("WORD_PARTS", usize::from(word_parts)) == 1, ..self }
    }

    /// The same for a lower level's body coded for a higher level ([`Config::fallback`]).
    pub(crate) const fn fallback(self) -> Self {
        Self { fallback: true, ..self }
    }

    /// Level 4's settings from level 5's (`Options::level`): without mixed literals, small text
    /// codings also tried in the fast layout, decoding time capped at [`LEVEL4_SLOWDOWN_CAP`].
    pub(crate) fn single(self) -> Self {
        let cap = u16::try_from(crate::tune::get("SLOWCAP", LEVEL4_SLOWDOWN_CAP.into())).unwrap_or(u16::MAX);
        Self { slowdown_cap: cap, ..self.without_mixed_literals().with_fast_trial() }
    }

    /// The same for data a layer expanded from `input` bytes of the caller's input (0: the input
    /// itself, [`Options::expanded_from`](crate::Options)): levels 4-6 build the suffix array
    /// over at most the input and `budget` more ([`crate::Limits::suffix_array_budget`], down to a MiB). Its memory follows the input's size, as
    /// the hashed indexes' does, and not what a container holds inside it: a 1.9 MB PDF's
    /// images expand to 177 MB, whose array took 2.2 GB. Research: `NDT_SABUDGET` (bytes).
    pub(crate) fn with_expansion(self, input: usize, budget: usize) -> Self {
        if input == 0 || !self.suffix_array {
            return self;
        }
        let max = input.saturating_add(crate::tune::get("SABUDGET", budget)) >> 20;
        Self { sa_max_mib: self.sa_max_mib.min(u16::try_from(max).unwrap_or(u16::MAX)), ..self }
    }

    /// [`Config::sa_max_mib`] in bytes.
    pub(crate) const fn sa_max(self) -> usize {
        (self.sa_max_mib as usize) << 20
    }

    /// The same inside a layer whose own decoding takes `cycles` ([`Config::outer_work`]).
    pub(crate) fn with_outer_work(self, cycles: u64) -> Self {
        Self { outer_work: u32::try_from(cycles / 1000).unwrap_or(u32::MAX), ..self }
    }

    /// [`Config::outer_work`] in cycles.
    fn outer(self) -> u64 {
        u64::from(self.outer_work) * 1000
    }

    /// The same without context mixing.
    pub(crate) const fn without_cm(self) -> Self {
        Self { cm: false, ..self }
    }

    /// The same for new data that is text whatever its bytes look like.
    pub(crate) const fn as_text(self) -> Self {
        Self { text: true, ..self }
    }

    pub(crate) const fn with_text_order2(self) -> Self {
        Self {
            mixed_literals: true,
            text_order2: true,
            ..self
        }
    }

    /// Whether segments may code their literals with the mixed model: at the levels that
    /// allow it. It decodes slower, so the coding is kept only where smaller.
    const fn mixes_literals(self) -> bool {
        self.mixed_literals && !self.greedy
    }

    /// Level 0's settings: the fastest level's with a one-way base index (encode 15% faster
    /// for 4% larger raw deltas on the text and data tuning lists).
    pub(crate) fn raw(self) -> Self {
        Self {
            base_ways: crate::tune::get("BWAYS", 1).max(1),
            raw_prices: crate::tune::get("RAWPRICE", 1) == 1,
            parse_work: RAW_WORK,
            ..self
        }
    }

    /// The same settings with only the base around the edits indexed.
    pub(crate) const fn near_only(self) -> Self {
        Self {
            far: false,
            suffix_array: false,
            ..self
        }
    }

    #[allow(clippy::too_many_lines)] // a table of settings
    pub(crate) fn level(level: u8) -> Self {
        let c = match level.clamp(1, MAX_LEVEL) {
            1 => Self {
                dense_stride: 4,
                far_stride: 16,
                margin: 1024,
                base_ways: 4,
                target_ways: 2,
                target_edge: 16,
                base_copy_edge: 16,
                suffix_array: false,
                text_suffix_array: false,
                sa_max_mib: SA_WHOLE_MIB,
                limited: DEFAULT_LIMITED,
                sa_side: 0,
                sa_steps: 0,
                nice: 64,
                all_lengths: 2,
                skip_after: 32,
                skip_max: usize::from(SKIP_MAX),
                random_skip_max: RANDOM_SKIP_MAX,
                greedy: true,
                raw_prices: false,
                fast: true,
                slowdown_price: FAST_SLOWDOWN_PRICE,
                slowdown_cap: SLOWDOWN_CAP,
                outer_work: 0,
                approx_priced: false,
                mixed_priced: false,
                price_joins: false,
                adaptive_prices: false,
                fast_slack: 25,
                fallback: false,
                lazy: true,
                separate_slack: 3,
                far: true,
                long: false,
                long_target: false,
                older_targets: false,
                index_shrink: 0,
                scan: true,
                approx_search: false,
                touch: true,
                mixed_literals: false,
                predicted_flags: false,
                follow: FOLLOW,
                race: false,
                small_binary_segments: true,
                text_segment_log: TEXT_SEGMENT_LOG,
                text_one_stream: false,
                binary_one_stream: false,
                binary_self_stream: false,
                text_order2: false,
                cm: cfg!(feature = "cm"),
                soft_sources: false,
                text: false,
                structured_nice: 0,
                text_window_prefix: false,
                binary_window_prefix: false,
                approximate_runs: 0,
                field_runs: 0,
                approx_parse: false,
                approx_copies: false,
                text_touch: false,
                good: 0,
                copy_price: 0,
                rep_enough: REP_ENOUGH,
                text_rep_enough: 0,
                target_back: false,
                words: false,
                word_parts: false,
                fast_trial: false,
                parse_work: GREEDY_WORK,
            },
            2 => Self {
                fast_slack: FAST_ALWAYS,
                copy_price: COPY_PRICE,
                rep_enough: 2 * REP_ENOUGH,
                text_suffix_array: crate::tune::get("TEXTSA", 1) == 1,
                binary_self_stream: false,
                binary_window_prefix: false,
                price_joins: false,
                ..Self::level(3)
            },
            3 => Self {
                binary_one_stream: false,
                binary_self_stream: BINARY_SELF_STREAM,
                fast: true,
                // The adaptive layout, decoding 1.4-1.8x more slowly, only where 3% smaller: at 1%
                // (the shared near-tie) 102 of 3,208 tuning text pairs came out 2-3% smaller and
                // decoded that much slower for -0.02..-0.07% in total; at the default level the
                // decode time counts more (user, 2026-11-02).
                fast_slack: 3,
                // Its decoding is slower (the adaptive layout at the fast levels decodes for speed).
                soft_sources: false,
                slowdown_price: SLOWDOWN_PRICE,
                slowdown_cap: SLOWDOWN_CAP,
                approx_priced: false,
                price_joins: crate::tune::get("PRICEJOIN", 1) == 1,
                older_targets: false,
                approx_search: false,
                small_binary_segments: true,
                approximate_runs: APPROXIMATE_RUN,
                field_runs: FIELD_RUN,
                text_window_prefix: crate::tune::get("WINPREFIX", 1) == 1,
                binary_window_prefix: true,
                text_touch: true,
                good: GOOD,
                text_rep_enough: TEXT_REP_ENOUGH,
                target_back: true,
                text_suffix_array: crate::tune::get("TEXTSA3", 1) == 1,
                // Searched only where the suffix array is built (text; see `Shared::new`).
                sa_side: 1,
                sa_steps: 8,
                parse_work: OPTIMAL_WORK,
                ..Self::level(4)
            },
            4 => Self {
                dense_stride: 1,
                far_stride: 2,
                margin: 4096,
                base_ways: 4,
                target_ways: 4,
                target_edge: usize::MAX / 4,
                base_copy_edge: 256,
                suffix_array: false,
                text_suffix_array: false,
                sa_max_mib: SA_WHOLE_MIB,
                limited: DEFAULT_LIMITED,
                sa_side: 0,
                sa_steps: 0,
                nice: 128,
                all_lengths: 128,
                skip_after: 256,
                skip_max: usize::from(SKIP_MAX),
                random_skip_max: SKIP_MAX,
                greedy: false,
                raw_prices: false,
                fast: false,
                adaptive_prices: false,
                fast_slack: 0,
                fallback: false,
                // From here on approximate copies and difference literals pay for their decoding
                // time as at level 3, within the level's cap (level 4: `Config::single`); without
                // the price only an accident of pruning kept the slowest out (LOG 2026-11-06 core
                // round 15).
                slowdown_price: SLOWDOWN_PRICE,
                slowdown_cap: LEVEL4_SLOWDOWN_CAP,
                outer_work: 0,
                approx_priced: true,
                mixed_priced: false,
                price_joins: false,
                lazy: false,
                separate_slack: 0,
                far: true,
                long: true,
                long_target: true,
                older_targets: true,
                index_shrink: 1,
                scan: false,
                approx_search: true,
                touch: false,
                mixed_literals: false,
                predicted_flags: false,
                follow: 0,
                race: false,
                small_binary_segments: false,
                text_segment_log: TEXT_SEGMENT_LOG,
                text_one_stream: false,
                binary_one_stream: BINARY_ONE_STREAM,
                // The whole of `Shared::one_stream`'s rule applies from here on.
                binary_self_stream: false,
                text_order2: false,
                cm: cfg!(feature = "cm"),
                soft_sources: crate::tune::get("SOFT", 1) == 1,
                text: false,
                structured_nice: 0,
                text_window_prefix: false,
                binary_window_prefix: false,
                approximate_runs: 0,
                field_runs: 0,
                approx_parse: false,
                approx_copies: false,
                text_touch: false,
                good: 0,
                copy_price: 0,
                rep_enough: REP_ENOUGH,
                text_rep_enough: 0,
                target_back: false,
                words: true,
                word_parts: false,
                fast_trial: false,
                parse_work: (0, 0),
            },
            5 => Self {
                slowdown_cap: SIZE_SLOWDOWN_CAP,
                suffix_array: true,
                far_stride: 1,
                base_copy_edge: usize::MAX / 4,
                sa_side: 4,
                sa_steps: 64,
                skip_after: 1024,
                index_shrink: 0,
                mixed_literals: true,
                predicted_flags: true,
                text_segment_log: TEXT_SEGMENT_LOG + 1,
                text_one_stream: crate::tune::get("ONESTREAM", 1) == 1,
                structured_nice: STRUCTURED_NICE,
                ..Self::level(4)
            },
            _ => Self {
                base_ways: 8,
                sa_side: 8,
                sa_steps: 128,
                nice: 256,
                slowdown_cap: SMALLEST_SLOWDOWN_CAP,
                ..Self::level(5)
            },
        };
        c.tuned()
    }

    /// Applies the `NDT_*` research overrides.
    fn tuned(self) -> Self {
        let mut c = self;
        let t = crate::tune::get;
        c.dense_stride = t("BSTRIDE", c.dense_stride).max(1);
        c.far_stride = t("FAR_STRIDE", c.far_stride).max(1);
        c.margin = t("MARGIN", c.margin);
        c.base_ways = t("BWAYS", c.base_ways).max(1);
        c.target_ways = t("TWAYS", c.target_ways).max(1);
        c.target_edge = t("TEDGE", c.target_edge);
        c.base_copy_edge = t("BASE_EDGE", c.base_copy_edge);
        c.suffix_array = t("SA", usize::from(c.suffix_array)) == 1;
        c.sa_max_mib = u16::try_from(t("SAMAX", c.sa_max()) >> 20).unwrap_or(u16::MAX);
        c.sa_side = t("SA_SIDE", c.sa_side);
        c.sa_steps = t("SA_STEPS", c.sa_steps);
        c.nice = t("NICE", c.nice).max(8);
        c.structured_nice = t("SNICE", c.structured_nice);
        c.all_lengths = t("ALL_LENGTHS", c.all_lengths);
        c.skip_after = t("SKIP_AFTER", c.skip_after);
        c.greedy = t("GREEDY", usize::from(c.greedy)) == 1;
        c.fast = t("FAST", usize::from(c.fast)) == 1;
        c.fast_slack = u16::try_from(t("FSLACK", c.fast_slack.into())).unwrap_or(FAST_ALWAYS);
        c.words = t("WORDS", usize::from(c.words)) == 1;
        c.slowdown_price = t("SLOWPRICE", c.slowdown_price);
        c.slowdown_cap = u16::try_from(t("SLOWCAP", c.slowdown_cap.into())).unwrap_or(u16::MAX);
        c.approx_priced = t("APXPRICED", usize::from(c.approx_priced)) == 1;
        c.mixed_priced = t("MIXPRICED", usize::from(c.mixed_priced)) == 1;
        c.price_joins = t("PRICEJOINS", usize::from(c.price_joins)) == 1;
        c.lazy = t("LAZY", usize::from(c.lazy)) == 1;
        c.separate_slack = u16::try_from(t("SLACK", c.separate_slack.into())).unwrap_or(u16::MAX);
        c.index_shrink = u8::try_from(t("SHRINK", c.index_shrink.into())).unwrap_or(0);
        c.long = t("LONG", usize::from(c.long)) == 1;
        c.long_target = t("LONG_TARGET", usize::from(c.long_target)) == 1;
        c.scan = t("SCAN", usize::from(c.scan)) == 1;
        c.touch = t("TOUCH", usize::from(c.touch)) == 1;
        c.mixed_literals = t("MIXLIT", usize::from(c.mixed_literals)) == 1;
        c.predicted_flags = t("PREDFLAGS", usize::from(c.predicted_flags)) == 1;
        c.follow = t("FOLLOW", c.follow);
        c.race = t("RACE", usize::from(c.race)) == 1;
        c.small_binary_segments = t("SMALLSEG", usize::from(c.small_binary_segments)) == 1;
        c.approximate_runs = t("APARSE", c.approximate_runs);
        c.field_runs = t("FRUN", c.field_runs);
        c.text_touch = t("TEXT_TOUCH", usize::from(c.text_touch)) == 1;
        c.good = t("GOOD", c.good);
        c.copy_price = u32::try_from(t("OPCOST", c.copy_price as usize)).unwrap_or(0);
        c.rep_enough = t("REPENOUGH", c.rep_enough);
        c.text_rep_enough = t("TREPENOUGH", c.text_rep_enough);
        c.target_back = t("TBACK", usize::from(c.target_back)) == 1;
        c.fast_trial = t("FASTTRIAL", usize::from(c.fast_trial)) == 1;
        c.older_targets = t("OLDER", usize::from(c.older_targets)) == 1;
        c.text_touch = t("TTOUCH", usize::from(c.text_touch)) == 1;
        c
    }

    /// Segments of binary data cover at least `1 << log` bytes: at the fastest level, twice
    /// that (see `SCAN_SEGMENT_GROWTH`).
    const fn min_binary_segment_log(self, log: u32) -> u32 {
        if self.scan {
            log + SCAN_SEGMENT_GROWTH
        } else {
            log
        }
    }
}

/// Binary segments at the fastest level are this many powers of two larger: 2 MiB, on any
/// thread count, which decodes in about 2 ms (several per decoding thread). Before, they
/// were cut by thread count: one stream on one thread, which also decoded on one thread
/// (gh ARM64, 39 MB: 53 ms on 1-32 threads of a Zen 5) and was larger. Against that, 106
/// executable tuning pairs (latest updates, 3-235 MB, 5 platforms): median -3.9% (p90 +0.1%,
/// worst +1.6%), encode +4% instructions; against 8 threads' cut (256 KiB-2 MiB) median
/// -0.1%, total -0.2%. 1 MiB was no smaller and encoded in 1.3x the instructions; 4 MiB was
/// larger (median +0.9%).
const SCAN_SEGMENT_GROWTH: u32 = 1;

/// A match on a cheap candidate this long is taken by [`Parser::scan`] without a search.
const SCAN_EARLY: usize = 4;

/// Positions [`Parser::scan`] looks ahead before taking a match, and of those how many with
/// a search.
const SCAN_LAZY: usize = 2;
const SCAN_LAZY_SEARCH: usize = 1;

/// Bytes after a position where the diagonal resuming makes [`Parser::scan`] take the
/// position as a literal without a search: a changed field.
const SCAN_RESUME: usize = 4;

/// Positions at each end of a copy [`Parser::scan`] adds to the target index.
const SCAN_TARGET_EDGE: usize = 4;

/// A parse that may give up does so beyond this many operations or literals: no fast-layout
/// delta that large comes out at `LAZY_INDEX_ACCEPT` bytes.
const ABANDON_OPS: usize = 128;
const ABANDON_LITERALS: usize = 256;

/// The same for the optimal parser, which gave up on no near-only try that would have been
/// kept (fresh3 data 1.2x faster at level 3, wk and curl 1.1x).
const OPTIMAL_ABANDON_OPS: usize = 32;
const OPTIMAL_ABANDON_LITERALS: usize = 128;

/// Shortest approximate run the level 3 parse of heavily changed binary data takes as one
/// copy, the share of matching bytes it maximizes, and exact stretches it ends before.
/// fresh3 binaries (2 threads): +0.3% for 1.29x; fb -0.1%, hb -0.8%, bis/r -0.5%, bin
/// unchanged (too little changed for the gate).
const APPROXIMATE_RUN: usize = 48;

/// [`Config::field_runs`] at the default level: Arch tuning binaries (48 pairs) −0.23% and 25%
/// faster to encode, Electron −1.5%, gh −1.8%, Chrome +0.45% (twice as fast); at L5 mixed
/// (Electron +2.1%), so not there.
const FIELD_RUN: usize = 32;

/// [`Config::parse_work`] of levels 0, 1 and 2-3, fitted to one-thread encodes of the fair12-14
/// tuning pairs with new text of at least 256 KB (434 pairs, 3->4 and 0->4; instructions at 12
/// a nanosecond; least mean |log| error): per byte 2.0 + 731 u, 4.0 + 1,231 u and 11.7 + 9,340
/// u instructions for the share `u` of samples unmatched ([`Shared::missing_share`]); levels 0-3
/// predicted/measured median 1.00, p10-p90 0.66-1.78, 0.59-1.82, 0.49-1.80 and 0.48-1.88,
/// where the share read from each sample's own few positions, with a floor of 40 per mille
/// below which it did not count, gave 0.52-7.7, 0.44-3.2, 0.33-4.5 and 0.31-4.8.
const RAW_WORK: (u64, u64) = (170, 61);
const GREEDY_WORK: (u64, u64) = (333, 103);
const OPTIMAL_WORK: (u64, u64) = (976, 778);

/// [`Config::text_segment_log`] below level 5.
const TEXT_SEGMENT_LOG: u32 = 20;

/// New data just before a text window that the greedy parse indexes in full
/// ([`Shared::parse_after`]), and the stride it indexes the new data before that at: mostly new
/// JSON of 4.4 MB at level 1 in windows of 1 MiB on 8 threads 1.0% larger than one stream for
/// 1.18x the instructions; only the 1 MiB before, 7.3%; all of it, 0.35% for 1.46x.
const GREEDY_PREFIX: usize = 256 << 10;
const GREEDY_FAR_STRIDE: usize = 4;
/// ...at most this many positions of it (the stride grows on large data).
const GREEDY_FAR_POSITIONS: usize = 1 << 20;
/// Nanoseconds a position of a window's prefill takes ([`Shared::prefix_pays`]) at the optimal
/// and the greedy levels: the instructions prefixed windows took beyond one stream's parse,
/// fitted to their prefill, unmatched and all bytes (69 parses of 2-22 MB text at levels 1-3
/// on two threads), were 95 a position at levels 2 and 3 and 40 at level 1 (the disassembly's
/// loop alone: 50-70). The new data's repeats, which the windows find in the data before them,
/// added nothing to it (0-4 instructions a repeated byte). Kept after the long index's prefill
/// went to every `LONG_STRIDE`th position: at levels 2-3 the threshold also stands for where
/// the windows parsed apart come out heavy enough for [`Shared::encode_windows`] to parse them
/// prefixed after all, which the sampled share cannot tell better (LOG 2026-11-06 "prefixed
/// windows' fallback"); priced at the cheaper prefill, more light edits took the prefixed
/// parse (62 pairs near the threshold, time over the faster choice 1.033 -> 1.045-1.135).
const PREFILL_WORK: u64 = 8;
const GREEDY_PREFILL_WORK: u64 = 3;
/// New data before a text window that its parse indexes ([`Shared::parse_after`]).
const WINDOW_PREFIX: usize = 4 << 20;
/// Of the new data before that, every this many positions go to the long-string index...
const FAR_PREFIX_STRIDE: usize = 4;
/// ...but no more than this many per window (the stride grows on very large data).
const FAR_PREFIX_POSITIONS: usize = 4 << 20;

/// Percentage of the windows coded apart that the stream of windows copying from the ones
/// before must come within to be kept: it decodes on one thread (iptv CSV −1.6%, decode 8.6 →
/// 17.3 ms; covid CSV −26%).
const PREFIX_GAIN: usize = 85;

/// Text windows are parsed again copying from the ones before only where the delta is at
/// least `1 / PREFIX_NEW_SHARE` of the new data (heavily changed or new text).
pub(crate) const PREFIX_NEW_SHARE: usize = 50;
const APPROXIMATE_RUN_SHARE: usize = 80;
const APPROXIMATE_RUN_EXACT: usize = 32;

/// Level 3 takes copies of `GOOD` bytes `GOOD_AHEAD` nodes after the first is found, in
/// text of up to `GOOD_MAX_LEN` bytes: the larger inputs (records of JSON and XML) lost up
/// to 2% with it. Level 3, 1 thread (size, encode speed): fresh3 source +0.59% 1.44x,
/// documents +0.16% 1.13x, data +0.02%; mdn sample -0.06% 1.13x, hopairs -0.24%, db pairs
/// +0.04% 1.08x; the larger lists unchanged. (64: source -0.04% 1.31x, documents 1.08x.)
const GOOD: usize = 48;
const GOOD_AHEAD: usize = 4;
const GOOD_MAX_LEN: usize = 1 << 20;

/// Block of [`Parser::approximate_extension`].
const FOLLOW_BLOCK: usize = 16;

/// Matching bytes per `FOLLOW_BLOCK` that let the fastest level's scan follow a diagonal
/// approximately (its coding has approximate copies).
const FOLLOW: usize = 10;

/// A copy [`Parser::scan`] found: score, source, bytes taken back from the literals and
/// length including them.
type Found = Option<(i64, Src, usize, usize)>;

const WINDOW: usize = 1 << 12;
/// Literals [`Parser::diagonal_detour`] may spend to get back on the diagonal.
const DETOUR_LITERALS: usize = 4;
const INF: u32 = u32::MAX;
/// Length values whose prices the parser keeps as rows: as many as the levels from 3 on
/// offer at every length (`Config::all_lengths`; at 64 the longer ones, priced one at a time,
/// took 7% of level 3's encode on text with much new in it).
const LEN_ROW: usize = 128;
/// Positions ahead of the optimal parser whose index buckets it prefetches.
const PREFETCH_AHEAD: usize = 8;

#[derive(Clone, Copy, Debug)]
struct Cand {
    src: Src,
    len: usize,
    back: usize,
}

/// Base matches found in the optimal parser's current block, by diagonal: where each
/// starts in the new data (extended back as far as it matches) and ends.
#[derive(Default)]
struct Runs {
    /// Block start, base position minus new position, start and end.
    slots: Vec<(usize, usize, usize, usize)>,
}

/// Slots of [`Runs`].
const RUNS: usize = 64;

impl Runs {
    #[allow(clippy::cast_possible_truncation)]
    fn slot(diagonal: usize) -> usize {
        ((diagonal as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (u64::BITS - RUNS.ilog2())) as usize
    }

    /// Start and end of the run found in block `block` that base position `p` continues at
    /// new position `i`, if any.
    #[inline]
    fn get(&self, block: usize, p: usize, i: usize) -> Option<(usize, usize)> {
        let diagonal = p.wrapping_sub(i);
        let &(b, d, from, end) = self.slots.get(Self::slot(diagonal))?;
        (b == block && d == diagonal && from <= i && i < end).then_some((from, end))
    }

    /// Notes the match of `len` bytes at base position `p` and new position `i`, extended back
    /// by `back`.
    #[inline]
    fn put(&mut self, block: usize, p: usize, i: usize, back: usize, len: usize) {
        if self.slots.is_empty() {
            self.slots = vec![(usize::MAX, 0, 0, 0); RUNS];
        }
        let diagonal = p.wrapping_sub(i);
        self.slots[Self::slot(diagonal)] = (block, diagonal, i - back, i + len);
    }
}

/// The last operation on the cheapest known path to a node: the node it starts from, and
/// its source (`None`: a literal) and length. The cost of that path is kept apart, so that
/// offering a copy at many lengths is a minimum over a row of prices.
#[derive(Clone, Copy, Debug)]
struct Link {
    from: u32,
    len: u32,
    src: Option<Src>,
}

const UNLINKED: Link = Link {
    from: 0,
    len: 0,
    src: None,
};

/// Index of the static length table copies from `src` use, in [`fast_length_rows`].
const fn kind_index(src: Src) -> usize {
    match src {
        Src::Rep(0) => 0,
        Src::Rep(DIAGONAL) => 2,
        Src::Rep(_) => 1,
        Src::Base(_) => 3,
        Src::Target(_) => 4,
    }
}

/// The static length prices of each [`kind_index`], by length below `LEN_ROW`.
fn fast_length_rows() -> &'static [[u32; LEN_ROW]; 5] {
    static ROWS: crate::sync::Once<[[u32; LEN_ROW]; 5]> = crate::sync::Once::new();
    ROWS.get_or_init(|| {
        let prices = crate::fast::prices();
        [
            Src::Rep(0),
            Src::Rep(1),
            Src::Rep(DIAGONAL),
            Src::Base(0),
            Src::Target(1),
        ]
        .map(|src| {
            let table = prices.lengths_for(src);
            core::array::from_fn(|l| crate::fast::Prices::length_in(table, l.max(1)))
        })
    })
}

/// Offers `link` at length `l` of the nodes `costs` and `links` start at, for `cost`.
#[inline(always)]
#[allow(clippy::cast_possible_truncation)]
fn offer(costs: &mut [u32], links: &mut [Link], l: usize, cost: u32, link: Link) {
    if cost < costs[l] {
        costs[l] = cost;
        links[l] = Link {
            len: l as u32,
            ..link
        };
    }
}

/// Whether any of the lengths from `first` on, one per price in `row`, each for `head` plus
/// its price, would cost less than `costs` has.
#[inline(always)]
fn lowers_row(costs: &[u32], first: usize, head: u32, row: &[u32]) -> bool {
    row.iter().zip(&costs[first..]).any(|(&price, &cost)| head + price < cost)
}

/// Offers `link` at the lengths from `first` on, one per price in `row`, each for `head`
/// plus its price.
#[inline(always)]
#[allow(clippy::cast_possible_truncation)]
fn offer_row(
    costs: &mut [u32],
    links: &mut [Link],
    first: usize,
    head: u32,
    row: &[u32],
    link: Link,
) {
    let costs = &mut costs[first..first + row.len()];
    let links = &mut links[first..first + row.len()];
    for (l, ((cost, slot), &price)) in costs.iter_mut().zip(links.iter_mut()).zip(row).enumerate() {
        let offered = head + price;
        if offered < *cost {
            *cost = offered;
            *slot = Link {
                len: (first + l) as u32,
                ..link
            };
        }
    }
}

struct Parser<'a> {
    base: &'a [u8],
    new: &'a [u8],
    /// The adaptive model the parse prices with and codes its operations with as it goes,
    /// if it is not priced with the static tables. Those leave the coding to whoever needs it
    /// (level 2 keeps text in the fast layout, level 3 codes both layouts from the operations);
    /// starting a model they never read took ~10,000 instructions (56 KB) per parse.
    coder: Option<Box<Coder>>,
    /// The base index's step where blocks of `new` may be coded as
    /// literals without being parsed ([`Parser::dead_end`]; 0: never), their size, and what is
    /// known of each (0 not yet judged, 1 dead, 2 parsed), and whether the check also consults the
    /// long indexes and the suffix array ([`Shared::stretch_high`]).
    dead: (usize, usize, Vec<u8>, bool),
    st: State,
    base_index: &'a BaseIndex,
    long_index: Option<&'a LongIndex>,
    target_index: TargetIndex,
    long_target: Option<LongTargetIndex>,
    costs: Vec<u32>,
    links: Vec<Link>,
    states: Vec<State>,
    cands: Vec<Cand>,
    /// Base and target matches found in the current block ([`Parser::candidates`]).
    runs: [Runs; 2],
    path: Vec<(Option<Src>, usize)>,
    sa: Option<&'a crate::sa::SaIndex>,
    sa_buf: core::cell::RefCell<Vec<(usize, usize)>>,
    cfg: Config,
    misses: usize,
    /// The greedy parse's short detours from the anchored alignment that came back near it,
    /// and all whose end it saw (back near it, or a long base copy elsewhere), each counted
    /// once more: the share of leavings [`Pick::offer_raw`] charges coming back for.
    returns: (u32, u32),
    /// Position of the block the optimal parser is working on.
    block_start: usize,
    ops: Vec<(Option<Src>, usize)>,
    /// Where this parser's part of the new data starts within all of it.
    offset: usize,
    /// Length of all of the new data.
    full_len: usize,
    /// Set when this parse gives up: it already holds too much to be the small delta it was
    /// tried for (see [`Shared::with_abandon`]).
    abandon: Option<&'a core::sync::atomic::AtomicBool>,
    /// Bytes at the start and at the end of the whole new data that equal those of the base.
    prefix: usize,
    suffix: usize,
    /// Dense index of the base around where this parse left diagonals.
    near: Option<Near>,
    /// Shortest approximate run along the diagonal the parser takes as one copy (0: none).
    approx_min: usize,
    /// Whether the parse took an approximate copy.
    inexact: bool,
    /// Whether the scan parse extended a copy approximately along its diagonal.
    followed: bool,
    /// Diagonal and position before which no approximate run starts on it.
    approx_checked: (usize, usize),
    /// See `Config::copy_price`.
    op_cost: u32,
    /// See `Config::rep_enough`.
    rep_enough: usize,
    /// x86-64 code ranges of the base and the shortest run along a diagonal whose differing
    /// bytes all lie in reference fields that is taken as one approximate copy (0: never).
    code: &'a [(usize, usize)],
    /// Where the targets of its references may lie ([`crate::filter::x86_target_end`]).
    targets: usize,
    field_min: usize,
    /// The virtual address range of a PE image (absolute pointers into it; empty if none).
    image: (u64, u64),
    /// Copies this long end the block `GOOD_AHEAD` nodes after the first is found (0: only
    /// `nice` ones end it, at once).
    good: usize,
    /// Where the optimal parse starts in `new` (the data before it can be copied from).
    begin: usize,
    /// Dictionary words found at a node (reused).
    words: Vec<(u32, u8, usize)>,
    /// Whether the parse offers dictionary words (text at the levels that use them).
    dict: bool,
}

/// A parse's adaptive model and the coder of its operations ([`Parser::coder`]). Boxed: the
/// parser is moved around, and the model is larger than the rest of it.
struct Coder {
    model: PricedModel,
    enc: Encoder,
}

/// A parser's dense index of the parts of the base it needed: the blocks around each base
/// position where its parse left a diagonal, indexed when first needed. With it the shared
/// index can be sparse everywhere: a dense index over all of the base between the first and
/// the last edit cost most of the encode on large files with edits throughout, and its
/// short matches far from the diagonal led the greedy parser astray (L1 sizes: data -16%,
/// tarballs -11%, curl -13%, sample -0.8%).
struct Near {
    index: BaseIndex,
    /// One bit per block of `1 << NEAR_BLOCK_LOG` base bytes: whether it is indexed.
    touched: Vec<u64>,
    /// The blocks around the last two blocks asked for are indexed.
    last: [usize; 2],
    dense: usize,
    far: usize,
}

/// The shared index stride and the edges of target copies indexed for text at the levels
/// with `text_touch`. Level 3, 1 thread, vs the dense shared index of the changed region
/// and all of target copies indexed (size, encode speed): fresh3 source -1.7% 0.9x, documents
/// +0.2% 1.0x, data -3.2% 1.3x; mdn sample +0.2% 1.0x, hopairs +0.1% 1.7x, db pairs -0.5%
/// 1.3x, swagger -1.8% 1.2x, curl -1.0% 1.0x, wiktionary -0.6% 1.1x. Binary data lost
/// (fb +0.2%, 0.9x).
const TEXT_FAR_STRIDE: usize = 8;

/// At the fast levels the far index holds at most this many positions per byte of the region
/// around the edits (once its stride is coarser than the level's).
const FAR_PER_REGION: usize = 1;
const TEXT_TARGET_EDGE: usize = 256;

/// Bases from this size on get a sparse shared index and dense parser-own ones, at the
/// levels that ask for that.
const TOUCH_MIN: usize = 1 << 14;

/// Binary data gets the parser-own indexes only where the base between the edits is this
/// many times larger than the new data.
const BINARY_TOUCH_RATIO: usize = 2;

/// Binary bases from this size on get the parser-own indexes anyway: the serial build of a
/// dense shared index took longer than the parsers' own (fresh3 binaries 3 threads: -1.7%,
/// 1.04x faster; 10 MB executables were 5% slower).
const BINARY_TOUCH_MIN: usize = 16 << 20;

/// Blocks of the base a parser indexes densely, and how many on each side of the one
/// around the position that needs it.
const NEAR_BLOCK_LOG: u32 = 9;
const NEAR_SIDE: usize = 1;

/// Positions of one block a parser indexes at once (all of them at the dense stride of 4).
const NEAR_BATCH: usize = 1 << (NEAR_BLOCK_LOG - 2);

/// A parser's dense index holds at most `1 << NEAR_SPAN_LOG` positions' worth of buckets,
/// and no more than `NEAR_SPAN_CHANGED` times the changed bytes would fill.
const NEAR_SPAN_LOG: u32 = 17;
const NEAR_SPAN_CHANGED: usize = 2;
const NEAR_SPAN_MIN: usize = 1 << 12;

impl Near {
    /// An empty index for a parser over `changed` new bytes, with the shared index holding
    /// every `far`th position and this one every `dense`th of the others.
    fn new(base: &[u8], dense: usize, far: usize, changed: usize, tags: bool) -> Self {
        let span = (base.len() / dense)
            .min(1 << NEAR_SPAN_LOG)
            .min((changed * NEAR_SPAN_CHANGED / dense).max(NEAR_SPAN_MIN));
        Self {
            index: Index::with_tags(span, 4, base.len(), tags, MAX_SLOTS_LOG2),
            touched: vec![0; (base.len() >> NEAR_BLOCK_LOG) / 64 + 1],
            last: [usize::MAX; 2],
            dense,
            far,
        }
    }

    /// Indexes the blocks around base position `p` not indexed yet.
    #[inline]
    fn touch(&mut self, base: &[u8], p: usize) {
        let b = p >> NEAR_BLOCK_LOG;
        if self.last.contains(&b) {
            return;
        }
        self.last = [b, self.last[0]];
        self.touch_blocks(base, b);
    }

    #[inline(never)]
    fn touch_blocks(&mut self, base: &[u8], b: usize) {
        for block in b.saturating_sub(NEAR_SIDE)..=b + NEAR_SIDE {
            let start = block << NEAR_BLOCK_LOG;
            let (word, bit) = (block / 64, 1u64 << (block % 64));
            if start >= base.len() || self.touched[word] & bit != 0 {
                continue;
            }
            self.touched[word] |= bit;
            let end = (start + (1 << NEAR_BLOCK_LOG)).min(base.len());
            if self.index.insert_spaced(base, (start, end), self.dense, self.far)
                || self.index.insert_direct(base, (start, end), self.dense, self.far)
            {
                continue;
            }
            // `insert_block` takes at most `NEAR_BATCH` positions at a time.
            let step = NEAR_BATCH * self.dense;
            for from in (start..end).step_by(step) {
                let range = (from, (from + step).min(end));
                self.index.insert_block(base, range, self.dense, self.far);
            }
        }
    }
}

impl Parser<'_> {
    /// The literal context of position `i`: the bytes before, the x86 field slot and the
    /// byte three before ([`crate::codec::Model::encode_literal`]).
    fn literal_context(model: &Model, new: &[u8], i: usize) -> (u16, u8, u64) {
        (
            crate::codec::lit_pair(new, i),
            model.literal_slot(new, i),
            crate::codec::older_bytes(new, i),
        )
    }

    fn push_cand(cands: &mut Vec<Cand>, src: Src, len: usize, back: usize) {
        if let Some(c) = cands.iter_mut().find(|c| c.src == src && c.back == back) {
            c.len = c.len.max(len);
        } else {
            cands.push(Cand { src, len, back });
        }
    }

    /// Adds the target copy from `p` of `len` bytes at `i`, extended back (`target_back`)
    /// within the block that starts at `floor`. Returns how far back.
    #[inline]
    fn push_target(&self, cands: &mut Vec<Cand>, i: usize, p: usize, floor: usize, len: usize) -> usize {
        let back = if self.cfg.target_back {
            let k = (i - floor).min(p);
            common_suffix(&self.new[p - k..p], &self.new[i - k..i])
        } else {
            0
        };
        Self::push_cand(cands, Src::Target(i - p), len + back, back);
        back
    }

    /// Candidates the state names without a search: the repeats, the diagonal and the last
    /// four target distances.
    fn repeat_candidates(&self, st: &State, i: usize, rest: &[u8], cands: &mut Vec<Cand>) {
        for k in 0..REPS {
            let p = st.reps[k];
            if st.reps[..k].contains(&p) || p >= self.base.len() {
                continue;
            }
            let len = match_len(&self.base[p..], rest);
            if len > 0 {
                cands.push(Cand {
                    src: Src::Rep(k),
                    len,
                    back: 0,
                });
            }
        }
        if let Some(p) = st.diagonal()
            && p < self.base.len()
            && !st.reps.contains(&p)
        {
            let len = match_len(&self.base[p..], rest);
            if len > 0 {
                cands.push(Cand {
                    src: Src::Rep(DIAGONAL),
                    len,
                    back: 0,
                });
            }
        }
        // Only the adaptive layout names older target distances cheaply.
        let older = if self.cfg.fast_prices() || !self.cfg.older_targets {
            0
        } else {
            OLDER_TARGETS
        };
        for dist in
            core::iter::once(st.target_dist()).chain(st.older_targets().into_iter().take(older))
        {
            if dist != 0 && dist <= i {
                let len = match_len(&self.new[i - dist..], rest);
                if len >= st.min_len(Src::Target(dist)) {
                    Self::push_cand(cands, Src::Target(dist), len, 0);
                }
            }
        }
    }

    /// Collects copy candidates at `i`, longest per source. Base matches the block found
    /// before, further along the same run, are left out: extended back as far as they match,
    /// they start at the same node with the same source and end at the same place, so their
    /// relaxations were all made already. Returns whether any candidate was found, left out
    /// or not.
    #[inline(never)]
    #[allow(clippy::too_many_lines)] // lookups inline: in helpers, level 3 took 0.3% longer
    fn candidates(
        &self,
        st: &State,
        i: usize,
        floor: usize,
        search: bool,
        cands: &mut Vec<Cand>,
        runs: &mut [Runs; 2],
    ) -> bool {
        cands.clear();
        let [runs, target_runs] = runs;
        // The longest left-out candidate, counting the bytes taken back.
        let known = core::cell::Cell::new(0);
        let rest = &self.new[i..(i + self.cfg.nice).min(self.new.len())];
        self.repeat_candidates(st, i, rest, cands);
        let mut base_cand = |p: usize, cands: &mut Vec<Cand>| {
            if p >= self.base.len() || st.reps.contains(&p) {
                return;
            }
            // Fewer matching bytes make no candidate, and no run in which `i` lies this far
            // from the end (a run's bytes all match): on executables, half the lookups.
            if let (Some(a), Some(b)) = (self.base.get(p..p + MIN_BASE_COPY), rest.get(..MIN_BASE_COPY))
                && a != b
            {
                return;
            }
            if let Some((from, end)) = runs.get(floor, p, i) {
                if end - i >= MIN_BASE_COPY {
                    known.set(known.get().max(end - from));
                }
                return;
            }
            let len = match_len(&self.base[p..], rest);
            if len >= MIN_BASE_COPY {
                let k = (i - floor).min(p);
                let back = common_suffix(&self.base[p - k..p], &self.new[i - k..i]);
                runs.put(floor, p, i, back, len);
                Self::push_cand(cands, Src::Base(p - back), len + back, back);
            }
        };
        // Not the diagonal that aligns the two ends: on tuning text, fonts, images and
        // executables it made no difference in total, but the delta of a large file swung by
        // up to 4% with a byte appended (a container body's tail), since it moves that diagonal.
        if let Some(p) = st.repeat_delta() {
            base_cand(p, cands);
        }
        // A long repeat or diagonal match is rarely beaten by anything the indexes find.
        if !search || known.get() >= self.rep_enough || cands.iter().any(|c| c.len >= self.rep_enough) {
            return known.get() > 0 || !cands.is_empty();
        }
        if let Some(sa) = self.sa {
            let mut found = core::mem::take(&mut *self.sa_buf.borrow_mut());
            found.clear();
            let min_len = if self.cfg.suffix_array { MIN_TARGET_COPY } else { TEXT_SA_MIN };
            // Longer lengths than these are not used: base candidates are compared again, target
            // ones cut at `rest`.
            let cap = rest.len().max(min_len).max(MIN_BASE_COPY);
            sa.matches(
                (self.base, self.new),
                i + self.offset,
                self.offset,
                (min_len, cap),
                self.cfg.sa_side,
                self.cfg.sa_steps,
                &mut found,
            );
            for &(p, len) in &found {
                if p < self.base.len() {
                    if len.min(self.base.len() - p) >= MIN_BASE_COPY {
                        base_cand(p, cands);
                    }
                } else {
                    let p = p - self.base.len() - self.offset;
                    Self::push_cand(cands, Src::Target(i - p), len.min(rest.len()), 0);
                }
            }
            *self.sa_buf.borrow_mut() = found;
        }
        if rest.len() >= BASE_HASH_LEN {
            // Text's indexes keep no tags and are looked up without their masking.
            if self.base_index.tagged() {
                for p in self.base_index.bucket_tagged(self.new, i) {
                    base_cand(p, cands);
                }
                if let Some(near) = &self.near {
                    for p in near.index.bucket_tagged(self.new, i) {
                        base_cand(p, cands);
                    }
                }
            } else {
                let word = read_u64(self.new, i);
                for p in self.base_index.untagged_bucket_of(word) {
                    base_cand(p, cands);
                }
                if let Some(near) = &self.near {
                    for p in near.index.untagged_bucket_of(word) {
                        base_cand(p, cands);
                    }
                }
            }
        }
        if let Some(long) = self.long_index
            && rest.len() >= LONG_HASH_LEN
        {
            for p in long.bucket_tagged(self.new, i) {
                base_cand(p, cands);
            }
        }
        if rest.len() > MIN_TARGET_COPY {
            for p in self.target_index.bucket(self.new, i) {
                if p >= i {
                    continue;
                }
                // Extended back, a target match is a run as base ones are (`target_runs`
                // keys the distance as `p - i`): in heavily and lightly changed text alike,
                // half of the target-index lookups found a run of this block again.
                if self.cfg.target_back
                    && let Some((from, end)) = target_runs.get(floor, p, i)
                {
                    debug_assert_eq!(i + match_len(&self.new[p..], rest), end, "target run at {i}");
                    if end - i >= MIN_TARGET_COPY {
                        known.set(known.get().max(end - from));
                    }
                    continue;
                }
                let len = match_len(&self.new[p..], rest);
                if len >= MIN_TARGET_COPY {
                    let back = self.push_target(cands, i, p, floor, len);
                    if self.cfg.target_back {
                        target_runs.put(floor, p, i, back, len);
                    }
                }
            }
        }
        if let Some(t) = self.long_target.as_ref()
            && rest.len() >= LONG_TARGET_LEN
        {
            for p in t.bucket(self.new, i) {
                if p >= i {
                    continue;
                }
                let len = match_len(&self.new[p..], rest);
                if len >= MIN_TARGET_COPY {
                    Self::push_cand(cands, Src::Target(i - p), len, 0);
                }
            }
        }
        known.get() > 0 || !cands.is_empty()
    }

    /// How much further a copy that already matched `done` bytes up to `at` keeps matching.
    fn extend(&self, st: &State, src: Src, at: usize, done: usize) -> usize {
        let rest = &self.new[at..];
        if let Src::Target(dist) = src {
            match_len(&self.new[at - dist..], rest)
        } else {
            let offset = st.base_offset(src).unwrap_or(usize::MAX) + done;
            let Some(b) = self.base.get(offset..) else {
                return 0;
            };
            // On the diagonal of the common suffix, everything from its start matches: only
            // the bytes before it need comparing (a small edit in a large file).
            let start = self.offset + at;
            let suffix_from = self.full_len - self.suffix;
            if self.suffix > 0
                && offset.wrapping_sub(start) == (self.base.len()).wrapping_sub(self.full_len)
            {
                let before = suffix_from.saturating_sub(start).min(rest.len());
                let len = match_len(b, &rest[..before]);
                if len == before {
                    return rest.len().min(b.len());
                }
                return len;
            }
            // Likewise on the diagonal of the common prefix, up to its end.
            if offset == start && start < self.prefix {
                let known = (self.prefix - start).min(rest.len()).min(b.len());
                return known + match_len(&b[known..], &rest[known..]);
            }
            match_len(b, rest)
        }
    }

    fn min_len(src: Src) -> usize {
        match src {
            Src::Rep(_) => 1,
            Src::Base(_) => MIN_BASE_COPY,
            Src::Target(_) => MIN_TARGET_COPY,
        }
    }

    /// Finds the cheapest parse from `start` up to a point every path passes through,
    /// then encodes it. Returns the position reached.
    #[allow(clippy::cast_possible_truncation, clippy::too_many_lines)]
    #[inline(never)]
    fn optimal_block(&mut self, start: usize) -> usize {
        let n = self.new.len();
        self.block_start = start;
        let limit = WINDOW.min(n - start);
        self.costs.clear();
        self.costs.push(0);
        self.links.clear();
        self.links.push(UNLINKED);
        self.states.clear();
        let mut cands = core::mem::take(&mut self.cands);
        let mut runs = core::mem::take(&mut self.runs);
        let mut furthest = 0;
        let mut end = limit;
        let mut j = 0;
        let mut good: Option<(usize, Cand, i64)> = None;
        while j < limit {
            if j > 0 && j == furthest {
                end = j;
                break;
            }
            if let Some((at, c, _)) = good
                && j >= at + GOOD_AHEAD
            {
                self.cands = cands;
                self.runs = runs;
                return self.take(start, at, c);
            }
            let i = start + j;
            self.prefetch(i);
            #[cfg(feature = "research")]
            stats::add(20, 1 << crate::rc::PRICE_FRAC);
            if self.costs[j] == INF {
                self.states.push(self.st);
            } else {
                self.target_index.insert(self.new, i);
                if let Some(t) = self.long_target.as_mut() {
                    t.insert(self.new, i);
                }
                self.push_state(j);
                self.relax_literal(j, i);
                furthest = furthest.max(j + 1);
                self.touch_near(j, i);
                if let Some(len) = self
                    .field_run(j, i)
                    .or_else(|| if self.approx_min > 0 { self.approx_run(j, i) } else { None })
                {
                    self.cands = cands;
                    self.runs = runs;
                    return self.take_approximate(start, j, len);
                }
                let search = self.misses < self.cfg.skip_after
                    || i.is_multiple_of(skip_step(self.misses - self.cfg.skip_after, self.cfg.skip_max));
                if self.candidates(&self.states[j], i, start, search, &mut cands, &mut runs) {
                    self.misses = 0;
                } else {
                    self.misses += 1;
                }
                cands.retain(|c| c.back == 0 || self.costs[j - c.back] != INF);
                if let Some(c) = cands
                    .iter()
                    .filter(|c| c.len - c.back >= self.cfg.nice)
                    .max_by_key(|c| {
                        // Matches are cut at `nice`, so this mostly picks the cheapest source;
                        // taking the last of equals sent the cursor to arbitrary far copies.
                        let st = &self.states[j - c.back];
                        i64::try_from(c.len - c.back).unwrap_or(i64::MAX)
                            - Self::source_bits(st, st.canonical(c.src))
                    })
                {
                    let c = *c;
                    let st = self.states[j - c.back];
                    let src = st.canonical(c.src);
                    self.cands = cands;
                    self.runs = runs;
                    if c.back == 0
                        && let Some((skip, len)) = self.diagonal_detour(&st, i, c.len, src)
                    {
                        self.path_to(j);
                        self.path.extend(core::iter::repeat_n((None, 1), skip));
                        self.path.push((Some(Src::Rep(DIAGONAL)), len));
                        self.emit_path(start);
                        return i + skip + len;
                    }
                    return self.take(start, j, c);
                }
                #[cfg(feature = "research")]
                stats::add(
                    21,
                    u32::try_from(cands.len()).unwrap_or(0) << crate::rc::PRICE_FRAC,
                );
                // After a dictionary word the state's run is open, so there is no copy to continue.
                let reach = if self.cfg.fast_prices() && self.links[j].src.is_some() {
                    self.relax_after_copy(&mut cands, j, limit)
                } else {
                    self.relax_copies(&cands, j, limit)
                };
                furthest = furthest.max(reach).max(self.relax_words(j, i, limit));
                self.note_good(j, &cands, &mut good);
            }
            j += 1;
        }
        self.cands = cands;
        self.runs = runs;
        self.path_to(end);
        self.emit_path(start);
        start + end
    }

    /// Has the parser's own index cover the base around node `j`'s diagonal, and around
    /// where `i` would be in the base if the edits so far kept the sizes in proportion.
    #[inline]
    fn touch_near(&mut self, j: usize, i: usize) {
        if let Some(near) = self.near.as_mut() {
            near.touch(self.base, self.states[j].diagonal_start());
            if let Some(p) = (i + self.offset + self.base.len()).checked_sub(self.full_len) {
                near.touch(self.base, p);
            }
        }
    }

    /// Keeps in `good` the candidate of at least `self.good` bytes among `cands`, found at
    /// node `j`, and the ones before, that reaches furthest for its source's cost.
    fn note_good(&self, j: usize, cands: &[Cand], good: &mut Option<(usize, Cand, i64)>) {
        if self.good == 0 {
            return;
        }
        for c in cands.iter().filter(|c| c.len - c.back >= self.good) {
            let st = &self.states[j - c.back];
            #[allow(clippy::cast_possible_wrap)]
            let score = (j - c.back + c.len) as i64 - Self::source_bits(st, st.canonical(c.src));
            if good.is_none_or(|(_, _, s)| score > s) {
                *good = Some((j, *c, score));
            }
        }
    }

    /// Ends the block that began at `start` with an approximate copy of `len` bytes along
    /// the diagonal of node `j`. Returns the position reached.
    fn take_approximate(&mut self, start: usize, j: usize, len: usize) -> usize {
        self.path_to(j);
        let st = self.states[j];
        let src = st.canonical(Src::Base(st.diagonal_start()));
        self.path.push((Some(src), len));
        self.inexact = true;
        self.emit_path(start);
        start + j + len
    }

    /// Ends the block that began at `start` with the copy `c` found at node `at`, extended
    /// as far as it matches. Returns the position reached.
    fn take(&mut self, start: usize, at: usize, c: Cand) -> usize {
        self.path_to(at - c.back);
        let st = self.states[at - c.back];
        let src = st.canonical(c.src);
        let from = start + at - c.back;
        let len = c.len + self.extend(&st, src, from + c.len, c.len);
        self.path.push((Some(src), len));
        self.emit_path(start);
        from + len
    }

    /// The length of the approximate copy along the diagonal of node `j`'s state from `i`,
    /// if it is at least `approx_min` long and not exact: the extension that maximizes
    /// `APPROXIMATE_RUN_SHARE`% matching bytes, cut before an exact stretch of
    /// `APPROXIMATE_RUN_EXACT` bytes (those the parse codes better as copies).
    fn approx_run(&mut self, j: usize, i: usize) -> Option<usize> {
        const PROBE: usize = 16;
        let st = &self.states[j];
        if (st.kind() == 0 || st.kind() == 5) && st.run() == 0 {
            return None;
        }
        let q = st.diagonal_start();
        let diagonal = q.wrapping_sub(i);
        if self.approx_checked.0 == diagonal && i < self.approx_checked.1 {
            return None;
        }
        let (new, base) = (self.new.get(i..)?, self.base.get(q..)?);
        let limit = new.len().min(base.len());
        if limit < self.approx_min {
            return None;
        }
        let same = new[..PROBE]
            .iter()
            .zip(&base[..PROBE])
            .filter(|(a, b)| a == b)
            .count();
        if same * 100 < PROBE * APPROXIMATE_RUN_SHARE {
            return None;
        }
        // Score: 100 per matching byte minus `APPROXIMATE_RUN_SHARE` per byte.
        #[allow(clippy::cast_possible_wrap)]
        let share = APPROXIMATE_RUN_SHARE as i64;
        let (mut score, mut best, mut best_len, mut k) = (0i64, 0i64, 0usize, 0usize);
        while k < limit {
            let run = match_len(&new[k..limit], &base[k..limit]);
            if run >= APPROXIMATE_RUN_EXACT && k > 0 {
                break;
            }
            #[allow(clippy::cast_possible_wrap)]
            {
                score += (100 - share) * run as i64;
            }
            k += run;
            if score > best {
                best = score;
                best_len = k;
            }
            if k >= limit {
                break;
            }
            score -= share;
            k += 1;
            if score < best - 100 * 64 {
                break;
            }
        }
        if best_len < self.approx_min || best_len == match_len(&new[..best_len], &base[..best_len])
        {
            self.approx_checked = (diagonal, i + k.max(1));
            return None;
        }
        Some(best_len)
    }

    /// In x86-64 code, the length of the run along the diagonal of node `j`'s state from `i`
    /// in which every differing byte lies in a reference field of the base or, in PE images,
    /// in an absolute pointer into the image or a 32-bit offset within its size (each kind all
    /// by the same step in a run), if at least
    /// `field_min` long and not exact: moved code whose references changed, one approximate
    /// copy whose fields the approximate coding mostly predicts.
    fn field_run(&mut self, j: usize, i: usize) -> Option<usize> {
        if self.field_min == 0 {
            return None;
        }
        let st = &self.states[j];
        if (st.kind() == 0 || st.kind() == 5) && st.run() == 0 {
            return None;
        }
        let q = st.diagonal_start();
        let diagonal = q.wrapping_sub(i);
        if self.approx_checked.0 == diagonal && i < self.approx_checked.1 {
            return None;
        }
        let (new, base) = (self.new.get(i..)?, self.base.get(q..)?);
        let limit = new.len().min(base.len());
        let (mut k, mut changed) = (0, 0);
        let pointer = |data: &[u8], at: usize| {
            data.get(at..at + 8)
                .map(|w| u64::from_le_bytes(w.try_into().unwrap_or([0; 8])))
                .filter(|v| (self.image.0..self.image.1).contains(v))
        };
        // All the pointers of a run moved alike (a table whose targets moved together).
        let mut moved = None;
        // Likewise 32-bit offsets into the image (RVAs, switch tables' relative entries).
        let offset = |data: &[u8], at: usize| {
            data.get(at..at + 4)
                .map(|w| i64::from(i32::from_le_bytes(w.try_into().unwrap_or([0; 4]))))
                .filter(|v| v.unsigned_abs() < self.image.1 - self.image.0)
        };
        let rva_runs = crate::tune::get("RVARUN", 1) == 1;
        let mut moved32 = None;
        while k < limit {
            k += match_len(&new[k..limit], &base[k..limit]);
            if k == limit {
                break;
            }
            if let Some(end) = crate::approx::field_end(self.base, (self.code, self.targets), q + k) {
                changed += 1;
                k = (end - q).min(limit);
                continue;
            }
            // An absolute pointer into the image (PE), changed with what it points to.
            let slot = (q + k) & !7;
            let step = (self.image.1 > 0 && slot >= q && slot + 8 - q <= limit)
                .then(|| Some(pointer(new, slot - q)?.wrapping_sub(pointer(self.base, slot)?)))
                .flatten();
            if let Some(step) = step
                && moved.is_none_or(|m| m == step)
            {
                moved = Some(step);
                changed += 1;
                k = slot + 8 - q;
                continue;
            }
            let slot = (q + k) & !3;
            let step = (rva_runs && self.image.1 > 0 && slot >= q && slot + 4 - q <= limit)
                .then(|| Some(offset(new, slot - q)? - offset(self.base, slot)?))
                .flatten();
            if let Some(step) = step
                && step != 0
                && moved32.is_none_or(|m| m == step)
            {
                moved32 = Some(step);
                changed += 1;
                k = slot + 4 - q;
                continue;
            }
            break;
        }
        if k < self.field_min || changed == 0 {
            self.approx_checked = (diagonal, i + k.max(1));
            return None;
        }
        Some(k)
    }

    /// Where position `i` is in a block the optimal parse cannot improve on literals, that block's
    /// end (hist rounds 47 and 54; research `NDT_STRETCH=0` turns it off): a block whose order-0
    /// entropy is that of random bytes ([`random_block_bits`]: its literals cannot be coded
    /// smaller, so the parse could only add copies) and in which no sampled position (every
    /// [`UNMATCHED_LEN`]th) starts an [`UNMATCHED_LEN`]-byte match in the base or in the new data
    /// before it (the target index: an archive member stored twice, a resource duplicated). By
    /// chance such a match is about one in 2^64 per position, so a hit is structure. With none, a
    /// match the samples miss is shorter than `2 * UNMATCHED_LEN - 1` = 15 bytes (a longer one
    /// covers a sample and the 8 bytes after it). Among random literals such a copy saves at most
    /// its length less its own entry and the break in the literal run (4-6 bytes for a far offset):
    /// under 10 bytes, and a random-looking block holds one only by structure that a longer match
    /// at a sample would show. Each block is judged once, when the parse first reaches it.
    fn dead_end(&mut self, i: usize) -> Option<usize> {
        let (step, size) = (self.dead.0, self.dead.1);
        if step == 0 {
            return None;
        }
        let b = i / size;
        if self.dead.2.len() <= b {
            self.dead.2.resize(b + 1, 0);
        }
        if self.dead.2[b] == 0 {
            let from = b * size;
            let block = self.new.get(from..from + size);
            let last = self.new.len().saturating_sub(UNMATCHED_LEN + step);
            let (new, base, index, targets) = (self.new, self.base, self.base_index, &self.target_index);
            let sample = crate::tune::get("STRETCHSTEP", UNMATCHED_LEN).max(1);
            // At levels 4 and 5 ([`Shared::stretch_high`]; research `NDT_STRETCHALL`), also the
            // indexes their parse searches, where the short buckets dropped what they hold: the
            // long base index at every position of the block (it holds every `long_stride`th base
            // position, so the parse finds a copy only where it reaches that alignment), the long
            // target index and the suffix array at the samples.
            let all = self.dead.3;
            let (long, long_target, sa, offset, cfg) = (self.long_index, self.long_target.as_ref(), self.sa, self.offset, self.cfg);
            let mut found = Vec::new();
            let mut matched = || {
                (from..(from + size).min(last)).step_by(sample).any(|i| {
                    let want = &new[i..i + UNMATCHED_LEN];
                    (0..step).any(|j| index.bucket(new, i + j).any(|p| p >= j && match_len(&base[p - j..], want) == UNMATCHED_LEN))
                        || targets.bucket(new, i).any(|q| q < i && match_len(&new[q..], want) == UNMATCHED_LEN)
                        || all
                            && (long.is_some_and(|l| {
                                (i..i + sample).filter(|&k| k + LONG_HASH_LEN <= new.len()).any(|k| {
                                    l.bucket_tagged(new, k).any(|p| match_len(&base[p..], &new[k..]) >= UNMATCHED_LEN)
                                })
                            }) || long_target.is_some_and(|t| {
                                i + LONG_TARGET_LEN <= new.len() && t.bucket(new, i).any(|q| q < i && match_len(&new[q..], want) == UNMATCHED_LEN)
                            }) || sa.is_some_and(|sa| {
                                found.clear();
                                sa.matches((base, new), i + offset, offset, (UNMATCHED_LEN, UNMATCHED_LEN), cfg.sa_side, cfg.sa_steps, &mut found);
                                found.iter().any(|&(p, len)| {
                                    len >= UNMATCHED_LEN && (p < base.len() || (p - base.len()).checked_sub(offset).is_some_and(|q| q < i))
                                })
                            }))
                })
            };
            let dead = block.is_some_and(|block| order0_bits(block) >= random_block_bits(size)) && !matched();
            self.dead.2[b] = if dead { 1 } else { 2 };
        }
        (self.dead.2[b] == 1).then(|| ((b + 1) * size).min(self.new.len()))
    }

    /// Codes `new[i..end]` as literals without a search, still indexed for the data after it.
    fn literals_through(&mut self, i: usize, end: usize) {
        for p in i..end {
            self.target_index.insert(self.new, p);
            if let Some(t) = self.long_target.as_mut() {
                t.insert(self.new, p);
            }
            self.code_literal(p);
            self.record_literal();
        }
    }

    /// Notes one literal in the operation record, merging runs.
    fn record_literal(&mut self) {
        match self.ops.last_mut() {
            Some((None, run)) => *run += 1,
            _ => self.ops.push((None, 1)),
        }
    }

    /// Starts loading the index buckets the candidate search will read `PREFETCH_AHEAD`
    /// positions after `i`: on large inputs the parse waited for them.
    #[inline]
    fn prefetch(&self, i: usize) {
        let at = i + PREFETCH_AHEAD;
        if at + LONG_HASH_LEN <= self.new.len() {
            self.base_index.prefetch(self.new, at);
            self.target_index.prefetch(self.new, at);
            if let Some(long) = self.long_index {
                long.prefetch(self.new, at);
            }
            if let Some(t) = self.long_target.as_ref() {
                t.prefetch(self.new, at);
            }
            if let Some(sa) = self.sa {
                sa.prefetch(at + self.offset);
            }
        }
    }

    /// The coder state at node `j`, derived from its best predecessor.
    ///
    /// The state is updated where it is stored and read from there: copying it right after
    /// the update made the copy wait for the update's narrow stores.
    fn push_state(&mut self, j: usize) {
        if j == 0 {
            self.states.push(self.st);
            return;
        }
        let link = self.links[j];
        self.states.push(self.states[link.from as usize]);
        if let Some(st) = self.states.last_mut() {
            match link.src {
                Some(src) => st.apply(src, link.len as usize),
                None => st.push_literal(),
            }
        }
    }

    #[allow(clippy::cast_possible_truncation)]
    fn relax_literal(&mut self, j: usize, i: usize) {
        if self.costs.len() < j + 2 {
            self.costs.push(INF);
            self.links.push(UNLINKED);
        }
        // No price is negative: a node already reached as cheaply needs no pricing.
        if self.costs[j] >= self.costs[j + 1] {
            return;
        }
        let price = if let Some(c) = self.coder.as_deref_mut() {
            let st = &self.states[j];
            let ctx = Self::literal_context(&c.model, self.new, i);
            c.model.prepare_literal(ctx);
            let matched = st.match_byte(self.base, &self.new[..i]);
            c.model.literal_price(st, ctx, self.new[i], matched)
        } else {
            let ctx = crate::codec::lit_context(self.new, i);
            if self.dict {
                crate::fast::prices().word_literal(ctx, self.new[i])
            } else {
                crate::fast::prices().literal(ctx, self.new[i])
            }
        };
        let cost = self.costs[j] + price;
        if cost < self.costs[j + 1] {
            self.costs[j + 1] = cost;
            self.links[j + 1] = Link {
                from: j as u32,
                len: 1,
                src: None,
            };
        }
    }

    /// Which of the candidates `cands` at node `j` continues the copy that reached it, where
    /// relaxing it cannot lower any cost: under the static prices that copy's own offer of
    /// each length up to `all_lengths` costs less than reaching `j` and going on from there
    /// ([`crate::fast::CONTINUED_MAX`]), and its match ended where the continuation's ends (a
    /// match cut at `nice` is taken at once). About a fifth of the candidates of statically
    /// priced text parses (tuning text, light and heavy edits).
    fn continuation(&self, j: usize, cands: &[Cand], limit: usize) -> Option<usize> {
        let link = self.links[j];
        let src = self.states[j].continuation()?;
        let room = self.cfg.all_lengths.min(crate::fast::CONTINUED_MAX).saturating_sub(link.len as usize);
        let k = cands
            .iter()
            .position(|c| c.back == 0 && c.src == src && c.len.min(limit - j) <= room)?;
        #[cfg(debug_assertions)]
        {
            let p = crate::fast::prices();
            let head = self.costs[j] + self.op_cost + p.head(&self.states[j], src);
            for l in 1..=cands[k].len.min(limit - j) {
                let price = crate::fast::Prices::length_in(p.lengths_for(src), l);
                debug_assert!(head + price >= self.costs[j + l], "continuation at {j} would pay");
            }
        }
        Some(k)
    }

    /// [`Parser::relax_copies`] at a node a copy reached, in a parse priced with the static
    /// tables: without the candidate that continues the copy ([`Parser::continuation`]), which
    /// stays in place in `cands`.
    #[inline(never)]
    fn relax_after_copy(&mut self, cands: &mut Vec<Cand>, j: usize, limit: usize) -> usize {
        let Some(k) = self.continuation(j, cands, limit) else {
            return self.relax_copies(cands, j, limit);
        };
        let c = cands.remove(k);
        let reach = self.relax_copies(cands, j, limit);
        cands.insert(k, c);
        reach
    }

    /// Offers every useful length of the copy candidates `cands`, found at node `j`, to the
    /// nodes they reach. Returns the furthest node reached.
    #[allow(clippy::cast_possible_truncation)]
    fn relax_copies(&mut self, cands: &[Cand], j: usize, limit: usize) -> usize {
        let mut furthest = 0;
        let mut model = self.coder.as_deref_mut().map(|c| &mut c.model);
        let fast = model.is_none().then(crate::fast::prices);
        let all = self.cfg.all_lengths;
        // Most candidates start at node `j`: the prices they share are found once.
        let mut kinds: Option<(usize, crate::codec::KindPrices)> = None;
        for &c in cands {
            let from = j - c.back;
            let len = c.len.min(limit - from);
            let origin_st = &self.states[from];
            let lo = origin_st.min_len(c.src);
            if len < lo {
                furthest = furthest.max(from);
                continue;
            }
            furthest = furthest.max(from + len);
            if self.costs.len() < from + len + 1 {
                self.costs.resize(from + len + 1, INF);
                self.links.resize(from + len + 1, UNLINKED);
            }
            let src = origin_st.canonical(c.src);
            let (first, last) = (lo.max(c.back + 1), len.min(all));
            let link = Link {
                from: from as u32,
                len: 0,
                src: Some(src),
            };
            let costs = &mut self.costs[from..=from + len];
            let links = &mut self.links[from..=from + len];
            let head = costs[0] + self.op_cost;
            if let Some(p) = fast {
                let head = head + p.head(origin_st, src);
                let table = p.lengths_for(src);
                let rowed = last.min(LEN_ROW - 1);
                if first <= rowed {
                    let row = &fast_length_rows()[kind_index(src)][first..=rowed];
                    offer_row(costs, links, first, head, row, link);
                }
                for l in first.max(rowed + 1)..=last {
                    offer(
                        costs,
                        links,
                        l,
                        head + crate::fast::Prices::length_in(table, l),
                        link,
                    );
                }
                if len > last {
                    let price = crate::fast::Prices::length_in(table, len);
                    offer(costs, links, len, head + price, link);
                }
            } else if let Some(model) = model.as_deref_mut() {
                let at = self.block_start + from;
                let shared = match kinds {
                    Some((node, k)) if node == from => k,
                    _ => {
                        let k = model.kind_prices(origin_st, crate::codec::lit_pair(self.new, at));
                        kinds = Some((from, k));
                        k
                    }
                };
                let (coder, min) = Model::len_coder(origin_st, src);
                let rowed = last.min(min + LEN_ROW - 1);
                if first <= rowed {
                    model.len_prices(coder, rowed + 1 - min);
                }
                let model = &*model;
                let row = if first <= rowed { &model.len_prices_made(coder, rowed + 1 - min)[first - min..] } else { &[] };
                // Where the flags of the copy's kind alone, with each length's price, cost no
                // less than every node it reaches has, the source's own price changes nothing:
                // on executables about half the candidates (99% of the first repeat's).
                let lowers = |head: u32| {
                    lowers_row(costs, first, head, row)
                        || (first.max(rowed + 1)..=last).any(|l| head + model.coded_len_price(coder, l - min) < costs[l])
                        || (len > last && head + model.coded_len_price(coder, len - min) < costs[len])
                };
                if !lowers(head + shared.floor(src)) {
                    debug_assert!(
                        !lowers(head + model.src_price_after(&shared, origin_st, src, (self.base, &self.new[..at]))),
                        "copy floor above its price at {from}"
                    );
                    continue;
                }
                let head = head + model.src_price_after(&shared, origin_st, src, (self.base, &self.new[..at]));
                if first <= rowed {
                    offer_row(costs, links, first, head, row, link);
                }
                for l in first.max(rowed + 1)..=last {
                    let price = model.coded_len_price(coder, l - min);
                    offer(costs, links, l, head + price, link);
                }
                if len > last {
                    let price = model.coded_len_price(coder, len - min);
                    offer(costs, links, len, head + price, link);
                }
            }
        }
        furthest
    }

    /// Offers the dictionary words that start at node `j` (new position `i`), in each of
    /// their forms. Returns the furthest node reached.
    #[allow(clippy::cast_possible_truncation)]
    fn relax_words(&mut self, j: usize, i: usize, limit: usize) -> usize {
        if !self.dict {
            return 0;
        }
        let starts = crate::dict::starts_word(self.new, i)
            || self.cfg.word_parts && {
                let (before, byte) = (self.new[i - 1], self.new[i]);
                before == b'_'
                    || before.is_ascii_lowercase() && byte.is_ascii_uppercase()
                    || before.is_ascii_uppercase() && byte.is_ascii_uppercase()
                        && self.new.get(i + 1).is_some_and(u8::is_ascii_lowercase)
            };
        if !starts {
            return 0;
        }
        let mut found = core::mem::take(&mut self.words);
        found.clear();
        crate::dict::find(self.new, i, |rank, form, len| found.push((rank, form, len)));
        let mut furthest = 0;
        let ctx = crate::codec::lit_pair(self.new, i);
        let fast = self.cfg.fast_prices().then(|| crate::fast::word_prices(crate::codec::lit_context(self.new, i)));
        for &(rank, form, len) in &found {
            if j + len > limit {
                continue;
            }
            if self.costs.len() < j + len + 1 {
                self.costs.resize(j + len + 1, INF);
                self.links.resize(j + len + 1, UNLINKED);
            }
            let price = match (fast, self.coder.as_deref()) {
                (Some(p), _) => p.price(form, rank),
                (None, Some(c)) => self.op_cost + c.model.word_price(&self.states[j], ctx, rank, form),
                (None, None) => continue,
            };
            let link = Link { from: j as u32, len: 0, src: Some(crate::codec::word_src(rank, form)) };
            let cost = self.costs[j] + price;
            offer(&mut self.costs[j..], &mut self.links[j..], len, cost, link);
            furthest = furthest.max(j + len);
        }
        self.words = found;
        furthest
    }

    fn path_to(&mut self, end: usize) {
        self.path.clear();
        let mut j = end;
        while j > 0 {
            let link = self.links[j];
            self.path.push((link.src, link.len as usize));
            j = link.from as usize;
        }
        self.path.reverse();
    }

    #[inline(never)]
    fn emit_path(&mut self, start: usize) {
        let mut i = start;
        for k in 0..self.path.len() {
            let (src, len) = self.path[k];
            match src {
                None => {
                    #[cfg(feature = "research")]
                    stats::literal_byte(self.new[i]);
                    #[cfg(feature = "research")]
                    if let Some(c) = self.coder.as_deref_mut() {
                        let matched = self.st.match_byte(self.base, &self.new[..i]);
                        let ctx = Self::literal_context(&c.model, self.new, i);
                        let total = c.model.literal_price(&self.st, ctx, self.new[i], matched);
                        stats::add(0, total);
                        stats::add(2, c.model.literal_flag_price(&self.st));
                        stats::add(3, u32::from(matched.is_some()) << crate::rc::PRICE_FRAC);
                        stats::add(1, 1 << crate::rc::PRICE_FRAC);
                    }
                    #[cfg(feature = "research")]
                    if crate::sync::env("NDTRACE") {
                        eprintln!("{i} lit {:?}", self.new[i] as char);
                    }
                    self.code_literal(i);
                    self.record_literal();
                }
                Some(src) => {
                    debug_assert!(
                        (self.inexact && k + 1 == self.path.len())
                            || if let Src::Target(d) = src {
                                d >= crate::codec::WORD_MARK || self.new[i - d..i - d + len] == self.new[i..i + len]
                            } else {
                                let o = self.st.base_offset(src).unwrap_or(usize::MAX);
                                self.base.get(o..o.saturating_add(len))
                                    == Some(&self.new[i..i + len])
                            },
                        "bad copy at {i}: {src:?} len {len} reps {:?}",
                        self.st.reps
                    );
                    // Nothing after the last copy looks into the target indexes.
                    let edge = if i + len == self.new.len() {
                        0
                    } else if matches!(src, Src::Target(_)) {
                        self.cfg.target_edge
                    } else {
                        self.cfg.base_copy_edge
                    };
                    let head = i + 1..(i + 1).saturating_add(edge).min(i + len);
                    let tail = (i + 1)
                        .max((i + len).saturating_sub(edge))
                        .max(i + 1 + edge)..i + len;
                    for range in [(head.start, head.end), (tail.start, tail.end)] {
                        insert_path_range(&mut self.target_index, self.new, range);
                        if let Some(t) = self.long_target.as_mut() {
                            insert_path_range(t, self.new, range);
                        }
                    }
                    // A dictionary word's source is no distance (`WORD_MARK + rank * 16 + form`):
                    // its price is the word's, not a copy's, and stays out of the copy statistics.
                    #[cfg(feature = "research")]
                    if let Some(c) = self.coder.as_deref().filter(|_| crate::codec::word_ref(src).is_none()) {
                        let parts = c.model.copy_price_parts(&self.st, src, len, (self.base, &self.new[..i]));
                        let kind = match src {
                            Src::Rep(0) => 1,
                            Src::Rep(_) => 2,
                            Src::Base(_) => 3,
                            Src::Target(_) => 4,
                        };
                        stats::add(kind * 3 + 2, parts[0]);
                        stats::add(kind * 3 + 3, parts[1]);
                        stats::add(kind * 3 + 4, parts[2]);
                        stats::add(24 + kind, 1 << crate::rc::PRICE_FRAC);
                    }
                    #[cfg(feature = "research")]
                    if crate::sync::env("NDTRACE") {
                        eprintln!("{i} copy {src:?} len {len} reps {:?}", self.st.reps);
                    }
                    self.code_copy(i, src, len);
                    self.ops.push((Some(src), len));
                }
            }
            i += len;
        }
    }

    /// Codes the literal at `i` if the parse codes as it goes, else only moves the state on.
    fn code_literal(&mut self, i: usize) {
        if let Some(c) = self.coder.as_deref_mut() {
            let ctx = Self::literal_context(&c.model, self.new, i);
            let matched = self.st.match_byte(self.base, &self.new[..i]);
            c.model.encode_literal(&mut c.enc, &mut self.st, ctx, self.new[i], matched);
        } else {
            self.st.push_literal();
        }
    }

    /// Codes the copy of `len` bytes from `src` at `i` as [`Parser::code_literal`] does
    /// literals.
    fn code_copy(&mut self, i: usize, src: Src, len: usize) {
        if let Some(c) = self.coder.as_deref_mut() {
            let ctx = crate::codec::lit_pair(self.new, i);
            c.model.encode_copy(&mut c.enc, &mut self.st, (src, len), ctx, (self.base, &self.new[..i]));
        } else {
            self.st.apply(src, len);
        }
    }

    /// A cheaper way past a long copy from far away: a few literals, then the diagonal again,
    /// reaching at least as far. Changed fields (dates, checksums) in otherwise aligned data
    /// otherwise send the parse to some other place that happens to match, and back.
    fn diagonal_detour(
        &self,
        st: &State,
        i: usize,
        reach: usize,
        far: Src,
    ) -> Option<(usize, usize)> {
        if !matches!(far, Src::Base(_)) {
            return None;
        }
        // Leaving and coming back both cost about the far source's bits.
        let budget = 2 * Self::source_bits(st, far);
        (1..=DETOUR_LITERALS).find_map(|skip| {
            let at = i + skip;
            let len = self
                .base
                .get(st.diagonal_start() + skip..)
                .zip(self.new.get(at..))
                .map_or(0, |(b, n)| match_len(b, n));
            #[allow(clippy::cast_possible_wrap)]
            let cost = 8 * skip as i64 + Self::source_bits(st, Src::Rep(1));
            (skip + len >= reach && cost < budget).then_some((skip, len))
        })
    }

    /// Rough cost in bits of naming a copy source, for the greedy parser.
    fn source_bits(st: &State, src: Src) -> i64 {
        let log = |x: usize| i64::from(usize::BITS - x.leading_zeros());
        match src {
            Src::Rep(0) => 3,
            Src::Rep(_) => 7,
            Src::Base(offset) => 10 + log(offset.abs_diff(st.reps[0])),
            Src::Target(dist) => 9 + log(dist),
        }
    }

    /// [`Parser::best_greedy`] with this level's prices.
    fn best_greedy_priced(&self, i: usize, pending: usize, search: bool, anchor: Option<usize>, bar: i64, skipped: usize) -> Option<(i64, Cand)> {
        if self.cfg.raw_prices {
            self.best_greedy::<true>(i, pending, search, anchor, bar, skipped)
        } else {
            self.best_greedy::<false>(i, pending, search, anchor, bar, skipped)
        }
    }

    /// The best-scoring copy at `i` by the greedy parser's estimate if it scores at least
    /// `bar`, with the literals from `pending` on: score and candidate. For the lazy step,
    /// `skipped` positions before `i` were passed over: a copy extended back over them scores
    /// [`LAZY_MARGIN`] more for each it covers, the literal it saves. The indexes are looked
    /// into only with `search`, and not when a repeat already matches `REP_ENOUGH` bytes.
    ///
    /// Candidates below `bar` are dropped before they are extended back or scored in full:
    /// the pick is the same whenever it reaches `bar` (the last of the highest scores either
    /// way), and the caller asks only whether it does. The early drops are upper bounds of the
    /// score at both prices (raw: for matches under 1 KiB; `nice` is 64 at the greedy levels)
    /// without what covering skipped positions adds: a look-ahead candidate reaches the bar by
    /// its bytes first (counting that too extended many more back, +5% of level 1's encode on
    /// heavy text for a tenth of the gain).
    #[inline(never)]
    fn best_greedy<const RAW: bool>(
        &self,
        i: usize,
        pending: usize,
        search: bool,
        anchor: Option<usize>,
        bar: i64,
        skipped: usize,
    ) -> Option<(i64, Cand)> {
        let (base, new) = (self.base, self.new);
        let mut st = self.st;
        if i > pending {
            st.push_literals(i - pending);
        }
        let limit = self.cfg.nice.min(new.len() - i);
        let diagonal = st.diagonal();
        let mut pick = Pick::<RAW> {
            base,
            new,
            i,
            here: read_u64(new, i),
            limit,
            room: i - pending,
            st: &st,
            anchor,
            returns: self.returns,
            ease: if skipped > 0 { LAZY_MARGIN } else { 0 },
            skipped,
            score: bar,
            best: Cand {
                src: Src::Rep(0),
                len: 0,
                back: 0,
            },
            longest: 0,
        };
        for k in 0..REPS {
            let p = st.reps[k];
            if p < base.len() && !st.reps[..k].contains(&p) {
                let len = word_match(base, p, new, i, pick.here, limit);
                if len > 0 {
                    pick.offer(Src::Rep(k), len, 0);
                }
            }
        }
        if let Some(p) = diagonal
            && p < base.len()
            && !st.reps.contains(&p)
        {
            let len = word_match(base, p, new, i, pick.here, limit);
            if len > 0 {
                pick.offer(Src::Rep(DIAGONAL), len, 0);
            }
        }
        let dist = st.target_dist();
        if dist != 0 && dist <= i {
            pick.target_at(dist, st.min_len(Src::Target(dist)));
        }
        if let Some(p) = st.repeat_delta() {
            pick.base_at(p);
        }
        // The lazy search looks at the next position at once: its buckets start loading now.
        if search && i + 9 <= new.len() {
            self.base_index.prefetch(new, i + 1);
            self.target_index.prefetch(new, i + 1);
            if let Some(near) = &self.near {
                near.index.prefetch(new, i + 1);
            }
        }
        if search && pick.longest < REP_ENOUGH {
            if limit >= BASE_HASH_LEN {
                for p in self.base_index.untagged_bucket_of(pick.here) {
                    pick.base_candidate(p);
                }
                if let Some(near) = &self.near {
                    for p in near.index.untagged_bucket_of(pick.here) {
                        pick.base_candidate(p);
                    }
                }
            }
            if limit > MIN_TARGET_COPY {
                for p in self.target_index.untagged_bucket_of(pick.here) {
                    if p < i {
                        pick.target_candidate(p);
                    }
                }
            }
        }
        if let Some(p) = anchor
            && p < base.len()
            && !st.reps.contains(&p)
            && diagonal != Some(p)
        {
            let len = word_match(base, p, new, i, pick.here, limit);
            if len >= MIN_BASE_COPY {
                pick.offer(Src::Base(p), len, 0);
            }
        }
        (pick.best.len > 0).then_some((pick.score, pick.best))
    }

    /// Moves `anchor` (base position, output position) to the end of a long base copy `src` of
    /// `len` bytes at `from`; with raw prices, counts in [`Parser::returns`] where a short detour
    /// away from it (`away`) ends.
    fn follow_anchor(&mut self, anchor: &mut Option<(usize, usize)>, away: &mut bool, src: Src, from: usize, len: usize) {
        let Some(o) = self.st.base_offset(src) else {
            return;
        };
        if self.cfg.raw_prices
            && let Some((b, a)) = *anchor
        {
            let near = o.abs_diff(b + (from - a)) <= ANCHOR_NEAR;
            if *away && (near || len >= ANCHOR_LEN) {
                self.returns = (self.returns.0 + u32::from(near), self.returns.1 + 1);
            }
            *away = !near && len < ANCHOR_LEN;
        }
        if len >= ANCHOR_LEN {
            *anchor = Some((o + len, from + len));
        }
    }

    /// One pass, taking the best-looking match at each position: the fast levels. Each
    /// position is looked up in the target index before it is added to it.
    fn greedy(&mut self) {
        let n = self.new.len();
        // The least score of a copy worth taking. Raw prices are whole bytes: a copy is taken
        // where it saves at least one.
        let least = if self.cfg.raw_prices { 8 } else { 9 };
        let mut pending = self.begin;
        // Base position aligned with output position, through the last long base copy.
        let mut anchor: Option<(usize, usize)> = None;
        // Whether the last base copy was a short one away from the anchored alignment.
        let mut away = false;
        // Look-ahead results at positions after the current one, for when the parse moves on
        // to them without emitting anything.
        let mut ahead: [(usize, Option<(i64, Cand)>); 2] = [(usize::MAX, None); 2];
        // The positions up to which the target index is filled.
        let mut indexed = self.begin;
        let mut i = self.begin;
        // Literals in the operations so far, for giving up.
        let mut literals = 0;
        while i < n {
            if let Some(flag) = self.abandon
                && (self.ops.len() > ABANDON_OPS || literals + (i - pending) > ABANDON_LITERALS)
            {
                flag.store(true, core::sync::atomic::Ordering::Relaxed);
                break;
            }
            let search = self.misses < self.cfg.skip_after
                || i.is_multiple_of(skip_step(self.misses - self.cfg.skip_after, self.cfg.skip_max));
            let aligned = anchor.map(|(b, o)| b + (i - o));
            if search && let Some(near) = self.near.as_mut() {
                near.touch(self.base, self.st.diagonal_start() + (i - pending));
                if let Some(a) = aligned {
                    near.touch(self.base, a);
                }
            }
            // Looked-ahead results were found with a search, which is on again at once.
            // Each is asked for with the score that would change the parse: a looked-ahead
            // result is used again only where it reached its bar, and then it is the full pick.
            let at = |parser: &Self, ahead: &[(usize, Option<(i64, Cand)>)], j: usize, bar: i64| match ahead
                .iter()
                .find(|a| a.0 == j)
            {
                Some(&(_, found)) if search => found,
                _ => parser.best_greedy_priced(j, pending, search, aligned.map(|p| p + (j - i)), bar, j - i),
            };
            // A looked-ahead pick is kept scored as at its own position, where the parse may
            // move.
            #[allow(clippy::cast_possible_wrap)]
            let own = |found: Option<(i64, Cand)>, k: usize| found.map(|(s, c)| (s - LAZY_MARGIN * c.back.min(k) as i64, c));
            let found = at(self, &ahead, i, least);
            if indexed <= i {
                self.target_index.insert(self.new, i);
                indexed = i + 1;
            }
            let Some((score, c)) = found else {
                self.misses += 1;
                i += 1;
                continue;
            };
            if self.cfg.lazy && c.len < self.cfg.nice && i + 1 < n {
                let next = at(self, &ahead, i + 1, score + LAZY_MARGIN + 1);
                let kept = if search { i + 1 } else { usize::MAX };
                ahead = [(kept, own(next, 1)), (usize::MAX, None)];
                if next.is_some_and(|(next_score, _)| next_score > score + LAZY_MARGIN) {
                    self.misses = 0;
                    i += 1;
                    continue;
                }
                // And two positions ahead, as zstd's lazy2 does.
                if i + 2 < n {
                    if indexed <= i + 1 {
                        self.target_index.insert(self.new, i + 1);
                        indexed = i + 2;
                    }
                    let after = at(self, &ahead, i + 2, score + 2 * LAZY_MARGIN + 1);
                    if search {
                        ahead[1] = (i + 2, own(after, 2));
                    }
                    if after.is_some_and(|(s2, _)| s2 > score + 2 * LAZY_MARGIN) {
                        self.misses = 0;
                        i += 2;
                        continue;
                    }
                }
            }
            self.misses = 0;
            ahead = [(usize::MAX, None); 2];
            let from = i - c.back;
            if from > pending {
                self.ops.push((None, from - pending));
                self.st.push_literals(from - pending);
                literals += from - pending;
            }
            let src = self.st.canonical(c.src);
            let len = c.len + self.extend(&self.st.clone(), src, from + c.len, c.len);
            self.follow_anchor(&mut anchor, &mut away, src, from, len);
            self.st.apply(src, len);
            self.ops.push((Some(src), len));
            let edge = self.cfg.target_edge;
            let tail = (from + len).saturating_sub(edge).max(from + 1 + edge);
            let head = indexed.max(i + 1);
            for range in [(head, (from + len).min(head.saturating_add(edge))), (tail.max(head), from + len)] {
                insert_range(&mut self.target_index, self.new, range);
            }
            i = from + len;
            pending = i;
        }
        if n > pending {
            self.ops.push((None, n - pending));
            self.st.push_literals(n - pending);
        }
    }

    /// Scores a copy from `raw` of `len` bytes, `back` of them taken from the `run` literals
    /// before it, for [`Parser::scan`], and keeps it in `best` if it scores higher.
    #[inline(always)]
    fn scan_consider(&self, best: &mut Found, run: usize, raw: Src, back: usize, len: usize) {
        let st = &self.st;
        let src = match raw {
            Src::Base(offset) => match st.reps.iter().position(|&r| r == offset) {
                Some(k) => Src::Rep(k),
                None if run > back && offset + back == st.diagonal_start() + run => {
                    Src::Rep(DIAGONAL)
                }
                None => raw,
            },
            Src::Target(_) | Src::Rep(_) => raw,
        };
        if len < st.min_len(src) {
            return;
        }
        let len_bits = 2 * i64::from(usize::BITS - len.leading_zeros());
        let bits = Self::source_bits(st, src);
        // Leaving the alignment for a new one costs coming back too.
        let leave = if matches!(src, Src::Base(_)) { bits } else { 0 };
        #[allow(clippy::cast_possible_wrap)]
        let score = 8 * len as i64 - bits - len_bits - leave;
        if score > 8 && best.is_none_or(|b| score > b.0) {
            *best = Some((score, raw, back, len));
        }
    }

    /// The best copy [`Parser::scan`] finds at `i` without a search, after the literals from
    /// `pending` on: along the last copy's diagonal or at the last target distance.
    fn scan_cheap(&self, i: usize, pending: usize) -> Found {
        let (base, new) = (self.base, self.new);
        let run = i - pending;
        let here = read_u64(new, i);
        let diag = self.st.diagonal_start() + run;
        let mut best = None;
        if diag < base.len() {
            let len = word_match(base, diag, new, i, here, new.len() - i);
            self.scan_consider(&mut best, run, Src::Base(diag), 0, len);
        }
        let dist = self.st.target_dist();
        if dist != 0 && dist <= i {
            let len = word_match(new, i - dist, new, i, here, new.len() - i);
            self.scan_consider(&mut best, run, Src::Target(dist), 0, len);
        }
        best
    }

    /// `best` or a better copy from the indexes at `i`, each match grown back into the
    /// literals from `pending` on.
    fn scan_search(&self, i: usize, pending: usize, best: Found) -> Found {
        let new = self.new;
        let run = i - pending;
        let here = read_u64(new, i);
        let mut best = best;
        for p in self.target_index.untagged_bucket_of(here) {
            if p < i {
                let len = word_match(new, p, new, i, here, new.len() - i);
                if len >= MIN_TARGET_COPY {
                    let k = run.min(p);
                    let back = common_suffix(&new[p - k..p], &new[i - k..i]);
                    self.scan_consider(&mut best, run, Src::Target(i - p), back, len + back);
                }
            }
        }
        // Only candidates that start with the same `BASE_HASH_LEN` bytes are taken.
        self.scan_base_search(self.base_index, (i, pending, here), &mut best);
        if let Some(near) = &self.near {
            self.scan_base_search(&near.index, (i, pending, here), &mut best);
        }
        best
    }

    /// Offers one base index's candidates to the scan, in bucket order.
    #[inline(always)]
    fn scan_base_search(&self, index: &BaseIndex, (i, pending, here): (usize, usize, u64), best: &mut Found) {
        let (base, new) = (self.base, self.new);
        let run = i - pending;
        for p in index.tagged_bucket_of(here) {
            let len = word_match(base, p, new, i, here, new.len() - i);
            if len >= BASE_HASH_LEN {
                let k = run.min(p);
                let back = common_suffix(&base[p - k..p], &new[i - k..i]);
                self.scan_consider(best, run, Src::Base(p - back), back, len + back);
            }
        }
    }

    /// Takes the copy `found` at `i` after the literals from `pending` on; returns where the
    /// parse goes on.
    fn scan_take(
        &mut self,
        pending: usize,
        i: usize,
        (_, src, back, len): (i64, Src, usize, usize),
    ) -> usize {
        let new = self.new;
        let from = i - back;
        if from > pending {
            self.ops.push((None, from - pending));
            self.st.push_literals(from - pending);
        }
        let mut len = len;
        if self.cfg.follow > 0
            && let Src::Base(offset) = src
        {
            let more = self.approximate_extension(offset + len, from + len);
            let (q, i) = (offset + len, from + len);
            self.followed |= self.base[q..q + more] != self.new[i..i + more];
            len += more;
        }
        let src = self.st.canonical(src);
        self.st.apply(src, len);
        self.ops.push((Some(src), len));
        let edge = SCAN_TARGET_EDGE;
        let tail = (from + len).saturating_sub(edge).max(from + 1 + edge);
        for p in (from + 1..from + len).take(edge).chain(tail..from + len) {
            self.target_index.insert(new, p);
        }
        from + len
    }

    /// How far a base copy ending at base position `q` and new position `i` goes on as an
    /// approximate copy: while blocks of `FOLLOW_BLOCK` bytes along its diagonal match in at
    /// least `follow` places, not all of them zero bytes, up to the last matching byte.
    fn approximate_extension(&self, q: usize, i: usize) -> usize {
        let (base, new) = (self.base, self.new);
        let mut r = 0;
        while i + r + FOLLOW_BLOCK <= new.len()
            && q + r + FOLLOW_BLOCK <= base.len()
            && FOLLOW_BLOCK
                - differing_bytes(
                    &base[q + r..q + r + FOLLOW_BLOCK],
                    &new[i + r..i + r + FOLLOW_BLOCK],
                )
                >= self.cfg.follow
            // Zero bytes alone (the high bytes of pointers) match along wrong diagonals too.
            && base[q + r..q + r + FOLLOW_BLOCK]
                .iter()
                .zip(&new[i + r..i + r + FOLLOW_BLOCK])
                .any(|(&a, &b)| a == b && a != 0)
        {
            r += FOLLOW_BLOCK;
        }
        while r > 0 && base[q + r - 1] != new[i + r - 1] {
            r -= 1;
        }
        r
    }

    /// The fastest parse, for binary data. At each position it tries the diagonal of the last
    /// copy and the last target distance; a match there is taken at once. Where none matches
    /// but the diagonal resumes within a few bytes (a changed field), the byte is a literal.
    /// Otherwise one look into each index finds the best-scoring match, taken unless the next
    /// positions offer a clearly better one. Unmatched stretches are crossed in growing steps.
    fn scan(&mut self) {
        let new = self.new;
        let n = new.len();
        let mut pending = 0;
        let mut i = 0;
        // The search at the next position after the literals from the same position on, made
        // while looking ahead.
        let mut carried: Option<(usize, usize, Found)> = None;
        'outer: while i + 8 <= n {
            if i + 16 <= n {
                for k in 1..=2 {
                    self.base_index.prefetch(new, i + k);
                    self.target_index.prefetch(new, i + k);
                }
            }
            let found = match carried.take() {
                Some((at, from, found)) if at == i && from == pending => found,
                _ => {
                    let cheap = self.scan_cheap(i, pending);
                    if let Some(c) = cheap
                        && c.3 >= SCAN_EARLY
                    {
                        i = self.scan_take(pending, i, c);
                        pending = i;
                        continue;
                    }
                    let diag = self.st.diagonal_start() + (i - pending);
                    if cheap.is_none()
                        && (1..=SCAN_RESUME).any(|k| {
                            i + k + 8 <= n
                                && diag + k + 8 <= self.base.len()
                                && read_u64(self.base, diag + k) == read_u64(new, i + k)
                        })
                    {
                        i += 1;
                        continue;
                    }
                    if let Some(near) = self.near.as_mut() {
                        near.touch(self.base, diag);
                    }
                    self.scan_search(i, pending, cheap)
                }
            };
            self.target_index.insert(new, i);
            let Some(found) = found else {
                let run = i - pending;
                i += skip_step(run.saturating_sub(self.cfg.skip_after), self.cfg.skip_max);
                continue;
            };
            if found.3 < self.cfg.nice {
                for k in 1..=SCAN_LAZY {
                    if i + k + 8 > n {
                        break;
                    }
                    let mut next = self.scan_cheap(i + k, pending);
                    if k <= SCAN_LAZY_SEARCH {
                        next = self.scan_search(i + k, pending, next);
                        if k == 1 {
                            carried = Some((i + 1, pending, next));
                        }
                    }
                    #[allow(clippy::cast_possible_wrap)]
                    if next.is_some_and(|(s, ..)| s > found.0 + LAZY_MARGIN * k as i64) {
                        i += 1;
                        continue 'outer;
                    }
                }
            }
            i = self.scan_take(pending, i, found);
            pending = i;
        }
        if n > pending {
            self.ops.push((None, n - pending));
            self.st.push_literals(n - pending);
        }
    }

    /// Gives the model of the parse, which is done, back to the lent models ([`lending`]).
    fn give_model(&mut self) {
        if let Some(c) = self.coder.as_deref_mut()
            && lent()
        {
            give_lit(c.model.take_lit());
        }
    }

    fn run(&mut self) {
        if self.cfg.scan {
            self.scan();
            return;
        }
        if self.cfg.greedy {
            self.greedy();
            return;
        }
        let mut i = self.begin;
        while i < self.new.len() {
            #[cfg(feature = "research")]
            stats::add(22, 1 << crate::rc::PRICE_FRAC);
            if let Some(flag) = self.abandon {
                let literals: usize =
                    self.ops.iter().filter(|op| op.0.is_none()).map(|op| op.1).sum();
                if self.ops.len() > OPTIMAL_ABANDON_OPS || literals > OPTIMAL_ABANDON_LITERALS {
                    flag.store(true, core::sync::atomic::Ordering::Relaxed);
                    break;
                }
            }
            if let Some(end) = self.dead_end(i) {
                self.literals_through(i, end);
                i = end;
                continue;
            }
            i = self.optimal_block(i);
        }
        #[cfg(feature = "research")]
        if crate::sync::env("NDTIME") {
            let t = stats::take();
            eprintln!(
                "dp {} cands {} blocks {} cand_ns {}",
                t[20], t[21], t[22], t[23]
            );
        }
    }
}

/// How a segment's operations are coded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    /// Adaptive range coding with literals interleaved.
    Inline,
    /// Adaptive range coding of operations, literals in rANS blocks.
    Separated,
    /// Static tables in one rANS stream.
    Fast,
}

/// The suffix array of one base and new data, built by the first parse that asks for it and
/// lent to the others: the levels above the default also code the levels below them, each
/// with match structures of its own, and the array depends only on the data (level 5 on 2 KB
/// of text built it twice, 53% of the encode). Whether there is one is the chain's decision,
/// made before any body runs (`limit`, its own level's input limit), not the first asker's:
/// the bodies ask with different limits (level 3's text array the whole
/// [`crate::sa::MAX_INPUT`], levels 4-6 the input and a budget, [`Config::with_expansion`]),
/// and on several threads whichever asked first decided for all. The chain's level asks first
/// on one thread, so this is that thread's array.
pub(crate) struct SaCell {
    cell: crate::sync::Once<Option<crate::sa::SaIndex>>,
    limit: usize,
}

impl SaCell {
    pub(crate) const fn new(limit: usize) -> Self {
        Self { cell: crate::sync::Once::new(), limit }
    }
}

/// A parse's suffix array: its own, or one lent from a [`SaCell`].
enum Sa<'a> {
    Own(crate::sa::SaIndex),
    Lent(&'a crate::sa::SaIndex),
}

impl Sa<'_> {
    fn get(&self) -> &crate::sa::SaIndex {
        match self {
            Sa::Own(sa) => sa,
            Sa::Lent(sa) => sa,
        }
    }
}

/// The suffix array of `base` and `new`, from `cell` if given, without the new data's long
/// unchanged stretches ([`crate::sa::unchanged`], from the common prefix and suffix `edges`).
/// From `cell`, it is built over the cell's limit, not the caller's `max_input`.
fn suffix_array<'a>(base: &[u8], new: &[u8], edges: (usize, usize), cell: Option<&'a SaCell>, max_input: usize) -> Option<Sa<'a>> {
    let max_input = cell.map_or(max_input, |c| c.limit);
    let build = || {
        let left = if crate::tune::get("SAHELD", 1) == 1 { crate::sa::unchanged(base, new, edges, max_input) } else { Vec::new() };
        crate::sa::SaIndex::build(base, new, &left, max_input)
    };
    match cell {
        Some(cell) => cell.cell.get_or_init(build).as_ref().map(Sa::Lent),
        None => build().map(Sa::Own),
    }
}

/// Match structures over the base (and new data) shared by every segment of one encode.
pub(crate) struct Shared<'a> {
    base: &'a [u8],
    new_len: usize,
    /// New bytes between the common prefix and suffix, all of them if not known.
    changed: usize,
    base_index: BaseIndex,
    long_index: Option<LongIndex>,
    sa: Option<Sa<'a>>,
    cfg: Config,
    /// Whether the new data as a whole looks binary, at a level that scans binary data.
    binary: bool,
    /// Whether the new data as a whole looks like text (`None` without the new data).
    textual: Option<bool>,
    /// With a sparse shared index, the dense and sparse strides for the parsers' own.
    touch: Option<(usize, usize)>,
    /// If set, parses give up once they are clearly larger than `LAZY_INDEX_ACCEPT` bytes
    /// would allow, and set it.
    abandon: Option<core::sync::atomic::AtomicBool>,
    /// Whether the level's cap refused an approximate candidate smaller than the coding it kept
    /// ([`Shared::over_cap`]).
    over_cap: core::sync::atomic::AtomicBool,
    /// Whether a lower level's body coded for a higher level ([`Config::fallback`]) kept the
    /// adaptive layout where its level's price would have refused it ([`Shared::unpriced`]).
    unpriced: core::sync::atomic::AtomicBool,
    /// Finished codings of the whole new data that the encoder set aside for another (the level
    /// 5 parse coded without the mixed literal models where the mixed coding was kept; the
    /// coding without approximate copies where those were kept): the level chain weighs them
    /// with the levels' bodies ([`Shared::take_alternatives`]).
    alternatives: crate::sync::Lock<Vec<SetAside>>,
    /// Whether the codings are set aside at all ([`Shared::keeping_alternatives`]).
    keep_alternatives: bool,
    /// Levels 4 and 5 (`Options::stretch_high`, hist H3): the stretch rule ([`Parser::dead_end`])
    /// in every body, with the long indexes and the suffix array consulted.
    stretch_high: bool,
    /// The level 0 coding of the fastest level's parse ([`Shared::encode_whole`]): a whole delta.
    raw_alternative: crate::sync::Lock<Option<Vec<u8>>>,
    /// Parses another body of the same encode may reuse ([`ParseMemo`]).
    memo: Option<&'a ParseMemo>,
    /// Bytes at the start and at the end of the new data that equal those of the base (0 if
    /// unknown).
    prefix: usize,
    suffix: usize,
    /// The file ranges of the base's x86-64 code: there approximate runs cost more than
    /// parsing, as approximate copies know its reference fields (Chrome L3 −3.3%, Arch binaries
    /// −0.35%).
    x86: Vec<(usize, usize)>,
    /// Where the targets of its references may lie ([`crate::filter::x86_target_end`]).
    x86_targets: usize,
    /// The widest step between positions the base index holds.
    index_step: usize,
    /// A stream's base window: what [`Shared::slide_to`] extends.
    #[cfg_attr(not(feature = "std"), allow(dead_code))] // streams (std) only
    slide: Option<Slide>,
    /// Threads the encode may use: a coding of all of the new data that runs alone (not of a
    /// segment) uses them.
    threads: usize,
}

/// A base window indexed as it slides: its span and bounds, the strides of the base and long
/// indexes, and the next position each would take.
#[cfg_attr(not(feature = "std"), allow(dead_code))] // streams (std) only
#[derive(Clone, Copy)]
struct Slide {
    span: usize,
    lo: usize,
    hi: usize,
    dense: usize,
    long: usize,
    next_dense: usize,
    next_long: usize,
}

impl Slide {
    /// The window from `lo` to `hi`, its base index `dense` apart, as `build_in` filled it.
    fn new((lo, hi): (usize, usize), dense: usize, index_bits: u32) -> Self {
        // The first grid position past the last one each index took.
        let next = |stride: usize, len: usize| {
            let last = hi.saturating_sub(len);
            if last < lo { lo } else { lo + ((last - lo) / stride + 1) * stride }
        };
        let long = long_stride(hi - lo, index_bits);
        Self {
            span: hi - lo,
            lo,
            hi,
            dense,
            long,
            next_dense: next(dense, BASE_HASH_LEN),
            next_long: next(long, LONG_HASH_LEN),
        }
    }
}

impl<'a> Shared<'a> {
    /// Indexes `base`. With all of the new data at hand (`new`), the region around the edits
    /// is indexed densely and the suffix array is available; a stream of `new_len` bytes gets
    /// a uniformly sampled index.
    /// `edges` are the lengths of the common prefix and suffix of base and new, if known.
    pub(crate) fn build(
        base: &'a [u8],
        new: Option<&[u8]>,
        edges: Option<(usize, usize)>,
        new_len: usize,
        cfg: Config,
        threads: usize,
    ) -> Self {
        Self::build_in(base, new, edges, None, new_len, cfg, threads, None)
    }

    /// [`Shared::build`] with the suffix array, if one is needed, from `sa` (of `base` and
    /// `new`).
    pub(crate) fn build_sharing(
        base: &'a [u8],
        new: &[u8],
        edges: (usize, usize),
        cfg: Config,
        threads: usize,
        sa: &'a SaCell,
    ) -> Self {
        Self::build_in(base, Some(new), Some(edges), None, new.len(), cfg, threads, Some(sa))
    }

    /// A stream's index of only the base between `lo` and `hi` (indexed as densely as a base
    /// that long would be), so that its parses read no other part of the base: over all of
    /// a 20 GB base, checking candidates read pages from anywhere in it, and the encode spent
    /// 95% of its time in page faults. Copies keep their positions in the whole base.
    #[cfg_attr(not(feature = "std"), allow(dead_code))] // streams (std) only
    pub(crate) fn build_window(base: &'a [u8], (lo, hi): (usize, usize), new_len: usize, cfg: Config, threads: usize) -> Self {
        let cfg = Config { far: false, touch: false, text_touch: false, ..cfg };
        Self::build_in(base, None, None, Some((lo, hi.min(base.len()).max(lo))), new_len, cfg, threads, None)
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)] // every field's initial value
    fn build_in(
        base: &'a [u8],
        new: Option<&[u8]>,
        edges: Option<(usize, usize)>,
        window: Option<(usize, usize)>,
        new_len: usize,
        cfg: Config,
        threads: usize,
        sa_cell: Option<&'a SaCell>,
    ) -> Self {
        // Without the edits' location (streaming), all of the base may have changed.
        let (lo, hi) = window.unwrap_or_else(|| edges.map_or((0, base.len()), |(prefix, suffix)| {
            let lo = prefix.saturating_sub(cfg.margin);
            (
                lo,
                (base.len() - suffix + cfg.margin).min(base.len()).max(lo),
            )
        }));
        let textual = new.map(|new| cfg.text || looks_textual(new));
        let cfg = if cfg.text_touch && textual == Some(true) {
            Config {
                touch: true,
                far_stride: TEXT_FAR_STRIDE,
                target_edge: TEXT_TARGET_EDGE,
                ..cfg
            }
        } else {
            cfg
        };
        let binary = cfg.scan && textual == Some(false);
        // Binary data changes all over: unless the base around the edits is much larger
        // than the new data (a slice of a large file), the scan's parsers would index most
        // of it anyway, and looking into two indexes made them slower (hb +11% time). Only
        // large bases gain, from building the dense parts on all threads.
        let touch = cfg.touch
            && cfg.far
            && base.len() >= TOUCH_MIN
            && (!binary || hi - lo > BINARY_TOUCH_RATIO * new_len || base.len() >= BINARY_TOUCH_MIN);
        let region = hi - lo;
        let (lo, hi) = if touch { (0, 0) } else { (lo, hi) };
        let scale = (window.map_or(base.len(), |(lo, hi)| hi - lo) >> (cfg.index_bits() + 1)).max(1);
        let (dense, far) = (cfg.dense_stride * scale, cfg.far_stride * scale);
        // At the fast levels, small edits in a large base index the rest of it more sparsely:
        // the far index cost more than the parse (1 MB changelog, 2 KB edit: level 0 encodes
        // in 140 µs, not 230, for a delta 5% larger).
        let far = if cfg.greedy && edges.is_some() {
            far.max(base.len() / (region.max(1) * crate::tune::get("FARREG", FAR_PER_REGION)))
        } else {
            far
        };
        let (span, first, last) = if cfg.far {
            (
                (hi - lo) / dense + (base.len() - (hi - lo)) / far,
                0,
                base.len().saturating_sub(BASE_HASH_LEN),
            )
        } else {
            ((hi - lo) / dense, lo, hi.saturating_sub(BASE_HASH_LEN))
        };
        // Tags pay where most candidates do not match and reading each misses the cache: in
        // binary data. Most of text's match their first bytes, and its parse is bound by
        // instructions, which tags only add (fair12-14 level 1, 23 pairs of mostly new text:
        // 1.4% more time; small edits: up to 10% more instructions, filling the index).
        // Not where the greedy parser takes binary data, which it looks up untagged
        // ([`Index::untagged_bucket_of`]): at the greedy levels binary data is scanned.
        let tags = textual == Some(false) && (cfg.scan || !cfg.greedy);
        let mut base_index = BaseIndex::with_tags(span >> cfg.index_shrink, cfg.base_ways, base.len(), tags, cfg.index_bits());
        let runs = if base.len() >= BASE_HASH_LEN {
            stepped_runs(first, last, (lo, hi), dense, far)
        } else {
            Vec::new()
        };
        base_index.fill(base, &runs, threads);
        // Small edits rarely need it; large changed regions do.
        let long_index = (cfg.long
            && base.len() >= LONG_HASH_LEN
            && (edges.is_none() || region >= LONG_MIN_REGION))
            .then(|| {
                let (lo, hi) = if cfg.far {
                    (0, base.len())
                } else {
                    (first, last)
                };
                let stride = long_stride(hi - lo, cfg.index_bits());
                let mut index = LongIndex::with_tags((hi - lo) / stride, 2, base.len(), tags, cfg.index_bits());
                let end = hi.min(base.len() - LONG_HASH_LEN);
                let count = if end < lo {
                    0
                } else {
                    (end - lo) / stride + 1
                };
                index.fill(base, &[(lo, stride, count)], threads);
                index
            });
        // Levels 2 and 3 search text with the suffix array too (`Config::text_suffix_array`).
        let text_sa = cfg.text_suffix_array && textual == Some(true);
        // Levels 4-6: the array only where enough of the new data is missing from the base.
        let missing_sa = crate::tune::get("SAMISS", SA_MISSING_PER_MILLE);
        let sa = new
            .filter(|_| cfg.suffix_array && missing_sa == 0)
            .and_then(|new| suffix_array(base, new, edges.unwrap_or((0, 0)), sa_cell, cfg.sa_max()));
        let shared = Self {
            base,
            new_len,
            changed: edges.map_or(new_len, |(prefix, suffix)| {
                new_len.saturating_sub(prefix + suffix)
            }),
            base_index,
            long_index,
            sa,
            cfg,
            binary,
            textual,
            touch: touch.then_some((dense, far)),
            abandon: None,
            over_cap: core::sync::atomic::AtomicBool::new(false),
            unpriced: core::sync::atomic::AtomicBool::new(false),
            alternatives: crate::sync::Lock::new(Vec::new()),
            keep_alternatives: false,
            stretch_high: false,
            raw_alternative: crate::sync::Lock::new(None),
            memo: None,
            prefix: edges.map_or(0, |(prefix, _)| prefix),
            suffix: edges.map_or(0, |(_, suffix)| suffix),
            x86: crate::filter::x86_code_ranges(base),
            x86_targets: crate::filter::x86_target_end(base),
            index_step: if cfg.far { dense.max(far) } else { dense },
            slide: window.map(|window| Slide::new(window, dense, cfg.index_bits())),
            threads,
        };
        match new {
            Some(new) if text_sa => shared.with_text_sa(new, sa_cell),
            Some(new) if cfg.suffix_array && missing_sa > 0 => shared.with_missing_sa(new, sa_cell, missing_sa),
            _ => shared,
        }
    }

    /// Moves a stream's base window on to end at `hi`: the base up to there is indexed, and
    /// positions more than its span before it are no longer offered. Each base byte is
    /// indexed once as the window slides (rebuilding a 2 GiB window at every move was half of
    /// a 20 GB streamed encode).
    #[cfg_attr(not(feature = "std"), allow(dead_code))] // streams (std) only
    pub(crate) fn slide_to(&mut self, hi: usize, threads: usize) {
        let Some(mut slide) = self.slide else { return };
        let hi = hi.min(self.base.len());
        if hi <= slide.hi {
            return;
        }
        let run = |next: usize, stride: usize, len: usize| {
            let last = hi.saturating_sub(len);
            let count = if last < next { 0 } else { (last - next) / stride + 1 };
            (next, stride, count)
        };
        let dense = run(slide.next_dense, slide.dense, BASE_HASH_LEN);
        self.base_index.fill(self.base, &[dense], threads);
        slide.next_dense += dense.2 * slide.dense;
        if let Some(long) = self.long_index.as_mut() {
            let more = run(slide.next_long, slide.long, LONG_HASH_LEN);
            long.fill(self.base, &[more], threads);
            slide.next_long += more.2 * slide.long;
        }
        slide.hi = hi;
        slide.lo = hi.saturating_sub(slide.span).max(slide.lo);
        self.base_index.set_low(slide.lo);
        if let Some(long) = self.long_index.as_mut() {
            long.set_low(slide.lo);
        }
        self.slide = Some(slide);
    }

    /// The base window a stream's index covers now, if it slides.
    #[cfg_attr(not(feature = "std"), allow(dead_code))] // streams (std) only
    pub(crate) fn window(&self) -> Option<(usize, usize)> {
        self.slide.map(|s| (s.lo, s.hi))
    }

    /// With the suffix array of levels 4-6 only where at least `per_mille` of the new data's
    /// samples are missing from the base ([`SA_MISSING_PER_MILLE`]), a sample found where the
    /// index holds a match of [`SA_MISSING_LEN`] bytes. Read as level 3's text array is decided
    /// ([`misses_reach`], which stops once the answer is known; [`Shared::missing_share`]'s
    /// reading, refined for repeats within the new data, took 3 M instructions on 4 KB of
    /// incompressible data, half its encode again). `NDT_SHAREPRINT=4` prints the decision.
    fn with_missing_sa(mut self, new: &[u8], cell: Option<&'a SaCell>, per_mille: usize) -> Self {
        let len = crate::tune::get("SAMISSLEN", SA_MISSING_LEN).max(UNMATCHED_LEN);
        let reaches = if len == UNMATCHED_LEN {
            self.missing_reaches_of(new, (per_mille, 1000))
        } else {
            let last = new.len().saturating_sub(len + self.index_step);
            let kept = |i| i + len <= self.prefix || i >= new.len() - self.suffix.min(new.len());
            misses_reach(last, (per_mille, 1000), kept, |i| {
                let want = &new[i..i + len];
                (0..self.index_step).any(|j| self.base_index.bucket(new, i + j).any(|p| p >= j && match_len(&self.base[p - j..], want) == len))
            })
        };
        if reaches {
            self.sa = suffix_array(self.base, new, (self.prefix, self.suffix), cell, self.cfg.sa_max());
        }
        #[cfg(feature = "knobs")]
        if crate::tune::get("SHAREPRINT", 0) == 4 {
            std::eprintln!("NDTSAMISS {} {}", new.len(), self.sa.is_some());
        }
        self
    }

    /// With level 2's suffix array of text, only where much of the new text is new (the base
    /// misses many of its places): building the array over a large base cost seconds for small
    /// edits. Not for tables of numbers (`TEXT_SA_STRUCTURED`).
    fn with_text_sa(mut self, new: &[u8], cell: Option<&'a SaCell>) -> Self {
        if self.sa.is_none()
            && self.missing_reaches(new, TEXT_SA_UNMATCHED)
            && structured_share(new) < TEXT_SA_STRUCTURED
        {
            self.sa = suffix_array(self.base, new, (self.prefix, self.suffix), cell, self.cfg.sa_max());
        }
        self
    }

    /// Whether the parse of `new` prices literals with the mixed model: in heavily changed
    /// binary data, where literals are much of the delta. Where little changed, cheaper
    /// literals cost more in the approximate copies chained from the parse than they save.
    fn parses_mixed(&self, cfg: Config, new: &[u8]) -> bool {
        // Text is priced with them only at level 6: at level 5 a parse priced for mixed
        // literals came out larger (fair5 data −1.15% without, an exchange-rate CSV 667,279 →
        // 644,959; fair4 source −0.40%; nothing larger).
        let textual = self.looks_textual(new);
        cfg.mixes_literals()
            && self.inline_models(cfg, new).mixed
            && ((cfg.text_order2 && textual)
                || (!textual
                    && self.unmatched_reaches(new, crate::tune::get("MIXPARSE", HEAVY_CHANGE_UNMATCHED))))
    }

    /// The models the parse of `new` prices and codes with.
    fn parse_models(&self, cfg: Config, new: &[u8]) -> InlineModels {
        InlineModels {
            mixed: self.parses_mixed(cfg, new),
            order2: self.parses_mixed(cfg, new) && self.inline_models(cfg, new).order2,
            cm: self.parses_mixed(cfg, new) && self.inline_models(cfg, new).cm,
            ..self.inline_models(cfg, new)
        }
    }

    /// The models inline codings of the segment `new` use: in heavily changed binary data,
    /// copy flags in contexts of binary bytes (not at the fastest level, whose coding is
    /// apart), and where the level allows, mixed literals, in text with order-2 contexts
    /// (level 5, text sample of 36 pairs −0.4%, new text −1.7%, decode 19% slower). Level 5
    /// mixes wherever that is smaller; level 4, the same parse without them, is the one that
    /// decodes faster (tuning text: 1,608 pairs, 877 smaller mixed, -0.8..-0.9% in total,
    /// decoded in ~1.6x the time).
    fn inline_models(&self, cfg: Config, new: &[u8]) -> InlineModels {
        let textual = self.looks_textual(new);
        let binary = !cfg.greedy && !textual;
        let mixed = !cfg.greedy && cfg.mixed_literals;
        InlineModels {
            mixed,
            order2: mixed && textual,
            binary: binary
                && self.unmatched_reaches(new, crate::tune::get("BINCTX", HEAVY_CHANGE_UNMATCHED)),
            exact_targets: !textual,
            predicted: cfg.predicted_flags,
            cm: mixed
                && cfg.text_order2
                && cfg.cm
                // Binary too (level 6: fonts −1.0…−1.8%, small executables −0.85%, images
                // −0.2%), wherever smaller: where the parse prices the mixed models it is not
                // weighed against its decoding time ([`Shared::code_ops_mixed`]).
                && (textual || crate::tune::get("CMBIN", 1) == 1)
                && crate::tune::get("CM", 1) == 1,
            words: cfg.words && textual,
            soft: !cfg.greedy && cfg.soft_sources,
        }
    }

    /// Whether at least `percent` percent of `UNMATCHED_SAMPLES` positions spread over `new`
    /// have next `UNMATCHED_LEN` bytes the base index finds nowhere in the base. Looked up at
    /// each sample's own position only, so where the index holds every 2nd or 8th base position
    /// it reads more than is really missing (see [`Self::missing_reaches`]), but it reads what the
    /// parse, searching the same index, will find: the binary gates do better on it (switched to
    /// a reading that looks around, 150 executable pairs at level 3: thresholds 40/30/20 +0.07/
    /// +0.13/+0.36% geo).
    fn unmatched_reaches(&self, new: &[u8], percent: usize) -> bool {
        let last = new.len().saturating_sub(UNMATCHED_LEN);
        misses_reach(last, (percent, 100), |_| false, |i| {
            self.base_index
                .bucket(new, i)
                .any(|p| match_len(&self.base[p..], &new[i..i + UNMATCHED_LEN]) == UNMATCHED_LEN)
        })
    }

    /// Whether at least `percent` percent of `UNMATCHED_SAMPLES` positions spread over `new`
    /// have next `UNMATCHED_LEN` bytes nowhere in the base: as `unmatched_reaches`, but
    /// samples in the common prefix and suffix count as found, and the others are also looked
    /// up from the next `index_step - 1` positions, so that an index of every `index_step`th
    /// base position finds them. (`unmatched_reaches` looks up each sample's own position in
    /// whatever the index holds: text's index of every 8th position at levels 2 and 3, or one
    /// of only the base around the edits, reported 11 MB of YAML with a 61-byte edit as 62–87%
    /// unmatched, and level 2 built the suffix array over all of it: 17 ms became 0.68 s.)
    fn missing_reaches(&self, new: &[u8], percent: usize) -> bool {
        self.missing_reaches_of(new, (percent, 100))
    }

    /// [`Shared::missing_reaches`] for `share` of every `of` samples.
    fn missing_reaches_of(&self, new: &[u8], share: (usize, usize)) -> bool {
        let last = new.len().saturating_sub(UNMATCHED_LEN + self.index_step);
        let kept = |i| i + UNMATCHED_LEN <= self.prefix || i >= new.len() - self.suffix.min(new.len());
        misses_reach(last, share, kept, |i| {
            let want = &new[i..i + UNMATCHED_LEN];
            (0..self.index_step).any(|j| {
                self.base_index.bucket(new, i + j).any(|p| {
                    p >= j && match_len(&self.base[p - j..], want) == UNMATCHED_LEN
                })
            })
        })
    }

    /// The share (per mille) of `UNMATCHED_SAMPLES` positions spread over `new` that the parse
    /// will find neither in the base nor in the new data before them. Samples in the common
    /// prefix and suffix count as found, and the others are looked up as in
    /// [`Shared::missing_reaches`]. Of those not found, at most `EXTEND_SAMPLES` spread over
    /// them are also looked up from their next `SHARE_LOOK` positions, so that an index of one
    /// way, whose buckets keep only the last of the base positions hashed to them, finds them
    /// as one of four ways does (level 0 read a CSV of 2.3 MB with light edits as 306 per mille
    /// unmatched from each sample's next 16 positions, 95 with four ways; from 256, 4 and 0),
    /// and where that leaves at least `REPEAT_MIN` per mille, those whose next `REPEAT_LEN`
    /// bytes occur earlier in `new` count as found ([`repeats_before`]); the share found among
    /// them is taken for all.
    pub(crate) fn missing_share(&self, new: &[u8], ask: impl FnOnce(usize) -> bool) -> usize {
        let step = self.index_step;
        let look = crate::tune::get("MISSLOOK", SHARE_LOOK).max(step);
        let repeat = crate::tune::get("MISSREP", REPEAT_LEN);
        let last = new.len().saturating_sub(UNMATCHED_LEN + look + repeat);
        let kept = |i| i + UNMATCHED_LEN <= self.prefix || i >= new.len() - self.suffix.min(new.len());
        let found = |i: usize, from: usize, to: usize| {
            let want = &new[i..i + UNMATCHED_LEN];
            (from..to).any(|j| {
                self.base_index.bucket(new, i + j).any(|p| p >= j && match_len(&self.base[p - j..], want) == UNMATCHED_LEN)
            })
        };
        let samples = (0..last).step_by((last / UNMATCHED_SAMPLES).max(1));
        let tried = samples.len();
        let missed: Vec<usize> = samples.filter(|&i| !kept(i) && !found(i, 0, step)).collect();
        let picked = missed.len().min(crate::tune::get("MISSEXT", EXTEND_SAMPLES).max(1));
        let still: Vec<usize> = (0..picked)
            .map(|k| missed[k * missed.len() / picked.max(1)])
            .filter(|&i| !found(i, step, look))
            .collect();
        let share = |left: usize| (missed.len() * left * 1000).checked_div(tried * picked).unwrap_or(0);
        if repeat == 0 || share(still.len()) < REPEAT_MIN || !ask(share(still.len())) {
            return share(still.len());
        }
        let repeated = repeats_before(new, &still, repeat);
        #[cfg(feature = "knobs")]
        if crate::tune::get("SHAREPRINT", 0) == 3 {
            std::eprintln!("NDTREPEAT {} {} {}", new.len(), share(still.len()), share(repeated));
        }
        share(still.len() - repeated)
    }

    /// Windows, at most `threads`, that parsing the binary data `new` at the level pays for: one per
    /// [`crate::THREAD_WORK`] of its modelled one-thread work ([`Config::parse_work`]'s per-byte
    /// part), as text's ([`Shared::work_threads`]). Level 0 parses 0.17 ns a byte, so data up to
    /// about 47 MB is one window: the plan's 8 cut executables and fonts into windows 0.9-1.1%
    /// larger that saved a few milliseconds on 8 threads (core round 36). Research:
    /// `NDT_BINWORK=0` takes `threads`.
    pub(crate) fn binary_work_threads(&self, new: &[u8], threads: usize) -> usize {
        let (fixed, _) = self.cfg.parse_work;
        if threads < 2 || fixed == 0 || crate::tune::get("BINWORK", 1) == 0 {
            return threads;
        }
        let work = new.len() as u64 * fixed / 1000;
        usize::try_from(work / crate::THREAD_WORK as u64).unwrap_or(usize::MAX).clamp(1, threads)
    }

    /// Threads, at most `threads`, that parsing the text `new` at the level pays for: one per
    /// [`crate::THREAD_WORK`] of its modelled one-thread work ([`Config::parse_work`]). Each
    /// thread parses its windows apart, at a cost in size that light edits of large data do not
    /// pay for in time (fair12-14, new text >= 256 KB, level 1 on 8 threads: 12 of 440 pairs
    /// more than 5% larger than on one, which took 3-19 ms; 22 MB of JSON 6,333 -> 8,386 bytes).
    /// Also returns the sampled unmatched share (per mille, [`Shared::missing_share`]; 0 where
    /// not sampled).
    pub(crate) fn work_threads(&self, new: &[u8], threads: usize) -> (usize, usize) {
        let (fixed, missing) = self.cfg.parse_work;
        if threads < 2 || fixed == 0 || crate::tune::get("WORKTHREADS", 1) == 0 {
            return (threads, 0);
        }
        #[cfg(feature = "knobs")]
        if crate::tune::get("SHAREPRINT", 0) == 2 {
            std::eprintln!("NDTSHARE {} {}", new.len(), self.missing_share(new, |_| true));
            std::process::exit(0);
        }
        // Text below two of the smallest windows or segments is parsed as one stream anyway.
        let least = match self.parse_window() {
            0 => 1 << self.cfg.text_segment_log,
            window => window.min(1 << self.cfg.text_segment_log),
        };
        if new.len() < 2 * least {
            return (threads, 0);
        }
        let wanted = |share: usize| {
            let work = new.len() as u64 * (fixed + missing * share as u64) / 1000;
            usize::try_from(work / crate::THREAD_WORK as u64).unwrap_or(usize::MAX).clamp(1, threads)
        };
        // Repeats are looked for only where they can matter: where the share as read asks for
        // more than one thread (fewer unmatched samples cannot ask for more, and one thread
        // has no prefixed windows).
        let share = self.missing_share(new, |share| wanted(share) > 1);
        let wanted = wanted(share);
        #[cfg(feature = "knobs")]
        if matches!(crate::tune::get("SHAREPRINT", 0), 1 | 3) {
            std::eprintln!("NDTSHARE {} {share} {wanted}", new.len());
        }
        (wanted, share)
    }

    /// Whether parsing windows of `window` bytes of text `len` bytes long, `share` per mille of
    /// it unmatched ([`Shared::missing_share`]), each indexing the new data before it
    /// ([`Shared::parse_after`]), does at least twice the modelled work in each window's parse
    /// ([`Config::parse_work`]) as in its prefill (`PREFILL_WORK` a position): a 7.7 MB JSON
    /// changed in 6% of its samples took longer on two threads so than on one.
    pub(crate) fn prefix_pays(&self, len: usize, window: usize, share: usize) -> bool {
        let (fixed, missing) = self.cfg.parse_work;
        let parse = window as u64 * (fixed + missing * share as u64) / 1000;
        let (positions, per) = if self.cfg.greedy {
            (GREEDY_PREFIX + (len / 2 / GREEDY_FAR_STRIDE).min(GREEDY_FAR_POSITIONS), GREEDY_PREFILL_WORK)
        } else {
            ((len / 2).min(WINDOW_PREFIX), PREFILL_WORK)
        };
        let pays = parse >= 2 * per * positions as u64;
        #[cfg(feature = "knobs")]
        if crate::tune::get("SHAREPRINT", 0) == 3 {
            std::eprintln!("NDTPREFIX {len} {window} {share} {parse} {positions} {pays}");
        }
        match crate::tune::get("PREFIXPAYS", 2) {
            0 => false,
            1 => true,
            _ => pays,
        }
    }

    /// The smallest windows text the level would parse as one stream is parsed in on all
    /// threads instead (0: none): levels 0-3 (research `NDT_PARSEWIN`, log2; 0 off). At levels
    /// 2-3 larger ones where these do not pay for their prefill ([`Shared::windows_grow`]); the
    /// floor bounds a window parser's set-up only. With 1 MiB, text under 2 MiB was parsed on
    /// one thread at any thread count (an 826 KB heavily changed source file took 2.1 G
    /// instructions at level 3). Levels 0-1 keep 1 MiB: their parse is cheap, and with 128 KiB
    /// short encodes (7-30 ms) took up to 1.4x as long on two threads, at +25-40% CPU.
    pub(crate) fn parse_window(&self) -> usize {
        let fast = self.cfg.fast && (self.cfg.greedy || self.cfg.text_window_prefix);
        let floor = if self.cfg.greedy { GREEDY_PARSE_WINDOW_LOG } else { MIN_PARSE_WINDOW_LOG };
        match crate::tune::get("PARSEWIN", floor) {
            0 => 0,
            _ if !fast => 0,
            log => 1 << log,
        }
    }

    /// Whether prefixed windows that do not pay for their prefill are made larger (levels 2-3)
    /// rather than given up (levels 0-1).
    pub(crate) const fn windows_grow(&self) -> bool {
        !self.cfg.greedy
    }

    /// Whether windows see the data before them (see `Config::text_window_prefix`).
    pub(crate) const fn text_window_prefix(&self) -> bool {
        self.cfg.text_window_prefix && !self.cfg.greedy && !self.cfg.scan
    }

    /// Whether binary windows see the data before them (`Config::binary_window_prefix`).
    pub(crate) const fn binary_window_prefix(&self) -> bool {
        self.cfg.binary_window_prefix && self.text_window_prefix()
    }

    /// Whether `new` is parsed as one stream: text where the level says so, and at that level
    /// also binary data up to `ONE_STREAM_MAX` whose windows of `segment` bytes, parsed apart,
    /// could not copy from each other: data the base finds little of (at least
    /// `ONE_STREAM_UNMATCHED`% of its samples; a 8.7 MB CJK font after a rebuild: 3,859,991
    /// bytes in segments, 3,226,112 as one stream; xz -9e 3,282,464), or that repeats itself
    /// across windows (at least `ONE_STREAM_SELF`% of samples found before their window: a
    /// 25.6 MB CJK font 66% unmatched, 13% self-repeating, 5,917,855 → 5,065,660 bytes, brotli
    /// -D 5,335,708; PNG pixels and PDFs 35–93%, 2–35% smaller), except executables: they
    /// repeat themselves across windows at 10–17% (protoc for macOS 23–34%) and were 0.92–2.6x
    /// the size as one stream on 106 matrix and held-out pairs, 1.03x at the median, parsed on
    /// one thread in 2.5x the encode time. From level 4 on also binary data in at most
    /// `SEGMENTS_PER_THREAD` segments, which decode on one thread anyway (see
    /// `Config::binary_one_stream`: a 6 MB CFF font adding 10,000 glyphs, 1,926,684 bytes in
    /// segments at level 5, 1,728,184 as one stream, brotli -D 1,811,426). At level 3 the
    /// self-repeating part only, up to `SELF_STREAM_MAX` (see `Config::binary_self_stream`:
    /// PNG screenshots' repeating rows). Both are coded both ways.
    pub(crate) fn one_stream(&self, new: &[u8], textual: bool, segment: usize) -> bool {
        if textual {
            return self.cfg.text_one_stream;
        }
        let joined = match crate::tune::get("BINJOIN", 2) {
            0 => false,
            1 => true,
            _ => self.cfg.binary_one_stream,
        };
        let repeats = match crate::tune::get("SELFSTREAM", 2) {
            0 => false,
            1 => true,
            _ => self.cfg.binary_self_stream,
        };
        new.len() <= self.cfg.stream_maxima().0
            && (joined && crate::decodes_on_one_thread(new, segment)
                || repeats
                    && new.len() <= self.cfg.stream_maxima().1
                    && !crate::filter::executable(new)
                    && self_share(new, segment) >= ONE_STREAM_SELF
                || self.cfg.text_one_stream
                    && (self.unmatched_reaches(new, ONE_STREAM_UNMATCHED)
                        || !crate::filter::executable(new)
                            && self_share(new, segment) >= ONE_STREAM_SELF))
    }

    /// The smallest segment size of binary data, from the usual `1 << log`.
    pub(crate) const fn min_binary_segment_log(&self, log: u32) -> u32 {
        self.cfg.min_binary_segment_log(log)
    }

    /// The smallest text segment (see `Config::text_segment_log`).
    pub(crate) const fn text_segment_log(&self) -> u32 {
        self.cfg.text_segment_log
    }

    /// Whether binary data takes the smallest segments (see `Config::small_binary_segments`).
    pub(crate) const fn small_binary_segments(&self) -> bool {
        self.cfg.small_binary_segments
    }

    /// A base position to start the cursor at for the segment `window`, which begins at
    /// `start` in the new data: on the diagonal of the common prefix or suffix, where its first
    /// bytes occur in the base (the proportional position if it matches further), or the
    /// proportional position.
    pub(crate) fn cursor_for(&self, window: &[u8], start: usize) -> usize {
        // In the common prefix or suffix, its diagonal: an edit near the end of a large file
        // left the windows before it to the index, which the fast levels keep sparse there
        // (5.7 MB of JSON at level 1: 96 bytes on one thread, 600 on two to 32).
        if start < self.prefix.max(1) {
            return start;
        }
        if self.suffix > 0 && start >= self.new_len.saturating_sub(self.suffix) {
            return start + self.base.len() - self.new_len;
        }
        let rest = &window[..4096.min(window.len())];
        let scaled = usize::try_from(u128::from(start as u64) * self.base.len() as u128 / self.new_len.max(1) as u128).unwrap_or(0);
        let found = if rest.len() >= BASE_HASH_LEN {
            self.base_index
                .bucket(window, 0)
                .map(|p| (match_len(&self.base[p..], rest), p))
                .max()
                .filter(|&(len, _)| len >= MIN_BASE_COPY)
        } else {
            None
        };
        // The proportional position where it matches further: unchanged data stays where it was,
        // which the sparse index of a large base often does not find (a 680 MB stored zip whose
        // tar changed, level 1: 819,642 -> 122,180 bytes).
        match found {
            Some((len, p)) if self.base.get(scaled..).is_none_or(|b| match_len(b, rest) <= len) => p,
            _ => scaled,
        }
    }

    /// Positions the target index of a segment of `len` bytes is sized for.
    fn target_span(&self, cfg: Config, len: usize) -> usize {
        let indexed = if cfg.target_edge > len {
            len
        } else {
            (len / TARGET_SPAN_DIV).max((len / 4).min(TARGET_SPAN_SMALL))
        };
        indexed.min(self.changed + TARGET_SPAN_SLACK)
    }

    /// The base index's step for [`Parser::dead_end`], 0 where the level parses greedily or scans,
    /// and under level 6 ([`Config::approx_priced`] or [`Config::fallback`] without
    /// [`Shared::stretch_high`]): there its own trials made a lost copy cost a package's delta
    /// 2.7%. At levels 4 and 5 the rule runs in every body, consulting the indexes their parse
    /// also searches (hist H3: 57 packages encode 0.80x for +0.014% size at the median, +0.19%
    /// at worst; text, fonts and Office identical). Research `NDT_STRETCH=0`: never; `2`:
    /// everywhere, level 6 too.
    fn stretch_step(&self, cfg: Config) -> usize {
        let on = match crate::tune::get("STRETCH", 1) {
            0 => false,
            1 => self.stretch_high || !cfg.approx_priced && !cfg.fallback,
            _ => true,
        };
        if cfg.greedy || cfg.scan || !on { 0 } else { self.index_step.max(1) }
    }

    /// The optimal or greedy parser for the segment `new`, which begins at `start` in the new
    /// data, with the base cursor starting at `cursor`.
    fn parser<'s>(&'s self, new: &'s [u8], start: usize, cursor: usize, cfg: Config) -> Parser<'s> {
        let base = self.base;
        let target_span = self.target_span(cfg, new.len());
        let coder = (!cfg.fast_prices()).then(|| {
            let models = self.parse_models(cfg, new);
            let mut c = Box::new(Coder {
                model: PricedModel::new(),
                enc: Encoder::new(inline_header(models, 16 + new.len() / 8)),
            });
            c.model.set_up(models, base, new.len());
            if !cfg.greedy {
                c.model.seed_encoder_literals(base);
            }
            c
        });
        Parser {
            base,
            new,
            coder,
            dead: (self.stretch_step(cfg), 1 << crate::tune::get("STRETCHLOG", STRETCH_LOG), Vec::new(), crate::tune::get("STRETCHALL", usize::from(self.stretch_high)) == 1),
            st: State::at(cursor),
            base_index: &self.base_index,
            long_index: self.long_index.as_ref(),
            // Machine code repeats few strings at many places: one way finds as much.
            target_index: TargetIndex::new(
                target_span,
                if cfg.scan { 1 } else { cfg.target_ways },
                new.len(),
                cfg.index_bits(),
            ),
            long_target: cfg
                .long_target
                .then(|| Index::new(target_span, LONG_TARGET_WAYS, new.len(), cfg.index_bits())),
            costs: Vec::new(),
            links: Vec::new(),
            states: Vec::new(),
            cands: Vec::new(),
            runs: Default::default(),
            path: Vec::new(),
            sa: self.sa.as_ref().map(Sa::get),
            sa_buf: core::cell::RefCell::new(Vec::new()),
            cfg,
            misses: 0,
            returns: (1, 1),
            block_start: 0,
            ops: Vec::new(),
            offset: start,
            full_len: self.new_len,
            abandon: self.abandon.as_ref(),
            prefix: self.prefix,
            suffix: self.suffix,
            near: self
                .touch
                .map(|(dense, far)| Near::new(base, dense, far, self.changed.min(new.len()), self.base_index.tagged())),
            approx_min: 0,
            inexact: false,
            followed: false,
            approx_checked: (usize::MAX, 0),
            op_cost: cfg.copy_price,
            rep_enough: cfg.rep_enough,
            code: &self.x86,
            targets: self.x86_targets,
            image: if crate::tune::get("PTRRUN", 1) == 1 {
                crate::filter::pe_image(self.base).unwrap_or((0, 0))
            } else {
                (0, 0)
            },
            field_min: if self.x86.is_empty() { 0 } else { cfg.field_runs },
            good: if self.new_len <= GOOD_MAX_LEN && self.looks_textual(new) {
                cfg.good
            } else {
                0
            },
            begin: 0,
            words: Vec::new(),
            dict: cfg.words && self.looks_textual(new),
        }
    }

    /// Encodes the segment `new`, which begins at `start` in the new data, on its own, with
    /// the base cursor starting at `cursor`.
    #[cfg_attr(not(feature = "std"), allow(dead_code))] // streams (std) only
    pub(crate) fn encode_segment(
        &self,
        new: &[u8],
        start: usize,
        cursor: usize,
    ) -> (Vec<u8>, Layout) {
        let _samples = crate::model::cache_samples(self.cfg.text_order2 && self.cfg.cm);
        let (ops, cfg, inline) = self.parse(new, start, cursor);
        if self.abandoned() {
            return (Vec::new(), Layout::Fast);
        }
        self.code_ops(new, &ops, cursor, cfg, inline, true)
    }

    /// [`Shared::encode_segment`] of all of `new`, the same coding, with its modelled decoding
    /// time (beyond the delta's start), by which the bodies of the levels below are weighed
    /// ([`Config::chosen_body`]; research `NDT_BODYCAP=0`: no time, no extra work).
    pub(crate) fn encode_whole(&self, new: &[u8]) -> Coding {
        let _samples = crate::model::cache_samples(self.cfg.text_order2 && self.cfg.cm);
        let (ops, cfg, inline) = self.parse(new, 0, 0);
        if self.abandoned() {
            return ((Vec::new(), Layout::Fast), None);
        }
        let priced = crate::tune::get("BODYCAP", 1) != 0;
        let (coding, timed) = self.code_ops_priced(new, &ops, 0, cfg, inline, (true, priced), self.threads);
        // The fastest level's parse of binary data written as level 0 writes its own: the fast
        // layout's static tables cost more than they save on small deltas and on literals that
        // do not compress (fonts' small edits: 61 bytes where level 0 writes 27). Only where it
        // can be smaller: its operations' lengths and literal bytes, a bound below its size,
        // under this coding's (writing it compares every copied byte with the base). Not text:
        // never smaller there (300 tuning pairs). Research (an option with an encode cost: fonts
        // +2.7% at level 1): `NDT_KEEPRAW=1`.
        if self.keep_alternatives && cfg.greedy && !self.looks_textual(new) && crate::tune::get("KEEPRAW", 0) == 1 {
            let least: usize = 2 + ops.iter().map(|&(src, len)| crate::raw::op_len(len) + if src.is_none() { len } else { 0 }).sum::<usize>();
            if least < coding.0.len() {
                let raw = crate::raw::encode(self.base, new, &[(0, plain_ops(ops.clone()))], (self.prefix, self.suffix));
                *self.raw_alternative.lock() = Some(raw);
            }
        }
        // The coding without its approximate copies (faster, larger) is a finished delta too:
        // the level chain keeps it where its cap refuses this one for a faster lower body.
        if let Some(Timed { without: Some(without), .. }) = &timed
            && self.keep_alternatives
            && crate::tune::get("KEEPWITHOUT", 1) == 1
        {
            self.alternatives.lock().push(without.clone());
        }
        (coding, timed.map(|t| t.time))
    }

    /// [`Shared::encode_segment`] and its modelled decoding time (beyond the delta's start)
    /// where the level prices joining.
    pub(crate) fn encode_segment_timed(&self, new: &[u8], start: usize, cursor: usize) -> Coding {
        let _samples = crate::model::cache_samples(self.cfg.text_order2 && self.cfg.cm);
        let (ops, cfg, inline) = self.parse(new, start, cursor);
        if self.abandoned() {
            return ((Vec::new(), Layout::Fast), None);
        }
        let (coding, timed) = self.code_ops_priced(new, &ops, cursor, cfg, inline, (true, cfg.price_joins), self.threads);
        (coding, timed.map(|t| t.time))
    }

    /// Makes parses give up once they hold more than `ABANDON_OPS` operations or
    /// `ABANDON_LITERALS` literals: for a first, near-only try whose result is kept only if
    /// tiny.
    pub(crate) fn with_abandon(mut self) -> Self {
        self.abandon = Some(core::sync::atomic::AtomicBool::new(false));
        self
    }

    /// Whether the level's cap refused an approximate coding smaller than the one kept, for
    /// its decoding time: where the level codes only its own body, the level below's is then
    /// coded too (`encode_at_least_as_small`).
    pub(crate) fn over_cap(&self) -> bool {
        self.over_cap.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Whether this body, coded for a higher level ([`Config::fallback`]), kept a layout its own
    /// level's price refuses: then it is not the delta its level keeps, which a higher level
    /// never refuses for its decoding time ([`Config::chosen_body_with`]).
    pub(crate) fn unpriced(&self) -> bool {
        self.unpriced.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// Whether a parse gave up (see [`Shared::with_abandon`]).
    pub(crate) fn abandoned(&self) -> bool {
        self.abandon
            .as_ref()
            .is_some_and(|a| a.load(core::sync::atomic::Ordering::Relaxed))
    }

    /// [`looks_textual`] for `new` if known already.
    fn known_textual(&self, new: &[u8]) -> Option<bool> {
        if self.cfg.text {
            return Some(true);
        }
        self.textual.filter(|_| new.len() == self.new_len)
    }

    /// [`looks_textual`] for `new`, a segment of the new data, known already if it is all
    /// of it.
    pub(crate) fn looks_textual(&self, new: &[u8]) -> bool {
        match self.textual {
            Some(textual) if new.len() == self.new_len => textual,
            _ => self.cfg.text || looks_textual(new),
        }
    }

    /// The settings for `new`: the static tables were fitted to text; on machine code and
    /// other binary data they misprice the parse, so that is priced with the adaptive model.
    fn config_for(&self, new: &[u8]) -> Config {
        let mut cfg = self.cfg;
        if (cfg.fast || cfg.long_target) && !cfg.greedy && !self.looks_textual(new) {
            cfg.fast = false;
            // Machine code repeats few long strings, and the index slowed its parse by 15-20%.
            cfg.long_target = false;
        }
        // The adaptive prices of binary data need no copy surcharge (level 2 bigcorpus
        // binaries +1.15% with it, fonts +0.94%).
        if !self.looks_textual(new) {
            cfg.copy_price = 0;
        }
        // Text, not the text-like stretches of binary data (string tables; 11 of 30 executable
        // pairs at level 3 changed, +0.05% in total).
        if self.looks_textual(new) && self.textual != Some(false) {
            if cfg.text_rep_enough > 0 {
                cfg.rep_enough = cfg.text_rep_enough;
            }
        } else {
            cfg.target_back = false;
        }
        // In binary data, text-like segments (string tables, scripts) are scanned too: the
        // text parse took twice as long, for 1% less.
        cfg.scan = cfg.scan && (self.binary || !self.looks_textual(new));
        // Binary data that the base matches nowhere and that looks random (compressed or
        // encrypted): the optimal parse searched at every position, as chance matches of the
        // repeats reset its skipping (50 MB of random data at level 3: 2.3 s on 8 threads,
        // 15.8 s on one). Level 5 parses such data up to `RANDOM_PARSED_MAX` anyway: it
        // keeps a few percent of structure (a PNG of level 9 deflate output 5% smaller).
        if !cfg.greedy
            && !cfg.scan
            && (!cfg.mixes_literals() || new.len() > cfg.stream_maxima().2)
            && !self.looks_textual(new)
            && self.unmatched_reaches(new, crate::tune::get("UNMATCHEDGREEDY", UNMATCHED_GREEDY))
            && looks_random(new)
        {
            cfg.scan = true;
        }
        if usize::from(cfg.random_skip_max) != cfg.skip_max && self.new_len >= RANDOM_SKIP_MIN && !self.looks_textual(new) && looks_random(new) {
            cfg.skip_max = usize::from(cfg.random_skip_max);
        }
        if cfg.structured_nice > cfg.nice
            && self.looks_textual(new)
            && structured_share(new) >= STRUCTURED_SHARE
        {
            cfg.nice = cfg.structured_nice;
        }
        cfg
    }

    /// Parses `new` (output position `start`, starting cursor `cursor`): its operations, the
    /// settings used, and the inline coding of them if the parser produced it as it went.
    /// The operations of one parse of all of `new` from base cursor `cursor`, for level 0.
    pub(crate) fn raw_ops(&self, new: &[u8], start: usize, cursor: usize) -> Ops {
        plain_ops(self.parse(new, start, cursor).0)
    }

    /// The optimal parse of `upto[begin..]`, copying also from `upto[..begin]` (the window
    /// just before, `WINDOW_PREFIX` bytes of it, indexed first, and sparsely what is before
    /// that). Positions are those of `upto`.
    fn parse_after(&self, upto: &[u8], begin: usize, cursor: usize) -> (Ops, Config) {
        let cfg = self.config_for(&upto[begin..]);
        #[cfg(feature = "research")]
        if crate::sync::env("NDPREFIX") {
            eprintln!("parse_after: {begin}..{} scan {} greedy {}", upto.len(), cfg.scan, cfg.greedy);
        }
        // The scan starts at the beginning of its data: a window it parses (binary or
        // random-looking) does without the data before it.
        if cfg.scan || (cfg.greedy && crate::tune::get("GREEDYAFTER", 1) == 0) {
            let (ops, cfg, _) = self.parse(&upto[begin..], begin, cursor);
            return (ops, cfg);
        }
        let mut parser = self.parser(upto, 0, cursor, cfg);
        parser.begin = begin;
        if cfg.greedy {
            // The greedy parser's target index holds every position it passed; the window's
            // holds the new data just before it too.
            let near = begin.saturating_sub(crate::tune::get("GREEDYPREFIX", GREEDY_PREFIX));
            let stride = (near / GREEDY_FAR_POSITIONS).max(crate::tune::get("GREEDYFAR", GREEDY_FAR_STRIDE).max(1));
            for p in (0..near).step_by(stride) {
                parser.target_index.insert(upto, p);
            }
            for p in near..begin {
                parser.target_index.insert(upto, p);
            }
            parser.run();
            parser.give_model();
            return (core::mem::take(&mut parser.ops), cfg);
        }
        // As the window's own parse: without them the prefixed windows of heavily changed
        // ARM64 programs came out 9-13% larger than their segments and never won.
        if self.approximate_runs(&upto[begin..], cfg) {
            parser.approx_min = cfg.approximate_runs;
        }
        // The new data before that, sparsely, in the long-string index: repeats further back
        // (a 49 MB JSON from a 3 MB one: −10%).
        let near = begin.saturating_sub(WINDOW_PREFIX);
        let stride = (near / FAR_PREFIX_POSITIONS).max(FAR_PREFIX_STRIDE);
        if let Some(t) = parser.long_target.as_mut() {
            for p in (0..near).step_by(stride) {
                t.insert(upto, p);
            }
        }
        // The new data just before: every position in the target index, every `LONG_STRIDE`th
        // in the long-string one, as the base's long index has them. That index only has to
        // find long repeats the short one loses among common strings, and indexing all of them
        // was most of the prefill (fair12-14 text of 2-22 MB, prefixed windows forced at levels
        // 2-3 on two threads, 197 parses: 22% fewer instructions where under a tenth of the
        // samples are unmatched, 3.5% above; sizes median 1.0000, p10-p90 0.997-1.002).
        for p in near..begin {
            parser.target_index.insert(upto, p);
        }
        if let Some(t) = parser.long_target.as_mut() {
            for p in (near..begin).step_by(LONG_STRIDE) {
                t.insert(upto, p);
            }
        }
        parser.run();
        parser.give_model();
        let mut cfg = cfg;
        cfg.approx_parse = parser.inexact;
        cfg.approx_copies = parser.followed;
        (core::mem::take(&mut parser.ops), cfg)
    }

    /// Whether the parse of `new` with `cfg` takes approximate runs: heavily changed binary
    /// data, where they spare the parse most of the work.
    fn approximate_runs(&self, new: &[u8], cfg: Config) -> bool {
        cfg.approximate_runs > 0
            && !cfg.fast
            && !cfg.greedy
            && !cfg.scan
            && self.x86.is_empty()
            && !self.looks_textual(new)
            && self.unmatched_reaches(new, HEAVY_CHANGE_UNMATCHED)
    }

    fn parse(&self, new: &[u8], start: usize, cursor: usize) -> (Ops, Config, Option<Vec<u8>>) {
        let cfg = self.config_for(new);
        let Some(memo) = self.memo else { return self.parse_with(new, start, cursor, cfg) };
        let key = ParseKey::of(self, cfg, new, start, cursor);
        if let Some((ops, (inexact, followed), inline)) = memo.find(&key) {
            return (ops, Config { approx_parse: inexact, approx_copies: followed, ..cfg }, inline);
        }
        let parsed = self.parse_with(new, start, cursor, cfg);
        if !self.abandoned() {
            memo.keep(&key, &parsed);
        }
        parsed
    }

    /// [`Shared::parse`] itself, at `cfg` ([`Shared::config_for`]).
    fn parse_with(&self, new: &[u8], start: usize, cursor: usize, mut cfg: Config) -> (Ops, Config, Option<Vec<u8>>) {
        let mut parser = self.parser(new, start, cursor, cfg);
        if self.approximate_runs(new, cfg) {
            parser.approx_min = cfg.approximate_runs;
        }
        #[cfg(feature = "research")]
        let _ = crate::rc::cost::take();
        parser.run();
        #[cfg(feature = "research")]
        if crate::sync::env("NDCOST") {
            let b = crate::rc::cost::take();
            eprintln!(
                "cost bytes: copy flags {:.0} source {:.0} distances {:.0} lengths {:.0} literals {:.0}",
                b[0] / 8.0, b[1] / 8.0, b[2] / 8.0, b[3] / 8.0, b[4] / 8.0
            );
        }
        cfg.approx_parse = parser.inexact;
        cfg.approx_copies = parser.followed;
        #[cfg(feature = "research")]
        if crate::sync::env("NDTRAIN") {
            let mut probs = Vec::new();
            if let Some(c) = parser.coder.as_deref_mut() {
                c.model.visit(&mut |p| probs.push(*p));
            }
            stats::record_probs(&probs);
        }
        let ops = core::mem::take(&mut parser.ops);
        #[cfg(feature = "research")]
        if crate::sync::env("NDOPS") {
            stats::dump_ops(new, &ops, cursor);
        }
        // The greedy parser and those priced with the static tables do not code as they go.
        let header = inline_header(self.parse_models(cfg, new), 0).len();
        let inline = parser.coder.take().and_then(|mut c| {
            if lent() {
                give_lit(c.model.take_lit());
            }
            (!cfg.greedy && !cfg.approx_parse).then(|| c.enc.finish(header))
        });
        #[cfg(feature = "research")]
        if crate::sync::env("NDSPLIT") && !cfg.approx_parse {
            let (a, b) = split_sizes(self.base, new, &ops, cursor, self.parse_models(cfg, new));
            eprintln!("split: inline {} ops {a} literals {b} = {}", inline.as_ref().map_or(0, Vec::len), a + b);
        }
        (ops, cfg, inline)
    }

    /// Parses the windows of `new` that start at `starts` in parallel, then codes them both
    /// as independent segments and as one stream, whose model keeps learning across them. The
    /// stream skips approximate copies: racing their variants over all of the data on one
    /// thread cost a third more encode time.
    pub(crate) fn encode_windows(
        &self,
        new: &[u8],
        starts: &[usize],
        cursors: &[usize],
        threads: usize,
    ) -> Windows {
        let (separate, first) = self.encode_separate_windows(new, starts, cursors, threads);
        let segmented: usize = separate.segments.iter().map(|s| s.0.len()).sum();
        let (joined_time, segments_time) = separate.times;
        let parallel = starts.len() > crate::SEGMENTS_PER_THREAD;
        let (wj, ws) = self.join_weights(new, joined_time, segments_time, parallel);
        let (apart, apart_time) = if separate.joined.0.len() as u128 * wj <= segmented as u128 * ws {
            (separate.joined.0.len(), joined_time)
        } else {
            (segmented, segments_time)
        };
        // Small edits gain nothing from it: only where much of the new data is new.
        if !self.text_window_prefix()
            || separate.segments.is_empty()
            || apart * PREFIX_NEW_SHARE < new.len()
        {
            return separate;
        }
        // The first window sees no data before it: its parse apart is the same.
        let kept = [first.as_ref().map(|(ops, cfg)| (ops, *cfg))];
        let Some((joined, time)) = self.prefixed_windows(new, starts, cursors, threads, &kept) else {
            return Windows {
                joined: (Vec::new(), Layout::Fast),
                segments: Vec::new(),
                times: (None, None),
            };
        };
        #[cfg(feature = "research")]
        if crate::sync::env("NDPREFIX") {
            eprintln!("prefix: apart {apart} with prefix {}", joined.0.len());
        }
        // It decodes on one thread: kept only where much smaller, unless the windows
        // apart would decode on one thread too.
        let gain = if starts.len() <= crate::SEGMENTS_PER_THREAD { 100 } else { PREFIX_GAIN };
        let (wp, wa) = self.join_weights(new, time, apart_time, parallel);
        if (joined.0.len() * 100) as u128 * wp <= (apart * gain) as u128 * wa {
            return Windows {
                joined,
                segments: Vec::new(),
                times: (time, None),
            };
        }
        separate
    }

    /// Weights for a joined stream's size (decoding in `joined` modelled cycles beyond the
    /// delta's start) and that of the segments it replaces (in `segments`) where the level
    /// prices joining (`Config::price_joins`): as every other level 3 choice, each size times
    /// `1 + (s - 1) / slowdown_price`, `s` its slowdown over the faster one; else (or without
    /// both times) the sizes alone. Segments that decode on several threads (`parallel`) are
    /// not charged for their time: only a joined stream decoding more slowly pays.
    #[cfg_attr(feature = "knobs", track_caller)]
    pub(crate) fn join_weights(&self, new: &[u8], joined: Option<u64>, segments: Option<u64>, parallel: bool) -> (u128, u128) {
        // Research (`NDT_NOJOIN=1`): the segments wherever a joined stream is weighed.
        #[cfg(feature = "knobs")]
        if crate::tune::get("NOJOIN", 0) == 1 {
            return (1, 0);
        }
        let cfg = self.config_for(new);
        let (Some(joined), Some(segments)) = (joined, segments) else {
            return (1, 1);
        };
        if !cfg.price_joins || cfg.slowdown_price == 0 {
            return (1, 1);
        }
        let start = (start_cost() + BASE_COST * self.base.len() as u64) / COST_SCALE;
        let segments = if parallel { segments.min(joined) } else { segments };
        // The decoding around the delta (a layer's) counts in both, for the cap and the price.
        let (joined, segments) = (joined + start + cfg.outer(), segments + start + cfg.outer());
        let price = cfg.slowdown_price as u64;
        let fastest = joined.min(segments);
        // Neither may decode more slowly than the cap allows.
        if !capped_at(5, cfg.slowdown_cap, true, joined, fastest) {
            return (1, 0);
        }
        if !capped_at(6, cfg.slowdown_cap, true, segments, fastest) {
            return (0, 1);
        }
        #[cfg(feature = "knobs")]
        if crate::tune::get("JOINPRINT", 0) == 1 {
            std::eprintln!("NDTJOIN {} {} joined {joined} segments {segments}", core::panic::Location::caller().line(), new.len());
        }
        (u128::from((price - 1) * fastest + joined), u128::from((price - 1) * fastest + segments))
    }

    /// The windows of `new` starting at `starts`, parsed in parallel, each also copying from
    /// the new data before it, coded as one stream (None if the encode was abandoned), and its
    /// modelled decoding time where the level prices joining. A window with a parse in `kept`
    /// takes that one (a parse of the first window on its own is the same).
    pub(crate) fn prefixed_windows(
        &self,
        new: &[u8],
        starts: &[usize],
        cursors: &[usize],
        threads: usize,
        kept: &[Option<(&Ops, Config)>],
    ) -> Option<Coding> {
        let (ops, cfg) = self.prefixed_ops(new, starts, cursors, threads, kept)?;
        let (coding, timed) = self.code_ops_priced(new, &ops, 0, cfg, None, (false, cfg.price_joins), threads);
        Some((coding, timed.map(|t| t.time)))
    }

    /// Level 0's [`Shared::prefixed_windows`]: their operations from cursor 0, for writing raw.
    pub(crate) fn prefixed_raw_ops(&self, new: &[u8], starts: &[usize], cursors: &[usize], threads: usize) -> Option<Ops> {
        self.prefixed_ops(new, starts, cursors, threads, &[]).map(|(ops, _)| plain_ops(ops))
    }

    /// The parses of [`Shared::prefixed_windows`] as one stream's operations from cursor 0, and
    /// the settings to code them with.
    fn prefixed_ops(
        &self,
        new: &[u8],
        starts: &[usize],
        cursors: &[usize],
        threads: usize,
        kept: &[Option<(&Ops, Config)>],
    ) -> Option<(Ops, Config)> {
        let end = |k: usize| starts.get(k + 1).copied().unwrap_or(new.len());
        let parsed = crate::parallel(starts.len(), threads, |k| match kept.get(k).copied().flatten() {
            Some((ops, cfg)) => (ops.clone(), cfg),
            None => self.parse_after(&new[..end(k)], starts[k], cursors[k]),
        });
        if self.abandoned() {
            return None;
        }
        let windows: Vec<_> = parsed.iter().zip(cursors).map(|((ops, _), &cursor)| (&ops[..], cursor)).collect();
        let mut cfg = self.config_for(new);
        cfg.approx_parse = parsed.iter().any(|p| p.1.approx_parse);
        cfg.approx_copies = parsed.iter().any(|p| p.1.approx_copies);
        // The windows' op lists are dropped on return, before the joined ones are coded.
        Some((joined_ops(&windows, 0), cfg))
    }

    /// [`Shared::encode_windows`] with each window parsed on its own, and the first window's
    /// parse where the level may parse the windows again, each after the data before it.
    fn encode_separate_windows(
        &self,
        new: &[u8],
        starts: &[usize],
        cursors: &[usize],
        threads: usize,
    ) -> (Windows, Option<(Ops, Config)>) {
        let window = |k: usize| &new[starts[k]..starts.get(k + 1).copied().unwrap_or(new.len())];
        let parsed = crate::parallel(starts.len(), threads, |k| {
            self.parse(window(k), starts[k], cursors[k])
        });
        if self.abandoned() {
            let windows = Windows {
                joined: (Vec::new(), Layout::Fast),
                segments: Vec::new(),
                times: (None, None),
            };
            return (windows, None);
        }
        // Taken by the joined coding: one op list of all the new data less at the peak, while
        // the windows are coded too.
        let windows: Vec<_> = parsed.iter().zip(cursors).map(|((ops, _, _), &cursor)| (&ops[..], cursor)).collect();
        let joined: crate::sync::Lock<Option<Ops>> = crate::sync::Lock::new(Some(joined_ops(&windows, 0)));
        drop(windows);
        // Approximate copies in any window can only be coded as such.
        let mut joined_cfg = self.config_for(new);
        joined_cfg.approx_parse = parsed.iter().any(|p| p.1.approx_parse);
        joined_cfg.approx_copies = parsed.iter().any(|p| p.1.approx_copies);
        let parsed: Vec<_> = parsed
            .into_iter()
            .map(|p| crate::sync::Lock::new(Some(p)))
            .collect();
        let first = crate::sync::Lock::new(None);
        // The joined coding takes longest, so it goes first (on one thread: the segments' codings
        // take the others).
        let codings = crate::parallel(starts.len() + 1, threads, |k| {
            if k == 0 {
                let ops = joined.lock().take().unwrap_or_default();
                return self.code_ops_priced(new, &ops, 0, joined_cfg, None, (false, joined_cfg.price_joins), 1);
            }
            let taken = parsed[k - 1]
                .lock()
                .take();
            let (ops, cfg, inline) =
                taken.unwrap_or_else(|| self.parse(window(k - 1), starts[k - 1], cursors[k - 1]));
            let coded = self.code_ops_timed(window(k - 1), &ops, cursors[k - 1], cfg, inline, true);
            if k == 1 && self.text_window_prefix() {
                *first.lock() = Some((ops, cfg));
            }
            coded
        });
        let (mut codings, mut timed): (Vec<_>, Vec<_>) = codings.into_iter().unzip();
        let mut segments = codings.split_off(1);
        let joined = codings.remove(0);
        let joined_time = timed.remove(0).map(|t| t.time);
        let mut segments_time = None;
        if joined_cfg.slowdown_price > 0 {
            let price = (joined_cfg.slowdown_price, joined_cfg.slowdown_cap, joined_cfg.outer());
            segments_time = price_segments(&mut segments, timed, price, self.base.len());
        }
        let windows = Windows {
            joined,
            segments,
            times: (joined_time, segments_time),
        };
        (windows, first.lock().take())
    }

    /// Parses the segments of `new` (every `segment` bytes, each from its cursor in `cursors`)
    /// in parallel.
    pub(crate) fn parse_segments(&self, new: &[u8], segment: usize, cursors: &[usize], threads: usize) -> Vec<Parsed> {
        crate::parallel(cursors.len(), threads, |k| {
            let window = &new[k * segment..((k + 1) * segment).min(new.len())];
            let (ops, cfg, inline) = self.parse(window, k * segment, cursors[k]);
            (ops, cfg, crate::sync::Lock::new(inline))
        })
    }

    /// Codes the segments of `new` (every `segment` bytes) from their parses `parsed` in
    /// parallel. If their codings are small on average, consecutive segments are joined into
    /// groups of `1 << shift` and coded again from the same parse; returns the codings, the
    /// shift and the cursor each coding starts from.
    pub(crate) fn encode_segments(
        &self,
        new: &[u8],
        segment: usize,
        cursors: &[usize],
        threads: usize,
        parsed: &[Parsed],
    ) -> Segments {
        let count = cursors.len();
        let window =
            |k: usize, g: usize| &new[k * g * segment..((k + 1) * g * segment).min(new.len())];
        if self.abandoned() {
            let empty = cursors.iter().map(|&c| (Vec::new(), Layout::Fast, c, 1)).collect();
            return (empty, 0, None);
        }
        let (segments, timed): (Vec<_>, Vec<_>) = crate::parallel(count, threads, |k| {
            let (ops, cfg, inline) = &parsed[k];
            let inline = inline
                .lock()
                .take();
            self.code_ops_timed(window(k, 1), ops, cursors[k], *cfg, inline, true)
        })
        .into_iter()
        .unzip();
        let cfg = self.config_for(new);
        let price = (cfg.slowdown_price, cfg.slowdown_cap, cfg.outer());
        let priced = |mut parts: Vec<Part>, timed: Vec<Option<Timed>>, shift: u32| -> Segments {
            if price.0 == 0 {
                return (parts, shift, None);
            }
            let mut codings: Vec<_> = parts.iter_mut().map(|p| (core::mem::take(&mut p.0), p.1)).collect();
            let time = price_segments(&mut codings, timed, price, self.base.len());
            for (part, (body, layout)) in parts.iter_mut().zip(codings) {
                (part.0, part.1) = (body, layout);
            }
            (parts, shift, time)
        };
        let total: usize = segments.iter().map(|s| s.0.len()).sum();
        let small = total < JOIN_SEGMENTS_BELOW * count;
        let big = (count / crate::tune::get("JOINGROUPS", JOIN_GROUPS)).max(1).ilog2();
        let alone = |segments: Vec<(Vec<u8>, Layout)>| -> Vec<Part> {
            segments
                .into_iter()
                .zip(cursors)
                .map(|((body, layout), &cursor)| (body, layout, cursor, 1))
                .collect()
        };
        if count < 2 || (!small && big == 0) {
            return priced(alone(segments), timed, 0);
        }
        let shift = if small {
            let per = (total / count).max(1);
            JOIN_SEGMENTS_TARGET.div_ceil(per).next_power_of_two().ilog2().max(big)
        } else {
            big
        }
        .min(count.next_power_of_two().ilog2());
        let g = 1usize << shift;
        let groups = count.div_ceil(g);
        let (joined, joined_timed): (Vec<_>, Vec<_>) = crate::parallel(groups, threads, |k| {
            let range = k * g..((k + 1) * g).min(count);
            let windows: Vec<_> = range.clone().map(|j| (&parsed[j].0[..], cursors[j])).collect();
            let mut cfg = self.config_for(window(k, g));
            cfg.approx_parse = range.clone().any(|j| parsed[j].1.approx_parse);
            cfg.approx_copies = range.clone().any(|j| parsed[j].1.approx_copies);
            let cursor = cursors[range.start];
            let ops = joined_ops(&windows, cursor);
            self.code_ops_timed(window(k, g), &ops, cursor, cfg, None, true)
        })
        .into_iter()
        .unzip();
        if small {
            // Small deltas: all segments joined alike, the table's segment size larger.
            let joined_total: usize = joined.iter().map(|s| s.0.len()).sum();
            return if joined_total < total {
                let parts = joined
                    .into_iter()
                    .enumerate()
                    .map(|(k, (body, layout))| (body, layout, cursors[k * g], 1))
                    .collect();
                priced(parts, joined_timed, shift)
            } else {
                priced(alone(segments), timed, 0)
            };
        }
        // Large deltas: each group of segments coded as one stream where that is smaller.
        let (mut parts, mut parts_timed) = (Vec::with_capacity(count), Vec::with_capacity(count));
        let mut segments = segments.into_iter().zip(timed);
        for (k, ((body, layout), group_timed)) in joined.into_iter().zip(joined_timed).enumerate() {
            let range = k * g..((k + 1) * g).min(count);
            let alone: Vec<_> = segments.by_ref().take(range.len()).collect();
            let apart: usize = alone.iter().map(|s| s.0.0.len() + JOINED_ENTRY).sum();
            if range.len() > 1 && body.len() + JOINED_ENTRY < apart {
                parts.push((body, layout, cursors[range.start], range.len()));
                parts_timed.push(group_timed);
            } else {
                for (((body, layout), t), &cursor) in alone.into_iter().zip(&cursors[range]) {
                    parts.push((body, layout, cursor, 1));
                    parts_timed.push(t);
                }
            }
        }
        priced(parts, parts_timed, 0)
    }

    /// The smallest coding of `ops` for `new`; `inline` is their inline coding if already made
    /// (by the parser, whose model mixes binary literals if `cfg` lets it for `new`). Binary
    /// data at the levels that allow the mixed literal model is coded both with and without
    /// it.
    #[cfg_attr(not(feature = "std"), allow(dead_code))] // streams (std) only
    fn code_ops(
        &self,
        new: &[u8],
        ops: &[(Option<Src>, usize)],
        cursor: usize,
        cfg: Config,
        inline: Option<Vec<u8>>,
        try_approximate: bool,
    ) -> (Vec<u8>, Layout) {
        self.code_ops_timed(new, ops, cursor, cfg, inline, try_approximate).0
    }

    /// [`Shared::code_ops`] and, for a segment of the delta, what [`price_segments`] needs. A
    /// coding of all of the new data uses the encode's threads.
    fn code_ops_timed(
        &self,
        new: &[u8],
        ops: &[(Option<Src>, usize)],
        cursor: usize,
        cfg: Config,
        inline: Option<Vec<u8>>,
        try_approximate: bool,
    ) -> Coded {
        let priced = try_approximate && cfg.slowdown_price > 0 && new.len() != self.new_len;
        let threads = if new.len() == self.new_len { self.threads } else { 1 };
        self.code_ops_priced(new, ops, cursor, cfg, inline, (try_approximate, priced), threads)
    }

    /// [`Shared::code_ops`] and, if `priced`, the coding's [`Timed`]; the fast layout's on up
    /// to `threads` threads.
    #[allow(clippy::too_many_arguments)]
    fn code_ops_priced(
        &self,
        new: &[u8],
        ops: &[(Option<Src>, usize)],
        cursor: usize,
        cfg: Config,
        inline: Option<Vec<u8>>,
        (try_approximate, priced): (bool, bool),
        threads: usize,
    ) -> Coded {
        let models = self.inline_models(cfg, new);
        let (coding, timed) = if models.mixed {
            self.code_ops_mixed(new, ops, cursor, cfg, inline, (try_approximate, threads), models)
        } else {
            self.code_ops_with(new, ops, cursor, cfg, inline, (try_approximate, threads), models)
        };
        if !priced {
            return (coding, None);
        }
        let timed = timed.unwrap_or_else(|| Timed {
            time: Work::coded(ops, (self.base, new), &coding, models).segment_cost(coding.0.len()),
            without: None,
        });
        (coding, Some(timed))
    }

    /// [`Shared::code_ops_with`] for the mixed literal model `models`: binary data is coded
    /// also without it.
    #[allow(clippy::too_many_arguments)]
    fn code_ops_mixed(
        &self,
        new: &[u8],
        ops: &[(Option<Src>, usize)],
        cursor: usize,
        cfg: Config,
        inline: Option<Vec<u8>>,
        (try_approximate, threads): (bool, usize),
        models: InlineModels,
    ) -> Coded {
        // A parse priced with the mixed model codes smaller with it (L5: same sizes, 3–5% less
        // encode time without the race). Text is also coded without it: mixing decodes more
        // slowly, and keeps only where smaller and within the level's cap. Binary data parsed
        // for the mixed models (much of it new, [`Shared::parses_mixed`]) is not: its mixed
        // coding, at level 6 with context mixing, is taken as coded, neither capped nor weighed
        // against the plain one, whatever its decoding time (level 6 is the smallest level, user
        // decision D9 2026-11-19; weighing it costs 15-29% more encode, LOG 2026-11-19 L6-PRICE).
        let textual = self.looks_textual(new);
        if self.parses_mixed(cfg, new) && !textual {
            return self.code_ops_with(new, ops, cursor, cfg, inline, (try_approximate, threads), models);
        }
        let unmixed = InlineModels {
            mixed: false,
            order2: false,
            cm: false,
            ..models
        };
        let (for_mixed, for_plain) = if self.parses_mixed(cfg, new) {
            (inline, None)
        } else {
            (None, inline)
        };
        // The fast trial ([`Config::fast_trial`]) only on the coding without the mixed models:
        // level 4's coding of this parse, which a level's candidates then hold.
        let first = self.code_ops_with(new, ops, cursor, Config { fast_trial: false, ..cfg }, for_mixed, (try_approximate, threads), models);
        let plain = self.code_ops_with(new, ops, cursor, cfg, for_plain, (try_approximate, threads), unmixed);
        if plain.0.0.len() <= first.0.0.len() || crate::tune::get("NOMIX", 0) == 1 {
            return plain;
        }
        // Where the level caps decoding time, a mixed coding only within the cap of the
        // fastest candidate: the plain coding or either one without its approximate copies (a
        // segment: its own time, as `approximate` caps it).
        let whole = new.len() == self.new_len;
        let start = if whole { (start_cost() + BASE_COST * self.base.len() as u64) / COST_SCALE } else { 0 };
        let without = |t: &Timed| t.without.as_ref().map_or(t.time, |w| w.1.min(t.time));
        let fastest = match (&first.1, &plain.1) {
            (Some(timed), Some(plain_timed)) => Some(without(timed).min(without(plain_timed)) + start),
            _ => None,
        };
        let pays = |coded: &Coded| match (&coded.1, &plain.1, fastest) {
            (Some(timed), Some(plain_timed), Some(fastest)) => {
                let (time, plain_time) = (timed.time + start, plain_timed.time + start);
                let sizes = (coded.0.0.len(), plain.0.0.len());
                let outer = cfg.outer();
                let pays = !(cfg.mixed_priced && whole) || pays_for_time(cfg.slowdown_price, (sizes.0, time + outer), (sizes.1, plain_time + outer));
                cfg.capped(9, pays, time, fastest)
            }
            _ => true,
        };
        if pays(&first) {
            self.keep_alternative(new, cursor, plain);
            return first;
        }
        // A body coded for a higher level ([`Config::fallback`]) sets the mixed codings this
        // level's cap refused aside for the level chain, which weighs them within the higher
        // level's cap: level 6's level 5 body, where the fast trial made the plain coding faster
        // and level 5's cap then refused the mixed coding level 6's admits (tuning text at level 6:
        // 117 of 300 source pairs smaller, none larger; level 1-5 bodies are never fallbacks).
        let refused = cfg.fallback.then_some(first);
        // Context mixing decodes several times as slowly as the mixed models alone: where the
        // cap refuses it, the mixed coding without it (level 5's) is the next candidate.
        if models.cm {
            let mixed = self.code_ops_with(new, ops, cursor, cfg, None, (try_approximate, threads), InlineModels { cm: false, ..models });
            if mixed.0.0.len() < plain.0.0.len() && pays(&mixed) {
                self.keep_alternative(new, cursor, plain);
                if let Some(refused) = refused.filter(|r| r.0.0.len() < mixed.0.0.len()) {
                    self.keep_alternative(new, cursor, refused);
                }
                return mixed;
            }
            if cfg.fallback && mixed.0.0.len() < plain.0.0.len() {
                self.keep_alternative(new, cursor, mixed);
            }
        }
        if let Some(refused) = refused.filter(|r| r.0.0.len() < plain.0.0.len()) {
            self.keep_alternative(new, cursor, refused);
        }
        plain
    }

    /// Sets `coded` aside ([`Shared::alternatives`]) where it codes the whole new data and its
    /// decoding time is modelled: the coding the mixed one was kept over, which is smaller within
    /// the cap of a faster body of the level chain where that refuses the mixed one (level 5
    /// above level 4: the same parse, which level 4 codes so).
    fn keep_alternative(&self, new: &[u8], cursor: usize, coded: Coded) {
        if let ((coding, layout), Some(timed)) = coded
            && self.keep_alternatives
            && cursor == 0
            && new.len() == self.new_len
        {
            self.alternatives.lock().push(((coding, layout), timed.time));
        }
    }

    /// The same, with parses another body of the encode made or may reuse ([`ParseMemo`]).
    pub(crate) fn sharing_parses(mut self, memo: Option<&'a ParseMemo>) -> Self {
        self.memo = memo;
        self
    }

    /// The same, setting codings aside ([`Shared::alternatives`]): where the level chain weighs
    /// them (above the default level; below it they would only cost encode time).
    /// The same at levels 4 and 5 ([`Shared::stretch_high`]).
    pub(crate) fn stretching_high(mut self, on: bool) -> Self {
        self.stretch_high = on;
        self
    }

    pub(crate) fn keeping_alternatives(mut self) -> Self {
        self.keep_alternatives = true;
        self
    }

    /// The level 0 coding [`Shared::encode_whole`] set aside, if any (a whole delta).
    pub(crate) fn take_raw_alternative(&self) -> Option<Vec<u8>> {
        self.raw_alternative.lock().take()
    }

    /// The codings [`Shared::keep_alternative`] and [`Shared::encode_whole`] set aside.
    pub(crate) fn take_alternatives(&self) -> Vec<SetAside> {
        core::mem::take(&mut *self.alternatives.lock())
    }

    /// [`Shared::code_ops`] with the inline models `models`, the fast layout's on up to
    /// `threads` threads.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn code_ops_with(
        &self,
        new: &[u8],
        ops: &[(Option<Src>, usize)],
        cursor: usize,
        cfg: Config,
        inline: Option<Vec<u8>>,
        (try_approximate, threads): (bool, usize),
        models: InlineModels,
    ) -> Coded {
        let base = self.base;
        // Whether this coding is the whole delta (its times from the start), not a segment.
        let whole = new.len() == self.new_len;
        // Dictionary words are in the inline coding (where enough to pay for its models' 2 bytes)
        // and the fast layout; the others take them as literals. A coding without words is as it
        // was before there was a dictionary, so the parser's coding with one is not it.
        let (word_ops, plain) = (ops, without_words(ops));
        let ops = plain.as_deref().unwrap_or(ops);
        let soft = models.soft && crate::codec::soft_distances(word_ops, cursor, !models.exact_targets) >= FEW_SOFT;
        let models = InlineModels { soft, ..models };
        let with_words = InlineModels { words: models.words && word_count(word_ops) >= FEW_WORDS, ..models };
        let coder_models = self.parse_models(cfg, new);
        let inline = inline.filter(|_| (with_words.words || !coder_models.words) && soft == coder_models.soft);
        let models = InlineModels { words: false, ..models };
        // What the cap leaves out of a segment's modelled time: the start, which is the delta's.
        let start = if new.len() == self.new_len { 0 } else { (start_cost() + BASE_COST * base.len() as u64) / COST_SCALE };
        let outer = u64::try_from(u128::from(cfg.outer()) * new.len() as u128 / self.new_len.max(1) as u128).unwrap_or(u64::MAX);
        // `best`'s decoding work is that of `ops` in its layout unless given; decode time
        // weighs here only where this coding is the whole delta (a segment's own size and time
        // are not the delta's: `price_segments` weighs it for the delta).
        let approximate = |best: (Vec<u8>, Layout), work: Option<Work>, faster, quick| -> Chosen {
            let work = work.unwrap_or_else(|| Work::coded(ops, (base, new), &best, models));
            if !try_approximate {
                return (best, work, None);
            }
            let price = if new.len() == self.new_len { cfg.slowdown_price } else { 0 };
            approximate(
                base,
                new,
                ops,
                cursor,
                (best, work, Price { rate: price, faster, cap: capped_from(cfg, start), outer, fastest: None }),
                (quick, cfg.approx_search, cfg.approx_priced, self.known_textual(new)),
                (models, &self.over_cap),
            )
        };
        // An inline coding with other models is a separated layout of inline mode.
        let layout_of = |models: InlineModels| if models.plain() { Layout::Inline } else { Layout::Separated };
        let inline = || {
            let (ops, models) = if with_words.words { (word_ops, with_words) } else { (ops, models) };
            (inline.unwrap_or_else(|| encode_inline(base, new, ops, cursor, models)), layout_of(models))
        };
        let inline_layout = layout_of(models);
        let literals: usize = ops.iter().filter(|op| op.0.is_none()).map(|op| op.1).sum();
        // Level 2 codes binary data in the fast layout's approximate form, as level 1 does,
        // for decoding speed.
        // Also text-like stretches of binaries that the parse took approximately: in the
        // separated layout a joined group of caddy's (2 MB) decoded in 10% of all its time.
        if cfg.fast_slack == FAST_ALWAYS && (!self.looks_textual(new) || cfg.approx_parse) {
            return (scan_coding(base, new, ops, cursor, false, true), None);
        }
        // Research (`NDT_NOAPX=1`): no approximate copies anywhere, also here.
        if cfg.approx_parse && (literals * 2 >= new.len() || crate::tune::get("NOAPX", 0) == 1) {
            // Mostly literals (compressed data): approximate copies can only save on the copied
            // bytes, and the approximate coding codes literals and copy flags at a higher cost.
            // The runs become exact copies and literals, coded as exact parses are (zstd
            // packages at level 3: 152 of 152 segments 2.3-2.9% smaller so; 30 pairs -0.85%,
            // decoded 5x faster). Executables' segments are 0.1-23% literals.
            let exact = canonical_owned(exact_runs(base, new, &absolute_ops(ops, cursor)), cursor);
            let exact_cfg = Config { approx_parse: false, ..cfg };
            return self.code_ops_with(new, &exact, cursor, exact_cfg, None, (try_approximate, threads), models);
        }
        if cfg.approx_parse {
            // Approximate copies are all it can be coded as: as parsed, and chained along
            // their diagonals.
            let absolute = absolute_ops(ops, cursor);
            let mode = inline_flags(base, new, &absolute);
            // Without a size limit, never `None`.
            let plain = encode_approximate(base, new, ops, cursor, mode, (usize::MAX, None), models);
            let limit = plain.as_ref().map_or(0, |a| a.coded.len());
            let merged =
                merge_diagonals(base, new, &absolute, true, 1, MERGE_RECENT, MERGE_SIMILAR)
                    .and_then(|chained| machine_copies(base, new, &chained, cursor, limit, models));
            return merged.or(plain).map_or(((Vec::new(), Layout::Separated), None), |a| {
                let time = a.work.segment_cost(a.coded.len());
                ((a.coded, Layout::Separated), Some(Timed { time, without: None }))
            });
        }
        if cfg.scan || cfg.approx_copies {
            // Not the stream joined from text windows, which one thread codes and decodes.
            let scanned = scan_coding(base, new, ops, cursor, cfg.race && cfg.scan, false);
            // Compressed data keeps a few percent of structure that the mixed literal model
            // finds and the scan's order-0 literals do not (a PNG of level 9 deflate output
            // at level 5: stored 92,561, so coded 90,358; parsed optimally 87,998).
            if cfg.mixes_literals() && models.mixed && !cfg.approx_copies {
                let coded = encode_inline(base, new, ops, cursor, models);
                if coded.len() < scanned.0.len() {
                    return ((coded, inline_layout), None);
                }
            }
            return (scanned, None);
        }
        if cfg.fast_slack == FAST_ALWAYS && self.looks_textual(new) {
            return ((crate::fast::encode_smaller(base, new, word_ops, cursor, !cfg.greedy, threads).0, Layout::Fast), None);
        }
        if cfg.fast {
            // Static tables fit text; other data keeps the adaptive coder unless the fast
            // layout is nearly as small.
            // Clustered literal contexts from level 2: at level 1 their encoding time (+7%)
            // costs 1:1 updates more than their size (-0.9%) saves.
            let (fast, tables) = crate::fast::encode_smaller(base, new, word_ops, cursor, !cfg.greedy, threads);
            let fast_work = Work { tables, ..Work::of(ops, base.len(), new.len()).with_layout(CostLayout::Fast) };
            // The fastest level codes text in the fast layout only: the adaptive one was never
            // the quarter smaller it would have to be (2,330 tuning pairs of fair12-14 and 8
            // container pairs: the same deltas without trying it, 3-6% less encode time).
            // Separated codings (difference literals, approximate copies) must be 1/16 smaller
            // and pay for decoding more slowly ([`FAST_SLOWDOWN_PRICE`]), or (difference
            // literals) be smaller and decode 1/16 faster.
            if cfg.greedy {
                let faster = Some((fast.len(), fast_work.cost(fast.len())));
                return timed(approximate((fast, Layout::Fast), Some(fast_work), faster, true));
            }
            // Against the adaptive codings the other levels compare: the parser's inline one is
            // there already (a separated one alone came out 9% larger on a 3.5 MB script).
            let adaptive =
                inline_or_separated(base, new, ops, literals, cursor, inline());
            // Approximate copies must also pay for decoding more slowly than the fast layout.
            let faster = Some((fast.len(), fast_work.cost(fast.len())));
            let (adaptive, adaptive_work, passed) = approximate(adaptive, None, faster, cfg.greedy);
            let fast_len = fast.len();
            let wins = |other: usize| forced(3, fast_len <= other + other / 100 * usize::from(cfg.fast_slack) + FAST_SLACK_BYTES);
            if wins(adaptive.0.len()) {
                let time = fast_work.segment_cost(fast_len);
                return ((fast, Layout::Fast), Some(Timed { time, without: None }));
            }
            // Research (`NDT_CAPLAYOUT=1`): the adaptive layout too only within the cap of the
            // fast one ([`SLOWDOWN_CAP`]).
            if crate::tune::get("CAPLAYOUT", 0) == 1
                && let Some((cap, start)) = capped_from(cfg, start)
                && !capped_at(3, cap, true, adaptive_work.cost(adaptive.0.len()) - start, fast_work.cost(fast_len) - start)
            {
                let time = fast_work.segment_cost(fast_len);
                return ((fast, Layout::Fast), Some(Timed { time, without: None }));
            }
            // Beyond the slack, the adaptive layout also pays the level's price for its modelled
            // decoding time over the fast one's, as the level's other choices do
            // ([`pays_for_time`]): a whole delta on its times from the start, a segment on its own
            // (offered to `price_segments` as a segment's alternative, the fast coding changed which
            // other segments kept approximate copies within the delta's cap: 4 of 29 DEX pairs
            // changed, two decoded 2.7-3.8% more slowly). The slack stays a floor, so the price only
            // ever moves codings to the faster layout (alone it would take the adaptive one for
            // less than 3% where the start makes the times nearly equal). Size alone 3% beyond
            // the slack took the adaptive layout at up to 4.7x the decode instructions (a 22 MB JSON
            // 0->4 3.7% smaller); with the price 277 of 8,572 tuning pairs (fair12-14 text,
            // sample, chains, containers, executables, DEX) go fast: per-file median 1.0000 in every
            // category, those 6.1% larger (text totals +2.2..+3.6%), decoded in 0.65x the cycles
            // (none slower). Not in a lower level's body for a higher level, which keeps the
            // smallest (where the price would have refused it there, the body is not the one its
            // level keeps: [`Shared::unpriced`]). Research: `NDT_LAYOUTPRICE=0` (size alone).
            if crate::tune::get("LAYOUTPRICE", 1) == 1 && cfg.slowdown_price > 0 {
                let time = |len: usize, work: &Work| (if whole { work.cost(len) } else { work.segment_cost(len) }) + outer;
                let fast_time = time(fast_len, &fast_work);
                let pays = |len: usize, work: &Work| pays_for_time(cfg.slowdown_price, (len, time(len, work)), (fast_len, fast_time));
                if cfg.fallback {
                    if !pays(adaptive.0.len(), &adaptive_work) {
                        self.unpriced.store(true, core::sync::atomic::Ordering::Relaxed);
                    }
                } else if !pays(adaptive.0.len(), &adaptive_work) {
                    // Without approximate copies, the adaptive coding may still pay.
                    let (coding, work) = passed
                        .filter(|(other, work)| !wins(other.0.len()) && pays(other.0.len(), work))
                        .unwrap_or(((fast, Layout::Fast), fast_work));
                    return timed((coding, work, None));
                }
            }
            // Without approximate copies, the fast layout may have won.
            let passed = passed.map(|(other, work)| if wins(other.0.len()) { ((fast, Layout::Fast), fast_work) } else { (other, work) });
            return timed((adaptive, adaptive_work, passed));
        }
        if cfg.greedy && literals >= SEPARATE_ONLY_LITERALS {
            return (
                (encode_separated(base, new, ops, literals, cursor), Layout::Separated),
                None,
            );
        }
        let (inline, inline_layout) = inline();
        let separated = (literals >= SEPARATE_MIN_LITERALS).then(|| encode_separated(base, new, ops, literals, cursor));
        let best = match separated {
            Some(separated) if separated.len() <= inline.len() + inline.len() / 100 * usize::from(cfg.separate_slack) => (separated, Layout::Separated),
            _ => (inline, inline_layout),
        };
        let chosen = approximate(best, None, None, false);
        if cfg.fast_trial && chosen.0.0.len() <= FAST_TRIAL_MAX && self.looks_textual(new) {
            return fast_if_smaller((base, new), ops, word_ops, cursor, chosen);
        }
        timed(chosen)
    }
}

/// `chosen`, or the fast layout's coding of `word_ops` (`ops` with their dictionary words) where
/// smaller ([`Config::fast_trial`]).
fn fast_if_smaller((base, new): (&[u8], &[u8]), ops: &[(Option<Src>, usize)], word_ops: &[(Option<Src>, usize)], cursor: usize, chosen: Chosen) -> Coded {
    let (fast, tables) = crate::fast::encode_smaller(base, new, word_ops, cursor, true, 1);
    if fast.len() >= chosen.0.0.len() {
        return timed(chosen);
    }
    let work = Work { tables, ..Work::of(ops, base.len(), new.len()).with_layout(CostLayout::Fast) };
    let time = work.segment_cost(fast.len());
    ((fast, Layout::Fast), Some(Timed { time, without: None }))
}

/// Adaptive codings up to this size are also tried in the fast layout where the level asks for
/// it ([`Config::fast_trial`]). Its static tables cost nothing to learn: level 4's parse coded
/// so was smaller on 1,098 of 5,650 tuning pairs (fair12-14, histories), deltas under 100 bytes
/// 3.5% smaller in total, and none larger; all but 8 of those deltas were under 1 KiB, and the
/// 8 large ones (segments) saved 0.009% of their size.
const FAST_TRIAL_MAX: usize = 1 << 10;

/// Longest stretch between two copies on one base diagonal that [`merge_diagonals`] always
/// bridges.
const MERGE_GAP: usize = 32;

/// Longest stretch it bridges when at least half of the bytes along the diagonal match.
const MERGE_SIMILAR_GAP: usize = 1 << 16;

/// Percent of a stretch that must match along the diagonal for [`merge_diagonals`] to bridge
/// it beyond `MERGE_GAP`: in binary data, and in text.
const MERGE_SIMILAR: usize = 70;
const TEXT_MERGE_SIMILAR: usize = 90;

/// Base copies back [`merge_diagonals`] looks for one on the same diagonal.
const MERGE_RECENT: usize = 4;

/// The same for the cluster variants: an archive member's header may be built from several
/// copies from elsewhere before the member's content returns to the diagonal.
const MERGE_RECENT_RECORDS: usize = 32;

/// Merges that make [`merge_diagonals`] worth trying as a separate candidate.
const MIN_JOINS: usize = 8;

/// The fastest level does not look for approximate copies in deltas with fewer operations.
const QUICK_MIN_OPS: usize = 1024;

/// Approximate copies are tried only if chaining along diagonals removes at least one
/// operation in this many; at the fastest level, in `QUICK_CHAINED_SHARE`.
const CHAINED_SHARE: usize = 16;
const QUICK_CHAINED_SHARE: usize = 12;

/// How far [`extend_forward`] looks past the best extension found so far.
const EXTEND_SLACK: i64 = 512;

pub(crate) type Ops = Vec<(Option<Src>, usize)>;

/// The parses of one encode, kept for the other bodies of its level chain that parse alike:
/// level 5 codes level 4's body ([`Config::single`]) from its own parse where that is the
/// same parse. A parse depends on the settings [`ParseKey`] holds and on the shared indexes,
/// which those settings and the data determine, so a body finds only what it would parse
/// itself (exact). At most [`PARSE_MEMO_BYTES`] of operations are kept, each until a body
/// finds it: it is moved out then, not copied (a body that parses it again parses it itself).
pub(crate) struct ParseMemo(crate::sync::Lock<(usize, Vec<MemoEntry>)>);

type MemoEntry = (ParseKey, Ops, (bool, bool), Option<Vec<u8>>);

/// A parse a [`ParseMemo`] gives back: operations, the parse's (inexact, followed) flags, and its
/// inline coding.
type Remembered = (Ops, (bool, bool), Option<Vec<u8>>);

/// Operations a [`ParseMemo`] keeps at most (bytes).
const PARSE_MEMO_BYTES: usize = 64 << 20;

/// What a parse depends on: the settings of [`Shared::config_for`] without the three that no
/// parse reads (the decoding-time cap, the fast trial, and mixed literals, which enter only
/// through [`Shared::parses_mixed`] and the greedy setting of random data, both held), whether
/// it may give up early, and the segment.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ParseKey {
    cfg: Config,
    mixed: bool,
    abandons: bool,
    span: (usize, usize, usize),
}

impl ParseKey {
    fn of(shared: &Shared<'_>, cfg: Config, new: &[u8], start: usize, cursor: usize) -> Self {
        Self {
            cfg: Config { slowdown_cap: 0, fast_trial: false, mixed_literals: false, ..cfg },
            mixed: shared.parses_mixed(cfg, new),
            abandons: shared.abandon.is_some(),
            span: (start, cursor, new.len()),
        }
    }
}

impl ParseMemo {
    pub(crate) const fn new() -> Self {
        Self(crate::sync::Lock::new((0, Vec::new())))
    }

    fn find(&self, key: &ParseKey) -> Option<Remembered> {
        let mut kept = self.0.lock();
        let at = kept.1.iter().position(|e| e.0 == *key)?;
        let (_, ops, flags, inline) = kept.1.swap_remove(at);
        kept.0 -= memo_bytes(&ops, inline.as_ref());
        Some((ops, flags, inline))
    }

    fn keep(&self, key: &ParseKey, (ops, cfg, inline): &(Ops, Config, Option<Vec<u8>>)) {
        let bytes = memo_bytes(ops, inline.as_ref());
        let mut kept = self.0.lock();
        if kept.0 + bytes <= PARSE_MEMO_BYTES && !kept.1.iter().any(|e| e.0 == *key) {
            kept.0 += bytes;
            kept.1.push((*key, ops.clone(), (cfg.approx_parse, cfg.approx_copies), inline.clone()));
        }
    }
}

/// The bytes a [`ParseMemo`] counts for a parse's operations and inline coding.
fn memo_bytes(ops: &Ops, inline: Option<&Vec<u8>>) -> usize {
    ops.len() * size_of::<(Option<Src>, usize)>() + inline.map_or(0, Vec::len)
}

/// The two codings of windows parsed separately.
pub(crate) struct Windows {
    /// All operations as one stream.
    pub(crate) joined: (Vec<u8>, Layout),
    /// Each window's operations as an independent segment.
    pub(crate) segments: Vec<(Vec<u8>, Layout)>,
    /// Their modelled decoding times where the level prices joining ([`Shared::join_weights`]).
    pub(crate) times: (Option<u64>, Option<u64>),
}

/// The coding of one or more consecutive segments: body, layout, the cursor it starts from
/// and how many segments it covers.
pub(crate) type Part = (Vec<u8>, Layout, usize, usize);

/// Codings of segments, the shift by which the segments are larger than asked, and their
/// modelled decoding time where the level prices decoding time.
pub(crate) type Segments = (Vec<Part>, u32, Option<u64>);

/// A segment's parse: its operations, the settings used, and their inline coding if the
/// parser made it (taken by the first coding of them).
pub(crate) type Parsed = (Ops, Config, crate::sync::Lock<Option<Vec<u8>>>);

/// `ops` with every base source as an absolute `Src::Base` offset.
fn absolute_ops(ops: &[(Option<Src>, usize)], cursor: usize) -> Ops {
    let mut st = State::at(cursor);
    ops.iter()
        .map(|&(src, len)| match src {
            None => {
                st.push_literals(len);
                (None, len)
            }
            Some(src) => {
                let abs = st.base_offset(src).map_or(src, Src::Base);
                st.apply(src, len);
                (Some(abs), len)
            }
        })
        .collect()
}

/// Absolute operations with every base copy that differs from the base split into its
/// matching stretches of at least `MIN_BASE_COPY` bytes and literals between them.
fn exact_runs(base: &[u8], new: &[u8], absolute: &[(Option<Src>, usize)]) -> Ops {
    let mut out: Ops = Vec::with_capacity(absolute.len());
    let mut o = 0;
    for &(src, len) in absolute {
        let Some(Src::Base(q)) = src else {
            out.push((src, len));
            o += len;
            continue;
        };
        let (from, to) = (&base[q..q + len], &new[o..o + len]);
        let mut k = 0;
        while k < len {
            let run = match_len(&from[k..], &to[k..]);
            if run >= MIN_BASE_COPY {
                out.push((Some(Src::Base(q + k)), run));
                k += run;
            } else {
                let start = k;
                k += run.max(1);
                while k < len && match_len(&from[k..], &to[k..]) < MIN_BASE_COPY {
                    k += 1;
                }
                out.push((None, k - start));
            }
        }
        o += len;
    }
    out
}

/// Absolute operations back in their cheapest form, with adjacent literal runs joined.
fn canonical_ops(absolute: &[(Option<Src>, usize)], cursor: usize) -> Ops {
    let mut st = State::at(cursor);
    let mut out: Ops = Vec::with_capacity(absolute.len());
    for &(src, len) in absolute {
        push_canonical(&mut st, &mut out, src, len);
    }
    out
}

/// [`canonical_ops`] of absolute operations it is given, in their own memory: each makes at
/// most one, so the list is rewritten from its front (a stored zip's level 3 encode held the
/// absolute and the canonical list of its 160 MB of operations at once).
fn canonical_owned(mut ops: Ops, cursor: usize) -> Ops {
    #[cfg(debug_assertions)]
    let want = canonical_ops(&ops, cursor);
    let mut st = State::at(cursor);
    let mut kept = 0;
    for k in 0..ops.len() {
        let (src, len) = ops[k];
        // As `push_canonical`, into the list's front.
        let src = src.map(|src| st.canonical(src)).filter(|&src| len >= st.min_len(src));
        match src {
            None => {
                st.push_literals(len);
                if kept > 0 && ops[kept - 1].0.is_none() {
                    ops[kept - 1].1 += len;
                    continue;
                }
            }
            Some(src) => st.apply(src, len),
        }
        ops[kept] = (src, len);
        kept += 1;
    }
    ops.truncate(kept);
    #[cfg(debug_assertions)]
    debug_assert!(ops == want, "canonical_owned differs from canonical_ops");
    ops
}

/// [`canonical_ops`] of the absolute operations of consecutive windows, without that list of
/// absolute operations between, as large as this one (a quarter of a joined group's memory in
/// heavily changed executables at level 1).
fn joined_ops(windows: &[Window<'_>], cursor: usize) -> Ops {
    let mut st = State::at(cursor);
    let mut out: Ops = Vec::with_capacity(windows.iter().map(|w| w.0.len()).sum());
    for &(ops, at) in windows {
        let mut from = State::at(at);
        for &(src, len) in ops {
            let Some(src) = src else {
                from.push_literals(len);
                push_canonical(&mut st, &mut out, None, len);
                continue;
            };
            let abs = from.base_offset(src).map_or(src, Src::Base);
            from.apply(src, len);
            push_canonical(&mut st, &mut out, Some(abs), len);
        }
    }
    out
}

/// A window's operations and the cursor they start from.
type Window<'o> = (&'o [(Option<Src>, usize)], usize);

/// Appends the absolute operation `(src, len)` to `out` in its cheapest form after the state
/// `st`.
#[inline]
fn push_canonical(st: &mut State, out: &mut Ops, src: Option<Src>, len: usize) {
    let src = src.map(|src| st.canonical(src));
    // A short repeat may have lost its repeat slot; it cannot be coded as a distance.
    let src = src.filter(|&src| len >= st.min_len(src));
    match src {
        None => {
            st.push_literals(len);
            match out.last_mut() {
                Some((None, run)) => *run += len,
                _ => out.push((None, len)),
            }
        }
        Some(src) => {
            st.apply(src, len);
            out.push((Some(src), len));
        }
    }
}

/// bsdiff's approximate copies in this format: where two base copies lie on one diagonal
/// with a few bytes between them (or more, if at least half of them match the base), the
/// operations between become literals, which the separated layout codes as differences
/// from the base. With `chain`, the copies and everything between them become one
/// approximate copy instead. Works on absolute operations; returns `None` when too few
/// stretches merge to matter.
fn merge_diagonals(
    base: &[u8],
    new: &[u8],
    absolute: &[(Option<Src>, usize)],
    chain: bool,
    min_joins: usize,
    depth: usize,
    similar: usize,
) -> Option<Ops> {
    let mut merged: Ops = Vec::with_capacity(absolute.len());
    let mut joins = 0;
    // Output and base end of the last few base copies (extended over chained copies), their
    // indices in `merged`, and where their literals start.
    let mut recent: Vec<(usize, usize, usize, usize)> = Vec::with_capacity(depth + 1);
    let mut o = 0;
    for &(src, len) in absolute {
        if let Some(Src::Base(offset)) = src {
            let on_diagonal = recent.iter().rev().copied().find(|&(o_end, b_end, _, _)| {
                let gap = o - o_end;
                gap > 0
                    && offset.checked_sub(b_end) == Some(gap)
                    && (gap <= MERGE_GAP
                        || (chain
                            && gap <= MERGE_SIMILAR_GAP
                            && similar_enough(&new[o_end..o], &base[b_end..offset], similar)))
            });
            if let Some((_, _, at, copy_end)) = on_diagonal
                && (chain || merged[at + 1..].iter().any(|op| op.0.is_some()))
            {
                merged.truncate(at + 1);
                recent.retain(|r| r.2 <= at);
                joins += 1;
                if chain {
                    merged[at].1 += o + len - copy_end;
                    if let Some(r) = recent.last_mut() {
                        *r = (o + len, offset + len, at, o + len);
                    }
                    o += len;
                    continue;
                }
                merged.push((None, o - copy_end));
            }
            merged.push((src, len));
            if recent.len() == depth {
                recent.remove(0);
            }
            recent.push((o + len, offset + len, merged.len() - 1, o + len));
        } else {
            merged.push((src, len));
        }
        o += len;
    }
    (joins >= min_joins).then_some(merged)
}

/// How many bytes of `a` differ from those of `b` at the same place (equal lengths), eight
/// at a time.
fn differing_bytes(a: &[u8], b: &[u8]) -> usize {
    const LOW: u64 = 0x7f7f_7f7f_7f7f_7f7f;
    let (wa, ra) = a.as_chunks::<8>();
    let (wb, rb) = b.as_chunks::<8>();
    let mut changed = 0;
    for (x, y) in wa.iter().zip(wb) {
        let d = u64::from_le_bytes(*x) ^ u64::from_le_bytes(*y);
        changed += ((((d & LOW) + LOW) | d) & !LOW).count_ones() as usize;
    }
    changed + ra.iter().zip(rb).filter(|(x, y)| x != y).count()
}

/// Whether at least `similar` percent of the bytes of `a` and `b` (equal lengths) are the
/// same, compared in blocks that stop early once too many differ.
fn similar_enough(a: &[u8], b: &[u8], similar: usize) -> bool {
    const BLOCK: usize = 256;
    let allowed = a.len() * (100 - similar) / 100;
    let mut changed = 0;
    for (x, y) in a.chunks(BLOCK).zip(b.chunks(BLOCK)) {
        changed += differing_bytes(x, y);
        if changed > allowed {
            return false;
        }
    }
    true
}

/// bsdiff's forward extension: each base copy grows along its diagonal to the length that
/// maximizes `2 * matching bytes - length`, taking over (and trimming) the operations it
/// covers. Works on absolute operations.
fn extend_forward(base: &[u8], new: &[u8], ops: &[(Option<Src>, usize)]) -> Ops {
    let mut out: Ops = Vec::with_capacity(ops.len());
    let mut pending: alloc::collections::VecDeque<(Option<Src>, usize)> =
        ops.iter().copied().collect();
    let mut o = 0;
    while let Some((src, len)) = pending.pop_front() {
        out.push((src, len));
        o += len;
        let Some(Src::Base(offset)) = src else {
            continue;
        };
        let mut b_end = offset + len;
        loop {
            // Absorb following copies that continue the diagonal exactly.
            while let Some(&(Some(Src::Base(next)), next_len)) = pending.front()
                && next == b_end
            {
                pending.pop_front();
                if let Some(last) = out.last_mut() {
                    last.1 += next_len;
                }
                o += next_len;
                b_end += next_len;
            }
            let best_len = best_extension(&new[o..], &base[b_end..]);
            if best_len == 0 {
                break;
            }
            if let Some(last) = out.last_mut() {
                last.1 += best_len;
            }
            o += best_len;
            b_end += best_len;
            let mut covered = best_len;
            while covered > 0 {
                let Some((next_src, next_len)) = pending.pop_front() else {
                    break;
                };
                if next_len <= covered {
                    covered -= next_len;
                    continue;
                }
                let rest = next_len - covered;
                let trimmed = match next_src {
                    Some(Src::Base(at)) if rest >= MIN_BASE_COPY => Some(Src::Base(at + covered)),
                    Some(Src::Target(d)) if rest >= MIN_TARGET_COPY => Some(Src::Target(d)),
                    _ => None,
                };
                pending.push_front((trimmed, rest));
                covered = 0;
            }
            if !matches!(pending.front(), Some(&(Some(Src::Base(next)), _)) if next == b_end) {
                break;
            }
        }
    }
    out
}

/// The length up to which `new` matching `base` maximizes `2 * matching bytes - length`,
/// looking at most `EXTEND_SLACK` past the best so far.
fn best_extension(new: &[u8], base: &[u8]) -> usize {
    let limit = new.len().min(base.len());
    let (mut score, mut best, mut best_len) = (0i64, 0i64, 0usize);
    let mut k = 0;
    while k < limit {
        if k + 8 <= limit {
            let a: [u8; 8] = new[k..k + 8].try_into().unwrap_or_default();
            let b: [u8; 8] = base[k..k + 8].try_into().unwrap_or_default();
            // Equal words only raise the score, so only their end can be a new best.
            if a == b {
                score += 8;
                if score > best {
                    best = score;
                    best_len = k + 8;
                }
                k += 8;
                continue;
            }
            // Away from the cutoff no byte of the word can stop the search, and a new best
            // within it is where its running score first peaks: a table gives both.
            if score - 8 >= best - EXTEND_SLACK {
                let mut same = 0usize;
                for j in 0..8 {
                    same |= usize::from(a[j] == b[j]) << j;
                }
                let (total, peak, at) = EXTEND_STEPS[same];
                if score + i64::from(peak) > best {
                    best = score + i64::from(peak);
                    best_len = k + usize::from(at);
                }
                score += i64::from(total);
                if score < best - EXTEND_SLACK {
                    break;
                }
                k += 8;
                continue;
            }
        }
        score += if new[k] == base[k] { 1 } else { -1 };
        if score > best {
            best = score;
            best_len = k + 1;
        } else if score < best - EXTEND_SLACK {
            break;
        }
        k += 1;
    }
    best_len
}

/// For each set of equal bytes in a word (bit j: byte j equal), the score change over the
/// word (+1 per equal byte, -1 per other), its highest running value, and the first length
/// reaching that.
const EXTEND_STEPS: [(i8, i8, u8); 256] = {
    let mut table = [(0i8, 0i8, 0u8); 256];
    let mut mask = 0;
    while mask < 256 {
        let (mut score, mut peak, mut at) = (0i8, i8::MIN, 0u8);
        let mut j = 0u8;
        while j < 8 {
            score += if mask >> j & 1 == 1 { 1 } else { -1 };
            if score > peak {
                peak = score;
                at = j + 1;
            }
            j += 1;
        }
        table[mask] = (score, peak, at);
        mask += 1;
    }
    table
};

/// The start of an inline coding with `capacity` bytes reserved: nothing for the plain
/// models, else the separated layout's header of mode [`LiteralMode::Inline`] naming them.
fn inline_header(models: InlineModels, capacity: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(capacity);
    if !models.plain() {
        crate::write_varint(
            &mut out,
            (models.bits() << crate::codec::MODE_BITS) | LiteralMode::Inline as u64,
        );
    }
    out
}

/// Whether `data` looks like text, ignoring zero bytes (archive headers are mostly
/// padding): at least `TEXT_SHARE`% of the other bytes, sampled across the data, are
/// printable ASCII or line breaks.
pub(crate) fn looks_textual(data: &[u8]) -> bool {
    // Research: `NDT_FORCETEXT=1` takes everything as text.
    #[cfg(feature = "knobs")]
    if crate::tune::get("FORCETEXT", 0) == 1 {
        return true;
    }
    printable_at_least(data, TEXT_SHARE)
}

/// Whether at least `share`% of the non-zero bytes of a sample of `data` are printable.
/// Bytes of UTF-8 sequences count as printable (text in other scripts: a Russian translation
/// file, coded as binary, was 13% larger at level 5), checked only in the chunks that can still
/// change the answer: validating every sampled chunk that held such a byte was up to 15% of
/// small text encodes at levels 0 and 1.
fn printable_at_least(data: &[u8], share: usize) -> bool {
    let step = (data.len() / TEXT_SAMPLE_CHUNK / TEXT_SAMPLE_CHUNKS).max(1);
    let (mut printable, mut all) = (0, 0);
    // The sampled chunks with bytes from 0x80 up, and how many.
    let mut high = Vec::new();
    for chunk in data.chunks(TEXT_SAMPLE_CHUNK).step_by(step) {
        let (text, zero, h) = byte_classes(chunk);
        printable += text;
        all += chunk.len() - zero;
        if h > 0 {
            high.push((chunk, h));
        }
    }
    let mut most = printable + high.iter().map(|&(_, h)| h).sum::<usize>();
    for &(chunk, h) in &high {
        if printable * 100 >= share * all || most * 100 < share * all {
            break;
        }
        if utf8(chunk) {
            printable += h;
        } else {
            most -= h;
        }
    }
    printable * 100 >= share * all
}

/// The printable ASCII bytes and line breaks, the zero bytes and the bytes from 0x80 up in
/// `chunk`, counted in byte lanes of 16 (vector compares, no branches).
#[allow(clippy::needless_bitwise_bool)]
fn byte_classes(chunk: &[u8]) -> (usize, usize, usize) {
    let class = |b: u8| {
        let shown = b.wrapping_sub(0x20) < 0x5f;
        [shown | (b == b'\t') | (b == b'\n') | (b == b'\r'), b == 0, b >= 0x80].map(u8::from)
    };
    // The sum of 16 byte lanes, in two words of four 16-bit lanes.
    let lanes = |v: [u8; 16]| {
        let (a, b) = (u64::from_le_bytes(*v.first_chunk().unwrap_or(&[0; 8])), u64::from_le_bytes(*v.last_chunk().unwrap_or(&[0; 8])));
        let m = 0x00ff_00ff_00ff_00ff;
        let pairs = (a & m) + (a >> 8 & m) + (b & m) + (b >> 8 & m);
        usize::try_from(pairs.wrapping_mul(0x0001_0001_0001_0001) >> 48).unwrap_or_default()
    };
    let (blocks, rest) = chunk.as_chunks::<16>();
    let mut counts = [0; 3];
    // Up to 255 blocks at a time, so that the lanes cannot overflow.
    for group in blocks.chunks(255) {
        let mut sums = [[0u8; 16]; 3];
        for block in group {
            for k in 0..16 {
                let c = class(block[k]);
                for (sum, c) in sums.iter_mut().zip(c) {
                    sum[k] += c;
                }
            }
        }
        for (count, sum) in counts.iter_mut().zip(sums) {
            *count += lanes(sum);
        }
    }
    for &b in rest {
        for (count, c) in counts.iter_mut().zip(class(b)) {
            *count += usize::from(c);
        }
    }
    (counts[0], counts[1], counts[2])
}

/// Random-looking binary data up to this size is still parsed optimally at level 5 (about
/// 2 MB/s, as level 5 parses other binaries).
pub(crate) const RANDOM_PARSED_MAX: usize = 8 << 20;

/// [`Config::structured_nice`] at level 5, and the share of digits and structure (`"`, `,`,
/// `:`, brackets, braces, `<>=;|`, tab) from which it applies: JSON, CSV and YAML data has
/// 12–28% (quartiles), documents 4–8%, source code 4–11%; JSON of prose (MITRE CTI) 13%.
const STRUCTURED_NICE: usize = 512;
const STRUCTURED_SHARE: usize = 12;

/// Percentage of digits and structural punctuation in a sample of `data`.
fn structured_share(data: &[u8]) -> usize {
    const STRUCTURE: [bool; 256] = {
        let mut table = [false; 256];
        let marks = b"\",:{}[]<>=;|\t0123456789";
        let mut k = 0;
        while k < marks.len() {
            table[marks[k] as usize] = true;
            k += 1;
        }
        table
    };
    let step = (data.len() / TEXT_SAMPLE_CHUNK / TEXT_SAMPLE_CHUNKS).max(1);
    let (mut marked, mut all) = (0usize, 0usize);
    for chunk in data.chunks(TEXT_SAMPLE_CHUNK).step_by(step) {
        marked += chunk.iter().filter(|&&b| STRUCTURE[usize::from(b)]).count();
        all += chunk.len();
    }
    marked * 100 / all.max(1)
}

/// Whether `chunk` is UTF-8, but for sequences cut off at its ends.
fn utf8(chunk: &[u8]) -> bool {
    let start = chunk
        .iter()
        .take(3)
        .take_while(|&&b| b & 0xc0 == 0x80)
        .count();
    match core::str::from_utf8(&chunk[start..]) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none(),
    }
}

/// Whether the chunks [`printable_at_least`] samples hold zero bytes.
fn padded(data: &[u8]) -> bool {
    let step = (data.len() / TEXT_SAMPLE_CHUNK / TEXT_SAMPLE_CHUNKS).max(1);
    data.chunks(TEXT_SAMPLE_CHUNK)
        .step_by(step)
        .any(|chunk| chunk.contains(&0))
}

const TEXT_SAMPLE_CHUNK: usize = 1024;
const TEXT_SAMPLE_CHUNKS: usize = 16;
const TEXT_SHARE: usize = 70;
/// Below this share, text-like data may be machine code with strings in it.
const PURE_TEXT_SHARE: usize = 90;

/// `best`, or a smaller separated layout with difference literals or approximate copies: the
/// coding, its decoding work, and the coding approximate copies were taken over, if they were.
/// `textual` is [`looks_textual`] for `new` if known; `priced`: [`Config::approx_priced`].
#[allow(clippy::too_many_lines)]
fn approximate(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    (mut best, mut best_work, price): ((Vec<u8>, Layout), Work, Price),
    (quick, search, priced, textual): (bool, bool, bool, Option<bool>),
    (models, over_cap): (InlineModels, &core::sync::atomic::AtomicBool),
) -> Chosen {
    if (quick && ops.len() < QUICK_MIN_OPS) || crate::tune::get("NOAPX", 0) == 1 {
        return (best, best_work, None);
    }
    // Clusters pay off on archives of text, merged across their headers; the look-ahead and
    // plain modes on machine code. The first candidate is from the family that fits the data;
    // besides the look-ahead variant of it, only that family is tried. In text, a stretch is bridged only where nearly all of it matches:
    // half-matching text is an edit, not a moved field.
    let records_family = textual.unwrap_or_else(|| looks_textual(new));
    let similar = if records_family {
        TEXT_MERGE_SIMILAR
    } else {
        MERGE_SIMILAR
    };
    let absolute = absolute_ops(ops, cursor);
    let Some(chained) =
        merge_diagonals(base, new, &absolute, true, MIN_JOINS, MERGE_RECENT, similar)
    else {
        return (best, best_work, None);
    };
    // In recompiled code a good share of the operations line up along diagonals; in text
    // few do, and approximate copies would only cost time.
    let needed = if quick {
        QUICK_CHAINED_SHARE
    } else {
        CHAINED_SHARE
    };
    if (absolute.len() - chained.len()) * needed < absolute.len() {
        return (best, best_work, None);
    }
    // Approximate copies decode bytewise, so they must save clearly; at the fastest level,
    // where decode speed matters most, twice as clearly.
    let margin = if quick { QUICK_APPROXIMATE_MARGIN } else { APPROXIMATE_MARGIN };
    let fastest = price.faster.map_or(u64::MAX, |f| f.1).min(best_work.cost(best.0.len()));
    let price = Price { fastest: priced.then_some(fastest), ..price };
    // At the fastest level difference literals too must save as clearly and pay for their time,
    // or decode clearly faster; where `priced`, pay for their time. Segments can return to what
    // they replace ([`price_segments`]).
    let mut replaced = None;
    if let Some((separated, work)) = difference_literals(base, new, &absolute, cursor, similar, !records_family)
        && forced(
            1,
            separated.len() < best.0.len()
                && if quick {
                    clearly_pays_or_faster((separated.len(), &work), (best.0.len(), &best_work), price, margin)
                } else if priced {
                    clearly_pays((separated.len(), &work), (best.0.len(), &best_work), price, usize::MAX)
                } else {
                    price.capped(2, work.cost(separated.len()), best_work.cost(best.0.len()))
                },
        )
    {
        let before = (core::mem::replace(&mut best, (separated, Layout::Separated)), core::mem::replace(&mut best_work, work));
        replaced = quick.then_some(before);
    }
    // The other variants are tried only when the first comes close (at the fastest level,
    // only when it is as small as it must be); else each only as large as it may be.
    let first = canonical_ops(&chained, cursor);
    // Where `clearly_pays` alone takes or refuses the candidate kept (not `priced`) and the coding
    // is a whole delta's, a candidate it refuses for its size and time (past the cap, or too
    // slow for what it saves) stops coding there: it would only take the place of a later one
    // that is taken. Below the fastest level one stopped counts as coming close, for the
    // variants; at the fastest only one that may be taken does.
    let stopped = core::cell::Cell::new(false);
    let plain = (best.0.len(), best_work.cost(best.0.len()));
    let refuses = |size: usize, time: u64| {
        !price.capped(1, time, plain.1)
            || [Some(plain), price.faster]
                .into_iter()
                .flatten()
                .any(|(other, other_time)| !pays_for_time(price.rate, (size, time + price.outer), (other, other_time + price.outer)))
    };
    let whole = price.cap.is_some_and(|(_, start)| start == 0);
    let stop: Option<Refusal<'_>> = (whole && !priced).then_some((&refuses, &stopped));
    let close = if crate::tune::get("FORCE", 0) == 2 {
        usize::MAX
    } else if quick || priced {
        best.0.len() - best.0.len() / margin
    } else {
        best.0.len() + best.0.len() / 10
    };
    let machine = !records_family && !quick;
    if machine && !search {
        drop(absolute);
        return clearly_smaller(
            best,
            (best_work, price),
            machine_copies(base, new, &chained, cursor, close, models),
            margin,
        );
    }
    // On machine code the inline coding usually wins: heavily changed code has many literals.
    let first_mode = if records_family {
        LiteralMode::ApproximateClusters
    } else {
        LiteralMode::InlineApproximateAhead
    };
    let mut smallest = None;
    // The candidate to code again with plain flags where the maps predict them.
    let mut source = Retry::default();
    let kept = keep_approximate(&mut smallest, encode_approximate(base, new, &first, cursor, first_mode, (close, stop), models), price);
    source.note(kept, &first, first_mode);
    // Machine code with text in it (scripts, string tables) may still be best coded as code.
    let machine = (records_family && !printable_at_least(new, PURE_TEXT_SHARE))
        .then(|| merge_diagonals(base, new, &absolute, true, MIN_JOINS, MERGE_RECENT, MERGE_SIMILAR))
        .flatten()
        .map(|machine| canonical_owned(extend_forward(base, new, &machine), cursor));
    if let Some(machine) = &machine {
        let limit = approximate_limit(smallest.as_ref(), price, close);
        let candidate = encode_approximate(base, new, machine, cursor, LiteralMode::Approximate, (limit, stop), models);
        source.note(keep_approximate(&mut smallest, candidate, price), machine, LiteralMode::Approximate);
    }
    if smallest.is_none() && (quick || !stopped.get()) && !priced {
        return (best, best_work, replaced);
    }
    let (lists, variants) = later_variants(
        base,
        new,
        absolute,
        chained,
        cursor,
        similar,
        (quick, search),
    );
    let ops_of = |list: Option<usize>| list.map_or(&first[..], |k| &lists[k][..]);
    for (k, &(list, mode)) in variants.iter().enumerate() {
        let variant = ops_of(list);
        // Merges often find nothing more, leaving variants that were tried already.
        let tried = |&(l, m): &(Option<usize>, LiteralMode)| m == mode && ops_of(l) == variant;
        if (mode == first_mode && variant == &first[..]) || variants[..k].iter().any(tried) {
            continue;
        }
        let limit = approximate_limit(smallest.as_ref(), price, close);
        let candidate = encode_approximate(base, new, variant, cursor, mode, (limit, stop), models);
        source.note(keep_approximate(&mut smallest, candidate, price), variant, mode);
    }
    // Where the maps predict the change flags (levels 4-6), which costs a lookup per copied
    // byte, the coding kept also with plain flags, or where the cap refused every candidate,
    // the smallest: price and cap choose (x86 executables at level 4: predicted flags 0.5%
    // smaller per file for 1.2-2.6x the decoding cycles; LOG 2026-11-07 core rounds 21-22).
    // Research: `NDT_PLAINFLAGS=1` only the kept one, `0` never.
    let plain_flags = crate::tune::get("PLAINFLAGS", 2);
    if models.predicted
        && priced
        && ((plain_flags == 1 && source.refused.is_none()) || plain_flags == 2)
        && let Some(mode) = source.mode
        && mode != LiteralMode::ApproximateClusters
    {
        let ops = source.ops;
        let limit = approximate_limit(smallest.as_ref(), price, close);
        let plain = InlineModels { predicted: false, ..models };
        keep_approximate(&mut smallest, encode_approximate(base, new, ops, cursor, mode, (limit, None), plain), price);
    }
    let (coding, work, passed) = clearly_smaller(best, (best_work, price), smallest, margin);
    // The cap kept the level from a smaller candidate: its body may be weighed against the
    // level below's ([`Shared::over_cap`]).
    if source.least_refused.is_some_and(|r| r < coding.0.len()) {
        over_cap.store(true, core::sync::atomic::Ordering::Relaxed);
    }
    #[cfg(feature = "knobs")]
    if crate::tune::get("APXPRINT", 0) == 1 {
        std::eprintln!("NDTAPX {} {} {} {} {}", new.len(), coding.0.len(), work.cost(coding.0.len()), fastest, passed.is_some());
    }
    (coding, work, replaced.or(passed))
}

/// Keeps `candidate` in `kept` where its size, weighed by its decoding time as `price` weighs
/// it, is at most `kept`'s, and its time is within `price`'s cap: whether it was kept, and its
/// size where the cap refused it.
fn keep_approximate(kept: &mut Option<Approximate>, candidate: Option<Approximate>, price: Price) -> Keeping {
    let Some(c) = candidate else { return Keeping::Left };
    let time = c.work.cost(c.coded.len());
    // A segment's are capped for the delta, as in `clearly_pays`.
    let whole = price.cap.is_some_and(|(_, start)| start == 0);
    if whole && price.fastest.is_some_and(|fastest| !price.capped(1, time, fastest)) {
        return Keeping::Refused(c.coded.len());
    }
    if kept.as_ref().is_none_or(|k| price.weighed(c.coded.len(), time) <= price.weighed(k.coded.len(), k.work.cost(k.coded.len()))) {
        *kept = Some(c);
        return Keeping::Kept;
    }
    Keeping::Left
}

/// What [`keep_approximate`] did with a candidate.
#[derive(Clone, Copy)]
enum Keeping {
    Kept,
    Left,
    /// Over the cap, this many bytes.
    Refused(usize),
}

/// The operations and mode of the approximate coding kept, or while none is, of the smallest
/// one the cap refused.
#[derive(Default)]
struct Retry<'o> {
    ops: &'o [(Option<Src>, usize)],
    /// `None` while nothing is noted.
    mode: Option<LiteralMode>,
    /// The size of the refused one, while no coding is kept.
    refused: Option<usize>,
    /// The smallest candidate the cap refused.
    least_refused: Option<usize>,
}

impl<'o> Retry<'o> {
    fn note(&mut self, kept: Keeping, ops: &'o [(Option<Src>, usize)], mode: LiteralMode) {
        let least_refused = match kept {
            Keeping::Refused(size) => Some(self.least_refused.map_or(size, |r| r.min(size))),
            _ => self.least_refused,
        };
        match kept {
            Keeping::Kept => *self = Self { ops, mode: Some(mode), refused: None, least_refused },
            Keeping::Refused(size) if self.refused.is_some_and(|r| size < r) || self.mode.is_none() => {
                *self = Self { ops, mode: Some(mode), refused: Some(size), least_refused };
            }
            _ => self.least_refused = least_refused,
        }
    }
}

/// The largest coding (at most `close` bytes) that may still replace `kept` as
/// [`keep_approximate`] weighs them: one decoding at least as fast as the fastest candidate.
fn approximate_limit(kept: Option<&Approximate>, price: Price, close: usize) -> usize {
    kept.map_or(close, |k| {
        let weighed = price.weighed(k.coded.len(), k.work.cost(k.coded.len())) / u128::from(price.unit());
        usize::try_from(weighed).unwrap_or(usize::MAX).min(close)
    })
}

/// The decoder loop a coding runs through, for [`Work::cost`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CostLayout {
    /// Adaptive range coding, literals inline (plain models).
    Inline,
    /// Inline with the mixed literal models (text).
    InlineModels,
    /// Operations range coded, literals in rANS blocks.
    Separated,
    /// Static or fitted tables.
    Fast,
    /// Approximate copies with inline literals, and with separated ones.
    InlineApprox,
    SeparatedApprox,
    /// Inline with binary contexts, without and with approximate copies: one decoder loop.
    InlineBinary,
    InlineBinaryApprox,
    /// Separated, its literals differences from the base, in binary data.
    SeparatedDiffs,
}

/// What a coding of operations costs to decode, as its encoder counts it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Work {
    layout: CostLayout,
    base: u64,
    copies: u64,
    literals: u64,
    out: u64,
    /// Approximate copies in the cluster variant, and with flags the maps predict.
    clusters: bool,
    predicted: bool,
    /// Entries of the context-mixing model's tables (level 6 text, [`crate::cm`]); 0 without it.
    cm_tables: u64,
    /// Literals in the mixed models without order-2 contexts (binary data, levels 5-6), and
    /// whether by context mixing ([`MIXED_BINARY_COSTS`]).
    binary_mixed: (bool, bool),
    approx: crate::approx::Work,
    /// The fast layout's tables.
    tables: crate::fast::TableWork,
}

impl Work {
    /// The work of `ops` (for `new_len` bytes from a `base_len`-byte base) in the inline
    /// layout without approximate copies.
    fn of(ops: &[(Option<Src>, usize)], base_len: usize, new_len: usize) -> Self {
        let (mut copies, mut literals) = (0u64, 0u64);
        for &(src, len) in ops {
            match src {
                Some(_) => copies += 1,
                None => literals += len as u64,
            }
        }
        Self {
            layout: CostLayout::Inline,
            base: base_len as u64,
            copies,
            literals,
            out: new_len as u64,
            clusters: false,
            predicted: false,
            cm_tables: 0,
            binary_mixed: (false, false),
            approx: crate::approx::Work::default(),
            tables: crate::fast::TableWork::default(),
        }
    }

    /// The modelled decoding time (beyond the start) of a splice of `coded` bytes
    /// ([`crate::splice`]): the new data around its `inserted` stored bytes copied from a
    /// `base_len`-byte base, as a separated coding of two copies and those literals.
    pub(crate) fn splice_time(base_len: usize, new_len: usize, inserted: usize, coded: usize) -> u64 {
        let copied = new_len - inserted;
        let ops = [(Some(Src::Base(0)), copied / 2), (None, inserted), (Some(Src::Base(0)), copied - copied / 2)];
        Self::of(&ops, base_len, new_len).with_layout(CostLayout::Separated).segment_cost(coded)
    }

    fn with_layout(self, layout: CostLayout) -> Self {
        Self { layout, ..self }
    }

    /// The work of `coded`, a coding of `ops` for `new` against `base` without approximate
    /// copies.
    fn coded(ops: &[(Option<Src>, usize)], (base, new): (&[u8], &[u8]), coded: &(Vec<u8>, Layout), models: InlineModels) -> Self {
        let layout = cost_layout(&coded.0, coded.1, models);
        // The decoder sizes the tables to the coding's output (`Cm::new`).
        #[cfg(feature = "cm")]
        let cm_tables = if models.cm && layout == CostLayout::InlineModels { 1 << crate::cm::table_bits(new.len()) } else { 0 };
        #[cfg(not(feature = "cm"))]
        let cm_tables = 0;
        Self { cm_tables, ..Self::of(ops, base.len(), new.len()).with_layout(layout) }.mixing(models)
    }

    /// The same, its literals coded as `models` code them: the mixed models without order-2
    /// contexts where its layout codes literals inline.
    fn mixing(self, models: InlineModels) -> Self {
        let inline = matches!(
            self.layout,
            CostLayout::Inline | CostLayout::InlineApprox | CostLayout::InlineBinary | CostLayout::InlineBinaryApprox
        );
        let mixed = inline && models.mixed && !models.order2;
        Self { binary_mixed: (mixed, mixed && models.cm), ..self }
    }

    /// [`Work::cost`] but for the start of the decoding and its base: a segment's share.
    fn segment_cost(&self, bytes: usize) -> u64 {
        self.cost(bytes)
            .saturating_sub((start_cost() + BASE_COST * self.base) / COST_SCALE)
    }

    /// Modelled decoding cycles (user space, one thread) of a `bytes`-byte coding with
    /// this work, the start of a decoding and its base included: unit costs fitted to measured
    /// decodes of tuning pairs ([`UNIT_COSTS`]).
    pub(crate) fn cost(&self, bytes: usize) -> u64 {
        let [segment, copy, literal, out, byte, seeded] = if self.layout == CostLayout::Fast && self.tables.second {
            FAST2_COSTS
        } else {
            UNIT_COSTS[self.layout as usize]
        };
        let a = self.approx;
        let approx = match (self.clusters, self.layout) {
            (true, _) => CLUSTER_COSTS,
            (false, CostLayout::InlineBinary | CostLayout::InlineBinaryApprox) if self.predicted => BINARY_PREDICTED_APPROX_COSTS,
            (false, CostLayout::InlineBinary | CostLayout::InlineBinaryApprox) => BINARY_APPROX_COSTS,
            (false, _) if self.predicted && a.x86_code => MACHINE_PREDICTED_APPROX_COSTS,
            (false, _) if self.predicted => PREDICTED_APPROX_COSTS,
            (false, _) => APPROX_COSTS,
        };
        let units = [a.inexact, a.inexact_bytes, a.changed, a.cluster_bytes, a.linked, a.searched];
        let t = self.tables;
        let tables = [t.indexed, t.built, t.fitted, t.fitted_built, t.slow];
        let dot = |costs: &[u64], units: &[u64]| -> u64 { costs.iter().zip(units).map(|(&c, &n)| c * n).sum() };
        (start_cost()
            + BASE_COST * self.base
            + segment
            + copy * self.copies
            + literal * self.literals
            + out * self.out
            + LARGE_OUT_COST * self.out.saturating_sub(LARGE_OUT)
            + crate::tune::get("KFRESH", KERNEL_FRESH_COST) as u64 * self.out
            + if self.layout == CostLayout::Fast {
                crate::tune::get("FLOUT", FAST_LARGE_OUT_COST) as u64 * self.out.saturating_sub(LARGE_OUT)
            } else {
                0
            }
            + byte * bytes as u64
            + if self.literals > 0 { seeded } else { 0 }
            + if self.literals > 0 && self.layout == CostLayout::InlineModels {
                SEED_SAMPLE_COST * self.base.min(crate::codec::O2_SAMPLE as u64)
            } else {
                0
            }
            + if self.cm_tables > 0 { CM_COSTS[0] * self.literals + CM_COSTS[1] * self.cm_tables + CM_COSTS[2] } else { 0 }
            + match self.binary_mixed {
                (true, false) => MIXED_BINARY_COSTS[0] * self.literals,
                (true, true) => MIXED_BINARY_COSTS[1] * self.literals + MIXED_BINARY_COSTS[2],
                (false, _) => 0,
            }
            + dot(&approx, &units)
            + dot(&TABLE_COSTS, &tables))
            / COST_SCALE
    }
}

/// Decoding costs in `1/COST_SCALE` cycles: starting (beyond a segment's: the process and the
/// container, measured on deltas of a few bytes) and per base byte. The start, and text's rows'
/// cost of an output byte, refitted to the decoder that writes segments in place (8,967
/// decodes of the fair12-14 and everyday tuning pairs, one thread, LOG 2026-11-06 "decode
/// model level"): predicted/measured by output size below 64 KB, 64 KB-1 MB, 1-8 MB and from
/// 8 MB 0.93/1.01/1.21/1.23 -> 0.97/1.01/1.09/0.97, mean |log| 0.131 -> 0.107; the output
/// bytes cost a quarter of before (none at all fits best, 0.107 out of fold, but left decodes
/// of 8 MB or more at 0.83).
pub(crate) const START_COST: u64 = 3_800_000;
/// [`START_COST`]; research: `NDT_START` (the start in `1/COST_SCALE` cycles, for the cap's basis:
/// a library's first decode, a CLI's).
pub(crate) fn start_cost() -> u64 {
    match crate::tune::get("START", 0) {
        0 => START_COST,
        start => start as u64,
    }
}
const BASE_COST: u64 = 1;
/// Per layout ([`CostLayout`] order): a segment, a copy, a
/// literal byte, an output byte, a coded byte, and the literal model's seeding from the base
/// (inline layouts with literals). Approximate copies add theirs to their layout's. Text's
/// rows: fitted to one-thread decoding cycles of 10,686 deltas of tuning pairs (fair12-14,
/// everyday sets, every layout levels 1 and 3 choose between made for each pair), the start
/// measured apart (LOG 2026-11-06 "decode-time model on cycles"); before, separated codings
/// paid nothing per output byte (an 11 MB pair modelled at 0.40x the fast layout's time,
/// measured 1.02x). The rows of binary contexts (but the segment and coded byte, LOG 2026-11-05
/// "binary decode row"): refitted to one-thread decoding cycles of 805 deltas of executables,
/// fonts, images, office documents, PDFs and archives of the tuning sets, each kind weighted alike,
/// with terms for the font and container layers' own work (LOG 2026-11-07 "layers in the decode
/// model"): executables' mean |log| error 0.103 -> 0.078, fonts' 0.276 -> 0.231. The mixed models'
/// row, which levels 1-3 never use, fitted with [`CM_COSTS`] and [`SEED_SAMPLE_COST`] to 937 level
/// 5 and 6 text deltas of 300 tuning pairs, with and without context mixing, to the decoder that
/// writes in place (LOG 2026-11-06 core rounds 16 and 19): its seeding is most of a small delta's
/// time.
/// Difference literals in binary data: the separated row with the copy, literal and coded-byte
/// costs fitted, the rest of the model kept, to 59 deltas of executables (levels 1, 3 and 4),
/// fonts and images with such segments, out of fold by program: modelled 1.49x -> 1.00x their
/// cycles at level 4 on executables (median), fonts 1.45x -> 0.99x; a copy there costs 390
/// cycles, a text one 640 at the same coded size per copy, so text keeps its row (one row for
/// both left text's at 0.70x on some of level 1's; LOG 2026-11-07 core round 22).
const UNIT_COSTS: [[u64; 6]; 9] = [
    [1_818_449, 2_614, 2_458, 1, 3_212, 1_855_549],
    [0, 0, 7_646, 0, 9_803, 5_024_111],
    [2_228_067, 10_307, 84, 2, 0, 0],
    [561_578, 2_745, 386, 1, 0, 0],
    [0, 3_134, 0, 1, 6_439, 8_920_122],
    [8_497_849, 9_642, 0, 2, 253, 0],
    [0, 5_697, 2_955, 4, 1_191, 0],
    [0, 5_697, 2_955, 4, 1_191, 0],
    [2_228_067, 6_222, 31, 2, 836, 0],
];
/// [`UNIT_COSTS`] of the fast layout's second form (its tables fitted, literals in contexts of
/// their own): fitted with the other rows kept (LOG 2026-11-06 "second form's row"). The first
/// form's row had charged its literal-heavy codings up to 1.5x their measured time.
const FAST2_COSTS: [u64; 6] = [289_988, 2_934, 327, 2, 0, 0];
/// Output bytes beyond `LARGE_OUT` cost `LARGE_OUT_COST` more each, in every layout: large
/// outputs had decoded in 1.19x their modelled time (median of 54 text decodes of 8 MB or
/// more). The bound minimised the error out of fold over all decodes of 1 MB or more (from
/// 1 to 16 MiB tried); it is about this machine's last-level cache.
const LARGE_OUT: u64 = 8 << 20;
const LARGE_OUT_COST: u64 = 2;
/// The fast layout's output bytes beyond `LARGE_OUT` cost this much more (both forms): its rows,
/// fitted where outputs stay in the cache, left large outputs at 0.2-0.3x their time (one-thread
/// cycles of 30-300 MB text, tar and data decodes at level 1: 0.62-0.88 cycles a byte more,
/// 1.56 on a Go toolchain tar). The other layouts' large outputs were within 0.2 cycles a byte.
/// Research: `NDT_FLOUT` (0: as before).
const FAST_LARGE_OUT_COST: usize = 13;
/// The kernel's work per output byte, which the rows above (user space) leave out: the levels'
/// caps and prices weigh the whole decode a library user pays (coordinator's decisions
/// 2026-11-07, 2026-11-08). The output is built in fresh memory, mapped and zeroed at first touch:
/// every coding's output, as a library decode writes it all into its buffer. The CLI's own
/// writing (the copy into the page cache, its writeback, and the holes its writer leaves for
/// long copies) is not the decode's and stays out, as the process's start, exit and opens do: on
/// 8 text deltas weighed whole, library decodes' approximate/exact ratio 1.40 was modelled 1.86
/// with the holes, 1.49 without (LOG 2026-11-08 hist 26), and the writeback's cost per byte, the
/// same for every coding of a file, made slower codings look closer to the fastest (an SVG at
/// level 1 then took the separated layout, 1.7x the fast one's library decode; hist 27). Fitted
/// to the bare-metal Ryzen's profiles (Zen 5, Linux 7.2; a caddy ELF decode, 52 MB: maps 0.11
/// and page faults 0.35 cycles a byte), scaled from this VM's measured difference (a 22 MB JSON
/// at level 3: approximate copies 1.5 cycles a byte more than the fast coding whose copies
/// became holes) by the machines' ratio (the VM's kernel 3.4-5.6 cycles a byte against the
/// Ryzen's 1.2-1.6). Research: `NDT_KFRESH` (0: none).
pub(crate) const KERNEL_FRESH_COST: usize = 7;
/// Approximate copies' costs: per inexact copy, byte of one (with its flag), changed byte,
/// byte in a cluster, record position indexed and base byte searched; plain and cluster
/// variants, and plain ones in binary contexts ([`BINARY_APPROX_COSTS`]). Plain copies
/// whose flags the maps predict (levels 4-6) look a word up in them per byte: 2.4x the plain cost
/// per inexact byte. Those and the cluster variant fitted to one-thread decoding cycles of 403 text
/// deltas of tuning pairs, every approximate mode forced; on 589 deltas of 329 other tuning pairs,
/// measured time predicted 0.64x -> 0.97x (median) with predicted flags, 0.68-1.17x -> 0.72-1.03x
/// (p10-p90) with clusters (LOG 2026-11-06 core round 16).
const APPROX_COSTS: [u64; 6] = [21_542, 103, 2_970, 0, 0, 0];
const PREDICTED_APPROX_COSTS: [u64; 6] = [49_288, 250, 1_551, 0, 0, 0];
/// [`PREDICTED_APPROX_COSTS`] for copies of x86-64 code outside the binary-context loop (flags in
/// reference-field classes, [`crate::approx::Work::x86_code`]; the separated layout of PE files
/// mostly). Fitted, the rest of the model kept, to one-thread cycles of 80 level 4 decodes of x86
/// executables with such copies (54 tuning pairs of 3-25 MB, ELF, Mach-O and PE; the default
/// coding and the separated approximate modes forced), out of fold by program: predicted/measured
/// 0.83 -> 1.00 (p10-p90 0.79-0.88 -> 0.94-1.07); against the same pair's coding without
/// approximate copies, the ratio the cap compares, 0.86 -> 1.03 (LOG 2026-11-08 core round 23).
const MACHINE_PREDICTED_APPROX_COSTS: [u64; 6] = [68_840, 285, 2_345, 0, 0, 0];
const CLUSTER_COSTS: [u64; 6] = [19_154, 0, 4_413, 189, 317, 3];
const BINARY_APPROX_COSTS: [u64; 6] = [70_126, 167, 1_602, 0, 0, 0];
/// [`BINARY_APPROX_COSTS`] with flags the maps predict (levels 4-6): a map lookup per byte, 2.3x
/// the plain cost per inexact byte. Fitted to one-thread decoding cycles of 35 level 4 deltas
/// of x86 executables (ELF, Mach-O and PE builds of 20 programs, tuning pairs), the plain row
/// kept: predicted/measured 0.77 -> 0.99 (median, out of fold by program), p10-p90 0.69-0.89 ->
/// 0.91-1.11; the plain row there 1.01 (LOG 2026-11-07 core rounds 21-22).
const BINARY_PREDICTED_APPROX_COSTS: [u64; 6] = [101_142, 390, 224, 0, 0, 0];
/// The words layer's decoding beyond its inner delta's ([`crate::words`]), in cycles: building
/// the base's dictionary, per base byte, and restoring the new data, per byte.
#[cfg(feature = "words")]
pub(crate) fn words_cost(base_len: usize, new_len: usize) -> u64 {
    (WORDS_COSTS[0] * base_len as u64 + WORDS_COSTS[1] * new_len as u64) / COST_SCALE
}
/// [`words_cost`]'s rates in `1/COST_SCALE` cycles: 5.3 a base byte and 2.8 an output byte, the
/// medians of one-thread cycles over 54 tuning text bases of 20 KB-19 MB (p10-p90 3.9-7.7 and
/// 1.2-4.8; `examples/wordsdec.rs`). A 616 KB source file's layer took 5 M cycles where its
/// inner delta took 2 M (LOG 2026-11-08 core round 23).
#[cfg(feature = "words")]
const WORDS_COSTS: [u64; 2] = [85, 45];
/// Context mixing's costs beyond the mixed models' row: per literal, per table entry (the
/// tables are sized to the output, [`crate::cm::table_bits`], and touched from fresh pages)
/// and per segment. Context-mixing deltas predicted 0.15x -> 0.91x of their measured time
/// (core round 16), 0.83x median, p10-p90 0.51-1.33 (round 19, out of fold).
const CM_COSTS: [u64; 3] = [34_668, 5, 7_522_014];
/// The mixed models' costs on binary data (no order-2 contexts) beyond its row's: per literal
/// without context mixing, per literal with it, and per segment with it (the tables, sized to
/// the output but stored packed as touched, cost nothing measurable per entry). Fitted with the
/// rest of the model kept to one-thread decoding cycles (least of 3) of 511 level 5 and 6 deltas
/// (with and without context mixing) of 76 executable pairs of 41 programs, 153 font pairs of 82
/// families and 2 DEX pairs of the tuning sets, out of fold by program (LOG 2026-11-14 hist
/// consolidation C3): executables predicted/measured
/// at level 6 0.49x -> 1.02x (median; |log| 0.76 -> 0.10), fonts 0.94x -> 0.99x (0.73 -> 0.41);
/// context mixing's own cost (level 6 against level 6 without it, 27 Android apps' DEX files, not
/// fitted) 1.13x. Before, binary data's literals were priced as without the mixed models, or
/// with text's order-2 seeding (64 KB of sample: small font deltas 4x their time). Where the
/// parse prices the mixed models, the choice of the mixed coding itself is not weighed
/// ([`Shared::code_ops_mixed`]); these costs reach the choices around it (approximate copies,
/// the level chain's bodies, the layers).
const MIXED_BINARY_COSTS: [u64; 3] = [4_956, 28_942, 5_266_272];
/// The mixed models' seeding per base byte they learn from (at most
/// [`crate::codec::O2_SAMPLE`]): their order-2 contexts start from what followed each byte pair
/// there: 1.6 M cycles with a 64 KB sample (with the row's seeding), where a 40-byte delta's
/// copies take 0.3 M.
/// With it, level 6's slowdown over the fastest candidate modelled/measured |log| 0.154 ->
/// 0.102 (median, out of fold by case), mixed deltas without context mixing predicted
/// 0.43-1.27x -> 0.50-1.29x (p10-p90), at worst 3.44x -> 1.95x.
const SEED_SAMPLE_COST: u64 = 307;
/// The fast layout's tables ([`crate::fast::TableWork`]): per context with a static table,
/// static table built, fitted table read, fitted table built, and symbol decoded without its
/// table.
const TABLE_COSTS: [u64; 5] = [26_102, 190_937, 17_370, 250_188, 2_188];
pub(crate) const COST_SCALE: u64 = 16;

/// `candidate` as a separated layout if it is smaller than `best` (whose decoding does
/// `best_work`) by `1/margin` of it and by enough to pay for decoding more slowly, else `best`.
fn clearly_smaller(
    best: (Vec<u8>, Layout),
    (best_work, price): (Work, Price),
    candidate: Option<Approximate>,
    margin: usize,
) -> Chosen {
    #[cfg(feature = "knobs")]
    if crate::tune::get("ESTPRINT", 0) == 1 {
        let c = candidate.as_ref().map(|c| (c.coded.len(), c.work.cost(c.coded.len()), c.work));
        std::eprintln!(
            "NDTEST best {} {} {:?} cand {:?}",
            best.0.len(),
            best_work.cost(best.0.len()),
            best_work,
            c
        );
    }
    match candidate {
        Some(c) if forced(2, clearly_pays((c.coded.len(), &c.work), (best.0.len(), &best_work), price, margin)) => {
            ((c.coded, Layout::Separated), c.work, Some((best, best_work)))
        }
        _ => (best, best_work, None),
    }
}

/// Research (`NDT_FORCE`, the codings [`Work::cost`] is fitted to): whether to take coding `n`
/// (1 difference literals, 2 approximate copies, 3 the fast layout, 5 the separated layout; 4
/// and 5 refuse the fast one), forced on or off, else `wins`. Always `wins` without `knobs`.
fn forced(n: usize, wins: bool) -> bool {
    match (crate::tune::get("FORCE", 0), n) {
        (f, n) if f == n => true,
        (1 | 2, 1 | 2) | (4 | 5, 3) => false,
        _ => wins,
    }
}

/// Whether a coding of `size` bytes decoding with `work` is smaller than `best` by `1/margin` of
/// it and by enough to pay for decoding more slowly, also than `price.faster`.
fn clearly_pays((size, work): (usize, &Work), (best, best_work): (usize, &Work), price: Price, margin: usize) -> bool {
    let time = work.cost(size);
    size + best / margin < best
        && [Some((best, best_work.cost(best))), price.faster]
            .into_iter()
            .flatten()
            .all(|(other, other_time)| pays_for_time(price.rate, (size, time + price.outer), (other, other_time + price.outer)))
        // A segment's approximate copies are capped for the delta (`price_segments`): a segment
        // that hardly changed decodes 3x as slowly with them in executables, for 1% of the delta.
        && (price.cap.is_some_and(|(_, start)| start > 0) || price.capped(1, time, best_work.cost(best)))
}

/// [`clearly_pays`], or decoding faster than `best` by `1/margin` of its modelled time (a smaller
/// coding).
fn clearly_pays_or_faster(coding: (usize, &Work), (best, best_work): (usize, &Work), price: Price, margin: usize) -> bool {
    let time = best_work.cost(best);
    clearly_pays(coding, (best, best_work), price, margin)
        || (coding.1.cost(coding.0) + time / (margin as u64) < time && price.capped(1, coding.1.cost(coding.0), time))
}

/// A coding, its decoding work, and the coding (with its work) that approximate copies were
/// taken over, if they were.
type Chosen = ((Vec<u8>, Layout), Work, Option<((Vec<u8>, Layout), Work)>);

/// A coding and, for a segment of a delta at a level that prices decoding time, its [`Timed`].
type Coded = ((Vec<u8>, Layout), Option<Timed>);

/// A finished coding set aside for the level chain, with its modelled decoding time
/// ([`Shared::alternatives`]).
pub(crate) type SetAside = ((Vec<u8>, Layout), u64);

/// A coding and its modelled decoding time where the level prices it.
pub(crate) type Coding = ((Vec<u8>, Layout), Option<u64>);

/// A segment's modelled decoding time (beyond the delta's start) and, where it took
/// approximate copies, the coding without them and its time.
pub(crate) struct Timed {
    time: u64,
    without: Option<((Vec<u8>, Layout), u64)>,
}

/// `chosen` with its [`Timed`].
fn timed((coding, work, passed): Chosen) -> Coded {
    let time = work.segment_cost(coding.0.len());
    let without = passed.map(|(other, work)| {
        let time = work.segment_cost(other.0.len());
        (other, time)
    });
    (coding, Some(Timed { time, without }))
}

/// Level 3's price for decoding time over the segments of a delta (`codings`, decoding from a
/// `base_len`-byte base): approximate copies, taken in each segment where smaller, are kept
/// where the delta's size `(1 + (s - 1) / price)` is smallest, `s` its modelled slowdown over
/// the delta without them, within the level's `cap` ([`Config::slowdown_cap`]), both times with
/// the decoding around the delta (`outer`, [`Config::outer_work`]): the segments that save the
/// most per unit of time first. A segment's own size and time are not the
/// delta's (a segment 1.9% smaller for a 6.5x slowdown of its own was 1.18x for the delta).
/// Returns the segments' modelled decoding time (beyond the delta's start and the decoding
/// around it), if all have one.
fn price_segments(codings: &mut [(Vec<u8>, Layout)], timed: Vec<Option<Timed>>, (price, cap, outer): (usize, u16, u64), base_len: usize) -> Option<u64> {
    if timed.iter().all(|t| t.as_ref().is_none_or(|t| t.without.is_none())) || crate::tune::get("SEGPRICE", 1) == 0 {
        return timed.iter().map(|t| t.as_ref().map(|t| t.time)).sum();
    }
    let start = BASE_COST * base_len as u64 / COST_SCALE;
    let (mut size, mut time) = (0u64, start + outer);
    // Each segment that took approximate copies: what they save and what they cost; and its
    // coding without them.
    let (mut gains, mut withouts) = (Vec::new(), Vec::new());
    for (k, (coding, t)) in codings.iter().zip(timed).enumerate() {
        let t = t?;
        if let Some((without, faster)) = t.without {
            size += without.0.len() as u64;
            time += faster;
            let saved = without.0.len().saturating_sub(coding.0.len()) as u64;
            gains.push((k, saved, t.time.saturating_sub(faster)));
            withouts.push(without);
        } else {
            size += coding.0.len() as u64;
            time += t.time;
        }
    }
    // By bytes saved per unit of time, larger first (few segments: picked one at a time).
    let first = |a: (usize, u64, u64), b: (usize, u64, u64)| {
        (u128::from(a.1) * u128::from(b.2)).cmp(&(u128::from(b.1) * u128::from(a.2))).then(b.0.cmp(&a.0))
    };
    let mut left: Vec<usize> = (0..gains.len()).collect();
    let mut order = Vec::with_capacity(left.len());
    while let Some(i) = (0..left.len()).max_by(|&x, &y| first(gains[left[x]], gains[left[y]])) {
        order.push(left.swap_remove(i));
    }
    // `size (1 + (s - 1) / price)` scaled by `price` and the time without approximate copies.
    let price = price as u64;
    let fastest = time;
    let value = |size: u64, time: u64| u128::from(size) * u128::from((price - 1) * fastest + time);
    let (mut best, mut keep) = (value(size, time), 0);
    for (n, &(_, saved, slower)) in order.iter().map(|&g| &gains[g]).enumerate() {
        size -= saved;
        time += slower;
        // The level's cap on decoding time, for the delta (see `clearly_pays`).
        if !capped_at(1, cap, true, time, fastest) {
            break;
        }
        if value(size, time) < best {
            (best, keep) = (value(size, time), n + 1);
        }
    }
    #[cfg(feature = "knobs")]
    if crate::tune::get("SEGPRINT", 0) == 1 {
        let g: Vec<_> = order.iter().map(|&g| gains[g]).collect();
        std::eprintln!("NDTSEG segments {} fastest {fastest} size {size} time {time} keep {keep} of {g:?}", codings.len());
    }
    // The kept segments' slowdowns on the time without approximate copies (the loop above may
    // have stopped at the cap before reaching the others).
    let time = fastest + order[..keep].iter().map(|&g| gains[g].2).sum::<u64>();
    for &g in &order[keep..] {
        codings[gains[g].0] = core::mem::replace(&mut withouts[g], (Vec::new(), Layout::Fast));
    }
    Some(time - start - outer)
}

/// How decoding time weighs in [`clearly_smaller`]: the level's [`Config::slowdown_price`]
/// (0: not at all), and the size and modelled decode time of a faster coding the candidate
/// must also beat, if any.
#[derive(Clone, Copy)]
struct Price {
    rate: usize,
    faster: Option<(usize, u64)>,
    /// Where the level caps decoding time: [`Config::slowdown_cap`], and the modelled cycles
    /// that are not the coding's own (a segment's: the delta's start).
    cap: Option<(u16, u64)>,
    /// The coding's share of [`Config::outer_work`] (by its bytes), which the cap and the price
    /// count.
    outer: u64,
    /// Where [`approximate`] weighs all its choices ([`Config::approx_priced`]): the modelled
    /// time of the fastest coding it started from, against which the price and the cap weigh
    /// every candidate; else each is capped against the coding it would replace.
    fastest: Option<u64>,
}

impl Config {
    /// Of bodies coded at this level and each level below it (`(size, modelled decoding time
    /// beyond the start)`, this level's first, then from a `base_len`-byte base), the one this
    /// level keeps: within its cap of the fastest, the smallest (weighed by the level's price
    /// where it prices its mixed models, [`Config::mixed_priced`], as the bodies differ mostly in
    /// those), the lower level on ties; `None` where the level does not cap decoding time
    /// (then the smallest is kept). By size alone a lower level's smaller body was kept however
    /// slowly it decoded (an ARM64 rg build at level 4: level 3's body at 2.1x the fastest
    /// candidate of level 4, whose own body had refused that coding). The words layer weighs
    /// its delta against the plain one the same way ([`crate::words`]): before, where a lower
    /// level's body was kept, the layer's delta won by size and decoded more slowly still (LOG
    /// 2026-11-07 core round 20). Research: `NDT_BODYCAP=0` by size alone, `NDT_BODYPRICE=1`
    /// priced at every level.
    pub(crate) fn chosen_body(self, bodies: &[(usize, u64)], base_len: usize) -> Option<usize> {
        self.chosen_body_with(bodies, base_len, None)
    }

    /// [`Config::chosen_body`], where body `default` (the default level's, coded under that
    /// level's own cap and price) is never refused for its decoding time: a level above the
    /// default decodes no slower than it where the user accepts its decode. The level's cap of a
    /// faster own body had refused it (level 4 of Go programs, which drop approximate copies for
    /// that cap: lazydocker x64 290 KB against level 3's 91 KB; lever panel proposal 3, exec
    /// round 76). Research: `NDT_DEFAULTFREE=0` capped as the others.
    pub(crate) fn chosen_body_with(self, bodies: &[(usize, u64)], base_len: usize, default: Option<usize>) -> Option<usize> {
        if crate::tune::get("BODYCAP", 1) == 0 {
            return None;
        }
        let (cap, _) = capped_from(self, 0)?;
        let start = decode_start(base_len);
        let fastest = bodies.iter().map(|b| b.1 + start).min()?;
        let priced = self.mixed_priced || crate::tune::get("BODYPRICE", 0) == 1;
        let rate = if priced { self.slowdown_price } else { 0 };
        // The decoding around the bodies (a layer's, [`Config::outer_work`]) on both sides, as
        // the cap counts it everywhere else.
        let price = Price { rate, faster: None, cap: Some((cap, 0)), outer: self.outer(), fastest: Some(fastest) };
        bodies
            .iter()
            .enumerate()
            .rev()
            .filter(|&(k, &(_, time))| default == Some(k) && crate::tune::get("DEFAULTFREE", 1) == 1 || price.capped(10, time + start, fastest))
            .min_by_key(|&(_, &(size, time))| price.weighed(size, time + start))
            .map(|(k, _)| k)
    }

    /// `pays` within the level's cap of `fastest` ([`capped_at`]) where the level caps decoding
    /// time ([`capped_from`]).
    pub(crate) fn capped(self, site: u8, pays: bool, time: u64, fastest: u64) -> bool {
        let outer = self.outer();
        capped_from(self, 0).map_or(pays, |(cap, _)| capped_at(site, cap, pays, time + outer, fastest + outer))
    }
}

/// The modelled cycles of a decoding's start and its `base_len`-byte base, which the times of
/// [`Config::chosen_body`]'s bodies leave out.
pub(crate) fn decode_start(base_len: usize) -> u64 {
    (start_cost() + BASE_COST * base_len as u64) / COST_SCALE
}

/// [`Price::cap`] for a coding at `cfg`'s level: decoding time is capped where the level
/// prices it.
fn capped_from(cfg: Config, start: u64) -> Option<(u16, u64)> {
    (cfg.slowdown_price > 0 && cfg.slowdown_cap > 0).then_some((cfg.slowdown_cap, start))
}

impl Price {
    /// Whether a coding decoding in `time` is within the cap of the fastest coding (`replaced`:
    /// the time of the coding it would replace, where no fastest is fixed); `site`: see
    /// [`capped_at`].
    fn capped(self, site: u8, time: u64, replaced: u64) -> bool {
        self.cap.is_none_or(|(cap, start)| {
            let fastest = self.fastest.unwrap_or_else(|| {
                let faster = self.faster.filter(|_| crate::tune::get("CAPREF", 0) == 1);
                faster.map_or(u64::MAX, |f| f.1).min(replaced)
            });
            capped_at(site, cap, true, time.saturating_sub(start) + self.outer, fastest.saturating_sub(start) + self.outer)
        })
    }

    /// `size (1 + (s - 1) / rate)` for a coding decoding in `time`, `s` its slowdown over
    /// `fastest`, scaled by [`Price::unit`]; the size alone without a price or a fixed fastest.
    fn weighed(self, size: usize, time: u64) -> u128 {
        let slower = match self.fastest {
            Some(fastest) if self.rate > 0 => time.saturating_sub(fastest),
            _ => 0,
        };
        size as u128 * u128::from(self.unit() + slower)
    }

    /// The weight of a coding decoding as fast as `fastest`, per byte (the decoding around the
    /// coding, [`Price::outer`], counted in its time).
    fn unit(self) -> u64 {
        match self.fastest {
            Some(fastest) if self.rate > 0 => self.rate as u64 * (fastest + self.outer).max(1),
            _ => 1,
        }
    }
}

/// Whether a coding of `size` bytes that decodes in `time` beats one of `other` bytes in
/// `other_time`: `size (1 + (s - 1) / SLOWDOWN_PRICE) < other` for its slowdown `s`.
fn pays_for_time(price: usize, (size, time): (usize, u64), (other, other_time): (usize, u64)) -> bool {
    if price == 0 {
        return true;
    }
    let price = price as u64;
    let other_time = other_time.max(1);
    let slower = time.saturating_sub(other_time);
    let size = size as u128 * u128::from(price * other_time + slower);
    size < other as u128 * u128::from(price * other_time)
}

/// At levels 1-3 a coding is taken over the coding it replaces only where its modelled decoding
/// time ([`Work::cost`]) is at most `SLOWDOWN_CAP` percent of that one's ([`capped_at`]'s sites),
/// however much smaller it is; within that the level's price ([`Config::slowdown_price`]) weighs
/// size and time as before. Not capped (priced only, or untimed), as main applies it
/// (consolidation C7; every enforcement measured worse: exec round 53, rule 2, branch
/// exec-held-cap): x86 approximate field runs and `--stream` frames; the font layer
/// (`NDT_FONTCAP`, 0); level 3's containers; the base64 layer (unpriced); the xz layer. The price alone is linear in the slowdown: level 3's `1 + (s - 1) / 20`
/// took a 3.5 MB script 15% smaller at 4-4.85x the decode cycles. At levels 0-3 decoding speed
/// comes first (user, 2026-11-06). Encoder only. The other is the coding the choice replaces
/// (approximate copies, difference literals: the adaptive coding; a joined stream: the
/// segments, and the other way round; a layer or filter: the delta without it), not the fast
/// layout where the level took the adaptive one by its slack (research `NDT_CAPREF=1`: that
/// refused what the price took and left the adaptive coding, still slower than the fast one).
const SLOWDOWN_CAP: u16 = 125;

/// Whether `time` is within `cap` percent of `fastest` (modelled cycles; 0: no cap).
fn within_cap(time: u64, fastest: u64, cap: u16) -> bool {
    cap == 0 || u128::from(time) * 100 <= u128::from(fastest) * u128::from(cap)
}

/// `pays` (a choice of a coding decoding in `time` the level would make) where `time` is
/// within `cap` percent of `fastest` ([`Config::slowdown_cap`]). Research: `NDT_CAP=0` turns
/// the cap off; `NDT_CAPPRINT=1` prints every choice it refuses with its `site` (1 approximate
/// copies, 2 difference literals, 3 the adaptive layout, 5 a joined stream, 6 segments for a
/// joined stream, 7 signature hashing, 8 the font layer, 9 the mixed literal models, 10 the body
/// of another level).
pub(crate) fn capped_at(site: u8, cap: u16, pays: bool, time: u64, fastest: u64) -> bool {
    let within = within_cap(time, fastest, cap) || crate::tune::get("CAP", 1) == 0;
    #[cfg(feature = "knobs")]
    if pays && !within_cap(time, fastest, cap) && crate::tune::get("CAPPRINT", 0) == 1 {
        std::eprintln!("NDTCAP {site} {time} {fastest}");
    }
    #[cfg(not(feature = "knobs"))]
    let _ = site;
    pays && within
}

/// Level 4's [`Config::slowdown_cap`]: the level between the default and the size-first ones
/// may decode half again as slowly as the fastest candidate for a smaller delta.
const LEVEL4_SLOWDOWN_CAP: u16 = 150;

/// The [`Config::slowdown_cap`] of level 5, which puts size first: four times the fastest
/// candidate's decoding time. Before, nothing bounded it: 24 of 5,650 tuning text deltas at
/// level 5 decoded 4-19x as slowly as the fastest candidate (LOG 2026-11-06 core round 15).
const SIZE_SLOWDOWN_CAP: u16 = 400;

/// Level 6's [`Config::slowdown_cap`]: the smallest deltas, slower to decode, ten times the
/// fastest candidate's time. Context mixing, which makes them the smallest, decodes about 2.4 K
/// cycles a literal: under level 5's 4x cap it was refused on two thirds of the tuning text
/// pairs and level 6 came within 1.1% of level 5 (LOG 2026-11-06 core round 17). Level 6 is the
/// smallest level within this cap (user decision D9, 2026-11-19: for faster decoding, level 5),
/// but some of its choices are made by size alone, whatever their decoding time: context
/// mixing and the mixed models on binary data parsed for them ([`Shared::code_ops_mixed`]), the
/// font layer (`NDT_FONTCAP`), the container layer ([`crate::container_price`]) and the call-site
/// layer (no plain alternative is coded).
const SMALLEST_SLOWDOWN_CAP: u16 = 1000;

/// [`Shared::parse_window`]'s floor, log2: 128 KiB, and at levels 0-1 1 MiB.
const MIN_PARSE_WINDOW_LOG: usize = 17;
const GREEDY_PARSE_WINDOW_LOG: usize = 20;

/// Level 3's [`Config::slowdown_price`], from its fast-layout slack: the adaptive layout,
/// decoding about 1.6x as slowly, must be 3% smaller (`3% / 0.6 = 1/20` per unit of slowdown).
pub(crate) const SLOWDOWN_PRICE: usize = 20;

/// Level 1's [`Config::slowdown_price`], from its fast-layout slack as level 3's: 25% for 1.6x
/// (`0.6 / 25% = 2.4`, rounded toward speed; level 2 codes text in the fast layout only).
/// Before, level 1 took difference literals by size alone, approximate copies 1/16 smaller: 22
/// of 2,330 tuning pairs of fair12-14 at 2.97x the decode instructions in the median (up to
/// 5.9x) for 9% smaller deltas, also 0.5% smaller ones at 1.3-1.5x the cycles; a history of a
/// 270 KB table 2.3x smaller deltas at 5x the cycles. So, the 29 changed tuning pairs decode
/// in 0.60x the cycles at the median for 4% larger deltas; 2 decode more slowly (LOG 2026-11-06).
const FAST_SLOWDOWN_PRICE: usize = 2;

/// The cost class of a coding in `layout`: a separated layout's header says whether its
/// literals are inline (with other models) or apart.
fn cost_layout(coded: &[u8], layout: Layout, models: InlineModels) -> CostLayout {
    match layout {
        Layout::Inline => CostLayout::Inline,
        Layout::Fast => CostLayout::Fast,
        Layout::Separated => {
            let inline = crate::read_varint(coded).ok().and_then(|(h, _)| {
                LiteralMode::from_bits(h & ((1 << crate::codec::MODE_BITS) - 1)).ok()
            });
            match inline {
                // The decoder's loop: binary contexts, mixed literals, else the plain one (also
                // for exact target distances or dictionary words alone).
                Some(mode) if mode.inline() && models.binary => CostLayout::InlineBinary,
                // Text's mixed models (order-2 contexts); binary data's are priced apart
                // ([`Work::mixing`]).
                Some(mode) if mode.inline() && models.mixed && models.order2 => CostLayout::InlineModels,
                Some(mode) if mode.inline() => CostLayout::Inline,
                Some(LiteralMode::Diffs) if models.exact_targets => CostLayout::SeparatedDiffs,
                _ => CostLayout::Separated,
            }
        }
    }
}

/// Approximate copies of machine code (`chained`, absolute operations), as they are and
/// extended along their diagonals, each coded with inline literals and the change flags
/// [`inline_flags`] picks: the smaller one, if below `limit` bytes. On the binary sets the
/// smaller of the two came within 0.3% of the smallest of every variant.
fn machine_copies(
    base: &[u8],
    new: &[u8],
    chained: &[(Option<Src>, usize)],
    cursor: usize,
    limit: usize,
    models: InlineModels,
) -> Option<Approximate> {
    let mut smallest: Option<Approximate> = None;
    // Each coding of canonical operations with the change flags of their absolute ones.
    let mut code = |mode: LiteralMode, ops: &[(Option<Src>, usize)]| {
        let limit = smallest.as_ref().map_or(limit, |a| a.coded.len());
        if let Some(coded) = encode_approximate(base, new, ops, cursor, mode, (limit, None), models)
            && coded.coded.len() < limit
        {
            smallest = Some(coded);
        }
    };
    code(inline_flags(base, new, chained), &canonical_ops(chained, cursor));
    // Extended after the first coding, which does not read it (and without a copy of
    // `chained`): two operation lists fewer at its peak. Where nothing extends, the second
    // coding would be the first again.
    let extended = extend_forward(base, new, chained);
    if extended != chained {
        code(inline_flags(base, new, &extended), &canonical_owned(extended, cursor));
    }
    smallest
}

/// The inline approximate mode whose change flags [`plain_flags_fit`] finds cheaper for the
/// absolute operations `ops`.
fn inline_flags(base: &[u8], new: &[u8], ops: &[(Option<Src>, usize)]) -> LiteralMode {
    if plain_flags_fit(base, new, ops) {
        LiteralMode::InlineApproximate
    } else {
        LiteralMode::InlineApproximateAhead
    }
}

/// Base copies on one diagonal with a few bytes between them merged, those bytes coded as
/// literals (differences from the base when that is smaller): `None` if few merge. `binary`:
/// not text, whose difference literals decode at a cost of their own ([`CostLayout::SeparatedDiffs`]).
fn difference_literals(
    base: &[u8],
    new: &[u8],
    absolute: &[(Option<Src>, usize)],
    cursor: usize,
    similar: usize,
    binary: bool,
) -> Option<(Vec<u8>, Work)> {
    let merged = canonical_owned(merge_diagonals(base, new, absolute, false, MIN_JOINS, MERGE_RECENT, similar)?, cursor);
    let literals = merged
        .iter()
        .filter(|op| op.0.is_none())
        .map(|op| op.1)
        .sum();
    let coded = encode_separated(base, new, &merged, literals, cursor);
    let models = InlineModels { exact_targets: binary, ..InlineModels::PLAIN };
    let work = Work::of(&merged, base.len(), new.len()).with_layout(cost_layout(&coded, Layout::Separated, models));
    Some((coded, work))
}

/// The coding of the fastest level's binary parse: the fast layout with approximate copies,
/// chained along diagonals where that removes enough operations, else as parsed (the parse
/// itself follows diagonals approximately). With `race`, the same operations also in the
/// separated layout (adaptive inline literals and approximate copies), kept if the fast one
/// is `RACE_MARGIN`% larger: about 10% smaller on binaries (a quarter on Go's), but three
/// times slower to decode. `weigh_gaps` (level 2): its fields placed both by candidates and
/// by gaps, and the cheaper kept with decoding time weighed (see `fast::encode_approx`).
fn scan_coding(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    race: bool,
    weigh_gaps: bool,
) -> (Vec<u8>, Layout) {
    let chained =
        machine_ops(base, new, ops, cursor).map(|(chained, _)| canonical_owned(chained, cursor));
    let ops = chained.as_deref().unwrap_or(ops);
    let coded = crate::fast::encode_approx(base, new, ops, cursor, weigh_gaps);
    if race && !random_literals(new, ops) {
        let mode = inline_flags(base, new, &absolute_ops(ops, cursor));
        let limit = coded.len() * 100 / (100 + RACE_MARGIN);
        if let Some(separated) =
            encode_approximate(base, new, ops, cursor, mode, (limit, None), InlineModels::PLAIN)
            && separated.coded.len() < limit
        {
            return (separated.coded, Layout::Separated);
        }
    }
    (coded, Layout::Fast)
}

/// Whether literals make up most of `new` (as coded by `ops`) and look random: compressed
/// data, which the separated layout's adaptive literals cannot code smaller, only slower.
fn random_literals(new: &[u8], ops: &[(Option<Src>, usize)]) -> bool {
    let mut counts = [0u32; 256];
    let (mut literals, mut sampled, mut i) = (0usize, 0u32, 0usize);
    for &(src, len) in ops {
        if src.is_none() {
            literals += len;
            // Up to 64 KiB of literal bytes, spread over the runs.
            for &b in new[i..i + len].iter().step_by((len >> 12).max(1)).take(1 << 12) {
                counts[usize::from(b)] += 1;
                sampled += 1;
            }
        }
        i += len;
    }
    if literals * 2 < new.len() || sampled < 4096 {
        return false;
    }
    let total = f64::from(sampled);
    let bits: f64 = counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = f64::from(c) / total;
            -p * crate::math::log2(p)
        })
        .sum();
    bits >= RANDOM_LITERAL_BITS
}

/// Order-0 entropy (bits per byte) from which [`random_literals`] calls literals random.
const RANDOM_LITERAL_BITS: f64 = 7.5;

/// How much larger (percent) the fast layout may be than the separated one and still be kept
/// in [`scan_coding`]: on binaries at 8 threads, 15% kept two thirds of what the smaller of
/// both saves (-7% against -12%) at under twice the fast layout's decoding time (three times
/// for the smaller of both).
const RACE_MARGIN: usize = 15;

/// Approximate copies of machine code, if chaining along diagonals removes enough of the
/// operations (absolute operations), the likelier smaller first: chained, and those extended
/// along the diagonals.
fn machine_ops(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
) -> Option<(Ops, Ops)> {
    let chained = (ops.len() >= QUICK_MIN_OPS)
        .then(|| {
            merge_diagonals(
                base,
                new,
                &absolute_ops(ops, cursor),
                true,
                MIN_JOINS,
                MERGE_RECENT,
                MERGE_SIMILAR,
            )
        })
        .flatten()
        .filter(|chained| chained.len() * 100 < ops.len() * APPROXIMATE_SHARE)?;
    // Extending copies along their diagonals pays where it turns literals and operations into
    // few changed bytes; where it overrides exact copies with a worse diagonal, it costs.
    let extended = extend_forward(base, new, &chained);
    let (before, after) = (
        mismatches(base, new, &chained),
        mismatches(base, new, &extended),
    );
    let removed = before.1.saturating_sub(after.1) + chained.len().saturating_sub(extended.len());
    let (first, second) =
        if after.0.saturating_sub(before.0) * EXTEND_CHANGED < removed * EXTEND_REMOVED {
            (extended, chained)
        } else {
            (chained, extended)
        };
    Some((first, second))
}

/// [`plain_flags_fit`] looks at every this many copies.
const FLAG_SAMPLE: usize = 8;

/// Whether the change flags of approximate copies cost less in the context of the whole
/// base byte before than in that of the high halves of the bytes before and after (machine
/// code differs in which predicts its changed addresses better), estimated from the entropy
/// of the flags per context over the copied bytes of every `FLAG_SAMPLE`th of the absolute
/// operations.
#[allow(clippy::cast_precision_loss)]
fn plain_flags_fit(base: &[u8], new: &[u8], ops: &[(Option<Src>, usize)]) -> bool {
    let mut plain = [[0u32; 2]; 256];
    let mut ahead = [[0u32; 2]; 256];
    let mut o = 0;
    for (n, &(src, len)) in ops.iter().enumerate() {
        if let Some(Src::Base(offset)) = src
            && n % FLAG_SAMPLE == 0
        {
            for k in 1..len.saturating_sub(1) {
                let q = offset + k;
                let changed = usize::from(new[o + k] != base[q]);
                let before = base[q - 1];
                plain[usize::from(before)][changed] += 1;
                ahead[usize::from((before & 0xf0) | (base[q + 1] >> 4))][changed] += 1;
            }
        }
        o += len;
    }
    let bits = |table: &[[u32; 2]; 256]| -> f64 {
        table
            .iter()
            .map(|&[same, changed]| {
                let (same, changed) = (f64::from(same), f64::from(changed));
                let total = same + changed;
                let bits = |x: f64| if x > 0.0 { x * crate::math::log2(total / x) } else { 0.0 };
                bits(same) + bits(changed)
            })
            .sum()
    };
    bits(&plain) < bits(&ahead)
}


/// Chaining along diagonals must leave fewer than this percentage of the operations for
/// [`scan_coding`] to take approximate copies.
const APPROXIMATE_SHARE: usize = 65;

/// The extension is taken if the bytes it newly changes, times `EXTEND_CHANGED`, are fewer
/// than the literals and operations it removes, times `EXTEND_REMOVED`.
const EXTEND_CHANGED: usize = 10;
const EXTEND_REMOVED: usize = 17;

/// Bytes of absolute operations' base copies that differ from the base, and literals.
fn mismatches(base: &[u8], new: &[u8], ops: &[(Option<Src>, usize)]) -> (usize, usize) {
    let (mut changed, mut literals, mut o) = (0, 0, 0);
    for &(src, len) in ops {
        match src {
            None => literals += len,
            Some(Src::Base(offset)) => {
                changed += differing_bytes(&base[offset..offset + len], &new[o..o + len]);
            }
            Some(_) => {}
        }
        o += len;
    }
    (changed, literals)
}

/// The approximate candidates tried after the first (`first`, from `chained`: `None` in
/// the variants), each operation list made once, from `absolute` and `chained` (taken, each
/// freed once no list needs it): the look-ahead variant of it, and the rest of its family (records when `similar` is the text
/// threshold), plus on machine code the variants [`machine_copies`] picks from. Only the
/// levels that `search` every variant try the extended records, which never won over the
/// others on the text sets, and the inline variants of machine code; the fastest level
/// (`quick`) also leaves out the look-ahead and forward-extended variants on archives, and
/// the look-ahead one on text segments of `QUICK_AHEAD_MAX` bytes or more.
#[allow(clippy::too_many_arguments)]
fn later_variants(
    base: &[u8],
    new: &[u8],
    absolute: Ops,
    chained: Ops,
    cursor: usize,
    similar: usize,
    (quick, search): (bool, bool),
) -> Variants {
    let mut variants = Vec::with_capacity(6);
    // The look-ahead flags pay off on plain text and tables, hardly on archives (zero
    // padding).
    let archive = quick && similar == TEXT_MERGE_SIMILAR && padded(new);
    // On large text at the fastest level the look-ahead flags took up to four times as long
    // as the clusters, and never ended up the smallest on the text sets.
    let large = quick && similar == TEXT_MERGE_SIMILAR && new.len() >= QUICK_AHEAD_MAX;
    if !archive && !large {
        variants.push((None, LiteralMode::ApproximateAhead));
    }
    // Each list is made from what it needs, which is freed as soon as no other list needs it:
    // the variants are coded with only their own lists held.
    if similar != TEXT_MERGE_SIMILAR {
        drop(absolute);
        let absolute_extended = extend_forward(base, new, &chained);
        drop(chained);
        variants.push((None, LiteralMode::Approximate));
        variants.push((Some(0), LiteralMode::Approximate));
        variants.push((Some(0), LiteralMode::ApproximateAhead));
        if search && !quick {
            variants.push((None, LiteralMode::InlineApproximate));
            variants.push((Some(0), inline_flags(base, new, &absolute_extended)));
        }
        return (vec![canonical_owned(absolute_extended, cursor)], variants);
    }
    // Forward extension saved nothing on the archive slices it was tuned on, but halves large
    // source tarballs (llvm, linux) for about 7% of the encode time.
    let mut lists = vec![canonical_owned(extend_forward(base, new, &chained), cursor)];
    let records = merge_diagonals(
        base,
        new,
        &absolute,
        true,
        MIN_JOINS,
        MERGE_RECENT_RECORDS,
        similar,
    )
    .unwrap_or(chained);
    drop(absolute);
    if search {
        lists.push(canonical_owned(extend_forward(base, new, &records), cursor));
    }
    lists.push(canonical_owned(records, cursor));
    variants.extend((0..lists.len()).map(|k| (Some(k), LiteralMode::ApproximateClusters)));
    (lists, variants)
}

/// [`later_variants`]' operation lists, each made once, and the variants: each one of the
/// lists (`None`: the first variant's operations) and a literal mode.
type Variants = (Vec<Ops>, Vec<(Option<usize>, LiteralMode)>);

/// Text segments from this size on skip the look-ahead approximate variant at the fastest
/// level.
const QUICK_AHEAD_MAX: usize = 1 << 20;

/// Approximate copies must make the delta smaller by at least `1/APPROXIMATE_MARGIN`, or
/// `1/QUICK_APPROXIMATE_MARGIN` at the fastest level.
const APPROXIMATE_MARGIN: usize = 32;
const QUICK_APPROXIMATE_MARGIN: usize = 16;

/// Order-0 entropy of `data` in bits.
#[allow(clippy::cast_precision_loss)]
fn order0_bits(data: &[u8]) -> f64 {
    let mut counts = [0u32; 256];
    for &b in data {
        counts[usize::from(b)] += 1;
    }
    let n = data.len() as f64;
    counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let c = f64::from(c);
            c * crate::math::log2(n / c)
        })
        .sum()
}

/// The inline coding of `ops` (with its layout: inline codings with other models are a
/// separated layout), or the separated one if there are enough literals for it to be smaller.
fn inline_or_separated(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    literals: usize,
    cursor: usize,
    inline: (Vec<u8>, Layout),
) -> (Vec<u8>, Layout) {
    if literals < SEPARATE_MIN_LITERALS {
        return inline;
    }
    let separated = encode_separated(base, new, ops, literals, cursor);
    if forced(5, separated.len() < inline.0.len()) {
        (separated, Layout::Separated)
    } else {
        inline
    }
}

/// Bytes by which the fast layout may be larger, on top of the level's percentage.
const FAST_SLACK_BYTES: usize = 2;
/// [`Config::fast_slack`] of level 2: text always in the fast layout, which decodes about
/// three times as fast as the adaptive one (records of a 6 MB CSV: 411 KB in 12 ms against
/// 259 KB in 28 ms).
const FAST_ALWAYS: u16 = u16::MAX;

/// [`Config::copy_price`] at level 2: 2 bits.
const COPY_PRICE: u32 = 2 << crate::rc::PRICE_FRAC;

/// The greedy parser codes literal-heavy deltas with separate literals without comparing.
const SEPARATE_ONLY_LITERALS: usize = 64 << 10;

/// Codes recorded `ops` with literals inline, as the decoder's default layout expects.
fn encode_inline(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    models: InlineModels,
) -> Vec<u8> {
    let enc = Encoder::new(inline_header(models, 16 + new.len() / 8));
    write_inline(base, new, ops, cursor, enc, None, Limits::size(usize::MAX), models).unwrap_or_default().0
}

/// Inline codings with fewer dictionary words are made without them, and the fast layout's
/// first form also without them.
pub(crate) const FEW_WORDS: usize = 8;

/// Soft source weights ([`crate::soft`]) take a byte of the models' header; they start
/// from no knowledge and save about that after 48-64 weighed distances (median of 435
/// tuning text deltas at level 5: 0.2 bits after 8, 6.8 after 48, 12 after 64).
pub(crate) const FEW_SOFT: usize = 64;

/// `ops` as the layouts without dictionary words take them.
fn plain_ops(ops: Ops) -> Ops {
    without_words(&ops).unwrap_or(ops)
}

/// [`without_words`] where `ops` have fewer than [`FEW_WORDS`] dictionary words, else `None`
/// without making it: with many words the fast layout held that copy through all its codings
/// for nothing (a stored zip of text and programs at level 3: 172 MB).
pub(crate) fn without_few_words(ops: &[(Option<Src>, usize)]) -> Option<Ops> {
    let mut words = ops.iter().filter(|op| is_word(op));
    if words.next().is_none() || words.nth(FEW_WORDS - 2).is_some() {
        return None;
    }
    without_words(ops)
}

/// `ops` with their dictionary words as literals, if they have any.
pub(crate) fn without_words(ops: &[(Option<Src>, usize)]) -> Option<Ops> {
    if !has_words(ops) {
        return None;
    }
    let mut out: Ops = Vec::with_capacity(ops.len());
    for &(src, len) in ops {
        let src = src.filter(|&s| crate::codec::word_ref(s).is_none());
        match (out.last_mut(), src) {
            (Some((None, run)), None) => *run += len,
            _ => out.push((src, len)),
        }
    }
    Some(out)
}

fn has_words(ops: &[(Option<Src>, usize)]) -> bool {
    ops.iter().any(is_word)
}

/// How many dictionary words `ops` has.
pub(crate) fn word_count(ops: &[(Option<Src>, usize)]) -> usize {
    ops.iter().filter(|op| is_word(op)).count()
}

fn is_word(op: &(Option<Src>, usize)) -> bool {
    op.0.is_some_and(|s| crate::codec::word_ref(s).is_some())
}

/// The inline coding of `ops` after what `enc` holds, with approximate base copies if
/// `approx` is given; `None` as soon as it would exceed `limit` bytes.
#[allow(clippy::too_many_arguments, clippy::cast_possible_truncation)]
fn write_inline(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    mut enc: Encoder,
    mut approx: Option<crate::approx::Approx>,
    limit: Limits<'_>,
    models: InlineModels,
) -> Option<(Vec<u8>, crate::approx::Work)> {
    let start = enc.len();
    let mut checked = 0u32;
    let mut model = model();
    model.set_up(models, base, new.len());
    model.seed_encoder_literals(base);
    model.predict_lengths(approx.is_none());
    let mut st = State::at(cursor);
    let mut i = 0;
    #[cfg(feature = "research")]
    stats::op_log(u32::MAX, new.len() as u32, 0.0);
    for &(src, len) in ops {
        #[cfg(feature = "research")]
        let before = enc.bits();
        match src {
            None => {
                for p in i..i + len {
                    #[cfg(feature = "research")]
                    let lit_before = enc.bits();
                    let matched = st.match_byte(base, &new[..p]);
                    model.encode_literal(
                        &mut enc,
                        &mut st,
                        (
                            crate::codec::lit_pair(new, p),
                            model.literal_slot(new, p),
                            crate::codec::older_bytes(new, p),
                        ),
                        new[p],
                        matched,
                    );
                    #[cfg(feature = "research")]
                    stats::op_log(p as u32, 0, enc.bits() - lit_before);
                }
            }
            Some(src) => {
                let offset = st.base_offset(src);
                let ctx = crate::codec::lit_pair(new, i);
                model.encode_copy(&mut enc, &mut st, (src, len), ctx, (base, &new[..i]));
                if let (Some(approx), Some(offset)) = (approx.as_mut(), offset) {
                    approx.encode(&mut enc, base, offset, &new[i..i + len], i);
                }
                #[cfg(feature = "research")]
                stats::op_log(i as u32, len as u32, enc.bits() - before);
            }
        }
        checked += 1;
        if enc.len() > limit.size || (checked.is_multiple_of(32) && limit.passed(enc.len(), approx.as_ref())) {
            give(&mut model);
            give_approx(approx);
            return None;
        }
        i += len;
    }
    give(&mut model);
    let work = approx.as_ref().map(crate::approx::Approx::encoder_work).unwrap_or_default();
    give_approx(approx);
    Some((enc.finish(start), work))
}

/// Sizes of `ops` coded as two streams: literal runs and copies, and the literals with the
/// inline models.
#[cfg(feature = "research")]
fn split_sizes(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    models: InlineModels,
) -> (usize, usize) {
    let (mut ops_model, mut lit_model) = (Model::new(), Model::new());
    ops_model.set_up(models, base, new.len());
    lit_model.set_up(models, base, new.len());
    lit_model.seed_encoder_literals(base);
    let (mut a, mut b) = (Encoder::new(Vec::new()), Encoder::new(Vec::new()));
    let mut st = State::at(cursor);
    let (mut i, mut run) = (0, 0);
    for &(src, len) in ops {
        match src {
            None => run += len,
            Some(src) => {
                let mut ost = st;
                ops_model.encode_literal_run(&mut a, &mut ost, run);
                for p in i - run..i {
                    let matched = st.match_byte(base, &new[..p]);
                    let ctx = (
                        crate::codec::lit_pair(new, p),
                        lit_model.literal_slot(new, p),
                        crate::codec::older_bytes(new, p),
                    );
                    lit_model.encode_split_literal(&mut b, ctx, new[p], matched);
                    st.push_literal();
                }
                run = 0;
                ops_model.encode_copy_body(&mut a, &mut st, (src, len), (base, &new[..i]));
            }
        }
        i += len;
    }
    ops_model.encode_literal_run(&mut a, &mut { st }, run);
    for p in i - run..i {
        let matched = st.match_byte(base, &new[..p]);
        let ctx = (
            crate::codec::lit_pair(new, p),
            lit_model.literal_slot(new, p),
            crate::codec::older_bytes(new, p),
        );
        lit_model.encode_split_literal(&mut b, ctx, new[p], matched);
        st.push_literal();
    }
    (a.finish(0).len(), b.finish(0).len())
}

/// Literal deltas smaller than this always stay inline; their decode speed does not matter.
const SEPARATE_MIN_LITERALS: usize = 1024;

/// Codes `ops` with the literals in a separate block-coded stream.
///
/// The literals are stored either as they are or, when that looks cheaper, as differences
/// from the base bytes on the diagonal of the last copy (bsdiff's trick: recompiled code
/// changes many addresses by the same amount).
fn encode_separated(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    literals: usize,
    cursor: usize,
) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(literals);
    let mut diffs = Vec::with_capacity(literals);
    let mut st = State::at(cursor);
    let mut i = 0;
    for &(src, len) in ops {
        match src {
            None => {
                let from = st.diagonal_start();
                for (k, &b) in new[i..i + len].iter().enumerate() {
                    bytes.push(b);
                    diffs.push(b.wrapping_sub(base.get(from + k).copied().unwrap_or(0)));
                }
                st.push_literals(len);
            }
            Some(src) => st.apply(src, len),
        }
        i += len;
    }
    if order0_bits(&diffs) < order0_bits(&bytes) {
        write_separated(
            base,
            new,
            ops,
            &diffs,
            LiteralMode::Diffs,
            cursor,
            Limits::size(usize::MAX),
            InlineModels::PLAIN,
        )
    } else {
        write_separated(
            base,
            new,
            ops,
            &bytes,
            LiteralMode::Raw,
            cursor,
            Limits::size(usize::MAX),
            InlineModels::PLAIN,
        )
    }
    .unwrap_or_default()
    .0
}

/// Codes `ops` whose base copies may differ from the base, with approximate copies; `None`
/// as soon as the output would exceed `limit` bytes.
#[allow(clippy::too_many_arguments)]
fn encode_approximate(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    cursor: usize,
    mode: LiteralMode,
    (limit, stop): (usize, Option<Refusal<'_>>),
    models: InlineModels,
) -> Option<Approximate> {
    // Research (`NDT_APXMODE=m`, for fitting the approximate rows): every approximate coding in
    // literal mode `m - 1` (2-6), also where only one is coded (an approximate parse).
    let mode = match crate::tune::get("APXMODE", 0).checked_sub(1) {
        Some(m @ 2..=6) => LiteralMode::from_bits(m as u64).unwrap_or(mode),
        _ => mode,
    };
    let mut bytes = Vec::new();
    let mut i = 0;
    for &(src, len) in ops {
        if src.is_none() && !mode.inline() {
            bytes.extend_from_slice(&new[i..i + len]);
        }
        i += len;
    }
    let work = Work {
        layout: match (mode.inline(), models.binary) {
            (true, true) => CostLayout::InlineBinaryApprox,
            (true, false) => CostLayout::InlineApprox,
            (false, _) => CostLayout::SeparatedApprox,
        },
        clusters: mode == LiteralMode::ApproximateClusters,
        // As `Approx::predicting` sets it.
        predicted: models.predicted && mode != LiteralMode::ApproximateClusters,
        ..Work::of(ops, base.len(), new.len())
    }
    .mixing(models);
    let limits = Limits { size: limit, time: stop.map(|stop| (work, stop)) };
    let (coded, approx) = write_separated(base, new, ops, &bytes, mode, cursor, limits, models)?;
    Some(Approximate { coded, work: Work { approx, ..work } })
}

/// Where an approximate coding stops: past `size` bytes, or where what it has coded is already
/// refused for its size and modelled decoding time (`time`: the work of its operations, whether
/// a coding of that size and time is refused, and what notes that it stopped there): both only
/// grow as it codes.
#[derive(Clone, Copy)]
struct Limits<'s> {
    size: usize,
    time: Option<(Work, Refusal<'s>)>,
}

/// Whether a coding of a size and modelled decoding time is refused, and what notes that one
/// stopped for it.
type Refusal<'s> = (&'s dyn Fn(usize, u64) -> bool, &'s core::cell::Cell<bool>);

impl Limits<'_> {
    const fn size(size: usize) -> Self {
        Self { size, time: None }
    }

    /// Whether a coding of `bytes` so far, with approximate copies of `approx`, is past them.
    fn passed(&self, bytes: usize, approx: Option<&crate::approx::Approx>) -> bool {
        if bytes > self.size {
            return true;
        }
        let Some((work, (refused, stopped))) = self.time else { return false };
        let past = refused(bytes, Work { approx: approx.map(|a| a.work).unwrap_or_default(), ..work }.cost(bytes));
        stopped.set(stopped.get() || past);
        past
    }
}

/// An approximate coding and what it costs to decode.
struct Approximate {
    coded: Vec<u8>,
    work: Work,
}

#[allow(clippy::too_many_arguments)]
fn write_separated(
    base: &[u8],
    new: &[u8],
    ops: &[(Option<Src>, usize)],
    literals: &[u8],
    mode: LiteralMode,
    cursor: usize,
    limit: Limits<'_>,
    models: InlineModels,
) -> Option<(Vec<u8>, crate::approx::Work)> {
    let mut out = Vec::with_capacity(16 + literals.len());
    crate::write_varint(
        &mut out,
        ((literals.len() as u64 + if mode.inline() { models.bits() } else { 0 })
            << crate::codec::MODE_BITS)
            | mode as u64,
    );
    crate::rans::encode(literals, &mut out);
    let start = out.len();
    let mut enc = Encoder::new(out);
    if mode.inline() {
        return write_inline(
            base,
            new,
            ops,
            cursor,
            enc,
            approx_model(mode).map(|a| a.predicting(models.predicted)),
            limit,
            models,
        );
    }
    let mut model = model();
    model.exact_targets(mode != LiteralMode::Raw);
    let mut approx = approx_model(mode).map(|a| a.predicting(models.predicted));
    model.predict_lengths(approx.is_none());
    let mut st = State::at(cursor);
    let (mut run, mut checked) = (0, 0u32);
    let mut i = 0;
    for &(src, len) in ops {
        match src {
            None => run += len,
            Some(src) => {
                model.encode_literal_run(&mut enc, &mut st, run);
                run = 0;
                let offset = st.base_offset(src);
                model.encode_copy_body(&mut enc, &mut st, (src, len), (base, &new[..i]));
                if let (Some(approx), Some(offset)) = (approx.as_mut(), offset) {
                    approx.encode(&mut enc, base, offset, &new[i..i + len], i);
                }
                checked += 1;
                if enc.len() > limit.size || (checked.is_multiple_of(32) && limit.passed(enc.len(), approx.as_ref())) {
                    give(&mut model);
                    give_approx(approx);
                    return None;
                }
            }
        }
        i += len;
    }
    if run > 0 {
        model.encode_literal_run(&mut enc, &mut st, run);
    }
    give(&mut model);
    let work = approx.as_ref().map(crate::approx::Approx::encoder_work).unwrap_or_default();
    give_approx(approx);
    Some((enc.finish(start), work))
}

#[cfg(feature = "research")]
#[doc(hidden)]
#[allow(clippy::format_collect, clippy::cast_possible_wrap)]
pub mod stats {
    use crate::prelude::*;
    use core::cell::RefCell;

    thread_local! {
        static BITS: RefCell<[u64; 32]> = const { RefCell::new([0; 32]) };
    }

    thread_local! {
        static PROBS: RefCell<Vec<(u64, u64)>> = const { RefCell::new(Vec::new()) };
    }

    /// Accumulates the probabilities a model ended with, for training priors.
    pub(crate) fn record_probs(probs: &[u16]) {
        PROBS.with(|acc| {
            let mut acc = acc.borrow_mut();
            acc.resize(probs.len(), (0, 0));
            for (a, &p) in acc.iter_mut().zip(probs) {
                let count = u64::from(p >> 12);
                if count > 0 {
                    a.0 += u64::from((p & 0xfff) ^ 0x800) * count;
                    a.1 += count;
                }
            }
        });
    }

    /// Weighted mean of the recorded probabilities, 0 where nothing was seen.
    #[must_use]
    #[allow(clippy::cast_possible_truncation)]
    pub fn take_priors() -> Vec<u16> {
        PROBS.with(|acc| {
            acc.borrow()
                .iter()
                .map(|&(sum, n)| {
                    if n >= 8 {
                        (sum / n).clamp(32, 4064) as u16
                    } else {
                        0
                    }
                })
                .collect()
        })
    }

    thread_local! {
        static LITERALS: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    thread_local! {
        static OPS: RefCell<String> = const { RefCell::new(String::new()) };
    }

    /// Records the chosen operations as text lines: `L <run> <byte before> <hex bytes> <byte
    /// before that>` for literal runs,
    /// `C <kind> <len> <signed distance> <base offset> <byte before>` for copies, kind being
    /// r0..r3, d (diagonal), b (base, distance from the cursor) or t (target, distance back),
    /// and `E <last byte>` at the end.
    pub(crate) fn dump_ops(new: &[u8], ops: &[(Option<crate::codec::Src>, usize)], cursor: usize) {
        use crate::codec::{DIAGONAL, Src, State};
        use core::fmt::Write;
        let mut st = State::at(cursor);
        let mut text = String::new();
        let mut i = 0;
        for &(src, len) in ops {
            match src {
                None => {
                    let hex: String = new[i..i + len].iter().map(|b| format!("{b:02x}")).collect();
                    let before = if i == 0 { 0 } else { new[i - 1] };
                    let earlier = if i < 2 { 0 } else { new[i - 2] };
                    let _ = writeln!(text, "L {len} {before:02x} {hex} {earlier:02x}");
                    for _ in 0..len {
                        st.push_literal();
                    }
                }
                Some(src) => {
                    let (kind, dist) = match src {
                        Src::Rep(DIAGONAL) => ("d".to_owned(), 0i64),
                        Src::Rep(k) => (format!("r{k}"), 0),
                        Src::Base(o) => ("b".to_owned(), o as i64 - st.reps[0] as i64),
                        Src::Target(d) => ("t".to_owned(), d as i64),
                    };
                    let at = st.base_offset(src).map_or(-1, |o| o as i64);
                    let before = if i == 0 { 0 } else { new[i - 1] };
                    let _ = writeln!(text, "C {kind} {len} {dist} {at} {before:02x}");
                    st.apply(src, len);
                }
            }
            i += len;
        }
        let _ = writeln!(text, "E {:02x}", new.last().copied().unwrap_or(0));
        OPS.with(|o| o.borrow_mut().push_str(&text));
    }

    /// Operation lines recorded since the last call.
    #[must_use]
    pub fn take_ops() -> String {
        OPS.with(|o| core::mem::take(&mut *o.borrow_mut()))
    }

    thread_local! {
        static OP_LOG: RefCell<Vec<(u32, u32, f32)>> = const { RefCell::new(Vec::new()) };
    }

    /// Records an inline coding's operation: position, copy length (0: a literal) and coded
    /// bits; `u32::MAX` and the new data's length start a coding.
    pub(crate) fn op_log(at: u32, len: u32, bits: f64) {
        #[allow(clippy::cast_possible_truncation)]
        OP_LOG.with(|l| l.borrow_mut().push((at, len, bits as f32)));
    }

    /// Operations [`op_log`] recorded since the last call.
    #[must_use]
    pub fn take_op_log() -> Vec<(u32, u32, f32)> {
        OP_LOG.with(|l| core::mem::take(&mut *l.borrow_mut()))
    }

    pub(crate) fn literal_byte(b: u8) {
        LITERALS.with(|l| l.borrow_mut().push(b));
    }

    /// Literal bytes emitted since the last call.
    #[must_use]
    pub fn take_literals() -> Vec<u8> {
        LITERALS.with(|l| core::mem::take(&mut *l.borrow_mut()))
    }

    pub(crate) fn add(slot: usize, price: u32) {
        BITS.with(|b| b.borrow_mut()[slot] += u64::from(price));
    }

    /// Accumulated price statistics in bits: literals, copies, then per copy kind
    /// (rep0, rep, base, target) flags/distance/length, then copy counts per kind.
    #[must_use]
    pub fn take() -> [u64; 32] {
        BITS.with(|b| core::mem::take(&mut *b.borrow_mut()).map(|x| x >> crate::rc::PRICE_FRAC))
    }
}

#[cfg(test)]
mod tests {
    use crate::prelude::*;
    use super::{BaseIndex, Config, MAX_INDEXED, MAX_SLOTS_LOG2, MIN_BASE_COPY, NEAR_BATCH, REPEAT_LEN, SA_BUDGET, TargetIndex};

    /// Inside a layer that expanded its input, levels 4-6 (the configurations with the suffix
    /// array) build it over at most the input and `SA_BUDGET` more; plain inputs and the text
    /// array of levels 2 and 3 keep the whole limit.
    #[test]
    fn an_expansion_bounds_the_suffix_array() {
        let whole = crate::sa::MAX_INPUT;
        for level in [5, 6] {
            assert_eq!(Config::level(level).with_expansion(0, SA_BUDGET).sa_max(), whole);
            assert_eq!(Config::level(level).with_expansion(1 << 20, SA_BUDGET).sa_max(), (1 << 20) + SA_BUDGET);
            assert_eq!(Config::level(level).with_expansion((3 << 20) - 1, SA_BUDGET).sa_max(), (2 << 20) + SA_BUDGET);
            assert_eq!(Config::level(level).with_expansion(whole, SA_BUDGET).sa_max(), whole);
        }
        assert_eq!(Config::level(3).with_expansion(1 << 20, SA_BUDGET).sa_max(), whole);
    }

    /// Level 4 refuses a smaller body beyond its cap of the fastest, unless it is the default
    /// level's (`chosen_body_with`): lazydocker x64's level 3 body at 1.66x level 4's own.
    #[test]
    fn the_default_levels_body_is_never_refused_for_its_time() {
        let cfg = Config::level(5).single();
        let bodies = [(290_267, 107_620_341), (98_098, 178_522_814)];
        assert_eq!(cfg.chosen_body(&bodies, 0), Some(0));
        assert_eq!(cfg.chosen_body_with(&bodies, 0, Some(1)), Some(1));
        // A smaller body that is not the default level's stays refused.
        assert_eq!(cfg.chosen_body_with(&bodies, 0, Some(0)), Some(0));
    }

    /// `repeats_before` finds a sample's bytes copied to any earlier start, whatever its
    /// distance from the positions read, and nothing in data that does not repeat.
    #[test]
    fn repeats_found_at_any_start() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut data: Vec<u8> = (0..1 << 16)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[0]
            })
            .collect();
        let fresh: Vec<usize> = (0..40).map(|k| 1000 + k * 1500).collect();
        assert_eq!(super::repeats_before(&data, &fresh, REPEAT_LEN), 0);
        // Each sample's bytes copied before it, to starts of every remainder.
        let samples: Vec<usize> = (0..40).map(|k| 4000 + k * 1500).collect();
        for (k, &i) in samples.iter().enumerate() {
            let from = 100 + k * 97;
            data.copy_within(i..i + REPEAT_LEN, from);
        }
        assert_eq!(super::repeats_before(&data, &samples, REPEAT_LEN), samples.len());
        // A copy one byte short is not a repeat.
        data[100 + REPEAT_LEN - 1] ^= 1;
        assert_eq!(super::repeats_before(&data, &samples, REPEAT_LEN), samples.len() - 1);
        assert_eq!(super::repeats_before(&data, &samples[..1], REPEAT_LEN), 0);
    }

    /// Direct inserts fill a table exactly as batched ones and one position at a time do:
    /// strides with and without the `far` positions left out, tags, all bucket widths.
    #[test]
    fn direct_inserts_match() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let data: Vec<u8> = (0..20_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                b"abcdefgh"[(state % 8) as usize]
            })
            .collect();
        let same_slots = |a: &BaseIndex, b: &BaseIndex| {
            let (ma, mb) = (a.value_mask(), b.value_mask());
            a.slots.len() == b.slots.len()
                && a.slots.iter().zip(&b.slots).all(|(&sa, &sb)| {
                    let va = (sa & ma).checked_sub(a.floor).filter(|&v| v > 0).map(|v| (sa & a.tag_mask, v));
                    let vb = (sb & mb).checked_sub(b.floor).filter(|&v| v > 0).map(|v| (sb & b.tag_mask, v));
                    va == vb
                })
        };
        for (dense, far) in [(1, 8), (1, 2), (4, 16), (3, 10), (2, usize::MAX), (5, 7)] {
            for tags in [false, true] {
                for (start, end) in [(0, 512), (513, 4000), (19_000, 20_000), (7, 7)] {
                    let mut direct = BaseIndex::with_tags(4096, 4, data.len(), tags, MAX_SLOTS_LOG2);
                    let mut batched = BaseIndex::with_tags(4096, 4, data.len(), tags, MAX_SLOTS_LOG2);
                    assert!(direct.insert_direct(&data, (start, end), dense, far));
                    for from in (start..end).step_by(NEAR_BATCH * dense) {
                        batched.insert_block(&data, (from, (from + NEAR_BATCH * dense).min(end)), dense, far);
                    }
                    let same = (0..data.len() - 8).all(|p| direct.bucket(&data, p).eq(batched.bucket(&data, p)));
                    assert!(same, "{dense} {far} {tags} {start}");
                    for span in [4096, 1 << 17] {
                        let mut spaced = BaseIndex::with_tags(span, 4, data.len(), tags, MAX_SLOTS_LOG2);
                        let mut batched = BaseIndex::with_tags(span, 4, data.len(), tags, MAX_SLOTS_LOG2);
                        assert!(spaced.insert_spaced(&data, (start, end), dense, far));
                        for from in (start..end).step_by(NEAR_BATCH * dense) {
                            batched.insert_block(&data, (from, (from + NEAR_BATCH * dense).min(end)), dense, far);
                        }
                        assert!(same_slots(&spaced, &batched), "{dense} {far} {tags} {start} {span}");
                    }
                }
            }
        }
        for (ways, span) in [1, 2, 4, 8].into_iter().flat_map(|ways| [(ways, 2048), (ways, 1 << 17)]) {
            let mut direct = TargetIndex::new(span, ways, data.len(), MAX_SLOTS_LOG2);
            let mut single = TargetIndex::new(span, ways, data.len(), MAX_SLOTS_LOG2);
            for range in [(1, 300), (300, 301), (5000, 4000), (19_990, 20_000)] {
                super::insert_path_range(&mut direct, &data, range);
                for p in range.0..range.1 {
                    single.insert(&data, p);
                }
            }
            let same = direct.slots.len() == single.slots.len()
                && direct.slots.iter().zip(&single.slots).all(|(&sa, &sb)| {
                    sa.checked_sub(direct.floor).filter(|&v| v > 0) == sb.checked_sub(single.floor).filter(|&v| v > 0)
                });
            assert!(same, "{ways} {span}");
        }
    }

    /// Filling a table puts every position where inserting them one at a time does: tables in
    /// cache and larger, all bucket widths, tags, runs that reach the end of the data, data
    /// shorter than a key.
    #[test]
    fn fills_match_inserts() {
        let mut state = 0x6a09_e667_f3bc_c908u64;
        let data: Vec<u8> = (0..30_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                b"abcdefgh"[(state % 8) as usize]
            })
            .collect();
        let n = data.len();
        let runs = [(0, 3, 9000), (5, 1, 200), (n - 300, 1, 300), (n - 40, 7, 6)];
        for len in [n, 7, 3] {
            let data = &data[..len];
            for (ways, span, tags) in [1, 2, 4, 8, 3]
                .into_iter()
                .flat_map(|ways| [(ways, 1 << 10, false), (ways, 1 << 10, true), (ways, 1 << 17, false), (ways, 1 << 17, true)])
            {
                let mut filled = BaseIndex::with_tags(span, ways, len, tags, MAX_SLOTS_LOG2);
                let mut single = BaseIndex::with_tags(span, ways, len, tags, MAX_SLOTS_LOG2);
                filled.fill(data, &runs, 1);
                for &(start, step, count) in &runs {
                    for k in 0..count {
                        single.insert(data, start + k * step);
                    }
                }
                let (mf, ms) = (filled.value_mask(), single.value_mask());
                let same = filled.slots.len() == single.slots.len()
                    && filled.slots.iter().zip(&single.slots).all(|(&sa, &sb)| {
                        let va = (sa & mf).checked_sub(filled.floor).filter(|&v| v > 0).map(|v| (sa & filled.tag_mask, v));
                        let vb = (sb & ms).checked_sub(single.floor).filter(|&v| v > 0).map(|v| (sb & single.tag_mask, v));
                        va == vb
                    });
                assert!(same, "{len} {ways} {span} {tags}");
            }
        }
    }

    /// The share test is that of counting every sampled byte, UTF-8 validated in each sampled
    /// chunk: ASCII, other scripts, broken sequences, zero padding, sizes around the sampling.
    #[test]
    fn printable_share_is_exact() {
        use super::{TEXT_SAMPLE_CHUNK, TEXT_SAMPLE_CHUNKS};
        fn share(data: &[u8]) -> usize {
            let step = (data.len() / TEXT_SAMPLE_CHUNK / TEXT_SAMPLE_CHUNKS).max(1);
            let (mut printable, mut other) = (0, 0);
            for chunk in data.chunks(TEXT_SAMPLE_CHUNK).step_by(step) {
                let text = chunk.iter().filter(|&&b| (0x20..0x7f).contains(&b) || b"\t\n\r".contains(&b)).count();
                let high = chunk.iter().filter(|&&b| b >= 0x80).count();
                let text = if high > 0 && super::utf8(chunk) { text + high } else { text };
                printable += text;
                other += chunk.len() - text - chunk.iter().map(|&b| usize::from(b == 0)).sum::<usize>();
            }
            (printable * 100).checked_div(printable + other).unwrap_or(100)
        }
        let mut state = 0x243f_6a88_85a3_08d3u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let pieces: [&[u8]; 6] = ["Привет, мир! ".as_bytes(), b"plain text, line\n", b"\0\0\0\0", b"\xff\xfe\x80", "日本語".as_bytes(), b"\x01\x02\x7f\t"];
        for len in [0, 1, 700, 1023, 1024, 1025, 5000, 16 * 1024 + 7, 40_000, 300_001] {
            for mix in 0..12u64 {
                let mut data = Vec::with_capacity(len);
                while data.len() < len {
                    let r = next();
                    // Mostly one kind of text per sample, with some of the others in it.
                    let k = if r % 8 < 6 { (mix % 6) as usize } else { (r >> 8) as usize % 6 };
                    data.extend_from_slice(pieces[k]);
                }
                data.truncate(len);
                let want = share(&data);
                for at_least in [0, 1, 50, 69, 70, 71, 89, 90, 91, 100] {
                    assert_eq!(super::printable_at_least(&data, at_least), want >= at_least, "{len} {mix} {at_least} {want}");
                }
            }
        }
    }

    /// A reused table finds only what was inserted since, also once its floor would pass
    /// the largest slot value and it is cleared instead, with tags or without.
    #[test]
    fn reused_tables_start_empty() {
        let data: Vec<u8> = (0..4096u32).map(|i| (i * 7 % 251) as u8).collect();
        for len in [data.len(), MAX_INDEXED / 3, MAX_INDEXED / 300] {
            for round in 0..12 {
                let mut index = BaseIndex::with_tags(1024, 4, len, round % 3 != 0, MAX_SLOTS_LOG2);
                assert!(
                    (0..data.len() - 8).all(|p| index.bucket(&data, p).next().is_none()
                        && index.bucket_tagged(&data, p).next().is_none()),
                    "round {round}"
                );
                index.insert(&data, 100 + round);
                let found: Vec<usize> = index.bucket(&data, 100 + round).collect();
                assert_eq!(found, [100 + round]);
                assert!(index.bucket_tagged(&data, 100 + round).eq([100 + round]));
            }
        }
    }

    /// A tagged index holds the same positions as a plain one, alternating reused tables of
    /// both kinds, and its tagged lookups pass over only candidates that match fewer than
    /// `MIN_BASE_COPY` bytes, also in tables of fewer than 16 bits of buckets, whose
    /// candidates can start with the same `MIN_BASE_COPY` bytes.
    #[test]
    fn tags_keep_every_match() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        // Random bytes from a small alphabet: many repeats, many bucket collisions.
        let data: Vec<u8> = (0..1 << 16)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                b"abcdefghijklmnop"[(state >> 32) as usize % 16]
            })
            .collect();
        let runs = [(0, 3, (data.len() - 8) / 3)];
        let (mut kept, mut passed) = (0, 0);
        for (round, span) in [1 << 10, 1 << 10, 1 << 17, 1 << 17].into_iter().enumerate() {
            let mut plain = BaseIndex::new(span, 4, data.len(), MAX_SLOTS_LOG2);
            let mut tagged = BaseIndex::with_tags(span, 4, data.len(), round % 2 == 1, MAX_SLOTS_LOG2);
            plain.fill(&data, &runs, 1);
            tagged.fill(&data, &runs, 1);
            for i in (0..data.len() - 8).step_by(5) {
                let all: Vec<usize> = plain.bucket(&data, i).collect();
                assert_eq!(all, tagged.bucket(&data, i).collect::<Vec<_>>());
                let some: Vec<usize> = tagged.bucket_tagged(&data, i).collect();
                let matching = |p: &&usize| data[**p..**p + MIN_BASE_COPY] == data[i..i + MIN_BASE_COPY];
                assert!(all.iter().filter(matching).all(|p| some.contains(p)));
                assert!(some.iter().all(|p| all.contains(p)));
                kept += some.len();
                passed += all.len() - some.len();
            }
        }
        assert!(passed > kept / 4, "{passed} {kept}");
    }
}
