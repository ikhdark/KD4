//! Owns which client images reach the model.

use std::io::Read;

use base64::engine::general_purpose::STANDARD;
use base64::read::DecoderReader;
use codex_model_client::image_preparation::ONLY_INLINE_BASE64_IMAGES;
use codex_protocol::dynamic_tools::DynamicToolCallOutputContentItem;
use codex_protocol::dynamic_tools::DynamicToolResponse;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::image_url_error;
use codex_utils_image::MAX_PROMPT_IMAGE_SOURCE_BYTES;
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::context_manager::estimate_image_bytes;
use crate::tools::code_mode::VISIBLE_OUTPUT_TRUNCATED_KEY;
use crate::tools::context::FunctionToolOutput;

const DYNAMIC_RESPONSE_PROCESSING_FAILED: &str =
    "The client reported its execution outcome, but response processing failed; do not rerun the operation to recover its output.";

fn dynamic_images_omitted(omitted: impl std::fmt::Display) -> String {
    format!("Omitted {omitted} dynamic image item(s) from model delivery due to the output budget; do not rerun the operation just to recover its output.")
}

fn unsupported_dynamic_images_omitted(
    omitted: impl std::fmt::Display,
    reason: impl std::fmt::Display,
) -> String {
    format!(
        "Partial dynamic tool output: omitted {omitted} unsupported image item(s). {reason}. The success flag describes the client's reported execution outcome; output delivery is incomplete."
    )
}

fn dynamic_images_deferred(count: impl std::fmt::Display) -> String {
    format!(
        "Deferred validation of {count} dynamic image item(s) due to the processing budget or cancellation. These images are not in the delivered response. Do not rerun the operation to recover its output."
    )
}

// Avoid occupying async workers or creating one blocking decoder per call.
// Queued calls own their response; cancellation can skip further costly work.
static DYNAMIC_IMAGE_VALIDATORS: Semaphore = Semaphore::const_new(2);

pub(super) fn project_dynamic_images(
    body: Vec<FunctionCallOutputContentItem>,
    success: bool,
    image_tokens: usize,
) -> FunctionToolOutput {
    // Typed images bypass the shared text limit. Charge the same resized-image
    // estimate as prompt admission, and bound aggregate source bytes separately.
    // Keep room for one supported image even when the text allowance is tighter.
    let per_image_tokens =
        (estimate_image_bytes("", None).max(1) as usize).div_ceil(4);
    let max_images = (image_tokens / per_image_tokens).max(1);
    let max_image_bytes = dynamic_image_url_budget();
    let mut remaining_images = max_images;
    let mut remaining_bytes = max_image_bytes;
    let mut keep = |item: &FunctionCallOutputContentItem| {
        if let FunctionCallOutputContentItem::InputImage { image_url, .. } = item {
            if remaining_images == 0 || image_url.len() > remaining_bytes {
                return false;
            }
            remaining_images -= 1;
            remaining_bytes -= image_url.len();
        }
        true
    };
    let Some(first_omitted) = body.iter().position(|item| !keep(item)) else {
        return FunctionToolOutput::from_content(body, Some(success));
    };
    let mut visible = body[..first_omitted].to_vec();
    visible.extend(body[first_omitted + 1..].iter().filter(|item| keep(item)).cloned());
    let omitted = body.len() - visible.len();
    visible.insert(0, FunctionCallOutputContentItem::InputText {
        text: dynamic_images_omitted(omitted),
    });

    let mut output = FunctionToolOutput::from_content(visible, Some(success)).with_canonical_body(body);
    // Request the existing canonical artifact path even when the reduced result
    // now fits. A locator is published only by the shared retention owner.
    output.essential_inline.insert(VISIBLE_OUTPUT_TRUNCATED_KEY.to_string(), Value::Bool(true));
    output.essential_inline.insert("dynamic_images_omitted".to_string(), Value::from(omitted));
    output
}

pub(super) type DeferredDynamicImages = Vec<(usize, DynamicToolCallOutputContentItem)>;

fn dynamic_image_url_budget() -> usize {
    base64::encoded_len(MAX_PROMPT_IMAGE_SOURCE_BYTES, true)
        .unwrap_or(usize::MAX)
        .saturating_add(4096)
}

