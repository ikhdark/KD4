use std::fs::File;
use std::io::{self, BufRead, BufWriter, Seek, Write};
use std::mem::size_of;
use std::path::Path;

use crate::io::encoder::ImageEncoderBoxed;
use crate::{codecs::*, ExtendedColorType, ImageReader};

use crate::error::{
    ImageError, ImageFormatHint, ImageResult, LimitError, LimitErrorKind, ParameterError,
    ParameterErrorKind,
};
use crate::{DynamicImage, ImageDecoder, ImageFormat};

/// Create a new image from a Reader.
///
/// Assumes the reader is already buffered. For optimal performance,
/// consider wrapping the reader with a `BufReader::new()`.
///
/// Try [`ImageReader`] for more advanced uses.
pub fn load<R: BufRead + Seek>(r: R, format: ImageFormat) -> ImageResult<DynamicImage> {
    let mut reader = ImageReader::new(r);
    reader.set_format(format);
    reader.decode()
}

/// Saves the supplied buffer to a file at the path specified.
///
/// The image format is derived from the file extension. The buffer is assumed to have the correct
/// format according to the specified color type. This will lead to corrupted files if the buffer
/// contains malformed data.
pub fn save_buffer(
    path: impl AsRef<Path>,
    buf: &[u8],
    width: u32,
    height: u32,
    color: impl Into<ExtendedColorType>,
) -> ImageResult<()> {
    let format = ImageFormat::from_path(path.as_ref())?;
    save_buffer_with_format(path, buf, width, height, color, format)
}

/// Saves the supplied buffer to a file given the path and desired format.
///
/// The buffer is assumed to have the correct format according to the specified color type. This
/// will lead to corrupted files if the buffer contains malformed data.
pub fn save_buffer_with_format(
    path: impl AsRef<Path>,
    buf: &[u8],
    width: u32,
    height: u32,
    color: impl Into<ExtendedColorType>,
    format: ImageFormat,
) -> ImageResult<()> {
    save_with_encoder(path, format, |encoder| {
        encoder.write_image(buf, width, height, color.into())
    })
}

/// Open and finish a file that the library owns, unlike a caller-provided writer.
pub(crate) fn save_with_encoder(
    path: impl AsRef<Path>,
    format: ImageFormat,
    encode: impl for<'a> FnOnce(Box<dyn ImageEncoderBoxed + 'a>) -> ImageResult<()>,
) -> ImageResult<()> {
    if !format.writing_enabled() {
        return Err(unsupported_encoder(format));
    }
    encode_and_flush(BufWriter::new(File::create(path)?), format, encode)
}

fn encode_and_flush(
    mut writer: BufWriter<impl Write + Seek>,
    format: ImageFormat,
    encode: impl for<'a> FnOnce(Box<dyn ImageEncoderBoxed + 'a>) -> ImageResult<()>,
) -> ImageResult<()> {
    encode(encoder_for_format(format, &mut writer)?)?;
    writer.flush()?;
    Ok(())
}

/// Preserve expressible RGB color in an ICC-capable encoder, or return the
/// sample interpretation expected by an encoder without that support.
pub(crate) fn encode_color_target(
    encoder: &mut dyn ImageEncoderBoxed,
    format: ImageFormat,
    color: crate::metadata::Cicp,
    layout: ExtendedColorType,
    icc: Option<&[u8]>,
) -> Option<crate::metadata::Cicp> {
    use crate::metadata::Cicp;

    let target = match format {
        // These formats store linear, not transfer-encoded, RGB light.
        ImageFormat::OpenExr | ImageFormat::Hdr => Cicp::SRGB_LINEAR,
        _ => Cicp::SRGB,
    };
    if target == color && icc.is_none() {
        return None;
    }
    if matches!(
        layout,
        ExtendedColorType::Rgb8
            | ExtendedColorType::Rgba8
            | ExtendedColorType::Rgb16
            | ExtendedColorType::Rgba16
            | ExtendedColorType::Rgb32F
            | ExtendedColorType::Rgba32F
    ) {
        if let Some(profile) = icc.map(<[u8]>::to_vec).or_else(|| color.rgb_icc_profile()) {
            if encoder.set_icc_profile(profile).is_ok() {
                return None;
            }
        }
    }
    Some(target)
}

