use super::header::Header;
use crate::error::EncodingError;
use crate::{DynamicImage, ExtendedColorType, ImageEncoder, ImageError, ImageFormat, ImageResult};
use std::{error, fmt, io::Write};

/// Errors that can occur during encoding and saving of a TGA image.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
enum EncoderError {
    /// Invalid TGA width.
    WidthInvalid(u32),

    /// Invalid TGA height.
    HeightInvalid(u32),

    /// Empty
    Empty(u32, u32),
}

impl fmt::Display for EncoderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncoderError::WidthInvalid(s) => f.write_fmt(format_args!("Invalid TGA width: {s}")),
            EncoderError::HeightInvalid(s) => f.write_fmt(format_args!("Invalid TGA height: {s}")),
            EncoderError::Empty(w, h) => f.write_fmt(format_args!("Invalid TGA size: {w}x{h}")),
        }
    }
}

impl From<EncoderError> for ImageError {
    fn from(e: EncoderError) -> ImageError {
        ImageError::Encoding(EncodingError::new(ImageFormat::Tga.into(), e))
    }
}

impl error::Error for EncoderError {}

/// TGA encoder.
pub struct TgaEncoder<W: Write> {
    writer: W,

    /// Run-length encoding
    use_rle: bool,
}

const MAX_RUN_LENGTH: usize = 128;

impl<W: Write> TgaEncoder<W> {
    /// Create a new encoder that writes its output to ```w```.
    pub fn new(w: W) -> TgaEncoder<W> {
        TgaEncoder {
            writer: w,
            use_rle: true,
        }
    }

    /// Disables run-length encoding
    pub fn disable_rle(mut self) -> TgaEncoder<W> {
        self.use_rle = false;
        self
    }

    /// Writes pixels without allocating a second image for the channel swap.
    fn write_pixels(&mut self, image: &[u8], pixel_bytes: usize, swap: bool) -> ImageResult<()> {
        if !swap {
            self.writer.write_all(image)?;
            return Ok(());
        }

        let mut converted = [0; 4096];
        let block_size = converted.len() / pixel_bytes * pixel_bytes;
        for block in image.chunks(block_size) {
            let dst = &mut converted[..block.len()];
            dst.copy_from_slice(block);
            swap_red_blue(dst, pixel_bytes);
            self.writer.write_all(dst)?;
        }
        Ok(())
    }

    /// Encode each scanline independently, with at most 128 pixels per packet.
    fn run_length_encode(
        &mut self,
        image: &[u8],
        width: usize,
        pixel_bytes: usize,
        swap: bool,
    ) -> ImageResult<()> {
        let mut packet = [0; 1 + MAX_RUN_LENGTH * 4];
        for row in image.chunks_exact(width * pixel_bytes) {
            let mut rest = row;
            while !rest.is_empty() {
                let first = &rest[..pixel_bytes];
                let count = rest
                    .chunks_exact(pixel_bytes)
                    .take(MAX_RUN_LENGTH)
                    .take_while(|pixel| *pixel == first)
                    .count();

                let (consumed, payload_bytes) = if count > 1 {
                    packet[0] = 0x80 | (count - 1) as u8;
                    packet[1..1 + pixel_bytes].copy_from_slice(first);
                    (count, pixel_bytes)
                } else {
                    // End before the first pixel of the next repeat, not after it.
                    let mut count = 1;
                    let pixels = rest.len() / pixel_bytes;
                    while count < MAX_RUN_LENGTH && count < pixels {
                        let pos = count * pixel_bytes;
                        if count + 1 < pixels
                            && rest[pos..pos + pixel_bytes]
                                == rest[pos + pixel_bytes..pos + 2 * pixel_bytes]
                        {
                            break;
                        }
                        count += 1;
                    }
                    let raw_bytes = count * pixel_bytes;
                    packet[0] = (count - 1) as u8;
                    packet[1..1 + raw_bytes].copy_from_slice(&rest[..raw_bytes]);
                    (count, raw_bytes)
                };

                let packet = &mut packet[..1 + payload_bytes];
                if swap {
                    swap_red_blue(&mut packet[1..], pixel_bytes);
                }
                self.writer.write_all(packet)?;
                rest = &rest[consumed * pixel_bytes..];
            }
        }
        Ok(())
    }

    /// Encodes the image ```buf``` that has dimensions ```width```
    /// and ```height``` and ```ColorType``` ```color_type```.
    ///
    /// The dimensions of the image must be between 0 and 65535 (inclusive) or
    /// an error will be returned.
    ///
    /// # Panics
    ///
    /// Panics if `width * height * color_type.bytes_per_pixel() != data.len()`.
    #[track_caller]
    pub fn encode(
        mut self,
        buf: &[u8],
        width: u32,
        height: u32,
        color_type: ExtendedColorType,
    ) -> ImageResult<()> {
        let expected_buffer_len = color_type.buffer_size(width, height);
        assert_eq!(
            expected_buffer_len,
            buf.len() as u64,
            "Invalid buffer length: expected {expected_buffer_len} got {} for {width}x{height} image",
            buf.len(),
        );

        // Validate dimensions.
        if width == 0 || height == 0 {
            return Err(ImageError::from(EncoderError::Empty(width, height)));
        }

        let width = u16::try_from(width)
            .map_err(|_| ImageError::from(EncoderError::WidthInvalid(width)))?;

        let height = u16::try_from(height)
            .map_err(|_| ImageError::from(EncoderError::HeightInvalid(height)))?;

        // Write out TGA header.
        let header = Header::from_pixel_info(color_type, width, height, self.use_rle)?;
        header.write_to(&mut self.writer)?;

        let pixel_bytes = usize::from(color_type.bits_per_pixel() / 8);
        let swap = matches!(color_type, ExtendedColorType::Rgb8 | ExtendedColorType::Rgba8);
        if self.use_rle {
            self.run_length_encode(buf, usize::from(width), pixel_bytes, swap)
        } else {
            self.write_pixels(buf, pixel_bytes, swap)
        }
    }
}

fn swap_red_blue(pixels: &mut [u8], pixel_bytes: usize) {
    for pixel in pixels.chunks_exact_mut(pixel_bytes) {
        pixel.swap(0, 2);
    }
}

impl<W: Write> ImageEncoder for TgaEncoder<W> {
    #[track_caller]
    fn write_image(
        self,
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
