#![forbid(unsafe_code)]
use crate::error::{LimitError, LimitErrorKind};
use crate::math::multiply_accumulate;
use crate::ImageError;

use num_traits::{AsPrimitive, MulAdd};
use std::mem::size_of;
use std::ops::{Add, Mul};

pub(crate) trait SafeMul<S> {
    fn safe_mul(&self, rhs: S) -> Result<S, ImageError>;
}

pub(crate) trait SafeAdd<S> {
    fn safe_add(&self, rhs: S) -> Result<S, ImageError>;
}

impl SafeMul<usize> for usize {
    #[inline]
    fn safe_mul(&self, rhs: usize) -> Result<usize, ImageError> {
        if let Some(product) = self.checked_mul(rhs) {
            Ok(product)
        } else {
            Err(ImageError::Limits(LimitError::from_kind(
                LimitErrorKind::DimensionError,
            )))
        }
    }
}

impl SafeAdd<usize> for usize {
    #[inline]
    fn safe_add(&self, rhs: usize) -> Result<usize, ImageError> {
        if let Some(product) = self.checked_add(rhs) {
            Ok(product)
        } else {
            Err(ImageError::Limits(LimitError::from_kind(
                LimitErrorKind::DimensionError,
            )))
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct FilterImageSize {
    pub(crate) width: usize,
    pub(crate) height: usize,
}

trait ToStorage<S> {
    fn to_(self) -> S;
}

const Q0_15: i32 = 15;

impl ToStorage<u8> for u32 {
    #[inline(always)]
    fn to_(self) -> u8 {
        ((self + (1 << (Q0_15 - 1))) >> Q0_15).min(255) as u8
    }
}

impl ToStorage<u16> for u32 {
    #[inline(always)]
    fn to_(self) -> u16 {
        ((self + (1 << (Q0_15 - 1))) >> Q0_15).min(u16::MAX as u32) as u16
    }
}

macro_rules! impl_to_storage_float {
    ($($t:ty),*) => {$(
        impl ToStorage<$t> for f64 {
            #[inline(always)]
            fn to_(self) -> $t {
                self.round() as $t
            }
        }
    )*};
}

impl_to_storage_float!(u8, u16);

impl ToStorage<f64> for f64 {
    #[inline(always)]
    fn to_(self) -> f64 {
        self
    }
}

impl ToStorage<f32> for f64 {
    #[inline(always)]
    fn to_(self) -> f32 {
        self as f32
    }
}

/// Performs column convolution pass for symmetrical filter
///
/// Common convolution formula O(x,y)=∑K(k)⋅I(x,y+k); where sums goes from 0...R
/// when filter is symmetric that we can half kernel reads by using formula
/// O(x,y)=(∑K(k)⋅(I(x,y+k) + I(x,y+(R-k)))) + K(R/2)⋅I(x,y+R/2); where sums goes from 0...R/2
fn filter_symmetric_column<'a, T, F>(
    row: impl Fn(usize) -> &'a [T],
    dst_row: &mut [T],
    image_size: FilterImageSize,
    kernel: &[F],
    n: usize,
) where
    T: Copy + AsPrimitive<F> + 'a,
    F: ToStorage<T>
        + Mul<F, Output = F>
        + MulAdd<F, Output = F>
        + Add<F, Output = F>
        + Default
        + Copy
        + 'static,
{
    let dst_stride = image_size.width * n;

    let length = kernel.len();
    let half_len = length / 2;

    let mut cx = 0usize;

    let coeff = kernel[half_len];

    let mut dst_rem = dst_row;

    if size_of::<T>() == 1 {
        for chunk in dst_rem.as_chunks_mut::<32>().0.iter_mut() {
            let mut store0: [F; 16] = [F::default(); 16];
            let mut store1: [F; 16] = [F::default(); 16];

            let v_src0 = &row(half_len)[cx..(cx + 16)];
            let v_src1 = &row(half_len)[(cx + 16)..(cx + 32)];

            for (dst, src) in store0.iter_mut().zip(v_src0) {
                *dst = src.as_().mul(coeff);
            }
            for (dst, src) in store1.iter_mut().zip(v_src1) {
                *dst = src.as_().mul(coeff);
            }

            for (i, &coeff) in kernel.iter().take(half_len).enumerate() {
                let other_side = length - i - 1;
                let fw_src = row(i);
                let rw_src = row(other_side);
                let fw0 = &fw_src[cx..(cx + 16)];
                let bw0 = &rw_src[cx..(cx + 16)];
                let fw1 = &fw_src[(cx + 16)..(cx + 32)];
                let bw1 = &rw_src[(cx + 16)..(cx + 32)];

                for ((dst, fw), bw) in store0.iter_mut().zip(fw0).zip(bw0) {
                    *dst = multiply_accumulate(*dst, fw.as_().add(bw.as_()), coeff);
                }

                for ((dst, fw), bw) in store1.iter_mut().zip(fw1).zip(bw1) {
                    *dst = multiply_accumulate(*dst, fw.as_().add(bw.as_()), coeff);
                }
            }

            let (shaped_dst0, shaped_dst1) = chunk.split_at_mut(16);

            for (src, dst) in store0.iter().zip(shaped_dst0.iter_mut()) {
                *dst = src.to_();
            }

            for (src, dst) in store1.iter().zip(shaped_dst1.iter_mut()) {
                *dst = src.to_();
            }

            cx += 32;
        }

        dst_rem = dst_rem.as_chunks_mut::<32>().1;
    }

    for chunk in dst_rem.as_chunks_mut::<16>().0.iter_mut() {
        let mut store: [F; 16] = [F::default(); 16];

        let v_src = &row(half_len)[cx..(cx + 16)];

        for (dst, src) in store.iter_mut().zip(v_src) {
            *dst = src.as_().mul(coeff);
        }

        for (i, &coeff) in kernel.iter().take(half_len).enumerate() {
            let other_side = length - i - 1;
            let fw = &row(i)[cx..(cx + 16)];
            let bw = &row(other_side)[cx..(cx + 16)];

            for ((dst, fw), bw) in store.iter_mut().zip(fw).zip(bw) {
                *dst = multiply_accumulate(*dst, fw.as_().add(bw.as_()), coeff);
            }
        }

        for (src, dst) in store.iter().zip(chunk.iter_mut()) {
            *dst = src.to_();
        }

        cx += 16;
    }

    dst_rem = dst_rem.as_chunks_mut::<16>().1;

    for chunk in dst_rem.as_chunks_mut::<4>().0.iter_mut() {
        let v_src = &row(half_len)[cx..(cx + 4)];

        let mut k0 = v_src[0].as_().mul(coeff);
        let mut k1 = v_src[1].as_().mul(coeff);
        let mut k2 = v_src[2].as_().mul(coeff);
        let mut k3 = v_src[3].as_().mul(coeff);

        for (i, &coeff) in kernel.iter().take(half_len).enumerate() {
            let other_side = length - i - 1;
            let fw = &row(i)[cx..(cx + 4)];
            let bw = &row(other_side)[cx..(cx + 4)];
            k0 = multiply_accumulate(k0, fw[0].as_().add(bw[0].as_()), coeff);
            k1 = multiply_accumulate(k1, fw[1].as_().add(bw[1].as_()), coeff);
            k2 = multiply_accumulate(k2, fw[2].as_().add(bw[2].as_()), coeff);
            k3 = multiply_accumulate(k3, fw[3].as_().add(bw[3].as_()), coeff);
        }

        chunk[0] = k0.to_();
        chunk[1] = k1.to_();
        chunk[2] = k2.to_();
        chunk[3] = k3.to_();
        cx += 4;
    }

    dst_rem = dst_rem.as_chunks_mut::<4>().1;

    for (chunk, x) in dst_rem.iter_mut().zip(cx..dst_stride) {
        let v_src = &row(half_len)[x..(x + 1)];

        let mut k0 = v_src[0].as_().mul(coeff);

        for (i, &coeff) in kernel.iter().take(half_len).enumerate() {
            let other_side = length - i - 1;
            let fw = &row(i)[x..(x + 1)];
            let bw = &row(other_side)[x..(x + 1)];
            k0 = multiply_accumulate(k0, fw[0].as_().add(bw[0].as_()), coeff);
        }

        *chunk = k0.to_();
    }
}

/// Performs horizontal convolution for row
///
/// Common convolution formula O(x,y)=∑K(k)⋅I(x+k,y); where sums goes from 0...R
/// when filter is symmetric that we can half kernel reads by using formula
/// O(x,y)=(∑K(k)⋅(I(x+k,y) + I(x+(R-k),y))) + K(R/2)⋅I(x+R/2,y); where sums goes from 0...R/2
fn filter_symmetric_row<T, F, const N: usize>(arena: &[T], dst_row: &mut [T], scanned_kernel: &[F])
where
    T: Copy + AsPrimitive<F> + Default,
    F: ToStorage<T>
        + Mul<Output = F>
        + MulAdd<F, Output = F>
        + Default
        + Add<F, Output = F>
        + Copy
        + 'static,
    i32: AsPrimitive<F>,
{
    let src = arena;

    let length = scanned_kernel.len();
    let half_len = length / 2;

    let hc = scanned_kernel[half_len];

    let (dst_row_chunks, remainder) = dst_row.as_chunks_mut::<4>();

    for (x, dst) in dst_row_chunks.iter_mut().enumerate() {
        let v_cx = x * 4;
        let src = &src[v_cx..];

        let chunk = &src[half_len * N..half_len * N + 4];

        let mut k0 = chunk[0].as_() * hc;
        let mut k1 = chunk[1].as_() * hc;
        let mut k2 = chunk[2].as_() * hc;
        let mut k3 = chunk[3].as_() * hc;

        // Note why here is no window operators:
        // https://github.com/image-rs/image/pull/2496#discussion_r2155171034
        for (i, &coeff) in scanned_kernel.iter().take(half_len).enumerate() {
            let other_side = length - i - 1;
            let fw = &src[(i * N)..(i * N) + 4];
            let bw = &src[(other_side * N)..(other_side * N) + 4];
            k0 = multiply_accumulate(k0, fw[0].as_() + bw[0].as_(), coeff);
            k1 = multiply_accumulate(k1, fw[1].as_() + bw[1].as_(), coeff);
            k2 = multiply_accumulate(k2, fw[2].as_() + bw[2].as_(), coeff);
            k3 = multiply_accumulate(k3, fw[3].as_() + bw[3].as_(), coeff);
        }

        dst[0] = k0.to_();
        dst[1] = k1.to_();
        dst[2] = k2.to_();
        dst[3] = k3.to_();
    }

    let dzx = dst_row_chunks.len() * 4;

    for (x, dst) in remainder.iter_mut().enumerate() {
        let v_cx = x + dzx;
        let src = &src[v_cx..];

        let mut k0 = src[half_len * N].as_() * hc;

        for (i, &coeff) in scanned_kernel.iter().take(half_len).enumerate() {
            let other_side = length - i - 1;
            let fw = &src[(i * N)..(i * N) + 1];
            let bw = &src[(other_side * N)..(other_side * N) + 1];
            k0 = multiply_accumulate(k0, fw[0].as_() + bw[0].as_(), coeff);
        }

        *dst = k0.to_();
    }
}

/// Remove symmetric zero tails in linear time, retaining the center tap.
fn trim_kernel<I: Copy + Default + PartialEq>(mut kernel: &[I]) -> &[I] {
    while kernel.len() > 1 && kernel[0] == I::default() && kernel[kernel.len() - 1] == I::default()
    {
        kernel = &kernel[1..kernel.len() - 1];
    }
    kernel
}

/// Quantize each symmetric pair from cumulative weights, leaving the exact
/// residual for the center. Cumulative rounding limits the error in a group
/// of neighboring taps, and the full kernel always sums to 1 << Q0_15.
fn quantize_kernel(kernel: &[f64]) -> Vec<u32> {
    let scale = 1u32 << Q0_15;
    let center = kernel.len() / 2;
    let mut output = vec![0; kernel.len()];
    let mut sum = 0.0;
    let mut quantized_sum = 0;
    for (i, &weight) in kernel[..center].iter().enumerate() {
        sum += weight * f64::from(scale);
        let next = (sum.round() as u32).min(scale / 2);
        output[i] = next - quantized_sum;
        output[kernel.len() - i - 1] = output[i];
        quantized_sum = next;
    }
    output[center] = scale - 2 * quantized_sum;
    output
}

/// Separable clamp-edge convolution. Horizontally filter each real row once
/// and retain as many rows as the vertical window can reference. Edge taps
/// share the same row instead of allocating or filtering copies of it.
fn filter_rows<T, F, const N: usize>(
    image_size: FilterImageSize,
    row_kernel: &[F],
    column_kernel: &[F],
    mut read_row: impl FnMut(usize, &mut [T]),
    mut write_row: impl FnMut(usize, &[T]),
) -> Result<(), ImageError>
where
    T: Copy + Default + AsPrimitive<F>,
    F: ToStorage<T>
        + Mul<F, Output = F>
        + Add<F, Output = F>
        + MulAdd<F, Output = F>
        + PartialEq
        + Default
        + Copy
        + 'static,
    i32: AsPrimitive<F>,
{
    let FilterImageSize { width, height } = image_size;
    if width == 0 || height == 0 {
        return Ok(());
    }
    let row_kernel = trim_kernel(row_kernel);
    let column_kernel = trim_kernel(column_kernel);
    let pad_x = row_kernel.len() / 2;
    let pad_y = column_kernel.len() / 2;

    let stride = width.safe_mul(N)?;
    let row_slots = height.min(column_kernel.len());
    let mut buffer = vec![T::default(); row_slots.safe_mul(stride)?];
    let mut horizontal = vec![T::default(); stride.safe_add(pad_x.safe_mul(2 * N)?)?];
    let mut vertical = vec![T::default(); stride];
    let mut row_offsets = vec![0; column_kernel.len()];
    let mut loaded = 0;

    for y in 0..height {
        let last_row = y.saturating_add(pad_y).min(height - 1);
        while loaded <= last_row {
            let (before, rest) = horizontal.split_at_mut(pad_x * N);
            let (row, after) = rest.split_at_mut(stride);
            read_row(loaded, row);
            for chunk in before.as_chunks_mut::<N>().0 {
                chunk.copy_from_slice(&row[..N]);
            }
            for chunk in after.as_chunks_mut::<N>().0 {
                chunk.copy_from_slice(&row[stride - N..]);
            }
            let start = (loaded % row_slots) * stride;
            filter_symmetric_row::<T, F, N>(
                &horizontal,
                &mut buffer[start..start + stride],
                row_kernel,
            );
            loaded += 1;
        }

        for (k, offset) in row_offsets.iter_mut().enumerate() {
            let row_y = if k < pad_y {
                y.saturating_sub(pad_y - k)
            } else {
                y.saturating_add(k - pad_y).min(height - 1)
            };
            *offset = (row_y % row_slots) * stride;
        }
        filter_symmetric_column(
            |i| &buffer[row_offsets[i]..row_offsets[i] + stride],
            &mut vertical,
            image_size,
            column_kernel,
            N,
        );
        write_row(y, &vertical);
    }

    Ok(())
}

pub(crate) trait GaussianSample: Copy + Default {
    fn filter<const N: usize>(
        image_size: FilterImageSize,
        row_kernel: &[f64],
        column_kernel: &[f64],
        read_row: impl FnMut(usize, &mut [Self]),
        write_row: impl FnMut(usize, &[Self]),
    ) -> Result<(), ImageError>;
}

macro_rules! impl_integer_gaussian {
    ($($t:ty),*) => {$(
        impl GaussianSample for $t {
            fn filter<const N: usize>(
                size: FilterImageSize,
                row_kernel: &[f64],
                column_kernel: &[f64],
                read_row: impl FnMut(usize, &mut [Self]),
                write_row: impl FnMut(usize, &[Self]),
            ) -> Result<(), ImageError> {
                // Bound the error of Q15 for wide kernels: quantization error
                // otherwise grows with the number of taps. The wide-kernel
                // path keeps precision but still stores typed intermediate rows.
                if row_kernel.len().max(column_kernel.len()) > 127 {
                    filter_rows::<Self, f64, N>(size, row_kernel, column_kernel, read_row, write_row)
                } else {
                    filter_rows::<Self, u32, N>(
                        size,
                        &quantize_kernel(row_kernel),
                        &quantize_kernel(column_kernel),
                        read_row,
                        write_row,
                    )
                }
            }
        }
    )*};
}

impl_integer_gaussian!(u8, u16);

macro_rules! impl_float_gaussian {
    ($($t:ty),*) => {$(
        impl GaussianSample for $t {
            fn filter<const N: usize>(
                size: FilterImageSize,
                row_kernel: &[f64],
                column_kernel: &[f64],
                read_row: impl FnMut(usize, &mut [Self]),
                write_row: impl FnMut(usize, &[Self]),
            ) -> Result<(), ImageError> {
                filter_rows::<Self, f64, N>(size, row_kernel, column_kernel, read_row, write_row)
            }
        }
    )*};
}

impl_float_gaussian!(f32, f64);
