//! Prepare and dispatch a physical Responses stream and hand ownership to the relay.

mod accounting;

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
use codex_otel::SessionTelemetry;
use codex_protocol::config_types::ReasoningSummary as ReasoningSummaryConfig;
use codex_protocol::error::Result;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_protocol::protocol::W3cTraceContext;
use codex_turn_timing::TurnLocalPhase;
use tracing::instrument;
use tracing::trace;

use crate::client_common::Prompt;
use crate::client_common::ResponseStream;
use crate::client_common::SelectedInputRepresentation;
use crate::responses_metadata::CodexResponsesMetadata;
use super::attempt::ModelAttemptClock;
use super::attempt::ModelAttemptState;
use super::attempt::ModelStreamDeliveryObserver;
use super::attempt::finish_failed_model_attempt;
use super::attempt::map_response_stream;
use super::auth_recovery::AuthRequestTelemetryContext;
use super::auth_recovery::recover_connection_error;
use super::request_measurements::SelectedOutputTools;
use super::retained_capture::RetainedRequestCapture;
use super::retained_capture::RetainedRequestIdentity;
use super::retained_capture::join_request_capture;
use super::telemetry::{ApiTelemetry, session_telemetry_for_request};
use super::transport::build_routing_hint_header;
use super::{
    AttemptPreparedCallback, ModelClient, ModelClientSession,
    WebsocketConnectParams, new_attempt_identity, new_sampling_request_id,
};
use accounting::AttemptAccounting;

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
            websocket.warmup = false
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
        request_trace: Option<W3cTraceContext>,
        attempt_prepared: Option<AttemptPreparedCallback>,
    ) -> Result<ResponseStream> {
        let auth_manager = self.client.state.provider.auth_manager();

        let mut auth_recovery = auth_manager
            .as_ref()
            .map(AuthManager::unauthorized_recovery);
        let mut pending_retry = None;
        loop {
            let attempt_clock = ModelAttemptClock::new();
            // Allocate correlation before connection setup, without registering
            // a physical dispatch. Failed setup receipts remain outside the
            // independently counted transport-attempt inventory.
            let attempt_identity = new_attempt_identity(sampling_request_id);
            let transport_readiness_guard = self.turn_timing.as_ref().map(|timing| {
                timing.begin_local_phase(TurnLocalPhase::TransportReadiness)
            });
            let client_setup = self.client.current_client_setup().await?;
            let request_transformation_guard =
                self.turn_timing.as_ref().map(|timing| {
                    timing.begin_local_phase(TurnLocalPhase::RequestTransformation)
                });
            let mut selected_representation = SelectedInputRepresentation::Projected;
            let mut request = self.client.build_responses_request(
                &client_setup,
                prompt,
                model_info,
                effort.clone(),
                summary,
                service_tier.clone(),
                responses_metadata,
                selected_representation,
            ).await?;
            let mut cache_comparison =
                self.client.attach_cache_comparison(&client_setup, model_info, &mut request);
            let request_auth_context = AuthRequestTelemetryContext::new(
                client_setup.api_auth.as_ref(),
                pending_retry,
            );
            self.dispatched_account = client_setup.auth.as_ref()
                .and_then(crate::account_identity::AccountChangeIdentity::from_auth);
            self.websocket_ancestry_auth_mode =
                client_setup.auth.as_ref().map(CodexAuth::auth_mode);
            let request_session_telemetry = session_telemetry_for_request(session_telemetry, &request);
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
            attempt_clock.mark_connection_setup_started();
            let request_auth_for_recovery = Arc::clone(&client_setup.api_auth);
            let request_auth_snapshot = client_setup.auth.clone();
            let connection_started = Instant::now();
            let had_connection = self.websocket_session.connection.is_some();
            let (dial_observer, dial_health) =
                self.foreground_dial_observers(&attempt_identity);
            // The connector's future is large in Windows debug builds. Keep
            // it off the stack before the timing scopes wrap it by value.
            let connection_future = Box::pin(self.websocket_connection(WebsocketConnectParams {
                model: &request.model,
                session_telemetry,
                routing_hint: build_routing_hint_header(
                    client_setup.auth.as_ref(),
                    &client_setup.api_provider,
                    &request.model,
                    request.service_tier.as_deref(),
                ),
                steer_request: cache_comparison.as_ref().and_then(|current| {
                    let route = self.steer_redial.as_ref()?.route.as_ref()?;
                    (route.scope == current.scope).then_some((model_info, &request))
                }),
                transport_session_id: client_setup
                    .transport_session_id(&request.model, responses_metadata),
                api_provider: client_setup.api_provider.clone(),
                api_auth: Arc::clone(&client_setup.api_auth),
                include_attestation: client_setup.include_attestation,
                responses_metadata,
                auth_context: request_auth_context,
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
            attempt_clock.mark_connection_setup_finished();
            if connection_result.is_ok() {
                attempt_clock.record_routing_hint(
                    "websocket_handshake",
                    self.websocket_session.routing_hint.as_ref(),
                );
            }
            if let Some(timing) = &self.turn_timing {
                self.websocket_session.record_foreground_connection(
                    timing,
                    &attempt_identity,
                    connection_started,
                    had_connection,
                    connection_result.is_ok(),
                );
            }
            match connection_result {
                Ok(_) => {}
                Err(error) => {
                    pending_retry = Some(recover_connection_error(
                        error,
                        &mut auth_recovery,
                        &request_auth_for_recovery,
                        request_auth_snapshot.as_ref(),
                        session_telemetry,
                        self.turn_timing.as_deref().map(|timing| (timing, None)),
                    ).await?);
                    continue;
                }
            }

            if let Some(turn_state) = self.turn_state.get() {
                ws_payload
                    .client_metadata
                    .get_or_insert_with(HashMap::new)
                    .insert(X_CODEX_TURN_STATE_HEADER.to_string(), turn_state.to_owned());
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
            let tool_history_replay = SelectedInputRepresentation::BothFallbacks;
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
                    let mut fallback_request = client.build_responses_request(
                        fallback_setup,
                        prompt,
                        model_info,
                        fallback_effort,
                        summary,
                        fallback_service_tier,
                        responses_metadata,
                        tool_history_replay,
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
            if let Some(fallback_request) = tool_history_fail_open_override {
                request = fallback_request;
                selected_representation = tool_history_replay;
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
                // A replay that already removed tool-history substitutions must
                // stay unreplaced when we also discard provider inheritance.
                if !selected_representation.uses_tool_history_fallback() {
                    selected_representation = SelectedInputRepresentation::StableContextFallback;
                    let mut fallback_request = self.client.build_responses_request(
                        &client_setup,
                        prompt,
                        model_info,
                        effort.clone(),
                        summary,
                        service_tier.clone(),
                        responses_metadata,
                        selected_representation,
                    ).await?;
                    fallback_request.prompt_cache_options = request.prompt_cache_options.clone();
                    self.client
                        .prepare_response_items_for_request(&mut fallback_request.input);
                    request = fallback_request;
                }
                final_payload.input = request.input.clone();
                verified_history = None;
            }
            let previous_response_id_present = final_payload.previous_response_id.is_some();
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
                    trace!(target: "codex_core::client", forecast = forecast.as_str(), ?idle, prior_input = ?last.input,
                        prior_cached = ?last.cached, prior_incremental = last.incremental,
                        responses = last.responses, idle_cache_risk = idle.as_secs() >= 240
                            && last.input.is_some_and(|n| n >= 96_000), "cache forecast");
                }
            }
            self.client
                .prepare_response_items_for_request(&mut final_payload.input);
            attempt_clock.record_request_projection(final_payload, service_tier.as_deref());
            // Preserve the full logical request for accounting even when the WebSocket
            // transport sends a delta, and normalize it exactly like the wire payload.
            let mut logical_request = request.clone();
            self.client
                .prepare_response_items_for_request(&mut logical_request.input);
            drop(request_transformation_guard);
            let websocket_connection =
                self.websocket_session.connection.as_ref().ok_or_else(|| {
                    map_api_error(ApiError::Stream(
                        "websocket connection is unavailable".to_string(),
                    ))
                })?;
            let connection_reused = self.websocket_session.connection_reused();
            let accounting = AttemptAccounting {
                request_session_telemetry: &request_session_telemetry,
                responses_metadata,
                prompt,
                request_kind,
                connection_reused,
                baseline_generation,
                provider_baseline,
                previous_response_id_present,
                selected_representation,
            };
            let essential = accounting.essential(self, &attempt_identity, &attempt_clock);
            if let Some(timing) = &self.turn_timing {
                timing.record_model_attempt_identity(
                    &attempt_identity.sampling_request_id,
                    &attempt_identity.physical_attempt_id,
                );
                timing.record_model_estimator_model(
                    &attempt_identity.sampling_request_id, &attempt_identity.physical_attempt_id,
                    &model_info.slug,
                );
            }
            attempt_clock.mark_queue_started();
            let sampling_admission = match attempt_prepared.as_ref() {
                Some(prepare) => prepare(attempt_identity.clone()).await,
                None => Ok(None),
            };
            attempt_clock.mark_queue_finished();
            let _sampling_admission = sampling_admission?;
            // Keep replay capture and transmitted metadata byte-identical.
            stamp_ws_stream_request_preparation_ms(&mut ws_request);
            let dispatched_request = Arc::new(OnceLock::<bytes::Bytes>::new());
            let mut dispatch_finished = None;
            let pending_capture = self.client.retain_or_overlap_request_capture(
                RetainedRequestCapture {
                    identity: RetainedRequestIdentity {
                        attempt: attempt_identity.clone(),
                        turn_id: responses_metadata.turn_id.clone(),
                        selected_representation: selected_representation.as_str(),
                        has_sampling_boundary: attempt_prepared.is_some(),
                    },
                    logical_request: request.clone(),
                    transport_request: ws_request.clone(),
                    replay_snapshot: prompt.replay_snapshot.clone(),
                    dispatch_overlapped: false,
                    publication_gate: None,
                    dispatch_witness: prompt.replay_snapshot.as_ref().and_then(|snapshot| {
                        if attempt_prepared.is_none() || !snapshot.canonical_history.iter()
                            .any(|item| matches!(item, codex_protocol::models::ResponseItem::Compaction { .. }))
                        {
                            return None;
                        }
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        let election = Arc::new(OnceLock::<Arc<AtomicBool>>::new());
                        dispatch_finished = Some((Arc::clone(&election), tx));
                        Some((election, rx))
                    }),
                },
                self.turn_timing.as_ref(),
            ).await?;
            let turn_timing = self.turn_timing.clone();
            let serialization_timing_guard = self
                .turn_timing
                .as_ref()
                .map(|timing| timing.begin_local_phase(TurnLocalPhase::Serialization));
            let queue_clock = attempt_clock.clone();
            let established_clock = attempt_clock.clone();
            let send_started = Arc::new(AtomicBool::new(false));
            let send_started_for_callback = Arc::clone(&send_started);
            let dispatched_request_for_callback = Arc::clone(&dispatched_request);
            let witnessed_request = Arc::clone(&dispatched_request);
            let measurement_dispatch = Arc::new(StdMutex::new(None));
            let measurement_dispatch_for_callback = Arc::clone(&measurement_dispatch);
            let measurement_owner = Arc::clone(&self.prompt_context_measurements);
            let prepared = Arc::new(StdMutex::new(None::<(bytes::Bytes, Option<String>)>));
            let prepared_for_callback = Arc::clone(&prepared);
            let transport_identity = attempt_identity.clone();
            let transport_clock = attempt_clock.clone();
            let transport_timing = self.turn_timing.as_ref().map(Arc::downgrade);
            let logical_transport_id = websocket_connection
                .logical_transport_id()
                .map(str::to_owned);
            let response_telemetry = {
                let mut telemetry = ApiTelemetry::new(request_session_telemetry.clone());
                telemetry.logical_request_id = logical_transport_id
                    .clone()
                    .unwrap_or_else(new_sampling_request_id);
                telemetry.websocket_response = Some((attempt_identity.clone(), attempt_clock.clone()));
                telemetry.websocket_response_timing = transport_timing.clone();
                Arc::new(telemetry) as Arc<dyn WebsocketTelemetry>
            };
            let startup_timing = self.startup_timing.clone();
            let used_startup_dial = self.websocket_session.adopted_startup_dial;
            let diagnostic_connection_id = self.websocket_session.diagnostic_connection_id.clone();
            let startup_connection_id = self.websocket_session.startup_observation.as_ref()
                .map(|observation| observation.connection_id().to_owned());
            let stable_context_fingerprint = prompt.stable_context_manifest.fingerprint();
            let pending_history = verified_history.is_none().then(|| {
                self.spawn_websocket_history(&request, stable_context_fingerprint)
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
            self.dispatched_cache_scope = None;
            let hint_target = self.client.models_manager.as_ref().and_then(|manager| {
                manager.hint_target(model_info, self.client.http_client_factory.clone())
            });
            let stream_result = websocket_connection
                .stream_request_with_catalog_observer(
                    &ws_request,
                    connection_reused,
                    Some(Arc::clone(&self.turn_state.issued)),
                    prompt.stream_progress_timeout,
                    move || queue_clock.mark_queue_started(),
                    turn_timing.is_some(),
                    move |request_bytes, digest| {
                        // Encoding can precede a closed consumer or denied dispatch.
                        *prepared_for_callback.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some((request_bytes, digest));
                        drop(serialization_timing_guard);
                        drop(transport_readiness_guard);
                    },
                    move || {
                        established_clock.mark_stream_established();
                        // Entering the transport can still result in a proven non-send.
                        if let Some((election, tx)) = dispatch_finished
                            && let Some(bytes) = witnessed_request.get()
                        {
                            let first = election.get().map(|sent| !sent.swap(true, Ordering::AcqRel));
                            let _ = tx.send((bytes.clone(), first));
                        }
                    },
                    Some(Arc::new(move || {
                        let identity = &transport_identity;
                        send_started_for_callback.store(true, Ordering::Release);
                        let payload = prepared.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
                        if let Some((request_bytes, digest)) = payload {
                            let dispatch = measurement_owner
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .begin(identity.physical_attempt_id.clone());
                            *measurement_dispatch_for_callback
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(dispatch);
                            if let Some(timing) = transport_timing.as_ref().and_then(std::sync::Weak::upgrade)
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
                        }
                        transport_clock.mark_dispatch_ready();
                        if let Some(timing) =
                            transport_timing.as_ref().and_then(std::sync::Weak::upgrade)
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
                        tracing::info!(target: "codex_core::client",
                            { event.name = "codex.model_transport_identity",
                            transport = "websocket",
                            logical_request_id = logical_transport_id.as_deref(),
                            sampling_request_id = %identity.sampling_request_id,
                            physical_attempt_id = %identity.physical_attempt_id,
                            connection_reused },
                            "model transport identity at send attempt"
                        );
                        if let Some(timing) = &startup_timing {
                            timing.freeze_at_first_transport_attempt(
                                startup_connection_id.as_deref(), "websocket",
                                Some(identity.physical_attempt_id.as_str()),
                            );
                        }
                    }) as Arc<dyn Fn() + Send + Sync>),
                    Some(response_telemetry),
                    move |hint| {
                        if let Some(target) = &hint_target {
                            target.observe(hint);
                        }
                    },
                )
                .await;
            // Payload preparation and queue admission precede the final auth
            // guard. Only entering the send operation proves possible dispatch.
            let may_have_sent = send_started.load(Ordering::Acquire);
            self.request_entered_transport = may_have_sent;
            if may_have_sent {
                self.websocket_session.cached_accepted_ancestry = false;
            }
            if stream_result.is_err() {
                attempt_clock.mark_completed();
            }
            let (attempt_task, measurement_cancellation) = accounting.start_diagnostics(
                self,
                logical_request,
                attempt_clock,
                attempt_identity,
                &dispatched_request,
                &measurement_dispatch,
            );
            let attempt = ModelAttemptState::pending(
                essential,
                attempt_task,
                measurement_cancellation,
                self.turn_timing.clone(),
            );
            let stream_result = match stream_result {
                Ok(stream) => stream,
                Err(err) => {
                    let err = map_api_error(err);
                    delivery.publish(false);
                    let captured = join_request_capture(pending_capture).await;
                    finish_failed_model_attempt(attempt, SelectedOutputTools::default());
                    captured?;
                    return Err(err);
                }
            };
            // Bound to the returned stream; timing will require its send-entry callback.
            self.stream_retry_source = Some(attempt.response_identity());
            self.effective_input = Some(request.input.clone());
            self.effective_consumption_input =
                Some(Arc::clone(selected_representation.source_input(prompt)));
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
                }
                self.tool_history_fail_open_pending =
                    selected_representation.uses_tool_history_fallback();
                self.websocket_session.last_request = Some(request);
                self.dispatched_cache_scope = cache_comparison.as_ref().map(|current| current.scope);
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
            stream.pending_capture = pending_capture;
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
