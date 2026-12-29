//! Owns the versioned assignment record bound to its repository row.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use sqlx::Row;
use sqlx::SqlitePool;

use crate::Assignment;
use crate::AssignmentId;
use crate::AttemptAmendment;
use crate::AttemptId;
use crate::StoreError;
use crate::StoreResult;
use super::persisted_values::decode;
use super::persisted_values::parse_persisted_id;

// Only the current assignment contract participates in recovery and admission.
pub(super) const ASSIGNMENT_RECORD_VERSION: i64 = 2;

pub(super) struct ValidationContext {
    pub(super) assignment: Assignment,
    pub(super) repo_root: PathBuf,
}

pub(super) async fn validation_context(
    pool: &SqlitePool,
    attempt_id: AttemptId,
) -> StoreResult<ValidationContext> {
    let row = sqlx::query(
        "SELECT assignments.body_json, assignments.assignment_id, assignments.root_session_id,
                assignment_repositories.canonical_root,
                assignment_repositories.repository_id, assignment_repositories.workspace_id
         FROM attempts
         JOIN assignments USING (assignment_id)
         JOIN assignment_repositories USING (assignment_id)
         WHERE attempts.attempt_id = ?",
    )
    .bind(attempt_id.to_string())
    .fetch_optional(pool)
    .await?
    .ok_or(StoreError::AttemptNotFound(attempt_id))?;
    let assignment = reconcile_assignment_binding(
        decode_assignment(&row.get::<String, _>("body_json"))?,
        parse_persisted_id(&row.get::<String, _>("assignment_id"), "assignments.assignment_id")?,
        &row.get::<String, _>("root_session_id"),
        row.get("repository_id"),
        row.get("workspace_id"),
    )?;
    Ok(ValidationContext {
        assignment,
        repo_root: PathBuf::from(row.get::<String, _>("canonical_root")),
    })
}

pub(super) async fn assignment_workspace_id_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT workspace_id FROM assignment_repositories WHERE assignment_id = ?",
    )
    .bind(assignment_id.to_string())
    .fetch_optional(&mut **transaction)
    .await?
    .ok_or(StoreError::RepositoryBindingMissing(assignment_id))
}

pub(super) async fn load_assignment_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<Assignment> {
    let row = sqlx::query("SELECT a.root_session_id, a.body_json, ar.repository_id, ar.workspace_id FROM assignments a LEFT JOIN assignment_repositories ar ON ar.assignment_id = a.assignment_id WHERE a.assignment_id = ?")
        .bind(assignment_id.to_string())
        .fetch_optional(&mut **transaction)
        .await?
        .ok_or(StoreError::AssignmentNotFound(assignment_id))?;
    let assignment = decode_assignment(row.get::<String, _>("body_json").as_str())?;
    reconcile_assignment_binding(
        assignment,
        assignment_id,
        row.get::<String, _>("root_session_id").as_str(),
        row.get("repository_id"),
        row.get("workspace_id"),
    )
}

pub(super) fn reconcile_assignment_binding(
    assignment: Assignment,
    assignment_id: AssignmentId,
    root_session_id: &str,
    bound_repository_id: Option<String>,
    bound_workspace_id: Option<String>,
) -> StoreResult<Assignment> {
    if assignment.assignment_id != assignment_id {
        return Err(StoreError::CorruptData(format!(
            "assignment body identity does not match {assignment_id}"
        )));
    }
    if assignment.root_session_id != root_session_id {
        return Err(StoreError::CorruptData(format!(
            "assignment root session does not match {assignment_id}"
        )));
    }
    let Some(bound_repository_id) = bound_repository_id else {
        return Err(StoreError::RepositoryBindingMissing(assignment_id));
    };
    if assignment.repository_id != bound_repository_id || assignment.repository_id.is_empty() {
        return Err(StoreError::CorruptData(format!(
            "assignment repository identity does not match {assignment_id}"
        )));
    }
    let Some(bound_workspace_id) = bound_workspace_id else {
        return Err(StoreError::RepositoryBindingMissing(assignment_id));
    };
    if assignment.workspace_id != bound_workspace_id || assignment.workspace_id.is_empty() {
        return Err(StoreError::CorruptData(format!(
            "assignment workspace identity does not match {assignment_id}"
        )));
    }
    Ok(assignment)
}

pub(super) fn effective_criteria<'a>(
    assignment: &'a Assignment,
    amendment: Option<&'a AttemptAmendment>,
) -> std::borrow::Cow<'a, [crate::AcceptanceCriterion]> {
    assignment.effective_criteria(amendment)
}

// The version is storage-only. Keep the assignment in the same JSON object
// so the existing capsule slot and SQL indexes retain their layout.
#[derive(Deserialize, Serialize)]
pub(super) struct StoredAssignment<A> {
    pub(super) assignment_record_version: i64,
    #[serde(flatten)]
    pub(super) assignment: A,
}

pub(super) fn decode_assignment(body: &str) -> StoreResult<Assignment> {
    let stored: StoredAssignment<serde_json::Map<String, serde_json::Value>> = decode(body)?;
    if stored.assignment_record_version != ASSIGNMENT_RECORD_VERSION {
        return Err(StoreError::CorruptData("unsupported assignment record version".into()));
    }
    Ok(serde_json::from_value(serde_json::Value::Object(stored.assignment))?)
}
