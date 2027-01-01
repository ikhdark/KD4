//! Owns decoding a function payload once per dispatch into typed arguments.

use std::future::Future;
use std::sync::Arc;
use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::Value;

use codex_protocol::tool_failure::ToolFailure;

use crate::FunctionCallError;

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

/// `CoreToolRuntime::check_arguments` of a tool whose arguments are one type.
pub(crate) fn decoded_by<T>(arguments: &str) -> Result<(), ToolFailure>
where
    T: for<'de> Deserialize<'de>,
{
    parse_arguments::<T>(arguments).map(|_| ()).map_err(|error| error.failure())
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
        let code = codex_protocol::tool_failure::ToolFailureCode::InvalidInput;
        let located = |text: String| if path.is_empty() { text } else { format!("argument {path}: {text}") };
        match DecoderRefusal::without_rejected_value(error.inner()) {
            DecoderRefusal::Own(text) => super::argument_refusal(located(text), "argument_decoder"),
            DecoderRefusal::Type { text, expected } => {
                let mut failure = codex_protocol::tool_failure::ToolFailure::no_effects(code, located(text));
                if let Some(expected) = expected {
                    failure.field_errors.push(codex_protocol::tool_failure::ToolFieldError {
                        path, expected, correction: CORRECT_FIELD_BY_ADVERTISED_TYPE.into(),
                    });
                }
                FunctionCallError::structured(failure)
            }
        }
    })
}

/// What a decoder says without the value it rejected, which can be a credential or a source body.
enum DecoderRefusal {
    /// A sentence that KD4 wrote for this argument.
    Own(String),
    /// Serde's account of the type. The registry explains it by the advertised schema where it can.
    Type { text: String, expected: Option<String> },
}

impl DecoderRefusal {
    fn without_rejected_value(error: &serde_json::Error) -> Self {
        let text = error.to_string();
        let SerdeTexts { quoting, plain, before_expected } = &*SERDE_TEXTS;
        if plain.iter().any(|opening| text.starts_with(opening.as_str())) {
            return Self::Type { text, expected: None };
        }
        // The value stands between the opening and what the type accepts.
        let Some(opening) = quoting.iter().find(|opening| text.starts_with(opening.as_str())) else {
            return Self::Own(text);
        };
        let problem = opening.trim_end_matches([' ', ':', '`']);
        match text.rsplit_once(before_expected.as_str()) {
            Some((_, expected)) => {
                // Serde names the Rust type where the caller owes an object.
                let names_type = expected.starts_with("struct ") || expected.contains(" tagged enum ");
                let expected = if names_type { "an object" } else { expected };
                Self::Type {
                    text: format!("{problem}{before_expected}{expected}"),
                    expected: Some(expected.to_string()),
                }
            }
            None => Self::Type { text: problem.to_string(), expected: None },
        }
    }
}

/// How serde words its errors, read from the errors it builds: those that quote a value, and the rest.
struct SerdeTexts {
    quoting: [String; 5],
    plain: [String; 3],
    before_expected: String,
}

static SERDE_TEXTS: LazyLock<SerdeTexts> = LazyLock::new(|| {
    use serde::de::Error as _;
    use serde::de::Unexpected;
    use serde_json::Error;

    #[derive(Debug, Deserialize)]
    #[serde(untagged, rename = "\0")]
    enum NoForm {
        Nothing(()),
    }

    const VALUE: &str = "\0";
    let around_value = |error: Error, part: usize| {
        error.to_string().split(VALUE).nth(part).unwrap_or_default().to_string()
    };
    let wrong_type = || Error::invalid_type(Unexpected::Other(VALUE), &VALUE);
    let no_form = match NoForm::deserialize(&Value::Bool(true)) {
        Ok(form) => unreachable!("a boolean is no {form:?}"),
        Err(error) => error,
    };
    SerdeTexts {
        quoting: [
            around_value(wrong_type(), 0),
            around_value(Error::invalid_value(Unexpected::Other(VALUE), &VALUE), 0),
            around_value(Error::unknown_variant(VALUE, &[]), 0),
            around_value(Error::unknown_field(VALUE, &[]), 0),
            Error::invalid_length(0, &VALUE).to_string().split('0').next().unwrap_or_default().to_string(),
        ],
        plain: [
            around_value(Error::missing_field(VALUE), 0),
            around_value(Error::duplicate_field(VALUE), 0),
            around_value(no_form, 0),
        ],
        before_expected: around_value(wrong_type(), 1),
    }
});
