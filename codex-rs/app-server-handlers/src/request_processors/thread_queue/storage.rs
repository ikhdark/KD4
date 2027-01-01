//! Owns queue admission locks, payload validation and committed snapshots.

use super::MAX_QUEUE_BYTES;
use super::PendingStart;
use super::PendingSteer;
use super::Queue;
use super::QueueAttemptError;
use super::QueueGate;
use super::ThreadQueueRequestProcessor;
use super::decode_row;
use super::queue_error;
use super::queue_unavailable;
use crate::request_processors::Arc;
use crate::request_processors::Duration;
use crate::request_processors::HashSet;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::StateDbHandle;
use crate::request_processors::ThreadId;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_params;
use sha2::Digest as _;
use sha2::Sha256;
use std::fs::File;
use std::fs::TryLockError;
use tokio::sync::OwnedSemaphorePermit;
use codex_state::THREAD_NOT_FOUND;
use codex_thread_store::THREAD_INDEX_BUILDING;

const QUEUE_LOCK_TIMEOUT: Duration = Duration::from_secs(10);

/// How long an operation waits for this process's own queue work. The lock file
/// of another process is always limited to `QUEUE_LOCK_TIMEOUT`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum QueuePatience {
    /// A client request, which ends with its connection, or a cancellable wake.
    Request,
    /// Work that a listener or a retiring thread awaits. The start that holds the
    /// queue can need that listener, so this wait must end.
    Runtime,
}

pub(super) struct QueueLock {
    // Release the cross-process guard before admitting another local poller.
    _file: File,
    _local: OwnedSemaphorePermit,
}

pub(super) type QueueAdmission = (QueueLock, Arc<QueueGate>);

pub(super) enum QueueWrite {
    State,
    Input,
    Replacement { changed: bool, operation_id: String },
}

impl Queue {
    // A start retains the original input until history takes custody. A
    // different submission may be steered while that start is still pending.
    fn ensure_claim_capacity(&self, bytes: usize) -> Result<(), JSONRPCErrorError> {
        let uuid = uuid::Uuid::nil().to_string();
        let max_digits = u64::MAX.to_string().len();
        // A failed handoff can retain its execution timestamp after recovery.
        let timestamps = self.submissions.iter()
            .filter_map(|item| self.task_observations.get(&item.id))
            .filter(|observation| observation.execution_started_at_unix_ms.is_none())
            .count();
        // Each interrupted handoff may leave a manual-only ID even after
        // another prompt resumes. Reserve every remaining ID at admission.
        let manual_ids = self.submissions.len().saturating_sub(self.manual_only.len());
        let manual_growth = manual_ids * (uuid.len() + 3)
            + if manual_ids > 0 && self.manual_only.is_empty() {
                br#","manualOnly":[]"#.len() - 1
            } else {
                0
            };
        let growth = max_digits - self.revision.to_string().len() + usize::from(self.paused)
            + timestamps * (max_digits - b"null".len()) + manual_growth;
        let start = if self.pending_start.is_some() {
            0
        } else {
            let claim = PendingStart { submission_id: uuid.clone(), turn_id: uuid.clone() };
            serde_json::to_vec(&claim).map_err(queue_error)?.len() - b"null".len()
        };
        let mut steer = 0;
        for item in &self.submissions {
            // Include a pending start too: recovery may release its claim.
            let mut claim = PendingSteer::new(item, &uuid, Some(u64::MAX), Some("0".repeat(64)));
            if item.client_user_message_id.is_some() {
                claim.fingerprint = Some("0".repeat(64));
            }
            let size = br#","pendingSteer":"#.len() + serde_json::to_vec(&claim).map_err(queue_error)?.len();
            steer = steer.max(size);
        }
        let claims = if self.submissions.len() > 1 { start + steer } else { start.max(steer) };
        let budget = MAX_QUEUE_BYTES.saturating_sub(growth + claims);
        if bytes > budget {
            // Claims advance the revision, so even current no-op receipts can
            // then be evicted. Do not discard any of them at admission.
            let mut future = self.clone();
            future.replacement_receipts.clear();
            future.encode_with_budget(budget, None)?;
        }
        Ok(())
    }
}

