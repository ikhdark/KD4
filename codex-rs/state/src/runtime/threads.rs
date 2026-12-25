//! Reads one thread's row, with the shared column list.

use super::*;
use crate::ThreadMetadata;
use crate::model::ThreadRow;
use std::sync::LazyLock;

mod git_compatibility_outbox;
mod lifecycle;
mod list_query;
mod patch;
mod rollout;
mod spawn;
mod write;

pub use crate::runtime::threads::git_compatibility_outbox::THREAD_GIT_COMPATIBILITY_RECORD_VERSION;
pub use crate::runtime::threads::git_compatibility_outbox::ThreadGitCompatibilityIntent;
pub use crate::runtime::threads::git_compatibility_outbox::ThreadGitCompatibilityPrepare;
pub use crate::runtime::threads::git_compatibility_outbox::ThreadGitCompatibilityRecord;
pub use patch::ThreadMetadataPatchCommit;
pub use spawn::ThreadSpawnEdgeWriteError;
pub use list_query::ThreadFilterOptions;
pub use write::ExplicitThreadGitFields;
use write::metadata_preview;

// A staged batch must fail on every decode error that a point read would surface.
// Build each fixed statement once, using the same projection as listing and search.
fn thread_by_id_sql(predicate: &'static str) -> String {
    let mut query = QueryBuilder::<Sqlite>::new("");
    push_thread_select_columns(&mut query);
    query.push(", threads.git_explicit_clear_mask FROM threads WHERE threads.id ");
    query.push(predicate);
    query.into_string()
}

fn decode_thread_with_clear_mask(
    row: &sqlx::sqlite::SqliteRow,
) -> anyhow::Result<(ThreadMetadata, i64)> {
    let mask = row.try_get("git_explicit_clear_mask")?;
    let metadata = ThreadRow::try_from_row(row).and_then(ThreadMetadata::try_from)?;
    Ok((metadata, mask))
}

impl StateRuntime {
    pub async fn get_thread(&self, id: ThreadId) -> anyhow::Result<Option<crate::ThreadMetadata>> {
        let mut connection = self.pool.acquire().await?;
        Self::get_thread_on_connection(&mut connection, id).await
    }

