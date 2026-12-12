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
