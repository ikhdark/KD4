//! Assignment admission, immutable task capsules, and additive corrections.

use chrono::DateTime;
use chrono::Utc;
use serde::Deserialize;
use serde::Serialize;
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;

use super::Attempt;
use super::DependencyAdmission;
use super::evidence::NativeCommandResult;
use super::evidence::required_command_argv;
use crate::AssignmentId;
use crate::AttemptId;
use crate::RepoScope;
use crate::StoreError;
use crate::StoreResult;
use crate::normalize_repo_scopes;
use crate::scope::repository_identity;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AssignmentKind {
    ReadOnly,
    ScopedWrite,
    Review,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityProfile {
    ReadSearch,
    ReadSearchDiff,
    ScopedSourceWrite,
}

// Only stored assignments and immutable capsules predate operation-specific
// kinds. New drafts and AssignmentKind itself accept only current wire names.
fn deserialize_persisted_kind<'de, D>(deserializer: D) -> Result<AssignmentKind, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let name = String::deserialize(deserializer)?;
    if let Some((_, kind)) = AssignmentKind::LEGACY_ROLES.iter().find(|(old, _)| *old == name) {
        return Ok(*kind);
    }
    AssignmentKind::deserialize(serde::de::value::StringDeserializer::new(name))
}

impl AssignmentKind {
    pub(crate) const LEGACY_ROLES: &'static [(&'static str, Self)] = &[
        ("explorer", Self::ReadOnly),
        ("worker", Self::ScopedWrite),
        ("reviewer", Self::Review),
    ];

    pub fn capability_profile(self) -> CapabilityProfile {
        match self {
            Self::ReadOnly => CapabilityProfile::ReadSearch,
            Self::ScopedWrite => CapabilityProfile::ScopedSourceWrite,
            Self::Review => CapabilityProfile::ReadSearchDiff,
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

impl AcceptanceCriterion {
    fn validate_evidence_policy(&self) -> StoreResult<()> {
        let policy = &self.evidence_policy;
        if policy.kind == CriterionEvidenceRequirement::ReportOnly {
            if policy.required_evidence.is_some() {
                return Err(StoreError::InvalidAssignment(
                    "report_only cannot bind a required_evidence entry".into(),
                ));
            }
            return Ok(());
        }
        let requirement = policy
            .required_evidence
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| StoreError::InvalidAssignment(
                "evidence policies require an exact required_evidence binding".into(),
            ))?;
        match policy.kind {
            CriterionEvidenceRequirement::SourceInspection => {
                if !requirement.strip_prefix("inspect:").is_some_and(|path| {
                    !path.is_empty()
                        && path.trim() == path
                        && !path.contains(['\0', '\\', ':'])
                        && !path.starts_with(['/', '~'])
                        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
                }) {
                    return Err(StoreError::InvalidAssignment(
                        "source_inspection requires inspect:<normalized repository-relative file>".into(),
                    ));
                }
            }
            CriterionEvidenceRequirement::ValidationExecution => {
                let argv = required_command_argv(requirement)
                    .filter(|_| !requirement.starts_with("inspect:"))
                    .ok_or_else(|| StoreError::InvalidAssignment(
                        "validation_execution requires exact command argv".into(),
                    ))?;
                if policy.freshness == EvidenceFreshness::Current
                    && NativeCommandResult::closed_syntax_operands(&argv).is_none()
                {
                    return Err(StoreError::InvalidAssignment(
                        "current validation_execution requires an absolute node.exe, --check (or -c), and one literal .cjs source operand".into(),
                    ));
                }
            }
            CriterionEvidenceRequirement::ReportOnly => unreachable!(),
        }
        Ok(())
    }

    pub(crate) fn validate_evidence_binding(&self, required_evidence: &[String]) -> StoreResult<()> {
        self.validate_evidence_policy()?;
        if let Some(requirement) = &self.evidence_policy.required_evidence
            && !required_evidence.contains(requirement)
        {
            return Err(StoreError::InvalidAssignment(
                "criterion policy must bind an assignment required_evidence entry".into(),
            ));
        }
        Ok(())
    }
}


#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RelationKind {
    Review,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AssignmentRelation {
    pub kind: RelationKind,
    pub target_assignment_ids: Vec<AssignmentId>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AssignmentDraft {
    pub root_session_id: String,
    /// Advisory task intent; does not grant permissions or imply acceptance.
    #[serde(default)]
    pub independent_review: bool,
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
    pub relation: Option<AssignmentRelation>,
}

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
    pub existing_write_scope: RepoScope,
    pub requested_write_scope: RepoScope,
    pub next_action: &'static str,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskOverlapKind {
    PotentialDuplicate,
    IndependentVerification,
    RelatedWork,
    WriteScopeConflict,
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

impl AssignmentDraft {
    pub fn normalize(self, repo_root: &Path) -> StoreResult<Assignment> {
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
                "at least one acceptance criterion is required".to_string(),
            ));
        }
        let mut criterion_ids = HashSet::new();
        for criterion in &self.acceptance_criteria {
            validate_nonempty("criterion id", &criterion.id)?;
            validate_nonempty("criterion text", &criterion.text)?;
            criterion.validate_evidence_binding(&self.required_evidence)?;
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
        validate_kind_relation(
            self.assignment_kind,
            &write_scope,
            self.relation.as_ref(),
            &dependency_ids,
        )?;

        let independent_review = self.independent_review || self.assignment_kind == AssignmentKind::Review;
        if independent_review && !write_scope.is_empty() {
            return Err(StoreError::InvalidAssignment(
                "independent review requires an empty write scope".into(),
            ));
        }
        let assignment = Assignment {
            assignment_id: AssignmentId::new(),
            root_session_id: self.root_session_id,
            independent_review,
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
            relation: self.relation,
            integration_plan: IntegrationPlan::SingleWriter,
            // Set by selective admission, which is the only place overlap is computed.
            benign_read_overlap_count: 0,
            task_capsule: None,
            created_at: Utc::now(),
        };
        assignment.validate_kind_contract()?;
        crate::require_write_contract(&assignment, None)?;
        Ok(assignment)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub assignment_id: AssignmentId,
    pub root_session_id: String,
    #[serde(default, alias = "independent_verification")]
    pub independent_review: bool,
    /// Stable hash of the Git repository lineage (or canonical root outside Git). The private
    /// absolute worktree root is stored separately and never included in task-facing JSON.
    #[serde(default)]
    pub repository_id: String,
    /// Stable identity of the selected checkout.
    #[serde(default)]
    pub workspace_id: String,
    #[serde(alias = "role", deserialize_with = "deserialize_persisted_kind")]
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
    pub relation: Option<AssignmentRelation>,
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

impl Assignment {
    fn validate_kind_contract(&self) -> StoreResult<()> {
        let invalid = |detail: &str| Err(StoreError::InvalidAssignment(detail.to_string()));
        match self.assignment_kind {
            AssignmentKind::ReadOnly => {
                if self.read_scope.is_empty() {
                    return invalid("read-only assignments require a non-empty read_scope");
                }
            }
            AssignmentKind::ScopedWrite => {
                if self.write_scope.is_empty() {
                    return invalid("scoped writes require a non-empty write_scope");
                }
            }
            AssignmentKind::Review => {}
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
    #[serde(alias = "role", deserialize_with = "deserialize_persisted_kind")]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation: Option<AssignmentRelation>,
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
            Some(value) => format!(
                "{original}\n\nCorrection (additional; original requirements still apply):\n{value}"
            ),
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
                    return Err(StoreError::InvalidAssignment(format!(
                        "correction cannot change original criterion {} or its evidence policy; use a new criterion id for an addition",
                        candidate.id
                    )));
                }
            }
            self.acceptance_criteria = Some(assignment.effective_criteria(Some(self)).into_owned());
        }
        crate::require_write_contract(assignment, Some(self))?;
        for criterion in assignment.effective_criteria(Some(self)).iter() {
            criterion.validate_evidence_binding(&assignment.required_evidence)?;
        }
        Ok(())
    }

}

