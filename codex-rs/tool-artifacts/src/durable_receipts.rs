//! Durable receipt creation, release and authenticated loading.
use std::path::Path;

use codex_tools::CanonicalToolResult;
use sha2::Digest;
use sha2::Sha256;

use crate::{
    ArtifactProtection, CanonicalOutputArtifact, DURABLE_RECEIPT_PROTECTION_MARKER_BYTES,
    ReadToolOutputError, ToolOutputArtifactId, load_tool_output_snapshot, run_blocking_artifact_io,
    sync_parent_directory,
};
use crate::canonical::create::create_canonical_output_artifact_with_backing;
use crate::canonical::metadata::normalized_unavailable_ranges;
use crate::retention::index::{
    capture_retention_token, publish_known_record, publish_known_remove, reject_stale_delta,
};
use crate::retention::listing::artifact_retention_record_blocking;
use crate::retention::locks::{
    record_retention_sweep_permit_failure, retention_sweep_admission_for_directory,
    retention_sweep_permit_blocking,
};

/// Retains recovery owned by a durable receipt outside conversation history.
/// Its protection survives history pruning and lasts until the existing
/// unresumable-thread artifact reclamation removes the containing store.
pub async fn create_durable_receipt_artifact(
    codex_home: &Path,
    thread_id: &str,
    canonical: &CanonicalToolResult,
) -> CanonicalOutputArtifact {
    // Validate the loader contract before any filesystem staging or protection.
    if !canonical.complete
        || !canonical.unavailable_ranges.is_empty()
        || canonical.exact_bytes != canonical.bytes.len() as u64
        || decode_durable_receipt(&canonical.bytes).is_none()
        || hex::encode(Sha256::digest(&canonical.bytes)) != canonical.sha256
    {
        return CanonicalOutputArtifact {
            id: None,
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: normalized_unavailable_ranges(
                canonical.exact_bytes, &canonical.unavailable_ranges, 0,
            ),
            error: Some("durable receipt requires complete JSON of at most 64 KiB with a matching digest".into()),
        };
    }
    create_durable_recovery_artifact(codex_home, thread_id, canonical).await
}

/// Retains complete selector-addressable evidence for an external durable
/// owner, such as an automatically acknowledged wake delivery. Unlike the
/// decoded receipt API, these payloads are recovered via ordinary selectors
/// and can use the canonical artifact size limit.
pub async fn create_durable_recovery_artifact(
    codex_home: &Path,
    thread_id: &str,
    canonical: &CanonicalToolResult,
) -> CanonicalOutputArtifact {
    if !canonical.complete
        || !canonical.unavailable_ranges.is_empty()
        || canonical.exact_bytes != canonical.bytes.len() as u64
    {
        return CanonicalOutputArtifact {
            id: None,
            retained_bytes: 0,
            complete: false,
            unavailable_ranges: normalized_unavailable_ranges(
                canonical.exact_bytes, &canonical.unavailable_ranges, 0,
            ),
            error: Some("durable recovery requires complete canonical bytes".into()),
        };
    }
    let cleanup_home = codex_home.to_path_buf();
    let cleanup_thread = thread_id.to_string();
    create_canonical_output_artifact_with_backing(
        (codex_home, thread_id),
        canonical,
        ToolOutputArtifactId::new(),
        Some(ArtifactProtection::DurableReceipt),
        None,
        false,
        move |mut artifact| async move {
            // Completion is still owned when a response observer disappears.
            // A failed capture never acquired an external durable reference.
            if !artifact.complete
                && let Some(id) = artifact.id
                && let Err(error) = release_unpublished_durable_receipt_artifact(
                    &cleanup_home, &cleanup_thread, id,
                ).await
            {
                let original = artifact.error.take()
                    .unwrap_or_else(|| "durable receipt capture incomplete".to_string());
                artifact.error = Some(format!("{original}; protection cleanup failed: {error}"));
            }
            artifact
        },
    )
    .await
}

