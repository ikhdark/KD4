//! Owns applying a hook's updated command to a tool call's arguments.

use codex_command_analysis::command_shape::CommandInvocation;
use serde_json::Map;
use serde_json::Value;

use crate::FunctionCallError;
use crate::tools::EXEC_COMMAND_TOOL_NAME;
use crate::tools::registry::rewritten_arguments_not_serialized;
use super::function_arguments::parse_arguments;

pub(super) fn updated_hook_command(updated_input: &Value) -> Result<&str, FunctionCallError> {
    updated_input
        .get("command")
        .and_then(Value::as_str)
        .ok_or_else(codex_command_analysis::command_shape::missing_updated_command)
}

fn rewrite_function_arguments(
    arguments: &str,
    rewrite: impl FnOnce(&mut Map<String, Value>),
) -> Result<String, FunctionCallError> {
    let mut arguments: Value = parse_arguments(arguments)?;
    let Value::Object(arguments) = &mut arguments else {
        return Err(FunctionCallError::RespondToModel(format!(
            "{EXEC_COMMAND_TOOL_NAME} arguments must be an object"
        )));
    };
    rewrite(arguments);
    serde_json::to_string(&arguments).map_err(|err| rewritten_arguments_not_serialized(EXEC_COMMAND_TOOL_NAME, &err))
}

pub(super) fn rewrite_function_command_invocation(
    arguments: &str,
    command_invocation: &CommandInvocation,
    updated_input: &Value,
) -> Result<String, FunctionCallError> {
    let updated_invocation =
        command_invocation.with_updated_hook_input(EXEC_COMMAND_TOOL_NAME, updated_input)?;
    if &updated_invocation == command_invocation {
        return Ok(arguments.to_string());
    }

    match updated_invocation {
        CommandInvocation::Script(script) => {
            rewrite_function_arguments(arguments, |arguments| {
                arguments.insert("cmd".to_string(), Value::String(script));
            })
        }
        CommandInvocation::PowerShellScript(script_body) => {
            rewrite_function_arguments(arguments, |arguments| {
                arguments.insert("script_body".to_string(), Value::String(script_body));
            })
        }
        CommandInvocation::Argv { program, args } => {
            rewrite_function_arguments(arguments, |arguments| {
                arguments.insert("program".to_string(), Value::String(program));
                arguments.insert(
                    "args".to_string(),
                    Value::Array(args.into_iter().map(Value::String).collect()),
                );
            })
        }
    }
}
