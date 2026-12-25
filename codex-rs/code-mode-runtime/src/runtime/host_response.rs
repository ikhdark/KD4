//! Owns settlement of JavaScript promises from host responses.

use serde_json::Value as JsonValue;

use crate::runtime::RuntimeState;
use crate::runtime::value::json_to_v8;
use crate::runtime::value::value_to_error_text;

const COMPLETED_AFTER_DEADLINE: &str = "completed after the nested deadline";

#[derive(Debug)]
pub(in crate::runtime) enum ToolResponseSettlement {
    Completed,
    Failed,
    CompletedAfterDeadline,
}

pub(in crate::runtime) fn resolve_tool_response(
    scope: &mut v8::PinScope<'_, '_>,
    id: String,
    response: Result<JsonValue, String>,
    completed_result: Option<JsonValue>,
) -> Result<Option<(String, ToolResponseSettlement)>, String> {
    let (resolver, tool_name) = {
        let state = scope
            .get_slot_mut::<RuntimeState>()
            .ok_or_else(|| RuntimeState::UNAVAILABLE.to_string())?;
        state.pending_tool_calls.remove(&id)
    }
    .ok_or_else(|| format!("unknown tool call `{id}`"))?;
    if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
        state.causal.result_received();
    }
    let transport_success = response.is_ok();
    let completed_after_deadline = completed_result.is_some();
    tracing::info!(
        target: crate::runtime::module_loader::LOG_TARGET, { event.name = "codex.code_mode_nested_tool.runtime_receipt",
        runtime_tool_call_id = %id,
        tool_name = %tool_name,
        transport_success },
        "runtime received nested result before resolving JavaScript promise"
    );

    let tc = std::pin::pin!(v8::TryCatch::new(scope));
    let mut tc = tc.init();
    let resolver = v8::Local::new(&tc, &resolver);
    let settled = match response {
        Ok(result) => {
            let value = crate::runtime::output_projection::tool_result_to_v8(&mut tc, &result, &tool_name, &id)?;
            resolver.resolve(&tc, value)
        }
        Err(error_text) => {
            let value = crate::runtime::value::error_value(&mut tc, &error_text);
            if let Some(result) = completed_result {
                // A late receipt is not evidence of rollback. Keep exact
                // completed evidence on the same canonical Error.results path
                // used by graph recovery, without reporting timely success.
                let results = serde_json::json!({"completed": {
                    "status": crate::runtime::receipt_status::BatchStatus::Rejected, "value": result,
                    "reason": COMPLETED_AFTER_DEADLINE, "retry_safe": false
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
            .unwrap_or_else(|| crate::runtime::value::UNKNOWN_EXCEPTION.to_string()));
    }
    if settled != Some(true) {
        return Ok(None);
    }
    if codex_protocol::timing::observations::enabled() {
        let _ = codex_protocol::timing::observations::record("nested_promise_settled", "", "", &id,
            serde_json::json!({"transport_success":transport_success, "completed_after_deadline":completed_after_deadline,
                "shared_ns":codex_code_mode_protocol::shared_monotonic_now()}));
    }
    tracing::info!(
        target: crate::runtime::module_loader::LOG_TARGET, { event.name = "codex.code_mode_nested_tool.promise_settled",
        runtime_tool_call_id = %id,
        tool_name = %tool_name },
        "nested result promise settled; JavaScript continuation has not yet run"
    );
    let outcome = if transport_success {
        ToolResponseSettlement::Completed
    } else if completed_after_deadline {
        ToolResponseSettlement::CompletedAfterDeadline
    } else {
        ToolResponseSettlement::Failed
    };
    Ok(Some((id, outcome)))
}

pub(in crate::runtime) fn resolve_notification_response(
    scope: &mut v8::PinScope<'_, '_>,
    id: &str,
    response: Result<(), String>,
) -> Result<(), String> {
    let resolver = {
        let state = scope
            .get_slot_mut::<RuntimeState>()
            .ok_or_else(|| RuntimeState::UNAVAILABLE.to_string())?;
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
            let value = crate::runtime::value::error_value(&mut tc, &error_text);
            resolver.reject(&tc, value);
        }
    }
    if tc.has_caught() {
        return Err(tc
            .exception()
            .map(|exception| value_to_error_text(&mut tc, exception))
            .unwrap_or_else(|| crate::runtime::value::UNKNOWN_EXCEPTION.to_string()));
    }
    Ok(())
}
