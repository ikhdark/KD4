use byteorder_lite::{LittleEndian, WriteBytesExt};
use std::borrow::Cow;
use std::io::{self, Write};

use crate::codecs::png::PngEncoder;
use crate::error::{
    ImageError, ImageResult, ParameterError, ParameterErrorKind, UnsupportedError,
    UnsupportedErrorKind,
};
use crate::utils::vec_try_with_capacity;
use crate::{ExtendedColorType, ImageEncoder, ImageFormat};

// Enum value indicating an ICO image (as opposed to a CUR image):
const ICO_IMAGE_TYPE: u16 = 1;
// The length of an ICO file ICONDIR structure, in bytes:
const ICO_ICONDIR_SIZE: u32 = 6;
// The length of an ICO file DIRENTRY structure, in bytes:
const ICO_DIRENTRY_SIZE: u32 = 16;

/// ICO encoder
pub struct IcoEncoder<W: Write> {
    w: W,
}

/// An ICO image entry
pub struct IcoFrame<'a> {
    // Pre-encoded PNG or BMP
    encoded_image: Cow<'a, [u8]>,
    // Stored as `0 => 256, n => n`
    width: u8,
    // Stored as `0 => 256, n => n`
    height: u8,
    color_type: ExtendedColorType,
}

impl<'a> IcoFrame<'a> {
    /// Construct a new `IcoFrame` using a pre-encoded PNG or BMP
    ///
    /// The `width` and `height` must be between 1 and 256 (inclusive).
    /// The caller is responsible for supplying a matching DIB (without a BMP file header)
    /// or an ICO-compatible PNG. The payload is not inspected.
    pub fn with_encoded(
        encoded_image: impl Into<Cow<'a, [u8]>>,
        width: u32,
        height: u32,
        color_type: ExtendedColorType,
    ) -> ImageResult<Self> {
        validate_dimensions(width, height)?;

        Ok(Self {
            encoded_image: encoded_image.into(),
            width: width as u8,
            height: height as u8,
            color_type,
        })
    }

    /// Construct a new `IcoFrame` by encoding `buf` as an RGBA8 PNG.
    ///
    /// The `width` and `height` must be between 1 and 256 (inclusive).
    /// Grayscale and RGB sources are expanded to RGBA. Native-endian 16-bit channels
    /// are rounded to 8 bits. A mismatched buffer length panics.
    #[track_caller]
    pub fn as_png(
        buf: &[u8],
        width: u32,
        height: u32,
        color_type: ExtendedColorType,
    ) -> ImageResult<Self> {
        validate_dimensions(width, height)?;
        let expected_buffer_len = color_type.buffer_size(width, height);
        assert_eq!(
            expected_buffer_len,
            buf.len() as u64,
            "Invalid buffer length: expected {expected_buffer_len} got {} for {width}x{height} image",
            buf.len(),
        );

        let rgba = png_pixels(buf, color_type)?;
        let mut image_data = Vec::new();
        PngEncoder::new(&mut image_data).write_image(
            &rgba,
            width,
            height,
            ExtendedColorType::Rgba8,
        )?;

        Ok(Self {
            encoded_image: Cow::Owned(image_data),
            width: width as u8,
            height: height as u8,
            color_type: ExtendedColorType::Rgba8,
        })
    }

    fn size_and_end(&self, offset: u32) -> ImageResult<(u32, u32)> {
        let too_large = || parameter_error("ICO image data exceeds the 32-bit layout limit");
        let size = u32::try_from(self.encoded_image.len()).map_err(|_| too_large())?;
        let end = offset.checked_add(size).ok_or_else(too_large)?;
        Ok((size, end))
    }
}

fn parameter_error(message: impl Into<String>) -> ImageError {
    ImageError::Parameter(ParameterError::from_kind(ParameterErrorKind::Generic(
        message.into(),
    )))
}

fn validate_dimensions(width: u32, height: u32) -> ImageResult<()> {
    for (dimension, size) in [("width", width), ("height", height)] {
        if !(1..=256).contains(&size) {
            return Err(parameter_error(format!(
                "the image {dimension} must be `1..=256`, instead {dimension} {size} was provided",
            )));
        }
    }
    Ok(())
}

