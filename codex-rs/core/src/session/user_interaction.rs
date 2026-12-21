use super::*;
use codex_conversation::user_decision;
use crate::state::PendingUserInput;
use crate::state::UserInputDismissal;
use crate::state::UserInputOutcome;
use codex_protocol::protocol::RequestUserInputEvent;

impl Session {
    pub async fn request_user_input(
        &self,
        turn_context: &TurnContext,
        call_id: String,
        args: RequestUserInputArgs,
    ) -> Option<RequestUserInputResponse> {
        // Approval prompts must wait for an actual answer.
        self.request_user_input_with_outcome(turn_context, call_id, args, None)
            .await
            .ok()
            .flatten()
    }

    pub(crate) async fn request_user_input_with_outcome(
        &self,
        turn_context: &TurnContext,
        call_id: String,
        args: RequestUserInputArgs,
        auto_resolution_ms: Option<u64>,
    ) -> std::io::Result<Option<RequestUserInputResponse>> {
        match self
            .request_user_input_with_optional_dismissal(
                turn_context,
                call_id,
                args,
                auto_resolution_ms,
                /*allow_dismissal*/ false,
            )
            .await?
        {
            Some(UserInputOutcome::Response(response, _)) => Ok(Some(response)),
            None => Ok(None),
            Some(UserInputOutcome::Dismissed) => Err(std::io::Error::other(
                "non-dismissible user input produced a dismissal",
            )),
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub(crate) async fn request_user_input_with_optional_dismissal(
        &self,
        turn_context: &TurnContext,
        call_id: String,
        mut args: RequestUserInputArgs,
        auto_resolution_ms: Option<u64>,
        allow_dismissal: bool,
    ) -> std::io::Result<Option<UserInputOutcome>> {
        // Only the trusted caller supplies a deadline, never legacy tool arguments.
        args.auto_resolution_ms = auto_resolution_ms;
        let mut displayed_questions = args.questions.clone();
        let dismissal = if allow_dismissal {
            let [question] = displayed_questions.as_mut_slice() else {
                return Err(std::io::Error::other("dismissal requires one picker question"));
            };
            Some(UserInputDismissal::append_to(question).ok_or_else(|| {
                std::io::Error::other("dismissal requires displayed picker options")
            })?)
        } else {
            None
        };
        let _elicitation = self.services.elicitations.register();
        let sub_id = turn_context.sub_id.clone();
        let cleanup = CancellationToken::new();
        let _cleanup_on_drop = cleanup.clone().drop_guard();
        let (tx_response, rx_response) = oneshot::channel();
        let event_id = sub_id.clone();
        let response_key = format!("user-input:{}", uuid::Uuid::now_v7());
        let (originating_turn_state, prev_entry) = {
            let mut active = self.active_turn.lock().await;
            let Some(at) = active.as_mut() else {
                return Ok(None);
            };
            // A late tool/delegate must not register an old turn's response key
            // in whichever turn happens to be active now.
            let active_id = at
                .terminal
                .as_ref()
                .map(|terminal| terminal.turn_id())
                .or_else(|| {
                    at.task
                        .as_ref()
                        .map(|task| task.turn_context.sub_id.as_str())
                });
            if active_id != Some(sub_id.as_str())
                || at.terminal.as_ref().is_some_and(|terminal|
                    terminal.interrupt_pending() || terminal.interaction_released())
                || at.task.as_ref().is_some_and(|task| task.cancellation_token.is_cancelled())
            {
                return Ok(None);
            }
            let mut ts = at.turn_state.lock().await;
            let previous = ts.insert_pending_user_input(
                sub_id,
                PendingUserInput {
                    call_id: call_id.clone(),
                    response_key: response_key.clone(),
                    args,
                    dismissal,
                    tx_response,
                },
            );
            (Arc::clone(&at.turn_state), previous)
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
            artifact_picker_timeout_ms: auto_resolution_ms.filter(|_| allow_dismissal),
            call_id,
            turn_id: turn_context.sub_id.clone(),
            response_key: Some(response_key),
            questions: displayed_questions,
            auto_resolution_ms,
        });
        turn_context
            .turn_metadata_state
            .mark_user_input_requested_during_turn();
        self.send_event(turn_context, event).await;
        let _interactive_wait_guard = turn_context
            .turn_timing_state
            .begin_interactive_wait(InteractiveWaitKind::UserInput);
        rx_response.await.ok().transpose()
    }


    /// Match native input before returning to control dispatch. Its ordered
    /// append and delivery belong to a retained owner, not to the dispatcher.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub async fn notify_user_input_response_for_request(
        self: &Arc<Self>,
        sub_id: &str,
        call_id: Option<&str>,
        mut response: RequestUserInputResponse,
    ) {
        let (pending, terminal, turn_context, in_flight) = {
            let active = self.active_turn.lock().await;
            let Some(at) = active.as_ref() else {
                warn!(target: "codex_core::session", "No pending user input found for sub_id: {sub_id}");
                return;
            };
            // Terminalization takes the task under this same lock. A newly
            // admitted answer must enter its owned commit prefix before then.
            let Some(task) = at.task.as_ref() else {
                return;
            };
            let active_id = at.terminal.as_ref().map_or(
                task.turn_context.sub_id.as_str(),
                |terminal| terminal.turn_id(),
            );
            if at.terminal.as_ref().is_some_and(|terminal| {
                    terminal.interrupt_pending() || terminal.interaction_released()
                })
                || task.cancellation_token.is_cancelled()
            {
                return;
            }
            let mut ts = at.turn_state.lock().await;
            let Some(pending) = ts.remove_matching_user_input(active_id, sub_id, call_id) else {
                warn!(target: "codex_core::session", "No pending user input found for sub_id: {sub_id}");
                return;
            };
            if pending.tx_response.is_closed() {
                return;
            }
            (
                pending,
                at.terminal.clone(),
                Arc::clone(&task.turn_context),
                self.retain_tool_dispatch_commit(),
            )
        };
        let PendingUserInput {
            call_id,
            args,
            dismissal,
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
                let _ = tx_response.send(Ok(UserInputOutcome::Response(response, None)));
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
            let outcome = UserInputOutcome::Response(response, None);
            // The interrupted reply adds no native decision. Preserve the
            // retained, sampling-fenced delivery without taking the history gate.
            let delivery = tokio::spawn(async move {
                let _in_flight = in_flight;
                if let Some(terminal) = terminal {
                    terminal
                        .mark_interrupt_pending_if(|| tx_response.send(Ok(outcome)).is_ok())
                        .await;
                } else {
                    tx_response.send(Ok(outcome)).ok();
                }
            });
            if let Err(error) = delivery.await {
                warn!(target: "codex_core::session", "Interrupted user input delivery owner failed: {error}");
            }
            return;
        }

        let dismissed = dismissal
            .as_ref()
            .is_some_and(|control| control.proves_dismissal(&response));
        // An unproven dismissal claim (for example a legacy reply with only
        // the display label) still takes the regular model path, but grants no
        // native scope. Only the matched built-in action settles the picker.
        let may_record_decision = !dismissal
            .as_ref()
            .is_some_and(|control| control.is_dismissal_candidate(&response));
        let session = Arc::clone(self);
        let sub_id = sub_id.to_owned();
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
                .map_err(|_| std::io::Error::other("history commit gate is closed"))?;
                if may_record_decision
                    && let Some(item) = user_decision::AcceptedUserDecision::snapshot(
                        &sub_id, &call_id, &args, &response,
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
            let _ = tx_response.send(result.map(|decision_id| {
                if dismissed {
                    UserInputOutcome::Dismissed
                } else {
                    UserInputOutcome::Response(response, decision_id)
                }
            }));
        });
        let _ = admission.await;
    }
}
