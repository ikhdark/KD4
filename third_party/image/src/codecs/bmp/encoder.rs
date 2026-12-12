use byteorder_lite::{LittleEndian, WriteBytesExt};
use std::io::{self, Write};

use crate::error::{
    EncodingError, ImageError, ImageFormatHint, ImageResult, ParameterError, ParameterErrorKind,
    UnsupportedError, UnsupportedErrorKind,
};
use crate::{DynamicImage, ExtendedColorType, ImageEncoder, ImageFormat};

const BITMAPFILEHEADER_SIZE: u32 = 14;
const BITMAPINFOHEADER_SIZE: u32 = 40;
const BITMAPV4HEADER_SIZE: u32 = 108;

/// The representation of a BMP encoder.
pub struct BmpEncoder<'a, W: 'a> {
    writer: &'a mut W,
}

impl<'a, W: Write + 'a> BmpEncoder<'a, W> {
    /// Create a new encoder that writes its output to ```w```.
    pub fn new(w: &'a mut W) -> Self {
        BmpEncoder { writer: w }
    }

    /// Encodes the image `image` that has dimensions `width` and `height` and `ExtendedColorType` `c`.
    ///
    /// # Panics
    ///
    /// Panics if `width * height * c.bytes_per_pixel() != image.len()`.
    #[track_caller]
    pub fn encode(
        &mut self,
        image: &[u8],
        width: u32,
        height: u32,
        c: ExtendedColorType,
    ) -> ImageResult<()> {
        self.encode_with_palette(image, width, height, c, None)
    }

    /// Same as `encode`, but allow a palette to be passed in. The `palette` is ignored for color
    /// types other than Luma/Luma-with-alpha. For these two types a custom palette must contain
    /// 1 to 256 RGB entries, and every luma byte must be a valid index into it. Alpha bytes
    /// are ignored.
    ///
    /// # Panics
    ///
    /// Panics if `width * height * c.bytes_per_pixel() != image.len()`.
    #[track_caller]
    pub fn encode_with_palette(
        &mut self,
        image: &[u8],
        width: u32,
        height: u32,
        color_type: ExtendedColorType,
        palette: Option<&[[u8; 3]]>,
    ) -> ImageResult<()> {
        let palette = match color_type {
            ExtendedColorType::L8 | ExtendedColorType::La8 => palette,
            _ => None,
        };

        let expected_buffer_len = color_type.buffer_size(width, height);
        assert_eq!(
            expected_buffer_len,
            image.len() as u64,
            "Invalid buffer length: expected {expected_buffer_len} got {} for {width}x{height} image",
            image.len(),
        );

        let (dib_header_size, written_pixel_size, palette_color_count) =
            written_pixel_info(color_type, palette)?;
        let layout = BmpLayout::new(
            width,
            height,
            dib_header_size,
            written_pixel_size,
            palette_color_count,
        )?;
        let input_pixel_size = if color_type == ExtendedColorType::La8 {
            2
        } else {
            written_pixel_size as usize
        };
        let input_stride = input_row_stride(width, input_pixel_size)?;

        if let Some(palette) = palette {
            if image
                .iter()
                .step_by(input_pixel_size)
                .any(|&index| usize::from(index) >= palette.len())
            {
                return Err(palette_error("Pixel index is outside the BMP palette"));
            }
        }

        // write BMP header
        self.writer.write_u8(b'B')?;
        self.writer.write_u8(b'M')?;
        self.writer.write_u32::<LittleEndian>(layout.file_size)?; // file size
        self.writer.write_u16::<LittleEndian>(0)?; // reserved 1
        self.writer.write_u16::<LittleEndian>(0)?; // reserved 2
        self.writer
            .write_u32::<LittleEndian>(layout.image_data_offset)?; // image data offset

        // write DIB header
        self.writer.write_u32::<LittleEndian>(dib_header_size)?;
        self.writer.write_i32::<LittleEndian>(layout.width)?;
        self.writer.write_i32::<LittleEndian>(layout.height)?;
        self.writer.write_u16::<LittleEndian>(1)?; // color planes
        self.writer
            .write_u16::<LittleEndian>((written_pixel_size * 8) as u16)?; // bits per pixel
        if dib_header_size >= BITMAPV4HEADER_SIZE {
            // Assume BGRA32
            self.writer.write_u32::<LittleEndian>(3)?; // compression method - bitfields
        } else {
            self.writer.write_u32::<LittleEndian>(0)?; // compression method - no compression
        }
        self.writer.write_u32::<LittleEndian>(layout.image_size)?;
        self.writer.write_i32::<LittleEndian>(0)?; // horizontal ppm
        self.writer.write_i32::<LittleEndian>(0)?; // vertical ppm
        self.writer.write_u32::<LittleEndian>(palette_color_count)?;
        self.writer.write_u32::<LittleEndian>(0)?; // all colors are important
        if dib_header_size >= BITMAPV4HEADER_SIZE {
            // Assume BGRA32
            self.writer.write_u32::<LittleEndian>(0xff << 16)?; // red mask
            self.writer.write_u32::<LittleEndian>(0xff << 8)?; // green mask
            self.writer.write_u32::<LittleEndian>(0xff)?; // blue mask
            self.writer.write_u32::<LittleEndian>(0xff << 24)?; // alpha mask
            self.writer.write_u32::<LittleEndian>(0x7352_4742)?; // colorspace - sRGB

            // endpoints (3x3) and gamma (3)
            for _ in 0..12 {
                self.writer.write_u32::<LittleEndian>(0)?;
            }
        }

        let rows = image.chunks_exact(input_stride).rev();
        match color_type {
            ExtendedColorType::Rgb8 => {
                self.encode_pixels::<3, 3>(rows, layout.row_padding, |p| [p[2], p[1], p[0]])?;
            }
            ExtendedColorType::Rgba8 => {
                self.encode_pixels::<4, 4>(rows, layout.row_padding, |p| [p[2], p[1], p[0], p[3]])?;
            }
            ExtendedColorType::L8 => {
                self.write_palette(palette)?;
                for row in rows {
                    self.writer.write_all(row)?;
                    self.write_row_pad(layout.row_padding)?;
                }
            }
            ExtendedColorType::La8 => {
                self.write_palette(palette)?;
                self.encode_pixels::<2, 1>(rows, layout.row_padding, |p| [p[0]])?;
            }
            _ => unreachable!("unsupported color type checked before writing"),
        }

        Ok(())
    }

    fn encode_pixels<'b, const INPUT: usize, const OUTPUT: usize>(
        &mut self,
        rows: impl Iterator<Item = &'b [u8]>,
        row_padding: u32,
        swizzle: impl Fn(&[u8]) -> [u8; OUTPUT],
    ) -> io::Result<()> {
        // Batch writes without allocating a whole converted row for very wide images.
        const PIXELS_PER_BATCH: usize = 1024;
        let mut scratch = [0u8; PIXELS_PER_BATCH * 4];

        for row in rows {
            for batch in row.chunks(PIXELS_PER_BATCH * INPUT) {
                let dest = &mut scratch[..(batch.len() / INPUT) * OUTPUT];
                for (src, out) in batch.chunks_exact(INPUT).zip(dest.chunks_exact_mut(OUTPUT)) {
                    out.copy_from_slice(&swizzle(src));
                }
                self.writer.write_all(dest)?;
            }
            self.write_row_pad(row_padding)?;
        }

        Ok(())
    }

    fn write_palette(&mut self, palette: Option<&[[u8; 3]]>) -> io::Result<()> {
        // write grayscale palette
        if let Some(palette) = palette {
            for item in palette {
                // each color is written as BGRA, where A is always 0
                self.writer.write_all(&[item[2], item[1], item[0], 0])?;
            }
        } else {
            for val in 0u8..=255 {
                // each color is written as BGRA, where A is always 0 and since only grayscale is being written, B = G = R = index
                self.writer.write_all(&[val, val, val, 0])?;
            }
        }

        Ok(())
    }

    fn write_row_pad(&mut self, row_pad_size: u32) -> io::Result<()> {
        self.writer.write_all(&[0; 3][..row_pad_size as usize])
    }
}

