//! Record, renew, and verify native validation and source inspection evidence.
use super::*;

impl LocalAgentTaskStore {
    async fn record_validation_call_impl(&self, call: ValidationCall) -> StoreResult<()> {
        if native_command_result(&call).is_some_and(|result| !result.input_fingerprints.is_empty()) {
            return Err(StoreError::InvalidAssignment("native syntax proof must come from the settled exec owner".into()));
        }
        self.record_validation_call_transaction(call, false, None).await
    }

    async fn record_validation_call_transaction(
        &self,
        mut call: ValidationCall,
        completed_native_observation: bool,
        native_worker: Option<(&str, &str)>,
    ) -> StoreResult<()> {
        if call.call_id.trim().is_empty() {
            return Err(StoreError::InvalidAssignment(
                "validation call id cannot be empty".to_string(),
            ));
        }
        if call.command_summary.trim().is_empty() {
            return Err(StoreError::InvalidAssignment(
                "validation command summary cannot be empty".to_string(),
            ));
        }
        let mut transaction = self.pool.begin().await?;
        lock_attempt_tx(&mut transaction, call.attempt_id).await?;
        let attempt = load_attempt_tx(&mut transaction, call.attempt_id).await?;
        if let Some((root, thread)) = native_worker {
            let owns_attempt = sqlx::query_scalar::<_, i64>(
                "SELECT EXISTS(SELECT 1 FROM agent_task_bindings
                 WHERE assignment_id = ? AND attempt_id = ? AND root_session_id = ? AND thread_id = ?)",
            )
            .bind(attempt.assignment_id.to_string())
            .bind(call.attempt_id.to_string())
            .bind(root)
            .bind(thread)
            .fetch_one(&mut *transaction)
            .await?;
            if owns_attempt != 1 {
                return Err(StoreError::AttemptNotActive(call.attempt_id));
            }
        }
        let current = load_current_attempt_tx(&mut transaction, attempt.assignment_id).await?;
        let attempt_is_active = current.attempt_id == call.attempt_id
            && attempt.state == AttemptState::Active
            && attempt.sealed_at.is_none();
        if let Some(row) = sqlx::query(
            "SELECT attempt_id, body_json, status FROM validation_calls WHERE call_id = ?",
        )
        .bind(&call.call_id)
        .fetch_optional(&mut *transaction)
        .await?
        {
            if row.get::<String, _>("attempt_id") != call.attempt_id.to_string() {
                return Err(StoreError::ValidationCallOwnership {
                    call_ids: vec![call.call_id],
                });
            }
            let existing: ValidationCall = decode(row.get::<String, _>("body_json").as_str())?;
            let stored_status: crate::ValidationCallStatus =
                decode(row.get::<String, _>("status").as_str())?;
            if existing.attempt_id != call.attempt_id || existing.status != stored_status {
                return Err(StoreError::CorruptData(format!(
                    "validation call {} has inconsistent persisted identity or status",
                    call.call_id
                )));
            }
            if completed_native_observation {
                call.recorded_at = existing.recorded_at;
                call.evidence.start_epoch = existing.evidence.start_epoch;
                call.evidence.end_epoch = existing.evidence.end_epoch;
                call.evidence.lease_expires_at = existing.evidence.lease_expires_at;
            }
            if existing == call {
                transaction.commit().await?;
                return Ok(());
            }
            if existing.status.is_terminal()
                || !call.status.is_terminal()
                || existing.command_summary != call.command_summary
                || call.recorded_at < existing.recorded_at
            {
                return Err(StoreError::ValidationCallImmutable(call.call_id));
            }
            call.evidence.start_epoch = existing.evidence.start_epoch;
            call.evidence.end_epoch = attempt_is_active.then_some(existing.evidence.start_epoch);
            call.evidence.lease_expires_at = None;
            if call.evidence.retained_output_ref.is_none() {
                call.evidence.retained_output_ref = existing.evidence.retained_output_ref;
            }
            if call.evidence.output_summary.is_none() {
                call.evidence.output_summary = existing.evidence.output_summary;
            }
            if call.evidence.validation_result.is_none() {
                call.evidence.validation_result = existing.evidence.validation_result;
            }
            let result = sqlx::query("UPDATE validation_calls SET body_json = ?, status = ?, recorded_at = ? WHERE call_id = ? AND attempt_id = ? AND status = ?")
                .bind(encode(&call)?)
                .bind(encode(&call.status)?)
                .bind(encode(&call.recorded_at)?)
                .bind(&call.call_id)
                .bind(call.attempt_id.to_string())
                .bind(encode(&crate::ValidationCallStatus::Running)?)
                .execute(&mut *transaction)
                .await?;
            if result.rows_affected() != 1 {
                return Err(StoreError::ValidationCallImmutable(call.call_id));
            }
        } else {
            if !attempt_is_active {
                return Err(StoreError::AttemptNotActive(call.attempt_id));
            }
            if call.status != crate::ValidationCallStatus::Running && !completed_native_observation {
                return Err(StoreError::ValidationCallImmutable(call.call_id));
            }
            let assignment = load_assignment_tx(&mut transaction, attempt.assignment_id).await?;
            // Publishing an already observed native receipt grants no execution authority.
            if !completed_native_observation && assignment.assignment_kind != AssignmentKind::ScopedWrite {
                return Err(StoreError::InvalidAssignment(format!(
                    "{:?} assignments are not authorized to run validation",
                    assignment.assignment_kind
                )));
            }
            if !assignment
                .required_evidence
                .iter()
                .any(|requirement| requirement == &call.command_summary)
            {
                return Err(StoreError::InvalidAssignment(format!(
                    "validation command is not an exact required-evidence match: {}",
                    call.command_summary
                )));
            }
            // Reserve capacity only for a new call; a replay or settlement
            // of existing immutable history must still work at the bound.
            let full = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM validation_calls WHERE attempt_id = ? LIMIT 1 OFFSET ?)",
            )
            .bind(call.attempt_id.to_string())
            .bind((crate::MAX_VALIDATION_CALLS_PER_TASK - 1) as i64)
            .fetch_one(&mut *transaction).await?;
            if full {
                return Err(StoreError::InvalidAssignment(format!(
                    "validation history limit reached ({} calls for this attempt)",
                    crate::MAX_VALIDATION_CALLS_PER_TASK,
                )));
            }
            call.evidence.start_epoch = 0;
            call.evidence.end_epoch = completed_native_observation.then_some(0);
            call.evidence.lease_expires_at = (!completed_native_observation).then(||
                comparison_now() + chrono::Duration::seconds(crate::MAX_VALIDATION_LEASE_SECONDS),
            );
            sqlx::query("INSERT INTO validation_calls (call_id, attempt_id, body_json, status, recorded_at) VALUES (?, ?, ?, ?, ?)")
                .bind(&call.call_id)
                .bind(call.attempt_id.to_string())
                .bind(encode(&call)?)
                .bind(encode(&call.status)?)
                .bind(encode(&call.recorded_at)?)
                .execute(&mut *transaction)
                .await?;
        }
        if call.status.is_terminal()
            && attempt_is_active
            && call.status == crate::ValidationCallStatus::Succeeded
        {
            let workspace_id =
                assignment_workspace_id_tx(&mut transaction, attempt.assignment_id).await?;
            let progress_at = comparison_now();
            sqlx::query(
                "UPDATE workspace_actors
                     SET last_progress_at = ?, nudge_sent_at = NULL, lease_expires_at = ?
                     WHERE workspace_id = ? AND attempt_id = ? AND state <> 'terminal'",
            )
            .bind(encode(&progress_at)?)
            .bind(encode(
                &(progress_at + chrono::Duration::seconds(crate::DEFAULT_WORKSPACE_LEASE_SECONDS)),
            )?)
            .bind(workspace_id)
            .bind(attempt.attempt_id.to_string())
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(())
    }

    async fn get_validation_call_impl(
        &self,
        call_id: String,
    ) -> StoreResult<Option<ValidationCall>> {
        if call_id.trim().is_empty() {
            return Err(StoreError::InvalidAssignment(
                "validation call id cannot be empty".to_string(),
            ));
        }
        sqlx::query_scalar::<_, String>("SELECT body_json FROM validation_calls WHERE call_id = ?")
            .bind(call_id)
            .fetch_optional(&self.pool)
            .await?
            .map(|body| decode(&body))
            .transpose()
    }

    async fn heartbeat_validation_call_impl(
        &self,
        call_id: String,
        _lease_expires_at: chrono::DateTime<Utc>,
    ) -> StoreResult<bool> {
        // Reserve the writer before reading; see heartbeat_typed_workspace_actor_impl.
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let body = sqlx::query_scalar::<_, String>(
            "SELECT validation_calls.body_json FROM validation_calls
             JOIN attempts USING (attempt_id) JOIN assignments a USING (assignment_id)
             WHERE call_id = ? AND status = ? AND CASE WHEN json_valid(a.body_json) THEN json_extract(a.body_json, '$.assignment_record_version') = ? ELSE 0 END",
        )
        .bind(&call_id)
        .bind(encode(&crate::ValidationCallStatus::Running)?)
        .bind(ASSIGNMENT_RECORD_VERSION)
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(body) = body else {
            transaction.commit().await?;
            return Ok(false);
        };
        let mut call: ValidationCall = decode(&body)?;
        let binding = sqlx::query(
            "SELECT assignment_id, attempt_id, root_session_id, agent_path, task_name, thread_id,
                    bound_at, updated_at
             FROM agent_task_bindings
             WHERE attempt_id = ?",
        )
        .bind(call.attempt_id.to_string())
        .fetch_optional(&mut *transaction)
        .await?
        .map(|row| binding_from_row(&row))
        .transpose()?;
        if let Some(binding) = binding {
            let workspace_id =
                assignment_workspace_id_tx(&mut transaction, binding.assignment_id).await?;
            if !heartbeat_typed_workspace_actor_tx(
                &mut transaction,
                &workspace_id,
                &binding,
                /*progress*/ false,
            )
            .await?
            {
                transaction.commit().await?;
                return Ok(false);
            }
        }
        let lease_expires_at =
            comparison_now() + chrono::Duration::seconds(crate::MAX_VALIDATION_LEASE_SECONDS);
        call.evidence.lease_expires_at = Some(lease_expires_at);
        let updated = sqlx::query(
            "UPDATE validation_calls SET body_json = ?
             WHERE call_id = ? AND status = ?",
        )
        .bind(encode(&call)?)
        .bind(&call_id)
        .bind(encode(&crate::ValidationCallStatus::Running)?)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(updated.rows_affected() == 1)
    }

    pub fn record_validation_call(&self, call: ValidationCall) -> TaskStoreFuture<'_, ()> {
        Box::pin(async move {
            let result = self.record_validation_call_impl(call).await;
            if result.is_ok() {
                self.notify_wake_waiters();
            }
            result
        })
    }

    /// Only immutable assignment requirements in the explicit `inspect:path`
    /// form opt into source evidence. Ordinary reads create no proof records.
    pub fn prepare_source_inspection(
        &self,
        attempt_id: AttemptId,
        absolute_path: String,
    ) -> TaskStoreFuture<'_, Option<crate::SourceInspectionStart>> {
        Box::pin(async move {
            let context = validation_context(&self.pool, attempt_id).await?;
            let required = context.assignment.required_evidence;
            if !required.iter().any(|item| item.starts_with("inspect:")) {
                return Ok(None);
            }
            let root = context.repo_root;
            let binding = tokio::task::spawn_blocking(move || {
                let requested = Path::new(&absolute_path);
                if !requested.is_absolute() {
                    return None;
                }
                let canonical = std::fs::canonicalize(requested).ok()?;
                let relative = crate::scope::native_relative_path(canonical.strip_prefix(&root).ok()?).ok()?;
                let mut canonical_binding = None;
                let mut alternate = None;
                let mut ambiguous = false;
                for requirement in &required {
                    let Some(path) = requirement.strip_prefix("inspect:").filter(|path| {
                        *path != "." && is_normalized_repository_relative_scope(path)
                    }) else { continue; };
                    if path == relative {
                        canonical_binding = Some(path);
                    } else if std::fs::canonicalize(root.join(path)).ok().as_ref() != Some(&canonical) {
                        continue;
                    }
                    // If the read names an admitted alias explicitly, preserve
                    // that binding even when the canonical name is also required.
                    let endpoint = Path::new(path);
                    if requested.ends_with(endpoint)
                        && requested.ancestors().nth(endpoint.components().count())
                            .and_then(|ancestor| std::fs::canonicalize(ancestor).ok())
                            .as_ref() == Some(&root)
                    {
                        return Some((canonical, path.to_owned()));
                    }
                    if alternate.is_some_and(|previous| previous != path) {
                        ambiguous = true;
                    }
                    alternate = Some(path);
                }
                // One canonical acquisition is retained under one immutable
                // requirement. If several aliases match, the caller can read
                // any of the exact required spellings to select that obligation.
                let path = canonical_binding.or(if ambiguous { None } else { alternate })?;
                Some((canonical, path.to_owned()))
            }).await.map_err(|error| StoreError::CorruptData(error.to_string()))?;
            Ok(binding.map(|(canonical_path, path)| crate::SourceInspectionStart {
                canonical_path: Some(canonical_path),
                attempt_id,
                path,
                workspace_id: context.assignment.workspace_id,
                epoch: 0,
            }))
        })
    }

    pub fn record_source_inspection(
        &self,
        start: crate::SourceInspectionStart,
        call_id: String,
        source_sha256: String,
        bytes: u64,
    ) -> TaskStoreFuture<'_, crate::CriterionEvidenceRef> {
        Box::pin(async move {
            // Runtime call IDs are session-local (for example exec-1-tool-1),
            // while validation_calls is shared by every attempt in this home.
            // Keep acquisition/recovery IDs local; namespace only the durable
            // evidence identity and retain the store's ownership checks.
            let call_id = format!("inspection:{}:{call_id}", start.attempt_id);
            let result = crate::SourceInspectionResult {
                version: 1,
                kind: "source_inspection".into(),
                call_id: call_id.clone(),
                path: start.path.clone(),
                source_sha256,
                bytes,
            };
            let call = ValidationCall {
                call_id: call_id.clone(),
                attempt_id: start.attempt_id,
                command_summary: format!("inspect:{}", start.path),
                evidence: crate::ValidationEvidence {
                    validation_result: Some(
                        serde_json::to_value(result)
                            .map_err(|error| StoreError::CorruptData(error.to_string()))?,
                    ),
                    ..Default::default()
                },
                status: ValidationCallStatus::Succeeded,
                recorded_at: Utc::now(),
            };
            // The read already completed. Publish its result atomically; a
            // cancelled publisher must never leave a durable Running row.
            self.record_validation_call_transaction(call, true, None).await?;
            self.notify_wake_waiters();
            let recorded = self
                .get_validation_call(call_id.clone())
                .await?
                .ok_or_else(|| StoreError::CorruptData("inspection call disappeared".into()))?;
            if recorded.verified_evidence_kind()
                != Some(crate::CriterionEvidenceKind::SourceInspection)
            {
                return Err(StoreError::ValidationCallStatusInvalid {
                    call_ids: vec![call_id],
                });
            }
            Ok(crate::CriterionEvidenceRef {
                call_id,
                workspace_id: start.workspace_id,
                evidence_epoch: start.epoch,
                kind: crate::CriterionEvidenceKind::SourceInspection,
            })
        })
    }

    /// Snapshot launched attempts in this root before the parent starts the workload.
    pub async fn native_validation_targets(
        &self, root_session_id: &str,
    ) -> StoreResult<Vec<AttemptId>> {
        let rows = sqlx::query_scalar::<_, String>(
            "SELECT b.attempt_id
               FROM agent_task_bindings b JOIN attempts t ON t.attempt_id = b.attempt_id
              WHERE b.root_session_id = ? AND b.thread_id IS NOT NULL AND t.state = ?",
        )
        .bind(root_session_id)
        .bind(encode(&AttemptState::Active)?)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(|id| AttemptId::parse(&id)
            .map_err(|_| StoreError::CorruptData(format!("invalid native evidence attempt ID {id}"))))
            .collect()
    }

    /// Attach a settled input-bound command. Parent observations target a
    /// same-root attempt; worker observations must also own its thread binding.
    pub async fn record_native_validation_evidence(
        &self,
        root_session_id: &str,
        worker_thread_id: Option<&str>,
        attempt_id: AttemptId,
        mut evidence: crate::NativeCommandResult,
    ) -> StoreResult<Option<crate::CriterionEvidenceRef>> {
        let context = validation_context(&self.pool, attempt_id).await?;
        if context.assignment.root_session_id != root_session_id
            || (worker_thread_id.is_some() && context.assignment.assignment_kind != AssignmentKind::ScopedWrite)
        {
            return Ok(None);
        }
        let Some(requirement) = context.assignment.required_evidence.iter().find(|requirement|
            crate::required_command_argv(requirement).as_ref() == Some(&evidence.argv))
        else { return Ok(None); };
        if evidence.verify_current(&evidence.argv, &context.repo_root, &context.repo_root, None)
            .await.is_err()
        {
            return Ok(None);
        }
        let call_id = format!("native-validation:{attempt_id}:{}", evidence.call_id);
        evidence.call_id.clone_from(&call_id);
        self.record_validation_call_transaction(ValidationCall {
            call_id: call_id.clone(),
            attempt_id,
            command_summary: requirement.clone(),
            evidence: crate::ValidationEvidence {
                validation_result: Some(serde_json::to_value(evidence)?),
                ..Default::default()
            },
            status: ValidationCallStatus::Succeeded,
            recorded_at: Utc::now(),
        }, true, worker_thread_id.map(|thread| (root_session_id, thread))).await?;
        self.notify_wake_waiters();
        Ok(Some(crate::CriterionEvidenceRef {
            call_id,
            workspace_id: context.assignment.workspace_id,
            evidence_epoch: 0,
            kind: crate::CriterionEvidenceKind::ValidationExecution,
        }))
    }

    pub fn get_validation_call(
        &self,
        call_id: String,
    ) -> TaskStoreFuture<'_, Option<ValidationCall>> {
        Box::pin(async move { self.get_validation_call_impl(call_id).await })
    }

    pub fn heartbeat_validation_call(
        &self,
        call_id: String,
        lease_expires_at: chrono::DateTime<Utc>,
    ) -> TaskStoreFuture<'_, bool> {
        Box::pin(async move {
            self.heartbeat_validation_call_impl(call_id, lease_expires_at)
                .await
        })
    }
}

