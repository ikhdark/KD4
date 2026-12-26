//! Owns which wait_agent argument combinations are valid.

use super::super::*;
use crate::agent::control::completion::CompletionMode;
use crate::agent::control::completion::SelectedContinuation;

const ACCEPTANCE_MODE_CONFLICT: &str =
    "acceptance selects a separate wait mode; only acceptance_cursor and timeout_ms may accompany it";
const DEPENDENCY_MODE_CONFLICT: &str =
    "dependencies_only cannot combine with mailbox_only, targets, continuation, completion_mode or cursor; dependency_cursor requires dependencies_only";
const TARGET_MODE_CONFLICT: &str =
    "agent_team/wait: use nonempty targets to start a selected wait or continuation to resume one, not both. Do not combine either with mailbox_only or cursor. completion_mode requires targets";
const EMPTY_ACCEPTANCE_TARGETS: &str =
    "agent_team/wait: acceptance requires nonempty targets with nonempty criterion selections";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WaitArgs {
    pub(super) acceptance: Option<Vec<codex_agent_task_store::AcceptanceTarget>>,
    pub(super) acceptance_cursor: Option<String>,
    pub(super) targets: Option<Vec<String>>,
    pub(super) completion_mode: Option<CompletionMode>,
    pub(super) continuation: Option<SelectedContinuation>,
    #[serde(default)]
    pub(super) mailbox_only: bool,
    #[serde(default)]
    pub(super) dependencies_only: bool,
    pub(super) dependency_cursor: Option<String>,
    pub(super) timeout_ms: Option<i64>,
    pub(super) cursor: Option<String>,
}

pub(super) enum SelectedWait<'a> {
    New { targets: &'a [String], mode: CompletionMode },
    Resume(&'a SelectedContinuation),
}

impl WaitArgs {
    /// Access only after validation has made the two selection paths exclusive.
    pub(super) fn selected(&self) -> Option<SelectedWait<'_>> {
        match (&self.targets, &self.continuation) {
            (Some(targets), None) => Some(SelectedWait::New {
                targets,
                mode: self.completion_mode.unwrap_or_default(),
            }),
            (None, Some(continuation)) => Some(SelectedWait::Resume(continuation)),
            (None, None) => None,
            (Some(_), Some(_)) => unreachable!("validated selection modes are exclusive"),
        }
    }

    pub(super) fn validate(&self) -> Result<(), FunctionCallError> {
        let invalid_arguments = |message: &'static str| argument_refusal(message, "wait_agent_arguments");
        let has_selection = self.targets.is_some() || self.continuation.is_some();
        if (self.acceptance.is_some() && (self.dependencies_only || self.mailbox_only
            || has_selection || self.cursor.is_some() || self.completion_mode.is_some()
            || self.dependency_cursor.is_some()))
            || (self.acceptance_cursor.is_some() && self.acceptance.is_none())
        {
            return Err(invalid_arguments(ACCEPTANCE_MODE_CONFLICT));
        }
        if (self.dependencies_only && (self.mailbox_only || has_selection || self.cursor.is_some() || self.completion_mode.is_some()))
            || (self.dependency_cursor.is_some() && !self.dependencies_only)
        {
            return Err(invalid_arguments(DEPENDENCY_MODE_CONFLICT));
        }
        if (has_selection && (self.mailbox_only || self.cursor.is_some()))
            || (self.targets.is_some() && self.continuation.is_some())
            || (self.completion_mode.is_some() && self.targets.is_none())
            || self.targets.as_ref().is_some_and(Vec::is_empty)
            || self.continuation.as_ref().is_some_and(|resume| resume.pending.is_empty())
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