impl<W: Write> ImageEncoder for BmpEncoder<'_, W> {
    #[track_caller]
    fn write_image(
        mut self,
        buf: &[u8],
        width: u32,
        height: u32,
        color_type: ExtendedColorType,
    ) -> ImageResult<()> {
        self.encode(buf, width, height, color_type)
    }

    fn make_compatible_img(
        &self,
        _: crate::io::encoder::MethodSealedToImage,
        img: &DynamicImage,
    ) -> Option<DynamicImage> {
        crate::io::encoder::dynimage_conversion_8bit(img)
    }
}

fn dimension_mismatch() -> ImageError {
    ImageError::Parameter(ParameterError::from_kind(
        ParameterErrorKind::DimensionMismatch,
    ))
}

fn palette_error(message: &str) -> ImageError {
    ImageError::Parameter(ParameterError::from_kind(ParameterErrorKind::Generic(
        message.into(),
    )))
}

fn input_row_stride(width: u32, pixel_size: usize) -> ImageResult<usize> {
    (width as usize)
        .checked_mul(pixel_size)
        .ok_or_else(dimension_mismatch)
}

struct BmpLayout {
    width: i32,
    height: i32,
    row_padding: u32,
    image_size: u32,
    image_data_offset: u32,
    file_size: u32,
}

