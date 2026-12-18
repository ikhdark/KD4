//! Publish, reconcile, and hydrate immutable task capsules and their sidecars.
use super::*;
use std::io::Write;
use crate::TaskCapsuleV1;

impl LocalAgentTaskStore {
    async fn attach_task_capsule_impl(
        &self,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
        canonical_payload: String,
    ) -> StoreResult<Assignment> {
        let capsule: TaskCapsuleV1 = serde_json::from_str(&canonical_payload)
            .map_err(|error| StoreError::InvalidTaskCapsule(error.to_string()))?;
        if capsule.schema_version != 1 {
            return Err(StoreError::InvalidTaskCapsule(format!(
                "unsupported schema version {}",
                capsule.schema_version
            )));
        }
        if capsule.assignment_id != assignment_id || capsule.attempt_id != attempt_id {
            return Err(StoreError::InvalidTaskCapsule(
                "assignment or attempt identity does not match attachment target".to_string(),
            ));
        }
        let rendered = serde_json::to_string(&capsule)?;
        if rendered.as_bytes() != canonical_payload.as_bytes() {
            return Err(StoreError::InvalidTaskCapsule(
                "payload is not the canonical TaskCapsuleV1 serialization".to_string(),
            ));
        }

        let capsule_path = task_capsule_path(&self.coordination_root, assignment_id);
        // Capsule publication/recovery share a per-assignment OS lease. Never
        // wait for storage ownership while holding the home-wide SQL writer.
        let lease_deadline = tokio::time::Instant::now() + DATABASE_BUSY_TIMEOUT;
        // Only lock acquisition is timed. A late blocking acquisition drops its
        // File without publishing; an admitted publication still owns settlement.
        let capsule_lease = tokio::time::timeout_at(lease_deadline, async {
            loop {
                if tokio::time::Instant::now() >= lease_deadline {
                    break Ok::<_, StoreError>(None);
                }
                if let Some(lease) = try_capsule_lease(capsule_path.with_extension("lock")).await? {
                    break Ok((tokio::time::Instant::now() < lease_deadline).then_some(lease));
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .ok()
        .transpose()?
        .flatten()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::TimedOut, "task capsule publication is busy"))?;
        let staging_path = task_capsule_staging_path(&self.coordination_root, assignment_id);
        let pool = self.pool.clone();
        // The sidecar alone is not a receipt; own filesystem publication and
        // database settlement even if the observer goes away.
        tokio::task::spawn_blocking(move || -> StoreResult<Assignment> {
            let _capsule_lease = capsule_lease;
            if let Some(parent) = staging_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let matches_retained = |path: &Path| -> StoreResult<bool> {
                use std::io::Read as _;
                let file = match std::fs::File::open(path) {
                    Ok(file) => file,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                    Err(error) => return Err(error.into()),
                };
                let mut bytes = Vec::new();
                file.take(canonical_payload.len() as u64 + 1).read_to_end(&mut bytes)?;
                if bytes != canonical_payload.as_bytes() {
                    return Err(StoreError::CorruptData(format!(
                        "retained capsule bytes conflict with the attachment at {}", path.display()
                    )));
                }
                Ok(true)
            };
            let published = matches_retained(&capsule_path)?;
            let staged = matches_retained(&staging_path)?;
            let writing_path = if published || staged {
                None
            } else {
                let path = staging_path.with_extension(format!("{}.writing", AttemptId::new()));
                let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
                if let Err(error) = file.write_all(canonical_payload.as_bytes())
                    .and_then(|()| file.sync_all())
                {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return Err(error.into());
                }
                Some(path)
            };

            let runtime = tokio::runtime::Handle::current();
            let authority = runtime.block_on(async {
                let mut transaction = pool.begin().await?;
                lock_assignment_tx(&mut transaction, assignment_id).await?;
                let assignment = load_assignment_tx(&mut transaction, assignment_id).await?;
                validate_capsule_contract_tx(&mut transaction, &assignment, &capsule).await
                    .map_err(|error| StoreError::InvalidTaskCapsule(error.to_string()))?;
                if let Some(attached) = assignment.task_capsule.as_deref() {
                    if attached == canonical_payload && published {
                        return Ok((assignment, None));
                    }
                    return Err(StoreError::TaskCapsuleAlreadyAttached(assignment_id));
                }
                let attempt = load_current_attempt_tx(&mut transaction, assignment_id).await?;
                if attempt.attempt_id != attempt_id || attempt.state != AttemptState::Active {
                    return Err(StoreError::AttemptNotActive(attempt_id));
                }
                Ok::<_, StoreError>((assignment, Some(transaction)))
            });
            let (mut assignment, transaction) = match authority {
                Ok(authority) => authority,
                Err(error) => {
                    if let Some(path) = writing_path {
                        let _ = std::fs::remove_file(path);
                    }
                    return Err(error);
                }
            };
            let Some(mut transaction) = transaction else {
                return Ok(assignment);
            };
            if let Some(path) = writing_path
                && let Err(error) = std::fs::rename(&path, &staging_path)
            {
                let _ = std::fs::remove_file(path);
                return Err(error.into());
            }
            if !published {
                std::fs::rename(&staging_path, &capsule_path)?;
            }
            runtime.block_on(async {
                sqlx::query("UPDATE assignments SET body_json = json_set(body_json, '$.task_capsule', ?) WHERE assignment_id = ?")
                    .bind(&canonical_payload).bind(assignment_id.to_string())
                    .execute(&mut *transaction).await?;
                transaction.commit().await?;
                Ok::<_, StoreError>(())
            })?;
            assignment.task_capsule = Some(canonical_payload);
            Ok(assignment)
        })
        .await
        .map_err(std::io::Error::other)?
    }

    pub(super) async fn reconcile_task_capsules(&self) -> StoreResult<()> {
        let capsule_dir = self.coordination_root.join("task_capsules");
        tokio::fs::create_dir_all(&capsule_dir).await?;
        let mut entries = tokio::fs::read_dir(&capsule_dir).await?;
        let mut page = Vec::with_capacity(128);
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if reap_abandoned_capsule_temporary(&capsule_dir, &path, name).await {
                continue;
            }
            let is_stage = name.starts_with('.') && name.ends_with(".staged.json");
            if !is_stage && (name.starts_with('.') || !name.ends_with(".json")) {
                continue;
            }
            let stem = if is_stage {
                name.strip_prefix('.').and_then(|name| name.strip_suffix(".staged.json"))
            } else {
                name.strip_suffix(".json")
            };
            let Some(stem) = stem else { continue; };
            let stem = stem.to_owned();
            page.push((path, stem, is_stage));
            if page.len() == 128 {
                self.reconcile_task_capsule_page(&capsule_dir, &mut page).await?;
            }
        }
        self.reconcile_task_capsule_page(&capsule_dir, &mut page).await
    }

    async fn reconcile_task_capsule_page(
        &self,
        capsule_dir: &Path,
        page: &mut Vec<(PathBuf, String, bool)>,
    ) -> StoreResult<()> {
        let ids = page.iter().map(|(_, stem, _)| stem).collect::<Vec<_>>();
        if ids.is_empty() {
            return Ok(());
        }
        // Unsupported records are never recovery candidates. Preserve their
        // sidecars without interpreting or moving them, including staged bytes.
        let rows = sqlx::query_as::<_, (String, bool, bool)>(
            "SELECT assignment_id,
                    CASE WHEN json_valid(body_json)
                         THEN coalesce(json_extract(body_json, '$.assignment_record_version') = ?, 0)
                         ELSE 0 END,
                    CASE WHEN json_valid(body_json)
                         THEN json_extract(body_json, '$.task_capsule') IS NOT NULL
                         ELSE 0 END
             FROM assignments WHERE assignment_id IN (SELECT value FROM json_each(?))",
        )
        .bind(ASSIGNMENT_RECORD_VERSION)
        .bind(encode(&ids)?)
        .fetch_all(&self.pool)
        .await?;
        let state = rows.into_iter().map(|(id, supported, attached)| (id, (supported, attached)))
            .collect::<HashMap<_, _>>();
        for (path, stem, is_stage) in page.drain(..) {
            if state.get(&stem).is_some_and(|&(supported, attached)| !supported || (!is_stage && attached)) {
                continue;
            }
            let lease_path = capsule_dir.join(format!("{stem}.lock"));
            let _capsule_lease = match try_capsule_lease(lease_path.clone()).await {
                Ok(Some(lease)) => lease,
                // A live publisher owns recovery; unrelated roots need not wait.
                Ok(None) => continue,
                // An inaccessible lease is assignment-local like an inaccessible
                // sidecar: settle nothing without it, as for a busy lease.
                Err(StoreError::Io(error)) => {
                    tracing::warn!(target: LOCAL_TRACE_TARGET, path = %lease_path.display(), capsule = %path.display(), %error, "task capsule lease unavailable; capsule left unsettled");
                    continue;
                }
                Err(error) => return Err(error),
            };
            // Each incomplete publication is isolated. Retain its bytes and
            // make the affected assignment fail closed, not the entire store.
            let mut invalid_payload = false;
            // Set once a stage has left its path for the published slot.
            let mut published_path: Option<PathBuf> = None;
            let result: StoreResult<()> = async {
                let payload = match tokio::fs::read_to_string(&path).await {
                    Ok(payload) => payload,
                    Err(error) => {
                        invalid_payload = error.kind() == std::io::ErrorKind::InvalidData;
                        return Err(error.into());
                    }
                };
                let capsule: TaskCapsuleV1 = match serde_json::from_str(&payload) {
                    Ok(capsule) => capsule,
                    Err(error) => {
                        invalid_payload = true;
                        return Err(error.into());
                    }
                };
                if capsule.schema_version != 1
                    || !is_canonical_persisted_task_capsule(&capsule, &payload)?
                {
                    invalid_payload = true;
                    return Err(StoreError::CorruptData("invalid or noncanonical capsule".into()));
                }
                // Acquire payloads before the shared writer. Another publisher
                // holds that writer through commit, so revalidate its durable
                // authority after admission instead of trusting this snapshot.
                let final_payload = if is_stage {
                    match tokio::fs::read(task_capsule_path(&self.coordination_root, capsule.assignment_id)).await {
                        Ok(bytes) => Some(bytes),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                        Err(error) => return Err(error.into()),
                    }
                } else {
                    None
                };
                let mut transaction = self.pool.begin().await?;
                let assignment = match load_assignment_tx(&mut transaction, capsule.assignment_id).await {
                    Ok(assignment) => assignment,
                    Err(error) => {
                        invalid_payload = matches!(error, StoreError::AssignmentNotFound(_));
                        return Err(error);
                    }
                };
                if let Err(error) = validate_capsule_contract_tx(&mut transaction, &assignment, &capsule).await {
                    // A capsule whose manifest no longer matches its assignment,
                    // e.g. an uncommitted publication after a repository identity
                    // upgrade, is payload-local like any other contract mismatch.
                    invalid_payload = matches!(error, StoreError::CorruptData(_)
                        | StoreError::AttemptNotFound(_) | StoreError::InvalidTaskCapsule(_));
                    return Err(error);
                }
                let expected_path = if is_stage {
                    task_capsule_staging_path(&self.coordination_root, capsule.assignment_id)
                } else { task_capsule_path(&self.coordination_root, capsule.assignment_id) };
                if path != expected_path || capsule.integration_plan != assignment.integration_plan {
                    invalid_payload = true;
                    return Err(StoreError::CorruptData("capsule scope or filename mismatch".into()));
                }
                if assignment.task_capsule.as_ref().is_some_and(|expected| expected != &payload) {
                    invalid_payload = true;
                    return Err(StoreError::CorruptData("capsule conflicts with authoritative assignment copy".into()));
                }
                transaction.rollback().await?;
                if is_stage {
                    let final_path = task_capsule_path(&self.coordination_root, capsule.assignment_id);
                    if let Some(final_payload) = final_payload {
                        if final_payload != payload.as_bytes() {
                            invalid_payload = true;
                            return Err(StoreError::CorruptData("capsule stage conflicts with published bytes".into()));
                        }
                        tokio::fs::remove_file(&path).await?;
                    } else {
                        tokio::fs::rename(&path, &final_path).await?;
                    }
                    published_path = Some(final_path);
                }
                let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
                // Another process may have changed the assignment since the first
                // check (e.g. upgraded its repository binding); classify exactly
                // as that check does, so a mismatch fails only this assignment.
                let current = match load_assignment_tx(&mut transaction, capsule.assignment_id).await {
                    Ok(current) => current,
                    Err(error) => {
                        invalid_payload = matches!(error, StoreError::AssignmentNotFound(_));
                        return Err(error);
                    }
                };
                if let Err(error) = validate_capsule_contract_tx(&mut transaction, &current, &capsule).await {
                    invalid_payload = matches!(error, StoreError::CorruptData(_)
                        | StoreError::AttemptNotFound(_) | StoreError::InvalidTaskCapsule(_));
                    return Err(error);
                }
                if current.task_capsule.as_ref().is_some_and(|expected| expected != &payload) {
                    invalid_payload = true;
                    return Err(StoreError::CorruptData("capsule authority changed during recovery".into()));
                }
                if current.task_capsule.is_none() {
                    sqlx::query("UPDATE assignments SET body_json = json_set(body_json, '$.task_capsule', ?) WHERE assignment_id = ?")
                        .bind(&payload).bind(capsule.assignment_id.to_string())
                        .execute(&mut *transaction).await?;
                }
                transaction.commit().await?;
                Ok(())
            }.await;
            if let Err(error) = result {
                // A sidecar's access failure is assignment-local, just like
                // payload damage. Never erase it or certify that task as read.
                // Database failures still invalidate the initialization.
                if matches!(error, StoreError::Io(_)) && !invalid_payload {
                    if is_stage && published_path.is_none() {
                        tracing::warn!(target: LOCAL_TRACE_TARGET, path = %path.display(), %error, "inaccessible staged task capsule retained; stage recovery is incomplete");
                    } else {
                        let retained = published_path.as_ref().unwrap_or(&path);
                        tracing::warn!(target: LOCAL_TRACE_TARGET, path = %retained.display(), %error, "inaccessible task capsule retained; its assignment remains unavailable");
                    }
                    continue;
                }
                if !invalid_payload {
                    return Err(error);
                }
                if !is_stage || published_path.is_some() {
                    // One damaged published capsule must not fail every store
                    // open, and with it every session start. Its bytes stay in
                    // place: attach cannot substitute them, nothing is
                    // backfilled, and each read of that assignment fails closed.
                    // A stage settled before its revalidation failed is that
                    // published capsule now; no stage remains to quarantine.
                    let retained = published_path.as_ref().unwrap_or(&path);
                    tracing::warn!(target: LOCAL_TRACE_TARGET, path = %retained.display(), %error, "invalid published task capsule retained; its assignment fails closed and unrelated tasks remain available");
                    continue;
                }
                // Keep one diagnostic payload per staging name without making
                // it a candidate on every subsequent startup. Never overwrite
                // an earlier quarantined payload.
                let quarantine = path.with_extension("invalid");
                let quarantine_result: std::io::Result<()> = async {
                    if !tokio::fs::try_exists(&quarantine).await? {
                        tokio::fs::rename(&path, &quarantine).await?;
                    }
                    Ok(())
                }.await;
                if let Err(error) = quarantine_result {
                    // Another initializer may have moved it already, or its
                    // access mode may permit reads but forbid rename. Neither
                    // case invalidates unrelated assignments.
                    tracing::warn!(target: LOCAL_TRACE_TARGET, path = %path.display(), %error, "invalid task capsule could not be quarantined; unrelated tasks remain available");
                }
                tracing::warn!(target: LOCAL_TRACE_TARGET, path = %path.display(), %error, "invalid unpublished task capsule retained; unrelated tasks remain available");
            }
        }
        Ok(())
    }

    pub fn attach_task_capsule(
        &self,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
        canonical_payload: String,
    ) -> TaskStoreFuture<'_, Assignment> {
        Box::pin(async move {
            let result = self
                .attach_task_capsule_impl(assignment_id, attempt_id, canonical_payload)
                .await;
            if result.is_ok() {
                self.notify_wake_waiters();
            }
            result
        })
    }
}

