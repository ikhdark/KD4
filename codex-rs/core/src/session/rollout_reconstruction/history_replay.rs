//! Owns rebuilding model history from the records that survived.

use super::super::*;
use super::output_success::SuccessfulOutputs;
use super::reasoning::ReasoningReplay;
use super::reverse_replay::FinalizedReplayState;
use super::source_index::SourceIndex;

pub(super) struct HistoryReplay<'a> {
    pub(super) history: ContextManager,
    pub(super) reasoning: ReasoningReplay<'a>,
    pub(super) additional_context_state: Option<&'a serde_json::Value>,
    pub(super) repository_sources: Option<serde_json::Value>,
    pub(super) recovery_marker_retained: bool,
}

pub(super) fn replay_history<'a>(
    rollout_items: &'a [RolloutItem],
    source_index: &SourceIndex,
    replay: &FinalizedReplayState<'a>,
    reconstruction_notice: Option<&ResponseItem>,
    truncation_policy: codex_utils_output_truncation::TruncationPolicy,
    recovery_marker_index: Option<usize>,
) -> HistoryReplay<'a> {
    let SourceIndex {
        instruction_turn,
        instruction_starts,
        ..
    } = source_index;
    let rollout_suffix = replay.surviving_suffix(rollout_items);
    let mut history = ContextManager::new();
    // The proof can precede the checkpoint that carries the output.
    let successful = SuccessfulOutputs::scan(rollout_items);
    let replay_checkpoint = |items: &[ResponseItem]| {
        items.iter().map(|item| {
            successful.mark(crate::stable_context::replayed_system_item(item)).into_owned()
        }).collect()
    };
    if let Some(checkpoint) = &replay.base_replacement_history {
        history.replace(replay_checkpoint(checkpoint.history));
    }
    // Materialize exact history semantics from the replay-derived suffix. The eventual lazy
    // design should keep this same replay shape, but drive it from a resumable reverse source
    // instead of an eagerly loaded `&[RolloutItem]`.
    let rollout_suffix_start = rollout_items.len().saturating_sub(rollout_suffix.len());
    let mut additional_context_state = None;
    let mut repository_sources = None;
    let mut recovery_marker_retained = false;
    let mut reasoning = ReasoningReplay::default();
    for (offset, item) in rollout_suffix.iter().enumerate() {
        let index = rollout_suffix_start + offset;
        if replay.discarded_history_effect_indexes.contains(&index) {
            // Discarded effects include the rollback marker. Never carry a
            // pending attempt or delayed receipt across a removed segment.
            reasoning.end_turn();
            continue;
        }
        // Recovery can also write the visible item first. A late raw
        // partner is not part of any segment discarded by reverse replay.
        if instruction_turn.is_late_projection(index, item) {
            continue;
        }
        // Missing records can hide an intervening attempt or rollback.
        if reconstruction_notice.is_none() {
            if instruction_starts.contains(&index)
                && !matches!(item, RolloutItem::EventMsg(EventMsg::TurnStarted(_)))
            {
                reasoning.end_turn();
            }
            reasoning.observe(item, history.raw_items().len());
        }
        match item {
            RolloutItem::ReasoningGeneration(record) => {
                if record.end == history.raw_items().len() {
                    history.note_reasoning_generation(record.clone());
                }
            }
            RolloutItem::AdditionalContextState {
                version,
                state,
                repository_sources: sources,
                ..
            } => {
                additional_context_state = (*version == 1).then_some(state);
                if *version == 1
                    && let Some(sources) = sources
                {
                    repository_sources = Some(sources.clone());
                }
            }
            RolloutItem::ResponseItem(response_item) => {
                if recovery_marker_index == Some(index) {
                    // Fill the resume-only marker after restoring the plan.
                    recovery_marker_retained = true;
                    continue;
                }
                // Durable plan state is replay metadata, not another model
                // message or a second tool result.
                if !crate::plan_store::PlanHistoryReplay::is_record(response_item)
                {
                    let item = successful.mark(crate::stable_context::replayed_system_item(response_item));
                    history.record_items(std::iter::once(item), truncation_policy);
                }
            }
            RolloutItem::InterAgentCommunicationMetadata { .. } => {}
            RolloutItem::Compacted(compacted) => {
                history.replace(replay_checkpoint(&compacted.replacement_history));
            }
            RolloutItem::EventMsg(_)
            | RolloutItem::TurnContext(_)
            | RolloutItem::SamplingBoundary(_)
            | RolloutItem::WorldState(_)
            | RolloutItem::ContextReplay { .. }
            | RolloutItem::SessionDiagnostics(_)
            | RolloutItem::ToolManifest(_)
            | RolloutItem::SessionMeta(_) => {}
        }
    }
    HistoryReplay {
        history,
        reasoning,
        additional_context_state,
        repository_sources,
        recovery_marker_retained,
    }
}
