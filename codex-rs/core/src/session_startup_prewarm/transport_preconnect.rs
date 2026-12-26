//! Owns dialing the provider before the first turn.

use std::sync::Arc;

use codex_features::Feature;
use codex_model_client::client::StartupWebsocketPreconnectFailure;
use codex_model_client::client::WebsocketPreconnectOutcome;
use codex_protocol::error::CodexErr;
use tokio::task::JoinHandle;
use tokio_util::task::AbortOnDropHandle;
use tracing::warn;

use crate::client::ModelClientSession;
use crate::responses_metadata::CodexResponsesMetadata;
use crate::responses_metadata::subagent_header_value;
use crate::session::session::Session;
use crate::startup_timing::PrewarmStatus;
use crate::startup_timing::StartupPhase;
use super::abort_and_drain_startup;

type StartupTransportResult = Result<ModelClientSession, StartupWebsocketPreconnectFailure>;

pub(crate) struct SessionStartupTransportHandle {
    task: AbortOnDropHandle<StartupTransportResult>,
}

impl SessionStartupTransportHandle {
    pub(super) fn new(task: JoinHandle<StartupTransportResult>) -> Self {
        Self {
            task: AbortOnDropHandle::new(task),
        }
    }

    pub(crate) async fn abort(self) {
        abort_and_drain_startup(self.task).await;
    }

    pub(crate) fn into_dial(self) -> AbortOnDropHandle<StartupTransportResult> {
        self.task
    }
}

impl Session {
    /// Begin transport-only setup as soon as the provider, auth identity, endpoint, and
    /// transport configuration are stable. Tool and prompt construction intentionally do
    /// not participate in this key or gate this work.
    pub(crate) async fn schedule_startup_transport_preconnect(self: &Arc<Self>) {
        let cancellation = self.startup_cancellation.clone();
        if !self.services.model_client.startup_attestation_ready_hint() {
            let model_client = self.services.model_client.clone();
            let task = tokio::spawn(async move {
                let auth = tokio::select! {
                    biased;
                    _ = cancellation.cancelled() => return Err(CodexErr::TurnAborted.into()),
                    auth = model_client.prewarm_auth() => auth,
                };
                if let Err(err) = auth {
                    warn!(target: super::LOG_TARGET, "startup auth prewarm failed: {err:#}");
                }
                Ok(model_client.new_speculative_session())
            });
            self.set_session_startup_transport(SessionStartupTransportHandle::new(task))
                .await;
            return;
        }

        let model_client = self.services.model_client.clone();
        let session_telemetry = self.services.session_telemetry.clone();
        let startup_timing = Arc::clone(&self.startup_timing);
        let config = self.get_config().await;
        let thread_config = self.thread_config_snapshot().await;
        let configured_service_tier = self.configured_service_tier().await;
        let models_manager = Arc::clone(&self.services.models_manager);
        let mut responses_metadata = CodexResponsesMetadata::new(
            self.installation_id.clone(),
            self.session_id().to_string(),
            self.thread_id.to_string(),
            self.current_window_id().await,
        );
        // The first turn adopts this dial, whose handshake still identifies a spawned agent.
        responses_metadata.subagent_header = subagent_header_value(&thread_config.session_source);
        responses_metadata.parent_thread_id = thread_config.session_source.parent_thread_id();
        let task = tokio::spawn(async move {
            let _preconnect = startup_timing.begin_phase(StartupPhase::TransportPreconnect);
            // Resolve routing without building a turn context or waiting for tool discovery.
            // Workers use the same root preference as actual sampling.
            let models_config = config.to_models_manager_config();
            let model_info = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err(CodexErr::TurnAborted.into()),
                result = models_manager.get_model_info(
                    &thread_config.model,
                    &models_config,
                    config.http_client_factory(),
                ) => result?,
            };
            let service_tier = crate::session::get_service_tier(
                configured_service_tier,
                config.features.enabled(Feature::FastMode),
                &model_info,
            );
            let mut client_session = model_client.new_speculative_session();
            client_session.set_startup_timing(Arc::clone(&startup_timing));
            let result = tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err(CodexErr::TurnAborted.into()),
                result = client_session
                .preconnect_websocket(
                    &model_info,
                    service_tier,
                    &session_telemetry,
                    &responses_metadata,
                )
                => result,
            };
            match result {
                Ok(WebsocketPreconnectOutcome::Connected) => {
                    startup_timing.record_prewarm_status(PrewarmStatus::TransportReady);
                    Ok(client_session)
                }
                Ok(WebsocketPreconnectOutcome::Skipped) => {
                    startup_timing.record_prewarm_status(PrewarmStatus::TransportNotPrepared);
                    Ok(client_session)
                }
                Err(err) => {
                    startup_timing.record_prewarm_status(PrewarmStatus::TransportFailed);
                    Err(client_session.startup_websocket_preconnect_failure(err))
                }
            }
        });
        self.set_session_startup_transport(SessionStartupTransportHandle::new(task))
            .await;
    }
}
