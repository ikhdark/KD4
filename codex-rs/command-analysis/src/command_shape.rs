//! Owns the shape of one command call: a shell script, a program with arguments, or a
//! PowerShell script, and what a hook may change in it.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

use std::path::Path;

use codex_tools::FunctionCallError;

const BLANK_COMMAND_FIELD: &str = "the field is blank.";
const NO_COMMAND: &str = "the call holds no command.";
const ARGS_WITHOUT_PROGRAM: &str = "`args` needs a `program`.";
const TWO_COMMAND_SHAPES: &str = "it was supplied together with a field of another shape.";
const ENCODED_SCRIPT_TOO_LONG: &str =
    "powershell_script exceeds Windows' 32767-character command-line limit after UTF-16/base64 encoding; split the script into smaller calls or save it to a .ps1 file and invoke PowerShell with -File.";
const MEASURE_OBJECT_HINT: &str =
    "Hint: Measure-Object rejected the -Property ScriptBlock. Pipe computed numbers first, for example `... | ForEach-Object { <number> } | Measure-Object -Sum`.";
const SCRIPT_SYNTAX_HINT: &str =
    "Hint: correct the PowerShell script syntax at the reported location; script_body encoding does not repair invalid source.";
const PARAMETER_BINDING_HINT: &str =
    "Hint: check PowerShell parameter binding and quoting; use script_body only when nested shell quoting changed the intended script.";

/// The shell a [`CommandInvocation`] is projected onto. codex-core implements
/// it for its session shell; script commands keep that shell's argv rules.
pub trait CommandShell {
    fn shell_path(&self) -> &Path;
    fn derive_exec_args(&self, command: &str, use_login_shell: bool)
    -> anyhow::Result<Vec<String>>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandInvocation {
    Script(String),
    Argv { program: String, args: Vec<String> },
    PowerShellScript(String),
}

fn command_argv(program: &str, args: &[String]) -> Vec<String> {
    let mut command = Vec::with_capacity(args.len() + 1);
    command.push(program.to_owned());
    command.extend_from_slice(args);
    command
}

impl CommandInvocation {
    /// The shape that the supplied fields describe. A refusal names every shape, so that
    /// one correction is enough.
    pub fn from_parts(
        tool_name: &str,
        script_field: &str,
        script: Option<&str>,
        program: Option<&str>,
        args: Option<&[String]>,
        script_body: Option<&str>,
    ) -> Result<Self, FunctionCallError> {
        let refused = |field: &str, problem: &str| {
            FunctionCallError::RespondToModel(format!(
                "{tool_name} schema error at `$.{field}`: {problem} Supply exactly one command shape: `{script_field}`, `program` with optional `args`, or `script_body`."
            ))
        };
        for (field, value) in [
            (script_field, script),
            ("program", program),
            ("script_body", script_body),
        ] {
            if value.is_some_and(|value| value.trim().is_empty()) {
                return Err(refused(field, BLANK_COMMAND_FIELD));
            }
        }
        match (script, program, args, script_body) {
            (Some(script), None, None, None) => Ok(Self::Script(script.to_string())),
            (None, Some(program), args, None) => Ok(Self::Argv {
                program: program.to_string(),
                args: args.map_or_else(Vec::new, ToOwned::to_owned),
            }),
            (None, None, None, Some(script_body)) => {
                Ok(Self::PowerShellScript(script_body.to_string()))
            }
            (None, None, None, None) => Err(refused(script_field, NO_COMMAND)),
            (None, None, Some(_), None) => Err(refused("program", ARGS_WITHOUT_PROGRAM)),
            (Some(_), ..) => Err(refused(script_field, TWO_COMMAND_SHAPES)),
            (None, ..) => Err(refused("script_body", TWO_COMMAND_SHAPES)),
        }
    }

    pub fn direct_argv(&self) -> Option<Vec<String>> {
        let Self::Argv { program, args } = self else {
            return None;
        };
        Some(command_argv(program, args))
    }

    pub fn to_exec_args(
        &self,
        shell: &impl CommandShell,
        use_login_shell: bool,
    ) -> Result<Vec<String>, FunctionCallError> {
        match self {
            Self::Script(script) => shell
                .derive_exec_args(script, use_login_shell)
                .map_err(|error| FunctionCallError::RespondToModel(error.to_string())),
            Self::PowerShellScript(script_body) => {
                self.to_powershell_exec_args(shell, script_body, use_login_shell)
            }
            Self::Argv { program, args } => Ok(command_argv(program, args)),
        }
    }

    pub fn to_safety_args(
        &self,
        shell: &impl CommandShell,
        use_login_shell: bool,
    ) -> Result<Vec<String>, FunctionCallError> {
        match self {
            Self::PowerShellScript(script_body) => {
                Ok(self.to_powershell_safety_args(shell, script_body, use_login_shell))
            }
            _ => self.to_exec_args(shell, use_login_shell),
        }
    }

