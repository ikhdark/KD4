//! Owns the assignment contract a caller supplies to spawn a worker.

use std::path::Path;

use codex_agent_task_store::AcceptanceCriterion;
use codex_agent_task_store::AssignmentDraft;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AssignmentKind;
use codex_agent_task_store::AssignmentRelation;
use codex_agent_task_store::DeclaredScope;
use codex_agent_task_store::WriteProhibition;

use super::super::*;
use super::super::criteria::CriterionArgs;

fn missing_field(field: &str) -> FunctionCallError {
    argument_refusal(
        format!("assignment.{field} is required unless takes_over or reviews supplies it"),
        "spawn_agent_assignment",
    )
}

/// A contract that builds on no other worker, with everything it has to say for itself.
pub(super) struct OwnContract {
    pub(super) objective: String,
    pub(super) acceptance_criteria: Vec<CriterionArgs>,
    pub(super) write_scope: Vec<DeclaredScope>,
}

impl AssignmentRequest {
    pub(super) fn own_contract(&self) -> Result<OwnContract, FunctionCallError> {
        Ok(OwnContract {
            objective: self.objective.clone().ok_or_else(|| missing_field("objective"))?,
            acceptance_criteria: self.acceptance_criteria.clone().ok_or_else(|| missing_field("acceptance_criteria"))?,
            write_scope: self.write_scope.clone().ok_or_else(|| missing_field("write_scope"))?,
        })
    }
}

const RELATIVE_CWD_REFUSAL: &str =
    "agent_control/spawn: cwd must be an absolute local directory; assignment scopes remain repository-relative";

/// What the caller wrote. `contract` completes it into `SpawnAgentArgs` when the worker starts.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SpawnRequest {
    pub(super) assignment: AssignmentRequest,
    pub(super) task_name: String,
    pub(super) cwd: Option<String>,
    /// Set by the host for every worker of a race.
    #[serde(skip)]
    pub(super) rival: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AssignmentRequest {
    pub(super) objective: Option<String>,
    pub(super) acceptance_criteria: Option<Vec<CriterionArgs>>,
    pub(super) read_scope: Option<Vec<DeclaredScope>>,
    pub(super) write_scope: Option<Vec<DeclaredScope>>,
    pub(super) stop_condition: Option<String>,
    /// Workers by name, or assignments by ID.
    #[serde(default)]
    pub(super) dependencies: Vec<String>,
    // Absent means no extra prohibition, the same contract as an explicit [].
    pub(super) prohibited_changes: Option<Vec<WriteProhibition<DeclaredScope>>>,
    pub(super) takes_over: Option<String>,
    pub(super) reviews: Option<String>,
}

#[derive(Debug)]
pub(super) struct SpawnAgentArgs {
    pub(super) assignment: TypedAssignmentArgs,
    pub(super) task_name: String,
    pub(super) cwd: Option<String>,
}

impl SpawnRequest {
    pub(super) fn validate_generic(&self) -> Result<(), FunctionCallError> {
        if self.cwd.as_deref().is_some_and(|cwd| !Path::new(cwd).is_absolute()) {
            return Err(argument_refusal(RELATIVE_CWD_REFUSAL, "spawn_agent_cwd"));
        }
        if self.assignment.takes_over.is_none() && self.assignment.reviews.is_none() {
            self.assignment.own_contract()?;
        }
        Ok(())
    }

}

#[derive(Clone, Debug)]
pub(super) struct TypedAssignmentArgs {
    pub(super) objective: String,
    pub(super) acceptance_criteria: Vec<AcceptanceCriterion>,
    // Admission still asks a read-only assignment for its inputs.
    pub(super) read_scope: Vec<DeclaredScope>,
    pub(super) write_scope: Vec<DeclaredScope>,
    pub(super) stop_condition: String,
    pub(super) dependencies: Vec<AssignmentId>,
    pub(super) prohibited_changes: Vec<WriteProhibition<DeclaredScope>>,
    pub(super) relation: Option<AssignmentRelation>,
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
            acceptance_criteria: self.acceptance_criteria,
            read_scope: self.read_scope,
            write_scope: self.write_scope,
            stop_condition: self.stop_condition,
            dependencies: self.dependencies,
            prohibited_changes: self.prohibited_changes,
            relation: self.relation,
        }
    }
}
