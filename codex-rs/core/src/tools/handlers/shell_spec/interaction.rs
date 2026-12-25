use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use codex_utils_output_truncation::adaptive_output_budget_description;
use serde_json::json;
use std::collections::BTreeMap;

use crate::unified_exec::ProcessEventFilter;

use super::DO_NOT_RESTART;
use super::bounded_integer;
use crate::tools::handlers::shell_spec::observation_output::process_event_output_schema;
use crate::tools::handlers::shell_spec::observation_output::process_output_cursor_schema;
use crate::tools::handlers::shell_spec::observation_output::process_status_output_schema;
use super::output::unified_exec_output_schema;
use super::quiet_on_success_schema;

pub(crate) fn create_write_stdin_tool_with_max_timeout(max_timeout_ms: u64) -> ToolSpec {
    let max_timeout_ms = max_timeout_ms.max(crate::unified_exec::MIN_EMPTY_YIELD_TIME_MS);
    let default_timeout_ms =
        crate::unified_exec::DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS.min(max_timeout_ms);
    let nested_timeout_ms = max_timeout_ms.min(
        crate::tools::code_mode::NESTED_DEFAULT_POLL.as_millis() as u64,
    );
    let properties = BTreeMap::from([
        ("quiet_on_success".to_string(), quiet_on_success_schema()),
        (
            "recover_streams".to_string(),
            JsonSchema::boolean(Some("For ordinary polling only, without input, close_stdin, terminate, quiet_on_success or observation-only modes. On a drained exit, recover exact UTF-8 stdout/stderr from the same owner's bounded snapshot, including earlier polls. Check streams_complete; unavailable for retained-history-only results, PTYs, gaps, or more than 1 MiB total. Recovery does not replay input, relaunch, or change this poll's combined display cursor.".into())),
        ),
        (
            "__codex_record_build_wait_timeout".to_string(),
            JsonSchema::boolean(Some("Internal Code Mode acknowledgement of an expired managed-build wait; not a process observation or input operation.".into())),
        ),
        (
            "status_only".to_string(),
            JsonSchema::boolean(Some("Read the current owner's lifecycle snapshot or retained terminal evidence without collecting output, acknowledging bytes, advancing recovery/event cursors, or retiring the handle. Requires the originating incarnation. Expired owners reuse the original durable receipt and output reference, not a dead process handle. Omit input, termination, wait, output-budget and event_filter options. Returns running, exited, uncertain or unavailable; unavailable is not evidence of exit, and exited is not success or complete output delivery. This is not a command receipt for await_command; use ordinary manage_process/interact to collect output.".into())),
        ),
        (
            "event_filter".to_string(),
            JsonSchema { description: Some("Conditional process wait for readiness/error literals or exit. Observation-only: omit other controls/output budgets. Replays retained producer bytes unless after is supplied, then waits through irrelevant output until a match or terminal event. Empty contains subscribes only to the incarnation-bound lifecycle owner, without reading logs or advancing output_cursor. exit_status distinguishes confirmed exited, timed_out, unavailable exit ownership/evidence, and not_observed (a literal event without exit). Each call closes on return, deadline or cancellation; cancellation never terminates the process. Exit/failure are always included, even without a literal match.".into()), ..JsonSchema::object(BTreeMap::from([
                ("contains".into(), JsonSchema::array(JsonSchema::string(Some(format!(
                    "Nonempty literal, at most {} UTF-8 bytes. \
                     At most {} literals; duplicates match once per call across selected streams. \
                     Empty array waits only for exit/failure.",
                    ProcessEventFilter::MAX_LITERAL_BYTES,
                    ProcessEventFilter::MAX_FILTERS,
                ))), None)),
                ("stream".into(), JsonSchema::string_enum(vec!["any".into(), "stdout".into(), "stderr".into()], Some("Default any. PTY output is stdout.".into()))),
                ("timeout_ms".into(), bounded_integer("Required subscription lifetime; nested Code Mode deadlines may shorten it. The first match, exit/failure, output gap, timeout or cancellation closes this call's subscription. Cancellation never terminates the process.".into(), 1, max_timeout_ms)),
                ("after".into(), JsonSchema { description: Some("Reuse the complete output_cursor unchanged. It binds observed (not consumed) positions to the process session/incarnation and each stream; unbound, foreign and swapped-stream cursors are rejected. Omit to replay retained output. Matches must end after the cursor; split literals still match. Unselected streams and exit-only waits keep their positions. Expired retention or lost lookbehind returns output_gap, never a clean skip. Runtime-only; ordinary collection remains independent.".into()), ..process_output_cursor_schema() }),
            ]), Some(vec!["contains".into(), "timeout_ms".into()]), Some(false.into())) },
        ),
        (
            "terminate".to_string(),
            JsonSchema::boolean(Some("True requests cancellation through the owner before collecting final output. Requires empty chars and session_capabilities.cancellation=true. Report owner shutdown, root exit and descendant cleanup separately. Neither shutdown_confirmed nor root exit alone proves descendant cleanup. A matched requested root's environment_receipt.roots[].descendant_cleanup_observation=contained_windows_job_empty confirms that no processes remained in its contained job; if absent, report descendant cleanup as unknown. Uncertain shutdown retains the original handle and diagnostics for recovery, not a replacement launch.".to_string())),
        ),
        (
            "close_stdin".to_string(),
            JsonSchema::boolean(Some("True closes piped stdin after previously accepted input, delivering real EOF. Idempotent; later writes fail. Requires empty chars and session_capabilities.close_stdin=true. Cannot combine with terminate, status_only, event_filter or wait_for_output=true. Terminal Ctrl-D is not pipe EOF.".into())),
        ),
        (
            "incarnation".to_string(),
            JsonSchema::string(Some("Exact creation identity from the originating session_capabilities.incarnation. Required with session_id for polling, input, and termination; legacy numeric-only handles are rejected.".into())),
        ),
        (
            "acknowledge_only".to_string(),
            JsonSchema::boolean(Some("For nonempty input to piped stdin, return after the write without waiting for child output. yield_time_ms still bounds delivery. This is not EOF, exit, or proof that the child consumed input; check the interaction error before closing stdin separately.".to_string())),
        ),
        (
            "wait_for_output".to_string(),
            JsonSchema::boolean(Some("With empty chars, wait until new output or process exit rather than returning empty periodic polls. Defaults to true when chars is empty, yield_time_ms is omitted, and terminate and close_stdin are false; false preserves bounded polling. Cancellation and new user input remain responsive. Code mode applies no default nested deadline for this passive wait; an explicit timeout_ms still bounds it.".to_string())),
        ),
        (
            "session_id".to_string(),
            bounded_integer(
                "Identifier of the running unified exec session.".to_string(),
                0,
                u32::MAX as u64,
            ),
        ),
        (
            "chars".to_string(),
            JsonSchema::string(Some(
                "Bytes to write to stdin. Defaults to empty, which polls without writing."
                    .to_string(),
            )),
        ),
        (
            "yield_time_ms".to_string(),
            bounded_integer(
                format!(
                    "Wait before yielding output. \
                     Non-empty writes default to {write_default} ms and cap at {input_cap} ms. \
                     Bounded empty polls default to {default_timeout_ms} ms directly or {nested_timeout_ms} ms in Code Mode and cap at {max_timeout_ms} ms, subject to any earlier nested deadline. \
                     Closing stdin is input, capped at {input_cap} ms; waits below {idle_floor} ms are honored down to {minimum} ms only when new output is pending, otherwise a {idle_floor} ms floor applies. \
                     Omitting this on an empty poll defaults to waiting for output or exit. \
                     A wait deadline does not terminate the process.",
                    write_default = super::super::unified_exec::DEFAULT_WRITE_STDIN_YIELD_TIME_MS,
                    input_cap = crate::unified_exec::MAX_YIELD_TIME_MS,
                    idle_floor = crate::unified_exec::MIN_EMPTY_YIELD_TIME_MS,
                    minimum = crate::unified_exec::MIN_YIELD_TIME_MS,
                ),
                crate::unified_exec::MIN_YIELD_TIME_MS,
                // The request is an upper bound, not permission to exceed the
                // owner's configured cap. Accept the standard helper budget;
                // the process manager still clamps it to max_timeout_ms.
                max_timeout_ms.max(crate::unified_exec::DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS),
            ),
        ),
        (
            "max_output_tokens".to_string(),
            bounded_integer(
                format!(
                    "Output token budget. {}; larger requests may be capped by policy. Zero requests a zero-token text budget; command lifecycle and recovery metadata are still returned.",
                    adaptive_output_budget_description()
                ),
                0,
                usize::MAX as u64,
            ),
        ),
    ]);

    ToolSpec::Function(ResponsesApiTool {
        name: "write_stdin".to_string(),
        description: format!(
            "Writes characters to an existing unified exec session and returns recent output. \
             Use only a session_id returned by exec_command. \
             Inspect session_capabilities first: send characters only with stdin=true, Ctrl-C by sending `chars: \"\\u0003\"` only when session_capabilities.interrupt=true, and empty input to poll with polling=true. \
             `interrupt` is a returned capability, not an input parameter. \
             Use terminate=true with empty chars to stop a process when session_capabilities.cancellation=true, including non-PTY Windows sessions. \
             Stop when no session_id is returned. \
             Poll again only for an identified pending transition; {DO_NOT_RESTART}"
        ),
        strict: false,
        defer_loading: None,
        parameters: JsonSchema::object(
            properties,
            Some(vec!["session_id".to_string(), "incarnation".to_string()]),
            Some(false.into()),
        ),
        output_schema: Some(json!({"anyOf":[
            unified_exec_output_schema(),
            process_event_output_schema(),
            process_status_output_schema(),
            {
                "type":"object",
                "properties":{
                    "status_only":{"const":true},
                    "build_wait_timeout_recorded":{"type":"boolean"}
                },
                "required":["status_only","build_wait_timeout_recorded"],
                "additionalProperties":false
            }
        ]}).into()),
    })
}
