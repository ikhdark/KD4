//! Owns the bounded, content-hashed manifest of a set of source scopes.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::io::Read;
use std::path::Path;

use chrono::DateTime;
use chrono::Utc;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use crate::Assignment;
use crate::AttemptAmendment;
use crate::RepoScope;
use crate::StoreError;
use crate::StoreResult;
use crate::WorkspaceManifestEntry;
use super::contains_git_directory;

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
    /// A live evidence check only uses a complete manifest of the admitted scope.
    /// Unlike dispatch and handoff it has no recipient for a list of oversized files.
    pub fn recapture_matching(
        root: &Path,
        repository: &str,
        workspace: &str,
        scopes: &[RepoScope],
    ) -> Option<Self> {
        let manifest = capture(root, scopes, OversizedFiles::StopAtFirst).ok()?;
        manifest.matches_source_scope(repository, workspace, scopes).then_some(manifest)
    }

    /// Net operations on the same scopes, independent of writer attribution. Only what the two
    /// manifests establish: nothing for a file that neither hashed, or below an omitted cache folder.
    pub fn changes_to<'a>(&'a self, after: &'a Self) -> Vec<(&'a str, crate::SourceWriteOperation)> {
        let (old, new) = (Contents::of(self), Contents::of(after));
        let mut changed = Vec::new();
        // Diff each path once, in canonical order, including creations and deletions.
        let mut paths = old.entries.keys().copied().collect::<BTreeSet<_>>();
        paths.extend(new.entries.keys().copied());
        for path in paths {
            let (Some(left), Some(right)) = (old.at(path), new.at(path)) else { continue };
            if left == right { continue; }
            let operation = match (left, right) {
                (Content::Absent, _) => crate::SourceWriteOperation::Create,
                (_, Content::Absent) => crate::SourceWriteOperation::Delete,
                _ => crate::SourceWriteOperation::Update,
            };
            changed.push((path, operation));
        }
        changed
    }

    /// `changes_to` without files that only got a new name: their content is the same. Nor does it
    /// name a file that one side did not hash, whose content nobody can compare or run.
    pub fn content_changes_to<'a>(&'a self, after: &'a Self) -> Vec<(&'a str, crate::SourceWriteOperation)> {
        let unhashed = self.entries.iter().chain(&after.entries)
            .filter(|entry| Content::of(entry) == Content::Unhashed)
            .map(|entry| entry.path.as_str()).collect::<HashSet<_>>();
        let mut changed = self.changes_to(after);
        changed.retain(|(path, _)| !unhashed.contains(path));
        let hashes = |manifest: &'a Self, operation| {
            let paths = changed.iter().filter(|(_, made)| *made == operation)
                .map(|(path, _)| *path).collect::<HashSet<_>>();
            manifest.entries.iter().filter(|entry| paths.contains(entry.path.as_str()))
                .filter_map(|entry| Some((entry.path.as_str(), entry.content_hash.as_deref()?)))
                .collect::<BTreeMap<_, _>>()
        };
        let deleted = hashes(self, crate::SourceWriteOperation::Delete);
        let created = hashes(after, crate::SourceWriteOperation::Create);
        let left = deleted.values().collect::<HashSet<_>>();
        let moved = created.values().filter(|hash| left.contains(hash)).collect::<HashSet<_>>();
        changed.into_iter().filter(|(path, _)| {
            !deleted.get(path).or_else(|| created.get(path)).is_some_and(|hash| moved.contains(hash))
        }).collect()
    }

    pub fn verify(&self) -> StoreResult<()> {
        let bytes = serde_json::to_vec(&(self.schema_version, &self.repository_id,
            &self.workspace_id, &self.scopes, &self.entries))?;
        if self.schema_version != 1 || hex::encode(Sha256::digest(bytes)) != self.sha256 {
            return Err(StoreError::InvalidTaskCapsule("source manifest identity mismatch".into()));
        }
        Ok(())
    }

    /// Same ownership and capture scope, independent of the observed contents.
    pub fn matches_source_scope(&self, repository: &str, workspace: &str, scopes: &[RepoScope]) -> bool {
        self.repository_id == repository && self.workspace_id == workspace && self.scopes == scopes
    }
    pub(crate) fn matches_assignment_binding(&self, assignment: &Assignment, diagnostic: bool) -> bool {
        self.repository_id == assignment.repository_id
            && self.workspace_id == assignment.workspace_id
            && (diagnostic || self.scopes == assignment.write_scope)
    }
}

