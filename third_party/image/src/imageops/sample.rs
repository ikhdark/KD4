//! Functions and filters for the sampling of pixels.

// See http://cs.brown.edu/courses/cs123/lectures/08_Image_Processing_IV.pdf
// for some of the theory behind image scaling and convolution

use num_traits::ToPrimitive;
use std::f32;

use crate::imageops::filter_1d::{FilterImageSize, GaussianSample};
use crate::traits::{Enlargeable, Pixel, Primitive};
use crate::{DynamicImage, GenericImage, GenericImageView, ImageBuffer, Rgba32FImage};

use super::is_float_sample;

/// Available Sampling Filters.
///
/// ## Examples
///
/// To test the different sampling filters on a real example, you can find two
/// examples called
/// [`scaledown`](https://github.com/image-rs/image/tree/main/examples/scaledown)
/// and
/// [`scaleup`](https://github.com/image-rs/image/tree/main/examples/scaleup)
/// in the `examples` directory of the crate source code.
///
/// Here is a 3.58 MiB
/// [test image](https://github.com/image-rs/image/blob/main/examples/scaledown/test.jpg)
/// that has been scaled down to 300x225 px:
///
/// <!-- NOTE: To test new test images locally, replace the GitHub path with `../../../docs/` -->
/// <div style="display: flex; flex-wrap: wrap; align-items: flex-start;">
///   <div style="margin: 0 8px 8px 0;">
///     <img src="https://raw.githubusercontent.com/image-rs/image/main/examples/scaledown/scaledown-test-near.png" title="Nearest"><br>
///     Nearest Neighbor
///   </div>
///   <div style="margin: 0 8px 8px 0;">
///     <img src="https://raw.githubusercontent.com/image-rs/image/main/examples/scaledown/scaledown-test-tri.png" title="Triangle"><br>
///     Linear: Triangle
///   </div>
///   <div style="margin: 0 8px 8px 0;">
///     <img src="https://raw.githubusercontent.com/image-rs/image/main/examples/scaledown/scaledown-test-cmr.png" title="CatmullRom"><br>
///     Cubic: Catmull-Rom
///   </div>
///   <div style="margin: 0 8px 8px 0;">
///     <img src="https://raw.githubusercontent.com/image-rs/image/main/examples/scaledown/scaledown-test-gauss.png" title="Gaussian"><br>
///     Gaussian
///   </div>
///   <div style="margin: 0 8px 8px 0;">
///     <img src="https://raw.githubusercontent.com/image-rs/image/main/examples/scaledown/scaledown-test-lcz2.png" title="Lanczos3"><br>
///     Lanczos with window 3
///   </div>
/// </div>
///
/// ## Speed
///
/// Time required to create each of the examples above, tested on an Intel
/// i7-4770 CPU with Rust 1.37 in release mode:
///
/// <table style="width: auto;">
///   <tr>
///     <th>Nearest</th>
///     <td>31 ms</td>
///   </tr>
///   <tr>
///     <th>Triangle</th>
///     <td>414 ms</td>
///   </tr>
///   <tr>
///     <th>CatmullRom</th>
///     <td>817 ms</td>
///   </tr>
///   <tr>
///     <th>Gaussian</th>
///     <td>1180 ms</td>
///   </tr>
///   <tr>
///     <th>Lanczos3</th>
///     <td>1170 ms</td>
///   </tr>
/// </table>
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum FilterType {
    /// Nearest Neighbor
    Nearest,

    /// Linear Filter
    Triangle,

    /// Cubic Filter
    CatmullRom,

    /// Gaussian Filter
    Gaussian,

    /// Lanczos with window 3
    Lanczos3,
}

/// A Representation of a separable filter.
pub(crate) struct Filter<'a> {
    /// The filter's filter function.
    pub(crate) kernel: Box<dyn Fn(f32) -> f32 + 'a>,

    /// The window on which this filter operates.
    pub(crate) support: f32,
}

fn from_filtered<S: Primitive>(value: f64, round: bool) -> S {
    if is_float_sample::<S>() {
        return num_traits::NumCast::from(value).unwrap();
    }
    let value = if round { value.round() } else { value };
    let min = S::DEFAULT_MIN_VALUE;
    let max = S::DEFAULT_MAX_VALUE;
    if value <= min.to_f64().unwrap() {
        min
    } else if value >= max.to_f64().unwrap() {
        max
    } else {
        num_traits::NumCast::from(value).unwrap_or(max)
    }
}

// sinc function: the ideal sampling filter.
fn sinc(t: f32) -> f32 {
    let a = t * f32::consts::PI;

    if t == 0.0 {
        1.0
    } else {
        a.sin() / a
    }
}

// lanczos kernel function. A windowed sinc function.
fn lanczos(x: f32, t: f32) -> f32 {
    if x.abs() < t {
        sinc(x) * sinc(x / t)
    } else {
        0.0
    }
}

// Calculate a splice based on the b and c parameters.
// from authors Mitchell and Netravali.
fn bc_cubic_spline(x: f32, b: f32, c: f32) -> f32 {
    let a = x.abs();

    let k = if a < 1.0 {
        (12.0 - 9.0 * b - 6.0 * c) * a.powi(3)
            + (-18.0 + 12.0 * b + 6.0 * c) * a.powi(2)
            + (6.0 - 2.0 * b)
    } else if a < 2.0 {
        (-b - 6.0 * c) * a.powi(3)
            + (6.0 * b + 30.0 * c) * a.powi(2)
            + (-12.0 * b - 48.0 * c) * a
            + (8.0 * b + 24.0 * c)
    } else {
        0.0
    };

    k / 6.0
}

/// The Gaussian Function.
/// ```r``` is the standard deviation.
pub(crate) fn gaussian(x: f32, r: f32) -> f32 {
    ((2.0 * f32::consts::PI).sqrt() * r).recip() * (-x.powi(2) / (2.0 * r.powi(2))).exp()
}

/// Calculate the lanczos kernel with a window of 3
pub(crate) fn lanczos3_kernel(x: f32) -> f32 {
    lanczos(x, 3.0)
}

/// Calculate the gaussian function with a
/// standard deviation of 0.5
pub(crate) fn gaussian_kernel(x: f32) -> f32 {
    gaussian(x, 0.5)
}

/// Calculate the Catmull-Rom cubic spline.
/// Also known as a form of `BiCubic` sampling in two dimensions.
pub(crate) fn catmullrom_kernel(x: f32) -> f32 {
    bc_cubic_spline(x, 0.0, 0.5)
}

/// Calculate the triangle function.
/// Also known as `BiLinear` sampling in two dimensions.
pub(crate) fn triangle_kernel(x: f32) -> f32 {
    if x.abs() < 1.0 {
        1.0 - x.abs()
    } else {
        0.0
    }
}

