//! Durable storage for user-supplied bug reports.
//!
//! Raw report text is bound directly into SQLite and is never logged here.

use crate::BUGS_DB_FILENAME;
use crate::migrations::migrate_tolerating_concurrent_initializers;
use crate::migrations::runtime_bugs_migrator;
use crate::migrations::runtime_migrator_for_pool;
use crate::runtime::connect_sqlite_pool_with_retry;
use anyhow::Context;
use sqlx::ConnectOptions;
use sqlx::Row;
use sqlx::sqlite::SqliteConnectOptions;
use std::path::Path;
use std::time::Duration;

const MAX_ATTEMPTS: i64 = 3;
const STALE_CLAIM_SECONDS: i64 = 30 * 60;

#[derive(Clone, Debug)]
pub struct BugCreateParams<'a> {
    pub raw_text: &'a str,
    pub thread_id: &'a str,
    pub cwd: Option<&'a str>,
    /// Canonical native path URI, set only for an explicitly local cwd.
    pub git_enrichment_cwd: Option<&'a str>,
    pub repository_root: Option<&'a str>,
    pub git_commit: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BugCreateResult {
    pub id: i64,
    pub display_id: String,
}

#[derive(Clone, Debug)]
pub struct BugClaim {
    pub id: i64,
    pub raw_text: String,
    pub thread_id: String,
    /// Immutable auxiliary identity, never the mutable writer lease token.
    pub attempt_id: String,
    pub attempt_count: i64,
    pub claim_token: String,
    /// Stop provider work before the persisted lease can be reclaimed.
    pub work_deadline: std::time::Instant,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct BugAttemptReceipt {
    pub requested_model: String,
    pub resolved_model: String,
    pub response_id: Option<String>,
    pub token_usage: Option<codex_protocol::protocol::TokenUsage>,
    /// None means dispatch could not be established, not that no work occurred.
    pub dispatched: Option<bool>,
    pub terminal_observed: bool,
    pub duration_ms: u64,
    pub outcome: String,
}

#[derive(Clone, Copy, Debug)]
pub enum BugFailureCategory {
    Cancelled,
    Provider,
    MalformedOutput,
    Schema,
    Grounding,
}

impl BugFailureCategory {
    fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Provider => "provider",
            Self::MalformedOutput => "malformed_output",
            Self::Schema => "schema",
            Self::Grounding => "grounding",
        }
    }
}

#[derive(Clone, Debug)]
pub struct BugClassification<'a> {
    pub summary: &'a str,
    pub severity: Option<&'a str>,
    pub failure_mechanism: Option<&'a str>,
    pub affected_components_json: &'a str,
    pub stated_cause: Option<&'a str>,
    pub required_repair: Option<&'a str>,
    pub classifier_provider_id: &'a str,
    pub classifier_requested_model: &'a str,
    pub classifier_resolved_model: Option<&'a str>,
    pub classifier_reasoning_effort: &'a str,
    pub classifier_schema_version: &'a str,
    pub classifier_prompt_version: &'a str,
}

#[derive(Clone)]
pub struct BugStore {
    pool: sqlx::SqlitePool,
}

