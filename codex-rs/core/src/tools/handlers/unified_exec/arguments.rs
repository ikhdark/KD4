//! Owns how exec_command arguments are decoded, repaired or refused.

use codex_command_analysis::command_shape::CommandInvocation;
use codex_protocol::tool_failure::ToolFailure;
use serde::Deserialize;

use crate::tools::handlers::parse_arguments;
use super::observation_window::default_exec_yield_time_ms;

const LOGIN_NEEDS_SCRIPT: &str =
    "`login=true` requires a script command; omit `login` or set it to false with program/args.";
const YIELD_TIME_STRING_INTERPRETED: &str =
    "Interpreted decimal string `yield_time_ms` as integer milliseconds.";

fn yield_time_adjusted(yield_time_ms: impl std::fmt::Display) -> String {
    format!("Adjusted `yield_time_ms` to {yield_time_ms}.")
}

const ARTIFACT_ONLY_NEEDS_CODE_MODE: &str =
    "Ignored `artifact_only_on_success`; it applies only to exec_command calls from Code Mode.";

#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "RawExecCommandArgs")]
pub(crate) struct ExecCommandArgs {
    command: CommandInvocation,
    pub(super) env: std::collections::HashMap<String, String>,
    pub(super) login: Option<bool>,
    pub(super) tty: bool,
    pub(super) pipe_stdin: bool,
    pub(super) kept_server: Option<crate::unified_exec::process_inventory::KeptServerRequest>,
    pub(super) yield_time_ms: u64,
    /// Whether the caller chose `yield_time_ms` rather than its default.
    pub(super) yield_time_requested: bool,
    pub(super) stall_timeout_ms: Option<u64>,
    pub(super) runtime_timeout_ms: Option<std::num::NonZeroU32>,
    pub(super) stall_timeout_requested: bool,
    pub(super) max_output_tokens: Option<usize>,
    pub(super) quiet_on_success: bool,
    pub(super) justification: Option<String>,
    pub(super) prefix_rule: Option<Vec<String>>,
    /// The nested result projector reads this from the original payload.
    artifact_only_requested: bool,
    argument_repairs: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawExecCommandArgs {
    #[serde(default)]
    env: std::collections::HashMap<String, String>,
    #[serde(default)]
    cmd: Option<String>,
    #[serde(default)]
    program: Option<String>,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    script_body: Option<String>,
    #[serde(default)]
    login: Option<bool>,
    #[serde(default)]
    tty: bool,
    #[serde(default)]
    pipe_stdin: bool,
    #[serde(default)]
    kept_server: Option<crate::unified_exec::process_inventory::KeptServerRequest>,
    #[serde(default)]
    yield_time_ms: Option<ExecObservationWindow>,
    #[serde(default)]
    max_output_tokens: Option<usize>,
    #[serde(default)]
    quiet_on_success: bool,
    #[serde(default)]
    justification: Option<String>,
    #[serde(default)]
    prefix_rule: Option<Vec<String>>,
    #[serde(default)]
    artifact_only_on_success: Option<bool>,
    #[serde(default)]
    stall_timeout_ms: Option<u64>,
    #[serde(default)]
    runtime_timeout_ms: Option<std::num::NonZeroU32>,
    #[serde(default)]
    workdir: Option<String>,
}

#[derive(Clone, Copy, Debug)]
struct ExecObservationWindow {
    milliseconds: i128,
    repaired_decimal_string: bool,
}

impl<'de> Deserialize<'de> for ExecObservationWindow {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;

        let raw = Box::<serde_json::value::RawValue>::deserialize(deserializer)?;
        let literal = raw.get();
        let repaired_decimal_string = literal.starts_with('"');
        let milliseconds = if repaired_decimal_string {
            let decoded: String = serde_json::from_str(literal).map_err(D::Error::custom)?;
            let digits = decoded.strip_prefix('-').unwrap_or(&decoded);
            if digits.is_empty()
                || !digits.bytes().all(|byte| byte.is_ascii_digit())
                || (digits.starts_with('0') && decoded != "0")
            {
                return Err(D::Error::custom("expected an integer millisecond observation window"));
            }
            decoded.parse::<i128>().map_err(D::Error::custom)?
        } else {
            serde_json::from_str(literal).map_err(D::Error::custom)?
        };
        Ok(Self { milliseconds, repaired_decimal_string })
    }
}

impl TryFrom<RawExecCommandArgs> for ExecCommandArgs {
    type Error = String;