/// Releases only a never-adopted durable receipt's protection. Caller must have
/// confirmed that publication did not commit; ambiguous outcomes retain custody.
/// The bytes remain an ordinary cache artifact and history protection is untouched.
pub async fn release_unpublished_durable_receipt_artifact(
    codex_home: &Path,
    thread_id: &str,
    id: ToolOutputArtifactId,
) -> Result<(), String> {
    let directory = codex_home.join("tool-output").join(thread_id);
    let path = directory.join(format!("{id}.log"));
    let (root, semaphore) = retention_sweep_admission_for_directory(&directory)
        .await
        .map_err(|error| format!("durable receipt release admission failed: {error}"))?;
    let permit = semaphore.acquire_owned().await
        .map_err(|error| format!("durable receipt release admission closed: {error}"))?;
    run_blocking_artifact_io(move || {
        let token = capture_retention_token(&directory);
        let _permit = retention_sweep_permit_blocking(&root, permit).map_err(|error| {
            record_retention_sweep_permit_failure(&root, &error);
            reject_stale_delta(&token);
            std::io::Error::other(format!("durable receipt release lock failed: {error}"))
        })?;
        let result = (|| {
            let marker = ArtifactProtection::DurableReceipt.path(&path);
            match std::fs::remove_file(&marker) {
                Ok(()) => sync_parent_directory(&marker)
                    .map_err(|error| format!("durable receipt release sync failed: {error}"))?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("durable receipt release failed: {error}")),
            }
            match artifact_retention_record_blocking(&path)
                .map_err(|error| format!("durable receipt release observation failed: {error}"))?
            {
                Some(record) => publish_known_record(&token, record),
                None => publish_known_remove(&token, &path, false),
            }
            Ok(())
        })();
        if result.is_err() {
            reject_stale_delta(&token);
        }
        Ok(result)
    }).await.map_err(|error| format!("durable receipt release worker failed: {error}"))?
}

const MAX_DURABLE_RECEIPT_BYTES: usize = 64 * 1024;

fn decode_durable_receipt(bytes: &[u8]) -> Option<serde_json::Value> {
    if bytes.len() > MAX_DURABLE_RECEIPT_BYTES {
        return None;
    }
    serde_json::from_slice(bytes).ok()
}

/// Load a small immutable receipt via the existing thread-confined artifact
/// owner. Ordinary output snapshots never acquire receipt authority.
pub async fn load_durable_receipt(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
) -> Option<serde_json::Value> {
    load_durable_receipt_checked(codex_home, thread_id, artifact_id).await.ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DurableReceiptLoadError {
    InvalidId,
    Missing,
    Unreadable,
    Unauthenticated,
    Incompatible,
}

impl DurableReceiptLoadError {
    pub fn model_reason(self) -> &'static str {
        match self {
            Self::InvalidId => "native validation receipt ID is invalid; use the original receipt ID",
            Self::Missing => "native validation receipt is missing from this thread's receipt store; recover the original receipt through its owner",
            Self::Unreadable => "native validation receipt could not be read; resolve access at the original receipt store before rechecking",
            Self::Unauthenticated => "native validation receipt is incomplete or could not be authenticated; do not use it as proof",
            Self::Incompatible => "native validation receipt format is incompatible; use a supported receipt from the original owner",
        }
    }

    fn from_io(error: std::io::Error) -> Self {
        if error.kind() == std::io::ErrorKind::NotFound {
            Self::Missing
        } else {
            Self::Unreadable
        }
    }
}

pub async fn load_durable_receipt_checked(
    codex_home: &Path,
    thread_id: &str,
    artifact_id: &str,
) -> Result<serde_json::Value, DurableReceiptLoadError> {
    use DurableReceiptLoadError as Error;
    let id = artifact_id.parse::<ToolOutputArtifactId>().map_err(|_| Error::InvalidId)?;
    if id.to_string() != artifact_id {
        return Err(Error::InvalidId);
    }
    let path = codex_home.join("tool-output").join(thread_id).join(format!("{id}.log"));
    let marker = ArtifactProtection::DurableReceipt.path(&path);
    if tokio::fs::metadata(&marker).await.map_err(Error::from_io)?.len()
        != DURABLE_RECEIPT_PROTECTION_MARKER_BYTES.len() as u64
        || tokio::fs::read(marker).await.map_err(Error::from_io)? != DURABLE_RECEIPT_PROTECTION_MARKER_BYTES
    {
        return Err(Error::Unauthenticated);
    }
    if tokio::fs::metadata(&path).await.map_err(Error::from_io)?.len() > MAX_DURABLE_RECEIPT_BYTES as u64 {
        return Err(Error::Incompatible);
    }
    let snapshot = load_tool_output_snapshot(codex_home, thread_id, artifact_id).await.map_err(|error| match error {
        ReadToolOutputError::Expired | ReadToolOutputError::OwnedByOtherThread { .. } => Error::Missing,
        ReadToolOutputError::Io(_) => Error::Unreadable,
        _ => Error::Unauthenticated,
    })?;
    if snapshot.historical_authenticity() != "authenticated"
        || !snapshot.metadata.capture_complete
        || !snapshot.metadata.complete
        || !snapshot.metadata.unavailable_ranges.is_empty()
    {
        return Err(Error::Unauthenticated);
    }
    decode_durable_receipt(&snapshot.bytes).ok_or(Error::Incompatible)
}
