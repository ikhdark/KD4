use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::Path;

use super::super::schema::RECEIPT_TEMPLATE_STATUSES;
use crate::context::ContextualUserFragment;
use crate::context::TaskCapsuleFragment;
use codex_agent_task_store::AgentStatusClaim;
use codex_agent_task_store::Assignment;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AssignmentKind;
use codex_agent_task_store::Attempt;
use codex_agent_task_store::CriterionStatus;
use codex_agent_task_store::DependencyAdmission;
use codex_agent_task_store::LocalAgentTaskStore;
use codex_agent_task_store::RelevantHandle;
use codex_agent_task_store::RepoScope;
use codex_agent_task_store::StoreError;
use codex_agent_task_store::TaskCapsuleHandle;
use codex_agent_task_store::TaskCapsuleV1;
use codex_agent_task_store::normalize_repo_path;
use codex_agent_task_store::repo_path_identity_keys;
use codex_context_fragments::ModelContextBudget;
use codex_protocol::agent_execution_guidance as guidance;

pub(super) async fn construct_and_attach_task_capsule(
    store: &LocalAgentTaskStore,
    repo_root: &Path,
    assignment: &Assignment,
    attempt: &Attempt,
    handles: Vec<RelevantHandle>,
) -> Result<String, StoreError> {
    let scopes = assignment
        .read_scope
        .iter()
        .chain(&assignment.write_scope)
        .cloned()
        .collect::<Vec<_>>();
    let normalized_handles = normalize_relevant_handles(repo_root, &scopes, handles).await?;

    // Review the proposed integrated sources, not just optional navigation hints.
    // Ordinary investigation keeps its handle-only diagnostic footprint.
    let manifest_scopes = if assignment.independent_review {
        store.review_candidate_scopes(assignment).await?
    } else if assignment.write_scope.is_empty() {
        normalized_handles.iter().map(|handle| RepoScope { path: match handle {
            TaskCapsuleHandle::File { path, .. } | TaskCapsuleHandle::Symbol { path, .. } => path.clone(),
        }, recursive: false }).collect::<Vec<_>>()
    } else { assignment.write_scope.clone() };
    let manifest_root = repo_root.to_path_buf();
    let capture = tokio::task::spawn_blocking(move ||
        codex_agent_task_store::capture_source_manifest(&manifest_root, &manifest_scopes))
        .await;
    let (source_manifest, source_manifest_error) = match capture {
        Ok(Ok(manifest)) => (Some(manifest), None),
        Ok(Err(StoreError::InvalidScope(reason))) if assignment.independent_review => (
            None,
            Some(format!("review candidate unavailable: {reason}")),
        ),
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
    let capsule = TaskCapsuleV1 {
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
        relation: assignment.relation.clone(),
        integration_plan: assignment.integration_plan,
        relevant_handles: normalized_handles,
        workspace_epoch: assignment.start_epoch,
        workspace_manifest_hash: source_manifest.as_ref().map(|manifest| manifest.sha256.clone()).unwrap_or_default(),
        source_manifest,
        source_manifest_error,
        prohibited_changes: assignment.prohibited_changes.clone(),
        required_evidence: assignment.required_evidence.clone(),
    };
    let canonical_payload = serde_json::to_string(&capsule)?;
    let rendered = TaskCapsuleFragment::new(model_capsule_payload(canonical_payload.clone())).render();
    if !ModelContextBudget::default().try_take(&rendered) {
        let entries = capsule.source_manifest.as_ref().map_or(0, |manifest| manifest.entries.len());
        return Err(StoreError::InvalidTaskCapsule(format!(
            "canonical TaskCapsuleV1 exceeds the model context-size policy: {} bytes remain after omitting its {entries} source manifest entries (objective {} bytes, {} criteria, {} handles, {} scopes); shorten those fields",
            rendered.len(),
            capsule.objective.len(),
            capsule.requirements.len(),
            capsule.relevant_handles.len(),
            capsule.read_scope.len() + capsule.write_scope.len(),
        )));
    }
    store
        .attach_task_capsule(
            assignment.assignment_id,
            attempt.attempt_id,
            canonical_payload.clone(),
        )
        .await?;
    Ok(canonical_payload)
}

/// Keep the canonical capsule complete. Large recursive write scopes need
/// entry compaction; review manifests can also repeat the entire read scope.
pub(super) fn model_capsule_payload(payload: String) -> String {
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
    canonical: &str,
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
    let prefix = canonical.strip_suffix('}')?;
    let launch_payload = model_capsule_payload(format!(r#"{prefix},"dependency_receipt_pins":{pins}}}"#));
    let rendered = TaskCapsuleFragment::new(launch_payload.clone()).render();
    ModelContextBudget::default()
        .try_take(&rendered)
        .then_some(launch_payload)
}

/// Normalize relevant handles exactly as a TaskCapsule launch attaches them:
/// covered by the assignment scopes, regular files only, and unique under the
/// store's canonical path identity rather than independent case folding.
async fn normalize_relevant_handles(
    repo_root: &Path,
    scopes: &[RepoScope],
    handles: Vec<RelevantHandle>,
) -> Result<Vec<TaskCapsuleHandle>, StoreError> {
    let mut normalized_handles = Vec::with_capacity(handles.len());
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
    Ok(normalized_handles)
}

// Select from the admitted contract, never the task name or objective text.
// Independent review can also cover root-owned work without a sealed target.
fn append_assignment_guidance(instructions: &mut String, assignment: &Assignment) {
    instructions.push_str(guidance::ASSIGNMENT_PRIORITIES);
    match assignment.assignment_kind {
        AssignmentKind::ScopedWrite => instructions.push_str(guidance::IMPLEMENTER),
        AssignmentKind::ReadOnly | AssignmentKind::Review => {
            instructions.push_str(guidance::REVIEWER);
            if assignment.independent_review || assignment.assignment_kind == AssignmentKind::Review {
                instructions.push_str(guidance::INDEPENDENT_REVIEW);
            }
        }
    }
}
// Keep receipt instructions in child configuration, not the canonical capsule.
// Select access guidance and its matching receipt example together.
pub(super) fn append_worker_instructions(
    instructions: &mut String,
    assignment: &Assignment,
    attempt: &Attempt,
) {
    if !instructions.is_empty() {
        instructions.push_str("\n\n");
    }
    instructions.push_str(guidance::TYPED_RECEIPT_LIFECYCLE);
    append_assignment_guidance(instructions, assignment);
    let declared_changes = if assignment.write_scope.is_empty() {
        instructions.push_str(guidance::TYPED_READ_ONLY);
        serde_json::json!([])
    } else {
        instructions.push_str(guidance::TYPED_WRITABLE_VALIDATION);
        serde_json::json!([{"path": "<repository-relative path>", "summary": "<change>"}])
    };
    if assignment.relation.is_some() {
        instructions.push_str(guidance::TYPED_RELATION_HANDOFF);
    }
    if !assignment.dependencies.is_empty() {
        instructions.push_str(guidance::TYPED_DEPENDENCY_RECEIPTS);
    }

    // Every typed worker submits a receipt. State the shape once with the
    // admitted criterion IDs to avoid a separate schema lookup.
    let criterion_status = CriterionStatus::ALL.iter().map(|status| status.as_str()).collect::<Vec<_>>().join("|");
    let results = assignment
        .effective_criteria(attempt.amendment.as_ref())
        .iter()
        .map(|criterion| {
            serde_json::json!({
                "criterion_id": criterion.id,
                "status": criterion_status,
                "evidence": "<actual result or locator>",
            })
        })
        .collect::<Vec<_>>();
    let arguments = serde_json::json!({
        "status": RECEIPT_TEMPLATE_STATUSES.map(AgentStatusClaim::as_str).join("|"),
        "summary": "<outcome>",
        "criterion_results": results,
        "declared_changes": declared_changes,
    });
    instructions.push_str(&format!(
        "\n\nBase agent_task/submit_receipt arguments for the contract admitted at spawn; \
         when submitting, use these directly, without printing its description first (replace each placeholder; \
         a correction may add criterion IDs but never removes the original IDs; \
         declared_changes is [] when nothing changed; \
         add blockers, risks or next_action only when they exist; \
         omit validation_call_ids for auto-citation of unambiguous passing inspections on completed or needs_main receipts and current executions on completed receipts only; \
         for other passing native criteria or ambiguous evidence supply criterion_results[].evidence_ref with call_id):\n{arguments}"
    ));
}