// Evaluate each destination coordinate along one axis. Both passes use the
// same sample locations, support, and normalization irrespective of pass order.
fn resample_axis<P: Pixel, const HORIZONTAL: bool>(
    source: &impl GenericImageView<Pixel = P>,
    new_length: u32,
    targets: std::ops::Range<u32>,
    filter: &Filter<'_>,
    mut put: impl FnMut(u32, u32, [f32; 4]),
) {
    let (width, height) = source.dimensions();
    let (length, other_length) = if HORIZONTAL {
        (width, height)
    } else {
        (height, width)
    };
    let ratio = length as f32 / new_length as f32;
    let scale = ratio.max(1.0);
    let support = filter.support * scale;
    let mut weights = Vec::new();

    for (offset, target) in targets.enumerate() {
        let offset = offset as u32;
        let center = (target as f32 + 0.5) * ratio;
        let left = ((center - support).floor() as u32).min(length - 1);
        let right = ((center + support).ceil() as u32).clamp(left + 1, length);
        let center = center - 0.5;

        weights.clear();
        let mut sum = 0.0;
        for sample in left..right {
            let weight = (filter.kernel)((sample as f32 - center) / scale);
            weights.push(weight);
            sum += weight;
        }
        for weight in &mut weights {
            *weight /= sum;
        }

        for other in 0..other_length {
            let mut total = [0.0; 4];
            for (i, weight) in weights.iter().enumerate() {
                let sample = left + i as u32;
                let p = if HORIZONTAL {
                    source.get_pixel(sample, other)
                } else {
                    source.get_pixel(other, sample)
                };
                #[allow(deprecated)]
                let (a, b, c, d) = p.channels4();
                for (total, channel) in total.iter_mut().zip([a, b, c, d]) {
                    *total += channel.to_f32().unwrap() * weight;
                }
            }
            if HORIZONTAL {
                put(offset, other, total);
            } else {
                put(other, offset, total);
            }
        }
    }
}

/// Linearly sample from an image using coordinates in [0, 1].
pub fn sample_bilinear<P: Pixel>(
    img: &impl GenericImageView<Pixel = P>,
    u: f32,
    v: f32,
) -> Option<P> {
    if ![u, v].iter().all(|c| (0.0..=1.0).contains(c)) {
        return None;
    }

    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }

    let x = normalized_sample_coordinate(u, w);
    let y = normalized_sample_coordinate(v, h);
    interpolate_bilinear_impl(img, x, y)
}

/// Sample from an image using coordinates in [0, 1], taking the nearest coordinate.
pub fn sample_nearest<P: Pixel>(
    img: &impl GenericImageView<Pixel = P>,
    u: f32,
    v: f32,
) -> Option<P> {
    if ![u, v].iter().all(|c| (0.0..=1.0).contains(c)) {
        return None;
    }

    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let x = normalized_sample_coordinate(u, w).round() as u32;
    let y = normalized_sample_coordinate(v, h).round() as u32;
    Some(img.get_pixel(x, y))
}

fn normalized_sample_coordinate(value: f32, length: u32) -> f64 {
    if length <= (1 << <f32>::MANTISSA_DIGITS) {
        // Preserve existing normalized-coordinate rounding for ordinary images.
        f64::from((length as f32 * value - 0.5).clamp(0.0, (length - 1) as f32))
    } else {
        (f64::from(length) * f64::from(value) - 0.5).clamp(0.0, f64::from(length - 1))
    }
}

/// Sample from an image using coordinates in [0, w-1] and [0, h-1], taking the
/// nearest pixel.
///
/// Coordinates outside the image bounds will return `None`, however the
/// behavior for points within half a pixel of the image bounds may change in
/// the future.
pub fn interpolate_nearest<P: Pixel>(
    img: &impl GenericImageView<Pixel = P>,
    x: f32,
    y: f32,
) -> Option<P> {
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    if !(0.0..=f64::from(w - 1)).contains(&f64::from(x))
        || !(0.0..=f64::from(h - 1)).contains(&f64::from(y))
    {
        return None;
    }

    Some(img.get_pixel(x.round() as u32, y.round() as u32))
}

/// Linearly sample from an image using coordinates in [0, w-1] and [0, h-1].
pub fn interpolate_bilinear<P: Pixel>(
    img: &impl GenericImageView<Pixel = P>,
    x: f32,
    y: f32,
) -> Option<P> {
    interpolate_bilinear_impl(img, f64::from(x), f64::from(y))
}

fn interpolate_bilinear_impl<P: Pixel>(
    img: &impl GenericImageView<Pixel = P>,
    x: f64,
    y: f64,
) -> Option<P> {
    // assumption needed for correctness of pixel creation
    assert!(P::CHANNEL_COUNT <= 4);

    let (w, h) = img.dimensions();
    if w == 0
        || h == 0
        || !(0.0..=f64::from(w - 1)).contains(&x)
        || !(0.0..=f64::from(h - 1)).contains(&y)
    {
        return None;
    }

    // keep these as integers, for fewer FLOPs
    let uf = x.floor() as u32;
    let vf = y.floor() as u32;
    let uc = (uf + 1).min(w - 1);
    let vc = (vf + 1).min(h - 1);

    // clamp coords to the range of the image
    let mut sxx = [[0.; 4]; 4];

    // do not use Array::map, as it can be slow with high stack usage,
    // for [[f32; 4]; 4].

    // convert samples to f32
    // currently rgba is the largest one,
    // so just store as many items as necessary,
    // because there's not a simple way to be generic over all of them.
    let mut compute = |u: u32, v: u32, i| {
        let s = img.get_pixel(u, v);
        for (j, c) in s.channels().iter().enumerate() {
            sxx[j][i] = c.to_f32().unwrap();
        }
        s
    };

    // hacky reuse since cannot construct a generic Pixel
    let mut out: P = compute(uf, vf, 0);
    compute(uf, vc, 1);
    compute(uc, vf, 2);
    compute(uc, vc, 3);

    // weights, the later two are independent from the first 2 for better vectorization.
    let ufw = (x - f64::from(uf)) as f32;
    let vfw = (y - f64::from(vf)) as f32;
    let ucw = 1.0 - ufw;
    let vcw = 1.0 - vfw;

    // https://en.wikipedia.org/wiki/Bilinear_interpolation#Weighted_mean
    // the distance between pixels is 1 so there is no denominator
    let wff = ucw * vcw;
    let wfc = ucw * vfw;
    let wcf = ufw * vcw;
    let wcc = ufw * vfw;
    // was originally assert, but is actually not a cheap computation
    debug_assert!(f32::abs((wff + wfc + wcf + wcc) - 1.) < 1e-3);

    for (i, c) in out.channels_mut().iter_mut().enumerate() {
        let v = wff * sxx[i][0] + wfc * sxx[i][1] + wcf * sxx[i][2] + wcc * sxx[i][3];
        *c = from_filtered(f64::from(v), true);
    }

    Some(out)
}

/// Accumulate integer blocks exactly and floating blocks without integer bias.
enum ThumbnailSum {
    Integer([i128; 4]),
    Float([f64; 4]),
}

