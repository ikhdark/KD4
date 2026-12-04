//! Local regression coverage for the imageops audit.

use crate::imageops::{self, colorops, FilterType, GaussianBlurParameters as Parameters};
use crate::metadata::CicpColorPrimaries;
use crate::{DynamicImage, GenericImageView, GrayImage, ImageBuffer, Luma, LumaA, Rgb, Rgba};

const IDENTITY: &[f32; 9] = &[0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0];

#[test]
fn gaussian_single_taps_and_anisotropy() {
    let source = GrayImage::from_raw(3, 2, vec![10, 20, 80, 40, 45, 50]).unwrap();
    let dyn_source = DynamicImage::from(source.clone());
    for parameters in [
        Parameters::new_from_radius(0.0),
        Parameters::new_from_kernel_size(0.1),
        Parameters::new_from_sigma(0.01),
        Parameters::new_from_sigma(f32::MIN_POSITIVE),
    ] {
        assert_eq!(imageops::blur_advanced(&source, parameters), source);
        assert_eq!(dyn_source.blur_advanced(parameters).into_luma8(), source);
    }

    for (parameters, horizontal_only) in [
        (Parameters::new_anisotropic_kernel_size(3.0, 1.0), true),
        (Parameters::new_anisotropic_kernel_size(1.0, 3.0), false),
        (Parameters::new_anisotropic_kernel_size(1.0, 55.0), false),
    ] {
        let result = imageops::blur_advanced(&source, parameters);
        let typed = dyn_source.blur_advanced(parameters).into_luma8();
        assert_ne!(result, source);
        assert!(result
            .iter()
            .zip(typed.iter())
            .all(|(a, b)| a.abs_diff(*b) <= 1));
        if horizontal_only {
            assert_eq!(&result.as_raw()[..3], &[12, 32, 66]);
        } else {
            assert!(result[(2, 0)][0] > result[(1, 0)][0]);
            assert!(result[(2, 1)][0] > result[(1, 1)][0]);
        }
    }
}

#[test]
fn gaussian_dimensions_metadata_and_constant_gain() {
    for (width, height) in [(0, 0), (0, 7), (5, 0)] {
        let mut source = GrayImage::new(width, height);
        source.set_rgb_primaries(CicpColorPrimaries::Unspecified);
        for size in [1.0, 5.0, 55.0] {
            let parameters = Parameters::new_from_kernel_size(size);
            let generic = imageops::blur_advanced(&source, parameters);
            let dynamic = DynamicImage::from(source.clone())
                .blur_advanced(parameters)
                .into_luma8();
            for result in [generic, dynamic] {
                assert_eq!(result.dimensions(), (width, height));
                assert_eq!(result.color_space(), source.color_space());
            }
        }
    }

    let mut source = GrayImage::from_raw(1, 1, vec![10, 99]).unwrap();
    source.set_rgb_primaries(CicpColorPrimaries::Unspecified);
    let dynamic = DynamicImage::from(source.clone()).blur(1.0).into_luma8();
    assert_eq!(dynamic.as_raw(), &[10]);
    assert_eq!(dynamic.color_space(), source.color_space());

    let source = ImageBuffer::from_pixel(4, 3, Rgba([u16::MAX, 46968, 5, 51723]));
    let dyn_source = DynamicImage::from(source.clone());
    for sigma in [0.8, 1.1, 20.0, 100.0, 1000.0, 20000.0] {
        assert_eq!(dyn_source.blur(sigma).into_rgba16(), source);
    }
}

#[test]
#[should_panic(expected = "Kernel size do not allow")]
fn gaussian_rejects_infinite_x_kernel_size() {
    Parameters::new_anisotropic_kernel_size(f32::INFINITY, 3.0);
}

