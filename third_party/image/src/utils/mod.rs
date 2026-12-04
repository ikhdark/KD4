//!  Utilities

use std::collections::TryReserveError;

#[inline(always)]
pub(crate) fn expand_packed<F>(buf: &mut [u8], channels: usize, bit_depth: u8, mut func: F)
where
    F: FnMut(u8, &mut [u8]),
{
    assert!(channels != 0 && buf.len().is_multiple_of(channels));
    assert!(matches!(bit_depth, 1 | 2 | 4 | 8));
    let depth = usize::from(bit_depth);
    let pixels_per_byte = 8 / depth;
    let mask = u8::MAX >> (8 - depth);

    // A write for pixel i cannot overwrite a packed byte needed by any
    // earlier pixel. Read the packed sample before borrowing the output slot.
    for index in (0..buf.len() / channels).rev() {
        let shift = (pixels_per_byte - 1 - index % pixels_per_byte) * depth;
        let sample = (buf[index / pixels_per_byte] >> shift) & mask;
        let start = index * channels;
        func(sample, &mut buf[start..start + channels]);
    }
}

/// Expand a buffer of packed 1, 2, or 4 bits integers into u8's. Assumes that
/// every `row_size` entries there are padding bits up to the next byte boundary.
#[allow(dead_code)]
// When no image formats that use it are enabled
pub(crate) fn expand_bits(bit_depth: u8, row_size: u32, buf: &[u8]) -> Vec<u8> {
    assert!(matches!(bit_depth, 1 | 2 | 4));
    if row_size == 0 || buf.is_empty() {
        return Vec::new();
    }

    let depth = usize::from(bit_depth);
    let pixels_per_byte = 8 / depth;
    let row_size = usize::try_from(row_size).expect("unrepresentable packed row width");
    let row_bytes = row_size.div_ceil(pixels_per_byte);
    let partial_row_len = (buf.len() % row_bytes) * pixels_per_byte;
    let len = (buf.len() / row_bytes)
        .checked_mul(row_size)
        .and_then(|len| len.checked_add(partial_row_len))
        .expect("expanded pixels exceed the addressable size");
    let mut output = Vec::with_capacity(len);
    let mask = u8::MAX >> (8 - depth);
    let scaling_factor = 255 / mask;

    for row in buf.chunks(row_bytes) {
        let mut remaining = row_size;
        for &byte in row {
            let n = remaining.min(pixels_per_byte);
            for index in 0..n {
                let shift = (pixels_per_byte - 1 - index) * depth;
                output.push(((byte >> shift) & mask) * scaling_factor);
            }
            remaining -= n;
        }
    }
    output
}

/// Interleave complete, equally sized planes. On a layout mismatch, return
/// `None` without updating the output.
#[inline(always)]
pub(crate) fn interleave_planes(
    out: &mut [u8],
    color: crate::ColorType,
    planes: &[&[u8]],
) -> Option<()> {
    fn trampoline<const PLANES: usize, const N: usize>(
        out: &mut [u8],
        planes: &[&[u8]],
    ) -> Option<()> {
        let (samples, tail) = out.as_chunks_mut::<N>();
        let (pixels, partial_pixel) = samples.as_chunks_mut::<PLANES>();
        let planes = <[_; PLANES]>::try_from(planes).ok()?;
        if !tail.is_empty()
            || !partial_pixel.is_empty()
            || planes
                .iter()
                .any(|plane| !plane.len().is_multiple_of(N) || plane.len() / N != pixels.len())
        {
            return None;
        }

        let mut iters = planes.map(|plane| plane.as_chunks::<N>().0.iter().copied());
        for pixel in pixels {
            *pixel = iters.each_mut().map(|iter| iter.next().unwrap());
        }
        Some(())
    }

    match color {
        crate::ColorType::L8 => trampoline::<1, 1>(out, planes),
        crate::ColorType::La8 => trampoline::<2, 1>(out, planes),
        crate::ColorType::Rgb8 => trampoline::<3, 1>(out, planes),
        crate::ColorType::Rgba8 => trampoline::<4, 1>(out, planes),
        crate::ColorType::L16 => trampoline::<1, 2>(out, planes),
        crate::ColorType::La16 => trampoline::<2, 2>(out, planes),
        crate::ColorType::Rgb16 => trampoline::<3, 2>(out, planes),
        crate::ColorType::Rgba16 => trampoline::<4, 2>(out, planes),
        crate::ColorType::Rgb32F => trampoline::<3, 4>(out, planes),
        crate::ColorType::Rgba32F => trampoline::<4, 4>(out, planes),
    }
}

/// Checks if the provided dimensions would cause an overflow.
#[allow(dead_code)]
// When no image formats that use it are enabled
pub(crate) fn check_dimension_overflow(width: u32, height: u32, bytes_per_pixel: u8) -> bool {
    u64::from(width) * u64::from(height) > u64::MAX / u64::from(bytes_per_pixel)
}

