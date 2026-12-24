//! Parse and preflight an edit against a source revision before publishing any changes.
//! Errors describe the failed input; the manifest accounts for endpoints actually changed.

mod counted_replace;
mod edit;
mod error;
mod execution;
mod json_edit;
mod manifest;
mod parser;
mod placeholder;
mod preflight;
mod provenance;
mod rust_macro;
mod seek_sequence;
mod source_hash;
mod streaming_parser;
mod transaction;
mod unique_anchor;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;

use anyhow::Result;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileSystemSandboxContext;
use codex_utils_path_uri::PathUri;
use edit::mismatch::PATCH_MISMATCH_MAX_BYTES;
use edit::mismatch::PATCH_MISMATCH_MAX_LINES;
use edit::new_contents_from_chunks;
pub use error::ApplyPatchError;
pub use error::ApplyPatchFailure;
pub use error::IoError;
pub use error::PatchCandidateLocation;
pub use error::PatchContextMismatch;
pub use error::PatchContextMismatchKind;
pub use error::PreflightEndpointFailure;
pub use execution::UNCHANGED_SUMMARY;
use execution::apply_hunks_with_verified_action;
pub use parser::Hunk;
pub use parser::FileRevisionGuard;
pub use parser::ParseError;
pub use parser::UpdateFileChunk;
pub use parser::UpdateLineKind;
pub use parser::parse_patch;
use preflight::MAX_CONFLICT_BYTES;
use preflight::PreflightConflicts;
pub use preflight::endpoints::mutation_continuity_identity;
pub use preflight::verify_apply_patch_args;
use serde::Serialize;
pub use source_hash::SourceHashRef;
use sha2::Digest;
use sha2::Sha256;
use similar::TextDiff;
use std::sync::Arc;

pub use provenance::compact_change_ownership_hints;
pub use provenance::invalidate_change_ownership_hints;
pub use manifest::PatchByteIdentity;
pub use manifest::PatchFileOutcome;
pub use manifest::PatchManifestEntry;
pub use manifest::PatchManifestOperation;
pub use manifest::PatchManifestRole;

// Keep the original tracing target when reporting abandoned parent cleanup.
const PATCH_LOG_TARGET: &str = module_path!();

/// A patch body and its parsed hunks, guards, and context.
#[derive(Debug, PartialEq)]
pub struct ApplyPatchArgs {
    pub patch: String,
    pub hunks: Vec<Hunk>,
    pub revision_guards: Vec<FileRevisionGuard>,
}

#[derive(Debug, PartialEq)]
pub enum ApplyPatchFileChange {
    Add {
        content: String,
    },
    Delete {
        content: String,
    },
    Update {
        unified_diff: String,
        move_path: Option<PathUri>,
        /// new_content that will result after the unified_diff is applied.
        new_content: Arc<str>,
    },
}

/// A verified patch with prepared file changes and absolute paths.
#[derive(Debug, PartialEq)]
pub struct ApplyPatchAction {
    changes: HashMap<PathUri, ApplyPatchFileChange>,
    endpoints: preflight::endpoints::MutationEndpoints,
    destination_preimages: HashMap<PathUri, Option<String>>,
    prepared: Vec<Option<AppliedPatch>>,
    prepared_hunks: Vec<Hunk>,
    prepared_guards: Vec<FileRevisionGuard>,
    prepared_request_sha256: [u8; 32],

    /// The canonical patch body bound to this verification.
    pub patch: String,

    /// The working directory that was used to resolve relative paths in the patch.
    pub cwd: PathUri,
}

fn prepared_request_sha256(patch: &str, cwd: &PathUri) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(patch.len().to_le_bytes());
    hash.update(patch.as_bytes());
    hash.update(cwd.to_string().as_bytes());
    hash.finalize().into()
}

/// A policy can veto any concrete publication, including a rebased update.
pub type PublicationPolicy = fn(&PathUri, Option<&str>, &PathUri, &str) -> Option<&'static str>;

impl ApplyPatchAction {
    /// All mutation spellings, including aliases collapsed in the presentation diff.
    pub fn mutation_endpoints(&self) -> impl Iterator<Item = (&PathUri, &PathUri)> {
        self.endpoints.resolved.iter().filter(|(_, target)| target.mutated)
            .map(|(path, target)| (path, &target.continuity))
    }

