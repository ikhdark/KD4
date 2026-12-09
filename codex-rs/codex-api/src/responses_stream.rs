use crate::common::ResponseEvent;
use crate::common::SafetyBuffering;
use crate::common::SafetyBufferingTreatment;
use crate::error::ApiError;
use crate::rate_limits::RateLimitEventBody;
use crate::rate_limits::parse_all_rate_limits;
use crate::rate_limits::rate_limit_snapshot_from_event;
use crate::safety_buffering::X_CODEX_SAFETY_BUFFERING_ENABLED_HEADER;
use crate::safety_buffering::X_CODEX_SAFETY_BUFFERING_FASTER_MODEL_HEADER;
use crate::safety_buffering::treatment_from_headers;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ModelVerification;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TurnModerationMetadataEvent;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use serde::Deserialize;
use serde_json::Value;
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::time::Instant;
use tracing::debug;
use tracing::trace;

pub(crate) const X_REASONING_INCLUDED_HEADER: &str = "x-reasoning-included";
pub(crate) const X_MODELS_ETAG_HEADER: &str = "x-models-etag";
pub const X_CODEX_TURN_STATE_HEADER: &str = "x-codex-turn-state";
pub(crate) const OPENAI_MODEL_HEADER: &str = "openai-model";
pub(crate) const REQUEST_ID_HEADER: &str = "x-request-id";
const TRUSTED_ACCESS_FOR_CYBER_VERIFICATION: &str = "trusted_access_for_cyber";

#[path = "response_lifecycle.rs"]
mod response_lifecycle;
pub(crate) use response_lifecycle::ConnectionResponseHistory;

/// Absolute protective ceiling for cumulative scoped receipt counts per response.
pub const MAX_SCOPED_RECEIPT_OUTPUT_TOKENS: u64 = 524_288;

#[derive(Clone, Copy, Debug)]
pub(crate) struct ScopedTokenReceiptLimit(u64);

impl Default for ScopedTokenReceiptLimit {
    fn default() -> Self {
        // Preserve the admission bound for requests with no known capability.
        Self(262_144)
    }
}

impl ScopedTokenReceiptLimit {
    pub(crate) fn for_request(model: Option<&str>, requested_max: Option<u64>) -> Self {
        let model_max = model
            .and_then(tiktoken_rs::model::get_model_limits)
            .map(|limits| limits.max_output_tokens as u64);
        let effective_max = model_max
            .into_iter()
            .chain(requested_max)
            .min()
            .unwrap_or_else(|| Self::default().0);
        Self(effective_max.min(MAX_SCOPED_RECEIPT_OUTPUT_TOKENS))
    }
}

/// Transport-independent metadata returned when a Responses stream is established.
#[derive(Debug, Clone)]
pub(crate) struct ResponsesStreamMetadata {
    pub(crate) ollama_single_summary: bool,
    pub(crate) scoped_receipt_limit: ScopedTokenReceiptLimit,
    rate_limit_snapshots: Vec<RateLimitSnapshot>,
    models_etag: Option<String>,
    server_model: Option<String>,
    reasoning_included: bool,
    upstream_request_id: Option<String>,
    safety_buffering_treatment: SafetyBufferingTreatment,
    turn_state: Option<String>,
}

impl Default for ResponsesStreamMetadata {
    fn default() -> Self {
        Self::from_headers(&HeaderMap::new())
    }
}

impl ResponsesStreamMetadata {
    pub(crate) fn from_headers(headers: &HeaderMap) -> Self {
        Self {
            ollama_single_summary: false,
            scoped_receipt_limit: ScopedTokenReceiptLimit::default(),
            rate_limit_snapshots: parse_all_rate_limits(headers),
            models_etag: header_string(headers, X_MODELS_ETAG_HEADER),
            server_model: header_string(headers, OPENAI_MODEL_HEADER),
            reasoning_included: headers
                .get(X_REASONING_INCLUDED_HEADER)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("true")),
            upstream_request_id: header_string(headers, REQUEST_ID_HEADER),
            safety_buffering_treatment: treatment_from_headers(headers).unwrap_or_default(),
            turn_state: header_string(headers, X_CODEX_TURN_STATE_HEADER),
        }
    }

    pub(crate) fn initial_events(&self) -> Vec<ResponseEvent> {
        self.initial_events_with_handshake_metadata(true)
    }

    pub(crate) fn reused_websocket_initial_events(&self) -> Vec<ResponseEvent> {
        self.initial_events_with_handshake_metadata(false)
    }

    fn initial_events_with_handshake_metadata(
        &self,
        include_handshake_metadata: bool,
    ) -> Vec<ResponseEvent> {
        let mut events = Vec::new();
        if let Some(model) = self.server_model.clone() {
            events.push(ResponseEvent::ServerModel(model));
        }
        if include_handshake_metadata {
            events.extend(
                self.rate_limit_snapshots
                    .iter()
                    .cloned()
                    .map(ResponseEvent::RateLimits),
            );
            if let Some(etag) = self.models_etag.clone() {
                events.push(ResponseEvent::ModelsEtag(etag));
            }
        }
        if self.reasoning_included {
            events.push(ResponseEvent::ServerReasoningIncluded(true));
        }
        events
    }

    pub(crate) fn apply_turn_state(&self, turn_state: Option<&OnceLock<String>>) {
        if let Some(turn_state) = turn_state
            && let Some(response_turn_state) = self.turn_state.clone()
        {
            let _ = turn_state.set(response_turn_state);
        }
    }

    pub(crate) fn upstream_request_id(&self) -> Option<&str> {
        self.upstream_request_id.as_deref()
    }

    pub(crate) fn reasoning_included(&self) -> bool {
        self.reasoning_included
    }

    pub(crate) fn models_etag_present(&self) -> bool {
        self.models_etag.is_some()
    }

    pub(crate) fn server_model_present(&self) -> bool {
        self.server_model.is_some()
    }
}

fn header_string(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// Stateful, transport-independent interpreter for Responses stream payloads.
pub(crate) struct ResponsesEventInterpreter {
    ollama_single_summary: bool,
    last_server_model: Option<String>,
    safety_buffering_treatment: SafetyBufferingTreatment,
    turn_state: Option<Arc<OnceLock<String>>>,
    events: Vec<ResponseEvent>,
    lifecycle: response_lifecycle::ResponseLifecycle,
    model_progress: bool,
    scoped_progress: ScopedTokenProgress,
    scoped_receipt_limit: ScopedTokenReceiptLimit,
    token_observation: TokenObservation,
}

#[derive(Deserialize, serde::Serialize)]
struct ScopedTokenReceipt {
    version: u64,
    response_id: String,
    evidence_ref: String,
    sequence: u64,
    scope: TokenScope,
    token_count: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope_counts: Option<[u64; 3]>,
}

#[derive(Clone, Copy, Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum TokenScope {
    Text,
    Reasoning,
    Tool,
    Complete,
}

impl TokenScope {
    fn index(self) -> Option<usize> {
        match self {
            Self::Text => Some(0),
            Self::Reasoning => Some(1),
            Self::Tool => Some(2),
            Self::Complete => None,
        }
    }
}

// Only contiguous packets for one admitted response and evidence reference
// can prove increasing progress or complete token coverage.
#[derive(Default)]
struct ScopedTokenProgress {
    evidence_ref: Option<String>,
    next_sequence: u64,
    total: u64,
    counts: [u64; 3],
}

