use serde_json::Value as JsonValue;

use super::CompletionState;
use super::RuntimeState;
use super::value::json_to_v8;
use super::value::value_to_error_text;

pub(super) fn evaluate_main_module(
    scope: &mut v8::PinScope<'_, '_>,
    source_text: &str,
) -> Result<Option<v8::Global<v8::Promise>>, String> {
    let tc = std::pin::pin!(v8::TryCatch::new(scope));
    let mut tc = tc.init();
    let source = v8::String::new(&tc, source_text)
        .ok_or_else(|| "failed to allocate exec source".to_string())?;
    let origin = script_origin(&mut tc, "exec_main.mjs")?;
    let mut source = v8::script_compiler::Source::new(source, Some(&origin));
    let module = v8::script_compiler::compile_module(&tc, &mut source).ok_or_else(|| {
        // A compile error has no stack frame (audit 2026-10-28 #5); name where
        // the parser stopped, as a runtime frame would.
        let location = tc.message().and_then(|message| {
            let line = message.get_line_number(&tc)?;
            Some(compile_error_location(line, message.get_start_column(), source_text))
        });
        let mut text = tc
            .exception()
            .map(|exception| value_to_error_text(&mut tc, exception))
            .unwrap_or_else(|| "unknown code mode exception".to_string());
        text.push_str(&location.unwrap_or_default());
        text
    })?;
    module
        .instantiate_module(&tc, resolve_module_callback)
        .ok_or_else(|| {
            tc.exception()
                .map(|exception| value_to_error_text(&mut tc, exception))
                .unwrap_or_else(|| "unknown code mode exception".to_string())
        })?;
    let result = match module.evaluate(&tc) {
        Some(result) => result,
        None => {
            if exit_requested(&tc) {
                return Ok(None);
            }
            if let Some(exception) = tc.exception() {
                return Err(value_to_error_text(&mut tc, exception));
            }
            return Err("unknown code mode exception".to_string());
        }
    };
    tc.perform_microtask_checkpoint();

    if result.is_promise() {
        let promise = v8::Local::<v8::Promise>::try_from(result)
            .map_err(|_| "failed to read exec promise".to_string())?;
        return Ok(Some(v8::Global::new(&tc, promise)));
    }

    Ok(None)
}

/// `exec_main.mjs:line:column` plus a bounded excerpt of the line with a caret.
fn compile_error_location(line: usize, utf16_column: usize, source: &str) -> String {
    const CONTEXT_CHARS: usize = 80;
    // Find the reported line in the existing source using JavaScript line
    // terminators. CRLF is one terminator. Don't scan past the visible suffix.
    let is_line_end = |ch| matches!(ch, '\r' | '\n' | '\u{2028}' | '\u{2029}');
    let mut source_chars = source.chars().peekable();
    for _ in 1..line {
        match source_chars.find(|&ch| is_line_end(ch)) {
            Some('\r') if source_chars.peek() == Some(&'\n') => {
                source_chars.next();
            }
            Some(_) => {}
            None => break,
        }
    }
    let mut chars = source_chars.take_while(|&ch| !is_line_end(ch)).peekable();
    // Keep V8's UTF-16 location and align the caret to a complete scalar,
    // including when the reported column falls inside a surrogate pair.
    let mut remaining = utf16_column;
    let mut prefix = std::collections::VecDeque::with_capacity(CONTEXT_CHARS);
    while let Some(&ch) = chars.peek() {
        let Some(next) = remaining.checked_sub(ch.len_utf16()) else {
            break;
        };
        remaining = next;
        chars.next();
        if prefix.len() == CONTEXT_CHARS {
            prefix.pop_front();
        }
        prefix.push_back(ch);
    }
    let caret = " ".repeat(prefix.len());
    let excerpt: String = prefix.into_iter().chain(chars.take(CONTEXT_CHARS)).collect();
    format!(
        "\n    at exec_main.mjs:{line}:{}\n{excerpt}\n{caret}^",
        utf16_column + 1,
    )
}

pub(super) fn exit_requested(scope: &v8::PinScope<'_, '_>) -> bool {
    scope
        .get_slot::<RuntimeState>()
        .map(|state| state.exit_requested)
        .unwrap_or(false)
}

