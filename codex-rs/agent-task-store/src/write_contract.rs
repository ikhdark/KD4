//! Enforceable source-write contracts and bounded, content-bound source manifests.
//! Legacy prose remains readable evidence, never mutation authority.
use crate::{Assignment, AssignmentAdmissionOrigin, AttemptAmendment, CapabilityProfile,
    RepoScope, StoreError, StoreResult, WorkspaceManifestEntry};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum WriteProhibition {
    Typed(WriteProhibitionKind),
    Legacy(String),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WriteProhibitionKind {
    Paths { scopes: Vec<RepoScope> },
    Create,
    Delete,
    Move,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SourceWriteOperation { Create, Update, Delete, Move }

pub fn normalize_write_prohibitions(root: &Path, values: &[WriteProhibition])
    -> StoreResult<Vec<WriteProhibition>>
{
    values.iter().map(|value| Ok(match value {
        WriteProhibition::Typed(WriteProhibitionKind::Paths { scopes }) => {
            if scopes.is_empty() {
                return Err(StoreError::InvalidAssignment("paths prohibition requires explicit scopes".into()));
            }
            WriteProhibition::Typed(WriteProhibitionKind::Paths {
                scopes: crate::normalize_repo_scopes(root, scopes)?,
            })
        }
        other => other.clone(),
    })).collect()
}

/// Legacy and report-only contracts cannot acquire source-write authority.
pub fn require_write_contract(assignment: &Assignment, amendment: Option<&AttemptAmendment>)
    -> StoreResult<()>
{
    if !matches!(assignment.capability_profile,
        CapabilityProfile::ScopedSourceWrite | CapabilityProfile::IntegratorSourceWrite)
    {
        if !assignment.write_scope.is_empty() {
            return Err(StoreError::InvalidAssignment("read-only assignments cannot declare write scopes".into()));
        }
        return Ok(());
    }
    let invalid = |reason: &str| StoreError::InvalidAssignment(reason.into());
    if assignment.admission_origin != AssignmentAdmissionOrigin::Typed {
        return Err(invalid("writable workers require an explicit typed assignment and write_scope; create a replacement assignment"));
    }
    if assignment.write_scope.is_empty() {
        return Err(invalid("writable assignment has an empty write_scope (typed role defaults to worker); declare the intended write_scope, or select role explorer for read-only work"));
    }
    if assignment.prohibited_changes.iter().any(|value| matches!(value, WriteProhibition::Legacy(_))) {
        return Err(invalid("free-text prohibited_changes cannot authorize a writable worker; use typed operation/path prohibitions"));
    }
    let criteria = assignment.effective_criteria(amendment);
    for criterion in criteria.iter() {
        criterion.validate_evidence_binding(&assignment.required_evidence)?;
    }
    use crate::CriterionEvidenceRequirement as Kind;
    // Current native syntax proof complements owned source acquisition; it
    // cannot authorize a write on its own. Other runs remain report-only.
    let source_policy = |policy: &crate::CriterionEvidencePolicy| policy.kind == Kind::SourceInspection;
    let syntax_policy = |policy: &crate::CriterionEvidencePolicy|
        policy.kind == Kind::ValidationExecution && policy.freshness == crate::EvidenceFreshness::Current;
    if !criteria.iter().any(|criterion| criterion.evidence_policy.as_ref().is_some_and(source_policy))
        || criteria.iter().any(|criterion| criterion.evidence_policy.as_ref().is_none_or(|policy|
            !(source_policy(policy) || syntax_policy(policy) || policy.kind == Kind::ReportOnly)))
        || assignment.required_evidence.iter().any(|required| !criteria.iter().any(|criterion|
            criterion.evidence_policy.as_ref().is_some_and(|policy|
                (source_policy(policy) || syntax_policy(policy))
                    && policy.required_evidence.as_ref() == Some(required))))
    {
        return Err(invalid("writable assignments require owned source inspection; bind each required_evidence entry to source_inspection or additional current native syntax evidence. Other worker verification uses report_only"));
    }
    Ok(())
}

/// Authorize a normalized repository-relative endpoint against the actual
/// directory lookup policy. Absolute paths and traversal are never authority.
pub fn authorize_source_write(root: &Path, assignment: &Assignment, amendment: Option<&AttemptAmendment>,
    path: &str, operation: SourceWriteOperation) -> StoreResult<()>
{
    let mut authorizer = SourceWriteAuthorizer::new(root, assignment, amendment)?;
    crate::scope::require_normalized_write_path(path)?;
    if path.split('/').any(|part| part.eq_ignore_ascii_case(".git")) {
        return Err(StoreError::InvalidScope(format!("source write outside declared authority: {path}")));
    }
    let canonical = crate::scope::normalize_endpoint_path(root, path)?;
    authorizer.authorize(&canonical, operation)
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
        if !matches!(assignment.capability_profile,
            CapabilityProfile::ScopedSourceWrite | CapabilityProfile::IntegratorSourceWrite)
            || path.split('/').any(|part| part.eq_ignore_ascii_case(".git"))
            || !assignment.write_scope.iter().any(|scope| self.paths.covers(scope, path, false))
        {
            return Err(StoreError::InvalidScope(format!("source write outside declared authority: {path}")));
        }
        for prohibition in &assignment.prohibited_changes {
            let denied = match prohibition {
                WriteProhibition::Typed(WriteProhibitionKind::Paths { scopes }) =>
                    scopes.iter().any(|scope| self.paths.covers(scope, path, true)),
                WriteProhibition::Typed(WriteProhibitionKind::Create) => operation == SourceWriteOperation::Create,
                WriteProhibition::Typed(WriteProhibitionKind::Delete) => operation == SourceWriteOperation::Delete,
                WriteProhibition::Typed(WriteProhibitionKind::Move) => operation == SourceWriteOperation::Move,
                // Historical prose is evidence, not a mechanically enforced policy.
                WriteProhibition::Legacy(_) => true,
            };
            if denied {
                return Err(StoreError::InvalidScope(format!("declared prohibition rejects {operation:?}: {path}")));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SourceManifest {
    pub schema_version: u32,
    pub repository_id: String,
    pub workspace_id: String,
    pub scopes: Vec<RepoScope>,
    pub entries: Vec<WorkspaceManifestEntry>,
    pub sha256: String,
    pub captured_at: DateTime<Utc>,
}

impl SourceManifest {
    pub fn verify(&self) -> StoreResult<()> {
        let bytes = serde_json::to_vec(&(self.schema_version, &self.repository_id,
            &self.workspace_id, &self.scopes, &self.entries))?;
        if self.schema_version != 1 || hex::encode(Sha256::digest(bytes)) != self.sha256 {
            return Err(StoreError::InvalidTaskCapsule("source manifest identity mismatch".into()));
        }
        Ok(())
    }
}

/// Complete within the declared scopes or an error; never a partial manifest.
/// File count, file size, cumulative bytes and cumulative discovered nodes
/// bound both capture and memory.
pub fn capture_source_manifest(root: &Path, scopes: &[RepoScope]) -> StoreResult<SourceManifest> {
    const FILE_LIMIT: usize = 4096;
    const NODE_LIMIT: usize = 8192;
    const FILE_BYTES: u64 = 8 * 1024 * 1024;
    const TOTAL_BYTES: u64 = 64 * 1024 * 1024;
    let root = std::fs::canonicalize(root)?;
    let identity = crate::scope::repository_identity(&root)?;
    if scopes.len() > FILE_LIMIT {
        return Err(StoreError::InvalidScope("source manifest exceeds bounded file count".into()));
    }
    let scopes = crate::normalize_repo_scopes(&root, scopes)?;
    let mut pending = scopes.iter().map(|scope| (scope.path.clone(), scope.recursive, 0_usize)).collect::<Vec<_>>();
    // DFS from the shallowest roots first: if a narrower recursive scope
    // overlaps one, the wider traversal applies its depth limit before reuse.
    pending.sort_by_key(|(path, _, _)| std::cmp::Reverse(
        if path == "." { 0 } else { path.split('/').count() }
    ));
    let mut discovered = pending.len();
    let mut scanned = HashSet::new();
    let mut entries = BTreeMap::new();
    let mut total = 0_u64;
    let mut buffer = [0_u8; 65536];
    while let Some((path, recursive, depth)) = pending.pop() {
        if depth > 64 {
            return Err(StoreError::InvalidScope("source manifest exceeds the maximum depth of 64; declare narrower scopes".into()));
        }
        if pending.len() + entries.len() >= FILE_LIMIT {
            return Err(StoreError::InvalidScope("source manifest exceeds bounded file count".into()));
        }
        if path.split('/').any(|part| part.eq_ignore_ascii_case(".git")) {
            return Err(StoreError::InvalidScope("source manifest includes a repository administration directory (.git); declare scopes that exclude it".into()));
        }
        if entries.contains_key(&path) || recursive && scanned.contains(&path) { continue; }
        let target = root.join(&path);
        let metadata = match std::fs::symlink_metadata(&target) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                entries.insert(path.clone(), WorkspaceManifestEntry { path, content_hash: None, existed: false });
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if metadata.file_type().is_symlink() {
            return Err(StoreError::InvalidScope(format!("source manifests require non-symlink paths: {path}")));
        }
        if metadata.is_dir() {
            if !recursive { return Err(StoreError::InvalidScope(format!("directory source scope must be recursive: {path}"))); }
            scanned.insert(path);
            for child in std::fs::read_dir(&target)? {
                let child = child?;
                discovered += 1;
                if discovered > NODE_LIMIT {
                    return Err(StoreError::InvalidScope("source manifest exceeds cumulative traversal budget; declare narrower scopes".into()));
                }
                if child.file_type()?.is_symlink() {
                    return Err(StoreError::InvalidScope("source manifest encountered a symlink entry".into()));
                }
                let native = child.path();
                let relative = native.strip_prefix(&root)
                    .map_err(|error| StoreError::InvalidScope(error.to_string()))?;
                let child = crate::scope::native_relative_path(relative)?;
                let child = crate::normalize_repo_path(&root, &child)?;
                pending.push((child, true, depth + 1));
                if pending.len() + entries.len() >= FILE_LIMIT {
                    return Err(StoreError::InvalidScope("source manifest exceeds bounded file count".into()));
                }
            }
            continue;
        }
        let (mut file, before) = codex_file_system::open_confined_file_with_metadata(&root, &target)?;
        if !before.is_file() || before.len() > FILE_BYTES {
            return Err(StoreError::InvalidScope(format!("source manifest file unsupported or exceeds 8 MiB: {path}")));
        }
        let file_id = codex_file_system::file_identity(&file)?;
        let mut digest = Sha256::new();
        let mut count = 0_u64;
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 { break; }
            count += n as u64;
            total += n as u64;
            if count > FILE_BYTES || total > TOTAL_BYTES {
                return Err(StoreError::InvalidScope("source manifest exceeds bounded byte budget".into()));
            }
            digest.update(&buffer[..n]);
        }
        let after = file.metadata()?;
        let (named_file, named) = codex_file_system::open_confined_file_with_metadata(&root, &target)?;
        if codex_file_system::file_identity(&named_file)? != file_id
            || before.len() != count || after.len() != count || named.len() != count
            || before.modified()? != after.modified()? || named.modified()? != after.modified()?
            || crate::normalize_repo_path(&root, &path)? != path
        {
            return Err(StoreError::InvalidScope(format!("source changed during manifest capture: {path}")));
        }
        entries.insert(path.clone(), WorkspaceManifestEntry {
            path, content_hash: Some(hex::encode(digest.finalize())), existed: true,
        });
    }
    let mut manifest = SourceManifest { schema_version: 1,
        repository_id: identity.id,
        workspace_id: identity.workspace_id,
        scopes, entries: entries.into_values().collect(), sha256: String::new(), captured_at: Utc::now() };
    manifest.sha256 = hex::encode(Sha256::digest(serde_json::to_vec(&(manifest.schema_version,
        &manifest.repository_id, &manifest.workspace_id, &manifest.scopes, &manifest.entries))?));
    Ok(manifest)
}

pub fn dispatch_manifest(assignment: &Assignment, amendment: Option<&AttemptAmendment>)
    -> StoreResult<SourceManifest>
{
    let manifest = if let Some(amendment) = amendment {
        amendment.source_manifest.clone().ok_or_else(||
            StoreError::InvalidTaskCapsule("correction attempt has no host source baseline; create a replacement assignment".into()))?
    } else {
        let capsule: crate::TaskCapsuleV1 = serde_json::from_str(assignment.task_capsule.as_deref()
            .ok_or_else(|| StoreError::InvalidTaskCapsule("writable dispatch requires its immutable source capsule".into()))?)?;
        let manifest = capsule.source_manifest.ok_or_else(||
            StoreError::InvalidTaskCapsule("historical dispatch has no source manifest; create a replacement typed assignment".into()))?;
        if capsule.assignment_id != assignment.assignment_id || capsule.workspace_manifest_hash != manifest.sha256
            || capsule.source_manifest_error.is_some() {
            return Err(StoreError::InvalidTaskCapsule("dispatch capsule identity mismatch".into()));
        }
        manifest
    };
    manifest.verify()?;
    if manifest.repository_id != assignment.repository_id || manifest.workspace_id != assignment.workspace_id
        || manifest.scopes != assignment.write_scope
    {
        return Err(StoreError::InvalidTaskCapsule("dispatch source manifest is not bound to this assignment".into()));
    }
    Ok(manifest)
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
