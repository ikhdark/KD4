//! Counts harness steering notices with what the model did next.

use crate::turn_timing::measurements::TurnTimingState;

impl TurnTimingState {
    /// Harness-authored steering delivered this turn, counted per kind.
    pub fn record_steering_notice(&self, kind: &'static str) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let count = state.measurements.steering_notices.entry(kind).or_default();
        *count = count.saturating_add(1);
    }

    /// What the first tool continuation after a delivered advice notice did:
    /// `changed` is the notice's own criterion, decided by its owner.
    /// Only armed guards can have an outcome; replacement or turn end can leave none.
    pub fn record_steering_outcome(&self, kind: &'static str, changed: bool) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() { return; }
        let counts = state.measurements.steering_outcomes.entry(kind).or_default();
        let count = &mut counts[usize::from(!changed)];
        *count = count.saturating_add(1);
    }
}