impl ThumbnailSum {
    fn new<S: Primitive>() -> Self {
        if is_float_sample::<S>() {
            Self::Float([0.0; 4])
        } else {
            Self::Integer([0; 4])
        }
    }

    fn add_pixel<P: Pixel>(&mut self, pixel: P) {
        #[allow(deprecated)]
        let (a, b, c, d) = pixel.channels4();
        match self {
            Self::Integer(sum) => {
                for (sum, sample) in sum.iter_mut().zip([a, b, c, d]) {
                    *sum += sample.to_i128().unwrap();
                }
            }
            Self::Float(sum) => {
                for (sum, sample) in sum.iter_mut().zip([a, b, c, d]) {
                    *sum += sample.to_f64().unwrap();
                }
            }
        }
    }

    fn rounded_average<S: Primitive>(self, count: u64) -> [S; 4] {
        match self {
            Self::Integer(sum) => {
                let count = i128::from(count);
                sum.map(|total| {
                    num_traits::NumCast::from((total + count / 2).div_euclid(count)).unwrap()
                })
            }
            Self::Float(sum) => {
                sum.map(|total| num_traits::NumCast::from(total / count as f64).unwrap())
            }
        }
    }

    fn mix<S: Primitive>(self, other: Self, count: u32, fraction: f64) -> [S; 4] {
        let into_float = |sum| match sum {
            Self::Integer(sum) => sum.map(|v| v as f64),
            Self::Float(sum) => sum,
        };
        let a = into_float(self);
        let b = into_float(other);
        let wa = (1.0 - fraction) / f64::from(count);
        let wb = fraction / f64::from(count);
        std::array::from_fn(|i| from_filtered(wa * a[i] + wb * b[i], false))
    }
}

/// Resize the supplied image to the specific dimensions.
///
/// For downscaling, this method uses a fast integer algorithm where each source pixel contributes
/// to exactly one target pixel.  May give aliasing artifacts if new size is close to old size.
///
/// In case the current width is smaller than the new width or similar for the height, another
/// strategy is used instead.  For each pixel in the output, a rectangular region of the input is
/// determined, just as previously.  But when no input pixel is part of this region, the nearest
/// pixels are interpolated instead.
///
/// For speed reasons, all interpolation is performed linearly over the colour values.  It will not
/// take the pixel colour spaces into account.
pub fn thumbnail<I, P, S>(image: &I, new_width: u32, new_height: u32) -> ImageBuffer<P, Vec<S>>
where
    I: GenericImageView<Pixel = P>,
    P: Pixel<Subpixel = S> + 'static,
    S: Primitive + Enlargeable + 'static,
{
    let (width, height) = image.dimensions();
    let mut out = image.buffer_with_dimensions(new_width, new_height);

    if height == 0 || width == 0 || new_width == 0 || new_height == 0 {
        return out;
    }

    let x_ratio = f64::from(width) / f64::from(new_width);
    let y_ratio = f64::from(height) / f64::from(new_height);
    let edge = |index, source, target| {
        (u64::from(index) * u64::from(source)).div_ceil(u64::from(target)) as u32
    };

    for outy in 0..new_height {
        let bottom = edge(outy, height, new_height).min(height - 1);
        let top = edge(outy + 1, height, new_height);

        for outx in 0..new_width {
            let left = edge(outx, width, new_width).min(width - 1);
            let right = edge(outx + 1, width, new_width);

            let avg = if bottom != top && left != right {
                thumbnail_sample_block(image, left, right, bottom, top)
            } else if bottom != top {
                let fraction = (f64::from(outx) + 0.5) * x_ratio - f64::from(right - 1);
                thumbnail_sample_fraction_horizontal(image, right - 1, fraction, bottom, top)
            } else if left != right {
                let fraction = (f64::from(outy) + 0.5) * y_ratio - f64::from(top - 1);
                thumbnail_sample_fraction_vertical(image, left, right, top - 1, fraction)
            } else {
                let x = (f64::from(outx) + 0.5) * x_ratio - f64::from(right - 1);
                let y = (f64::from(outy) + 0.5) * y_ratio - f64::from(top - 1);
                thumbnail_sample_fraction_both(image, right - 1, top - 1, x, y)
            };

            #[allow(deprecated)]
            let pixel = Pixel::from_channels(avg[0], avg[1], avg[2], avg[3]);
            out.put_pixel(outx, outy, pixel);
        }
    }

    out
}

/// Get a pixel for a thumbnail where the input window encloses at least a full pixel.
fn thumbnail_sample_block<I, P, S>(
    image: &I,
    left: u32,
    right: u32,
    bottom: u32,
    top: u32,
) -> [S; 4]
where
    I: GenericImageView<Pixel = P>,
    P: Pixel<Subpixel = S>,
    S: Primitive,
{
    let mut sum = ThumbnailSum::new::<S>();
    for y in bottom..top {
        for x in left..right {
            sum.add_pixel(image.get_pixel(x, y));
        }
    }

    let count = u64::from(right - left) * u64::from(top - bottom);
    sum.rounded_average(count)
}

/// Get a thumbnail pixel where the input window encloses at least a vertical pixel.
fn thumbnail_sample_fraction_horizontal<I, P, S>(
    image: &I,
    left: u32,
    fraction: f64,
    bottom: u32,
    top: u32,
) -> [S; 4]
where
    I: GenericImageView<Pixel = P>,
    P: Pixel<Subpixel = S>,
    S: Primitive,
{
    let mut a = ThumbnailSum::new::<S>();
    let mut b = ThumbnailSum::new::<S>();
    for y in bottom..top {
        a.add_pixel(image.get_pixel(left, y));
        b.add_pixel(image.get_pixel(left + 1, y));
    }
    a.mix(b, top - bottom, fraction)
}

/// Get a thumbnail pixel where the input window encloses at least a horizontal pixel.
fn thumbnail_sample_fraction_vertical<I, P, S>(
    image: &I,
    left: u32,
    right: u32,
    bottom: u32,
    fraction: f64,
) -> [S; 4]
where
    I: GenericImageView<Pixel = P>,
    P: Pixel<Subpixel = S>,
    S: Primitive,
{
    let mut a = ThumbnailSum::new::<S>();
    let mut b = ThumbnailSum::new::<S>();
    for x in left..right {
        a.add_pixel(image.get_pixel(x, bottom));
        b.add_pixel(image.get_pixel(x, bottom + 1));
    }
    a.mix(b, right - left, fraction)
}

/// Get a single pixel for a thumbnail where the input window does not enclose any full pixel.
fn thumbnail_sample_fraction_both<I, P, S>(
    image: &I,
    left: u32,
    bottom: u32,
    x: f64,
    y: f64,
) -> [S; 4]
where
    I: GenericImageView<Pixel = P>,
    P: Pixel<Subpixel = S>,
    S: Primitive,
{
    let weights = [(1.0 - x) * (1.0 - y), x * (1.0 - y), (1.0 - x) * y, x * y];
    let mut values = [0.0; 4];
    for ((dx, dy), weight) in [(0, 0), (1, 0), (0, 1), (1, 1)].into_iter().zip(weights) {
        #[allow(deprecated)]
        let (a, b, c, d) = image.get_pixel(left + dx, bottom + dy).channels4();
        for (value, sample) in values.iter_mut().zip([a, b, c, d]) {
            *value += weight * sample.to_f64().unwrap();
        }
    }
    values.map(|value| from_filtered(value, false))
}

