//! Stand-in for `ndelta_deflate::correct` where the `corrections` feature is off: deflate
//! streams that zlib did not write stay compressed, and the decoder refuses deltas that rebuild
//! such streams (the container layer checks first and names the feature).
#![allow(clippy::disallowed_methods)] // C21 roll-out: this module's growth is not yet through crate::grow

use crate::prelude::*;

/// A base stream's tokens to guess from: never made without the feature.
pub(crate) struct Base<'a>(core::marker::PhantomData<&'a ()>);

impl<'a> Base<'a> {
    pub(crate) fn from_packed(_: &'a [u8], _: Vec<u32>) -> Option<Self> {
        None
    }
}

pub(crate) fn corrections_if_up_to<S>(_: &S, _: &[u8], _: Option<&Base<'_>>, _: &dyn Fn(usize) -> bool, _: usize) -> Option<Vec<u8>> {
    None
}

pub(crate) fn reuses(_: &[u8]) -> bool {
    false
}
