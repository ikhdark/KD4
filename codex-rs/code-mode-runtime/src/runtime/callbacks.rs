use codex_code_mode_protocol::MAX_TOOL_TIMEOUT_MS;
use codex_protocol::ToolName;
use codex_protocol::tool_failure::ToolDispatchState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;

use super::MAX_OUTSTANDING_CALLBACKS_PER_CELL;
use super::RuntimeEvent;
use super::RuntimeState;
use super::observation_callbacks::graph_trace_operation;
use super::timers;
use super::value::throw_type_error;
use super::value::v8_value_to_json;

pub(super) fn tool_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let tool_index = match v8::Local::<v8::Uint32>::try_from(args.data()) {
        Ok(tool_index) => tool_index.value() as usize,
        Err(_) => {
            throw_type_error(scope, "invalid tool callback data");
            return;
        }
    };
    if reject_unavailable_callback(scope, Some(tool_index), &mut retval) {
        return;
    }
    let input = if args.length() == 0 {
        Ok(None)
    } else {
        v8_value_to_json(scope, args.get(0))
    };
    let input = match input {
        Ok(input) => input,
        Err(error_text) => {
            throw_type_error(scope, &error_text);
            return;
        }
    };
    // Only the canonical callable and its original payload are sent to the host.
    // A trusted catalog annotation selects local policy and result projection.
    let invocation = (|| {
        let state = scope
            .get_slot::<RuntimeState>()
            .ok_or_else(|| RuntimeState::UNAVAILABLE.to_string())?;
        let tool = state
            .enabled_tools
            .get(tool_index)
            .ok_or_else(|| "tool callback data is out of range".to_string())?;
        let (semantic_name, timeout_input, timeout_override) = match state
            .enabled_tools
            .operation_semantics(tool_index, input.as_ref())?
        {
            Some((name, arguments)) => {
                let timeout_override = match (name.namespace.as_deref(), name.name.as_str()) {
                    // Agent waits own their deadlines and cleanup.
                    (_, "wait_agent") => Some(0),
                    // Only these grouped operations inherit the producer's deadline.
                    (None, "write_stdin" | "list_mcp_resources" | "read_mcp_resource" | "file_search") => tool.default_timeout_ms,
                    (None, "wait_for_file") => arguments["timeout_ms"].as_u64()
                        .filter(|ms| (1..=300_000).contains(ms))
                        .map(codex_code_mode_protocol::tool_owned_timeout_with_grace),
                    (None, "git_status") => arguments["wait_ms"].as_u64()
                        .or_else(|| (arguments["include_ownership"] == true).then_some(0))
                        .filter(|ms| *ms <= 300_000)
                        .map(|ms| {
                            // The producer allowance already includes grace. Older
                            // producers supplied none, so still protect the wait.
                            tool.default_timeout_ms.map_or_else(
                                || codex_code_mode_protocol::tool_owned_timeout_with_grace(ms),
                                |base| if base == 0 { 0 } else { base.saturating_add(ms) },
                            )
                        }),
                    _ => None,
                };
                (name, Some(arguments), timeout_override)
            }
            None => {
                // Only native process owners can select a passive wait or
                // extend the wrapper timeout from their payload.
                let timeout_input = input.as_ref().filter(|_| {
                    state.enabled_tools.native_index(&tool.global_name) == Some(tool_index)
                });
                (&tool.tool_name, timeout_input, tool.default_timeout_ms)
            }
        };
        // Reserve admission separately from the ordinary read budget. Keep
        // producer overrides, custom cell defaults and explicit options intact.
        let timeout_override = timeout_override.or_else(|| {
            if state.default_tool_timeout_ms != codex_code_mode_protocol::DEFAULT_TOOL_TIMEOUT_MS
                || semantic_name.namespace.is_some()
                || state.enabled_tools.native_index(&tool.global_name) != Some(tool_index)
            {
                return None;
            }
            codex_code_mode_protocol::workspace_read_admission_ms(&semantic_name.name)
                .map(|admission| state.default_tool_timeout_ms.saturating_add(admission))
        });
        let default_timeout_ms = tool_timeout_default(
            semantic_name,
            timeout_input,
            timeout_override.unwrap_or(state.default_tool_timeout_ms),
        );
        Ok::<_, String>((
            tool.tool_name.clone(),
            tool.kind,
            semantic_name.clone(),
            default_timeout_ms,
        ))
    })();
    let (tool_name, tool_kind, semantic_name, default_timeout_ms) = match invocation {
        Ok(invocation) => invocation,
        Err(error) => {
            throw_type_error(scope, &error);
            return;
        }
    };
    let timeout_ms = match tool_timeout_ms(scope, args, default_timeout_ms) {
        Ok(timeout_ms) => timeout_ms,
        Err(error_text) => {
            throw_type_error(scope, &error_text);
            return;
        }
    };

    // Serialization and option getters can call exit() reentrantly.
    if reject_unavailable_callback(scope, Some(tool_index), &mut retval) {
        return;
    }

    let Some(resolver) = v8::PromiseResolver::new(scope) else {
        throw_type_error(scope, "failed to create tool promise");
        return;
    };
    let promise = resolver.get_promise(scope);

    if scope
        .get_slot::<RuntimeState>()
        .is_some_and(|state| !state.can_admit_callback())
    {
        reject_callback_limit(scope, resolver, promise, Some(tool_index), &mut retval);
        return;
    }

    let resolver = v8::Global::new(scope, resolver);
    let (id, event_tx) = {
        let Some(state) = scope.get_slot_mut::<RuntimeState>() else {
            throw_type_error(scope, RuntimeState::UNAVAILABLE);
            return;
        };
        let id = format!("{}:tool-{}", state.tool_call_id, state.next_tool_call_id);
        state.next_tool_call_id = state.next_tool_call_id.saturating_add(1);
        let event_tx = state.event_tx.clone();
        state.pending_tool_calls.insert(id.clone(), (resolver, semantic_name));
        (id, event_tx)
    };
    let causal_predecessors = super::causal::tool(scope, promise, &id);
    if event_tx
        .send(RuntimeEvent::ToolCall {
            id: id.clone(),
            causal_predecessors,
            name: tool_name,
            kind: tool_kind,
            input,
            timeout_ms,
        })
        .is_err()
    {
        if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
            state.pending_tool_calls.remove(&id);
        }
        scope.terminate_execution();
    }
    if codex_protocol::timing::observations::enabled() {
        let cell = scope.get_slot::<RuntimeState>().map(|state| state.tool_call_id.clone());
        let context = scope.get_continuation_preserved_embedder_data();
        let graph_node = v8::Local::<v8::String>::try_from(context).ok()
            .map(|value| value.to_rust_string_lossy(scope))
            .map(|context| graph_trace_operation(&context).unwrap_or(context));
        let _ = codex_protocol::timing::observations::record("nested_tool_dispatched", "", "", &id,
            serde_json::json!({"cell_call_id":cell, "graph_node":graph_node,
                "shared_ns":codex_code_mode_protocol::shared_monotonic_now()}));
    }
    retval.set(promise.into());
}

