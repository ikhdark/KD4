//! Project dispatch lifecycle observations at relay or nested-result completion.

use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_protocol::protocol::SamplingGenerationId;
use codex_protocol::protocol::ToolExecutionId;
use codex_protocol::protocol::ToolLifecycleTimerWait;
use codex_protocol::protocol::TurnTimingToolDurationsNs;
use codex_protocol::protocol::TurnTimingToolLifecycleEvent;
use tokio::time::Instant;

use super::{ToolDispatchTiming, ToolLifecycleTrace};

#[derive(Debug, Clone, Default)]
pub struct ToolDispatchTimingSnapshot {
    pub execution_id: ToolExecutionId,
    pub sampling_generation_id: SamplingGenerationId,
    pub lifecycle_events: Vec<TurnTimingToolLifecycleEvent>,
    /// Handler edges omitted between the retained prefix and latest invocation.
    pub handler_lifecycle_events_omitted_count: u32,
    /// Actual relay-delivery offset in the turn's monotonic nanosecond domain.
    pub relay_delivered_at_ns: Option<u64>,
    pub timer_waits: Vec<ToolLifecycleTimerWait>,
    pub timer_waits_omitted_count: u32,
    pub duration_ns: TurnTimingToolDurationsNs,
    pub retry_count: u32,
    pub reentry_count: u32,
    pub outcome: Option<&'static str>,
    pub first_poll_at_ms: Option<u64>,
    pub item_to_first_poll_ms: Option<u64>,
    pub parallel_gate_wait_ms: Option<u64>,
    pub authorization_state_coordination_ms: Option<u64>,
    pub first_poll_to_handler_entry_ms: Option<u64>,
    pub handler_duration_ms: Option<u64>,
    pub workspace_evidence_before_ms: Option<u64>,
    pub workspace_evidence_before_cache_hit: Option<bool>,
    pub workspace_evidence_before_timed_out_git_dependencies: Vec<String>,
    pub workspace_evidence_after_ms: Option<u64>,
    pub pre_tool_hook_ms: Option<u64>,
    pub post_tool_hook_ms: Option<u64>,
    pub output_projection_ms: Option<u64>,
    pub history_persistence_ms: Option<u64>,
    pub output_collected_at_ms: Option<u64>,
    pub first_poll_to_output_collected_ms: Option<u64>,
    pub exec_request_to_spawn_ms: Option<u64>,
    pub exec_spawn_to_exit_ms: Option<u64>,
    pub exec_exit_to_delivery_ms: Option<u64>,
    pub exec_spawn_to_delivery_ms: Option<u64>,
    pub exec_process_alive_at_delivery: bool,
    pub exec_cleanup_state_observed: bool,
    pub exec_background_process_expected: bool,
    pub exec_running_process_after_cleanup: bool,
    pub post_handler_ms: Option<u64>,
    pub total_duration_ms: Option<u64>,
    pub parallel_gate_admitted: bool,
    pub eager: bool,
}

impl ToolLifecycleTrace {
    fn snapshot_events(&self) -> Vec<TurnTimingToolLifecycleEvent> {
        let Some(tail) = &self.handler_tail else {
            return self.events.clone();
        };
        let mut events = Vec::with_capacity(self.events.len() + 2);
        let (entry_index, entry) = &tail.entry;
        events.extend_from_slice(&self.events[..*entry_index]);
        events.push(entry.clone());
        let mut from = *entry_index;
        if let Some((exit_index, exit)) = &tail.exit {
            events.extend_from_slice(&self.events[from..*exit_index]);
            events.push(exit.clone());
            from = *exit_index;
        }
        events.extend_from_slice(&self.events[from..]);
        events
    }
}

impl ToolDispatchTiming {
    pub fn snapshot(&self, completed_at: Instant) -> ToolDispatchTimingSnapshot {
        self.snapshot_with_delivery_fallback(completed_at, None)
    }

    /// Nested results do not have their own model relay. Their existing local
    /// delivery metrics describe handoff to the parent tool at completion.
    pub fn snapshot_for_nested_result(&self, completed_at: Instant) -> ToolDispatchTimingSnapshot {
        self.snapshot_with_delivery_fallback(completed_at, Some(completed_at))
    }

