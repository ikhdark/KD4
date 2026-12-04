//! Functions for altering and converting the color of pixelbufs

use num_traits::ToPrimitive;

use crate::color::{FromColor, IntoColor, Luma, LumaA};
use crate::metadata::{CicpColorPrimaries, CicpTransferCharacteristics};
use crate::traits::{Pixel, Primitive};
use crate::utils::clamp;
use crate::{GenericImage, GenericImageView, ImageBuffer};

type Subpixel<I> = <<I as GenericImageView>::Pixel as Pixel>::Subpixel;

/// Convert the supplied image to grayscale. Alpha channel is discarded.
pub fn grayscale<I: GenericImageView>(
    image: &I,
) -> ImageBuffer<Luma<Subpixel<I>>, Vec<Subpixel<I>>> {
    grayscale_with_type(image)
}

/// Convert the supplied image to grayscale. Alpha channel is preserved.
pub fn grayscale_alpha<I: GenericImageView>(
    image: &I,
) -> ImageBuffer<LumaA<Subpixel<I>>, Vec<Subpixel<I>>> {
    grayscale_with_type_alpha(image)
}

/// Convert the supplied image to a grayscale image with the specified pixel type. Alpha channel is discarded.
pub fn grayscale_with_type<NewPixel, I: GenericImageView>(
    image: &I,
) -> ImageBuffer<NewPixel, Vec<NewPixel::Subpixel>>
where
    NewPixel: Pixel + FromColor<Luma<Subpixel<I>>>,
{
    let (width, height) = image.dimensions();
    let mut out = ImageBuffer::new(width, height);
    out.copy_color_space_from(&image.buffer_with_dimensions(0, 0));

    for (x, y, pixel) in image.pixels() {
        let grayscale = pixel.to_luma();
        let new_pixel = grayscale.into_color(); // no-op for luma->luma

        out.put_pixel(x, y, new_pixel);
    }

    out
}

/// Convert the supplied image to a grayscale image with the specified pixel type. Alpha channel is preserved.
pub fn grayscale_with_type_alpha<NewPixel, I: GenericImageView>(
    image: &I,
) -> ImageBuffer<NewPixel, Vec<NewPixel::Subpixel>>
where
    NewPixel: Pixel + FromColor<LumaA<Subpixel<I>>>,
{
    let (width, height) = image.dimensions();
    let mut out = ImageBuffer::new(width, height);
    out.copy_color_space_from(&image.buffer_with_dimensions(0, 0));

    for (x, y, pixel) in image.pixels() {
        let grayscale = pixel.to_luma_alpha();
        let new_pixel = grayscale.into_color(); // no-op for luma->luma

        out.put_pixel(x, y, new_pixel);
    }

    out
}

/// Invert each pixel within the supplied image.
/// This function operates in place.
pub fn invert<I: GenericImage>(image: &mut I) {
    // TODO find a way to use pixels?
    let (width, height) = image.dimensions();

    for y in 0..height {
        for x in 0..width {
            let mut p = image.get_pixel(x, y);
            p.invert();

            image.put_pixel(x, y, p);
        }
    }
}

/// Adjust the contrast of the supplied image.
/// ```contrast``` is the amount to adjust the contrast by.
/// Negative values decrease the contrast and positive values increase the contrast.
///
/// *[See also `contrast_in_place`.][contrast_in_place]*
pub fn contrast<I, P, S>(image: &I, contrast: f32) -> ImageBuffer<P, Vec<S>>
where
    I: GenericImageView<Pixel = P>,
    P: Pixel<Subpixel = S> + 'static,
    S: Primitive + 'static,
{
    let mut out = image.buffer_like();
    let factor = contrast_factor(contrast);

    for (x, y, pixel) in image.pixels() {
        let f = adjust_contrast(pixel, factor);
        out.put_pixel(x, y, f);
    }

    out
}

/// Adjust the contrast of the supplied image in place.
/// ```contrast``` is the amount to adjust the contrast by.
/// Negative values decrease the contrast and positive values increase the contrast.
///
/// *[See also `contrast`.][contrast]*
pub fn contrast_in_place<I>(image: &mut I, contrast: f32)
where
    I: GenericImage,
{
    if contrast == 0.0 {
        return;
    }
    let (width, height) = image.dimensions();
    let factor = contrast_factor(contrast);

    for y in 0..height {
        for x in 0..width {
            let f = adjust_contrast(image.get_pixel(x, y), factor);

            image.put_pixel(x, y, f);
        }
    }
}
fn contrast_factor(contrast: f32) -> f32 {
    ((100.0 + contrast.max(-100.0)) / 100.0).powi(2)
}

