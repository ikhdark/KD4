use crate::utils::vec_try_with_capacity;
use std::cmp::{self, Ordering};
use std::io::{self, BufRead, Seek, SeekFrom};
use std::iter::repeat;
use std::slice::ChunksExactMut;
use std::{error, fmt};

use byteorder_lite::{LittleEndian, ReadBytesExt};

use crate::color::ColorType;
use crate::error::{
    DecodingError, ImageError, ImageResult, ParameterError, ParameterErrorKind, UnsupportedError,
    UnsupportedErrorKind,
};
use crate::{ImageDecoder, ImageDecoderRect, ImageFormat};

const BITMAPCOREHEADER_SIZE: u32 = 12;
const BITMAPINFOHEADER_SIZE: u32 = 40;
const BITMAPV2HEADER_SIZE: u32 = 52;
const BITMAPV3HEADER_SIZE: u32 = 56;
const BITMAPV4HEADER_SIZE: u32 = 108;
const BITMAPV5HEADER_SIZE: u32 = 124;

static LOOKUP_TABLE_3_BIT_TO_8_BIT: [u8; 8] = [0, 36, 73, 109, 146, 182, 219, 255];
static LOOKUP_TABLE_4_BIT_TO_8_BIT: [u8; 16] = [
    0, 17, 34, 51, 68, 85, 102, 119, 136, 153, 170, 187, 204, 221, 238, 255,
];
static LOOKUP_TABLE_5_BIT_TO_8_BIT: [u8; 32] = [
    0, 8, 16, 25, 33, 41, 49, 58, 66, 74, 82, 90, 99, 107, 115, 123, 132, 140, 148, 156, 165, 173,
    181, 189, 197, 206, 214, 222, 230, 239, 247, 255,
];
static LOOKUP_TABLE_6_BIT_TO_8_BIT: [u8; 64] = [
    0, 4, 8, 12, 16, 20, 24, 28, 32, 36, 40, 45, 49, 53, 57, 61, 65, 69, 73, 77, 81, 85, 89, 93,
    97, 101, 105, 109, 113, 117, 121, 125, 130, 134, 138, 142, 146, 150, 154, 158, 162, 166, 170,
    174, 178, 182, 186, 190, 194, 198, 202, 206, 210, 215, 219, 223, 227, 231, 235, 239, 243, 247,
    251, 255,
];

static R5_G5_B5_COLOR_MASK: Bitfields = Bitfields {
    r: Bitfield { len: 5, shift: 10 },
    g: Bitfield { len: 5, shift: 5 },
    b: Bitfield { len: 5, shift: 0 },
    a: Bitfield { len: 0, shift: 0 },
};
const R8_G8_B8_COLOR_MASK: Bitfields = Bitfields {
    r: Bitfield { len: 8, shift: 24 },
    g: Bitfield { len: 8, shift: 16 },
    b: Bitfield { len: 8, shift: 8 },
    a: Bitfield { len: 0, shift: 0 },
};
const R8_G8_B8_A8_COLOR_MASK: Bitfields = Bitfields {
    r: Bitfield { len: 8, shift: 16 },
    g: Bitfield { len: 8, shift: 8 },
    b: Bitfield { len: 8, shift: 0 },
    a: Bitfield { len: 8, shift: 24 },
};

const RLE_ESCAPE: u8 = 0;
const RLE_ESCAPE_EOL: u8 = 0;
const RLE_ESCAPE_EOF: u8 = 1;
const RLE_ESCAPE_DELTA: u8 = 2;

/// The maximum width/height the decoder will process.
const MAX_WIDTH_HEIGHT: i32 = 0xFFFF;

#[derive(PartialEq, Copy, Clone)]
enum ImageType {
    Palette,
    RGB16,
    RGB24,
    RGB32,
    RGBA32,
    RLE8,
    RLE4,
    Bitfields16,
    Bitfields32,
}

#[derive(PartialEq)]
enum BMPHeaderType {
    Core,
    Info,
    V2,
    V3,
    V4,
    V5,
}

#[derive(PartialEq)]
enum FormatFullBytes {
    RGB24,
    RGB32,
    RGBA32,
    Format888,
}

/// All errors that can occur when attempting to parse a BMP
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
enum DecoderError {
    // Failed to decompress RLE data.
    CorruptRleData,

    /// The bitfield mask interleaves set and unset bits
    BitfieldMaskNonContiguous,
    /// Bitfield mask invalid (e.g. too long for specified type)
    BitfieldMaskInvalid,
    /// Bitfield (of the specified width – 16- or 32-bit) mask not present
    BitfieldMaskMissing(u32),
    /// Bitfield (of the specified width – 16- or 32-bit) masks not present
    BitfieldMasksMissing(u32),

    /// BMP's "BM" signature wrong or missing
    BmpSignatureInvalid,
    /// More than the exactly one allowed plane specified by the format
    MoreThanOnePlane,
    /// Invalid amount of bits per channel for the specified image type
    InvalidChannelWidth(ChannelWidthError, u16),

    /// The width is negative
    NegativeWidth(i32),
    /// One of the dimensions is larger than a soft limit
    ImageTooLarge(i32, i32),
    /// The height is `i32::min_value()`
    ///
    /// General negative heights specify top-down DIBs
    InvalidHeight,

    /// Specified image type is invalid for top-down BMPs (i.e. is compressed)
    ImageTypeInvalidForTopDown(u32),
    /// Image type not currently recognized by the decoder
    ImageTypeUnknown(u32),

    /// Bitmap header smaller than the core header
    HeaderTooSmall(u32),
    /// A metadata or pixel array offset cannot be represented.
    OffsetOverflow,

    /// The palette is bigger than allowed by the bit count of the BMP
    PaletteSizeExceeded {
        colors_used: u32,
        bit_count: u16,
    },
}

impl fmt::Display for DecoderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecoderError::CorruptRleData => f.write_str("Corrupt RLE data"),
            DecoderError::BitfieldMaskNonContiguous => f.write_str("Non-contiguous bitfield mask"),
            DecoderError::BitfieldMaskInvalid => f.write_str("Invalid bitfield mask"),
            DecoderError::BitfieldMaskMissing(bb) => {
                f.write_fmt(format_args!("Missing {bb}-bit bitfield mask"))
            }
            DecoderError::BitfieldMasksMissing(bb) => {
                f.write_fmt(format_args!("Missing {bb}-bit bitfield masks"))
            }
            DecoderError::BmpSignatureInvalid => f.write_str("BMP signature not found"),
            DecoderError::MoreThanOnePlane => f.write_str("More than one plane"),
            DecoderError::InvalidChannelWidth(tp, n) => {
                f.write_fmt(format_args!("Invalid channel bit count for {tp}: {n}"))
            }
            DecoderError::NegativeWidth(w) => f.write_fmt(format_args!("Negative width ({w})")),
            DecoderError::ImageTooLarge(w, h) => f.write_fmt(format_args!(
                "Image too large (one of ({w}, {h}) > soft limit of {MAX_WIDTH_HEIGHT})"
            )),
            DecoderError::InvalidHeight => f.write_str("Invalid height"),
            DecoderError::ImageTypeInvalidForTopDown(tp) => f.write_fmt(format_args!(
                "Invalid image type {tp} for top-down image."
            )),
            DecoderError::ImageTypeUnknown(tp) => {
                f.write_fmt(format_args!("Unknown image compression type {tp}"))
            }
            DecoderError::HeaderTooSmall(s) => {
                f.write_fmt(format_args!("Bitmap header too small ({s} bytes)"))
            }
            DecoderError::OffsetOverflow => f.write_str("BMP data offset overflow"),
            DecoderError::PaletteSizeExceeded {
                colors_used,
                bit_count,
            } => f.write_fmt(format_args!(
                "Palette size {colors_used} exceeds maximum size for BMP with bit count of {bit_count}"
            )),
        }
    }
}

impl From<DecoderError> for ImageError {
    fn from(e: DecoderError) -> ImageError {
        ImageError::Decoding(DecodingError::new(ImageFormat::Bmp.into(), e))
    }
}

impl error::Error for DecoderError {}

/// Distinct image types whose saved channel width can be invalid
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
enum ChannelWidthError {
    /// RGB
    Rgb,
    /// 8-bit run length encoding
    Rle8,
    /// 4-bit run length encoding
    Rle4,
    /// Bitfields (16- or 32-bit)
    Bitfields,
}

impl fmt::Display for ChannelWidthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ChannelWidthError::Rgb => "RGB",
            ChannelWidthError::Rle8 => "RLE8",
            ChannelWidthError::Rle4 => "RLE4",
            ChannelWidthError::Bitfields => "bitfields",
        })
    }
}

/// Convenience function to check if the combination of width, length and number of
/// channels would result in a buffer that would overflow.
fn check_for_overflow(width: i32, length: i32, channels: usize) -> ImageResult<()> {
    num_bytes(width, length, channels)
        .map(|_| ())
        .ok_or_else(|| {
            ImageError::Unsupported(UnsupportedError::from_format_and_kind(
                ImageFormat::Bmp.into(),
                UnsupportedErrorKind::GenericFeature(format!(
                    "Image dimensions ({width}x{length} w/{channels} channels) are too large"
                )),
            ))
        })
}

