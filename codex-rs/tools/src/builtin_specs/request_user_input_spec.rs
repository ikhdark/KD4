//! Owns the user input tool contract and normalizes declared questions.

use codex_protocol::request_user_input::MAX_QUESTIONS;
use codex_protocol::request_user_input::MAX_QUESTION_HEADER_CHARS;
use codex_protocol::request_user_input::MAX_QUESTION_OPTIONS;
use codex_protocol::request_user_input::MIN_QUESTION_OPTIONS;
use codex_protocol::request_user_input::RequestUserInputArgs;
use codex_protocol::request_user_input::RequestUserInputDisposition;
use codex_protocol::validation::nonblank_text_schema_pattern;
use crate::JsonSchema;
use crate::ResponsesApiTool;
use crate::ToolSpec;
use serde_json::json;
use std::collections::BTreeMap;

const OPTION_LABEL_DESCRIPTION: &str = "User-facing label (1-5 words).";
const OPTION_TRADEOFF_DESCRIPTION: &str =
    "One short sentence explaining impact/tradeoff if selected.";
const QUESTION_ID_DESCRIPTION: &str =
    "Nonblank, stable identifier for mapping answers (prefer snake_case). Do not start with the host-reserved kd4_scope_reduction_ prefix.";
const QUESTION_TEXT_DESCRIPTION: &str = "Single-sentence prompt shown to the user.";
const QUESTIONS_DESCRIPTION: &str =
    "Questions to show the user. Prefer one; question IDs must be unique.";
const SCOPE_REDUCTION_REVISION_DESCRIPTION: &str = "Exact current update_plan revision.";
const SCOPE_REDUCTION_TARGETS_DESCRIPTION: &str =
    "Exact active step or unresolved obligation IDs to retire. The host shows every affected original requirement and what will no longer be performed or verified.";
const ARTIFACT_PATH_DESCRIPTION: &str = "Absolute artifact path.";
const ARTIFACT_SHA256_DESCRIPTION: &str = "Previously verified SHA-256.";
const ARTIFACT_HANDOFF_DESCRIPTION: &str = concat!(
    "Direct interactive root calls only. ",
    "When the entire request is to choose one of two already verified build artifacts, ask one question with exactly two distinct, nonblank option labels. ",
    "Bind each label to its artifact in displayed order; the host supplies descriptions. ",
    "A native click returns the selected artifact's path, digest and size after rechecking both files. ",
    "The host adds a dismissal control that selects nothing and grants no consent. ",
    "This neither runs nor publishes either file; leave it absent when further work is required.",
);
const SCOPE_REDUCTION_APPROVAL_DESCRIPTION: &str =
    "Pass this exact reference once as update_plan.scope_reduction_approval with the shown revision and complete approved superseded ID set.";
const REQUEST_USER_INPUT_DESCRIPTION: &str = concat!(
    "Request user input for one to three short questions. ",
    "Decision questions stay pending until the user answers or cancels, even without a recorded plan; no recommendation is selected automatically for them. ",
    "Use this only for conflicting requirements or a decision that is the user's alone and that evidence cannot settle. ",
    "If explicit consent is required for another decision and the tool is unavailable, ask in a message and wait.",
);
const ROOT_INPUT_DESCRIPTION: &str = concat!(
    "Only the interactive root may call directly for artifact handoff or scope reduction. ",
    "The dedicated artifact picker has separate dismissal and timeout behavior. ",
    "To propose reducing authorized plan scope, send only scope_reduction with the exact revision and target IDs; the host renders the question, effects and approval options. ",
    "Neither free-form text nor a timeout, dismissal, or refusal can authorize retirement. ",
    "Without approval continue all original actionable work. ",
    "The scope reduction choice does not change scope until the matching update_plan succeeds.",
);
const ANSWERS_DESCRIPTION: &str =
    "Answers keyed by question id. Missing answers are not user approval.";
const INTERRUPTED_DESCRIPTION: &str =
    "Whether the request was interrupted before normal completion.";
