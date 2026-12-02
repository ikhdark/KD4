//! Nested tool payload construction and native patch routing admission.

use codex_code_mode::CodeModeToolKind;
use codex_tools::ToolName;
use serde_json::Value as JsonValue;

use crate::tools::context::ToolPayload;

const APPLY_PATCH_ENVELOPE_MARKER: &str = "*** Begin Patch";

fn nested_command_argv(tool_name: &ToolName, payload: &ToolPayload) -> Option<Vec<String>> {
    if tool_name.namespace.is_some()
        || !matches!(
            tool_name.name.as_str(),
            "exec_command" | "shell_command" | "unified_exec"
        )
    {
        return None;
    }
    let ToolPayload::Function { arguments } = payload else {
        return None;
    };
    let arguments = serde_json::from_str::<JsonValue>(arguments).ok()?;
    arguments
        .get("program")
        .and_then(JsonValue::as_str)
        .map(|program| {
            let mut command = vec![program.to_string()];
            command.extend(
                arguments
                    .get("args")
                    .and_then(JsonValue::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(JsonValue::as_str)
                    .map(str::to_string),
            );
            command
        })
        .or_else(|| {
            ["script_body", "cmd", "command"]
                .into_iter()
                .find_map(|field| match arguments.get(field) {
                    Some(JsonValue::String(command)) => Some(vec![command.clone()]),
                    Some(JsonValue::Array(command)) => command
                        .iter()
                        .map(|part| part.as_str().map(str::to_string))
                        .collect::<Option<Vec<_>>>(),
                    _ => None,
                })
        })
}

/// A patch envelope routed through a shell wrapper spawns a process, hides the
/// patch exit status behind the wrapper, and bypasses the native apply_patch
/// interception. When the typed tool is registered, fail fast with the exact
/// call form instead of running the wrapper.
pub(super) fn wrapped_patch_rejection(
    tool_name: &ToolName,
    payload: &ToolPayload,
    apply_patch_available: bool,
) -> Option<String> {
    if !apply_patch_available {
        return None;
    }
    let command = nested_command_argv(tool_name, payload)?;
    if !command
        .iter()
        .any(|part| part.contains(APPLY_PATCH_ENVELOPE_MARKER))
        || is_native_apply_patch_invocation(&command)
        || !is_wrapped_apply_patch_invocation(&command)
    {
        return None;
    }
    Some(format!(
        "Patch envelopes must go through the apply_patch tool, not a shell wrapper: call `await tools.apply_patch(patch)` with the same `{APPLY_PATCH_ENVELOPE_MARKER}` body. The wrapped `{}` command was not run.",
        tool_name.name
    ))
}

fn is_wrapped_apply_patch_invocation(command: &[String]) -> bool {
    let script = match command {
        [script] => script.as_str(),
        _ => match codex_shell_command::parse_command::extract_shell_command(command) {
            Some((_, script)) => script,
            None => return false,
        },
    };
    // Recognize the complete PowerShell literal-pipeline shape. Marker-bearing
    // searches, printed examples, and ambiguous scripts use ordinary dispatch.
    let script = script.trim();
    for (opening, closing) in [("@'", "'@"), ("@\"", "\"@")] {
        if let Some(body) = script.strip_prefix(opening).and_then(|body| {
            body.strip_prefix("\r\n")
                .or_else(|| body.strip_prefix('\n'))
        }) && let Some((_, tail)) = body.split_once(&format!("\n{closing}"))
        {
            return matches!(
                tail.trim().strip_prefix('|').map(str::trim),
                Some("apply_patch" | "applypatch")
            );
        }
    }
    codex_shell_command::bash::try_parse_shell(script)
        .and_then(|tree| {
            codex_shell_command::bash::try_parse_word_only_commands_sequence(&tree, script)
        })
        .is_some_and(|commands| {
            commands.iter().any(|argv| {
                matches!(
                    argv.first().map(String::as_str),
                    Some("apply_patch" | "applypatch")
                )
            })
        })
}

/// Plain `apply_patch` heredoc forms are intercepted natively without a
/// process spawn; only wrapped or piped envelopes are rejected.
fn is_native_apply_patch_invocation(command: &[String]) -> bool {
    fn script_starts_with_apply_patch(script: &str) -> bool {
        let script = script.trim_start();
        script
            .strip_prefix("apply_patch")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    }
    fn program_stem(program: &str) -> String {
        if program.chars().any(char::is_whitespace) {
            return String::new();
        }
        std::path::Path::new(program)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or(program)
            .to_ascii_lowercase()
    }
    match command {
        [script] => script_starts_with_apply_patch(script),
        [program, ..] if program_stem(program) == "apply_patch" => true,
        [shell, flag, script]
            if matches!(program_stem(shell).as_str(), "bash" | "sh" | "zsh")
                && matches!(flag.as_str(), "-lc" | "-c") =>
        {
            script_starts_with_apply_patch(script)
        }
        _ => false,
    }
}

pub(super) fn build_nested_tool_payload(
    tool_kind: CodeModeToolKind,
    tool_name: &ToolName,
    input: Option<JsonValue>,
) -> Result<ToolPayload, String> {
    match tool_kind {
        CodeModeToolKind::Function
            if tool_name.namespace.is_none()
                && tool_name.name == codex_tools::TOOL_SEARCH_TOOL_NAME =>
        {
            build_tool_search_payload(tool_name, input)
        }
        CodeModeToolKind::Function => build_function_tool_payload(tool_name, input),
        CodeModeToolKind::Freeform => build_freeform_tool_payload(tool_name, input),
    }
}

fn build_tool_search_payload(
    tool_name: &ToolName,
    input: Option<JsonValue>,
) -> Result<ToolPayload, String> {
    let input = match input {
        None => serde_json::json!({}),
        Some(input @ JsonValue::Object(_)) => input,
        Some(_) => {
            return Err(format!(
                "tool `{tool_name}` expects a JSON object for arguments"
            ));
        }
    };
    let arguments = serde_json::from_value(input)
        .map_err(|err| format!("failed to parse tool `{tool_name}` arguments: {err}"))?;
    Ok(ToolPayload::ToolSearch { arguments })
}

fn build_function_tool_payload(
    tool_name: &ToolName,
    input: Option<JsonValue>,
) -> Result<ToolPayload, String> {
    let arguments = serialize_function_tool_arguments(tool_name, input)?;
    Ok(ToolPayload::Function { arguments })
}

fn serialize_function_tool_arguments(
    tool_name: &ToolName,
    input: Option<JsonValue>,
) -> Result<String, String> {
    match input {
        None => Ok("{}".to_string()),
        Some(JsonValue::Object(map)) => serde_json::to_string(&JsonValue::Object(map))
            .map_err(|err| format!("failed to serialize tool `{tool_name}` arguments: {err}")),
        Some(_) => Err(format!(
            "tool `{tool_name}` expects a JSON object for arguments"
        )),
    }
}

fn build_freeform_tool_payload(
    tool_name: &ToolName,
    input: Option<JsonValue>,
) -> Result<ToolPayload, String> {
    match input {
        Some(JsonValue::String(input)) => Ok(ToolPayload::Custom { input }),
        _ => Err(format!("tool `{tool_name}` expects a string input")),
    }
}
