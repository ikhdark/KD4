//! Owns which question arguments are accepted or repaired.

use codex_protocol::request_user_input::MIN_QUESTION_OPTIONS;
use codex_protocol::request_user_input::RequestUserInputArgs;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::builtin_specs::normalize_request_user_input_args;

use crate::FunctionCallError;
use crate::plan_store::SCOPE_REDUCTION_QUESTION_PREFIX;
use crate::tools::handlers::checksum_file::is_sha256_hex;
use crate::tools::handlers::deserialize_argument_value;
use crate::tools::handlers::parse_function_argument_value;
use super::artifact_handoff::ArtifactBindings;
use super::artifact_handoff::handoff_error;
use super::user_input_not_started;

const CLIENT_SUPPLIED_OPTION: &str = "Other";
const RESERVED_QUESTION_ID_DESCRIPTION: &str = "is a reserved prefix for host-generated question IDs";

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ScopeReductionBinding {
    pub(super) expected_revision: String,
    pub(super) target_ids: Vec<String>,
}

pub(super) fn scope_reduction_error(message: &str) -> FunctionCallError {
    user_input_not_started(
        ToolFailureCode::InvalidInput,
        format!("Scope reduction not authorized: {message}"),
        "scope_reduction_question_rejected",
    )
}

pub(super) enum InputRequest {
    Questions(RequestUserInputArgs),
    ArtifactHandoff(RequestUserInputArgs, ArtifactBindings),
    ScopeReduction {
        binding: ScopeReductionBinding,
        legacy_question_id: Option<String>,
    },
}

pub(super) fn parse_tool_args(arguments: &str) -> Result<InputRequest, FunctionCallError> {
    let mut value = parse_function_argument_value(arguments)?;
    if let Some(fields) = value.as_object_mut() {
        if let Some(binding) = fields.remove("scope_reduction") {
            if fields.contains_key("artifact_handoff") {
                return Err(scope_reduction_error("cannot be combined with artifact handoff"));
            }
            let binding = serde_json::from_value(binding).map_err(|_| {
                scope_reduction_error("expected an exact revision and target IDs")
            })?;
            // Older callers declared one complete question. Validate that contract
            // but retain only its answer key, never its text or choices.
            let legacy_question_id = if fields.is_empty() {
                None
            } else {
                let args = declared_questions(value)?;
                let [question] = args.questions.as_slice() else {
                    return Err(scope_reduction_error("omit questions or declare exactly one"));
                };
                Some(question.id.clone())
            };
            return Ok(InputRequest::ScopeReduction { binding, legacy_question_id });
        }
        if let Some(bindings) = fields.remove("artifact_handoff") {
            let artifacts: ArtifactBindings = serde_json::from_value(bindings)
                .map_err(|_| handoff_error("expected exactly two path and SHA-256 bindings"))?;
            if !artifacts.iter().all(|artifact| {
                std::path::Path::new(&artifact.path).is_absolute()
                    && is_sha256_hex(&artifact.sha256)
            }) {
                return Err(handoff_error("expected two absolute paths and 64-hex SHA-256 values"));
            }
            // Only this picker replaces descriptions with verified host data.
            // Fill omissions before strict decoding; malformed values still fail.
            if let Some(options) = value.pointer_mut("/questions/0/options")
                .and_then(serde_json::Value::as_array_mut)
            {
                for option in options.iter_mut().filter_map(serde_json::Value::as_object_mut) {
                    option.entry("description").or_insert_with(|| String::new().into());
                }
            }
            return Ok(InputRequest::ArtifactHandoff(declared_questions(value)?, artifacts));
        }
    }
    drop_client_supplied_option(&mut value);
    declared_questions(value).map(InputRequest::Questions)
}

fn declared_questions(value: serde_json::Value) -> Result<RequestUserInputArgs, FunctionCallError> {
    let args = normalize_request_user_input_args(parse_user_input_with_header_fallback(value)?)
        .map_err(|error| {
            user_input_not_started(ToolFailureCode::InvalidInput, error, "invalid_questions")
        })?;
    if args.questions.iter().any(|question| question.id.starts_with(SCOPE_REDUCTION_QUESTION_PREFIX)) {
        return Err(scope_reduction_error(&format!(
            "{SCOPE_REDUCTION_QUESTION_PREFIX} {RESERVED_QUESTION_ID_DESCRIPTION}"
        )));
    }
    Ok(args)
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
