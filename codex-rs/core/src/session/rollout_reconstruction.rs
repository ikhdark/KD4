//! The reconstruction result and the order in which its parts are replayed.

use super::*;
use crate::context::world_state::WorldStateSnapshot;
use codex_conversation::plan_store::RestoredPlanLineage;
use codex_protocol::plan_tool::UpdatePlanArgs;
use std::collections::HashMap;
use uuid::Uuid;

mod history_replay;
mod output_success;
mod plan_replay;
mod process_invalidation;
mod reasoning;
mod reverse_replay;
mod source_index;
mod tool_recovery;
mod window_baseline;
mod world_state_replay;

pub(super) use process_invalidation::historical_process_ids;
pub(super) use process_invalidation::unified_exec_resume_invalidation;
pub(crate) use process_invalidation::is_unified_exec_resume_invalidation;
pub(super) use tool_recovery::*;
pub(crate) use plan_replay::is_plan_reconstruction_notice;
use history_replay::HistoryReplay;
use history_replay::replay_history;
use plan_replay::append_plan_gap_notice;
use plan_replay::replay_plan;
use reverse_replay::FinalizedReplayState;
use reverse_replay::ReconstructedWindow;
use reverse_replay::TurnReferenceContextItem;
use reverse_replay::reconstructed_window_from_session_context_window;
use reverse_replay::replay_in_reverse;
use source_index::SourceIndex;
use world_state_replay::replay_world_state;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

// Return value of `Session::reconstruct_history_from_rollout`, bundling the rebuilt history with
// the resume/fork hydration metadata derived from the same replay.
#[derive(Debug)]
pub(super) struct RolloutReconstruction {
    pub(super) history: Vec<ResponseItem>,
    /// Notices this rebuild added to `history` that no record holds yet.
    pub(super) unrecorded_notices: Vec<ResponseItem>,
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
    /// Input of the current window's first metered request.
    pub(super) window_first_input: Option<crate::state::FirstRequestInput>,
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
        let source_index = SourceIndex::scan(rollout_items);
        let replay = replay_in_reverse(rollout_items, &source_index);
        let rollout_suffix = replay.surviving_suffix(rollout_items);
        let HistoryReplay {
            history,
            reasoning,
            additional_context_state,
            repository_sources,
            recovery_marker_retained,
        } = replay_history(
            rollout_items,
            &source_index,
            &replay,
            reconstruction_notice,
            truncation_policy,
            recovery_marker.as_ref().map(|(source, _)| *source),
        );
        let FinalizedReplayState {
            mut plan,
            discarded_history_effect_indexes,
            previous_turn_settings,
            reference_context_item,
            world_state_replay,
            window,
            ..
        } = replay;

        let reference_context_item = match reference_context_item {
            TurnReferenceContextItem::NeverSet | TurnReferenceContextItem::Cleared => None,
            TurnReferenceContextItem::Latest(turn_reference_context_item) => {
                Some(*turn_reference_context_item)
            }
        };

        let world_state_baseline = replay_world_state(world_state_replay);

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
        let plan_lineage = replay_plan(
            rollout_items,
            &source_index,
            &discarded_history_effect_indexes,
            &mut plan,
        );
        let unrecorded_notices =
            append_plan_gap_notice(&mut history, source_index.review_marker_gap, plan_lineage.as_ref())
                .into_iter().collect();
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
            unrecorded_notices,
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
            window_first_input: window_baseline::first_observed_input(rollout_suffix),
        }
    }
}
