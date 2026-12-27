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
        state.emit_output(text_content_item(text, attribution));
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

/// `console.log(...)` and its siblings forward to `text(...)`, joining every
/// argument with one space the way a terminal would. Scripts written for Node
/// then produce model-visible output instead of a `console is not defined`
/// failure that costs a whole model round.
pub(super) fn console_log_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    if skip_output_conversion(scope, args.get(0)) {
        return;
    }
    let mut output = String::new();
    let mut attribution = OutputAttribution::default();
    for index in 0..args.length() {
        if index != 0 {
            if output.len() >= super::value::MAX_PAYLOAD_BYTES {
                throw_type_error(scope, &super::value::payload_limit_error(super::value::MAX_PAYLOAD_BYTES));
                return;
            }
            output.push(' ');
        }
        let offset = output.len();
        let remaining = super::value::MAX_PAYLOAD_BYTES.saturating_sub(offset);
        let mut argument_attribution = OutputAttribution::default();
        match super::value::serialize_console_text(
            scope,
            args.get(index),
            remaining,
            &mut argument_attribution,
        ) {
            Ok(text) => {
                output.push_str(&text);
                append_console_attribution(&mut attribution, argument_attribution, offset);
            }
            Err(error_text) => {
                throw_type_error(scope, &error_text);
                return;
            }
        }
    }
    if let Some(state) = scope.get_slot::<RuntimeState>() {
        state.emit_output(text_content_item(output, attribution));
    }
    retval.set(v8::undefined(scope).into());
}

fn text_content_item(text: String, attribution: OutputAttribution) -> FunctionCallOutputContentItem {
    if attribution.source_frames.is_empty() && attribution.search_records.is_empty() {
        FunctionCallOutputContentItem::InputText { text }
    } else {
        FunctionCallOutputContentItem::AttributedText { text, attribution }
    }
}

fn append_console_attribution(
    output: &mut OutputAttribution,
    argument: OutputAttribution,
    offset: usize,
) {
    const MAX_RECORDS: usize = 256;
    let frames_left = MAX_RECORDS.saturating_sub(output.source_frames.len());
    output.source_frames.extend(
        argument.source_frames.into_iter().take(frames_left).map(|mut frame| {
            frame.label_start += offset;
            frame.body_start += offset;
            frame.body_end += offset;
            frame
        }),
    );
    let records_left = MAX_RECORDS.saturating_sub(output.search_records.len());
    output.search_records.extend(
        argument.search_records.into_iter().take(records_left).map(|mut record| {
            record.start += offset;
            record.end += offset;
            record
        }),
    );
}

fn skip_output_conversion(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> bool {
    if scope.is_execution_terminating()
        || scope.get_slot::<RuntimeState>().is_some_and(|state| state.exit_requested)
    {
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
