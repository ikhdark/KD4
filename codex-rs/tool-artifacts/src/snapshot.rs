//! Read and audit authenticated snapshots, command pages and cached selections.
pub(super) mod authentication;
pub(super) mod selection;

use codex_protocol::artifact::script_pages::serialized_len;
use std::path::Path;
use std::sync::Arc;
use std::sync::OnceLock;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::exact_reuse::ExactResultCache;
use crate::exact_reuse::ExactReuseKey;
use crate::{
    ArtifactAccess, ArtifactAccessReason, HistoricalAuthenticity, RetentionObservation, SelectionStatus,
    LOGICAL_ARTIFACT_METADATA_VERSION, LogicalArtifactMetadata, MAX_RAW_OUTPUT_ARTIFACT_BYTES,
    RECOVERY_AGGREGATE_TOKEN_CEILING, RECOVERY_SELECTION_CANCELLED, ReadToolOutputError,
    ReadToolOutputResult, ToolOutputArtifactId, ToolOutputSelector, ToolOutputSnapshot,
    bounded_page_selectors, capture, check_selection_cancelled, metadata_is_reparse_point,
    run_blocking_artifact_io, selective_json, structured,
};
use crate::canonical::retention::{
    observe_canonical_retention, read_with_canonical_retention_failure,
};
use crate::json_pointers::ValidatedJsonPointers;
#[cfg(windows)]
use crate::immutable_snapshot_cache;
use crate::snapshot::authentication::{
    SnapshotReadLimit, load_logical_metadata_with_observation, load_logical_metadata_with_snapshot,
    load_validated_logical_snapshot, load_validated_logical_snapshot_with_limit,
};
use crate::snapshot::selection::select_tool_output_snapshot_indexed;

