use super::{Rgb16Image, Rgba16Image};
use crate::flat::{FlatSamples, NormalForm, SampleLayout};
use crate::math::Rect;
use crate::metadata::Cicp;
use crate::{
    ColorType, DynamicImage, ExtendedColorType, GenericImage, GenericImageView, GrayImage,
    ImageEncoder, ImageError, ImageResult, Luma, Rgb, RgbImage, SubImage,
};
use std::collections::HashSet;
use std::panic::{catch_unwind, AssertUnwindSafe};

#[test]
fn planar_and_aliased_read_views_copy_pixels() {
    let planar = FlatSamples {
        samples: [10u8, 20, 30, 40, 50, 60],
        layout: SampleLayout {
            channels: 3,
            channel_stride: 2,
            width: 2,
            width_stride: 1,
            height: 1,
            height_stride: 2,
        },
        color_hint: None,
    };
    let view = planar.as_view::<Rgb<u8>>().unwrap();
    let mut out = RgbImage::new(2, 1);
    out.copy_from(&view, 0, 0).unwrap();
    assert_eq!(out.as_raw(), &[10, 30, 50, 20, 40, 60]);

    let crop = view.view(1, 0, 1, 1);
    out.copy_from(&*crop, 0, 0).unwrap();
    assert_eq!(out[(0, 0)], Rgb([20, 40, 60]));

    let aliased = FlatSamples {
        samples: [42u8],
        layout: SampleLayout {
            channels: 3,
            channel_stride: 0,
            width: 2,
            width_stride: 0,
            height: 2,
            height_stride: 0,
        },
        color_hint: None,
    };
    let mut out = RgbImage::new(2, 2);
    let view = aliased.as_view::<Rgb<u8>>().unwrap();
    out.copy_from_samples(view, 0, 0).unwrap();
    assert_eq!(out.as_raw(), &[42; 12]);
}

#[test]
fn alias_detector_rejects_broadcast_mutation_and_accepts_padded_rows() {
    let mut flat = FlatSamples {
        samples: vec![10u8, 20, 30],
        layout: SampleLayout {
            channels: 3,
            channel_stride: 1,
            width: 2,
            width_stride: 0,
            height: 1,
            height_stride: 0,
        },
        color_hint: None,
    };
    assert!(flat.layout.has_aliased_samples());
    assert!(flat.as_view_mut::<Rgb<u8>>().is_err());
    let view = flat.as_view_with_mut_samples::<Rgb<u8>>().unwrap();
    assert!(view.try_upgrade().is_err());

    flat.samples.resize(18, 0);
    flat.layout.width_stride = 6;
    flat.layout.height = 2;
    flat.layout.height_stride = 9;
    assert!(!flat.layout.has_aliased_samples());
    let mut view = flat.as_view_mut::<Rgb<u8>>().unwrap();
    view.put_pixel(1, 1, Rgb([7, 8, 9]));
    assert_eq!(view.get_pixel(1, 1), Rgb([7, 8, 9]));
    assert_eq!(view.get_pixel(0, 1), Rgb([0, 0, 0]));
}

