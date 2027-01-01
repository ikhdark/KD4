//! Admits an assignment that builds on another attempt, and reads the reviews of an attempt.
use super::*;
use crate::AssignmentRelation;
use crate::AttemptRef;
use crate::AttemptReview;
use crate::ReviewTally;

const TARGET_OF_ANOTHER_TEAM: &str = "the named task belongs to another root session";
const TARGET_IN_ANOTHER_REPOSITORY: &str = "the named task belongs to a different repository";
const TARGET_NOT_ENDED: &str = "the named task has not ended";
const TARGET_ATTEMPT_REPLACED: &str = "the named task has a newer attempt";

fn already_taken_over(target: AssignmentId, by: &str) -> String {
    format!("assignment {target} was already taken over by {by}; continue with that worker")
}

/// Whether the target may still be at work when the relation is checked.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum TargetState {
    Ended,
    /// For a check before the target is stopped.
    EndedOrActive,
}

/// Decided in the admission transaction, so that two spawns cannot take over the same work.
pub(super) async fn validate_relation_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    candidate: &Assignment,
    expected: TargetState,
) -> StoreResult<()> {
    let Some(relation) = candidate.relation else { return Ok(()) };
    let refuse = |detail: &str| Err(StoreError::InvalidAssignment(detail.to_string()));
    let AttemptRef { assignment_id, attempt_id } = relation.target();
    let target = load_assignment_tx(transaction, assignment_id).await?;
    if target.root_session_id != candidate.root_session_id {
        return refuse(TARGET_OF_ANOTHER_TEAM);
    }
    if target.repository_id != candidate.repository_id {
        return refuse(TARGET_IN_ANOTHER_REPOSITORY);
    }
    let current = load_current_attempt_tx(transaction, assignment_id).await?;
    if current.attempt_id != attempt_id {
        return refuse(TARGET_ATTEMPT_REPLACED);
    }
    if expected == TargetState::Ended && !current.state.is_terminal() {
        return refuse(TARGET_NOT_ENDED);
    }
    if relation.is_review() {
        return Ok(());
    }
    require_no_successor_tx(transaction, &target, &current).await
}

/// One task has one worker at a time. A completed task left nothing to continue, so any number
/// of assignments can build on it.
pub(super) async fn require_no_successor_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    current: &Attempt,
) -> StoreResult<()> {
    if current.state != AttemptState::Completed
        && let Some((_, path)) = successor_tx(transaction, assignment).await?
    {
        return Err(StoreError::InvalidAssignment(already_taken_over(assignment.assignment_id, &path)));
    }
    Ok(())
}

/// Who holds the work of `assignment` now: the one of its direct and indirect successors that
/// is at work or has completed. Those that stopped short hold nothing.
async fn successor_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
) -> StoreResult<Option<(AssignmentId, String)>> {
    let mut pending = vec![assignment.assignment_id];
    let mut seen = HashSet::new();
    while let Some(predecessor) = pending.pop() {
        if !seen.insert(predecessor) {
            continue;
        }
        let successors = related_tx(
            transaction, &assignment.root_session_id, predecessor, "$.relation.takes_over.assignment_id",
        ).await?;
        for (successor, path) in successors {
            let attempt = load_current_attempt_tx(transaction, successor).await?;
            if matches!(attempt.state, AttemptState::Active | AttemptState::Completed) {
                return Ok(Some((successor, path)));
            }
            pending.push(successor);
        }
    }
    Ok(None)
}

/// Assignments of the same root whose relation names `target`, in the order of their admission.
async fn related_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    root_session_id: &str,
    target: AssignmentId,
    pointer: &str,
) -> StoreResult<Vec<(AssignmentId, String)>> {
    let rows = sqlx::query(
        "SELECT a.assignment_id, b.agent_path FROM assignments a
         LEFT JOIN agent_task_bindings b USING (assignment_id)
         WHERE a.root_session_id = ? AND json_extract(a.body_json, ?) = ?
         ORDER BY a.rowid",
    )
    .bind(root_session_id)
    .bind(pointer)
    .bind(target.to_string())
    .fetch_all(&mut **transaction)
    .await?;
    rows.into_iter().map(|row| {
        let id = row.get::<String, _>("assignment_id");
        let path = row.get::<Option<String>, _>("agent_path").unwrap_or_else(|| id.clone());
        Ok((parse_persisted_id(&id, "assignments.assignment_id")?, path))
    }).collect()
}

impl LocalAgentTaskStore {
    /// The reviews of this exact attempt. A correction starts without any.
    pub async fn review_tally(&self, target: AttemptRef) -> StoreResult<Option<ReviewTally>> {
        let mut transaction = self.pool.begin().await?;
        let assignment = load_assignment_tx(&mut transaction, target.assignment_id).await?;
        let mut reviews = Vec::new();
        for (reviewer, path) in related_tx(
            &mut transaction, &assignment.root_session_id, target.assignment_id, "$.relation.reviews.assignment_id",
        ).await? {
            let review = load_assignment_tx(&mut transaction, reviewer).await?;
            if review.relation != Some(AssignmentRelation::Reviews(target)) {
                continue;
            }
            let attempt = load_current_attempt_tx(&mut transaction, reviewer).await?;
            let verdicts = load_receipt_tx(&mut transaction, &attempt).await?
                .filter(|(receipt, _)| receipt.status.is_success())
                .map(|(receipt, _)| receipt.criterion_results.into_iter()
                    .map(|row| (row.criterion_id, row.status)).collect())
                .unwrap_or_default();
            reviews.push(AttemptReview {
                reviewer: path, assignment_id: reviewer, state: attempt.state, verdicts,
            });
        }
        transaction.rollback().await?;
        Ok(ReviewTally::count(target.attempt_id, reviews))
    }

    /// The worker that now holds the work of an assignment that ended unfinished.
    pub async fn successor_of(&self, assignment_id: AssignmentId) -> StoreResult<Option<AssignmentId>> {
        let mut transaction = self.pool.begin().await?;
        let assignment = load_assignment_tx(&mut transaction, assignment_id).await?;
        let successor = successor_tx(&mut transaction, &assignment).await?;
        transaction.rollback().await?;
        Ok(successor.map(|(successor, _)| successor))
    }

    /// Reports what admission would refuse about the workers that `draft` names, and changes
    /// nothing. The worker it takes over may still be running; admission decides again.
    pub async fn refuse_inadmissible_references(&self, repo_root: &Path, draft: AssignmentDraft) -> StoreResult<()> {
        let root = repo_root.to_path_buf();
        let candidate = tokio::task::spawn_blocking(move || draft.normalize(&root)).await
            .map_err(|error| StoreError::CorruptData(format!("assignment normalization task failed: {error}")))??;
        let mut transaction = self.pool.begin().await?;
        validate_dependencies_tx(&mut transaction, &candidate, &mut false).await?;
        validate_relation_tx(&mut transaction, &candidate, TargetState::EndedOrActive).await?;
        transaction.rollback().await?;
        Ok(())
    }

    /// The checkout an assignment was admitted in.
    pub async fn assignment_checkout(&self, assignment_id: AssignmentId) -> StoreResult<PathBuf> {
        sqlx::query_scalar::<_, String>(
            "SELECT canonical_root FROM assignment_repositories WHERE assignment_id = ?",
        )
        .bind(assignment_id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .map(PathBuf::from)
        .ok_or(StoreError::RepositoryBindingMissing(assignment_id))
    }
}