    pub fn check_publications(&self, policy: PublicationPolicy) -> Result<(), &'static str> {
        self.check_candidates(&self.prepared, policy, false)
    }

    fn check_candidates(
        &self, prepared: &[Option<AppliedPatch>], policy: PublicationPolicy, rebased_only: bool,
    ) -> Result<(), &'static str> {
        for (index, hunk) in self.prepared_hunks.iter().enumerate() {
            if rebased_only && self.prepared[index] == prepared[index] { continue; }
            let (before, after) = match hunk {
                Hunk::DeleteFile { .. } => continue,
                Hunk::AddFile { contents, .. } => (None, contents.as_str()),
                Hunk::UpdateFile { .. } => {
                    let edit = prepared[index].as_ref().ok_or("missing prepared publication")?;
                    (Some(edit.original_contents.as_ref()), edit.new_contents.as_ref())
                }
            };
            let source = hunk.resolve_path(&self.cwd).map_err(|_| "invalid publication source")?;
            let destination = hunk.resolve_move_path(&self.cwd).map_err(|_| "invalid publication destination")?;
            let destination = destination.as_ref().unwrap_or(&source);
            let actual_source = &self.endpoints.resolved[&source].continuity;
            let actual_destination = &self.endpoints.resolved[destination].continuity;
            if let Some(reason) = policy(&source, before, destination, after) {
                return Err(reason);
            }
            if (&source != actual_source || destination != actual_destination)
                && let Some(reason) = policy(actual_source, before, actual_destination, after)
            {
                return Err(reason);
            }
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// Returns the changes that would be made by applying the patch.
    pub fn changes(&self) -> &HashMap<PathUri, ApplyPatchFileChange> {
        &self.changes
    }

    pub fn revision_guards(&self) -> &[FileRevisionGuard] {
        &self.prepared_guards
    }

    /// Whether this action is one verified, create-only write of these bytes.
    pub fn is_single_creation(&self, path: &PathUri, content: &str) -> bool {
        let [hunk @ Hunk::AddFile { contents, .. }] = self.prepared_hunks.as_slice() else {
            return false;
        };
        self.changes.len() == 1
            && contents == content
            && hunk.resolve_path(&self.cwd).ok().as_ref() == Some(path)
            && self.destination_preimages.get(path) == Some(&None)
    }

    /// The first source for each prepared update, before any chained sections.
    /// Build once on demand for a repeat-write audit, not on cold publications.
    pub fn preview_preimages(&self) -> HashMap<PathUri, &str> {
        let mut sources = HashMap::new();
        for (hunk, prepared) in self.prepared_hunks.iter().zip(&self.prepared) {
            if let (Hunk::UpdateFile { .. }, Some(update)) = (hunk, prepared)
                && let Ok(path) = hunk.resolve_path(&self.cwd)
            {
                sources.entry(path).or_insert(update.original_contents.as_ref());
            }
        }
        sources
    }

    /// Source bytes observed for the single verified Update of this path.
    /// Repeated updates are intermediate states, not an operation preimage.
    pub fn update_preimage(&self, path: &PathUri) -> Option<&str> {
        let mut matching = self.prepared_hunks.iter().zip(&self.prepared).filter_map(
            |(hunk, update)| {
                (hunk.resolve_path(&self.cwd).ok().as_ref() == Some(path))
                    .then_some(update.as_ref())
            },
        );
        let first = matching.next()??;
        matching.next().is_none().then_some(&first.original_contents)
    }

    /// Content an Add target or move destination had at verification, or
    /// `None` when it was absent. Application refuses to proceed if it changed,
    /// so a projection may show it as the content the patch displaces.
    pub fn destination_preimage(&self, path: &PathUri) -> Option<&str> {
        self.destination_preimages.get(path).and_then(Option::as_deref)
    }
}

/// Textual file changes that were actually committed while applying a patch.
#[derive(Clone, Debug, PartialEq)]
pub struct AppliedPatchDelta {
    changes: Vec<AppliedPatchChange>,
    exact: bool,
    // Captured before mutation, including deletes; never reconstructed later.
    // Continuity identities: prospective segments keep their requested spelling
    // (see `endpoints::mutation_continuity_identity`), not the guard's fold.
    endpoint_identities: HashMap<PathBuf, String>,
    preimage_modes: HashMap<PathBuf, String>,
    manifest: manifest::PatchManifest,
}

impl AppliedPatchDelta {
    fn new(changes: Vec<AppliedPatchChange>, exact: bool) -> Self {
        Self { changes, exact, endpoint_identities: HashMap::new(), preimage_modes: HashMap::new(), manifest: Default::default() }
    }

    fn empty() -> Self {
        Self::new(Vec::new(), /*exact*/ true)
    }

