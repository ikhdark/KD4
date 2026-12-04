//! Decoding of AVIF images.
use crate::error::{
    DecodingError, ImageFormatHint, LimitError, LimitErrorKind, UnsupportedError,
    UnsupportedErrorKind,
};
use crate::metadata::Orientation;
use crate::{ColorType, ImageDecoder, ImageError, ImageFormat, ImageResult, Limits};
///
/// The [AVIF] specification defines an image derivative of the AV1 bitstream, an open video codec.
///
/// [AVIF]: https://aomediacodec.github.io/av1-avif/
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::io::Read;
use std::marker::PhantomData;

use crate::codecs::avif::ycgco::{
    ycgco420_to_rgba10, ycgco420_to_rgba12, ycgco420_to_rgba8, ycgco422_to_rgba10,
    ycgco422_to_rgba12, ycgco422_to_rgba8, ycgco444_to_rgba10, ycgco444_to_rgba12,
    ycgco444_to_rgba8,
};
use crate::codecs::avif::yuv::*;
use dav1d::{PixelLayout, PlanarImageComponent};
use mp4parse::{read_avif, Feature, ImageMirror, ImageRotation, ParseStrictness, UnsupportedFeatures};

fn error_map<E: Into<Box<dyn Error + Send + Sync>>>(err: E) -> ImageError {
    ImageError::Decoding(DecodingError::new(ImageFormat::Avif.into(), err))
}

/// AVIF Decoder.
///
/// Reads one image into the chosen input.
pub struct AvifDecoder<R> {
    inner: PhantomData<R>,
    picture: dav1d::Picture,
    alpha_picture: Option<dav1d::Picture>,
    premultiplied_alpha: bool,
    icc_profile: Option<Vec<u8>>,
    orientation: Orientation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AvifDecoderError {
    AlphaPlaneFormat(PixelLayout),
    YuvLayoutOnIdentityMatrix(PixelLayout),
    UnsupportedLayoutAndMatrix(PixelLayout, YuvMatrixStrategy),
}

impl Display for AvifDecoderError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            AvifDecoderError::AlphaPlaneFormat(pixel_layout) => match pixel_layout {
                PixelLayout::I400 => unreachable!("This option must be handled correctly"),
                PixelLayout::I420 => f.write_str("Alpha layout must be 4:0:0, but it was 4:2:0"),
                PixelLayout::I422 => f.write_str("Alpha layout must be 4:0:0, but it was 4:2:2"),
                PixelLayout::I444 => f.write_str("Alpha layout must be 4:0:0, but it was 4:4:4"),
            },
            AvifDecoderError::YuvLayoutOnIdentityMatrix(pixel_layout) => match pixel_layout {
                PixelLayout::I400 => {
                    f.write_str("YUV layout on 'Identity' matrix must be 4:4:4, but it was 4:0:0")
                }
                PixelLayout::I420 => {
                    f.write_str("YUV layout on 'Identity' matrix must be 4:4:4, but it was 4:2:0")
                }
                PixelLayout::I422 => {
                    f.write_str("YUV layout on 'Identity' matrix must be 4:4:4, but it was 4:2:2")
                }
                PixelLayout::I444 => unreachable!("This option must be handled correctly"),
            },
            AvifDecoderError::UnsupportedLayoutAndMatrix(layout, matrix) => f.write_fmt(
                format_args!("YUV layout {layout:?} on matrix {matrix:?} is not supported",),
            ),
        }
    }
}

impl Error for AvifDecoderError {}

impl<R: Read> AvifDecoder<R> {
    /// Create a new decoder that reads its input from `r`.
    pub fn new(r: R) -> ImageResult<Self> {
        Self::with_limits(r, Limits::no_limits())
    }