/// What one manifest entry establishes about its path.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Content<'a> {
    Absent,
    /// A scratch file that exists, recorded without reading it.
    Unhashed,
    Hashed(&'a str),
}

impl<'a> Content<'a> {
    fn of(entry: &'a WorkspaceManifestEntry) -> Self {
        match entry.content_hash.as_deref() {
            Some(hash) => Self::Hashed(hash),
            None if entry.existed => Self::Unhashed,
            None => Self::Absent,
        }
    }
}

struct Contents<'a> {
    entries: BTreeMap<&'a str, Content<'a>>,
    /// Prefixes, with their final slash, of the cache folders that the capture did not enter.
    omitted: Vec<&'a str>,
}

impl<'a> Contents<'a> {
    fn of(manifest: &'a SourceManifest) -> Self {
        let entries = manifest.entries.iter()
            .map(|entry| (entry.path.as_str(), Content::of(entry))).collect::<BTreeMap<_, _>>();
        let omitted = entries.iter().filter(|(_, content)| **content == Content::Unhashed)
            .filter_map(|(&path, _)| path.strip_suffix(CACHE_TAG))
            .filter(|folder| folder.ends_with('/')).collect();
        Self { entries, omitted }
    }

    /// `None` where this manifest left the answer open. A hash below an omitted folder still counts:
    /// a narrower scope named that file.
    fn at(&self, path: &str) -> Option<Content<'a>> {
        let content = self.entries.get(path).copied().unwrap_or(Content::Absent);
        (matches!(content, Content::Hashed(_)) || !self.omitted.iter().any(|folder| path.starts_with(folder)))
            .then_some(content)
    }
}

/// The name that the Cache Directory Tagging Specification gives the tag. Cargo writes one.
const CACHE_TAG: &str = "CACHEDIR.TAG";

/// A folder that its tool declares regenerable. The name alone is not enough, and neither is a link.
fn is_cache_folder(root: &Path, folder: &Path) -> bool {
    const SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";
    let tag = folder.join(CACHE_TAG);
    if !std::fs::symlink_metadata(&tag).is_ok_and(|metadata| metadata.file_type().is_file()) {
        return false;
    }
    let mut head = [0_u8; SIGNATURE.len()];
    let read = codex_file_system::open_confined_file_with_metadata(root, &tag)
        .and_then(|(mut file, _)| file.read_exact(&mut head));
    read.is_ok() && head.as_slice() == SIGNATURE
}

const MAX_MANIFEST_DEPTH: usize = 64;
const MANIFEST_INCLUDES_GIT_DIRECTORY: &str =
    "source manifest includes a repository administration directory (.git)";
const MANIFEST_TRAVERSAL_LIMIT_EXCEEDED: &str =
    "source manifest exceeds cumulative traversal budget";
const FILE_LIMIT: usize = 4096;
const FILE_BYTES: u64 = 8 * 1024 * 1024;
const MANIFEST_CAPTURE_LIMITATION: &str = concat!(
    "No partial manifest is returned. ",
    "Ignored and untracked files inside declared recursive scopes count toward capture limits.",
);

fn manifest_scope_error(detail: impl std::fmt::Display) -> StoreError {
    StoreError::InvalidScope(format!("{detail}. {MANIFEST_CAPTURE_LIMITATION}"))
}

fn manifest_too_deep() -> StoreError {
    manifest_scope_error(format_args!("source manifest exceeds the maximum depth of {MAX_MANIFEST_DEPTH}"))
}

