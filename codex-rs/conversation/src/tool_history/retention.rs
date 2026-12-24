//! Retain reachable history, validate replacement references and remint fork artifacts.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use codex_protocol::models::ResponseItem;
use codex_tool_artifacts::remint_tool_history_artifact_for_thread;

use super::ArtifactOrigin;
use super::ToolHistoryState;
use super::operation_archive;
use super::output_call_id;

#[derive(Clone, Copy)]
pub(super) enum DirectoryKind {
    Pins,
    InterruptedInput,
}

impl DirectoryKind {
    pub(super) fn for_source(source: &str) -> Option<Self> {
        match source {
            "artifact_directory" | "additional_context_directory" => Some(Self::Pins),
            "interrupted_input" => Some(Self::InterruptedInput),
            _ => None,
        }
    }

    pub(super) fn for_origin(origin: &str) -> Option<Self> {
        Self::for_source(origin.strip_prefix("context:")?)
    }
}

// Only follow the host's recovery envelope, never arbitrary IDs in the
// interrupted user's prompt. A collision can suffix the reserved key.
pub(super) fn interrupted_input_members(context: &serde_json::Value) -> BTreeSet<String> {
    context.as_object().into_iter().flatten().filter_map(|(key, entry)| {
        if !key.starts_with("__codex_additional_context_recovery__") {
            return None;
        }
        let notice = entry["value"].as_str()?.strip_prefix("INCOMPLETE INLINE CONTEXT:")?;
        let reference = serde_json::from_str::<serde_json::Value>(&notice[notice.find('{')?..]).ok()?;
        reference["artifact_id"].as_str().map(str::to_owned)
    }).collect()
}

