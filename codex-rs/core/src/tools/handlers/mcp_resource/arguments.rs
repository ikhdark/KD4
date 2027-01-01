//! Owns which MCP resource tool arguments are accepted.

use codex_mcp::McpConnectionManager;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::FunctionCallError;
use crate::tools::context::ToolPayload;
// Argument, selector and access refusals are decided before any request reaches
// an MCP server, so they settle with no effects. A failure after a request may
// have been sent keeps unknown effects: the server's are unknown.
use crate::tools::handlers::refusals::settled_recovery_failure;
use crate::tools::handlers::unsupported_payload;
use crate::tools::handlers::unparsed_function_arguments;

fn ensure_cursor_has_server(
    server: Option<&str>,
    cursor: Option<&str>,
) -> Result<(), FunctionCallError> {
    if server.is_none() && cursor.is_some() {
        Err(settled_recovery_failure(FunctionCallError::RespondToModel(
            "cursor can only be used when a server is specified".to_string(),
        )))
    } else {
        Ok(())
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct ListResourcesArgs {
    /// Lists entries from all servers if not specified.
    #[serde(default)]
    pub(super) server: Option<String>,
    #[serde(default)]
    pub(super) cursor: Option<String>,
}

impl ListResourcesArgs {
    pub(super) fn normalize(self) -> Result<Self, FunctionCallError> {
        let server = validate_optional_selector("server", self.server)?
            .map(|server| server.trim().to_string());
        let cursor = validate_optional_selector("cursor", self.cursor)?;
        ensure_cursor_has_server(server.as_deref(), cursor.as_deref())?;
        Ok(Self { server, cursor })
    }
}

/// The configured name of the server that Astra means.
pub(super) fn known_server(manager: &McpConnectionManager, name: &str) -> Result<String, FunctionCallError> {
    manager.resource_server_name(name).map_err(|error| {
        settled_recovery_failure(FunctionCallError::RespondToModel(error.to_string()))
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReadResourceArgs {
    pub(super) server: String,
    pub(super) uri: String,
}

pub(super) fn normalize_required_string(field: &str, value: String) -> Result<String, FunctionCallError> {
    let value = value.trim();
    if value.is_empty() {
        return Err(settled_recovery_failure(FunctionCallError::RespondToModel(format!(
            "{field} must be provided"
        ))));
    }
    Ok(value.to_string())
}

// Only the server name is normalized. Cursor bytes are opaque.
fn validate_optional_selector(
    field: &str,
    value: Option<String>,
) -> Result<Option<String>, FunctionCallError> {
    value
        .map(|value| {
            if value.trim().is_empty() {
                Err(settled_recovery_failure(FunctionCallError::RespondToModel(format!(
                    "{field} must not be blank; omit it to use the default behavior"
                ))))
            } else {
                Ok(value)
            }
        })
        .transpose()
}

fn argument_error(err: impl std::fmt::Display) -> FunctionCallError {
    settled_recovery_failure(FunctionCallError::RespondToModel(unparsed_function_arguments(err)))
}

pub(super) fn parse_arguments(payload: &ToolPayload, tool: &str) -> Result<Option<Value>, FunctionCallError> {
    let ToolPayload::Function { arguments } = payload else {
        return Err(settled_recovery_failure(FunctionCallError::RespondToModel(unsupported_payload(tool))));
    };
    if arguments.trim().is_empty() {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(arguments).map_err(argument_error)?;
    Ok((!value.is_null()).then_some(value))
}

pub(super) fn take_selector<T: DeserializeOwned>(
    selectors: &mut Option<Value>,
    key: &str,
) -> Result<Option<T>, FunctionCallError> {
    selectors
        .as_mut()
        .and_then(Value::as_object_mut)
        .and_then(|object| object.remove(key))
        .map(serde_json::from_value)
        .transpose()
        .map_err(argument_error)
}

pub(super) fn parse_args<T>(arguments: Option<Value>) -> Result<T, FunctionCallError>
where
    T: DeserializeOwned,
{
    let value = arguments.ok_or_else(|| argument_error("expected value"))?;
    serde_json::from_value(value).map_err(argument_error)
}

pub(super) fn parse_args_with_default<T>(arguments: Option<Value>) -> Result<T, FunctionCallError>
where
    T: DeserializeOwned + Default,
{
    match arguments {
        Some(value) => parse_args(Some(value)),
        None => Ok(T::default()),
    }
}
