//! Owns which integers JavaScript clients can represent exactly, and the request identifiers that keep to them.

use std::fmt;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

/// The largest integer that a client parsing JSON numbers as JavaScript
/// Numbers can still tell apart from its neighbors.
pub(crate) const MAX_JAVASCRIPT_SAFE_INTEGER: i64 = (1 << 53) - 1;

const INVALID_INTEGER_REQUEST_ID: &str =
    "numeric request IDs must be between -9007199254740991 and 9007199254740991; use a string ID outside this range";

/// A request identifier. Numeric IDs must be integers in the inclusive range
/// -9007199254740991 to 9007199254740991 (JavaScript safe integers).
/// Use a string ID outside this range to preserve identity in JavaScript clients.
#[derive(
    Debug, Clone, PartialEq, PartialOrd, Ord, Deserialize, Serialize, Hash, Eq, JsonSchema, TS,
)]
#[serde(untagged)]
pub enum RequestId {
    String(String),
    #[ts(type = "number")]
    Integer(
        #[serde(
            deserialize_with = "deserialize_request_id_integer",
            serialize_with = "serialize_request_id_integer"
        )]
        #[schemars(schema_with = "request_id_integer_schema")]
        i64,
    ),
}

fn request_id_integer_is_safe(value: i64) -> bool {
    (-MAX_JAVASCRIPT_SAFE_INTEGER..=MAX_JAVASCRIPT_SAFE_INTEGER).contains(&value)
}

fn deserialize_request_id_integer<'de, D>(deserializer: D) -> std::result::Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = i64::deserialize(deserializer)?;
    if !request_id_integer_is_safe(value) {
        return Err(serde::de::Error::custom(INVALID_INTEGER_REQUEST_ID));
    }
    Ok(value)
}

fn serialize_request_id_integer<S>(
    value: impl std::borrow::Borrow<i64>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    let value = *value.borrow();
    if !request_id_integer_is_safe(value) {
        return Err(serde::ser::Error::custom(INVALID_INTEGER_REQUEST_ID));
    }
    serializer.serialize_i64(value)
}

fn request_id_integer_schema(
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    let mut schema = i64::json_schema(generator).into_object();
    let validation = schema.number.get_or_insert_with(Default::default);
    validation.minimum = Some(-MAX_JAVASCRIPT_SAFE_INTEGER as f64);
    validation.maximum = Some(MAX_JAVASCRIPT_SAFE_INTEGER as f64);
    schema.into()
}

impl From<i64> for RequestId {
    /// Preserve integer identity, using a string outside the numeric wire range.
    fn from(value: i64) -> Self {
        if request_id_integer_is_safe(value) {
            Self::Integer(value)
        } else {
            Self::String(value.to_string())
        }
    }
}

impl fmt::Display for RequestId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::String(value) => f.write_str(value),
            Self::Integer(value) => write!(f, "{value}"),
        }
    }
}
