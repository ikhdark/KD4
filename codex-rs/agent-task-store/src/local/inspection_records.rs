//! Records complete source reads as evidence of the attempt that made them.

use super::*;

/// The table requires a status for each row. Only complete reads are recorded.
const RECORDED_STATUS: &str = "\"succeeded\"";

impl LocalAgentTaskStore {
    async fn record_inspection_transaction(&self, mut call: ValidationCall) -> StoreResult<String> {
        crate::model::validate_nonempty("validation call id", &call.call_id)?;
        let mut transaction = self.pool.begin().await?;
        lock_attempt_tx(&mut transaction, call.attempt_id).await?;
        let attempt = load_attempt_tx(&mut transaction, call.attempt_id).await?;
        let current = load_current_attempt_tx(&mut transaction, attempt.assignment_id).await?;
        let attempt_is_active = current.attempt_id == call.attempt_id
            && attempt.state == AttemptState::Active
            && attempt.sealed_at.is_none();
        if let Some(row) = sqlx::query(
            "SELECT attempt_id, call_id, body_json FROM validation_calls
             WHERE call_id = ?1 OR (attempt_id = ?2 AND inspection_sequence > 0
                AND call_id = inspection_sequence || '/' || ?1)",
        )
        .bind(&call.call_id)
        .bind(call.attempt_id.to_string())
        .fetch_optional(&mut *transaction)
        .await?
        {
            if row.get::<String, _>("attempt_id") != call.attempt_id.to_string() {
                return Err(StoreError::ValidationCallOwnership {
                    call_ids: vec![call.call_id],
                });
            }
            let existing: ValidationCall = decode(row.get::<String, _>("body_json").as_str())?;
            call.call_id = row.get("call_id");
            call.evidence.validation_result.call_id.clone_from(&call.call_id);
            call.recorded_at = existing.recorded_at;
            if existing != call {
                return Err(StoreError::ValidationCallImmutable(call.call_id));
            }
            transaction.commit().await?;
            return Ok(call.call_id);
        }
        if !attempt_is_active {
            return Err(StoreError::AttemptNotActive(call.attempt_id));
        }
        let assignment = load_assignment_tx(&mut transaction, attempt.assignment_id).await?;
        if !assignment.required_evidence.contains(&call.command_summary) {
            return Err(StoreError::InvalidAssignment(format!(
                "source inspection is not an exact required-evidence match: {}",
                call.command_summary
            )));
        }
        // A repeat acquisition of the same current bytes can cite the
        // existing immutable proof. Keep progress and ownership checks;
        // never substitute a different path, attempt or source revision.
        if let Some(id) = reusable_inspection_tx(&mut transaction, &call).await? {
            call.call_id = id;
        } else {
            // The latest observation always survives pruning. Its successor
            // cannot recycle a retired evidence ID, even after a runtime restart.
            let sequence = sqlx::query_scalar::<_, i64>(
                "SELECT COALESCE(MAX(inspection_sequence), 0) + 1 FROM validation_calls WHERE attempt_id = ?",
            )
            .bind(call.attempt_id.to_string())
            .fetch_one(&mut *transaction)
            .await?;
            call.call_id = format!("{sequence}/{}", call.call_id);
            call.evidence.validation_result.call_id.clone_from(&call.call_id);
            sqlx::query(
                "INSERT INTO validation_calls (call_id, attempt_id, body_json, status, recorded_at, inspection_sequence)
                 VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(&call.call_id)
            .bind(call.attempt_id.to_string())
            .bind(encode(&call)?)
            .bind(RECORDED_STATUS)
            .bind(encode(&call.recorded_at)?)
            .bind(sequence)
            .execute(&mut *transaction)
            .await?;
            sqlx::query(
                "DELETE FROM validation_calls WHERE call_id IN (
                     SELECT call_id FROM superseded_inspections WHERE attempt_id = ?
                     ORDER BY observation DESC LIMIT -1 OFFSET ?
                 )",
            )
            .bind(call.attempt_id.to_string())
            .bind(crate::MAX_VALIDATION_CALLS_PER_TASK as i64)
            .execute(&mut *transaction)
            .await?;
        }
        let workspace_id =
            assignment_workspace_id_tx(&mut transaction, attempt.assignment_id).await?;
        record_actor_validation_tx(
            &mut transaction, workspace_id, attempt.attempt_id, comparison_now(),
        )
        .await?;
        transaction.commit().await?;
        Ok(call.call_id)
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
            if !required.iter().any(|item| item.starts_with(crate::model::INSPECTION_PREFIX)) {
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
                    let Some(path) = crate::inspection_path(requirement) else { continue; };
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
                canonical_path,
                attempt_id,
                path,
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
            let call = ValidationCall {
                call_id: call_id.clone(),
                attempt_id: start.attempt_id,
                command_summary: format!("{}{}", crate::model::INSPECTION_PREFIX, start.path),
                evidence: crate::ValidationEvidence {
                    validation_result: crate::SourceInspectionResult {
                        version: crate::SourceInspectionResult::VERSION,
                        call_id,
                        path: start.path,
                        source_sha256,
                        bytes,
                    },
                },
                recorded_at: Utc::now(),
            };
            if !call.is_intact_inspection() {
                return Err(StoreError::CorruptData(format!(
                    "source inspection {} is not an intact read of its file",
                    call.call_id
                )));
            }
            let call_id = self.record_inspection_transaction(call).await?;
            self.notify_wake_waiters();
            Ok(crate::CriterionEvidenceRef { call_id })
        })
    }
}

// Compare only the most recent observation used by automatic citation. After
// A -> B -> A, recording A again must supersede B without mutating history.
async fn reusable_inspection_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    call: &ValidationCall,
) -> StoreResult<Option<String>> {
    let previous = sqlx::query_scalar::<_, String>(
        "SELECT body_json FROM validation_call_timeline WHERE attempt_id = ?
         AND json_extract(body_json, '$.command_summary') = ?
         ORDER BY observation DESC LIMIT 1",
    )
    .bind(call.attempt_id.to_string())
    .bind(&call.command_summary)
    .fetch_optional(&mut **transaction)
    .await?;
    let Some(body) = previous else { return Ok(None); };
    let prior: ValidationCall = decode(&body)?;
    let (old, new) = (&prior.evidence, &call.evidence);
    Ok((prior.attempt_id == call.attempt_id && prior.command_summary == call.command_summary
        && prior.is_intact_inspection()
        && old.validation_result.source_sha256 == new.validation_result.source_sha256
        && old.validation_result.bytes == new.validation_result.bytes)
        .then_some(prior.call_id))
}