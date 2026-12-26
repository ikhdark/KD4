//! Validate and seal worker receipts, including their cited evidence and changes.
use std::collections::BTreeSet;

use super::*;
pub(super) use stored_receipt::insert_receipt_tx;
pub(super) use stored_receipt::load_receipt_tx;
pub(super) use stored_receipt::seal_active_receipt_tx;
use declared_changes::validate_declared_changes_tx;

mod declared_changes;
mod host_recorded;
mod stored_receipt;

const COMPLETED_RECEIPT_HAS_BLOCKERS: &str = "completed typed receipts cannot carry unresolved blockers";

impl LocalAgentTaskStore {
    pub(super) async fn submit_agent_receipt_impl(
        &self,
        attempt_id: AttemptId,
        draft: ReceiptDraft,
        host_completion: Option<(String, String)>,
    ) -> StoreResult<AgentReceipt> {
        source_sensitive_write(|eager| {
            Box::pin(self.publish_agent_receipt(
                attempt_id, draft.clone(), host_completion.as_ref(), eager,
            ))
        }).await
    }

    async fn publish_agent_receipt(
        &self,
        attempt_id: AttemptId,
        mut draft: ReceiptDraft,
        host_completion: Option<&(String, String)>,
        eager: bool,
    ) -> StoreResult<AgentReceipt> {
        if let Some((origin, summary)) = host_completion {
            validate_host_completion_observation(origin, summary, None)?;
        }
        crate::model::validate_nonempty("receipt summary", &draft.summary)?;
        let capsule_snapshot = if draft.status == AgentStatusClaim::Completed {
            let body: String = sqlx::query_scalar("SELECT assignments.body_json FROM assignments JOIN attempts USING (assignment_id) WHERE attempt_id = ?")
                .bind(attempt_id.to_string()).fetch_optional(&self.pool).await?
                .ok_or(StoreError::AttemptNotFound(attempt_id))?;
            let mut assignment = decode_assignment(&body)?;
            let lease = try_capsule_lease(task_capsule_path(&self.coordination_root, assignment.assignment_id).with_extension("lock")).await?
                .ok_or_else(|| StoreError::InvalidTaskCapsule("capsule publication or recovery is still active".into()))?;
            hydrate_task_capsule(&self.pool, &self.coordination_root, &mut assignment).await?;
            Some((assignment, lease))
        } else { None };
        let mut transaction = self.pool.begin_with(
            if eager { "BEGIN IMMEDIATE" } else { "BEGIN DEFERRED" }
        ).await?;
        let attempt = load_attempt_tx(&mut transaction, attempt_id).await?;
        if attempt.state.is_terminal() || attempt.sealed_at.is_some() {
            return Err(StoreError::AttemptSealed(attempt_id));
        }
        let current = load_current_attempt_tx(&mut transaction, attempt.assignment_id).await?;
        if current.attempt_id != attempt_id {
            return Err(StoreError::AttemptNotActive(attempt_id));
        }
        if sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM receipts WHERE attempt_id = ?")
            .bind(attempt_id.to_string())
            .fetch_one(&mut *transaction)
            .await?
            != 0
        {
            return Err(StoreError::ReceiptAlreadySealed(attempt_id));
        }
        let assignment = load_assignment_tx(&mut transaction, attempt.assignment_id).await?;
        if capsule_snapshot.as_ref().is_some_and(|(snapshot, _)| snapshot.task_capsule != assignment.task_capsule) {
            return Err(StoreError::InvalidTaskCapsule("capsule authority changed before completion".into()));
        }
        if draft.status == AgentStatusClaim::Completed {
            if !draft.blockers.is_empty() {
                return Err(StoreError::CriterionResultsInvalid(
                    COMPLETED_RECEIPT_HAS_BLOCKERS.into(),
                ));
            }
            let admissions = load_dependency_admissions_tx(&mut transaction, assignment.assignment_id).await?;
            let blockers = dependency_authority_blockers_tx(&mut transaction, &assignment, &admissions).await?;
            if !blockers.is_empty() {
                return Err(StoreError::DependencyBlocked { blockers });
            }
        }
        crate::require_write_contract(&assignment, attempt.amendment.as_ref())?;
        validate_criterion_results(&assignment, attempt.amendment.as_ref(), &draft)?;
        validate_receipt_citations_tx(&mut transaction, attempt_id, &draft.validation_call_ids).await?;
        let assessments = source_inspection::assess_tx(
            &mut transaction, &assignment, &attempt, &draft.criterion_results,
            &draft.validation_call_ids, false,
        ).await?;
        source_inspection::require_passed(
            &assessments, &draft.criterion_results, draft.status,
            &effective_criteria(&assignment, attempt.amendment.as_ref()),
        )?;
        let handoff_source_manifest = if draft.status == AgentStatusClaim::Completed {
            validate_declared_changes_tx(&mut transaction, &assignment, &attempt, &mut draft).await?
        } else {
            host_recorded::append_patched(&mut draft);
            None
        };
        let dispatch_manifest_sha256 = if handoff_source_manifest.is_some() {
            Some(crate::dispatch_manifest(&assignment, attempt.amendment.as_ref())?.sha256)
        } else { None };
        let evidence_epoch = 0;
        if !eager {
            lock_attempt_tx(&mut transaction, attempt_id).await.map_err(source_promotion_error)?;
        }
        let receipt = AgentReceipt {
            assignment_id: attempt.assignment_id,
            attempt_id,
            status: draft.status,
            preserved_amendment_contract: attempt.amendment.is_some().then_some(true),
            summary: draft.summary,
            criterion_results: draft.criterion_results,
            declared_changes: draft.declared_changes,
            validation_call_ids: draft.validation_call_ids,
            blockers: draft.blockers,
            risks: draft.risks,
            next_action: draft.next_action,
            evidence_epoch,
            dispatch_manifest_sha256,
            handoff_source_manifest,
            sealed_at: Utc::now(),
        };
        let mut state = receipt.status.attempt_state();
        if state == AttemptState::Completed
            && gates::has_negative_verdict_tx(&mut transaction, attempt_id).await?
        {
            state = AttemptState::NeedsMain;
        }
        seal_active_receipt_tx(&mut transaction, &receipt, state).await?;
        gates::finish_sealed_task_tx(&mut transaction, attempt.assignment_id, state).await?;
        if let Some((origin, summary)) = host_completion {
            append_host_completion_tx(
                &mut transaction, &assignment, attempt_id, origin.clone(), summary.clone(), None,
            ).await?;
        }
        append_observation_tx(
            &mut transaction,
            &assignment,
            attempt_id,
            if state == AttemptState::NeedsMain { ObservationKind::NeedsMain }
            else { receipt_observation_kind(receipt.status) },
            "agent receipt sealed".to_string(),
            None,
        )
        .await?;

        transaction.commit().await?;
        Ok(receipt)
    }

