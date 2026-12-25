//! Owns how a failed interaction is reported with its recovery handle.

use std::sync::Arc;

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::ExecCommandToolOutput;
use crate::tools::context::ToolOutput;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::unified_exec::failure_output::bounded_failure_read;
use crate::tools::handlers::unified_exec::failure_output::preserve_durability_failure_output;
use crate::tools::handlers::unified_exec::failure_output::retain_nested_failure_output;
use crate::tools::handlers::unified_exec::repair_notice::append_notice;
use crate::tools::handlers::unified_exec::search_diagnostics::attach_search_advisories;
use crate::unified_exec::UnifiedExecError;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_protocol::tool_failure::ToolOperationHandle;

use super::WriteStdinArgs;
use super::interaction_event::interaction_event;
use super::interaction_event::publish_interaction;
use super::interaction_event::unconfirmed_interaction_publication;
use super::retained_receipt::completed_process_output;
use super::retained_receipt::durable_evidence_note;

const RETRY_UNSENT_INPUT_ONLY: &str =
    "Only this unsent input can be retried on the same handle if stdin remains available. Do not relaunch the command.";
const COLLECT_EXISTING_OPERATION: &str =
    "Use the originating handle with empty chars to inspect/collect the existing operation; do not resend input or launch a replacement command. A retired handle is not proof of rollback.";

fn write_stdin_failed(err: impl std::fmt::Display) -> String {
    format!("write_stdin failed: {err}")
}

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
    let observed = bounded_failure_read(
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
        RETRY_UNSENT_INPUT_ONLY.into()
    } else {
        COLLECT_EXISTING_OPERATION.into()
    });
    FunctionCallError::structured(failure)
}

/// One poll or input after its dispatch loop ended.
pub(super) struct DispatchedInteraction<'a> {
    pub(super) session: &'a Arc<Session>,
    pub(super) turn: &'a TurnContext,
    pub(super) call_id: &'a str,
    pub(super) args: &'a WriteStdinArgs,
    pub(super) incarnation: uuid::Uuid,
    pub(super) launch_turn_id: Option<String>,
    pub(super) wait_for_output: bool,
    pub(super) passive_wait_started: std::time::Instant,
    /// Whether this call was meant to change the process's input.
    pub(super) input_operation: bool,
    pub(super) input_dispatched: bool,
    pub(super) quiet_on_success: bool,
    pub(super) failure_bound: Option<tokio::time::Instant>,
}

pub(super) enum InteractionOutcome {
    Response(Box<ExecCommandToolOutput>),
    /// The reply is complete; the process owner settles the rest.
    Finished(Box<dyn ToolOutput>),
}

pub(super) async fn settle_outcome(
    interaction: &DispatchedInteraction<'_>,
    response: Result<ExecCommandToolOutput, UnifiedExecError>,
) -> Result<InteractionOutcome, FunctionCallError> {
    let DispatchedInteraction { session, turn, args, incarnation, failure_bound, .. } = *interaction;
    let response = match (failure_bound, response) {
        (Some(bound), Err(UnifiedExecError::ProcessFailedWithOutput { output, .. })) => {
            return Ok(InteractionOutcome::Finished(failed_process_receipt(interaction, output, bound).await));
        }
        (bound, Err(UnifiedExecError::ToolHistoryPersistence {
            mut message, output, event_call_id, ..
        })) => {
            if let Some(event) = event_call_id.as_deref().and_then(|id| interaction_event(interaction, id, None))
                && !publish_interaction(session, bound, event).await
            {
                message.push('\n');
                message.push_str(unconfirmed_interaction_publication());
            }
            return Err(FunctionCallError::Fatal(
                preserve_durability_failure_output(
                    message, output, session, turn, bound.map(|_| interaction.call_id),
                )
                .await,
            ));
        }
        (_, response) => response,
    };
    let mut unreadable_history = None;
    let response = match response {
        Err(UnifiedExecError::UnknownProcessId { process_id })
            if args.intent().passive =>
        {
            match bounded_failure_read(
                failure_bound,
                session.retained_process_result_with_streams(process_id, incarnation, args.recover_streams),
            )
            .await
            {
                Ok(Ok(Some(result))) => return Ok(InteractionOutcome::Finished(completed_process_output(result, args))),
                Ok(Ok(None)) => {}
                Ok(Err(cause)) => unreadable_history = Some(cause),
                Err(_) => unreadable_history = Some("nested handback deadline; receipt availability is unknown".into()),
            }
            Err(UnifiedExecError::UnknownProcessId { process_id })
        }
        Err(UnifiedExecError::ProcessFailedWithOutput { output, .. }) => Ok(*output),
        other => other,
    };
    match response {
        Ok(response) => Ok(InteractionOutcome::Response(Box::new(response))),
        Err(err @ UnifiedExecError::StdinQueueTimeout) => {
            Err(stdin_failure(
                session,
                ToolFailureCode::RetryableFailure,
                write_stdin_failed(&err),
                args.session_id, incarnation, failure_bound,
            ).await)
        }
        Err(err @ (UnifiedExecError::StdinClosed
            | UnifiedExecError::StdinInputTooLarge { .. }
            | UnifiedExecError::StdinProcessExited { .. }
            | UnifiedExecError::StdinModeRefused { .. })) => {
            Err(stdin_failure(
                session,
                ToolFailureCode::InvalidInput,
                write_stdin_failed(&err),
                args.session_id, incarnation, failure_bound,
            ).await)
        }
        Err(err) => {
            let mut message = write_stdin_failed(&err);
            if let Some(cause) = &unreadable_history {
                message.push_str("; ");
                message.push_str(&durable_evidence_note(cause));
            }
            Err(stdin_failure(
                session,
                ToolFailureCode::UncertainEffects,
                message,
                args.session_id, incarnation, failure_bound,
            ).await)
        }
    }
}

async fn failed_process_receipt(
    interaction: &DispatchedInteraction<'_>,
    mut output: Box<ExecCommandToolOutput>,
    bound: tokio::time::Instant,
) -> Box<dyn ToolOutput> {
    let DispatchedInteraction { session, turn, args, incarnation, failure_bound, .. } = *interaction;
    // The manager returned the original observation, possibly
    // after acknowledging bytes. Its registered watcher owns
    // terminal ledger and cumulative artifact publication.
    output.quiet_on_success = interaction.quiet_on_success;
    if interaction.wait_for_output {
        output.wall_time = interaction.passive_wait_started.elapsed();
    }
    if output.process_id.is_none() {
        let _ = bounded_failure_read(Some(bound), async {
            if let Some(cwd) = session.services.command_execution
                .process_local_cwd(args.session_id, incarnation).await
            {
                attach_search_advisories(&mut output, &cwd, turn, /*workspace*/ None).await;
            }
        }).await;
    } else {
        output.raw_output_artifact.get_or_insert_with(|| {
            crate::tools::command_output_artifact::RawOutputArtifact::pending(
                turn.config.codex_home.as_path(), &session.thread_id.to_string(),
            )
        });
    }
    retain_nested_failure_output(&mut output, session, turn, interaction.call_id, false);
    if let Some(event) = interaction_event(interaction, &output.event_call_id, output.process_id)
        && !publish_interaction(session, failure_bound, event).await
    {
        append_notice(&mut output.repair_notice, "\n", unconfirmed_interaction_publication());
    }
    boxed_tool_output(*output)
}
