//! Stand-in for the context-mixing literal model where the `cm` feature is off: never made
//! (the encoder does not choose it, the decoder refuses deltas that name it).
#![allow(clippy::disallowed_methods)] // C21 roll-out: this module's growth is not yet through crate::grow

/// No model can exist without the feature.
#[derive(Clone, Debug)]
pub(crate) enum Cm {}

/// Never made either.
pub(crate) struct Prediction {
    pub(crate) p: u32,
}

impl Cm {
    pub(crate) fn begin(&mut self, _: (u8, u8, u64), _: bool) {
        match *self {}
    }

    pub(crate) fn predict<const DECODING: bool>(&mut self, _: u32, _: u32, _: usize, _: impl FnOnce(&mut alloc::vec::Vec<u8>)) -> Prediction {
        match *self {}
    }

    pub(crate) fn update(&mut self, _: &Prediction, _: bool) {
        match *self {}
    }
}