/// Every file in the declared scopes with its hash, or an error; never a silently partial manifest.
/// File count, file size, cumulative bytes and cumulative discovered nodes
/// bound both capture and memory.
///
/// Scratch below a declared scope may hold build output, which must not cost the worker its
/// receipt. There only, an entry with `existed` and no hash records what was not read: a file over
/// the size limit, or the tag of a cache folder that stands for everything in the folder.
pub fn capture_source_manifest(root: &Path, scopes: &[RepoScope]) -> StoreResult<SourceManifest> {
    capture(root, scopes, OversizedFiles::List)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum OversizedFiles {
    List,
    StopAtFirst,
}

fn capture(root: &Path, scopes: &[RepoScope], oversized: OversizedFiles) -> StoreResult<SourceManifest> {
    let root = std::fs::canonicalize(root)?;
    let identity = crate::scope::repository_identity(&root)?;
    if scopes.len() > FILE_LIMIT {
        return Err(manifest_file_limit_exceeded());
    }
    let scopes = crate::normalize_repo_scopes(&root, scopes)?;
    let mut diagnostic_entries = BTreeMap::new();
    let entries = capture_entries(&root, &scopes, oversized, &mut diagnostic_entries);
    if !diagnostic_entries.is_empty() {
        return Err(manifest_oversized_files(&diagnostic_entries, entries.is_err()));
    }
    let mut manifest = SourceManifest { schema_version: 1,
        repository_id: identity.id,
        workspace_id: identity.workspace_id,
        scopes, entries: entries?.into_values().collect(), sha256: String::new(), captured_at: Utc::now() };
    manifest.sha256 = hex::encode(Sha256::digest(serde_json::to_vec(&(manifest.schema_version,
        &manifest.repository_id, &manifest.workspace_id, &manifest.scopes, &manifest.entries))?));
    Ok(manifest)
}

const SOURCE_CAPTURE_BINDING_CHANGED: &str =
    "captured source manifest no longer matches the admitted repository, workspace or write scope";

/// Capture the admitted write scopes, not newly resolved authority for the same path spelling.
pub(crate) async fn capture_assignment_write_manifest(
    root: std::path::PathBuf,
    assignment: &Assignment,
) -> StoreResult<SourceManifest> {
    let scopes = assignment.write_scope.clone();
    let manifest = tokio::task::spawn_blocking(move || capture_source_manifest(&root, &scopes))
        .await.map_err(|error| StoreError::CorruptData(error.to_string()))??;
    if !manifest.matches_assignment_binding(assignment, false) {
        return Err(StoreError::InvalidScope(SOURCE_CAPTURE_BINDING_CHANGED.into()));
    }
    Ok(manifest)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum DiagnosticEntry {
    Oversized,
    NotHashed,
}

fn manifest_file_limit_exceeded() -> StoreError {
    manifest_scope_error("source manifest exceeds bounded file count")
}

fn manifest_oversized_files(entries: &BTreeMap<String, DiagnosticEntry>, scan_stopped: bool) -> StoreError {
    const SHOWN_PATHS: usize = 8;
    let mut paths = entries.iter().filter_map(|(path, entry)|
        (*entry == DiagnosticEntry::Oversized).then_some(path.as_str()));
    let shown = paths.by_ref().take(SHOWN_PATHS).collect::<Vec<_>>();
    let total = shown.len() + paths.count();
    let status = if scan_stopped {
        "; scan stopped early and other paths may also prevent capture"
    } else {
        ""
    };
    manifest_scope_error(format_args!(
        "source manifest found {total} files exceeding the {} MiB per-file limit (showing {}): {shown:?}{status}",
        FILE_BYTES / (1024 * 1024), shown.len(),
    ))
}

fn capture_entries(
    root: &Path,
    scopes: &[RepoScope],
    oversized: OversizedFiles,
    diagnostic_entries: &mut BTreeMap<String, DiagnosticEntry>,
) -> StoreResult<BTreeMap<String, WorkspaceManifestEntry>> {
    const NODE_LIMIT: usize = 8192;
    const TOTAL_BYTES: u64 = 64 * 1024 * 1024;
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
        if depth > MAX_MANIFEST_DEPTH {
            return Err(manifest_too_deep());
        }
        if pending.len() + entries.len() + diagnostic_entries.len() >= FILE_LIMIT {
            return Err(manifest_file_limit_exceeded());
        }
        if contains_git_directory(&path) {
            return Err(manifest_scope_error(MANIFEST_INCLUDES_GIT_DIRECTORY));
        }
        if entries.contains_key(&path) || diagnostic_entries.contains_key(&path)
            || recursive && scanned.contains(&path)
        {
            continue;
        }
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
            if !recursive { return Err(StoreError::InvalidScope(super::folder_without_content(&path))); }
            let scratch = crate::scope::is_scratch(&path);
            // A folder that root named itself may hold deliverables beside a tag.
            if scratch && depth > 0 && is_cache_folder(root, &target) {
                let path = format!("{path}/{CACHE_TAG}");
                entries.insert(path.clone(), WorkspaceManifestEntry { path, content_hash: None, existed: true });
                continue;
            }
            scanned.insert(path);
            for child in std::fs::read_dir(&target)? {
                let child = child?;
                discovered += 1;
                if discovered > NODE_LIMIT {
                    return Err(manifest_scope_error(MANIFEST_TRAVERSAL_LIMIT_EXCEEDED));
                }
                if child.file_type()?.is_symlink() {
                    return Err(StoreError::InvalidScope("source manifest encountered a symlink entry".into()));
                }
                let native = child.path();
                let relative = native.strip_prefix(root)
                    .map_err(|error| StoreError::InvalidScope(error.to_string()))?;
                let child = crate::scope::native_relative_path(relative)?;
                let child = crate::scope::normalize_under_canonical_root(root, &child)?;
                if !scratch && crate::scope::is_scratch(&child) {
                    continue;
                }
                pending.push((child, true, depth + 1));
                if pending.len() + entries.len() + diagnostic_entries.len() > FILE_LIMIT {
                    return Err(manifest_file_limit_exceeded());
                }
            }
            continue;
        }
        let (mut file, before) = codex_file_system::open_confined_file_with_metadata(root, &target)?;
        if !before.is_file() {
            return Err(manifest_scope_error(format_args!("source manifest requires a regular file: {path}")));
        }
        if before.len() > FILE_BYTES && crate::scope::is_scratch(&path) {
            entries.insert(path.clone(), WorkspaceManifestEntry { path, content_hash: None, existed: true });
            continue;
        }
        if before.len() > FILE_BYTES {
            diagnostic_entries.insert(path, DiagnosticEntry::Oversized);
            if oversized == OversizedFiles::StopAtFirst {
                break;
            }
            continue;
        }
        if !diagnostic_entries.is_empty() {
            // A manifest can no longer succeed. Identify other oversized paths
            // within the same traversal limits without reading more file bodies.
            diagnostic_entries.insert(path, DiagnosticEntry::NotHashed);
            continue;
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
                return Err(manifest_scope_error("source manifest exceeds bounded byte budget"));
            }
            digest.update(&buffer[..n]);
        }
        let after = file.metadata()?;
        let (named_file, named) = codex_file_system::open_confined_file_with_metadata(root, &target)?;
        if codex_file_system::file_identity(&named_file)? != file_id
            || before.len() != count || after.len() != count || named.len() != count
            || before.modified()? != after.modified()? || named.modified()? != after.modified()?
            || crate::scope::normalize_under_canonical_root(root, &path)? != path
        {
            return Err(StoreError::InvalidScope(format!("source changed during manifest capture: {path}")));
        }
        entries.insert(path.clone(), WorkspaceManifestEntry {
            path, content_hash: Some(hex::encode(digest.finalize())), existed: true,
        });
    }
    Ok(entries)
}

