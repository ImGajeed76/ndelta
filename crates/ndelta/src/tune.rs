//! Research knobs read from `NDT_<NAME>` environment variables (in builds with
//! `RUSTFLAGS="--cfg ndelta_knobs"`, not a Cargo feature). Not part of the format.

/// The knob `NDT_<name>`, or `default` if it is not set (always without `ndelta_knobs`).
pub(crate) fn get(name: &str, default: usize) -> usize {
    #[cfg(ndelta_knobs)]
    {
        use crate::prelude::*;
        use alloc::collections::BTreeMap;
        static VALUES: crate::sync::Once<BTreeMap<String, usize>> = crate::sync::Once::new();
        let values = VALUES.get_or_init(|| {
            // `vars_os`: an entry that is not UTF-8 (not a knob) is skipped, where `vars` panics.
            std::env::vars_os()
                .filter_map(|(k, v)| Some((k.to_str()?.strip_prefix("NDT_")?.to_owned(), v.to_str()?.parse().ok()?)))
                .collect()
        });
        if values.is_empty() {
            return default;
        }
        values.get(name).copied().unwrap_or(default)
    }
    #[cfg(not(ndelta_knobs))]
    {
        let _ = name;
        default
    }
}

/// A decoded segment's copies and literal bytes for [`work`] (nothing without `ndelta_knobs`), and
/// its runs of literals: how many, and their bytes beyond each of `RUN_TAILS`.
#[derive(Default)]
pub(crate) struct Tally {
    #[cfg(ndelta_knobs)]
    counts: [u64; 3 + RUN_TAILS.len()],
}

/// Run lengths beyond which [`Tally`] counts literals.
#[cfg(ndelta_knobs)]
const RUN_TAILS: [usize; 6] = [4, 8, 16, 32, 64, 128];

#[cfg_attr(not(ndelta_knobs), allow(clippy::unused_self))]
impl Tally {
    #[inline(always)]
    pub(crate) fn copy(&mut self) {
        #[cfg(ndelta_knobs)]
        {
            self.counts[0] += 1;
        }
    }

    /// A run of `n` literals.
    #[inline(always)]
    pub(crate) fn literals(&mut self, n: usize) {
        self.literal_bytes(n);
        self.run(n);
    }

    /// `n` literals, not as a run of them.
    #[inline(always)]
    pub(crate) fn literal_bytes(&mut self, n: usize) {
        #[cfg(ndelta_knobs)]
        {
            self.counts[1] += n as u64;
        }
        let _ = n;
    }

    /// A run of `n` literals counted apart ([`Tally::literal_bytes`]).
    #[inline(always)]
    pub(crate) fn run(&mut self, n: usize) {
        #[cfg(ndelta_knobs)]
        if n > 0 {
            self.counts[2] += 1;
            for (k, &t) in RUN_TAILS.iter().enumerate() {
                self.counts[3 + k] += n.saturating_sub(t) as u64;
            }
        }
        let _ = n;
    }

    /// Reports a segment of `layout` that decoded `out` bytes from `bytes`.
    pub(crate) fn report(&self, layout: &str, out: usize, bytes: usize) {
        #[cfg(ndelta_knobs)]
        {
            let mut values = alloc::vec![
                ("segs", 1),
                ("ops", self.counts[0]),
                ("lits", self.counts[1]),
                ("out", out as u64),
                ("bytes", bytes as u64),
            ];
            if self.counts[2] > 0 {
                const NAMES: [&str; 6] = ["tail4", "tail8", "tail16", "tail32", "tail64", "tail128"];
                #[allow(clippy::disallowed_methods)] // research builds only: six values
                values.push(("runs", self.counts[2]));
                values.extend(NAMES.iter().zip(&self.counts[3..]).map(|(&name, &n)| (name, n)));
            }
            work::add(layout, &values);
        }
        let _ = (layout, out, bytes);
    }
}

/// Decode work counted by layout (with `ndelta_knobs`, when `NDT_DSTAT` is set): what the encoder's
/// decode-time estimate is fitted to. Not part of the format.
#[cfg(ndelta_knobs)]
pub(crate) mod work {
    use crate::prelude::*;
    use alloc::collections::BTreeMap;
    use alloc::format;

    static COUNTS: std::sync::Mutex<BTreeMap<String, u64>> = std::sync::Mutex::new(BTreeMap::new());

    /// Adds `values` to the counters `<layout>.<name>`.
    #[allow(clippy::disallowed_methods)] // knobs builds only: one count a name of the research's counters
    pub(crate) fn add(layout: &str, values: &[(&str, u64)]) {
        if super::get("DSTAT", 0) == 0 {
            return;
        }
        let mut counts = COUNTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        for &(name, v) in values {
            *counts.entry(format!("{layout}.{name}")).or_default() += v;
        }
    }

    /// Symbols decoded without their table (counted in the hot loop, so apart).
    pub(crate) static SLOW: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

    /// Change flags decoded in runs of zeros with an unsettled and a settled probability
    /// (research: what approximate copies' decoding time follows).
    pub(crate) static FLAGS_UNSETTLED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
    pub(crate) static FLAGS_SETTLED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

    /// [`report`], the counters then cleared: each segment's own (`NDT_SEGTIME=1` decoding on one
    /// thread).
    pub(crate) fn take() -> String {
        let counts = report();
        COUNTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
        counts
    }

    /// The counters so far as `name=value` pairs.
    pub(crate) fn report() -> String {
        for (name, c) in [("unsettled", &FLAGS_UNSETTLED), ("settled", &FLAGS_SETTLED)] {
            let n = c.swap(0, core::sync::atomic::Ordering::Relaxed);
            if n > 0 {
                add("flags", &[(name, n)]);
            }
        }
        let slow = SLOW.load(core::sync::atomic::Ordering::Relaxed);
        if slow > 0 {
            add("tables", &[("slow", slow)]);
            SLOW.store(0, core::sync::atomic::Ordering::Relaxed);
        }
        let counts = COUNTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        counts.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" ")
    }
}