    /// Construct a decoder and apply the available limits before decoding AV1 frames.
    pub fn with_limits(mut r: R, limits: Limits) -> ImageResult<Self> {
        let ctx = read_avif(&mut r, ParseStrictness::Normal).map_err(error_map)?;
        reject_selected_grid(&ctx.unsupported_features)?;
        let coded = ctx.primary_item_coded_data().ok_or_else(|| {
            if ctx.unsupported_features.is_empty() {
                error_map("AVIF has no decodable primary image")
            } else {
                error_map(format!(
                    "AVIF has no decodable primary image (unsupported feature flags {:#x})",
                    ctx.unsupported_features.into_bitfield()
                ))
            }
        })?;
        if let Some((width, height)) = ctx.primary_spatial_extents().map_err(error_map)? {
            limits.check_dimensions(width, height)?;
        }
        let alpha_item = ctx.alpha_item_coded_data().filter(|coded| !coded.is_empty());
        if alpha_item.is_none() && ctx.alpha_item_is_selected() {
            return Err(error_map("AVIF has no decodable selected alpha image"));
        }

        let rotation = ctx.image_rotation().map_err(error_map)?;
        let mirror = ctx.image_mirror_ptr().map_err(error_map)?;
        // SAFETY: A non-null pointer returned by mp4parse refers to an item
        // property in ctx, which stays alive while we read and map the value.
        let orientation = container_orientation(rotation, unsafe { mirror.as_ref() });

        // dav1d enforces this area limit before frame allocation. Each
        // decoded pixel needs at least one byte even for monochrome 8-bit output.
        let max_area = match (limits.max_image_width, limits.max_image_height) {
            (Some(w), Some(h)) => u64::from(w) * u64::from(h),
            _ => u64::MAX,
        };
        let pixel_budget = max_area.min(limits.max_alloc.unwrap_or(u64::MAX));
        if pixel_budget == 0 {
            return Err(ImageError::Limits(LimitError::from_kind(
                LimitErrorKind::InsufficientMemory,
            )));
        }
        let frame_limit = u32::try_from(pixel_budget).unwrap_or(0);
        let picture = decode_picture(coded, frame_limit)?;
        limits.check_dimensions(picture.width(), picture.height())?;
        let alpha_picture = if let Some(alpha_item) = alpha_item {
            let alpha_area = u64::from(picture.width()) * u64::from(picture.height());
            let alpha = decode_picture(alpha_item, u32::try_from(alpha_area).unwrap_or(frame_limit))?;
            if alpha.pixel_layout() != PixelLayout::I400 {
                return Err(error_map(AvifDecoderError::AlphaPlaneFormat(alpha.pixel_layout())));
            }
            if (alpha.width(), alpha.height(), alpha.bit_depth())
                != (picture.width(), picture.height(), picture.bit_depth())
            {
                return Err(error_map("AVIF alpha dimensions or bit depth do not match the primary picture"));
            }
            Some(alpha)
        } else {
            None
        };
        let icc_profile = ctx
            .icc_colour_information()
            .map(|x| x.ok().unwrap_or_default())
            .map(|x| x.to_vec());

        match picture.bit_depth() {
            8 => (),
            10 | 12 => (),
            _ => {
                return ImageResult::Err(ImageError::Decoding(DecodingError::new(
                    ImageFormatHint::Exact(ImageFormat::Avif),
                    format!(
                        "Avif format does not support {} bit depth",
                        picture.bit_depth()
                    ),
                )))
            }
        };
        Ok(AvifDecoder {
            inner: PhantomData,
            picture,
            alpha_picture,
            premultiplied_alpha: ctx.premultiplied_alpha,
            icc_profile,
            orientation,
        })
    }
}

fn reject_selected_grid(features: &UnsupportedFeatures) -> ImageResult<()> {
    // mp4parse marks Grid only for the selected primary or alpha item, then drops that item.
    // A caller that still has a primary picture must not silently render a dropped grid alpha
    // as opaque. Other flags can describe unrelated items and are not rejected on this basis.
    if features.contains(Feature::Grid) {
        return Err(error_map("AVIF grid rendering is not supported"));
    }
    Ok(())
}

fn container_orientation(rotation: ImageRotation, mirror: Option<&ImageMirror>) -> Orientation {
    use ImageMirror::{LeftRight, TopBottom};
    use ImageRotation::{D0, D180, D270, D90};

    // HEIF applies rotation (counterclockwise) before mirroring.
    match (rotation, mirror) {
        (D0, None) => Orientation::NoTransforms,
        (D90, None) => Orientation::Rotate270,
        (D180, None) => Orientation::Rotate180,
        (D270, None) => Orientation::Rotate90,
        (D0, Some(LeftRight)) | (D180, Some(TopBottom)) => Orientation::FlipHorizontal,
        (D0, Some(TopBottom)) | (D180, Some(LeftRight)) => Orientation::FlipVertical,
        (D90, Some(LeftRight)) | (D270, Some(TopBottom)) => Orientation::Rotate270FlipH,
        (D270, Some(LeftRight)) | (D90, Some(TopBottom)) => Orientation::Rotate90FlipH,
    }
}

/// Reshaping incorrectly aligned or sized FFI data into Rust constraints
fn reshape_plane(source: &[u8], stride: usize, width: usize, height: usize) -> Vec<u16> {
    let mut target_plane = vec![0u16; width * height];
    for (shaped_row, src_row) in target_plane
        .chunks_exact_mut(width)
        .zip(source.chunks_exact(stride))
    {
        for (dst, src) in shaped_row.iter_mut().zip(src_row.as_chunks::<2>().0) {
            *dst = u16::from_ne_bytes(*src);
        }
    }
    target_plane
}

struct Plane16View<'a> {
    data: std::borrow::Cow<'a, [u16]>,
    stride: usize,
}

