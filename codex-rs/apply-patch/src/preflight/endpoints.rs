//! Resolve mutation aliases and continuity identities for verification, leases and publication.
use std::collections::HashMap;

use codex_exec_server::ExecutorFileSystem;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;

use crate::ApplyPatchError;
use crate::Hunk;
use crate::IoError;
use crate::ParseError;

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
