//! Enforceable source-write contracts and bounded, content-bound source manifests.
mod source_manifest;

use crate::{Assignment, AttemptAmendment, CapabilityProfile,
    RepoScope, StoreError, StoreResult};
use serde::{Deserialize, Serialize};
use std::path::Path;
pub use source_manifest::SourceManifest;
pub use source_manifest::capture_source_manifest;
pub use source_manifest::dispatch_manifest;
pub(crate) use source_manifest::capture_assignment_write_manifest;
pub(crate) use source_manifest::intent_manifest;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WriteProhibition {
    Paths { scopes: Vec<RepoScope> },
    Create,
    Delete,
    Move,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceWriteOperation { Create, Update, Delete, Move }

const PATHS_PROHIBITION_NEEDS_SCOPES: &str = "paths prohibition requires explicit scopes";

pub fn normalize_write_prohibitions(root: &Path, values: &[WriteProhibition])
    -> StoreResult<Vec<WriteProhibition>>
{
    values.iter().map(|value| Ok(match value {
        WriteProhibition::Paths { scopes } => {
            if scopes.is_empty() {
                return Err(StoreError::InvalidAssignment(PATHS_PROHIBITION_NEEDS_SCOPES.into()));
            }
            WriteProhibition::Paths {
                scopes: crate::normalize_repo_scopes(root, scopes)?,
            }
        }
        other => other.clone(),
    })).collect()
}

const READ_ONLY_DECLARES_NO_WRITE_SCOPE: &str = "read-only assignments cannot declare write scopes";
const WRITABLE_NEEDS_WRITE_SCOPE: &str =
    "writable assignments require a non-empty write_scope; omit writes for read-only work";
const WRITABLE_NEEDS_SOURCE_INSPECTION: &str = concat!(
    "Writable assignments require at least one acceptance_criteria entry with evidence_policy.kind=source_inspection ",
    "and evidence_policy.required_evidence=inspect:<normalized repository-relative file>. ",
    "Use source_inspection for new required_evidence entries; for other worker verification use evidence_policy.kind=report_only without required_evidence. ",
    "Existing current native check bindings can be retained unchanged.",
);

/// Source-write authority requires explicit scopes and an owned evidence contract.
pub fn require_write_contract(assignment: &Assignment, amendment: Option<&AttemptAmendment>)
    -> StoreResult<()>
{
    if assignment.capability_profile != CapabilityProfile::ScopedSourceWrite {
        if !assignment.write_scope.is_empty() {
            return Err(StoreError::InvalidAssignment(READ_ONLY_DECLARES_NO_WRITE_SCOPE.into()));
        }
        return Ok(());
    }
    let invalid = |reason: &str| StoreError::InvalidAssignment(reason.into());
    if assignment.write_scope.is_empty() {
        return Err(invalid(WRITABLE_NEEDS_WRITE_SCOPE));
    }
    let criteria = assignment.effective_criteria(amendment);
    assignment.require_evidence_bindings(&criteria)?;
    use crate::CriterionEvidenceRequirement as Kind;
    // Retained native check evidence can complement owned source acquisition,
    // but cannot authorize a write on its own.
    let source_policy = |policy: &crate::CriterionEvidencePolicy| policy.kind == Kind::SourceInspection;
    let syntax_policy = |policy: &crate::CriterionEvidencePolicy|
        policy.kind == Kind::ValidationExecution && policy.freshness == crate::EvidenceFreshness::Current;
    if !criteria.iter().any(|criterion| source_policy(&criterion.evidence_policy))
        || criteria.iter().any(|criterion| {
            let policy = &criterion.evidence_policy;
            !(source_policy(policy) || syntax_policy(policy) || policy.kind == Kind::ReportOnly)
        })
    {
        return Err(invalid(WRITABLE_NEEDS_SOURCE_INSPECTION));
    }
    Ok(())
}

fn contains_git_directory(path: &str) -> bool {
    path.split('/').any(|part| part.eq_ignore_ascii_case(".git"))
}

fn outside_write_authority(path: &str) -> StoreError {
    StoreError::InvalidScope(format!("source write outside declared authority: {path}"))
}

/// Authorize a normalized repository-relative endpoint against the actual
/// directory lookup policy. Absolute paths and traversal are never authority.
pub fn authorize_source_write(root: &Path, assignment: &Assignment, amendment: Option<&AttemptAmendment>,
    path: &str, operation: SourceWriteOperation) -> StoreResult<()>
{
    let mut authorizer = SourceWriteAuthorizer::new(root, assignment, amendment)?;
    crate::scope::require_normalized_write_path(path)?;
    if contains_git_directory(path) {
        return Err(outside_write_authority(path));
    }
    let canonical = crate::scope::normalize_endpoint_path(root, path)?;
    // A newly resolved alias is not the endpoint supplied by the verified
    // patch. Never transfer authority to the new path and then write the old one.
    if canonical != path {
        return Err(StoreError::InvalidScope(format!("source endpoint changed: {path}")));
    }
    authorizer.authorize(path, operation)
}

/// A validated contract can authorize multiple manifest operations without
/// reparsing its evidence policy for each path.
pub(crate) struct SourceWriteAuthorizer<'a> {
    assignment: &'a Assignment,
    paths: crate::scope::CaseObserver,
}

