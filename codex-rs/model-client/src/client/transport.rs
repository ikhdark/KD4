//! WebSocket handshake, routing, rotation and connection reuse.

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::time::Duration;
use std::time::Instant;

use codex_api::ApiError;
use codex_api::AuthProvider;
use codex_api::Provider as ApiProvider;
use codex_api::RESPONSES_WEBSOCKETS_V2_BETA_HEADER_VALUE;
use codex_api::ResponsesWebsocketClient as ApiWebSocketResponsesClient;
use codex_api::ResponsesWebsocketConnection as ApiWebSocketConnection;
use codex_api::SharedAuthProvider;
use codex_api::TransportError;
use codex_api::X_CODEX_TURN_STATE_HEADER;
use codex_api::build_session_headers;
use codex_feedback::FeedbackRequestTags;
use codex_feedback::emit_feedback_request_tags_with_auth_env;
use codex_login::CodexAuth;
use codex_model_provider_info::OPENAI_PROVIDER_NAME;
use codex_model_provider_info::WEBSOCKET_CONNECT_TIMEOUT;
use codex_otel::SessionTelemetry;
use codex_response_debug_context::extract_response_debug_context_from_api_error;
use codex_response_debug_context::telemetry_api_error_message;
use http::HeaderMap as ApiHeaderMap;
use http::HeaderValue;
use sha2::Digest;
use sha2::Sha256;
use tracing::instrument;
use uuid::Uuid;

use crate::attestation::AttestationContext;
use crate::attestation::X_OAI_ATTESTATION_HEADER;
use crate::responses_metadata::CodexResponsesMetadata;
use super::auth_recovery::AuthRequestTelemetryContext;
use super::telemetry::{PreconnectedWebsocketTiming, api_error_http_status};
use super::{
    ModelClient, ModelClientSession, OPENAI_BETA_HEADER, RESPONSES_ENDPOINT, WebsocketConnectParams,
    WebsocketSetupFingerprint, X_CODEX_ROUTING_HINT_HEADER,
    X_RESPONSESAPI_INCLUDE_TIMING_METRICS_HEADER, add_originator_header,
};

const WEBSOCKET_SETUP_FINGERPRINT_DOMAIN: &[u8] = b"codex.websocket.setup.v1";

/// The Responses websocket ends every connection after 60 minutes and fails any
/// response still streaming on it. Rotate at a request boundary before then.
const WEBSOCKET_ROTATION_AGE: Duration = Duration::from_secs(55 * 60);

pub(super) fn websocket_connection_expiring(connected_at: Option<Instant>, now: Instant) -> bool {
    websocket_connection_expiring_for(connected_at, now, None)
}

/// The server lifetime `WEBSOCKET_ROTATION_AGE` assumes.
const WEBSOCKET_SERVER_LIFETIME: Duration = Duration::from_secs(60 * 60);

/// A request allowed to stay silent for `progress_deadline` can outlive the five
/// minutes the fixed rotation age leaves, and the server limit would then fail it
/// whole. Rotate before such a request while its deadline no longer fits. The
/// floor keeps a long deadline from retiring a socket that was just dialed.
fn websocket_connection_expiring_for(
    connected_at: Option<Instant>,
    now: Instant,
    progress_deadline: Option<Duration>,
) -> bool {
    let rotation_age = progress_deadline.map_or(WEBSOCKET_ROTATION_AGE, |deadline| {
        WEBSOCKET_SERVER_LIFETIME
            .saturating_sub(deadline)
            .clamp(WEBSOCKET_SERVER_LIFETIME / 2, WEBSOCKET_ROTATION_AGE)
    });
    connected_at
        .is_some_and(|connected_at| now.saturating_duration_since(connected_at) >= rotation_age)
}

