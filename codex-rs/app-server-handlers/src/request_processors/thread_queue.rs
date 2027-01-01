//! Durable queue state is shared across connections. `storage` owns committed bytes,
//! `recovery` settles pending transfers, and `publication` orders revision notifications.

mod attempt_error;
mod content_files;
mod editing;
mod execution;
mod model;
mod origins;
mod publication;
mod recovery;
mod steer;
mod storage;
mod submission;

use self::storage::QueueAdmission;

use super::Arc;
use super::JSONRPCErrorError;
use super::Mutex;
use super::OutgoingMessageSender;
use super::PathBuf;
use super::Result;
use super::StateDbHandle;
use super::TaskTracker;
use super::ThreadId;
use super::ThreadManager;
use super::ThreadRequestProcessor;
use super::ThreadStateManager;
use codex_thread_store::LocalThreadStore;
use super::TurnRequestProcessor;
use super::V2UserInput;
use super::thread_access::parse_thread_id_for_request;
use super::thread_list_state::WeakGateRegistry;

use codex_app_server_protocol_types::ThreadQueueListParams;
use codex_app_server_protocol_types::ThreadQueueListResponse;
use std::sync::Mutex as StdMutex;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
pub(crate) use origins::QueueOrigin;
use attempt_error::QueueAttemptError;
use attempt_error::queue_error;
use attempt_error::queue_unavailable;
use model::AcceptedSubmission;
use model::MAX_ACCEPTED_SUBMISSIONS;
use model::MAX_QUEUE_BYTES;
use model::MAX_QUEUE_ENTRIES;
use model::PendingStart;
use model::PendingSteer;
use model::Queue;
use model::QueueContent;
use model::ReplacementOperation;
use model::decode_row;
use model::queue_input_sha256;
use model::replacement_operation_revision;
use model::require_queue_revision;
use origins::PauseFence;
use origins::QueueKickTarget;
use origins::QueueOrigins;
use origins::QueueRetirement;
use origins::RefusedQueueStart;
use storage::QueueListMemo;
use storage::QueuePatience;
use storage::QueuePauseSnapshot;
use storage::QueueWriteMemo;
use submission::validate_queue_submission_content;
use submission::validate_queue_submission_id;
use submission::validate_queue_text_spans;

const QUEUE_LOG_TARGET: &str = module_path!();
const MAX_CONCURRENT_QUEUE_CODECS: usize = 4;

struct QueueGate {
    admission: Arc<Semaphore>,
    revision: Mutex<u64>,
}

