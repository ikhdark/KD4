//! Encoding and decoding of Netpbm images (PBM, PGM, PPM and PAM).
//!
//! PBM, PGM and PPM support both plain (ASCII) and raw (binary) samples.
//! PAM decoding supports the standard tuple types (`BLACKANDWHITE`, `GRAYSCALE`,
//! `RGB`, `BLACKANDWHITE_ALPHA`, `GRAYSCALE_ALPHA`, and `RGB_ALPHA`) and infers
//! a grayscale or RGB layout, with optional alpha, when `TUPLTYPE` is omitted
//! and the depth is 1–4. The decoder rejects custom tuple types.
use self::autobreak::AutoBreak;
pub use self::decoder::PnmDecoder;
pub use self::encoder::PnmEncoder;
use self::header::HeaderRecord;
pub use self::header::{
    ArbitraryHeader, ArbitraryTuplType, BitmapHeader, GraymapHeader, PixmapHeader,
};
pub use self::header::{PnmHeader, PnmSubtype, SampleEncoding};

mod autobreak;
mod decoder;
mod encoder;
mod header;
