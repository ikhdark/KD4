//! Owns one retained model request row with its attempt identity checks.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;

use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TurnTimingAttemptKind;
use codex_protocol::protocol::TurnTimingGenerationDisposition;
use codex_protocol::protocol::TurnTimingGenerationPurpose;
use codex_protocol::protocol::TurnTimingGenerationReason;
use codex_protocol::protocol::TurnTimingProgressKind;
use codex_protocol::protocol::TurnTimingProviderTokenUsage;
use codex_protocol::protocol::TurnTimingRequestDiagnosticsStatus;
use codex_protocol::protocol::TurnTimingRequestTokenCategories;

use super::client_critical_path::ClientCriticalPhaseTiming;

// These records are diagnostic histories, not the source of truth for the
// additive counters above. Retain a useful tail while keeping a long-running
// turn from accumulating identifiers and request metadata without bound.
pub(super) const MAX_MODEL_REQUEST_TIMINGS: usize = 1_024;

pub(super) const MAX_MODEL_REQUEST_PHYSICAL_ATTEMPT_IDS: usize = 64;

pub(super) const MAX_MODEL_REQUEST_PROGRESS_KINDS: usize = 64;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelRequestTiming(pub(super) Arc<ModelRequestTimingFields>);

impl std::ops::Deref for ModelRequestTiming {
    type Target = ModelRequestTimingFields;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ModelRequestTiming {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(&mut self.0)
    }
}

/// Immutable request detail shared with checkpoints until a callback changes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelRequestTimingFields {
    pub(super) logical_context_sha256: Option<String>,
    pub(super) stream_delivery_by_attempt: BTreeMap<String, String>,
    pub(super) response_queue_timing_by_attempt:
        BTreeMap<String, BTreeMap<String, codex_protocol::timing::ResponseQueueTiming>>,
    pub(super) setup_phases: Option<ClientCriticalPhaseTiming>,
    pub(super) request_sha256_by_attempt: BTreeMap<String, String>,
    pub(super) request_section_sha256_by_attempt: BTreeMap<String, BTreeMap<String, String>>,
    pub(super) response_id_by_attempt: BTreeMap<String, String>,
    pub(super) generation_index: u32,
    pub(super) generation_reason: TurnTimingGenerationReason,
    pub(super) generation_purpose: Option<TurnTimingGenerationPurpose>,
    pub(super) disposition: TurnTimingGenerationDisposition,
    pub(super) relevant_state_fingerprint: Option<String>,
    pub(super) failure_fingerprint: Option<String>,
    pub(super) sampling_request_id: Option<String>,
    pub(super) logical_request_sequence: u64,
    pub(super) estimator_model: Option<String>,
    /// Registered once; lower HTTP retries share this logical measurement.
    pub(super) diagnostics_owner_attempt_id: Option<String>,
    pub(super) physical_attempt_ids: Vec<String>,
    pub(super) dispatched_attempt_ids: BTreeSet<String>,
    pub(super) proven_unsent_attempt_ids: BTreeSet<String>,
    pub(super) retry_source_response_created_ids: BTreeSet<String>,
    pub(super) dispatched_attempt_count: u32,
    pub(super) progress_kinds: Vec<TurnTimingProgressKind>,
    pub(super) structured_action_fingerprint: Option<String>,
    pub(super) next_structured_action_changed: bool,
    pub(super) unchanged_relevant_state: bool,
    pub(super) final_answer_emitted: bool,
    pub(super) unphased_message_emitted: bool,
    pub(super) attempt_kind: TurnTimingAttemptKind,
    pub(super) generation_owner: bool,
    pub(super) model_stream_wait_ns: u128,
    pub(super) tool_active_union_ns: u128,
    pub(super) tool_call_count: u32,
    pub(super) model_emitted_tool_call_count: u32,
    pub(super) executor_admitted_tool_call_count: u32,
    pub(super) executor_max_concurrent_tool_calls: u32,
    pub(super) executor_active_tool_call_count: u32,
    pub(super) output_tokens: u64,
    pub(super) reasoning_output_tokens: u64,
    pub(super) token_usage: Option<TurnTimingProviderTokenUsage>,
    pub(super) token_usage_physical_attempt_id: Option<String>,
    pub(super) token_usage_by_attempt: BTreeMap<String, ModelAttemptUsage>,
    pub(super) request_token_categories: Option<TurnTimingRequestTokenCategories>,
    pub(super) request_diagnostics_status: TurnTimingRequestDiagnosticsStatus,
    pub(super) fixed_prefix_reuse_eligible: Option<bool>,
    pub(super) prompt_cache_key_fingerprint: Option<String>,
    pub(super) dispatch_ns: Option<u128>,
    pub(super) ready_to_dispatch_span_ns: Option<(String, u128, u128)>,
    pub(super) first_model_output_ns: Option<u128>,
    pub(super) first_actionable_output_ns: Option<u128>,
    pub(super) completed_ns: Option<u128>,
    pub(super) is_continuation: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ModelAttemptUsage {
    pub(super) receipt: TurnTimingProviderTokenUsage,
    pub(super) output_tokens: u64,
}

