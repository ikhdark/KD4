//! Owns refusal of callbacks that the cell cannot admit.

use codex_protocol::tool_failure::ToolDispatchState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;

use super::super::MAX_OUTSTANDING_CALLBACKS_PER_CELL;
use super::super::RuntimeState;
use super::super::value::throw_type_error;

pub(super) fn reject_unavailable_callback(
    scope: &mut v8::PinScope<'_, '_>,
    tool_index: Option<usize>,
    retval: &mut v8::ReturnValue<v8::Value>,
) -> bool {
    if scope.is_execution_terminating()
        || scope
            .get_slot::<RuntimeState>()
            .is_some_and(|state| state.exit_requested || state.event_tx.is_closed())
    {
        scope.terminate_execution();
        return true;
    }
    if scope
        .get_slot::<RuntimeState>()
        .is_some_and(|state| !state.can_admit_callback())
    {
        if let Some(resolver) = v8::PromiseResolver::new(scope) {
            let promise = resolver.get_promise(scope);
            reject_callback_limit(scope, resolver, promise, tool_index, retval);
        } else {
            throw_type_error(scope, "failed to create callback promise");
        }
        return true;
    }
    false
}

pub(super) fn reject_callback_limit(
    scope: &mut v8::PinScope<'_, '_>,
    resolver: v8::Local<'_, v8::PromiseResolver>,
    promise: v8::Local<'_, v8::Promise>,
    tool_index: Option<usize>,
    retval: &mut v8::ReturnValue<v8::Value>,
) {
    let message = format!(
        "code mode cell exceeded its limit of {MAX_OUTSTANDING_CALLBACKS_PER_CELL} outstanding tool and notification callbacks"
    );
    let mut failure = ToolFailure::no_effects(ToolFailureCode::RetryableFailure, message);
    failure.dispatch_state = Some(ToolDispatchState::NotAdmitted);
    // This invocation can be submitted separately if a slot becomes free,
    // but the refusal owns neither a waiter nor a resumable operation.
    failure.safe_next_actions.clear();
    if let Some(state) = scope.get_slot::<RuntimeState>() {
        let requested_tool = tool_index.and_then(|index| state.enabled_tools.get(index));
        failure.details = Some(serde_json::json!({
            "reason": "callback_capacity",
            "callback_kind": if tool_index.is_some() { "tool" } else { "notification" },
            "requested_tool": requested_tool.map(|tool| &tool.tool_name),
            "limit": MAX_OUTSTANDING_CALLBACKS_PER_CELL,
            "outstanding_callbacks": state.outstanding_callbacks(),
        }));
    }
    // Preserve the caught Error's message while exposing the same typed
    // descriptor as a nested tool failure.
    let error = super::super::value::error_value(scope, &failure.message);
    if let Ok(detail) = serde_json::to_value(failure)
        && let Ok(object) = v8::Local::<v8::Object>::try_from(error)
        && let Some(value) = super::super::value::json_to_v8(scope, &detail)
        && let Some(key) = v8::String::new(scope, "tool_failure")
    {
        object.create_data_property(scope, key.into(), value);
    }
    resolver.reject(scope, error);
    retval.set(promise.into());
}

pub(in crate::runtime) fn callback_capacity_available(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let available = scope.get_slot::<RuntimeState>().is_some_and(RuntimeState::can_admit_callback);
    retval.set(v8::Boolean::new(scope, available).into());
}
