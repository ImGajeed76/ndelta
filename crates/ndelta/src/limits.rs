//! The encoder's size and memory limits ([`Limits`]): each a default that bounds encoding time or
//! memory, never something the format needs. Every one can be raised, and those where it makes
//! sense removed.

use core::fmt;

/// The encoder's size and memory limits, given to [`Options::limits`](crate::Options::limits).
///
/// Each limit bounds encoding time or memory (or, for `xz_memory`, the memory a delta's
/// decoder uses to rebuild xz streams on several threads); none is needed by the format, and
/// none changes what a delta can describe. Raising one costs time or memory and may make
/// deltas smaller; the defaults are what ndelta's levels were tuned with. `None`, where a
/// builder takes an `Option`, removes the limit. Limits that cannot be removed take a value
/// within a range; builders clamp to it, and [`Limits::set`] refuses values outside it.
///
/// ```
/// use ndelta::{Limits, Options};
/// // Suffix arrays over inputs up to 1000 MiB, and no bound on a container's expansion.
/// let limits = Limits::new().suffix_array_max(1000 << 20).suffix_array_budget(None);
/// let options = Options::level(5).limits(limits);
/// # let _ = options;
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub(crate) suffix_array_max: usize,
    pub(crate) suffix_array_budget: usize,
    pub(crate) index_bits: u32,
    pub(crate) stream_window: usize,
    pub(crate) stream_segment_log: u32,
    pub(crate) archive_stream_from: usize,
    pub(crate) one_stream_max: usize,
    pub(crate) self_stream_max: usize,
    pub(crate) random_parse_max: usize,
    pub(crate) archive_max_plain: u64,
    pub(crate) corrections_full_max: usize,
    pub(crate) deflate_analysis_max: usize,
    pub(crate) xz_memory: usize,
    pub(crate) zstd_after_max: usize,
    pub(crate) base64_share: usize,
}

const MIB: u64 = 1 << 20;

/// The stream encoder's base window ([`Limits::stream_window`]; in tests 8 MiB, so small
/// inputs take the windowed path).
pub(crate) const STREAM_WINDOW: usize = if cfg!(test) { 1 << 23 } else { 1 << 31 };
/// Its segments, log2 ([`Limits::stream_segment_log`]; in tests 1 MiB).
pub(crate) const STREAM_SEGMENT_LOG_DEFAULT: u32 = if cfg!(test) { 20 } else { 23 };
/// Archives in memory from this size on are coded by the stream encoder
/// ([`Limits::archive_stream_from`]; in tests 4 MiB): a 5 GB stored zip whose 1.7 GB kernel tar
/// changed took 4,555,312 bytes in memory and takes 3,871,120 (the tars alone 3,879,240), CPU
/// 75 -> 55 s, peak heap 1.4 -> 5.5 GB (the entry on both sides).
pub(crate) const ARCHIVE_STREAM_FROM: usize = if cfg!(test) { 1 << 22 } else { 1 << 30 };
/// Plain text an expanded zip entry may have in the stream encoder ([`Limits::archive_max_plain`]):
/// the group is coded in memory at about 4 bytes per byte of plain text; the 1.7 GB kernel tar
/// of a 7 GB deflate zip peaked at 6.7 GB (its decode at 4.4 GB).
pub(crate) const ARCHIVE_MAX_PLAIN_DEFAULT: u64 = 2 << 30;
/// Deflate streams up to this much plain text get the full corrections trials
/// ([`Limits::corrections_full_max`]; `ndelta_deflate::correct`'s own default).
pub(crate) const CORRECTIONS_FULL_MAX: usize = 8 << 20;
/// Deflate streams with more plain text than this (with big streams only) get the direct zlib
/// recipe alone ([`Limits::deflate_analysis_max`]).
pub(crate) const DEFLATE_ANALYSIS_MAX: usize = 256 << 20;
/// Memory the multithreaded xz encoder may use for more threads ([`Limits::xz_memory`]).
pub(crate) const XZ_MEMORY: usize = 1 << 30;
/// The zstd frame after the base is tried for base and new data up to this size
/// ([`Limits::zstd_after_max`]): about 0.2 s per MiB.
pub(crate) const ZSTD_AFTER_MAX: usize = 8 << 20;
/// The base64 layer's least share of the new data, `1 / BASE64_SHARE` ([`Limits::base64_share`]).
pub(crate) const BASE64_SHARE: usize = 32;

