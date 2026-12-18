//! Reduce thread, tool and turn notifications, including synthetic tool completions.

use super::AnalyticsDropSite;
use super::AnalyticsReducer;
use super::CompletedTurnState;
use super::PendingToolItem;
use super::REDUCER_TARGET;
use super::ToolItemKey;
use super::tool_items::ToolItemEventInput;
use super::tool_items::tool_item_event;
use crate::dispatch::DispatchEvents;
use crate::events::ToolItemTerminalStatus;
use crate::facts::AnalyticsNotification;
use crate::facts::TurnStatus;
use crate::option_i64_to_u64;
use codex_app_server_protocol::ServerNotification;
use std::time::Duration;
use tokio::time::Instant;

// Core normally queues profile and usage before terminal publication.
// Give incomplete terminals a bounded catch-up window for reordered producers.
const TURN_ENRICHMENT_GRACE: Duration = Duration::from_millis(250);

impl AnalyticsReducer {
    pub(super) async fn ingest_notification(
        &mut self,
        notification: AnalyticsNotification,
        out: &mut DispatchEvents,
    ) {
        match notification {
            AnalyticsNotification::Protocol(notification) => match *notification {
                ServerNotification::ThreadClosed(notification) => {
                    if let Some(thread) = self.threads.get_mut(&notification.thread_id) {
                        thread.retire_when_unreferenced = true;
                        self.retirement_pending = true;
                        self.retirement_dirty = true;
                    }
                }
                ServerNotification::ThreadArchived(notification) => {
                    if let Some(thread) = self.threads.get_mut(&notification.thread_id) {
                        thread.retire_when_unreferenced = true;
                        self.retirement_pending = true;
                        self.retirement_dirty = true;
                    }
                }
                ServerNotification::ThreadUnarchived(notification) => {
                    if let Some(thread) = self.threads.get_mut(&notification.thread_id) {
                        thread.retire_when_unreferenced = false;
                    }
                }
                _ => {}
            },
            AnalyticsNotification::ToolStarted { item, thread_id, turn_id, started_at_ms } => {
                let Some(started_at_ms) = option_i64_to_u64(Some(started_at_ms))
                else {
                    return;
                };
                let item_id = item.id.clone();
                if self
                    .turns
                    .get(&turn_id)
                    .is_some_and(|turn| turn.emitted || turn.completed.is_some())
                {
                    return;
                }
                let key = ToolItemKey {
                    thread_id,
                    turn_id: turn_id.clone(),
                    item_id,
                };
                if !self.tool_items_in_progress.try_insert(key, PendingToolItem {
                    started_at_ms,
                    item,
                }) && let Some(turn) = self.turn_state(&turn_id, out).await
                {
                    turn.tool_counts_incomplete = true;
                }
            }
            AnalyticsNotification::ToolCompleted { item, thread_id, turn_id, completed_at_ms } => {
                let item_id = item.id.as_str();
                let key = ToolItemKey {
                    thread_id: thread_id.clone(),
                    turn_id: turn_id.clone(),
                    item_id: item_id.to_string(),
                };
                let pending_item = self.tool_items_in_progress.remove(&key);
                let review_summary = self.item_review_summaries.remove(&key);
                self.retirement_dirty |= pending_item.is_some() || review_summary.is_some();
                let Some(turn_state) = self.turns.get_mut(&turn_id) else {
                    tracing::warn!(
                        target: REDUCER_TARGET,
                        thread_id = %thread_id,
                        turn_id = %turn_id,
                        item_id,
                        "dropping turn tool count update: missing turn state"
                    );
                    return;
                };
                if turn_state.emitted {
                    return;
                }
                turn_state.tool_counts.record(&item);
                let Some(pending_item) = pending_item else {
                    tracing::warn!(
                        target: REDUCER_TARGET,
                        thread_id = %thread_id,
                        turn_id = %turn_id,
                        item_id,
                        "dropping tool item analytics event: missing item started notification"
                    );
                    return;
                };
                let Some(completed_at_ms) = option_i64_to_u64(Some(completed_at_ms))
                else {
                    return;
                };
                let approval_policy = self
                    .turns
                    .get(&turn_id)
                    .and_then(|turn| turn.resolved_config.as_ref())
                    .map(|config| &config.approval_policy);
                let (review_summary, pending_review) = self.review_at_tool_terminal(&key, review_summary);
                let review_history_complete = !pending_review && self.turns.get(&turn_id)
                    .is_some_and(|turn| !turn.review_history_incomplete);
                let Some((connection_state, thread_state, thread_metadata)) = self
                    .thread_context_or_warn(AnalyticsDropSite::tool_item_parts(&thread_id, &turn_id, item_id))
                else {
                    return;
                };
                if let Some(event) = tool_item_event(ToolItemEventInput {
                    thread_id: &thread_id,
                    turn_id: &turn_id,
                    item: &item,
                    started_at_ms: pending_item.started_at_ms,
                    completed_at_ms,
                    terminal_status_override: None,
                    review_history_complete,
                    approval_policy,
                    connection_state,
                    thread_state,
                    thread_metadata,
                    review_summary: review_summary.as_ref(),
                }) {
                    out.push(event);
                }
            }
            AnalyticsNotification::SubAgentActivityCompleted { turn_id } => {
                if let Some(turn) = self.turns.get_mut(&turn_id)
                    && !turn.emitted
                {
                    turn.tool_counts.subagent_tool_call += 1;
                    turn.tool_counts.total += 1;
                }
            }
            AnalyticsNotification::TurnStarted { thread_id, turn_id, started_at } => {
                let Some(turn_state) = self.turn_state(&turn_id, out).await else {
                    return;
                };
                turn_state.thread_id = Some(thread_id);
                turn_state.start_baseline_seen = true;
                if let Some(started_at) = option_i64_to_u64(started_at) {
                    turn_state.started_at = Some(started_at);
                }
            }
            AnalyticsNotification::TurnDiffUpdated { thread_id, turn_id, counts } => {
                let Some(turn_state) = self.turn_state(&turn_id, out).await else {
                    return;
                };
                turn_state.thread_id = Some(thread_id);
                turn_state.accepted_line_counts = Some(counts);
            }
            AnalyticsNotification::TurnCompleted {
                thread_id, turn_id, status, error, started_at, completed_at, duration_ms,
                timing, timing_completed_at_ms,
            } => {
                let abandoned_tool_status = match &status {
                    codex_app_server_protocol::TurnStatus::Interrupted => {
                        Some(ToolItemTerminalStatus::Interrupted)
                    }
                    codex_app_server_protocol::TurnStatus::Failed => {
                        Some(ToolItemTerminalStatus::Failed)
                    }
                    codex_app_server_protocol::TurnStatus::Completed
                    | codex_app_server_protocol::TurnStatus::InProgress => None,
                };
                let timing_completed_at_ms = option_i64_to_u64(timing_completed_at_ms);
                let completed_at = option_i64_to_u64(completed_at)
                    .or_else(|| timing_completed_at_ms.map(|ms| ms / 1000));
                // Prefer core's millisecond timing so items in the final
                // second keep a valid duration.
                let completed_at_ms = timing_completed_at_ms
                    .or_else(|| completed_at.and_then(|seconds| seconds.checked_mul(1000)));
                let Some(turn_state) = self.turn_state(&turn_id, out).await else {
                    return;
                };
                turn_state.thread_id = Some(thread_id);
                if turn_state.timing.is_none() {
                    turn_state.timing = timing.map(|timing| *timing);
                }
                if turn_state.started_at.is_none() {
                    turn_state.started_at = option_i64_to_u64(started_at);
                }
                let finalize_after = turn_state.completed.as_ref().map_or_else(
                    || Instant::now() + TURN_ENRICHMENT_GRACE,
                    |terminal| terminal.finalize_after,
                );
                turn_state.completed = Some(CompletedTurnState {
                    finalize_after,
                    abandoned_tools: abandoned_tool_status.zip(completed_at_ms),
                    status: analytics_turn_status(status),
                    turn_error: error,
                    completed_at,
                    duration_ms: option_i64_to_u64(duration_ms),
                });
                self.pending_completions.insert(turn_id);
            }
        }
    }

