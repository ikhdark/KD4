//! Advisory, attempt-scoped edit provenance. Declarations never gate mutation.
mod baseline;
pub use baseline::EditIntentRequest;

use super::*;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EditIntent {
    pub path: String,
    /// Inclusive source lines at base_revision; None means the entire file.
    pub region: Option<EditIntentRegion>,
    pub base_revision: String,
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EditIntentRegion {
    pub start: u64,
    pub end: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct EditIntentWarning {
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub agent_path: Option<String>,
    pub thread_id: Option<String>,
    pub declared: EditIntent,
    pub competing: EditIntent,
    /// Different baselines have incomparable coordinates: warn conservatively.
    pub same_base_revision: bool,
    /// Additional distinct declaration pairs with the same competing attempt.
    pub omitted_overlaps: usize,
}

impl EditIntentWarning {
    pub const AUTHORITY_NOTICE: &'static str = "Declarations are not locks or overwrite permission";
}

const MAX_EDIT_INTENTS: usize = 128;
const EDIT_INTENTS_NEED_ACTIVE_ATTEMPT: &str = "edit intents require the current active unsealed attempt";

fn too_many_edit_intents() -> String {
    format!("at most {MAX_EDIT_INTENTS} edit intents per declaration")
}

fn edit_intent_overlap_summary(overlaps: usize, active_attempts: usize) -> String {
    format!("Advisory edit-intent overlap: {overlaps} overlaps with {active_attempts} active attempts. {}.", EditIntentWarning::AUTHORITY_NOTICE)
}

fn edit_intent_overlap_with_peer(
    assignment_id: AssignmentId,
    expected_attempt_id: AttemptId,
    peer_assignment: AssignmentId,
    peer_attempt: AttemptId,
    path: &str,
    warning: &str,
) -> String {
    format!("Advisory edit-intent overlap: assignment {assignment_id}, attempt {expected_attempt_id} and assignment {peer_assignment}, attempt {peer_attempt}: {path}. {}. {warning}", EditIntentWarning::AUTHORITY_NOTICE)
}

impl LocalAgentTaskStore {
    /// Replace this attempt's declarations (empty retires them). Selection is
    /// serialized with declaration replacement, not with filesystem mutations.
    pub async fn declare_edit_intents(
        &self,
        actor: TaskActor,
        assignment_id: AssignmentId,
        expected_attempt_id: AttemptId,
        intents: Vec<EditIntent>,
    ) -> StoreResult<Vec<EditIntentWarning>> {
        self.declare_edit_intent_requests(
            actor,
            assignment_id,
            expected_attempt_id,
            intents.into_iter().map(EditIntentRequest::Explicit).collect(),
        ).await
    }

    pub async fn declare_edit_intent_requests(
        &self,
        actor: TaskActor,
        assignment_id: AssignmentId,
        expected_attempt_id: AttemptId,
        mut intents: Vec<EditIntentRequest>,
    ) -> StoreResult<Vec<EditIntentWarning>> {
        let context = validation_context(&self.pool, expected_attempt_id).await?;
        if context.assignment.assignment_id != assignment_id {
            return Err(StoreError::InvalidAssignment(
                "edit intent attempt belongs to another assignment".into(),
            ));
        }
        let root = context.repo_root;
        let normalization_root = root.clone();
        let intents = tokio::task::spawn_blocking(move || {
            if intents.len() > MAX_EDIT_INTENTS {
                return Err(StoreError::InvalidAssignment(too_many_edit_intents()));
            }
            for intent in &mut intents {
                intent.normalize(&normalization_root)?;
            }
            Ok::<_, StoreError>(intents)
        }).await.map_err(|e| StoreError::CorruptData(e.to_string()))??;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let assignment = load_assignment_tx(&mut tx, assignment_id).await?;
        match actor {
            TaskActor::Attempt(id) if id == expected_attempt_id => {}
            TaskActor::Attempt(_) => return Err(StoreError::RootAuthorityRequired),
            actor => actor.require_root_for(&assignment.root_session_id)?,
        }
        let current = load_current_attempt_tx(&mut tx, assignment_id).await?;
        if current.attempt_id != expected_attempt_id
            || current.state != AttemptState::Active
            || current.sealed_at.is_some()
        {
            return Err(StoreError::InvalidAssignment(
                EDIT_INTENTS_NEED_ACTIVE_ATTEMPT.into(),
            ));
        }
        let lookup_root = root.clone();
        let (intents, assignment) = tokio::task::spawn_blocking(move || {
            baseline::resolve(intents, &assignment, &current, &lookup_root)
                .map(|intents| (intents, assignment))
        }).await.map_err(|e| StoreError::CorruptData(e.to_string()))??;
        sqlx::query("DELETE FROM edit_intents WHERE attempt_id = ?")
            .bind(expected_attempt_id.to_string())
            .execute(&mut *tx)
            .await?;
        if intents.is_empty() {
            tx.commit().await?;
            self.notify_wake_waiters();
            return Ok(Vec::new());
        }
        // Drive both selection and lazy retirement from attempts that actually
        // have intents. Unrelated historical attempts are not visited, and
        // assignments of another record version neither compete nor retire.
        let rows = sqlx::query("SELECT i.body_json, a.assignment_id, a.attempt_id, b.agent_path, b.thread_id,
            (a.state = ? AND a.sealed_at IS NULL AND NOT EXISTS (
                SELECT 1 FROM attempts newer WHERE newer.assignment_id = a.assignment_id
                  AND newer.ordinal > a.ordinal
            )) AS live
            FROM edit_intents i CROSS JOIN attempts a ON a.attempt_id = i.attempt_id
            CROSS JOIN assignments s ON s.assignment_id = a.assignment_id
            CROSS JOIN assignment_repositories r ON r.assignment_id = a.assignment_id
            LEFT JOIN agent_task_bindings b ON b.assignment_id = a.assignment_id AND b.attempt_id = a.attempt_id
            WHERE r.workspace_id = ?
              AND CASE WHEN json_valid(s.body_json) THEN json_extract(s.body_json, '$.assignment_record_version') = ? ELSE 0 END
            ORDER BY a.assignment_id, i.ordinal")
            .bind(encode(&AttemptState::Active)?)
            .bind(&context.assignment.workspace_id)
            .bind(ASSIGNMENT_RECORD_VERSION)
            .fetch_all(&mut *tx).await?;
        let mut stale = HashSet::new();
        let mut seen = HashSet::new();
        let mut contenders = Vec::new();
        for row in rows {
            let attempt_id = row.get::<String, _>("attempt_id");
            if !row.get::<bool, _>("live") {
                stale.insert(attempt_id);
                continue;
            }
            let attempt_id = AttemptId::parse(&attempt_id)?;
            let intent: EditIntent = decode(&row.get::<String, _>("body_json"))?;
            if seen.insert((attempt_id, intent.clone())) {
                contenders.push((
                    AssignmentId::parse(&row.get::<String, _>("assignment_id"))?,
                    attempt_id,
                    row.get::<Option<String>, _>("agent_path"),
                    row.get::<Option<String>, _>("thread_id"),
                    intent,
                ));
            }
        }
        for attempt_id in stale {
            sqlx::query("DELETE FROM edit_intents WHERE attempt_id = ?")
                .bind(attempt_id).execute(&mut *tx).await?;
        }
        let (intents, warnings) = tokio::task::spawn_blocking(move || {
            let paths = intents.iter().map(|intent| intent.path.clone())
                .chain(contenders.iter().map(|row| row.4.path.clone())).collect::<Vec<_>>();
            let keys = crate::repo_path_identity_keys(&root, &paths)?;
            let mut by_path = HashMap::<&str, Vec<&EditIntent>>::new();
            for (intent, key) in intents.iter().zip(&keys) {
                by_path.entry(key.as_str()).or_default().push(intent);
            }
            let mut by_peer = BTreeMap::<_, EditIntentWarning>::new();
            for ((assignment_id, attempt_id, agent_path, thread_id, competing), key) in
                contenders.into_iter().zip(keys.iter().skip(intents.len()))
            {
                let Some(declarations) = by_path.get(key.as_str()) else { continue; };
                for &declared in declarations {
                    let same_base = declared.base_revision == competing.base_revision;
                    let overlap = !same_base || match (&declared.region, &competing.region) {
                        (Some(left), Some(right)) => left.start <= right.end && right.start <= left.end,
                        _ => true,
                    };
                    if !overlap { continue; }
                    by_peer.entry((assignment_id, attempt_id)).and_modify(|warning| {
                        warning.omitted_overlaps += 1;
                    }).or_insert_with(|| EditIntentWarning {
                        assignment_id,
                        attempt_id,
                        agent_path: agent_path.clone(),
                        thread_id: thread_id.clone(),
                        declared: declared.clone(),
                        competing: competing.clone(),
                        same_base_revision: same_base,
                        omitted_overlaps: 0,
                    });
                }
            }
            Ok::<_, StoreError>((intents, by_peer.into_values().collect::<Vec<_>>()))
        }).await.map_err(|error| StoreError::CorruptData(error.to_string()))??;
        for (ordinal, intent) in intents.iter().enumerate() {
            sqlx::query(
                "INSERT INTO edit_intents (attempt_id, ordinal, body_json) VALUES (?, ?, ?)",
            )
            .bind(expected_attempt_id.to_string())
            .bind(ordinal as i64)
            .bind(encode(intent)?)
            .execute(&mut *tx)
            .await?;
        }
        // One durable representative per affected peer, not one per pair.
        // The declaring task gets one summary and the caller receives every
        // peer's representative and omitted-count (used for live delivery).
        if !warnings.is_empty() {
            let overlaps: usize = warnings.iter().map(|warning| 1 + warning.omitted_overlaps).sum();
            append_observation_tx(
                &mut tx, &assignment, expected_attempt_id, ObservationKind::Editing,
                edit_intent_overlap_summary(overlaps, warnings.len()),
                None,
            ).await?;
        }
        for warning in &warnings {
            let summary = edit_intent_overlap_with_peer(assignment_id, expected_attempt_id, warning.assignment_id, warning.attempt_id, &warning.declared.path, &encode(warning)?);
            let competing = load_assignment_tx(&mut tx, warning.assignment_id).await?;
            append_observation_tx(
                &mut tx, &competing, warning.attempt_id, ObservationKind::Editing, summary, None,
            ).await?;
        }
        tx.commit().await?;
        self.notify_wake_waiters();
        Ok(warnings)
    }
}
