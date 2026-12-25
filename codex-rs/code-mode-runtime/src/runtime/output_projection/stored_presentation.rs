//! Owns the presentation recipe carried with stored values.

use serde_json::Value;

use super::bounded_json::json_codec;
use super::super::RuntimeState;
use super::super::value::json_to_v8;

pub(in crate::runtime) fn capture_stored_presentation(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> Option<(Option<Value>, bool)> {
    let packet = json_codec(scope, value, "capture_presentation")?;
    let packet = v8::Local::<v8::Array>::try_from(packet).ok()?;
    let metadata = packet.get_index(scope, 0)?;
    let required = packet.get_index(scope, 1)?.is_true();
    let records = super::super::value::v8_value_to_json(scope, metadata)
        .ok()
        .flatten()
        .filter(|value| value.as_array().is_some_and(|entries| !entries.is_empty()));
    Some((records, required))
}

pub(in crate::runtime) fn restore_stored_presentation(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
    metadata: &Value,
) -> Option<()> {
    let metadata = json_to_v8(scope, metadata)?;
    let function = scope
        .get_slot::<RuntimeState>()
        .map(|state| v8::Local::new(scope, &state.output_projector))?;
    let receiver = v8::undefined(scope).into();
    let mode = v8::String::new(scope, "restore_presentation")?;
    function.call(scope, receiver, &[value, mode.into(), metadata])?;
    Some(())
}
