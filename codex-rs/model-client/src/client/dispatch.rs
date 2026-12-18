//! Prepare and dispatch a physical Responses stream and hand ownership to the relay.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Instant;

use codex_api::ApiError;
use codex_api::ResponseCreateWsRequest;
use codex_api::ResponsesApiRequest;
use codex_api::ResponsesWsRequest;
use codex_api::WebsocketTelemetry;
use codex_api::X_CODEX_TURN_STATE_HEADER;
use codex_api::map_api_error;
use codex_api::response_create_client_metadata;
use codex_login::AuthManager;
use codex_login::CodexAuth;
use codex_otel::ModelAttemptProviderBaseline;
use codex_otel::ModelAttemptRequestKind;
use codex_otel::ModelAttemptRetryReason;
use codex_otel::SessionTelemetry;
use codex_protocol::config_types::ReasoningSummary as ReasoningSummaryConfig;
use codex_protocol::error::Result;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_protocol::protocol::W3cTraceContext;
use codex_turn_timing::TurnLocalPhase;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;
use tracing::instrument;
use tracing::trace;
use tracing::warn;

use crate::client_common::Prompt;
use crate::client_common::ResponseStream;
use crate::responses_metadata::CodexResponsesMetadata;
use super::attempt::ModelAttemptClock;
use super::attempt::ModelAttemptGuard;
use super::attempt::ModelAttemptState;
use super::attempt::ModelStreamDeliveryObserver;
use super::attempt::finish_failed_model_attempt;
use super::attempt::map_response_stream;
use super::auth_recovery::AuthRequestTelemetryContext;
use super::auth_recovery::PendingUnauthorizedRetry;
use super::auth_recovery::handle_unauthorized;
use super::auth_recovery::is_recoverable_authentication_failure;
use super::history::PendingWebsocketHistory;
use super::request_measurements::ModelRequestMeasurements;
use super::request_measurements::PostDispatchRequestMeasurements;
use super::request_measurements::SelectedInputRepresentation;
use super::request_measurements::SelectedOutputTools;
use super::request_measurements::measure_responses_request_after_dispatch;
use super::retained_capture::RetainedRequestCapture;
use super::retained_capture::RetainedRequestIdentity;
use super::retained_capture::join_request_capture;
use super::telemetry::{ApiTelemetry, PreconnectedWebsocketTiming, session_telemetry_for_request};
use super::transport::build_routing_hint_header;
use super::{
    AttemptPreparedCallback, ModelClient, ModelClientSession, PreparedStartupWebsocketAttempt,
    WebsocketConnectParams, new_attempt_identity, new_sampling_request_id,
};

const X_CODEX_WS_STREAM_REQUEST_START_MS_CLIENT_METADATA_KEY: &str =
    "x-codex-ws-stream-request-start-ms";
const WS_REQUEST_HEADER_RESPONSES_LITE_CLIENT_METADATA_KEY: &str =
    "ws_request_header_x_openai_internal_codex_responses_lite";

impl ModelClient {
    fn build_ws_client_metadata(
        &self,
        responses_metadata: &CodexResponsesMetadata,
    ) -> HashMap<String, String> {
        let mut client_metadata = responses_metadata.client_metadata();
        client_metadata.insert(
            WS_REQUEST_HEADER_RESPONSES_LITE_CLIENT_METADATA_KEY.to_string(),
            "true".to_string(),
        );
        client_metadata
    }
}

