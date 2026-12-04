#![cfg(feature = "jpeg")]

use image::codecs::jpeg::{JpegDecoder, JpegEncoder, PixelDensity};
use image::{ExtendedColorType, ImageBuffer, ImageDecoder, ImageEncoder, ImageError, Limits, Luma};
use std::cell::Cell;
use std::io::{self, BufRead, Cursor, Read, Seek, SeekFrom};
use std::rc::Rc;

fn image_bytes() -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut out, 100);
    encoder.set_pixel_density(PixelDensity::dpi(0));
    encoder
        .encode(&[20, 40, 60, 80], 2, 2, ExtendedColorType::L8)
        .unwrap();
    out
}

#[test]
fn jpeg_reusable_encoder_matches_independent_image() {
    let expected = image_bytes();
    let mut actual = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut actual, 100);
    encoder.set_pixel_density(PixelDensity::dpi(0));
    for _ in 0..2 {
        encoder
            .encode(&[20, 40, 60, 80], 2, 2, ExtendedColorType::L8)
            .unwrap();
    }
    assert_eq!(actual, [expected.as_slice(), expected.as_slice()].concat());
    let app0 = expected
        .windows(2)
        .position(|pair| pair == [0xff, 0xe0])
        .unwrap();
    assert_eq!(&expected[app0 + 11..app0 + 16], &[0, 0, 1, 0, 1]);
}

#[test]
fn rejects_oversized_exif_before_writing_a_partial_image() {
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new(&mut out);
    let accepted = encoder.set_exif_metadata(vec![0; 65_528]).is_ok();
    if accepted {
        assert!(encoder.encode(&[42], 1, 1, ExtendedColorType::L8).is_err());
    }
    assert!(out.is_empty());
}

#[test]
fn generic_non_eight_bit_pixels_are_rejected() {
    let image = ImageBuffer::from_pixel(1, 1, Luma([256u16]));
    let mut out = Vec::new();
    assert!(matches!(
        JpegEncoder::new(&mut out).encode_image(&image),
        Err(ImageError::Unsupported(_))
    ));
    assert!(out.is_empty());
}

struct CountingReader {
    inner: Cursor<Vec<u8>>,
    read_count: Rc<Cell<usize>>,
    pending_interrupt: bool,
}
impl Read for CountingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if std::mem::take(&mut self.pending_interrupt) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let n = self.inner.read(buf)?;
        self.read_count.set(self.read_count.get() + n);
        Ok(n)
    }
}
impl BufRead for CountingReader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.inner.fill_buf()
    }
    fn consume(&mut self, amount: usize) {
        self.read_count.set(self.read_count.get() + amount);
        self.inner.consume(amount)
    }
}
impl Seek for CountingReader {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

#[test]
fn reads_headers_without_draining_tail_and_reuses_metadata() {
    let mut bytes = image_bytes();
    bytes.resize(1 << 20, 0);
    let count = Rc::new(Cell::new(0));
    let reader = CountingReader {
        inner: Cursor::new(bytes),
        read_count: count.clone(),
        pending_interrupt: true,
    };
    let mut decoder = JpegDecoder::new(reader).unwrap();
    let header_bytes = count.get();
    assert!(
        header_bytes < 64 * 1024,
        "read {header_bytes} bytes before decoding"
    );
    assert_eq!(decoder.dimensions(), (2, 2));
    for _ in 0..2 {
        assert!(decoder.exif_metadata().unwrap().is_none());
        assert!(decoder.icc_profile().unwrap().is_none());
        assert!(decoder.xmp_metadata().unwrap().is_none());
        assert!(decoder.iptc_metadata().unwrap().is_none());
    }
    assert_eq!(count.get(), header_bytes);
    let mut limits = Limits::default();
    limits.max_image_width = Some(1);
    assert!(matches!(
        decoder.set_limits(limits),
        Err(ImageError::Limits(_))
    ));
    let mut decoded = [0; 4];
    decoder.read_image(&mut decoded).unwrap();
    for (&actual, expected) in decoded.iter().zip([20, 40, 60, 80]) {
        assert!(actual.abs_diff(expected) <= 2, "{decoded:?}");
    }
    assert!(count.get() < 64 * 1024);
}
