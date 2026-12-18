//! Stage and publish new canonical artifacts, including protected and shared backing.
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use codex_file_system::write_bytes_atomically;
use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalToolResult;
use sha2::Digest;
use sha2::Sha256;
use tokio::sync::OwnedSemaphorePermit;

use crate::{
    ArtifactProtection, CanonicalOutputArtifact, LOGICAL_ARTIFACT_METADATA_VERSION,
    MAX_RAW_OUTPUT_ARTIFACT_BYTES, MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD,
    MAX_RETAINED_ARTIFACT_BYTES_TOTAL, STREAMING_ARTIFACT_BUFFER_BYTES, ToolOutputArtifactId,
    artifact_residency_file, logical_metadata_path, open_regular_artifact,
    record_slow_artifact_commit_phase,
};
use crate::artifact_family::{logical_artifact_family_exists, remove_logical_artifact_files};
use crate::canonical_commit::{
    PreparedCanonicalCommit, StagedCanonicalOutput, commit_staged_canonical_output,
};
use crate::canonical_metadata::{
    CanonicalMetadataBudget, canonical_storage_snapshot, normalized_unavailable_ranges,
};
use crate::canonical_staging::{
    ARTIFACT_STAGE_ADMISSION_WAIT, NativeStageSlot, StageOwner, StagedLogicalSegment,
    admit_artifact_stage, install_staged_logical_segments_blocking, reserve_native_stage_slot,
    stage_logical_segments_blocking, staged_logical_segment_path,
};
use crate::history_protection::create_new_protection_marker;
use crate::logical_transaction::{
    begin_logical_artifact_transaction, finish_logical_artifact_transaction,
    reconcile_logical_artifact_transaction,
};
use crate::retention::enforce_retention_locked_blocking;
use crate::retention_eviction::retention_usage_locked_blocking;
use crate::retention_index::{
    RetentionIndexToken, capture_retention_token, publish_known_record, publish_known_remove,
    reject_stale_delta, tool_output_root_for_directory,
};
use crate::retention_listing::artifact_retention_record_with_bytes_blocking;
use crate::retention_locks::{
    record_retention_sweep_permit_failure, retention_shared_lock_held,
    retention_sweep_permit_blocking_with_deadline,
};
use crate::snapshot_authentication::{
    load_logical_metadata_with_snapshot, load_validated_logical_snapshot,
};

/// Persists one canonical result as one logical artifact. Physical segment
/// files and the metadata sidecar are private implementation details and never
/// receive independent IDs.
pub async fn create_canonical_output_artifact(
    codex_home: &Path,
    thread_id: &str,
    canonical: &CanonicalToolResult,
) -> CanonicalOutputArtifact {
    create_canonical_output_artifact_with_id(
        codex_home,
        thread_id,
        canonical,
        ToolOutputArtifactId::new(),
    )
    .await
}

pub async fn create_canonical_output_artifact_with_id(
    codex_home: &Path,
    thread_id: &str,
    canonical: &CanonicalToolResult,
    id: ToolOutputArtifactId,
) -> CanonicalOutputArtifact {
    create_canonical_output_artifact_inner(codex_home, thread_id, canonical, id, None).await
}

/// New history artifacts are protected in their creation transaction. Existing
/// artifacts still require independent on-disk verification before protection.
pub async fn create_tool_history_output_artifact(
    codex_home: &Path,
    thread_id: &str,
    canonical: &CanonicalToolResult,
) -> CanonicalOutputArtifact {
    create_canonical_output_artifact_inner(
        codex_home,
        thread_id,
        canonical,
        ToolOutputArtifactId::new(),
        Some(ArtifactProtection::ToolHistory),
    )
    .await
}

async fn create_canonical_output_artifact_inner(
    codex_home: &Path,
    thread_id: &str,
    canonical: &CanonicalToolResult,
    id: ToolOutputArtifactId,
    protection: Option<ArtifactProtection>,
) -> CanonicalOutputArtifact {
    create_canonical_output_artifact_with_backing((codex_home, thread_id), canonical, id, protection, None, false, std::future::ready).await
}


pub async fn create_source_snapshot_artifact_with_completion<F, Fut>(
    codex_home: &Path, thread_id: &str, canonical: &CanonicalToolResult,
    backing: Option<String>, completion: F,
) -> CanonicalOutputArtifact
where
    F: FnOnce(CanonicalOutputArtifact) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = CanonicalOutputArtifact> + Send + 'static,
{
    create_canonical_output_artifact_with_backing((codex_home, thread_id), canonical,
        ToolOutputArtifactId::new(), Some(ArtifactProtection::ToolHistory), backing, false, completion).await
}

