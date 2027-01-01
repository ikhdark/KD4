//! Validate and seal worker receipts, including their cited evidence and changes.
use std::collections::BTreeSet;

use super::*;
pub(super) use stored_receipt::insert_receipt_tx;
pub(super) use stored_receipt::load_receipt_tx;
pub(super) use stored_receipt::seal_active_receipt_tx;
use declared_changes::validate_declared_changes_tx;

mod declared_changes;
mod host_recorded;
mod patch_ledger;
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
            let row = sqlx::query("SELECT assignments.body_json FROM assignments JOIN attempts USING (assignment_id) WHERE attempt_id = ?")
                .bind(attempt_id.to_string()).fetch_optional(&self.pool).await?
                .ok_or(StoreError::AttemptNotFound(attempt_id))?;
            let mut assignment = decode_assignment(row.try_get("body_json")?)?;
            let lease = try_capsule_lease(task_capsule_path(&self.coordination_root, assignment.assignment_id).with_extension("lock")).await?
                .ok_or_else(|| StoreError::InvalidTaskCapsule("capsule publication or recovery is still active".into()))?;
            hydrate_task_capsule(&self.pool, &self.coordination_root, &mut assignment).await?;
            Some((assignment, lease))
        } else { None };
        let mut transaction = self.pool.begin_with(
            if eager { "BEGIN IMMEDIATE" } else { "BEGIN DEFERRED" }
        ).await?;
        let capsule = capsule_snapshot.as_ref().map(|(snapshot, _)| snapshot);
        let (assignment, attempt, handoff_source_manifest) =
            validate_draft_tx(&mut transaction, attempt_id, &mut draft, capsule).await?;
        let dispatch_manifest_sha256 = if handoff_source_manifest.is_some() {
            Some(crate::dispatch_manifest(&assignment, attempt.amendment.as_ref())?.sha256)
        } else { None };
        if !eager {
            lock_attempt_tx(&mut transaction, attempt_id).await.map_err(source_promotion_error)?;
        }
        let mut receipt = AgentReceipt {
            report_reads: draft.report_reads,
            assignment_id: attempt.assignment_id,
            attempt_id,
            status: draft.status,
            summary: draft.summary,
            criterion_results: draft.criterion_results,
            declared_changes: draft.declared_changes,
            validation_call_ids: draft.validation_call_ids,
            blockers: draft.blockers,
            risks: draft.risks,
            next_action: draft.next_action,
            dispatch_manifest_sha256,
            host_layouts: if handoff_source_manifest.is_some() { draft.host_layouts } else { Default::default() },
            handoff_source_manifest,
            sealed_at: Utc::now(),
        };
        seal_active_receipt_tx(&mut transaction, &assignment, &mut receipt).await?;
        finish_task_actor(&mut transaction, attempt.assignment_id).await?;
        if let Some((origin, summary)) = host_completion {
            append_host_completion_tx(
                &mut transaction, &assignment, attempt_id, origin.clone(), summary.clone(), None,
            ).await?;
        }
        append_observation_tx(
            &mut transaction,
            &assignment,
            attempt_id,
            receipt_observation_kind(receipt.status),
            "agent receipt sealed".to_string(),
        )
        .await?;

        transaction.commit().await?;
        Ok(receipt)
    }

    /// Whether the seal would refuse this draft as things are now, so that a caller learns it before it
    /// spends time on the receipt. It seals nothing, and the seal decides anew.
    pub async fn check_agent_receipt(&self, attempt_id: AttemptId, mut draft: ReceiptDraft) -> StoreResult<()> {
        crate::model::validate_nonempty("receipt summary", &draft.summary)?;
        let mut transaction = self.pool.begin_with("BEGIN DEFERRED").await?;
        validate_draft_tx(&mut transaction, attempt_id, &mut draft, /*capsule*/ None).await?;
        transaction.rollback().await?;
        Ok(())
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

/// Everything that can refuse a receipt because of what it says or what its files hold now. Writes nothing.
async fn validate_draft_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
    draft: &mut ReceiptDraft,
    capsule: Option<&Assignment>,
) -> StoreResult<(Assignment, Attempt, Option<crate::SourceManifest>)> {
    let attempt = load_attempt_tx(transaction, attempt_id).await?;
    if attempt.state.is_terminal() || attempt.sealed_at.is_some() {
        return Err(StoreError::AttemptSealed(attempt_id));
    }
    let current = load_current_attempt_tx(transaction, attempt.assignment_id).await?;
    if current.attempt_id != attempt_id {
        return Err(StoreError::AttemptNotActive(attempt_id));
    }
    if sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM receipts WHERE attempt_id = ?")
        .bind(attempt_id.to_string())
        .fetch_one(&mut **transaction)
        .await?
        != 0
    {
        return Err(StoreError::ReceiptAlreadySealed(attempt_id));
    }
    let assignment = load_assignment_tx(transaction, attempt.assignment_id).await?;
    if capsule.is_some_and(|snapshot| snapshot.task_capsule != assignment.task_capsule) {
        return Err(StoreError::InvalidTaskCapsule("capsule authority changed before completion".into()));
    }
    if draft.status == AgentStatusClaim::Completed {
        if !draft.blockers.is_empty() {
            return Err(StoreError::CriterionResultsInvalid(
                COMPLETED_RECEIPT_HAS_BLOCKERS.into(),
            ));
        }
        let admissions = load_dependency_admissions_tx(transaction, assignment.assignment_id).await?;
        let blockers = dependency_authority_blockers_tx(transaction, &assignment, &admissions).await?;
        if !blockers.is_empty() {
            return Err(StoreError::DependencyBlocked { blockers });
        }
    }
    crate::require_write_contract(&assignment, attempt.amendment.as_ref())?;
    validate_criterion_results(&assignment, attempt.amendment.as_ref(), draft)?;
    validate_receipt_citations_tx(transaction, attempt_id, &draft.validation_call_ids).await?;
    let (assessments, _) = source_inspection::assess_tx(
        transaction, &assignment, &attempt, &draft.criterion_results,
        &mut source_inspection::SourceObservation::default(),
    ).await?;
    source_inspection::require_passed(
        &assessments, &draft.criterion_results, draft.status,
        &effective_criteria(&assignment, attempt.amendment.as_ref()),
    )?;
    let handoff_source_manifest = if draft.status == AgentStatusClaim::Completed {
        validate_declared_changes_tx(transaction, &assignment, &attempt, draft).await?
    } else {
        None
    };
    Ok((assignment, attempt, handoff_source_manifest))
}

