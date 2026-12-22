use super::*;
use codex_protocol::protocol::RawResponseItemEvent;

impl Session {
    pub(crate) async fn send_event_raw(&self, event: Event) {
        self.send_event_raw_with_persistence(event, /*persist*/ true)
            .await;
    }

    /// Confirms live queue acceptance, not rollout durability or client delivery.
    pub(crate) async fn send_event_raw_confirmed(&self, event: Event) -> bool {
        let mut receipt = None;
        self.send_event_raw_with_receipt(event, /*persist*/ true, Some(&mut receipt), None).await;
        receipt.is_some()
    }

    /// Delivers an event without creating a local rollout for a thread that has not materialized.
    pub(crate) async fn send_event_raw_without_materializing_rollout(&self, event: Event) {
        let persist = match self.current_rollout_path().await {
            Ok(path) => codex_rollout::existing_rollout_path(&path).await.is_some(),
            Err(err) => {
                warn!(target: "codex_core::session", "failed to check whether thread persistence is materialized: {err}");
                true
            }
        };
        self.send_event_raw_with_persistence(event, persist).await;
    }

    pub(super) async fn send_event_raw_with_persistence(&self, event: Event, persist: bool) {
        self.send_event_raw_with_receipt(event, persist, None, None).await;
    }

    pub(super) async fn send_event_raw_with_receipt(
        &self,
        event: Event,
        persist: bool,
        publication_receipt: Option<&mut Option<EventMsg>>,
        turn: Option<&TurnContext>,
    ) {
        // Rollout evidence is admitted before publication and independent of
        // model context.
        if persist && event.msg.is_rollout_diagnostic() {
            // Startup and resume can use a default context solely for dispatch.
            // Its submission ID must not create a fictitious turn in a reader.
            let turn_id = match turn {
                Some(turn) if turn.turn_timing_state.started_at_unix_secs().await.is_some() => {
                    Some(turn.sub_id.as_str())
                }
                _ => None,
            };
            if let Err(error) = self.append_dispatch_diagnostic(&event.id, &event.msg, None, turn_id).await {
                error!(target: "codex_core::session", "failed to queue rollout diagnostic: {error:#}");
            }
        } else if persist
            && self.live_thread().should_persist_event(&event.msg)
        {
            let rollout_items = vec![RolloutItem::EventMsg(event.msg.clone())];
            if matches!(&event.msg, EventMsg::TurnStarted(_)) {
                // TurnStarted is an ordered lifecycle boundary, not a durability boundary. Keep
                // live delivery immediate and let terminal finalization flush the complete turn
                // prefix once, before the matching terminal event is dispatched.
                if let Err(error) = self.persist_rollout_items_ordered(&rollout_items).await {
                    error!(target: "codex_core::session", "failed to queue turn-start rollout item: {error:#}");
                }
            } else if let (Some(turn), EventMsg::TokenCount(count)) = (turn, &event.msg)
                && let Some(receipt) = &count.sampling_attempt
            {
                match self.persist_rollout_items_ordered(&rollout_items).await {
                    Ok(()) => turn.turn_timing_state.note_sampling_receipt_published(receipt),
                    Err(error) => error!(target: "codex_core::session", "failed to queue sampling receipt: {error:#}"),
                }
            } else {
                self.persist_rollout_items(&rollout_items).await;
            }
        }
        self.deliver_event_raw_with_receipt(event, publication_receipt)
            .await;
    }

