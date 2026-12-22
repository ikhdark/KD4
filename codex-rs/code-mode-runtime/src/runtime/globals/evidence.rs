//! Lazy evidence projections and their native layout and token-cost callbacks.

use crate::runtime::value::bounded_string;
use crate::runtime::value::throw_type_error;

use super::BootstrapScript;

// Compiled only in a cell that reads `output_projections`, after admission.
static OUTPUT_PROJECTIONS: BootstrapScript =
    BootstrapScript::new(include_str!("output_projections.js"), "output projection helpers");

pub(super) fn output_projections_callback(
    scope: &mut v8::PinScope<'_, '_>,
    _key: v8::Local<v8::Name>,
    args: v8::PropertyCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let value = (|| {
        let script = OUTPUT_PROJECTIONS.prepare(scope).ok()?;
        let factory = v8::Local::<v8::Function>::try_from(script.run(scope)?).ok()?;
        let count = v8::Function::new(scope, saves_evidence_tokens)?;
        let pack = v8::Function::new(scope, pack_evidence_sequence_callback)?;
        let resolve_native = v8::Function::new(scope, super::tool_bindings::resolve_native_tool_callback)?;
        let receiver = v8::undefined(scope);
        factory.call(scope, receiver.into(), &[count.into(), pack.into(), resolve_native.into(), args.data()])
    })();
    match value {
        Some(value) => retval.set(value),
        None => throw_type_error(scope, "failed to initialize output_projections"),
    }
}

fn pack_evidence_sequence_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let Ok(input) = v8::Local::<v8::String>::try_from(args.get(0)) else {
        return;
    };
    let Ok(input) = bounded_string(scope, input, 32 * 1024) else {
        return;
    };
    let Ok(values) = serde_json::from_str::<Vec<serde_json::Value>>(&input) else {
        return;
    };
    // Only the layout crosses back into JS; table cells still come from the
    // original values, preserving BigInts and nested object identity.
    let Some(mut packet) = codex_code_mode_protocol::pack_evidence_sequence(&values) else {
        return;
    };
    if let Some(fields) = packet.as_object_mut() {
        fields.remove("rows");
    }
    if let Some(layout) = v8::String::new(scope, &packet.to_string()) {
        retval.set(layout.into());
    }
}

fn saves_evidence_tokens(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    const MAX_PACKET_BYTES: usize = 32 * 1024;
    let (Ok(plain), Ok(compact)) = (
        v8::Local::<v8::String>::try_from(args.get(0)),
        v8::Local::<v8::String>::try_from(args.get(1)),
    ) else {
        return;
    };
    if plain.length() > MAX_PACKET_BYTES || compact.length() > MAX_PACKET_BYTES {
        return;
    }
    let plain = plain.to_rust_string_lossy(scope);
    let compact = compact.to_rust_string_lossy(scope);
    if plain.len() > MAX_PACKET_BYTES || compact.len() > MAX_PACKET_BYTES {
        return;
    }
    use codex_utils_output_truncation::model_token_count;
    retval.set_bool(model_token_count(&compact).saturating_add(8) <= model_token_count(&plain));
}