impl ToolHistoryState {
    /// Retired steering is archived on a UI lifecycle item, not in the
    /// sampling history. Rebuild its reachability only from the selected
    /// rollout, so a truncated fork cannot inherit unrelated input archives.
    pub fn pin_interrupted_steer_artifacts<'a>(
        &mut self,
        notices: impl IntoIterator<Item = &'a str>,
    ) {
        for id in self.internal_artifact_references(notices) {
            if let Some(ArtifactOrigin(source, _, _, _)) = self.internal_artifact_origins.get(&id)
                && source == "context:interrupted_input"
            {
                self.interrupted_steer_artifacts.insert(id);
            }
        }
    }

    /// Pending prompts also live outside the model history. These roots
    /// must survive pre-input compaction and cold installation before the
    /// receipt can be archived. Like UI roots they are not inherited by forks.
    pub fn pin_pending_context_sources<'a>(&mut self, payloads: impl IntoIterator<Item = &'a str>) {
        for id in self.internal_artifact_references(payloads) {
            if self.internal_artifact_origins.get(&id).is_some_and(|origin| {
                matches!(origin.0.as_str(), "context:additional_context" | "context:additional_context_directory")
            }) {
                self.interrupted_steer_artifacts.insert(id);
            }
        }
    }

    /// Ledger custody is not permission to expose a pending (or rejected)
    /// prompt through the compactor's overflow directory. Its source must
    /// first become reachable through recorded history or a UI archive.
    pub fn for_artifact_directory(&self, items: &[ResponseItem]) -> Self {
        let mut retained = self.clone();
        retained.interrupted_steer_artifacts.retain(|id| {
            self.internal_artifact_origins.get(id).is_some_and(|origin| origin.0 == "context:interrupted_input")
        });
        retained.retain_for_history(items);
        retained
    }

    pub fn retain_for_history(&mut self, items: &[ResponseItem]) {
        let serialized = if self.internal_artifact_origins.is_empty() {
            String::new()
        } else {
            serde_json::to_string(items).unwrap_or_default()
        };
        let references = self.internal_artifact_references([serialized.as_str()]);
        // Include UI-only recovery roots in the same transitive closure.
        let mut artifacts = references.clone();
        artifacts.extend(self.interrupted_steer_artifacts.iter().cloned());
        let mut pending = artifacts.iter().cloned().collect::<Vec<_>>();
        while let Some(id) = pending.pop() {
            if self.internal_artifact_origins.get(&id).is_some_and(
                |ArtifactOrigin(source, _, _, _)| DirectoryKind::for_origin(source).is_some(),
            ) && !self.artifact_directory_members.contains_key(&id)
            {
                return;
            }
            for member in self
                .artifact_directory_members
                .get(&id)
                .into_iter()
                .flatten()
            {
                if self.internal_artifact_origins.get(&id).is_some_and(|origin| origin.0 == "context:interrupted_input")
                    && !self.internal_artifact_origins.get(member).is_some_and(|origin| {
                        matches!(origin.0.as_str(), "context:additional_context" | "context:additional_context_directory")
                    })
                {
                    continue;
                }
                if artifacts.insert(member.clone()) {
                    pending.push(member.clone());
                }
            }
        }
        let mut live = items
            .iter()
            .filter_map(output_call_id)
            .map(str::to_string)
            .collect::<BTreeSet<_>>();
        for item in items {
            let (ResponseItem::FunctionCall {
                name, arguments, ..
            }
            | ResponseItem::CustomToolCall {
                name,
                input: arguments,
                ..
            }) = item
            else {
                continue;
            };
            if name != "read_tool_output" {
                continue;
            }
            let Some(artifact_id) = read_tool_output_artifact_id(arguments) else {
                continue;
            };
            if let Some(origin_call_id) = self.artifact_call_ids.get(&artifact_id) {
                live.insert(origin_call_id.clone());
            }
        }
        live.extend(
            self.scan_artifact_references(items, false)
                .candidate_positions
                .into_keys(),
        );
        live.extend(
            artifacts
                .iter()
                .filter_map(|id| self.artifact_call_ids.get(id))
                .cloned(),
        );
        live.extend(
            self.candidates
                .values()
                .filter(|candidate| artifacts.contains(&candidate.artifact_id))
                .map(|candidate| candidate.call_id.clone()),
        );
        for (artifact_id, ArtifactOrigin(call_id, _, _, _)) in &self.internal_artifact_origins {
            if references.contains(artifact_id) {
                live.insert(call_id.clone());
            }
        }
        let nested_calls = self
            .code_mode_nested_evidence
            .iter()
            .filter(|(parent, _)| live.contains(*parent))
            .flat_map(|(_, results)| results.keys().cloned())
            .collect::<Vec<_>>();
        live.extend(nested_calls);
        // Host context sources share names (for example context:plan), but a
        // reference to one snapshot must not retain every snapshot of that name.
        let live_calls = &live;
        let nested_references = if self.internal_artifact_origins.is_empty() {
            BTreeSet::new()
        } else {
            let nested_outputs = self
                .code_mode_nested_evidence
                .iter()
                .flat_map(|(parent, results)| {
                    results.iter().filter(move |(call, _)| {
                        live_calls.contains(parent) || live_calls.contains(*call)
                    })
                })
                .map(|(_, result)| result.output.as_str());
            self.internal_artifact_references(nested_outputs)
        };
        self.internal_artifact_origins
            .retain(|id, ArtifactOrigin(call_id, _, _, _)| {
                artifacts.contains(id)
                    || nested_references.contains(id)
                    || (!call_id.starts_with("context:") && live.contains(call_id))
            });
        self.artifact_directory_members
            .retain(|id, _| self.internal_artifact_origins.contains_key(id));
        self.candidates.retain(|call_id, _| live.contains(call_id));
        self.retired_failure_pins.retain(|call_id, _| self.candidates.contains_key(call_id));
        self.observation_order
            .retain(|call_id| live.contains(call_id));
        self.untracked_consumption
            .retain(|call_id, _| live.contains(call_id));
        let live_turns = self
            .candidates
            .values()
            .filter_map(|candidate| candidate.consumed_by_generation.as_ref())
            .chain(self.untracked_consumption.values())
            .map(|generation| generation.turn_id.as_str())
            .collect::<BTreeSet<_>>();
        self.consumption_turns
            .retain(|turn_id| live_turns.contains(turn_id.as_str()));
        self.exposed_representations
            .retain(|call_id, _| live.contains(call_id));
        self.recovered_call_ids
            .retain(|call_id| live.contains(call_id));
        self.recovered_ranges
            .retain(|call_id, _| live.contains(call_id));
        self.workspace_evidence
            .retain(|call_id, _| live.contains(call_id));
        self.code_mode_nested_evidence.retain(|parent, results| {
            if !live.contains(parent) {
                let count = results.len();
                results.retain(|call, _| live.contains(call));
                if results.len() != count
                    && let Some(candidate) = self.candidates.get_mut(parent)
                {
                    candidate.derived.checkpoint_pin.take();
                }
            }
            !results.is_empty()
        });
        self.rebuild_artifact_index();
        self.prune_recovered_artifacts();
    }

    fn retain_retrievable_artifacts(
        &mut self,
        expected: &BTreeMap<String, (u64, String)>,
        live: &BTreeSet<String>,
    ) {
        self.candidates.retain(|_, candidate| {
            let reference = candidate.artifact_reference();
            live.contains(&candidate.artifact_id)
                && expected.get(&candidate.artifact_id) == Some(&reference)
        });
        self.internal_artifact_origins
            .retain(|id, ArtifactOrigin(_, bytes, sha, _)| {
                live.contains(id) && expected.get(id) == Some(&(*bytes, sha.clone()))
            });
        self.artifact_directory_members
            .retain(|id, _| self.internal_artifact_origins.contains_key(id));
        self.rebuild_artifact_index();
        let retrievable_calls = self.artifact_call_ids.values().collect::<BTreeSet<_>>();
        self.recovered_call_ids
            .retain(|call_id| retrievable_calls.contains(call_id));
        self.recovered_ranges
            .retain(|call_id, _| retrievable_calls.contains(call_id));
        self.prune_recovered_artifacts();
    }
}

fn read_tool_output_artifact_id(arguments: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(arguments)
        .ok()
        .and_then(|value| value.get("artifact_id")?.as_str().map(str::to_string))
}

/// Validate the replacement references without removing protections owned by
/// the prior durable ledger. Callers release obsolete protections only after
/// the replacement ledger has committed.
pub async fn prepare_tool_history_state(
    codex_home: &std::path::Path,
    thread_id: &str,
    mut state: ToolHistoryState,
) -> Result<ToolHistoryState, String> {
    let expected = state.artifact_references();
    let live = codex_tool_artifacts::protect_retrievable_tool_history_artifacts(
        codex_home,
        thread_id,
        expected.clone(),
    )
    .await?;
    // The verifier excludes only definitively invalid references. Temporary
    // verification/protection failures return above, preserving the committed
    // ledger and pins; an expired receipt must not block healthy siblings.
    state.retain_retrievable_artifacts(&expected, &live);
    Ok(state)
}

pub async fn remint_tool_history_state_for_fork(
    codex_home: &std::path::Path,
    source_thread_id: &str,
    target_thread_id: &str,
    mut state: ToolHistoryState,
) -> Result<(ToolHistoryState, usize), String> {
    state = operation_archive::copy_operation_attempt_archive(
        codex_home, source_thread_id, target_thread_id, state,
    ).await?;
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
