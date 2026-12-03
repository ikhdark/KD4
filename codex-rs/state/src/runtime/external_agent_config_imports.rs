use super::StateRuntime;
use crate::model::datetime_to_epoch_millis;
use anyhow::Context;
use chrono::Utc;
use codex_file_system::AtomicWriteLock;
use codex_file_system::acquire_atomic_write_lock;
use codex_file_system::open_regular_file_no_follow;
use codex_file_system::try_acquire_atomic_write_lock;
use codex_file_system::write_bytes_atomically;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;
use sqlx::Row;
use std::io::ErrorKind;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const HISTORY_WRITE_RETRY_DELAY: Duration = Duration::from_millis(50);
const HISTORY_READ_REPLAY_TIMEOUT: Duration = Duration::from_millis(250);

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

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum ImportHistoryJournal {
    Pending(ExternalAgentConfigImportHistoryRecord),
    Committed {
        import_id: String,
        completed_at_ms: i64,
        outcome_sha256: String,
    },
}

impl ImportHistoryJournal {
    fn import_id(&self) -> &str {
        match self {
            Self::Pending(record) => &record.import_id,
            Self::Committed { import_id, .. } => import_id,
        }
    }

    fn committed(record: &ExternalAgentConfigImportHistoryRecord) -> anyhow::Result<Self> {
        Ok(Self::Committed {
            import_id: record.import_id.clone(),
            completed_at_ms: record.completed_at_ms,
            outcome_sha256: outcome_sha256(record)?,
        })
    }
}

