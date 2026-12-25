//! Owns which wait_agent argument combinations are valid.

use super::super::*;

const ACCEPTANCE_MODE_CONFLICT: &str =
    "acceptance selects a separate wait mode; only acceptance_cursor and timeout_ms may accompany it";
const DEPENDENCY_MODE_CONFLICT: &str =
    "dependencies_only cannot combine with mailbox_only, targets, completion_mode or cursor; dependency_cursor requires dependencies_only";
const TARGET_MODE_CONFLICT: &str =
    "agent_team/wait: nonempty targets selects completion waiting; do not combine it with mailbox_only or cursor. completion_mode requires targets";
const EMPTY_ACCEPTANCE_TARGETS: &str =
    "agent_team/wait: acceptance requires nonempty targets with nonempty criterion selections";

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

impl WaitArgs {
    pub(super) fn validate(&self) -> Result<(), FunctionCallError> {
        let invalid_arguments = |message: &'static str| argument_refusal(message, "wait_agent_arguments");
        if (self.acceptance.is_some() && (self.dependencies_only || self.mailbox_only
            || self.targets.is_some() || self.cursor.is_some() || self.completion_mode.is_some()
            || self.dependency_cursor.is_some()))
            || (self.acceptance_cursor.is_some() && self.acceptance.is_none())
        {
            return Err(invalid_arguments(ACCEPTANCE_MODE_CONFLICT));
        }
        if (self.dependencies_only && (self.mailbox_only || self.targets.is_some() || self.cursor.is_some() || self.completion_mode.is_some()))
            || (self.dependency_cursor.is_some() && !self.dependencies_only)
        {
            return Err(invalid_arguments(DEPENDENCY_MODE_CONFLICT));
        }
        if (self.targets.is_some() && (self.mailbox_only || self.cursor.is_some()))
            || (self.completion_mode.is_some() && self.targets.is_none())
            || self.targets.as_ref().is_some_and(Vec::is_empty)
        {
            return Err(invalid_arguments(TARGET_MODE_CONFLICT));
        }
        if self.acceptance.as_ref().is_some_and(|targets| {
            targets.is_empty()
                || targets.iter().any(|target| {
                    target.criterion_ids.is_empty()
                        || target.criterion_ids.iter().any(|id| id.trim().is_empty())
                })
        }) {
            return Err(invalid_arguments(EMPTY_ACCEPTANCE_TARGETS));
        }
        Ok(())
    }
}
