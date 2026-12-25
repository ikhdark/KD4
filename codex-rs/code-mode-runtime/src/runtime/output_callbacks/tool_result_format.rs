//! Owns explicit formatting of a tool result.

use super::super::RuntimeState;
use super::super::value::throw_type_error;
use super::super::value::v8_value_to_json;

/// Explicit presentation for cloned, annotated or stored results. The caller
/// supplies the formatter; JSON shape never grants tool provenance.
pub(in crate::runtime) fn format_tool_result_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    const NAME_REQUIRED: &str = "format_tool_result requires an enabled tool name";
    const FORMAT_ERROR: &str = "failed to format result";

    let Some(name) = args.get(0).to_string(scope) else {
        throw_type_error(
            scope,
            "format_tool_result requires an enabled tool name and a result",
        );
        return;
    };
    let max_name_bytes = scope.get_slot::<RuntimeState>().map_or(0, |state| {
        state.enabled_tools.max_requested_name_bytes()
    });
    let Ok(name) = super::super::value::bounded_string(scope, name, max_name_bytes) else {
        throw_type_error(scope, NAME_REQUIRED);
        return;
    };
    let tool = scope.get_slot::<RuntimeState>().and_then(|state| {
        state
            .enabled_tools
            .resolve_requested_name(&name)
            .and_then(|index| state.enabled_tools.get(index))
            .map(|tool| tool.tool_name.clone())
    });
    let Some(tool) = tool else {
        throw_type_error(scope, NAME_REQUIRED);
        return;
    };
    let raw = match v8_value_to_json(scope, args.get(1)) {
        Ok(Some(raw)) => raw,
        _ => {
            throw_type_error(scope, "format_tool_result requires a serializable result");
            return;
        }
    };
    let Some(value) = super::super::value::json_to_v8(scope, &raw) else {
        throw_type_error(scope, FORMAT_ERROR);
        return;
    };
    if let Some(projected) = codex_code_mode_protocol::printed_tool_result(&tool, &raw)
        && let Err(error) =
            super::super::output_projection::register(scope, value, &raw, &projected, false)
    {
        throw_type_error(scope, &error);
        return;
    }
    match super::super::output_projection::stringify(scope, value) {
        Some(text) => retval.set(text.into()),
        None => throw_type_error(scope, FORMAT_ERROR),
    }
}