    pub(super) fn mcp_diagnostics(&self)
        -> impl Fn(Event, Option<String>, std::time::SystemTime) -> codex_mcp::McpDiagnosticFuture + Send + Sync + 'static
    {
        let live_thread = self.live_thread().clone();
        let thread_id = self.thread_id;
        move |event, parent_mcp_startup_attempt_id, observed_at| {
            let live_thread = live_thread.clone();
            Box::pin(async move {
                // The MCP owner projects only redacted diagnostic fields before
                // invoking this callback. Its live event has independent custody.
                let mut origin = codex_protocol::protocol::DiagnosticOrigin::new(
                    thread_id, observed_at.into(),
                );
                origin.event_id = (!event.id.is_empty()).then_some(event.id);
                origin.parent_mcp_startup_attempt_id = parent_mcp_startup_attempt_id;
                if let Err(error) = live_thread.append_diagnostic_event_ordered(&event.msg, origin).await {
                    error!(target: "codex_core::session", "failed to queue MCP diagnostic: {error:#}");
                }
            })
        }
    }

    pub(super) async fn append_dispatch_diagnostic(
        &self,
        event_id: &str,
        msg: &EventMsg,
        physical_attempt_id: Option<&str>,
        turn_id: Option<&str>,
    ) -> std::io::Result<()> {
        let live_thread = self.live_thread();
        let mut origin = codex_protocol::protocol::DiagnosticOrigin::new(
            self.thread_id,
            chrono::Utc::now(),
        );
        origin.event_id = (!event_id.is_empty()).then(|| event_id.to_owned());
        origin.turn_id = turn_id.filter(|id| !id.is_empty()).map(str::to_owned);
        origin.physical_attempt_id = physical_attempt_id.map(str::to_owned);
        let redacted = codex_mcp::redacted_mcp_diagnostic(msg);
        live_thread
            .append_diagnostic_event_ordered(redacted.as_ref().unwrap_or(msg), origin)
            .await
            .map_err(std::io::Error::other)
    }

    pub(super) async fn deliver_event_raw(&self, event: Event) {
        self.deliver_event_raw_with_receipt(event, None).await;
    }

    pub(super) fn update_agent_status(&self, event_id: &str, msg: &EventMsg, status: AgentStatus) {
        let mut owner = self
            .agent_status_turn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(*self.agent_status.borrow(), AgentStatus::Shutdown) {
            return;
        }
        let turn_id = match msg {
            EventMsg::TurnStarted(event) => {
                *owner = Some(event.turn_id.clone());
                event.turn_id.as_str()
            }
            EventMsg::TurnComplete(event) => event.turn_id.as_str(),
            EventMsg::TurnAborted(event) => event.turn_id.as_deref().unwrap_or(event_id),
            EventMsg::ShutdownComplete => {
                self.agent_status.send_replace(status);
                return;
            }
            _ => event_id,
        };
        if owner.as_deref().is_none_or(|owner| owner == turn_id) {
            self.agent_status.send_replace(status);
        }
    }