/// Apply a 3x3 filter to the interior, leaving border pixels unchanged.
///
/// If an axis is shorter than three pixels, the entire image is unchanged.
///
/// # Arguments:
///
/// * `image` - source image.
/// * `kernel` - is an array of the filter weights of length 9.
///
/// This method typically assumes that the input is scene-linear light.
/// If it is not, color distortion may occur.
pub fn filter3x3<I, P, S>(image: &I, kernel: &[f32]) -> ImageBuffer<P, Vec<S>>
where
    I: GenericImageView<Pixel = P>,
    P: Pixel<Subpixel = S> + 'static,
    S: Primitive + 'static,
{
    // The kernel's input positions relative to the current pixel.
    let taps: &[(isize, isize)] = &[
        (-1, -1),
        (0, -1),
        (1, -1),
        (-1, 0),
        (0, 0),
        (1, 0),
        (-1, 1),
        (0, 1),
        (1, 1),
    ];

    let (width, height) = image.dimensions();
    let mut out = image.buffer_like();

    if width == 0 || height == 0 {
        return out;
    }
    // Copy both pairs of opposite borders, avoiding a full copy of the interior.
    for x in 0..width {
        out.put_pixel(x, 0, image.get_pixel(x, 0));
        if height > 1 {
            out.put_pixel(x, height - 1, image.get_pixel(x, height - 1));
        }
    }
    for y in 1..height - 1 {
        out.put_pixel(0, y, image.get_pixel(0, y));
        if width > 1 {
            out.put_pixel(width - 1, y, image.get_pixel(width - 1, y));
        }
    }

    let inverse_sum = match kernel.iter().sum() {
        0.0 => 1.0,
        sum => 1.0 / sum,
    };

    for y in 1..height - 1 {
        for x in 1..width - 1 {
            let mut t = (0.0, 0.0, 0.0, 0.0);

            // TODO: There is no need to recalculate the kernel for each pixel.
            // Only a subtract and addition is needed for pixels after the first
            // in each row.
            for (&k, &(a, b)) in kernel.iter().zip(taps.iter()) {
                let x0 = x as isize + a;
                let y0 = y as isize + b;

                let p = image.get_pixel(x0 as u32, y0 as u32);

                #[allow(deprecated)]
                let (k1, k2, k3, k4) = p.channels4();

                let vec: (f32, f32, f32, f32) = (
                    num_traits::NumCast::from(k1).unwrap(),
                    num_traits::NumCast::from(k2).unwrap(),
                    num_traits::NumCast::from(k3).unwrap(),
                    num_traits::NumCast::from(k4).unwrap(),
                );

                t.0 += vec.0 * k;
                t.1 += vec.1 * k;
                t.2 += vec.2 * k;
                t.3 += vec.3 * k;
            }

            let (t1, t2, t3, t4) = (
                t.0 * inverse_sum,
                t.1 * inverse_sum,
                t.2 * inverse_sum,
                t.3 * inverse_sum,
            );

            #[allow(deprecated)]
            let t = Pixel::from_channels(
                from_filtered(f64::from(t1), false),
                from_filtered(f64::from(t2), false),
                from_filtered(f64::from(t3), false),
                from_filtered(f64::from(t4), false),
            );

            out.put_pixel(x, y, t);
        }
    }

    out
}

/// Resize the supplied image to the specified dimensions.
///
/// # Arguments:
///
/// * `nwidth` - new image width.
/// * `nheight` - new image height.
/// * `filter` -  is the sampling filter to use, see [FilterType] for mor information.
///
/// This method assumes alpha pre-multiplication for images that contain non-constant alpha.
///
/// This method typically assumes that the input is scene-linear light.
/// If it is not, color distortion may occur.
pub fn resize<I: GenericImageView>(
    image: &I,
    nwidth: u32,
    nheight: u32,
    filter: FilterType,
) -> ImageBuffer<I::Pixel, Vec<<I::Pixel as Pixel>::Subpixel>>
where
    I::Pixel: 'static,
    <I::Pixel as Pixel>::Subpixel: 'static,
{
    let region = crate::math::Rect { x: 0, y: 0, width: nwidth, height: nheight };
    resize_region(image, (nwidth, nheight), region, filter)
}

// Evaluate only the retained destination coordinates. Still use the full scaled
// size for weights, and the full scaled size to pick pass order for rounding.
pub(crate) fn resize_region<I: GenericImageView>(
    image: &I,
    (nwidth, nheight): (u32, u32),
    region: crate::math::Rect,
    filter: FilterType,
) -> ImageBuffer<I::Pixel, Vec<<I::Pixel as Pixel>::Subpixel>>
where
    I::Pixel: 'static,
    <I::Pixel as Pixel>::Subpixel: 'static,
{
    let (width, height) = image.dimensions();
    let mut out = image.buffer_with_dimensions(region.width, region.height);
    if width == 0 || height == 0 || region.width == 0 || region.height == 0 {
        return out;
    }
    let x_span = region.x..region.x + region.width;
    let y_span = region.y..region.y + region.height;

    if (nwidth, nheight) == (width, height) {
        if (region.width, region.height) == (width, height) {
            out.copy_from(image, 0, 0).unwrap();
        } else {
            for (x, y, pixel) in out.enumerate_pixels_mut() {
                *pixel = image.get_pixel(region.x + x, region.y + y);
            }
        }
        return out;
    }
    if filter == FilterType::Nearest {
        // The destination center selects exactly one source pixel. Use integer
        // arithmetic so neither large coordinates nor wide samples lose precision.
        let at = |target, source_len, target_len| {
            let center = 2 * u128::from(target) + 1;
            (center * u128::from(source_len) / (2 * u128::from(target_len))) as u32
        };
        for (x, y, pixel) in out.enumerate_pixels_mut() {
            *pixel = image.get_pixel(at(region.x + x, width, nwidth), at(region.y + y, height, nheight));
        }
        return out;
    }

    let method = match filter {
        FilterType::Nearest => unreachable!(),
        FilterType::Triangle => Filter {
            kernel: Box::new(triangle_kernel),
            support: 1.0,
        },
        FilterType::CatmullRom => Filter {
            kernel: Box::new(catmullrom_kernel),
            support: 2.0,
        },
        FilterType::Gaussian => Filter {
            kernel: Box::new(gaussian_kernel),
            support: 3.0,
        },
        FilterType::Lanczos3 => Filter {
            kernel: Box::new(lanczos3_kernel),
            support: 3.0,
        },
    };

    let mut write_output = |x, y, samples: [f32; 4]| {
        let [a, b, c, d] = samples.map(|v| from_filtered(f64::from(v), true));
        #[allow(deprecated)]
        let p = Pixel::from_channels(a, b, c, d);
        out.put_pixel(x, y, p);
    };

    // Use the smaller intermediate. Keep the original vertical-first order on ties.
    if u64::from(nwidth) * u64::from(height) < u64::from(width) * u64::from(nheight) {
        let mut tmp = Rgba32FImage::new(region.width, height);
        resample_axis::<_, true>(image, nwidth, x_span, &method, |x, y, values| {
            tmp.put_pixel(x, y, crate::Rgba(values));
        });
        resample_axis::<_, false>(&tmp, nheight, y_span, &method, &mut write_output);
    } else {
        let mut tmp = Rgba32FImage::new(width, region.height);
        resample_axis::<_, false>(image, nheight, y_span, &method, |x, y, values| {
            tmp.put_pixel(x, y, crate::Rgba(values));
        });
        resample_axis::<_, true>(&tmp, nwidth, x_span, &method, &mut write_output);
    }
    out
}

