//! Owns the client handle to a running session.

use std::collections::HashMap;
use std::sync::Arc;

use async_channel::Receiver;
use async_channel::Sender;
use codex_features::Feature;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::AdditionalContextEntry;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::Op;
use codex_protocol::user_input::UserInput;
use codex_rollout::state_integration;
use codex_utils_path_uri::PathUri;
use futures::future::BoxFuture;
use futures::future::Shared;
use futures::prelude::*;
use indexmap::IndexMap;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::error;

use crate::agent::AgentStatus;
use crate::codex_thread::ThreadConfigSnapshot;
use crate::config::ConstraintResult;
use super::session::Session;
use super::session::SessionSettingsUpdate;
use super::submission_admission::QueuedSubmission;
use super::user_input::SteerInputError;

/// The high-level interface to the Codex system.
/// It operates as a queue pair where you send submissions and receive events.
pub struct Codex {
    pub(crate) tx_sub: Sender<QueuedSubmission>,
    pub(crate) rx_event: Receiver<Event>,
    // Last known status of the agent.
    pub(crate) agent_status: watch::Receiver<AgentStatus>,
    pub(crate) session: Arc<Session>,
    // Shared future for the background submission loop completion so multiple
    // callers can wait for shutdown.
    pub(crate) session_loop_termination: SessionLoopTermination,
}

pub(crate) type SessionLoopTermination = Shared<BoxFuture<'static, Result<(), &'static str>>>;

/// Reports the loop's bounded shutdown observation, not proof of retirement.
/// A deadline is superseded by a positive receipt; a real failure is not.
#[derive(Clone)]
pub(crate) enum ShutdownObservation {
    Complete,
    Pending(&'static str),
    Failed(String),
}

/// Wrapper returned by [`Codex::spawn`] containing the spawned [`Codex`] and
/// the unique session id.
pub struct CodexSpawnOk {
    pub codex: Codex,
    pub thread_id: ThreadId,
}

impl Codex {
    pub(crate) async fn request_shutdown(&self) -> CodexResult<()> {
        match self.submit(Op::Shutdown).await {
            Ok(_) => {}
            Err(CodexErr::InternalAgentDied) => {}
            Err(err) => return Err(err),
        }
        Ok(())
    }

    pub(crate) fn submission_loop_termination(&self) -> SessionLoopTermination {
        self.session.submission_loop_termination.get()
            .unwrap_or_else(|| unreachable!("published Codex has a submission loop"))
            .clone()
    }

    pub async fn shutdown_and_wait(&self) -> CodexResult<()> {
        self.request_shutdown().await?;
        self.submission_loop_termination()
            .await
            .map_err(|error| CodexErr::Fatal(error.to_string()))?;
        self.observe_retirement()
    }

    /// Rollback may discard storage, so retain the old terminal drain
    /// boundary even when the direct observation already expired.
    pub(crate) async fn shutdown_and_wait_for_terminals(&self) -> CodexResult<()> {
        self.request_shutdown().await?;
        self.session_loop_termination.clone().await
            .map_err(|error| CodexErr::Fatal(error.to_string()))?;
        self.observe_retirement()
    }

    fn observe_retirement(&self) -> CodexResult<()> {
        self.session.check_retirement_durability().map_err(CodexErr::Fatal)?;
        let observation = self.session.shutdown_observation();
        if let Some(ShutdownObservation::Failed(error)) = &observation {
            return Err(CodexErr::Fatal(error.clone()));
        }
        match self.session.retirement_result() {
            Some(result) => result.map_err(CodexErr::Fatal),
            None => Err(CodexErr::Fatal(match observation {
                Some(ShutdownObservation::Pending(message)) => message.to_string(),
                _ => "session persistence shutdown was not confirmed".to_string(),
            })),
        }
    }

    pub async fn next_event(&self) -> CodexResult<Event> {
        if self.rx_event.is_closed() {
            self.tx_sub.close();
        }
        let event = self
            .rx_event
            .recv()
            .await
            .inspect_err(|_| { self.tx_sub.close(); })
            .map_err(|_| CodexErr::InternalAgentDied)?;
        Ok(event)
    }

    /// The event queue's reason for closing this stream after a required
    /// event could not be delivered; `None` for shutdown or consumer close.
    pub(crate) fn delivery_incomplete_reason(&self) -> Option<&'static str> {
        codex_mcp::event_queue::delivery_incomplete(&self.session.tx_event)
            .map(codex_mcp::event_queue::DeliveryIncomplete::as_str)
    }

    pub async fn steer_input(
        &self,
        input: Vec<UserInput>,
        additional_context: IndexMap<String, AdditionalContextEntry>,
        expected_turn_id: Option<&str>,
        client_user_message_id: Option<String>,
        responsesapi_client_metadata: Option<HashMap<String, String>>,
    ) -> Result<String, SteerInputError> {
        self.session
            .steer_input(
                input,
                additional_context,
                expected_turn_id,
                client_user_message_id,
                responsesapi_client_metadata,
            )
            .await
    }

    pub(crate) async fn set_app_server_client_info(
        &self,
        app_server_client_name: Option<String>,
        app_server_client_version: Option<String>,
        mcp_elicitations_auto_deny: bool,
    ) -> ConstraintResult<()> {
        self.session
            .update_settings(SessionSettingsUpdate {
                app_server_client_name,
                app_server_client_version,
                ..Default::default()
            })
            .await?;
        self.session
            .services
            .latest_mcp_runtime()
            .manager()
            .set_elicitations_auto_deny(mcp_elicitations_auto_deny);
        Ok(())
    }

    pub(crate) async fn agent_status(&self) -> AgentStatus {
        self.agent_status.borrow().clone()
    }

    pub(crate) async fn thread_config_snapshot(&self) -> ThreadConfigSnapshot {
        self.session.thread_config_snapshot().await
    }

    pub(crate) async fn instruction_sources(&self) -> Vec<PathUri> {
        self.session
            .services
            .agents_md_manager
            .get_loaded()
            .await
            .as_ref()
            .map_or_else(Vec::new, |instructions| instructions.sources().collect())
    }

    pub(crate) async fn thread_primary_environment_has_shell(&self) -> Option<bool> {
        self.session
            .services
            .turn_environments
            .snapshot()
            .await
            .primary()
            .map(|_| true)
    }

    pub(crate) fn state_db(&self) -> Option<state_integration::StateDbHandle> {
        self.session.state_db()
    }

    pub(crate) fn enabled(&self, feature: Feature) -> bool {
        self.session.enabled(feature)
    }
}

pub(crate) fn session_loop_termination_from_handle(
    handle: JoinHandle<()>,
) -> SessionLoopTermination {
    async move {
        match handle.await {
            Ok(()) => Ok(()),
            Err(err) => {
                error!(target: super::LOG_TARGET, %err, "session loop terminated unexpectedly");
                Err(if err.is_panic() {
                    "session loop panicked before orderly shutdown"
                } else {
                    "session loop was cancelled before orderly shutdown"
                })
            }
        }
    }
    .boxed()
    .shared()
}
