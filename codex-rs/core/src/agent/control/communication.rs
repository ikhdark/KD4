//! Delivering, validating and interrupting by message, including the mailbox admission receipt.

use super::*;
use crate::agent::task_coordinator::ActiveTypedFollowup;
use crate::agent_communication::AgentCommunicationContext;
use codex_protocol::ThreadId;
use crate::agent::registry::AgentRegistry;
use crate::agent::task_coordinator::AgentTaskCoordinator;
use crate::agent::task_coordinator::TypedFollowupAttempt;
use std::sync::Arc;
use std::sync::Weak;
use super::followup_wake::FollowupWake;

impl std::fmt::Debug for MailboxTaskMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MailboxTaskMessage").finish_non_exhaustive()
    }
}

impl MailboxTaskMessage {
    pub(crate) fn typed_followup_attempt(&self) -> Option<TypedFollowupAttempt> {
        self.typed_followup.as_ref().map(|(attempt, _)| *attempt)
    }

    pub(crate) async fn lock_typed_followup_receiver(
        &self,
        recipient: &AgentPath,
    ) -> codex_agent_task_store::StoreResult<Option<ActiveTypedFollowup>> {
        let Some((attempt, coordinator)) = &self.typed_followup else {
            return Ok(None);
        };
        coordinator.lock_active_typed_followup(*attempt, recipient, self.thread_id).await
    }

    pub(crate) fn followup_wake(&self) -> Option<Arc<FollowupWake>> {
        self.followup_wake.clone()
    }

    pub(crate) fn accept(self) -> Option<Arc<FollowupWake>> {
        if let Some(registry) = self.registry.upgrade() {
            registry.update_last_task_message(self.thread_id, self.preview);
        }
        self.followup_wake
    }
}

impl AgentControl {
    pub(crate) async fn send_inter_agent_communication(
        &self,
        agent_id: ThreadId,
        communication: InterAgentCommunication,
        agent_communication_context: AgentCommunicationContext,
    ) -> CodexResult<String> {
        self.send_inter_agent_communication_for_attempt(
            agent_id, communication, agent_communication_context, None,
        ).await
    }

    pub(crate) async fn send_inter_agent_communication_for_attempt(
        &self,
        agent_id: ThreadId,
        communication: InterAgentCommunication,
        agent_communication_context: AgentCommunicationContext,
        typed_followup: Option<TypedFollowupAttempt>,
    ) -> CodexResult<String> {
        self.validate_inter_agent_communication(&communication, &agent_communication_context)?;
        if agent_communication_context.needs_attempt() != typed_followup.is_some()
            || (typed_followup.is_some() && !communication.trigger_turn)
        {
            return Err(CodexErr::InvalidRequest(
                "follow-up requires an exact typed attempt and triggering delivery".into(),
            ));
        }
        let state = self.upgrade()?;
        let followup_wake = if let Some((parent, turn_id)) = agent_communication_context
            .followup_turn_owner()
            .filter(|(parent, _)| communication.trigger_turn
                && self.state.is_direct_spawn_child(*parent, agent_id))
        {
            Some(match state.get_thread(parent).await {
                Ok(thread) => thread.codex.session
                    .followup_wake_for_active_turn(turn_id, agent_id, &self.state).await,
                Err(CodexErr::ThreadNotFound(_)) => FollowupWake::new(None, &self.state, parent, agent_id),
                Err(error) => return Err(error),
            })
        } else {
            None
        };
        let execution_guard = self
            .reserve_execution_capacity_for_turn_start(agent_id, communication.trigger_turn)
            .await?;
        self.submit_inter_agent_communication(
            agent_id,
            &state,
            communication,
            agent_communication_context,
            execution_guard,
            followup_wake,
            typed_followup,
        )
        .await
    }

