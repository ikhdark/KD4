//! Owns decoding a function payload once per dispatch into typed arguments.

use std::future::Future;
use std::sync::Arc;

use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::AbsolutePathBufGuard;
use serde::Deserialize;
use serde_json::Value;

use crate::FunctionCallError;

const ARGUMENTS_REJECTED_BEFORE_EXECUTION: &str =
    "Arguments rejected before execution: a field does not satisfy the advertised contract.";
const ADVERTISED_FIELD_VALUE: &str = "a value accepted by the advertised field contract";
const CORRECT_FIELD_BY_ADVERTISED_TYPE: &str =
    "Correct this field using its advertised type, allowed values and bounds.";

/// Opens the refusal of arguments that are not valid JSON for their tool.
pub(crate) const UNPARSED_FUNCTION_ARGUMENTS: &str = "failed to parse function arguments: ";

pub(crate) fn unparsed_function_arguments(error: impl std::fmt::Display) -> String {
    format!("{UNPARSED_FUNCTION_ARGUMENTS}{error}")
}

pub(crate) fn function_arguments_required(tool: &str) -> String {
    format!("{tool} requires function arguments")
}

pub(crate) fn unsupported_payload(handler: &str) -> String {
    format!("{handler} handler received unsupported payload")
}

tokio::task_local! {
    static PARSED_FUNCTION_ARGUMENTS: ParsedFunctionArguments;
}

/// One parsed representation of a function payload for the lifetime of a
/// dispatch. Typed handlers deserialize from this value instead of reparsing
/// the original JSON text.
#[derive(Clone, Debug)]
pub(crate) struct ParsedFunctionArguments {
    raw: Arc<str>,
    value: Result<Arc<Value>, Arc<codex_protocol::tool_failure::ToolFailure>>,
}

impl ParsedFunctionArguments {
    pub(crate) fn from_payload(payload: &crate::tools::context::ToolPayload) -> Option<Self> {
        let crate::tools::context::ToolPayload::Function { arguments } = payload else {
            return None;
        };
        Some(Self::from_raw(arguments))
    }

    fn from_raw(arguments: &str) -> Self {
        // Admission, dispatch and typed handlers can enter nested parse scopes.
        // Reuse only an exact input match; a hook rewrite must parse anew.
        if let Ok(Some(parsed)) = PARSED_FUNCTION_ARGUMENTS
            .try_with(|parsed| (parsed.raw.as_ref() == arguments).then(|| parsed.clone()))
        {
            return parsed;
        }
        Self {
            raw: Arc::from(arguments),
            value: serde_json::from_str(arguments)
                .map(Arc::new)
                .map_err(|err| Arc::new(codex_protocol::tool_failure::ToolFailure::json_argument_error(&err))),
        }
    }

    pub(crate) fn value(&self) -> Result<&Value, &str> {
        self.checked_value().map_err(|failure| failure.message.as_str())
    }

    pub(crate) fn checked_value(&self) -> Result<&Value, &codex_protocol::tool_failure::ToolFailure> {
        self.value.as_deref().map_err(Arc::as_ref)
    }

    pub(super) fn deserialize<T>(&self, arguments: &str) -> Option<Result<T, FunctionCallError>>
    where
        T: for<'de> Deserialize<'de>,
    {
        if arguments != self.raw.as_ref() {
            return None;
        }
        Some(match &self.value {
            Ok(value) => deserialize_argument_value(value),
            Err(failure) => Err(FunctionCallError::structured(failure.as_ref().clone())),
        })
    }

    fn json_value(&self, arguments: &str) -> Option<Result<Value, String>> {
        (arguments == self.raw.as_ref()).then(|| {
            self.value
                .as_ref()
                .map(|value| value.as_ref().clone())
                .map_err(std::string::ToString::to_string)
        })
    }
}

pub(crate) async fn with_parsed_function_arguments<F>(
    parsed: Option<ParsedFunctionArguments>,
    future: F,
) -> F::Output
where
    F: Future,
{
    match parsed {
        Some(parsed) => PARSED_FUNCTION_ARGUMENTS.scope(parsed, future).await,
        None => future.await,
    }
}

pub(crate) fn parsed_function_argument_value(arguments: &str) -> Option<Result<Value, String>> {
    PARSED_FUNCTION_ARGUMENTS
        .try_with(|parsed| parsed.json_value(arguments))
        .ok()
        .flatten()
}

/// Get the exact dispatch JSON, decoding again only if no matching parse is in scope.
pub(crate) fn parse_function_argument_value(arguments: &str) -> Result<Value, FunctionCallError> {
    ParsedFunctionArguments::from_raw(arguments)
        .value
        .map(Arc::unwrap_or_clone)
        .map_err(|failure| FunctionCallError::structured(Arc::unwrap_or_clone(failure)))
}

pub(crate) fn parse_arguments<T>(arguments: &str) -> Result<T, FunctionCallError>
where
    T: for<'de> Deserialize<'de>,
{
    if let Some(parsed) = PARSED_FUNCTION_ARGUMENTS
        .try_with(|parsed| parsed.deserialize(arguments))
        .ok()
        .flatten()
    {
        return parsed;
    }
    ParsedFunctionArguments::from_raw(arguments).deserialize(arguments)
        .unwrap_or_else(|| panic!("fresh parsed arguments match their input"))
}

pub(super) fn deserialize_argument_value<T>(value: &Value) -> Result<T, FunctionCallError>
where
    T: for<'de> Deserialize<'de>,
{
    serde_path_to_error::deserialize(value).map_err(|error| {
        use serde_path_to_error::Segment;
        let mut path = String::new();
        for segment in error.path() {
            let name = match segment {
                Segment::Seq { index } => index.to_string(),
                Segment::Map { key } => key.clone(),
                Segment::Enum { .. } | Segment::Unknown => break,
            };
            path.push('/');
            path.push_str(&name.replace('~', "~0").replace('/', "~1"));
        }
        // Serde's error text can contain a rejected credential or source body.
        // The registry adds schema-derived expectations where available.
        let mut failure = codex_protocol::tool_failure::ToolFailure::no_effects(
        codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
            ARGUMENTS_REJECTED_BEFORE_EXECUTION,
        );
        failure.field_errors.push(codex_protocol::tool_failure::ToolFieldError {
            path, expected: ADVERTISED_FIELD_VALUE.into(),
            correction: CORRECT_FIELD_BY_ADVERTISED_TYPE.into(),
        });
        FunctionCallError::structured(failure)
    })
}

pub(super) fn parse_arguments_with_base_path<T>(
    arguments: &str,
    base_path: &AbsolutePathBuf,
) -> Result<T, FunctionCallError>
where
    T: for<'de> Deserialize<'de>,
{
    let _guard = AbsolutePathBufGuard::new(base_path);
    parse_arguments(arguments)
}
