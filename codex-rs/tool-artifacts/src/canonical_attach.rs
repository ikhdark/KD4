//! Stage and commit a canonical upgrade while retaining the raw artifact ID.
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use codex_file_system::write_bytes_atomically;
use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalJsonIndex;
use codex_tools::CanonicalToolResult;
use codex_tools::CanonicalToolResultKind;
use tokio::sync::OwnedSemaphorePermit;

use crate::{
    CanonicalOutputArtifact, MAX_RAW_OUTPUT_ARTIFACT_BYTES, MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD,
    MAX_RETAINED_ARTIFACT_BYTES_TOTAL, ReadToolOutputError, ToolOutputArtifactId,
    artifact_residency_file, logical_metadata_path, open_regular_artifact, raw_json_pointer_index,
    record_slow_artifact_commit_phase,
};
use crate::canonical_commit::{
    PreparedCanonicalCommit, StagedCanonicalOutput, commit_staged_canonical_output,
};
use crate::canonical_metadata::{
    CanonicalMetadataBudget, canonical_storage_snapshot, normalized_unavailable_ranges,
};
use crate::canonical_staging::{
    ARTIFACT_STAGE_ADMISSION_WAIT, StageOwner, acquire_native_stage_slot_blocking,
    admit_artifact_stage, install_staged_logical_segments_blocking, stage_logical_segments_blocking,
};
use crate::logical_transaction::{
    begin_logical_artifact_transaction, finish_logical_artifact_transaction,
    reconcile_logical_artifact_transaction,
};
use crate::retention::enforce_retention_locked_blocking;
use crate::retention_eviction::retention_usage_locked_blocking;
use crate::retention_index::{
    capture_retention_token, publish_known_record, publish_known_remove, reject_stale_delta,
    tool_output_root_for_directory,
};
use crate::retention_listing::artifact_retention_record_with_bytes_blocking;
use crate::retention_locks::{
    record_retention_sweep_permit_failure, retention_shared_lock_held,
    retention_sweep_permit_blocking_with_deadline,
};
#[cfg(windows)]
use crate::immutable_snapshot_cache;
use crate::snapshot_authentication::{
    load_logical_metadata_with_snapshot, load_validated_logical_snapshot,
};

/// Upgrades an existing exact raw-output artifact into the canonical logical
/// artifact without allocating another ID. The first segment stays the legacy
/// `.log`; additional segments and metadata remain private to that ID.
pub async fn attach_canonical_output_artifact(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
    canonical: &CanonicalToolResult,
) -> CanonicalOutputArtifact {
    let codex_home = codex_home.to_path_buf();
    let thread_id = thread_id.to_string();
    let artifact_id = artifact_id.to_string();
    let id = artifact_id.parse::<ToolOutputArtifactId>().ok();
    let exact_bytes = canonical.exact_bytes;
    let deadline = tokio::time::Instant::now() + ARTIFACT_STAGE_ADMISSION_WAIT;
    let stage_admission = match admit_artifact_stage(canonical, deadline).await {
        Ok(permit) => permit,
        Err(error) => {
            return CanonicalOutputArtifact {
                id,
                retained_bytes: 0,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(0, exact_bytes)],
                error: Some(error),
            };
        }
    };
    let canonical = canonical_storage_snapshot(canonical).await;
    // The coordinator only transfers ownership between flat filesystem workers.
    // Each worker owns pending-path cleanup and, during commit, the retention permit.
    // Caller cancellation detaches the coordinator; runtime shutdown cannot drop a
    // permit or pending-path guard while its filesystem operation is still running.
    tokio::spawn(async move {
        let staged = tokio::task::spawn_blocking(move || {
            let mut staged = stage_attach_canonical_output_artifact(
                codex_home,
                thread_id,
                artifact_id,
                canonical,
                deadline,
            )?;
            staged._stage_owner._admission = Some(stage_admission);
            Ok(staged)
        })
        .await?;
        let staged = match staged {
            Ok(staged) => staged,
            Err(result) => return Ok(result),
        };
        commit_staged_canonical_output(staged, commit_attach_canonical_output_artifact)
            .await
            .map(|(artifact, _admission)| artifact)
    })
    .await
    .and_then(std::convert::identity)
    .unwrap_or_else(|error| CanonicalOutputArtifact {
        id,
        retained_bytes: 0,
        complete: false,
        unavailable_ranges: vec![CanonicalByteRange::new(0, exact_bytes)],
        error: Some(format!(
            "canonical artifact attachment worker failed: {error}"
        )),
    })
}

