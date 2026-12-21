use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use serde_json::Number;
use std::collections::BTreeMap;

mod interaction;
mod output;

pub(crate) use interaction::create_write_stdin_tool_with_max_timeout;
use output::unified_exec_output_schema;
pub(crate) use output::unified_exec_eager_output_schema;

use crate::tools::context::ExecOutputEncoding;
const SHELL_SCRIPT_DESCRIPTION: &str = "Explicit source for the environment's PowerShell 7 executable, for pipelines, redirection, expansion, compound statements, or builtins. Use `program`/`args` for executables; never concatenate executable arguments into shell source.";
const EXECUTABLE_DESCRIPTION: &str = "Executable to launch directly through the existing process owner with `args`; PowerShell cmdlets and Windows batch files require explicit PowerShell source instead. Prefer this for executables. Normal approval and policy checks still apply.";
const ARGUMENTS_DESCRIPTION: &str = "Literal arguments for `program`, excluding the program name. Pass each argument separately without shell quoting; the process owner handles Windows argument serialization. Shell operators and expansions remain literal data unless a shell is explicitly invoked.";

const COMMAND_LAUNCH: &str = "Runs an executable through `program`/`args`, or explicit PowerShell 7 source through `cmd` or `script_body`";
const DO_NOT_RESTART: &str = "do not restart the command while it is live or its effects are uncertain.";
const FILESYSTEM_SAFETY: &str = "Filesystem safety: keep destructive operations in one shell, resolve recursive delete or move targets inside the intended directory first, and avoid unresolved variables or globs.";
const WINDOWS_EXIT_STATUS: &str = "For a direct program launch, exit_code reports that executable's status; PowerShell reports the script's status.";

const DEPENDENT_LAUNCH_GUIDANCE: &str = "For dependent launches, require successful prerequisite receipts (Code Mode: declare run_graph deps or check receipts before calling). A failed required patch, build or configuration change blocks its workload. Verify the selected entrypoint or executable contains the safeguard. Resolve explicit config path/home overrides and the selected process's effective environment before probing default homes. Model access, offline operation and disposable homes do not authorize provisioning or account, firewall, ACL, proxy or trust changes. If setup is prohibited, stop the dependent launch; do not change routes.";

fn login_parameter(allow_login_shell: bool) -> JsonSchema {
    JsonSchema::boolean(Some(format!(
        "With program/args, false is an accepted no-op; true requires a shell script. PowerShell 7: true loads profiles; false adds -NoProfile. Defaults to {allow_login_shell}; true is allowed only when login shells are permitted. Final shell executable/startup_flags/profile_loading appear in environment_receipt."
    )))
}

fn bounded_integer(description: String, minimum: u64, maximum: u64) -> JsonSchema {
    JsonSchema {
        minimum: Some(Number::from(minimum)),
        maximum: Some(Number::from(maximum.min((1_u64 << 53) - 1))),
        ..JsonSchema::integer(Some(description))
    }
}

