//! Assignment admission, immutable task capsules, and additive corrections.

mod admission_overlap;

use chrono::DateTime;
use chrono::Utc;
use codex_protocol::validation::NativeValidation;
use serde::Deserialize;
use serde::Serialize;
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;

use super::evidence::is_inspection_requirement;
use super::evidence::required_command_argv;
use crate::AssignmentId;
use crate::AttemptId;
use crate::RepoScope;
use crate::StoreError;
use crate::StoreResult;
use crate::normalize_repo_scopes;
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
#[serde(deny_unknown_fields)]
pub struct AcceptanceCriterion {
    pub id: String,
    pub text: String,
    pub evidence_policy: CriterionEvidencePolicy,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CriterionEvidenceRequirement {
    ReportOnly,
    SourceInspection,
    ValidationExecution,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceFreshness {
    Historical,
    #[default]
    Current,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CriterionEvidencePolicy {
    pub kind: CriterionEvidenceRequirement,
    /// Exact immutable assignment requirement, not an agent-authored coverage label.
    #[serde(default)]
    pub required_evidence: Option<String>,
    #[serde(default)]
    pub freshness: EvidenceFreshness,
}

const REPORT_ONLY_BINDS_NOTHING: &str = "report_only cannot bind a required_evidence entry";
const EVIDENCE_POLICY_NEEDS_BINDING: &str = "evidence policies require an exact required_evidence binding";
const SOURCE_INSPECTION_REQUIREMENT_FORM: &str =
    "source_inspection requires inspect:<normalized repository-relative file>";
const VALIDATION_EXECUTION_NEEDS_ARGV: &str = "validation_execution requires exact command argv";
const CRITERION_POLICY_NEEDS_ASSIGNMENT_ENTRY: &str =
    "criterion policy must bind an assignment required_evidence entry";

impl AcceptanceCriterion {
    fn validate_evidence_policy(&self) -> StoreResult<()> {
        let policy = &self.evidence_policy;
        let requirement = || {
            policy.required_evidence.as_deref()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| StoreError::InvalidAssignment(
                    EVIDENCE_POLICY_NEEDS_BINDING.into(),
                ))
        };
        match policy.kind {
            CriterionEvidenceRequirement::ReportOnly => {
                if policy.required_evidence.is_some() {
                    return Err(StoreError::InvalidAssignment(
                        REPORT_ONLY_BINDS_NOTHING.into(),
                    ));
                }
            }
            CriterionEvidenceRequirement::SourceInspection => {
                if !is_inspection_requirement(requirement()?) {
                    return Err(StoreError::InvalidAssignment(
                        SOURCE_INSPECTION_REQUIREMENT_FORM.into(),
                    ));
                }
            }
            CriterionEvidenceRequirement::ValidationExecution => {
                let requirement = requirement()?;
                let argv = required_command_argv(requirement)
                    .filter(|_| !requirement.starts_with(super::evidence::INSPECTION_PREFIX))
                    .ok_or_else(|| StoreError::InvalidAssignment(
                        VALIDATION_EXECUTION_NEEDS_ARGV.into(),
                    ))?;
                if policy.freshness != EvidenceFreshness::Current
                    || !requirement.starts_with('[')
                    || NativeValidation::parse(&argv).is_none()
                {
                    return Err(StoreError::InvalidAssignment(
                        codex_protocol::validation::NATIVE_VALIDATION_HELP.into(),
                    ));
                }
            }
        }
        Ok(())
    }

    // Called after the evidence shape and exact assignment binding were validated.
    fn require_fresh_evidence(&self) -> StoreResult<()> {
        let policy = &self.evidence_policy;
        if policy.kind == CriterionEvidenceRequirement::ValidationExecution
            && let Some(argv) = policy.required_evidence.as_deref().and_then(required_command_argv)
            && let Some(command) = NativeValidation::parse(&argv)
        {
            command.require_fresh_evidence().map_err(|reason| StoreError::InvalidAssignment(reason.into()))?;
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
pub fn required_evidence_of(criteria: &[AcceptanceCriterion]) -> Vec<String> {
    let mut seen = HashSet::new();
    criteria.iter()
        .filter_map(|criterion| criterion.evidence_policy.required_evidence.as_deref())
        .filter(|required| seen.insert(*required))
        .map(str::to_owned)
        .collect()
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AssignmentDraft {
    pub root_session_id: String,
    pub assignment_kind: AssignmentKind,
    pub capability_profile: CapabilityProfile,
    pub objective: String,
    pub acceptance_criteria: Vec<AcceptanceCriterion>,
    #[serde(default)]
    pub read_scope: Vec<RepoScope>,
    #[serde(default)]
    pub write_scope: Vec<RepoScope>,
    pub stop_condition: String,
    #[serde(default)]
    pub dependencies: Vec<AssignmentId>,
    #[serde(default)]
    pub risk_hints: Vec<String>,
    #[serde(default)]
    pub required_evidence: Vec<String>,
    #[serde(default)]
    pub prohibited_changes: Vec<crate::WriteProhibition>,
    #[serde(default)]
    pub contract_claims: Vec<String>,
}

// Admission counts acquisitions, not criterion IDs or argv spellings.
#[derive(Eq, Hash, PartialEq)]
enum EvidenceTarget<'a> {
    Inspection(&'a str),
    Execution(Vec<String>),
}

impl<'a> EvidenceTarget<'a> {
    fn parse(required: &'a str) -> Option<Self> {
        if required.starts_with(super::evidence::INSPECTION_PREFIX) {
            Some(Self::Inspection(required))
        } else {
            required_command_argv(required).map(Self::Execution)
        }
    }
}

impl CriterionEvidencePolicy {
    /// Match recorded observations, never relax the exact contract binding.
    pub fn matches_summary(&self, summary: &str) -> bool {
        self.required_evidence.as_deref().is_some_and(|required| {
            required == summary || (self.kind == CriterionEvidenceRequirement::ValidationExecution
                && EvidenceTarget::parse(required).is_some_and(|target| {
                    EvidenceTarget::parse(summary).as_ref() == Some(&target)
                }))
        })
    }
}

const ACCEPTANCE_CRITERION_REQUIRED: &str = "at least one acceptance criterion is required";

impl AssignmentDraft {
    pub fn normalize(mut self, repo_root: &Path) -> StoreResult<Assignment> {
        validate_nonempty("root_session_id", &self.root_session_id)?;
        validate_nonempty("objective", &self.objective)?;
        validate_nonempty("stop_condition", &self.stop_condition)?;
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
        let mut contract_claims = HashSet::new();
        for contract in &self.contract_claims {
            validate_nonempty("contract claim", contract)?;
            if !contract_claims.insert(contract.as_str()) {
                return Err(StoreError::InvalidAssignment(format!(
                    "duplicate contract claim {contract}"
                )));
            }
        }

        let read_scope = normalize_repo_scopes(repo_root, &self.read_scope)?;
        let write_scope = normalize_repo_scopes(repo_root, &self.write_scope)?;
        // Bind only an unambiguous file. An explicit policy still goes through
        // normal admission, including rejection of malformed evidence.
        if self.assignment_kind == AssignmentKind::ScopedWrite
            && !self.acceptance_criteria.iter().any(|criterion| {
                criterion.evidence_policy.kind == CriterionEvidenceRequirement::SourceInspection
            })
            && let [file] = write_scope.as_slice()
            && !file.recursive
        {
            const INSPECT_CURRENT: &str = "Inspect the full current file after editing:";
            let mut id = String::from("inspect");
            let mut suffix = 0;
            while criterion_ids.contains(id.as_str()) {
                suffix += 1;
                id = format!("inspect-{suffix}");
            }
            let requirement = format!("{}{}", super::evidence::INSPECTION_PREFIX, file.path);
            if !self.required_evidence.contains(&requirement) {
                self.required_evidence.push(requirement.clone());
            }
            self.acceptance_criteria.push(AcceptanceCriterion {
                id,
                text: format!("{INSPECT_CURRENT} {}", file.path),
                evidence_policy: CriterionEvidencePolicy {
                    kind: CriterionEvidenceRequirement::SourceInspection,
                    freshness: EvidenceFreshness::Current,
                    required_evidence: Some(requirement),
                },
            });
        }
        let assignment = Assignment {
            assignment_id: AssignmentId::new(),
            root_session_id: self.root_session_id,
            repository_id: repository_identity(repo_root)?.id,
            assignment_kind: self.assignment_kind,
            capability_profile: self.capability_profile,
            objective: self.objective,
            acceptance_criteria: self.acceptance_criteria,
            read_scope,
            write_scope,
            stop_condition: self.stop_condition,
            dependencies: self.dependencies,
            risk_hints: self.risk_hints,
            required_evidence: self.required_evidence,
            prohibited_changes: crate::normalize_write_prohibitions(repo_root, &self.prohibited_changes)?,
            contract_claims: self.contract_claims,
            workspace_id: String::new(),
            start_epoch: 0,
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
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub assignment_id: AssignmentId,
    pub root_session_id: String,
    /// Stable hash of the Git repository lineage (or canonical root outside Git). The private
    /// absolute worktree root is stored separately and never included in task-facing JSON.
    #[serde(default)]
    pub repository_id: String,
    /// Stable identity of the selected checkout.
    #[serde(default)]
    pub workspace_id: String,
    pub assignment_kind: AssignmentKind,
    pub capability_profile: CapabilityProfile,
    pub objective: String,
    pub acceptance_criteria: Vec<AcceptanceCriterion>,
    pub read_scope: Vec<RepoScope>,
    pub write_scope: Vec<RepoScope>,
    pub stop_condition: String,
    pub dependencies: Vec<AssignmentId>,
    pub risk_hints: Vec<String>,
    pub required_evidence: Vec<String>,
    pub prohibited_changes: Vec<crate::WriteProhibition>,
    #[serde(default)]
    pub contract_claims: Vec<String>,
    #[serde(default)]
    pub start_epoch: u64,
    /// Durable integration ownership selected by admission and enforced by the spawn bootstrap.
    #[serde(default)]
    pub integration_plan: IntegrationPlan,
    /// Count of concurrently active assignments whose read scope overlapped this one at
    /// admission. Benign for correctness, but it is the direct signal of duplicated
    /// repository discovery across agents, so it is retained for terminal usage metrics.
    #[serde(default)]
    pub benign_read_overlap_count: u32,
    /// Immutable canonical `TaskCapsuleV1` JSON attached before the child is launched.
    #[serde(default)]
    pub task_capsule: Option<String>,
    pub created_at: DateTime<Utc>,
}

const READ_ONLY_NEEDS_READ_SCOPE: &str = "read-only assignments require a non-empty read_scope";
const SCOPED_WRITE_NEEDS_WRITE_SCOPE: &str = "scoped writes require a non-empty write_scope";

fn required_evidence_unbound(missing: impl std::fmt::Debug) -> String {
    format!("required_evidence entry {missing:?} must bind an exact native criterion")
}

fn contract_needs_too_many_acquisitions(needed: usize) -> String {
    format!("contract needs {needed} distinct native acquisitions; at most {} calls fit in an attempt", crate::MAX_VALIDATION_CALLS_PER_TASK)
}

impl Assignment {
    pub(crate) fn require_evidence_bindings(&self, criteria: &[AcceptanceCriterion]) -> StoreResult<()> {
        let mut bound = HashSet::new();
        for criterion in criteria {
            criterion.validate_evidence_binding(&self.required_evidence)?;
            if let Some(required) = criterion.evidence_policy.required_evidence.as_deref() {
                bound.insert(required);
            }
        }
        if let Some(missing) = self.required_evidence.iter().find(|item| !bound.contains(item.as_str())) {
            return Err(StoreError::InvalidAssignment(required_evidence_unbound(missing)));
        }
        Ok(())
    }

    // Only new drafts and corrections are admitted here. Do not reinterpret
    // stored read-only contracts or prevent a historical attempt from sealing.
    fn require_admissible_contract(&self, amendment: Option<&AttemptAmendment>) -> StoreResult<()> {
        crate::require_write_contract(self, amendment)?;
        let criteria = self.effective_criteria(amendment);
        if self.capability_profile != CapabilityProfile::ScopedSourceWrite {
            self.require_evidence_bindings(&criteria)?;
        }
        for criterion in criteria.iter().filter(|criterion| {
            amendment.is_none() || !self.acceptance_criteria.contains(criterion)
        }) {
            criterion.require_fresh_evidence()?;
        }
        // Every effective criterion is bound to the immutable requirements.
        let targets = self.required_evidence.iter()
            .filter_map(|item| EvidenceTarget::parse(item)).collect::<HashSet<_>>();
        if targets.len() > crate::MAX_VALIDATION_CALLS_PER_TASK {
            return Err(StoreError::InvalidAssignment(contract_needs_too_many_acquisitions(targets.len())));
        }
        Ok(())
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

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RelevantHandle {
    File { path: String },
    Symbol { path: String, symbol: String },
}

impl RelevantHandle {
    pub fn path(&self) -> &str {
        match self {
            Self::File { path } | Self::Symbol { path, .. } => path,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaskCapsuleHandle {
    File {
        path: String,
        existed: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        content_hash: Option<String>,
    },
    Symbol {
        path: String,
        symbol: String,
        existed: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        content_hash: Option<String>,
    },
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub risk_hints: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contract_claims: Vec<String>,
    #[serde(default)]
    pub integration_plan: IntegrationPlan,
    pub relevant_handles: Vec<TaskCapsuleHandle>,
    pub workspace_epoch: u64,
    pub workspace_manifest_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_manifest: Option<crate::SourceManifest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_manifest_error: Option<String>,
    pub prohibited_changes: Vec<crate::WriteProhibition>,
    pub required_evidence: Vec<String>,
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
        criteria.extend(correction.iter().filter(|candidate| {
            !self.acceptance_criteria.iter().any(|original| original.id == candidate.id)
        }).cloned());
        Cow::Owned(criteria)
    }

    fn effective_task_text(original: &str, correction: Option<&str>) -> String {
        match correction {
            None => original.to_owned(),
            Some(value) if value == original => original.to_owned(),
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

}

pub(crate) fn validate_nonempty(field: &str, value: &str) -> StoreResult<()> {
    if value.trim().is_empty() {
        return Err(StoreError::InvalidAssignment(format!(
            "{field} cannot be empty"
        )));
    }
    Ok(())
}