    pub fn display_command(&self) -> String {
        match self {
            Self::Script(script) | Self::PowerShellScript(script) => script.clone(),
            Self::Argv { program, args } => {
                codex_shell_command::parse_command::shlex_join(&command_argv(program, args))
            }
        }
    }

    pub fn hook_input(&self) -> Value {
        match self {
            Self::Script(script) => json!({ "command": script }),
            Self::Argv { program, args } => json!({
                "command": self.display_command(),
                "kind": "argv",
                "program": program,
                "args": args,
            }),
            Self::PowerShellScript(script_body) => json!({
                "command": script_body,
                "kind": "powershell_script",
                "script_body": script_body,
            }),
        }
    }

    pub fn with_updated_hook_input(
        &self,
        tool_name: &str,
        updated_input: &Value,
    ) -> Result<Self, FunctionCallError> {
        let Value::Object(updated_input) = updated_input else {
            return Err(FunctionCallError::RespondToModel(
                "hook returned updatedInput that is not an object".to_string(),
            ));
        };
        let command = optional_string(updated_input, "command")?;
        let kind = optional_string(updated_input, "kind")?;
        let program = optional_string(updated_input, "program")?;
        let args = optional_string_array(updated_input, "args")?;
        let script_body = optional_string(updated_input, "script_body")?;

        match self {
            Self::Script(_) => {
                if !matches!(kind, None | Some("script"))
                    || program.is_some()
                    || args.is_some()
                    || script_body.is_some()
                {
                    return Err(shape_change_error(tool_name, "script"));
                }
                let command = command.ok_or_else(missing_updated_command)?;
                Ok(Self::Script(command.to_string()))
            }
            Self::PowerShellScript(_) => {
                if !matches!(kind, None | Some("powershell_script"))
                    || program.is_some()
                    || args.is_some()
                    || (script_body.is_some() && kind.is_none())
                {
                    return Err(shape_change_error(tool_name, "powershell_script"));
                }
                let updated_script = match (command, script_body) {
                    (Some(command), Some(script_body)) if command != script_body => {
                        return Err(FunctionCallError::RespondToModel(format!(
                            "{tool_name} hook returned conflicting `command` and `script_body` values for a PowerShell script."
                        )));
                    }
                    (Some(command), _) => command,
                    (None, Some(script_body)) => script_body,
                    (None, None) => {
                        return Err(FunctionCallError::RespondToModel(
                            "hook returned updatedInput without string field `command` or structured PowerShell field `script_body`".to_string(),
                        ));
                    }
                };
                Ok(Self::PowerShellScript(updated_script.to_string()))
            }
            Self::Argv { .. } => {
                if script_body.is_some() {
                    return Err(shape_change_error(tool_name, "argv"));
                }
                match kind {
                    None if program.is_none() && args.is_none() => {
                        let command = command.ok_or_else(missing_updated_command)?;
                        if command == self.display_command() {
                            Ok(self.clone())
                        } else {
                            Err(FunctionCallError::RespondToModel(format!(
                                "{tool_name} hook cannot rewrite a direct argv command as text because that would lose structured `program`/`args`; return structured `kind`, `program`, and `args`, return the original `command` value, or block the tool call instead."
                            )))
                        }
                    }
                    Some("argv") => {
                        let updated = Self::from_parts(
                            tool_name,
                            "command",
                            None,
                            program,
                            Some(args.as_deref().unwrap_or_default()),
                            None,
                        )?;
                        if command.is_some_and(|command| command != updated.display_command()) {
                            return Err(FunctionCallError::RespondToModel(format!(
                                "{tool_name} hook returned a `command` value that does not match its structured `program`/`args` rewrite."
                            )));
                        }
                        Ok(updated)
                    }
                    _ => Err(shape_change_error(tool_name, "argv")),
                }
            }
        }
    }

    pub fn is_argv(&self) -> bool {
        matches!(self, Self::Argv { .. })
    }

    pub fn is_powershell_script(&self) -> bool {
        matches!(self, Self::PowerShellScript(_))
    }

    fn to_powershell_exec_args(
        &self,
        shell: &impl CommandShell,
        script_body: &str,
        use_login_shell: bool,
    ) -> Result<Vec<String>, FunctionCallError> {
        let mut command = powershell_base_args(shell, use_login_shell);
        let script = codex_shell_command::powershell::script_with_utf8_output(script_body);
        command.extend(encoded_command_args(&script));
        if !fits_windows_launch(&command) {
            return Err(FunctionCallError::RespondToModel(
                ENCODED_SCRIPT_TOO_LONG.to_string(),
            ));
        }
        Ok(command)
    }

