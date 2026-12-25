//! The reconstruction result and the order in which its parts are replayed.

use super::*;
use crate::context::world_state::WorldStateSnapshot;
use crate::rollout::instruction_turns::InstructionTurnTracker;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ContentItem;
use codex_conversation::plan_store::RestoredPlanLineage;
use codex_protocol::plan_tool::UpdatePlanArgs;
use std::collections::HashMap;
use std::collections::HashSet;
use uuid::Uuid;

mod plan_replay;
mod process_invalidation;
mod reasoning;
mod reverse_replay;
mod source_index;
mod tool_recovery;
mod window_baseline;

pub(super) use process_invalidation::append_unified_exec_resume_invalidation_with_rollout;
pub(super) use process_invalidation::historical_process_ids;
pub(crate) use process_invalidation::is_unified_exec_resume_invalidation;
pub(super) use tool_recovery::*;
pub(crate) use plan_replay::is_plan_reconstruction_notice;
use plan_replay::PLAN_GAP_ID;
use plan_replay::PLAN_GAP_TEXT;
use reverse_replay::ActiveReplaySegment;
use reverse_replay::FinalizedReplayState;
use reverse_replay::ReconstructedWindow;
use reverse_replay::ReplacementCheckpoint;
use reverse_replay::TurnReferenceContextItem;
use reverse_replay::finalize_active_segment;
use reverse_replay::parse_uuid_v7;
use reverse_replay::reconstructed_window_from_session_context_window;
use reverse_replay::turn_ids_are_compatible;
use source_index::is_validation_checkpoint;

// Return value of `Session::reconstruct_history_from_rollout`, bundling the rebuilt history with
// the resume/fork hydration metadata derived from the same replay.
#[derive(Debug)]
pub(super) struct RolloutReconstruction {
    pub(super) history: Vec<ResponseItem>,
    pub(super) reasoning_generations: Vec<(
        codex_protocol::protocol::ReasoningGenerationItem,
        Option<codex_protocol::protocol::TokenUsage>,
    )>,
    pub(super) reasoning_estimates: HashMap<[u8; 32], codex_protocol::protocol::TokenUsage>,
    pub(super) plan: Option<UpdatePlanArgs>,
    pub(super) plan_lineage: Option<RestoredPlanLineage>,

    pub(super) previous_turn_settings: Option<PreviousTurnSettings>,
    pub(super) reference_context_item: Option<TurnContextItem>,
    pub(super) world_state_baseline: Option<WorldStateSnapshot>,
    pub(super) additional_context: crate::state::AdditionalContextStore,
    pub(super) repository_sources: Option<serde_json::Value>,
    pub(super) window_number: u64,
    pub(super) first_window_id: Option<Uuid>,
    pub(super) previous_window_id: Option<Uuid>,
    pub(super) window_id: Option<Uuid>,
    /// Input tokens of the current window's first metered request.
    pub(super) window_input_tokens: Option<i64>,
}

impl Session {
    pub(super) async fn reconstruct_history_from_rollout(
        &self,
        turn_context: &TurnContext,
        rollout_items: &[RolloutItem],
        recovery_marker: Option<(usize, &mut ResponseItem)>,
    ) -> RolloutReconstruction {
        Self::reconstruct_rollout(
            rollout_items,
            turn_context.model_info.truncation_policy.into(),
            recovery_marker,
        )
    }

    fn reconstruct_rollout(
        rollout_items: &[RolloutItem],
        truncation_policy: codex_utils_output_truncation::TruncationPolicy,
        recovery_marker: Option<(usize, &mut ResponseItem)>,
    ) -> RolloutReconstruction {
        // A loader diagnostic describes gaps in the entire source, including missing
        // rollback markers. It must not acquire the lifecycle of whichever turn was
        // last in that source. A fresh load supersedes a checkpoint's older notice.
        let reconstruction_notice = rollout_items.iter().rev().find_map(|item| match item {
            RolloutItem::ResponseItem(item)
                if codex_rollout::is_rollout_reconstruction_notice(item) =>
            {
                Some(item)
            }
            RolloutItem::Compacted(compacted) => compacted
                .replacement_history
                .iter()
                .rev()
                .find(|item| codex_rollout::is_rollout_reconstruction_notice(item)),
            _ => None,
        });
        // Replay metadata should already match the shape of the future lazy reverse loader, even
        // while history materialization still uses an eager bridge. Scan newest-to-oldest,
        // stopping once a surviving replacement-history checkpoint and the required resume metadata
        // are both known; then replay only the buffered surviving tail forward to preserve exact
        // history semantics.
        let initial_window = rollout_items.iter().find_map(|item| match item {
            RolloutItem::SessionMeta(session_meta) => session_meta
                .meta
                .context_window
                .as_ref()
                .and_then(reconstructed_window_from_session_context_window),
            _ => None,
        });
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

            if !has_plan_history
                && replay.base_replacement_history.is_some()
                && replay.previous_turn_settings.is_some()
                && !matches!(replay.reference_context_item, TurnReferenceContextItem::NeverSet)
                && replay.window.is_some()
                && (replay.plan.is_some() || !has_plan_updates)
            {
                break;
            }
        }

