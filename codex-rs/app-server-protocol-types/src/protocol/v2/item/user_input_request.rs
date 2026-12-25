//! Owns the request_user_input question payloads.

use std::collections::HashMap;
use std::collections::HashSet;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
/// Defines a single selectable option for request_user_input.
pub struct ToolRequestUserInputOption {
    pub label: String,
    pub description: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
/// Represents one request_user_input question and its required options.
pub struct ToolRequestUserInputQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    #[serde(default)]
    pub is_other: bool,
    #[serde(default)]
    pub is_secret: bool,
    pub options: Option<Vec<ToolRequestUserInputOption>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
/// Params sent with a request_user_input event.
pub struct ToolRequestUserInputParams {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    /// Question IDs must be unique within this request: each ID has one entry
    /// in the response's `answers` map.
    #[serde(deserialize_with = "deserialize_user_input_questions")]
    pub questions: Vec<ToolRequestUserInputQuestion>,
    /// Keep the prompt open without auto-resolution until the user responds or cancels.
    #[serde(default)]
    pub is_blocking: bool,
    #[serde(default)]
    #[ts(type = "number | null")]
    pub auto_resolution_ms: Option<u64>,
}

fn deserialize_user_input_questions<'de, D>(
    deserializer: D,
) -> Result<Vec<ToolRequestUserInputQuestion>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let questions = Vec::<ToolRequestUserInputQuestion>::deserialize(deserializer)?;
    let mut ids = HashSet::with_capacity(questions.len());
    if questions
        .iter()
        .any(|question| !ids.insert(question.id.as_str()))
    {
        return Err(serde::de::Error::custom("question IDs must be unique"));
    }
    Ok(questions)
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
/// Captures a user's answer to a request_user_input question.
pub struct ToolRequestUserInputAnswer {
    pub answers: Vec<String>,
    /// Zero-based index of an actual displayed choice, never of typed Other text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub selected_option_index: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
/// Response payload mapping question ids to answers.
pub struct ToolRequestUserInputResponse {
    pub answers: HashMap<String, ToolRequestUserInputAnswer>,
    /// Legacy interruption flag, also a veto on accepting a modern answer.
    #[serde(default)]
    #[ts(as = "Option<bool>", optional)]
    pub interrupted: bool,
    /// Absent or null for legacy clients. An interrupted or transport-error
    /// disposition is treated as an interruption even if the flag is false.
    /// An answered disposition with the flag set is treated as interrupted,
    /// not accepted. Timeout, skip and transport failure never imply approval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub disposition: Option<codex_protocol::request_user_input::RequestUserInputDisposition>,
}