/// Performs a Gaussian blur on the supplied image.
///
/// # Arguments
///
///  - `sigma` - gaussian bell flattening level.
///
/// Use [`crate::imageops::fast_blur()`] for a faster but less
/// accurate version.
/// This method assumes alpha pre-multiplication for images that contain non-constant alpha.
/// This method typically assumes that the input is scene-linear light.
/// If it is not, color distortion may occur.
pub fn blur<I: GenericImageView>(
    image: &I,
    sigma: f32,
) -> ImageBuffer<I::Pixel, Vec<<I::Pixel as Pixel>::Subpixel>>
where
    I::Pixel: 'static,
{
    gaussian_blur_indirect(
        image,
        GaussianBlurParameters::new_from_sigma(if sigma == 0.0 { 0.8 } else { sigma }),
    )
}

/// Performs a Gaussian blur on the supplied image.
///
/// # Arguments
///
///  - `parameters` - see [GaussianBlurParameters] for more info.
///
/// This method assumes alpha pre-multiplication for images that contain non-constant alpha.
/// This method typically assumes that the input is scene-linear light.
/// If it is not, color distortion may occur.
pub fn blur_advanced<I: GenericImageView>(
    image: &I,
    parameters: GaussianBlurParameters,
) -> ImageBuffer<I::Pixel, Vec<<I::Pixel as Pixel>::Subpixel>>
where
    I::Pixel: 'static,
{
    gaussian_blur_indirect(image, parameters)
}

fn get_gaussian_kernel_1d(width: usize, sigma: f32) -> Vec<f64> {
    let mut kernel = vec![0.0; width];
    let center = width / 2;
    let sigma = f64::from(sigma);
    kernel[center] = 1.0;
    let mut sum = 1.0;
    for offset in 1..=center {
        let weight = (-0.5 * (offset as f64 / sigma).powi(2)).exp();
        kernel[center - offset] = weight;
        kernel[center + offset] = weight;
        sum += 2.0 * weight;
    }
    for weight in &mut kernel {
        *weight /= sum;
    }
    kernel
}

/// Holds analytical gaussian blur representation
#[derive(Copy, Clone, PartialOrd, PartialEq)]
pub struct GaussianBlurParameters {
    /// X-axis kernel, must be odd
    x_axis_kernel_size: u32,
    /// X-axis sigma, must > 0, not subnormal, and not NaN
    x_axis_sigma: f32,
    /// Y-axis kernel, must be odd
    y_axis_kernel_size: u32,
    /// Y-axis sigma, must > 0, not subnormal, and not NaN
    y_axis_sigma: f32,
}

impl GaussianBlurParameters {
    /// Built-in smoothing kernel with size 3.
    pub const SMOOTHING_3: GaussianBlurParameters = GaussianBlurParameters {
        x_axis_kernel_size: 3,
        x_axis_sigma: 0.8,
        y_axis_kernel_size: 3,
        y_axis_sigma: 0.8,
    };

    /// Built-in smoothing kernel with size 5.
    pub const SMOOTHING_5: GaussianBlurParameters = GaussianBlurParameters {
        x_axis_kernel_size: 5,
        x_axis_sigma: 1.1,
        y_axis_kernel_size: 5,
        y_axis_sigma: 1.1,
    };

    /// Built-in smoothing kernel with size 7.
    pub const SMOOTHING_7: GaussianBlurParameters = GaussianBlurParameters {
        x_axis_kernel_size: 7,
        x_axis_sigma: 1.4,
        y_axis_kernel_size: 7,
        y_axis_sigma: 1.4,
    };

    /// Creates a new parameters set from radius only.
    pub fn new_from_radius(radius: f32) -> GaussianBlurParameters {
        // Previous implementation was allowing passing 0 so we'll allow here also.
        assert!(radius >= 0.0);
        if radius != 0. {
            assert!(
                radius.is_normal(),
                "Radius do not allow infinities, NaNs or subnormals"
            );
        }
        GaussianBlurParameters::new_from_kernel_size(radius * 2. + 1.)
    }

    /// Creates a new parameters set from kernel size only.
    ///
    /// Kernel size will be rounded to nearest odd, and used with fraction
    /// to compute accurate required sigma.
    pub fn new_from_kernel_size(kernel_size: f32) -> GaussianBlurParameters {
        assert!(
            kernel_size > 0.,
            "Kernel size do not allow infinities, zeros, NaNs or subnormals or negatives"
        );
        assert!(
            kernel_size.is_normal(),
            "Kernel size do not allow infinities, zeros, NaNs or subnormals or negatives"
        );
        let i_kernel_size = GaussianBlurParameters::round_to_nearest_odd(kernel_size);
        assert_ne!(i_kernel_size % 2, 0, "Kernel size must be odd");
        let v_sigma = GaussianBlurParameters::sigma_size(kernel_size);
        GaussianBlurParameters {
            x_axis_kernel_size: i_kernel_size,
            x_axis_sigma: v_sigma,
            y_axis_kernel_size: i_kernel_size,
            y_axis_sigma: v_sigma,
        }
    }

    /// Creates a new anisotropic parameter set from kernel sizes
    ///
    /// Kernel size will be rounded to nearest odd, and used with fraction
    /// to compute accurate required sigma.
    pub fn new_anisotropic_kernel_size(
        x_axis_kernel_size: f32,
        y_axis_kernel_size: f32,
    ) -> GaussianBlurParameters {
        assert!(
            x_axis_kernel_size > 0.,
            "Kernel size do not allow infinities, zeros, NaNs or subnormals or negatives"
        );
        assert!(
            x_axis_kernel_size.is_normal(),
            "Kernel size do not allow infinities, zeros, NaNs or subnormals or negatives"
        );
        assert!(
            y_axis_kernel_size > 0.,
            "Kernel size do not allow infinities, zeros, NaNs or subnormals or negatives"
        );
        assert!(
            y_axis_kernel_size.is_normal(),
            "Kernel size do not allow infinities, zeros, NaNs or subnormals or negatives"
        );
        let x_kernel_size = GaussianBlurParameters::round_to_nearest_odd(x_axis_kernel_size);
        assert_ne!(x_kernel_size % 2, 0, "Kernel size must be odd");
        let y_kernel_size = GaussianBlurParameters::round_to_nearest_odd(y_axis_kernel_size);
        assert_ne!(y_kernel_size % 2, 0, "Kernel size must be odd");
        let x_sigma = GaussianBlurParameters::sigma_size(x_axis_kernel_size);
        let y_sigma = GaussianBlurParameters::sigma_size(y_axis_kernel_size);
        GaussianBlurParameters {
            x_axis_kernel_size: x_kernel_size,
            x_axis_sigma: x_sigma,
            y_axis_kernel_size: y_kernel_size,
            y_axis_sigma: y_sigma,
        }
    }

