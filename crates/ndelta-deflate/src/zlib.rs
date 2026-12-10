//! A deflate that makes zlib 1.3.1's decisions: given the same settings it writes the same
//! raw deflate bytes as `deflateInit2` and `deflate(Z_FINISH)` with all input at once.
//!
//! Its window, hash chains, lazy matching and block ends follow `deflate.c`; the blocks are
//! written by `crate::trees`. Output does not depend on how a zlib caller split its input
//! (zlib only searches with enough lookahead), so one call stands for any sequence of
//! `Z_NO_FLUSH` calls ending in `Z_FINISH`. Level 0 is modelled with output buffers large
//! enough for whole stored blocks.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use crate::inflate::{Stream, Token};
use crate::trees::Blocks;

#[path = "zlib_follow.rs"]
mod follow;
#[path = "zlib_par.rs"]
mod par;
pub use follow::{Followed, Following, deflate_following, follow_tokens};
pub use par::{Piece, deflate_parallel, deflate_parallel_within, write_tokens};

/// zlib's strategies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Strategy {
    /// `Z_DEFAULT_STRATEGY`.
    #[default]
    Default,
    /// `Z_FILTERED`: lazy matching drops matches of 5 bytes or less.
    Filtered,
    /// `Z_HUFFMAN_ONLY`: literals only.
    HuffmanOnly,
    /// `Z_RLE`: matches at distance one only.
    Rle,
    /// `Z_FIXED`: the fixed codes (or stored blocks where smaller).
    Fixed,
}

impl Strategy {
    /// All of them, in zlib's numbering (0–4).
    pub const ALL: [Self; 5] = [Self::Default, Self::Filtered, Self::HuffmanOnly, Self::Rle, Self::Fixed];
}

/// Whose deflate a stream is: zlib's, or that of GNU gzip (the `gzip` tool, levels 1–9),
/// which zlib's came from: a 15-bit hash with memory level 9's blocks of up to 32,767 symbols,
/// which also end early where gzip guesses that pays (every 4096 symbols, `trees::gzip_stop`),
/// and with `--rsyncable` also after the symbol that holds a sync point (`Rsync`). Others may be
/// added, so a match on it needs a `_` arm:
///
/// ```compile_fail,E0004
/// use ndelta_deflate::zlib::Tool;
/// fn gzip(t: Tool) -> bool {
///     match t {
///         Tool::Gzip | Tool::GzipRsyncable | Tool::GzipRsyncable8K => true,
///         Tool::Zlib | Tool::Chromium | Tool::ChromiumCrc => false,
///     }
/// }
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Tool {
    /// zlib 1.3.1.
    Zlib,
    /// GNU gzip 1.13.
    Gzip,
    /// GNU gzip 1.13 `--rsyncable`.
    GzipRsyncable,
    /// The `--rsyncable` of earlier gzip builds: sync points over 8192 bytes.
    GzipRsyncable8K,
    /// Chromium's zlib (also Node.js's, which writes npm's packages; 18.20 and 20-24 checked):
    /// zlib with a hash of four bytes, `(bytes * 66521 + 66521) >> 16` (little-endian), of at
    /// least 15 bits; at memory level 8.
    Chromium,
    /// Chromium's zlib before 2022 (Node.js 14.21, 16.20 and 18.12 checked) on CPUs with CRC
    /// instructions (SSE 4.2, ARMv8): a 15-bit hash, the CRC-32C of four bytes (three from
    /// level 6 on), and the whole upper half of the window moved down at a slide; at memory
    /// level 8.
    ChromiumCrc,
}

/// The settings of `deflateInit2`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Settings {
    /// 0–9.
    pub level: u8,
    /// 1–9.
    pub mem_level: u8,
    /// 9–15 (zlib turns 8 into 9).
    pub window_bits: u8,
    /// The strategy.
    pub strategy: Strategy,
    /// Whose deflate; GNU gzip's only with memory level 9, 15 window bits and the default
    /// strategy.
    pub tool: Tool,
}

impl Default for Settings {
    /// zlib's defaults: level 6, memory level 8, a 32 KB window.
    fn default() -> Self {
        Self { level: 6, mem_level: 8, window_bits: 15, strategy: Strategy::Default, tool: Tool::Zlib }
    }
}

impl Settings {
    /// The settings packed in two bytes (level and strategy, memory level and window bits;
    /// GNU gzip's as memory level 10, with `--rsyncable` 11, the earlier `--rsyncable` 12,
    /// Chromium's 13, its earlier one 14).
    ///
    /// # Panics
    /// If the settings are out of range (as [`deflate`] does): [`Settings::from_bytes`] gives
    /// back only valid ones.
    #[must_use]
    pub fn to_bytes(self) -> [u8; 2] {
        assert!(self.valid(), "settings out of range");
        let strategy = Strategy::ALL.iter().position(|&s| s == self.strategy).unwrap_or(0);
        let mem = match self.tool {
            Tool::Zlib => self.mem_level - 1,
            Tool::Gzip => 9,
            Tool::GzipRsyncable => 10,
            Tool::GzipRsyncable8K => 11,
            Tool::Chromium => 12,
            Tool::ChromiumCrc => 13,
        };
        #[allow(clippy::cast_possible_truncation)]
        [self.level | (strategy as u8) << 4, mem | (self.window_bits - 9) << 4]
    }

    /// The settings of [`Settings::to_bytes`], if valid.
    #[must_use]
    pub fn from_bytes(bytes: [u8; 2]) -> Option<Self> {
        let (tool, mem_level) = match bytes[1] & 15 {
            9 => (Tool::Gzip, 9),
            10 => (Tool::GzipRsyncable, 9),
            11 => (Tool::GzipRsyncable8K, 9),
            12 => (Tool::Chromium, 8),
            13 => (Tool::ChromiumCrc, 8),
            m => (Tool::Zlib, m + 1),
        };
        let s = Self {
            level: bytes[0] & 15,
            strategy: *Strategy::ALL.get(usize::from(bytes[0] >> 4))?,
            mem_level,
            window_bits: (bytes[1] >> 4) + 9,
            tool,
        };
        s.valid().then_some(s)
    }

    /// Whether ndelta's encoder writes these settings: those [`candidates`] lists, level 0 only
    /// as the default's (the others write the same streams as one of these).
    #[must_use]
    pub fn canonical(self) -> bool {
        if self.level == 0 {
            return self == Self { level: 0, ..Self::default() };
        }
        match self.strategy {
            Strategy::Default | Strategy::Fixed => true,
            // Only lazy matching (levels 4-9) drops short matches.
            Strategy::Filtered => self.level >= 4,
            // The same output at every level.
            Strategy::HuffmanOnly | Strategy::Rle => self.level == 1,
        }
    }

    fn valid(self) -> bool {
        self.level <= 9
            && (1..=9).contains(&self.mem_level)
            && (9..=15).contains(&self.window_bits)
            && match self.tool {
                Tool::Zlib => true,
                Tool::Chromium | Tool::ChromiumCrc => self.mem_level == 8,
                _ => self.level > 0 && self.mem_level == 9 && self.window_bits == 15 && self.strategy == Strategy::Default,
            }
    }
}

/// zlib's level table: good, lazy (for levels 1–3 the longest match whose strings are all
/// inserted), nice, chain; levels 1–3 deflate without lazy matching.
const CONFIG: [(usize, usize, usize, usize); 10] = [
    (0, 0, 0, 0),
    (4, 4, 8, 4),
    (4, 5, 16, 8),
    (4, 6, 32, 32),
    (4, 4, 16, 16),
    (8, 16, 32, 32),
    (8, 16, 128, 128),
    (8, 32, 128, 256),
    (32, 128, 258, 1024),
    (32, 258, 258, 4096),
];

