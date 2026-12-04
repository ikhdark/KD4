use super::header::{Header, ImageType, ALPHA_BIT_MASK};
use crate::error::DecodingError;
use crate::io::ReadExt;
use crate::utils::vec_try_with_capacity;
use crate::{
    color::{ColorType, ExtendedColorType},
    error::{ImageError, ImageResult, UnsupportedError, UnsupportedErrorKind},
    ImageDecoder, ImageFormat,
};
use byteorder_lite::ReadBytesExt;
use std::io::Read;

struct ColorMap {
    /// sizes in bytes
    start_offset: usize,
    entry_size: usize,
    bytes: Vec<u8>,
}

impl ColorMap {
    /// Get one entry from the color map
    pub(crate) fn get(&self, index: usize) -> Option<&[u8]> {
        let entry = self.entry_size * index.checked_sub(self.start_offset)?;
        self.bytes.get(entry..entry + self.entry_size)
    }
}

/// The representation of a TGA decoder.
///
/// For 32-bit color, the decoded output has four channels. If the image
/// descriptor declares no attribute bits, the fourth source byte is ignored
/// and the decoded alpha is opaque.
pub struct TgaDecoder<R> {
    r: R,

    width: usize,
    height: usize,

    // The number of bytes in the raw input data for each pixel. If a color map is used, this is the
    // number of bytes for each color map index.
    raw_bytes_per_pixel: usize,

    image_type: ImageType,
    color_type: ColorType,
    original_color_type: Option<ExtendedColorType>,

    header: Header,
    color_map: Option<ColorMap>,
}

#[derive(Copy, Clone, Debug, PartialOrd, PartialEq)]
enum TgaOrientation {
    TopLeft,
    TopRight,
    BottomRight,
    BottomLeft,
}

impl TgaOrientation {
    fn from_image_desc_byte(value: u8) -> Self {
        // Set bits 4 and 5 indicates direction, if bit 4 is set then pixel order right -> left,
        // when bit 5 is set it indicates rows top -> bottom direction.
        // Sources:
        // https://en.wikipedia.org/wiki/Truevision_TGA ; Image specification (field 5)
        if value & (1u8 << 4) == 0 {
            // Left -> Right
            if value & (1u8 << 5) == 0 {
                TgaOrientation::BottomLeft
            } else {
                TgaOrientation::TopLeft
            }
        } else {
            // Right -> Left
            if value & (1u8 << 5) == 0 {
                TgaOrientation::BottomRight
            } else {
                TgaOrientation::TopRight
            }
        }
    }
}

/// This contains the nearest integers to the rational numbers
/// `(255 x) / 31`, for each `x` between 0 and 31, inclusive.
static LOOKUP_TABLE_5_BIT_TO_8_BIT: [u8; 32] = [
    0, 8, 16, 25, 33, 41, 49, 58, 66, 74, 82, 90, 99, 107, 115, 123, 132, 140, 148, 156, 165, 173,
    181, 189, 197, 206, 214, 222, 230, 239, 247, 255,
];

/// Convert TGA's 15/16-bit pixel format to its 24 bit pixel format
fn expand_rgb15_to_rgb24(data: [u8; 2]) -> [u8; 3] {
    let val = u16::from_le_bytes(data);
    [
        LOOKUP_TABLE_5_BIT_TO_8_BIT[(val & 0b11111) as usize],
        LOOKUP_TABLE_5_BIT_TO_8_BIT[((val >> 5) & 0b11111) as usize],
        LOOKUP_TABLE_5_BIT_TO_8_BIT[((val >> 10) & 0b11111) as usize],
    ]
}

