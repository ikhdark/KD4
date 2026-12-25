//! Counts plan generations with their invalidations.

use super::super::TurnTimingState;

impl TurnTimingState {
    pub fn record_initial_plan_generation(&self) {
        let mut state = self.state();
        state.counters.planning_generation_count =
            state.counters.planning_generation_count.saturating_add(1);
    }

    pub fn record_plan_revision_generation(&self) {
        let mut state = self.state();
        state.counters.plan_revision_generation_count = state
            .counters
            .plan_revision_generation_count
            .saturating_add(1);
    }

    pub fn record_planning_fixed_point_iteration(&self) {
        let mut state = self.state();
        state.counters.planning_fixed_point_iteration_count = state
            .counters
            .planning_fixed_point_iteration_count
            .saturating_add(1);
    }

    pub fn record_planning_invalidation(&self) {
        let mut state = self.state();
        state.counters.planning_invalidation_count =
            state.counters.planning_invalidation_count.saturating_add(1);
    }

    pub fn record_planning_semantic_effect(&self) {
        let mut state = self.state();
        state.counters.planning_semantic_effect_count = state
            .counters
            .planning_semantic_effect_count
            .saturating_add(1);
    }

    pub fn record_planning_failure(&self) {
        let mut state = self.state();
        state.counters.planning_failure_count =
            state.counters.planning_failure_count.saturating_add(1);
    }
}