const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
const MIN_LOOKAHEAD: usize = MAX_MATCH + MIN_MATCH + 1;
/// The largest window (15 bits).
const MAX_W: usize = 1 << 15;
/// The window's bytes at any size: two of the largest windows and room past them, so that
/// reads up to 512 bytes after a position held in a `u16` need no bounds checks.
const WINDOW: usize = 2 * MAX_W + 512;
/// Positions in the window (any size) are below this; the masks with `POS - 1` below change
/// no index and only let the compiler drop the bounds checks.
const POS: usize = 2 * MAX_W;
/// Matches of 3 bytes farther than this are dropped by lazy matching.
const TOO_FAR: usize = 4096;
const MAX_STORED: usize = 65535;
/// [`find_inflated`] reads at most this many times the plain text over all its tries (and at
/// least `SEARCH_MIN` bytes).
const SEARCH_WORK: usize = 64;
const SEARCH_MIN: usize = 16 << 20;
/// Pieces ([`Chunks`]) are at least this large: each costs a deflate's set-up (up to 256 KB
/// of tables).
const MIN_CHUNK: usize = 1 << 16;

/// Deflates `plain` with `settings` as zlib does.
///
/// # Panics
/// If the settings are out of range, or where the stream cannot be held (past what a `Vec`
/// holds, or memory: on 32-bit targets, a stream of 1-2 GiB grows by half past 1 GiB).
#[must_use]
pub fn deflate(plain: &[u8], settings: Settings) -> Vec<u8> {
    assert!(settings.valid(), "settings out of range");
    let mut d = Deflater::new(plain, settings, None);
    d.run();
    d.blocks.bits.bytes()
}

/// The match candidates zlib's deflate of `plain` with `settings` tries (its hash chain steps):
/// what its time mostly follows on data with long chains.
#[must_use]
pub fn chain_steps(plain: &[u8], settings: Settings) -> u64 {
    if !settings.valid() {
        return 0;
    }
    let mut d = Deflater::new(plain, settings, None);
    d.run_counting::<true>();
    d.steps
}

/// Whether deflating `plain` with `settings` gives exactly `stream`: stops at the first
/// block whose bytes differ.
#[must_use]
pub fn reproduces(plain: &[u8], settings: Settings, stream: &[u8]) -> bool {
    if !settings.valid() {
        return false;
    }
    let mut d = Deflater::new(plain, settings, Some(stream));
    d.run();
    !d.differs && d.blocks.bits.out.len() == stream.len()
}

/// The first settings, in the order of [`candidates`], that reproduce `stream` from `plain`.
#[must_use]
pub fn find(plain: &[u8], stream: &[u8]) -> Option<Settings> {
    let inflated = crate::inflate::inflate_tokens(stream, plain.len()).ok()?;
    (inflated.plain == plain).then(|| find_inflated(&inflated, stream)).flatten()
}

/// As [`find`], for a stream already inflated with its tokens: settings that cannot give its
/// first block's length or its farthest distance are skipped, and each try stops at the
/// first token that differs.
#[must_use]
pub fn find_inflated(inflated: &Stream, stream: &[u8]) -> Option<Settings> {
    find_inflated_with(inflated, stream, usize::MAX, |n, f| (0..n).map(f).collect())
}

/// [`find_inflated`] for large streams: settings with lazy matching that agree with the stream
/// up to `piece` plain bytes are checked on the rest with [`deflate_parallel`] (pieces of
/// `piece` made by `map`), not one after another.
pub fn find_inflated_with<'a, M>(inflated: &'a Stream, stream: &[u8], piece: usize, map: M) -> Option<Settings>
where
    M: Fn(usize, &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>>,
{
    find_inflated_counted(inflated, stream, piece, map).map(|(s, _)| s)
}

/// [`find_inflated_with`] and about the match candidates ([`chain_steps`]) deflating the stream
/// with the settings tries: those of the check, of lazy settings on a long stream those of the
/// first `STEPS_PROBE` bytes, scaled to the whole (the same for any `piece`).
pub fn find_inflated_counted<'a, M>(inflated: &'a Stream, stream: &[u8], piece: usize, map: M) -> Option<(Settings, u64)>
where
    M: Fn(usize, &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>>,
{
    let blocks = &inflated.blocks;
    // Stored blocks only: level 0, or incompressible data at any level.
    let stored = Settings { level: 0, ..Settings::default() };
    if blocks.iter().all(|b| matches!(b.coding, crate::inflate::Coding::Stored { .. }))
        && reproduces(&inflated.plain, stored, stream)
    {
        return Some((stored, 0));
    }
    let (any_stored, plausible) = plausible(inflated)?;
    // Tries that agree for long cost a deflate each: a bound on the bytes read over all of
    // them keeps the search linear in the stream's size.
    let mut budget = inflated.plain.len().saturating_mul(SEARCH_WORK).max(SEARCH_MIN);
    for s in plausible {
        if budget == 0 {
            return None;
        }
        let mut d = Deflater::new(&inflated.plain, s, Some(stream));
        // Stored blocks have no tokens: then only the bytes are compared.
        if !any_stored {
            d.tokens = Some(&inflated.tokens);
        }
        // Lazy settings on at least two probes of plain text: the steps counted on the first
        // `STEPS_PROBE` bytes and scaled, and the budget charged for the probe and then the
        // whole, however the rest is checked (in pieces of `piece` with `map`, or on in one
        // deflate), so that what is found does not depend on the pieces.
        let len = inflated.plain.len();
        if par::lazy(s) && len / 2 >= STEPS_PROBE.max(1 << s.window_bits) {
            d.stop = STEPS_PROBE;
            d.slow_until_counting::<true>();
            budget = budget.saturating_sub(d.read.max(1 << 12));
            if d.differs {
                continue;
            }
            budget = budget.saturating_sub(len);
            let steps = scaled(d.steps, len, d.read);
            let same = if par::splits(s, len, piece) {
                deflate_parallel(&inflated.plain, s, piece, &map) == stream
            } else {
                d.stop = usize::MAX;
                if d.slow_until_counting::<true>() {
                    d.slow_end();
                }
                !d.differs && (any_stored || d.made == inflated.tokens.len()) && d.blocks.bits.out.len() == stream.len()
            };
            if same {
                return Some((s, steps));
            }
            continue;
        }
        d.run_counting::<true>();
        budget = budget.saturating_sub(d.read.max(1 << 12));
        if !d.differs && (any_stored || d.made == inflated.tokens.len()) && d.blocks.bits.out.len() == stream.len() {
            return Some((s, d.steps));
        }
    }
    None
}

/// Whether `inflated` has stored blocks (whose tokens are not known), and the settings, in
/// the order of [`candidates`], that may have written it: zlib ends a block when it holds
/// `lit_bufsize - 1` symbols (or at the end), GNU gzip also at multiples of 4096 and at its
/// sync points, and the window must reach the farthest copy.
fn plausible<'a>(inflated: &'a Stream<'_>) -> Option<(bool, impl Iterator<Item = Settings> + 'a)> {
    let blocks = &inflated.blocks;
    let first = blocks.first()?;
    let symbols = first.tokens.len();
    let any_stored = blocks.iter().any(|b| matches!(b.coding, crate::inflate::Coding::Stored { .. }));
    let stored_first = matches!(first.coding, crate::inflate::Coding::Stored { .. });
    // GNU gzip also ends blocks early, and with `--rsyncable` anywhere, then mostly padded
    // with an empty stored block (without one it writes what gzip does).
    let synced = blocks.iter().any(|b| !b.last && matches!(b.coding, crate::inflate::Coding::Stored { len: 0, .. }));
    let fits = move |s: &Settings| {
        let full = (1usize << (s.mem_level + 6)) - 1;
        let early = match s.tool {
            Tool::Zlib | Tool::Chromium | Tool::ChromiumCrc => false,
            Tool::Gzip => s.level > 2 && symbols.is_multiple_of(4096),
            Tool::GzipRsyncable | Tool::GzipRsyncable8K => synced,
        };
        if first.last || stored_first { symbols <= full } else { symbols == full || early }
    };
    let far = inflated
        .tokens
        .iter()
        .map(|t| if let Token::Copy { dist, .. } = *t { usize::from(dist) } else { 0 })
        .max()
        .unwrap_or(0);
    Some((any_stored, candidates().filter(move |s| s.level > 0 && fits(s) && (1usize << s.window_bits) - MIN_LOOKAHEAD >= far)))
}

