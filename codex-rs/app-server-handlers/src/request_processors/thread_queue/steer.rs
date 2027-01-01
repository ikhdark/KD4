//! Transfer a selected queue entry to an active turn under queue admission.

use super::PendingSteer;
use super::QueueContent;
use super::ThreadQueueRequestProcessor;
use super::V2UserInput;
use super::model::SUBMISSION_NOT_FOUND;
use super::parse_thread_id_for_request;
use super::queue_error;
use super::require_queue_revision;
use super::storage::QueueAdmission;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::CodexThread;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::ThreadId;
use crate::request_processors::TurnRequestProcessor;
use crate::request_processors::TurnSteerParams;
use crate::request_processors::TurnSteerResponse;
use crate::request_processors::invalid_params;
use crate::request_processors::invalid_request;
use crate::request_processors::turn_processor::uncertain_submission;
use codex_app_server_protocol_types::QueuedSubmission;
use sha2::Digest as _;
use sha2::Sha256;

impl PendingSteer {
    pub(super) fn new(
        item: &QueuedSubmission,
        turn_id: &str,
        expected_revision: Option<u64>,
        metadata_sha256: Option<String>,
    ) -> Self {
        let (receipt_scope, client_user_message_id) = match &item.client_user_message_id {
            Some(client_id) => (turn_id.to_owned(), client_id.clone()),
            None => (
                CodexThread::UNKEYED_QUEUE_STEER_SCOPE.to_owned(),
                CodexThread::queued_steer_client_id(&item.id),
            ),
        };
        Self {
            submission_id: item.id.clone(),
            client_user_message_id,
            receipt_scope,
            expected_revision,
            fingerprint: None,
            metadata_sha256,
        }
    }
}

enum SteerTarget {
    Guarded { submission_id: String, revision: u64 },
    /// Found by the message ID the client gave the queued submission.
    ByMessage {
        item: QueueContent<QueuedSubmission>,
        execution_input: Option<QueueContent<Vec<V2UserInput>>>,
    },
}

impl ThreadQueueRequestProcessor {
    pub(crate) async fn steer(
        &self,
        request_id: &ConnectionRequestId,
        params: TurnSteerParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        match (&params.queued_submission_id, params.expected_revision) {
            (Some(submission_id), Some(revision)) => {
                super::validate_queue_submission_id(submission_id)?;
                let id = parse_thread_id_for_request(&params.thread_id)?;
                let target = SteerTarget::Guarded { submission_id: submission_id.clone(), revision };
                return self.steer_selected(request_id, params, id, target).await;
            }
            (None, None) => {}
            _ => return Err(invalid_params("queuedSubmissionId and expectedRevision must be supplied together")),
        }

        // Any other steer may still name a queued submission. A guarded transfer above
        // must never fall through to that path, even after deletion.
        // Clients send a message ID with every steer. Without a store this process never
        // listed a queued submission, so the text in the request goes to the turn.
        let (Ok(db), Ok(id), Some(client_id)) = (
            self.db(),
            parse_thread_id_for_request(&params.thread_id),
            params.client_user_message_id.as_deref(),
        ) else {
            return self.turn_processor.turn_steer(request_id, params).await;
        };
        // The Desktop references the queued submission by its stable client
        // message ID. Its active-turn projection can carry different context
        // bytes from the next-turn projection, so text is not the identity.
        if db.read_thread_queue(id).await.map_err(queue_error)?.is_none() {
            return self.turn_processor.turn_steer(request_id, params).await;
        }
        let snapshot = self.load_ready(id).await?;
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
        // A same-path local image edit can change only the sealed input.
        let target = SteerTarget::ByMessage {
            item: item.clone(),
            execution_input: snapshot.execution_inputs.get(&item.id).cloned(),
        };
        drop(snapshot);
        self.steer_selected(request_id, params, id, target).await
    }

    async fn steer_selected(
        &self,
        request_id: &ConnectionRequestId,
        params: TurnSteerParams,
        id: ThreadId,
        target: SteerTarget,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let turn_id = params.expected_turn_id.clone();
        let admission = self.lock_for_queue(id, super::QueuePatience::Request).await?;
        let processor = self.clone();
        let request_id = request_id.clone();
        self.background_tasks
            .spawn(async move {
                processor.steer_owned(&request_id, params, id, target, admission).await
            })
            .await
            .map_err(|error| uncertain_submission(queue_error(error), Some(&turn_id)))?
    }

