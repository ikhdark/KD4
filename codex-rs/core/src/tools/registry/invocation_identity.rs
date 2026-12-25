//! Owns the canonical identity of a tool invocation.

use codex_config::schema::canonicalize as canonicalize_json;
use serde_json::Value;

use crate::session::turn_context::TurnContext;
use crate::tools::context::ToolPayload;
use crate::tools::handlers::ParsedFunctionArguments;

pub(crate) fn authorized_tool_invocation_sha256(
    turn: &TurnContext,
    payload: &ToolPayload,
    parsed_function_arguments: Option<&ParsedFunctionArguments>,
) -> Option<String> {
    let invocation_hash = canonical_tool_invocation_sha256(payload, parsed_function_arguments)?;
    serde_json::to_vec(&(
        invocation_hash,
        turn.cwd(),
        turn.permission_profile(),
        turn.approval_policy.get(),
    ))
    .ok()
    .map(|bytes| crate::tool_history::sha256(&bytes))
}

pub(crate) fn canonical_tool_invocation_sha256(
    payload: &ToolPayload,
    parsed_function_arguments: Option<&ParsedFunctionArguments>,
) -> Option<String> {
    let value = canonical_tool_invocation_value(payload, parsed_function_arguments)?;
    Some(crate::tool_history::sha256(&serde_json::to_vec(&value).ok()?))
}

pub(crate) fn canonical_tool_invocation_value(
    payload: &ToolPayload,
    parsed_function_arguments: Option<&ParsedFunctionArguments>,
) -> Option<Value> {
    let value = match payload {
        ToolPayload::Function { arguments } => {
            let parsed = match parsed_function_arguments {
                Some(parsed) => parsed.value().ok().map(canonicalize_json),
                None => serde_json::from_str::<Value>(arguments)
                    .ok().map(|value| canonicalize_json(&value)),
            };
            match parsed {
                Some(value) => serde_json::json!({"kind": "function", "arguments": value}),
                None => serde_json::json!({"kind": "function_unparsed", "arguments": arguments}),
            }
        },
        ToolPayload::ToolSearch { arguments } => serde_json::json!({
            "kind": "tool_search",
            "arguments": canonicalize_json(&serde_json::to_value(arguments).ok()?),
        }),
        ToolPayload::Custom { input } => serde_json::json!({
            "kind": "custom",
            // Freeform grammars own their text semantics. JSON-shaped text is
            // not permission to equate distinct raw invocations for replay or
            // failure resolution.
            "input": input,
        }),
    };
    Some(canonicalize_json(&value))
}