    pub(super) async fn deliver_event_raw_with_receipt(
        &self,
        event: Event,
        publication_receipt: Option<&mut Option<EventMsg>>,
    ) {
        if matches!(&event.msg, EventMsg::ItemCompleted(ItemCompletedEvent { item: TurnItem::UserMessage(_), .. })
            | EventMsg::TurnStarted(_)
            | EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_))
        {
            self.fallback_activity_at.fetch_max(
                chrono::Utc::now().timestamp(), std::sync::atomic::Ordering::Relaxed,
            );
        }
        // Record the last known agent status.
        if let Some(status) = agent_status_from_event(&event.msg) {
            self.update_agent_status(&event.id, &event.msg, status);
        }
        let published_msg = publication_receipt.as_ref().map(|_| event.msg.clone());
        let publishes_visible_content = match &event.msg {
            EventMsg::AgentMessageContentDelta(delta) => !delta.delta.is_empty(),
            EventMsg::ReasoningContentDelta(delta) => !delta.delta.is_empty(),
            EventMsg::ReasoningRawContentDelta(delta) => !delta.delta.is_empty(),
            EventMsg::ItemStarted(ItemStartedEvent { item: TurnItem::AgentMessage(message), .. })
            | EventMsg::ItemCompleted(ItemCompletedEvent { item: TurnItem::AgentMessage(message), .. }) => {
                message.content.iter().any(|part| match part {
                    codex_protocol::items::AgentMessageContent::Text { text } => !text.is_empty(),
                })
            }
            _ => false,
        };
        let publication_turn_id = publishes_visible_content.then(|| event.id.clone());
        if let Some(metrics) = codex_otel::global() {
            let _ = metrics.histogram(
                "codex.event_channel.occupancy",
                self.tx_event.len() as i64,
                &[],
            );
        }
        // Keep the timer alive until after the publication receipt is stored:
        // telemetry must not run between channel acceptance and receipt ownership.
        let _send_wait_timer =
            codex_otel::start_global_timer("codex.event_channel.send_wait.duration_ms", &[]);
        let result = codex_mcp::event_queue::send_event(&self.tx_event, event).await;
        match result {
            Ok(()) => {
                // No await separates channel acceptance from recording the receipt in the
                // existing finalizer owner. A later post-dispatch panic must not publish again.
                if let (Some(receipt), Some(msg)) = (publication_receipt, published_msg) {
                    *receipt = Some(msg);
                }
                if let Some(turn_id) = publication_turn_id {
                    tracing::info!(target: "codex_core::session", {
                        event.name = "codex.model_output_published", %turn_id,
                        endpoint = "post_filter_session_channel_acceptance", client_visible = false,
                        clock_id = codex_protocol::timing::process_clock_domain_id(),
                        server_publication_ns = u64::try_from(codex_protocol::timing::process_monotonic_ns()).ok(),
                        at_unix_ms = chrono::Utc::now().timestamp_millis(), clock = "unix_wall_ms",
                    }, "visible-content publication is separate from provider arrival and client rendering");
                }
            }
            Err(e) => debug!(target: "codex_core::session", "dropping event because channel is closed: {e}"),
        }
    }

    /// Offers a live-only event without waiting for a consumer or persisting it.
    pub(crate) fn try_send_live_event(&self, event: Event) {
        if let Some(status) = agent_status_from_event(&event.msg) {
            self.update_agent_status(&event.id, &event.msg, status);
        }
        // Live-only output is best-effort: a saturated or oversized offer drops this
        // event; it must not close the stream that required events still use.
        if !codex_mcp::event_queue::event_fits_budget(&event) {
            debug!(target: "codex_core::session", "dropping live event that exceeds the event budget");
            return;
        }
        if let Err(err) = self.tx_event.try_send(event) {
            debug!(target: "codex_core::session", "dropping live event because channel is unavailable: {err}");
        }
    }

    /// Records that a consumer asked for `RawResponseItem` events on this thread.
    ///
    /// The flag is monotonic: once any subscriber opts in, the producer keeps emitting raw
    /// events for the rest of the thread's life, matching the app-server's per-thread
    /// `experimental_raw_events` contract.
    pub(crate) fn request_raw_response_items(&self) {
        self.raw_response_items_requested
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn raw_response_items_requested(&self) -> bool {
        self.raw_response_items_requested
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn request_raw_user_turn_boundaries(&self) {
        self.raw_user_turn_boundaries_requested
            .store(true, std::sync::atomic::Ordering::Release);
    }

    #[tracing::instrument(target = "codex_core::session", level = "trace", skip_all, fields(item_count = items.len()))]
    pub(super) async fn send_raw_response_items(&self, turn_context: &TurnContext, items: &[ResponseItem]) {
        // Raw events clone every recorded item, including full tool outputs, and occupy a
        // bounded event-channel slot. Skip construction entirely when no consumer opted in.
        let all_items = self.raw_response_items_requested();
        if !all_items
            && !self
                .raw_user_turn_boundaries_requested
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        for item in items {
            if !all_items && !codex_context_fragments::is_user_turn_boundary(item) {
                continue;
            }
            let msg = EventMsg::RawResponseItem(RawResponseItemEvent { item: item.clone() });
            self.send_event_raw_with_persistence(
                Event {
                    id: turn_context.sub_id.clone(),
                    msg,
                },
                /*persist*/ false,
            )
            .await;
        }
    }
}
