//! Stand-ins for the DEX and Java class maps where the `jvm` feature is off: nothing is a
//! DEX or class file to the encoder, and the decoder refuses deltas that remap them.

use crate::Error;
use crate::prelude::*;

/// No maps can exist without the feature.
pub(crate) enum Maps {}

impl Maps {
    pub(crate) fn is_identity(&self) -> bool {
        match *self {}
    }
}

pub(crate) fn maps(_: &[u8], _: &[u8]) -> Option<Maps> {
    None
}

pub(crate) fn write_maps(maps: &Maps, _: &mut Vec<u8>) {
    match *maps {}
}

#[cfg(feature = "containers")]
pub(crate) fn read_maps(_: &[u8], _: &[u8]) -> Result<Maps, Error> {
    Err(Error::MissingFeature("jvm"))
}

#[cfg(feature = "containers")]
pub(crate) fn remap(_: &[u8], maps: &Maps) -> Vec<u8> {
    match *maps {}
}

pub(crate) fn remapped(_: &[u8], maps: &Maps) -> Vec<u8> {
    match *maps {}
}

pub(crate) fn remap_from(_: &[u8], _: &[u8], _: crate::Lim<'_>) -> Result<Vec<u8>, Error> {
    Err(Error::MissingFeature("jvm"))
}

pub(crate) mod dex {
    // `Maps` is named by the container layer only.
    #[allow(unused_imports)]
    pub(crate) use super::{Maps, maps, remap_from, remapped, write_maps};

    pub(crate) fn is_dex(_: &[u8]) -> bool {
        false
    }
}

#[cfg(feature = "containers")]
pub(crate) mod jclass {
    pub(crate) use super::{Maps, maps, read_maps, remap, write_maps};

    pub(crate) fn is_class(_: &[u8]) -> bool {
        false
    }
}
