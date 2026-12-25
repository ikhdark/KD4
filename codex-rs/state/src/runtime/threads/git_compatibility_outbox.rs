//! Owns the durable queue of Git records still to be appended to a rollout.

use std::path::PathBuf;

use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use sqlx::Connection as _;
use sqlx::QueryBuilder;
use sqlx::Row;
use sqlx::Sqlite;
use sqlx::SqliteConnection;

use crate::runtime::StateRuntime;

/// Format version for an exact serialized logical rollout line, including LF.
pub const THREAD_GIT_COMPATIBILITY_RECORD_VERSION: i64 = 1;

/// The compatibility writer's exact record and canonical rollout provenance.
/// The writer supplies the logical rollout path and session identity from its
/// preflight, and serializes the bytes from the committed row's Git projection.
#[derive(Debug)]
pub struct ThreadGitCompatibilityRecord {
    pub rollout_path: PathBuf,
    pub session_id: SessionId,
    pub bytes: Vec<u8>,
}

/// A durable Git compatibility append. Sequence is both identity and order;
/// neither a path change nor acknowledgement can reuse it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ThreadGitCompatibilityIntent {
    pub sequence: i64,
    pub thread_id: ThreadId,
    pub rollout_path: PathBuf,
    pub session_id: SessionId,
    pub record_version: i64,
    pub record: Vec<u8>,
    /// Opaque exact physical publication plan, bound before any append.
    pub publication_checkpoint: Option<Vec<u8>>,
}

/// Result of comparing and recording an exact publication checkpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThreadGitCompatibilityPrepare {
    Prepared,
    AlreadyPrepared,
    Conflict,
    NotPendingHead,
}

const THREAD_GIT_COMPATIBILITY_SELECT: &str =
    "SELECT sequence, thread_id, rollout_path, session_id, record_version, record, publication_checkpoint \
     FROM thread_git_compatibility_outbox";

impl ThreadGitCompatibilityIntent {
    fn try_from_row(row: sqlx::sqlite::SqliteRow) -> anyhow::Result<Self> {
        Ok(Self {
            sequence: row.try_get("sequence")?,
            thread_id: ThreadId::try_from(row.try_get::<String, _>("thread_id")?)?,
            rollout_path: PathBuf::from(row.try_get::<String, _>("rollout_path")?),
            session_id: SessionId::try_from(row.try_get::<String, _>("session_id")?)?,
            record_version: row.try_get("record_version")?,
            record: row.try_get("record")?,
            publication_checkpoint: row.try_get("publication_checkpoint")?,
        })
    }
}