impl ScopedTokenProgress {
    fn accepts(
        &self,
        packet: &ScopedTokenReceipt,
        owner: &str,
        completed: bool,
        limit: ScopedTokenReceiptLimit,
    ) -> bool {
        packet.response_id == owner
            && valid_receipt_identity(&packet.response_id)
            && valid_receipt_identity(&packet.evidence_ref)
            && packet.version == 1
            && packet.sequence == self.next_sequence
            && self.evidence_ref.as_deref().is_none_or(|reference| reference == packet.evidence_ref)
            && match packet.scope.index() {
                Some(_) => !completed
                    && packet.scope_counts.is_none()
                    && (1..=limit.0.saturating_sub(self.total)).contains(&packet.token_count),
                None => completed && packet.token_count == 0
                    && packet.scope_counts == Some(self.counts),
            }
    }

    fn record_progress(&mut self, packet: &ScopedTokenReceipt) -> bool {
        let Some(index) = packet.scope.index() else {
            return false;
        };
        self.evidence_ref.get_or_insert_with(|| packet.evidence_ref.clone());
        self.next_sequence += 1;
        self.total += packet.token_count;
        self.counts[index] += packet.token_count;
        true
    }
}

fn valid_receipt_identity(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

#[derive(Clone, Copy)]
struct TokenObservation {
    complete: bool,
    text_complete: bool,
    text_delta_bytes: u64,
    text_final_bytes: u64,
}

impl TokenObservation {
    fn stage(&mut self, event: &ResponsesStreamEvent<'_>) -> Option<u64> {
        let receipts = event.output_token_receipts();
        if event.kind == "response.output_text.delta"
            && let Some(delta) = event.delta.as_ref()
            && !delta.is_empty()
        {
            self.text_complete &= receipts.is_some();
            self.text_delta_bytes = self.text_delta_bytes.saturating_add(delta.len() as u64);
        }
        self.text_complete &= self.text_delta_bytes != u64::MAX;
        if event.kind.ends_with(".delta") && event.delta.as_ref().is_some_and(|s| !s.is_empty()) {
            self.complete &= receipts.is_some();
        }
        if event.kind == "response.output_item.added" {
            self.complete &= event.item.as_ref().and_then(|v| v.get("type"))
                .and_then(Value::as_str) == Some("message");
        }
        receipts
    }

    fn record_final_text(&mut self, item: &ResponseItem) {
        if let ResponseItem::Message { content, .. } = item {
            for part in content {
                if let ContentItem::OutputText { text } = part {
                    self.text_final_bytes = self.text_final_bytes.saturating_add(text.len() as u64);
                }
            }
            self.text_complete &= self.text_final_bytes != u64::MAX;
        }
    }

    fn populate_counts(self, observation: &mut crate::telemetry::ProviderObservation) {
        observation.text_token_receipts_complete =
            self.text_complete && self.text_delta_bytes == self.text_final_bytes;
        observation.token_receipts_complete =
            self.complete && observation.text_token_receipts_complete;
        observation.text_delta_bytes = self.text_delta_bytes;
        observation.text_final_bytes = self.text_final_bytes;
    }
}

impl ResponsesEventInterpreter {
    pub(crate) fn with_connection_history(mut self, history: ConnectionResponseHistory) -> Self {
        self.lifecycle = response_lifecycle::ResponseLifecycle::with_connection_history(history);
        self
    }

    pub(crate) fn into_connection_history(self) -> ConnectionResponseHistory {
        self.lifecycle.into_connection_history()
    }

    pub(crate) fn new(
        metadata: &ResponsesStreamMetadata,
        turn_state: Option<Arc<OnceLock<String>>>,
    ) -> Self {
        Self {
            last_server_model: metadata.server_model.clone(),
            ollama_single_summary: metadata.ollama_single_summary,
            safety_buffering_treatment: metadata.safety_buffering_treatment.clone(),
            turn_state,
            events: Vec::new(),
            lifecycle: response_lifecycle::ResponseLifecycle::default(),
            model_progress: false,
            scoped_progress: ScopedTokenProgress::default(),
            scoped_receipt_limit: metadata.scoped_receipt_limit,
            token_observation: TokenObservation {
                complete: true,
                text_complete: true,
                text_delta_bytes: 0,
                text_final_bytes: 0,
            },
        }
    }

    pub(crate) fn take_model_progress(&mut self) -> bool {
        std::mem::take(&mut self.model_progress)
    }

    pub(crate) fn process_payload(
        &mut self,
        payload: &str,
        observe: Option<impl FnOnce(crate::telemetry::ProviderObservation)>,
    ) -> Result<std::vec::Drain<'_, ResponseEvent>, ResponsesEventError> {
        self.process_payload_with_error_mapper(
            payload,
            Instant::now(),
            |_, _| None,
            observe.map(|observe| move |observation, _| observe(observation)),
            |_| {},
        )
    }

    pub(crate) fn admits_error_response_id(&self, id: &str) -> bool {
        self.lifecycle.owns_terminal_observation(Some(id))
    }

    /// Interpret a transport error envelope before default classification. Detect
    /// error frames even if their fields differ from the ordinary Responses schema.
    pub(crate) fn process_payload_with_error_mapper(
        &mut self,
        payload: &str,
        received_at: Instant,
        map_error: impl FnOnce(&Value, &Self) -> Option<ApiError>,
        observe: Option<impl FnOnce(crate::telemetry::ProviderObservation, bool)>,
        observe_frame_kind: impl FnOnce(Option<&str>),
    ) -> Result<std::vec::Drain<'_, ResponseEvent>, ResponsesEventError> {
        // Retain the allocation across frames, including when a previous frame
        // failed after interpreting metadata. Both transports drain in order.
        self.events.clear();
        self.model_progress = false;
        // Ordinary frames take one JSON pass and never use flattened-field buffering.
        // A rate-limit frame may contain fields incompatible with the ordinary shape,
        // so only failed deserialization needs a discriminator-only fallback.
        #[derive(Deserialize)]
        struct EventKindProbe<'a> {
            #[serde(rename = "type", borrow, default)]
            kind: Option<std::borrow::Cow<'a, str>>,
        }

        let event = serde_json::from_str::<ResponsesStreamEvent>(payload);
        let kind = match &event {
            Ok(event) => Some(event.kind.clone()),
            Err(_) => serde_json::from_str::<EventKindProbe<'_>>(payload)
                .ok()
                .and_then(|probe| probe.kind),
        };
        observe_frame_kind(kind.as_deref());
        if kind.as_deref() == Some("error") {
            let value: Value = serde_json::from_str(payload)?;
            if let Some(error) = map_error(&value, self) {
                return Err(ResponsesEventError::Api(error));
            }
            let error = value.get("error").unwrap_or(&value);
            return Err(ResponsesEventError::Api(provider_error(
                error,
                retry_after_from_json_headers(value.get("headers"), received_at),
                received_at,
            )));
        }
        // Unknown extensions may reuse field names with new types. Known events
        // remain strict, especially output items containing executable actions.
        if event.is_err() && kind.as_deref().is_some_and(|kind| !is_known_event(kind)) {
            return Ok(self.events.drain(..));
        }
        let is_rate_limit = kind.as_deref() == Some("codex.rate_limits");
        if is_rate_limit {
            let event: RateLimitStreamEvent = serde_json::from_str(payload)?;
            self.events.extend(
                rate_limit_snapshot_from_event(event.rate_limit).map(ResponseEvent::RateLimits),
            );
            return Ok(self.events.drain(..));
        }

        let mut event = event?;
        if event.kind.as_ref() == "responsesapi.websocket_timing"
            && !self.lifecycle.owns_server_timing_observation(&event)
        {
            return Ok(self.events.drain(..));
        }
        // Ollama's admitted single-summary dialect omits this index. Keep this
        // opt-in below trusted provider selection; generic Responses stays strict.
        if self.ollama_single_summary
            && event.summary_index.is_none()
            && matches!(
                event.kind.as_ref(),
                "response.reasoning_summary_text.delta" | "response.reasoning_summary_text.done"
            )
        {
            event.summary_index = Some(0);
        }

        // Stage metadata until the entire frame is admitted. A rejected frame
        // must not poison caller-owned OnceLock state or model/treatment caches.
        let response_turn_state = event.turn_state();
        let models_etag = event.models_etag();
        let updated_treatment = event.headers.as_ref().and_then(Value::as_object).and_then(|headers| {
            treatment_from_headers(&json_headers_to_http_headers(headers.iter().filter(|(name, _)| {
                name.eq_ignore_ascii_case(X_CODEX_SAFETY_BUFFERING_ENABLED_HEADER)
                    || name.eq_ignore_ascii_case(X_CODEX_SAFETY_BUFFERING_FASTER_MODEL_HEADER)
            })))
        });
        let updated_model = event
            .response_model()
            .filter(|model| self.last_server_model.as_deref() != Some(*model))
            .map(str::to_owned);
        // Failed/incomplete envelopes are admissible observations even though
        // conversion returns an error. Foreign terminal frames are not.
        let terminal_failure =
            matches!(event.kind.as_ref(), "response.failed" | "response.incomplete");
        let mut ownership_admitted = false;

        if let Some(response) = event.response.as_ref()
            && let Some(reported_model) = response.model.as_ref().and_then(Value::as_str)
        {
            let header_model = response.headers.as_ref().and_then(header_openai_model_value_from_json)
                .or_else(|| event.headers.as_ref().and_then(header_openai_model_value_from_json));
            tracing::info!(event.name = "codex.provider_reported_model",
                response_id = response.id.as_ref().and_then(|value| value.as_str()).unwrap_or_default(),
                reported_model, provenance = "response.model", header_model,
                "provider-reported identity; not an inferred reroute reason");
        }
        if let Some(model) = &updated_model {
            self.events
                .push(ResponseEvent::ServerModel(model.clone()));
        }
        if let Some(verifications) = event.model_verifications() {
            self.events
                .push(ResponseEvent::ModelVerifications(verifications));
        }
        if let Some(metadata) = event.turn_moderation_metadata() {
            self.events
                .push(ResponseEvent::TurnModerationMetadata(metadata));
        }
        if let Some(buffering) = event.safety_buffering(
            updated_treatment.as_ref().unwrap_or(&self.safety_buffering_treatment),
        ) {
            self.events.push(ResponseEvent::SafetyBuffering(buffering));
        }
        let terminal_completion = event.kind == "response.completed";
        let completion_usage = if terminal_completion {
            parse_usage(event.response.as_mut().and_then(|response| response.usage.take()))
        } else {
            None
        };
        let owned_completion_id = event.response.as_ref()
            .and_then(|response| response.id.as_ref())
            .and_then(Value::as_str)
            .filter(|id| terminal_completion && self.lifecycle.owns_terminal_observation(Some(id)));
        let rejected_completion_usage = owned_completion_id.and_then(|id| {
            completion_usage.clone().map(|usage| (Some(id.to_owned()), usage))
        });
        let rejected_completion_diagnostics_owned = owned_completion_id.is_some_and(|id| {
            !id.is_empty() && event.response_id.as_deref().is_none_or(|outer| outer == id)
        });
        let raw_scoped_receipt = event.token_receipt.filter(|_| {
            matches!(event.kind.as_ref(), "response.in_progress" | "response.completed")
        });
        let scoped_token_receipt = raw_scoped_receipt
            .zip(self.lifecycle.scoped_receipt_owner(&event))
            .filter(|(raw, _)| raw.get().len() <= 4096)
            .and_then(|(raw, owner)| {
                let packet = serde_json::from_str::<ScopedTokenReceipt>(raw.get()).ok()?;
                self.scoped_progress
                    .accepts(
                        &packet,
                        owner,
                        terminal_completion,
                        self.scoped_receipt_limit,
                    )
                    .then_some(packet)
            });
        let scoped_token_receipt_invalid =
            raw_scoped_receipt.is_some() && scoped_token_receipt.is_none();
        let mut token_observation = observe.is_some().then(|| self.token_observation);
        let provider_observation = token_observation.as_mut().and_then(|tokens| {
            let token_receipts = tokens.stage(&event);
            let mut observation = event.provider_observation(
                self.events.iter().any(|event| matches!(event, ResponseEvent::SafetyBuffering(_))),
                token_receipts,
            )?;
            observation.reported_output_tokens = completion_usage.as_ref().and_then(|usage| {
                let coverage = usage.coverage.as_ref()?;
                (coverage.output_tokens == 1 && coverage.reasoning_output_tokens == 1
                    && coverage.invalid_receipts == 0 && !coverage.saturated
                    && (usage.reasoning_output_tokens == 0 || scoped_token_receipt.is_some()))
                    .then(|| u64::try_from(usage.output_tokens).ok()).flatten()
            });
            observation.reported_reasoning_tokens = completion_usage.as_ref().and_then(|usage| {
                let coverage = usage.coverage.as_ref()?;
                (coverage.reasoning_output_tokens == 1 && coverage.invalid_receipts == 0
                    && !coverage.saturated).then(|| u64::try_from(usage.reasoning_output_tokens).ok()).flatten()
            });
            Some(observation)
        });
        // Only the nested ID can establish request ownership. A top-level ID
        // may label telemetry, but it cannot prove response creation.
        let created_with_response_id = provider_observation.as_ref().is_some_and(|observation| {
            observation.phase == "created"
                && observation.response_id.as_deref().is_some_and(|id| {
                    event.response.as_ref().and_then(|response| response.id.as_ref())
                        .and_then(Value::as_str) == Some(id)
                })
        });
        let compaction_progress = self.lifecycle.owns_compaction_progress(&event);
        let interpreted = self
            .lifecycle
            .process(event, payload.len(), completion_usage, received_at, &mut ownership_admitted);
        let rejected_completion_usage =
            (ownership_admitted && rejected_completion_diagnostics_owned)
                .then_some(rejected_completion_usage)
                .flatten();
        let interpreted = interpreted.map_err(|error| match (error, rejected_completion_usage) {
                (ResponsesEventError::Api(source), Some((response_id, usage))) => {
                    ResponsesEventError::Api(ApiError::TerminalResponse {
                        source: Box::new(source),
                        response_id,
                        token_usage: Some(usage),
                    })
                }
                (error, _) => error,
            });
        let scoped_progress = interpreted.is_ok()
            && scoped_token_receipt.as_ref()
                .is_some_and(|packet| self.scoped_progress.record_progress(packet));
        let admitted = interpreted.is_ok() || (terminal_failure && ownership_admitted);
        let final_item = match &interpreted {
            Ok(Some(ResponseEvent::OutputItemDone(item))) => Some(item),
            _ => None,
        };
        if admitted && let Some(mut tokens) = token_observation {
            // Lifecycle returns no item for a legal replay. Only new final text
            // contributes, and callbacks read the same counters we retain.
            if let Some(item) = final_item {
                tokens.record_final_text(item);
            }
            self.token_observation = tokens;
        }
        if let (Some(observe), Some(mut observation)) = (observe, provider_observation) {
            self.token_observation.populate_counts(&mut observation);
            if admitted {
                observation.scoped_token_receipt =
                    scoped_token_receipt.and_then(|packet| serde_json::to_value(packet).ok());
                observation.scoped_token_receipt_invalid = scoped_token_receipt_invalid;
                if observation.phase != "reasoning_finished" || final_item.is_some() {
                    observe(observation, created_with_response_id);
                } else if observation.safety_buffering {
                    // Keep orthogonal metadata without reporting the replayed item again.
                    observation.phase = "safety_buffering";
                    observe(observation, false);
                }
            } else if ownership_admitted && rejected_completion_diagnostics_owned {
                observation.phase = "completed_rejected";
                observe(observation, false);
            }
        }
        if admitted {
            if let Some(response_turn_state) = response_turn_state
                && let Some(turn_state) = self.turn_state.as_deref()
            {
                let _ = turn_state.set(response_turn_state);
            }
            if let Some(treatment) = updated_treatment {
                self.safety_buffering_treatment = treatment;
            }
            if let Some(model) = updated_model {
                self.last_server_model = Some(model);
            }
        }
        let interpreted = interpreted?;
        self.model_progress = compaction_progress || scoped_progress;
        if let Some(etag) = models_etag {
            self.events.push(ResponseEvent::ModelsEtag(etag));
        }
        if let Some(event) = interpreted {
            self.events.push(event);
        }
        Ok(self.events.drain(..))
    }
}

