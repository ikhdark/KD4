//! Encoding of AVIF images.
///
/// The [AVIF] specification defines an image derivative of the AV1 bitstream, an open video codec.
///
/// [AVIF]: https://aomediacodec.github.io/av1-avif/
use std::io::Write;

use crate::color::{FromColor, Luma, LumaA, Rgb, Rgba};
use crate::error::{
    EncodingError, ParameterError, ParameterErrorKind, UnsupportedError, UnsupportedErrorKind,
};
use crate::{ExtendedColorType, ImageEncoder, ImageFormat, Pixel};
use crate::{ImageError, ImageResult};

use ravif::{BitDepth, Encoder, Img, RGB8, RGBA8};
use rgb::AsPixels;

/// AVIF Encoder.
///
/// Writes one image into the chosen output.
pub struct AvifEncoder<W> {
    inner: W,
    encoder: Encoder<'static>,
}

/// An enumeration over supported AVIF color spaces
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ColorSpace {
    /// sRGB colorspace
    Srgb,
    /// Legacy name for the encoder's YCbCr mode, currently encoded with BT.601 coefficients.
    Bt709,
}

impl ColorSpace {
    fn to_ravif(self) -> ravif::ColorModel {
        match self {
            Self::Srgb => ravif::ColorModel::RGB,
            Self::Bt709 => ravif::ColorModel::YCbCr,
        }
    }
}

