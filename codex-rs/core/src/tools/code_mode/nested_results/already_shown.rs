//! Owns recognizing a nested result the model has already been shown.

use codex_code_mode::command_outcome::CommandOutcome;
use codex_tools::ToolName;
use serde_json::Value as JsonValue;
use sha2::Digest;
use sha2::Sha256;

use crate::FunctionCallError;
use super::preview::MAX_RETAINED_NESTED_RESULT_BYTES;
use super::preview::retained_nested_output;
use super::super::CodeModeNestedResultEvidence;

const MAX_RETAINED_FAILURE_IDENTITY_BYTES: usize = 16 * 1_024;

/// An intact recovery directory can replace the same command's inline preview.
pub(in crate::tools::code_mode) fn directory_covers_command(
    preview: &CodeModeNestedResultEvidence,
    entry: &JsonValue,
) -> bool {
    if !preview.failed || entry["failed"] != true
        || entry["call_id"].as_str() != Some(preview.call_id.as_str())
        || entry["tool_name"].as_str() != Some(preview.tool_name.as_str())
        || !codex_code_mode::is_command_name(&preview.tool_name)
    {
        return false;
    }
    let result = &entry["outcome"]["result"];
    if !CommandOutcome::from_receipt(result).closed()
        || result["output_drained"] != true || result["output_complete"] != true
        || !result["tool_failure"].is_null()
        || !result["output"].is_string() || !result["exit_code"].as_i64().is_some_and(|code| code != 0)
    {
        return false;
    }
    // Match the actual command renderer, not just the ends of a long
    // message. Overflow controls must stay independently visible.
    let (rendered, _, overflow) = retained_nested_output(
        /*native_command*/ true, result, String::new(),
    );
    overflow.is_none() && rendered == preview.output
}

/// Exact identities let bounded fallback diagnostics recognize already printed commands.
#[expect(
    clippy::expect_used,
    reason = "serializing a string to an in-memory JSON string has no fallible keys or custom serializer; preserve exact escaped fingerprints"
)]
pub(in crate::tools::code_mode) fn nested_output_fingerprints(
    native_command: bool,
    value: &JsonValue,
) -> Vec<(String, usize, [u8; 32])> {
    if !native_command
        || value["repair"]
            .as_str()
            .is_some_and(|repair| !repair.is_empty())
    {
        return Vec::new();
    }
    let Some(output) = value["output"].as_str().filter(|output| output.len() >= 32) else {
        return Vec::new();
    };
    let escaped = serde_json::to_string(output).expect("string serialization");
    [output, &escaped[1..escaped.len() - 1]]
        .into_iter()
        .map(|text| {
            (
                text.chars().take(32).collect(),
                text.len(),
                Sha256::digest(text.as_bytes()).into(),
            )
        })
        .collect()
}

/// Identical display bodies cannot identify two independent failures. Keep
/// both receipts rather than guessing which native call caused the exception.
pub(in crate::tools::code_mode) fn unique_reported_native_failure(results: &[CodeModeNestedResultEvidence], error: &str) -> Option<usize> {
    if let [first, second] = results
        && first.failed && second.failed && first.failure_identity.is_some()
        && first.failure_identity == second.failure_identity
    {
        return None;
    }
    let mut matches = results.iter().filter(|result|
        result.failed && result.failure_identity.is_some()
            && nested_failure_already_reported(result, error));
    let ordinal = matches.next()?.ordinal;
    matches.next().is_none().then_some(ordinal)
}

pub(in crate::tools::code_mode) fn script_error_body(error: &str) -> Option<&str> {
    error.strip_prefix(codex_code_mode::UNHANDLED_REJECTION).unwrap_or(error)
        .strip_prefix("Error: ")
}

/// Match the complete display identity, not a lossy bounded excerpt. Reuse
/// the classifier's decoded envelope and stream comparison without allocating
/// another diagnostic string. Canonical receipts never serialize this sidecar.
fn nested_failure_already_reported(result: &CodeModeNestedResultEvidence, error: &str) -> bool {
    let Some(identity) = result.failure_identity.as_ref() else {
        return error.contains(result.output.as_str());
    };
    let Some(body) = script_error_body(error) else {
        return false;
    };
    struct MatchPrefix<'a>(&'a [u8]);
    impl std::io::Write for MatchPrefix<'_> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if !self.0.starts_with(bytes) {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            self.0 = &self.0[bytes.len()..];
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut matcher = MatchPrefix(body.as_bytes());
    serde_json::to_writer(&mut matcher, identity).is_ok()
        && matcher.0.first().is_none_or(|byte| *byte == b'\n')
}

