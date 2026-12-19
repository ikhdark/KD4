//! Turn lifecycle, final answer and completion assessment.

use std::collections::HashSet;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::timing::profile::TurnTiming;

use super::ErrorEvent;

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

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export_to = "v2/")]
pub enum TurnExecutionStopCause {
    SubagentContextBudget,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnCompletionAssessment {
    /// Versioned declared-scope verdict, independent of diagnostic severity.
    /// Missing on older records means unavailable, never inferred complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub task_disposition: Option<TurnTaskDisposition>,
    /// Bounded unresolved questions for resume. Never passing proof or live handles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub validation_uncertainty: Option<TurnValidationUncertainty>,
    pub failed_checks: Vec<String>,
    pub verification_gaps: Vec<String>,
    pub advisories: Vec<String>,
}

/// Host assessment of a finite declared contract, not all natural-language intent.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[ts(export_to = "v2/")]
pub struct TurnTaskDisposition {
    pub schema_version: u32,
    pub plan_revision: Option<String>,
    pub input_revision: Option<String>,
    pub mutation_revision: u64,
    pub request_state: String,
    pub artifact_state: String,
    pub terminal_action: String,
    pub unmet_obligations: Vec<String>,
    pub evidence_refs: Vec<String>,
    pub authority: String,
}

impl TurnCompletionAssessment {
    /// Material diagnostics only; advisories are not failed task requirements.
    pub fn verification_warning(&self) -> Option<String> {
        (!self.failed_checks.is_empty() || !self.verification_gaps.is_empty()).then(|| {
            format!(
                "{} This turn is not a verified completion of that scope.",
                self.failed_checks
                    .iter()
                    .chain(&self.verification_gaps)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        })
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnValidationUncertainty {
    pub version: u8,
    pub failed_checks: Vec<String>,
    /// Checks with no terminal observation at settlement, not live operations.
    pub pending_checks: Vec<String>,
    /// True only for observed capture loss; false is not proof of full capture.
    pub capture_incomplete: bool,
}

impl TurnCompletionAssessment {
    /// Bounded host observations, never acceptance or execution authority.
    pub fn bounded_summary(&self, turn_id: &str) -> Option<String> {
        let uncertainty = self.validation_uncertainty.as_ref().filter(|evidence| {
            evidence.version == 1
                && (evidence.capture_incomplete
                    || !evidence.failed_checks.is_empty() || !evidence.pending_checks.is_empty())
        });
        if uncertainty.is_none()
            && self.failed_checks.is_empty()
            && self.verification_gaps.is_empty()
            && self.advisories.is_empty()
        {
            return None;
        }
        let mut result = format!(
            "Host completion observations for turn {turn_id} (not acceptance or test authorization). Missing attribution does not require tests; follow applicable user instructions, including intentional omission. Input attribution is not proof that changed behavior was exercised. Saved process identities are not live or callable handles."
        );
        let mut additional_failures = Vec::new();
        let mut pending_checks = &[][..];
        if let Some(evidence) = uncertainty {
            result.push_str("\nNative validation uncertainty at turn settlement:");
            if evidence.capture_incomplete {
                result.push_str("\n- At least one validation command log capture was incomplete; this does not change the observed check exit status.");
            }
            // The native producer can store a bounded projection of the legacy list.
            // Recognize that exact projection; otherwise only exact text identifies a
            // duplicate. The persisted lists carry no per-entry check identity.
            let is_legacy_projection = evidence.failed_checks.len()
                == self.failed_checks.len().min(4)
                && self
                    .failed_checks
                    .iter()
                    .zip(&evidence.failed_checks)
                    .all(|(legacy, native)| legacy.chars().take(192).eq(native.chars()));
            if !evidence.failed_checks.is_empty() && !is_legacy_projection {
                let mut seen: HashSet<_> = self.failed_checks.iter().map(String::as_str).collect();
                additional_failures.extend(
                    evidence
                        .failed_checks
                        .iter()
                        .filter(|check| seen.insert(check.as_str())),
                );
            }
            pending_checks = &evidence.pending_checks;
        }

        Self::append_observations(
            &mut result,
            "failed checks",
            &self.failed_checks,
            &additional_failures,
        );
        Self::append_observations(
            &mut result,
            if pending_checks.len() == 4 {
                "pending check sample (terminal result not observed; older totals unknown)"
            } else {
                "pending checks (terminal result not observed)"
            },
            pending_checks,
            &[],
        );
        Self::append_observations(&mut result, "verification gaps", &self.verification_gaps, &[]);
        Self::append_observations(&mut result, "advisories", &self.advisories, &[]);
        Some(result)
    }

    fn append_observations(
        result: &mut String,
        label: &str,
        entries: &[String],
        additional: &[&String],
    ) {
        let count = entries.len() + additional.len();
        if count == 0 {
            return;
        }
        result.push_str(&format!("\n{label} ({count}):"));
        for entry in entries.iter().chain(additional.iter().copied()).take(4) {
            let text = entry.chars().take(192).collect::<String>();
            result.push_str(&format!("\n- {text}"));
            if text.len() < entry.len() {
                result.push_str(" [truncated]");
            }
        }
        if count > 4 {
            result.push_str("\n[additional observations omitted; see the turn timing record]");
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
pub enum HarnessPhase {
    ResourceResolution,
    DiffTracker,
    WorkspaceGate,
    EvidenceTracker,
    Delivery,
    ProcessCleanup,
    ReadyToSample,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub struct TurnPhaseChangedEvent {
    pub turn_id: String,
    pub phases: Vec<HarnessPhase>,
}

/// Authoritative typed tool result surfaced as the terminal result of a turn.
/// `canonicalMessage`, when present, is owner-authored and may be copied
/// unchanged into legacy last-message consumers. `value` is never rendered into
/// synthetic assistant prose by the host.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct SurfacedToolResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub source_call_id: Option<String>,
    pub adapter: String,
    pub value: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub canonical_message: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub struct TurnCompleteEvent {
    pub turn_id: String,
    pub last_agent_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub surfaced_result: Option<SurfacedToolResult>,
    /// Terminal error details when the turn completed unsuccessfully.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error: Option<ErrorEvent>,
    /// Unix timestamp (in seconds) when the turn completed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number | null", optional)]
    pub completed_at: Option<i64>,
    /// Duration from turn start to the frozen core terminal boundary, if known.
    /// Detail export/event enqueue after that boundary are excluded; not client delivery latency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number | null", optional)]
    pub duration_ms: Option<i64>,
    /// Duration until the turn consumer observes nonempty model content (text,
    /// exposed reasoning, or tool input), excluding internal compaction. This is
    /// not provider-internal token timing. Timing schemas <=32 measured first
    /// visible output instead; older records must retain that interpretation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number | null", optional)]
    pub time_to_first_token_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub timing: Option<Box<TurnTiming>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub struct TurnStartedEvent {
    pub turn_id: String,
    // Persist for rollout consumers that correlate turns with telemetry traces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub trace_id: Option<String>,
    /// Unix timestamp (in seconds) when the turn started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number | null", optional)]
    pub started_at: Option<i64>,
    // TODO(aibrahim): make this not optional
    pub model_context_window: Option<i64>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub struct TurnAbortedEvent {
    pub turn_id: Option<String>,
    pub reason: TurnAbortReason,
    /// Unix timestamp (in seconds) when the turn was aborted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number | null", optional)]
    pub completed_at: Option<i64>,
    /// Duration between turn start and abort in milliseconds, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(type = "number | null", optional)]
    pub duration_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub timing: Option<Box<TurnTiming>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, Eq, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum TurnAbortReason {
    Interrupted,
    Replaced,
    ReviewEnded,
    BudgetLimited,
    InternalError,
    /// Recovery found an open turn after its owning process disappeared.
    ProcessLost,
    /// The session shut down (application exit, thread unload, or delegate
    /// teardown) while the turn was running; the user did not interrupt it.
    SessionShutdown,
}