#[derive(Debug)]
pub(crate) enum ResponsesEventError {
    Parse(serde_json::Error),
    Api(ApiError),
}

impl From<serde_json::Error> for ResponsesEventError {
    fn from(error: serde_json::Error) -> Self {
        Self::Parse(error)
    }
}

#[derive(Debug, Deserialize)]
struct Error {
    code: Option<String>,
    message: Option<String>,
}

#[derive(Deserialize, Debug)]
pub(crate) struct ResponsesStreamEvent<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    headers: Option<Value>,
    metadata: Option<Value>,
    response: Option<ResponseEnvelope>,
    response_id: Option<String>,
    item: Option<Value>,
    item_id: Option<String>,
    call_id: Option<String>,
    delta: Option<String>,
    text: Option<String>,
    refusal: Option<String>,
    summary_index: Option<i64>,
    content_index: Option<i64>,
    output_index: Option<u64>,
    safety_buffering: Option<Value>,
    /// Server timing extension carried by `responsesapi.websocket_timing` frames.
    timing_metrics: Option<Value>,
    #[serde(borrow)]
    logprobs: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow)]
    token_receipt: Option<&'a serde_json::value::RawValue>,
}

// Terminal snapshots, when supplied, must agree with admitted ordered items.
#[derive(Debug, Deserialize)]
struct ResponseEnvelope {
    id: Option<Value>,
    created_at: Option<Value>,
    completed_at: Option<Value>,
    service_tier: Option<Value>,
    prompt_cache_diagnostics: Option<Value>,
    input_transformations: Option<Value>,
    reasoning: Option<Value>,
    model: Option<Value>,
    usage: Option<Value>,
    end_turn: Option<Value>,
    error: Option<Value>,
    incomplete_details: Option<Value>,
    output: Option<Value>,
    headers: Option<Value>,
}