pub(super) async fn create_canonical_output_artifact_with_backing<F, Fut>(
    (codex_home, thread_id): (&Path, &str), canonical: &CanonicalToolResult,
    id: ToolOutputArtifactId, protection: Option<ArtifactProtection>, backing: Option<String>,
    require_vacant: bool,
    completion: F,
) -> CanonicalOutputArtifact
where
    F: FnOnce(CanonicalOutputArtifact) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = CanonicalOutputArtifact> + Send + 'static,
{
    let codex_home = codex_home.to_path_buf();
    let thread_id = thread_id.to_string();
    let exact_bytes = canonical.exact_bytes;
    let deadline = tokio::time::Instant::now() + ARTIFACT_STAGE_ADMISSION_WAIT;
    let stage_admission = match admit_artifact_stage(canonical, deadline).await {
        Ok(permit) => permit,
        Err(error) => {
            return CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: 0,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(0, exact_bytes)],
                error: Some(error),
            };
        }
    };
    let canonical = canonical_storage_snapshot(canonical).await;
    let (stage_admission, shared_slot) =
        match reserve_native_stage_slot(codex_home.clone(), stage_admission, deadline).await {
            Ok(admission) => admission,
            Err(error) => {
                return CanonicalOutputArtifact {
                    id: Some(id),
                    retained_bytes: 0,
                    complete: false,
                    unavailable_ranges: vec![CanonicalByteRange::new(0, exact_bytes)],
                    error: Some(error),
                };
            }
        };
    // The coordinator only transfers ownership between flat filesystem workers.
    // Each worker owns pending-path cleanup and, during commit, the retention permit.
    // Caller cancellation detaches the coordinator; runtime shutdown cannot drop a
    // permit or pending-path guard while its filesystem operation is still running.
    tokio::spawn(async move {
        let staged = tokio::task::spawn_blocking(move || {
            let mut staged = stage_create_canonical_output_artifact(
                codex_home,
                thread_id,
                canonical,
                id,
                shared_slot,
                backing,
            )?;
            staged._stage_owner._admission = Some(stage_admission);
            Ok(staged)
        })
        .await?;
        let staged = match staged {
            Ok(staged) => staged,
            Err(result) => return Ok(result),
        };
        let (artifact, admission) = commit_staged_canonical_output(staged, move |staged, permit, deadline| {
            commit_create_canonical_output_artifact(staged, permit, deadline, protection, require_vacant)
        }).await?;
        // A committed artifact no longer owns staging files, workspace or a
        // native slot. The detached coordinator still owns completion; its
        // history/receipt gate must not occupy the filesystem staging pool.
        drop(admission);
        Ok(completion(artifact).await)
    })
    .await
    .and_then(std::convert::identity)
    .unwrap_or_else(|error| CanonicalOutputArtifact {
        id: Some(id),
        retained_bytes: 0,
        complete: false,
        unavailable_ranges: vec![CanonicalByteRange::new(0, exact_bytes)],
        error: Some(format!("canonical artifact worker failed: {error}")),
    })
}

