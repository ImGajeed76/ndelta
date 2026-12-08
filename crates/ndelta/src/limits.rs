//! The encoder's size and memory limits ([`Limits`]): each a default that bounds encoding time or
//! memory, never something the format needs. Every one can be raised, and those where it makes
//! sense removed.
#![allow(clippy::disallowed_methods)] // C21 roll-out: this module's growth is not yet through crate::grow

use core::fmt;

/// The encoder's size and memory limits, given to [`Options::limits`](crate::Options::limits).
///
/// Each limit bounds encoding time or memory (or, for `xz_memory`, the memory a delta's
/// decoder uses to rebuild xz streams on several threads); none is needed by the format, and
/// none changes what a delta can describe. Raising one costs time or memory and may make
/// deltas smaller; the defaults are what ndelta's levels were tuned with. `None`, where a
/// builder takes an `Option`, removes the limit. Every limit has a range ([`Limit::range`],
/// some narrower on 32-bit targets): builders clamp into it, and [`Limits::set`] refuses
/// values outside it. Sizes are kept in whole KiB (rounded down), the suffix array's bound in
/// whole MiB.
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
    /// Each limit of [`Limits::ALL`], in its order, in its unit ([`Limit::shift`]): `NONE` for
    /// no limit. Kept small: `Options` holds them and is passed by value throughout the encoder.
    values: [u32; COUNT],
}

/// No limit, as [`Limits`] keeps it.
const NONE: u32 = u32::MAX;

/// The limits' places in [`Limits::ALL`].
pub(crate) mod at {
    pub(crate) const SUFFIX_ARRAY_MAX: usize = 0;
    pub(crate) const SUFFIX_ARRAY_BUDGET: usize = 1;
    pub(crate) const INDEX_BITS: usize = 2;
    pub(crate) const STREAM_WINDOW: usize = 3;
    pub(crate) const STREAM_SEGMENT_LOG: usize = 4;
    pub(crate) const ARCHIVE_STREAM_FROM: usize = 5;
    pub(crate) const ONE_STREAM_MAX: usize = 6;
    pub(crate) const SELF_STREAM_MAX: usize = 7;
    pub(crate) const RANDOM_PARSE_MAX: usize = 8;
    pub(crate) const ARCHIVE_MAX_PLAIN: usize = 9;
    pub(crate) const CORRECTIONS_FULL_MAX: usize = 10;
    pub(crate) const DEFLATE_ANALYSIS_MAX: usize = 11;
    pub(crate) const XZ_MEMORY: usize = 12;
    pub(crate) const ZSTD_AFTER_MAX: usize = 13;
    pub(crate) const BASE64_SHARE: usize = 14;
}
const COUNT: usize = 15;

/// The stream encoder's base window ([`Limits::stream_window`]).
const STREAM_WINDOW: u64 = 1 << 31;
/// Its segments, log2 ([`Limits::stream_segment_log`]).
const STREAM_SEGMENT_LOG: u64 = 23;
/// Archives in memory from this size on are coded by the stream encoder
/// ([`Limits::archive_stream_from`]): a 5 GB stored zip whose 1.7 GB kernel tar
/// changed took 4,555,312 bytes in memory and takes 3,871,120 (the tars alone 3,879,240), CPU
/// 75 -> 55 s, peak heap 1.4 -> 5.5 GB (the entry on both sides).
const ARCHIVE_STREAM_FROM: u64 = 1 << 30;
/// Memory the multithreaded xz encoder may use for more threads ([`Limits::xz_memory`]).
pub(crate) const XZ_MEMORY: usize = 1 << 30;
/// The base64 layer's least share of the new data, `1 / BASE64_SHARE` ([`Limits::base64_share`]).
pub(crate) const BASE64_SHARE: usize = 32;

