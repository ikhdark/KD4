use byteorder_lite::{LittleEndian, ReadBytesExt};
use std::io::{self, BufRead, Read, Seek, SeekFrom};
use std::{error, fmt};

use crate::color::ColorType;
use crate::error::{
    DecodingError, ImageError, ImageResult, UnsupportedError, UnsupportedErrorKind,
};
use crate::{ImageDecoder, ImageFormat};

use self::InnerDecoder::*;
use crate::codecs::bmp::BmpDecoder;
use crate::codecs::png::{PngDecoder, PNG_SIGNATURE};

/// Errors that can occur during decoding and parsing an ICO image or one of its enclosed images.
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
enum DecoderError {
    /// The ICO directory is empty
    NoEntries,
    /// The reserved field must be zero and the container type must be ICO or CUR.
    InvalidDirectory,
    /// The payload starts within the directory or is too short to identify.
    InvalidEntryRange,
    /// The number of color planes (0 or 1), or the horizontal coordinate of the hotspot for CUR files too big.
    IcoEntryTooManyPlanesOrHotspot,
    /// The bit depth (may be 0 meaning unspecified), or the vertical coordinate of the hotspot for CUR files too big.
    IcoEntryTooManyBitsPerPixelOrHotspot,

    /// The enclosed PNG is not in RGBA, which is invalid: <https://blogs.msdn.microsoft.com/oldnewthing/20101022-00/?p=12473>/.
    PngNotRgba,

    /// The entry is in BMP format and specified a data size that is not correct for the image and optional mask data.
    InvalidDataSize,

    /// The dimensions specified by the entry does not match the dimensions in the header of the enclosed image.
    ImageEntryDimensionMismatch {
        /// The mismatched subimage's type
        format: IcoEntryImageFormat,
        /// The dimensions specified by the entry
        entry: (u16, u16),
        /// The dimensions of the image itself
        image: (u32, u32),
    },
}

impl fmt::Display for DecoderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecoderError::NoEntries => f.write_str("ICO directory contains no image"),
            DecoderError::InvalidDirectory => f.write_str("Invalid ICO/CUR directory header"),
            DecoderError::InvalidEntryRange => f.write_str("Invalid ICO/CUR image entry range"),
            DecoderError::IcoEntryTooManyPlanesOrHotspot => {
                f.write_str("ICO image entry has too many color planes or too large hotspot value")
            }
            DecoderError::IcoEntryTooManyBitsPerPixelOrHotspot => f.write_str(
                "ICO image entry has too many bits per pixel or too large hotspot value",
            ),
            DecoderError::PngNotRgba => f.write_str("The PNG is not in RGBA format!"),
            DecoderError::InvalidDataSize => {
                f.write_str("ICO image data size did not match expected size")
            }
            DecoderError::ImageEntryDimensionMismatch {
                format,
                entry,
                image,
            } => f.write_fmt(format_args!(
                "Entry{entry:?} and {format}{image:?} dimensions do not match!"
            )),
        }
    }
}

impl From<DecoderError> for ImageError {
    fn from(e: DecoderError) -> ImageError {
        ImageError::Decoding(DecodingError::new(ImageFormat::Ico.into(), e))
    }
}

impl error::Error for DecoderError {}

/// The image formats an ICO may contain
#[derive(Debug, Copy, Clone, Hash, PartialEq, Eq, PartialOrd, Ord)]
enum IcoEntryImageFormat {
    /// PNG in ARGB
    Png,
    /// BMP with optional alpha mask
    Bmp,
}

impl fmt::Display for IcoEntryImageFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            IcoEntryImageFormat::Png => "PNG",
            IcoEntryImageFormat::Bmp => "BMP",
        })
    }
}

impl From<IcoEntryImageFormat> for ImageFormat {
    fn from(val: IcoEntryImageFormat) -> Self {
        match val {
            IcoEntryImageFormat::Png => ImageFormat::Png,
            IcoEntryImageFormat::Bmp => ImageFormat::Bmp,
        }
    }
}

/// An ico decoder
pub struct IcoDecoder<R: BufRead + Seek> {
    inner_decoder: InnerDecoder<R>,
}

enum InnerDecoder<R: BufRead + Seek> {
    Bmp(BmpDecoder<EntryReader<R>>),
    Png(Box<PngDecoder<EntryReader<R>>>),
}

/// Present the selected payload as a zero-based stream. The underlying reader may buffer
/// more data, but only bytes within the selected entry are exposed to the nested decoder.
struct EntryReader<R> {
    inner: R,
    start: u64,
    len: u64,
    position: u64,
}

impl<R: Seek> EntryReader<R> {
    fn new(mut inner: R, start: u32, len: u32) -> io::Result<Self> {
        let start = u64::from(start);
        inner.seek(SeekFrom::Start(start))?;
        Ok(Self {
            inner,
            start,
            len: u64::from(len),
            position: 0,
        })
    }