pub(super) fn abandoned_receipt(
    assignment: &Assignment,
    attempt: &Attempt,
    summary: String,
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
        report_reads: None,
        assignment_id: assignment.assignment_id,
        attempt_id: attempt.attempt_id,
        status: AgentStatusClaim::Abandoned,
        summary,
        criterion_results,
        declared_changes: Vec::new(),
        validation_call_ids: Vec::new(),
        blockers: Vec::new(),
        risks: Vec::new(),
        next_action: None,
        dispatch_manifest_sha256: None,
        handoff_source_manifest: None,
        host_layouts: Default::default(),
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
        "SELECT citation.value AS call_id, v.attempt_id FROM json_each(?) AS citation
         LEFT JOIN validation_calls AS v ON v.call_id = citation.value",
    )
    .bind(encode(&citations)?)
    .fetch_all(&mut **transaction).await?;
    let owner = attempt_id.to_string();
    let mut unowned = Vec::new();
    for row in rows {
        let call_id = row.get::<String, _>("call_id");
        if row.get::<Option<String>, _>("attempt_id").as_deref() != Some(owner.as_str()) {
            unowned.push(call_id);
        }
    }
    if !unowned.is_empty() {
        return Err(StoreError::ValidationCallOwnership { call_ids: unowned });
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
const COMPLETED_REVIEW_NEEDS_VERDICTS: &str = "a completed review needs passed or failed for every criterion";

const REPORT_NEEDS_EVIDENCE: &str = "passed report_only criteria need nonblank evidence with the result and its inputs: ";
const REPORT_NEEDS_READS: &str = "the host has not reconciled this read-only report with its source reads";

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
            .any(|result| !assignment.completes_with(result.status))
    {
        let review = assignment.relation.is_some_and(|relation| relation.is_review());
        return Err(StoreError::CriterionResultsInvalid(
            if review { COMPLETED_REVIEW_NEEDS_VERDICTS } else { COMPLETED_RECEIPT_NEEDS_PASSES }.to_string(),
        ));
    }
    let reports = criteria.iter().filter(|row|
        row.evidence_policy.kind == crate::CriterionEvidenceRequirement::ReportOnly
    ).map(|row| row.id.as_str()).collect::<BTreeSet<_>>();
    for result in &receipt.criterion_results {
        // A reviewer's dispute needs its evidence as much as any pass does.
        if assignment.completes_with(result.status) && reports.contains(result.criterion_id.as_str())
            && result.evidence.as_deref().is_none_or(|text| text.trim().is_empty())
        {
            return Err(StoreError::CriterionResultsInvalid(format!(
                "{REPORT_NEEDS_EVIDENCE}{}", result.criterion_id,
            )));
        }
    }
    if receipt.needs_report_reads(assignment, amendment) && receipt.report_reads.is_none() {
        return Err(StoreError::CriterionResultsInvalid(REPORT_NEEDS_READS.into()));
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
