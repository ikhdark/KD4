//! Owns whether bytes returned by the provider are an acceptable image.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use codex_utils_image::MAX_PROMPT_IMAGE_SOURCE_BYTES;
use codex_utils_image::PromptImageMode;
use codex_utils_image::load_for_prompt_bytes;

use super::failure::ImageFailure;

/// Validate provider bytes even when persistence is disabled or fails.
pub(super) fn validate_generated_image(
    mut result: String,
    retain_save_bytes: bool,
) -> Result<(String, Vec<u8>), (ImageFailure, String)> {
    // Most provider results are already trimmed. Keep their original allocation.
    result.truncate(result.trim_end().len());
    let leading = result.len() - result.trim_start().len();
    if leading != 0 {
        drop(result.drain(..leading));
    }
    if result.len() > MAX_PROMPT_IMAGE_SOURCE_BYTES.div_ceil(3) * 4 {
        return Err((
            ImageFailure::IMAGE_TOO_LARGE,
            ImageFailure::IMAGE_TOO_LARGE.message.to_string(),
        ));
    }
    let bytes = BASE64_STANDARD.decode(&result).map_err(|error| {
        (
            ImageFailure::INVALID_BASE64,
            format!("generated image contains invalid base64: {error}"),
        )
    })?;
    if bytes.len() > MAX_PROMPT_IMAGE_SOURCE_BYTES {
        return Err((
            ImageFailure::IMAGE_TOO_LARGE,
            ImageFailure::IMAGE_TOO_LARGE.message.to_string(),
        ));
    }
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err((
            ImageFailure::NOT_PNG,
            ImageFailure::NOT_PNG.message.to_string(),
        ));
    }
    let image = load_for_prompt_bytes(
        std::path::Path::new("generated.png"),
        bytes,
        PromptImageMode::Original,
    )
    .map_err(|error| {
        (
            ImageFailure::INVALID_PNG,
            format!("generated image is not a valid PNG: {error}"),
        )
    })?;
    let bytes = if retain_save_bytes { image.bytes.to_vec() } else { Vec::new() };
    Ok((result, bytes))
}
