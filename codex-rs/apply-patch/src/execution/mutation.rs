//! Conditional executor mutations, retained originals and ownership-checked rollback.
use std::io;

use anyhow::Context;
use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileMutationRetention;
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
    bound: bool,
) -> Vec<String> {
    let mut errors = Vec::new();
    // Every inverse on a physical endpoint depends on the entire later
    // suffix having been reversed. Equal bytes (A → B → A → C) do not prove
    // that the next retained object still belongs to this inverse.
    let mut quarantined = std::collections::HashSet::new();
    let mut unknown_endpoint = false;
    if let Some(path) = recovery_path {
        if let Some(identity) = delta.endpoint_identities.get(&path.to_path_buf()) {
            quarantined.insert(identity.as_str());
        } else {
            unknown_endpoint = true;
        }
    }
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
                ) => {
                    let mut parts = Vec::with_capacity(2);
                    // Identical bytes at an occupied destination committed
                    // only a source deletion, not an owned destination write.
                    if let Some(receipt) = applied.write_receipt {
                        parts.push(AppliedPatchChange {
                            path: destination,
                            path_uri: destination_uri,
                            move_path_uri: None,
                            write_receipt: Some(receipt),
                            change: AppliedPatchFileChange::Add {
                                content: new_content,
                                overwritten_content: overwritten_move_content,
                            },
                        });
                    }
                    parts.push(AppliedPatchChange {
                        path: applied.path,
                        path_uri: applied.path_uri,
                        move_path_uri: None,
                        write_receipt: None,
                        change: AppliedPatchFileChange::Delete {
                            content: old_content,
                        },
                    });
                    parts
                }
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
        let identity = delta.endpoint_identities.get(&applied.path);
        unknown_endpoint |= identity.is_none();
        let Some(identity) = identity.filter(|_| !unknown_endpoint) else {
            delta.exact = false;
            delta.manifest.uncertain(path);
            continue;
        };
        // Quarantine first. Only a confirmed inverse can release its
        // predecessor, including when the next spelling is a different alias.
        if !quarantined.insert(identity.as_str()) {
            continue;
        }
        if !fs.uses_host_native_paths()
            && endpoints::mutation_continuity_identity(fs, path, sandbox)
                .await.as_deref().ok() != Some(identity.as_str())
        {
            delta.exact = false;
            delta.manifest.uncertain(path);
            errors.push(format!("rollback endpoint changed or unavailable for {path}"));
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
        let endpoint = if bound || fs.uses_host_native_paths() {
            let Some(endpoint) = delta.endpoint_uri(&applied.path) else {
                delta.exact = false;
                delta.manifest.uncertain(path);
                continue;
            };
            Some(endpoint)
        } else {
            None
        };
        // Compare under the native pin, not with a second bounded read:
        // the committed postimage can exceed the executor snapshot limit.
        // Other backends still have to prove a non-link entry or absence.
        if !fs.uses_host_native_paths()
            && match fs.get_metadata(path, sandbox).await {
                Ok(metadata) => !metadata.is_file || metadata.is_symlink,
                Err(error) => error.kind() != io::ErrorKind::NotFound,
            }
        {
            delta.exact = false;
            delta.manifest.uncertain(path);
            continue;
        }
        let object = applied.write_receipt.as_ref()
            .and_then(|receipt| receipt.publication.as_ref())
            .filter(|(endpoint, _)| endpoint == identity)
            .map(|(_, object)| object.clone());
        if fs.uses_host_native_paths() && expected.is_some() && object.is_none() {
            delta.exact = false;
            delta.manifest.uncertain(path);
            errors.push(format!("rollback publication identity unavailable for {path}"));
            continue;
        }
        let retained = retained_deletions.get(path).and_then(|files| files.last());
        let restored = if retained.is_some() || matches!(applied.change, AppliedPatchFileChange::Delete { .. }) {
            if let Some((file, _)) = retained {
                conditional_mutation_with_retention(
                    fs, path, expected, original.map(|content| content.as_bytes().to_vec()),
                    match &endpoint {
                        Some(endpoint) => FileMutationRetention::GuardedRollback { endpoint: endpoint.clone(), object, original: Some(file.clone()) },
                        None => FileMutationRetention::RestoreDeleted(file.clone()),
                    },
                    sandbox, &mut delta.exact, &mut delta.manifest,
                ).await.map(|(receipt, _)| receipt)
            } else {
                delta.exact = false;
                delta.manifest.uncertain(path);
                Err(anyhow::anyhow!("deleted object is unavailable; refusing byte-only recreation of {path}"))
            }
        } else {
            conditional_mutation_with_retention(
                fs, path, expected, original.map(|content| content.as_bytes().to_vec()),
                match &endpoint {
                    Some(endpoint) => FileMutationRetention::GuardedRollback { endpoint: endpoint.clone(), object, original: None },
                    None => FileMutationRetention::None,
                },
                sandbox, &mut delta.exact, &mut delta.manifest,
            ).await.map(|(receipt, _)| receipt)
        };
        match restored {
            Ok(_) => {
                quarantined.remove(identity.as_str());
                if let Some(files) = retained_deletions.get_mut(path) { files.pop(); }
                delta.changes.remove(index);
            }
            Err(error) => {
                // Keep any actual displaced-object recovery locator visible
                // instead of discarding the rollback error behind the first failure.
                errors.push(format!("{error:#}"));
                if fs.uses_host_native_paths() && expected.is_some() {
                    // Equal bytes cannot reconcile a lost publication identity.
                    delta.exact = false;
                    delta.manifest.uncertain(path);
                } else {
                    reconcile_failed_mutation(&error, path, expected, endpoint.as_ref(), fs, sandbox, &mut delta.exact, &mut delta.manifest).await;
                }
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
    retention: FileMutationRetention,
    sandbox: Option<&FileSystemSandboxContext>,
    delta: &mut AppliedPatchDelta,
    retained_deletions: &mut RetainedDeletions,
) -> anyhow::Result<()> {
    let (_, file) = conditional_mutation_with_retention(
        fs, path, Some(content), None, retention,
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
    endpoint: Option<&PathUri>,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
) -> bool {
    match expected_content {
        Some(expected_content) => endpoints::read_text(fs, path, endpoint, sandbox)
            .await
            .is_ok_and(|content| content == expected_content),
        None => fs
            .get_metadata(path, sandbox)
            .await
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound),
    }
}

#[expect(clippy::too_many_arguments, reason = "Reconciliation checks the same binding, executor and delta as publication")]
pub(super) async fn reconcile_failed_mutation(
    error: &anyhow::Error,
    path: &PathUri,
    expected: Option<&str>,
    endpoint: Option<&PathUri>,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
    exact: &mut bool,
    manifest: &mut manifest::PatchManifest,
) {
    let unchanged = remove_failure_was_side_effect_free(path, expected, endpoint, fs, sandbox).await;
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

pub(super) fn write_context(path: &PathUri) -> String {
    format!("Failed to write file {}", path.inferred_native_path_string())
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
    let first = conditional_mutation_with_retention(
        fs, path, expected, Some(contents.clone()), retention.clone(), sandbox, exact, manifest,
    ).await;
    let result = match first {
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
                let lease = fs.create_patch_parents(&parent, sandbox).await.map_err(|error| {
                    if matches!(retention, codex_exec_server::FileMutationRetention::GuardedPublish(_))
                        && codex_exec_server::is_guarded_path_mismatch(&error)
                    {
                        manifest.confirm_no_write(path, expected);
                        anyhow::Error::new(PatchNoWriteConflict { path: path.clone() })
                            .context(endpoints::stale_endpoint(path))
                    } else {
                        anyhow::Error::from(error)
                    }
                }).with_context(|| {
                    format!(
                        "Failed to create parent directories for {}",
                        path.inferred_native_path_string()
                    )
                })?;
                if let Some(lease) = lease {
                    created_parents.leases.push((parent, lease));
                }
            }
            if !fs.uses_host_native_paths() {
                let current = endpoints::mutation_continuity_identity(fs, path, sandbox).await?;
                anyhow::ensure!(
                    delta.endpoint_identities.get(&path.to_path_buf()) == Some(&current),
                    "patch destination changed during parent creation: {path}"
                );
            }
            conditional_mutation_with_retention(fs, path, expected, Some(contents), retention, sandbox, exact, manifest)
                .await
        }
        result => result,
    };
    let (receipt, file) = result.with_context(|| write_context(path))?;
    if let (Some(file), Some(content)) = (file, expected) {
        retained_deletions.entry(path.clone()).or_default().push((file, content.to_owned()));
    }
    Ok(receipt)
}

#[derive(Debug, Error)]
#[error(
    "mutation requires recovery: {message}. Recovery file retained at {retained_path}; do not retry or restore over a competing writer"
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
        publication: None,
    });
    let guarded = matches!(retention, FileMutationRetention::GuardedPublish(_) | FileMutationRetention::GuardedObject { .. });
    let no_change_requested = expected.map(str::as_bytes) == replacement.as_deref();
    // Keep the requested spelling for the manifest, but restore the exact
    // opened name, even for a deleted leaf or a retargeted final symlink.
    let rollback_endpoint = match &retention {
        FileMutationRetention::GuardedRollback { endpoint, .. } => Some(endpoint.clone()),
        _ => None,
    };
    let outcome = match fs
        .mutate_file_if_matches_with_retention(
            rollback_endpoint.as_ref().unwrap_or(path),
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
    if matches!(outcome, FileMutationOutcome::Unchanged) && !no_change_requested {
        manifest.uncertain(path);
        anyhow::bail!("executor did not confirm the requested mutation at {path}");
    }
    manifest.record(path, expected, receipt.as_ref(), &outcome);
    match outcome {
        FileMutationOutcome::Committed | FileMutationOutcome::CommittedCleanupRequired { .. } => {
            Ok((receipt, None))
        }
        FileMutationOutcome::CommittedObject { endpoint, object, original } => {
            let receipt = receipt.map(|mut receipt| {
                receipt.publication = Some((endpoint.to_string(), object));
                receipt
            });
            Ok((receipt, original))
        }
        FileMutationOutcome::CommittedRetained { file } => Ok((receipt, Some(file))),
        FileMutationOutcome::Unchanged => Ok((None, None)),
        FileMutationOutcome::Conflict => {
            let conflict = anyhow::Error::new(PatchNoWriteConflict { path: path.clone() });
            Err(if guarded {
                conflict.context(endpoints::stale_endpoint(path))
            } else {
                conflict
            })
        }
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