pub(super) fn notify_callback(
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
    let text = match super::value::serialize_output_text_with_limit(
        scope,
        value,
        super::value::MAX_NOTIFICATION_BYTES,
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

fn reject_unavailable_callback(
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

fn reject_callback_limit(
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
    let error = super::value::error_value(scope, &failure.message);
    if let Ok(detail) = serde_json::to_value(failure)
        && let Ok(object) = v8::Local::<v8::Object>::try_from(error)
        && let Some(value) = super::value::json_to_v8(scope, &detail)
        && let Some(key) = v8::String::new(scope, "tool_failure")
    {
        object.create_data_property(scope, key.into(), value);
    }
    resolver.reject(scope, error);
    retval.set(promise.into());
}

fn tool_timeout_default(
    semantic_name: &ToolName,
    input: Option<&serde_json::Value>,
    fallback: u64,
) -> u64 {
    if semantic_name.namespace.is_none() {
        let is_write_stdin = semantic_name.name == "write_stdin";
        if is_write_stdin
            && let Some(timeout_ms) =
                input.and_then(|input| input["event_filter"]["timeout_ms"].as_u64())
        {
            // A filtered subscription owns a finite lifetime, unlike an
            // open-ended passive output wait. Preserve wrapper headroom
            // and bounded workspace admission rather than dropping it.
            return codex_code_mode_protocol::tool_owned_timeout_with_grace(timeout_ms);
        }
        if is_write_stdin
            && input.and_then(codex_code_mode_protocol::interaction::ordinary_interaction)
                .is_some_and(|intent| intent.waits_for_output())
        {
            return 0;
        }
        if semantic_name.name == "wait_processes"
            && let Some(timeout_ms) = input.and_then(|input| input["timeout_ms"].as_u64())
        {
            return codex_code_mode_protocol::tool_owned_timeout_with_grace(timeout_ms);
        }
    }
    // Zero is a host-owned policy (never a valid explicit option): the
    // invoked tool owns a longer deadline than the wrapper can express.
    if fallback == 0 {
        0
    } else {
        fallback.clamp(1, MAX_TOOL_TIMEOUT_MS)
    }
}

fn tool_timeout_ms(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    default_timeout_ms: u64,
) -> Result<u64, String> {
    if args.length() < 2 || args.get(1).is_undefined() {
        return Ok(default_timeout_ms);
    }
    let options = v8::Local::<v8::Object>::try_from(args.get(1))
        .map_err(|_| "nested tool options must be an object containing `timeout_ms`".to_string())?;
    let key = v8::String::new(scope, "timeout_ms")
        .ok_or_else(|| "failed to allocate nested tool option key".to_string())?;
    let value = options
        .get(scope, key.into())
        .ok_or_else(|| "failed to read nested tool timeout_ms".to_string())?;
    if value.is_undefined() {
        return Ok(default_timeout_ms);
    }
    // Control options are typed, not JavaScript-coercible inputs. In particular
    // do not invoke user valueOf/toString code before dispatch admission.
    if !value.is_number() {
        return Err("nested tool timeout_ms must be a primitive number".to_string());
    }
    let timeout_ms = value
        .number_value(scope)
        .ok_or_else(|| "nested tool timeout_ms must be a positive integer".to_string())?;
    if !timeout_ms.is_finite()
        || timeout_ms.fract() != 0.0
        || timeout_ms < 1.0
        || timeout_ms > MAX_TOOL_TIMEOUT_MS as f64
    {
        return Err(format!(
            "nested tool timeout_ms must be a positive integer no greater than {MAX_TOOL_TIMEOUT_MS}"
        ));
    }
    Ok(timeout_ms as u64)
}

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

pub(super) fn callback_capacity_available(
    scope: &mut v8::PinScope<'_, '_>,
    _args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let available = scope.get_slot::<RuntimeState>().is_some_and(RuntimeState::can_admit_callback);
    retval.set(v8::Boolean::new(scope, available).into());
}

pub(super) fn set_timeout_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let timeout_id = match timers::schedule_timeout(scope, args) {
        Ok(Some(timeout_id)) => timeout_id,
        Ok(None) => return,
        Err(error_text) => {
            throw_type_error(scope, &error_text);
            return;
        }
    };

    retval.set(v8::Number::new(scope, timeout_id as f64).into());
}

pub(super) fn clear_timeout_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    if let Err(error_text) = timers::clear_timeout(scope, args) {
        throw_type_error(scope, &error_text);
        return;
    }

    retval.set(v8::undefined(scope).into());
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
