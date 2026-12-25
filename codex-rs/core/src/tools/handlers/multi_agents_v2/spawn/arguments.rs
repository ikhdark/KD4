//! Owns the assignment contract a caller supplies to spawn a worker.

use std::path::Path;

use codex_agent_task_store::AcceptanceCriterion;
use codex_agent_task_store::AssignmentDraft;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AssignmentKind;
use codex_agent_task_store::RelevantHandle;
use codex_agent_task_store::RepoScope;

use super::super::*;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SpawnAgentArgs {
    pub(super) assignment: TypedAssignmentArgs,
    pub(super) task_name: String,
    pub(super) cwd: Option<String>,
    pub(super) service_tier: Option<String>,
}

impl SpawnAgentArgs {
    pub(super) fn validate_generic(&self) -> Result<(), FunctionCallError> {
        if self.cwd.as_deref().is_some_and(|cwd| !Path::new(cwd).is_absolute()) {
            return Err(pre_effect_refusal("spawn_agent_cwd", "agent_control/spawn: cwd must be an absolute local directory; assignment scopes remain repository-relative"));
        }
        Ok(())
    }

}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TypedAssignmentArgs {
    objective: String,
    acceptance_criteria: Vec<AcceptanceCriterion>,
    read_scope: Vec<RepoScope>,
    pub(super) write_scope: Vec<RepoScope>,
    stop_condition: String,
    #[serde(default)]
    pub(super) dependencies: Vec<AssignmentId>,
    #[serde(default)]
    risk_hints: Vec<String>,
    required_evidence: Vec<String>,
    // Absent means no extra prohibition, the same contract as an explicit [].
    #[serde(default)]
    prohibited_changes: Vec<codex_agent_task_store::WriteProhibition>,
    #[serde(default)]
    contract_claims: Vec<String>,
    #[serde(default)]
    pub(super) relevant_handles: Vec<RelevantHandle>,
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
            risk_hints: self.risk_hints,
            required_evidence: self.required_evidence,
            prohibited_changes: self.prohibited_changes,
            contract_claims: self.contract_claims,
        }
    }
}
