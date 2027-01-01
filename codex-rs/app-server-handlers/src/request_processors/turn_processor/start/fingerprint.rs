//! Owns what makes two turn/start requests the same request.

use codex_protocol::protocol::AdditionalContextEntry as CoreAdditionalContextEntry;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::TurnStartParams;
use crate::request_processors::internal_error;
use indexmap::IndexMap;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

struct Sha256Writer(Sha256);

impl std::io::Write for Sha256Writer {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        Digest::update(&mut self.0, buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The request as sent, without the per-send clientUserMessageId.
fn canonical_turn_request(params: &TurnStartParams) -> Value {
    let mut request = serde_json::to_value(params).unwrap_or(Value::Null);
    if let Value::Object(request) = &mut request {
        request.remove("clientUserMessageId");
    }
    request.sort_all_objects();
    request
}

fn sha256_json(value: &Value) -> Option<String> {
    let mut writer = Sha256Writer(Sha256::new());
    serde_json::to_writer(&mut writer, value).ok()?;
    Some(hex::encode(writer.0.finalize()))
}

/// What one turn/start asked for on its thread: the request and its mapped
/// additional context, without thread settings, so a re-send still matches
/// after the first start has changed those settings.
pub(super) fn request_identity(
    params: &TurnStartParams,
    additional_context: &IndexMap<String, CoreAdditionalContextEntry>,
) -> Option<String> {
    let request = sha256_json(&canonical_turn_request(params))?;
    let context = serde_json::to_value(additional_context).ok()?;
    Some(format!("{request}.{}", sha256_json(&context)?))
}

pub(super) fn submission_fingerprint(
    params: &TurnStartParams,
    additional_context: &IndexMap<String, CoreAdditionalContextEntry>,
) -> Result<String, JSONRPCErrorError> {
    let mut value = serde_json::to_value((params, additional_context))
        .map_err(|error| internal_error(format!("failed to fingerprint input: {error}")))?;
    value.sort_all_objects();
    let mut writer = Sha256Writer(Sha256::new());
    serde_json::to_writer(&mut writer, &value).map_err(|error| internal_error(error.to_string()))?;
    Ok(hex::encode(writer.0.finalize()))
}