#[test]
fn all_small_layouts_report_real_aliases() {
    for channels in 0..=3 {
        for width in 0..=3 {
            for height in 0..=3 {
                for channel_stride in 0..=4 {
                    for width_stride in 0..=4 {
                        for height_stride in 0..=4 {
                            let layout = SampleLayout {
                                channels,
                                channel_stride,
                                width,
                                width_stride,
                                height,
                                height_stride,
                            };
                            let mut addresses = HashSet::new();
                            for y in 0..height {
                                for x in 0..width {
                                    for c in 0..channels {
                                        let offset = layout.index(c, x, y).unwrap();
                                        if !addresses.insert(offset) {
                                            assert!(layout.has_aliased_samples(), "{layout:?}");
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn empty_packed_forms_round_trip() {
    for (width, height) in [(0, 0), (0, 2), (2, 0), (1, 1)] {
        let image = RgbImage::new(width, height);
        let flat = image.into_flat_samples();
        assert!(flat.layout.is_normal(NormalForm::RowMajorPacked));
        assert!(SampleLayout::column_major_packed(3, width, height)
            .is_normal(NormalForm::ColumnMajorPacked));
        assert_eq!(
            flat.try_into_buffer::<Rgb<u8>>().ok().unwrap().dimensions(),
            (width, height)
        );
    }
    let mut malformed = SampleLayout::row_major_packed(3, 0, 2);
    malformed.height_stride = 1;
    assert!(!malformed.is_normal(NormalForm::RowMajorPacked));
}

#[test]
fn checked_access_respects_logical_image() {
    let mut image = GrayImage::from_raw(1, 1, vec![7, 99]).unwrap();
    assert_eq!(image.get_pixel_checked(0, 0), Some(&Luma([7])));
    assert!(image.get_pixel_mut_checked(0, 0).is_some());
    assert!(image.get_pixel_checked(0, 1).is_none());
    assert!(image.get_pixel_mut_checked(0, 1).is_none());
    assert!(image.get_pixel_checked(1, 0).is_none());
    assert_eq!(image.into_raw(), [7, 99]);

    let mut empty = GrayImage::from_raw(1, 0, vec![42]).unwrap();
    assert!(empty.get_pixel_checked(0, 0).is_none());
    assert!(empty.get_pixel_mut_checked(0, 0).is_none());
}

#[allow(deprecated)]
#[test]
fn subimage_cannot_access_pixels_outside_crop() {
    let mut image = GrayImage::from_raw(3, 3, (0..9).collect()).unwrap();
    let before = image.clone();
    let mut crop = image.sub_image(1, 1, 1, 1);
    assert_eq!(crop.get_pixel(0, 0), Luma([4]));
    for (x, y) in [(1, 0), (0, 1), (u32::MAX, 0)] {
        assert!(catch_unwind(|| crop.get_pixel(x, y)).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| crop.put_pixel(x, y, Luma([33])))).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| crop.blend_pixel(x, y, Luma([33])))).is_err());
        assert!(catch_unwind(AssertUnwindSafe(|| {
            *crop.get_pixel_mut(x, y) = Luma([33]);
        }))
        .is_err());
    }
    assert_eq!(image, before);

    let invalid = SubImage::new(&image, u32::MAX, 1, 2, 1);
    assert!(catch_unwind(|| invalid.get_pixel(1, 0)).is_err());

    let wrapped = SubImage::new(&image, 2, 0, 2, 1);
    assert!(wrapped.to_pixel_view().is_none());
    assert!(catch_unwind(|| wrapped.to_image()).is_err());
}

#[test]
fn empty_generic_iteration_and_exhausted_coordinates() {
    for (width, height) in [(0, 0), (0, 1), (0, 2), (2, 0)] {
        let image = GrayImage::new(width, height);
        let mut iter = GenericImageView::pixels(&image);
        assert_eq!(iter.next(), None);
        assert_eq!(iter.next(), None);
    }
    let image = GrayImage::from_raw(2, 2, vec![3, 4, 5, 6]).unwrap();
    let got: Vec<_> = GenericImageView::pixels(&image).collect();
    assert_eq!(
        got,
        [
            (0, 0, Luma([3])),
            (1, 0, Luma([4])),
            (0, 1, Luma([5])),
            (1, 1, Luma([6]))
        ]
    );

    // Verify the state after the last possible u32 coordinate without allocating a huge image.
    let mut empty = GrayImage::new(0, 0);
    let mut read = empty.enumerate_pixels();
    read.x = u32::MAX;
    read.y = u32::MAX;
    assert_eq!(read.next(), None);
    assert_eq!((read.x, read.y), (u32::MAX, u32::MAX));
    let mut rows = empty.enumerate_rows();
    rows.y = u32::MAX;
    assert!(rows.next().is_none());
    assert_eq!(rows.y, u32::MAX);

    let mut write = empty.enumerate_pixels_mut();
    write.x = u32::MAX;
    write.y = u32::MAX;
    assert_eq!(write.next(), None);
    assert_eq!((write.x, write.y), (u32::MAX, u32::MAX));
    let mut rows = empty.enumerate_rows_mut();
    rows.y = u32::MAX;
    assert!(rows.next().is_none());
    assert_eq!(rows.y, u32::MAX);
}

fn rect(x: u32, y: u32, width: u32, height: u32) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

#[test]
fn copy_bounds_are_consistent_without_panics() {
    let mut image = GrayImage::from_raw(2, 2, vec![1, 2, 3, 4, 99]).unwrap();
    let mut backing = image.clone();
    let mut generic = backing.sub_image(0, 0, 2, 2);
    for (source, x, y, allowed) in [
        (rect(0, 0, 0, 1), 0, 0, true),
        (rect(2, 0, 0, 1), 2, 0, true),
        (rect(0, 2, 1, 0), 1, 2, true),
        (rect(2, 0, 1, 1), 0, 0, false),
        (rect(0, 0, 1, 1), 0, 2, false),
        (rect(u32::MAX, 0, 0, 0), 0, 0, false),
        (rect(0, 0, 1, 1), 1, 1, true),
    ] {
        assert_eq!(image.copy_within(source, x, y), allowed);
        assert_eq!(generic.copy_within(source, x, y), allowed);
    }
    assert_eq!(image.as_raw(), &[1, 2, 3, 1, 99]);
    assert_eq!(backing, image);
    let mut empty = GrayImage::new(0, 0);
    assert!(empty.copy_within(rect(0, 0, 0, 0), 0, 0));
    assert!(empty
        .sub_image(0, 0, 0, 0)
        .copy_within(rect(0, 0, 0, 0), 0, 0));
}

#[test]
fn typed_conversion_tags_pixels_and_preserves_unused_storage() {
    let input = RgbImage::from_raw(1, 1, vec![255, 0, 0, 17, 19, 21, 99]).unwrap();
    let result = input
        .to_color_space::<Rgb<u8>>(Cicp::DISPLAY_P3, Default::default())
        .unwrap();
    assert_eq!(result.color_space(), Cicp::DISPLAY_P3);
    assert_eq!(result.as_raw(), &[234, 51, 35]);
    let mut inplace = input.clone();
    inplace
        .apply_color_space(Cicp::DISPLAY_P3, Default::default())
        .unwrap();
    assert_eq!(inplace.color_space(), result.color_space());
    assert_eq!(inplace.as_raw(), &[234, 51, 35, 17, 19, 21, 99]);
    let back = result
        .to_color_space::<Rgb<u8>>(Cicp::SRGB, Default::default())
        .unwrap();
    for (got, expected) in back.as_raw().iter().zip(input.as_raw()) {
        assert!(got.abs_diff(*expected) <= 4, "{got} != {expected}");
    }
    assert_eq!(
        RgbImage::default().color_space(),
        RgbImage::new(0, 0).color_space()
    );
    assert_eq!(
        RgbImage::default()
            .buffer_with_dimensions(1, 1)
            .color_space(),
        Cicp::SRGB
    );
}

#[test]
fn palette_color_is_independent_of_index_annotation() {
    let mut indexes = GrayImage::from_raw(2, 1, vec![0, 1]).unwrap();
    indexes.set_color_space(Cicp::DISPLAY_P3).unwrap();
    let expanded = indexes.expand_palette(&[(17, 39, 42), (7, 8, 9)], Some(1));
    assert_eq!(expanded.color_space(), Cicp::SRGB);
    assert_eq!(expanded.as_raw(), &[17, 39, 42, 255, 7, 8, 9, 0]);
}

#[test]
fn dynamic_copy_checks_dimensions_on_every_path() {
    let mut destinations = [
        DynamicImage::new_rgb8(1, 1),
        DynamicImage::new_rgb8(1, 1),
        DynamicImage::new_rgb16(1, 1),
        DynamicImage::new_luma8(1, 1),
    ];
    for target in &mut destinations[1..] {
        target.set_color_space(Cicp::DISPLAY_P3).unwrap();
    }
    for mut target in destinations {
        let before = target.clone();
        for source in [DynamicImage::new_rgb8(2, 1), DynamicImage::new_rgba16(0, 1)] {
            let result = target.copy_from_color_space(&source, Default::default());
            assert!(matches!(result, Err(ImageError::Parameter(_))));
            assert_eq!(target, before);
        }
    }
}

#[test]
fn same_space_copy_keeps_allocation_and_trailing_storage() {
    let mut target = DynamicImage::ImageRgb8(RgbImage::from_raw(1, 1, vec![0, 0, 0, 77]).unwrap());
    let storage = target.as_bytes().as_ptr();
    for source in [
        DynamicImage::ImageRgb8(RgbImage::from_raw(1, 1, vec![1, 2, 3, 42]).unwrap()),
        DynamicImage::ImageRgb16(Rgb16Image::from_raw(1, 1, vec![257, 514, 771]).unwrap()),
    ] {
        target
            .copy_from_color_space(&source, Default::default())
            .unwrap();
        assert_eq!(target.as_bytes().as_ptr(), storage);
        assert_eq!(target.as_bytes(), &[1, 2, 3, 77]);
        assert_eq!(target.color_space(), Cicp::SRGB);
    }
    target
        .convert_color_space(Cicp::SRGB, Default::default(), ColorType::Rgba16)
        .unwrap();
    assert_eq!(
        target.as_rgba16().unwrap().as_raw(),
        &[257, 514, 771, 65535]
    );
}

#[test]
fn dynamic_rgb_in_place_color_matches_out_of_place_and_is_failure_atomic() {
    let mut rgb = Rgba16Image::from_fn(37, 29, |x, y| {
        crate::Rgba([1111 * x as u16, 1323 * y as u16, 63000, 11111])
    });
    let source = DynamicImage::ImageRgba16(rgb.clone());
    let mut expected = DynamicImage::new_rgba16(37, 29);
    expected.set_color_space(Cicp::DISPLAY_P3).unwrap();
    expected
        .copy_from_color_space(&source, Default::default())
        .unwrap();

    let (width, height) = rgb.dimensions();
    let mut backing = rgb.into_raw();
    backing.extend([11, 22, 33, 44, 55]);
    rgb = Rgba16Image::from_raw(width, height, backing).unwrap();
    let mut actual = DynamicImage::ImageRgba16(rgb);
    let allocation = actual.as_bytes().as_ptr();
    actual
        .apply_color_space(Cicp::DISPLAY_P3, Default::default())
        .unwrap();
    assert_eq!(actual.as_bytes().as_ptr(), allocation);
    assert_eq!(actual.color_space(), Cicp::DISPLAY_P3);
    let samples = actual.as_rgba16().unwrap().as_raw();
    assert_eq!(
        samples,
        &[
            expected.as_rgba16().unwrap().as_raw().as_slice(),
            &[11, 22, 33, 44, 55]
        ]
        .concat()
    );

    let mut unsupported = Cicp::SRGB;
    unsupported.full_range = crate::metadata::CicpVideoFullRangeFlag::NarrowRange;
    let before = actual.clone();
    assert!(actual
        .apply_color_space(unsupported, Default::default())
        .is_err());
    assert_eq!(actual, before);
}

#[test]
fn dynamic_equal_space_cast_matches_owned_conversion_for_every_layout() {
    const COLORS: [ColorType; 10] = [
        ColorType::L8, ColorType::La8, ColorType::Rgb8, ColorType::Rgba8,
        ColorType::L16, ColorType::La16, ColorType::Rgb16, ColorType::Rgba16,
        ColorType::Rgb32F, ColorType::Rgba32F,
    ];
    let seed = DynamicImage::ImageRgba16(Rgba16Image::from_fn(23, 17, |x, y| {
        crate::Rgba([x as u16 * 2001, y as u16 * 3101, 27452, (x + y) as u16 * 1024])
    }));
    for from in COLORS {
        let mut src = seed.clone();
        src.set_color_space(Cicp::DISPLAY_P3).unwrap();
        src.convert_color_space(Cicp::DISPLAY_P3, Default::default(), from).unwrap();
        for into in COLORS {
            let mut expected = src.clone();
            expected.convert_color_space(Cicp::DISPLAY_P3, Default::default(), into).unwrap();
            let mut actual = DynamicImage::new(23, 17, into);
            actual.set_color_space(Cicp::DISPLAY_P3).unwrap();
            let allocation = actual.as_bytes().as_ptr();
            actual.copy_from_color_space(&src, Default::default()).unwrap();
            assert_eq!(actual.as_bytes().as_ptr(), allocation);
            assert_eq!(actual.as_bytes(), expected.as_bytes(), "{from:?} to {into:?}");
        }
    }
}

#[test]
fn dynamic_luma_in_place_matches_out_of_place_over_multiple_blocks() {
    let seed = DynamicImage::ImageRgba16(Rgba16Image::from_fn(23, 17, |x, y| {
        crate::Rgba([x as u16 * 2011, y as u16 * 3107, 42412, (x + y) as u16 * 1111])
    }));
    for color in [ColorType::L8, ColorType::La8, ColorType::L16, ColorType::La16] {
        let mut src = seed.clone();
        src.convert_color_space(Cicp::SRGB, Default::default(), color).unwrap();
        let mut expected = DynamicImage::new(23, 17, color);
        expected.set_color_space(Cicp::DISPLAY_P3).unwrap();
        expected.copy_from_color_space(&src, Default::default()).unwrap();
        let allocation = src.as_bytes().as_ptr();
        let mut unsupported = Cicp::DISPLAY_P3;
        unsupported.full_range = crate::metadata::CicpVideoFullRangeFlag::NarrowRange;
        let before = src.clone();
        assert!(src.apply_color_space(unsupported, Default::default()).is_err());
        assert_eq!(src, before);
        src.apply_color_space(Cicp::DISPLAY_P3, Default::default()).unwrap();
        assert_eq!(src.as_bytes().as_ptr(), allocation);
        assert_eq!(src.color_space(), Cicp::DISPLAY_P3);
        assert_eq!(src.as_bytes(), expected.as_bytes());
    }
}

#[test]
fn dynamic_copy_within_preserves_high_depth() {
    let mut target = DynamicImage::ImageRgb16(
        Rgb16Image::from_raw(2, 1, vec![1, 2, 3, 65431, 1234, 23451]).unwrap(),
    );
    assert!(target.copy_within(rect(1, 0, 1, 1), 0, 0));
    assert_eq!(
        target.as_rgb16().unwrap().as_raw(),
        &[65431, 1234, 23451, 65431, 1234, 23451]
    );
}

#[cfg(feature = "bmp")]
#[test]
fn managed_saves_convert_for_a_format_without_icc() {
    use std::io::Cursor;

    let mut source = RgbImage::from_raw(2, 1, vec![150, 75, 171, 24, 201, 75]).unwrap();
    source.set_color_space(Cicp::DISPLAY_P3).unwrap();
    let expected: RgbImage = source.to_color_space(Cicp::SRGB, Default::default()).unwrap();
    assert_ne!(source.as_raw(), expected.as_raw());

    let mut typed = Cursor::new(Vec::new());
    source.write_to(&mut typed, crate::ImageFormat::Bmp).unwrap();
    let image = DynamicImage::ImageRgb8(source.clone());
    let mut dynamic = Cursor::new(Vec::new());
    image.write_to(&mut dynamic, crate::ImageFormat::Bmp).unwrap();
    for stream in [typed.into_inner(), dynamic.into_inner()] {
        let decoded = crate::load_from_memory_with_format(&stream, crate::ImageFormat::Bmp).unwrap();
        assert_eq!(decoded.as_rgb8().unwrap(), &expected);
    }
    assert_eq!(image.as_rgb8().unwrap(), &source);
}

#[cfg(feature = "png")]
#[test]
fn managed_saves_embed_rgb_icc_without_rewriting_samples() {
    use crate::{codecs::png::PngDecoder, ImageDecoder};
    use std::io::Cursor;

    let mut source = RgbImage::from_raw(2, 1, vec![150, 75, 171, 24, 201, 75]).unwrap();
    source.set_color_space(Cicp::DISPLAY_P3).unwrap();
    let mut typed = Cursor::new(Vec::new());
    source.write_to(&mut typed, crate::ImageFormat::Png).unwrap();

    let mut dynamic = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(source.clone())
        .write_to(&mut dynamic, crate::ImageFormat::Png)
        .unwrap();

    for stream in [typed.into_inner(), dynamic.into_inner()] {
        let reopened = crate::load_from_memory_with_format(&stream, crate::ImageFormat::Png).unwrap();
        assert_eq!(reopened.as_rgb8(), Some(&source));
        assert_eq!(reopened.color_space(), Cicp::DISPLAY_P3);

        let mut decoder = PngDecoder::new(Cursor::new(stream)).unwrap();
        let icc = decoder.icc_profile().unwrap().unwrap();
        let profile = moxcms::ColorProfile::new_from_slice(&icc).unwrap();
        let description = profile.cicp.expect("saved profile describes the RGB samples");
        assert_eq!(description.color_primaries as u8, 12); // Display P3 / SMPTE RP 432
        assert_eq!(description.transfer_characteristics as u8, 13); // sRGB
        assert_eq!(description.matrix_coefficients as u8, 0); // RGB identity
        assert!(description.full_range);
        let mut samples = [0; 6];
        decoder.read_image(&mut samples).unwrap();
        assert_eq!(&samples, source.as_raw().as_slice());
    }
}

#[cfg(all(feature = "png", feature = "bmp"))]
#[test]
fn arbitrary_rgb_icc_survives_png_and_converts_to_srgb() {
    use crate::{
        codecs::png::{PngDecoder, PngEncoder},
        ImageDecoder, ImageFormat,
    };
    use moxcms::{ColorProfile, Layout};
    use std::io::Cursor;

    let rgb = [150, 75, 171, 24, 201, 75];
    let icc = ColorProfile::new_adobe_rgb().encode().unwrap();
    let profile = ColorProfile::new_from_slice(&icc).unwrap();
    // Unlike image's generated profiles, this Adobe RGB profile has no CICP tag.
    assert!(profile.cicp.is_none());
    let transform = profile
        .create_transform_8bit(
            Layout::Rgb,
            &ColorProfile::new_srgb(),
            Layout::Rgb,
            Default::default(),
        )
        .unwrap();
    let mut expected_rgb = [0; 6];
    transform.transform(&rgb, &mut expected_rgb).unwrap();
    assert_ne!(rgb, expected_rgb);

    // The reference operates on RGB only; alpha must pass through unchanged.
    let with_alpha = |[r0, g0, b0, r1, g1, b1]: [u8; 6]| [r0, g0, b0, 37, r1, g1, b1, 201];
    let rgba = with_alpha(rgb);
    let expected_rgba = with_alpha(expected_rgb);
    for (color, samples, expected) in [
        (ColorType::Rgb8, rgb.as_slice(), expected_rgb.as_slice()),
        (ColorType::Rgba8, rgba.as_slice(), expected_rgba.as_slice()),
    ] {
        let mut input = Vec::new();
        let mut encoder = PngEncoder::new(&mut input);
        encoder.set_icc_profile(icc.clone()).unwrap();
        encoder.write_image(samples, 2, 1, color.into()).unwrap();

        let mut image = crate::load_from_memory_with_format(&input, ImageFormat::Png).unwrap();
        assert_eq!(image.color(), color);
        assert_eq!(image.as_bytes(), samples);
        assert_eq!(image.icc_profile(), Some(icc.as_slice()));
        let typed_icc = match &image {
            DynamicImage::ImageRgb8(typed) => typed.icc_profile(),
            DynamicImage::ImageRgba8(typed) => typed.icc_profile(),
            _ => unreachable!(),
        };
        assert_eq!(typed_icc, Some(icc.as_slice()));

        for (format, output_samples) in [(ImageFormat::Png, samples), (ImageFormat::Bmp, expected)] {
            let mut typed_output = Cursor::new(Vec::new());
            match &image {
                DynamicImage::ImageRgb8(typed) => typed.write_to(&mut typed_output, format),
                DynamicImage::ImageRgba8(typed) => typed.write_to(&mut typed_output, format),
                _ => unreachable!(),
            }
            .unwrap();
            let mut dynamic_output = Cursor::new(Vec::new());
            image.write_to(&mut dynamic_output, format).unwrap();

            for output in [typed_output.into_inner(), dynamic_output.into_inner()] {
                let decoded = crate::load_from_memory_with_format(&output, format).unwrap();
                assert_eq!(decoded.color(), color, "{format:?}");
                assert_eq!(decoded.as_bytes(), output_samples, "{format:?}");
                if format == ImageFormat::Png {
                    let mut decoder = PngDecoder::new(Cursor::new(output)).unwrap();
                    assert_eq!(decoder.icc_profile().unwrap().as_deref(), Some(icc.as_slice()));
                }
            }
        }

        assert_eq!(image.as_bytes(), samples);
        assert_eq!(image.icc_profile(), Some(icc.as_slice()));
        image.apply_color_space(Cicp::SRGB, Default::default()).unwrap();
        assert_eq!(image.color(), color);
        assert_eq!(image.color_space(), Cicp::SRGB);
        assert_eq!(image.as_bytes(), expected);
        assert_eq!(image.icc_profile(), None);
    }
}

#[test]
fn dynamic_encoder_receives_only_logical_pixels() {
    struct Exact<'a>(&'a [u8], ExtendedColorType);
    impl ImageEncoder for Exact<'_> {
        fn write_image(
            self,
            buf: &[u8],
            width: u32,
            height: u32,
            color_type: ExtendedColorType,
        ) -> ImageResult<()> {
            assert_eq!(buf, self.0);
            assert_eq!((width, height, color_type), (1, 1, self.1));
            Ok(())
        }
    }
    for trailing in [1, 3] {
        let mut raw = vec![1u8, 2, 3];
        raw.resize(raw.len() + trailing, 99);
        let image = DynamicImage::ImageRgb8(RgbImage::from_raw(1, 1, raw.clone()).unwrap());
        assert_eq!(image.as_bytes(), &raw);
        image
            .write_with_encoder(Exact(&raw[..3], ExtendedColorType::Rgb8))
            .unwrap();

        #[cfg(feature = "bmp")]
        {
            let mut cursor = std::io::Cursor::new(Vec::new());
            image
                .write_to(&mut cursor, crate::ImageFormat::Bmp)
                .unwrap();
            let decoded =
                crate::load_from_memory_with_format(&cursor.into_inner(), crate::ImageFormat::Bmp)
                    .unwrap();
            assert_eq!(decoded.to_rgb8().as_raw(), &[1, 2, 3]);
        }
    }
    let high = [1234u16, 5678, 12345, 65535];
    let image = DynamicImage::ImageRgb16(Rgb16Image::from_raw(1, 1, high.to_vec()).unwrap());
    image
        .write_with_encoder(Exact(
            bytemuck::cast_slice(&high[..3]),
            ExtendedColorType::Rgb16,
        ))
        .unwrap();
}

#[cfg(feature = "bmp")]
#[test]
fn file_saves_finish_for_dynamic_and_typed_images() {
    let path = std::env::temp_dir().join(format!(
        "image-audit-save-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&path).unwrap();
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(self.0.join("dynamic.bmp"));
            let _ = std::fs::remove_file(self.0.join("typed.bmp"));
            let _ = std::fs::remove_dir(&self.0);
        }
    }
    let guard = Cleanup(path);
    let dynamic_path = guard.0.join("dynamic.bmp");
    let typed_path = guard.0.join("typed.bmp");
    let buffer = RgbImage::from_raw(1, 1, vec![7, 8, 9, 42]).unwrap();
    buffer.save(&typed_path).unwrap();
    let image = DynamicImage::ImageRgb8(buffer);
    image.save(&dynamic_path).unwrap();
    assert_eq!(
        std::fs::read(&dynamic_path).unwrap(),
        std::fs::read(&typed_path).unwrap()
    );
    assert_eq!(
        crate::open(&dynamic_path).unwrap().to_rgb8().as_raw(),
        &[7, 8, 9]
    );
}

#[test]
fn resize_to_fill_matches_resize_and_center_crop() {
    use crate::imageops::FilterType;
    let mut source = DynamicImage::ImageRgb8(RgbImage::from_fn(8, 6, |x, y| {
        Rgb([(x * 29) as u8, (y * 31) as u8, ((x + y) * 15) as u8])
    }));
    source.set_color_space(Cicp::DISPLAY_P3).unwrap();
    for filter in [FilterType::Nearest, FilterType::Lanczos3] {
        assert_eq!(
            source.resize_to_fill(4, 3, filter),
            source.resize_exact(4, 3, filter)
        );
        let central = source.resize_exact(8, 6, filter).crop_imm(1, 0, 6, 6);
        assert_eq!(source.resize_to_fill(6, 6, filter), central);
    }
}
