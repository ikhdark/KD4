//! Durable recovery artifacts: creation and release of their protection.
use std::path::Path;

use codex_tools::CanonicalToolResult;

use crate::{
    ArtifactProtection, CanonicalOutputArtifact, ToolOutputArtifactId, run_blocking_artifact_io,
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

fn has_complete_bytes(canonical: &CanonicalToolResult) -> bool {
    canonical.complete
        && canonical.unavailable_ranges.is_empty()
        && canonical.exact_bytes == canonical.bytes.len() as u64
}

/// Retains complete selector-addressable evidence for an external durable
/// owner, such as an automatically acknowledged wake delivery. Its protection
/// survives history pruning and lasts until the existing unresumable-thread
/// artifact reclamation removes the containing store.
pub async fn create_durable_recovery_artifact(
    codex_home: &Path,
    thread_id: &str,
    canonical: &CanonicalToolResult,
) -> CanonicalOutputArtifact {
    if !has_complete_bytes(canonical) {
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
                Ok(()) => {}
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
