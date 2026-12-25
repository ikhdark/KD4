//! Owns restoring the world state the model was last shown.

use super::super::*;
use super::LOG_TARGET;

/// Takes the surviving records newest-first.
pub(super) fn replay_world_state(mut world_state_replay: Vec<&RolloutItem>) -> Option<WorldStateSnapshot> {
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
                        tracing::warn!(target: LOG_TARGET, %err, "failed to restore world-state snapshot");
                        None
                    }
                };
            }
            RolloutItem::WorldState(world_state) => {
                let Some(baseline) = world_state_baseline.as_mut() else {
                    tracing::warn!(target: LOG_TARGET, "ignored world-state patch without a full snapshot");
                    continue;
                };
                if let Err(err) = baseline.apply_merge_patch(&world_state.state) {
                    tracing::warn!(target: LOG_TARGET, %err, "failed to apply world-state patch");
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
    world_state_baseline
}
