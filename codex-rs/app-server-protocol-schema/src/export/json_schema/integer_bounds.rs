//! Owns the range checks for fixed-width integers.

use serde_json::Map;
use serde_json::Value;

use super::traversal::for_each_schema_child_mut;

/// Schemars' machine-width formats are annotations, not Draft-07 range checks.
pub(in crate::export) fn constrain_fixed_width_integers(schema: &mut Value) {
    if let Some(object) = schema.as_object_mut()
        && object.get("type").is_some_and(|kind| {
            kind.as_str() == Some("integer")
                || kind.as_array().is_some_and(|kinds| {
                    kinds.iter().any(|kind| kind.as_str() == Some("integer"))
                })
        })
    {
        let bounds = match object.get("format").and_then(Value::as_str) {
            Some("int8") => Some((i64::from(i8::MIN), i8::MAX as u64)),
            Some("int16") => Some((i64::from(i16::MIN), i16::MAX as u64)),
            Some("int32") => Some((i64::from(i32::MIN), i32::MAX as u64)),
            Some("int64") => Some((i64::MIN, i64::MAX as u64)),
            Some("uint8") => Some((0, u64::from(u8::MAX))),
            Some("uint16") => Some((0, u64::from(u16::MAX))),
            Some("uint32") => Some((0, u64::from(u32::MAX))),
            Some("uint64") => Some((0, u64::MAX)),
            Some("uint") => Some((0, usize::MAX as u64)),
            _ => None,
        };
        if let Some((min, max)) = bounds {
            enforce_integer_bound(object, "minimum", Value::from(min), std::cmp::Ordering::is_gt);
            enforce_integer_bound(object, "maximum", Value::from(max), std::cmp::Ordering::is_lt);
        }
    }
    for_each_schema_child_mut(schema, true, &mut constrain_fixed_width_integers);
}

fn enforce_integer_bound(
    object: &mut Map<String, Value>,
    keyword: &str,
    bound: Value,
    is_stricter: impl FnOnce(std::cmp::Ordering) -> bool,
) {
    fn exact_integer(value: &Value) -> Option<i128> {
        value
            .as_i64()
            .map(i128::from)
            .or_else(|| value.as_u64().map(i128::from))
    }

    let order = object.get(keyword).and_then(|existing| {
        match (exact_integer(existing), exact_integer(&bound)) {
            (Some(existing), Some(bound)) => Some(existing.cmp(&bound)),
            // Schemars' explicit range attributes may use floating-point values.
            _ => existing.as_f64()?.partial_cmp(&bound.as_f64()?),
        }
    });
    if !order.is_some_and(is_stricter) {
        // Keep the integer representation exact, particularly at the 64-bit limits.
        object.insert(keyword.into(), bound);
    }
}
