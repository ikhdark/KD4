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
/// this base, exclusive). They never advance the `expected_version` a worker
/// holds, so a worker's first publication is version 1 whatever host rows exist.
pub const HOST_PARTIAL_VERSION_BASE: u32 = 1_000_000;

/// Worker-declared identity, not host-verified acquisition or freshness proof.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PartialResultSource {
    pub identity: String,
    pub sha256: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PartialResultDraft {
    pub summary: String,
    /// Copy the evidence here, not just a worker-private artifact locator.
    pub evidence: String,
    pub sources: Vec<PartialResultSource>,
    pub limitations: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<WorkerFinding>,
}

/// Original report data is immutable; grouping never replaces an occurrence.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerFinding {
    pub id: String,
    pub defect: String,
    pub trigger: String,
    pub remedy: String,
    pub locations: Vec<String>,
    pub occurrence_count: u64,
    pub evidence: Vec<String>,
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

const FINDING_FIELDS_REQUIRED: &str =
    "findings require unique original IDs, explicit defect/trigger/remedy, locations, positive occurrence counts and distinct retained evidence";

fn partial_result_requirements(min_sources: usize) -> String {
    format!(
        "partial result requires nonempty summary/evidence, {min_sources}-{MAX_PARTIAL_RESULT_SOURCES} source identities with SHA-256 hashes, explicit limitations (empty allowed), and at most {} KiB of JSON",
        MAX_PARTIAL_RESULT_BYTES / 1024,
    )
}