    pub(super) fn emit_abandoned_tool_items(
        &mut self,
        thread_id: &str,
        turn_id: &str,
        completed_at_ms: u64,
        terminal_status: ToolItemTerminalStatus,
        out: &mut DispatchEvents,
    ) {
        for (key, pending_item) in self.tool_items_in_progress.take_turn(turn_id) {
            if key.thread_id != thread_id {
                if let Some(turn) = self.turns.get_mut(turn_id) {
                    turn.tool_counts_incomplete = true;
                }
                continue;
            }
            let review_summary = self.item_review_summaries.remove(&key);
            let (review_summary, pending_review) = self.review_at_tool_terminal(&key, review_summary);
            let (approval_policy, review_history_complete) = {
                let Some(turn_state) = self.turns.get_mut(turn_id) else {
                    continue;
                };
                turn_state.tool_counts.record(&pending_item.item);
                let policy = turn_state
                    .resolved_config
                    .as_ref()
                    .map(|config| config.approval_policy);
                (policy, !pending_review && !turn_state.review_history_incomplete)
            };
            let Some((connection_state, thread_state, thread_metadata)) = self
                .thread_context_or_warn(AnalyticsDropSite::tool_item_parts(
                    thread_id,
                    turn_id,
                    &key.item_id,
                ))
            else {
                continue;
            };
            if let Some(event) = tool_item_event(ToolItemEventInput {
                thread_id,
                turn_id,
                item: &pending_item.item,
                started_at_ms: pending_item.started_at_ms,
                completed_at_ms,
                terminal_status_override: Some(terminal_status),
                review_history_complete,
                approval_policy: approval_policy.as_ref(),
                connection_state,
                thread_state,
                thread_metadata,
                review_summary: review_summary.as_ref(),
            }) {
                out.push(event);
            }
        }
    }
}

fn analytics_turn_status(status: codex_app_server_protocol::TurnStatus) -> Option<TurnStatus> {
    match status {
        codex_app_server_protocol::TurnStatus::Completed => Some(TurnStatus::Completed),
        codex_app_server_protocol::TurnStatus::Failed => Some(TurnStatus::Failed),
        codex_app_server_protocol::TurnStatus::Interrupted => Some(TurnStatus::Interrupted),
        codex_app_server_protocol::TurnStatus::InProgress => None,
    }
}
