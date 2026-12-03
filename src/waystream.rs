//! Lossless desktop streaming; pixels do not depend on the viewer transport.
mod codec;
pub use codec::{Damage, Raster, encode};

pub(crate) mod stream;