fn reasoning_input_observation(response: &ResponseEnvelope) -> Value {
    const MAX_TRANSFORMATIONS: usize = 128;
    let label = |value: &Value, limit: usize| {
        value.as_str().is_some_and(|value| {
            !value.is_empty() && value.len() <= limit && value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
            })
        })
    };
    let context = match response.reasoning.as_ref() {
        Some(reasoning) if !reasoning.is_object() => serde_json::json!({"status":"malformed"}),
        Some(reasoning) if reasoning.get("context").is_some_and(|value| label(value, 64)) =>
            serde_json::json!({"status":"reported","value":reasoning["context"]}),
        Some(reasoning) if reasoning.get("context").is_some_and(|value| !value.is_null()) =>
            serde_json::json!({"status":"malformed"}),
        _ => serde_json::json!({"status":"unavailable"}),
    };
    let transformations = match response.input_transformations.as_ref() {
        None => serde_json::json!({"status":"unavailable"}),
        Some(Value::Array(rows)) => {
            let mut observations = Vec::new();
            for row in rows.iter().take(MAX_TRANSFORMATIONS) {
                if !label(&row["id"], 256) || !label(&row["action"], 64)
                    || !label(&row["reason"], 64) || !label(&row["type"], 64)
                {
                    return serde_json::json!({
                        "effective_context":context,"transformations":{"status":"malformed"}
                    });
                }
                observations.push(serde_json::json!({
                    "id":row["id"],"action":row["action"],"reason":row["reason"],"type":row["type"]
                }));
            }
            let status = if rows.len() > MAX_TRANSFORMATIONS { "truncated" } else { "reported" };
            serde_json::json!({"status":status,"items":observations})
        }
        Some(_) => serde_json::json!({"status":"malformed"}),
    };
    serde_json::json!({"effective_context":context,"transformations":transformations})
}

/// Project provider event names into a fixed diagnostic vocabulary. Unknown
/// extension types can contain arbitrary content; never retain them verbatim.
pub(crate) fn diagnostic_event_kind(kind: &str) -> &str {
    if is_known_event(kind)
        || matches!(kind, "message" | "response.queued" | "responsesapi.websocket_timing")
    {
        kind
    } else {
        "unknown"
    }
}

fn is_known_event(kind: &str) -> bool {
    matches!(
        kind,
        "error"
            | "codex.rate_limits"
            | "response.metadata"
            | "codex.response.metadata"
            | "response.created"
            | "response.in_progress"
            | "response.compaction.compacting"
            | "response.failed"
            | "response.incomplete"
            | "response.completed"
            | "response.output_item.done"
            | "response.output_item.added"
            | "response.output_text.delta"
            | "response.refusal.delta"
            | "response.refusal.done"
            | "response.custom_tool_call_input.delta"
            | "response.function_call_arguments.delta"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_summary_text.done"
            | "response.reasoning_text.delta"
            | "response.reasoning_summary_part.added"
    )
}

pub(crate) fn decode_diagnostic(context: &str, error: &serde_json::Error) -> String {
    format!(
        "{context}: {:?} at line {} column {}",
        error.classify(),
        error.line(),
        error.column()
    )
}


/// Server-reported timing (`timing_metrics` of `responsesapi.websocket_timing`).
/// Keeps only finite numbers, booleans and short labels under safe names, so the
/// receipt stays content-free and bounded; a malformed extension never rejects the
/// response. Field names are the provider's own (for example `engine_service_total_ms`).
const SERVER_TIMING_MAX_FIELDS: usize = 32;

fn parse_server_timing_metrics(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let safe = |text: &str, extra: &[u8]| {
        !text.is_empty() && text.len() <= 64
            && text.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || extra.contains(&byte))
    };
    let mut result = serde_json::Map::new();
    for (name, value) in object {
        if result.len() == SERVER_TIMING_MAX_FIELDS {
            break;
        }
        let keep = safe(name, &[]) && match value {
            Value::Number(number) => number.as_f64().is_some_and(f64::is_finite),
            Value::Bool(_) => true,
            Value::String(label) => safe(label, b"-."),
            _ => false,
        };
        if keep {
            result.insert(name.clone(), value.clone());
        }
    }
    (!result.is_empty()).then_some(Value::Object(result))
}

