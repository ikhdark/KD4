//! Owns whether a process handle still names the live process it was issued for.

use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::tools::context::ToolOutput;

use super::WriteStdinArgs;
use super::retained_receipt::completed_process_output;
use super::retained_receipt::durable_evidence_note;

const PROCESS_HANDLE_STALE: &str =
    "process handle is stale or was never issued here. No process was polled, written, or terminated.";

/// A call that names only the session means the process that has the ID: this thread's
/// manager issues an ID once and never for a restored handle. A wrong identity stays refused.
pub(super) async fn fill_incarnation(session: &Session, args: &mut WriteStdinArgs) {
    if args.incarnation.is_none() {
        args.incarnation = session.services.unified_exec_manager.receipt_incarnation(args.session_id).await;
    }
}

pub(super) enum HandleAuthority {
    Live {
        incarnation: uuid::Uuid,
        launch_turn_id: Option<String>,
    },
    /// The process already finished; a poll reads its retained receipt.
    Finished(Box<dyn ToolOutput>),
}

pub(super) async fn authorize_handle(
    session: &Session,
    args: &WriteStdinArgs,
    failure_bound: Option<tokio::time::Instant>,
) -> Result<HandleAuthority, FunctionCallError> {
    // Capture the launch turn with the handle, before this interaction
    // can retire the process. A finished receipt cannot dispatch input.
    let identity = session
        .services
        .unified_exec_manager
        .process_identity(args.session_id)
        .await;
    let live_incarnation = identity.as_ref().map(|(incarnation, _)| *incarnation);
    let launch_turn_id = identity.and_then(|(_, turn_id)| turn_id);
    let mut durable_error = None;
    if live_incarnation.is_none()
        && args.intent().passive
        && let Some(incarnation) = args.incarnation
    {
        match session.retained_process_result_with_streams(args.session_id, incarnation).await {
            Ok(Some(result)) => return Ok(HandleAuthority::Finished(
                completed_process_output(session, result, args, failure_bound).await,
            )),
            Ok(None) => {}
            Err(cause) => durable_error = Some(cause),
        }
    }
    // A handle without its incarnation is readable history, not live authority.
    // IDs are not reused inside a manager; the creation token additionally
    // prevents persisted values from controlling another runtime's process.
    let incarnation = match args.incarnation {
        Some(incarnation) if live_incarnation == Some(incarnation) => incarnation,
        _ => {
            let mut message = PROCESS_HANDLE_STALE.to_string();
            if let Some(cause) = &durable_error {
                message.push(' ');
                message.push_str(&durable_evidence_note(cause));
            }
            return Err(FunctionCallError::structured(ToolFailure::no_effects(
                ToolFailureCode::StaleInput,
                message,
            )));
        }
    };
    Ok(HandleAuthority::Live { incarnation, launch_turn_id })
}
