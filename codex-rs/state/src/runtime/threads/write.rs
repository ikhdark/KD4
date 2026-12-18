use super::ExplicitThreadGitFields;
use super::metadata_preview;
use crate::model::datetime_to_epoch_millis;
use crate::model::datetime_to_epoch_seconds;
use crate::model::epoch_millis_to_datetime;
use crate::runtime::StateRuntime;
use chrono::DateTime;
use chrono::Utc;
use codex_protocol::ThreadId;
use sqlx::SqliteConnection;
use std::sync::atomic::AtomicI64;
use std::sync::atomic::Ordering;

impl StateRuntime {
    pub async fn set_thread_preview_if_empty(
        &self,
        thread_id: ThreadId,
        preview: &str,
    ) -> anyhow::Result<bool> {
        let preview = preview.trim();
        if preview.is_empty() {
            return Ok(false);
        }
        let result = sqlx::query(
            r#"
UPDATE threads
SET preview = ?
WHERE id = ? AND preview = ''
            "#,
        )
        .bind(preview)
        .bind(thread_id.to_string())
        .execute(self.pool.as_ref())
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Insert or replace thread metadata directly.
    pub async fn upsert_thread(&self, metadata: &crate::ThreadMetadata) -> anyhow::Result<()> {
        self.upsert_thread_with_timestamps(metadata, /*allocate_timestamps*/ true)
            .await
    }

    pub async fn update_thread_title(
        &self,
        thread_id: ThreadId,
        title: &str,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query("UPDATE threads SET title = ?, title_is_explicit = 1 WHERE id = ?")
            .bind(title)
            .bind(thread_id.to_string())
            .execute(self.pool.as_ref())
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn touch_thread_updated_at(
        &self,
        thread_id: ThreadId,
        updated_at: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let updated_at = self.allocate_thread_updated_at(updated_at)?;
        let result =
            sqlx::query("UPDATE threads SET updated_at = (MAX(?1, updated_at_ms + 1) / 1000 - (MAX(?1, updated_at_ms + 1) % 1000 < 0)), updated_at_ms = MAX(?, updated_at_ms + 1) WHERE id = ?")
                .bind(datetime_to_epoch_millis(updated_at))
                .bind(datetime_to_epoch_millis(updated_at))
                .bind(thread_id.to_string())
                .execute(self.pool.as_ref())
                .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn touch_thread_recency_at(
        &self,
        thread_id: ThreadId,
        recency_at: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let recency_at = self.allocate_thread_recency_at(recency_at)?;
        let mut connection = self.pool.acquire().await?;
        Self::touch_thread_recency_at_on_connection(&mut connection, thread_id, recency_at).await
    }

    pub(super) async fn touch_thread_recency_at_on_connection(
        connection: &mut sqlx::SqliteConnection,
        thread_id: ThreadId,
        recency_at: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let recency_at_millis = datetime_to_epoch_millis(recency_at);
        let result = sqlx::query(
            r#"
UPDATE threads
SET
    recency_at = MAX(?1, recency_at_ms + 1) / 1000 - (MAX(?1, recency_at_ms + 1) % 1000 < 0),
    recency_at_ms = MAX(?1, recency_at_ms + 1)
WHERE id = ?2
            "#,
        )
        .bind(recency_at_millis)
        .bind(thread_id.to_string())
        .execute(connection)
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// Allocate a persisted `updated_at` value for thread-list cursor ordering.
    ///
    /// Live writes get unique monotonic milliseconds. Backfill/repair callers
    /// explicitly use the timestamp-preserving APIs instead of a distance heuristic.
    pub(super) fn allocate_thread_updated_at(
        &self,
        updated_at: DateTime<Utc>,
    ) -> anyhow::Result<DateTime<Utc>> {
        allocate_thread_timestamp(self.thread_updated_at_millis.as_ref(), updated_at)
    }

    pub(super) fn allocate_thread_recency_at(
        &self,
        recency_at: DateTime<Utc>,
    ) -> anyhow::Result<DateTime<Utc>> {
        allocate_thread_timestamp(self.thread_recency_at_millis.as_ref(), recency_at)
    }
}

fn allocate_thread_timestamp(
    high_water_mark: &AtomicI64,
    timestamp: DateTime<Utc>,
) -> anyhow::Result<DateTime<Utc>> {
    let candidate = datetime_to_epoch_millis(timestamp);
    let allocated = loop {
        let current = high_water_mark.load(Ordering::Relaxed);

        // New wall-clock time: advance the process-local high-water mark and use it as-is.
        if candidate > current {
            if high_water_mark
                .compare_exchange(current, candidate, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                break candidate;
            }
            continue;
        }

        let bumped = current.checked_add(1).ok_or_else(|| anyhow::anyhow!("thread timestamp overflow"))?;
        if high_water_mark
            .compare_exchange(current, bumped, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            break bumped;
        }
    };
    epoch_millis_to_datetime(allocated)
}

impl StateRuntime {
    async fn upsert_thread_with_timestamps(
        &self,
        metadata: &crate::ThreadMetadata,
        allocate_timestamps: bool,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let insert = allocate_timestamps
            && !Self::thread_exists_on_writer(&mut tx, metadata.id).await?;
        self.write_thread_on_connection(
            &mut tx,
            metadata,
            allocate_timestamps,
            /*allocate_insert_recency*/ insert,
            None,
        )
        .await?;
        tx.commit().await?;
        self.insert_thread_spawn_edge_from_source_if_absent(metadata.id, metadata.source.as_str())
            .await?;
        Ok(())
    }

    pub(super) async fn thread_exists_on_writer(
        connection: &mut SqliteConnection,
        id: ThreadId,
    ) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM threads WHERE id = ?)")
            .bind(id.to_string())
            .fetch_one(connection)
            .await?)
    }

    pub(super) async fn upsert_thread_on_connection(
        &self,
        connection: &mut sqlx::SqliteConnection,
        metadata: &crate::ThreadMetadata,
        allocate_timestamps: bool,
    ) -> anyhow::Result<()> {
        self.write_thread_on_connection(
            connection,
            metadata,
            allocate_timestamps,
            /*allocate_insert_recency*/ allocate_timestamps,
            None,
        )
            .await
    }

    pub(super) async fn write_thread_on_connection(
        &self,
        connection: &mut sqlx::SqliteConnection,
        metadata: &crate::ThreadMetadata,
        allocate_timestamps: bool,
        allocate_insert_recency: bool,
        patch: Option<(ExplicitThreadGitFields, Option<DateTime<Utc>>)>,
    ) -> anyhow::Result<()> {
        let updated_at = if allocate_timestamps {
            self.allocate_thread_updated_at(metadata.updated_at)?
        } else {
            metadata.updated_at
        };
        let insert_recency_at = if allocate_insert_recency {
            self.allocate_thread_recency_at(metadata.recency_at)?
        } else {
            metadata.recency_at
        };
        let authoritative_patch = patch.is_some();
        let (git_fields, advance_recency_at) = patch.unwrap_or_default();
        let advance_recency_at = advance_recency_at
            .map(|recency| self.allocate_thread_recency_at(recency))
            .transpose()?;
        let preview = metadata_preview(metadata);
        // Observations cannot replace explicit names or clears. A patch owns
        // title/project, and only its named Git fields can release a clear.
        // Keep the row and any requested recency in one authoritative statement.
        sqlx::query(
            r#"
INSERT INTO threads (
    id,
    session_id,
    rollout_path,
    created_at,
    updated_at,
    recency_at,
    created_at_ms,
    updated_at_ms,
    recency_at_ms,
    source,
    thread_source,
    agent_nickname,
    agent_role,
    agent_path,
    model_provider,
    model,
    reasoning_effort,
    cwd,
    cli_version,
    title,
    title_is_explicit,
    preview,
    sandbox_policy,
    approval_mode,
    tokens_used,
    first_user_message,
    archived,
    archived_at,
    git_sha,
    git_branch,
    git_origin_url,
    project_id,
    git_explicit_clear_mask,
    forked_from_id,
    rollout_parent_thread_id,
    legacy_name
) VALUES (
    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
    ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32, ?33, ?38, ?39, ?40
)
ON CONFLICT(id) DO UPDATE SET
    session_id = COALESCE(threads.session_id, excluded.session_id),
    forked_from_id = COALESCE(threads.forked_from_id, excluded.forked_from_id),
    rollout_parent_thread_id = COALESCE(threads.rollout_parent_thread_id, excluded.rollout_parent_thread_id),
    rollout_path = excluded.rollout_path,
    created_at = excluded.created_at,
    updated_at = CASE WHEN ?37 THEN (MAX(excluded.updated_at_ms, threads.updated_at_ms + 1) / 1000 - (MAX(excluded.updated_at_ms, threads.updated_at_ms + 1) % 1000 < 0)) ELSE excluded.updated_at END,
    recency_at = CASE WHEN ?36 IS NULL THEN threads.recency_at
        ELSE MAX(?36, threads.recency_at_ms + 1) / 1000
            - (MAX(?36, threads.recency_at_ms + 1) % 1000 < 0) END,
    created_at_ms = excluded.created_at_ms,
    updated_at_ms = CASE WHEN ?37 THEN MAX(excluded.updated_at_ms, threads.updated_at_ms + 1) ELSE excluded.updated_at_ms END,
    recency_at_ms = CASE WHEN ?36 IS NULL THEN threads.recency_at_ms
        ELSE MAX(?36, threads.recency_at_ms + 1) END,
    source = excluded.source,
    thread_source = excluded.thread_source,
    agent_nickname = excluded.agent_nickname,
    agent_role = excluded.agent_role,
    agent_path = excluded.agent_path,
    model_provider = COALESCE(NULLIF(excluded.model_provider, ''), threads.model_provider),
    model = excluded.model,
    reasoning_effort = excluded.reasoning_effort,
    cwd = excluded.cwd,
    cli_version = excluded.cli_version,
    title = CASE WHEN NOT ?35 AND threads.title_is_explicit THEN threads.title ELSE excluded.title END,
    title_is_explicit = CASE WHEN NOT ?35 AND threads.title_is_explicit THEN threads.title_is_explicit ELSE excluded.title_is_explicit END,
    preview = COALESCE(NULLIF(excluded.preview, ''), threads.preview),
    sandbox_policy = excluded.sandbox_policy,
    approval_mode = excluded.approval_mode,
    tokens_used = excluded.tokens_used,
    first_user_message = excluded.first_user_message,
    archived = excluded.archived,
    archived_at = excluded.archived_at,
    git_sha = CASE WHEN (threads.git_explicit_clear_mask & 1) != 0 AND (?34 & 1) = 0 THEN NULL
        WHEN ?35 THEN excluded.git_sha ELSE COALESCE(threads.git_sha, excluded.git_sha) END,
    git_branch = CASE WHEN (threads.git_explicit_clear_mask & 2) != 0 AND (?34 & 2) = 0 THEN NULL
        WHEN ?35 THEN excluded.git_branch ELSE COALESCE(threads.git_branch, excluded.git_branch) END,
    git_origin_url = CASE WHEN (threads.git_explicit_clear_mask & 4) != 0 AND (?34 & 4) = 0 THEN NULL
        WHEN ?35 THEN excluded.git_origin_url ELSE COALESCE(threads.git_origin_url, excluded.git_origin_url) END,
    project_id = CASE WHEN ?35 THEN excluded.project_id ELSE threads.project_id END,
    git_explicit_clear_mask = (threads.git_explicit_clear_mask & ~?34) | excluded.git_explicit_clear_mask
            "#,
        )
        .bind(metadata.id.to_string())
        .bind(metadata.session_id.map(|id| id.to_string()))
        .bind(metadata.rollout_path.display().to_string())
        .bind(datetime_to_epoch_seconds(metadata.created_at))
        .bind(datetime_to_epoch_seconds(updated_at))
        .bind(datetime_to_epoch_seconds(insert_recency_at))
        .bind(datetime_to_epoch_millis(metadata.created_at))
        .bind(datetime_to_epoch_millis(updated_at))
        .bind(datetime_to_epoch_millis(insert_recency_at))
        .bind(metadata.source.as_str())
        .bind(
            metadata
                .thread_source
                .as_ref()
                .map(codex_protocol::protocol::ThreadSource::as_str),
        )
        .bind(metadata.agent_nickname.as_deref())
        .bind(metadata.agent_role.as_deref())
        .bind(metadata.agent_path.as_deref())
        .bind(metadata.model_provider.as_str())
        .bind(metadata.model.as_deref())
        .bind(
            metadata
                .reasoning_effort
                .as_ref()
                .map(crate::extract::enum_to_string),
        )
        .bind(metadata.cwd.display().to_string())
        .bind(metadata.cli_version.as_str())
        .bind(metadata.title.as_str())
        .bind(metadata.title_is_explicit)
        .bind(preview)
        .bind(metadata.sandbox_policy.as_str())
        .bind(metadata.approval_mode.as_str())
        .bind(metadata.tokens_used)
        .bind(metadata.first_user_message.as_deref().unwrap_or_default())
        .bind(metadata.archived_at.is_some())
        .bind(metadata.archived_at.map(datetime_to_epoch_seconds))
        .bind(metadata.git_sha.as_deref())
        .bind(metadata.git_branch.as_deref())
        .bind(metadata.git_origin_url.as_deref())
        .bind(metadata.project_id.as_deref())
        .bind(git_fields.clear_mask(metadata))
        .bind(git_fields.mask())
        .bind(authoritative_patch)
        .bind(advance_recency_at.map(datetime_to_epoch_millis))
        .bind(allocate_timestamps)
        .bind(metadata.forked_from_id.map(|id| id.to_string()))
        .bind(metadata.rollout_parent_thread_id.map(|id| id.to_string()))
        .bind(metadata.legacy_name.as_deref())
        .execute(connection)
        .await?;
        Ok(())
    }
}
