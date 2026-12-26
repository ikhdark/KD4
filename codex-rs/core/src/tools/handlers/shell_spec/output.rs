//! The schema of a command result.

use codex_code_mode::command_outcome::{
    CommandResult, DependencyCoverage, ExecShutdownStatus, ExecutionState, RecoveryScope,
    ValidationReceiptStatus,
};
use serde_json::Value;
use serde_json::json;

use crate::tools::context::ExecObservationReason;
use crate::tools::parallel::WORKSPACE_GATE_TIMEOUT_KIND;

const EXEC_OUTPUT_DID_RUN_DESCRIPTION: &str =
    "False on a workspace admission refusal: the command was never started.";
const EXEC_OUTPUT_ERROR_DESCRIPTION: &str =
    "Command failure, including watchdog or cleanup failure. Inspect execution_state and session_id; do not replay uncertain effects.";
const EXEC_OUTPUT_ENCODING_DESCRIPTION: &str =
    "Requested separate-stream decoding. Ranges count original bytes, not decoded characters.";
const EXEC_OUTPUT_STREAM_BUDGET: &str =
    " Independent of display budget; both slices must fit 1 MiB.";
const EXEC_OUTPUT_RETAINED_OUTPUT_DESCRIPTION: &str =
    "Complete process-owned combined UTF-8 transcript, at most 4096 bytes, supplied when an empty terminal drain would otherwise require another read. Separate from output and per-pipe deltas; never append it to those streams. Larger, incomplete, binary or quiet output keeps its existing recovery route.";
const EXEC_OUTPUT_RETAINED_OUTPUT_COMPLETE_DESCRIPTION: &str =
    "True only with an exact, closed, complete retained_output transcript; does not establish command success or durable artifact retention.";
const EXEC_OUTPUT_STREAM_RANGES_DESCRIPTION: &str =
    "Independent zero-based half-open producer byte ranges, stdout then stderr. Normally consumed deltas; recover_streams may project the whole closed snapshot. Coordinates count bytes, not text equality; gaps/reduced display remain recoverable from the complete retained log. Absent when attribution is unknown.";
const EXEC_OUTPUT_STREAM_CHUNKS_COMPLETE_DESCRIPTION: &str =
    "Both exact slices for this receipt's stream_ranges are present as stdout/stderr. Earlier polls' ranges are not replayed unless recover_streams is requested. False for unavailable, merged, oversized or undecodable streams.";
const EXEC_OUTPUT_STREAMS_COMPLETE_DESCRIPTION: &str =
    "True only when both entire streams are available separately without loss, including pipe-backed exec-server commands. False means merged (for example PTY), partial, oversized, or undecodable streams; never parse output as a substitute for exact stdout.";
const EXEC_OUTPUT_LIVE_SHUTDOWN_DESCRIPTION: &str =
    "Process-owner cancellation disposition, independent of root exit and descendant cleanup evidence. Uncertain/requested shutdown retains recovery custody.";
const EXEC_OUTPUT_CHUNK_ID_DESCRIPTION: &str =
    "Chunk identifier included when the response reports one.";
const EXEC_OUTPUT_WALL_TIME_SECONDS_DESCRIPTION: &str =
    "Diagnostic elapsed time; retained in session logs and omitted from script-visible results.";
const EXEC_OUTPUT_EXIT_CODE_DESCRIPTION: &str =
    "Terminal exit code; null when still running or when the exit code is unavailable. Consult execution_state.";
const EXEC_OUTPUT_EXECUTION_STATE_DESCRIPTION: &str =
    "Command process state, independent of the exec cell. Unknown means no live handle or terminal outcome is available; not_started confirms no command launched, including admission refusal or explicit compilation-evidence reuse.";