impl BmpLayout {
    fn new(
        width: u32,
        height: u32,
        dib_header_size: u32,
        written_pixel_size: u32,
        palette_color_count: u32,
    ) -> ImageResult<Self> {
        let signed_width = i32::try_from(width).map_err(|_| dimension_mismatch())?;
        let signed_height = i32::try_from(height).map_err(|_| dimension_mismatch())?;
        if signed_width == 0 || signed_height == 0 {
            return Err(dimension_mismatch());
        }

        let row_bytes = width
            .checked_mul(written_pixel_size)
            .ok_or_else(dimension_mismatch)?;
        let padded_row = row_bytes
            .checked_next_multiple_of(4)
            .ok_or_else(dimension_mismatch)?;
        let image_size = padded_row
            .checked_mul(height)
            .ok_or_else(dimension_mismatch)?;
        // Only supported DIB headers and a palette of at most 256 BGRA entries reach here.
        let image_data_offset = BITMAPFILEHEADER_SIZE + dib_header_size + palette_color_count * 4;
        let file_size = image_data_offset.checked_add(image_size).ok_or_else(|| {
            ImageError::Encoding(EncodingError::new(
                ImageFormatHint::Exact(ImageFormat::Bmp),
                "calculated BMP file size exceeds the format limit",
            ))
        })?;

        Ok(Self {
            width: signed_width,
            height: signed_height,
            row_padding: padded_row - row_bytes,
            image_size,
            image_data_offset,
            file_size,
        })
    }
}

/// Returns a tuple representing: (DIB header size, written pixel size, palette color count).
fn written_pixel_info(
    c: ExtendedColorType,
    palette: Option<&[[u8; 3]]>,
) -> ImageResult<(u32, u32, u32)> {
    match c {
        ExtendedColorType::Rgb8 => Ok((BITMAPINFOHEADER_SIZE, 3, 0)),
        ExtendedColorType::Rgba8 => Ok((BITMAPV4HEADER_SIZE, 4, 0)),
        ExtendedColorType::L8 | ExtendedColorType::La8 => {
            let count = palette.map_or(256, <[_]>::len);
            if !(1..=256).contains(&count) {
                return Err(palette_error("BMP palette must contain 1 to 256 entries"));
            }
            Ok((BITMAPINFOHEADER_SIZE, 1, count as u32))
        }
        _ => Err(ImageError::Unsupported(
            UnsupportedError::from_format_and_kind(
                ImageFormat::Bmp.into(),
                UnsupportedErrorKind::Color(c),
            ),
        )),
    }
}
