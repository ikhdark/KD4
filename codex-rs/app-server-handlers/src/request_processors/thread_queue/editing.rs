use super::MAX_QUEUE_ENTRIES;
use super::Queue;
use super::QueueContent;
use super::QueueOrigin;
use super::QueuePatience;
use super::ReplacementOperation;
use super::ThreadQueueRequestProcessor;
use super::model::QUEUE_FULL;
use super::model::SUBMISSION_IDS_INVALID;
use super::model::SUBMISSION_NOT_FOUND;
use super::parse_thread_id_for_request;
use super::queue_error;
use super::queue_input_sha256;
use super::replacement_operation_revision;
use super::require_queue_revision;
use super::storage::QueueAdmission;
use super::storage::QueueWrite;
use super::validate_queue_submission_content;
use super::validate_queue_submission_id;
use super::validate_queue_text_spans;
use codex_app_server_protocol_types::QueuedSubmission;
use codex_app_server_protocol_types::ThreadQueueAddParams;
use codex_app_server_protocol_types::ThreadQueueAddResponse;
use codex_app_server_protocol_types::ThreadQueueDeleteParams;
use codex_app_server_protocol_types::ThreadQueueDeleteResponse;
use codex_app_server_protocol_types::ThreadQueueReorderParams;
use codex_app_server_protocol_types::ThreadQueueReorderResponse;
use codex_app_server_protocol_types::ThreadQueueReplaceParams;
use codex_app_server_protocol_types::ThreadQueueReplaceResponse;
use codex_app_server_protocol_types::ThreadQueueReplaceStatusParams;
use codex_app_server_protocol_types::ThreadQueueReplaceStatusResponse;
use codex_app_server_protocol_types::ThreadQueueUpdateParams;
use codex_app_server_protocol_types::ThreadQueueUpdateResponse;
use crate::request_processors::AgentStatus;
use crate::request_processors::HashSet;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::ThreadId;
use crate::request_processors::TurnRequestProcessor;
use crate::request_processors::V2UserInput;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_params;
use crate::request_processors::invalid_request;
use codex_protocol::user_input::MAX_USER_ATTACHMENT_BYTES;
use std::fs::File;

const SUBMISSION_STARTING: &str =
    "queued submission is starting; input is still owned by the queue";
const IMAGE_NOT_REGULAR_FILE: &str = "queued image must be a regular file";