    /// Whether this send error proves that the message was not delivered. Lists
    /// only errors raised before the message is stored: a dead receiver may
    /// instead have lost the acknowledgement, and an I/O failure can follow
    /// the write.
    pub(crate) fn send_error_precedes_delivery(error: &CodexErr) -> bool {
        matches!(
            error,
            CodexErr::InvalidRequest(_)
                | CodexErr::ThreadNotFound(_)
                | CodexErr::AgentLimitReached { .. }
                | CodexErr::UnsupportedOperation(_)
                | CodexErr::ResumeParentNotLoaded(_)
        )
    }

    pub(crate) async fn register_child_report_artifact(
        &self,
        parent_thread_id: ThreadId,
        artifact_id: String,
        origin: String,
        bytes: u64,
        sha256: String,
    ) -> CodexResult<()> {
        let parent = self.upgrade()?.get_thread(parent_thread_id).await?;
        parent.codex.session.try_register_tool_artifact_origin(
            artifact_id, origin, bytes, sha256,
        ).await
    }

    pub(crate) fn validate_inter_agent_communication(
        &self,
        communication: &InterAgentCommunication,
        agent_communication_context: &AgentCommunicationContext,
    ) -> CodexResult<()> {
        // Only the host's terminal publication may report up the agent tree.
        // Queue-only progress still interrupts an active parent's sampling;
        // reject it before loading a target, reserving capacity, or enqueuing.
        let reports_to_ancestor = is_strict_descendant(
            communication.author.as_str(),
            communication.recipient.as_str(),
        );
        if reports_to_ancestor && !agent_communication_context.is_terminal_result() {
            return Err(CodexErr::InvalidRequest(ANCESTOR_PROGRESS_REFUSAL.into()));
        }
        Ok(())
    }

    pub(crate) fn retained_input_queue(
        &self,
        id: ThreadId,
    ) -> Option<Arc<crate::session::InputQueue>> {
        self.state.retained_input_queue(id)
    }

    pub(crate) fn can_queue_inter_agent_communication(&self, id: ThreadId) -> bool {
        self.state.input_queue_for_delivery(id).is_some()
    }

    pub(crate) fn remember_input_queue(
        &self,
        id: ThreadId,
        queue: Arc<crate::session::InputQueue>,
    ) {
        self.state.remember_input_queue(id, queue);
    }

    #[allow(clippy::too_many_arguments)]
    async fn submit_inter_agent_communication(
        &self,
        agent_id: ThreadId,
        state: &Arc<ThreadManagerState>,
        communication: InterAgentCommunication,
        context: AgentCommunicationContext,
        execution_guard: Option<AgentExecutionGuard>,
        followup_wake: Option<Arc<FollowupWake>>,
        typed_followup: Option<TypedFollowupAttempt>,
    ) -> CodexResult<String> {
        let task_message = context.tracks_last_task_message().then(|| MailboxTaskMessage {
            registry: Arc::downgrade(&self.state),
            thread_id: agent_id,
            preview: last_task_message_from_communication(&communication),
            followup_wake,
            typed_followup: typed_followup.map(|attempt| (attempt, self.task_coordinator.clone())),
        });
        let communication_log_metadata = crate::agent_communication::logging_enabled()
            .then(|| crate::agent_communication::agent_communication_log_metadata(&communication));
        let queue = (!communication.trigger_turn)
            .then(|| self.state.input_queue_for_delivery(agent_id))
            .flatten();
        let result = if let Some(queue) = queue {
            state
                .enqueue_queue_only_communication(agent_id, &queue, communication, task_message)
                .await
        } else {
            let receiver = state.get_thread(agent_id).await?;
            let validation_origin = (communication.trigger_turn && communication.id.is_some())
                .then(|| context.followup_validation_scope().cloned())
                .flatten();
            let submitted = receiver
                .submit_mailbox_communication(
                    communication,
                    execution_guard,
                    validation_origin,
                    task_message,
                )
                .await;
            // Read the closure before the failed runtime is retired below; the
            // sender's tool result then names it instead of an indistinct close.
            let delivery_incomplete = matches!(submitted, Err(CodexErr::InternalAgentDied))
                .then(|| receiver.delivery_incomplete_reason())
                .flatten();
            let result = self
                .handle_thread_request_result(agent_id, state, Ok((receiver, submitted)))
                .await;
            match (result, delivery_incomplete) {
                (Err(CodexErr::InternalAgentDied), Some(reason)) => {
                    Err(CodexErr::AgentDeliveryIncomplete { reason })
                }
                (result, _) => result,
            }
        };
        if let (Some(metadata), Ok(communication_id)) =
            (communication_log_metadata, result.as_ref())
        {
            crate::agent_communication::emit_agent_communication_send(
                communication_id,
                &context,
                metadata,
                agent_id,
            );
        }
        result
    }

