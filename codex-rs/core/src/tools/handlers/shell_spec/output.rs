use codex_code_mode::command_outcome::{
    CommandResult, DependencyCoverage, ExecShutdownStatus, ExecutionState, RecoveryScope,
    ValidationReceiptStatus,
};
use codex_tools::JsonSchema;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;

use crate::tools::context::ExecObservationReason;
use crate::tools::parallel::WORKSPACE_GATE_TIMEOUT_KIND;
use crate::unified_exec::ProcessEventFilter;
use crate::unified_exec::process_inventory::{
    EventExitStatus, MAX_OBSERVATION_ERROR_CHARS, ObservationStatus, ObservedStream, OutputGapReason,
    ProcessEventKind, SubscriptionEnd,
};

use super::bounded_integer;

pub(super) fn process_output_cursor_schema() -> JsonSchema {
    let stream = |name: &str| {
        JsonSchema::object(
            BTreeMap::from([
                (
                    "stream".into(),
                    JsonSchema::string_enum(vec![name.into()], None),
                ),
                (
                    "observed_bytes".into(),
                    bounded_integer(
                        "Previously examined bytes, not consumed or acknowledged output.".into(),
                        0,
                        usize::MAX as u64,
                    ),
                ),
            ]),
            Some(vec!["stream".into(), "observed_bytes".into()]),
            Some(false.into()),
        )
    };
    JsonSchema::object(
        BTreeMap::from([
            (
                "kind".into(),
                JsonSchema::string_enum(vec!["observed".into()], None),
            ),
            (
                "session_id".into(),
                bounded_integer("Originating process handle.".into(), 0, u32::MAX as u64),
            ),
            (
                "incarnation".into(),
                JsonSchema::string(Some("Originating process creation identity.".into())),
            ),
            ("stdout".into(), stream("stdout")),
            ("stderr".into(), stream("stderr")),
        ]),
        Some(vec![
            "kind".into(),
            "session_id".into(),
            "incarnation".into(),
            "stdout".into(),
            "stderr".into(),
        ]),
        Some(false.into()),
    )
}

fn nullable_enum(values: &[impl serde::Serialize]) -> Value {
    Value::Array(values.iter().map(|value| json!(value)).chain([Value::Null]).collect())
}

pub(super) fn process_status_output_schema() -> Value {
    json!({
        "type":"object",
        "description":format!(
            "Read-only lifecycle snapshot, not output collection or a command completion receipt. \
             A session_id identifies the queried handle, not proof it remains controllable. \
             Unavailable means the owner no longer retains its observation; it must not be treated as exited. \
             Process error messages are capped at {MAX_OBSERVATION_ERROR_CHARS} characters."
        ),
        "properties":{
            "status_only":{"const":true},
            "session_id":{"type":"integer"},
            "incarnation":{"type":"string"},
            "status":{"enum":ObservationStatus::ALL},
            "exit_code":{"type":["integer","null"]},
            "error":{"type":["string","null"],"maxLength":MAX_OBSERVATION_ERROR_CHARS},
            "tool_failure":{"type":"object","additionalProperties":true},
            "durable_evidence_error":{"type":"string"},
            "shutdown":{"enum":nullable_enum(ExecShutdownStatus::ALL)},
            "shutdown_error":{"type":["string","null"]},
            "completion_provenance":{"type":"object","additionalProperties":true},
            "output_drained":{"type":["boolean","null"]},
            "output_reference":{"type":"object","additionalProperties":true}
        },
        "required":["status_only","session_id","incarnation","status","exit_code","error"],
        "additionalProperties":false
    })
}