#[test]
fn gaussian_ring_matches_scalar_clamped_convolution() {
    // The height/kernel combinations cover ring rollover and repeated edge rows.
    for (width, height, kernel_size) in [(3, 13, 3), (9, 11, 7), (17, 5, 55)] {
        let source = ImageBuffer::from_fn(width, height, |x, y| {
            Rgb([(x * 17 + y * 23) as f32, -0.7 * x as f32, y as f32 * 0.25])
        });
        let size = kernel_size as f32;
        let sigma = f64::from(0.3f32 * ((size - 1.0) * 0.5 - 1.0) + 0.8);
        let radius = kernel_size / 2;
        let mut kernel: Vec<_> = (-radius..=radius)
            .map(|i| (-0.5 * (f64::from(i) / sigma).powi(2)).exp())
            .collect();
        let sum: f64 = kernel.iter().sum();
        for coefficient in &mut kernel {
            *coefficient /= sum;
        }
        let result = imageops::blur_advanced(&source, Parameters::new_from_kernel_size(size));
        for (x, y, sample) in result.enumerate_pixels() {
            let mut expected = [0.0; 3];
            for (iy, &wy) in kernel.iter().enumerate() {
                for (ix, &wx) in kernel.iter().enumerate() {
                    let sx = (x as i32 + ix as i32 - radius).clamp(0, width as i32 - 1) as u32;
                    let sy = (y as i32 + iy as i32 - radius).clamp(0, height as i32 - 1) as u32;
                    for channel in 0..3 {
                        expected[channel] += f64::from(source[(sx, sy)][channel]) * wx * wy;
                    }
                }
            }
            for channel in 0..3 {
                assert!((f64::from(sample[channel]) - expected[channel]).abs() < 0.0001);
            }
        }
    }
}

#[test]
fn thumbnail_wide_accumulators_and_fractional_interpolation() {
    let white = ImageBuffer::from_pixel(257, 257, Luma([u16::MAX]));
    assert_eq!(imageops::thumbnail(&white, 1, 1)[(0, 0)], Luma([u16::MAX]));
    let white = ImageBuffer::from_pixel(4101, 4101, Luma([u8::MAX]));
    assert_eq!(imageops::thumbnail(&white, 1, 1)[(0, 0)], Luma([u8::MAX]));

    let float = ImageBuffer::from_pixel(2, 2, Rgba([0.25f32, -0.5, 3.0, 0.25]));
    assert_eq!(imageops::thumbnail(&float, 1, 1)[(0, 0)], float[(0, 0)]);
    assert_eq!(imageops::thumbnail(&float, 2, 2), float);

    let row = GrayImage::from_vec(2, 1, vec![0, 100]).unwrap();
    let col = GrayImage::from_vec(1, 2, vec![0, 100]).unwrap();
    let both = GrayImage::from_vec(2, 2, vec![0, 100, 20, 120]).unwrap();
    assert_eq!(
        imageops::thumbnail(&row, 4, 1).into_raw(),
        [0, 75, 100, 100]
    );
    assert_eq!(
        imageops::thumbnail(&col, 1, 4).into_raw(),
        [0, 75, 100, 100]
    );
    assert_eq!(imageops::thumbnail(&both, 4, 4)[(1, 1)], Luma([90]));
}

#[test]
fn hdr_sampling_and_filter_borders() {
    let pixel = Rgb([2.0f32, -0.5, 0.25]);
    let src = ImageBuffer::from_pixel(3, 3, pixel);
    for filter in [
        FilterType::Nearest,
        FilterType::Triangle,
        FilterType::Lanczos3,
    ] {
        let result = imageops::resize(&src, 5, 2, filter);
        for filtered in result.pixels() {
            assert!((filtered[0] - pixel[0]).abs() < 1e-6);
            assert!((filtered[1] - pixel[1]).abs() < 1e-6);
            assert!((filtered[2] - pixel[2]).abs() < 1e-6);
        }
    }
    assert_eq!(imageops::fast_blur(&src, 2.0), src);
    assert_eq!(imageops::filter3x3(&src, IDENTITY), src);
    for size in [(0, 0), (2, 0), (0, 3), (1, 9), (9, 1), (9, 2), (2, 9)] {
        let tiny = ImageBuffer::from_pixel(size.0, size.1, pixel);
        assert_eq!(imageops::filter3x3(&tiny, IDENTITY), tiny);
    }
    let zeros = imageops::filter3x3(&src, &[0.0; 9]);
    assert_eq!(zeros[(1, 1)], Rgb([0.0; 3]));
    assert_eq!(zeros[(1, 0)], pixel);
    assert_eq!(zeros[(2, 1)], pixel);
}