/// Whether the script already printed this retained result before the cell
/// ended. `text(result)` shows it JSON-escaped and `text(result.output)`
/// verbatim. Require the entire bounded payload, not matching ends: siblings
/// can share wrappers while carrying different diagnostics in the middle.
pub(in crate::tools::code_mode) fn nested_result_already_emitted(result: &CodeModeNestedResultEvidence, emitted: &str) -> bool {
    if result
        .output_fingerprints
        .iter()
        .any(|(prefix, bytes, digest)| {
            // Repetition must not turn fallback deduplication into quadratic work.
            // Uncertain matches keep their diagnostic rather than dropping evidence.
            emitted.match_indices(prefix).take(32).any(|(start, _)| {
                emitted
                    .as_bytes()
                    .get(start..start.saturating_add(*bytes))
                    .is_some_and(|candidate| <[u8; 32]>::from(Sha256::digest(candidate)) == *digest)
            })
        })
    {
        return true;
    }
    // A short result costs little to repeat and is weak evidence of printing.
    const MIN_PAYLOAD_BYTES: usize = 32;
    let matches_output = |output: &str| {
        let payload = match output
            .strip_prefix(super::preview::EXIT_CODE_LINE)
            .and_then(|rest| rest.split_once('\n'))
        {
            Some((_, output)) => output,
            None => output,
        };
        if payload.len() < MIN_PAYLOAD_BYTES {
            return false;
        }
        emitted.contains(payload)
            || serde_json::to_string(payload)
                .is_ok_and(|escaped| emitted.contains(&escaped[1..escaped.len() - 1]))
    };
    matches_output(&result.output)
        || serde_json::from_str(&result.output)
            .ok()
            .and_then(|raw| {
                codex_code_mode::model_visible_tool_result(
                    &ToolName::plain(&result.tool_name),
                    &raw,
                )
            })
            .is_some_and(|projected| matches_output(&projected.to_string()))
}

/// Preserve the display identity of a large typed error without reading
/// settlement or recovery data back from its formatted message.
pub(in crate::tools::code_mode) fn nested_failure_delivery_identity(error: &FunctionCallError, rendered_bytes: usize) -> Option<JsonValue> {
    if rendered_bytes <= MAX_RETAINED_NESTED_RESULT_BYTES
        || rendered_bytes > MAX_RETAINED_FAILURE_IDENTITY_BYTES
    {
        return None;
    }
    let mut object = serde_json::Map::new();
    object.insert("tool_failure".to_string(), serde_json::to_value(error.failure()).ok()?);
    codex_code_mode::omit_first_failure_history(&mut object);
    Some(JsonValue::Object(object))
}

// A packet drains on yield, but the admitted count spans the entire cell.
// A missing sibling (or just its bounded excerpt) cannot prove uniqueness.
pub(in crate::tools::code_mode) fn reported_failure_ordinal(packet: &mut crate::tools::code_mode::CodeModePacketReceipt, error: &str) -> Option<usize> {
    if !packet.owner_observed
        || packet.omitted_nested_result_count != 0
        || !packet.unsettled_nested_calls.is_empty()
        || packet.nested_results.len() != packet.nested_calls_admitted
    {
        return None;
    }
    for result in &mut packet.nested_results {
        if !result.failed || result.failure_identity.is_some() {
            continue;
        }
        if result.output_truncated {
            return None;
        }
        // Small failures carry the whole envelope instead of a sidecar.
        // Compare both sizes under the same bridge projection, not substring
        // matches against the script error or a stack frame.
        let Ok(JsonValue::Object(mut envelope)) = serde_json::from_str(&result.output) else {
            return None;
        };
        if envelope.len() != 1 || !envelope.get("tool_failure").is_some_and(JsonValue::is_object) {
            return None;
        }
        codex_code_mode::omit_first_failure_history(&mut envelope);
        result.failure_identity = Some(JsonValue::Object(envelope));
    }
    crate::tools::code_mode::nested_results::unique_reported_native_failure(&packet.nested_results, error)
}
