//! Stand-in for `ndelta_deflate::correct` where the `corrections` feature is off: deflate
//! streams that zlib did not write stay compressed, and the decoder refuses deltas that rebuild
//! such streams (the container layer checks first and names the feature).

use crate::prelude::*;

/// A base stream's tokens to guess from: never made without the feature.
pub(crate) struct Base<'a>(core::marker::PhantomData<&'a ()>);

impl<'a> Base<'a> {
    pub(crate) fn from_packed(_: &'a [u8], _: Vec<u32>) -> Option<Self> {
        None
    }
}

pub(crate) fn corrections_if<S>(_: &S, _: &[u8], _: Option<&Base<'_>>, _: &dyn Fn(usize) -> bool) -> Option<Vec<u8>> {
    None
}

pub(crate) fn reuses(_: &[u8]) -> bool {
    false
}

pub(crate) fn rebuild(_: &[u8], _: &[u8]) -> Result<Vec<u8>, ()> {
    Err(())
}

pub(crate) fn rebuild_reusing(_: &[u8], _: &[u8], _: Option<&Base<'_>>) -> Result<Vec<u8>, ()> {
    Err(())
}