async fn validate_capsule_contract_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    capsule: &TaskCapsuleV1,
) -> StoreResult<()> {
    let attempt = load_attempt_tx(transaction, capsule.attempt_id).await?;
    // Corrections keep the original immutable capsule, not the current attempt.
    if capsule.schema_version != 1 || capsule.assignment_id != assignment.assignment_id
        || attempt.assignment_id != assignment.assignment_id || attempt.ordinal != 0
        || capsule.assignment_kind != assignment.assignment_kind
        || capsule.capability_profile != assignment.capability_profile
        || capsule.objective != assignment.objective
        || capsule.requirements != assignment.acceptance_criteria
        || capsule.read_scope != assignment.read_scope || capsule.write_scope != assignment.write_scope
        || capsule.stop_condition != assignment.stop_condition
        || capsule.dependencies != assignment.dependencies || capsule.risk_hints != assignment.risk_hints
        || capsule.contract_claims != assignment.contract_claims
        || capsule.relation != assignment.relation
        || capsule.integration_plan != assignment.integration_plan
        || capsule.prohibited_changes != assignment.prohibited_changes
        || capsule.required_evidence != assignment.required_evidence
    {
        return Err(StoreError::CorruptData("capsule does not match its original admitted contract".into()));
    }
    if let Some(manifest) = &capsule.source_manifest {
        manifest.verify()?;
        if manifest.repository_id != assignment.repository_id || manifest.workspace_id != assignment.workspace_id
            || capsule.workspace_manifest_hash != manifest.sha256 || capsule.source_manifest_error.is_some()
            || (!assignment.write_scope.is_empty() && manifest.scopes != assignment.write_scope)
        {
            return Err(StoreError::InvalidTaskCapsule("source manifest does not match admitted repository/scopes".into()));
        }
    }
    Ok(())
}

