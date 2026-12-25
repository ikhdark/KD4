//! The small callbacks that control the running cell.

mod admission;
mod notification;
mod tool_call;

use super::RuntimeState;
pub(super) use admission::callback_capacity_available;
pub(super) use notification::notify_callback;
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
        && !state.exit_requested
        && let Some(event) = state.output_admission.admit_yield()
    {
        let _ = state.event_tx.send(event);
    }
}

pub(super) fn exit_callback(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    _retval: v8::ReturnValue<v8::Value>,
) {
    if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
        state.exit_requested = true;
    }
    scope.terminate_execution();
}
