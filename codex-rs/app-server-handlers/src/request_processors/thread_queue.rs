use super::AgentStatus;
use super::Arc;
use super::ClientResponsePayload;
use super::ConnectionId;
use super::ConnectionRequestId;
use super::Duration;
use super::EventMsg;
use super::HashMap;
use super::HashSet;
use super::JSONRPCErrorError;
use super::Mutex;
use super::OutgoingMessageSender;
use super::PathBuf;
use super::RequestId;
use super::Result;
use super::RolloutItem;
use super::ServerNotification;
use super::StateDbHandle;
use super::TaskTracker;
use super::ThreadId;
use super::ThreadManager;
use super::ThreadRequestProcessor;
use super::ThreadStateManager;
use super::ThreadStore;
use super::TurnRequestProcessor;
use super::TurnStartParams;
use super::TurnSteerParams;
use super::V2UserInput;
use super::internal_error;
use super::invalid_params;
use super::invalid_request;
use super::thread_list_state::WeakGateRegistry;
use super::turn_processor::QueuedTurnStartError;

fn parse_thread_id_for_request(thread_id: &str) -> Result<ThreadId, JSONRPCErrorError> {
    ThreadId::from_string(thread_id)
        .map_err(|err| invalid_request(format!("invalid thread id: {err}")))
}

use codex_app_server_protocol_projection::ThreadHistoryBuilder;
use codex_app_server_protocol_types::QueuedSubmission;
use codex_app_server_protocol_types::ThreadQueueAddParams;
use codex_app_server_protocol_types::ThreadQueueAddResponse;
use codex_app_server_protocol_types::ThreadQueueChangedNotification;
use codex_app_server_protocol_types::ThreadQueueDeleteParams;
use codex_app_server_protocol_types::ThreadQueueDeleteResponse;
use codex_app_server_protocol_types::ThreadQueueListParams;
use codex_app_server_protocol_types::ThreadQueueListResponse;
use codex_app_server_protocol_types::ThreadQueueReorderParams;
use codex_app_server_protocol_types::ThreadQueueReorderResponse;
use codex_app_server_protocol_types::ThreadQueueReplaceParams;
use codex_app_server_protocol_types::ThreadQueueReplaceReceipt;
use codex_app_server_protocol_types::ThreadQueueReplaceResponse;
use codex_app_server_protocol_types::ThreadQueueReplaceStatusParams;
use codex_app_server_protocol_types::ThreadQueueReplaceStatusResponse;
use codex_app_server_protocol_types::ThreadQueueStartParams;
use codex_app_server_protocol_types::ThreadQueueStartResponse;
use codex_app_server_protocol_types::ThreadQueueUpdateParams;
use codex_app_server_protocol_types::ThreadQueueUpdateResponse;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnItemsView;
use codex_app_server_protocol_types::TurnStatus;
use indexmap::IndexMap;
use indexmap::IndexSet;
use serde::Deserialize;
use serde::Serialize;
use serde_json::value::RawValue;
use sha2::Digest as _;
use sha2::Sha256;
use std::borrow::Cow;
use std::fs::File;
use std::fs::TryLockError;
use std::ops::Deref;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use tokio::sync::OwnedMutexGuard;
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
const QUEUE_LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const QUEUE_RETRY_INITIAL: Duration = Duration::from_millis(125);
const QUEUE_RETRY_MAX_DELAY: Duration = Duration::from_secs(2);
const QUEUE_RECOVERY_ATTEMPTS: usize = 5;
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
    #[serde(alias = "obsoleteModelRequestsPrevented")]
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingInputOutcome {
    NotRecorded,
    Recorded,
    RolledBack,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            version: QUEUE_VERSION,
            revision: 0,
            submissions: Vec::new(),
            paused: false,
            pending_start: None,
            pending_steer: None,
            accepted: Vec::new(),
            rolled_back: Vec::new(),
            replacement_receipts: Vec::new(),
            execution_inputs: HashMap::new(),
            task_observations: HashMap::new(),
        }
    }
}

impl Queue {
    fn encode_with_budget(
        &mut self,
        max_bytes: usize,
        protected_operation: Option<&str>,
    ) -> Result<String, JSONRPCErrorError> {
        let payload = serde_json::to_string(&*self).map_err(queue_error)?;
        let mut bytes = payload.len();
        // Once a receipt is evicted, its embedded revision must fence a replay.
        // Preserve the operation being committed and all receipts at the current
        // revision (possible for no-ops). Evict earlier receipts before legacy
        // rollback/acceptance evidence.
        let mut evicted_replacements = 0;
        for receipt in &self.replacement_receipts {
            if bytes <= max_bytes
                || receipt.operation.expected_revision == self.revision
                || protected_operation == Some(receipt.operation.id.as_str())
            {
                break;
            }
            bytes -= serde_json::to_vec(receipt).map_err(queue_error)?.len()
                + if self.replacement_receipts.len() - evicted_replacements > 1 {
                    1
                } else {
                    br#","replacementReceipts":[]"#.len()
                };
            evicted_replacements += 1;
        }
        self.replacement_receipts.drain(..evicted_replacements);
        // Prefer retaining existing accepted receipts when trimming compact
        // rollback identities. Dropping the last identity also omits the field.
        let mut evicted_rolled_back = 0;
        for rolled_back in &self.rolled_back {
            if bytes <= max_bytes {
                break;
            }
            bytes -= serde_json::to_vec(rolled_back).map_err(queue_error)?.len()
                + if self.rolled_back.len() - evicted_rolled_back > 1 {
                    1
                } else {
                    br#","rolledBack":[]"#.len()
                };
            evicted_rolled_back += 1;
        }
        self.rolled_back.drain(..evicted_rolled_back);
        let mut evicted = 0;
        for accepted in &self.accepted {
            if bytes <= max_bytes {
                break;
            }
            // Compact JSON contributions are exact, including escaped keys and
            // the comma removed from each non-singleton array/object.
            bytes -= serde_json::to_vec(accepted).map_err(queue_error)?.len()
                + usize::from(self.accepted.len() - evicted > 1);
            let observation_count = self.task_observations.len();
            if let Some(observation) = self.task_observations.remove(&accepted.0.queued_submission_id) {
                bytes -= serde_json::to_vec(&accepted.0.queued_submission_id)
                    .map_err(queue_error)?
                    .len()
                    + 1
                    + serde_json::to_vec(&observation).map_err(queue_error)?.len()
                    + usize::from(observation_count > 1);
            }
            evicted += 1;
        }
        self.accepted.drain(..evicted);
        if bytes > max_bytes {
            return Err(invalid_params("thread queue exceeds its storage limit"));
        }
        if evicted == 0 && evicted_rolled_back == 0 && evicted_replacements == 0 {
            Ok(payload)
        } else {
            // Reuse the exact encoding of unchanged pending inputs and sealed
            // images. Eviction only changes these four bookkeeping fields.
            let encoded = self.compact_evicted_receipts(
                &payload,
                bytes,
                evicted,
                evicted_rolled_back,
                evicted_replacements,
            )?;
            match encoded {
                Some(encoded) => Ok(encoded),
                // Remain compatible if the serializer's layout changes.
                None => serde_json::to_string(self).map_err(queue_error),
            }
        }
    }

