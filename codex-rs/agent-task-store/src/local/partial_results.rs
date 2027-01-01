//! Versioned provisional evidence in the existing task store. Worker publications
//! commit with a wake observation; host checkpoints are journal-only. Neither
//! changes acceptance or seals work.

use super::*;
use serde::Deserialize;

const MAX_PARTIAL_RESULT_BYTES: usize = 64 * 1024;
const MAX_PARTIAL_RESULT_SOURCES: usize = 128;

fn version_exhausted() -> StoreError {
    StoreError::InvalidAssignment("partial result version exhausted".into())
}

fn checked_partial(
    assignment: &Assignment,
    attempt_id: AttemptId,
    (version, body): (i64, String),
) -> StoreResult<AgentPartialResult> {
    let item: AgentPartialResult = decode(&body)?;
    if item.schema_version != 1 || item.assignment_id != assignment.assignment_id
        || item.attempt_id != attempt_id || item.repository_id != assignment.repository_id
        || item.workspace_id != assignment.workspace_id || i64::from(item.version) != version
        || item.version == 0 || item.version == HOST_PARTIAL_VERSION_BASE
    {
        return Err(StoreError::InvalidAssignment("stored partial result identity mismatch".into()));
    }
    Ok(item)
}

/// Host-synthesized periodic rows are numbered `HOST_PARTIAL_VERSION_BASE + n`
/// (n = 1, 2, ...), apart from a worker's own publications (versions 1 up to
/// this base, exclusive), so a worker's first publication is version 1 whatever
/// host rows exist.
pub const HOST_PARTIAL_VERSION_BASE: u32 = 1_000_000;