enum DynamicImageValidation {
    Valid,
    Invalid(&'static str),
    Deferred,
}

fn validate_dynamic_image_url(
    image_url: &str,
    cancellation: &CancellationToken,
) -> DynamicImageValidation {
    use DynamicImageValidation::{Deferred, Invalid, Valid};
    if let Some(error) = image_url_error(image_url) {
        return Invalid(error);
    }

    // Match the model loader without allocating the decoded payload or
    // decoding its pixels. A fixed work slice bounds cancellation latency.
    let Some((metadata, encoded)) = image_url["data:".len()..].split_once(',') else {
        return Invalid("inline image data URL is missing its comma separator");
    };
    if !metadata.split(';').any(|part| part.eq_ignore_ascii_case("base64")) {
        return Invalid(ONLY_INLINE_BASE64_IMAGES);
    }
    if encoded.is_empty() {
        return Invalid("inline image data URL has an empty payload");
    }
    const TOO_LARGE: &str = "inline image data URL exceeds the supported size limit";
    let encoded_limit = base64::encoded_len(MAX_PROMPT_IMAGE_SOURCE_BYTES, true)
        .unwrap_or(usize::MAX);
    if encoded.len() > encoded_limit {
        return Invalid(TOO_LARGE);
    }
    let mut decoder = DecoderReader::new(encoded.as_bytes(), &STANDARD);
    let mut buffer = [0_u8; 16 * 1024];
    let mut decoded = 0;
    loop {
        if cancellation.is_cancelled() {
            return Deferred;
        }
        match decoder.read(&mut buffer) {
            Ok(0) => return Valid,
            Ok(count) => {
                decoded += count;
                if decoded > MAX_PROMPT_IMAGE_SOURCE_BYTES {
                    return Invalid(TOO_LARGE);
                }
            }
            Err(_) => return Invalid("inline image data URL contains invalid base64"),
        }
    }
}

fn screen_dynamic_images(
    mut response: DynamicToolResponse,
    cancellation: &CancellationToken,
    validation_admitted: bool,
) -> (DynamicToolResponse, DeferredDynamicImages) {
    let mut remaining = if validation_admitted { dynamic_image_url_budget() } else { 0 };
    let mut omitted = 0;
    let mut last_reason = None;
    let mut deferred = Vec::new();
    let mut output = Vec::with_capacity(response.content_items.len());
    for item in response.content_items {
        let DynamicToolCallOutputContentItem::InputImage { image_url } = &item else {
            output.push(item);
            continue;
        };
        let validation = if cancellation.is_cancelled() || image_url.len() > remaining {
            DynamicImageValidation::Deferred
        } else {
            // Charge work for invalid inputs too, not just images we display.
            remaining -= image_url.len();
            validate_dynamic_image_url(image_url, cancellation)
        };
        match validation {
            DynamicImageValidation::Valid => output.push(item),
            DynamicImageValidation::Invalid(reason) => {
                omitted += 1;
                last_reason = Some(reason);
            }
            DynamicImageValidation::Deferred => deferred.push((output.len(), item)),
        }
    }
    if let Some(reason) = last_reason {
        output.push(DynamicToolCallOutputContentItem::InputText {
            text: unsupported_dynamic_images_omitted(omitted, reason),
        });
    }
    if !deferred.is_empty() {
        output.push(DynamicToolCallOutputContentItem::InputText {
            text: dynamic_images_deferred(deferred.len()),
        });
    }
    response.content_items = output;
    (response, deferred)
}

pub(super) async fn validate_dynamic_response(
    response: DynamicToolResponse,
    cancellation: &CancellationToken,
) -> (DynamicToolResponse, DeferredDynamicImages) {
    if !response.content_items.iter().any(|item| {
        matches!(item, DynamicToolCallOutputContentItem::InputImage { .. })
    }) {
        return (response, Vec::new());
    }
    let permit = tokio::select! {
        biased;
        () = cancellation.cancelled() => None,
        permit = DYNAMIC_IMAGE_VALIDATORS.acquire() => permit.ok(),
    };
    let Some(permit) = permit else {
        return screen_dynamic_images(response, cancellation, false);
    };
    let success = response.success;
    let cancellation = cancellation.clone();
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        screen_dynamic_images(response, &cancellation, true)
    })
    .await
    {
        Ok(screened) => screened,
        Err(error) => {
            tracing::warn!(target: super::LOG_TARGET, %error, "dynamic tool response image validation failed");
            let response = DynamicToolResponse {
                success,
                content_items: vec![DynamicToolCallOutputContentItem::InputText {
                    text: DYNAMIC_RESPONSE_PROCESSING_FAILED.to_string(),
                }],
            };
            (response, Vec::new())
        }
    }
}