enum RgbColor<'buf> {
    Rgb8(Img<&'buf [RGB8]>),
    Rgba8(Img<&'buf [RGBA8]>),
}

impl<W: Write> AvifEncoder<W> {
    /// Create a new encoder that writes its output to `w`.
    pub fn new(w: W) -> Self {
        AvifEncoder::new_with_speed_quality(w, 4, 80) // `cavif` uses these defaults
    }

    /// Create a new encoder with a specified speed and quality that writes its output to `w`.
    /// `speed` accepts a value in the range 1-10, where 1 is the slowest and 10 is the fastest.
    /// Slower speeds generally yield better compression results.
    /// `quality` accepts a value in the range 1-100, where 1 is the worst and 100 is the best.
    pub fn new_with_speed_quality(w: W, speed: u8, quality: u8) -> Self {
        // Clamp quality and speed to range
        let quality = quality.clamp(1, 100);
        let speed = speed.clamp(1, 10);

        let encoder = Encoder::new()
            .with_quality(f32::from(quality))
            .with_alpha_quality(f32::from(quality))
            .with_speed(speed)
            .with_bit_depth(BitDepth::Eight);

        AvifEncoder { inner: w, encoder }
    }

    /// Encode with the specified `color_space`.
    pub fn with_colorspace(mut self, color_space: ColorSpace) -> Self {
        self.encoder = self
            .encoder
            .with_internal_color_model(color_space.to_ravif());
        self
    }

    /// Configures `rayon` thread pool size.
    /// The default `None` is to use all threads in the default `rayon` thread pool.
    pub fn with_num_threads(mut self, num_threads: Option<usize>) -> Self {
        self.encoder = self.encoder.with_num_threads(num_threads);
        self
    }
}

impl<W: Write> ImageEncoder for AvifEncoder<W> {
    /// Encode image data with the indicated color type.
    ///
    /// The encoder currently requires all data to be RGBA8, it will be converted internally if
    /// necessary. When data is suitably aligned, i.e. u16 channels to two bytes, then the
    /// conversion may be more efficient.
    #[track_caller]
    fn write_image(
        mut self,
        data: &[u8],
        width: u32,
        height: u32,
        color: ExtendedColorType,
    ) -> ImageResult<()> {
        let expected_buffer_len = color.buffer_size(width, height);
        assert_eq!(
            expected_buffer_len,
            data.len() as u64,
            "Invalid buffer length: expected {expected_buffer_len} got {} for {width}x{height} image",
            data.len(),
        );

        if width == 0 || height == 0 {
            return Err(ImageError::Parameter(ParameterError::from_kind(
                ParameterErrorKind::DimensionMismatch,
            )));
        }
        self.set_color(color);
        // `ravif` needs strongly typed data so let's convert. We can either use a temporarily
        // owned version in our own buffer or zero-copy if possible by using the input buffer.
        // This requires going through `rgb`.
        let mut fallback = vec![]; // This vector is used if we need to do a color conversion.
        let result = match Self::encode_as_img(&mut fallback, data, width, height, color)? {
            RgbColor::Rgb8(buffer) => self.encoder.encode_rgb(buffer),
            RgbColor::Rgba8(buffer) => self.encoder.encode_rgba(buffer),
        };
        let data = result.map_err(|err| {
            ImageError::Encoding(EncodingError::new(ImageFormat::Avif.into(), err))
        })?;
        self.inner.write_all(&data.avif_file)?;
        Ok(())
    }

    fn set_exif_metadata(&mut self, exif: Vec<u8>) -> Result<(), UnsupportedError> {
        let encoder = core::mem::replace(&mut self.encoder, Encoder::new());
        self.encoder = encoder.with_exif(exif);
        Ok(())
    }
}

impl<W: Write> AvifEncoder<W> {
    // Does not currently do anything. Mirrors behaviour of old config function.
    fn set_color(&mut self, _color: ExtendedColorType) {
        // self.config.color_space = ColorSpace::RGB;
    }

    fn encode_as_img<'buf>(
        fallback: &'buf mut Vec<u8>,
        data: &'buf [u8],
        width: u32,
        height: u32,
        color: ExtendedColorType,
    ) -> ImageResult<RgbColor<'buf>> {
        fn stage<P, Q>(buf: &mut Vec<u8>, pixels: impl ExactSizeIterator<Item = P>) -> ImageResult<()>
        where
            Q: Pixel<Subpixel = u8> + FromColor<P>,
            P: Pixel,
        {
            let len = pixels
                .len()
                .checked_mul(usize::from(Q::CHANNEL_COUNT))
                .ok_or_else(|| ImageError::Parameter(ParameterError::from_kind(
                    ParameterErrorKind::DimensionMismatch,
                )))?;
            buf.clear();
            buf.try_reserve_exact(len)?;
            let mut converted = Q::from_slice(&[0; 4][..usize::from(Q::CHANNEL_COUNT)]).to_owned();
            for pixel in pixels {
                converted.from_color(&pixel);
                buf.extend_from_slice(converted.channels());
            }
            Ok(())
        }

        fn stage_16<P, Q, const N: usize>(buf: &mut Vec<u8>, data: &[u8]) -> ImageResult<()>
        where
            P: Pixel<Subpixel = u16>,
            Q: Pixel<Subpixel = u8> + FromColor<P>,
        {
            if let Ok(aligned) = bytemuck::try_cast_slice::<_, u16>(data) {
                let pixels = aligned.as_chunks::<N>().0;
                stage::<P, Q>(buf, pixels.iter().map(|p| *P::from_slice(p)))
            } else {
                let pixels = data.as_chunks::<2>().0.as_chunks::<N>().0;
                stage::<P, Q>(buf, pixels.iter().map(|p| {
                    *P::from_slice(&p.map(u16::from_ne_bytes))
                }))
            }
        }

        // write_image checks nonzero dimensions and an exact input byte count.
        let rgb = |data: &'buf [u8]| {
            RgbColor::Rgb8(Img::new(data.as_pixels(), width as usize, height as usize))
        };
        let rgba = |data: &'buf [u8]| {
            RgbColor::Rgba8(Img::new(data.as_pixels(), width as usize, height as usize))
        };

        match color {
            ExtendedColorType::Rgb8 => Ok(rgb(data)),
            ExtendedColorType::Rgba8 => Ok(rgba(data)),
            ExtendedColorType::L8 => {
                stage::<_, Rgb<u8>>(fallback, data.iter().map(|&v| Luma([v])))?;
                Ok(rgb(fallback))
            }
            ExtendedColorType::La8 => {
                stage::<_, Rgba<u8>>(fallback, data.as_chunks::<2>().0.iter().copied().map(LumaA))?;
                Ok(rgba(fallback))
            }
            ExtendedColorType::L16 => {
                stage_16::<Luma<u16>, Rgb<u8>, 1>(fallback, data)?;
                Ok(rgb(fallback))
            }
            ExtendedColorType::La16 => {
                stage_16::<LumaA<u16>, Rgba<u8>, 2>(fallback, data)?;
                Ok(rgba(fallback))
            }
            ExtendedColorType::Rgb16 => {
                stage_16::<Rgb<u16>, Rgb<u8>, 3>(fallback, data)?;
                Ok(rgb(fallback))
            }
            ExtendedColorType::Rgba16 => {
                stage_16::<Rgba<u16>, Rgba<u8>, 4>(fallback, data)?;
                Ok(rgba(fallback))
            }
            // for cases we do not support at all?
            _ => Err(ImageError::Unsupported(
                UnsupportedError::from_format_and_kind(
                    ImageFormat::Avif.into(),
                    UnsupportedErrorKind::Color(color),
                ),
            )),
        }
    }
}

