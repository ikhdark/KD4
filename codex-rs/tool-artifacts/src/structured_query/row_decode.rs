//! Owns decoding one framed record into a row holding only the requested pointers.

use std::collections::BTreeMap;

use serde_json::Value;
use serde_json::json;
use serde_json::value::RawValue;

use super::Result;
use super::err;

// Descend only through requested object keys. Leave unselected string payloads
// escaped and borrowed; indexes retain ordinary RFC6901 array semantics.
fn prune(raw: &RawValue, paths: &[&str]) -> Result<Value> {
    if paths.is_empty() {
        return Ok(Value::Null);
    }
    if !raw.get().starts_with('{') || paths.contains(&"") {
        return serde_json::from_str(raw.get()).map_err(err);
    }
    prune_object(serde_json::from_str(raw.get()).map_err(err)?, paths)
}

fn prune_object(map: BTreeMap<String, &RawValue>, paths: &[&str]) -> Result<Value> {
    let mut out = json!({});
    for (key, value) in map {
        let part = format!("/{}", key.replace('~', "~0").replace('/', "~1"));
        let tail: Vec<_> = paths
            .iter()
            .filter_map(|p| p.strip_prefix(&part))
            .filter(|p| p.is_empty() || p.starts_with('/'))
            .collect();
        if !tail.is_empty() {
            out[key] = prune(value, &tail)?;
        }
    }
    Ok(out)
}

pub(super) fn decode_row(buf: &[u8], begin: usize, paths: &[&str]) -> Result<Value> {
    let raw = if begin == 0 {
        buf.strip_prefix(&[239, 187, 191]).unwrap_or(buf)
    } else {
        buf
    };
    // An object map already validates the frame and keeps the last duplicate
    // before pruning. On a decode failure, use the original RawValue path:
    // frame syntax errors take precedence over map-local key diagnostics.
    if !paths.is_empty() && !paths.contains(&"")
        && raw.trim_ascii_start().starts_with(b"{")
        && let Ok(map) = serde_json::from_slice(raw)
    {
        return prune_object(map, paths);
    }
    prune(serde_json::from_slice(raw).map_err(err)?, paths)
}