    /// Creates a new parameters set from sigma only
    pub fn new_from_sigma(sigma: f32) -> GaussianBlurParameters {
        assert!(
            sigma.is_normal(),
            "Sigma cannot be NaN, Infinities, subnormal or zero"
        );
        assert!(sigma > 0.0, "Sigma must be positive");
        let kernel_size = GaussianBlurParameters::kernel_size_from_sigma(sigma);
        GaussianBlurParameters {
            x_axis_kernel_size: kernel_size,
            x_axis_sigma: sigma,
            y_axis_kernel_size: kernel_size,
            y_axis_sigma: sigma,
        }
    }

    #[inline]
    fn round_to_nearest_odd(x: f32) -> u32 {
        let n = (x.round() as u32).max(1);
        if !n.is_multiple_of(2) {
            n
        } else {
            let lower = n - 1;
            let upper = n + 1;

            let dist_lower = (x - lower as f32).abs();
            let dist_upper = (x - upper as f32).abs();

            if dist_lower <= dist_upper {
                lower
            } else {
                upper
            }
        }
    }

    fn sigma_size(kernel_size: f32) -> f32 {
        let safe_kernel_size = if kernel_size <= 1. { 0.8 } else { kernel_size };
        0.3 * ((safe_kernel_size - 1.) * 0.5 - 1.) + 0.8
    }

    fn kernel_size_from_sigma(sigma: f32) -> u32 {
        let possible_size = (((((sigma - 0.8) / 0.3) + 1.) * 2.) + 1.).max(3.) as u32;
        if possible_size.is_multiple_of(2) {
            return possible_size + 1;
        }
        possible_size
    }
}

fn gaussian_kernels(parameters: GaussianBlurParameters) -> (Vec<f64>, Vec<f64>) {
    let x = get_gaussian_kernel_1d(
        parameters.x_axis_kernel_size as usize,
        parameters.x_axis_sigma,
    );
    let y = get_gaussian_kernel_1d(
        parameters.y_axis_kernel_size as usize,
        parameters.y_axis_sigma,
    );
    (x, y)
}

pub(crate) fn gaussian_blur_dyn_image(
    image: &DynamicImage,
    parameters: GaussianBlurParameters,
) -> DynamicImage {
    if image.width() == 0 || image.height() == 0 {
        return image.clone();
    }
    let (x, y) = gaussian_kernels(parameters);
    macro_rules! blur_buffer {
        ($variant:ident, $source:expr, $channels:expr) => {
            DynamicImage::$variant(gaussian_blur_buffer::<_, $channels>($source, &x, &y))
        };
    }
    match image {
        DynamicImage::ImageLuma8(img) => blur_buffer!(ImageLuma8, img, 1),
        DynamicImage::ImageLumaA8(img) => blur_buffer!(ImageLumaA8, img, 2),
        DynamicImage::ImageRgb8(img) => blur_buffer!(ImageRgb8, img, 3),
        DynamicImage::ImageRgba8(img) => blur_buffer!(ImageRgba8, img, 4),
        DynamicImage::ImageLuma16(img) => blur_buffer!(ImageLuma16, img, 1),
        DynamicImage::ImageLumaA16(img) => blur_buffer!(ImageLumaA16, img, 2),
        DynamicImage::ImageRgb16(img) => blur_buffer!(ImageRgb16, img, 3),
        DynamicImage::ImageRgba16(img) => blur_buffer!(ImageRgba16, img, 4),
        DynamicImage::ImageRgb32F(img) => blur_buffer!(ImageRgb32F, img, 3),
        DynamicImage::ImageRgba32F(img) => blur_buffer!(ImageRgba32F, img, 4),
    }
}

fn gaussian_blur_buffer<P: Pixel + 'static, const CN: usize>(
    image: &ImageBuffer<P, Vec<P::Subpixel>>,
    x: &[f64],
    y: &[f64],
) -> ImageBuffer<P, Vec<P::Subpixel>>
where
    P::Subpixel: GaussianSample,
{
    let mut out = image.buffer_like();
    let size = FilterImageSize {
        width: image.width() as usize,
        height: image.height() as usize,
    };
    let stride = size.width * CN;
    let src = image.as_raw();
    let dst: &mut [P::Subpixel] = &mut out;
    P::Subpixel::filter::<CN>(
        size,
        x,
        y,
        |row, target| target.copy_from_slice(&src[row * stride..(row + 1) * stride]),
        |row, samples| dst[row * stride..(row + 1) * stride].copy_from_slice(samples),
    )
    .unwrap();
    out
}

fn gaussian_blur_indirect<I: GenericImageView>(
    image: &I,
    parameters: GaussianBlurParameters,
) -> ImageBuffer<I::Pixel, Vec<<I::Pixel as Pixel>::Subpixel>>
where
    I::Pixel: 'static,
{
    let mut out = image.buffer_like();
    let size = FilterImageSize {
        width: image.width() as usize,
        height: image.height() as usize,
    };
    if size.width == 0 || size.height == 0 {
        return out;
    }

    let (x, y) = gaussian_kernels(parameters);
    let is_identity = |kernel: &[f64]| {
        let center = kernel.len() / 2;
        kernel[center] == 1.0
            && kernel
                .iter()
                .enumerate()
                .all(|(i, &tap)| i == center || tap == 0.0)
    };
    if is_identity(&x) && is_identity(&y) {
        out.copy_from(image, 0, 0).unwrap();
        return out;
    }
    match I::Pixel::CHANNEL_COUNT {
        1 => gaussian_blur_view::<I, 1>(image, &mut out, size, &x, &y),
        2 => gaussian_blur_view::<I, 2>(image, &mut out, size, &x, &y),
        3 => gaussian_blur_view::<I, 3>(image, &mut out, size, &x, &y),
        4 => gaussian_blur_view::<I, 4>(image, &mut out, size, &x, &y),
        _ => unimplemented!(),
    }
    out
}