impl PartialResultDraft {
    fn validate(&self, source_required: bool) -> StoreResult<()> {
        let mut ids = HashSet::new();
        for finding in &self.findings {
            if [&finding.id, &finding.defect, &finding.trigger, &finding.remedy]
                .iter().any(|value| value.trim().is_empty())
                || !ids.insert(&finding.id) || finding.occurrence_count == 0
                || finding.locations.is_empty() || finding.evidence.is_empty()
                || finding.locations.iter().chain(&finding.evidence).any(|value| value.trim().is_empty())
            {
                return Err(StoreError::InvalidAssignment(FINDING_FIELDS_REQUIRED.into()));
            }
        }
        if self.summary.trim().is_empty()
            || self.evidence.trim().is_empty()
            || (source_required && self.sources.is_empty())
            || self.sources.len() > MAX_PARTIAL_RESULT_SOURCES
            || self.limitations.iter().any(|value| value.trim().is_empty())
            || self.sources.iter().any(|source| {
                source.identity.trim().is_empty()
                    || source.sha256.len() != 64
                    || !source.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
            || serde_json::to_vec(self)?.len() > MAX_PARTIAL_RESULT_BYTES
        {
            return Err(StoreError::InvalidAssignment(
                partial_result_requirements(usize::from(source_required)),
            ));
        }
        Ok(())
    }
}

const PARTIAL_VERSIONS_START_AT_ONE: &str = "partial result versions start at 1";

const PARTIAL_NO_WORKER_PUBLICATION: &str =
    "No worker publication exists for this attempt; there is no version=0 to read.";
const PARTIAL_ONLY_WHILE_CURRENT: &str =
    "Publish reconciled evidence only if this exact bound attempt is still current and active.";
const PARTIAL_WORKER_RANGE_EXHAUSTED: &str =
    "This attempt's worker publication range is exhausted; no new version can be appended.";

fn exact_partial_result_lookup(assignment_id: AssignmentId, attempt_id: AttemptId, version: u32) -> String {
    format!("agent_task/partial_result with assignment_id={assignment_id}, attempt_id={attempt_id}, version={version}")
}

fn partial_version_conflict(
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    expected_version: u32,
    current_version: u32,
) -> String {
    let mut message = format!(
        "partial result version conflict on assignment_id={assignment_id}, attempt_id={attempt_id}: expected {expected_version}, current worker version {current_version}."
    );
    if current_version == 0 {
        message.push(' ');
        message.push_str(PARTIAL_NO_WORKER_PUBLICATION);
    } else {
        let lookup = exact_partial_result_lookup(assignment_id, attempt_id, current_version);
        message.push_str(&format!(" Read {lookup} and reconcile the draft with the retained publication."));
    }
    if expected_version >= HOST_PARTIAL_VERSION_BASE {
        let first_host_version = HOST_PARTIAL_VERSION_BASE + 1;
        message.push_str(&format!(
            " Version {HOST_PARTIAL_VERSION_BASE} is reserved; host checkpoints numbered from {first_host_version} are not worker versions."
        ));
    }
    if current_version + 1 < HOST_PARTIAL_VERSION_BASE {
        message.push_str(&format!(" {PARTIAL_ONLY_WHILE_CURRENT} Use expected_version={current_version}, never a host checkpoint version."));
    } else {
        message.push(' ');
        message.push_str(PARTIAL_WORKER_RANGE_EXHAUSTED);
    }
    message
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
    /// Compare-and-append under the existing writer lock. An identical replay
    /// of the immediately committed version is idempotent, including lost replies.
    /// `InvalidAssignment` is a draft or version refusal before any write. The
    /// sequence compared with `expected_version` is the worker's own range
    /// (versions below `HOST_PARTIAL_VERSION_BASE`); host rows never enter it.
    pub async fn publish_agent_partial_result(
        &self,
        root_session_id: String,
        attempt_id: AttemptId,
        expected_version: u32,
        draft: PartialResultDraft,
    ) -> StoreResult<AgentPartialResult> {
        draft.validate(/*source_required*/ true)?;
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let attempt = load_attempt_tx(&mut transaction, attempt_id).await?;
        let assignment = load_assignment_tx(&mut transaction, attempt.assignment_id).await?;
        TaskActor::RootSession(root_session_id).require_root_for(&assignment.root_session_id)?;
        let latest = sqlx::query_as::<_, (i64, String)>(
            "SELECT version, body_json FROM partial_results WHERE attempt_id = ? AND version < ? ORDER BY version DESC LIMIT 1",
        ).bind(attempt_id.to_string()).bind(i64::from(HOST_PARTIAL_VERSION_BASE))
            .fetch_optional(&mut *transaction).await?
            .map(|row| checked_partial(&assignment, attempt_id, row)).transpose()?;
        let current_version = latest.as_ref().map_or(0, |result| result.version);
        if current_version != expected_version {
            if let Some(latest) = latest
                && Some(latest.version) == expected_version.checked_add(1)
                && latest.result == draft
            {
                return Ok(latest);
            }
            return Err(StoreError::InvalidAssignment(partial_version_conflict(
                assignment.assignment_id, attempt_id, expected_version, current_version,
            )));
        }
        let version = expected_version.checked_add(1).ok_or_else(version_exhausted)?;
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
        let observation = append_observation_tx(
            &mut transaction, &assignment, attempt_id, ObservationKind::PartialResult,
            provisional_partial_result_notice(version, assignment.assignment_id, attempt_id),
            None,
        ).await?;
        sqlx::query(
            "INSERT INTO partial_result_wake_publications (attempt_id, version, wake_event_id)
             VALUES (?, ?, ?)",
        )
        .bind(attempt_id.to_string())
        .bind(i64::from(version))
        .bind(observation.wake_event_id.to_string())
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        self.notify_wake_waiters();
        Ok(result)
    }

    /// Host-synthesized periodic checkpoint. It is numbered after
    /// `HOST_PARTIAL_VERSION_BASE`, so it never advances the `expected_version`
    /// a worker holds, and it is written only while the attempt has no worker
    /// row: `Ok(None)` means the worker publishes for itself and nothing was
    /// written. The check and the append share one writer-locked transaction.
    pub async fn publish_host_partial_result(
        &self,
        root_session_id: String,
        attempt_id: AttemptId,
        draft: PartialResultDraft,
    ) -> StoreResult<Option<AgentPartialResult>> {
        // A host checkpoint still records its generation when no tool has run.
        draft.validate(/*source_required*/ false)?;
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

    /// Bind successful retrieval to the exact actionable publication, not to
    /// the stream tail or latest attempt. Journal-only rows have no wake to acknowledge.
    pub async fn record_partial_result_consumption(
        &self,
        root_session_id: &str,
        consuming_agent_path: &str,
        results: &[AgentPartialResult],
    ) -> StoreResult<()> {
        let publications = results.iter()
            .filter(|result| result.version < HOST_PARTIAL_VERSION_BASE)
            .map(|result| (result.assignment_id, result.attempt_id, result.version))
            .collect::<Vec<_>>();
        if publications.is_empty() {
            return Ok(());
        }
        let mut transaction = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO partial_result_wake_consumptions (consuming_agent_path, wake_event_id)
             SELECT ?, p.wake_event_id
             FROM json_each(?) AS acquired
             JOIN partial_result_wake_publications p
               ON p.attempt_id = json_extract(acquired.value, '$[1]')
               AND p.version = json_extract(acquired.value, '$[2]')
             JOIN observations o ON o.wake_event_id = p.wake_event_id
               AND o.attempt_id = p.attempt_id
             WHERE o.root_session_id = ? AND o.assignment_id = json_extract(acquired.value, '$[0]')
             ON CONFLICT(consuming_agent_path, wake_event_id) DO NOTHING",
        )
        .bind(consuming_agent_path)
        .bind(encode(&publications)?)
        .bind(root_session_id)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    /// Check only the wake identities in the bounded page the consumer read.
    pub async fn consumed_partial_result_wakes(
        &self,
        consuming_agent_path: &str,
        event_ids: &[WakeEventId],
    ) -> StoreResult<HashSet<WakeEventId>> {
        let ids = event_ids.iter().map(ToString::to_string).collect::<Vec<_>>();
        sqlx::query_scalar::<_, String>(
            "SELECT wake_event_id FROM partial_result_wake_consumptions
             WHERE consuming_agent_path = ?
               AND wake_event_id IN (SELECT value FROM json_each(?))",
        )
        .bind(consuming_agent_path)
        .bind(encode(&ids)?)
        .fetch_all(&self.pool)
        .await?
        .iter()
        .map(|value| parse_persisted_id(value, "partial_result_wake_consumptions.wake_event_id"))
        .collect()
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