impl<'a> SourceWriteAuthorizer<'a> {
    pub(crate) fn new(root: &Path, assignment: &'a Assignment, amendment: Option<&AttemptAmendment>)
        -> StoreResult<Self>
    {
        require_write_contract(assignment, amendment)?;
        Ok(Self {
            assignment,
            paths: crate::scope::CaseObserver::new(root)?,
        })
    }

    pub(crate) fn authorize(&mut self, path: &str, operation: SourceWriteOperation) -> StoreResult<()> {
        crate::scope::require_normalized_write_path(path)?;
        let assignment = self.assignment;
        if assignment.capability_profile != CapabilityProfile::ScopedSourceWrite
            || contains_git_directory(path)
            || !assignment.write_scope.iter().any(|scope| self.paths.covers(scope, path, false))
        {
            return Err(outside_write_authority(path));
        }
        for prohibition in &assignment.prohibited_changes {
            let denied = match prohibition {
                WriteProhibition::Paths { scopes } =>
                    scopes.iter().any(|scope| self.paths.covers(scope, path, true)),
                WriteProhibition::Create => operation == SourceWriteOperation::Create,
                WriteProhibition::Delete => operation == SourceWriteOperation::Delete,
                WriteProhibition::Move => operation == SourceWriteOperation::Move,
            };
            if denied {
                return Err(StoreError::InvalidScope(format!("declared prohibition rejects {operation:?}: {path}")));
            }
        }
        Ok(())
    }
}

/// Canonicalize absolute patch endpoints, including absent files, without lexical
/// prefix guesses or treating a URI's display spelling as a repository path.
pub fn normalize_absolute_source_path(root: &Path, path: &Path) -> StoreResult<String> {
    if !path.is_absolute() {
        return Err(StoreError::InvalidScope("patch endpoint must be absolute".into()));
    }
    let root = std::fs::canonicalize(root)?;
    let mut ancestor = path;
    let mut suffix = Vec::new();
    while !ancestor.try_exists()? {
        suffix.push(ancestor.file_name().ok_or_else(||
            StoreError::InvalidScope("patch endpoint has no existing ancestor".into()))?.to_os_string());
        ancestor = ancestor.parent().ok_or_else(|| StoreError::InvalidScope("missing endpoint parent".into()))?;
    }
    let mut canonical = std::fs::canonicalize(ancestor)?;
    for component in suffix.into_iter().rev() { canonical.push(component); }
    let relative = canonical.strip_prefix(&root)
        .map_err(|_| StoreError::InvalidScope("patch endpoint is outside its assigned repository".into()))?;
    // An endpoint whose existing ancestor cannot be resolved (a dangling link, an
    // unreadable directory) is an I/O failure here, not a scope outcome.
    let relative = crate::scope::native_relative_path(relative)?;
    if relative == "." {
        return Err(StoreError::InvalidScope("patch endpoint must name a path below its repository root".into()));
    }
    crate::scope::normalize_endpoint_path(&root, &relative)
}
