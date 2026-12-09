//! Session- and turn-scoped helpers for talking to model provider APIs.
//!
//! `ModelClient` is intended to live for the lifetime of a Codex session and holds the stable
//! configuration and state needed to talk to a provider (auth, provider selection, conversation id,
//! and transport fallback state).
//!
//! Per-turn settings (model selection, reasoning controls, telemetry context, and turn metadata)
//! are passed explicitly to streaming and unary methods so that the turn lifetime is visible at the
//! call site.
//!
//! A [`ModelClientSession`] is created per turn and is used to stream one or more Responses API
//! requests during that turn. It caches a Responses WebSocket connection (opened lazily) and stores
//! per-turn state such as the `x-codex-turn-state` token used for sticky routing.
//!
//! WebSocket prewarm is a v2-only `response.create` with `generate=false`; it waits for completion
//! so the next request can reuse the same connection and `previous_response_id`.
//!
//! Turn execution performs prewarm as a best-effort step before the first stream request so the
//! subsequent request can reuse the same connection.
//!
//! ## Retry-Budget Tradeoff
//!
//! WebSocket prewarm is treated as the first websocket connection attempt for a turn. If it
//! fails, normal stream retry/fallback logic handles recovery on the same turn.

mod logical_context_hash;
mod request_measurements;

#[cfg(test)]
mod prompt_cache_comparison_tests;
#[cfg(test)]
mod prompt_cache_key_tests;

use request_measurements::LogicalInputMeasurementCache;
use request_measurements::MATCHED_TASK_CACHE_COVERAGE_BASELINE_BPS;
use request_measurements::ModelRequestMeasurements;
use request_measurements::PostDispatchRequestMeasurements;
use request_measurements::PromptContextBaseline;
use request_measurements::SelectedInputRepresentation;
use request_measurements::SelectedOutputTools;
use request_measurements::cache_coverage_below_matched_task_baseline;
use request_measurements::measure_responses_request_after_dispatch;
use request_measurements::selected_tool_schema_breakdown;

use std::collections::HashMap;
use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use codex_api::AgentIdentityTelemetry;
use codex_api::ApiError;
use codex_api::AuthProvider;
use codex_api::Compression;
use codex_api::Provider as ApiProvider;
use codex_api::RESPONSES_WEBSOCKETS_V2_BETA_HEADER_VALUE;
use codex_api::Reasoning;
use codex_api::ReasoningContext;
use codex_api::RequestTelemetry;
use codex_api::ReqwestTransport;
use codex_api::ResponseCreateWsRequest;
use codex_api::ResponsesApiRequest;
use codex_api::ResponsesClient as ApiResponsesClient;
use codex_api::ResponsesOptions as ApiResponsesOptions;
use codex_api::ResponsesWebsocketClient as ApiWebSocketResponsesClient;
use codex_api::ResponsesWebsocketConnection as ApiWebSocketConnection;
use codex_api::ResponsesWsRequest;
use codex_api::SharedAuthProvider;
use codex_api::SseCleanupOutcome;
use codex_api::SsePollPhase;
use codex_api::SseTelemetry;
use codex_api::TextControls;
use codex_api::TransportError;
use codex_api::WebsocketTelemetry;
pub use codex_api::X_CODEX_TURN_STATE_HEADER;
use codex_api::auth_header_telemetry;
use codex_api::build_session_headers;
use codex_api::response_create_client_metadata;
use codex_client::TransportPhaseObservation;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClientBuilder;
use codex_http_client::HttpClientFactory;
use codex_http_client::RouteAwareClientPool;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_login::RefreshTokenError;
use codex_login::UnauthorizedRecovery;
use codex_otel::ModelAttemptOutcome;
use codex_otel::ModelAttemptProviderBaseline;
use codex_otel::ModelAttemptRequestKind;
use codex_otel::ModelAttemptRetryReason;
use codex_otel::ModelAttemptTelemetry;
use codex_otel::ModelAttemptTransport;
use codex_otel::ModelContextComponentTelemetry;
use codex_otel::ModelPromptContextCategoryTelemetry;
use codex_otel::SessionTelemetry;
use codex_otel::current_span_w3c_trace_context;
use codex_protocol::auth::AuthMode;

use codex_conversation::stable_context::short_hash;
use codex_protocol::ResponseItemId;
use codex_protocol::ThreadId;
use codex_protocol::config_types::ReasoningSummary as ReasoningSummaryConfig;
use codex_protocol::config_types::Verbosity as VerbosityConfig;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::W3cTraceContext;
use eventsource_stream::Event;
use eventsource_stream::EventStreamError;
use futures::StreamExt;
use http::HeaderMap as ApiHeaderMap;
use http::HeaderValue;
use http::StatusCode;
use http::StatusCode as HttpStatusCode;
use lru::LruCache;
use sha2::Digest;
use sha2::Sha256;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;
use tokio_tungstenite::tungstenite::Error;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;
use tracing::instrument;
use tracing::trace;
use tracing::warn;
use uuid::Uuid;

use crate::attestation::AttestationContext;
use crate::attestation::AttestationProvider;
use crate::attestation::X_OAI_ATTESTATION_HEADER;
use crate::client_common::Prompt;
use crate::client_common::ResponseAttemptIdentity;
use crate::client_common::ResponseEvent;
use crate::client_common::ResponseStream;
use codex_conversation::context::PromptContextMeasurement;
use codex_feedback::emit_feedback_auth_recovery_tags;
use crate::feedback_tags;
use crate::responses_metadata::CodexResponsesMetadata;
use codex_turn_timing::ModelAttemptGenerationMetadata;
use codex_turn_timing::TurnLocalPhase;
use codex_turn_timing::TurnTimingGuard;
use codex_turn_timing::TurnTimingState;
use codex_turn_timing::response_event_records_actionable_output;
use codex_turn_timing::response_event_records_model_content;
use codex_turn_timing::response_event_records_model_output;
use codex_turn_timing::response_event_records_visible_output;
use codex_feedback::FeedbackRequestTags;
use codex_feedback::emit_feedback_request_tags_with_auth_env;
use codex_login::auth::AgentIdentityAuthPolicy;
use codex_login::auth_env_telemetry::AuthEnvTelemetry;
use codex_login::auth_env_telemetry::collect_auth_env_telemetry;
use codex_model_provider::AgentIdentitySessionFallback;
use codex_model_provider::ProviderAuthScope;
use codex_model_provider::SharedModelProvider;
use codex_model_provider::create_model_provider;
use codex_model_provider_info::ModelProviderInfo;
use codex_model_provider_info::WireApi;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_response_debug_context::extract_response_debug_context;
use codex_response_debug_context::extract_response_debug_context_from_api_error;
use codex_response_debug_context::telemetry_api_error_message;
use codex_response_debug_context::telemetry_transport_error_message;

pub const OPENAI_BETA_HEADER: &str = "OpenAI-Beta";
pub use codex_api::X_CODEX_INSTALLATION_ID_HEADER;
pub const X_CODEX_TURN_METADATA_HEADER: &str = "x-codex-turn-metadata";
pub const X_CODEX_PARENT_THREAD_ID_HEADER: &str = "x-codex-parent-thread-id";
pub const X_CODEX_WINDOW_ID_HEADER: &str = "x-codex-window-id";
pub const X_CODEX_ROUTING_HINT_HEADER: &str = "x-codex-routing-hint";
pub const X_OPENAI_SUBAGENT_HEADER: &str = "x-openai-subagent";
pub const X_RESPONSESAPI_INCLUDE_TIMING_METRICS_HEADER: &str =
    "x-responsesapi-include-timing-metrics";
const X_CODEX_WS_STREAM_REQUEST_START_MS_CLIENT_METADATA_KEY: &str =
    "x-codex-ws-stream-request-start-ms";
const WS_REQUEST_HEADER_RESPONSES_LITE_CLIENT_METADATA_KEY: &str =
    "ws_request_header_x_openai_internal_codex_responses_lite";
const X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER: &str =
    "x-openai-internal-codex-responses-lite";
const RESPONSES_ENDPOINT: &str = "/responses";
const KDR_PROMPT_CACHE_KEY: &str = "KDR_PROMPT_CACHE_KEY";

fn kdr_prompt_cache_key() -> Option<Arc<str>> {
    // Accept only an unambiguous wire value; do not trim or rewrite the key.
    std::env::var(KDR_PROMPT_CACHE_KEY)
        .ok()
        .filter(|key| !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_graphic()))
        .map(Arc::from)
}
fn new_sampling_request_id() -> String {
    Uuid::now_v7().to_string()
}

fn new_attempt_id() -> String {
    Uuid::now_v7().to_string()
}

fn new_attempt_identity(sampling_request_id: &str) -> ResponseAttemptIdentity {
    ResponseAttemptIdentity {
        sampling_request_id: sampling_request_id.to_owned(),
        physical_attempt_id: new_attempt_id(),
    }
}

#[derive(Debug, Default, Clone, serde::Serialize)]
struct ProviderPhaseReceipt {
    first_us: u64,
    last_us: u64,
    count: u64,
}

/// Bounded control-event receipts before API-to-core delivery; never server phase durations.
#[derive(Debug, Default, Clone, serde::Serialize)]
struct ProviderObservations {
    version: u32,
    response_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_service_tier: Option<String>,
    response_service_tier_invalid: bool,
    // Fixed-size per-attempt phase history; overflow isn't complete coverage.
    service_tier_observations: Vec<ProviderTierObservation>,
    service_tier_observations_dropped: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_diagnostics: Option<serde_json::Value>,
    prompt_cache_diagnostics_invalid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_input: Option<serde_json::Value>,
    /// First server-reported timing report for this attempt (`responsesapi.websocket_timing`).
    /// Present only when the provider sent one (runtime metrics requested); never client-derived.
    #[serde(skip_serializing_if = "Option::is_none")]
    server_timing: Option<serde_json::Value>,
    server_timing_events: u64,
    server_timing_invalid: bool,
    created_at: Option<f64>,
    completed_at: Option<f64>,
    invalid: bool,
    safety_buffering_events: u64,
    first_safety_buffering_us: Option<u64>,
    phases: std::collections::BTreeMap<&'static str, ProviderPhaseReceipt>,
    /// Summed arrival spans of paired provider reasoning items (`output_item.added` to
    /// `output_item.done`), for any number of strictly alternating items. Observed at the
    /// client like `phases`; never derived from reasoning tokens. An unpaired or
    /// overlapping boundary sets `reasoning_item_spans_invalid` instead of guessing.
    reasoning_item_span_us: u64,
    reasoning_item_spans_paired: u64,
    reasoning_item_spans_invalid: bool,
    #[serde(skip)]
    reasoning_item_open_us: Option<u64>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct ProviderTierObservation {
    phase: &'static str,
    at_us: u64,
    response_id: Option<String>,
    service_tier: Option<String>,
    invalid: bool,
}

fn is_service_tier_label(tier: &str) -> bool {
    !tier.is_empty()
        && tier.len() <= 64
        && tier.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

#[derive(Debug, Default)]
struct ModelAttemptOffsets {
    provider_observations: Option<ProviderObservations>,
    prompt_cache_comparison_response_id: Option<Option<String>>,
    request_model: Option<String>,
    request_dialect: Option<&'static str>,
    selected_service_tier: Option<Option<String>>,
    requested_service_tier: Option<String>,
    /// Routing hint the carrying transport sent: the HTTP request's own header, or the
    /// handshake header of the WebSocket connection that carried this attempt.
    routing_hint_carrier: Option<&'static str>,
    routing_hint: Option<String>,
    token_receipts: Option<ModelTokenReceipts>,
    response_silence: Option<codex_api::ResponseSilence>,
    stream_delivery_json: Option<String>,
    transport_attempt: u64,
    request_send_started_ns: Option<u64>,
    response_headers_received_ns: Option<u64>,
    first_response_body_byte_ns: Option<u64>,
    provider_processing_us: Option<u64>,
    queue_started_us: Option<u64>,
    queue_us: u64,
    connection_setup_started_us: Option<u64>,
    connection_setup_us: u64,
    dispatch_ready_us: Option<u64>,
    stream_established_us: Option<u64>,
    // Application socket-send duration and first delivered WebSocket message;
    // neither is a kernel upload/ACK or provider-processing measurement.
    websocket_send_duration_us: Option<u64>,
    websocket_first_message_us: Option<u64>,
    first_provider_event_us: Option<u64>,
    first_model_output_us: Option<u64>,
    first_actionable_output_us: Option<u64>,
    completed_us: Option<u64>,
    /// Candidate arrival in the internal relay, before session visibility
    /// filtering. Core publication is recorded separately after acceptance.
    first_visible_output_us: Option<u64>,
}

#[derive(Debug, Clone)]
struct ModelAttemptClock {
    started: Instant,
    started_at_us: u64,
    provider_event_at_transport: bool,
    websocket_first_message_seen: Arc<AtomicBool>,
    offsets: Arc<StdMutex<ModelAttemptOffsets>>,
}

impl ModelAttemptClock {
    fn record_request_projection(
        &self,
        request: &ResponsesApiRequest,
        use_responses_lite: bool,
        selected_service_tier: Option<&str>,
    ) {
        let mut offsets = self.offsets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        offsets.request_model = Some(request.model.clone());
        offsets.selected_service_tier = match selected_service_tier {
            None => Some(None),
            Some(tier) if is_service_tier_label(tier) => Some(Some(tier.to_owned())),
            Some(_) => None,
        };
        offsets.requested_service_tier = request.service_tier.as_deref()
            .filter(|tier| is_service_tier_label(tier))
            .map(str::to_owned);
        offsets.request_dialect = Some(if use_responses_lite { "responses_lite" } else { "responses" });
        offsets.prompt_cache_comparison_response_id = Some(
            request
                .prompt_cache_options
                .as_ref()
                .map(|options| options.comparison_response_id.clone()),
        );
    }

    /// `carrier` names who sent the hint; `None` means that carrier sent no hint.
    fn record_routing_hint(&self, carrier: &'static str, hint: Option<&HeaderValue>) {
        let mut offsets = self.offsets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        offsets.routing_hint_carrier = Some(carrier);
        offsets.routing_hint = hint
            .and_then(|value| value.to_str().ok())
            .map(|value| match value.split_once(';') {
                Some((_, suffix))
                    if suffix.strip_prefix("tier=").is_some_and(is_service_tier_label) => value,
                Some((model, _)) => model,
                None => value,
            })
            .filter(|value| value.len() <= 256)
            .map(str::to_owned);
    }

    fn record_provider_observation(&self, observation: codex_api::ProviderObservation) {
        if let Some(count) = observation.output_token_receipts {
            let now_us = self.elapsed_us();
            let mut offsets = self.offsets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let receipts = offsets.token_receipts.get_or_insert_with(|| ModelTokenReceipts {
                version: 1, basis: "provider_output_text_logprobs", ..Default::default()
            });
            receipts.invalid |= receipts.scopes.is_some();
            receipts.record_batch(count, now_us);
            return;
        }
        // Fixed control vocabulary bounds memory; receipt batches above share
        // this existing clock lock without IO, awaits or nested locks.
        if !matches!(observation.phase, "created" | "queued" | "in_progress" | "completed"
            | "completed_rejected" | "failed" | "incomplete" | "reasoning_started"
            | "reasoning_finished" | "safety_buffering" | "scoped_output_tokens" | "server_timing") {
            return;
        }
        let now_us = self.elapsed_us();
        let mut offsets = self.offsets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if observation.scoped_token_receipt_invalid {
            let receipts = offsets.token_receipts.get_or_insert_with(|| ModelTokenReceipts {
                version: 1,
                basis: "provider_scoped_token_receipts_v1",
                ..Default::default()
            });
            receipts.invalid = true;
        }
        if let Some(packet) = observation.scoped_token_receipt.as_ref() {
            let expected = offsets.provider_observations.as_ref().filter(|evidence| !evidence.invalid)
                .and_then(|evidence| evidence.response_id.clone());
            let receipts = offsets.token_receipts.get_or_insert_with(|| ModelTokenReceipts {
                version: 1, basis: "provider_scoped_token_receipts_v1", ..Default::default()
            });
            receipts.record_scoped(packet, expected.as_deref(), &observation, now_us);
        }
        if observation.phase == "scoped_output_tokens" {
            return;
        }
        if observation.phase == "completed"
            && let Some(receipts) = offsets.token_receipts.as_mut()
            && receipts.scopes.is_none()
        {
            receipts.text_delta_bytes = observation.text_delta_bytes;
            receipts.text_final_bytes = observation.text_final_bytes;
            receipts.text_complete = observation.text_token_receipts_complete && !receipts.invalid
                && receipts.basis == "provider_output_text_logprobs"
                && observation.text_delta_bytes > 0
                && observation.text_delta_bytes == observation.text_final_bytes;
            receipts.reported_output_tokens = observation.reported_output_tokens;
            receipts.complete = observation.token_receipts_complete && !receipts.invalid
                && observation.reported_output_tokens == Some(receipts.token_count);
        }
        let evidence = offsets.provider_observations.get_or_insert_with(|| ProviderObservations {
            version: 1, ..Default::default()
        });
        evidence.invalid |= observation.invalid_source_fields || now_us == u64::MAX;
        // A locally rejected completion can still carry owned diagnostic data,
        // but only an accepted completion can qualify the attempt's output receipts.
        if matches!(observation.phase, "completed" | "completed_rejected") {
            evidence.reasoning_input = observation.reasoning_input;
            evidence.prompt_cache_diagnostics_invalid |= observation.prompt_cache_diagnostics_invalid;
            if let Some(diagnostics) = observation.prompt_cache_diagnostics {
                evidence.prompt_cache_diagnostics_invalid |= evidence.prompt_cache_diagnostics
                    .as_ref().is_some_and(|previous| previous != &diagnostics);
                evidence.prompt_cache_diagnostics.get_or_insert(diagnostics);
            }
        }
        if observation.phase == "server_timing" {
            evidence.server_timing_events = evidence.server_timing_events.saturating_add(1);
            evidence.server_timing_invalid |= observation.server_timing_invalid;
            if let Some(timing) = observation.server_timing {
                // Keep the first report; a differing repeat is explicit, never merged.
                evidence.server_timing_invalid |= evidence.server_timing
                    .as_ref().is_some_and(|previous| previous != &timing);
                evidence.server_timing.get_or_insert(timing);
            }
        }
        if observation.response_service_tier.is_some() || observation.response_service_tier_invalid {
            let id = observation.response_id.as_deref();
            let invalid = observation.response_service_tier_invalid
                || observation.invalid_source_fields
                || now_us == u64::MAX
                || id.is_none()
                || evidence.response_id.as_deref().is_some_and(|previous| Some(previous) != id);
            evidence.response_service_tier_invalid |= invalid
                || evidence.service_tier_observations.iter().any(|previous| {
                    previous.service_tier.as_deref().zip(observation.response_service_tier.as_deref())
                        .is_some_and(|(earlier, current)| {
                            earlier != current
                                && (previous.phase == observation.phase
                                    || (earlier != "auto" && current != "auto"))
                        })
                });
            if !evidence.response_service_tier_invalid
                && let Some(tier) = observation.response_service_tier.as_ref()
                && (observation.phase == "completed" || evidence.response_service_tier.is_none())
            {
                evidence.response_service_tier = Some(tier.clone());
            }
            if evidence.service_tier_observations.len() < 16 {
                evidence.service_tier_observations.push(ProviderTierObservation {
                    phase: observation.phase,
                    at_us: now_us,
                    response_id: observation.response_id.clone(),
                    service_tier: observation.response_service_tier,
                    invalid,
                });
            } else {
                // Dropped detail precludes a qualified completed tier; it
                // does not turn a consistent raw label into a conflict.
                evidence.service_tier_observations_dropped =
                    evidence.service_tier_observations_dropped.saturating_add(1);
            }
        }
        if let Some(id) = observation.response_id {
            if let Some(previous) = &evidence.response_id {
                evidence.invalid |= previous != &id;
            } else {
                evidence.response_id = Some(id);
            }
        }
        for (target, value) in [(&mut evidence.created_at, observation.created_at),
                               (&mut evidence.completed_at, observation.completed_at)] {
            if let Some(value) = value {
                evidence.invalid |= target.is_some_and(|previous| previous != value);
                target.get_or_insert(value);
            }
        }
        if observation.safety_buffering {
            evidence.safety_buffering_events = evidence.safety_buffering_events.saturating_add(1);
            evidence.first_safety_buffering_us.get_or_insert(now_us);
            evidence.invalid |= evidence.safety_buffering_events == u64::MAX;
        }
        match observation.phase {
            "reasoning_started" => {
                evidence.reasoning_item_spans_invalid |=
                    evidence.reasoning_item_open_us.replace(now_us).is_some();
            }
            "reasoning_finished" => match evidence.reasoning_item_open_us.take() {
                Some(started) if started <= now_us => {
                    evidence.reasoning_item_span_us =
                        evidence.reasoning_item_span_us.saturating_add(now_us - started);
                    evidence.reasoning_item_spans_paired =
                        evidence.reasoning_item_spans_paired.saturating_add(1);
                }
                _ => evidence.reasoning_item_spans_invalid = true,
            },
            _ => {}
        }
        let phase = evidence.phases.entry(observation.phase).or_default();
        if phase.count == 0 {
            phase.first_us = now_us;
        }
        phase.last_us = now_us;
        phase.count = phase.count.saturating_add(1);
        evidence.invalid |= phase.count == u64::MAX;
    }

    fn record_response_start(&self, response: &codex_otel::ResponseStartTelemetry<'_>) {
        let mut offsets = self
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if response.request_send_started_ns.is_some() {
            offsets.request_send_started_ns = response.request_send_started_ns;
        }
        if response.response_headers_received_ns.is_some() {
            offsets.response_headers_received_ns = response.response_headers_received_ns;
        }
        if response.first_response_body_byte_ns.is_some() {
            offsets.first_response_body_byte_ns = response.first_response_body_byte_ns;
        }
        if response.provider_processing_us.is_some() {
            offsets.provider_processing_us = response.provider_processing_us;
        }
    }

    fn new() -> Self {
        // Initialize the process origin before capturing the shared attempt instant.
        let _ = codex_protocol::timing::process_clock_domain_id();
        let started = Instant::now();
        Self {
            started_at_us: u64::try_from(
                codex_protocol::timing::process_monotonic_ns_at(started)
                    .map(|ns| ns / 1_000)
                    .unwrap_or(u128::MAX),
            )
            .unwrap_or(u64::MAX),
            provider_event_at_transport: false,
            websocket_first_message_seen: Arc::new(AtomicBool::new(false)),
            started,
            offsets: Arc::new(StdMutex::new(ModelAttemptOffsets::default())),
        }
    }

    fn elapsed_us(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    fn mark_dispatch_ready(&self) {
        let now_us = self.elapsed_us();
        let mut offsets = self
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        finish_queue_span(&mut offsets, now_us);
        offsets.dispatch_ready_us.get_or_insert(now_us);
    }

    /// A later safe pre-dispatch transport try of the same attempt.
    fn mark_redispatch_ready(&self, transport_attempt: u64) {
        let now_us = self.elapsed_us();
        self.websocket_first_message_seen.store(false, Ordering::Relaxed);
        let mut offsets = self
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        offsets.transport_attempt = transport_attempt;
        redispatch_offsets(&mut offsets, now_us);
    }

    fn mark_queue_started(&self) {
        let now_us = self.elapsed_us();
        self.offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .queue_started_us
            .get_or_insert(now_us);
    }

    fn mark_queue_finished(&self) {
        let now_us = self.elapsed_us();
        let mut offsets = self
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        finish_queue_span(&mut offsets, now_us);
    }

    fn mark_connection_setup_started(&self) {
        let now_us = self.elapsed_us();
        self.offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .connection_setup_started_us
            .get_or_insert(now_us);
    }

    fn mark_connection_setup_finished(&self) {
        let now_us = self.elapsed_us();
        let mut offsets = self
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(started_us) = offsets.connection_setup_started_us.take() {
            offsets.connection_setup_us = offsets
                .connection_setup_us
                .saturating_add(now_us.saturating_sub(started_us));
        }
    }

    fn mark_stream_established(&self) {
        self.offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stream_established_us
            .get_or_insert_with(|| self.elapsed_us());
    }

    fn mark_completed(&self) {
        let now_us = self.elapsed_us();
        let mut offsets = self
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if offsets.completed_us.is_none() {
            finish_queue_span(&mut offsets, now_us);
            if let Some(started) = offsets.connection_setup_started_us.take() {
                offsets.connection_setup_us = offsets
                    .connection_setup_us
                    .saturating_add(now_us.saturating_sub(started));
            }
            offsets.completed_us = Some(now_us);
        }
    }

    fn record_websocket_send(&self, duration: Duration) {
        self.offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .websocket_send_duration_us = Some(u64::try_from(duration.as_micros()).unwrap_or(u64::MAX));
    }

    /// Keeps the silence that ended the response, otherwise the longest one.
    fn record_response_silence(&self, silence: codex_api::ResponseSilence) {
        let mut offsets = self.offsets.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if silence.state == "ended_response"
            || offsets.response_silence.as_ref().is_none_or(|kept| silence.silence_us >= kept.silence_us)
        {
            offsets.response_silence = Some(silence);
        }
    }

    fn mark_websocket_first_message(&self) {
        if self.websocket_first_message_seen.swap(true, Ordering::Relaxed) {
            return;
        }
        let now_us = self.elapsed_us();
        self.offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .websocket_first_message_us
            .get_or_insert(now_us);
    }

    fn mark_first_provider_event(&self) {
        let now_us = self.elapsed_us();
        let mut offsets = self
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // A decoded event proves the stream exists. The spawned HTTP body task can decode
        // it before the dispatching task records establishment; keep the offsets ordered.
        offsets.stream_established_us.get_or_insert(now_us);
        offsets.first_provider_event_us.get_or_insert(now_us);
    }

    fn mark_first_model_output(&self) {
        self.offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .first_model_output_us
            .get_or_insert_with(|| self.elapsed_us());
    }

    fn mark_first_actionable_output(&self) {
        self.offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .first_actionable_output_us
            .get_or_insert_with(|| self.elapsed_us());
    }

    fn mark_first_visible_output(&self) {
        self.offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .first_visible_output_us
            .get_or_insert_with(|| self.elapsed_us());
    }
}

const MODEL_STREAM_GAP_BOUNDS_US: [u64; 13] = [
    0, 1_000, 5_000, 10_000, 25_000, 50_000, 100_000,
    250_000, 500_000, 1_000_000, 2_000_000, 5_000_000, 10_000_000,
];

/// Complete, provider-identified token receipts, aggregated without token content.
/// Tokens in one provider batch share the same client receipt timestamp.
#[derive(Debug, Default, Clone, serde::Serialize)]
struct ModelTokenReceipts {
    version: u32,
    basis: &'static str,
    token_count: u64,
    first_token_us: Option<u64>,
    last_token_us: Option<u64>,
    max_inter_token_gap_us: Option<u64>,
    inter_token_stall_count: u64,
    inter_token_stall_us: u64,
    reported_output_tokens: Option<u64>,
    complete: bool,
    text_complete: bool,
    text_delta_bytes: u64,
    text_final_bytes: u64,
    invalid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    scopes: Option<ModelTokenScopes>,
}

#[derive(Debug, Default, Clone, serde::Serialize)]
struct ModelTokenScopes {
    response_id: String,
    evidence_ref: String,
    next_sequence: u64,
    counts: [u64; 3],
    reported_counts: Option<[u64; 3]>,
    reported_reasoning_tokens: Option<u64>,
}

impl ModelTokenReceipts {
    fn record_batch(&mut self, count: u64, now_us: u64) {
        if let Some(previous) = self.last_token_us {
            self.invalid |= now_us < previous;
            let gap = now_us.saturating_sub(previous);
            self.max_inter_token_gap_us = Some(self.max_inter_token_gap_us.unwrap_or(0).max(gap));
            if gap >= 1_000_000 {
                self.inter_token_stall_count = self.inter_token_stall_count.saturating_add(1);
                self.inter_token_stall_us = self.inter_token_stall_us.saturating_add(gap);
            }
        }
        self.token_count = self.token_count.saturating_add(count);
        self.first_token_us.get_or_insert(now_us);
        self.last_token_us = Some(now_us);
        if self.token_count > 1 {
            self.max_inter_token_gap_us.get_or_insert(0);
        }
        let ceiling = if self.basis == "provider_scoped_token_receipts_v1" {
            codex_api::MAX_SCOPED_RECEIPT_OUTPUT_TOKENS
        } else {
            262_144
        };
        self.invalid |= count == 0 || self.token_count > ceiling
            || now_us == u64::MAX || self.inter_token_stall_us == u64::MAX;
    }

    fn record_scoped(&mut self, packet: &serde_json::Value, expected: Option<&str>,
                     observation: &codex_api::ProviderObservation, now_us: u64) {
        self.invalid |= self.basis != "provider_scoped_token_receipts_v1" || self.complete;
        let identity = packet.get("response_id").and_then(serde_json::Value::as_str);
        let reference = packet.get("evidence_ref").and_then(serde_json::Value::as_str);
        let scope = packet.get("scope").and_then(serde_json::Value::as_str);
        let count = packet.get("token_count").and_then(serde_json::Value::as_u64);
        let sequence = packet.get("sequence").and_then(serde_json::Value::as_u64);
        let scopes = self.scopes.get_or_insert_with(ModelTokenScopes::default);
        self.invalid |= packet.get("version").and_then(serde_json::Value::as_u64) != Some(1)
            || expected.is_none() || identity != expected || observation.response_id.as_deref() != expected
            || !reference.is_some_and(|value| !value.trim().is_empty() && value.len() <= 256)
            || sequence != Some(scopes.next_sequence) || scopes.next_sequence > codex_api::MAX_SCOPED_RECEIPT_OUTPUT_TOKENS;
        if self.invalid {
            return;
        }
        let identity = identity.unwrap_or_default();
        let reference = reference.unwrap_or_default();
        if scopes.next_sequence == 0 {
            scopes.response_id = identity.to_owned();
            scopes.evidence_ref = reference.to_owned();
        }
        self.invalid |= scopes.response_id != identity || scopes.evidence_ref != reference;
        scopes.next_sequence = scopes.next_sequence.saturating_add(1);
        if scope == Some("complete") {
            let reported = packet.get("scope_counts").cloned()
                .and_then(|value| serde_json::from_value::<[u64; 3]>(value).ok());
            scopes.reported_counts = reported;
            scopes.reported_reasoning_tokens = observation.reported_reasoning_tokens;
            self.reported_output_tokens = observation.reported_output_tokens;
            self.complete = !self.invalid && observation.phase == "completed" && count == Some(0)
                && reported == Some(scopes.counts)
                && scopes.reported_reasoning_tokens == Some(scopes.counts[1])
                && self.reported_output_tokens == Some(self.token_count)
                && scopes.counts.iter().copied().sum::<u64>() == self.token_count;
            self.invalid |= !self.complete;
            return;
        }
        let index = match scope {
            Some("text") => 0, Some("reasoning") => 1, Some("tool") => 2,
            _ => { self.invalid = true; return; }
        };
        if observation.phase != "scoped_output_tokens"
            || !count.is_some_and(|value| (1..=codex_api::MAX_SCOPED_RECEIPT_OUTPUT_TOKENS).contains(&value))
        {
            self.invalid = true;
            return;
        }
        let count = count.unwrap_or_default();
        scopes.counts[index] = scopes.counts[index].saturating_add(count);
        self.record_batch(count, now_us);
    }
}

/// Nonempty output-text deltas only, timed at the mapper rather than at UI publication.
#[derive(serde::Serialize)]
struct ModelTextDeltaDelivery {
    first_us: u64,
    last_us: u64,
    count: u64,
    utf8_bytes: u64,
    first_utf8_bytes: u64,
}

/// Constant-space mapper observations: deltas are chunks, never provider tokens.
/// No per-delta mutex, allocation, logging or extra task is introduced.
#[derive(Default, serde::Serialize)]
struct ModelStreamDelivery {
    version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_dialect: Option<&'static str>,
    /// Selection at the transport entry, before projecting it onto the request body.
    /// Null means no selection; omission means the selection was not recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    selected_service_tier: Option<Option<String>>,
    /// Legacy field name: value from the projected request, not the input selection.
    #[serde(skip_serializing_if = "Option::is_none")]
    requested_service_tier: Option<String>,
    /// `http_request` or `websocket_handshake`; with no `routing_hint`, that carrier sent none.
    #[serde(skip_serializing_if = "Option::is_none")]
    routing_hint_carrier: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    routing_hint: Option<String>,
    /// Null means the projected request carried no comparison; omission means the
    /// projection was not recorded (including captures from older producers).
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_cache_comparison_response_id: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_receipts: Option<ModelTokenReceipts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider_observations: Option<ProviderObservations>,
    /// Absent when the response never went quiet long enough to probe the connection.
    #[serde(skip_serializing_if = "Option::is_none")]
    response_silence: Option<codex_api::ResponseSilence>,
    physical_attempt_id: String,
    clock_id: &'static str,
    dispatch_ready_us: Option<u64>,
    completed_us: u64,
    connection_setup_us: u64,
    stream_established_us: Option<u64>,
    websocket_send_duration_us: Option<u64>,
    websocket_first_message_us: Option<u64>,
    first_provider_event_us: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_actionable_output_us: Option<u64>,
    request_send_started_ns: Option<u64>,
    response_headers_received_ns: Option<u64>,
    first_response_body_byte_ns: Option<u64>,
    provider_processing_us: Option<u64>,
    first_output_chunk_us: Option<u64>,
    last_output_chunk_us: Option<u64>,
    output_chunk_count: u64,
    payload_measurement_version: u32,
    output_chunk_utf8_bytes: u64,
    first_output_chunk_utf8_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text_deltas: Option<ModelTextDeltaDelivery>,
    gap_histogram_version: u32,
    gap_histogram_upper_bounds_us: [u64; 13],
    gap_histogram_counts: [u64; 14],
    max_inter_chunk_gap_us: Option<u64>,
    inter_chunk_stall_count: u64,
    inter_chunk_stall_us: u64,
    stall_threshold_us: u64,
    complete: bool,
    downstream_backpressured: bool,
    saturated: bool,
}

impl ModelStreamDelivery {
    fn bounded_json(&mut self) -> String {
        let json = serde_json::to_string(self).unwrap_or_default();
        let limit = TurnTimingState::MAX_MODEL_STREAM_DELIVERY_BYTES;
        if json.len() <= limit {
            return json;
        }
        let Some(transformations) = self
            .provider_observations
            .as_mut()
            .and_then(|observations| observations.reasoning_input.as_mut())
            .and_then(|input| input.get_mut("transformations"))
            .and_then(serde_json::Value::as_object_mut)
        else {
            return json;
        };

        // Keep the attempt timing and other receipts. Trim only the suffix of
        // the optional transformations, accounting for the delimiter and the
        // change from "reported" to "truncated" in the compact wire encoding.
        let mut excess = json.len() - limit
            + usize::from(transformations.get("status").and_then(serde_json::Value::as_str)
                == Some("reported"));
        let Some(items) = transformations.get_mut("items").and_then(serde_json::Value::as_array_mut)
        else {
            return json;
        };
        if items.is_empty() {
            return json;
        }
        let mut keep = items.len();
        for (index, item) in items.iter().enumerate().rev() {
            let Ok(encoded) = serde_json::to_string(item) else {
                return json;
            };
            excess = excess.saturating_sub(encoded.len() + usize::from(index > 0));
            keep = index;
            if excess == 0 {
                break;
            }
        }
        items.truncate(keep);
        if let Some(status) = transformations.get_mut("status") {
            *status = serde_json::Value::String("truncated".into());
        }
        serde_json::to_string(self).unwrap_or(json)
    }
}

struct ModelStreamDeliveryObserver {
    identity: Option<ResponseAttemptIdentity>,
    clock: Option<ModelAttemptClock>,
    turn_timing: Option<Arc<TurnTimingState>>,
    summary: ModelStreamDelivery,
    published: bool,
}

impl ModelStreamDeliveryObserver {
    fn new(
        identity: Option<ResponseAttemptIdentity>,
        clock: Option<ModelAttemptClock>,
        turn_timing: Option<Arc<TurnTimingState>>,
    ) -> Self {
        Self {
            identity,
            clock,
            turn_timing,
            summary: ModelStreamDelivery {
                version: 1,
                clock_id: codex_protocol::timing::process_clock_domain_id(),
                stall_threshold_us: 1_000_000,
                payload_measurement_version: 1,
                gap_histogram_version: 1,
                gap_histogram_upper_bounds_us: MODEL_STREAM_GAP_BOUNDS_US,
                ..Default::default()
            },
            published: false,
        }
    }

    fn observe(&mut self, event: &ResponseEvent) {
        let delta = match event {
            ResponseEvent::OutputTextDelta(delta)
            | ResponseEvent::ReasoningSummaryDelta { delta, .. }
            | ResponseEvent::ReasoningContentDelta { delta, .. }
            | ResponseEvent::ToolCallInputDelta { delta, .. } => delta,
            // Done/items can repeat previously delivered content. Do not count
            // them as another generated chunk or invent a token count.
            _ => return,
        };
        let Some(clock) = self.clock.as_ref().filter(|_| !delta.is_empty()) else {
            return;
        };
        let now_us = clock.elapsed_us();
        let payload_bytes = u64::try_from(delta.len()).unwrap_or(u64::MAX);
        let summary = &mut self.summary;
        if matches!(event, ResponseEvent::OutputTextDelta(_)) {
            let text = summary.text_deltas.get_or_insert(ModelTextDeltaDelivery {
                first_us: now_us,
                last_us: now_us,
                count: 0,
                utf8_bytes: 0,
                first_utf8_bytes: payload_bytes,
            });
            text.last_us = now_us;
            text.count = text.count.saturating_add(1);
            text.utf8_bytes = text.utf8_bytes.saturating_add(payload_bytes);
            // The mixed-stream counters below include these deltas, so their
            // saturation flag also covers the text-only counters.
        }
        if let Some(previous) = summary.last_output_chunk_us {
            let gap = now_us.saturating_sub(previous);
            let bucket = MODEL_STREAM_GAP_BOUNDS_US.partition_point(|bound| gap > *bound);
            summary.gap_histogram_counts[bucket] = summary.gap_histogram_counts[bucket].saturating_add(1);
            summary.saturated |= summary.gap_histogram_counts[bucket] == u64::MAX;
            summary.max_inter_chunk_gap_us =
                Some(summary.max_inter_chunk_gap_us.unwrap_or(0).max(gap));
            if gap >= summary.stall_threshold_us {
                summary.inter_chunk_stall_count = summary.inter_chunk_stall_count.saturating_add(1);
                summary.inter_chunk_stall_us = summary.inter_chunk_stall_us.saturating_add(gap);
            }
        }
        summary.first_output_chunk_us.get_or_insert(now_us);
        summary.first_output_chunk_utf8_bytes.get_or_insert(payload_bytes);
        summary.output_chunk_utf8_bytes = summary.output_chunk_utf8_bytes.saturating_add(payload_bytes);
        summary.last_output_chunk_us = Some(now_us);
        summary.output_chunk_count = summary.output_chunk_count.saturating_add(1);
        summary.saturated |= now_us == u64::MAX
            || payload_bytes == u64::MAX
            || summary.output_chunk_utf8_bytes == u64::MAX
            || summary.output_chunk_count == u64::MAX
            || summary.inter_chunk_stall_count == u64::MAX
            || summary.inter_chunk_stall_us == u64::MAX;
    }

    fn publish(&mut self, complete: bool) {
        if self.published {
            return;
        }
        self.published = true;
        let (Some(identity), Some(clock)) = (&self.identity, &self.clock) else {
            return;
        };
        self.summary.complete = complete;
        let offsets = clock
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.summary.dispatch_ready_us = offsets.dispatch_ready_us;
        self.summary.completed_us = offsets.completed_us.unwrap_or_else(|| clock.elapsed_us());
        self.summary.connection_setup_us = offsets.connection_setup_us;
        self.summary.stream_established_us = offsets.stream_established_us;
        self.summary.websocket_send_duration_us = offsets.websocket_send_duration_us;
        self.summary.websocket_first_message_us = offsets.websocket_first_message_us;
        self.summary.first_provider_event_us = offsets.first_provider_event_us;
        self.summary.first_actionable_output_us = offsets.first_actionable_output_us;
        self.summary.request_send_started_ns = offsets.request_send_started_ns;
        self.summary.response_headers_received_ns = offsets.response_headers_received_ns;
        self.summary.first_response_body_byte_ns = offsets.first_response_body_byte_ns;
        self.summary.provider_processing_us = offsets.provider_processing_us;
        self.summary.provider_observations = offsets.provider_observations.clone();
        self.summary.response_silence = offsets.response_silence.clone();
        self.summary.request_model = offsets.request_model.clone();
        self.summary.request_dialect = offsets.request_dialect;
        self.summary.selected_service_tier = offsets.selected_service_tier.clone();
        self.summary.requested_service_tier = offsets.requested_service_tier.clone();
        self.summary.prompt_cache_comparison_response_id = offsets.prompt_cache_comparison_response_id.clone();
        self.summary.routing_hint_carrier = offsets.routing_hint_carrier;
        self.summary.routing_hint = offsets.routing_hint.clone();
        self.summary.token_receipts = offsets.token_receipts.clone().map(|mut receipts| {
            receipts.complete &= complete;
            receipts.text_complete &= complete;
            receipts
        });
        drop(offsets);
        self.summary.physical_attempt_id = identity.physical_attempt_id.clone();
        let first_token_process_us = self.summary.token_receipts.as_ref().and_then(|receipts| {
            if !receipts.complete || receipts.invalid || !self.summary.complete
                || self.summary.saturated || receipts.token_count == 0
                || (receipts.basis == "provider_output_text_logprobs" && !receipts.text_complete)
            {
                return None;
            }
            let first = receipts.first_token_us?;
            let last = receipts.last_token_us?;
            let dispatch = self.summary.dispatch_ready_us?;
            if dispatch > first || first > last || last > self.summary.completed_us {
                return None;
            }
            clock.started_at_us.checked_add(first)
        });
        let json = self.summary.bounded_json();
        clock.offsets.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .stream_delivery_json = Some(json.clone());
        // Never hold the clock mutex while acquiring turn state. This reuses
        // bounded physical-attempt retention and checkpoint persistence.
        if let Some(timing) = self.turn_timing.as_ref() {
            timing.record_model_stream_delivery(
                &identity.sampling_request_id,
                &self.summary.physical_attempt_id,
                &json,
                first_token_process_us,
            );
        }
        tracing::info!(target: "codex_core::client",
            { event.name = "codex.model_stream_delivery",
            sampling_request_id = %identity.sampling_request_id,
            attempt_id = %identity.physical_attempt_id,
            clock_id = codex_protocol::timing::process_clock_domain_id(),
            stream_delivery_json = %json },
            "content-free model stream delivery summary"
        );
    }
}

impl Drop for ModelStreamDeliveryObserver {
    fn drop(&mut self) {
        // Cancellation, dropped consumers and early transport exits preserve
        // observed partial evidence rather than asserting a complete stream.
        self.publish(false);
    }
}

struct ModelAttemptGuard {
    turn_timing: Option<Arc<TurnTimingState>>,
    details_only: bool,
    session_telemetry: SessionTelemetry,
    turn_id: Option<String>,
    generation: Option<ModelAttemptGenerationMetadata>,
    sampling_request_id: String,
    attempt_id: String,
    retry_index: u32,
    retry_reason: ModelAttemptRetryReason,
    request_kind: ModelAttemptRequestKind,
    transport: ModelAttemptTransport,
    connection_reused: Option<bool>,
    measurements: ModelRequestMeasurements,
    clock: ModelAttemptClock,
    fresh_response_id_established: bool,
    emitted: bool,
    terminal_usage: Option<TokenUsage>,
    response_id: Option<String>,
    provider_completed: bool,
    provider_success_recorded: bool,
}

impl ModelAttemptGuard {
    fn diagnostics_only(mut self) -> Self {
        self.details_only = true;
        self
    }

    // These fields are the complete dimensions of one attempt telemetry event;
    // grouping them would only obscure their call-site correspondence.
    #[allow(clippy::too_many_arguments)]
    fn new(
        session_telemetry: SessionTelemetry,
        identity: ResponseAttemptIdentity,
        retry_index: u32,
        retry_reason: ModelAttemptRetryReason,
        request_kind: ModelAttemptRequestKind,
        transport: ModelAttemptTransport,
        connection_reused: Option<bool>,
        measurements: ModelRequestMeasurements,
        clock: ModelAttemptClock,
        turn_id: Option<String>,
        generation: Option<ModelAttemptGenerationMetadata>,
    ) -> Self {
        Self {
            turn_timing: None,
            details_only: false,
            session_telemetry,
            turn_id,
            generation,
            sampling_request_id: identity.sampling_request_id,
            attempt_id: identity.physical_attempt_id,
            retry_index,
            retry_reason,
            request_kind,
            transport,
            connection_reused,
            measurements,
            clock,
            fresh_response_id_established: false,
            emitted: false,
            terminal_usage: None,
            response_id: None,
            provider_completed: false,
            provider_success_recorded: false,
        }
    }

    fn clock(&self) -> ModelAttemptClock {
        self.clock.clone()
    }

    fn response_identity(&self) -> crate::client_common::ResponseAttemptIdentity {
        crate::client_common::ResponseAttemptIdentity {
            sampling_request_id: self.sampling_request_id.clone(),
            physical_attempt_id: self.attempt_id.clone(),
        }
    }

    fn physical_response_identity(&self) -> ResponseAttemptIdentity {
        let mut identity = self.response_identity();
        let transport_attempt = self
            .clock
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .transport_attempt;
        if transport_attempt != 0 {
            identity.physical_attempt_id = format!("{}:http-{transport_attempt}", self.attempt_id);
        }
        identity
    }

    fn tool_token_count(&self) -> i64 {
        self.measurements.tool_token_count
    }

    fn mark_fresh_response_id_established(&mut self, response_id: &str) {
        self.fresh_response_id_established = !response_id.is_empty()
            && self.transport == ModelAttemptTransport::ResponsesWebsocket
            && self.measurements.provider_baseline == ModelAttemptProviderBaseline::FreshFullReplay;
    }

    fn observe_terminal_usage(&mut self, response_id: Option<&str>, usage: Option<&TokenUsage>) {
        if self.emitted {
            return;
        }
        self.response_id = response_id.map(str::to_owned);
        self.terminal_usage = usage.cloned();
        if let Some(timing) = self.turn_timing.as_ref() {
            let identity = self.physical_response_identity();
            if let Some(usage) = usage {
                timing.record_model_attempt_token_usage(
                    &self.sampling_request_id,
                    &identity.physical_attempt_id,
                    usage,
                );
            }
            if let Some(response_id) = response_id {
                timing.record_model_response_id(&identity.physical_attempt_id, response_id);
            }
        }
    }

    fn record_terminal_outcome(
        &self,
        outcome: ModelAttemptOutcome,
        physical_identity: &ResponseAttemptIdentity,
    ) {
        if let Some(timing) = &self.turn_timing {
            let outcome = match outcome {
                ModelAttemptOutcome::Success => "success",
                ModelAttemptOutcome::Failed => "failed",
                ModelAttemptOutcome::Cancelled => "cancelled",
            };
            let progress = self.clock.offsets.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                .first_actionable_output_us.is_some();
            timing.record_model_attempt_outcome(
                &physical_identity.physical_attempt_id, outcome, progress, self.terminal_usage.as_ref(),
            );
        }
        if self.provider_completed && let Some(timing) = &self.turn_timing {
            timing.record_provider_terminal(
                &self.sampling_request_id,
                &physical_identity.physical_attempt_id,
            );
        }
    }

    fn finish(
        &mut self,
        outcome: ModelAttemptOutcome,
        input_tokens: Option<i64>,
        cached_input_tokens: Option<i64>,
        selected_tools: &SelectedOutputTools,
    ) {
        if self.emitted {
            return;
        }
        self.emitted = true;
        // Consumer abandonment after provider completion is not a failed
        // sampling attempt. Keep the terminal outcome already published.
        let outcome = if self.provider_success_recorded {
            ModelAttemptOutcome::Success
        } else {
            outcome
        };
        self.clock.mark_completed();
        let physical_identity = self.physical_response_identity();
        if !self.provider_success_recorded {
            self.record_terminal_outcome(outcome, &physical_identity);
        }
        let uncached_input_tokens = self
            .terminal_usage
            .as_ref()
            .and_then(TokenUsage::known_non_cached_input);
        if let Some(cache_coverage_bps) = cache_coverage_below_matched_task_baseline(
            self.measurements.matched_task_reuse_eligible(),
            outcome,
            self.measurements
                .expected_reusable_input_tokens(input_tokens),
            cached_input_tokens,
        ) {
            warn!(target: "codex_core::client",
                sampling_request_id = %self.sampling_request_id,
                attempt_id = %physical_identity.physical_attempt_id,
                cache_coverage_bps,
                baseline_bps = MATCHED_TASK_CACHE_COVERAGE_BASELINE_BPS,
                input_tokens,
                cached_input_tokens,
                "matched-task prompt cache coverage fell below baseline"
            );
        }
        let local_prompt_context_categories = compact_prompt_context_categories(
            &self.measurements.prompt_context_categories,
            self.measurements.prompt_context_baseline_compared,
        );
        let tool_result_attribution = serde_json::to_string(&self.measurements.tool_result_attribution)
            .unwrap_or_else(|_| "[]".to_string());
        // The OTEL-only event is deliberately excluded from local SQLite logs.
        // Keep a compact, content-free completion record locally as well, so
        // cache investigations do not depend on offloaded timing snapshots.
        //
        // The per-category byte/token breakdown is included here rather than
        // only in the OTEL attempt event: without it, a local investigation can
        // see that the cached prefix moved but not which context category paid
        // for it. These measurements are counts and domain-separated hashes, so
        // the record stays content-free.
        tracing::info!(target: "codex_core::client",
            { event.name = if self.details_only { "codex.model_cache_details" } else { "codex.model_cache" },
            turn_id = self.turn_id.as_deref(),
            sampling_request_id = %self.sampling_request_id,
            physical_attempt_id = %physical_identity.physical_attempt_id,
            transport = ?self.transport,
            outcome = ?outcome,
            input_representation = self.measurements.selected_representation.map(SelectedInputRepresentation::as_str),
            diagnostics_available = !self.measurements.prompt_context_categories.is_empty(),
            prompt_context_categories = %local_prompt_context_categories,
            prompt_token_accounting_basis = "full_logical_prompt",
            prompt_estimate_basis = "byte_div_4_image_budget_v1",
            tool_result_tokenizer_basis = "o200k_base_serialized_item_v1",
            tool_result_billing_basis = "unavailable",
            usage_basis = "provider_reported_request_totals",
            cached_input_basis = "provider_reported_request_subset_not_additive",
            tool_result_attribution = %tool_result_attribution,
            full_prompt_estimated_tokens = self.measurements.full_prompt_estimated_tokens,
            fixed_prefix_reuse_eligible = self.measurements.fixed_prefix_reuse_eligible,
            fixed_prefix_item_count = self.measurements.fixed_prefix_item_count,
            tool_schemas_bytes = self.measurements.tool_schemas_bytes,
            local_reused_bytes = self.measurements.local_reused_bytes,
            local_constructed_bytes = self.measurements.local_constructed_bytes,
            baseline_compared = self.measurements.prompt_context_baseline_compared,
            provider_baseline = ?self.measurements.provider_baseline,
            previous_response_id_present = self.measurements.previous_response_id_present,
            history_items_previous = self.measurements.history_divergence.map(|value| value.items_previous),
            history_prefix_items_reused = self.measurements.history_divergence.map(|value| value.prefix_items_reused),
            history_first_divergent_index = self.measurements.history_divergence.map(|value| value.first_divergent_index),
            changed_request_settings = ?self.measurements.changed_request_settings,
            input_tokens,
            cached_input_tokens,
            uncached_input_tokens,
            response_id = self.response_id.as_deref(),
            provider_completed = self.provider_completed,
            cache_write_input_tokens = self.terminal_usage.as_ref().and_then(TokenUsage::known_cache_write_input),
            output_tokens = self.terminal_usage.as_ref().and_then(TokenUsage::known_output),
            reasoning_output_tokens = self.terminal_usage.as_ref().and_then(TokenUsage::known_reasoning_output),
            total_tokens = self.terminal_usage.as_ref().and_then(TokenUsage::known_total) },
            "model cache diagnostics"
        );
        if !self.session_telemetry.model_attempt_telemetry_enabled() {
            return;
        }
        let offsets = self
            .clock
            .offsets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let completed_us = offsets
            .completed_us
            .unwrap_or_else(|| self.clock.elapsed_us());
        let fresh_response_id_established =
            outcome == ModelAttemptOutcome::Success && self.fresh_response_id_established;
        let (request_construction_us, queue_us, transport_us) =
            model_attempt_phase_durations(&offsets);
        debug_assert!(attempt_offsets_are_nondecreasing(&offsets, completed_us));
        let connection_setup_us = offsets.connection_setup_us;
        let dispatch_ready_us = offsets.dispatch_ready_us;
        let stream_established_us = offsets.stream_established_us;
        let first_provider_event_us = offsets.first_provider_event_us;
        let first_model_output_us = offsets.first_model_output_us;
        let first_actionable_output_us = offsets.first_actionable_output_us;
        let first_visible_output_us = offsets.first_visible_output_us;
        let stream_delivery_json = offsets.stream_delivery_json.clone();
        drop(offsets);
        let producer_selected_context_tokens = self.measurements.producer_selected_context_tokens();
        let tool_schema_breakdown =
            selected_tool_schema_breakdown(&self.measurements.tool_schema_breakdown, selected_tools);
        let observed_selected_tool_schema_tokens = tool_schema_breakdown
            .iter()
            .filter(|schema| schema.selected_by_model)
            .fold(0_u64, |total, schema| {
                total.saturating_add(schema.approx_tokens)
            });
        let operational_relevance_proxy_tokens = producer_selected_context_tokens
            .saturating_add(observed_selected_tool_schema_tokens)
            .min(self.measurements.logical_prompt_tokens());
        self.session_telemetry
            .model_attempt_completed(&ModelAttemptTelemetry {
                details_only: self.details_only,
                diagnostics_available: !self.measurements.prompt_context_categories.is_empty(),
                clock_id: codex_protocol::timing::process_clock_domain_id().to_string(),
                attempt_started_us: self.clock.started_at_us,
                turn_id: self.turn_id.clone(),
                generation_index: self
                    .generation
                    .as_ref()
                    .map(|metadata| metadata.generation_index),
                generation_purpose: self
                    .generation
                    .as_ref()
                    .and_then(ModelAttemptGenerationMetadata::purpose_label)
                    .map(str::to_string),
                generation_disposition: self
                    .generation
                    .as_ref()
                    .map(ModelAttemptGenerationMetadata::disposition_label)
                    .map(str::to_string),
                relevant_state_fingerprint: self
                    .generation
                    .as_ref()
                    .and_then(|metadata| metadata.relevant_state_fingerprint.clone()),
                sampling_request_id: self.sampling_request_id.clone(),
                attempt_id: physical_identity.physical_attempt_id.clone(),
                retry_index: self.retry_index,
                retry_reason: self.retry_reason,
                outcome,
                request_kind: self.request_kind,
                transport: self.transport,
                connection_reused: self.connection_reused,
                baseline_generation: self.measurements.baseline_generation,
                provider_baseline: self.measurements.provider_baseline,
                previous_response_id_present: self.measurements.previous_response_id_present,
                local_projection_policy_active: self.measurements.local_projection_policy_active,
                fresh_response_id_established,
                input_tokens,
                cached_input_tokens,
                uncached_input_tokens,
                response_id: self.response_id.clone(),
                output_tokens: self
                    .terminal_usage
                    .as_ref()
                    .and_then(TokenUsage::known_output),
                reasoning_output_tokens: self
                    .terminal_usage
                    .as_ref()
                    .and_then(TokenUsage::known_reasoning_output),
                total_tokens: self
                    .terminal_usage
                    .as_ref()
                    .and_then(TokenUsage::known_total),
                tool_token_count: self.measurements.tool_token_count,
                wire_request_bytes: self.measurements.wire_request_bytes,
                logical_request_bytes: self.measurements.logical_request_bytes,
                base_instructions_bytes: self.measurements.base_instructions_bytes,
                tool_schemas_bytes: self.measurements.tool_schemas_bytes,
                conversation_history_bytes: self.measurements.conversation_history_bytes,
                current_input_bytes: self.measurements.current_input_bytes,
                repository_context_bytes: self.measurements.repository_context_bytes,
                skills_bytes: self.measurements.skills_bytes,
                other_injected_context_bytes: self.measurements.other_injected_context_bytes,
                envelope_overhead_bytes: self.measurements.envelope_overhead_bytes,
                reconciliation_residual_bytes: self.measurements.reconciliation_residual_bytes,
                prompt_context_categories: self
                    .measurements
                    .prompt_context_categories
                    .iter()
                    .map(|measurement| ModelPromptContextCategoryTelemetry {
                        category: measurement.category.to_string(),
                        serialized_bytes: measurement.serialized_bytes,
                        approx_tokens: measurement.estimated_tokens,
                        sha256: measurement.sha256.clone(),
                        unchanged_from_previous_request: measurement
                            .unchanged_from_previous_request,
                    })
                    .collect(),
                producer_selected_context_tokens,
                producer_selected_context_density_bps: self
                    .measurements
                    .density_bps(producer_selected_context_tokens),
                observed_selected_tool_schema_tokens,
                operational_relevance_proxy_tokens,
                operational_relevance_proxy_density_bps: self
                    .measurements
                    .density_bps(operational_relevance_proxy_tokens),
                tool_schema_breakdown,
                tool_result_attribution: self.measurements.tool_result_attribution.clone(),
                full_prompt_estimated_tokens: self.measurements.full_prompt_estimated_tokens,
                fixed_prefix_reuse_eligible: self.measurements.fixed_prefix_reuse_eligible,
                logical_context_tokens: self.measurements.logical_context_tokens,
                active_component_bytes: self.measurements.active_component_bytes,
                local_constructed_bytes: self.measurements.local_constructed_bytes,
                local_reused_bytes: self.measurements.local_reused_bytes,
                local_component_reuse_count: self.measurements.local_component_reuse_count,
                request_construction_us,
                queue_us,
                connection_setup_us,
                transport_us,
                dispatch_ready_us,
                stream_established_us,
                first_provider_event_us,
                first_model_output_us,
                first_actionable_output_us,
                first_visible_output_us,
                stream_delivery_json,
                completed_us,
            });
        if !self.session_telemetry.model_attempt_logging_enabled() {
            return;
        }
        for receipt in self.measurements.stable_context_manifest.filtering_receipts() {
            tracing::info!(target: "codex_core::client", { event.name = "codex.stable_context.filtering_receipt",
                sampling_request_id = %self.sampling_request_id, attempt_id = %physical_identity.physical_attempt_id,
                kind = receipt.kind.as_str(), semantic_id = %receipt.identity.semantic_id,
                disposition = receipt.disposition.as_str(), active = receipt.active },
                "sampling history filtering disposition (separate from assembled prompt)");
        }
        for component in self.measurements.stable_context_manifest.components() {
            self.session_telemetry
                .model_context_component(&ModelContextComponentTelemetry {
                    sampling_request_id: self.sampling_request_id.clone(),
                    attempt_id: physical_identity.physical_attempt_id.clone(),
                    retry_index: self.retry_index,
                    kind: component.kind.as_str().to_string(),
                    contract_version: component.identity.contract_version,
                    semantic_id: component.identity.semantic_id.clone(),
                    content_hash: short_hash(&component.identity.content_hash),
                    serialized_bytes: component.identity.serialized_bytes,
                    approx_tokens: component.identity.approx_tokens,
                    active: component.active,
                    disposition: component.disposition.as_str().to_string(),
                    local_reused: component.local_reused,
                    baseline_generation: self.measurements.baseline_generation,
                    provider_baseline: self.measurements.provider_baseline,
                    previous_response_id_present: self.measurements.previous_response_id_present,
                    local_projection_policy_active: self
                        .measurements
                        .local_projection_policy_active,
                    fresh_response_id_established,
                });
        }
    }
}

fn finish_queue_span(offsets: &mut ModelAttemptOffsets, now_us: u64) {
    if let Some(started_us) = offsets.queue_started_us.take() {
        offsets.queue_us = offsets
            .queue_us
            .saturating_add(now_us.saturating_sub(started_us));
    }
}

/// A safe pre-dispatch retry sends nothing on the failed dial. Fold that dial and its
/// backoff into connection setup and move dispatch-ready to the retry, so post-dispatch
/// offsets (TTFT included) exclude client-side recovery. Phase totals are unchanged.
fn redispatch_offsets(offsets: &mut ModelAttemptOffsets, now_us: u64) {
    offsets.provider_observations = None;
    offsets.token_receipts = None;
    offsets.response_silence = None;
    offsets.request_send_started_ns = None;
    offsets.response_headers_received_ns = None;
    offsets.first_response_body_byte_ns = None;
    offsets.provider_processing_us = None;
    offsets.stream_established_us = None;
    offsets.websocket_send_duration_us = None;
    offsets.websocket_first_message_us = None;
    offsets.first_provider_event_us = None;
    finish_queue_span(offsets, now_us);
    if let Some(previous_us) = offsets.dispatch_ready_us.replace(now_us) {
        offsets.connection_setup_us = offsets
            .connection_setup_us
            .saturating_add(now_us.saturating_sub(previous_us));
    }
}

/// Renders the per-category breakdown for the local cache-diagnostics event.
///
/// Only categories that contributed bytes are listed, so an ordinary request
/// does not carry fourteen zeroed entries. `changed` reports the comparison
/// against the preceding request, which is what identifies the category that
/// invalidated a cached prefix; it is omitted when no baseline existed. Values
/// are counts and the category's domain-separated hash, never prompt text.
fn compact_prompt_context_categories(
    measurements: &[PromptContextMeasurement],
    baseline_compared: bool,
) -> String {
    let entries = measurements
        .iter()
        .filter(|measurement| measurement.serialized_bytes > 0)
        .map(|measurement| {
            serde_json::json!({
                "category": measurement.category,
                "bytes": measurement.serialized_bytes,
                "tokens": measurement.estimated_tokens,
                "sha256": measurement.sha256,
                // Absent rather than `true` on the first request of a session:
                // with no predecessor every category is trivially "changed",
                // which would otherwise read as cache churn.
                "changed": baseline_compared
                    .then_some(!measurement.unchanged_from_previous_request),
            })
        })
        .collect::<Vec<_>>();
    serde_json::to_string(&entries).unwrap_or_else(|_| "[]".to_string())
}

fn model_attempt_phase_durations(offsets: &ModelAttemptOffsets) -> (u64, u64, Option<u64>) {
    let local_end = offsets
        .dispatch_ready_us
        .or(offsets.completed_us)
        .unwrap_or_default();
    let queue_us = offsets.queue_us.min(local_end);
    let request_construction_us = local_end
        .saturating_sub(queue_us)
        .saturating_sub(offsets.connection_setup_us);
    let transport_us = offsets
        .stream_established_us
        .zip(offsets.dispatch_ready_us)
        .map(|(established_us, dispatched_us)| {
            offsets
                .connection_setup_us
                .saturating_add(established_us.saturating_sub(dispatched_us))
        });
    (request_construction_us, queue_us, transport_us)
}

impl Drop for ModelAttemptGuard {
    fn drop(&mut self) {
        self.finish(ModelAttemptOutcome::Cancelled, None, None, &SelectedOutputTools::default());
    }
}

enum ModelAttemptState {
    Ready(Box<ModelAttemptGuard>),
    Pending(PendingModelAttempt),
}

struct PendingModelAttempt {
    essential: Box<ModelAttemptGuard>,
    turn_timing: Option<Arc<TurnTimingState>>,
    identity: ResponseAttemptIdentity,
    clock: ModelAttemptClock,
    task: AbortOnDropHandle<ModelAttemptGuard>,
    measurement_cancellation: CancellationToken,
}

impl Drop for PendingModelAttempt {
    fn drop(&mut self) {
        self.measurement_cancellation.cancel();
        if !self.task.is_finished()
            && let Some(timing) = &self.turn_timing
        {
            timing.record_model_request_diagnostics_unavailable(
                &self.identity.sampling_request_id,
                &self.identity.physical_attempt_id,
            );
        }
    }
}

impl ModelAttemptState {
    fn observe_response_queue<E>(
        &self,
        receiver: &mut codex_api::response_event_channel::ResponseEventReceiver<E>,
        stage: &'static str,
    ) {
        let guard = match self {
            Self::Ready(guard) => guard.as_ref(),
            Self::Pending(pending) => pending.essential.as_ref(),
        };
        if let Some(timing) = guard.turn_timing.as_ref() {
            let timing = Arc::clone(timing);
            let identity = self.response_identity();
            receiver.observe_timing(move |observation| {
                timing.record_response_queue_timing(
                    &identity.sampling_request_id,
                    &identity.physical_attempt_id,
                    stage,
                    observation,
                );
            });
        }
    }

    // Only the post-dispatch diagnostic task may wait here, not transport,
    // stream relay or capture. The measurement worker releases the permit
    // before ordered comparison, which may itself need another measurement.
    async fn acquire_diagnostic_permit() -> Arc<tokio::sync::OwnedSemaphorePermit> {
        static DIAGNOSTICS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
            std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(32)));
        Arc::new(
            Arc::clone(&DIAGNOSTICS)
                .acquire_owned()
                .await
                .expect("model request diagnostics semaphore is never closed"),
        )
    }

    fn pending(
        mut essential: ModelAttemptGuard,
        task: tokio::task::JoinHandle<ModelAttemptGuard>,
        measurement_cancellation: CancellationToken,
        turn_timing: Option<Arc<TurnTimingState>>,
    ) -> Self {
        essential.turn_timing = turn_timing.clone();
        Self::Pending(PendingModelAttempt {
            identity: essential.response_identity(),
            clock: essential.clock(),
            essential: Box::new(essential),
            turn_timing,
            task: AbortOnDropHandle::new(task),
            measurement_cancellation,
        })
    }

    fn response_identity(&self) -> ResponseAttemptIdentity {
        match self {
            Self::Ready(attempt) => attempt.physical_response_identity(),
            Self::Pending(pending) => pending.essential.physical_response_identity(),
        }
    }

    fn prepared_identity(&self) -> ResponseAttemptIdentity {
        match self {
            Self::Ready(attempt) => attempt.response_identity(),
            Self::Pending(pending) => pending.identity.clone(),
        }
    }

    fn clock(&self) -> ModelAttemptClock {
        match self {
            Self::Ready(attempt) => attempt.clock(),
            Self::Pending(pending) => pending.clock.clone(),
        }
    }

    async fn resolve(self) -> Option<ModelAttemptGuard> {
        match self {
            Self::Ready(attempt) => Some(*attempt),
            Self::Pending(mut pending) => match (&mut pending.task).await {
                Ok(mut attempt) => {
                    attempt.details_only = true;
                    attempt.provider_completed = pending.essential.provider_completed;
                    attempt.provider_success_recorded = pending.essential.provider_success_recorded;
                    Some(attempt)
                }
                Err(err) => {
                    warn!(target: "codex_core::client", error = %err, "model attempt diagnostics task failed after dispatch");
                    if let Some(timing) = pending.turn_timing.as_ref() {
                        timing.record_model_request_diagnostics_unavailable(
                            &pending.identity.sampling_request_id,
                            &pending.identity.physical_attempt_id,
                        );
                    }
                    None
                }
            },
        }
    }

    fn completion_guard(&mut self) -> &mut ModelAttemptGuard {
        match self {
            Self::Ready(guard) => guard.as_mut(),
            Self::Pending(pending) => pending.essential.as_mut(),
        }
    }

    fn record_success_before_relay(&mut self, response_id: &str, usage: Option<&TokenUsage>) {
        let guard = self.completion_guard();
        guard.provider_completed = true;
        guard.observe_terminal_usage(Some(response_id), usage);
        guard.record_terminal_outcome(ModelAttemptOutcome::Success, &guard.physical_response_identity());
        guard.provider_success_recorded = true;
    }

    fn finish_essential(
        &mut self,
        outcome: ModelAttemptOutcome,
        response_id: Option<&str>,
        usage: Option<&TokenUsage>,
        selected_tools: &SelectedOutputTools,
    ) {
        let guard = self.completion_guard();
        if !guard.provider_success_recorded {
            guard.observe_terminal_usage(response_id, usage);
        }
        guard.finish(
            outcome,
            usage.and_then(TokenUsage::known_input),
            usage.and_then(TokenUsage::known_cached_input),
            selected_tools,
        );
    }
}

impl From<ModelAttemptGuard> for ModelAttemptState {
    fn from(attempt: ModelAttemptGuard) -> Self {
        Self::Ready(Box::new(attempt))
    }
}

async fn resolve_model_attempt(
    attempt: &mut Option<ModelAttemptState>,
) -> Option<ModelAttemptGuard> {
    attempt.take()?.resolve().await
}

fn finish_failed_model_attempt(attempt: &mut Option<ModelAttemptState>, selected_tools: SelectedOutputTools) {
    finish_failed_model_attempt_with_usage(attempt, selected_tools, None, None);
}

fn finish_failed_model_attempt_with_usage(
    attempt: &mut Option<ModelAttemptState>,
    selected_tools: SelectedOutputTools,
    response_id: Option<String>,
    usage: Option<TokenUsage>,
) {
    finish_model_attempt_with_usage(
        attempt,
        selected_tools,
        response_id,
        usage,
        ModelAttemptOutcome::Failed,
    );
}

fn finish_model_attempt_with_usage(
    attempt: &mut Option<ModelAttemptState>,
    selected_tools: SelectedOutputTools,
    response_id: Option<String>,
    usage: Option<TokenUsage>,
    outcome: ModelAttemptOutcome,
) {
    if let Some(mut attempt) = attempt.take() {
        attempt.clock().mark_completed();
        attempt.finish_essential(
            outcome,
            response_id.as_deref(),
            usage.as_ref(),
            &selected_tools,
        );
        // Diagnostics own their lifetime, but never delay transport recovery.
        tokio::spawn(
            async move {
                if let Some(mut attempt) = attempt.resolve().await {
                    attempt.observe_terminal_usage(response_id.as_deref(), usage.as_ref());
                    attempt.finish(
                        outcome,
                        usage.as_ref().and_then(TokenUsage::known_input),
                        usage.as_ref().and_then(TokenUsage::known_cached_input),
                        &selected_tools,
                    );
                }
            }
            .in_current_span(),
        );
    }
}

fn attempt_offsets_are_nondecreasing(offsets: &ModelAttemptOffsets, completed_us: u64) -> bool {
    let mut previous = 0;
    for offset in [
        offsets.dispatch_ready_us,
        offsets.stream_established_us,
        offsets.first_provider_event_us,
        offsets.first_model_output_us,
        offsets.first_visible_output_us,
        Some(completed_us),
    ]
    .into_iter()
    .flatten()
    {
        if offset < previous {
            return false;
        }
        previous = offset;
    }
    offsets.first_actionable_output_us.is_none_or(|offset| {
        offsets
            .dispatch_ready_us
            .is_none_or(|dispatch| offset >= dispatch)
            && offset <= completed_us
    })
}

pub fn request_effort_for_model(
    model_info: &ModelInfo,
    effort: Option<ReasoningEffortConfig>,
) -> Option<ReasoningEffortConfig> {
    effort
        .or_else(|| model_info.default_reasoning_level.clone())
        .and_then(|effort| {
            if !matches!(
                effort,
                ReasoningEffortConfig::Ultra | ReasoningEffortConfig::Max
            ) {
                return Some(effort);
            }
            let supported = &model_info.supported_reasoning_levels;
            // Ultra is a local alias for wire Max. Older catalogs stop at xhigh;
            // do not send an unsupported Max merely because a preset requested it.
            if supported.is_empty()
                || supported.iter().any(|level| {
                    matches!(
                        level.effort,
                        ReasoningEffortConfig::Ultra | ReasoningEffortConfig::Max
                    )
                })
            {
                return Some(ReasoningEffortConfig::Max);
            }
            [
                ReasoningEffortConfig::XHigh,
                ReasoningEffortConfig::High,
                ReasoningEffortConfig::Medium,
                ReasoningEffortConfig::Low,
                ReasoningEffortConfig::Minimal,
                ReasoningEffortConfig::None,
            ]
            .into_iter()
            .find(|candidate| supported.iter().any(|level| &level.effort == candidate))
            .or_else(|| model_info.default_reasoning_level.clone())
        })
}

/// Validate already-normalized wire effort. Unknown fallback descriptors do
/// not establish which provider-defined effort values are supported.
pub fn validate_request_effort_for_model(
    model: &ModelInfo,
    effort: Option<&ReasoningEffortConfig>,
) -> std::result::Result<(), String> {
    let Some(effort) = effort else {
        return Ok(());
    };
    if model.used_fallback_model_metadata {
        tracing::debug!(model = %model.slug, "allowing effort without authoritative model metadata");
        return Ok(());
    }
    validate_reasoning_effort(&model.slug, &model.supported_reasoning_levels, effort)
}

pub fn validate_reasoning_effort(
    model: &str,
    supported: &[codex_protocol::openai_models::ReasoningEffortPreset],
    effort: &ReasoningEffortConfig,
) -> std::result::Result<(), String> {
    if supported.iter().any(|level| {
        &level.effort == effort
            || (*effort == ReasoningEffortConfig::Max
                && level.effort == ReasoningEffortConfig::Ultra)
    }) {
        return Ok(());
    }
    let choices = if supported.is_empty() {
        "none advertised; leave effort unset".to_string()
    } else {
        supported
            .iter()
            .map(|level| level.effort.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    Err(format!(
        "Reasoning effort `{effort}` is not supported for model `{model}`. Supported reasoning efforts: {choices}. Update model_reasoning_effort or the turn reasoning setting."
    ))
}

fn session_telemetry_for_request(
    session_telemetry: &SessionTelemetry,
    request: &ResponsesApiRequest,
) -> SessionTelemetry {
    session_telemetry.clone().with_inference_request(
        request
            .reasoning
            .as_ref()
            .and_then(|reasoning| reasoning.effort.as_ref()),
    )
}

/// Bounds model HTTP connection establishment (TCP, proxy CONNECT, TLS) like the default
/// WebSocket connect timeout. Without it a stalled handshake is only caught by the
/// response-header deadline, which must treat the request as possibly dispatched.
const MODEL_HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

fn model_http_client_builder(headers: ApiHeaderMap) -> HttpClientBuilder {
    HttpClientBuilder::new()
        .default_headers(headers)
        .with_chatgpt_cloudflare_cookie_store()
        .connect_timeout(MODEL_HTTP_CONNECT_TIMEOUT)
}

/// Thread-manager-owned HTTP transports. Conversation and WebSocket state are never shared.
/// Like individual route pools, these retain process TLS settings until their owner is replaced.
#[derive(Default)]
pub struct SharedModelHttpClients {
    pools: StdMutex<VecDeque<(HttpClientFactory, ApiHeaderMap, RouteAwareClientPool)>>,
}

impl SharedModelHttpClients {
    fn pool(&self, factory: &HttpClientFactory, headers: ApiHeaderMap) -> RouteAwareClientPool {
        const MAX_POOLS: usize = 8;
        let mut pools = self
            .pools
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(index) = pools
            .iter()
            .position(|(cached_factory, cached_headers, _)| {
                cached_factory == factory && cached_headers == &headers
            })
        {
            #[expect(
                clippy::expect_used,
                reason = "the index was selected from this deque while holding the same exclusive lock"
            )]
            let entry = pools.remove(index).expect("matched pool exists");
            let pool = entry.2.clone();
            pools.push_back(entry);
            return pool;
        }
        // Snapshot the defaults once so the cache key and the actual headers cannot diverge.
        // No network or TLS construction occurs while holding this lock; route pools are lazy.
        let pool = RouteAwareClientPool::with_builder(
            factory.clone(),
            ClientRouteClass::Api,
            model_http_client_builder(headers.clone()),
        );
        if pools.len() == MAX_POOLS {
            pools.pop_front();
        }
        pools.push_back((factory.clone(), headers, pool.clone()));
        pool
    }
}

/// Session-scoped state shared by all [`ModelClient`] clones.
///
/// This is intentionally kept minimal so `ModelClient` does not need to hold a full `Config`. Most
/// configuration is per turn and is passed explicitly to streaming/unary methods.
#[derive(Debug)]
struct ModelClientState {
    thread_id: ThreadId,
    provider: SharedModelProvider,
    auth_env_telemetry: AuthEnvTelemetry,
    exec_cache_group: Option<Uuid>,
    kdr_prompt_cache_key: Option<Arc<str>>,
    session_source: SessionSource,
    originator: String,
    model_verbosity: Option<VerbosityConfig>,
    enable_request_compression: bool,
    beta_features_header: Option<String>,
    attestation_provider: Option<Arc<dyn AttestationProvider>>,
    agent_identity_session_fallback: AgentIdentitySessionFallback,
    http_clients: RouteAwareClientPool,
    cached_websocket_transport: StdMutex<WebsocketTransportCache>,
    request_schema_cache: StdMutex<RequestSchemaSerializationCache>,
    responses_lite_prefix: StdMutex<ResponsesLitePrefixCache>,
    /// Prompt-context diagnostics ordered by request readiness across all thread sessions.
    ///
    /// Every turn-scoped [`ModelClientSession`] shares this cell, so a turn's first request is
    /// compared with the previous turn's final request instead of reporting no predecessor. The
    /// comparison still withholds reuse eligibility when the cache key, a dispatched setting such
    /// as the model or service tier, an ordered prefix section, or a fixed prefix item changed.
    prompt_context_measurements: Arc<StdMutex<PromptContextMeasurements>>,
    startup_timing: Option<Arc<codex_turn_timing::startup_timing::StartupTimingState>>,
    retained_capture: StdMutex<RetainedRequestCaptureSink>,
}

#[derive(Debug, Default)]
struct PromptContextMeasurements {
    baseline: Option<PromptContextBaseline>,
    /// Last admitted comparison-eligible completion and its request-time authority.
    latest_cache_comparison: Option<([u8; 32], String)>,
    latest_attempt: Option<String>,
    predecessor: Option<oneshot::Receiver<Option<PromptContextBaseline>>>,
}

type CacheComparisonCompletion = ([u8; 32], Arc<StdMutex<PromptContextMeasurements>>);

impl PromptContextMeasurements {
    fn begin(&mut self, physical_attempt_id: String) -> PromptContextMeasurementDispatch {
        let (sender, receiver) = oneshot::channel();
        let predecessor = self.predecessor.replace(receiver);
        self.latest_attempt = Some(physical_attempt_id.clone());
        PromptContextMeasurementDispatch {
            physical_attempt_id,
            predecessor,
            initial_baseline: self.baseline.clone(),
            sender,
        }
    }
}

struct PromptContextMeasurementDispatch {
    physical_attempt_id: String,
    predecessor: Option<oneshot::Receiver<Option<PromptContextBaseline>>>,
    initial_baseline: Option<PromptContextBaseline>,
    sender: oneshot::Sender<Option<PromptContextBaseline>>,
}

impl PromptContextMeasurementDispatch {
    async fn compare_and_publish(
        self,
        owner: &StdMutex<PromptContextMeasurements>,
        measurements: &mut ModelRequestMeasurements,
        prompt_cache_key: Option<&str>,
    ) {
        let baseline = measurements
            .compare_after_predecessor(
                self.predecessor,
                self.initial_baseline,
                prompt_cache_key,
            )
            .await;
        {
            let mut owner = owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if owner.latest_attempt.as_deref() == Some(self.physical_attempt_id.as_str()) {
                owner.baseline = baseline.clone();
            }
        }
        // Cancellation or skipped diagnostics drop this sender, making the next
        // comparison unavailable rather than reusing an unrelated older baseline.
        let _ = self.sender.send(baseline);
    }
}

#[derive(Debug, Default)]
struct WebsocketTransportCache {
    epoch: u64,
    retired: bool,
    session: Option<WebsocketSession>,
    fallback: WebsocketFallbackState,
    startup_retry_decision: Option<codex_turn_timing::retries::RetryDecisionLedger>,
}

const WEBSOCKET_FALLBACK_COOLDOWN: Duration = Duration::from_secs(60);
const WEBSOCKET_MAX_FALLBACK_COOLDOWN: Duration = Duration::from_secs(5 * 60);
const WEBSOCKET_FAILURE_WINDOW: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Default)]
struct WebsocketFallbackState {
    last_failure: Option<tokio::time::Instant>,
    cooldown: Duration,
}

impl WebsocketFallbackState {
    fn enabled(&self, now: tokio::time::Instant) -> bool {
        self.last_failure
            .is_none_or(|failed_at| now.saturating_duration_since(failed_at) >= self.cooldown)
    }

    fn record_failure(&mut self, recoverable: bool, now: tokio::time::Instant) {
        // Upgrade rejection may belong to a proxy or network that later changes.
        // Back off repeated failures, but never pin a capable provider to HTTP forever.
        self.cooldown = if !recoverable {
            WEBSOCKET_MAX_FALLBACK_COOLDOWN
        } else if self.last_failure.is_some_and(|failed_at| {
            now.saturating_duration_since(failed_at) <= WEBSOCKET_FAILURE_WINDOW
        }) {
            self.cooldown
                .saturating_mul(2)
                .min(WEBSOCKET_MAX_FALLBACK_COOLDOWN)
        } else {
            WEBSOCKET_FALLBACK_COOLDOWN
        };
        self.last_failure = Some(now);
    }
}

impl WebsocketTransportCache {
    fn record_success(&mut self, epoch: u64) {
        // A completion from before a concurrent fallback must not erase that
        // newer failure or shorten its cooldown.
        if self.epoch == epoch {
            self.fallback = WebsocketFallbackState::default();
        }
    }

    fn publish_if_current(
        &mut self,
        permit: WebsocketCachePublicationPermit,
        websocket_session: WebsocketSession,
    ) -> bool {
        if self.retired || self.epoch != permit.epoch || self.session.is_some() {
            return false;
        }
        self.session = Some(websocket_session);
        true
    }
}

#[derive(Debug, Clone, Copy)]
struct WebsocketCachePublicationPermit {
    epoch: u64,
}

const REQUEST_SCHEMA_CACHE_CAPACITY: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RequestSchemaCacheKey([u8; 32]);

#[derive(Debug, Clone)]
struct RequestSchemaCacheValue {
    tools: Arc<[serde_json::Value]>,
    text: Option<TextControls>,
}

#[derive(Debug)]
struct RequestSchemaSerializationCache {
    entries: LruCache<RequestSchemaCacheKey, RequestSchemaCacheValue>,
}

impl Default for RequestSchemaSerializationCache {
    fn default() -> Self {
        Self {
            entries: LruCache::new(
                NonZeroUsize::new(REQUEST_SCHEMA_CACHE_CAPACITY).unwrap_or(NonZeroUsize::MIN),
            ),
        }
    }
}

impl RequestSchemaSerializationCache {
    fn get(&mut self, key: RequestSchemaCacheKey) -> Option<RequestSchemaCacheValue> {
        let value = self.entries.get(&key)?.clone();
        Some(value)
    }

    fn insert(&mut self, key: RequestSchemaCacheKey, value: RequestSchemaCacheValue) {
        self.entries.put(key, value);
    }
}

fn base_developer_message(instructions: &str) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "developer".to_string(),
        content: vec![ContentItem::InputText {
            text: instructions.to_owned(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

/// The last immutable Lite envelope. Never holds conversation history or
/// request settings. A different policy, tool artifact or ordering is a miss.
#[derive(Debug, Default)]
struct ResponsesLitePrefixCache(Arc<[ResponseItem]>);

impl ResponsesLitePrefixCache {
    fn matches(&self, instructions: &str, tools: &Arc<[serde_json::Value]>, tools_first: bool) -> bool {
        let (policy, catalog) = match (tools_first, self.0.as_ref()) {
            (true, [catalog, policy]) => (Some(policy), catalog),
            (false, [policy, catalog]) => (Some(policy), catalog),
            (false, [catalog]) => (None, catalog),
            _ => return false,
        };
        matches!(catalog, ResponseItem::AdditionalTools { tools: previous, .. }
            if Arc::ptr_eq(previous, tools))
            && match policy {
                None => instructions.is_empty(),
                Some(ResponseItem::Message { content, .. }) => {
                    matches!(content.as_slice(), [ContentItem::InputText { text }]
                        if text == instructions)
                }
                Some(_) => false,
            }
    }

    fn get_or_build(
        &mut self,
        instructions: &str,
        tools: Arc<[serde_json::Value]>,
        named_openai: bool,
    ) -> (Arc<[ResponseItem]>, bool) {
        // This is the existing named-exec exception. The base policy still
        // precedes all conversation messages on both paths.
        let tools_first = named_openai && !tools.is_empty() && !instructions.is_empty();
        if self.matches(instructions, &tools, tools_first) {
            return (Arc::clone(&self.0), true);
        }

        let mut items = Vec::with_capacity(if instructions.is_empty() { 1 } else { 2 });
        if !instructions.is_empty() {
            items.push(base_developer_message(instructions));
        }
        items.push(ResponseItem::AdditionalTools {
            id: None,
            role: "developer".to_string(),
            tools,
        });
        if tools_first {
            items.swap(0, 1);
        }
        self.0 = items.into();
        (Arc::clone(&self.0), false)
    }
}

/// Resolved API client setup for a single request attempt.
///
/// Keeping this as a single bundle ensures prewarm and normal request paths
/// share the same auth/provider setup flow.
struct CurrentClientSetup {
    auth: Option<CodexAuth>,
    api_provider: ApiProvider,
    auth_policy_epoch: Option<u64>,
    api_auth: SharedAuthProvider,
    include_attestation: bool,
    agent_identity_telemetry: Option<AgentIdentityTelemetry>,
    kdr_prompt_cache_key: Option<Arc<str>>,
}

impl CurrentClientSetup {
    fn shared_prompt_cache_key(
        &self,
        model: &str,
        metadata: &CodexResponsesMetadata,
    ) -> Option<String> {
        use crate::responses_metadata::CodexResponsesRequestKind;

        if !matches!(
            metadata.request_kind,
            Some(CodexResponsesRequestKind::Turn | CodexResponsesRequestKind::Compaction(_))
        ) {
            return None;
        }
        let (installation, identity) = self.shared_cache_scope(model, metadata)?;
        let name = format!("codex:shared-prompt-cache:v1:{identity}");
        Some(Uuid::new_v5(&installation, name.as_bytes()).to_string())
    }

    /// The Responses `session-id` header is a cache-affinity input on the
    /// ChatGPT route. A distinct value can still get a warm prefix; it does not
    /// guarantee a cache miss. Within the shared accounting scope KD4 sends one
    /// value across threads. A WebSocket keeps its handshake value, so this
    /// policy does not depend on the request kind. The explicit KDR cache key
    /// takes precedence on this carrier. `thread-id` and request metadata still
    /// carry the caller's own identities.
    fn transport_session_id(&self, model: &str, metadata: &CodexResponsesMetadata) -> String {
        if let Some(key) = self.kdr_prompt_cache_key.as_deref() {
            return key.to_owned();
        }
        match self.shared_cache_scope(model, metadata) {
            Some((installation, identity)) => {
                let name = format!("codex:shared-transport-session:v1:{identity}");
                Uuid::new_v5(&installation, name.as_bytes()).to_string()
            }
            None => metadata.transport_session_id(),
        }
    }

    /// The installation namespace and identity frame of shared default accounting.
    fn shared_cache_scope(
        &self,
        model: &str,
        metadata: &CodexResponsesMetadata,
    ) -> Option<(Uuid, String)> {
        // Only the built-in Codex route with a known, directly authenticated
        // user/workspace uses shared default accounting. Do not infer support
        // from a compatible proxy, a model alias or delegated credentials.
        if self.api_provider.base_url.trim_end_matches('/')
            != codex_model_provider_info::CHATGPT_CODEX_BASE_URL
            || self.agent_identity_telemetry.is_some()
        {
            return None;
        }
        self.auth_policy_epoch?;
        let auth = self.auth.as_ref()?;
        if !matches!(auth, CodexAuth::Chatgpt(_) | CodexAuth::ChatgptAuthTokens(_)) {
            return None;
        }
        // On GPT-5.6 and later the provider handles prefix placement; the key
        // only needs to separate cache accounting, not individual sessions.
        let version = model.strip_prefix("gpt-")?.split('-').next()?;
        let (major, minor) = version.split_once('.').unwrap_or((version, "0"));
        if (major.parse::<u32>().ok()?, minor.parse::<u32>().ok()?) < (5, 6) {
            return None;
        }

        let installation = Uuid::parse_str(&metadata.installation_id).ok()?;
        let account = auth.get_account_id().filter(|id| !id.is_empty())?;
        let user = auth.get_chatgpt_user_id().filter(|id| !id.is_empty())?;
        // Length-frame the account before the user. Callers domain-separate
        // their value from each other and from named exec groups. Neither
        // identity is sent in a derived value.
        let identity = format!(
            "{}:{}:{account}{user}",
            u8::from(auth.is_fedramp_account()),
            account.len(),
        );
        Some((installation, identity))
    }

    fn cache_comparison_scope(&self) -> Option<[u8; 32]> {
        let auth = self.auth.as_ref()?;
        // Only a managed resolution supplies a request-bound lifecycle. An
        // account ID alone does not distinguish users in the same workspace.
        let epoch = self.auth_policy_epoch?;
        use crate::account_identity::AccountChangeIdentity;
        let identity = AccountChangeIdentity::from_auth(auth)?;
        let mut hasher = Sha256::new();
        hasher.update(b"CODEX-CACHE-COMPARISON-SCOPE-V1\0");
        let mut field = |bytes: &[u8]| {
            hasher.update((bytes.len() as u64).to_be_bytes());
            hasher.update(bytes);
        };
        let route = self.api_provider.url_for_path(RESPONSES_ENDPOINT);
        field(route.as_bytes());
        field(&epoch.to_be_bytes());
        field(&[u8::from(auth.uses_codex_backend()), u8::from(auth.is_fedramp_account())]);
        match identity {
            AccountChangeIdentity::Account(account) => {
                field(b"account");
                field(account.as_bytes());
            }
            AccountChangeIdentity::ApiKey(key) => {
                field(b"api-key");
                field(key.as_bytes());
            }
            AccountChangeIdentity::Headers(_) => return None,
        }
        // Include delegation/actor identity when present and the provider's
        // configured transport headers (e.g. organization and project).
        let actor = self.api_auth.connection_identity();
        field(actor.as_deref().unwrap_or_default());
        let mut headers: Vec<_> = self.api_provider.headers.iter().collect();
        headers.sort_unstable_by(|(a, av), (b, bv)| {
            (a.as_str(), av.as_bytes()).cmp(&(b.as_str(), bv.as_bytes()))
        });
        for (name, value) in headers {
            field(name.as_str().as_bytes());
            field(value.as_bytes());
        }
        // The fingerprint is used for in-memory comparison only.
        Some(hasher.finalize().into())
    }
}

pub type AttemptPreparedCallback = Arc<
    dyn Fn(
            ResponseAttemptIdentity,
        )
            -> futures::future::BoxFuture<'static, Result<Option<tokio::sync::OwnedMutexGuard<()>>>>
        + Send
        + Sync,
>;

/// Identity shared by the durable marker and full local replay capture.
#[derive(Clone, Debug)]
pub struct RetainedRequestIdentity {
    pub attempt: ResponseAttemptIdentity,
    pub turn_id: Option<String>,
    pub transport: &'static str,
    pub selected_representation: &'static str,
    pub has_sampling_boundary: bool,
}

/// The marker deliberately cannot hold request or replay data. The full
/// evidence remains local and excludes transport headers and authentication.
#[derive(Debug)]
pub enum RetainedRequestEvidence {
    PreSendMarker {
        identity: RetainedRequestIdentity,
        model: String,
    },
    Full(Box<RetainedRequestCapture>),
}

#[derive(Debug)]
pub struct RetainedRequestCapture {
    pub identity: RetainedRequestIdentity,
    pub logical_request: ResponsesApiRequest,
    pub transport_request: Option<ResponsesWsRequest>,
    pub replay_snapshot: Option<codex_conversation::context_manager::SamplingReplaySnapshot>,
    /// Whether dispatch proceeded while this capture was being retained.
    pub dispatch_overlapped: bool,
    /// Preparation may run before the marker, but the body can only publish after it.
    pub publication_gate: Option<oneshot::Receiver<()>>,
}

pub type RetainedRequestCaptureCallback = Arc<
    dyn Fn(RetainedRequestEvidence) -> futures::future::BoxFuture<'static, Result<()>> + Send + Sync,
>;

#[derive(Default)]
struct RetainedRequestCaptureSink(Option<RetainedRequestCaptureCallback>);

impl std::fmt::Debug for RetainedRequestCaptureSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RetainedRequestCaptureSink").field("enabled", &self.0.is_some()).finish()
    }
}

#[derive(Clone, Copy)]
struct RequestRouteTelemetry {
    endpoint: &'static str,
}

impl RequestRouteTelemetry {
    fn for_endpoint(endpoint: &'static str) -> Self {
        Self { endpoint }
    }
}

/// A session-scoped client for model-provider API calls.
///
/// This holds configuration and state that should be shared across turns within a Codex session
/// (auth, provider selection, thread id, transport fallback state, and the prompt-context
/// diagnostic baseline that a turn's first request is compared against).
///
/// WebSocket fallback is session-scoped. A transient failure uses HTTP for 60 seconds; repeated
/// failures exponentially extend the cooldown up to five minutes. Rejected upgrades use the
/// maximum cooldown. A new sampling request can retry WebSockets after the cooldown, even
/// within the same turn. Pre-dispatch HTTP connection recovery may also retry WebSockets after
/// cooldown; ambiguous or post-dispatch retries stay on HTTP. Only a completed WebSocket response
/// clears the failure history.
///
/// Turn-scoped settings (model selection, reasoning controls, telemetry context, and turn
/// metadata) are passed explicitly to the relevant methods to keep turn lifetime visible at the
/// call site.
///
#[derive(Debug, Clone)]
pub struct ModelClient {
    state: Arc<ModelClientState>,
    expected_managed_auth_epoch: Option<u64>,
    agent_identity_policy: AgentIdentityAuthPolicy,
    http_client_factory: HttpClientFactory,
}

/// A turn-scoped streaming session created from a [`ModelClient`].
///
/// The session establishes a Responses WebSocket connection lazily and reuses it across multiple
/// requests within the turn. It also caches per-turn state:
///
/// - The last full request, so subsequent calls can reuse incremental websocket request payloads
///   only when the current request is an incremental extension of the previous one.
/// - The `x-codex-turn-state` sticky-routing token, which must be replayed for all requests within
///   the same turn.
///
/// Create a fresh `ModelClientSession` for each Codex turn. Reusing it across turns would replay
/// the previous turn's sticky-routing token into the next turn, which violates the client/server
/// contract and can cause routing bugs.
pub struct ModelClientSession {
    client: ModelClient,
    websocket_session: WebsocketSession,
    websocket_cache_publication: Option<WebsocketCachePublicationPermit>,
    accepted_websocket_ancestry: bool,
    websocket_ancestry_auth_mode: Option<AuthMode>,
    pending_websocket_preconnect: Option<AbortOnDropHandle<Result<Option<WebsocketSession>>>>,
    /// The pending dial is a recovery-backoff prewarm: dispatch adopts only an already
    /// connected socket and otherwise connects exactly as it would without the prewarm.
    pending_websocket_preconnect_opportunistic: bool,
    preconnect_failure_setup: Option<Arc<StdMutex<Option<WebsocketSetupFingerprint>>>>,
    failed_websocket_setup: Option<WebsocketSetupFingerprint>,
    dispatched_account: Option<crate::account_identity::AccountChangeIdentity>,
    // This stream-open result only; never search older turn entries for a source.
    stream_retry_source: Option<ResponseAttemptIdentity>,
    preconnect_failure_credit: bool,
    prepared_startup_websocket_attempt: Option<PreparedStartupWebsocketAttempt>,
    /// A receipt-bearing request invalidated provider inheritance. Subsequent
    /// requests must keep using the unreplaced logical history while those
    /// substitutions remain, though they may inherit a replacement response.
    tool_history_fail_open_pending: bool,
    /// Transport selected for the current stream, including failed connection attempts.
    /// `None` means no stream has been selected yet.
    last_stream_transport: Option<ModelAttemptTransport>,
    // Per stream-open call; cancellation is conservative after transport handoff.
    request_entered_transport: bool,
    /// Connect budget for the dial that replaces a socket retired by steering,
    /// and when that budget stops applying.
    steer_redial: Option<(Instant, Duration)>,
    /// Keep HTTP recovery sticky across ambiguous or post-dispatch retries. A new logical request
    /// or pre-dispatch connection recovery may retry WebSockets after the shared cooldown.
    http_for_turn: bool,
    effective_input: Option<codex_api::ResponsesInput>,
    /// Exact source of the selected full logical input, before lossless request-local
    /// body sharing. Transport suffixes and unselected fallbacks are not consumption.
    effective_consumption_input: Option<Arc<[ResponseItem]>>,
    turn_timing: Option<Arc<TurnTimingState>>,
    startup_timing: Option<Arc<codex_turn_timing::startup_timing::StartupTimingState>>,
    logical_sampling_request_count: u32,
    /// Whether the latest dispatch advanced `logical_sampling_request_count`, so an outer
    /// replay of that same request can reuse its Initial/Continuation kind.
    last_logical_request_counted: bool,
    logical_context_hash: logical_context_hash::LogicalContextHash,
    logical_input_measurements: LogicalInputMeasurementCache,
    /// Baseline publication and pending predecessor ownership are thread-scoped together.
    /// A new turn can follow a completed response whose optional diagnostics are still pending.
    prompt_context_measurements: Arc<StdMutex<PromptContextMeasurements>>,
    /// Turn state for sticky routing.
    ///
    /// This is an `OnceLock` that stores the turn state value received from the server
    /// on turn start via the `x-codex-turn-state` response header. Once set, this value
    /// should be sent back to the server in the `x-codex-turn-state` request header for
    /// all subsequent requests within the same turn to maintain sticky routing.
    ///
    /// This is a contract between the client and server: we receive it at turn start,
    /// keep sending it unchanged between turn requests (e.g., for retries, incremental
    /// appends, or continuation requests), and must not send it between different turns.
    turn_state: Arc<OnceLock<String>>,
    predecessor_repair_affinity: Option<PredecessorRepairAffinity>,
}

struct PredecessorRepairAffinity {
    setup: WebsocketSetupFingerprint,
    model: String,
    turn_state: String,
}

#[derive(Debug, Clone)]
struct LastResponse {
    response_id: String,
    items_added: Arc<[ResponseItem]>,
}

const WEBSOCKET_HISTORY_NORMALIZATION_POLICY_VERSION: u16 = 3;
const WEBSOCKET_HISTORY_HASH_DOMAIN: &[u8] = b"codex.websocket.history.v1";
const WEBSOCKET_REQUEST_FINGERPRINT_DOMAIN: &[u8] = b"codex.websocket.request-properties.v2";
const WEBSOCKET_SETUP_FINGERPRINT_DOMAIN: &[u8] = b"codex.websocket.setup.v1";

fn omit_response_item_id_from_wire(item: &ResponseItem, strip_all_ids: bool) -> bool {
    item.id().is_some_and(|id| {
        strip_all_ids
            || !id.is_prefixed()
            || (id.len() > 64 && id.chars().take(65).count() > 64)
    })
}

/// The Responses API rejects the harness's omitted-result count on a client
/// tool search result, failing every direct-mode turn that searched. Durable
/// history keeps the count; `status` still reports an incomplete search.
fn omit_tool_search_count_from_wire(item: &ResponseItem) -> bool {
    matches!(
        item,
        ResponseItem::ToolSearchOutput { omitted_result_count: Some(_), .. }
    )
}

fn clear_tool_search_count(item: &mut ResponseItem) {
    if let ResponseItem::ToolSearchOutput { omitted_result_count, .. } = item {
        *omitted_result_count = None;
    }
}

fn normalized_websocket_history_item(
    item: &ResponseItem,
    strip_all_ids: bool,
) -> std::borrow::Cow<'_, ResponseItem> {
    // Normal and rebuilt requests can reach prefix comparison before or after
    // wire preparation. An ID or count neither path can send is not a prefix change.
    let strip_id = omit_response_item_id_from_wire(item, strip_all_ids);
    if !strip_id
        && item.internal_chat_message_metadata_passthrough().is_none()
        && !omit_tool_search_count_from_wire(item)
    {
        return std::borrow::Cow::Borrowed(item);
    }
    let mut normalized = item.clone();
    normalized.clear_internal_chat_message_metadata_passthrough();
    clear_tool_search_count(&mut normalized);
    if strip_id {
        normalized.set_id(/*new_id*/ None);
    }
    std::borrow::Cow::Owned(normalized)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CanonicalPrefixHash {
    item_count: usize,
    digest: [u8; 32],
    strip_ids: bool,
}

impl CanonicalPrefixHash {
    fn empty(strip_ids: bool) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(WEBSOCKET_HISTORY_HASH_DOMAIN);
        hasher.update(WEBSOCKET_HISTORY_NORMALIZATION_POLICY_VERSION.to_be_bytes());
        hasher.update([u8::from(strip_ids)]);
        Self {
            item_count: 0,
            digest: hasher.finalize().into(),
            strip_ids,
        }
    }

    fn from_iter<'a>(
        items: impl IntoIterator<Item = &'a ResponseItem>,
        strip_ids: bool,
    ) -> serde_json::Result<Self> {
        let mut prefix = Self::empty(strip_ids);
        prefix.extend_iter(items)?;
        Ok(prefix)
    }

    fn extend_items(&mut self, items: &[ResponseItem]) -> serde_json::Result<()> {
        self.extend_iter(items.iter())
    }

    fn extend_iter<'a>(
        &mut self,
        items: impl IntoIterator<Item = &'a ResponseItem>,
    ) -> serde_json::Result<()> {
        self.extend_iter_cancellable(items, None)
    }

    fn extend_iter_cancellable<'a>(
        &mut self,
        items: impl IntoIterator<Item = &'a ResponseItem>,
        cancellation: Option<&CancellationToken>,
    ) -> serde_json::Result<()> {
        // Reuse scratch storage within this pass, not across requests. Large
        // histories otherwise allocate and grow a fresh JSON buffer per item.
        let mut serialized = Vec::new();
        for item in items {
            if cancellation.is_some_and(CancellationToken::is_cancelled) {
                return Err(serde_json::Error::io(std::io::Error::other(
                    "websocket history hashing cancelled",
                )));
            }
            let normalized = normalized_websocket_history_item(item, self.strip_ids);
            serialized.clear();
            serde_json::to_writer(&mut serialized, &normalized)?;
            let mut hasher = Sha256::new();
            hasher.update(WEBSOCKET_HISTORY_HASH_DOMAIN);
            hasher.update(self.digest);
            hasher.update((serialized.len() as u64).to_be_bytes());
            hasher.update(&serialized);
            self.digest = hasher.finalize().into();
            self.item_count = self.item_count.saturating_add(1);
        }
        Ok(())
    }
}

/// Hashes verified against the exact current request during preparation. This
/// value travels with that request and is discarded whenever its input changes.
#[derive(Debug)]
struct VerifiedRequestHistory {
    prefix: CanonicalPrefixHash,
    properties: [u8; 32],
}

#[derive(Debug)]
struct PendingWebsocketHistory {
    task: AbortOnDropHandle<serde_json::Result<VerifiedRequestHistory>>,
    _cancel_on_drop: tokio_util::sync::DropGuard,
    stable_context_fingerprint: [u8; 32],
}

#[derive(Debug, Clone, Copy)]
struct WebsocketHistoryBaseline {
    /// Monotonic diagnostic identity for the immutable request prefix. Equality
    /// of this generation is never used as proof of model-visible equivalence.
    generation: u64,
    request_prefix: CanonicalPrefixHash,
    request_properties_fingerprint: [u8; 32],
    stable_context_fingerprint: [u8; 32],
    provider_response_id_established: bool,
    normalization_policy_version: u16,
}

/// The Responses websocket ends every connection after 60 minutes and fails any
/// response still streaming on it. Rotate at a request boundary before then.
const WEBSOCKET_ROTATION_AGE: Duration = Duration::from_secs(55 * 60);
const SPAWNED_AGENT_ATTESTATION_WAIT: Duration = Duration::from_millis(100);
/// A startup dial usually lands within this long of the first turn. Past it the connect
/// timeout is what remains (15 s by default), so the turn starts a dial of its own.
const STARTUP_DIAL_HEDGE: Duration = Duration::from_millis(400);
/// A steer retires a socket that was carrying a request moments earlier, so its
/// route is known to connect. The replacement dial gets four times that socket's
/// own handshake, and at least this long (one retransmitted SYN plus a handshake),
/// before the request moves to HTTPS through the ordinary pre-dispatch fallback.
const STEER_REDIAL_CONNECT_FLOOR: Duration = Duration::from_secs(5);
/// The bounded redial belongs to the request that follows the steer, not to a
/// later reconnect of the same session.
const STEER_REDIAL_WINDOW: Duration = Duration::from_secs(30);

fn websocket_connection_expiring(connected_at: Option<Instant>, now: Instant) -> bool {
    connected_at.is_some_and(|connected_at| {
        now.saturating_duration_since(connected_at) >= WEBSOCKET_ROTATION_AGE
    })
}

#[derive(Debug, Default)]
struct WebsocketSession {
    connection: Option<ApiWebSocketConnection>,
    /// Local transport lifetime identity, also present without startup capture.
    diagnostic_connection_id: Option<String>,
    preconnected_timing: Option<PreconnectedWebsocketTiming>,
    /// True only for the transport selected by startup-dial adoption, not a
    /// fresh turn preconnect that also reports connection reuse at dispatch.
    adopted_startup_dial: bool,
    startup_observation: Option<codex_turn_timing::startup_timing::StartupConnectionObservation>,
    /// When `connection` was established; drives rotation before the server's age limit.
    connected_at: Option<Instant>,
    /// How long `connection`'s handshake took, whichever owner dialed it.
    dial_duration: Option<Duration>,
    /// `x-codex-routing-hint` sent in this connection's handshake (diagnostic receipt only).
    routing_hint: Option<HeaderValue>,
    /// `session-id` sent in this connection's handshake.
    transport_session_id: Option<String>,
    setup_fingerprint: Option<WebsocketSetupFingerprint>,
    last_request: Option<ResponsesApiRequest>,
    /// Set only for ancestry admitted to the shared cache after a completed turn.
    cached_accepted_ancestry: bool,
    last_request_history: Option<WebsocketHistoryBaseline>,
    pending_history: Option<PendingWebsocketHistory>,
    next_history_generation: u64,
    last_response_rx: Option<oneshot::Receiver<LastResponse>>,
    last_response: Option<Arc<LastResponse>>,
    last_response_from_untraced_warmup: bool,
    connection_reused: StdMutex<bool>,
}

/// Retained on the successfully established socket, not on a sampling request.
#[derive(Debug, Default)]
struct PreconnectedWebsocketTiming {
    intervals: Vec<codex_http_client::TransportIntervalObservation>,
    actual_count: u32,
    observer_health: Option<Arc<codex_http_client::TransportObserverHealth>>,
}

impl PreconnectedWebsocketTiming {
    const LIMIT: usize = 32;

    fn observe(&mut self, interval: codex_http_client::TransportIntervalObservation) {
        self.actual_count = self.actual_count.saturating_add(1);
        if self.intervals.len() < Self::LIMIT {
            self.intervals.push(interval);
        }
    }

    fn into_diagnostics(self) -> serde_json::Value {
        use codex_protocol::timing::process_monotonic_ns_at;
        let intervals = self
            .intervals
            .into_iter()
            .filter_map(|interval| {
                let start = u64::try_from(process_monotonic_ns_at(interval.started_at)?).ok()?;
                let end = u64::try_from(process_monotonic_ns_at(interval.completed_at)?).ok()?;
                Some(serde_json::json!({
                    "phase": interval.phase,
                    "provenance": interval.provenance,
                    "outcome": interval.outcome,
                    "startedAtNs": start,
                    "completedAtNs": end,
                    "durationNs": end.checked_sub(start)?,
                }))
            })
            .collect::<Vec<_>>();
        serde_json::json!({
            "clockDomainId": codex_protocol::timing::process_clock_domain_id(),
            "actualCount": self.actual_count,
            "retentionComplete": intervals.len() == self.actual_count as usize,
            "observerHealth": self.observer_health.as_deref()
                .map(codex_http_client::transport_observer_health_diagnostics),
            "intervals": intervals,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WebsocketSetupFingerprint([u8; 32]);

/// Preserve the original failure and the setup it belongs to through startup handoff.
pub struct StartupWebsocketPreconnectFailure {
    error: CodexErr,
    setup: Option<WebsocketSetupFingerprint>,
}

impl From<CodexErr> for StartupWebsocketPreconnectFailure {
    fn from(error: CodexErr) -> Self {
        Self { error, setup: None }
    }
}

struct PreparedStartupWebsocketAttempt {
    client_setup: CurrentClientSetup,
    transport_readiness_guard: Option<TurnTimingGuard>,
    request_transformation_guard: Option<TurnTimingGuard>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StartupPrewarmClaim {
    ResponseChain,
    TransportOnly,
    Rejected,
}

// Input is compared through the normalized prefix chain. Per-request service tier,
// delivery-only stream options, diagnostic comparisons and client metadata do not
// affect previous_response_id reuse. Keep this destructuring exhaustive so new
// fields require an explicit reuse decision.
// Both equality and fingerprinting use this same ordered projection. Tool
// choice is checked separately for generation-local changes on OpenAI Responses Lite.
fn responses_request_reuse_properties(
    request: &ResponsesApiRequest,
) -> impl serde::Serialize + PartialEq + '_ {
    let ResponsesApiRequest {
        model,
        instructions,
        input: _,
        tools,
        tool_choice: _,
        parallel_tool_calls,
        reasoning,
        store,
        stream,
        include,
        service_tier: _,
        prompt_cache_key,
        prompt_cache_options: _,
        text,
        client_metadata: _,
    } = request;
    (
        model,
        instructions,
        tools,
        parallel_tool_calls,
        reasoning,
        store,
        stream,
        include,
        prompt_cache_key,
        text,
    )
}

fn responses_request_properties_fingerprint(
    request: &ResponsesApiRequest,
) -> serde_json::Result<[u8; 32]> {
    let serialized = serde_json::to_vec(&responses_request_reuse_properties(request))?;
    let mut hasher = Sha256::new();
    hasher.update(WEBSOCKET_REQUEST_FINGERPRINT_DOMAIN);
    hasher.update(WEBSOCKET_HISTORY_NORMALIZATION_POLICY_VERSION.to_be_bytes());
    hasher.update((serialized.len() as u64).to_be_bytes());
    hasher.update(serialized);
    Ok(hasher.finalize().into())
}

fn websocket_setup_fingerprint(
    provider: &ApiProvider,
    api_auth: &dyn AuthProvider,
    include_attestation: bool,
) -> Option<WebsocketSetupFingerprint> {
    let websocket_url = provider.websocket_url_for_path("responses").ok()?;
    let mut headers = provider.headers.clone();
    api_auth.try_add_connection_fingerprint_headers(&mut headers).ok()?;
    let connection_identity = api_auth.connection_identity();
    if connection_identity.is_some() {
        headers.remove(http::header::AUTHORIZATION);
    }
    let mut canonical_headers = headers
        .iter()
        .map(|(name, value)| (name.as_str().as_bytes(), value.as_bytes()))
        .collect::<Vec<_>>();
    canonical_headers.sort_unstable();

    let mut hasher = Sha256::new();
    hasher.update(WEBSOCKET_SETUP_FINGERPRINT_DOMAIN);
    hasher.update([u8::from(include_attestation)]);
    if let Some(identity) = connection_identity {
        hasher.update((identity.len() as u64).to_be_bytes());
        hasher.update(identity);
    }
    hasher.update((provider.name.len() as u64).to_be_bytes());
    hasher.update(provider.name.as_bytes());
    hasher.update((websocket_url.as_str().len() as u64).to_be_bytes());
    hasher.update(websocket_url.as_str().as_bytes());
    for (name, value) in canonical_headers {
        hasher.update((name.len() as u64).to_be_bytes());
        hasher.update(name);
        hasher.update((value.len() as u64).to_be_bytes());
        hasher.update(value);
    }
    Some(WebsocketSetupFingerprint(hasher.finalize().into()))
}

// This is intentionally not a `PartialEq` implementation: request equality includes `input` and
// `client_metadata`, while websocket reuse compares the input separately and ignores metadata.
fn responses_request_properties_match(
    previous: &ResponsesApiRequest,
    current: &ResponsesApiRequest,
) -> bool {
    responses_request_reuse_properties(previous) == responses_request_reuse_properties(current)
        && responses_request_json_serialization_matches(previous, current)
}

// Value equality ignores object insertion order, while the reuse fingerprint
// includes it. Check the JSON-bearing properties before inheriting that digest.
fn responses_request_json_serialization_matches(
    previous: &ResponsesApiRequest,
    current: &ResponsesApiRequest,
) -> bool {
    let tools_match = match (&previous.tools, &current.tools) {
        (Some(previous), Some(current)) => {
            Arc::ptr_eq(previous, current) || ordered_json_slices_match(previous, current)
        }
        (None, None) => true,
        _ => false,
    };
    fn schema(text: &Option<TextControls>) -> Option<&Arc<serde_json::Value>> {
        text.as_ref()
            .and_then(|text| text.format.as_ref())
            .map(|format| &format.schema)
    }
    tools_match
        && match (schema(&previous.text), schema(&current.text)) {
            (Some(previous), Some(current)) => {
                Arc::ptr_eq(previous, current) || ordered_json_values_match(previous, current)
            }
            (None, None) => true,
            _ => false,
        }
}

fn ordered_json_values_match(previous: &serde_json::Value, current: &serde_json::Value) -> bool {
    if std::ptr::eq(previous, current) {
        return true;
    }
    match (previous, current) {
        (serde_json::Value::Object(previous), serde_json::Value::Object(current)) => {
            previous.len() == current.len()
                && previous.iter().zip(current.iter()).all(|((previous_key, previous), (current_key, current))| {
                    previous_key == current_key && ordered_json_values_match(previous, current)
                })
        }
        (serde_json::Value::Array(previous), serde_json::Value::Array(current)) => {
            ordered_json_slices_match(previous, current)
        }
        // The workspace enables arbitrary_precision, retaining the exact lexeme.
        (serde_json::Value::Number(previous), serde_json::Value::Number(current)) => {
            previous.as_str() == current.as_str()
        }
        _ => previous == current,
    }
}

fn ordered_json_slices_match(previous: &[serde_json::Value], current: &[serde_json::Value]) -> bool {
    previous.len() == current.len()
        && previous
            .iter()
            .zip(current)
            .all(|(previous, current)| ordered_json_values_match(previous, current))
}

// Keep opaque history unchanged on the wire. Value equality alone does not
// prove that the provider saw the same declaration, arguments or error.
fn response_item_json_matches(previous: &ResponseItem, current: &ResponseItem) -> bool {
    match (previous, current) {
        (
            ResponseItem::AdditionalTools { tools: previous, .. },
            ResponseItem::AdditionalTools { tools: current, .. },
        ) => Arc::ptr_eq(previous, current) || ordered_json_slices_match(previous, current),
        (
            ResponseItem::ToolSearchOutput { tools: previous, .. },
            ResponseItem::ToolSearchOutput { tools: current, .. },
        ) => ordered_json_slices_match(previous, current),
        (
            ResponseItem::ToolSearchCall { arguments: previous, .. },
            ResponseItem::ToolSearchCall { arguments: current, .. },
        ) => ordered_json_values_match(previous, current),
        (
            ResponseItem::ImageGenerationCall { error: previous, .. },
            ResponseItem::ImageGenerationCall { error: current, .. },
        ) => match (previous, current) {
            (Some(previous), Some(current)) => ordered_json_values_match(previous, current),
            (None, None) => true,
            _ => false,
        },
        // The caller has already checked the item variant and non-JSON fields.
        _ => true,
    }
}

fn rebase_empty_startup_prewarm_stable_context(
    baseline: &mut WebsocketHistoryBaseline,
    previous_request_input_empty: bool,
    stable_context_fingerprint: [u8; 32],
) -> bool {
    if baseline.stable_context_fingerprint == stable_context_fingerprint {
        return true;
    }
    if baseline.request_prefix.item_count != 0 || !previous_request_input_empty {
        return false;
    }
    baseline.stable_context_fingerprint = stable_context_fingerprint;
    true
}

impl WebsocketSession {
    async fn is_compatible_startup_prewarm(
        &mut self,
        setup_fingerprint: Option<WebsocketSetupFingerprint>,
        request: &ResponsesApiRequest,
        stable_context_fingerprint: [u8; 32],
    ) -> bool {
        let (Some(setup_fingerprint), Some(connection), Some(previous_request), Some(baseline)) = (
            setup_fingerprint,
            self.connection.as_ref(),
            self.last_request.as_ref(),
            self.last_request_history.as_ref(),
        ) else {
            return false;
        };
        if self.setup_fingerprint != Some(setup_fingerprint)
            || connection.is_closed().await
            || !self.last_response_from_untraced_warmup
            || (self.last_response_rx.is_none() && self.last_response.is_none())
            || baseline.normalization_policy_version
                != WEBSOCKET_HISTORY_NORMALIZATION_POLICY_VERSION
            || previous_request.tool_choice != request.tool_choice
            || !responses_request_properties_match(previous_request, request)
            || responses_request_properties_fingerprint(request).ok()
                != Some(baseline.request_properties_fingerprint)
            || request.input.len() < baseline.request_prefix.item_count
        {
            return false;
        }
        if CanonicalPrefixHash::from_iter(
            request
                .input
                .iter()
                .take(baseline.request_prefix.item_count),
            baseline.request_prefix.strip_ids,
        )
        .ok()
            != Some(baseline.request_prefix)
        {
            return false;
        }

        // The startup request deliberately has an empty input prefix. It therefore cannot have
        // established any provider-side stable context: the complete first-turn input will still
        // be sent as the delta. Rebase only that empty proof to the realized first-turn manifest.
        // A non-empty warmup prefix remains fail-closed because it may already have established
        // context that the projected request omits.
        let previous_request_input_empty = previous_request.input.is_empty();
        let Some(baseline) = self.last_request_history.as_mut() else {
            return false;
        };
        rebase_empty_startup_prewarm_stable_context(
            baseline,
            previous_request_input_empty,
            stable_context_fingerprint,
        )
    }

    async fn has_compatible_startup_transport(
        &self,
        setup_fingerprint: Option<WebsocketSetupFingerprint>,
    ) -> bool {
        let (Some(setup_fingerprint), Some(connection)) =
            (setup_fingerprint, self.connection.as_ref())
        else {
            return false;
        };
        self.setup_fingerprint == Some(setup_fingerprint) && !connection.is_closed().await
    }

    fn into_transport_only(mut self) -> Self {
        self.last_request = None;
        self.cached_accepted_ancestry = false;
        self.last_request_history = None;
        self.pending_history = None;
        self.next_history_generation = 0;
        self.last_response_rx = None;
        self.last_response = None;
        self.last_response_from_untraced_warmup = false;
        self.set_connection_reused(/*connection_reused*/ false);
        self
    }

    fn set_connection_reused(&self, connection_reused: bool) {
        *self
            .connection_reused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = connection_reused;
    }

    fn connection_reused(&self) -> bool {
        *self
            .connection_reused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

enum WebsocketStreamOutcome {
    Stream(ResponseStream),
    FallbackToHttp,
}

impl ModelClient {
    #[allow(clippy::too_many_arguments)]
    /// Creates a new session-scoped `ModelClient`.
    ///
    /// All arguments are expected to be stable for the lifetime of a Codex session. Per-turn values
    /// are passed to [`ModelClientSession::stream`] (and other turn-scoped methods) explicitly. The
    /// HTTP client factory must come from the effective session configuration so every transport
    /// observes the resolved outbound proxy policy.
    pub fn new(
        auth_manager: Option<Arc<AuthManager>>,
        agent_identity_policy: AgentIdentityAuthPolicy,
        thread_id: ThreadId,
        provider_info: ModelProviderInfo,
        session_source: SessionSource,
        originator: String,
        model_verbosity: Option<VerbosityConfig>,
        enable_request_compression: bool,
            beta_features_header: Option<String>,
        attestation_provider: Option<Arc<dyn AttestationProvider>>,
        http_client_factory: HttpClientFactory,
    ) -> Self {
        let model_provider = create_model_provider(provider_info, auth_manager);
        let codex_api_key_env_enabled = model_provider
            .auth_manager()
            .as_ref()
            .is_some_and(|manager| manager.codex_api_key_env_enabled());
        let auth_env_telemetry =
            collect_auth_env_telemetry(model_provider.info(), codex_api_key_env_enabled);
        let http_clients = RouteAwareClientPool::with_builder(
            http_client_factory.clone(),
            ClientRouteClass::Api,
            model_http_client_builder(codex_login::default_client::default_headers()),
        );
        Self {
            state: Arc::new(ModelClientState {
                thread_id,
                provider: model_provider,
                auth_env_telemetry,
                // Snapshot the opt-in once, for root exec jobs only. Keep the raw
                // caller label out of metadata, headers, debug state and requests.
                exec_cache_group: if matches!(session_source, SessionSource::Exec) {
                    std::env::var("CODEX_EXEC_CACHE_GROUP")
                        .ok()
                        .filter(|group| !group.trim().is_empty())
                        .map(|group| Uuid::new_v5(&Uuid::NAMESPACE_OID, group.trim().as_bytes()))
                } else {
                    None
                },
                // Snapshot the harness input once for all clones, turns, and retries.
                kdr_prompt_cache_key: kdr_prompt_cache_key(),
                session_source,
                originator,
                model_verbosity,
                enable_request_compression,
                beta_features_header,
                attestation_provider,
                agent_identity_session_fallback: AgentIdentitySessionFallback::default(),
                http_clients,
                cached_websocket_transport: StdMutex::new(WebsocketTransportCache::default()),
                request_schema_cache: StdMutex::new(RequestSchemaSerializationCache::default()),
                responses_lite_prefix: StdMutex::default(),
                prompt_context_measurements: Arc::default(),
                startup_timing: None,
                retained_capture: StdMutex::default(),
            }),
            expected_managed_auth_epoch: None,
            agent_identity_policy,
            http_client_factory,
        }
    }

    /// Pin auxiliary work to its admitted managed identity. Provider-owned auth
    /// does not use this fence. Same-identity credential refresh remains allowed.
    pub fn with_expected_managed_auth_epoch(mut self, epoch: Option<u64>) -> Self {
        self.expected_managed_auth_epoch = epoch;
        self
    }

    fn check_expected_managed_auth_epoch(&self) -> Result<()> {
        if let Some(epoch) = self.expected_managed_auth_epoch {
            let manager = self.state.provider.auth_manager().ok_or_else(|| {
                std::io::Error::other("admitted managed model route has no authentication manager")
            })?;
            manager.check_auth_load()?;
            manager.with_policy_auth_epoch(epoch, || ())?;
        }
        Ok(())
    }

    /// Install the persistent-session capture owner, shared by normal and auxiliary requests.
    pub fn set_retained_request_capture(&self, callback: RetainedRequestCaptureCallback) {
        self.state.retained_capture.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).0 = Some(callback);
    }

    async fn retain_request_capture(&self, evidence: RetainedRequestEvidence) -> Result<()> {
        let callback = self.state.retained_capture.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).0.clone();
        // No client/session lock survives this await. Core uses a weak Session
        // reference, so retained captures cannot keep a session/task alive.
        if let Some(callback) = callback {
            callback(evidence).await?;
        }
        Ok(())
    }

    /// Start a retained capture through the session owner. This future is the
    /// receipt waiter; dropping it must not revoke post-dispatch persistence.
    fn spawn_request_capture(&self, capture: RetainedRequestCapture) -> Option<PendingRequestCapture> {
        let callback = self.state.retained_capture.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).0.clone()?;
        Some(callback(RetainedRequestEvidence::Full(Box::new(capture))))
    }

    /// Retain an immutable prepared capture concurrently with dispatch; keep
    /// a live-history capture ahead of transport so its snapshot basis holds.
    async fn retain_or_overlap_request_capture(
        &self,
        mut capture: RetainedRequestCapture,
        turn_timing: Option<&Arc<TurnTimingState>>,
    ) -> Result<Option<PendingRequestCapture>> {
        if capture.replay_snapshot.is_some() {
            // The full capture overlaps dispatch, so a storage failure on its
            // own could surface only after the request was sent. Commit a small
            // typed pre-send marker first, durable before the transport is
            // touched: if even that cannot commit, the error returns here and
            // nothing is sent. The full capture still follows concurrently and
            // its failure stays fatal.
            let pre_send_marker_guard =
                turn_timing.map(|timing| timing.begin_local_phase(TurnLocalPhase::Persistence));
            let marker = RetainedRequestEvidence::PreSendMarker {
                identity: capture.identity.clone(),
                model: capture.logical_request.model.clone(),
            };
            let (permit, publication_gate) = oneshot::channel();
            capture.dispatch_overlapped = true;
            capture.publication_gate = Some(publication_gate);
            let pending = self.spawn_request_capture(capture);
            self.retain_request_capture(marker).await?;
            drop(pre_send_marker_guard);
            // A failed preparation may already have dropped the receiver;
            // its original error remains owned by the pending capture.
            let _ = permit.send(());
            return Ok(pending);
        }
        let retained_capture_guard =
            turn_timing.map(|timing| timing.begin_local_phase(TurnLocalPhase::Persistence));
        self.retain_request_capture(RetainedRequestEvidence::Full(Box::new(capture)))
            .await?;
        drop(retained_capture_guard);
        Ok(None)
    }

    /// Attach shared transports immediately after construction, before cloning the client.
    pub fn with_shared_http_clients(
        mut self,
        shared: Option<&SharedModelHttpClients>,
    ) -> Self {
        if let Some(shared) = shared {
            #[expect(
                clippy::expect_used,
                reason = "this construction-only builder requires an unshared client; cloning before attachment violates its contract"
            )]
            let state = Arc::get_mut(&mut self.state)
                .expect("shared HTTP transports must be attached before cloning the model client");
            state.http_clients = shared.pool(
                &self.http_client_factory,
                codex_login::default_client::default_headers(),
            );
        }
        self
    }

    fn named_exec_cache_key(&self, metadata: &CodexResponsesMetadata) -> Option<String> {
        if let Some(group) = self.state.exec_cache_group
            && let Ok(installation) = Uuid::parse_str(&metadata.installation_id)
            && !matches!(metadata.request_kind, Some(crate::responses_metadata::CodexResponsesRequestKind::Auxiliary))
        {
            return Some(Uuid::new_v5(&installation, group.as_bytes()).to_string());
        }
        None
    }

    /// Attach before cloning, so regular and compaction sessions share the
    /// same once-only startup cut without retaining the owning Session.
    pub fn with_startup_timing(
        mut self,
        timing: Arc<codex_turn_timing::startup_timing::StartupTimingState>,
    ) -> Self {
        #[expect(
            clippy::expect_used,
            reason = "construction-only builder, before cloning"
        )]
        let state =
            Arc::get_mut(&mut self.state).expect("startup observer attached before cloning");
        state.startup_timing = Some(timing);
        self
    }

    /// Creates a fresh turn-scoped streaming session.
    ///
    /// This constructor does not perform network I/O itself; the session opens a websocket lazily
    /// when the first stream request is issued.
    pub fn new_session(&self) -> ModelClientSession {
        let (websocket_session, websocket_cache_publication) =
            self.take_cached_websocket_transport();
        ModelClientSession {
            client: self.clone(),
            websocket_session,
            websocket_cache_publication: Some(websocket_cache_publication),
            accepted_websocket_ancestry: false,
            websocket_ancestry_auth_mode: None,
            pending_websocket_preconnect: None,
            pending_websocket_preconnect_opportunistic: false,
            preconnect_failure_setup: None,
            failed_websocket_setup: None,
            dispatched_account: None,
            stream_retry_source: None,
            preconnect_failure_credit: false,
            prepared_startup_websocket_attempt: None,
            tool_history_fail_open_pending: false,
            last_stream_transport: None,
            request_entered_transport: false,
            steer_redial: None,
            http_for_turn: false,
            effective_input: None,
            effective_consumption_input: None,
            turn_timing: None,
            startup_timing: self.state.startup_timing.clone(),
            logical_sampling_request_count: 0,
            last_logical_request_counted: false,
            logical_context_hash: logical_context_hash::LogicalContextHash::default(),
            logical_input_measurements: LogicalInputMeasurementCache::default(),
            prompt_context_measurements: Arc::clone(&self.state.prompt_context_measurements),
            turn_state: Arc::new(OnceLock::new()),
            predecessor_repair_affinity: None,
        }
    }

    /// Creates a session whose transport may only become reusable by being adopted by a normal
    /// turn-scoped session. A losing or cancelled speculative owner must never publish on drop.
    pub fn new_speculative_session(&self) -> ModelClientSession {
        ModelClientSession {
            client: self.clone(),
            websocket_session: WebsocketSession::default(),
            websocket_cache_publication: None,
            accepted_websocket_ancestry: false,
            websocket_ancestry_auth_mode: None,
            pending_websocket_preconnect: None,
            pending_websocket_preconnect_opportunistic: false,
            preconnect_failure_setup: None,
            failed_websocket_setup: None,
            dispatched_account: None,
            stream_retry_source: None,
            preconnect_failure_credit: false,
            prepared_startup_websocket_attempt: None,
            tool_history_fail_open_pending: false,
            last_stream_transport: None,
            request_entered_transport: false,
            steer_redial: None,
            http_for_turn: false,
            effective_input: None,
            effective_consumption_input: None,
            turn_timing: None,
            startup_timing: None,
            logical_sampling_request_count: 0,
            last_logical_request_counted: false,
            logical_context_hash: logical_context_hash::LogicalContextHash::default(),
            logical_input_measurements: LogicalInputMeasurementCache::default(),
            prompt_context_measurements: Arc::clone(&self.state.prompt_context_measurements),
            turn_state: Arc::new(OnceLock::new()),
            predecessor_repair_affinity: None,
        }
    }

    /// Shutdown permanently revokes late turn-session cache publication.
    pub fn retire_transport_cache(&self) {
        let retired = {
            let mut cache = self.state.cached_websocket_transport.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cache.retired = true;
            cache.epoch = cache.epoch.wrapping_add(1);
            cache.session.take()
        };
        drop(retired);
    }

    fn take_cached_websocket_transport(
        &self,
    ) -> (WebsocketSession, WebsocketCachePublicationPermit) {
        let mut cache = self
            .state
            .cached_websocket_transport
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            cache.session.take().unwrap_or_default(),
            WebsocketCachePublicationPermit { epoch: cache.epoch },
        )
    }

    fn try_store_cached_websocket_transport(
        &self,
        permit: WebsocketCachePublicationPermit,
        websocket_session: WebsocketSession,
        accepted_ancestry: bool,
    ) -> bool {
        // An unfinished response still owns the socket. Its mapper cancellation
        // is asynchronous, so publishing it here can race the next turn's health
        // check and turn local cancellation into a provider/fallback failure.
        if websocket_session
            .connection
            .as_ref()
            .is_none_or(ApiWebSocketConnection::has_active_response)
        {
            return false;
        }
        let mut cache = self
            .state
            .cached_websocket_transport
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !cache.fallback.enabled(tokio::time::Instant::now()) {
            return false;
        }
        let websocket_session = if accepted_ancestry {
            let mut websocket_session = websocket_session;
            websocket_session.cached_accepted_ancestry = true;
            websocket_session.set_connection_reused(/*connection_reused*/ false);
            websocket_session
        } else {
            websocket_session.into_transport_only()
        };
        cache.publish_if_current(permit, websocket_session)
    }

    pub fn force_http_fallback(&self, session_telemetry: &SessionTelemetry) -> bool {
        self.activate_http_fallback(session_telemetry, /*recoverable*/ false)
    }

    fn activate_http_fallback(
        &self,
        session_telemetry: &SessionTelemetry,
        recoverable: bool,
    ) -> bool {
        let mut cache = self
            .state
            .cached_websocket_transport
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now = tokio::time::Instant::now();
        let activated =
            self.state.provider.info().supports_websockets && cache.fallback.enabled(now);
        cache.fallback.record_failure(recoverable, now);
        // Invalidate cached and in-flight publishers atomically with the fallback decision.
        cache.epoch = cache.epoch.wrapping_add(1);
        cache.session = None;
        drop(cache);
        if activated {
            warn!(target: "codex_core::client", "falling back to HTTP");
            session_telemetry.counter(
                "codex.transport.fallback_to_http",
                /*inc*/ 1,
                &[("from_wire_api", "responses_websocket")],
            );
        }

        activated
    }

    fn build_responses_compatibility_headers(
        &self,
        responses_metadata: &CodexResponsesMetadata,
    ) -> ApiHeaderMap {
        responses_metadata.compatibility_headers()
    }

    fn build_ws_client_metadata(
        &self,
        responses_metadata: &CodexResponsesMetadata,
        use_responses_lite: bool,
    ) -> HashMap<String, String> {
        let mut client_metadata = responses_metadata.client_metadata();
        if use_responses_lite {
            client_metadata.insert(
                WS_REQUEST_HEADER_RESPONSES_LITE_CLIENT_METADATA_KEY.to_string(),
                "true".to_string(),
            );
        }
        client_metadata
    }

    async fn generate_attestation_header_for(&self, include_attestation: bool) -> Option<HeaderValue> {
        if !include_attestation {
            return None;
        }

        self.state
            .attestation_provider
            .as_ref()?
            .header_for_request(AttestationContext {
                thread_id: self.state.thread_id,
            })
            .await
    }

    fn build_reasoning(
        model_info: &ModelInfo,
        request_effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
    ) -> Option<Reasoning> {
        if request_effort.is_some() || model_info.supports_reasoning_summaries {
            Some(Reasoning {
                // Sampling and compaction callers resolve their raw
                // configured effort exactly once. In particular, do not feed an
                // already-normalized request effort (such as ultra -> max) back
                // through model capability normalization here.
                effort: request_effort,
                summary: if !model_info.supports_reasoning_summaries
                    || summary == ReasoningSummaryConfig::None
                {
                    None
                } else {
                    Some(summary)
                },
                // When Responses Lite is disabled, leave context at the provider's
                // model-specific default.
                context: model_info
                    .use_responses_lite
                    .then_some(ReasoningContext::AllTurns),
            })
        } else {
            None
        }
    }

    fn request_schema_cache_key(
        prompt: &Prompt,
        verbosity: Option<VerbosityConfig>,
    ) -> serde_json::Result<RequestSchemaCacheKey> {
        let artifact_digest = prompt.tools.digest();
        let tool_identity = prompt
            .digests
            .tools
            .filter(|digest| *digest == artifact_digest)
            .unwrap_or(artifact_digest);
        // Cache the representation the provider actually receives. Using
        // Value equality here would also merge differently ordered properties.
        let schema_identity = prompt.request_output_schema_identity()?;
        let serialized = serde_json::to_vec(&(tool_identity, schema_identity, verbosity))?;
        let mut hasher = Sha256::new();
        hasher.update(b"codex.request-schema-cache.v3");
        hasher.update((serialized.len() as u64).to_be_bytes());
        hasher.update(serialized);
        Ok(RequestSchemaCacheKey(hasher.finalize().into()))
    }

    fn request_schema_components(
        &self,
        prompt: &Prompt,
        verbosity: Option<VerbosityConfig>,
    ) -> Result<RequestSchemaCacheValue> {
        let key = Self::request_schema_cache_key(prompt, verbosity)?;
        {
            let mut cache = self
                .state
                .request_schema_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(value) = cache.get(key) {
                trace!(target: "codex_core::client", "request schema serialization cache hit");
                return Ok(value);
            }
        }

        let value = RequestSchemaCacheValue {
            tools: prompt.tools.responses_api_tools()?,
            text: prompt.request_text_controls(verbosity),
        };
        let mut cache = self
            .state
            .request_schema_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(value) = cache.get(key) {
            // Another request populated the same immutable entry while this
            // request serialized outside the lock.
            return Ok(value);
        }
        cache.insert(key, value.clone());
        Ok(value)
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_responses_request(
        &self,
        setup: &CurrentClientSetup,
        prompt: &Prompt,
        model_info: &ModelInfo,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &CodexResponsesMetadata,
    ) -> Result<ResponsesApiRequest> {
        self.build_responses_request_with_input(
            setup,
            prompt,
            model_info,
            effort,
            summary,
            service_tier,
            responses_metadata,
            /* use_stable_context_fallback */ false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_responses_request_with_input(
        &self,
        setup: &CurrentClientSetup,
        prompt: &Prompt,
        model_info: &ModelInfo,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &CodexResponsesMetadata,
        use_stable_context_fallback: bool,
    ) -> Result<ResponsesApiRequest> {
        self.build_responses_request_with_fallbacks(
            setup,
            prompt,
            model_info,
            effort,
            summary,
            service_tier,
            responses_metadata,
            use_stable_context_fallback,
            /* use_tool_history_fallback */ false,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn build_responses_request_with_fallbacks(
        &self,
        setup: &CurrentClientSetup,
        prompt: &Prompt,
        model_info: &ModelInfo,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &CodexResponsesMetadata,
        use_stable_context_fallback: bool,
        use_tool_history_fallback: bool,
    ) -> Result<ResponsesApiRequest> {
        validate_request_effort_for_model(model_info, effort.as_ref())
            .map_err(CodexErr::InvalidRequest)?;
        model_info.validate_explicit_flex(service_tier.as_deref())
            .map_err(CodexErr::InvalidRequest)?;
        // The sparse wire projection below owns both downsize and Lite stripping.
        let (source, formatted) =
            prompt.formatted_request_projection(use_stable_context_fallback, use_tool_history_fallback);
        // Saved updates remain durable, but must not reach an unsupported model/provider.
        // Continuation compaction requests can reuse the same effort updates
        // as their source turn. Custom standalone summaries retain their old projection.
        let keep_update_for_compaction = matches!(
            responses_metadata.request_kind,
            Some(crate::responses_metadata::CodexResponsesRequestKind::Compaction(metadata))
                if metadata.retains_effort_updates()
        );
        let strip_configuration_updates = !self.state.provider.info().is_openai()
            || !model_info.use_responses_lite
            || !model_info.supports_reasoning_effort_updates
            || self.state.session_source.is_non_root_agent()
            || matches!(self.state.session_source, SessionSource::Internal(_))
            || matches!(effort.as_ref(), Some(ReasoningEffortConfig::Custom(_)))
            || !(keep_update_for_compaction
                || matches!(
                    responses_metadata.request_kind,
                    Some(crate::responses_metadata::CodexResponsesRequestKind::Turn)
                ));
        if !model_info
            .input_modalities
            .contains(&codex_protocol::openai_models::InputModality::Image)
        {
            let image_count = crate::image_preparation::image_input_count(&source);
            if image_count != 0 {
                return Err(CodexErr::Fatal(format!(
                    "Model {} cannot receive {image_count} required image attachment(s); select an image-capable model.",
                    model_info.slug,
                )));
            }
        }
        let mut input = crate::image_preparation::for_model_image_detail_async(
            source,
            formatted,
            model_info.supports_image_detail_original,
            model_info.use_responses_lite,
        ).await.map_err(|error| CodexErr::InvalidRequest(error.to_string()))?;
        if strip_configuration_updates
            && input.iter().any(|item| matches!(item, ResponseItem::ConfigurationUpdate { .. }))
        {
            input = input.iter()
                .filter(|item| !matches!(item, ResponseItem::ConfigurationUpdate { .. }))
                .cloned()
                .collect::<Vec<_>>()
                .into();
        }
        let is_openai = self.state.provider.info().is_openai();
        if !is_openai {
            input.rewrite_items(|item| {
                item.internal_chat_message_metadata_passthrough().map(|_| {
                    let mut rewritten = item.clone();
                    rewritten.clear_internal_chat_message_metadata_passthrough();
                    rewritten
                })
            });
        }
        let verbosity = if model_info.support_verbosity {
            self.state.model_verbosity.or(model_info.default_verbosity)
        } else {
            if self.state.model_verbosity.is_some() {
                warn!(target: "codex_core::client",
                    "model_verbosity is set but ignored as the model does not support verbosity: {}",
                    model_info.slug
                );
            }
            None
        };
        let RequestSchemaCacheValue { tools, text } =
            self.request_schema_components(prompt, verbosity)?;
        let named_cache_key = self.named_exec_cache_key(responses_metadata);
        let (instructions, input, tools) = if model_info.use_responses_lite {
            let (prefix, reused) = self
                .state
                .responses_lite_prefix
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_or_build(
                    &prompt.base_instructions,
                    tools,
                    is_openai && named_cache_key.is_some(),
                );
            trace!(target: "codex_core::client", reused, "assembled Responses Lite prefix");
            // A new session's first request reuses the provider cache only
            // through the tool catalog, and only when every item before it
            // matches a recent request on the route. Send workspace-independent
            // multi-agent context before the catalog so that reuse covers it;
            // workspace-specific context stays after the catalog.
            let hoisted = if matches!(
                prefix.as_ref(),
                [ResponseItem::Message { .. }, ResponseItem::AdditionalTools { .. }]
            ) {
                codex_conversation::stable_context::envelope_shared_context_indices(input.history_iter())
            } else {
                Vec::new()
            };
            (
                Arc::<str>::default(),
                input.with_shared_envelope(prefix).with_hoisted_history(1, hoisted),
                None,
            )
        } else if is_openai
            && setup.api_provider.base_url.trim_end_matches('/')
                == codex_model_provider_info::CHATGPT_CODEX_BASE_URL
            && model_info.slug == "gpt-6.2-sol"
            && !prompt.base_instructions.is_empty()
            && matches!(
                responses_metadata.request_kind,
                Some(crate::responses_metadata::CodexResponsesRequestKind::Turn)
            )
        {
            // Standard GPT-6.2 puts top-level instructions after cacheable input.
            // Keep the stable policy at the head of history, as with Lite. Its
            // content now participates in the normal incremental prefix check.
            (
                Arc::<str>::default(),
                input.with_shared_envelope(
                    vec![base_developer_message(&prompt.base_instructions)].into(),
                ),
                Some(tools),
            )
        } else {
            (Arc::clone(&prompt.base_instructions), input, Some(tools))
        };
        let reasoning = Self::build_reasoning(model_info, effort, summary);
        let mut include = if reasoning.is_some() {
            vec!["reasoning.encrypted_content".to_string()]
        } else {
            Vec::new()
        };
        if self.state.provider.info().request_output_logprobs == Some(true) && !model_info.use_responses_lite {
            include.push("message.output_text.logprobs".to_string());
        }
        let prompt_cache_key = Some(
            setup.kdr_prompt_cache_key.as_deref().map(str::to_owned)
                .or(named_cache_key)
                .or_else(|| {
                    if is_openai {
                        setup.shared_prompt_cache_key(&model_info.slug, responses_metadata)
                    } else {
                        None
                    }
                })
                .unwrap_or_else(|| responses_metadata.prompt_cache_routing_id()),
        );
        let service_tier = self.state.provider.info().responses_service_tier(
            &setup.api_provider.base_url,
            model_info,
            service_tier,
        );
        let request = ResponsesApiRequest {
            model: model_info.slug.clone(),
            instructions,
            input,
            tools,
            tool_choice: prompt.responses_tool_choice().to_string(),
            // Responses Lite requires this field to be false even when the model
            // advertises parallel tool calls. Apply the constraint here for both
            // HTTP and WebSocket requests, including fallback requests.
            parallel_tool_calls: prompt.parallel_tool_calls && !model_info.use_responses_lite,
            reasoning,
            store: setup.api_provider.is_azure_responses_endpoint(),
            stream: true,
            include,
            service_tier,
            prompt_cache_key,
            prompt_cache_options: None,
            text,
            client_metadata: Some(responses_metadata.client_metadata()),
        };
        Ok(request)
    }

    /// Diagnostics are metadata only. Resolve their authority at dispatch,
    /// not when composing a speculative or unsupported request.
    fn attach_cache_comparison(
        &self,
        setup: &CurrentClientSetup,
        model_info: &ModelInfo,
        request: &mut ResponsesApiRequest,
    ) -> Option<CacheComparisonCompletion> {
        if !self.state.provider.info().is_openai() {
            return None;
        }
        // The first-party Codex route accepts Lite comparisons on HTTP and WebSocket.
        // Keep the prior Lite behavior for arbitrary endpoint overrides.
        if model_info.use_responses_lite
            && setup.api_provider.base_url.trim_end_matches('/')
                != codex_model_provider_info::CHATGPT_CODEX_BASE_URL
        {
            return None;
        }
        let version = model_info.slug.strip_prefix("gpt-")?.split('-').next()?;
        let mut parts = version.split('.');
        let version = (parts.next()?.parse::<u32>().ok()?, parts.next().unwrap_or("0").parse().ok()?);
        if version < (5, 6) {
            return None;
        }
        let scope = setup.cache_comparison_scope()?;
        let owner = &self.state.prompt_context_measurements;
        request.prompt_cache_options = owner.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .latest_cache_comparison.as_ref()
            .filter(|(previous_scope, _)| *previous_scope == scope)
            .map(|(_, id)| codex_api::PromptCacheOptions { comparison_response_id: id.clone() });
        Some((scope, Arc::clone(owner)))
    }

    fn strip_all_response_item_ids(&self) -> bool {
        !self.state.provider.info().is_openai()
    }

    fn prepare_response_items_for_request(&self, input: &mut codex_api::ResponsesInput) {
        let strip_all_ids = self.strip_all_response_item_ids();
        // Keep durable IDs intact in history, including legacy IDs that
        // cannot be sent to the provider.
        input.rewrite_items(|item| {
            let omit_id = omit_response_item_id_from_wire(item, strip_all_ids);
            if !omit_id && !omit_tool_search_count_from_wire(item) {
                return None;
            }
            let mut rewritten = item.clone();
            if omit_id {
                rewritten.set_id(/*new_id*/ None);
            }
            clear_tool_search_count(&mut rewritten);
            Some(rewritten)
        });
    }

    /// Returns whether the Responses-over-WebSocket transport is active for this session.
    ///
    /// WebSocket use is controlled by provider capability and session-scoped fallback state.
    pub fn responses_websocket_enabled(&self) -> bool {
        self.state.provider.info().supports_websockets
            && self
                .state
                .cached_websocket_transport
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .fallback
                .enabled(tokio::time::Instant::now())
    }

    pub fn startup_websocket_enabled(&self) -> bool {
        // Synchronous scheduling hint only. The dial checks the actual snapshot
        // again after async auth resolution, including after unauthorized recovery.
        self.responses_websocket_enabled()
            && self.startup_attestation_ready(self.state.provider.supports_attestation())
    }

    fn startup_attestation_ready(&self, include_attestation: bool) -> bool {
        !include_attestation
            || self.state.attestation_provider.as_ref()
                .is_none_or(|provider| provider.supports_startup_requests())
    }

    /// Returns auth + provider configuration resolved from the current session auth state.
    ///
    /// This centralizes setup used by both prewarm and normal request paths so they stay in
    /// lockstep when auth/provider resolution changes.
    async fn current_client_setup(&self) -> Result<CurrentClientSetup> {
        self.check_expected_managed_auth_epoch()?;
        let setup = self
            .state
            .provider
            .resolve_client_setup(ProviderAuthScope {
                agent_identity_policy: self.agent_identity_policy,
                session_source: self.state.session_source.clone(),
                agent_identity_session_fallback: self.state.agent_identity_session_fallback.clone(),
            })
            .await?;
        // Setup can await login/refresh. Do not publish results for a new
        // identity; an accepted managed setup also carries its epoch at send.
        self.check_expected_managed_auth_epoch()?;
        let provider = self.state.provider.info();
        let include_attestation = self.state.provider.supports_attestation_for_auth(setup.auth.as_ref());
        // Never forward the harness value to API-key endpoints or compatible proxies.
        let kdr_prompt_cache_key = if provider.is_openai()
            && setup.api_provider.base_url.trim_end_matches('/')
                == codex_model_provider_info::CHATGPT_CODEX_BASE_URL
        {
            self.state.kdr_prompt_cache_key.clone()
        } else {
            None
        };
        Ok(CurrentClientSetup {
            auth: setup.auth,
            include_attestation,
            api_provider: setup.api_provider,
            api_auth: setup.resolved_auth.auth,
            auth_policy_epoch: setup.resolved_auth.policy_epoch,
            agent_identity_telemetry: setup.resolved_auth.agent_identity_telemetry,
            kdr_prompt_cache_key,
        })
    }

    fn build_api_transport(&self) -> ReqwestTransport {
        // Resolve the first route under the same transport deadline as redirects
        // and dispatch. An eager lookup would run outside that deadline.
        ReqwestTransport::from_client_pool(self.state.http_clients.clone())
    }

    pub async fn prewarm_auth(&self) -> Result<()> {
        self.current_client_setup().await.map(|_| ())
    }

    /// Opens a websocket connection using the same header and telemetry wiring as normal turns.
    ///
    /// Both startup prewarm and in-turn `needs_new` reconnects call this path so handshake
    /// behavior remains consistent across both flows.
    #[allow(clippy::too_many_arguments)]
    async fn connect_websocket(
        &self,
        session_telemetry: &SessionTelemetry,
        api_provider: codex_api::Provider,
        api_auth: SharedAuthProvider,
        responses_metadata: &CodexResponsesMetadata,
        auth_context: AuthRequestTelemetryContext,
        request_route_telemetry: RequestRouteTelemetry,
        routing_hint: Option<HeaderValue>,
        transport_session_id: &str,
        include_attestation: bool,
        connect_budget: Option<Duration>,
    ) -> std::result::Result<ApiWebSocketConnection, ApiError> {
        let websocket_telemetry = ModelClientSession::build_websocket_telemetry(
            session_telemetry,
            auth_context.clone(),
            request_route_telemetry,
            self.state.auth_env_telemetry.clone(),
        );
        // A caller's budget can only shorten the provider's own limit.
        let provider_timeout = self.state.provider.info().websocket_connect_timeout();
        let websocket_connect_timeout =
            connect_budget.map_or(provider_timeout, |budget| budget.min(provider_timeout));
        let start = Instant::now();
        let deadline = tokio::time::sleep(websocket_connect_timeout).deadline();
        let result = match tokio::time::timeout_at(deadline, async {
            let mut headers = self
                .build_websocket_headers(responses_metadata, transport_session_id, include_attestation)
                .await;
            if let Some(routing_hint) = routing_hint {
                headers.insert(X_CODEX_ROUTING_HINT_HEADER, routing_hint);
            }
            ApiWebSocketResponsesClient::new(api_provider, api_auth)
                .connect_with_deadline(
                    &self.http_client_factory,
                    headers,
                    codex_login::default_client::default_headers(),
                    /*turn_state*/ None,
                    Some(websocket_telemetry),
                    deadline,
                )
                .await
        })
        .await
        {
            Ok(result) => result,
            Err(_) => Err(ApiError::Transport(TransportError::ConnectionTimeout)),
        };
        let error_message = result.as_ref().err().map(telemetry_api_error_message);
        let response_debug = result
            .as_ref()
            .err()
            .map(extract_response_debug_context_from_api_error)
            .unwrap_or_default();
        let status = result.as_ref().err().and_then(api_error_http_status);
        session_telemetry.record_websocket_connect(
            start.elapsed(),
            status,
            error_message.as_deref(),
            auth_context.auth_header_attached,
            auth_context.auth_header_name,
            auth_context.retry_after_unauthorized,
            auth_context.recovery_mode,
            auth_context.recovery_phase,
            request_route_telemetry.endpoint,
            /*connection_reused*/ false,
            response_debug.request_id.as_deref(),
            response_debug.cf_ray.as_deref(),
            response_debug.auth_error.as_deref(),
            response_debug.auth_error_code.as_deref(),
            auth_context.agent_identity_telemetry(),
        );
        emit_feedback_request_tags_with_auth_env(
            &FeedbackRequestTags {
                endpoint: request_route_telemetry.endpoint,
                auth_header_attached: auth_context.auth_header_attached,
                auth_header_name: auth_context.auth_header_name,
                auth_mode: auth_context.auth_mode,
                auth_retry_after_unauthorized: Some(auth_context.retry_after_unauthorized),
                auth_recovery_mode: auth_context.recovery_mode,
                auth_recovery_phase: auth_context.recovery_phase,
                auth_connection_reused: Some(false),
                auth_request_id: response_debug.request_id.as_deref(),
                auth_cf_ray: response_debug.cf_ray.as_deref(),
                auth_error: response_debug.auth_error.as_deref(),
                auth_error_code: response_debug.auth_error_code.as_deref(),
                auth_recovery_followup_success: auth_context
                    .retry_after_unauthorized
                    .then_some(result.is_ok()),
                auth_recovery_followup_status: auth_context
                    .retry_after_unauthorized
                    .then_some(status)
                    .flatten(),
            },
            &self.state.auth_env_telemetry,
        );
        result
    }

    /// Builds websocket handshake headers for both prewarm and turn-time reconnect.
    async fn build_websocket_headers(
        &self,
        responses_metadata: &CodexResponsesMetadata,
        transport_session_id: &str,
        include_attestation: bool,
    ) -> ApiHeaderMap {
        let mut headers = build_responses_headers(
            self.state.beta_features_header.as_deref(),
            /*turn_state*/ None,
        );
        add_originator_header(&mut headers, self.state.originator.as_str());
        if let Ok(header_value) = HeaderValue::from_str(&responses_metadata.thread_id) {
            headers.insert("x-client-request-id", header_value);
        }
        headers.extend(build_session_headers(
            Some(transport_session_id.to_string()),
            Some(responses_metadata.thread_id.to_string()),
        ));
        headers.extend(self.build_responses_compatibility_headers(responses_metadata));
        if let Some(header_value) = self.generate_attestation_header_for(include_attestation).await {
            headers.insert(X_OAI_ATTESTATION_HEADER, header_value);
        }
        headers.insert(
            OPENAI_BETA_HEADER,
            HeaderValue::from_static(RESPONSES_WEBSOCKETS_V2_BETA_HEADER_VALUE),
        );
        if self.state.provider.info().is_openai() {
            headers.insert(
                X_RESPONSESAPI_INCLUDE_TIMING_METRICS_HEADER,
                HeaderValue::from_static("true"),
            );
        }
        headers
    }
}

impl Drop for ModelClientSession {
    fn drop(&mut self) {
        let Some(permit) = self.websocket_cache_publication.take() else {
            return;
        };
        // Local preparation can exit even after selecting a transport. Return
        // the prior accepted chain only if it survived until transport handoff.
        let unused_ancestry = !self.request_entered_transport
            && self.websocket_session.cached_accepted_ancestry;
        let newly_accepted_ancestry = self.accepted_websocket_ancestry
            && self.client.state.provider.info().is_openai()
            && matches!(
                self.websocket_ancestry_auth_mode,
                Some(AuthMode::Chatgpt | AuthMode::ChatgptAuthTokens)
            )
            && matches!(
                self.dispatched_account.as_ref(),
                Some(crate::account_identity::AccountChangeIdentity::Account(_))
            )
            && matches!(
                self.last_stream_transport,
                Some(ModelAttemptTransport::ResponsesWebsocket)
            )
            && !self.tool_history_fail_open_pending
            && !self.websocket_session.last_response_from_untraced_warmup
            && self.websocket_session.setup_fingerprint.is_some()
            && self.get_last_response().is_some_and(|response| !response.response_id.is_empty());
        let websocket_session = std::mem::take(&mut self.websocket_session);
        self.client.try_store_cached_websocket_transport(
            permit,
            websocket_session,
            unused_ancestry || newly_accepted_ancestry,
        );
    }
}

impl ModelClientSession {
    /// The turn accepted its final reply. The next turn may inherit completed
    /// ancestry only after the normal socket, request, and exact-prefix checks.
    /// The sticky routing token remains in this turn's session.
    pub fn mark_accepted_websocket_ancestry(&mut self) {
        self.accepted_websocket_ancestry = true;
    }

    pub fn revoke_cache_publication(&mut self) {
        self.websocket_cache_publication = None;
    }

    pub fn set_turn_timing(&mut self, turn_timing: Arc<TurnTimingState>) {
        self.turn_timing = Some(turn_timing);
    }

    pub fn dispatched_account(&self) -> Option<&crate::account_identity::AccountChangeIdentity> {
        self.dispatched_account.as_ref()
    }

    /// Consume the identity associated with the immediately returned stream open.
    /// For a stream error, the caller must bind this to that stream's result.
    pub fn take_stream_retry_source(&mut self) -> Option<ResponseAttemptIdentity> {
        self.stream_retry_source.take()
    }

    pub fn set_startup_timing(
        &mut self,
        timing: Arc<codex_turn_timing::startup_timing::StartupTimingState>,
    ) {
        self.startup_timing = Some(timing);
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn claim_startup_prewarm(
        &mut self,
        mut prewarmed_session: ModelClientSession,
        prompt: &Prompt,
        model_info: &ModelInfo,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &CodexResponsesMetadata,
    ) -> Result<StartupPrewarmClaim> {
        prewarmed_session.revoke_cache_publication();
        if !Arc::ptr_eq(&self.client.state, &prewarmed_session.client.state)
            || self.http_for_turn
            || !self.client.responses_websocket_enabled()
        {
            return Ok(StartupPrewarmClaim::Rejected);
        }

        let transport_readiness_guard = self
            .turn_timing
            .as_ref()
            .map(|timing| timing.begin_local_phase(TurnLocalPhase::TransportReadiness));
        let client_setup = self.client.current_client_setup().await?;
        let request_transformation_guard = self
            .turn_timing
            .as_ref()
            .map(|timing| timing.begin_local_phase(TurnLocalPhase::RequestTransformation));
        let request = self.client.build_responses_request(
            &client_setup,
            prompt,
            model_info,
            effort,
            summary,
            service_tier,
            responses_metadata,
        ).await?;
        let setup_fingerprint =
            websocket_setup_fingerprint(
                &client_setup.api_provider,
                client_setup.api_auth.as_ref(),
                client_setup.include_attestation,
            );
        let compatible = prewarmed_session
            .websocket_session
            .is_compatible_startup_prewarm(
                setup_fingerprint,
                &request,
                prompt.stable_context_manifest.fingerprint(),
            )
            .await;
        let transport_compatible = compatible
            || prewarmed_session
                .websocket_session
                .has_compatible_startup_transport(setup_fingerprint)
                .await;

        self.prepared_startup_websocket_attempt = Some(PreparedStartupWebsocketAttempt {
            client_setup,
            transport_readiness_guard,
            request_transformation_guard,
        });
        if !transport_compatible {
            return Ok(StartupPrewarmClaim::Rejected);
        }

        let adopted_session = std::mem::take(&mut prewarmed_session.websocket_session);
        if let Some(observation) = &adopted_session.startup_observation {
            observation.claimed();
        }
        let adopted_session = if compatible {
            adopted_session
        } else {
            // Request-property or non-empty-prefix incompatibility must discard response IDs and
            // history, but the already-authenticated socket is still valid for the real request.
            adopted_session.into_transport_only()
        };
        let replaced_session = std::mem::replace(&mut self.websocket_session, adopted_session);
        drop(replaced_session);
        Ok(if compatible {
            StartupPrewarmClaim::ResponseChain
        } else {
            StartupPrewarmClaim::TransportOnly
        })
    }

    fn reset_websocket_session(&mut self) {
        self.websocket_session.connection = None;
        self.websocket_session.diagnostic_connection_id = None;
        self.websocket_session.preconnected_timing = None;
        self.websocket_session.adopted_startup_dial = false;
        if let Some(observation) = self.websocket_session.startup_observation.take() {
            observation.release("connection_reset");
        }
        self.websocket_session.connected_at = None;
        self.websocket_session.dial_duration = None;
        self.websocket_session.routing_hint = None;
        self.websocket_session.transport_session_id = None;
        self.websocket_session.setup_fingerprint = None;
        self.invalidate_incremental_history("websocket reset");
        self.websocket_session
            .set_connection_reused(/*connection_reused*/ false);
    }

    /// Preserve completed ancestry if steering superseded local preparation.
    /// After transport handoff, the socket may still be draining the abandoned
    /// response and must not be reused or counted as a provider failure.
    pub fn interrupt_response_for_steering(&mut self) -> bool {
        if !self.request_entered_transport {
            return false;
        }
        // Only a socket that carried this request proves the route. An HTTP
        // request or an unmeasured handshake keeps the provider's full timeout.
        let retired_dial = self
            .websocket_session
            .connection
            .as_ref()
            .filter(|_| {
                self.last_stream_transport == Some(ModelAttemptTransport::ResponsesWebsocket)
            })
            .and(self.websocket_session.dial_duration);
        self.reset_websocket_session();
        self.steer_redial = retired_dial.map(|dial| {
            (
                Instant::now() + STEER_REDIAL_WINDOW,
                dial.saturating_mul(4).max(STEER_REDIAL_CONNECT_FLOOR),
            )
        });
        true
    }

    /// Retires a rejected or closed websocket so recovery reconnects without
    /// abandoning WebSockets for the session.
    ///
    /// The sticky turn-state token is dropped so it cannot route the next
    /// request back to the backend that rejected it or closed the stream.
    pub fn replace_websocket_for_recovery(&mut self) {
        self.reset_websocket_session();
        self.turn_state = Arc::new(OnceLock::new());
        self.predecessor_repair_affinity = None;
    }

    /// A missing predecessor invalidates response history, not the turn's route.
    /// Replay the routing token only if the next WebSocket uses the same setup and model.
    pub fn replace_websocket_after_predecessor_eviction(&mut self) {
        let affinity = self
            .websocket_session
            .setup_fingerprint
            .zip(self.websocket_session.last_request.as_ref())
            .and_then(|(setup, request)| {
                let turn_state = self.turn_state.get().or_else(|| {
                    self.predecessor_repair_affinity
                        .as_ref()
                        .filter(|affinity| affinity.setup == setup && affinity.model == request.model)
                        .map(|affinity| &affinity.turn_state)
                })?;
                Some(PredecessorRepairAffinity {
                    setup,
                    model: request.model.clone(),
                    turn_state: turn_state.clone(),
                })
            });
        self.replace_websocket_for_recovery();
        self.predecessor_repair_affinity = affinity;
    }

    /// Invalidates request-prefix reuse without discarding a healthy transport.
    ///
    /// Callers use this for compaction, truncation, rollback, reinjection,
    /// history replacement, and any model-visible state change. Reconnects and
    /// request-property/model changes are also guarded locally below.
    pub fn invalidate_incremental_history(&mut self, reason: &'static str) {
        self.prepared_startup_websocket_attempt = None;
        if let Some(baseline) = self.websocket_session.last_request_history.as_ref() {
            trace!(target: "codex_core::client",
                reason,
                history_generation = baseline.generation,
                "invalidating websocket incremental history"
            );
        }
        self.websocket_session.last_request = None;
        self.websocket_session.cached_accepted_ancestry = false;
        self.websocket_session.last_request_history = None;
        self.websocket_session.pending_history = None;
        self.websocket_session.last_response_rx = None;
        self.websocket_session.last_response = None;
        self.websocket_session.last_response_from_untraced_warmup = false;
        self.websocket_session.next_history_generation = self
            .websocket_session
            .next_history_generation
            .wrapping_add(1)
            .max(1);
    }

    /// Central invalidation for an unknown realized context baseline. This
    /// disables every provider-held inheritance path while retaining a healthy
    /// transport for the next complete request.
    pub fn invalidate_provider_history_inheritance(&mut self, reason: &'static str) {
        self.invalidate_incremental_history(reason);
        // Provider inheritance and local diagnostics have separate lifetimes.
        // Keep the last dispatched measurement (including an unfinished
        // predecessor) so the full replay can report exactly where it diverged.
        // These measurements never authorize previous_response_id reuse.
    }

    fn compute_websocket_history(
        request: &ResponsesApiRequest,
        strip_ids: bool,
        cancellation: Option<&CancellationToken>,
    ) -> serde_json::Result<VerifiedRequestHistory> {
        let mut prefix = CanonicalPrefixHash::empty(strip_ids);
        prefix.extend_iter_cancellable(request.input.iter(), cancellation)?;
        Ok(VerifiedRequestHistory {
            prefix,
            properties: responses_request_properties_fingerprint(request)?,
        })
    }

    async fn resolve_pending_websocket_history(&mut self) {
        let Some(pending) = self.websocket_session.pending_history.take() else {
            return;
        };
        let proof = match pending.task.await {
            Ok(proof) => proof,
            Err(err) => {
                trace!(target: "codex_core::client", %err, "websocket history hashing task unavailable");
                return;
            }
        };
        self.remember_verified_request_history(pending.stable_context_fingerprint, proof);
    }

    fn remember_verified_request_history(
        &mut self,
        stable_context_fingerprint: [u8; 32],
        proof: serde_json::Result<VerifiedRequestHistory>,
    ) {
        self.websocket_session.next_history_generation = self
            .websocket_session
            .next_history_generation
            .wrapping_add(1)
            .max(1);
        let generation = self.websocket_session.next_history_generation;
        self.websocket_session.last_request_history =
            match proof {
                Ok(VerifiedRequestHistory {
                    prefix: request_prefix,
                    properties: request_properties_fingerprint,
                }) => {
                    Some(WebsocketHistoryBaseline {
                        generation,
                        request_prefix,
                        request_properties_fingerprint,
                        stable_context_fingerprint,
                        provider_response_id_established: false,
                        normalization_policy_version:
                            WEBSOCKET_HISTORY_NORMALIZATION_POLICY_VERSION,
                    })
                }
                Err(err) => {
                    trace!(target: "codex_core::client",
                        history_generation = generation,
                        %err,
                        "websocket history hashing unavailable; retaining full-comparison fallback"
                    );
                    None
                }
            };
    }

    #[allow(clippy::too_many_arguments)]
    /// Builds shared Responses API transport options and request-body options.
    ///
    /// Keeping option construction in one place ensures request-scoped headers are consistent
    /// regardless of transport choice.
    async fn build_responses_options(
        &self,
        responses_metadata: &CodexResponsesMetadata,
        transport_session_id: String,
        compression: Compression,
        use_responses_lite: bool,
        include_attestation: bool,
    ) -> Result<ApiResponsesOptions> {
        // A provider returning no header is distinct from a timed-out provider.
        let attestation = tokio::time::timeout(
            self.client.state.provider.info().websocket_connect_timeout(),
            self.client.generate_attestation_header_for(include_attestation),
        )
        .await
        .map_err(|_| CodexErr::RequestTimeout)?;
        Ok(ApiResponsesOptions {
            session_id: Some(transport_session_id),
            thread_id: Some(responses_metadata.thread_id.to_string()),
            session_source: Some(self.client.state.session_source.clone()),
            extra_headers: {
                let mut headers = build_responses_headers(
                    self.client.state.beta_features_header.as_deref(),
                    Some(&self.turn_state),
                );
                add_originator_header(&mut headers, self.client.state.originator.as_str());
                headers.extend(
                    self.client
                        .build_responses_compatibility_headers(responses_metadata),
                );
                if let Some(header_value) = attestation {
                    headers.insert(X_OAI_ATTESTATION_HEADER, header_value);
                }
                add_responses_lite_header(&mut headers, use_responses_lite);
                headers
            },
            compression,
            turn_state: Some(Arc::clone(&self.turn_state)),
        })
    }

    fn get_incremental_items_with_history(
        &self,
        request: &ResponsesApiRequest,
        last_response: Option<&LastResponse>,
        allow_empty_delta: bool,
    ) -> Option<(Vec<ResponseItem>, Option<VerifiedRequestHistory>)> {
        let previous_request = self.websocket_session.last_request.as_ref()?;
        // Responses Lite carries the catalog in input, where the prefix check
        // still protects it. Tool choice gates the current frame, not the
        // previously processed input. Restore tools only after a completed,
        // accepted turn that actually supplied a catalog.
        let lite_tool_choice_transition = self.client.state.provider.info().is_openai()
            && request.tools.is_none()
            && match (previous_request.tool_choice.as_str(), request.tool_choice.as_str()) {
                ("auto", "none") => true,
                ("none", "auto") => self.websocket_session.cached_accepted_ancestry
                    && previous_request.input.prepended_items().iter().any(|item| {
                        matches!(item, ResponseItem::AdditionalTools { tools, .. } if !tools.is_empty())
                    }),
                _ => false,
            };
        if !responses_request_properties_match(previous_request, request)
            || (previous_request.tool_choice != request.tool_choice && !lite_tool_choice_transition)
        {
            trace!(target: "codex_core::client", "incremental request failed, websocket reuse properties didn't match");
            return None;
        }

        if let Some(baseline) = self.websocket_session.last_request_history.as_ref()
            && baseline.normalization_policy_version
                == WEBSOCKET_HISTORY_NORMALIZATION_POLICY_VERSION
        {
            // Exact equality above covers the same exhaustive property projection
            // as this fingerprint. The baseline and previous request are installed
            // together, so reserializing the unchanged properties proves nothing new.
            let current_properties_fingerprint = baseline.request_properties_fingerprint;

            let mut expected_prefix = baseline.request_prefix;
            if let Some(response) = last_response
                && let Err(err) = expected_prefix.extend_items(&response.items_added)
            {
                trace!(target: "codex_core::client",
                    ?err,
                    "response-prefix hashing unavailable; using full comparison"
                );
                return self.get_incremental_items_full_compare(
                    previous_request,
                    request,
                    last_response,
                    allow_empty_delta,
                )
                .map(|items| (items, None));
            }
            if request.input.len() < expected_prefix.item_count {
                trace!(target: "codex_core::client", "incremental request failed, incompatible request length");
                return None;
            };
            // Exact normalized comparison proves the unchanged prefix without
            // serializing it again. Extend the already trusted digest only for
            // new response/input items, and carry it through remember().
            let incremental_items = self.get_incremental_items_full_compare(
                previous_request, request, last_response, allow_empty_delta,
            )?;
            let mut prefix = expected_prefix;
            let verified = prefix
                .extend_iter(request.input.iter().skip(expected_prefix.item_count))
                .ok()
                .map(|()| VerifiedRequestHistory {
                    prefix,
                    properties: current_properties_fingerprint,
                });
            return Some((
                incremental_items,
                verified,
            ));
        }

        self.get_incremental_items_full_compare(
            previous_request,
            request,
            last_response,
            allow_empty_delta,
        )
        .map(|items| (items, None))
    }

    /// Correctness fallback for missing/unknown hash state. Compare the
    /// normalized prefix without materializing copies of both histories.
    fn get_incremental_items_full_compare(
        &self,
        previous_request: &ResponsesApiRequest,
        request: &ResponsesApiRequest,
        last_response: Option<&LastResponse>,
        allow_empty_delta: bool,
    ) -> Option<Vec<ResponseItem>> {
        let response_items =
            last_response.map_or(&[][..], |response| response.items_added.as_ref());
        let previous_len = previous_request
            .input
            .len()
            .checked_add(response_items.len())?;
        if request.input.len() < previous_len {
            trace!(target: "codex_core::client", "incremental request failed, incompatible request length");
            return None;
        };
        let strip_ids = self.client.strip_all_response_item_ids();
        if !previous_request
            .input
            .iter()
            .chain(response_items)
            .zip(request.input.iter().take(previous_len))
            .all(|(previous, current)| {
                (previous == current
                    || normalized_websocket_history_item(previous, strip_ids)
                        == normalized_websocket_history_item(current, strip_ids))
                    && response_item_json_matches(previous, current)
            })
        {
            trace!(target: "codex_core::client", "incremental request failed, items didn't match");
            return None;
        }
        if !allow_empty_delta && request.input.len() == previous_len {
            return None;
        }
        Some(request.input.iter().skip(previous_len).cloned().collect())
    }

    fn get_last_response(&mut self) -> Option<Arc<LastResponse>> {
        if let Some(receiver) = self.websocket_session.last_response_rx.as_mut() {
            match receiver.try_recv() {
                Ok(response) => {
                    self.websocket_session.last_response = Some(Arc::new(response));
                    self.websocket_session.last_response_rx = None;
                }
                Err(TryRecvError::Closed) => self.websocket_session.last_response_rx = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        let response = self.websocket_session.last_response.clone();
        if response
            .as_ref()
            .is_some_and(|last_response| !last_response.response_id.is_empty())
            && let Some(baseline) = self.websocket_session.last_request_history.as_mut()
        {
            baseline.provider_response_id_established = true;
        }
        response
    }

    fn substitutions_overlap_provider_history(
        &self,
        substitutions: &[codex_conversation::tool_history::ToolHistorySubstitution],
        response: &LastResponse,
        wire_index: impl Fn(usize) -> usize,
    ) -> bool {
        let previous = self.websocket_session.last_request.as_ref();
        let previous_len = previous.map_or(0, |request| request.input.len());
        codex_conversation::tool_history::substitutions_overlap_items(substitutions, |index| {
            let index = wire_index(index);
            if index < previous_len {
                previous.and_then(|request| request.input.get_item(index))
            } else {
                response.items_added.get(index - previous_len)
            }
        })
    }

    async fn prepare_websocket_request(
        &mut self,
        mut payload: ResponseCreateWsRequest,
        request: &ResponsesApiRequest,
        prompt: &Prompt,
        mut build_tool_history_fail_open_request: Option<
            std::pin::Pin<Box<dyn std::future::Future<Output = Result<ResponsesApiRequest>> + Send + '_>>,
        >,
    ) -> Result<(
        ResponsesWsRequest,
        Option<ResponsesApiRequest>,
        Option<VerifiedRequestHistory>,
    )> {
        // Appended context changes the manifest without changing the inherited
        // prefix. The request-property and normalized-prefix checks below are
        // authoritative; a manifest change alone must not discard that proof.
        let tool_history_substitutions = prompt.tool_history_substitutions_for_request(
            /* use_stable_context_fallback */ false,
        );
        // Preparation can be abandoned by admission or steering. Do not make its
        // selected projection sticky or retire the completed predecessor yet.
        let tool_history_fail_open_pending =
            self.tool_history_fail_open_pending && !tool_history_substitutions.is_empty();
        let mut logical_request_override = None;
        if tool_history_fail_open_pending {
            let build_fallback_request =
                build_tool_history_fail_open_request.take().ok_or_else(|| {
                    CodexErr::Fatal(
                        "tool-history fail-open replay is missing its rebuilt request".to_string(),
                    )
                })?;
            let fallback_request = build_fallback_request.await?;
            payload.input = fallback_request.input.clone();
            logical_request_override = Some(fallback_request);
        }
        let effective_request = logical_request_override.as_ref().unwrap_or(request);
        let last_response = self.get_last_response();
        let Some(last_response) = last_response else {
            return Ok((
                ResponsesWsRequest::ResponseCreate(payload),
                logical_request_override,
                None,
            ));
        };
        if !tool_history_substitutions.is_empty() && !tool_history_fail_open_pending {
            // Substitutions index the prepared conversation, not the wire input.
            // Formatting preserves item positions, but request composition can
            // remove configuration updates and prepend the Responses Lite envelope,
            // which can carry hoisted history items.
            let envelope_len = request.input.prepended_items().len();
            let mut removed_updates = Vec::new();
            if request.input.len() - envelope_len < prompt.input.len() {
                removed_updates.extend(
                    prompt.input.iter().enumerate().filter_map(|(index, item)| {
                        matches!(item, ResponseItem::ConfigurationUpdate { .. }).then_some(index)
                    }),
                );
            }
            let wire_index = |index| {
                request.input.history_wire_index(
                    index - removed_updates.partition_point(|&update| update < index),
                )
            };
            if !codex_conversation::tool_history::substitutions_match_items(
                tool_history_substitutions,
                |index| request.input.get_item(wire_index(index)),
            ) {
                trace!(target: "codex_core::client", "completed-tool substitution metadata did not match request input");
            }
            if self.substitutions_overlap_provider_history(
                tool_history_substitutions,
                &last_response,
                wire_index,
            ) {
                let build_fallback_request =
                    build_tool_history_fail_open_request.take().ok_or_else(|| {
                        CodexErr::Fatal(
                            "tool-history rebase is missing its fail-open request".to_string(),
                        )
                    })?;
                let fallback_request = build_fallback_request.await?;
                debug_assert!(
                    !tool_history_substitutions.iter().any(|substitution| {
                        fallback_request.input.iter().any(|item| {
                            codex_conversation::tool_history::canonical_textual_output_identity(item)
                                .is_some_and(|(call_id, text)| {
                                    call_id == substitution.call_id
                                        && codex_conversation::tool_history::sha256(text.as_bytes())
                                            == substitution.substituted_output_sha256
                                })
                        })
                    }),
                    "tool-history fail-open request retained substituted receipts"
                );
                if let Some((incremental_items, verified_history)) = self
                    .get_incremental_items_with_history(
                        &fallback_request,
                        Some(&last_response),
                        true,
                    )
                    && !last_response.response_id.is_empty()
                {
                    payload.previous_response_id = Some(last_response.response_id.clone());
                    payload.input = incremental_items.into();
                    return Ok((
                        ResponsesWsRequest::ResponseCreate(payload),
                        Some(fallback_request),
                        verified_history,
                    ));
                }
                trace!(target: "codex_core::client", "completed-tool fallback did not match inherited history");
                payload.previous_response_id = None;
                payload.input = fallback_request.input.clone();
                return Ok((
                    ResponsesWsRequest::ResponseCreate(payload),
                    Some(fallback_request),
                    None,
                ));
            }
        }
        let Some((incremental_items, verified_history)) = self.get_incremental_items_with_history(
            effective_request,
            Some(&last_response),
            /*allow_empty_delta*/ true,
        ) else {
            return Ok((
                ResponsesWsRequest::ResponseCreate(payload),
                logical_request_override,
                None,
            ));
        };

        if last_response.response_id.is_empty() {
            trace!(target: "codex_core::client", "incremental request failed, no previous response id");
            return Ok((
                ResponsesWsRequest::ResponseCreate(payload),
                logical_request_override,
                None,
            ));
        }

        Ok((
            ResponsesWsRequest::ResponseCreate(ResponseCreateWsRequest {
                previous_response_id: Some(last_response.response_id.clone()),
                input: incremental_items.into(),
                ..payload
            }),
            logical_request_override,
            verified_history,
        ))
    }

    /// Starts transport-only setup while the caller prepares the turn. The task belongs to
    /// this session: dropping the turn cancels it, and it cannot publish a cached socket.
    /// Healthy transports (including startup prewarm) remain under their current owner.
    pub async fn start_websocket_preconnect(
        &mut self,
        model_info: &ModelInfo,
        service_tier: Option<String>,
        session_telemetry: &SessionTelemetry,
        responses_metadata: &CodexResponsesMetadata,
    ) {
        if let Some(timing) = &self.turn_timing {
            timing.record_startup_dial_outcome(
                if self.client.startup_websocket_enabled() {
                    "no_startup_dial"
                } else {
                    "startup_disabled"
                },
                false,
            );
        }
        if !self.ready_for_websocket_preconnect().await {
            return;
        }
        let dial = self.websocket_preconnect_dial(
            model_info,
            service_tier,
            session_telemetry,
            responses_metadata,
        );
        self.pending_websocket_preconnect =
            Some(AbortOnDropHandle::new(tokio::spawn(dial.in_current_span())));
        self.pending_websocket_preconnect_opportunistic = false;
    }

    /// Dials the replacement socket while the retry owner waits out the backoff that
    /// follows a provider close, so the retried request does not pay connection setup
    /// after the wait. Transport-only: no request is sent and the retry deadline, budget
    /// and fallback policy are unchanged. Dispatch adopts the socket only if it is already
    /// connected; a failed or unfinished dial is discarded and dispatch connects exactly
    /// as it would without this prewarm.
    pub async fn prewarm_websocket_during_backoff(
        &mut self,
        model_info: &ModelInfo,
        service_tier: Option<String>,
        session_telemetry: &SessionTelemetry,
        responses_metadata: &CodexResponsesMetadata,
    ) {
        if !self.ready_for_websocket_preconnect().await {
            return;
        }
        let dial = self.websocket_preconnect_dial(
            model_info,
            service_tier,
            session_telemetry,
            responses_metadata,
        );
        self.pending_websocket_preconnect =
            Some(AbortOnDropHandle::new(tokio::spawn(dial.in_current_span())));
        self.pending_websocket_preconnect_opportunistic = true;
    }

    async fn ready_for_websocket_preconnect(&mut self) -> bool {
        if self.http_for_turn
            || !self.client.responses_websocket_enabled()
            || self.pending_websocket_preconnect.is_some()
        {
            return false;
        }
        if let Some(connection) = self.websocket_session.connection.as_ref() {
            if !websocket_connection_expiring(self.websocket_session.connected_at, Instant::now())
                && !connection.is_closed().await
            {
                return false;
            }
            self.reset_websocket_session();
        }
        true
    }

    fn websocket_preconnect_dial(
        &mut self,
        model_info: &ModelInfo,
        service_tier: Option<String>,
        session_telemetry: &SessionTelemetry,
        responses_metadata: &CodexResponsesMetadata,
    ) -> impl std::future::Future<Output = Result<Option<WebsocketSession>>> + Send + 'static + use<>
    {
        let mut session = self.client.new_speculative_session();
        session.startup_timing = self.startup_timing.clone();
        // Share only passive telemetry. The speculative task still owns no
        // generation/dispatch, and cancellation/publication ownership is unchanged.
        session.turn_timing = self.turn_timing.clone();
        let failure_setup = Arc::new(StdMutex::new(None));
        self.preconnect_failure_setup = Some(Arc::clone(&failure_setup));
        let model_info = model_info.clone();
        let session_telemetry = session_telemetry.clone();
        let responses_metadata = responses_metadata.clone();
        async move {
            let result = session
                .preconnect_websocket_with_attestation(
                    &model_info,
                    service_tier,
                    &session_telemetry,
                    &responses_metadata,
                    /*startup*/ false,
                )
                .await;
            if result.as_ref().err().is_some_and(|error| {
                Self::has_pending_websocket_retry_advice(error)
                    || match error {
                        CodexErr::ConnectionFailed(_) | CodexErr::RequestTimeout => true,
                        CodexErr::UnexpectedStatus(error) => error.status.is_server_error(),
                        _ => false,
                    }
            }) {
                *failure_setup
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    session.failed_websocket_setup;
            }
            Ok(result?.then(|| {
                std::mem::take(&mut session.websocket_session).into_transport_only()
            }))
        }
    }

    fn has_pending_websocket_retry_advice(error: &CodexErr) -> bool {
        error.is_retryable()
            && error.retry_after().is_some_and(|advice| !advice.remaining_delay().is_zero())
    }

    fn is_ordinary_startup_dial_failure(error: &CodexErr) -> bool {
        !Self::has_pending_websocket_retry_advice(error)
            && match error {
                CodexErr::ConnectionFailed(_) | CodexErr::RequestTimeout => true,
                CodexErr::UnexpectedStatus(error) => error.status.is_server_error(),
                _ => false,
            }
    }

    pub fn startup_websocket_preconnect_failure(
        &self,
        error: CodexErr,
    ) -> StartupWebsocketPreconnectFailure {
        StartupWebsocketPreconnectFailure {
            error,
            setup: self.failed_websocket_setup,
        }
    }

    /// Adopts the session's startup dial so the first dispatch waits only for what remains.
    /// A failed or stalled dial normally gets a fresh dial. An upgrade rejection with
    /// unexpired Retry-After advice goes to turn recovery if the endpoint/auth still match.
    pub async fn adopt_startup_preconnect(
        &mut self,
        mut startup_dial: AbortOnDropHandle<
            std::result::Result<ModelClientSession, StartupWebsocketPreconnectFailure>,
        >,
        model_info: &ModelInfo,
        service_tier: Option<String>,
        session_telemetry: &SessionTelemetry,
        responses_metadata: &CodexResponsesMetadata,
    ) {
        if !self.ready_for_websocket_preconnect().await {
            if let Some(timing) = &self.turn_timing {
                timing.record_startup_dial_outcome("preconnect_not_needed", false);
            }
            return;
        }
        if let Some(timing) = &self.turn_timing {
            timing.record_startup_dial_outcome("awaiting_startup", false);
        }
        let fresh_dial = self.websocket_preconnect_dial(
            model_info,
            service_tier,
            session_telemetry,
            responses_metadata,
        );
        let failure_setup = self.preconnect_failure_setup.clone();
        let turn_timing = self.turn_timing.clone();
        let dial_budget = STARTUP_DIAL_HEDGE.saturating_add(
            self.client.state.provider.info().websocket_connect_timeout(),
        );
        self.pending_websocket_preconnect_opportunistic = false;
        self.pending_websocket_preconnect = Some(AbortOnDropHandle::new(tokio::spawn(
            async move {
                let deadline = tokio::time::Instant::now() + dial_budget;
                let fresh_dial = async {
                    tokio::time::timeout_at(deadline, fresh_dial)
                        .await
                        .unwrap_or(Err(CodexErr::RequestTimeout))
                };
                tokio::pin!(fresh_dial);
                let mut hedged = false;
                let mut fresh_failure = None;
                let startup = match tokio::time::timeout(STARTUP_DIAL_HEDGE, &mut startup_dial).await
                {
                    Ok(startup) => startup,
                    Err(_) => {
                        hedged = true;
                        if let Some(timing) = &turn_timing {
                            timing.record_startup_dial_outcome("hedging", true);
                        }
                        tokio::select! {
                            startup = &mut startup_dial => startup,
                            fresh = &mut fresh_dial => {
                                if fresh.as_ref().is_ok_and(Option::is_some)
                                    || fresh.as_ref().is_err_and(|error| !Self::is_ordinary_startup_dial_failure(error))
                                {
                                    if let Some(timing) = &turn_timing {
                                        timing.record_startup_dial_outcome("fresh_after_hedge", true);
                                    }
                                    return fresh;
                                }
                                match tokio::time::timeout_at(deadline, &mut startup_dial).await {
                                    Ok(startup) => {
                                        fresh_failure = Some(fresh);
                                        startup
                                    }
                                    Err(_) => return fresh,
                                }
                            },
                        }
                    }
                };
                match startup {
                    Ok(Ok(mut startup_session)) => {
                        startup_session.revoke_cache_publication();
                        let mut adopted = std::mem::take(&mut startup_session.websocket_session);
                        adopted.adopted_startup_dial = adopted.connection.is_some();
                        if let Some(observation) = &adopted.startup_observation {
                            observation.claimed();
                        }
                        if let Some(timing) = &turn_timing {
                            timing.record_startup_dial_outcome("startup_adopted", hedged);
                            timing.record_ready_startup_prewarm();
                        }
                        Ok(Some(adopted.into_transport_only()))
                    }
                    Ok(Err(StartupWebsocketPreconnectFailure { error, setup })) => {
                        if let Some(timing) = &turn_timing {
                            timing.record_startup_dial_outcome("startup_failed", hedged);
                        }
                        if let (Some(failure_setup), Some(setup)) = (failure_setup, setup)
                            && Self::has_pending_websocket_retry_advice(&error)
                        {
                            // Dispatch compares this fingerprint with its current setup
                            // before the ordinary retry owner consumes the rejection.
                            *failure_setup
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(setup);
                            return Err(error);
                        }
                        warn!(target: "codex_core::client", "startup websocket preconnect failed; dialing again: {error:#}");
                        match fresh_failure {
                            Some(fresh) => fresh,
                            None => fresh_dial.await,
                        }
                    }
                    Err(error) => {
                        if let Some(timing) = &turn_timing {
                            timing.record_startup_dial_outcome("startup_join_failed", hedged);
                        }
                        warn!(target: "codex_core::client", "startup websocket preconnect join failed; dialing again: {error}");
                        match fresh_failure {
                            Some(fresh) => fresh,
                            None => fresh_dial.await,
                        }
                    }
                }
            }
            .in_current_span(),
        )));
    }

    async fn finish_websocket_preconnect(&mut self) -> Result<()> {
        let opportunistic = std::mem::take(&mut self.pending_websocket_preconnect_opportunistic);
        let Some(task) = self.pending_websocket_preconnect.take() else {
            return Ok(());
        };
        // A startup-prewarm claim may have won while preparation was running. Its socket
        // already serves this dispatch: never wait for, or fail on, the redundant dial.
        if self.websocket_session.connection.is_some() {
            drop(task);
            return Ok(());
        }
        if opportunistic && !task.is_finished() {
            // A backoff prewarm had the whole wait to connect. Never hold dispatch on a
            // stalled handshake; connect at dispatch exactly as without the prewarm.
            drop(task);
            self.preconnect_failure_setup.take();
            return Ok(());
        }
        match task.await {
            Ok(Ok(Some(transport))) if self.client.responses_websocket_enabled() => {
                self.websocket_session = transport;
            }
            Ok(Err(error)) if opportunistic && !Self::has_pending_websocket_retry_advice(&error) => {
                // An ordinary speculative failure must not switch transports.
                // With live provider advice, let dispatch check the failed setup
                // and hand the rejection to the existing retry owner instead.
                self.preconnect_failure_setup.take();
                warn!(target: "codex_core::client", "backoff websocket prewarm failed; connecting at dispatch: {error:#}");
            }
            Ok(Err(error)) if self.client.responses_websocket_enabled() => {
                // Count this connection attempt under the ordinary retry owner.
                // Discarding it would start another unaccounted connection wait
                // before that owner sees any failure. No prompt was dispatched.
                self.last_stream_transport = Some(ModelAttemptTransport::ResponsesWebsocket);
                return Err(error);
            }
            Ok(_) => {}
            Err(err) => warn!(target: "codex_core::client", "turn websocket preconnect join failed: {err}"),
        }
        Ok(())
    }

    /// Kind of the logical sampling request this dispatch carries. Compaction shares the
    /// turn's session but is not a sampling step, so it never advances the sequence.
    fn next_logical_request_kind(
        &mut self,
        responses_metadata: &CodexResponsesMetadata,
    ) -> ModelAttemptRequestKind {
        let request_kind = if self.logical_sampling_request_count == 0 {
            ModelAttemptRequestKind::Initial
        } else {
            ModelAttemptRequestKind::Continuation
        };
        let counted = !matches!(
            responses_metadata.request_kind,
            Some(crate::responses_metadata::CodexResponsesRequestKind::Compaction(_))
        );
        if counted {
            self.logical_sampling_request_count =
                self.logical_sampling_request_count.saturating_add(1);
        }
        self.last_logical_request_counted = counted;
        request_kind
    }

    /// The turn's outer recovery re-dispatches the same logical sampling request. Keep the
    /// failed dispatch's Initial/Continuation kind instead of counting another step.
    pub fn note_logical_request_replay(&mut self) {
        if std::mem::take(&mut self.last_logical_request_counted) {
            self.logical_sampling_request_count =
                self.logical_sampling_request_count.saturating_sub(1);
        }
    }

    /// Reconsider a temporary fallback at a new logical request or after a proven pre-dispatch
    /// HTTP connection failure. Callers must not use this for ambiguous or post-dispatch retries.
    /// No probe or duplicate model request is sent.
    pub fn refresh_transport_after_cooldown(&mut self) {
        if self.http_for_turn && self.client.responses_websocket_enabled() {
            self.http_for_turn = false;
            // HTTP did not establish an incremental WebSocket chain. Reconnect
            // with full input and without the failed backend's sticky routing.
            self.replace_websocket_for_recovery();
        }
    }

    /// Opportunistically preconnects a websocket before the first turn.
    ///
    /// This performs only connection setup; it never sends prompt payloads.
    pub async fn preconnect_websocket(
        &mut self,
        model_info: &ModelInfo,
        service_tier: Option<String>,
        session_telemetry: &SessionTelemetry,
        responses_metadata: &CodexResponsesMetadata,
    ) -> Result<()> {
        self.preconnect_websocket_with_attestation(
            model_info,
            service_tier,
            session_telemetry,
            responses_metadata,
            /*startup*/ true,
        )
        .await
        .map(|_| ())
    }

    async fn preconnect_websocket_with_attestation(
        &mut self,
        model_info: &ModelInfo,
        service_tier: Option<String>,
        session_telemetry: &SessionTelemetry,
        responses_metadata: &CodexResponsesMetadata,
        startup: bool,
    ) -> Result<bool> {
        self.finish_websocket_preconnect().await?;
        if !self.client.responses_websocket_enabled() {
            return Ok(false);
        }

        let provider = Arc::clone(&self.client.state.provider);
        let auth_manager = provider.auth_manager();
        let mut auth_recovery = auth_manager
            .as_ref()
            .map(AuthManager::unauthorized_recovery);
        let mut pending_retry = PendingUnauthorizedRetry::default();
        loop {
            let client_setup = self.client.current_client_setup().await?;
            if startup {
                if !self.client.startup_attestation_ready(client_setup.include_attestation) {
                    return Ok(false);
                }
            } else {
                // A spawned agent may not have its attestation client yet. Give
                // imminent attachment a bounded grace period before foreground dial.
                let state = &self.client.state;
                if client_setup.include_attestation
                    && state.session_source.is_non_root_agent()
                    && let Some(provider) = state.attestation_provider.as_ref()
                    && !provider.supports_startup_requests()
                    && tokio::time::timeout(
                        SPAWNED_AGENT_ATTESTATION_WAIT,
                        provider.wait_until_ready(AttestationContext { thread_id: state.thread_id }),
                    )
                    .await
                    .is_err()
                {
                    return Ok(false);
                }
            }
            let request_auth_for_recovery = Arc::clone(&client_setup.api_auth);
            let request_auth_snapshot = client_setup.auth.clone();
            let auth_context = AuthRequestTelemetryContext::new(
                client_setup.auth.as_ref().map(CodexAuth::auth_mode),
                client_setup.api_auth.as_ref(),
                client_setup.agent_identity_telemetry.clone(),
                pending_retry,
            );
            let routing_hint = build_routing_hint_header(
                client_setup
                    .auth
                    .as_ref()
                    .filter(|_| provider.info().is_openai()),
                &client_setup.api_provider,
                &model_info.slug,
                provider.info().responses_service_tier(
                    &client_setup.api_provider.base_url,
                    model_info,
                    service_tier.clone(),
                ).as_deref(),
            );
            let transport_session_id =
                client_setup.transport_session_id(&model_info.slug, responses_metadata);
            match self
                .websocket_connection(WebsocketConnectParams {
                    session_telemetry,
                    api_provider: client_setup.api_provider,
                    api_auth: client_setup.api_auth,
                    include_attestation: client_setup.include_attestation,
                    responses_metadata,
                    auth_context,
                    request_route_telemetry: RequestRouteTelemetry::for_endpoint(
                        RESPONSES_ENDPOINT,
                    ),
                    routing_hint,
                    transport_session_id,
                    preconnect: true,
                })
                .await
            {
                Ok(_) => return Ok(true),
                Err(ApiError::Transport(TransportError::Http {
                    status: status @ (StatusCode::FORBIDDEN | StatusCode::UPGRADE_REQUIRED),
                    ..
                })) => {
                    // An upgrade can be blocked even when ordinary HTTPS works. No prompt
                    // was sent; let HTTP report any actual authorization failure.
                    if let Some(timing) = &self.turn_timing {
                        timing.record_retry_decision_for_source(
                            None,
                            codex_turn_timing::retries::RetryTrigger::Http,
                            Some(status.as_u16()),
                            None,
                            codex_turn_timing::retries::RetryAction::FallbackHttp,
                            Some(Duration::ZERO),
                        );
                        timing.record_model_fallback();
                    } else {
                        // Startup recovery can precede allocation of any turn.
                        // Keep its single content-free pending choice with the
                        // transport owner until an actual route is selected.
                        let mut cache = self.client.state.cached_websocket_transport.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        cache.startup_retry_decision.get_or_insert_with(Default::default).plan(
                            codex_protocol::timing::process_monotonic_ns(),
                            codex_turn_timing::retries::RetryPlan {
                                generation_index: None,
                                clock_id: codex_protocol::timing::process_clock_domain_id(),
                                trigger: codex_turn_timing::retries::RetryTrigger::Http,
                                http_status: Some(status.as_u16()),
                                stream_failure: None,
                                action: codex_turn_timing::retries::RetryAction::FallbackHttp,
                                source: None,
                                backoff_ns: Some(0),
                            },
                        );
                    }
                    self.client.force_http_fallback(session_telemetry);
                    return Ok(false);
                }
                Err(ApiError::Transport(unauthorized_transport))
                    if is_recoverable_authentication_failure(&unauthorized_transport) =>
                {
                    pending_retry = PendingUnauthorizedRetry::from_recovery(
                        handle_unauthorized(
                            unauthorized_transport,
                            &mut auth_recovery,
                            &request_auth_for_recovery,
                            request_auth_snapshot.as_ref(),
                            session_telemetry,
                            &provider,
                            self.turn_timing.as_deref().map(|timing| (timing, None)),
                        )
                        .await?,
                    );
                }
                Err(err) => return Err(provider.map_api_error(err)),
            }
        }
    }
    /// Returns a websocket connection for this turn.
    #[instrument(target = "codex_core::client",
        name = "model_client.websocket_connection",
        level = "info",
        skip_all,
        fields(
            provider = %self.client.state.provider.info().name,
            wire_api = %self.client.state.provider.info().wire_api,
            transport = "responses_websocket",
            api.path = "responses",
            turn.has_metadata_header = params.responses_metadata.has_turn_metadata()
        )
    )]
    async fn websocket_connection(
        &mut self,
        params: WebsocketConnectParams<'_>,
    ) -> std::result::Result<&ApiWebSocketConnection, ApiError> {
        let WebsocketConnectParams {
            session_telemetry,
            api_provider,
            api_auth,
            include_attestation,
            responses_metadata,
            auth_context,
            request_route_telemetry,
            routing_hint,
            transport_session_id,
            preconnect,
        } = params;
        let setup_fingerprint = websocket_setup_fingerprint(&api_provider, api_auth.as_ref(), include_attestation);
        self.failed_websocket_setup = None;
        let needs_new = match self.websocket_session.connection.as_ref() {
            Some(conn) => {
                setup_fingerprint.is_none()
                    || self.websocket_session.setup_fingerprint != setup_fingerprint
                    // The provider routes by the handshake's session header.
                    || self.websocket_session.transport_session_id.as_deref()
                        != Some(transport_session_id.as_str())
                    // Preserve model routing, but service_tier is selected on each
                    // response.create, not inherited from the handshake hint.
                    || self.websocket_session.routing_hint.as_ref().map(routing_hint_model)
                        != routing_hint.as_ref().map(routing_hint_model)
                    || websocket_connection_expiring(
                        self.websocket_session.connected_at,
                        Instant::now(),
                    )
                    || conn.is_closed().await
            }
            None => true,
        };

        if needs_new {
            self.invalidate_incremental_history("websocket reconnect");
            self.websocket_session.diagnostic_connection_id = Some(Uuid::now_v7().to_string());
            self.websocket_session.preconnected_timing = None;
            // Recovery may happen in the same turn that invalidated the cache. Take a fresh
            // publication epoch before connecting, so a later fallback can still revoke it.
            // Never restore publication rights to a speculative or explicitly revoked owner.
            if let Some(permit) = self.websocket_cache_publication.as_mut() {
                permit.epoch = self
                    .client
                    .state
                    .cached_websocket_transport
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .epoch;
            }
            // The first dial after a steer is the one the user is waiting on.
            let connect_budget = self
                .steer_redial
                .take()
                .filter(|(expires, _)| Instant::now() < *expires)
                .map(|(_, budget)| budget);
            let dial_started = Instant::now();
            let connect = self.client.connect_websocket(
                session_telemetry,
                api_provider,
                api_auth,
                responses_metadata,
                auth_context,
                request_route_telemetry,
                routing_hint.clone(),
                &transport_session_id,
                include_attestation,
                connect_budget,
            );
            let (result, preconnected_timing) = if preconnect {
                // Initialize the process clock before the first connector callback,
                // even when a startup dial precedes the first turn.
                let _ = codex_protocol::timing::process_clock_domain_id();
                let health = Arc::new(codex_http_client::TransportObserverHealth::default());
                let capture = Arc::new(StdMutex::new(PreconnectedWebsocketTiming {
                    observer_health: Some(Arc::clone(&health)),
                    ..Default::default()
                }));
                let owner = Arc::clone(&capture);
                let observer: codex_http_client::TransportIntervalObserver =
                    Arc::new(move |interval| {
                        owner
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .observe(interval);
                    });
                let (result, _) = codex_http_client::capture_transport_timing_with_health(
                    connect, Some(observer), Some(health),
                ).await;
                let captured = std::mem::take(
                    &mut *capture.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
                );
                (result, Some(captured))
            } else {
                (connect.await, None)
            };
            tracing::info!(target: "codex_core::client",
                elapsed = ?dial_started.elapsed(),
                steer_budget = ?connect_budget,
                preconnect,
                connected = result.is_ok(),
                "websocket dial finished"
            );
            let new_conn = match result {
                Ok(new_conn) => new_conn,
                Err(err) => {
                    self.failed_websocket_setup = setup_fingerprint;
                    if matches!(err, ApiError::Transport(TransportError::ConnectionTimeout)) {
                        self.reset_websocket_session();
                    }
                    return Err(err);
                }
            };
            self.websocket_session.connection = Some(new_conn);
            self.websocket_session.preconnected_timing = preconnected_timing;
            // The handshake header stays fixed for this connection's lifetime; reused
            // requests are attributed to it, not to the hint their own request would build.
            self.websocket_session.routing_hint = routing_hint;
            self.websocket_session.transport_session_id = Some(transport_session_id);
            self.websocket_session.adopted_startup_dial = false;
            if let Some(observation) = self.websocket_session.startup_observation.take() {
                observation.release("connection_replaced");
            }
            self.websocket_session.startup_observation = self.startup_timing.as_ref()
                .and_then(|timing| timing.observe_connection_ready(self.websocket_cache_publication.is_none()));
            self.websocket_session.connected_at = Some(Instant::now());
            self.websocket_session.dial_duration = Some(dial_started.elapsed());
            self.websocket_session.setup_fingerprint = setup_fingerprint;
            self.websocket_session
                .set_connection_reused(/*connection_reused*/ false);
        } else {
            self.websocket_session
                .set_connection_reused(/*connection_reused*/ true);
        }

        self.websocket_session
            .connection
            .as_ref()
            .ok_or(ApiError::Stream(
                "websocket connection is unavailable".to_string(),
            ))
    }

    fn responses_request_compression(&self, auth: Option<&CodexAuth>) -> Compression {
        if self.client.state.enable_request_compression
            && auth.is_some_and(CodexAuth::uses_codex_backend)
            && self.client.state.provider.info().is_openai()
        {
            Compression::Zstd
        } else {
            Compression::None
        }
    }

    /// Streams a turn via the OpenAI Responses API.
    ///
    /// Handles reasoning summaries, verbosity, and the `text` controls used for output schemas.
    #[allow(clippy::too_many_arguments)]
    fn stream_responses_api<'a>(
        &'a mut self,
        prompt: &'a Prompt,
        model_info: &'a ModelInfo,
        session_telemetry: &'a SessionTelemetry,
        sampling_request_id: &'a str,
        request_kind: ModelAttemptRequestKind,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &'a CodexResponsesMetadata,
        attempt_prepared: Option<AttemptPreparedCallback>,
    ) -> impl std::future::Future<Output = Result<ResponseStream>> + 'a {
        Box::pin(async move {
            // A predecessor repair's affinity is scoped to its WebSocket route.
            self.predecessor_repair_affinity = None;
            let span = tracing::info_span!(target: "codex_core::client",
                "model_client.stream_responses_api",
                model = %model_info.slug,
                wire_api = %self.client.state.provider.info().wire_api,
                transport = "responses_http",
                http.method = "POST",
                api.path = "responses",
                turn.has_metadata_header = responses_metadata.has_turn_metadata()
            );
            // Instrument pointer-sized storage, not the transport state machine.
            // Keep span creation on first poll and cancellation on the caller task.
            Box::pin(async move {
                let auth_manager = self.client.state.provider.auth_manager();
                let mut auth_recovery = auth_manager
                    .as_ref()
                    .map(AuthManager::unauthorized_recovery);
                let mut pending_retry = PendingUnauthorizedRetry::default();
                let mut retry_index = 0_u32;
                loop {
                    // Include client-side composition, normalization, serialization, and transport setup
                    // in dispatch_ready_us for this physical attempt.
                    let attempt_clock = ModelAttemptClock {
                        provider_event_at_transport: true,
                        ..ModelAttemptClock::new()
                    };
                    let transport_readiness_guard = self
                        .turn_timing
                        .as_ref()
                        .map(|timing| timing.begin_local_phase(TurnLocalPhase::TransportReadiness));
                    let client_setup = self.client.current_client_setup().await?;
                    let request_auth_for_recovery = Arc::clone(&client_setup.api_auth);
                    let request_auth_snapshot = client_setup.auth.clone();
                    let transport = self.client.build_api_transport();
                    let request_auth_context = AuthRequestTelemetryContext::new(
                        client_setup.auth.as_ref().map(CodexAuth::auth_mode),
                        client_setup.api_auth.as_ref(),
                        client_setup.agent_identity_telemetry.clone(),
                        pending_retry,
                    );
                    self.dispatched_account = client_setup.auth.as_ref()
                        .and_then(crate::account_identity::AccountChangeIdentity::from_auth);
                    let compression = self.responses_request_compression(client_setup.auth.as_ref());
                    let mut options = self
                        .build_responses_options(
                            responses_metadata,
                            client_setup.transport_session_id(&model_info.slug, responses_metadata),
                            compression,
                            model_info.use_responses_lite,
                            client_setup.include_attestation,
                        )
                        .await?;

                    let request_transformation_guard = self
                        .turn_timing
                        .as_ref()
                        .map(|timing| timing.begin_local_phase(TurnLocalPhase::RequestTransformation));
                    // A transport fallback discards WebSocket ancestry, not the
                    // in-turn input representation already sent to the provider.
                    let selected_representation = if self.tool_history_fail_open_pending
                        && !prompt
                            .tool_history_substitutions_for_request(/*use_stable_context_fallback*/ false)
                            .is_empty()
                    {
                        SelectedInputRepresentation {
                            stable_context_fallback: true,
                            tool_history_fallback: true,
                        }
                    } else {
                        SelectedInputRepresentation::default()
                    };
                    let mut request = self.client.build_responses_request_with_fallbacks(
                        &client_setup,
                        prompt,
                        model_info,
                        effort.clone(),
                        summary,
                        service_tier.clone(),
                        responses_metadata,
                        selected_representation.stable_context_fallback,
                        selected_representation.tool_history_fallback,
                    ).await?;
                    let cache_comparison = self.client.attach_cache_comparison(
                        &client_setup,
                        model_info,
                        &mut request,
                    );
                    self.client
                        .prepare_response_items_for_request(&mut request.input);
                    // Same routing hint as the WebSocket handshake, so an HTTP request routes
                    // with its own model and service tier (upstream sends it on both transports).
                    let routing_hint = build_routing_hint_header(
                        client_setup
                            .auth
                            .as_ref()
                            .filter(|_| self.client.state.provider.info().is_openai()),
                        &client_setup.api_provider,
                        &request.model,
                        request.service_tier.as_deref(),
                    );
                    attempt_clock.record_routing_hint("http_request", routing_hint.as_ref());
                    if let Some(routing_hint) = routing_hint {
                        options
                            .extra_headers
                            .insert(X_CODEX_ROUTING_HINT_HEADER, routing_hint);
                    }
                    attempt_clock.record_request_projection(
                        &request,
                        model_info.use_responses_lite,
                        service_tier.as_deref(),
                    );
                    drop(request_transformation_guard);
                    let request_session_telemetry =
                        session_telemetry_for_request(session_telemetry, &request);
                    let attempt_identity = new_attempt_identity(sampling_request_id);
                    let mut essential_attempt = ModelAttemptGuard::new(
                        request_session_telemetry.clone(), attempt_identity.clone(), retry_index,
                        if retry_index == 0 { ModelAttemptRetryReason::None } else { ModelAttemptRetryReason::Unauthorized },
                        request_kind, ModelAttemptTransport::ResponsesHttp, None,
                        ModelRequestMeasurements::default(), attempt_clock.clone(),
                        responses_metadata.turn_id.clone(), self.turn_timing.as_ref()
                            .and_then(|timing| timing.current_model_attempt_metadata()),
                    );
                    essential_attempt.turn_timing = self.turn_timing.clone();
                    let request_telemetry = Self::build_streaming_telemetry(
                        &request_session_telemetry,
                        request_auth_context,
                        RequestRouteTelemetry::for_endpoint(RESPONSES_ENDPOINT),
                        self.client.state.auth_env_telemetry.clone(),
                        ModelRequestTelemetryContext {
                            timing: self.turn_timing.clone(),
                            startup: self.startup_timing.clone(),
                            identity: attempt_identity.clone(),
                            clock: attempt_clock.clone(),
                            turn_id: responses_metadata.turn_id.clone(),
                            retry_index,
                            encoded_payload_receipt: OnceLock::new(),
                            highest_started_transport_attempt: StdMutex::new(None),
                            completed_transport_result: StdMutex::new(None),
                            readiness: StdMutex::new(transport_readiness_guard),
                        },
                    );
                    if let Some(timing) = self.turn_timing.as_ref() {
                        timing.record_model_attempt_identity(
                            &attempt_identity.sampling_request_id,
                            &attempt_identity.physical_attempt_id,
                        );
                        timing.record_model_estimator_model(
                            &attempt_identity.sampling_request_id,
                            &attempt_identity.physical_attempt_id, &request.model,
                        );
                    }
                    attempt_clock.mark_queue_started();
                    let sampling_admission = match attempt_prepared.as_ref() {
                        Some(attempt_prepared) => attempt_prepared(attempt_identity.clone()).await,
                        None => Ok(None),
                    };
                    attempt_clock.mark_queue_finished();
                    let _sampling_admission = sampling_admission?;
                    let mut pending_capture = self.client.retain_or_overlap_request_capture(
                        RetainedRequestCapture {
                            identity: RetainedRequestIdentity {
                                attempt: attempt_identity.clone(),
                                turn_id: responses_metadata.turn_id.clone(),
                                transport: "responses_http",
                                selected_representation: if selected_representation.tool_history_fallback {
                                    selected_representation.as_str()
                                } else {
                                    "http_selected"
                                },
                                has_sampling_boundary: attempt_prepared.is_some(),
                            },
                            logical_request: request.clone(),
                            transport_request: None,
                            replay_snapshot: prompt.replay_snapshot.clone(),
                            dispatch_overlapped: false,
                            publication_gate: None,
                        },
                        self.turn_timing.as_ref(),
                    ).await?;
                    let client = ApiResponsesClient::new(transport, client_setup.api_provider, client_setup.api_auth)
                        .with_stream_progress_timeout(prompt.stream_progress_timeout)
                        .with_http_response_header_timeout(prompt.http_response_header_timeout)
                        .with_ollama_summary_compat(self.client.state.provider.info().kind == codex_model_provider_info::ProviderKind::Ollama)
                        .with_telemetry(Some(request_telemetry.clone()), Some(request_telemetry.clone()));
                    let turn_timing = self.turn_timing.clone();
                    let serialization_timing_guard = self
                        .turn_timing
                        .as_ref()
                        .map(|timing| timing.begin_local_phase(TurnLocalPhase::Serialization));
                    let dispatched_request = Arc::new(OnceLock::new());
                    let dispatched_request_for_callback = Arc::clone(&dispatched_request);
                    let measurement_dispatch = Arc::new(StdMutex::new(None));
                    let measurement_dispatch_for_callback = Arc::clone(&measurement_dispatch);
                    let measurement_owner = Arc::clone(&self.prompt_context_measurements);
                    self.request_entered_transport = true;
                    self.websocket_session.cached_accepted_ancestry = false;
                    let stream_result = client
                        .stream_request_with_payload_observer(&request, options, turn_timing.is_some(), {
                            let dispatched_identity = attempt_identity.clone();
                            let request_telemetry = Arc::clone(&request_telemetry);
                            move |request_bytes, digest| {
                                let dispatch = measurement_owner
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .begin(dispatched_identity.physical_attempt_id.clone());
                                *measurement_dispatch_for_callback
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(dispatch);
                                if let Some(digest) = digest
                                    && let Some(context) = request_telemetry.model_request.as_ref()
                                {
                                    let _ = context.encoded_payload_receipt.set((digest, request_bytes.len()));
                                }
                                let _ = dispatched_request_for_callback.set(request_bytes);
                                drop(serialization_timing_guard);
                            }
                        })
                        .await;
                    self.stream_retry_source =
                        request_telemetry.completed_transport_source(None, stream_result.is_err());
                    if stream_result.is_ok() {
                        attempt_clock.mark_stream_established();
                    } else {
                        attempt_clock.mark_completed();
                        if let Some(timing) = self.turn_timing.as_ref() {
                            timing.mark_model_request_attempt_ended();
                        }
                    }
                    self.effective_input = Some(request.input.clone());
                    self.effective_consumption_input = Some(selected_representation.source_input(prompt));
                    let prompt_cache_key = request.prompt_cache_key.clone();
                    let dispatched_request = dispatched_request.get().cloned();
                    // The HTTP body callback only observes encoding, before
                    // auth and the actual transport entry. Failed preparation
                    // must not retire the prior selected representation.
                    if stream_result.is_ok() || self.stream_retry_source.is_some() {
                        self.tool_history_fail_open_pending = selected_representation.tool_history_fallback;
                    }
                    let logical_request_bytes = dispatched_request
                        .as_ref()
                        .map(|request| u64::try_from(request.len()).unwrap_or(u64::MAX));
                    let mut attempt = {
                        let logical_context_hash = self.turn_timing.as_ref().map(|_| {
                            (self.logical_context_hash.begin(), self.stream_retry_source.clone()
                                .unwrap_or_else(|| attempt_identity.clone()))
                        });
                        let measurement_cancellation = CancellationToken::new();
                        let measurement_cancellation_for_task = measurement_cancellation.clone();
                        let measurement_prompt = prompt.clone();
                        let payload_timing = self.turn_timing
                            .clone()
                            .map(|timing| (timing, attempt_identity.clone()));
                        let logical_input_measurements = self.logical_input_measurements.begin();
                        let fallback_stable_context_manifest = prompt.stable_context_manifest.clone();
                        let prompt_context_measurements = Arc::clone(&self.prompt_context_measurements);
                        let turn_timing = self.turn_timing.clone();
                        let generation = turn_timing
                            .as_ref()
                            .and_then(|timing| timing.current_model_attempt_metadata());
                        let measurement_dispatch = measurement_dispatch
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take();
                        let attempt_task_identity = attempt_identity.clone();
                        let attempt_task_clock = attempt_clock.clone();
                        let attempt_task_telemetry = request_session_telemetry.clone();
                        let turn_id = responses_metadata.turn_id.clone();
                        let attempt_task = tokio::spawn(async move {
                        let permit = ModelAttemptState::acquire_diagnostic_permit().await;
                        let mut measurement_task =
                            AbortOnDropHandle::new(measure_responses_request_after_dispatch(
                                request,
                                measurement_prompt,
                                selected_representation,
                                measurement_cancellation_for_task,
                                logical_request_bytes,
                                dispatched_request,
                                payload_timing,
                                logical_context_hash,
                                logical_input_measurements,
                                permit,
                            ));
                        let PostDispatchRequestMeasurements {
                            mut measurements,
                            stable_context_manifest,
                        } = match (&mut measurement_task).await {
                            Ok(measurements) => measurements,
                            Err(err) => {
                                warn!(target: "codex_core::client", error = %err, "model request diagnostics join failed after dispatch");
                                PostDispatchRequestMeasurements {
                                    measurements: ModelRequestMeasurements::default(),
                                    stable_context_manifest: fallback_stable_context_manifest,
                                }
                            }
                        };
                        measurements.selected_representation = Some(selected_representation);
                        measurements.record_stable_context(
                            &stable_context_manifest,
                            /*baseline_generation*/ None,
                            ModelAttemptProviderBaseline::StatelessFull,
                            /*previous_response_id_present*/ false,
                        );
                        if let Some(dispatch) = measurement_dispatch {
                            dispatch.compare_and_publish(
                                &prompt_context_measurements,
                                &mut measurements,
                                prompt_cache_key.as_deref(),
                            ).await;
                        }
                        if let Some(timing) = turn_timing
                            .as_ref()
                            .filter(|_| !measurements.prompt_context_categories.is_empty())
                        {
                            timing.record_model_request_token_categories(
                                &attempt_task_identity.sampling_request_id,
                                &attempt_task_identity.physical_attempt_id,
                                measurements.request_token_categories(),
                            );
                            timing.record_model_request_cache_identity(
                                &attempt_task_identity.sampling_request_id,
                                &attempt_task_identity.physical_attempt_id,
                                measurements.fixed_prefix_reuse_eligible,
                                prompt_cache_key.as_deref(),
                            );
                        }
                        if measurements.prompt_context_categories.is_empty()
                            && let Some(timing) = turn_timing.as_ref()
                        {
                            timing.record_model_request_diagnostics_unavailable(
                                &attempt_task_identity.sampling_request_id,
                                &attempt_task_identity.physical_attempt_id,
                            );
                        }
                        ModelAttemptGuard::new(
                            attempt_task_telemetry,
                            attempt_task_identity,
                            retry_index,
                            if retry_index == 0 {
                                ModelAttemptRetryReason::None
                            } else {
                                ModelAttemptRetryReason::Unauthorized
                            },
                            request_kind,
                            ModelAttemptTransport::ResponsesHttp,
                            None,
                            measurements,
                            attempt_task_clock,
                            turn_id,
                            generation,
                        ).diagnostics_only()
                    }.in_current_span());
                        Some(ModelAttemptState::pending(
                            essential_attempt,
                            attempt_task,
                            measurement_cancellation,
                            self.turn_timing.clone(),
                        ))
                    };

                    match stream_result {
                        Ok(stream) => {
                            let (mut stream, _) = map_response_stream(
                                stream,
                                request_session_telemetry,
                                Arc::clone(&self.client.state.provider),
                                attempt,
                                /*websocket_success*/ None,
                                cache_comparison,
                                /*retain_ancestry*/ false,
                            );
                            stream.pending_capture = pending_capture.take();
                            return Ok(stream);
                        }
                        Err(ApiError::Transport(unauthorized_transport))
                            if is_recoverable_authentication_failure(&unauthorized_transport) =>
                        {
                            let captured = join_request_capture(pending_capture.take()).await;
                            finish_failed_model_attempt(&mut attempt, SelectedOutputTools::default());
                            captured?;
                            // A refresh failure or next loop's setup error is not this HTTP rejection.
                            let source = self.stream_retry_source.take();
                            pending_retry = PendingUnauthorizedRetry::from_recovery(
                                handle_unauthorized(
                                    unauthorized_transport,
                                    &mut auth_recovery,
                                    &request_auth_for_recovery,
                                    request_auth_snapshot.as_ref(),
                                    session_telemetry,
                                    &self.client.state.provider,
                                    self.turn_timing.as_deref().map(|timing| (timing, source.as_ref())),
                                )
                                .await?,
                            );
                            retry_index = retry_index.saturating_add(1);
                            continue;
                        }
                        Err(err) => {
                            let err = self.client.state.provider.map_api_error(err);
                            let captured = join_request_capture(pending_capture.take()).await;
                            finish_failed_model_attempt(&mut attempt, SelectedOutputTools::default());
                            captured?;
                            return Err(err);
                        }
                    }
                }
            }).instrument(span).await
        })
    }

    /// Streams a turn via the Responses API over WebSocket transport.
    #[allow(clippy::too_many_arguments)]
    #[instrument(target = "codex_core::client",
        name = "model_client.stream_responses_websocket",
        level = "info",
        skip_all,
        fields(
            model = %model_info.slug,
            wire_api = %self.client.state.provider.info().wire_api,
            transport = "responses_websocket",
            api.path = "responses",
            turn.has_metadata_header = responses_metadata.has_turn_metadata(),
            websocket.warmup = warmup
        )
    )]
    async fn stream_responses_websocket(
        &mut self,
        prompt: &Prompt,
        model_info: &ModelInfo,
        session_telemetry: &SessionTelemetry,
        sampling_request_id: &str,
        request_kind: ModelAttemptRequestKind,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &CodexResponsesMetadata,
        warmup: bool,
        request_trace: Option<W3cTraceContext>,
        attempt_prepared: Option<AttemptPreparedCallback>,
    ) -> Result<WebsocketStreamOutcome> {
        let auth_manager = self.client.state.provider.auth_manager();

        let mut auth_recovery = auth_manager
            .as_ref()
            .map(AuthManager::unauthorized_recovery);
        let mut pending_retry = PendingUnauthorizedRetry::default();
        loop {
            let websocket_epoch = self
                .client
                .state
                .cached_websocket_transport
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .epoch;
            // `generate=false` warmup is transport setup rather than a sampling attempt.
            let attempt_clock = (!warmup).then(|| ModelAttemptClock {
                provider_event_at_transport: true,
                ..ModelAttemptClock::new()
            });
            // Allocate correlation before connection setup, without registering
            // a physical dispatch. Failed setup receipts remain outside the
            // independently counted transport-attempt inventory.
            let attempt_identity = attempt_clock
                .as_ref()
                .map(|_| new_attempt_identity(sampling_request_id));
            let prepared_attempt = if warmup {
                None
            } else {
                self.prepared_startup_websocket_attempt.take()
            };
            let (client_setup, request, transport_readiness_guard, request_transformation_guard) =
                match prepared_attempt {
                    Some(PreparedStartupWebsocketAttempt {
                        client_setup,
                        transport_readiness_guard,
                        request_transformation_guard,
                    }) => {
                        // Setup is reusable; request inputs may have changed since the claim.
                        let request = self.client.build_responses_request(
                            &client_setup,
                            prompt,
                            model_info,
                            effort.clone(),
                            summary,
                            service_tier.clone(),
                            responses_metadata,
                        ).await?;
                        (
                            client_setup,
                            request,
                            transport_readiness_guard,
                            request_transformation_guard,
                        )
                    }
                    None => {
                        let transport_readiness_guard = self.turn_timing.as_ref().map(|timing| {
                            timing.begin_local_phase(TurnLocalPhase::TransportReadiness)
                        });
                        let client_setup = self.client.current_client_setup().await?;
                        let request_transformation_guard =
                            self.turn_timing.as_ref().map(|timing| {
                                timing.begin_local_phase(TurnLocalPhase::RequestTransformation)
                            });
                        let request = self.client.build_responses_request(
                            &client_setup,
                            prompt,
                            model_info,
                            effort.clone(),
                            summary,
                            service_tier.clone(),
                            responses_metadata,
                        ).await?;
                        (
                            client_setup,
                            request,
                            transport_readiness_guard,
                            request_transformation_guard,
                        )
                    }
                };
            let mut request = request;
            let cache_comparison = if warmup {
                None
            } else {
                self.client.attach_cache_comparison(&client_setup, model_info, &mut request)
            };
            if let Some(clock) = attempt_clock.as_ref() {
                clock.record_request_projection(
                    &request,
                    model_info.use_responses_lite,
                    service_tier.as_deref(),
                );
            }
            let request_auth_context = AuthRequestTelemetryContext::new(
                client_setup.auth.as_ref().map(CodexAuth::auth_mode),
                client_setup.api_auth.as_ref(),
                client_setup.agent_identity_telemetry.clone(),
                pending_retry,
            );
            if !warmup {
                self.dispatched_account = client_setup.auth.as_ref()
                    .and_then(crate::account_identity::AccountChangeIdentity::from_auth);
                self.websocket_ancestry_auth_mode =
                    client_setup.auth.as_ref().map(CodexAuth::api_auth_mode);
            }
            let request_session_telemetry = if warmup {
                // `generate=false` prewarm is connection setup, not an inference request.
                session_telemetry.clone()
            } else {
                session_telemetry_for_request(session_telemetry, &request)
            };
            let client_metadata = self
                .client
                .build_ws_client_metadata(responses_metadata, model_info.use_responses_lite);
            let mut ws_payload = ResponseCreateWsRequest {
                stream: (!self.client.state.provider.info().is_public_openai_responses(
                    &client_setup.api_provider.base_url,
                )).then_some(request.stream),
                client_metadata: response_create_client_metadata(
                    Some(client_metadata),
                    request_trace.as_ref(),
                ),
                ..ResponseCreateWsRequest::from(&request)
            };
            drop(request_transformation_guard);
            if warmup {
                ws_payload.generate = Some(false);
            }

            if let Some(clock) = attempt_clock.as_ref() {
                clock.mark_connection_setup_started();
            }
            let request_auth_for_recovery = Arc::clone(&client_setup.api_auth);
            let request_auth_snapshot = client_setup.auth.clone();
            let connection_started = Instant::now();
            let had_connection = self.websocket_session.connection.is_some();
            // This scope only observes the foreground dial. Inherited, prewarmed
            // and speculative transports must not be charged to this request.
            let dial_observer = self
                .turn_timing
                .as_ref()
                .map(Arc::downgrade)
                .zip(attempt_identity.clone())
                .map(|(timing, identity)| {
                    Arc::new(move |observation: codex_http_client::TransportIntervalObservation| {
                        if let Some(timing) = timing.upgrade() {
                            if observation.phase == "websocket_warm_transport_acquire" {
                                // Acquiring an established lower transport is not a DNS,
                                // TCP, or TLS interval. The WebSocket upgrade still follows.
                                timing.record_transport_phase(
                                    &identity.sampling_request_id,
                                    &identity.physical_attempt_id,
                                    observation.phase,
                                    observation.completed_at.checked_duration_since(observation.started_at),
                                    None,
                                    observation.provenance,
                                    None,
                                );
                                return;
                            }
                            timing.record_transport_interval(
                                (&identity.sampling_request_id, &identity.physical_attempt_id),
                                observation.phase,
                                (observation.started_at, observation.completed_at),
                                observation.wire_bytes,
                                observation.provenance,
                                observation.connection_id,
                                observation.connection_scoped,
                                observation.outcome,
                            );
                        }
                    }) as codex_http_client::TransportIntervalObserver
                });
            let dial_health = self.turn_timing.as_ref().zip(attempt_identity.as_ref())
                .map(|(timing, identity)| {
                    let health = Arc::new(codex_http_client::TransportObserverHealth::default());
                    timing.record_transport_observer_health(
                        (&identity.sampling_request_id, &identity.physical_attempt_id),
                        Arc::clone(&health),
                    );
                    health
                });
            // The connector's future is large in Windows debug builds. Keep
            // it off the stack before the timing scopes wrap it by value.
            let connection_future = Box::pin(self.websocket_connection(WebsocketConnectParams {
                session_telemetry,
                routing_hint: build_routing_hint_header(
                    client_setup
                        .auth
                        .as_ref()
                        .filter(|_| self.client.state.provider.info().is_openai()),
                    &client_setup.api_provider,
                    &request.model,
                    request.service_tier.as_deref(),
                ),
                transport_session_id: client_setup
                    .transport_session_id(&request.model, responses_metadata),
                api_provider: client_setup.api_provider.clone(),
                api_auth: Arc::clone(&client_setup.api_auth),
                include_attestation: client_setup.include_attestation,
                responses_metadata,
                auth_context: request_auth_context.clone(),
                request_route_telemetry: RequestRouteTelemetry::for_endpoint(
                    RESPONSES_ENDPOINT,
                ),
                preconnect: false,
            }));
            let connection_result = if let Some(observer) = dial_observer {
                codex_http_client::capture_transport_timing_with_health(
                    connection_future,
                    Some(observer),
                    dial_health,
                )
                .await
                .0
            } else {
                connection_future.await
            }
            .map(|_| ());
            if let Some(clock) = attempt_clock.as_ref() {
                clock.mark_connection_setup_finished();
                if connection_result.is_ok() {
                    clock.record_routing_hint(
                        "websocket_handshake",
                        self.websocket_session.routing_hint.as_ref(),
                    );
                }
            }
            if !warmup && let (Some(timing), Some(identity)) = (&self.turn_timing, &attempt_identity) {
                let kind = if connection_result.is_ok() {
                    if self.websocket_session.connection_reused() { "reuse" }
                    else if had_connection { "reconnect" } else { "websocketEstablish" }
                } else { "connectFailure" };
                let connection = self.websocket_session.diagnostic_connection_id.clone()
                    .unwrap_or_else(|| format!("setup:{}", identity.physical_attempt_id));
                let preconnect = if connection_result.is_ok() {
                    self.websocket_session.preconnected_timing.take()
                        .map(PreconnectedWebsocketTiming::into_diagnostics)
                } else {
                    None
                };
                timing.record_connection_observation(&identity.sampling_request_id,
                    &identity.physical_attempt_id, &connection, kind, connection_started, preconnect);
            }
            match connection_result {
                Ok(_) => {}
                Err(ApiError::Transport(TransportError::Http {
                    status: status @ (StatusCode::FORBIDDEN | StatusCode::UPGRADE_REQUIRED),
                    ..
                })) => {
                    // Only a rejected handshake is replayable here, never a 403 from an
                    // established response stream or the subsequent HTTP request.
                    if let Some(timing) = &self.turn_timing {
                        timing.record_retry_decision_for_source(
                            None,
                            codex_turn_timing::retries::RetryTrigger::Http,
                            Some(status.as_u16()),
                            None,
                            codex_turn_timing::retries::RetryAction::FallbackHttp,
                            Some(Duration::ZERO),
                        );
                        timing.record_model_fallback();
                    }
                    return Ok(WebsocketStreamOutcome::FallbackToHttp);
                }
                Err(ApiError::Transport(unauthorized_transport))
                    if is_recoverable_authentication_failure(&unauthorized_transport) =>
                {
                    pending_retry = PendingUnauthorizedRetry::from_recovery(
                        handle_unauthorized(
                            unauthorized_transport,
                            &mut auth_recovery,
                            &request_auth_for_recovery,
                            request_auth_snapshot.as_ref(),
                            session_telemetry,
                            &self.client.state.provider,
                            self.turn_timing.as_deref().map(|timing| (timing, None)),
                        )
                        .await?,
                    );
                    continue;
                }
                Err(err) => return Err(self.client.state.provider.map_api_error(err)),
            }

            // Keep inherited affinity separate from freshly issued turn state:
            // a later pre-send retry can resolve to a different setup.
            if self.predecessor_repair_affinity.as_ref().is_some_and(|affinity| {
                self.websocket_session.setup_fingerprint != Some(affinity.setup)
                    || request.model != affinity.model
            }) {
                self.predecessor_repair_affinity = None;
            }
            let turn_state = self.turn_state.get().or_else(|| {
                self.predecessor_repair_affinity.as_ref().map(|affinity| &affinity.turn_state)
            });
            if let Some(turn_state) = turn_state {
                ws_payload
                    .client_metadata
                    .get_or_insert_with(HashMap::new)
                    .insert(X_CODEX_TURN_STATE_HEADER.to_string(), turn_state.clone());
            }

            let request_transformation_guard = self
                .turn_timing
                .as_ref()
                .map(|timing| timing.begin_local_phase(TurnLocalPhase::RequestTransformation));
            // Resolve the predecessor before constructing the lazy fallback builder.
            self.resolve_pending_websocket_history().await;
            let tool_history_substitutions = prompt.tool_history_substitutions_for_request(
                /* use_stable_context_fallback */ false,
            );
            let build_tool_history_fail_open_request: Option<
                std::pin::Pin<Box<dyn std::future::Future<Output = Result<ResponsesApiRequest>> + Send + '_>>,
            > = if tool_history_substitutions.is_empty() {
                None
            } else {
                let client = self.client.clone();
                let fallback_setup = &client_setup;
                let fallback_effort = effort.clone();
                let fallback_service_tier = service_tier.clone();
                let comparison_options = request.prompt_cache_options.clone();
                Some(Box::pin(async move {
                    let mut fallback_request = client.build_responses_request_with_fallbacks(
                        fallback_setup,
                        prompt,
                        model_info,
                        fallback_effort,
                        summary,
                        fallback_service_tier,
                        responses_metadata,
                        /* use_stable_context_fallback */ true,
                        /* use_tool_history_fallback */ true,
                    ).await?;
                    fallback_request.prompt_cache_options = comparison_options;
                    client.prepare_response_items_for_request(&mut fallback_request.input);
                    Ok(fallback_request)
                }))
            };
            let (mut ws_request, tool_history_fail_open_override, mut verified_history) =
                self.prepare_websocket_request(
                    ws_payload,
                    &request,
                    prompt,
                    build_tool_history_fail_open_request,
                ).await?;
            let mut selected_representation = SelectedInputRepresentation::default();
            if let Some(fallback_request) = tool_history_fail_open_override {
                request = fallback_request;
                // Built above with both fallbacks enabled.
                selected_representation = SelectedInputRepresentation {
                    stable_context_fallback: true,
                    tool_history_fallback: true,
                };
            }
            let inherited_stable_context_matches = self
                .websocket_session
                .last_request_history
                .as_ref()
                .is_some_and(|baseline| {
                    baseline.stable_context_fingerprint
                        == prompt.stable_context_manifest.fingerprint()
                });
            let ResponsesWsRequest::ResponseCreate(final_payload) = &mut ws_request;
            if final_payload.previous_response_id.is_some()
                && !inherited_stable_context_matches
                && verified_history.is_none()
            {
                trace!(target: "codex_core::client", "discarding unproven provider inheritance before stable-context dispatch");
                final_payload.previous_response_id = None;
                let mut fallback_request = self.client.build_responses_request_with_input(
                    &client_setup,
                    prompt,
                    model_info,
                    effort.clone(),
                    summary,
                    service_tier.clone(),
                    responses_metadata,
                    /* use_stable_context_fallback */ true,
                ).await?;
                fallback_request.prompt_cache_options = request.prompt_cache_options.clone();
                self.client
                    .prepare_response_items_for_request(&mut fallback_request.input);
                final_payload.input = fallback_request.input.clone();
                request = fallback_request;
                verified_history = None;
                selected_representation = SelectedInputRepresentation {
                    stable_context_fallback: true,
                    tool_history_fallback: false,
                };
            }
            let previous_response_id_present = match &ws_request {
                ResponsesWsRequest::ResponseCreate(payload) => {
                    payload.previous_response_id.is_some()
                }
            };
            let baseline_generation = self
                .websocket_session
                .last_request_history
                .as_ref()
                .filter(|_| previous_response_id_present)
                .map(|baseline| baseline.generation);
            let provider_baseline = if previous_response_id_present {
                ModelAttemptProviderBaseline::ExactPrefixInherited
            } else {
                ModelAttemptProviderBaseline::FreshFullReplay
            };
            let ResponsesWsRequest::ResponseCreate(ws_payload) = &mut ws_request;
            self.client
                .prepare_response_items_for_request(&mut ws_payload.input);
            let logical_request_for_measurement = if warmup {
                None
            } else {
                // Preserve the full logical request for accounting even when the WebSocket
                // transport sends a delta, and normalize it exactly like the wire payload.
                let mut logical_request = request.clone();
                self.client
                    .prepare_response_items_for_request(&mut logical_request.input);
                Some(logical_request)
            };
            drop(request_transformation_guard);
            let websocket_connection =
                self.websocket_session.connection.as_ref().ok_or_else(|| {
                    self.client.state.provider.map_api_error(ApiError::Stream(
                        "websocket connection is unavailable".to_string(),
                    ))
                })?;
            let connection_reused = self.websocket_session.connection_reused();
            let mut essential_attempt =
                attempt_identity
                    .as_ref()
                    .zip(attempt_clock.as_ref())
                    .map(|(identity, clock)| {
                        // Transport lineage is already known at dispatch. The
                        // essential receipt must not depend on async diagnostics.
                        let mut measurements = ModelRequestMeasurements::default();
                        measurements.baseline_generation = baseline_generation;
                        measurements.provider_baseline = provider_baseline;
                        measurements.previous_response_id_present = previous_response_id_present;
                        measurements.selected_representation = Some(selected_representation);
                        ModelAttemptGuard::new(
                            request_session_telemetry.clone(),
                            identity.clone(),
                            0,
                            ModelAttemptRetryReason::None,
                            request_kind,
                            ModelAttemptTransport::ResponsesWebsocket,
                            Some(connection_reused),
                            measurements,
                            clock.clone(),
                            responses_metadata.turn_id.clone(),
                            self.turn_timing
                                .as_ref()
                                .and_then(|timing| timing.current_model_attempt_metadata()),
                        )
                    });
            if let (Some(timing), Some(identity)) =
                (self.turn_timing.as_ref(), attempt_identity.as_ref())
            {
                timing.record_model_attempt_identity(
                    &identity.sampling_request_id,
                    &identity.physical_attempt_id,
                );
                timing.record_model_estimator_model(
                    &identity.sampling_request_id, &identity.physical_attempt_id,
                    &model_info.slug,
                );
            }
            if let Some(clock) = attempt_clock.as_ref() {
                clock.mark_queue_started();
            }
            let sampling_admission = match (attempt_identity.as_ref(), attempt_prepared.as_ref()) {
                (Some(identity), Some(attempt_prepared)) => {
                    attempt_prepared(identity.clone()).await
                }
                _ => Ok(None),
            };
            if let Some(clock) = attempt_clock.as_ref() {
                clock.mark_queue_finished();
            }
            let _sampling_admission = sampling_admission?;
            // Keep replay capture and transmitted metadata byte-identical.
            stamp_ws_stream_request_preparation_ms(&mut ws_request);
            let mut pending_capture = None;
            if !warmup && let Some(identity) = attempt_identity.as_ref() {
                pending_capture = self.client.retain_or_overlap_request_capture(
                    RetainedRequestCapture {
                        identity: RetainedRequestIdentity {
                            attempt: identity.clone(),
                            turn_id: responses_metadata.turn_id.clone(),
                            transport: "responses_websocket",
                            selected_representation: selected_representation.as_str(),
                            has_sampling_boundary: attempt_prepared.is_some(),
                        },
                        logical_request: request.clone(),
                        transport_request: Some(ws_request.clone()),
                        replay_snapshot: prompt.replay_snapshot.clone(),
                        dispatch_overlapped: false,
                        publication_gate: None,
                    },
                    self.turn_timing.as_ref(),
                ).await?;
            }
            let turn_timing = self.turn_timing.clone();
            let serialization_timing_guard = self
                .turn_timing
                .as_ref()
                .map(|timing| timing.begin_local_phase(TurnLocalPhase::Serialization));
            let queue_clock = attempt_clock.clone();
            let established_clock = attempt_clock.clone();
            let dispatched_request = Arc::new(OnceLock::new());
            let dispatched_request_for_callback = Arc::clone(&dispatched_request);
            let measurement_dispatch = Arc::new(StdMutex::new(None));
            let measurement_dispatch_for_callback = Arc::clone(&measurement_dispatch);
            let measurement_owner = Arc::clone(&self.prompt_context_measurements);
            let dispatched_identity = attempt_identity.clone();
            let transport_identity = attempt_identity.clone();
            let transport_clock = attempt_clock.clone();
            let transport_timing = self.turn_timing.as_ref().map(Arc::downgrade);
            let logical_transport_id = websocket_connection
                .logical_transport_id()
                .map(str::to_owned);
            let response_telemetry =
                attempt_identity
                    .as_ref()
                    .zip(attempt_clock.as_ref())
                    .map(|(identity, clock)| {
                        let mut telemetry = ApiTelemetry::new(
                            request_session_telemetry.clone(),
                            request_auth_context,
                            RequestRouteTelemetry::for_endpoint(RESPONSES_ENDPOINT),
                            self.client.state.auth_env_telemetry.clone(),
                        );
                        telemetry.logical_request_id = logical_transport_id
                            .clone()
                            .unwrap_or_else(new_sampling_request_id);
                        telemetry.websocket_response = Some((identity.clone(), clock.clone()));
                        telemetry.websocket_response_timing = transport_timing.clone();
                        Arc::new(telemetry) as Arc<dyn WebsocketTelemetry>
                    });
            let startup_timing = self.startup_timing.clone();
            let used_startup_dial = self.websocket_session.adopted_startup_dial;
            let diagnostic_connection_id = self.websocket_session.diagnostic_connection_id.clone();
            let startup_connection_id = self.websocket_session.startup_observation.as_ref()
                .map(|observation| observation.connection_id().to_owned());
            let stable_context_fingerprint = prompt.stable_context_manifest.fingerprint();
            let pending_history = (!warmup && verified_history.is_none()).then(|| {
                let request = request.clone();
                let strip_ids = self.client.strip_all_response_item_ids();
                let cancellation = CancellationToken::new();
                let cancel_on_drop = cancellation.clone().drop_guard();
                PendingWebsocketHistory {
                    task: AbortOnDropHandle::new(tokio::task::spawn_blocking(move || {
                        Self::compute_websocket_history(&request, strip_ids, Some(&cancellation))
                    })),
                    _cancel_on_drop: cancel_on_drop,
                    stable_context_fingerprint,
                }
            });
            self.request_entered_transport = true;
            let stream_result = websocket_connection
                .stream_request_with_payload_observer(
                    &ws_request,
                    connection_reused,
                    Some(Arc::clone(&self.turn_state)),
                    prompt.stream_progress_timeout,
                    move || {
                        if let Some(clock) = queue_clock {
                            clock.mark_queue_started();
                        }
                    },
                    !warmup && turn_timing.is_some(),
                    move |request_bytes, digest| {
                        if let Some(identity) = dispatched_identity.as_ref() {
                            let dispatch = measurement_owner
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .begin(identity.physical_attempt_id.clone());
                            *measurement_dispatch_for_callback
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(dispatch);
                        }
                        if !warmup
                            && let Some(timing) = turn_timing.as_ref()
                            && let Some(identity) = dispatched_identity.as_ref()
                            && let Some(digest) = digest
                        {
                            timing.record_model_request_payload_digest(
                                &identity.sampling_request_id,
                                &identity.physical_attempt_id,
                                digest,
                                request_bytes.len(),
                            );
                        }
                        let _ = dispatched_request_for_callback.set(request_bytes);
                        drop(serialization_timing_guard);
                        drop(transport_readiness_guard);
                    },
                    move || {
                        if let Some(clock) = established_clock {
                            clock.mark_stream_established();
                        }
                    },
                    (!warmup).then(|| {
                        Arc::new(move || {
                            if let Some(clock) = &transport_clock {
                                clock.mark_dispatch_ready();
                            }
                            if let Some(timing) =
                                transport_timing.as_ref().and_then(std::sync::Weak::upgrade)
                                && let Some(identity) = &transport_identity
                            {
                                timing.mark_model_attempt_dispatched(
                                    &identity.sampling_request_id,
                                    &identity.physical_attempt_id,
                                    false,
                                    codex_turn_timing::retries::RetryRoute::Websocket,
                                );
                                timing.record_startup_dial_transport_attempt(
                                    "websocket",
                                    used_startup_dial,
                                    diagnostic_connection_id.as_deref(),
                                    &identity.physical_attempt_id,
                                );
                            }
                            if let Some(identity) = &transport_identity {
                                tracing::info!(target: "codex_core::client",
                                    { event.name = "codex.model_transport_identity",
                                    transport = "websocket",
                                    logical_request_id = logical_transport_id.as_deref(),
                                    sampling_request_id = %identity.sampling_request_id,
                                    physical_attempt_id = %identity.physical_attempt_id,
                                    connection_reused },
                                    "model transport identity at send attempt"
                                );
                            }
                            if let Some(timing) = &startup_timing {
                                timing.freeze_at_first_transport_attempt(
                                    startup_connection_id.as_deref(), "websocket",
                                    transport_identity.as_ref().map(|identity| identity.physical_attempt_id.as_str()),
                                );
                            }
                        }) as Arc<dyn Fn() + Send + Sync>
                    }),
                    response_telemetry,
                )
                .await;
            // Stream open can return an error event without a send. The socket
            // owner runs this callback after queue/auth checks and before sending.
            let may_have_sent = dispatched_request.get().is_some();
            self.request_entered_transport = may_have_sent;
            if may_have_sent {
                self.websocket_session.cached_accepted_ancestry = false;
            }
            if stream_result.is_err()
                && let Some(clock) = attempt_clock.as_ref()
            {
                clock.mark_completed();
            }
            let mut attempt = match (
                logical_request_for_measurement,
                attempt_clock,
                attempt_identity,
                essential_attempt.take(),
            ) {
                (Some(logical_request), Some(attempt_clock), Some(attempt_identity), Some(essential)) => {
                    let logical_context_hash = self.turn_timing.as_ref()
                        .map(|_| (self.logical_context_hash.begin(), attempt_identity.clone()));
                    let prompt_cache_key = logical_request.prompt_cache_key.clone();
                    let dispatched_request = dispatched_request.get().cloned();
                    let measurement_cancellation = CancellationToken::new();
                    let measurement_cancellation_for_task = measurement_cancellation.clone();
                    let measurement_prompt = prompt.clone();
                    let payload_timing = self.turn_timing
                        .clone()
                        .map(|timing| (timing, attempt_identity.clone()));
                    let logical_input_measurements = self.logical_input_measurements.begin();
                    let fallback_stable_context_manifest = prompt.stable_context_manifest.clone();
                    let prompt_context_measurements = Arc::clone(&self.prompt_context_measurements);
                    let turn_timing = self.turn_timing.clone();
                    let generation = turn_timing
                        .as_ref()
                        .and_then(|timing| timing.current_model_attempt_metadata());
                    let measurement_dispatch = measurement_dispatch
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    let attempt_task_identity = attempt_identity;
                    let attempt_task_clock = attempt_clock;
                    let attempt_task_telemetry = request_session_telemetry.clone();
                    let turn_id = responses_metadata.turn_id.clone();
                    let attempt_task = tokio::spawn(async move {
                        let permit = ModelAttemptState::acquire_diagnostic_permit().await;
                        let mut measurement_task =
                            AbortOnDropHandle::new(measure_responses_request_after_dispatch(
                                logical_request,
                                measurement_prompt,
                                selected_representation,
                                measurement_cancellation_for_task,
                                /*logical_request_bytes*/ None,
                                dispatched_request,
                                payload_timing,
                                logical_context_hash,
                                logical_input_measurements,
                                permit,
                            ));
                        let PostDispatchRequestMeasurements {
                            mut measurements,
                            stable_context_manifest,
                        } = match (&mut measurement_task).await {
                            Ok(measurements) => measurements,
                            Err(err) => {
                                warn!(target: "codex_core::client", error = %err, "model request diagnostics join failed after dispatch");
                                PostDispatchRequestMeasurements {
                                    measurements: ModelRequestMeasurements::default(),
                                    stable_context_manifest: fallback_stable_context_manifest,
                                }
                            }
                        };
                        measurements.selected_representation = Some(selected_representation);
                        measurements.record_stable_context(
                            &stable_context_manifest,
                            baseline_generation,
                            provider_baseline,
                            previous_response_id_present,
                        );
                        if let Some(dispatch) = measurement_dispatch {
                            dispatch.compare_and_publish(
                                &prompt_context_measurements,
                                &mut measurements,
                                prompt_cache_key.as_deref(),
                            ).await;
                        }
                        if let Some(timing) = turn_timing
                            .as_ref()
                            .filter(|_| !measurements.prompt_context_categories.is_empty())
                        {
                            timing.record_model_request_token_categories(
                                &attempt_task_identity.sampling_request_id,
                                &attempt_task_identity.physical_attempt_id,
                                measurements.request_token_categories(),
                            );
                            timing.record_model_request_cache_identity(
                                &attempt_task_identity.sampling_request_id,
                                &attempt_task_identity.physical_attempt_id,
                                measurements.fixed_prefix_reuse_eligible,
                                prompt_cache_key.as_deref(),
                            );
                        }
                        if measurements.prompt_context_categories.is_empty()
                            && let Some(timing) = turn_timing.as_ref()
                        {
                            timing.record_model_request_diagnostics_unavailable(
                                &attempt_task_identity.sampling_request_id,
                                &attempt_task_identity.physical_attempt_id,
                            );
                        }
                        ModelAttemptGuard::new(
                            attempt_task_telemetry,
                            attempt_task_identity,
                            0,
                            ModelAttemptRetryReason::None,
                            request_kind,
                            ModelAttemptTransport::ResponsesWebsocket,
                            Some(connection_reused),
                            measurements,
                            attempt_task_clock,
                            turn_id,
                            generation,
                        ).diagnostics_only()
                    }.in_current_span());
                    Some(ModelAttemptState::pending(
                        essential,
                        attempt_task,
                        measurement_cancellation,
                        self.turn_timing.clone(),
                    ))
                }
                _ => None,
            };
            let stream_result = match stream_result {
                Ok(stream) => stream,
                Err(err) => {
                    let err = self.client.state.provider.map_api_error(err);
                    let captured = join_request_capture(pending_capture.take()).await;
                    finish_failed_model_attempt(&mut attempt, SelectedOutputTools::default());
                    captured?;
                    return Err(err);
                }
            };
            if !warmup {
                // Bound to the returned stream; timing will require its send-entry callback.
                self.stream_retry_source = attempt.as_ref().map(ModelAttemptState::response_identity);
            }
            self.effective_input = Some(request.input.clone());
            self.effective_consumption_input = Some(selected_representation.source_input(prompt));
            if may_have_sent {
                self.websocket_session.last_request_history = None;
                self.websocket_session.pending_history = pending_history;
                if let Some(verified) = verified_history {
                    self.remember_verified_request_history(stable_context_fingerprint, Ok(verified));
                } else if warmup {
                    // Startup compatibility consumes its empty proof immediately.
                    let proof = Self::compute_websocket_history(
                        &request,
                        self.client.strip_all_response_item_ids(),
                        None,
                    );
                    self.remember_verified_request_history(stable_context_fingerprint, proof);
                }
                self.tool_history_fail_open_pending = selected_representation.tool_history_fallback;
                self.websocket_session.last_request = Some(request);
                self.websocket_session.last_response_from_untraced_warmup = warmup;
                self.websocket_session.last_response = None;
            }
            let (mut stream, last_request_rx) = map_response_stream(
                stream_result,
                request_session_telemetry,
                Arc::clone(&self.client.state.provider),
                attempt,
                (!warmup).then(|| (self.client.clone(), websocket_epoch)),
                cache_comparison,
                /*retain_ancestry*/ may_have_sent,
            );
            stream.pending_capture = pending_capture.take();
            if may_have_sent {
                self.websocket_session.last_response_rx = last_request_rx;
            }
            return Ok(WebsocketStreamOutcome::Stream(stream));
        }
    }

    /// Builds request and SSE telemetry for streaming API calls.
    fn build_streaming_telemetry(
        session_telemetry: &SessionTelemetry,
        auth_context: AuthRequestTelemetryContext,
        request_route_telemetry: RequestRouteTelemetry,
        auth_env_telemetry: AuthEnvTelemetry,
        model_request: ModelRequestTelemetryContext,
    ) -> Arc<ApiTelemetry> {
        let mut telemetry = ApiTelemetry::new(
            session_telemetry.clone(),
            auth_context,
            request_route_telemetry,
            auth_env_telemetry,
        );
        // The transport logical request is this core API attempt; retries are
        // distinguished by the lower transport ordinal, not a second UUID.
        telemetry.logical_request_id = model_request.identity.physical_attempt_id.clone();
        session_telemetry.record_model_transport_identity(
            &telemetry.logical_request_id,
            Some(&model_request.identity.sampling_request_id),
            Some(&model_request.identity.physical_attempt_id),
            "model_request",
            None,
        );
        tracing::info!(target: "codex_core::client",
            { event.name = "codex.model_transport_identity",
            logical_request_id = %telemetry.logical_request_id,
            sampling_request_id = %model_request.identity.sampling_request_id,
            physical_attempt_id = %model_request.identity.physical_attempt_id,
            turn_id = model_request.turn_id.as_deref() },
            "model transport identity"
        );
        telemetry.model_request = Some(model_request);
        Arc::new(telemetry)
    }

    /// Builds telemetry for the Responses API WebSocket transport.
    fn build_websocket_telemetry(
        session_telemetry: &SessionTelemetry,
        auth_context: AuthRequestTelemetryContext,
        request_route_telemetry: RequestRouteTelemetry,
        auth_env_telemetry: AuthEnvTelemetry,
    ) -> Arc<dyn WebsocketTelemetry> {
        let telemetry = Arc::new(ApiTelemetry::new(
            session_telemetry.clone(),
            auth_context,
            request_route_telemetry,
            auth_env_telemetry,
        ));
        let websocket_telemetry: Arc<dyn WebsocketTelemetry> = telemetry;
        websocket_telemetry
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn prewarm_websocket(
        &mut self,
        prompt: &Prompt,
        model_info: &ModelInfo,
        session_telemetry: &SessionTelemetry,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &CodexResponsesMetadata,
    ) -> Result<()> {
        self.finish_websocket_preconnect().await?;
        if !self.client.responses_websocket_enabled() {
            return Ok(());
        }
        if self.websocket_session.last_request.is_some() {
            return Ok(());
        }

        self.last_stream_transport = Some(ModelAttemptTransport::ResponsesWebsocket);
        match self
            .stream_responses_websocket(
                prompt,
                model_info,
                session_telemetry,
                "",
                ModelAttemptRequestKind::Initial,
                effort,
                summary,
                service_tier,
                responses_metadata,
                /*warmup*/ true,
                current_span_w3c_trace_context(),
                None,
            )
            .await
        {
            Ok(WebsocketStreamOutcome::Stream(mut stream)) => {
                // Wait for the v2 warmup request to complete before sending the first turn request.
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(ResponseEvent::Completed { .. }) => return Ok(()),
                        Err(err) if err.requires_http_fallback() => {
                            self.try_switch_fallback_transport(session_telemetry);
                            return Ok(());
                        }
                        Err(err) => return Err(err),
                        _ => {}
                    }
                }
                Err(CodexErr::Stream(
                    "stream closed before response.completed".to_string(),
                    None,
                ))
            }
            Ok(WebsocketStreamOutcome::FallbackToHttp) => {
                self.try_switch_fallback_transport(session_telemetry);
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    #[allow(clippy::too_many_arguments)]
    /// Streams a single model request within the current turn.
    ///
    /// The caller is responsible for passing per-turn settings explicitly (model selection,
    /// reasoning settings, telemetry context, and turn metadata). This method will prefer the
    /// Responses WebSocket transport when the provider supports it and it remains healthy, and will
    /// fall back to the HTTP Responses API transport otherwise.
    pub async fn stream(
        &mut self,
        prompt: &Prompt,
        model_info: &ModelInfo,
        session_telemetry: &SessionTelemetry,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &CodexResponsesMetadata,
    ) -> Result<ResponseStream> {
        // Compaction shares the retry owner and may consume a turn's startup
        // dial before sampling. Other callers retain their ordinary connection
        // attempt after speculation, even when retries are disabled.
        let compaction_owns_retry = matches!(
            responses_metadata.request_kind,
            Some(crate::responses_metadata::CodexResponsesRequestKind::Compaction(_))
        );
        if !compaction_owns_retry
            && let Err(error) = self.finish_websocket_preconnect().await
        {
            warn!(target: "codex_core::client", "standalone websocket preconnect failed; connecting at dispatch: {error:#}");
        }
        self.stream_with_attempt_prepared_inner(
            prompt,
            model_info,
            session_telemetry,
            effort,
            summary,
            service_tier,
            responses_metadata,
            None,
            false,
            compaction_owns_retry,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub fn stream_with_attempt_prepared<'a>(
        &'a mut self,
        prompt: &'a Prompt,
        model_info: &'a ModelInfo,
        session_telemetry: &'a SessionTelemetry,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &'a CodexResponsesMetadata,
        attempt_prepared: Option<AttemptPreparedCallback>,
    ) -> impl std::future::Future<Output = Result<ResponseStream>> + 'a {
        self.stream_with_attempt_prepared_inner(
            prompt,
            model_info,
            session_telemetry,
            effort,
            summary,
            service_tier,
            responses_metadata,
            attempt_prepared,
            true,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn stream_with_attempt_prepared_inner<'a>(
        &'a mut self,
        prompt: &'a Prompt,
        model_info: &'a ModelInfo,
        session_telemetry: &'a SessionTelemetry,
        effort: Option<ReasoningEffortConfig>,
        summary: ReasoningSummaryConfig,
        service_tier: Option<String>,
        responses_metadata: &'a CodexResponsesMetadata,
        attempt_prepared: Option<AttemptPreparedCallback>,
        turn_scoped: bool,
        compaction_owns_retry: bool,
    ) -> impl std::future::Future<Output = Result<ResponseStream>> + 'a {
        // A pending steer can win the biased select before the request is polled.
        self.request_entered_transport = false;
        // Construct the transport future outside the caller's polling frame;
        // the dispatch owner already heap-pins its input on this same task.
        codex_http_client::with_request_dispatch_scope(async move {
            // A receipt is valid only for this immediate ordinary dispatch.
            self.preconnect_failure_credit = false;
            self.dispatched_account = None;
            self.stream_retry_source = None;
            self.last_logical_request_counted = false;
            if turn_scoped && !self.client.responses_websocket_enabled() {
                self.http_for_turn = true;
            }
            if turn_scoped && self.http_for_turn {
                // Owned speculation cannot become useful in this turn again.
                self.pending_websocket_preconnect.take();
            }
            // Resolve before auth setup and transport selection: preconnect can refresh auth or
            // discover that the endpoint requires HTTP. The normal connection path still checks
            // provider/auth compatibility, expiry, and closure before reusing the socket.
            let failed_preconnect_setup =
                if let Err(error) = self.finish_websocket_preconnect().await {
                    // No prompt was dispatched by speculation. Preserve the immediate
                    // ordinary attempt, including zero-retry transient recovery.
                    warn!(target: "codex_core::client", "turn websocket preconnect failed; retrying at dispatch: {error:#}");
                    let failed_setup = self.preconnect_failure_setup.take().and_then(|setup| {
                        setup
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .take()
                    });
                    let honor_preconnect_failure = if turn_scoped {
                        !self.http_for_turn
                    } else {
                        compaction_owns_retry && Self::has_pending_websocket_retry_advice(&error)
                    };
                    if honor_preconnect_failure
                        && let Some(failed_setup) = failed_setup
                    {
                        let current = self.client.current_client_setup().await?;
                        if websocket_setup_fingerprint(
                            &current.api_provider,
                            current.api_auth.as_ref(),
                            current.include_attestation,
                        )
                            == Some(failed_setup)
                        {
                            // Let the ordinary retry/fallback owner charge this
                            // same-setup failure without a second handshake.
                            return Err(error);
                        }
                    }
                    // Only sampling credited ordinary speculative failures.
                    // Without live advice compaction still just redials.
                    if turn_scoped { failed_setup } else { None }
                } else {
                    self.preconnect_failure_setup.take();
                    None
                };
            self.failed_websocket_setup = None;
            let sampling_request_id = new_sampling_request_id();
            let request_kind = self.next_logical_request_kind(responses_metadata);
            let wire_api = self.client.state.provider.info().wire_api;
            match wire_api {
                WireApi::Responses => {
                    if (!turn_scoped || !self.http_for_turn)
                        && self.client.responses_websocket_enabled()
                    {
                        self.last_stream_transport =
                            Some(ModelAttemptTransport::ResponsesWebsocket);
                        let request_trace = current_span_w3c_trace_context();
                        let websocket_result = Box::pin(self.stream_responses_websocket(
                            prompt,
                            model_info,
                            session_telemetry,
                            &sampling_request_id,
                            request_kind,
                            effort.clone(),
                            summary,
                            service_tier.clone(),
                            responses_metadata,
                            /*warmup*/ false,
                            request_trace,
                            attempt_prepared.clone(),
                        ))
                        .await;
                        if websocket_result.is_err() {
                            // Do not transfer failures across auth/provider
                            // transitions, or credit post-handshake stream errors.
                            self.preconnect_failure_credit = failed_preconnect_setup.is_some()
                                && failed_preconnect_setup == self.failed_websocket_setup;
                        }
                        match websocket_result? {
                            WebsocketStreamOutcome::Stream(stream) => {
                                let pending = self.client.state.cached_websocket_transport.lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .startup_retry_decision.take();
                                if let Some(mut decision) = pending {
                                    decision.finish(codex_protocol::timing::process_monotonic_ns(), None);
                                }
                                return Ok(stream);
                            }
                            WebsocketStreamOutcome::FallbackToHttp => {
                                self.try_switch_fallback_transport(session_telemetry);
                            }
                        }
                    }

                    self.last_stream_transport = Some(ModelAttemptTransport::ResponsesHttp);
                    // HTTP will not consume the startup WebSocket preparation. Close its
                    // local phases before starting HTTP's own dispatch accounting.
                    drop(self.prepared_startup_websocket_attempt.take());
                    let pending = self.client.state.cached_websocket_transport.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .startup_retry_decision.take();
                    if let Some(decision) = pending
                        && let Some(timing) = &self.turn_timing
                    {
                        // Release the transport cache before touching turn timing:
                        // no inverse cache/timing lock order or new wait is introduced.
                        timing.adopt_startup_retry_decision(decision);
                    }
                    Box::pin(self.stream_responses_api(
                        prompt,
                        model_info,
                        session_telemetry,
                        &sampling_request_id,
                        request_kind,
                        effort,
                        summary,
                        service_tier,
                        responses_metadata,
                        attempt_prepared,
                    ))
                    .await
                }
            }
        })
    }

    pub fn effective_input(&self) -> Option<&[ResponseItem]> {
        self.effective_input.as_ref().map(|input| input.as_ref())
    }

    pub fn effective_input_shared(&self) -> Option<Arc<[ResponseItem]>> {
        self.effective_input.as_ref().map(|input| Arc::clone(input))
    }

    /// The formatted provider history without synthetic policy or tool prefix
    /// items. Calibration already accounts for those through the prompt recipe.
    pub fn effective_history(&self) -> Option<&Arc<[ResponseItem]>> {
        self.effective_input.as_ref().map(codex_api::ResponsesInput::history)
    }

    pub fn effective_consumption_input(&self) -> Option<&[ResponseItem]> {
        self.effective_consumption_input.as_deref()
    }

    /// Pauses WebSockets for the maximum cooldown and resets WebSocket state.
    ///
    /// This is used when the server rejects the WebSocket upgrade.
    ///
    /// Returns `true` when the failed stream should be retried over HTTP. This includes a concurrent
    /// session having already activated the shared fallback while this session still had an
    /// in-flight WebSocket stream.
    pub fn try_switch_fallback_transport(
        &mut self,
        session_telemetry: &SessionTelemetry,
    ) -> bool {
        self.switch_fallback_transport(session_telemetry, /*recoverable*/ false)
    }

    pub fn try_switch_fallback_transport_after_error(
        &mut self,
        session_telemetry: &SessionTelemetry,
        err: &CodexErr,
    ) -> bool {
        let recoverable = match err {
            CodexErr::RequestTimeout => true,
            CodexErr::ResponseStreamFailed(error) => {
                error.status.is_none_or(|status| status.is_server_error())
            }
            CodexErr::ConnectionFailed(error) => {
                error.status.is_none_or(|status| status.is_server_error())
            }
            // An exhausted retryable upgrade failure can recover after cooldown.
            CodexErr::UnexpectedStatus(error) => error.status.is_server_error(),
            _ => false,
        };
        self.switch_fallback_transport(session_telemetry, recoverable)
    }

    pub fn take_preconnect_failure_credit(&mut self) -> bool {
        std::mem::take(&mut self.preconnect_failure_credit)
    }

    fn switch_fallback_transport(
        &mut self,
        session_telemetry: &SessionTelemetry,
        recoverable: bool,
    ) -> bool {
        // The cooldown may expire during an HTTP request or network-recovery wait. Only
        // WebSocket failures can change its state, never failures of that HTTP attempt.
        if self.last_stream_transport == Some(ModelAttemptTransport::ResponsesHttp) {
            return false;
        }
        let failed_stream_was_websocket =
            self.last_stream_transport == Some(ModelAttemptTransport::ResponsesWebsocket);
        if !failed_stream_was_websocket && !self.client.responses_websocket_enabled() {
            return false;
        }
        let activated = self
            .client
            .activate_http_fallback(session_telemetry, recoverable);
        self.websocket_session = WebsocketSession::default();
        // HTTP must route afresh too: the failed socket's sticky token can
        // otherwise send the fallback straight back to the restarting backend.
        self.turn_state = Arc::new(OnceLock::new());
        self.predecessor_repair_affinity = None;
        self.last_stream_transport = Some(ModelAttemptTransport::ResponsesHttp);
        self.http_for_turn = true;
        activated || failed_stream_was_websocket
    }
}

/// Stamp the last pre-capture preparation boundary using the legacy wire key.
/// This precedes retention, encoding, and socket admission. For transport
/// timing use the separate socket send-entry receipt.
fn stamp_ws_stream_request_preparation_ms(request: &mut ResponsesWsRequest) {
    let ResponsesWsRequest::ResponseCreate(payload) = request;
    payload
        .client_metadata
        .get_or_insert_with(HashMap::new)
        .insert(
            X_CODEX_WS_STREAM_REQUEST_START_MS_CLIENT_METADATA_KEY.to_string(),
            codex_turn_timing::now_unix_timestamp_ms().to_string(),
        );
}

/// Builds the extra headers attached to Responses API requests.
///
/// These headers implement Codex-specific conventions:
///
/// - `x-codex-beta-features`: comma-separated beta feature keys enabled for the session.
/// - `x-codex-turn-state`: sticky routing token captured earlier in the turn.
fn build_responses_headers(
    beta_features_header: Option<&str>,
    turn_state: Option<&Arc<OnceLock<String>>>,
) -> ApiHeaderMap {
    let mut headers = ApiHeaderMap::new();
    if let Some(value) = beta_features_header
        && !value.is_empty()
        && let Ok(header_value) = HeaderValue::from_str(value)
    {
        headers.insert("x-codex-beta-features", header_value);
    }
    if let Some(turn_state) = turn_state
        && let Some(state) = turn_state.get()
        && let Ok(header_value) = HeaderValue::from_str(state)
    {
        headers.insert(X_CODEX_TURN_STATE_HEADER, header_value);
    }
    headers
}

pub fn add_originator_header(headers: &mut ApiHeaderMap, originator: &str) {
    let default_originator = codex_login::default_client::originator();
    if originator == default_originator.value.as_str() {
        return;
    }

    match HeaderValue::from_str(originator) {
        Ok(header_value) => {
            headers.insert("originator", header_value);
        }
        Err(err) => {
            warn!(target: "codex_core::client", "ignoring invalid thread originator header value: {err}");
        }
    }
}

fn add_responses_lite_header(headers: &mut ApiHeaderMap, use_responses_lite: bool) {
    if use_responses_lite {
        headers.insert(
            X_OPENAI_INTERNAL_CODEX_RESPONSES_LITE_HEADER,
            HeaderValue::from_static("true"),
        );
    }
}

const RESPONSE_STREAM_CHANNEL_CAPACITY: usize = 1600;

fn map_response_stream(
    api_stream: codex_api::ResponseStream,
    session_telemetry: SessionTelemetry,
    provider: SharedModelProvider,
    attempt: Option<ModelAttemptState>,
    websocket_success: Option<(ModelClient, u64)>,
    cache_comparison: Option<CacheComparisonCompletion>,
    retain_ancestry: bool,
) -> (ResponseStream, Option<oneshot::Receiver<LastResponse>>) {
    let codex_api::ResponseStream {
        mut rx_event,
        upstream_request_id,
    } = api_stream;
    if let Some(attempt) = attempt.as_ref() {
        attempt.observe_response_queue(&mut rx_event, "api_to_mapper");
    }
    let api_stream = futures::stream::poll_fn(move |cx| rx_event.poll_recv_charged(cx))
    .inspect(move |event| {
        // Publish only admitted completions. This brief existing-owner lock has
        // no awaits/nested locks and does not wait for optional diagnostics.
        if let Ok(ResponseEvent::Completed { response_id, .. }) = event.event()
            && !response_id.is_empty() && response_id.len() <= 256
            && response_id.bytes().all(|byte| byte.is_ascii_alphanumeric()
                || matches!(byte, b'_' | b'-' | b'.'))
            && let Some((scope, owner)) = cache_comparison.as_ref()
        {
            owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                .latest_cache_comparison = Some((*scope, response_id.clone()));
        }
        // Opening a stream or receiving partial output is not a successful
        // request. HTTP and connection-only warmup never clear WS failures.
        if matches!(event.event(), Ok(ResponseEvent::Completed { .. }))
            && let Some((client, epoch)) = websocket_success.as_ref()
        {
            client
                .state
                .cached_websocket_transport
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .record_success(*epoch);
        }
    });
    map_response_events(
        upstream_request_id,
        api_stream,
        session_telemetry,
        provider,
        attempt,
        retain_ancestry,
    )
}

fn map_response_events<S>(
    upstream_request_id: Option<String>,
    api_stream: S,
    session_telemetry: SessionTelemetry,
    provider: SharedModelProvider,
    mut attempt: Option<ModelAttemptState>,
    retain_ancestry: bool,
) -> (ResponseStream, Option<oneshot::Receiver<LastResponse>>)
where
    S: futures::Stream
        + Unpin
        + Send
        + 'static,
    S::Item: Into<codex_api::response_event_channel::ChargedResponseEvent<ApiError>> + Send + 'static,
{
    let attempt_identity = attempt.as_ref().map(ModelAttemptState::response_identity);
    let prepared_attempt_identity = attempt.as_ref().map(ModelAttemptState::prepared_identity);
    let attempt_clock = attempt.as_ref().map(ModelAttemptState::clock);
    let (tx_event, mut rx_event) =
        codex_api::response_event_channel::response_event_channel(RESPONSE_STREAM_CHANNEL_CAPACITY);
    if let Some(attempt) = attempt.as_ref() {
        attempt.observe_response_queue(&mut rx_event, "mapper_to_turn");
    }
    let (tx_last_response, rx_last_response) = if retain_ancestry {
        let (tx, rx) = oneshot::channel();
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };
    let measure_selected_tools = attempt.is_some() && session_telemetry.model_attempt_telemetry_enabled();
    let consumer_dropped = CancellationToken::new();
    let consumer_dropped_for_stream = consumer_dropped.clone();
    let terminal_delivery_identity = attempt_identity.clone();
    let delivery_turn_timing = attempt.as_ref().and_then(|attempt| {
        let guard = match attempt {
            ModelAttemptState::Ready(guard) => guard.as_ref(),
            ModelAttemptState::Pending(pending) => pending.essential.as_ref(),
        };
        guard.turn_timing.clone()
    });
    let text_delivery = delivery_turn_timing
        .as_ref()
        .filter(|timing| timing.begin_text_delivery_stream())
        .cloned();
    let producer_text_delivery = text_delivery.clone();

    tokio::spawn(
        async move {
            let mut tx_last_response = tx_last_response;
            let mut delivery = ModelStreamDeliveryObserver::new(
                terminal_delivery_identity.clone(),
                attempt_clock.clone(),
                delivery_turn_timing,
            );
            let mut items_added: Vec<ResponseItem> = Vec::new();
            let mut selected_tools = SelectedOutputTools::default();
            // Assign missing call item IDs before history and the turn receive
            // separate copies. Otherwise core's local ID breaks the next delta.
            let mut local_call_item_ids: HashMap<String, ResponseItemId> = HashMap::new();
            let mut ttft_ms = None;
            // First-event telemetry is one-shot. Once recorded, later deltas must
            // not reacquire the timing mutex or clone the clock's Arc.
            let mut first_provider_event_recorded = false;
            let mut first_model_output_recorded = false;
            let mut first_actionable_output_recorded = false;
            let mut first_visible_output_recorded = false;
            let mut api_stream = api_stream;
            let upstream_request_id = upstream_request_id.as_deref();
            if let Some(upstream_request_id) = upstream_request_id {
                feedback_tags!(last_model_request_id = upstream_request_id);
            }
            loop {
                let event = tokio::select! {
                    _ = consumer_dropped.cancelled() => {
                        return;
                    }
                    event = api_stream.next() => event,
                };
                let Some(event) = event else {
                    break;
                };
                let mut event: codex_api::response_event_channel::ChargedResponseEvent<ApiError> = event.into();
                if let Ok(ResponseEvent::OutputItemAdded(item)) = event.event()
                    && let ResponseItem::FunctionCall { call_id, .. }
                        | ResponseItem::CustomToolCall { call_id, .. } = item
                    && !call_id.is_empty()
                    && let Some(id) = item.id().filter(|id| !id.is_empty())
                {
                    local_call_item_ids.insert(call_id.clone(), id.clone());
                }
                if let Ok(ResponseEvent::OutputItemAdded(item) | ResponseEvent::OutputItemDone(item)) = event.event()
                    && !item.id().is_some_and(|id| !id.is_empty())
                    && let ResponseItem::FunctionCall { call_id, .. }
                        | ResponseItem::CustomToolCall { call_id, .. } = item
                    && !call_id.is_empty()
                {
                    let id = local_call_item_ids
                        .entry(call_id.clone())
                        .or_insert_with(|| ResponseItemId::new(item.id_prefix().unwrap_or("fc")))
                        .clone();
                    event = event.map(|mut event| {
                        if let Ok(ResponseEvent::OutputItemAdded(item) | ResponseEvent::OutputItemDone(item)) = &mut event {
                            item.set_id(Some(id));
                        }
                        event
                    });
                }
                if let Ok(
                    ResponseEvent::OutputItemAdded(item) | ResponseEvent::OutputItemDone(item),
                ) = event.event()
                    && codex_conversation::stable_context::provider_context_item_id_needs_normalization(item)
                {
                    event = event.map(|mut event| {
                        if let Ok(ResponseEvent::OutputItemAdded(item) | ResponseEvent::OutputItemDone(item)) = &mut event {
                            codex_conversation::stable_context::normalize_provider_context_item_id(item);
                        }
                        event
                    });
                }
                let queued_payload_bytes = event.payload_bytes();
                if queued_payload_bytes
                    > codex_api::response_event_channel::RESPONSE_EVENT_QUEUE_BYTES
                {
                    event = Err(ApiError::invalid_response(
                        "decoded response event exceeds the queue payload limit",
                    )).into();
                }
                if let Some(timing) = &producer_text_delivery
                    && let Ok(ResponseEvent::OutputTextDelta(text)) = event.event()
                    && !text.is_empty()
                    && let Some(tag) = timing.record_text_produced(text)
                {
                    event.set_delivery_tag(tag);
                }
                if let Ok(response_event) = event.event()
                    && let Some(clock) = attempt_clock.as_ref()
                {
                    if !first_provider_event_recorded && !clock.provider_event_at_transport {
                        clock.mark_first_provider_event();
                        first_provider_event_recorded = true;
                    }
                    if !first_model_output_recorded && response_event_records_model_output(response_event) {
                        clock.mark_first_model_output();
                        first_model_output_recorded = true;
                    }
                    delivery.observe(response_event);
                    if ttft_ms.is_none() && response_event_records_model_content(response_event) {
                        ttft_ms.get_or_insert_with(|| {
                            let offsets = clock
                                .offsets
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            i64::try_from(
                                clock.elapsed_us()
                                    .saturating_sub(offsets.dispatch_ready_us.unwrap_or_default())
                                    / 1_000,
                            )
                            .unwrap_or(i64::MAX)
                        });
                    }
                    if !first_actionable_output_recorded
                        && response_event_records_actionable_output(response_event)
                    {
                        clock.mark_first_actionable_output();
                        first_actionable_output_recorded = true;
                    }
                }
                let records_visible_output = !first_visible_output_recorded
                    && attempt_clock.is_some()
                    && event
                        .event()
                        .as_ref()
                        .is_ok_and(response_event_records_visible_output);
                // Preserve local backpressure in delivery diagnostics rather than
                // treating a stalled relay as provider silence.
                if !matches!(event.event(), Ok(ResponseEvent::Completed { .. }))
                    && tx_event.is_backpressured(queued_payload_bytes)
                {
                    delivery.summary.downstream_backpressured = true;
                }
                match event.event() {
                    Ok(ResponseEvent::OutputItemDone(item)) => {
                        if let Some(sender) = tx_last_response.as_ref() {
                            if sender.is_closed() {
                                tx_last_response = None;
                                items_added = Vec::new();
                            } else {
                                items_added.push(item.clone());
                            }
                        }
                        if measure_selected_tools {
                            selected_tools.record(item);
                        }
                        if tx_event
                            .send_charged(event.map_err(|error| provider.map_api_error(error)))
                            .await
                            .is_err()
                        {
                            return;
                        }
                        if records_visible_output && let Some(clock) = attempt_clock.as_ref() {
                            clock.mark_first_visible_output();
                            first_visible_output_recorded = true;
                        }
                    }
                    Ok(ResponseEvent::Completed {
                        response_id,
                        token_usage,
                        ..
                    }) => {
                        let response_id = response_id.clone();
                        let token_usage = token_usage.clone();
                        feedback_tags!(last_model_response_id = &response_id);
                        if let Some(attempt) = attempt.as_ref() {
                            attempt.clock().mark_completed();
                        }
                        if let Some(attempt) = attempt.as_mut() {
                            // Provider truth must exist before optional trace IO or
                            // a backpressured relay can suspend this task. Pending
                            // diagnostics enrich it; they do not own its existence.
                            attempt.record_success_before_relay(&response_id, token_usage.as_ref());
                        }
                        // Explicit, bounded KDR rendezvous: observe producer truth
                        // before cancellation can prevent terminal relay delivery.
                        if response_id == "usage-1"
                            && let (Some(ready), Some(release)) = (
                                std::env::var_os("CODEX_KDR_TERMINAL_USAGE_READY"),
                                std::env::var_os("CODEX_KDR_TERMINAL_USAGE_RELEASE"),
                            )
                        {
                            let ready = std::path::PathBuf::from(ready);
                            let release = std::path::PathBuf::from(release);
                            let observe = async {
                                if ready == release || ready.parent() != release.parent()
                                    || ready.exists() || release.exists()
                                {
                                    return Err(std::io::Error::other("invalid KDR usage rendezvous paths"));
                                }
                                let pending = ready.with_extension("pending");
                                let marker = br#"{"phase":"terminal_usage_recorded_before_relay","response_id":"usage-1"}"#;
                                tokio::fs::write(&pending, marker).await?;
                                tokio::fs::rename(&pending, &ready).await?;
                                while !release.exists() {
                                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                                }
                                Ok::<(), std::io::Error>(())
                            };
                            if !matches!(tokio::time::timeout(std::time::Duration::from_secs(90), observe).await, Ok(Ok(()))) {
                                tracing::error!("KDR terminal usage rendezvous failed or timed out");
                                finish_model_attempt_with_usage(
                                    &mut attempt,
                                    selected_tools,
                                    Some(response_id),
                                    token_usage,
                                    ModelAttemptOutcome::Cancelled,
                                );
                                return;
                            }
                        }
                        // Publish authoritative WebSocket history before releasing
                        // the consumer. Diagnostics retain selected tool keys only.
                        if let Some(sender) =
                            tx_last_response.take().filter(|sender| !sender.is_closed())
                        {
                            let _ = sender.send(LastResponse {
                                response_id: response_id.clone(),
                                items_added: items_added.into(),
                            });
                        }
                        if tx_event
                            .send_charged(event.map_err(|error| provider.map_api_error(error)))
                            .await
                            .is_err()
                        {
                            delivery.publish(true);
                            if let Some(identity) = terminal_delivery_identity.as_ref() {
                                tracing::info!(target: "codex_core::client",
                                    { event.name = "codex.model_terminal_delivery",
                                    sampling_request_id = %identity.sampling_request_id,
                                    physical_attempt_id = %identity.physical_attempt_id,
                                    provider_completed = true,
                                    delivery = "abandoned" },
                                    "completed provider response was not delivered"
                                );
                            }
                            finish_model_attempt_with_usage(
                                &mut attempt,
                                selected_tools,
                                Some(response_id),
                                token_usage,
                                ModelAttemptOutcome::Cancelled,
                            );
                            return;
                        }
                        drop(tx_event);
                        drop(api_stream);
                        delivery.publish(true);
                        if let Some(attempt) = attempt.as_mut() {
                            attempt.finish_essential(
                                ModelAttemptOutcome::Success,
                                Some(&response_id),
                                token_usage.as_ref(),
                                &selected_tools,
                            );
                        }
                        let mut resolved_attempt = resolve_model_attempt(&mut attempt).await;
                        if let Some(usage) = &token_usage
                            && let (Some(input), Some(output)) =
                                (usage.known_input(), usage.known_output())
                        {
                            session_telemetry.sse_event_completed(
                                input,
                                output,
                                usage.known_cached_input(),
                                usage.known_reasoning_output(),
                                resolved_attempt
                                    .as_ref()
                                    .map(ModelAttemptGuard::tool_token_count)
                                    .unwrap_or_default(),
                                ttft_ms,
                            );
                        }
                        if let Some(attempt) = resolved_attempt.as_mut() {
                            attempt.provider_completed = true;
                            attempt.mark_fresh_response_id_established(&response_id);
                            attempt
                                .observe_terminal_usage(Some(&response_id), token_usage.as_ref());
                            attempt.finish(
                                ModelAttemptOutcome::Success,
                                token_usage.as_ref().and_then(TokenUsage::known_input),
                                token_usage
                                    .as_ref()
                                    .and_then(TokenUsage::known_cached_input),
                                &selected_tools,
                            );
                        }
                        // Completion is terminal. Dropping the upstream stream here
                        // releases it without recording a second, failed terminal state.
                        return;
                    }
                    Ok(_) => {
                        if tx_event.send_charged(event.map_err(|error| provider.map_api_error(error))).await.is_err() {
                            return;
                        }
                        if records_visible_output && let Some(clock) = attempt_clock.as_ref() {
                            clock.mark_first_visible_output();
                            first_visible_output_recorded = true;
                        }
                    }
                    Err(_) => {
                        delivery.publish(false);
                        let Err(err) = event.into_event() else { unreachable!() };
                        if let Some(attempt) = attempt.as_ref() {
                            attempt.clock().mark_completed();
                        }
                        let response_debug_context =
                            extract_response_debug_context_from_api_error(&err);
                        let upstream_request_id =
                            upstream_request_id.or(response_debug_context.request_id.as_deref());
                        if let Some(upstream_request_id) = upstream_request_id {
                            feedback_tags!(last_model_request_id = upstream_request_id);
                        }
                        let mapped = provider.map_api_error(err);
                        if let Some(attempt) = attempt.as_mut() {
                            attempt.finish_essential(
                                ModelAttemptOutcome::Failed,
                                mapped.terminal_response_id(),
                                mapped.terminal_usage().and_then(Option::as_ref),
                                &selected_tools,
                            );
                        }
                        // The mapped error is user-facing and can carry provider text.
                        // Completion telemetry records failure, not that content.
                        session_telemetry.see_event_completed_failed(&"model response failed");
                        let terminal_usage = mapped.terminal_usage().and_then(Clone::clone);
                        let response_id = mapped.terminal_response_id().map(str::to_owned);
                        finish_failed_model_attempt_with_usage(
                            &mut attempt,
                            selected_tools,
                            response_id,
                            terminal_usage,
                        );
                        if tx_event.send(Err(mapped)).await.is_err() {
                            return;
                        }
                        drop(tx_event);
                        return;
                    }
                }
            }
            if let Some(attempt) = attempt.as_ref() {
                attempt.clock().mark_completed();
            }
            let mapped = provider.map_api_error(ApiError::Stream(
                "stream closed before response.completed".to_string(),
            ));
            session_telemetry.see_event_completed_failed(&mapped);
            let _ = tx_event.send(Err(mapped)).await;
            drop(tx_event);
            finish_failed_model_attempt(&mut attempt, selected_tools);
        }
        .in_current_span(),
    );

    (
        ResponseStream {
            rx_event,
            attempt_identity,
            prepared_attempt_identity,
            consumer_dropped: consumer_dropped_for_stream,
            text_delivery,
            received_nonempty_text: false,
            pending_capture: None,
            capture_failed: false,
        },
        rx_last_response,
    )
}

pub(crate) type PendingRequestCapture = futures::future::BoxFuture<'static, Result<()>>;

/// Join an overlapped capture on paths that deliver no stream. A capture
/// failure wins: on the sequential path it would have prevented dispatch.
async fn join_request_capture(capture: Option<PendingRequestCapture>) -> Result<()> {
    match capture {
        Some(capture) => capture.await,
        None => Ok(()),
    }
}

/// Handles a 401 response by optionally refreshing ChatGPT tokens once.
///
/// When refresh succeeds, the caller should retry the API call; otherwise
/// the mapped `CodexErr` is returned to the caller.
#[derive(Clone, Copy, Debug)]
struct UnauthorizedRecoveryExecution {
    mode: &'static str,
    phase: &'static str,
}

#[derive(Clone, Copy, Debug, Default)]
struct PendingUnauthorizedRetry {
    retry_after_unauthorized: bool,
    recovery_mode: Option<&'static str>,
    recovery_phase: Option<&'static str>,
}

impl PendingUnauthorizedRetry {
    fn from_recovery(recovery: UnauthorizedRecoveryExecution) -> Self {
        Self {
            retry_after_unauthorized: true,
            recovery_mode: Some(recovery.mode),
            recovery_phase: Some(recovery.phase),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct AuthRequestTelemetryContext {
    auth_mode: Option<&'static str>,
    auth_header_attached: bool,
    auth_header_name: Option<&'static str>,
    agent_identity_telemetry: Option<AgentIdentityTelemetry>,
    retry_after_unauthorized: bool,
    recovery_mode: Option<&'static str>,
    recovery_phase: Option<&'static str>,
}

impl AuthRequestTelemetryContext {
    fn new(
        auth_mode: Option<AuthMode>,
        api_auth: &dyn AuthProvider,
        agent_identity_telemetry: Option<AgentIdentityTelemetry>,
        retry: PendingUnauthorizedRetry,
    ) -> Self {
        let auth_telemetry = auth_header_telemetry(api_auth);
        Self {
            auth_mode: auth_mode.map(|mode| match mode {
                AuthMode::ApiKey | AuthMode::BedrockApiKey => "ApiKey",
                AuthMode::Chatgpt
                | AuthMode::ChatgptAuthTokens
                | AuthMode::Headers
                | AuthMode::AgentIdentity
                | AuthMode::PersonalAccessToken => "Chatgpt",
            }),
            auth_header_attached: auth_telemetry.attached,
            auth_header_name: auth_telemetry.name,
            agent_identity_telemetry,
            retry_after_unauthorized: retry.retry_after_unauthorized,
            recovery_mode: retry.recovery_mode,
            recovery_phase: retry.recovery_phase,
        }
    }

    fn agent_identity_telemetry(&self) -> Option<&AgentIdentityTelemetry> {
        self.agent_identity_telemetry.as_ref()
    }
}

struct WebsocketConnectParams<'a> {
    session_telemetry: &'a SessionTelemetry,
    api_provider: codex_api::Provider,
    api_auth: SharedAuthProvider,
    include_attestation: bool,
    responses_metadata: &'a CodexResponsesMetadata,
    auth_context: AuthRequestTelemetryContext,
    request_route_telemetry: RequestRouteTelemetry,
    routing_hint: Option<HeaderValue>,
    transport_session_id: String,
    preconnect: bool,
}

// Hints are constructed below as model=... with an optional ;tier=... suffix.
fn routing_hint_model(hint: &HeaderValue) -> &[u8] {
    hint.as_bytes()
        .split(|byte| *byte == b';')
        .next()
        .unwrap_or_default()
}

fn build_routing_hint_header(
    auth: Option<&CodexAuth>,
    provider: &codex_api::Provider,
    model: &str,
    service_tier: Option<&str>,
) -> Option<HeaderValue> {
    if !auth.is_some_and(CodexAuth::uses_codex_backend)
        || provider
            .headers
            .get("x-codex-guardian")
            .is_some_and(|value| value == "reviewer")
    {
        return None;
    }
    let mut hint = format!("model={model}");
    if let Some(service_tier) = service_tier {
        hint.push_str(";tier=");
        hint.push_str(service_tier);
    }
    HeaderValue::from_str(&hint).ok()
}

/// True when a transport error is a missing/expired credential that the
/// one-shot token refresh in [`handle_unauthorized`] can fix.
///
/// Covers 401 and the backend's 400 spelling of the same condition. A bearer
/// that is absent or expired is sometimes reported as HTTP 400 "Missing bearer
/// or basic authentication in header", which `map_api_error` turns into a
/// non-retryable `InvalidRequest`; the turn then died with no refresh ever
/// attempted. The 400 case is gated on an explicit authorization signal — the
/// `x-openai-authorization-error` header, or that exact body sentence — so an
/// ordinary malformed request still fails fast instead of burning a refresh.
fn is_recoverable_authentication_failure(transport: &TransportError) -> bool {
    let TransportError::Http {
        status,
        headers,
        body,
        ..
    } = transport
    else {
        return false;
    };
    codex_api::is_http_authentication_failure(*status, headers.as_ref(), body.as_deref())
}

async fn handle_unauthorized(
    transport: TransportError,
    auth_recovery: &mut Option<UnauthorizedRecovery>,
    request_auth: &SharedAuthProvider,
    rejected_auth: Option<&CodexAuth>,
    session_telemetry: &SessionTelemetry,
    provider: &SharedModelProvider,
    retry_diagnostics: Option<(&TurnTimingState, Option<&ResponseAttemptIdentity>)>,
) -> Result<UnauthorizedRecoveryExecution> {
    let debug = extract_response_debug_context(&transport);
    let mut retry_diagnostics = retry_diagnostics;
    while let Some(recovery) = auth_recovery.as_mut().filter(|recovery| recovery.has_next()) {
        if let Some((timing, source)) = retry_diagnostics.take() {
            timing.record_retry_decision_for_source(
                source,
                codex_turn_timing::retries::RetryTrigger::Authentication,
                match &transport { TransportError::Http { status, .. } => Some(status.as_u16()), _ => None },
                None,
                codex_turn_timing::retries::RetryAction::AuthRecovery,
                None,
            );
        }
        let mode = recovery.mode_name();
        let phase = recovery.step_name();
        let result = match request_auth.auth_recovery_revision() {
            Some(revision) => recovery.next_with_auth_revision(revision, rejected_auth).await,
            None => match rejected_auth {
                Some(auth) => recovery.next_with_auth(auth).await,
                None => recovery.next().await,
            },
        };
        return match result {
            Ok(step_result) => {
                session_telemetry.record_auth_recovery(
                    mode,
                    phase,
                    "recovery_succeeded",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                    /*recovery_reason*/ None,
                    step_result.auth_state_changed(),
                );
                emit_feedback_auth_recovery_tags(
                    mode,
                    phase,
                    "recovery_succeeded",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                );
                // A no-op reload has advanced recovery to refresh but has
                // not made the rejected credentials worth sending again.
                if step_result.auth_state_changed() == Some(false) && recovery.has_next() {
                    continue;
                }
                Ok(UnauthorizedRecoveryExecution { mode, phase })
            }
            Err(RefreshTokenError::Permanent(failed)) => {
                session_telemetry.record_auth_recovery(
                    mode,
                    phase,
                    "recovery_failed_permanent",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                    /*recovery_reason*/ None,
                    /*auth_state_changed*/ None,
                );
                emit_feedback_auth_recovery_tags(
                    mode,
                    phase,
                    "recovery_failed_permanent",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                );
                Err(CodexErr::RefreshTokenFailed(failed))
            }
            Err(RefreshTokenError::Transient(other)) => {
                session_telemetry.record_auth_recovery(
                    mode,
                    phase,
                    "recovery_failed_transient",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                    /*recovery_reason*/ None,
                    /*auth_state_changed*/ None,
                );
                emit_feedback_auth_recovery_tags(
                    mode,
                    phase,
                    "recovery_failed_transient",
                    debug.request_id.as_deref(),
                    debug.cf_ray.as_deref(),
                    debug.auth_error.as_deref(),
                    debug.auth_error_code.as_deref(),
                );
                Err(CodexErr::Io(other))
            }
        };
    }

    let (mode, phase, recovery_reason) = match auth_recovery.as_ref() {
        Some(recovery) => (
            recovery.mode_name(),
            recovery.step_name(),
            Some(recovery.unavailable_reason()),
        ),
        None => ("none", "none", Some("auth_manager_missing")),
    };
    session_telemetry.record_auth_recovery(
        mode,
        phase,
        "recovery_not_run",
        debug.request_id.as_deref(),
        debug.cf_ray.as_deref(),
        debug.auth_error.as_deref(),
        debug.auth_error_code.as_deref(),
        recovery_reason,
        /*auth_state_changed*/ None,
    );
    emit_feedback_auth_recovery_tags(
        mode,
        phase,
        "recovery_not_run",
        debug.request_id.as_deref(),
        debug.cf_ray.as_deref(),
        debug.auth_error.as_deref(),
        debug.auth_error_code.as_deref(),
    );

    Err(provider.map_api_error(ApiError::Transport(transport)))
}

fn api_error_http_status(error: &ApiError) -> Option<u16> {
    match error {
        ApiError::Transport(TransportError::Http { status, .. }) => Some(status.as_u16()),
        _ => None,
    }
}

struct ModelRequestTelemetryContext {
    timing: Option<Arc<TurnTimingState>>,
    startup: Option<Arc<codex_turn_timing::startup_timing::StartupTimingState>>,
    identity: ResponseAttemptIdentity,
    clock: ModelAttemptClock,
    turn_id: Option<String>,
    retry_index: u32,
    // One digest for the single encoded body shared by all safe HTTP tries.
    encoded_payload_receipt: OnceLock<(String, usize)>,
    // Lower transport attempts are sequential and monotonically numbered.
    // This watermark outlives capped diagnostic IDs, so duplicate callbacks
    // cannot re-register an evicted identity and inflate the additive total.
    highest_started_transport_attempt: StdMutex<Option<u64>>,
    completed_transport_result: StdMutex<Option<HttpAttemptResult>>,
    readiness: StdMutex<Option<codex_turn_timing::TurnTimingGuard>>,
}

#[derive(Clone, Copy)]
struct HttpAttemptResult {
    ordinal: u64,
    failed: bool,
}

struct ApiTelemetry {
    retry_backoff: StdMutex<Option<codex_turn_timing::TurnTimingGuard>>,
    websocket_response: Option<(ResponseAttemptIdentity, ModelAttemptClock)>,
    websocket_response_timing: Option<std::sync::Weak<TurnTimingState>>,
    first_response_event: AtomicBool,
    websocket_poll_count: AtomicU64,
    model_request: Option<ModelRequestTelemetryContext>,
    session_telemetry: SessionTelemetry,
    auth_context: AuthRequestTelemetryContext,
    request_route_telemetry: RequestRouteTelemetry,
    auth_env_telemetry: AuthEnvTelemetry,
    logical_request_id: String,
    last_attempt: AtomicU64,
}

impl ApiTelemetry {
    fn completed_transport_source(
        &self,
        expected_ordinal: Option<u64>,
        failed: bool,
    ) -> Option<ResponseAttemptIdentity> {
        let context = self.model_request.as_ref()?;
        let result = (*context.completed_transport_result.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner))?;
        if expected_ordinal.is_some_and(|expected| expected != result.ordinal)
            || failed != result.failed
            || *context.highest_started_transport_attempt.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) != Some(result.ordinal)
        {
            return None;
        }
        self.physical_transport_identity(result.ordinal)
    }

    fn physical_transport_identity(&self, attempt: u64) -> Option<ResponseAttemptIdentity> {
        let context = self.model_request.as_ref()?;
        Some(ResponseAttemptIdentity {
            sampling_request_id: context.identity.sampling_request_id.clone(),
            physical_attempt_id: if attempt == 0 { context.identity.physical_attempt_id.clone() }
                else { format!("{}:http-{attempt}", context.identity.physical_attempt_id) },
        })
    }

    fn record_native_transport_phase(&self, attempt: u64, observation: TransportPhaseObservation) {
        if let Some(context) = &self.model_request
            && let Some(timing) = &context.timing
            && let Some(identity) = self.physical_transport_identity(attempt) {
            timing.record_transport_phase(&identity.sampling_request_id, &identity.physical_attempt_id,
                observation.phase.as_str(), observation.duration, observation.wire_bytes,
                observation.provenance, observation.unavailable_reason);
        }
    }

    fn new(
        session_telemetry: SessionTelemetry,
        auth_context: AuthRequestTelemetryContext,
        request_route_telemetry: RequestRouteTelemetry,
        auth_env_telemetry: AuthEnvTelemetry,
    ) -> Self {
        Self {
            retry_backoff: StdMutex::new(None),
            websocket_response: None,
            websocket_response_timing: None,
            first_response_event: AtomicBool::new(false),
            websocket_poll_count: AtomicU64::new(0),
            session_telemetry,
            auth_context,
            request_route_telemetry,
            auth_env_telemetry,
            logical_request_id: new_sampling_request_id(),
            model_request: None,
            last_attempt: AtomicU64::new(0),
        }
    }
}

impl RequestTelemetry for ApiTelemetry {
    fn on_retry_budget(&self, budget: codex_client::RetryBudget) {
        let record = serde_json::json!({
            "version": 1, "owner": "transport_retry_loop",
            "logical_request_id": self.logical_request_id,
            "attempt_limit": {"kind": "finite", "value": budget.max_attempts.to_string()},
            "attempts_started": budget.attempts_started.to_string(),
            "attempts_remaining": budget.attempts_remaining.to_string(),
            "deadline_limit": "unlimited_at_this_owner",
            "remaining_time": "unlimited_at_this_owner",
            "outer_deadline": "unknown", "agent_attempts": "unknown",
        });
        tracing::info!(target: "codex_core::client", { event.name = "codex.retry_budget", retry_budget_json = %record },
            "transport retry owner budget");
    }

    fn on_retry_scheduled(&self, attempt: u64, error: &TransportError, delay: Duration) {
        use codex_turn_timing::retries::RetryAction;
        use codex_turn_timing::retries::RetryTrigger;
        if let Some(timing) = self.model_request.as_ref().and_then(|request| request.timing.as_ref()) {
            let (trigger, status) = match error {
                TransportError::Http { status, .. } => (RetryTrigger::Http, Some(status.as_u16())),
                TransportError::Timeout | TransportError::ConnectionTimeout => (RetryTrigger::Timeout, None),
                TransportError::Connection(_) | TransportError::PreDispatch(_) => (RetryTrigger::Connection, None),
                TransportError::Network(_) => (RetryTrigger::Stream, None),
                _ => (RetryTrigger::Other, None),
            };
            // Only a network failure is Stream-triggered here; record its class.
            let stream_failure = matches!(error, TransportError::Network(_)).then_some(
                codex_turn_timing::retries::RetryStreamFailure {
                    class: codex_turn_timing::retries::RetryStreamFailureClass::Transport,
                    close_code: None,
                    reconnectable_close: false,
                });
            let source = self.completed_transport_source(Some(attempt), true);
            timing.record_retry_decision_for_source(
                source.as_ref(), trigger, status, stream_failure, RetryAction::TransportRetry, Some(delay));
            let guard = timing.begin_retry_backoff();
            let previous = self.retry_backoff.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner).replace(guard);
            drop(previous);
        }
    }

    fn on_retry_wait_finished(&self, _attempt: u64, _duration: Duration, _completed: bool) {
        let guard = self.retry_backoff.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).take();
        drop(guard);
    }

    fn on_request_dispatched(&self) {
        self.on_request_dispatched_attempt(0);
    }

    fn on_request_dispatched_attempt(&self, transport_attempt: u64) {
        if let Some(context) = &self.model_request {
            {
                let mut highest = context
                    .highest_started_transport_attempt
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if highest.is_some_and(|previous| transport_attempt <= previous) {
                    return;
                }
                *highest = Some(transport_attempt);
            }
            drop(
                context
                    .readiness
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take(),
            );
            if transport_attempt == 0 {
                context.clock.mark_dispatch_ready();
            } else {
                context.clock.mark_redispatch_ready(transport_attempt);
            }
            // Safe pre-dispatch transport retries share the enclosing API
            // request but are distinct physical entries. Keep their identity
            // stable for duplicate notifications without deriving it from payloads.
            let physical_attempt_id = if transport_attempt == 0 {
                context.identity.physical_attempt_id.clone()
            } else {
                format!(
                    "{}:http-{transport_attempt}",
                    context.identity.physical_attempt_id
                )
            };
            if let Some(timing) = &context.timing {
                timing.record_model_attempt_identity(
                    &context.identity.sampling_request_id,
                    &physical_attempt_id,
                );
                timing.mark_model_attempt_dispatched(
                    &context.identity.sampling_request_id,
                    &physical_attempt_id,
                    context.retry_index > 0 || transport_attempt > 0,
                    codex_turn_timing::retries::RetryRoute::Http,
                );
                timing.record_startup_dial_transport_attempt(
                    "http",
                    false,
                    None,
                    &physical_attempt_id,
                );
            }
            tracing::info!(target: "codex_core::client",
                { event.name = "codex.model_transport_identity",
                transport = "http",
                sampling_request_id = %context.identity.sampling_request_id,
                prepared_attempt_id = %context.identity.physical_attempt_id,
                physical_attempt_id,
                transport_attempt },
                "model transport identity at HTTP entry"
            );
            if let Some(startup) = &context.startup {
                startup.freeze_at_first_transport_attempt(None, "http", Some(&physical_attempt_id));
            }
        }
    }

    fn on_request_cancelled(&self, attempt: u64, duration: Duration) {
        // Once a try has entered transport, cancellation does not prove it unsent.
        self.record_http_payload_for_transport_attempt(attempt);
        self.record_request_outcome(
            attempt,
            None,
            Some(&TransportError::Network("request cancelled".into())),
            duration,
            Some("cancelled"),
        );
    }

    fn on_transport_phase(&self, attempt: u64, observation: TransportPhaseObservation) {
        self.last_attempt.store(attempt, Ordering::Relaxed);
        self.record_native_transport_phase(attempt, observation);
        self.session_telemetry.record_transport_phase(
            &self.logical_request_id,
            attempt,
            observation.phase.as_str(),
            observation.duration,
            observation.wire_bytes,
            observation.provenance,
            observation.unavailable_reason,
        );
    }

    fn on_transport_interval(&self, attempt: u64, observation: codex_client::TransportIntervalObservation) {
        if let Some(context) = &self.model_request
            && let Some(timing) = &context.timing
            && let Some(identity) = self.physical_transport_identity(attempt) {
            timing.record_transport_interval((&identity.sampling_request_id, &identity.physical_attempt_id),
                observation.phase, (observation.started_at, observation.completed_at),
                observation.wire_bytes, observation.provenance, observation.connection_id,
                observation.connection_scoped, observation.outcome);
        }
    }

    fn on_transport_observer_health(
        &self,
        attempt: u64,
        health: &Arc<codex_http_client::TransportObserverHealth>,
    ) {
        if let Some(timing) = self.model_request.as_ref().and_then(|request| request.timing.as_ref())
            && let Some(identity) = self.physical_transport_identity(attempt)
        {
            timing.record_transport_observer_health(
                (&identity.sampling_request_id, &identity.physical_attempt_id),
                Arc::clone(health),
            );
        }
    }

    fn on_transport_phase_with_timing(
        &self,
        attempt: u64,
        observation: TransportPhaseObservation,
        timing: &codex_http_client::TransportTiming,
        headers: Option<&ApiHeaderMap>,
    ) {
        self.last_attempt.store(attempt, Ordering::Relaxed);
        self.record_native_transport_phase(attempt, observation);
        let identity = self.physical_transport_identity(attempt);
        if timing.initial_request_not_sent
            && let Some(request_timing) = self.model_request.as_ref()
                .and_then(|request| request.timing.as_ref())
            && let Some(identity) = identity.as_ref()
        {
            request_timing.exclude_proven_unsent_model_usage(identity);
        }
        let provider_request_id = headers
            .and_then(|headers| headers.get("x-request-id"))
            .and_then(|value| value.to_str().ok())
            .filter(|value| {
                !value.is_empty() && value.len() <= 256 && value.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
                })
            });
        let mut response_start = codex_otel::ResponseStartTelemetry::from_transport_timing(
            timing,
            identity.as_ref().map(|identity| identity.sampling_request_id.as_str()),
            identity.as_ref().map(|identity| identity.physical_attempt_id.as_str()),
            provider_request_id,
        );
        // A provider-reported processing duration is not isolated inference or
        // queue time. Preserve only a bounded numeric value, never raw headers.
        response_start.provider_processing_us = headers
            .and_then(|headers| headers.get("openai-processing-ms"))
            .and_then(|value| value.to_str().ok())
            .filter(|value| value.len() <= 64)
            .and_then(|value| value.parse::<f64>().ok())
            .and_then(|ms| Duration::try_from_secs_f64(ms / 1000.0).ok())
            .and_then(|duration| u64::try_from(duration.as_micros()).ok())
            .filter(|value| *value < u64::MAX);
        if let Some(request) = self.model_request.as_ref() {
            request.clock.record_response_start(&response_start);
        }
        // Reuse the existing phase event; retain its numeric receipt above.
        self.session_telemetry
            .record_transport_phase_with_response_start(
                &self.logical_request_id,
                attempt,
                observation.phase.as_str(),
                observation.duration,
                observation.wire_bytes,
                observation.provenance,
                observation.unavailable_reason,
                Some(&response_start),
            );
    }

    fn on_request(
        &self,
        attempt: u64,
        status: Option<HttpStatusCode>,
        error: Option<&TransportError>,
        duration: Duration,
    ) {
        if let Some(context) = &self.model_request {
            // Unlike the send-entry callback, this fires even when auth fails.
            // Publish the completed ordinal, not the most recent dispatch.
            *context.completed_transport_result.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(HttpAttemptResult {
                    ordinal: attempt,
                    failed: error.is_some(),
                });
        }
        // An encoded body is preparation evidence, not evidence of a send.
        // Earlier safe-to-repeat tries proved that they did not send the request.
        if !matches!(error, Some(TransportError::PreDispatch(_) | TransportError::ConnectionTimeout))
            && !matches!(error, Some(TransportError::Connection(error)) if error.initial_request_not_sent())
        {
            self.record_http_payload_for_transport_attempt(attempt);
        }
        // Successful headers leave the physical attempt open for the response stream.
        let physical_outcome =
            (error.is_some() || status.is_some_and(|status| status.as_u16() >= 400))
                .then_some("failed");
        self.record_request_outcome(attempt, status, error, duration, physical_outcome);
    }
}

impl ApiTelemetry {
    fn record_http_payload_for_transport_attempt(&self, attempt: u64) {
        if let Some(context) = self.model_request.as_ref()
            && let Some(timing) = context.timing.as_ref()
            && let Some((digest, byte_count)) = context.encoded_payload_receipt.get()
            && *context.highest_started_transport_attempt.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) == Some(attempt)
            && let Some(identity) = self.physical_transport_identity(attempt)
        {
            timing.record_model_request_payload_digest(
                &identity.sampling_request_id, &identity.physical_attempt_id,
                digest.clone(), *byte_count,
            );
        }
    }

    fn record_request_outcome(
        &self,
        attempt: u64,
        status: Option<HttpStatusCode>,
        error: Option<&TransportError>,
        duration: Duration,
        physical_outcome: Option<&str>,
    ) {
        if let Some(context) = &self.model_request {
            let entered = *context.highest_started_transport_attempt.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) == Some(attempt);
            if entered && let Some(timing) = &context.timing {
                timing.mark_model_request_attempt_ended();
                if let Some(outcome) = physical_outcome
                    && let Some(identity) = self.physical_transport_identity(attempt)
                {
                    timing.record_model_attempt_outcome(&identity.physical_attempt_id, outcome, false, None);
                }
            }
            if error.is_some() {
                *context
                    .readiness
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = context
                    .timing
                    .as_ref()
                    .map(|timing| timing.begin_local_phase(TurnLocalPhase::TransportReadiness));
            }
        }
        self.last_attempt.store(attempt, Ordering::Relaxed);
        let error_message = error.map(telemetry_transport_error_message);
        let status = status.map(|s| s.as_u16());
        let debug = error
            .map(extract_response_debug_context)
            .unwrap_or_default();
        self.session_telemetry.record_api_request(
            attempt,
            status,
            error_message.as_deref(),
            duration,
            self.auth_context.auth_header_attached,
            self.auth_context.auth_header_name,
            self.auth_context.retry_after_unauthorized,
            self.auth_context.recovery_mode,
            self.auth_context.recovery_phase,
            self.request_route_telemetry.endpoint,
            debug.request_id.as_deref(),
            debug.cf_ray.as_deref(),
            debug.auth_error.as_deref(),
            debug.auth_error_code.as_deref(),
            self.auth_context.agent_identity_telemetry(),
        );
        emit_feedback_request_tags_with_auth_env(
            &FeedbackRequestTags {
                endpoint: self.request_route_telemetry.endpoint,
                auth_header_attached: self.auth_context.auth_header_attached,
                auth_header_name: self.auth_context.auth_header_name,
                auth_mode: self.auth_context.auth_mode,
                auth_retry_after_unauthorized: Some(self.auth_context.retry_after_unauthorized),
                auth_recovery_mode: self.auth_context.recovery_mode,
                auth_recovery_phase: self.auth_context.recovery_phase,
                auth_connection_reused: None,
                auth_request_id: debug.request_id.as_deref(),
                auth_cf_ray: debug.cf_ray.as_deref(),
                auth_error: debug.auth_error.as_deref(),
                auth_error_code: debug.auth_error_code.as_deref(),
                auth_recovery_followup_success: self
                    .auth_context
                    .retry_after_unauthorized
                    .then_some(error.is_none()),
                auth_recovery_followup_status: self
                    .auth_context
                    .retry_after_unauthorized
                    .then_some(status)
                    .flatten(),
            },
            &self.auth_env_telemetry,
        );
    }
}

impl SseTelemetry for ApiTelemetry {
    fn on_provider_observation(&self, observation: codex_api::ProviderObservation) {
        if let Some(request) = self.model_request.as_ref() {
            request.clock.record_provider_observation(observation);
        }
    }

    fn on_sse_poll(
        &self,
        result: &std::result::Result<
            Option<std::result::Result<Event, EventStreamError<TransportError>>>,
            tokio::time::error::Elapsed,
        >,
        duration: Duration,
    ) {
        // Decoder and carrier errors can contain provider data or URLs. Only
        // report a bounded class; the API error path still receives the original.
        let failure = match result {
            Ok(Some(Err(EventStreamError::Utf8(_)))) => "invalid or truncated SSE UTF-8",
            Ok(Some(Err(EventStreamError::Parser(_)))) => "invalid SSE framing",
            Ok(Some(Err(EventStreamError::Transport(_)))) => "SSE transport error",
            Err(_) => "idle timeout waiting for SSE",
            Ok(_) => return,
        };
        self.session_telemetry.sse_event_failed(None, duration, &failure);
    }

    fn on_sse_event(&self, kind: &str, duration: Duration, error: Option<&dyn std::fmt::Display>) {
        // Called for decoded body events, never header-derived initial events.
        if !self.first_response_event.swap(true, Ordering::AcqRel)
            && let Some(request) = self.model_request.as_ref()
        {
            request.clock.mark_first_provider_event();
            let identity = self.physical_transport_identity(self.last_attempt.load(Ordering::Relaxed));
            tracing::info!(target: "codex_core::client", { event.name = "codex.model_transport_milestone",
                sampling_request_id = %request.identity.sampling_request_id,
                physical_attempt_id = identity.as_ref().map(|identity| identity.physical_attempt_id.as_str()),
                endpoint = "first_decoded_sse_event" }, "first provider body event");
        }
        self.session_telemetry
            .log_sse_event_result(kind, duration, error);
    }

    fn on_sse_phase(&self, phase: SsePollPhase, ordinal: u64, duration: Duration) {
        let attempt = self.last_attempt.load(Ordering::Relaxed);
        let identity = (ordinal == 0)
            .then(|| self.physical_transport_identity(attempt))
            .flatten();
        let response_start = (ordinal == 0).then(|| {
            codex_otel::ResponseStartTelemetry::from_transport_timing(
                &codex_http_client::current_transport_timing(),
                identity.as_ref().map(|identity| identity.sampling_request_id.as_str()),
                identity.as_ref().map(|identity| identity.physical_attempt_id.as_str()),
                None,
            )
        });
        if let (Some(request), Some(response_start)) = (&self.model_request, &response_start) {
            request.clock.record_response_start(response_start);
        }
        self.session_telemetry.record_sse_phase_with_response_start(
            &self.logical_request_id,
            attempt,
            phase.as_str(),
            Some(ordinal),
            duration,
            response_start.as_ref(),
        );
    }

    fn on_sse_cleanup(&self, outcome: SseCleanupOutcome, duration: Duration) {
        self.session_telemetry.record_sse_phase(
            &self.logical_request_id,
            self.last_attempt.load(Ordering::Relaxed),
            outcome.as_str(),
            None,
            duration,
        );
    }
}

impl WebsocketTelemetry for ApiTelemetry {
    fn on_provider_observation(&self, observation: codex_api::ProviderObservation) {
        if let Some((_, clock)) = &self.websocket_response {
            // Admitted control frames need not produce a relayed ResponseEvent.
            // Do not treat replayable item observations as fresh ingress.
            if matches!(observation.phase,
                "queued" | "in_progress" | "scoped_output_tokens" | "server_timing" | "failed" | "incomplete"
            ) {
                self.on_response_event();
            }
            clock.record_provider_observation(observation);
        }
    }

    fn on_response_event(&self) {
        if let Some((_, clock)) = &self.websocket_response
            && !self.first_response_event.swap(true, Ordering::Relaxed)
        {
            clock.mark_first_provider_event();
        }
    }

    fn on_response_created(&self) {
        if let Some((identity, _)) = &self.websocket_response
            && let Some(timing) = self
                .websocket_response_timing
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
        {
            timing.record_retry_source_response_created(identity);
        }
    }

    fn on_response_silence(&self, silence: codex_api::ResponseSilence) {
        let Some((identity, clock)) = &self.websocket_response else {
            return;
        };
        tracing::info!(target: "codex_core::client",
            { event.name = "codex.response_silence",
            connection_id = %self.logical_request_id,
            sampling_request_id = %identity.sampling_request_id,
            physical_attempt_id = %identity.physical_attempt_id,
            attribution = silence.attribution,
            reason = silence.reason,
            response_silence_json = %serde_json::to_string(&silence).unwrap_or_default() },
            "quiet websocket response observation"
        );
        clock.record_response_silence(silence);
    }

    fn logical_transport_id(&self) -> Option<&str> {
        Some(&self.logical_request_id)
    }

    fn on_ws_request(&self, duration: Duration, error: Option<&ApiError>, connection_reused: bool) {
        if let Some((identity, clock)) = &self.websocket_response {
            clock.record_websocket_send(duration);
            if let Some(timing) = self
                .websocket_response_timing
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
            {
                // This is the Responses send wait, including the pump and sink,
                // not an isolated wire upload or provider acknowledgement.
                timing.record_transport_phase(
                    &identity.sampling_request_id,
                    &identity.physical_attempt_id,
                    "websocket_send_wait",
                    Some(duration),
                    None,
                    "responses_websocket_send",
                    None,
                );
            }
        }
        self.session_telemetry.record_model_transport_identity(
            &self.logical_request_id,
            self.websocket_response
                .as_ref()
                .map(|(identity, _)| identity.sampling_request_id.as_str()),
            self.websocket_response
                .as_ref()
                .map(|(identity, _)| identity.physical_attempt_id.as_str()),
            if self.websocket_response.is_some() {
                "model_request"
            } else {
                "connection_or_warmup"
            },
            Some(duration),
        );
        tracing::info!(target: "codex_core::client",
            { event.name = "codex.websocket_transport",
            logical_request_id = %self.logical_request_id,
            sampling_request_id = self.websocket_response.as_ref().map(|(identity, _)| identity.sampling_request_id.as_str()),
            physical_attempt_id = self.websocket_response.as_ref().map(|(identity, _)| identity.physical_attempt_id.as_str()),
            connection_reused,
            duration_us = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX),
            failed = error.is_some() },
            "websocket request observation"
        );
        let error_message = error.map(telemetry_api_error_message);
        let status = error.and_then(api_error_http_status);
        let debug = error
            .map(extract_response_debug_context_from_api_error)
            .unwrap_or_default();
        self.session_telemetry.record_websocket_request(
            duration,
            error_message.as_deref(),
            connection_reused,
            self.auth_context.agent_identity_telemetry(),
        );
        emit_feedback_request_tags_with_auth_env(
            &FeedbackRequestTags {
                endpoint: self.request_route_telemetry.endpoint,
                auth_header_attached: self.auth_context.auth_header_attached,
                auth_header_name: self.auth_context.auth_header_name,
                auth_mode: self.auth_context.auth_mode,
                auth_retry_after_unauthorized: Some(self.auth_context.retry_after_unauthorized),
                auth_recovery_mode: self.auth_context.recovery_mode,
                auth_recovery_phase: self.auth_context.recovery_phase,
                auth_connection_reused: Some(connection_reused),
                auth_request_id: debug.request_id.as_deref(),
                auth_cf_ray: debug.cf_ray.as_deref(),
                auth_error: debug.auth_error.as_deref(),
                auth_error_code: debug.auth_error_code.as_deref(),
                auth_recovery_followup_success: self
                    .auth_context
                    .retry_after_unauthorized
                    .then_some(error.is_none()),
                auth_recovery_followup_status: self
                    .auth_context
                    .retry_after_unauthorized
                    .then_some(status)
                    .flatten(),
            },
            &self.auth_env_telemetry,
        );
    }

    fn on_ws_event(
        &self,
        result: &std::result::Result<Option<std::result::Result<Message, Error>>, ApiError>,
        duration: Duration,
    ) {
        self.on_ws_event_with_ingress(result, duration, None);
    }

    fn on_ws_event_with_ingress(
        &self,
        result: &std::result::Result<Option<std::result::Result<Message, Error>>, ApiError>,
        duration: Duration,
        raw_ingress_residence: Option<Duration>,
    ) {
        if matches!(result, Ok(Some(Ok(Message::Text(text)))) if !text.is_empty())
            || matches!(result, Ok(Some(Ok(Message::Binary(bytes)))) if !bytes.is_empty())
        {
            if let Some((_, clock)) = &self.websocket_response {
                clock.mark_websocket_first_message();
            }
        }
        if let Some((identity, _)) = &self.websocket_response
            && {
                let ordinal = self.websocket_poll_count.fetch_add(1, Ordering::Relaxed);
                // Keep first, termination and error polls. Successful routine
                // polls are sampled; the exact kind metrics and provider
                // timing receipts below still observe every event.
                ordinal % 64 == 0
                    || !matches!(result, Ok(Some(Ok(message))) if !message.is_close())
            }
        {
            self.session_telemetry.record_model_transport_identity(
                &self.logical_request_id,
                Some(&identity.sampling_request_id),
                Some(&identity.physical_attempt_id),
                "model_response_poll",
                Some(duration),
            );
            tracing::info!(target: "codex_core::client",
                { event.name = "codex.websocket_response_poll",
                connection_id = %self.logical_request_id,
                sampling_request_id = %identity.sampling_request_id,
                physical_attempt_id = %identity.physical_attempt_id,
                duration_us = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX),
                raw_ingress_residence_us = raw_ingress_residence.map(|value| u64::try_from(value.as_micros()).unwrap_or(u64::MAX)) },
                "websocket response observation"
            );
        }
        self.session_telemetry
            .record_websocket_event_with_transport(
                result,
                duration,
                Some(&self.logical_request_id),
            );
    }
}