    fn compact_evicted_receipts(
        &self,
        payload: &str,
        bytes: usize,
        evicted: usize,
        evicted_rolled_back: usize,
        evicted_replacements: usize,
    ) -> Result<Option<String>, JSONRPCErrorError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct EncodedReceipts<'a> {
            #[serde(borrow)]
            accepted: &'a serde_json::value::RawValue,
            #[serde(borrow)]
            task_observations: &'a serde_json::value::RawValue,
            #[serde(borrow)]
            rolled_back: Option<&'a serde_json::value::RawValue>,
            #[serde(borrow)]
            replacement_receipts: Option<&'a serde_json::value::RawValue>,
        }

        let Ok(fields) = serde_json::from_str::<EncodedReceipts<'_>>(payload) else {
            return Ok(None);
        };
        let mut edits = Vec::with_capacity(4);
        let mut edit = |field: &str, raw: &serde_json::value::RawValue, replacement: Option<String>| {
            let raw = raw.get();
            let Some(mut start) = (raw.as_ptr() as usize).checked_sub(payload.as_ptr() as usize)
            else {
                return false;
            };
            let Some(end) = start.checked_add(raw.len()) else { return false };
            if payload.get(start..end) != Some(raw) {
                return false;
            }
            if replacement.is_none() {
                let prefix = format!(",\"{field}\":");
                let Some(prefix_start) = start.checked_sub(prefix.len()) else { return false };
                if payload.get(prefix_start..start) != Some(prefix.as_str()) {
                    return false;
                }
                start = prefix_start;
            }
            edits.push((start, end, replacement));
            true
        };
        if evicted != 0
            && !(edit(
                "accepted",
                fields.accepted,
                Some(serde_json::to_string(&self.accepted).map_err(queue_error)?),
            ) && edit(
                "taskObservations",
                fields.task_observations,
                Some(serde_json::to_string(&self.task_observations).map_err(queue_error)?),
            ))
        {
            return Ok(None);
        }
        if evicted_rolled_back != 0 {
            let Some(raw) = fields.rolled_back else { return Ok(None) };
            let replacement = if self.rolled_back.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&self.rolled_back).map_err(queue_error)?)
            };
            if !edit("rolledBack", raw, replacement) {
                return Ok(None);
            }
        }
        if evicted_replacements != 0 {
            let Some(raw) = fields.replacement_receipts else { return Ok(None) };
            let replacement = if self.replacement_receipts.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&self.replacement_receipts).map_err(queue_error)?)
            };
            if !edit("replacementReceipts", raw, replacement) {
                return Ok(None);
            }
        }
        edits.sort_unstable_by_key(|(start, _, _)| *start);
        let mut encoded = String::with_capacity(bytes);
        let mut cursor = 0;
        for (start, end, replacement) in edits {
            let Some(prefix) = payload.get(cursor..start) else { return Ok(None) };
            encoded.push_str(prefix);
            if let Some(replacement) = replacement {
                encoded.push_str(&replacement);
            }
            cursor = end;
        }
        encoded.push_str(&payload[cursor..]);
        Ok((encoded.len() == bytes).then_some(encoded))
    }

    fn finish_sealed_add(
        &mut self,
        item: QueuedSubmission,
        added: bool,
        sealed: Result<Vec<V2UserInput>, JSONRPCErrorError>,
    ) -> Result<(QueuedSubmission, bool), JSONRPCErrorError> {
        if added && item.input.iter().any(|input| matches!(input, V2UserInput::LocalImage { .. })) {
            match sealed {
                Ok(input) => {
                    self.execution_inputs
                        .insert(item.id.clone(), QueueContent::new(input));
                }
                Err(error) => {
                    self.submissions
                        .retain(|submission| submission.id != item.id);
                    self.task_observations.remove(&item.id);
                    return Err(error);
                }
            }
        }
        if added && let Some(observation) = self.task_observations.get_mut(&item.id) {
            // Seal preparation precedes durable acceptance, not task execution.
            observation.accepted_at_unix_ms = super::turn_processor::task_wall_time_ms();
        }
        Ok((item, added))
    }

    fn replacement_receipt(&self, operation_id: &str) -> Option<&ReplacementReceipt> {
        self.replacement_receipts
            .iter()
            .find(|receipt| receipt.operation.id == operation_id)
    }

    fn replay_replacement(
        &self,
        params: &ThreadQueueUpdateParams,
        operation: &ReplacementOperation,
    ) -> Result<Option<(QueuedSubmission, bool)>, JSONRPCErrorError> {
        let Some(receipt) = self.replacement_receipt(&operation.id) else {
            return Ok(None);
        };
        if receipt.disposition.queued_submission_id != params.queued_submission_id
            || receipt.operation.input_sha256 != operation.input_sha256
        {
            let mut error = invalid_params("operationId is already bound to a different replacement");
            error.data = Some(serde_json::json!({ "reason": "replacementOperationConflict" }));
            return Err(error);
        }
        // A replaceable submission has no client message ID. Reconstruct the
        // original reply without copying prompt bytes into the durable receipt.
        Ok(Some((
            queue_response_submission(QueuedSubmission {
                id: params.queued_submission_id.clone(),
                client_user_message_id: None,
                input: params.input.clone(),
            }),
            receipt.disposition.pending_submissions_superseded != 0,
        )))
    }

    fn record_replacement(
        &mut self,
        operation: ReplacementOperation,
        submission: &QueuedSubmission,
        changed: bool,
    ) -> Result<(), JSONRPCErrorError> {
        if self.replacement_receipts.len() >= MAX_REPLACEMENT_RECEIPTS {
            if !changed
                && self.replacement_receipts[0].operation.expected_revision == self.revision
            {
                return Err(invalid_request(
                    "replacement receipt limit reached for this queue revision",
                ));
            }
            self.replacement_receipts.remove(0);
        }
        self.replacement_receipts.push(ReplacementReceipt {
            operation,
            disposition: ReplacementDisposition {
                queued_submission_id: submission.id.clone(),
                pending_submissions_superseded: u8::from(changed),
            },
        });
        Ok(())
    }

    fn rolled_back_submission(&self, submission_id: &str) -> Option<&RolledBackSubmission> {
        self.rolled_back
            .iter()
            .find(|outcome| outcome.queued_submission_id == submission_id)
    }

    fn retire_rolled_back_submission(&mut self, submission: &QueuedSubmission, turn_id: String) {
        self.rolled_back.push(RolledBackSubmission {
            queued_submission_id: submission.id.clone(),
            client_user_message_id: submission.client_user_message_id.clone(),
            turn_id,
        });
        if self.rolled_back.len() > MAX_ROLLED_BACK_SUBMISSIONS {
            self.rolled_back.remove(0);
        }
    }

    fn existing_submission(
        &self,
        params: &ThreadQueueAddParams,
    ) -> Result<Option<QueuedSubmission>, JSONRPCErrorError> {
        if let Some(client_id) = &params.client_user_message_id
            && let Some(outcome) = self
                .rolled_back
                .iter()
                .find(|outcome| outcome.client_user_message_id.as_ref() == Some(client_id))
        {
            return Err(outcome.retry_error());
        }
        if let Some(client_id) = &params.client_user_message_id {
            let conflict = || invalid_params("clientUserMessageId already has different queued input");
            if let Some(existing) = self
                .submissions
                .iter()
                .find(|item| item.client_user_message_id.as_ref() == Some(client_id))
            {
                if existing.input != params.input {
                    return Err(conflict());
                }
                return Ok(Some((**existing).clone()));
            }
            if let Some(receipt) = self.accepted.iter().map(|receipt| &receipt.0).find(|receipt| {
                receipt.client_user_message_id.as_ref() == Some(client_id)
            }) {
                let mut input = Cow::Borrowed(params.input.as_slice());
                for (index, original) in &receipt.original_paths {
                    let path = match input.to_mut().get_mut(*index) {
                        Some(V2UserInput::LocalImage { path, .. }
                            | V2UserInput::LocalPath { path, .. }
                            | V2UserInput::Skill { path, .. }) => path,
                        _ => return Err(conflict()),
                    };
                    if path.as_path() != original.as_path() {
                        return Err(conflict());
                    }
                    path.clone_from(original);
                }
                let input_sha256 = queue_input_sha256(&input).map_err(queue_error)?;
                if receipt.input_sha256.as_ref() != Some(&input_sha256) {
                    return Err(conflict());
                }
                return Ok(Some(QueuedSubmission {
                    id: receipt.queued_submission_id.clone(),
                    client_user_message_id: Some(client_id.clone()),
                    input: input.into_owned(),
                }));
            }
        }
        Ok(None)
    }

    fn add(
        &mut self,
        params: ThreadQueueAddParams,
    ) -> Result<(QueuedSubmission, bool), JSONRPCErrorError> {
        if let Some(existing) = self.existing_submission(&params)? {
            return Ok((queue_response_submission(existing), false));
        }
        validate_queue_text_spans(&params.input)?;
        validate_queue_submission_content(&params.input)?;
        if self.submissions.len() >= MAX_QUEUE_ENTRIES {
            return Err(invalid_params("thread queue is full"));
        }
        let submission = QueuedSubmission {
            id: uuid::Uuid::new_v4().to_string(),
            client_user_message_id: params.client_user_message_id,
            input: params.input,
        };
        self.submissions.push(QueueContent::new(submission.clone()));
        self.task_observations.insert(
            submission.id.clone(),
            QueueTaskObservation {
                version: 1,
                accepted_at_unix_ms: super::turn_processor::task_wall_time_ms(),
                execution_started_at_unix_ms: None,
            },
        );
        Ok((submission, true))
    }

    fn reorder(&mut self, ids: &[String]) -> Result<bool, JSONRPCErrorError> {
        for id in ids {
            if !self.submissions.iter().any(|item| &item.id == id) {
                return Err(invalid_params(
                    "queuedSubmissionIds contains duplicate or unknown ids",
                ));
            }
        }
        let before = self
            .submissions
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>();
        self.submissions.sort_by_key(|item| {
            ids.iter()
                .position(|id| id == &item.id)
                .unwrap_or(ids.len())
        });
        Ok(self
            .submissions
            .iter()
            .map(|item| &item.id)
            .ne(before.iter()))
    }

    fn page(
        &self,
        params: &ThreadQueueListParams,
    ) -> Result<ThreadQueueListResponse, JSONRPCErrorError> {
        let offset = match params.cursor.as_deref() {
            None => 0,
            Some(cursor) => {
                let (revision, offset) = cursor
                    .split_once(':')
                    .ok_or_else(|| invalid_params("invalid queue cursor"))?;
                let revision = revision
                    .parse::<u64>()
                    .map_err(|_| invalid_params("invalid queue cursor"))?;
                let offset = offset
                    .parse::<usize>()
                    .map_err(|_| invalid_params("invalid queue cursor"))?;
                if revision != self.revision || offset > self.submissions.len() {
                    return Err(invalid_params("queue changed; restart pagination"));
                }
                offset
            }
        };
        let limit = params.limit.unwrap_or(100).clamp(1, 100) as usize;
        let end = offset.saturating_add(limit).min(self.submissions.len());
        Ok(ThreadQueueListResponse {
            data: self.submissions[offset..end]
                .iter()
                .map(|submission| queue_response_submission((**submission).clone()))
                .collect(),
            next_cursor: (end < self.submissions.len()).then(|| format!("{}:{end}", self.revision)),
            snapshot: Some(codex_app_server_protocol_types::ThreadQueueSnapshot {
                revision: self.revision,
                supports_expected_revision: Some(true),
                paused: self.paused,
                pending_start: self.pending_start.as_ref().map(|pending| {
                    codex_app_server_protocol_types::ThreadQueuePendingStart {
                        queued_submission_id: pending.submission_id.clone(),
                        turn_id: pending.turn_id.clone(),
                        client_user_message_id: self
                            .submissions
                            .iter()
                            .find(|item| item.id == pending.submission_id)
                            .and_then(|item| item.client_user_message_id.clone()),
                    }
                }),
                accepted_submissions: self
                    .accepted
                    .iter()
                    .map(
                        |accepted| codex_app_server_protocol_types::ThreadQueueAcceptedSubmission {
                            queued_submission_id: accepted.0.queued_submission_id.clone(),
                            turn_id: accepted.0.turn_id.clone(),
                            client_user_message_id: accepted.0.client_user_message_id.clone(),
                        },
                    )
                    .collect(),
            }),
        })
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

#[derive(Default)]
struct QueueGate {
    admission: Arc<Mutex<()>>,
    revision: Mutex<u64>,
}

struct QueueLock {
    // Release the cross-process guard before admitting another local poller.
    _file: File,
    _local: OwnedMutexGuard<()>,
}

type QueueAdmission = (QueueLock, Arc<QueueGate>);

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

impl QueueOrigins {
    fn begin_kick_wait(&mut self, id: ThreadId) -> Option<Arc<CancellationToken>> {
        if !self.submissions.contains_key(&id) || self.pause_fences.contains_key(&id) {
            return None;
        }
        if let Some(kick) = self.kick_waiters.get_mut(&id) {
            kick.requested = true;
            return None;
        }
        let cancel = Arc::new(CancellationToken::new());
        self.kick_waiters.insert(id, QueueKick { cancel: Arc::clone(&cancel), requested: false });
        Some(cancel)
    }

    fn finish_kick_attempt(&mut self, id: ThreadId, cancel: &Arc<CancellationToken>) -> bool {
        if let Some(kick) = self.kick_waiters.get_mut(&id)
            && Arc::ptr_eq(&kick.cancel, cancel)
        {
            if std::mem::take(&mut kick.requested) {
                return true;
            }
            self.kick_waiters.remove(&id);
        }
        false
    }

    fn cancel_kick_wait(&mut self, id: ThreadId) {
        if let Some(kick) = self.kick_waiters.remove(&id) {
            kick.cancel.cancel();
        }
    }

    fn insert(&mut self, id: ThreadId, submission_id: String, origin: QueueOrigin) -> bool {
        if self.retiring.contains_key(&id) {
            return false;
        }
        let connection_id = origin.request_id.connection_id;
        let previous = self
            .submissions
            .entry(id)
            .or_default()
            .insert(submission_id.clone(), origin);
        if let Some(previous) = previous {
            let previous_connection_id = previous.request_id.connection_id;
            if previous_connection_id == connection_id {
                // The capability was refreshed, but its membership did not move.
                return true;
            }
            self.unindex(previous_connection_id, id, &submission_id);
        }
        self.by_connection
            .entry(connection_id)
            .or_default()
            .entry(id)
            .or_default()
            .insert(submission_id);
        true
    }

    fn unindex(&mut self, connection_id: ConnectionId, id: ThreadId, submission_id: &str) {
        let Some(threads) = self.by_connection.get_mut(&connection_id) else {
            return;
        };
        if let Some(submission_ids) = threads.get_mut(&id) {
            submission_ids.swap_remove(submission_id);
            if submission_ids.is_empty() {
                threads.swap_remove(&id);
            }
        }
        if threads.is_empty() {
            self.by_connection.remove(&connection_id);
        }
    }

    fn remove(&mut self, id: ThreadId, submission_id: &str) {
        let Some(submissions) = self.submissions.get_mut(&id) else {
            return;
        };
        let Some(origin) = submissions.remove(submission_id) else {
            return;
        };
        if submissions.is_empty() {
            self.submissions.remove(&id);
            self.cancel_kick_wait(id);
        }
        self.unindex(origin.request_id.connection_id, id, submission_id);
    }

    fn clear_thread(&mut self, id: ThreadId) {
        self.cancel_kick_wait(id);
        if let Some(submissions) = self.submissions.remove(&id) {
            for (submission_id, origin) in submissions {
                self.unindex(origin.request_id.connection_id, id, &submission_id);
            }
        }
    }

    fn finish_retirement(&mut self, id: ThreadId) {
        if let Some(retirement) = self.retiring.remove(&id) {
            self.clear_thread(id);
            if retirement == QueueRetirement::Deleted {
                self.refused_starts.remove(&id);
            }
        }
    }

    fn retire_thread_connection(&mut self, id: ThreadId, connection_id: ConnectionId) {
        let Some(threads) = self.by_connection.get_mut(&connection_id) else {
            return;
        };
        let Some(submission_ids) = threads.swap_remove(&id) else {
            return;
        };
        if threads.is_empty() {
            self.by_connection.remove(&connection_id);
        }
        self.remove_indexed_submissions(id, submission_ids);
    }

    fn retire_connection(&mut self, connection_id: ConnectionId) {
        if let Some(threads) = self.by_connection.remove(&connection_id) {
            for (id, submission_ids) in threads {
                self.remove_indexed_submissions(id, submission_ids);
            }
        }
    }

    // The corresponding reverse bucket has already been detached.
    fn remove_indexed_submissions(&mut self, id: ThreadId, submission_ids: IndexSet<String>) {
        if let Some(submissions) = self.submissions.get_mut(&id) {
            for submission_id in submission_ids {
                submissions.remove(&submission_id);
            }
            if submissions.is_empty() {
                self.submissions.remove(&id);
                self.cancel_kick_wait(id);
            }
        }
    }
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
    thread_store: Arc<dyn ThreadStore>,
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
                            let Ok(_admission) = gate.admission.try_lock() else {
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

    fn db(&self) -> Result<&StateDbHandle, JSONRPCErrorError> {
        self.state_db
            .as_ref()
            .ok_or_else(|| internal_error("thread queue requires the state database"))
    }

    fn origin(&self, id: ThreadId, submission_id: &str) -> Option<QueueOrigin> {
        self.origins.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .submissions.get(&id)?.get(submission_id).cloned()
    }

    async fn insert_origin(&self, id: ThreadId, submission_id: String, origin: QueueOrigin) -> bool {
        self.thread_state_manager
            .with_live_connection(origin.request_id.connection_id, || {
                self.origins
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(id, submission_id, origin)
            })
            .await
            == Some(true)
    }

    fn remove_origin(&self, id: ThreadId, submission_id: &str) {
        self.origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id, submission_id);
    }

    fn has_origins(&self, id: ThreadId) -> bool {
        self.origins.lock().unwrap_or_else(std::sync::PoisonError::into_inner).submissions.contains_key(&id)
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
                    let _local = gate.admission.lock().await;
                    let mut origins = origins.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if origins.retiring.get(&id) == Some(&QueueRetirement::Deleted) {
                        origins.finish_retirement(id);
                    }
                });
            }
        }
    }

    pub(super) async fn retire_thread_connection(&self, id: ThreadId, connection_id: ConnectionId) {
        let _guard = self.lock(id).await.ok();
        self.origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retire_thread_connection(id, connection_id);
    }

    pub(super) async fn retire_connection(&self, connection_id: ConnectionId) {
        self.origins
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retire_connection(connection_id);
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
            error: internal_error("thread index is still being built; retry shortly"),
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
                tracing::warn!(%error, "failed to read thread index coverage");
                QueueAttemptError {
                    retryable: QueueAttemptError::database(error).retryable,
                    ..Self::thread_index_still_building()
                }
            })?
            .coverage_certified();
        let row = db.get_thread(id).await.map_err(QueueAttemptError::database)?;
        Ok((certified, row))
    }

    async fn queue_codec<T: Send + 'static>(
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

    async fn load_ready(&self, id: ThreadId) -> Result<Queue, JSONRPCErrorError> {
        self.wait_for_queue_thread_index(id).await?;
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
        if let Some(metadata) = metadata.as_mut() {
            self.ensure_indexed_thread_active(metadata).await?;
        }
        if metadata.is_none() {
            let thread = loaded.ok_or_else(|| invalid_params("thread not found"))?;
            if thread.rollout_path().is_none() {
                return Err(invalid_params("ephemeral threads do not support queues").into());
            }
        }
        db.read_thread_queue(id).await.map_err(QueueAttemptError::database)
    }

    async fn load(&self, id: ThreadId) -> Result<Queue, QueueAttemptError> {
        self.load_with_pause_snapshot(id, None).await
    }

    async fn load_with_pause_snapshot(
        &self,
        id: ThreadId,
        snapshot: Option<QueuePauseSnapshot>,
    ) -> Result<Queue, QueueAttemptError> {
        let Some(payload) = self.load_queue_payload(id).await? else {
            return Ok(Queue::default());
        };
        let queue = self.decode_queue(id, payload, snapshot).await?;
        Self::validate_queue_version(&queue)?;
        Ok(queue)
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

    async fn decode_queue(
        &self,
        id: ThreadId,
        payload: String,
        snapshot: Option<QueuePauseSnapshot>,
    ) -> Result<Queue, JSONRPCErrorError> {
        let committed = self.last_committed_queue(id);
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
            serde_json::from_str(&payload)
        })
        .await?
        .map_err(queue_error)
    }

    fn validate_queue_version(queue: &Queue) -> Result<(), JSONRPCErrorError> {
        if !matches!(queue.version, LEGACY_QUEUE_VERSION | QUEUE_VERSION) {
            return Err(internal_error("unsupported persisted thread queue version"));
        }
        Ok(())
    }

    // A page may reuse only the projection of the exact row this read obtained.
    // This keeps the durable row readable/writable by older binaries, and never
    // trusts a revision number alone across replacement or external writers.
    async fn load_list_snapshot(&self, id: ThreadId) -> Result<Arc<Queue>, JSONRPCErrorError> {
        self.wait_for_queue_thread_index(id).await?;
        let memo = Arc::clone(&self.list_memo);
        let epoch = Arc::clone(&memo.lock().unwrap_or_else(std::sync::PoisonError::into_inner).epoch);
        let Some(payload) = self.load_queue_payload(id).await? else {
            return Ok(Arc::new(Queue::default()));
        };
        let committed = self.last_committed_queue(id);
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
            let mut queue: Queue = serde_json::from_str(&payload).map_err(queue_error)?;
            Self::validate_queue_version(&queue)?;
            // No cache entry for an active transfer or an out-of-budget row.
            // Store only what Queue::page uses, never the sealed execution data.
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

    fn clear_list_memo(&self, id: ThreadId) {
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

    async fn ensure_indexed_thread_active(
        &self,
        metadata: &mut codex_state::ThreadMetadata,
    ) -> Result<(), QueueAttemptError> {
        let archived = if let Some(local_store) = self
            .thread_store
            .as_any()
            .downcast_ref::<codex_thread_store::LocalThreadStore>()
        {
            local_store
                .indexed_thread_is_archived(metadata)
                .await
                .map_err(QueueAttemptError::history)?
        } else {
            metadata.archived_at.is_some()
        };
        if archived {
            return Err(invalid_params("thread is archived").into());
        }
        Ok(())
    }

    async fn save(&self, id: ThreadId, queue: &mut Queue) -> Result<(), QueueAttemptError> {
        self.save_payload(id, queue, /*advance_revision*/ true, None)
            .await
    }

    async fn save_payload(
        &self,
        id: ThreadId,
        queue: &mut Queue,
        advance_revision: bool,
        protected_operation: Option<&str>,
    ) -> Result<(), QueueAttemptError> {
        let epoch = Arc::clone(
            &self.write_memo
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .epoch,
        );
        if !queue.execution_inputs.is_empty() || !queue.task_observations.is_empty() {
            let pending_ids: HashSet<&str> =
                queue.submissions.iter().map(|item| item.id.as_str()).collect();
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
        // Accept persisted v1 receipts on read; write the compact v2 representation.
        queue.version = QUEUE_VERSION;
        // Move only the codec off-worker, not the durable write or its lock.
        // A codec cancelled by its caller has no storage side effects.
        let mut owned_queue = std::mem::take(queue);
        let protected_operation = protected_operation.map(str::to_owned);
        let (encoded_queue, payload) = self.queue_codec(move || {
            let payload = owned_queue.encode_with_budget(MAX_QUEUE_BYTES, protected_operation.as_deref());
            (owned_queue, payload)
        }).await?;
        *queue = encoded_queue;
        let payload = payload?;
        let db = self.db()?;
        if let Some(mut metadata) = db.get_thread(id).await.map_err(QueueAttemptError::database)? {
            // Archive visibility may have changed since the queue was loaded.
            self.ensure_indexed_thread_active(&mut metadata).await?;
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

    async fn lock_for_queue(&self, id: ThreadId) -> Result<QueueAdmission, QueueAttemptError> {
        self.wait_for_queue_thread_index(id).await?;
        self.lock(id).await
    }

    /// File locks span SQLite writes *and* core admission without holding a DB
    /// transaction while core itself writes state. OS release on exit also lets
    /// another process safely reconcile an interrupted admission.
    async fn lock(&self, id: ThreadId) -> Result<QueueAdmission, QueueAttemptError> {
        // Register publication lifetime before storage admission. A delayed
        // older operation must share the gate retained by a newer publisher.
        let deadline = tokio::time::Instant::now() + QUEUE_LOCK_TIMEOUT;
        let busy = QueueAttemptError::busy;
        let publication = self.publication(id);
        let local = tokio::time::timeout_at(deadline, Arc::clone(&publication.admission).lock_owned())
            .await
            .map_err(|_| busy())?;
        if tokio::time::Instant::now() >= deadline {
            return Err(busy());
        }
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

    // The queue lock is still held. The previous holder either settled its
    // owned steer or exited; only a durable core steer receipt transfers custody.
    async fn recover_steer(&self, id: ThreadId, queue: &mut Queue) -> Result<(), QueueAttemptError> {
        let Some(pending) = &queue.pending_steer else {
            return Ok(());
        };
        let accepted = self
            .db()?
            .input_receipt(id, "steer", &pending.turn_id, &pending.client_user_message_id)
            .await
            .map_err(QueueAttemptError::database)?
            .is_some();
        self.settle_steer(id, queue, accepted).await
    }

    async fn settle_steer(
        &self,
        id: ThreadId,
        queue: &mut Queue,
        accepted: bool,
    ) -> Result<(), QueueAttemptError> {
        let Some(pending) = queue.pending_steer.take() else {
            return Ok(());
        };
        if accepted
            && let Some(index) = queue
                .submissions
                .iter()
                .position(|item| item.id == pending.submission_id)
        {
            queue.accepted.push(
                AcceptedSubmission::from_submission(&queue.submissions.remove(index), pending.turn_id, true)
                    .map_err(queue_error)?,
            );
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

    async fn recover(&self, id: ThreadId, queue: &mut Queue) -> Result<(), QueueAttemptError> {
        self.recover_steer(id, queue).await?;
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
            if let Some(thread) = &thread {
                thread.flush_rollout().await.map_err(QueueAttemptError::io)?;
            }
            let history = self
                .thread_store
                .read_thread(codex_thread_store::ReadThreadParams {
                    thread_id: id,
                    include_archived: false,
                    include_history: true,
                })
                .await
                .map_err(QueueAttemptError::history)?;
            let history = history.history.ok_or_else(|| {
                internal_error("thread store did not return history for pending queue recovery")
            })?;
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
        queue.paused |= outcome != PendingInputOutcome::Recorded || !origin_present;
        self.save(id, queue).await?;
        if outcome != PendingInputOutcome::NotRecorded {
            self.remove_origin(id, &pending.submission_id);
        }
        self.publish_recovery(id, queue.revision);
        Ok(())
    }

    fn publish_recovery(&self, id: ThreadId, revision: u64) {
        let processor = self.clone();
        let publication = self.publication(id);
        // Publication is owned independently of the request and never extends
        // the file-lock critical section with a transport wait. A later
        // revision can overtake it; changed() coalesces that stale invalidation.
        self.background_tasks.spawn(async move {
            processor.changed(id, revision, publication).await;
        });
    }

    async fn recover_owned(&self, id: ThreadId) -> Result<(), QueueAttemptError> {
        let _admission = self.lock_for_queue(id).await?;
        let mut queue = self.load(id).await?;
        self.recover(id, &mut queue).await
    }

    async fn mutate_locked<R>(
        &self,
        id: ThreadId,
        admission: QueueAdmission,
        mutation: impl FnOnce(&mut Queue) -> Result<(R, bool), JSONRPCErrorError>,
    ) -> Result<(R, Option<u64>), JSONRPCErrorError> {
        self.mutate_locked_with_pause_snapshot(id, admission, None, mutation)
            .await
    }

    async fn mutate_locked_with_pause_snapshot<R>(
        &self,
        id: ThreadId,
        admission: QueueAdmission,
        snapshot: Option<QueuePauseSnapshot>,
        mutation: impl FnOnce(&mut Queue) -> Result<(R, bool), JSONRPCErrorError>,
    ) -> Result<(R, Option<u64>), JSONRPCErrorError> {
        let (guard, publication) = admission;
        let mut queue = self.load_with_pause_snapshot(id, snapshot).await?;
        self.recover(id, &mut queue).await?;
        let (result, changed) = mutation(&mut queue)?;
        if changed {
            self.save(id, &mut queue).await?;
        }
        drop(guard);
        if changed {
            self.changed(id, queue.revision, publication).await;
        }
        Ok((result, changed.then_some(queue.revision)))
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

    pub(crate) async fn add(
        &self,
        params: ThreadQueueAddParams,
        origin: QueueOrigin,
    ) -> Result<(), JSONRPCErrorError> {
        TurnRequestProcessor::validate_queue_input(&params.input)?;
        let id = parse_thread_id_for_request(&params.thread_id)?;
        let mut admission = self.lock_for_queue(id).await?;
        let mut sealed = None;
        let mut prepared_queue = None;
        if params.input.iter().any(|input| matches!(input, V2UserInput::LocalImage { .. })) {
            let processor = self.clone();
            // Recovery may commit, but mutable image preparation must remain
            // cancellable. Return ownership only after recovery has settled.
            let (returned_admission, queue) = self.background_tasks
                .spawn(async move {
                    let mut queue = processor.load(id).await?;
                    processor.recover(id, &mut queue).await?;
                    Ok::<_, JSONRPCErrorError>((admission, queue))
                })
                .await
                .map_err(queue_error)??;
            admission = returned_admission;
            if queue.existing_submission(&params)?.is_none() {
                validate_queue_text_spans(&params.input)?;
                if queue.submissions.len() >= MAX_QUEUE_ENTRIES {
                    return Err(invalid_params("thread queue is full"));
                }
                drop(admission);
                drop(queue);
                // A failed seal is retained until the locked duplicate check:
                // a winning retry still owns its original immutable snapshot.
                sealed = Some(seal_queue_input(params.input.clone()).await);
                admission = self.lock_for_queue(id).await?;
            } else {
                prepared_queue = Some(queue);
            }
        }
        let processor = self.clone();
        // Recovery can commit too. Keep durable state, capability bookkeeping
        // and change publication together when the requesting connection closes.
        self.background_tasks
            .spawn(async move {
                processor.add_owned(params, origin, id, admission, sealed, prepared_queue).await
            })
            .await
            .map_err(queue_error)?
    }

    async fn add_owned(
        &self,
        params: ThreadQueueAddParams,
        origin: QueueOrigin,
        id: ThreadId,
        admission: QueueAdmission,
        sealed: Option<Result<Vec<V2UserInput>, JSONRPCErrorError>>,
        prepared_queue: Option<Queue>,
    ) -> Result<(), JSONRPCErrorError> {
        let (guard, publication) = admission;
        let mut queue = match prepared_queue {
            Some(queue) => queue,
            None => {
                let mut queue = self.load(id).await?;
                self.recover(id, &mut queue).await?;
                queue
            }
        };
        // Duplicate accepted IDs are resolved before reading mutable source paths.
        let (queued_submission, added) = queue.add(params)?;
        let (queued_submission, added) = if queued_submission.input.iter().any(|input| matches!(input, V2UserInput::LocalImage { .. })) {
            queue.finish_sealed_add(queued_submission, added, sealed.unwrap_or_else(|| {
                Err(internal_error("queued image preparation is missing"))
            }))?
        } else { (queued_submission, added) };
        if added {
            self.save(id, &mut queue).await?;
        }
        if let Some(observation) = queue.task_observations.get(&queued_submission.id) {
            super::turn_processor::observe_task_boundary(
                id,
                &queued_submission.id,
                None,
                "queue_accepted",
                observation.accepted_at_unix_ms,
                None,
            );
        }
        if added {
            // Publish under the queue lock: whole-thread retirement joins this
            // owner before clearing its in-memory connection capabilities.
            self.insert_origin(id, queued_submission.id.clone(), origin.clone()).await;
        }
        // The client must see acceptance before a fast automatic start removes the entry.
        // Retain per-thread queue admission through response enqueue: unrelated
        // completion kicks must not claim this add before its acknowledgment.
        self.outgoing
            .send_response(
                origin.request_id,
                ThreadQueueAddResponse {
                    queued_submission,
                    revision: added.then_some(queue.revision),
                },
            )
            .await;
        drop(guard);
        if added {
            self.changed(id, queue.revision, publication).await;
        }
        if let Ok(thread) = self.thread_manager.get_thread(id).await
            && !matches!(thread.agent_status().await, AgentStatus::Running)
        {
            self.kick(id);
        }
        Ok(())
    }

    pub(crate) async fn update(
        &self,
        params: ThreadQueueUpdateParams,
    ) -> Result<ThreadQueueUpdateResponse, JSONRPCErrorError> {
        let (queued_submission, _, revision) = self.update_input(params, None, None).await?;
        Ok(ThreadQueueUpdateResponse {
            queued_submission,
            revision,
        })
    }

    pub(crate) async fn replace(
        &self,
        params: ThreadQueueReplaceParams,
    ) -> Result<ThreadQueueReplaceResponse, JSONRPCErrorError> {
        let omit_echoed_input = params.omit_echoed_input.unwrap_or(false);
        let operation = if let Some(id) = params.operation_id {
            let expected_revision = replacement_operation_revision(&id)?;
            if expected_revision != params.expected_revision {
                return Err(invalid_params("operationId revision must match expectedRevision"));
            }
            // Bind the typed request, not the JSON framing or a mutable local
            // file's current bytes. A retry owns the first sealed snapshot.
            Some(ReplacementOperation {
                id,
                expected_revision,
                input_sha256: queue_input_sha256(&params.input).map_err(queue_error)?,
            })
        } else {
            None
        };
        let (mut queued_submission, changed, _) = self
            .update_input(
                ThreadQueueUpdateParams {
                    thread_id: params.thread_id,
                    queued_submission_id: params.queued_submission_id,
                    input: params.input,
                    expected_revision: None,
                },
                Some(params.expected_revision),
                operation,
            )
            .await?;
        if omit_echoed_input {
            queued_submission.input = Vec::new();
        }
        Ok(ThreadQueueReplaceResponse {
            queued_submission,
            pending_submissions_superseded: Some(u8::from(changed)),
            obsolete_model_requests_prevented: 0,
        })
    }

    pub(crate) async fn replace_status(
        &self,
        params: ThreadQueueReplaceStatusParams,
    ) -> Result<ThreadQueueReplaceStatusResponse, JSONRPCErrorError> {
        replacement_operation_revision(&params.operation_id)?;
        let id = parse_thread_id_for_request(&params.thread_id)?;
        // The replacement and receipt share one SQLite write. Neither queue
        // recovery nor dispatch is needed to read the last committed state.
        let queue = self.load_ready(id).await?;
        Ok(ThreadQueueReplaceStatusResponse {
            receipt: queue
                .replacement_receipt(&params.operation_id)
                .map(|receipt| receipt.disposition.response()),
        })
    }

    async fn update_input(
        &self,
        params: ThreadQueueUpdateParams,
        expected_revision: Option<u64>,
        operation: Option<ReplacementOperation>,
    ) -> Result<(QueuedSubmission, bool, Option<u64>), JSONRPCErrorError> {
        let id = parse_thread_id_for_request(&params.thread_id)?;
        validate_queue_submission_id(&params.queued_submission_id)?;
        if let Some(operation) = &operation
            && let Some(reply) = self.load_ready(id).await?.replay_replacement(&params, operation)?
        {
            return Ok((reply.0, reply.1, None));
        }
        TurnRequestProcessor::validate_queue_input(&params.input)?;
        validate_queue_text_spans(&params.input)?;
        validate_queue_submission_content(&params.input)?;
        let (params, operation, execution_input) = if params
            .input
            .iter()
            .any(|input| matches!(input, V2UserInput::LocalImage { .. }))
        {
            let admission = self.lock_for_queue(id).await?;
            let processor = self.clone();
            let (params, operation, replay) = self.background_tasks
                .spawn(async move {
                    let _admission = admission;
                    let mut queue = processor.load(id).await?;
                    if let Some(retry) = &operation
                        && let Some(reply) = queue.replay_replacement(&params, retry)?
                    {
                        return Ok((params, operation, Some(reply)));
                    }
                    processor.recover(id, &mut queue).await?;
                    Self::update_target(&queue, &params, expected_revision)?;
                    Ok::<_, JSONRPCErrorError>((params, operation, None))
                })
                .await
                .map_err(queue_error)??;
            if let Some((submission, changed)) = replay {
                return Ok((submission, changed, None));
            }
            // Do not hold queue admission over filesystem reads or image
            // processing. A winning keyed retry can still own the snapshot
            // even if this preparation fails.
            let execution_input = seal_queue_input(params.input.clone()).await.map(Some);
            (params, operation, execution_input)
        } else {
            (params, operation, Ok(None))
        };
        let (guard, publication) = self.lock_for_queue(id).await?;
        let processor = self.clone();
        self.background_tasks
            .spawn(async move {
                let mut queue = processor.load(id).await?;
                if let Some(operation) = &operation
                    && let Some(reply) = queue.replay_replacement(&params, operation)?
                {
                    return Ok((reply.0, reply.1, None));
                }
                processor.recover(id, &mut queue).await?;
                let target = Self::update_target(&queue, &params, expected_revision)?;
                let (submission, changed) =
                    Self::apply_update(&mut queue, params, target, execution_input?);
                if let Some(operation) = operation {
                    let operation_id = operation.id.clone();
                    queue.record_replacement(operation, &submission, changed)?;
                    processor
                        .save_payload(id, &mut queue, changed, Some(&operation_id))
                        .await?;
                } else if changed {
                    processor.save(id, &mut queue).await?;
                }
                drop(guard);
                if changed {
                    processor.changed(id, queue.revision, publication).await;
                }
                Ok((submission, changed, changed.then_some(queue.revision)))
            })
            .await
            .map_err(queue_error)?
    }

    fn update_target(
        queue: &Queue,
        params: &ThreadQueueUpdateParams,
        expected_revision: Option<u64>,
    ) -> Result<usize, JSONRPCErrorError> {
        require_queue_revision(queue, params.expected_revision)?;
        let replace_error = |reason: &str, message: &str| {
            let mut error = invalid_request(message);
            error.data = Some(serde_json::json!({ "reason": reason }));
            error
        };
        if queue
            .pending_start
            .as_ref()
            .is_some_and(|pending| pending.submission_id == params.queued_submission_id)
        {
            let message = "queued submission is starting; input is still owned by the queue";
            return Err(match expected_revision {
                Some(_) => replace_error("submissionDispatchInProgress", message),
                None => invalid_request(message),
            });
        }
        let (index, item) = queue
            .submissions
            .iter()
            .enumerate()
            .find(|(_, item)| item.id == params.queued_submission_id)
            .ok_or_else(|| match expected_revision {
                Some(_) => replace_error(
                    "submissionNotPending",
                    "queued submission is no longer pending",
                ),
                None => invalid_params("queued submission not found"),
            })?;
        if let Some(expected_revision) = expected_revision {
            if item.client_user_message_id.is_some() {
                return Err(replace_error(
                    "submissionSupportsSteer",
                    "replace only supports submissions without a client user message ID",
                ));
            }
            if queue.revision != expected_revision {
                return Err(replace_error(
                    "queueRevisionMismatch",
                    "the queue changed; reload before replacing",
                ));
            }
        }
        Ok(index)
    }

    fn apply_update(
        queue: &mut Queue,
        params: ThreadQueueUpdateParams,
        index: usize,
        execution_input: Option<Vec<V2UserInput>>,
    ) -> (QueuedSubmission, bool) {
        let previous = &queue.submissions[index];
        let changed = previous.input != params.input
            || queue.execution_inputs.get(&previous.id).map(|input| &**input)
                != execution_input.as_ref();
        let item = QueuedSubmission {
            id: previous.id.clone(),
            client_user_message_id: previous.client_user_message_id.clone(),
            input: params.input,
        };
        if let Some(input) = execution_input {
            queue.execution_inputs.insert(item.id.clone(), QueueContent::new(input));
        } else {
            queue.execution_inputs.remove(&item.id);
        }
        queue.submissions[index] = QueueContent::new(item.clone());
        (item, changed)
    }

    pub(crate) async fn delete(
        &self,
        params: ThreadQueueDeleteParams,
    ) -> Result<ThreadQueueDeleteResponse, JSONRPCErrorError> {
        let id = parse_thread_id_for_request(&params.thread_id)?;
        validate_queue_submission_id(&params.queued_submission_id)?;
        let admission = self.lock_for_queue(id).await?;
        let processor = self.clone();
        // Recovery can commit too. Keep durable state, capability bookkeeping
        // and change publication together when the requesting connection closes.
        self.background_tasks
            .spawn(async move { processor.delete_owned(params, id, admission).await })
            .await
            .map_err(queue_error)?
    }

    async fn delete_owned(
        &self,
        params: ThreadQueueDeleteParams,
        id: ThreadId,
        admission: QueueAdmission,
    ) -> Result<ThreadQueueDeleteResponse, JSONRPCErrorError> {
        let (deleted, revision) = self
            .mutate_locked(id, admission, |queue| {
                require_queue_revision(queue, params.expected_revision)?;
                if queue
                    .pending_start
                    .as_ref()
                    .is_some_and(|pending| pending.submission_id == params.queued_submission_id)
                {
                    return Err(invalid_request(
                        "queued submission is starting; input is still owned by the queue",
                    ));
                }
                let before = queue.submissions.len();
                queue
                    .submissions
                    .retain(|item| item.id != params.queued_submission_id);
                let deleted = before != queue.submissions.len();
                let already_steered = queue.accepted.iter().any(|receipt| {
                    receipt.0.steered && receipt.0.queued_submission_id == params.queued_submission_id
                });
                Ok((deleted || already_steered, deleted))
            })
            .await?;
        if deleted {
            self.remove_origin(id, &params.queued_submission_id);
        }
        Ok(ThreadQueueDeleteResponse { deleted, revision })
    }

    pub(crate) async fn reorder(
        &self,
        params: ThreadQueueReorderParams,
    ) -> Result<ThreadQueueReorderResponse, JSONRPCErrorError> {
        let id = parse_thread_id_for_request(&params.thread_id)?;
        validate_queue_reorder_ids(&params.queued_submission_ids)?;
        let admission = self.lock_for_queue(id).await?;
        let processor = self.clone();
        // Recovery can commit too. Keep durable state, capability bookkeeping
        // and change publication together when the requesting connection closes.
        self.background_tasks
            .spawn(async move { processor.reorder_owned(params, id, admission).await })
            .await
            .map_err(queue_error)?
    }

    async fn reorder_owned(
        &self,
        params: ThreadQueueReorderParams,
        id: ThreadId,
        admission: QueueAdmission,
    ) -> Result<ThreadQueueReorderResponse, JSONRPCErrorError> {
        let (_, revision) = self
            .mutate_locked(id, admission, |queue| {
                require_queue_revision(queue, params.expected_revision)?;
                queue
                    .reorder(&params.queued_submission_ids)
                    .map(|changed| ((), changed))
            })
            .await?;
        Ok(ThreadQueueReorderResponse { revision })
    }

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
                    tracing::debug!(%id, %turn_id, error = %error.message, "could not refresh accepted queue start outcome");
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
                .get_or_insert_with(super::turn_processor::task_wall_time_ms);
        }
        queue.pending_start = Some(PendingStart {
            submission_id: item.id.clone(),
            turn_id: turn_id.clone(),
        });
        self.save(id, &mut queue).await?;
        if let Some(observation) = queue.task_observations.get(&item.id) {
            super::turn_processor::observe_task_boundary(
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
                origin.client_name,
                origin.client_version,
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
                    tracing::warn!(%id, error = %recovery_error.error.message, "queued start refusal cleanup remains pending");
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
                        tracing::warn!(%id, error = %error.error.message, "queued start recovery remains pending");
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

    pub(super) async fn pause(&self, id: ThreadId, turn_id: &str) -> Result<(), JSONRPCErrorError> {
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
            tracing::warn!(%id, error = %error.message, "failed to pause thread queue");
        }
        result
    }

    pub(super) fn pause_with_result(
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

    pub(super) fn input_recorded(&self, id: ThreadId) {
        if self.has_origins(id) {
            // The event listener must never wait behind the start that may
            // still hold the lock while core is publishing this input event.
            self.retry_queue_recovery(id);
        }
    }

    pub(super) fn shutdown_automatic_starts(&self) {
        self.kick_shutdown.cancel();
    }

    pub(super) fn kick(&self, id: ThreadId) {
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
                    tracing::warn!(%id, error = %error.error.message, "queued follow-up was not started");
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

fn pending_input_outcome(items: &[RolloutItem], turn_id: &str) -> PendingInputOutcome {
    use codex_app_server_protocol_types::ThreadItem;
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

    // Use the history reducer's exact suffix removal, including implicit
    // user-turn boundaries and legacy mirrors, instead of counting lifecycle
    // events. Removal alone is not evidence the pending input was recorded.
    let mut history = ThreadHistoryBuilder::new();
    let mut outcome = PendingInputOutcome::NotRecorded;
    let mut removed_owner = false;
    let mut legacy_owner = None;
    for item in items {
        legacy_owner = legacy_input_owner_after(legacy_owner, item);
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
            RolloutItem::EventMsg(EventMsg::UserMessage(_))
                if legacy_owner == Some(turn_id)
                    && history.has_active_turn() && history.active_turn_id() == Some(turn_id) =>
            {
                let changes = history.handle_rollout_item_with_changes(item);
                if changes.changed_items.iter().any(|change| {
                    change.turn_id == turn_id
                        && matches!(&change.item, ThreadItem::UserMessage { .. })
                }) {
                    outcome = PendingInputOutcome::Recorded;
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
    let mut legacy_owner = None;
    for item in items {
        legacy_owner = legacy_input_owner_after(legacy_owner, item);
        match item {
            RolloutItem::EventMsg(EventMsg::UserMessage(_)) if legacy_owner == Some(turn_id) => {
                return true;
            }
            RolloutItem::EventMsg(EventMsg::ItemCompleted(event))
                if event.turn_id == turn_id
                    && matches!(&event.item, codex_protocol::items::TurnItem::UserMessage(_)) =>
            {
                return true;
            }
            _ => {}
        }
    }
    false
}

// The history projection may keep an aborted turn open for late *scoped*
// items. Unscoped user input cannot establish queue custody after a terminal
// boundary, even when that turn remains the projection's current target.
fn legacy_input_owner_after<'a>(
    previous: Option<&'a str>,
    item: &'a RolloutItem,
) -> Option<&'a str> {
    match item {
        RolloutItem::EventMsg(EventMsg::TurnStarted(event)) => Some(&event.turn_id),
        RolloutItem::EventMsg(EventMsg::TurnComplete(event) | EventMsg::ImportedTurnClosed(event))
            if previous == Some(event.turn_id.as_str()) => None,
        RolloutItem::EventMsg(EventMsg::TurnAborted(event))
            if event.turn_id.is_none() || event.turn_id.as_deref() == previous => None,
        RolloutItem::EventMsg(EventMsg::ThreadRolledBack(_)) => None,
        _ => previous,
    }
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

fn validate_queue_reorder_ids(ids: &[String]) -> Result<(), JSONRPCErrorError> {
    let mut seen = HashSet::new();
    for id in ids {
        validate_queue_submission_id(id)?;
        if !seen.insert(id) {
            return Err(invalid_params(
                "queuedSubmissionIds contains duplicate or unknown ids",
            ));
        }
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

async fn seal_queue_input(input: Vec<V2UserInput>) -> Result<Vec<V2UserInput>, JSONRPCErrorError> {
    if !input
        .iter()
        .any(|item| matches!(item, V2UserInput::LocalImage { .. }))
    {
        return Ok(input);
    }
    tokio::task::spawn_blocking(move || {
        use codex_protocol::models::ContentItem;
        use std::io::Read;
        let mut sealed = Vec::new();
        let mut remaining = MAX_QUEUE_BYTES;
        for item in input {
            if let V2UserInput::LocalImage { path, detail } = item {
                if path.as_os_str().is_empty() {
                    return Err(invalid_params("queued image path must not be empty"));
                }
                if !std::fs::metadata(&path).map_err(queue_error)?.is_file() {
                    return Err(invalid_params("queued image must be a regular file"));
                }
                let file = File::open(&path).map_err(queue_error)?;
                if !file.metadata().map_err(queue_error)?.is_file() {
                    return Err(invalid_params("queued image must be a regular file"));
                }
                let mut bytes = Vec::new();
                file.take(remaining as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(queue_error)?;
                if bytes.len() > remaining {
                    return Err(invalid_params("queued images exceed their storage limit"));
                }
                remaining -= bytes.len();
                let prepared = codex_protocol::models::local_image_content_items_with_label_number(
                    &path,
                    bytes,
                    None,
                    detail.unwrap_or(codex_protocol::models::DEFAULT_IMAGE_DETAIL),
                );
                if !prepared
                    .iter()
                    .any(|item| matches!(item, ContentItem::InputImage { .. }))
                {
                    return Err(invalid_params("queued local image could not be decoded"));
                }
                for item in prepared {
                    match item {
                        ContentItem::InputImage { image_url, detail, .. } => {
                            sealed.push(V2UserInput::Image {
                                url: image_url,
                                detail,
                            })
                        }
                        ContentItem::InputText { text } => sealed.push(V2UserInput::Text {
                            text,
                            text_elements: Vec::new(),
                        }),
                        _ => {}
                    }
                }
            } else {
                sealed.push(item);
            }
        }
        if serde_json::to_vec(&sealed).map_err(queue_error)?.len() > MAX_QUEUE_BYTES {
            return Err(invalid_params(
                "sealed queue input exceeds its storage limit",
            ));
        }
        Ok(sealed)
    })
    .await
    .map_err(queue_error)?
}