fn stage_create_canonical_output_artifact(
    codex_home: PathBuf,
    thread_id: String,
    canonical: CanonicalToolResult,
    id: ToolOutputArtifactId,
    mut shared_slot: NativeStageSlot,
    backing: Option<String>,
) -> Result<StagedCanonicalOutput, CanonicalOutputArtifact> {
    let metadata_budget = CanonicalMetadataBudget::new(&canonical).map_err(|error| CanonicalOutputArtifact {
        id: None,
        retained_bytes: 0,
        complete: false,
        unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
        error: Some(error),
    })?;
    let residency = artifact_residency_file(&codex_home, &thread_id, false)
        .map(Arc::new)
        .map_err(|error| CanonicalOutputArtifact {
            id: None,
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(error.to_string()),
        })?;
    metadata_budget.for_segments(0).map_err(|error| CanonicalOutputArtifact {
        id: None,
        retained_bytes: 0,
        complete: false,
        unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
        error: Some(error),
    })?;
    let directory = codex_home.join("tool-output").join(thread_id);
    if let Err(err) = std::fs::create_dir_all(&directory) {
        return Err(CanonicalOutputArtifact {
            id: None,
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(format!("failed to create `{}`: {err}", directory.display())),
        });
    }
    let staged_end = metadata_budget
        .staged_end(canonical.bytes.len(), None)
        .map_err(|error| CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: normalized_unavailable_ranges(
                canonical.exact_bytes, &canonical.unavailable_ranges, 0,
            ),
            error: Some(error),
        })?;
    let staged_bytes = &canonical.bytes[..staged_end];
    let mut stage_owner =
        StageOwner::acquire(&directory, id, true).map_err(|error| CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(error.to_string()),
        })?;
    shared_slot
        .record(&directory, id, stage_owner.tag)
        .map_err(|error| CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(error.to_string()),
        })?;
    stage_owner._shared_slot = Some(shared_slot);
    let shared = if staged_end == canonical.bytes.len() {
        backing.as_deref().and_then(|backing| stage_shared_source_backing(&stage_owner, backing, &canonical))
    } else {
        None
    };
    let (staged_segments, base_lease) = if let Some((segments, lease)) = shared {
        (segments, Some(lease))
    } else { (match stage_logical_segments_blocking(&stage_owner, staged_bytes, 0, 0) {
        Ok(segments) => segments,
        Err((start, staged_path, err)) => {
            return Err(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: start,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(start, canonical.exact_bytes)],
                error: Some(format!(
                    "failed to stage `{}`: {err}",
                    staged_path.display()
                )),
            });
        }
    }, None) };

    let existing_bytes = None;
    let prepared = PreparedCanonicalCommit::new(
        &canonical, id, &metadata_budget, existing_bytes, &staged_segments, None,
    ).map_err(|error| CanonicalOutputArtifact {
        id: Some(id),
        retained_bytes: 0,
        complete: false,
        unavailable_ranges: normalized_unavailable_ranges(
            canonical.exact_bytes, &canonical.unavailable_ranges, 0,
        ),
        error: Some(error),
    })?;
    Ok(StagedCanonicalOutput {
        directory,
        id,
        canonical,
        metadata_budget,
        existing_bytes,
        prepared,
        segments: staged_segments,
        base_lease,
        _residency: residency,
        _stage_owner: stage_owner,
    })
}

fn stage_shared_source_backing(owner: &StageOwner, backing: &str, canonical: &CanonicalToolResult) -> Option<(Vec<StagedLogicalSegment>, File)> {
    if !canonical.complete || canonical.bytes.len() > MAX_RAW_OUTPUT_ARTIFACT_BYTES { return None; }
    let id = backing.parse::<ToolOutputArtifactId>().ok()?;
    if id == owner.id { return None; }
    let source = owner.directory.join(format!("{id}.log"));
    let (metadata, bytes, lease) = load_logical_metadata_with_snapshot(&source, id).ok()?;
    if !metadata.capture_complete || !metadata.complete
        || metadata.canonical_bytes != canonical.exact_bytes
        || metadata.retained_bytes != canonical.exact_bytes
        || metadata.canonical_sha256 != canonical.sha256
        || !metadata.unavailable_ranges.is_empty()
        || metadata.segments.len() != 1 || metadata.segments[0].index != 0
        || metadata.segments[0].range != CanonicalByteRange::new(0, canonical.exact_bytes)
        || bytes.is_some()
    { return None; }
    let staged = staged_logical_segment_path(owner, 0);
    std::fs::hard_link(&source, &staged).ok()?;
    // Authenticate the installed link too: an external path replacement must
    // not substitute a different inode between validation and link creation.
    let valid = (|| {
        let (mut file, size) = open_regular_artifact(&staged).ok()?;
        if size != canonical.exact_bytes { return None; }
        // Compare/authenticate in a fixed slab, not two additional full blobs
        // outside the existing staging byte-admission budget.
        let mut buffer = [0u8; STREAMING_ARTIFACT_BUFFER_BYTES];
        let mut offset = 0usize;
        let mut digest = Sha256::new();
        loop {
            let count = file.read(&mut buffer).ok()?;
            if count == 0 { break; }
            if canonical.bytes.get(offset..offset.checked_add(count)?)? != &buffer[..count] { return None; }
            digest.update(&buffer[..count]); offset += count;
        }
        (offset == canonical.bytes.len() && hex::encode(digest.finalize()) == canonical.sha256).then_some(())
    })().is_some();
    if !valid { let _ = std::fs::remove_file(&staged); return None; }
    Some((vec![StagedLogicalSegment { index:0,
        range:CanonicalByteRange::new(0, canonical.exact_bytes), path:staged, shared:true }], lease))
}

