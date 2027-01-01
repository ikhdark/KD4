//! Owns refusing a payload that the registered tool cannot accept.

use codex_protocol::tool_failure::ToolFailure;
use codex_tools::ToolSpec;
use serde_json::Value;

use crate::FunctionCallError;
use crate::agent::task_capabilities::TypedToolClass;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::ParsedFunctionArguments;
use crate::tools::registry::catalog::RegisteredTool;

const FREEFORM_CALL_FORM: &str =
    "raw text in a custom/freeform tool call, not JSON function arguments";
const TOOL_SEARCH_CALL_FORM: &str =
    "a dedicated search payload via tool_search in Code Mode, not a direct function call";
const FUNCTION_CALL_FORM: &str =
    "JSON arguments in a function tool call, not raw custom/freeform text";
const ADVERTISED_CALL_FORM: &str = "the call format declared in its advertised tool schema";
const RETRY_DECLARED_FORMAT: &str = "The tool was not run; retry with the declared format.";

fn decoded_arguments(registered: &RegisteredTool, payload: &ToolPayload) -> Option<Result<(), ToolFailure>> {
    match payload {
        ToolPayload::Function { arguments } => registered.runtime().check_arguments(arguments),
        _ => None,
    }
}

/// Checked before the tool starts, so a refusal always means no effects.
pub(super) fn check_payload(
    registered: &RegisteredTool,
    invocation: &ToolInvocation,
    parsed_function_arguments: Option<&ParsedFunctionArguments>,
    validate_arguments: bool,
) -> Result<(), ToolFailure> {
    let tool_name = &invocation.tool_name;
    let external_tool = registered.authorization_class() == TypedToolClass::DynamicExternal;
    if !registered.runtime().matches_kind(&invocation.payload) {
        let expected = match registered.spec() {
            ToolSpec::Freeform(_) => {
                FREEFORM_CALL_FORM
            }
            ToolSpec::ToolSearch { .. } => {
                TOOL_SEARCH_CALL_FORM
            }
            ToolSpec::Function(_) => {
                FUNCTION_CALL_FORM
            }
            _ => ADVERTISED_CALL_FORM,
        };
        let message = format!(
            "tool {tool_name} invoked with incompatible payload; expected {expected}. {RETRY_DECLARED_FORMAT}"
        );
        return Err(
            codex_protocol::tool_failure::ToolFailure::no_effects(
                codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
                message,
            ),
        );
    }

    if validate_arguments
        && let Err(mut failure) = registered.code_mode_argument_preflight.validate(
            tool_name,
            registered.effective_input_schema(),
            &invocation.payload,
            parsed_function_arguments,
            !external_tool,
            decoded_arguments(registered, &invocation.payload),
        )
        && !fits_without_retired(registered, &invocation.payload)
    {
        // A sub-agent's misaddressed progress report gets the ancestor
        // policy rather than a schema error it would retry around.
        let refusal = (!external_tool
            && matches!(tool_name.name.as_str(), "send_message" | "followup_task"))
        .then(|| parsed_function_arguments.as_ref()?.value().ok())
        .flatten()
        .and_then(|arguments| {
            crate::tools::handlers::multi_agents_v2::ancestor_refusal(
                &invocation.step_context.turn,
                arguments,
            )
        });
        if let Some(message) = refusal {
            failure = codex_protocol::tool_failure::ToolFailure::no_effects(
                codex_protocol::tool_failure::ToolFailureCode::PermissionDenied, message,
            );
        }
        return Err(failure);
    }
    Ok(())
}

/// Whether only retired arguments keep the call from fitting the contract.
fn fits_without_retired(registered: &RegisteredTool, payload: &ToolPayload) -> bool {
    fn remove(value: &mut Value, retired: &[&str]) -> bool {
        match value {
            Value::Object(fields) => {
                let before = fields.len();
                fields.retain(|name, _| !retired.contains(&name.as_str()));
                let removed = fields.len() < before;
                fields.values_mut().fold(removed, |removed, field| remove(field, retired) || removed)
            }
            Value::Array(rows) => rows.iter_mut().fold(false, |removed, row| remove(row, retired) || removed),
            _ => false,
        }
    }
    let retired = registered.runtime().retired_arguments();
    let ToolPayload::Function { arguments } = payload else { return false };
    if retired.is_empty() {
        return false;
    }
    let Ok(mut value) = serde_json::from_str::<Value>(arguments) else { return false };
    if !remove(&mut value, retired) {
        return false;
    }
    let payload = ToolPayload::Function { arguments: value.to_string() };
    registered.code_mode_argument_preflight.validate(
        registered.tool_name(), registered.effective_input_schema(), &payload,
        ParsedFunctionArguments::from_payload(&payload).as_ref(), true, decoded_arguments(registered, &payload),
    ).is_ok()
}

/// Replaces a handler's argument rejection with the advertised contract's account of it.
pub(super) fn explain_handler_rejection(
    error: FunctionCallError,
    registered: &RegisteredTool,
    payload: &ToolPayload,
    parsed_function_arguments: Option<&ParsedFunctionArguments>,
    validate_arguments: bool,
) -> FunctionCallError {
    // The decoder of a direct native call decides what it accepts,
    // which can be more than the schema shows. Explain only an
    // established no-effects argument rejection, before logging it.
    // A handler's own refusal of accepted arguments keeps its reason.
    if !validate_arguments
        && matches!(&error, FunctionCallError::Structured(failure)
            if failure.code == codex_protocol::tool_failure::ToolFailureCode::InvalidInput
            && failure.effects == codex_protocol::tool_failure::ToolEffectsState::None
            && !failure.is_handler_refusal())
        && let Err(failure) = registered.code_mode_argument_preflight.validate(
            registered.tool_name(), registered.effective_input_schema(), payload,
            parsed_function_arguments, true, decoded_arguments(registered, payload),
        )
    {
        return FunctionCallError::structured(failure);
    }
    error
}
