//! Owns what a forward scan proves about recorded items before replay.

use std::collections::HashSet;

use codex_protocol::items::TurnItem;

use super::super::*;
use crate::rollout::instruction_turns::InstructionTurnTracker;

pub(super) struct SourceIndex {
    pub(super) instruction_turn: InstructionTurnTracker,
    pub(super) instruction_starts: HashSet<usize>,
    pub(super) validation_checkpoints: HashSet<usize>,
    pub(super) review_plan_indexes: HashSet<usize>,
    pub(super) review_marker_gap: bool,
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
        let mut in_review = false;
        let mut saw_review_entry = false;
        let mut review_marker_gap = false;
        let mut review_plan_indexes = HashSet::new();
        let mut review_turn_start = 0;
        // Local and delegated validation admissions persist TurnContext as well.
        // Identify only same-turn validation deltas against an actual accepted
        // record. Keep the original records for policy restoration on resume.
        let mut accepted_context: Option<&TurnContextItem> = None;
        let mut validation_checkpoints = HashSet::new();
        for (index, item) in rollout_items.iter().enumerate() {
            match item {
                RolloutItem::TurnContext(ctx) => {
                    if ctx.context_provenance.is_some() {
                        accepted_context = Some(ctx);
                    } else if accepted_context.is_some_and(|accepted| {
                        is_validation_checkpoint(accepted, ctx)
                    }) {
                        validation_checkpoints.insert(index);
                    } else {
                        accepted_context = None;
                    }
                }
                RolloutItem::SamplingBoundary(boundary) if boundary.unresolved_context => {
                    accepted_context = None;
                }
                RolloutItem::Compacted(_)
                | RolloutItem::EventMsg(EventMsg::TurnStarted(_) | EventMsg::ThreadRolledBack(_)) => {
                    accepted_context = None;
                }
                _ => {}
            }
            // Only canonical review lifecycle items establish foreign plan ownership.
            match item {
                RolloutItem::EventMsg(EventMsg::ItemCompleted(event))
                    if matches!(&event.item, TurnItem::EnteredReviewMode(_)) =>
                {
                    in_review = true;
                    saw_review_entry = true;
                }
                RolloutItem::EventMsg(EventMsg::ItemCompleted(event))
                    if matches!(&event.item, TurnItem::ExitedReviewMode(_)) =>
                {
                    if !saw_review_entry {
                        review_marker_gap = true;
                        // Entry is missing: this interval cannot prove plan ownership.
                        review_plan_indexes.extend(review_turn_start..index);
                    }
                    in_review = false;
                }
                RolloutItem::EventMsg(EventMsg::TurnStarted(_)) => {
                    review_marker_gap |= in_review;
                    in_review = false;
                    saw_review_entry = false;
                    review_turn_start = index;
                }
                RolloutItem::EventMsg(EventMsg::PlanUpdate(_))
                | RolloutItem::ResponseItem(_)
                | RolloutItem::Compacted(_) if in_review => {
                    review_plan_indexes.insert(index);
                }
                _ => {}
            }
            // Keep all starts, even those later removed: reverse replay consumes
            // rollback markers in order, using the same boundaries as the guard.
            if let Some(start) = instruction_turn.observe(rollout_items, index, item) {
                instruction_starts.insert(start);
            }
        }
        review_marker_gap |= in_review;
        Self {
            instruction_turn,
            instruction_starts,
            validation_checkpoints,
            review_plan_indexes,
            review_marker_gap,
            has_plan_updates,
            has_plan_history,
        }
    }
}

pub(super) fn is_validation_checkpoint(accepted: &TurnContextItem, checkpoint: &TurnContextItem) -> bool {
    if checkpoint.turn_id.is_none()
        || checkpoint.validation_mode.is_none()
        || checkpoint.validation_root_turn.is_none()
        || checkpoint.validation_attempts.is_empty()
        || checkpoint.validation_attempts == accepted.validation_attempts
    {
        return false;
    }
    // Never transfer provenance to a new settings snapshot. Every other
    // field (including turn and validation owner) must still match.
    let mut expected = accepted.clone();
    expected.context_provenance = None;
    expected.validation_attempts.clone_from(&checkpoint.validation_attempts);
    &expected == checkpoint
}