#[derive(Debug)]
pub(super) enum ToolResponseSettlement {
    Completed,
    Failed,
    CompletedAfterDeadline,
}

pub(super) fn resolve_tool_response(
    scope: &mut v8::PinScope<'_, '_>,
    id: &str,
    response: Result<JsonValue, String>,
    completed_result: Option<JsonValue>,
) -> Result<Option<ToolResponseSettlement>, String> {
    let (resolver, tool_name) = {
        let state = scope
            .get_slot_mut::<RuntimeState>()
            .ok_or_else(|| "runtime state unavailable".to_string())?;
        state.pending_tool_calls.remove(id)
    }
    .ok_or_else(|| format!("unknown tool call `{id}`"))?;
    if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
        state.causal.result_received();
    }
    let transport_success = response.is_ok();
    let completed_after_deadline = completed_result.is_some();
    tracing::info!(
        event.name = "codex.code_mode_nested_tool.runtime_receipt",
        runtime_tool_call_id = %id,
        tool_name = %tool_name,
        transport_success = response.is_ok(),
        "runtime received nested result before resolving JavaScript promise"
    );

    let tc = std::pin::pin!(v8::TryCatch::new(scope));
    let mut tc = tc.init();
    let resolver = v8::Local::new(&tc, &resolver);
    let settled = match response {
        Ok(result) => {
            let value = super::output_projection::tool_result_to_v8(&mut tc, &result, &tool_name, id)?;
            resolver.resolve(&tc, value)
        }
        Err(error_text) => {
            let value = super::value::error_value(&mut tc, &error_text);
            if let Some(result) = completed_result {
                // A late receipt is not evidence of rollback. Keep exact
                // completed evidence on the same canonical Error.results path
                // used by graph recovery, without reporting timely success.
                let results = serde_json::json!({"completed": {
                    "status": "rejected", "value": result,
                    "reason": "completed after the nested deadline", "retry_safe": false
                }});
                let results = json_to_v8(&mut tc, &results)
                    .ok_or_else(|| "failed to serialize late tool evidence".to_string())?;
                let key = v8::String::new(&tc, "results")
                    .ok_or_else(|| "failed to allocate late evidence key".to_string())?;
                let object = value.to_object(&tc)
                    .ok_or_else(|| "failed to construct late tool error".to_string())?;
                if object.create_data_property(&tc, key.into(), results) != Some(true) {
                    return Err("failed to attach completed evidence to late tool error".to_string());
                }
            }
            resolver.reject(&tc, value)
        }
    };
    if tc.has_caught() {
        return Err(tc
            .exception()
            .map(|exception| value_to_error_text(&mut tc, exception))
            .unwrap_or_else(|| "unknown code mode exception".to_string()));
    }
    if settled != Some(true) {
        return Ok(None);
    }
    if codex_protocol::timing::observations::enabled() {
        let _ = codex_protocol::timing::observations::record("nested_promise_settled", "", "", id,
            serde_json::json!({"transport_success":transport_success, "completed_after_deadline":completed_after_deadline,
                "shared_ns":codex_code_mode_protocol::shared_monotonic_now()}));
    }
    tracing::info!(
        event.name = "codex.code_mode_nested_tool.promise_settled",
        runtime_tool_call_id = %id,
        tool_name = %tool_name,
        "nested result promise settled; JavaScript continuation has not yet run"
    );
    Ok(Some(if transport_success {
        ToolResponseSettlement::Completed
    } else if completed_after_deadline {
        ToolResponseSettlement::CompletedAfterDeadline
    } else {
        ToolResponseSettlement::Failed
    }))
}

