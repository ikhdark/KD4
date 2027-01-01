//! Enforceable source-write contracts and bounded, content-bound source manifests.
mod source_manifest;

use crate::{Assignment, AttemptAmendment, CapabilityProfile,
    DeclaredScope, RepoScope, StoreError, StoreResult};
use serde::{Deserialize, Serialize};
use std::path::Path;
pub use source_manifest::SourceManifest;
pub use source_manifest::Unhashed;
pub use source_manifest::capture_source_manifest;
pub use source_manifest::dispatch_manifest;
pub(crate) use source_manifest::capture_assignment_write_manifest;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WriteProhibition<Scope = RepoScope> {
    Paths { scopes: Vec<Scope> },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceWriteOperation { Create, Update, Delete }

const PATHS_PROHIBITION_NEEDS_SCOPES: &str = "paths prohibition requires explicit scopes";

pub(crate) fn normalize_write_prohibitions(root: &Path, values: &[WriteProhibition<DeclaredScope>])
    -> StoreResult<Vec<WriteProhibition>>
{
    values.iter().map(|WriteProhibition::Paths { scopes }| {
        if scopes.is_empty() {
            return Err(StoreError::InvalidAssignment(PATHS_PROHIBITION_NEEDS_SCOPES.into()));
        }
        Ok(WriteProhibition::Paths { scopes: crate::scope::normalize_declared_scopes(root, scopes)? })
    }).collect()
}

const READ_ONLY_DECLARES_NO_WRITE_SCOPE: &str = "read-only assignments cannot declare write scopes";
const WRITABLE_NEEDS_WRITE_SCOPE: &str =
    "writable assignments require a non-empty write_scope; omit writes for read-only work";

fn folder_without_content(path: &str) -> String {
    format!("write_scope {path} is a folder, and recursive:false leaves out everything in it. Omit recursive to include it, or name the files")
}

/// A folder without its content would admit a worker that cannot write anything.
pub(crate) fn normalize_write_scope(root: &Path, scopes: &[DeclaredScope]) -> StoreResult<Vec<RepoScope>> {
    let scopes = crate::scope::normalize_declared_scopes(root, scopes)?;
    match scopes.iter().find(|scope| !scope.recursive && root.join(&scope.path).is_dir()) {
        Some(scope) => Err(StoreError::InvalidScope(folder_without_content(&scope.path))),
        None => Ok(scopes),
    }
}

/// Source-write authority requires explicit scopes. The host hashes every file in them at
/// dispatch and at handoff, so a criterion binds native evidence only where root asks for it.
pub fn require_write_contract(assignment: &Assignment, amendment: Option<&AttemptAmendment>)
    -> StoreResult<()>
{
    if assignment.capability_profile != CapabilityProfile::ScopedSourceWrite {
        if !assignment.write_scope.is_empty() {
            return Err(StoreError::InvalidAssignment(READ_ONLY_DECLARES_NO_WRITE_SCOPE.into()));
        }
        return Ok(());
    }
    if assignment.write_scope.is_empty() {
        return Err(StoreError::InvalidAssignment(WRITABLE_NEEDS_WRITE_SCOPE.into()));
    }
    assignment.require_evidence_bindings(&assignment.effective_criteria(amendment))
}

fn contains_git_directory(path: &str) -> bool {
    path.split('/').any(|part| part.eq_ignore_ascii_case(".git"))
}

fn outside_write_authority(path: &str) -> StoreError {
    StoreError::InvalidScope(format!("source write outside declared authority: {path}"))
}

/// The worker's own scratch folder needs no scope, so the refusal names the path that would pass.
fn outside_own_scratch(assignment: &Assignment, path: &str, below: &str) -> StoreError {
    let own = crate::scope::worker_scratch(assignment.assignment_id);
    StoreError::InvalidScope(format!("{path} is outside this assignment's scratch folder. Use {own}/{below}"))
}

/// Authorize a normalized repository-relative endpoint against the actual
/// directory lookup policy. Absolute paths and traversal are never authority.
pub fn authorize_source_write(root: &Path, assignment: &Assignment, amendment: Option<&AttemptAmendment>,
    path: &str) -> StoreResult<()>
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
    authorizer.authorize(path)
}

/// A validated contract can authorize many paths without reparsing its
/// evidence policy for each one.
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

    pub(crate) fn authorize(&mut self, path: &str) -> StoreResult<()> {
        crate::scope::require_normalized_write_path(path)?;
        let assignment = self.assignment;
        if assignment.capability_profile != CapabilityProfile::ScopedSourceWrite
            || contains_git_directory(path)
            || !(crate::scope::is_worker_scratch(assignment, path)
                || assignment.write_scope.iter().any(|scope| {
                    crate::scope::is_scratch(&scope.path) == crate::scope::is_scratch(path)
                        && self.paths.covers(scope, path, false)
                }))
        {
            return Err(match crate::scope::below_scratch(path) {
                Some(below) => outside_own_scratch(assignment, path, below),
                None => outside_write_authority(path),
            });
        }
        let prohibited = assignment.prohibited_changes.iter()
            .flat_map(|WriteProhibition::Paths { scopes }| scopes)
            .any(|scope| self.paths.covers(scope, path, true));
        if prohibited {
            return Err(StoreError::InvalidScope(format!("prohibited_changes excludes this path: {path}")));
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
