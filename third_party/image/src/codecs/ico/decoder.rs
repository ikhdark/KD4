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

#[cfg(test)]
mod test {
    use super::*;
    use crate::codecs::ico::{IcoEncoder, IcoFrame};
    use crate::codecs::png::PngEncoder;
    use crate::{ExtendedColorType, ImageEncoder};
    use std::io::Cursor;

    fn png(width: u32, height: u32, color: ExtendedColorType) -> Vec<u8> {
        let pixels = vec![123; color.buffer_size(width, height) as usize];
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&pixels, width, height, color)
            .unwrap();
        bytes
    }

    fn ico_entry(width: u32, height: u32, payload: &[u8], declared_length: u32) -> Vec<u8> {
        let mut bytes = vec![
            0,
            0,
            1,
            0,
            1,
            0,
            width as u8,
            height as u8,
            0,
            0,
            1,
            0,
            32,
            0,
        ];
        bytes.extend_from_slice(&declared_length.to_le_bytes());
        bytes.extend_from_slice(&22u32.to_le_bytes());
        bytes.extend_from_slice(payload);
        bytes
    }

    fn dib(height_with_mask: i32, depth: u16, pixels_and_mask: &[u8]) -> Vec<u8> {
        let mut bytes = vec![0; 40];
        bytes[..4].copy_from_slice(&40u32.to_le_bytes());
        bytes[4..8].copy_from_slice(&1u32.to_le_bytes());
        bytes[8..12].copy_from_slice(&height_with_mask.to_le_bytes());
        bytes[12..14].copy_from_slice(&1u16.to_le_bytes());
        bytes[14..16].copy_from_slice(&depth.to_le_bytes());
        bytes.extend_from_slice(pixels_and_mask);
        bytes
    }

    fn decode(bytes: &[u8]) -> ImageResult<Vec<u8>> {
        let decoder = IcoDecoder::new(Cursor::new(bytes))?;
        let mut pixels = vec![0; decoder.total_bytes() as usize];
        decoder.read_image(&mut pixels)?;
        Ok(pixels)
    }

    #[test]
    fn entry_reader_bounds_every_read_and_seek() {
        let mut reader = EntryReader::new(Cursor::new(*b"xabcxy"), 1, 3).unwrap();
        assert_eq!(reader.fill_buf().unwrap(), b"abc");
        reader.consume(1);
        let mut bytes = [0; 4];
        assert_eq!(reader.read(&mut bytes).unwrap(), 2);
        assert_eq!(&bytes[..2], b"bc");
        assert!(reader.fill_buf().unwrap().is_empty());
        assert_eq!(reader.read(&mut bytes).unwrap(), 0);
        assert!(reader.seek(SeekFrom::Current(1)).is_err());
        assert!(reader.seek(SeekFrom::Start(4)).is_err());
        assert!(reader.seek(SeekFrom::End(-4)).is_err());
        assert_eq!(reader.stream_position().unwrap(), 3);
        assert_eq!(reader.seek(SeekFrom::End(-1)).unwrap(), 2);
        assert_eq!(reader.fill_buf().unwrap(), b"c");
        reader.rewind().unwrap();
        assert_eq!(reader.fill_buf().unwrap(), b"abc");
    }

    #[test]
    fn nested_images_use_declared_entry_size() {
        let payload = png(1, 1, ExtendedColorType::Rgba8);
        let full = ico_entry(1, 1, &payload, payload.len() as u32);
        assert_eq!(decode(&full).unwrap(), [123; 4]);

        // Retain the rest of the valid input to check that a short selected entry
        // cannot obtain more data from the parent stream.
        let header = ico_entry(1, 1, &payload, PNG_SIGNATURE.len() as u32);
        assert!(IcoDecoder::new(Cursor::new(header)).is_err());
        let idat = payload
            .windows(4)
            .position(|bytes| bytes == b"IDAT")
            .unwrap();
        let partial = ico_entry(1, 1, &payload, (idat + 6) as u32);
        let decoder = IcoDecoder::new(Cursor::new(partial)).unwrap();
        assert!(decoder.read_image(&mut [0; 4]).is_err());

        let payload = dib(2, 24, &[3, 2, 1, 0]);
        let full = ico_entry(1, 1, &payload, payload.len() as u32);
        assert_eq!(decode(&full).unwrap(), [1, 2, 3, 255]);
        let partial = ico_entry(1, 1, &payload, 42);
        let decoder = IcoDecoder::new(Cursor::new(partial)).unwrap();
        assert!(decoder.read_image(&mut [0; 4]).is_err());
    }

    #[test]
    fn rejects_dimension_mismatches_and_wrong_png_color_in_constructor() {
        let payload = png(3, 2, ExtendedColorType::Rgba8);
        let mismatched_png = ico_entry(1, 2, &payload, payload.len() as u32);
        let err = IcoDecoder::new(Cursor::new(mismatched_png)).err().unwrap();
        assert!(err.to_string().contains("dimensions do not match"));

        let payload = dib(4, 24, &[]);
        let mismatched_bmp = ico_entry(1, 1, &payload, payload.len() as u32);
        let err = IcoDecoder::new(Cursor::new(mismatched_bmp)).err().unwrap();
        assert!(err.to_string().contains("dimensions do not match"));

        let payload = png(1, 1, ExtendedColorType::Rgb8);
        let rgb = ico_entry(1, 1, &payload, payload.len() as u32);
        let err = IcoDecoder::new(Cursor::new(rgb)).err().unwrap();
        assert!(err.to_string().contains("not in RGBA"));

        // A byte value of zero still permits dimensions larger than 256.
        let payload = png(257, 1, ExtendedColorType::Rgba8);
        let oversized = ico_entry(256, 1, &payload, payload.len() as u32);
        let decoder = IcoDecoder::new(Cursor::new(oversized)).unwrap();
        assert_eq!(decoder.dimensions(), (257, 1));
    }

    #[test]
    fn cur_ranks_by_area_and_keeps_ico_depth_order_and_ties() {
        let sizes = [(1, 1), (2, 2)];
        let frames: Vec<_> = sizes
            .map(|(width, height)| {
                IcoFrame::as_png(
                    &vec![0; width * height * 4],
                    width as u32,
                    height as u32,
                    ExtendedColorType::Rgba8,
                )
                .unwrap()
            })
            .into();
        let mut bytes = Vec::new();
        IcoEncoder::new(&mut bytes).encode_images(&frames).unwrap();
        bytes[12..14].copy_from_slice(&64u16.to_le_bytes());
        let ico = IcoDecoder::new(Cursor::new(&bytes)).unwrap();
        assert_eq!(ico.dimensions(), (1, 1));

        bytes[2..4].copy_from_slice(&2u16.to_le_bytes());
        bytes[12..14].copy_from_slice(&1u16.to_le_bytes());
        bytes[28..30].copy_from_slice(&0u16.to_le_bytes());
        let cur = IcoDecoder::new(Cursor::new(&bytes)).unwrap();
        assert_eq!(cur.dimensions(), (2, 2));

        // Preserve the old ICO selector's asymmetry for equal scores.
        let directory = |last_depth| {
            let mut bytes = vec![0, 0, 1, 0, 3, 0];
            for (index, depth) in [32u16, 32, last_depth].into_iter().enumerate() {
                bytes.extend_from_slice(&[1, 1, 0, 0, 1, 0]);
                bytes.extend_from_slice(&depth.to_le_bytes());
                bytes.extend_from_slice(&8u32.to_le_bytes());
                bytes.extend_from_slice(&(54 + index as u32 * 8).to_le_bytes());
            }
            bytes
        };
        assert_eq!(
            read_best_entry(&mut &directory(32)[..])
                .unwrap()
                .image_offset,
            70
        );
        assert_eq!(
            read_best_entry(&mut &directory(24)[..])
                .unwrap()
                .image_offset,
            54
        );
    }

    #[test]
    fn reads_maximum_directory_and_validates_all_records() {
        let count = u16::MAX;
        let mut bytes = vec![0, 0, 1, 0];
        bytes.extend_from_slice(&count.to_le_bytes());
        let entry = [1, 1, 0, 0, 1, 0, 32, 0, 8, 0, 0, 0, 0, 0, 0, 0];
        for _ in 0..count {
            bytes.extend_from_slice(&entry);
        }
        let mut reader = Cursor::new(&bytes);
        assert_eq!(read_best_entry(&mut reader).unwrap().bits_per_pixel, 32);
        assert_eq!(reader.position(), 6 + u64::from(count) * 16);

        // The old implementation also rejected a truncated non-winning record.
        bytes.pop();
        assert!(read_best_entry(&mut bytes.as_slice()).is_err());
    }

    #[test]
    fn checks_container_header_without_rejecting_entry_reserved_byte() {
        let payload = png(1, 1, ExtendedColorType::Rgba8);
        let mut bytes = ico_entry(1, 1, &payload, payload.len() as u32);
        bytes[9] = 255;
        assert_eq!(decode(&bytes).unwrap(), [123; 4]);
        bytes[0] = 1;
        assert!(IcoDecoder::new(Cursor::new(&bytes)).is_err());
        bytes[0] = 0;
        bytes[2] = 3;
        assert!(IcoDecoder::new(Cursor::new(&bytes)).is_err());
        bytes[2] = 1;
        bytes[18..22].copy_from_slice(&6u32.to_le_bytes());
        assert!(IcoDecoder::new(Cursor::new(&bytes)).is_err());
    }

    #[test]
    fn meaningful_32_bit_alpha_overrides_mask_with_legacy_fallback() {
        for (alpha, expected) in [(128, [128, 0]), (0, [0, 255])] {
            // Positive one-row DIB, two BGRA pixels, then an AND mask.
            let mut payload = dib(2, 32, &[3, 2, 1, alpha, 6, 5, 4, 0, 0x80, 0, 0, 0]);
            payload[4..8].copy_from_slice(&2u32.to_le_bytes());
            let bytes = ico_entry(2, 1, &payload, payload.len() as u32);
            assert_eq!(
                decode(&bytes).unwrap(),
                [1, 2, 3, expected[0], 4, 5, 6, expected[1]]
            );

            payload.truncate(payload.len() - 4);
            let bytes = ico_entry(2, 1, &payload, payload.len() as u32);
            assert_eq!(decode(&bytes).unwrap(), [1, 2, 3, alpha, 4, 5, 6, 0]);
        }
    }

    #[test]
    fn and_mask_orientation_matches_dib_rows() {
        for top_down in [false, true] {
            let (height, file_data) = if top_down {
                (-4, [3, 2, 1, 0, 6, 5, 4, 0, 0x80, 0, 0, 0, 0, 0, 0, 0])
            } else {
                (4, [6, 5, 4, 0, 3, 2, 1, 0, 0, 0, 0, 0, 0x80, 0, 0, 0])
            };
            let payload = dib(height, 24, &file_data);
            let bytes = ico_entry(1, 2, &payload, payload.len() as u32);
            assert_eq!(decode(&bytes).unwrap(), [1, 2, 3, 0, 4, 5, 6, 255]);
        }
    }

    #[test]
    fn legacy_16_bit_dib_uses_and_mask() {
        let payload = dib(2, 16, &[0, 0x7c, 0, 0, 0x80, 0, 0, 0]);
        let bytes = ico_entry(1, 1, &payload, payload.len() as u32);
        assert_eq!(decode(&bytes).unwrap(), [255, 0, 0, 0]);
    }

    #[test]
    fn rejects_overlapping_directory_and_dib_without_panicking() {
        let data = vec![
            0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x0e, 0x04, 0xc3, 0x7e, 0x00, 0x00, 0x00, 0x00,
            0x7c, 0x00, 0x00, 0x00, 0x0e, 0x00, 0x00, 0x00, 0xf8, 0xff, 0xff, 0xff, 0x01, 0x00,
            0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x12, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x8f, 0xf6, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x20, 0x66, 0x74, 0x83, 0x70, 0x61, 0x76, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02,
            0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xeb, 0x00, 0x9b, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x4e, 0x47, 0x0d,
            0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x62, 0x49, 0x48, 0x44, 0x52, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x0c,
            0x00, 0x00, 0x00, 0xc3, 0x3f, 0x94, 0x61, 0xaa, 0x17, 0x4d, 0x8d, 0x79, 0x1d, 0x8b,
            0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x14, 0x2e, 0x28, 0x40, 0xe5, 0x9f,
            0x4b, 0x4d, 0xe9, 0x87, 0xd3, 0xda, 0xd6, 0x89, 0x81, 0xc5, 0xa4, 0xa1, 0x60, 0x98,
            0x31, 0xc7, 0x1d, 0xb6, 0x8f, 0x20, 0xc8, 0x3e, 0xee, 0xd8, 0xe4, 0x8f, 0xee, 0x7b,
            0x48, 0x9b, 0x88, 0x25, 0x13, 0xda, 0xa4, 0x13, 0xa4, 0x00, 0x00, 0x00, 0x00, 0x40,
            0x16, 0x01, 0xff, 0xff, 0xff, 0xff, 0xe9, 0x0c, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0xa3, 0x66, 0x64, 0x41, 0x54, 0xa3, 0xa3, 0x00, 0x00, 0x00, 0xb8, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xa3, 0x66, 0x64, 0x41, 0x54, 0xa3, 0xa3,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x8f, 0xf6, 0xff, 0xff,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x20, 0x66, 0x74, 0x83, 0x70, 0x61, 0x76,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff,
            0xeb, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x62, 0x49,
            0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x08, 0x00, 0x00,
            0x00, 0x00, 0x00, 0xff, 0xff, 0x94, 0xc8, 0x00, 0x02, 0x0c, 0x00, 0xff, 0xff, 0xc6,
            0x84, 0x00, 0x2a, 0x75, 0x03, 0xa3, 0x05, 0xfb, 0xe1, 0x6e, 0xe8, 0x27, 0xd6, 0xd3,
            0x96, 0xc1, 0xe4, 0x30, 0x0c, 0x05, 0xb9, 0xa3, 0x8b, 0x29, 0xda, 0xa4, 0xf1, 0x4d,
            0xf3, 0xb2, 0x98, 0x2b, 0xe6, 0x93, 0x07, 0xf9, 0xca, 0x2b, 0xc2, 0x39, 0x20, 0xba,
            0x7c, 0xa0, 0xb1, 0x43, 0xe6, 0xf9, 0xdc, 0xd1, 0xc2, 0x52, 0xdc, 0x41, 0xc1, 0x2f,
            0x29, 0xf7, 0x46, 0x32, 0xda, 0x1b, 0x72, 0x8c, 0xe6, 0x2b, 0x01, 0xe5, 0x49, 0x21,
            0x89, 0x89, 0xe4, 0x3d, 0xa1, 0xdb, 0x3b, 0x4a, 0x0b, 0x52, 0x86, 0x52, 0x33, 0x9d,
            0xb2, 0xcf, 0x4a, 0x86, 0x53, 0xd7, 0xa9, 0x4b, 0xaf, 0x62, 0x06, 0x49, 0x53, 0x00,
            0xc3, 0x3f, 0x94, 0x61, 0xaa, 0x17, 0x4d, 0x8d, 0x79, 0x1d, 0x8b, 0x10, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x14, 0x2e, 0x28, 0x40, 0xe5, 0x9f, 0x4b, 0x4d, 0xe9,
            0x87, 0xd3, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xe7, 0xc5, 0x00,
            0x02, 0x00, 0x00, 0x00, 0x06, 0x00, 0x0b, 0x00, 0x50, 0x31, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x76, 0x76, 0x01, 0x00, 0x00, 0x00, 0x76, 0x00,
            0x00, 0x23, 0x3f, 0x52, 0x41, 0x44, 0x49, 0x41, 0x4e, 0x43, 0x45, 0x61, 0x50, 0x35,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x4d, 0x47, 0x49, 0x46, 0x38, 0x37, 0x61, 0x05,
            0x50, 0x37, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc7, 0x37, 0x61,
        ];

        assert!(IcoDecoder::new(Cursor::new(&data)).is_err());
    }
}
