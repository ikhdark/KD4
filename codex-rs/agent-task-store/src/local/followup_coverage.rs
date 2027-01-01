//! Durable owner joins for follow-up coverage. Admission, consumption and a
//! qualifying worker seal are separate facts; never substitute the latest attempt.

use super::*;

pub struct FollowupCoverage<'a> {
    pub root_session_id: &'a str,
    pub sender_thread_id: &'a str,
    pub turn_id: &'a str,
    pub call_id: &'a str,
    pub coverage_id: &'a str,
    pub receiver_thread_id: &'a str,
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub message_id: &'a str,
}

/// A sender-side observation, not a delivery receipt or settlement authority.
#[derive(Serialize)]
pub struct FollowupStatus {
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    call_id: String,
    message_id: String,
    consumed_turn_id: Option<String>,
    attempt_state: Option<AttemptState>,
    superseded: bool,
    reviewed: bool,
}

impl FollowupStatus {
    pub fn original_call_id(&self) -> &str {
        &self.call_id
    }

    pub fn observed(&self) -> bool {
        self.attempt_state.is_some()
    }

    pub fn observed_attempt(&self) -> Option<(AssignmentId, AttemptId)> {
        self.observed().then_some((self.assignment_id, self.attempt_id))
    }

    /// Consumption only commits while active. Restorable evidence does not prove a dead end.
    pub fn requires_handoff(&self) -> bool {
        self.superseded || self.reviewed || match self.attempt_state {
            Some(AttemptState::Active) | None => false,
            Some(AttemptState::Completed) => self.consumed_turn_id.is_none(),
            Some(AttemptState::NeedsMain | AttemptState::Violated | AttemptState::Abandoned) => true,
        }
    }
}

pub struct FollowupSettlement {
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub turn_id: String,
    pub call_id: String,
    pub message_id: String,
    /// The attempt read the message and then completed its contract.
    pub completed: bool,
    pub evidence: String,
}

#[derive(Clone, Copy)]
enum FollowupSeal {
    Ineligible,
    Deferred,
    Eligible(AssignmentKind, codex_verification::delegation::ReceiptScope),
}

async fn followup_seal_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
) -> StoreResult<FollowupSeal> {
    let assignment = load_assignment_tx(tx, assignment_id).await?;
    let attempt = load_current_attempt_tx(tx, assignment_id).await?;
    if attempt.attempt_id != attempt_id || attempt.assignment_id != assignment_id {
        return Err(StoreError::CorruptData(
            "follow-up coverage attempt belongs to another assignment".into(),
        ));
    }
    let Some((receipt, _)) = load_receipt_tx(tx, &attempt).await? else {
        return Ok(FollowupSeal::Ineligible);
    };
    if !receipt.completes_current_contract(&assignment, &attempt) {
        return Ok(FollowupSeal::Ineligible);
    }
    let (assessed, observed) = source_inspection::assess_tx(
        tx, &assignment, &attempt, &receipt.criterion_results,
        &mut source_inspection::SourceObservation::default(),
    ).await?;
    if observed.fixed_gap {
        return Ok(FollowupSeal::Ineligible);
    }
    let admitted = load_dependency_admissions_tx(tx, assignment_id).await?;
    let mut rechecks = dependencies::DependencyRechecks::default();
    let invalid = dependencies::pinned_dependency_failures_tx(
        tx, &assignment, &admitted, &mut rechecks, &mut DependencyObservation::default(),
    ).await?;
    if !invalid.is_empty() {
        return Ok(FollowupSeal::Ineligible);
    }
    if !rechecks.deferred.is_empty() {
        return Ok(FollowupSeal::Deferred);
    }
    // Consumption can settle custody only, never an assessment of the work.
    Ok(crate::model::delegation::applicable_scope(&assignment, &attempt, &assessed)
        .map_or(FollowupSeal::Deferred, |scope| FollowupSeal::Eligible(assignment.assignment_kind, scope)))
}

const FOLLOWUP_COVERAGE_DISAGREES: &str = "follow-up registration and sender coverage disagree";
const FOLLOWUP_COVERAGE_CHANGED: &str = "follow-up coverage no longer belongs to this active attempt";

fn followup_ownership_conflict(reason: &str, record: &FollowupCoverage<'_>) -> StoreError {
    StoreError::InvalidAssignment(format!(
        "{reason}: sender turn {}, call {}, coverage_id {}, message_id {}, assignment_id {}, attempt_id {}. Keep any unresolved original dispatch open; do not send a new followup_task to reconcile this mismatch.",
        record.turn_id, record.call_id, record.coverage_id, record.message_id,
        record.assignment_id, record.attempt_id,
    ))
}