/// Host-side exact read for transformations of retained evidence. Reuses the
/// selector reader's identity, confinement, integrity, and writer-lock checks;
/// unlike a model projection it must reject any incomplete source.
pub async fn read_complete_canonical_snapshot(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, ReadToolOutputError> {
    let id = ToolOutputArtifactId::parse_canonical(artifact_id)
        .ok_or(ReadToolOutputError::InvalidArtifactId)?;
    let path = codex_home
        .join("tool-output")
        .join(thread_id)
        .join(format!("{id}.log"));
    let failure = observe_canonical_retention(&path)?;
    tokio::task::spawn_blocking(move || {
        let (metadata, snapshot, _family_lease) = read_with_canonical_retention_failure(
            load_logical_metadata_with_snapshot(&path, id), failure,
            |(metadata, _, _)| metadata.version == LOGICAL_ARTIFACT_METADATA_VERSION,
        )?;
        if metadata.authenticity() != HistoricalAuthenticity::Authenticated
            || !metadata.coverage_complete()
            || metadata.canonical_bytes != metadata.retained_bytes
            || metadata.canonical_bytes > max_bytes as u64
        {
            return Err(ReadToolOutputError::InvalidRange(
                "source artifact is incomplete or exceeds the host transformation limit"
                    .to_string(),
            ));
        }
        snapshot.map_or_else(|| load_validated_logical_snapshot(&path, &metadata), Ok)
    })
    .await
    .map_err(ReadToolOutputError::read_failed)?
}



pub async fn read_tool_output_selectors_with_ceiling_and_reuse(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
    selectors: Vec<ToolOutputSelector>,
    token_ceiling: usize,
) -> Result<(ReadToolOutputResult, bool), ReadToolOutputError> {
    let snapshot = load_tool_output_snapshot(codex_home, thread_id, artifact_id).await?;
    let result = snapshot.select(selectors, token_ceiling).await?;
    Ok((result, false))
}

impl ToolOutputSnapshot {
    /// Original byte identity, independent of capture completeness or freshness.
    pub fn authenticity(&self) -> HistoricalAuthenticity {
        self.metadata.authenticity()
    }

    pub fn historical_authenticity(&self) -> &'static str {
        self.authenticity().as_str()
    }

    pub fn page_selectors(
        &self,
        start: u64,
        end: u64,
        token_ceiling: usize,
    ) -> Vec<ToolOutputSelector> {
        bounded_page_selectors(
            &self.metadata.artifact_id,
            &self.bytes,
            start,
            end,
            token_ceiling,
        )
    }

    pub async fn select(
        self: &Arc<Self>,
        selectors: Vec<ToolOutputSelector>,
        token_ceiling: usize,
    ) -> Result<ReadToolOutputResult, ReadToolOutputError> {
        self.select_within_source_bytes(selectors, token_ceiling, usize::MAX)
            .await
    }

    /// `source_bytes` is the caller's max_bytes budget. Structured pages are
    /// shortened to its remainder after earlier results' in-order charges.
    pub async fn select_within_source_bytes(
        self: &Arc<Self>,
        selectors: Vec<ToolOutputSelector>,
        token_ceiling: usize,
        source_bytes: usize,
    ) -> Result<ReadToolOutputResult, ReadToolOutputError> {
        self.select_within_source_bytes_cancellable(selectors, token_ceiling, source_bytes, None).await
    }

    pub(super) async fn select_within_source_bytes_cancellable(
        self: &Arc<Self>,
        selectors: Vec<ToolOutputSelector>,
        token_ceiling: usize,
        source_bytes: usize,
        cancellation: Option<CancellationToken>,
    ) -> Result<ReadToolOutputResult, ReadToolOutputError> {
        check_selection_cancelled(cancellation.as_ref())?;
        let snapshot = Arc::clone(self);
        let observer = codex_protocol::timing::observations::structural::StructuralObserver::current();
        tokio::task::spawn_blocking(move || observer.enter(|| {
            let cancellation = cancellation.as_ref();
            check_selection_cancelled(cancellation)?;
            // Loading the snapshot rechecks custody/access and authenticates
            // its bytes (or a live OS-enforced immutable lease) before this
            // pure cache is reachable. Confine it to that observation: metadata
            // and structural indexes cannot change beneath a cached selection.
            // Cheap byte/line reads and unknown/incomplete sources execute normally.
            let key = (snapshot.authenticity() == HistoricalAuthenticity::Authenticated
                && snapshot.metadata.complete && snapshot.metadata.capture_complete
                && selectors.iter().any(|selector| matches!(selector,
                    ToolOutputSelector::Search { .. } | ToolOutputSelector::Structured { .. }
                    | ToolOutputSelector::JsonPointer { .. } | ToolOutputSelector::Section { .. })))
                .then(|| ExactReuseKey {
                    operation: "artifact.selection.v1", inputs: selectors.clone(),
                    source_revision: (snapshot.metadata.artifact_id.clone(), snapshot.metadata.canonical_sha256.clone()),
                    backend: "authenticated_snapshot", configuration: (token_ceiling, source_bytes),
                });
            if let Some(result) = key.as_ref().and_then(|key| snapshot.selections.get(key)) {
                return Ok((*result).clone());
            }
            // Derive missing lexical addresses once per authenticated recovery
            // transaction, regardless of how the snapshot was first selected.
            let targeted;
            let pointers = if selectors
                .iter()
                .any(|selector| matches!(selector, ToolOutputSelector::JsonPointer { .. }))
            {
                if snapshot.bytes.len() <= crate::json_pointers::MAX_FULL_JSON_INDEX_BYTES {
                    Some(snapshot.indexed_metadata.get_or_init(|| {
                        ValidatedJsonPointers::new(&snapshot.metadata, &snapshot.bytes)
                    }))
                } else {
                    targeted = ValidatedJsonPointers::for_selectors_cancellable(
                        &snapshot.metadata, &snapshot.bytes, &selectors, cancellation,
                        Some(&snapshot.json_syntax),
                    );
                    Some(&targeted)
                }
            } else {
                None
            };
            let result = select_tool_output_snapshot_indexed(
                (&snapshot.metadata, &snapshot.bytes),
                selectors,
                token_ceiling,
                pointers,
                source_bytes,
                (snapshot.authenticity() == HistoricalAuthenticity::Authenticated).then_some(&snapshot.structured_rows),
                cancellation,
            )?;
            check_selection_cancelled(cancellation)?;
            if let Some(key) = key && result.complete
                && let Ok(bytes) = serialized_len(&result)
                && bytes <= 256 * 1024
            {
                let charge = bytes + serialized_len(&key.inputs).unwrap_or(0);
                snapshot.selections.insert(key, Arc::new(result.clone()), charge);
            }
            Ok(result)
        }))
        .await
        .map_err(|err| ReadToolOutputError::Io(format!("failed to select artifact: {err}")))?
    }
}

