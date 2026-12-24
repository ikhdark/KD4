use std::sync::Arc;

use crate::FunctionCallError;
use crate::session::turn_execution::SamplingToolOutcomeKind;
use crate::tools::context::boxed_tool_output;
use codex_protocol::protocol::Event;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_protocol::tool_failure::ToolOperationHandle;

use super::WriteStdinArgs;

pub(super) fn completed_process_output(
    mut result: serde_json::Value,
    args: &WriteStdinArgs,
) -> Box<dyn crate::tools::context::ToolOutput> {
    let executor_sandbox_denial = result
        .pointer("/tool_failure/details/permission_denial/source")
        .and_then(serde_json::Value::as_str)
        == Some("executor_sandbox");
    let success = if executor_sandbox_denial {
        result["success"] = false.into();
        Some(false)
    } else {
        result["success"].as_bool()
    };
    let retained_size = result["raw_output_artifact_bytes"].as_u64();
    let artifact_id = result["raw_output_artifact_id"].as_str().map(str::to_owned);
    if let (Some(bytes), Some(artifact_id)) = (retained_size, artifact_id) {
        if bytes > 0 {
            let cap = args.max_output_tokens.filter(|tokens| *tokens > 0)
                .map(|tokens| (tokens as u64).saturating_mul(4))
                .unwrap_or(4096)
                .min(bytes);
            let selector = serde_json::json!({"kind": "bytes", "start": 0, "end": cap});
            result["recovery_selector"] = selector.clone();
            result["recovery"] = serde_json::json!({"tool": "read_tool_output", "arguments": {
                "artifact_id": artifact_id, "selectors": [selector],
            }});
        }
        if args.quiet_on_success && success == Some(true) && result["exit_code"] == 0
            && result["output_drained"] == true && result["retained_artifact_complete"] == true
        {
            result["quiet_on_success_applied"] = true.into();
        }
    }
    // Exact stream recovery requires a stream-indexed owner receipt. A
    // historical result may contain only a mixed log or checkpoint metadata.
    if args.recover_streams && result["streams_complete"] != true {
        result["streams_complete"] = false.into();
        result["stream_recovery_status"] = "exact separate streams were not retained or have expired; the mixed log is not a substitute".into();
    }
    let facts = codex_code_mode::command_outcome::CommandOutcome::from_receipt(&result);
    let cancelled = facts.cancelled() && !facts.failure;
    let mut retained_signal = result.as_object_mut()
        .and_then(|result| result.remove("_sampling_request_signal"))
        .or_else(|| (success == Some(false)).then(|| serde_json::json!({
            "outcome": SamplingToolOutcomeKind::Failure.as_str(),
            "failure": {"fingerprint": "unified_exec.completed_process_recovery"}
        })));
    // Recovery can settle an outstanding launch by process ID. It must
    // never register the original validation as a newly executed check.
    if let Some(fields) = retained_signal.as_mut().and_then(serde_json::Value::as_object_mut) {
        fields.remove("command_validation");
    }
    if let Some(passed) = facts.validation_passed()
        && (success.is_some() || cancelled)
    {
        let signal = retained_signal.get_or_insert_with(|| serde_json::json!({}));
        // Even a zero root exit cannot turn a confirmed shutdown into a pass.
        if executor_sandbox_denial || cancelled || !signal["collected_command_passed"].is_boolean() {
            signal["collected_command_passed"] = serde_json::json!(passed);
        }
        if result["output_drained"] == false {
            signal["command_log_capture_incomplete"] = serde_json::json!(true);
        }
    }
    let output = if cancelled {
        codex_tools::JsonToolOutput::with_success(result, Some(true))
    } else if success.is_none() {
        // Checkpoint-only recovery proves exit, not success or failure.
        codex_tools::JsonToolOutput::skipped(result)
    } else {
        codex_tools::JsonToolOutput::with_success(result, success)
    }.with_code_mode_failure_as_data();
    match retained_signal {
        Some(signal) => boxed_tool_output(output.with_sampling_request_signal(signal)),
        None => boxed_tool_output(output),
    }
}


/// Unreadable durable terminal evidence is a different fact from an absent
/// receipt; failures that fall back to "unknown/stale" carry this note so the
/// caller can tell them apart.
pub(super) fn durable_evidence_note(cause: &str) -> String {
    format!("durable terminal evidence could not be read: {cause}")
}

/// Transfer the original publication, not the input operation. Dropping this
/// waiter cannot interrupt an accepted rollout write or replay stdin. The
/// session's commit barrier retains publication ahead of turn terminalization.
pub(super) async fn publish_interaction(
    session: &Arc<crate::session::Session>,
    bound: Option<tokio::time::Instant>,
    interaction: Event,
) -> bool {
    let Some(bound) = bound else {
        return session.send_event_raw_confirmed(interaction).await;
    };
    let commit = session.retain_tool_dispatch_commit();
    let tasks = session.terminal_tasks.clone();
    let session = Arc::clone(session);
    let publication = tasks.spawn(async move {
        let _commit = commit;
        session.send_event_raw_confirmed(interaction).await
    });
    matches!(tokio::time::timeout_at(bound, publication).await, Ok(Ok(true)))
}

pub(super) fn unconfirmed_interaction_publication() -> &'static str {
    "Terminal interaction event publication was not confirmed before handback. This says nothing about input delivery; do not resend input."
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