    pub fn submit_agent_receipt(
        &self,
        attempt_id: AttemptId,
        receipt: ReceiptDraft,
    ) -> TaskStoreFuture<'_, AgentReceipt> {
        Box::pin(async move {
            let result = self
                .submit_agent_receipt_impl(attempt_id, receipt, None)
                .await;
            if result.is_ok() {
                self.notify_wake_waiters();
            }
            result
        })
    }
}

pub(super) fn abandoned_receipt(
    assignment: &Assignment,
    attempt: &Attempt,
    summary: String,
    risks: Vec<String>,
    sealed_at: chrono::DateTime<Utc>,
) -> AgentReceipt {
    let criterion_results = effective_criteria(assignment, attempt.amendment.as_ref())
        .iter()
        .map(|criterion| crate::CriterionResult {
            evidence_ref: None,
            criterion_id: criterion.id.clone(),
            status: CriterionStatus::NotRun,
            evidence: None,
        })
        .collect();
    AgentReceipt {
        assignment_id: assignment.assignment_id,
        attempt_id: attempt.attempt_id,
        status: AgentStatusClaim::Abandoned,
        preserved_amendment_contract: None,
        summary,
        criterion_results,
        declared_changes: Vec::new(),
        validation_call_ids: Vec::new(),
        blockers: Vec::new(),
        risks,
        next_action: None,
        evidence_epoch: 0,
        dispatch_manifest_sha256: None,
        handoff_source_manifest: None,
        sealed_at,
    }
}

