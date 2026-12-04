//! Encoding of PNM Images
use std::fmt;
use std::io;
use std::io::Write;

use super::AutoBreak;
use super::{ArbitraryHeader, ArbitraryTuplType, BitmapHeader, GraymapHeader, PixmapHeader};
use super::{HeaderRecord, PnmHeader, PnmSubtype, SampleEncoding};

use crate::color::ExtendedColorType;
use crate::error::{
    ImageError, ImageResult, ParameterError, ParameterErrorKind, UnsupportedError,
    UnsupportedErrorKind,
};
use crate::{ImageEncoder, ImageFormat};

enum HeaderStrategy {
    Dynamic,
    Subtype(PnmSubtype),
    Chosen(PnmHeader),
}

#[derive(Clone, Copy)]
pub enum FlatSamples<'a> {
    U8(&'a [u8]),
    U16(&'a [u16]),
}

#[derive(Clone, Copy)]
enum Samples<'a> {
    U8(&'a [u8]),
    U16(&'a [u16]),
    NativeU16(&'a [[u8; 2]]),
    Packed {
        bytes: &'a [u8],
        row_samples: usize,
        stride: usize,
        len: usize,
    },
}

/// Encodes images to any of the `pnm` image formats.
pub struct PnmEncoder<W: Write> {
    writer: W,
    header: HeaderStrategy,
}

/// Encapsulate the checking system in the type system. Non of the fields are actually accessed
/// but requiring them forces us to validly construct the struct anyways.
struct CheckedImageBuffer<'a> {
    _image: Samples<'a>,
    _width: u32,
    _height: u32,
    _color: ExtendedColorType,
}

// Check the header against the buffer. Each struct produces the next after a check.
struct UncheckedHeader<'a> {
    header: &'a PnmHeader,
}

struct CheckedDimensions<'a> {
    unchecked: UncheckedHeader<'a>,
    width: u32,
    height: u32,
}

struct CheckedHeaderColor<'a> {
    dimensions: CheckedDimensions<'a>,
    color: ExtendedColorType,
}

struct CheckedHeader<'a> {
    color: CheckedHeaderColor<'a>,
    encoding: TupleEncoding<'a>,
    _image: CheckedImageBuffer<'a>,
}