/// Retain only content-free diagnostic fields. Malformed extensions must not
/// reject an otherwise valid model response or invalidate unrelated measurements.
fn parse_prompt_cache_diagnostics(value: &Value) -> Option<Value> {
    let object = value.as_object()?;
    let label = |value: &Value| {
        value.as_str().is_some_and(|label| {
            !label.is_empty() && label.len() <= 128
                && label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        })
    };
    let kind = object.get("type").filter(|value| label(value))?;
    let mut result = serde_json::Map::new();
    result.insert("type".to_owned(), kind.clone());
    if let Some(reason) = object.get("reason").filter(|value| !value.is_null()) {
        if !label(reason) {
            return None;
        }
        result.insert("reason".to_owned(), reason.clone());
    }
    for name in ["cache_missed_tokens", "comparison_reusable_tokens"] {
        if let Some(value) = object.get(name).filter(|value| !value.is_null()) {
            value.as_i64().filter(|count| *count >= 0)?;
            result.insert(name.to_owned(), value.clone());
        }
    }
    if kind.as_str() == Some("cache_miss")
        && (!result.contains_key("reason") || !result.contains_key("cache_missed_tokens"))
    {
        return None;
    }
    Some(Value::Object(result))
}

fn parse_usage(value: Option<Value>) -> Option<TokenUsage> {
    use codex_protocol::protocol::TokenUsageCoverage;
    let value = value?;
    if value.is_null() {
        return None;
    }
    let Some(object) = value.as_object() else {
        return Some(TokenUsage {
            coverage: Some(TokenUsageCoverage {
                receipts: 1,
                invalid_receipts: 1,
                reported_receipts: Some(1),
                ..Default::default()
            }),
            ..Default::default()
        });
    };
    let mut invalid = false;
    let mut count = |value: Option<&Value>| {
        let parsed = value.and_then(Value::as_i64).filter(|value| *value >= 0);
        invalid |= value.is_some_and(|value| !value.is_null()) && parsed.is_none();
        parsed
    };
    let input = count(object.get("input_tokens"));
    let output = count(object.get("output_tokens"));
    let total = count(object.get("total_tokens"));
    let cached = count(
        object
            .get("input_tokens_details")
            .and_then(|v| v.get("cached_tokens")),
    );
    let cache_write = count(
        object
            .get("input_tokens_details")
            .and_then(|v| v.get("cache_write_tokens")),
    );
    let reasoning = count(
        object
            .get("output_tokens_details")
            .and_then(|v| v.get("reasoning_tokens")),
    );
    invalid |= ["input_tokens_details", "output_tokens_details"]
        .into_iter()
        .any(|key| {
            object
                .get(key)
                .is_some_and(|value| !value.is_null() && !value.is_object())
        });
    invalid |= input
        .zip(cached)
        .is_some_and(|(input, cached)| cached > input);
    invalid |= input
        .zip(cache_write)
        .is_some_and(|(input, write)| write > input);
    invalid |= output
        .zip(reasoning)
        .is_some_and(|(output, reasoning)| reasoning > output);
    invalid |= input
        .zip(cached)
        .zip(cache_write)
        .is_some_and(|((input, cached), write)| {
            cached.checked_add(write).is_none_or(|sum| sum > input)
        });
    invalid |= total.is_some_and(|total| {
        [input, output, cached, cache_write, reasoning]
            .into_iter()
            .flatten()
            .any(|component| component > total)
            || input.zip(output).is_some_and(|(input, output)| {
                input.checked_add(output).is_none_or(|sum| sum != total)
            })
    });
    Some(TokenUsage {
        input_tokens: input.unwrap_or(0),
        cached_input_tokens: cached.unwrap_or(0),
        output_tokens: output.unwrap_or(0),
        reasoning_output_tokens: reasoning.unwrap_or(0),
        total_tokens: total.unwrap_or(0),
        coverage: Some(TokenUsageCoverage {
            receipts: 1,
            input_tokens: u64::from(input.is_some()),
            reported_receipts: Some(1),
            cache_write_input_tokens: cache_write.unwrap_or(0),
            cache_write_receipts: u64::from(cache_write.is_some()),
            cached_input_tokens: u64::from(cached.is_some()),
            output_tokens: u64::from(output.is_some()),
            reasoning_output_tokens: u64::from(reasoning.is_some()),
            total_tokens: u64::from(total.is_some()),
            invalid_receipts: u64::from(invalid),
            saturated: false,
        }),
        interval_coverage: None,
    })
}

/// Stable error fields are independent of optional provider metadata. HTTP
/// adapters keep their status-based fallback when both code and type are unknown.
pub(crate) fn classify_provider_error(value: &Value, allow_generic: bool) -> Option<ApiError> {
    classify_provider_error_with_retry_after(value, None, Instant::now(), allow_generic)
}

fn retry_after_from_json_headers(
    value: Option<&Value>,
    received_at: Instant,
) -> Option<codex_http_client::RetryAfter> {
    let headers = value?.as_object()?;
    let headers = json_headers_to_http_headers(headers.iter().filter(|(name, _)| {
        name.eq_ignore_ascii_case("retry-after") || name.eq_ignore_ascii_case("retry-after-ms")
    }));
    codex_http_client::RetryAfter::from_headers_at(&headers, received_at)
}

