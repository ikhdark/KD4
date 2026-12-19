//! Model-attempt records, log-only details and trace-safe projections.

use super::session_telemetry::SessionTelemetry;
use super::emission::trace_event;

const MODEL_ATTEMPT_TRANSPORT: &str = "responses_websocket";

/// Privacy-safe, completed measurements for one physical model request.
///
/// This is deliberately an allowlist: it contains no prompt-bearing values, endpoints, errors, or
/// arbitrary attributes. Times are elapsed microseconds from the process-local attempt start; an
/// `Instant` is never stored or serialized.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelAttemptRetryReason {
    None,
    Unauthorized,
}

impl ModelAttemptRetryReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Unauthorized => "unauthorized",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelAttemptOutcome {
    Success,
    Failed,
    Cancelled,
}

impl ModelAttemptOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelAttemptRequestKind {
    Initial,
    Continuation,
}

impl ModelAttemptRequestKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::Continuation => "continuation",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ModelAttemptProviderBaseline {
    ExactPrefixInherited,
    FreshFullReplay,
    #[default]
    StatelessFull,
    FailOpenStaleRetained,
}

impl ModelAttemptProviderBaseline {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExactPrefixInherited => "exact_prefix_inherited",
            Self::FreshFullReplay => "fresh_full_replay",
            Self::StatelessFull => "stateless_full",
            Self::FailOpenStaleRetained => "fail_open_stale_retained",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelContextComponentTelemetry {
    pub sampling_request_id: String,
    pub attempt_id: String,
    pub retry_index: u32,
    pub kind: String,
    pub contract_version: u16,
    pub semantic_id: String,
    pub content_hash: String,
    pub serialized_bytes: u64,
    pub approx_tokens: i64,
    pub active: bool,
    pub disposition: String,
    pub local_reused: bool,
    pub baseline_generation: Option<u64>,
    pub provider_baseline: ModelAttemptProviderBaseline,
    pub previous_response_id_present: bool,
    pub local_projection_policy_active: bool,
    pub fresh_response_id_established: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ModelPromptContextCategoryTelemetry {
    pub category: String,
    pub serialized_bytes: u64,
    pub approx_tokens: u64,
    pub sha256: String,
    pub unchanged_from_previous_request: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ModelToolResultTelemetry {
    /// Position in the full logical input, not an incremental wire suffix.
    pub input_index: usize,
    pub kind: &'static str,
    /// Originating outer tool from the logical input. Missing or conflicting
    /// call identities stay unknown; nested Code Mode sources are not inferred.
    pub tool_name: Option<String>,
    pub tool_namespace: Option<String>,
    pub call_id_sha256: String,
    pub representation_sha256: String,
    pub serialized_bytes: u64,
    /// Same byte/image heuristic as the prompt categories; not provider usage.
    pub estimated_tokens: u64,
    /// o200k estimate of the final serialized item, including its envelope.
    /// Unavailable for image/encrypted payloads, never a per-result bill.
    pub tokenizer_estimate: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ModelToolSchemaTelemetry {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    pub serialized_bytes: u64,
    pub approx_tokens: u64,
    pub selected_by_model: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelAttemptTelemetry {
    /// Details are optional enrichment, not another physical attempt receipt.
    pub details_only: bool,
    pub diagnostics_available: bool,
    pub clock_id: String,
    pub attempt_started_us: u64,
    pub turn_id: Option<String>,
    pub generation_index: Option<u32>,
    pub generation_purpose: Option<String>,
    pub generation_disposition: Option<String>,
    pub relevant_state_fingerprint: Option<String>,
    pub sampling_request_id: String,
    pub attempt_id: String,
    /// Transport/auth retry ordinal only. Outer sampling recovery is a separate
    /// episode, not a continuation inferred from this counter.
    pub retry_index: u32,
    pub retry_reason: ModelAttemptRetryReason,
    pub outcome: ModelAttemptOutcome,
    pub request_kind: ModelAttemptRequestKind,
    pub connection_reused: Option<bool>,
    pub baseline_generation: Option<u64>,
    pub provider_baseline: ModelAttemptProviderBaseline,
    pub previous_response_id_present: bool,
    pub local_projection_policy_active: bool,
    pub fresh_response_id_established: bool,
    pub input_tokens: Option<i64>,
    pub cached_input_tokens: Option<i64>,
    pub uncached_input_tokens: Option<i64>,
    pub response_id: Option<String>,
    pub output_tokens: Option<i64>,
    pub reasoning_output_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
    pub tool_token_count: i64,
    pub wire_request_bytes: u64,
    pub logical_request_bytes: u64,
    pub base_instructions_bytes: u64,
    pub tool_schemas_bytes: u64,
    pub conversation_history_bytes: u64,
    pub current_input_bytes: u64,
    pub repository_context_bytes: u64,
    pub skills_bytes: u64,
    pub other_injected_context_bytes: u64,
    pub envelope_overhead_bytes: u64,
    pub reconciliation_residual_bytes: i64,
    pub prompt_context_categories: Vec<ModelPromptContextCategoryTelemetry>,
    pub producer_selected_context_tokens: u64,
    pub producer_selected_context_density_bps: u32,
    pub observed_selected_tool_schema_tokens: u64,
    pub operational_relevance_proxy_tokens: u64,
    pub operational_relevance_proxy_density_bps: u32,
    pub tool_schema_breakdown: Vec<ModelToolSchemaTelemetry>,
    pub tool_result_attribution: Vec<ModelToolResultTelemetry>,
    pub full_prompt_estimated_tokens: u64,
    pub fixed_prefix_reuse_eligible: bool,
    pub logical_context_tokens: i64,
    pub active_component_bytes: u64,
    pub local_constructed_bytes: u64,
    pub local_reused_bytes: u64,
    pub local_component_reuse_count: u64,
    pub request_construction_us: u64,
    /// Admission before dispatch: the turn's sampling gate plus its pre-dispatch
    /// persistence and rollout flush, and any WebSocket dispatch-queue wait. Not
    /// pure queueing; turn timing attributes the persistence share separately.
    pub queue_us: u64,
    /// Elapsed setup before dispatch, including any safe pre-dispatch retries.
    pub connection_setup_us: u64,
    /// `connection_setup_us` plus dispatch-ready to `stream_established_us`.
    pub transport_us: Option<u64>,
    /// The try that actually dispatched; earlier failed safe tries are setup.
    pub dispatch_ready_us: Option<u64>,
    /// Request frame written. The provider round trip lands before
    /// `first_provider_event_us`. Never later than the first provider event.
    pub stream_established_us: Option<u64>,
    /// First decoded WebSocket response event, not upgrade response headers.
    pub first_provider_event_us: Option<u64>,
    pub first_model_output_us: Option<u64>,
    pub first_actionable_output_us: Option<u64>,
    /// Pre-filter arrival at the internal response queue. Actual post-filter
    /// publication is recorded by codex.model_output_published; neither is UI rendering.
    pub first_visible_output_us: Option<u64>,
    /// Versioned content-free chunk summary; absent before stream observation.
    pub stream_delivery_json: Option<String>,
    pub completed_us: u64,
}

fn signed_u64_difference(lhs: u64, rhs: u64) -> i64 {
    i128::from(lhs)
        .saturating_sub(i128::from(rhs))
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

fn signed_i64_u64_difference(lhs: i64, rhs: u64) -> i64 {
    i128::from(lhs)
        .saturating_sub(i128::from(rhs))
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// Accept only short normalized telemetry identifiers. URL/path delimiters and whitespace are
/// deliberately excluded so endpoints and arbitrary configuration strings cannot enter this
/// event through categorical fields.
fn normalized_model_attempt_label(value: &str) -> Option<&str> {
    (!value.is_empty()
        && value.len() <= 96
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')))
    .then_some(value)
}

/// Model identifiers may have a bounded namespace or variant separated by a colon.
fn normalized_model_attempt_model(value: &str) -> Option<&str> {
    if let Some((model, variant)) = value.split_once(':') {
        (value.len() <= 96
            && normalized_model_attempt_label(model).is_some()
            && normalized_model_attempt_label(variant).is_some())
        .then_some(value)
    } else {
        normalized_model_attempt_label(value)
    }
}

fn normalized_context_component_hash(value: &str) -> Option<&str> {
    (value.len() == 24 && value.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(value)
}

fn normalized_context_component_semantic_id(value: &str) -> Option<&str> {
    // kind (96), separators (2), v + u16 (6), and hash (24).
    if value.len() > 128 {
        return None;
    }
    let mut parts = value.split(':');
    let (Some(kind), Some(version), Some(hash), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    (normalized_model_attempt_label(kind).is_some()
        && version.strip_prefix('v').is_some_and(|digits| {
            !digits.is_empty()
                && digits.len() <= 5
                && digits.bytes().all(|byte| byte.is_ascii_digit())
                && digits.parse::<u16>().is_ok()
        })
        && normalized_context_component_hash(hash).is_some())
    .then_some(value)
}

impl SessionTelemetry {
    /// Emits only the explicit allowlist in [`ModelAttemptTelemetry`].
    pub fn model_attempt_logging_enabled(&self) -> bool {
        tracing::enabled!(
            target: crate::targets::OTEL_LOG_ONLY_TARGET,
            tracing::Level::INFO
        )
    }

    /// Content-free attempt receipts are also available to trace-only captures.
    pub fn model_attempt_telemetry_enabled(&self) -> bool {
        self.model_attempt_logging_enabled()
            || tracing::enabled!(
                target: crate::targets::OTEL_TRACE_SAFE_TARGET,
                tracing::Level::INFO
            )
    }

    /// Emits only the explicit allowlist in [`ModelAttemptTelemetry`].
    pub fn model_attempt_completed(&self, record: &ModelAttemptTelemetry) {
        let model = normalized_model_attempt_model(&self.metadata.model);
        trace_event!(self, labels: (model, normalized_model_attempt_label(&self.metadata.slug)),
            event.name = if record.details_only { "codex.model_attempt_details" } else { "codex.model_attempt" },
            schema_version = 2_u32,
            clock_id = %record.clock_id,
            attempt_started_us = record.attempt_started_us,
            // Origin and relative offsets are each truncated to microseconds.
            clock_uncertainty_us = 2_u64,
            dispatch_boundary = "client_transport_submission",
            turn_id = record.turn_id.as_deref(),
            generation_index = record.generation_index,
            sampling_request_id = %record.sampling_request_id,
            attempt_id = %record.attempt_id,
            retry_index = record.retry_index,
            retry_reason = record.retry_reason.as_str(),
            outcome = record.outcome.as_str(),
            request_kind = record.request_kind.as_str(),
            transport = MODEL_ATTEMPT_TRANSPORT,
            diagnostics_available = record.diagnostics_available,
            connection_reused = record.connection_reused,
            baseline_generation = record.baseline_generation,
            provider_baseline = record.provider_baseline.as_str(),
            previous_response_id_present = record.previous_response_id_present,
            local_projection_policy_active = record.local_projection_policy_active,
            fresh_response_id_established = record.fresh_response_id_established,
            // Provider-supplied ID strings and detailed component attribution remain log-only.
            response_id_present = record.response_id.is_some(),
            wire_request_bytes = record.diagnostics_available.then_some(record.wire_request_bytes),
            logical_request_bytes = record.diagnostics_available.then_some(record.logical_request_bytes),
            input_token_count = record.input_tokens,
            cached_input_token_count = record.cached_input_tokens,
            output_token_count = record.output_tokens,
            reasoning_output_token_count = record.reasoning_output_tokens,
            total_token_count = record.total_tokens,
            request_construction_us = record.request_construction_us,
            queue_us = record.queue_us,
            connection_setup_us = record.connection_setup_us,
            transport_us = record.transport_us,
            dispatch_ready_us = record.dispatch_ready_us,
            stream_established_us = record.stream_established_us,
            first_provider_event_us = record.first_provider_event_us,
            first_model_output_us = record.first_model_output_us,
            first_actionable_output_us = record.first_actionable_output_us,
            first_visible_output_us = record.first_visible_output_us,
            completed_us = record.completed_us,
        );
        if !self.model_attempt_logging_enabled() {
            return;
        }
        let prompt_context_categories = super::model_attempt_detail::serialize(
            record,
            "prompt_context_categories",
            &record.prompt_context_categories,
        );
        let tool_schema_breakdown = super::model_attempt_detail::serialize(
            record,
            "tool_schema_breakdown",
            &record.tool_schema_breakdown,
        );
        let tool_result_attribution = super::model_attempt_detail::serialize(
            record,
            "tool_result_attribution",
            &record.tool_result_attribution,
        );
        let available = record.diagnostics_available;
        let prompt_category_estimated_tokens = record
            .prompt_context_categories
            .iter()
            .fold(0_u64, |total, category| {
                total.saturating_add(category.approx_tokens)
            });
        let local_prompt_reconciliation_residual = signed_u64_difference(
            record.full_prompt_estimated_tokens,
            prompt_category_estimated_tokens,
        );
        let provider_prompt_reconciliation_residual = record.input_tokens.map(|input_tokens| {
            signed_i64_u64_difference(input_tokens, prompt_category_estimated_tokens)
        });
        let provider = self
            .metadata
            .service_name
            .as_deref()
            .and_then(normalized_model_attempt_label);
        tracing::event!(
                target: crate::targets::OTEL_LOG_ONLY_TARGET,
                tracing::Level::INFO,
                event.name = if record.details_only { "codex.model_attempt_details" } else { "codex.model_attempt" },
                schema_version = 2_u32,
                diagnostics_available = record.diagnostics_available,
                clock_id = %record.clock_id,
                attempt_started_us = record.attempt_started_us,
                clock_uncertainty_us = 2_u64,
                dispatch_boundary = "client_transport_submission",
                turn_id = record.turn_id.as_deref(),
                generation_index = record.generation_index,
                generation_purpose = record.generation_purpose.as_deref(),
                generation_disposition = record.generation_disposition.as_deref(),
                relevant_state_fingerprint = record.relevant_state_fingerprint.as_deref(),
                sampling_request_id = %record.sampling_request_id,
                attempt_id = %record.attempt_id,
                retry_index = record.retry_index,
                retry_reason = record.retry_reason.as_str(),
                outcome = record.outcome.as_str(),
                request_kind = record.request_kind.as_str(),
                transport = MODEL_ATTEMPT_TRANSPORT,
                connection_reused = record.connection_reused,
                baseline_generation = record.baseline_generation,
                provider_baseline = record.provider_baseline.as_str(),
                previous_response_id_present = record.previous_response_id_present,
                local_projection_policy_active = record.local_projection_policy_active,
                fresh_response_id_established = record.fresh_response_id_established,
                provider = provider,
                model = model,
                input_token_count = record.input_tokens,
                cached_input_token_count = record.cached_input_tokens,
                uncached_input_token_count = record.uncached_input_tokens,
                response_id = record.response_id.as_deref(),
                output_token_count = record.output_tokens,
                reasoning_output_token_count = record.reasoning_output_tokens,
                total_token_count = record.total_tokens,
                tool_token_count = available.then_some(record.tool_token_count),
                wire_request_bytes = available.then_some(record.wire_request_bytes),
                logical_request_bytes = available.then_some(record.logical_request_bytes),
                base_instructions_bytes = available.then_some(record.base_instructions_bytes),
                tool_schemas_bytes = available.then_some(record.tool_schemas_bytes),
                conversation_history_bytes = available.then_some(record.conversation_history_bytes),
                current_input_bytes = available.then_some(record.current_input_bytes),
                repository_context_bytes = available.then_some(record.repository_context_bytes),
                skills_bytes = available.then_some(record.skills_bytes),
                other_injected_context_bytes = available.then_some(record.other_injected_context_bytes),
                envelope_overhead_bytes = available.then_some(record.envelope_overhead_bytes),
                reconciliation_residual_bytes = available.then_some(record.reconciliation_residual_bytes),
                prompt_token_accounting_basis = "full_logical_prompt",
                prompt_estimate_basis = "byte_div_4_image_budget_v1",
                tool_result_tokenizer_basis = "o200k_base_serialized_item_v1",
                tool_result_billing_basis = "unavailable",
                usage_basis = "provider_reported_request_totals",
                cached_input_basis = "provider_reported_request_subset_not_additive",
                tool_result_attribution = tool_result_attribution.inline.as_deref(),
                tool_result_attribution_chunks = tool_result_attribution.chunks,
                tool_result_attribution_items = tool_result_attribution.items,
                prompt_context_categories = prompt_context_categories.inline.as_deref(),
                prompt_context_categories_chunks = prompt_context_categories.chunks,
                prompt_context_categories_items = prompt_context_categories.items,
                prompt_category_estimated_tokens = available.then_some(prompt_category_estimated_tokens),
                relevance_proxy_basis = "producer_selected_context_plus_observed_tool_calls",
                producer_selected_context_tokens = available.then_some(record.producer_selected_context_tokens),
                producer_selected_context_density_bps = available.then_some(record.producer_selected_context_density_bps),
                observed_selected_tool_schema_tokens = available.then_some(record.observed_selected_tool_schema_tokens),
                operational_relevance_proxy_tokens = available.then_some(record.operational_relevance_proxy_tokens),
                operational_relevance_proxy_density_bps = available.then_some(record.operational_relevance_proxy_density_bps),
                tool_schema_breakdown = tool_schema_breakdown.inline.as_deref(),
                tool_schema_breakdown_chunks = tool_schema_breakdown.chunks,
                tool_schema_breakdown_items = tool_schema_breakdown.items,
                full_prompt_estimated_tokens = available.then_some(record.full_prompt_estimated_tokens),
                local_prompt_reconciliation_residual = available.then_some(local_prompt_reconciliation_residual),
                provider_prompt_reconciliation_residual = available.then_some(provider_prompt_reconciliation_residual).flatten(),
                fixed_prefix_reuse_eligible = available.then_some(record.fixed_prefix_reuse_eligible),
                logical_context_tokens = available.then_some(record.logical_context_tokens),
                active_component_bytes = available.then_some(record.active_component_bytes),
                local_constructed_bytes = available.then_some(record.local_constructed_bytes),
                local_reused_bytes = available.then_some(record.local_reused_bytes),
                local_component_reuse_count = available.then_some(record.local_component_reuse_count),
                request_construction_us = record.request_construction_us,
                queue_us = record.queue_us,
                connection_setup_us = record.connection_setup_us,
                transport_us = record.transport_us,
                dispatch_ready_us = record.dispatch_ready_us,
                stream_established_us = record.stream_established_us,
                first_provider_event_us = record.first_provider_event_us,
                first_model_output_us = record.first_model_output_us,
                first_actionable_output_us = record.first_actionable_output_us,
                first_visible_output_us = record.first_visible_output_us,
                stream_delivery_json = record.stream_delivery_json.as_deref(),
                completed_us = record.completed_us,
        );
    }

    /// Emits bounded component metadata. Text and filesystem provenance are
    /// intentionally absent; identities are opaque, versioned digests.
    pub fn model_context_component(&self, record: &ModelContextComponentTelemetry) {
        let kind = normalized_model_attempt_label(&record.kind);
        let semantic_id = normalized_context_component_semantic_id(&record.semantic_id);
        let content_hash = normalized_context_component_hash(&record.content_hash);
        let disposition = normalized_model_attempt_label(&record.disposition);
        tracing::event!(
            target: crate::targets::OTEL_LOG_ONLY_TARGET,
            tracing::Level::INFO,
            event.name = "codex.model_context_component",
            sampling_request_id = %record.sampling_request_id,
            attempt_id = %record.attempt_id,
            retry_index = record.retry_index,
            component_kind = kind,
            contract_version = record.contract_version,
            semantic_id = semantic_id,
            content_hash = content_hash,
            serialized_bytes = record.serialized_bytes,
            approx_tokens = record.approx_tokens,
            active = record.active,
            disposition = disposition,
            local_reused = record.local_reused,
            baseline_generation = record.baseline_generation,
            provider_baseline = record.provider_baseline.as_str(),
            previous_response_id_present = record.previous_response_id_present,
            local_projection_policy_active = record.local_projection_policy_active,
            fresh_response_id_established = record.fresh_response_id_established,
        );
    }
}
