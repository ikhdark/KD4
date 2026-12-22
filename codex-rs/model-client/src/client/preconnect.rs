//! Speculative dials, startup adoption and retry-aware handoff to the active turn.

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;
use std::time::Instant;

use codex_login::AuthManager;
use codex_model_provider_info::WEBSOCKET_CONNECT_TIMEOUT;
use codex_otel::SessionTelemetry;
use codex_protocol::config_types::ReasoningSummary as ReasoningSummaryConfig;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ReasoningEffort as ReasoningEffortConfig;
use codex_turn_timing::TurnLocalPhase;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;
use tracing::warn;

use crate::attestation::AttestationContext;
use crate::client_common::Prompt;
use crate::responses_metadata::CodexResponsesMetadata;
use super::auth_recovery::AuthRequestTelemetryContext;
use super::auth_recovery::recover_connection_error;
use super::transport::{
    build_routing_hint_header, websocket_connection_expiring, websocket_setup_fingerprint,
};
use super::{
    ModelClientSession, PreparedStartupWebsocketAttempt, StartupPrewarmClaim,
    StartupWebsocketPreconnectFailure, WebsocketConnectParams, WebsocketSession,
};

const SPAWNED_AGENT_ATTESTATION_WAIT: Duration = Duration::from_millis(100);
/// A startup dial usually lands within this long of the first turn. Past it the connect
/// timeout is what remains (15 s by default), so the turn starts a dial of its own.
const STARTUP_DIAL_HEDGE: Duration = Duration::from_millis(400);

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreconnectKind {
    Turn,
    /// Dispatch adopts a backoff prewarm only if the task is already finished.
    Backoff,
}

pub(super) struct PendingPreconnect {
    kind: PreconnectKind,
    task: AbortOnDropHandle<Result<Option<WebsocketSession>>>,
}

enum StartupDialOutcome {
    NoStartupDial,
    Disabled,
    PreconnectNotNeeded,
    AwaitingStartup,
    Hedging,
    FreshAfterHedge,
    Adopted { hedged: bool },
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
            Self::Failed { hedged } => ("startup_failed", hedged),
            Self::JoinFailed { hedged } => ("startup_join_failed", hedged),
        };
        timing.record_startup_dial_outcome(outcome, hedged);
    }
}

impl ModelClientSession {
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
        self.start_preconnect(
            PreconnectKind::Turn, model_info, service_tier, session_telemetry, responses_metadata,
        ).await;
    }

    /// Dials the replacement socket while the retry owner waits out the backoff that
    /// follows a provider close, so the retried request does not pay connection setup
    /// after the wait. Transport-only: no request is sent and the retry deadline, budget
    /// are unchanged. Dispatch adopts the socket only if it is already
    /// connected; a failed or unfinished dial is discarded and dispatch connects exactly
    /// as it would without this prewarm.
    pub async fn prewarm_websocket_during_backoff(
        &mut self,
        model_info: &ModelInfo,
        service_tier: Option<String>,
        session_telemetry: &SessionTelemetry,
        responses_metadata: &CodexResponsesMetadata,
    ) {
        self.start_preconnect(
            PreconnectKind::Backoff, model_info, service_tier, session_telemetry, responses_metadata,
        ).await;
    }

    async fn start_preconnect(
        &mut self,
        kind: PreconnectKind,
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
        self.pending_websocket_preconnect = Some(PendingPreconnect {
            kind,
            task: AbortOnDropHandle::new(tokio::spawn(dial.in_current_span())),
        });
    }

    async fn ready_for_websocket_preconnect(&mut self) -> bool {
        if self.pending_websocket_preconnect.is_some() {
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
                    || Self::is_transient_dial_failure(error)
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
        if !self.ready_for_websocket_preconnect().await {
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
                        adopted.adopted_startup_dial = adopted.connection.is_some();
                        if let Some(observation) = &adopted.startup_observation {
                            observation.claimed();
                        }
                        if let Some(timing) = &turn_timing {
                            StartupDialOutcome::Adopted { hedged }.record(timing);
                            timing.record_ready_startup_prewarm();
                        }
                        Ok(Some(adopted.into_transport_only()))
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
        self.pending_websocket_preconnect = Some(PendingPreconnect {
            kind: PreconnectKind::Turn,
            task,
        });
    }

    pub(super) async fn finish_websocket_preconnect(&mut self) -> Result<()> {
        let Some(PendingPreconnect { kind, task }) = self.pending_websocket_preconnect.take() else {
            return Ok(());
        };
        let opportunistic = kind == PreconnectKind::Backoff;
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
            Ok(Ok(Some(transport))) => {
                // The adopted socket replaces the transport, not the conversation.
                let history_seed = self.websocket_session.history_seed.take();
                self.websocket_session = transport;
                self.websocket_session.history_seed = history_seed;
            }
            Ok(Err(error)) if opportunistic && !Self::has_pending_websocket_retry_advice(&error) => {
                // Ignore ordinary speculative failures of the same transport.
                // With live provider advice, let dispatch check the failed setup
                // and hand the rejection to the existing retry owner instead.
                self.preconnect_failure_setup.take();
                warn!(target: "codex_core::client", "backoff websocket prewarm failed; connecting at dispatch: {error:#}");
            }
            Ok(Err(error)) => {
                // Count this connection attempt under the ordinary retry owner.
                // Discarding it would start another unaccounted connection wait
                // before that owner sees any failure. No prompt was dispatched.
                return Err(error);
            }
            Ok(_) => {}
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
        let auth_manager = self.client.state.provider.auth_manager();
        let mut auth_recovery = auth_manager
            .as_ref()
            .map(AuthManager::unauthorized_recovery);
        let mut pending_retry = None;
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
                Ok(_) => return Ok(true),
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
