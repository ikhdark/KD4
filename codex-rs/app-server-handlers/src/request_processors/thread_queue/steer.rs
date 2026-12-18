//! Transfer a queued submission to an active turn using its stable client message ID.

use super::PendingSteer;
use super::QueueContent;
use super::ThreadQueueRequestProcessor;
use super::parse_thread_id_for_request;
use super::queue_error;
use super::storage::QueueAdmission;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Result;
use crate::request_processors::ThreadId;
use crate::request_processors::TurnSteerParams;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use codex_app_server_protocol_types::QueuedSubmission;

impl ThreadQueueRequestProcessor {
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
}