/// Plain bytes on which [`find_inflated_counted`] counts the steps of lazy settings on a long
/// stream (scaled to the whole): sixteen windows of the largest, the least piece the encoder
/// checks in parallel, whatever the number of pieces.
const STEPS_PROBE: usize = 1 << 19;

/// Plain bytes on which [`find_following`] checks the settings, of the stream and of the base.
const FOLLOW_PROBE: usize = 1 << 16;

/// [`find_inflated_with`] for a stream much like a base stream deflated with the same
/// settings, checked by following `base` ([`follow_tokens`]) rather than by deflating it all:
/// settings with lazy matching that agree with the stream up to `piece` plain bytes, and the
/// exceptions with which [`deflate_following`] gives the stream (with how much it deflated).
pub fn find_following<'a, M>(inflated: &'a Stream, stream: &[u8], base: &Following<'_>, piece: usize, map: M) -> Option<(Settings, Followed)>
where
    M: Fn(usize, &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>>,
{
    let (any_stored, plausible) = plausible(inflated)?;
    let mut budget = inflated.plain.len().saturating_mul(SEARCH_WORK).max(SEARCH_MIN);
    // The base's first tokens, to check that the settings wrote it too: a base stream other
    // settings wrote leaves next to nothing to follow (npm: d3, ts-node, 98-100% deflated).
    let base_first = base.first_tokens(2 * FOLLOW_PROBE);
    for s in plausible.filter(|&s| par::lazy(s)) {
        if budget == 0 {
            return None;
        }
        // Settings are checked on the stream's start only: following checks the rest, token
        // by token, and the stream it writes is compared at the end (a check of a whole first
        // piece deflated all of a stream under 1 MiB before following it).
        let mut d = Deflater::new(&inflated.plain, s, Some(stream));
        if !any_stored {
            d.tokens = Some(&inflated.tokens);
        }
        d.stop = piece.min(FOLLOW_PROBE);
        d.slow_until();
        budget = budget.saturating_sub(d.read.max(1 << 12));
        if d.differs {
            continue;
        }
        if let Some(first) = &base_first {
            let mut b = Deflater::new(base.plain(), s, None);
            b.tokens = Some(first);
            b.stop = FOLLOW_PROBE.min(base.plain().len());
            b.slow_until();
            budget = budget.saturating_sub(b.read.max(1 << 12));
            if b.differs {
                continue;
            }
        }
        let Some(followed) = follow_tokens(&inflated.plain, s, base, Some(inflated), &[], &map) else { continue };
        budget = budget.saturating_sub(followed.deflated);
        if par::write(&inflated.plain, s, &followed.tokens, (false, usize::MAX), &map) == stream {
            return Some((s, followed));
        }
    }
    None
}

/// Input deflated in pieces, each by a deflate of its own ending in a sync flush (the last
/// one finished), as `LibreOffice`'s threaded deflater writes large zip entries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Chunks {
    /// Plain bytes per piece (at least 64 KiB).
    pub size: usize,
    /// Whether each piece's deflate starts with the 32 KB before it as its dictionary.
    pub dictionary: bool,
}

/// How a stream is written: zlib's settings, and the pieces if it is deflated in pieces.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Recipe {
    /// The settings (of every piece).
    pub settings: Settings,
    /// The pieces, if any.
    pub chunks: Option<Chunks>,
}

impl Recipe {
    /// The settings' two bytes, then for pieces a flags byte (bit 0: dictionary) and the
    /// piece size as a varint.
    ///
    /// # Panics
    /// If the settings are out of range ([`Settings::to_bytes`]).
    #[must_use]
    #[allow(clippy::disallowed_methods)] // a recipe: a few bytes
    pub fn to_bytes(self) -> Vec<u8> {
        let mut out = self.settings.to_bytes().to_vec();
        if let Some(c) = self.chunks {
            out.push(u8::from(c.dictionary));
            let mut v = c.size;
            while v >= 0x80 {
                #[allow(clippy::cast_possible_truncation)]
                out.push(v as u8 | 0x80);
                v >>= 7;
            }
            #[allow(clippy::cast_possible_truncation)]
            out.push(v as u8);
        }
        out
    }

    /// The recipe of [`Recipe::to_bytes`], if valid (all bytes used).
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let settings = Settings::from_bytes(*bytes.first_chunk::<2>()?)?;
        let rest = &bytes[2..];
        if rest.is_empty() {
            return Some(Self { settings, chunks: None });
        }
        if rest[0] > 1 || rest.len() > 6 {
            return None;
        }
        let mut size = 0u64;
        for (k, &b) in rest[1..].iter().enumerate() {
            size |= u64::from(b & 0x7f) << (7 * k);
            if b & 0x80 == 0 {
                // All bytes used, at least a minimal piece, the shortest form (no last 0).
                if k + 2 != rest.len() || size < MIN_CHUNK as u64 || (k > 0 && b == 0) {
                    return None;
                }
                // Chunks past the address space (32-bit targets) are longer than any stream
                // here: one chunk, as on 64-bit.
                let size = usize::try_from(size).unwrap_or(usize::MAX);
                return Some(Self { settings, chunks: Some(Chunks { size, dictionary: rest[0] == 1 }) });
            }
        }
        None
    }
}

/// Deflates `plain` as `recipe` says.
///
/// # Panics
/// If the settings are out of range, or where the stream cannot be held (past what a `Vec`
/// holds, or memory: on 32-bit targets, a stream of 1-2 GiB grows by half past 1 GiB).
#[must_use]
pub fn deflate_recipe(plain: &[u8], recipe: Recipe) -> Vec<u8> {
    deflate_recipe_bounded(plain, recipe, usize::MAX).expect("deflate stream past what memory or a Vec holds")
}

/// [`deflate_recipe`], or `None` for a stream of more than `max_out` bytes, given up at the
/// first block past them (or at the first that cannot be held).
///
/// # Panics
/// If the settings are out of range.
#[must_use]
pub fn deflate_recipe_bounded(plain: &[u8], recipe: Recipe, max_out: usize) -> Option<Vec<u8>> {
    let chunks = recipe.chunks.unwrap_or(Chunks { size: usize::MAX, dictionary: false });
    assert!(recipe.settings.valid() && chunks.size > 0, "settings out of range");
    let mut out = Vec::new();
    for at in (0..plain.len().max(1)).step_by(chunks.size) {
        let mut d = piece(plain, at, chunks, recipe.settings, None);
        d.max_out = max_out - out.len();
        d.run();
        if d.blocks.bits.out.len() > d.max_out || d.blocks.bits.full {
            return None;
        }
        // Grown as `append` would, but fallibly (doubled past 1 GiB on 32-bit targets, it
        // panicked, C17).
        crate::make_room(&mut out, d.blocks.bits.out.len())?;
        #[allow(clippy::disallowed_methods)] // within the room `make_room` made just before
        out.append(&mut d.blocks.bits.out);
    }
    Some(out)
}

