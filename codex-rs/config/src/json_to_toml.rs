use std::io;

use serde_json::Value as JsonValue;
use toml::Value as TomlValue;

/// Converts a JSON configuration override into the TOML value model used by config layers.
///
/// Returns an invalid-input error with the location of the first value TOML cannot represent.
pub fn json_to_toml(value: JsonValue) -> io::Result<TomlValue> {
    convert(value, &mut String::from("$"))
}

fn invalid(path: &str, reason: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("{path}: {reason}"))
}

fn convert(value: JsonValue, path: &mut String) -> io::Result<TomlValue> {
    Ok(match value {
        JsonValue::Null => return Err(invalid(path, "JSON null has no TOML equivalent")),
        JsonValue::Bool(value) => TomlValue::Boolean(value),
        JsonValue::Number(value) => {
            if let Some(integer) = value.as_i64() {
                TomlValue::Integer(integer)
            } else {
                // serde_json retains arbitrary-precision numbers. as_f64() can
                // also round integer tokens, so only call it for float syntax.
                let spelling = value.to_string();
                if spelling.contains(['.', 'e', 'E']) {
                    let float = value.as_f64().ok_or_else(|| {
                        invalid(path, "JSON float is outside the finite TOML float range")
                    })?;
                    TomlValue::Float(float)
                } else {
                    return Err(invalid(
                        path,
                        "JSON integer is outside the TOML signed 64-bit range",
                    ));
                }
            }
        }
        JsonValue::String(value) => TomlValue::String(value),
        JsonValue::Array(values) => {
            let original_len = path.len();
            let values = values
                .into_iter()
                .enumerate()
                .map(|(index, value)| {
                    path.push_str(&format!("[{index}]"));
                    let converted = convert(value, path);
                    path.truncate(original_len);
                    converted
                })
                .collect::<io::Result<_>>()?;
            TomlValue::Array(values)
        }
        JsonValue::Object(values) => {
            let original_len = path.len();
            let values = values
                .into_iter()
                .map(|(key, value)| {
                    path.push_str(&format!("[{key:?}]"));
                    let converted = convert(value, path);
                    path.truncate(original_len);
                    Ok((key, converted?))
                })
                .collect::<io::Result<_>>()?;
            TomlValue::Table(values)
        }
    })
}