fn validate_nonempty(field: &str, value: &str) -> StoreResult<()> {
    if value.trim().is_empty() {
        return Err(StoreError::InvalidAssignment(format!(
            "{field} cannot be empty"
        )));
    }
    Ok(())
}

fn validate_kind_relation(
    assignment_kind: AssignmentKind,
    write_scope: &[RepoScope],
    relation: Option<&AssignmentRelation>,
    dependencies: &HashSet<AssignmentId>,
) -> StoreResult<()> {
    match assignment_kind {
        AssignmentKind::ReadOnly | AssignmentKind::ScopedWrite => {
            if relation.is_some() {
                return Err(StoreError::InvalidAssignment(
                    "only review assignments may declare a relation".to_string(),
                ));
            }
        }
        AssignmentKind::Review => {
            if !write_scope.is_empty() {
                return Err(StoreError::InvalidAssignment(
                    "review assignments require an empty write scope".to_string(),
                ));
            }
            if !relation.is_some_and(|relation| {
                relation.kind == RelationKind::Review
                    && relation.target_assignment_ids.len() == 1
                    && dependencies.contains(&relation.target_assignment_ids[0])
            }) {
                return Err(StoreError::InvalidAssignment(
                    "review requires exactly one review target that is also a dependency".to_string(),
                ));
            }
        }
    }
    Ok(())
}