impl Default for Plane16View<'_> {
    fn default() -> Self {
        Plane16View {
            data: std::borrow::Cow::Owned(vec![]),
            stride: 0,
        }
    }
}

/// This is correct to transmute FFI data for Y plane and Alpha plane
fn transmute_y_plane16(
    plane: &dav1d::Plane,
    stride: usize,
    width: usize,
    height: usize,
) -> Plane16View<'_> {
    let mut y_plane_stride = stride >> 1;

    let mut bind_y = vec![];
    let plane_ref = plane.as_ref();

    let mut shape_y_plane = || {
        y_plane_stride = width;
        bind_y = reshape_plane(plane_ref, stride, width, height);
    };

    if stride & 1 == 0 {
        match bytemuck::try_cast_slice(plane_ref) {
            Ok(slice) => Plane16View {
                data: std::borrow::Cow::Borrowed(slice),
                stride: y_plane_stride,
            },
            Err(_) => {
                shape_y_plane();
                Plane16View {
                    data: std::borrow::Cow::Owned(bind_y),
                    stride: y_plane_stride,
                }
            }
        }
    } else {
        shape_y_plane();
        Plane16View {
            data: std::borrow::Cow::Owned(bind_y),
            stride: y_plane_stride,
        }
    }
}

/// This is correct to transmute FFI data for Y plane and Alpha plane
fn transmute_chroma_plane16(
    plane: &dav1d::Plane,
    pixel_layout: PixelLayout,
    stride: usize,
    width: usize,
    height: usize,
) -> Plane16View<'_> {
    let plane_ref = plane.as_ref();
    let mut chroma_plane_stride = stride >> 1;
    let mut bind_chroma = vec![];

    let mut shape_chroma_plane = || {
        chroma_plane_stride = match pixel_layout {
            PixelLayout::I400 => unreachable!(),
            PixelLayout::I420 | PixelLayout::I422 => width.div_ceil(2),
            PixelLayout::I444 => width,
        };
        let u_plane_height = match pixel_layout {
            PixelLayout::I400 => unreachable!(),
            PixelLayout::I420 => height.div_ceil(2),
            PixelLayout::I422 | PixelLayout::I444 => height,
        };
        bind_chroma = reshape_plane(plane_ref, stride, chroma_plane_stride, u_plane_height);
    };

    if stride & 1 == 0 {
        match bytemuck::try_cast_slice(plane_ref) {
            Ok(slice) => Plane16View {
                data: std::borrow::Cow::Borrowed(slice),
                stride: chroma_plane_stride,
            },
            Err(_) => {
                shape_chroma_plane();
                Plane16View {
                    data: std::borrow::Cow::Owned(bind_chroma),
                    stride: chroma_plane_stride,
                }
            }
        }
    } else {
        shape_chroma_plane();
        Plane16View {
            data: std::borrow::Cow::Owned(bind_chroma),
            stride: chroma_plane_stride,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialOrd, Eq, PartialEq)]
enum YuvMatrixStrategy {
    KrKb(YuvStandardMatrix),
    CgCo,
    Identity,
}