const EXEC_OUTPUT_ENVIRONMENT_RECEIPT_DESCRIPTION: &str =
    "Redacted launch provenance: roots contain resolved_executable (actual created image in the selected environment, null when unavailable), executable_identity (resolution: created_process_image or unknown; kind: shell_launcher only for an observed owned shell, otherwise unknown; shim: unknown; underlying_program: null), instance_id/execution_id/os_pid and environment (cwd, selected_environment values/status, launcher_kind, shell). Direct launch mode does not establish program versus shim identity; shell payloads and shim targets are never inferred from command text. For shell launches, shell reports the prepared executable, startup_flags (no script payload), and profile_loading (enabled, not proof a profile existed). Includes a harness-added -NoProfile; absent after direct-executable lowering. Launch observations cover root creation only, not shell commands or descendant starts. The optional descendant_cleanup_observation=contained_windows_job_empty records native evidence that this root's no-breakaway Windows job was empty after termination; absence is unknown. It is not an OS-wide census. Dependencies are not captured; reproducibility is partial. Polls retain the original execution identity.";
const EXEC_OUTPUT_OUTCOME_DESCRIPTION: &str =
    "Direct result with original exit code. Formatting check failures and partial paths are not successes; see mixed_search.missing_operands for identified gaps.";
const EXEC_OUTPUT_MIXED_SEARCH_DESCRIPTION: &str =
    "Incomplete direct rg search (exit 2). first_positive_record identifies the reported path, source line if numbered, and 1-based stdout line. This is output-shape attribution, not executable verification. missing_operands binds Windows errors to zero-based effective args indexes and 1-based stderr lines. Output is partial evidence only, not success or absence.";
const EXEC_OUTPUT_QUIET_SUCCESS_DESCRIPTION: &str =
    "True only when explicitly requested quiet-on-success presentation was applied; terminal success and complete retained output are established.";
const EXEC_OUTPUT_QUIET_ON_SUCCESS_APPLIED_DESCRIPTION: &str =
    "Quiet presentation on a recovered completion receipt.";
const EXEC_OUTPUT_DELIVERED_VIEW_BYTES_DESCRIPTION: &str =
    "Verbatim UTF-8 bytes in this receipt's output view after CRLF normalization, excluding generated notices. Not retained or cumulative bytes, or proof of model consumption. Absent when not established.";
const EXEC_OUTPUT_RENDERED_VIEW_BYTES_DESCRIPTION: &str =
    "UTF-8 size of this receipt's output field including generated notices; independent of separate stream delivery.";
const EXEC_OUTPUT_REPRESENTED_PRODUCER_BYTES_DESCRIPTION: &str =
    "Unique original merged-output bytes represented in this receipt's output field, before CRLF normalization and excluding generated notices. Not the retained byte count or proof of model consumption. Absent when projection cannot be mapped exactly.";
const EXEC_OUTPUT_STREAM_DIGESTS_DESCRIPTION: &str =
    "Whole raw local pipes after exit and both EOFs, independent of display or retention.";
const EXEC_OUTPUT_PROCESS_RESOURCES_DESCRIPTION: &str =
    "Final direct-child Windows counters when observed; not descendants.";
const EXEC_OUTPUT_PRODUCED_STDOUT_BYTES_DESCRIPTION: &str =
    "Total stdout bytes for the invocation when terminal separate pipes were captured exactly. Not a poll delta.";
const EXEC_OUTPUT_RAW_OUTPUT_ARTIFACT_RETENTION_LIMIT_HIT_DESCRIPTION: &str =
    "Null when a historical receipt does not establish capture-retention limits.";
const EXEC_OUTPUT_CONTINUATION_DESCRIPTION: &str =
    "Pass continuation.arguments unchanged to manage_process to poll or drain this handle.";
const EXEC_OUTPUT_RETIRED_SHUTDOWN_DESCRIPTION: &str =
    "Retired owner disposition, not a live capability or a passing validation.";
const EXEC_OUTPUT_SESSION_ID_DESCRIPTION: &str =
    "Continuation handle for manage_process/interact. If execution_state is exited, use it to drain pending output; it does not mean the process is still running.";
const EXEC_OUTPUT_ORIGINAL_TOKEN_COUNT_DESCRIPTION: &str =
    "Approximate token count before output truncation.";
const EXEC_OUTPUT_RAW_OUTPUT_ARTIFACT_ID_DESCRIPTION: &str =
    "Opaque retained-output locator accepted verbatim as read_tool_output.artifact_id.";
const EXEC_OUTPUT_RAW_OUTPUT_ARTIFACT_BYTES_DESCRIPTION: &str =
    "Cumulative bytes retained in the raw output artifact.";
