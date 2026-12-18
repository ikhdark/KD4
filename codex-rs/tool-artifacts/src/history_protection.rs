//! Verify and reconcile tool-history protection against on-disk evidence.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use codex_tools::CanonicalJsonIndex;
use codex_tools::CanonicalToolResultKind;

use crate::{
    ACTIVE_TOOL_HISTORY_PROTECTION_EXTENSION, ACTIVE_TOOL_HISTORY_PROTECTION_MARKER_BYTES,
    LogicalArtifactMetadata, ReadToolOutputError, ToolOutputArtifactId, artifact_residency_file,
    defer_artifact_sync, logical_metadata_path, logical_segment_path, raw_json_pointer_index,
    run_blocking_artifact_io, sync_parent_directory,
};
use crate::artifact_family::{
    active_tool_history_protection_path, artifact_is_protected_blocking, open_protection_marker,
    protection_marker_matches,
};
use crate::retention::index::{
    capture_retention_token, capture_retention_token_async, normalized_retention_path,
    note_completed_protection_reconciliation, publish_known_record, publish_known_remove,
    reject_stale_delta,
};
use crate::retention::listing::{
    artifact_retention_record_blocking, artifact_retention_record_with_bytes_blocking,
};
use crate::retention::locks::{
    record_retention_sweep_permit_failure, retention_sweep_admission_for_directory,
    retention_sweep_permit_blocking, retention_sweep_permit_for_directory,
};
use crate::retention::refresh::refresh_retention_thread_directory_blocking;
use crate::snapshot::authentication::{
    load_logical_metadata_with_snapshot, load_validated_logical_snapshot,
};

pub(super) fn create_new_protection_marker(marker: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(marker)?;
    if let Err(err) = file.write_all(contents).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(marker);
        return Err(err);
    }
    Ok(())
}


#[derive(Debug)]
pub(super) enum ArtifactVerificationError {
    Invalid(String),
    Unavailable(String),
}

impl ArtifactVerificationError {
    pub(super) fn message(self) -> String {
        match self {
            Self::Invalid(message) | Self::Unavailable(message) => message,
        }
    }

    fn read(error: ReadToolOutputError) -> Self {
        let message = format!("artifact is not retrievable: {}", error.for_model());
        if matches!(error, ReadToolOutputError::Expired | ReadToolOutputError::Corrupt(_)) {
            Self::Invalid(message)
        } else {
            Self::Unavailable(message)
        }
    }
}

pub(super) fn verify_tool_history_artifact_blocking(
    path: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
    expected_metadata: Option<&LogicalArtifactMetadata>,
) -> Result<File, ArtifactVerificationError> {
    let id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.parse::<ToolOutputArtifactId>().ok())
        .ok_or_else(|| {
            ArtifactVerificationError::Invalid("invalid tool-output artifact id".to_string())
        })?;
    let (mut metadata, snapshot, family_lease) =
        load_logical_metadata_with_snapshot(path, id).map_err(ArtifactVerificationError::read)?;
    if !metadata.capture_complete
        || !metadata.complete
        || metadata.canonical_bytes != expected_bytes
        || metadata.retained_bytes != expected_bytes
        || !metadata.unavailable_ranges.is_empty()
    {
        return Err(ArtifactVerificationError::Invalid(
            "artifact byte count does not match receipt metadata".to_string(),
        ));
    }
    if metadata.canonical_sha256 != expected_sha256
        || metadata
            .retained_sha256
            .as_deref()
            .is_some_and(|digest| digest != expected_sha256)
    {
        return Err(ArtifactVerificationError::Invalid(
            "artifact digest does not match receipt metadata".to_string(),
        ));
    }
    if let Some(expected_metadata) = expected_metadata {
        if let Some(bytes) = &snapshot {
            metadata.json_pointers = CanonicalJsonIndex::from_wire_map(
                raw_json_pointer_index(bytes).unwrap_or_default(),
            );
            if !metadata.json_pointers.is_empty() {
                metadata.canonical_kind = CanonicalToolResultKind::Json;
            }
        }
        if &metadata != expected_metadata {
            return Err(ArtifactVerificationError::Invalid(
                "target artifact collision has different metadata".to_string(),
            ));
        }
    }
    // Raw loading already authenticates the bytes; logical loading validates
    // every segment, its lock, digest and index exactly once.
    snapshot
        .map_or_else(|| load_validated_logical_snapshot(path, &metadata), Ok)
        .map_err(ArtifactVerificationError::read)?;
    // A verified inherited receipt is also a durability dependency after a
    // process restart. Keep enrollment in the existing verification pass.
    defer_artifact_sync(path);
    for segment in &metadata.segments {
        defer_artifact_sync(&logical_segment_path(path, segment.index));
    }
    defer_artifact_sync(&logical_metadata_path(path));
    Ok(family_lease)
}

