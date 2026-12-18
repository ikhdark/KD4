//! Conditional executor mutations, retained originals and ownership-checked rollback.
use std::io;

use anyhow::Context;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileSystemSandboxContext;
use codex_utils_path_uri::PathUri;
use sha2::Digest;
use sha2::Sha256;
use thiserror::Error;

use super::CreatedParentJournal;
use super::RetainedDeletions;
use crate::AppliedPatchChange;
use crate::AppliedPatchDelta;
use crate::AppliedPatchFileChange;
use crate::AppliedPatchWriteReceipt;
use crate::manifest;
use crate::preflight::endpoints;

/// Undo only bytes still owned by this patch. Do not overwrite an intervening
/// edit or guess at originals that could not be captured as text.
pub(super) async fn rollback_committed_changes(
    delta: &mut AppliedPatchDelta,
    retained_deletions: &mut RetainedDeletions,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
    recovery_path: Option<&PathUri>,
) -> Vec<String> {
    let mut errors = Vec::new();
    let mut recovering_endpoints = std::collections::HashSet::new();
    let capture_recovering = |path: &PathUri, endpoints: &mut std::collections::HashSet<String>| {
        delta.endpoint_identities.get(&path.to_path_buf()).is_some_and(|identity| {
            endpoints.insert(identity.clone());
            true
        })
    };
    // A recovery result normally comes from an endpoint already bound just
    // before publication. If its identity is missing, no alias is safe to guess.
    let mut recovery_identity_unknown = recovery_path
        .is_some_and(|path| !capture_recovering(path, &mut recovering_endpoints));
    // Split moves into their actual writes so a partially restored move still
    // has an exact delta (e.g. source restored, destination remains installed).
    delta.changes = std::mem::take(&mut delta.changes)
        .into_iter()
        .flat_map(|applied| {
            match (applied.change, applied.move_path_uri) {
                (
                    AppliedPatchFileChange::Update {
                        move_path: Some(destination),
                        old_content,
                        overwritten_move_content,
                        new_content,
                    },
                    Some(destination_uri),
                ) => vec![
                    AppliedPatchChange {
                        path: destination,
                        path_uri: destination_uri,
                        move_path_uri: None,
                        write_receipt: applied.write_receipt,
                        change: AppliedPatchFileChange::Add {
                            content: new_content,
                            overwritten_content: overwritten_move_content,
                        },
                    },
                    AppliedPatchChange {
                        path: applied.path,
                        path_uri: applied.path_uri,
                        move_path_uri: None,
                        write_receipt: None,
                        change: AppliedPatchFileChange::Delete {
                            content: old_content,
                        },
                    },
                ],
                // Committed moves record their destination URI. Without it the
                // destination cannot be restored exactly: keep the move whole and
                // report the delta as inexact instead of guessing a location.
                (
                    change @ AppliedPatchFileChange::Update {
                        move_path: Some(_), ..
                    },
                    None,
                ) => {
                    delta.exact = false;
                    vec![AppliedPatchChange {
                        path: applied.path,
                        path_uri: applied.path_uri,
                        move_path_uri: None,
                        write_receipt: applied.write_receipt,
                        change,
                    }]
                }
                (change, move_path_uri) => vec![AppliedPatchChange {
                    path: applied.path,
                    path_uri: applied.path_uri,
                    move_path_uri,
                    write_receipt: applied.write_receipt,
                    change,
                }],
            }
        })
        .collect();
    for index in (0..delta.changes.len()).rev() {
        let applied = &delta.changes[index];
        let path = &applied.path_uri;
        let on_recovering_endpoint = if recovering_endpoints.is_empty() {
            false
        } else {
            delta.endpoint_identities.get(&path.to_path_buf())
                .is_none_or(|identity| recovering_endpoints.contains(identity))
                || endpoints::mutation_continuity_identity(fs, path, sandbox)
                    .await
                    .map_or(true, |identity| recovering_endpoints.contains(&identity))
        };
        if recovery_path == Some(path) || recovery_identity_unknown || on_recovering_endpoint {
            // A failed suffix may have published these same bytes but left
            // displaced-object recovery unfinished. Equality cannot authorize
            // rolling that endpoint back as part of the earlier prefix.
            delta.exact = false;
            delta.manifest.uncertain(path);
            continue;
        }
        let (expected, original) = match &applied.change {
            AppliedPatchFileChange::Add {
                content,
                overwritten_content,
            } => (Some(content.as_str()), overwritten_content.as_deref()),
            AppliedPatchFileChange::Delete { content } => (None, Some(content.as_str())),
            // Only a move kept whole above remains unsplit. Its source no longer
            // holds this patch's bytes, so leave the recorded move untouched.
            AppliedPatchFileChange::Update {
                move_path: Some(_), ..
            } => continue,
            AppliedPatchFileChange::Update {
                old_content,
                new_content,
                ..
            } => (Some(new_content.as_str()), Some(old_content.as_str())),
        };
        let regular_or_absent = match fs.get_metadata(path, sandbox).await {
            Ok(metadata) => metadata.is_file && !metadata.is_symlink,
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        };
        if !regular_or_absent
            || !remove_failure_was_side_effect_free(path, expected, fs, sandbox).await
        {
            delta.exact = false;
            delta.manifest.uncertain(path);
            continue;
        }
        let retained = retained_deletions.get(path).and_then(|files| files.last());
        let restored = if retained.is_some() || matches!(applied.change, AppliedPatchFileChange::Delete { .. }) {
            if let Some((file, _)) = retained {
                conditional_mutation_with_retention(
                    fs, path, expected, original.map(|content| content.as_bytes().to_vec()),
                    codex_exec_server::FileMutationRetention::RestoreDeleted(file.clone()),
                    sandbox, &mut delta.exact, &mut delta.manifest,
                ).await.map(|(receipt, _)| receipt)
            } else {
                delta.exact = false;
                delta.manifest.uncertain(path);
                Err(anyhow::anyhow!("deleted object is unavailable; refusing byte-only recreation of {path}"))
            }
        } else {
            conditional_mutation(
                fs, path, expected, original.map(|content| content.as_bytes().to_vec()),
                sandbox, &mut delta.exact, &mut delta.manifest,
            ).await
        };
        match restored {
            Ok(_) => {
                if let Some(files) = retained_deletions.get_mut(path) { files.pop(); }
                delta.changes.remove(index);
            }
            Err(error) => {
                // Keep any actual displaced-object recovery locator visible
                // instead of discarding the rollback error behind the first failure.
                errors.push(format!("{error:#}"));
                if let Some(recovery) = error.downcast_ref::<PatchRecoveryRequired>() {
                    recovery_identity_unknown |=
                        !capture_recovering(&recovery.path, &mut recovering_endpoints);
                }
                reconcile_failed_mutation(&error, path, expected, fs, sandbox, &mut delta.exact, &mut delta.manifest).await;
            }
        }
    }
    for (path, files) in retained_deletions.iter() {
        for (file, _) in files {
        errors.push(format!("original object for {path} retained at {}; do not overwrite competing edits", file.path.display()));
        }
    }
    errors
}

