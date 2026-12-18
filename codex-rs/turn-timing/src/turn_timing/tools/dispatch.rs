use codex_protocol::protocol::NextSampleBlockReason;
use codex_protocol::protocol::ToolLifecycleBoundary;
use codex_protocol::protocol::TurnTimingToolCall;
use codex_protocol::protocol::TurnTimingToolCallIdentity;
use codex_protocol::protocol::TurnTimingToolCallSource;

use crate::tool_dispatch_trace::ToolDispatchTimingSnapshot;
use crate::turn_timing::{ArchiveEvent, ArchiveProducer, TurnTimingState, blocking, u128_to_u64_ms};

use super::{
    MAX_TOOL_CALL_TIMINGS, ToolActionClass, ToolCallTimingLineage, tool_action_class,
    tool_counts_as_useful_first_action,
};

fn record_tool_process_exit(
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

fn lifecycle_boundary_at(
    events: &[codex_protocol::protocol::TurnTimingToolLifecycleEvent],
    boundary: ToolLifecycleBoundary,
) -> Option<u64> {
    events
        .iter()
        .find(|event| event.boundary == boundary)
        .map(|event| event.at_ms)
}

impl TurnTimingState {
    pub fn record_tool_gate_admitted(&self, tool_name: &str) {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if let Some(elapsed_ns) = state.elapsed_since_start(sample.time.monotonic_ns) {
            state
                .milestones
                .first_tool_gate_admitted_ns
                .get_or_insert(elapsed_ns);
            if tool_counts_as_useful_first_action(tool_name) {
                state
                    .milestones
                    .first_useful_tool_gate_admitted_ns
                    .get_or_insert(elapsed_ns);
            }
        }
    }

    /// Records a direct tool call emitted by the model. Nested code-mode calls
    /// remain in the legacy aggregate but do not inflate this source-side
    /// serialization diagnostic.
    pub fn record_model_emitted_tool_call(&self) {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if let Some(generation_index) = state.current_generation_index
            && let Some(request) = state.model_requests.iter_mut().find(|request| {
                request.generation_index == generation_index
                    && request.generation_owner
            })
        {
            request.model_emitted_tool_call_count =
                request.model_emitted_tool_call_count.saturating_add(1);
        }
    }

    /// Records executor gate admission and the exact peak number of direct
    /// model-issued calls held concurrently for the owning generation.
    pub fn record_model_tool_gate_admitted(&self) {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if let Some(generation_index) = state.current_generation_index
            && let Some(request) = state.model_requests.iter_mut().find(|request| {
                request.generation_index == generation_index
                    && request.generation_owner
            })
        {
            request.executor_admitted_tool_call_count =
                request.executor_admitted_tool_call_count.saturating_add(1);
            request.executor_active_tool_call_count =
                request.executor_active_tool_call_count.saturating_add(1);
            request.executor_max_concurrent_tool_calls = request
                .executor_max_concurrent_tool_calls
                .max(request.executor_active_tool_call_count);
        }
    }

    pub fn record_model_tool_gate_released(&self) {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if let Some(generation_index) = state.current_generation_index
            && let Some(request) = state.model_requests.iter_mut().find(|request| {
                request.generation_index == generation_index
                    && request.generation_owner
            })
        {
            request.executor_active_tool_call_count =
                request.executor_active_tool_call_count.saturating_sub(1);
        }
    }

    pub fn record_tool_handler_entry(&self, tool_name: &str) {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if let Some(elapsed_ns) = state.elapsed_since_start(sample.time.monotonic_ns) {
            state
                .milestones
                .first_tool_handler_entry_ns
                .get_or_insert(elapsed_ns);
            match tool_action_class(tool_name) {
                ToolActionClass::Infrastructure => {
                    state
                        .milestones
                        .first_infrastructure_action_ns
                        .get_or_insert(elapsed_ns);
                }
                ToolActionClass::Discovery => {
                    state
                        .milestones
                        .first_tool_discovery_action_ns
                        .get_or_insert(elapsed_ns);
                }
                ToolActionClass::Domain => {
                    state
                        .milestones
                        .first_domain_action_ns
                        .get_or_insert(elapsed_ns);
                    state
                        .milestones
                        .first_useful_action_ns
                        .get_or_insert(elapsed_ns);
                }
            }
        }
    }

    pub fn record_tool_completion(&self, tool_name: &str, successful: bool) {
        if !successful || !tool_counts_as_useful_first_action(tool_name) {
            return;
        }
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if state.milestones.first_successful_useful_action_ns.is_none()
            && let Some(elapsed_ns) = state.elapsed_since_start(sample.time.monotonic_ns)
        {
            state.milestones.first_successful_useful_action_ns = Some(elapsed_ns);
            state.milestones.first_successful_domain_action_ns = Some(elapsed_ns);
        }
    }

    pub fn record_tool_dispatch_timing(
        &self,
        call_id: &str,
        tool_name: &str,
        source: TurnTimingToolCallSource,
        lineage: ToolCallTimingLineage<'_>,
        timing: ToolDispatchTimingSnapshot,
    ) {
        let ToolCallTimingLineage {
            parent_call_id,
            parent_cell_id,
            runtime_tool_call_id,
        } = lineage;
        let mut archive = ArchiveProducer::default();
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if state.completed_snapshot.is_some() {
            state.invalid_transition();
            return;
        }
        state.tool_closure.record_timing(
            TurnTimingToolCallIdentity {
                call_id: call_id.to_string(),
                execution_id: timing.execution_id.clone(),
                source,
                parent_call_id: parent_call_id.map(str::to_string),
                sampling_generation_id: timing.sampling_generation_id.clone(),
            },
            timing.outcome.is_some(),
        );
        self.signal_tool_closure_changed();
        // Only a model-issued call is emitted by its sampling generation; a
        // nested Code Mode call's generation is merely current at dispatch.
        // The per-call detail cap below does not bound dependency evidence.
        let dropped_dependency = if source == TurnTimingToolCallSource::Direct
            && timing.sampling_generation_id.0 != "generation-pending"
            && let Some(evidence) = state.activity_timeline.blocking.as_mut()
        {
            blocking::record_dependency(evidence, timing.execution_id.0.clone(),
                timing.sampling_generation_id.0.clone(), "emitted_by")
        } else { None };
        if let Some(edge) = dropped_dependency {
            state.archive_record(&mut archive, true, || ArchiveEvent::Dependency { edge });
        }

        let observed_at_ms = state
            .elapsed_since_start(sample.time.monotonic_ns)
            .map(u128_to_u64_ms);
        let legacy_first_poll_at_ms = observed_at_ms
            .zip(timing.total_duration_ms)
            .map(|(observed, total)| observed.saturating_sub(total));
        let request_created_at_ms = lifecycle_boundary_at(
            &timing.lifecycle_events,
            ToolLifecycleBoundary::RequestCreated,
        )
        .or_else(|| {
            legacy_first_poll_at_ms
                .zip(timing.item_to_first_poll_ms)
                .map(|(first_poll, queued)| first_poll.saturating_sub(queued))
        });
        let accepted_at_ms = state
            .tool_closure
            .entries
            .get(&timing.execution_id)
            .and_then(|entry| entry.accepted_at_ns)
            .map(u128_to_u64_ms);
        let parallel_gate_admitted_at_ms =
            lifecycle_boundary_at(&timing.lifecycle_events, ToolLifecycleBoundary::Admitted);
        let handler_entry_at_ms = lifecycle_boundary_at(
            &timing.lifecycle_events,
            ToolLifecycleBoundary::HandlerStart,
        );
        let handler_exit_at_ms = timing
            .lifecycle_events
            .iter()
            .rev()
            .find(|event| matches!(event.boundary,
                ToolLifecycleBoundary::HandlerStart | ToolLifecycleBoundary::HandlerReturn))
            .filter(|event| event.boundary == ToolLifecycleBoundary::HandlerReturn)
            .map(|event| event.at_ms);
        let process_spawned_at_ms = lifecycle_boundary_at(
            &timing.lifecycle_events,
            ToolLifecycleBoundary::ProcessSpawn,
        )
        .or_else(|| {
            request_created_at_ms
                .zip(timing.exec_request_to_spawn_ms)
                .map(|(accepted, request_to_spawn)| accepted.saturating_add(request_to_spawn))
        });
        let process_exited_at_ms =
            lifecycle_boundary_at(&timing.lifecycle_events, ToolLifecycleBoundary::ProcessExit);
        let delivered_at_ms = lifecycle_boundary_at(
            &timing.lifecycle_events,
            ToolLifecycleBoundary::RelayDelivery,
        );
        let first_poll_at_ms = timing
            .first_poll_at_ms
            .or_else(|| {
                request_created_at_ms
                    .zip(timing.item_to_first_poll_ms)
                    .map(|(accepted, queued)| accepted.saturating_add(queued))
            })
            .or(legacy_first_poll_at_ms);
        let generation_index = timing
            .sampling_generation_id
            .0
            .strip_prefix("generation-")
            .and_then(|index| index.parse::<u32>().ok())
            .filter(|index| {
                state
                    .model_requests
                    .iter()
                    .any(|request| request.generation_index == *index)
            });
        let pending_process_exit = state
            .background_tool_process_exits
            .remove(&(call_id.to_string(), timing.execution_id.clone()));
        // Typed owner cessation for work that never delivers (cancelled or
        // interrupted); readers use it only without a delivery/release boundary.
        state.measurements.tool_owner_end(&timing.execution_id.0, accepted_at_ms,
            observed_at_ms, timing.outcome, delivered_at_ms.is_some());

        let mut tool_call = TurnTimingToolCall {
            call_id: call_id.to_string(),
            parent_call_id: parent_call_id.map(str::to_string),
            parent_cell_id: parent_cell_id.map(str::to_string),
            runtime_tool_call_id: runtime_tool_call_id.map(str::to_string),
            tool_name: tool_name.to_string(),
            source,
            execution_id: timing.execution_id,
            sampling_generation_id: timing.sampling_generation_id,
            outcome: timing.outcome.map(str::to_string),
            generation_index,
            accepted_at_ms,
            first_poll_at_ms,
            parallel_gate_admitted_at_ms,
            handler_entry_at_ms,
            handler_exit_at_ms,
            output_collected_at_ms: timing.output_collected_at_ms,
            process_spawned_at_ms,
            process_exited_at_ms,
            delivered_at_ms,
            output_model_visible_at_ms: None,
            model_resumed_at_ms: None,
            ready_to_sample_to_dispatch_ns: None,
            item_to_first_poll_ms: timing.item_to_first_poll_ms,
            parallel_gate_wait_ms: timing.parallel_gate_wait_ms,
            authorization_state_coordination_ms: timing.authorization_state_coordination_ms,
            handler_duration_ms: timing.handler_duration_ms,
            workspace_evidence_before_ms: timing.workspace_evidence_before_ms,
            workspace_evidence_before_cache_hit: timing.workspace_evidence_before_cache_hit,
            workspace_evidence_before_timed_out_git_dependencies: timing
                .workspace_evidence_before_timed_out_git_dependencies,
            workspace_evidence_after_ms: timing.workspace_evidence_after_ms,
            pre_tool_hook_ms: timing.pre_tool_hook_ms,
            post_tool_hook_ms: timing.post_tool_hook_ms,
            output_projection_ms: timing.output_projection_ms,
            history_persistence_ms: timing.history_persistence_ms,
            post_handler_ms: timing.post_handler_ms,
            total_duration_ms: timing.total_duration_ms,
            eager: timing.eager,
            process_alive_at_delivery: timing.exec_process_alive_at_delivery,
            exec_cleanup_state_observed: timing.exec_cleanup_state_observed,
            background_process_expected: timing.exec_background_process_expected,
            running_process_after_cleanup: timing.exec_running_process_after_cleanup,
            lifecycle_events: timing.lifecycle_events,
            timer_waits: timing.timer_waits,
            timer_waits_omitted_count: timing.timer_waits_omitted_count,
            duration_ns: timing.duration_ns,
            retry_count: timing.retry_count,
            reentry_count: timing.reentry_count,
            next_sample_block_reason: NextSampleBlockReason::ReadyToSample,
        };
        if let Some(process_exit) = pending_process_exit {
            record_tool_process_exit(&mut tool_call, &process_exit);
        }
        let observation = codex_protocol::timing::observations::enabled().then(|| serde_json::json!({
            "call_id":tool_call.call_id, "generation_id":tool_call.sampling_generation_id,
            "source":tool_call.source, "parent_call_id":tool_call.parent_call_id,
            "parent_cell_id":tool_call.parent_cell_id, "runtime_tool_call_id":tool_call.runtime_tool_call_id,
            "outcome":tool_call.outcome, "accepted_ms":tool_call.accepted_at_ms,
            "delivered_ms":tool_call.delivered_at_ms, "lifecycle":tool_call.lifecycle_events,
            "handler_lifecycle_events_omitted_count":timing.handler_lifecycle_events_omitted_count,
            "execution_id":tool_call.execution_id}));
        if state.tool_calls.len() >= MAX_TOOL_CALL_TIMINGS {
            state.tool_call_timing_overflow = state.tool_call_timing_overflow.saturating_add(1);
            state.archive_record(&mut archive, true, || ArchiveEvent::ToolCall {
                call: Box::new(tool_call),
                relay_delivered_at_ns: timing.relay_delivered_at_ns,
                handler_lifecycle_events_omitted_count: timing.handler_lifecycle_events_omitted_count,
            });
        } else {
            state.measurements.tool_handler_lifecycle_omissions(
                &tool_call.execution_id, timing.handler_lifecycle_events_omitted_count,
            );
            if let Some(at_ns) = timing.relay_delivered_at_ns {
                state.measurements.tool_relay_delivery_ns(&tool_call.execution_id, at_ns);
            }
            state.tool_calls.push(tool_call);
        }
        drop(state);
        if let Some(observation) = observation {
            self.observe_runtime("tool_settled", observation["execution_id"].as_str().unwrap_or_default(), observation.clone());
        }
    }

    pub fn update_tool_dispatch_lifecycle(
        &self,
        call_id: &str,
        execution_id: &codex_protocol::protocol::ToolExecutionId,
        timing: ToolDispatchTimingSnapshot,
    ) -> bool {
        if &timing.execution_id != execution_id {
            return false;
        }
        let mut archive = ArchiveProducer::default();
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        let Some(tool_call) = state.tool_calls.iter_mut().rev().find(|tool_call| {
            tool_call.call_id == call_id && &tool_call.execution_id == execution_id
        }) else {
            state.archive_record(&mut archive, false, || ArchiveEvent::Lifecycle {
                execution_id: execution_id.clone(), call_id: call_id.to_owned(),
                lifecycle_events: timing.lifecycle_events, timer_waits: timing.timer_waits,
                retry_count: timing.retry_count, reentry_count: timing.reentry_count,
                timer_waits_omitted_count: timing.timer_waits_omitted_count,
                handler_lifecycle_events_omitted_count: timing.handler_lifecycle_events_omitted_count,
                output_collected_at_ms: timing.output_collected_at_ms,
                first_poll_to_output_collected_ms: timing.first_poll_to_output_collected_ms,
                first_poll_to_output_collected_ns: timing.duration_ns.first_poll_to_output_collected,
                process_alive_at_delivery: timing.exec_process_alive_at_delivery,
                relay_delivered_at_ns: timing.relay_delivered_at_ns,
                spawn_to_exit_ns: timing.duration_ns.exec_spawn_to_exit,
                exit_to_delivery_ns: timing.duration_ns.exec_exit_to_delivery,
                spawn_to_delivery_ns: timing.duration_ns.exec_spawn_to_delivery,
            });
            return false;
        };
        if timing.exec_spawn_to_exit_ms.is_some()
            || lifecycle_boundary_at(&timing.lifecycle_events, ToolLifecycleBoundary::ProcessExit)
                .is_some()
        {
            record_tool_process_exit(tool_call, &timing);
        }
        let mut events = timing.lifecycle_events;
        let old_len = events.len();
        // The relay snapshot may predate a watcher or turn-owned boundary
        // already recorded on this call. Do not replace those observations.
        for boundary in [
            ToolLifecycleBoundary::ProcessExit,
            ToolLifecycleBoundary::NextModelSampleStart,
        ] {
            if !events.iter().any(|event| event.boundary == boundary)
                && let Some(event) = tool_call
                    .lifecycle_events
                    .iter()
                    .find(|event| event.boundary == boundary)
            {
                events.push(event.clone());
            }
        }
        if events.len() != old_len {
            events.sort_by_key(|event| event.at_ms);
        }
        tool_call.lifecycle_events = events;
        tool_call.timer_waits = timing.timer_waits;
        tool_call.timer_waits_omitted_count = timing.timer_waits_omitted_count;
        tool_call.duration_ns.first_poll_to_output_collected =
            timing.duration_ns.first_poll_to_output_collected;
        tool_call.retry_count = timing.retry_count;
        tool_call.reentry_count = timing.reentry_count;
        tool_call.delivered_at_ms = lifecycle_boundary_at(
            &tool_call.lifecycle_events,
            ToolLifecycleBoundary::RelayDelivery,
        );
        if tool_call.delivered_at_ms.is_some() {
            tool_call.process_alive_at_delivery = timing.exec_process_alive_at_delivery;
            tool_call.duration_ns.exec_exit_to_delivery = timing.duration_ns.exec_exit_to_delivery;
            tool_call.duration_ns.exec_spawn_to_delivery = timing.duration_ns.exec_spawn_to_delivery;
        }
        tool_call.output_collected_at_ms = timing.output_collected_at_ms;
        state.measurements.tool_handler_lifecycle_omissions(
            execution_id, timing.handler_lifecycle_events_omitted_count,
        );
        if let Some(at_ns) = timing.relay_delivered_at_ns {
            state.measurements.tool_relay_delivery_ns(execution_id, at_ns);
        }
        true
    }

    pub async fn update_tool_dispatch_lifecycle_async(
        &self,
        call_id: &str,
        execution_id: &codex_protocol::protocol::ToolExecutionId,
        timing: ToolDispatchTimingSnapshot,
    ) -> bool {
        self.update_tool_dispatch_lifecycle(call_id, execution_id, timing)
    }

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