fn adjust_contrast<P: Pixel>(pixel: P, factor: f32) -> P {
    if factor == 1.0 {
        return pixel;
    }

    let max = P::Subpixel::DEFAULT_MAX_VALUE.to_f32().unwrap();
    pixel.map_with_alpha(
        |b| {
            let c = b.to_f32().unwrap();
            let d = ((c / max - 0.5) * factor + 0.5) * max;
            num_traits::NumCast::from(clamp(d, 0.0, max)).unwrap_or(P::Subpixel::DEFAULT_MAX_VALUE)
        },
        |alpha| alpha,
    )
}

fn brighten_pixel<P: Pixel>(pixel: P, value: i32) -> P {
    if value == 0 {
        return pixel;
    }

    let min = P::Subpixel::DEFAULT_MIN_VALUE;
    let max = P::Subpixel::DEFAULT_MAX_VALUE;
    pixel.map_with_alpha(
        |b| {
            if super::is_float_sample::<P::Subpixel>() {
                let res = b.to_f64().unwrap() + f64::from(value);
                num_traits::NumCast::from(clamp(res, min.to_f64().unwrap(), max.to_f64().unwrap()))
                    .unwrap()
            } else {
                let res = b.to_i128().unwrap() + i128::from(value);
                num_traits::NumCast::from(clamp(
                    res,
                    min.to_i128().unwrap(),
                    max.to_i128().unwrap(),
                ))
                .unwrap()
            }
        },
        |alpha| alpha,
    )
}

/// Brighten the supplied image.
/// `value` is the amount to add to each color channel, in the units of the sample type.
/// Negative values decrease the brightness and positive values increase it.
/// Nonzero adjustments are clamped to the sample type's color range; alpha is unchanged.
///
/// *[See also `brighten_in_place`.][brighten_in_place]*
pub fn brighten<I, P, S>(image: &I, value: i32) -> ImageBuffer<P, Vec<S>>
where
    I: GenericImageView<Pixel = P>,
    P: Pixel<Subpixel = S> + 'static,
    S: Primitive + 'static,
{
    let mut out = image.buffer_like();

    for (x, y, pixel) in image.pixels() {
        let e = brighten_pixel(pixel, value);
        out.put_pixel(x, y, e);
    }

    out
}

/// Brighten the supplied image in place.
/// `value` is the amount to add to each color channel, in the units of the sample type.
/// Negative values decrease the brightness and positive values increase it.
/// Nonzero adjustments are clamped to the sample type's color range; alpha is unchanged.
///
/// *[See also `brighten`.][brighten]*
pub fn brighten_in_place<I>(image: &mut I, value: i32)
where
    I: GenericImage,
{
    if value == 0 {
        return;
    }
    let (width, height) = image.dimensions();

    for y in 0..height {
        for x in 0..width {
            let e = brighten_pixel(image.get_pixel(x, y), value);

            image.put_pixel(x, y, e);
        }
    }
}

/// Hue rotate the supplied image.
/// `value` is the degrees to rotate each pixel by.
/// 0 and 360 do nothing, the rest rotates by the given degree value.
/// just like the css webkit filter hue-rotate(180)
///
/// *[See also `huerotate_in_place`.][huerotate_in_place]*
pub fn huerotate<I, P, S>(image: &I, value: i32) -> ImageBuffer<P, Vec<S>>
where
    I: GenericImageView<Pixel = P>,
    P: Pixel<Subpixel = S> + 'static,
    S: Primitive + 'static,
{
    let mut out = image.buffer_like();
    let matrix = hue_matrix(value);
    for (x, y, pixel) in out.enumerate_pixels_mut() {
        *pixel = rotate_hue(image.get_pixel(x, y), &matrix);
    }
    out
}

