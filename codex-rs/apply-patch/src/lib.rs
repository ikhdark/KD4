mod counted_replace;
mod edit;
mod execution;
mod json_edit;
mod manifest;
mod parser;
mod placeholder;
mod preflight;
mod provenance;
mod seek_sequence;
mod source_hash;
mod streaming_parser;
mod transaction;
mod unique_anchor;

use std::collections::HashMap;
use std::fmt;
use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;

use anyhow::Result;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileSystemSandboxContext;
use codex_utils_path_uri::PathUri;
use codex_utils_path_uri::PathUriParseError;
use edit::mismatch::PATCH_MISMATCH_MAX_BYTES;
use edit::mismatch::PATCH_MISMATCH_MAX_LINES;
use edit::new_contents_from_chunks;
use execution::apply_hunks_with_verified_action;
pub use parser::Hunk;
pub use parser::FileRevisionGuard;
pub use parser::ParseError;
pub use parser::UpdateFileChunk;
pub use parser::UpdateLineKind;
pub use parser::parse_patch;
use preflight::MAX_CONFLICT_BYTES;
use preflight::PreflightConflicts;
pub use preflight::verify_apply_patch_args;
use serde::Serialize;
pub use source_hash::SourceHashRef;
use sha2::Digest;
use sha2::Sha256;
use similar::TextDiff;
use thiserror::Error;
use std::sync::Arc;

pub use provenance::change_ownership_hints;
pub use provenance::compact_change_ownership_hints;
pub use provenance::invalidate_change_ownership_hints;
pub use provenance::record_change_provenance;
pub use manifest::PatchByteIdentity;
pub use manifest::PatchFileOutcome;
pub use manifest::PatchManifestEntry;

// Keep the original tracing target when reporting abandoned parent cleanup.
const PATCH_LOG_TARGET: &str = module_path!();