/// Calculate how many many bytes a buffer holding a decoded image with these properties would
/// require. Returns `None` if the buffer size would overflow or if one of the sizes are negative.
fn num_bytes(width: i32, length: i32, channels: usize) -> Option<usize> {
    if width <= 0 || length <= 0 {
        None
    } else {
        match channels.checked_mul(width as usize) {
            Some(n) => n.checked_mul(length as usize),
            None => None,
        }
    }
}

#[derive(Clone, Copy)]
struct RasterRegion {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    row_pitch: usize,
}

// RLE uses bottom-up coordinates and may skip rows with delta packets. Keep just one
// scratch row for preceding rows and partial-width reads; full-image output needs none.
struct RleRows<'a> {
    buffer: &'a mut [u8],
    scratch: Vec<u8>,
    source_height: usize,
    region: RasterRegion,
    region_start: usize,
    region_end: usize,
    channels: usize,
    next_file_row: usize,
    crop_pending: bool,
}

impl<'a> RleRows<'a> {
    fn new(
        buffer: &'a mut [u8],
        source_width: usize,
        source_height: usize,
        channels: usize,
        region: RasterRegion,
    ) -> ImageResult<Self> {
        let region_start = source_height - (region.y + region.height);
        let mut scratch = Vec::new();
        if region_start != 0 || region.width != source_width {
            let row_len = source_width * channels;
            scratch = vec_try_with_capacity(row_len)?;
            scratch.resize(row_len, 0);
        }
        Ok(Self {
            buffer,
            scratch,
            source_height,
            region,
            region_start,
            region_end: source_height - region.y,
            channels,
            next_file_row: 0,
            crop_pending: false,
        })
    }

    fn next(&mut self) -> Option<&mut [u8]> {
        let row_len = self.region.width * self.channels;
        if self.crop_pending {
            let start = (self.region_end - self.next_file_row) * self.region.row_pitch;
            self.buffer[start..][..row_len]
                .copy_from_slice(&self.scratch[self.region.x * self.channels..][..row_len]);
            self.crop_pending = false;
        }

        let file_row = self.next_file_row;
        if file_row >= self.region_end {
            return None;
        }
        self.next_file_row += 1;

        if file_row < self.region_start || row_len < self.scratch.len() {
            // Cropped RGBA rows previously came from a zero-initialized temporary buffer.
            if self.channels == 4 {
                self.scratch.fill(0);
            }
            self.crop_pending = file_row >= self.region_start;
            return Some(&mut self.scratch);
        }

        let start = (self.region_end - 1 - file_row) * self.region.row_pitch;
        Some(&mut self.buffer[start..][..row_len])
    }

    fn zero_remaining(&mut self) {
        while let Some(row) = self.next() {
            row.fill(0);
        }
    }
}

// Decode complete encoded rows in file order. Partial-width regions reuse a single decoded row.
fn with_rows<F>(
    buffer: &mut [u8],
    source_width: usize,
    channels: usize,
    top_down: bool,
    region: RasterRegion,
    mut func: F,
) -> ImageResult<()>
where
    F: FnMut(&mut [u8]) -> io::Result<()>,
{
    let row_len = region.width * channels;
    let mut scratch = Vec::new();
    if region.width != source_width {
        let source_row_len = source_width * channels;
        scratch = vec_try_with_capacity(source_row_len)?;
        scratch.resize(source_row_len, 0);
    }

    for file_row in 0..region.height {
        let output_row = if top_down {
            file_row
        } else {
            region.height - 1 - file_row
        };
        let start = output_row * region.row_pitch;
        let row = &mut buffer[start..][..row_len];
        if scratch.is_empty() {
            func(row)?;
        } else {
            func(&mut scratch)?;
            row.copy_from_slice(&scratch[region.x * channels..][..row_len]);
        }
    }
    Ok(())
}

#[inline]
fn set_palette_pixel(pixel: &mut [u8], palette: &[[u8; 3]], index: u8) {
    if pixel.len() == 1 {
        pixel[0] = index;
    } else {
        pixel[..3].copy_from_slice(&palette[usize::from(index)]);
    }
}

fn set_8bit_pixel_run<'a, T: Iterator<Item = &'a u8>>(
    pixel_iter: &mut ChunksExactMut<u8>,
    palette: &[[u8; 3]],
    indices: T,
    n_pixels: usize,
) -> bool {
    for idx in indices.take(n_pixels) {
        if let Some(pixel) = pixel_iter.next() {
            set_palette_pixel(pixel, palette, *idx);
        } else {
            return false;
        }
    }
    true
}

fn set_4bit_pixel_run<'a, T: Iterator<Item = &'a u8>>(
    pixel_iter: &mut ChunksExactMut<u8>,
    palette: &[[u8; 3]],
    indices: T,
    mut n_pixels: usize,
) -> bool {
    for idx in indices {
        macro_rules! set_pixel {
            ($i:expr) => {
                if n_pixels == 0 {
                    break;
                }
                if let Some(pixel) = pixel_iter.next() {
                    set_palette_pixel(pixel, palette, $i);
                } else {
                    return false;
                }
                n_pixels -= 1;
            };
        }
        set_pixel!(idx >> 4);
        set_pixel!(idx & 0xf);
    }
    true
}

#[rustfmt::skip]
fn set_2bit_pixel_run<'a, T: Iterator<Item = &'a u8>>(
    pixel_iter: &mut ChunksExactMut<u8>,
    palette: &[[u8; 3]],
    indices: T,
    mut n_pixels: usize,
) -> bool {
    for idx in indices {
        macro_rules! set_pixel {
            ($i:expr) => {
                if n_pixels == 0 {
                    break;
                }
                if let Some(pixel) = pixel_iter.next() {
                    set_palette_pixel(pixel, palette, $i);
                } else {
                    return false;
                }
                n_pixels -= 1;
            };
        }
        set_pixel!((idx >> 6) & 0x3u8);
        set_pixel!((idx >> 4) & 0x3u8);
        set_pixel!((idx >> 2) & 0x3u8);
        set_pixel!( idx       & 0x3u8);
    }
    true
}

fn set_1bit_pixel_run<'a, T: Iterator<Item = &'a u8>>(
    pixel_iter: &mut ChunksExactMut<u8>,
    palette: &[[u8; 3]],
    indices: T,
) {
    for idx in indices {
        let mut bit = 0x80;
        loop {
            if let Some(pixel) = pixel_iter.next() {
                set_palette_pixel(pixel, palette, u8::from((idx & bit) != 0));
            } else {
                return;
            }

            bit >>= 1;
            if bit == 0 {
                break;
            }
        }
    }
}

#[derive(PartialEq, Eq)]
struct Bitfield {
    shift: u32,
    len: u32,
}

impl Bitfield {
    fn from_mask(mask: u32, max_len: u32) -> ImageResult<Bitfield> {
        if mask == 0 {
            return Ok(Bitfield { shift: 0, len: 0 });
        }
        let mut shift = mask.trailing_zeros();
        let mut len = (!(mask >> shift)).trailing_zeros();
        if len != mask.count_ones() {
            return Err(DecoderError::BitfieldMaskNonContiguous.into());
        }
        if len + shift > max_len {
            return Err(DecoderError::BitfieldMaskInvalid.into());
        }
        if len > 8 {
            shift += len - 8;
            len = 8;
        }
        Ok(Bitfield { shift, len })
    }

    fn read(&self, data: u32) -> u8 {
        let data = data >> self.shift;
        match self.len {
            1 => ((data & 0b1) * 0xff) as u8,
            2 => ((data & 0b11) * 0x55) as u8,
            3 => LOOKUP_TABLE_3_BIT_TO_8_BIT[(data & 0b00_0111) as usize],
            4 => LOOKUP_TABLE_4_BIT_TO_8_BIT[(data & 0b00_1111) as usize],
            5 => LOOKUP_TABLE_5_BIT_TO_8_BIT[(data & 0b01_1111) as usize],
            6 => LOOKUP_TABLE_6_BIT_TO_8_BIT[(data & 0b11_1111) as usize],
            7 => (((data & 0x7f) << 1) | ((data & 0x7f) >> 6)) as u8,
            8 => (data & 0xff) as u8,
            _ => panic!(),
        }
    }
}

#[derive(PartialEq, Eq)]
struct Bitfields {
    r: Bitfield,
    g: Bitfield,
    b: Bitfield,
    a: Bitfield,
}

impl Bitfields {
    fn from_mask(
        r_mask: u32,
        g_mask: u32,
        b_mask: u32,
        a_mask: u32,
        max_len: u32,
    ) -> ImageResult<Bitfields> {
        let bitfields = Bitfields {
            r: Bitfield::from_mask(r_mask, max_len)?,
            g: Bitfield::from_mask(g_mask, max_len)?,
            b: Bitfield::from_mask(b_mask, max_len)?,
            a: Bitfield::from_mask(a_mask, max_len)?,
        };
        if bitfields.r.len == 0 || bitfields.g.len == 0 || bitfields.b.len == 0 {
            return Err(DecoderError::BitfieldMaskMissing(max_len).into());
        }
        Ok(bitfields)
    }
}

