use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use image::ImageDecoder;
use image::ImageReader;

const DATA_URL_PREFIX: &str = "data:";
pub const PROMPT_IMAGE_PATCH_SIZE: u32 = 32;
/// Maximum width or height used when resizing images before uploading.
pub const MAX_DIMENSION: u32 = 2048;
/// Maximum accepted byte length for prompt image input representations.
///
/// This is a high sanity guard against pathological inputs, not a protocol
/// requirement or target upload size.
pub const MAX_PROMPT_IMAGE_INPUT_BYTES: usize = 1024 * 1024 * 1024;
/// Maximum source byte length accepted by local tools before prompt-image processing.
///
/// Source bytes can coexist with a base64 representation and downstream copies,
/// so this memory-safety bound is intentionally tighter than the high sanity
/// guard for already-materialized prompt input representations.
pub const MAX_PROMPT_IMAGE_SOURCE_BYTES: usize = 64 * 1024 * 1024;
const MAX_IMAGE_METADATA_BYTES: u64 = 16 * 1024 * 1024;

mod container;
pub mod error;
mod prompt_encoding;

use container::PNG_SIGNATURE;
use container::validated_png_profile;
use prompt_encoding::load_selected_for_prompt_bytes;

pub use crate::error::ImageProcessingError;

/// Bounded local acquisition for synchronous protocol/clipboard callers. Core
/// sessions use ExecutorFileSystem's cancellable stable-snapshot reader instead.
pub fn read_image_source(path: &Path) -> std::io::Result<Vec<u8>> {
    let metadata = std::fs::metadata(path)?;
    validate_image_source(metadata.is_file(), metadata.len())?;
    let mut file = std::fs::File::open(path)?;
    read_opened_image_source(&mut file)
}

pub fn validate_image_source(is_file: bool, size: u64) -> std::io::Result<()> {
    if !is_file || size > MAX_PROMPT_IMAGE_SOURCE_BYTES as u64 {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "image source must be a regular file no larger than 64 MiB",
        ))
    } else {
        Ok(())
    }
}

/// Validate and read an already opened source from its current offset, so the
/// bytes read belong to the object that was validated.
fn read_opened_image_source(file: &mut std::fs::File) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let before = file.metadata()?;
    validate_image_source(before.is_file(), before.len())?;
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_PROMPT_IMAGE_SOURCE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    if bytes.len() > MAX_PROMPT_IMAGE_SOURCE_BYTES
        || before.len() != bytes.len() as u64
        || before.len() != after.len()
        || before.modified()? != after.modified()?
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "image source changed or exceeded its size limit",
        ));
    }
    Ok(bytes)
}

#[derive(Debug, Clone)]
pub struct EncodedImage {
    pub bytes: Arc<[u8]>,
    pub mime: &'static str,
    pub width: u32,
    pub height: u32,
    pub source_dimensions: (u32, u32),
    /// A static decoder does not establish the contents of later frames.
    pub animation_present: bool,
    /// Non-identity EXIF orientation (2..=8) retained with a region selection.
    /// Region coordinates address stored pixels, before that orientation.
    pub region_exif_orientation: Option<u8>,
}

/// A pixel rectangle in the stored source grid, origin at the top-left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PromptImageRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl PromptImageRegion {
    /// Non-empty and entirely inside a source of the given dimensions.
    fn fits(self, (source_width, source_height): (u32, u32)) -> bool {
        self.width > 0
            && self.height > 0
            && self.x.checked_add(self.width).is_some_and(|right| right <= source_width)
            && self.y.checked_add(self.height).is_some_and(|bottom| bottom <= source_height)
    }
}

impl EncodedImage {
    pub fn into_data_url(self) -> String {
        data_url_from_bytes(self.mime, &self.bytes)
    }
}