const EXEC_OUTPUT_REFERENCE_DESCRIPTION: &str =
    "Owner-thread-scoped persistent command log, independent of displayed output. capture_complete covers producer capture; missing_bytes is null when loss is unknown, never an inferred zero. retrieval_availability is point-in-time available, pending, unavailable or unknown. Recovery is available to the owner or an authorized ancestor specifying source_thread_id. A nested log recipe may select only the tail. Pending capture requires the existing process handle, not another launch.";
const EXEC_OUTPUT_RECOVERY_SELECTOR_DESCRIPTION: &str =
    "First recovery range for compatibility; see recovery.arguments.selectors for the advertised ranges in raw_output_artifact_id.";
const EXEC_OUTPUT_RAW_OUTPUT_ARTIFACT_ERROR_DESCRIPTION: &str =
    "Artifact persistence failure, when retention was unavailable.";
const EXEC_OUTPUT_RECOVERY_DESCRIPTION: &str = "Ready-to-pass read_tool_output call for omitted ranges or a retained-log fallback that may overlap displayed bytes. \
     Read after capture finalizes, not merely after exit. \
     Selection completeness does not imply full artifact delivery.";
const EXEC_OUTPUT_RECOVERY_SCOPE_DESCRIPTION: &str =
    "display_gaps selects only omitted regions, not a whole log. retained_command_log means recovery selects the whole retained producer log because excerpt coordinates cannot be mapped exactly. It may include already displayed bytes; follow bounded recovery continuations. Capture completeness remains separate.";
const EXEC_OUTPUT_POLLED_SESSION_ID_DESCRIPTION: &str =
    "Historical process identity, not a live continuation handle.";
const EXEC_OUTPUT_INCARNATION_DESCRIPTION: &str =
    "Creation identity bound to the retained process receipt.";
const EXEC_OUTPUT_COMPLETION_PROVENANCE_DESCRIPTION: &str =
    "Original completion owner and call/execution or durable rollout coordinates. end_publication distinguishes ordered append acceptance from End read back in history, pending, failure or unknown; append acceptance does not attest a flush or client delivery. Historical evidence, not control authority.";
const EXEC_OUTPUT_DRAINED_DESCRIPTION: &str =
    "Observed reader closure, separate from process exit, complete capture, and output delivery; null when not retained.";
const EXEC_OUTPUT_VALIDATION_RECEIPT_ID_DESCRIPTION: &str =
    "Optional durable evidence ID minted by the original native owner for an eligible successful check with exact drained output, not proof of behavior. The terminal launch or ordinary final collection can return it; live/partial, status-only, event, cancellation and compilation reuse receipts do not. Not a tool call ID.";
const EXEC_OUTPUT_CRITERION_EVIDENCE_DESCRIPTION: &str =
    "Optional separate evidence reference for one matched agent-task attempt.";
const EXEC_OUTPUT_COMPILATION_EVIDENCE_REUSED_DESCRIPTION: &str =
    "Retained reuse result, not a new process or passing execution receipt. original_evidence describes the earlier execution.";
const EXEC_OUTPUT_ORIGINAL_EVIDENCE_DESCRIPTION: &str =
    "Original successful command call_id, exact command context and output_reference, unchanged by reuse.";
const EXEC_OUTPUT_SUCCESS_DESCRIPTION: &str = concat!(
    "Terminal command outcome when known, including ordinary, quiet and recovered receipts. ",
    "Absent or null means unresolved, not failure or success. ",
    "A confirmed search miss can succeed with exit 1. ",
    "Require exit_code 0 for a passing build."
);
const EXEC_OUTPUT_TERMINAL_FACTS_AVAILABLE_DESCRIPTION: &str =
    "Whether a recovered terminal receipt retains outcome details beyond its exit code.";
const EXEC_OUTPUT_REPAIR_DESCRIPTION: &str =
    "One pre-execution read-only equivalent repair applied to the command.";
const EXEC_OUTPUT_TEXT_DESCRIPTION: &str = "Command output text, possibly truncated.";
const EXEC_OUTPUT_CURRENT_CHUNK_DISPLAY_COMPLETE_DESCRIPTION: &str =
    "True when this poll's displayed output chunk was not reduced; the inverse of output_reduced.";
