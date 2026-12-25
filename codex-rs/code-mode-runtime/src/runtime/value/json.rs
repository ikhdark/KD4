//! Owns bounded conversion between V8 values and JSON.

use serde_json::Value as JsonValue;

use super::EXECUTION_TERMINATED_MESSAGE;
use super::MAX_PAYLOAD_BYTES;
use super::UNKNOWN_EXCEPTION;
use super::copy_string;
use super::error_text::value_to_error_text;
use super::payload_limit_error;

pub(in crate::runtime) fn v8_value_to_json(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> Result<Option<JsonValue>, String> {
    v8_value_to_json_with_limit(scope, value, MAX_PAYLOAD_BYTES).map_err(|error| match error {
        JsonConversionError::TooLarge => payload_limit_error(MAX_PAYLOAD_BYTES),
        JsonConversionError::Invalid(message) => message,
    })
}

pub(in crate::runtime) enum JsonConversionError {
    TooLarge,
    Invalid(String),
}

pub(in crate::runtime) fn v8_value_to_json_with_limit(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
) -> Result<Option<JsonValue>, JsonConversionError> {
    if scope.is_execution_terminating() {
        return Err(JsonConversionError::Invalid(
            EXECUTION_TERMINATED_MESSAGE.to_string(),
        ));
    }
    let tc = std::pin::pin!(v8::TryCatch::new(scope));
    let mut tc = tc.init();
    let encoded = super::super::output_projection::bounded_json_codec(&mut tc, value, max_bytes);
    if tc.is_execution_terminating() {
        return Err(JsonConversionError::Invalid(
            EXECUTION_TERMINATED_MESSAGE.to_string(),
        ));
    }
    if encoded.is_some_and(|value| value.is_null()) {
        return Err(JsonConversionError::TooLarge);
    }
    let Some(stringified) = encoded.and_then(|value| v8::Local::<v8::String>::try_from(value).ok())
    else {
        if tc.has_caught() {
            return Err(JsonConversionError::Invalid(
                tc.exception()
                    .map(|exception| value_to_error_text(&mut tc, exception))
                    .unwrap_or_else(|| UNKNOWN_EXCEPTION.to_string()),
            ));
        }
        return Ok(None);
    };
    if stringified.utf8_length(&tc) > max_bytes {
        return Err(JsonConversionError::TooLarge);
    }
    let json = copy_string(&mut tc, stringified);
    if has_reserved_json_object_key(&json) {
        return Err(JsonConversionError::Invalid(
            "failed to serialize JavaScript value: reserved JSON object key".to_string(),
        ));
    }
    serde_json::from_str(&json)
        .map(Some)
        .map_err(|err| {
            JsonConversionError::Invalid(format!("failed to serialize JavaScript value: {err}"))
        })
}

// Keep serde_json's raw-value and arbitrary-precision implementation keys out
// of JSON objects supplied by JavaScript, including pretty-printed helper
// evidence. Do not classify matching text in a string value as a key.
pub(super) fn has_reserved_json_object_key(json: &str) -> bool {
    fn reserved(key: &str) -> bool {
        matches!(
            key,
            "$serde_json::private::RawValue" | "$serde_json::private::Number"
        )
    }

    let bytes = json.as_bytes();
    if !json.contains("$serde_json::private::") && !bytes.contains(&b'\\') {
        return false;
    }
    let mut index = 0;
    let mut previous = b' ';
    while let Some(&byte) = bytes.get(index) {
        if byte == b'"' {
            let start = index;
            let mut escaped = false;
            index += 1;
            while let Some(&inner) = bytes.get(index) {
                match inner {
                    b'"' => break,
                    b'\\' => {
                        escaped = true;
                        index += 2;
                    }
                    _ => index += 1,
                }
            }
            if index >= bytes.len() {
                break;
            }
            if matches!(previous, b'{' | b',')
                && bytes[index + 1..].iter().find(|b| !b.is_ascii_whitespace()) == Some(&b':')
            {
                let spelling = &json[start + 1..index];
                if (!escaped && reserved(spelling))
                    || (escaped
                        && spelling.len() <= "$serde_json::private::RawValue".len() * 6
                        && serde_json::from_str::<String>(&json[start..=index])
                            .is_ok_and(|key| reserved(&key)))
                {
                    return true;
                }
            }
            previous = b'"';
        } else if !byte.is_ascii_whitespace() {
            previous = byte;
        }
        index += 1;
    }
    false
}

pub(in crate::runtime) fn json_to_v8<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: &JsonValue,
) -> Option<v8::Local<'s, v8::Value>> {
    let json = serde_json::to_string(value).ok()?;
    serialized_json_to_v8(scope, &json)
}

pub(in crate::runtime) fn serialized_json_to_v8<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    json: &str,
) -> Option<v8::Local<'s, v8::Value>> {
    if scope.is_execution_terminating() {
        return None;
    }
    let json = v8::String::new(scope, json)?;
    super::super::output_projection::json_codec(scope, json.into(), "parse")
}