/// Getting one of prebuilt matrix of fails
fn get_matrix(
    david_matrix: dav1d::pixel::MatrixCoefficients,
) -> Result<YuvMatrixStrategy, ImageError> {
    match david_matrix {
        dav1d::pixel::MatrixCoefficients::Identity => Ok(YuvMatrixStrategy::Identity),
        dav1d::pixel::MatrixCoefficients::BT709 => {
            Ok(YuvMatrixStrategy::KrKb(YuvStandardMatrix::Bt709))
        }
        // This is arguable, some applications prefer to go with Bt.709 as default,
        // and some applications prefer Bt.601 as default.
        // For ex. `Chrome` always prefer Bt.709 even for SD content
        // However, nowadays standard should be Bt.709 for HD+ size otherwise Bt.601
        dav1d::pixel::MatrixCoefficients::Unspecified => {
            Ok(YuvMatrixStrategy::KrKb(YuvStandardMatrix::Bt709))
        }
        dav1d::pixel::MatrixCoefficients::Reserved => Err(ImageError::Unsupported(
            UnsupportedError::from_format_and_kind(
                ImageFormat::Avif.into(),
                UnsupportedErrorKind::GenericFeature(
                    "Using 'Reserved' color matrix is not supported".to_string(),
                ),
            ),
        )),
        dav1d::pixel::MatrixCoefficients::BT470M => {
            Ok(YuvMatrixStrategy::KrKb(YuvStandardMatrix::Bt470_6))
        }
        dav1d::pixel::MatrixCoefficients::BT470BG => {
            Ok(YuvMatrixStrategy::KrKb(YuvStandardMatrix::Bt601))
        }
        dav1d::pixel::MatrixCoefficients::ST170M => {
            Ok(YuvMatrixStrategy::KrKb(YuvStandardMatrix::Bt601))
        }
        dav1d::pixel::MatrixCoefficients::ST240M => {
            Ok(YuvMatrixStrategy::KrKb(YuvStandardMatrix::Smpte240))
        }
        dav1d::pixel::MatrixCoefficients::YCgCo => Ok(YuvMatrixStrategy::CgCo),
        dav1d::pixel::MatrixCoefficients::BT2020NonConstantLuminance => {
            Ok(YuvMatrixStrategy::KrKb(YuvStandardMatrix::Bt2020))
        }
        dav1d::pixel::MatrixCoefficients::BT2020ConstantLuminance => {
            // This matrix significantly differs from others because linearize values is required
            // to compute Y instead of Y'.
            // Actually it is almost everywhere is not implemented.
            // Libavif + libheif missing this also so actually AVIF images
            // with CL BT.2020 might be made only by mistake
            Err(ImageError::Unsupported(
                UnsupportedError::from_format_and_kind(
                    ImageFormat::Avif.into(),
                    UnsupportedErrorKind::GenericFeature(
                        "BT2020ConstantLuminance matrix is not supported".to_string(),
                    ),
                ),
            ))
        }
        dav1d::pixel::MatrixCoefficients::ST2085 => Err(ImageError::Unsupported(
            UnsupportedError::from_format_and_kind(
                ImageFormat::Avif.into(),
                UnsupportedErrorKind::GenericFeature("ST2085 matrix is not supported".to_string()),
            ),
        )),
        dav1d::pixel::MatrixCoefficients::ChromaticityDerivedConstantLuminance
        | dav1d::pixel::MatrixCoefficients::ChromaticityDerivedNonConstantLuminance => Err(
            ImageError::Unsupported(UnsupportedError::from_format_and_kind(
                ImageFormat::Avif.into(),
                UnsupportedErrorKind::GenericFeature(
                    "Chromaticity Derived Luminance matrix is not supported".to_string(),
                ),
            )),
        ),
        dav1d::pixel::MatrixCoefficients::ICtCp => Err(ImageError::Unsupported(
            UnsupportedError::from_format_and_kind(
                ImageFormat::Avif.into(),
                UnsupportedErrorKind::GenericFeature(
                    "ICtCp Derived Luminance matrix is not supported".to_string(),
                ),
            ),
        )),
    }
}

impl<R: Read> ImageDecoder for AvifDecoder<R> {
    fn dimensions(&self) -> (u32, u32) {
        (self.picture.width(), self.picture.height())
    }

    fn color_type(&self) -> ColorType {
        if self.picture.bit_depth() == 8 {
            ColorType::Rgba8
        } else {
            ColorType::Rgba16
        }
    }

    fn orientation(&mut self) -> ImageResult<Orientation> {
        Ok(self.orientation)
    }

    fn icc_profile(&mut self) -> ImageResult<Option<Vec<u8>>> {
        Ok(self.icc_profile.clone())
    }

