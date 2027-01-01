//! The registration table of the task tools with their shared id parsing plus store-error mapping.

use super::*;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::StoreError;
use codex_tools::JsonSchema;
use codex_tools::ToolSpec;
use std::sync::Arc;

mod abandonment;
mod amendment;
mod gates;
pub(super) use gates::with_current_attempt;
mod lookup;
mod projection;
mod receipt;
mod spec;

use receipt::handle_submit_agent_receipt;
pub(crate) use receipt::settle_owed_report;
use super::schema::function_spec;
use super::schema::object_schema;
use spec::abandon_agent_task_spec;
use spec::amend_agent_task_spec;
use spec::assignment_id_schema;
use spec::get_agent_task_spec;
use spec::set_agent_gate_spec;
use spec::string_array_schema;
use spec::submit_agent_receipt_spec;
use spec::waive_agent_gate_spec;
use abandonment::handle_abandon_agent_task;
pub(super) use abandonment::stop_and_abandon;
use amendment::handle_amend_agent_task;
use gates::handle_set_agent_gate;
use gates::handle_waive_agent_gate;
use lookup::GetAgentTaskResult;
use lookup::handle_get_agent_task;
pub(super) use lookup::current_action_recovery;
pub(super) use lookup::task_recovery;
use projection::canonical_task_json;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

const GET_AGENT_TASK_TOOL: &str = "get_agent_task";
const SUBMIT_AGENT_RECEIPT_TOOL: &str = "submit_agent_receipt";
const SET_AGENT_GATE_TOOL: &str = "set_agent_gate";
const AMEND_AGENT_TASK_TOOL: &str = "amend_agent_task";
const WAIVE_AGENT_GATE_TOOL: &str = "waive_agent_gate";
const ABANDON_AGENT_TASK_TOOL: &str = "abandon_agent_task";

pub(crate) struct GetAgentTaskHandler {
    pub(crate) worker: bool,
}
pub(crate) use partial_result::GetAgentPartialResultHandler;
pub(crate) use partial_result::PublishAgentPartialResultHandler;
pub(crate) struct SubmitAgentReceiptHandler;
pub(crate) struct SetAgentGateHandler;
pub(crate) struct AmendAgentTaskHandler;
pub(crate) struct WaiveAgentGateHandler;
pub(crate) struct AbandonAgentTaskHandler;

macro_rules! define_handler {
    ($handler:ident, $tool_name:expr, $spec:ident $(($field:ident))?, $handle:ident, $only_reads:expr $(, shares_workspace = $shares:expr)?) => {
        impl ToolExecutor<ToolInvocation> for $handler {
            fn tool_name(&self) -> ToolName {
                ToolName::plain($tool_name)
            }

            fn spec(&self) -> ToolSpec {
                $spec($(self.$field)?)
            }

            // A short write to the task store touches no workspace file. Exclusive access would
            // make it wait, in a cell, for every command that runs beside it.
            fn supports_parallel_tool_calls(&self) -> bool {
                $only_reads $(|| $shares)?
            }

            fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
                Box::pin($handle(invocation))
            }
        }

        impl CoreToolRuntime for $handler {
            fn only_observes(&self, _payload: &ToolPayload) -> bool {
                $only_reads
            }

            fn matches_kind(&self, payload: &ToolPayload) -> bool {
                matches!(payload, ToolPayload::Function { .. })
            }
        }
    };
}

define_handler!(
    GetAgentTaskHandler,
    GET_AGENT_TASK_TOOL,
    get_agent_task_spec(worker),
    handle_get_agent_task,
    true
);
define_handler!(
    SubmitAgentReceiptHandler,
    SUBMIT_AGENT_RECEIPT_TOOL,
    submit_agent_receipt_spec,
    handle_submit_agent_receipt,
    false
);
define_handler!(
    SetAgentGateHandler,
    SET_AGENT_GATE_TOOL,
    set_agent_gate_spec,
    handle_set_agent_gate,
    false,
    shares_workspace = true
);
define_handler!(
    AmendAgentTaskHandler,
    AMEND_AGENT_TASK_TOOL,
    amend_agent_task_spec,
    handle_amend_agent_task,
    false
);
define_handler!(
    WaiveAgentGateHandler,
    WAIVE_AGENT_GATE_TOOL,
    waive_agent_gate_spec,
    handle_waive_agent_gate,
    false
);
define_handler!(
    AbandonAgentTaskHandler,
    ABANDON_AGENT_TASK_TOOL,
    abandon_agent_task_spec,
    handle_abandon_agent_task,
    false
);

fn refusal(tool_name: &str, detail: impl std::fmt::Display) -> String {
    let operation = crate::tools::handlers::native_tools::operation_name(tool_name);
    format!("{}: {detail}", operation.as_deref().unwrap_or(tool_name))
}

fn require_typed_store(
    coordinator: &crate::agent::task_coordinator::AgentTaskCoordinator,
    tool_name: &'static str,
) -> Result<Arc<codex_agent_task_store::LocalAgentTaskStore>, FunctionCallError> {
    coordinator.store().ok_or_else(|| {
        FunctionCallError::RespondToModel(refusal(tool_name, "the typed task store is unavailable"))
    })
}

fn task_store_unavailable(tool_name: &str) -> FunctionCallError {
    FunctionCallError::RespondToModel(refusal(tool_name, "task store is unavailable"))
}

fn parse_assignment_id(
    tool_name: &'static str,
    value: &str,
) -> Result<AssignmentId, FunctionCallError> {
    AssignmentId::parse(value).map_err(|error| task_store_error(tool_name, error))
}

// Only these operations know InvalidAssignment is a pre-effect refusal.
pub(super) fn assignment_refusal(
    tool_name: &'static str,
    kind: &str,
    error: StoreError,
) -> FunctionCallError {
    match error {
        StoreError::InvalidAssignment(_) => argument_refusal(refusal(tool_name, error), kind),
        error => task_store_error(tool_name, error),
    }
}

fn task_store_error(tool_name: &'static str, error: StoreError) -> FunctionCallError {
    let lookup_rejected = tool_name == GET_AGENT_TASK_TOOL
        && matches!(
            &error,
            StoreError::InvalidUuidV7 { .. }
                | StoreError::AssignmentNotFound(_)
                | StoreError::AttemptNotFound(_)
        );
    let message = refusal(tool_name, task_store_error_detail(tool_name, error));
    if lookup_rejected {
        return argument_refusal(message, "get_agent_task_lookup");
    }
    FunctionCallError::RespondToModel(message)
}

mod partial_result;
