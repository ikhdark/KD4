//! Owns the image output callbacks.

use codex_code_mode_protocol::FunctionCallOutputContentItem;

use super::skip_output_conversion;
use super::super::RuntimeState;
use super::super::value::normalize_output_image;
use super::super::value::throw_type_error;

pub(in crate::runtime) fn image_callback<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments<'s>,
    mut retval: v8::ReturnValue<'s, v8::Value>,
) {
    let value = if args.length() == 0 {
        v8::undefined(scope).into()
    } else {
        args.get(0)
    };
    let detail = (args.length() >= 2).then(|| args.get(1));
    let detail_override = match super::super::value::parse_image_detail_value(scope, detail) {
        Ok(detail) => detail,
        Err(error) => {
            throw_type_error(scope, &error);
            return;
        }
    };
    let image_item = match normalize_output_image(scope, value, detail_override) {
        Ok(image_item) => image_item,
        Err(()) => return,
    };
    if let Some(state) = scope.get_slot::<RuntimeState>()
        && !state.opened_images.is_shown(&image_item)
    {
        state.emit_output(image_item);
    }
    retval.set(v8::undefined(scope).into());
}

pub(in crate::runtime) fn generated_image_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let value = if args.length() == 0 {
        v8::undefined(scope).into()
    } else {
        args.get(0)
    };
    let image_item = match normalize_output_image(scope, value, /*detail_override*/ None) {
        Ok(image_item) => image_item,
        Err(()) => return,
    };
    if scope.get_slot::<RuntimeState>().is_some_and(|state| state.opened_images.is_shown(&image_item)) {
        retval.set(v8::undefined(scope).into());
        return;
    }
    let output_hint = match generated_image_output_hint(scope, value) {
        Ok(output_hint) => output_hint,
        Err(error_text) => {
            throw_type_error(scope, &error_text);
            return;
        }
    };
    if let Some(state) = scope.get_slot::<RuntimeState>() {
        state.emit_output(image_item);
    }
    if let Some(output_hint) = output_hint
        && !skip_output_conversion(scope, output_hint.into())
    {
        let text = match super::super::value::bounded_string(
            scope,
            output_hint,
            super::super::MAX_BUFFERED_OUTPUT_BYTES,
        ) {
            Ok(text) => text,
            Err(error_text) => {
                throw_type_error(scope, &error_text);
                return;
            }
        };
        if let Some(state) = scope.get_slot::<RuntimeState>() {
            state.emit_output(FunctionCallOutputContentItem::InputText { text });
        }
    }
    retval.set(v8::undefined(scope).into());
}

fn generated_image_output_hint<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
) -> Result<Option<v8::Local<'s, v8::String>>, String> {
    let object = v8::Local::<v8::Object>::try_from(value)
        .map_err(|_| "generatedImage expects an image generation result object".to_string())?;
    let key = v8::String::new(scope, "output_hint")
        .ok_or_else(|| "failed to allocate generatedImage helper keys".to_string())?;
    let output_hint = object
        .get(scope, key.into())
        .ok_or_else(|| "failed to read generatedImage output_hint".to_string())?;
    if output_hint.is_undefined() {
        return Ok(None);
    }
    let output_hint = v8::Local::<v8::String>::try_from(output_hint)
        .map_err(|_| "generatedImage output_hint must be a string when provided".to_string())?;
    if output_hint.utf8_length(scope) > super::super::MAX_BUFFERED_OUTPUT_BYTES {
        return Err(super::super::value::payload_limit_error(super::super::MAX_BUFFERED_OUTPUT_BYTES));
    }
    // Validate once, but keep the V8 handle until the image is charged. The
    // text admission guard can then reject a hint without copying its payload.
    Ok(Some(output_hint))
}
