use super::input_queue::TurnInput;
use super::session::Session;
use super::turn_context::TurnContext;
use crate::codex_thread::InjectResponseItemsError;
use crate::codex_thread::TryStartTurnIfIdleError;
use crate::codex_thread::TryStartTurnIfIdleRejectionReason;
use crate::state::ActiveTurn;
use crate::state::TurnState;
use crate::tasks::RegularTask;
use crate::tasks::TasklessTurnStartupGuard;
use codex_protocol::models::ResponseItem;
use std::sync::Arc;

// Admission clears the owned batch on success and leaves it intact on refusal.
fn recover_response_items(input: Vec<TurnInput>) -> Vec<ResponseItem> {
    input.into_iter().map(|item| match item {
        TurnInput::ResponseItem(item) | TurnInput::InternalResponseItem(item) => item,
        _ => unreachable!("only response variants are constructed by injection"),
    }).collect()
}

#[derive(Clone, Copy)]
enum Injection {
    Steering,
    Internal,
}

impl Session {
    /// Returns the input if there is no active turn to inject into.
    pub async fn inject_if_running(
        &self,
        input: Vec<ResponseItem>,
    ) -> Result<(), InjectResponseItemsError> {
        self.inject_active(input, Injection::Steering).await
    }

    // Internal context is model-visible without waking user-steering consumers.
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    async fn inject_active(
        &self,
        input: Vec<ResponseItem>,
        injection: Injection,
    ) -> Result<(), InjectResponseItemsError> {
        let active = self.active_turn.lock().await;
        // Terminalization has detached the worker and may already have drained
        // its queue. Let the caller record late context in history instead.
        let Some(turn) = active.as_ref().filter(|turn| {
            turn.task.is_some() || turn.terminal.is_none()
        }) else {
            return Err(InjectResponseItemsError::NoActiveTurn(input));
        };
        let state = turn.turn_state.as_ref();
        let mut pending = Vec::with_capacity(input.len());
        let admission = match injection {
            Injection::Steering => {
                pending.extend(input.into_iter().map(TurnInput::ResponseItem));
                self.input_queue.extend_pending_input_for_active_turn_state(state, &mut pending).await
            }
            Injection::Internal => {
                pending.extend(input.into_iter().map(TurnInput::InternalResponseItem));
                self.input_queue.extend_pending_input_for_turn_state(state, &mut pending).await
            }
        };
        admission.map_err(|error| InjectResponseItemsError::PendingInputLimitExceeded {
            input: recover_response_items(pending),
            max_items: error.max_items,
            max_bytes: error.max_bytes,
        })
    }

