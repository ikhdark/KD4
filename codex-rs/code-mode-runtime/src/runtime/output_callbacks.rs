//! The text output callbacks.

mod images;
mod tool_result_format;

use codex_code_mode_protocol::FunctionCallOutputContentItem;
use codex_code_mode_protocol::OutputAttribution;

use super::RuntimeState;
use super::value::serialize_output_text;
use super::value::throw_type_error;
pub(super) use images::generated_image_callback;
pub(super) use images::image_callback;
pub(super) use tool_result_format::format_tool_result_callback;

pub(super) fn text_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let value = if args.length() == 0 {
        v8::undefined(scope).into()
    } else {
        args.get(0)
    };
    if skip_output_conversion(scope, value) {
        return;
    }
    let mut attribution = OutputAttribution::default();
    let text = match serialize_output_text(scope, value, &mut attribution) {
        Ok(text) => text,
        Err(error_text) => {
            throw_type_error(scope, &error_text);
            return;
        }
    };
    if let Some(state) = scope.get_slot::<RuntimeState>() {
        // Attribution holds offsets into the text, and source text is never command output.
        let text = if attribution.source_frames.is_empty() && attribution.search_records.is_empty() {
            state.printed_outputs.shorten_text(text)
        } else {
            text
        };
        state.emit_output(text_content_item(text, attribution));
    }
    for image in super::value::resource_images(scope, value) {
        if let Some(state) = scope.get_slot::<RuntimeState>() {
            state.emit_output(image);
        }
    }
    retval.set(v8::undefined(scope).into());
}

pub(super) fn checked_answer_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _: v8::ReturnValue<v8::Value>,
) {
    let value = args.get(0);
    if !value.is_string() || skip_output_conversion(scope, value) {
        return;
    }
    let mut attribution = OutputAttribution::default();
    match serialize_output_text(scope, value, &mut attribution) {
        Ok(text) => {
            if let Some(state) = scope.get_slot::<RuntimeState>() {
                attribution.checked_answer = true;
                state.emit_output(FunctionCallOutputContentItem::AttributedText { text, attribution });
            }
        }
        Err(error) => throw_type_error(scope, &error),
    }
}

fn text_content_item(text: String, attribution: OutputAttribution) -> FunctionCallOutputContentItem {
    if attribution.source_frames.is_empty() && attribution.search_records.is_empty() {
        FunctionCallOutputContentItem::InputText { text }
    } else {
        FunctionCallOutputContentItem::AttributedText { text, attribution }
    }
}

fn skip_output_conversion(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> bool {
    if scope.is_execution_terminating() {
        return true;
    }
    let bytes = v8::Local::<v8::String>::try_from(value)
        .map(|value| value.utf8_length(scope))
        .unwrap_or(0);
    let Some(state) = scope.get_slot::<RuntimeState>() else {
        return false;
    };
    let Some(event) = state.output_admission.reject_before_conversion(bytes) else {
        return false;
    };
    if let Some(event) = event {
        let _ = state.event_tx.send(event);
    }
    true
}
