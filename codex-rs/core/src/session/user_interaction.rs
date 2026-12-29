use super::*;
use super::approvals::interactive_approval_owner;
use codex_conversation::user_decision;
use crate::state::AcceptedUserInput;
use crate::state::PendingUserInput;
use codex_protocol::protocol::RequestUserInputEvent;
use super::conversation_history::HISTORY_GATE_CLOSED;

const NO_PENDING_USER_INPUT: &str = "No pending user input found for reply_id:";

impl Session {
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub(crate) async fn request_user_input(
        &self,
        turn_context: &TurnContext,
        call_id: String,
        args: RequestUserInputArgs,
    ) -> std::io::Result<Option<AcceptedUserInput>> {
        let questions = args.questions.clone();
        let _elicitation = self.services.elicitations.register();
        let sub_id = turn_context.sub_id.clone();
        let cleanup = CancellationToken::new();
        let _cleanup_on_drop = cleanup.clone().drop_guard();
        let (tx_response, rx_response) = oneshot::channel();
        let event_id = sub_id.clone();
        let response_key = format!("user-input:{}", uuid::Uuid::now_v7());
        let (owner, originating_turn_state, prev_entry) = {
            let active = self.active_turn.lock().await;
            let Some(at) = active.as_ref() else {
                return Ok(None);
            };
            // Terminal claim takes the task before it releases the turn. A
            // prompt registered in that gap could never receive an answer.
            let Some(owner) = interactive_approval_owner(Some(at), &sub_id) else {
                return Ok(None);
            };
            let mut ts = at.turn_state.lock().await;
            let previous = ts.insert_pending_user_input(
                sub_id,
                PendingUserInput {
                    call_id: call_id.clone(),
                    response_key: response_key.clone(),
                    args,
                    tx_response,
                },
            );
            (owner, Arc::clone(&at.turn_state), previous)
        };
        self.terminal_tasks.spawn(async move {
            cleanup.cancelled().await;
            // The old request cannot remove a same-key replacement whose
            // response receiver is still live, even across active-turn changes.
            originating_turn_state
                .lock()
                .await
                .remove_closed_pending_user_input(&event_id);
        });
        if prev_entry.is_some() {
            warn!(target: "codex_core::session",
                "Overwriting existing pending user input for sub_id: {}",
                turn_context.sub_id
            );
        }
        // Replacing the keyed request must release its old waiter immediately,
        // rather than retaining its sender until the replacement also finishes.
        drop(prev_entry);

        let event = EventMsg::RequestUserInput(RequestUserInputEvent {
            call_id,
            turn_id: turn_context.sub_id.clone(),
            response_key: Some(response_key),
            questions,
        });
        turn_context
            .turn_metadata_state
            .mark_user_input_requested_during_turn();
        tokio::select! {
            biased;
            _ = owner.cancelled() => return Ok(None),
            () = self.send_event(turn_context, event) => {}
        }
        let _interactive_wait_guard = turn_context
            .turn_timing_state
            .begin_interactive_wait(InteractiveWaitKind::UserInput);
        tokio::select! {
            biased;
            _ = owner.cancelled() => Ok(None),
            response = rx_response => response.ok().transpose(),
        }
    }


