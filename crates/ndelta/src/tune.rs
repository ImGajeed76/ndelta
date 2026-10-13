//! Research knobs read from `NDT_<NAME>` environment variables. Not part of the format.

use std::collections::HashMap;
use std::sync::OnceLock;

pub(crate) fn get(name: &str, default: usize) -> usize {
    static VALUES: OnceLock<HashMap<String, usize>> = OnceLock::new();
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