    /// An operation may have changed the filesystem without identifying any
    /// committed text change. An empty list is not proof of no mutation.
    pub fn unknown() -> Self {
        Self::new(Vec::new(), /*exact*/ false)
    }

    pub fn changes(&self) -> &[AppliedPatchChange] {
        &self.changes
    }

    pub fn unattempted(hunks: &[Hunk], cwd: &PathUri) -> Self {
        Self { manifest: manifest::PatchManifest::new(hunks, cwd), ..Self::empty() }
    }

    pub fn rejected(hunks: &[Hunk], cwd: &PathUri, error: &ApplyPatchError) -> Self {
        let mut delta = Self::unattempted(hunks, cwd);
        delta.manifest.reject(error);
        delta
    }

    pub fn manifest(&self) -> Vec<PatchManifestEntry> { self.manifest.snapshot() }

    /// The captured continuity URI, never a guessed spelling or a fresh lookup.
    pub fn endpoint_uri(&self, path: &std::path::Path) -> Option<PathUri> {
        self.endpoint_identities.get(path).and_then(|identity| PathUri::parse(identity).ok())
    }

    fn endpoint_path(&self, path: &std::path::Path) -> PathBuf {
        self.endpoint_uri(path).map_or_else(|| path.to_path_buf(), |uri| uri.to_path_buf())
    }

    /// Continuity paths only. Original spellings and executor URIs remain in
    /// `changes()` for display, recovery and mutation authority.
    pub fn endpoint_change(&self, change: &AppliedPatchChange) -> AppliedPatchChange {
        let mut result = change.clone();
        if let Some(uri) = self.endpoint_uri(&change.path) {
            result.path = uri.to_path_buf();
            result.path_uri = uri;
        }
        if let AppliedPatchFileChange::Update { move_path: Some(path), .. } = &mut result.change {
            *path = self.endpoint_path(path);
            result.move_path_uri = change.move_path_uri.as_ref().map(|uri| {
                self.endpoint_uri(&uri.to_path_buf()).unwrap_or_else(|| uri.clone())
            });
        }
        result
    }

    pub fn retained_endpoint_bytes(&self) -> usize {
        self.endpoint_identities.iter().map(|(path, identity)| path.as_os_str().len().saturating_add(identity.len())).fold(0usize, usize::saturating_add)
    }

    pub fn preimage_modes(&self) -> &HashMap<PathBuf, String> {
        &self.preimage_modes
    }

    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    pub fn is_exact(&self) -> bool {
        self.exact
    }

    /// Restoration can leave a displaced file even when every requested path
    /// returned to its preimage. Such a receipt is not safe to replay.
    pub fn has_cleanup(&self) -> bool {
        self.manifest.cleanup().next().is_some()
    }

    pub fn has_no_effects(&self) -> bool {
        self.is_empty() && self.is_exact() && !self.has_cleanup()
    }

    /// Recovery guidance for a failed or cancelled operation, including any
    /// earlier attempts whose changes have been appended to this delta.
    pub fn failure_summary(&self) -> String {
        if self.has_no_effects() {
            return String::new();
        }
        let mut summary = String::new();
        if !self.is_empty() {
            summary.push_str("Patch failed after applying these changes:\n");
        }
        for cleanup in self.manifest.cleanup() {
            let _ = writeln!(summary, "Cleanup required at {}: {}", cleanup.retained_path, cleanup.message);
        }
        for applied in self.changes() {
            let path = applied.path.display();
            match &applied.change {
                AppliedPatchFileChange::Add { .. } => {
                    let _ = writeln!(summary, "A {path}");
                }
                AppliedPatchFileChange::Delete { .. } => {
                    let _ = writeln!(summary, "D {path}");
                }
                AppliedPatchFileChange::Update { move_path, .. } => {
                    if let Some(destination) = move_path {
                        let _ = writeln!(summary, "M {path} -> {}", destination.display());
                    } else {
                        let _ = writeln!(summary, "M {path}");
                    }
                }
            }
        }
        if !self.is_exact() {
            summary.push_str("Additional filesystem changes may not be listed.\n");
        }
        if self.has_cleanup() {
            summary.push_str("Resolve the retained cleanup before any further writes; do not replay the patch.\n");
        } else {
            summary.push_str("Inspect the current files before retrying the remaining changes; do not retry the whole patch.\n");
        }
        summary
    }

