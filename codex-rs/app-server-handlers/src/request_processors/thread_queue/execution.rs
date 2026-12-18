use super::MAX_QUEUE_BYTES;
use super::PauseFence;
use super::PendingStart;
use super::Queue;
use super::QueueAttemptError;
use super::QueueOrigin;
use super::QueuePauseSnapshot;
use super::RefusedQueueStart;
use super::ThreadQueueRequestProcessor;
use super::parse_thread_id_for_request;
use super::queue_error;
use super::require_queue_revision;
use super::retain_valid_text_spans;
use super::validate_queue_submission_id;
use codex_app_server_protocol_types::ThreadQueueStartParams;
use codex_app_server_protocol_types::ThreadQueueStartResponse;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnItemsView;
use codex_app_server_protocol_types::TurnStatus;
use crate::request_processors::AgentStatus;
use crate::request_processors::Arc;
use crate::request_processors::Duration;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::RequestId;
use crate::request_processors::Result;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadStore;
use crate::request_processors::TurnStartParams;
use crate::request_processors::V2UserInput;
use crate::request_processors::invalid_params;
use crate::request_processors::invalid_request;
use crate::request_processors::turn_processor::QueuedTurnStartError;
use sha2::Digest as _;
use sha2::Sha256;
use tokio_util::sync::CancellationToken;

const QUEUE_RETRY_INITIAL: Duration = Duration::from_millis(125);
const QUEUE_RETRY_MAX_DELAY: Duration = Duration::from_secs(2);
const QUEUE_RECOVERY_ATTEMPTS: usize = 5;

impl ThreadQueueRequestProcessor {
    pub(crate) async fn start(
        &self,
        params: ThreadQueueStartParams,
        origin: QueueOrigin,
        cancellation: Option<tokio_util::sync::CancellationToken>,
    ) -> Result<ThreadQueueStartResponse, JSONRPCErrorError> {
        let id = parse_thread_id_for_request(&params.thread_id)?;
        validate_queue_submission_id(&params.queued_submission_id)?;
        let processor = self.clone();
        // Own the entire durable claim -> submit -> consume sequence on disconnect.
        self.background_tasks
            .spawn(async move {
                processor
                    .start_inner(
                        id,
                        Some(&params.queued_submission_id),
                        params.expected_revision,
                        Some(origin),
                        cancellation,
                        None,
                    )
                    .await?
                    .ok_or_else(|| invalid_params("queued submission not found"))
            })
            .await
            .map_err(queue_error)?
    }

    async fn replay_accepted_start(
        &self,
        id: ThreadId,
        turn_id: String,
        origin: QueueOrigin,
    ) -> ThreadQueueStartResponse {
        let turn = match self.thread_manager.get_thread(id).await {
            Ok(thread) => match self.turn_processor.replay_turn_start(
                &origin.request_id,
                id,
                &thread,
                turn_id.clone(),
            ).await {
                Ok(response) => return ThreadQueueStartResponse { turn: response.turn },
                Err(error) => {
                    tracing::debug!(target: "codex_app_server_handlers::request_processors::thread_queue", %id, %turn_id, error = %error.message, "could not refresh accepted queue start outcome");
                    None
                }
            },
            Err(_) => {
                let history = self.thread_store.read_thread(codex_thread_store::ReadThreadParams {
                    thread_id: id,
                    include_archived: false,
                    include_history: true,
                }).await.ok().and_then(|thread| thread.history);
                if let Some(history) = history {
                    let accepted_turn_id = turn_id.clone();
                    tokio::task::spawn_blocking(move || {
                        codex_app_server_protocol_projection::build_turns_from_rollout_items_with_items_view(
                            &history.items,
                            TurnItemsView::NotLoaded,
                        ).into_iter().find(|turn| turn.id == accepted_turn_id)
                    }).await.ok().flatten()
                } else {
                    None
                }
            }
        };
        self.outgoing.record_turn_start_scope(&origin.request_id, id, &turn_id).await;
        // A settled queue receipt establishes the original start even if the
        // current turn projection is unavailable (for example, after rollback).
        // In that case replay the original start acknowledgement, not a
        // fabricated new turn or a claim about its present terminal status.
        ThreadQueueStartResponse {
            turn: turn.unwrap_or_else(|| Turn {
                id: turn_id,
                items: Vec::new(),
                items_view: TurnItemsView::NotLoaded,
                error: None,
                status: TurnStatus::InProgress,
                started_at: None,
                completed_at: None,
                duration_ms: None,
                timing: None,
                surfaced_result: None,
            }),
        }
    }

