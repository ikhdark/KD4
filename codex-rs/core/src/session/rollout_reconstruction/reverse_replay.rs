//! Owns finding the newest surviving state behind rollbacks.

use std::collections::HashSet;

use codex_protocol::plan_tool::UpdatePlanArgs;
use codex_protocol::protocol::SessionContextWindow;
use uuid::Uuid;

use super::super::*;
use super::source_index::SourceIndex;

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

impl<'a> FinalizedReplayState<'a> {
    pub(super) fn surviving_suffix(&self, rollout_items: &'a [RolloutItem]) -> &'a [RolloutItem] {
        // Only the suffix after the newest surviving checkpoint contributes
        // model history. Without one, replay the complete source.
        self.base_replacement_history
            .as_ref()
            .map_or(rollout_items, |checkpoint| checkpoint.suffix)
    }
}

pub(super) fn replay_in_reverse<'a>(
    rollout_items: &'a [RolloutItem],
    source_index: &SourceIndex,
) -> FinalizedReplayState<'a> {
    let SourceIndex {
        instruction_turn,
        instruction_starts,
        validation_checkpoints,
        review_plan_indexes,
        has_plan_updates,
        has_plan_history,
        ..
    } = source_index;
    // Rollback is "drop the newest N user turns". While scanning in reverse, that becomes
    // "skip the next N user-turn segments we finalize".
    // Explicit starts, implicit inputs and the oldest open segment share
    // one rollback ledger and the same surviving checkpoint.
    let mut replay = FinalizedReplayState::default();
    // Reverse replay accumulates rollout items into the newest in-progress turn segment until
    // we hit its matching `TurnStarted`, at which point the segment can be finalized.
    let mut active_segment: Option<ActiveReplaySegment<'_>> = None;

    for (index, item) in rollout_items.iter().enumerate().rev() {
        match item {
            RolloutItem::EventMsg(EventMsg::PlanUpdate(update)) => {
                if review_plan_indexes.contains(&index) {
                    continue;
                }
                let active_segment =
                    active_segment.get_or_insert_with(ActiveReplaySegment::default);
                // The newest committed update survives compaction, but belongs
                // to its turn so rollback can discard it with that turn, including
                // the later forward lineage pass's event corroboration.
                active_segment.history_effect_indexes.push(index);
                if active_segment.plan.is_none() {
                    active_segment.plan = Some(update.clone());
                }
            }
            RolloutItem::Compacted(compacted) => {
                let active_segment =
                    active_segment.get_or_insert_with(ActiveReplaySegment::default);
                active_segment.history_effect_indexes.push(index);
                active_segment.world_state_replay.push(item);
                if active_segment.window.is_none()
                    && let Some(window_number) = compacted.window_number
                {
                    active_segment.window = Some(ReconstructedWindow {
                        number: window_number,
                        first_id: compacted.first_window_id.as_deref().and_then(parse_uuid_v7),
                        previous_id: compacted
                            .previous_window_id
                            .as_deref()
                            .and_then(parse_uuid_v7),
                        id: compacted.window_id.as_deref().and_then(parse_uuid_v7),
                    });
                }
                // Looking backward, compaction clears any older baseline unless a newer
                // `TurnContextItem` in this same segment has already re-established it.
                if matches!(
                    active_segment.reference_context_item,
                    TurnReferenceContextItem::NeverSet
                ) {
                    active_segment.reference_context_item = TurnReferenceContextItem::Cleared;
                }
                if active_segment.replacement_checkpoint.is_none() {
                    active_segment.replacement_checkpoint = Some(ReplacementCheckpoint {
                        history: &compacted.replacement_history,
                        suffix: &rollout_items[index + 1..],
                    });
                }
            }
            RolloutItem::EventMsg(EventMsg::ThreadRolledBack(rollback)) => {
                replay.discarded_history_effect_indexes.insert(index);
                replay.pending_rollback_turns = replay.pending_rollback_turns.saturating_add(
                    usize::try_from(rollback.num_turns).unwrap_or(usize::MAX),
                );
            }
            RolloutItem::TurnContext(ctx) => {
                let active_segment =
                    active_segment.get_or_insert_with(ActiveReplaySegment::default);
                // Context metadata can attach to a turn without making it
                // a rollback boundary.
                if active_segment.turn_id.is_none() {
                    active_segment.turn_id = ctx.turn_id.clone();
                }
                if turn_ids_are_compatible(
                    active_segment.turn_id.as_deref(),
                    ctx.turn_id.as_deref(),
                ) {
                    active_segment.previous_turn_settings = Some(PreviousTurnSettings {
                        model: ctx.model.clone(),
                        comp_hash: ctx.comp_hash.clone(),
                    });
                    if matches!(
                        active_segment.reference_context_item,
                        TurnReferenceContextItem::NeverSet
                    ) && !validation_checkpoints.contains(&index) {
                        active_segment.reference_context_item =
                            if ctx.context_provenance.is_some() {
                                TurnReferenceContextItem::Latest(Box::new(ctx.clone()))
                            } else {
                                // Without provenance the complete transmitted
                                // model-visible baseline is not established.
                                TurnReferenceContextItem::Cleared
                            };
                    }
                }
            }
            RolloutItem::SamplingBoundary(boundary) => {
                if boundary.unresolved_context {
                    let active_segment =
                        active_segment.get_or_insert_with(ActiveReplaySegment::default);
                    if matches!(
                        active_segment.reference_context_item,
                        TurnReferenceContextItem::NeverSet
                    ) {
                        active_segment.reference_context_item =
                            TurnReferenceContextItem::Cleared;
                    }
                }
            }
            RolloutItem::WorldState(_) => {
                let active_segment =
                    active_segment.get_or_insert_with(ActiveReplaySegment::default);
                active_segment.world_state_replay.push(item);
            }
            RolloutItem::ResponseItem(_) if instruction_turn.is_retained_user_record(item) => {}
            RolloutItem::ResponseItem(_) | RolloutItem::ReasoningGeneration(_) => {
                active_segment
                    .get_or_insert_with(ActiveReplaySegment::default)
                    .history_effect_indexes
                    .push(index);
            }
            RolloutItem::ContextReplay { .. } | RolloutItem::SessionDiagnostics(_) => {}
            RolloutItem::AdditionalContextState { .. } => {
                active_segment
                    .get_or_insert_with(ActiveReplaySegment::default)
                    .history_effect_indexes
                    .push(index);
            }
            RolloutItem::EventMsg(_)
            | RolloutItem::SessionMeta(_)
            | RolloutItem::ToolManifest(_)
            | RolloutItem::InterAgentCommunicationMetadata { .. } => {}
        }

        // Even a completion-only instruction consumes a rollback count.
        // A context-only segment can close at a matching explicit start
        // but must never count toward that total.
        let is_instruction_turn = instruction_starts.contains(&index);
        if is_instruction_turn
            || matches!(item, RolloutItem::EventMsg(EventMsg::TurnStarted(event))
                if active_segment.as_ref().is_some_and(|segment| {
                    turn_ids_are_compatible(segment.turn_id.as_deref(), Some(&event.turn_id))
                }))
        {
            finalize_active_segment(
                active_segment.take().unwrap_or_default(),
                is_instruction_turn,
                &mut replay,
            );
        }

        if !*has_plan_history
            && replay.base_replacement_history.is_some()
            && replay.previous_turn_settings.is_some()
            && !matches!(replay.reference_context_item, TurnReferenceContextItem::NeverSet)
            && replay.window.is_some()
            && (replay.plan.is_some() || !*has_plan_updates)
        {
            break;
        }
    }

    if let Some(active_segment) = active_segment.take() {
        finalize_active_segment(active_segment, /*is_instruction_turn*/ false, &mut replay);
    }
    replay
}

fn turn_ids_are_compatible(active_turn_id: Option<&str>, item_turn_id: Option<&str>) -> bool {
    active_turn_id
        .is_none_or(|turn_id| item_turn_id.is_none_or(|item_turn_id| item_turn_id == turn_id))
}

fn finalize_active_segment<'a>(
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

fn parse_uuid_v7(value: &str) -> Option<Uuid> {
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