    /// Appends a later committed prefix while preserving the aggregate exactness.
    pub fn append(&mut self, other: Self) {
        for (path, mode) in other.preimage_modes {
            self.preimage_modes.entry(path).or_insert(mode);
        }
        for (path, identity) in other.endpoint_identities {
            if self.endpoint_identities.get(&path).is_some_and(|old| old != &identity) {
                self.exact = false;
            }
            self.endpoint_identities.insert(path, identity);
        }
        self.changes.extend(other.changes);
        self.manifest.append(other.manifest);
        self.exact &= other.exact;
    }
}

impl Default for AppliedPatchDelta {
    fn default() -> Self {
        Self::empty()
    }
}

/// A committed file change, preserved in the order it was applied.
#[derive(Clone, Debug, PartialEq)]
pub struct AppliedPatchChange {
    pub path: PathBuf,
    pub change: AppliedPatchFileChange,
    /// Exact replacement bytes accepted by the mutation owner, never a reread.
    /// None for deletions and a move whose destination was already identical.
    pub write_receipt: Option<AppliedPatchWriteReceipt>,
    // The public paths are legacy presentation values, not executor authority.
    path_uri: PathUri,
    move_path_uri: Option<PathUri>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AppliedPatchWriteReceipt {
    pub sha256: String,
    pub bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication: Option<(String, String)>,
}

/// Per-location effects, not a replacement for the operation (e.g. a rename).
/// Absent text means no file. Delta exactness still governs unknown effects.
#[derive(Clone, Copy)]
pub struct AppliedPatchEndpoint<'a> {
    pub path: &'a std::path::Path,
    /// Do not infer an executor URI from a display path on an inexact move.
    pub uri: Option<&'a PathUri>,
    pub before: Option<&'a str>,
    pub after: Option<&'a str>,
}

pub struct AppliedPatchEndpoints<'a> {
    pub source: AppliedPatchEndpoint<'a>,
    pub destination: Option<AppliedPatchEndpoint<'a>>,
}

impl<'a> AppliedPatchEndpoints<'a> {
    /// Source first for lineage. Reverse within a move for publication order.
    pub fn source_first(self) -> impl DoubleEndedIterator<Item = AppliedPatchEndpoint<'a>> {
        std::iter::once(self.source).chain(self.destination)
    }
}

impl AppliedPatchChange {
    pub fn path_uri(&self) -> &PathUri { &self.path_uri }
    pub fn move_path_uri(&self) -> Option<&PathUri> { self.move_path_uri.as_ref() }

