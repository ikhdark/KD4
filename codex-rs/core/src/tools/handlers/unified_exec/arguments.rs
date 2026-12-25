//! Owns how exec_command arguments are decoded, repaired or refused.

use codex_command_analysis::command_shape::CommandInvocation;
use codex_protocol::models::AdditionalPermissionProfile;
use serde::Deserialize;

use codex_protocol::models::SandboxPermissions;
use crate::tools::handlers::parse_arguments;
use super::observation_window::default_exec_yield_time_ms;

const TIMEOUT_MS_IGNORED: &str =
    "Ignored `timeout_ms`; `yield_time_ms` controls observation, not a process deadline.";
const LOGIN_NEEDS_SCRIPT: &str =
    "`login=true` requires a script command; omit `login` or set it to false with program/args.";
const YIELD_TIME_STRING_INTERPRETED: &str =
    "Interpreted decimal string `yield_time_ms` as integer milliseconds.";

fn yield_time_adjusted(yield_time_ms: impl std::fmt::Display) -> String {
    format!("Adjusted `yield_time_ms` to {yield_time_ms}.")
}

fn exec_field_ignored(field: impl std::fmt::Display) -> String {
    format!("Ignored unsupported exec_command field `{field}`.")
}

#[derive(Debug, Clone, Deserialize)]
#[serde(try_from = "RawExecCommandArgs")]
pub(crate) struct ExecCommandArgs {
    command: CommandInvocation,
    pub(super) env: std::collections::HashMap<String, String>,
    pub(super) login: Option<bool>,
    pub(super) tty: bool,
    pub(super) pipe_stdin: bool,
    pub(super) yield_time_ms: u64,
    /// Whether the caller chose `yield_time_ms` rather than its default.
    pub(super) yield_time_requested: bool,
    pub(super) stall_timeout_ms: Option<u64>,
    pub(super) stall_timeout_requested: bool,
    pub(super) max_output_tokens: Option<usize>,
    pub(super) quiet_on_success: bool,
    pub(super) sandbox_permissions: SandboxPermissions,
    pub(super) additional_permissions: Option<AdditionalPermissionProfile>,
    pub(super) justification: Option<String>,
    pub(super) prefix_rule: Option<Vec<String>>,
    pub(super) validation: Option<codex_protocol::validation::ValidationCommandContext>,
    extra_argument_fields: Vec<ExtraExecArgumentField>,
    argument_repairs: Vec<String>,
}

#[derive(Debug, Clone)]
enum ExtraExecArgumentField {
    Unsupported(String),
    CodeModeProjection(String),
}

#[derive(Debug, Deserialize)]
struct RawExecCommandArgs {
    #[serde(default, rename = "output_encoding")]
    _output_encoding: Option<crate::tools::context::ExecOutputEncoding>,
    #[serde(default)]
    env: std::collections::HashMap<String, String>,
    #[serde(default)]
    cmd: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    program: Option<String>,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default)]
    script_body: Option<String>,
    #[serde(default)]
    login: Option<bool>,
    #[serde(default = "default_tty")]
    tty: bool,
    #[serde(default)]
    pipe_stdin: bool,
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
    validation: Option<codex_protocol::validation::ValidationCommandContext>,
    // A hard deadline is never used to kill a command; the repair note says so.
    #[serde(default)]
    timeout_ms: Option<serde_json::Value>,
    #[serde(default)]
    stall_timeout_ms: Option<u64>,
    #[serde(default)]
    workdir: Option<String>,
    #[serde(flatten)]
    extra: std::collections::BTreeMap<String, serde_json::Value>,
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
        if raw.extra.contains_key("shell") {
            return Err(super::super::SHELL_OVERRIDE_REMOVED.into());
        }
        let extra_argument_fields = raw
            .extra
            .into_iter()
            .map(|(field, value)| {
                // The nested result projector reads this from the original payload.
                if field == "artifact_only_on_success" && value.is_boolean() {
                    ExtraExecArgumentField::CodeModeProjection(field)
                } else {
                    ExtraExecArgumentField::Unsupported(field)
                }
            })
            .collect();
        let mut argument_repairs = Vec::new();
        if raw.timeout_ms.is_some() {
            argument_repairs.push(TIMEOUT_MS_IGNORED.to_string());
        }

        let command = CommandInvocation::from_parts(
            "exec_command",
            "cmd",
            raw.cmd.as_deref(),
            raw.kind.as_deref(),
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
        // it is not reported as an unsupported field.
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
            yield_time_ms,
            yield_time_requested: raw.yield_time_ms.is_some(),
            stall_timeout_ms: raw
                .stall_timeout_ms
                .or(Some(crate::exec::DEFAULT_COMMAND_STALL_TIMEOUT_MS))
                .filter(|timeout| *timeout != 0),
            stall_timeout_requested: raw.stall_timeout_ms.is_some(),
            max_output_tokens: raw.max_output_tokens,
            quiet_on_success: raw.quiet_on_success,
            // KD4 has no sandbox: every command already runs with full access.
            sandbox_permissions: SandboxPermissions::UseDefault,
            additional_permissions: None,
            justification: raw.justification,
            prefix_rule: raw.prefix_rule,
            validation: raw.validation,
            extra_argument_fields,
            argument_repairs,
        })
    }
}

impl ExecCommandArgs {
    pub(super) fn argument_notices(&self, nested: bool) -> impl Iterator<Item = String> + '_ {
        self.extra_argument_fields
            .iter()
            .filter_map(move |field| match field {
                ExtraExecArgumentField::CodeModeProjection(_) if nested => None,
                ExtraExecArgumentField::Unsupported(field)
                | ExtraExecArgumentField::CodeModeProjection(field) => {
                    Some(exec_field_ignored(field))
                }
            })
            .chain(self.argument_repairs.iter().cloned())
    }

    pub(crate) fn command_invocation(&self) -> &CommandInvocation {
        &self.command
    }

    pub(crate) fn replace_command_invocation(&mut self, invocation: &CommandInvocation) {
        self.command = invocation.clone();
    }
}

pub(crate) fn validate_exec_command_arguments(arguments: &str) -> Result<(), String> {
    parse_arguments::<ExecCommandArgs>(arguments)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[derive(Debug, Deserialize)]
pub(super) struct ExecCommandEnvironmentArgs {
    #[serde(default)]
    pub(super) output_encoding: Option<crate::tools::context::ExecOutputEncoding>,
    // Keep this raw until after environment selection; relative paths must be
    // resolved against the selected environment cwd, not the process cwd.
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

fn default_tty() -> bool {
    false
}

pub(in crate::tools::handlers) const SHELL_OVERRIDE_REMOVED: &str =
    "`shell` is not supported; omit it. Script commands use the environment's PowerShell 7 executable.";
