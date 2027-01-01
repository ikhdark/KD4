//! Owns the versioned queue payload, retained identities and client projections.

use super::queue_error;
use super::validate_queue_submission_content;
use super::validate_queue_text_spans;
use super::content_files::with_file_contents;
use codex_app_server_protocol_types::QueuedSubmission;
use codex_app_server_protocol_types::ThreadQueueAddParams;
use codex_app_server_protocol_types::ThreadQueueListResponse;
use codex_app_server_protocol_types::ThreadQueueUpdateParams;
use crate::request_processors::HashMap;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::V2UserInput;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_params;
use crate::request_processors::invalid_request;
use serde::Deserialize;
use std::borrow::Cow;
use codex_app_server_protocol_types::ThreadQueueReplaceReceipt;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::value::RawValue;
use sha2::Digest as _;
use sha2::Sha256;
use std::ops::Deref;
use std::path::Path;
use std::sync::OnceLock;
use super::super::Arc;
use super::super::PathBuf;

pub(super) const QUEUE_FULL: &str = "thread queue is full";
pub(super) const SUBMISSION_NOT_FOUND: &str = "queued submission not found";
pub(super) const SUBMISSION_IDS_INVALID: &str =
    "queuedSubmissionIds contains duplicate or unknown ids";

impl Default for Queue {
    fn default() -> Self {
        Self {
            version: QUEUE_VERSION,
            revision: 0,
            submissions: Vec::new(),
            paused: false,
            manual_only: Vec::new(),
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
    pub(super) fn pause_unconfirmed(&mut self, submission_id: String) {
        self.paused = true;
        if !self.manual_only.contains(&submission_id) {
            self.manual_only.push(submission_id);
        }
    }

    pub(super) fn encode_with_budget(
        &mut self,
        max_bytes: usize,
        protected_operation: Option<&str>,
    ) -> Result<String, JSONRPCErrorError> {
        let payload = serde_json::to_string(&*self).map_err(queue_error)?;
        let mut bytes = payload.len();
        // Once a receipt is evicted, its embedded revision must fence a replay.
        // Preserve the operation being committed and all receipts at the current
        // revision (possible for no-ops). Evict earlier receipts before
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
                // The serializer's layout is not the one expected here.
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

    pub(super) fn finish_sealed_add(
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
            observation.accepted_at_unix_ms = crate::request_processors::turn_processor::task_wall_time_ms();
        }
        Ok((item, added))
    }

    pub(super) fn replacement_receipt(&self, operation_id: &str) -> Option<&ReplacementReceipt> {
        self.replacement_receipts
            .iter()
            .find(|receipt| receipt.operation.id == operation_id)
    }

    pub(super) fn replay_replacement(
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
        // Reconstruct the original reply without copying prompt bytes into the
        // durable receipt.
        Ok(Some((
            QueuedSubmission {
                id: params.queued_submission_id.clone(),
                client_user_message_id: receipt.disposition.client_user_message_id.clone(),
                input: params.input.clone(),
                additional_context: None,
            },
            receipt.disposition.pending_submissions_superseded != 0,
        )))
    }

    pub(super) fn record_replacement(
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
                client_user_message_id: submission.client_user_message_id.clone(),
                pending_submissions_superseded: u8::from(changed),
            },
        });
        Ok(())
    }

    pub(super) fn rolled_back_submission(&self, submission_id: &str) -> Option<&RolledBackSubmission> {
        self.rolled_back
            .iter()
            .find(|outcome| outcome.queued_submission_id == submission_id)
    }

    pub(super) fn retire_rolled_back_submission(&mut self, submission: &QueuedSubmission, turn_id: String) {
        self.rolled_back.push(RolledBackSubmission {
            queued_submission_id: submission.id.clone(),
            client_user_message_id: submission.client_user_message_id.clone(),
            turn_id,
        });
        if self.rolled_back.len() > MAX_ROLLED_BACK_SUBMISSIONS {
            self.rolled_back.remove(0);
        }
    }

    pub(super) fn existing_submission(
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
                if existing.input != params.input || existing.additional_context != params.additional_context {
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
                | V2UserInput::LocalPath { path, .. }) => path,
                        _ => return Err(conflict()),
                    };
                    if path.as_path() != original.as_path() {
                        return Err(conflict());
                    }
                    path.clone_from(original);
                }
                let input_sha256 = queue_input_sha256(&input, params.additional_context.as_ref()).map_err(queue_error)?;
                if receipt.input_sha256.as_ref() != Some(&input_sha256) {
                    return Err(conflict());
                }
                return Ok(Some(QueuedSubmission {
                    id: receipt.queued_submission_id.clone(),
                    client_user_message_id: Some(client_id.clone()),
                    input: input.into_owned(),
                    additional_context: params.additional_context.clone(),
                }));
            }
        }
        Ok(None)
    }

    pub(super) fn add(
        &mut self,
        params: ThreadQueueAddParams,
    ) -> Result<(QueuedSubmission, bool), JSONRPCErrorError> {
        if let Some(existing) = self.existing_submission(&params)? {
            return Ok((existing, false));
        }
        validate_queue_text_spans(&params.input)?;
        validate_queue_submission_content(&params.input)?;
        if self.submissions.len() >= MAX_QUEUE_ENTRIES {
            return Err(invalid_params(QUEUE_FULL));
        }
        let submission = QueuedSubmission {
            id: uuid::Uuid::new_v4().to_string(),
            client_user_message_id: params.client_user_message_id,
            input: params.input,
            additional_context: params.additional_context,
        };
        self.submissions.push(QueueContent::new(submission.clone()));
        self.task_observations.insert(
            submission.id.clone(),
            QueueTaskObservation {
                accepted_at_unix_ms: crate::request_processors::turn_processor::task_wall_time_ms(),
                execution_started_at_unix_ms: None,
            },
        );
        Ok((submission, true))
    }

    pub(super) fn reorder(&mut self, ids: &[String]) -> Result<bool, JSONRPCErrorError> {
        for id in ids {
            if !self.submissions.iter().any(|item| &item.id == id) {
                return Err(invalid_params(
                    SUBMISSION_IDS_INVALID,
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

    pub(super) fn execution_input(&self, item: &QueuedSubmission) -> Result<Vec<V2UserInput>, JSONRPCErrorError> {
        let execution_input = self.execution_inputs.get(&item.id)
            .map_or_else(|| item.input.clone(), |input| (**input).clone());
        super::validate_queue_submission_content(&execution_input)?;
        Ok(execution_input)
    }

    /// The whole queue. It holds at most `MAX_QUEUE_ENTRIES`, so it needs no pages.
    pub(super) fn listing(&self, manual_only_submission_ids: Vec<String>) -> ThreadQueueListResponse {
        ThreadQueueListResponse {
            data: self.submissions.iter().map(|submission| (**submission).clone()).collect(),
            next_cursor: None,
            snapshot: Some(codex_app_server_protocol_types::ThreadQueueSnapshot {
                revision: self.revision,
                supports_expected_revision: Some(true),
                supports_queued_steer: Some(true),
                supports_additional_context: Some(true),
                manual_only_submission_ids: Some(manual_only_submission_ids),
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
        }
    }
}

pub(super) const QUEUE_VERSION: u32 = 2;

pub(super) const MAX_QUEUE_ENTRIES: usize = 100;

pub(super) const MAX_QUEUE_BYTES: usize = 16 * 1024 * 1024;

// Retry identities survive consumption for the latest 100 accepted submissions,
// further bounded by MAX_QUEUE_BYTES. Pending submissions are never evicted.
pub(super) const MAX_ACCEPTED_SUBMISSIONS: usize = 100;

// A rolled-back entry needs only its retry identities, never its prompt.
pub(super) const MAX_ROLLED_BACK_SUBMISSIONS: usize = 100;

pub(super) const MAX_REPLACEMENT_RECEIPTS: usize = 100;

// A queue mutation only replaces or moves a prompt (including its sealed
// execution input). Share those immutable values across revisions and reuse
// only JSON that this process serialized, never fragments of a loaded row.
#[derive(Clone)]
pub(super) struct QueueContent<T>(Arc<QueueContentInner<T>>);

struct QueueContentInner<T> {
    value: T,
    encoded: OnceLock<Box<RawValue>>,
    /// The hash that names the content's file, once it has one.
    file: OnceLock<String>,
}

/// The key of a row entry that stands for a content in a file.
pub(super) const QUEUE_CONTENT_FILE: &str = "queueContentFile";

impl<T> QueueContent<T> {
    pub(super) fn new(value: T) -> Self {
        Self(Arc::new(QueueContentInner {
            value,
            encoded: OnceLock::new(),
            file: OnceLock::new(),
        }))
    }

    pub(super) fn file(&self) -> Option<&str> {
        self.0.file.get().map(String::as_str)
    }
}

impl<T: Serialize> QueueContent<T> {
    fn encoded(&self) -> Result<&RawValue, serde_json::Error> {
        let QueueContentInner { value, encoded, .. } = self.0.as_ref();
        if let Some(raw) = encoded.get() {
            return Ok(raw);
        }
        let raw = serde_json::value::to_raw_value(value)?;
        Ok(encoded.get_or_init(|| raw))
    }

    /// Offers the encoded content to `store`, which names the file it put it in.
    pub(super) fn store_with(
        &self,
        store: impl FnOnce(&str) -> Result<Option<String>, JSONRPCErrorError>,
    ) -> Result<(), JSONRPCErrorError> {
        if self.file().is_none()
            && let Some(hash) = store(self.encoded().map_err(queue_error)?.get())?
        {
            let _ = self.0.file.set(hash);
        }
        Ok(())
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
        use serde::ser::SerializeMap as _;

        if let Some(hash) = self.file() {
            let mut reference = serializer.serialize_map(Some(1))?;
            reference.serialize_entry(QUEUE_CONTENT_FILE, hash)?;
            return reference.end();
        }
        self.encoded().map_err(serde::ser::Error::custom)?.serialize(serializer)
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
pub(super) struct Queue {
    pub(super) version: u32,
    pub(super) revision: u64,
    pub(super) submissions: Vec<QueueContent<QueuedSubmission>>,
    pub(super) paused: bool,
    // A manual start of another entry may resume the queue. An unresolved
    // handoff still cannot use an origin retained by a different process.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) manual_only: Vec<String>,
    pub(super) pending_start: Option<PendingStart>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pending_steer: Option<PendingSteer>,
    pub(super) accepted: Vec<AcceptedSubmission>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) rolled_back: Vec<RolledBackSubmission>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) replacement_receipts: Vec<ReplacementReceipt>,
    /// Immutable execution inputs; submissions retain original UI/idempotency input.
    pub(super) execution_inputs: HashMap<String, QueueContent<Vec<V2UserInput>>>,
    /// Internal observations, not a change to the public queue/turn clock.
    pub(super) task_observations: HashMap<String, QueueTaskObservation>,
}

/// What an older row has to offer. Every field is required as far as a wrong guess
/// could lose or repeat a message: a row without the pending start has an unknown
/// one, not none. The steer key was always omitted when empty.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OlderQueue {
    revision: u64,
    submissions: Vec<QueueContent<QueuedSubmission>>,
    #[serde(deserialize_with = "Option::deserialize")]
    pending_start: Option<PendingStart>,
    #[serde(default)]
    pending_steer: Option<PendingSteer>,
    #[serde(default)]
    execution_inputs: HashMap<String, QueueContent<Vec<V2UserInput>>>,
}

#[derive(Deserialize)]
struct QueueRowVersion {
    version: u32,
}

/// The only reader of a stored row. An older row keeps its messages, but only the
/// user starts them: its handoffs are settled from history like any other, and its
/// retry receipts are not carried over. A newer row, and one that cannot be read
/// completely, is refused and left unchanged.
pub(super) fn decode_row(payload: &str, directory: &Path) -> Result<Queue, JSONRPCErrorError> {
    if let Some(row) = with_file_contents(payload, directory)?
        && let Ok(queue) = serde_json::from_value::<Queue>(row)
        && queue.version == QUEUE_VERSION
    {
        return Ok(queue);
    }
    let current = serde_json::from_str::<Queue>(payload);
    if let Ok(queue) = &current && queue.version == QUEUE_VERSION {
        return current.map_err(queue_error);
    }
    let QueueRowVersion { version } = serde_json::from_str(payload).map_err(queue_error)?;
    if version == QUEUE_VERSION {
        return current.map_err(queue_error);
    }
    let refused = |reason: &dyn std::fmt::Display| {
        internal_error(format!(
            "unsupported persisted thread queue version {version}: {reason}; the queue was left unchanged"
        ))
    };
    if version > QUEUE_VERSION {
        return Err(refused(&"a newer KD4 wrote it"));
    }
    let older: OlderQueue = serde_json::from_str(payload).map_err(|error| refused(&error))?;
    Ok(Queue {
        revision: older.revision,
        paused: !older.submissions.is_empty(),
        manual_only: older.submissions.iter().map(|item| item.id.clone()).collect(),
        submissions: older.submissions,
        pending_start: older.pending_start,
        pending_steer: older.pending_steer,
        execution_inputs: older.execution_inputs,
        ..Queue::default()
    })
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct QueueTaskObservation {
    pub(super) accepted_at_unix_ms: u64,
    pub(super) execution_started_at_unix_ms: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PendingStart {
    pub(super) submission_id: String,
    pub(super) turn_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PendingSteer {
    pub(super) submission_id: String,
    pub(super) client_user_message_id: String,
    // The turn ID the receipt is stored under. An unkeyed transfer has its own
    // scope here and gets its turn ID from the core receipt.
    #[serde(rename = "turnId")]
    pub(super) receipt_scope: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) expected_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) metadata_sha256: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AcceptedSubmissionIdentity {
    pub(super) queued_submission_id: String,
    pub(super) client_user_message_id: Option<String>,
    input_sha256: Option<String>,
    // PathBuf equality ignores some spelling differences. Keep that equality and
    // the spelling for replies without retaining any prompt or image bytes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    original_paths: Vec<(usize, PathBuf)>,
    pub(super) turn_id: String,
    pub(super) steered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) steered_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) steer_metadata_sha256: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct AcceptedSubmission(pub(super) AcceptedSubmissionIdentity);

impl AcceptedSubmission {
    pub(super) fn from_submission(
        submission: &QueuedSubmission,
        turn_id: String,
        steered: bool,
    ) -> Result<Self, serde_json::Error> {
        let input_sha256 = submission
            .client_user_message_id
            .as_ref()
            .map(|_| queue_input_sha256(&submission.input, submission.additional_context.as_ref()))
            .transpose()?;
        let original_paths = if input_sha256.is_some() {
            submission.input.iter().enumerate().filter_map(|(index, input)| match input {
                V2UserInput::LocalImage { path, .. }
                | V2UserInput::LocalPath { path, .. } => Some((index, path.clone())),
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
            steered_revision: None,
            steer_metadata_sha256: None,
        }))
    }
}

pub(super) fn queue_input_sha256(
    input: &[V2UserInput],
    context: Option<&IndexMap<String, super::super::AdditionalContextEntry>>,
) -> Result<String, serde_json::Error> {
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
    if let Some(context) = context {
        // Match IndexMap equality even if a retry reordered the source keys.
        let sorted = context.iter().collect::<std::collections::BTreeMap<_, _>>();
        serde_json::to_writer(&mut writer, &(input, sorted))?;
    } else {
        // Input without context keeps the identity of the input alone.
        serde_json::to_writer(&mut writer, input)?;
    }
    Ok(hex::encode(writer.0.finalize()))
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct RolledBackSubmission {
    queued_submission_id: String,
    client_user_message_id: Option<String>,
    turn_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReplacementOperation {
    pub(super) id: String,
    pub(super) expected_revision: u64,
    pub(super) input_sha256: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReplacementReceipt {
    operation: ReplacementOperation,
    pub(super) disposition: ReplacementDisposition,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ReplacementDisposition {
    queued_submission_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_user_message_id: Option<String>,
    // Measures only superseded queue input.
    pending_submissions_superseded: u8,
}

impl ReplacementDisposition {
    pub(super) fn response(&self) -> ThreadQueueReplaceReceipt {
        ThreadQueueReplaceReceipt {
            queued_submission_id: self.queued_submission_id.clone(),
            pending_submissions_superseded: self.pending_submissions_superseded,
        }
    }
}

pub(super) fn replacement_operation_revision(operation_id: &str) -> Result<u64, JSONRPCErrorError> {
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
    pub(super) fn retry_error(&self) -> JSONRPCErrorError {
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

pub(super) fn require_queue_revision(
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
