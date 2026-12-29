//! What a schema node accepts, and how to correct a value that it rejected.

use codex_protocol::nonblank_text::NONBLANK_TEXT_SCHEMA_PATTERN;
use jsonschema::error::ValidationErrorKind;
use serde_json::Value;

use super::bounded_preflight_diagnostic;

const ALLOWED_VALUES: &str = "allowed values: ";
const NOT_BLANK: &str = "not blank";
const CHOOSE_ALLOWED_VALUE: &str = "Choose one of the allowed values.";
const MATCH_PATTERN: &str = "Write the value so that it matches the pattern.";
const MATCH_EXPECTED: &str = "Change this value to the expected one.";

/// Keywords that say by themselves what one value must be.
const CONSTRAINTS: [&str; 15] = [
    "minimum", "exclusiveMinimum", "maximum", "exclusiveMaximum", "multipleOf", "minLength", "maxLength", "pattern",
    "format", "minItems", "maxItems", "uniqueItems", "minProperties", "maxProperties", "not",
];

/// Whether `accepted_value` covers a violation of this keyword.
pub(super) fn states(keyword: &str) -> bool {
    matches!(keyword, "type" | "enum" | "const") || CONSTRAINTS.contains(&keyword)
}

pub(super) fn allowed_values(values: &Value) -> String {
    format!("{ALLOWED_VALUES}{}", bounded_preflight_diagnostic(values))
}

/// The accepted type or values with every simple limit, such as
/// `type integer, minimum 60000`. None when the node states none of them.
pub(super) fn accepted_value(node: &Value) -> Option<String> {
    if let Some(values) = node.get("enum") {
        return Some(allowed_values(values));
    }
    if let Some(value) = node.get("const") {
        return Some(allowed_values(&Value::Array(vec![value.clone()])));
    }
    let kinds = match node.get("type") {
        Some(Value::Array(kinds)) => kinds.iter().filter_map(Value::as_str).collect::<Vec<_>>(),
        kind => kind.and_then(Value::as_str).into_iter().collect(),
    };
    let kind = (!kinds.is_empty()).then(|| format!("type {}", kinds.join(" or ")));
    let limits = CONSTRAINTS.iter().filter_map(|keyword| Some(match (*keyword, node.get(*keyword)?) {
        ("pattern", Value::String(pattern)) if pattern == NONBLANK_TEXT_SCHEMA_PATTERN => NOT_BLANK.to_string(),
        (keyword, Value::String(value)) => format!("{keyword} {value}"),
        (keyword, value) => format!("{keyword} {value}"),
    }));
    let parts = kind.into_iter().chain(limits).collect::<Vec<_>>();
    (!parts.is_empty()).then(|| bounded_preflight_diagnostic(parts.join(", ")))
}

/// Names the change, not the rejected value.
pub(super) fn correction(error: &jsonschema::ValidationError<'_>, expected: &str) -> String {
    match error.kind() {
        ValidationErrorKind::Type { .. } => {
            format!("The call sent {}; this field takes {expected}.", sent_type(error.instance()))
        }
        ValidationErrorKind::Enum { .. } | ValidationErrorKind::Constant { .. } => CHOOSE_ALLOWED_VALUE.into(),
        ValidationErrorKind::Minimum { limit } => format!("Raise this value to at least {limit}."),
        ValidationErrorKind::ExclusiveMinimum { limit } => format!("Raise this value above {limit}."),
        ValidationErrorKind::Maximum { limit } => format!("Lower this value to at most {limit}."),
        ValidationErrorKind::ExclusiveMaximum { limit } => format!("Lower this value below {limit}."),
        ValidationErrorKind::MinItems { limit } => format!("Send {limit} or more items."),
        ValidationErrorKind::MaxItems { limit } => format!("Send at most {limit} items."),
        ValidationErrorKind::MinLength { limit } => format!("Send {limit} or more characters."),
        ValidationErrorKind::MaxLength { limit } => format!("Shorten this text to at most {limit} characters."),
        ValidationErrorKind::MinProperties { limit } => format!("Send {limit} or more fields."),
        ValidationErrorKind::MaxProperties { limit } => format!("Send at most {limit} fields."),
        ValidationErrorKind::Pattern { pattern } if pattern == NONBLANK_TEXT_SCHEMA_PATTERN => {
            "Send text that is not blank.".into()
        }
        ValidationErrorKind::Pattern { .. } => MATCH_PATTERN.into(),
        _ => MATCH_EXPECTED.into(),
    }
}

fn sent_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}