async fn restore_missing_capsule(path: PathBuf, payload: String) -> StoreResult<()> {
    tokio::task::spawn_blocking(move || -> StoreResult<()> {
        let temporary = path.with_extension(format!("{}.repair", AttemptId::new()));
        let result = (|| -> StoreResult<()> {
            let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
            // Best-effort liveness marker for startup reaping: a crashed writer's
            // lock dies with it, a live writer's does not. Released by the drop
            // below, before the link.
            let _ = file.try_lock();
            file.write_all(payload.as_bytes())?;
            file.sync_all()?;
            drop(file);
            // Atomic no-clobber publication: never overwrite conflicting evidence.
            match std::fs::hard_link(&temporary, &path) {
                Ok(()) => tracing::info!(target: LOCAL_TRACE_TARGET, "restored missing capsule from validated immutable authority"),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    if std::fs::read(&path)? != payload.as_bytes() {
                        return Err(StoreError::CorruptData("capsule repair conflicts with existing sidecar".into()));
                    }
                }
                Err(error) => return Err(error.into()),
            }
            Ok(())
        })();
        let _ = std::fs::remove_file(temporary);
        result
    }).await.map_err(std::io::Error::other)?
}

pub(super) fn task_capsule_path(coordination_root: &Path, assignment_id: AssignmentId) -> PathBuf {
    coordination_root
        .join("task_capsules")
        .join(format!("{assignment_id}.json"))
}