    /// Match native input before returning to control dispatch. Its ordered
    /// append and delivery belong to a retained owner, not to the dispatcher.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub async fn notify_user_input_response_for_request(
        self: &Arc<Self>,
        reply_id: &str,
        call_id: Option<&str>,
        mut response: RequestUserInputResponse,
    ) {
        let (pending, terminal, turn_context, in_flight) = {
            let active = self.active_turn.lock().await;
            let Some(at) = active.as_ref() else {
                warn!(target: "codex_core::session", "{NO_PENDING_USER_INPUT} {reply_id}");
                return;
            };
            // Terminalization takes the task under this same lock. A newly
            // admitted answer must enter its owned commit prefix before then.
            let (Some(task), Some(terminal)) = (&at.task, &at.terminal) else {
                return;
            };
            let active_id = terminal.turn_id();
            let mut ts = at.turn_state.lock().await;
            if interactive_approval_owner(Some(at), active_id).is_none() {
                return;
            }
            let Some(pending) = ts.remove_matching_user_input(active_id, reply_id, call_id) else {
                warn!(target: "codex_core::session", "{NO_PENDING_USER_INPUT} {reply_id}");
                return;
            };
            if pending.tx_response.is_closed() {
                return;
            }
            (
                pending,
                Arc::clone(terminal),
                Arc::clone(&task.turn_context),
                self.retain_tool_dispatch_commit(),
            )
        };
        let PendingUserInput {
            call_id,
            args,
            tx_response,
            ..
        } = pending;
        // Apply the same interruption rule before native decisions and tool delivery.
        match response.disposition.as_ref() {
            Some(RequestUserInputDisposition::TransportError) => {
                // Delivery failed for this request. No user decision or
                // user-authorized turn interruption occurred.
                response.interrupted = true;
                response.answers.clear();
                let _in_flight = in_flight;
                let _ = tx_response.send(Ok(AcceptedUserInput { response, decision_id: None }));
                return;
            }
            Some(RequestUserInputDisposition::Interrupted) => {
                response.interrupted = true;
            }
            Some(RequestUserInputDisposition::Answered) if response.interrupted => {
                response.disposition = Some(RequestUserInputDisposition::Interrupted);
            }
            _ => {}
        }
        if response.interrupted {
            let outcome = AcceptedUserInput { response, decision_id: None };
            // The interrupted reply adds no native decision. Preserve the
            // retained, sampling-fenced delivery without taking the history gate.
            let delivery = tokio::spawn(async move {
                let _in_flight = in_flight;
                terminal
                    .mark_interrupt_pending_if(|| tx_response.send(Ok(outcome)).is_ok())
                    .await;
            });
            if let Err(error) = delivery.await {
                warn!(target: "codex_core::session", "Interrupted user input delivery owner failed: {error}");
            }
            return;
        }

        let session = Arc::clone(self);
        let (queued, admission) = oneshot::channel();
        tokio::spawn(async move {
            let _in_flight = in_flight;
            let result = async {
                let mut gate = std::pin::pin!(session.durable_history_commit_gate.acquire());
                let first_poll = futures::poll!(gate.as_mut());
                // Register in semaphore order before a later submission can
                // start a history operation. Do not wait for the permit or I/O
                // on the submission loop.
                let _ = queued.send(());
                let _commit = match first_poll {
                    std::task::Poll::Ready(result) => result,
                    std::task::Poll::Pending => gate.await,
                }
                .map_err(|_| std::io::Error::other(HISTORY_GATE_CLOSED))?;
                if let Some(item) = user_decision::AcceptedUserDecision::snapshot(
                        // A call-id-less reply may name a per-prompt key, not the turn.
                        &turn_context.sub_id, &call_id, &args, &response,
                    )
                    .map_err(std::io::Error::other)?
                {
                    // Later cancellation does not erase this accepted input.
                    session
                        .persist_rollout_items_ordered(&[RolloutItem::ResponseItem(item.clone())])
                        .await?;
                    session.state.lock().await.record_items(
                        std::iter::once(&item),
                        turn_context.model_info.truncation_policy.into(),
                    );
                    // The terminal barrier still owns stable-storage durability.
                    return Ok::<_, std::io::Error>(item.id().map(ToString::to_string));
                }
                Ok(None)
            }
            .await;
            if let Err(error) = &result {
                warn!(target: "codex_core::session", "Could not persist native user decision: {error}");
            }
            let _ = tx_response.send(result.map(|decision_id| AcceptedUserInput { response, decision_id }));
        });
        let _ = admission.await;
    }
}