pub(super) fn websocket_setup_fingerprint(
    provider: &ApiProvider,
    api_auth: &dyn AuthProvider,
    include_attestation: bool,
) -> Option<WebsocketSetupFingerprint> {
    let websocket_url = provider.websocket_url_for_path("responses").ok()?;
    let mut headers = provider.headers().clone();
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
    hasher.update((OPENAI_PROVIDER_NAME.len() as u64).to_be_bytes());
    hasher.update(OPENAI_PROVIDER_NAME.as_bytes());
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

impl ModelClient {
    fn build_responses_compatibility_headers(
        &self,
        responses_metadata: &CodexResponsesMetadata,
    ) -> ApiHeaderMap {
        responses_metadata.compatibility_headers()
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
        routing_hint: Option<HeaderValue>,
        transport_session_id: &str,
        include_attestation: bool,
        connect_budget: Option<Duration>,
    ) -> std::result::Result<ApiWebSocketConnection, ApiError> {
        let websocket_telemetry = ModelClientSession::build_websocket_telemetry(
            session_telemetry,
            auth_context.clone(),
            self.state.auth_env_telemetry.clone(),
        );
        // A caller's budget can only shorten the provider's own limit.
        let provider_timeout = WEBSOCKET_CONNECT_TIMEOUT;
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
            RESPONSES_ENDPOINT,
            /*connection_reused*/ false,
            response_debug.request_id.as_deref(),
            response_debug.cf_ray.as_deref(),
            response_debug.auth_error.as_deref(),
            response_debug.auth_error_code.as_deref(),
        );
        emit_feedback_request_tags_with_auth_env(
            &FeedbackRequestTags {
                endpoint: RESPONSES_ENDPOINT,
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
        headers.insert(
            X_RESPONSESAPI_INCLUDE_TIMING_METRICS_HEADER,
            HeaderValue::from_static("true"),
        );
        headers
    }
}

impl ModelClientSession {
    /// Returns a websocket connection for this turn.
    #[instrument(target = "codex_core::client",
        name = "model_client.websocket_connection",
        level = "info",
        skip_all,
        fields(
            provider = OPENAI_PROVIDER_NAME,
            wire_api = "responses",
            transport = "responses_websocket",
            api.path = "responses",
            turn.has_metadata_header = params.responses_metadata.has_turn_metadata()
        )
    )]
    pub(super) async fn websocket_connection(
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
            mut routing_hint,
            steer_request,
            transport_session_id,
            preconnect,
            progress_deadline,
        } = params;
        let setup_fingerprint = websocket_setup_fingerprint(&api_provider, api_auth.as_ref(), include_attestation);
        self.failed_websocket_setup = None;
        let socket = &self.websocket_session;
        let replacement = match socket.connection.as_ref() {
            None => Some("initial"),
            Some(_) if setup_fingerprint.is_none() => Some("setup_fingerprint_unavailable"),
            Some(_) if socket.setup_fingerprint != setup_fingerprint => Some("setup_fingerprint_changed"),
            Some(_) if socket.transport_session_id.as_deref() != Some(transport_session_id.as_str()) =>
                Some("transport_session_changed"),
            // The service tier is selected per response, not by the handshake.
            Some(_) if socket.routing_hint.as_ref().map(routing_hint_model)
                != routing_hint.as_ref().map(routing_hint_model) => Some("routing_model_changed"),
            Some(_) if websocket_connection_expiring_for(socket.connected_at, Instant::now(), progress_deadline) =>
                Some("rotation_age"),
            Some(conn) => conn.closure_reason(),
        };
        // Consume on selection, including reuse of an adopted transport. A
        // failed dial or later retry must not inherit the retired route.
        let redial = self.steer_redial.take().filter(|dial| Instant::now() < dial.expires);

        if let Some(reason) = replacement {
            let age = socket.connected_at.map(|at| at.elapsed());
            self.invalidate_incremental_history_for_transport("websocket reconnect");
            self.websocket_session.preconnected_timing = None;
            // The first dial after a steer is the one the user is waiting on.
            let connect_budget = redial.as_ref().map(|dial| dial.budget);
            // A reused socket can have a different handshake tier from the
            // current response. Preserve that route across steering just as
            // ordinary socket reuse would, without changing response billing
            // preferences or sending an abandoned previous_response_id.
            if let Some(route) = redial.and_then(|dial| dial.route)
                && let Some((model, request)) = steer_request
                && setup_fingerprint == Some(route.setup)
                && route.session_id == transport_session_id
                && route.model == request.model
                && request.service_tier.as_ref() == Some(&route.request_tier)
                && request.prompt_cache_key.as_ref() == Some(&route.cache_key)
                && let Some(current) = routing_hint.as_ref()
                && routing_hint_model(current) == routing_hint_model(&route.hint)
                && let Ok(prior) = route.hint.to_str()
                && let Some((_, tier)) = prior.split_once(";tier=")
                && model.accepts_configured_service_tier(tier)
            {
                routing_hint = Some(route.hint);
            }
            let dial_started = Instant::now();
            let connect = self.client.connect_websocket(
                session_telemetry,
                api_provider,
                api_auth,
                responses_metadata,
                auth_context,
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
            self.release_observation("connection_replaced", reason);
            tracing::info!(target: "codex_core::client", reason, ?age,
                connection = ?self.websocket_session.diagnostic_connection_id, "websocket dial selected");
            self.websocket_session.diagnostic_connection_id = Some(Uuid::now_v7().to_string());
            self.websocket_session.connection = Some(new_conn);
            self.websocket_session.preconnected_timing = preconnected_timing;
            // The handshake header stays fixed for this connection's lifetime; reused
            // requests are attributed to it, not to the hint their own request would build.
            self.websocket_session.routing_hint = routing_hint;
            self.websocket_session.transport_session_id = Some(transport_session_id);
            self.websocket_session.adopted_startup_dial = false;
            self.websocket_session.startup_observation = self.startup_timing.as_ref()
                .and_then(|timing| timing.observe_connection_ready(!self.publish_websocket_transport));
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

// Hints are constructed below as model=... with an optional ;tier=... suffix.
fn routing_hint_model(hint: &HeaderValue) -> &[u8] {
    hint.as_bytes()
        .split(|byte| *byte == b';')
        .next()
        .unwrap_or_default()
}

pub(super) fn build_routing_hint_header(
    auth: Option<&CodexAuth>,
    provider: &codex_api::Provider,
    model: &str,
    service_tier: Option<&str>,
) -> Option<HeaderValue> {
    if auth.is_none()
        || provider
            .headers()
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
