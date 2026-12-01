use super::StateRuntime;
use crate::model::datetime_to_epoch_millis;
use chrono::Utc;
use serde::Deserialize;
use serde::Serialize;
use sqlx::Row;
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalAgentConfigImportSuccessRecord {
    pub item_type: String,
    pub cwd: Option<PathBuf>,
    pub source: Option<String>,
    pub target: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalAgentConfigImportFailureRecord {
    pub item_type: String,
    pub error_type: Option<String>,
    pub failure_stage: String,
    pub message: String,
    pub cwd: Option<PathBuf>,
    pub source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalAgentConfigImportHistoryRecord {
    pub import_id: String,
    pub completed_at_ms: i64,
    pub successes: Vec<ExternalAgentConfigImportSuccessRecord>,
    pub failures: Vec<ExternalAgentConfigImportFailureRecord>,
}

/// The stable ordering key for an import history page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalAgentConfigImportHistoryCursor {
    pub completed_at_ms: i64,
    pub import_id: String,
}

fn decode_history_record(
    row: sqlx::sqlite::SqliteRow,
) -> anyhow::Result<ExternalAgentConfigImportHistoryRecord> {
    let successes: String = row.try_get("successes")?;
    let failures: String = row.try_get("failures")?;
    Ok(ExternalAgentConfigImportHistoryRecord {
        import_id: row.try_get("import_id")?,
        completed_at_ms: row.try_get("completed_at_ms")?,
        successes: serde_json::from_str(&successes)?,
        failures: serde_json::from_str(&failures)?,
    })
}

impl StateRuntime {
    pub async fn record_external_agent_config_import_completed(
        &self,
        import_id: &str,
        successes: &[ExternalAgentConfigImportSuccessRecord],
        failures: &[ExternalAgentConfigImportFailureRecord],
    ) -> anyhow::Result<()> {
        sqlx::query(
            r#"
INSERT INTO external_agent_config_imports (
    import_id,
    completed_at_ms,
    successes,
    failures
) VALUES (?, ?, ?, ?)
ON CONFLICT(import_id) DO UPDATE SET
    completed_at_ms = excluded.completed_at_ms,
    successes = excluded.successes,
    failures = excluded.failures
"#,
        )
        .bind(import_id)
        .bind(datetime_to_epoch_millis(Utc::now()))
        .bind(serde_json::to_string(successes)?)
        .bind(serde_json::to_string(failures)?)
        .execute(self.pool.as_ref())
        .await?;

        Ok(())
    }


    /// Return recent import IDs and timestamps without reading the outcome payloads.
    /// Pass the last row as `before` to continue in newest-first, ID-ascending order.
    pub async fn external_agent_config_import_history_page(
        &self,
        before: Option<&ExternalAgentConfigImportHistoryCursor>,
        limit: u32,
    ) -> anyhow::Result<Vec<ExternalAgentConfigImportHistoryCursor>> {
        const MAX_PAGE_SIZE: u32 = 1000;
        anyhow::ensure!(
            (1..=MAX_PAGE_SIZE).contains(&limit),
            "import history page size must be between 1 and {MAX_PAGE_SIZE}"
        );
        let rows: Vec<(i64, String)> = if let Some(before) = before {
            sqlx::query_as(
                r#"
SELECT completed_at_ms, import_id FROM external_agent_config_imports
WHERE completed_at_ms = ? AND import_id > ?
UNION ALL
SELECT completed_at_ms, import_id FROM external_agent_config_imports
WHERE completed_at_ms < ?
ORDER BY completed_at_ms DESC, import_id ASC
LIMIT ?
"#,
            )
            .bind(before.completed_at_ms)
            .bind(&before.import_id)
            .bind(before.completed_at_ms)
            .bind(i64::from(limit))
            .fetch_all(self.pool.as_ref())
            .await?
        } else {
            sqlx::query_as(
                "SELECT completed_at_ms, import_id FROM external_agent_config_imports
                 ORDER BY completed_at_ms DESC, import_id ASC LIMIT ?",
            )
            .bind(i64::from(limit))
            .fetch_all(self.pool.as_ref())
            .await?
        };
        Ok(rows
            .into_iter()
            .map(|(completed_at_ms, import_id)| ExternalAgentConfigImportHistoryCursor {
                completed_at_ms,
                import_id,
            })
            .collect())
    }

    /// Load the persisted outcomes for a single import.
    pub async fn external_agent_config_import_history_record(
        &self,
        import_id: &str,
    ) -> anyhow::Result<Option<ExternalAgentConfigImportHistoryRecord>> {
        sqlx::query(
            "SELECT import_id, completed_at_ms, successes, failures
             FROM external_agent_config_imports WHERE import_id = ?",
        )
        .bind(import_id)
        .fetch_optional(self.pool.as_ref())
        .await?
        .map(decode_history_record)
        .transpose()
    }

    /// Full-detail compatibility read for callers that requested the whole history.
    pub async fn external_agent_config_import_history_records(
        &self,
    ) -> anyhow::Result<Vec<ExternalAgentConfigImportHistoryRecord>> {
        let rows = sqlx::query(
            r#"
SELECT
    import_id,
    completed_at_ms,
    successes,
    failures
FROM external_agent_config_imports
ORDER BY completed_at_ms DESC, import_id ASC
"#,
        )
        .fetch_all(self.pool.as_ref())
        .await?;

        rows.into_iter().map(decode_history_record).collect()
    }
}