#[test]
fn coordinate_apis_handle_wide_images_and_endpoints() {
    let ordinary = GrayImage::from_fn(10, 1, |x, _| Luma([x as u8]));
    assert_eq!(
        imageops::sample_nearest(&ordinary, 0.7, 0.0),
        Some(Luma([7]))
    );
    struct ProceduralImage;
    impl GenericImageView for ProceduralImage {
        type Pixel = Luma<u8>;
        fn dimensions(&self) -> (u32, u32) {
            (16_777_220, 1)
        }
        fn get_pixel(&self, x: u32, y: u32) -> Self::Pixel {
            assert!(x < self.width() && y < self.height());
            Luma([(x % 251) as u8])
        }
    }
    let img = ProceduralImage;
    assert_eq!(
        imageops::sample_nearest(&img, 1.0, 1.0),
        Some(img.get_pixel(16_777_219, 0))
    );
    assert_eq!(
        imageops::sample_bilinear(&img, 1.0, 1.0),
        Some(img.get_pixel(16_777_219, 0))
    );
    assert_eq!(imageops::interpolate_nearest(&img, 16_777_220.0, 0.0), None);
    assert_eq!(
        imageops::interpolate_bilinear(&img, 16_777_220.0, 0.0),
        None
    );
    assert_eq!(
        imageops::interpolate_bilinear(&img, 16_777_216.0, 0.0),
        Some(img.get_pixel(16_777_216, 0))
    );
}

#[test]
fn color_precision_and_opacity_are_preserved() {
    let rgba = ImageBuffer::from_pixel(1, 1, Rgba([1u8, 7, 14, 255]));
    let bright = imageops::brighten(&rgba, i32::MAX);
    assert_eq!(bright[(0, 0)], Rgba([255, 255, 255, 255]));
    let mut in_place = rgba.clone();
    colorops::brighten_in_place(&mut in_place, i32::MAX);
    assert_eq!(in_place, bright);
    for contrast in [-100.0, -201.0, -300.0] {
        let expected = ImageBuffer::from_pixel(1, 1, Rgba([127, 127, 127, 255]));
        assert_eq!(imageops::contrast(&rgba, contrast), expected);
        let mut in_place = rgba.clone();
        colorops::contrast_in_place(&mut in_place, contrast);
        assert_eq!(in_place, expected);
    }
    assert_eq!(imageops::contrast(&rgba, 0.0), rgba);
    let mut in_place = rgba.clone();
    colorops::contrast_in_place(&mut in_place, 0.0);
    assert_eq!(in_place, rgba);
    let floats = ImageBuffer::from_pixel(1, 1, Rgba([0.25f32, 0.5, 0.6, 0.7]));
    assert_eq!(imageops::brighten(&floats, 0), floats);
    assert_eq!(
        imageops::brighten(&floats, 1)[(0, 0)],
        Rgba([1.0, 1.0, 1.0, 0.7])
    );
    let mut in_place = floats.clone();
    colorops::brighten_in_place(&mut in_place, 0);
    assert_eq!(in_place, floats);

    let wide = ImageBuffer::from_pixel(2, 2, Rgb([u32::MAX - 1, 0, i32::MAX as u32 + 3]));
    assert_eq!(
        imageops::brighten(&wide, 2)[(0, 0)],
        Rgb([u32::MAX, 2, i32::MAX as u32 + 5])
    );
    let mut in_place = wide.clone();
    colorops::brighten_in_place(&mut in_place, 2);
    assert_eq!(imageops::brighten(&wide, 2), in_place);
    assert_eq!(imageops::unsharpen(&wide, 1.0, 0), wide);

    let peak = ImageBuffer::from_fn(3, 1, |x, _| Rgb([if x == 1 { 0.5f32 } else { 0.0 }; 3]));
    let sharpened = imageops::unsharpen(&peak, 0.8, 0);
    assert!(sharpened[(1, 0)][0] > 0.7);
    assert!(sharpened[(0, 0)][0] < 0.0);
}

