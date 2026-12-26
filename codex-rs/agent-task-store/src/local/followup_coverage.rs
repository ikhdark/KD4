//! Durable owner joins for follow-up coverage. Admission, consumption and a
//! qualifying worker seal are separate facts; never substitute the latest attempt.

use super::*;
use crate::local::gates::gate_matches_verdict_sql;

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
    sealed_gate_rejected: bool,
    pending_gates: Vec<GateKind>,
    superseded: bool,
    reviewed: bool,
    retired: bool,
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

    pub fn needs_gate_review(&self) -> bool {
        !self.retired && self.attempt_state == Some(AttemptState::Completed) && !self.pending_gates.is_empty()
    }

    /// Consumption only commits while active. Pending gates, replaceable
    /// historical verdicts and restorable evidence do not prove a dead end.
    pub fn requires_handoff(&self) -> bool {
        (self.retired && (self.attempt_state != Some(AttemptState::Completed) || !self.pending_gates.is_empty()))
            || self.superseded || self.reviewed || self.sealed_gate_rejected || match self.attempt_state {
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
    pub evidence: Option<String>,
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
    let assignment = load_assignment_for_tx(tx, assignment_id, RecordAccess::Settlement).await?;
    let attempt = load_current_attempt_for_tx(tx, assignment_id, RecordAccess::Settlement).await?;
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
    let (assessed, observed) = source_inspection::assess_tx_with_freshness(
        tx, &assignment, &attempt, &receipt.criterion_results, &receipt.validation_call_ids, false,
    ).await?;
    if observed.fixed_gap {
        return Ok(FollowupSeal::Ineligible);
    }
    let admitted = load_dependency_admissions_tx(tx, assignment_id).await?;
    let mut rechecks = dependencies::DependencyRechecks::default();
    let invalid = dependencies::pinned_dependency_failures_tx(
        tx, &assignment, &admitted, &mut rechecks, &mut DependencyObservation::settlement(),
    ).await?;
    if !invalid.is_empty() {
        return Ok(FollowupSeal::Ineligible);
    }
    if !rechecks.deferred.is_empty() {
        return Ok(FollowupSeal::Deferred);
    }
    // The sender query already requires cleared gates for this exact seal.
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
        let [review, verification] = GateKind::ATTEMPT_SCOPED;
        let mut results = Vec::new();
        let mut seals = HashMap::new();
        let mut after: Option<String> = None;
        loop {
            let rows = sqlx::query(concat!(
                "SELECT f.turn_id, f.call_id, f.message_id, f.consumed_turn_id,
                        f.assignment_id, f.attempt_id
                 FROM followup_coverage f JOIN attempts a ON a.attempt_id = f.attempt_id
                 JOIN assignments s ON s.assignment_id = f.assignment_id
                 WHERE f.root_session_id = ? AND f.sender_thread_id = ?
                   AND (? IS NULL OR f.message_id = ?)
                   AND s.root_session_id = f.root_session_id
                   AND (? IS NULL OR f.message_id > ?)
                   AND CASE WHEN json_valid(s.body_json)
                            THEN json_extract(s.body_json, '$.assignment_record_version') = ?
                            OR (json_extract(s.body_json, '$.assignment_record_version') = ?
                                AND json_extract(s.body_json, '$.assignment_kind') IN ('scoped_write', 'read_only')
                                AND json_extract(s.body_json, '$.relation') IS NULL
                                AND NOT COALESCE(json_extract(s.body_json, '$.independent_review'), 0)
                                AND NOT COALESCE(json_extract(s.body_json, '$.independent_verification'), 0))
                            ELSE 0 END
                   AND f.consumed_turn_id IS NOT NULL AND f.reviewed = 0
                   AND a.state = ?
                   AND NOT EXISTS (SELECT 1 FROM attempts newer WHERE newer.assignment_id = a.assignment_id
                                   AND newer.ordinal > a.ordinal)
                   AND NOT EXISTS (SELECT 1 FROM gates g WHERE g.assignment_id = a.assignment_id
                                   AND (g.status NOT IN (?, ?) OR (g.kind IN (?, ?) AND NOT ", gate_matches_verdict_sql!(), ")))
                 ORDER BY f.message_id LIMIT ?",
            ))
            .bind(root_session_id)
            .bind(sender_thread_id)
            .bind(exact).bind(exact)
            .bind(after.as_deref())
            .bind(after.as_deref())
            .bind(ASSIGNMENT_RECORD_VERSION)
            .bind(RETIRED_ASSIGNMENT_RECORD_VERSION)
            .bind(encode(&AttemptState::Completed)?)
            .bind(encode(&GateStatus::Passed)?)
            .bind(encode(&GateStatus::Waived)?)
            .bind(encode(&review)?)
            .bind(encode(&verification)?)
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
                let seal = match seals.entry((assignment_id, attempt_id)) {
                    hash_map::Entry::Occupied(entry) => *entry.get(),
                    hash_map::Entry::Vacant(entry) => {
                        *entry.insert(match followup_seal_tx(tx, assignment_id, attempt_id).await {
                            // This contract cannot be re-admitted. Leave its obligation
                            // open for handoff without blocking unrelated settlements.
                            Err(StoreError::RetiredReview) => FollowupSeal::Ineligible,
                            Err(error) if error.is_assignment_local_read_failure() => {
                                tracing::warn!(target: LOCAL_TRACE_TARGET, %assignment_id, %attempt_id, %error, "follow-up seal unavailable; row left open");
                                FollowupSeal::Deferred
                            }
                            result => result?,
                        })
                    }
                };
                let message_id: String = row.try_get("message_id")?;
                let consumed_turn_id: String = row.try_get("consumed_turn_id")?;
                let evidence = match seal {
                    // The consumer marks every returned row reviewed. Never
                    // retire a restorable observation as an immutable failure.
                    FollowupSeal::Deferred => continue,
                    FollowupSeal::Ineligible => None,
                    FollowupSeal::Eligible(assignment_kind, scope) => Some(followup_consumed_evidence(assignment_kind, assignment_id, attempt_id, &message_id, &consumed_turn_id, scope)),
                };
                results.push(FollowupSettlement {
                    assignment_id,
                    attempt_id,
                    turn_id: row.try_get("turn_id")?,
                    call_id: row.try_get("call_id")?,
                    message_id,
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
        let [review, verification] = GateKind::ATTEMPT_SCOPED;
        let [failed, changes_requested, violated] = GateStatus::REJECTED;
        let rows = sqlx::query(concat!(
            "SELECT f.coverage_id, f.assignment_id, f.attempt_id, f.call_id, f.message_id,
                    f.consumed_turn_id, f.reviewed, a.state,
                    CASE WHEN json_valid(s.body_json) THEN json_extract(s.body_json, '$.assignment_record_version') = ? ELSE 0 END AS retired,
                    EXISTS (SELECT 1 FROM gates g WHERE g.assignment_id = a.assignment_id
                            AND g.status IN (?, ?, ?)
                            AND (g.kind NOT IN (?, ?) OR ", gate_matches_verdict_sql!(), ")) AS sealed_gate_rejected,
                    (SELECT json_group_array(json(g.kind)) FROM gates g
                     WHERE g.assignment_id = a.assignment_id
                       AND ((g.kind IN (?, ?) AND NOT ", gate_matches_verdict_sql!(), ") OR g.status = ?)) AS pending_gates,
                    EXISTS (SELECT 1 FROM attempts newer WHERE newer.assignment_id = a.assignment_id
                            AND newer.ordinal > a.ordinal) AS superseded
             FROM followup_coverage f
             LEFT JOIN assignments s ON s.assignment_id = f.assignment_id AND s.root_session_id = f.root_session_id
               AND CASE WHEN json_valid(s.body_json)
                        THEN json_extract(s.body_json, '$.assignment_record_version') IN (?, ?)
                        ELSE 0 END
             LEFT JOIN attempts a ON a.attempt_id = f.attempt_id AND a.assignment_id = s.assignment_id
             WHERE f.root_session_id = ? AND f.sender_thread_id = ?
               AND f.coverage_id IN (SELECT value FROM json_each(?))",
        ))
        .bind(RETIRED_ASSIGNMENT_RECORD_VERSION)
        .bind(encode(&failed)?)
        .bind(encode(&changes_requested)?)
        .bind(encode(&violated)?)
        .bind(encode(&review)?)
        .bind(encode(&verification)?)
        .bind(encode(&review)?)
        .bind(encode(&verification)?)
        .bind(encode(&GateStatus::Pending)?)
        .bind(ASSIGNMENT_RECORD_VERSION)
        .bind(RETIRED_ASSIGNMENT_RECORD_VERSION)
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
                // Missing legacy registrations remain owner-managed; retired
                // gates and attempts are visible only to diagnose handoff.
                attempt_state: row.try_get::<Option<&str>, _>("state")?.map(decode).transpose()?,
                pending_gates: decode(row.try_get::<&str, _>("pending_gates")?)?,
                sealed_gate_rejected: row.try_get("sealed_gate_rejected")?,
                superseded: row.try_get("superseded")?,
                retired: row.try_get("retired")?,
                reviewed: row.try_get("reviewed")?,
            }))
        }).collect()
    }

    /// Compatibility fence for a retained sender plan from before the
    /// native-follow-up marker was included in plan snapshots.
    pub async fn owns_followup_coverage(
        &self,
        root_session_id: &str,
        sender_thread_id: &str,
        coverage_id: &str,
    ) -> StoreResult<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM followup_coverage
                            WHERE root_session_id = ? AND sender_thread_id = ? AND coverage_id = ?)",
        )
        .bind(root_session_id)
        .bind(sender_thread_id)
        .bind(coverage_id)
        .fetch_one(&self.pool)
        .await?)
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
                lock_attempt_for_tx(&mut tx, row.attempt_id, RecordAccess::Settlement).await.map_err(source_promotion_error)?;
            }
            sqlx::query("UPDATE followup_coverage SET reviewed = 1 WHERE message_id = ?")
                .bind(&row.message_id).execute(&mut *tx).await?;
            Ok(Some((row, tx)))
        })).await
    }
}