fn classify_provider_error_with_retry_after(
    value: &Value,
    envelope_advice: Option<codex_http_client::RetryAfter>,
    received_at: Instant,
    allow_generic: bool,
) -> Option<ApiError> {
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // Most specific valid headers win: error > response > event > message.
    let retry_after =
        retry_after_from_json_headers(value.get("headers"), received_at).or(envelope_advice);
    // A provider-specific code can refine a stable type without being known to
    // this client. Prefer recognized codes, but do not let an unknown one hide
    // a recognized type (for example server_error).
    [value.get("code"), value.get("type")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find_map(|code| {
            Some(match code {
                "context_length_exceeded" => ApiError::ContextWindowExceeded,
                "insufficient_quota" | "quota_exceeded" | "billing_hard_limit_reached"
                | "credit_balance_exhausted" | "organization_spend_limit_exceeded"
                | "project_spend_limit_exceeded" | "organization_usage_limit_exceeded" => {
                    ApiError::QuotaExceeded
                }
                "usage_not_included" => ApiError::UsageNotIncluded,
                "cyber_policy" => ApiError::CyberPolicy {
                    message: cyber_policy_message(Some(message.to_owned())),
                },
                "server_is_overloaded" | "slow_down" | "rate_limit_exceeded" => {
                    let delay = try_parse_retry_after(&Error {
                        code: Some(code.to_owned()),
                        message: Some(message.to_owned()),
                    });
                    ApiError::ServerOverloaded {
                        retry_after: retry_after.or_else(|| {
                            delay.map(|delay| {
                                codex_http_client::RetryAfter::from_delay_at(delay, received_at)
                            })
                        }),
                    }
                }
                "server_error" | "internal_server_error" => {
                    let delay = try_parse_retry_after(&Error {
                        code: Some(code.to_owned()),
                        message: Some(message.to_owned()),
                    });
                    ApiError::Retryable {
                        message: message.to_owned(),
                        delay: retry_after.or_else(|| {
                            delay.map(|delay| {
                                codex_http_client::RetryAfter::from_delay_at(delay, received_at)
                            })
                        }),
                    }
                }
                "invalid_request_error" if !allow_generic => return None,
                "invalid_request_error"
                | "invalid_prompt"
                | "bio_policy"
                | "content_policy_violation"
                | "invalid_image"
                | "invalid_image_format"
                | "invalid_base64_image"
                | "invalid_image_url"
                | "image_too_large"
                | "image_too_small"
                | "image_parse_error"
                | "image_content_policy_violation"
                | "invalid_image_mode"
                | "image_file_too_large"
                | "unsupported_image_media_type"
                | "empty_image_file"
                | "image_file_not_found" => ApiError::InvalidRequest {
                    message: message.to_owned(),
                },
                _ => return None,
            })
        })
}

fn provider_error(
    value: &Value,
    envelope_advice: Option<codex_http_client::RetryAfter>,
    received_at: Instant,
) -> ApiError {
    classify_provider_error_with_retry_after(value, envelope_advice, received_at, /*allow_generic*/ true).unwrap_or_else(|| ApiError::ProviderFailure {
        code: value.get("code").and_then(Value::as_str).map(str::to_owned),
        message: value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Unrecognized provider failure")
            .to_owned(),
    })
}

/// Rate-limit frames only.
///
/// `#[serde(flatten)]` forces serde to buffer every unmatched key of the enclosing object
/// into owned `Content` values. Keeping it on this dedicated struct means ordinary stream
/// frames, which vastly outnumber rate-limit frames, deserialize through the direct struct
/// visitor instead of paying that buffering per delta.
#[derive(Deserialize, Debug)]
pub(crate) struct RateLimitStreamEvent {
    #[serde(flatten)]
    rate_limit: RateLimitEventBody,
}

impl ResponsesStreamEvent<'_> {
    fn output_token_receipts(&self) -> Option<u64> {
        if self.kind != "response.output_text.delta" {
            return None;
        }
        #[derive(Deserialize)]
        struct Token<'a> {
            #[serde(borrow)]
            token: Cow<'a, str>,
            logprob: f64,
        }
        struct ReceiptVisitor<'a>(&'a str);

        impl<'de> serde::de::Visitor<'de> for ReceiptVisitor<'_> {
            type Value = u64;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a bounded sequence of tokens that matches the text delta")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut entries: A,
            ) -> Result<Self::Value, A::Error> {
                use serde::de::Error as _;

                const MAX_LOGPROB_RECEIPTS: u64 = 262_144;
                let mut remaining = self.0;
                let mut count = 0;
                while count < MAX_LOGPROB_RECEIPTS {
                    let Some(token) = entries.next_element::<Token<'de>>()? else {
                        break;
                    };
                    if token.token.is_empty() || !token.logprob.is_finite() {
                        return Err(A::Error::custom("invalid token receipt"));
                    }
                    remaining = remaining
                        .strip_prefix(token.token.as_ref())
                        .ok_or_else(|| A::Error::custom("token receipt does not match text delta"))?;
                    count += 1;
                }
                if count == MAX_LOGPROB_RECEIPTS
                    && entries.next_element::<serde::de::IgnoredAny>()?.is_some()
                {
                    return Err(A::Error::custom("too many token receipts"));
                }
                if count == 0 || !remaining.is_empty() {
                    return Err(A::Error::custom("token receipts do not cover text delta"));
                }
                Ok(count)
            }
        }

        // Malformed optional metadata never rejects text. Check each entry without retaining
        // a vector; the carrier separately bounds bytes (including any single escaped token).
        let mut deserializer = serde_json::Deserializer::from_str(self.logprobs?.get());
        let count = serde::Deserializer::deserialize_seq(
            &mut deserializer,
            ReceiptVisitor(self.delta.as_deref()?),
        )
        .ok()?;
        deserializer.end().ok()?;
        Some(count)
    }

    fn provider_observation(&self, safety_buffering: bool, token_receipts: Option<u64>) -> Option<crate::telemetry::ProviderObservation> {
        // Default streams keep control-only callbacks. Token metadata opts into
        // one content-free receipt callback per admitted batch, before queues.
        let phase = match self.kind.as_ref() {
            "response.in_progress" if self.token_receipt.is_some() => "scoped_output_tokens",
            "response.output_text.delta" if token_receipts.is_some() => "output_tokens",
            "response.created" => "created",
            "response.queued" => "queued",
            "response.in_progress" => "in_progress",
            "response.completed" => "completed",
            "response.failed" => "failed",
            "response.incomplete" => "incomplete",
            "response.output_item.added" if self.item.as_ref().and_then(|v| v.get("type"))
                .and_then(Value::as_str) == Some("reasoning") => "reasoning_started",
            "response.output_item.done" if self.item.as_ref().and_then(|v| v.get("type"))
                .and_then(Value::as_str) == Some("reasoning") => "reasoning_finished",
            "responsesapi.websocket_timing" => "server_timing",
            _ if safety_buffering => "safety_buffering",
            _ => return None,
        };
        let response = self.response.as_ref();
        let raw_id = response.and_then(|v| v.id.as_ref()).and_then(Value::as_str)
            .or(self.response_id.as_deref());
        let response_id = raw_id.filter(|id| !id.is_empty() && id.len() <= 256
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')));
        let timestamp = |value: Option<&Value>| value.and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0 && *v < 9_007_199_254_740_992.0);
        let created = response.and_then(|v| v.created_at.as_ref());
        let completed = response.and_then(|v| v.completed_at.as_ref());
        let created_at = timestamp(created);
        let completed_at = timestamp(completed);
        let raw_tier = response
            .and_then(|response| response.service_tier.as_ref())
            .filter(|tier| !tier.is_null());
        let response_service_tier = raw_tier.and_then(Value::as_str).filter(|tier| {
            !tier.is_empty()
                && tier.len() <= 64
                && tier.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
                })
        });
        let raw_diagnostics = response.filter(|_| phase == "completed")
            .and_then(|response| response.prompt_cache_diagnostics.as_ref())
            .filter(|value| !value.is_null());
        let prompt_cache_diagnostics = raw_diagnostics.and_then(parse_prompt_cache_diagnostics);
        let server_timing = self.timing_metrics.as_ref()
            .filter(|_| phase == "server_timing")
            .and_then(parse_server_timing_metrics);
        Some(crate::telemetry::ProviderObservation {
            // A timing frame without usable metrics stays explicit rather than absent.
            server_timing_invalid: phase == "server_timing" && server_timing.is_none(),
            server_timing,
            phase, response_id: response_id.map(str::to_owned), created_at, completed_at,
            response_service_tier: response_service_tier.map(str::to_owned),
            response_service_tier_invalid: raw_tier.is_some() && response_service_tier.is_none(),
            prompt_cache_diagnostics_invalid: raw_diagnostics.is_some()
                && prompt_cache_diagnostics.is_none(),
            prompt_cache_diagnostics,
            reasoning_input: response
                .filter(|_| phase == "completed" && response_id.is_some())
                .map(reasoning_input_observation),
            safety_buffering,
            output_token_receipts: token_receipts,
            token_receipts_complete: false,
            reported_output_tokens: None,
            scoped_token_receipt: None,
            scoped_token_receipt_invalid: false,
            reported_reasoning_tokens: None,
            text_token_receipts_complete: false,
            text_delta_bytes: 0,
            text_final_bytes: 0,
            invalid_source_fields: raw_id.is_some() && response_id.is_none()
                || response.and_then(|v| v.id.as_ref()).is_some_and(|v| !v.is_null() && !v.is_string())
                || created.is_some_and(|v| !v.is_null()) && created_at.is_none()
                || completed.is_some_and(|v| !v.is_null()) && completed_at.is_none(),
        })
    }

    pub(crate) fn kind(&self) -> &str {
        &self.kind
    }

    pub(crate) fn response_model(&self) -> Option<&str> {
        self.response
            .as_ref()
            .and_then(|response| response.headers.as_ref())
            .and_then(header_openai_model_value_from_json)
            .or_else(|| {
                self.headers
                    .as_ref()
                    .and_then(header_openai_model_value_from_json)
            })
    }

    fn turn_state(&self) -> Option<String> {
        (self.kind() == "response.metadata")
            .then(|| {
                self.headers
                    .as_ref()
                    .and_then(header_turn_state_value_from_json)
            })
            .flatten()
    }

    fn models_etag(&self) -> Option<String> {
        if !matches!(self.kind(), "response.metadata" | "codex.response.metadata") {
            return None;
        }
        self.headers.as_ref()?.as_object()?.iter().find_map(|(name, value)| {
            name.eq_ignore_ascii_case(X_MODELS_ETAG_HEADER)
                .then(|| json_value_as_string(value).map(str::to_owned))
                .flatten()
        })
    }

    pub(crate) fn model_verifications(&self) -> Option<Vec<ModelVerification>> {
        (self.kind() == "response.metadata")
            .then(|| {
                self.metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("openai_verification_recommendation"))
                    .and_then(model_verifications_from_json_value)
            })
            .flatten()
    }

    fn turn_moderation_metadata(&self) -> Option<TurnModerationMetadataEvent> {
        (self.kind() == "response.metadata")
            .then(|| {
                self.metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("openai_chatgpt_moderation_metadata"))
                    .cloned()
                    .map(|metadata| TurnModerationMetadataEvent { metadata })
            })
            .flatten()
    }

    pub(crate) fn safety_buffering(
        &self,
        treatment: &SafetyBufferingTreatment,
    ) -> Option<SafetyBuffering> {
        let value = self.safety_buffering.as_ref()?;
        let retry_model_present = value.as_object()?.contains_key("retry_model");
        let mut buffering = SafetyBuffering::deserialize(value).ok()?;
        buffering.show_buffering_ui = true;
        if !retry_model_present {
            buffering.faster_model.clone_from(&treatment.faster_model);
        }
        Some(buffering)
    }
}