#[allow(dead_code)]
// When no image formats that use it are enabled
pub(crate) fn vec_copy_to_u8<T>(vec: &[T]) -> Vec<u8>
where
    T: bytemuck::Pod,
{
    bytemuck::cast_slice(vec).to_owned()
}

#[inline]
pub(crate) fn clamp<N>(a: N, min: N, max: N) -> N
where
    N: PartialOrd,
{
    if a < min {
        min
    } else if a > max {
        max
    } else {
        a
    }
}

#[inline]
pub(crate) fn vec_try_with_capacity<T>(capacity: usize) -> Result<Vec<T>, TryReserveError> {
    let mut vec = Vec::new();
    vec.try_reserve_exact(capacity)?;
    Ok(vec)
}

#[cfg(test)]
mod test {
    #[test]
    fn in_place_unpack_includes_first_pixel_and_skips_padding() {
        for depth in [1, 2, 4, 8] {
            let per_byte = 8 / usize::from(depth);
            let mask = u8::MAX >> (8 - depth);
            for count in 0usize..=2 * per_byte + 1 {
                let samples: Vec<_> = (0..count).map(|i| (i as u8 * 11 + 7) & mask).collect();
                for channels in [1, 2, 3, 4] {
                    let mut bytes = vec![0; count * channels];
                    for (byte, packed) in bytes.iter_mut().zip(samples.chunks(per_byte)) {
                        for (i, &sample) in packed.iter().enumerate() {
                            *byte |= sample << ((per_byte - i - 1) * usize::from(depth));
                        }
                    }

                    super::expand_packed(&mut bytes, channels, depth, |sample, pixel| {
                        for (c, value) in pixel.iter_mut().enumerate() {
                            *value = sample.wrapping_add(17 + c as u8);
                        }
                    });
                    let expected: Vec<_> = samples
                        .iter()
                        .flat_map(|&sample| {
                            (0..channels).map(move |c| sample.wrapping_add(17 + c as u8))
                        })
                        .collect();
                    assert_eq!(
                        bytes, expected,
                        "{count} pixels at depth {depth}, {channels} channels"
                    );
                }
            }
        }
    }

    #[test]
    fn expand_bits_handles_wide_partial_and_empty_rows() {
        assert_eq!(
            super::expand_bits(1, u32::MAX, &[0b1000_0001]),
            [255, 0, 0, 0, 0, 0, 0, 255]
        );
        assert_eq!(
            super::expand_bits(2, 1 << 31, &[0b1101_0000]),
            [255, 85, 0, 0]
        );
        assert_eq!(super::expand_bits(4, 1 << 30, &[0b1000_1111]), [136, 255]);
        assert_eq!(super::expand_bits(2, 0, &[0xff]), []);
        assert_eq!(
            super::expand_bits(4, 3, &[0x1f, 0xfe, 0xa2]),
            [17, 255, 255, 170, 34]
        );
    }

    #[test]
    fn interleave_requires_complete_equal_planes_and_output() {
        use crate::ColorType;
        let (red, green, blue) = ([1, 2, 3, 4], [5, 6, 7, 8], [9, 10, 11, 12]);
        let mut out = [0; 12];
        assert_eq!(
            super::interleave_planes(&mut out, ColorType::Rgb16, &[&red, &green, &blue]),
            Some(())
        );
        assert_eq!(out, [1, 2, 5, 6, 9, 10, 3, 4, 7, 8, 11, 12]);
        for (extent, planes) in [
            (12, [&red[..], &green[..2], &blue[..]]),
            (12, [&red[..], &green[..3], &blue[..]]),
            (11, [&red[..], &green[..], &blue[..]]),
            (10, [&red[..], &green[..], &blue[..]]),
        ] {
            out.fill(0);
            assert_eq!(
                super::interleave_planes(&mut out[..extent], ColorType::Rgb16, &planes),
                None
            );
            assert_eq!(out, [0; 12]);
        }
    }

    #[test]
    fn gray_to_luma8_skip() {
        let check = |bit_depth, w, from, to| {
            assert_eq!(super::expand_bits(bit_depth, w, from), to);
        };
        // Bit depth 1, skip is more than half a byte
        check(
            1,
            10,
            &[0b11110000, 0b11000000, 0b00001111, 0b11000000],
            vec![
                255, 255, 255, 255, 0, 0, 0, 0, 255, 255, 0, 0, 0, 0, 255, 255, 255, 255, 255, 255,
            ],
        );
        // Bit depth 2, skip is more than half a byte
        check(
            2,
            5,
            &[0b11110000, 0b11000000, 0b00001111, 0b11000000],
            vec![255, 255, 0, 0, 255, 0, 0, 255, 255, 255],
        );
        // Bit depth 2, skip is 0
        check(
            2,
            4,
            &[0b11110000, 0b00001111],
            vec![255, 255, 0, 0, 0, 0, 255, 255],
        );
        // Bit depth 4, skip is half a byte
        check(4, 1, &[0b11110011, 0b00001100], vec![255, 0]);
    }
}
