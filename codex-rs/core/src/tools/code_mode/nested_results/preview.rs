//! Owns the bounded preview of a nested result.

use codex_code_mode::command_outcome::CommandOutcome;
use serde_json::Value as JsonValue;

use super::super::BoundedJsonWriter;

pub(super) const EXIT_CODE_LINE: &str = "exit_code: ";

const SERIALIZATION_FAILURE: &str = "<nested result could not be serialized>";

pub(in crate::tools::code_mode) fn bounded_serialized_json(value: &JsonValue) -> (String, bool, usize) {
    let mut writer = BoundedJsonWriter::new(MAX_RETAINED_NESTED_RESULT_BYTES);
    if serde_json::to_writer(&mut writer, value).is_err() {
        return (SERIALIZATION_FAILURE.to_string(), false, 0);
    }
    writer.finish()
}

/// Retain a *failed* nested result within the same byte budget, keeping both
/// ends of the message instead of only its head.
///
/// The harness composes a rejection as cause-then-remedy: "Validation busy:
/// holder command ... Resume the existing operation rather than relaunching",
/// "unable to read ...\nPossible existing paths (not verified replacements):
/// ...", "Reason: PowerShell reported invalid script syntax ... Use: Correct
/// the script syntax". A head-only bound keeps the cause and drops the remedy,
/// so the model is told what went wrong with no stated way forward.
///
/// Saved sessions show this is the common case, not an edge case: of 96
/// recorded failed nested entries, 70 were truncated with no remedy text left
/// and `recovery_available: false`.
///
/// The budget is unchanged. Successful results keep the existing head-only
/// behaviour: their tail is ordinary payload, not guidance.
pub(in crate::tools::code_mode) fn bounded_failed_nested_json(value: &JsonValue) -> (String, bool, usize) {
    let budget = failure_excerpt_budget(MAX_RETAINED_NESTED_RESULT_BYTES);
    let mut writer = BoundedJsonWriter::new(MAX_RETAINED_NESTED_RESULT_BYTES);
    writer.tail_limit = budget.1;
    if serde_json::to_writer(&mut writer, value).is_err() {
        return (SERIALIZATION_FAILURE.to_string(), false, 0);
    }
    if writer.total_bytes <= writer.limit {
        return writer.finish();
    }
    let mut tail = std::mem::take(&mut writer.tail);
    // The tail may start in the middle of a UTF-8 byte sequence. The
    // serializer's complete stream is UTF-8, so only that prefix can be invalid.
    let bytes = tail.make_contiguous();
    let start = bytes.iter().take_while(|byte| (**byte & 0b1100_0000) == 0b1000_0000).count();
    let tail = std::str::from_utf8(&bytes[start..]).unwrap_or_default();
    let (head, _, total) = writer.finish();
    let head_end = head.floor_char_boundary(budget.0);
    (format!("{}{ELISION}{tail}", &head[..head_end]), true, total)
}

pub(in crate::tools::code_mode) fn bounded_failed_nested_text(full: &str) -> (String, bool, usize) {
    if full.len() <= MAX_RETAINED_NESTED_RESULT_BYTES {
        return (full.to_string(), false, full.len());
    }
    // Spend the budget on a head and a tail with an explicit elision between
    // them. The result is deliberately not valid JSON: it is a diagnostic
    // projection, and the recovery directory remains the structured route.
    let (head_budget, tail_budget) = failure_excerpt_budget(MAX_RETAINED_NESTED_RESULT_BYTES);
    let head_end = full.floor_char_boundary(head_budget);
    let tail_start = full.ceil_char_boundary(full.len().saturating_sub(tail_budget));
    if tail_start <= head_end {
        return (
            full[..full.floor_char_boundary(MAX_RETAINED_NESTED_RESULT_BYTES)].to_string(),
            true,
            full.len(),
        );
    }
    (
        format!("{}{ELISION}{}", &full[..head_end], &full[tail_start..]),
        true,
        full.len(),
    )
}

fn failure_excerpt_budget(limit: usize) -> (usize, usize) {
    let budget = limit.saturating_sub(ELISION.len());
    (budget / 2, budget - budget / 2)
}

/// Marks where the middle of a bounded failure message was removed.
const ELISION: &str = "… [middle omitted; see nested_result_recovery_directory] …";

pub(super) const MAX_RETAINED_NESTED_RESULT_BYTES: usize = 1_024;

/// The output of a failed command that only an artifact still holds. A nonzero
/// exit ends the script before it can print, so this text is the only view of
/// an output that the next step usually needs, such as a search that ran after
/// others and found nothing.
const MAX_FAILED_COMMAND_OUTPUT_BYTES: usize = 12 * 1_024;

