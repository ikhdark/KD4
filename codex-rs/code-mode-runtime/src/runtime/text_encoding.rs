//! Owns the native UTF-8 conversions behind TextEncoder, TextDecoder and the
//! bundled helpers' byte counts.

use super::value::throw_type_error;

const STRING_REQUIRED: &str = "expected a string";
const DECODED_TEXT_TOO_LONG: &str = "Invalid string length";
const BUFFER_ALLOCATION_FAILED: &str = "Array buffer allocation failed";

/// (string) => its exact UTF-8 length. A lone surrogate counts as U+FFFD.
pub(super) fn utf8_length_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let Ok(text) = v8::Local::<v8::String>::try_from(args.get(0)) else {
        return throw_type_error(scope, STRING_REQUIRED);
    };
    // A V8 string holds fewer than 2^30 units of at most three bytes each.
    match u32::try_from(text.utf8_length(scope)) {
        Ok(length) => retval.set_uint32(length),
        Err(_) => throw_range_error(scope, DECODED_TEXT_TOO_LONG),
    }
}

/// (string) => a new Uint8Array of its UTF-8 bytes.
pub(super) fn encode_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let Ok(text) = v8::Local::<v8::String>::try_from(args.get(0)) else {
        return throw_type_error(scope, STRING_REQUIRED);
    };
    let length = text.utf8_length(scope);
    let Some(bytes) = v8::ArrayBuffer::maybe_new(scope, length)
        .and_then(|buffer| v8::Uint8Array::new(scope, buffer, 0, length))
    else {
        return throw_range_error(scope, BUFFER_ALLOCATION_FAILED);
    };
    write_whole_characters(scope, text, bytes);
    retval.set(bytes.into());
}

/// (string, Uint8Array) => {read, written}, counting UTF-16 units and bytes.
pub(super) fn encode_into_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let Ok(text) = v8::Local::<v8::String>::try_from(args.get(0)) else {
        return throw_type_error(scope, STRING_REQUIRED);
    };
    let Ok(destination) = v8::Local::<v8::Uint8Array>::try_from(args.get(1)) else {
        return throw_type_error(scope, "expected a Uint8Array");
    };
    let (read, written) = write_whole_characters(scope, text, destination);
    let result = v8::Object::new(scope);
    for (name, count) in [("read", read), ("written", written)] {
        let Some(name) = v8::String::new(scope, name) else { return };
        let count = v8::Number::new(scope, count as f64);
        let _ = result.create_data_property(scope, name.into(), count.into());
    }
    retval.set(result.into());
}

/// Fills the view with as many whole characters as fit and returns the UTF-16
/// units read and the bytes written.
fn write_whole_characters(
    scope: &mut v8::PinScope<'_, '_>,
    text: v8::Local<'_, v8::String>,
    destination: v8::Local<'_, v8::Uint8Array>,
) -> (usize, usize) {
    let length = destination.byte_length();
    if length == 0 {
        return (0, 0);
    }
    // SAFETY: `data` moves a small view's bytes off the V8 heap, so flattening
    // the string cannot relocate them. The view keeps its buffer alive, and no
    // JavaScript runs that could detach, resize or write it meanwhile.
    let bytes = unsafe { std::slice::from_raw_parts_mut(destination.data().cast::<u8>(), length) };
    let mut read = 0;
    let written =
        text.write_utf8_v2(scope, bytes, v8::WriteFlags::kReplaceInvalidUtf8, Some(&mut read));
    (read, written)
}

/// (Uint8Array) => how many of its last bytes start a character that more input
/// could still complete.
pub(super) fn incomplete_tail_callback(
    _scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let mut storage = [0; v8::TYPED_ARRAY_MAX_SIZE_IN_HEAP];
    let tail = v8::Local::<v8::Uint8Array>::try_from(args.get(0))
        .map_or(0, |view| incomplete_tail(view.get_contents(&mut storage)));
    retval.set_uint32(tail);
}

fn incomplete_tail(bytes: &[u8]) -> u32 {
    // A lead byte never continues an earlier character, so the last one within
    // three bytes of the end decides alone.
    for length in 1..=3 {
        let Some(start) = bytes.len().checked_sub(length as usize) else { break };
        if !matches!(bytes[start], 0x80..=0xbf) {
            return match std::str::from_utf8(&bytes[start..]) {
                Err(error) if error.valid_up_to() == 0 && error.error_len().is_none() => length,
                _ => 0,
            };
        }
    }
    0
}

/// (Uint8Array, fatal) => its text, or undefined for invalid bytes when fatal.
/// Otherwise each maximal invalid subpart becomes one U+FFFD.
pub(super) fn decode_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let Ok(view) = v8::Local::<v8::Uint8Array>::try_from(args.get(0)) else {
        return throw_type_error(scope, "expected a Uint8Array");
    };
    let mut storage = [0; v8::TYPED_ARRAY_MAX_SIZE_IN_HEAP];
    let bytes = view.get_contents(&mut storage);
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => std::borrow::Cow::Borrowed(text),
        Err(_) if args.get(1).is_true() => return,
        Err(_) => String::from_utf8_lossy(bytes),
    };
    match v8::String::new_from_utf8(scope, text.as_bytes(), v8::NewStringType::Normal) {
        Some(text) => retval.set(text.into()),
        None => throw_range_error(scope, DECODED_TEXT_TOO_LONG),
    }
}

fn throw_range_error(scope: &mut v8::PinScope<'_, '_>, message: &str) {
    // As in throw_type_error, an exception must not replace termination.
    if scope.is_execution_terminating() {
        return;
    }
    if let Some(message) = v8::String::new(scope, message) {
        let error = v8::Exception::range_error(scope, message);
        scope.throw_exception(error);
    }
}