/// The suffix array builder's own bound: the input and base together below 1 GiB.
pub(crate) const SUFFIX_ARRAY_MAX: usize = (1 << 30) - 1;
/// The smallest suffix array bound (the encoder keeps it in MiB).
const SUFFIX_ARRAY_MIN: usize = 1 << 20;
/// Index table sizes, log2 of the positions a table holds.
const INDEX_BITS: (u32, u32) = (16, 30);
/// Streamed segment sizes, log2: the format's least (64 KiB) to 1 GiB (the stream encoder
/// holds a few segments a thread in memory).
const STREAM_SEGMENT_LOG: (u32, u32) = (16, 30);
/// The container layer's plain text bound with its big-streams flag (FORMAT.md, "Version 3").
const ARCHIVE_MAX_PLAIN: u64 = 4 << 30;

/// `None` (no limit) as the limits hold it.
const fn some_or_max(n: Option<usize>) -> usize {
    match n {
        Some(n) => n,
        None => usize::MAX,
    }
}

const fn clamp_u32(n: u32, (lo, hi): (u32, u32)) -> u32 {
    if n < lo {
        lo
    } else if n > hi {
        hi
    } else {
        n
    }
}

impl Limits {
    /// The defaults: what the levels were tuned with.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            suffix_array_max: crate::sa::MAX_INPUT,
            suffix_array_budget: crate::encode::SA_BUDGET,
            index_bits: crate::encode::MAX_SLOTS_LOG2,
            stream_window: STREAM_WINDOW,
            stream_segment_log: STREAM_SEGMENT_LOG_DEFAULT,
            archive_stream_from: ARCHIVE_STREAM_FROM,
            one_stream_max: crate::encode::ONE_STREAM_MAX,
            self_stream_max: crate::encode::SELF_STREAM_MAX,
            random_parse_max: crate::encode::RANDOM_PARSED_MAX,
            archive_max_plain: ARCHIVE_MAX_PLAIN_DEFAULT,
            corrections_full_max: CORRECTIONS_FULL_MAX,
            deflate_analysis_max: DEFLATE_ANALYSIS_MAX,
            xz_memory: XZ_MEMORY,
            zstd_after_max: ZSTD_AFTER_MAX,
            base64_share: BASE64_SHARE,
        }
    }

    /// Levels 4-6 build a suffix array over the base and the new data together where both
    /// hold at most `bytes` (default 256 MiB; 1 MiB to 1 GiB - 1, the builder's own bound): it
    /// finds long matches the hashed indexes miss. It takes about 10 bytes of memory a byte of
    /// input at its peak (2.5 GiB at the default), and some seconds a hundred MiB.
    #[must_use]
    pub const fn suffix_array_max(self, bytes: usize) -> Self {
        let bytes = if bytes < SUFFIX_ARRAY_MIN {
            SUFFIX_ARRAY_MIN
        } else if bytes > SUFFIX_ARRAY_MAX {
            SUFFIX_ARRAY_MAX
        } else {
            bytes
        };
        Self { suffix_array_max: bytes, ..self }
    }

    /// Inside a layer that expanded its input (a container's streams), the suffix array covers
    /// at most the input's size and `bytes` more (default 96 MiB; `None`: up to
    /// [`Limits::suffix_array_max`]), so that its memory follows the input's size and not what
    /// the input holds: a 1.9 MB PDF whose images expand to 177 MB took 2.2 GB without it.
    #[must_use]
    pub const fn suffix_array_budget(self, bytes: Option<usize>) -> Self {
        Self { suffix_array_budget: some_or_max(bytes), ..self }
    }

    /// The hashed indexes of the base, its long strings and the new data hold at most
    /// `2^bits` positions each (default 26: 256 MiB a table at 4 bytes a position; 16 to 30).
    /// Larger inputs are indexed proportionally more sparsely from twice that size on, and
    /// find fewer matches; each bit more doubles the tables' memory.
    #[must_use]
    pub const fn index_bits(self, bits: u32) -> Self {
        Self { index_bits: clamp_u32(bits, INDEX_BITS), ..self }
    }

    /// The stream encoder ([`encode_stream`](crate::encode_stream), and in-memory archives
    /// past [`Limits::archive_stream_from`]) indexes a base up to `bytes` whole (default 2 GiB;
    /// `None`: any base whole), and a larger one a window this large at a time around where
    /// the new data is: matches farther away are missed. The index takes memory in proportion.
    #[must_use]
    pub const fn stream_window(self, bytes: Option<usize>) -> Self {
        Self { stream_window: some_or_max(bytes), ..self }
    }

    /// The stream encoder codes the new data in segments of `2^log` bytes (default 23: 8 MiB;
    /// 16 to 30), each with its own layout, coded on all threads and decoded the same way;
    /// new data shorter than two segments is coded in memory. Larger segments copy across more
    /// data and hold more memory a thread.
    #[must_use]
    pub const fn stream_segment_log(self, log: u32) -> Self {
        Self { stream_segment_log: clamp_u32(log, STREAM_SEGMENT_LOG), ..self }
    }

    /// An archive in memory of at least `bytes` (default 1 GiB; `None`: never) whose changed
    /// entries the stream encoder can expand one group at a time is coded by it, which needs
    /// a few times less memory than the container layer's whole expansion.
    #[must_use]
    pub const fn archive_stream_from(self, bytes: Option<usize>) -> Self {
        Self { archive_stream_from: some_or_max(bytes), ..self }
    }

    /// Binary new data up to `bytes` (default 32 MiB; `None`: any) may be parsed as one stream
    /// rather than in windows on all threads, where windows parsed apart would miss what it
    /// repeats or where the base matches little of it: one thread parses about 1 MB/s at
    /// level 3, and the delta decodes on one thread. Kept in whole MiB, as are
    /// [`Limits::self_stream_max`] and [`Limits::random_parse_max`].
    #[must_use]
    pub const fn one_stream_max(self, bytes: Option<usize>) -> Self {
        Self { one_stream_max: some_or_max(bytes), ..self }
    }

    /// At level 3, binary new data up to `bytes` (default 8 MiB; `None`: up to
    /// [`Limits::one_stream_max`]) that repeats itself across windows is also coded as one
    /// stream (PNG screenshots' rows).
    #[must_use]
    pub const fn self_stream_max(self, bytes: Option<usize>) -> Self {
        Self { self_stream_max: some_or_max(bytes), ..self }
    }

    /// Levels 5 and 6 search all of random-looking binary data the base does not match
    /// (compressed or encrypted) up to `bytes` (default 8 MiB; `None`: any), for the little
    /// structure it keeps; larger such data is scanned quickly, as the lower levels do. The
    /// full search takes several times as long.
    #[must_use]
    pub const fn random_parse_max(self, bytes: Option<usize>) -> Self {
        Self { random_parse_max: some_or_max(bytes), ..self }
    }

    /// The stream encoder expands a changed zip entry whose plain text, old and new, is at most
    /// `bytes` (default 2 GiB; 0 to 4 GiB, the format's bound with big streams), coding its
    /// group in memory at about 4 bytes a byte of plain text; larger entries stay compressed.
    #[must_use]
    pub const fn archive_max_plain(self, bytes: u64) -> Self {
        Self { archive_max_plain: if bytes > ARCHIVE_MAX_PLAIN { ARCHIVE_MAX_PLAIN } else { bytes }, ..self }
    }

    /// Deflate streams that zlib did not write and that hold at most `bytes` of plain text
    /// (default 8 MiB; `None`: any) have the best three predictor settings coded in full, and
    /// may follow the base's stream loosely; larger ones code the best one only, as each try
    /// takes a whole pass over the stream.
    #[must_use]
    pub const fn corrections_full_max(self, bytes: Option<usize>) -> Self {
        Self { corrections_full_max: some_or_max(bytes), ..self }
    }

    /// With big streams ([`Options::big_streams`](crate::Options::big_streams)), deflate
    /// streams of more than `bytes` of plain text (default 256 MiB, the container layer's
    /// bound without big streams; `None`: any) are only tried with zlib's settings read from
    /// the stream: the recipe search, following the base's stream and corrections each take
    /// passes over the whole stream.
    #[must_use]
    pub const fn deflate_analysis_max(self, bytes: Option<usize>) -> Self {
        Self { deflate_analysis_max: some_or_max(bytes), ..self }
    }

    /// Rebuilding an xz stream on several threads takes up to `bytes` more memory for the
    /// threads (default 1 GiB; `None`: any): at the high presets each takes some 700 MiB, so
    /// the default rebuilds `xz -9` streams on one thread. The output is the same on any
    /// number of threads.
    #[must_use]
    pub const fn xz_memory(self, bytes: Option<usize>) -> Self {
        Self { xz_memory: some_or_max(bytes), ..self }
    }

    /// The zstd frame after the base ([`Options::zstd_after`](crate::Options::zstd_after)) is
    /// tried where base and new data together are at most `bytes` (default 8 MiB; `None`: up to
    /// the zstd encoder's own 1 GiB): it takes about 0.2 s per MiB, and above 8 MiB it lost on
    /// every executable measured while winning about 10% on some large fonts.
    #[must_use]
    pub const fn zstd_after_max(self, bytes: Option<usize>) -> Self {
        Self { zstd_after_max: some_or_max(bytes), ..self }
    }

    /// The base64 layer is tried where base64 runs make up at least `1 / n` of the new data
    /// (default 32; `None`: any share) and 4 KiB: trying it costs a second whole encode.
    /// Files of 1 MiB or more are sampled for that.
    #[must_use]
    pub const fn base64_share(self, n: Option<usize>) -> Self {
        let n = match n {
            Some(0) => 1,
            Some(n) => n,
            None => usize::MAX,
        };
        Self { base64_share: n, ..self }
    }

    /// Sets the limit named `name` (as [`Limits::ALL`] lists them) to `value`, `None` for no
    /// limit: the form command lines and configuration files take.
    ///
    /// # Errors
    ///
    /// [`LimitError`] for a name not listed, a value outside the limit's range, or `None` for
    /// a limit that cannot be removed.
    pub fn set(self, name: &str, value: Option<u64>) -> Result<Self, LimitError> {
        let info = Self::ALL.iter().find(|l| l.name == name).ok_or(LimitError::Unknown)?;
        let Some(value) = value else {
            return if info.none {
                Ok(match name {
                    "suffix-array-budget" => self.suffix_array_budget(None),
                    "stream-window" => self.stream_window(None),
                    "archive-stream-from" => self.archive_stream_from(None),
                    "one-stream-max" => self.one_stream_max(None),
                    "self-stream-max" => self.self_stream_max(None),
                    "random-parse-max" => self.random_parse_max(None),
                    "corrections-full-max" => self.corrections_full_max(None),
                    "deflate-analysis-max" => self.deflate_analysis_max(None),
                    "xz-memory" => self.xz_memory(None),
                    "zstd-after-max" => self.zstd_after_max(None),
                    _ => self.base64_share(None),
                })
            } else {
                Err(LimitError::NotRemovable)
            };
        };
        if value < info.range.0 || value > info.range.1 {
            return Err(LimitError::OutOfRange);
        }
        let n = usize::try_from(value).map_err(|_| LimitError::OutOfRange)?;
        #[allow(clippy::cast_possible_truncation)] // ranges below 2^32
        let bits = value as u32;
        Ok(match name {
            "suffix-array-max" => self.suffix_array_max(n),
            "suffix-array-budget" => self.suffix_array_budget(Some(n)),
            "index-bits" => self.index_bits(bits),
            "stream-window" => self.stream_window(Some(n)),
            "stream-segment-log" => self.stream_segment_log(bits),
            "archive-stream-from" => self.archive_stream_from(Some(n)),
            "one-stream-max" => self.one_stream_max(Some(n)),
            "self-stream-max" => self.self_stream_max(Some(n)),
            "random-parse-max" => self.random_parse_max(Some(n)),
            "archive-max-plain" => self.archive_max_plain(value),
            "corrections-full-max" => self.corrections_full_max(Some(n)),
            "deflate-analysis-max" => self.deflate_analysis_max(Some(n)),
            "xz-memory" => self.xz_memory(Some(n)),
            "zstd-after-max" => self.zstd_after_max(Some(n)),
            _ => self.base64_share(Some(n)),
        })
    }

    /// Every limit [`Limits::set`] takes, in the order the builders document them.
    pub const ALL: &'static [Limit] = &[
        Limit::bytes("suffix-array-max", "256M", (SUFFIX_ARRAY_MIN as u64, SUFFIX_ARRAY_MAX as u64), false, "levels 4-6: suffix array over base and new data up to this size"),
        Limit::bytes("suffix-array-budget", "96M", (0, u64::MAX), true, "suffix array inside an expanded layer: the input's size and this much more"),
        Limit::number("index-bits", "26", (INDEX_BITS.0 as u64, INDEX_BITS.1 as u64), false, "hashed index tables hold 2^N positions"),
        Limit::bytes("stream-window", "2G", (MIB, u64::MAX), true, "stream encoder: base indexed whole up to this size, else a window"),
        Limit::number("stream-segment-log", "23", (STREAM_SEGMENT_LOG.0 as u64, STREAM_SEGMENT_LOG.1 as u64), false, "stream encoder: segments of 2^N bytes"),
        Limit::bytes("archive-stream-from", "1G", (0, u64::MAX), true, "archives this large are coded by the stream encoder"),
        Limit::bytes("one-stream-max", "32M", (0, u64::MAX), true, "binary data up to this size may be parsed as one stream"),
        Limit::bytes("self-stream-max", "8M", (0, u64::MAX), true, "level 3: self-repeating binary data up to this size as one stream"),
        Limit::bytes("random-parse-max", "8M", (0, u64::MAX), true, "levels 5-6: random-looking data searched in full up to this size"),
        Limit::bytes("archive-max-plain", "2G", (0, ARCHIVE_MAX_PLAIN), false, "stream encoder: zip entries expanded up to this plain size"),
        Limit::bytes("corrections-full-max", "8M", (0, u64::MAX), true, "non-zlib deflate streams up to this plain size get the full trials"),
        Limit::bytes("deflate-analysis-max", "256M", (0, u64::MAX), true, "big streams: deflate streams beyond this plain size get the direct recipe only"),
        Limit::bytes("xz-memory", "1G", (0, u64::MAX), true, "memory for more threads rebuilding an xz stream"),
        Limit::bytes("zstd-after-max", "8M", (0, u64::MAX), true, "zstd frame after the base tried up to this base and new size"),
        Limit::number("base64-share", "32", (1, u64::MAX), true, "base64 layer tried where runs are at least 1/N of the new data"),
    ];
}