    fn read_image(self, buf: &mut [u8]) -> ImageResult<()> {
        assert_eq!(u64::try_from(buf.len()), Ok(self.total_bytes()));

        let bit_depth = self.picture.bit_depth();

        // Normally this should never happen,
        // if this happens then there is an incorrect implementation somewhere else
        assert!(bit_depth == 8 || bit_depth == 10 || bit_depth == 12);

        let (width, height) = self.dimensions();
        // This is suspicious if this happens, better fail early
        if width == 0 || height == 0 {
            return Err(ImageError::Limits(LimitError::from_kind(
                LimitErrorKind::DimensionError,
            )));
        }

        let yuv_range = match self.picture.color_range() {
            dav1d::pixel::YUVRange::Limited => YuvIntensityRange::Tv,
            dav1d::pixel::YUVRange::Full => YuvIntensityRange::Pc,
        };

        let matrix_strategy = get_matrix(self.picture.matrix_coefficients())?;

        // Identity matrix should be possible only on 4:4:4
        if matrix_strategy == YuvMatrixStrategy::Identity
            && self.picture.pixel_layout() != PixelLayout::I444
        {
            return Err(ImageError::Decoding(DecodingError::new(
                ImageFormat::Avif.into(),
                AvifDecoderError::YuvLayoutOnIdentityMatrix(self.picture.pixel_layout()),
            )));
        }

        if matrix_strategy == YuvMatrixStrategy::CgCo
            && self.picture.pixel_layout() == PixelLayout::I400
        {
            return Err(ImageError::Decoding(DecodingError::new(
                ImageFormat::Avif.into(),
                AvifDecoderError::UnsupportedLayoutAndMatrix(
                    self.picture.pixel_layout(),
                    matrix_strategy,
                ),
            )));
        }

        if bit_depth == 8 {
            let ref_y = self.picture.plane(PlanarImageComponent::Y);
            let ref_u = self.picture.plane(PlanarImageComponent::U);
            let ref_v = self.picture.plane(PlanarImageComponent::V);

            let image = YuvPlanarImage {
                y_plane: ref_y.as_ref(),
                y_stride: self.picture.stride(PlanarImageComponent::Y) as usize,
                u_plane: ref_u.as_ref(),
                u_stride: self.picture.stride(PlanarImageComponent::U) as usize,
                v_plane: ref_v.as_ref(),
                v_stride: self.picture.stride(PlanarImageComponent::V) as usize,
                width: width as usize,
                height: height as usize,
            };

            match matrix_strategy {
                YuvMatrixStrategy::KrKb(standard) => {
                    let worker = match self.picture.pixel_layout() {
                        PixelLayout::I400 => yuv400_to_rgba8,
                        PixelLayout::I420 => yuv420_to_rgba8,
                        PixelLayout::I422 => yuv422_to_rgba8,
                        PixelLayout::I444 => yuv444_to_rgba8,
                    };

                    worker(image, buf, yuv_range, standard)?;
                }
                YuvMatrixStrategy::CgCo => {
                    let worker = match self.picture.pixel_layout() {
                        PixelLayout::I400 => unreachable!(),
                        PixelLayout::I420 => ycgco420_to_rgba8,
                        PixelLayout::I422 => ycgco422_to_rgba8,
                        PixelLayout::I444 => ycgco444_to_rgba8,
                    };

                    worker(image, buf, yuv_range)?;
                }
                YuvMatrixStrategy::Identity => {
                    let worker = match self.picture.pixel_layout() {
                        PixelLayout::I400 => unreachable!(),
                        PixelLayout::I420 => unreachable!(),
                        PixelLayout::I422 => unreachable!(),
                        PixelLayout::I444 => gbr_to_rgba8,
                    };

                    worker(image, buf, yuv_range)?;
                }
            }

            // Squashing alpha plane into a picture
            if let Some(picture) = self.alpha_picture {
                let stride = picture.stride(PlanarImageComponent::Y) as usize;
                let plane = picture.plane(PlanarImageComponent::Y);

                for (buf, slice) in Iterator::zip(
                    buf.chunks_exact_mut(width as usize * 4),
                    plane.as_ref().chunks_exact(stride),
                ) {
                    for (rgba, a_src) in buf.as_chunks_mut::<4>().0.iter_mut().zip(slice) {
                        rgba[3] = *a_src;
                        if self.premultiplied_alpha {
                            for color in &mut rgba[..3] {
                                *color = unassociate(u16::from(*color), u16::from(*a_src), 255) as u8;
                            }
                        }
                    }
                }
            }
        } else {
            self.process_16bit_picture(buf, yuv_range, matrix_strategy)?;
        }

        Ok(())
    }

    fn read_image_boxed(self: Box<Self>, buf: &mut [u8]) -> ImageResult<()> {
        (*self).read_image(buf)
    }
}

