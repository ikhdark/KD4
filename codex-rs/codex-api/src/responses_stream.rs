use crate::error::ApiError;
use crate::rate_limits::RateLimitEventBody;
use crate::rate_limits::parse_all_rate_limits;
use crate::rate_limits::rate_limit_snapshot_from_event;
use crate::responses::ResponseEvent;
use crate::responses::SafetyBuffering;
use crate::responses::SafetyBufferingTreatment;
use crate::safety_buffering::X_CODEX_SAFETY_BUFFERING_ENABLED_HEADER;
use crate::safety_buffering::X_CODEX_SAFETY_BUFFERING_FASTER_MODEL_HEADER;
use crate::safety_buffering::treatment_from_headers;
use codex_protocol::openai_models::ModelCatalogHint;
use codex_protocol::protocol::ModelVerification;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::TurnModerationMetadataEvent;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use serde::Deserialize;
use serde_json::Value;
use std::borrow::Cow;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::Weak;
use tokio::time::Instant;

pub(crate) const X_REASONING_INCLUDED_HEADER: &str = "x-reasoning-included";
pub(crate) const X_MODELS_ETAG_HEADER: &str = "x-models-etag";
const X_MODEL_ETAG_HEADER: &str = "x-model-etag";
pub const X_CODEX_TURN_STATE_HEADER: &str = "x-codex-turn-state";
pub(crate) const OPENAI_MODEL_HEADER: &str = "openai-model";
const MODEL_HEADERS: [&str; 2] = [OPENAI_MODEL_HEADER, "x-openai-model"];
pub(crate) const REQUEST_ID_HEADER: &str = "x-request-id";
const TRUSTED_ACCESS_FOR_CYBER_VERIFICATION: &str = "trusted_access_for_cyber";

mod event_decode;
mod frame_kind;
mod provider_observation;
mod response_lifecycle;

pub(crate) use event_decode::classify_provider_error;
use event_decode::parse_required_response_item;
use event_decode::parse_usage;
use event_decode::process_responses_event;
use event_decode::provider_error;
use event_decode::retry_after_from_json_headers;
pub(crate) use frame_kind::FrameKind;
pub use provider_observation::ProviderPhase;
pub use provider_observation::ReasoningInputStatus;
pub use provider_observation::ScopedTokenScope;
pub use provider_observation::is_service_tier_label;
use provider_observation::ScopedTokenProgress;
use provider_observation::ScopedTokenReceipt;
use provider_observation::TokenObservation;
pub(crate) use response_lifecycle::ConnectionResponseHistory;

const TRACE_TARGET: &str = module_path!();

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

/// Metadata returned by the Responses WebSocket upgrade.
#[derive(Debug, Clone)]
pub(crate) struct ResponsesStreamMetadata {
    pub(crate) scoped_receipt_limit: ScopedTokenReceiptLimit,
    rate_limit_snapshots: Vec<RateLimitSnapshot>,
    pub(crate) catalog_hint: Option<ModelCatalogHint>,
    server_model: Option<String>,
    reasoning_included: bool,
    upstream_request_id: Option<String>,
    safety_buffering_treatment: SafetyBufferingTreatment,
    upgrade_owner: Weak<OnceLock<String>>,
}

impl Default for ResponsesStreamMetadata {
    fn default() -> Self {
        Self::from_headers(&HeaderMap::new(), None)
    }
}

