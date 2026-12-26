//! Speculative dials, startup adoption and retry-aware handoff to the active turn.

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;
use std::time::Instant;

use codex_login::AuthManager;
use codex_model_provider_info::WEBSOCKET_CONNECT_TIMEOUT;
use codex_otel::SessionTelemetry;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::openai_models::ModelInfo;
use codex_turn_timing::TurnLocalPhase;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;
use tracing::warn;

use crate::attestation::AttestationContext;
use crate::responses_metadata::CodexResponsesMetadata;
use super::auth_recovery::AuthRequestTelemetryContext;
use super::auth_recovery::recover_connection_error;
use super::transport::{build_routing_hint_header, websocket_connection_expiring};
use super::{
    ModelClientSession, StartupWebsocketPreconnectFailure, WebsocketConnectParams, WebsocketSession,
};

const SPAWNED_AGENT_ATTESTATION_WAIT: Duration = Duration::from_millis(100);
/// A startup dial usually lands within this long of the first turn. Past it the connect
/// timeout is what remains (15 s by default), so the turn starts a dial of its own.
const STARTUP_DIAL_HEDGE: Duration = Duration::from_millis(400);

// Only a winning dial initiated for this turn may hand off its upgrade token.
type Preconnected = (WebsocketSession, Option<super::session::TurnRouting>);

pub(super) type PendingPreconnect = AbortOnDropHandle<Result<Option<Preconnected>>>;

/// Whether speculative setup opened a WebSocket or intentionally left dialing to the turn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WebsocketPreconnectOutcome {
    Connected,
    Skipped,
}

impl WebsocketSession {
    fn has_usable_preconnect(&self) -> bool {
        self.connection.as_ref().is_some_and(|connection| connection.closure_reason().is_none())
            && !websocket_connection_expiring(self.connected_at, Instant::now())
    }
}

enum StartupDialOutcome {
    NoStartupDial,
    Disabled,
    PreconnectNotNeeded,
    AwaitingStartup,
    Hedging,
    FreshAfterHedge,
    Adopted { hedged: bool },
    Unavailable { hedged: bool },
    Failed { hedged: bool },
    JoinFailed { hedged: bool },
}

impl StartupDialOutcome {
    fn record(self, timing: &codex_turn_timing::TurnTimingState) {
        let (outcome, hedged) = match self {
            Self::NoStartupDial => ("no_startup_dial", false),
            Self::Disabled => ("startup_disabled", false),
            Self::PreconnectNotNeeded => ("preconnect_not_needed", false),
            Self::AwaitingStartup => ("awaiting_startup", false),
            Self::Hedging => ("hedging", true),
            Self::FreshAfterHedge => ("fresh_after_hedge", true),
            Self::Adopted { hedged } => ("startup_adopted", hedged),
            Self::Unavailable { hedged } => ("startup_transport_unavailable", hedged),
            Self::Failed { hedged } => ("startup_failed", hedged),
            Self::JoinFailed { hedged } => ("startup_join_failed", hedged),
        };
        timing.record_startup_dial_outcome(outcome, hedged);
    }
}