impl<R: Read> TgaDecoder<R> {
    /// Create a new decoder that decodes from the stream `r`
    pub fn new(mut r: R) -> ImageResult<TgaDecoder<R>> {
        // Read header
        let header = Header::from_reader(&mut r)?;
        let image_type = ImageType::new(header.image_type);
        if matches!(image_type, ImageType::NoImageData | ImageType::Unknown) {
            return Err(ImageError::Unsupported(
                UnsupportedError::from_format_and_kind(
                    ImageFormat::Tga.into(),
                    UnsupportedErrorKind::GenericFeature(format!(
                        "TGA image type {}", header.image_type
                    )),
                ),
            ));
        }
        let width = header.image_width as usize;
        let height = header.image_height as usize;
        let raw_bytes_per_pixel = (header.pixel_depth as usize).div_ceil(8);
        let num_attrib_bits = header.image_desc & ALPHA_BIT_MASK;

        if width == 0 || height == 0 {
            return Err(ImageError::Decoding(DecodingError::new(
                ImageFormat::Tga.into(),
                "Invalid empty image",
            )));
        }

        if image_type.is_color_mapped() {
            if header.map_type != 1 {
                return Err(ImageError::Decoding(DecodingError::new(
                    ImageFormat::Tga.into(),
                    "Color map type must be 1 for color mapped images",
                )));
            } else if ![8, 16].contains(&header.pixel_depth) {
                return Err(ImageError::Decoding(DecodingError::new(
                    ImageFormat::Tga.into(),
                    "Color map must use 1 or 2 byte indexes",
                )));
            }
        }

        // Compute output pixel depth
        let total_pixel_bits = if image_type.is_color_mapped() {
            header.map_entry_size
        } else {
            header.pixel_depth
        };
        let num_other_bits = total_pixel_bits
            .checked_sub(num_attrib_bits)
            .ok_or_else(|| {
                ImageError::Decoding(DecodingError::new(
                    ImageFormat::Tga.into(),
                    "More alpha bits than pixel bits",
                ))
            })?;

        // Determine color type
        let color_type;
        let mut original_color_type = None;
        match (num_attrib_bits, num_other_bits, image_type.is_color()) {
            // really, the encoding is BGR and BGRA, this is fixed up with
            // `TgaDecoder::reverse_encoding`.
            (0, 32, true) => color_type = ColorType::Rgba8,
            (8, 24, true) => color_type = ColorType::Rgba8,
            (0, 24, true) => color_type = ColorType::Rgb8,
            (1, 15, true) | (0, 15, true) | (0, 16, true) => {
                // the 'A' bit for 5-bit-per-primary images is an 'attribute'
                // bit, and cannot safely be interpreted as an alpha channel.
                // (It may contain all zero values or a pattern unrelated to the image.)
                color_type = ColorType::Rgb8;
                original_color_type = Some(ExtendedColorType::Rgb5x1);
            }
            (8, 8, false) => color_type = ColorType::La8,
            (0, 8, false) => color_type = ColorType::L8,
            (8, 0, false) => {
                // alpha-only image is treated as L8
                color_type = ColorType::L8;
                original_color_type = Some(ExtendedColorType::A8);
            }
            _ => {
                return Err(ImageError::Unsupported(
                    UnsupportedError::from_format_and_kind(
                        ImageFormat::Tga.into(),
                        UnsupportedErrorKind::Color(ExtendedColorType::Unknown(header.pixel_depth)),
                    ),
                ))
            }
        }

        // TODO: validate the rest of the fields in the header.

        // Read image ID (and ignore it)
        let mut tmp = [0u8; 256];
        r.read_exact(&mut tmp[0..header.id_length as usize])?;

        // Read color map
        let mut color_map = None;
        if header.map_type == 1 {
            if ![15, 16, 24, 32].contains(&header.map_entry_size) {
                return Err(ImageError::Unsupported(
                    UnsupportedError::from_format_and_kind(
                        ImageFormat::Tga.into(),
                        UnsupportedErrorKind::GenericFeature(
                            "Unsupported color map entry size".into(),
                        ),
                    ),
                ));
            }
            let mut entry_size = (header.map_entry_size as usize).div_ceil(8);

            let mut bytes = Vec::new();
            r.read_exact_vec(&mut bytes, entry_size * header.map_length as usize)?;

            // Color maps are technically allowed in non-color-mapped images, so check that we
            // actually need the color map before storing it.
            if image_type.is_color_mapped() {
                // Pre-expand 5-bit-per-primary values to simplify later decoding
                if [15, 16].contains(&header.map_entry_size) {
                    let mut expanded = vec_try_with_capacity(3 * usize::from(header.map_length))?;
                    for &entry in bytes.as_chunks::<2>().0.iter() {
                        expanded.extend_from_slice(&expand_rgb15_to_rgb24(entry));
                    }
                    bytes = expanded;
                    entry_size = 3;
                }

                color_map = Some(ColorMap {
                    entry_size,
                    start_offset: header.map_origin as usize,
                    bytes,
                });
            }
        }

        Ok(TgaDecoder {
            r,

            width,
            height,
            raw_bytes_per_pixel,

            image_type,
            color_type,
            original_color_type,

            header,
            color_map,
        })
    }

    /// Reads run-length encoded data into the exact destination for the raw pixels.
    fn read_encoded_data(&mut self, buf: &mut [u8]) -> ImageResult<()> {
        let mut repeat_buf = [0; 4];
        let repeat_buf = &mut repeat_buf[..self.raw_bytes_per_pixel];

        let mut rest = buf;
        while !rest.is_empty() {
            let header = self.r.read_u8()?;
            let count = usize::from(header & 0x7f) + 1;
            let bytes = count * self.raw_bytes_per_pixel;
            if bytes > rest.len() {
                return Err(ImageError::Decoding(DecodingError::new(
                    ImageFormat::Tga.into(),
                    "RLE packet exceeds image size",
                )));
            }
            let (packet, tail) = rest.split_at_mut(bytes);
            if header & 0x80 != 0 {
                self.r.read_exact(repeat_buf)?;
                for pixel in packet.chunks_exact_mut(self.raw_bytes_per_pixel) {
                    pixel.copy_from_slice(repeat_buf);
                }
            } else {
                self.r.read_exact(packet)?;
            }
            rest = tail;
        }
        Ok(())
    }

