mod editing;
mod execution;
mod model;
mod origins;
mod recovery;
mod storage;

use self::storage::QueueAdmission;

use super::Arc;
use super::ClientResponsePayload;
use super::ConnectionId;
use super::ConnectionRequestId;
use super::Duration;
use super::HashMap;
use super::JSONRPCErrorError;
use super::Mutex;
use super::OutgoingMessageSender;
use super::PathBuf;
use super::Result;
use super::ServerNotification;
use super::StateDbHandle;
use super::TaskTracker;
use super::ThreadId;
use super::ThreadManager;
use super::ThreadRequestProcessor;
use super::ThreadStateManager;
use super::ThreadStore;
use codex_thread_store::LocalThreadStore;
use super::TurnRequestProcessor;
use super::TurnSteerParams;
use super::V2UserInput;
use super::internal_error;
use super::invalid_params;
use super::invalid_request;
use super::thread_list_state::WeakGateRegistry;

fn parse_thread_id_for_request(thread_id: &str) -> Result<ThreadId, JSONRPCErrorError> {
    ThreadId::from_string(thread_id)
        .map_err(|err| invalid_request(format!("invalid thread id: {err}")))
}

use codex_app_server_protocol_types::QueuedSubmission;
use codex_app_server_protocol_types::ThreadQueueChangedNotification;
use codex_app_server_protocol_types::ThreadQueueListParams;
use codex_app_server_protocol_types::ThreadQueueListResponse;
use codex_app_server_protocol_types::ThreadQueueReplaceReceipt;
use indexmap::IndexMap;
use indexmap::IndexSet;
use serde::Deserialize;
use serde::Serialize;
use serde_json::value::RawValue;
use sha2::Digest as _;
use sha2::Sha256;
use std::ops::Deref;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

const LEGACY_QUEUE_VERSION: u32 = 1;
const QUEUE_VERSION: u32 = 2;
const MAX_QUEUE_ENTRIES: usize = 100;
const MAX_QUEUE_BYTES: usize = 16 * 1024 * 1024;
// Retry identities survive consumption for the latest 100 accepted submissions,
// further bounded by MAX_QUEUE_BYTES. Pending submissions are never evicted.
const MAX_ACCEPTED_SUBMISSIONS: usize = 100;
// A rolled-back entry needs only its retry identities, never its prompt.
const MAX_ROLLED_BACK_SUBMISSIONS: usize = 100;
const MAX_REPLACEMENT_RECEIPTS: usize = 100;
const MAX_CONCURRENT_QUEUE_CODECS: usize = 4;

// A queue mutation only replaces or moves a prompt (including its sealed
// execution input). Share those immutable values across revisions and reuse
// only JSON produced by our own serializer, never fragments from an old writer.
#[derive(Clone)]
struct QueueContent<T>(Arc<QueueContentInner<T>>);

struct QueueContentInner<T> {
    value: T,
    encoded: OnceLock<Box<RawValue>>,
}

impl<T> QueueContent<T> {
    fn new(value: T) -> Self {
        Self(Arc::new(QueueContentInner {
            value,
            encoded: OnceLock::new(),
        }))
    }
}

impl<T> Deref for QueueContent<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0.value
    }
}

impl<T: Serialize> Serialize for QueueContent<T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let QueueContentInner { value, encoded } = self.0.as_ref();
        if let Some(raw) = encoded.get() {
            return raw.serialize(serializer);
        }
        let raw = serde_json::value::to_raw_value(value).map_err(serde::ser::Error::custom)?;
        encoded.get_or_init(|| raw).serialize(serializer)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for QueueContent<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(deserializer).map(Self::new)
    }
}

