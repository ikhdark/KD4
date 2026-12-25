//! Owns the status-only observation of a process.

use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::tools::context::ToolOutput;
use crate::tools::context::boxed_tool_output;
use crate::unified_exec::process_inventory::ObservationStatus;
use crate::unified_exec::process_inventory::observation_error;

use super::WriteStdinArgs;
use super::argument_refusal;
use super::retained_receipt::durable_evidence_note;

const STATUS_ONLY_IS_OBSERVATION_ONLY: &str =
    "status_only is observation-only; omit chars, terminate, close_stdin, wait_for_output, yield_time_ms, max_output_tokens and event_filter";

pub(super) async fn observe_status(
    session: &Session,
    args: &WriteStdinArgs,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    if args.has_interaction_options() || args.event_filter.is_some() {
        return Err(argument_refusal(STATUS_ONLY_IS_OBSERVATION_ONLY));
    }
    let incarnation = args.incarnation.ok_or_else(|| {
        FunctionCallError::structured(ToolFailure::no_effects(
            ToolFailureCode::StaleInput,
            "status_only requires incarnation from the originating session_capabilities",
        ))
    })?;
    let observed = session.services.unified_exec_manager
        .process_status(args.session_id, incarnation)
        .await;
    let needs_history = observed.as_ref().map_or(true, |(status, _)| {
        *status == ObservationStatus::Unavailable
    });
    let observed = observed.map(|(_, value)| value);
    let observed = if needs_history {
        match session.retained_process_result(args.session_id, incarnation).await {
            Ok(Some(receipt)) => {
                let facts = codex_code_mode::command_outcome::CommandOutcome::from_receipt(&receipt);
                Ok(serde_json::json!({
                    "status_only": true, "session_id": args.session_id, "incarnation": incarnation,
                    "status": ObservationStatus::retained(facts.exited, facts.shutdown),
                    "shutdown": facts.shutdown, "exit_code": receipt["exit_code"],
                    "error": receipt["error"].as_str().map(observation_error),
                    "completion_provenance": receipt["completion_provenance"],
                    "output_drained": receipt["output_drained"],
                    "output_reference": receipt["output_reference"],
                }))
            }
            Ok(None) => observed,
            // Unreadable evidence is not an absent receipt: keep the
            // owner's observation and say why history was not consulted.
            Err(cause) => match observed {
                Ok(mut value) => {
                    value["durable_evidence_error"] = cause.into();
                    Ok(value)
                }
                Err(message) => Err(format!("{message}; {}", durable_evidence_note(&cause))),
            },
        }
    } else { observed };
    let result = observed
        .map_err(|message| FunctionCallError::structured(ToolFailure::no_effects(
            ToolFailureCode::StaleInput, message,
        )))?;
    Ok(boxed_tool_output(codex_tools::JsonToolOutput::with_success(result, Some(true))))
}