fn gaussian_blur_view<I: GenericImageView, const CN: usize>(
    image: &I,
    out: &mut ImageBuffer<I::Pixel, Vec<<I::Pixel as Pixel>::Subpixel>>,
    size: FilterImageSize,
    x: &[f64],
    y: &[f64],
) where
    I::Pixel: 'static,
{
    let stride = size.width * CN;
    let dst: &mut [_] = out;
    f64::filter::<CN>(
        size,
        x,
        y,
        |row, target| {
            for (column, samples) in target.as_chunks_mut::<CN>().0.iter_mut().enumerate() {
                let pixel = image.get_pixel(column as u32, row as u32);
                for (sample, channel) in samples.iter_mut().zip(pixel.channels()) {
                    *sample = channel.to_f64().unwrap();
                }
            }
        },
        |row, samples| {
            for (target, &value) in dst[row * stride..(row + 1) * stride]
                .iter_mut()
                .zip(samples)
            {
                *target = from_filtered(value, true);
            }
        },
    )
    .unwrap();
}

/// Performs an unsharpen mask on the supplied image.
///
/// # Arguments:
///
/// * `sigma` - is the amount to blur the image by.
/// * `threshold` - minimal difference to sharpen, in the units of the sample type.
///
/// This method typically assumes that the input is scene-linear light.
/// If it is not, color distortion may occur.
///
/// See [Digital unsharp masking](https://en.wikipedia.org/wiki/Unsharp_masking#Digital_unsharp_masking) for more information.
pub fn unsharpen<I, P, S>(image: &I, sigma: f32, threshold: i32) -> ImageBuffer<P, Vec<S>>
where
    I: GenericImageView<Pixel = P>,
    P: Pixel<Subpixel = S> + 'static,
    S: Primitive + 'static,
{
    let mut tmp = blur_advanced(image, GaussianBlurParameters::new_from_sigma(sigma));

    let (width, height) = image.dimensions();

    for y in 0..height {
        for x in 0..width {
            let a = image.get_pixel(x, y);
            let b = tmp.get_pixel_mut(x, y);

            let p = a.map2(b, |c, d| {
                if is_float_sample::<S>() {
                    let original = c.to_f64().unwrap();
                    let diff = original - d.to_f64().unwrap();
                    if diff.abs() > f64::from(threshold) {
                        from_filtered(original + diff, false)
                    } else {
                        c
                    }
                } else {
                    let original = c.to_i128().unwrap();
                    let diff = original - d.to_i128().unwrap();
                    if diff.abs() > i128::from(threshold) {
                        let min = S::DEFAULT_MIN_VALUE.to_i128().unwrap();
                        let max = S::DEFAULT_MAX_VALUE.to_i128().unwrap();
                        num_traits::NumCast::from((original + diff).clamp(min, max)).unwrap()
                    } else {
                        c
                    }
                }
            });

            *b = p;
        }
    }

    tmp
}

#[cfg(test)]
mod tests {
    use super::{resize, sample_bilinear, sample_nearest, FilterType};
    #[cfg(feature = "png")]
    use crate::GenericImageView;
    use crate::{ImageBuffer, RgbImage};
    #[cfg(feature = "benchmarks")]
    use test;

    #[bench]
    #[cfg(all(feature = "benchmarks", feature = "png"))]
    fn bench_resize(b: &mut test::Bencher) {
        use std::path::Path;
        let img = crate::open(Path::new("./examples/fractal.png")).unwrap();
        b.iter(|| {
            test::black_box(resize(&img, 200, 200, FilterType::Nearest));
        });
        b.bytes = 800 * 800 * 3 + 200 * 200 * 3;
    }

    #[test]
    #[cfg(feature = "png")]
    fn test_resize_same_size() {
        use std::path::Path;
        let img = crate::open(Path::new("./examples/fractal.png")).unwrap();
        let resize = img.resize(img.width(), img.height(), FilterType::Triangle);
        assert!(img.pixels().eq(resize.pixels()));
    }

    #[test]
    #[cfg(feature = "png")]
    fn test_sample_bilinear() {
        use std::path::Path;
        let img = crate::open(Path::new("./examples/fractal.png")).unwrap();
        assert!(sample_bilinear(&img, 0., 0.).is_some());
        assert!(sample_bilinear(&img, 1., 0.).is_some());
        assert!(sample_bilinear(&img, 0., 1.).is_some());
        assert!(sample_bilinear(&img, 1., 1.).is_some());
        assert!(sample_bilinear(&img, 0.5, 0.5).is_some());

        assert!(sample_bilinear(&img, 1.2, 0.5).is_none());
        assert!(sample_bilinear(&img, 0.5, 1.2).is_none());
        assert!(sample_bilinear(&img, 1.2, 1.2).is_none());

        assert!(sample_bilinear(&img, -0.1, 0.2).is_none());
        assert!(sample_bilinear(&img, 0.2, -0.1).is_none());
        assert!(sample_bilinear(&img, -0.1, -0.1).is_none());
    }
    #[test]
    #[cfg(feature = "png")]
    fn test_sample_nearest() {
        use std::path::Path;
        let img = crate::open(Path::new("./examples/fractal.png")).unwrap();
        assert!(sample_nearest(&img, 0., 0.).is_some());
        assert!(sample_nearest(&img, 1., 0.).is_some());
        assert!(sample_nearest(&img, 0., 1.).is_some());
        assert!(sample_nearest(&img, 1., 1.).is_some());
        assert!(sample_nearest(&img, 0.5, 0.5).is_some());

        assert!(sample_nearest(&img, 1.2, 0.5).is_none());
        assert!(sample_nearest(&img, 0.5, 1.2).is_none());
        assert!(sample_nearest(&img, 1.2, 1.2).is_none());

        assert!(sample_nearest(&img, -0.1, 0.2).is_none());
        assert!(sample_nearest(&img, 0.2, -0.1).is_none());
        assert!(sample_nearest(&img, -0.1, -0.1).is_none());
    }
    #[test]
    fn test_sample_bilinear_correctness() {
        use crate::Rgba;
        let img = ImageBuffer::from_fn(2, 2, |x, y| match (x, y) {
            (0, 0) => Rgba([255, 0, 0, 0]),
            (0, 1) => Rgba([0, 255, 0, 0]),
            (1, 0) => Rgba([0, 0, 255, 0]),
            (1, 1) => Rgba([0, 0, 0, 255]),
            _ => panic!(),
        });
        assert_eq!(sample_bilinear(&img, 0.5, 0.5), Some(Rgba([64; 4])));
        assert_eq!(sample_bilinear(&img, 0.0, 0.0), Some(Rgba([255, 0, 0, 0])));
        assert_eq!(sample_bilinear(&img, 0.0, 1.0), Some(Rgba([0, 255, 0, 0])));
        assert_eq!(sample_bilinear(&img, 1.0, 0.0), Some(Rgba([0, 0, 255, 0])));
        assert_eq!(sample_bilinear(&img, 1.0, 1.0), Some(Rgba([0, 0, 0, 255])));

        assert_eq!(
            sample_bilinear(&img, 0.5, 0.0),
            Some(Rgba([128, 0, 128, 0]))
        );
        assert_eq!(
            sample_bilinear(&img, 0.0, 0.5),
            Some(Rgba([128, 128, 0, 0]))
        );
        assert_eq!(
            sample_bilinear(&img, 0.5, 1.0),
            Some(Rgba([0, 128, 0, 128]))
        );
        assert_eq!(
            sample_bilinear(&img, 1.0, 0.5),
            Some(Rgba([0, 0, 128, 128]))
        );
    }
    #[bench]
    #[cfg(feature = "benchmarks")]
    fn bench_sample_bilinear(b: &mut test::Bencher) {
        use crate::Rgba;
        let img = ImageBuffer::from_fn(2, 2, |x, y| match (x, y) {
            (0, 0) => Rgba([255, 0, 0, 0]),
            (0, 1) => Rgba([0, 255, 0, 0]),
            (1, 0) => Rgba([0, 0, 255, 0]),
            (1, 1) => Rgba([0, 0, 0, 255]),
            _ => panic!(),
        });
        b.iter(|| {
            sample_bilinear(&img, test::black_box(0.5), test::black_box(0.5));
        });
    }
    #[test]
    fn test_sample_nearest_correctness() {
        use crate::Rgba;
        let img = ImageBuffer::from_fn(2, 2, |x, y| match (x, y) {
            (0, 0) => Rgba([255, 0, 0, 0]),
            (0, 1) => Rgba([0, 255, 0, 0]),
            (1, 0) => Rgba([0, 0, 255, 0]),
            (1, 1) => Rgba([0, 0, 0, 255]),
            _ => panic!(),
        });

        assert_eq!(sample_nearest(&img, 0.0, 0.0), Some(Rgba([255, 0, 0, 0])));
        assert_eq!(sample_nearest(&img, 0.0, 1.0), Some(Rgba([0, 255, 0, 0])));
        assert_eq!(sample_nearest(&img, 1.0, 0.0), Some(Rgba([0, 0, 255, 0])));
        assert_eq!(sample_nearest(&img, 1.0, 1.0), Some(Rgba([0, 0, 0, 255])));

        assert_eq!(sample_nearest(&img, 0.5, 0.5), Some(Rgba([0, 0, 0, 255])));
        assert_eq!(sample_nearest(&img, 0.5, 0.0), Some(Rgba([0, 0, 255, 0])));
        assert_eq!(sample_nearest(&img, 0.0, 0.5), Some(Rgba([0, 255, 0, 0])));
        assert_eq!(sample_nearest(&img, 0.5, 1.0), Some(Rgba([0, 0, 0, 255])));
        assert_eq!(sample_nearest(&img, 1.0, 0.5), Some(Rgba([0, 0, 0, 255])));
    }