impl<R: Read> AvifDecoder<R> {
    fn process_16bit_picture(
        &self,
        target: &mut [u8],
        yuv_range: YuvIntensityRange,
        matrix_strategy: YuvMatrixStrategy,
    ) -> ImageResult<()> {
        let y_dav1d_plane = self.picture.plane(PlanarImageComponent::Y);

        let (width, height) = (self.picture.width(), self.picture.height());
        let bit_depth = self.picture.bit_depth();

        // dav1d may return not aligned and not correctly constrained data,
        // or at least I can't find guarantees on that
        // so if it is happened, instead casting we'll need to reshape it into a target slice
        // required criteria: bytemuck allows this align of this data, and stride must be dividable by 2

        let y_plane_view = transmute_y_plane16(
            &y_dav1d_plane,
            self.picture.stride(PlanarImageComponent::Y) as usize,
            width as usize,
            height as usize,
        );

        let u_dav1d_plane = self.picture.plane(PlanarImageComponent::U);
        let v_dav1d_plane = self.picture.plane(PlanarImageComponent::V);
        let mut u_plane_view = Plane16View::default();
        let mut v_plane_view = Plane16View::default();

        if self.picture.pixel_layout() != PixelLayout::I400 {
            u_plane_view = transmute_chroma_plane16(
                &u_dav1d_plane,
                self.picture.pixel_layout(),
                self.picture.stride(PlanarImageComponent::U) as usize,
                width as usize,
                height as usize,
            );
            v_plane_view = transmute_chroma_plane16(
                &v_dav1d_plane,
                self.picture.pixel_layout(),
                self.picture.stride(PlanarImageComponent::V) as usize,
                width as usize,
                height as usize,
            );
        }

        let alpha = self.alpha_picture.as_ref().map(|picture| {
            (
                picture.plane(PlanarImageComponent::Y),
                picture.stride(PlanarImageComponent::Y) as usize,
            )
        });
        let alpha_view = alpha.as_ref().map(|(plane, stride)| {
            transmute_y_plane16(plane, *stride, width as usize, height as usize)
        });
        let max_sample = (1 << bit_depth) - 1;
        let width = width as usize;
        let height = height as usize;
        let layout = self.picture.pixel_layout();

        let convert = |target: &mut [u16], first_row: usize, rows: usize| -> ImageResult<()> {
            // Bands start on a chroma row boundary for 4:2:0.
            let (chroma_row, chroma_rows) = if layout == PixelLayout::I420 {
                (first_row / 2, rows.div_ceil(2))
            } else {
                (first_row, rows)
            };
            let image = YuvPlanarImage {
                y_plane: &y_plane_view.data
                    [first_row * y_plane_view.stride..(first_row + rows) * y_plane_view.stride],
                y_stride: y_plane_view.stride,
                u_plane: &u_plane_view.data[chroma_row * u_plane_view.stride
                    ..(chroma_row + chroma_rows) * u_plane_view.stride],
                u_stride: u_plane_view.stride,
                v_plane: &v_plane_view.data[chroma_row * v_plane_view.stride
                    ..(chroma_row + chroma_rows) * v_plane_view.stride],
                v_stride: v_plane_view.stride,
                width,
                height: rows,
            };
            match matrix_strategy {
                YuvMatrixStrategy::KrKb(standard) => {
                    let worker = match layout {
                        PixelLayout::I400 => {
                            if bit_depth == 10 {
                                yuv400_to_rgba10
                            } else {
                                yuv400_to_rgba12
                            }
                        }
                        PixelLayout::I420 => {
                            if bit_depth == 10 {
                                yuv420_to_rgba10
                            } else {
                                yuv420_to_rgba12
                            }
                        }
                        PixelLayout::I422 => {
                            if bit_depth == 10 {
                                yuv422_to_rgba10
                            } else {
                                yuv422_to_rgba12
                            }
                        }
                        PixelLayout::I444 => {
                            if bit_depth == 10 {
                                yuv444_to_rgba10
                            } else {
                                yuv444_to_rgba12
                            }
                        }
                    };
                    worker(image, target, yuv_range, standard)?;
                }
                YuvMatrixStrategy::CgCo => {
                    let worker = match layout {
                        PixelLayout::I400 => unreachable!(),
                        PixelLayout::I420 => {
                            if bit_depth == 10 {
                                ycgco420_to_rgba10
                            } else {
                                ycgco420_to_rgba12
                            }
                        }
                        PixelLayout::I422 => {
                            if bit_depth == 10 {
                                ycgco422_to_rgba10
                            } else {
                                ycgco422_to_rgba12
                            }
                        }
                        PixelLayout::I444 => {
                            if bit_depth == 10 {
                                ycgco444_to_rgba10
                            } else {
                                ycgco444_to_rgba12
                            }
                        }
                    };
                    worker(image, target, yuv_range)?;
                }
                YuvMatrixStrategy::Identity => {
                    let worker = match layout {
                        PixelLayout::I400 => unreachable!(),
                        PixelLayout::I420 => unreachable!(),
                        PixelLayout::I422 => unreachable!(),
                        PixelLayout::I444 => {
                            if bit_depth == 10 {
                                gbr_to_rgba10
                            } else {
                                gbr_to_rgba12
                            }
                        }
                    };
                    worker(image, target, yuv_range)?;
                }
            }


            if let Some(view) = &alpha_view {
                let alpha_rows = view.data[first_row * view.stride..].chunks_exact(view.stride);
                for (row, alpha_row) in target.chunks_exact_mut(width * 4).zip(alpha_rows) {
                    for (rgba, a_src) in row.as_chunks_mut::<4>().0.iter_mut().zip(alpha_row) {
                        rgba[3] = *a_src;
                        if self.premultiplied_alpha {
                            for color in &mut rgba[..3] {
                                *color = unassociate(*color, *a_src, max_sample);
                            }
                        }
                    }
                }
            }

            // Scale the entire coded range to 16-bit, including opaque alpha.
            for item in target {
                *item = scale_to_u16(*item, max_sample);
            }
            Ok(())
        };

        if let Ok(aligned) = bytemuck::try_cast_slice_mut(target) {
            return convert(aligned, 0, height);
        }

        // Unaligned callers need scratch for the SIMD converters, not another full image.
        const BAND_ROWS: usize = 8;
        let band_len = width * 4 * height.min(BAND_ROWS);
        let mut scratch = Vec::new();
        scratch.try_reserve_exact(band_len)?;
        scratch.resize(band_len, 0);
        for (band, dst) in target.as_chunks_mut::<2>().0.chunks_mut(band_len).enumerate() {
            let rows = dst.len() / (width * 4);
            let samples = &mut scratch[..dst.len()];
            convert(samples, band * BAND_ROWS, rows)?;
            for (dst, src) in dst.iter_mut().zip(samples) {
                *dst = src.to_ne_bytes();
            }
        }

        Ok(())
    }
}