/// Closes the delivery only. What the attempt left open is reported with its result.
fn followup_ended_evidence(attempt_id: AttemptId, message_id: &str, state: AttemptState, superseded: bool) -> String {
    let end = if superseded { "was replaced by a later attempt".to_string() } else { format!("ended as {}", state.as_str()) };
    format!("Delivered, not completed: attempt {attempt_id}, which follow-up {message_id} was for, {end}.")
}

fn followup_consumed_evidence(
    assignment_kind: impl std::fmt::Debug,
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    message_id: &str,
    consumed_turn_id: &str,
    scope: impl std::fmt::Display,
) -> String {
    format!("{assignment_kind:?} assignment {assignment_id} attempt {attempt_id} durably consumed follow-up {message_id} in receiver turn {consumed_turn_id} before sealing a completed receipt. {scope}")
}

impl LocalAgentTaskStore {
    /// Register custody before mailbox admission. The same identity can be
    /// retried, but never rebound to a different receiver or attempt.
    /// A missing sender row and an existing registration can mean rollback.
    /// Neither that mismatch nor the converse authorizes a new dispatch.
    pub async fn register_followup_dispatch(
        &self, record: FollowupCoverage<'_>, new_coverage: bool,
    ) -> StoreResult<()> {
        let mut tx = self.pool.begin().await?;
        let assignment_id = record.assignment_id.to_string();
        let attempt_id = record.attempt_id.to_string();
        let inserted = sqlx::query(
            "INSERT INTO followup_coverage (
                root_session_id, sender_thread_id, turn_id, call_id, coverage_id,
                receiver_thread_id, assignment_id, attempt_id, message_id)
             SELECT s.root_session_id, ?, ?, ?, ?, ?, a.assignment_id, a.attempt_id, ?
             FROM attempts a JOIN assignments s ON s.assignment_id = a.assignment_id
             WHERE a.attempt_id = ? AND a.assignment_id = ? AND s.root_session_id = ?
               AND a.state = ?
             ON CONFLICT DO NOTHING",
        )
        .bind(record.sender_thread_id)
        .bind(record.turn_id)
        .bind(record.call_id)
        .bind(record.coverage_id)
        .bind(record.receiver_thread_id)
        .bind(record.message_id)
        .bind(&attempt_id)
        .bind(&assignment_id)
        .bind(record.root_session_id)
        .bind(encode(&AttemptState::Active)?)
        .execute(&mut *tx)
        .await?;
        let fresh = inserted.rows_affected() != 0;
        if new_coverage != fresh {
            return Err(followup_ownership_conflict(FOLLOWUP_COVERAGE_DISAGREES, &record));
        }
        if !fresh {
            let same: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM followup_coverage WHERE message_id = ?
                 AND root_session_id = ? AND sender_thread_id = ? AND turn_id = ?
                 AND call_id = ? AND coverage_id = ? AND receiver_thread_id = ?
                 AND assignment_id = ? AND attempt_id = ?)",
            )
            .bind(record.message_id)
            .bind(record.root_session_id)
            .bind(record.sender_thread_id)
            .bind(record.turn_id)
            .bind(record.call_id)
            .bind(record.coverage_id)
            .bind(record.receiver_thread_id)
            .bind(&assignment_id)
            .bind(&attempt_id)
            .fetch_one(&mut *tx)
            .await?;
            if !same {
                return Err(followup_ownership_conflict(FOLLOWUP_COVERAGE_CHANGED, &record));
            }
        }
        // Validate the current record in the same transaction as the admission.
        load_assignment_tx(&mut tx, record.assignment_id).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Only the receiver's durable history commit can publish this fact. The
    /// active-state predicate is part of the write: a receipt already sealed
    /// before this commit cannot qualify, even under another runtime process.
    pub async fn confirm_followup_consumption(
        &self,
        receiver_thread_id: &str,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
        message_id: &str,
        receiver_turn_id: &str,
    ) -> StoreResult<()> {
        let mut tx = self.pool.begin().await?;
        let updated = sqlx::query(
            "UPDATE followup_coverage SET consumed_turn_id = ?
             WHERE message_id = ? AND receiver_thread_id = ?
               AND assignment_id = ? AND attempt_id = ? AND consumed_turn_id IS NULL
               AND EXISTS (SELECT 1 FROM attempts a
                           WHERE a.attempt_id = followup_coverage.attempt_id
                             AND a.state = ?)",
        )
        .bind(receiver_turn_id)
        .bind(message_id)
        .bind(receiver_thread_id)
        .bind(assignment_id.to_string())
        .bind(attempt_id.to_string())
        .bind(encode(&AttemptState::Active)?)
        .execute(&mut *tx)
        .await?;
        if updated.rows_affected() != 0 {
            load_assignment_tx(&mut tx, assignment_id).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Read only consumed rows belonging to this sender and sealed against the
    /// exact attempt. The relational receipt loader validates its native seal.
    pub async fn pending_followup_settlements(
        &self,
        root_session_id: &str,
        sender_thread_id: &str,
    ) -> StoreResult<Vec<FollowupSettlement>> {
        let mut tx = self.pool.begin().await?;
        let ready = Self::followup_settlements_tx(&mut tx, root_session_id, sender_thread_id, None).await?;
        tx.commit().await?;
        Ok(ready)
    }

    async fn followup_settlements_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        root_session_id: &str,
        sender_thread_id: &str,
        exact: Option<&str>,
    ) -> StoreResult<Vec<FollowupSettlement>> {
        const PAGE_SIZE: usize = 64;
        let mut results = Vec::new();
        let mut seals = HashMap::new();
        let mut after: Option<String> = None;
        loop {
            let rows = sqlx::query(concat!(
                "SELECT f.turn_id, f.call_id, f.message_id, f.consumed_turn_id,
                        f.assignment_id, f.attempt_id, a.state,
                        EXISTS (SELECT 1 FROM attempts newer WHERE newer.assignment_id = a.assignment_id
                                AND newer.ordinal > a.ordinal) AS superseded
                 FROM followup_coverage f JOIN attempts a ON a.attempt_id = f.attempt_id
                 JOIN assignments s ON s.assignment_id = f.assignment_id
                 WHERE f.root_session_id = ? AND f.sender_thread_id = ?
                   AND (? IS NULL OR f.message_id = ?)
                   AND s.root_session_id = f.root_session_id
                   AND (? IS NULL OR f.message_id > ?)
                   AND CASE WHEN json_valid(s.body_json)
                            THEN json_extract(s.body_json, '$.assignment_record_version') = ?
                            ELSE 0 END
                   AND f.reviewed = 0
                   AND a.state <> ?
                 ORDER BY f.message_id LIMIT ?",
            ))
            .bind(root_session_id)
            .bind(sender_thread_id)
            .bind(exact).bind(exact)
            .bind(after.as_deref())
            .bind(after.as_deref())
            .bind(ASSIGNMENT_RECORD_VERSION)
            .bind(encode(&AttemptState::Active)?)
            .bind(PAGE_SIZE as i64)
            .fetch_all(&mut **tx)
            .await?;
            let full_page = rows.len() == PAGE_SIZE;
            after = rows.last().map(|row| row.try_get("message_id")).transpose()?;
            for row in rows {
                let ids = || {
                    Ok::<_, StoreError>((
                        parse_persisted_id(row.try_get::<&str, _>("assignment_id")?, "followup_coverage.assignment_id")?,
                        parse_persisted_id(row.try_get::<&str, _>("attempt_id")?, "followup_coverage.attempt_id")?,
                    ))
                };
                let (assignment_id, attempt_id) = match ids() {
                    Ok(ids) => ids,
                    Err(error) if error.is_assignment_local_read_failure() => {
                        tracing::warn!(target: LOCAL_TRACE_TARGET, %error, "follow-up coverage identity unavailable; row left open");
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                let message_id: String = row.try_get("message_id")?;
                let consumed_turn_id: Option<String> = row.try_get("consumed_turn_id")?;
                let state: AttemptState = decode(row.try_get::<&str, _>("state")?)?;
                let superseded: bool = row.try_get("superseded")?;
                let Some(consumed_turn_id) = consumed_turn_id.filter(|_| state == AttemptState::Completed && !superseded) else {
                    results.push(FollowupSettlement {
                        assignment_id,
                        attempt_id,
                        turn_id: row.try_get("turn_id")?,
                        call_id: row.try_get("call_id")?,
                        evidence: followup_ended_evidence(attempt_id, &message_id, state, superseded),
                        message_id,
                        completed: false,
                    });
                    continue;
                };
                let seal = match seals.entry((assignment_id, attempt_id)) {
                    hash_map::Entry::Occupied(entry) => *entry.get(),
                    hash_map::Entry::Vacant(entry) => {
                        *entry.insert(match followup_seal_tx(tx, assignment_id, attempt_id).await {
                            Err(error) if error.is_assignment_local_read_failure() => {
                                tracing::warn!(target: LOCAL_TRACE_TARGET, %assignment_id, %attempt_id, %error, "follow-up seal unavailable; row left open");
                                FollowupSeal::Deferred
                            }
                            result => result?,
                        })
                    }
                };
                let (completed, evidence) = match seal {
                    // The consumer marks every returned row reviewed. Never
                    // retire a restorable observation as an immutable failure.
                    FollowupSeal::Deferred => continue,
                    FollowupSeal::Ineligible => (false, followup_ended_evidence(attempt_id, &message_id, state, superseded)),
                    FollowupSeal::Eligible(assignment_kind, scope) => (true, followup_consumed_evidence(assignment_kind, assignment_id, attempt_id, &message_id, &consumed_turn_id, scope)),
                };
                results.push(FollowupSettlement {
                    assignment_id,
                    attempt_id,
                    turn_id: row.try_get("turn_id")?,
                    call_id: row.try_get("call_id")?,
                    message_id,
                    completed,
                    evidence,
                });
            }
            // Complete the sender snapshot even when earlier pages produced work.
            if !full_page {
                break;
            }
        }
        Ok(results)
    }
    /// Read the original bindings even for unconsumed, superseded or already
    /// reviewed dispatches. No newer receipt can stand in for the bound attempt.
    pub async fn followup_statuses(
        &self,
        root_session_id: &str,
        sender_thread_id: &str,
        ids: &[&str],
    ) -> StoreResult<BTreeMap<String, FollowupStatus>> {
        let rows = sqlx::query(concat!(
            "SELECT f.coverage_id, f.assignment_id, f.attempt_id, f.call_id, f.message_id,
                    f.consumed_turn_id, f.reviewed, a.state,
                    EXISTS (SELECT 1 FROM attempts newer WHERE newer.assignment_id = a.assignment_id
                            AND newer.ordinal > a.ordinal) AS superseded
             FROM followup_coverage f
             LEFT JOIN assignments s ON s.assignment_id = f.assignment_id AND s.root_session_id = f.root_session_id
               AND CASE WHEN json_valid(s.body_json)
                        THEN json_extract(s.body_json, '$.assignment_record_version') = ?
                        ELSE 0 END
             LEFT JOIN attempts a ON a.attempt_id = f.attempt_id AND a.assignment_id = s.assignment_id
             WHERE f.root_session_id = ? AND f.sender_thread_id = ?
               AND f.coverage_id IN (SELECT value FROM json_each(?))",
        ))
        .bind(ASSIGNMENT_RECORD_VERSION)
        .bind(root_session_id)
        .bind(sender_thread_id)
        .bind(encode(&ids)?)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(|row| {
            Ok((row.try_get("coverage_id")?, FollowupStatus {
                assignment_id: AssignmentId::parse(row.try_get::<&str, _>("assignment_id")?)?,
                attempt_id: AttemptId::parse(row.try_get::<&str, _>("attempt_id")?)?,
                call_id: row.try_get("call_id")?,
                message_id: row.try_get("message_id")?,
                consumed_turn_id: row.try_get("consumed_turn_id")?,
                // A dispatch without a readable assignment stays owner-managed.
                attempt_state: row.try_get::<Option<&str>, _>("state")?.map(decode).transpose()?,
                superseded: row.try_get("superseded")?,
                reviewed: row.try_get("reviewed")?,
            }))
        }).collect()
    }

    /// Caller owns plan publication and history. Recheck the exact row and
    /// promote its snapshot before publishing. A failed publication drops
    /// this transaction without acknowledging the delivery.
    pub async fn guard_followup_settlement(
        &self, root: &str, sender: &str, expected: &FollowupSettlement,
    ) -> StoreResult<Option<(FollowupSettlement, sqlx::Transaction<'static, sqlx::Sqlite>)>> {
        source_sensitive_write(|eager| Box::pin(async move {
            let mut tx = self.pool.begin_with(
                if eager { "BEGIN IMMEDIATE" } else { "BEGIN DEFERRED" }
            ).await?;
            let Some(row) = Self::followup_settlements_tx(
                &mut tx, root, sender, Some(&expected.message_id),
            ).await?.pop() else { return Ok(None); };
            if row.assignment_id != expected.assignment_id || row.attempt_id != expected.attempt_id
                || row.turn_id != expected.turn_id || row.call_id != expected.call_id
            {
                return Ok(None);
            }
            if !eager {
                lock_attempt_tx(&mut tx, row.attempt_id).await.map_err(source_promotion_error)?;
            }
            sqlx::query("UPDATE followup_coverage SET reviewed = 1 WHERE message_id = ?")
                .bind(&row.message_id).execute(&mut *tx).await?;
            Ok(Some((row, tx)))
        })).await
    }
}