pub(super) async fn retain_deletion(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    content: &str,
    sandbox: Option<&FileSystemSandboxContext>,
    delta: &mut AppliedPatchDelta,
    retained_deletions: &mut RetainedDeletions,
) -> anyhow::Result<()> {
    let (_, file) = conditional_mutation_with_retention(
        fs, path, Some(content), None, codex_exec_server::FileMutationRetention::RetainDeleted,
        sandbox, &mut delta.exact, &mut delta.manifest,
    ).await?;
    let Some(file) = file else {
        delta.exact = false;
        delta.manifest.uncertain(path);
        anyhow::bail!("executor did not retain the deleted object for {path}; refusing byte-only rollback");
    };
    retained_deletions.entry(path.clone()).or_default().push((file, content.to_owned()));
    Ok(())
}

async fn remove_failure_was_side_effect_free(
    path: &PathUri,
    expected_content: Option<&str>,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
) -> bool {
    match expected_content {
        Some(expected_content) => fs
            .read_file_text(path, sandbox)
            .await
            .is_ok_and(|content| content == expected_content),
        None => fs
            .get_metadata(path, sandbox)
            .await
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound),
    }
}

pub(super) async fn reconcile_failed_mutation(
    error: &anyhow::Error,
    path: &PathUri,
    expected: Option<&str>,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
    exact: &mut bool,
    manifest: &mut manifest::PatchManifest,
) {
    let unchanged = remove_failure_was_side_effect_free(path, expected, fs, sandbox).await;
    *exact &= unchanged;
    if unchanged && !error.is::<PatchRecoveryRequired>() {
        manifest.confirm_no_write(path, expected);
    }
}

pub(super) struct PatchWriteState<'a> {
    pub(super) delta: &'a mut AppliedPatchDelta,
    pub(super) retained_deletions: &'a mut RetainedDeletions,
    pub(super) created_parents: &'a mut CreatedParentJournal,
}