#[cfg(test)]
mod audit_tests {
    use super::*;

    #[test]
    fn avif_encoder_rejects_empty_images() {
        for (width, height) in [(0, 2), (2, 0), (0, 0)] {
            assert!(AvifEncoder::new(Vec::new())
                .write_image(&[], width, height, ExtendedColorType::L16)
                .is_err());
        }
    }

    #[test]
    fn avif_converted_inputs_stage_only_required_channels() {
        use crate::buffer::ConvertBuffer;
        use crate::ImageBuffer;

        let samples = [0u16, 1, 129, 257, 1023, 32768, 65404, 65535];
        #[repr(align(2))]
        struct Aligned([u8; 17]);
        let mut unaligned = Aligned([0; 17]);
        unaligned.0[1..].copy_from_slice(bytemuck::cast_slice(&samples));

        fn verify<P, Q>(color: ExtendedColorType, input: &[u16], unaligned: &[u8])
        where
            P: Pixel<Subpixel = u16> + 'static,
            Q: Pixel<Subpixel = u8> + FromColor<P>,
        {
            let width = 2;
            let height = 1;
            let sample_count = 2 * usize::from(P::CHANNEL_COUNT);
            let source = &input[..sample_count];
            let image = ImageBuffer::<P, _>::from_raw(width, height, source).unwrap();
            let expected: ImageBuffer<Q, Vec<u8>> = image.convert();
            let mut bitstreams = Vec::new();
            for data in [bytemuck::cast_slice(source), &unaligned[..2 * sample_count]] {
                let mut scratch = Vec::new();
                let staged =
                    AvifEncoder::<Vec<u8>>::encode_as_img(&mut scratch, data, width, height, color)
                        .unwrap();
                assert_eq!(matches!(staged, RgbColor::Rgba8(_)), Q::CHANNEL_COUNT == 4);
                assert_eq!(&scratch, expected.as_raw());

                let mut encoded = Vec::new();
                AvifEncoder::new(&mut encoded)
                    .with_num_threads(Some(1))
                    .write_image(data, width, height, color)
                    .unwrap();
                assert!(!encoded.is_empty());
                bitstreams.push(encoded);
            }
            assert_eq!(bitstreams[0], bitstreams[1]);
        }

        verify::<Luma<u16>, Rgb<u8>>(ExtendedColorType::L16, &samples, &unaligned.0[1..]);
        verify::<LumaA<u16>, Rgba<u8>>(ExtendedColorType::La16, &samples, &unaligned.0[1..]);
        verify::<Rgb<u16>, Rgb<u8>>(ExtendedColorType::Rgb16, &samples, &unaligned.0[1..]);
        verify::<Rgba<u16>, Rgba<u8>>(ExtendedColorType::Rgba16, &samples, &unaligned.0[1..]);

        let mut scratch = Vec::new();
        let staged = AvifEncoder::<Vec<u8>>::encode_as_img(
            &mut scratch, &[0, 193], 2, 1, ExtendedColorType::L8,
        ).unwrap();
        assert!(matches!(staged, RgbColor::Rgb8(_)));
        assert_eq!(scratch, [0, 0, 0, 193, 193, 193]);
    }

    #[test]
    fn avif_encoder_clamps_options_to_backend_range() {
        let mut out = Vec::new();
        let pixels = [80, 60, 40, 128].repeat(16);
        AvifEncoder::new_with_speed_quality(&mut out, 0, 0)
            .write_image(&pixels, 4, 4, ExtendedColorType::Rgba8)
            .unwrap();
        assert!(out.windows(4).any(|bytes| bytes == b"avif"));
    }
}