/// One desktop delivery page from a finalized command capture.
/// The caller must authorize the artifact using a server-owned command item.
pub enum RetainedCommandOutputPage {
    Available {
        bytes: Vec<u8>,
        source_sha256: String,
        next_offset: Option<u64>,
        capture_complete: bool,
    },
    Incomplete,
    Unavailable,
}

pub async fn read_retained_command_output_page(
    home: &Path,
    thread_id: &str,
    artifact_id: &str,
    offset: u64,
    expected_sha256: Option<&str>,
) -> RetainedCommandOutputPage {
    use RetainedCommandOutputPage::{Available, Incomplete, Unavailable};

    const PAGE_BYTES: usize = 256 * 1024;
    let end = offset.saturating_add(PAGE_BYTES as u64);
    let selector = ToolOutputSelector::Bytes { start: offset, end };
    let (bytes, len, source_sha256, capture_complete) = match capture::read_command_log(
        home,
        thread_id,
        artifact_id,
        &[selector],
        PAGE_BYTES,
    )
    .await
    {
        Ok(Some(output)) => {
            let parsed = match serde_json::from_value::<ReadToolOutputResult>(output) {
                Ok(parsed) if parsed.canonical_bytes == parsed.retained_bytes => parsed,
                _ => return Incomplete,
            };
            if offset > parsed.canonical_bytes || parsed.selection_outcome() != SelectionStatus::Complete {
                return Incomplete;
            }
            let [item] = parsed.results.as_slice() else {
                return Incomplete;
            };
            let Some(range) = &item.canonical_range else {
                return Incomplete;
            };
            if range.start != offset || range.end != end.min(parsed.canonical_bytes) {
                return Incomplete;
            }
            let bytes = match (&item.text, &item.data_base64) {
                (Some(text), None) => text.as_bytes().to_vec(),
                (None, Some(data)) => match BASE64_STANDARD.decode(data) {
                    Ok(bytes) => bytes,
                    Err(_) => return Incomplete,
                },
                _ => return Incomplete,
            };
            (bytes, parsed.canonical_bytes, parsed.canonical_sha256, parsed.capture_complete)
        }
        Ok(None) => {
            // Legacy raw logs use the indexed artifact owner's authenticated
            // snapshot path, not an unverified read from the command directory.
            let snapshot = match load_tool_output_snapshot_with_limit(
                home,
                thread_id,
                artifact_id,
                Some(SnapshotReadLimit {
                    max_bytes: MAX_RAW_OUTPUT_ARTIFACT_BYTES,
                    cancellation: CancellationToken::new(),
                    cancelled_message: "command output retrieval cancelled",
                    oversized_message: "legacy command output exceeds its capture limit",
                }),
            )
            .await
            {
                Ok(snapshot) => snapshot,
                Err(ReadToolOutputError::Expired) => return Unavailable,
                Err(_) => return Incomplete,
            };
            let metadata = &snapshot.metadata;
            let len = snapshot.bytes.len() as u64;
            if metadata.authenticity() != HistoricalAuthenticity::Authenticated
                || !metadata.complete
                || metadata.canonical_bytes != len
                || metadata.retained_bytes != len
                || !metadata.unavailable_ranges.is_empty()
                || offset > len
            {
                return Incomplete;
            }
            (
                snapshot.bytes[offset as usize..end.min(len) as usize].to_vec(),
                len,
                metadata.canonical_sha256.clone(),
                metadata.capture_complete,
            )
        }
        Err(ReadToolOutputError::Expired | ReadToolOutputError::InvalidArtifactId) => {
            return Unavailable;
        }
        Err(_) => return Incomplete,
    };
    if source_sha256.len() != 64
        || !source_sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        || expected_sha256.is_some_and(|expected| expected != source_sha256)
        || bytes.len() as u64 != end.min(len) - offset
    {
        return Incomplete;
    }
    let next_offset = end.min(len);
    Available {
        bytes,
        source_sha256,
        next_offset: (next_offset < len).then_some(next_offset),
        capture_complete,
    }
}

