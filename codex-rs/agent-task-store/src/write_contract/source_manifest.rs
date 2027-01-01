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
    /// Older manifests have none, and refused a scratch scope with such content.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unhashed: Vec<Unhashed>,
    pub sha256: String,
    pub captured_at: DateTime<Utc>,
}

/// What an assigned folder holds beside its hashed files: in scratch, or ignored by Git in a source
/// folder that would otherwise hold too much.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Unhashed {
    /// Only its size and modification time say whether it changed.
    LargeFile { path: String, bytes: u64, modified: DateTime<Utc> },
    /// Nothing in it was looked at, so nothing is known about a file there.
    BuildFolder { path: String },
}

/// How a manifest knows a file again.
#[derive(Eq, PartialEq)]
enum State<'a> {
    Content(&'a str),
    Size(u64, DateTime<Utc>),
}

impl SourceManifest {
    fn states(&self) -> BTreeMap<&str, State<'_>> {
        let hashed = self.entries.iter().filter_map(|entry|
            Some((entry.path.as_str(), State::Content(entry.content_hash.as_deref()?))));
        let large = self.unhashed.iter().filter_map(|row| match row {
            Unhashed::LargeFile { path, bytes, modified } => Some((path.as_str(), State::Size(*bytes, *modified))),
            Unhashed::BuildFolder { .. } => None,
        });
        hashed.chain(large).collect()
    }

    /// Build output that nobody looked into.
    pub(crate) fn unread_folders(&self) -> impl Iterator<Item = &str> {
        self.unhashed.iter().filter_map(|row| match row {
            Unhashed::BuildFolder { path } => Some(path.as_str()),
            Unhashed::LargeFile { .. } => None,
        })
    }

    /// A folder assigned inside build output was scanned on its own.
    fn unread_folder(&self, file: &str) -> Option<&str> {
        self.unread_folders().find(|folder| {
            crate::scope::is_descendant(folder, file)
                && !self.scopes.iter().any(|scope| crate::scope::is_descendant(folder, &scope.path) && scope.covers_path(file))
        })
    }

    /// Whether the path lies in build output that was not looked at. Its absence here says nothing.
    pub(crate) fn is_unread(&self, file: &str) -> bool {
        self.unread_folder(file).is_some()
            && !self.entries.iter().any(|entry| entry.path == file)
    }

    /// Why this manifest has no content hash for a file of an assigned folder.
    pub(crate) fn why_unhashed(&self, file: &str) -> Option<String> {
        if self.unhashed.iter().any(|row| matches!(row, Unhashed::LargeFile { path, .. } if path == file)) {
            return Some(format!("{file} exceeds the {} MiB per-file limit, so only its size and modification time are compared", FILE_BYTES / (1024 * 1024)));
        }
        self.unread_folder(file).filter(|_| self.is_unread(file)).map(|folder|
            format!("{file} lies in {folder}, which is build output or ignored by Git and is not compared"))
    }

    /// Leave only these files to compare with.
    pub fn retain(&mut self, paths: &BTreeSet<String>) {
        self.entries.retain(|entry| paths.contains(&entry.path));
        self.unhashed.retain(|row| matches!(row, Unhashed::LargeFile { path, .. } if paths.contains(path)));
    }

    fn identity(&self) -> StoreResult<String> {
        let Self { schema_version, repository_id, workspace_id, scopes, entries, unhashed, .. } = self;
        let bytes = if unhashed.is_empty() {
            serde_json::to_vec(&(schema_version, repository_id, workspace_id, scopes, entries))?
        } else {
            serde_json::to_vec(&(schema_version, repository_id, workspace_id, scopes, entries, unhashed))?
        };
        Ok(hex::encode(Sha256::digest(bytes)))
    }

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

    /// Net operations on the same scopes, independent of writer attribution.
    pub fn changes_to<'a>(&'a self, after: &'a Self) -> Vec<(&'a str, crate::SourceWriteOperation)> {
        let old = self.states();
        let new = after.states();
        let mut changed = Vec::new();
        // Diff each path once, in canonical order, including creations and deletions.
        let mut paths = old.keys().copied().collect::<BTreeSet<_>>();
        paths.extend(new.keys().copied());
        for path in paths {
            let left = old.get(path);
            let right = new.get(path);
            if left == right { continue; }
            // A build can turn a folder into output, or remove it again. Neither side was seen then.
            if left.is_none() && self.is_unread(path) || right.is_none() && after.is_unread(path) { continue; }
            let operation = match (left.is_some(), right.is_some()) {
                (false, true) => crate::SourceWriteOperation::Create,
                (true, false) => crate::SourceWriteOperation::Delete,
                _ => crate::SourceWriteOperation::Update,
            };
            changed.push((path, operation));
        }
        changed
    }

    /// `changes_to` without files that only got a new name. Their content is the same.
    pub fn content_changes_to<'a>(&'a self, after: &'a Self) -> Vec<(&'a str, crate::SourceWriteOperation)> {
        let changed = self.changes_to(after);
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
        if self.schema_version != 1 || self.identity()? != self.sha256 {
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

const MAX_MANIFEST_DEPTH: usize = 64;
const MANIFEST_INCLUDES_GIT_DIRECTORY: &str =
    "source manifest includes a repository administration directory (.git)";
const MANIFEST_TRAVERSAL_LIMIT_EXCEEDED: &str =
    "source manifest exceeds cumulative traversal budget";
const FILE_LIMIT: usize = 4096;
const FILE_BYTES: u64 = 8 * 1024 * 1024;
const MANIFEST_CAPTURE_LIMITATION: &str = concat!(
    "No partial manifest is returned. ",
    "Everything in a declared folder counts except what Git ignores, so name the files or the smaller folders that change.",
);

fn manifest_scope_error(detail: impl std::fmt::Display) -> StoreError {
    StoreError::InvalidScope(format!("{detail}. {MANIFEST_CAPTURE_LIMITATION}"))
}

fn manifest_too_deep() -> StoreError {
    manifest_scope_error(format_args!("source manifest exceeds the maximum depth of {MAX_MANIFEST_DEPTH}"))
}

/// Complete within the declared scopes or an error; never a partial manifest.
/// File count, file size, cumulative bytes and cumulative discovered nodes
/// bound both capture and memory.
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
    let mut unhashed = BTreeMap::new();
    let mut entries = capture_entries(
        &root, &scopes, oversized, &BTreeSet::new(), &mut diagnostic_entries, &mut unhashed,
    );
    // Only a scope that holds too much is worth asking Git. What it ignores then stays unread.
    if (!diagnostic_entries.is_empty() || matches!(entries, Err(StoreError::InvalidScope(_))))
        && let Ok(ignored) = codex_git_utils::ignored_entries(dunce::simplified(&root))
        && !ignored.is_empty()
    {
        diagnostic_entries.clear();
        unhashed.clear();
        entries = capture_entries(&root, &scopes, oversized, &ignored, &mut diagnostic_entries, &mut unhashed);
    }
    if !diagnostic_entries.is_empty() {
        return Err(manifest_oversized_files(&diagnostic_entries, entries.is_err()));
    }
    let mut manifest = SourceManifest { schema_version: 1,
        repository_id: identity.id,
        workspace_id: identity.workspace_id,
        scopes, entries: entries?.into_values().collect(), unhashed: unhashed.into_values().collect(),
        sha256: String::new(), captured_at: Utc::now() };
    manifest.sha256 = manifest.identity()?;
    Ok(manifest)
}

const CACHE_TAG: &str = "CACHEDIR.TAG";
const CACHE_SIGNATURE: &[u8] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// Cargo marks its target folder with this tag, as other tools do with what they can make again.
fn is_build_output(root: &Path, folder: &Path) -> bool {
    let Ok((file, _)) = codex_file_system::open_confined_file_with_metadata(root, &folder.join(CACHE_TAG)) else {
        return false;
    };
    let mut start = Vec::new();
    file.take(CACHE_SIGNATURE.len() as u64).read_to_end(&mut start).is_ok() && start == CACHE_SIGNATURE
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
    ignored: &BTreeSet<String>,
    diagnostic_entries: &mut BTreeMap<String, DiagnosticEntry>,
    unhashed: &mut BTreeMap<String, Unhashed>,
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
        if pending.len() + entries.len() + diagnostic_entries.len() + unhashed.len() >= FILE_LIMIT {
            return Err(manifest_file_limit_exceeded());
        }
        if contains_git_directory(&path) {
            return Err(manifest_scope_error(MANIFEST_INCLUDES_GIT_DIRECTORY));
        }
        if entries.contains_key(&path) || diagnostic_entries.contains_key(&path) || unhashed.contains_key(&path)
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
            // An assigned folder is the deliverable itself, whatever tag it holds or is given.
            if !scopes.iter().any(|scope| scope.path == path)
                && (ignored.contains(&path) || scratch && is_build_output(root, &target))
            {
                unhashed.insert(path.clone(), Unhashed::BuildFolder { path });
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
                if pending.len() + entries.len() + diagnostic_entries.len() + unhashed.len() > FILE_LIMIT {
                    return Err(manifest_file_limit_exceeded());
                }
            }
            continue;
        }
        let (mut file, before) = codex_file_system::open_confined_file_with_metadata(root, &target)?;
        if !before.is_file() {
            return Err(manifest_scope_error(format_args!("source manifest requires a regular file: {path}")));
        }
        if before.len() > FILE_BYTES && (crate::scope::is_scratch(&path) || ignored.contains(&path)) {
            let (bytes, modified) = (before.len(), before.modified()?.into());
            unhashed.insert(path.clone(), Unhashed::LargeFile { path, bytes, modified });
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
