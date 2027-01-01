//! Bounded conversion of values to display text.

mod error_text;
mod image;
mod json;

use codex_code_mode_protocol::OutputAttribution;

pub(super) use image::normalize_output_image;
pub(super) use image::resource_images;
pub(super) use image::parse_image_detail_value;
pub(super) use error_text::EVIDENCE_HEADER;
pub(super) use error_text::HELPER_MARKER;
pub(super) use error_text::RESULTS_HEADER;
pub(super) use error_text::decode_helper_graph;
pub(super) use error_text::error_value;
pub(super) use error_text::throw_type_error;
pub(super) use error_text::value_to_error_text;
pub(super) use json::JsonConversionError;
pub(super) use json::json_to_v8;
pub(super) use json::serialized_json_to_v8;
pub(super) use json::v8_value_to_json;
pub(super) use json::v8_value_to_json_with_limit;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const EXECUTION_TERMINATED_MESSAGE: &str = "JavaScript execution terminated";
pub(super) const UNKNOWN_EXCEPTION: &str = "unknown code mode exception";
const TEXT_FORMAT_ERROR: &str = "failed to format text";

// These bound Rust conversion copies, not V8 allocations or buffered output.
pub(super) const MAX_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;

pub(super) fn payload_limit_error(max_bytes: usize) -> String {
    format!("payload exceeds its limit of {max_bytes} bytes")
}

pub(super) fn bounded_string(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::String>,
    max_bytes: usize,
) -> Result<String, String> {
    if value.utf8_length(scope) > max_bytes {
        return Err(payload_limit_error(max_bytes));
    }
    Ok(copy_string(scope, value))
}

fn copy_string(scope: &mut v8::PinScope<'_, '_>, value: v8::Local<'_, v8::String>) -> String {
    value.to_rust_string_lossy(scope)
}

pub(super) fn serialize_output_text(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
    attribution: &mut OutputAttribution,
) -> Result<String, String> {
    let observation = super::display_metrics::Observation::start(scope, "text", MAX_PAYLOAD_BYTES);
    let result = serialize_output_text_inner(scope, value, attribution);
    if let Some(observation) = observation {
        observation.finish(scope, &result);
    }
    result
}

fn serialize_output_text_inner(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
    attribution: &mut OutputAttribution,
) -> Result<String, String> {
    if scope.is_execution_terminating() {
        return Err(EXECUTION_TERMINATED_MESSAGE.to_string());
    }
    if value.is_undefined()
        || value.is_null()
        || value.is_boolean()
        || value.is_number()
        || value.is_big_int()
        || value.is_string()
    {
        let value = value
            .to_string(scope)
            .ok_or_else(|| TEXT_FORMAT_ERROR.to_string())?;
        return bounded_string(scope, value, MAX_PAYLOAD_BYTES);
    }

    let tc = std::pin::pin!(v8::TryCatch::new(scope));
    let mut tc = tc.init();
    if let Some(text) = projected_text(&mut tc, value, attribution)? {
        return Ok(text);
    }
    if tc.is_execution_terminating() {
        return Err(EXECUTION_TERMINATED_MESSAGE.to_string());
    }
    if tc.has_caught() {
        return Err(tc
            .exception()
            .map(|exception| value_to_error_text(&mut tc, exception))
            .unwrap_or_else(|| UNKNOWN_EXCEPTION.to_string()));
    }
    let value = value
        .to_string(&tc)
        .ok_or_else(|| TEXT_FORMAT_ERROR.to_string())?;
    bounded_string(&mut tc, value, MAX_PAYLOAD_BYTES)
}

fn projected_text(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
    attribution: &mut OutputAttribution,
) -> Result<Option<String>, String> {
    let Some((rendered, mut metadata)) =
        super::output_projection::stringify_attributed(scope, value)?
    else {
        return Ok(None);
    };
    let text = bounded_string(scope, rendered, MAX_PAYLOAD_BYTES)?;
    // Check offsets in the actual Rust UTF-8 text, which can contain the
    // lossy substitution for lone JS surrogates. No label recognition.
    metadata.source_frames.retain(|frame| {
        frame.label_start < frame.body_start
            && frame.body_start <= frame.body_end
            && text.is_char_boundary(frame.label_start)
            && text.is_char_boundary(frame.body_start)
            && text.is_char_boundary(frame.body_end)
    });
    metadata.search_records.retain(|record| {
        record.start < record.end
            && text.is_char_boundary(record.start)
            && text.is_char_boundary(record.end)
    });
    *attribution = metadata;
    Ok(Some(text))
}