/// The caller owns a complete receipt from this module's creation transaction.
/// Check only whether its marker survived session reconciliation during staging.
pub async fn created_source_snapshot_is_protected(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
) -> Result<bool, String> {
    let path = codex_home.join("tool-output").join(thread_id).join(format!("{artifact_id}.log"));
    run_blocking_artifact_io(move || artifact_is_protected_blocking(&path))
        .await
        .map_err(|error| format!("failed to inspect new source protection: {error}"))
}

/// Protect a checkpoint's references under one admission/retention lock. Validate
/// the complete set before publishing markers; interrupted publication is safe
/// to reconcile from the durable history using the existing pruning owner.
pub(crate) async fn protect_active_tool_history_artifacts(
    codex_home: &Path,
    thread_id: &str,
    references: BTreeMap<String, (u64, String)>,
) -> Result<(), String> {
    protect_tool_history_artifact_batch(codex_home, thread_id, references, false)
        .await
        .map(|_| ())
}

/// Lifecycle preparation must retain healthy siblings even when one receipt
/// is stale or corrupt. It shares the strict admission owner's worker and lock.
pub async fn protect_retrievable_tool_history_artifacts(
    codex_home: &Path,
    thread_id: &str,
    references: BTreeMap<String, (u64, String)>,
) -> Result<BTreeSet<String>, String> {
    protect_tool_history_artifact_batch(codex_home, thread_id, references, true).await
}

async fn protect_tool_history_artifact_batch(
    codex_home: &Path,
    thread_id: &str,
    references: BTreeMap<String, (u64, String)>,
    best_effort: bool,
) -> Result<BTreeSet<String>, String> {
    if references.is_empty() {
        return Ok(BTreeSet::new());
    }
    let home = codex_home.to_path_buf();
    let thread = thread_id.to_string();
    let directory = home.join("tool-output").join(&thread);
    let verification_directory = directory.clone();
    // Validate the entire strict set before publishing a marker. Shared family
    // leases travel with the verified paths so GC or attachment cannot change
    // them while this operation waits for retention admission.
    let (residency, verified) = tokio::task::spawn_blocking(move || {
        let residency = artifact_residency_file(&home, &thread, false)
            .map_err(|error| format!("failed to acquire artifact protection residency: {error}"))?;
        let mut verified = Vec::new();
        for (id, (bytes, sha256)) in &references {
            let result = id
                .parse::<ToolOutputArtifactId>()
                .ok()
                .filter(|parsed| parsed.to_string() == *id)
                .ok_or_else(|| {
                    ArtifactVerificationError::Invalid(
                        "invalid tool-output artifact id".to_string(),
                    )
                })
                .and_then(|_| {
                    verify_tool_history_artifact_blocking(
                        &verification_directory.join(format!("{id}.log")),
                        *bytes,
                        sha256,
                        None,
                    )
                });
            match result {
                Ok(lease) => verified.push((id.clone(), lease)),
                Err(ArtifactVerificationError::Invalid(_)) if best_effort => {}
                Err(error) => return Err(error.message()),
            }
        }
        Ok((residency, verified))
    })
    .await
    .map_err(|error| format!("artifact protection verification worker failed: {error}"))??;
    if verified.is_empty() {
        return Ok(BTreeSet::new());
    }
    let (root, semaphore) = retention_sweep_admission_for_directory(&directory)
        .await
        .map_err(|error| format!("artifact protection admission worker failed: {error}"))?;
    let process_permit = semaphore
        .acquire_owned()
        .await
        .map_err(|error| format!("failed to acquire artifact retention admission: {error}"))?;
    tokio::task::spawn_blocking(move || {
        let _residency = residency;
        let _permit = retention_sweep_permit_blocking(&root, process_permit).map_err(|error| {
            record_retention_sweep_permit_failure(&root, &error);
            format!("failed to acquire artifact retention lock: {error}")
        })?;
        let mut protected = BTreeSet::new();
        for (id, _lease) in verified {
            publish_tool_history_protection(&directory.join(format!("{id}.log")))?;
            protected.insert(id);
        }
        Ok(protected)
    })
    .await
    .map_err(|error| format!("artifact protection worker failed: {error}"))?
}