fn stage_attach_canonical_output_artifact(
    codex_home: PathBuf,
    thread_id: String,
    artifact_id: String,
    canonical: CanonicalToolResult,
    deadline: tokio::time::Instant,
) -> Result<StagedCanonicalOutput, CanonicalOutputArtifact> {
    let residency = artifact_residency_file(&codex_home, &thread_id, false)
        .map(Arc::new)
        .map_err(|error| CanonicalOutputArtifact {
            id: None,
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(error.to_string()),
        })?;
    let id = match artifact_id.parse::<ToolOutputArtifactId>() {
        Ok(id) if id.to_string() == artifact_id => id,
        _ => {
            return Err(CanonicalOutputArtifact {
                id: None,
                retained_bytes: 0,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
                error: Some("existing artifact ID is invalid".to_string()),
            });
        }
    };
    let directory = codex_home.join("tool-output").join(thread_id);
    let path = directory.join(format!("{id}.log"));
    // A hash match alone does not authorize replacing already-advertised
    // section or JSON-pointer addresses (for example with a later plain file read). Let the
    // producer allocate a new artifact rather than invalidate old recovery.
    let (mut metadata, existing_snapshot, base_lease) =
        load_logical_metadata_with_snapshot(&path, id).map_err(|error| CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(error.for_model()),
        })?;
    // Raw payloads derive recovery addresses from their authenticated snapshot
    // rather than a logical sidecar.
    if let Some(bytes) = &existing_snapshot {
        metadata.json_pointers = CanonicalJsonIndex::from_wire_map(
            raw_json_pointer_index(bytes).unwrap_or_default(),
        );
        if !metadata.json_pointers.is_empty() {
            metadata.canonical_kind = CanonicalToolResultKind::Json;
        }
    }
    if (!metadata.sections.is_empty() && metadata.sections != canonical.sections)
        || metadata
            .json_pointers
            .wire_entries()
            .is_some_and(|entries| entries.iter().any(|(pointer, address)| {
                !canonical.json_pointers.matches_address(pointer, address)
            }))
    {
        return Err(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: metadata.retained_bytes,
            complete: false,
            unavailable_ranges: Vec::new(),
            error: Some("existing artifact has incompatible recovery addresses".to_string()),
        });
    }
    if metadata.capture_complete
        && metadata.complete
        && canonical.complete
        && canonical.unavailable_ranges.is_empty()
        && metadata.canonical_bytes == canonical.exact_bytes
        && metadata.canonical_sha256 == canonical.sha256
        && metadata.canonical_kind == canonical.kind
        && metadata.sections == canonical.sections
        && canonical.json_pointers == metadata.json_pointers
    {
        // The family lease pins the metadata and all segments. An exact
        // reattachment needs no staging writes or retention admission.
        let bytes_match = |bytes: &[u8]| {
            if bytes == canonical.bytes.as_slice() {
                Ok(())
            } else {
                Err(ReadToolOutputError::Io("existing artifact bytes changed".into()))
            }
        };
        let validated = match &existing_snapshot {
            Some(bytes) => bytes_match(bytes),
            None => load_validated_logical_snapshot(&path, &metadata)
                .and_then(|bytes| bytes_match(&bytes)),
        };
        let error = validated.err().map(|error| error.for_model());
        // The early-result arm also carries an authenticated no-op.
        return Err(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: metadata.retained_bytes,
            complete: error.is_none(),
            unavailable_ranges: metadata.unavailable_ranges,
            error,
        });
    }
    let existing = if let Some(existing) = existing_snapshot {
        existing
    } else {
        let mut existing = Vec::new();
        (&base_lease)
            .take(MAX_RAW_OUTPUT_ARTIFACT_BYTES as u64 + 1)
            .read_to_end(&mut existing)
            .map_err(|err| CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: 0,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
                error: Some(format!("failed to read existing artifact: {err}")),
            })?;
        existing
    };
    let expected_prefix =
        &canonical.bytes[..canonical.bytes.len().min(MAX_RAW_OUTPUT_ARTIFACT_BYTES)];
    if existing != expected_prefix {
        return Err(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: existing.len() as u64,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(
                existing.len() as u64,
                canonical.exact_bytes,
            )],
            error: Some("existing artifact does not match the canonical byte prefix".to_string()),
        });
    }
    let metadata_budget = CanonicalMetadataBudget::new(&canonical).map_err(|error| CanonicalOutputArtifact {
        id: Some(id),
        retained_bytes: existing.len() as u64,
        complete: false,
        unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
        error: Some(error),
    })?;
    let retained_bytes = existing.len() as u64;
    let existing_bytes = Some(retained_bytes);
    let staged_end = metadata_budget
        .staged_end(canonical.bytes.len(), existing_bytes)
        .map_err(|error| CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: existing.len() as u64,
            complete: false,
            unavailable_ranges: normalized_unavailable_ranges(
                canonical.exact_bytes, &canonical.unavailable_ranges, existing.len() as u64,
            ),
            error: Some(error),
        })?;
    // An exact reattachment has already returned, so only writes compete with
    // staging in another process or recover a previous native slot generation.
    let mut shared_slot =
        acquire_native_stage_slot_blocking(&codex_home, deadline).map_err(|error| {
            CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: existing.len() as u64,
                complete: false,
                unavailable_ranges: normalized_unavailable_ranges(
                    canonical.exact_bytes,
                    &canonical.unavailable_ranges,
                    existing.len() as u64,
                ),
                error: Some(error.to_string()),
            }
        })?;
    let staged_additional = &canonical.bytes[existing.len()..staged_end];
    let mut stage_owner =
        StageOwner::acquire(&directory, id, true).map_err(|error| CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: existing.len() as u64,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(error.to_string()),
        })?;
    shared_slot
        .record(&directory, id, stage_owner.tag)
        .map_err(|error| CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: existing.len() as u64,
            complete: false,
            unavailable_ranges: vec![CanonicalByteRange::new(0, canonical.exact_bytes)],
            error: Some(error.to_string()),
        })?;
    stage_owner._shared_slot = Some(shared_slot);
    let staged_segments = match stage_logical_segments_blocking(
        &stage_owner,
        staged_additional,
        existing.len() as u64,
        1,
    ) {
        Ok(segments) => segments,
        Err((start, staged_path, err)) => {
            return Err(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: start,
                complete: false,
                unavailable_ranges: vec![CanonicalByteRange::new(start, canonical.exact_bytes)],
                error: Some(format!(
                    "failed to stage artifact segment `{}`: {err}",
                    staged_path.display()
                )),
            });
        }
    };
    let prepared = PreparedCanonicalCommit::new(
        &canonical, id, &metadata_budget, existing_bytes, &staged_segments, None,
    ).map_err(|error| CanonicalOutputArtifact {
        id: Some(id),
        retained_bytes,
        complete: false,
        unavailable_ranges: normalized_unavailable_ranges(
            canonical.exact_bytes, &canonical.unavailable_ranges, retained_bytes,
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
        base_lease: Some(base_lease),
        _residency: residency,
        _stage_owner: stage_owner,
    })
}