    async fn start_inner(
        &self,
        id: ThreadId,
        selected: Option<&str>,
        expected_revision: Option<u64>,
        origin: Option<QueueOrigin>,
        cancellation: Option<tokio_util::sync::CancellationToken>,
        automatic_cancel: Option<&CancellationToken>,
    ) -> Result<Option<ThreadQueueStartResponse>, QueueAttemptError> {
        let (guard, publication) = if let Some(cancel) = automatic_cancel {
            tokio::select! {
                biased;
                _ = self.kick_shutdown.cancelled() => return Ok(None),
                _ = cancel.cancelled() => return Ok(None),
                admission = self.lock_for_queue(id) => admission?,
            }
        } else {
            self.lock_for_queue(id).await?
        };
        if cancellation.as_ref().is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
            return Err(invalid_request("queued start was cancelled by startup interrupt").into());
        }
        let mut queue = self.load(id).await?;
        let accepted = |queue: &Queue, selected| {
            queue.accepted.iter().map(|receipt| &receipt.0)
                .find(|receipt| !receipt.steered && receipt.queued_submission_id == selected)
                .map(|receipt| receipt.turn_id.clone())
        };
        if let (Some(selected), Some(origin)) = (selected, origin.as_ref()) {
            if let Some(outcome) = queue.rolled_back_submission(selected) {
                return Err(outcome.retry_error().into());
            }
            if let Some(turn_id) = accepted(&queue, selected) {
                drop(guard);
                return Ok(Some(self.replay_accepted_start(id, turn_id, origin.clone()).await));
            }
        }
        self.recover(id, &mut queue).await?;
        if let (Some(selected), Some(origin)) = (selected, origin.as_ref()) {
            if let Some(outcome) = queue.rolled_back_submission(selected) {
                return Err(outcome.retry_error().into());
            }
            if let Some(turn_id) = accepted(&queue, selected) {
                drop(guard);
                return Ok(Some(self.replay_accepted_start(id, turn_id, origin.clone()).await));
            }
        }
        require_queue_revision(&queue, expected_revision)?;
        let pause_fence = self.origins.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pause_fences.get(&id).cloned();
        if let Some(fence) = pause_fence {
            if selected.is_none() {
                return Ok(None);
            }
            if !fence.failed {
                return Err(invalid_request("thread queue pause is settling; retry the queued start").into());
            }
            // Before a manual start can resume an unresolved pause, retire
            // the old capabilities under this admission and finish the pause.
            self.origins.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear_thread(id);
            if !queue.paused && (!queue.submissions.is_empty() || queue.pending_start.is_some()) {
                queue.paused = true;
                self.save(id, &mut queue).await?;
                self.publish_recovery(id, queue.revision);
            }
            self.finish_pause_fence(id, &fence.generation, true);
        }
        if queue.pending_start.is_some() {
            // An automatic owner can wait for the existing handoff to settle.
            // Re-run recovery under a fresh admission; never submit it again.
            return Err(QueueAttemptError {
                error: invalid_request("a queued submission is still starting"),
                retryable: automatic_cancel.is_some(),
            });
        }
        if selected.is_none() && queue.paused {
            return Ok(None);
        }
        let item = match selected {
            Some(selected) => queue.submissions.iter().find(|item| item.id == selected),
            None => queue.submissions.first(),
        };
        let Some(item) = item.cloned() else {
            return Ok(None);
        };
        // An explicit starter owns only this submission. Automatic starts use
        // its original connection, never the last client to touch the thread.
        let mut origin = match origin.or_else(|| self.origin(id, &item.id)) {
            Some(origin) => origin,
            None => return Ok(None),
        };
        let connections = self
            .thread_state_manager
            .subscribed_connection_ids(id)
            .await;
        if selected.is_none() && !connections.contains(&origin.request_id.connection_id) {
            return Ok(None);
        }
        if !self.insert_origin(id, item.id.clone(), origin.clone()).await {
            return Err(invalid_request("queue origin connection is closed").into());
        }
        if selected.is_none() {
            origin.request_id.request_id =
                RequestId::String(format!("thread-queue-{}", uuid::Uuid::new_v4()));
        }
        let thread = self
            .thread_manager
            .get_thread(id)
            .await
            .map_err(queue_error)?;
        let turn_id = thread.reserve_turn_id();
        let mut execution_input = match queue.execution_inputs.get(&item.id) {
            Some(input) => (**input).clone(),
            None if item
                .input
                .iter()
                .any(|input| matches!(input, V2UserInput::LocalImage { .. })) =>
            {
                return Err(invalid_request(
                    "queued local image predates immutable snapshots; update the submission before starting it",
                ).into());
            }
            None => item.input.clone(),
        };
        retain_valid_text_spans(&mut execution_input);
        if let Some(cancel) = automatic_cancel
            && (cancel.is_cancelled()
                || self.kick_shutdown.is_cancelled()
                || matches!(thread.agent_status().await, AgentStatus::Running | AgentStatus::Shutdown | AgentStatus::Errored(_) | AgentStatus::Interrupted))
        {
            return Ok(None);
        }
        let paused_before_claim = queue.paused;
        let execution_started_before_claim = queue
            .task_observations
            .get(&item.id)
            .and_then(|observation| observation.execution_started_at_unix_ms);
        queue.paused = false;
        if let Some(observation) = queue.task_observations.get_mut(&item.id) {
            observation
                .execution_started_at_unix_ms
                .get_or_insert_with(crate::request_processors::turn_processor::task_wall_time_ms);
        }
        queue.pending_start = Some(PendingStart {
            submission_id: item.id.clone(),
            turn_id: turn_id.clone(),
        });
        self.save(id, &mut queue).await?;
        if let Some(observation) = queue.task_observations.get(&item.id) {
            crate::request_processors::turn_processor::observe_task_boundary(
                id,
                &item.id,
                Some(&turn_id),
                "queue_execution_start",
                observation
                    .execution_started_at_unix_ms
                    .unwrap_or(observation.accepted_at_unix_ms),
                None,
            );
        }
        let result = self
            .turn_processor
            .start_queued_turn(
                origin.request_id,
                TurnStartParams {
                    thread_id: id.to_string(),
                    client_user_message_id: item.client_user_message_id.clone(),
                    input: execution_input,
                    ..Default::default()
                },
                (origin.client_name, origin.client_version),
                origin.supports_openai_form_elicitation,
                turn_id.clone(),
                cancellation,
            )
            .await;
        match result {
            Ok(response) => {
                if response.turn.id != turn_id
                    && let Some(pending) = queue.pending_start.as_mut()
                {
                    // A retained direct submission won the identity. Persist
                    // the actual owner before reporting success so cold and
                    // live recovery both check the original input's custody.
                    pending.turn_id.clone_from(&response.turn.id);
                    self.save(id, &mut queue).await.map_err(QueueAttemptError::after_core_admission)?;
                    self.recover(id, &mut queue).await.map_err(QueueAttemptError::after_core_admission)?;
                    if let Some(outcome) = queue.rolled_back_submission(&item.id) {
                        return Err(outcome.retry_error().into());
                    }
                    if queue.pending_start.is_none()
                        && !queue.accepted.iter().any(|receipt| receipt.0.queued_submission_id == item.id)
                    {
                        let mut error = invalid_request("the original submission input could not be reconciled; the queue entry was retained");
                        error.data = Some(serde_json::json!({
                            "reason": "submissionOutcomeUnknown", "turnId": response.turn.id,
                        }));
                        return Err(error.into());
                    }
                }
                // Keep pending_start and its input until persisted history takes
                // custody. The input event reconciles that handoff; completion
                // and later queue requests remain recovery paths.
                drop(guard);
                self.changed(id, queue.revision, publication).await;
                Ok(Some(ThreadQueueStartResponse {
                    turn: response.turn,
                }))
            }
            Err(QueuedTurnStartError::Refused(error)) => {
                // Retain the exact pre-submit proof until the release persists.
                // If the first write fails, later recovery must not convert
                // this known refusal into an uncertain, paused start.
                self.origins.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .refused_starts.insert(id, RefusedQueueStart {
                        submission_id: item.id.clone(),
                        turn_id,
                        paused_before_claim,
                        execution_started_before_claim,
                    });
                let revision = queue.revision;
                if let Err(recovery_error) = self.recover(id, &mut queue).await {
                    tracing::warn!(target: "codex_app_server_handlers::request_processors::thread_queue", %id, error = %recovery_error.error.message, "queued start refusal cleanup remains pending");
                    self.publish_recovery(id, revision);
                    self.retry_queue_recovery(id);
                }
                Err(error.into())
            }
            Err(QueuedTurnStartError::OutcomeUnknown(error)) => {
                // The acknowledgement can fail after installation. Recovery,
                // not a blind retry, decides whether input was actually recorded.
                drop(guard);
                self.changed(id, queue.revision, publication).await;
                self.retry_queue_recovery(id);
                Err(error.into())
            }
        }
    }

    fn retry_queue_recovery(&self, id: ThreadId) {
        {
            let mut origins = self.origins.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(requested) = origins.recovery_requests.get_mut(&id) {
                *requested = true;
                return;
            }
            origins.recovery_requests.insert(id, false);
        }
        let processor = self.clone();
        self.background_tasks.spawn(async move {
            loop {
                let mut delay = QUEUE_RETRY_INITIAL;
                for attempt in 1..=QUEUE_RECOVERY_ATTEMPTS {
                    let Err(error) = processor.recover_owned(id).await else {
                        break;
                    };
                    if !error.retryable || attempt == QUEUE_RECOVERY_ATTEMPTS {
                        tracing::warn!(target: "codex_app_server_handlers::request_processors::thread_queue", %id, error = %error.error.message, "queued start recovery remains pending");
                        break;
                    }
                    // Never cancel an admitted recovery or its SQLite write.
                    // Stopping delayed retries leaves the durable claim intact.
                    tokio::select! {
                        biased;
                        _ = processor.kick_shutdown.cancelled() => break,
                        _ = tokio::time::sleep(delay) => {},
                    }
                    if processor.thread_manager.get_thread(id).await.is_err() {
                        break;
                    }
                    delay = (delay * 2).min(QUEUE_RETRY_MAX_DELAY);
                }
                let mut origins = processor.origins.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if origins.recovery_requests.get_mut(&id).is_some_and(std::mem::take) {
                    continue;
                }
                origins.recovery_requests.remove(&id);
                break;
            }
        });
    }

    pub(in crate::request_processors) async fn pause(&self, id: ThreadId, turn_id: &str) -> Result<(), JSONRPCErrorError> {
        use codex_protocol::timing::observations;

        let observation = observations::runtime_async_enabled().then(|| {
            observations::Span::start_queued(
                "terminal_queue_pause",
                &id.to_string(),
                turn_id,
                turn_id,
                serde_json::Value::Null,
            )
        });
        let result = self.pause_with_result(id).await;
        if let Some(observation) = observation {
            observation.finish(
                if result.is_ok() { "owner_returned" } else { "error" },
                serde_json::Value::Null,
            );
        }
        if let Err(error) = &result {
            tracing::warn!(target: "codex_app_server_handlers::request_processors::thread_queue", %id, error = %error.message, "failed to pause thread queue");
        }
        result
    }

    pub(in crate::request_processors) fn pause_with_result(
        &self,
        id: ThreadId,
    ) -> impl std::future::Future<Output = Result<(), JSONRPCErrorError>> + use<> {
        // Set the fence and start its owner now, not when the RPC polls the wait.
        let pause = self.state_db.as_ref().map(|_| self.begin_pause(id));
        async move {
            match pause {
                Some(pause) => pause.await,
                None => Ok(()),
            }
        }
    }

    fn begin_pause(
        &self,
        id: ThreadId,
    ) -> impl std::future::Future<Output = Result<(), JSONRPCErrorError>> + use<> {
        // Fence automatic work before the first fallible await, without
        // retiring origins from a newer mutation outside the file lock.
        let generation = Arc::new(());
        {
            let mut origins = self.origins.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            origins.pause_fences.insert(id, PauseFence { generation: Arc::clone(&generation), failed: false });
            origins.cancel_kick_wait(id);
        }
        let processor = self.clone();
        let owner_generation = Arc::clone(&generation);
        let owner = self.background_tasks.spawn({
            let processor = processor.clone();
            async move {
                let result = processor.pause_owned(id).await;
                if processor.finish_pause_fence(id, &owner_generation, result.is_ok()) {
                    // An add admitted after empty preflight may have deferred its
                    // kick to this fence. Older origins were retired under lock.
                    processor.kick(id);
                }
                result
            }
        });
        async move {
            match owner.await {
                Ok(result) => result,
                Err(error) => {
                    processor.finish_pause_fence(id, &generation, false);
                    Err(queue_error(error))
                }
            }
        }
    }

    fn finish_pause_fence(&self, id: ThreadId, generation: &Arc<()>, settled: bool) -> bool {
        let mut origins = self.origins.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(fence) = origins.pause_fences.get_mut(&id)
            && Arc::ptr_eq(&fence.generation, generation)
        {
            if settled {
                origins.pause_fences.remove(&id);
                return true;
            }
            fence.failed = true;
        }
        false
    }

    async fn pause_owned(&self, id: ThreadId) -> Result<(), JSONRPCErrorError> {
        let db = self.db()?;
        if let Ok(thread) = self.thread_manager.get_thread(id).await
            && thread.rollout_path().is_none()
        {
            return Ok(());
        }
        // Without queued prompts or capabilities there is nothing to protect:
        // skip the lock file, queue write, and change notification.
        let (has_queued, snapshot) = match db.read_thread_queue(id).await {
            Ok(Some(payload)) => {
                let preflight = self.queue_codec(move || {
                    let queue: Queue = serde_json::from_str(&payload)?;
                    let has_queued = !queue.submissions.is_empty() || queue.pending_start.is_some();
                    // Retain only one bounded preflight and re-read visibility
                    // and the row under admission before using it for mutation.
                    let snapshot = (has_queued && payload.len() <= MAX_QUEUE_BYTES).then(|| {
                        QueuePauseSnapshot {
                            fingerprint: Sha256::digest(payload.as_bytes()).into(),
                            queue,
                        }
                    });
                    Ok::<_, serde_json::Error>((has_queued, snapshot))
                }).await;
                match preflight {
                    Ok(Ok(snapshot)) => snapshot,
                    // Let the locked path report an unreadable queue.
                    _ => (true, None),
                }
            }
            Ok(None) => (false, None),
            Err(_) => (true, None),
        };
        if !has_queued && !self.has_origins(id) {
            return Ok(());
        }

        let admission = self.lock_for_queue(id).await?;
        // Retire the current origins under the same admission as recovery and
        // the pause. A later explicit start can replace them only after our
        // durable mutation, and recovery must already see them retired.
        self.origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear_thread(id);
        self.mutate_locked_with_pause_snapshot(id, admission, snapshot, |queue| {
            // Preserve pause intent when preflight saw queued work, even if
            // recovery removed the last entry. An empty, origins-only cleanup
            // still avoids creating a paused queue record.
            let changed = !queue.paused
                && (has_queued || !queue.submissions.is_empty() || queue.pending_start.is_some());
            if changed {
                queue.paused = true;
            }
            Ok(((), changed))
        })
        .await
        .map(|((), _)| ())
    }

    pub(in crate::request_processors) fn input_recorded(&self, id: ThreadId) {
        if self.has_origins(id) {
            // The event listener must never wait behind the start that may
            // still hold the lock while core is publishing this input event.
            self.retry_queue_recovery(id);
        }
    }

    pub(in crate::request_processors) fn shutdown_automatic_starts(&self) {
        self.kick_shutdown.cancel();
    }

    pub(in crate::request_processors) fn kick(&self, id: ThreadId) {
        if self.kick_shutdown.is_cancelled() {
            return;
        }
        let Some(cancel) = self.origins.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .begin_kick_wait(id) else {
            return;
        };
        let processor = self.clone();
        self.background_tasks.spawn(async move {
            loop {
                processor.run_kick(id, &cancel).await;
                if !processor.origins.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .finish_kick_attempt(id, &cancel)
                {
                    break;
                }
            }
        });
    }

    async fn run_kick(&self, id: ThreadId, cancel: &CancellationToken) {
        let Ok(thread) = self.thread_manager.get_thread(id).await else {
            return;
        };
        let mut status = thread.subscribe_status();
        drop(thread);
        let mut delay = QUEUE_RETRY_INITIAL;
        loop {
            // Completion precedes the final status. Keep one owner through
            // readiness, admission and retry, but do not keep the thread loaded.
            let ready = tokio::select! {
                biased;
                _ = self.kick_shutdown.cancelled() => false,
                _ = cancel.cancelled() => false,
                result = status.wait_for(|state| !matches!(state, AgentStatus::Running)) => {
                    result.is_ok_and(|state| !matches!(
                        *state,
                        AgentStatus::Shutdown | AgentStatus::Errored(_) | AgentStatus::Interrupted
                    ))
                }
            };
            if !ready {
                return;
            }
            match self.start_inner(id, None, None, None, None, Some(cancel)).await {
                Ok(_) => return,
                Err(error) if error.retryable => {}
                Err(error) => {
                    tracing::warn!(target: "codex_app_server_handlers::request_processors::thread_queue", %id, error = %error.error.message, "queued follow-up was not started");
                    return;
                }
            }
            tokio::select! {
                biased;
                _ = self.kick_shutdown.cancelled() => return,
                _ = cancel.cancelled() => return,
                _ = status.wait_for(|state| matches!(state, AgentStatus::Shutdown | AgentStatus::Errored(_) | AgentStatus::Interrupted)) => return,
                _ = tokio::time::sleep(delay) => {},
            }
            delay = (delay * 2).min(QUEUE_RETRY_MAX_DELAY);
        }
    }
}
