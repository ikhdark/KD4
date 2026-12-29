//! The status words shared by several agent results.

mod assignment;
mod interrupt;
mod list;
mod messaging;
mod output;
mod spawn;
mod wait;

pub use assignment::criterion_evidence_policy_schema;
pub use interrupt::create_interrupt_agent_tool_v2;
pub use list::create_list_agents_tool;
pub use messaging::create_followup_task_tool;
pub use messaging::create_send_message_tool;
pub use spawn::SpawnAgentToolOptions;
pub use spawn::create_spawn_agent_tool_v2;
pub use wait::CompletionMode;
pub use wait::WAIT_MAINTENANCE_INTERVAL_MS;
pub use wait::validate_wait_timeout_ms;
pub use wait::wait_agent_tool;

#[derive(Debug, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompletedAgentStatus {
    Completed,
    CompletedWithSurface,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildCompletionReason {
    Completed,
    Cancelled,
    TimedOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentAcceptance {
    NotEvaluated,
}
