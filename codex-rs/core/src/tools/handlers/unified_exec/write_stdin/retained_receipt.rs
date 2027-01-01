//! Owns presenting retained process evidence without implying End publication.

use crate::session::turn_execution::SamplingToolOutcomeKind;
use crate::tools::context::boxed_tool_output;
use crate::tools::handlers::unified_exec::write_stdin::WriteStdinArgs;

const INDEXED_STREAM_RECOVERY: &str = concat!(
    "No exact inline streams; try read_tool_output with :stdout or :stderr appended to raw_output_artifact_id. ",
    "Legacy, PTY or unindexed logs may provide only mixed output.",
);
const SEPARATE_STREAMS_NOT_RETAINED: &str =
    "exact separate streams were not retained or have expired; the mixed log is not a substitute";

pub(in crate::tools::handlers::unified_exec::write_stdin) fn completed_process_output(
    mut result: serde_json::Value,
    args: &WriteStdinArgs,
) -> Box<dyn crate::tools::context::ToolOutput> {
    let success = result["success"].as_bool();
    let facts = codex_code_mode::command_outcome::CommandOutcome::from_receipt(&result);
    let retained_size = result["raw_output_artifact_bytes"].as_u64();
    let artifact_id = result["raw_output_artifact_id"].as_str().map(str::to_owned);
    if let (Some(bytes), Some(artifact_id)) = (retained_size, artifact_id) {
        let reference = &result["output_reference"];
        let quiet = args.quiet_on_success
            && success == Some(true)
            && facts.validation_passed() == Some(true)
            && facts.drained == Some(true)
            && result["retained_artifact_complete"] == true
            && codex_code_mode::available_capture(reference)
            && reference["artifact_id"] == artifact_id
            && reference["retained_bytes"] == bytes;
        if quiet {
            result["quiet_on_success_applied"] = true.into();
        }
        if bytes > 0 {
            let end = if quiet {
                bytes
            } else {
                args.max_output_tokens.filter(|tokens| *tokens > 0)
                    .map(|tokens| (tokens as u64).saturating_mul(4))
                    .unwrap_or(4096)
                    .min(bytes)
            };
            let selector = serde_json::json!({"kind": "bytes", "start": 0, "end": end});
            result["recovery_selector"] = selector.clone();
            result["recovery"] = crate::tools::command_output_artifact::recovery_recipe(artifact_id, [selector]);
        }
    }
    // Exact stream recovery requires a stream-indexed owner receipt. A
    // historical result may contain only a mixed log or checkpoint metadata.
    if args.recover_streams && result["streams_complete"] != true {
        result["streams_complete"] = false.into();
        let status = if result["raw_output_artifact_id"].is_string() {
            INDEXED_STREAM_RECOVERY
        } else {
            SEPARATE_STREAMS_NOT_RETAINED
        };
        result["stream_recovery_status"] = status.into();
    }
    let cancelled = facts.cancelled() && !facts.failure;
    let mut retained_signal = result.as_object_mut()
        .and_then(|result| result.remove("_sampling_request_signal"))
        .or_else(|| (success == Some(false)).then(|| serde_json::json!({
            "outcome": SamplingToolOutcomeKind::Failure.as_str(),
            "failure": {"fingerprint": "unified_exec.completed_process_recovery"}
        })));
    if let Some(signal) = retained_signal.as_mut() {
        crate::tools::context::detach_checks(signal);
    }
    if let Some(passed) = facts.validation_passed()
        && (success.is_some() || cancelled)
    {
        let signal = retained_signal.get_or_insert_with(|| serde_json::json!({}));
        // Even a zero root exit cannot turn a confirmed shutdown into a pass.
        if cancelled || !signal["collected_command_passed"].is_boolean() {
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
pub(in crate::tools::handlers::unified_exec::write_stdin) fn durable_evidence_note(cause: &str) -> String {
    format!("durable terminal evidence could not be read: {cause}")
}
