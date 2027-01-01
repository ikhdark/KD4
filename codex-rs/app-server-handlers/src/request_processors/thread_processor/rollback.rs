//! Rollback admission transfers the response to the listener on successful core enqueue.

use super::ThreadRequestProcessor;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Op;
use crate::request_processors::Result;
use crate::request_processors::ThreadRollbackParams;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::thread_access::load_thread;
use crate::request_processors::thread_access::submit_core_op;

impl ThreadRequestProcessor {
    pub(crate) async fn thread_rollback(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadRollbackParams,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        self.thread_rollback_start(request_id, params)
            .await
            .map(|()| None)
    }

    async fn thread_rollback_start(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadRollbackParams,
    ) -> Result<(), JSONRPCErrorError> {
        let ThreadRollbackParams {
            thread_id,
            num_turns,
            expected_turn_id,
        } = params;

        if num_turns == Some(0) || num_turns.is_none() && expected_turn_id.is_none() {
            return Err(invalid_request("numTurns must be >= 1, or name the oldest turn to drop in expectedTurnId"));
        }

        let (thread_id, thread) = load_thread(&self.thread_manager, &thread_id).await?;

        let reservation = {
            let thread_state = self.thread_state_manager.thread_state(thread_id).await;
            thread_state
                .lock()
                .await
                .reserve_rollback(request_id.clone())
        };
        let Some(reservation) = reservation else {
            return Err(invalid_request(
                "rollback already in progress for this thread",
            ));
        };

        submit_core_op(
            &self.outgoing,
            request_id,
            thread.as_ref(),
            Op::ThreadRollback {
                num_turns,
                expected_turn_id,
            },
        )
        .await
        .map_err(|err| internal_error(format!("failed to start rollback: {err}")))?;
        // Core enqueue is the last suspension in submit_core_op. Transfer the
        // reservation to the rollback event owner in the same poll; cancelling
        // earlier instead invalidates it synchronously through the drop guard.
        reservation.disarm();
        Ok(())
    }
}
