//! Copy verified history evidence into a fork's thread namespace.
use std::path::Path;

use codex_tools::CanonicalJsonIndex;
use codex_tools::CanonicalToolResult;
use codex_tools::CanonicalToolResultKind;

use crate::{
    ArtifactProtection, ToolOutputArtifactId, artifact_residency_file, raw_json_pointer_index,
};
use crate::artifact_family::logical_artifact_family_exists;
use crate::canonical::create::create_canonical_output_artifact_with_backing;
use crate::history_protection::{
    publish_tool_history_protection, verify_tool_history_artifact_blocking,
};
use crate::retention::locks::{
    record_retention_sweep_permit_failure, retention_sweep_admission_for_directory,
    retention_sweep_permit_blocking,
};
use crate::snapshot::authentication::{
    load_logical_metadata_with_snapshot, load_validated_logical_snapshot,
};

/// Copies one exact, complete logical artifact into a new thread-owned artifact namespace.
///
/// Forks cannot reuse the parent's handle because `read_tool_output` is deliberately confined to
/// the current thread. Preserve the opaque ID inside the child namespace so already-persisted
/// bounded output does not expose a stale handle, while validating and copying the exact bytes.
/// Any failure is fail-open for callers: the fork keeps the bounded output in canonical history
/// and simply omits the receipt candidate.
pub async fn remint_tool_history_artifact_for_thread(
    codex_home: &Path,
    source_thread_id: &str,
    target_thread_id: &str,
    artifact_id: &str,
    expected_bytes: u64,
    expected_sha256: &str,
) -> Result<String, String> {
    if source_thread_id == target_thread_id {
        return Err("tool-history artifact remint requires a distinct target thread".to_string());
    }
    let source_id = artifact_id
        .parse::<ToolOutputArtifactId>()
        .map_err(|_| "invalid source tool-output artifact id".to_string())?;
    if source_id.to_string() != artifact_id {
        return Err("non-canonical source tool-output artifact id".to_string());
    }
    let source_path = codex_home
        .join("tool-output")
        .join(source_thread_id)
        .join(format!("{source_id}.log"));
    let expected_sha256 = expected_sha256.to_string();
    let expected_sha256_for_check = expected_sha256.clone();
    let (metadata, bytes) = tokio::task::spawn_blocking(move || {
        let (mut metadata, snapshot, _family_lease) =
            load_logical_metadata_with_snapshot(&source_path, source_id).map_err(|err| {
                format!(
                    "failed to load source artifact metadata: {}",
                    err.for_model()
                )
            })?;
        if !metadata.capture_complete
            || !metadata.complete
            || metadata.retained_bytes != expected_bytes
            || metadata.canonical_bytes != expected_bytes
            || !metadata.unavailable_ranges.is_empty()
            || metadata.canonical_sha256 != expected_sha256_for_check
            || metadata.retained_sha256.as_deref().is_some_and(|digest| digest != expected_sha256_for_check)
        {
            return Err(
                "source artifact identity does not match tool-history metadata".to_string(),
            );
        }
        // The target is protected during creation, so authenticate the source's
        // recoverable payload and address bounds before carrying them forward.
        let bytes = match snapshot {
            Some(bytes) => {
                metadata.json_pointers = CanonicalJsonIndex::from_wire_map(
                    raw_json_pointer_index(&bytes).unwrap_or_default(),
                );
                if !metadata.json_pointers.is_empty() {
                    metadata.canonical_kind = CanonicalToolResultKind::Json;
                }
                bytes
            }
            None => load_validated_logical_snapshot(&source_path, &metadata)
                .map_err(|err| format!("failed to validate source artifact: {}", err.for_model()))?,
        };
        Ok((metadata, bytes))
    })
    .await
    .map_err(|err| format!("artifact remint verification task failed: {err}"))??;


    let target_path = codex_home
        .join("tool-output")
        .join(target_thread_id)
        .join(format!("{source_id}.log"));
    let target_path_for_check = target_path.clone();
    let home = codex_home.to_path_buf();
    let target_thread = target_thread_id.to_string();
    let expected_sha256_for_target = expected_sha256.clone();
    let (metadata, verified_existing) = tokio::task::spawn_blocking(move || {
        let residency = artifact_residency_file(&home, &target_thread, false)
            .map_err(|err| format!("failed to acquire target artifact residency: {err}"))?;
        if !logical_artifact_family_exists(&target_path_for_check)
            .map_err(|err| format!("failed to inspect target artifact namespace: {err}"))?
        {
            return Ok::<_, String>((metadata, None));
        }
        let lease = verify_tool_history_artifact_blocking(
            &target_path_for_check,
            expected_bytes,
            &expected_sha256_for_target,
            Some(&metadata),
        )
        .map_err(|err| format!("target artifact collision: {}", err.message()))?;
        Ok((metadata, Some((residency, lease))))
    })
    .await
    .map_err(|err| format!("target artifact verification task failed: {err}"))??;

    if let Some((residency, lease)) = verified_existing {
        let directory = target_path.parent().ok_or_else(|| "target artifact has no directory".to_string())?;
        let (root, semaphore) = retention_sweep_admission_for_directory(directory)
            .await
            .map_err(|err| format!("target artifact protection admission failed: {err}"))?;
        let process_permit = semaphore
            .acquire_owned()
            .await
            .map_err(|err| format!("target artifact protection admission failed: {err}"))?;
        tokio::task::spawn_blocking(move || {
            let (_residency, _lease) = (residency, lease);
            let _permit = retention_sweep_permit_blocking(&root, process_permit).map_err(|err| {
                record_retention_sweep_permit_failure(&root, &err);
                format!("target artifact protection lock failed: {err}")
            })?;
            publish_tool_history_protection(&target_path)
        })
        .await
        .map_err(|err| format!("target artifact protection worker failed: {err}"))??;
        return Ok(artifact_id.to_string());
    }

    let canonical = CanonicalToolResult {
        kind: metadata.canonical_kind,
        approximate_tokens: codex_utils_string::approx_tokens_from_byte_count(bytes.len()),
        bytes,
        value: None,
        sha256: expected_sha256,
        exact_bytes: expected_bytes,
        complete: true,
        unavailable_ranges: Vec::new(),
        json_pointers: metadata.json_pointers,
        sections: metadata.sections,
    };
    let reminted = create_canonical_output_artifact_with_backing(
        (codex_home, target_thread_id),
        &canonical,
        source_id,
        Some(ArtifactProtection::ToolHistory),
        None,
        true,
        std::future::ready,
    )
    .await;
    let reminted_id = reminted.artifact_id().ok_or_else(|| {
        reminted.error.clone().unwrap_or_else(|| "artifact remint failed".to_string())
    })?;
    // Both canonical history and directory bodies keep the parent's opaque
    // handles. Never publish a successful remint under a different handle.
    if reminted_id != artifact_id {
        return Err("artifact remint changed the opaque artifact id".to_string());
    }
    if !reminted.complete
        || reminted.retained_bytes != expected_bytes
        || !reminted.unavailable_ranges.is_empty()
    {
        return Err(reminted.error.unwrap_or_else(|| "reminted artifact is not complete".to_string()));
    }
    Ok(reminted_id)
}