impl ResponsesStreamMetadata {
    pub(crate) fn from_headers(
        headers: &HeaderMap,
        turn_state: Option<&Arc<OnceLock<String>>>,
    ) -> Self {
        // Never retain a turn's upgrade token in reusable connection metadata.
        if let Some(state) = turn_state
            && let Some(value) = header_string(headers, X_CODEX_TURN_STATE_HEADER)
            && !value.trim().is_empty()
        {
            let _ = state.set(value);
        }
        Self {
            scoped_receipt_limit: ScopedTokenReceiptLimit::default(),
            rate_limit_snapshots: parse_all_rate_limits(headers),
            catalog_hint: catalog_hint(|name| headers.get(name)?.to_str().ok()),
            server_model: MODEL_HEADERS.into_iter().find_map(|name| {
                model_name(headers.get(name)?.to_str().ok()?).map(str::to_owned)
            }),
            reasoning_included: headers
                .get(X_REASONING_INCLUDED_HEADER)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.trim().eq_ignore_ascii_case("true")),
            upstream_request_id: header_string(headers, REQUEST_ID_HEADER),
            safety_buffering_treatment: treatment_from_headers(headers).unwrap_or_default(),
            upgrade_owner: turn_state.map(Arc::downgrade).unwrap_or_default(),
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
        }
        if self.reasoning_included {
            events.push(ResponseEvent::ServerReasoningIncluded(true));
        }
        events
    }

    pub(crate) fn owns_upgrade(&self, state: &Arc<OnceLock<String>>) -> bool {
        self.upgrade_owner.ptr_eq(&Arc::downgrade(state))
    }

    pub(crate) fn upstream_request_id(&self) -> Option<&str> {
        self.upstream_request_id.as_deref()
    }

    pub(crate) fn reasoning_included(&self) -> bool {
        self.reasoning_included
    }

    pub(crate) fn models_etag_present(&self) -> bool {
        matches!(self.catalog_hint, Some(ModelCatalogHint::Catalog(_) | ModelCatalogHint::Both { .. }))
    }

    pub(crate) fn server_model_present(&self) -> bool {
        self.server_model.is_some()
    }
}

fn catalog_hint<'a>(header: impl Fn(&str) -> Option<&'a str>) -> Option<ModelCatalogHint> {
    let read = |name: &str| {
        header(name)
            .filter(|tag| !tag.trim().is_empty())
            .map(str::to_owned)
    };
    match (read(X_MODELS_ETAG_HEADER), read(X_MODEL_ETAG_HEADER)) {
        (Some(catalog), Some(model)) => Some(ModelCatalogHint::Both { catalog, model }),
        (Some(tag), None) => Some(ModelCatalogHint::Catalog(tag)),
        (None, Some(tag)) => Some(ModelCatalogHint::Model(tag)),
        (None, None) => None,
    }
}

fn header_string(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// Stateful interpreter for Responses event payloads.
pub(crate) struct ResponsesEventInterpreter {
    last_server_model: Option<String>,
    pending_body_model: Option<String>,
    safety_buffering_treatment: SafetyBufferingTreatment,
    events: Vec<ResponseEvent>,
    lifecycle: response_lifecycle::ResponseLifecycle,
    model_progress: bool,
    scoped_progress: ScopedTokenProgress,
    scoped_receipt_limit: ScopedTokenReceiptLimit,
    token_observation: TokenObservation,
}

/// A bounded provider identity for receipts, not proof of ownership.
pub fn valid_receipt_identity(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

#[derive(Deserialize)]
struct EventKindProbe<'a> {
    #[serde(rename = "type", borrow, default)]
    kind: Option<FrameKind<'a>>,
}

pub(crate) fn probe_frame_kind(payload: &str) -> Option<FrameKind<'_>> {
    serde_json::from_str::<EventKindProbe<'_>>(payload).ok()?.kind
}

// A frame staged before this write cannot describe its response. Keep only
// connection-wide rate limits and metadata from the initial handshake.
pub(crate) fn is_connection_sideband(payload: &str, before_first_write: bool) -> bool {
    match probe_frame_kind(payload) {
        Some(FrameKind::RateLimits) => true,
        Some(FrameKind::Metadata | FrameKind::CodexMetadata) => before_first_write,
        _ => false,
    }
}

impl ResponsesEventInterpreter {
    pub(crate) fn into_connection_history(self) -> ConnectionResponseHistory {
        self.lifecycle.into_connection_history()
    }