enum TupleEncoding<'a> {
    PbmBits { samples: Samples<'a>, width: u32 },
    Ascii { samples: Samples<'a>, bitmap: bool },
    Bytes { samples: Samples<'a>, wide: bool },
}

impl<W: Write> PnmEncoder<W> {
    /// Create new `PnmEncoder` from the `writer`.
    ///
    /// The encoded images will have some `pnm` format. If more control over the image type is
    /// required, use either one of `with_subtype` or `with_header`. For more information on the
    /// behaviour, see `with_dynamic_header`.
    pub fn new(writer: W) -> Self {
        PnmEncoder {
            writer,
            header: HeaderStrategy::Dynamic,
        }
    }

    /// Encode a specific pnm subtype image.
    ///
    /// The magic number and encoding type will be chosen as provided while the rest of the header
    /// data will be generated dynamically. Trying to encode incompatible images (e.g. encoding an
    /// RGB image as Graymap) will result in an error.
    ///
    /// This will overwrite the effect of earlier calls to `with_header` and `with_dynamic_header`.
    pub fn with_subtype(self, subtype: PnmSubtype) -> Self {
        PnmEncoder {
            writer: self.writer,
            header: HeaderStrategy::Subtype(subtype),
        }
    }

    /// Enforce the use of a chosen header.
    ///
    /// While this option gives the most control over the actual written data, the encoding process
    /// will error in case the header data and image parameters do not agree. It is the users
    /// obligation to ensure that the width and height are set accordingly, for example.
    ///
    /// This option controls the header, not a byte-for-byte round trip. Decoding may
    /// normalize samples to the full range of the output type and does not retain
    /// the source header or ASCII raster formatting. Pass samples in the selected
    /// header's range; the encoder does not undo normalization.
    ///
    /// This will overwrite the effect of earlier calls to `with_subtype` and `with_dynamic_header`.
    pub fn with_header(self, header: PnmHeader) -> Self {
        PnmEncoder {
            writer: self.writer,
            header: HeaderStrategy::Chosen(header),
        }
    }

    /// Create the header dynamically for each image.
    ///
    /// This is the default option upon creation of the encoder. With this, most images should be
    /// encodable but the specific format chosen is out of the users control. The pnm subtype is
    /// chosen arbitrarily by the library.
    ///
    /// This will overwrite the effect of earlier calls to `with_subtype` and `with_header`.
    pub fn with_dynamic_header(self) -> Self {
        PnmEncoder {
            writer: self.writer,
            header: HeaderStrategy::Dynamic,
        }
    }

    /// Encode an image whose samples are represented as a sequence of `u8` or `u16` data.
    ///
    /// For 16-bit color types, byte slices contain native-endian sample pairs.
    /// A `u16` slice supplies the sample values directly. The color type and the
    /// header's MAXVAL constrain the values; MAXVAL controls the binary raster width.
    ///
    /// In this method, L1 and La1 samples are unpacked (one element, 0 or 1, per
    /// channel), unlike the packed buffer accepted by [`ImageEncoder::write_image`].
    /// PBM interprets 0 as black and 1 as white in the input samples.
    /// Some `pnm` subtypes are incompatible with some color options.
    pub fn encode<'s, S>(
        &mut self,
        image: S,
        width: u32,
        height: u32,
        color: ExtendedColorType,
    ) -> ImageResult<()>
    where
        S: Into<FlatSamples<'s>>,
    {
        let image = match (image.into(), color) {
            (
                FlatSamples::U8(samples),
                ExtendedColorType::L16
                | ExtendedColorType::La16
                | ExtendedColorType::Rgb16
                | ExtendedColorType::Rgba16,
            ) => {
                let (pairs, remainder) = samples.as_chunks::<2>();
                if !remainder.is_empty() {
                    return Err(dimension_mismatch());
                }
                Samples::NativeU16(pairs)
            }
            (FlatSamples::U8(samples), _) => Samples::U8(samples),
            (FlatSamples::U16(samples), _) => Samples::U16(samples),
        };

        self.encode_impl(image, width, height, color)
    }

    /// Encode an image whose samples are already interpreted correctly.
    fn encode_impl(
        &mut self,
        samples: Samples<'_>,
        width: u32,
        height: u32,
        color: ExtendedColorType,
    ) -> ImageResult<()> {
        match self.header {
            HeaderStrategy::Dynamic => self.write_dynamic_header(samples, width, height, color),
            HeaderStrategy::Subtype(subtype) => {
                self.write_subtyped_header(subtype, samples, width, height, color)
            }
            HeaderStrategy::Chosen(ref header) => {
                Self::write_with_header(&mut self.writer, header, samples, width, height, color)
            }
        }
    }

    /// Choose any valid pnm format that the image can be expressed in and write its header.
    ///
    /// Returns how the body should be written if successful.
    fn write_dynamic_header(
        &mut self,
        image: Samples<'_>,
        width: u32,
        height: u32,
        color: ExtendedColorType,
    ) -> ImageResult<()> {
        let depth = u32::from(color.channel_count());
        let (maxval, tupltype) = match color {
            ExtendedColorType::L1 => (1, ArbitraryTuplType::BlackAndWhite),
            ExtendedColorType::L8 => (0xff, ArbitraryTuplType::Grayscale),
            ExtendedColorType::L16 => (0xffff, ArbitraryTuplType::Grayscale),
            ExtendedColorType::La1 => (1, ArbitraryTuplType::BlackAndWhiteAlpha),
            ExtendedColorType::La8 => (0xff, ArbitraryTuplType::GrayscaleAlpha),
            ExtendedColorType::La16 => (0xffff, ArbitraryTuplType::GrayscaleAlpha),
            ExtendedColorType::Rgb8 => (0xff, ArbitraryTuplType::RGB),
            ExtendedColorType::Rgb16 => (0xffff, ArbitraryTuplType::RGB),
            ExtendedColorType::Rgba8 => (0xff, ArbitraryTuplType::RGBAlpha),
            ExtendedColorType::Rgba16 => (0xffff, ArbitraryTuplType::RGBAlpha),
            _ => {
                return Err(ImageError::Unsupported(
                    UnsupportedError::from_format_and_kind(
                        ImageFormat::Pnm.into(),
                        UnsupportedErrorKind::Color(color),
                    ),
                ))
            }
        };

        let header = PnmHeader {
            decoded: HeaderRecord::Arbitrary(ArbitraryHeader {
                width,
                height,
                depth,
                maxval,
                tupltype: Some(tupltype),
            }),
            encoded: None,
        };

        Self::write_with_header(&mut self.writer, &header, image, width, height, color)
    }

    /// Try to encode the image with the chosen format, give its corresponding pixel encoding type.
    fn write_subtyped_header(
        &mut self,
        subtype: PnmSubtype,
        image: Samples<'_>,
        width: u32,
        height: u32,
        color: ExtendedColorType,
    ) -> ImageResult<()> {
        let header = match (subtype, color) {
            (PnmSubtype::ArbitraryMap, color) => {
                return self.write_dynamic_header(image, width, height, color)
            }
            (PnmSubtype::Pixmap(encoding), ExtendedColorType::Rgb8 | ExtendedColorType::Rgb16) => {
                PnmHeader {
                    decoded: HeaderRecord::Pixmap(PixmapHeader {
                        encoding,
                        width,
                        height,
                        maxval: if color == ExtendedColorType::Rgb8 {
                            255
                        } else {
                            65535
                        },
                    }),
                    encoded: None,
                }
            }
            (PnmSubtype::Graymap(encoding), ExtendedColorType::L8 | ExtendedColorType::L16) => {
                PnmHeader {
                    decoded: HeaderRecord::Graymap(GraymapHeader {
                        encoding,
                        width,
                        height,
                        maxwhite: if color == ExtendedColorType::L8 {
                            255
                        } else {
                            65535
                        },
                    }),
                    encoded: None,
                }
            }
            (PnmSubtype::Bitmap(encoding), ExtendedColorType::L8 | ExtendedColorType::L1) => {
                PnmHeader {
                    decoded: HeaderRecord::Bitmap(BitmapHeader {
                        encoding,
                        height,
                        width,
                    }),
                    encoded: None,
                }
            }
            (_, _) => {
                return Err(ImageError::Unsupported(
                    UnsupportedError::from_format_and_kind(
                        ImageFormat::Pnm.into(),
                        UnsupportedErrorKind::Color(color),
                    ),
                ))
            }
        };

        Self::write_with_header(&mut self.writer, &header, image, width, height, color)
    }

    /// Try to encode the image with the chosen header, checking if values are correct.
    ///
    /// Returns how the body should be written if successful.
    fn write_with_header(
        writer: &mut dyn Write,
        header: &PnmHeader,
        image: Samples<'_>,
        width: u32,
        height: u32,
        color: ExtendedColorType,
    ) -> ImageResult<()> {
        let unchecked = UncheckedHeader { header };

        unchecked
            .check_header_dimensions(width, height)?
            .check_header_color(color)?
            .check_sample_values(image)?
            .write_header(writer)?
            .write_image(writer)
    }
}

impl<W: Write> ImageEncoder for PnmEncoder<W> {
    #[track_caller]
    fn write_image(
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

        if matches!(color_type, ExtendedColorType::L1 | ExtendedColorType::La1) {
            let row_samples = (width as usize)
                .checked_mul(usize::from(color_type.channel_count()))
                .ok_or_else(dimension_mismatch)?;
            let len = row_samples
                .checked_mul(height as usize)
                .ok_or_else(dimension_mismatch)?;
            let image = Samples::Packed {
                bytes: buf,
                row_samples,
                stride: row_samples.div_ceil(8),
                len,
            };
            self.encode_impl(image, width, height, color_type)
        } else {
            self.encode(buf, width, height, color_type)
        }
    }
}

fn dimension_mismatch() -> ImageError {
    ImageError::Parameter(ParameterError::from_kind(
        ParameterErrorKind::DimensionMismatch,
    ))
}

fn invalid_header(message: impl Into<String>) -> ImageError {
    ImageError::Parameter(ParameterError::from_kind(ParameterErrorKind::Generic(
        message.into(),
    )))
}

impl<'a> CheckedImageBuffer<'a> {
    fn check(
        image: Samples<'a>,
        width: u32,
        height: u32,
        color: ExtendedColorType,
    ) -> ImageResult<CheckedImageBuffer<'a>> {
        let components = color.channel_count() as usize;
        let uwidth = width as usize;
        let uheight = height as usize;
        let expected_len = components
            .checked_mul(uwidth)
            .and_then(|v| v.checked_mul(uheight));
        if Some(image.len()) != expected_len {
            // Image buffer does not correspond to size and colour.
            return Err(dimension_mismatch());
        }
        Ok(CheckedImageBuffer {
            _image: image,
            _width: width,
            _height: height,
            _color: color,
        })
    }
}