fn unassociate(color: u16, alpha: u16, maximum: u16) -> u16 {
    let alpha = u32::from(alpha);
    let maximum = u32::from(maximum);
    if alpha == 0 {
        return 0;
    }
    ((u32::from(color) * maximum + alpha / 2) / alpha).min(maximum) as u16
}

fn scale_to_u16(sample: u16, maximum: u16) -> u16 {
    let range = u32::from(maximum);
    let sample = u32::from(sample.min(maximum));
    ((sample * u32::from(u16::MAX) + range / 2) / range) as u16
}

fn decode_picture(coded: &[u8], frame_size_limit: u32) -> ImageResult<dav1d::Picture> {
    if coded.is_empty() {
        return Err(error_map("AVIF item contains no coded data"));
    }
    let mut settings = dav1d::Settings::new();
    settings.set_max_frame_delay(1);
    settings.set_frame_size_limit(frame_size_limit);
    let mut decoder = dav1d::Decoder::with_settings(&settings).map_err(error_map)?;
    let mut pending = match decoder.send_data(coded.to_vec(), None, None, None) {
        Ok(()) => false,
        Err(dav1d::Error::Again) => true,
        Err(error) => return Err(error_map(error)),
    };

    loop {
        match decoder.get_picture() {
            Ok(picture) => return Ok(picture),
            Err(dav1d::Error::Again) if pending => {
                match decoder.send_pending_data() {
                    Ok(()) => pending = false,
                    Err(dav1d::Error::Again) => {}
                    Err(error) => return Err(error_map(error)),
                }
            }
            Err(dav1d::Error::Again) => {
                // No further input can arrive. At end of stream, a drain call
                // can still return a frame delayed by the decoder.
                return decoder.get_picture().map_err(|error| match error {
                    dav1d::Error::Again => error_map("AVIF item produced no picture"),
                    _ => error_map(error),
                });
            }
            Err(error) => return Err(error_map(error)),
        }
    }
}

#[cfg(test)]
mod audit_tests {
    use super::*;

    #[cfg(feature = "avif")]
    #[test]
    fn avif_16_bit_unaligned_output_matches_aligned_over_multiple_bands() {
        const WIDTH: usize = 23;
        const HEIGHT: usize = 17;
        let pixels: Vec<_> = (0..WIDTH * HEIGHT)
            .map(|i| ravif::RGBA8::new(i as u8, (i * 3) as u8, (i * 5) as u8, (i * 7) as u8))
            .collect();
        let encoded = ravif::Encoder::new()
            .with_speed(10)
            .with_bit_depth(ravif::BitDepth::Ten)
            .encode_rgba(ravif::Img::new(pixels.as_slice(), WIDTH, HEIGHT))
            .unwrap();
        let open = || AvifDecoder::new(encoded.avif_file.as_slice()).unwrap();
        let decoder = open();
        assert_eq!(decoder.color_type(), ColorType::Rgba16);
        assert_eq!(decoder.dimensions(), (WIDTH as u32, HEIGHT as u32));
        let samples = WIDTH * HEIGHT * 4;
        let mut aligned = vec![0u16; samples];
        decoder.read_image(bytemuck::cast_slice_mut(&mut aligned)).unwrap();

        let mut storage = vec![0x5a5au16; samples + 1];
        let bytes = bytemuck::cast_slice_mut::<_, u8>(&mut storage);
        let unaligned = &mut bytes[1..1 + samples * 2];
        assert!(bytemuck::try_cast_slice_mut::<u8, u16>(unaligned).is_err());
        open().read_image(unaligned).unwrap();
        assert_eq!(unaligned, bytemuck::cast_slice::<_, u8>(&aligned));
        assert_eq!((bytes[0], bytes[samples * 2 + 1]), (0x5a, 0x5a));
    }