fn hue_matrix(value: i32) -> Option<[f64; 9]> {
    if value % 360 == 0 {
        return None;
    }
    let (sinv, cosv) = f64::from(value % 360).to_radians().sin_cos();
    Some([
        // Reds
        0.213 + cosv * 0.787 - sinv * 0.213,
        0.715 - cosv * 0.715 - sinv * 0.715,
        0.072 - cosv * 0.072 + sinv * 0.928,
        // Greens
        0.213 - cosv * 0.213 + sinv * 0.143,
        0.715 + cosv * 0.285 + sinv * 0.140,
        0.072 - cosv * 0.072 - sinv * 0.283,
        // Blues
        0.213 - cosv * 0.213 - sinv * 0.787,
        0.715 - cosv * 0.715 + sinv * 0.715,
        0.072 + cosv * 0.928 + sinv * 0.072,
    ])
}

fn rotate_hue<P: Pixel>(mut pixel: P, matrix: &Option<[f64; 9]>) -> P {
    let Some(matrix) = matrix else {
        return pixel;
    };
    // Luma and luma-alpha have no hue. For RGB(A) only the color channels change.
    let [r, g, b, ..] = pixel.channels_mut() else {
        return pixel;
    };
    let samples = [
        r.to_f64().unwrap(),
        g.to_f64().unwrap(),
        b.to_f64().unwrap(),
    ];
    let min = P::Subpixel::DEFAULT_MIN_VALUE.to_f64().unwrap();
    let max = P::Subpixel::DEFAULT_MAX_VALUE.to_f64().unwrap();
    for (target, coeff) in [r, g, b].into_iter().zip(matrix.chunks_exact(3)) {
        let value = coeff[0] * samples[0] + coeff[1] * samples[1] + coeff[2] * samples[2];
        let value = if super::is_float_sample::<P::Subpixel>() {
            value
        } else {
            clamp(value, min, max)
        };
        *target = num_traits::NumCast::from(value).unwrap_or(P::Subpixel::DEFAULT_MAX_VALUE);
    }
    pixel
}

/// Hue rotate the supplied image in place.
///
/// `value` is the degrees to rotate each pixel by.
/// 0 and 360 do nothing, the rest rotates by the given degree value.
/// just like the css webkit filter hue-rotate(180)
///
/// *[See also `huerotate`.][huerotate]*
pub fn huerotate_in_place<I>(image: &mut I, value: i32)
where
    I: GenericImage,
{
    let matrix = hue_matrix(value);
    if matrix.is_none() || I::Pixel::CHANNEL_COUNT < 3 {
        return;
    }
    let (width, height) = image.dimensions();
    for y in 0..height {
        for x in 0..width {
            image.put_pixel(x, y, rotate_hue(image.get_pixel(x, y), &matrix));
        }
    }
}

/// A color map
pub trait ColorMap {
    /// The color type on which the map operates on
    type Color;
    /// Returns the index of the closest match of `color`
    /// in the color map.
    fn index_of(&self, color: &Self::Color) -> usize;
    /// Looks up color by index in the color map.  If `idx` is out of range for the color map, or
    /// `ColorMap` doesn't implement `lookup` `None` is returned.
    fn lookup(&self, index: usize) -> Option<Self::Color> {
        let _ = index;
        None
    }
    /// Determine if this implementation of `ColorMap` overrides the default `lookup`.
    fn has_lookup(&self) -> bool {
        false
    }
    /// Maps `color` to the closest color in the color map.
    fn map_color(&self, color: &mut Self::Color);
}

/// A bi-level color map
///
/// # Examples
/// ```
/// use image::imageops::colorops::{index_colors, BiLevel, ColorMap};
/// use image::{ImageBuffer, Luma};
///
/// let (w, h) = (16, 16);
/// // Create an image with a smooth horizontal gradient from black (0) to white (255).
/// let gray = ImageBuffer::from_fn(w, h, |x, y| -> Luma<u8> { [(255 * x / w) as u8].into() });
/// // Mapping the gray image through the `BiLevel` filter should map gray pixels less than half
/// // intensity (127) to black (0), and anything greater to white (255).
/// let cmap = BiLevel;
/// let palletized = index_colors(&gray, &cmap);
/// let mapped = ImageBuffer::from_fn(w, h, |x, y| {
///     let p = palletized.get_pixel(x, y);
///     cmap.lookup(p.0[0] as usize)
///         .expect("indexed color out-of-range")
/// });
/// // Create an black and white image of expected output.
/// let bw = ImageBuffer::from_fn(w, h, |x, y| -> Luma<u8> {
///     if x <= (w / 2) {
///         [0].into()
///     } else {
///         [255].into()
///     }
/// });
/// assert_eq!(mapped, bw);
/// ```
#[derive(Clone, Copy)]
pub struct BiLevel;

