use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use codex_utils_output_truncation::adaptive_output_budget_description;
use serde_json::Number;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;

const SHELL_SCRIPT_DESCRIPTION: &str = "Explicit source for the selected shell (the session default when omitted), for pipelines, redirection, expansion, compound statements, or builtins. Use `program`/`args` for executables; never concatenate executable arguments into shell source.";
const EXECUTABLE_DESCRIPTION: &str = "Executable to launch directly through the existing process owner with `args`; shell builtins and Windows batch files require explicit shell source instead. Prefer this for executables. Normal approval and policy checks still apply.";
const ARGUMENTS_DESCRIPTION: &str = "Literal arguments for `program`, excluding the program name. Pass each argument separately without shell quoting; the process owner handles Windows argument serialization. Shell operators and expansions remain literal data unless a shell is explicitly invoked.";

const DEPENDENT_LAUNCH_GUIDANCE: &str = "For dependent launches, require successful prerequisite receipts (Code Mode: declare run_graph deps or check receipts before calling). A failed required patch, build or configuration change blocks its workload. Verify the selected entrypoint or executable contains the safeguard. Resolve explicit config path/home overrides and the selected process's effective environment before probing default homes. Model access, offline operation and disposable homes do not authorize provisioning or account, firewall, ACL, proxy or trust changes. If setup is prohibited, stop the dependent launch; do not change routes.";

fn shell_parameter() -> JsonSchema {
    JsonSchema::string(Some("Shell executable for this command only (pwsh.exe, powershell.exe, or cmd.exe, including an explicit path). Omit to use the session default. No session or machine configuration is changed. Invalid selections fail without falling back; not valid with program/args.".into()))
}

fn login_parameter(allow_login_shell: bool, allow_argv_false: bool) -> JsonSchema {
    let scope = if allow_argv_false {
        "With program/args, false is an accepted no-op; true requires a shell script."
    } else {
        "Shell-script startup semantics only; omit this field with program/args, including login=false."
    };
    JsonSchema::boolean(Some(format!(
        "{scope} PowerShell: true loads profiles; false adds -NoProfile. cmd.exe always uses /d /c (AutoRun disabled); login=true is unsupported. Defaults to {allow_login_shell}; true is allowed only when login shells are permitted. Final shell executable/startup_flags/profile_loading appear in environment_receipt."
    )))
}

fn bounded_integer(description: String, minimum: u64, maximum: u64) -> JsonSchema {
    JsonSchema {
        minimum: Some(Number::from(minimum)),
        maximum: Some(Number::from(maximum.min((1_u64 << 53) - 1))),
        ..JsonSchema::integer(Some(description))
    }
}

fn command_parameters_schema(
    properties: BTreeMap<String, JsonSchema>,
    script_field: &str,
) -> JsonSchema {
    // The runtime decoder (`CommandInvocation::from_parts`) infers the branch
    // from whichever command field is populated, so `kind` only ever restates
    // what the arguments already say. Advertising it made every call carry a
    // discriminator and a choice the caller does not need to make; the decoder
    // still accepts it from existing callers. Require a command field, and
    // leave conflicting combinations to the decoder's field-level messages.
    JsonSchema {
        any_of: Some(
            [script_field, "program", "script_body"]
                .into_iter()
                .map(|field| JsonSchema {
                    required: Some(vec![field.to_string()]),
                    ..JsonSchema::object(BTreeMap::new(), None, None)
                })
                .collect(),
        ),
        ..JsonSchema::object(properties, /*required*/ None, Some(false.into()))
    }
}

fn stall_timeout_schema() -> JsonSchema {
    bounded_integer(
        format!(
            "Maximum time without stdout or stderr before reporting the command as stalled and yielding its live session, including between polls. Silence never terminates the command. Defaults to {} ms; exec_command disables this default for recognized long-running validation, build, install, and discovery commands. Set zero to disable this observation.",
            crate::exec::DEFAULT_COMMAND_STALL_TIMEOUT_MS,
        ),
        0,
        u64::MAX,
    )
}