impl<'a> UncheckedHeader<'a> {
    fn check_header_dimensions(
        self,
        width: u32,
        height: u32,
    ) -> ImageResult<CheckedDimensions<'a>> {
        if width == 0
            || height == 0
            || self.header.width() != width
            || self.header.height() != height
        {
            return Err(dimension_mismatch());
        }

        Ok(CheckedDimensions {
            unchecked: self,
            width,
            height,
        })
    }
}

impl<'a> CheckedDimensions<'a> {
    // Check color compatibility with the header. This will only error when we are certain that
    // the combination is bogus (e.g. combining Pixmap and Palette) but allows uncertain
    // combinations (basically a ArbitraryTuplType::Custom with any color of fitting depth).
    fn check_header_color(self, color: ExtendedColorType) -> ImageResult<CheckedHeaderColor<'a>> {
        let components = u32::from(color.channel_count());
        let maxval = self.unchecked.header.maximal_sample();
        if !(1..=65535).contains(&maxval) {
            return Err(invalid_header("PNM MAXVAL must be between 1 and 65535"));
        }

        match *self.unchecked.header {
            PnmHeader {
                decoded: HeaderRecord::Bitmap(_),
                ..
            } => match color {
                ExtendedColorType::L1 | ExtendedColorType::L8 | ExtendedColorType::L16 => (),
                _ => {
                    return Err(ImageError::Parameter(ParameterError::from_kind(
                        ParameterErrorKind::Generic(
                            "PBM format only support luma color types".to_owned(),
                        ),
                    )))
                }
            },
            PnmHeader {
                decoded: HeaderRecord::Graymap(_),
                ..
            } => match color {
                ExtendedColorType::L1 | ExtendedColorType::L8 | ExtendedColorType::L16 => (),
                _ => {
                    return Err(ImageError::Parameter(ParameterError::from_kind(
                        ParameterErrorKind::Generic(
                            "PGM format only support luma color types".to_owned(),
                        ),
                    )))
                }
            },
            PnmHeader {
                decoded: HeaderRecord::Pixmap(_),
                ..
            } => match color {
                ExtendedColorType::Rgb8 | ExtendedColorType::Rgb16 => (),
                _ => {
                    return Err(ImageError::Parameter(ParameterError::from_kind(
                        ParameterErrorKind::Generic(
                            "PPM format only supports RGB color types".to_owned(),
                        ),
                    )))
                }
            },
            PnmHeader {
                decoded:
                    HeaderRecord::Arbitrary(ArbitraryHeader {
                        depth,
                        ref tupltype,
                        ..
                    }),
                ..
            } => {
                if depth == 0 || depth != components {
                    return Err(invalid_header(format!(
                        "Depth mismatch: header {depth} vs. color {components}"
                    )));
                }
                if matches!(
                    tupltype,
                    Some(ArbitraryTuplType::BlackAndWhite | ArbitraryTuplType::BlackAndWhiteAlpha)
                ) && maxval != 1
                {
                    return Err(invalid_header(
                        "PAM black-and-white tuples require MAXVAL of 1",
                    ));
                }

                use ArbitraryTuplType as Tuple;
                use ExtendedColorType as Color;
                match (tupltype, color) {
                    (Some(Tuple::BlackAndWhite), Color::L1)
                    | (Some(Tuple::BlackAndWhiteAlpha), Color::La1 | Color::La8)
                    | (Some(Tuple::Grayscale), Color::L1 | Color::L8 | Color::L16)
                    | (Some(Tuple::GrayscaleAlpha), Color::La8 | Color::La16)
                    | (Some(Tuple::RGB), Color::Rgb8 | Color::Rgb16)
                    | (Some(Tuple::RGBAlpha), Color::Rgba8 | Color::Rgba16)
                    | (None | Some(Tuple::Custom(_)), _) => (),
                    _ => return Err(invalid_header("Invalid color type for selected PAM tuple")),
                }
            }
        }