/// A bmp decoder
pub struct BmpDecoder<R> {
    reader: R,

    bmp_header_type: BMPHeaderType,
    indexed_color: bool,

    width: i32,
    height: i32,
    data_offset: u64,
    top_down: bool,
    no_file_header: bool,
    add_alpha_channel: bool,
    has_loaded_metadata: bool,
    image_type: ImageType,

    bit_count: u16,
    colors_used: u32,
    palette: Option<Vec<[u8; 3]>>,
    bitfields: Option<Bitfields>,
}

enum RLEInsn {
    EndOfFile,
    EndOfRow,
    Delta(u8, u8),
    Absolute(u8, usize),
    PixelRun(u8, u8),
}

impl<R: BufRead + Seek> BmpDecoder<R> {
    fn new_decoder(reader: R) -> BmpDecoder<R> {
        BmpDecoder {
            reader,

            bmp_header_type: BMPHeaderType::Info,
            indexed_color: false,

            width: 0,
            height: 0,
            data_offset: 0,
            top_down: false,
            no_file_header: false,
            add_alpha_channel: false,
            has_loaded_metadata: false,
            image_type: ImageType::Palette,

            bit_count: 0,
            colors_used: 0,
            palette: None,
            bitfields: None,
        }
    }

    /// Create a new decoder that decodes from the stream ```r```
    pub fn new(reader: R) -> ImageResult<BmpDecoder<R>> {
        let mut decoder = Self::new_decoder(reader);
        decoder.read_metadata()?;
        Ok(decoder)
    }

    /// Create a new decoder that decodes from the stream ```r``` without first
    /// reading a BITMAPFILEHEADER. This is useful for decoding the `CF_DIB` format
    /// directly from the Windows clipboard.
    pub fn new_without_file_header(reader: R) -> ImageResult<BmpDecoder<R>> {
        let mut decoder = Self::new_decoder(reader);
        decoder.no_file_header = true;
        decoder.read_metadata()?;
        Ok(decoder)
    }

    #[cfg(feature = "ico")]
    pub(crate) fn new_with_ico_format(reader: R) -> ImageResult<BmpDecoder<R>> {
        let mut decoder = Self::new_decoder(reader);
        decoder.read_metadata_in_ico_format()?;
        Ok(decoder)
    }

    /// Output one byte per pixel with the original palette index instead of applying
    /// the palette. Ignored for BMPs that do not use palette indices.
    pub fn set_indexed_color(&mut self, indexed_color: bool) {
        self.indexed_color = indexed_color
            && matches!(
                self.image_type,
                ImageType::Palette | ImageType::RLE4 | ImageType::RLE8
            );
    }

    #[cfg(feature = "ico")]
    pub(crate) fn ico_is_top_down(&self) -> bool {
        self.top_down
    }

    #[cfg(feature = "ico")]
    pub(crate) fn ico_has_implicit_alpha(&self) -> bool {
        self.image_type == ImageType::RGBA32
    }

    #[cfg(feature = "ico")]
    pub(crate) fn ico_has_explicit_32_bit_alpha(&self) -> bool {
        self.image_type == ImageType::Bitfields32
            && self.bitfields.as_ref().is_some_and(|fields| fields.a.len != 0)
    }

    #[cfg(feature = "ico")]
    pub(crate) fn reader(&mut self) -> &mut R {
        &mut self.reader
    }

    fn read_file_header(&mut self) -> ImageResult<()> {
        if self.no_file_header {
            return Ok(());
        }
        let mut signature = [0; 2];
        self.reader.read_exact(&mut signature)?;

        if signature != b"BM"[..] {
            return Err(DecoderError::BmpSignatureInvalid.into());
        }

        // The next 8 bytes represent file size, followed the 4 reserved bytes
        // We're not interesting these values
        self.reader.read_u32::<LittleEndian>()?;
        self.reader.read_u32::<LittleEndian>()?;

        self.data_offset = u64::from(self.reader.read_u32::<LittleEndian>()?);

        Ok(())
    }

    /// Read BITMAPCOREHEADER <https://msdn.microsoft.com/en-us/library/vs/alm/dd183372(v=vs.85).aspx>
    ///
    /// returns Err if any of the values are invalid.
    fn read_bitmap_core_header(&mut self) -> ImageResult<()> {
        // As height/width values in BMP files with core headers are only 16 bits long,
        // they won't be larger than `MAX_WIDTH_HEIGHT`.
        self.width = i32::from(self.reader.read_u16::<LittleEndian>()?);
        self.height = i32::from(self.reader.read_u16::<LittleEndian>()?);

        check_for_overflow(self.width, self.height, self.num_channels())?;

        // Number of planes (format specifies that this should be 1).
        if self.reader.read_u16::<LittleEndian>()? != 1 {
            return Err(DecoderError::MoreThanOnePlane.into());
        }

        self.bit_count = self.reader.read_u16::<LittleEndian>()?;
        self.image_type = match self.bit_count {
            1 | 4 | 8 => ImageType::Palette,
            24 => ImageType::RGB24,
            _ => {
                return Err(DecoderError::InvalidChannelWidth(
                    ChannelWidthError::Rgb,
                    self.bit_count,
                )
                .into())
            }
        };

        Ok(())
    }

    /// Read BITMAPINFOHEADER <https://msdn.microsoft.com/en-us/library/vs/alm/dd183376(v=vs.85).aspx>
    /// or BITMAPV{2|3|4|5}HEADER.
    ///
    /// returns Err if any of the values are invalid.
    fn read_bitmap_info_header(&mut self) -> ImageResult<()> {
        self.width = self.reader.read_i32::<LittleEndian>()?;
        self.height = self.reader.read_i32::<LittleEndian>()?;

        // Width can not be negative
        if self.width < 0 {
            return Err(DecoderError::NegativeWidth(self.width).into());
        }

        if self.height == i32::MIN {
            return Err(DecoderError::InvalidHeight.into());
        }

        // A negative height indicates a top-down DIB.
        if self.height < 0 {
            self.height = -self.height;
            self.top_down = true;
        }

        // Apply the same size limit in both orientations.
        if self.width > MAX_WIDTH_HEIGHT || self.height > MAX_WIDTH_HEIGHT {
            return Err(DecoderError::ImageTooLarge(self.width, self.height).into());
        }

        check_for_overflow(self.width, self.height, self.num_channels())?;

        // Number of planes (format specifies that this should be 1).
        if self.reader.read_u16::<LittleEndian>()? != 1 {
            return Err(DecoderError::MoreThanOnePlane.into());
        }

        self.bit_count = self.reader.read_u16::<LittleEndian>()?;
        let image_type_u32 = self.reader.read_u32::<LittleEndian>()?;

        // Top-down dibs can not be compressed.
        if self.top_down && image_type_u32 != 0 && image_type_u32 != 3 {
            return Err(DecoderError::ImageTypeInvalidForTopDown(image_type_u32).into());
        }
        self.image_type = match image_type_u32 {
            0 => match self.bit_count {
                1 | 2 | 4 | 8 => ImageType::Palette,
                16 => ImageType::RGB16,
                24 => ImageType::RGB24,
                32 if self.add_alpha_channel => ImageType::RGBA32,
                32 => ImageType::RGB32,
                _ => {
                    return Err(DecoderError::InvalidChannelWidth(
                        ChannelWidthError::Rgb,
                        self.bit_count,
                    )
                    .into())
                }
            },
            1 => match self.bit_count {
                8 => ImageType::RLE8,
                _ => {
                    return Err(DecoderError::InvalidChannelWidth(
                        ChannelWidthError::Rle8,
                        self.bit_count,
                    )
                    .into())
                }
            },
            2 => match self.bit_count {
                4 => ImageType::RLE4,
                _ => {
                    return Err(DecoderError::InvalidChannelWidth(
                        ChannelWidthError::Rle4,
                        self.bit_count,
                    )
                    .into())
                }
            },
            3 => match self.bit_count {
                16 => ImageType::Bitfields16,
                32 => ImageType::Bitfields32,
                _ => {
                    return Err(DecoderError::InvalidChannelWidth(
                        ChannelWidthError::Bitfields,
                        self.bit_count,
                    )
                    .into())
                }
            },
            4 => {
                // JPEG compression is not implemented yet.
                return Err(ImageError::Unsupported(
                    UnsupportedError::from_format_and_kind(
                        ImageFormat::Bmp.into(),
                        UnsupportedErrorKind::GenericFeature("JPEG compression".to_owned()),
                    ),
                ));
            }
            5 => {
                // PNG compression is not implemented yet.
                return Err(ImageError::Unsupported(
                    UnsupportedError::from_format_and_kind(
                        ImageFormat::Bmp.into(),
                        UnsupportedErrorKind::GenericFeature("PNG compression".to_owned()),
                    ),
                ));
            }
            11..=13 => {
                // CMYK types are not implemented yet.
                return Err(ImageError::Unsupported(
                    UnsupportedError::from_format_and_kind(
                        ImageFormat::Bmp.into(),
                        UnsupportedErrorKind::GenericFeature("CMYK format".to_owned()),
                    ),
                ));
            }
            _ => {
                // Unknown compression type.
                return Err(DecoderError::ImageTypeUnknown(image_type_u32).into());
            }
        };

        // The next 12 bytes represent data array size in bytes,
        // followed the horizontal and vertical printing resolutions
        // We will calculate the pixel array size using width & height of image
        // We're not interesting the horz or vert printing resolutions
        self.reader.read_u32::<LittleEndian>()?;
        self.reader.read_u32::<LittleEndian>()?;
        self.reader.read_u32::<LittleEndian>()?;

        self.colors_used = self.reader.read_u32::<LittleEndian>()?;

        // The next 4 bytes represent number of "important" colors
        // We're not interested in this value, so we'll skip it
        self.reader.read_u32::<LittleEndian>()?;

        Ok(())
    }

