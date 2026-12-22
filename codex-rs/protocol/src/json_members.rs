use serde_json::Value;

/// The supplied value must be the result of parsing the same JSON text.
pub(crate) fn has_unique_keys(text: &str, parsed: &Value) -> bool {
    fn members(value: &Value) -> usize {
        match value {
            Value::Object(map) => map.len() + map.values().map(members).sum::<usize>(),
            Value::Array(items) => items.iter().map(members).sum(),
            _ => 0,
        }
    }

    // In validated JSON every colon outside strings introduces one member.
    // Count before key collapse, including nested and escaped duplicate keys.
    let mut bytes = text.bytes();
    let mut quoted = false;
    let mut count = 0;
    while let Some(byte) = bytes.next() {
        match byte {
            b'\\' if quoted => {
                let _ = bytes.next();
            }
            b'"' => quoted = !quoted,
            b':' if !quoted => count += 1,
            _ => {}
        }
    }
    count == members(parsed)
}