    pub fn endpoints(&self) -> AppliedPatchEndpoints<'_> {
        let (before, after, destination) = match &self.change {
            AppliedPatchFileChange::Add { content, overwritten_content } => {
                (overwritten_content.as_deref(), Some(content.as_str()), None)
            }
            AppliedPatchFileChange::Delete { content } => (Some(content.as_str()), None, None),
            AppliedPatchFileChange::Update {
                move_path, old_content, new_content, overwritten_move_content,
            } => {
                let destination = move_path.as_deref().map(|path| AppliedPatchEndpoint {
                    path,
                    uri: self.move_path_uri(),
                    before: overwritten_move_content.as_deref(),
                    after: Some(new_content),
                });
                let after = destination.is_none().then_some(new_content.as_str());
                (Some(old_content.as_str()), after, destination)
            }
        };
        AppliedPatchEndpoints {
            source: AppliedPatchEndpoint {
                path: &self.path,
                uri: Some(self.path_uri()),
                before,
                after,
            },
            destination,
        }
    }

    /// Bind retry exclusion to operation semantics and bytes, not path alone.
    pub fn matches_hunk(&self, hunk: &Hunk, cwd: &PathUri) -> bool {
        if hunk.resolve_path(cwd).ok().as_ref() != Some(&self.path_uri) { return false; }
        match (hunk, &self.change) {
            (Hunk::AddFile { contents, .. }, AppliedPatchFileChange::Add { content, overwritten_content: None }) => contents == content,
            (Hunk::DeleteFile { .. }, AppliedPatchFileChange::Delete { .. }) => true,
            (Hunk::UpdateFile { chunks, .. }, AppliedPatchFileChange::Update { old_content, new_content, .. }) => {
                hunk.resolve_move_path(cwd).ok() == Some(self.move_path_uri.clone())
                    && new_contents_from_chunks(&self.path_uri, old_content, chunks, None).ok().as_ref() == Some(new_content)
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum AppliedPatchFileChange {
    Add {
        content: String,
        overwritten_content: Option<String>,
    },
    Delete {
        content: String,
    },
    Update {
        move_path: Option<PathBuf>,
        old_content: String,
        overwritten_move_content: Option<String>,
        new_content: String,
    },
}

/// Execute the verified destructive preimages, rather than selecting a newer
/// delete/destination baseline when approval or scheduling took time.
pub async fn apply_verified_patch_with_cancellation(
    action: &ApplyPatchAction,
    stdout: &mut impl std::io::Write,
    stderr: &mut impl std::io::Write,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<AppliedPatchDelta, ApplyPatchFailure> {
    apply_checked_patch_with_cancellation(action, stdout, stderr, fs, sandbox, is_cancelled, None).await
}

pub async fn apply_checked_patch_with_cancellation(
    action: &ApplyPatchAction,
    stdout: &mut impl std::io::Write,
    stderr: &mut impl std::io::Write,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    policy: Option<PublicationPolicy>,
) -> Result<AppliedPatchDelta, ApplyPatchFailure> {
    check_patch_cancelled(is_cancelled).map_err(ApplyPatchFailure::without_delta)?;
    if action.prepared_request_sha256 != prepared_request_sha256(&action.patch, &action.cwd) {
        return Err(ApplyPatchFailure::without_delta(ApplyPatchError::ComputeReplacements(
            "patch input or working directory changed after verification; verify a fresh patch".into(),
        )));
    }
    apply_hunks_with_verified_action(
        &action.prepared_hunks, &action.prepared_guards, &action.cwd,
        stdout, stderr, fs, sandbox, is_cancelled, action, policy,
    ).await
}

#[derive(Clone, Debug, PartialEq)]
struct AppliedPatch {
    original_contents: Arc<str>,
    new_contents: Arc<str>,
}

fn check_patch_cancelled(is_cancelled: &(dyn Fn() -> bool + Sync)) -> Result<(), ApplyPatchError> {
    if is_cancelled() {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Patch application cancelled before the next operation").into());
    }
    Ok(())
}

/// Intended result of a file update for apply_patch.
#[derive(Debug, Eq, PartialEq)]
pub struct ApplyPatchFileUpdate {
    unified_diff: String,
    content: Arc<str>,
}

fn large_approval_diff(before: &str, after: &str) -> bool {
    before.len().saturating_add(after.len()) >= 256 * 1024
}

/// Render the one-line-context preview for approval, not committed-line diagnostics.
pub fn approval_diff(before: &str, after: &str) -> String {
    let mut config = TextDiff::configure();
    if large_approval_diff(before, after) {
        // Bound search, not formatting: a timeout produces a coarser but
        // complete edit script retaining every displaced and new byte.
        config.timeout(std::time::Duration::from_millis(100));
    }
    config.diff_lines(before, after).unified_diff().context_radius(1).to_string()
}

impl AppliedPatch {
    /// Renders an already derived update without reading its source again.
    async fn into_file_update(self) -> std::result::Result<ApplyPatchFileUpdate, ApplyPatchError> {
        // Small previews retain their existing algorithm and avoid a worker
        // handoff. Large comparisons must not monopolize an async polling
        // thread or multiply CPU/memory pressure across concurrent patches.
        static RENDER_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        if !large_approval_diff(&self.original_contents, &self.new_contents) {
            return Ok(self.render_file_update());
        }
        let permit = RENDER_SLOTS.acquire().await.map_err(|error| {
            ApplyPatchError::ComputeReplacements(format!("patch preview unavailable: {error}"))
        })?;
        tokio::task::spawn_blocking(move || {
            // Cancellation of the waiter must not free a CPU slot while its
            // read-only renderer is still running. No filesystem work is done
            // here; all source identity checks and mutation stay with callers.
            let _permit = permit;
            self.render_file_update()
        })
        .await
        .map_err(|error| {
            ApplyPatchError::ComputeReplacements(format!("patch preview failed: {error}"))
        })
    }

    fn render_file_update(self) -> ApplyPatchFileUpdate {
        ApplyPatchFileUpdate {
            unified_diff: approval_diff(&self.original_contents, &self.new_contents),
            content: self.new_contents,
        }
    }
}

fn print_summary_header(out: &mut impl std::io::Write) -> std::io::Result<()> {
    writeln!(out, "Success. Updated the following files:")
}

fn print_update(
    out: &mut impl std::io::Write,
    path: &std::path::Path,
    destination: Option<&std::path::Path>,
) -> std::io::Result<()> {
    match destination {
        Some(dest) => writeln!(out, "M {} -> {}", path.display(), dest.display()),
        None => writeln!(out, "M {}", path.display()),
    }
}
