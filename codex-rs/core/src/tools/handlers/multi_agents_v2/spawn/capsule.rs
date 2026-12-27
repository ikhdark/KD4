//! Builds the TaskCapsule for one attempt.

mod inferred;

use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::Path;

use crate::context::ContextualUserFragment;
use crate::context::TaskCapsuleFragment;
use codex_agent_task_store::Assignment;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::Attempt;
use codex_agent_task_store::DependencyAdmission;
use codex_agent_task_store::LocalAgentTaskStore;
use codex_agent_task_store::RelevantHandle;
use codex_agent_task_store::RepoScope;
use codex_agent_task_store::StoreError;
use codex_agent_task_store::TaskCapsuleHandle;
use codex_agent_task_store::TaskCapsuleV1;
use codex_agent_task_store::TaskOverlapWarning;
use codex_agent_task_store::normalize_repo_path;
use codex_agent_task_store::repo_path_identity_keys;
use codex_context_fragments::ModelContextBudget;

/// Retain the original canonical bytes for pin projection when optional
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
    handles: Vec<RelevantHandle>,
) -> Result<PreparedCapsule, StoreError> {
    let scopes = assignment
        .read_scope
        .iter()
        .chain(&assignment.write_scope)
        .cloned()
        .collect::<Vec<_>>();
    let (normalized_handles, diagnostic_scopes) = normalize_relevant_handles(repo_root, &scopes, handles).await?;

    // Only writers need a complete scope baseline. Investigation handles
    // supply diagnostic identities without expanding read authority.
    let manifest_scopes = if assignment.write_scope.is_empty() {
        diagnostic_scopes
    } else { assignment.write_scope.clone() };
    let manifest_root = repo_root.to_path_buf();
    let capture = tokio::task::spawn_blocking(move ||
        codex_agent_task_store::capture_source_manifest(&manifest_root, &manifest_scopes))
        .await;
    let (source_manifest, source_manifest_error) = match capture {
        Ok(Ok(manifest)) => (Some(manifest), None),
        Ok(Err(StoreError::Io(error))) if assignment.write_scope.is_empty() => (
            None,
            Some(format!("diagnostic source manifest unavailable: {}", error.kind())),
        ),
        Err(error) if assignment.write_scope.is_empty() => (
            None,
            Some(format!("diagnostic source manifest task did not complete: {error}")),
        ),
        Ok(Err(error)) => return Err(error),
        Err(error) => return Err(StoreError::CorruptData(error.to_string())),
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
        risk_hints: assignment.risk_hints.clone(),
        contract_claims: assignment.contract_claims.clone(),
        integration_plan: assignment.integration_plan,
        relevant_handles: normalized_handles,
        workspace_epoch: assignment.start_epoch,
        workspace_manifest_hash: source_manifest.as_ref().map(|manifest| manifest.sha256.clone()).unwrap_or_default(),
        source_manifest,
        source_manifest_error,
        prohibited_changes: assignment.prohibited_changes.clone(),
        required_evidence: assignment.required_evidence.clone(),
    };
    let original = serde_json::to_string(&capsule)?;
    let mut projected = project_payload(original.clone());
    let rendered = TaskCapsuleFragment::new(projected.clone()).render();
    let mut budget = ModelContextBudget::default();
    if !budget.try_take(&rendered) {
        let entries = capsule.source_manifest.as_ref().map_or(0, |manifest| manifest.entries.len());
        return Err(StoreError::InvalidTaskCapsule(format!(
            "canonical TaskCapsuleV1 exceeds the model context-size policy: {} rendered bytes after launch projection (canonical manifest: {entries} entries; objective {} bytes, {} criteria, {} handles, {} scopes).",
            rendered.len(),
            capsule.objective.len(),
            capsule.requirements.len(),
            capsule.relevant_handles.len(),
            capsule.read_scope.len() + capsule.write_scope.len(),
        )));
    }
    // Hints consume only spare launch bytes. They cannot force compaction
    // of an otherwise visible manifest or change the diagnostic baseline.
    let explicit = capsule.relevant_handles.len();
    for handle in inferred::file_handles(repo_root, &capsule).await {
        let separator = usize::from(!capsule.relevant_handles.is_empty());
        if budget.try_take_bytes(serde_json::to_string(&handle)?.len() + separator) {
            capsule.relevant_handles.push(handle);
        }
    }
    let canonical = if capsule.relevant_handles.len() == explicit {
        original.clone()
    } else {
        let enriched = serde_json::to_string(&capsule)?;
        projected = project_payload(enriched.clone());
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

/// Keep the canonical capsule complete. Large recursive write scopes need
/// entry compaction; diagnostic handles can also repeat declared paths.
fn project_payload(payload: String) -> String {
    if ModelContextBudget::default().try_take(&TaskCapsuleFragment::new(payload.clone()).render()) {
        return payload;
    }
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&payload) else {
        return payload;
    };
    let Some(manifest) = value.get_mut("source_manifest").and_then(serde_json::Value::as_object_mut) else {
        return payload;
    };
    let omitted = manifest.get("entries").and_then(serde_json::Value::as_array).map_or(0, Vec::len);
    if omitted != 0 {
        manifest.insert("entries".to_string(), serde_json::Value::Array(Vec::new()));
        manifest.insert("entries_omitted".to_string(), omitted.into());
    }
    // Never drop contract scopes, dependency pins or the manifest digest.
    if value["write_scope"].as_array().is_some_and(Vec::is_empty) {
        let projected = value.to_string();
        if ModelContextBudget::default().try_take(&TaskCapsuleFragment::new(projected.clone()).render()) {
            return projected;
        }
        if let Some(scopes) = value["source_manifest"]["scopes"].as_array() {
            let count = scopes.len();
            value["source_manifest"]["scopes"] = serde_json::Value::Array(Vec::new());
            value["source_manifest"]["scopes_omitted"] = count.into();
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
    // Retry compaction only on the original, never on an already compacted
    // projection: re-projecting it could lose the omitted scope count.
    launch_if_fits(append(&capsule.projected)?)
        .or_else(|| launch_if_fits(project_payload(append(&capsule.original)?)))
}

fn launch_if_fits(launch: String) -> Option<String> {
    let rendered = TaskCapsuleFragment::new(launch.clone()).render();
    ModelContextBudget::default().try_take(&rendered).then_some(launch)
}

/// These are the store's same-workspace advisories, not dependency edges
/// or new contract claims. Keep them out of the immutable V1 contract.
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

/// Normalize relevant handles exactly as a TaskCapsule launch attaches them:
/// covered by the assignment scopes, regular files only, and unique under the
/// store's canonical path identity rather than independent case folding.
async fn normalize_relevant_handles(
    repo_root: &Path,
    scopes: &[RepoScope],
    handles: Vec<RelevantHandle>,
) -> Result<(Vec<TaskCapsuleHandle>, Vec<RepoScope>), StoreError> {
    let mut normalized_handles = Vec::with_capacity(handles.len());
    let mut manifest_paths = HashSet::new();
    let mut diagnostic_scopes = Vec::new();
    let mut file_handles = HashSet::new();
    let mut symbol_handles = HashSet::new();

    let normalization_root = repo_root.to_path_buf();
    let handles = tokio::task::spawn_blocking(move || {
        let handles = handles
            .into_iter()
            .map(|handle| {
                let path = normalize_repo_path(&normalization_root, handle.path())?;
                Ok((handle, path))
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        let paths = handles
            .iter()
            .map(|(_, path)| path.clone())
            .collect::<Vec<_>>();
        let keys = repo_path_identity_keys(&normalization_root, &paths)?;
        Ok::<_, StoreError>(
            handles
                .into_iter()
                .zip(keys)
                .map(|((handle, path), key)| (handle, path, key))
                .collect::<Vec<_>>(),
        )
    })
    .await
    .map_err(|error| {
        StoreError::CorruptData(format!("task capsule handle normalization failed: {error}"))
    })??;
    for (handle, path, path_key) in handles {
        if !scopes.iter().any(|scope| scope.covers_path(&path)) {
            return Err(StoreError::InvalidTaskCapsule(format!(
                "relevant handle {path:?} is outside the assignment read/write scope"
            )));
        }
        let existed = match tokio::fs::metadata(repo_root.join(&path)).await {
            Ok(metadata) if metadata.is_dir() => {
                return Err(StoreError::InvalidTaskCapsule(format!(
                    "relevant handle {path:?} resolves to a directory"
                )));
            }
            Ok(metadata) if !metadata.is_file() => {
                return Err(StoreError::InvalidTaskCapsule(format!(
                    "relevant handle {path:?} is not a regular file"
                )));
            }
            Ok(_) => true,
            Err(error) if error.kind() == ErrorKind::NotFound => false,
            Err(error) => return Err(StoreError::Io(error)),
        };

        if manifest_paths.insert(path_key.clone()) {
            diagnostic_scopes.push(RepoScope { path: path.clone(), recursive: false });
        }
        match handle {
            RelevantHandle::File { .. } => {
                if !file_handles.insert(path_key) {
                    return Err(StoreError::InvalidTaskCapsule(format!(
                        "duplicate file handle for {path:?}"
                    )));
                }
                normalized_handles.push(TaskCapsuleHandle::File {
                    path,
                    existed,
                    content_hash: None,
                });
            }
            RelevantHandle::Symbol { symbol, .. } => {
                let symbol = symbol.trim().to_string();
                if symbol.is_empty() {
                    return Err(StoreError::InvalidTaskCapsule(format!(
                        "symbol handle for {path:?} has an empty locator"
                    )));
                }
                if !symbol_handles.insert((path_key, symbol.clone())) {
                    return Err(StoreError::InvalidTaskCapsule(format!(
                        "duplicate symbol handle for {path:?} and locator {symbol:?}"
                    )));
                }
                normalized_handles.push(TaskCapsuleHandle::Symbol {
                    path,
                    symbol,
                    existed,
                    content_hash: None,
                });
            }
        }
    }
    Ok((normalized_handles, diagnostic_scopes))
}