const EXEC_OUTPUT_CUMULATIVE_STREAMS_COMPLETE_DESCRIPTION: &str =
    "Same as streams_complete: the whole stdout and stderr are available exactly.";
const EXEC_OUTPUT_RETAINED_ARTIFACT_COMPLETE_DESCRIPTION: &str =
    "Present with raw_output_artifact_id; true only when the process exited and the artifact retains its complete output.";
const EXEC_OUTPUT_HOLDER_CALL_IDS_DESCRIPTION: &str = "Bounded gate-holder sample at expiry.";
const EAGER_OUTPUT_REFERENCE_DESCRIPTION: &str =
    "Owned log: artifact_id, capture_complete, retained_bytes, missing_bytes, retrieval_availability. Exact field contract: resolve_tool(\"exec_command\").section(\"output_custody\").";
const EAGER_SESSION_CAPABILITIES_DESCRIPTION: &str =
    "Live handle capabilities: stdin, polling, close_stdin, interrupt, cancellation, incarnation, shutdown.";
const EAGER_OUTPUT_DESCRIPTION: &str = "Combined display text; may be truncated.";
const EAGER_EXIT_CODE_DESCRIPTION: &str = "Exit status; null while running or when unavailable.";
const EAGER_SESSION_ID_DESCRIPTION: &str =
    "Present while the process runs, or after exit while output remains unread. In Code Mode pass the whole result to await_command. For direct polling use the returned continuation.arguments with manage_process.";

fn stream_description(
    name: impl std::fmt::Display,
    index: impl std::fmt::Display,
    budget: impl std::fmt::Display,
) -> String {
    format!(
        "Exact {name} (UTF-8 unless output_encoding is supplied) for this receipt's stream_ranges[{index}] when stream_chunks_complete is true. \
         Earlier ranges are not repeated unless recover_streams is requested. \
         Whole-command data only when streams_complete is true.{budget}"
    )
}

fn eager_stream_description(name: impl std::fmt::Display) -> String {
    format!(
        "Exact {name}. It can be a slice; streams_complete identifies whole-command streams."
    )
}

pub(super) fn nullable_enum(values: &[impl serde::Serialize]) -> Value {
    Value::Array(values.iter().map(|value| json!(value)).chain([Value::Null]).collect())
}

fn recovery_schema(description: Option<&str>) -> Value {
    let mut schema = json!({"type": "object"});
    if let Some(description) = description {
        schema["description"] = description.into();
    }
    schema["properties"] = json!({"tool": {"const": "read_tool_output"}, "arguments": {"type": "object"}});
    schema["required"] = json!(["tool", "arguments"]);
    schema
}

