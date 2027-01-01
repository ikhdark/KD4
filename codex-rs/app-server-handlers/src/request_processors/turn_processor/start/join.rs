//! Owns giving a start's message to the turn that is already running.

use crate::request_processors::CodexThread;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::Op;
use crate::request_processors::Result;
use crate::request_processors::SteerInputError;
use crate::request_processors::thread_access::submit_core_op;
use super::QueuedTurnStartError;
use super::uncertain_submission;
use super::super::TurnRequestProcessor;
use super::super::steer::steer_input_error;

impl TurnRequestProcessor {
    /// Adds the message of `start` to the running turn `turn_id`. Settings of
    /// the start apply from the next turn. `false` means that the turn took
    /// nothing because it ended, changed or is compacting.
    pub(super) async fn join_running_turn(
        &self,
        request_id: &ConnectionRequestId,
        thread: &CodexThread,
        turn_id: &str,
        client_user_message_id: Option<String>,
        start: &Op,
    ) -> Result<bool, QueuedTurnStartError> {
        let Op::UserInput { items, additional_context, responsesapi_client_metadata, thread_settings, .. } = start
        else {
            return Ok(false);
        };
        let accepted = thread
            .steer_input(
                items.clone(),
                additional_context.clone(),
                Some(turn_id),
                client_user_message_id,
                responsesapi_client_metadata.clone(),
            )
            .await;
        match accepted {
            Ok(_) => {}
            Err(
                SteerInputError::NoActiveTurn(_)
                | SteerInputError::ExpectedTurnMismatch { .. }
                | SteerInputError::ActiveTurnNotSteerable { .. },
            ) => return Ok(false),
            Err(error) => {
                let unknown = matches!(error, SteerInputError::ReceiptUnavailable { .. });
                let (error, _) = steer_input_error(error);
                return Err(if unknown {
                    QueuedTurnStartError::OutcomeUnknown(uncertain_submission(error, Some(turn_id)))
                } else {
                    QueuedTurnStartError::Refused(error)
                });
            }
        }
        if *thread_settings != codex_protocol::protocol::ThreadSettingsOverrides::default() {
            let settings = Op::ThreadSettings { thread_settings: thread_settings.clone() };
            if let Err(error) = submit_core_op(&self.outgoing, request_id, thread, settings).await {
                // The turn has the message. Its settings are not worth a second send.
                tracing::warn!(target: "codex_task_observation", %turn_id, %error,
                    "the settings of a message that joined a running turn were not applied");
            }
        }
        Ok(true)
    }
}