const CORRECTION_HAS_NO_BASELINE: &str =
    "correction attempt has no host source baseline; delegating this work again requires a root-admitted replacement assignment";
const DISPATCH_NEEDS_SOURCE_CAPSULE: &str = "writable dispatch requires its immutable source capsule";
const DISPATCH_HAS_NO_MANIFEST: &str =
    "dispatch has no source manifest; delegating this work again requires a root-admitted replacement typed assignment";

pub fn dispatch_manifest(assignment: &Assignment, amendment: Option<&AttemptAmendment>)
    -> StoreResult<SourceManifest>
{
    let manifest = if let Some(amendment) = amendment {
        amendment.source_manifest.clone().ok_or_else(||
            StoreError::InvalidTaskCapsule(CORRECTION_HAS_NO_BASELINE.into()))?
    } else {
        let capsule: crate::TaskCapsuleV1 = serde_json::from_str(assignment.task_capsule.as_deref()
            .ok_or_else(|| StoreError::InvalidTaskCapsule(DISPATCH_NEEDS_SOURCE_CAPSULE.into()))?)?;
        let manifest = capsule.source_manifest.ok_or_else(||
            StoreError::InvalidTaskCapsule(DISPATCH_HAS_NO_MANIFEST.into()))?;
        if capsule.assignment_id != assignment.assignment_id || capsule.workspace_manifest_hash != manifest.sha256 {
            return Err(StoreError::InvalidTaskCapsule("dispatch capsule identity mismatch".into()));
        }
        manifest
    };
    manifest.verify()?;
    if !manifest.matches_assignment_binding(assignment, false) {
        return Err(StoreError::InvalidTaskCapsule("dispatch source manifest is not bound to this assignment".into()));
    }
    Ok(manifest)
}