    /// Starts a regular turn with the provided items only if automatic idle work
    /// is allowed for the current session state.
    ///
    /// This shared gate refuses idle work when a user/client turn is queued
    /// or any task is still active.
    pub(crate) async fn try_start_turn_if_idle(
        self: &Arc<Self>,
        input: Vec<ResponseItem>,
    ) -> Result<(), TryStartTurnIfIdleError> {
        if input.is_empty() {
            return Ok(());
        }
        if self.input_queue.has_pending_turn_start_work().await {
            return Err(TryStartTurnIfIdleError::new(
                TryStartTurnIfIdleRejectionReason::PendingTurnStartWork,
                input,
            ));
        }

        let Ok(task_start_permit) = self.task_start_gate.acquire().await else {
            unreachable!("session-owned task-start semaphore is never closed");
        };
        if self.input_queue.has_pending_turn_start_work().await {
            drop(task_start_permit);
            self.maybe_start_turn_for_pending_work().await;
            return Err(TryStartTurnIfIdleError::new(
                TryStartTurnIfIdleRejectionReason::PendingTurnStartWork,
                input,
            ));
        }

        let turn_state = {
            let mut active_turn = self.active_turn.lock().await;
            if active_turn.is_some() {
                return Err(TryStartTurnIfIdleError::new(
                    TryStartTurnIfIdleRejectionReason::Busy,
                    input,
                ));
            }
            let active_turn = active_turn.get_or_insert_with(ActiveTurn::default);
            Arc::clone(&active_turn.turn_state)
        };
        let mut startup_guard = TasklessTurnStartupGuard::new(self, Arc::clone(&turn_state));

        if self.input_queue.has_pending_turn_start_work().await {
            self.clear_taskless_placeholder(&turn_state).await;
            drop(task_start_permit);
            self.maybe_start_turn_for_pending_work().await;
            return Err(TryStartTurnIfIdleError::new(
                TryStartTurnIfIdleRejectionReason::PendingTurnStartWork,
                input,
            ));
        }

        let sub_id = uuid::Uuid::new_v4().to_string();
        let turn_context = match self
            .new_default_admitted_turn_with_sub_id(sub_id.clone())
            .await
        {
            Ok(turn_context) => turn_context,
            Err(error) => {
                startup_guard.recover().await;
                drop(task_start_permit);
                self.send_event_raw_without_materializing_rollout(
                    codex_protocol::protocol::Event {
                        id: sub_id,
                        msg: codex_protocol::protocol::EventMsg::Error(error.to_error_event(None)),
                    },
                )
                .await;
                return Err(TryStartTurnIfIdleError::new(
                    TryStartTurnIfIdleRejectionReason::ModelCatalogUnavailable,
                    input,
                ));
            }
        };
        self.maybe_emit_model_warnings_for_turn(turn_context.as_ref())
            .await;
        if self.input_queue.has_pending_turn_start_work().await {
            self.clear_taskless_placeholder(&turn_state).await;
            drop(task_start_permit);
            self.maybe_start_turn_for_pending_work().await;
            return Err(TryStartTurnIfIdleError::new(
                TryStartTurnIfIdleRejectionReason::PendingTurnStartWork,
                input,
            ));
        }
        let mut pending_input = input.into_iter().map(TurnInput::ResponseItem).collect();
        if let Err(reason) = self
            .admit_reserved_idle_input(&turn_state, &mut pending_input)
            .await
        {
            self.clear_taskless_placeholder(&turn_state).await;
            return Err(TryStartTurnIfIdleError::new(reason, recover_response_items(pending_input)));
        }
        let start_result = self
            .start_reserved_task_with_admission(
                &task_start_permit,
                &turn_state,
                turn_context,
                Vec::new(),
                RegularTask::new(),
            )
            .await;
        if start_result.is_ok() {
            startup_guard.disarm();
        }
        // Admission transferred ownership to the session. Taskless startup
        // recovery retains that input if installation failed; never hand a
        // second, retryable copy back to the caller.
        Ok(())
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    async fn admit_reserved_idle_input(
        &self,
        turn_state: &Arc<tokio::sync::Mutex<TurnState>>,
        input: &mut Vec<TurnInput>,
    ) -> Result<(), TryStartTurnIfIdleRejectionReason> {
        // Interrupt recovery takes this same lock before draining a taskless
        // reservation. Keep identity validation and input admission atomic so
        // accepted input cannot be inserted into an already-detached state.
        let active = self.active_turn.lock().await;
        if !active.as_ref().is_some_and(|turn| {
            turn.task.is_none()
                && turn.terminal.is_none()
                && Arc::ptr_eq(&turn.turn_state, turn_state)
        }) {
            return Err(TryStartTurnIfIdleRejectionReason::Busy);
        }
        self.input_queue
            .extend_pending_input_for_turn_state(turn_state.as_ref(), input)
            .await
            .map_err(|_| TryStartTurnIfIdleRejectionReason::PendingInputLimitExceeded)
    }

    /// Injects items into active work, or records them without starting a turn.
    pub(crate) async fn inject_no_new_turn(
        &self,
        items: Vec<ResponseItem>,
        current_turn_context: Option<&TurnContext>,
    ) -> codex_protocol::error::Result<()> {
        let items = match self.inject_if_running(items).await {
            Ok(()) => return Ok(()),
            Err(InjectResponseItemsError::NoActiveTurn(items)) => items,
            Err(error) => {
                return Err(codex_protocol::error::CodexErr::InvalidRequest(
                    error.to_string(),
                ));
            }
        };
        let default_turn_context;
        let turn_context = match current_turn_context {
            Some(turn_context) => turn_context,
            None => {
                default_turn_context = self.new_default_turn().await?;
                default_turn_context.as_ref()
            }
        };
        self.record_conversation_items(turn_context, &items).await?;
        Ok(())
    }

    /// Injects internal runtime context into active work, or records it without
    /// starting a turn. Internal context is drained normally for model
    /// projection, but it is never treated as fresh user steering.
    pub(crate) async fn inject_internal_no_new_turn(
        self: &Arc<Self>,
        items: Vec<ResponseItem>,
        current_turn_context: Option<&Arc<TurnContext>>,
    ) -> std::io::Result<()> {
        let items = match self.inject_active(items, Injection::Internal).await {
            Ok(()) => return Ok(()),
            Err(InjectResponseItemsError::NoActiveTurn(items)) => items,
            Err(error) => return Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, error)),
        };
        let default_turn_context;
        let turn_context = match current_turn_context {
            Some(turn_context) => turn_context,
            None => {
                default_turn_context = self
                    .new_default_turn()
                    .await
                    .map_err(std::io::Error::other)?;
                &default_turn_context
            }
        };
        // Once fallback recording is accepted, own both physical and live history
        // across notification cancellation. Active-turn queue admission above
        // remains cancellation-safe before it inserts any item.
        // Each notification is a distinct emission, including repeated text from
        // the same cell. Assign its normal response IDs before the commit retry key
        // is formed so intentional repeated notifications are not deduplicated.
        let items = self.prepare_conversation_items_for_history(turn_context, &items);
        self.record_conversation_items_ordered(turn_context, &items)
            .await
    }
}

