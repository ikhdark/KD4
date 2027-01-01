//! Owns proof that a stopped thread generation may be replaced.

use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use std::sync::Arc;

use super::CodexThread;
use super::IdleAgentUnload;

const TEARDOWN_UNCONFIRMED: &str = "no confirmed runtime teardown";

/// A generation can be safe to replace even though its loop did not exit cleanly.
pub(crate) enum StoppedThreadRetirement {
    Orderly,
    ConfirmedAfterDeadline,
    ConfirmedAfterLoopFailure(&'static str),
}

impl CodexThread {
    /// Whether an agent residency holds this runtime. Its owner then decides when to unload it.
    pub fn is_resident_agent(self: &Arc<Self>) -> bool {
        self.codex.session.services.agent_control.holds_resident(self)
    }

    /// Unload this agent if it is idle and owns no work. A follow-up reloads it with its history.
    pub async fn unload_idle_agent(self: &Arc<Self>) -> IdleAgentUnload {
        self.codex
            .session
            .services
            .agent_control
            .unload_idle_agent(self.session_configured.thread_id, self)
            .await
    }

    /// Confirm orderly shutdown including the exact generation's accepted
    /// owners and, for V2 residency, the durable writer retirement barrier.
    #[doc(hidden)]
    pub async fn wait_for_orderly_retirement(&self) -> CodexResult<()> {
        self.confirm_orderly_retirement().await.map(|_| ())
    }

    pub(crate) async fn confirm_orderly_retirement(&self) -> CodexResult<StoppedThreadRetirement> {
        self.request_shutdown().await?;
        let receipt = self.confirm_orderly_drain().await?;
        crate::agent::control::AgentControl::confirm_stopped_v2_residency(self)?;
        Ok(receipt)
    }

    /// Wait for actual accepted owners, not just the bounded loop observer.
    /// Callers retiring a runtime must retain its identity/capacity until this
    /// completes. Cancelling this observer does not cancel any of the owners.
    pub async fn wait_until_drained(&self) -> CodexResult<()> {
        self.confirm_orderly_drain().await.map(|_| ())
    }

    async fn confirm_orderly_drain(&self) -> CodexResult<StoppedThreadRetirement> {
        self.codex.submission_loop_termination().await
            .map_err(|failure| CodexErr::Fatal(failure.to_string()))?;
        self.confirm_retirement().await.map_err(CodexErr::Fatal)
    }

    /// Replacement needs a positive retirement receipt, not a successful loop
    /// join by itself. Keep the abnormal outcome distinct from an orderly drain.
    pub(crate) async fn retire_stopped_generation(&self) -> CodexResult<StoppedThreadRetirement> {
        self.request_shutdown().await?;
        self.wait_for_stopped_generation().await
    }

    pub(crate) async fn wait_for_stopped_generation(&self) -> CodexResult<StoppedThreadRetirement> {
        let termination = self.codex.submission_loop_termination().await;
        let confirmation = self.confirm_retirement().await;
        match termination {
            Ok(()) => confirmation.map_err(CodexErr::Fatal),
            Err(failure) => confirmation
                .map(|_| StoppedThreadRetirement::ConfirmedAfterLoopFailure(failure))
                .map_err(|reason| CodexErr::Fatal(format!(
                    "{failure}; stopped thread retirement is unconfirmed: {reason}"
                ))),
        }
    }

    async fn confirm_retirement(&self) -> Result<StoppedThreadRetirement, String> {
        use crate::session::ShutdownObservation;

        let session = &self.codex.session;
        // A failed loop can exit before it hands off shutdown at all.
        // Closed/empty trackers and an absent writer are not receipts.
        let observed = session.shutdown_observation()
            .ok_or_else(|| TEARDOWN_UNCONFIRMED.to_string())?;
        let receipt = match observed {
            ShutdownObservation::Complete => StoppedThreadRetirement::Orderly,
            ShutdownObservation::Pending(_) => StoppedThreadRetirement::ConfirmedAfterDeadline,
            ShutdownObservation::Failed(error) => return Err(error),
        };
        if !session.terminal_tasks.is_closed() || !session.persistence_tasks.is_closed() {
            return Err(TEARDOWN_UNCONFIRMED.to_string());
        }
        session.terminal_tasks.wait().await;
        session.wait_for_ordered_history_commits().await;
        session.persistence_tasks.wait().await;
        session.retirement_result()
            .ok_or_else(|| "thread persistence retirement was not confirmed".to_string())??;
        session.check_retirement_durability()?;
        Ok(receipt)
    }
}
