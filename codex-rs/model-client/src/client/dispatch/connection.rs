//! Owns connecting one dispatch attempt, including credential recovery.

use std::sync::Arc;
use std::time::Instant;

use codex_login::UnauthorizedRecovery;
use codex_otel::SessionTelemetry;
use codex_protocol::error::Result;
use codex_protocol::openai_models::ModelInfo;
use codex_api::ResponsesApiRequest;

use crate::client::CurrentClientSetup;
use crate::client::ModelClientSession;
use crate::client::WebsocketConnectParams;
use crate::client::attempt::ModelAttemptClock;
use crate::client::auth_recovery::AuthRequestTelemetryContext;
use crate::client::auth_recovery::UnauthorizedRecoveryExecution;
use crate::client::auth_recovery::recover_connection_error;
use crate::client::cache_receipts::CacheComparisonCompletion;
use crate::client::transport::build_routing_hint_header;
use crate::client_common::ResponseAttemptIdentity;
use crate::responses_metadata::CodexResponsesMetadata;

/// What the attempt loop does after dialing.
pub(super) enum AttemptConnection {
    Ready,
    /// Credentials were recovered; the next attempt reports this step.
    Retry(UnauthorizedRecoveryExecution),
}

/// The request that needs a connection, with the attempt it is charged to.
pub(super) struct AttemptConnect<'a> {
    pub(super) client_setup: &'a CurrentClientSetup,
    pub(super) model_info: &'a ModelInfo,
    pub(super) request: &'a ResponsesApiRequest,
    pub(super) responses_metadata: &'a CodexResponsesMetadata,
    pub(super) session_telemetry: &'a SessionTelemetry,
    pub(super) request_auth_context: AuthRequestTelemetryContext,
    pub(super) cache_comparison: Option<&'a CacheComparisonCompletion>,
    pub(super) stream_progress_timeout: Option<std::time::Duration>,
    pub(super) attempt_identity: &'a ResponseAttemptIdentity,
    pub(super) attempt_clock: &'a ModelAttemptClock,
}

impl ModelClientSession {
    pub(super) async fn connect_attempt(
        &mut self,
        attempt: AttemptConnect<'_>,
        auth_recovery: &mut Option<UnauthorizedRecovery>,
    ) -> Result<AttemptConnection> {
        let AttemptConnect {
            client_setup,
            model_info,
            request,
            responses_metadata,
            session_telemetry,
            request_auth_context,
            cache_comparison,
            stream_progress_timeout,
            attempt_identity,
            attempt_clock,
        } = attempt;
        attempt_clock.mark_connection_setup_started();
        let request_auth_for_recovery = Arc::clone(&client_setup.api_auth);
        let request_auth_snapshot = client_setup.auth.clone();
        let connection_started = Instant::now();
        let had_connection = self.websocket_session.connection.is_some();
        let (dial_observer, dial_health) =
            self.foreground_dial_observers(attempt_identity);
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
            steer_request: cache_comparison.and_then(|current| {
                let route = self.steer_redial.as_ref()?.route.as_ref()?;
                (route.scope == current.scope).then_some((model_info, request))
            }),
            transport_session_id: client_setup
                .transport_session_id(&request.model, responses_metadata),
            api_provider: client_setup.api_provider.clone(),
            api_auth: Arc::clone(&client_setup.api_auth),
            include_attestation: client_setup.include_attestation,
            responses_metadata,
            auth_context: request_auth_context,
            preconnect: false,
            progress_deadline: stream_progress_timeout,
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
                attempt_identity,
                connection_started,
                had_connection,
                connection_result.is_ok(),
            );
        }
        match connection_result {
            Ok(_) => Ok(AttemptConnection::Ready),
            Err(error) => Ok(AttemptConnection::Retry(recover_connection_error(
                error,
                auth_recovery,
                &request_auth_for_recovery,
                request_auth_snapshot.as_ref(),
                session_telemetry,
                self.turn_timing.as_deref().map(|timing| (timing, None)),
            ).await?)),
        }
    }
}