    fn read_bitmasks(&mut self) -> ImageResult<()> {
        let r_mask = self.reader.read_u32::<LittleEndian>()?;
        let g_mask = self.reader.read_u32::<LittleEndian>()?;
        let b_mask = self.reader.read_u32::<LittleEndian>()?;

        let a_mask = match self.bmp_header_type {
            BMPHeaderType::V3 | BMPHeaderType::V4 | BMPHeaderType::V5 => {
                self.reader.read_u32::<LittleEndian>()?
            }
            _ => 0,
        };

        self.bitfields = match self.image_type {
            ImageType::Bitfields16 => {
                Some(Bitfields::from_mask(r_mask, g_mask, b_mask, a_mask, 16)?)
            }
            ImageType::Bitfields32 => {
                Some(Bitfields::from_mask(r_mask, g_mask, b_mask, a_mask, 32)?)
            }
            _ => None,
        };

        if self.bitfields.is_some() && a_mask != 0 {
            self.add_alpha_channel = true;
        }

        Ok(())
    }

    fn read_metadata(&mut self) -> ImageResult<()> {
        if !self.has_loaded_metadata {
            self.read_file_header()?;
            let bmp_header_offset = self.reader.stream_position()?;
            let bmp_header_size = self.reader.read_u32::<LittleEndian>()?;
            let bmp_header_end = bmp_header_offset
                .checked_add(u64::from(bmp_header_size))
                .ok_or(DecoderError::OffsetOverflow)?;

            self.bmp_header_type = match bmp_header_size {
                BITMAPCOREHEADER_SIZE => BMPHeaderType::Core,
                BITMAPINFOHEADER_SIZE => BMPHeaderType::Info,
                BITMAPV2HEADER_SIZE => BMPHeaderType::V2,
                BITMAPV3HEADER_SIZE => BMPHeaderType::V3,
                BITMAPV4HEADER_SIZE => BMPHeaderType::V4,
                BITMAPV5HEADER_SIZE => BMPHeaderType::V5,
                _ if bmp_header_size < BITMAPCOREHEADER_SIZE => {
                    // Size of any valid header types won't be smaller than core header type.
                    return Err(DecoderError::HeaderTooSmall(bmp_header_size).into());
                }
                _ => {
                    return Err(ImageError::Unsupported(
                        UnsupportedError::from_format_and_kind(
                            ImageFormat::Bmp.into(),
                            UnsupportedErrorKind::GenericFeature(format!(
                                "Unknown bitmap header type (size={bmp_header_size})"
                            )),
                        ),
                    ))
                }
            };

            match self.bmp_header_type {
                BMPHeaderType::Core => {
                    self.read_bitmap_core_header()?;
                }
                BMPHeaderType::Info
                | BMPHeaderType::V2
                | BMPHeaderType::V3
                | BMPHeaderType::V4
                | BMPHeaderType::V5 => {
                    self.read_bitmap_info_header()?;
                }
            }

            let mut metadata_end = bmp_header_end;
            if matches!(
                self.image_type,
                ImageType::Bitfields16 | ImageType::Bitfields32
            ) {
                self.read_bitmasks()?;
                // Only BITMAPINFOHEADER stores the masks after the declared header.
                if self.bmp_header_type == BMPHeaderType::Info {
                    metadata_end = metadata_end
                        .checked_add(12)
                        .ok_or(DecoderError::OffsetOverflow)?;
                }
            }

            self.reader.seek(SeekFrom::Start(metadata_end))?;

            let indexed_image = matches!(
                self.image_type,
                ImageType::Palette | ImageType::RLE4 | ImageType::RLE8
            );
            if indexed_image {
                self.read_palette()?;
            }

            if self.no_file_header {
                // Packed true-color DIBs can still include an optimization color table.
                // For an ordinary BMP the explicit file offset remains authoritative.
                self.data_offset = if indexed_image {
                    self.reader.stream_position()?
                } else {
                    metadata_end
                        .checked_add(u64::from(self.colors_used) * 4)
                        .ok_or(DecoderError::OffsetOverflow)?
                };
            }

            self.has_loaded_metadata = true;
        }
        Ok(())
    }

    #[cfg(feature = "ico")]
    #[doc(hidden)]
    pub fn read_metadata_in_ico_format(&mut self) -> ImageResult<()> {
        self.no_file_header = true;
        self.add_alpha_channel = true;
        self.read_metadata()?;

        // The height field in an ICO file is doubled to account for the AND mask
        // (whether or not an AND mask is actually present).
        self.height /= 2;
        check_for_overflow(self.width, self.height, self.num_channels())
    }

    fn get_palette_size(&mut self) -> ImageResult<usize> {
        match self.colors_used {
            0 => Ok(1 << self.bit_count),
            _ => {
                if self.colors_used > 1 << self.bit_count {
                    return Err(DecoderError::PaletteSizeExceeded {
                        colors_used: self.colors_used,
                        bit_count: self.bit_count,
                    }
                    .into());
                }
                Ok(self.colors_used as usize)
            }
        }
    }

    fn bytes_per_color(&self) -> usize {
        match self.bmp_header_type {
            BMPHeaderType::Core => 3,
            _ => 4,
        }
    }

    fn read_palette(&mut self) -> ImageResult<()> {
        const MAX_PALETTE_SIZE: usize = 256; // Palette indices are u8.

        let bytes_per_color = self.bytes_per_color();
        let palette_size = self.get_palette_size()?;
        let max_length = MAX_PALETTE_SIZE * bytes_per_color;

        let length = palette_size * bytes_per_color;
        let mut buf = vec_try_with_capacity(max_length)?;

        // Resize and read the palette entries to the buffer.
        // We limit the buffer to at most 256 colours to avoid any oom issues as
        // 8-bit images can't reference more than 256 indexes anyhow.
        buf.resize(cmp::min(length, max_length), 0);
        self.reader.by_ref().read_exact(&mut buf)?;

        // Allocate 256 entries even if palette_size is smaller, to prevent corrupt files from
        // causing an out-of-bounds array access.
        match length.cmp(&max_length) {
            Ordering::Greater => {
                self.reader
                    .seek(SeekFrom::Current((length - max_length) as i64))?;
            }
            Ordering::Less => buf.resize(max_length, 0),
            Ordering::Equal => (),
        }

        let p: Vec<[u8; 3]> = (0..MAX_PALETTE_SIZE)
            .map(|i| {
                let b = buf[bytes_per_color * i];
                let g = buf[bytes_per_color * i + 1];
                let r = buf[bytes_per_color * i + 2];
                [r, g, b]
            })
            .collect();

        self.palette = Some(p);

        Ok(())
    }

    /// Get the palette that is embedded in the BMP image, if any.
    pub fn get_palette(&self) -> Option<&[[u8; 3]]> {
        self.palette.as_ref().map(|vec| &vec[..])
    }

    fn num_channels(&self) -> usize {
        if self.indexed_color {
            1
        } else if self.add_alpha_channel {
            4
        } else {
            3
        }
    }

    fn read_palettized_pixel_data(
        &mut self,
        buf: &mut [u8],
        region: RasterRegion,
    ) -> ImageResult<()> {
        let num_channels = self.num_channels();
        let row_byte_length = ((i32::from(self.bit_count) * self.width + 31) / 32 * 4) as usize;
        let mut indices = vec![0; row_byte_length];
        let palette = self.palette.as_ref().unwrap();
        let bit_count = self.bit_count;
        let reader = &mut self.reader;
        let width = self.width as usize;

        with_rows(
            buf,
            self.width as usize,
            num_channels,
            self.top_down,
            region,
            |row| {
                reader.read_exact(&mut indices)?;
                if num_channels == 4 {
                    row.chunks_exact_mut(4).for_each(|p| p[3] = 0xff);
                }
                if num_channels == 1 && bit_count == 8 {
                    row.copy_from_slice(&indices[..width]);
                } else {
                    let mut pixel_iter = row.chunks_exact_mut(num_channels);
                    match bit_count {
                        1 => {
                            set_1bit_pixel_run(&mut pixel_iter, palette, indices.iter());
                        }
                        2 => {
                            set_2bit_pixel_run(&mut pixel_iter, palette, indices.iter(), width);
                        }
                        4 => {
                            set_4bit_pixel_run(&mut pixel_iter, palette, indices.iter(), width);
                        }
                        8 => {
                            set_8bit_pixel_run(&mut pixel_iter, palette, indices.iter(), width);
                        }
                        _ => unreachable!(),
                    }
                }
                Ok(())
            },
        )?;

        Ok(())
    }