    fn try_from(raw: RawExecCommandArgs) -> Result<Self, Self::Error> {
        if raw.tty && raw.pipe_stdin {
            return Err("pipe_stdin requires tty=false; terminal input is not a pipe".into());
        }
        for (name, value) in &raw.env {
            if name.is_empty() || name.contains(['=', '\0']) || value.contains('\0') {
                return Err("Invalid command environment: names must be nonempty and contain neither '=' nor NUL; values must not contain NUL.".into());
            }
        }
        let mut argument_repairs = Vec::new();

        let command = CommandInvocation::from_parts(
            "exec_command",
            "cmd",
            raw.cmd.as_deref(),
            raw.program.as_deref(),
            raw.args.as_deref(),
            raw.script_body.as_deref(),
        )
        .map_err(|error| error.to_string())?;
        if command.is_argv() && raw.login == Some(true) {
            return Err(LOGIN_NEEDS_SCRIPT.to_string());
        }
        // Workdir resolution intentionally happens in a separate boundary pass
        // before the command arguments are decoded. It stays declared here so
        // it is not refused as an unknown field.
        let _workdir_resolved_at_boundary = &raw.workdir;

        // Native PowerShell parsing can wait on IPC. Deserialization also runs
        // during synchronous Code Mode preflight, so only decode structure here.
        let requested_yield_time_ms = raw
            .yield_time_ms
            .map_or_else(|| i128::from(default_exec_yield_time_ms()), |window| window.milliseconds);
        if raw.yield_time_ms.is_some_and(|window| window.repaired_decimal_string) {
            argument_repairs.push(YIELD_TIME_STRING_INTERPRETED.to_string());
        }
        let yield_time_ms = requested_yield_time_ms.clamp(
            i128::from(crate::unified_exec::MIN_YIELD_TIME_MS),
            i128::from(crate::unified_exec::MAX_INITIAL_YIELD_TIME_MS),
        ) as u64;
        if raw
            .yield_time_ms
            .is_some_and(|window| window.milliseconds != i128::from(yield_time_ms))
        {
            argument_repairs.push(yield_time_adjusted(yield_time_ms));
        }
        Ok(Self {
            command,
            env: raw.env,
            login: raw.login,
            tty: raw.tty,
            pipe_stdin: raw.pipe_stdin,
            kept_server: raw.kept_server,
            yield_time_ms,
            yield_time_requested: raw.yield_time_ms.is_some(),
            stall_timeout_ms: raw
                .stall_timeout_ms
                .or(Some(crate::exec::DEFAULT_COMMAND_STALL_TIMEOUT_MS))
                .filter(|timeout| *timeout != 0),
            stall_timeout_requested: raw.stall_timeout_ms.is_some(),
            runtime_timeout_ms: raw.runtime_timeout_ms,
            max_output_tokens: raw.max_output_tokens,
            quiet_on_success: raw.quiet_on_success,
            justification: raw.justification,
            prefix_rule: raw.prefix_rule,
            artifact_only_requested: raw.artifact_only_on_success.is_some(),
            argument_repairs,
        })
    }
}

impl ExecCommandArgs {
    pub(super) fn argument_notices(&self, nested: bool) -> impl Iterator<Item = String> + '_ {
        (self.artifact_only_requested && !nested)
            .then(|| ARTIFACT_ONLY_NEEDS_CODE_MODE.to_string())
            .into_iter()
            .chain(self.argument_repairs.iter().cloned())
    }

    pub(crate) fn command_invocation(&self) -> &CommandInvocation {
        &self.command
    }

    pub(crate) fn replace_command_invocation(&mut self, invocation: &CommandInvocation) {
        self.command = invocation.clone();
    }
}

pub(crate) fn validate_exec_command_arguments(arguments: &str) -> Result<(), ToolFailure> {
    parse_arguments::<ExecCommandArgs>(arguments)
        .map(|_| ())
        .map_err(|error| error.failure())
}

#[derive(Debug, Deserialize)]
pub(super) struct ExecCommandEnvironmentArgs {
    // Keep this raw until the environment is ready; relative paths must be
    // resolved against its cwd, not the process cwd.
    #[serde(default)]
    workdir: Option<String>,
}

impl ExecCommandEnvironmentArgs {
    pub(super) fn resolve_cwd(
        &self,
        environment_cwd: &codex_utils_path_uri::PathUri,
    ) -> Result<codex_utils_path_uri::PathUri, codex_utils_path_uri::PathUriParseError> {
        self.workdir
            .as_deref()
            .filter(|workdir| !workdir.is_empty())
            .map_or_else(
                || Ok(environment_cwd.clone()),
                |workdir| environment_cwd.join(workdir),
            )
    }
}
