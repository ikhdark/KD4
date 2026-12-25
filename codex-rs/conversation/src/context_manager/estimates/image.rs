//! Owns the model-visible cost of one image input.

use std::num::NonZeroUsize;
use std::sync::LazyLock;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_protocol::models::ImageDetail;
use codex_utils_cache::BlockingLruCache;
use codex_utils_image::MAX_PROMPT_IMAGE_SOURCE_BYTES;
use codex_utils_output_truncation::approx_bytes_for_tokens;
use sha2::Digest;
use sha2::Sha256;

use super::super::history::ContextManager;

const CHECKPOINT_REJECTED: &str = "image measurement checkpoint rejected";
pub(crate) const IMAGE_CHECKPOINT_CANNOT_FAIL: &str = "the image checkpoint cannot fail";

/// Approximate model-visible byte cost for one image input.
///
/// The estimator later converts bytes to tokens using a 4-bytes/token heuristic
/// with ceiling division, so 7,373 bytes maps to approximately 1,844 tokens.
pub(super) const RESIZED_IMAGE_BYTES_ESTIMATE: i64 = 7373;

// See https://platform.openai.com/docs/guides/images-vision#calculating-costs.
// Use a direct 32px patch count only for `detail: "original"`;
// all other image inputs continue to use `RESIZED_IMAGE_BYTES_ESTIMATE`.
const ORIGINAL_IMAGE_PATCH_SIZE: u32 = 32;

// See https://platform.openai.com/docs/guides/images-vision#model-sizing-behavior.
// Keep this hard-coded for now; move it into model capabilities if the patch
// budget starts changing often across model releases.
const ORIGINAL_IMAGE_MAX_PATCHES: usize = 10_000;

const ORIGINAL_IMAGE_ESTIMATE_CACHE_SIZE: usize = 32;

static ORIGINAL_IMAGE_ESTIMATE_CACHE: LazyLock<BlockingLruCache<[u8; 32], Option<i64>>> =
    LazyLock::new(|| {
        BlockingLruCache::new(
            NonZeroUsize::new(ORIGINAL_IMAGE_ESTIMATE_CACHE_SIZE).unwrap_or(NonZeroUsize::MIN),
        )
    });

/// Extracts inline image bytes for the original-detail dimension estimate.
const IMAGE_MEASUREMENT_CHUNK_BYTES: usize = 64 * 1024;

fn parse_base64_image_data_url<'a>(
    url: &'a str,
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<Option<&'a str>> {
    let Some(data) = url.get("data:".len()..) else { return Ok(None) };
    if !url.as_bytes()[.."data:".len()].eq_ignore_ascii_case(b"data:")
        || !data.as_bytes().get(.."image/".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"image/"))
    {
        return Ok(None);
    }
    let mut mime_end = None;
    let mut parameter_start = 0;
    let mut has_base64 = false;
    let mut base = 0;
    for chunk in data.as_bytes().chunks(IMAGE_MEASUREMENT_CHUNK_BYTES) {
        checkpoint()?;
        for found in memchr::memchr2_iter(b';', b',', chunk) {
            let end = base + found;
            if mime_end.is_none() {
                mime_end = Some(end);
            } else {
                has_base64 |= data.as_bytes()[parameter_start..end].eq_ignore_ascii_case(b"base64");
            }
            if chunk[found] == b',' {
                let mime = &data.as_bytes()[..mime_end.unwrap_or(end)];
                let is_image = mime.get(.."image/".len())
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"image/"));
                return Ok((has_base64 && is_image).then(|| &data[end + 1..]));
            }
            parameter_start = end + 1;
        }
        base += chunk.len();
    }
    Ok(None)
}