/// Lock files are retained: deleting an unlocked pathname can erase a live
/// successor's lock. File drop releases the OS lease, including process death.
pub(super) async fn try_capsule_lease(path: PathBuf) -> StoreResult<Option<std::fs::File>> {
    tokio::task::spawn_blocking(move || -> std::io::Result<Option<std::fs::File>> {
        if let Some(parent) = path.parent() { std::fs::create_dir_all(parent)?; }
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }).await.map_err(std::io::Error::other)?.map_err(StoreError::from)
}

/// Read-repair temporaries are written without the assignment lease, so their
/// age is part of the proof that the writer is gone.
const CAPSULE_REPAIR_TEMP_GRACE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Startup reaping of publication temporaries a crash left behind: the attach
/// temporary `.{assignment}.staged.{attempt}.writing` and the read-repair
/// temporary `{assignment}.{attempt}.repair`. Returns true when `name` is such
/// a temporary (reaped or deliberately retained) so it is not treated as a
/// capsule. Removal needs proof that no live writer can own it: the assignment
/// lease, which attach holds from before it creates its temporary until after
/// it removes or renames it, and, for a repair temporary that no lease
/// protects, an age past the grace plus the temporary's own lock, which its
/// writer holds and the OS drops with the process. Any doubt retains the file.
async fn reap_abandoned_capsule_temporary(capsule_dir: &Path, path: &Path, name: &str) -> bool {
    let (assignment, attempt, repair) =
        if let Some(rest) = name.strip_prefix('.').and_then(|rest| rest.strip_suffix(".writing")) {
            let Some((assignment, attempt)) = rest.split_once(".staged.") else { return false; };
            (assignment, attempt, false)
        } else if let Some(rest) = name.strip_suffix(".repair") {
            let Some((assignment, attempt)) = rest.split_once('.') else { return false; };
            (assignment, attempt, true)
        } else {
            return false;
        };
    match (AssignmentId::parse(assignment), AttemptId::parse(attempt)) {
        (Ok(id), Ok(_)) if id.to_string() == assignment => {}
        _ => return false,
    }
    let lease_path = capsule_dir.join(format!("{assignment}.lock"));
    let _lease = match try_capsule_lease(lease_path.clone()).await {
        Ok(Some(lease)) => lease,
        // A live publisher owns its temporary.
        Ok(None) => return true,
        Err(error) => {
            tracing::warn!(target: LOCAL_TRACE_TARGET, path = %lease_path.display(), temporary = %path.display(), %error, "task capsule lease unavailable; temporary retained");
            return true;
        }
    };
    let temporary = path.to_path_buf();
    let reaped = tokio::task::spawn_blocking(move || -> std::io::Result<bool> {
        if repair {
            let file = std::fs::OpenOptions::new().read(true).write(true).open(&temporary)?;
            let aged = file.metadata()?.modified().ok()
                .and_then(|modified| std::time::SystemTime::now().duration_since(modified).ok())
                .is_some_and(|age| age >= CAPSULE_REPAIR_TEMP_GRACE);
            // Unsupported or contended locking fails closed.
            if !aged || file.try_lock().is_err() {
                return Ok(false);
            }
            drop(file);
        }
        std::fs::remove_file(&temporary)?;
        Ok(true)
    })
    .await
    .map_err(std::io::Error::other)
    .and_then(|result| result);
    match reaped {
        Ok(true) => tracing::info!(target: LOCAL_TRACE_TARGET, temporary = %path.display(), "reaped abandoned task capsule temporary"),
        Ok(false) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(target: LOCAL_TRACE_TARGET, temporary = %path.display(), %error, "task capsule temporary could not be reaped; retained"),
    }
    true
}