impl ThreadQueueRequestProcessor {
    pub(crate) async fn add(
        &self,
        params: ThreadQueueAddParams,
        origin: QueueOrigin,
    ) -> Result<(), JSONRPCErrorError> {
        TurnRequestProcessor::validate_queue_input(&params.input)?;
        TurnRequestProcessor::validate_queue_context(&params.additional_context)?;
        let id = parse_thread_id_for_request(&params.thread_id)?;
        let mut admission = self.lock_for_queue(id, QueuePatience::Request).await?;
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
                    return Err(invalid_params(QUEUE_FULL));
                }
                drop(admission);
                drop(queue);
                // A failed seal is retained until the locked duplicate check:
                // a winning retry still owns its original immutable snapshot.
                sealed = Some(seal_queue_input(params.input.clone()).await);
                admission = self.lock_for_queue(id, QueuePatience::Request).await?;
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
            .map_err(|error| crate::request_processors::turn_processor::uncertain_submission(queue_error(error), None))?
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
            // A lock-free list may see the commit immediately. Publish the
            // origin first; no kick can claim it before admission is released.
            self.insert_origin(id, queued_submission.id.clone(), origin.clone()).await;
            if let Err(error) = self.save_payload(id, &mut queue, QueueWrite::Input).await {
                self.remove_origin(id, &queued_submission.id);
                return Err(error.into());
            }
        }
        if let Some(observation) = queue.task_observations.get(&queued_submission.id) {
            crate::request_processors::turn_processor::observe_task_boundary(
                id,
                &queued_submission.id,
                None,
                "queue_accepted",
                observation.accepted_at_unix_ms,
                None,
            );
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
                input_sha256: queue_input_sha256(&params.input, None).map_err(queue_error)?,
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
        // The sender just sent this input. Repeating it only costs a second copy of its images.
        queued_submission.input = Vec::new();
        Ok(ThreadQueueReplaceResponse {
            queued_submission,
            pending_submissions_superseded: u8::from(changed),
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
            let admission = self.lock_for_queue(id, QueuePatience::Request).await?;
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
        let (guard, publication) = self.lock_for_queue(id, QueuePatience::Request).await?;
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
                let (mut submission, changed) =
                    Self::apply_update(&mut queue, params, target, execution_input?);
                if let Some(operation) = operation {
                    let operation_id = operation.id.clone();
                    queue.record_replacement(operation, &submission, changed)?;
                    // Only acknowledge what the bound request can replay after
                    // removal. The queue's own copy keeps its inherited context.
                    submission.additional_context = None;
                    processor
                        .save_payload(id, &mut queue, QueueWrite::Replacement { changed, operation_id })
                        .await?;
                } else if changed {
                    processor.save_payload(id, &mut queue, QueueWrite::Input).await?;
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
            let message = SUBMISSION_STARTING;
            return Err(match expected_revision {
                Some(_) => replace_error("submissionDispatchInProgress", message),
                None => invalid_request(message),
            });
        }
        let index = queue
            .submissions
            .iter()
            .position(|item| item.id == params.queued_submission_id)
            .ok_or_else(|| match expected_revision {
                Some(_) => replace_error(
                    "submissionNotPending",
                    "queued submission is no longer pending",
                ),
                None => invalid_params(SUBMISSION_NOT_FOUND),
            })?;
        if expected_revision.is_some_and(|expected| queue.revision != expected) {
            return Err(replace_error(
                "queueRevisionMismatch",
                "the queue changed; reload before replacing",
            ));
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
            additional_context: previous.additional_context.clone(),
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
        let ThreadQueueDeleteParams {
            thread_id,
            queued_submission_id,
            queued_submission_ids,
            expected_revision,
            wake_next,
        } = params;
        let id = parse_thread_id_for_request(&thread_id)?;
        // A list is a finished decision about the queue. One ID can also be the
        // first half of an edit or a transfer, which must not start the next entry.
        let wake_next = queued_submission_ids.is_some()
            || wake_next == Some(true) && expected_revision.is_some();
        let targets: Vec<String> = queued_submission_ids
            .into_iter()
            .flatten()
            .chain(queued_submission_id)
            .collect();
        if targets.is_empty() {
            return Err(invalid_params("queuedSubmissionId or queuedSubmissionIds is required"));
        }
        for target in &targets {
            validate_queue_submission_id(target)?;
        }
        let admission = self.lock_for_queue(id, QueuePatience::Request).await?;
        let processor = self.clone();
        // Recovery can commit too. Keep durable state, capability bookkeeping
        // and change publication together when the requesting connection closes.
        self.background_tasks
            .spawn(async move {
                processor.delete_owned(targets, expected_revision, wake_next, id, admission).await
            })
            .await
            .map_err(queue_error)?
    }

    async fn delete_owned(
        &self,
        targets: Vec<String>,
        expected_revision: Option<u64>,
        wake_next: bool,
        id: ThreadId,
        admission: QueueAdmission,
    ) -> Result<ThreadQueueDeleteResponse, JSONRPCErrorError> {
        let (deleted, revision) = self
            .mutate_locked(id, admission, None, wake_next, |queue| {
                require_queue_revision(queue, expected_revision)?;
                // Only an unguarded steer needs idempotent cleanup.
                // A guarded delete must actually remove the input before an
                // editor or transfer can take ownership of it.
                if expected_revision.is_none()
                    && let [target] = targets.as_slice()
                    && queue.accepted.iter().any(|receipt| {
                        receipt.0.steered
                            && receipt.0.steered_revision.is_none()
                            && receipt.0.queued_submission_id == *target
                    })
                {
                    return Ok((true, false));
                }
                if queue
                    .pending_start
                    .as_ref()
                    .is_some_and(|pending| targets.contains(&pending.submission_id))
                {
                    return Err(invalid_request(
                        SUBMISSION_STARTING,
                    ));
                }
                let before = queue.submissions.len();
                queue
                    .submissions
                    .retain(|item| !targets.contains(&item.id));
                let deleted = before != queue.submissions.len();
                Ok((deleted, deleted))
            })
            .await?;
        if revision.is_some() {
            for target in &targets {
                self.remove_origin(id, target);
            }
        }
        Ok(ThreadQueueDeleteResponse { deleted, revision })
    }

    pub(crate) async fn reorder(
        &self,
        params: ThreadQueueReorderParams,
    ) -> Result<ThreadQueueReorderResponse, JSONRPCErrorError> {
        let id = parse_thread_id_for_request(&params.thread_id)?;
        validate_queue_reorder_ids(&params.queued_submission_ids)?;
        let admission = self.lock_for_queue(id, QueuePatience::Request).await?;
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
            .mutate_locked(id, admission, None, /*wake_next*/ true, |queue| {
                require_queue_revision(queue, params.expected_revision)?;
                queue
                    .reorder(&params.queued_submission_ids)
                    .map(|changed| ((), changed))
            })
            .await?;
        Ok(ThreadQueueReorderResponse { revision })
    }
}

fn validate_queue_reorder_ids(ids: &[String]) -> Result<(), JSONRPCErrorError> {
    let mut seen = HashSet::new();
    for id in ids {
        validate_queue_submission_id(id)?;
        if !seen.insert(id) {
            return Err(invalid_params(
                SUBMISSION_IDS_INVALID,
            ));
        }
    }
    Ok(())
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
        let mut remaining = MAX_USER_ATTACHMENT_BYTES;
        for item in input {
            if let V2UserInput::LocalImage { path, detail } = item {
                if path.as_os_str().is_empty() {
                    return Err(invalid_params("queued image path must not be empty"));
                }
                if !std::fs::metadata(&path).map_err(queue_error)?.is_file() {
                    return Err(invalid_params(IMAGE_NOT_REGULAR_FILE));
                }
                let file = File::open(&path).map_err(queue_error)?;
                if !file.metadata().map_err(queue_error)?.is_file() {
                    return Err(invalid_params(IMAGE_NOT_REGULAR_FILE));
                }
                let mut bytes = Vec::new();
                file.take(remaining as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(queue_error)?;
                if bytes.len() > remaining {
                    return Err(invalid_params("queued images exceed the 32 MiB attachment limit"));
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
        Ok(sealed)
    })
    .await
    .map_err(queue_error)?
}
