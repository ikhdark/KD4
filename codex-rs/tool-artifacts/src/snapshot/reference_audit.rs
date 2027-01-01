//! Owns the audit of an artifact handle without delivering its bytes.

use std::path::Path;

use serde_json::Value;

use crate::ArtifactAccess;
use crate::ArtifactAccessReason;
use crate::RECOVERY_AGGREGATE_TOKEN_CEILING;
use crate::ReadToolOutputError;
use crate::RetentionObservation;
use crate::capture;
use crate::metadata_is_reparse_point;
use crate::run_blocking_artifact_io;
use super::load_tool_output_snapshot;

const READABLE_NOW: &str =
    "Readable now in this thread; check delivered no source bytes. Retained bytes and capture completeness are separate from selection delivery or semantic examination. This grants no future retention, cross-thread access or current-source freshness.";
const RECOVER_ARTIFACT_UUID: &str =
    "Recover the exact canonical artifact UUID from the original owner receipt; do not retry the malformed handle or replay its producer.";
const RESUME_LIVE_OPERATION: &str =
    "Resume the live operation with its original owner-issued handle; wait for retention to finish. Do not poll this artifact or replay its producer.";
const ASK_OWNING_THREAD: &str =
    "Have the owning thread recover and share the required evidence using its original selectors. Do not retry this handle in the calling thread or replay its producer.";
const ARTIFACT_NOT_FOUND_HERE: &str =
    "Preserve the handle and original selectors. Output already delivered covers only its own ranges; recover outstanding selections through the original owner. Inspect affected state only to verify effects. Absence here does not prove global expiry or authorize producer replay.";
const RESOLVE_ACCESS_FAILURE: &str =
    "Preserve the handle and original selectors; resolve the reported storage or access failure before recovery. Use already delivered output; do not replay producer effects.";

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
            audit["message"] = READABLE_NOW.into();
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
                        "instruction": RECOVER_ARTIFACT_UUID,
                    });
                    (ArtifactAccess::Invalid, ArtifactAccessReason::InvalidArtifactId)
                }
                ReadToolOutputError::StillWriting => {
                    audit["recovery"] = serde_json::json!({
                        "instruction": RESUME_LIVE_OPERATION,
                    });
                    (ArtifactAccess::Writing, ArtifactAccessReason::RetentionPending)
                }
                ReadToolOutputError::OwnedByOtherThread { owner_thread_id, .. } => {
                    audit["owner_thread_id"] = owner_thread_id.clone().into();
                    audit["recovery"] = serde_json::json!({
                        "owner_thread_id": owner_thread_id,
                        "instruction": ASK_OWNING_THREAD,
                    });
                    (ArtifactAccess::OtherThread, ArtifactAccessReason::DifferentOwner)
                }
                ReadToolOutputError::Expired => {
                    audit["recovery"]["instruction"] = ARTIFACT_NOT_FOUND_HERE.into();
                    (ArtifactAccess::Unavailable, ArtifactAccessReason::NotFoundInCallingThread)
                }
                ReadToolOutputError::Io(_) | ReadToolOutputError::InvalidRange(_) | ReadToolOutputError::SelectorsOverBudget | ReadToolOutputError::Corrupt(_) => {
                    audit["recovery"]["instruction"] = RESOLVE_ACCESS_FAILURE.into();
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
    let (id, stream) = crate::command_log::parse_handle(artifact_id)?;
    let roots = [stream.is_none().then(|| codex_home.join("tool-output")), Some(codex_home.join("command-output"))];
    let thread_id = thread_id.to_string();
    let file_name = format!("{id}.log");
    run_blocking_artifact_io(move || {
        for root in roots.into_iter().flatten() {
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
