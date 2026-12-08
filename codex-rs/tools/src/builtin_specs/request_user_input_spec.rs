use codex_protocol::config_types::ModeKind;
use codex_protocol::request_user_input::RequestUserInputArgs;
use codex_protocol::validation::nonblank_text_schema_pattern;
use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use serde_json::json;
use std::collections::BTreeMap;

pub const REQUEST_USER_INPUT_TOOL_NAME: &str = "request_user_input";

pub fn create_request_user_input_tool(description: String) -> ToolSpec {
    let option_props = BTreeMap::from([
        (
            "label".to_string(),
            JsonSchema::string(Some("User-facing label (1-5 words).".to_string())),
        ),
        (
            "description".to_string(),
            JsonSchema::string(Some(
                "One short sentence explaining impact/tradeoff if selected.".to_string(),
            )),
        ),
    ]);

    let mut options_schema = JsonSchema::array(JsonSchema::object(
            option_props,
            Some(vec!["label".to_string(), "description".to_string()]),
            Some(false.into()),
        ), Some(
            "Provide 2-4 meaningful, mutually exclusive choices; do not add filler options. Put the recommended option first and suffix its label with \"(Recommended)\". Do not include an \"Other\" option in this list; the client will add a free-form \"Other\" option automatically."
                .to_string(),
        ));
    options_schema.min_items = Some(2);
    options_schema.max_items = Some(4);

    let question_props = BTreeMap::from([
        (
            "id".to_string(),
            JsonSchema {
                pattern: Some(nonblank_text_schema_pattern()),
                ..JsonSchema::string(Some(
                    "Nonblank, stable identifier for mapping answers (prefer snake_case).".to_string(),
                ))
            },
        ),
        (
            "header".to_string(),
            JsonSchema {
                max_length: Some(12),
                ..JsonSchema::string(Some(
                    "Short header label shown in the UI (12 or fewer chars).".to_string(),
                ))
            },
        ),
        (
            "question".to_string(),
            JsonSchema::string(Some(
                "Single-sentence prompt shown to the user.".to_string(),
            )),
        ),
        ("options".to_string(), options_schema),
    ]);

    let mut questions_schema = JsonSchema::array(
        JsonSchema::object(
            question_props,
            Some(vec![
                "id".to_string(),
                "header".to_string(),
                "question".to_string(),
                "options".to_string(),
            ]),
            Some(false.into()),
        ),
        Some("Questions to show the user. Prefer one; question IDs must be unique.".to_string()),
    );
    questions_schema.min_items = Some(1);
    questions_schema.max_items = Some(3);

    let artifact = JsonSchema::object(
        BTreeMap::from([
            ("path".to_string(), JsonSchema::string(Some("Absolute artifact path.".to_string()))),
            ("sha256".to_string(), JsonSchema {
                pattern: Some("^[0-9A-Fa-f]{64}$".to_string()),
                ..JsonSchema::string(Some("Previously verified SHA-256.".to_string()))
            }),
        ]),
        Some(vec!["path".to_string(), "sha256".to_string()]),
        Some(false.into()),
    );
    let scope_reduction = JsonSchema::object(
        BTreeMap::from([
            ("expected_revision".into(), JsonSchema {
                pattern: Some("^[0-9a-f]{64}$".into()),
                ..JsonSchema::string(Some("Exact current update_plan revision.".into()))
            }),
            ("target_ids".into(), JsonSchema {
                min_items: Some(1),
                max_items: Some(32),
                ..JsonSchema::array(JsonSchema::string(None), Some(
                    "Exact active step or unresolved obligation IDs to retire. The host shows every affected original requirement and what will no longer be performed or verified.".into()
                ))
            }),
        ]),
        Some(vec!["expected_revision".into(), "target_ids".into()]),
        Some(false.into()),
    );
    let properties = BTreeMap::from([
        ("questions".to_string(), questions_schema),
        ("scope_reduction".into(), scope_reduction),
        (
            "artifact_handoff".to_string(),
            JsonSchema {
                min_items: Some(2),
                max_items: Some(2),
                ..JsonSchema::array(artifact, Some(
                    "When the entire request is to choose one of two already verified build artifacts, ask one question with exactly two distinct, nonblank option labels. Bind each option to its artifact in displayed order. A native click returns the selected artifact's path, digest and size after rechecking both files. The host adds a dismissal control that selects nothing and grants no consent. This neither runs nor publishes either file; leave it absent when further work is required.".to_string()
                ))
            },
        ),
    ]);

    // Keep the common declaration at the root and constrain only the artifact mode.
    let ordinary = JsonSchema::object(
        BTreeMap::from([("questions".into(), JsonSchema::default())]),
        None,
        Some(false.into()),
    );
    let handoff_option = JsonSchema::object(
        BTreeMap::from([(
            "label".into(),
            JsonSchema {
                pattern: Some(nonblank_text_schema_pattern()),
                ..JsonSchema::string(None)
            },
        )]),
        None,
        None,
    );
    let handoff_question = JsonSchema::object(
        BTreeMap::from([(
            "options".into(),
            JsonSchema {
                min_items: Some(2),
                max_items: Some(2),
                ..JsonSchema::array(handoff_option, None)
            },
        )]),
        None,
        None,
    );
    let handoff = JsonSchema::object(
        BTreeMap::from([
            (
                "questions".into(),
                JsonSchema {
                    min_items: Some(1),
                    max_items: Some(1),
                    ..JsonSchema::array(handoff_question, None)
                },
            ),
            ("artifact_handoff".into(), JsonSchema::default()),
        ]),
        Some(vec!["artifact_handoff".into()]),
        Some(false.into()),
    );

    let reduction = JsonSchema::object(
        BTreeMap::from([
            ("questions".into(), JsonSchema {
                min_items: Some(1),
                max_items: Some(1),
                ..JsonSchema::array(JsonSchema::default(), None)
            }),
            ("scope_reduction".into(), JsonSchema::default()),
        ]),
        Some(vec!["scope_reduction".into()]),
        Some(false.into()),
    );

    ToolSpec::Function(ResponsesApiTool {
        name: REQUEST_USER_INPUT_TOOL_NAME.to_string(),
        description,
        strict: false,
        defer_loading: None,
        parameters: JsonSchema {
            one_of: Some(vec![ordinary, handoff, reduction]),
            ..JsonSchema::object(
                properties,
                Some(vec!["questions".to_string()]),
                Some(false.into()),
            )
        },
        output_schema: Some(json!({
            "type": "object",
            "properties": {
                "answers": {
                    "type": "object",
                    "description": "Answers keyed by question id. Missing answers are not user approval.",
                    "additionalProperties": {
                        "type": "object",
                        "properties": {
                            "answers": { "type": "array", "items": { "type": "string" } }
                        },
                        "required": ["answers"],
                        "additionalProperties": false
                    }
                },
                "interrupted": {
                    "type": "boolean",
                    "description": "Whether the request was interrupted before normal completion."
                },
                "disposition": {
                    "type": "string",
                    "enum": ["answered", "timed_out", "skipped", "interrupted", "transport_error"],
                    "description": "How the request ended. Timed-out answers are automatic defaults, not user approval. Legacy clients may omit this field."
                },
                "artifact_handoff": {
                    "description": "A prebound artifact selection or dismissal receipt, or the reason no handoff was made.",
                    "oneOf": [
                        {
                            "type": "object",
                            "properties": {
                                "status": { "const": "selected" },
                                "path": { "type": "string", "minLength": 1 },
                                "sha256": { "type": "string", "pattern": "^[0-9A-Fa-f]{64}$" },
                                "size": { "type": "integer", "minimum": 0 }
                            },
                            "required": ["status", "path", "sha256", "size"],
                            "additionalProperties": false
                        },
                        {
                            "type": "object",
                            "properties": {
                                "status": { "enum": ["dismissed", "artifact_state_changed", "no_structured_selection"] }
                            },
                            "required": ["status"],
                            "additionalProperties": false
                        }
                    ]
                },
                "scope_input_provenance": {
                    "type": "object",
                    "description": "Host-authenticated input references for pinning, plus an exact structured scope reduction approval only when an enumerated affirmative native option was selected. Ordinary answers, later steering, and default, interrupted, or dismissed responses cannot authorize a reduction.",
                    "properties": {
                        "scope_change_refs": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "input_id": { "type": "string" },
                                    "sha256": { "type": "string" }
                                },
                                "required": ["input_id", "sha256"],
                                "additionalProperties": false
                            }
                        },
                        "scope_change_reviewed_revision": { "type": "string" },
                        "scope_reduction_approval": {
                            "type": "object",
                            "description": "Copy this exact reference for each approved superseded ID in update_plan. Only the shown revision and exact target set are authorized.",
                            "properties": {
                                "input_id": { "type": "string" },
                                "sha256": { "type": "string" }
                            },
                            "required": ["input_id", "sha256"],
                            "additionalProperties": false
                        }
                    },
                    "required": ["scope_change_refs", "scope_change_reviewed_revision"],
                    "additionalProperties": false
                }
            },
            "required": ["answers", "interrupted"],
            "additionalProperties": false
        }).into()),
    })
}

