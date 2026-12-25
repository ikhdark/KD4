//! Owns copying a ledger with its artifacts to a forked thread.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use codex_tool_artifacts::remint_tool_history_artifact_for_thread;

use crate::tool_history::ArtifactOrigin;
use crate::tool_history::ToolHistoryState;

pub async fn remint_tool_history_state_for_fork(
    codex_home: &std::path::Path,
    source_thread_id: &str,
    target_thread_id: &str,
    mut state: ToolHistoryState,
) -> Result<(ToolHistoryState, usize), String> {
    state.shorten_operation_attempts();
    // The locators name a file of the source thread.
    for attempts in state.operation_attempts.values_mut() {
        attempts.drop_archive_locators();
    }
    let workspace_evidence = state.workspace_evidence;
    let mut code_mode_nested_evidence = state.code_mode_nested_evidence;
    let mut reminted_identities = BTreeSet::<(String, u64, String)>::new();
    let mut reminted_candidates = BTreeMap::new();
    let mut dropped_candidates = 0_usize;
    for (call_id, mut candidate) in state.candidates {
        let identity = (
            candidate.artifact_id.clone(),
            candidate.artifact_bytes,
            candidate.artifact_sha256.clone(),
        );
        if !reminted_identities.contains(&identity) {
            if let Err(err) = remint_tool_history_artifact_for_thread(
                codex_home,
                source_thread_id,
                target_thread_id,
                &identity.0,
                identity.1,
                &identity.2,
            )
            .await
            {
                tracing::warn!(target: "codex_core::tool_history",
                    call_id,
                    source_thread_id,
                    target_thread_id,
                    "failed to remint completed-tool artifact for fork: {err}"
                );
                dropped_candidates = dropped_candidates.saturating_add(1);
                continue;
            }
            reminted_identities.insert(identity);
        }
        candidate.refresh_derived();
        reminted_candidates.insert(call_id, candidate);
    }
    let mut internal_artifact_origins = BTreeMap::new();
    for (id, ArtifactOrigin(call_id, bytes, sha, _)) in state.internal_artifact_origins {
        let identity = (id.clone(), bytes, sha.clone());
        if !reminted_identities.contains(&identity) {
            if let Err(err) = remint_tool_history_artifact_for_thread(
                codex_home,
                source_thread_id,
                target_thread_id,
                &id,
                bytes,
                &sha,
            )
            .await
            {
                tracing::warn!(target: "codex_core::tool_history", %err, "failed to remint internal artifact");
                dropped_candidates += 1;
                for results in code_mode_nested_evidence.values_mut() {
                    results.retain(|_, result| !result.output.contains(&id));
                }
                continue;
            }
            reminted_identities.insert(identity);
        }
        // A fork is a different assignment/consumer, not new acquisition.
        internal_artifact_origins.insert(id, ArtifactOrigin(call_id, bytes, sha, None));
    }
    let recovered_artifacts = state
        .recovered_artifacts
        .into_iter()
        .filter(|(id, coverage)| {
            reminted_identities.contains(&(id.clone(), coverage.bytes, coverage.sha256.clone()))
        })
        .collect();
    let mut reminted_state = ToolHistoryState {
        operation_attempts: state.operation_attempts,
        candidates: reminted_candidates,
        observation_order: state.observation_order,
        untracked_consumption: state.untracked_consumption,
        consumption_turns: state.consumption_turns,
        exposed_representations: state.exposed_representations,
        retired_failure_pins: state.retired_failure_pins,
        recovered_call_ids: state.recovered_call_ids,
        recovered_ranges: state.recovered_ranges,
        recovered_artifacts,
        workspace_evidence,
        code_mode_nested_evidence,
        internal_artifact_origins,
        interrupted_steer_artifacts: state.interrupted_steer_artifacts,
        artifact_directory_members: state.artifact_directory_members,
        artifact_call_ids: BTreeMap::new(),

    };
    reminted_state.rebuild_artifact_index();
    Ok((reminted_state, dropped_candidates))
}