impl StateRuntime {
    pub(super) async fn enqueue_thread_git_compatibility_intent(
        connection: &mut SqliteConnection,
        metadata: &crate::ThreadMetadata,
        record: ThreadGitCompatibilityRecord,
    ) -> anyhow::Result<ThreadGitCompatibilityIntent> {
        anyhow::ensure!(
            metadata.session_id.is_none_or(|id| id == record.session_id),
            "Git compatibility record session does not match thread {}",
            metadata.id
        );
        let path = record
            .rollout_path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("Git compatibility rollout path is not UTF-8"))?;
        anyhow::ensure!(!path.is_empty(), "Git compatibility rollout path is empty");
        anyhow::ensure!(
            record
                .bytes
                .strip_suffix(b"\n")
                .is_some_and(|line| !line.is_empty() && !line.contains(&b'\n')),
            "Git compatibility record must be a nonempty LF-terminated line"
        );
        let sequence = sqlx::query_scalar(
            r#"
INSERT INTO thread_git_compatibility_outbox (thread_id, rollout_path, session_id, record_version, record)
VALUES (?, ?, ?, ?, ?)
RETURNING sequence
            "#,
        )
        .bind(metadata.id.to_string())
        .bind(path)
        .bind(record.session_id.to_string())
        .bind(THREAD_GIT_COMPATIBILITY_RECORD_VERSION)
        .bind(record.bytes.as_slice())
        .fetch_one(connection)
        .await?;
        Ok(ThreadGitCompatibilityIntent {
            sequence,
            thread_id: metadata.id,
            rollout_path: record.rollout_path,
            session_id: record.session_id,
            record_version: THREAD_GIT_COMPATIBILITY_RECORD_VERSION,
            record: record.bytes,
            publication_checkpoint: None,
        })
    }

    /// Read the oldest pending intent for this thread. This does not reserve the
    /// rollout; callers must coordinate with the existing publication owner.
    pub async fn next_thread_git_compatibility_intent(
        &self,
        thread_id: ThreadId,
    ) -> anyhow::Result<Option<ThreadGitCompatibilityIntent>> {
        let mut query = QueryBuilder::<Sqlite>::new(THREAD_GIT_COMPATIBILITY_SELECT);
        query.push(" WHERE thread_id = ").push_bind(thread_id.to_string());
        query.push(" ORDER BY sequence LIMIT 1");
        query
            .build()
            .fetch_optional(self.pool.as_ref())
            .await?
            .map(ThreadGitCompatibilityIntent::try_from_row)
            .transpose()
    }

    /// Select distinct pending heads before applying the recovery budget.
    /// Keep oldest-head order without fetching record or checkpoint blobs.
    /// The drainer must reread the head under its own writer lease.
    pub async fn list_pending_thread_git_compatibility_threads(
        &self,
        limit: usize,
    ) -> anyhow::Result<Vec<ThreadId>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT thread_id FROM thread_git_compatibility_outbox \
             GROUP BY thread_id ORDER BY MIN(sequence) LIMIT ?",
        )
        .bind(limit.min(128) as i64)
        .fetch_all(self.pool.as_ref())
        .await?;
        rows.into_iter().map(|id| Ok(ThreadId::try_from(id)?)).collect()
    }

    /// Record the exact physical append plan once, or compare it byte-for-byte.
    /// The caller must own rollout publication and only write after this commit.
    /// A conflict never replaces the existing plan.
    pub async fn prepare_thread_git_compatibility_intent(
        &self,
        thread_id: ThreadId,
        sequence: i64,
        checkpoint: &[u8],
    ) -> anyhow::Result<ThreadGitCompatibilityPrepare> {
        anyhow::ensure!(!checkpoint.is_empty(), "empty Git publication checkpoint");
        let thread_id = thread_id.to_string();
        const SELECT_HEAD: &str =
            "SELECT sequence, publication_checkpoint FROM thread_git_compatibility_outbox \
             WHERE thread_id = ? ORDER BY sequence LIMIT 1";
        let settled = |pending: Option<(i64, Option<Vec<u8>>)>| match pending {
            Some((head, None)) if head == sequence => None,
            Some((head, Some(existing))) if head == sequence => {
                Some(if existing.as_slice() == checkpoint {
                    ThreadGitCompatibilityPrepare::AlreadyPrepared
                } else {
                    ThreadGitCompatibilityPrepare::Conflict
                })
            }
            _ => Some(ThreadGitCompatibilityPrepare::NotPendingHead),
        };
        // Publication custody prevents a competing append or move. A checkpoint
        // is immutable, and a completed or deleted head never reuses its sequence.
        if let Some(result) = settled(
            sqlx::query_as(SELECT_HEAD)
                .bind(&thread_id)
                .fetch_optional(self.pool.as_ref())
                .await?,
        ) {
            return Ok(result);
        }
        let mut connection = self.acquire_extra_durability_connection().await?;
        let mut tx = connection.connection.begin_with("BEGIN IMMEDIATE").await?;
        let result = match settled(
            sqlx::query_as(SELECT_HEAD)
                .bind(&thread_id)
                .fetch_optional(&mut *tx)
                .await?,
        ) {
            Some(result) => result,
            None => {
                sqlx::query(
                    "UPDATE thread_git_compatibility_outbox SET publication_checkpoint = ? \
                     WHERE thread_id = ? AND sequence = ?",
                )
                .bind(checkpoint)
                .bind(&thread_id)
                .bind(sequence)
                .execute(&mut *tx)
                .await?;
                ThreadGitCompatibilityPrepare::Prepared
            }
        };
        tx.commit().await?;
        connection.restore().await;
        Ok(result)
    }

    /// Remove only the exact prepared head after the caller has confirmed and
    /// synced publication. False is a no-op, not evidence of publication.
    /// Losing this acknowledgement cannot authorize a new append: the
    /// durable checkpoint still requires exact replay.
    pub async fn acknowledge_thread_git_compatibility_intent(
        &self,
        thread_id: ThreadId,
        sequence: i64,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query(
            r#"
DELETE FROM thread_git_compatibility_outbox
WHERE thread_id = ?1 AND sequence = ?2 AND publication_checkpoint IS NOT NULL
  AND sequence = (
      SELECT sequence FROM thread_git_compatibility_outbox
      WHERE thread_id = ?1 ORDER BY sequence LIMIT 1
  )
            "#,
        )
        .bind(thread_id.to_string())
        .bind(sequence)
        .execute(self.pool.as_ref())
        .await?;
        Ok(result.rows_affected() == 1)
    }
}
