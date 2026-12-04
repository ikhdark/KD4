use image::codecs::{
    hdr::{HdrDecoder, HdrEncoder},
    tga::{TgaDecoder, TgaEncoder},
};
use image::{ColorType, ExtendedColorType, ImageDecoder, ImageEncoder, ImageError, Rgb};
use std::io::{self, Cursor, Read, Write};

fn hdr_image(width: usize, height: usize, body: &[u8]) -> Vec<u8> {
    let mut bytes =
        format!("#?RADIANCE\nFORMAT=32-bit_rle_rgbe\n\n-Y {height} +X {width}\n").into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

fn hdr_decode(input: impl Read) -> image::ImageResult<Vec<[f32; 3]>> {
    let decoder = HdrDecoder::new(input)?;
    let mut decoded = vec![[0.0; 3]; usize::try_from(decoder.total_bytes() / 12).unwrap()];
    decoder.read_image(bytemuck::cast_slice_mut(&mut decoded))?;
    Ok(decoded)
}

fn hdr_raster(bytes: &[u8]) -> &[u8] {
    let end = bytes
        .iter()
        .enumerate()
        .filter(|&(_, &b)| b == b'\n')
        .nth(4)
        .unwrap()
        .0;
    &bytes[end + 1..]
}

#[derive(Default)]
struct WriteCalls {
    bytes: Vec<u8>,
    sizes: Vec<usize>,
}

impl Write for WriteCalls {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.sizes.push(data.len());
        self.bytes.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn hdr_width_limits_and_batched_raw_writes() {
    for width in [7, 8, 32_767, 32_768, 32_769] {
        let pixels: Vec<_> = (0..width)
            .map(|i| {
                Rgb(if i % 2 == 0 {
                    [1.0, 1.25, 1.5]
                } else {
                    [1.75, 1.5, 1.0]
                })
            })
            .collect();
        let mut out = WriteCalls::default();
        HdrEncoder::new(&mut out).encode(&pixels, width, 1).unwrap();
        let raster = hdr_raster(&out.bytes);
        if matches!(width, 8 | 32_767) {
            let [high, low] = (width as u16).to_be_bytes();
            assert_eq!(raster[..4], [2, 2, high, low]);
            assert_eq!(usize::from(raster[4]), width.min(128));
        } else {
            assert_eq!(raster[..4], [128, 160, 192, 129]);
            assert_eq!(raster.len(), width * 4);
            // Five header writes, then at most one 4096-byte write per block.
            assert_eq!(out.sizes.len(), 5 + width.div_ceil(1024));
            if width == 32_769 {
                eprintln!(
                    "HDR raw 32,769 pixels: {} body writes, {} body bytes",
                    out.sizes.len() - 5,
                    raster.len()
                );
            }
        }
        assert!(hdr_decode(&*out.bytes)
            .unwrap()
            .into_iter()
            .eq(pixels.into_iter().map(|p| p.0)));
    }
}

#[test]
fn hdr_old_rle_supports_useful_zero_digits_and_bounds_runs() {
    let first = [128, 0, 0, 129];
    let mut body = first.to_vec();
    body.extend_from_slice(&[1, 1, 1, 0, 1, 1, 1, 1]);
    assert_eq!(
        hdr_decode(&*hdr_image(257, 1, &body)).unwrap(),
        vec![[1.0, 0.0, 0.0]; 257]
    );

    let mut body = first.to_vec();
    body.extend_from_slice(&[1, 1, 1, 2]);
    assert!(matches!(
        hdr_decode(&*hdr_image(2, 1, &body)),
        Err(ImageError::Decoding(_))
    ));

    // Sub-eight-wide legacy rows can start with an ordinary denormalized pixel.
    assert_eq!(
        hdr_decode(&*hdr_image(1, 1, &[2, 2, 64, 129])).unwrap(),
        [[0.015625, 0.015625, 0.5]]
    );
}

#[test]
fn hdr_uses_bounded_rgbe_for_extreme_floats() {
    let pixels = [
        Rgb([f32::from_bits(1 << 9); 3]),
        Rgb([f32::from_bits(1 << 21), 0.0, 0.0]),
        Rgb([f32::from_bits(254 << 23), 1.0, 0.0]),
        Rgb([f32::INFINITY, f32::NEG_INFINITY, f32::NAN]),
        Rgb([f32::NAN, -1.0, 1.0]),
    ];
    let mut out = Vec::new();
    HdrEncoder::new(&mut out).encode(&pixels, 5, 1).unwrap();
    let max = f32::from_bits(253 << 23) * (255.0 / 128.0);
    assert_eq!(
        hdr_decode(&*out).unwrap(),
        [
            [0.0; 3],
            [f32::from_bits(1 << 21), 0.0, 0.0],
            [max, 0.0, 0.0],
            [max, 0.0, 0.0],
            [0.0, 0.0, 1.0],
        ]
    );
}

#[test]
fn hdr_rejects_inexact_input_before_writing() {
    for (width, height) in [(1, 1), (8, 1), (usize::MAX, 2)] {
        let mut output = Vec::new();
        let input = [Rgb([1.0; 3]); 2];
        assert!(matches!(
            HdrEncoder::new(&mut output).encode(&input, width, height),
            Err(ImageError::Parameter(_))
        ));
        assert!(output.is_empty());
    }
    for len in [11, 13, 24] {
        let mut output = Vec::new();
        assert!(matches!(
            HdrEncoder::new(&mut output).write_image(
                &[0; 24][..len],
                1,
                1,
                ExtendedColorType::Rgb32F
            ),
            Err(ImageError::Parameter(_)),
        ));
        assert!(output.is_empty());
    }
    // Native endian, unaligned RGB32F is still accepted through the trait.
    let px = [1.0f32, 0.5, 0.25];
    let mut input = [0; 13];
    input[1..].copy_from_slice(bytemuck::cast_slice(&px));
    let mut out = Vec::new();
    HdrEncoder::new(&mut out)
        .write_image(&input[1..], 1, 1, ExtendedColorType::Rgb32F)
        .unwrap();
    assert_eq!(hdr_decode(&*out).unwrap(), [px]);
}

#[test]
fn hdr_checks_marker_width_and_tolerates_bounded_empty_packets() {
    let mut body = vec![2, 2, 0, 8, 0, 136, 128, 136, 0, 136, 0, 136, 129];
    assert_eq!(
        hdr_decode(&*hdr_image(8, 1, &body)).unwrap(),
        [[1.0, 0.0, 0.0]; 8]
    );
    body[3] = 7;
    assert!(matches!(
        hdr_decode(&*hdr_image(8, 1, &body)),
        Err(ImageError::Decoding(_))
    ));
    body[3] = 8;
    body.splice(4..4, [0; 8]);
    assert!(matches!(
        hdr_decode(&*hdr_image(8, 1, &body)),
        Err(ImageError::Decoding(_))
    ));
}

#[test]
fn hdr_limits_header_lines_and_total_in_both_modes() {
    let too_long = [b"#?RADIANCE\n#".as_slice(), &vec![b'x'; 64 * 1024]].concat();
    let mut too_many = b"#?RADIANCE\n".to_vec();
    for _ in 0..17 {
        too_many.push(b'#');
        too_many.extend(std::iter::repeat_n(b'x', 64 * 1024 - 1));
        too_many.push(b'\n');
    }
    for strict in [false, true] {
        let line_error = HdrDecoder::with_strictness(&*too_long, strict)
            .unwrap_err()
            .to_string();
        assert!(line_error.contains("line exceeds 64 KiB"), "{line_error}");
        let signature_line = [b"#?RADIANCE".as_slice(), &vec![b'x'; 64 * 1024 - 9]].concat();
        let signature_error = HdrDecoder::with_strictness(&*signature_line, strict)
            .unwrap_err()
            .to_string();
        assert!(
            signature_error.contains("line exceeds 64 KiB"),
            "{signature_error}"
        );
        let total_error = HdrDecoder::with_strictness(&*too_many, strict)
            .unwrap_err()
            .to_string();
        assert!(
            total_error.contains("header exceeds 1 MiB"),
            "{total_error}"
        );
    }
    let oversized_output = b"#?RADIANCE\nFORMAT=32-bit_rle_rgbe\n\n-Y 4000000000 +X 400000000\n";
    assert!(matches!(
        HdrDecoder::new(&oversized_output[..]),
        Err(ImageError::Unsupported(_))
    ));
}

#[test]
fn hdr_retries_interrupted_header_read_and_does_not_consume_suffix() {
    struct OnceInterrupted {
        inner: Cursor<&'static [u8]>,
        interrupted: bool,
    }

    impl Read for OnceInterrupted {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.interrupted && self.inner.position() == 13 {
                self.interrupted = true;
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.inner.read(buf)
        }
    }

    let mut read = OnceInterrupted {
        inner: Cursor::new(
            b"#?RADIANCE\r\n# skip me\r\nEXPOSURE=2\r\n\r\n-Y 1 +X 1\r\n\x80\0\0\x81suffix",
        ),
        interrupted: false,
    };
    let decoder = HdrDecoder::new(&mut read).unwrap();
    assert_eq!(decoder.metadata().exposure, Some(2.0));
    assert_eq!(
        decoder.metadata().custom_attributes,
        [("EXPOSURE".into(), "2".into())]
    );
    let mut pixel = [0.0f32; 3];
    decoder
        .read_image(bytemuck::cast_slice_mut(&mut pixel))
        .unwrap();
    assert_eq!(pixel, [1.0, 0.0, 0.0]);
    assert!(read.interrupted);
    let mut tail = String::new();
    read.read_to_string(&mut tail).unwrap();
    assert_eq!(tail, "suffix");
}

fn tga_header(ty: u8, width: u16, height: u16, depth: u8, desc: u8) -> Vec<u8> {
    let mut bytes = vec![0; 18];
    bytes[2] = ty;
    bytes[12..14].copy_from_slice(&width.to_le_bytes());
    bytes[14..16].copy_from_slice(&height.to_le_bytes());
    bytes[16] = depth;
    bytes[17] = desc;
    bytes
}

fn tga_decode(input: &[u8]) -> image::ImageResult<(ColorType, Vec<u8>)> {
    let decoder = TgaDecoder::new(input)?;
    let ty = decoder.color_type();
    let mut output = vec![0; usize::try_from(decoder.total_bytes()).unwrap()];
    decoder.read_image(&mut output)?;
    Ok((ty, output))
}

#[test]
fn tga_repeat_packets_stop_at_rows_and_128_pixels() {
    let mut out = Vec::new();
    TgaEncoder::new(&mut out)
        .encode(&[42; 6], 3, 2, ExtendedColorType::L8)
        .unwrap();
    assert_eq!(&out[18..], [0x82, 42, 0x82, 42]);
    let input = [42; 258];
    out.clear();
    TgaEncoder::new(&mut out)
        .encode(&input, 129, 2, ExtendedColorType::L8)
        .unwrap();
    assert_eq!(&out[18..], [0xff, 42, 0, 42, 0xff, 42, 0, 42]);
    assert_eq!(tga_decode(&out).unwrap(), (ColorType::L8, input.to_vec()));
}

#[test]
fn tga_rejects_oversized_packets_but_keeps_legal_and_legacy_decodes() {
    for header in [1, 0x81] {
        let mut input = tga_header(11, 1, 1, 8, 0x20);
        input.extend_from_slice(&[header, 42, 73]);
        assert!(matches!(tga_decode(&input), Err(ImageError::Decoding(_))));
    }
    let mut input = tga_header(11, 3, 2, 8, 0x20);
    input.extend_from_slice(&[0x85, 42]);
    assert_eq!(tga_decode(&input).unwrap().1, [42; 6]);

    let mut input = tga_header(11, 2, 1, 8, 0x20);
    input.extend_from_slice(&[1, 42]);
    assert!(
        matches!(tga_decode(&input), Err(ImageError::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof)
    );
}

#[test]
fn tga_rejects_non_image_and_unsupported_types() {
    for ty in [0, 4, 32, 255] {
        let mut input = tga_header(ty, 1, 1, 8, 0x20);
        input.push(42);
        assert!(matches!(
            TgaDecoder::new(&*input),
            Err(ImageError::Unsupported(_))
        ));
    }
}

#[test]
fn tga_expands_15_bit_palette_and_16_bit_indices_in_place() {
    for ty in [1, 9] {
        let mut input = tga_header(ty, 2, 2, 16, 0x10); // bottom-right origin
        input[1] = 1;
        input[3..5].copy_from_slice(&256u16.to_le_bytes());
        input[5..7].copy_from_slice(&3u16.to_le_bytes());
        input[7] = 15;
        input.extend_from_slice(&[0x00, 0x7c, 0xe0, 0x03, 0x1f, 0x00]);
        if ty == 9 {
            input.push(3);
        } // one four-pixel raw packet
        input.extend_from_slice(&[0, 1, 1, 1, 2, 1, 2, 1]);
        assert_eq!(
            tga_decode(&input).unwrap(),
            (
                ColorType::Rgb8,
                vec![0, 0, 255, 0, 0, 255, 0, 255, 0, 255, 0, 0]
            )
        );
        *input.last_mut().unwrap() = 0;
        assert!(matches!(tga_decode(&input), Err(ImageError::Decoding(_))));
    }

    let mut input = tga_header(2, 2, 1, 15, 0x30); // top-right origin
    input.extend_from_slice(&[0, 0x7c, 0xe0, 0x03]);
    assert_eq!(
        tga_decode(&input).unwrap(),
        (ColorType::Rgb8, vec![0, 255, 0, 255, 0, 0])
    );
}

#[test]
fn tga_honors_declared_alpha_without_changing_output_layout() {
    for ty in [2, 10, 1, 9] {
        let is_palette = ty == 1 || ty == 9;
        let is_encoded = ty == 10 || ty == 9;
        for alpha_bits in [0, 8] {
            let mut input =
                tga_header(ty, 1, 1, if is_palette { 8 } else { 32 }, 0x20 | alpha_bits);
            if is_palette {
                input[1] = 1;
                input[5] = 1;
                input[7] = 32;
                input.extend_from_slice(&[0, 0, 255, 0]);
            }
            if is_encoded {
                input.push(0x80);
            }
            if is_palette {
                input.push(0);
            } else {
                input.extend_from_slice(&[0, 0, 255, 0]);
            }
            let alpha = if alpha_bits == 0 { 255 } else { 0 };
            assert_eq!(
                tga_decode(&input).unwrap(),
                (ColorType::Rgba8, vec![255, 0, 0, alpha])
            );
        }
    }
}

#[test]
fn tga_rgb_and_rgba_conversion_across_blocks_and_packets() {
    for (ty, bpp) in [(ExtendedColorType::Rgb8, 3), (ExtendedColorType::Rgba8, 4)] {
        let mut buf = Vec::new();
        for i in 0..3000 {
            buf.extend_from_slice(&[i as u8, (i / 5) as u8, (i / 13) as u8, (i % 11) as u8][..bpp]);
        }
        for rle in [false, true] {
            let mut out = WriteCalls::default();
            let encoder = TgaEncoder::new(&mut out);
            let encoder = if rle { encoder } else { encoder.disable_rle() };
            encoder.encode(&buf, 1500, 2, ty).unwrap();
            let max_chunk = if rle { 1 + 128 * bpp } else { 4096 };
            assert!(out.sizes.iter().all(|&size| size <= max_chunk));
            if !rle {
                assert_eq!(&out.bytes[18 + bpp..18 + 2 * bpp], &[0, 0, 1, 1][..bpp]);
            }
            assert_eq!(tga_decode(&out.bytes).unwrap().1, buf);
        }
    }
}

#[test]
fn tga_uses_both_pixels_at_raw_to_repeat_transition() {
    let input: Vec<_> = (0..128).flat_map(|p| [p, p]).collect();
    let mut out = WriteCalls::default();
    TgaEncoder::new(&mut out)
        .encode(&input, 256, 1, ExtendedColorType::L8)
        .unwrap();
    let body = &out.bytes[18..];
    eprintln!(
        "TGA 128 distinct pairs: {} body bytes, {} writes including header",
        body.len(),
        out.sizes.len()
    );
    assert_eq!(body, (0..128).flat_map(|p| [0x81, p]).collect::<Vec<_>>());
    assert_eq!(tga_decode(&out.bytes).unwrap().1, input);

    let input = [9, 2, 3, 3, 4];
    out.bytes.clear();
    TgaEncoder::new(&mut out)
        .encode(&input, 5, 1, ExtendedColorType::L8)
        .unwrap();
    assert_eq!(&out.bytes[18..], &[1, 9, 2, 0x81, 3, 0, 4]);
    assert_eq!(tga_decode(&out.bytes).unwrap().1, input);
}