fn estimate_original_image_bytes(
    image_url: &str,
    checkpoint: &impl Fn() -> serde_json::Result<()>,
) -> serde_json::Result<Option<i64>> {
    checkpoint()?;
    let payload = match parse_base64_image_data_url(image_url, checkpoint)? {
        Some(payload) => payload,
        None => {
            tracing::trace!(target: "codex_core::context_manager::history", "skipping original-detail estimate for non-base64 image data URL");
            return Ok(None);
        }
    };
    let max_encoded_len = MAX_PROMPT_IMAGE_SOURCE_BYTES
        .saturating_add(2)
        .saturating_div(3)
        .saturating_mul(4);
    if payload.len() > max_encoded_len {
        tracing::trace!(target: "codex_core::context_manager::history",
            payload_bytes = payload.len(), "skipping oversized original-detail image estimate");
        return Ok(None);
    }
    let mut hasher = Sha256::new();
    for chunk in image_url.as_bytes().chunks(IMAGE_MEASUREMENT_CHUNK_BYTES) {
        checkpoint()?;
        hasher.update(chunk);
    }
    let key: [u8; 32] = hasher.finalize().into();
    if let Some(estimate) = ORIGINAL_IMAGE_ESTIMATE_CACHE.get(&key) {
        return Ok(estimate);
    }
    let estimate = (|| {
        let mut bytes = Vec::with_capacity(payload.len().saturating_div(4).saturating_mul(3));
        let mut chunks = payload.as_bytes().chunks(IMAGE_MEASUREMENT_CHUNK_BYTES).peekable();
        while let Some(chunk) = chunks.next() {
            checkpoint()?;
            // A padded non-final chunk is not a valid continuation of the URL.
            if chunks.peek().is_some() && chunk.contains(&b'=') {
                return Ok(None);
            }
            if let Err(error) = BASE64_STANDARD.decode_vec(chunk, &mut bytes) {
                tracing::trace!(target: "codex_core::context_manager::history", "failed to decode original-detail image payload: {error}");
                return Ok(None);
            }
        }
        if bytes.len() > MAX_PROMPT_IMAGE_SOURCE_BYTES {
            return Ok(None);
        }
        checkpoint()?;
        let rejected = std::cell::RefCell::new(None);
        let checkpoint_io = || match checkpoint() {
            Ok(()) if rejected.borrow().is_none() => Ok(()),
            Ok(()) => Err(std::io::Error::other(CHECKPOINT_REJECTED)),
            Err(error) => {
                if rejected.borrow().is_none() {
                    rejected.replace(Some(error));
                }
                Err(std::io::Error::other(CHECKPOINT_REJECTED))
            }
        };
        let dimensions = codex_utils_image::prompt_image_dimensions_with_checkpoint(&bytes, &checkpoint_io);
        if let Some(error) = rejected.into_inner() {
            return Err(error);
        }
        checkpoint()?;
        let dimensions = match dimensions {
            Ok(dimensions) => dimensions,
            Err(error) => {
                tracing::trace!(target: "codex_core::context_manager::history", "failed to inspect original-detail image bytes: {error}");
                return Ok(None);
            }
        };
        let width = i64::from(dimensions.0);
        let height = i64::from(dimensions.1);
        let patch_size = i64::from(ORIGINAL_IMAGE_PATCH_SIZE);
        let patches_wide = width.saturating_add(patch_size.saturating_sub(1)) / patch_size;
        let patches_high = height.saturating_add(patch_size.saturating_sub(1)) / patch_size;
        let patch_count = patches_wide.saturating_mul(patches_high);
        let patch_count = usize::try_from(patch_count).unwrap_or(usize::MAX);
        let patch_count = patch_count.min(ORIGINAL_IMAGE_MAX_PATCHES);
        Ok::<_, serde_json::Error>(Some(
            i64::try_from(approx_bytes_for_tokens(patch_count)).unwrap_or(i64::MAX),
        ))
    })()?;
    checkpoint()?;
    ORIGINAL_IMAGE_ESTIMATE_CACHE.insert(key, estimate);
    Ok(estimate)
}

pub fn estimate_image_bytes(image_url: &str, detail: Option<ImageDetail>) -> i64 {
    ContextManager::estimate_image_bytes_with_checkpoint(image_url, detail, &|| Ok(()))
        .unwrap_or_else(|error| panic!("{IMAGE_CHECKPOINT_CANNOT_FAIL}: {error:?}"))
}

impl ContextManager {
    pub(crate) fn estimate_image_bytes_with_checkpoint(
        image_url: &str,
        detail: Option<ImageDetail>,
        checkpoint: &impl Fn() -> serde_json::Result<()>,
    ) -> serde_json::Result<i64> {
        match detail {
            Some(ImageDetail::Original) => Ok(
                estimate_original_image_bytes(image_url, checkpoint)?
                    .unwrap_or(RESIZED_IMAGE_BYTES_ESTIMATE),
            ),
            _ => Ok(RESIZED_IMAGE_BYTES_ESTIMATE),
        }
    }
}