impl ThreadQueueRequestProcessor {
    /// The store behind every queue operation, or why this process has none.
    pub(super) fn db(&self) -> Result<&StateDbHandle, JSONRPCErrorError> {
        let db = self.state_db
            .as_ref()
            .ok_or_else(|| internal_error("thread queue requires the state database"))?;
        match db.queue_db_unavailable() {
            Some(unavailable) => Err(queue_unavailable(unavailable)),
            None => Ok(db),
        }
    }

    /// Wait for index coverage before taking the per-thread file lock.
    async fn wait_for_queue_thread_index(&self, id: ThreadId) -> Result<(), QueueAttemptError> {
        let db = self.db()?;
        if self.thread_manager.get_thread(id).await.is_ok()
            || db.get_thread(id).await.map_err(QueueAttemptError::database)?.is_some()
        {
            return Ok(());
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(Self::thread_index_still_building());
            }
            let (certified, row) = tokio::time::timeout_at(deadline, Self::read_thread_index(db, id))
                .await
                .map_err(|_| Self::thread_index_still_building())??;
            if tokio::time::Instant::now() >= deadline {
                return Err(Self::thread_index_still_building());
            }
            if row.is_some() || certified || self.thread_manager.get_thread(id).await.is_ok() {
                return Ok(());
            }
            let next_poll = deadline.min(tokio::time::Instant::now() + Duration::from_millis(250));
            tokio::time::sleep_until(next_poll).await;
        }
    }

    fn thread_index_still_building() -> QueueAttemptError {
        QueueAttemptError {
            error: internal_error(THREAD_INDEX_BUILDING),
            retryable: true,
        }
    }

    async fn read_thread_index(
        db: &StateDbHandle,
        id: ThreadId,
    ) -> Result<(bool, Option<codex_state::ThreadMetadata>), QueueAttemptError> {
        // Read coverage before the row: a row indexed just before
        // certification is then visible, so certified absence is real.
        let certified = db
            .get_backfill_state()
            .await
            .map_err(|error| {
                tracing::warn!(target: "codex_app_server_handlers::request_processors::thread_queue", %error, "failed to read thread index coverage");
                QueueAttemptError {
                    retryable: QueueAttemptError::database(error).retryable,
                    ..Self::thread_index_still_building()
                }
            })?
            .coverage_certified();
        let row = db.get_thread(id).await.map_err(QueueAttemptError::database)?;
        Ok((certified, row))
    }

    pub(super) async fn queue_codec<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, JSONRPCErrorError> {
        let permit = Arc::clone(&self.codecs).acquire_owned().await.map_err(queue_error)?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
        .map_err(queue_error)
    }

    pub(super) async fn load_ready(&self, id: ThreadId) -> Result<Queue, JSONRPCErrorError> {
        self.wait_for_queue_thread_index(id).await?;
        if let Ok(queue) = self.load(id).await {
            return Ok(queue);
        }
        // A change can replace the row and remove its files between both reads.
        // The lock excludes that, so an error under it is the queue's own.
        let _admission = self.lock(id, QueuePatience::Request).await?;
        Ok(self.load(id).await?)
    }

    async fn load_queue_payload(&self, id: ThreadId) -> Result<Option<String>, QueueAttemptError> {
        let db = self.db()?;
        let mut metadata = db.get_thread(id).await.map_err(QueueAttemptError::database)?;
        let mut loaded = None;
        if metadata.is_none() {
            loaded = self.thread_manager.get_thread(id).await.ok();
            if loaded.is_none() {
                // Visibility can change while acquiring admission. Recheck
                // without carrying another readiness wait under the lock.
                let (certified, row) = Self::read_thread_index(db, id).await?;
                metadata = row;
                if metadata.is_none() && !certified {
                    return Err(Self::thread_index_still_building());
                }
            }
        }
        if let Some(metadata) = metadata.as_ref() {
            Self::ensure_indexed_thread_active(metadata)?;
        } else if loaded.is_none() {
            return Err(invalid_params(THREAD_NOT_FOUND).into());
        }
        db.read_thread_queue(id).await.map_err(QueueAttemptError::database)
    }

    pub(super) async fn load(&self, id: ThreadId) -> Result<Queue, QueueAttemptError> {
        self.load_with_pause_snapshot(id, None).await
    }

    pub(super) async fn load_with_pause_snapshot(
        &self,
        id: ThreadId,
        snapshot: Option<QueuePauseSnapshot>,
    ) -> Result<Queue, QueueAttemptError> {
        let Some(payload) = self.load_queue_payload(id).await? else {
            return Ok(Queue::default());
        };
        Ok(self.decode_queue(id, payload, snapshot).await?)
    }

    fn last_committed_queue(&self, id: ThreadId) -> Option<Arc<QueueWriteSnapshot>> {
        self
            .write_memo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry
            .as_ref()
            .filter(|entry| entry.id == id)
            .cloned()
    }

    pub(super) async fn decode_queue(
        &self,
        id: ThreadId,
        payload: String,
        snapshot: Option<QueuePauseSnapshot>,
    ) -> Result<Queue, JSONRPCErrorError> {
        let committed = self.last_committed_queue(id);
        let directory = self.content_directory(id);
        self.queue_codec(move || {
            // The database row remains authoritative even on a cache hit.
            // Compare outside the memo lock and before considering preflight.
            if let Some(committed) = committed
                && committed.payload == payload
            {
                return Ok(committed.queue.as_ref().clone());
            }
            if let Some(snapshot) = snapshot {
                let fingerprint: [u8; 32] = Sha256::digest(payload.as_bytes()).into();
                if fingerprint == snapshot.fingerprint {
                    return Ok(snapshot.queue);
                }
            }
            decode_row(&payload, &directory)
        })
        .await?
    }

    // A page may reuse only the projection of the exact row this read obtained.
    // Never trust a revision number alone across replacement or external writers.
    pub(super) async fn load_list_snapshot(&self, id: ThreadId) -> Result<Arc<Queue>, JSONRPCErrorError> {
        self.wait_for_queue_thread_index(id).await?;
        let memo = Arc::clone(&self.list_memo);
        let epoch = Arc::clone(&memo.lock().unwrap_or_else(std::sync::PoisonError::into_inner).epoch);
        let Some(payload) = self.load_queue_payload(id).await? else {
            return Ok(Arc::new(Queue::default()));
        };
        let committed = self.last_committed_queue(id);
        let directory = self.content_directory(id);
        self.queue_codec(move || {
            // A fresh visibility-checked read remains authoritative. On an
            // exact match reuse the already decoded queue without retaining
            // a second copy in the page memo. Do not bypass transfer recovery.
            if let Some(committed) = committed
                && committed.queue.pending_start.is_none()
                && committed.queue.pending_steer.is_none()
                && committed.payload == payload
            {
                return Ok(Arc::clone(&committed.queue));
            }
            let digest: [u8; 32] = Sha256::digest(payload.as_bytes()).into();
            if let Some((_, _, queue)) = memo.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry.as_ref().filter(|(thread, hash, _)| *thread == id && *hash == digest)
            {
                return Ok(Arc::clone(queue));
            }
            let mut queue = decode_row(&payload, &directory)?;
            // No cache entry for an active transfer or an out-of-budget row.
            // Store only what Queue::listing uses, never the sealed execution data.
            queue.execution_inputs.clear();
            queue.task_observations.clear();
            queue.rolled_back.clear();
            queue.replacement_receipts.clear();
            let queue = Arc::new(queue);
            if payload.len() <= MAX_QUEUE_BYTES && queue.pending_start.is_none()
                && queue.pending_steer.is_none()
            {
                let evicted = {
                    let mut memo = memo.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    Arc::ptr_eq(&memo.epoch, &epoch).then(|| {
                        memo.entry.replace((id, digest, Arc::clone(&queue)))
                    })
                };
                drop(evicted);
            }
            Ok(queue)
        }).await?
    }

    pub(super) fn clear_list_memo(&self, id: ThreadId) {
        let evicted = {
            let mut memo = self.list_memo.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            memo.epoch = Arc::new(());
            if memo.entry.as_ref().is_some_and(|(thread, _, _)| *thread == id) {
                memo.entry.take()
            } else {
                None
            }
        };
        drop(evicted);
    }

    fn ensure_indexed_thread_active(
        metadata: &codex_state::ThreadMetadata,
    ) -> Result<(), QueueAttemptError> {
        if metadata.archived_at.is_some() {
            return Err(invalid_params("thread is archived").into());
        }
        Ok(())
    }

    pub(super) async fn save(&self, id: ThreadId, queue: &mut Queue) -> Result<(), QueueAttemptError> {
        self.save_payload(id, queue, QueueWrite::State).await
    }

    pub(super) async fn save_payload(
        &self,
        id: ThreadId,
        queue: &mut Queue,
        write: QueueWrite,
    ) -> Result<(), QueueAttemptError> {
        let (advance_revision, check_claims, protected_operation) = match write {
            QueueWrite::State => (true, false, None),
            QueueWrite::Input => (true, true, None),
            QueueWrite::Replacement { changed, operation_id } => (changed, changed, Some(operation_id)),
        };
        let epoch = Arc::clone(
            &self.write_memo
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .epoch,
        );
        if !queue.execution_inputs.is_empty()
            || !queue.task_observations.is_empty()
            || !queue.manual_only.is_empty()
        {
            let pending_ids: HashSet<&str> =
                queue.submissions.iter().map(|item| item.id.as_str()).collect();
            queue.manual_only.retain(|id| pending_ids.contains(id.as_str()));
            queue
                .execution_inputs
                .retain(|id, _| pending_ids.contains(id.as_str()));
            if !queue.task_observations.is_empty() {
                let accepted_ids: HashSet<&str> = queue
                    .accepted
                    .iter()
                    .map(|item| item.0.queued_submission_id.as_str())
                    .collect();
                queue.task_observations.retain(|id, _| {
                    pending_ids.contains(id.as_str()) || accepted_ids.contains(id.as_str())
                });
            }
        }
        // A pause protects the prompts queued when a turn was interrupted; it
        // must not outlive them and silently disable later automatic follow-ups.
        if queue.submissions.is_empty() && queue.pending_start.is_none() {
            queue.paused = false;
        }
        if advance_revision {
            queue.revision = queue
                .revision
                .checked_add(1)
                .ok_or_else(|| internal_error("queue revision overflow"))?;
        }
        // Move only the codec off-worker, not the durable write or its lock.
        // A codec cancelled by its caller has no storage side effects.
        let mut owned_queue = std::mem::take(queue);
        let directory = self.content_directory(id);
        let (encoded_queue, payload) = self.queue_codec(move || {
            let payload = owned_queue.store_large_contents(&directory)
                .and_then(|()| owned_queue.encode_with_budget(MAX_QUEUE_BYTES, protected_operation.as_deref()))
                .and_then(|payload| {
                    if check_claims {
                        owned_queue.ensure_claim_capacity(payload.len())?;
                    }
                    Ok(payload)
                });
            (owned_queue, payload)
        }).await?;
        *queue = encoded_queue;
        let payload = payload?;
        let db = self.db()?;
        if let Some(metadata) = db.get_thread(id).await.map_err(QueueAttemptError::database)? {
            // Archive visibility may have changed since the queue was loaded.
            Self::ensure_indexed_thread_active(&metadata)?;
        } else {
            let thread = self
                .thread_manager
                .get_thread(id)
                .await
                .map_err(queue_error)?;
            thread.ensure_rollout_materialized().await;
            thread.flush_rollout().await.map_err(QueueAttemptError::io)?;
        }
        db.write_thread_queue(id, &payload)
            .await
            .map_err(QueueAttemptError::database)?;
        self.clear_list_memo(id);
        // The committed row no longer needs the files it left behind. Failure
        // only leaves them for the next change.
        let (committed, directory) = (queue.clone(), self.content_directory(id));
        let _ = self.queue_codec(move || committed.remove_unused_contents(&directory)).await;
        let snapshot = Arc::new(QueueWriteSnapshot {
            id,
            payload,
            queue: Arc::new(queue.clone()),
        });
        let evicted = {
            let mut memo = self.write_memo.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if Arc::ptr_eq(&memo.epoch, &epoch) {
                memo.entry.replace(snapshot)
            } else {
                Some(snapshot)
            }
        };
        drop(evicted);
        Ok(())
    }

    pub(super) async fn lock_for_queue(
        &self,
        id: ThreadId,
        patience: QueuePatience,
    ) -> Result<QueueAdmission, QueueAttemptError> {
        self.wait_for_queue_thread_index(id).await?;
        self.lock(id, patience).await
    }

    /// File locks span SQLite writes *and* core admission without holding a DB
    /// transaction while core itself writes state. OS release on exit also lets
    /// another process safely reconcile an interrupted admission.
    pub(super) async fn lock(
        &self,
        id: ThreadId,
        patience: QueuePatience,
    ) -> Result<QueueAdmission, QueueAttemptError> {
        // Register publication lifetime before storage admission. A delayed
        // older operation must share the gate retained by a newer publisher.
        let busy = QueueAttemptError::busy;
        let publication = self.publication(id);
        let local = Arc::clone(&publication.admission).acquire_owned();
        let local = match patience {
            QueuePatience::Request => local.await,
            QueuePatience::Runtime => tokio::time::timeout(QUEUE_LOCK_TIMEOUT, local).await.map_err(|_| {
                QueueAttemptError::retryable("the thread queue is still starting a message")
            })?,
        }
        .map_err(|_| busy())?;
        let deadline = tokio::time::Instant::now() + QUEUE_LOCK_TIMEOUT;
        let directory = self.codex_home.join("thread-queue-locks");
        let file = tokio::time::timeout_at(deadline, tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(&directory)?;
            File::options()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(directory.join(format!("{id}.lock")))
        }))
        .await
        .map_err(|_| busy())?
        .map_err(queue_error)?
        .map_err(QueueAttemptError::io)?;
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(busy());
            }
            match file.try_lock() {
                Ok(()) => {
                    let mut origins = self
                        .origins
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    // A ready lock can be observed after a delayed wake or
                    // origins-lock acquisition. Do not admit it or change state.
                    if tokio::time::Instant::now() >= deadline {
                        return Err(busy());
                    }
                    origins.finish_retirement(id);
                    return Ok((QueueLock { _file: file, _local: local }, publication));
                }
                Err(TryLockError::WouldBlock) => {
                    let wake = (tokio::time::Instant::now() + Duration::from_millis(10)).min(deadline);
                    tokio::time::sleep_until(wake).await;
                }
                Err(TryLockError::Error(error)) => return Err(QueueAttemptError::io(error)),
            }
        }
    }
}

// Retain at most one bounded read-only page projection. Cache epoch changes
// prevent a reader from repopulating the slot after an owned retirement/write.
#[derive(Default)]
pub(super) struct QueueListMemo {
    epoch: Arc<()>,
    entry: Option<(ThreadId, [u8; 32], Arc<Queue>)>,
}

// One budgeted committed write, shared by local admissions and paging. A matching
// revision is insufficient: a no-op replacement adds its receipt at the same
// revision, and another process can write it.
pub(super) struct QueueWriteSnapshot {
    pub(super) id: ThreadId,
    payload: String,
    queue: Arc<Queue>,
}

#[derive(Default)]
pub(super) struct QueueWriteMemo {
    pub(super) epoch: Arc<()>,
    pub(super) entry: Option<Arc<QueueWriteSnapshot>>,
}

pub(super) struct QueuePauseSnapshot {
    pub(super) fingerprint: [u8; 32],
    pub(super) queue: Queue,
}
