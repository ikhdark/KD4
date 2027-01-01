//! Repository-relative paths: RepoScope, normalization, confinement.

mod case_semantics;
mod repository_identity;

use serde::Deserialize;
use serde::Serialize;
use std::collections::HashSet;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::path::Prefix;

use crate::StoreError;
use crate::StoreResult;
pub use case_semantics::repo_path_identity_keys;
pub use repository_identity::repository_lineage_id;
pub use repository_identity::repository_workspace_id;
pub(crate) use case_semantics::CandidateScopeCase;
pub(crate) use case_semantics::CaseObserver;
pub(crate) use case_semantics::ScopeCaseSemantics;
pub(crate) use case_semantics::ownership_path_identity_keys;
pub(crate) use case_semantics::scopes_overlap_observed;
pub(crate) use repository_identity::RepositoryIdentity;
pub(crate) use repository_identity::repository_identity;

pub(crate) async fn normalize_repo_path_async(repo_root: &Path, path: &str) -> StoreResult<String> {
    let repo_root = repo_root.to_path_buf();
    let path = path.to_string();
    tokio::task::spawn_blocking(move || normalize_repo_path(&repo_root, &path))
        .await
        .map_err(|error| {
            StoreError::CorruptData(format!("path normalization task failed: {error}"))
        })?
}

/// An enclosing source scope stops at scratch. Explicit scopes inside it are
/// ordinary deliverables; only the assignment's own workspace is implicit.
const DISPOSABLE_FOLDER: &str = ".local/scratch";

pub fn worker_scratch(id: crate::AssignmentId) -> String {
    format!("{DISPOSABLE_FOLDER}/{id}")
}

pub(crate) fn is_worker_scratch(assignment: &crate::Assignment, path: &str) -> bool {
    is_descendant(&worker_scratch(assignment.assignment_id), path)
        && !assignment.write_scope.iter().any(|scope| is_scratch(&scope.path) && scope.covers_path(path))
}

pub(crate) fn is_scratch(path: &str) -> bool {
    let (path, folder) = (format!("/{}/", path.to_ascii_lowercase()), format!("/{DISPOSABLE_FOLDER}/"));
    path.contains(&folder)
}

/// What a path of the repository's own scratch folder names in it, without the folder of an assignment.
pub(crate) fn below_scratch(path: &str) -> Option<&str> {
    let folder = path.get(..DISPOSABLE_FOLDER.len())?;
    let below = path[folder.len()..].strip_prefix('/')?;
    if !folder.eq_ignore_ascii_case(DISPOSABLE_FOLDER) {
        return None;
    }
    let assigned = below.split_once('/').filter(|(first, _)| first.parse::<crate::AssignmentId>().is_ok());
    Some(assigned.map_or(below, |(_, rest)| rest))
}

/// A scope as the author of an assignment writes it.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclaredScope {
    path: String,
    recursive: Option<bool>,
}

impl From<RepoScope> for DeclaredScope {
    /// An admitted scope, for another assignment in the same repository.
    fn from(scope: RepoScope) -> Self {
        Self { path: scope.path, recursive: Some(scope.recursive) }
    }
}