const DISPOSITION_DESCRIPTION: &str =
    "How the request ended. Timed-out answers are automatic defaults, not user approval. Legacy clients may omit this field.";
const ARTIFACT_HANDOFF_RESULT_DESCRIPTION: &str = concat!(
    "Only artifact_handoff.status=selected authorizes returning that path, digest and size as the selected artifact. ",
    "dismissed, no_structured_selection and artifact_state_changed mean no artifact was selected; do not infer a choice from answers. ",
    "If the artifacts changed, reverify both before offering another choice, if still requested.",
);
const SCOPE_INPUT_PROVENANCE_DESCRIPTION: &str =
    "Host-authenticated input references for pinning. Ordinary answers cannot authorize a reduction.";
const ROOT_SCOPE_INPUT_PROVENANCE_DESCRIPTION: &str = concat!(
    "Host-authenticated input references for pinning, plus an exact structured scope reduction approval only when an enumerated affirmative native option was selected. ",
    "Ordinary answers, later steering, and default, interrupted, or dismissed responses cannot authorize a reduction.",
);
const PIN_INPUT_REFERENCES_DESCRIPTION: &str =
    "For pinning, use the exact {input_id, sha256} matching the accepted input as update_plan.pin[].source. These references alone are not approval to retire scope.";
const PIN_INPUT_REVISION_DESCRIPTION: &str =
    "After reconciling later user input, pass this exact value as update_plan.scope_change_reviewed_revision for a pin from earlier accepted input. Do not use the plan revision here.";
pub const REQUEST_USER_INPUT_TOOL_NAME: &str = "request_user_input";

const QUESTION_HEADER: &str = "Short header label shown in the UI.";

const OPTION_GUIDANCE: &str = concat!(
    "Use meaningful, mutually exclusive choices; do not add filler options. ",
    "Put the recommended option first and suffix its label with \"(Recommended)\". ",
    "The client adds a free-form \"Other\" itself.",
);

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactHandoffStatus {
    Selected,
    Dismissed,
    ArtifactStateChanged,
    NoStructuredSelection,
}