async fn validate_receipt_citations_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
    citations: &[String],
) -> StoreResult<()> {
    if citations.is_empty() {
        return Ok(());
    }
    let unique = citations.iter().collect::<HashSet<_>>();
    if unique.len() != citations.len() {
        return Err(StoreError::CriterionResultsInvalid("duplicate validation call citations".into()));
    }
    let rows = sqlx::query(
        "SELECT citation.value AS call_id, v.attempt_id, v.status FROM json_each(?) AS citation
         LEFT JOIN validation_calls AS v ON v.call_id = citation.value",
    )
    .bind(encode(&citations)?)
    .fetch_all(&mut **transaction).await?;
    let owner = attempt_id.to_string();
    let mut unowned = Vec::new();
    let mut unsettled = Vec::new();
    for row in rows {
        let call_id = row.get::<String, _>("call_id");
        if row.get::<Option<String>, _>("attempt_id").as_deref() != Some(owner.as_str()) {
            unowned.push(call_id);
        } else if !decode::<ValidationCallStatus>(&row.get::<String, _>("status"))?.is_terminal() {
            unsettled.push(call_id);
        }
    }
    if !unowned.is_empty() {
        return Err(StoreError::ValidationCallOwnership { call_ids: unowned });
    }
    if !unsettled.is_empty() {
        return Err(StoreError::ValidationCallStatusInvalid { call_ids: unsettled });
    }
    Ok(())
}

const EVERY_CRITERION_ONCE: &str = "every criterion must appear exactly once";
const MAX_REPORTED_CRITERION_IDS: usize = 5;
const MAX_CRITERION_ID_CHARS: usize = 64;

fn criterion_id_preview(id: &str) -> String {
    match id.char_indices().nth(MAX_CRITERION_ID_CHARS) {
        Some((boundary, _)) => format!("{:?}…", &id[..boundary]),
        None => format!("{id:?}"),
    }
}

fn append_criterion_id_group<'a>(
    message: &mut String,
    label: &str,
    mut ids: impl Iterator<Item = &'a str>,
) {
    let mut shown = ids.by_ref().take(MAX_REPORTED_CRITERION_IDS)
        .map(criterion_id_preview)
        .collect::<Vec<_>>();
    if shown.is_empty() {
        return;
    }
    let omitted = ids.count();
    if omitted > 0 {
        shown.push(format!("{omitted} more"));
    }
    message.push_str(&format!("; {label}: {}", shown.join(", ")));
}

const ABANDONED_RECEIPT_CLAIMS: &str = "abandoned receipts cannot claim criterion results or evidence";
const COMPLETED_RECEIPT_NEEDS_PASSES: &str = "completed receipts require every criterion to pass";

fn validate_criterion_results(
    assignment: &Assignment,
    amendment: Option<&AttemptAmendment>,
    receipt: &ReceiptDraft,
) -> StoreResult<()> {
    let criteria = effective_criteria(assignment, amendment);
    let expected: BTreeSet<_> = criteria
        .iter()
        .map(|criterion| criterion.id.as_str())
        .collect();
    let mut actual = BTreeSet::new();
    let mut duplicates = BTreeSet::new();
    for result in &receipt.criterion_results {
        let id = result.criterion_id.as_str();
        if !actual.insert(id) {
            duplicates.insert(id);
        }
    }
    if actual != expected || !duplicates.is_empty() {
        let mut message = EVERY_CRITERION_ONCE.to_string();
        append_criterion_id_group(&mut message, "missing", expected.difference(&actual).copied());
        append_criterion_id_group(&mut message, "unexpected", actual.difference(&expected).copied());
        append_criterion_id_group(&mut message, "duplicate", duplicates.into_iter());
        return Err(StoreError::CriterionResultsInvalid(message));
    }
    if receipt.status == AgentStatusClaim::Abandoned
        && receipt.criterion_results.iter().any(|result| {
            result.status != CriterionStatus::NotRun || result.evidence_ref.is_some()
                || result.evidence.is_some()
        })
    {
        return Err(StoreError::CriterionResultsInvalid(
            ABANDONED_RECEIPT_CLAIMS.into(),
        ));
    }
    if receipt.status == AgentStatusClaim::Completed
        && receipt
            .criterion_results
            .iter()
            .any(|result| result.status != CriterionStatus::Passed)
    {
        return Err(StoreError::CriterionResultsInvalid(
            COMPLETED_RECEIPT_NEEDS_PASSES.to_string(),
        ));
    }
    Ok(())
}

fn receipt_observation_kind(status: AgentStatusClaim) -> ObservationKind {
    match status {
        AgentStatusClaim::Completed => ObservationKind::Completed,
        AgentStatusClaim::NeedsMain | AgentStatusClaim::Blocked | AgentStatusClaim::Failed => {
            ObservationKind::NeedsMain
        }
        AgentStatusClaim::Violated => ObservationKind::Violated,
        AgentStatusClaim::Abandoned => ObservationKind::Abandoned,
    }
}