impl ColorMap for BiLevel {
    type Color = Luma<u8>;

    #[inline(always)]
    fn index_of(&self, color: &Luma<u8>) -> usize {
        let luma = color.0;
        if luma[0] > 127 {
            1
        } else {
            0
        }
    }

    #[inline(always)]
    fn lookup(&self, idx: usize) -> Option<Self::Color> {
        match idx {
            0 => Some([0].into()),
            1 => Some([255].into()),
            _ => None,
        }
    }

    /// Indicate `NeuQuant` implements `lookup`.
    fn has_lookup(&self) -> bool {
        true
    }

    #[inline(always)]
    fn map_color(&self, color: &mut Luma<u8>) {
        let new_color = 0xFF * self.index_of(color) as u8;
        let luma = &mut color.0;
        luma[0] = new_color;
    }
}

#[cfg(feature = "color_quant")]
impl ColorMap for color_quant::NeuQuant {
    type Color = crate::color::Rgba<u8>;

    #[inline(always)]
    fn index_of(&self, color: &Self::Color) -> usize {
        self.index_of(color.channels())
    }

    #[inline(always)]
    fn lookup(&self, idx: usize) -> Option<Self::Color> {
        self.lookup(idx).map(|p| p.into())
    }

    /// Indicate NeuQuant implements `lookup`.
    fn has_lookup(&self) -> bool {
        true
    }

    #[inline(always)]
    fn map_color(&self, color: &mut Self::Color) {
        self.map_pixel(color.channels_mut());
    }
}

/// Floyd-Steinberg error diffusion
fn diffuse_err<P: Pixel<Subpixel = u8>>(pixel: &mut P, error: [i16; 3], factor: i16) {
    for (e, c) in error.iter().zip(pixel.channels_mut().iter_mut()) {
        *c = match <i16 as From<_>>::from(*c) + e * factor / 16 {
            val if val < 0 => 0,
            val if val > 0xFF => 0xFF,
            val => val as u8,
        }
    }
}

macro_rules! do_dithering(
    ($map:expr, $image:expr, $err:expr, $x:expr, $y:expr) => (
        {
            let old_pixel = $image[($x, $y)];
            let new_pixel = $image.get_pixel_mut($x, $y);
            $map.map_color(new_pixel);
            for ((e, &old), &new) in $err.iter_mut()
                                        .zip(old_pixel.channels().iter())
                                        .zip(new_pixel.channels().iter())
            {
                *e = <i16 as From<_>>::from(old) - <i16 as From<_>>::from(new)
            }
        }
    )
);

/// Reduces the colors of the image using the supplied `color_map` while applying
/// Floyd-Steinberg dithering to improve the visual conception
pub fn dither<Pix, Map>(image: &mut ImageBuffer<Pix, Vec<u8>>, color_map: &Map)
where
    Map: ColorMap<Color = Pix> + ?Sized,
    Pix: Pixel<Subpixel = u8> + 'static,
{
    let (width, height) = image.dimensions();
    let mut err: [i16; 3] = [0; 3];
    for y in 0..height {
        for x in 0..width {
            do_dithering!(color_map, image, err, x, y);
            if x + 1 < width {
                diffuse_err(image.get_pixel_mut(x + 1, y), err, 7);
            }
            if y + 1 < height {
                if x > 0 {
                    diffuse_err(image.get_pixel_mut(x - 1, y + 1), err, 3);
                }
                diffuse_err(image.get_pixel_mut(x, y + 1), err, 5);
                if x + 1 < width {
                    diffuse_err(image.get_pixel_mut(x + 1, y + 1), err, 1);
                }
            }
        }
    }
}

