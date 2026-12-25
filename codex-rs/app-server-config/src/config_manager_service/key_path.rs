//! Owns the keyPath syntax that addresses one configuration value.

use toml::Value as TomlValue;

pub(super) const KEY_PATH_EMPTY: &str = "keyPath must not be empty";
const KEY_PATH_SEGMENT_EMPTY: &str = "keyPath segments must not be empty";

pub fn parse_key_path(path: &str) -> Result<Vec<String>, String> {
    const MAX_KEY_PATH_BYTES: usize = 4096;
    const MAX_KEY_PATH_SEGMENTS: usize = 64;
    if path.len() > MAX_KEY_PATH_BYTES {
        return Err(format!("keyPath must not exceed {MAX_KEY_PATH_BYTES} bytes"));
    }
    if path.trim().is_empty() {
        return Err(KEY_PATH_EMPTY.to_string());
    }

    let mut segments = Vec::new();
    let mut segment = String::new();
    let mut chars = path.chars();
    let mut quoted = false;
    let mut quote_closed = false;

    // Split on dots unless they appear inside a quoted segment. Bare segments
    // intentionally stay permissive so existing paths like `sample@catalog`
    // remain valid.
    while let Some(ch) = chars.next() {
        if quote_closed && ch != '.' {
            return Err("quoted keyPath segment must be followed by a dot or end of input".to_string());
        }
        match ch {
            '"' if segment.is_empty() && !quoted => quoted = true,
            '"' if quoted => {
                quoted = false;
                quote_closed = true;
            }
            '\\' if quoted => {
                // Quoted segments may escape punctuation that would otherwise
                // participate in parsing, such as `.` or `"`.
                let Some(escaped) = chars.next() else {
                    return Err("unterminated escape in keyPath".to_string());
                };
                segment.push(escaped);
            }
            '.' if !quoted => {
                if segment.is_empty() {
                    return Err(KEY_PATH_SEGMENT_EMPTY.to_string());
                }
                segments.push(std::mem::take(&mut segment));
                if segments.len() >= MAX_KEY_PATH_SEGMENTS {
                    return Err(format!("keyPath must not exceed {MAX_KEY_PATH_SEGMENTS} segments"));
                }
                quote_closed = false;
            }
            '"' => return Err("invalid quoted keyPath segment".to_string()),
            _ => segment.push(ch),
        }
    }

    if quoted {
        return Err("unterminated quoted keyPath segment".to_string());
    }
    if segment.is_empty() {
        return Err(KEY_PATH_SEGMENT_EMPTY.to_string());
    }

    segments.push(segment);
    Ok(segments)
}

pub(super) fn value_at_path<'a>(root: &'a TomlValue, segments: &[String]) -> Option<&'a TomlValue> {
    let mut current = root;
    for segment in segments {
        match current {
            TomlValue::Table(table) => {
                current = table.get(segment)?;
            }
            TomlValue::Array(items) => {
                let idx = segment.parse::<i64>().ok()?;
                let idx = usize::try_from(idx).ok()?;
                current = items.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(current)
}