    /// Decode metadata as strictly as individual reads before deletion staging.
    /// The caller bounds the batch and may fall back to individual reads if
    /// the batch cannot establish a result in the original staging order.
    pub async fn validate_threads_for_staged_deletion(&self, ids: &[ThreadId]) -> anyhow::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        static QUERY: LazyLock<String> =
            LazyLock::new(|| thread_by_id_sql("IN (SELECT value FROM json_each(?))"));
        sqlx::query(QUERY.as_str())
            .bind(serde_json::to_string(ids)?)
            .fetch_all(self.pool.as_ref())
            .await?
            .iter()
            .try_for_each(|row| decode_thread_with_clear_mask(row).map(drop))
    }

    async fn get_thread_on_connection(
        connection: &mut sqlx::SqliteConnection,
        id: ThreadId,
    ) -> anyhow::Result<Option<crate::ThreadMetadata>> {
        Ok(Self::get_thread_with_clear_mask_on_connection(connection, id)
            .await?
            .map(|(metadata, _)| metadata))
    }

    async fn get_thread_with_clear_mask_on_connection(
        connection: &mut sqlx::SqliteConnection,
        id: ThreadId,
    ) -> anyhow::Result<Option<(crate::ThreadMetadata, i64)>> {
        static QUERY: LazyLock<String> = LazyLock::new(|| thread_by_id_sql("= ?"));
        let row = sqlx::query(QUERY.as_str())
            .bind(id.to_string())
            .fetch_optional(connection)
            .await?;
        row.as_ref().map(decode_thread_with_clear_mask).transpose()
    }

    /// Find a rollout path by thread id using the underlying database.
    pub async fn find_rollout_path_by_id(
        &self,
        id: ThreadId,
        archived_only: Option<bool>,
    ) -> anyhow::Result<Option<PathBuf>> {
        let mut builder =
            QueryBuilder::<Sqlite>::new("SELECT rollout_path FROM threads WHERE id = ");
        builder.push_bind(id.to_string());
        match archived_only {
            Some(true) => {
                builder.push(" AND archived = 1");
            }
            Some(false) => {
                builder.push(" AND archived = 0");
            }
            None => {}
        }
        let row = builder.build().fetch_optional(self.pool.as_ref()).await?;
        Ok(row
            .map(|r| r.try_get::<String, _>("rollout_path"))
            .transpose()?
            .map(PathBuf::from))
    }

    /// Read one thread without separating the absence decision from certification.
    pub async fn get_thread_certified(
        &self,
        id: ThreadId,
    ) -> anyhow::Result<Option<crate::ThreadMetadata>> {
        let mut tx = self.pool.begin().await?;
        Self::ensure_thread_index_coverage_on_reader(&mut tx).await?;
        let metadata = Self::get_thread_on_connection(&mut tx, id).await?;
        tx.commit().await?;
        Ok(metadata)
    }

    /// Read one thread's row under the certificate scoped to that thread, in one
    /// snapshot. `None` establishes nothing, least of all absence: the caller
    /// must then decide through [`Self::get_thread_certified`]. The caller must
    /// first have withdrawn this thread's ownerless publications.
    pub async fn get_thread_certified_alone(
        &self,
        id: ThreadId,
    ) -> anyhow::Result<Option<crate::ThreadMetadata>> {
        let mut tx = self.pool.begin().await?;
        let metadata = if Self::thread_index_covers_thread_on_reader(&mut tx, id).await? {
            Self::get_thread_on_connection(&mut tx, id).await?
        } else {
            None
        };
        tx.commit().await?;
        Ok(metadata)
    }

    /// A request-local no-op observation; callers still use writer-fenced repair
    /// if the path differs. Missing rows are not recreated by this lookup.
    pub async fn thread_rollout_path_matches(&self, id: ThreadId, path: &Path) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar::<_, bool>("SELECT rollout_path = ? FROM threads WHERE id = ?")
            .bind(path.display().to_string()).bind(id.to_string())
            .fetch_optional(self.pool.as_ref()).await?.unwrap_or(false))
    }

    /// Resolve either physical spelling using one full metadata observation.
    pub async fn thread_metadata_for_rollout_path(
        &self,
        path: &Path,
    ) -> anyhow::Result<Option<crate::ThreadMetadata>> {
        let observed = tracing::enabled!(target: "codex_storage_runtime", tracing::Level::TRACE)
            .then(std::time::Instant::now);
        let mut query = QueryBuilder::<Sqlite>::new("");
        push_thread_select_columns(&mut query);
        query.push(" FROM threads WHERE rollout_path IN (");
        let alternate = if path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|name| name.ends_with(".jsonl.zst"))
        {
            path.with_extension("")
        } else {
            path.with_extension("jsonl.zst")
        };
        query.push_bind(path.display().to_string());
        query.push(", ");
        query.push_bind(alternate.display().to_string());
        query.push(") LIMIT 1");
        let row = query.build().fetch_optional(self.pool.as_ref()).await?;
        if let Some(started) = observed {
            tracing::trace!(target: "codex_storage_runtime", stage = "rollout_lookup",
                elapsed_us = started.elapsed().as_micros() as u64, matched = row.is_some());
        }
        row.map(|row| ThreadRow::try_from_row(&row).and_then(ThreadMetadata::try_from))
            .transpose()
    }
}

pub(super) fn push_thread_select_columns(builder: &mut QueryBuilder<Sqlite>) {
    push_thread_select_columns_with_parent(
        builder,
        "(SELECT parent_thread_id FROM thread_spawn_edges WHERE child_thread_id = threads.id)",
    );
}

fn push_thread_select_columns_with_parent(builder: &mut QueryBuilder<Sqlite>, parent: &'static str) {
    builder.push(
        r#"
SELECT
    threads.id,
    threads.session_id,
    threads.forked_from_id,
    threads.rollout_parent_thread_id,
    threads.legacy_name,
    "#,
    );
    builder.push(parent);
    builder.push(
        r#" AS current_parent_thread_id,
    threads.rollout_path,
    threads.created_at_ms AS created_at,
    threads.updated_at_ms AS updated_at,
    threads.recency_at_ms AS recency_at,
    threads.source,
    threads.thread_source,
    threads.agent_nickname,
    threads.agent_role,
    threads.agent_path,
    threads.model_provider,
    threads.model,
    threads.reasoning_effort,
    threads.cwd,
    threads.cli_version,
    threads.title,
    threads.title_is_explicit,
    threads.preview,
    threads.sandbox_policy,
    threads.approval_mode,
    threads.tokens_used,
    threads.first_user_message,
    threads.archived_at,
    threads.project_id,
    threads.git_sha,
    threads.git_branch,
    threads.git_origin_url
"#,
    );
}