        Ok(CheckedHeaderColor {
            dimensions: self,
            color,
        })
    }
}

impl<'a> CheckedHeaderColor<'a> {
    fn check_sample_values(self, samples: Samples<'a>) -> ImageResult<CheckedHeader<'a>> {
        let header = self.dimensions.unchecked.header;
        let header_maxval = header.maximal_sample();
        let image = CheckedImageBuffer::check(
            samples,
            self.dimensions.width,
            self.dimensions.height,
            self.color,
        )?;

        let max_sample = match self.color {
            ExtendedColorType::Unknown(n) if n <= 16 => (1 << n) - 1,
            ExtendedColorType::L1 | ExtendedColorType::La1 => 1,
            ExtendedColorType::L8
            | ExtendedColorType::La8
            | ExtendedColorType::Rgb8
            | ExtendedColorType::Rgba8
            | ExtendedColorType::Bgr8
            | ExtendedColorType::Bgra8 => 0xff,
            ExtendedColorType::L16
            | ExtendedColorType::La16
            | ExtendedColorType::Rgb16
            | ExtendedColorType::Rgba16 => 0xffff,
            _ => {
                // Unsupported target color type.
                return Err(ImageError::Unsupported(
                    UnsupportedError::from_format_and_kind(
                        ImageFormat::Pnm.into(),
                        UnsupportedErrorKind::Color(self.color),
                    ),
                ));
            }
        };

        let allowed = header_maxval.min(max_sample);
        if allowed < samples.storage_max()
            && !samples.iter().all(|value| u32::from(value) <= allowed)
        {
            return Err(ImageError::Unsupported(
                UnsupportedError::from_format_and_kind(
                    ImageFormat::Pnm.into(),
                    UnsupportedErrorKind::GenericFeature(
                        "Sample value exceeds the color type or header range".to_owned(),
                    ),
                ),
            ));
        }

        let encoding = samples.encoding_for(&header.decoded, header_maxval);

        Ok(CheckedHeader {
            color: self,
            encoding,
            _image: image,
        })
    }
}

impl<'a> CheckedHeader<'a> {
    fn write_header(self, writer: &mut dyn Write) -> ImageResult<TupleEncoding<'a>> {
        self.header().write(writer)?;
        Ok(self.encoding)
    }