fn png_pixels(buf: &[u8], color: ExtendedColorType) -> ImageResult<Cow<'_, [u8]>> {
    use ExtendedColorType::*;

    let (channels, sample_bytes) = match color {
        Rgba8 => return Ok(Cow::Borrowed(buf)),
        L8 => (1, 1),
        La8 => (2, 1),
        Rgb8 => (3, 1),
        L16 => (1, 2),
        La16 => (2, 2),
        Rgb16 => (3, 2),
        Rgba16 => (4, 2),
        _ => {
            return Err(ImageError::Unsupported(
                UnsupportedError::from_format_and_kind(
                    ImageFormat::Ico.into(),
                    UnsupportedErrorKind::Color(color),
                ),
            ));
        }
    };
    let pixels = buf.chunks_exact(channels * sample_bytes);
    let mut rgba = vec_try_with_capacity(pixels.len() * 4)?;
    for pixel in pixels {
        let sample = |channel: usize| {
            if sample_bytes == 1 {
                pixel[channel]
            } else {
                let sample = u16::from_ne_bytes([pixel[channel * 2], pixel[channel * 2 + 1]]);
                ((u32::from(sample) + 128) / 257) as u8
            }
        };
        let r = sample(0);
        let (g, b) = if channels >= 3 {
            (sample(1), sample(2))
        } else {
            (r, r)
        };
        let a = match channels {
            2 => sample(1),
            4 => sample(3),
            _ => u8::MAX,
        };
        rgba.extend_from_slice(&[r, g, b, a]);
    }
    Ok(Cow::Owned(rgba))
}

impl<W: Write> IcoEncoder<W> {
    /// Create a new encoder that writes its output to ```w```.
    pub fn new(w: W) -> IcoEncoder<W> {
        IcoEncoder { w }
    }

    /// Takes some [`IcoFrame`]s and encodes them into an ICO.
    ///
    /// `images` is a list of images, usually ordered by dimension, which
    /// must be between 1 and 65535 (inclusive) in length.
    pub fn encode_images(mut self, images: &[IcoFrame<'_>]) -> ImageResult<()> {
        if !(1..=usize::from(u16::MAX)).contains(&images.len()) {
            return Err(ImageError::Parameter(ParameterError::from_kind(
                ParameterErrorKind::Generic(format!(
                    "the number of images must be `1..=u16::MAX`, instead {} images were provided",
                    images.len(),
                )),
            )));
        }
        let num_images = images.len() as u16;

        let data_start = ICO_ICONDIR_SIZE + ICO_DIRENTRY_SIZE * u32::from(num_images);
        images.iter().try_fold(data_start, |offset, image| {
            image.size_and_end(offset).map(|(_, end)| end)
        })?;

        let mut offset = data_start;
        write_icondir(&mut self.w, num_images)?;
        for image in images {
            let (size, end) = image.size_and_end(offset)?;
            write_direntry(
                &mut self.w,
                image.width,
                image.height,
                image.color_type,
                offset,
                size,
            )?;
            offset = end;
        }
        for image in images {
            self.w.write_all(&image.encoded_image)?;
        }
        Ok(())
    }
}

impl<W: Write> ImageEncoder for IcoEncoder<W> {
    /// Write an ICO image with the specified width, height, and color type.
    ///
    /// The embedded PNG is RGBA8. Native-endian 16-bit channels are rounded to 8 bits.
    /// See [`IcoFrame::as_png`] for the dimension and buffer-length requirements.
    #[track_caller]
    fn write_image(
        self,
        buf: &[u8],
        width: u32,
        height: u32,
        color_type: ExtendedColorType,
    ) -> ImageResult<()> {
        let image = IcoFrame::as_png(buf, width, height, color_type)?;
        self.encode_images(&[image])
    }
}

fn write_icondir<W: Write>(w: &mut W, num_images: u16) -> io::Result<()> {
    // Reserved field (must be zero):
    w.write_u16::<LittleEndian>(0)?;
    // Image type (ICO or CUR):
    w.write_u16::<LittleEndian>(ICO_IMAGE_TYPE)?;
    // Number of images in the file:
    w.write_u16::<LittleEndian>(num_images)?;
    Ok(())
}

fn write_direntry<W: Write>(
    w: &mut W,
    width: u8,
    height: u8,
    color: ExtendedColorType,
    data_start: u32,
    data_size: u32,
) -> io::Result<()> {
    // Image dimensions:
    w.write_u8(width)?;
    w.write_u8(height)?;
    // Number of colors in palette (or zero for no palette):
    w.write_u8(0)?;
    // Reserved field (must be zero):
    w.write_u8(0)?;
    // Color planes:
    w.write_u16::<LittleEndian>(0)?;
    // Bits per pixel:
    w.write_u16::<LittleEndian>(color.bits_per_pixel())?;
    // Image data size, in bytes:
    w.write_u32::<LittleEndian>(data_size)?;
    // Image data offset, in bytes:
    w.write_u32::<LittleEndian>(data_start)?;
    Ok(())
}
