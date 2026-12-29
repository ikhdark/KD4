//! Owns the assignment contract a caller supplies to spawn a worker.

use std::path::Path;

use codex_agent_task_store::AssignmentDraft;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AssignmentKind;
use codex_agent_task_store::DeclaredScope;

use super::super::*;
use super::super::criteria::CriterionArgs;

const RELATIVE_CWD_REFUSAL: &str =
    "agent_control/spawn: cwd must be an absolute local directory; assignment scopes remain repository-relative";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SpawnAgentArgs {
    pub(super) assignment: TypedAssignmentArgs,
    pub(super) task_name: String,
    pub(super) cwd: Option<String>,
}

impl SpawnAgentArgs {
    pub(super) fn validate_generic(&self) -> Result<(), FunctionCallError> {
        if self.cwd.as_deref().is_some_and(|cwd| !Path::new(cwd).is_absolute()) {
            return Err(argument_refusal(RELATIVE_CWD_REFUSAL, "spawn_agent_cwd"));
        }
        Ok(())
    }

}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TypedAssignmentArgs {
    objective: String,
    acceptance_criteria: Vec<CriterionArgs>,
    // Admission still asks a read-only assignment for its inputs.
    #[serde(default)]
    read_scope: Vec<DeclaredScope>,
    pub(super) write_scope: Vec<DeclaredScope>,
    #[serde(default)]
    stop_condition: String,
    #[serde(default)]
    pub(super) dependencies: Vec<AssignmentId>,
    // Absent means no extra prohibition, the same contract as an explicit [].
    #[serde(default)]
    prohibited_changes: Vec<codex_agent_task_store::WriteProhibition<DeclaredScope>>,
}

impl TypedAssignmentArgs {
    pub(super) fn kind(&self) -> AssignmentKind {
        if self.write_scope.is_empty() {
            AssignmentKind::ReadOnly
        } else {
            AssignmentKind::ScopedWrite
        }
    }

    pub(super) fn into_draft(
        self,
        root_session_id: String,
        assignment_kind: AssignmentKind,
    ) -> AssignmentDraft {
        AssignmentDraft {
            root_session_id,
            assignment_kind,
            capability_profile: assignment_kind.capability_profile(),
            objective: self.objective,
            acceptance_criteria: self.acceptance_criteria.into_iter().map(Into::into).collect(),
            read_scope: self.read_scope,
            write_scope: self.write_scope,
            stop_condition: self.stop_condition,
            dependencies: self.dependencies,
            prohibited_changes: self.prohibited_changes,
        }
    }
}