pub(super) fn resolve_notification_response(
    scope: &mut v8::PinScope<'_, '_>,
    id: &str,
    response: Result<(), String>,
) -> Result<(), String> {
    let resolver = {
        let state = scope
            .get_slot_mut::<RuntimeState>()
            .ok_or_else(|| "runtime state unavailable".to_string())?;
        state.pending_notifications.remove(id)
    }
    .ok_or_else(|| format!("unknown notification `{id}`"))?;

    let tc = std::pin::pin!(v8::TryCatch::new(scope));
    let mut tc = tc.init();
    let resolver = v8::Local::new(&tc, &resolver);
    match response {
        Ok(()) => {
            let value = v8::undefined(&tc);
            resolver.resolve(&tc, value.into());
        }
        Err(error_text) => {
            let value = super::value::error_value(&mut tc, &error_text);
            resolver.reject(&tc, value);
        }
    }
    if tc.has_caught() {
        return Err(tc
            .exception()
            .map(|exception| value_to_error_text(&mut tc, exception))
            .unwrap_or_else(|| "unknown code mode exception".to_string()));
    }
    Ok(())
}

pub(super) extern "C" fn promise_rejected(message: v8::PromiseRejectMessage) {
    v8::callback_scope!(unsafe scope, &message);
    let promise = v8::Global::new(scope, message.get_promise());
    let Some(state) = scope.get_slot_mut::<RuntimeState>() else {
        return;
    };
    match message.get_event() {
        v8::PromiseRejectEvent::PromiseRejectWithNoHandler => {
            if state.unhandled_rejections.len() < super::MAX_OUTSTANDING_CALLBACKS_PER_CELL {
                state.unhandled_rejections.push(promise);
            } else {
                state.untracked_rejections += 1;
            }
        }
        v8::PromiseRejectEvent::PromiseHandlerAddedAfterReject => {
            if let Some(index) = state
                .unhandled_rejections
                .iter()
                .position(|pending| pending == &promise)
            {
                state.unhandled_rejections.swap_remove(index);
            } else {
                // V8 emits this event once, only for a rejected promise that
                // previously had no handler. Keep handles bounded while still
                // accounting for handled promises outside the retained prefix.
                state.untracked_rejections = state.untracked_rejections.saturating_sub(1);
            }
        }
        _ => {}
    }
}

/// At a microtask checkpoint, unhandled rejections fail the cell. Completion
/// waits for accepted notifications, but not timers. Remaining tool calls are
/// reported as unawaited work and cancelled by the host before terminal delivery.
pub(super) fn completion_state(
    scope: &mut v8::PinScope<'_, '_>,
    pending_promise: Option<&v8::Global<v8::Promise>>,
) -> CompletionState {
    // Uncatchable exit can leave a top-level promise pending. This isolate
    // belongs to this cell, so never await or pump it again after exit.
    if exit_requested(scope) {
        let stored_value_writes = scope
            .get_slot_mut::<RuntimeState>()
            .map(RuntimeState::stored_value_completion)
            .unwrap_or_default();
        return CompletionState::Completed {
            stored_value_writes,
            error_text: None,
        };
    }
    let unhandled = scope.get_slot::<RuntimeState>().and_then(|state| {
        state
            .unhandled_rejections
            .iter()
            .find(|promise| Some(*promise) != pending_promise)
            .cloned()
    });
    let async_error = if let Some(unhandled) = unhandled {
        let promise = v8::Local::new(scope, &unhandled);
        let reason = promise.result(scope);
        Some(format!(
            "Unhandled promise rejection: {}",
            value_to_error_text(scope, reason)
        ))
    } else if scope
        .get_slot::<RuntimeState>()
        .is_some_and(|state| state.untracked_rejections != 0)
    {
        Some("code mode cell exceeded its unhandled promise rejection tracking limit".to_string())
    } else {
        None
    };
    let error_text = if async_error.is_some() {
        async_error
    } else if let Some(pending_promise) = pending_promise {
        let promise = v8::Local::new(scope, pending_promise);
        match promise.state() {
            v8::PromiseState::Pending => {
                // Called only after a microtask checkpoint. Without a host
                // callback or timer there is no producer that can wake JS.
                if scope.get_slot::<RuntimeState>().is_some_and(|state| {
                    !state.pending_tool_calls.is_empty()
                        || !state.pending_notifications.is_empty()
                        || !state.pending_timeouts.is_empty()
                }) {
                    return CompletionState::Pending;
                }
                Some("unresolved top-level promise: no pending tools, timers, or notifications can resolve it".to_string())
            }
            v8::PromiseState::Fulfilled => None,
            v8::PromiseState::Rejected => {
                let result = promise.result(scope);
                Some(value_to_error_text(scope, result))
            }
        }
    } else {
        None
    };
    // Accepted notifications retain the existing drain contract. Tool calls are
    // cancelled by the owner at completion; make abandonment an explicit failure.
    let error_text = error_text.or_else(|| super::unawaited_tool_error(scope));
    if error_text.is_none()
        && scope
            .get_slot::<RuntimeState>()
            .is_some_and(|state| !state.exit_requested && !state.pending_notifications.is_empty())
    {
        return CompletionState::Pending;
    }
    let stored_value_writes = scope
        .get_slot_mut::<RuntimeState>()
        .map(RuntimeState::stored_value_completion)
        .unwrap_or_default();
    CompletionState::Completed {
        stored_value_writes,
        error_text,
    }
}

