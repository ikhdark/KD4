//! Owns recording a message this agent received.

mod amended_contract;

use crate::session::*;
use crate::session::conversation_history::DURABLE_HISTORY_GATE_CLOSED;

pub(super) const FOLLOWUP_TASK_STORE_UNAVAILABLE: &str =
    "task store unavailable for recorded typed follow-up";

impl Session {
    pub(crate) async fn discard_stale_followup(
        self: &Arc<Self>,
        mail: &crate::session::input_queue::MailboxInput,
    ) -> std::io::Result<()> {
        let session = Arc::clone(self);
        let mail = mail.clone();
        let in_flight = self.retain_tool_dispatch_commit();
        tokio::spawn(async move {
            let _in_flight = in_flight;
            session.input_queue.discard_stale_followup(session.live_thread(), &mail).await
        })
        .await
        .map_err(std::io::Error::other)?
    }

    pub(crate) async fn inspect_inter_agent_followup(
        self: &Arc<Self>,
        turn: &TurnContext,
        mail: &crate::session::input_queue::MailboxInput,
    ) -> CodexResult<bool> {
        if mail.is_recorded() {
            return Ok(false);
        }
        let Some(attempt) = mail.typed_followup else {
            return Ok(true); // Passive context carries no turn authority.
        };
        let active = self.services.agent_control.task_coordinator()
            .lock_active_typed_followup(attempt, &mail.recipient, self.thread_id)
            .await
            .map_err(std::io::Error::other)?;
        if active.is_some() {
            let typed_turn = turn.extension_data
                .get::<crate::agent::task_coordinator::TypedFollowupAttempt>();
            if typed_turn.as_deref() == Some(&attempt) {
                return Ok(true);
            }
            // A legitimate correction belongs to another attempt. Let the
            // finalizer recover its unread input and schedule that exact wake.
            return Err(CodexErr::TurnAborted);
        }
        self.discard_stale_followup(mail).await?;
        Ok(false)
    }

    pub(crate) async fn record_inter_agent_communication(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        mail: crate::session::input_queue::MailboxInput,
    ) -> std::io::Result<()> {
        let session = Arc::clone(self);
        let turn_context = Arc::clone(turn_context);
        let in_flight = self.retain_tool_dispatch_commit();
        let commit = tokio::spawn(async move {
            let _in_flight = in_flight;
            let _permit = session
                .durable_history_commit_gate
                .acquire()
                .await
                .map_err(|_| std::io::Error::other(DURABLE_HISTORY_GATE_CLOSED))?;
            // A forced stop can recover a clone while this retained commit
            // settles. Check its shared outcome under the same history fence.
            if mail.is_recorded() {
                return Ok(());
            }
            let typed_followup = if let Some(attempt) = mail.typed_followup {
                let Some(active) = session.services.agent_control.task_coordinator()
                    .lock_active_typed_followup(attempt, &mail.recipient, session.thread_id)
                    .await
                    .map_err(std::io::Error::other)?
                else {
                    return session.input_queue.discard_stale_followup(session.live_thread(), &mail).await;
                };
                if !turn_context.agent_task_binding.get().and_then(Option::as_ref)
                    .is_some_and(|binding| attempt.matches(binding))
                {
                    return Err(std::io::Error::other("follow-up belongs to a different active typed attempt"));
                }
                Some(active)
            } else {
                None
            };
            let mut communication = mail.communication.clone();
            communication.set_turn_id_if_missing(&turn_context.sub_id);
            let contract = match &typed_followup {
                Some(active) => amended_contract::unseen(
                    &active.authorization, session.state.lock().await.history.raw_items(),
                )?,
                None => None,
            };
            let metadata_index = usize::from(contract.is_some());
            let received = contract.into_iter().chain([communication.to_model_input_item()]).collect::<Vec<_>>();
            let items = session.prepare_conversation_items_for_history(&turn_context, &received);
            let mut rollout = items.iter().cloned().map(RolloutItem::ResponseItem).collect::<Vec<_>>();
            // The metadata stands directly before its message.
            rollout.insert(metadata_index, RolloutItem::InterAgentCommunicationMetadata {
                trigger_turn: communication.trigger_turn,
            });
            session.persist_rollout_items_ordered(&rollout).await?;
            {
                let mut state = session.state.lock().await;
                state.record_items(
                    items.iter(),
                    turn_context.model_info.truncation_policy.into(),
                );
            }
            mail.mark_recorded();
            // The canonical receiver item, not queue admission, witnesses
            // delivery. Confirm it after the real rollout durability barrier
            // while the exact typed attempt is still fenced.
            let reclaim = match session.live_thread().flush_durable().await {
                Ok(()) => {
                    if let Some(attempt) = mail.typed_followup {
                        let id = communication.id.as_ref().ok_or_else(|| {
                            std::io::Error::other("recorded typed follow-up has no message ID")
                        })?;
                        let store = session.services.agent_control.task_coordinator().store()
                            .ok_or_else(|| std::io::Error::other(FOLLOWUP_TASK_STORE_UNAVAILABLE))?;
                        // If this update fails, leave the envelope for
                        // startup reconciliation and do not redeliver it.
                        store.confirm_followup_consumption(
                            &session.thread_id.to_string(), attempt.assignment_id,
                            attempt.attempt_id, id.as_str(), &turn_context.sub_id,
                        ).await.map_err(std::io::Error::other)?;
                    }
                    true
                }
                Err(error) => {
                    warn!(target: "codex_core::session", %error, "mailbox history durability barrier failed; envelope retained");
                    false
                }
            };
            drop(typed_followup);
            if reclaim {
                session.input_queue.acknowledge_mailbox_communication(&communication).await;
            }
            drop(_permit);
            session.send_raw_response_items(&turn_context, &items).await;
            Ok::<_, std::io::Error>(())
        });
        commit.await.map_err(|error| {
            std::io::Error::other(format!("inter-agent history commit failed: {error}"))
        })?
    }
}