pub async fn load_tool_output_snapshot(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
) -> Result<Arc<ToolOutputSnapshot>, ReadToolOutputError> {
    load_tool_output_snapshot_with_limit(codex_home, thread_id, artifact_id, None).await
}

pub async fn load_tool_output_snapshot_cancellable(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
    cancellation: &CancellationToken,
) -> Result<Arc<ToolOutputSnapshot>, ReadToolOutputError> {
    load_tool_output_snapshot_with_limit(
        codex_home,
        thread_id,
        artifact_id,
        Some(SnapshotReadLimit {
            max_bytes: usize::MAX,
            cancellation: cancellation.clone(),
            cancelled_message: RECOVERY_SELECTION_CANCELLED,
            oversized_message: "recovery source exceeds addressable memory",
        }),
    )
    .await
}

pub(super) async fn load_tool_output_snapshot_with_limit(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
    read_limit: Option<SnapshotReadLimit>,
) -> Result<Arc<ToolOutputSnapshot>, ReadToolOutputError> {
    if let Some(limit) = &read_limit {
        limit.check_cancelled()?;
    }
    let id = ToolOutputArtifactId::parse_canonical(artifact_id)
        .ok_or(ReadToolOutputError::InvalidArtifactId)?;
    let path = codex_home
        .join("tool-output")
        .join(thread_id)
        .join(format!("{id}.log"));
    tokio::task::spawn_blocking(move || {
        let read_limit = read_limit.as_ref();
        if let Some(limit) = read_limit {
            limit.check_cancelled()?;
        }
        // Capabilities are published before a possibly stalled writer creates
        // its metadata file. Consult custody before interpreting a missing file
        // as expiry; no disk or cache lock is held under this registry guard.
        let failure = observe_canonical_retention(&path)?;
        #[cfg(windows)]
        let snapshot = immutable_snapshot_cache::shared().load_with_metadata(&path, id, |metadata| {
            load_tool_output_snapshot_with_observation(&path, id, metadata, read_limit)
        });
        #[cfg(not(windows))]
        let snapshot = load_tool_output_snapshot_with_observation(&path, id, None, read_limit);
        let snapshot = read_with_canonical_retention_failure(snapshot, failure,
            |snapshot| snapshot.metadata.version == LOGICAL_ARTIFACT_METADATA_VERSION,
        )?;

        if let Some(limit) = read_limit {
            // A Windows lease hit skips the cold loader entirely.
            limit.check_cancelled()?;
            limit.check_size(snapshot.bytes.len() as u64)?;
        }
        Ok(snapshot)
    })
    .await
    .map_err(ReadToolOutputError::read_failed)?
}

