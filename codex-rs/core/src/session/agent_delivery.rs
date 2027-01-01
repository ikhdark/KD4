//! Telling the parent how a child's turn ended.

use super::*;
use crate::agent::attempt_result::AgentAttemptResult;
use crate::agent::status::AgentHandoff;
use crate::agent::status::agent_status_and_handoff_from_task;
use crate::agent::status::is_final;
use crate::agent_communication::AgentCommunicationContext;
use crate::agent_communication::AgentCommunicationKind;

const COMPLETION_STATE_NOT_RETAINED: &str =
    "failed to retain parent completion delivery recovery state";
const PEER_MAIL_STILL_QUEUED: &str =
    "non-progress peer messages still queued; receiver use not established. Recover /pending_peer_mail in Full result recovery before integration.";
const RECOVER_CHILD_OUTCOME: &str = "to recover the retained outcome; do not re-execute the child.";

impl Session {
    pub(super) async fn terminal_dispatch_status(
        &self,
        turn_context: &TurnContext,
        event: &EventMsg,
    ) -> Option<(AgentStatus, bool)> {
        // Replacement is authoritative for this turn, not for the typed
        // assignment. A diagnostic from the replaced turn must not turn this
        // event into a failed handoff for its still-active assignment.
        if matches!(event, EventMsg::TurnAborted(aborted)
            if aborted.reason == codex_protocol::protocol::TurnAbortReason::Replaced)
        {
            return agent_status_from_event(event).map(|status| (status, false));
        }
        match turn_context.terminal_error.lock().await.as_ref() {
            Some(error) => Some((AgentStatus::Errored(error.message.clone()), true)),
            None => agent_status_from_event(event).map(|status| (status, false)),
        }
    }