fn unsupported_encoder(format: ImageFormat) -> ImageError {
    ImageError::Unsupported(ImageFormatHint::Exact(format).into())
}

pub(crate) fn encoder_for_format<'a, W: Write + Seek>(
    format: ImageFormat,
    buffered_write: &'a mut W,
) -> ImageResult<Box<dyn ImageEncoderBoxed + 'a>> {
    Ok(match format {
        #[cfg(feature = "png")]
        ImageFormat::Png => Box::new(png::PngEncoder::new(buffered_write)),
        #[cfg(feature = "jpeg")]
        ImageFormat::Jpeg => Box::new(jpeg::JpegEncoder::new(buffered_write)),
        #[cfg(feature = "pnm")]
        ImageFormat::Pnm => Box::new(pnm::PnmEncoder::new(buffered_write)),
        #[cfg(feature = "gif")]
        ImageFormat::Gif => Box::new(gif::GifEncoder::new(buffered_write)),
        #[cfg(feature = "ico")]
        ImageFormat::Ico => Box::new(ico::IcoEncoder::new(buffered_write)),
        #[cfg(feature = "bmp")]
        ImageFormat::Bmp => Box::new(bmp::BmpEncoder::new(buffered_write)),
        #[cfg(feature = "ff")]
        ImageFormat::Farbfeld => Box::new(farbfeld::FarbfeldEncoder::new(buffered_write)),
        #[cfg(feature = "tga")]
        ImageFormat::Tga => Box::new(tga::TgaEncoder::new(buffered_write)),
        #[cfg(feature = "exr")]
        ImageFormat::OpenExr => Box::new(openexr::OpenExrEncoder::new(buffered_write)),
        #[cfg(feature = "tiff")]
        ImageFormat::Tiff => Box::new(tiff::TiffEncoder::new(buffered_write)),
        #[cfg(feature = "avif")]
        ImageFormat::Avif => Box::new(avif::AvifEncoder::new(buffered_write)),
        #[cfg(feature = "qoi")]
        ImageFormat::Qoi => Box::new(qoi::QoiEncoder::new(buffered_write)),
        #[cfg(feature = "webp")]
        ImageFormat::WebP => Box::new(webp::WebPEncoder::new_lossless(buffered_write)),
        #[cfg(feature = "hdr")]
        ImageFormat::Hdr => Box::new(hdr::HdrEncoder::new(buffered_write)),
        _ => return Err(unsupported_encoder(format)),
    })
}

static MAGIC_BYTES: &[(&[u8], &[u8], ImageFormat)] = &[
    (b"\x89PNG\r\n\x1a\n", b"", ImageFormat::Png),
    (&[0xff, 0xd8, 0xff], b"", ImageFormat::Jpeg),
    (b"GIF89a", b"", ImageFormat::Gif),
    (b"GIF87a", b"", ImageFormat::Gif),
    (
        b"RIFF\0\0\0\0WEBP",
        b"\xFF\xFF\xFF\xFF\0\0\0\0",
        ImageFormat::WebP,
    ),
    (b"MM\x00*", b"", ImageFormat::Tiff),
    (b"II*\x00", b"", ImageFormat::Tiff),
    (b"MM\x00+\x00\x08\x00\x00", b"", ImageFormat::Tiff),
    (b"II+\x00\x08\x00\x00\x00", b"", ImageFormat::Tiff),
    (b"DDS ", b"", ImageFormat::Dds),
    (b"BM", b"", ImageFormat::Bmp),
    (&[0, 0, 1, 0], b"", ImageFormat::Ico),
    (b"#?RADIANCE", b"", ImageFormat::Hdr),
    (&[0x76, 0x2f, 0x31, 0x01], b"", ImageFormat::OpenExr), // = &exr::meta::magic_number::BYTES
    (b"qoif", b"", ImageFormat::Qoi),
    (b"P1", b"", ImageFormat::Pnm),
    (b"P2", b"", ImageFormat::Pnm),
    (b"P3", b"", ImageFormat::Pnm),
    (b"P4", b"", ImageFormat::Pnm),
    (b"P5", b"", ImageFormat::Pnm),
    (b"P6", b"", ImageFormat::Pnm),
    (b"P7", b"", ImageFormat::Pnm),
    (b"farbfeld", b"", ImageFormat::Farbfeld),
];