fn ordinary_parameters() -> JsonSchema {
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

fn root_parameters(ordinary: JsonSchema) -> JsonSchema {
    let artifact = JsonSchema::object(
        BTreeMap::from([
            ("path".to_string(), JsonSchema::string(Some(ARTIFACT_PATH_DESCRIPTION.into()))),
            ("sha256".to_string(), JsonSchema {
                pattern: Some("^[0-9A-Fa-f]{64}$".to_string()),
                ..JsonSchema::string(Some(ARTIFACT_SHA256_DESCRIPTION.into()))
            }),
        ]),
        Some(vec!["path".to_string(), "sha256".to_string()]),
        Some(false.into()),
    );
    let scope_reduction = JsonSchema::object(
        BTreeMap::from([
            ("expected_revision".into(), JsonSchema {
                pattern: Some("^[0-9a-f]{64}$".into()),
                ..JsonSchema::string(Some(SCOPE_REDUCTION_REVISION_DESCRIPTION.into()))
            }),
            ("target_ids".into(), JsonSchema {
                min_items: Some(1),
                max_items: Some(32),
                ..JsonSchema::array(JsonSchema::string(None), Some(
                    SCOPE_REDUCTION_TARGETS_DESCRIPTION.into()
                ))
            }),
        ]),
        Some(vec!["expected_revision".into(), "target_ids".into()]),
        Some(false.into()),
    );
    let handoff_option = JsonSchema::object(
        BTreeMap::from([(
            "label".into(),
            JsonSchema {
                pattern: Some(nonblank_text_schema_pattern()),
                ..JsonSchema::string(Some(OPTION_LABEL_DESCRIPTION.into()))
            },
        )]),
        Some(vec!["label".into()]),
        Some(false.into()),
    );
    let handoff_question = question_schema(JsonSchema {
        min_items: Some(2),
        max_items: Some(2),
        ..JsonSchema::array(handoff_option, Some(OPTION_GUIDANCE.into()))
    });
    let handoff = JsonSchema::object(
        BTreeMap::from([
            ("questions".into(), JsonSchema {
                min_items: Some(1),
                max_items: Some(1),
                ..JsonSchema::array(handoff_question, None)
            }),
            ("artifact_handoff".into(), JsonSchema {
                min_items: Some(2),
                max_items: Some(2),
                ..JsonSchema::array(artifact, Some(ARTIFACT_HANDOFF_DESCRIPTION.into()))
            }),
        ]),
        Some(vec!["questions".into(), "artifact_handoff".into()]),
        Some(false.into()),
    );

    let reduction = JsonSchema::object(
        BTreeMap::from([("scope_reduction".into(), scope_reduction)]),
        Some(vec!["scope_reduction".into()]),
        Some(false.into()),
    );

    JsonSchema {
        one_of: Some(vec![ordinary, handoff, reduction]),
        ..JsonSchema::object(BTreeMap::new(), None, None)
    }
}

pub fn create_request_user_input_tool() -> ToolSpec {
    create_request_user_input_tool_for_role(false)
}

pub fn create_request_user_input_tool_for_role(is_worker: bool) -> ToolSpec {
    let ordinary = ordinary_parameters();
    let (description, parameters, provenance) = if is_worker {
        (REQUEST_USER_INPUT_DESCRIPTION.to_owned(), ordinary, SCOPE_INPUT_PROVENANCE_DESCRIPTION)
    } else {
        (
            format!("{REQUEST_USER_INPUT_DESCRIPTION} {ROOT_INPUT_DESCRIPTION}"),
            root_parameters(ordinary),
            ROOT_SCOPE_INPUT_PROVENANCE_DESCRIPTION,
        )
    };
    let mut output_schema = json!({
        "type": "object",
        "properties": {
            "answers": {
                "type": "object",
                "description": ANSWERS_DESCRIPTION,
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
                "description": INTERRUPTED_DESCRIPTION
            },
            "disposition": {
                "type": "string",
                "enum": RequestUserInputDisposition::ALL,
                "description": DISPOSITION_DESCRIPTION
            },
            "scope_input_provenance": {
                "type": "object",
                "description": provenance,
                "properties": {
                    "scope_change_refs": {
                        "type": "array",
                        "description": PIN_INPUT_REFERENCES_DESCRIPTION,
                        "items": super::plan_spec::input_reference_schema()
                    },
                    "scope_change_reviewed_revision": {
                        "type": "string",
                        "description": PIN_INPUT_REVISION_DESCRIPTION
                    }
                },
                "required": ["scope_change_refs", "scope_change_reviewed_revision"],
                "additionalProperties": false
            }
        },
        "required": ["answers", "interrupted"],
        "additionalProperties": false
    });
    if !is_worker {
        let properties = &mut output_schema["properties"];
        properties["scope_input_provenance"]["properties"]["scope_reduction_approval"] = json!(JsonSchema {
            description: Some(SCOPE_REDUCTION_APPROVAL_DESCRIPTION.into()),
            ..super::plan_spec::input_reference_schema()
        });
        properties["artifact_handoff"] = json!({
            "description": ARTIFACT_HANDOFF_RESULT_DESCRIPTION,
            "oneOf": [
                {
                    "type": "object",
                    "properties": {
                        "status": { "const": ArtifactHandoffStatus::Selected },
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
                        "status": { "enum": [
                            ArtifactHandoffStatus::Dismissed,
                            ArtifactHandoffStatus::ArtifactStateChanged,
                            ArtifactHandoffStatus::NoStructuredSelection
                        ] }
                    },
                    "required": ["status"],
                    "additionalProperties": false
                }
            ]
        });
    }
    ToolSpec::Function(ResponsesApiTool {
        name: REQUEST_USER_INPUT_TOOL_NAME.to_string(),
        description,
        strict: false,
        defer_loading: None,
        parameters,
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
        question.is_other = true;
    }

    Ok(args)
}