#[test]
fn hue_rotation_respects_depth_grayscale_and_turns() {
    let color = ImageBuffer::from_pixel(2, 1, Rgba([65535u16, 0, 0, 43210]));
    let rotated = imageops::huerotate(&color, 90);
    assert_eq!(rotated[(0, 0)], Rgba([0, 23330, 0, 43210]));
    let mut in_place = color.clone();
    colorops::huerotate_in_place(&mut in_place, 90);
    assert_eq!(in_place, rotated);
    assert_eq!(imageops::huerotate(&color, -720), color);
    let mut in_place = color.clone();
    colorops::huerotate_in_place(&mut in_place, 360);
    assert_eq!(in_place, color);

    let luma = ImageBuffer::from_pixel(1, 1, Luma([31526u16]));
    assert_eq!(imageops::huerotate(&luma, 255), luma);
    let luma = ImageBuffer::from_pixel(1, 1, LumaA([31526u16, 40000]));
    let mut in_place = luma.clone();
    colorops::huerotate_in_place(&mut in_place, 255);
    assert_eq!(in_place, luma);
    assert_eq!(imageops::huerotate(&luma, 255), luma);
}

#[test]
fn empty_tiles_single_axis_gradients_and_palette_mapping() {
    let start = Rgb([12u8, 23, 45]);
    let stop = Rgb([42u8, 10, 0]);
    let mut row = ImageBuffer::from_pixel(3, 1, stop);
    let mut column = ImageBuffer::from_pixel(1, 3, stop);
    imageops::vertical_gradient(&mut row, &start, &stop);
    imageops::horizontal_gradient(&mut column, &start, &stop);
    assert!(row.pixels().all(|p| *p == start));
    assert!(column.pixels().all(|p| *p == start));
    for (width, height) in [(0, 3), (3, 0)] {
        imageops::tile(&mut row, &ImageBuffer::new(width, height));
        assert!(row.pixels().all(|p| *p == start));
        let mut empty = GrayImage::new(width, height);
        imageops::dither(&mut empty, &imageops::BiLevel);
        assert_eq!(empty.dimensions(), (width, height));
    }
    let mut gray = GrayImage::from_vec(1, 3, vec![40, 120, 240]).unwrap();
    imageops::dither(&mut gray, &imageops::BiLevel);
    assert_eq!(gray.into_raw(), [0, 255, 255]);
    let mut gray = GrayImage::from_vec(1, 1, vec![120]).unwrap();
    imageops::dither(&mut gray, &imageops::BiLevel);
    assert_eq!(gray.into_raw(), [0]);
}

#[test]
#[should_panic(expected = "Palette index exceeds 255")]
fn palette_indices_never_wrap() {
    struct CustomPalette;
    impl imageops::ColorMap for CustomPalette {
        type Color = Luma<u8>;
        fn index_of(&self, _: &Self::Color) -> usize {
            256
        }
        fn map_color(&self, _: &mut Self::Color) {}
    }
    imageops::index_colors(&GrayImage::new(1, 1), &CustomPalette);
}

#[test]
fn fast_blur_uses_correct_box_radii_and_handles_large_sigma() {
    let input = GrayImage::from_vec(7, 1, vec![0, 0, 0, 255, 0, 0, 0]).unwrap();
    assert_eq!(imageops::fast_blur(&input, 0.0), input);
    assert_eq!(
        imageops::fast_blur(&input, 1.0).into_raw(),
        [0, 0, 85, 85, 85, 0, 0]
    );
    assert_eq!(
        imageops::fast_blur(&input, 2.0).into_raw(),
        [17, 34, 45, 51, 45, 34, 17]
    );
    let single = ImageBuffer::from_pixel(1, 1, Rgb([0.5f32, 2.0, -3.0]));
    assert_eq!(imageops::fast_blur(&single, 1e9), single);
    let edge = GrayImage::from_vec(1, 2, vec![40, 160]).unwrap();
    assert_eq!(imageops::fast_blur(&edge, 1e9).into_raw(), [100, 100]);
}

#[test]
#[should_panic(expected = "Sigma must be finite")]
fn fast_blur_rejects_nonfinite_sigma() {
    let input = GrayImage::new(1, 1);
    let _ = imageops::fast_blur(&input, f32::INFINITY);
}

