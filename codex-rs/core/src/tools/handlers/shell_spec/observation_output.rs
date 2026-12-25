//! Owns the schema of process status or event observations.

use std::collections::BTreeMap;

use codex_code_mode::command_outcome::ExecShutdownStatus;
use codex_tools::JsonSchema;
use serde_json::Value;
use serde_json::json;

use crate::tools::handlers::shell_spec::bounded_integer;
use crate::tools::handlers::shell_spec::output::nullable_enum;
use crate::unified_exec::ProcessEventFilter;
use crate::unified_exec::process_inventory::EventExitStatus;
use crate::unified_exec::process_inventory::MAX_OBSERVATION_ERROR_CHARS;
use crate::unified_exec::process_inventory::ObservationStatus;
use crate::unified_exec::process_inventory::ObservedStream;
use crate::unified_exec::process_inventory::OutputGapReason;
use crate::unified_exec::process_inventory::ProcessEventKind;
use crate::unified_exec::process_inventory::SubscriptionEnd;

const OBSERVED_BYTES_DESCRIPTION: &str =
    "Previously examined bytes, not consumed or acknowledged output.";
const OBSERVATION_INCARNATION_DESCRIPTION: &str = "Originating process creation identity.";
const OBSERVATION_EXIT_STATUS_DESCRIPTION: &str =
    "Confirmed process exit, subscription timeout, unavailable lifecycle ownership/evidence, or no exit observed before an event or turn handoff. Exit does not certify command success or output delivery.";

fn process_status_description() -> String {
    format!(
        "Read-only lifecycle snapshot, not output collection or a command completion receipt. \
         A session_id identifies the queried handle, not proof it remains controllable. \
         Unavailable means the owner no longer retains its observation; it must not be treated as exited. \
         Process error messages are capped at {MAX_OBSERVATION_ERROR_CHARS} characters."
    )
}

fn process_event_description() -> String {
    format!(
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
    )
}

pub(in crate::tools::handlers::shell_spec) fn process_output_cursor_schema() -> JsonSchema {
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
                        OBSERVED_BYTES_DESCRIPTION.into(),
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
                JsonSchema::string(Some(OBSERVATION_INCARNATION_DESCRIPTION.into())),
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

pub(in crate::tools::handlers::shell_spec) fn process_status_output_schema() -> Value {
    json!({
        "type":"object",
        "description":process_status_description(),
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

pub(in crate::tools::handlers::shell_spec) fn process_event_output_schema() -> Value {
    json!({
        "type":"object",
        "description":process_event_description(),
        "properties":{
            "session_id":{"type":"integer"}, "incarnation":{"type":"string"},
            "exit_status":{"enum":EventExitStatus::ALL, "description":OBSERVATION_EXIT_STATUS_DESCRIPTION},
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