fn task_capsule_staging_path(coordination_root: &Path, assignment_id: AssignmentId) -> PathBuf {
    coordination_root
        .join("task_capsules")
        .join(format!(".{assignment_id}.staged.json"))
}

pub(super) async fn hydrate_task_capsule(
    pool: &SqlitePool,
    coordination_root: &Path,
    assignment: &mut Assignment,
) -> StoreResult<()> {
    let capsule_path = task_capsule_path(coordination_root, assignment.assignment_id);
    let (canonical_payload, restore_missing) = match tokio::fs::read_to_string(&capsule_path).await {
        Ok(payload) => (payload, false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // The committed assignment copy is the attachment authority. A stage
            // without it is an uncommitted publication: attach stages, publishes
            // and only then commits that copy, while readers do not take the
            // assignment lock, so a concurrent read can observe the stage before
            // the published file. Startup reconciliation settles crash leftovers,
            // and attach still refuses to publish over an unresolved stage.
            let Some(payload) = assignment.task_capsule.as_ref() else { return Ok(()); };
            (payload.clone(), true)
        }
        Err(error) => return Err(error.into()),
    };
    let capsule: TaskCapsuleV1 = serde_json::from_str(&canonical_payload)?;
    let mut transaction = pool.begin().await?;
    validate_capsule_contract_tx(&mut transaction, assignment, &capsule).await?;
    transaction.commit().await?;
    if capsule.schema_version != 1 || capsule.assignment_id != assignment.assignment_id {
        return Err(StoreError::CorruptData(
            "persisted TaskCapsuleV1 identity or schema version is invalid".to_string(),
        ));
    }
    // Startup retains a mismatched published capsule instead of failing the
    // store, so reads must reject it here rather than rely on reconciliation.
    if capsule.integration_plan != assignment.integration_plan {
        return Err(StoreError::CorruptData(
            "persisted TaskCapsuleV1 integration plan does not match its assignment".to_string(),
        ));
    }
    if !is_canonical_persisted_task_capsule(&capsule, &canonical_payload)? {
        return Err(StoreError::CorruptData(
            if restore_missing {
                "noncanonical authoritative capsule"
            } else {
                "persisted TaskCapsuleV1 payload is not canonical"
            }.to_string(),
        ));
    }
    if assignment
        .task_capsule
        .as_ref()
        .is_some_and(|expected| expected != &canonical_payload)
    {
        return Err(StoreError::CorruptData(
            "task capsule does not match its authoritative assignment copy".to_string(),
        ));
    }
    if restore_missing {
        // Repair only after the common authority, identity and canonical-byte
        // checks. The immutable payload needs no second decode or SQL read.
        restore_missing_capsule(capsule_path, canonical_payload).await?;
    }
    // Publication precedes commit. A sidecar without the authoritative copy
    // cannot turn this database snapshot into an attachment receipt. Startup
    // reconciliation may settle crash leftovers under the assignment writer.
    Ok(())
}

