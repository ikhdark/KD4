//! Bind an independent review to the proposed sources before feedback.
//! The immutable capsule retains the per-path hashes, including local edits.
use super::*;
use crate::RepoScope;
use crate::ReviewCheckpoint;

impl Assignment {
    /// Only a captured candidate needs the workspace comparison lease.
    /// The store still validates capsule identity and coverage at seal.
    pub fn has_review_candidate(&self) -> bool {
        self.independent_review && self.task_capsule.as_deref()
            .and_then(|payload| serde_json::from_str::<crate::TaskCapsuleV1>(payload).ok())
            .and_then(|capsule| capsule.source_manifest)
            .is_some_and(|manifest| !manifest.scopes.is_empty())
    }
}

impl LocalAgentTaskStore {
    pub async fn review_candidate_scopes(&self, assignment: &Assignment) -> StoreResult<Vec<RepoScope>> {
        let mut tx = self.pool.begin().await?;
        let scopes = candidate_scopes_tx(&mut tx, assignment).await?;
        tx.commit().await?;
        Ok(scopes)
    }
}

async fn candidate_scopes_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
) -> StoreResult<Vec<RepoScope>> {
    let mut scopes = assignment.read_scope.clone();
    for id in judged_dependency_targets(assignment) {
        let target = load_assignment_tx(tx, *id).await?;
        // A receipt can be reviewed from a different checkout. Its pinned
        // attempt remains authoritative; never attribute local bytes to it.
        if target.workspace_id == assignment.workspace_id {
            for scope in target.write_scope {
                if let Some(existing) = scopes.iter_mut().find(|s| s.path == scope.path) {
                    existing.recursive |= scope.recursive;
                } else {
                    scopes.push(scope);
                }
            }
        }
    }
    Ok(scopes)
}

pub(super) async fn verify_candidate_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
) -> StoreResult<ReviewCheckpoint> {
    let Some(payload) = assignment.task_capsule.as_deref() else {
        return Ok(ReviewCheckpoint::Unavailable { reason: "no dispatch capsule".into() });
    };
    let capsule: crate::TaskCapsuleV1 = serde_json::from_str(payload)?;
    let Some(before) = capsule.source_manifest else {
        return Ok(ReviewCheckpoint::Unavailable {
            reason: capsule.source_manifest_error.unwrap_or_else(|| "no dispatch manifest".into()),
        });
    };
    // Older capsules recorded optional handles only. Never promote partial
    // coverage (or an empty set of paths) to a matched candidate.
    let scopes = candidate_scopes_tx(tx, assignment).await?;
    if scopes.is_empty() || before.scopes != scopes {
        return Ok(ReviewCheckpoint::Unavailable { reason: "no complete scoped baseline".into() });
    }
    let root: String = sqlx::query_scalar(
        "SELECT canonical_root FROM assignment_repositories WHERE assignment_id = ?",
    )
    .bind(assignment.assignment_id.to_string())
    .fetch_one(&mut **tx)
    .await?;
    let after = tokio::task::spawn_blocking(move || {
        crate::capture_source_manifest(Path::new(&root), &scopes)
    })
    .await
    .map_err(|error| StoreError::CorruptData(error.to_string()))?
    .map_err(|error| StoreError::InvalidScope(format!(
        "cannot recheck the review candidate: {error}; preserve findings in a blocked receipt"
    )))?;
    if before.sha256 != after.sha256 {
        return Err(StoreError::InvalidAssignment(
            "review candidate changed after dispatch; preserve findings in a blocked receipt and return changed coverage to root for fresh review".into(),
        ));
    }
    Ok(ReviewCheckpoint::Matched { sha256: before.sha256, entries: before.entries.len() })
}