impl Default for Limits {
    fn default() -> Self {
        Self::new()
    }
}

/// One of [`Limits::ALL`]: a limit's name for [`Limits::set`], its default and range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limit {
    /// The name [`Limits::set`] takes (the builder's, with `-` for `_`).
    pub name: &'static str,
    /// The default, as a command line would write it (sizes with K, M, G).
    pub default: &'static str,
    /// The values taken, inclusive.
    pub range: (u64, u64),
    /// Whether the limit is a size in bytes (else a number).
    pub bytes: bool,
    /// Whether `None` (no limit) is taken.
    pub none: bool,
    /// What it bounds, in a line.
    pub about: &'static str,
}

impl Limit {
    const fn bytes(name: &'static str, default: &'static str, range: (u64, u64), none: bool, about: &'static str) -> Self {
        Self { name, default, range, bytes: true, none, about }
    }

    const fn number(name: &'static str, default: &'static str, range: (u64, u64), none: bool, about: &'static str) -> Self {
        Self { name, default, range, bytes: false, none, about }
    }
}

/// Why [`Limits::set`] refused a value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LimitError {
    /// No limit has that name.
    Unknown,
    /// The value is outside the limit's range ([`Limit::range`]).
    OutOfRange,
    /// The limit cannot be removed ([`Limit::none`]).
    NotRemovable,
}

