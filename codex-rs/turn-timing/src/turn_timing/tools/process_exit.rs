//! Owns recording a tool process exit whenever it arrives relative to the tool row.

use codex_protocol::protocol::ToolLifecycleBoundary;
use codex_protocol::protocol::TurnTimingToolCall;

use crate::tool_dispatch_trace::ToolDispatchTimingSnapshot;
use crate::turn_timing::ArchiveEvent;
use crate::turn_timing::ArchiveProducer;
use crate::turn_timing::TurnTimingState;
use crate::turn_timing::tools::MAX_TOOL_CALL_TIMINGS;
use crate::turn_timing::tools::dispatch::lifecycle_boundary_at;

pub(super) fn record_tool_process_exit(
    tool_call: &mut TurnTimingToolCall,
    timing: &ToolDispatchTimingSnapshot,
) {
    tool_call.duration_ns.exec_spawn_to_exit = timing.duration_ns.exec_spawn_to_exit
        .or(tool_call.duration_ns.exec_spawn_to_exit);
    let process_exit_event = timing
        .lifecycle_events
        .iter()
        .find(|event| event.boundary == ToolLifecycleBoundary::ProcessExit);
    tool_call.process_exited_at_ms = process_exit_event.map(|event| event.at_ms).or_else(|| {
        tool_call
            .process_spawned_at_ms
            .zip(timing.exec_spawn_to_exit_ms)
            .map(|(spawned_at_ms, spawn_to_exit_ms)| spawned_at_ms.saturating_add(spawn_to_exit_ms))
    });
    if let Some(event) = process_exit_event
        && !tool_call
            .lifecycle_events
            .iter()
            .any(|existing| existing.boundary == ToolLifecycleBoundary::ProcessExit)
    {
        tool_call.lifecycle_events.push(event.clone());
        tool_call.lifecycle_events.sort_by_key(|event| event.at_ms);
    }
}

impl TurnTimingState {
    /// Persists a background process exit into the turn record even when the
    /// outer exec tool already returned a live session to the model.
    pub fn record_background_tool_process_exit(
        &self,
        call_id: &str,
        timing: ToolDispatchTimingSnapshot,
    ) {
        if timing.exec_spawn_to_exit_ms.is_none()
            && lifecycle_boundary_at(&timing.lifecycle_events, ToolLifecycleBoundary::ProcessExit)
                .is_none()
        {
            return;
        }
        let mut archive = ArchiveProducer::default();
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if state.completed_snapshot.is_some() {
            let already_recorded = state.tool_calls.iter().any(|tool_call| {
                tool_call.call_id == call_id
                    && tool_call.execution_id == timing.execution_id
                    && (tool_call.process_exited_at_ms.is_some()
                        || tool_call.duration_ns.exec_spawn_to_exit.is_some())
            });
            drop(state);
            if !already_recorded && self.runtime_async_observations_enabled() {
                let boundary = timing.lifecycle_events.iter().find(|event| {
                    event.boundary == ToolLifecycleBoundary::ProcessExit
                });
                self.observe_runtime_queued("late_tool_process_exit", call_id, serde_json::json!({
                    "call_id": call_id,
                    "execution_id": timing.execution_id,
                    "boundary": boundary,
                    "spawn_to_exit_ms": timing.exec_spawn_to_exit_ms,
                    "spawn_to_exit_ns": timing.duration_ns.exec_spawn_to_exit,
                }));
            }
            return;
        }
        if let Some(tool_call) = state.tool_calls.iter_mut().find(|tool_call| {
            tool_call.call_id == call_id && tool_call.execution_id == timing.execution_id
        }) {
            record_tool_process_exit(tool_call, &timing);
            return;
        }
        let force = state.background_tool_process_exits.len() >= MAX_TOOL_CALL_TIMINGS;
        state.archive_record(&mut archive, force, || ArchiveEvent::ProcessExit {
            execution_id: timing.execution_id.clone(),
            event: timing.lifecycle_events.iter().find(|event| event.boundary == ToolLifecycleBoundary::ProcessExit).cloned(),
            spawn_to_exit_ms: timing.exec_spawn_to_exit_ms,
            spawn_to_exit_ns: timing.duration_ns.exec_spawn_to_exit,
        });
        if state.background_tool_process_exits.len() < MAX_TOOL_CALL_TIMINGS {
            state
                .background_tool_process_exits
                .insert((call_id.to_string(), timing.execution_id.clone()), timing);
        }
    }

    /// The exit watcher must not wait on diagnostic storage before publishing.
    pub async fn record_background_tool_process_exit_async(
        &self,
        call_id: &str,
        timing: ToolDispatchTimingSnapshot,
    ) {
        self.record_background_tool_process_exit(call_id, timing);
    }
}