/// Retained evidence of a completed nested call: a command's exit code and
/// output, otherwise the bounded result JSON. Also says whether that evidence
/// is cut; `json_truncated` says so for `retained_json`.
pub(in crate::tools::code_mode) fn retained_nested_output(
    native_command: bool,
    result_value: &JsonValue,
    (retained_json, json_truncated): (String, bool),
    inline_recovery: bool,
) -> (String, bool, Option<JsonValue>) {
    let failure = &result_value["tool_failure"];
    let failure_reference = failure.pointer("/details/output_reference")
        .filter(|reference| reference.is_object());
    let command_text = native_command
        .then(|| result_value["output"].as_str())
        .flatten();
    if failure_reference.is_none() && command_text.is_none() {
        return (retained_json, json_truncated, None);
    }

    let mut controls = serde_json::Map::new();
    if let Some(reference) = failure_reference {
        // Keep output custody and both recovery routes independently
        // parseable; a passive receipt lookup is not a live operation.
        controls.insert("output_reference".into(), reference.clone());
        controls.insert("live_operations".into(), failure["live_operations"].clone());
        if let Some(poll) = failure.pointer("/details/passive_poll") {
            controls.insert("passive_poll".into(), poll.clone());
        }
    } else {
        for key in ["exit_code", "execution_state", "process_exited", "session_id",
                    "session_capabilities", "output_reference"] {
            if let Some(value) = result_value.get(key) {
                controls.insert(key.into(), value.clone());
            }
        }
        if failure.is_object() {
            let mut compact = serde_json::Map::new();
            for key in ["code", "execution_state", "dispatch_state", "effects", "retry_safe",
                        "live_operations"] {
                if let Some(value) = failure.get(key) {
                    compact.insert(key.into(), value.clone());
                }
            }
            controls.insert("tool_failure".into(), JsonValue::Object(compact));
        }
    }
    let controls = JsonValue::Object(controls);
    let (compact_controls, overflow, _) = bounded_serialized_json(&controls);
    let rendered = match (command_text, failure_reference) {
        (Some(text), None) => {
            let mut rendered = format!("{EXIT_CODE_LINE}{}\n", result_value["exit_code"]);
            if let Some(error) = result_value["error"].as_str()
                .or_else(|| failure["message"].as_str())
            {
                rendered.push_str(error);
                rendered.push('\n');
            }
            rendered.push_str(text);
            if let Some(repair) = result_value["repair"].as_str() {
                rendered.push('\n');
                rendered.push_str(repair);
            } else if let Some(action) = failure["safe_next_actions"].as_array()
                .and_then(|actions| actions.last())
                .and_then(JsonValue::as_str)
            {
                rendered.push('\n');
                rendered.push_str(action);
            }
            rendered
        }
        _ => retained_json,
    };
    if overflow || compact_controls.len() == MAX_RETAINED_NESTED_RESULT_BYTES {
        // Do not cut a tool-issued handle in half. Route unusual large controls
        // through the settlement's own structured field and exact packet custody,
        // not the nominally bounded diagnostic preview.
        return (bounded_nested_preview(&rendered, MAX_RETAINED_NESTED_RESULT_BYTES), true, Some(controls));
    }
    let outcome = CommandOutcome::from_receipt(result_value);
    // This text stands for the whole output, so a cut JSON copy does not count.
    let (budget, cut_elsewhere) = if !inline_recovery && command_text.is_some() && failure_reference.is_none()
        && outcome.closed() && outcome.success() == Some(false)
    {
        (MAX_FAILED_COMMAND_OUTPUT_BYTES, false)
    } else {
        (MAX_RETAINED_NESTED_RESULT_BYTES.saturating_sub(compact_controls.len() + 1), json_truncated)
    };
    let body = bounded_nested_preview(&rendered, budget);
    let truncated = cut_elsewhere || body.len() < rendered.len();
    (format!("{compact_controls}\n{body}"), truncated, None)
}

fn bounded_nested_preview(text: &str, budget: usize) -> String {
    if text.len() <= budget {
        return text.to_owned();
    }
    if budget < ELISION.len() {
        return text[..text.floor_char_boundary(budget)].to_owned();
    }
    let (head_budget, tail_budget) = failure_excerpt_budget(budget);
    let head = text.floor_char_boundary(head_budget);
    let tail = text.ceil_char_boundary(text.len() - tail_budget);
    format!("{}{ELISION}{}", &text[..head], &text[tail..])
}