/// Separate from the wire DTO: this payload is versioned and includes admission
/// recovery state. A pending start keeps the prompt until core accepts it.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Queue {
    version: u32,
    revision: u64,
    submissions: Vec<QueueContent<QueuedSubmission>>,
    paused: bool,
    pending_start: Option<PendingStart>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_steer: Option<PendingSteer>,
    #[serde(default)]
    accepted: Vec<AcceptedSubmission>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rolled_back: Vec<RolledBackSubmission>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    replacement_receipts: Vec<ReplacementReceipt>,
    /// Immutable execution inputs; submissions retain original UI/idempotency input.
    #[serde(default)]
    execution_inputs: HashMap<String, QueueContent<Vec<V2UserInput>>>,
    /// Internal observations, not a change to the public queue/turn clock.
    /// Old persisted entries deliberately have unknown acceptance times.
    #[serde(default)]
    task_observations: HashMap<String, QueueTaskObservation>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueueTaskObservation {
    version: u32,
    accepted_at_unix_ms: u64,
    #[serde(default)]
    execution_started_at_unix_ms: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingStart {
    submission_id: String,
    turn_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingSteer {
    submission_id: String,
    client_user_message_id: String,
    turn_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcceptedSubmissionIdentity {
    queued_submission_id: String,
    client_user_message_id: Option<String>,
    input_sha256: Option<String>,
    // PathBuf equality ignores some spelling differences. Preserve the old
    // equality and reply spelling without retaining any prompt or image bytes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    original_paths: Vec<(usize, PathBuf)>,
    turn_id: String,
    #[serde(default)]
    steered: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PersistedAcceptedSubmission {
    Compact(AcceptedSubmissionIdentity),
    #[serde(rename_all = "camelCase")]
    Legacy {
        submission: QueuedSubmission,
        turn_id: String,
        #[serde(default)]
        steered: bool,
    },
}

#[derive(Clone, Serialize)]
#[serde(transparent)]
struct AcceptedSubmission(AcceptedSubmissionIdentity);

impl AcceptedSubmission {
    fn from_submission(
        submission: &QueuedSubmission,
        turn_id: String,
        steered: bool,
    ) -> Result<Self, serde_json::Error> {
        let input_sha256 = submission
            .client_user_message_id
            .as_ref()
            .map(|_| queue_input_sha256(&submission.input))
            .transpose()?;
        let original_paths = if input_sha256.is_some() {
            submission.input.iter().enumerate().filter_map(|(index, input)| match input {
                V2UserInput::LocalImage { path, .. }
                | V2UserInput::LocalPath { path, .. }
                | V2UserInput::Skill { path, .. } => Some((index, path.clone())),
                _ => None,
            }).collect()
        } else {
            Vec::new()
        };
        Ok(Self(AcceptedSubmissionIdentity {
            queued_submission_id: submission.id.clone(),
            client_user_message_id: submission.client_user_message_id.clone(),
            input_sha256,
            original_paths,
            turn_id,
            steered,
        }))
    }
}

impl<'de> Deserialize<'de> for AcceptedSubmission {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match PersistedAcceptedSubmission::deserialize(deserializer)? {
            PersistedAcceptedSubmission::Compact(identity) => Ok(Self(identity)),
            PersistedAcceptedSubmission::Legacy {
                submission,
                turn_id,
                steered,
            } => Self::from_submission(&submission, turn_id, steered)
                .map_err(serde::de::Error::custom),
        }
    }
}

fn queue_input_sha256(input: &[V2UserInput]) -> Result<String, serde_json::Error> {
    struct DigestWriter(Sha256);

    impl std::io::Write for DigestWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.update(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut writer = DigestWriter(Sha256::new());
    serde_json::to_writer(&mut writer, input)?;
    Ok(hex::encode(writer.0.finalize()))
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RolledBackSubmission {
    queued_submission_id: String,
    client_user_message_id: Option<String>,
    turn_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplacementOperation {
    id: String,
    expected_revision: u64,
    input_sha256: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplacementReceipt {
    operation: ReplacementOperation,
    disposition: ReplacementDisposition,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplacementDisposition {
    queued_submission_id: String,
    // Since version 1 this value has measured only superseded queue input.
    pending_submissions_superseded: u8,
}

impl ReplacementDisposition {
    fn response(&self) -> ThreadQueueReplaceReceipt {
        ThreadQueueReplaceReceipt {
            queued_submission_id: self.queued_submission_id.clone(),
            pending_submissions_superseded: Some(self.pending_submissions_superseded),
            obsolete_model_requests_prevented: 0,
        }
    }
}

fn replacement_operation_revision(operation_id: &str) -> Result<u64, JSONRPCErrorError> {
    (|| {
        let (revision, nonce) = operation_id.split_once(':')?;
        let parsed_revision = revision.parse::<u64>().ok()?;
        let parsed_nonce = uuid::Uuid::parse_str(nonce).ok()?;
        (parsed_revision.to_string() == revision && parsed_nonce.to_string() == nonce)
            .then_some(parsed_revision)
    })()
    .ok_or_else(|| {
        invalid_params("operationId must be <expectedRevision>:<canonical lowercase UUID>")
    })
}

impl RolledBackSubmission {
    fn retry_error(&self) -> JSONRPCErrorError {
        let mut error = invalid_request(
            "the queued submission's turn was rolled back and will not start; to send it again, add a new queue submission with a new clientUserMessageId",
        );
        error.data = Some(serde_json::json!({
            "reason": "submissionRolledBack",
            "queuedSubmissionId": &self.queued_submission_id,
            "turnId": &self.turn_id,
        }));
        error
    }
}

#[derive(Clone)]
pub(crate) struct QueueOrigin {
    pub(crate) request_id: ConnectionRequestId,
    pub(crate) client_name: Option<String>,
    pub(crate) client_version: Option<String>,
    pub(crate) supports_openai_form_elicitation: bool,
}

#[derive(Default)]
struct QueueOrigins {
    kick_waiters: HashMap<ThreadId, QueueKick>,
    recovery_requests: HashMap<ThreadId, bool>,
    pause_fences: HashMap<ThreadId, PauseFence>,
    refused_starts: HashMap<ThreadId, RefusedQueueStart>,
    submissions: HashMap<ThreadId, HashMap<String, QueueOrigin>>,
    // Only keys live here; the capabilities themselves are owned by submissions.
    // Dense buckets make disconnect visit only live keys for that connection.
    by_connection: HashMap<ConnectionId, IndexMap<ThreadId, IndexSet<String>>>,
    // A failed storage retirement must still fence late capability admission.
    // The next successful queue-lock owner completes this in-memory retirement.
    retiring: HashMap<ThreadId, QueueRetirement>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QueueRetirement {
    Reversible,
    Deleted,
}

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

struct QueueAttemptError {
    error: JSONRPCErrorError,
    retryable: bool,
}

impl From<JSONRPCErrorError> for QueueAttemptError {
    fn from(error: JSONRPCErrorError) -> Self {
        Self { error, retryable: false }
    }
}

impl From<QueueAttemptError> for JSONRPCErrorError {
    fn from(attempt: QueueAttemptError) -> Self {
        attempt.error
    }
}

impl QueueAttemptError {
    fn busy() -> Self {
        Self {
            error: invalid_request("thread queue is busy; retry the request"),
            retryable: true,
        }
    }

    fn io(error: std::io::Error) -> Self {
        Self {
            retryable: Self::transient_io(&error),
            error: queue_error(error),
        }
    }

    fn transient_io(error: &std::io::Error) -> bool {
        matches!(error.kind(), std::io::ErrorKind::Interrupted | std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
    }

    fn database(error: anyhow::Error) -> Self {
        Self {
            retryable: error.chain().any(|source| {
                source.downcast_ref::<std::io::Error>().is_some_and(Self::transient_io)
                    || codex_state::sqlite_error_detail_is_lock(&source.to_string())
            }),
            error: queue_error(error),
        }
    }

    fn history(error: codex_thread_store::ThreadStoreError) -> Self {
        Self {
            retryable: matches!(&error, codex_thread_store::ThreadStoreError::RolloutNotMaterialized { .. }),
            error: queue_error(error),
        }
    }

    fn after_core_admission(mut self) -> Self {
        self.retryable = false;
        self
    }
}

struct QueueKick {
    cancel: Arc<CancellationToken>,
    requested: bool,
}

#[derive(Clone)]
struct PauseFence {
    generation: Arc<()>,
    failed: bool,
}

#[derive(Clone)]
struct RefusedQueueStart {
    submission_id: String,
    turn_id: String,
    paused_before_claim: bool,
    execution_started_before_claim: Option<u64>,
}

// Retain at most one bounded read-only page projection. Cache epoch changes
// prevent a reader from repopulating the slot after an owned retirement/write.
#[derive(Default)]
struct QueueListMemo {
    epoch: Arc<()>,
    entry: Option<(ThreadId, [u8; 32], Arc<Queue>)>,
}

// One budgeted committed write, shared by local admissions and paging. A matching
// revision is insufficient: an older process can write changed bytes at the
// same revision (notably for no-op replacement receipts).
struct QueueWriteSnapshot {
    id: ThreadId,
    payload: String,
    queue: Arc<Queue>,
}

#[derive(Default)]
struct QueueWriteMemo {
    epoch: Arc<()>,
    entry: Option<Arc<QueueWriteSnapshot>>,
}

struct QueuePauseSnapshot {
    fingerprint: [u8; 32],
    queue: Queue,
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

    // SQLite is the committed source of truth both after a successful write
    // and if the writer exits before it can publish. The first observation
    // deliberately publishes the current revision; a concurrent edit between
    // subscribing and reading the baseline is never silently skipped.
    pub(crate) fn start_shared_revision_observer(&self) {
        let Some(db) = self.state_db.clone() else {
            return;
        };
        let processor = self.clone();
        self.background_tasks.spawn(async move {
            let mut timer = tokio::time::interval(Duration::from_secs(1));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut gates = HashMap::new();
            loop {
                tokio::select! {
                    biased;
                    _ = processor.kick_shutdown.cancelled() => return,
                    _ = timer.tick() => {}
                }
                let subscribed = processor.thread_state_manager.subscribed_thread_ids().await;
                gates.retain(|id, _| subscribed.contains(id));
                for id in subscribed {
                    gates.entry(id).or_insert_with(|| processor.publication(id));
                }
                if gates.is_empty() {
                    continue;
                }
                let ids: Vec<_> = gates.keys().copied().collect();
                let poll = async {
                    let revisions = match db.read_thread_queue_revisions(&ids).await {
                        Ok(revisions) => revisions,
                        Err(error) => {
                            tracing::debug!(%error, "failed to observe shared thread queue revisions");
                            return;
                        }
                    };
                    for (id, revision) in revisions {
                        if let Some(gate) = gates.get(&id) {
                            // Local mutations may commit before their response is queued.
                            // Do not publish ahead of the local admission owner.
                            let Ok(_admission) = gate.admission.try_acquire() else {
                                continue;
                            };
                            processor.changed(id, revision, Arc::clone(gate)).await;
                        }
                    }
                };
                tokio::select! {
                    biased;
                    _ = processor.kick_shutdown.cancelled() => return,
                    _ = poll => {}
                }
            }
        });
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
        {
            let mut origins = self.origins.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let intent = origins.retiring.entry(id).or_insert(retirement);
            if retirement == QueueRetirement::Deleted {
                *intent = retirement;
            }
            origins.pause_fences.remove(&id);
            origins.clear_thread(id);
        }
        if let Err(error) = self.lock(id).await {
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

    async fn changed(&self, id: ThreadId, revision: u64, publication: Arc<QueueGate>) {
        publish_queue_change(
            &self.thread_state_manager,
            &self.outgoing,
            id,
            revision,
            publication,
        )
        .await;
    }

    pub(crate) async fn steer(
        &self,
        request_id: &ConnectionRequestId,
        params: TurnSteerParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let (Some(db), Ok(id), Some(client_id)) = (
            self.state_db.as_ref(),
            parse_thread_id_for_request(&params.thread_id),
            params.client_user_message_id.as_deref(),
        ) else {
            return self.turn_processor.turn_steer(request_id, params).await;
        };
        // The Desktop references the queued submission by its stable client
        // message ID. Its active-turn projection can carry different context
        // bytes from the next-turn projection, so text is not the identity.
        let Some(payload) = db.read_thread_queue(id).await.map_err(queue_error)? else {
            return self.turn_processor.turn_steer(request_id, params).await;
        };
        let snapshot = self.decode_queue(id, payload, None).await?;
        let Some(item) = snapshot
            .submissions
            .iter()
            .find(|item| item.client_user_message_id.as_deref() == Some(client_id))
        else {
            // A response retry after transfer is owned by core's steer receipt.
            // A queued start, however, already owns the input on that turn.
            if snapshot.accepted.iter().any(|receipt| {
                !receipt.0.steered
                    && receipt.0.client_user_message_id.as_deref() == Some(client_id)
                    && receipt.0.turn_id == params.expected_turn_id
            }) {
                return Err(invalid_request("the queued submission already started on this turn"));
            }
            return self.turn_processor.turn_steer(request_id, params).await;
        };
        let item = item.clone();
        drop(snapshot);
        let admission = self.lock_for_queue(id).await?;
        let processor = self.clone();
        let request_id = request_id.clone();
        self.background_tasks
            .spawn(async move {
                processor.steer_owned(&request_id, params, id, item, admission).await
            })
            .await
            .map_err(queue_error)?
    }

    async fn steer_owned(
        &self,
        request_id: &ConnectionRequestId,
        params: TurnSteerParams,
        id: ThreadId,
        item: QueueContent<QueuedSubmission>,
        (_guard, _publication): QueueAdmission,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let mut queue = self.load(id).await?;
        self.recover(id, &mut queue).await?;
        if queue.accepted.iter().any(|receipt| {
            receipt.0.queued_submission_id == item.id
                && receipt.0.steered
                && receipt.0.turn_id == params.expected_turn_id
        }) {
            return self.turn_processor.turn_steer(request_id, params).await;
        }
        if !queue.submissions.iter().any(|current| **current == *item)
            || queue.pending_start.as_ref().is_some_and(|pending| pending.submission_id == item.id)
        {
            return Err(invalid_request("the queued submission changed or already started; reload the queue"));
        }
        let client_id = item.client_user_message_id.clone().ok_or_else(|| {
            internal_error("queued steer is missing its client message ID")
        })?;
        let previous = self
            .db()?
            .input_receipt(id, "steer", &params.expected_turn_id, &client_id)
            .await
            .map_err(queue_error)?;
        if let Some(previous) = previous {
            // Let core check the fingerprint before permitting an existing
            // receipt to consume this queue entry.
            let result = self.turn_processor.turn_steer(request_id, params).await?;
            queue.pending_steer = Some(PendingSteer {
                submission_id: item.id.clone(),
                client_user_message_id: client_id,
                turn_id: previous.turn_id,
            });
            self.settle_steer(id, &mut queue, true).await?;
            return Ok(result);
        }
        queue.pending_steer = Some(PendingSteer {
            submission_id: item.id.clone(),
            client_user_message_id: client_id,
            turn_id: params.expected_turn_id.clone(),
        });
        self.save(id, &mut queue).await?;
        let result = self.turn_processor.turn_steer(request_id, params).await;
        // Even if transport delivery fails, the independent queue owner must
        // resolve the claim using the core receipt, not submit the prompt again.
        self.recover_steer(id, &mut queue).await?;
        result
    }

    pub(crate) async fn list(
        &self,
        params: ThreadQueueListParams,
    ) -> Result<ThreadQueueListResponse, JSONRPCErrorError> {
        let id = parse_thread_id_for_request(&params.thread_id)?;
        // A committed snapshot without a pending transfer is read-only. It
        // need not wait behind another process's queue writer or open a lock file.
        {
            let queue = self.load_list_snapshot(id).await?;
            if queue.pending_start.is_none() && queue.pending_steer.is_none() {
                return queue.page(&params);
            }
        }
        // Recovery can change the revision. Re-read under the write lock
        // instead of using the pending state observed outside it.
        let admission = self.lock_for_queue(id).await?;
        let processor = self.clone();
        // Recovery can commit too. Keep durable state, capability bookkeeping
        // and change publication together when the requesting connection closes.
        self.background_tasks
            .spawn(async move { processor.list_owned(params, id, admission).await })
            .await
            .map_err(queue_error)?
    }

    async fn list_owned(
        &self,
        params: ThreadQueueListParams,
        id: ThreadId,
        _admission: QueueAdmission,
    ) -> Result<ThreadQueueListResponse, JSONRPCErrorError> {
        let mut queue = self.load(id).await?;
        self.recover(id, &mut queue).await?;
        queue.page(&params)
    }
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "Serialize queue-change publication so revisions are delivered in increasing order"
)]
async fn publish_queue_change(
    thread_state_manager: &ThreadStateManager,
    outgoing: &OutgoingMessageSender,
    id: ThreadId,
    revision: u64,
    publication: Arc<QueueGate>,
) {
    let mut published_revision = publication.revision.lock().await;
    if revision <= *published_revision {
        return;
    }
    let connections = thread_state_manager.subscribed_connection_ids(id).await;
    // Recovery publication outlives its RPC and may run after the last
    // subscriber disconnects. An empty target list means broadcast to outgoing.
    if !connections.is_empty() {
        outgoing
            .send_server_notification_to_connections(
                &connections,
                ServerNotification::ThreadQueueChanged(ThreadQueueChangedNotification {
                    thread_id: id.to_string(),
                    revision: Some(revision),
                }),
            )
            .await;
    }
    *published_revision = revision;
}

fn require_queue_revision(
    queue: &Queue,
    expected_revision: Option<u64>,
) -> Result<(), JSONRPCErrorError> {
    if expected_revision.is_some_and(|expected| queue.revision != expected) {
        let mut error = invalid_request("the queue changed; reload before mutating");
        error.data = Some(serde_json::json!({ "reason": "queueRevisionMismatch" }));
        return Err(error);
    }
    Ok(())
}

fn validate_queue_submission_id(id: &str) -> Result<(), JSONRPCErrorError> {
    if id.is_empty() {
        return Err(invalid_params("queued submission id must not be empty"));
    }
    Ok(())
}

fn validate_queue_text_spans(input: &[V2UserInput]) -> Result<(), JSONRPCErrorError> {
    for (index, item) in input.iter().enumerate() {
        if let V2UserInput::Text { text, text_elements } = item
            && let Some(span) = text_elements.iter().position(|element| {
                let range = &element.byte_range;
                text.get(range.start..range.end).is_none()
            })
        {
            return Err(invalid_params(format!(
                "queued input[{index}].text_elements[{span}] must be an ordered UTF-8 byte range within text"
            )));
        }
    }
    Ok(())
}

// Keep legacy persisted input for retry identity, but never emit or render a
// broken marker. Dropping it preserves the literal text and other markers.
fn retain_valid_text_spans(input: &mut [V2UserInput]) {
    for item in input {
        if let V2UserInput::Text { text, text_elements } = item {
            text_elements.retain(|element| {
                let range = &element.byte_range;
                text.get(range.start..range.end).is_some()
            });
        }
    }
}

fn queue_response_submission(mut submission: QueuedSubmission) -> QueuedSubmission {
    retain_valid_text_spans(&mut submission.input);
    submission
}

fn validate_queue_submission_content(input: &[V2UserInput]) -> Result<(), JSONRPCErrorError> {
    if input
        .iter()
        .all(|item| matches!(item, V2UserInput::Text { text, .. } if text.is_empty()))
    {
        return Err(invalid_params("queued input must contain content"));
    }
    Ok(())
}

fn queue_error(error: impl std::fmt::Display) -> JSONRPCErrorError {
    internal_error(format!("thread queue: {error}"))
}
