use crate::TurnProfile;
use super::{ContinuationCause, u128_to_u64_ms};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LegacyPhase {
    Sampling,
    ToolBlocking,
}

#[derive(Clone, Debug, Default)]
pub(super) struct LegacyProfileState {
    started_at_ns: Option<u128>,
    last_transition_ns: Option<u128>,
    pub(super) active_phase: Option<LegacyPhase>,
    seen_sampling: bool,
    before_first_sampling_ns: u128,
    sampling_ns: u128,
    between_sampling_overhead_ns: u128,
    tool_blocking_ns: u128,
    pending_idle_after_sampling_ns: u128,
    sampling_request_count: u32,
    sampling_retry_count: u32,
    compaction: u32,
    tool_result: u32,
    server_end_turn_false: u32,
    pending_input: u32,
    stop_hook: u32,
}

impl LegacyProfileState {
    pub(super) fn new(started_at_ns: u128) -> Self {
        Self {
            started_at_ns: Some(started_at_ns),
            last_transition_ns: Some(started_at_ns),
            ..Self::default()
        }
    }

    pub(super) fn begin(&mut self, now_ns: u128, phase: LegacyPhase) -> bool {
        if self.started_at_ns.is_none() || self.active_phase.is_some() {
            return false;
        }
        self.advance(now_ns);
        if phase == LegacyPhase::Sampling {
            if self.seen_sampling {
                self.between_sampling_overhead_ns = self
                    .between_sampling_overhead_ns
                    .saturating_add(std::mem::take(&mut self.pending_idle_after_sampling_ns));
            }
            self.seen_sampling = true;
            self.sampling_request_count = self.sampling_request_count.saturating_add(1);
        }
        self.active_phase = Some(phase);
        true
    }

    pub(super) fn end(&mut self, now_ns: u128, phase: LegacyPhase) -> bool {
        if self.active_phase != Some(phase) {
            return false;
        }
        self.advance(now_ns);
        self.active_phase = None;
        true
    }

    pub(super) fn record_sampling_retry(&mut self) {
        if self.started_at_ns.is_some() {
            self.sampling_retry_count = self.sampling_retry_count.saturating_add(1);
        }
    }

    pub(super) fn record_continuation(&mut self, cause: ContinuationCause) {
        if self.started_at_ns.is_none() {
            return;
        }
        let counter = match cause {
            ContinuationCause::Compaction => &mut self.compaction,
            ContinuationCause::ToolResult => &mut self.tool_result,
            ContinuationCause::ServerEndTurnFalse => &mut self.server_end_turn_false,
            ContinuationCause::PendingInput => &mut self.pending_input,
            ContinuationCause::StopHook => &mut self.stop_hook,
        };
        *counter = counter.saturating_add(1);
    }

    pub(super) fn advance(&mut self, now_ns: u128) {
        let Some(previous_ns) = self.last_transition_ns.replace(now_ns) else {
            return;
        };
        let elapsed_ns = now_ns.saturating_sub(previous_ns);
        match self.active_phase {
            Some(LegacyPhase::Sampling) => {
                self.sampling_ns = self.sampling_ns.saturating_add(elapsed_ns)
            }
            Some(LegacyPhase::ToolBlocking) => {
                self.tool_blocking_ns = self.tool_blocking_ns.saturating_add(elapsed_ns)
            }
            None if self.seen_sampling => {
                self.pending_idle_after_sampling_ns = self
                    .pending_idle_after_sampling_ns
                    .saturating_add(elapsed_ns)
            }
            None => {
                self.before_first_sampling_ns =
                    self.before_first_sampling_ns.saturating_add(elapsed_ns)
            }
        }
    }

    pub(super) fn complete(&mut self, now_ns: u128) -> TurnProfile {
        let final_phase = self.active_phase;
        self.advance(now_ns);
        let after_last_sampling_ns = if self.seen_sampling {
            std::mem::take(&mut self.pending_idle_after_sampling_ns)
        } else {
            0
        };
        let mut profile = TurnProfile {
            before_first_sampling_ms: u128_to_u64_ms(self.before_first_sampling_ns),
            sampling_ms: u128_to_u64_ms(self.sampling_ns),
            between_sampling_overhead_ms: u128_to_u64_ms(self.between_sampling_overhead_ns),
            tool_blocking_ms: u128_to_u64_ms(self.tool_blocking_ns),
            after_last_sampling_ms: u128_to_u64_ms(after_last_sampling_ns),
            sampling_request_count: self.sampling_request_count,
            sampling_retry_count: self.sampling_retry_count,
            compaction: self.compaction,
            tool_result: self.tool_result,
            server_end_turn_false: self.server_end_turn_false,
            pending_input: self.pending_input,
            stop_hook: self.stop_hook,
            // Invalid-image requests fail closed instead of sanitizing and
            // continuing; the field stays in the profile schema as zero.
            invalid_image_recovery: 0,
        };
        let total_ms = self
            .started_at_ns
            .map(|started_at_ns| u128_to_u64_ms(now_ns.saturating_sub(started_at_ns)))
            .unwrap_or_default();
        let classified_ms = profile
            .before_first_sampling_ms
            .saturating_add(profile.sampling_ms)
            .saturating_add(profile.between_sampling_overhead_ms)
            .saturating_add(profile.tool_blocking_ms)
            .saturating_add(profile.after_last_sampling_ms);
        let rounding_ms = total_ms.saturating_sub(classified_ms);
        match final_phase {
            Some(LegacyPhase::Sampling) => {
                profile.sampling_ms = profile.sampling_ms.saturating_add(rounding_ms)
            }
            Some(LegacyPhase::ToolBlocking) => {
                profile.tool_blocking_ms = profile.tool_blocking_ms.saturating_add(rounding_ms)
            }
            None if self.seen_sampling => {
                profile.after_last_sampling_ms =
                    profile.after_last_sampling_ms.saturating_add(rounding_ms)
            }
            None => {
                profile.before_first_sampling_ms =
                    profile.before_first_sampling_ms.saturating_add(rounding_ms)
            }
        }
        self.active_phase = None;
        profile
    }
}