/// The suffix array builder's own bound: the input and base together below 1 GiB (the
/// range's 1 GiB is kept as 1023 MiB).
pub(crate) const SUFFIX_ARRAY_MAX: usize = (1 << 30) - 1;
/// Ranges that hold allocations or segment arithmetic within the address space: index tables
/// of `2^bits` positions, streamed segments of `2^log` bytes (32-bit targets: 256 MiB tables,
/// 32 MiB segments, the longest stream whose tables a `Vec` holds, `crate::stream_held`).
const WIDE: bool = usize::BITS > 32;
const INDEX_BITS_MAX: u64 = if WIDE { 30 } else { 26 };
const SEGMENT_LOG_MAX: u64 = if WIDE { 30 } else { crate::HELD_SEGMENT_LOG as u64 };

const M: u64 = 1 << 20;
const G: u64 = 1 << 30;

impl Limits {
    /// Every limit [`Limits::set`] takes, in the order the builders document them.
    pub const ALL: &'static [Limit] = &[
        Limit::size("suffix-array-max", "256M", crate::sa::MAX_INPUT as u64, (M, G), false, 20, "levels 4-6: suffix array over base and new data up to this size"),
        Limit::size("suffix-array-budget", "96M", crate::encode::SA_BUDGET as u64, (0, u64::MAX), true, 10, "suffix array inside an expanded layer: the input's size and this much more"),
        Limit::number("index-bits", "26", crate::encode::MAX_SLOTS_LOG2 as u64, (16, INDEX_BITS_MAX), false, "hashed index tables hold 2^N positions"),
        Limit::size("stream-window", "2G", STREAM_WINDOW, (M, u64::MAX), true, 10, "stream encoder: base indexed whole up to this size, else a window"),
        Limit::number("stream-segment-log", "23", STREAM_SEGMENT_LOG, (16, SEGMENT_LOG_MAX), false, "stream encoder: segments of 2^N bytes"),
        Limit::size("archive-stream-from", "1G", ARCHIVE_STREAM_FROM, (0, u64::MAX), true, 10, "archives this large are coded by the stream encoder"),
        Limit::size("one-stream-max", "32M", crate::encode::ONE_STREAM_MAX as u64, (0, u64::MAX), true, 10, "binary data up to this size may be parsed as one stream"),
        Limit::size("self-stream-max", "8M", crate::encode::SELF_STREAM_MAX as u64, (0, u64::MAX), true, 10, "level 3: self-repeating binary data up to this size as one stream"),
        Limit::size("random-parse-max", "8M", crate::encode::RANDOM_PARSED_MAX as u64, (0, u64::MAX), true, 10, "levels 5-6: random-looking data searched in full up to this size"),
        Limit::size("archive-max-plain", "2G", 2 * G, (0, 4 * G), false, 10, "stream encoder: zip entries expanded up to this plain size"),
        Limit::size("corrections-full-max", "8M", 8 * M, (0, u64::MAX), true, 10, "non-zlib deflate streams up to this plain size get the full trials"),
        Limit::size("deflate-analysis-max", "256M", 256 * M, (0, u64::MAX), true, 10, "deflate streams past this plain size get zlib's read settings only"),
        Limit::size("xz-memory", "1G", XZ_MEMORY as u64, (0, u64::MAX), true, 10, "memory for more threads rebuilding an xz stream"),
        Limit::size("zstd-after-max", "8M", 8 * M, (0, u64::MAX), true, 10, "zstd frame after the base tried up to this base and new size"),
        Limit::number("base64-share", "32", BASE64_SHARE as u64, (1, u64::MAX), true, "base64 layer tried where runs are at least 1/N of the new data"),
    ];

    /// The defaults: what the levels were tuned with.
    #[must_use]
    pub const fn new() -> Self {
        let mut values = [0; COUNT];
        let mut i = 0;
        while i < COUNT {
            values[i] = Self::ALL[i].stored(Self::ALL[i].default_value);
            i += 1;
        }
        Self { values }
    }

    /// The same with limit `i` set to `value` (`None`: no limit, where the limit takes it),
    /// clamped into its range.
    const fn with(self, i: usize, value: Option<u64>) -> Self {
        let limit = &Self::ALL[i];
        let mut values = self.values;
        values[i] = match value {
            Some(v) => limit.stored(if v < limit.range.0 { limit.range.0 } else if v > limit.range.1 { limit.range.1 } else { v }),
            None if limit.none => NONE,
            None => values[i],
        };
        Self { values }
    }

    /// Limit `i` in bytes or as a number (`usize::MAX`: none, or past the address space).
    #[allow(clippy::cast_possible_truncation)] // checked
    pub(crate) const fn get(&self, i: usize) -> usize {
        let v = self.values[i];
        let n = (v as u64) << Self::ALL[i].shift;
        if v == NONE || n > usize::MAX as u64 { usize::MAX } else { n as usize }
    }

    /// Limit `i` as a 64-bit count (`u64::MAX`: none).
    #[cfg(feature = "std")]
    pub(crate) const fn get_u64(&self, i: usize) -> u64 {
        let v = self.values[i];
        if v == NONE { u64::MAX } else { (v as u64) << Self::ALL[i].shift }
    }

    /// Whether limit `i` is not at its default (explicitly set).
    pub(crate) const fn changed(&self, i: usize) -> bool {
        self.values[i] != DEFAULTS.values[i]
    }

    /// Levels 4-6 build a suffix array over the base and the new data together where both
    /// hold at most `bytes` (default 256 MiB; 1 MiB to 1 GiB, kept as at most 1023 MiB, the
    /// builder's own bound): it finds long matches the hashed indexes miss. It takes about 10
    /// bytes of memory a byte of input at its peak (2.5 GiB at the default), and some seconds
    /// a hundred MiB.
    #[must_use]
    pub const fn suffix_array_max(self, bytes: usize) -> Self {
        self.with(at::SUFFIX_ARRAY_MAX, Some(bytes as u64))
    }

    /// Inside a layer that expanded its input (a container's streams), the suffix array covers
    /// at most the input's size and `bytes` more (default 96 MiB; `None`: up to
    /// [`Limits::suffix_array_max`]), so that its memory follows the input's size and not what
    /// the input holds: a 1.9 MB PDF whose images expand to 177 MB took 2.2 GB without it.
    #[must_use]
    pub const fn suffix_array_budget(self, bytes: Option<usize>) -> Self {
        self.with(at::SUFFIX_ARRAY_BUDGET, wide(bytes))
    }

    /// The hashed indexes of the base, its long strings and the new data hold at most
    /// `2^bits` positions each (default 26: 256 MiB a table at 4 bytes a position; 16 to 30,
    /// on 32-bit targets to 26). Larger inputs are indexed proportionally more sparsely from
    /// twice that size on, and find fewer matches; each bit more doubles the tables' memory.
    /// The parsers' small near tables (at most 2^17 positions) are not bounded by it.
    #[must_use]
    pub const fn index_bits(self, bits: u32) -> Self {
        self.with(at::INDEX_BITS, Some(bits as u64))
    }

    /// The stream encoder (`encode_stream`, and in-memory archives
    /// past [`Limits::archive_stream_from`]) indexes a base up to `bytes` whole (default 2 GiB,
    /// at least 1 MiB; `None`: any base whole), and a larger one a window this large at a time
    /// around where the new data is: matches farther away are missed. The index takes memory in
    /// proportion.
    #[must_use]
    pub const fn stream_window(self, bytes: Option<usize>) -> Self {
        self.with(at::STREAM_WINDOW, wide(bytes))
    }

    /// The stream encoder codes the new data in segments of `2^log` bytes (default 23: 8 MiB;
    /// 16 to 30, on 32-bit targets to 25), each with its own layout, coded on all threads and
    /// decoded the same way; new data shorter than two segments is coded in memory. Larger
    /// segments copy across more data and hold more memory a thread.
    #[must_use]
    pub const fn stream_segment_log(self, log: u32) -> Self {
        self.with(at::STREAM_SEGMENT_LOG, Some(log as u64))
    }

    /// An archive in memory of at least `bytes` (default 1 GiB; `None`: never) whose changed
    /// entries the stream encoder can expand one group at a time is coded by it, which needs
    /// a few times less memory than the container layer's whole expansion.
    #[must_use]
    pub const fn archive_stream_from(self, bytes: Option<usize>) -> Self {
        self.with(at::ARCHIVE_STREAM_FROM, wide(bytes))
    }

    /// Binary new data up to `bytes` (default 32 MiB; `None`: any) may be parsed as one stream
    /// rather than in windows on all threads, where windows parsed apart would miss what it
    /// repeats or where the base matches little of it: one thread parses about 1 MB/s at
    /// level 3, and the delta decodes on one thread. The encoder uses it in whole MiB, as
    /// [`Limits::self_stream_max`] and [`Limits::random_parse_max`].
    #[must_use]
    pub const fn one_stream_max(self, bytes: Option<usize>) -> Self {
        self.with(at::ONE_STREAM_MAX, wide(bytes))
    }

    /// At level 3, binary new data up to `bytes` (default 8 MiB; `None`: up to
    /// [`Limits::one_stream_max`]) that repeats itself across windows is also coded as one
    /// stream (PNG screenshots' rows).
    #[must_use]
    pub const fn self_stream_max(self, bytes: Option<usize>) -> Self {
        self.with(at::SELF_STREAM_MAX, wide(bytes))
    }

    /// Levels 5 and 6 search all of random-looking binary data the base does not match
    /// (compressed or encrypted) up to `bytes` (default 8 MiB; `None`: any), for the little
    /// structure it keeps; larger such data is scanned quickly, as the lower levels do. The
    /// full search takes several times as long.
    #[must_use]
    pub const fn random_parse_max(self, bytes: Option<usize>) -> Self {
        self.with(at::RANDOM_PARSE_MAX, wide(bytes))
    }

    /// The stream encoder expands a changed zip entry whose plain text, old and new, is at most
    /// `bytes` (default 2 GiB; 0 to 4 GiB, the format's bound with big streams), coding its
    /// group in memory at about 4 bytes a byte of plain text; larger entries stay compressed.
    #[must_use]
    pub const fn archive_max_plain(self, bytes: u64) -> Self {
        self.with(at::ARCHIVE_MAX_PLAIN, Some(bytes))
    }

    /// Deflate streams that zlib did not write and that hold at most `bytes` of plain text
    /// (default 8 MiB; `None`: any) have the best three predictor settings coded in full, and
    /// may follow the base's stream loosely; larger ones code the best one only, as each try
    /// takes a whole pass over the stream.
    #[must_use]
    pub const fn corrections_full_max(self, bytes: Option<usize>) -> Self {
        self.with(at::CORRECTIONS_FULL_MAX, wide(bytes))
    }

    /// Deflate streams of more than `bytes` of plain text (default 256 MiB, the container
    /// layer's bound per stream: only big streams, [`Options::big_streams`](crate::Options::big_streams),
    /// are larger; `None`: any) are only tried with zlib's settings read from the stream: the
    /// recipe search, following the base's stream and corrections each take passes over the
    /// whole stream.
    #[must_use]
    pub const fn deflate_analysis_max(self, bytes: Option<usize>) -> Self {
        self.with(at::DEFLATE_ANALYSIS_MAX, wide(bytes))
    }

    /// Rebuilding an xz stream on several threads takes up to `bytes` more memory for the
    /// threads (default 1 GiB; `None`: any): at the high presets each takes some 700 MiB, so
    /// the default rebuilds `xz -9` streams on one thread. The output is the same on any
    /// number of threads.
    #[must_use]
    pub const fn xz_memory(self, bytes: Option<usize>) -> Self {
        self.with(at::XZ_MEMORY, wide(bytes))
    }

    /// The zstd frame after the base ([`Options::zstd_after`](crate::Options::zstd_after)) is
    /// tried where base and new data together are at most `bytes` (default 8 MiB; `None`: up to
    /// the zstd encoder's own 1 GiB): it takes about 0.2 s per MiB, and above 8 MiB it lost on
    /// every executable measured while winning about 10% on some large fonts.
    #[must_use]
    pub const fn zstd_after_max(self, bytes: Option<usize>) -> Self {
        self.with(at::ZSTD_AFTER_MAX, wide(bytes))
    }

    /// The base64 layer is tried where base64 runs make up at least `1 / n` of the new data
    /// (default 32, at least 1; `None`: any share) and 4 KiB: trying it costs a second whole
    /// encode. Files of 1 MiB or more are sampled for that.
    #[must_use]
    pub const fn base64_share(self, n: Option<usize>) -> Self {
        self.with(at::BASE64_SHARE, wide(n))
    }

    /// Sets the limit named `name` (as [`Limits::ALL`] lists them) to `value`, `None` for no
    /// limit: the form command lines and configuration files take.
    ///
    /// # Errors
    ///
    /// [`LimitError`] for a name not listed, a value outside the limit's range, or `None` for
    /// a limit that cannot be removed.
    pub fn set(self, name: &str, value: Option<u64>) -> Result<Self, LimitError> {
        let i = Self::ALL.iter().position(|l| l.name == name).ok_or(LimitError::Unknown)?;
        let limit = &Self::ALL[i];
        match value {
            None if !limit.none => Err(LimitError::NotRemovable),
            Some(v) if v < limit.range.0 || v > limit.range.1 => Err(LimitError::OutOfRange),
            _ => Ok(self.with(i, value)),
        }
    }

    /// New data shorter than two segments is not streamed: [`crate::encode_stream`] codes it
    /// in memory.
    #[cfg(feature = "std")]
    pub(crate) const fn min_streamed(&self) -> usize {
        2usize << self.values[at::STREAM_SEGMENT_LOG]
    }
}

