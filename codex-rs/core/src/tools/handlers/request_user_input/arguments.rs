//! Owns which question arguments are accepted or repaired.

use codex_protocol::request_user_input::MIN_QUESTION_OPTIONS;
use codex_protocol::request_user_input::RequestUserInputArgs;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::builtin_specs::normalize_request_user_input_args;

use crate::FunctionCallError;
use crate::tools::handlers::deserialize_argument_value;
use crate::tools::handlers::parse_function_argument_value;
use super::user_input_not_started;

const CLIENT_SUPPLIED_OPTION: &str = "Other";

pub(super) fn parse_tool_args(arguments: &str) -> Result<RequestUserInputArgs, FunctionCallError> {
    let mut value = parse_function_argument_value(arguments)?;
    drop_client_supplied_option(&mut value);
    normalize_request_user_input_args(parse_user_input_with_header_fallback(value)?)
        .map_err(|error| {
            user_input_not_started(ToolFailureCode::InvalidInput, error, "invalid_questions")
        })
}

/// The client adds its own free-form "Other". One the model wrote as well would show twice,
/// so it goes as long as a real choice remains between the others.
fn drop_client_supplied_option(value: &mut serde_json::Value) {
    let questions = value
        .get_mut("questions")
        .and_then(serde_json::Value::as_array_mut);
    for question in questions.into_iter().flatten() {
        let Some(options) = question
            .get_mut("options")
            .and_then(serde_json::Value::as_array_mut)
        else {
            continue;
        };
        let duplicates = |option: &serde_json::Value| {
            option
                .get("label")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|label| label.trim().eq_ignore_ascii_case(CLIENT_SUPPLIED_OPTION))
        };
        let remaining = options.iter().filter(|option| !duplicates(option)).count();
        if remaining >= MIN_QUESTION_OPTIONS {
            options.retain(|option| !duplicates(option));
        }
    }
}

/// A display label must not buy a model round to regenerate the whole question.
/// Keep the public protocol strict; repair only this tool's presentation field,
/// preserving its complete text in the question before validating again.
fn parse_user_input_with_header_fallback(
    mut value: serde_json::Value,
) -> Result<RequestUserInputArgs, FunctionCallError> {
    let original_error = match deserialize_argument_value(&value) {
        Ok(args) => return Ok(args),
        Err(error) => error,
    };
    let Some(questions) = value
        .get_mut("questions")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return Err(original_error);
    };
    let mut repaired = false;
    for question in questions {
        let (Some(header), Some(prompt)) = (
            question.get("header").and_then(serde_json::Value::as_str),
            question.get("question").and_then(serde_json::Value::as_str),
        ) else {
            continue;
        };
        if !codex_protocol::request_user_input::question_header_too_long(header) {
            continue;
        }
        let prefix_len = codex_protocol::request_user_input::MAX_QUESTION_HEADER_CHARS - 1;
        let short = format!("{}…", header.chars().take(prefix_len).collect::<String>());
        let full_prompt = format!("{header}\n\n{prompt}");
        question["header"] = short.into();
        question["question"] = full_prompt.into();
        repaired = true;
    }
    if !repaired {
        return Err(original_error);
    }
    // Never relax IDs, choice counts, unknown fields, or approval semantics.
    deserialize_argument_value(&value)
}