/// What the evidence rests on, not proof that it is current.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PartialResultSource {
    pub identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Why no recorded read backs it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unconfirmed: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PartialResultDraft {
    pub summary: String,
    /// Copy the evidence here, not just a worker-private artifact locator.
    pub evidence: String,
    #[serde(default)]
    pub sources: Vec<PartialResultSource>,
    #[serde(default)]
    pub limitations: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PartialResultStatus {
    Provisional,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AgentPartialResult {
    pub schema_version: u32,
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub repository_id: String,
    pub workspace_id: String,
    pub version: u32,
    pub status: PartialResultStatus,
    pub result: PartialResultDraft,
    pub created_at: chrono::DateTime<Utc>,
}

const SUMMARY_AND_EVIDENCE_REQUIRED: &str = "partial result requires nonempty summary and evidence";
const LIMITATION_BLANK: &str = "partial result limitations must not be blank; an empty list is allowed";

fn source_count_refusal(count: usize) -> String {
    format!("partial result cites {count} sources; at most {MAX_PARTIAL_RESULT_SOURCES} are kept")
}

fn result_too_large(bytes: usize) -> String {
    format!(
        "partial result is {bytes} bytes of JSON; the limit is {} KiB",
        MAX_PARTIAL_RESULT_BYTES / 1024,
    )
}

/// What is wrong with a cited source, if anything.
fn source_refusal(index: usize, source: &PartialResultSource) -> Option<String> {
    source.identity.trim().is_empty().then(|| format!("partial result sources[{index}]: identity is blank"))
}

impl PartialResultDraft {
    fn validate(&self) -> StoreResult<()> {
        let refusal = if self.summary.trim().is_empty() || self.evidence.trim().is_empty() {
            Some(SUMMARY_AND_EVIDENCE_REQUIRED.to_owned())
        } else if self.sources.len() > MAX_PARTIAL_RESULT_SOURCES {
            Some(source_count_refusal(self.sources.len()))
        } else if self.limitations.iter().any(|value| value.trim().is_empty()) {
            Some(LIMITATION_BLANK.to_owned())
        } else if let Some(refusal) = self.sources.iter().enumerate()
            .find_map(|(index, source)| source_refusal(index, source))
        {
            Some(refusal)
        } else {
            let bytes = serde_json::to_vec(self)?.len();
            (bytes > MAX_PARTIAL_RESULT_BYTES).then(|| result_too_large(bytes))
        };
        if let Some(refusal) = refusal {
            return Err(StoreError::InvalidAssignment(refusal));
        }
        Ok(())
    }
}

const PARTIAL_VERSIONS_START_AT_ONE: &str = "partial result versions start at 1";

fn exact_partial_result_lookup(assignment_id: AssignmentId, attempt_id: AttemptId, version: u32) -> String {
    format!("agent_task/partial_result with assignment_id={assignment_id}, attempt_id={attempt_id}, version={version}")
}

fn provisional_partial_result_notice(
    version: u32,
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
) -> String {
    let lookup = exact_partial_result_lookup(assignment_id, attempt_id, version);
    format!("Provisional partial result v{version}; retrieve with {lookup}. This is not accepted evidence or terminal completion.")
}

impl LocalAgentTaskStore {
    /// Appends under the existing writer lock, numbered after the worker's own last version.
    /// Publishing the newest one again returns it, so a retry after a lost reply adds nothing.
    /// `InvalidAssignment` is a draft refusal before any write.
    pub async fn publish_agent_partial_result(
        &self,
        root_session_id: String,
        attempt_id: AttemptId,
        draft: PartialResultDraft,
    ) -> StoreResult<AgentPartialResult> {
        draft.validate()?;
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let attempt = load_attempt_tx(&mut transaction, attempt_id).await?;
        let assignment = load_assignment_tx(&mut transaction, attempt.assignment_id).await?;
        TaskActor::RootSession(root_session_id).require_root_for(&assignment.root_session_id)?;
        let latest = sqlx::query_as::<_, (i64, String)>(
            "SELECT version, body_json FROM partial_results WHERE attempt_id = ? AND version < ? ORDER BY version DESC LIMIT 1",
        ).bind(attempt_id.to_string()).bind(i64::from(HOST_PARTIAL_VERSION_BASE))
            .fetch_optional(&mut *transaction).await?
            .map(|row| checked_partial(&assignment, attempt_id, row)).transpose()?;
        if let Some(latest) = &latest && latest.result == draft {
            return Ok(latest.clone());
        }
        let version = latest.map_or(0, |result| result.version) + 1;
        if version >= HOST_PARTIAL_VERSION_BASE {
            return Err(version_exhausted());
        }
        // Historical attempts can replay committed data, but cannot append.
        require_loaded_active_current_attempt_tx(&mut transaction, &attempt).await?;
        let result = Self::persist_partial_result_tx(
            &mut transaction,
            &assignment,
            attempt_id,
            version,
            draft,
        )
        .await?;
        append_observation_tx(
            &mut transaction, &assignment, attempt_id, ObservationKind::PartialResult,
            provisional_partial_result_notice(version, assignment.assignment_id, attempt_id),
        ).await?;
        transaction.commit().await?;
        self.notify_wake_waiters();
        Ok(result)
    }

    /// Host-synthesized periodic checkpoint. It is numbered after
    /// `HOST_PARTIAL_VERSION_BASE` and written only while the attempt has no worker
    /// row: `Ok(None)` means the worker publishes for itself and nothing was
    /// written. The check and the append share one writer-locked transaction.
    pub async fn publish_host_partial_result(
        &self,
        root_session_id: String,
        attempt_id: AttemptId,
        draft: PartialResultDraft,
    ) -> StoreResult<Option<AgentPartialResult>> {
        draft.validate()?;
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let attempt = require_active_current_attempt_tx(&mut transaction, attempt_id).await?;
        let assignment = load_assignment_tx(&mut transaction, attempt.assignment_id).await?;
        TaskActor::RootSession(root_session_id).require_root_for(&assignment.root_session_id)?;
        let has_worker_row = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM partial_results WHERE attempt_id = ? AND version < ?)",
        ).bind(attempt_id.to_string()).bind(i64::from(HOST_PARTIAL_VERSION_BASE))
            .fetch_one(&mut *transaction).await?;
        if has_worker_row {
            return Ok(None);
        }
        let latest_host = sqlx::query_scalar::<_, Option<i64>>(
            "SELECT MAX(version) FROM partial_results WHERE attempt_id = ? AND version >= ?",
        ).bind(attempt_id.to_string()).bind(i64::from(HOST_PARTIAL_VERSION_BASE))
            .fetch_one(&mut *transaction).await?;
        let version = u32::try_from(
            latest_host.unwrap_or_else(|| i64::from(HOST_PARTIAL_VERSION_BASE)) + 1,
        ).map_err(|_| version_exhausted())?;
        // Periodic host checkpoints contain no handoff or authority change.
        // Keep them retrievable without publishing a parent wake event.
        let result = Self::persist_partial_result_tx(
            &mut transaction,
            &assignment,
            attempt_id,
            version,
            draft,
        )
        .await?;
        transaction.commit().await?;
        Ok(Some(result))
    }

    /// Journal one row and renew the workspace lease in the caller's
    /// writer-locked transaction. The producer owns commit and wake policy.
    async fn persist_partial_result_tx(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        assignment: &Assignment,
        attempt_id: AttemptId,
        version: u32,
        draft: PartialResultDraft,
    ) -> StoreResult<AgentPartialResult> {
        let result = AgentPartialResult {
            schema_version: 1,
            assignment_id: assignment.assignment_id,
            attempt_id,
            repository_id: assignment.repository_id.clone(),
            workspace_id: assignment.workspace_id.clone(),
            version,
            status: PartialResultStatus::Provisional,
            result: draft,
            created_at: Utc::now(),
        };
        sqlx::query(
            "INSERT INTO partial_results (attempt_id, version, body_json) VALUES (?, ?, ?)",
        )
        .bind(attempt_id.to_string())
        .bind(i64::from(version))
        .bind(encode(&result)?)
        .execute(&mut **transaction)
        .await?;
        record_actor_progress_tx(transaction, assignment.assignment_id, attempt_id, result.created_at)
            .await?;
        Ok(result)
    }

    /// Read the latest or an exact immutable version, including historical
    /// attempts. Root scope and assignment/attempt identity share one snapshot.
    /// Without a version, prefer the worker's latest publication to a periodic
    /// host row. Return the observed attempt even when no publication exists.
    pub async fn get_agent_partial_result(
        &self,
        root_session_id: &str,
        assignment_id: AssignmentId,
        attempt_id: Option<AttemptId>,
        version: Option<u32>,
    ) -> StoreResult<(AttemptId, Option<AgentPartialResult>)> {
        if version == Some(0) {
            return Err(StoreError::InvalidAssignment(
                PARTIAL_VERSIONS_START_AT_ONE.into(),
            ));
        }
        let mut transaction = self.pool.begin().await?;
        let assignment = load_assignment_tx(&mut transaction, assignment_id).await?;
        TaskActor::RootSession(root_session_id.to_owned()).require_root_for(&assignment.root_session_id)?;
        let attempt = match attempt_id {
            Some(id) => load_attempt_tx(&mut transaction, id).await?,
            None => load_current_attempt_tx(&mut transaction, assignment_id).await?,
        };
        if attempt.assignment_id != assignment_id {
            return Err(StoreError::InvalidAssignment(
                "partial result attempt belongs to another assignment".into(),
            ));
        }
        let body = match version {
            Some(version) => sqlx::query_as::<_, (i64, String)>(
                "SELECT version, body_json FROM partial_results WHERE attempt_id = ? AND version = ?",
            ).bind(attempt.attempt_id.to_string()).bind(i64::from(version))
                .fetch_optional(&mut *transaction).await?,
            None => {
                let worker = sqlx::query_as::<_, (i64, String)>(
                    "SELECT version, body_json FROM partial_results WHERE attempt_id = ? AND version < ? ORDER BY version DESC LIMIT 1",
                ).bind(attempt.attempt_id.to_string()).bind(i64::from(HOST_PARTIAL_VERSION_BASE))
                    .fetch_optional(&mut *transaction).await?;
                match worker {
                    Some(body) => Some(body),
                    None => sqlx::query_as::<_, (i64, String)>(
                        "SELECT version, body_json FROM partial_results WHERE attempt_id = ? AND version >= ? ORDER BY version DESC LIMIT 1",
                    ).bind(attempt.attempt_id.to_string()).bind(i64::from(HOST_PARTIAL_VERSION_BASE))
                        .fetch_optional(&mut *transaction).await?,
                }
            }
        };
        transaction.commit().await?;
        let result = body.map(|row| checked_partial(&assignment, attempt.attempt_id, row)).transpose()?;
        Ok((attempt.attempt_id, result))
    }
}
