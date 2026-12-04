//!  Decoding of Radiance HDR Images
//!
//!  A decoder for Radiance HDR images
//!
//!  # Related Links
//!
//!  * <http://radsite.lbl.gov/radiance/refer/filefmts.pdf>
//!  * <http://www.graphics.cornell.edu/~bjw/rgbe/rgbe.c>

mod decoder;
mod encoder;

const RLE_WIDTHS: std::ops::RangeInclusive<usize> = 8..=32_767;

pub use self::decoder::*;
pub use self::encoder::*;
