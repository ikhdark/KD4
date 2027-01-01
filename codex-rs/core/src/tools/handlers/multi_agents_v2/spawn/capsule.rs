//! Builds the TaskCapsule for one attempt.

mod inferred;

use std::path::Path;

use crate::context::ContextualUserFragment;
use crate::context::TaskCapsuleFragment;
use codex_agent_task_store::Assignment;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::Attempt;
use codex_agent_task_store::DependencyAdmission;
use codex_agent_task_store::LocalAgentTaskStore;
use codex_agent_task_store::StoreError;
use codex_agent_task_store::TaskCapsuleV1;
use codex_agent_task_store::TaskOverlapWarning;
use codex_context_fragments::ModelContextBudget;

/// Retain the original canonical bytes for pin projection when inferred
/// locators would displace receipt pins or otherwise visible source data.
pub(super) struct PreparedCapsule {
    original: String,
    projected: String,
}

pub(super) async fn construct_and_attach_task_capsule(
    store: &LocalAgentTaskStore,
    repo_root: &Path,
    assignment: &Assignment,
    attempt: &Attempt,
) -> Result<PreparedCapsule, StoreError> {
    // Only writers need a source baseline.
    let source_manifest = if assignment.write_scope.is_empty() {
        None
    } else {
        let (root, scopes) = (repo_root.to_path_buf(), assignment.write_scope.clone());
        let manifest = tokio::task::spawn_blocking(move ||
            codex_agent_task_store::capture_source_manifest(&root, &scopes))
            .await
            .map_err(|error| StoreError::CorruptData(error.to_string()))??;
        Some(manifest)
    };
    let mut capsule = TaskCapsuleV1 {
        schema_version: 1,
        assignment_id: assignment.assignment_id,
        attempt_id: attempt.attempt_id,
        assignment_kind: assignment.assignment_kind,
        capability_profile: assignment.capability_profile,
        requirements: assignment.acceptance_criteria.clone(),
        objective: assignment.objective.clone(),
        read_scope: assignment.read_scope.clone(),
        write_scope: assignment.write_scope.clone(),
        stop_condition: assignment.stop_condition.clone(),
        dependencies: assignment.dependencies.clone(),
        integration_plan: assignment.integration_plan,
        relevant_handles: Vec::new(),
        workspace_manifest_hash: source_manifest.as_ref().map(|manifest| manifest.sha256.clone()).unwrap_or_default(),
        source_manifest,
        prohibited_changes: assignment.prohibited_changes.clone(),
        required_evidence: assignment.required_evidence.clone(),
        relation: assignment.relation,
    };
    let original = serde_json::to_string(&capsule)?;
    // Decide once, on the contract itself: optional hints must not change it.
    let keep_entries = fits_launch(&original);
    let mut projected = project_payload(&original, keep_entries);
    let rendered = TaskCapsuleFragment::new(projected.clone()).render();
    let mut budget = ModelContextBudget::default();
    if !budget.try_take(&rendered) {
        let entries = capsule.source_manifest.as_ref().map_or(0, |manifest| manifest.entries.len());
        return Err(StoreError::InvalidTaskCapsule(format!(
            "canonical TaskCapsuleV1 exceeds the model context-size policy: {} rendered bytes after launch projection (canonical manifest: {entries} entries; objective {} bytes, {} criteria, {} scopes).",
            rendered.len(),
            capsule.objective.len(),
            capsule.requirements.len(),
            capsule.read_scope.len() + capsule.write_scope.len(),
        )));
    }
    // Hints consume only spare launch bytes. They cannot force compaction
    // of an otherwise visible manifest or change the diagnostic baseline.
    for handle in inferred::file_handles(repo_root, &capsule).await {
        let separator = usize::from(!capsule.relevant_handles.is_empty());
        if budget.try_take_bytes(serde_json::to_string(&handle)?.len() + separator) {
            capsule.relevant_handles.push(handle);
        }
    }
    let canonical = if capsule.relevant_handles.is_empty() {
        original.clone()
    } else {
        let enriched = serde_json::to_string(&capsule)?;
        projected = project_payload(&enriched, keep_entries);
        enriched
    };
    store
        .attach_task_capsule(assignment.assignment_id, attempt.attempt_id, canonical)
        .await?;
    Ok(PreparedCapsule { original, projected })
}

