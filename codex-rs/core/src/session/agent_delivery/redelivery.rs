//! Owns what a parent still has to get after an interruption: a worker result whose first delivery
//! failed, and the word about mail that waits since a restart.

use codex_agent_task_store::PendingTerminalOutcome;

use crate::agent::control::agent_parent;
use crate::bounded_path_list::bounded_path_list;

use super::*;

const WAITING_MAIL: &str = "had arrived from agents before this chat was opened again. The model reads them with your next message:";

impl Session {
    /// The worker finished and its result is stored, but it never reached this parent. The message
    /// has the identity of the first try, so one that did arrive is not repeated.
    pub(crate) async fn deliver_retained_results(&self) {
        let coordinator = self.services.agent_control.task_coordinator();
        let undelivered = coordinator.undelivered_results().await;
        if undelivered.is_empty() {
            return;
        }
        let own_path = self.state.lock().await.session_configuration.session_source.get_agent_path()
            .unwrap_or_else(codex_protocol::AgentPath::root);
        for pending in undelivered {
            if agent_parent(&pending.binding.agent_path) != Some(own_path.as_str()) {
                continue;
            }
            if let Err(error) = self.deliver_retained_result(&own_path, pending).await {
                debug!(target: "codex_core::session", %error, "a retained worker result could not be delivered yet");
            }
        }
    }

    async fn deliver_retained_result(
        &self, own_path: &codex_protocol::AgentPath, pending: PendingTerminalOutcome,
    ) -> Result<(), String> {
        let PendingTerminalOutcome { binding, turn_id, status_json, .. } = pending;
        let control = &self.services.agent_control;
        let coordinator = control.task_coordinator();
        let observed: AgentStatus = serde_json::from_str(&status_json).map_err(|error| error.to_string())?;
        let worker = codex_protocol::AgentPath::try_from(binding.agent_path.as_str())?;
        let worker_thread = binding.thread_id.as_deref().and_then(|id| ThreadId::from_string(id).ok())
            .ok_or("the stored result names no thread")?;
        let task = coordinator.get_agent_task(binding.assignment_id, None).await.map_err(|error| error.to_string())?;
        if !is_final(&observed) || task.current_attempt.attempt_id != binding.attempt_id {
            return Ok(());
        }
        let diagnostics = crate::agent::status::terminal_diagnostics_from_task(&task);
        let outcome = ParentOutcome::of(task, binding.attempt_id, observed);
        let communication =
            crate::agent_communication::completion::inter_agent_completion_communication_with_diagnostics(
                (control, self.codex_home().await.as_path()),
                (self.thread_id, own_path.clone()),
                (worker, worker_thread),
                &outcome.status,
                outcome.handoff,
                (Some(&binding), Some(&outcome.attempt)),
                diagnostics.as_deref(),
                &[],
            ).await?;
        let Some(mut communication) = communication else { return Ok(()) };
        communication.id.get_or_insert_with(|| result_id(worker_thread, &turn_id));
        let context = AgentCommunicationContext::new(AgentCommunicationKind::Result, worker_thread);
        control.send_inter_agent_communication(self.thread_id, communication, context).await
            .map_err(|error| error.to_string())?;
        coordinator.acknowledge_terminal_outcome(binding.attempt_id, &turn_id).await
            .map_err(|error| error.to_string())
    }

    /// A restart starts no work by itself, so without this nobody would know that something waits.
    pub(in crate::session) async fn name_waiting_mail(&self) {
        if self.state.lock().await.session_configuration.session_source.is_non_root_agent() {
            return;
        }
        let mail = self.input_queue.waiting_mail_authors().await;
        if mail.is_empty() {
            return;
        }
        let count = mail.len();
        let authors = mail.into_iter().collect::<std::collections::BTreeSet<_>>().into_iter().collect::<Vec<_>>();
        self.send_event_raw(Event {
            id: INITIAL_SUBMIT_ID.to_owned(),
            msg: EventMsg::Warning(WarningEvent {
                message: format!("{count} messages {WAITING_MAIL} {}.", bounded_path_list(&authors)),
            }),
        }).await;
    }
}
