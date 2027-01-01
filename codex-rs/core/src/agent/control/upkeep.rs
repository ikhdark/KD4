//! Owns the periodic repair of one agent tree: launches that were lost, and ended workers whose report never arrived.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use codex_agent_task_store::AttemptState;
use codex_agent_task_store::StoreResult;
use codex_otel::SessionTelemetry;
use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::protocol::AgentStatus;

use super::AgentControl;
use crate::agent::status::is_final;
use crate::agent::task_coordinator::TerminalRecovery;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

const INTERVAL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Upkeep {
    /// How often it was asked for since it started. `None` while it does not run.
    requests: Mutex<Option<u64>>,
}

impl AgentControl {
    /// Runs while the tree has an open attempt, whether or not anybody waits for it. Call it
    /// whenever work starts. A call while it runs only keeps it from ending too early.
    pub(crate) fn start_upkeep(&self, session: &Arc<Session>, turn: &TurnContext) {
        let mut requests = self.upkeep.requests.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = requests.as_mut() {
            *count += 1;
            return;
        }
        *requests = Some(0);
        drop(requests);
        let session = Arc::downgrade(session);
        let control = self.clone();
        let telemetry = turn.session_telemetry.clone();
        tokio::spawn(async move {
            let mut seen = 0;
            loop {
                tokio::time::sleep(INTERVAL).await;
                let alive = match session.upgrade() {
                    Some(session) => {
                        session.deliver_retained_results().await;
                        true
                    }
                    None => false,
                };
                let open = match control.repair_attempts(&telemetry).await {
                    Ok(open) => open,
                    Err(error) => {
                        tracing::warn!(target: "codex_core::agent::control", %error, "agent upkeep failed; trying again later");
                        true
                    }
                };
                let mut requests = control.upkeep.requests.lock().unwrap_or_else(PoisonError::into_inner);
                let asked = requests.unwrap_or_default();
                if !alive || (!open && asked == seen) {
                    *requests = None;
                    return;
                }
                seen = asked;
            }
        });
    }

    /// Whether an attempt is still open. A stopped worker keeps its work: only a follow-up or the
    /// root's own abandon ends it.
    async fn repair_attempts(&self, telemetry: &SessionTelemetry) -> StoreResult<bool> {
        let coordinator = self.task_coordinator();
        coordinator.recover_unstarted_assignments().await?;
        let (Some(store), Some(root)) = (coordinator.store(), coordinator.root_session_id()) else {
            return Ok(false);
        };
        let bindings = store.list_agent_task_bindings(root.clone()).await?;
        let assignments = bindings.iter().map(|binding| binding.assignment_id).collect::<Vec<_>>();
        let attempts = store.observe_spawn_attempts(&root, &assignments).await?;
        let mut open = false;
        for binding in bindings {
            if attempts.get(&binding.assignment_id) != Some(&(binding.attempt_id, AttemptState::Active)) {
                continue;
            }
            open = true;
            let (Some(thread_id), Ok(path)) = (
                binding.thread_id.as_deref().and_then(|id| ThreadId::from_string(id).ok()),
                AgentPath::try_from(binding.agent_path.as_str()),
            ) else {
                continue;
            };
            let status = self.get_status(thread_id).await;
            if !is_final(&status) || matches!(status, AgentStatus::NotFound) {
                continue;
            }
            // A status can be final before its turn has handed over the outcome. The coordinator
            // leaves such an attempt to that owner.
            match coordinator.seal_missing_receipt_for_attempt(&path, thread_id, &status, binding.attempt_id).await {
                Ok(TerminalRecovery::Sealed(assignment_id)) => {
                    coordinator.maybe_emit_terminal_metrics(assignment_id, telemetry).await;
                }
                Ok(TerminalRecovery::SettledOrPending | TerminalRecovery::Unattributed) => {}
                Err(error) => {
                    tracing::warn!(target: "codex_core::agent::control", %error, attempt_id = %binding.attempt_id,
                        "terminal receipt recovery remains pending");
                }
            }
        }
        Ok(open)
    }
}