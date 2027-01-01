//! Reconcile interrupted queue transfers using durable evidence, never a blind retry.

use super::AcceptedSubmission;
use super::MAX_ACCEPTED_SUBMISSIONS;
use super::Queue;
use super::QueueAttemptError;
use super::QueueKickTarget;
use super::QueuePauseSnapshot;
use super::ThreadQueueRequestProcessor;
use super::queue_error;
use super::storage::QueueAdmission;
use codex_app_server_protocol_projection::ThreadHistoryBuilder;
use crate::request_processors::AgentStatus;
use crate::request_processors::EventMsg;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::RolloutItem;
use crate::request_processors::ThreadId;
use crate::request_processors::internal_error;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingInputOutcome {
    NotRecorded,
    Recorded,
    RolledBack,
}

impl ThreadQueueRequestProcessor {
    // The queue lock is still held. The previous holder either settled its
    // owned steer or exited; only a durable core steer receipt transfers custody.
    pub(super) async fn recover_steer(
        &self,
        id: ThreadId,
        queue: &mut Queue,
        rejection: Option<&JSONRPCErrorError>,
    ) -> Result<bool, QueueAttemptError> {
        let Some(pending) = &queue.pending_steer else {
            return Ok(false);
        };
        let owner = self
            .db()?
            .input_receipt(id, "steer", &pending.receipt_scope, &pending.client_user_message_id)
            .await
            .map_err(QueueAttemptError::database)?
            .filter(|receipt| pending.fingerprint.as_ref().is_none_or(|hash| hash == &receipt.fingerprint))
            .map(|receipt| receipt.turn_id);
        let accepted = owner.is_some();
        // A live validation refusal proves non-admission. After a crash or
        // catalog replacement, a missing receipt alone proves nothing.
        if !accepted && !rejection.is_some_and(|error| matches!(
            error.code,
            codex_app_server_protocol_types::INVALID_PARAMS_ERROR_CODE
                | codex_app_server_protocol_types::INVALID_REQUEST_ERROR_CODE
        )) {
            queue.pause_unconfirmed(pending.submission_id.clone());
        }
        self.settle_steer(id, queue, owner).await?;
        Ok(accepted)
    }

    pub(super) async fn settle_steer(
        &self,
        id: ThreadId,
        queue: &mut Queue,
        owner: Option<String>,
    ) -> Result<(), QueueAttemptError> {
        let Some(pending) = queue.pending_steer.take() else {
            return Ok(());
        };
        let accepted = owner.is_some();
        if let Some(turn_id) = owner
            && let Some(index) = queue
                .submissions
                .iter()
                .position(|item| item.id == pending.submission_id)
        {
            let mut receipt =
                AcceptedSubmission::from_submission(&queue.submissions.remove(index), turn_id, true)
                    .map_err(queue_error)?;
            receipt.0.steered_revision = pending.expected_revision;
            receipt.0.steer_metadata_sha256 = pending.metadata_sha256;
            queue.accepted.push(receipt);
            if queue.accepted.len() > MAX_ACCEPTED_SUBMISSIONS {
                queue.accepted.remove(0);
            }
        }
        self.save(id, queue).await?;
        if accepted {
            self.remove_origin(id, &pending.submission_id);
        }
        let processor = self.clone();
        let revision = queue.revision;
        let publication = self.publication(id);
        self.background_tasks.spawn(async move {
            processor.changed(id, revision, publication).await;
        });
        Ok(())
    }

