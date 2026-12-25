//! Defines the accepted user-facing answer of a turn.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

/// Accepted user-facing answer from one completion attempt. Kept separately
/// from last-visible-message evidence, which may include commentary or errors.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnFinalAnswer {
    pub message: Option<AcceptedFinalMessage>,
    /// Absent in older records. Final-specific observations, not task acceptance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub tail: Option<TurnFinalTail>,
}

/// Version 1 counts Unicode scalar values, UTF-8 bytes and nonempty Unicode
/// whitespace-separated words in the canonical final, once. No token estimate
/// is inferred. Times are monotonic offsets from this core turn's start.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnFinalTail {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub answer_origin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub measurement_basis: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub source_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub source_sampling_request_id: Option<String>,
    pub measurement_version: u16,
    pub item_id: Option<String>,
    pub canonical_sha256: Option<String>,
    #[ts(type = "number | null")]
    pub text_codepoints: Option<u64>,
    #[ts(type = "number | null")]
    pub text_utf8_bytes: Option<u64>,
    #[ts(type = "number | null")]
    pub whitespace_words: Option<u64>,
    #[ts(type = "number | null")]
    pub first_content_host_ms: Option<u64>,
    #[ts(type = "number | null")]
    pub full_content_host_ms: Option<u64>,
    /// Host observation of the admitted final candidate, not proof that every
    /// user obligation or external evidence source was reconciled.
    #[ts(type = "number | null")]
    pub reconciled_host_ms: Option<u64>,
    /// Unknown unless an authoritative task oracle supplies required evidence;
    /// never substitute the most recent tool, status call, or plan completion.
    pub required_evidence: Option<TurnRequiredEvidenceFrontier>,
    /// Requires a capable native client. Server writer receipts are NOT render
    /// acknowledgments and cannot populate this field.
    pub native_render_ack: Option<TurnFinalRenderAck>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnRequiredEvidenceFrontier {
    pub provenance: String,
    pub source_snapshot: String,
    /// Oracle-owned references; not final-answer prose.
    pub result_ids: Vec<String>,
    #[ts(type = "number")]
    pub available_host_ms: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnFinalRenderAck {
    pub client_id: String,
    pub canonical_sha256: String,
    pub clock_domain: String,
    #[ts(type = "number")]
    pub rendered_at_ms: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct AcceptedFinalMessage {
    pub item_id: String,
    pub text: String,
    pub origin: AcceptedFinalMessageOrigin,
    pub completion_attempt_id: String,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export_to = "v2/")]
pub enum AcceptedFinalMessageOrigin {
    AssistantFinal,
    LegacyUnphased,
    Plan,
}