    fn to_powershell_safety_args(
        &self,
        shell: &impl CommandShell,
        script_body: &str,
        use_login_shell: bool,
    ) -> Vec<String> {
        let mut command = powershell_base_args(shell, use_login_shell);
        command.push("-Command".to_string());
        command.push(script_body.to_string());
        command
    }
}

fn powershell_base_args(shell: &impl CommandShell, use_login_shell: bool) -> Vec<String> {
    let mut command = vec![shell.shell_path().to_string_lossy().to_string()];
    command.push("-NoLogo".to_string());
    if !use_login_shell {
        command.push("-NoProfile".to_string());
    }
    command
}

/// CreateProcessW counts UTF-16 units including separators, executable quoting and the
/// terminating NUL. Flags and base64 need no quoting.
fn fits_windows_launch(command: &[String]) -> bool {
    command.iter().map(|arg| arg.encode_utf16().count()).sum::<usize>() + command.len() + 2 <= 32_767
}

fn encoded_command_args(script: &str) -> [String; 2] {
    let mut utf16 = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        utf16.extend_from_slice(&unit.to_le_bytes());
    }
    ["-EncodedCommand".to_string(), BASE64_STANDARD.encode(utf16)]
}

/// Re-encode only the exact script_body vector produced above and only after
/// the approved clear script has received the same launch wrapper as -Command.
pub fn reencode_powershell_launch(
    command: &[String],
    approved: &[String],
    wrapped: &[String],
) -> Option<Vec<String>> {
    let [flags @ .., option, payload] = command else { return None };
    let [approved_flags @ .., source_option, source] = approved else { return None };
    let [wrapped_flags @ .., wrapped_option, script] = wrapped else { return None };
    if flags != approved_flags || wrapped_flags != approved_flags
        || source_option != "-Command" || wrapped_option != source_option
    {
        return None;
    }
    let original = codex_shell_command::powershell::script_with_utf8_output(source);
    if original.as_ref() == script {
        return None;
    }
    let [expected_option, expected_payload] = encoded_command_args(&original);
    if option != &expected_option || payload != &expected_payload {
        return None;
    }
    let mut launch = flags.to_vec();
    launch.extend(encoded_command_args(script));
    // The wrapper only keeps the exit status exact. Without it the command still runs.
    fits_windows_launch(&launch).then_some(launch)
}

fn optional_string<'a>(
    input: &'a Map<String, Value>,
    field: &str,
) -> Result<Option<&'a str>, FunctionCallError> {
    match input.get(field) {
        None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(FunctionCallError::RespondToModel(format!(
            "hook returned updatedInput with non-string field `{field}`"
        ))),
    }
}

fn optional_string_array(
    input: &Map<String, Value>,
    field: &str,
) -> Result<Option<Vec<String>>, FunctionCallError> {
    match input.get(field) {
        None => Ok(None),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                value.as_str().map(ToOwned::to_owned).ok_or_else(|| {
                    FunctionCallError::RespondToModel(format!(
                        "hook returned updatedInput with non-string item in `{field}`"
                    ))
                })
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(FunctionCallError::RespondToModel(format!(
            "hook returned updatedInput with non-array field `{field}`"
        ))),
    }
}

pub fn missing_updated_command() -> FunctionCallError {
    FunctionCallError::RespondToModel(
        "hook returned updatedInput without string field `command`".to_string(),
    )
}

fn shape_change_error(tool_name: &str, original_kind: &str) -> FunctionCallError {
    FunctionCallError::RespondToModel(format!(
        "{tool_name} hook cannot change command shape from `{original_kind}`; return updatedInput with the same command kind or block the tool call instead."
    ))
}

pub fn powershell_script_failure_advisory(
    exit_code: Option<i32>,
    is_powershell_script: bool,
    output: &str,
) -> Option<&'static str> {
    if exit_code.is_none() {
        return None;
    }

    let contains = |needle: &str| contains_ascii_case_insensitive(output, needle);
    // A later successful command can mask a non-terminating PowerShell error.
    // Require an error record before interpreting successful output as a failure hint.
    if exit_code == Some(0)
        && !(contains("categoryinfo") && contains("fullyqualifiederrorid"))
    {
        return None;
    }
    let looks_like_measure_object_failure = contains("measure-object")
        && contains("cannot convert")
        && contains("scriptblock")
        && contains("system.string")
        && contains("property");
    if looks_like_measure_object_failure {
        return Some(
            MEASURE_OBJECT_HINT,
        );
    }

    let looks_like_syntax_failure = [
        "parsererror",
        "unexpected token",
        "missing expression",
        "missing closing",
        "the string is missing the terminator",
        "terminatorexpectedatendofstring",
    ]
    .iter()
    .any(|needle| contains(needle));

    if looks_like_syntax_failure {
        return Some(
            SCRIPT_SYNTAX_HINT,
        );
    }
    (!is_powershell_script && (contains("positionalparameternotfound")
        || contains("parameter cannot be processed"))).then_some(
        PARAMETER_BINDING_HINT,
    )
}

fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    let haystack = haystack.as_bytes();
    let [first, rest @ ..] = needle.as_bytes() else {
        return true;
    };
    memchr::memchr2_iter(
        first.to_ascii_lowercase(),
        first.to_ascii_uppercase(),
        haystack,
    )
    .any(|start| {
        haystack[start + 1..]
            .get(..rest.len())
            .is_some_and(|candidate| candidate.eq_ignore_ascii_case(rest))
    })
}

