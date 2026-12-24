//! Revalidate the prepared read set and publish hunks in order, recording each committed change.
use std::collections::HashMap;
use std::collections::HashSet;
use std::io;

use anyhow::Context;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileMutationRetention;
use codex_exec_server::FileMetadata;
use codex_exec_server::FileSystemSandboxContext;
use codex_utils_path_uri::PathUri;

use super::CreatedParentJournal;
use super::RetainedDeletions;
use super::mutation::PatchNoWriteConflict;
use super::mutation::PatchWriteState;
use super::mutation::conditional_mutation_with_retention;
use super::mutation::reconcile_failed_mutation;
use super::mutation::retain_deletion;
use super::mutation::write_context;
use super::mutation::write_file_with_missing_parent_retry;
use crate::AppliedPatch;
use crate::AppliedPatchChange;
use crate::AppliedPatchDelta;
use crate::AppliedPatchFileChange;
use crate::FileRevisionGuard;
use crate::Hunk;
use crate::check_patch_cancelled;
use crate::preflight::capture_destination_preimages_interruptible;
use crate::preflight::endpoints;
use crate::preflight::validate_prepared_guards;
use crate::preflight::validate_revision_guards_interruptible;

/// Apply the hunks to the filesystem, recording committed changes in the delta.
/// Returns an error if the patch could not be applied.
#[expect(
    clippy::too_many_arguments,
    reason = "Patch application threads filesystem, sandbox, prepared state, and cancellation"
)]
pub(super) async fn apply_hunks_to_files(
    hunks: &[Hunk],
    revision_guards: &[FileRevisionGuard],
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
    delta: &mut AppliedPatchDelta,
    retained_deletions: &mut RetainedDeletions,
    created_parents: &mut CreatedParentJournal,
    mut prepared: Vec<Option<AppliedPatch>>,
    destinations: &HashMap<PathUri, Option<String>>,
    approved: &endpoints::MutationEndpoints,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> anyhow::Result<()> {
    check_patch_cancelled(is_cancelled)?;
    let endpoints::MutationEndpoints { previous_updates, bound, .. } = approved;

    let guarded = !bound.is_empty();
    validate_prepared_guards(revision_guards, approved, cwd, hunks, &prepared, destinations, is_cancelled)?;
    endpoints::verify_revision(
        capture_destination_preimages_interruptible(hunks, bound, cwd, fs, sandbox, is_cancelled, Some(&prepared)).await? == *destinations,
        guarded, || "patch destination changed during preparation; no files were changed".into(),
    )?;

    // Verify the complete read set before the first write. Local endpoint leases
    // exclude participating patch processes through rollback. Per-file checks
    // detect observed external edits, not CAS against nonparticipating writers.
    // I/O failures still report the exact committed delta.
    for (index, hunk) in hunks.iter().enumerate() {
        check_patch_cancelled(is_cancelled)?;
        let Some(previous) = &prepared[index] else {
            continue;
        };
        let path = hunk.resolve_path(cwd)?;
        // A repeated update edits its predecessor's result, which exists only
        // in memory until the predecessor is written.
        let previous_update = previous_updates.get(index).copied().flatten();
        let source = match previous_update {
            Some(previous_update) => {
                let update = prepared[previous_update].as_ref().ok_or_else(|| unprepared_update(&path))?;
                update.new_contents.clone()
            }
            None => endpoints::read_text(fs, &path, bound.get(&path), sandbox).await?.into(),
        };
        verify_prepared_source(&path, previous, &source, guarded)?;
    }

    // Recheck read-only dependencies and absence as well as mutation sources.
    // Guard endpoints share the existing leases through publication/rollback.
    validate_revision_guards_interruptible(revision_guards, bound, cwd, fs, sandbox, is_cancelled).await?;
    approved.revalidate(fs, sandbox, is_cancelled).await?;

    // Obtain remote parent custody before any hunk is published. A capacity
    // refusal unwinds only directory leases, never a committed file prefix.
    created_parents.prepare_remote(hunks, cwd, destinations, fs, sandbox, is_cancelled).await?;

    // A failed write may truncate its destination, but failures such as Windows
    // sharing violations leave it unchanged. Reconcile the known source before
    // discarding the exact committed prefix; never infer no mutation from the
    // error kind alone.
    macro_rules! try_write {
        ($result:expr, $path:expr, $before:expr) => {
            match $result {
                Ok(value) => value,
                Err(error) => {
                    if !error.is::<PatchNoWriteConflict>() {
                        reconcile_failed_mutation(&error, $path, $before, bound.get($path), fs, sandbox, &mut delta.exact, &mut delta.manifest).await;
                    }
                    return Err(anyhow::Error::from(error));
                }
            }
        };
    }
    let mut materialized = HashSet::new();

    // Keep executor URIs for recovery; legacy paths are only for diff/event consumers.
    for (hunk_index, hunk) in hunks.iter().enumerate() {
        if is_cancelled() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "Patch application cancelled before the next hunk",
            )
            .into());
        }
        let path_uri = hunk.resolve_path(cwd)?;
        delta.manifest.begin_hunk(hunk_index);
        let endpoint = bound.get(&path_uri);
        // Guarded sources must not take an advisory metadata path that
        // discards an observed conflict. On Windows a regular file is 100644.
        if endpoint.is_none() && let Some(mode) = preimage_mode(&path_uri, fs).await {
            delta.preimage_modes.entry(path_uri.to_path_buf()).or_insert(mode);
        }
        let identity = &approved.publication_endpoint(fs, &path_uri, sandbox, &materialized).await?;
        let parent_leases = created_parents.leases.len();
        bind_endpoint(delta, &path_uri, identity)?;
        match hunk {
            Hunk::AddFile { contents, .. } => {
                let overwritten_content = destinations.get(&path_uri)
                    .context("addition destination was not prepared")?.clone();
                anyhow::ensure!(
                    overwritten_content.is_none(),
                    "Add File is create-only; {} already exists. Use Update File with a current codex-range source hash for a whole-file replacement.",
                    path_uri.inferred_native_path_string(),
                );
                let write_receipt = try_write!(
                    write_file_with_missing_parent_retry(
                        fs,
                        &path_uri,
                        overwritten_content.as_deref(),
                        contents.clone().into_bytes(),
                        publication_retention(fs, endpoint, approved.objects.get(&path_uri), identity, FileMutationRetention::None),
                        sandbox,
                        PatchWriteState { delta, retained_deletions, created_parents },
                    )
                    .await,
                    &path_uri,
                    overwritten_content.as_deref()
                );
                if created_parents.leases.len() > parent_leases {
                    approved.record_created_parents(&path_uri, identity, &mut materialized);
                }
                if let Some(mode) = preimage_mode(&path_uri, fs).await {
                    delta.preimage_modes.entry(path_uri.to_path_buf()).or_insert(mode);
                }
                delta.changes.push(AppliedPatchChange {
                    path: path_uri.to_path_buf(),
                    path_uri,
                    move_path_uri: None,
                    write_receipt,
                    change: AppliedPatchFileChange::Add {
                        content: contents.clone(),
                        overwritten_content,
                    },
                });
            }
            Hunk::DeleteFile { .. } => {
                let delete_context = || format!(
                    "Failed to delete file {}",
                    path_uri.inferred_native_path_string()
                );
                if guarded {
                    require_regular_source(&path_uri, fs, sandbox).await?;
                    delta.preimage_modes.entry(path_uri.to_path_buf()).or_insert_with(|| "100644".into());
                } else {
                    let metadata = ensure_not_directory(&path_uri, fs, sandbox).await.with_context(delete_context)?;
                    delta.exact &= metadata.is_file && !metadata.is_symlink;
                }
                let deleted_content = endpoints::read_text(fs, &path_uri, endpoint, sandbox).await?;
                endpoints::verify_revision(
                    prepared[hunk_index].as_ref()
                        .is_some_and(|source| source.original_contents.as_ref() == deleted_content),
                    guarded, || format!("source changed after patch preparation; refusing to delete {}",
                        path_uri.inferred_native_path_string()),
                )?;
                try_write!(
                    retain_deletion(
                        fs, &path_uri, &deleted_content,
                        publication_retention(fs, endpoint, approved.objects.get(&path_uri), identity, FileMutationRetention::RetainDeleted),
                        sandbox, delta, retained_deletions,
                    )
                        .await
                        .with_context(delete_context),
                    &path_uri,
                    Some(&deleted_content)
                );
                delta.changes.push(AppliedPatchChange {
                    path: path_uri.to_path_buf(),
                    path_uri,
                    move_path_uri: None,
                    write_receipt: None,
                    change: AppliedPatchFileChange::Delete {
                        content: deleted_content,
                    },
                });
            }
            Hunk::UpdateFile { .. } => {
                if guarded {
                    require_regular_source(&path_uri, fs, sandbox).await?;
                    delta.preimage_modes.entry(path_uri.to_path_buf()).or_insert_with(|| "100644".into());
                } else {
                    note_existing_path_delta_support(&path_uri, fs, sandbox, &mut delta.exact).await;
                }
                let update = prepared[hunk_index].take().ok_or_else(|| unprepared_update(&path_uri))?;
                let source = endpoints::read_text(fs, &path_uri, endpoint, sandbox).await?;
                verify_prepared_source(&path_uri, &update, &source, guarded)?;
                drop(source);
                let AppliedPatch {
                    original_contents,
                    new_contents,
                } = update;
                if let Some(dest_uri) = hunk.resolve_move_path(cwd)? {
                    if let Some(mode) = preimage_mode(&dest_uri, fs).await {
                        delta.preimage_modes.entry(dest_uri.to_path_buf()).or_insert(mode);
                    }
                    let destination_identity = approved.publication_endpoint(fs, &dest_uri, sandbox, &materialized).await?;
                    bind_endpoint(delta, &dest_uri, &destination_identity)?;
                    approved.publication_endpoint(fs, &path_uri, sandbox, &materialized).await?;
                    note_existing_path_delta_support(&dest_uri, fs, sandbox, &mut delta.exact).await;
                    let overwritten_move_content = destinations.get(&dest_uri)
                        .context("move destination was not prepared")?.clone();
                    let write_receipt = try_write!(
                        write_file_with_missing_parent_retry(
                            fs,
                            &dest_uri,
                            overwritten_move_content.as_deref(),
                            new_contents.as_bytes().to_vec(),
                            if fs.uses_host_native_paths() {
                                FileMutationRetention::PatchPublish {
                                    endpoint: destination_identity.clone(),
                                    copy_source_security: overwritten_move_content.is_none().then(|| {
                                        (path_uri.clone(), identity.clone(), original_contents.as_bytes().to_vec())
                                    }),
                                }
                            } else if overwritten_move_content.is_none() {
                                FileMutationRetention::CopySourceSecurity {
                                    source: path_uri.clone(),
                                    expected: original_contents.as_bytes().to_vec(),
                                }
                            } else {
                                FileMutationRetention::RetainReplaced
                            },
                            sandbox,
                            PatchWriteState { delta, retained_deletions, created_parents },
                        )
                        .await,
                        &dest_uri,
                        overwritten_move_content.as_deref()
                    );
                    if created_parents.leases.len() > parent_leases {
                        approved.record_created_parents(&dest_uri, &destination_identity, &mut materialized);
                    }
                    if let Some(mode) = preimage_mode(&dest_uri, fs).await {
                        delta.preimage_modes.entry(dest_uri.to_path_buf()).or_insert(mode);
                    }
                    let dest_write_change_index = delta.changes.len();
                    if write_receipt.is_some() {
                        delta.changes.push(AppliedPatchChange {
                            path: dest_uri.to_path_buf(),
                            path_uri: dest_uri.clone(),
                            move_path_uri: None,
                            write_receipt: write_receipt.clone(),
                            change: AppliedPatchFileChange::Add {
                                content: new_contents.to_string(),
                                overwritten_content: overwritten_move_content.clone(),
                            },
                        });
                    }
                    if is_cancelled() {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "Patch application cancelled after move destination publication",
                        )
                        .into());
                    }
                    let remove_context = || format!(
                        "Failed to remove original {}",
                        path_uri.inferred_native_path_string()
                    );
                    ensure_not_directory(&path_uri, fs, sandbox)
                        .await
                        .with_context(remove_context)?;
                    approved.publication_endpoint(fs, &path_uri, sandbox, &materialized).await?;
                    anyhow::ensure!(
                        fs.read_file_text(&path_uri, sandbox).await? == original_contents.as_ref(),
                        "move source changed during destination publication; refusing to remove {}",
                        path_uri.inferred_native_path_string()
                    );
                    // Even an unchanged destination must still hold the move's
                    // postimage before we retire the only other copy.
                    anyhow::ensure!(
                        approved.publication_endpoint(fs, &dest_uri, sandbox, &materialized).await? == destination_identity
                            && move_postimage_matches(fs, &dest_uri, &destination_identity, &new_contents, sandbox).await?,
                        "move destination changed during publication; refusing to remove {}",
                        path_uri.inferred_native_path_string()
                    );
                    check_patch_cancelled(is_cancelled)?;
                    try_write!(
                        retain_deletion(
                            fs, &path_uri, &original_contents,
                            publication_retention(fs, None, None, identity, FileMutationRetention::RetainDeleted),
                            sandbox, delta, retained_deletions,
                        )
                            .await
                            .with_context(remove_context),
                        &path_uri,
                        Some(&original_contents)
                    );
                    let moved = AppliedPatchChange {
                        path: path_uri.to_path_buf(),
                        path_uri,
                        move_path_uri: Some(dest_uri.clone()),
                        write_receipt,
                        change: AppliedPatchFileChange::Update {
                            move_path: Some(dest_uri.to_path_buf()),
                            old_content: original_contents.to_string(),
                            overwritten_move_content,
                            new_content: new_contents.to_string(),
                        },
                    };
                    if dest_write_change_index < delta.changes.len() {
                        delta.changes[dest_write_change_index] = moved;
                    } else {
                        delta.changes.push(moved);
                    }
                } else {
                    // An update requires the source to remain present; unlike add/move,
                    // it must not recreate a parent removed after the source read.
                    let (write_receipt, retained) = try_write!(
                        conditional_mutation_with_retention(
                            fs,
                            &path_uri,
                            Some(&original_contents),
                            Some(new_contents.as_bytes().to_vec()),
                            publication_retention(fs, endpoint, approved.objects.get(&path_uri), identity, FileMutationRetention::RetainReplaced),
                            sandbox,
                            &mut delta.exact,
                            &mut delta.manifest,
                        )
                        .await
                        .with_context(|| write_context(&path_uri)),
                        &path_uri,
                        Some(original_contents.as_ref())
                    );
                    if write_receipt.is_none() {
                        delta.manifest.finish_hunk();
                        continue;
                    }
                    if let Some(file) = retained {
                        retained_deletions.entry(path_uri.clone()).or_default().push((file, original_contents.to_string()));
                    }
                    delta.changes.push(AppliedPatchChange {
                        path: path_uri.to_path_buf(),
                        path_uri,
                        move_path_uri: None,
                        write_receipt,
                        change: AppliedPatchFileChange::Update {
                            move_path: None,
                            old_content: original_contents.to_string(),
                            overwritten_move_content: None,
                            new_content: new_contents.to_string(),
                        },
                    });
                }
            }
        }
        delta.manifest.finish_hunk();
    }
    Ok(())
}