#[derive(Debug, Error, PartialEq)]
pub enum ApplyPatchError {
    #[error(transparent)]
    ParseError(#[from] ParseError),
    #[error(transparent)]
    IoError(#[from] IoError),
    /// Error that occurs while computing replacements when applying patch chunks
    #[error("{0}")]
    ComputeReplacements(String),
    /// A revision guard no longer matches. Retry receipts replay the same
    /// guards, so only a fresh reconciled patch can recover.
    #[error("{0}")]
    RevisionGuardMismatch(String),
    /// Preflight found several independent conflicts against one source
    /// snapshot. `report` is the same aggregated text a `ComputeReplacements`
    /// failure carried before, so model-facing output is unchanged; the typed
    /// mismatches are retained alongside it so a retry receipt can still name
    /// the observed source instead of forcing a separate re-read.
    #[error("{report}")]
    MultiplePatchConflicts {
        report: String,
        mismatches: Vec<PatchContextMismatch>,
        revision_guard_mismatch: bool,
    },
    /// Generic preflight failures retain endpoint attribution without changing
    /// their validation classification or implying that a write was attempted.
    #[error("{error}")]
    PreflightRejected {
        #[source]
        error: Box<ApplyPatchError>,
        rejected: Vec<PreflightEndpointFailure>,
    },
    /// A patch chunk did not match, with bounded context from the exact source
    /// snapshot observed by the confined patch runtime when safely available.
    #[error(transparent)]
    PatchContextMismatch(#[from] PatchContextMismatch),
    /// A patch path could not be resolved as a path URI.
    #[error(transparent)]
    PathUri(#[from] PathUriParseError),
}

#[derive(Debug, PartialEq)]
pub struct PreflightEndpointFailure {
    pub hunk_index: usize,
    pub destination: bool,
    pub observed: Option<PatchByteIdentity>,
}

impl ApplyPatchError {
    pub fn primary_error(&self) -> &Self {
        match self {
            Self::PreflightRejected { error, .. } => error.primary_error(),
            _ => self,
        }
    }

    /// A retry of the retained patch cannot succeed without reconciling its source revision.
    pub fn is_revision_guard_mismatch(&self) -> bool {
        match self.primary_error() {
            Self::RevisionGuardMismatch(_) => true,
            Self::MultiplePatchConflicts { revision_guard_mismatch, .. } => *revision_guard_mismatch,
            Self::PatchContextMismatch(mismatch) => mismatch.kind == PatchContextMismatchKind::StaleRange,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchContextMismatchKind {
    ContextNotFound,
    ExpectedLinesNotFound,
    AmbiguousMatch,
    IndentationMismatch,
    RemovedLineMismatch,
    MalformedRange,
    RangeOutOfBounds,
    RangeOrderMismatch,
    StaleRange,
    RangeOldLinesMismatch,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PatchCandidateLocation {
    pub line_start: usize,
    pub line_end: usize,
    pub advisory_only: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PatchContextMismatch {
    pub kind: PatchContextMismatchKind,
    pub hunk_ordinal: usize,
    pub chunk_ordinal: usize,
    pub canonical_path: String,
    pub current_content_sha256: String,
    /// Zero when no safe diagnostic excerpt is available.
    pub current_line_start: usize,
    pub current_line_end: usize,
    pub current_excerpt: String,
    pub expected_excerpt: String,
    /// The codex-range hash as supplied: a lowercase hex prefix (at least 12
    /// characters) or the full hash, never the revision identity.
    pub expected_source_sha256: Option<String>,
    pub candidate_locations: Vec<PatchCandidateLocation>,
    pub message: String,
    /// The earlier hunk for the same file whose in-memory result this hunk
    /// edits; the current lines and hash then describe that result.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edits_result_of_hunk: Option<usize>,
}

impl fmt::Display for PatchContextMismatch {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.expected_excerpt.is_empty() {
            writeln!(formatter, "Expected excerpt (bounded):\n{}", self.expected_excerpt)?;
        }
        if let Some(hash) = &self.expected_source_sha256 {
            writeln!(formatter, "Expected source sha256: {hash}")?;
        }
        if !self.candidate_locations.is_empty() {
            writeln!(formatter, "Nearby candidate locations (advisory only; no guessed application): {}",
                self.candidate_locations.iter().map(|candidate|
                    format!("{}-{}", candidate.line_start, candidate.line_end))
                    .collect::<Vec<_>>().join(", "))?;
        }
        if self.current_line_start == 0 {
            return write!(
                formatter,
                "PatchContextMismatch: {}\nFile: {}\nHunk {}, chunk {} (sha256: {}). Current excerpt unavailable; read the target region before retrying.",
                self.message,
                self.canonical_path,
                self.hunk_ordinal,
                self.chunk_ordinal,
                self.current_content_sha256
            );
        }
        write!(
            formatter,
            "PatchContextMismatch: {}\nFile: {}\nHunk {}, chunk {}. Current lines {}-{} (sha256: {}):\n{}",
            self.message,
            self.canonical_path,
            self.hunk_ordinal,
            self.chunk_ordinal,
            self.current_line_start,
            self.current_line_end,
            self.current_content_sha256,
            self.current_excerpt,
        )
    }
}

impl std::error::Error for PatchContextMismatch {}

impl From<std::io::Error> for ApplyPatchError {
    fn from(err: std::io::Error) -> Self {
        ApplyPatchError::IoError(IoError {
            context: "I/O error".to_string(),
            source: err,
        })
    }
}

impl From<&std::io::Error> for ApplyPatchError {
    fn from(err: &std::io::Error) -> Self {
        ApplyPatchError::IoError(IoError {
            context: "I/O error".to_string(),
            source: std::io::Error::new(err.kind(), err.to_string()),
        })
    }
}

#[derive(Debug, Error)]
#[error("{context}: {source}")]
pub struct IoError {
    context: String,
    #[source]
    source: std::io::Error,
}

impl PartialEq for IoError {
    fn eq(&self, other: &Self) -> bool {
        self.context == other.context && self.source.to_string() == other.source.to_string()
    }
}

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

impl ApplyPatchAction {
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// Returns the changes that would be made by applying the patch.
    pub fn changes(&self) -> &HashMap<PathUri, ApplyPatchFileChange> {
        &self.changes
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

    fn endpoint_path(&self, path: &std::path::Path) -> PathBuf {
        self.endpoint_identities.get(path)
            .and_then(|identity| PathUri::parse(identity).ok())
            .map_or_else(|| path.to_path_buf(), |uri| uri.to_path_buf())
    }

    /// Continuity paths only. Original spellings and executor URIs remain in
    /// `changes()` for display, recovery and mutation authority.
    pub fn endpoint_change(&self, change: &AppliedPatchChange) -> AppliedPatchChange {
        let mut result = change.clone();
        result.path_uri = self.endpoint_identities.get(&change.path)
            .and_then(|identity| PathUri::parse(identity).ok()).unwrap_or_else(|| change.path_uri.clone());
        result.path = self.endpoint_path(&change.path);
        if let AppliedPatchFileChange::Update { move_path: Some(path), .. } = &mut result.change {
            *path = self.endpoint_path(path);
            result.move_path_uri = change.move_path_uri.as_ref().map(|uri| {
                self.endpoint_identities.get(&uri.to_path_buf()).and_then(|identity| PathUri::parse(identity).ok())
                    .unwrap_or_else(|| uri.clone())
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

    /// Recovery guidance for a failed or cancelled operation, including any
    /// earlier attempts whose changes have been appended to this delta.
    pub fn failure_summary(&self) -> String {
        if self.is_empty() && self.is_exact() {
            return String::new();
        }
        let mut summary = String::from("Patch failed after applying these changes:\n");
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
        summary.push_str(
            "Inspect the current files before retrying the remaining changes; do not retry the whole patch.\n",
        );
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
}

impl AppliedPatchChange {
    pub fn path_uri(&self) -> &PathUri { &self.path_uri }
    pub fn move_path_uri(&self) -> Option<&PathUri> { self.move_path_uri.as_ref() }

    /// Bind retry exclusion to operation semantics and bytes, not path alone.
    pub fn matches_hunk(&self, hunk: &Hunk, cwd: &PathUri) -> bool {
        if hunk.resolve_path(cwd).ok().as_ref() != Some(&self.path_uri) { return false; }
        match (hunk, &self.change) {
            (Hunk::AddFile { contents, .. }, AppliedPatchFileChange::Add { content, overwritten_content: None }) => contents == content,
            (Hunk::DeleteFile { .. }, AppliedPatchFileChange::Delete { .. }) => true,
            (Hunk::UpdateFile { move_path, chunks, .. }, AppliedPatchFileChange::Update { old_content, new_content, .. }) => {
                move_path.as_ref().map(|path| cwd.join(&path.to_string_lossy())).transpose().ok()
                    == Some(self.move_path_uri.clone())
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

/// A failed patch application together with the textual mutations that were
/// definitely committed before the failure was observed.
#[derive(Debug, Error)]
#[error("{error}")]
pub struct ApplyPatchFailure {
    #[source]
    error: ApplyPatchError,
    // Boxed so every `Result<AppliedPatchDelta, ApplyPatchFailure>` stays small.
    delta: Box<AppliedPatchDelta>,
}

impl ApplyPatchFailure {
    fn new(error: ApplyPatchError, delta: AppliedPatchDelta) -> Self {
        Self {
            error,
            delta: Box::new(delta),
        }
    }

    fn without_delta(error: ApplyPatchError) -> Self {
        Self::new(error, AppliedPatchDelta::empty())
    }

    pub fn delta(&self) -> &AppliedPatchDelta {
        &self.delta
    }

    pub fn into_parts(self) -> (ApplyPatchError, AppliedPatchDelta) {
        (self.error, *self.delta)
    }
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
    check_patch_cancelled(is_cancelled).map_err(ApplyPatchFailure::without_delta)?;
    if action.prepared_request_sha256 != prepared_request_sha256(&action.patch, &action.cwd) {
        return Err(ApplyPatchFailure::without_delta(ApplyPatchError::ComputeReplacements(
            "patch input or working directory changed after verification; verify a fresh patch".into(),
        )));
    }
    apply_hunks_with_verified_action(
        &action.prepared_hunks, &action.prepared_guards, &action.cwd,
        stdout, stderr, fs, sandbox, is_cancelled, action,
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



impl AppliedPatch {
    /// Renders an already derived update without reading its source again.
    async fn into_file_update(
        self,
        context: usize,
    ) -> std::result::Result<ApplyPatchFileUpdate, ApplyPatchError> {
        // Small previews retain their existing algorithm and avoid a worker
        // handoff. Large comparisons must not monopolize an async polling
        // thread or multiply CPU/memory pressure across concurrent patches.
        const OFFLOAD_BYTES: usize = 256 * 1024;
        static RENDER_SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
        if self
            .original_contents
            .len()
            .saturating_add(self.new_contents.len())
            < OFFLOAD_BYTES
        {
            return Ok(self.render_file_update(context, false));
        }
        let permit = RENDER_SLOTS.acquire().await.map_err(|error| {
            ApplyPatchError::ComputeReplacements(format!("patch preview unavailable: {error}"))
        })?;
        tokio::task::spawn_blocking(move || {
            // Cancellation of the waiter must not free a CPU slot while its
            // read-only renderer is still running. No filesystem work is done
            // here; all source identity checks and mutation stay with callers.
            let _permit = permit;
            self.render_file_update(context, true)
        })
        .await
        .map_err(|error| {
            ApplyPatchError::ComputeReplacements(format!("patch preview failed: {error}"))
        })
    }

    fn render_file_update(self, context: usize, bounded: bool) -> ApplyPatchFileUpdate {
        let mut config = TextDiff::configure();
        if bounded {
            // Bounds search, not formatting: similar falls back to a coarser
            // complete edit script, retaining every old/new byte for approval.
            // Authoritative inserted-line diagnostics do not use this preview.
            config.timeout(std::time::Duration::from_millis(100));
        }
        let unified_diff = config
            .diff_lines(self.original_contents.as_ref(), self.new_contents.as_ref())
            .unified_diff()
            .context_radius(context)
            .to_string();
        ApplyPatchFileUpdate {
            unified_diff,
            content: self.new_contents,
        }
    }
}

/// Print the summary of changes in git-style format.
/// Write a summary of changes to the given writer.
pub fn print_summary(hunks: &[Hunk], out: &mut impl std::io::Write) -> std::io::Result<()> {
    writeln!(out, "Success. Updated the following files:")?;
    for hunk in hunks {
        match hunk {
            Hunk::AddFile { path, .. } => writeln!(out, "A {}", path.display())?,
            Hunk::DeleteFile { path } => writeln!(out, "D {}", path.display())?,
            Hunk::UpdateFile {
                path, move_path, ..
            } => {
                if let Some(destination) = move_path {
                    writeln!(out, "M {} -> {}", path.display(), destination.display())?;
                } else {
                    writeln!(out, "M {}", path.display())?;
                }
            }
        }
    }
    Ok(())
}