fn script_origin<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    resource_name_: &str,
) -> Result<v8::ScriptOrigin<'s>, String> {
    let resource_name = v8::String::new(scope, resource_name_)
        .ok_or_else(|| "failed to allocate script origin".to_string())?;
    let source_map_url = v8::String::new(scope, resource_name_)
        .ok_or_else(|| "failed to allocate source map url".to_string())?;
    Ok(v8::ScriptOrigin::new(
        scope,
        resource_name.into(),
        0,
        0,
        true,
        0,
        Some(source_map_url.into()),
        true,
        false,
        true,
        None,
    ))
}

fn resolve_module_callback<'s>(
    context: v8::Local<'s, v8::Context>,
    specifier: v8::Local<'s, v8::String>,
    _import_attributes: v8::Local<'s, v8::FixedArray>,
    _referrer: v8::Local<'s, v8::Module>,
) -> Option<v8::Local<'s, v8::Module>> {
    v8::callback_scope!(unsafe scope, context);
    let specifier = specifier.to_rust_string_lossy(scope);
    resolve_module(scope, &specifier)
}

pub(super) fn dynamic_import_callback<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    _host_defined_options: v8::Local<'s, v8::Data>,
    _resource_name: v8::Local<'s, v8::Value>,
    specifier: v8::Local<'s, v8::String>,
    _import_attributes: v8::Local<'s, v8::FixedArray>,
) -> Option<v8::Local<'s, v8::Promise>> {
    let specifier = specifier.to_rust_string_lossy(scope);
    let resolver = v8::PromiseResolver::new(scope)?;

    match resolve_module(scope, &specifier) {
        Some(module) => {
            if module.get_status() == v8::ModuleStatus::Uninstantiated
                && module
                    .instantiate_module(scope, resolve_module_callback)
                    .is_none()
            {
                let error = v8::String::new(scope, "failed to instantiate module")
                    .map(Into::into)
                    .unwrap_or_else(|| v8::undefined(scope).into());
                resolver.reject(scope, error);
                return Some(resolver.get_promise(scope));
            }
            if matches!(
                module.get_status(),
                v8::ModuleStatus::Instantiated | v8::ModuleStatus::Evaluated
            ) && module.evaluate(scope).is_none()
            {
                let error = v8::String::new(scope, "failed to evaluate module")
                    .map(Into::into)
                    .unwrap_or_else(|| v8::undefined(scope).into());
                resolver.reject(scope, error);
                return Some(resolver.get_promise(scope));
            }
            let namespace = module.get_module_namespace();
            resolver.resolve(scope, namespace);
            Some(resolver.get_promise(scope))
        }
        None => {
            let error = v8::String::new(scope, "unsupported import in exec")
                .map(Into::into)
                .unwrap_or_else(|| v8::undefined(scope).into());
            resolver.reject(scope, error);
            Some(resolver.get_promise(scope))
        }
    }
}

fn resolve_module<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    specifier: &str,
) -> Option<v8::Local<'s, v8::Module>> {
    if let Some(message) =
        v8::String::new(scope, &format!("Unsupported import in exec: {specifier}"))
    {
        scope.throw_exception(message.into());
    } else {
        scope.throw_exception(v8::undefined(scope).into());
    }
    None
}
