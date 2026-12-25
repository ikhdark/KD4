//! stdin_failure: how a failed interaction is reported with its recovery handle.

use crate::FunctionCallError;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_protocol::tool_failure::ToolOperationHandle;

pub(super) async fn stdin_failure(
    session: &crate::session::Session,
    code: ToolFailureCode,
    message: String,
    session_id: u32,
    incarnation: uuid::Uuid,
    bound: Option<tokio::time::Instant>,
) -> FunctionCallError {
    let mut failure = if code == ToolFailureCode::RetryableFailure {
        ToolFailure::no_effects(code, message)
    } else {
        ToolFailure::new(code, message)
    };
    if code == ToolFailureCode::InvalidInput {
        failure.effects = codex_protocol::tool_failure::ToolEffectsState::None;
    }
    let observed = super::super::bounded_failure_read(
        bound,
        session.services.unified_exec_manager.process_output_reference(session_id, incarnation),
    )
    .await;
    let mut reference = match observed {
        Ok(Some(reference)) => reference,
        Ok(None) => crate::tools::command_output_artifact::RawOutputArtifact::output_reference(None),
        Err(_) => {
            let mut reference = crate::tools::command_output_artifact::RawOutputArtifact::output_reference(None);
            reference["retrieval_availability"] = codex_tool_artifacts::RetrievalAvailability::Unknown.as_str().into();
            reference["observation_error"] = "process capture metadata was not observed before nested handback".into();
            reference
        }
    };
    reference["owner_thread_id"] = session.thread_id.to_string().into();
    failure.details = Some(serde_json::json!({"output_reference": reference}));
    failure.live_operations.push(ToolOperationHandle::process_collection(session_id, incarnation));
    failure.safe_next_actions.push(if failure.retry_safe {
        "Only this unsent input can be retried on the same handle if stdin remains available. Do not relaunch the command.".into()
    } else {
        "Use the originating handle with empty chars to inspect/collect the existing operation; do not resend input or launch a replacement command. A retired handle is not proof of rollback.".into()
    });
    FunctionCallError::structured(failure)
}