fn commit_create_canonical_output_artifact(
    mut staged: StagedCanonicalOutput,
    process_permit: OwnedSemaphorePermit,
    deadline: tokio::time::Instant,
    protection: Option<ArtifactProtection>,
    require_vacant: bool,
) -> Result<CanonicalOutputArtifact, Box<StagedCanonicalOutput>> {
    let directory = &staged.directory;
    let id = staged.id;
    let canonical = &staged.canonical;
    let metadata_budget = staged.prepared.budget;
    let root = tool_output_root_for_directory(directory);
    let lock_started = std::time::Instant::now();
    let retention_permit =
        retention_sweep_permit_blocking_with_deadline(&root, process_permit, Some(deadline));
    record_slow_artifact_commit_phase(&root, "shared_lock", lock_started);
    let _retention_permit = match retention_permit {
        Ok(permit) => permit,
        Err(error) => {
            record_retention_sweep_permit_failure(&root, &error);
            return Ok(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: 0,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
                error: Some(format!(
                    "failed to acquire canonical artifact retention lock: {error}"
                )),
            });
        }
    };
    let path = directory.join(format!("{id}.log"));
    if let Err(err) = reconcile_logical_artifact_transaction(&path) {
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(format!("failed to reconcile artifact transactions: {err}")),
        });
    }
    let collision = |error| CanonicalOutputArtifact {
        id: Some(id),
        retained_bytes: 0,
        complete: false,
        unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
        error: Some(error),
    };
    let occupied = if require_vacant {
        logical_artifact_family_exists(&path)
    } else {
        // Every committed family has a base. A sidecar without a base is
        // also occupied, but must never be treated as a successful retry.
        let present = |path: &Path| match std::fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        };
        present(&path).and_then(|has_base| {
            if has_base {
                Ok(true)
            } else if cfg!(windows) {
                // A failed publication can leave extra segments without the
                // base; they still occupy the fixed receipt identity.
                logical_artifact_family_exists(&path)
            } else {
                present(&logical_metadata_path(&path))
            }
        })
    };
    match occupied {
        Ok(false) => {}
        Ok(true) if require_vacant || protection.is_some() => {
            return Ok(collision("target artifact namespace is already occupied".into()));
        }
        Ok(true) => {
            // Fixed artifact IDs name an immutable receipt, not an overwrite
            // destination. Verify the established generation before returning
            // it, and do so before charging quota or starting a transaction.
            let (metadata, snapshot, _lease) = match load_logical_metadata_with_snapshot(&path, id) {
                Ok(value) => value,
                Err(error) => return Ok(collision(error.for_model())),
            };
            if snapshot.is_some()
                || metadata.version != LOGICAL_ARTIFACT_METADATA_VERSION
                || metadata.canonical_sha256 != canonical.sha256
                || metadata.canonical_bytes != canonical.exact_bytes
                || metadata.capture_complete != canonical.complete
                || metadata.canonical_kind != canonical.kind
                || canonical.json_pointers != metadata.json_pointers
                || metadata.sections != canonical.sections
            {
                return Ok(collision("fixed artifact ID already names different evidence".into()));
            }
            let stored = match load_validated_logical_snapshot(&path, &metadata) {
                Ok(stored) => stored,
                Err(error) => return Ok(collision(error.for_model())),
            };
            if !canonical.bytes.starts_with(&stored) {
                return Ok(collision("fixed artifact ID already names different retained bytes".into()));
            }
            return Ok(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: metadata.retained_bytes,
                complete: metadata.complete,
                unavailable_ranges: metadata.unavailable_ranges,
                error: None,
            });
        }
        Err(error) => return Ok(collision(format!("failed to inspect target artifact namespace: {error}"))),
    }
    // A complete source is protected in this same transaction, so it adds no
    // evictable cache bytes or entries. Do not scan every other thread (or
    // evict its cache) to reserve quota that this source will never consume.
    // Keep per-artifact bounds, admission, locks, rollback and marker durability.
    let protected_source = protection.is_some()
        && canonical.complete
        && canonical.unavailable_ranges.is_empty()
        && staged.prepared.complete
        && staged.prepared.digest_matches_canonical;
    if let Some(protection) = protection
        && !protected_source
    {
        return Ok(staged.failed(format!(
            "{} artifact is incomplete or has an invalid digest",
            protection.label(),
        )));
    }
    let retention_started = std::time::Instant::now();
    let usage = if protected_source {
        Ok(None)
    } else {
        enforce_retention_locked_blocking(
            directory,
            &path,
            staged.prepared.retained_bytes.saturating_add(metadata_budget),
            1,
        )
        .map(|usage| Some(usage.unwrap_or_else(|| retention_usage_locked_blocking(directory))))
    };
    record_slow_artifact_commit_phase(&root, "retention", retention_started);
    let usage = match usage {
        _ if !retention_shared_lock_held(&root) => Err("lost the canonical artifact retention lock"),
        other => other,
    };
    let usage = match usage {
        Ok(usage) => usage,
        Err(error) => {
            return Ok(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: 0,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
                error: Some(error.to_string()),
            });
        }
    };
    let available = usage.map_or(
        MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD.min(MAX_RETAINED_ARTIFACT_BYTES_TOTAL),
        |usage| MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD
            .saturating_sub(usage.thread_bytes)
            .min(MAX_RETAINED_ARTIFACT_BYTES_TOTAL.saturating_sub(usage.global_bytes)),
    );
    if available < metadata_budget {
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some("artifact metadata does not fit the retained-family budget".into()),
        });
    }
    let retained_bytes = staged.prepared.retained_bytes
        .min(available.saturating_sub(metadata_budget));
    if retained_bytes < staged.prepared.retained_bytes {
        // Exact prefix digest, line offsets and sidecar bytes depend on the
        // selected length. Rebuild them outside both retention locks, then
        // check capacity again before installing anything.
        drop(_retention_permit);
        return staged.prepare_smaller(retained_bytes, deadline);
    }
    let retention_token = capture_retention_token(directory);
    let staged_segments = std::mem::take(&mut staged.segments);
    let PreparedCanonicalCommit {
        complete, unavailable_ranges, metadata_bytes, digest_matches_canonical, ..
    } = &mut staged.prepared;
    let complete = *complete;
    let digest_matches_canonical = *digest_matches_canonical;
    let unavailable_ranges = std::mem::take(unavailable_ranges);
    if let Err(err) = begin_logical_artifact_transaction(&path, false) {
        reject_stale_delta(&retention_token);
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(format!("failed to begin artifact transaction: {err}")),
        });
    }
    match install_staged_logical_segments_blocking(&path, staged_segments, retained_bytes) {
        Ok(_) => {}
        Err((start, staged_path, err)) => {
            rollback_logical_artifact_creation(&retention_token, &path);
            return Ok(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: start,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(start, canonical.exact_bytes)],
                error: Some(format!(
                    "failed to install staged artifact segment `{}`: {err}",
                    staged_path.display()
                )),
            });
        }
    }

    staged._stage_owner.pending_segments_installed = true;
    if let Err(err) = write_bytes_atomically(&logical_metadata_path(&path), metadata_bytes) {
        rollback_logical_artifact_creation(&retention_token, &path);
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(format!("failed to write artifact metadata: {err}")),
        });
    }
    // The installed segments are the bytes this worker just wrote and synced.
    // Do not reacquire the global lock and read/hash them again for protection.
    // Publish the marker only for a complete, internally consistent receipt.
    if let Some(protection) = protection {
        let protected = if complete
            && canonical.complete
            && unavailable_ranges.is_empty()
            && digest_matches_canonical
        {
            create_new_protection_marker(&protection.path(&path), protection.marker_bytes())
        } else {
            Err(std::io::Error::other(format!(
                "{} artifact is incomplete or has an invalid digest",
                protection.label(),
            )))
        };
        if let Err(err) = protected {
            rollback_logical_artifact_creation(&retention_token, &path);
            return Ok(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: 0,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
                error: Some(format!("failed to protect new {} artifact: {err}", protection.label())),
            });
        }
    }
    if let Err(err) = finish_logical_artifact_transaction(&path) {
        reject_stale_delta(&retention_token);
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes,
            complete: false,
            unavailable_ranges,
            error: Some(format!("failed to commit artifact transaction: {err}")),
        });
    }
    // Segment and sidecar sizes are known from this transaction; a directory
    // scan would only rediscover them while holding the machine-wide lock.
    let disk_bytes = retained_bytes.saturating_add(metadata_bytes.len() as u64);
    match artifact_retention_record_with_bytes_blocking(&path, disk_bytes) {
        Ok(Some(record)) => {
            publish_known_record(&retention_token, record)
        }
        Ok(None) => publish_known_remove(
            &retention_token,
            &path,
            false,
        ),
        Err(_) => reject_stale_delta(&retention_token),
    }
    Ok(CanonicalOutputArtifact {
        id: Some(id),
        retained_bytes,
        complete,
        unavailable_ranges,
        error: None,
    })
}

fn rollback_logical_artifact_creation(token: &RetentionIndexToken, path: &Path) {
    match remove_logical_artifact_files(path) {
        Ok(()) => publish_known_remove(token, path, false),
        Err(_) => reject_stale_delta(token),
    }
}