    pub(super) async fn recover(&self, id: ThreadId, queue: &mut Queue) -> Result<(), QueueAttemptError> {
        self.recover_steer(id, queue, None).await?;
        let refused = self.origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .refused_starts.get(&id).cloned();
        if let Some(refused) = refused {
            if queue.pending_start.as_ref().is_some_and(|pending| {
                pending.turn_id == refused.turn_id && pending.submission_id == refused.submission_id
            }) {
                queue.pending_start = None;
                queue.paused = refused.paused_before_claim;
                if let Some(observation) = queue.task_observations.get_mut(&refused.submission_id) {
                    observation.execution_started_at_unix_ms = refused.execution_started_before_claim;
                }
                self.save(id, queue).await?;
                self.publish_recovery(id, queue.revision);
            }
            self.origins
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .refused_starts.remove(&id);
        }
        let Some(pending) = &queue.pending_start else {
            return Ok(());
        };
        let thread = self.thread_manager.get_thread(id).await.ok();
        let live_receipt = match &thread {
            Some(thread) => thread.durable_input_recorded(&pending.turn_id).await.map_err(QueueAttemptError::history)?,
            None => None,
        };
        let outcome = if let Some(recorded) = live_receipt {
            if recorded {
                PendingInputOutcome::Recorded
            } else {
                PendingInputOutcome::NotRecorded
            }
        } else {
            let history = match &thread {
                Some(thread) => thread.load_durable_input_history().await,
                None => self.thread_store
                    .load_history_without_live_writer(codex_thread_store::LoadThreadHistoryParams {
                        thread_id: id,
                        include_archived: false,
                    }).await,
            }.map_err(QueueAttemptError::history)?;
            // An incomplete history cannot prove either absence or ownership:
            // an omitted input or rollback can change either conclusion.
            // Keep the pending claim and let a later recovery re-read the store.
            let turn_id = pending.turn_id.clone();
            self.queue_codec(move || {
                codex_rollout::ensure_rollout_source_integrity(&history.items)?;
                Ok::<_, std::io::Error>(pending_input_outcome(&history.items, &turn_id))
            })
            .await?
            .map_err(queue_error)?
        };
        // Accepted input belongs to history even while the turn is running.
        // Without that evidence, worker installation is not enough to release
        // custody: it may still be starting or recording the prompt.
        if outcome == PendingInputOutcome::NotRecorded {
            let live = self.thread_state_manager.thread_state(id).await;
            if live.lock().await.in_progress_turn_id() == Some(pending.turn_id.as_str()) {
                return Ok(());
            }
            if let Some(thread) = &thread
                && matches!(thread.agent_status().await, AgentStatus::Running)
            {
                return Ok(());
            }
        }
        let origin_present = self.origin(id, &pending.submission_id).is_some();
        let pending = queue.pending_start.take().ok_or_else(|| {
            internal_error("pending thread queue start disappeared during recovery")
        })?;
        if outcome != PendingInputOutcome::NotRecorded
            && let Some(index) = queue
                .submissions
                .iter()
                .position(|item| item.id == pending.submission_id)
        {
            let submission = queue.submissions.remove(index);
            if outcome == PendingInputOutcome::RolledBack {
                queue.retire_rolled_back_submission(&submission, pending.turn_id);
            } else {
                queue.accepted.push(
                    AcceptedSubmission::from_submission(&submission, pending.turn_id, false)
                        .map_err(queue_error)?,
                );
                if queue.accepted.len() > MAX_ACCEPTED_SUBMISSIONS {
                    queue.accepted.remove(0);
                }
            }
        }
        // Never silently replay a rolled-back or unaccepted start, or resume
        // after process death.
        match outcome {
            PendingInputOutcome::NotRecorded => queue.pause_unconfirmed(pending.submission_id.clone()),
            PendingInputOutcome::RolledBack => queue.paused = true,
            PendingInputOutcome::Recorded => queue.paused |= !origin_present,
        }
        self.save(id, queue).await?;
        if outcome != PendingInputOutcome::NotRecorded {
            self.remove_origin(id, &pending.submission_id);
        }
        self.publish_recovery(id, queue.revision);
        Ok(())
    }

    pub(super) fn publish_recovery(&self, id: ThreadId, revision: u64) {
        let processor = self.clone();
        let publication = self.publication(id);
        // Publication is owned independently of the request and never extends
        // the file-lock critical section with a transport wait. A later
        // revision can overtake it; changed() coalesces that stale invalidation.
        self.background_tasks.spawn(async move {
            processor.changed(id, revision, publication).await;
        });
    }

