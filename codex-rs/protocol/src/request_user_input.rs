use std::collections::HashMap;
use std::collections::HashSet;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

pub const MAX_QUESTION_HEADER_CHARS: usize = 12;
pub const MAX_QUESTIONS: usize = 3;
pub const MIN_QUESTION_OPTIONS: usize = 2;
pub const MAX_QUESTION_OPTIONS: usize = 4;

pub fn question_header_too_long(header: &str) -> bool {
    header.len() > MAX_QUESTION_HEADER_CHARS && header.chars().nth(MAX_QUESTION_HEADER_CHARS).is_some()
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
pub struct RequestUserInputQuestionOption {
    pub label: String,
    pub description: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
pub struct RequestUserInputQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    #[serde(rename = "isOther", default)]
    #[schemars(rename = "isOther")]
    #[ts(rename = "isOther")]
    pub is_other: bool,
    #[serde(rename = "isSecret", default)]
    #[schemars(rename = "isSecret")]
    #[ts(rename = "isSecret")]
    pub is_secret: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<RequestUserInputQuestionOption>>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[schemars(deny_unknown_fields)]
pub struct RequestUserInputArgs {
    /// Between one and three questions, with distinct nonblank IDs.
    #[schemars(with = "Vec<RawRequestUserInputQuestion>", length(min = 1, max = "MAX_QUESTIONS"))]
    pub questions: Vec<RequestUserInputQuestion>,
    /// Accepted for legacy callers; this hint cannot set the host deadline.
    #[serde(rename = "autoResolutionMs", skip_serializing_if = "Option::is_none")]
    #[schemars(rename = "autoResolutionMs")]
    pub auto_resolution_ms: Option<u64>,
}

// The strict argument shape is separate from the reusable session event types.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RawRequestUserInputQuestionOption {
    label: String,
    description: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct RawRequestUserInputQuestion {
    #[schemars(schema_with = "crate::validation::nonblank_text_schema")]
    id: String,
    #[schemars(length(max = "MAX_QUESTION_HEADER_CHARS"))]
    header: String,
    question: String,
    #[serde(rename = "isOther", default)]
    is_other: bool,
    #[serde(rename = "isSecret", default)]
    is_secret: bool,
    #[schemars(length(min = "MIN_QUESTION_OPTIONS", max = "MAX_QUESTION_OPTIONS"))]
    options: Option<Vec<RawRequestUserInputQuestionOption>>,
}

impl<'de> Deserialize<'de> for RequestUserInputArgs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct RawRequestUserInputArgs {
            questions: Vec<RawRequestUserInputQuestion>,
            #[serde(rename = "autoResolutionMs")]
            auto_resolution_ms: Option<u64>,
        }

        let raw = RawRequestUserInputArgs::deserialize(deserializer)?;
        let questions = raw
            .questions
            .into_iter()
            .map(|question| RequestUserInputQuestion {
                id: question.id,
                header: question.header,
                question: question.question,
                is_other: question.is_other,
                is_secret: question.is_secret,
                options: question.options.map(|options| {
                    options
                        .into_iter()
                        .map(|option| RequestUserInputQuestionOption {
                            label: option.label,
                            description: option.description,
                        })
                        .collect()
                }),
            })
            .collect::<Vec<_>>();
        validate_request_user_input_questions(&questions).map_err(serde::de::Error::custom)?;

        Ok(Self {
            questions,
            auto_resolution_ms: raw.auto_resolution_ms,
        })
    }
}

fn validate_request_user_input_questions(
    questions: &[RequestUserInputQuestion],
) -> Result<(), &'static str> {
    if !(1..=MAX_QUESTIONS).contains(&questions.len()) {
        return Err("request_user_input requires 1 to 3 questions");
    }

    let mut question_ids = HashSet::with_capacity(questions.len());
    for question in questions {
        if question.id.trim().is_empty() {
            return Err("question id must not be empty");
        }
        if !question_ids.insert(question.id.as_str()) {
            return Err("question ids must be unique");
        }
        if question_header_too_long(&question.header) {
            return Err("question header must be 12 characters or fewer");
        }
        if let Some(options) = &question.options
            && !(MIN_QUESTION_OPTIONS..=MAX_QUESTION_OPTIONS).contains(&options.len())
        {
            return Err("question options must contain 2 to 4 choices");
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
pub struct RequestUserInputAnswer {
    pub answers: Vec<String>,
    /// Present only when the native client reports an actual built-in option selection.
    #[serde(rename = "selectedOptionIndex", default, skip_serializing_if = "Option::is_none")]
    #[ts(rename = "selectedOptionIndex", optional)]
    pub selected_option_index: Option<u32>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS, strum_macros::VariantArray)]
#[serde(rename_all = "snake_case")]
pub enum RequestUserInputDisposition {
    Answered,
    TimedOut,
    Skipped,
    Interrupted,
    TransportError,
}

impl RequestUserInputDisposition {
    pub const ALL: &'static [Self] = <Self as strum::VariantArray>::VARIANTS;
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
pub struct RequestUserInputResponse {
    pub answers: HashMap<String, RequestUserInputAnswer>,
    #[serde(default)]
    pub interrupted: bool,
    /// Absent for legacy clients; empty legacy answers do not imply approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposition: Option<RequestUserInputDisposition>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
pub struct RequestUserInputEvent {
    /// Session-owned artifact picker deadline, independent of client reconnects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub artifact_picker_timeout_ms: Option<u64>,
    /// Responses API call id for the associated tool call, if available.
    pub call_id: String,
    /// Turn ID that this request belongs to.
    /// Uses `#[serde(default)]` for backwards compatibility.
    #[serde(default)]
    pub turn_id: String,
    /// Per-prompt identity for direct clients using a call-id-less answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub response_key: Option<String>,
    pub questions: Vec<RequestUserInputQuestion>,
    #[serde(rename = "autoResolutionMs", skip_serializing_if = "Option::is_none")]
    #[schemars(rename = "autoResolutionMs")]
    pub auto_resolution_ms: Option<u64>,
}