    fn remaining(&self) -> u64 {
        self.len - self.position
    }

    fn available(&self) -> usize {
        usize::try_from(self.remaining()).unwrap_or(usize::MAX)
    }
}

impl<R: Read + Seek> Read for EntryReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let limit = buf.len().min(self.available());
        if limit == 0 {
            return Ok(0);
        }
        let read = self.inner.read(&mut buf[..limit])?;
        self.position += read as u64;
        Ok(read)
    }
}

impl<R: BufRead + Seek> BufRead for EntryReader<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        let available = self.available();
        if available == 0 {
            return Ok(&[]);
        }
        let bytes = self.inner.fill_buf()?;
        Ok(&bytes[..bytes.len().min(available)])
    }

    fn consume(&mut self, amount: usize) {
        let amount = amount.min(self.available());
        self.inner.consume(amount);
        self.position += amount as u64;
    }
}

impl<R: Seek> Seek for EntryReader<R> {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let target = match from {
            SeekFrom::Start(target) => Some(target),
            SeekFrom::Current(delta) => self.position.checked_add_signed(delta),
            SeekFrom::End(delta) => self.len.checked_add_signed(delta),
        };
        let target = target.filter(|&target| target <= self.len).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "seek outside ICO image entry")
        })?;
        // Both operands are bounded by u32::MAX, so their sum fits in u64.
        self.inner.seek(SeekFrom::Start(self.start + target))?;
        self.position = target;
        Ok(target)
    }

    fn stream_position(&mut self) -> io::Result<u64> {
        Ok(self.position)
    }
}

#[derive(Clone, Copy)]
struct DirEntry {
    width: u8,
    height: u8,
    bits_per_pixel: u16,
    image_length: u32,
    image_offset: u32,
}

impl<R: BufRead + Seek> IcoDecoder<R> {
    /// Create a new decoder that decodes from the stream `r`.
    ///
    /// ICO entries are ranked by bit depth and then area. CUR entries are ranked
    /// by area because their directory fields store hotspot coordinates instead of bit depth.
    pub fn new(mut r: R) -> ImageResult<IcoDecoder<R>> {
        let entry = read_best_entry(&mut r)?;
        let directory_end = r.stream_position()?;
        let inner_decoder = entry.decoder(r, directory_end)?;
        Ok(IcoDecoder { inner_decoder })
    }
}

fn read_best_entry<R: Read>(r: &mut R) -> ImageResult<DirEntry> {
    let reserved = r.read_u16::<LittleEndian>()?;
    let kind = r.read_u16::<LittleEndian>()?;
    if reserved != 0 || !matches!(kind, 1 | 2) {
        return Err(DecoderError::InvalidDirectory.into());
    }
    let is_cursor = kind == 2;
    let count = r.read_u16::<LittleEndian>()?;
    if count == 0 {
        return Err(DecoderError::NoEntries.into());
    }

    let score = |entry: DirEntry| {
        let area = u32::from(entry.real_width()) * u32::from(entry.real_height());
        (if is_cursor { 0 } else { entry.bits_per_pixel }, area)
    };
    let mut best = read_entry(r)?;
    let mut best_score = score(best);
    for index in 1..count {
        let entry = read_entry(r)?;
        let entry_score = score(entry);
        // Match the original ICO ordering: the last entry wins a tie, otherwise
        // the first of the highest-scoring entries wins.
        if entry_score > best_score || (index == count - 1 && entry_score == best_score) {
            best = entry;
            best_score = entry_score;
        }
    }
    Ok(best)
}

fn read_entry<R: Read>(r: &mut R) -> ImageResult<DirEntry> {
    let width = r.read_u8()?;
    let height = r.read_u8()?;
    let _color_count = r.read_u8()?;
    // Some .NET encoders write 255 to this reserved byte. Continue tolerating it.
    let _reserved = r.read_u8()?;
    let planes_or_hotspot_x = r.read_u16::<LittleEndian>()?;
    if planes_or_hotspot_x > 256 {
        return Err(DecoderError::IcoEntryTooManyPlanesOrHotspot.into());
    }
    let depth_or_hotspot_y = r.read_u16::<LittleEndian>()?;
    if depth_or_hotspot_y > 256 {
        return Err(DecoderError::IcoEntryTooManyBitsPerPixelOrHotspot.into());
    }
    Ok(DirEntry {
        width,
        height,
        bits_per_pixel: depth_or_hotspot_y,
        image_length: r.read_u32::<LittleEndian>()?,
        image_offset: r.read_u32::<LittleEndian>()?,
    })
}

impl DirEntry {
    fn real_width(&self) -> u16 {
        match self.width {
            0 => 256,
            w => u16::from(w),
        }
    }

    fn real_height(&self) -> u16 {
        match self.height {
            0 => 256,
            h => u16::from(h),
        }
    }