/// Reduces the colors using the supplied `color_map` and returns an image of the indices.
///
/// # Panics
///
/// Panics if the color map returns an index outside the range 0..=255.
pub fn index_colors<Pix, Map>(
    image: &ImageBuffer<Pix, Vec<u8>>,
    color_map: &Map,
) -> ImageBuffer<Luma<u8>, Vec<u8>>
where
    Map: ColorMap<Color = Pix> + ?Sized,
    Pix: Pixel<Subpixel = u8> + 'static,
{
    // Special case, we do *not* want to copy the color space here.
    let mut indices = ImageBuffer::new(image.width(), image.height());
    indices.set_rgb_primaries(CicpColorPrimaries::Unspecified);
    indices.set_transfer_function(CicpTransferCharacteristics::Unspecified);
    for (pixel, idx) in image.pixels().zip(indices.pixels_mut()) {
        *idx = Luma([u8::try_from(color_map.index_of(pixel)).expect("Palette index exceeds 255")]);
    }
    indices
}

#[cfg(test)]
mod test {

    use super::*;
    use crate::GrayImage;

    macro_rules! assert_pixels_eq {
        ($actual:expr, $expected:expr) => {{
            let actual_dim = $actual.dimensions();
            let expected_dim = $expected.dimensions();

            if actual_dim != expected_dim {
                panic!(
                    "dimensions do not match. \
                     actual: {:?}, expected: {:?}",
                    actual_dim, expected_dim
                )
            }

            let diffs = pixel_diffs($actual, $expected);

            if !diffs.is_empty() {
                let mut err = "".to_string();

                let diff_messages = diffs
                    .iter()
                    .take(5)
                    .map(|d| format!("\nactual: {:?}, expected {:?} ", d.0, d.1))
                    .collect::<Vec<_>>()
                    .join("");

                err.push_str(&diff_messages);
                panic!("pixels do not match. {:?}", err)
            }
        }};
    }

    #[test]
    fn test_dither() {
        let mut image = ImageBuffer::from_raw(2, 2, vec![127, 127, 127, 127]).unwrap();
        let cmap = BiLevel;
        dither(&mut image, &cmap);
        assert_eq!(&*image, &[0, 0xFF, 0xFF, 0]);
        assert_eq!(index_colors(&image, &cmap).into_raw(), vec![0, 1, 1, 0]);
    }

    #[test]
    fn test_grayscale() {
        let image: GrayImage =
            ImageBuffer::from_raw(3, 2, vec![0u8, 1u8, 2u8, 10u8, 11u8, 12u8]).unwrap();

        let expected: GrayImage =
            ImageBuffer::from_raw(3, 2, vec![0u8, 1u8, 2u8, 10u8, 11u8, 12u8]).unwrap();

        assert_pixels_eq!(&grayscale(&image), &expected);
    }

    #[test]
    fn test_invert() {
        let mut image: GrayImage =
            ImageBuffer::from_raw(3, 2, vec![0u8, 1u8, 2u8, 10u8, 11u8, 12u8]).unwrap();

        let expected: GrayImage =
            ImageBuffer::from_raw(3, 2, vec![255u8, 254u8, 253u8, 245u8, 244u8, 243u8]).unwrap();

        invert(&mut image);
        assert_pixels_eq!(&image, &expected);
    }
    #[test]
    fn test_brighten() {
        let image: GrayImage =
            ImageBuffer::from_raw(3, 2, vec![0u8, 1u8, 2u8, 10u8, 11u8, 12u8]).unwrap();

        let expected: GrayImage =
            ImageBuffer::from_raw(3, 2, vec![10u8, 11u8, 12u8, 20u8, 21u8, 22u8]).unwrap();

        assert_pixels_eq!(&brighten(&image, 10), &expected);
    }

    #[test]
    fn test_brighten_place() {
        let mut image: GrayImage =
            ImageBuffer::from_raw(3, 2, vec![0u8, 1u8, 2u8, 10u8, 11u8, 12u8]).unwrap();

        let expected: GrayImage =
            ImageBuffer::from_raw(3, 2, vec![10u8, 11u8, 12u8, 20u8, 21u8, 22u8]).unwrap();

        brighten_in_place(&mut image, 10);
        assert_pixels_eq!(&image, &expected);
    }

    #[allow(clippy::type_complexity)]
    fn pixel_diffs<I, J, P>(left: &I, right: &J) -> Vec<((u32, u32, P), (u32, u32, P))>
    where
        I: GenericImage<Pixel = P>,
        J: GenericImage<Pixel = P>,
        P: Pixel + Eq,
    {
        left.pixels()
            .zip(right.pixels())
            .filter(|&(p, q)| p != q)
            .collect::<Vec<_>>()
    }
}