    /// Expand the packed input backwards so writes don't overwrite unread pixels.
    fn expand_color_map(&self, pixels: &mut [u8], color_map: &ColorMap) -> ImageResult<()> {
        for i in (0..self.width * self.height).rev() {
            let source = i * self.raw_bytes_per_pixel;
            let index = if self.raw_bytes_per_pixel == 1 {
                usize::from(pixels[source])
            } else {
                usize::from(u16::from_le_bytes([pixels[source], pixels[source + 1]]))
            };
            let color = color_map.get(index).ok_or_else(|| {
                ImageError::Decoding(DecodingError::new(
                    ImageFormat::Tga.into(),
                    "Invalid color map index",
                ))
            })?;
            let dst = i * color_map.entry_size;
            pixels[dst..dst + color_map.entry_size].copy_from_slice(color);
        }
        Ok(())
    }

    /// Reverse from BGR encoding to RGB encoding
    ///
    /// TGA files are stored in the BGRA encoding. This function swaps
    /// the blue and red bytes in the `pixels` array.
    fn reverse_encoding_in_output(&mut self, pixels: &mut [u8]) {
        let pixel_bytes = usize::from(self.color_type.bytes_per_pixel());
        let alpha_is_unused =
            self.color_type == ColorType::Rgba8 && self.header.image_desc & ALPHA_BIT_MASK == 0;
        if matches!(self.color_type, ColorType::Rgb8 | ColorType::Rgba8) {
            for pixel in pixels.chunks_exact_mut(pixel_bytes) {
                pixel.swap(0, 2);
                if alpha_is_unused {
                    pixel[3] = u8::MAX;
                }
            }
        }
    }

    /// Change image orientation depending on the flags set
    fn fixup_orientation(&mut self, pixels: &mut [u8]) {
        let orientation = TgaOrientation::from_image_desc_byte(self.header.image_desc);

        // Flip image if bottom->top direction
        if (orientation == TgaOrientation::BottomLeft || orientation == TgaOrientation::BottomRight)
            && self.height > 1
        {
            let row_stride = self.width * self.raw_bytes_per_pixel;

            let (left_part, right_part) = pixels.split_at_mut(self.height / 2 * row_stride);

            for (src, dst) in left_part
                .chunks_exact_mut(row_stride)
                .zip(right_part.chunks_exact_mut(row_stride).rev())
            {
                for (src, dst) in src.iter_mut().zip(dst.iter_mut()) {
                    std::mem::swap(src, dst);
                }
            }
        }

        // Flop image if right->left direction
        if (orientation == TgaOrientation::BottomRight || orientation == TgaOrientation::TopRight)
            && self.width > 1
        {
            for row in pixels.chunks_exact_mut(self.width * self.raw_bytes_per_pixel) {
                let (left_part, right_part) =
                    row.split_at_mut(self.width / 2 * self.raw_bytes_per_pixel);
                for (src, dst) in left_part
                    .chunks_exact_mut(self.raw_bytes_per_pixel)
                    .zip(right_part.chunks_exact_mut(self.raw_bytes_per_pixel).rev())
                {
                    for (src, dst) in src.iter_mut().zip(dst.iter_mut()) {
                        std::mem::swap(dst, src);
                    }
                }
            }
        }
    }
}

impl<R: Read> ImageDecoder for TgaDecoder<R> {
    fn dimensions(&self) -> (u32, u32) {
        (self.width as u32, self.height as u32)
    }

    fn color_type(&self) -> ColorType {
        self.color_type
    }

    fn original_color_type(&self) -> ExtendedColorType {
        self.original_color_type
            .unwrap_or_else(|| self.color_type().into())
    }

    fn read_image(mut self, buf: &mut [u8]) -> ImageResult<()> {
        assert_eq!(u64::try_from(buf.len()), Ok(self.total_bytes()));

        // Decode the raw data
        //
        // We currently assume that the indices take less space than the
        // pixels they encode, so it is safe to read the raw data into `buf`.
        if self.raw_bytes_per_pixel > self.color_type.bytes_per_pixel().into() {
            return Err(ImageError::Unsupported(
                UnsupportedError::from_format_and_kind(
                    ImageFormat::Tga.into(),
                    UnsupportedErrorKind::GenericFeature(
                        "Color-mapped images with indices wider than color are not supported"
                            .into(),
                    ),
                ),
            ));
        }
        let num_raw_bytes = self.width * self.height * self.raw_bytes_per_pixel;
        debug_assert!(num_raw_bytes <= buf.len());

        if self.image_type.is_encoded() {
            self.read_encoded_data(&mut buf[..num_raw_bytes])?;
        } else {
            self.r.read_exact(&mut buf[..num_raw_bytes])?;
        }

        self.fixup_orientation(&mut buf[..num_raw_bytes]);

        if let Some(ref color_map) = self.color_map {
            self.expand_color_map(buf, color_map)?;
        } else if self.original_color_type == Some(ExtendedColorType::Rgb5x1) {
            for i in (0..self.width * self.height).rev() {
                let src = i * 2;
                let pixel = expand_rgb15_to_rgb24([buf[src], buf[src + 1]]);
                buf[i * 3..i * 3 + 3].copy_from_slice(&pixel);
            }
        }

        self.reverse_encoding_in_output(buf);

        Ok(())
    }

    fn read_image_boxed(self: Box<Self>, buf: &mut [u8]) -> ImageResult<()> {
        (*self).read_image(buf)
    }
}