pub(super) fn unified_exec_output_schema() -> Value {
    let stream = |name: &str, index: usize, budget: &str| {
        json!({
            "type": "string",
            "description": stream_description(name, index, budget)
        })
    };
    json!({
        "type": "object",
        "properties": {
            "kind": {"enum": [WORKSPACE_GATE_TIMEOUT_KIND]},
            "did_run": {
                "type": "boolean",
                "description": EXEC_OUTPUT_DID_RUN_DESCRIPTION
            },
            "error": {
                "type": ["string", "null"],
                "description": EXEC_OUTPUT_ERROR_DESCRIPTION
            },
            "tool_failure": {"type":"object","additionalProperties":true},
            "output_encoding": {"enum":super::ExecOutputEncoding::ALL, "description":EXEC_OUTPUT_ENCODING_DESCRIPTION},
            "stream_decode_error": {"type":"string"},
            "stream_recovery_status": {"type":"string"},
            "stdout": stream("stdout", 0, EXEC_OUTPUT_STREAM_BUDGET),
            "stderr": stream("stderr", 1, ""),
            "retained_output": {
                "type": "string",
                "description": EXEC_OUTPUT_RETAINED_OUTPUT_DESCRIPTION
            },
            "retained_output_complete": {
                "type": "boolean",
                "description": EXEC_OUTPUT_RETAINED_OUTPUT_COMPLETE_DESCRIPTION
            },
            "stream_ranges": {
                "type": "array", "minItems": 2, "maxItems": 2,
                "description": EXEC_OUTPUT_STREAM_RANGES_DESCRIPTION,
                "items": {"type":"object", "properties":{"start":{"type":"integer","minimum":0},"end":{"type":"integer","minimum":0}},"required":["start","end"],"additionalProperties":false}
            },
            "stream_chunks_complete": {
                "type": "boolean",
                "description": EXEC_OUTPUT_STREAM_CHUNKS_COMPLETE_DESCRIPTION
            },
            "streams_complete": {
                "type": "boolean",
                "description": EXEC_OUTPUT_STREAMS_COMPLETE_DESCRIPTION
            },
            "session_capabilities": {
                "type": "object",
                "properties": {
                    "incarnation": {"type":"string"},
                    "stdin": {"type": "boolean"},
                    "close_stdin": {"type": "boolean"},
                    "interrupt": {"type": "boolean"},
                    "cancellation": {"type": "boolean"},
                    "polling": {"type": "boolean"},
                    "shutdown": {
                        "enum": ExecShutdownStatus::ALL,
                        "description": EXEC_OUTPUT_LIVE_SHUTDOWN_DESCRIPTION
                    },
                    "observation": {
                        "type": "object",
                        "properties": {
                            "silent_for_ms": {"type": "integer", "minimum": 0},
                            "reason": {"enum": ExecObservationReason::ALL},
                            "process_exited": {"type": "boolean"},
                            "termination_requested": {"type": "boolean"}
                        },
                        "required": ["silent_for_ms", "reason", "process_exited", "termination_requested"],
                        "additionalProperties": false
                    }
                },
                "required": ["stdin", "close_stdin", "interrupt", "cancellation", "polling", "incarnation"],
                "additionalProperties": false
            },
            "chunk_id": {
                "type": "string",
                "description": EXEC_OUTPUT_CHUNK_ID_DESCRIPTION
            },
            "wall_time_seconds": {
                "type": "number",
                "description": EXEC_OUTPUT_WALL_TIME_SECONDS_DESCRIPTION
            },
            "exit_code": {
                "type": ["integer", "null"],
                "description": EXEC_OUTPUT_EXIT_CODE_DESCRIPTION
            },
            "execution_state": {
                "type": "string",
                "enum": ExecutionState::ALL,
                "description": EXEC_OUTPUT_EXECUTION_STATE_DESCRIPTION
            },
            "process_exited": { "type": "boolean" },
            "environment_receipt": {
                "type": "object",
                "description": EXEC_OUTPUT_ENVIRONMENT_RECEIPT_DESCRIPTION,
                "additionalProperties": true
            },
            "search_no_match": { "type": "boolean" },
            "outcome": {"enum":nullable_enum(CommandResult::ALL),
                "description":EXEC_OUTPUT_OUTCOME_DESCRIPTION},
            "mixed_search": {
                "type": "object",
                "description": EXEC_OUTPUT_MIXED_SEARCH_DESCRIPTION,
                "additionalProperties": true
            },
            "quiet_success": {
                "type": "boolean",
                "description": EXEC_OUTPUT_QUIET_SUCCESS_DESCRIPTION
            },
            "quiet_on_success_applied": {"type":"boolean", "description":EXEC_OUTPUT_QUIET_ON_SUCCESS_APPLIED_DESCRIPTION},
            "output_complete": { "type": "boolean" },
            "output_reduced": { "type": "boolean" },
            "delivered_view_bytes": { "type": "integer", "minimum": 0, "description": EXEC_OUTPUT_DELIVERED_VIEW_BYTES_DESCRIPTION },
            "rendered_view_bytes": { "type": "integer", "minimum": 0, "description": EXEC_OUTPUT_RENDERED_VIEW_BYTES_DESCRIPTION },
            "represented_producer_bytes": { "type": "integer", "minimum": 0, "description": EXEC_OUTPUT_REPRESENTED_PRODUCER_BYTES_DESCRIPTION },
            "stream_digests": {
                "type": "object",
                "description": EXEC_OUTPUT_STREAM_DIGESTS_DESCRIPTION,
                "properties": {
                    "stdout_sha256": {"type": "string", "pattern": "^[0-9a-f]{64}$"},
                    "stderr_sha256": {"type": "string", "pattern": "^[0-9a-f]{64}$"},
                    "stdout_bytes": {"type": "integer", "minimum": 0},
                    "stderr_bytes": {"type": "integer", "minimum": 0}
                },
                "required": ["stdout_sha256", "stderr_sha256", "stdout_bytes", "stderr_bytes"],
                "additionalProperties": false
            },
            "process_resources": {
                "type":"object", "description":EXEC_OUTPUT_PROCESS_RESOURCES_DESCRIPTION,
                "properties": {
                    "cpu_time_ms":{"type":["integer","null"],"minimum":0},
                    "peak_working_set_bytes":{"type":["integer","null"],"minimum":0}
                }
            },
            "produced_stdout_bytes": { "type": "integer", "minimum": 0, "description": EXEC_OUTPUT_PRODUCED_STDOUT_BYTES_DESCRIPTION },
            "original_token_count_is_approximate": { "type": "boolean" },
            "raw_output_artifact_retention_limit_hit": { "type": ["boolean", "null"], "description": EXEC_OUTPUT_RAW_OUTPUT_ARTIFACT_RETENTION_LIMIT_HIT_DESCRIPTION },
            "raw_output_artifact_retention_limit_reason": { "enum": nullable_enum(codex_tool_artifacts::RetentionLimitReason::ALL) },
            "output_decoding_notice": { "type": "string" },
            "validation": {
                "type": "object",
                "properties": {
                    "covered_paths": { "type": "array", "items": { "type": "string" } },
                    "coverage_status": { "const": codex_protocol::validation::ValidationTerminalStatus::Unverified }
                },
                "required": ["covered_paths", "coverage_status"],
                "additionalProperties": false
            },
            "pending_deferred_completions": {
                "type": "array", "items": { "type": "string" }
            },
            "continuation": {
                "type": "object",
                "description": EXEC_OUTPUT_CONTINUATION_DESCRIPTION,
                "properties": {
                    "tool": {"const": "manage_process"},
                    "arguments": {
                        "type": "object",
                        "properties": {
                            "operation": {"const": "interact"},
                            "arguments": {
                                "type": "object",
                                "properties": {
                                    "session_id": {"type": "integer", "minimum": 0, "maximum": u32::MAX},
                                    "incarnation": {"type": "string"},
                                    "chars": {"const": ""}
                                },
                                "required": ["session_id", "incarnation", "chars"],
                                "additionalProperties": false
                            }
                        },
                        "required": ["operation", "arguments"],
                        "additionalProperties": false
                    }
                },
                "required": ["tool", "arguments"],
                "additionalProperties": false
            },
            "shutdown": {"enum": nullable_enum(ExecShutdownStatus::ALL),
                "description": EXEC_OUTPUT_RETIRED_SHUTDOWN_DESCRIPTION},
            "session_id": {
                "type": "integer",
                "description": EXEC_OUTPUT_SESSION_ID_DESCRIPTION
            },
            "original_token_count": {
                "type": "integer",
                "description": EXEC_OUTPUT_ORIGINAL_TOKEN_COUNT_DESCRIPTION
            },
            "raw_output_artifact_id": {
                "type": "string",
                "description": EXEC_OUTPUT_RAW_OUTPUT_ARTIFACT_ID_DESCRIPTION
            },
            "raw_output_artifact_bytes": {
                "type": "integer",
                "description": EXEC_OUTPUT_RAW_OUTPUT_ARTIFACT_BYTES_DESCRIPTION
            },
            "output_reference": {
                "type": "object",
                "description": EXEC_OUTPUT_REFERENCE_DESCRIPTION,
                "properties": {
                    "owner_thread_id": {"type":["string","null"]},
                    "artifact_id": {"type":["string","null"]},
                    "capture_complete": {"type":"boolean"},
                    "retained_bytes": {"type":["integer","null"],"minimum":0},
                    "missing_bytes": {"type":["integer","null"],"minimum":0},
                    "missing_bytes_reason": {"type":"string"},
                    "retrieval_availability": {"enum":codex_tool_artifacts::RetrievalAvailability::ALL},
                    "recovery": recovery_schema(None)
                },
                "required":["owner_thread_id","artifact_id","capture_complete","retained_bytes","missing_bytes","retrieval_availability"],
                "additionalProperties":false
            },
            "recovery_selector": {
                "type": "object",
                "description": EXEC_OUTPUT_RECOVERY_SELECTOR_DESCRIPTION,
                "properties": {
                    "kind": {"type": "string", "enum": ["lines", "bytes"]},
                    "start": {"type": "integer", "minimum": 0},
                    "end": {"type": "integer", "minimum": 0}
                },
                "required": ["kind", "start", "end"],
                "additionalProperties": false
            },
            "raw_output_artifact_error": {
                "type": "string",
                "description": EXEC_OUTPUT_RAW_OUTPUT_ARTIFACT_ERROR_DESCRIPTION
            },
            "recovery": recovery_schema(Some(EXEC_OUTPUT_RECOVERY_DESCRIPTION)),
            "recovery_scope": {
                "type": "string",
                "enum": RecoveryScope::ALL,
                "description": EXEC_OUTPUT_RECOVERY_SCOPE_DESCRIPTION
            },
            "completion_recovered": {"type":"boolean"},
            "polled_session_id": {"type":"integer", "description":EXEC_OUTPUT_POLLED_SESSION_ID_DESCRIPTION},
            "incarnation": {"type":"string", "description":EXEC_OUTPUT_INCARNATION_DESCRIPTION},
            "completion_provenance": {"type":"object", "description":EXEC_OUTPUT_COMPLETION_PROVENANCE_DESCRIPTION, "additionalProperties":true},
            "output_drained": {"type":["boolean","null"], "description":EXEC_OUTPUT_DRAINED_DESCRIPTION},
            "validation_receipt_id": {"type":"string", "description":EXEC_OUTPUT_VALIDATION_RECEIPT_ID_DESCRIPTION},
            "criterion_evidence": {"type":"object", "description":EXEC_OUTPUT_CRITERION_EVIDENCE_DESCRIPTION, "additionalProperties":true},
            "compilation_evidence_reused": {"type":"boolean", "description":EXEC_OUTPUT_COMPILATION_EVIDENCE_REUSED_DESCRIPTION},
            "status": {"const":ValidationReceiptStatus::Reused},
            "dependency_coverage": {"const":DependencyCoverage::Complete},
            "original_evidence": {"type":"object", "description":EXEC_OUTPUT_ORIGINAL_EVIDENCE_DESCRIPTION, "additionalProperties":true},
            "success": {
                "type": ["boolean", "null"],
                "description": EXEC_OUTPUT_SUCCESS_DESCRIPTION
            },
            "terminal_facts_available": {
                "type": "boolean",
                "description": EXEC_OUTPUT_TERMINAL_FACTS_AVAILABLE_DESCRIPTION
            },
            "notice": {"type":"string"},
            "repair": {
                "type": "string",
                "description": EXEC_OUTPUT_REPAIR_DESCRIPTION
            },
            "output": {
                "type": "string",
                "description": EXEC_OUTPUT_TEXT_DESCRIPTION
            },
            "current_chunk_display_complete": {
                "type": "boolean",
                "description": EXEC_OUTPUT_CURRENT_CHUNK_DISPLAY_COMPLETE_DESCRIPTION
            },
            "cumulative_streams_complete": {
                "type": "boolean",
                "description": EXEC_OUTPUT_CUMULATIVE_STREAMS_COMPLETE_DESCRIPTION
            },
            "retained_artifact_complete": {
                "type": "boolean",
                "description": EXEC_OUTPUT_RETAINED_ARTIFACT_COMPLETE_DESCRIPTION
            }
        },
        "required": ["output", "execution_state", "process_exited", "exit_code", "output_complete", "output_reduced", "raw_output_artifact_retention_limit_hit"],
        "oneOf": [
            {
                "type":"object",
                "properties": {
                    "compilation_evidence_reused":{"const":true},
                    "execution_state":{"const": ExecutionState::NotStarted},
                    "did_run":{"const":false},
                    "process_exited":{"const":false},
                    "exit_code":{"type":"null"},
                    "output_complete":{"const":false}
                },
                "required":["compilation_evidence_reused","did_run","original_evidence","status","dependency_coverage"],
                "not":{"required":["session_id"]}
            },
            {
                "type": "object",
                "properties": {
                    "kind": {"const": WORKSPACE_GATE_TIMEOUT_KIND},
                    "did_run": {"const": false},
                    "wait_ms": {"type": "integer", "minimum": 0},
                    "holder_count": {"type": "integer", "minimum": 0},
                    "holder_call_ids": {"type":"array", "items":{"type":"string"}, "description":EXEC_OUTPUT_HOLDER_CALL_IDS_DESCRIPTION},
                    "execution_state": {"const": ExecutionState::NotStarted},
                    "process_exited": {"const": false},
                    "exit_code": {"type": "null"},
                    "output_complete": {"const": false}
                },
                "required": ["kind", "did_run"],
                "not": {"required": ["session_id"]}
            },
            {
                "type": "object",
                "properties": {
                    "execution_state": {"const": ExecutionState::Running},
                    "process_exited": {"const": false},
                    "exit_code": {"type": "null"},
                    "output_complete": {"const": false}
                },
                "required": ["session_id"]
            },
            {
                "type": "object",
                "properties": {
                    "execution_state": {"const": ExecutionState::Exited},
                    "process_exited": {"const": true}
                }
            },
            {
                "type": "object",
                "properties": {
                    "execution_state": {"const": ExecutionState::Unknown},
                    "process_exited": {"const": false},
                    "exit_code": {"type": "null"},
                    "output_complete": {"const": false}
                },
                "not": {"required": ["session_id"]}
            }
        ],
        "additionalProperties": false
    })
}