impl ModelClientSession {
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
            let outcome = if self.client.startup_attestation_ready_hint() {
                StartupDialOutcome::NoStartupDial
            } else {
                StartupDialOutcome::Disabled
            };
            outcome.record(timing);
        }
        if !self.ready_for_websocket_preconnect() {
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
    }

    fn ready_for_websocket_preconnect(&mut self) -> bool {
        if self.pending_websocket_preconnect.is_some() {
            return false;
        }
        if self.websocket_session.connection.is_some() {
            if self.websocket_session.has_usable_preconnect() {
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
    ) -> impl std::future::Future<Output = Result<Option<Preconnected>>> + Send + 'static + use<>
    {
        let mut session = self.client.new_speculative_session();
        session.turn_state = self.turn_state.detached();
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
                    || Self::is_transient_dial_failure(error)
            }) {
                *failure_setup
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    session.failed_websocket_setup;
            }
            Ok(match result? {
                WebsocketPreconnectOutcome::Connected => {
                    let transport = std::mem::take(&mut session.websocket_session).into_transport_only();
                    Some((transport, Some(std::mem::take(&mut session.turn_state))))
                }
                WebsocketPreconnectOutcome::Skipped => None,
            })
        }
    }

    pub(super) fn has_pending_websocket_retry_advice(error: &CodexErr) -> bool {
        error.is_retryable()
            && error.retry_after().is_some_and(|advice| !advice.remaining_delay().is_zero())
    }

    fn is_ordinary_startup_dial_failure(error: &CodexErr) -> bool {
        !Self::has_pending_websocket_retry_advice(error)
            && Self::is_transient_dial_failure(error)
    }

    fn is_transient_dial_failure(error: &CodexErr) -> bool {
        match error {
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
        if !self.ready_for_websocket_preconnect() {
            if let Some(timing) = &self.turn_timing {
                StartupDialOutcome::PreconnectNotNeeded.record(timing);
            }
            return;
        }
        if let Some(timing) = &self.turn_timing {
            StartupDialOutcome::AwaitingStartup.record(timing);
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
            WEBSOCKET_CONNECT_TIMEOUT,
        );
        let task = AbortOnDropHandle::new(tokio::spawn(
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
                            StartupDialOutcome::Hedging.record(timing);
                        }
                        tokio::select! {
                            startup = &mut startup_dial => startup,
                            fresh = &mut fresh_dial => {
                                if fresh.as_ref().is_ok_and(Option::is_some)
                                    || fresh.as_ref().is_err_and(|error| !Self::is_ordinary_startup_dial_failure(error))
                                {
                                    if let Some(timing) = &turn_timing {
                                        StartupDialOutcome::FreshAfterHedge.record(timing);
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
                        // An auth-only, skipped, or expired startup dial must not
                        // displace a fresh connection or count as a ready prewarm.
                        if !adopted.has_usable_preconnect() {
                            if let Some(timing) = &turn_timing {
                                StartupDialOutcome::Unavailable { hedged }.record(timing);
                            }
                            drop(adopted);
                            return match fresh_failure {
                                Some(fresh) => fresh,
                                None => fresh_dial.await,
                            };
                        }
                        adopted.adopted_startup_dial = true;
                        if let Some(observation) = &adopted.startup_observation {
                            observation.claimed();
                        }
                        if let Some(timing) = &turn_timing {
                            StartupDialOutcome::Adopted { hedged }.record(timing);
                            timing.record_ready_startup_prewarm();
                        }
                        Ok(Some((adopted.into_transport_only(), None)))
                    }
                    Ok(Err(StartupWebsocketPreconnectFailure { error, setup })) => {
                        if let Some(timing) = &turn_timing {
                            StartupDialOutcome::Failed { hedged }.record(timing);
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
                            StartupDialOutcome::JoinFailed { hedged }.record(timing);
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
        ));
        self.pending_websocket_preconnect = Some(task);
    }

    pub(super) async fn finish_websocket_preconnect(&mut self) -> Result<()> {
        let Some(task) = self.pending_websocket_preconnect.take() else {
            return Ok(());
        };
        // A transport already selected for dispatch takes precedence over a speculative dial.
        if self.websocket_session.connection.is_some() {
            drop(task);
            return Ok(());
        }
        // Only the foreground join delays dispatch. The dial may have run
        // alongside preparation, before the physical attempt clock starts.
        let result = {
            let _readiness = self.turn_timing.as_ref()
                .map(|timing| timing.begin_local_phase(TurnLocalPhase::TransportReadiness));
            task.await
        };
        match result {
            Ok(Ok(Some((transport, routing)))) => {
                if let Some(routing) = routing {
                    self.turn_state = routing;
                }
                // The adopted socket replaces the transport, not the conversation.
                let history_seed = self.websocket_session.history_seed.take();
                self.websocket_session = transport;
                self.websocket_session.history_seed = history_seed;
            }
            Ok(Err(error)) => {
                // Count this connection attempt under the ordinary retry owner.
                // Discarding it would start another unaccounted connection wait
                // before that owner sees any failure. No prompt was dispatched.
                return Err(error);
            }
            Ok(Ok(None)) => {}
            Err(err) => warn!(target: "codex_core::client", "turn websocket preconnect join failed: {err}"),
        }
        Ok(())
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
    ) -> Result<WebsocketPreconnectOutcome> {
        self.preconnect_websocket_with_attestation(
            model_info,
            service_tier,
            session_telemetry,
            responses_metadata,
            /*startup*/ true,
        )
        .await
    }

    async fn preconnect_websocket_with_attestation(
        &mut self,
        model_info: &ModelInfo,
        service_tier: Option<String>,
        session_telemetry: &SessionTelemetry,
        responses_metadata: &CodexResponsesMetadata,
        startup: bool,
    ) -> Result<WebsocketPreconnectOutcome> {
        self.finish_websocket_preconnect().await?;
        let auth_manager = self.client.state.provider.auth_manager();
        let mut auth_recovery = auth_manager
            .as_ref()
            .map(AuthManager::unauthorized_recovery);
        let mut pending_retry = None;
        loop {
            let client_setup = self.client.current_client_setup().await?;
            if startup {
                if !self.client.startup_attestation_ready(client_setup.include_attestation) {
                    return Ok(WebsocketPreconnectOutcome::Skipped);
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
                    return Ok(WebsocketPreconnectOutcome::Skipped);
                }
            }
            let request_auth_for_recovery = Arc::clone(&client_setup.api_auth);
            let request_auth_snapshot = client_setup.auth.clone();
            let auth_context = AuthRequestTelemetryContext::new(
                client_setup.api_auth.as_ref(),
                pending_retry,
            );
            let routing_hint = build_routing_hint_header(
                client_setup.auth.as_ref(),
                &client_setup.api_provider,
                &model_info.slug,
                model_info.service_tier_for_request(service_tier.clone()).as_deref(),
            );
            let transport_session_id =
                client_setup.transport_session_id(&model_info.slug, responses_metadata);
            match self
                .websocket_connection(WebsocketConnectParams {
                    model: &model_info.slug,
                    session_telemetry,
                    api_provider: client_setup.api_provider,
                    api_auth: client_setup.api_auth,
                    include_attestation: client_setup.include_attestation,
                    responses_metadata,
                    auth_context,
                    routing_hint,
                    steer_request: None,
                    transport_session_id,
                    preconnect: true,
                    progress_deadline: None,
                })
                .await
            {
                Ok(_) => return Ok(WebsocketPreconnectOutcome::Connected),
                Err(error) => {
                    pending_retry = Some(recover_connection_error(
                        error,
                        &mut auth_recovery,
                        &request_auth_for_recovery,
                        request_auth_snapshot.as_ref(),
                        session_telemetry,
                        self.turn_timing.as_deref().map(|timing| (timing, None)),
                    ).await?);
                }
            }
        }
    }
}