/// [`deflate_recipe`] with the pieces of a stream deflated in pieces made by `map(n, f)`, which
/// must return `f(0)`, …, `f(n - 1)` in order (on any threads); the same bytes.
///
/// # Panics
/// If the settings are out of range, or where the stream cannot be held (past what a `Vec`
/// holds, or memory: on 32-bit targets, a stream of 1-2 GiB grows by half past 1 GiB).
#[must_use]
#[allow(clippy::disallowed_methods)] // exactly the chunks' coded bytes, held: 3.5 bytes a plain byte at most (stored blocks); ndelta calls it below an eighth of what a `Vec` holds of plain text (C24, Neon H2)
pub fn deflate_recipe_with<M>(plain: &[u8], recipe: Recipe, map: M) -> Vec<u8>
where
    M: FnOnce(usize, &(dyn Fn(usize) -> Vec<u8> + Sync)) -> Vec<Vec<u8>>,
{
    let Some(chunks) = recipe.chunks else {
        return deflate(plain, recipe.settings);
    };
    assert!(recipe.settings.valid() && chunks.size > 0, "settings out of range");
    let one = |k: usize| {
        let mut d = piece(plain, k * chunks.size, chunks, recipe.settings, None);
        d.run();
        d.blocks.bits.bytes()
    };
    map(plain.len().max(1).div_ceil(chunks.size), &one).concat()
}

/// The deflate of the piece of `plain` at `at`.
fn piece<'a>(plain: &'a [u8], at: usize, chunks: Chunks, s: Settings, target: Option<&'a [u8]>) -> Deflater<'a> {
    let end = at.saturating_add(chunks.size).min(plain.len());
    let mut d = Deflater::new(&plain[at..end], s, target);
    d.sync = end < plain.len();
    if chunks.dictionary && at > 0 {
        d.set_dictionary(&plain[at.saturating_sub(32 << 10)..at], false);
    }
    d
}

/// Whether `recipe` gives exactly `stream` from `plain`, piece by piece.
#[must_use]
pub fn reproduces_recipe(plain: &[u8], recipe: Recipe, stream: &[u8]) -> bool {
    let Some(chunks) = recipe.chunks else {
        return reproduces(plain, recipe.settings, stream);
    };
    if !recipe.settings.valid() || chunks.size == 0 {
        return false;
    }
    let mut done = 0;
    for at in (0..plain.len().max(1)).step_by(chunks.size) {
        let mut d = piece(plain, at, chunks, recipe.settings, Some(&stream[done..]));
        d.run();
        if d.differs {
            return false;
        }
        done += d.blocks.bits.out.len();
    }
    done == stream.len()
}

/// The recipe that rebuilds an inflated stream: zlib's settings ([`find_inflated`]), or for a
/// stream with an empty stored block every so many plain bytes, deflated in pieces of that
/// size (with or without dictionaries). `None` also for a stream whose blocks are not as an
/// inflate makes them.
#[must_use]
pub fn find_recipe(inflated: &Stream, stream: &[u8]) -> Option<Recipe> {
    find_recipe_with(inflated, stream, usize::MAX, |n, f| (0..n).map(f).collect())
}