fn commit_attach_canonical_output_artifact(
    mut staged: StagedCanonicalOutput,
    process_permit: OwnedSemaphorePermit,
    deadline: tokio::time::Instant,
) -> Result<CanonicalOutputArtifact, Box<StagedCanonicalOutput>> {
    let directory = &staged.directory;
    let id = staged.id;
    let canonical = &staged.canonical;
    let existing_bytes = staged.existing_bytes.unwrap_or_default();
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
                retained_bytes: existing_bytes,
                complete: false,
                unavailable_ranges: normalized_unavailable_ranges(
                    canonical.exact_bytes,
                    &canonical.unavailable_ranges,
                    existing_bytes,
                ),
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
            retained_bytes: existing_bytes,
            complete: false,
            unavailable_ranges: normalized_unavailable_ranges(
                canonical.exact_bytes,
                &canonical.unavailable_ranges,
                existing_bytes,
            ),
            error: Some(format!("failed to reconcile artifact transactions: {err}")),
        });
    }
    let retention_started = std::time::Instant::now();
    let usage = enforce_retention_locked_blocking(
        directory,
        &path,
        staged.prepared.retained_bytes.saturating_sub(existing_bytes)
            .saturating_add(metadata_budget),
        0,
    )
    .map(|usage| usage.unwrap_or_else(|| retention_usage_locked_blocking(directory)));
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
                retained_bytes: existing_bytes,
                complete: false,
                unavailable_ranges: normalized_unavailable_ranges(
                    canonical.exact_bytes,
                    &canonical.unavailable_ranges,
                    existing_bytes,
                ),
                error: Some(error.to_string()),
            });
        }
    };
    let additional_available = MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD
        .saturating_sub(usage.thread_bytes)
        .min(MAX_RETAINED_ARTIFACT_BYTES_TOTAL.saturating_sub(usage.global_bytes));
    if additional_available < metadata_budget {
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: existing_bytes,
            complete: false,
            unavailable_ranges: normalized_unavailable_ranges(
                canonical.exact_bytes,
                &canonical.unavailable_ranges,
                existing_bytes,
            ),
            error: Some("artifact metadata does not fit the retained-family budget".into()),
        });
    }
    let retained_bytes = staged.prepared.retained_bytes
        .min(existing_bytes.saturating_add(additional_available.saturating_sub(metadata_budget)));
    if retained_bytes < staged.prepared.retained_bytes {
        // Exact prefix digest, line offsets and sidecar bytes depend on the
        // selected length. Rebuild them outside both retention locks, then
        // check capacity again before installing anything.
        drop(_retention_permit);
        return staged.prepare_smaller(retained_bytes, deadline);
    }
    #[cfg(windows)]
    let _cache_mutation = immutable_snapshot_cache::shared().mutating(&path);
    let retention_token = capture_retention_token(directory);
    let staged_segments = std::mem::take(&mut staged.segments);
    let PreparedCanonicalCommit {
        complete, unavailable_ranges, metadata_bytes, ..
    } = &mut staged.prepared;
    let complete = *complete;
    let unavailable_ranges = std::mem::take(unavailable_ranges);
    // Retention excludes GC during the nonblocking shared-to-exclusive handoff.
    // Readers own the base for the entire family, so attachment must defer while
    // any snapshot acquisition still needs the old segments or sidecar.
    drop(staged.base_lease.take());
    let family_lease = open_regular_artifact(&path).and_then(|(file, _)| {
        file.try_lock()
            .map_err(|_| ReadToolOutputError::StillWriting)?;
        Ok(file)
    });
    let _family_lease = match family_lease {
        Ok(file) => file,
        Err(error) => {
            return Ok(CanonicalOutputArtifact {
                id: Some(id),
                retained_bytes: existing_bytes,
                complete: false,
                unavailable_ranges: normalized_unavailable_ranges(
                    canonical.exact_bytes,
                    &canonical.unavailable_ranges,
                    existing_bytes,
                ),
                error: Some(error.for_model()),
            });
        }
    };
    if let Err(err) = begin_logical_artifact_transaction(&path, true) {
        reject_stale_delta(&retention_token);
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: existing_bytes,
            complete: false,
            unavailable_ranges: normalized_unavailable_ranges(
                canonical.exact_bytes,
                &canonical.unavailable_ranges,
                existing_bytes,
            ),
            error: Some(format!("failed to begin artifact transaction: {err}")),
        });
    }
    match install_staged_logical_segments_blocking(&path, staged_segments, retained_bytes) {
        Ok(_) => {}
        Err((start, staged_path, err)) => {
            reject_stale_delta(&retention_token);
            let _ = reconcile_logical_artifact_transaction(&path);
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
    let sidecar = logical_metadata_path(&path);
    #[cfg(windows)]
    let _sidecar_cache_mutation = immutable_snapshot_cache::shared().mutating_if_present(&sidecar);
    let write = write_bytes_atomically(&sidecar, metadata_bytes);
    if let Err(err) = write {
        let _ = reconcile_logical_artifact_transaction(&path);
        reject_stale_delta(&retention_token);
        return Ok(CanonicalOutputArtifact {
            id: Some(id),
            retained_bytes: existing_bytes,
            complete: false,
            unavailable_ranges: normalized_unavailable_ranges(
                canonical.exact_bytes,
                &canonical.unavailable_ranges,
                existing_bytes,
            ),
            error: Some(format!("failed to write artifact metadata: {err}")),
        });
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
    let disk_bytes = retained_bytes.saturating_add(metadata_bytes.len() as u64);
    match artifact_retention_record_with_bytes_blocking(&path, disk_bytes) {
        Ok(Some(record)) => publish_known_record(
            &retention_token,
            record,
        ),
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
