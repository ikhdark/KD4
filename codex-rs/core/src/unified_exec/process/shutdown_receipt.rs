//! The command End event is published once. A retained process can still
//! acquire a shutdown disposition after that event (for example during drain).
use super::UnifiedExecProcess;
use crate::session::Session;
use crate::tools::context::ExecShutdownStatus;
use crate::unified_exec::process_state::ProcessState;
use std::sync::{Arc, Weak};
use tokio::sync::watch;

pub(crate) const SHUTDOWN_OBSERVATION: &str = ExecShutdownStatus::OBSERVATION;

/// No process or stream ownership. The channel keeps its last observed
/// disposition after the sender is dropped, even across ledger retirement.
#[derive(Debug, Clone)]
pub(crate) struct ShutdownReceipt(watch::Receiver<ProcessState>);

impl ShutdownReceipt {
    pub(crate) fn snapshot(&self) -> (Option<ExecShutdownStatus>, Option<String>) {
        let state = self.0.borrow();
        (state.shutdown, state.failure_message.as_deref().map(bounded_failure))
    }
}

fn bounded_failure(message: &str) -> String {
    message.chars().take(2048).collect()
}

pub(super) struct PublishedOwner {
    session: Weak<Session>,
    id: u32,
}

impl UnifiedExecProcess {
    pub(in crate::unified_exec) fn observe_shutdown(
        &self,
        session: &Arc<Session>,
        id: u32,
    ) -> ShutdownReceipt {
        // Arm before reading the state: a concurrent confirmation is then
        // either in the original event or recorded by the termination owner.
        let _ = self.published_owner.set(PublishedOwner {
            session: Arc::downgrade(session),
            id,
        });
        ShutdownReceipt(self.state_rx.clone())
    }

    // Only an accepted End may arm this checkpoint. Register before
    // rechecking confirmation so either side of the race takes it once.
    pub(in crate::unified_exec) async fn settle_interrupted_check(
        &self,
        session: &Session,
        turn: &Arc<crate::session::turn_context::TurnContext>,
        call_id: &str,
    ) {
        if self.validation_interruption.get().is_none() { return; }
        *self.interrupted_check.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((Arc::clone(turn), call_id.to_owned()));
        if let Some((turn, call)) = self.take_confirmed_check() {
            crate::validation_task::policy_attempt_interrupted(session, &turn, &call).await;
        }
    }

    fn take_confirmed_check(&self) -> Option<(Arc<crate::session::turn_context::TurnContext>, String)> {
        if !self.confirmed_validation_interruption() { return None; }
        self.interrupted_check.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    }

    pub(super) fn publish_late_shutdown(&self) {
        let Some(owner) = self.published_owner.get() else { return };
        let Some(session) = owner.session.upgrade() else { return };
        let (Some(shutdown), failure) = ShutdownReceipt(self.state_rx.clone()).snapshot() else { return };
        let incarnation = self.incarnation();
        let item = session.diagnostic_item(SHUTDOWN_OBSERVATION, serde_json::json!({
            "session_id": owner.id,
            "incarnation": incarnation,
            "shutdown": shutdown,
            "failure_cause": failure,
        }));
        // Enroll before returning termination to cleanup. Service shutdown
        // may run after the ordinary terminal-task barrier already drained.
        let append = session.services.unified_exec_manager
            .track_shutdown_correction(owner.id, incarnation);
        let check = self.take_confirmed_check();
        session.terminal_tasks.clone().spawn(async move {
            if let Some((turn, call)) = check {
                crate::validation_task::policy_attempt_interrupted(&session, &turn, &call).await;
            }
            use crate::session::BackgroundCommandAppendReceipt;
            append.record(match session.persist_rollout_items_ordered(&[item]).await {
                Ok(()) => BackgroundCommandAppendReceipt::Accepted,
                Err(error) => BackgroundCommandAppendReceipt::Failed(error.to_string()),
            });
        });
    }
}