/// [`find_recipe`] with [`find_inflated_with`]'s pieces.
pub fn find_recipe_with<'a, M>(inflated: &'a Stream, stream: &[u8], piece_size: usize, map: M) -> Option<Recipe>
where
    M: Fn(usize, &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>>,
{
    find_recipe_counted(inflated, stream, piece_size, map).map(|(r, _)| r)
}

/// [`find_recipe_with`] and about the match candidates the rebuild tries ([`find_inflated_counted`]:
/// of a stream in pieces, those of the first scaled to the whole).
pub fn find_recipe_counted<'a, M>(inflated: &'a Stream, stream: &[u8], piece_size: usize, map: M) -> Option<(Recipe, u64)>
where
    M: Fn(usize, &(dyn Fn(usize) -> Piece<'a> + Sync)) -> Vec<Piece<'a>>,
{
    if let Some((settings, steps)) = find_inflated_counted(inflated, stream, piece_size, map) {
        return Some((Recipe { settings, chunks: None }, steps));
    }
    let markers: Vec<usize> = inflated
        .blocks
        .iter()
        .filter(|b| !b.last && matches!(b.coding, crate::inflate::Coding::Stored { len: 0, .. }))
        .map(|b| b.plain.start)
        .collect();
    let size = *markers.first()?;
    if size < MIN_CHUNK || markers.iter().enumerate().any(|(k, &m)| (k + 1).checked_mul(size) != Some(m)) {
        return None;
    }
    // The pieces are found by the blocks' positions: a caller's stream (every field is public)
    // whose blocks are not where an inflate puts them is refused, not indexed past (the marker
    // test above multiplies the positions checked: they are not yet known to be in the text).
    if !crate::inflate::well_formed(inflated) {
        return None;
    }
    // The first piece alone: settings that rebuild it, then the whole with and without
    // dictionaries.
    let first_end = inflated.blocks.iter().position(|b| b.plain.start == size && b.plain.is_empty())?;
    let first = Stream {
        plain: alloc::borrow::Cow::Borrowed(&inflated.plain[..size]),
        consumed: 0,
        tail_bits: 0,
        blocks: inflated.blocks[..=first_end].to_vec(),
        tokens: inflated.tokens[..inflated.blocks[first_end].tokens.end].to_vec(),
        long_258: inflated.long_258,
    };
    let mut budget = inflated.plain.len().saturating_mul(SEARCH_WORK).max(SEARCH_MIN);
    for settings in candidates().filter(|s| s.level > 0) {
        if budget == 0 {
            return None;
        }
        let chunks = Chunks { size, dictionary: false };
        let mut d = piece(&inflated.plain, 0, chunks, settings, Some(stream));
        if !first.blocks.iter().any(|b| matches!(b.coding, crate::inflate::Coding::Stored { len: 1.., .. })) {
            d.tokens = Some(&first.tokens);
        }
        d.run_counting::<true>();
        budget = budget.saturating_sub(d.read.max(1 << 12));
        if d.differs {
            continue;
        }
        for dictionary in [true, false] {
            let recipe = Recipe { settings, chunks: Some(Chunks { size, dictionary }) };
            budget = budget.saturating_sub(inflated.plain.len());
            if reproduces_recipe(&inflated.plain, recipe, stream) {
                return Some((recipe, scaled(d.steps, inflated.plain.len(), d.read)));
            }
        }
    }
    None
}

/// `steps` over `read` input bytes scaled to `len`.
fn scaled(steps: u64, len: usize, read: usize) -> u64 {
    u64::try_from(u128::from(steps) * len as u128 / read.max(1) as u128).unwrap_or(u64::MAX)
}

/// The levels in the order tried.
const LEVELS: [u8; 10] = [6, 9, 1, 5, 4, 3, 2, 7, 8, 0];

/// Every setting, the common ones first: zlib's at its default memory level, GNU gzip's (also
/// `--rsyncable`), Chromium's, then zlib's at the other memory levels.
pub fn candidates() -> impl Iterator<Item = Settings> {
    let gzip = [Tool::Gzip, Tool::GzipRsyncable, Tool::GzipRsyncable8K].into_iter().flat_map(|tool| {
        LEVELS
            .into_iter()
            .filter(|&level| level > 0)
            .map(move |level| Settings { level, mem_level: 9, window_bits: 15, strategy: Strategy::Default, tool })
    });
    zlib_candidates(&[8], Tool::Zlib)
        .chain(gzip)
        .chain(zlib_candidates(&[8], Tool::Chromium))
        .chain(zlib_candidates(&[8], Tool::ChromiumCrc))
        .chain(zlib_candidates(&[9, 7, 6, 5, 4, 3, 2, 1], Tool::Zlib))
}

/// The settings of `tool` (zlib's or Chromium's) at the memory levels `mems`.
fn zlib_candidates(mems: &'static [u8], tool: Tool) -> impl Iterator<Item = Settings> {
    mems.iter().copied().flat_map(move |mem_level| {
        (9..=15u8).rev().flat_map(move |window_bits| {
            Strategy::ALL.into_iter().flat_map(move |strategy| {
                LEVELS
                    .into_iter()
                    .filter(move |&level| match strategy {
                        // The same output at every level but 0.
                        Strategy::HuffmanOnly | Strategy::Rle => level == 1,
                        // Only lazy matching drops short matches.
                        Strategy::Filtered => level >= 4,
                        _ => true,
                    })
                    .filter(move |&level| level > 0 || strategy == Strategy::Default)
                    .map(move |level| Settings { level, mem_level, window_bits, strategy, tool })
            })
        })
    })
}

/// The length of the common prefix of `a` and `b` (as long as each other), eight bytes at a
/// time.
#[inline(always)]
pub(crate) fn common(left: &[u8], right: &[u8]) -> usize {
    let mut n = 0;
    for (x, y) in left.as_chunks::<8>().0.iter().zip(right.as_chunks::<8>().0) {
        let (x, y) = (u64::from_le_bytes(*x), u64::from_le_bytes(*y));
        if x != y {
            return n + ((x ^ y).trailing_zeros() / 8) as usize;
        }
        n += 8;
    }
    n + left[n..].iter().zip(&right[n..]).take_while(|(x, y)| x == y).count()
}

/// The CRC-32C of a 32-bit word (little-endian), from 0 and not inverted: `_mm_crc32_u32(0, v)`.
#[inline(always)]
fn crc32c(v: u32) -> u32 {
    let mut c = v;
    for _ in 0..4 {
        c = CRC32C[(c & 0xff) as usize] ^ (c >> 8);
    }
    c
}

/// The byte table of the CRC-32C (Castagnoli, reflected 0x82F63B78).
const CRC32C: [u32; 256] = {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        #[allow(clippy::cast_possible_truncation)]
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 == 1 { (c >> 1) ^ 0x82F6_3B78 } else { c >> 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
};

/// GNU gzip's `--rsyncable` sync points: a position whose `win` bytes (4096; 8192 in earlier
/// builds) up to and including it sum to a multiple of `win` (from position `win` on, the
/// first one after the last sync). The block ends after the symbol that holds it, padded to a
/// byte boundary with an empty stored block. Bytes are summed in order, those of each symbol
/// after the end of the one before; a deflate with a dictionary starts with its bytes summed.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Rsync {
    sum: u64,
    pending: bool,
    win: usize,
}

impl Rsync {
    /// The sync points of `tool`, if it has any.
    pub(crate) fn of(tool: Tool) -> Option<Self> {
        let win = match tool {
            Tool::Zlib | Tool::Gzip | Tool::Chromium | Tool::ChromiumCrc => return None,
            Tool::GzipRsyncable => 4096,
            Tool::GzipRsyncable8K => 8192,
        };
        Some(Self { sum: 0, pending: false, win })
    }

    /// Sums `bytes[from..to]` (positions in the input, or in gzip's window: they agree up to
    /// the first slide, after which the window holds the `win` bytes before).
    pub(crate) fn roll(&mut self, bytes: &[u8], from: usize, to: usize) {
        let Some(bytes) = bytes.get(..to) else { return };
        for p in from..to {
            self.sum += u64::from(bytes[p]);
            if p >= self.win {
                self.sum -= u64::from(bytes[p - self.win]);
                self.pending |= self.sum.is_multiple_of(self.win as u64);
            }
        }
    }

    /// Starts as if `bytes` had been summed, without a sync point waiting (a dictionary: the
    /// deflate goes on from its end as one gzip run would).
    pub(crate) fn prime(&mut self, bytes: &[u8]) {
        self.sum = bytes[bytes.len().saturating_sub(self.win)..].iter().map(|&b| u64::from(b)).sum();
    }

    /// Whether a sync point waits (then no longer).
    pub(crate) fn take(&mut self) -> bool {
        core::mem::take(&mut self.pending)
    }
}

/// A boxed array of zeros (allocated zeroed, not built on the stack).
#[allow(clippy::disallowed_methods)] // `N`, a constant
fn zeroed<T: Copy + Default + core::fmt::Debug, const N: usize>() -> Box<[T; N]> {
    vec![T::default(); N].into_boxed_slice().try_into().expect("N elements")
}

/// zlib's `deflate_state`, for one call with all input.
#[allow(clippy::struct_excessive_bools)]
struct Deflater<'a> {
    /// Whether the input ends with a sync flush rather than the last block.
    sync: bool,
    input: &'a [u8],
    /// Input bytes read into the window.
    read: usize,
    w_size: usize,
    window: Box<[u8; WINDOW]>,
    /// The chain link of each window position. zlib's has one per position modulo the window
    /// size; the links read are the same: a candidate reachable from `strstart` is less than
    /// a window back, so the position a window after it, which shares its entry in zlib, has not
    /// been inserted yet (strings are inserted up to `strstart`). Each entry also holds the
    /// link after it (written when the position is inserted, as that one's no longer changes),
    /// so that the chain walk loads once per two candidates.
    prev: Box<[[u16; 2]; POS]>,
    head: Vec<u16>,
    ins_h: usize,
    hash_mask: usize,
    hash_shift: u32,
    block_start: isize,
    match_length: usize,
    prev_match: usize,
    match_available: bool,
    strstart: usize,
    match_start: usize,
    lookahead: usize,
    prev_length: usize,
    max_chain: usize,
    max_lazy: usize,
    good_match: usize,
    nice_match: usize,
    insert: usize,
    level: u8,
    strategy: Strategy,
    blocks: Blocks,
    /// The stream to compare with, block by block, and whether it differed.
    target: Option<&'a [u8]>,
    /// The target's tokens, compared as they are made (rejects early inside long blocks).
    tokens: Option<&'a [Token]>,
    made: usize,
    checked: usize,
    differs: bool,
    /// The input position of window position 0 (it grows by the window size at each slide).
    origin: usize,
    /// Where [`Deflater::slow_until`] stops (an input position), and the tokens of a piece
    /// deflated on its own ([`par`]), which then go there rather than into blocks.
    stop: usize,
    rec: Option<par::Rec>,
    /// Whether blocks also end where GNU gzip ends them early (levels 3–9).
    gzip_ends: bool,
    /// The sync points of `--rsyncable`.
    rsync: Option<Rsync>,
    /// Chromium's hash of four bytes ([`Tool::Chromium`]) rather than zlib's rolling one.
    chromium: bool,
    /// Match candidates tried (hash chain steps): most of deflate's time on data with long
    /// chains (the encoder's model of the decoder's rebuilds, [`find_recipe_counted`]).
    steps: u64,
    /// Its earlier CRC-32C hash ([`Tool::ChromiumCrc`]), with the mask of the bytes hashed.
    crc: Option<u32>,
    /// The most output: past it the deflate stops (as where it differs from the target).
    max_out: usize,
}

impl<'a> Deflater<'a> {
    #[allow(clippy::disallowed_methods)] // tables of the window's and the hash's size (2^15, 2^16 entries at most)
    fn new(input: &'a [u8], s: Settings, target: Option<&'a [u8]>) -> Self {
        let w_size = 1usize << s.window_bits;
        let hash_bits = match s.tool {
            Tool::Zlib => u32::from(s.mem_level) + 7,
            Tool::Chromium => (u32::from(s.mem_level) + 7).max(15),
            _ => 15,
        };
        let (good, lazy, nice, chain) = CONFIG[usize::from(s.level)];
        let lit_bufsize = 1usize << (s.mem_level + 6);
        Self {
            input,
            read: 0,
            w_size,
            // Chromium's hash reads a byte past the last position inserted, zero there (zlib's
            // window has padding).
            window: zeroed(),
            prev: zeroed(),
            head: vec![0; 1 << hash_bits],
            ins_h: 0,
            hash_mask: (1 << hash_bits) - 1,
            hash_shift: hash_bits.div_ceil(3),
            block_start: 0,
            match_length: MIN_MATCH - 1,
            prev_match: 0,
            match_available: false,
            strstart: 0,
            match_start: 0,
            lookahead: 0,
            prev_length: MIN_MATCH - 1,
            max_chain: chain,
            max_lazy: lazy,
            good_match: good,
            nice_match: nice,
            insert: 0,
            level: s.level,
            strategy: s.strategy,
            blocks: Blocks::new(lit_bufsize, s.level == 0, s.strategy == Strategy::Fixed),
            target,
            tokens: None,
            made: 0,
            checked: 0,
            differs: false,
            sync: false,
            origin: 0,
            stop: usize::MAX,
            rec: None,
            gzip_ends: matches!(s.tool, Tool::Gzip | Tool::GzipRsyncable | Tool::GzipRsyncable8K) && s.level > 2,
            rsync: Rsync::of(s.tool),
            chromium: matches!(s.tool, Tool::Chromium | Tool::ChromiumCrc),
            steps: 0,
            crc: (s.tool == Tool::ChromiumCrc).then_some(if s.level >= 6 { 0xff_ffff } else { u32::MAX }),
            max_out: usize::MAX,
        }
    }

    /// zlib's `deflateSetDictionary` (raw deflate) before any input: the window and the hash
    /// chains hold `dict` (its last window's worth). With `ahead`, as a piece of one deflate
    /// of the dictionary and the input together ([`par`]), whose window holds past the bytes
    /// read what it held a window earlier (read at the end of the input), and whose four-byte
    /// hashes (Chromium's) of the dictionary's last positions read the input's first bytes.
    fn set_dictionary(&mut self, dict: &'a [u8], ahead: bool) {
        let input = core::mem::replace(&mut self.input, &dict[dict.len().saturating_sub(self.w_size)..]);
        self.read = 0;
        self.fill_window();
        let n = self.lookahead;
        if ahead && n == self.w_size {
            self.window.copy_within(0..n, n);
        }
        if ahead && self.chromium {
            let next = &input[..input.len().min(MIN_MATCH)];
            self.window[n..n + next.len()].copy_from_slice(next);
            // One deflate inserts the positions with at least three bytes left.
            for at in 0..(n + input.len()).saturating_sub(MIN_MATCH - 1).min(n) {
                self.insert_string(at);
            }
            self.strstart = n;
            self.lookahead = 0;
        }
        while self.lookahead >= MIN_MATCH {
            let mut at = self.strstart;
            for _ in 0..self.lookahead - (MIN_MATCH - 1) {
                self.insert_string(at);
                at += 1;
            }
            self.strstart = at;
            self.lookahead = MIN_MATCH - 1;
            self.fill_window();
        }
        self.strstart += self.lookahead;
        if let Some(r) = &mut self.rsync {
            r.prime(&self.window[..self.strstart]);
        }
        #[allow(clippy::cast_possible_wrap)]
        {
            self.block_start = self.strstart as isize;
        }
        self.insert = self.lookahead;
        self.lookahead = 0;
        self.match_length = MIN_MATCH - 1;
        self.prev_length = MIN_MATCH - 1;
        self.match_available = false;
        self.input = input;
        self.read = 0;
    }

    /// Tallies a literal, checked against the target's tokens; whether the block is full.
    #[inline(always)]
    #[allow(clippy::disallowed_methods)] // a piece's recorded tokens: one a byte of the piece at most (plain / (4 x threads): 2^28 tokens on 32-bit targets, 1.5 GiB)
    fn literal(&mut self, byte: u8) -> bool {
        if let Some(r) = &mut self.rec {
            r.tokens.push(Token::Literal(byte));
            return false;
        }
        if let Some(t) = self.tokens {
            if t.get(self.made) != Some(&Token::Literal(byte)) {
                self.differs = true;
            }
            self.made += 1;
        }
        self.blocks.literal(byte) || self.gzip_end()
    }

    /// Tallies a copy, checked as [`Deflater::literal`].
    #[inline(always)]
    #[allow(clippy::disallowed_methods)] // a piece's recorded tokens: one a byte of the piece at most (plain / (4 x threads): 2^28 tokens on 32-bit targets, 1.5 GiB)
    fn copy(&mut self, dist: usize, len: usize) -> bool {
        if let Some(r) = &mut self.rec {
            #[allow(clippy::cast_possible_truncation)]
            r.tokens.push(Token::Copy { len: len as u16, dist: dist as u16 });
            return false;
        }
        if let Some(t) = self.tokens {
            #[allow(clippy::cast_possible_truncation)]
            if t.get(self.made) != Some(&Token::Copy { len: len as u16, dist: dist as u16 }) {
                self.differs = true;
            }
            self.made += 1;
        }
        self.blocks.copy(dist, len) || self.gzip_end()
    }

    /// Sums `n` bytes from `at` for `--rsyncable`.
    #[inline(always)]
    fn roll(&mut self, at: usize, n: usize) {
        if let Some(r) = &mut self.rsync {
            r.roll(&self.window[..], at, at + n);
        }
    }

    /// Whether a `--rsyncable` sync point ends the block here.
    #[inline(always)]
    fn synced(&mut self) -> bool {
        self.rsync.as_mut().is_some_and(Rsync::take)
    }

    /// Ends the block, padded to a byte boundary with an empty stored block if `pad` and not
    /// already there (GNU gzip at a sync point).
    fn end_block(&mut self, pad: bool) {
        self.flush_block(false);
        if pad {
            self.blocks.gzip_pad();
            self.check();
        }
    }

    /// Whether GNU gzip ends the block after the symbol just tallied (its `strstart` then is
    /// one past the symbol's position with lazy matching, at it without).
    #[inline(always)]
    fn gzip_end(&self) -> bool {
        self.gzip_ends && self.blocks.gzip_stop((self.strstart.cast_signed() - self.block_start).unsigned_abs())
    }

    fn run(&mut self) {
        self.run_counting::<false>();
    }

    /// [`Deflater::run`], counting the match candidates tried in [`Deflater::steps`] if `COUNT`
    /// (the encoder's checks: the decoder's deflate does not count).
    fn run_counting<const COUNT: bool>(&mut self) {
        if self.level == 0 {
            self.stored();
            return;
        }
        match self.strategy {
            Strategy::HuffmanOnly => self.huff(),
            Strategy::Rle => self.rle(),
            _ if self.level <= 3 => self.fast::<COUNT>(),
            _ => self.slow::<COUNT>(),
        }
    }

    const fn max_dist(&self) -> usize {
        self.w_size - MIN_LOOKAHEAD
    }

    #[inline(always)]
    fn update_hash(&mut self, c: u8) {
        self.ins_h = ((self.ins_h << self.hash_shift) ^ usize::from(c)) & self.hash_mask;
    }

    /// Inserts the string at `at` into its hash chain; the chain's previous head.
    #[inline(always)]
    fn insert_string(&mut self, at: usize) -> u16 {
        if self.chromium {
            let mut four = [0; 4];
            four.copy_from_slice(&self.window[at..at + 4]);
            let four = u32::from_le_bytes(four);
            let h = match self.crc {
                Some(mask) => crc32c(four & mask),
                None => four.wrapping_mul(66521).wrapping_add(66521) >> 16,
            };
            self.ins_h = h as usize & self.hash_mask;
        } else {
            self.update_hash(self.window[(at & (POS - 1)) + MIN_MATCH - 1]);
        }
        let head = self.head[self.ins_h];
        self.prev[at & (POS - 1)] = [head, self.prev[usize::from(head)][0]];
        #[allow(clippy::cast_possible_truncation)]
        {
            self.head[self.ins_h] = at as u16;
        }
        head
    }

    /// Inserts the strings at `from..to` (as [`Deflater::insert_string`] at each), the hash and
    /// the tables in registers.
    #[inline(always)]
    fn insert_strings(&mut self, from: usize, to: usize) {
        if self.chromium || from >= to {
            for at in from..to {
                self.insert_string(at);
            }
            return;
        }
        let (shift, hash_mask) = (self.hash_shift, self.hash_mask);
        let head = &mut self.head[..=hash_mask];
        let prev: &mut [[u16; 2]; POS] = &mut self.prev;
        let mut h = self.ins_h;
        for (at, &c) in (from..to).zip(&self.window[from + MIN_MATCH - 1..to + MIN_MATCH - 1]) {
            h = ((h << shift) ^ usize::from(c)) & hash_mask;
            prev[at & (POS - 1)] = [head[h], prev[usize::from(head[h])][0]];
            #[allow(clippy::cast_possible_truncation)]
            {
                head[h] = at as u16;
            }
        }
        self.ins_h = h;
    }

    fn slide_hash(&mut self) {
        // Positions below the window become 0 (nil): a saturating subtraction, which
        // vectorizes (the window is at most 32 KiB, so its size fits a u16).
        #[allow(clippy::cast_possible_truncation)]
        let w = self.w_size as u16;
        for p in &mut self.head {
            *p = p.saturating_sub(w);
        }
        // The upper half's links move down (those left above are written before they are read).
        let (low, high) = self.prev.as_flattened_mut().split_at_mut(2 * self.w_size);
        for (p, &q) in low.iter_mut().zip(&high[..2 * self.w_size]) {
            *p = q.saturating_sub(w);
        }
    }

    /// zlib's `fill_window`, with all input at hand.
    fn fill_window(&mut self) {
        let w = self.w_size;
        loop {
            let mut more = 2 * w - self.lookahead - self.strstart;
            if self.strstart >= w + self.max_dist() {
                // zlib moves the bytes read; Chromium's earlier fill moved the whole half.
                let moved = if self.crc.is_some() { w } else { w - more };
                self.window.copy_within(w..w + moved, 0);
                self.origin += w;
                self.match_start = self.match_start.wrapping_sub(w);
                self.strstart -= w;
                #[allow(clippy::cast_possible_wrap)]
                {
                    self.block_start -= w as isize;
                }
                self.insert = self.insert.min(self.strstart);
                self.slide_hash();
                more += w;
            }
            if self.read == self.input.len() {
                break;
            }
            let n = more.min(self.input.len() - self.read);
            let at = self.strstart + self.lookahead;
            self.window[at..at + n].copy_from_slice(&self.input[self.read..self.read + n]);
            self.read += n;
            self.lookahead += n;
            if self.crc.is_some() {
                // Its earlier fill inserted none of the strings left from a dictionary.
            } else if self.chromium {
                // Chromium's hash reads four bytes.
                if self.lookahead + self.insert > MIN_MATCH {
                    let mut s = self.strstart - self.insert;
                    while self.insert > 0 {
                        self.insert_string(s);
                        s += 1;
                        self.insert -= 1;
                        if self.lookahead + self.insert <= MIN_MATCH {
                            break;
                        }
                    }
                }
            } else if self.lookahead + self.insert >= MIN_MATCH {
                // Below `POS` (the mask a no-op, so that the reads need no checks).
                let mut s = (self.strstart - self.insert) & (POS - 1);
                self.ins_h = usize::from(self.window[s]);
                self.update_hash(self.window[s + 1]);
                while self.insert > 0 {
                    self.update_hash(self.window[s + MIN_MATCH - 1]);
                    let head = self.head[self.ins_h];
                    self.prev[s & (POS - 1)] = [head, self.prev[usize::from(head)][0]];
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        self.head[self.ins_h] = s as u16;
                    }
                    s += 1;
                    self.insert -= 1;
                    if self.lookahead + self.insert < MIN_MATCH {
                        break;
                    }
                }
            }
            if self.lookahead >= MIN_LOOKAHEAD || self.read == self.input.len() {
                break;
            }
        }
    }

    /// zlib's `longest_match` from the chain starting at `cur`.
    ///
    /// Candidates are earlier than `strstart`, which is at most `2 * w_size - MIN_LOOKAHEAD`:
    /// a candidate's reads (up to `MAX_MATCH` bytes on) stay within the two windows, so the
    /// masks below change no index and only let the compiler drop the bounds checks.
    fn longest_match<const COUNT: bool>(&mut self, cur: u16) -> usize {
        let mut chain = self.max_chain;
        let scan = self.strstart & (POS - 1);
        let mut best = self.prev_length;
        let limit = scan.saturating_sub(self.max_dist());
        if self.prev_length >= self.good_match {
            chain >>= 2;
        }
        let chain_start = chain;
        let nice = self.nice_match.min(self.lookahead);
        let w: &[u8; WINDOW] = &self.window;
        let prev: &[[u16; 2]; POS] = &self.prev;
        let pair = |at: usize| u16::from_le_bytes([w[at], w[at + 1]]);
        let start = pair(scan);
        let here = &w[scan + 3..scan + MAX_MATCH];
        // The last two bytes a longer match has: at `end` and one on.
        let mut end = (best - 1) & 0x1ff;
        let mut ends = pair(scan + end);
        let mut found = self.match_start;
        // Tries the candidate at `$at`; leaves the walk once a match is as long as `nice`.
        macro_rules! candidate {
            ($at:expr) => {
                let at = $at;
                if pair(at + end) == ends && pair(at) == start {
                    // zlib takes the third bytes as equal (same hash) and compares from the fourth.
                    let len = 3 + common(here, &w[at + 3..at + MAX_MATCH]);
                    if len > best {
                        found = at;
                        best = len;
                        if len >= nice {
                            break;
                        }
                        end = (best - 1) & 0x1ff;
                        ends = pair(scan + end);
                    }
                }
            };
        }
        let mut at = usize::from(cur);
        loop {
            // Two candidates per load; it overlaps their comparisons.
            let [next, after] = prev[at];
            let (next, after) = (usize::from(next), usize::from(after));
            candidate!(at);
            chain -= 1;
            if next <= limit || chain == 0 {
                break;
            }
            candidate!(next);
            chain -= 1;
            if after <= limit || chain == 0 {
                break;
            }
            at = after;
        }
        if COUNT {
            self.steps += (chain_start - chain) as u64;
        }
        self.match_start = found;
        best.min(self.lookahead)
    }

    /// Ends the block (`last` or not), then compares what has been written with the target.
    #[allow(clippy::cast_possible_wrap)]
    fn flush_block(&mut self, last: bool) {
        let len = (self.strstart as isize - self.block_start).unsigned_abs();
        let stored = usize::try_from(self.block_start).ok().map(|b| &self.window[b..b + len]);
        self.blocks.flush(stored, len, last);
        self.block_start = self.strstart as isize;
        self.check();
    }

    fn check(&mut self) {
        let out = &self.blocks.bits.out;
        if out.len() > self.max_out || self.blocks.bits.full {
            self.differs = true;
        }
        let Some(target) = self.target else {
            return;
        };
        if target.get(self.checked..out.len()) != out.get(self.checked..) {
            self.differs = true;
        }
        self.checked = out.len();
    }

    /// Lookahead for the next step; false at the end of the input.
    fn ensure_lookahead(&mut self, need: usize) -> bool {
        if self.lookahead < need {
            self.fill_window();
            if self.lookahead == 0 {
                return false;
            }
        }
        true
    }

    fn finish(&mut self) {
        self.insert = self.strstart.min(MIN_MATCH - 1);
        self.end();
    }

    /// The end of the input: the last block (`deflate(Z_FINISH)`), or with `sync` the block
    /// so far, if any, and an empty stored block (`deflate(Z_SYNC_FLUSH)`).
    fn end(&mut self) {
        if !self.sync {
            self.flush_block(true);
            return;
        }
        if self.blocks.pending() {
            self.flush_block(false);
        }
        self.blocks.stored_block(&[], false);
        self.check();
    }

    /// Levels 1–3: no lazy matching; strings inside long matches are not inserted.
    #[inline(never)]
    fn fast<const COUNT: bool>(&mut self) {
        while !self.differs {
            if !self.ensure_lookahead(MIN_LOOKAHEAD) {
                break;
            }
            let mut hash_head = 0;
            if self.lookahead >= MIN_MATCH {
                hash_head = self.insert_string(self.strstart);
            }
            if hash_head != 0 && self.strstart - usize::from(hash_head) <= self.max_dist() {
                self.match_length = self.longest_match::<COUNT>(hash_head);
            }
            let full;
            if self.match_length >= MIN_MATCH {
                full = self.copy(self.strstart - self.match_start, self.match_length);
                self.lookahead -= self.match_length;
                self.roll(self.strstart, self.match_length);
                if self.match_length <= self.max_lazy && self.lookahead >= MIN_MATCH {
                    self.insert_strings(self.strstart + 1, self.strstart + self.match_length);
                    self.strstart += self.match_length;
                    self.match_length = 0;
                } else {
                    self.strstart += self.match_length;
                    self.match_length = 0;
                    let s = self.strstart & (POS - 1);
                    self.ins_h = usize::from(self.window[s]);
                    self.update_hash(self.window[s + 1]);
                }
            } else {
                full = self.literal(self.window[self.strstart & (POS - 1)]);
                self.roll(self.strstart, 1);
                self.lookahead -= 1;
                self.strstart += 1;
            }
            let synced = self.synced();
            if full || synced {
                self.end_block(synced);
            }
        }
        if !self.differs {
            self.finish();
        }
    }

    /// Levels 4–9: lazy matching.
    fn slow<const COUNT: bool>(&mut self) {
        if self.slow_until_counting::<COUNT>() {
            self.slow_end();
        }
    }

    /// The state lazy matching carries from one step to the next (with the position and the
    /// window, all it depends on): whether a literal waits, the match found at the position
    /// before and how far back it is.
    fn lazy_state(&self) -> u32 {
        let back = if self.match_length >= MIN_MATCH { self.strstart - self.match_start } else { 0 };
        #[allow(clippy::cast_possible_truncation)]
        let state = u32::from(self.match_available) << 31 | (self.match_length as u32) << 16 | back as u32;
        state
    }

    /// Lazy matching's parse moved on to input position `to` (from a step after a copy, to
    /// one) as a match over the text there moves it: every string inserted, the window filled
    /// as needed (it slides earlier or later than one deflate's would, which changes no token).
    fn skip_to(&mut self, to: usize) {
        while self.origin + self.strstart < to && self.ensure_lookahead(MIN_LOOKAHEAD) {
            if self.lookahead >= MIN_MATCH {
                self.insert_string(self.strstart);
            }
            self.strstart += 1;
            self.lookahead -= 1;
        }
        self.match_length = MIN_MATCH - 1;
        self.prev_length = MIN_MATCH - 1;
        self.match_available = false;
    }

    /// The steps of [`Deflater::slow`] up to the first at or after `stop`; whether the input
    /// ended (and nothing differed).
    fn slow_until(&mut self) -> bool {
        self.slow_until_counting::<false>()
    }

    /// [`Deflater::slow_until`], counting the match candidates if `COUNT` ([`Deflater::run_counting`]).
    #[inline(never)]
    fn slow_until_counting<const COUNT: bool>(&mut self) -> bool {
        while !self.differs {
            let at = self.origin + self.strstart;
            if at >= self.stop {
                return false;
            }
            if self.rec.is_some() {
                let (state, made) = (self.lazy_state(), self.rec.as_ref().map_or(0, |r| r.tokens.len()));
                if let Some(r) = &mut self.rec {
                    r.note(at, state, made);
                }
            }
            if !self.ensure_lookahead(MIN_LOOKAHEAD) {
                return true;
            }
            let mut hash_head = 0;
            if self.lookahead >= MIN_MATCH {
                hash_head = self.insert_string(self.strstart);
            }
            self.prev_length = self.match_length;
            self.prev_match = self.match_start;
            self.match_length = MIN_MATCH - 1;
            if hash_head != 0 && self.prev_length < self.max_lazy && self.strstart - usize::from(hash_head) <= self.max_dist() {
                self.match_length = self.longest_match::<COUNT>(hash_head);
                if self.match_length <= 5
                    && (self.strategy == Strategy::Filtered
                        || (self.match_length == MIN_MATCH && self.strstart.wrapping_sub(self.match_start) > TOO_FAR))
                {
                    self.match_length = MIN_MATCH - 1;
                }
            }
            if self.prev_length >= MIN_MATCH && self.match_length <= self.prev_length {
                let max_insert = self.strstart + self.lookahead - MIN_MATCH;
                let full = self.copy(self.strstart - 1 - self.prev_match, self.prev_length);
                self.lookahead -= self.prev_length - 1;
                self.roll(self.strstart, self.prev_length - 1);
                // The strings inside the copy, up to the last with three bytes of input.
                let end = self.strstart + self.prev_length - 1;
                self.insert_strings(self.strstart + 1, end.min(max_insert + 1));
                self.prev_length = 0;
                self.match_available = false;
                self.match_length = MIN_MATCH - 1;
                self.strstart = end;
                let synced = self.synced();
                if full || synced {
                    self.end_block(synced);
                }
            } else if self.match_available {
                let full = self.literal(self.window[(self.strstart - 1) & (POS - 1)]);
                let synced = self.synced();
                if full || synced {
                    self.end_block(synced);
                }
                self.roll(self.strstart, 1);
                self.strstart += 1;
                self.lookahead -= 1;
            } else {
                if self.synced() {
                    self.end_block(true);
                }
                self.match_available = true;
                self.roll(self.strstart, 1);
                self.strstart += 1;
                self.lookahead -= 1;
            }
        }
        false
    }

    /// The end of [`Deflater::slow`]: the waiting literal, then the last block.
    fn slow_end(&mut self) {
        if self.match_available {
            self.literal(self.window[(self.strstart - 1) & (POS - 1)]);
            self.match_available = false;
        }
        self.finish();
    }

    /// `Z_RLE`: runs of the byte before, at distance one.
    fn rle(&mut self) {
        while !self.differs {
            if !self.ensure_lookahead(MAX_MATCH + 1) {
                break;
            }
            self.match_length = 0;
            if self.lookahead >= MIN_MATCH && self.strstart > 0 {
                let w = &self.window;
                let s = self.strstart & (POS - 1);
                let b = w[s - 1];
                if w[s] == b && w[s + 1] == b && w[s + 2] == b {
                    let run = 3 + w[s + 3..s + MAX_MATCH].iter().take_while(|&&c| c == b).count();
                    self.match_length = run.min(self.lookahead);
                }
            }
            let full = if self.match_length >= MIN_MATCH {
                let full = self.copy(1, self.match_length);
                self.lookahead -= self.match_length;
                self.strstart += self.match_length;
                self.match_length = 0;
                full
            } else {
                let full = self.literal(self.window[self.strstart & (POS - 1)]);
                self.lookahead -= 1;
                self.strstart += 1;
                full
            };
            if full {
                self.flush_block(false);
            }
        }
        if !self.differs {
            self.insert = 0;
            self.end();
        }
    }

    /// `Z_HUFFMAN_ONLY`: literals only.
    fn huff(&mut self) {
        while !self.differs {
            if !self.ensure_lookahead(1) {
                break;
            }
            self.match_length = 0;
            let full = self.literal(self.window[self.strstart & (POS - 1)]);
            self.lookahead -= 1;
            self.strstart += 1;
            if full {
                self.flush_block(false);
            }
        }
        if !self.differs {
            self.insert = 0;
            self.end();
        }
    }

    /// Level 0, output space for whole blocks: stored blocks of 65535 bytes, the last one
    /// with the rest (empty for empty input).
    fn stored(&mut self) {
        let mut chunks = self.input.chunks(MAX_STORED).peekable();
        if chunks.peek().is_none() && !self.sync {
            self.blocks.stored_block(&[], true);
        }
        while let Some(chunk) = chunks.next() {
            self.blocks.stored_block(chunk, !self.sync && chunks.peek().is_none());
            self.check();
            if self.differs {
                return;
            }
        }
        if self.sync {
            self.blocks.stored_block(&[], false);
        }
        self.check();
    }
}