/// Guess image format from memory block
///
/// Makes an educated guess about the image format based on the Magic Bytes at the beginning.
/// TGA is not supported by this function.
/// This is not to be trusted on the validity of the whole memory block
pub fn guess_format(buffer: &[u8]) -> ImageResult<ImageFormat> {
    match guess_format_impl(buffer) {
        Some(format) => Ok(format),
        None => Err(ImageError::Unsupported(ImageFormatHint::Unknown.into())),
    }
}

pub(crate) fn guess_format_impl(buffer: &[u8]) -> Option<ImageFormat> {
    MAGIC_BYTES
        .iter()
        .find(|(signature, mask, _)| crate::hooks::signature_matches(buffer, signature, mask))
        .map(|(_, _, format)| *format)
        .or_else(|| avif_brand_matches(buffer).then_some(ImageFormat::Avif))
}

/// Upper bound for file-type metadata inspected by content guessing.
const MAX_AVIF_FILE_TYPE_LOOKAHEAD: u64 = 4096;

fn avif_file_type_layout(prefix: &[u8]) -> Option<(usize, usize)> {
    if prefix.get(4..8)? != b"ftyp" {
        return None;
    }
    let (size, header_len) = match u32::from_be_bytes(prefix.get(..4)?.try_into().ok()?) {
        0 => return None, // A file-type box cannot occupy the remainder of an AVIF file.
        1 => (u64::from_be_bytes(prefix.get(8..16)?.try_into().ok()?), 16),
        size => (u64::from(size), 8),
    };
    let body_size = size.checked_sub(header_len as u64)?;
    if body_size < 8 || body_size % 4 != 0 {
        return None;
    }
    Some((header_len, size.min(MAX_AVIF_FILE_TYPE_LOOKAHEAD) as usize))
}

pub(crate) fn avif_format_lookahead(prefix: &[u8]) -> Option<usize> {
    avif_file_type_layout(prefix).map(|(_, end)| end)
}

fn avif_brand_matches(prefix: &[u8]) -> bool {
    let Some((header_len, end)) = avif_file_type_layout(prefix) else {
        return false;
    };
    let Some(brands) = prefix.get(header_len..prefix.len().min(end)) else {
        return false;
    };
    // Skip minor_version; only recognize the still-image brand understood by
    // the decoder. An avis file may need a sequence decoder.
    brands.get(..4) == Some(b"avif")
        || brands
            .get(8..)
            .is_some_and(|compatible| compatible.chunks_exact(4).any(|brand| brand == b"avif"))
}

