//! Owns the fixed failure messages of image generation.

use codex_extension_api::FunctionCallError;
use serde_json::Value;

/// Only fixed, bounded diagnostics cross into persisted/client-visible events.
#[derive(Clone, Copy)]
pub(super) struct ImageFailure {
    code: &'static str,
    pub(super) message: &'static str,
    provider_completion_unknown: bool,
}

// Keep the persisted uncertainty flag and both client/model notices in sync.
macro_rules! uncertain_provider_failure {
    ($code:literal, $reason:literal) => {
        uncertain_provider_failure!($code, $reason, "No replacement request was submitted automatically.")
    };
    ($code:literal, $reason:literal, $recovery:literal) => {
        ImageFailure::new(
            $code,
            concat!($reason, "; provider completion is unknown if the request was dispatched. ", $recovery),
            true,
        )
    };
}

impl ImageFailure {
    pub(super) const fn new(
        code: &'static str,
        message: &'static str,
        provider_completion_unknown: bool,
    ) -> Self {
        Self {
            code,
            message,
            provider_completion_unknown,
        }
    }

    pub(super) const CANCELLED_BEFORE_REQUEST: Self = Self::new(
        "cancelled_before_provider",
        "Image generation cancelled before starting the provider request.",
        false,
    );
    pub(super) const START_TIMEOUT: Self = Self::new(
        "start_publication_timeout",
        "Image start publication timed out; no provider request was sent.",
        false,
    );
    pub(super) const WAIT_CANCELLED: Self = uncertain_provider_failure!(
        "provider_wait_cancelled",
        "Image generation stopped waiting locally"
    );
    pub(super) const PROVIDER_TIMEOUT: Self = uncertain_provider_failure!(
        "provider_timeout",
        "Image generation timed out after 15 minutes"
    );
    // Transport and body failures do not prove the provider stopped.
    pub(super) const PROVIDER_ERROR: Self = uncertain_provider_failure!(
        "provider_error",
        "The image provider operation failed locally",
        "Do not regenerate automatically."
    );
    pub(super) const NO_IMAGE_DATA: Self = Self::new(
        "empty_provider_result",
        "Image generation returned no image data.",
        false,
    );
    pub(super) const IMAGE_TOO_LARGE: Self = Self::new(
        "provider_image_too_large",
        "Generated image exceeds the image byte limit.",
        false,
    );
    pub(super) const INVALID_BASE64: Self = Self::new(
        "invalid_provider_base64",
        "Generated image contains invalid base64.",
        false,
    );
    pub(super) const NOT_PNG: Self = Self::new(
        "provider_image_not_png",
        "Generated image is not a PNG image.",
        false,
    );
    pub(super) const INVALID_PNG: Self = Self::new(
        "invalid_provider_png",
        "Generated image is not a valid PNG.",
        false,
    );
    pub(super) const VALIDATION_ERROR: Self = Self::new(
        "image_validation_error",
        "Local image validation could not finish.",
        false,
    );
    pub(super) const VALIDATION_TIMEOUT: Self = Self::new(
        "image_validation_timeout",
        "The provider returned an image, but local validation did not settle after 30 seconds.",
        false,
    );

    pub(super) fn model_error(self) -> FunctionCallError {
        FunctionCallError::RespondToModel(self.message.to_string())
    }

    pub(super) fn event_error(self) -> Value {
        serde_json::json!({
            "code": self.code,
            "message": self.message,
            "providerCompletionUnknown": self.provider_completion_unknown,
        })
    }
}