    fn read_16_bit_pixel_data(
        &mut self,
        buf: &mut [u8],
        bitfields: Option<&Bitfields>,
        region: RasterRegion,
    ) -> ImageResult<()> {
        let num_channels = self.num_channels();
        let row_padding_len = self.width as usize % 2 * 2;
        let row_padding = &mut [0; 2][..row_padding_len];
        let bitfields = match bitfields {
            Some(b) => b,
            None => self.bitfields.as_ref().unwrap(),
        };
        let reader = &mut self.reader;

        with_rows(
            buf,
            self.width as usize,
            num_channels,
            self.top_down,
            region,
            |row| {
                for pixel in row.chunks_mut(num_channels) {
                    let data = u32::from(reader.read_u16::<LittleEndian>()?);

                    pixel[0] = bitfields.r.read(data);
                    pixel[1] = bitfields.g.read(data);
                    pixel[2] = bitfields.b.read(data);
                    if num_channels == 4 {
                        if bitfields.a.len != 0 {
                            pixel[3] = bitfields.a.read(data);
                        } else {
                            pixel[3] = 0xFF;
                        }
                    }
                }
                reader.read_exact(row_padding)
            },
        )?;

        Ok(())
    }

    /// Read image data from a reader in 32-bit formats that use bitfields.
    fn read_32_bit_pixel_data(&mut self, buf: &mut [u8], region: RasterRegion) -> ImageResult<()> {
        let num_channels = self.num_channels();

        let bitfields = self.bitfields.as_ref().unwrap();

        let reader = &mut self.reader;
        with_rows(
            buf,
            self.width as usize,
            num_channels,
            self.top_down,
            region,
            |row| {
                for pixel in row.chunks_mut(num_channels) {
                    let data = reader.read_u32::<LittleEndian>()?;

                    pixel[0] = bitfields.r.read(data);
                    pixel[1] = bitfields.g.read(data);
                    pixel[2] = bitfields.b.read(data);
                    if num_channels == 4 {
                        if bitfields.a.len != 0 {
                            pixel[3] = bitfields.a.read(data);
                        } else {
                            pixel[3] = 0xff;
                        }
                    }
                }
                Ok(())
            },
        )?;

        Ok(())
    }

    /// Read image data from a reader where the colours are stored as 8-bit values (24 or 32-bit).
    fn read_full_byte_pixel_data(
        &mut self,
        buf: &mut [u8],
        format: &FormatFullBytes,
        region: RasterRegion,
    ) -> ImageResult<()> {
        let num_channels = self.num_channels();
        let row_padding_len = match *format {
            FormatFullBytes::RGB24 => (4 - (self.width as usize * 3) % 4) % 4,
            _ => 0,
        };
        let row_padding = &mut [0; 4][..row_padding_len];

        let reader = &mut self.reader;

        with_rows(
            buf,
            self.width as usize,
            num_channels,
            self.top_down,
            region,
            |row| {
                for pixel in row.chunks_mut(num_channels) {
                    if *format == FormatFullBytes::Format888 {
                        reader.read_u8()?;
                    }

                    // Read the colour values (b, g, r).
                    // Reading 3 bytes and reversing them is significantly faster than reading one
                    // at a time.
                    reader.read_exact(&mut pixel[0..3])?;
                    pixel[0..3].reverse();

                    if *format == FormatFullBytes::RGB32 {
                        reader.read_u8()?;
                    }

                    // Read the alpha channel if present
                    if *format == FormatFullBytes::RGBA32 {
                        reader.read_exact(&mut pixel[3..4])?;
                    } else if num_channels == 4 {
                        pixel[3] = 0xFF;
                    }
                }
                reader.read_exact(row_padding)
            },
        )?;

        Ok(())
    }

    fn read_rle_data(
        &mut self,
        buf: &mut [u8],
        image_type: ImageType,
        region: RasterRegion,
    ) -> ImageResult<()> {
        // Seek to the start of the actual image data.
        self.reader.seek(SeekFrom::Start(self.data_offset))?;

        let num_channels = self.num_channels();
        let p = self.palette.as_ref().unwrap();
        // RLE8 absolute payloads use at most 255 bytes plus one padding byte.
        let mut absolute_bytes = [0; 256];

        // Handling deltas in the RLE scheme means that we need to manually
        // iterate through rows and pixels.  Even if we didn't have to handle
        // deltas, we have to ensure that a single runlength doesn't straddle
        // two rows.
        let mut row_iter = RleRows::new(
            buf,
            self.width as usize,
            self.height as usize,
            num_channels,
            region,
        )?;

        while let Some(row) = row_iter.next() {
            let mut pixel_iter = row.chunks_exact_mut(num_channels);

            let mut x = 0;
            loop {
                let instruction = {
                    let control_byte = self.reader.read_u8()?;
                    match control_byte {
                        RLE_ESCAPE => {
                            let op = self.reader.read_u8()?;

                            match op {
                                RLE_ESCAPE_EOL => RLEInsn::EndOfRow,
                                RLE_ESCAPE_EOF => RLEInsn::EndOfFile,
                                RLE_ESCAPE_DELTA => {
                                    let xdelta = self.reader.read_u8()?;
                                    let ydelta = self.reader.read_u8()?;
                                    RLEInsn::Delta(xdelta, ydelta)
                                }
                                _ => {
                                    let mut length = op as usize;
                                    if self.image_type == ImageType::RLE4 {
                                        length = length.div_ceil(2);
                                    }
                                    length += length & 1;
                                    self.reader.read_exact(&mut absolute_bytes[..length])?;
                                    RLEInsn::Absolute(op, length)
                                }
                            }
                        }
                        _ => {
                            let palette_index = self.reader.read_u8()?;
                            RLEInsn::PixelRun(control_byte, palette_index)
                        }
                    }
                };

                match instruction {
                    RLEInsn::EndOfFile => {
                        pixel_iter.for_each(|p| p.fill(0));
                        row_iter.zero_remaining();
                        return Ok(());
                    }
                    RLEInsn::EndOfRow => {
                        pixel_iter.for_each(|p| p.fill(0));
                        break;
                    }
                    RLEInsn::Delta(x_delta, y_delta) => {
                        // The msdn site on bitmap compression doesn't specify
                        // what happens to the values skipped when encountering
                        // a delta code, however IE and the windows image
                        // preview seems to replace them with black pixels,
                        // so we stick to that.

                        if y_delta > 0 {
                            // Zero out the remainder of the current row.
                            pixel_iter.for_each(|p| p.fill(0));

                            let target = row_iter.next_file_row - 1 + usize::from(y_delta);
                            if target >= row_iter.source_height
                                || x + usize::from(x_delta) > self.width as usize
                            {
                                return Err(DecoderError::CorruptRleData.into());
                            }
                            if target >= row_iter.region_end {
                                // A valid vertical delta crosses the rest of this region.
                                row_iter.zero_remaining();
                                return Ok(());
                            }

                            // If any full rows are skipped, zero them out.
                            for _ in 1..y_delta {
                                let row = row_iter.next().ok_or(DecoderError::CorruptRleData)?;
                                row.fill(0);
                            }

                            // Set the pixel iterator to the start of the next row.
                            pixel_iter = row_iter
                                .next()
                                .ok_or(DecoderError::CorruptRleData)?
                                .chunks_exact_mut(num_channels);

                            // Zero out the pixels up to the current point in the row.
                            for _ in 0..x {
                                pixel_iter
                                    .next()
                                    .ok_or(DecoderError::CorruptRleData)?
                                    .fill(0);
                            }
                        }

                        for _ in 0..x_delta {
                            let pixel = pixel_iter.next().ok_or(DecoderError::CorruptRleData)?;
                            pixel.fill(0);
                        }
                        x += x_delta as usize;
                    }
                    RLEInsn::Absolute(length, byte_count) => {
                        let indices = &absolute_bytes[..byte_count];
                        // Absolute mode cannot span rows, so if we run
                        // out of pixels to process, we should stop
                        // processing the image.
                        match image_type {
                            ImageType::RLE8 => {
                                if !set_8bit_pixel_run(
                                    &mut pixel_iter,
                                    p,
                                    indices.iter(),
                                    length as usize,
                                ) {
                                    return Err(DecoderError::CorruptRleData.into());
                                }
                            }
                            ImageType::RLE4 => {
                                if !set_4bit_pixel_run(
                                    &mut pixel_iter,
                                    p,
                                    indices.iter(),
                                    length as usize,
                                ) {
                                    return Err(DecoderError::CorruptRleData.into());
                                }
                            }
                            _ => unreachable!(),
                        }
                        x += length as usize;
                    }
                    RLEInsn::PixelRun(n_pixels, palette_index) => {
                        match image_type {
                            ImageType::RLE8 => {
                                // A pixel run isn't allowed to span rows.
                                // imagemagick produces invalid images where n_pixels exceeds row length,
                                // so we clamp n_pixels to the row length to display them properly:
                                // https://github.com/image-rs/image/issues/2321
                                //
                                // This is like set_8bit_pixel_run() but doesn't fail when `n_pixels` is too large
                                let run = (&mut pixel_iter).take(n_pixels as usize);
                                if num_channels == 1 {
                                    run.for_each(|pixel| pixel[0] = palette_index);
                                } else {
                                    let rgb = p[usize::from(palette_index)];
                                    run.for_each(|pixel| pixel[..3].copy_from_slice(&rgb));
                                }
                            }
                            ImageType::RLE4 => {
                                if !set_4bit_pixel_run(
                                    &mut pixel_iter,
                                    p,
                                    repeat(&palette_index),
                                    n_pixels as usize,
                                ) {
                                    return Err(DecoderError::CorruptRleData.into());
                                }
                            }
                            _ => unreachable!(),
                        }
                        x += n_pixels as usize;
                    }
                }
            }
        }

        Ok(())
    }