fn header_openai_model_value_from_json(value: &Value) -> Option<&str> {
    value.as_object()?.iter().find_map(|(name, value)| {
        (name.eq_ignore_ascii_case(OPENAI_MODEL_HEADER)
            || name.eq_ignore_ascii_case("x-openai-model"))
        .then(|| json_value_as_string(value))
        .flatten()
    })
}

fn header_turn_state_value_from_json(value: &Value) -> Option<String> {
    value.as_object()?.iter().find_map(|(name, value)| {
        name.eq_ignore_ascii_case(X_CODEX_TURN_STATE_HEADER)
            .then(|| json_value_as_string(value).map(str::to_owned))
            .flatten()
    })
}

fn model_verifications_from_json_value(value: &Value) -> Option<Vec<ModelVerification>> {
    let verifications = value
        .as_array()
        .map(|items| {
            let mut verifications = Vec::new();
            for verification in items
                .iter()
                .filter_map(Value::as_str)
                .filter_map(parse_model_verification)
            {
                if !verifications.contains(&verification) {
                    verifications.push(verification);
                }
            }
            verifications
        })
        .unwrap_or_default();
    (!verifications.is_empty()).then_some(verifications)
}

fn parse_model_verification(value: &str) -> Option<ModelVerification> {
    match value {
        TRUSTED_ACCESS_FOR_CYBER_VERIFICATION => Some(ModelVerification::TrustedAccessForCyber),
        _ => None,
    }
}

fn json_value_as_string(value: &Value) -> Option<&str> {
    match value {
        Value::String(value) => Some(value.as_str()),
        Value::Array(items) => items.first().and_then(json_value_as_string),
        _ => None,
    }
}