/// Decodes a specific region of the image, represented by the rectangle
/// starting from ```x``` and ```y``` and having ```length``` and ```width```
#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn load_rect<D, F1, F2, E>(
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    buf: &mut [u8],
    row_pitch: usize,
    decoder: &mut D,
    scanline_bytes: usize,
    mut seek_scanline: F1,
    mut read_scanline: F2,
) -> ImageResult<()>
where
    D: ImageDecoder,
    F1: FnMut(&mut D, u64) -> io::Result<()>,
    F2: FnMut(&mut D, &mut [u8]) -> Result<(), E>,
    ImageError: From<E>,
{
    let (x, y, width, height) = (
        u64::from(x),
        u64::from(y),
        u64::from(width),
        u64::from(height),
    );
    let dimensions = decoder.dimensions();
    let dimension_error =
        || ImageError::Parameter(ParameterError::from_kind(ParameterErrorKind::DimensionMismatch));
    let extent_error =
        || ImageError::Limits(LimitError::from_kind(LimitErrorKind::InsufficientMemory));
    if width == 0
        || height == 0
        || x + width > u64::from(dimensions.0)
        || y + height > u64::from(dimensions.1)
        || scanline_bytes == 0
    {
        return Err(dimension_error());
    }

    let bytes_per_pixel = u64::from(decoder.color_type().bytes_per_pixel());
    let row_bytes = bytes_per_pixel * u64::from(dimensions.0);
    let start_in_row = x * bytes_per_pixel;
    let end_in_row = (x + width) * bytes_per_pixel;
    let scanline_bytes = u64::try_from(scanline_bytes).map_err(|_| extent_error())?;
    let output_row = usize::try_from(width * bytes_per_pixel).map_err(|_| extent_error())?;
    if row_pitch < output_row {
        return Err(dimension_error());
    }
    let height = usize::try_from(height).map_err(|_| extent_error())?;
    let output_extent = (height - 1)
        .checked_mul(row_pitch)
        .and_then(|last| last.checked_add(output_row))
        .ok_or_else(extent_error)?;
    if buf.len() < output_extent {
        return Err(dimension_error());
    }
    let last_end = (y + (height - 1) as u64)
        .checked_mul(row_bytes)
        .and_then(|offset| offset.checked_add(end_in_row))
        .ok_or_else(extent_error)?;

    let mut current_scanline = 0;
    let mut tmp = Vec::new();
    let mut tmp_scanline = None;

    {
        // Read a range of the image starting from byte number `start` and continuing until byte
        // number `end`. Updates `current_scanline` and `bytes_read` appropriately.
        let mut read_image_range =
            |mut start: u64, end: u64, mut output: &mut [u8]| -> ImageResult<()> {
                // If the first scanline we need is already stored in the temporary buffer, then handle
                // it first.
                let target_scanline = start / scanline_bytes;
                if tmp_scanline == Some(target_scanline) {
                    let position = target_scanline * scanline_bytes;
                    let offset = start.saturating_sub(position);
                    let len = (end - start)
                        .min(scanline_bytes - offset)
                        .min(end - position);

                    output
                        .write_all(&tmp[offset as usize..][..len as usize])
                        .unwrap();
                    start += len;

                    if start == end {
                        return Ok(());
                    }
                }

                let target_scanline = start / scanline_bytes;
                if target_scanline != current_scanline {
                    seek_scanline(decoder, target_scanline)?;
                    current_scanline = target_scanline;
                }

                let mut position = current_scanline * scanline_bytes;
                while position < end {
                    if position >= start && end - position >= scanline_bytes {
                        read_scanline(decoder, &mut output[..(scanline_bytes as usize)])?;
                        output = &mut output[scanline_bytes as usize..];
                    } else {
                        tmp.resize(scanline_bytes as usize, 0u8);
                        read_scanline(decoder, &mut tmp)?;
                        tmp_scanline = Some(current_scanline);

                        let offset = start.saturating_sub(position);
                        let len = (end - start)
                            .min(scanline_bytes - offset)
                            .min(end - position);

                        output
                            .write_all(&tmp[offset as usize..][..len as usize])
                            .unwrap();
                    }

                    current_scanline += 1;
                    if end - position <= scanline_bytes {
                        break;
                    }
                    position += scanline_bytes;
                }
                Ok(())
            };

        if x == 0 && width == u64::from(dimensions.0) && row_pitch == output_row {
            read_image_range(y * row_bytes, last_end, &mut buf[..output_extent])?;
        } else {
            for row in 0..height {
                let output_start = row * row_pitch;
                let offset = (y + row as u64) * row_bytes;
                read_image_range(
                    offset + start_in_row,
                    offset + end_in_row,
                    &mut buf[output_start..output_start + output_row],
                )?;
            }
        }
    }

    // Seek back to the start
    Ok(seek_scanline(decoder, 0)?)
}

/// Reads all of the bytes of a decoder into a Vec<T>. No particular alignment
/// of the output buffer is guaranteed.
///
/// Returns a limits error if the output vector cannot be allocated.
pub(crate) fn decoder_to_vec<T>(decoder: impl ImageDecoder) -> ImageResult<Vec<T>>
where
    T: crate::traits::Primitive + bytemuck::Pod,
{
    let memory_limit =
        || ImageError::Limits(LimitError::from_kind(LimitErrorKind::InsufficientMemory));
    let total_bytes = usize::try_from(decoder.total_bytes()).map_err(|_| memory_limit())?;
    if total_bytes > isize::MAX as usize {
        return Err(memory_limit());
    }

    let len = total_bytes / size_of::<T>();
    let mut buf = Vec::new();
    buf.try_reserve_exact(len).map_err(|_| memory_limit())?;
    buf.resize(len, num_traits::Zero::zero());
    decoder.read_image(bytemuck::cast_slice_mut(buf.as_mut_slice()))?;
    Ok(buf)
}
