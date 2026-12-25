//! Owns which wait_agent argument combinations are valid.

use super::super::*;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WaitArgs {
    pub(super) acceptance: Option<Vec<codex_agent_task_store::AcceptanceTarget>>,
    pub(super) acceptance_cursor: Option<String>,
    pub(super) targets: Option<Vec<String>>,
    pub(super) completion_mode: Option<crate::agent::control::completion::CompletionMode>,
    #[serde(default)]
    pub(super) mailbox_only: bool,
    #[serde(default)]
    pub(super) dependencies_only: bool,
    pub(super) dependency_cursor: Option<String>,
    pub(super) timeout_ms: Option<i64>,
    pub(super) cursor: Option<String>,
}