/// [`Limits::new`], kept.
static DEFAULTS: Limits = Limits::new();

/// An `Option<usize>` as [`Limits::with`] takes it.
const fn wide(n: Option<usize>) -> Option<u64> {
    match n {
        Some(n) => Some(n as u64),
        None => None,
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self::new()
    }
}

/// One of [`Limits::ALL`]: a limit's name for [`Limits::set`], its default and range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limit {
    /// The name [`Limits::set`] takes (the builder's, with `-` for `_`).
    pub name: &'static str,
    /// The default, as a command line would write it (sizes with K, M, G).
    pub default: &'static str,
    /// The values taken, inclusive (on this target).
    pub range: (u64, u64),
    /// Whether the limit is a size in bytes (else a number).
    pub bytes: bool,
    /// Whether `None` (no limit) is taken.
    pub none: bool,
    /// What it bounds, in a line.
    pub about: &'static str,
    /// The default's value.
    default_value: u64,
    /// The unit [`Limits`] keeps it in, log2 of bytes (sizes in KiB: 10).
    shift: u8,
}

impl Limit {
    #[allow(clippy::too_many_arguments)]
    const fn size(name: &'static str, default: &'static str, default_value: u64, range: (u64, u64), none: bool, shift: u8, about: &'static str) -> Self {
        Self { name, default, range, bytes: true, none, about, default_value, shift }
    }

