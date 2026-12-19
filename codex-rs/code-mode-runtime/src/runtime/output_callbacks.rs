use codex_code_mode_protocol::FunctionCallOutputContentItem;
use codex_code_mode_protocol::OutputAttribution;

use super::RuntimeState;
use super::value::normalize_output_image;
use super::value::serialize_output_text;
use super::value::throw_type_error;
use super::value::v8_value_to_json;

/// Explicit presentation for cloned, annotated or stored results. The caller
/// supplies the formatter; JSON shape never grants tool provenance.
pub(super) fn format_tool_result_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let Some(name) = args.get(0).to_string(scope) else {
        throw_type_error(
            scope,
            "format_tool_result requires an enabled tool name and a result",
        );
        return;
    };
    let max_name_bytes = scope.get_slot::<RuntimeState>().map_or(0, |state| {
        state.enabled_tools.max_requested_name_bytes()
    });
    let Ok(name) = super::value::bounded_string(scope, name, max_name_bytes) else {
        throw_type_error(scope, "format_tool_result requires an enabled tool name");
        return;
    };
    let tool = scope.get_slot::<RuntimeState>().and_then(|state| {
        state
            .enabled_tools
            .resolve_requested_name(&name)
            .and_then(|index| state.enabled_tools.get(index))
            .map(|tool| tool.tool_name.clone())
    });
    let Some(tool) = tool else {
        throw_type_error(scope, "format_tool_result requires an enabled tool name");
        return;
    };
    let raw = match v8_value_to_json(scope, args.get(1)) {
        Ok(Some(raw)) => raw,
        _ => {
            throw_type_error(scope, "format_tool_result requires a serializable result");
            return;
        }
    };
    let Some(value) = super::value::json_to_v8(scope, &raw) else {
        throw_type_error(scope, "failed to format result");
        return;
    };
    if let Some(projected) = codex_code_mode_protocol::printed_tool_result(&tool, &raw)
        && let Err(error) =
            super::output_projection::register(scope, value, &raw, &projected, false)
    {
        throw_type_error(scope, &error);
        return;
    }
    match super::output_projection::stringify(scope, value) {
        Some(text) => retval.set(text.into()),
        None => throw_type_error(scope, "failed to format result"),
    }
}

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
                throw_type_error(scope, &format!("payload exceeds its limit of {} bytes", super::value::MAX_PAYLOAD_BYTES));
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

pub(super) fn image_callback<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments<'s>,
    mut retval: v8::ReturnValue<'s, v8::Value>,
) {
    let value = if args.length() == 0 {
        v8::undefined(scope).into()
    } else {
        args.get(0)
    };
    let detail_override = if args.length() < 2 {
        None
    } else {
        let detail = args.get(1);
        if let Ok(detail_text) = v8::Local::<v8::String>::try_from(detail) {
            match super::value::bounded_string(scope, detail_text, 8) {
                Ok(detail) => Some(detail),
                Err(error) => {
                    throw_type_error(scope, &error);
                    return;
                }
            }
        } else if detail.is_null() || detail.is_undefined() {
            None
        } else {
            throw_type_error(scope, "image detail must be a string when provided");
            return;
        }
    };
    let image_item = match normalize_output_image(scope, value, detail_override) {
        Ok(image_item) => image_item,
        Err(()) => return,
    };
    let crop_notice = image_crop_notice(scope, value);
    if let Some(state) = scope.get_slot::<RuntimeState>() {
        if let Some(text) = crop_notice {
            state.emit_crop(
                FunctionCallOutputContentItem::InputText { text },
                image_item,
            );
        } else {
            state.emit_output(image_item);
        }
    }
    retval.set(v8::undefined(scope).into());
}

// Native view_image crops carry a short notice with stored-pixel coordinates,
// source dimensions, and any relevant orientation or animation qualification.
// Do not invoke getters or add metadata to raw MCP or whole-image inputs.
fn image_crop_notice<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'s, v8::Value>,
) -> Option<String> {
    fn own_data<'s>(
        scope: &mut v8::PinScope<'s, '_>,
        object: v8::Local<'s, v8::Object>,
        name: &str,
    ) -> Option<v8::Local<'s, v8::Value>> {
        let key = v8::String::new(scope, name)?;
        super::causal::descriptor_field(scope, object, key.into(), "value")
    }

    if value.is_proxy() || value.is_array() {
        return None;
    }
    let object = v8::Local::<v8::Object>::try_from(value).ok()?;
    let region = own_data(scope, object, "region")?;
    if !region.is_object() || region.is_proxy() {
        return None;
    }
    let region = v8::Local::<v8::Object>::try_from(region).ok()?;
    if !["x", "y", "width", "height"]
        .into_iter()
        .all(|name| own_data(scope, region, name).is_some_and(|v| v.is_uint32()))
        || !["source_width", "source_height"]
            .into_iter()
            .all(|name| own_data(scope, object, name).is_some_and(|v| v.is_uint32()))
    {
        return None;
    }
    let notice = v8::Local::<v8::String>::try_from(own_data(scope, object, "notice")?).ok()?;
    super::value::bounded_string(scope, notice, 512)
        .ok()
        .filter(|notice| !notice.is_empty())
}

pub(super) fn generated_image_callback(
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
        let text = match super::value::bounded_string(
            scope,
            output_hint,
            super::MAX_BUFFERED_OUTPUT_BYTES,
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
    if output_hint.utf8_length(scope) > super::MAX_BUFFERED_OUTPUT_BYTES {
        return Err(format!(
            "payload exceeds its limit of {} bytes",
            super::MAX_BUFFERED_OUTPUT_BYTES,
        ));
    }
    // Validate once, but keep the V8 handle until the image is charged. The
    // text admission guard can then reject a hint without copying its payload.
    Ok(Some(output_hint))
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
