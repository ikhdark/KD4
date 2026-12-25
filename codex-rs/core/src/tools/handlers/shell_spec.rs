//! The exec_command tool schema.

use codex_tools::JsonSchema;
use codex_tools::ResponsesApiTool;
use codex_tools::ToolSpec;
use serde_json::Number;
use std::collections::BTreeMap;

mod command_guidance;
mod interaction;
mod observation_output;
mod output;

pub(crate) use interaction::create_write_stdin_tool_with_max_timeout;
use output::unified_exec_output_schema;
pub(crate) use output::unified_exec_eager_output_schema;

use crate::tools::context::ExecOutputEncoding;
pub(crate) use command_guidance::eager_exec_command_description;
pub(crate) use command_guidance::omit_windows_shell_guidance;
pub(crate) use command_guidance::has_windows_shell_guidance;
use command_guidance::CARGO_LAUNCH;
use command_guidance::COMMAND_LAUNCH;
use command_guidance::DEPENDENT_LAUNCH_GUIDANCE;
use command_guidance::DO_NOT_RESTART;
use command_guidance::FILESYSTEM_SAFETY;
use command_guidance::rg_search_admission_guidance;
use command_guidance::windows_shell_guidance;

const SHELL_QUIET_ON_SUCCESS_DESCRIPTION: &str =
    "Opt in to a compact, explicit success receipt only after exit code 0, complete capture and recoverable output. Defaults to false. Failures, signals, running/unknown outcomes and retention failures keep normal diagnostics. Applies to this call only; request it again on manage_process/interact when collecting a long-running command.";
const SHELL_SCRIPT_BODY_DESCRIPTION: &str =
    "Explicit PowerShell 7 source that Codex encodes at runtime, for multiline scripts or nested quoting. Use `program`/`args` for executables.";
const SHELL_OUTPUT_ENCODING_DESCRIPTION: &str =
    "Code Mode only: explicitly decode exact terminal stdout and stderr. Direct calls with this option are refused before launch. Requires complete non-PTY streams in this call. Raw output and artifacts are unchanged.";
const SHELL_ENV_DESCRIPTION: &str =
    "Environment overrides scoped to this command only; values are literal strings, never shell-expanded. Use with standalone program/args when shell assignments prevent command admission. Does not change the session or global environment.";
const SHELL_WORKDIR_DESCRIPTION: &str =
    "Working directory; defaults to the session cwd, so omit it when working there.";
const SHELL_TTY_DESCRIPTION: &str =
    "True allocates a PTY for the command; false or omitted uses plain pipes.";
const SHELL_PIPE_STDIN_DESCRIPTION: &str =
    "Keep piped stdin open for manage_process/interact; requires tty=false. Defaults to false (immediate EOF). Finish input with manage_process/interact close_stdin=true, not a terminal control character.";
const SHELL_ARTIFACT_ONLY_ON_SUCCESS_DESCRIPTION: &str =
    "Code Mode: omit inline streams only for completely retained terminal success. Otherwise return the ordinary receipt.";
const SHELL_MAX_OUTPUT_TOKENS_DESCRIPTION: &str =
    "Display cap for this result; omit it unless deliberately shrinking a display. Inside exec each result is already bounded by the cell limit with envelope reserve, independently of earlier prints, and direct calls are capped at 10000 tokens. Zero returns only execution controls.";
const SHELL_JUSTIFICATION_DESCRIPTION: &str =
    "Short user-facing approval question, shown only if this command requires approval.";
const SHELL_PREFIX_RULE_DESCRIPTION: &str =
    r#"Reusable approval prefix proposed if this command requires approval; for example ["git", "pull"]."#;
const SHELL_SCRIPT_DESCRIPTION: &str = "Explicit source for the environment's PowerShell 7 executable, for pipelines, redirection, expansion, compound statements, or builtins. Use `program`/`args` for executables; never concatenate executable arguments into shell source.";
const EXECUTABLE_DESCRIPTION: &str = "Executable to launch directly through the existing process owner with `args`; PowerShell cmdlets and Windows batch files require explicit PowerShell source instead. Prefer this for executables. Normal approval and policy checks still apply.";
const ARGUMENTS_DESCRIPTION: &str = "Literal arguments for `program`, excluding the program name. Pass each argument separately without shell quoting; the process owner handles Windows argument serialization. Shell operators and expansions remain literal data unless a shell is explicitly invoked.";

fn yield_time_ms_description() -> String {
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
    )
}

fn exec_command_description() -> String {
    format!(
        "{COMMAND_LAUNCH}, returning output or a session ID for ongoing interaction. \
         {CARGO_LAUNCH} \
         Resume a returned session_id with manage_process/interact; {DO_NOT_RESTART}\n\n\
         {search}\n\n\
         {FILESYSTEM_SAFETY}{windows}\n\n\
         {DEPENDENT_LAUNCH_GUIDANCE}",
        search = rg_search_admission_guidance(),
        windows = windows_shell_guidance(),
    )
}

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
    JsonSchema::boolean(Some(SHELL_QUIET_ON_SUCCESS_DESCRIPTION.to_string()))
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
            JsonSchema::string(Some(SHELL_SCRIPT_BODY_DESCRIPTION.to_string())),
        ),
        (
            "output_encoding".to_string(),
            JsonSchema::string_enum(
                ExecOutputEncoding::ALL.map(|encoding| serde_json::json!(encoding)).into(),
                Some(SHELL_OUTPUT_ENCODING_DESCRIPTION.into()),
            ),
        ),
        (
            "env".to_string(),
            JsonSchema {
                description: Some(SHELL_ENV_DESCRIPTION.to_string()),
                ..JsonSchema::object(BTreeMap::new(), None, Some(JsonSchema::string(None).into()))
            },
        ),
        (
            "workdir".to_string(),
            JsonSchema::string(Some(SHELL_WORKDIR_DESCRIPTION.to_string())),
        ),
        (
            "tty".to_string(),
            JsonSchema::boolean(Some(SHELL_TTY_DESCRIPTION.to_string())),
        ),
        (
            "pipe_stdin".to_string(),
            JsonSchema::boolean(Some(SHELL_PIPE_STDIN_DESCRIPTION.into())),
        ),
        ("stall_timeout_ms".to_string(), stall_timeout_schema()),
        ("artifact_only_on_success".into(), JsonSchema::boolean(Some(SHELL_ARTIFACT_ONLY_ON_SUCCESS_DESCRIPTION.into()))),
        ("quiet_on_success".to_string(), quiet_on_success_schema()),
        (
            "yield_time_ms".to_string(),
            bounded_integer(
                yield_time_ms_description(),
                crate::unified_exec::MIN_YIELD_TIME_MS,
                crate::unified_exec::MAX_INITIAL_YIELD_TIME_MS,
            ),
        ),
        (
            "max_output_tokens".to_string(),
            bounded_integer(
                SHELL_MAX_OUTPUT_TOKENS_DESCRIPTION.to_string(),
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
        description: exec_command_description(),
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
            JsonSchema::string(Some(SHELL_JUSTIFICATION_DESCRIPTION.to_string())),
        ),
        (
            "prefix_rule".to_string(),
            JsonSchema::array(
                JsonSchema::string(/*description*/ None),
                Some(SHELL_PREFIX_RULE_DESCRIPTION.to_string()),
            ),
        ),
    ])
}
