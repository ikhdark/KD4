//! Dispatch one nested invocation through its existing tool owner. Keep
//! cancellation, evidence publication and terminal settlement in call order.

use std::sync::Arc;

use codex_code_mode::CodeModeNestedToolCall;
use codex_code_mode::NestedCancellation;
use codex_command_analysis::command_mutation::CommandWorkspaceAccess;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolFailure;
use serde_json::Value as JsonValue;

use crate::FunctionCallError;
use crate::tools::context::ToolDispatchState;
use crate::tools::context::ToolPayload;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::router::ToolCall;

use super::ExecContext;
use super::PUBLIC_TOOL_NAME;
use super::dispatch_input::build_nested_tool_payload;
use super::is_exec_tool_name;
use super::operation_evidence;

mod failed_call;
mod packet_evidence;
mod refused_call;
mod required_outcome;
mod returned_call;

const NESTED_DISPATCH_TARGET: &str = module_path!();

/// One admitted nested call, as each of its possible endings needs to see it.
#[derive(Clone, Copy)]
struct AdmittedCall<'a> {
    identity: operation_evidence::CallIdentity<'a>,
    packet_ordinal: usize,
    recovery_only: bool,
    dispatch_state: &'a Arc<ToolDispatchState>,
    tool_runtime: &'a ToolCallRuntime,
    cancellation: &'a NestedCancellation,
}

/// What is known about the selected tool once its dispatch returned.
#[derive(Clone, Copy)]
struct SelectedTool {
    no_dispatch_hooks: bool,
    changes_nothing: bool,
    native_command: bool,
    native_read: bool,
    native_read_without_hooks: bool,
}

impl SelectedTool {
    /// Whether the settled call certainly changed nothing. A read that was cut off may lack the
    /// evidence of its end, but it has no effect that is still open.
    fn settled_without_effects(self, failure: Option<&ToolFailure>) -> bool {
        let Some(failure) = failure else { return self.changes_nothing };
        self.no_dispatch_hooks
            && failure.live_operations.is_empty()
            && match failure.effects {
                ToolEffectsState::None => true,
                ToolEffectsState::Unknown => self.changes_nothing,
                ToolEffectsState::Reported => false,
            }
    }
}

pub(super) async fn call_nested_tool(
    exec: ExecContext,
    tool_runtime: ToolCallRuntime,
    mut invocation: CodeModeNestedToolCall,
    cancellation: NestedCancellation,
) -> Result<JsonValue, FunctionCallError> {
    let request_started_at = std::time::Instant::now();
    let CodeModeNestedToolCall {
        ref cell_id,
        ref parent_tool_call_id,
        ref runtime_tool_call_id,
        ref tool_name,
        tool_kind,
        ..
    } = invocation;
    let input = invocation.input.take();
    let nested_call_id = format!(
        "{PUBLIC_TOOL_NAME}-{}-{runtime_tool_call_id}",
        cell_id.as_str()
    );
    let native_name = tool_runtime.native_name(tool_name);
    // The payload is built after admission. A native read is no group and its
    // hooks match by name, so a stand-in answers for it until the dispatch does.
    let native_read_without_hooks = native_name.is_some_and(codex_code_mode::is_read_name)
        && !tool_runtime.dispatch_hook_may_run(&ToolCall {
            tool_name: tool_name.clone(),
            call_id: nested_call_id.clone(),
            payload: ToolPayload::Function { arguments: String::new() },
        });
    let recovery_arguments = (native_read_without_hooks && native_name == Some("read_tool_output"))
        .then_some(input.as_ref()).flatten();
    let dispatch_state = Arc::new(ToolDispatchState::new());
    if native_read_without_hooks {
        dispatch_state.record_access(CommandWorkspaceAccess::ReadOnly);
    }
    let identity = operation_evidence::CallIdentity {
        exec: &exec,
        cell_id,
        call_id: &nested_call_id,
        parent_call_id: parent_tool_call_id.as_deref(),
        runtime_tool_call_id,
        tool_name,
        native_name,
    };
    let (packet_ordinal, recovery_only) = exec
        .session
        .services
        .code_mode_service
        .admit_packet_call(
            identity,
            Arc::clone(&dispatch_state),
            recovery_arguments,
        )
        .map_err(|mut failure| {
            exec.report_failure(&tool_name.to_string(), &nested_call_id, cell_id.as_str(), &failure.message);
            if let Some(JsonValue::Object(details)) = failure.details.as_mut() {
                details.insert("call_id".to_string(), serde_json::json!(&nested_call_id));
                details.insert("cell_id".to_string(), serde_json::json!(cell_id.as_str()));
                details.insert("runtime_tool_call_id".to_string(), serde_json::json!(runtime_tool_call_id));
            }
            FunctionCallError::structured(failure)
        })?;
    let admitted = AdmittedCall {
        identity,
        packet_ordinal,
        recovery_only,
        dispatch_state: &dispatch_state,
        tool_runtime: &tool_runtime,
        cancellation: &cancellation,
    };
    if is_exec_tool_name(tool_name) {
        return Err(refused_call::refuse_recursion(admitted, tool_kind, request_started_at).await);
    }
    // The first poll runs under the user-intent fence (invoke_with_user_intent)
    // so packet admission is ordered against steering. Payload construction and
    // cloning are proportional to the input and have no effects; run them after
    // the fence is released.
    // Handler entry re-checks the fence before any effect.
    tokio::task::yield_now().await;

    let payload = match build_nested_tool_payload(tool_kind, tool_name, native_name, input) {
        Ok(payload) => payload,
        Err(error) => {
            return Err(refused_call::refuse_payload(admitted, tool_kind, request_started_at, error).await);
        }
    };
    exec.turn.turn_timing_state.record_nested_dependencies(cell_id.as_str(),
        runtime_tool_call_id, parent_tool_call_id.as_deref(), invocation.causal_predecessors.take());
    let call = ToolCall {
        tool_name: tool_name.clone(),
        call_id: nested_call_id.clone(),
        payload: payload.clone(),
    };
    // Keep result/evidence adapters on the selected original owner too.
    // Malformed groups still enter the normal failure/packet-settlement path.
    let resolved = tool_runtime.resolve_tool_call(call.clone());
    let owner = resolved.as_ref().map(crate::tools::router::ResolvedToolCall::call).unwrap_or(&call);
    let tool_name = owner.tool_name.clone();
    let native_name = tool_runtime.native_name(&tool_name);
    let native_read = native_name.is_some_and(codex_code_mode::is_read_name);
    let native_command = native_name.is_some_and(codex_code_mode::is_command_name);
    let admitted = AdmittedCall {
        identity: operation_evidence::CallIdentity { tool_name: &tool_name, native_name, ..identity },
        ..admitted
    };
    let payload = owner.payload.clone();

    let dispatch_started_at = std::time::Instant::now();
    let result = tool_runtime
        .clone()
        .handle_nested_tool_call(
            call,
            resolved,
            &invocation,
            &cancellation,
            Arc::clone(&dispatch_state),
        )
        .await;
    let no_dispatch_hooks = !dispatch_state.tool_hook_may_run();
    let tool = SelectedTool {
        no_dispatch_hooks,
        changes_nothing: dispatch_state.changes_nothing(),
        native_command,
        native_read,
        native_read_without_hooks: native_read_without_hooks && native_read && no_dispatch_hooks,
    };
    match result {
        Err(error) => Err(failed_call::settle_failed_call(admitted, tool, &payload, dispatch_started_at, error).await),
        Ok(result) => {
            returned_call::settle_returned_call(
                admitted, tool, payload, dispatch_started_at, result,
            )
            .await
        }
    }
}