    fn snapshot_with_delivery_fallback(
        &self,
        completed_at: Instant,
        delivery_fallback: Option<Instant>,
    ) -> ToolDispatchTimingSnapshot {
        let first_poll_at = self.first_poll_at.get().copied();
        let parallel_gate_admitted_at = self.parallel_gate_admitted_at.get().copied();
        // Process markers and their duration endpoints must describe the same
        // observation even when a background watcher races the relay snapshot.
        let (
            lifecycle_events,
            handler_lifecycle_events_omitted_count,
            relay_delivered_at_ns,
            outcome,
            handler,
            phases,
            exec_process_spawned_at,
            exec_process_exited_at,
            relay_delivered_at,
        ) = {
            let lifecycle = self.lifecycle();
            (
                lifecycle.snapshot_events(),
                lifecycle.handler_lifecycle_events_omitted_count,
                lifecycle.relay_delivered_at_ns,
                lifecycle.outcome,
                lifecycle.handler,
                lifecycle.phases,
                lifecycle.exec_process_spawned_at,
                lifecycle.exec_process_exited_at,
                lifecycle.relay_delivered_at,
            )
        };
        let (timer_waits, timer_waits_omitted_count) = {
            let history = self
                .timer_waits
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (history.waits.clone(), history.omitted_count)
        };
        let output_collected = self.output_collected_at.get().copied();
        let item_to_first_poll =
            first_poll_at.map(|at| at.saturating_duration_since(self.item_accepted_at));
        let parallel_gate_wait = first_poll_at
            .zip(parallel_gate_admitted_at)
            .map(|(polled, admitted)| admitted.saturating_duration_since(polled));
        let authorization_state_coordination = phases.authorization_state_coordination.duration;
        let first_poll_to_handler_entry = first_poll_at
            .zip(handler.first_entry)
            .map(|(polled, entered)| entered.saturating_duration_since(polled));
        let handler_duration = handler
            .final_exit
            .filter(|_| handler.active_entry.is_none())
            .map(|_| handler.completed_duration);
        let workspace_evidence_before = phases.workspace_evidence_before.duration;
        let workspace_evidence_after = phases.workspace_evidence_after.duration;
        let pre_tool_hook = phases.pre_tool_hook.duration;
        let post_tool_hook = phases.post_tool_hook.duration;
        let output_projection = phases.output_projection.duration;
        let history_persistence = phases.history_persistence.duration;
        let first_poll_to_output_collected = first_poll_at
            .zip(output_collected.map(|(at, _)| at))
            .map(|(polled, collected)| collected.saturating_duration_since(polled));
        let exec_request_to_spawn = exec_process_spawned_at
            .map(|spawned| spawned.saturating_duration_since(self.item_accepted_at));
        let exec_spawn_to_exit = exec_process_spawned_at
            .zip(exec_process_exited_at)
            .and_then(|(spawned, exited)| exited.checked_duration_since(spawned));
        let delivery_cutoff = relay_delivered_at.or(delivery_fallback);
        let exec_exit_to_delivery = delivery_cutoff.zip(exec_process_exited_at)
            .and_then(|(delivered, exited)| delivered.checked_duration_since(exited));
        let exec_spawn_to_delivery = delivery_cutoff.zip(exec_process_spawned_at)
            .and_then(|(delivered, spawned)| delivered.checked_duration_since(spawned));
        let post_handler = handler
            .final_exit
            .filter(|_| handler.active_entry.is_none())
            .map(|exited| completed_at.saturating_duration_since(exited));
        let total_duration = first_poll_at.map(|at| completed_at.saturating_duration_since(at));

        ToolDispatchTimingSnapshot {
            execution_id: self.execution_id.clone(),
            sampling_generation_id: self.sampling_generation_id.clone(),
            lifecycle_events,
            handler_lifecycle_events_omitted_count,
            relay_delivered_at_ns,
            timer_waits,
            timer_waits_omitted_count,
            duration_ns: TurnTimingToolDurationsNs {
                item_to_first_poll: item_to_first_poll.and_then(duration_ns),
                parallel_gate_wait: parallel_gate_wait.and_then(duration_ns),
                authorization_state_coordination: authorization_state_coordination
                    .and_then(duration_ns),
                first_poll_to_handler_entry: first_poll_to_handler_entry.and_then(duration_ns),
                handler_duration: handler_duration.and_then(duration_ns),
                workspace_evidence_before: workspace_evidence_before.and_then(duration_ns),
                workspace_evidence_after: workspace_evidence_after.and_then(duration_ns),
                pre_tool_hook: pre_tool_hook.and_then(duration_ns),
                post_tool_hook: post_tool_hook.and_then(duration_ns),
                output_projection: output_projection.and_then(duration_ns),
                history_persistence: history_persistence.and_then(duration_ns),
                first_poll_to_output_collected: first_poll_to_output_collected.and_then(duration_ns),
                exec_request_to_spawn: exec_request_to_spawn.and_then(duration_ns),
                exec_spawn_to_exit: exec_spawn_to_exit.and_then(duration_ns),
                exec_exit_to_delivery: exec_exit_to_delivery.and_then(duration_ns),
                exec_spawn_to_delivery: exec_spawn_to_delivery.and_then(duration_ns),
                post_handler: post_handler.and_then(duration_ns),
                total_duration: total_duration.and_then(duration_ns),
            },
            retry_count: self.retry_count.load(Ordering::Acquire),
            reentry_count: self.reentry_count.load(Ordering::Acquire),
            outcome,
            first_poll_at_ms: self.first_poll_at_ms.get().copied(),
            item_to_first_poll_ms: item_to_first_poll.and_then(duration_ms),
            parallel_gate_wait_ms: parallel_gate_wait.and_then(duration_ms),
            authorization_state_coordination_ms: authorization_state_coordination
                .and_then(duration_ms),
            first_poll_to_handler_entry_ms: first_poll_to_handler_entry.and_then(duration_ms),
            handler_duration_ms: handler_duration.and_then(duration_ms),
            workspace_evidence_before_ms: workspace_evidence_before.and_then(duration_ms),
            workspace_evidence_before_cache_hit: self
                .workspace_evidence_before_cache_hit
                .get()
                .copied(),
            workspace_evidence_before_timed_out_git_dependencies: self
                .workspace_evidence_before_timed_out_git_dependencies
                .get()
                .cloned()
                .unwrap_or_default(),
            workspace_evidence_after_ms: workspace_evidence_after.and_then(duration_ms),
            pre_tool_hook_ms: pre_tool_hook.and_then(duration_ms),
            post_tool_hook_ms: post_tool_hook.and_then(duration_ms),
            output_projection_ms: output_projection.and_then(duration_ms),
            history_persistence_ms: history_persistence.and_then(duration_ms),
            output_collected_at_ms: output_collected.map(|(_, at_ms)| at_ms),
            first_poll_to_output_collected_ms: first_poll_to_output_collected.and_then(duration_ms),
            exec_request_to_spawn_ms: exec_request_to_spawn.and_then(duration_ms),
            exec_spawn_to_exit_ms: exec_spawn_to_exit.and_then(duration_ms),
            exec_exit_to_delivery_ms: exec_exit_to_delivery.and_then(duration_ms),
            exec_spawn_to_delivery_ms: exec_spawn_to_delivery.and_then(duration_ms),
            exec_process_alive_at_delivery: exec_spawn_to_delivery.is_some()
                && exec_exit_to_delivery.is_none(),
            exec_cleanup_state_observed: self.exec_cleanup_state_recorded.load(Ordering::Acquire),
            exec_background_process_expected: self
                .exec_cleanup_state_recorded
                .load(Ordering::Acquire)
                && self
                    .exec_background_process_expected
                    .load(Ordering::Acquire),
            exec_running_process_after_cleanup: self
                .exec_cleanup_state_recorded
                .load(Ordering::Acquire)
                && self
                    .exec_running_process_after_cleanup
                    .load(Ordering::Acquire),
            post_handler_ms: post_handler.and_then(duration_ms),
            total_duration_ms: total_duration.and_then(duration_ms),
            parallel_gate_admitted: parallel_gate_admitted_at.is_some(),
            eager: self.eager,
        }
    }
}

fn duration_ms(duration: Duration) -> Option<u64> {
    u64::try_from(duration.as_millis()).ok()
}

fn duration_ns(duration: Duration) -> Option<u64> {
    u64::try_from(duration.as_nanos()).ok()
}