fn is_canonical_persisted_task_capsule(
    capsule: &TaskCapsuleV1,
    payload: &str,
) -> StoreResult<bool> {
    let canonical = serde_json::to_string(capsule)?;
    if canonical == payload {
        return Ok(true);
    }

    // Compare the immutable role-based wire form without rewriting its bytes.
    let Some((role, _)) = AssignmentKind::LEGACY_ROLES
        .iter()
        .find(|(_, kind)| *kind == capsule.assignment_kind)
    else {
        return Ok(false);
    };
    let kind = serde_json::to_string(&capsule.assignment_kind)?;
    let canonical = canonical.replacen(
        &format!(",\"assignment_kind\":{kind}"),
        &format!(",\"role\":\"{role}\""),
        1,
    );
    Ok(matches_canonical_or_planless(capsule, &canonical, payload))
}

fn matches_canonical_or_planless(capsule: &TaskCapsuleV1, canonical: &str, payload: &str) -> bool {
    if canonical == payload {
        return true;
    }

    // Capsules written before integration_plan was added are immutable. Their
    // assignments deserialize the missing field as SingleWriter too. Accept
    // exactly that earlier compact serialization without rewriting either copy.
    if capsule.integration_plan == IntegrationPlan::SingleWriter {
        const DEFAULT_PLAN_FIELD: &str = ",\"integration_plan\":\"single_writer\"";
        if let Some((before, after)) = canonical.split_once(DEFAULT_PLAN_FIELD) {
            return payload == format!("{before}{after}");
        }
    }
    false
}