    async fn steer_owned(
        &self,
        request_id: &ConnectionRequestId,
        mut params: TurnSteerParams,
        id: ThreadId,
        target: SteerTarget,
        (_guard, _publication): QueueAdmission,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        let mut queue = self.load(id).await?;
        self.recover(id, &mut queue).await?;
        // Only metadata is supplied by the caller rather than the selected
        // entry. Match core's order-independent map identity, including None.
        let metadata_sha256 = if params.expected_revision.is_some() {
            params.responsesapi_client_metadata.as_ref().map(|metadata| {
                let sorted = metadata.iter().collect::<std::collections::BTreeMap<_, _>>();
                serde_json::to_vec(&sorted).map(|bytes| hex::encode(Sha256::digest(bytes)))
            }).transpose().map_err(queue_error)?
        } else {
            None
        };
        let item = match target {
            SteerTarget::Guarded { submission_id, revision } => {
                // A retry may outlive the active turn and the sealed input.
                // Replay only the exact selection that transferred custody.
                if let Some(receipt) = queue.accepted.iter().find(|receipt| {
                    receipt.0.queued_submission_id == submission_id
                        && receipt.0.steered_revision == Some(revision)
                        && receipt.0.client_user_message_id == params.client_user_message_id
                        && receipt.0.turn_id == params.expected_turn_id
                }) {
                    if receipt.0.steer_metadata_sha256 != metadata_sha256 {
                        return Err(invalid_request("queued steering metadata differs from the accepted request"));
                    }
                    self.outgoing.record_request_turn_id(request_id, &params.expected_turn_id).await;
                    return Ok(Some(TurnSteerResponse { turn_id: params.expected_turn_id }.into()));
                }
                require_queue_revision(&queue, Some(revision))?;
                let item = queue.submissions.iter().find(|item| item.id == submission_id)
                    .ok_or_else(|| invalid_params(SUBMISSION_NOT_FOUND))?;
                if item.client_user_message_id != params.client_user_message_id {
                    return Err(invalid_params("queued submission clientUserMessageId mismatch"));
                }
                params.input = queue.execution_input(item)?;
                params.additional_context.clone_from(&item.additional_context);
                item.clone()
            }
            SteerTarget::ByMessage { item, execution_input } => {
                if queue.accepted.iter().any(|receipt| {
                    receipt.0.queued_submission_id == item.id
                        && receipt.0.steered
                        && receipt.0.turn_id == params.expected_turn_id
                }) {
                    return self.turn_processor.turn_steer(request_id, params).await;
                }
                if !queue.submissions.iter().any(|current| **current == *item)
                    || queue.execution_inputs.get(&item.id).map(|input| &**input)
                        != execution_input.as_deref()
                {
                    return Err(invalid_request("the queued submission changed; reload the queue"));
                }
                if item.client_user_message_id.is_none() {
                    return Err(invalid_params("queued steer is missing its client message ID"));
                }
                item
            }
        };
        if queue.pending_start.as_ref().is_some_and(|pending| pending.submission_id == item.id) {
            return Err(invalid_request("the queued submission already started; reload the queue"));
        }
        let turn_id = params.expected_turn_id.clone();
        let mut pending = PendingSteer::new(&item, &turn_id, params.expected_revision, metadata_sha256);
        let previous = self
            .db()?
            .input_receipt(id, "steer", &pending.receipt_scope, &pending.client_user_message_id)
            .await
            .map_err(queue_error)?;
        if previous.is_some() {
            // Let core check the fingerprint before permitting an existing
            // receipt to consume this queue entry.
            let result = self.turn_processor.turn_steer(request_id, params).await?;
            queue.pending_steer = Some(pending);
            self.settle_steer(id, &mut queue, Some(turn_id.clone())).await
                .map_err(|error| error.after_core_admission(&turn_id))?;
            return Ok(result);
        }
        // A direct steer could win a client key after our lookup. Recovery
        // must not release a different prompt to that racing receipt.
        if item.client_user_message_id.is_some() {
            pending.fingerprint = Some(TurnRequestProcessor::steer_receipt_fingerprint(&params)?);
        }
        queue.pending_steer = Some(pending);
        self.save(id, &mut queue).await?;
        let result = self.turn_processor.turn_steer(request_id, params).await;
        // Even if transport delivery fails, the independent queue owner must
        // resolve the claim using the core receipt, not submit the prompt again.
        let accepted = self.recover_steer(id, &mut queue, result.as_ref().err()).await
            .map_err(|error| error.after_core_admission(&turn_id))?;
        if result.is_ok() != accepted {
            let error = result.err().unwrap_or_else(|| invalid_request("queued steer receipt unavailable"));
            return Err(uncertain_submission(error, Some(&turn_id)));
        }
        result
    }
}
