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

pub(crate) fn read_maps(_: &[u8], _: &[u8]) -> Result<Maps, Error> {
    Err(Error::MissingFeature("jvm"))
}

pub(crate) fn remap(_: &[u8], maps: &Maps) -> Vec<u8> {
    match *maps {}
}

pub(crate) mod dex {
    use super::Error;
    use crate::prelude::*;
    // `Maps` is named by the container layer only.
    #[allow(unused_imports)]
    pub(crate) use super::{Maps, maps, write_maps};

    pub(crate) fn read_maps(data: &[u8], base: &[u8], _: bool) -> Result<Maps, Error> {
        super::read_maps(data, base)
    }

    pub(crate) fn remap(base: &[u8], maps: &Maps, _: bool) -> Vec<u8> {
        super::remap(base, maps)
    }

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