    fn header(&self) -> &PnmHeader {
        self.color.dimensions.unchecked.header
    }
}

struct SampleWriter<'a>(&'a mut dyn Write);

impl SampleWriter<'_> {
    fn write_samples_ascii<V>(self, samples: V) -> io::Result<()>
    where
        V: Iterator,
        V::Item: fmt::Display,
    {
        let mut auto_break_writer = AutoBreak::new(self.0, 70)?;
        for value in samples {
            write!(auto_break_writer, "{value} ")?;
        }
        auto_break_writer.flush()
    }

    fn write_pbm_bits(
        self,
        mut samples: impl ExactSizeIterator<Item = u16>,
        width: u32,
    ) -> io::Result<()> {
        let width = width as usize;
        let line_width = width.div_ceil(8);
        let height = samples.len() / width;
        let mut buffer = [0; 8192];
        let mut buffered = 0;
        for _ in 0..height {
            for byte_index in 0..line_width {
                let bits = (width - byte_index * 8).min(8);
                let mut byte = 0;
                for bit in 0..bits {
                    // Black is 1 in PBM; row padding stays zero.
                    if samples.next() == Some(0) {
                        byte |= 0x80 >> bit;
                    }
                }
                buffer[buffered] = byte;
                buffered += 1;
                if buffered == buffer.len() {
                    self.0.write_all(&buffer)?;
                    buffered = 0;
                }
            }
        }
        self.0.write_all(&buffer[..buffered])?;
        self.0.flush()
    }

    fn write_binary(
        self,
        mut samples: impl ExactSizeIterator<Item = u16>,
        wide: bool,
    ) -> io::Result<()> {
        let mut buffer = [0; 8192];
        let stride = if wide { 2 } else { 1 };
        while samples.len() > 0 {
            let len = samples.len().min(buffer.len() / stride) * stride;
            if wide {
                for (dst, sample) in buffer[..len]
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(&mut samples)
                {
                    *dst = sample.to_be_bytes();
                }
            } else {
                for (dst, sample) in buffer[..len].iter_mut().zip(&mut samples) {
                    *dst = sample as u8;
                }
            }
            self.0.write_all(&buffer[..len])?;
        }
        Ok(())
    }
}

impl<'a> Samples<'a> {
    fn len(self) -> usize {
        match self {
            Samples::U8(arr) => arr.len(),
            Samples::U16(arr) => arr.len(),
            Samples::NativeU16(arr) => arr.len(),
            Samples::Packed { len, .. } => len,
        }
    }