async fn move_postimage_matches(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    endpoint: &PathUri,
    expected: &str,
    sandbox: Option<&FileSystemSandboxContext>,
) -> io::Result<bool> {
    // The published bytes can exceed the ordinary read_file limit. Bound
    // acquisition by the actual postimage and check the opened native name.
    if fs.uses_host_native_paths() {
        return Ok(matches!(
            fs.read_file_bounded_no_follow(path, expected.len(), sandbox).await?,
            Some((bytes, Some(opened))) if bytes == expected.as_bytes()
                && PathUri::from_host_native_path(&opened).as_ref().ok() == Some(endpoint)
        ));
    }
    let metadata = fs.get_metadata(path, sandbox).await?;
    if !metadata.is_file || metadata.is_symlink {
        return Ok(false);
    }
    let bytes = fs.read_file_bounded(path, expected.len(), sandbox).await?;
    let metadata = fs.get_metadata(path, sandbox).await?;
    Ok(metadata.is_file && !metadata.is_symlink
        && bytes.as_deref() == Some(expected.as_bytes())
        && fs.canonicalize(path, sandbox).await?.eq(endpoint))
}

fn bind_endpoint(
    delta: &mut AppliedPatchDelta,
    path: &PathUri,
    identity: &PathUri,
) -> anyhow::Result<()> {
    // The legacy delta index must never overwrite an earlier binding that
    // rollback still needs, even if two provider URIs render to one path.
    let recorded = delta.endpoint_identities.entry(path.to_path_buf())
        .or_insert_with(|| identity.to_string());
    if recorded.as_str() != identity.as_str() {
        return Err(endpoints::stale_endpoint(path).into());
    }
    delta.manifest.bind_endpoint(path, recorded);
    Ok(())
}