// The caller holds the verified artifact's family lease and root retention
// ownership. A verified protected family is absent from the evictable index.
pub(super) fn publish_tool_history_protection(path: &Path) -> Result<(), String> {
    let directory = path.parent().ok_or_else(|| "artifact has no owning directory".to_string())?;
    let token = capture_retention_token(directory);
    let marker = active_tool_history_protection_path(path);
    let result = (|| {
        match std::fs::symlink_metadata(&marker) {
            Ok(_) => {
                let file = open_protection_marker(&marker)
                    .map_err(|error| format!("failed to open artifact protection: {error}"))?;
                if !protection_marker_matches(file, ACTIVE_TOOL_HISTORY_PROTECTION_MARKER_BYTES)
                    .map_err(|error| format!("failed to inspect artifact protection: {error}"))?
                {
                    return Err("active tool-history protection marker is invalid".to_string());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                create_new_protection_marker(&marker, ACTIVE_TOOL_HISTORY_PROTECTION_MARKER_BYTES)
                    .map_err(|error| format!("failed to protect artifact: {error}"))?;
            }
            Err(error) => return Err(format!("failed to inspect artifact protection: {error}")),
        }
        sync_parent_directory(&marker)
            .map_err(|error| format!("failed to sync active tool-history protection: {error}"))?;
        publish_known_remove(&token, path, false);
        Ok(())
    })();
    if result.is_err() {
        reject_stale_delta(&token);
    }
    result
}

/// Removes obsolete active-history markers after the replacement ledger snapshot
/// commits, retaining every referenced key without revalidating artifact bytes.
pub async fn prune_active_tool_history_artifact_protection(
    codex_home: &Path,
    thread_id: &str,
    referenced_artifacts: &BTreeMap<String, (u64, String)>,
) -> Result<(), String> {
    let directory = codex_home.join("tool-output").join(thread_id);
    let (root, semaphore) = retention_sweep_admission_for_directory(&directory)
        .await
        .map_err(|error| format!("artifact pruning admission worker failed: {error}"))?;
    let process_permit = semaphore
        .acquire_owned()
        .await
        .map_err(|error| format!("failed to acquire artifact pruning admission: {error}"))?;
    let referenced_artifacts = referenced_artifacts.clone();
    // Admission moves into the only filesystem worker before it can block on the
    // OS lock. Neither cancellation nor a one-thread pool can release ownership
    // early or strand nested filesystem work behind this worker.
    tokio::task::spawn_blocking(move || {
        let retention_token = capture_retention_token(&directory);
        let _permit = retention_sweep_permit_blocking(&root, process_permit).map_err(|error| {
            record_retention_sweep_permit_failure(&root, &error);
            reject_stale_delta(&retention_token);
            format!("failed to acquire artifact pruning retention lock: {error}")
        })?;
    let pruning: Result<Vec<PathBuf>, String> = (|| {
        let mut touched = Vec::new();
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(&directory) {
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => { reject_stale_delta(&retention_token); return Ok(touched); },
                    Err(error) => {
                        return Err(format!(
                            "failed to inspect active tool-history protection directory: {error}"
                        ));
                    }
                    Ok(_) => {
                        return Err(format!(
                            "failed to read active tool-history protection directory: {error}"
                        ));
                    }
                }
            }
            Err(error) => {
                return Err(format!(
                    "failed to read active tool-history protection directory: {error}"
                ));
            }
        };
        for entry in entries {
            let entry = entry.map_err(|error| format!("failed to read active tool-history protection entry: {error}"))?;
            let marker = entry.path();
            if marker.extension().and_then(|extension| extension.to_str())
                != Some(ACTIVE_TOOL_HISTORY_PROTECTION_EXTENSION)
            {
                continue;
            }
            if marker
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|artifact_id| referenced_artifacts.contains_key(artifact_id))
            {
                continue;
            }
            std::fs::remove_file(&marker).map_err(|error| {
                format!(
                    "failed to remove obsolete active tool-history protection `{}`: {error}",
                    marker.display()
                )
            })?;
            touched.push(marker.with_extension("log"));
        }
        sync_parent_directory(&directory.join("retention-sync")).map_err(|error| {
            format!("failed to sync pruned active tool-history protection: {error}")
        })?;
        Ok(touched)
    })();
        let result = (|| {
            // Publish only the artifacts whose protection changed. Referenced
            // markers and their bytes are never revalidated by pruning.
            let touched = pruning?;
            if touched.is_empty() {
                return Ok(());
            }
            let family_stem = |path: &Path| {
                path.file_stem().and_then(|stem| stem.to_str()).filter(|stem| {
                    stem.parse::<ToolOutputArtifactId>().is_ok()
                }).map(str::to_owned)
            };
            let mut sizes = touched.iter().filter_map(|path| family_stem(path))
                .map(|stem| (stem, 0_u64)).collect::<BTreeMap<_, _>>();
            if !sizes.is_empty() {
                for entry in std::fs::read_dir(&directory)
                    .map_err(|error| format!("failed to list pruned artifact families: {error}"))?
                {
                    let entry = entry.map_err(|error| format!("failed to list a pruned artifact family: {error}"))?;
                    let name = entry.file_name();
                    let Some(name) = name.to_str() else { continue };
                    // Use the original family prefix, including stray segment suffixes.
                    let Some(stem) = name.split_once(".segment-").map(|(stem, _)| stem)
                        .or_else(|| name.strip_suffix(".log"))
                        .or_else(|| name.strip_suffix(".meta.json"))
                    else { continue };
                    let Some(bytes) = sizes.get_mut(stem) else { continue };
                    let len = entry.metadata()
                        .map_err(|error| format!("failed to size a pruned artifact family: {error}"))?
                        .len();
                    *bytes = bytes.checked_add(len).ok_or_else(|| "pruned artifact byte total overflowed".to_string())?;
                }
            }
            for path in touched {
                let bytes = path.file_stem().and_then(|stem| stem.to_str())
                    .and_then(|stem| sizes.get(stem)).copied();
                let record = match bytes {
                    Some(bytes) => artifact_retention_record_with_bytes_blocking(&path, bytes),
                    // Preserve the legacy observation for non-canonical names.
                    None => artifact_retention_record_blocking(&path),
                };
                match record {
                    Ok(Some(record)) => publish_known_record(
                        &retention_token, record,
                    ),
                    Ok(None) => publish_known_remove(
                        &retention_token, &path, false,
                    ),
                    Err(error) => return Err(format!("failed to index pruned artifact protection: {error}")),
                }
            }
            Ok(())
        })();
        if result.is_err() {
            reject_stale_delta(&retention_token);
        }
        result
    }).await.map_err(|error| format!("active tool-history protection pruning worker failed: {error}"))?
}