/// Shared by handle audits and compaction. Authentication stays with recovery's
/// storage owners; an empty selection never records delivery or examination.
pub async fn audit_tool_output_reference(
    home: &Path,
    thread_id: &str,
    artifact_id: &str,
    recovery_bytes: usize,
) -> (Value, bool) {
    let mut command_log = true;
    let observation = match capture::read_command_log(home, thread_id, artifact_id, &[], 0).await {
        Ok(Some(output)) => Ok(output),
        Ok(None) => {
            command_log = false;
            match load_tool_output_snapshot(home, thread_id, artifact_id).await {
                Ok(snapshot) => snapshot.select(Vec::new(), RECOVERY_AGGREGATE_TOKEN_CEILING).await
                    .and_then(|output| serde_json::to_value(output)
                        .map(|mut output| {
                            output["historical_authenticity"] = snapshot.historical_authenticity().into();
                            output
                        })
                        .map_err(|error| ReadToolOutputError::Io(error.to_string()))),
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    };
    let mut audit = serde_json::json!({
        "kind": "evidence_handle_audit",
        "artifact_id": artifact_id,
        "owner_thread_id": null,
        "access": ArtifactAccess::Unavailable,
        "content_delivered_by_check": false,
        "content_examined_by_check": false,
        "retention": {"observed": RetentionObservation::Unknown, "guarantee": "point_in_time_only", "indefinite": false},
        "recovery": {"tool": "read_tool_output", "arguments": {"artifact_id": artifact_id, "audit_only": true}},
    });
    match observation {
        Ok(output) => {
            audit["access"] = ArtifactAccess::Readable.as_str().into();
            audit["owner_thread_id"] = thread_id.into();
            audit["identity"] = serde_json::json!({
                "canonical_sha256": output["canonical_sha256"],
                "canonical_bytes": output["canonical_bytes"],
                "historical_authenticity": output["historical_authenticity"],
            });
            audit["retention"]["observed"] = RetentionObservation::Retained.as_str().into();
            audit["retention"]["retained_bytes"] = output["retained_bytes"].clone();
            audit["retention"]["retained_artifact_complete"] = output["retained_artifact_complete"].clone();
            if let Some(ranges) = output.get("unavailable_ranges") {
                audit["retention"]["unavailable_ranges"] = ranges.clone();
            }
            audit["recovery"]["arguments"] = serde_json::json!({
                "artifact_id": artifact_id,
                "selectors": [{"kind": "bytes", "start": 0,
                    "end": output["canonical_bytes"].as_u64().unwrap_or_default().min(recovery_bytes as u64)}],
            });
            audit["message"] = "Readable now in this thread; check delivered no source bytes. Retained bytes and capture completeness are separate from selection delivery or semantic examination. This grants no future retention, cross-thread access or current-source freshness.".into();
        }
        Err(error) => {
            let error = if error == ReadToolOutputError::Expired {
                match find_other_thread_artifact_owner(home, thread_id, artifact_id).await {
                    Some(owner_thread_id) => ReadToolOutputError::OwnedByOtherThread {
                        owner_thread_id, known_descendant: false,
                    },
                    None => error,
                }
            } else { error };
            let (access, reason) = match &error {
                ReadToolOutputError::InvalidArtifactId => {
                    audit["recovery"] = serde_json::json!({
                        "instruction": "Recover the exact canonical artifact UUID from the original owner receipt; do not retry the malformed handle or replay its producer.",
                    });
                    (ArtifactAccess::Invalid, ArtifactAccessReason::InvalidArtifactId)
                }
                ReadToolOutputError::StillWriting => {
                    audit["recovery"] = serde_json::json!({
                        "instruction": "Resume the live operation with its original owner-issued handle; wait for retention to finish. Do not poll this artifact or replay its producer.",
                    });
                    (ArtifactAccess::Writing, ArtifactAccessReason::RetentionPending)
                }
                ReadToolOutputError::OwnedByOtherThread { owner_thread_id, .. } => {
                    audit["owner_thread_id"] = owner_thread_id.clone().into();
                    audit["recovery"] = serde_json::json!({
                        "owner_thread_id": owner_thread_id,
                        "instruction": "Have the owning thread recover and share the required evidence using its original selectors. Do not retry this handle in the calling thread or replay its producer.",
                    });
                    (ArtifactAccess::OtherThread, ArtifactAccessReason::DifferentOwner)
                }
                ReadToolOutputError::Expired => {
                    audit["recovery"]["instruction"] = "Use output already delivered or inspect affected state. Preserve the handle and original selectors; absence here does not prove global expiry or authorize producer replay.".into();
                    (ArtifactAccess::Unavailable, ArtifactAccessReason::NotFoundInCallingThread)
                }
                ReadToolOutputError::Io(_) | ReadToolOutputError::InvalidRange(_) | ReadToolOutputError::Corrupt(_) => {
                    audit["recovery"]["instruction"] = "Preserve the handle and original selectors; resolve the reported storage or access failure before recovery. Use already delivered output; do not replay producer effects.".into();
                    (ArtifactAccess::Unavailable, ArtifactAccessReason::StorageError)
                }
            };
            audit["access"] = access.as_str().into();
            audit["reason"] = reason.as_str().into();
            audit["message"] = error.for_model().into();
        }
    }
    (audit, command_log)
}

fn load_tool_output_snapshot_with_observation(
    path: &Path,
    id: ToolOutputArtifactId,
    protected_metadata: Option<LogicalArtifactMetadata>,
    read_limit: Option<&SnapshotReadLimit>,
) -> Result<Arc<ToolOutputSnapshot>, ReadToolOutputError> {
    let (metadata, snapshot, _family_lease) =
        load_logical_metadata_with_observation(path, id, protected_metadata, read_limit)?;
    let bytes = match snapshot {
        Some(bytes) => bytes,
        None => load_validated_logical_snapshot_with_limit(path, &metadata, read_limit)?,
    };
    if let Some(limit) = read_limit {
        limit.check_cancelled()?;
    }
    Ok(Arc::new(ToolOutputSnapshot {
        metadata,
        bytes,
        indexed_metadata: OnceLock::new(),
        json_syntax: selective_json::SnapshotJsonSyntax::default(),
        structured_rows: structured::SnapshotRows::default(),
        selections: ExactResultCache::new(4, 1024 * 1024),
    }))
}

/// Bounds the ownership diagnosis of a missing handle: one metadata lookup per
/// sibling thread namespace, on the error path only.
const OTHER_THREAD_ARTIFACT_SCAN_LIMIT: usize = 4_096;

/// Diagnoses a handle missing from `thread_id` by naming another thread whose
/// namespace retains the same artifact ID, such as a subagent that produced
/// it. This checks only for the base file; it never opens, authenticates or
/// returns artifact bytes, so recovery remains confined to the calling thread.
/// `None` covers absence, an invalid handle, and an incomplete or failed scan.
pub async fn find_other_thread_artifact_owner(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
) -> Option<String> {
    let id = ToolOutputArtifactId::parse_canonical(artifact_id)?;
    let roots = [codex_home.join("tool-output"), codex_home.join("command-output")];
    let thread_id = thread_id.to_string();
    let file_name = format!("{id}.log");
    run_blocking_artifact_io(move || {
        for root in roots {
            let entries = match std::fs::read_dir(&root) {
                Ok(entries) => entries,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            for entry in entries.take(OTHER_THREAD_ARTIFACT_SCAN_LIMIT) {
                let Ok(entry) = entry else { continue };
                let Ok(owner) = entry.file_name().into_string() else {
                    continue;
                };
                // Directories without valid thread IDs are not thread-owned,
                // and reparse points are not followed into another location.
                if owner == thread_id
                    || codex_protocol::ThreadId::from_string(&owner).is_err()
                    || !entry.file_type().is_ok_and(|kind| kind.is_dir())
                {
                    continue;
                }
                let base = std::fs::symlink_metadata(entry.path().join(&file_name));
                if base.is_ok_and(|base| base.is_file() && !metadata_is_reparse_point(&base)) {
                    return Ok(Some(owner));
                }
            }
        }
        Ok(None)
    })
    .await
    .ok()
    .flatten()
}