    fn read_raster_region(&mut self, buf: &mut [u8], region: RasterRegion) -> ImageResult<()> {
        let first_row = if self.top_down {
            region.y
        } else {
            self.height as usize - (region.y + region.height)
        };
        let encoded_stride = (u64::from(self.bit_count) * self.width as u64).div_ceil(32) * 4;
        let start = self
            .data_offset
            .checked_add(first_row as u64 * encoded_stride)
            .ok_or(DecoderError::OffsetOverflow)?;
        self.reader.seek(SeekFrom::Start(start))?;

        match self.image_type {
            ImageType::Palette => self.read_palettized_pixel_data(buf, region),
            ImageType::RGB16 => {
                self.read_16_bit_pixel_data(buf, Some(&R5_G5_B5_COLOR_MASK), region)
            }
            ImageType::RGB24 => {
                self.read_full_byte_pixel_data(buf, &FormatFullBytes::RGB24, region)
            }
            ImageType::RGB32 => {
                self.read_full_byte_pixel_data(buf, &FormatFullBytes::RGB32, region)
            }
            ImageType::RGBA32 => {
                self.read_full_byte_pixel_data(buf, &FormatFullBytes::RGBA32, region)
            }
            ImageType::Bitfields16 => match self.bitfields {
                Some(_) => self.read_16_bit_pixel_data(buf, None, region),
                None => Err(DecoderError::BitfieldMasksMissing(16).into()),
            },
            ImageType::Bitfields32 => match self.bitfields {
                Some(R8_G8_B8_COLOR_MASK) => {
                    self.read_full_byte_pixel_data(buf, &FormatFullBytes::Format888, region)
                }
                Some(R8_G8_B8_A8_COLOR_MASK) => {
                    self.read_full_byte_pixel_data(buf, &FormatFullBytes::RGBA32, region)
                }
                Some(_) => self.read_32_bit_pixel_data(buf, region),
                None => Err(DecoderError::BitfieldMasksMissing(32).into()),
            },
            ImageType::RLE4 | ImageType::RLE8 => {
                unreachable!("compressed BMPs have no fixed stride")
            }
        }
    }

    /// Read the actual data of the image, leaving the reader after the decoded raster.
    pub(crate) fn read_image_data(&mut self, buf: &mut [u8]) -> ImageResult<()> {
        self.read_region(
            buf,
            RasterRegion {
                x: 0,
                y: 0,
                width: self.width as usize,
                height: self.height as usize,
                row_pitch: self.width as usize * self.num_channels(),
            },
        )
    }

    fn read_region(&mut self, buf: &mut [u8], region: RasterRegion) -> ImageResult<()> {
        match self.image_type {
            ImageType::RLE4 | ImageType::RLE8 => self.read_rle_data(buf, self.image_type, region),
            _ => self.read_raster_region(buf, region),
        }
    }
}

impl<R: BufRead + Seek> ImageDecoder for BmpDecoder<R> {
    fn dimensions(&self) -> (u32, u32) {
        (self.width as u32, self.height as u32)
    }

    fn color_type(&self) -> ColorType {
        if self.indexed_color {
            ColorType::L8
        } else if self.add_alpha_channel {
            ColorType::Rgba8
        } else {
            ColorType::Rgb8
        }
    }

    fn read_image(mut self, buf: &mut [u8]) -> ImageResult<()> {
        assert_eq!(u64::try_from(buf.len()), Ok(self.total_bytes()));
        self.read_image_data(buf)
    }

    fn read_image_boxed(self: Box<Self>, buf: &mut [u8]) -> ImageResult<()> {
        (*self).read_image(buf)
    }
}