fn publication_retention(
    fs: &dyn ExecutorFileSystem,
    guard: Option<&PathUri>,
    object: Option<&String>,
    identity: &PathUri,
    remote: FileMutationRetention,
) -> FileMutationRetention {
    if let Some(guard) = guard {
        match object {
            Some(object) => FileMutationRetention::GuardedObject {
                endpoint: guard.clone(), object: object.clone(),
            },
            None => FileMutationRetention::GuardedPublish(guard.clone()),
        }
    } else if fs.uses_host_native_paths() {
        FileMutationRetention::PatchPublish {
            endpoint: identity.clone(),
            copy_source_security: None,
        }
    } else {
        remote
    }
}

fn unprepared_update(path: &PathUri) -> anyhow::Error {
    anyhow::anyhow!("update was not prepared before writes: {}", path.inferred_native_path_string())
}

fn verify_prepared_source(
    path: &PathUri, prepared: &AppliedPatch, source: &str, guarded: bool,
) -> anyhow::Result<()> {
    endpoints::verify_revision(source == prepared.original_contents.as_ref(), guarded, || format!(
        "source changed after verified edit-site preparation; refusing to reselect an update in {}",
        path.inferred_native_path_string()
    ))
}

async fn preimage_mode(path: &PathUri, fs: &dyn ExecutorFileSystem) -> Option<String> {
    if !fs.uses_host_native_paths() { return None; }
    let metadata = tokio::fs::symlink_metadata(path.to_abs_path().ok()?).await.ok()?;
    if !metadata.is_file() || metadata.file_type().is_symlink() { return None; }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 != 0 { return Some("100755".into()); }
    }
    Some("100644".into())
}

async fn require_regular_source(
    path: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
) -> anyhow::Result<()> {
    match fs.get_metadata(path, sandbox).await {
        Ok(metadata) if metadata.is_file && !metadata.is_symlink => Ok(()),
        Err(error) if !endpoints::is_path_conflict(&error) => Err(error.into()),
        _ => Err(endpoints::stale_endpoint(path).into()),
    }
}

async fn ensure_not_directory(
    path: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
) -> io::Result<FileMetadata> {
    let metadata = fs.get_metadata(path, sandbox).await?;
    if metadata.is_directory {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is a directory",
        ));
    }
    Ok(metadata)
}

async fn note_existing_path_delta_support(
    path: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
    exact: &mut bool,
) {
    match fs.get_metadata(path, sandbox).await {
        Ok(metadata) if metadata.is_file && !metadata.is_symlink => {}
        Ok(_) => *exact = false,
        Err(source) if source.kind() == io::ErrorKind::NotFound => {}
        Err(_) => *exact = false,
    }
}