/// Eager code-mode projection of the command result fields cells commonly read.
/// The named shape replaces an `unknown` result in every exec prompt; the
/// registered specs keep the complete lifecycle contract above for resolve_tool.
pub(crate) fn unified_exec_eager_output_schema() -> Value {
    // One field definition per wire value. Only presentation and the bounded
    // TypeScript number hints differ; nested lifecycle unions remain deferred.
    let full = unified_exec_output_schema();
    let source = &full["properties"];
    let mut fields = serde_json::Map::new();
    for name in [
        "incarnation", "output_reference", "success", "session_capabilities",
        "output", "exit_code", "stdout", "stderr", "streams_complete", "session_id",
        "continuation", "recovery", "execution_state", "process_exited", "error", "output_drained",
        "search_no_match", "outcome", "shutdown", "completion_recovered", "pending_deferred_completions",
        "compilation_evidence_reused",
    ] {
        fields.insert(name.into(), source[name].clone());
    }
    for name in ["output_reference", "session_capabilities"] {
        let field = &mut fields[name];
        if let Some(shape) = field.as_object_mut() {
            shape.remove("properties");
            shape.remove("required");
        }
        field["additionalProperties"] = true.into();
    }
    for name in ["incarnation", "streams_complete"] {
        if let Some(shape) = fields[name].as_object_mut() {
            shape.remove("description");
        }
    }
    for (name, description) in [
        ("output_reference", EAGER_OUTPUT_REFERENCE_DESCRIPTION),
        ("session_capabilities", EAGER_SESSION_CAPABILITIES_DESCRIPTION),
        ("output", EAGER_OUTPUT_DESCRIPTION),
        ("exit_code", EAGER_EXIT_CODE_DESCRIPTION),
        ("session_id", EAGER_SESSION_ID_DESCRIPTION),
    ] {
        fields[name]["description"] = description.into();
    }
    for name in ["stdout", "stderr"] {
        fields[name]["description"] = eager_stream_description(name).into();
    }
    fields["exit_code"]["minimum"] = i32::MIN.into();
    fields["exit_code"]["maximum"] = u32::MAX.into();
    fields["session_id"]["minimum"] = 0.into();
    fields["session_id"]["maximum"] = u32::MAX.into();
    json!({
        "$ref": "#/$defs/ExecCommandResult",
        "$defs": {
            "ExecCommandResult": {
                "type": "object",
                "properties": fields,
                "required": ["output", "exit_code"]
            }
        }
    })
}