    pub(super) async fn recover_owned(&self, id: ThreadId) -> Result<(), QueueAttemptError> {
        let _admission = self.lock_for_queue(id, super::QueuePatience::Runtime).await?;
        let mut queue = self.load(id).await?;
        self.recover(id, &mut queue).await
    }

    pub(super) async fn mutate_locked<R>(
        &self,
        id: ThreadId,
        admission: QueueAdmission,
        snapshot: Option<QueuePauseSnapshot>,
        wake_next: bool,
        mutation: impl FnOnce(&mut Queue) -> Result<(R, bool), JSONRPCErrorError>,
    ) -> Result<(R, Option<u64>), JSONRPCErrorError> {
        let (guard, publication) = admission;
        let mut queue = self.load_with_pause_snapshot(id, snapshot).await?;
        self.recover(id, &mut queue).await?;
        let previous = queue.submissions.first().cloned();
        let (result, changed) = mutation(&mut queue)?;
        if changed {
            self.save(id, &mut queue).await?;
            // Register before releasing admission so delayed publication cannot
            // reorder wakes. The worker takes fresh admission before any claim.
            if wake_next && !queue.paused && queue.pending_start.is_none()
                && let (Some(previous), Some(head)) = (previous, queue.submissions.first())
                && previous.id != head.id
            {
                self.kick_target(id, QueueKickTarget::Exposed(head.id.clone()));
            }
        }
        drop(guard);
        if changed {
            self.changed(id, queue.revision, publication).await;
        }
        Ok((result, changed.then_some(queue.revision)))
    }
}

fn pending_input_outcome(items: &[RolloutItem], turn_id: &str) -> PendingInputOutcome {
    use codex_protocol::items::TurnItem;

    if !items.iter().any(|item| {
        matches!(item, RolloutItem::EventMsg(EventMsg::ThreadRolledBack(_)))
    }) {
        return if pending_input_recorded(items, turn_id) {
            PendingInputOutcome::Recorded
        } else {
            PendingInputOutcome::NotRecorded
        };
    }

    // Use the history reducer's exact suffix removal, including raw user
    // boundaries, instead of counting lifecycle events. Removal alone is
    // not evidence the pending input was recorded.
    let mut history = ThreadHistoryBuilder::new();
    let mut outcome = PendingInputOutcome::NotRecorded;
    let mut removed_owner = false;
    for item in items {
        match item {
            RolloutItem::EventMsg(EventMsg::ThreadRolledBack(_)) => {
                let changes = history.handle_rollout_item_with_changes(item);
                if changes.removed_turn_ids.iter().any(|id| id == turn_id) {
                    removed_owner = true;
                    if outcome == PendingInputOutcome::Recorded {
                        outcome = PendingInputOutcome::RolledBack;
                    }
                }
            }
            RolloutItem::EventMsg(EventMsg::ItemCompleted(event))
                if event.turn_id == turn_id && matches!(&event.item, TurnItem::UserMessage(_)) =>
            {
                // An exact scoped completion is proof without a lifecycle
                // marker, except when the owner is known to have been removed.
                // A late scoped event cannot recreate that owner.
                if !removed_owner || history.contains_turn(turn_id) {
                    outcome = PendingInputOutcome::Recorded;
                }
                history.handle_rollout_item(item);
            }
            _ => history.handle_rollout_item(item),
        }
    }
    outcome
}

// A TurnStarted record alone says nothing about recoverable input ownership.
fn pending_input_recorded(items: &[RolloutItem], turn_id: &str) -> bool {
    items.iter().any(|item| {
        matches!(
            item,
            RolloutItem::EventMsg(EventMsg::ItemCompleted(event))
                if event.turn_id == turn_id
                    && matches!(&event.item, codex_protocol::items::TurnItem::UserMessage(_))
        )
    })
}
