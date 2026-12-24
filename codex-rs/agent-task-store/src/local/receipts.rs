//! Validate and seal worker receipts, including their cited evidence and changes.
use super::*;
use std::collections::BTreeSet;
use crate::scope::normalize_repo_path_async;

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
                    "completed typed receipts cannot carry unresolved blockers".into(),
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
        } else { None };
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
        // A pre-seal negative verdict ends the actor just like a later rejection.
        if state != AttemptState::Completed
            || pending_gate_count(&mut transaction, attempt.assignment_id).await? == 0
        {
            finish_task_actor(&mut transaction, attempt.assignment_id).await?;
        }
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

/// Recovery shares the immutable insert but has its own eligibility check and rollback.
pub(super) async fn insert_receipt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    receipt: &AgentReceipt,
) -> StoreResult<()> {
    sqlx::query("INSERT INTO receipts (attempt_id, assignment_id, status, body_json, sealed_at) VALUES (?, ?, ?, ?, ?)")
        .bind(receipt.attempt_id.to_string())
        .bind(receipt.assignment_id.to_string())
        .bind(encode(&receipt.status)?)
        .bind(encode(receipt)?)
        .bind(encode(&receipt.sealed_at)?)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

pub(super) async fn seal_active_receipt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    receipt: &AgentReceipt,
    state: AttemptState,
) -> StoreResult<()> {
    insert_receipt_tx(transaction, receipt).await?;
    let updated = sqlx::query(
        "UPDATE attempts SET state = ?, sealed_at = ? WHERE attempt_id = ? AND state = ?",
    )
    .bind(encode(&state)?)
    .bind(encode(&receipt.sealed_at)?)
    .bind(receipt.attempt_id.to_string())
    .bind(encode(&AttemptState::Active)?)
    .execute(&mut **transaction)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(StoreError::AttemptSealed(receipt.attempt_id));
    }
    Ok(())
}

/// Receipt bodies are evidence only when they agree with their relational seal.
pub(super) async fn load_receipt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt: &Attempt,
) -> StoreResult<Option<(AgentReceipt, String)>> {
    let row = sqlx::query("SELECT attempt_id, assignment_id, status, body_json, sealed_at FROM receipts WHERE attempt_id = ?")
        .bind(attempt.attempt_id.to_string()).fetch_optional(&mut **transaction).await?;
    let Some(row) = row else {
        if attempt.state.is_terminal() || attempt.sealed_at.is_some() {
            return Err(StoreError::CorruptData("sealed attempt has no receipt".into()));
        }
        return Ok(None);
    };
    let body: String = row.get("body_json");
    let receipt: AgentReceipt = decode(&body)?;
    let status: AgentStatusClaim = decode(&row.get::<String, _>("status"))?;
    let sealed_at: chrono::DateTime<Utc> = decode(&row.get::<String, _>("sealed_at"))?;
    // Failed host review can downgrade lifecycle state without rewriting the
    // worker's immutable completed claim or its relational seal.
    let mut state_matches = status.attempt_state() == attempt.state;
    if !state_matches
        && status == AgentStatusClaim::Completed
        && attempt.state == AttemptState::NeedsMain
    {
        let verdicts = sqlx::query("SELECT assignment_id, kind, status, body_json, updated_at, sealed_at FROM gate_verdicts WHERE attempt_id = ?")
            .bind(attempt.attempt_id.to_string())
            .fetch_all(&mut **transaction)
            .await?;
        for verdict in verdicts {
            let gate: AgentGate = decode(&verdict.get::<String, _>("body_json"))?;
            let gate_sealed_at: chrono::DateTime<Utc> = decode(&verdict.get::<String, _>("sealed_at"))?;
            let gate_updated_at: chrono::DateTime<Utc> =
                decode(&verdict.get::<String, _>("updated_at"))?;
            if verdict.get::<String, _>("assignment_id") != attempt.assignment_id.to_string()
                || gate.assignment_id != attempt.assignment_id
                || verdict.get::<String, _>("kind") != encode(&gate.kind)?
                || verdict.get::<String, _>("status") != encode(&gate.status)?
                || gate.sealed_at != Some(gate_sealed_at)
                || gate.updated_at != gate_updated_at
            {
                return Err(StoreError::CorruptData(
                    "gate verdict does not match its relational seal".into(),
                ));
            }
            state_matches |= gate.status.is_sealed() && gates::requires_main(&gate);
        }
    }
    if row.get::<String, _>("attempt_id") != attempt.attempt_id.to_string()
        || row.get::<String, _>("assignment_id") != attempt.assignment_id.to_string()
        || receipt.assignment_id != attempt.assignment_id
        || receipt.attempt_id != attempt.attempt_id
        || receipt.status != status || !state_matches
        || receipt.sealed_at != sealed_at || attempt.sealed_at != Some(sealed_at)
    {
        return Err(StoreError::CorruptData("receipt identity or seal does not match its attempt".into()));
    }
    Ok(Some((receipt, body)))
}

