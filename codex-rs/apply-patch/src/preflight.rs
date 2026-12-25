//! Prepare verified actions and recheck the same preconditions before publication.
mod conflict_report;
pub(super) mod endpoints;
mod hunks;
mod rebased_sites;
mod revision_guards;
mod rust_format;
mod text_worker;

use std::collections::HashMap;
use std::io;

use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileSystemSandboxContext;
use codex_utils_path_uri::PathUri;

use crate::AppliedPatch;
use crate::ApplyPatchAction;
use crate::ApplyPatchArgs;
use crate::ApplyPatchError;
use crate::ApplyPatchFileChange;
use crate::ApplyPatchFileUpdate;
use crate::Hunk;
use crate::IoError;
use crate::check_patch_cancelled;
use endpoints::MutationEndpoints;
use endpoints::resolve_mutation_endpoints;
pub(super) use hunks::preflight_hunks_interruptible;
pub(crate) use conflict_report::PreflightConflicts;
pub(crate) use rebased_sites::update_roots;
pub(super) use conflict_report::MAX_CONFLICT_BYTES;
pub(super) use conflict_report::finish_preflight;
pub(super) use rebased_sites::ensure_rebased_updates_keep_their_sites;
pub(super) use revision_guards::validate_prepared_guards;
pub(super) use revision_guards::validate_revision_guards_interruptible;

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
    let (endpoints, mut conflicts) =
        resolve_mutation_endpoints(&hunks, &revision_guards, cwd, fs, sandbox, &|| false).await?;
    let MutationEndpoints { previous_updates, bound, .. } = &endpoints;
    let validation = validate_revision_guards_interruptible(
        &revision_guards, bound, cwd, fs, sandbox, &|| false,
    ).await;
    if bound.is_empty() {
        conflicts.record_guards(validation)?;
    } else {
        validation?;
    }
    // Preflight checks independent sources even if another endpoint collided.
    // A rejected plan can never yield a prepared action.
    let prepared = preflight_hunks_interruptible(
        &hunks, previous_updates, cwd, fs, sandbox, &|| false, None, conflicts,
        bound,
    ).await?;
    let destination_preimages =
        capture_destination_preimages_interruptible(&hunks, bound, cwd, fs, sandbox, &|| false, Some(&prepared)).await?;
    validate_prepared_guards(
        &revision_guards, &endpoints, cwd, &hunks, &prepared, &destination_preimages, &|| false,
    )?;
    validate_revision_guards_interruptible(&revision_guards, bound, cwd, fs, sandbox, &|| false).await?;

    let mut changes = HashMap::new();
    let mut updates = HashMap::new();
    // Repeated updates of one file propose one change under the first hunk's
    // path, from the source it read to the last hunk's result.
    let roots = update_roots(previous_updates);
    let mut has_successor = vec![false; previous_updates.len()];
    for &previous in previous_updates.iter().flatten() {
        has_successor[previous] = true;
    }
    for (index, (hunk, candidate)) in hunks.iter().zip(&prepared).enumerate() {
        let mut path = hunk.resolve_path(cwd)?;
        let change = match (hunk, candidate) {
            (Hunk::AddFile { contents, .. }, _) => ApplyPatchFileChange::Add { content: contents.clone() },
            (Hunk::DeleteFile { .. }, Some(prepared)) => ApplyPatchFileChange::Delete {
                content: prepared.original_contents.to_string(),
            },
            (Hunk::UpdateFile { .. }, Some(candidate)) => {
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
                updates.insert(path, (preview, hunk.resolve_move_path(cwd)?));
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
        } = prepared.into_file_update().await?;
        changes.insert(
            path,
            ApplyPatchFileChange::Update {
                unified_diff,
                move_path,
                new_content,
            },
        );
    }
    endpoints.revalidate(fs, sandbox, &|| false).await?;
    Ok(ApplyPatchAction {
        changes,
        endpoints,
        destination_preimages,
        prepared,
        prepared_hunks: hunks,
        prepared_guards: revision_guards,
        prepared_request_sha256: crate::prepared_request_sha256(&patch, cwd),
        patch,
        cwd: cwd.clone(),
    })
}

/// Capture every publication endpoint before any write, including absence.
pub(super) async fn capture_destination_preimages_interruptible(
    hunks: &[Hunk],
    bound: &HashMap<PathUri, PathUri>,
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
    prepared: Option<&[Option<AppliedPatch>]>,
) -> Result<HashMap<PathUri, Option<String>>, ApplyPatchError> {
    let mut destinations = HashMap::new();
    let mut failures = PreflightConflicts::default();
    for (index, hunk) in hunks.iter().enumerate() {
        check_patch_cancelled(is_cancelled)?;
        let Some(path) = hunk.resolve_destination(cwd)? else {
            continue;
        };
        // Bound plans only have create destinations. Presence itself is a
        // conflict; reading the bytes could follow a newly installed link.
        if bound.contains_key(&path) {
            match fs.get_metadata(&path, sandbox).await {
                Ok(_) => return Err(endpoints::stale_endpoint(&path)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    destinations.insert(path, None);
                    continue;
                }
                Err(error) if endpoints::is_path_conflict(&error) => {
                    return Err(endpoints::stale_endpoint(&path));
                }
                Err(source) => return Err(ApplyPatchError::IoError(IoError {
                    context: format!("Failed to inspect patch destination {path}"), source,
                })),
            }
        }
        let content = match fs.read_file_text(&path, sandbox).await {
            Ok(content) => Some(content),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(source) => return Err(ApplyPatchError::IoError(IoError {
                context: format!("Failed to read patch destination {path}"), source,
            })),
        };
        // Validate both the original proposal and a candidate rebuilt
        // under the transaction, using the exact destination snapshot.
        let content = match (content, prepared.and_then(|items| items.get(index))) {
            (Some(before), Some(Some(update))) => Some(hunks::validate_move_destination(
                hunk, index, &path, before, update, is_cancelled, &mut failures,
            ).await?),
            (content, _) => content,
        };
        destinations.insert(path, content);
    }
    finish_preflight(failures)?;
    Ok(destinations)
}