impl DeclaredScope {
    /// Only an existing file is known to have nothing below it. A folder, or a path that the
    /// worker is still to create, includes what lies below unless the author says otherwise.
    fn resolve(&self, repo_root: &Path) -> RepoScope {
        RepoScope {
            path: self.path.clone(),
            recursive: self.recursive.unwrap_or_else(|| !repo_root.join(&self.path).is_file()),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RepoScope {
    pub path: String,
    pub recursive: bool,
}

impl RepoScope {
    pub fn covers_path(&self, path: &str) -> bool {
        paths_equal(&self.path, path) || self.recursive && is_descendant(&self.path, path)
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        paths_equal(&self.path, &other.path)
            || self.recursive && is_descendant(&self.path, &other.path)
            || other.recursive && is_descendant(&other.path, &self.path)
    }
}

pub(crate) fn normalize_declared_scopes(repo_root: &Path, scopes: &[DeclaredScope]) -> StoreResult<Vec<RepoScope>> {
    let resolved = scopes.iter().map(|scope| scope.resolve(repo_root)).collect::<Vec<_>>();
    normalize_repo_scopes(repo_root, &resolved)
}

pub fn normalize_repo_scopes(
    repo_root: &Path,
    scopes: &[RepoScope],
) -> StoreResult<Vec<RepoScope>> {
    let canonical_root = std::fs::canonicalize(repo_root)?;
    let mut normalized = Vec::with_capacity(scopes.len());

    for scope in scopes {
        let path = normalize_under_canonical_root(&canonical_root, &scope.path)?;
        normalized.push(RepoScope {
            path,
            recursive: scope.recursive,
        });
    }
    let paths = normalized
        .iter()
        .map(|scope| scope.path.clone())
        .collect::<Vec<_>>();
    let mut seen = HashSet::with_capacity(paths.len());
    for (scope, key) in normalized
        .iter()
        .zip(repo_path_identity_keys(&canonical_root, &paths)?)
    {
        if !seen.insert(key) {
            return Err(StoreError::InvalidScope(format!(
                "duplicate scope path {}",
                scope.path
            )));
        }
    }

    Ok(normalized)
}

pub fn normalize_repo_path(repo_root: &Path, path: &str) -> StoreResult<String> {
    let canonical_root = std::fs::canonicalize(repo_root)?;
    normalize_under_canonical_root(&canonical_root, path)
}

/// Keep a capture anchored to its original root. Resolve the target afresh
/// on every call, including the final check after reading a file.
pub(crate) fn normalize_under_canonical_root(canonical_root: &Path, path: &str) -> StoreResult<String> {
    let normalized = normalize_declared_path(canonical_root, path)?;
    canonical_relative_identity(canonical_root, &normalized)
}

/// `normalize_repo_path` for a patch endpoint. A filesystem failure while resolving
/// an existing ancestor stays an I/O error, so the caller can tell an endpoint it
/// could not resolve from one the assignment does not own.
pub(crate) fn normalize_endpoint_path(repo_root: &Path, path: &str) -> StoreResult<String> {
    let canonical_root = std::fs::canonicalize(repo_root)?;
    let normalized = normalize_lexically(path)?;
    resolve_relative_identity(&canonical_root, &normalized, |message, error| {
        StoreError::Io(std::io::Error::new(error.kind(), message))
    })
}

pub(crate) fn require_normalized_write_path(path: &str) -> StoreResult<()> {
    if path.contains(['\\', ':', '\0']) || normalize_lexically(path)? != path {
        return Err(StoreError::InvalidScope(format!(
            "source write requires a normalized repository-relative path: {path}"
        )));
    }
    Ok(())
}

/// A declared path may be absolute when it lies inside the repository, and may contain
/// "." components: both name exactly one repository path. Traversal and any path outside
/// the repository stay refusals. Patch endpoints do not come through here.
fn normalize_declared_path(canonical_root: &Path, path: &str) -> StoreResult<String> {
    let declared = Path::new(path);
    if path.trim().is_empty() {
        return normalize_lexically(path);
    }
    let inside = if declared.is_absolute() {
        strip_repository_root(canonical_root, declared).ok_or_else(|| {
            StoreError::InvalidScope(format!("absolute scope path is outside the repository: {path}"))
        })?
    } else {
        declared.to_path_buf()
    };
    let named = inside.components()
        .filter(|component| *component != Component::CurDir)
        .collect::<PathBuf>();
    if named.as_os_str().is_empty() {
        return Ok(".".to_string());
    }
    let named = named.to_str().ok_or_else(|| {
        StoreError::InvalidScope(format!("scope path is not valid Unicode: {path}"))
    })?;
    normalize_lexically(named)
}

/// Compares the root without regard to case, as callers spell drive letters and folders
/// differently. A spelling that differs must still resolve to the same directory, because
/// a Windows folder can be case-sensitive.
fn strip_repository_root(canonical_root: &Path, path: &Path) -> Option<PathBuf> {
    let mut rest = path.components();
    let mut spelled = PathBuf::new();
    let mut exact = true;
    for expected in canonical_root.components() {
        let actual = rest.next()?;
        let same = match (expected, actual) {
            (Component::Prefix(expected), Component::Prefix(actual)) => {
                volume(expected.kind())? == volume(actual.kind())?
            }
            (Component::RootDir, Component::RootDir) => true,
            (Component::Normal(expected), Component::Normal(actual)) => {
                exact &= expected == actual;
                expected == actual
                    || expected.to_str()?.to_lowercase() == actual.to_str()?.to_lowercase()
            }
            _ => false,
        };
        if !same {
            return None;
        }
        spelled.push(actual);
    }
    (exact || std::fs::canonicalize(&spelled).is_ok_and(|resolved| resolved == canonical_root))
        .then(|| rest.as_path().to_path_buf())
}

/// The volume of a path prefix, the same for its ordinary and its verbatim spelling.
fn volume(prefix: Prefix<'_>) -> Option<String> {
    match prefix {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
            Some(char::from(letter).to_ascii_lowercase().to_string())
        }
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
            Some(format!("{}/{}", server.to_str()?, share.to_str()?).to_lowercase())
        }
        _ => None,
    }
}

const EMPTY_SCOPE_PATH: &str = "scope path cannot be empty; use \".\" for the repository root";

fn normalize_lexically(path: &str) -> StoreResult<String> {
    let empty_path = || StoreError::InvalidScope(
        EMPTY_SCOPE_PATH.to_string(),
    );
    let absolute_path = || StoreError::InvalidScope(format!("absolute scope path is not allowed: {path}"));
    if path.trim().is_empty() {
        return Err(empty_path());
    }
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        return Err(absolute_path());
    }

