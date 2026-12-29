//! Owns the private observation callbacks of the bundled helpers.

use super::RuntimeState;

/// Private capability of the Promise aggregate wrapper, removed from globals
/// before cell code runs: (Promise, pristinePrototypes). Provenance
/// only; it returns nothing and changes no scheduling or settlement.
pub(super) fn aggregate_observation_callback(
    scope: &mut v8::PinScope<'_, '_>, args: v8::FunctionCallbackArguments,
    _retval: v8::ReturnValue<v8::Value>,
) {
    super::causal::aggregate(scope, args.get(0), args.get(1));
}

/// Private capability of the helper closure. V8 preserves this tag across async
/// continuations, including awaits and Promise.all. It changes no scheduling,
/// admission or tool result.
pub(super) fn helper_observation_callback(
    scope: &mut v8::PinScope<'_, '_>, args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let kind = args.get(0).to_rust_string_lossy(scope);
    let key = args.get(1).to_rust_string_lossy(scope);
    match kind.as_str() {
        "helper" => {
            let id = format!("helper-{}", uuid::Uuid::new_v4());
            let context = scope.get_continuation_preserved_embedder_data();
            let context = v8::Local::<v8::String>::try_from(context).ok()
                .map(|value| value.to_rust_string_lossy(scope));
            if let Some(state) = scope.get_slot_mut::<RuntimeState>() { state.causal.helper(id.clone(), context.as_deref()); }
            if let Some(value) = v8::String::new(scope, &id) { retval.set(value.into()); }
        }
        "helper_bind" => super::causal::bind_helper(scope, args.get(2), key),
        "helper_fork_after_patch" => {
            if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
                state.causal.helper_fork_after_patch(&key);
            }
        }
        "helper_enter" => {
            let branch = args.get(2).uint32_value(scope).unwrap_or(u32::MAX);
            let previous = scope.get_continuation_preserved_embedder_data();
            if branch < super::receipt_status::READ_FILE_PATH_LIMIT
                && let Some(value) = v8::String::new(scope, &format!("{key}/{branch}"))
            {
                scope.set_continuation_preserved_embedder_data(value.into());
            }
            retval.set(previous);
        }
        "helper_leave" => scope.set_continuation_preserved_embedder_data(args.get(2)),
        _ => {}
    }
}
