//! The small callbacks that control the running cell.

mod admission;
mod command_exits;
mod tool_call;

use super::RuntimeState;
pub(super) use command_exits::CommandExits;
pub(super) use command_exits::cell_source_callback;
pub(super) use command_exits::hold_effects_callback;
pub(super) use tool_call::tool_callback;

pub(super) fn is_proxy_callback(
    _scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    retval.set_bool(args.get(0).is_proxy());
}

pub(super) fn monotonic_now_callback(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let elapsed = scope.get_slot::<RuntimeState>().map_or(0.0, |state| {
        state.monotonic_origin.elapsed().as_secs_f64() * 1_000.0
    });
    retval.set(v8::Number::new(scope, elapsed).into());
}

pub(super) fn yield_control_callback(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    _retval: v8::ReturnValue<v8::Value>,
) {
    if let Some(state) = scope.get_slot::<RuntimeState>()
        && let Some(event) = state.output_admission.admit_yield()
    {
        let _ = state.event_tx.send(event);
    }
}

/// Keeps the function that prints what the script left unprinted.
pub(super) fn at_cell_end_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _retval: v8::ReturnValue<v8::Value>,
) {
    if let Ok(function) = v8::Local::<v8::Function>::try_from(args.get(0)) {
        let function = v8::Global::new(scope, function);
        if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
            state.at_cell_end = Some(function);
        }
    }
}