async fn validate_declared_changes_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    attempt: &Attempt,
    draft: &mut ReceiptDraft,
) -> StoreResult<Option<crate::SourceManifest>> {
    let canonical_root = sqlx::query_scalar::<_, String>(
        "SELECT canonical_root FROM assignment_repositories WHERE assignment_id = ?",
    ).bind(assignment.assignment_id.to_string()).fetch_optional(&mut **transaction).await?
        .ok_or(StoreError::RepositoryBindingMissing(assignment.assignment_id))?;
    let mut declared = BTreeSet::new();
    for change in &mut draft.declared_changes {
        crate::model::validate_nonempty("declared change summary", &change.summary)?;
        change.path = normalize_repo_path_async(Path::new(&canonical_root), &change.path).await?;
        if !declared.insert(change.path.clone()) {
            return Err(StoreError::InvalidAssignment(format!("duplicate declared change {}", change.path)));
        }
    }
    if assignment.write_scope.is_empty() {
        if !declared.is_empty() {
            return Err(StoreError::InvalidAssignment("read-only assignments cannot declare source changes".into()));
        }
        return Ok(None);
    }
    let before = crate::dispatch_manifest(assignment, attempt.amendment.as_ref())?;
    let scopes = assignment.write_scope.clone();
    let capture_root = canonical_root.clone();
    let after = tokio::task::spawn_blocking(move ||
        crate::capture_source_manifest(Path::new(&capture_root), &scopes))
        .await.map_err(|error| StoreError::CorruptData(error.to_string()))??;
    validate_completion_manifest_delta(Path::new(&canonical_root), assignment, attempt, &before, &after, &declared, draft)?;
    Ok(Some(after))
}

