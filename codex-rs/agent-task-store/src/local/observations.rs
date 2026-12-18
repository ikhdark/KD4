//! Append progress and host completion evidence with its wake event.
use super::*;
use sqlx::Acquire;
use crate::MutationEventId;

/// Own bounded host evidence until it can share a receipt's transaction. No
/// observation or durable wake is visible before that boundary. The session's
/// pending terminal record retains crash recovery; Drop handles observer loss.
pub struct DeferredHostCompletionWake {
    store: LocalAgentTaskStore,
    attempt_id: AttemptId,
    pending: Option<(String, String)>,
}

impl DeferredHostCompletionWake {
    pub async fn publish(&mut self) -> StoreResult<()> {
        let Some((origin, summary)) = self.pending.as_ref() else {
            return Ok(());
        };
        self.store
            .record_host_completion_observation(self.attempt_id, origin.clone(), summary.clone())
            .await?;
        self.pending = None;
        Ok(())
    }

    pub async fn seal_receipt(
        &mut self,
        receipt: ReceiptDraft,
    ) -> StoreResult<AgentReceipt> {
        let receipt = self.store.submit_agent_receipt_impl(
            self.attempt_id, receipt, self.pending.clone(),
        ).await?;
        self.pending = None;
        self.store.notify_wake_waiters();
        Ok(receipt)
    }
}

impl Drop for DeferredHostCompletionWake {
    fn drop(&mut self) {
        let Some((origin, summary)) = self.pending.take() else {
            return;
        };
        let store = self.store.clone();
        let attempt_id = self.attempt_id;
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                // The normal writer fences the exact attempt and deduplicates
                // the origin, including a receipt commit racing cancellation.
                if let Err(error) = store.record_host_completion_observation(attempt_id, origin, summary).await {
                    tracing::warn!(target: LOCAL_TRACE_TARGET, %attempt_id, %error, "deferred host completion remains pending for terminal recovery");
                }
            });
        }
    }
}

impl LocalAgentTaskStore {
    async fn append_observation_impl(
        &self,
        attempt_id: AttemptId,
        kind: ObservationKind,
        summary: String,
        call_id: Option<String>,
    ) -> StoreResult<RuntimeObservation> {
        if kind == ObservationKind::HostCompletion {
            return Err(StoreError::InvalidAssignment(
                "host completion observations require the host terminal boundary".into(),
            ));
        }
        if summary.trim().is_empty() {
            return Err(StoreError::InvalidAssignment(
                "observation summary cannot be empty".to_string(),
            ));
        }
        let acquire_started = Instant::now();
        let mut connection = self.pool.acquire().await.inspect_err(|error| {
            record_coordination_timing(
                "append_observation",
                "connection_acquire",
                acquire_started,
                Some(error),
            );
        })?;
        record_coordination_timing(
            "append_observation",
            "connection_acquire",
            acquire_started,
            None,
        );
        let begin_started = Instant::now();
        let mut transaction = connection.begin().await.inspect_err(|error| {
            record_coordination_timing(
                "append_observation",
                "transaction_begin",
                begin_started,
                Some(error),
            );
        })?;
        record_coordination_timing(
            "append_observation",
            "transaction_begin",
            begin_started,
            None,
        );
        let writer_started = Instant::now();
        let writer_result = lock_attempt_tx(&mut transaction, attempt_id).await;
        let writer_error = writer_result.as_ref().err().and_then(|error| match error {
            StoreError::Sql(error) => Some(error),
            _ => None,
        });
        record_coordination_timing(
            "append_observation",
            "writer_lock",
            writer_started,
            writer_error,
        );
        writer_result?;
        let attempt = require_active_current_attempt_tx(&mut transaction, attempt_id).await?;
        let assignment = load_assignment_tx(&mut transaction, attempt.assignment_id).await?;
        let observation = append_observation_tx(
            &mut transaction,
            &assignment,
            attempt_id,
            kind,
            summary,
            call_id,
        )
        .await?;
        if kind.is_meaningful_progress() {
            let workspace_id =
                assignment_workspace_id_tx(&mut transaction, assignment.assignment_id).await?;
            sqlx::query(
                "UPDATE workspace_actors
                 SET last_progress_at = ?, state = 'active', nudge_sent_at = NULL,
                     lease_expires_at = ?
                 WHERE workspace_id = ? AND attempt_id = ?",
            )
            .bind(encode(&observation.created_at)?)
            .bind(encode(
                &(observation.created_at
                    + chrono::Duration::seconds(crate::DEFAULT_WORKSPACE_LEASE_SECONDS)),
            )?)
            .bind(workspace_id)
            .bind(attempt_id.to_string())
            .execute(&mut *transaction)
            .await?;
        }
        transaction.commit().await?;
        Ok(observation)
    }