impl ModelClientSession {
    /// Streams a turn via the Responses API over WebSocket transport.
    #[allow(clippy::too_many_arguments)]
    #[instrument(target = "codex_core::client",
        name = "model_client.stream_responses_websocket",
        level = "info",
        skip_all,
        fields(
            model = %model_info.slug,
            wire_api = "responses",
            transport = "responses_websocket",
            api.path = "responses",
            turn.has_metadata_header = responses_metadata.has_turn_metadata(),
            websocket.warmup = warmup
        )
    )]
    pub(super) async fn stream_responses_websocket(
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
    ) -> Result<ResponseStream> {
        let auth_manager = self.client.state.provider.auth_manager();

        let mut auth_recovery = auth_manager
            .as_ref()
            .map(AuthManager::unauthorized_recovery);
        let mut pending_retry = PendingUnauthorizedRetry::default();
        loop {
            // `generate=false` warmup is transport setup rather than a sampling attempt.
            let attempt_clock = (!warmup).then(ModelAttemptClock::new);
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
            let mut cache_comparison = if warmup {
                None
            } else {
                self.client.attach_cache_comparison(&client_setup, model_info, &mut request)
            };
            let request_auth_context = AuthRequestTelemetryContext::new(
                client_setup.auth.as_ref().map(CodexAuth::auth_mode),
                client_setup.api_auth.as_ref(),
                pending_retry,
            );
            if !warmup {
                self.dispatched_account = client_setup.auth.as_ref()
                    .and_then(crate::account_identity::AccountChangeIdentity::from_auth);
                self.websocket_ancestry_auth_mode =
                    client_setup.auth.as_ref().map(CodexAuth::auth_mode);
            }
            let request_session_telemetry = if warmup {
                // `generate=false` prewarm is connection setup, not an inference request.
                session_telemetry.clone()
            } else {
                session_telemetry_for_request(session_telemetry, &request)
            };
            let client_metadata = self
                .client
                .build_ws_client_metadata(responses_metadata);
            let mut ws_payload = ResponseCreateWsRequest {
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
                                    (&identity.sampling_request_id, &identity.physical_attempt_id),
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
                                (observation.provenance, observation.outcome),
                                (observation.connection_id, observation.connection_scoped),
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
                    client_setup.auth.as_ref(),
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
                preconnect: false,
                progress_deadline: prompt.stream_progress_timeout,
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
                            self.turn_timing.as_deref().map(|timing| (timing, None)),
                        )
                        .await?,
                    );
                    continue;
                }
                Err(err) => return Err(map_api_error(err)),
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
            if let Some(dispatch) = cache_comparison.as_mut() {
                dispatch.connection = self.websocket_session.diagnostic_connection_id.clone().unwrap_or_default();
                dispatch.incremental = previous_response_id_present;
                let state = dispatch.owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(last) = &state.last_cache_receipt {
                    let idle = last.completed.elapsed();
                    let forecast = last.forecast(dispatch.incremental && dispatch.connection == last.connection);
                    trace!(target: "codex_core::client", forecast, ?idle, prior_input = ?last.input,
                        prior_cached = ?last.cached, prior_incremental = last.incremental,
                        responses = last.responses, idle_cache_risk = idle.as_secs() >= 240
                            && last.input.is_some_and(|n| n >= 96_000), "cache forecast");
                }
            }
            let ResponsesWsRequest::ResponseCreate(ws_payload) = &mut ws_request;
            self.client
                .prepare_response_items_for_request(&mut ws_payload.input);
            if let Some(clock) = attempt_clock.as_ref() {
                clock.record_request_projection(ws_payload, service_tier.as_deref());
            }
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
                    map_api_error(ApiError::Stream(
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
                            selected_representation: selected_representation.as_str(),
                            has_sampling_boundary: attempt_prepared.is_some(),
                        },
                        logical_request: request.clone(),
                        transport_request: ws_request.clone(),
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
            let send_started = Arc::new(AtomicBool::new(false));
            let send_started_for_callback = Arc::clone(&send_started);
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
                // The predecessor's proof when inheritance alone failed, or the
                // one a transport reset retired. The worker verifies either.
                let seed = self
                    .websocket_session
                    .proven_history_seed()
                    .or_else(|| self.websocket_session.history_seed.clone());
                let cancellation = CancellationToken::new();
                let cancel_on_drop = cancellation.clone().drop_guard();
                PendingWebsocketHistory {
                    task: AbortOnDropHandle::new(tokio::task::spawn_blocking(move || {
                        Self::compute_websocket_history(
                            &request,
                            seed.as_ref(),
                            Some(&cancellation),
                        )
                    })),
                    _cancel_on_drop: cancel_on_drop,
                    stable_context_fingerprint,
                }
            });
            // Own delivery evidence across the send itself: a dispatched request
            // can fail or be cancelled before a response stream is handed back.
            let mut delivery = ModelStreamDeliveryObserver::new(
                attempt_identity.clone(),
                attempt_clock.clone(),
                turn_timing.clone(),
            );
            delivery.awaiting_stream = true;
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
                    Some(Arc::new(move || {
                            send_started_for_callback.store(true, Ordering::Release);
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
                    }) as Arc<dyn Fn() + Send + Sync>),
                    response_telemetry,
                )
                .await;
            // Payload preparation and queue admission precede the final auth
            // guard. Only entering the send operation proves possible dispatch.
            let may_have_sent = send_started.load(Ordering::Acquire);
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
                    let err = map_api_error(err);
                    delivery.publish(false);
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
                // This full replay's own proof is still pending. Keep its
                // predecessor's, which a transport reset would otherwise lose
                // with the baseline cleared here.
                if pending_history.is_some()
                    && let Some(seed) = self.websocket_session.proven_history_seed()
                {
                    self.websocket_session.history_seed = Some(seed);
                }
                self.websocket_session.last_request_history = None;
                self.websocket_session.pending_history = pending_history;
                if let Some(verified) = verified_history {
                    self.remember_verified_request_history(stable_context_fingerprint, Ok(verified));
                } else if warmup {
                    // Startup compatibility consumes its empty proof immediately.
                    let proof = Self::compute_websocket_history(
                        &request,
                        None,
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
                attempt,
                delivery,
                cache_comparison,
                /*retain_ancestry*/ may_have_sent,
            );
            stream.pending_capture = pending_capture.take();
            if may_have_sent {
                self.websocket_session.last_response_rx = last_request_rx;
            }
            return Ok(stream);
        }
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