pub(super) async fn write_file_with_missing_parent_retry(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    expected: Option<&str>,
    contents: Vec<u8>,
    retention: codex_exec_server::FileMutationRetention,
    sandbox: Option<&FileSystemSandboxContext>,
    state: PatchWriteState<'_>,
) -> anyhow::Result<Option<AppliedPatchWriteReceipt>> {
    let PatchWriteState { delta, retained_deletions, created_parents } = state;
    let AppliedPatchDelta { exact, manifest, .. } = delta;
    match conditional_mutation_with_retention(fs, path, expected, Some(contents.clone()), retention.clone(), sandbox, exact, manifest).await {
        Ok((receipt, file)) => {
            if let (Some(file), Some(content)) = (file, expected) {
                retained_deletions.entry(path.clone()).or_default().push((file, content.to_owned()));
            }
            Ok(receipt)
        }
        Err(err)
            if err
                .downcast_ref::<io::Error>()
                .is_some_and(|err| err.kind() == io::ErrorKind::NotFound) =>
        {
            if created_parents.prepared_before_publication {
                return Err(err).with_context(|| format!(
                    "Patch destination {path} became unavailable after parent preparation; refusing to acquire additional remote custody during file publication"
                ));
            }
            if let Some(parent) = path.parent() {
                let lease = fs.create_patch_parents(&parent, sandbox).await.with_context(|| {
                    format!(
                        "Failed to create parent directories for {}",
                        path.inferred_native_path_string()
                    )
                })?;
                if let Some(lease) = lease {
                    created_parents.leases.push((parent, lease));
                }
            }
            conditional_mutation_with_retention(fs, path, expected, Some(contents), retention, sandbox, exact, manifest)
                .await
                .map(|(receipt, file)| {
                    if let (Some(file), Some(content)) = (file, expected) {
                        retained_deletions.entry(path.clone()).or_default().push((file, content.to_owned()));
                    }
                    receipt
                })
                .with_context(|| {
                    format!(
                        "Failed to write file {}",
                        path.inferred_native_path_string()
                    )
                })
        }
        Err(err) => Err(err).with_context(|| {
            format!(
                "Failed to write file {}",
                path.inferred_native_path_string()
            )
        }),
    }
}

#[derive(Debug, Error)]
#[error(
    "mutation requires recovery: {message}. Actual displaced file retained at {retained_path}; do not retry or restore over a competing writer"
)]
pub(super) struct PatchRecoveryRequired {
    pub(super) path: PathUri,
    retained_path: String,
    message: String,
}

#[derive(Debug, Error)]
#[error("source changed at mutation boundary; refusing to replace/remove {path}")]
pub(super) struct PatchNoWriteConflict {
    path: PathUri,
}

async fn conditional_mutation(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    expected: Option<&str>,
    replacement: Option<Vec<u8>>,
    sandbox: Option<&FileSystemSandboxContext>,
    exact: &mut bool,
    manifest: &mut manifest::PatchManifest,
) -> anyhow::Result<Option<AppliedPatchWriteReceipt>> {
    conditional_mutation_with_retention(fs, path, expected, replacement, codex_exec_server::FileMutationRetention::None, sandbox, exact, manifest)
        .await.map(|(receipt, _)| receipt)
}

#[expect(clippy::too_many_arguments, reason = "Mutation settlement retains executor, sandbox and manifest ownership")]
pub(super) async fn conditional_mutation_with_retention(
    fs: &dyn ExecutorFileSystem,
    path: &PathUri,
    expected: Option<&str>,
    replacement: Option<Vec<u8>>,
    retention: codex_exec_server::FileMutationRetention,
    sandbox: Option<&FileSystemSandboxContext>,
    exact: &mut bool,
    manifest: &mut manifest::PatchManifest,
) -> anyhow::Result<(Option<AppliedPatchWriteReceipt>, Option<codex_exec_server::RetainedFile>)> {
    use codex_exec_server::FileMutationOutcome;
    // Hash the actual raw write buffer, including BOM/encoding and terminators.
    // Publish it only on Committed; no subsequent path read can certify this write.
    let receipt = replacement.as_ref().map(|bytes| AppliedPatchWriteReceipt {
        sha256: hex::encode(Sha256::digest(bytes)),
        bytes: bytes.len(),
    });
    let outcome = match fs
        .mutate_file_if_matches_with_retention(
            path,
            expected.map(|text| text.as_bytes().to_vec()),
            replacement,
            retention,
            sandbox,
        )
        .await {
            Ok(outcome) => outcome,
            Err(error) => {
                manifest.uncertain(path);
                return Err(error.into());
            }
        };
    manifest.record(path, expected, receipt.as_ref(), &outcome);
    match outcome {
        FileMutationOutcome::Committed | FileMutationOutcome::CommittedCleanupRequired { .. } => {
            Ok((receipt, None))
        }
        FileMutationOutcome::CommittedRetained { file } => Ok((receipt, Some(file))),
        FileMutationOutcome::Unchanged => Ok((None, None)),
        FileMutationOutcome::Conflict => Err(PatchNoWriteConflict { path: path.clone() }.into()),
        FileMutationOutcome::RecoveryRequired {
            retained_path,
            message,
        } => {
            *exact = false;
            Err(PatchRecoveryRequired {
                path: path.clone(),
                retained_path: retained_path.display().to_string(),
                message,
            }
            .into())
        }
    }
}
