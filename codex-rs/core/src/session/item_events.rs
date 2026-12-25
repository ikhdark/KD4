//! Publishing the start and completion of a turn item.

use super::*;
use crate::parse_turn_item;

pub(crate) enum BackgroundCommandAppendReceipt {
    Accepted,
    NotRequired,
    Failed(String),
}

impl Session {
    pub(crate) async fn emit_turn_item_started(&self, turn_context: &TurnContext, item: &TurnItem) {
        self.send_event(
            turn_context,
            self.turn_item_started_event(turn_context, item.clone()),
        )
        .await;
    }

    pub(crate) fn turn_item_started_event(
        &self,
        turn_context: &TurnContext,
        item: TurnItem,
    ) -> EventMsg {
        EventMsg::ItemStarted(ItemStartedEvent {
            thread_id: self.thread_id,
            turn_id: turn_context.sub_id.clone(),
            item,
            started_at_ms: now_unix_timestamp_ms(),
        })
    }

    /// Start the ordered append independently of the command caller. The caller
    /// retains this exact receipt even if it is dropped before live delivery.
    pub(crate) fn prepare_unified_exec_command_start(
        self: &Arc<Self>,
        turn_context: &TurnContext,
        item: TurnItem,
    ) -> (EventMsg, Option<JoinHandle<std::io::Result<()>>>) {
        debug_assert!(matches!(&item, TurnItem::CommandExecution(_)));
        let event = self.turn_item_started_event(turn_context, item);
        let append = self.live_thread().should_persist_event(&event).then(|| {
                let session = Arc::clone(self);
                let item = RolloutItem::EventMsg(event.clone());
                self.terminal_tasks.spawn(async move {
                    session.persist_rollout_items_ordered(&[item]).await
                })
            });
        (event, append)
    }

    pub(crate) async fn dispatch_unified_exec_command_start(
        &self,
        turn_context: &TurnContext,
        event: EventMsg,
        on_canonical_delivery: impl FnOnce(),
    ) {
        let dispatch = self
            .send_event_before_post_dispatch(turn_context, event, false, None)
            .await;
        // Live-only sessions acquire their End obligation here, not before an
        // attempt to deliver the canonical start.
        on_canonical_delivery();
        self.finish_prepared_event_dispatch(turn_context, dispatch)
            .await;
    }

    pub(crate) async fn emit_turn_item_completed(
        &self,
        turn_context: &TurnContext,
        item: TurnItem,
    ) {
        self.emit_turn_item_completed_inner(turn_context, item, None).await;
    }

    /// Reports the canonical command append before attempting live delivery.
    /// The receipt is not a durability barrier or a live-channel acknowledgement.
    pub(crate) async fn emit_background_command_completed(
        &self,
        turn_context: &TurnContext,
        item: TurnItem,
        record_append: &(dyn Fn(BackgroundCommandAppendReceipt) + Sync),
    ) {
        debug_assert!(matches!(&item, TurnItem::CommandExecution(_)));
        self.emit_turn_item_completed_inner(turn_context, item, Some(record_append))
            .await;
    }

    pub(super) fn turn_item_completed_event(&self, turn_context: &TurnContext, item: TurnItem) -> EventMsg {
        record_turn_ttfm_metric(turn_context, &item);
        EventMsg::ItemCompleted(ItemCompletedEvent {
            thread_id: self.thread_id,
            turn_id: turn_context.sub_id.clone(),
            item,
            completed_at_ms: now_unix_timestamp_ms(),
        })
    }

    pub(super) async fn emit_turn_item_completed_inner(
        &self,
        turn_context: &TurnContext,
        item: TurnItem,
        record_append: Option<&(dyn Fn(BackgroundCommandAppendReceipt) + Sync)>,
    ) {
        let event = self.turn_item_completed_event(turn_context, item);
        let persist = if let Some(record_append) = record_append {
            let receipt = if self.live_thread().should_persist_event(&event) {
                match self
                    .persist_rollout_items_ordered(&[RolloutItem::EventMsg(event.clone())])
                    .await
                {
                    Ok(()) => BackgroundCommandAppendReceipt::Accepted,
                    Err(error) => {
                        error!(target: "codex_core::session", "failed to record item completion: {error:#}");
                        BackgroundCommandAppendReceipt::Failed(error.to_string())
                    }
                }
            } else {
                BackgroundCommandAppendReceipt::NotRequired
            };
            record_append(receipt);
            // Dispatch the same item without appending it again.
            false
        } else {
            true
        };
        let dispatch = self
            .send_event_before_post_dispatch(turn_context, event, persist, None)
            .await;
        self.finish_prepared_event_dispatch(turn_context, dispatch)
            .await;
    }

    pub(crate) async fn record_response_item_and_emit_turn_item(
        &self,
        turn_context: &TurnContext,
        response_item: ResponseItem,
    ) -> std::io::Result<()> {
        self.record_response_item_and_emit_turn_item_if_current(turn_context, response_item, None)
            .await
            .map(|_| ())
    }

    pub(crate) async fn record_response_item_and_emit_turn_item_if_current(
        &self,
        turn_context: &TurnContext,
        response_item: ResponseItem,
        reconciled_final_epoch: Option<u64>,
    ) -> std::io::Result<bool> {
        if !self.record_conversation_items_if_current(
            turn_context, std::slice::from_ref(&response_item), reconciled_final_epoch, None, None,
        ).await? {
            return Ok(false);
        }

        // Derive a turn item and emit lifecycle events if applicable.
        if let Some(item) = parse_turn_item(&response_item) {
            self.emit_turn_item_started(turn_context, &item).await;
            self.emit_turn_item_completed(turn_context, item).await;
        }
        Ok(true)
    }

}
