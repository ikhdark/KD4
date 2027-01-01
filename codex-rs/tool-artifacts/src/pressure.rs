//! On-demand storage observations and bounded, process-local eviction receipts.
//! Quotas deliberately retain their existing logical-file-length semantics.
mod allocation;
mod eviction_receipts;

use super::artifact_family::LOG_SUFFIX;
use super::artifact_family::SEGMENT_INFIX;
use super::artifact_family::STATUS_SUFFIX;
use super::lock_retention_registry;
use super::logical_artifact_stem;
use super::metadata_is_reparse_point;
use super::normalized_retention_path;
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use std::path::PathBuf;
pub(super) use eviction_receipts::EvictionOutcome;
pub(super) use eviction_receipts::EvictionReason;
pub(super) use eviction_receipts::EvictionReceipt;
pub(super) use eviction_receipts::EvictionScope;
pub(super) use eviction_receipts::record_eviction;
use allocation::Storage;
use allocation::allocation;

const NOT_A_REGULAR_DIRECTORY: &str = "artifact directory is not a regular directory";

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum StorageStatus {
    Absent,
    Observed,
    Unknown,
}

pub(super) fn unknown_storage(error: impl std::fmt::Display) -> Value {
    serde_json::json!({"status":StorageStatus::Unknown, "error":error.to_string()})
}

// Inventory and pre-eviction accounting must classify sidecars identically.
fn storage_member(name: &str) -> Option<(&str, bool)> {
    let receipt = name.strip_suffix(super::DURABLE_RECEIPT_PROTECTION_EXTENSION)
        .and_then(|prefix| prefix.strip_suffix('.'));
    let stem = logical_artifact_stem(name)
        .or_else(|| name.strip_suffix(super::ACTIVE_TOOL_HISTORY_PROTECTION_EXTENSION)
            .and_then(|prefix| prefix.strip_suffix('.')))
        .or_else(|| name.strip_suffix(STATUS_SUFFIX))
        .or(receipt)?;
    let payload = receipt.is_none() && (name.ends_with(LOG_SUFFIX) || name.contains(SEGMENT_INFIX));
    Some((stem, payload))
}

/// Inventory only committed artifact families, not staging files or unrelated
/// files. Physical totals deduplicate opened file IDs across the whole scope.
fn inventory(directory: &Path, artifact_id: &str) -> std::io::Result<Value> {
    match std::fs::symlink_metadata(directory) {
        Ok(metadata)
            if metadata.is_dir()
                && !metadata_is_reparse_point(&metadata)
                && !metadata.file_type().is_symlink() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(serde_json::json!({"status":StorageStatus::Absent, "thread":null, "artifact":null}));
        }
        Err(error) => return Err(error),
        Ok(_) => {
            return Err(std::io::Error::other(
                NOT_A_REGULAR_DIRECTORY,
            ));
        }
    }
    let mut thread = Storage::default();
    let mut artifact = Storage::default();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some((stem, payload)) = storage_member(name) else {
            continue;
        };
        let allocation = allocation(&entry.path())?;
        thread.add(&allocation, payload)?;
        if stem == artifact_id {
            artifact.add(&allocation, payload)?;
        }
    }
    Ok(serde_json::json!({
        "status":StorageStatus::Observed,
        "thread":thread.report()?,
        "artifact":artifact.report()?,
    }))
}

pub(super) fn before_eviction(base: &Path, members: &[(PathBuf, bool)]) -> Value {
    let Some((directory, id)) = base.parent().zip(base.file_stem().and_then(|stem| stem.to_str()))
    else {
        return serde_json::json!({"status":StorageStatus::Unknown});
    };
    let mut artifact = Storage::default();
    let observed = (|| {
        match std::fs::symlink_metadata(directory) {
            Ok(meta) if meta.is_dir() && !metadata_is_reparse_point(&meta) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Value::Null),
            Err(error) => return Err(error),
            Ok(_) => return Err(std::io::Error::other(NOT_A_REGULAR_DIRECTORY)),
        }
        for (path, _) in members {
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some((stem, payload)) = storage_member(name) else {
                continue;
            };
            if stem != id {
                continue;
            }
            artifact.add(&allocation(path)?, payload)?;
        }
        artifact.report()
    })();
    match observed {
        Ok(value) => value,
        Err(error) => unknown_storage(error),
    }
}

/// An explicit audit pays for allocation queries; ordinary recovery and
/// retention reconciliation keep their existing fast listing-only path.
pub async fn audit(directory: PathBuf, artifact_id: String) -> Value {
    let artifact_id = crate::command_log::parse_handle(&artifact_id)
        .map_or(artifact_id, |(id, _)| id.to_string());
    if artifact_id.parse::<super::ToolOutputArtifactId>().is_err() {
        return serde_json::json!({"status":StorageStatus::Unknown, "reason":crate::ArtifactAccessReason::InvalidArtifactId});
    }
    let result = super::run_blocking_artifact_io(move || {
        let store = directory.parent().and_then(Path::file_name).and_then(|name| name.to_str()).unwrap_or("unknown");
        let path = normalized_retention_path(&directory.join(format!("{artifact_id}.log")));
        let eviction = lock_retention_registry().evictions.iter().rev()
            .find(|receipt| receipt.path == path).map(|receipt| receipt.value.clone());
        let storage = match inventory(&directory, &artifact_id) {
            Ok(value) => value,
            Err(error) => serde_json::json!({
                "status":StorageStatus::Unknown, "thread":null, "artifact":null, "error":error.to_string(),
            }),
        };
        Ok(serde_json::json!({
            "storage":storage,
            "store":store,
            "scope":"caller_thread_store",
            "observation":"non_atomic_point_in_time; no retention lease",
            "physical_accounting":"unique opened volume/file IDs and allocation sizes; excludes filesystem metadata and block-level sharing",
            "logical_accounting":"retained payload file lengths; logical_storage_bytes also includes metadata/status sidecars and protection markers",
            "additivity":"thread physical total deduplicates shared backing; artifact physical totals must not be summed",
            "sharing_accounting":"shared and exclusive partition unique physical allocation by hard-link count greater than one or equal to one; sharing can extend outside this scope",
            "quota_accounting":if store == "tool-output" {"unchanged summed family file lengths including metadata; not physical allocation"}
                else if store == "command-output" {"not subject to snapshot count/byte quotas"} else {"unknown"},
            "eviction":eviction,
            "eviction_history":"last 128 receipts in this process only; absent receipt is unknown, not proof of no eviction",
        }))
    }).await;
    result
        .unwrap_or_else(unknown_storage)
}
