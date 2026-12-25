pub(crate) mod attempt_result;
pub(crate) mod control;
pub(crate) mod receipt_text;
mod registry;
pub(crate) mod resource_locks;
pub(crate) mod status;
pub(crate) mod task_capabilities;
pub(crate) mod task_coordinator;
pub(crate) mod task_metrics;

pub(crate) use codex_protocol::protocol::AgentStatus;
pub(crate) use control::AgentControl;
pub(crate) use registry::AgentRegistry;
pub(crate) use registry::AgentTreeClosingGuard;
pub(crate) use registry::next_thread_spawn_depth;
pub(crate) use status::agent_status_from_event;