    #[bench]
    #[cfg(all(feature = "benchmarks", feature = "tiff"))]
    fn bench_resize_same_size(b: &mut test::Bencher) {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/images/tiff/testsuite/mandrill.tiff"
        );
        let image = crate::open(path).unwrap();
        b.iter(|| {
            test::black_box(image.resize(image.width(), image.height(), FilterType::CatmullRom));
        });
        b.bytes = u64::from(image.width() * image.height() * 3);
    }

    #[test]
    fn test_issue_186() {
        let img: RgbImage = ImageBuffer::new(100, 100);
        let _ = resize(&img, 50, 50, FilterType::Lanczos3);
    }

    #[bench]
    #[cfg(all(feature = "benchmarks", feature = "tiff"))]
    fn bench_thumbnail(b: &mut test::Bencher) {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/images/tiff/testsuite/mandrill.tiff"
        );
        let image = crate::open(path).unwrap();
        b.iter(|| {
            test::black_box(image.thumbnail(256, 256));
        });
        b.bytes = 512 * 512 * 4 + 256 * 256 * 4;
    }

    #[bench]
    #[cfg(all(feature = "benchmarks", feature = "tiff"))]
    fn bench_thumbnail_upsize(b: &mut test::Bencher) {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/images/tiff/testsuite/mandrill.tiff"
        );
        let image = crate::open(path).unwrap().thumbnail(256, 256);
        b.iter(|| {
            test::black_box(image.thumbnail(512, 512));
        });
        b.bytes = 512 * 512 * 4 + 256 * 256 * 4;
    }

    #[bench]
    #[cfg(all(feature = "benchmarks", feature = "tiff"))]
    fn bench_thumbnail_upsize_irregular(b: &mut test::Bencher) {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/images/tiff/testsuite/mandrill.tiff"
        );
        let image = crate::open(path).unwrap().thumbnail(193, 193);
        b.iter(|| {
            test::black_box(image.thumbnail(256, 256));
        });
        b.bytes = 193 * 193 * 4 + 256 * 256 * 4;
    }

    #[test]
    #[cfg(feature = "png")]
    fn resize_transparent_image() {
        use super::FilterType::{CatmullRom, Gaussian, Lanczos3, Nearest, Triangle};
        use crate::imageops::crop_imm;
        use crate::RgbaImage;

        fn assert_resize(image: &RgbaImage, filter: FilterType) {
            let resized = resize(image, 16, 16, filter);
            let cropped = crop_imm(&resized, 5, 5, 6, 6).to_image();
            for pixel in cropped.pixels() {
                let alpha = pixel.0[3];
                assert!(
                    alpha != 254 && alpha != 253,
                    "alpha value: {alpha}, {filter:?}"
                );
            }
        }

        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/images/png/transparency/tp1n3p08.png"
        );
        let img = crate::open(path).unwrap();
        let rgba8 = img.as_rgba8().unwrap();
        let filters = &[Nearest, Triangle, CatmullRom, Gaussian, Lanczos3];
        for filter in filters {
            assert_resize(rgba8, *filter);
        }
    }

    #[test]
    fn bug_1600() {
        let image = crate::RgbaImage::from_raw(629, 627, vec![255; 629 * 627 * 4]).unwrap();
        let result = resize(&image, 22, 22, FilterType::Lanczos3);
        assert!(result.into_raw().into_iter().any(|c| c != 0));
    }

    #[test]
    fn issue_2340() {
        let empty = crate::GrayImage::from_raw(1 << 31, 0, vec![]).unwrap();
        // Really we're checking that no overflow / outsized allocation happens here.
        let result = resize(&empty, 1, 1, FilterType::Lanczos3);
        assert!(result.into_raw().into_iter().all(|c| c == 0));
        // With the previous strategy before the regression this would allocate 1TB of memory for a
        // temporary during the sampling evaluation.
        let result = resize(&empty, 256, 256, FilterType::Lanczos3);
        assert!(result.into_raw().into_iter().all(|c| c == 0));
    }

    #[test]
    fn issue_2340_refl() {
        // Tests the swapped coordinate version of `issue_2340`.
        let empty = crate::GrayImage::from_raw(0, 1 << 31, vec![]).unwrap();
        let result = resize(&empty, 1, 1, FilterType::Lanczos3);
        assert!(result.into_raw().into_iter().all(|c| c == 0));
        let result = resize(&empty, 256, 256, FilterType::Lanczos3);
        assert!(result.into_raw().into_iter().all(|c| c == 0));
    }
}
