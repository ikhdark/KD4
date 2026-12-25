//! Owns the workspace_repositories row that maps a checkout to its identity.

use super::super::*;

/// Marks a workspace row whose canonical-root claim was moved aside. The original
/// root follows the row's own workspace ID, so the marker stays unique and recoverable.
const RETIRED_FOLDED_ROOT_PREFIX: &str = "retired-folded-identity:";

// Compatibility metadata for durable task identities, not a workspace scanner.
pub(super) async fn ensure_task_workspace_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    repository: &RepositoryIdentity,
) -> StoreResult<()> {
    let now = Utc::now();
    // Rows written before exact identities hold this root under its case-folded
    // ID, and `canonical_root` is UNIQUE, so the exact row could never be added:
    // every admission in that checkout failed. Move only that historical claim
    // aside; the row and everything referencing its ID stay intact, unmerged.
    let holder = sqlx::query_scalar::<_, String>(
        "SELECT workspace_id FROM workspace_repositories
         WHERE canonical_root = ? AND workspace_id <> ?",
    )
    .bind(&repository.canonical_path)
    .bind(&repository.workspace_id)
    .fetch_optional(&mut **transaction)
    .await?;
    if let Some(holder) = holder {
        if !crate::scope::is_legacy_workspace_id(&repository.canonical_root, &holder) {
            return Err(StoreError::CorruptData(format!(
                "workspace root {} is already bound to another workspace identity",
                repository.canonical_path
            )));
        }
        let retired = sqlx::query(
            "UPDATE workspace_repositories SET canonical_root = ?
             WHERE workspace_id = ? AND canonical_root = ?",
        )
        .bind(format!(
            "{RETIRED_FOLDED_ROOT_PREFIX}{holder}:{}",
            repository.canonical_path
        ))
        .bind(&holder)
        .bind(&repository.canonical_path)
        .execute(&mut **transaction)
        .await?;
        if retired.rows_affected() != 1 {
            return Err(StoreError::CorruptData(
                "legacy workspace root changed during retirement".to_string(),
            ));
        }
        tracing::info!(
            target: LOCAL_TRACE_TARGET,
            legacy_workspace_id = %holder,
            root = %repository.canonical_path,
            "retired a case-folded legacy workspace root claim; its history is retained"
        );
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
                "legacy workspace lineage changed during upgrade".to_string(),
            ));
        }
    }
    Ok(())
}