/// Wraps image bytes in a data URL without decoding or validating them.
pub fn data_url_from_bytes(mime: &str, bytes: &[u8]) -> String {
    const BASE64_MARKER: &str = ";base64,";
    let prefix_len = DATA_URL_PREFIX.len() + mime.len() + BASE64_MARKER.len();
    // Reserve the full payload up front; multi-megabyte images otherwise
    // regrow and copy the string repeatedly while encoding.
    let payload_len = base64::encoded_len(bytes.len(), /*padding*/ true).unwrap_or(0);
    let mut url = String::with_capacity(prefix_len.saturating_add(payload_len));
    url.push_str(DATA_URL_PREFIX);
    url.push_str(mime);
    url.push_str(BASE64_MARKER);
    BASE64_STANDARD.encode_string(bytes, &mut url);
    url
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PromptImageMode {
    ResizeToFit,
    Original,
    ResizeWithLimits(PromptImageResizeLimits),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PromptImageResizeLimits {
    pub max_dimension: u32,
    pub max_patches: usize,
}

fn validate_resize_mode(mode: PromptImageMode) -> Result<(), ImageProcessingError> {
    if let PromptImageMode::ResizeWithLimits(limits) = mode
        && (limits.max_dimension == 0 || limits.max_patches == 0)
    {
        return Err(ImageProcessingError::InvalidResizeLimits);
    }
    Ok(())
}

pub fn load_for_prompt_bytes(
    path: &Path,
    file_bytes: Vec<u8>,
    mode: PromptImageMode,
) -> Result<EncodedImage, ImageProcessingError> {
    load_selected_for_prompt_bytes(path, file_bytes, mode, None)
}

/// Decode the source under the same guards, keep only `region`, then apply
/// `mode` to that selection. The whole image is still decoded first.
pub fn load_region_for_prompt_bytes(
    path: &Path,
    file_bytes: Vec<u8>,
    mode: PromptImageMode,
    region: PromptImageRegion,
) -> Result<EncodedImage, ImageProcessingError> {
    load_selected_for_prompt_bytes(path, file_bytes, mode, Some(region))
}

/// Dimension-only probes share the constructor metadata bound with preparation.
pub fn prompt_image_dimensions(bytes: &[u8]) -> image::ImageResult<(u32, u32)> {
    prompt_image_dimensions_with_checkpoint(bytes, &|| Ok(()))
}

/// Keep dimension probes responsive without changing decoder formats or limits.
/// The decoder retains its existing allocation bound; input and ICC expansion
/// have bounded spans between checkpoints.
pub fn prompt_image_dimensions_with_checkpoint(
    bytes: &[u8],
    checkpoint: &impl Fn() -> std::io::Result<()>,
) -> image::ImageResult<(u32, u32)> {
    checkpoint()?;
    let input = CheckpointImageInput { cursor: Cursor::new(bytes), checkpoint };
    let mut reader = ImageReader::new(std::io::BufReader::new(input)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_IMAGE_METADATA_BYTES);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    if bytes.starts_with(PNG_SIGNATURE) {
        validated_png_profile(bytes, &mut decoder, checkpoint)?;
    }
    let dimensions = decoder.dimensions();
    checkpoint()?;
    Ok(dimensions)
}

struct CheckpointImageInput<'a, F> {
    cursor: Cursor<&'a [u8]>,
    checkpoint: &'a F,
}

impl<F: Fn() -> std::io::Result<()>> std::io::Read for CheckpointImageInput<'_, F> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        (self.checkpoint)()?;
        let len = output.len().min(64 * 1024);
        std::io::Read::read(&mut self.cursor, &mut output[..len])
    }
}

impl<F: Fn() -> std::io::Result<()>> std::io::Seek for CheckpointImageInput<'_, F> {
    fn seek(&mut self, position: std::io::SeekFrom) -> std::io::Result<u64> {
        (self.checkpoint)()?;
        std::io::Seek::seek(&mut self.cursor, position)
    }
}

pub fn prompt_image_dimensions_from_path(path: &Path) -> image::ImageResult<(u32, u32)> {
    // Decoder construction can read past the header (JPEG reads to EOF).
    // Acquire the same bounded, stable snapshot for every format.
    prompt_image_dimensions(&read_image_source(path)?)
}

pub fn load_data_url_for_prompt(
    image_url: &str,
    mode: PromptImageMode,
) -> Result<EncodedImage, ImageProcessingError> {
    validate_resize_mode(mode)?;
    let rest = image_url
        .get(..DATA_URL_PREFIX.len())
        .filter(|prefix| prefix.eq_ignore_ascii_case(DATA_URL_PREFIX))
        .and_then(|_| image_url.get(DATA_URL_PREFIX.len()..))
        .ok_or_else(|| ImageProcessingError::InvalidDataUrl {
            reason: "missing data: prefix".to_string(),
        })?;
    let (metadata, encoded) =
        rest.split_once(',')
            .ok_or_else(|| ImageProcessingError::InvalidDataUrl {
                reason: "missing comma separator".to_string(),
            })?;
    if !metadata
        .split(';')
        .any(|part| part.eq_ignore_ascii_case("base64"))
    {
        return Err(ImageProcessingError::InvalidDataUrl {
            reason: "only base64 data URLs are supported".to_string(),
        });
    }

    let source_payload_limit =
        base64::encoded_len(MAX_PROMPT_IMAGE_SOURCE_BYTES, true).unwrap_or(usize::MAX);
    if encoded.len() > source_payload_limit {
        return Err(ImageProcessingError::ImageTooLarge {
            representation: "base64 payload",
            size: encoded.len(),
            max: source_payload_limit,
        });
    }
    let file_bytes =
        BASE64_STANDARD
            .decode(encoded)
            .map_err(|source| ImageProcessingError::InvalidDataUrl {
                reason: format!("invalid base64 payload: {source}"),
            })?;

    load_for_prompt_bytes(Path::new("<data-url-image>"), file_bytes, mode)
}