    pub(crate) async fn park_terminal_event_dispatch(&self, turn_context: &TurnContext, event: &EventMsg) {
        if let SessionSource::SubAgent(SubAgentSource::ThreadSpawn { agent_path: Some(_), .. }) =
            &turn_context.session_source
            && let Some(binding) = turn_context.agent_task_binding.get().and_then(Option::as_ref)
            && let Some((status, _)) = self.terminal_dispatch_status(turn_context, event).await
        {
            let coordinator = self.services.agent_control.task_coordinator();
            coordinator.park_terminal_dispatch(binding, &turn_context.sub_id, status, event.clone());
            // A live wait or a later initialization may not run maintenance
            // after this turn ends. Hand the existing recovery owner one
            // bounded opportunity to persist this parked outcome. The in-memory
            // entry or durable pending row remains authoritative on timeout.
            let coordinator = coordinator.clone();
            self.terminal_tasks.spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    coordinator.reconcile_pending_terminal_outcomes(),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => warn!(target: "codex_core::session", %error, "parked terminal dispatch remains pending"),
                    Err(_) => warn!(target: "codex_core::session", "parked terminal dispatch recovery exceeded its deadline"),
                }
            });
        }
    }

    /// Forwards terminal turn events from spawned MultiAgentV2 children to their direct parent.
    pub(crate) async fn maybe_notify_parent_of_terminal_turn(
        &self,
        turn_context: &TurnContext,
        msg: &EventMsg,
    ) -> bool {
        if !matches!(msg, EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_)) {
            return true;
        }

        let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id,
            agent_path: Some(child_agent_path),
            ..
        }) = &turn_context.session_source
        else {
            return true;
        };

        let Some((mut status, override_live_status)) = self.terminal_dispatch_status(turn_context, msg).await else {
            return true;
        };
        if override_live_status {
            self.update_agent_status(&turn_context.sub_id, msg, status.clone());
        }
        let task_coordinator = self.services.agent_control.task_coordinator();
        if !is_final(&status) {
            if let Some(binding) = turn_context.agent_task_binding.get().and_then(Option::as_ref) {
                if let Err(error) = task_coordinator
                    .record_host_completion_observation(binding, self.thread_id, &turn_context.sub_id,
                        crate::agent::task_coordinator::turn_interrupted_boundary(&turn_context.sub_id), None).await
                {
                    warn!(target: "codex_core::session", %error, "failed to retain interrupted host terminal boundary");
                    return false;
                }
                task_coordinator.finish_terminal_dispatch(binding.attempt_id, &turn_context.sub_id);
            }
            return true;
        }

        let mut protected_host_summary =
            crate::agent::task_coordinator::terminal_completion_diagnostics(&turn_context.sub_id, msg);
        let mut handoff = None;
        let mut inline_attempt = None;
        if let Some(binding) = turn_context
            .agent_task_binding
            .get()
            .and_then(Option::as_ref)
        {
            task_coordinator.mark_attempt_terminal(binding.assignment_id, binding.attempt_id);
            match task_coordinator
                .retain_terminal_outcome(binding.clone(), turn_context.sub_id.clone(), &status, msg)
                .await
            {
                Ok(false) => return true, // A successor attempt owns this path now.
                Ok(true) => {}
                Err(error) => {
                    warn!(target: "codex_core::session", %error, "failed to retain terminal reconciliation obligation");
                    return false;
                }
            }
            if let Err(error) = task_coordinator
                .record_host_completion_and_seal(
                    binding,
                    child_agent_path,
                    self.thread_id,
                    &turn_context.sub_id,
                    &status,
                    msg,
                )
                .await
            {
                warn!(target: "codex_core::session", %error, "failed to retain host completion observations");
                return false;
            }
            let assignment_id = binding.assignment_id;
            match task_coordinator.get_agent_task(assignment_id, None).await {
                Ok(task) => {
                    if task.current_attempt.attempt_id != binding.attempt_id {
                        return true;
                    }
                    protected_host_summary =
                        crate::agent::status::completion_diagnostics_from_task(&task);
                    if let Some(notice) = task_coordinator.review_notice(&task).await {
                        protected_host_summary = Some(match protected_host_summary {
                            Some(summary) if summary != crate::agent::status::NO_COMPLETION_DIAGNOSTICS =>
                                format!("{summary}\n{notice}"),
                            _ => notice,
                        });
                    }
                    let mut projected_from = None;
                    if let Some((durable_status, durable_handoff)) =
                        agent_status_and_handoff_from_task(&task, Some((binding.attempt_id, &status)))
                    {
                        // Only completed prose/surfaces survive the durable projection.
                        // Keep a displaced terminal event separately from the seal.
                        if !matches!((&status, &durable_status),
                            (AgentStatus::Completed(Some(_)), AgentStatus::Completed(_)) |
                            (AgentStatus::CompletedWithSurface { .. }, AgentStatus::CompletedWithSurface { .. }))
                        {
                            projected_from = Some(status);
                        }
                        status = durable_status;
                        handoff = durable_handoff;
                        self.update_agent_status(&turn_context.sub_id, msg, status.clone());
                    }
                    task_coordinator.emit_terminal_metrics_from_snapshot(
                        &task,
                        &turn_context.session_telemetry,
                    );
                    inline_attempt = Some(AgentAttemptResult::delivered(task, projected_from));
                }
                Err(error) => {
                    warn!(target: "codex_core::session", %assignment_id, %error, "failed to load durable typed-agent outcome for parent notification");
                    return false;
                }
            }
        }

        let delivered = self
            .forward_child_completion_to_parent(
                turn_context,
                *parent_thread_id,
                child_agent_path,
                status,
                handoff,
                inline_attempt.as_ref(),
                // The clean-terminal marker only supersedes older durable observations
                // (see `completion_diagnostics_from_task`); it is not a parent-visible fact.
                protected_host_summary
                    .as_deref()
                    .filter(|summary| *summary != crate::agent::status::NO_COMPLETION_DIAGNOSTICS),
            )
            .await;
        if delivered
            && let Some(binding) = turn_context
                .agent_task_binding
                .get()
                .and_then(Option::as_ref)
            && let Err(error) = task_coordinator
                .acknowledge_terminal_outcome(binding.attempt_id, &turn_context.sub_id)
                .await
        {
            warn!(target: "codex_core::session", %error, "terminal reconciliation acknowledgment remains pending");
        }
        delivered
    }

    /// Sends the standard completion envelope from a spawned MultiAgentV2 child to its parent.
    async fn forward_child_completion_to_parent(
        &self,
        turn_context: &TurnContext,
        parent_thread_id: ThreadId,
        child_agent_path: &codex_protocol::AgentPath,
        status: AgentStatus,
        handoff: Option<AgentHandoff>,
        inline_attempt: Option<&AgentAttemptResult>,
        protected_host_summary: Option<&str>,
    ) -> bool {
        let Some(parent_agent_path) = child_agent_path
            .as_str()
            .rsplit_once('/')
            .and_then(|(parent, _)| codex_protocol::AgentPath::try_from(parent).ok())
        else {
            return true;
        };

        let binding = turn_context.agent_task_binding.get().and_then(Option::as_ref);
        // A queue acknowledgment is not a receiver dispatch. Preserve the
        // pending peer identities with the retained terminal report, without
        // consuming mail, waking a worker or attributing it to the receipt.
        let mut diagnostics = protected_host_summary.unwrap_or_default().to_owned();
        let peers = self.input_queue.pending_passive_mail().await.into_iter()
            .filter(|mail| &mail.author != child_agent_path && &mail.recipient == child_agent_path
                && crate::agent::control::agent_parent(mail.author.as_str()) == Some(parent_agent_path.as_str()))
            .collect::<Vec<_>>();
        if !peers.is_empty() {
            if !diagnostics.is_empty() {
                diagnostics.push('\n');
            }
            diagnostics.push_str(&format!(
                "{} {PEER_MAIL_STILL_QUEUED}",
                peers.len(),
            ));
        }
        let communication =
            crate::agent_communication::completion::inter_agent_completion_communication_with_diagnostics(
                (&self.services.agent_control, &turn_context.config.codex_home),
                (parent_thread_id, parent_agent_path),
                (child_agent_path.clone(), self.thread_id),
                &status,
                handoff,
                (binding, inline_attempt),
                (!diagnostics.is_empty()).then_some(diagnostics.as_str()),
                &peers,
            ).await;
        let mut communication = match communication {
            Ok(Some(communication)) => communication,
            Ok(None) => return true,
            Err(error) => {
                warn!(target: "codex_core::session", %error, "child result remains pending; complete report retention/delivery failed");
                if let Some(binding) = turn_context
                    .agent_task_binding
                    .get()
                    .and_then(Option::as_ref)
                    && let Err(recovery_error) = self
                        .services
                        .agent_control
                        .task_coordinator()
                        .record_host_completion_observation(
                            binding,
                            self.thread_id,
                            &crate::agent::status::parent_delivery_origin(&turn_context.sub_id),
                            error,
                            None,
                        )
                        .await
                {
                    warn!(target: "codex_core::session", %recovery_error, "{COMPLETION_STATE_NOT_RETAINED}");
                }
                return false;
            }
        };
        // Reuse mailbox identity deduplication for repeated terminal dispatch
        // of this turn. Preserve the existing stronger error identity, which
        // also coalesces repeated identical failed attempts.
        if communication.id.is_none() {
            communication.id = Some(codex_protocol::ResponseItemId::from_server(format!(
                "agent-result-{}-{}", self.thread_id, turn_context.sub_id,
            )));
        }
        let context =
            AgentCommunicationContext::new(AgentCommunicationKind::Result, self.thread_id);
        if let Err(err) = self
            .services
            .agent_control
            .send_inter_agent_communication(parent_thread_id, communication, context)
            .await
        {
            debug!(target: "codex_core::session", "failed to notify parent thread {parent_thread_id}: {err}");
            // The execution is finished. Retain a parent-visible recovery fact
            // in the existing typed receipt owner instead of resampling the child
            // or relying on this finalizer being entered again. A separate key
            // keeps this idempotent without overwriting completion diagnostics.
            if let Some(binding) = turn_context
                .agent_task_binding
                .get()
                .and_then(Option::as_ref)
            {
                let summary = format!(
                    "Automatic completion delivery to parent {parent_thread_id} failed. Read agent_task({}) {RECOVER_CHILD_OUTCOME}",
                    crate::agent::attempt_result::stored_attempt_arguments(binding.assignment_id, binding.attempt_id),
                );
                if let Err(error) = self
                    .services
                    .agent_control
                    .task_coordinator()
                    .record_host_completion_observation(
                        binding,
                        self.thread_id,
                        &crate::agent::status::parent_delivery_origin(&turn_context.sub_id),
                        summary,
                        None,
                    )
                    .await
                {
                    warn!(target: "codex_core::session", %error, "{COMPLETION_STATE_NOT_RETAINED}");
                }
            }
            return false;
        }
        true
    }

}