    fn storage_max(self) -> u32 {
        match self {
            Samples::U8(_) => 255,
            Samples::U16(_) | Samples::NativeU16(_) => 65535,
            Samples::Packed { .. } => 1,
        }
    }

    fn iter(self) -> impl ExactSizeIterator<Item = u16> + 'a {
        (0..self.len()).map(move |i| match self {
            Samples::U8(arr) => u16::from(arr[i]),
            Samples::U16(arr) => arr[i],
            Samples::NativeU16(arr) => u16::from_ne_bytes(arr[i]),
            Samples::Packed {
                bytes,
                row_samples,
                stride,
                ..
            } => {
                let bit = i % row_samples;
                let byte = bytes[i / row_samples * stride + bit / 8];
                u16::from((byte >> (7 - bit % 8)) & 1)
            }
        })
    }

    fn encoding_for(self, header: &HeaderRecord, maxval: u32) -> TupleEncoding<'a> {
        match *header {
            HeaderRecord::Bitmap(BitmapHeader {
                encoding: SampleEncoding::Binary,
                width,
                ..
            }) => TupleEncoding::PbmBits {
                samples: self,
                width,
            },
            HeaderRecord::Bitmap(_) => TupleEncoding::Ascii {
                samples: self,
                bitmap: true,
            },
            HeaderRecord::Graymap(GraymapHeader {
                encoding: SampleEncoding::Ascii,
                ..
            })
            | HeaderRecord::Pixmap(PixmapHeader {
                encoding: SampleEncoding::Ascii,
                ..
            }) => TupleEncoding::Ascii {
                samples: self,
                bitmap: false,
            },
            _ => TupleEncoding::Bytes {
                samples: self,
                wide: maxval > 255,
            },
        }
    }
}

impl<'a> From<&'a [u8]> for FlatSamples<'a> {
    fn from(samples: &'a [u8]) -> Self {
        FlatSamples::U8(samples)
    }
}

impl<'a> From<&'a [u16]> for FlatSamples<'a> {
    fn from(samples: &'a [u16]) -> Self {
        FlatSamples::U16(samples)
    }
}

impl TupleEncoding<'_> {
    fn write_image(&self, writer: &mut dyn Write) -> ImageResult<()> {
        let sink = SampleWriter(writer);
        match *self {
            TupleEncoding::PbmBits { samples, width } => sink.write_pbm_bits(samples.iter(), width),
            TupleEncoding::Ascii {
                samples,
                bitmap: true,
            } => sink.write_samples_ascii(samples.iter().map(|value| u8::from(value == 0))),
            TupleEncoding::Ascii {
                samples,
                bitmap: false,
            } => sink.write_samples_ascii(samples.iter()),
            TupleEncoding::Bytes {
                samples: Samples::U8(bytes),
                wide: false,
            } => sink.0.write_all(bytes),
            TupleEncoding::Bytes { samples, wide } => sink.write_binary(samples.iter(), wide),
        }
        .map_err(ImageError::IoError)
    }
}

#[test]
fn pbm_allows_black() {
    let imgbuf = crate::DynamicImage::new_luma8(50, 50);

    let mut buffer = vec![];
    let encoder =
        PnmEncoder::new(&mut buffer).with_subtype(PnmSubtype::Bitmap(SampleEncoding::Ascii));

    imgbuf
        .write_with_encoder(encoder)
        .expect("all-zeroes is a black image");
}

#[test]
fn pbm_allows_white() {
    let imgbuf =
        crate::DynamicImage::ImageLuma8(crate::ImageBuffer::from_pixel(50, 50, crate::Luma([1])));

    let mut buffer = vec![];
    let encoder =
        PnmEncoder::new(&mut buffer).with_subtype(PnmSubtype::Bitmap(SampleEncoding::Ascii));

    imgbuf
        .write_with_encoder(encoder)
        .expect("all-zeroes is a white image");
}

#[test]
fn pbm_verifies_pixels() {
    let imgbuf =
        crate::DynamicImage::ImageLuma8(crate::ImageBuffer::from_pixel(50, 50, crate::Luma([255])));

    let mut buffer = vec![];
    let encoder =
        PnmEncoder::new(&mut buffer).with_subtype(PnmSubtype::Bitmap(SampleEncoding::Ascii));

    imgbuf
        .write_with_encoder(encoder)
        .expect_err("failed to catch violating samples");
}