#[allow(dead_code)]
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredValidationResult {
    argv: Vec<String>,
    covered_paths: Vec<String>,
    call_id: String,
    #[serde(default)]
    process_id: Option<String>,
    status: StoredValidationTerminalStatus,
    duration_ms: u64,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    failure_excerpt: Option<String>,
    #[serde(default)]
    raw_artifact_ref: Option<String>,
    #[serde(default)]
    raw_artifact_sha256: Option<String>,
}

#[derive(PartialEq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum StoredValidationTerminalStatus {
    Succeeded,
    Unverified,
    Failed,
}

pub(crate) fn verified_evidence_kind(
    call: &ValidationCall,
) -> Option<crate::CriterionEvidenceKind> {
    if call.status != ValidationCallStatus::Succeeded
        || call.evidence.end_epoch != Some(call.evidence.start_epoch)
    {
        return None;
    }
    if let Some(inspection) = call.evidence.validation_result.as_ref().and_then(|value| {
        serde_json::from_value::<crate::SourceInspectionResult>(value.clone()).ok()
    }) {
        return (inspection.version == 1
            && inspection.kind == "source_inspection"
            && inspection.call_id == call.call_id
            && is_normalized_repository_relative_scope(&inspection.path)
            && inspection.path != "."
            && call.command_summary == format!("inspect:{}", inspection.path)
            && inspection.source_sha256.len() == 64
            && inspection
                .source_sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit()))
        .then_some(crate::CriterionEvidenceKind::SourceInspection);
    }
    if let Some(result) = native_command_result(call) {
        return result.is_success(&call.call_id)
            .then_some(crate::CriterionEvidenceKind::ValidationExecution);
    }
    let result = call
        .evidence
        .validation_result
        .as_ref()
        .and_then(|result| serde_json::from_value::<StoredValidationResult>(result.clone()).ok())?;
    (call.status == ValidationCallStatus::Succeeded
        && call.evidence.end_epoch == Some(call.evidence.start_epoch)
        && result.call_id == call.call_id
        && result.status == StoredValidationTerminalStatus::Succeeded
        // Empty positional arguments are valid; only the executable must be
        // nonempty, matching the public ValidationResult wire contract.
        && result.argv.first().is_some_and(|value| !value.trim().is_empty())
        && !result.covered_paths.is_empty()
        && stored_covered_paths_are_normalized(&result.covered_paths))
    .then_some(crate::CriterionEvidenceKind::ValidationExecution)
}