    #[cfg(feature = "avif")]
    #[test]
    fn avif_compatible_brand_is_detected_and_decoded() {
        use crate::{ExtendedColorType, ImageEncoder, ImageFormat, ImageReader};
        use std::io::{BufReader, Cursor};

        let mut encoded = Vec::new();
        crate::codecs::avif::AvifEncoder::new(&mut encoded)
            .write_image(&[80, 60, 40, 128].repeat(16), 4, 4, ExtendedColorType::Rgba8)
            .unwrap();
        let expected = crate::load_from_memory(&encoded).unwrap().to_rgba8();

        assert_eq!(&encoded[4..12], b"ftypavif");
        let end = u32::from_be_bytes(encoded[..4].try_into().unwrap()) as usize;
        let offset = encoded[16..end]
            .chunks_exact(4)
            .position(|brand| brand == b"miaf")
            .unwrap() * 4 + 16;
        // Change the major brand without moving the other boxes or their item offsets.
        encoded[8..12].copy_from_slice(b"mif1");
        encoded[offset..offset + 4].copy_from_slice(b"avif");
        let direct = crate::load_from_memory_with_format(&encoded, ImageFormat::Avif).unwrap();
        assert_eq!(direct.to_rgba8(), expected, "the decoder accepts this exact file");

        assert_eq!(crate::guess_format(&encoded).unwrap(), ImageFormat::Avif);
        for capacity in [5, 16, 32] {
            let reader = ImageReader::new(BufReader::with_capacity(capacity, Cursor::new(&encoded)))
                .with_guessed_format()
                .unwrap();
            assert_eq!(reader.format(), Some(ImageFormat::Avif));
            assert_eq!(reader.decode().unwrap().to_rgba8(), expected);
        }
    }

    #[cfg(feature = "avif")]
    #[test]
    fn avif_reader_applies_constructor_limits_to_a_valid_image() {
        use crate::{codecs::avif::AvifEncoder, ExtendedColorType, ImageEncoder, ImageReader};
        use std::io::Cursor;

        let mut encoded = Vec::new();
        AvifEncoder::new(&mut encoded)
            .write_image(&[80, 60, 40, 128].repeat(16), 4, 4, ExtendedColorType::Rgba8)
            .unwrap();
        let make_reader = || ImageReader::with_format(Cursor::new(encoded.as_slice()), ImageFormat::Avif);
        let valid = make_reader().decode().unwrap();
        assert_eq!((valid.width(), valid.height()), (4, 4));
        assert!(valid.as_rgba8().unwrap().pixels().all(|pixel| pixel[3] == 128));

        // A single-axis limit cannot be expressed as dav1d's area limit.
        // Make that native budget too small as well, then require the dimension
        // error to win: this proves metadata was checked before native decode.
        for width_limit in [true, false] {
            let mut limits = Limits::no_limits();
            if width_limit {
                limits.max_image_width = Some(3);
            } else {
                limits.max_image_height = Some(3);
            }
            limits.max_alloc = Some(1);
            let outcome = AvifDecoder::with_limits(encoded.as_slice(), limits);
            assert!(matches!(outcome, Err(ImageError::Limits(error))
                if error.kind() == LimitErrorKind::DimensionError));
        }

        let mut limits = Limits::no_limits();
        limits.max_image_width = Some(3);
        limits.max_image_height = Some(4);
        let mut limited = make_reader();
        limited.limits(limits);
        assert!(limited.decode().is_err());
    }


    #[test]
    fn avif_unsupported_grid_is_distinct_from_other_reported_properties() {
        let mut features = UnsupportedFeatures::new();
        features.insert(Feature::A1lx);
        reject_selected_grid(&features).unwrap();
        features.insert(Feature::Grid);
        assert!(reject_selected_grid(&features).is_err());
    }

    #[test]
    fn avif_high_bit_depth_expands_full_code_range() {
        for maximum in [1023, 4095] {
            assert_eq!(scale_to_u16(0, maximum), 0);
            assert_eq!(scale_to_u16(maximum, maximum), u16::MAX);
            let expected = (65535.0 * f64::from(maximum / 2) / f64::from(maximum)).round() as u16;
            assert_eq!(scale_to_u16(maximum / 2, maximum), expected);
        }
    }

    #[test]
    fn avif_premultiplied_samples_return_straight_color() {
        assert_eq!(unassociate(0, 0, 255), 0);
        assert_eq!(unassociate(64, 128, 255), 128);
        assert_eq!(unassociate(511, 1023, 1023), 511);
        assert_eq!(unassociate(500, 10, 4095), 4095);
    }

    #[test]
    fn avif_orientation_follows_container_rotation_then_mirror() {
        use ImageMirror::{LeftRight, TopBottom};
        use ImageRotation::{D0, D180, D270, D90};
        for (rotation, expected) in [
            (D0, Orientation::NoTransforms),
            (D90, Orientation::Rotate270),
            (D180, Orientation::Rotate180),
            (D270, Orientation::Rotate90),
        ] {
            assert_eq!(container_orientation(rotation, None), expected);
        }
        assert_eq!(container_orientation(D0, Some(&TopBottom)), Orientation::FlipVertical);
        assert_eq!(container_orientation(D90, Some(&LeftRight)), Orientation::Rotate270FlipH);
        assert_eq!(container_orientation(D90, Some(&TopBottom)), Orientation::Rotate90FlipH);
        assert_eq!(container_orientation(D270, Some(&LeftRight)), Orientation::Rotate90FlipH);
    }
}