fn command_parameters_schema(properties: BTreeMap<String, JsonSchema>) -> JsonSchema {
    // The runtime decoder (`CommandInvocation::from_parts`) infers the branch
    // from whichever command field is populated, so `kind` only ever restates
    // what the arguments already say. Advertising it made every call carry a
    // discriminator and a choice the caller does not need to make; the decoder
    // still accepts it from existing callers. Require a command field, and
    // leave conflicting combinations to the decoder's field-level messages.
    JsonSchema {
        any_of: Some(
            ["cmd", "program", "script_body"]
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
        "Opt in to a compact, explicit success receipt only after exit code 0, complete capture and recoverable output. Defaults to false. Failures, signals, running/unknown outcomes and retention failures keep normal diagnostics. Applies to this call only; request it again on manage_process/interact when collecting a long-running command.".to_string(),
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandToolOptions {
    pub allow_login_shell: bool,
}



pub(crate) fn create_exec_command_tool_for_policy(
    options: CommandToolOptions,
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
                "Explicit PowerShell 7 source that Codex encodes at runtime, for multiline scripts or nested quoting. Use `program`/`args` for executables."
                    .to_string(),
            )),
        ),
        (
            "output_encoding".to_string(),
            JsonSchema::string_enum(
                ExecOutputEncoding::ALL.map(|encoding| serde_json::json!(encoding)).into(),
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
            JsonSchema::boolean(Some("Keep piped stdin open for manage_process/interact; requires tty=false. Defaults to false (immediate EOF). Finish input with manage_process/interact close_stdin=true, not a terminal control character.".into())),
        ),
        ("stall_timeout_ms".to_string(), stall_timeout_schema()),
        ("artifact_only_on_success".into(), JsonSchema::boolean(Some("Code Mode: omit inline streams only for completely retained terminal success. Otherwise return the ordinary receipt.".into()))),
        ("quiet_on_success".to_string(), quiet_on_success_schema()),
        (
            "yield_time_ms".to_string(),
            bounded_integer(
                format!(
                    "Wait before yielding output; inside `exec`, noninteractive commands default to {nested} ms so the host finishes them without model polling (a plain rg search returns its live handle and partial output after {search} ms), so omit it unless the command must outlive the cell. \
                     For independent non-writing commands, use Promise.allSettled in the same cell to overlap work and preserve each outcome. \
                     Shorten the wait only when the command must outlive the cell. \
                     Otherwise defaults to {validation} ms for recognized validation, build, install, and discovery commands (including command chains), and {ordinary} ms for other commands ({interactive} ms for interactive commands inside `exec`). \
                     Explicit values are clamped to {minimum}-{maximum} ms. \
                     On Windows, the session's first command may wait up to {windows_floor} ms despite a shorter request, only while it has shown no output or is still printing; a command that finished, or went quiet after output, returns at the requested time. \
                     Nested calls may yield up to {margin} ms before their wrapper deadline to return a live session handle.",
                    nested = super::unified_exec::NESTED_NONINTERACTIVE_EXEC_YIELD_TIME_MS,
                    search = super::unified_exec::NESTED_SEARCH_EXEC_YIELD_TIME_MS,
                    validation = crate::unified_exec::MAX_YIELD_TIME_MS,
                    ordinary = super::unified_exec::default_exec_yield_time_ms(),
                    interactive = super::unified_exec::NESTED_EXEC_YIELD_TIME_MS,
                    minimum = crate::unified_exec::MIN_YIELD_TIME_MS,
                    maximum = crate::unified_exec::MAX_INITIAL_YIELD_TIME_MS,
                    windows_floor = crate::unified_exec::WINDOWS_INITIAL_EXEC_YIELD_TIME_FLOOR_MS,
                    margin = crate::unified_exec::NESTED_POLL_MARGIN.as_millis(),
                ),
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
    properties.insert(
        "login".to_string(),
        login_parameter(options.allow_login_shell),
    );
    properties.extend(create_approval_parameters(
        allow_escalated_sandbox_permissions,
    ));
    ToolSpec::Function(ResponsesApiTool {
        name: "exec_command".to_string(),
        description: format!(
            "{COMMAND_LAUNCH}, returning output or a session ID for ongoing interaction. \
             Pass Cargo as a standalone program with literal args and environment overrides in env, not a compound shell command. \
             Resume a returned session_id with manage_process/interact; {DO_NOT_RESTART}\n\n\
             {search}\n\n\
             {FILESYSTEM_SAFETY}{windows}\n\n\
             {DEPENDENT_LAUNCH_GUIDANCE}",
            search = rg_search_admission_guidance(),
            windows = windows_shell_guidance(),
        ),
        strict: false,
        defer_loading: None,
        parameters: command_parameters_schema(properties),
        output_schema: Some(unified_exec_output_schema().into()),
    })
}

fn create_approval_parameters(
    allow_escalated_sandbox_permissions: bool,
) -> BTreeMap<String, JsonSchema> {
    // KD4 runs every command with full access, so per-command sandbox
    // overrides and additional-permission requests are not advertised.
    // Approval hints remain when the active policy can prompt for a command.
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
    static RULES: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        format!(
            r#"

Windows safety rules (apply when executing in a Windows environment, regardless of the host OS):
- PowerShell does not expand wildcard paths for native `rg`. Search a literal parent directory with `--glob` instead, for example `rg -n "default_prompt:" skills --glob "**/agents/openai.yaml"`.
- PowerShell `foreach` statements cannot feed a pipeline directly. Collect first: `$rows = foreach ($item in $items) {{ $item }}; $rows | Out-String`.
- In a multi-step PowerShell script, a failed native command or non-terminating cmdlet error does not stop later steps, and a final zero exit does not prove earlier ones succeeded: use `-ErrorAction Stop` on required cmdlets and check `$LASTEXITCODE` before dependent steps. Guard genuinely optional paths explicitly rather than ignoring required failures. {WINDOWS_EXIT_STATUS}
- For multiline Python or other interpreter code, pass it as one literal argument (`program` with `args:["-c", code]`), which needs no shell quoting. In shell source, prefer a literal PowerShell here-string piped to the selected interpreter's stdin over nested `-c` quoting. Keep diagnostic projections in named steps rather than deeply nested expressions.
- For deletes and moves prefer `Remove-Item` / `Move-Item` with `-LiteralPath`; do not hand PowerShell-enumerated paths to `cmd /c` or another shell.
- When using `Start-Process` to launch a background helper or service, pass `-WindowStyle Hidden` unless the user explicitly asked for a visible interactive window."#
        )
    });
    RULES.as_str()
}

/// Keep the platform-independent rule while omitting Windows-only instructions
/// when every selectable execution environment has a known POSIX cwd.
pub(crate) fn omit_windows_shell_guidance(spec: &mut ToolSpec) {
    if let ToolSpec::Function(tool) = spec {
        tool.description = tool.description.replace(windows_shell_guidance(), "");
    }
}

/// Eager prompt projection of the exec_command contract. Every request repeats this text; the
/// registered description keeps the complete search, Windows and launch guidance, which
/// resolve_tool serves as sections.
pub(crate) fn eager_exec_command_description(windows_environment: bool) -> String {
    let windows = if windows_environment {
        format!(
            "\n\
             Windows: Launch Cargo directly with `program:\"cargo\", args:[...], env:{{...}}` (including TEMP or CARGO_TARGET_DIR overrides), not shell setup followed by Cargo. \
             PowerShell does not expand wildcards for native `rg`, so use --glob. \
             Use `-LiteralPath` for deletes and moves, and `Start-Process -WindowStyle Hidden` for background helpers. \
             Pass multiline interpreter code as one literal argument: `program` with `args:[\"-c\", code]`. \
             In a multi-step PowerShell script a failed native command does not stop later steps: check `$LASTEXITCODE` before dependent steps. \
             {WINDOWS_EXIT_STATUS}"
        )
    } else {
        String::new()
    };
    format!(
        "{COMMAND_LAUNCH}, and returns when it finishes; one that outlives its wait returns a live session_id, which can remain after process exit while output is unread. \
         A silence observation can return earlier: ordinary commands default to {stall} ms without stdout/stderr; recognized validation commands disable that default. \
         This observation does not terminate the process. \
         Do not restart a command while it is live or its effects are uncertain.\n\
         With a live session_id: `await await_command(r)` collects it to completion. \
         To interact with the same live handle, use `await tools.manage_process({{operation:\"interact\", arguments:{{session_id:r.session_id, incarnation:r.session_capabilities.incarnation, ...}}}})`: chars sends input, empty chars with yield_time_ms polls, terminate:true requests owned cancellation (shutdown_confirmed is the owner disposition, not proof of descendant cleanup; see the `interact` shutdown contract), and event_filter:{{contains:[\"READY\"],timeout_ms:5000}} waits for a literal. \
         In event_filter mode omit input, yield and output-budget options; inspect subscription_end, exit_status, events, history_complete and output_cursor, not output/exit_code. \
         A subscription timeout does not settle the command. \
         Collect final output with ordinary process interaction. \
         Stop ordinary polling when a result has no session_id.\n\
         Search: read a known path directly. \
         Find unknown filenames with `rg --files <literal-root> --glob '<pattern>'`, then use the returned paths; `rg -l` lists matching files and scoped `rg -n` shows matches. rg skips hidden and ignored files unless told otherwise; raw rg exits 1 for no matches and 2 for errors. \
         For wrapped searches use the owner's terminal search_no_match classification, not a shell exit code alone. \
         Prefer read_file selectors over shell paging.\n\
         {FILESYSTEM_SAFETY}{windows}\n\
         {DEPENDENT_LAUNCH_GUIDANCE}\n\
         This covers launches, polling, readiness, cancellation and resume with no contract lookup; for piped input launch with pipe_stdin:true and a short yield, send chars with stdin capability (use acknowledge_only:true if output requires EOF), then close separately with close_stdin:true and empty chars on the same close-capable handle (details: exec_command `piped_input`; `manage_process` operation `interact`). \
         For exact stdout/stderr and completeness fields, ask either tool for `separate_streams`. \
         For observation-only waits or status, see the `manage_process` `interact` contract; retained-output identity, capture and delivery: `resolve_tool(\"exec_command\").section(\"output_custody\")`. \
         For tty, login and stall_timeout_ms use `section(\"arguments\")`.",
        stall = crate::exec::DEFAULT_COMMAND_STALL_TIMEOUT_MS,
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