    fn matches_dimensions(&self, width: u32, height: u32) -> bool {
        u32::from(self.real_width()) == width.min(256)
            && u32::from(self.real_height()) == height.min(256)
    }

    fn check_dimensions(&self, format: IcoEntryImageFormat, image: (u32, u32)) -> ImageResult<()> {
        if !self.matches_dimensions(image.0, image.1) {
            return Err(DecoderError::ImageEntryDimensionMismatch {
                format,
                entry: (self.real_width(), self.real_height()),
                image,
            }
            .into());
        }
        Ok(())
    }

    fn decoder<R: BufRead + Seek>(&self, r: R, directory_end: u64) -> ImageResult<InnerDecoder<R>> {
        if u64::from(self.image_offset) < directory_end
            || self.image_length < PNG_SIGNATURE.len() as u32
        {
            return Err(DecoderError::InvalidEntryRange.into());
        }
        let mut r = EntryReader::new(r, self.image_offset, self.image_length)?;
        let mut signature = [0u8; PNG_SIGNATURE.len()];
        r.read_exact(&mut signature)?;
        r.rewind()?;

        if signature == PNG_SIGNATURE {
            let decoder = PngDecoder::new(r)?;
            self.check_dimensions(IcoEntryImageFormat::Png, decoder.dimensions())?;
            // A PNG in ICO must decode to 32-bit RGBA.
            if decoder.color_type() != ColorType::Rgba8 {
                return Err(DecoderError::PngNotRgba.into());
            }
            Ok(Png(Box::new(decoder)))
        } else {
            let decoder = BmpDecoder::new_with_ico_format(r)?;
            self.check_dimensions(IcoEntryImageFormat::Bmp, decoder.dimensions())?;
            // The ICO decoder needs an alpha channel to apply the AND mask.
            if decoder.color_type() != ColorType::Rgba8 {
                return Err(ImageError::Unsupported(
                    UnsupportedError::from_format_and_kind(
                        ImageFormat::Bmp.into(),
                        UnsupportedErrorKind::Color(decoder.color_type().into()),
                    ),
                ));
            }
            Ok(Bmp(decoder))
        }
    }
}

impl<R: BufRead + Seek> ImageDecoder for IcoDecoder<R> {
    fn dimensions(&self) -> (u32, u32) {
        match self.inner_decoder {
            Bmp(ref decoder) => decoder.dimensions(),
            Png(ref decoder) => decoder.dimensions(),
        }
    }

    fn color_type(&self) -> ColorType {
        ColorType::Rgba8
    }

    fn read_image(self, buf: &mut [u8]) -> ImageResult<()> {
        assert_eq!(u64::try_from(buf.len()), Ok(self.total_bytes()));
        match self.inner_decoder {
            Png(decoder) => decoder.read_image(buf),
            Bmp(mut decoder) => {
                let (width, height) = decoder.dimensions();
                let top_down = decoder.ico_is_top_down();
                let implicit_alpha = decoder.ico_has_implicit_alpha();
                let explicit_alpha = decoder.ico_has_explicit_32_bit_alpha();
                decoder.read_image_data(buf)?;

                let r = decoder.reader();
                let mask_row_bytes = width.div_ceil(32) * 4;
                let mask_length = u64::from(mask_row_bytes) * u64::from(height);
                let remaining = r.remaining();
                if remaining == 0 {
                    // Some icons omit the mask. Keep the decoded pixels as-is.
                    return Ok(());
                }
                if remaining < mask_length {
                    return Err(DecoderError::InvalidDataSize.into());
                }

                // BI_RGB has no explicit alpha declaration. If every alpha value is zero,
                // treat this as a legacy BGRX image and derive opacity from the AND mask.
                let use_mask_alpha =
                    implicit_alpha && buf.chunks_exact(4).all(|pixel| pixel[3] == 0);
                let apply_mask = !explicit_alpha && (!implicit_alpha || use_mask_alpha);
                for file_y in 0..height {
                    let y = if top_down {
                        file_y
                    } else {
                        height - 1 - file_y
                    };
                    let mut x = 0;
                    for _ in 0..mask_row_bytes {
                        // Consume even an ignored mask so a truncated file is still rejected.
                        let mask_byte = r.read_u8()?;
                        if apply_mask {
                            for bit in (0..8).rev() {
                                if x >= width {
                                    break;
                                }
                                let pixel =
                                    &mut buf[(y as usize * width as usize + x as usize) * 4..];
                                if mask_byte & (1 << bit) != 0 {
                                    pixel[3] = 0;
                                } else if use_mask_alpha {
                                    pixel[3] = u8::MAX;
                                }
                                x += 1;
                            }
                        }
                    }
                }
                Ok(())
            }
        }
    }

    fn read_image_boxed(self: Box<Self>, buf: &mut [u8]) -> ImageResult<()> {
        (*self).read_image(buf)
    }
}
