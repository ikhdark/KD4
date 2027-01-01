//! Installs `output_projections` on first use.

use crate::runtime::value::throw_type_error;

use super::BootstrapScript;

// Compiled only in a cell that reads `output_projections`, after admission.
static OUTPUT_PROJECTIONS: BootstrapScript =
    BootstrapScript::new(include_str!("output_projections.js"), "output projection helpers");

pub(super) fn output_projections_callback(
    scope: &mut v8::PinScope<'_, '_>,
    _key: v8::Local<v8::Name>,
    _args: v8::PropertyCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let value = (|| {
        let script = OUTPUT_PROJECTIONS.prepare(scope).ok()?;
        let factory = v8::Local::<v8::Function>::try_from(script.run(scope)?).ok()?;
        let receiver = v8::undefined(scope);
        let utf8_length =
            v8::Function::new(scope, crate::runtime::text_encoding::utf8_length_callback)?;
        factory.call(scope, receiver.into(), &[utf8_length.into()])
    })();
    match value {
        Some(value) => retval.set(value),
        None => throw_type_error(scope, "failed to initialize output_projections"),
    }
}