    const fn number(name: &'static str, default: &'static str, default_value: u64, range: (u64, u64), none: bool, about: &'static str) -> Self {
        Self { name, default, range, bytes: false, none, about, default_value, shift: 0 }
    }

    /// `value` (within the range) in the unit kept: rounded down, at most one below `NONE`,
    /// and the suffix array's within its builder's bound.
    #[allow(clippy::cast_possible_truncation)] // checked
    const fn stored(&self, value: u64) -> u32 {
        let value = if self.shift == 20 && value > SUFFIX_ARRAY_MAX as u64 { SUFFIX_ARRAY_MAX as u64 } else { value };
        let v = value >> self.shift;
        if v >= NONE as u64 { NONE - 1 } else { v as u32 }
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

impl core::error::Error for LimitError {}

// The defaults are within their ranges, and kept exactly.
const _: () = {
    let mut i = 0;
    while i < COUNT {
        let l = &Limits::ALL[i];
        assert!(l.range.0 <= l.default_value && l.default_value <= l.range.1);
        assert!(((l.stored(l.default_value) as u64) << l.shift) == l.default_value);
        i += 1;
    }
};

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

    /// The table's defaults are the builders', and every name sets its own limit.
    #[test]
    fn the_table_lists_every_limit_with_its_default() {
        let defaults = Limits::new();
        for limit in Limits::ALL {
            let value = size(limit.default);
            assert!(limit.range.0 <= value && value <= limit.range.1, "{}", limit.name);
            assert_eq!(defaults.set(limit.name, Some(value)), Ok(defaults), "{}", limit.name);
            // Another value (sizes are kept in KiB, the suffix array's in MiB: a MiB apart).
            let step = if limit.bytes { 1 << 20 } else { 1 };
            let other = if value + step > limit.range.1 { value - step } else { value + step };
            assert_ne!(defaults.set(limit.name, Some(other)), Ok(defaults), "{}", limit.name);
            // The builders clamp into the range set() takes: its ends, set or clamped to, agree.
            let i = Limits::ALL.iter().position(|l| l.name == limit.name).unwrap();
            assert_eq!(defaults.set(limit.name, Some(limit.range.0)), Ok(defaults.with(i, Some(0))), "{}", limit.name);
            assert_eq!(defaults.set(limit.name, Some(limit.range.1)), Ok(defaults.with(i, Some(u64::MAX))), "{}", limit.name);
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
        // Builders clamp to the ranges (per target).
        assert_eq!(Limits::new().index_bits(40).get(at::INDEX_BITS) as u64, INDEX_BITS_MAX);
        assert_eq!(Limits::new().suffix_array_max(5).get(at::SUFFIX_ARRAY_MAX), 1 << 20);
        assert_eq!(Limits::new().suffix_array_max(1 << 30).get(at::SUFFIX_ARRAY_MAX), 1023 << 20);
        assert_eq!(Limits::new().set("suffix-array-max", Some(1 << 30)), Ok(Limits::new().suffix_array_max(1 << 30)));
        assert_eq!(Limits::new().stream_window(Some(0)).get(at::STREAM_WINDOW), 1 << 20);
        assert_eq!(Limits::new().stream_segment_log(2).get(at::STREAM_SEGMENT_LOG), 16);
        assert_eq!(Limits::new().stream_segment_log(40).get(at::STREAM_SEGMENT_LOG) as u64, SEGMENT_LOG_MAX);
        // Sizes in whole KiB; none; past 4 TiB as 4 TiB less a KiB.
        assert_eq!(Limits::new().xz_memory(Some(5000)).get(at::XZ_MEMORY), 4096);
        assert_eq!(Limits::new().xz_memory(None).get(at::XZ_MEMORY), usize::MAX);
        #[cfg(target_pointer_width = "64")]
        assert_eq!(Limits::new().xz_memory(Some(1 << 50)).get(at::XZ_MEMORY), ((1 << 32) - 2) << 10);
        assert_eq!(Limits::new().base64_share(Some(0)).get(at::BASE64_SHARE), 1);
        assert_eq!(Limits::new().base64_share(None).get(at::BASE64_SHARE), usize::MAX);
        assert_eq!(Limits::new().corrections_full_max(Some(0)).get(at::CORRECTIONS_FULL_MAX), 0);
        assert_eq!(Limits::new().corrections_full_max(Some(5000)).get(at::CORRECTIONS_FULL_MAX), 4096);
        assert_eq!(Limits::new().corrections_full_max(None).get(at::CORRECTIONS_FULL_MAX), usize::MAX);
        assert!(!Limits::new().changed(at::XZ_MEMORY) && Limits::new().xz_memory(None).changed(at::XZ_MEMORY));
    }

    /// The limits the encoder's configuration holds reach it, and the cap on decoding time.
    #[test]
    fn limits_reach_the_encoders_configuration() {
        let cfg = |limits: Limits| Options::level(5).limits(limits).config();
        assert_eq!(Options::level(3), Options::level(3).limits(Limits::new()));
        assert_ne!(Options::level(3), Options::level(3).limits(Limits::new().index_bits(20)));
        assert_eq!(cfg(Limits::new()).sa_max(), crate::sa::MAX_INPUT);
        assert_eq!(cfg(Limits::new().suffix_array_max(1000 << 20)).sa_max(), 1000 << 20);
        assert_eq!(cfg(Limits::new().suffix_array_max(SUFFIX_ARRAY_MAX)).sa_max(), 1023 << 20);
        // A limit left at its default leaves what the configuration holds (a level's value, a
        // research knob's) alone.
        let narrowed = crate::encode::Config::level(5).with_expansion(1 << 20, 96 << 20);
        let mut kept = narrowed.tunable();
        kept.limit(&Limits::new(), 1 << 20);
        assert_eq!(narrowed.with_tunable(kept).sa_max(), 97 << 20);
        // Inside an expansion of 1 MiB: the budget's 96 MiB more, or none.
        let expanded = |limits: Limits| Options { expanded_from: 1 << 20, ..Options::level(5).limits(limits) }.config().sa_max();
        assert_eq!(expanded(Limits::new()), 97 << 20);
        assert_eq!(expanded(Limits::new().suffix_array_budget(Some(10 << 20))), 11 << 20);
        assert_eq!(expanded(Limits::new().suffix_array_budget(None)), crate::sa::MAX_INPUT);
        assert_eq!(cfg(Limits::new().index_bits(20)).index_bits(), 20);
        let lifted = Limits::new().one_stream_max(None).self_stream_max(None).random_parse_max(None);
        assert_eq!(cfg(lifted).stream_maxima(), (usize::MAX, usize::MAX, usize::MAX));
        assert_eq!(cfg(Limits::new()).stream_maxima(), (32 << 20, 8 << 20, 8 << 20));
        // The level's cap, another, or none; lower levels' bodies keep their own.
        for (level, cap) in [(1, 125), (3, 125), (4, 150), (5, 400), (6, 1000)] {
            assert_eq!(Options::level(level).config().slowdown_cap(), cap, "level {level}");
            assert_eq!(Options::level(level).max_slowdown(Some(200)).config().slowdown_cap(), 200);
            assert_eq!(Options::level(level).max_slowdown(Some(50)).config().slowdown_cap(), 100);
            assert_eq!(Options::level(level).max_slowdown(None).config().slowdown_cap(), 0);
            assert_eq!(Options::level(level).max_slowdown(None).lower(1).config().slowdown_cap(), Options::level(level).lower(1).config().slowdown_cap(), "level {level}");
        }
        assert_eq!(crate::level4_options(Options::level(5).max_slowdown(None)).config().slowdown_cap(), 150);
    }

    /// Passing a level's own cap changes nothing, at every level (lower levels' bodies keep
    /// their caps: a raised cap there changed level 5's deltas).
    #[test]
    fn the_levels_own_cap_changes_nothing() {
        let line = |k: usize| std::format!("let value_{k} = compute({}, \"{}\");\n", k * 7 % 113, ["alpha", "beta", "gamma"][k % 3]).into_bytes();
        let base: Vec<u8> = (0..6000).flat_map(line).collect();
        let mut new: Vec<u8> = (0..6000).rev().step_by(2).flat_map(|k| line(k * 31 % 6000)).collect();
        new.extend(noise(60_000, 9).iter().map(|b| b'a' + b % 26));
        let binary = noise(200_000, 5);
        let mut changed = binary.clone();
        for k in (0..changed.len()).step_by(97) {
            changed[k] ^= 1;
        }
        for (level, cap) in [(1, 125), (3, 125), (4, 150), (5, 400), (6, 1000)] {
            for (b, n) in [(&base, &new), (&binary, &changed)] {
                let at = |o: Options| crate::encode_one(b, n, o.threads(1));
                assert!(at(Options::level(level)) == at(Options::level(level).max_slowdown(Some(cap))), "level {level}");
            }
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
        assert!(crate::base64::plan(&text, &new, Limits::new().base64_share(None).get(at::BASE64_SHARE)).is_some());
        assert!(crate::base64::plan(&text, &new, Limits::new().base64_share(Some(64)).get(at::BASE64_SHARE)).is_some());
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