fn quiet_on_success_schema() -> JsonSchema {
    JsonSchema::boolean(Some(
        "Opt in to a compact, explicit success receipt only after exit code 0, complete capture and recoverable output. Defaults to false. Failures, signals, running/unknown outcomes and retention failures keep normal diagnostics. Applies to this call only; request it again on write_stdin when collecting a long-running command.".to_string(),
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandToolOptions {
    pub allow_login_shell: bool,
    pub exec_permission_approvals_enabled: bool,
}



pub(crate) fn create_exec_command_tool_for_policy(
    options: CommandToolOptions,
    include_environment_id: bool,
    include_shell_parameter: bool,
    allow_escalated_sandbox_permissions: bool,
) -> ToolSpec {
    let mut properties = BTreeMap::from([
        (
            "cmd".to_string(),
            JsonSchema::string(Some(SHELL_SCRIPT_DESCRIPTION.to_string())),
        ),
        (
            "program".to_string(),
            JsonSchema::string(Some(
                EXECUTABLE_DESCRIPTION.to_string(),
            )),
        ),
        (
            "args".to_string(),
            JsonSchema::array(
                JsonSchema::string(/*description*/ None),
                Some(ARGUMENTS_DESCRIPTION.to_string()),
            ),
        ),
        (
            "script_body".to_string(),
            JsonSchema::string(Some(
                "Explicit PowerShell source that Codex encodes at runtime. Prefer this for multiline PowerShell; use `program`/`args` for executables."
                    .to_string(),
            )),
        ),
        (
            "output_encoding".to_string(),
            JsonSchema::string_enum(
                vec!["windows-1252".into(), "utf-16le".into()],
                Some("Code Mode only: explicitly decode exact terminal stdout and stderr. Direct calls with this option are refused before launch. Requires complete non-PTY streams in this call. Raw output and artifacts are unchanged.".into()),
            ),
        ),
        (
            "env".to_string(),
            JsonSchema {
                description: Some("Environment overrides scoped to this command only; values are literal strings, never shell-expanded. Use with standalone program/args when shell assignments prevent command admission. Does not change the session or global environment.".to_string()),
                ..JsonSchema::object(BTreeMap::new(), None, Some(JsonSchema::string(None).into()))
            },
        ),
        (
            "workdir".to_string(),
            JsonSchema::string(Some(
                "Working directory; defaults to the session cwd, so omit it when working there."
                    .to_string(),
            )),
        ),
        (
            "tty".to_string(),
            JsonSchema::boolean(Some(
                "True allocates a PTY for the command; false or omitted uses plain pipes."
                    .to_string(),
            )),
        ),
        (
            "pipe_stdin".to_string(),
            JsonSchema::boolean(Some("Keep piped stdin open for write_stdin; requires tty=false. Defaults to false (immediate EOF). Finish input with write_stdin close_stdin=true, not a terminal control character.".into())),
        ),
        ("stall_timeout_ms".to_string(), stall_timeout_schema()),
        ("artifact_only_on_success".into(), JsonSchema::boolean(Some("Code Mode: omit inline streams only for completely retained terminal success. Otherwise return the ordinary receipt.".into()))),
        ("quiet_on_success".to_string(), quiet_on_success_schema()),
        (
            "yield_time_ms".to_string(),
            bounded_integer(
                format!("Wait before yielding output; inside `exec`, noninteractive commands default to {} ms so the host finishes them without model polling (a plain rg search returns its live handle and partial output after {} ms), so omit it unless the command must outlive the cell. To overlap it with other work, start it alongside the other calls with Promise.all in the same cell, and shorten the wait only when the command must outlive the cell. Otherwise defaults to 30000 ms for recognized validation, build, install, and discovery commands (including command chains), and 2000 ms for other commands ({} ms for interactive commands inside `exec`). Explicit values are clamped to 250-{} ms. On Windows, the first command in an environment may wait up to {} ms despite a shorter request, only while it has shown no output or is still printing; a command that finished, or went quiet after output, returns at the requested time. Nested calls may yield up to 2000 ms before their wrapper deadline to return a live session handle.", super::unified_exec::NESTED_NONINTERACTIVE_EXEC_YIELD_TIME_MS, super::unified_exec::NESTED_SEARCH_EXEC_YIELD_TIME_MS, super::unified_exec::NESTED_EXEC_YIELD_TIME_MS, crate::unified_exec::MAX_INITIAL_YIELD_TIME_MS, crate::unified_exec::WINDOWS_INITIAL_EXEC_YIELD_TIME_FLOOR_MS),
                crate::unified_exec::MIN_YIELD_TIME_MS,
                crate::unified_exec::MAX_INITIAL_YIELD_TIME_MS,
            ),
        ),
        (
            "max_output_tokens".to_string(),
            bounded_integer(
                "Display cap for this result; omit it unless deliberately shrinking a display. Inside exec each result is already bounded by the cell limit with envelope reserve, independently of earlier prints, and direct calls are capped at 10000 tokens. Zero returns only execution controls.".to_string(),
                0, usize::MAX as u64),
        ),
    ]);
    if include_shell_parameter {
        properties.insert("shell".to_string(), shell_parameter());
    }
    properties.insert(
        "login".to_string(),
        login_parameter(options.allow_login_shell, true),
    );
    if include_environment_id {
        properties.insert(
            "environment_id".to_string(),
            JsonSchema::string(Some(
                "Environment id from <environment_context>. Omit to use the primary environment."
                    .to_string(),
            )),
        );
    }
    properties.extend(create_approval_parameters(
        options.exec_permission_approvals_enabled,
        allow_escalated_sandbox_permissions,
    ));
    ToolSpec::Function(ResponsesApiTool {
        name: "exec_command".to_string(),
        description: format!(
            "Runs an executable through `program`/`args`, or explicit shell source through `cmd` or `script_body`, returning output or a session ID for ongoing interaction. Resume a returned session_id with write_stdin; do not restart the command while it is live or its effects are uncertain.\n\n{}\n\n{}\n\n{}",
            rg_search_admission_guidance(),
            filesystem_safety_guidance(),
            DEPENDENT_LAUNCH_GUIDANCE,
        ),
        strict: false,
        defer_loading: None,
        parameters: command_parameters_schema(properties, "cmd"),
        output_schema: Some(unified_exec_output_schema().into()),
    })
}

#[expect(
    clippy::expect_used,
    reason = "create_exec_command_tool_for_policy always constructs command properties containing cmd"
)]
pub(crate) fn create_foreign_shell_command_tool(
    options: CommandToolOptions,
    allow_escalated_sandbox_permissions: bool,
) -> ToolSpec {
    let ToolSpec::Function(mut tool) = create_exec_command_tool_for_policy(
        options,
        false,
        true,
        allow_escalated_sandbox_permissions,
    ) else {
        unreachable!("exec_command has a function schema")
    };
    tool.name = "shell_command".to_string();
    tool.description = tool.description.replace("`cmd`", "`command`");
    let mut properties = tool
        .parameters
        .properties
        .take()
        .expect("command properties");
    let command = properties.remove("cmd").expect("script command");
    properties.insert("command".to_string(), command);
    for property in properties.values_mut() {
        if let Some(description) = &mut property.description {
            *description = description.replace("`cmd`", "`command`");
        }
    }
    tool.parameters = command_parameters_schema(properties, "command");
    ToolSpec::Function(tool)
}

fn process_output_cursor_schema() -> JsonSchema {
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

pub(crate) fn create_write_stdin_tool_with_max_timeout(max_timeout_ms: u64) -> ToolSpec {
    let max_timeout_ms = max_timeout_ms.max(crate::unified_exec::MIN_EMPTY_YIELD_TIME_MS);
    let default_timeout_ms =
        crate::unified_exec::DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS.min(max_timeout_ms);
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
            JsonSchema::boolean(Some("Read the current owner's lifecycle snapshot or retained terminal evidence without collecting output, acknowledging bytes, advancing recovery/event cursors, or retiring the handle. Requires the originating incarnation. Expired owners reuse the original durable receipt and output reference, not a dead process handle. Omit input, termination, wait, output-budget and event_filter options. Returns running, exited, uncertain or unavailable; unavailable is not evidence of exit, and exited is not success or complete output delivery. This is not a command receipt for await_command; use ordinary write_stdin to collect output.".into())),
        ),
        (
            "event_filter".to_string(),
            JsonSchema { description: Some("Conditional process wait for readiness/error literals or exit. Observation-only: omit other controls/output budgets. Replays retained producer bytes unless after is supplied, then waits through irrelevant output until a match or terminal event. Empty contains subscribes only to the incarnation-bound lifecycle owner, without reading logs or advancing output_cursor. exit_status distinguishes confirmed exited, timed_out, unavailable exit ownership/evidence, and not_observed (a literal event without exit). Each call closes on return, deadline or cancellation; cancellation never terminates the process. Exit/failure are always included, even without a literal match.".into()), ..JsonSchema::object(BTreeMap::from([
                ("contains".into(), JsonSchema::array(JsonSchema::string(Some("Nonempty literal, at most 256 UTF-8 bytes. At most 16 literals; duplicates match once per call across selected streams. Empty array waits only for exit/failure.".into())), None)),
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
                    "Wait before yielding output. Non-empty writes default to 250 ms and cap at 30000 ms. Bounded empty polls default to {default_timeout_ms} ms and cap at {max_timeout_ms} ms; waits below 5000 ms are honored down to 250 ms only when new output is pending, otherwise a 5000 ms floor applies. Omitting this on an empty poll defaults to waiting for output or exit. A wait deadline does not terminate the process."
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
        description:
            "Writes characters to an existing unified exec session and returns recent output. Use only a session_id returned by exec_command or its shell_command compatibility route. Inspect session_capabilities first: send characters only with stdin=true, Ctrl-C by sending `chars: \"\\u0003\"` only when session_capabilities.interrupt=true, and empty input to poll with polling=true. `interrupt` is a returned capability, not an input parameter. Use terminate=true with empty chars to stop a process when session_capabilities.cancellation=true, including non-PTY Windows sessions. Stop when no session_id is returned. Poll again only for an identified pending transition; do not restart the command while it is live or its effects are uncertain."
                .to_string(),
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

fn process_status_output_schema() -> Value {
    json!({
        "type":"object",
        "description":"Read-only lifecycle snapshot, not output collection or a command completion receipt. A session_id identifies the queried handle, not proof it remains controllable. Unavailable means the owner no longer retains its observation; it must not be treated as exited. Process error messages are capped at 1024 characters.",
        "properties":{
            "status_only":{"const":true},
            "session_id":{"type":"integer"},
            "incarnation":{"type":"string"},
            "status":{"enum":["running","exited","uncertain","unavailable"]},
            "exit_code":{"type":["integer","null"]},
            "error":{"type":["string","null"],"maxLength":1024},
            "shutdown":{"enum":["cancellation_requested","shutdown_confirmed","shutdown_uncertain",null]},
            "shutdown_error":{"type":["string","null"]},
            "completion_provenance":{"type":"object","additionalProperties":true},
            "output_drained":{"type":["boolean","null"]},
            "output_reference":{"type":"object","additionalProperties":true}
        },
        "required":["status_only","session_id","incarnation","status","exit_code","error"],
        "additionalProperties":false
    })
}

fn process_event_output_schema() -> Value {
    json!({
        "type":"object",
        "description":"Read-only conditional observation, not command completion collection. Retained stdout/stderr are replayed unless event_filter.after is supplied, then only new bytes are examined. Reuse output_cursor as after to avoid old matches across waits; a split literal ending after the cursor still matches. No normal output is consumed. Exit/failure always end the wait, even without a match; a literal wait first drains output still open at exit, up to the timeout. history_complete=false means bytes a literal wait would examine were lost, or output was still open. At most 20 events and 16 literals (256 UTF-8 bytes each); failure messages cap at 1024 Unicode characters. Collect final output with ordinary write_stdin.",
        "properties":{
            "session_id":{"type":"integer"}, "incarnation":{"type":"string"},
            "exit_status":{"enum":["exited","timed_out","unavailable","not_observed"], "description":"Confirmed process exit, subscription timeout, unavailable lifecycle ownership/evidence, or a literal event without confirmed exit. Exit does not certify command success or output delivery."},
            "subscription_closed":{"const":true},
            "subscription_end":{"enum":["events","timeout"]},
            "history_complete":{"type":"boolean"},
            "completion_provenance":{"type":"object","additionalProperties":true},
            "output_drained":{"type":["boolean","null"]},
            "output_reference":{"type":"object","additionalProperties":true},
            "output_cursor":process_output_cursor_schema(),
            "events":{"type":"array","maxItems":20,"items":{
                "type":"object","properties":{
                    "kind":{"enum":["output_match","output_gap","exited","failed"]},
                    "stream":{"enum":["stdout","stderr","unknown"]},
                    "reason":{"enum":["output_unavailable","history_expired","history_unavailable"]},
                    "contains":{"type":"string"}, "exit_code":{"type":["integer","null"]},
                    "message":{"type":"string"}, "message_truncated":{"type":"boolean"}
                },"required":["kind"],"additionalProperties":false
            }}
        },
        "required":["session_id","incarnation","exit_status","subscription_closed","subscription_end","history_complete","output_cursor","events"],
        "additionalProperties":false
    })
}

pub(crate) fn create_shell_command_tool_for_policy(
    options: CommandToolOptions,
    allow_escalated_sandbox_permissions: bool,
) -> ToolSpec {
    let mut properties = BTreeMap::from([
        ("quiet_on_success".to_string(), quiet_on_success_schema()),
        (
            "command".to_string(),
            JsonSchema::string(Some(SHELL_SCRIPT_DESCRIPTION.to_string())),
        ),
        (
            "program".to_string(),
            JsonSchema::string(Some(
                EXECUTABLE_DESCRIPTION.to_string(),
            )),
        ),
        (
            "args".to_string(),
            JsonSchema::array(
                JsonSchema::string(/*description*/ None),
                Some(ARGUMENTS_DESCRIPTION.to_string()),
            ),
        ),
        (
            "script_body".to_string(),
            JsonSchema::string(Some(
                "Explicit PowerShell source that Codex encodes at runtime. Prefer this for multiline PowerShell; use `program`/`args` for executables."
                    .to_string(),
            )),
        ),
        (
            "workdir".to_string(),
            JsonSchema::string(Some(
                "Working directory; defaults to the session cwd, so omit it when working there.".to_string(),
            )),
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
        (
            "timeout_ms".to_string(),
            bounded_integer(
                "Maximum command runtime. Defaults to 300000 ms for recognized validation commands and 10000 ms otherwise. This is a hard deadline; use exec_command for resumable long-running work. Zero sets an immediate deadline; it does not disable the timeout.".to_string(),
                0,
                u64::MAX,
            ),
        ),
        (
            "stall_timeout_ms".to_string(),
            bounded_integer(
                format!(
                    "Maximum time without stdout or stderr before cancelling the command. Defaults to {} ms for ordinary commands; recognized validation commands disable this default. Set zero to disable this silence timeout; timeout_ms still applies. This native route does not return a resumable session; use exec_command for a non-terminating stall observation.",
                    crate::exec::DEFAULT_COMMAND_STALL_TIMEOUT_MS,
                ),
                0,
                u64::MAX,
            ),
        ),
    ]);
    properties.insert("shell".to_string(), shell_parameter());
    properties.insert(
        "login".to_string(),
        login_parameter(options.allow_login_shell, false),
    );
    properties.extend(create_approval_parameters(
        options.exec_permission_approvals_enabled,
        allow_escalated_sandbox_permissions,
    ));

    let description = format!(
        "Runs an executable through `program`/`args`, or explicit shell source through `command` or `script_body`, and returns its output. The native route returns text with command status and output, or structured validation evidence, without a resumable session_id. Use max_output_tokens to request a smaller output budget; larger requests are capped by policy. Use syntax supported by the selected shell for explicit shell source.\n\n{}\n\n{}",
        rg_search_admission_guidance(),
        filesystem_safety_guidance(),
    );

    ToolSpec::Function(ResponsesApiTool {
        name: "shell_command".to_string(),
        description,
        strict: false,
        defer_loading: None,
        parameters: command_parameters_schema(properties, "command"),
        output_schema: None,
    })
}

fn unified_exec_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "kind": {"enum": ["workspace_gate_timeout"]},
            "did_run": {
                "type": "boolean",
                "description": "False on a workspace admission refusal: the command was never started."
            },
            "error": {
                "type": ["string", "null"],
                "description": "Command failure, including watchdog or cleanup failure. Inspect execution_state and session_id; do not replay uncertain effects."
            },
            "stdout": {
                "type": "string",
                "description": "Exact UTF-8 stdout for this receipt's stream_ranges[0] when stream_chunks_complete is true. Earlier ranges are not repeated unless recover_streams is requested. Whole-command data only when streams_complete is true. Independent of display budget; both slices must fit 1 MiB."
            },
            "stderr": {
                "type": "string",
                "description": "Exact UTF-8 stderr for this receipt's stream_ranges[1] when stream_chunks_complete is true. Earlier ranges are not repeated unless recover_streams is requested. Whole-command data only when streams_complete is true."
            },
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
                "description": "Both exact UTF-8 slices for this receipt's stream_ranges are present as stdout/stderr. Earlier polls' ranges are not replayed unless recover_streams is requested. False for unavailable, merged, oversized or non-UTF-8 streams."
            },
            "streams_complete": {
                "type": "boolean",
                "description": "True only when both entire streams are available separately without loss, including pipe-backed exec-server commands. False means merged (for example PTY), partial, oversized, or non-UTF-8 streams; never parse output as a substitute for exact stdout."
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
                        "enum": ["cancellation_requested", "shutdown_confirmed", "shutdown_uncertain"],
                        "description": "Process-owner cancellation disposition, independent of root exit and descendant cleanup evidence. Uncertain/requested shutdown retains recovery custody."
                    },
                    "observation": {
                        "type": "object",
                        "properties": {
                            "silent_for_ms": {"type": "integer", "minimum": 0},
                            "reason": {"enum": ["no_output_observed"]},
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
                "enum": ["running", "exited", "unknown", "not_started"],
                "description": "Command process state, independent of the exec cell. Unknown means no live handle or terminal outcome is available; not_started confirms no command launched, including admission refusal or explicit compilation-evidence reuse."
            },
            "process_exited": { "type": "boolean" },
            "environment_receipt": {
                "type": "object",
                "description": "Redacted launch provenance: roots contain resolved_executable (actual created image in the selected environment, null when unavailable), executable_identity (resolution: created_process_image or unknown; kind: shell_launcher only for an observed owned shell, otherwise unknown; shim: unknown; underlying_program: null), instance_id/execution_id/os_pid and environment (cwd, selected_environment values/status, launcher_kind, shell). Direct launch mode does not establish program versus shim identity; shell payloads and shim targets are never inferred from command text. For shell launches, shell reports the prepared executable, startup_flags (no script payload), and profile_loading (enabled, not proof a profile existed). Includes a harness-added -NoProfile; absent after direct-executable lowering. Launch observations cover root creation only, not shell commands or descendant starts. The optional descendant_cleanup_observation=contained_windows_job_empty records native evidence that this root's no-breakaway Windows job was empty after termination; absence is unknown. It is not an OS-wide census. Dependencies are not captured; reproducibility is partial. Polls retain the original execution identity.",
                "additionalProperties": true
            },
            "search_no_match": { "type": "boolean" },
            "quiet_success": {
                "type": "boolean",
                "description": "True only when explicitly requested quiet-on-success presentation was applied; terminal success and complete retained output are established."
            },
            "output_complete": { "type": "boolean" },
            "output_reduced": { "type": "boolean" },
            "delivered_view_bytes": { "type": "integer", "minimum": 0, "description": "Verbatim UTF-8 bytes in this receipt's output view after CRLF normalization, excluding generated notices. Not retained or cumulative bytes, or proof of model consumption. Absent when not established." },
            "rendered_view_bytes": { "type": "integer", "minimum": 0, "description": "UTF-8 size of this receipt's output field including generated notices; independent of separate stream delivery." },
            "represented_producer_bytes": { "type": "integer", "minimum": 0, "description": "Unique original merged-output bytes represented in this receipt's output field, before CRLF normalization and excluding generated notices. Not the retained byte count or proof of model consumption. Absent when projection cannot be mapped exactly." },
            "produced_stdout_bytes": { "type": "integer", "minimum": 0, "description": "Total stdout bytes for the invocation when terminal separate pipes were captured exactly. Not a poll delta." },
            "original_token_count_is_approximate": { "type": "boolean" },
            "raw_output_artifact_retention_limit_hit": { "type": ["boolean", "null"], "description": "Null when a historical receipt does not establish capture-retention limits." },
            "raw_output_artifact_retention_limit_reason": { "type": "string" },
            "output_decoding_notice": { "type": "string" },
            "validation": {
                "type": "object",
                "properties": {
                    "covered_paths": { "type": "array", "items": { "type": "string" } },
                    "coverage_status": { "const": "unverified" }
                },
                "required": ["covered_paths", "coverage_status"],
                "additionalProperties": false
            },
            "pending_deferred_completions": {
                "type": "array", "items": { "type": "string" }
            },
            "session_id": {
                "type": "integer",
                "description": "Continuation handle for write_stdin. If execution_state is exited, use it to drain pending output; it does not mean the process is still running."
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
                "description": "Owner-thread-scoped persistent command log, independent of displayed output. capture_complete covers producer capture; missing_bytes is null when loss is unknown, never an inferred zero. retrieval_availability is point-in-time available, pending, unavailable or unknown. Execute recovery only in its owner thread; pending logs require the existing process handle, not another launch.",
                "properties": {
                    "owner_thread_id": {"type":["string","null"]},
                    "artifact_id": {"type":["string","null"]},
                    "capture_complete": {"type":"boolean"},
                    "retained_bytes": {"type":["integer","null"],"minimum":0},
                    "missing_bytes": {"type":["integer","null"],"minimum":0},
                    "missing_bytes_reason": {"type":"string"},
                    "retrieval_availability": {"enum":["available","pending","unavailable","unknown"]},
                    "recovery": {"type":"object","properties":{"tool":{"const":"read_tool_output"},"arguments":{"type":"object"}},"required":["tool","arguments"]}
                },
                "required":["owner_thread_id","artifact_id","capture_complete","retained_bytes","missing_bytes","retrieval_availability"],
                "additionalProperties":false
            },
            "recovery_selector": {
                "type": "object",
                "description": "First recovery range for compatibility; recovery.arguments.selectors includes every known omitted range in raw_output_artifact_id.",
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
            "recovery": {
                "type": "object",
                "description": "Ready-to-pass read_tool_output call covering every known omitted range; a running command's artifact is readable after it exits. Selection completeness does not imply full artifact delivery.",
                "properties": {"tool":{"const":"read_tool_output"}, "arguments":{"type":"object"}},
                "required": ["tool", "arguments"]
            },
            "recovery_scope": {
                "type": "string",
                "description": "retained_command_log means recovery selects the whole retained producer log because excerpt coordinates cannot be mapped exactly. It may include already displayed bytes; follow bounded recovery continuations. Capture completeness remains separate."
            },
            "completion_recovered": {"type":"boolean"},
            "polled_session_id": {"type":"integer", "description":"Historical process identity, not a live continuation handle."},
            "incarnation": {"type":"string", "description":"Creation identity bound to the retained process receipt."},
            "completion_provenance": {"type":"object", "description":"Original completion owner and call/execution or durable rollout coordinates. Historical evidence, not control authority.", "additionalProperties":true},
            "output_drained": {"type":["boolean","null"], "description":"Observed reader closure, separate from process exit, complete capture, and output delivery; null when not retained."},
            "validation_receipt_id": {"type":"string", "description":"Optional durable evidence ID minted by the original native owner from exact drained output. Eligible results include a successful native validation or the observed verdict from an eligible KDA scan. A KDA denial cannot close a passing validation requirement. The terminal launch or ordinary final collection can return this ID; live/partial, status-only, event, cancellation and compilation reuse receipts do not. Not a tool call ID."},
            "criterion_evidence": {"type":"object", "description":"Optional separate evidence reference for one matched agent-task attempt.", "additionalProperties":true},
            "compilation_evidence_reused": {"type":"boolean", "description":"No new process or passing execution receipt. Code Mode await_command returns this reuse receipt unchanged; original_evidence describes the earlier execution."},
            "status": {"const":"reused"},
            "dependency_coverage": {"const":"complete"},
            "original_evidence": {"type":"object", "description":"Original successful command call_id, exact command context and output_reference, unchanged by reuse.", "additionalProperties":true},
            "success": {
                "type": ["boolean", "null"],
                "description": "Present on a quiet-success or recovered terminal receipt; true only when terminal facts establish success. Null means unresolved, not failure or success."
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
                    "execution_state":{"const":"not_started"},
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
                    "kind": {"const": "workspace_gate_timeout"},
                    "did_run": {"const": false},
                    "execution_state": {"const": "not_started"},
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
                    "execution_state": {"const": "running"},
                    "process_exited": {"const": false},
                    "exit_code": {"type": "null"},
                    "output_complete": {"const": false}
                },
                "required": ["session_id"]
            },
            {
                "type": "object",
                "properties": {
                    "execution_state": {"const": "exited"},
                    "process_exited": {"const": true}
                }
            },
            {
                "type": "object",
                "properties": {
                    "execution_state": {"const": "unknown"},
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
    let mut schema = json!({
        "$ref": "#/$defs/ExecCommandResult",
        "$defs": {
            "ExecCommandResult": {
                "type": "object",
                "properties": {
                    "incarnation": {"type":"string"},
                    "output_reference": {"type":"object", "additionalProperties":true, "description":"Owned log: artifact_id, capture_complete, retained_bytes, missing_bytes, retrieval_availability. Exact field contract: resolve_tool(\"exec_command\").section(\"output_custody\")."},
                    "success": {"type":["boolean","null"], "description":"Retained terminal outcome; null remains unknown."},
                    "session_capabilities": {
                        "type": "object",
                        "description": "Live handle capabilities: stdin, polling, close_stdin, interrupt, cancellation, incarnation, shutdown.",
                        "additionalProperties": true
                    },
                    "output": {
                        "type": "string",
                        "description": "Combined display text; may be truncated."
                    },
                    // Bounded so the declaration reads `number`: BigInt only carries unsafe integers.
                    "exit_code": {
                        "type": ["integer", "null"],
                        "minimum": i32::MIN,
                        "maximum": u32::MAX,
                        "description": "Exit status; null while running or when unavailable."
                    },
                    "stdout": {
                        "type": "string",
                        "description": "Exact stdout. It can be a slice; streams_complete identifies whole-command streams."
                    },
                    "stderr": {
                        "type": "string",
                        "description": "Exact stderr. It can be a slice; streams_complete identifies whole-command streams."
                    },
                    "streams_complete": {"type": "boolean"},
                    "session_id": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": u32::MAX,
                        "description": "Present while the process runs, or after exit while output remains unread: pass the whole result to await_command, or use it with write_stdin."
                    },
                    "recovery": {
                        "type": "object",
                        "description": "Ready read_tool_output call for omitted output, present when output was truncated.",
                        "properties": {"tool": {"const": "read_tool_output"}, "arguments": {"type": "object"}},
                        "required": ["tool", "arguments"]
                    }
                },
                "required": ["output", "exit_code"]
            }
        }
    });
    // Share the authoritative lifecycle field schemas, not the full result union.
    let full = unified_exec_output_schema();
    for field in ["execution_state", "process_exited", "error", "output_drained", "delivered_view_bytes", "produced_stdout_bytes", "validation_receipt_id", "compilation_evidence_reused", "original_evidence"] {
        schema["$defs"]["ExecCommandResult"]["properties"][field] =
            full["properties"][field].clone();
    }
    schema
}

fn create_approval_parameters(
    _exec_permission_approvals_enabled: bool,
    allow_escalated_sandbox_permissions: bool,
) -> BTreeMap<String, JsonSchema> {
    // KD4 runs every command with full access, so per-command sandbox
    // overrides and additional-permission requests are not advertised. Legacy
    // values are still accepted by the argument decoders and ignored. Approval
    // hints remain when the active policy can prompt for a command.
    if !allow_escalated_sandbox_permissions {
        return BTreeMap::new();
    }
    BTreeMap::from([
        (
            "justification".to_string(),
            JsonSchema::string(Some(
                "Short user-facing approval question, shown only if this command requires approval."
                    .to_string(),
            )),
        ),
        (
            "prefix_rule".to_string(),
            JsonSchema::array(
                JsonSchema::string(/*description*/ None),
                Some(
                    r#"Reusable approval prefix proposed if this command requires approval; for example ["git", "pull"]."#
                        .to_string(),
                ),
            ),
        ),
    ])
}

fn windows_shell_guidance() -> &'static str {
    r#"Filesystem safety: keep destructive operations in one shell, resolve recursive delete or move targets inside the intended directory first, and avoid unresolved variables or globs.

Windows safety rules (apply when executing in a Windows environment, regardless of the host OS):
- PowerShell and cmd do not expand wildcard paths for native `rg`. Search a literal parent directory with `--glob` instead, for example `rg -n "default_prompt:" skills --glob "**/agents/openai.yaml"`.
- PowerShell `foreach` statements cannot feed a pipeline directly. Collect first: `$rows = foreach ($item in $items) { $item }; $rows | Out-String`.
- In a multi-step PowerShell script, a failed native command or non-terminating cmdlet error does not stop later steps, and a final zero exit does not prove earlier ones succeeded: use `-ErrorAction Stop` on required cmdlets and check `$LASTEXITCODE` before dependent steps. Guard genuinely optional paths explicitly rather than ignoring required failures. A single command needs no guard; exit_code reports it.
- For multiline Python or other interpreter code, pass it as one literal argument (`program` with `args:["-c", code]`), which needs no shell quoting. In shell source, prefer a literal PowerShell here-string piped to the selected interpreter's stdin over nested `-c` quoting. Keep diagnostic projections in named steps rather than deeply nested expressions.
- For deletes and moves prefer `Remove-Item` / `Move-Item` with `-LiteralPath`; do not hand PowerShell-enumerated paths to `cmd /c` or another shell.
- When using `Start-Process` to launch a background helper or service, pass `-WindowStyle Hidden` unless the user explicitly asked for a visible interactive window."#
}

/// Keep the platform-independent rule while omitting Windows-only instructions
/// when every selectable execution environment has a known POSIX cwd.
pub(crate) fn omit_windows_shell_guidance(spec: &mut ToolSpec) {
    if let ToolSpec::Function(tool) = spec
        && let Some((_, windows_rules)) = windows_shell_guidance().split_once("\n\nWindows safety rules")
    {
        tool.description = tool.description.replace(
            &format!("\n\nWindows safety rules{windows_rules}"),
            "",
        );
    }
}

fn filesystem_safety_guidance() -> &'static str {
    windows_shell_guidance()
}

/// Eager prompt projection of the exec_command contract. Every request repeats this text; the
/// registered description keeps the complete search, Windows and launch guidance, which
/// resolve_tool serves as sections.
pub(crate) fn eager_exec_command_description(windows_environment: bool) -> String {
    let windows = if windows_environment {
        "\nWindows: PowerShell and cmd do not expand wildcards for native `rg`, so use --glob. Use `-LiteralPath` for deletes and moves, and `Start-Process -WindowStyle Hidden` for background helpers. Pass multiline interpreter code as one literal argument: `program` with `args:[\"-c\", code]`. In a multi-step PowerShell script a failed native command does not stop later steps: check `$LASTEXITCODE` before dependent steps. A single command needs no guard; exit_code reports it."
    } else {
        ""
    };
    format!(
        "Runs an executable through `program`/`args`, or explicit shell source through `cmd` or `script_body`, and returns when it finishes; one that outlives its wait returns a live session_id, which can remain after process exit while output is unread. A silence observation can return earlier: ordinary commands default to 60000 ms without stdout/stderr; recognized validation commands disable that default. This observation does not terminate the process. Do not restart a command while it is live or its effects are uncertain.\nWith a live session_id: `await await_command(r)` collects it to completion. To interact with the same live handle, use `await tools.write_stdin({{session_id:r.session_id, incarnation:r.session_capabilities.incarnation, ...}})`: chars sends input, empty chars with yield_time_ms polls, terminate:true requests owned cancellation (shutdown_confirmed is the owner disposition, not proof of descendant cleanup; see write_stdin section `shutdown`), and event_filter:{{contains:[\"READY\"],timeout_ms:5000}} waits for a literal. In event_filter mode omit input, yield and output-budget options; inspect subscription_end, exit_status, events, history_complete and output_cursor, not output/exit_code. A subscription timeout does not settle the command. Collect final output with ordinary write_stdin. Stop ordinary polling when a result has no session_id.\nSearch: read a known path directly. Find unknown filenames with `rg --files <literal-root> --glob '<pattern>'`, then use the returned paths; `rg -l` lists matching files and scoped `rg -n` shows matches. rg skips hidden and ignored files unless told otherwise; exit 1 means no matches, 2 a failed search. Prefer read_file selectors over shell paging.\nFilesystem safety: keep destructive operations in one shell, resolve recursive delete or move targets inside the intended directory first, and avoid unresolved variables or globs.{windows}\n{DEPENDENT_LAUNCH_GUIDANCE}\nThis covers launches, polling, readiness, cancellation and resume with no contract lookup; for piped input launch with pipe_stdin:true and a short yield, send chars with stdin capability (use acknowledge_only:true if output requires EOF), then close separately with close_stdin:true and empty chars on the same close-capable handle (details: exec_command `piped_input`; write_stdin `stdin_acknowledgement` and `pipe_eof`). For exact stdout/stderr and completeness fields, ask either tool for `separate_streams`. For observation-only waits or status, see write_stdin sections `event_filter` / `event_result` and `status_only` / `status_result`; retained-output identity, capture and delivery: `resolve_tool(\"exec_command\").section(\"output_custody\")`. For tty, login and stall_timeout_ms use `section(\"arguments\")`."
    )
}

fn rg_search_admission_guidance() -> &'static str {
    r#"Search guidance:
- Read a supplied or already-known exact path directly; do not enumerate filenames merely to rediscover it. When the filename is unknown, first use `rg --files <literal-root> --glob '<pattern>'`, for example `rg --files codex-rs --glob '*remote*'`, then use the returned paths. Never pass guessed filenames or wildcard paths directly to `rg`.
- Use `rg -l` when only matching filenames are needed; use scoped `rg -n` when matching content is needed. `rg` skips hidden directories and ignored files by default, with or without matches; add `--hidden` when the scope can include dot-directories such as `.config` or `.github`.
- Keep separate searches and reads in separate tool calls, optionally batched; do not semicolon-chain `rg` searches and file reads into one shell call. Inspect each result: `rg` exit 0 means matches, 1 means no matches, and 2 means the search failed. Correct only the failed search; retain successful sibling results and do not rerun the batch.
- Prefer native `read_file` with batched selectors over `Get-Content | Select-Object` paging when available. Keep shell reads for required encoding, streaming, or transformations.
- Omit `max_output_tokens` unless deliberately requesting a smaller display; the host enforces output caps. When output is truncated, recover only missing evidence from the retained artifact."#
}