impl Default for QueueGate {
    fn default() -> Self {
        Self {
            admission: Arc::new(Semaphore::new(1)),
            revision: Mutex::default(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct ThreadQueueRequestProcessor {
    state_db: Option<StateDbHandle>,
    codex_home: PathBuf,
    thread_manager: Arc<ThreadManager>,
    thread_store: Arc<LocalThreadStore>,
    thread_state_manager: ThreadStateManager,
    outgoing: Arc<OutgoingMessageSender>,
    turn_processor: TurnRequestProcessor,
    background_tasks: TaskTracker,
    kick_shutdown: CancellationToken,
    // Connection capabilities are never persisted or reused across restarts.
    origins: Arc<StdMutex<QueueOrigins>>,
    queue_gates: Arc<StdMutex<WeakGateRegistry<ThreadId, QueueGate>>>,
    codecs: Arc<Semaphore>,
    list_memo: Arc<StdMutex<QueueListMemo>>,
    write_memo: Arc<StdMutex<QueueWriteMemo>>,
}

impl ThreadQueueRequestProcessor {
    pub(crate) fn new(
        state_db: Option<StateDbHandle>,
        thread_processor: &ThreadRequestProcessor,
        turn_processor: TurnRequestProcessor,
    ) -> Self {
        Self {
            state_db,
            codex_home: thread_processor.config.codex_home.to_path_buf(),
            thread_manager: thread_processor.thread_manager.clone(),
            thread_store: thread_processor.thread_store.clone(),
            thread_state_manager: thread_processor.thread_state_manager.clone(),
            outgoing: thread_processor.outgoing.clone(),
            turn_processor,
            background_tasks: thread_processor.background_tasks.clone(),
            kick_shutdown: CancellationToken::new(),
            origins: Arc::default(),
            queue_gates: Arc::default(),
            codecs: Arc::new(Semaphore::new(MAX_CONCURRENT_QUEUE_CODECS)),
            list_memo: Arc::default(),
            write_memo: Arc::default(),
        }
    }

    /// Fence capabilities immediately, then join any admitted publisher once.
    /// Storage failure leaves a fail-closed marker for the next lock owner,
    /// rather than retaining global lifecycle admission in an infinite retry.
    pub(super) async fn retire_thread(&self, id: ThreadId) {
        self.retire_thread_inner(id, QueueRetirement::Reversible).await;
    }

    pub(super) async fn retire_deleted_thread(&self, id: ThreadId) {
        self.retire_thread_inner(id, QueueRetirement::Deleted).await;
    }

    async fn retire_thread_inner(&self, id: ThreadId, retirement: QueueRetirement) {
        self.clear_list_memo(id);
        let evicted = {
            let mut memo = self.write_memo.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            memo.epoch = Arc::new(());
            if memo.entry.as_ref().is_some_and(|entry| entry.id == id) {
                memo.entry.take()
            } else {
                None
            }
        };
        drop(evicted);
        if self.state_db.is_none() {
            return;
        }
        if retirement == QueueRetirement::Deleted {
            let directory = self.content_directory(id);
            self.background_tasks.spawn_blocking(move || std::fs::remove_dir_all(directory));
        }
        {
            let mut origins = self.origins.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let intent = origins.retiring.entry(id).or_insert(retirement);
            if retirement == QueueRetirement::Deleted {
                *intent = retirement;
            }
            origins.pause_fences.remove(&id);
            origins.clear_thread(id);
        }
        if let Err(error) = self.lock(id, QueuePatience::Runtime).await {
            tracing::warn!(%id, error = %error.error.message, "queue retirement incomplete; capabilities fenced until the next queue admission");
            if retirement == QueueRetirement::Deleted {
                let gate = self.publication(id);
                let origins = Arc::clone(&self.origins);
                self.background_tasks.spawn(async move {
                    // Only this process can recreate an in-memory refusal proof.
                    // The committed deletion is already durable. Join the local
                    // writer even if the OS lock/path cannot currently be opened.
                    let Ok(_local) = gate.admission.acquire().await else { return };
                    let mut origins = origins.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if origins.retiring.get(&id) == Some(&QueueRetirement::Deleted) {
                        origins.finish_retirement(id);
                    }
                });
            }
        }
    }

    fn publication(&self, id: ThreadId) -> Arc<QueueGate> {
        self.queue_gates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(id, QueueGate::default)
    }

    pub(crate) async fn list(
        &self,
        params: ThreadQueueListParams,
    ) -> Result<ThreadQueueListResponse, JSONRPCErrorError> {
        let id = parse_thread_id_for_request(&params.thread_id)?;
        // A committed snapshot without a pending transfer is read-only. It
        // need not wait behind another process's queue writer or open a lock file.
        // A change can remove a file of the row just read; the lock excludes that.
        if let Ok(queue) = self.load_list_snapshot(id).await {
            if queue.pending_start.is_none() && queue.pending_steer.is_none() {
                return Ok(queue.listing(self.manual_only_submission_ids(id, &queue).await));
            }
        }
        // Recovery can change the revision. Re-read under the write lock
        // instead of using the pending state observed outside it.
        let admission = self.lock_for_queue(id, QueuePatience::Request).await?;
        let processor = self.clone();
        // Recovery can commit too. Keep durable state, capability bookkeeping
        // and change publication together when the requesting connection closes.
        self.background_tasks
            .spawn(async move { processor.list_owned(id, admission).await })
            .await
            .map_err(queue_error)?
    }

    async fn list_owned(
        &self,
        id: ThreadId,
        _admission: QueueAdmission,
    ) -> Result<ThreadQueueListResponse, JSONRPCErrorError> {
        let mut queue = self.load(id).await?;
        self.recover(id, &mut queue).await?;
        Ok(queue.listing(self.manual_only_submission_ids(id, &queue).await))
    }
}