impl<R: BufRead + Seek> ImageDecoderRect for BmpDecoder<R> {
    fn read_rect(
        &mut self,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
        buf: &mut [u8],
        row_pitch: usize,
    ) -> ImageResult<()> {
        let invalid_region = || {
            ImageError::Parameter(ParameterError::from_kind(
                ParameterErrorKind::DimensionMismatch,
            ))
        };
        if width == 0
            || height == 0
            || u64::from(x) + u64::from(width) > self.width as u64
            || u64::from(y) + u64::from(height) > self.height as u64
        {
            return Err(invalid_region());
        }
        let row_len = width as usize * self.num_channels();
        let required = (height as usize - 1)
            .checked_mul(row_pitch)
            .and_then(|prefix| prefix.checked_add(row_len))
            .ok_or_else(invalid_region)?;
        if row_pitch < row_len || buf.len() < required {
            return Err(invalid_region());
        }

        let start = self.reader.stream_position()?;
        let result = self.read_region(
            buf,
            RasterRegion {
                x: x as usize,
                y: y as usize,
                width: width as usize,
                height: height as usize,
                row_pitch,
            },
        );
        let restore = self.reader.seek(SeekFrom::Start(start));
        result?;
        restore?;
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use std::io::{BufReader, Cursor};

    use super::*;

    // Build small packed DIBs in memory; these tests do not require the upstream image corpus.
    fn audit_info_header(
        size: u32,
        width: i32,
        height: i32,
        depth: u16,
        compression: u32,
        colors_used: u32,
    ) -> Vec<u8> {
        let mut header = vec![0; size as usize];
        header[0..4].copy_from_slice(&size.to_le_bytes());
        header[4..8].copy_from_slice(&width.to_le_bytes());
        header[8..12].copy_from_slice(&height.to_le_bytes());
        header[12..14].copy_from_slice(&1u16.to_le_bytes());
        header[14..16].copy_from_slice(&depth.to_le_bytes());
        header[16..20].copy_from_slice(&compression.to_le_bytes());
        header[32..36].copy_from_slice(&colors_used.to_le_bytes());
        header
    }

    fn audit_file_header(dib: &[u8], pixel_offset: u32) -> Vec<u8> {
        let mut bmp = Vec::from(*b"BM");
        bmp.extend_from_slice(&(14 + dib.len() as u32).to_le_bytes());
        bmp.extend_from_slice(&[0; 4]);
        bmp.extend_from_slice(&(14 + pixel_offset).to_le_bytes());
        bmp.extend_from_slice(dib);
        bmp
    }

    fn audit_palette(dib: &mut Vec<u8>, count: u8) {
        for index in 0..count {
            dib.extend_from_slice(&[8 + index, 7 + index, 6 + index, 0]);
        }
    }

    #[test]
    fn audit_bmp_packed_indices_and_palette() {
        for (depth, packed, expected) in [
            (1, [0xb0, 0], [1, 0, 1, 1, 0]),
            (2, [0x1b, 0x80], [0, 1, 2, 3, 2]),
            (4, [0x12, 0x34], [1, 2, 3, 4, 0]),
        ] {
            let mut dib = audit_info_header(40, 5, 1, depth, 0, 1 << depth);
            audit_palette(&mut dib, 1 << depth);
            dib.extend_from_slice(&[packed[0], packed[1], 0, 0]);

            let mut decoder = BmpDecoder::new_without_file_header(Cursor::new(&dib)).unwrap();
            decoder.set_indexed_color(true);
            assert_eq!(decoder.color_type(), ColorType::L8);
            let mut indices = [0; 5];
            decoder.read_image(&mut indices).unwrap();
            assert_eq!(indices, expected);

            let mut decoder = BmpDecoder::new_without_file_header(Cursor::new(&dib)).unwrap();
            decoder.set_indexed_color(true);
            decoder.set_indexed_color(false);
            assert_eq!(decoder.color_type(), ColorType::Rgb8);
            let mut pixels = [0; 15];
            decoder.read_image(&mut pixels).unwrap();
            for (index, pixel) in expected.into_iter().zip(pixels.chunks_exact(3)) {
                assert_eq!(pixel, [6 + index, 7 + index, 8 + index]);
            }
        }

        let mut dib = audit_info_header(40, 5, -1, 8, 0, 3);
        audit_palette(&mut dib, 3);
        dib.extend_from_slice(&[0, 1, 2, 1, 0, 0, 0, 0]);
        let mut decoder = BmpDecoder::new_without_file_header(Cursor::new(&dib)).unwrap();
        decoder.set_indexed_color(true);
        let mut indices = [0; 5];
        decoder.read_image(&mut indices).unwrap();
        assert_eq!(indices, [0, 1, 2, 1, 0]);
    }

    #[test]
    fn audit_bmp_rle_absolute_and_encoded_indices() {
        for (depth, compression, payload, run, expected) in [
            (
                4,
                2,
                &[0x12, 0x34, 0x50, 0][..],
                0x67,
                [1, 2, 3, 4, 5, 6, 7],
            ),
            (8, 1, &[1, 2, 3, 4, 5, 0][..], 6, [1, 2, 3, 4, 5, 6, 6]),
        ] {
            let mut dib = audit_info_header(40, 7, 2, depth, compression, 8);
            audit_palette(&mut dib, 8);
            // Last row starts with a delta horizontally, then a two-pixel encoded run and EOL.
            dib.extend_from_slice(&[0, 2, 1, 0, 2, run, 0, 0]);
            dib.extend_from_slice(&[0, 5]);
            dib.extend_from_slice(payload);
            dib.extend_from_slice(&[2, run, 0, 1]);

            // Both raw indices and the original RGB palette expansion use the same packets.
            let mut decoder = BmpDecoder::new_without_file_header(Cursor::new(&dib)).unwrap();
            decoder.set_indexed_color(true);
            assert_eq!(decoder.color_type(), ColorType::L8);
            let mut indices = [0xff; 14];
            decoder.read_image(&mut indices).unwrap();
            assert_eq!(indices[..7], expected);
            assert_eq!(indices[7..], [0, 6, expected[6], 0, 0, 0, 0]);

            let decoder = BmpDecoder::new_without_file_header(Cursor::new(&dib)).unwrap();
            let mut pixels = [0xff; 42];
            decoder.read_image(&mut pixels).unwrap();
            for (index, pixel) in expected.into_iter().zip(pixels.chunks_exact(3)) {
                assert_eq!(pixel, [6 + index, 7 + index, 8 + index]);
            }
            assert_eq!(pixels[21..24], [0; 3]);
            assert_eq!(pixels[24..27], [12, 13, 14]);
            assert_eq!(pixels[30..], [0; 12]);
        }
    }

    #[test]
    fn audit_bmp_max_rle_absolute_packets() {
        // Repeated maximum-sized odd payloads exercise scratch reuse and pad handling.
        // The old decoder reserved a fresh Vec of 256 bytes for each of these 512 packets.
        const ROWS: usize = 512;
        let mut dib = audit_info_header(40, 255, ROWS as i32, 8, 1, 3);
        audit_palette(&mut dib, 3);
        for row in 0..ROWS {
            dib.extend_from_slice(&[0, 255]);
            dib.extend((0..255).map(|x| ((x + row) % 3) as u8));
            dib.push(0);
            dib.extend_from_slice(&[0, 0]);
        }
        dib.extend_from_slice(&[0, 1]);

        let mut decoder = BmpDecoder::new_without_file_header(Cursor::new(&dib)).unwrap();
        decoder.set_indexed_color(true);
        let start = decoder.reader.position();
        let mut rect = [0xff; 7];
        decoder.read_rect(1, 2, 2, 2, &mut rect, 5).unwrap();
        assert_eq!(rect, [0, 1, 0xff, 0xff, 0xff, 2, 0]);
        assert_eq!(decoder.reader.position(), start);

        let mut bottom_right = [0xff; 2];
        decoder
            .read_region(
                &mut bottom_right,
                RasterRegion {
                    x: 253,
                    y: ROWS - 1,
                    width: 2,
                    height: 1,
                    row_pitch: 2,
                },
            )
            .unwrap();
        assert_eq!(bottom_right, [1, 2]);
        assert_eq!(decoder.reader.position(), start + 260);
        // The old with-rect path consumed all 512 packets (260 bytes per encoded row).
        assert!(decoder.reader.position() - start < 260 * ROWS as u64);

        let mut output = vec![0; 255 * ROWS];
        decoder.read_image(&mut output).unwrap();
        for (row, pixels) in output.chunks_exact(255).enumerate() {
            assert!(pixels
                .iter()
                .enumerate()
                .all(|(x, &p)| p == ((x + ROWS - 1 - row) % 3) as u8));
        }

        // A short absolute packet still reports end of input.
        dib.truncate(40 + 3 * 4 + 2 + 50);
        let decoder = BmpDecoder::new_without_file_header(Cursor::new(dib)).unwrap();
        let mut output = vec![0; 255 * ROWS * 3];
        assert!(matches!(
            decoder.read_image(&mut output),
            Err(ImageError::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof
        ));
    }

    #[test]
    fn audit_bmp_rle_rect_crossing_vertical_delta() {
        let mut dib = audit_info_header(40, 3, 4, 8, 1, 4);
        audit_palette(&mut dib, 4);
        dib.extend_from_slice(&[1, 1, 0, 2, 1, 2, 1, 2, 0, 0, 3, 3, 0, 0, 0, 1]);
        let mut decoder = BmpDecoder::new_without_file_header(Cursor::new(dib)).unwrap();
        decoder.set_indexed_color(true);

        let mut rect = [0xff; 4];
        decoder.read_rect(0, 2, 2, 2, &mut rect, 2).unwrap();
        assert_eq!(rect, [0, 0, 1, 0]);

        let mut full = [0xff; 12];
        decoder.read_image(&mut full).unwrap();
        assert_eq!(full, [3, 3, 3, 0, 0, 2, 0, 0, 0, 1, 0, 0]);
    }

    #[test]
    fn audit_bmp_embedded_and_external_bitfields() {
        for header_size in [40, 52, 56, 108, 124] {
            let mut dib = audit_info_header(header_size, 1, 1, 32, 3, 1);
            let masks = [0xff0000u32, 0xff00, 0xff, 0xff000000];
            if header_size == 40 {
                for mask in &masks[..3] {
                    dib.extend_from_slice(&mask.to_le_bytes());
                }
            } else {
                for (dst, mask) in dib[40..].chunks_exact_mut(4).zip(masks) {
                    dst.copy_from_slice(&mask.to_le_bytes());
                }
            }
            dib.extend_from_slice(&[9, 8, 7, 0]);
            let offset = dib.len() as u32;
            dib.extend_from_slice(&[3, 2, 1, 49]);

            let bmp = audit_file_header(&dib, offset);
            let packed = BmpDecoder::new_without_file_header(Cursor::new(&dib)).unwrap();
            let mut file = BmpDecoder::new(Cursor::new(&bmp)).unwrap();
            file.set_indexed_color(true); // true-color always keeps its original output type
            let expected = if header_size < 56 {
                &[1, 2, 3][..]
            } else {
                &[1, 2, 3, 49][..]
            };
            assert_eq!(packed.color_type(), file.color_type());
            let mut packed_pixels = vec![0; expected.len()];
            let mut file_pixels = packed_pixels.clone();
            packed.read_image(&mut packed_pixels).unwrap();
            file.read_image(&mut file_pixels).unwrap();
            assert_eq!(packed_pixels, expected);
            assert_eq!(file_pixels, expected);
        }
    }

    #[test]
    fn audit_bmp_truecolor_optional_table_and_signed_heights() {
        for (depth, pixel, expected) in [
            (16, [0x00, 0x7c, 0x00, 0x00], [255, 0, 0]),
            (24, [3, 2, 1, 0], [1, 2, 3]),
            (32, [3, 2, 1, 87], [1, 2, 3]),
        ] {
            let mut dib = audit_info_header(40, 1, -1, depth, 0, 1);
            dib.extend_from_slice(&[9, 8, 7, 0]);
            dib.extend_from_slice(&pixel);
            let mut decoder = BmpDecoder::new_without_file_header(Cursor::new(&dib)).unwrap();
            decoder.set_indexed_color(true);
            assert_eq!(decoder.color_type(), ColorType::Rgb8);
            let mut output = [0; 3];
            decoder.read_image(&mut output).unwrap();
            assert_eq!(output, expected);

            // Explicit offsets can include gaps after the DIB metadata.
            drop(dib.splice(44..44, [0; 5]));
            let bmp = audit_file_header(&dib, 49);
            let decoder = BmpDecoder::new(Cursor::new(bmp)).unwrap();
            decoder.read_image(&mut output).unwrap();
            assert_eq!(output, expected);
        }

        for height in [MAX_WIDTH_HEIGHT, -MAX_WIDTH_HEIGHT] {
            let dib = audit_info_header(40, 1, height, 24, 0, 0);
            let decoder = BmpDecoder::new_without_file_header(Cursor::new(dib)).unwrap();
            assert_eq!(decoder.dimensions(), (1, MAX_WIDTH_HEIGHT as u32));
        }
        for height in [MAX_WIDTH_HEIGHT + 1, -MAX_WIDTH_HEIGHT - 1, i32::MIN] {
            let dib = audit_info_header(40, 1, height, 24, 0, 0);
            assert!(BmpDecoder::new_without_file_header(Cursor::new(dib)).is_err());
        }
    }

    #[test]
    #[cfg(feature = "ico")]
    fn audit_bmp_ico_embedded_bitfields_and_mask() {
        let mut dib = audit_info_header(108, 2, 2, 32, 3, 1);
        for (dest, mask) in
            dib[40..]
                .chunks_exact_mut(4)
                .zip([0xff0000u32, 0xff00, 0xff, 0xff000000])
        {
            dest.copy_from_slice(&mask.to_le_bytes());
        }
        dib.extend_from_slice(&[9, 8, 7, 0]); // optional true-color table
        dib.extend_from_slice(&[3, 2, 1, 50, 6, 5, 4, 51]);
        dib.extend_from_slice(&[0x80, 0, 0, 0]); // ignored: explicit 32-bit alpha

        let mut ico = vec![0, 0, 1, 0, 1, 0, 2, 1, 0, 0, 1, 0, 32, 0];
        ico.extend_from_slice(&(dib.len() as u32).to_le_bytes());
        ico.extend_from_slice(&22u32.to_le_bytes());
        ico.extend_from_slice(&dib);
        let decoder = crate::codecs::ico::IcoDecoder::new(Cursor::new(&ico)).unwrap();
        assert_eq!(decoder.dimensions(), (2, 1));
        let mut image = [0; 8];
        decoder.read_image(&mut image).unwrap();
        assert_eq!(image, [1, 2, 3, 50, 4, 5, 6, 51]);
    }

    #[test]
    fn audit_bmp_rect_reads_only_intersecting_rows() {
        struct CountingCursor {
            inner: Cursor<Vec<u8>>,
            bytes_read: usize,
        }

        impl io::Read for CountingCursor {
            fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
                let n = io::Read::read(&mut self.inner, dst)?;
                self.bytes_read += n;
                Ok(n)
            }
        }

        impl BufRead for CountingCursor {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                self.inner.fill_buf()
            }
            fn consume(&mut self, amount: usize) {
                self.inner.consume(amount);
                self.bytes_read += amount;
            }
        }

        impl Seek for CountingCursor {
            fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
                self.inner.seek(pos)
            }
        }