fn outcome_sha256(record: &ExternalAgentConfigImportHistoryRecord) -> anyhow::Result<String> {
    let canonical = serde_json::to_vec(&(&record.successes, &record.failures))?;
    Ok(Sha256::digest(canonical).iter().map(|byte| format!("{byte:02x}")).collect())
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

fn pending_history_file_name(import_id: &str) -> Option<String> {
    // New imports use canonical UUIDs. Keep arbitrary history lookup IDs in SQLite only.
    let canonical = Uuid::parse_str(import_id).ok()?.hyphenated().to_string();
    (canonical == import_id)
        .then(|| format!(".external-agent-config-import-pending-v1-{canonical}.json"))
}


// Import IDs identify one terminal outcome. All current writers and replayers
// use a bounded set of stable lock names; no per-import lock file is retained.
async fn history_lock(
    state_root: &Path,
    import_id: &str,
    wait: bool,
) -> anyhow::Result<Option<Arc<AtomicWriteLock>>> {
    if pending_history_file_name(import_id).is_none() {
        return Ok(None);
    }
    let stripe = &import_id[..2]; // A canonical UUID starts with ASCII hex.
    let target = state_root.join(format!("external-agent-config-import-history-{stripe}"));
    Ok(tokio::task::spawn_blocking(move || {
        if wait {
            acquire_atomic_write_lock(&target).map(Some)
        } else {
            try_acquire_atomic_write_lock(&target)
        }
    })
    .await??
    .map(Arc::new))
}

fn same_outcome(
    left: &ExternalAgentConfigImportHistoryRecord,
    right: &ExternalAgentConfigImportHistoryRecord,
) -> bool {
    left.successes == right.successes && left.failures == right.failures
}

fn history_write_is_transient(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<sqlx::Error>() {
        Some(sqlx::Error::PoolTimedOut) => true,
        Some(sqlx::Error::Database(error)) => error
            .code()
            .and_then(|code| code.parse::<i32>().ok())
            .is_some_and(|code| {
                // Extended SQLite result codes retain the primary code in the low byte.
                matches!(
                    code & 0xff,
                    libsqlite3_sys::SQLITE_BUSY | libsqlite3_sys::SQLITE_LOCKED
                )
            }),
        _ => false,
    }
}

async fn write_history_journal(
    state_root: &Path,
    journal: &ImportHistoryJournal,
    lock: &Arc<AtomicWriteLock>,
) -> anyhow::Result<()> {
    let name = pending_history_file_name(journal.import_id())
        .context("pending import history requires a canonical UUID")?;
    let state_root = state_root.to_path_buf();
    let contents = serde_json::to_vec(journal)?;
    let lock = Arc::clone(lock);
    tokio::task::spawn_blocking(move || {
        // The blocking publisher retains exclusive ownership even if its
        // caller drops the future before the file operation finishes.
        let _lock = lock;
        let path = std::fs::canonicalize(state_root)?.join(name);
        // The file lives directly in the configured state root, with no caller-supplied
        // directory components. Refuse a non-regular target rather than following it.
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if !metadata.is_file() => {
                anyhow::bail!("pending import history path is not a regular file");
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        write_bytes_atomically(&path, &contents)?;
        Ok(())
    })
    .await?
}

async fn read_history_journal(
    state_root: &Path,
    import_id: &str,
) -> anyhow::Result<Option<ImportHistoryJournal>> {
    let Some(name) = pending_history_file_name(import_id) else {
        return Ok(None);
    };
    let state_root = state_root.to_path_buf();
    let import_id = import_id.to_owned();
    tokio::task::spawn_blocking(move || {
        // Normal reads pay for one metadata lookup, not a guarded directory walk.
        match std::fs::symlink_metadata(state_root.join(&name)) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        let path = std::fs::canonicalize(state_root)?.join(name);
        let file = match open_regular_file_no_follow(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let journal: ImportHistoryJournal =
            serde_json::from_reader(std::io::BufReader::new(file))?;
        anyhow::ensure!(
            journal.import_id() == import_id,
            "pending import history ID mismatch"
        );
        Ok(Some(journal))
    })
    .await?
}

impl StateRuntime {
    /// Record one terminal outcome. An identical retry preserves the original completion time.
    pub async fn record_external_agent_config_import_completed(
        &self,
        import_id: &str,
        successes: &[ExternalAgentConfigImportSuccessRecord],
        failures: &[ExternalAgentConfigImportFailureRecord],
    ) -> anyhow::Result<()> {
        let mut requested = ExternalAgentConfigImportHistoryRecord {
            import_id: import_id.to_owned(),
            completed_at_ms: datetime_to_epoch_millis(Utc::now()),
            successes: successes.to_vec(),
            failures: failures.to_vec(),
        };
        let ensure_same = |stored: &ExternalAgentConfigImportHistoryRecord,
                           requested: &ExternalAgentConfigImportHistoryRecord| {
            anyhow::ensure!(
                same_outcome(stored, requested),
                "conflicting terminal history for import {import_id}"
            );
            Ok(())
        };
        let Some(lock) = history_lock(&self.codex_home, import_id, true).await? else {
            // Noncanonical historical IDs have never had a filesystem fallback.
            let stored = self.write_import_history_to_database(&requested).await?;
            return ensure_same(&stored, &requested);
        };
        let pending = match read_history_journal(&self.codex_home, import_id).await? {
            Some(ImportHistoryJournal::Committed { completed_at_ms, outcome_sha256: stored, .. }) => {
                anyhow::ensure!(
                    stored == outcome_sha256(&requested)?,
                    "conflicting terminal history for import {import_id}"
                );
                requested.completed_at_ms = completed_at_ms;
                // If SQLite is temporarily unavailable, the identical retry
                // can restore the pending payload without changing identity.
                false
            }
            Some(ImportHistoryJournal::Pending(record)) => {
                if !same_outcome(&record, &requested) {
                    // A legacy journal could coexist with a different database
                    // outcome. Resolve it without acknowledging an overwrite.
                    let stored = self.write_import_history_to_database(&record).await?;
                    let committed = ImportHistoryJournal::committed(&stored)?;
                    write_history_journal(&self.codex_home, &committed, &lock).await?;
                    return ensure_same(&stored, &requested);
                }
                requested = record;
                true
            }
            None => {
                // Establish durable ownership before admitting the database
                // write: even a lost acknowledgment cannot let another body
                // claim this ID while SQLite is unavailable.
                let pending = ImportHistoryJournal::Pending(requested.clone());
                write_history_journal(&self.codex_home, &pending, &lock).await?;
                true
            }
        };
        let mut result = self.write_import_history_to_database(&requested).await;
        if let Err(error) = &result {
            if !pending {
                let pending = ImportHistoryJournal::Pending(requested.clone());
                write_history_journal(&self.codex_home, &pending, &lock).await.with_context(|| {
                    format!("import history persistence not confirmed: SQLite write failed: {error:#}")
                })?;
            }
            if history_write_is_transient(error) {
                tokio::time::sleep(HISTORY_WRITE_RETRY_DELAY).await;
                result = self.write_import_history_to_database(&requested).await;
            }
        }
        match result {
            Ok(stored) => {
                let committed = ImportHistoryJournal::committed(&stored)?;
                write_history_journal(&self.codex_home, &committed, &lock).await?;
                ensure_same(&stored, &requested)
            }
            Err(error) => {
                tracing::warn!(%import_id, %error, "import history retained in pending storage");
                Ok(())
            }
        }
    }

    async fn write_import_history_to_database(
        &self,
        record: &ExternalAgentConfigImportHistoryRecord,
    ) -> anyhow::Result<ExternalAgentConfigImportHistoryRecord> {
        // The upsert returns the authoritative record in the same statement.
        // In particular, a legacy pending file must never replace a DB outcome.
        let row = sqlx::query(
            r#"
INSERT INTO external_agent_config_imports (
    import_id,
    completed_at_ms,
    successes,
    failures
) VALUES (?, ?, ?, ?)
ON CONFLICT(import_id) DO UPDATE SET import_id = excluded.import_id
RETURNING import_id, completed_at_ms, successes, failures
"#,
        )
        .bind(&record.import_id)
        .bind(record.completed_at_ms)
        .bind(serde_json::to_string(&record.successes)?)
        .bind(serde_json::to_string(&record.failures)?)
        .fetch_one(self.pool.as_ref())
        .await?;
        decode_history_record(row)
    }

    /// Return recent SQLite import IDs and timestamps without reading the outcome payloads.
    /// Pending outcomes are available by ID and enter the list once replayed into SQLite.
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

    /// Load the persisted outcomes for a single import, even if SQLite is still unavailable.
    pub async fn external_agent_config_import_history_record(
        &self,
        import_id: &str,
    ) -> anyhow::Result<Option<ExternalAgentConfigImportHistoryRecord>> {
        let pending_error = match read_history_journal(&self.codex_home, import_id).await {
            Ok(Some(ImportHistoryJournal::Pending(snapshot))) => {
                // A busy writer owns the journal. An unlocked read may use
                // its snapshot but must not rewrite or publish its file.
                if let Ok(Some(lock)) = history_lock(&self.codex_home, import_id, false).await {
                    match read_history_journal(&self.codex_home, import_id).await {
                        Ok(Some(ImportHistoryJournal::Pending(record))) => {
                            if let Ok(Ok(stored)) = tokio::time::timeout(
                                HISTORY_READ_REPLAY_TIMEOUT,
                                self.write_import_history_to_database(&record),
                            )
                            .await
                            {
                                let committed = ImportHistoryJournal::committed(&stored)?;
                                if let Err(error) = write_history_journal(
                                    &self.codex_home, &committed, &lock,
                                ).await {
                                    tracing::debug!(%error, "failed to compact replayed import history");
                                }
                                return Ok(Some(stored));
                            }
                            return Ok(Some(record));
                        }
                        Ok(Some(ImportHistoryJournal::Committed { .. }) | None) => None,
                        Err(error) => Some(error),
                    }
                } else {
                    return Ok(Some(snapshot));
                }
            }
            Ok(Some(ImportHistoryJournal::Committed { .. }) | None) => None,
            Err(error) => Some(error),
        };
        let stored = sqlx::query(
            "SELECT import_id, completed_at_ms, successes, failures
             FROM external_agent_config_imports WHERE import_id = ?",
        )
        .bind(import_id)
        .fetch_optional(self.pool.as_ref())
        .await
        .map_err(anyhow::Error::from)
        .and_then(|row| row.map(decode_history_record).transpose());

        match (stored, pending_error) {
            (Ok(None), Some(error)) => Err(error.context("failed to read pending import history")),
            (Err(db_error), Some(pending_error)) => anyhow::bail!(
                "SQLite history read failed: {db_error:#}; pending history read failed: {pending_error:#}"
            ),
            (stored, _) => stored,
        }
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