    /// Interrupt the current task for an existing agent thread.
    pub(crate) async fn interrupt_agent(&self, agent_id: ThreadId) -> CodexResult<String> {
        let state = self.upgrade()?;
        self.handle_thread_request_result(
            agent_id,
            &state,
            state.send_op_with_instance(agent_id, Op::Interrupt).await,
        )
        .await
    }

    pub(crate) async fn interrupt_followup_turn(
        &self,
        child: ThreadId,
        turn_id: &str,
        wake: &Arc<FollowupWake>,
    ) -> CodexResult<bool> {
        match self.upgrade()?.get_thread(child).await {
            Ok(thread) => Ok(thread.codex.session.interrupt_followup_turn(turn_id, wake).await),
            Err(CodexErr::ThreadNotFound(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Only a loaded actor can be interrupted. Do not reconstruct a cold
    /// receipt or treat a failed manager lookup as a confirmed idle child.
    async fn running_spawn_thread(
        &self,
        child: ThreadId,
    ) -> CodexResult<Option<Arc<crate::codex_thread::CodexThread>>> {
        let thread = match self.upgrade()?.get_thread(child).await {
            Ok(thread) => thread,
            Err(CodexErr::ThreadNotFound(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        match thread.agent_status().await {
            AgentStatus::PendingInit | AgentStatus::Running => Ok(Some(thread)),
            AgentStatus::NotFound => Err(CodexErr::ThreadNotFound(child)),
            AgentStatus::Interrupted
            | AgentStatus::Completed(_)
            | AgentStatus::CompletedWithSurface { .. }
            | AgentStatus::Stopped { .. }
            | AgentStatus::Errored(_)
            | AgentStatus::Shutdown => Ok(None),
        }
    }

    pub(crate) async fn spawn_child_running(&self, child: ThreadId) -> CodexResult<bool> {
        Ok(self.running_spawn_thread(child).await?.is_some())
    }

    pub(crate) async fn interrupt_spawn_owned_agent(
        &self,
        child: ThreadId,
        root: ThreadId,
    ) -> CodexResult<bool> {
        let Some(thread) = self.running_spawn_thread(child).await? else {
            return Ok(false);
        };
        thread.codex.session.interrupt_spawn_owned_agent(&self.state, root).await
    }
}

fn last_task_message_from_communication(communication: &InterAgentCommunication) -> Option<String> {
    if communication.encrypted_content.is_some() {
        return None;
    }
    non_empty_task_message(super::super::registry::bounded_task_message_from_text(&communication.content))
}

fn non_empty_task_message(message: String) -> Option<String> {
    (!message.is_empty()).then_some(message)
}

pub(crate) const ANCESTOR_PROGRESS_REFUSAL: &str = "Sub-agents report to ancestors only at the end. Finish with one final answer, including any blockers; the host delivers the terminal result automatically. This progress message was not queued.";

/// Receiver-owned admission effects. An absent effect preserves the preview;
/// an effect with no preview explicitly clears it (including encrypted input).
pub(crate) struct MailboxTaskMessage {
    registry: Weak<AgentRegistry>,
    thread_id: ThreadId,
    preview: Option<String>,
    followup_wake: Option<Arc<FollowupWake>>,
    typed_followup: Option<(TypedFollowupAttempt, AgentTaskCoordinator)>,
}