#[test]
fn affine_destination_retains_explicit_interpretation() {
    let mut source = ImageBuffer::from_fn(3, 2, |x, y| Rgb([x as u8, y as u8, 0]));
    source.set_rgb_primaries(CicpColorPrimaries::Unspecified);
    type Affine = fn(&crate::RgbImage, &mut crate::RgbImage) -> crate::ImageResult<()>;
    let cases: [(crate::RgbImage, Affine); 5] = [
        (imageops::rotate90(&source), imageops::rotate90_in),
        (imageops::rotate180(&source), imageops::rotate180_in),
        (imageops::rotate270(&source), imageops::rotate270_in),
        (
            imageops::flip_horizontal(&source),
            imageops::flip_horizontal_in,
        ),
        (imageops::flip_vertical(&source), imageops::flip_vertical_in),
    ];
    for (allocated, copy_to) in cases {
        let mut destination = ImageBuffer::new(allocated.width(), allocated.height());
        let space = destination.color_space();
        copy_to(&source, &mut destination).unwrap();
        assert_eq!(destination.as_raw(), allocated.as_raw());
        assert_eq!(destination.color_space(), space);
        assert_eq!(allocated.color_space(), source.color_space());
    }
}

#[test]
fn resize_extreme_aspect_ratio_and_empty_destination() {
    let mut row = ImageBuffer::from_pixel(10_000, 1, Rgb([17u8, 54, 255]));
    row.set_rgb_primaries(CicpColorPrimaries::Unspecified);
    for filter in [
        FilterType::Nearest,
        FilterType::Triangle,
        FilterType::Lanczos3,
    ] {
        for (width, height) in [(1, 10_000), (0, 100_000)] {
            let result = imageops::resize(&row, width, height, filter);
            assert_eq!(result.dimensions(), (width, height));
            assert_eq!(result.color_space(), row.color_space());
            assert!(result.pixels().all(|pixel| *pixel == row[(0, 0)]));
        }
    }
    let wide_samples =
        ImageBuffer::<Luma<u32>, _>::from_vec(2, 1, vec![u32::MAX - 1, u32::MAX - 2]).unwrap();
    let nearest = imageops::resize(&wide_samples, 4, 1, FilterType::Nearest);
    assert_eq!(
        nearest.into_raw(),
        [u32::MAX - 1, u32::MAX - 1, u32::MAX - 2, u32::MAX - 2]
    );
}

#[test]
fn resize_selects_both_pass_orders_without_swapping_axes() {
    // Triangle is separable and these exact quarter/half coordinates are
    // independent of which intermediate is computed first.
    let source = ImageBuffer::from_fn(3, 5, |x, y| Rgb([58 * x as u8, 20 * y as u8, 48]));
    let horizontal_first = imageops::resize(&source, 2, 10, FilterType::Triangle);
    let vertical_first = imageops::resize(&source, 6, 3, FilterType::Triangle);
    assert_eq!(horizontal_first[(0, 0)], Rgb([22, 0, 48]));
    assert_eq!(horizontal_first[(1, 9)], Rgb([94, 80, 48]));
    assert_eq!(vertical_first[(0, 0)], Rgb([0, 9, 48]));
    assert_eq!(vertical_first[(5, 2)], Rgb([116, 71, 48]));
}

#[test]
fn resize_to_fill_matches_resize_and_center_crop() {
    for (width, height) in [(97, 7), (7, 97), (127, 9), (9, 127), (4, 4)] {
        let img = DynamicImage::ImageRgba8(ImageBuffer::from_fn(width, height, |x, y| {
            Rgba([x as u8, y as u8, (x * y) as u8, 255])
        }));
        for (w, h) in [(12, 11), (8, 31), (25, 5), (0, 3)] {
            let (sw, sh) = crate::math::resize_dimensions(width, height, w, h, true);
            let (x, y) = if u64::from(w) * u64::from(sh) > u64::from(sw) * u64::from(h) {
                (0, (sh - h) / 2)
            } else {
                ((sw - w) / 2, 0)
            };
            for filter in [FilterType::Nearest, FilterType::Triangle,
                FilterType::CatmullRom, FilterType::Gaussian, FilterType::Lanczos3] {
                let old = img.resize_exact(sw, sh, filter).crop_imm(x, y, w, h);
                assert_eq!(img.resize_to_fill(w, h, filter), old);
            }
        }
    }
}