impl BugStore {
    pub async fn open(home: &Path) -> anyhow::Result<Self> {
        tokio::fs::create_dir_all(home)
            .await
            .context("create bug database directory")?;
        let options = SqliteConnectOptions::new()
            .filename(home.join(BUGS_DB_FILENAME))
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5))
            .disable_statement_logging();
        let pool = connect_sqlite_pool_with_retry(options, 4, std::time::Instant::now()).await?;
        let pool_ref = &pool;
        migrate_tolerating_concurrent_initializers(pool_ref, move || async move {
            runtime_migrator_for_pool(pool_ref, &runtime_bugs_migrator())
                .await?
                .run(pool_ref)
                .await
                .map_err(anyhow::Error::from)
        })
        .await
        .context("migrate bug database")?;
        Ok(Self { pool })
    }

    /// Save a report without classifier eligibility.
    pub async fn create(&self, params: BugCreateParams<'_>) -> anyhow::Result<BugCreateResult> {
        self.insert_report(params, None).await
    }

    /// Save the report and its classifier ownership in the same durable insert.
    /// Both identifiers are opaque UUIDs for in-memory state, not configuration.
    pub async fn create_for_classifier(
        &self,
        params: BugCreateParams<'_>,
        owner: &str,
        route_id: &str,
    ) -> anyhow::Result<BugCreateResult> {
        self.insert_report(params, Some((owner, route_id))).await
    }

    async fn insert_report(
        &self,
        params: BugCreateParams<'_>,
        classifier: Option<(&str, &str)>,
    ) -> anyhow::Result<BugCreateResult> {
        let now = chrono::Utc::now().timestamp();
        let row = sqlx::query(
            "INSERT INTO bugs \
             (raw_text, created_at, updated_at, status, thread_id, cwd, repository_root, git_commit, \
              git_enrichment_cwd, git_enrichment_pending, classifier_owner, classifier_route_id) \
             VALUES (?, ?, ?, 'pending', ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        )
        .bind(params.raw_text)
        .bind(now)
        .bind(now)
        .bind(params.thread_id)
        .bind(params.cwd)
        .bind(params.repository_root)
        .bind(params.git_commit)
        .bind(params.git_enrichment_cwd)
        .bind(params.git_enrichment_cwd.is_some())
        .bind(classifier.map(|(owner, _)| owner))
        .bind(classifier.map(|(_, route_id)| route_id))
        .fetch_one(&self.pool)
        .await?;
        let id = row.get("id");
        Ok(BugCreateResult {
            id,
            display_id: format_bug_id(id),
        })
    }

    /// Inspect only the exact route identity. Reports without their accepting
    /// in-memory owner, including pre-migration reports, are not dispatchable.
    pub async fn next_unattempted_for(
        &self,
        owner: &str,
        after_id: i64,
    ) -> anyhow::Result<Option<(i64, String)>> {
        Ok(sqlx::query_as(
            "SELECT id, classifier_route_id FROM bugs \
             WHERE classifier_owner = ? AND classifier_route_id IS NOT NULL \
               AND status = 'pending' AND attempt_count = 0 AND claim_token IS NULL \
               AND id > ? ORDER BY id LIMIT 1",
        )
        .bind(owner)
        .bind(after_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    pub async fn claim_unattempted_for(
        &self,
        owner: &str,
        id: i64,
    ) -> anyhow::Result<Option<BugClaim>> {
        let token = format!("{owner}:{}", uuid::Uuid::new_v4());
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = chrono::Utc::now().timestamp();
        Self::expire_exhausted_claims(&mut tx, owner, now).await?;
        let row = sqlx::query(
            "UPDATE bugs \
             SET attempt_count = 1, claim_token = ?, claim_timestamp = ?, updated_at = ? \
             WHERE id = ? AND classifier_owner = ? AND classifier_route_id IS NOT NULL \
               AND status = 'pending' AND attempt_count = 0 AND claim_token IS NULL \
             RETURNING id, raw_text, thread_id, attempt_count, claim_token, claim_timestamp",
        )
        .bind(&token)
        .bind(now)
        .bind(now)
        .bind(id)
        .bind(owner)
        .fetch_optional(&mut *tx)
        .await?;
        Self::finish_claim(tx, row).await
    }

    /// One recovery attempt per admitted initial claim, favoring older reports
    /// from the same owner without taking a fresh row or the triggering report.
    pub async fn claim_next_older_for(
        &self,
        owner: &str,
        before_id: i64,
    ) -> anyhow::Result<Option<(BugClaim, String)>> {
        let token = format!("{owner}:{}", uuid::Uuid::new_v4());
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = chrono::Utc::now().timestamp();
        Self::expire_exhausted_claims(&mut tx, owner, now).await?;
        let row = sqlx::query(
            "UPDATE bugs \
             SET attempt_count = attempt_count + 1, claim_token = ?, claim_timestamp = ?, updated_at = ? \
             WHERE classifier_owner = ? AND classifier_route_id IS NOT NULL \
               AND id = (SELECT id FROM bugs \
                 WHERE classifier_owner = ? AND classifier_route_id IS NOT NULL \
                   AND id < ? AND status = 'pending' AND attempt_count > 0 AND attempt_count < ? \
                   AND (claim_token IS NULL OR claim_timestamp < ?) \
                 ORDER BY created_at, id LIMIT 1) \
             RETURNING id, raw_text, thread_id, attempt_count, claim_token, claim_timestamp, \
                       classifier_route_id",
        )
        .bind(&token)
        .bind(now)
        .bind(now)
        .bind(owner)
        .bind(owner)
        .bind(before_id)
        .bind(MAX_ATTEMPTS)
        .bind(now - STALE_CLAIM_SECONDS)
        .fetch_optional(&mut *tx)
        .await?;
        let route_id = row.as_ref().map(|row| row.get("classifier_route_id"));
        let claim = Self::finish_claim(tx, row).await?;
        Ok(claim.zip(route_id))
    }

    /// Keep the route while a report can still be attempted or an active final
    /// attempt can settle. A final lease past expiry cannot be reclaimed.
    pub async fn has_pending_classifier_route(
        &self,
        owner: &str,
        route_id: &str,
    ) -> anyhow::Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM bugs \
             WHERE classifier_owner = ? AND classifier_route_id = ? AND status = 'pending' \
               AND (attempt_count < ? OR (claim_token IS NOT NULL AND claim_timestamp >= ?)))",
        )
        .bind(owner)
        .bind(route_id)
        .bind(MAX_ATTEMPTS)
        .bind(chrono::Utc::now().timestamp() - STALE_CLAIM_SECONDS)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Coalesce local reports across workers (including other app servers
    /// sharing this database) without leaving a transaction open during I/O.
    pub async fn claim_git_enrichment(&self) -> anyhow::Result<Option<(String, String)>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let now = chrono::Utc::now().timestamp();
        let cwd: Option<String> = sqlx::query_scalar(
            "SELECT git_enrichment_cwd FROM bugs \
             WHERE git_enrichment_pending = 1 AND NOT EXISTS (\
               SELECT 1 FROM bug_git_claims WHERE cwd = bugs.git_enrichment_cwd AND claimed_at >= ?\
             ) ORDER BY id LIMIT 1",
        )
        .bind(now - STALE_CLAIM_SECONDS)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(cwd) = cwd else {
            tx.commit().await?;
            return Ok(None);
        };
        let token = uuid::Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO bug_git_claims (cwd, token, claimed_at) VALUES (?, ?, ?) \
             ON CONFLICT(cwd) DO UPDATE SET token = excluded.token, claimed_at = excluded.claimed_at",
        )
        .bind(&cwd)
        .bind(&token)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Some((cwd, token)))
    }

    /// Keep a live cwd reserved while native discovery (which cannot be
    /// forcibly cancelled once it starts) is still outstanding.
    pub async fn renew_git_enrichment(&self, cwd: &str, token: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE bug_git_claims SET claimed_at = ? WHERE cwd = ? AND token = ?")
            .bind(chrono::Utc::now().timestamp())
            .bind(cwd)
            .bind(token)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Do not strand durable work if a different server releases or abandons
    /// its lease without an in-process wake notification.
    pub async fn git_lease_retry_delay(&self) -> anyhow::Result<Option<Duration>> {
        let oldest: Option<i64> = sqlx::query_scalar(
            "SELECT MIN(COALESCE(lease.claimed_at, 0)) FROM bugs \
             LEFT JOIN bug_git_claims AS lease ON lease.cwd = bugs.git_enrichment_cwd \
             WHERE bugs.git_enrichment_pending = 1",
        )
        .fetch_one(&self.pool)
        .await?;
        let now = chrono::Utc::now().timestamp();
        Ok(oldest.map(|claimed_at| {
            let remaining = claimed_at
                .saturating_add(STALE_CLAIM_SECONDS + 1)
                .saturating_sub(now)
                .clamp(1, 30);
            Duration::from_secs(remaining as u64)
        }))
    }

    /// Drop an interrupted lease without turning pending reports into evidence.
    pub async fn release_git_enrichment(&self, cwd: &str, token: &str) -> anyhow::Result<()> {
        sqlx::query("DELETE FROM bug_git_claims WHERE cwd = ? AND token = ?")
            .bind(cwd)
            .bind(token)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// One observation satisfies pending reports at this cwd, including those
    /// accepted during discovery. A later submission requires a new lookup.
    pub async fn finish_git_enrichment(
        &self,
        cwd: &str,
        token: &str,
        repository_root: Option<&str>,
        git_commit: Option<&str>,
        captured_at: i64,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let deleted = sqlx::query("DELETE FROM bug_git_claims WHERE cwd = ? AND token = ?")
            .bind(cwd)
            .bind(token)
            .execute(&mut *tx)
            .await?;
        if deleted.rows_affected() == 1 {
            sqlx::query(
                "INSERT INTO bug_git_enrichment (bug_id, repository_root, git_commit, captured_at) \
                 SELECT id, ?, ?, ? FROM bugs \
                 WHERE git_enrichment_pending = 1 AND git_enrichment_cwd = ? \
                 ON CONFLICT(bug_id) DO NOTHING",
            )
            .bind(repository_root)
            .bind(git_commit)
            .bind(captured_at)
            .bind(cwd)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE bugs SET git_enrichment_pending = 0 \
                 WHERE git_enrichment_pending = 1 AND git_enrichment_cwd = ?",
            )
            .bind(cwd)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn expire_exhausted_claims(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        owner: &str,
        now: i64,
    ) -> anyhow::Result<()> {
        // An active final attempt can still classify. Once its lease expires,
        // make it terminal without guessing whether provider dispatch occurred.
        sqlx::query(
            "UPDATE bugs SET status = 'exhausted', claim_token = NULL, claim_timestamp = NULL, \
             updated_at = ? WHERE classifier_owner = ? AND classifier_route_id IS NOT NULL \
               AND status = 'pending' AND attempt_count = ? \
               AND (claim_token IS NULL OR claim_timestamp < ?)",
        )
        .bind(now)
        .bind(owner)
        .bind(MAX_ATTEMPTS)
        .bind(now - STALE_CLAIM_SECONDS)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn finish_claim(
        mut tx: sqlx::Transaction<'_, sqlx::Sqlite>,
        row: Option<sqlx::sqlite::SqliteRow>,
    ) -> anyhow::Result<Option<BugClaim>> {
        let claim = row.map(row_to_claim);
        if let Some(claim) = &claim {
            // Do not hand a lease to a dispatcher until its attempt identity is
            // durable. Failure before commit rolls back both the lease and ordinal.
            sqlx::query(
                "INSERT INTO bug_classifier_attempts \
                 (attempt_id, bug_id, ordinal, thread_id, created_at) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(&claim.attempt_id)
            .bind(claim.id)
            .bind(claim.attempt_count)
            .bind(&claim.thread_id)
            .bind(chrono::Utc::now().timestamp())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(claim)
    }

    /// A late lease may settle only its own immutable receipt, never a newer
    /// classification. A repeated terminal cannot replace already saved usage.
    pub async fn record_attempt_receipt(
        &self,
        claim: &BugClaim,
        receipt: &BugAttemptReceipt,
    ) -> anyhow::Result<bool> {
        let receipt_json = serde_json::to_string(receipt)?;
        let result = sqlx::query(
            "UPDATE bug_classifier_attempts SET receipt_json = ? \
             WHERE attempt_id = ? AND bug_id = ? AND ordinal = ? AND receipt_json IS NULL",
        )
        .bind(&receipt_json)
        .bind(&claim.attempt_id)
        .bind(claim.id)
        .bind(claim.attempt_count)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 1 {
            return Ok(true);
        }
        // Recover an already-committed receipt even if its acknowledgement
        // failed. A conflicting receipt must never authorize a writer.
        let identical: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM bug_classifier_attempts \
             WHERE attempt_id = ? AND bug_id = ? AND ordinal = ? AND receipt_json = ?)",
        )
        .bind(&claim.attempt_id)
        .bind(claim.id)
        .bind(claim.attempt_count)
        .bind(&receipt_json)
        .fetch_one(&self.pool)
        .await?;
        Ok(identical)
    }

    pub async fn commit_classification(
        &self,
        id: i64,
        claim_token: &str,
        value: BugClassification<'_>,
    ) -> anyhow::Result<bool> {
        let now = chrono::Utc::now().timestamp();
        let result = sqlx::query(
            "UPDATE bugs SET status = 'classified', updated_at = ?, \
             claim_token = NULL, claim_timestamp = NULL, failure_category = NULL, \
             summary = ?, severity = ?, failure_mechanism = ?, affected_components = ?, \
             stated_cause = ?, required_repair = ?, classifier_provider_id = ?, \
             classifier_requested_model = ?, classifier_resolved_model = ?, \
             classifier_reasoning_effort = ?, classifier_schema_version = ?, \
             classifier_prompt_version = ?, classified_at = ? \
             WHERE id = ? AND status = 'pending' AND claim_token = ?",
        )
        .bind(now)
        .bind(value.summary)
        .bind(value.severity)
        .bind(value.failure_mechanism)
        .bind(value.affected_components_json)
        .bind(value.stated_cause)
        .bind(value.required_repair)
        .bind(value.classifier_provider_id)
        .bind(value.classifier_requested_model)
        .bind(value.classifier_resolved_model)
        .bind(value.classifier_reasoning_effort)
        .bind(value.classifier_schema_version)
        .bind(value.classifier_prompt_version)
        .bind(now)
        .bind(id)
        .bind(claim_token)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn release_failure(
        &self,
        id: i64,
        claim_token: &str,
        category: BugFailureCategory,
    ) -> anyhow::Result<bool> {
        let now = chrono::Utc::now().timestamp();
        let result = sqlx::query(
            "UPDATE bugs SET claim_token = NULL, claim_timestamp = NULL, \
             status = CASE WHEN attempt_count >= ? THEN 'exhausted' ELSE status END, \
             failure_category = ?, updated_at = ? \
             WHERE id = ? AND status = 'pending' AND claim_token = ?",
        )
        .bind(MAX_ATTEMPTS)
        .bind(category.as_str())
        .bind(now)
        .bind(id)
        .bind(claim_token)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }
}

fn row_to_claim(row: sqlx::sqlite::SqliteRow) -> BugClaim {
    let remaining = (row.get::<i64, _>("claim_timestamp") + STALE_CLAIM_SECONDS
        - chrono::Utc::now().timestamp() - 60).max(0) as u64;
    BugClaim {
        id: row.get("id"),
        raw_text: row.get("raw_text"),
        thread_id: row.get("thread_id"),
        attempt_id: uuid::Uuid::now_v7().to_string(),
        attempt_count: row.get("attempt_count"),
        claim_token: row.get("claim_token"),
        work_deadline: std::time::Instant::now() + Duration::from_secs(remaining),
    }
}

pub fn format_bug_id(id: i64) -> String {
    format!("B{id:06}")
}

