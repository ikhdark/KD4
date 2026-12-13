//! This module parses native patch bodies and verifies their filesystem endpoints.
//!
//! The model-facing Lark rules live in `tools/src/builtin_specs/apply_patch.lark`;
//! `tools/src/builtin_specs/apply_patch_spec.rs` supplies the start rule and optional environment header.
//! The body parser also accepts compatibility forms, including leading/trailing
//! whitespace around patch markers and a bare heredoc wrapper.
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use codex_exec_server::ExecutorFileSystem;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use codex_utils_path_uri::PathUriParseError;
use thiserror::Error;

use crate::AppliedPatch;
use crate::ApplyPatchAction;
use crate::ApplyPatchArgs;
use crate::ApplyPatchError;
use crate::ApplyPatchFileChange;
use crate::ApplyPatchFileUpdate;
use crate::IoError;
use crate::SourceHashRef;
use crate::streaming_parser::PatchParts;
use crate::streaming_parser::StreamingPatchParser;

pub(crate) const BEGIN_PATCH_MARKER: &str = "*** Begin Patch";
pub(crate) const END_PATCH_MARKER: &str = "*** End Patch";
pub(crate) const ADD_FILE_MARKER: &str = "*** Add File: ";
pub(crate) const DELETE_FILE_MARKER: &str = "*** Delete File: ";
pub(crate) const UPDATE_FILE_MARKER: &str = "*** Update File: ";
pub(crate) const MOVE_TO_MARKER: &str = "*** Move to: ";
pub(crate) const GUARD_FILE_MARKER: &str = "*** Guard File: ";
pub(crate) const EXPECT_MARKER: &str = "*** Expect: ";
pub(crate) const EOF_MARKER: &str = "*** End of File";
pub(crate) const CHANGE_CONTEXT_MARKER: &str = "@@ ";
pub(crate) const EMPTY_CHANGE_CONTEXT_MARKER: &str = "@@";

/// Shared bound for stdin, argument, and in-process patch inputs.
pub(crate) const MAX_PATCH_INPUT_BYTES: usize = 64 * 1024 * 1024;

pub(crate) fn patch_input_limit_error() -> ParseError {
    InvalidPatchError(format!(
        "PATCH input exceeds the {MAX_PATCH_INPUT_BYTES}-byte limit"
    ))
}

#[derive(Debug, PartialEq, Error, Clone)]
pub enum ParseError {
    #[error("invalid patch: {0}")]
    InvalidPatchError(String),
    #[error("invalid hunk at line {line_number}, {message}")]
    InvalidHunkError { message: String, line_number: usize },
}
use ParseError::*;

/// A patch-wide precondition on raw file bytes, or on the path being absent.
/// `expected_sha256` may be a hash prefix; compare it only with `matches`.
#[derive(Debug, PartialEq, Clone)]
pub struct FileRevisionGuard {
    pub path: PathBuf,
    pub expected_sha256: Option<SourceHashRef>,
}

#[derive(Debug, PartialEq, Clone)]
#[allow(clippy::enum_variant_names)]
pub enum Hunk {
    AddFile {
        path: PathBuf,
        contents: String,
    },
    DeleteFile {
        path: PathBuf,
    },
    UpdateFile {
        path: PathBuf,
        move_path: Option<PathBuf>,

        /// Chunks should be in order, i.e. the `change_context` of one chunk
        /// should occur later in the file than the previous chunk.
        chunks: Vec<UpdateFileChunk>,
    },
}

impl Hunk {
    /// Whether this hunk carries an explicit exact-site guard.
    pub fn has_exact_anchor(&self) -> bool {
        matches!(self, Self::UpdateFile { chunks, .. }
            if chunks.iter().any(crate::unique_anchor::is_exact_chunk))
    }

    pub fn resolve_path(&self, cwd: &PathUri) -> Result<PathUri, PathUriParseError> {
        let path = match self {
            Hunk::UpdateFile { path, .. } => path,
            Hunk::AddFile { .. } | Hunk::DeleteFile { .. } => self.path(),
        };
        cwd.join(&path.to_string_lossy())
    }

