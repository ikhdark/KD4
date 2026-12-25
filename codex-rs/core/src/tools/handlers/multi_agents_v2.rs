//! Implements the MultiAgentV2 collaboration tool surface.

use crate::FunctionCallError;
use crate::agent::AgentStatus;
use self::target::resolve_agent_target;
use crate::tools::context::ToolInvocation;
use crate::tools::context::ToolOutput;
use crate::tools::context::ToolPayload;
use crate::tools::context::boxed_tool_output;
use self::control_errors::collab_agent_error;
use self::control_errors::collab_spawn_error;
use self::json_output::tool_output_code_mode_result;
use self::json_output::tool_output_json_text;
use self::json_output::tool_output_projection_metadata;
use self::json_output::tool_output_response_item;
use self::schema::function_arguments;
use self::spawn::service_tier::apply_spawn_agent_service_tier;
use self::spawn::session_source::thread_spawn_source;
use self::spawn::startup_preflight::worker_startup_preflight;
use self::worker_config::build_agent_resume_config;
use self::worker_config::build_agent_spawn_config_for_step;
use crate::tools::handlers::parse_arguments;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExecutor;
use codex_protocol::AgentPath;
use codex_protocol::items::CollabAgentTool;
use codex_protocol::items::CollabAgentToolCallItem;
use codex_protocol::items::CollabAgentToolCallStatus;
use codex_protocol::items::SubAgentActivityItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::SubAgentActivityKind;
use codex_tools::ToolName;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;

pub(crate) use interrupt_agent::Handler as InterruptAgentHandler;
pub(crate) use list_agents::Handler as ListAgentsHandler;
pub(crate) use message_tool::FollowupTaskHandler;
pub(crate) use message_tool::SendMessageHandler;
pub(crate) use message_tool::ancestor_refusal;
pub(crate) use resource_lock::Handler as AgentLockHandler;
pub(crate) use spawn::Handler as SpawnAgentHandler;
pub(crate) use task::AbandonAgentTaskHandler;
pub(crate) use task::AmendAgentTaskHandler;
pub(crate) use task::GetAgentPartialResultHandler;
pub(crate) use task::GetAgentTaskHandler;
pub(crate) use task::GroupAgentFindingsHandler;
pub(crate) use task::PublishAgentPartialResultHandler;
pub(crate) use task::SetAgentGateHandler;
pub(crate) use task::SubmitAgentReceiptHandler;
pub(crate) use task::WaiveAgentGateHandler;
pub(crate) use wait::Handler as WaitAgentHandler;

#[macro_use]
pub(super) mod json_output;
mod display;
mod interrupt_agent;
mod edit_intents;
pub(crate) use edit_intents::Handler as DeclareEditIntentsHandler;
pub(super) use communication::communication_from_plaintext_message;
pub(super) use communication::communication_from_tool_message;
use report_snapshot::ReportBudget;
use report_snapshot::ReportSnapshot;
use report_snapshot::complete_snapshot_id;
use report_snapshot::retain_snapshot;
use task_store_errors::TaskHealth;
use task_store_errors::assignment_local_failure;
use task_store_errors::task_store_context_error;
use task_store_errors::task_store_error_detail;
use task_store_errors::task_store_failure_detail;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();
mod list_agents;
mod message_tool;
mod resource_lock;
pub(super) mod schema;
pub(super) mod spawn;
mod task;
mod target;
pub(crate) mod wait;
pub(super) mod control_errors;
pub(super) mod worker_config;
mod communication;
mod report_snapshot;
mod task_store_errors;

/// Only for correctable input errors known to precede the requested operation.
/// Preserve the handler's own reason instead of a schema re-explanation.
fn pre_effect_refusal(kind: &str, message: impl Into<String>) -> FunctionCallError {
    FunctionCallError::structured(codex_protocol::tool_failure::ToolFailure::handler_refusal(
        codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
        message,
        kind,
    ))
}

pub(crate) async fn emit_sub_agent_activity(
    session: &crate::session::session::Session,
    turn: &crate::session::turn_context::TurnContext,
    item: SubAgentActivityItem,
) {
    session
        .emit_turn_item_completed(turn, TurnItem::SubAgentActivity(item))
        .await;
}