    pub(crate) fn new(
        metadata: &ResponsesStreamMetadata,
        history: ConnectionResponseHistory,
    ) -> Self {
        Self {
            last_server_model: metadata.server_model.clone(),
            pending_body_model: None,
            safety_buffering_treatment: metadata.safety_buffering_treatment.clone(),
            events: Vec::new(),
            lifecycle: response_lifecycle::ResponseLifecycle::with_connection_history(history),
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

    pub(crate) fn admits_error_response_id(&self, id: &str) -> bool {
        self.lifecycle.owns_terminal_observation(Some(id))
    }

    /// Interpret a transport error envelope before default classification. Detect
    /// error frames even if their fields differ from the ordinary Responses schema.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn process_payload(
        &mut self,
        payload: &str,
        received_at: Instant,
        turn_state: Option<&OnceLock<String>>,
        map_error: impl FnOnce(&Value, &Self) -> Option<ApiError>,
        observe: Option<impl FnOnce(crate::telemetry::ProviderObservation, bool)>,
        observe_catalog: impl FnOnce(ModelCatalogHint),
        observe_frame_kind: impl FnOnce(Option<&FrameKind<'_>>),
    ) -> Result<std::vec::Drain<'_, ResponseEvent>, ResponsesEventError> {
        // Retain the allocation across frames, including when a previous frame
        // failed after interpreting metadata. The caller drains events in order.
        self.events.clear();
        self.model_progress = false;
        // Ordinary frames take one JSON pass and never use flattened-field buffering.
        // A rate-limit frame may contain fields incompatible with the ordinary shape,
        // so only failed deserialization needs a discriminator-only fallback.
        let event = serde_json::from_str::<ResponsesStreamEvent>(payload);
        let fallback;
        let kind = match &event {
            Ok(event) => Some(&event.kind),
            Err(_) => {
                fallback = probe_frame_kind(payload);
                fallback.as_ref()
            }
        };
        observe_frame_kind(kind);
        if matches!(kind, Some(FrameKind::Error)) {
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
        if event.is_err() && kind.is_some_and(|kind| !kind.requires_valid_payload()) {
            return Ok(self.events.drain(..));
        }
        let is_rate_limit = matches!(kind, Some(FrameKind::RateLimits));
        if is_rate_limit {
            let event: RateLimitStreamEvent = serde_json::from_str(payload)?;
            self.events.extend(
                rate_limit_snapshot_from_event(event.rate_limit).map(ResponseEvent::RateLimits),
            );
            return Ok(self.events.drain(..));
        }

        let mut event = event?;
        if event.kind == FrameKind::ServerTiming
            && !self.lifecycle.owns_server_timing_observation(&event)
        {
            return Ok(self.events.drain(..));
        }
        // Stage metadata until the entire frame is admitted. A rejected frame
        // must not poison caller-owned OnceLock state or model/treatment caches.
        let hint = event.catalog_hint();
        let response_turn_state = event.turn_state();
        let updated_treatment = event.headers.as_ref().and_then(Value::as_object).and_then(|headers| {
            treatment_from_headers(&json_headers_to_http_headers(headers.iter().filter(|(name, _)| {
                name.eq_ignore_ascii_case(X_CODEX_SAFETY_BUFFERING_ENABLED_HEADER)
                    || name.eq_ignore_ascii_case(X_CODEX_SAFETY_BUFFERING_FASTER_MODEL_HEADER)
            })))
        });
        // A provider header can name the requested alias while the body
        // contains its canonical deployment name. Use the body as a fallback.
        let header_model = event.response_model();
        let header_seen = self.last_server_model.is_some() || header_model.is_some();
        let reported_model = event.response.as_ref()
            .and_then(|response| response.model.as_ref())
            .and_then(Value::as_str)
            .and_then(model_name);
        // A later frame of this response may supply the authoritative alias.
        // Keep the first body observation private until a successful terminal.
        let pending_body_model = (!header_seen && matches!(
            event.kind,
            FrameKind::Created | FrameKind::Queued | FrameKind::InProgress
                | FrameKind::Completed | FrameKind::Metadata | FrameKind::CodexMetadata
        )).then_some(reported_model).flatten();
        let updated_model = header_model.or_else(|| {
            if !header_seen && matches!(event.kind, FrameKind::Completed) {
                self.pending_body_model.as_deref().or(pending_body_model)
            } else {
                None
            }
        })
        .filter(|model| self.last_server_model.as_deref() != Some(*model))
        .map(str::to_owned);
        let pending_body_model = pending_body_model.filter(|_| self.pending_body_model.is_none()).map(str::to_owned);
        // Failed/incomplete envelopes are admissible observations even though
        // conversion returns an error. Foreign terminal frames are not.
        let terminal_failure =
            matches!(event.kind, FrameKind::Failed | FrameKind::Incomplete);
        let mut ownership_admitted = false;

        if let Some(response) = event.response.as_ref()
            && let Some(reported_model) = reported_model
        {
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
        let terminal_completion = event.kind == FrameKind::Completed;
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
            event.kind.carries_scoped_receipt()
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
        let mut token_observation = observe.is_some().then_some(self.token_observation);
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
            observation.phase == ProviderPhase::Created.as_str()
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
                if observation.phase != ProviderPhase::ReasoningFinished.as_str() || final_item.is_some() {
                    observe(observation, created_with_response_id);
                } else if observation.safety_buffering {
                    // Keep orthogonal metadata without reporting the replayed item again.
                    observation.phase = ProviderPhase::SafetyBuffering.as_str();
                    observe(observation, false);
                }
            } else if ownership_admitted && rejected_completion_diagnostics_owned {
                observation.phase = ProviderPhase::CompletedRejected.as_str();
                observe(observation, false);
            }
        }
        if admitted {
            if let Some(response_turn_state) = response_turn_state
                && let Some(turn_state) = turn_state
            {
                let _ = turn_state.set(response_turn_state);
            }
            if let Some(treatment) = updated_treatment {
                self.safety_buffering_treatment = treatment;
            }
            if !header_seen && self.pending_body_model.is_none() {
                self.pending_body_model = pending_body_model;
            }
            if let Some(model) = updated_model {
                self.last_server_model = Some(model);
            }
        }
        let interpreted = interpreted?;
        if let Some(hint) = hint {
            observe_catalog(hint);
        }
        self.model_progress = compaction_progress || scoped_progress;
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

#[derive(Deserialize, Debug)]
pub(crate) struct ResponsesStreamEvent<'a> {
    #[serde(rename = "type", borrow)]
    kind: FrameKind<'a>,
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

pub(crate) fn decode_diagnostic(context: &str, error: &serde_json::Error) -> String {
    format!(
        "{context}: {:?} at line {} column {}",
        error.classify(),
        error.line(),
        error.column()
    )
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

    fn catalog_hint(&self) -> Option<ModelCatalogHint> {
        if !matches!(self.kind, FrameKind::CodexMetadata | FrameKind::Metadata) {
            return None;
        }
        let headers = self.headers.as_ref()?.as_object()?;
        catalog_hint(|name| {
            headers.iter().find_map(|(key, value)| {
                key.eq_ignore_ascii_case(name).then(|| json_value_as_string(value)).flatten()
            })
        })
    }

    fn turn_state(&self) -> Option<String> {
        matches!(self.kind, FrameKind::Metadata | FrameKind::CodexMetadata)
            .then(|| {
                self.headers
                    .as_ref()
                    .and_then(header_turn_state_value_from_json)
            })
            .flatten()
    }

    pub(crate) fn model_verifications(&self) -> Option<Vec<ModelVerification>> {
        (self.kind == FrameKind::Metadata)
            .then(|| {
                self.metadata
                    .as_ref()
                    .and_then(|metadata| metadata.get("openai_verification_recommendation"))
                    .and_then(model_verifications_from_json_value)
            })
            .flatten()
    }

    fn turn_moderation_metadata(&self) -> Option<TurnModerationMetadataEvent> {
        (self.kind == FrameKind::Metadata)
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

fn model_name(value: &str) -> Option<&str> {
    let name = value.trim();
    (!name.is_empty() && !name.chars().any(char::is_control)).then_some(name)
}

fn header_openai_model_value_from_json(value: &Value) -> Option<&str> {
    let headers = value.as_object()?;
    MODEL_HEADERS.into_iter().find_map(|header| {
        headers.iter().find_map(|(name, value)| {
            name.eq_ignore_ascii_case(header)
                .then(|| json_value_as_string(value).and_then(model_name))
                .flatten()
        })
    })
}

fn header_turn_state_value_from_json(value: &Value) -> Option<String> {
    value.as_object()?.iter().find_map(|(name, value)| {
        name.eq_ignore_ascii_case(X_CODEX_TURN_STATE_HEADER)
            .then(|| {
                json_value_as_string(value)
                    .filter(|state| !state.trim().is_empty() && HeaderValue::from_str(state).is_ok())
                    .map(str::to_owned)
            })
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
