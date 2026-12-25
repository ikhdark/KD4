//! Owns the advisory overlap report returned with an admitted assignment.

use serde::Deserialize;
use serde::Serialize;

use crate::AssignmentId;
use crate::AttemptId;
use crate::RepoScope;
use super::Assignment;
use super::super::Attempt;
use super::super::DependencyAdmission;

#[doc(hidden)]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AdmissionOverlapSummary {
    pub benign_read_overlap_count: u32,
    pub warnings: Vec<TaskOverlapWarning>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct TaskOverlapWarning {
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub task_name: Option<String>,
    pub agent_path: Option<String>,
    pub thread_id: Option<String>,
    pub kind: TaskOverlapKind,
    pub objective_matches: bool,
    pub deliverable_overlap: bool,
    pub contract_overlap: bool,
    pub scope_overlap: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub existing_write_scope: Option<RepoScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_write_scope: Option<RepoScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub existing_write_requested_read: Option<ReadWriteDependency>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_write_existing_read: Option<ReadWriteDependency>,
    pub next_action: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskOverlapKind {
    PotentialDuplicate,
    RelatedWork,
    WriteScopeConflict,
    ReadWriteDependency,
    ContractOverlap,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ReadWriteDependency {
    pub write_scope: RepoScope,
    pub read_scope: RepoScope,
}

#[doc(hidden)]
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationPlan {
    #[default]
    SingleWriter,
    RootOwned,
}

#[doc(hidden)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdmittedAssignment {
    pub assignment: Assignment,
    pub attempt: Attempt,
    pub dependency_admissions: Vec<DependencyAdmission>,
    pub overlaps: AdmissionOverlapSummary,
    pub integration_plan: IntegrationPlan,
}
