//! Research knobs read from `NDT_<NAME>` environment variables (with `std`). Not part of the
//! format.

/// The knob `NDT_<name>`, or `default` if it is not set (always without `std`).
pub(crate) fn get(name: &str, default: usize) -> usize {
    #[cfg(feature = "std")]
    {
        use crate::prelude::*;
        use alloc::collections::BTreeMap;
        static VALUES: crate::sync::Once<BTreeMap<String, usize>> = crate::sync::Once::new();
        let values = VALUES.get_or_init(|| {
            std::env::vars()
                .filter_map(|(k, v)| Some((k.strip_prefix("NDT_")?.to_owned(), v.parse().ok()?)))
                .collect()
        });
        if values.is_empty() {
            return default;
        }
        values.get(name).copied().unwrap_or(default)
    }
    #[cfg(not(feature = "std"))]
    {
        let _ = name;
        default
    }
}