    let mut components = Vec::new();
    for component in candidate.components() {
        match component {
            Component::Normal(value) => components.push(utf8_path_component(value)?.to_owned()),
            Component::ParentDir => {
                return Err(StoreError::InvalidScope(format!(
                    "scope traversal is not allowed: {path}"
                )));
            }
            Component::CurDir if path.trim() == "." => {}
            Component::CurDir => {
                return Err(StoreError::InvalidScope(format!(
                    "scope dot components are not allowed: {path}"
                )));
            }
            Component::Prefix(_) | Component::RootDir => {
                return Err(absolute_path());
            }
        }
    }
    if components.is_empty() && path.trim() == "." {
        return Ok(".".to_string());
    }
    if components.is_empty() {
        return Err(empty_path());
    }
    Ok(components.join("/"))
}

fn canonical_relative_identity(canonical_root: &Path, relative: &str) -> StoreResult<String> {
    // Declared scopes report an unresolvable ancestor as a scope refusal.
    resolve_relative_identity(canonical_root, relative, |message, _| {
        StoreError::InvalidScope(message)
    })
}

fn resolve_relative_identity(
    canonical_root: &Path,
    relative: &str,
    io_failure: impl Fn(String, std::io::Error) -> StoreError,
) -> StoreResult<String> {
    let target = canonical_root.join(relative);
    let mut existing = target.as_path();
    loop {
        match std::fs::symlink_metadata(existing) {
            Ok(_) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                existing = existing.parent().ok_or_else(|| {
                    StoreError::InvalidScope(format!("scope has no existing ancestor: {relative}"))
                })?;
            }
            Err(error) => return Err(io_failure(format!(
                "scope ancestor {} cannot be inspected: {error}", existing.display()
            ), error)),
        }
    }
    let canonical_existing = std::fs::canonicalize(existing).map_err(|error| {
        io_failure(
            format!(
                "scope ancestor {} cannot be canonicalized: {error}",
                existing.display()
            ),
            error,
        )
    })?;
    if !canonical_existing.starts_with(canonical_root) {
        return Err(StoreError::InvalidScope(format!(
            "scope resolves outside the repository through a symlink: {relative}"
        )));
    }
    let suffix = target.strip_prefix(existing).map_err(|_| {
        StoreError::InvalidScope(format!(
            "scope cannot be made repository-relative: {relative}"
        ))
    })?;
    let canonical_target = canonical_existing.join(suffix);
    let canonical_relative = canonical_target.strip_prefix(canonical_root).map_err(|_| {
        StoreError::InvalidScope(format!("scope resolves outside the repository: {relative}"))
    })?;
    let path = native_relative_path(canonical_relative)?;
    if path == "." && relative != "." {
        return Err(StoreError::InvalidScope(
            "scope path cannot resolve to the repository root".to_string(),
        ));
    }
    Ok(path)
}

/// Encode only paths the repository-relative wire format can round-trip.
pub(crate) fn native_relative_path(path: &Path) -> StoreResult<String> {
    let components = path.components().map(|component| match component {
        Component::Normal(value) => utf8_path_component(value),
        _ => Err(StoreError::InvalidScope(format!(
            "invalid canonical repository-relative path: {}", path.display()
        ))),
    }).collect::<StoreResult<Vec<_>>>()?;
    Ok(if components.is_empty() { ".".into() } else { components.join("/") })
}

fn utf8_path_component(value: &std::ffi::OsStr) -> StoreResult<&str> {
    value.to_str().filter(|part| !part.contains(['\\', ':', '\0'])).ok_or_else(|| {
        StoreError::InvalidScope("source path component cannot be represented in the repository path format".into())
    })
}

pub(crate) fn is_descendant(parent: &str, child: &str) -> bool {
    if parent == "." {
        return child != ".";
    }
    child
        .strip_prefix(parent)
        .is_some_and(|suffix| suffix.starts_with('/'))
}

fn paths_equal(left: &str, right: &str) -> bool {
    // Normalization resolves existing aliases to canonical filesystem spelling.
    // Windows alone is not proof that a directory is case-insensitive.
    left == right
}

pub(crate) fn filesystem_paths_equal(left: &str, right: &str) -> bool {
    paths_equal(left, right)
}