#[cfg(test)]
mod audit_tests {
    use super::*;
    use crate::codecs::pnm::PnmDecoder;
    use crate::{ColorType, ImageDecoder};

    fn chosen_gray(maxwhite: u32, encoding: SampleEncoding) -> PnmHeader {
        GraymapHeader {
            encoding,
            width: 1,
            height: 1,
            maxwhite,
        }
        .into()
    }

    fn raster(bytes: &[u8]) -> &[u8] {
        PnmDecoder::new(bytes).unwrap().into_inner().0
    }

    fn decoded(bytes: &[u8], expected: ColorType) -> Vec<u8> {
        let decoder = PnmDecoder::new(bytes).unwrap();
        assert_eq!(decoder.color_type(), expected);
        let mut pixels = vec![0; decoder.total_bytes() as usize];
        decoder.read_image(&mut pixels).unwrap();
        pixels
    }

    #[test]
    fn pbm_polarity_and_packed_row_padding() {
        // L1 packs 0=black, 1=white. Use nonzero padding in two short rows.
        let packed = [0b0101_1111, 0b1011_1111];
        let unpacked = &[0u8, 1, 0, 1, 0, 1][..];
        let expected = [0, 255, 0, 255, 0, 255];
        for encoding in [SampleEncoding::Ascii, SampleEncoding::Binary] {
            let subtype = PnmSubtype::Bitmap(encoding);
            let mut packed_output = Vec::new();
            PnmEncoder::new(&mut packed_output)
                .with_subtype(subtype)
                .write_image(&packed, 3, 2, ExtendedColorType::L1)
                .unwrap();

            let mut unpacked_output = Vec::new();
            PnmEncoder::new(&mut unpacked_output)
                .with_subtype(subtype)
                .encode(unpacked, 3, 2, ExtendedColorType::L1)
                .unwrap();

            assert_eq!(packed_output, unpacked_output);
            assert_eq!(decoded(&packed_output, ColorType::L8), expected);
            if encoding == SampleEncoding::Binary {
                assert_eq!(raster(&packed_output), [0xa0, 0x40]);
            }
        }
    }

    #[test]
    fn binary_raster_width_follows_chosen_maxval() {
        let mut narrow = Vec::new();
        PnmEncoder::new(&mut narrow)
            .with_header(chosen_gray(255, SampleEncoding::Binary))
            .encode(&[0x34u16][..], 1, 1, ExtendedColorType::L16)
            .unwrap();
        assert_eq!(raster(&narrow), [0x34]);
        assert_eq!(decoded(&narrow, ColorType::L8), [0x34]);

        let mut wide = Vec::new();
        PnmEncoder::new(&mut wide)
            .with_header(chosen_gray(65535, SampleEncoding::Binary))
            .encode(&[0x34u8][..], 1, 1, ExtendedColorType::L8)
            .unwrap();
        assert_eq!(raster(&wide), [0, 0x34]);
        assert_eq!(decoded(&wide, ColorType::L16), 0x34u16.to_ne_bytes());
    }

    #[test]
    fn range_and_header_checks_precede_output() {
        let mut output = Vec::new();
        let sample = &[256u16][..];
        for maxval in [255, 65535] {
            assert!(PnmEncoder::new(&mut output)
                .with_header(chosen_gray(maxval, SampleEncoding::Ascii))
                .encode(sample, 1, 1, ExtendedColorType::L8)
                .is_err());
        }
        for maxval in [0, 65536] {
            assert!(PnmEncoder::new(&mut output)
                .with_header(chosen_gray(maxval, SampleEncoding::Binary))
                .encode(&[0u8][..], 1, 1, ExtendedColorType::L8)
                .is_err());
        }
        let invalid_depth = ArbitraryHeader {
            width: 1,
            height: 1,
            depth: 1,
            maxval: 255,
            tupltype: Some(ArbitraryTuplType::RGB),
        };
        assert!(PnmEncoder::new(&mut output)
            .with_header(invalid_depth.into())
            .encode(&[0u8; 3][..], 1, 1, ExtendedColorType::Rgb8)
            .is_err());
        let invalid_bilevel = ArbitraryHeader {
            width: 1,
            height: 1,
            depth: 1,
            maxval: 255,
            tupltype: Some(ArbitraryTuplType::BlackAndWhite),
        };
        assert!(PnmEncoder::new(&mut output)
            .with_header(invalid_bilevel.into())
            .encode(&[0u8][..], 1, 1, ExtendedColorType::L1)
            .is_err());
        assert!(output.is_empty());
    }

