//! Owns dispatch of a nested tool call from JavaScript.

use std::sync::Arc;

use codex_code_mode_protocol::MAX_TOOL_TIMEOUT_MS;
use codex_protocol::ToolName;

use super::admission::reject_callback_limit;
use super::admission::reject_unavailable_callback;
use super::super::RuntimeEvent;
use super::super::RuntimeState;
use super::super::value::throw_type_error;
use super::super::value::v8_value_to_json;

pub(in crate::runtime) fn tool_callback(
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
    if reject_unavailable_callback(scope, tool_index, &mut retval) {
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
    let input = scope.get_slot::<RuntimeState>()
        .map(|state| Arc::clone(&state.enabled_tools))
        .and_then(|catalog| catalog.grouped_input(tool_index, input.as_ref()))
        .or(input);
    // Only the canonical callable and its payload are sent to the host.
    // A trusted catalog annotation selects local policy and result projection.
    let invocation = (|| {
        let state = scope
            .get_slot::<RuntimeState>()
            .ok_or_else(|| RuntimeState::UNAVAILABLE.to_string())?;
        let tool = state
            .enabled_tools
            .get(tool_index)
            .ok_or_else(|| "tool callback data is out of range".to_string())?;
        let native = state.enabled_tools.native_index(&tool.global_name) == Some(tool_index);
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
                    _ => None,
                };
                (name, Some(arguments), timeout_override)
            }
            None => {
                // Only native process owners can select a passive wait or
                // extend the wrapper timeout from their payload.
                let timeout_input = input.as_ref().filter(|_| native);
                (&tool.tool_name, timeout_input, tool.default_timeout_ms)
            }
        };
        // Reserve admission separately from the ordinary budget of a read or patch. Keep
        // producer overrides, custom cell defaults and explicit options intact.
        let timeout_override = timeout_override.or_else(|| {
            if state.default_tool_timeout_ms != codex_code_mode_protocol::DEFAULT_TOOL_TIMEOUT_MS
                || semantic_name.namespace.is_some()
                || !native
            {
                return None;
            }
            codex_code_mode_protocol::workspace_admission_ms(&semantic_name.name)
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
            native,
            default_timeout_ms,
        ))
    })();
    let (tool_name, tool_kind, semantic_name, native, default_timeout_ms) = match invocation {
        Ok(invocation) => invocation,
        Err(error) => {
            throw_type_error(scope, &error);
            return;
        }
    };
    if let Some(refused) = scope.get_slot::<RuntimeState>().and_then(super::super::completion::refused_after_failure) {
        throw_type_error(scope, refused);
        return;
    }
    if native
        && let Some(held) = scope.get_slot::<RuntimeState>()
            .and_then(|state| state.command_exits.held(&semantic_name.name))
    {
        throw_type_error(scope, &held);
        return;
    }
    let timeout_ms = match explicit_timeout_ms(scope, args) {
        Ok(Some(timeout_ms)) => codex_code_mode_protocol::explicit_tool_timeout(
            native.then_some(semantic_name.name.as_str()),
            timeout_ms,
        ),
        Ok(None) => default_timeout_ms,
        Err(error_text) => {
            throw_type_error(scope, &error_text);
            return;
        }
    };

    // Serialization and option getters can dispatch calls of their own.
    if reject_unavailable_callback(scope, tool_index, &mut retval) {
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
        reject_callback_limit(scope, resolver, promise, tool_index, &mut retval);
        return;
    }

    let resolver = v8::Global::new(scope, resolver);
    let id = {
        let Some(state) = scope.get_slot_mut::<RuntimeState>() else {
            throw_type_error(scope, RuntimeState::UNAVAILABLE);
            return;
        };
        let id = format!("{}:tool-{}", state.tool_call_id, state.next_tool_call_id);
        state.next_tool_call_id = state.next_tool_call_id.saturating_add(1);
        state.pending_tool_calls.insert(id.clone(), (resolver, semantic_name));
        id
    };
    let causal_predecessors = super::super::causal::tool(scope, promise, &id);
    let call = RuntimeEvent::ToolCall {
        id: id.clone(),
        causal_predecessors,
        name: tool_name,
        kind: tool_kind,
        input,
        timeout_ms,
    };
    if scope.get_slot_mut::<RuntimeState>().is_some_and(|state| !state.dispatch_or_queue(&id, call)) {
        if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
            state.pending_tool_calls.remove(&id);
        }
        scope.terminate_execution();
    }
    if codex_protocol::timing::observations::enabled() {
        let cell = scope.get_slot::<RuntimeState>().map(|state| state.tool_call_id.clone());
        let context = scope.get_continuation_preserved_embedder_data();
        let helper = v8::Local::<v8::String>::try_from(context).ok()
            .map(|value| value.to_rust_string_lossy(scope));
        let _ = codex_protocol::timing::observations::record("nested_tool_dispatched", "", "", &id,
            serde_json::json!({"cell_call_id":cell, "helper":helper,
                "shared_ns":codex_code_mode_protocol::shared_monotonic_now()}));
    }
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
            && let Some(timeout_ms) = input.and_then(|input| {
                let waits_for_edits = input.get("checkout_edits").is_some();
                input["timeout_ms"].as_u64()
                    .or(waits_for_edits.then_some(codex_code_mode_protocol::CHECKOUT_EDITS_TIMEOUT_MS))
            })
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

fn explicit_timeout_ms(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
) -> Result<Option<u64>, String> {
    if args.length() < 2 || args.get(1).is_undefined() {
        return Ok(None);
    }
    let options = v8::Local::<v8::Object>::try_from(args.get(1))
        .map_err(|_| "nested tool options must be an object containing `timeout_ms`".to_string())?;
    let key = v8::String::new(scope, "timeout_ms")
        .ok_or_else(|| "failed to allocate nested tool option key".to_string())?;
    let value = options
        .get(scope, key.into())
        .ok_or_else(|| "failed to read nested tool timeout_ms".to_string())?;
    if value.is_undefined() {
        return Ok(None);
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
    Ok(Some(timeout_ms as u64))
}