pub fn request_user_input_unavailable_message(
    mode: ModeKind,
    available_modes: &[ModeKind],
) -> Option<String> {
    if available_modes.contains(&mode) {
        None
    } else {
        let mode_name = mode.display_name();
        Some(format!(
            "request_user_input is unavailable in {mode_name} mode. If the question is optional, state a reasonable assumption and continue. If explicit input or approval is required, ask the user in a message and wait; tool unavailability is not approval."
        ))
    }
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
        question.is_other = true;
    }

    Ok(args)
}

pub fn request_user_input_tool_description(available_modes: &[ModeKind]) -> String {
    let allowed_modes = format_allowed_modes(available_modes);
    format!(
        "Request user input for one to three short questions. Decision questions stay pending until the user answers or cancels, even without a recorded plan; no recommendation is selected automatically for them. The dedicated artifact picker has separate dismissal and timeout behavior. Use this only for conflicting requirements or a decision that is the user's alone and that evidence cannot settle. To propose reducing authorized plan scope, use scope_reduction with one declared question and the exact revision and target IDs; the host renders the effects and approval options. Neither free-form text nor a timeout, dismissal, or refusal can authorize retirement. Without approval continue all original actionable work. The scope reduction choice does not change scope until the matching update_plan succeeds. If explicit consent is required for another decision and the tool is unavailable, ask in a message and wait. This tool is only available in {allowed_modes}."
    )
}

fn format_allowed_modes(available_modes: &[ModeKind]) -> String {
    let mode_names: Vec<&str> = available_modes
        .iter()
        .map(|mode| mode.display_name())
        .collect();

    match mode_names.as_slice() {
        [] => "no modes".to_string(),
        [mode] => format!("{mode} mode"),
        [first, second] => format!("{first} or {second} mode"),
        [..] => format!("modes: {}", mode_names.join(",")),
    }
}

