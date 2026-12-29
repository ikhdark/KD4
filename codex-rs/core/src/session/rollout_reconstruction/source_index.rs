//! Owns what a forward scan proves about recorded items before replay.

use std::collections::HashSet;

use super::super::*;
use crate::rollout::instruction_turns::InstructionTurnTracker;

pub(super) struct SourceIndex {
    pub(super) instruction_turn: InstructionTurnTracker,
    pub(super) instruction_starts: HashSet<usize>,
    pub(super) has_plan_updates: bool,
    pub(super) has_plan_history: bool,
}

impl SourceIndex {
    pub(super) fn scan(rollout_items: &[RolloutItem]) -> Self {
        let has_plan_updates = rollout_items.iter().any(|item| {
            matches!(item, RolloutItem::EventMsg(EventMsg::PlanUpdate(_)))
        });
        // A delta can depend on records older than the model-history checkpoint.
        let has_plan_history = rollout_items.iter().any(|item| {
            matches!(item, RolloutItem::ResponseItem(response)
                if crate::plan_store::PlanHistoryReplay::is_record(response))
        });
        let mut instruction_turn = InstructionTurnTracker::default();
        let mut instruction_starts = HashSet::new();
        for (index, item) in rollout_items.iter().enumerate() {
            // Keep all starts, even those later removed: reverse replay consumes
            // rollback markers in order, using the same boundaries as the guard.
            if let Some(start) = instruction_turn.observe(rollout_items, index, item) {
                instruction_starts.insert(start);
            }
        }
        Self {
            instruction_turn,
            instruction_starts,
            has_plan_updates,
            has_plan_history,
        }
    }
}