        let (width, height) = (643, 480);
        let stride = (width as usize * 3).next_multiple_of(4);
        for top_down in [false, true] {
            let mut dib =
                audit_info_header(40, width, if top_down { -height } else { height }, 24, 0, 0);
            for file_y in 0..height {
                let y = if top_down {
                    file_y
                } else {
                    height - 1 - file_y
                };
                for x in 0..width {
                    dib.extend_from_slice(&[(x + y) as u8, y as u8, x as u8]);
                }
                dib.resize(dib.len() + stride - width as usize * 3, 0);
            }
            let reader = CountingCursor {
                inner: Cursor::new(dib),
                bytes_read: 0,
            };
            let mut decoder = BmpDecoder::new_without_file_header(reader).unwrap();
            let full_raster_bytes = height as usize * stride;
            let start = decoder.reader.inner.position();
            for (x, y) in [(4, 5), (639, 478)] {
                let mut rect = [0xff; 15];
                decoder.reader.bytes_read = 0;
                decoder.read_rect(x, y, 2, 2, &mut rect, 9).unwrap();
                for row in 0..2 {
                    for col in 0..2 {
                        let (px, py) = ((x + col) as u8, (y + row) as u8);
                        let start = (row * 9 + col * 3) as usize;
                        assert_eq!(rect[start..start + 3], [px, py, px.wrapping_add(py)]);
                    }
                }
                assert_eq!(rect[6..9], [0xff; 3]);
                assert_eq!(decoder.reader.bytes_read, stride * 2);
                assert_eq!(decoder.reader.inner.position(), start);
                eprintln!("top_down={top_down}: {} bytes read vs {full_raster_bytes} baseline raster bytes", decoder.reader.bytes_read);
            }
            assert!(decoder.read_rect(0, 0, 2, 2, &mut [0; 15], 5).is_err());
            assert!(decoder.read_rect(0, 0, 2, 2, &mut [0; 14], 9).is_err());
            assert!(decoder
                .read_rect(0, height as u32, 1, 1, &mut [0; 3], 3)
                .is_err());
        }
    }

    #[test]
    fn audit_bmp_rect_matches_full_packed_and_bitfield_decode() {
        for depth in [1, 2, 4, 8, 32] {
            let mut dib = if depth == 32 {
                let mut dib = audit_info_header(108, 5, 3, depth, 3, 0);
                for (dest, mask) in
                    dib[40..]
                        .chunks_exact_mut(4)
                        .zip([0xff0000u32, 0xff00, 0xff, 0xff000000])
                {
                    dest.copy_from_slice(&mask.to_le_bytes());
                }
                dib
            } else {
                let mut dib = audit_info_header(40, 5, 3, depth, 0, 2);
                audit_palette(&mut dib, 2);
                dib
            };
            let stride = (usize::from(depth) * 5).div_ceil(32) * 4;
            dib.extend((0..stride * 3).map(|i| (i * 14 + 129) as u8));

            let mut decoder = BmpDecoder::new_without_file_header(Cursor::new(&dib)).unwrap();
            decoder.set_indexed_color(true);
            let channels = decoder.num_channels();
            let mut rect = vec![0; 2 * channels * 2];
            decoder
                .read_rect(1, 1, 2, 2, &mut rect, 2 * channels)
                .unwrap();
            let mut full = vec![0; 5 * 3 * channels];
            decoder.read_image(&mut full).unwrap();
            assert_eq!(&rect[..2 * channels], &full[6 * channels..8 * channels]);
            assert_eq!(&rect[2 * channels..], &full[11 * channels..13 * channels]);
        }
    }

    #[test]
    fn test_bitfield_len() {
        for len in 1..9 {
            let bitfield = Bitfield { shift: 0, len };
            for i in 0..(1 << len) {
                let read = bitfield.read(i);
                let calc = (f64::from(i) / f64::from((1 << len) - 1) * 255f64).round() as u8;
                if read != calc {
                    println!("len:{len} i:{i} read:{read} calc:{calc}");
                }
                assert_eq!(read, calc);
            }
        }
    }

    #[test]
    fn read_rect() {
        let f =
            BufReader::new(std::fs::File::open("tests/images/bmp/images/Core_8_Bit.bmp").unwrap());
        let mut decoder = BmpDecoder::new(f).unwrap();

        let mut buf: Vec<u8> = vec![0; 8 * 8 * 3];
        decoder.read_rect(0, 0, 8, 8, &mut buf, 8 * 3).unwrap();
    }

    #[test]
    fn read_rle_too_short() {
        let data = vec![
            0x42, 0x4d, 0x04, 0xee, 0xfe, 0xff, 0xff, 0x10, 0xff, 0x00, 0x04, 0x00, 0x00, 0x00,
            0x7c, 0x00, 0x00, 0x00, 0x0c, 0x41, 0x00, 0x00, 0x07, 0x10, 0x00, 0x00, 0x01, 0x00,
            0x04, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0d, 0x00, 0x00, 0x00,
            0x00, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xfe, 0x21,
            0xff, 0x00, 0x66, 0x61, 0x72, 0x62, 0x66, 0x65, 0x6c, 0x64, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0xff, 0xd8, 0xff, 0x00, 0x00, 0x19, 0x51, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0xfa, 0xff, 0x00, 0x00, 0x00,
            0x00, 0x01, 0x00, 0x11, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0f, 0x00,
            0x00, 0x00, 0x00, 0x2d, 0x31, 0x31, 0x35, 0x36, 0x00, 0xff, 0x00, 0x00, 0x52, 0x3a,
            0x37, 0x30, 0x7e, 0x71, 0x63, 0x91, 0x5a, 0x04, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x2d, 0x35, 0x37, 0x00, 0xff, 0x00, 0x00, 0x52,
            0x3a, 0x37, 0x30, 0x7e, 0x71, 0x63, 0x91, 0x5a, 0x04, 0x05, 0x3c, 0x00, 0x00, 0x11,
            0x00, 0x5d, 0x7a, 0x82, 0xb7, 0xca, 0x2d, 0x31, 0xff, 0xff, 0xc7, 0x95, 0x33, 0x2e,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x7c, 0x00,
            0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x20, 0x66, 0x00, 0x4d,
            0x4d, 0x00, 0x2a, 0x00,
        ];

        let decoder = BmpDecoder::new(Cursor::new(&data)).unwrap();
        let mut buf = vec![0; usize::try_from(decoder.total_bytes()).unwrap()];
        assert!(decoder.read_image(&mut buf).is_ok());
    }

    #[test]
    fn test_no_header() {
        let tests = [
            "Info_R8_G8_B8.bmp",
            "Info_A8_R8_G8_B8.bmp",
            "Info_8_Bit.bmp",
            "Info_4_Bit.bmp",
            "Info_1_Bit.bmp",
        ];

        for name in &tests {
            let path = format!("tests/images/bmp/images/{name}");
            let ref_img = crate::open(&path).unwrap();
            let mut data = std::fs::read(&path).unwrap();
            // skip the BITMAPFILEHEADER
            let slice = &mut data[14..];
            let decoder = BmpDecoder::new_without_file_header(Cursor::new(slice)).unwrap();
            let no_hdr_img = crate::DynamicImage::from_decoder(decoder).unwrap();
            assert_eq!(ref_img, no_hdr_img);
        }
    }
}