pub(super) fn native_command_result(call: &ValidationCall) -> Option<crate::NativeCommandResult> {
    serde_json::from_value(call.evidence.validation_result.as_ref()?.clone()).ok()
}

fn stored_covered_paths_are_normalized(covered_paths: &[String]) -> bool {
    let mut seen = std::collections::HashSet::new();
    covered_paths.iter().all(|path| {
        if !is_normalized_repository_relative_scope(path) {
            return false;
        }
        // Historical wire paths have no live filesystem case policy.
        seen.insert(path.as_str())
    })
}

fn is_normalized_repository_relative_scope(path: &str) -> bool {
    if path == "." {
        return true;
    }
    if path.is_empty()
        || path.contains('\0')
        || path.trim() != path
        || path.contains('\\')
        || path.starts_with('/')
        || path.starts_with('~')
        || path.ends_with('/')
        || path.contains("//")
        || path.as_bytes().get(1) == Some(&b':')
    {
        return false;
    }
    path.split('/')
        .all(|component| !component.is_empty() && !matches!(component, "." | ".."))
}

pub(super) async fn active_validation_leases_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
    now: chrono::DateTime<Utc>,
) -> StoreResult<u32> {
    let active_owned_operation_count = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM validation_calls
         WHERE attempt_id = ? AND status = ?
           AND julianday(json_extract(body_json, '$.evidence.lease_expires_at'))
               >= julianday(json_extract(?, '$'))",
    )
    .bind(attempt_id.to_string())
    .bind(encode(&ValidationCallStatus::Running)?)
    .bind(encode(&now)?)
    .fetch_one(&mut **transaction)
    .await?;
    Ok(u32::try_from(active_owned_operation_count).unwrap_or(u32::MAX))
}