    /// Returns the path affected by this hunk, using the move destination for rename hunks.
    pub fn path(&self) -> &Path {
        match self {
            Hunk::AddFile { path, .. } => path,
            Hunk::DeleteFile { path } => path,
            Hunk::UpdateFile {
                move_path: Some(path),
                ..
            } => path,
            Hunk::UpdateFile {
                path,
                move_path: None,
                ..
            } => path,
        }
    }
}

#[derive(Debug, Clone)]
pub struct UpdateFileChunk {
    /// A source line immediately preceding the chunk, or a revision-bound
    /// `codex-range`, `codex-replace`, `codex-json`, or `codex-anchor` descriptor,
    /// or a site-guarded `codex-anchor-exact` descriptor.
    /// A textual anchor is not a containing scope.
    pub change_context: Option<String>,

    /// A contiguous block of lines that should be replaced with `new_lines`.
    /// With a textual `change_context`, `old_lines` normally must immediately
    /// follow it; a unique exact anchor may cross up to eight blank lines.
    pub old_lines: Vec<String>,
    pub new_lines: Vec<String>,
    /// Original marker intent, retained because equal repeated lines can have
    /// different physical endings. Empty for legacy programmatic chunks.
    pub line_kinds: Vec<UpdateLineKind>,

    /// If set to true, `old_lines` must occur at the end of the source file.
    /// (Tolerance around trailing newlines should be encouraged.)
    pub is_end_of_file: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateLineKind { Context, BareBlank, Add, Remove }

// Preserve the existing logical-text equality contract. Marker provenance is
// used by application, not by callers comparing logical parser representations.
impl PartialEq for UpdateFileChunk {
    fn eq(&self, other: &Self) -> bool {
        self.change_context == other.change_context && self.old_lines == other.old_lines
            && self.new_lines == other.new_lines && self.is_end_of_file == other.is_end_of_file
    }
}

/// Parse the native patch body with its begin and end markers.
pub fn parse_patch(patch: &str) -> Result<ApplyPatchArgs, ParseError> {
    let (patch, (hunks, revision_guards)) = parse_patch_parts(patch)?;
    Ok(ApplyPatchArgs {
        hunks,
        revision_guards,
        patch: patch.to_owned(),
    })
}

/// Parse while keeping the normalized patch text borrowed.
fn parse_patch_parts(patch: &str) -> Result<(&str, PatchParts), ParseError> {
    if patch.len() > MAX_PATCH_INPUT_BYTES {
        return Err(patch_input_limit_error());
    }
    // Keep CRLF bytes intact: the streaming parser strips exactly one CR.
    let patch = patch.trim();
    let first = patch.split('\n').next();
    let last = patch.rsplit('\n').next();
    check_start_and_end_lines_strict(first.as_ref(), last.as_ref())?;
    let mut parser = StreamingPatchParser::default();
    parser.push_delta_in_place(patch)?;
    Ok((patch, parser.into_parts()?))
}

fn check_start_and_end_lines_strict(
    first_line: Option<&&str>,
    last_line: Option<&&str>,
) -> Result<(), ParseError> {
    let first_line = first_line.map(|line| line.trim());
    let last_line = last_line.map(|line| line.trim());

    match (first_line, last_line) {
        (Some(first), Some(last)) if first == BEGIN_PATCH_MARKER && last == END_PATCH_MARKER => {
            Ok(())
        }
        (Some(first), _) if first != BEGIN_PATCH_MARKER => Err(InvalidPatchError(String::from(
            "The first line of the patch must be '*** Begin Patch'",
        ))),
        _ => Err(InvalidPatchError(String::from(
            "The last line of the patch must be '*** End Patch'",
        ))),
    }
}

/// Verify a parsed patch against the selected filesystem and prepare its changes.
pub async fn verify_apply_patch_args(
    args: ApplyPatchArgs,
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
) -> Result<ApplyPatchAction, ApplyPatchError> {
    let ApplyPatchArgs {
        patch,
        hunks,
        revision_guards,
        ..
    } = args;
    let MutationEndpoints { previous_updates, mut conflicts, .. } =
        resolve_mutation_endpoints(&hunks, cwd, fs, sandbox, &|| false).await?;
    conflicts.record_guards(crate::validate_revision_guards(&revision_guards, cwd, fs, sandbox).await)?;
    // Preflight checks independent sources even if another endpoint collided.
    // A rejected plan can never yield a prepared action.
    let prepared = crate::preflight_hunks_interruptible(
        &hunks, &previous_updates, cwd, fs, sandbox, &|| false, None, conflicts,
    ).await?;
    let destination_preimages =
        crate::capture_destination_preimages(&hunks, cwd, fs, sandbox).await?;
    crate::validate_revision_guards(&revision_guards, cwd, fs, sandbox).await?;

    let mut changes = HashMap::new();
    let mut updates = HashMap::new();
    // Repeated updates of one file propose one change under the first hunk's
    // path, from the source it read to the last hunk's result.
    let roots = crate::update_roots(&previous_updates);
    let mut has_successor = vec![false; previous_updates.len()];
    for previous in previous_updates.into_iter().flatten() {
        has_successor[previous] = true;
    }
    for (index, (hunk, candidate)) in hunks.iter().zip(&prepared).enumerate() {
        let mut path = hunk.resolve_path(cwd)?;
        let change = match (hunk, candidate) {
            (Hunk::AddFile { contents, .. }, _) => ApplyPatchFileChange::Add { content: contents.clone() },
            (Hunk::DeleteFile { .. }, Some(prepared)) => ApplyPatchFileChange::Delete {
                content: prepared.original_contents.to_string(),
            },
            (Hunk::UpdateFile { move_path, .. }, Some(candidate)) => {
                if has_successor[index] {
                    continue;
                }
                let first = roots[index];
                let source = if first == index {
                    candidate
                } else {
                    path = hunks[first].resolve_path(cwd)?;
                    prepared[first].as_ref().ok_or_else(|| {
                        ApplyPatchError::ComputeReplacements(format!(
                            "patch preflight did not prepare {}",
                            path.inferred_native_path_string()
                        ))
                    })?
                };
                // Select the initial and final snapshots directly: the last
                // hunk's intermediate preimage is not part of the preview.
                let preview = AppliedPatch {
                    original_contents: source.original_contents.clone(),
                    new_contents: candidate.new_contents.clone(),
                };
                updates.insert(
                    path,
                    (
                        preview,
                        move_path
                            .as_ref()
                            .map(|path| cwd.join(&path.to_string_lossy()))
                            .transpose()?,
                    ),
                );
                continue;
            }
            (Hunk::DeleteFile { .. } | Hunk::UpdateFile { .. }, None) => {
                return Err(ApplyPatchError::ComputeReplacements(format!(
                    "patch preflight did not prepare {}",
                    path.inferred_native_path_string()
                )));
            }
        };
        changes.insert(path, change);
    }
    for (path, (prepared, move_path)) in updates {
        let ApplyPatchFileUpdate {
            unified_diff,
            content: new_content,
            ..
        } = prepared.into_file_update(/*context*/ 1).await?;
        changes.insert(
            path,
            ApplyPatchFileChange::Update {
                unified_diff,
                move_path,
                new_content,
            },
        );
    }
    Ok(ApplyPatchAction {
        changes,
        destination_preimages,
        prepared,
        prepared_hunks: hunks,
        prepared_guards: revision_guards,
        prepared_request_sha256: crate::prepared_request_sha256(&patch, cwd),
        patch,
        cwd: cwd.clone(),
    })
}

/// Only unguarded in-place chains can edit a predecessor's result. Every
/// consumer must reject conflicts before publishing any of these endpoints.
pub(crate) struct MutationEndpoints {
    pub(crate) previous_updates: Vec<Option<usize>>,
    pub(crate) resolved: HashMap<PathUri, String>,
    pub(crate) conflicts: crate::PreflightConflicts,
}

pub(crate) async fn resolve_mutation_endpoints(
    hunks: &[Hunk],
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<MutationEndpoints, ApplyPatchError> {
    let mut conflicts = crate::PreflightConflicts::default();
    let mut resolved: HashMap<PathUri, String> = HashMap::new();
    let mut mutation_endpoints = HashMap::new();
    let mut previous_updates = vec![None; hunks.len()];
    for (hunk_index, hunk) in hunks.iter().enumerate() {
        crate::check_patch_cancelled(is_cancelled)?;
        if hunk.has_exact_anchor()
            && (!fs.uses_host_native_paths()
                || matches!(hunk, Hunk::UpdateFile { move_path: Some(_), .. }))
        {
            return Err(ParseError::InvalidPatchError(
                "codex-anchor-exact requires an in-place update on a local filesystem with patch endpoint leases".into(),
            ).into());
        }
        let source_path = hunk.resolve_path(cwd)?;
        let move_path = match hunk {
            Hunk::UpdateFile {
                move_path: Some(move_path),
                ..
            } => Some(cwd.join(&move_path.to_string_lossy())?),
            _ => None,
        };
        let in_place = matches!(
            hunk,
            Hunk::UpdateFile {
                move_path: None,
                ..
            }
        );

        let snapshot_guarded = matches!(hunk, Hunk::UpdateFile { chunks, .. }
            if chunks.iter().any(|chunk| crate::unique_anchor::is_anchor_chunk(chunk)
                || chunk.change_context.as_deref()
                .is_some_and(|context| context.starts_with(crate::counted_replace::PREFIX))));
        for (position, path) in std::iter::once(source_path).chain(move_path).enumerate() {
            let destination = position != 0;
            crate::check_patch_cancelled(is_cancelled)?;
            let identity = match resolved.get(&path) {
                Some(identity) => identity.clone(),
                None => {
                    let identity = mutation_endpoint_identity(fs, &path, sandbox).await?;
                    resolved.insert(path.clone(), identity.clone());
                    identity
                }
            };
            if let Some((previous_path, previous_hunk, previous_in_place, previous_snapshot_guarded, previous_destination)) =
                mutation_endpoints.insert(identity, (path.clone(), hunk_index + 1, in_place, snapshot_guarded, destination))
            {
                // Literal and anchor edits bind to the starting file, not an
                // earlier hunk's result, including aliased endpoint spellings.
                if in_place && previous_in_place && !snapshot_guarded && !previous_snapshot_guarded {
                    previous_updates[hunk_index] = Some(previous_hunk - 1);
                    continue;
                }
                let same_move = if previous_hunk == hunk_index + 1 {
                    "move source and destination identify the same path; "
                } else {
                    ""
                };
                conflicts.push(ParseError::InvalidPatchError(format!(
                    "{same_move}path '{}' (hunk {}) is mutated more than once in the same patch; it identifies the same endpoint as '{}' (hunk {previous_hunk}). Combine edits into one Update File hunk, including edits to a move destination.",
                    path.inferred_native_path_string(),
                    hunk_index + 1,
                    previous_path.inferred_native_path_string(),
                )).into(), false);
                for (index, is_destination) in [(previous_hunk - 1, previous_destination), (hunk_index, destination)] {
                    conflicts.rejected.push(crate::PreflightEndpointFailure {
                        hunk_index: index, destination: is_destination, observed: None,
                    });
                }
                // A second mutation cannot assume either the original bytes or
                // its predecessor's output. A move destination collision alone
                // does not invalidate the independent move source.
                if !destination {
                    conflicts.blocked_sources.insert(hunk_index);
                }
            }
        }
    }

    Ok(MutationEndpoints { previous_updates, resolved, conflicts })
}

/// Resolve existing endpoints through links and resolve the closest existing
/// ancestor of prospective endpoints. This prevents differently-spelled paths
/// from bypassing the one-mutation-per-endpoint invariant.
pub(crate) async fn mutation_endpoint_identity(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
) -> Result<String, ApplyPatchError> {
    resolve_endpoint_identity(fs, path, sandbox, /*fold_prospective*/ true).await
}

/// Continuity identity a committed delta records for later operations, captured
/// before mutation like the guard identity. A prospective (missing) segment keeps
/// its requested spelling instead of the guard's conservative fold: creating it
/// publishes exactly that spelling (a case variant would have resolved), which is
/// the canonical spelling later operations on the created path resolve. The
/// one-mutation-per-endpoint guard and leases keep `mutation_endpoint_identity`.
pub(crate) async fn mutation_continuity_identity(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
) -> Result<String, ApplyPatchError> {
    resolve_endpoint_identity(fs, path, sandbox, /*fold_prospective*/ false).await
}

async fn resolve_endpoint_identity(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    sandbox: Option<&codex_exec_server::FileSystemSandboxContext>,
    fold_prospective: bool,
) -> Result<String, ApplyPatchError> {
    let mut candidate = path.clone();
    let mut missing_segments = Vec::new();
    let mut resolved = loop {
        match fs.canonicalize(&candidate, sandbox).await {
            Ok(resolved) => break resolved,
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
                // Canonicalization follows links. A present unresolved link is
                // not a prospective lexical endpoint: publication follows it.
                match fs.get_metadata(&candidate, sandbox).await {
                    Ok(metadata) if metadata.is_symlink => {
                        return Err(ApplyPatchError::IoError(IoError {
                            context: format!(
                                "Refusing unresolved symlink mutation endpoint {}",
                                path.inferred_native_path_string()
                            ),
                            source,
                        }));
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(source) => {
                        return Err(ApplyPatchError::IoError(IoError {
                            context: format!(
                                "Failed to inspect mutation endpoint {}",
                                path.inferred_native_path_string()
                            ),
                            source,
                        }));
                    }
                }
                let segment = candidate.basename().ok_or_else(|| {
                    ApplyPatchError::IoError(IoError {
                        context: format!(
                            "Failed to resolve mutation endpoint {}",
                            path.inferred_native_path_string()
                        ),
                        source: std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "no existing ancestor for mutation endpoint",
                        ),
                    })
                })?;
                missing_segments.push(segment);
                candidate = candidate.parent().ok_or_else(|| {
                    ApplyPatchError::IoError(IoError {
                        context: format!(
                            "Failed to resolve mutation endpoint {}",
                            path.inferred_native_path_string()
                        ),
                        source: std::io::Error::new(
                            std::io::ErrorKind::NotFound,
                            "no existing ancestor for mutation endpoint",
                        ),
                    })
                })?;
            }
            Err(source) => {
                return Err(ApplyPatchError::IoError(IoError {
                    context: format!(
                        "Failed to resolve mutation endpoint {}",
                        path.inferred_native_path_string()
                    ),
                    source,
                }));
            }
        }
    };

    let windows = fold_prospective
        && resolved.infer_path_convention() == Some(PathConvention::Windows);
    let sensitive = if windows && !missing_segments.is_empty() {
        fs.directory_case_sensitive(&resolved, sandbox)
            .await
            .ok()
            .flatten()
            == Some(true)
    } else {
        !windows
    };
    for (index, segment) in missing_segments.iter().rev().enumerate() {
        // Only the existing directory can prove its child-name policy. A
        // further missing directory has no observed policy yet; keep the
        // conservative duplicate-write guard there and for legacy providers.
        if windows && !(index == 0 && sensitive) {
            resolved = resolved.join(&segment.to_lowercase())?;
        } else {
            resolved = resolved.join(segment)?;
        }
    }

    // The selected provider supplied canonical spelling. Do not fold native
    // names or render opaque paths lossily to establish endpoint identity.
    Ok(resolved.to_string())
}
