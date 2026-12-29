//! Freezing the live state into the terminal snapshot.

mod checkpoint;
mod terminal_storage;

use std::sync::atomic::Ordering;

use super::accounting::credit_delta_text;
use super::{
    ClockSample, CreditBalanceWindow, PROCESS_WAIT_ATTRIBUTION_SEALED,
    TIMING_SCHEMA_VERSION, TurnTimingProfile, TurnTimingSnapshot,
    TurnTimingState, TurnTimingStateInner, add_saturating, u128_to_i64_ms,
};
pub use terminal_storage::attach_wall_clock_profile;
pub use terminal_storage::retain_turn_timing_details;
pub(super) use checkpoint::CheckpointedEntries;

impl TurnTimingState {
    pub fn complete_snapshot(&self, thread_id: &str, turn_id: &str) -> TurnTimingSnapshot {
        use codex_protocol::timing::observations;
        use codex_protocol::timing::process_monotonic_ns;

        let observe = observations::runtime_async_enabled();
        let mut state = self.state();
        let cached = state.completed_snapshot.is_some();
        if !cached { state.measurements.performance.finish(); }
        let sample = self.clock.sample();
        state.retry_decisions.finish(sample.time.monotonic_ns, None);
        // Capture the actual call, excluding lock acquisition and journal I/O.
        let started = observe.then(process_monotonic_ns);
        self.missed_process_wait_attributions
            .fetch_or(PROCESS_WAIT_ATTRIBUTION_SEALED, Ordering::AcqRel);
        if !cached {
            self.drain_projection_timing(&mut state);
        }
        let snapshot = state.complete(sample, /*emit_retry_transition*/ true);
        if let Some(start_ns) = started {
            let end_ns = process_monotonic_ns();
            drop(state);
            let _ = observations::enqueue_runtime(
                "terminal_state_complete",
                thread_id,
                turn_id,
                turn_id,
                serde_json::json!({ "start_ns": start_ns, "end_ns": end_ns, "cached": cached }),
            );
        }
        snapshot
    }

}

impl TurnTimingStateInner {
    pub(super) fn profile_valid(&self, partition_valid: bool) -> bool {
        self.started_sample.is_some()
            && partition_valid
            && self.counters.invalid_transition_count == 0
            && self.counters.clock_regression_count == 0
            && self.counters.saturation_count == 0
    }

    fn complete(&mut self, sample: ClockSample, emit_retry_transition: bool) -> TurnTimingSnapshot {
        if let Some(snapshot) = self.completed_snapshot.as_ref() {
            return snapshot.clone();
        }
        self.advance(sample.time.monotonic_ns);
        // A turn ending before its last generation dispatched did not run it.
        self.release_undispatched_generation(sample.time.monotonic_ns, emit_retry_transition);
        let started_sample = self.started_sample;
        let inclusive_duration_ns = started_sample
            .map(|started| {
                self.last_monotonic_ns
                    .unwrap_or(started.time.monotonic_ns)
                    .saturating_sub(started.time.monotonic_ns)
            })
            .unwrap_or_default();
        let partition_valid = self.exclusive.total_ns() == inclusive_duration_ns;
        if !partition_valid {
            self.invalid_transition();
        }
        let mut model_requests = self.model_requests.clone();
        for (origin, (_, elapsed_ns)) in &self.active_tool_origins {
            if let Some(request) = model_requests.iter_mut().find(|request| request.owns_generation(*origin)) {
                add_saturating(
                    &mut request.tool_active_union_ns,
                    *elapsed_ns,
                    &mut self.counters.saturation_count,
                );
            }
        }
        let profile_valid = self.profile_valid(partition_valid);
        let profile = TurnTimingProfile {
            measurements: self.measurements.clone(),
            retry_measurements: self.retry_decisions.measurement_snapshot(started_sample.map(|sample| sample.time.monotonic_ns)),
            schema_version: TIMING_SCHEMA_VERSION,
            started: started_sample.is_some(),
            profile_valid,
            classification_complete: started_sample.is_some()
                && partition_valid
                && self.exclusive.unclassified_ns == 0,
            inclusive_duration_ns,
            machine_duration_ns: inclusive_duration_ns
                .saturating_sub(self.exclusive.interactive_only_wait_ns),
            exclusive: self.exclusive.clone(),
            unions: self.unions.clone(),
            local: self.local.clone(),
            milestones: self.milestones.clone(),
            counters: self.counters.clone(),
            model_requests,
            model_request_history_truncated: self.model_request_history_truncated,
            tool_calls: self.tool_calls.clone(),
            tool_call_timing_overflow: self.tool_call_timing_overflow,
            tool_closure: self.tool_closure.snapshot(),
            deterministic_continuation_receipts: self
                .deterministic_continuation_receipts
                .values()
                .cloned()
                .collect(),
            deterministic_continuation_receipt_overflow: self
                .deterministic_continuation_receipt_overflow,
            pre_first_model_output: self.pre_first_model_output.clone(),
        };
        let sampling_profile = self
            .sampling_profile
            .complete(self.last_monotonic_ns.unwrap_or(sample.time.monotonic_ns));
        let snapshot = TurnTimingSnapshot {
            activity_timeline: codex_protocol::timing::TurnTimingTimeline {
                duration_ns: u64::try_from(inclusive_duration_ns).unwrap_or(u64::MAX),
                coverage_complete: profile_valid && self.activity_timeline.dropped_intervals == 0,
                coverage_including_coarse_complete: Some(profile_valid),
                open_process_count: self.activity.observed_processes,
                ..self.activity_timeline.clone()
            },
            credit_delta: match self.credit_balance {
                CreditBalanceWindow::Account {
                    start: Some(start),
                    end: Some(end),
                } => Some(credit_delta_text(start - end)),
                _ => None,
            },
            started_at_unix_ms: started_sample.map(|started| started.time.wall_unix_ms),
            completed_at_unix_ms: started_sample.map(|_| sample.time.wall_unix_ms),
            completed_at_unix_secs: started_sample.map(|_| sample.time.wall_unix_ms / 1_000),
            duration_ms: started_sample.map(|_| u128_to_i64_ms(inclusive_duration_ns)),
            time_to_first_token_ms: self.milestones.first_model_content_ns.map(u128_to_i64_ms),
            sampling_profile,
            profile,
        };
        self.completed_snapshot = Some(snapshot.clone());
        snapshot
    }
}
