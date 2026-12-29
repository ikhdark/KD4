//! SQLite text representation shared by thread metadata writes and query filters.

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// Unit variants are stored as bare strings; structured variants retain their JSON.
pub fn encode<T: Serialize>(value: &T) -> String {
    match serde_json::to_value(value) {
        Ok(Value::String(s)) => s,
        Ok(other) => other.to_string(),
        Err(_) => String::new(),
    }
}

/// Accept JSON (including quoted strings) before trying a bare variant name.
/// The consumer decides whether an undecodable field has a fallback.
pub fn decode<T: DeserializeOwned>(value: &str) -> serde_json::Result<T> {
    serde_json::from_str(value).or_else(|_| serde_json::from_value(Value::String(value.to_owned())))
}
