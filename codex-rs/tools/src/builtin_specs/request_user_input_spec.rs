//! Owns the user input tool contract and normalizes declared questions.

use codex_protocol::request_user_input::MAX_QUESTIONS;
use codex_protocol::request_user_input::MAX_QUESTION_HEADER_CHARS;
use codex_protocol::request_user_input::MAX_QUESTION_OPTIONS;
use codex_protocol::request_user_input::MIN_QUESTION_OPTIONS;
use codex_protocol::request_user_input::RequestUserInputArgs;
use codex_protocol::request_user_input::RequestUserInputDisposition;
use codex_protocol::nonblank_text::nonblank_text_schema_pattern;
use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use serde_json::json;
use std::collections::BTreeMap;

const OPTION_LABEL_DESCRIPTION: &str = "Nonblank user-facing label (1-5 words), unique within the question.";
const AMBIGUOUS_OPTION_LABEL: &str =
    "Give each option in a question a distinct, nonblank label. The answer contains the label, not its description.";
const OPTION_TRADEOFF_DESCRIPTION: &str =
    "One short sentence explaining impact/tradeoff if selected.";
const QUESTION_ID_DESCRIPTION: &str =
    "Nonblank, stable identifier for mapping answers (prefer snake_case).";
const QUESTION_TEXT_DESCRIPTION: &str = "Single-sentence prompt shown to the user.";
const QUESTIONS_DESCRIPTION: &str =
    "Questions to show the user. Prefer one; question IDs must be unique.";
const REQUEST_USER_INPUT_DESCRIPTION: &str = concat!(
    "Ask the user one to three short questions and wait for the answer. No option is chosen automatically. ",
    "Use it only for conflicting requirements or a decision that is the user's alone and that evidence cannot settle.",
);
pub const REQUEST_USER_INPUT_TOOL_NAME: &str = "request_user_input";

const QUESTION_HEADER: &str = "Short header label shown in the UI.";

const OPTION_GUIDANCE: &str = concat!(
    "Use meaningful, mutually exclusive choices; do not add filler options. ",
    "Put the recommended option first and suffix its label with \"(Recommended)\". ",
    "The client adds a free-form \"Other\" itself.",
);

fn question_parameters() -> JsonSchema {
    let option_props = BTreeMap::from([
        (
            "label".to_string(),
            JsonSchema::string(Some(OPTION_LABEL_DESCRIPTION.to_string())),
        ),
        (
            "description".to_string(),
            JsonSchema::string(Some(OPTION_TRADEOFF_DESCRIPTION.to_string())),
        ),
    ]);

    let mut options_schema = JsonSchema::array(
        JsonSchema::object(
            option_props,
            Some(vec!["label".to_string(), "description".to_string()]),
            Some(false.into()),
        ),
        Some(OPTION_GUIDANCE.into()),
    );
    options_schema.min_items = Some(MIN_QUESTION_OPTIONS as u64);
    options_schema.max_items = Some(MAX_QUESTION_OPTIONS as u64);

    let questions = JsonSchema {
        min_items: Some(1),
        max_items: Some(MAX_QUESTIONS as u64),
        ..JsonSchema::array(question_schema(options_schema), Some(QUESTIONS_DESCRIPTION.into()))
    };
    JsonSchema::object(
        BTreeMap::from([("questions".into(), questions)]),
        Some(vec!["questions".into()]),
        Some(false.into()),
    )
}

fn question_schema(options_schema: JsonSchema) -> JsonSchema {
    let question_props = BTreeMap::from([
        (
            "id".to_string(),
            JsonSchema {
                pattern: Some(nonblank_text_schema_pattern()),
                ..JsonSchema::string(Some(QUESTION_ID_DESCRIPTION.to_string()))
            },
        ),
        (
            "header".to_string(),
            JsonSchema {
                max_length: Some(MAX_QUESTION_HEADER_CHARS as u64),
                ..JsonSchema::string(Some(
                    QUESTION_HEADER.to_string(),
                ))
            },
        ),
        (
            "question".to_string(),
            JsonSchema::string(Some(QUESTION_TEXT_DESCRIPTION.to_string())),
        ),
        ("options".to_string(), options_schema),
    ]);

    JsonSchema::object(
        question_props,
        Some(vec!["id".into(), "header".into(), "question".into(), "options".into()]),
        Some(false.into()),
    )
}

pub fn create_request_user_input_tool() -> ToolSpec {
    let output_schema = json!({
        "type": "object",
        "properties": {
            "answers": {
                "type": "object",
                "additionalProperties": {
                    "type": "object",
                    "properties": {
                        "answers": { "type": "array", "items": { "type": "string" } }
                    },
                    "required": ["answers"],
                    "additionalProperties": false
                }
            },
            "interrupted": { "type": "boolean" },
            "disposition": {
                "type": "string",
                "enum": RequestUserInputDisposition::ALL
            }
        },
        "required": ["answers", "interrupted"],
        "additionalProperties": false
    });
    ToolSpec::Function(ResponsesApiTool {
        name: REQUEST_USER_INPUT_TOOL_NAME.to_string(),
        description: REQUEST_USER_INPUT_DESCRIPTION.to_string(),
        strict: false,
        defer_loading: None,
        parameters: question_parameters(),
        output_schema: Some(output_schema.into()),
    })
}

pub fn normalize_request_user_input_args(
    mut args: RequestUserInputArgs,
) -> Result<RequestUserInputArgs, String> {
    let missing_options = args
        .questions
        .iter()
        .any(|question| question.options.as_ref().is_none_or(Vec::is_empty));
    if missing_options {
        return Err("request_user_input requires non-empty options for every question".to_string());
    }

    for question in &mut args.questions {
        let mut labels = std::collections::HashSet::new();
        for option in question.options.iter().flatten() {
            let label = option.label.trim();
            if label.is_empty() || !labels.insert(label) {
                return Err(AMBIGUOUS_OPTION_LABEL.to_string());
            }
        }
        question.is_other = true;
    }

    Ok(args)
}
