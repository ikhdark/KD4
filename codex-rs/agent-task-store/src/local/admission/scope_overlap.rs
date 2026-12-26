//! Owns the advisory overlap between a candidate's scopes and active assignments of the same root.

use crate::ReadWriteDependency;
use crate::RepoScope;
use crate::TaskOverlapKind;
use crate::scope::ScopeCaseSemantics;
use super::super::*;

// Use the requested scope's pre-observed case rules for every direction, including
// when the requested scope is the reader. Keep one concrete witness per direction.
fn first_scope_overlap<'scope, 'case>(
    existing: &'scope [RepoScope],
    requested: &'scope [RepoScope],
    case: impl Fn(usize) -> &'case [ScopeCaseSemantics],
) -> Option<(&'scope RepoScope, &'scope RepoScope)> {
    for left in existing {
        for (index, right) in requested.iter().enumerate() {
            if scopes_overlap_observed(left, right, case(index)) {
                return Some((left, right));
            }
        }
    }
    None
}

const WRITE_CONFLICT_ACTION: &str = concat!(
    "Run the writers in sequence or have the root integrate their changes. ",
    "For fresh assignments, partition write scopes only if the full work and required evidence remain covered.",
);
const READ_WRITE_DEPENDENCY_ACTION: &str =
    "Coordinate the writers and recheck affected inputs after the other writer's changes.";
const CONTRACT_OVERLAP_ACTION: &str = "Reconcile the shared contract before integrating the changes.";

pub(super) async fn selective_admission_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    scope_case: &CandidateScopeCase,
) -> StoreResult<(AdmissionOverlapSummary, IntegrationPlan)> {
    // Admission and integration planning concern this root's team only.
    // Other sessions in the checkout do not constrain spawning.
    let observed = tracing::enabled!(target: "codex_storage_runtime", tracing::Level::TRACE)
        .then(std::time::Instant::now);
    let rows = sqlx::query(
        "SELECT assignments.body_json, repositories.workspace_id AS bound_workspace_id,
                attempts.attempt_id, attempts.amendment_json,
                bindings.task_name, bindings.agent_path, bindings.thread_id
         FROM assignments
         JOIN assignment_repositories repositories USING (assignment_id)
         JOIN attempts ON attempts.assignment_id = assignments.assignment_id
         LEFT JOIN agent_task_bindings bindings ON bindings.assignment_id = assignments.assignment_id
         WHERE repositories.repository_id = ?
           AND assignments.root_session_id = ?
           AND CASE WHEN json_valid(assignments.body_json) THEN json_extract(assignments.body_json, '$.assignment_record_version') = ? ELSE 0 END
           AND attempts.state = ? AND attempts.sealed_at IS NULL
           AND attempts.ordinal = (
               SELECT MAX(current.ordinal)
               FROM attempts current
               WHERE current.assignment_id = assignments.assignment_id
           )
         ORDER BY assignments.assignment_id",
    )
    .bind(&assignment.repository_id)
    .bind(&assignment.root_session_id)
    .bind(ASSIGNMENT_RECORD_VERSION)
    .bind(encode(&AttemptState::Active)?)
    .fetch_all(&mut **transaction)
    .await?;

    if let Some(started) = observed {
        tracing::trace!(target: "codex_storage_runtime", stage = "admission_lookup",
            elapsed_us = started.elapsed().as_micros() as u64, matched_rows = rows.len());
    }

    let mut overlaps = AdmissionOverlapSummary::default();
    let mut integration_plan = IntegrationPlan::SingleWriter;
    let read_case = |index| scope_case.read(index);
    let write_case = |index| scope_case.write(index);
    for row in rows {
        let existing = decode_assignment(row.get::<String, _>("body_json").as_str())?;
        if first_scope_overlap(&existing.read_scope, &assignment.read_scope, read_case).is_some() {
            overlaps.benign_read_overlap_count =
                overlaps.benign_read_overlap_count.saturating_add(1);
        }
        // Only a candidate that writes can conflict with a writer. A read-only
        // candidate's read overlap is measured but does not produce a warning.
        if existing.write_scope.is_empty() || assignment.write_scope.is_empty() {
            continue;
        }
        let write_overlap =
            first_scope_overlap(&existing.write_scope, &assignment.write_scope, write_case);
        let contract_overlap = existing.contract_claims.iter()
            .any(|claim| assignment.contract_claims.contains(claim));
        // Linked worktrees still need integration for competing outputs, but do
        // not share live writes or inputs. Use the authoritative checkout binding.
        if row.get::<String, _>("bound_workspace_id") != assignment.workspace_id {
            if write_overlap.is_some() || contract_overlap {
                integration_plan = IntegrationPlan::RootOwned;
            }
            continue;
        }

        let existing_write_requested_read =
            first_scope_overlap(&existing.write_scope, &assignment.read_scope, read_case)
                .map(|(write, read)| ReadWriteDependency {
                    write_scope: write.clone(),
                    read_scope: read.clone(),
                });
        let requested_write_existing_read =
            first_scope_overlap(&existing.read_scope, &assignment.write_scope, write_case)
                .map(|(read, write)| ReadWriteDependency {
                    write_scope: write.clone(),
                    read_scope: read.clone(),
                });
        // Keep one advisory per active writer, retaining both dependency
        // directions even when a direct write conflict takes precedence.
        let scope_overlap = write_overlap.is_some()
            || existing_write_requested_read.is_some()
            || requested_write_existing_read.is_some();
        let (kind, next_action) = if write_overlap.is_some() {
            (
                TaskOverlapKind::WriteScopeConflict,
                WRITE_CONFLICT_ACTION,
            )
        } else if scope_overlap {
            (
                TaskOverlapKind::ReadWriteDependency,
                READ_WRITE_DEPENDENCY_ACTION,
            )
        } else if contract_overlap {
            (
                TaskOverlapKind::ContractOverlap,
                CONTRACT_OVERLAP_ACTION,
            )
        } else {
            continue;
        };
        // Advisories assign integration to the root, not a reservation or a launch gate.
        integration_plan = IntegrationPlan::RootOwned;
        let amendment: Option<crate::AttemptAmendment> = row
            .get::<Option<String>, _>("amendment_json")
            .map(|value| decode(&value)).transpose()?.flatten();
        let contract = existing.effective_contract(amendment.as_ref());
        let candidate = assignment.effective_contract(None);
        let normalized = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        let objective_matches = normalized(&contract.objective) == normalized(&candidate.objective);
        let deliverable_overlap = contract.acceptance_criteria.iter().any(|left|
            candidate.acceptance_criteria.iter().any(|right| normalized(&left.text) == normalized(&right.text)))
            || existing.required_evidence.iter().any(|left|
                assignment.required_evidence.iter().any(|right| normalized(left) == normalized(right)));
        let (existing_write_scope, requested_write_scope) = write_overlap
            .map(|(existing, requested)| (existing.clone(), requested.clone()))
            .unzip();
        overlaps.warnings.push(crate::TaskOverlapWarning {
            assignment_id: existing.assignment_id,
            attempt_id: parse_persisted_id(
                &row.get::<String, _>("attempt_id"),
                "attempts.attempt_id",
            )?,
            task_name: row.get("task_name"),
            agent_path: row.get("agent_path"),
            thread_id: row.get("thread_id"),
            kind,
            objective_matches,
            deliverable_overlap,
            contract_overlap,
            scope_overlap,
            existing_write_scope,
            requested_write_scope,
            existing_write_requested_read,
            requested_write_existing_read,
            next_action,
        });
    }
    Ok((overlaps, integration_plan))
}
