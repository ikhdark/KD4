//! Owns the workspace_repositories row that maps a checkout to its identity.

use super::super::*;

// Ties durable task identities to their checkout; not a workspace scanner.
pub(super) async fn ensure_task_workspace_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    repository: &RepositoryIdentity,
) -> StoreResult<()> {
    let now = Utc::now();
    // `canonical_root` is UNIQUE. Name the conflict instead of failing on the constraint.
    let bound_elsewhere = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM workspace_repositories
         WHERE canonical_root = ? AND workspace_id <> ?)",
    )
    .bind(&repository.canonical_path)
    .bind(&repository.workspace_id)
    .fetch_one(&mut **transaction)
    .await?;
    if bound_elsewhere {
        return Err(StoreError::CorruptData(format!(
            "workspace root {} is already bound to another workspace identity",
            repository.canonical_path
        )));
    }
    sqlx::query(
        "INSERT INTO workspace_repositories (
            workspace_id, repository_id, canonical_root, updated_at
         ) VALUES (?, ?, ?, ?)
         ON CONFLICT(workspace_id) DO NOTHING",
    )
    .bind(&repository.workspace_id)
    .bind(&repository.id)
    .bind(&repository.canonical_path)
    .bind(encode(&now)?)
    .execute(&mut **transaction)
    .await?;
    let row = sqlx::query(
        "SELECT repository_id, canonical_root FROM workspace_repositories WHERE workspace_id = ?",
    )
    .bind(&repository.workspace_id)
    .fetch_one(&mut **transaction)
    .await?;
    let stored_repository_id = row.get::<String, _>("repository_id");
    if !crate::scope::filesystem_paths_equal(
        &row.get::<String, _>("canonical_root"),
        &repository.canonical_path,
    ) {
        return Err(StoreError::CorruptData(
            "workspace identity resolved to a different repository root".to_string(),
        ));
    }
    if stored_repository_id != repository.id {
        // A folder that became a Git repository keeps its row and gains the lineage.
        if stored_repository_id != repository.workspace_id {
            return Err(StoreError::CorruptData(
                "workspace identity resolved to a different repository lineage".to_string(),
            ));
        }
        let updated = sqlx::query(
            "UPDATE workspace_repositories SET repository_id = ?, updated_at = ?
             WHERE workspace_id = ? AND repository_id = ?",
        )
        .bind(&repository.id)
        .bind(encode(&now)?)
        .bind(&repository.workspace_id)
        .bind(stored_repository_id)
        .execute(&mut **transaction)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(StoreError::CorruptData(
                "workspace lineage changed during its update".to_string(),
            ));
        }
    }
    Ok(())
}