    #[test]
    fn zero_dimensions_and_partial_samples_return_errors_before_writing() {
        let mut output = Vec::new();
        assert!(PnmEncoder::new(&mut output)
            .with_subtype(PnmSubtype::Bitmap(SampleEncoding::Binary))
            .encode(&[] as &[u8], 1, 0, ExtendedColorType::L8)
            .is_err());
        assert!(PnmEncoder::new(&mut output)
            .encode(&[0u8][..], 1, 1, ExtendedColorType::L16)
            .is_err());
        assert!(output.is_empty());
    }

    #[test]
    fn pam_gray_alpha_encodes_full_and_bilevel_samples() {
        let samples = [0x1357u16, 0xfedc];
        let mut wide = Vec::new();
        PnmEncoder::new(&mut wide)
            .encode(&samples[..], 1, 1, ExtendedColorType::La16)
            .unwrap();
        assert_eq!(raster(&wide), [0x13, 0x57, 0xfe, 0xdc]);
        assert_eq!(
            decoded(&wide, ColorType::La16),
            samples.map(u16::to_ne_bytes).concat()
        );

        let mut packed = Vec::new();
        PnmEncoder::new(&mut packed)
            .write_image(&[0b0110_1111], 2, 1, ExtendedColorType::La1)
            .unwrap();
        let mut unpacked = Vec::new();
        PnmEncoder::new(&mut unpacked)
            .encode(&[0u8, 1, 1, 0][..], 2, 1, ExtendedColorType::La1)
            .unwrap();
        assert_eq!(packed, unpacked);
        assert_eq!(decoded(&packed, ColorType::La8), [0, 255, 255, 0]);
    }

    #[test]
    fn pgm_ppm_wide_subtypes_support_unaligned_input() {
        #[repr(align(2))]
        struct Aligned([u8; 7]);

        let samples = [0x1234u16, 0xcdef, 0x0001];
        let mut source = Aligned([0; 7]);
        source.0[1..].copy_from_slice(&samples.map(u16::to_ne_bytes).concat());
        assert_eq!(source.0[1..].as_ptr().align_offset(2), 1);

        for encoding in [SampleEncoding::Binary, SampleEncoding::Ascii] {
            for (subtype, buf, color) in [
                (
                    PnmSubtype::Graymap(encoding),
                    &source.0[1..3],
                    ColorType::L16,
                ),
                (
                    PnmSubtype::Pixmap(encoding),
                    &source.0[1..],
                    ColorType::Rgb16,
                ),
            ] {
                let mut output = Vec::new();
                PnmEncoder::new(&mut output)
                    .with_subtype(subtype)
                    .encode(buf, 1, 1, color.into())
                    .unwrap();
                assert_eq!(decoded(&output, color), buf);
            }
        }
    }

    #[derive(Default)]
    struct CountWrites {
        output: Vec<u8>,
        writes: usize,
        flushes: usize,
    }

    impl Write for CountWrites {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            self.output.write(data)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    #[test]
    fn ascii_lines_do_not_flush_the_sink_and_wide_samples_are_batched() {
        let samples = vec![0x1234u16; 4097];
        let mut binary = CountWrites::default();
        PnmEncoder::new(&mut binary)
            .with_subtype(PnmSubtype::Graymap(SampleEncoding::Binary))
            .encode(&samples[..], 4097, 1, ExtendedColorType::L16)
            .unwrap();
        assert!(binary.writes < 20, "{} write calls", binary.writes);
        assert_eq!(raster(&binary.output), [0x12, 0x34].repeat(4097));

        let mut ascii = CountWrites::default();
        PnmEncoder::new(&mut ascii)
            .with_subtype(PnmSubtype::Graymap(SampleEncoding::Ascii))
            .encode(&samples[..], 4097, 1, ExtendedColorType::L16)
            .unwrap();
        assert_eq!(ascii.flushes, 1);
        assert!(raster(&ascii.output)
            .split(|&b| b == b'\n')
            .all(|line| line.len() <= 70));
        assert_eq!(
            decoded(&ascii.output, ColorType::L16),
            0x1234u16.to_ne_bytes().repeat(4097)
        );
    }
}
