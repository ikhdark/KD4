//! Owns the lifecycle events of a dynamic tool call.

use crate::session::*;

impl Session {
    /// Record item history before live publication. Ordered acceptance is not durability.
    pub(crate) async fn record_dynamic_tool_event(&self, event: EventMsg) -> bool {
        let thread = self.live_thread();
        if !thread.should_persist_event(&event) {
            return false;
        }
        match thread.append_items_ordered(&[RolloutItem::EventMsg(event)]).await {
            Ok(()) => true,
            Err(error) => {
                error!(target: "codex_core::session", "failed to record dynamic tool event: {error:#}");
                false
            }
        }
    }

    /// The sole live start also triggers the app-server's client request.
    pub(crate) async fn dispatch_dynamic_tool_start(
        &self,
        turn_context: &TurnContext,
        event: EventMsg,
    ) -> bool {
        let mut accepted = None;
        self.deliver_event_raw_with_receipt(
            Event { id: turn_context.sub_id.clone(), msg: event },
            Some(&mut accepted),
        )
        .await;
        accepted.is_some()
    }

    /// Close a persisted start without emitting an unmatched live completion.
    pub(crate) async fn record_dynamic_tool_completion(
        &self,
        turn_context: &TurnContext,
        item: TurnItem,
    ) {
        let event = self.turn_item_completed_event(turn_context, item);
        self.record_dynamic_tool_event(event).await;
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "active turn checks and turn state updates must remain atomic"
    )]
    pub async fn notify_dynamic_tool_response(
        &self,
        turn_id: &str,
        call_id: &str,
        response: DynamicToolOutcome,
    ) {
        let entry = {
            let mut active = self.active_turn.lock().await;
            match active.as_mut() {
                Some(at) => {
                    let mut ts = at.turn_state.lock().await;
                    ts.remove_pending_dynamic_tool(call_id, turn_id)
                }
                None => None,
            }
        };
        match entry {
            Some(tx_response) => {
                if tx_response.send(response).is_err() {
                    warn!(target: "codex_core::session",
                        call_id,
                        "dynamic tool response arrived after its receiver closed"
                    );
                }
            }
            None => {
                warn!(target: "codex_core::session", "No pending dynamic tool call found for call_id: {call_id}");
            }
        }
    }
}
