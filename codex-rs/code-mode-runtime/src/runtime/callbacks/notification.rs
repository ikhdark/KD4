//! Owns dispatch of a notification from JavaScript.

use super::admission::reject_callback_limit;
use super::admission::reject_unavailable_callback;
use super::super::RuntimeEvent;
use super::super::RuntimeState;
use super::super::value::throw_type_error;

pub(in crate::runtime) fn notify_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    if reject_unavailable_callback(scope, None, &mut retval) {
        return;
    }
    let value = if args.length() == 0 {
        v8::undefined(scope).into()
    } else {
        args.get(0)
    };
    let text = match super::super::value::serialize_output_text_with_limit(
        scope,
        value,
        super::super::value::MAX_NOTIFICATION_BYTES,
    ) {
        Ok(text) => text,
        Err(error_text) => {
            throw_type_error(scope, &error_text);
            return;
        }
    };
    if text.trim().is_empty() {
        throw_type_error(scope, "notify expects non-empty text");
        return;
    }
    if reject_unavailable_callback(scope, None, &mut retval) {
        return;
    }
    let Some(resolver) = v8::PromiseResolver::new(scope) else {
        throw_type_error(scope, "failed to create notification promise");
        return;
    };
    let promise = resolver.get_promise(scope);
    if scope
        .get_slot::<RuntimeState>()
        .is_some_and(|state| !state.can_admit_callback())
    {
        reject_callback_limit(scope, resolver, promise, None, &mut retval);
        return;
    }
    let resolver = v8::Global::new(scope, resolver);
    let Some(state) = scope.get_slot_mut::<RuntimeState>() else {
        throw_type_error(scope, RuntimeState::UNAVAILABLE);
        return;
    };
    let id = format!("notify-{}", state.next_notification_id);
    state.next_notification_id = state.next_notification_id.saturating_add(1);
    state.pending_notifications.insert(id.clone(), resolver);
    if state
        .event_tx
        .send(RuntimeEvent::Notify {
            id: Some(id.clone()),
            call_id: state.tool_call_id.clone(),
            text,
        })
        .is_err()
    {
        state.pending_notifications.remove(&id);
        scope.terminate_execution();
    }
    retval.set(promise.into());
}
