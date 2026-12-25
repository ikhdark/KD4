//! Owns recording which layer each effective field came from under a lossless dotted key.

use std::collections::HashMap;

use toml::Value as TomlValue;

/// Lossless dotted map-key path. Non-bare keys are JSON quoted; array origins
/// use separate `[index]` components, never indistinguishable numeric keys.
#[expect(
    clippy::expect_used,
    reason = "serializing a string to JSON cannot fail"
)]
pub fn config_origin_key(path: &[&str]) -> String {
    path.iter().map(|key| {
        if !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')) {
            (*key).to_owned()
        } else {
            serde_json::to_string(key).expect("string serialization")
        }
    }).collect::<Vec<_>>().join(".")
}

pub(crate) fn record_origins<T: Clone>(
    value: &TomlValue,
    meta: &T,
    path: &mut Vec<String>,
    origins: &mut HashMap<String, T>,
) {
    match value {
        TomlValue::Table(table) if !table.is_empty() => {
            for (key, val) in table {
                path.push(config_origin_key(&[key]));
                record_origins(val, meta, path, origins);
                path.pop();
            }
        }
        TomlValue::Array(items) if !items.is_empty() => {
            for (idx, item) in items.iter().enumerate() {
                path.push(format!("[{idx}]"));
                record_origins(item, meta, path, origins);
                path.pop();
            }
        }
        _ => {
            if !path.is_empty() {
                origins.insert(path.join("."), meta.clone());
            }
        }
    }
}
