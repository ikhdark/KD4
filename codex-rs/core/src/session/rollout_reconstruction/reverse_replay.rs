//! Owns finding the newest surviving state behind rollbacks.

use std::collections::HashSet;

use codex_protocol::plan_tool::UpdatePlanArgs;
use codex_protocol::protocol::SessionContextWindow;
use uuid::Uuid;

use super::super::*;

#[derive(Debug, Clone, Copy)]
pub(super) struct ReconstructedWindow {
    pub(super) number: u64,
    pub(super) first_id: Option<Uuid>,
    pub(super) previous_id: Option<Uuid>,
    pub(super) id: Option<Uuid>,
}

#[derive(Debug, Default)]
pub(super) enum TurnReferenceContextItem {
    /// No `TurnContextItem` has been seen for this replay span yet.
    ///
    /// This differs from `Cleared`: `NeverSet` means there is no evidence this turn ever
    /// established a baseline, while `Cleared` means a baseline existed and a later compaction
    /// invalidated it. Only the latter must emit an explicit clearing segment for resume/fork
    /// hydration.
    #[default]
    NeverSet,
    /// A previously established baseline was invalidated by later compaction.
    Cleared,
    /// The latest baseline established by this replay span.
    Latest(Box<TurnContextItem>),
}

#[derive(Debug, Default)]
pub(super) struct ActiveReplaySegment<'a> {
    pub(super) turn_id: Option<String>,
    pub(super) plan: Option<UpdatePlanArgs>,
    pub(super) previous_turn_settings: Option<PreviousTurnSettings>,
    pub(super) reference_context_item: TurnReferenceContextItem,
    pub(super) world_state_replay: Vec<&'a RolloutItem>,
    pub(super) history_effect_indexes: Vec<usize>,
    pub(super) replacement_checkpoint: Option<ReplacementCheckpoint<'a>>,
    pub(super) window: Option<ReconstructedWindow>,
}

#[derive(Debug)]
pub(super) struct ReplacementCheckpoint<'a> {
    pub(super) history: &'a [ResponseItem],
    pub(super) suffix: &'a [RolloutItem],
}

#[derive(Default)]
pub(super) struct FinalizedReplayState<'a> {
    pub(super) plan: Option<UpdatePlanArgs>,
    pub(super) base_replacement_history: Option<ReplacementCheckpoint<'a>>,
    pub(super) discarded_history_effect_indexes: HashSet<usize>,
    pub(super) previous_turn_settings: Option<PreviousTurnSettings>,
    pub(super) reference_context_item: TurnReferenceContextItem,
    pub(super) world_state_replay: Vec<&'a RolloutItem>,
    pub(super) window: Option<ReconstructedWindow>,
    pub(super) pending_rollback_turns: usize,
}

pub(super) fn turn_ids_are_compatible(active_turn_id: Option<&str>, item_turn_id: Option<&str>) -> bool {
    active_turn_id
        .is_none_or(|turn_id| item_turn_id.is_none_or(|item_turn_id| item_turn_id == turn_id))
}

pub(super) fn finalize_active_segment<'a>(
    active_segment: ActiveReplaySegment<'a>,
    is_instruction_turn: bool,
    state: &mut FinalizedReplayState<'a>,
) {
    let FinalizedReplayState {
        plan,
        base_replacement_history,
        discarded_history_effect_indexes,
        previous_turn_settings,
        reference_context_item,
        world_state_replay,
        window,
        pending_rollback_turns,
    } = state;
    // Rollback drops the newest surviving instruction turns. Skip whole
    // segments, including steering and records owned by turns being removed.
    if *pending_rollback_turns > 0 {
        discarded_history_effect_indexes.extend(active_segment.history_effect_indexes);
        if is_instruction_turn {
            *pending_rollback_turns -= 1;
        }
        return;
    }
    // A full snapshot after the latest compaction still establishes context when
    // a fork filters out the agent/mail input that originally started this turn.
    // It must not create an extra user-turn boundary for rollback.
    let has_context_baseline = is_instruction_turn
        || active_segment
            .world_state_replay
            .iter()
            .take_while(|item| !matches!(item, RolloutItem::Compacted(_)))
            .any(|item| matches!(item, RolloutItem::WorldState(state) if state.full));
    world_state_replay.extend(active_segment.world_state_replay);
    if plan.is_none() {
        *plan = active_segment.plan;
    }
    // A surviving replacement-history checkpoint is a complete history base. Once we
    // know the newest surviving one, older rollout items do not affect rebuilt history.
    if base_replacement_history.is_none()
        && let Some(checkpoint) = active_segment.replacement_checkpoint
    {
        *base_replacement_history = Some(checkpoint);
    }

    if window.is_none() {
        *window = active_segment.window;
    }
    // Restore settings from the newest surviving context baseline.
    if previous_turn_settings.is_none() && has_context_baseline {
        *previous_turn_settings = active_segment.previous_turn_settings;
    }

    // `reference_context_item` comes from the newest surviving context baseline, or
    // from a surviving compaction that explicitly cleared that baseline.
    if matches!(reference_context_item, TurnReferenceContextItem::NeverSet)
        && (has_context_baseline
            || matches!(
                active_segment.reference_context_item,
                TurnReferenceContextItem::Cleared
            ))
    {
        *reference_context_item = active_segment.reference_context_item;
    }
}

pub(super) fn parse_uuid_v7(value: &str) -> Option<Uuid> {
    Uuid::parse_str(value)
        .ok()
        .filter(|uuid| uuid.get_version_num() == 7)
}

pub(super) fn reconstructed_window_from_session_context_window(
    context_window: &SessionContextWindow,
) -> Option<ReconstructedWindow> {
    let id = parse_uuid_v7(&context_window.window_id)?;
    Some(ReconstructedWindow {
        number: 0,
        first_id: Some(id),
        previous_id: None,
        id: Some(id),
    })
}