        if let Some(active_segment) = active_segment.take() {
            finalize_active_segment(active_segment, /*is_instruction_turn*/ false, &mut replay);
        }

        let FinalizedReplayState {
            mut plan,
            base_replacement_history,
            discarded_history_effect_indexes,
            previous_turn_settings,
            reference_context_item,
            mut world_state_replay,
            window,
            ..
        } = replay;
        // Only the suffix after the newest surviving checkpoint contributes
        // model history. Without one, replay the complete source.
        let rollout_suffix = base_replacement_history
            .as_ref()
            .map_or(rollout_items, |checkpoint| checkpoint.suffix);
        let mut history = ContextManager::new();
        let replay_checkpoint = |items: &[ResponseItem]| {
            items.iter().map(|item| {
                crate::stable_context::replayed_system_item(item).into_owned()
            }).collect()
        };
        if let Some(checkpoint) = &base_replacement_history {
            history.replace(replay_checkpoint(checkpoint.history));
        }
        // Materialize exact history semantics from the replay-derived suffix. The eventual lazy
        // design should keep this same replay shape, but drive it from a resumable reverse source
        // instead of an eagerly loaded `&[RolloutItem]`.
        let rollout_suffix_start = rollout_items.len().saturating_sub(rollout_suffix.len());
        let mut additional_context_state = None;
        let mut repository_sources = None;
        let mut recovery_marker_retained = false;
        let mut reasoning = reasoning::ReasoningReplay::default();
        for (offset, item) in rollout_suffix.iter().enumerate() {
            let index = rollout_suffix_start + offset;
            if discarded_history_effect_indexes.contains(&index) {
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
                    if recovery_marker.as_ref().is_some_and(|(source, _)| *source == index) {
                        // Fill the resume-only marker after restoring the plan.
                        recovery_marker_retained = true;
                        continue;
                    }
                    // Durable plan state is replay metadata, not another model
                    // message or a second tool result.
                    if !crate::plan_store::PlanHistoryReplay::is_record(response_item)
                    {
                        let item = crate::stable_context::replayed_system_item(response_item);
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

        let reference_context_item = match reference_context_item {
            TurnReferenceContextItem::NeverSet | TurnReferenceContextItem::Cleared => None,
            TurnReferenceContextItem::Latest(turn_reference_context_item) => {
                Some(*turn_reference_context_item)
            }
        };

        // Segments and their contents were collected newest-first; replay the surviving records
        // chronologically so compaction resets and merge patches have their original meaning.
        // These are already rollback-filtered and newest-first. A full
        // snapshot or compaction resets the baseline; older patches/snapshots
        // cannot contribute and need not be decoded and merged only to discard.
        if let Some(reset) = world_state_replay.iter().position(|item| {
            matches!(item, RolloutItem::Compacted(_))
                || matches!(item, RolloutItem::WorldState(state) if state.full)
        }) {
            world_state_replay.truncate(reset + 1);
        }
        world_state_replay.reverse();
        let mut world_state_baseline: Option<WorldStateSnapshot> = None;
        for item in world_state_replay {
            match item {
                RolloutItem::Compacted(_) => world_state_baseline = None,
                RolloutItem::WorldState(world_state) if world_state.full => {
                    world_state_baseline = match serde_json::from_value(world_state.state.clone()) {
                        Ok(snapshot) => Some(snapshot),
                        Err(err) => {
                            tracing::warn!(%err, "failed to restore world-state snapshot");
                            None
                        }
                    };
                }
                RolloutItem::WorldState(world_state) => {
                    let Some(baseline) = world_state_baseline.as_mut() else {
                        tracing::warn!("ignored world-state patch without a full snapshot");
                        continue;
                    };
                    if let Err(err) = baseline.apply_merge_patch(&world_state.state) {
                        tracing::warn!(%err, "failed to apply world-state patch");
                        world_state_baseline = None;
                    }
                }
                RolloutItem::SessionMeta(_)
                | RolloutItem::ToolManifest(_)
                | RolloutItem::ContextReplay { .. }
                | RolloutItem::SessionDiagnostics(_)
                | RolloutItem::SamplingBoundary(_)
                | RolloutItem::ReasoningGeneration(_)
                | RolloutItem::ResponseItem(_)
                | RolloutItem::InterAgentCommunicationMetadata { .. }
                | RolloutItem::TurnContext(_)
                | RolloutItem::AdditionalContextState { .. }
                | RolloutItem::EventMsg(_) => {
                    unreachable!("only world-state replay items are collected")
                }
            }
        }

        let window = window.or(initial_window).unwrap_or(ReconstructedWindow {
            number: 0,
            first_id: None,
            previous_id: None,
            id: None,
        });
        let generations = history.reasoning_generations();
        let reasoning_estimates = reasoning.estimates(&history, &generations);
        let reasoning_generations = generations
            .into_iter()
            .map(|record| {
                let usage = reasoning.usage(&record);
                (record, usage)
            })
            .collect();
        let mut history = history.into_raw_items();
        history.retain(|item| !codex_rollout::is_rollout_reconstruction_notice(item));
        // Both old checkpoints and later appended generations use these positions.
        for item in &mut history {
            crate::stable_context::retire_replayed_instructions(item);
        }
        let recovery_history_index = history.len();
        if let Some(notice) = reconstruction_notice {
            history.push(notice.clone());
        }
        // Reuse rollback ownership for the native plan stream. Compaction
        // replaces model history, not the raw owner ledger. A checkpoint copy
        // cannot donate a missing predecessor to this stream.
        let mut plan_lineage = None;
        let mut native_plan = crate::plan_store::PlanHistoryReplay::default();
        let mut latest_native_plan = None;
        let mut latest_owned_plan_event = None;
        if has_plan_history {
            for (index, item) in rollout_items.iter().enumerate() {
                if discarded_history_effect_indexes.contains(&index)
                    || review_plan_indexes.contains(&index)
                {
                    continue;
                }
                match item {
                    RolloutItem::ResponseItem(response)
                        if crate::plan_store::PlanHistoryReplay::is_record(response) =>
                    {
                        native_plan.observe(response);
                        latest_native_plan = Some(index);
                    }
                    RolloutItem::EventMsg(EventMsg::PlanUpdate(update)) => {
                        // Unlike tool outputs, these events are emitted while
                        // the publication gate still orders their revisions.
                        latest_owned_plan_event = Some((index, update));
                    }
                    _ => {}
                }
            }
        }
        let newer_unmatched_event = latest_native_plan.zip(latest_owned_plan_event)
            .filter(|(durable, (event, update))| event > durable && !native_plan.matches_plan_event(update));
        if let Some((selected, lineage)) = native_plan.finish() {
            if let Some((_, (_, update))) = newer_unmatched_event {
                plan = Some(update.clone());
                plan_lineage = Some(RestoredPlanLineage::with_gap(plan.as_ref(), None));
            } else if let Some(selected) = selected {
                plan = Some(selected);
                plan_lineage = Some(lineage);
            } else {
                // A malformed record cannot supply authority for the checklist.
                plan_lineage = Some(RestoredPlanLineage::with_gap(plan.as_ref(), None));
            }
        }
        // Compaction preserves integrity notices verbatim, including their IDs.
        // Reuse only our exact notice; a similar user message cannot suppress it.
        if (review_marker_gap || plan_lineage.as_ref().is_some_and(|lineage| !lineage.is_complete()))
            && !history.iter().any(|item| {
                is_plan_reconstruction_notice(item)
                    && matches!(item, ResponseItem::Message { content, .. }
                        if matches!(content.as_slice(), [ContentItem::InputText { text }] if text == PLAN_GAP_TEXT))
            })
        {
            history.push(ResponseItem::Message {
                id: Some(codex_protocol::ResponseItemId::new(PLAN_GAP_ID)),
                role: "developer".into(),
                content: vec![ContentItem::InputText { text: PLAN_GAP_TEXT.into() }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            });
        }
        if recovery_marker_retained && let Some((_, marker)) = recovery_marker {
            crate::context::append_replayed_work(
                marker,
                &history[..recovery_history_index],
                plan.as_ref(),
            );
            history.insert(recovery_history_index, marker.clone());
        }
        let additional_context = additional_context_state
            .and_then(|state| crate::state::AdditionalContextStore::restore(state, &history))
            .unwrap_or_default();
        RolloutReconstruction {
            history,
            reasoning_generations,
            reasoning_estimates,
            plan,
            plan_lineage,

            previous_turn_settings,
            reference_context_item,
            world_state_baseline,
            additional_context,
            repository_sources,
            window_number: window.number,
            first_window_id: window.first_id,
            previous_window_id: window.previous_id,
            window_id: window.id,
            window_input_tokens: window_baseline::first_observed_input(rollout_suffix),
        }
    }
}