pub(super) fn model_capsule_payload(capsule: PreparedCapsule) -> String {
    capsule.projected
}

/// The launch copy of a canonical capsule, which itself stays complete. Only the
/// host compares content hashes, so a manifest entry keeps its path and, for a
/// file that did not exist yet, `existed`. Without `keep_entries` they are
/// dropped and counted: a manifest too large for the launch says little that its
/// recursive scope does not. Never drop contract scopes, dependency pins or the
/// manifest digest.
fn project_payload(payload: &str, keep_entries: bool) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(payload) else {
        return payload.to_owned();
    };
    let Some(manifest) = value.get_mut("source_manifest").and_then(serde_json::Value::as_object_mut) else {
        return payload.to_owned();
    };
    manifest.remove("unhashed");
    let Some(entries) = manifest.get_mut("entries").and_then(serde_json::Value::as_array_mut) else {
        return payload.to_owned();
    };
    if keep_entries {
        for entry in entries.iter_mut().filter_map(serde_json::Value::as_object_mut) {
            entry.retain(|key, value| key == "path" || (key == "existed" && value.as_bool() == Some(false)));
        }
    } else {
        let omitted = entries.len();
        entries.clear();
        if omitted != 0 {
            manifest.insert("entries_omitted".to_string(), omitted.into());
        }
    }
    value.to_string()
}

/// Enrich only the child launch context. Do not change the immutable V1
/// contract or reject a previously admissible capsule to fit optional hints.
pub(super) fn capsule_with_launch_pins(
    capsule: &PreparedCapsule,
    admissions: &[DependencyAdmission],
) -> Option<String> {
    #[derive(serde::Serialize)]
    struct ReceiptPin<'a> {
        assignment_id: AssignmentId,
        attempt_id: codex_agent_task_store::AttemptId,
        receipt_sha256: &'a str,
    }

    if admissions.is_empty() {
        return None;
    }
    let pins = admissions
        .iter()
        .map(|admission| ReceiptPin {
            assignment_id: admission.assignment_id,
            attempt_id: admission.attempt_id,
            receipt_sha256: &admission.receipt_sha256,
        })
        .collect::<Vec<_>>();
    let pins = serde_json::to_string(&pins).ok()?;
    let append = |payload: &str| {
        payload.strip_suffix('}').map(|prefix| format!(r#"{prefix},"dependency_receipt_pins":{pins}}}"#))
    };
    // Retry compaction only on the original, which has no inferred locators.
    launch_if_fits(append(&capsule.projected)?)
        .or_else(|| {
            let pinned = append(&capsule.original)?;
            [true, false].into_iter().find_map(|keep_entries| launch_if_fits(project_payload(&pinned, keep_entries)))
        })
}

fn launch_if_fits(launch: String) -> Option<String> {
    fits_launch(&launch).then_some(launch)
}

fn fits_launch(launch: &str) -> bool {
    ModelContextBudget::default().try_take(&TaskCapsuleFragment::new(launch.to_owned()).render())
}

/// The first version that fits beside the contract. Nothing of the contract gives way to it.
pub(super) fn with_related_work(payload: String, name: &str, versions: &[serde_json::Value]) -> String {
    let fitting = versions.iter().find_map(|version| {
        launch_if_fits(format!(r#"{},"{name}":{version}}}"#, payload.strip_suffix('}')?))
    });
    fitting.unwrap_or(payload)
}

/// These are the store's same-workspace advisories, not dependency edges.
/// Keep them out of the immutable V1 contract.
pub(super) fn with_overlap_warnings(payload: String, warnings: &[TaskOverlapWarning]) -> String {
    if !warnings.is_empty()
        && let Some(prefix) = payload.strip_suffix('}')
        && let Ok(warnings) = serde_json::to_string(warnings)
        && let Some(launch) = launch_if_fits(format!(r#"{prefix},"overlap_warnings":{warnings}}}"#))
    {
        return launch;
    }
    payload
}