pub(super) fn process_event_output_schema() -> Value {
    json!({
        "type":"object",
        "description":format!(
            "Read-only conditional observation, not command completion collection. \
             Retained stdout/stderr are replayed unless event_filter.after is supplied, then only new bytes are examined. \
             Reuse output_cursor as after to avoid old matches across waits; a split literal ending after the cursor still matches. \
             No normal output is consumed. \
             Exit/failure always end the wait, even without a match; a literal wait first drains output still open at exit, up to the timeout. history_complete=false means bytes a literal wait would examine were lost, or output was still open. \
             At most {} events and {} literals ({} UTF-8 bytes each); failure messages cap at {MAX_OBSERVATION_ERROR_CHARS} Unicode characters. \
             Collect final output with ordinary manage_process/interact.",
            ProcessEventFilter::MAX_EVENTS,
            ProcessEventFilter::MAX_FILTERS,
            ProcessEventFilter::MAX_LITERAL_BYTES,
        ),
        "properties":{
            "session_id":{"type":"integer"}, "incarnation":{"type":"string"},
            "exit_status":{"enum":EventExitStatus::ALL, "description":"Confirmed process exit, subscription timeout, unavailable lifecycle ownership/evidence, or no exit observed before an event or turn handoff. Exit does not certify command success or output delivery."},
            "subscription_closed":{"const":true},
            "subscription_end":{"enum":SubscriptionEnd::ALL},
            "history_complete":{"type":"boolean"},
            "durable_evidence_error":{"type":"string"},
            "completion_provenance":{"type":"object","additionalProperties":true},
            "output_drained":{"type":["boolean","null"]},
            "output_reference":{"type":"object","additionalProperties":true},
            "output_cursor":process_output_cursor_schema(),
            "events":{"type":"array","maxItems":ProcessEventFilter::MAX_EVENTS,"items":{
                "type":"object","properties":{
                    "kind":{"enum":ProcessEventKind::ALL},
                    "stream":{"enum":ObservedStream::ALL},
                    "reason":{"enum":OutputGapReason::ALL},
                    "contains":{"type":"string"}, "exit_code":{"type":["integer","null"]},
                    "message":{"type":"string"}, "message_truncated":{"type":"boolean"}
                },"required":["kind"],"additionalProperties":false
            }}
        },
        "required":["session_id","incarnation","exit_status","subscription_closed","subscription_end","history_complete","output_cursor","events"],
        "additionalProperties":false
    })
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
            "description": format!(
                "Exact {name} (UTF-8 unless output_encoding is supplied) for this receipt's stream_ranges[{index}] when stream_chunks_complete is true. \
                 Earlier ranges are not repeated unless recover_streams is requested. \
                 Whole-command data only when streams_complete is true.{budget}"
            )
        })
    };
    json!({
        "type": "object",
        "properties": {
            "kind": {"enum": [WORKSPACE_GATE_TIMEOUT_KIND]},
            "did_run": {
                "type": "boolean",
                "description": "False on a workspace admission refusal: the command was never started."
            },
            "error": {
                "type": ["string", "null"],
                "description": "Command failure, including watchdog or cleanup failure. Inspect execution_state and session_id; do not replay uncertain effects."
            },
            "tool_failure": {"type":"object","additionalProperties":true},
            "output_encoding": {"enum":super::ExecOutputEncoding::ALL, "description":"Requested separate-stream decoding. Ranges count original bytes, not decoded characters."},
            "stream_decode_error": {"type":"string"},
            "stream_recovery_status": {"type":"string"},
            "stdout": stream("stdout", 0, " Independent of display budget; both slices must fit 1 MiB."),
            "stderr": stream("stderr", 1, ""),
            "retained_output": {
                "type": "string",
                "description": "Complete process-owned combined UTF-8 transcript, at most 4096 bytes, supplied when an empty terminal drain would otherwise require another read. Separate from output and per-pipe deltas; never append it to those streams. Larger, incomplete, binary or quiet output keeps its existing recovery route."
            },
            "retained_output_complete": {
                "type": "boolean",
                "description": "True only with an exact, closed, complete retained_output transcript; does not establish command success or durable artifact retention."
            },
            "stream_ranges": {
                "type": "array", "minItems": 2, "maxItems": 2,
                "description": "Independent zero-based half-open producer byte ranges, stdout then stderr. Normally consumed deltas; recover_streams may project the whole closed snapshot. Coordinates count bytes, not text equality; gaps/reduced display remain recoverable from the complete retained log. Absent when attribution is unknown.",
                "items": {"type":"object", "properties":{"start":{"type":"integer","minimum":0},"end":{"type":"integer","minimum":0}},"required":["start","end"],"additionalProperties":false}
            },
            "stream_chunks_complete": {
                "type": "boolean",
                "description": "Both exact slices for this receipt's stream_ranges are present as stdout/stderr. Earlier polls' ranges are not replayed unless recover_streams is requested. False for unavailable, merged, oversized or undecodable streams."
            },
            "streams_complete": {
                "type": "boolean",
                "description": "True only when both entire streams are available separately without loss, including pipe-backed exec-server commands. False means merged (for example PTY), partial, oversized, or undecodable streams; never parse output as a substitute for exact stdout."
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
                        "description": "Process-owner cancellation disposition, independent of root exit and descendant cleanup evidence. Uncertain/requested shutdown retains recovery custody."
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
                "description": "Chunk identifier included when the response reports one."
            },
            "wall_time_seconds": {
                "type": "number",
                "description": "Diagnostic elapsed time; retained in session logs and omitted from script-visible results."
            },
            "exit_code": {
                "type": ["integer", "null"],
                "description": "Terminal exit code; null when still running or when the exit code is unavailable. Consult execution_state."
            },
            "execution_state": {
                "type": "string",
                "enum": ExecutionState::ALL,
                "description": "Command process state, independent of the exec cell. Unknown means no live handle or terminal outcome is available; not_started confirms no command launched, including admission refusal or explicit compilation-evidence reuse."
            },
            "process_exited": { "type": "boolean" },
            "environment_receipt": {
                "type": "object",
                "description": "Redacted launch provenance: roots contain resolved_executable (actual created image in the selected environment, null when unavailable), executable_identity (resolution: created_process_image or unknown; kind: shell_launcher only for an observed owned shell, otherwise unknown; shim: unknown; underlying_program: null), instance_id/execution_id/os_pid and environment (cwd, selected_environment values/status, launcher_kind, shell). Direct launch mode does not establish program versus shim identity; shell payloads and shim targets are never inferred from command text. For shell launches, shell reports the prepared executable, startup_flags (no script payload), and profile_loading (enabled, not proof a profile existed). Includes a harness-added -NoProfile; absent after direct-executable lowering. Launch observations cover root creation only, not shell commands or descendant starts. The optional descendant_cleanup_observation=contained_windows_job_empty records native evidence that this root's no-breakaway Windows job was empty after termination; absence is unknown. It is not an OS-wide census. Dependencies are not captured; reproducibility is partial. Polls retain the original execution identity.",
                "additionalProperties": true
            },
            "search_no_match": { "type": "boolean" },
            "outcome": {"enum":nullable_enum(CommandResult::ALL),
                "description":"Direct result with original exit code. Formatting check failures and partial paths are not successes; see mixed_search.missing_operands for identified gaps."},
            "mixed_search": {
                "type": "object",
                "description": "Incomplete direct rg search (exit 2). first_positive_record identifies the reported path, source line if numbered, and 1-based stdout line. This is output-shape attribution, not executable verification. missing_operands binds Windows errors to zero-based effective args indexes and 1-based stderr lines. Output is partial evidence only, not success or absence.",
                "additionalProperties": true
            },
            "quiet_success": {
                "type": "boolean",
                "description": "True only when explicitly requested quiet-on-success presentation was applied; terminal success and complete retained output are established."
            },
            "quiet_on_success_applied": {"type":"boolean", "description":"Quiet presentation on a recovered completion receipt."},
            "output_complete": { "type": "boolean" },
            "output_reduced": { "type": "boolean" },
            "delivered_view_bytes": { "type": "integer", "minimum": 0, "description": "Verbatim UTF-8 bytes in this receipt's output view after CRLF normalization, excluding generated notices. Not retained or cumulative bytes, or proof of model consumption. Absent when not established." },
            "rendered_view_bytes": { "type": "integer", "minimum": 0, "description": "UTF-8 size of this receipt's output field including generated notices; independent of separate stream delivery." },
            "represented_producer_bytes": { "type": "integer", "minimum": 0, "description": "Unique original merged-output bytes represented in this receipt's output field, before CRLF normalization and excluding generated notices. Not the retained byte count or proof of model consumption. Absent when projection cannot be mapped exactly." },
            "stream_digests": {
                "type": "object",
                "description": "Whole raw local pipes after exit and both EOFs, independent of display or retention.",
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
                "type":"object", "description":"Final direct-child Windows counters when observed; not descendants.",
                "properties": {
                    "cpu_time_ms":{"type":["integer","null"],"minimum":0},
                    "peak_working_set_bytes":{"type":["integer","null"],"minimum":0}
                }
            },
            "produced_stdout_bytes": { "type": "integer", "minimum": 0, "description": "Total stdout bytes for the invocation when terminal separate pipes were captured exactly. Not a poll delta." },
            "original_token_count_is_approximate": { "type": "boolean" },
            "raw_output_artifact_retention_limit_hit": { "type": ["boolean", "null"], "description": "Null when a historical receipt does not establish capture-retention limits." },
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
                "description": "Pass continuation.arguments unchanged to manage_process to poll or drain this handle.",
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
                "description": "Retired owner disposition, not a live capability or a passing validation."},
            "session_id": {
                "type": "integer",
                "description": "Continuation handle for manage_process/interact. If execution_state is exited, use it to drain pending output; it does not mean the process is still running."
            },
            "original_token_count": {
                "type": "integer",
                "description": "Approximate token count before output truncation."
            },
            "raw_output_artifact_id": {
                "type": "string",
                "description": "Opaque retained-output locator accepted verbatim as read_tool_output.artifact_id."
            },
            "raw_output_artifact_bytes": {
                "type": "integer",
                "description": "Cumulative bytes retained in the raw output artifact."
            },
            "output_reference": {
                "type": "object",
                "description": "Owner-thread-scoped persistent command log, independent of displayed output. capture_complete covers producer capture; missing_bytes is null when loss is unknown, never an inferred zero. retrieval_availability is point-in-time available, pending, unavailable or unknown. Recovery is available to the owner or an authorized ancestor specifying source_thread_id. A nested log recipe may select only the tail. Pending capture requires the existing process handle, not another launch.",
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
                "description": "First recovery range for compatibility; see recovery.arguments.selectors for the advertised ranges in raw_output_artifact_id.",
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
                "description": "Artifact persistence failure, when retention was unavailable."
            },
            "recovery": recovery_schema(Some(
                "Ready-to-pass read_tool_output call for omitted ranges or a retained-log fallback that may overlap displayed bytes. \
                 Read after capture finalizes, not merely after exit. \
                 Selection completeness does not imply full artifact delivery.",
            )),
            "recovery_scope": {
                "type": "string",
                "enum": RecoveryScope::ALL,
                "description": "display_gaps selects only omitted regions, not a whole log. retained_command_log means recovery selects the whole retained producer log because excerpt coordinates cannot be mapped exactly. It may include already displayed bytes; follow bounded recovery continuations. Capture completeness remains separate."
            },
            "completion_recovered": {"type":"boolean"},
            "polled_session_id": {"type":"integer", "description":"Historical process identity, not a live continuation handle."},
            "incarnation": {"type":"string", "description":"Creation identity bound to the retained process receipt."},
            "completion_provenance": {"type":"object", "description":"Original completion owner and call/execution or durable rollout coordinates. Historical evidence, not control authority.", "additionalProperties":true},
            "output_drained": {"type":["boolean","null"], "description":"Observed reader closure, separate from process exit, complete capture, and output delivery; null when not retained."},
            "validation_receipt_id": {"type":"string", "description":"Optional durable evidence ID minted by the original native owner for an eligible successful check with exact drained output, not proof of behavior. The terminal launch or ordinary final collection can return it; live/partial, status-only, event, cancellation and compilation reuse receipts do not. Not a tool call ID."},
            "criterion_evidence": {"type":"object", "description":"Optional separate evidence reference for one matched agent-task attempt.", "additionalProperties":true},
            "compilation_evidence_reused": {"type":"boolean", "description":"Retained reuse result, not a new process or passing execution receipt. original_evidence describes the earlier execution."},
            "status": {"const":ValidationReceiptStatus::Reused},
            "dependency_coverage": {"const":DependencyCoverage::Complete},
            "original_evidence": {"type":"object", "description":"Original successful command call_id, exact command context and output_reference, unchanged by reuse.", "additionalProperties":true},
            "success": {
                "type": ["boolean", "null"],
                "description": concat!(
                    "Terminal command outcome when known, including ordinary, quiet and recovered receipts. ",
                    "Absent or null means unresolved, not failure or success. ",
                    "A confirmed search miss can succeed with exit 1. ",
                    "Require exit_code 0 for a passing build."
                )
            },
            "terminal_facts_available": {
                "type": "boolean",
                "description": "Whether a recovered terminal receipt retains outcome details beyond its exit code."
            },
            "notice": {"type":"string"},
            "repair": {
                "type": "string",
                "description": "One pre-execution read-only equivalent repair applied to the command."
            },
            "output": {
                "type": "string",
                "description": "Command output text, possibly truncated."
            },
            "current_chunk_display_complete": {
                "type": "boolean",
                "description": "True when this poll's displayed output chunk was not reduced; the inverse of output_reduced."
            },
            "cumulative_streams_complete": {
                "type": "boolean",
                "description": "Same as streams_complete: the whole stdout and stderr are available exactly."
            },
            "retained_artifact_complete": {
                "type": "boolean",
                "description": "Present with raw_output_artifact_id; true only when the process exited and the artifact retains its complete output."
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
                    "holder_call_ids": {"type":"array", "items":{"type":"string"}, "description":"Bounded gate-holder sample at expiry."},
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
        "search_no_match", "outcome", "shutdown", "completion_recovered", "mixed_search", "pending_deferred_completions",
        "delivered_view_bytes", "produced_stdout_bytes", "process_resources", "validation_receipt_id",
        "compilation_evidence_reused", "original_evidence",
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
        ("output_reference", "Owned log: artifact_id, capture_complete, retained_bytes, missing_bytes, retrieval_availability. Exact field contract: resolve_tool(\"exec_command\").section(\"output_custody\")."),
        ("session_capabilities", "Live handle capabilities: stdin, polling, close_stdin, interrupt, cancellation, incarnation, shutdown."),
        ("output", "Combined display text; may be truncated."),
        ("exit_code", "Exit status; null while running or when unavailable."),
        ("session_id", "Present while the process runs, or after exit while output remains unread: pass the whole result to await_command, or use it with manage_process/interact."),
    ] {
        fields[name]["description"] = description.into();
    }
    for name in ["stdout", "stderr"] {
        fields[name]["description"] = format!(
            "Exact {name}. It can be a slice; streams_complete identifies whole-command streams."
        ).into();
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
