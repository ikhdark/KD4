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

    async fn emit_turn_item_completed_inner(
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

    pub(crate) async fn record_user_prompt_and_emit_turn_item(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        input: &[UserInput],
        mut response_item: ResponseItem,
        identity: UserInputIdentity,
        steering: bool,
    ) -> std::io::Result<()> {
        turn_context.turn_timing_state.record_user_input();
        let mut user_message_item = UserMessageItem::new(input);
        let suffix = identity
            .accepted_receipt()
            .map_or(user_message_item.id.as_str(), |receipt| {
                receipt.item_id_suffix.as_str()
            });
        let response_item_id = ResponseItemId::with_suffix(
            crate::event_mapping::USER_INPUT_ITEM_ID_BASE,
            suffix,
        );
        user_message_item.id = response_item_id.to_string();
        user_message_item.client_id = identity.client_id().map(str::to_owned);
        response_item.set_id(Some(response_item_id));
        // Persist the user message to history, but emit the turn item from `UserInput` so
        // UI-only `text_elements` are preserved. `ResponseItem::Message` does not carry
        // those spans, and `record_response_item_and_emit_turn_item` would drop them.
        // Recovered steering can arrive in the next turn's startup batch.
        // Its durable input receipt retains the original admission kind.
        let anchor_steering = steering || identity.is_receipted_steering();
        self.record_conversation_items_committed(
            turn_context, std::slice::from_ref(&response_item), false, (None, None), anchor_steering, None,
        ).await?;
        if let Some(receipt) = identity.accepted_receipt() {
            receipt.recorded.store(true, std::sync::atomic::Ordering::Release);
        }
        let turn_item = TurnItem::UserMessage(user_message_item);
        self.emit_turn_item_started(turn_context, &turn_item).await;
        let UserInputIdentity::Receipted(receipt) = identity else {
            self.emit_turn_item_completed(turn_context, turn_item).await;
            return Ok(());
        };
        // Preserve the only durable copy of UI spans until the completion
        // append, not merely the subsequent durability barrier, succeeded.
        let appended = std::sync::OnceLock::new();
        self.emit_turn_item_completed_inner(turn_context, turn_item, Some(&|result| {
            let _ = appended.set(result);
        })).await;
        if !matches!(appended.get(), Some(BackgroundCommandAppendReceipt::Accepted)) {
            tracing::warn!(target: "codex_core::session", "user item projection deferred to durable history reconciliation");
            // A canonical ID prevents cold recovery from sampling this prompt.
            if let Err(error) = self.live_thread().flush_durable().await {
                tracing::error!(target: "codex_core::session", %error, "could not confirm recorded input durability");
            }
            return Ok(());
        }
        if let Err(error) = self.complete_accepted_input_receipt(&receipt).await
        {
            // Canonical append has committed. Never return this prompt to
            // runnable recovery merely because receipt settlement failed.
            tracing::warn!(target: "codex_core::session", %error, "recorded input receipt settlement remains pending");
            let session = Arc::clone(self);
            let custody = self.retain_tool_dispatch_commit();
            tokio::spawn(async move {
                let _custody = custody;
                for delay in [100, 500, 1000] {
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                    if session.complete_accepted_input_receipt(&receipt).await.is_ok() { return; }
                }
                // Cold recovery recognizes the deterministic recorded ID.
                tracing::error!(target: "codex_core::session", "input receipt settlement deferred to durable history reconciliation");
            });
        }
        // Keep the accepted input ordered in the rollout, then let the sampling or terminal
        // barrier materialize the complete prefix once. Materializing here would force an extra
        // disk transaction immediately before every initial model request.
        Ok(())
    }
}
