//! Assignment admission, immutable task capsules, and additive corrections.

mod admission_overlap;

use chrono::DateTime;
use chrono::Utc;
use serde::Deserialize;
use serde::Serialize;
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;

use super::evidence::is_inspection_requirement;
use crate::AssignmentId;
use crate::Attempt;
use crate::AttemptId;
use crate::DeclaredScope;
use crate::GateStatus;
use crate::RepoScope;
use crate::StoreError;
use crate::StoreResult;
use crate::scope::normalize_declared_scopes;
use crate::scope::repository_identity;
pub use admission_overlap::AdmissionOverlapSummary;
pub use admission_overlap::AdmittedAssignment;
pub use admission_overlap::IntegrationPlan;
pub use admission_overlap::ReadWriteDependency;
pub use admission_overlap::TaskOverlapKind;
pub use admission_overlap::TaskOverlapWarning;

task_wire_enum! {
    #[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
    pub enum AssignmentKind {
        ReadOnly => "read_only",
        ScopedWrite => "scoped_write",
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityProfile {
    ReadSearch,
    ScopedSourceWrite,
}

impl AssignmentKind {
    pub fn capability_profile(self) -> CapabilityProfile {
        match self {
            Self::ReadOnly => CapabilityProfile::ReadSearch,
            Self::ScopedWrite => CapabilityProfile::ScopedSourceWrite,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AcceptanceCriterion {
    pub id: String,
    pub text: String,
    pub evidence_policy: CriterionEvidencePolicy,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CriterionEvidenceRequirement {
    #[default]
    ReportOnly,
    SourceInspection,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct CriterionEvidencePolicy {
    pub kind: CriterionEvidenceRequirement,
    /// Exact immutable assignment requirement, not an agent-authored coverage label.
    pub required_evidence: Option<String>,
}

const REPORT_ONLY_BINDS_NOTHING: &str = "report_only cannot bind a required_evidence entry";
const EVIDENCE_POLICY_NEEDS_BINDING: &str = "source_inspection requires an exact required_evidence binding";
const SOURCE_INSPECTION_REQUIREMENT_FORM: &str =
    "source_inspection requires inspect:<normalized repository-relative file>";
const CRITERION_POLICY_NEEDS_ASSIGNMENT_ENTRY: &str =
    "criterion policy must bind an assignment required_evidence entry";

impl AcceptanceCriterion {
    fn validate_evidence_policy(&self) -> StoreResult<()> {
        let policy = &self.evidence_policy;

        match policy.kind {
            CriterionEvidenceRequirement::ReportOnly => {
                if policy.required_evidence.is_some() {
                    return Err(StoreError::InvalidAssignment(
                        REPORT_ONLY_BINDS_NOTHING.into(),
                    ));
                }
            }
            CriterionEvidenceRequirement::SourceInspection => {
                let requirement = policy.required_evidence.as_deref()
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| StoreError::InvalidAssignment(
                        EVIDENCE_POLICY_NEEDS_BINDING.into(),
                    ))?;
                if !is_inspection_requirement(requirement) {
                    return Err(StoreError::InvalidAssignment(
                        SOURCE_INSPECTION_REQUIREMENT_FORM.into(),
                    ));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn validate_evidence_binding(&self, required_evidence: &[String]) -> StoreResult<()> {
        self.validate_evidence_policy()?;
        if let Some(requirement) = &self.evidence_policy.required_evidence
            && !required_evidence.contains(requirement)
        {
            return Err(StoreError::InvalidAssignment(
                CRITERION_POLICY_NEEDS_ASSIGNMENT_ENTRY.into(),
            ));
        }
        Ok(())
    }
}

/// The native evidence an assignment requires is what its criteria bind, in order and once each.
fn required_evidence_of(criteria: &[AcceptanceCriterion]) -> Vec<String> {
    let mut seen = HashSet::new();
    criteria.iter()
        .filter_map(|criterion| criterion.evidence_policy.required_evidence.as_deref())
        .filter(|required| seen.insert(*required))
        .map(str::to_owned)
        .collect()
}

#[derive(Clone, Debug)]
pub struct AssignmentDraft {
    pub root_session_id: String,
    pub assignment_kind: AssignmentKind,
    pub capability_profile: CapabilityProfile,
    pub objective: String,
    pub acceptance_criteria: Vec<AcceptanceCriterion>,
    pub read_scope: Vec<DeclaredScope>,
    pub write_scope: Vec<DeclaredScope>,
    /// Empty when the objective and its criteria already say when to stop.
    pub stop_condition: String,
    pub dependencies: Vec<AssignmentId>,
    pub prohibited_changes: Vec<crate::WriteProhibition<DeclaredScope>>,
    pub relation: Option<crate::AssignmentRelation>,
}

const ACCEPTANCE_CRITERION_REQUIRED: &str = "at least one acceptance criterion is required";

impl AssignmentDraft {
    pub fn normalize(self, repo_root: &Path) -> StoreResult<Assignment> {
        validate_nonempty("root_session_id", &self.root_session_id)?;
        validate_nonempty("objective", &self.objective)?;
        if self.capability_profile != self.assignment_kind.capability_profile() {
            return Err(StoreError::InvalidAssignment(format!(
                "assignment_kind {:?} requires capability profile {:?}",
                self.assignment_kind,
                self.assignment_kind.capability_profile()
            )));
        }
        if self.acceptance_criteria.is_empty() {
            return Err(StoreError::InvalidAssignment(
                ACCEPTANCE_CRITERION_REQUIRED.to_string(),
            ));
        }
        let mut criterion_ids = HashSet::new();
        for criterion in &self.acceptance_criteria {
            validate_nonempty("criterion id", &criterion.id)?;
            validate_nonempty("criterion text", &criterion.text)?;
            if !criterion_ids.insert(criterion.id.as_str()) {
                return Err(StoreError::InvalidAssignment(format!(
                    "duplicate acceptance criterion id {}",
                    criterion.id
                )));
            }
        }
        let mut dependency_ids = HashSet::new();
        for dependency in &self.dependencies {
            if !dependency_ids.insert(*dependency) {
                return Err(StoreError::InvalidAssignment(format!(
                    "duplicate dependency {dependency}"
                )));
            }
        }
        let read_scope = normalize_declared_scopes(repo_root, &self.read_scope)?;
        let write_scope = crate::write_contract::normalize_write_scope(repo_root, &self.write_scope)?;
        let assignment = Assignment {
            assignment_id: AssignmentId::new(),
            root_session_id: self.root_session_id,
            repository_id: repository_identity(repo_root)?.id,
            assignment_kind: self.assignment_kind,
            capability_profile: self.capability_profile,
            objective: self.objective,
            required_evidence: required_evidence_of(&self.acceptance_criteria),
            acceptance_criteria: self.acceptance_criteria,
            read_scope,
            write_scope,
            stop_condition: self.stop_condition,
            dependencies: self.dependencies,
            prohibited_changes: crate::write_contract::normalize_write_prohibitions(repo_root, &self.prohibited_changes)?,
            relation: self.relation,
            workspace_id: String::new(),
            integration_plan: IntegrationPlan::SingleWriter,
            // Set by selective admission, which is the only place overlap is computed.
            benign_read_overlap_count: 0,
            task_capsule: None,
            created_at: Utc::now(),
        };
        assignment.validate_kind_contract()?;
        assignment.require_admissible_contract(None)?;
        Ok(assignment)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Assignment {
    pub assignment_id: AssignmentId,
    pub root_session_id: String,
    /// Stable hash of the Git repository lineage (or canonical root outside Git). The private
    /// absolute worktree root is stored separately and never included in task-facing JSON.
    pub repository_id: String,
    /// Stable identity of the selected checkout.
    pub workspace_id: String,
    pub assignment_kind: AssignmentKind,
    pub capability_profile: CapabilityProfile,
    pub objective: String,
    pub acceptance_criteria: Vec<AcceptanceCriterion>,
    pub read_scope: Vec<RepoScope>,
    pub write_scope: Vec<RepoScope>,
    pub stop_condition: String,
    pub dependencies: Vec<AssignmentId>,
    pub required_evidence: Vec<String>,
    pub prohibited_changes: Vec<crate::WriteProhibition>,
    /// Durable integration ownership selected by admission and enforced by the spawn bootstrap.
    pub integration_plan: IntegrationPlan,
    /// Count of concurrently active assignments whose read scope overlapped this one at
    /// admission. Benign for correctness, but it is the direct signal of duplicated
    /// repository discovery across agents, so it is retained for terminal usage metrics.
    pub benign_read_overlap_count: u32,
    /// The other worker's attempt that this assignment builds on, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation: Option<crate::AssignmentRelation>,
    /// Immutable canonical `TaskCapsuleV1` JSON attached before the child is launched.
    pub task_capsule: Option<String>,
    pub created_at: DateTime<Utc>,
}

const READ_ONLY_NEEDS_READ_SCOPE: &str = "read-only assignments require a non-empty read_scope";
const SCOPED_WRITE_NEEDS_WRITE_SCOPE: &str = "scoped writes require a non-empty write_scope";

fn contract_needs_too_many_inspections(needed: usize) -> String {
    format!("contract needs {needed} distinct source inspections; at most {} fit in an attempt", crate::MAX_VALIDATION_CALLS_PER_TASK)
}

impl Assignment {
    pub(crate) fn require_evidence_bindings(&self, criteria: &[AcceptanceCriterion]) -> StoreResult<()> {
        criteria.iter().try_for_each(|criterion| criterion.validate_evidence_binding(&self.required_evidence))
    }

    // Checked when a draft or a correction is admitted, never on a stored
    // contract: an admitted attempt can always seal.
    fn require_admissible_contract(&self, amendment: Option<&AttemptAmendment>) -> StoreResult<()> {
        crate::require_write_contract(self, amendment)?;
        let criteria = self.effective_criteria(amendment);
        if self.capability_profile != CapabilityProfile::ScopedSourceWrite {
            self.require_evidence_bindings(&criteria)?;
        }
        // Every effective criterion is bound to the immutable requirements.
        let needed = self.required_evidence.iter().collect::<HashSet<_>>().len();
        if needed > crate::MAX_VALIDATION_CALLS_PER_TASK {
            return Err(StoreError::InvalidAssignment(contract_needs_too_many_inspections(needed)));
        }
        Ok(())
    }

    /// Whether a completed receipt may report this result for a criterion. A reviewer that
    /// finds a criterion unmet has done its work; anyone else has to meet it.
    pub(crate) fn completes_with(&self, status: crate::CriterionStatus) -> bool {
        match status {
            crate::CriterionStatus::Passed => true,
            crate::CriterionStatus::Failed => self.relation.is_some_and(|relation| relation.is_review()),
            crate::CriterionStatus::NotRun => false,
        }
    }

    fn validate_kind_contract(&self) -> StoreResult<()> {
        let invalid = |detail: &str| Err(StoreError::InvalidAssignment(detail.to_string()));
        match self.assignment_kind {
            AssignmentKind::ReadOnly => {
                if self.read_scope.is_empty() {
                    return invalid(READ_ONLY_NEEDS_READ_SCOPE);
                }
            }
            AssignmentKind::ScopedWrite => {
                if self.write_scope.is_empty() {
                    return invalid(SCOPED_WRITE_NEEDS_WRITE_SCOPE);
                }
            }
        }
        Ok(())
    }
}

/// An input file the host found in the admitted scopes, with whether it existed then.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TaskCapsuleHandle {
    pub path: String,
    pub existed: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TaskCapsuleV1 {
    pub schema_version: u8,
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub assignment_kind: AssignmentKind,
    pub capability_profile: CapabilityProfile,
    pub requirements: Vec<AcceptanceCriterion>,
    pub objective: String,
    pub read_scope: Vec<RepoScope>,
    pub write_scope: Vec<RepoScope>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stop_condition: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<AssignmentId>,
    pub integration_plan: IntegrationPlan,
    pub relevant_handles: Vec<TaskCapsuleHandle>,
    pub workspace_manifest_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_manifest: Option<crate::SourceManifest>,
    pub prohibited_changes: Vec<crate::WriteProhibition>,
    pub required_evidence: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation: Option<crate::AssignmentRelation>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AttemptAmendment {
    /// Host-captured correction baseline; caller-supplied values are replaced at admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_manifest: Option<crate::SourceManifest>,
    pub reason: String,
    pub objective: Option<String>,
    pub acceptance_criteria: Option<Vec<AcceptanceCriterion>>,
    pub stop_condition: Option<String>,
}

/// Current specification, distinct from the immutable original assignment.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct EffectiveTaskContract {
    pub objective: String,
    pub acceptance_criteria: Vec<AcceptanceCriterion>,
    pub stop_condition: String,
}

fn corrected_task_text(original: &str, value: &str) -> String {
    format!("{original}\n\nCorrection (additional; original requirements still apply):\n{value}")
}

impl Assignment {
    /// Original typed obligations retain their identity and policy; corrections
    /// can append new criteria. The original assignment is never rewritten.
    pub fn effective_criteria<'a>(
        &'a self,
        amendment: Option<&'a AttemptAmendment>,
    ) -> Cow<'a, [AcceptanceCriterion]> {
        let Some(correction) = amendment.and_then(|value| value.acceptance_criteria.as_deref())
        else {
            return Cow::Borrowed(&self.acceptance_criteria);
        };
        if correction.starts_with(&self.acceptance_criteria) {
            return Cow::Borrowed(correction);
        }

        // Amendments may supply only additions. Keep the original order and
        // evidence policy before appending any new criteria.
        let mut criteria = self.acceptance_criteria.clone();
        criteria.extend(self.added_criteria(correction).cloned());
        Cow::Owned(criteria)
    }

    fn added_criteria<'a>(
        &'a self,
        correction: &'a [AcceptanceCriterion],
    ) -> impl Iterator<Item = &'a AcceptanceCriterion> {
        correction.iter().filter(|candidate| {
            !self.acceptance_criteria.iter().any(|original| original.id == candidate.id)
        })
    }

    fn effective_task_text(original: &str, correction: Option<&str>) -> String {
        match correction {
            None => original.to_owned(),
            Some(value) if value == original || original.is_empty() => value.to_owned(),
            Some(value) => corrected_task_text(original, value),
        }
    }

    pub fn effective_contract(
        &self,
        amendment: Option<&AttemptAmendment>,
    ) -> EffectiveTaskContract {
        EffectiveTaskContract {
            objective: Self::effective_task_text(
                &self.objective, amendment.and_then(|value| value.objective.as_deref()),
            ),
            acceptance_criteria: self.effective_criteria(amendment).into_owned(),
            stop_condition: Self::effective_task_text(
                &self.stop_condition, amendment.and_then(|value| value.stop_condition.as_deref()),
            ),
        }
    }
}

const AMENDMENT_NEEDS_SEALED_ATTEMPT: &str = "the original attempt must be sealed before amendment";
const CORRECTION_NEEDS_CHANGES_REQUESTED: &str =
    "a correction attempt requires a changes_requested review gate";

impl Assignment {
    /// The one rule for the single correction: a sealed first write attempt whose review asks for changes.
    pub(crate) fn require_correctable(&self, current: &Attempt, review: Option<GateStatus>) -> StoreResult<()> {
        if self.assignment_kind != AssignmentKind::ScopedWrite {
            return Err(StoreError::CorrectionNeedsWriteScope(self.assignment_id));
        }
        if current.ordinal != 0 {
            return Err(StoreError::AmendmentLimitReached(self.assignment_id));
        }
        if !current.state.is_terminal() {
            return Err(StoreError::InvalidAssignment(AMENDMENT_NEEDS_SEALED_ATTEMPT.into()));
        }
        if review != Some(GateStatus::ChangesRequested) {
            return Err(StoreError::InvalidAssignment(CORRECTION_NEEDS_CHANGES_REQUESTED.into()));
        }
        Ok(())
    }
}

/// What an amendment adds to the contract that the worker already holds.
#[derive(Debug, Serialize)]
pub struct ContractAdditions<'a> {
    pub reason: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_objective: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub additional_requirements: Vec<&'a AcceptanceCriterion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub additional_stop_condition: Option<&'a str>,
}

fn correction_changes_original_criterion(id: &str) -> String {
    format!("correction cannot change original criterion {id} or its evidence policy; use a new criterion id for an addition")
}

impl AttemptAmendment {
    pub(crate) fn validate(&self) -> StoreResult<()> {
        validate_nonempty("amendment reason", &self.reason)?;
        if let Some(objective) = &self.objective {
            validate_nonempty("amended objective", objective)?;
        }
        if let Some(stop_condition) = &self.stop_condition {
            validate_nonempty("amended stop condition", stop_condition)?;
        }
        if let Some(criteria) = &self.acceptance_criteria {
            if criteria.is_empty() {
                return Err(StoreError::InvalidAssignment(
                    "amended acceptance criteria cannot be empty".to_string(),
                ));
            }
            let mut ids = HashSet::new();
            for criterion in criteria {
                validate_nonempty("amended criterion id", &criterion.id)?;
                validate_nonempty("amended criterion text", &criterion.text)?;
                criterion.validate_evidence_policy()?;
                if !ids.insert(criterion.id.as_str()) {
                    return Err(StoreError::InvalidAssignment(format!(
                        "duplicate amended criterion id {}",
                        criterion.id
                    )));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn preserve_assignment_contract(&mut self, assignment: &Assignment) -> StoreResult<()> {
        self.validate()?;
        if let Some(criteria) = self.acceptance_criteria.as_ref() {
            for candidate in criteria {
                if let Some(original) = assignment.acceptance_criteria.iter()
                    .find(|original| original.id == candidate.id)
                    && original != candidate
                {
                    return Err(StoreError::InvalidAssignment(correction_changes_original_criterion(&candidate.id)));
                }
            }
            self.acceptance_criteria = Some(assignment.effective_criteria(Some(self)).into_owned());
        }
        assignment.require_admissible_contract(Some(self))
    }

    pub fn additions<'a>(&'a self, assignment: &'a Assignment) -> ContractAdditions<'a> {
        let added = |value: &'a Option<String>, original: &str| value.as_deref().filter(|value| *value != original);
        ContractAdditions {
            reason: &self.reason,
            additional_objective: added(&self.objective, &assignment.objective),
            additional_requirements: assignment
                .added_criteria(self.acceptance_criteria.as_deref().unwrap_or_default())
                .collect(),
            additional_stop_condition: added(&self.stop_condition, &assignment.stop_condition),
        }
    }
}

pub(crate) fn validate_nonempty(field: &str, value: &str) -> StoreResult<()> {
    if value.trim().is_empty() {
        return Err(StoreError::InvalidAssignment(format!(
            "{field} cannot be empty"
        )));
    }
    Ok(())
}