impl From<&TokenUsage> for ModelAttemptUsage {
    fn from(usage: &TokenUsage) -> Self {
        Self {
            receipt: TurnTimingProviderTokenUsage::from(usage),
            output_tokens: u64::try_from(usage.output_tokens.max(0)).unwrap_or(u64::MAX),
        }
    }
}

impl ModelRequestTiming {
    pub(super) fn owns_generation(&self, index: u32) -> bool {
        self.generation_owner && self.generation_index == index
    }

    pub(super) fn has_attempt(&self, request: &str, attempt: &str) -> bool {
        self.sampling_request_id.as_deref() == Some(request)
            && self.physical_attempt_ids.iter().any(|id| id == attempt)
    }

    pub(super) fn owns_diagnostics(&self, request: &str, attempt: &str) -> bool {
        self.sampling_request_id.as_deref() == Some(request)
            && self.diagnostics_owner_attempt_id.as_deref() == Some(attempt)
    }

    pub(super) fn is_retry_source(&self, generation: Option<u32>, source: &codex_api::ResponseAttemptIdentity) -> bool {
        Some(self.generation_index) == generation
            && self.sampling_request_id.as_deref() == Some(source.sampling_request_id.as_str())
            && self.dispatched_attempt_ids.contains(&source.physical_attempt_id)
    }

    pub(super) fn aggregate_usage(&self) -> impl Iterator<Item = (&TurnTimingProviderTokenUsage, u64)> {
        let unattributed = self.token_usage.as_ref().filter(|_| self.token_usage_by_attempt.is_empty())
            .map(|usage| (usage, self.output_tokens));
        unattributed.into_iter().chain(self.dispatched_attempt_ids.iter().filter_map(|id| {
            self.token_usage_by_attempt.get(id).map(|usage| (&usage.receipt, usage.output_tokens))
        }))
    }

    pub(super) fn usage_for_dispatched_attempt(&self, id: &str) -> Option<&TurnTimingProviderTokenUsage> {
        self.token_usage_by_attempt.get(id).map(|usage| &usage.receipt).or_else(|| {
            (self.token_usage_by_attempt.is_empty() && self.expected_usage_count() == 1
                && self.token_usage_physical_attempt_id.as_deref().is_none_or(|owner| owner == id))
                .then_some(self.token_usage.as_ref()).flatten()
        })
    }

    /// The attempt is absent only for a callback that cannot name one.
    pub(super) fn set_latest_token_usage(&mut self, attempt: Option<&str>, usage: ModelAttemptUsage) {
        self.token_usage_physical_attempt_id = attempt.map(str::to_owned);
        self.output_tokens = usage.output_tokens;
        self.reasoning_output_tokens = usage.receipt.reasoning_tokens;
        self.token_usage = Some(usage.receipt);
    }

    pub(super) fn clear_latest_token_usage(&mut self) {
        self.token_usage_physical_attempt_id = None;
        self.output_tokens = 0;
        self.reasoning_output_tokens = 0;
        self.token_usage = None;
    }

    pub(super) fn physical_attempt_count(&self) -> usize {
        self.dispatched_attempt_count as usize
    }

    pub(super) fn expected_usage_count(&self) -> usize {
        self.physical_attempt_count().saturating_sub(self.proven_unsent_attempt_ids.len())
    }

    pub(super) fn usage_attempt_ids(&self) -> impl Iterator<Item = &String> {
        self.dispatched_attempt_ids.difference(&self.proven_unsent_attempt_ids)
    }

    pub(super) fn decision_latency_ns(&self) -> Option<u128> {
        Some(
            self.first_actionable_output_ns?
                .saturating_sub(self.dispatch_ns?),
        )
    }
}