impl fmt::Display for LimitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unknown => "no such limit",
            Self::OutOfRange => "value outside the limit's range",
            Self::NotRemovable => "this limit cannot be removed",
        })
    }
}

#[cfg(feature = "std")]
impl std::error::Error for LimitError {}

impl Limits {
    /// New data shorter than two segments is not streamed: [`crate::encode_stream`] codes it
    /// in memory.
    #[cfg(feature = "std")]
    pub(crate) const fn min_streamed(&self) -> usize {
        2usize << self.stream_segment_log
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::Options;
    use crate::prelude::*;

    /// A size as [`Limit::default`] writes it.
    fn size(text: &str) -> u64 {
        let (digits, shift) = match text.as_bytes().last() {
            Some(b'K') => (&text[..text.len() - 1], 10),
            Some(b'M') => (&text[..text.len() - 1], 20),
            Some(b'G') => (&text[..text.len() - 1], 30),
            _ => (text, 0),
        };
        digits.parse::<u64>().unwrap() << shift
    }

    /// The table's defaults are the builders' (outside tests, whose stream and archive sizes are
    /// smaller), and every name sets its own limit.
    #[test]
    fn the_table_lists_every_limit_with_its_default() {
        let test_sized = ["stream-window", "stream-segment-log", "archive-stream-from"];
        let defaults = Limits::new();
        for limit in Limits::ALL {
            let value = size(limit.default);
            assert!(limit.range.0 <= value && value <= limit.range.1, "{}", limit.name);
            if !test_sized.contains(&limit.name) {
                assert_eq!(defaults.set(limit.name, Some(value)), Ok(defaults), "{}", limit.name);
            }
            let other = if value == limit.range.1 { value - 1 } else { value + 1 };
            assert_ne!(defaults.set(limit.name, Some(other)), Ok(defaults), "{}", limit.name);
            if limit.none {
                assert_ne!(defaults.set(limit.name, None), Ok(defaults), "{}", limit.name);
            } else {
                assert_eq!(defaults.set(limit.name, None), Err(LimitError::NotRemovable), "{}", limit.name);
            }
            if limit.range.0 > 0 {
                assert_eq!(defaults.set(limit.name, Some(limit.range.0 - 1)), Err(LimitError::OutOfRange), "{}", limit.name);
            }
            if limit.range.1 < u64::MAX {
                assert_eq!(defaults.set(limit.name, Some(limit.range.1 + 1)), Err(LimitError::OutOfRange), "{}", limit.name);
            }
        }
        assert_eq!(defaults.set("no-such-limit", Some(1)), Err(LimitError::Unknown));
        // Builders clamp to the ranges.
        assert_eq!(Limits::new().index_bits(40).index_bits, INDEX_BITS.1);
        assert_eq!(Limits::new().suffix_array_max(5).suffix_array_max, SUFFIX_ARRAY_MIN);
        assert_eq!(Limits::new().archive_max_plain(u64::MAX).archive_max_plain, ARCHIVE_MAX_PLAIN);
        assert_eq!(Limits::new().stream_segment_log(2).stream_segment_log, STREAM_SEGMENT_LOG.0);
    }

    /// The limits the encoder's configuration holds reach it, and the cap on decoding time.
    #[test]
    fn limits_reach_the_encoders_configuration() {
        let cfg = |limits: Limits| Options::level(5).limits(limits).config();
        assert_eq!(cfg(Limits::new()).sa_max(), crate::sa::MAX_INPUT);
        assert_eq!(cfg(Limits::new().suffix_array_max(1000 << 20)).sa_max(), 1000 << 20);
        assert_eq!(cfg(Limits::new().suffix_array_max(SUFFIX_ARRAY_MAX)).sa_max(), 1023 << 20);
        // Inside an expansion of 1 MiB: the budget's 96 MiB more, or none.
        let expanded = |limits: Limits| Options { expanded_from: 1 << 20, ..Options::level(5).limits(limits) }.config().sa_max();
        assert_eq!(expanded(Limits::new()), 97 << 20);
        assert_eq!(expanded(Limits::new().suffix_array_budget(Some(10 << 20))), 11 << 20);
        assert_eq!(expanded(Limits::new().suffix_array_budget(None)), crate::sa::MAX_INPUT);
        assert_eq!(cfg(Limits::new().index_bits(20)).index_bits(), 20);
        let lifted = Limits::new().one_stream_max(None).self_stream_max(None).random_parse_max(None);
        assert_eq!(cfg(lifted).stream_maxima(), (usize::MAX, usize::MAX, usize::MAX));
        assert_eq!(cfg(Limits::new()).stream_maxima(), (32 << 20, 8 << 20, 8 << 20));
        // The level's cap, another, or none.
        for (level, cap) in [(1, 125), (3, 125), (4, 150), (5, 400), (6, 1000)] {
            assert_eq!(Options::level(level).config().slowdown_cap(), cap, "level {level}");
            assert_eq!(Options::level(level).max_slowdown(Some(200)).config().slowdown_cap(), 200);
            assert_eq!(Options::level(level).max_slowdown(Some(50)).config().slowdown_cap(), 100);
            assert_eq!(Options::level(level).max_slowdown(None).config().slowdown_cap(), 0);
        }
    }

    /// A deeper search finds other matches in repetitive data: the delta differs and decodes.
    #[test]
    fn search_depth_searches_further() {
        let line = |k: usize| std::format!("{k:05} {} {}\n", ["red", "green", "blue"][k % 3], k * 7 % 101).into_bytes();
        let base: Vec<u8> = (0..20_000).flat_map(line).collect();
        let new: Vec<u8> = (0..20_000).rev().step_by(3).flat_map(|k| line(k * 13 % 20_000)).collect();
        assert_eq!(Options::level(3).search_depth(1).config(), Options::level(3).config());
        let delta = |depth: u8| crate::encode_one(&base, &new, Options::level(3).threads(1).search_depth(depth));
        let deeper = delta(8);
        assert_ne!(delta(1), deeper);
        assert_eq!(crate::decode(&base[..], &deeper).unwrap(), new);
    }

    fn noise(n: usize, mut x: u64) -> Vec<u8> {
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 56) as u8
            })
            .collect()
    }

    /// Base64 runs below the least share of the new data are not tried, unless the share is
    /// removed.
    #[cfg(feature = "base64")]
    #[test]
    fn base64_share_bounds_the_layers_tries() {
        const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let encoded: Vec<u8> = noise(6144, 3).chunks(3).flat_map(|c| {
            let v = u32::from(c[0]) << 16 | u32::from(c[1]) << 8 | u32::from(c[2]);
            [18, 12, 6, 0].map(|s| TABLE[(v >> s & 63) as usize])
        }).collect();
        let text: Vec<u8> = (0..8000).flat_map(|k| std::format!("line {k} of the notebook's prose\n").into_bytes()).collect();
        let new = [&text[..100_000], b"\"image/png\": \"", &encoded, b"\"\n", &text[100_000..]].concat();
        assert!(encoded.len() * 32 < new.len() && encoded.len() >= 4096);
        assert!(crate::base64::plan(&text, &new, BASE64_SHARE).is_none());
        assert!(crate::base64::plan(&text, &new, Limits::new().base64_share(None).base64_share).is_some());
        assert!(crate::base64::plan(&text, &new, Limits::new().base64_share(Some(64)).base64_share).is_some());
    }

    /// Smaller index tables index a large base more sparsely: the delta differs.
    #[test]
    fn index_bits_bound_the_tables() {
        let base = noise(3 << 20, 1);
        let mut new = base.clone();
        for k in 0..64 {
            let at = k * 45_000 + 1000;
            new[at..at + 8].copy_from_slice(b"CHANGED!");
        }
        new.extend_from_slice(&base[100_000..400_000]);
        let delta = |limits: Limits| crate::encode_one(&base, &new, Options::level(3).threads(1).limits(limits));
        let (wide, narrow) = (delta(Limits::new()), delta(Limits::new().index_bits(16)));
        assert_ne!(wide, narrow);
        assert_eq!(crate::decode(&base[..], &narrow).unwrap(), new);
    }
}
