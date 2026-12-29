//! Owns the calls into the projector's JSON codec.

use codex_code_mode_protocol::OutputAttribution;

use super::super::RuntimeState;
use super::super::value::MAX_PAYLOAD_BYTES;

pub(in crate::runtime) fn stringify<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
) -> Option<v8::Local<'s, v8::String>> {
    let function = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))?;
    let receiver = v8::undefined(scope).into();
    function
        .call(scope, receiver, &[value])
        .and_then(|value| v8::Local::<v8::String>::try_from(value).ok())
}

pub(in crate::runtime) fn stringify_with_limit<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
) -> Result<Option<v8::Local<'s, v8::String>>, String> {
    let value = bounded_json_codec_mode(scope, value, max_bytes, "display");
    if value.is_some_and(|value| value.is_null()) {
        return Err(super::super::value::payload_limit_error(max_bytes));
    }
    Ok(value.and_then(|value| v8::Local::<v8::String>::try_from(value).ok()))
}

pub(in crate::runtime) fn stringify_attributed<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
) -> Result<Option<(v8::Local<'s, v8::String>, OutputAttribution)>, String> {
    let Some(rendered) = bounded_json_codec_mode(scope, value, MAX_PAYLOAD_BYTES, "display_attributed") else {
        return Ok(None);
    };
    if rendered.is_null() {
        return Err(super::super::value::payload_limit_error(MAX_PAYLOAD_BYTES));
    }
    if let Ok(text) = v8::Local::<v8::String>::try_from(rendered) {
        return Ok(Some((text, OutputAttribution::default())));
    }
    Ok((|| {
        let packet = v8::Local::<v8::Array>::try_from(rendered).ok()?;
        let text = v8::Local::<v8::String>::try_from(packet.get_index(scope, 0)?).ok()?;
        let attribution = packet.get_index(scope, 1)
            .and_then(|json| v8::Local::<v8::String>::try_from(json).ok())
            .filter(|json| json.utf8_length(scope) <= 24 * 1024)
            .and_then(|json| serde_json::from_str(&json.to_rust_string_lossy(scope)).ok())
            .unwrap_or_default();
        Some((text, attribution))
    })())
}

pub(in crate::runtime) fn json_codec<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    mode: &str,
) -> Option<v8::Local<'s, v8::Value>> {
    let function = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))?;
    let receiver = v8::undefined(scope).into();
    let mode = v8::String::new(scope, mode)?;
    function.call(scope, receiver, &[value, mode.into()])
}

pub(in crate::runtime) fn bounded_json_codec<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
) -> Option<v8::Local<'s, v8::Value>> {
    bounded_json_codec_mode(scope, value, max_bytes, "canonical")
}

pub(in crate::runtime) fn bounded_helper_evidence_json_codec<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
) -> Option<v8::Local<'s, v8::Value>> {
    bounded_json_codec_mode(scope, value, max_bytes, "helper_evidence")
}

pub(in crate::runtime) fn bounded_graph_json_codec<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
) -> Option<v8::Local<'s, v8::Value>> {
    bounded_json_codec_mode(scope, value, max_bytes, "graph_evidence")
}

fn bounded_json_codec_mode<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    value: v8::Local<'_, v8::Value>,
    max_bytes: usize,
    mode: &str,
) -> Option<v8::Local<'s, v8::Value>> {
    let function = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))?;
    let receiver = v8::undefined(scope).into();
    let mode = v8::String::new(scope, mode)?;
    let limit = v8::Number::new(scope, max_bytes as f64);
    function.call(scope, receiver, &[value, mode.into(), limit.into()])
}