fn validate_completion_manifest_delta(
    root: &Path,
    assignment: &Assignment,
    attempt: &Attempt,
    before: &crate::SourceManifest,
    after: &crate::SourceManifest,
    declared: &BTreeSet<String>,
    draft: &mut ReceiptDraft,
) -> StoreResult<()> {
    let mut authorizer = crate::write_contract::SourceWriteAuthorizer::new(root, assignment, attempt.amendment.as_ref())?;
    let old = before.entries.iter().map(|entry|
        (entry.path.as_str(), entry.content_hash.as_deref())).collect::<BTreeMap<_, _>>();
    let new = after.entries.iter().map(|entry|
        (entry.path.as_str(), entry.content_hash.as_deref())).collect::<BTreeMap<_, _>>();
    let mut changed = Vec::new();
    // Diff each path once, in canonical order, including creations and deletions.
    let mut paths = old.keys().copied().collect::<BTreeSet<_>>();
    paths.extend(new.keys().copied());
    for path in paths {
        let left = old.get(path).copied().flatten();
        let right = new.get(path).copied().flatten();
        if left == right { continue; }
        let operation = match (left.is_some(), right.is_some()) {
            (false, true) => crate::SourceWriteOperation::Create,
            (true, false) => crate::SourceWriteOperation::Delete,
            _ => crate::SourceWriteOperation::Update,
        };
        changed.push((path, operation));
    }

    let written = draft.host_written_paths.take();
    let paths = changed.iter().map(|(path, _)| (*path).to_owned())
        .chain(declared.iter().cloned())
        .chain(written.iter().flatten().cloned()).collect::<Vec<_>>();
    let identities = crate::scope::ownership_path_identity_keys(root, &paths)?;
    let by_path = paths.iter().zip(&identities)
        .map(|(path, key)| (path.as_str(), key.as_str())).collect::<BTreeMap<_, _>>();
    let key_of = |path: &str| by_path[path];
    let mut declared_keys = BTreeSet::new();
    for path in declared {
        if !declared_keys.insert(key_of(path)) {
            return Err(StoreError::InvalidAssignment(format!("duplicate declared change {path}")));
        }
    }
    let observed = changed.iter().map(|(path, _)| key_of(path)).collect::<BTreeSet<_>>();
    let Some(written) = written.as_ref() else {
        // Without ownership evidence, keep the existing unattributed, all-delta
        // comparison and enforce the contract conservatively on every operation.
        for &(path, operation) in &changed {
            authorizer.authorize(path, operation)?;
        }
        if observed != declared_keys {
            let expected = changed.iter().map(|(path, _)| *path).collect::<Vec<_>>();
            return Err(StoreError::InvalidAssignment(format!(
                "declared changes do not match the observed scoped dispatch-to-handoff delta; expected {expected:?}, declared {declared:?}; this comparison does not attribute edits to a worker")));
        }
        return Ok(());
    };
    let unchanged = declared.iter().filter(|path| !observed.contains(key_of(path))).collect::<Vec<_>>();
    if !unchanged.is_empty() {
        return Err(StoreError::InvalidAssignment(format!(
            "declared changes name paths with no observed change since dispatch: {unchanged:?}; observed scoped changes are {observed:?}")));
    }
    let written = written.iter().map(|path| key_of(path)).collect::<BTreeSet<_>>();
    let claimed_foreign = declared.iter().filter(|path| !written.contains(key_of(path))).collect::<Vec<_>>();
    if !claimed_foreign.is_empty() {
        return Err(StoreError::InvalidAssignment(format!(
            "receipt declares source changes not written by this attempt: {claimed_foreign:?}")));
    }
    let mut omitted = Vec::new();
    let mut foreign = Vec::new();
    for (path, operation) in changed {
        let key = key_of(path);
        if !written.contains(key) {
            foreign.push(path);
            continue;
        }
        // Typed prohibitions govern this actor's mutations, not another
        // writer's workspace drift when the complete host ledger separates it.
        authorizer.authorize(path, operation)?;
        if !declared_keys.contains(key) {
            omitted.push(path);
        }
    }
    if !omitted.is_empty() {
        return Err(StoreError::InvalidAssignment(format!(
            "this attempt patched {omitted:?} but the receipt does not declare them; declare every path this attempt changed (declared {declared:?})")));
    }
    if !foreign.is_empty() {
        const LISTED: usize = 12;
        let mut note = format!(
            "Scoped paths changed since dispatch by another writer, not by this attempt and not declared in this receipt: {}",
            foreign.iter().take(LISTED).copied().collect::<Vec<_>>().join(", "),
        );
        if foreign.len() > LISTED {
            note.push_str(&format!(", and {} more", foreign.len() - LISTED));
        }
        draft.risks.push(note);
    }
    Ok(())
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

fn validate_criterion_results(
    assignment: &Assignment,
    amendment: Option<&AttemptAmendment>,
    receipt: &ReceiptDraft,
) -> StoreResult<()> {
    let criteria = effective_criteria(assignment, amendment);
    let expected: HashSet<_> = criteria
        .iter()
        .map(|criterion| criterion.id.as_str())
        .collect();
    let mut actual = HashSet::new();
    for result in &receipt.criterion_results {
        if !actual.insert(result.criterion_id.as_str()) {
            return Err(StoreError::CriterionResultsInvalid(format!(
                "duplicate result for {}",
                result.criterion_id
            )));
        }
    }
    if actual != expected {
        return Err(StoreError::CriterionResultsInvalid(
            "every criterion must appear exactly once".to_string(),
        ));
    }
    if receipt.status == AgentStatusClaim::Abandoned
        && receipt.criterion_results.iter().any(|result| {
            result.status != CriterionStatus::NotRun || result.evidence_ref.is_some()
                || result.evidence.is_some()
        })
    {
        return Err(StoreError::CriterionResultsInvalid(
            "abandoned receipts cannot claim criterion results or evidence".into(),
        ));
    }
    if receipt.status == AgentStatusClaim::Completed
        && receipt
            .criterion_results
            .iter()
            .any(|result| result.status != CriterionStatus::Passed)
    {
        return Err(StoreError::CriterionResultsInvalid(
            "completed receipts require every criterion to pass".to_string(),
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