fn process_responses_event(
    event: ResponsesStreamEvent<'_>,
    completion_usage: Option<TokenUsage>,
    received_at: Instant,
) -> Result<Option<ResponseEvent>, ResponsesEventError> {
    match event.kind.as_ref() {
        "response.output_item.done" => {
            let item = parse_required_response_item("response.output_item.done", event.item)?;
            return Ok(Some(ResponseEvent::OutputItemDone(item)));
        }
        "response.output_text.delta" | "response.refusal.delta" => {
            if let Some(delta) = event.delta {
                return Ok(Some(ResponseEvent::OutputTextDelta(delta)));
            }
        }
        "response.custom_tool_call_input.delta" | "response.function_call_arguments.delta" => {
            if let (Some(delta), Some(item_id)) =
                (event.delta, event.item_id.or_else(|| event.call_id.clone()))
            {
                return Ok(Some(ResponseEvent::ToolCallInputDelta {
                    item_id,
                    call_id: event.call_id,
                    delta,
                }));
            }
        }
        "response.reasoning_summary_text.delta" => {
            if let (Some(delta), Some(summary_index)) = (event.delta, event.summary_index) {
                return Ok(Some(ResponseEvent::ReasoningSummaryDelta {
                    delta,
                    summary_index,
                }));
            }
        }
        "response.reasoning_summary_text.done" => {
            if let (Some(item_id), Some(text), Some(summary_index)) =
                (event.item_id, event.text, event.summary_index)
            {
                return Ok(Some(ResponseEvent::ReasoningSummaryDone {
                    item_id,
                    text,
                    summary_index,
                }));
            }
        }
        "response.reasoning_text.delta" => {
            if let (Some(delta), Some(content_index)) = (event.delta, event.content_index) {
                return Ok(Some(ResponseEvent::ReasoningContentDelta {
                    delta,
                    content_index,
                }));
            }
        }
        "response.created" => {
            if event.response.is_some() {
                return Ok(Some(ResponseEvent::Created {}));
            }
        }
        "response.failed" => {
            let envelope_advice = retry_after_from_json_headers(
                event.response.as_ref().and_then(|response| response.headers.as_ref()),
                received_at,
            ).or_else(|| retry_after_from_json_headers(event.headers.as_ref(), received_at));
            let response = event.response;
            let response_id = response
                .as_ref()
                .and_then(|response| response.id.as_ref())
                .and_then(Value::as_str)
                .map(str::to_owned);
            let error = provider_error(
                response
                    .as_ref()
                    .and_then(|response| response.error.as_ref())
                    .unwrap_or(&Value::Null),
                envelope_advice,
                received_at,
            );
            let token_usage = parse_usage(response.and_then(|response| response.usage));
            return Err(ResponsesEventError::Api(
                if response_id.is_some() || token_usage.is_some() {
                    ApiError::TerminalResponse {
                        source: Box::new(error),
                        response_id,
                        token_usage,
                    }
                } else {
                    error
                },
            ));
        }
        "response.incomplete" => {
            let response = event.response;
            let reason = response
                .as_ref()
                .and_then(|response| response.incomplete_details.as_ref())
                .and_then(|details| details.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_owned();
            let response_id = response
                .as_ref()
                .and_then(|response| response.id.as_ref())
                .and_then(Value::as_str)
                .map(str::to_owned);
            let token_usage = parse_usage(response.and_then(|response| response.usage));
            return Err(ResponsesEventError::Api(ApiError::IncompleteResponse(
                Box::new(codex_protocol::error::IncompleteResponse {
                    response_id,
                    reason,
                    token_usage,
                }),
            )));
        }
        "response.completed" => {
            let response = event.response.ok_or_else(|| {
                ResponsesEventError::Api(ApiError::invalid_response(
                    "response.completed event missing response",
                ))
            })?;
            // Decode only the required fields. Rebuilding a JSON object here
            // clones optional usage trees and the response id on every completion.
            let (response_id, end_turn) = (|| -> serde_json::Result<(String, Option<bool>)> {
                Ok((
                    serde_json::from_value(response.id.unwrap_or(Value::Null))?,
                    serde_json::from_value(response.end_turn.unwrap_or(Value::Null))?,
                ))
            })()
            .map_err(|error| {
                ResponsesEventError::Api(ApiError::invalid_response(decode_diagnostic(
                    "failed to parse ResponseCompleted",
                    &error,
                )))
            })?;
            if response_id.is_empty() {
                return Err(ResponsesEventError::Api(ApiError::invalid_response(
                    "response.completed carries an empty response id",
                )));
            }
            return Ok(Some(ResponseEvent::Completed {
                response_id,
                token_usage: completion_usage.or_else(|| parse_usage(response.usage)),
                end_turn,
            }));
        }
        "response.output_item.added" => {
            let item = parse_required_response_item("response.output_item.added", event.item)?;
            return Ok(Some(ResponseEvent::OutputItemAdded(item)));
        }
        "response.reasoning_summary_part.added" => {
            if let Some(summary_index) = event.summary_index {
                return Ok(Some(ResponseEvent::ReasoningSummaryPartAdded {
                    summary_index,
                }));
            }
        }
        _ => trace!("unhandled responses event: {}", event.kind),
    }
    Ok(None)
}

fn parse_required_response_item(
    event_kind: &str,
    item: Option<Value>,
) -> Result<ResponseItem, ResponsesEventError> {
    let item = item.ok_or_else(|| {
        let message = format!("{event_kind} event missing item");
        debug!("{message}");
        ResponsesEventError::Api(ApiError::invalid_response(message))
    })?;
    // The event name is not sufficient authority to execute a tool. Check
    // explicit provider finality before deserialization can discard status
    // (notably for legacy FunctionCall). Omitted/null status remains compatible.
    if event_kind == "response.output_item.done"
        && matches!(
            item.get("type").and_then(Value::as_str),
            Some("function_call" | "custom_tool_call" | "tool_search_call" | "local_shell_call")
        )
        && let Some(status) = item.get("status").filter(|status| !status.is_null())
        && status.as_str() != Some("completed")
    {
        return Err(ResponsesEventError::Api(ApiError::invalid_response(
            "executable output item has a non-completed status",
        )));
    }
    let mut item: ResponseItem = serde_json::from_value(item).map_err(|error| {
        let message = decode_diagnostic(
            &format!("failed to parse ResponseItem from {event_kind}"),
            &error,
        );
        debug!("{message}");
        ResponsesEventError::Api(ApiError::invalid_response(message))
    })?;
    // ResponseItem is also the durable host-input schema. Deserializing it
    // does not grant a provider authority to create local policy or mail.
    let admitted = match &item {
        ResponseItem::Message { role, content, .. } => {
            role == "assistant"
                && content.iter().all(|part| {
                    matches!(
                        part,
                        codex_protocol::models::ContentItem::OutputText { .. }
                            | codex_protocol::models::ContentItem::Refusal { .. }
                    )
                })
        }
        ResponseItem::Reasoning { .. }
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::LocalShellCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::ToolSearchOutput { .. }
        | ResponseItem::WebSearchCall { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::Compaction { .. }
        | ResponseItem::ContextCompaction { .. } => true,
        ResponseItem::AdditionalTools { .. }
        | ResponseItem::AgentMessage { .. }
        | ResponseItem::FunctionCallOutput { .. }
        | ResponseItem::CustomToolCallOutput { .. }
        | ResponseItem::ConfigurationUpdate { .. }
        | ResponseItem::CompactionTrigger { .. }
        | ResponseItem::Other => false,
    };
    if !admitted {
        return Err(ResponsesEventError::Api(ApiError::invalid_response(
            format!("{event_kind} contains a host-only or invalid provider output item"),
        )));
    }
    item.clear_internal_chat_message_metadata_passthrough();
    Ok(item)
}

pub(crate) fn json_headers_to_http_headers<'a>(
    headers: impl IntoIterator<Item = (&'a String, &'a Value)>,
) -> HeaderMap {
    let mut mapped = HeaderMap::new();
    for (name, value) in headers {
        let Ok(header_name) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        let Some(header_value) = json_header_value(value) else {
            continue;
        };
        if mapped.len() >= 1024 && !mapped.contains_key(&header_name) {
            break;
        }
        if mapped.try_insert(header_name, header_value).is_err() {
            break;
        }
    }
    mapped
}

fn json_header_value(value: &Value) -> Option<HeaderValue> {
    let value = match value {
        Value::String(value) => Cow::Borrowed(value.as_str()),
        Value::Number(value) => Cow::Owned(value.to_string()),
        Value::Bool(value) => Cow::Owned(value.to_string()),
        _ => return None,
    };
    HeaderValue::from_str(&value).ok()
}

fn try_parse_retry_after(error: &Error) -> Option<Duration> {
    if !matches!(error.code.as_deref(), Some("rate_limit_exceeded" | "slow_down")) {
        return None;
    }
    let message = error.message.as_ref()?;
    let captures = rate_limit_regex().captures(message)?;
    let expression = captures.get(1)?;
    let mut tail = message[expression.end()..].trim_start().as_bytes();
    // A following number (including signed or malformed decimals) is part
    // of the advice, not ordinary trailing prose. The pattern did not consume it.
    if matches!(tail.first(), Some(b'+' | b'-')) {
        tail = &tail[1..];
    }
    if let Some(rest) = tail.strip_prefix(b".") {
        tail = rest;
    }
    if tail.first().is_some_and(u8::is_ascii_digit) {
        return None;
    }
    // Long waits arrive as compound durations such as `1m30s` or `1h2m3.5s`;
    // an unparseable or overflowing component discards the whole advice.
    let mut delay = Duration::ZERO;
    for component in retry_delay_component_regex().captures_iter(expression.as_str()) {
        let value = component.get(1)?.as_str().parse::<f64>().ok()?;
        let seconds = match component.get(2)?.as_str().to_ascii_lowercase().as_str() {
            "ms" | "millisecond" | "milliseconds" => value / 1000.0,
            "s" | "sec" | "secs" | "second" | "seconds" => value,
            "m" | "min" | "mins" | "minute" | "minutes" => value * 60.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => value * 3600.0,
            _ => return None,
        };
        delay = delay.checked_add(Duration::try_from_secs_f64(seconds).ok()?)?;
    }
    Some(delay)
}

fn cyber_policy_message(message: Option<String>) -> String {
    message
        .filter(|message| !message.trim().is_empty())
        .unwrap_or_else(|| "This request has been flagged for possible cybersecurity risk.".into())
}

fn rate_limit_regex() -> &'static regex_lite::Regex {
    static RE: OnceLock<regex_lite::Regex> = OnceLock::new();
    #[expect(clippy::unwrap_used)]
    RE.get_or_init(|| {
        regex_lite::Regex::new(&format!(r"(?i)try again in\s*((?:{RETRY_DELAY_COMPONENT}\s*)+)\b"))
            .unwrap()
    })
}

/// One `<number><unit>` part of a retry delay. Alternation is ordered, so
/// longer units precede their prefixes (`ms` before `m`, `mins` before `m`).
const RETRY_DELAY_COMPONENT: &str =
    r"(\d+(?:\.\d+)?)\s*(ms|milliseconds?|seconds?|secs?|s|minutes?|mins?|m|hours?|hrs?|h)";

fn retry_delay_component_regex() -> &'static regex_lite::Regex {
    static RE: OnceLock<regex_lite::Regex> = OnceLock::new();
    #[expect(clippy::unwrap_used)]
    RE.get_or_init(|| regex_lite::Regex::new(&format!("(?i){RETRY_DELAY_COMPONENT}")).unwrap())
}


