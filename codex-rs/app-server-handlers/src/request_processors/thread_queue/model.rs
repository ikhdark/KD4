use super::MAX_QUEUE_ENTRIES;
use super::MAX_REPLACEMENT_RECEIPTS;
use super::MAX_ROLLED_BACK_SUBMISSIONS;
use super::QUEUE_VERSION;
use super::Queue;
use super::QueueContent;
use super::QueueTaskObservation;
use super::ReplacementDisposition;
use super::ReplacementOperation;
use super::ReplacementReceipt;
use super::RolledBackSubmission;
use super::queue_error;
use super::queue_input_sha256;
use super::queue_response_submission;
use super::validate_queue_submission_content;
use super::validate_queue_text_spans;
use codex_app_server_protocol_types::QueuedSubmission;
use codex_app_server_protocol_types::ThreadQueueAddParams;
use codex_app_server_protocol_types::ThreadQueueListParams;
use codex_app_server_protocol_types::ThreadQueueListResponse;
use codex_app_server_protocol_types::ThreadQueueUpdateParams;
use crate::request_processors::HashMap;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::V2UserInput;
use crate::request_processors::invalid_params;
use crate::request_processors::invalid_request;
use serde::Deserialize;
use std::borrow::Cow;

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
    pub(super) fn encode_with_budget(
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
        // A replaceable submission has no client message ID. Reconstruct the
        // original reply without copying prompt bytes into the durable receipt.
        Ok(Some((
            queue_response_submission(QueuedSubmission {
                id: params.queued_submission_id.clone(),
                client_user_message_id: None,
                input: params.input.clone(),
                additional_context: None,
            }),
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
            additional_context: params.additional_context,
        };
        self.submissions.push(QueueContent::new(submission.clone()));
        self.task_observations.insert(
            submission.id.clone(),
            QueueTaskObservation {
                version: 1,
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

    pub(super) fn execution_input(&self, item: &QueuedSubmission) -> Result<Vec<V2UserInput>, JSONRPCErrorError> {
        let mut execution_input = match self.execution_inputs.get(&item.id) {
            Some(input) => (**input).clone(),
            None if item
                .input
                .iter()
                .any(|input| matches!(input, V2UserInput::LocalImage { .. })) =>
            {
                return Err(invalid_request(
                    "queued local image predates immutable snapshots; update the submission before starting it",
                ));
            }
            None => item.input.clone(),
        };
        super::validate_queue_submission_content(&execution_input)?;
        super::retain_valid_text_spans(&mut execution_input);
        Ok(execution_input)
    }

    pub(super) fn page(
        &self,
        params: &ThreadQueueListParams,
        manual_only_submission_ids: Vec<String>,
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
        })
    }
}