/// Reconciles the `active_tool_history` owner after resume, fork, compaction,
/// or history replacement.
pub async fn reconcile_active_tool_history_artifact_protection(
    codex_home: &Path,
    thread_id: &str,
    referenced_artifacts: &BTreeMap<String, (u64, String)>,
) -> Result<BTreeSet<String>, String> {
    let live = protect_retrievable_tool_history_artifacts(
        codex_home,
        thread_id,
        referenced_artifacts.clone(),
    )
    .await?;

    let directory = codex_home.join("tool-output").join(thread_id);
    let retention_token = match capture_retention_token_async(&directory).await {
        Ok(token) => token,
        Err(error) => {
            tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "artifact protection reconciliation preparation failed");
            return Ok(live);
        }
    };
    let Some(permit) = retention_sweep_permit_for_directory(&directory).await else {
        reject_stale_delta(&retention_token);
        return Ok(live);
    };
    let failure_token = retention_token.clone();
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(_) => {
                reject_stale_delta(&retention_token);
                return live;
            }
        };
        loop {
            let entry = match entries.next().transpose() {
                Ok(Some(entry)) => entry,
                Ok(None) => break,
                Err(_) => {
                    reject_stale_delta(&retention_token);
                    return live;
                }
            };
            let marker = entry.path();
            if marker.extension().and_then(|extension| extension.to_str())
                != Some(ACTIVE_TOOL_HISTORY_PROTECTION_EXTENSION)
            {
                continue;
            }
            let Some(artifact_id) = marker.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            if live.contains(artifact_id) {
                continue;
            }
            match std::fs::remove_file(&marker) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => reject_stale_delta(&retention_token),
            }
        }
        if sync_parent_directory(&directory.join("retention-sync")).is_err() {
            reject_stale_delta(&retention_token);
            return live;
        }
        // Only this thread's markers changed, so its directory's listing
        // corrects the index. A full-root rebuild here held the shared lock.
        let installed_mode = refresh_retention_thread_directory_blocking(
            &retention_token.root,
            &normalized_retention_path(&directory),
        );
        note_completed_protection_reconciliation(&retention_token.root, installed_mode);
        live
    })
    .await
    {
        Ok(live) => Ok(live),
        Err(error) => {
            reject_stale_delta(&failure_token);
            tracing::warn!(target: "codex_core::tools::command_output_artifact", %error, "artifact protection reconciliation worker failed");
            Err(format!(
                "artifact protection reconciliation worker failed: {error}"
            ))
        }
    }
}