    pub fn append_observation(
        &self,
        attempt_id: AttemptId,
        kind: ObservationKind,
        summary: String,
        call_id: Option<String>,
    ) -> TaskStoreFuture<'_, RuntimeObservation> {
        Box::pin(async move {
            let result = self
                .append_observation_impl(attempt_id, kind, summary, call_id)
                .await;
            if result.is_ok() {
                self.notify_wake_waiters();
            }
            result
        })
    }

    /// Terminal diagnostics may follow an already-sealed authored receipt.
    /// The current-attempt fence and idempotency key are checked under the writer lock.
    pub fn record_host_completion_observation(
        &self,
        attempt_id: AttemptId,
        origin: String,
        summary: String,
    ) -> TaskStoreFuture<'_, ()> {
        self.record_host_completion_with_stop_cause(attempt_id, origin, summary, None)
    }

    pub fn record_host_completion_with_stop_cause(
        &self,
        attempt_id: AttemptId,
        origin: String,
        summary: String,
        stop_cause: Option<String>,
    ) -> TaskStoreFuture<'_, ()> {
        self.record_host_completion_impl(attempt_id, origin, summary, stop_cause)
    }

    pub fn record_host_completion_deferred(
        &self,
        attempt_id: AttemptId,
        origin: String,
        summary: String,
    ) -> TaskStoreFuture<'_, DeferredHostCompletionWake> {
        Box::pin(async move {
            validate_host_completion_observation(&origin, &summary, None)?;
            Ok(DeferredHostCompletionWake {
                store: self.clone(), attempt_id, pending: Some((origin, summary)),
            })
        })
    }

    fn record_host_completion_impl(
        &self,
        attempt_id: AttemptId,
        origin: String,
        summary: String,
        stop_cause: Option<String>,
    ) -> TaskStoreFuture<'_, ()> {
        Box::pin(async move {
            validate_host_completion_observation(&origin, &summary, stop_cause.as_deref())?;
            let mut transaction = self.pool.begin().await?;
            lock_attempt_tx(&mut transaction, attempt_id).await?;
            let attempt = load_attempt_tx(&mut transaction, attempt_id).await?;
            if load_current_attempt_tx(&mut transaction, attempt.assignment_id)
                .await?
                .attempt_id
                != attempt_id
            {
                return Err(StoreError::AttemptNotActive(attempt_id));
            }
            let assignment = load_assignment_tx(&mut transaction, attempt.assignment_id).await?;
            append_host_completion_tx(
                &mut transaction, &assignment, attempt_id, origin, summary, stop_cause,
            ).await?;
            transaction.commit().await?;
            self.notify_wake_waiters();
            Ok(())
        })
    }
}

pub(super) async fn append_observation_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    attempt_id: AttemptId,
    kind: ObservationKind,
    summary: String,
    call_id: Option<String>,
) -> StoreResult<RuntimeObservation> {
    append_observation_with_stop_cause_tx(
        transaction,
        assignment,
        attempt_id,
        kind,
        summary,
        call_id,
        None,
    )
    .await
}

pub(super) fn validate_host_completion_observation(
    origin: &str,
    summary: &str,
    stop_cause: Option<&str>,
) -> StoreResult<()> {
    if stop_cause.is_some_and(|cause| cause.is_empty() || cause.len() > 128) {
        return Err(StoreError::InvalidAssignment("invalid bounded execution stop cause".into()));
    }
    if origin.is_empty() || origin.len() > 256 || summary.is_empty() || summary.len() > 64 * 1024 {
        return Err(StoreError::InvalidAssignment("invalid bounded host completion observation".into()));
    }
    Ok(())
}

pub(super) async fn append_host_completion_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    attempt_id: AttemptId,
    origin: String,
    summary: String,
    stop_cause: Option<String>,
) -> StoreResult<()> {
    let existing = sqlx::query_scalar::<_, String>(
        "SELECT body_json FROM observations WHERE attempt_id = ? AND kind = ? AND json_extract(body_json, '$.call_id') = ? LIMIT 1")
        .bind(attempt_id.to_string()).bind(encode(&ObservationKind::HostCompletion)?).bind(&origin)
        .fetch_optional(&mut **transaction).await?;
    if existing.is_none() {
        append_observation_with_stop_cause_tx(
            transaction, assignment, attempt_id, ObservationKind::HostCompletion,
            summary, Some(origin), stop_cause,
        ).await?;
    }
    Ok(())
}

async fn append_observation_with_stop_cause_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    attempt_id: AttemptId,
    kind: ObservationKind,
    summary: String,
    call_id: Option<String>,
    execution_stop_cause: Option<String>,
) -> StoreResult<RuntimeObservation> {
    let observation = RuntimeObservation {
        execution_stop_cause,
        event_id: MutationEventId::new(),
        wake_event_id: WakeEventId::new(),
        assignment_id: assignment.assignment_id,
        attempt_id,
        kind,
        summary,
        call_id,
        created_at: Utc::now(),
    };
    sqlx::query("INSERT OR IGNORE INTO wake_streams (root_session_id, next_sequence, retained_from_sequence) VALUES (?, 1, 1)")
        .bind(&assignment.root_session_id)
        .execute(&mut **transaction)
        .await?;
    let wake_sequence = sqlx::query_scalar::<_, i64>(
        "SELECT next_sequence FROM wake_streams WHERE root_session_id = ?",
    )
    .bind(&assignment.root_session_id)
    .fetch_one(&mut **transaction)
    .await?;
    let retained_from = (wake_sequence - MAX_WAKE_EVENTS_PER_ROOT as i64 + 1).max(1);
    sqlx::query("UPDATE wake_streams SET next_sequence = ?, retained_from_sequence = ?, latest_event_id = ? WHERE root_session_id = ?")
        .bind(wake_sequence + 1)
        .bind(retained_from)
        .bind(observation.wake_event_id.to_string())
        .bind(&assignment.root_session_id)
        .execute(&mut **transaction)
        .await?;
    sqlx::query("INSERT INTO observations (event_id, wake_event_id, root_session_id, wake_sequence, assignment_id, attempt_id, kind, body_json, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(observation.event_id.to_string())
        .bind(observation.wake_event_id.to_string())
        .bind(&assignment.root_session_id)
        .bind(wake_sequence)
        .bind(observation.assignment_id.to_string())
        .bind(attempt_id.to_string())
        .bind(encode(&kind)?)
        .bind(encode(&observation)?)
        .bind(encode(&observation.created_at)?)
        .execute(&mut **transaction)
        .await?;
    Ok(observation)
}
