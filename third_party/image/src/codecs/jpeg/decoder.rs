use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};

use zune_core::bytestream::ZByteIoError;
use zune_core::options::DecoderOptions;

use crate::color::ColorType;
use crate::error::{
    DecodingError, ImageError, ImageResult, LimitError, UnsupportedError, UnsupportedErrorKind,
};
use crate::metadata::Orientation;
use crate::{ImageDecoder, ImageFormat, Limits};

type ZuneColorSpace = zune_core::colorspace::ColorSpace;

/// JPEG decoder
pub struct JpegDecoder<R> {
    decoder: zune_jpeg::JpegDecoder<BufReader<RetryReader<R>>>,
    orig_color_space: ZuneColorSpace,
    width: u16,
    height: u16,
    orientation: Option<Orientation>,
}

// zune's standard reader adapter does not retry Interrupted. Keep the previous
// retry behavior for streaming reads, including the buffer's lookahead.
struct RetryReader<R>(R);

fn retry_interrupted<T>(mut operation: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match operation() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
}

impl<R: Read> Read for RetryReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        retry_interrupted(|| self.0.read(buf))
    }
}

impl<R: Seek> Seek for RetryReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        retry_interrupted(|| self.0.seek(pos))
    }
}

impl<R: BufRead + Seek> JpegDecoder<R> {
    /// Create a new decoder that decodes from the stream `r`.
    ///
    /// Parses the headers at the reader's current position and retains the reader
    /// for decoding the image, without loading the whole stream into memory.
    pub fn new(r: R) -> ImageResult<JpegDecoder<R>> {
        let options = DecoderOptions::default()
            .set_strict_mode(false)
            .set_max_width(usize::MAX)
            .set_max_height(usize::MAX);
        let mut decoder = zune_jpeg::JpegDecoder::new_with_options(
            BufReader::new(RetryReader(r)),
            options,
        );
        decoder.decode_headers().map_err(ImageError::from_jpeg)?;
        let (width, height) = decoder.dimensions().expect("headers were decoded");
        let orig_color_space = decoder.input_colorspace().expect("headers were decoded");

        // zune initializes the YCbCr-to-RGB converter when parsing the header.
        // Only unchanged RGB output uses it; native RGBA and luma are passed
        // through by zune without invoking that converter.
        decoder.set_options(options.jpeg_set_out_colorspace(to_supported_color_space(orig_color_space)));

        // JPEG can only express dimensions up to 65535x65535.
        Ok(JpegDecoder {
            decoder,
            orig_color_space,
            width: u16::try_from(width).unwrap(),
            height: u16::try_from(height).unwrap(),
            orientation: None,
        })
    }
}

impl<R: BufRead + Seek> ImageDecoder for JpegDecoder<R> {
    fn dimensions(&self) -> (u32, u32) {
        (u32::from(self.width), u32::from(self.height))
    }

    fn color_type(&self) -> ColorType {
        ColorType::from_jpeg(self.orig_color_space)
    }

    fn icc_profile(&mut self) -> ImageResult<Option<Vec<u8>>> {
        Ok(self.decoder.icc_profile())
    }

    fn exif_metadata(&mut self) -> ImageResult<Option<Vec<u8>>> {
        Ok(self.decoder.exif().cloned())
    }

    fn xmp_metadata(&mut self) -> ImageResult<Option<Vec<u8>>> {
        Ok(self.decoder.xmp().cloned())
    }

    fn iptc_metadata(&mut self) -> ImageResult<Option<Vec<u8>>> {
        Ok(self.decoder.iptc().cloned())
    }

    fn orientation(&mut self) -> ImageResult<Orientation> {
        Ok(*self.orientation.get_or_insert_with(|| {
            self.decoder
                .exif()
                .and_then(|exif| Orientation::from_exif_chunk(exif))
                .unwrap_or(Orientation::NoTransforms)
        }))
    }

    fn read_image(mut self, buf: &mut [u8]) -> ImageResult<()> {
        let advertised_len = self.total_bytes();
        let actual_len = buf.len() as u64;

        if actual_len != advertised_len {
            return Err(ImageError::Decoding(DecodingError::new(
                ImageFormat::Jpeg.into(),
                format!(
                    "Length of the decoded data {actual_len} \
                    doesn't match the advertised dimensions of the image \
                    that imply length {advertised_len}"
                ),
            )));
        }

        self.decoder.decode_into(buf).map_err(ImageError::from_jpeg)
    }

    fn set_limits(&mut self, limits: Limits) -> ImageResult<()> {
        limits.check_support(&crate::LimitSupport::default())?;
        let (width, height) = self.dimensions();
        limits.check_dimensions(width, height)
    }

    fn read_image_boxed(self: Box<Self>, buf: &mut [u8]) -> ImageResult<()> {
        (*self).read_image(buf)
    }
}

impl ColorType {
    fn from_jpeg(colorspace: ZuneColorSpace) -> ColorType {
        let colorspace = to_supported_color_space(colorspace);
        use zune_core::colorspace::ColorSpace::*;
        match colorspace {
            // As of zune-jpeg 0.3.13 the output is always 8-bit,
            // but support for 16-bit JPEG might be added in the future.
            RGB => ColorType::Rgb8,
            RGBA => ColorType::Rgba8,
            Luma => ColorType::L8,
            LumaA => ColorType::La8,
            // to_supported_color_space() doesn't return any of the other variants
            _ => unreachable!(),
        }
    }
}

fn to_supported_color_space(orig: ZuneColorSpace) -> ZuneColorSpace {
    use zune_core::colorspace::ColorSpace::*;
    match orig {
        RGB | RGBA | Luma | LumaA => orig,
        // the rest is not supported by `image` so it will be converted to RGB during decoding
        _ => RGB,
    }
}

impl ImageError {
    fn from_jpeg(err: zune_jpeg::errors::DecodeErrors) -> ImageError {
        use zune_jpeg::errors::DecodeErrors::*;
        match err {
            IoErrors(ZByteIoError::StdIoError(err)) => ImageError::IoError(err),
            Unsupported(desc) => ImageError::Unsupported(UnsupportedError::from_format_and_kind(
                ImageFormat::Jpeg.into(),
                UnsupportedErrorKind::GenericFeature(format!("{desc:?}")),
            )),
            LargeDimensions(_) => ImageError::Limits(LimitError::from_kind(
                crate::error::LimitErrorKind::DimensionError,
            )),
            err => ImageError::Decoding(DecodingError::new(ImageFormat::Jpeg.into(), err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn test_exif_orientation() {
        let data = crate::metadata::jpeg_with_test_orientation();
        let mut decoder = JpegDecoder::new(Cursor::new(data)).unwrap();
        assert_eq!(decoder.orientation().unwrap(), Orientation::FlipHorizontal);
    }
}
