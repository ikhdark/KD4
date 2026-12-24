use super::input_queue::TurnInput;
use super::session::Session;
use super::turn_context::TurnContext;
use crate::codex_thread::InjectResponseItemsError;
use codex_protocol::models::ResponseItem;
use std::sync::Arc;

#[derive(Clone, Copy)]
enum Injection {
    Steering,
    Internal,
}

impl Session {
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
            max_items: error.max_items,
            max_bytes: error.max_bytes,
        })
    }

    /// Injects items into active work, or records them without starting a turn.
    pub(crate) async fn inject_no_new_turn(
        &self,
        items: Vec<ResponseItem>,
        current_turn_context: Option<&TurnContext>,
    ) -> codex_protocol::error::Result<()> {
        let items = match self.inject_active(items, Injection::Steering).await {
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