pub(super) async fn cancel_expired_validation_leases_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
    now: chrono::DateTime<Utc>,
) -> StoreResult<u32> {
    let expired_calls = sqlx::query_scalar::<_, String>(
        "SELECT body_json FROM validation_calls
         WHERE attempt_id = ? AND status = ?
           AND (
               json_extract(body_json, '$.evidence.lease_expires_at') IS NULL
               OR julianday(json_extract(body_json, '$.evidence.lease_expires_at'))
                   < julianday(json_extract(?, '$'))
           )",
    )
    .bind(attempt_id.to_string())
    .bind(encode(&ValidationCallStatus::Running)?)
    .bind(encode(&now)?)
    .fetch_all(&mut **transaction)
    .await?;
    let cancelled_expired_operation_count =
        u32::try_from(expired_calls.len()).unwrap_or(u32::MAX);
    for body in expired_calls {
        let mut call: ValidationCall = decode(&body)?;
        call.status = ValidationCallStatus::Cancelled;
        call.evidence.end_epoch = Some(0);
        call.evidence.lease_expires_at = None;
        call.recorded_at = now;
        sqlx::query(
            "UPDATE validation_calls SET body_json = ?, status = ?, recorded_at = ?
             WHERE call_id = ? AND attempt_id = ? AND status = ?",
        )
        .bind(encode(&call)?)
        .bind(encode(&call.status)?)
        .bind(encode(&call.recorded_at)?)
        .bind(&call.call_id)
        .bind(attempt_id.to_string())
        .bind(encode(&ValidationCallStatus::Running)?)
        .execute(&mut **transaction)
        .await?;
    }
    Ok(cancelled_expired_operation_count)
}
