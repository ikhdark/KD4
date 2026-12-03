//! Host-owned paths for generated image artifacts.

use codex_utils_absolute_path::AbsolutePathBuf;
use sha2::{Digest, Sha256};

const GENERATED_IMAGE_ARTIFACTS_DIR: &str = "generated_images";

/// Returns the host-owned default artifact path for a generated image.
pub fn image_generation_artifact_path(
    codex_home: &AbsolutePathBuf,
    session_id: &str,
    call_id: &str,
) -> AbsolutePathBuf {
    let component = |value: &str| {
        let reserved = matches!(value, "con" | "nul" | "aux" | "prn")
            || (value.as_bytes().len() == 4
                && (value.starts_with("com") || value.starts_with("lpt"))
                && value.as_bytes()[3].is_ascii_digit());
        if !value.is_empty() && value.len() <= 96 && !reserved
            && value.bytes().all(|byte| {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
            })
        {
            return value.to_owned();
        }
        // A disjoint namespace keeps safe IDs stable. Hash the original bytes,
        // not a sanitized spelling or a Windows case-folded path.
        format!("~{}", hex::encode(Sha256::digest(value.as_bytes())))
    };

    codex_home
        .join(GENERATED_IMAGE_ARTIFACTS_DIR)
        .join(component(session_id))
        .join(format!("{}.png", component(call_id)))
}
