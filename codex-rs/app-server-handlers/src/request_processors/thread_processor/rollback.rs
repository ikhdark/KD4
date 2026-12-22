//! Rollback admission transfers the response to the listener on successful core enqueue.

use super::ThreadRequestProcessor;
use crate::request_processors::ClientResponsePayload;
use crate::request_processors::ConnectionId;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::DeprecationNoticeNotification;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Op;
use crate::request_processors::Result;
use crate::request_processors::ServerNotification;
use crate::request_processors::ThreadRollbackParams;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::thread_access::load_thread;
use crate::request_processors::thread_access::submit_core_op;

const CODEX_TUI_CLIENT_NAME: &str = "codex-tui";
const THREAD_ROLLBACK_DEPRECATION_SUMMARY: &str =
    "thread/rollback is deprecated and will be removed soon";

impl ThreadRequestProcessor {
    pub(crate) async fn thread_rollback(
        &self,
        request_id: &ConnectionRequestId,
        params: ThreadRollbackParams,
        app_server_client_name: Option<&str>,
    ) -> Result<Option<ClientResponsePayload>, JSONRPCErrorError> {
        if app_server_client_name != Some(CODEX_TUI_CLIENT_NAME) {
            self.send_thread_rollback_deprecation_notice(request_id.connection_id)
                .await;
        }
        self.thread_rollback_start(request_id, params)
            .await
            .map(|()| None)
    }

    async fn send_thread_rollback_deprecation_notice(&self, connection_id: ConnectionId) {
        self.outgoing
            .send_server_notification_to_connections(
                &[connection_id],
                ServerNotification::DeprecationNotice(DeprecationNoticeNotification {
                    summary: THREAD_ROLLBACK_DEPRECATION_SUMMARY.to_string(),
                    details: None,
                }),
            )
            .await;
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

        if num_turns == 0 {
            return Err(invalid_request("numTurns must be >= 1"));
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
