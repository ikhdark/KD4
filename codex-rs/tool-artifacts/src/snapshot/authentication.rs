//! Authenticate logical and legacy payloads under read limits and writer locks.
use std::fs::File;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;

use codex_tools::CanonicalByteRange;
use codex_tools::CanonicalJsonIndex;
use codex_tools::CanonicalToolResultKind;
use sha2::Digest;
use sha2::Sha256;
use tokio_util::sync::CancellationToken;

use crate::{
    LOGICAL_ARTIFACT_METADATA_VERSION, LogicalArtifactMetadata, LogicalArtifactSegment,
    MAX_RAW_OUTPUT_ARTIFACT_BYTES, MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD,
    MAX_RETAINED_ARTIFACT_BYTES_TOTAL, RawCaptureMetadata, ReadToolOutputError,
    STREAMING_ARTIFACT_BUFFER_BYTES, ToolOutputArtifactId, logical_metadata_path,
    logical_segment_path, logical_transaction_path, open_regular_artifact,
};
use crate::canonical::metadata::canonical_line_starts;
use crate::logical_transaction::{
    read_artifact_metadata_bounded, reconcile_logical_artifact_transaction,
};
use crate::retention::index::{
    capture_retention_token, normalized_tool_output_root, reject_stale_delta,
    tool_output_root_for_directory,
};
use crate::retention::locks::{
    RetentionSweepPermit, advance_retention_interprocess_generation, held_retention_locks,
    retention_interprocess_lock_target, retention_sweep_semaphore,
};

// Read-only recovery must make progress after a committed transaction loses
// its writer. Follow the writer's retention -> family lock order, using only
// nonblocking admission: live writers and slow storage never gain a new lock
// dependency on a reader that is waiting for them.
fn reconcile_orphaned_artifact_on_read(path: &Path) -> Result<(), ReadToolOutputError> {
    let directory = path.parent().ok_or(ReadToolOutputError::InvalidArtifactId)?;
    let root = normalized_tool_output_root(&tool_output_root_for_directory(directory));
    let process_permit = retention_sweep_semaphore(&root).try_acquire_owned()
        .map_err(|_| ReadToolOutputError::StillWriting)?;
    let target = retention_interprocess_lock_target(&root);
    let lock = codex_file_system::try_acquire_atomic_write_lock(&target)
        .map_err(|error| ReadToolOutputError::Io(error.to_string()))?
        .ok_or(ReadToolOutputError::StillWriting)?;
    advance_retention_interprocess_generation(&root, &target, /*deadline*/ None)
        .map_err(|error| ReadToolOutputError::Io(error.to_string()))?;
    held_retention_locks().insert(root.clone(), lock);
    let _retention = RetentionSweepPermit { root, _process_permit: process_permit };
    let (family, _) = open_regular_artifact(path)?;
    family.try_lock().map_err(|_| ReadToolOutputError::StillWriting)?;
    reconcile_logical_artifact_transaction(path)
        .map_err(|error| ReadToolOutputError::Io(error.to_string()))?;
    reject_stale_delta(&capture_retention_token(directory));
    Ok(())
}

// An opt-in limit for transforms that require the whole snapshot but cannot use
// an arbitrary retained payload. Recovery and capture still use their own limits.
pub(crate) struct SnapshotReadLimit {
    pub(crate) max_bytes: usize,
    pub(crate) cancellation: CancellationToken,
    pub(crate) cancelled_message: &'static str,
    pub(crate) oversized_message: &'static str,
}

impl SnapshotReadLimit {
    pub(crate) fn check_cancelled(&self) -> Result<(), ReadToolOutputError> {
        if self.cancellation.is_cancelled() {
            return Err(ReadToolOutputError::Io(self.cancelled_message.into()));
        }
        Ok(())
    }

    pub(crate) fn check_size(&self, bytes: u64) -> Result<(), ReadToolOutputError> {
        if bytes > self.max_bytes as u64 {
            return Err(ReadToolOutputError::Io(self.oversized_message.into()));
        }
        Ok(())
    }
}

// Check between bounded reads as well as before and after the payload operation.
// A synchronous OS read already in progress cannot be interrupted here.
struct CancellableSnapshotReader<'a, R> {
    inner: R,
    limit: &'a SnapshotReadLimit,
}

impl<R: Read> Read for CancellableSnapshotReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.limit.cancellation.is_cancelled() {
            return Err(std::io::Error::other(self.limit.cancelled_message));
        }
        let chunk_len = buf.len().min(STREAMING_ARTIFACT_BUFFER_BYTES);
        self.inner.read(&mut buf[..chunk_len])
    }
}

pub(crate) fn read_snapshot_payload<T>(
    mut reader: impl Read,
    limit: Option<&SnapshotReadLimit>,
    operation: impl FnOnce(&mut dyn Read) -> std::io::Result<T>,
) -> Result<T, ReadToolOutputError> {
    let result = if let Some(limit) = limit {
        limit.check_cancelled()?;
        let result = operation(&mut CancellableSnapshotReader { inner: reader, limit });
        limit.check_cancelled()?;
        result
    } else {
        operation(&mut reader)
    };
    result.map_err(|err| ReadToolOutputError::Io(format!("failed to read artifact: {err}")))
}

pub(crate) fn load_logical_metadata_with_snapshot(
    path: &Path,
    id: ToolOutputArtifactId,
) -> Result<(LogicalArtifactMetadata, Option<Vec<u8>>, File), ReadToolOutputError> {
    load_logical_metadata_with_observation(path, id, None, None)
}

pub(crate) fn load_logical_metadata_with_observation(
    path: &Path,
    id: ToolOutputArtifactId,
    protected_metadata: Option<LogicalArtifactMetadata>,
    read_limit: Option<&SnapshotReadLimit>,
) -> Result<(LogicalArtifactMetadata, Option<Vec<u8>>, File), ReadToolOutputError> {
    if let Some(limit) = read_limit {
        limit.check_cancelled()?;
    }
    match std::fs::symlink_metadata(logical_transaction_path(path)) {
        Ok(_) => reconcile_orphaned_artifact_on_read(path)?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(ReadToolOutputError::Io(format!(
                "failed to inspect artifact transaction: {err}"
            )));
        }
    }
    let metadata_path = logical_metadata_path(path);
    // Pair raw completion status with its bytes under the producer's lock.
    // Reading status first could certify a same-size replacement using stale
    // metadata from the previous completed capture.
    let (file, _) = open_regular_artifact(path)?;
    file.try_lock_shared()
        .map_err(|_| ReadToolOutputError::StillWriting)?;
    if logical_transaction_path(path).try_exists()
        .map_err(|error| ReadToolOutputError::Io(error.to_string()))?
    {
        return Err(ReadToolOutputError::StillWriting);
    }
    if let Some(metadata) = protected_metadata {
        if metadata.version != LOGICAL_ARTIFACT_METADATA_VERSION || metadata.artifact_id != id.to_string() {
            return Err(ReadToolOutputError::Io("artifact metadata version or identity mismatch".into()));
        }
        return Ok((metadata, None, file));
    }
    let metadata_bytes = read_artifact_metadata_bounded(&metadata_path);
    let raw_capture = match metadata_bytes {
        Ok(bytes) => {
            if let Ok(raw) = serde_json::from_slice::<RawCaptureMetadata>(&bytes) {
                if !matches!(raw.raw_capture_version, 1 | 2) {
                    return Err(ReadToolOutputError::Io(
                        "unsupported raw capture metadata version".to_string(),
                    ));
                }
                if raw.artifact_id != id.to_string() {
                    return Err(ReadToolOutputError::Corrupt(
                        "raw capture metadata identity mismatch".to_string(),
                    ));
                }
                Some(raw)
            } else {
                let metadata: LogicalArtifactMetadata =
                    serde_json::from_slice(&bytes).map_err(|err| {
                        ReadToolOutputError::Corrupt(format!("failed to parse artifact metadata: {err}"))
                    })?;
                if metadata.version != LOGICAL_ARTIFACT_METADATA_VERSION {
                    return Err(ReadToolOutputError::Io(
                        "artifact metadata version mismatch".to_string(),
                    ));
                }
                if metadata.artifact_id != id.to_string() {
                    return Err(ReadToolOutputError::Corrupt(
                        "artifact metadata identity mismatch".to_string(),
                    ));
                }
                return Ok((metadata, None, file));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(ReadToolOutputError::Io(format!(
                "failed to read artifact metadata: {err}"
            )));
        }
    };
    let mut max_raw_bytes = MAX_RAW_OUTPUT_ARTIFACT_BYTES;
    if let Some(limit) = read_limit {
        limit.check_cancelled()?;
        // Raw captures need the actual length, not just the sidecar's claim.
        // Inspect this same file under the family lock, not a second path open.
        let bytes = file
            .metadata()
            .map_err(|err| ReadToolOutputError::Io(format!("failed to inspect artifact: {err}")))?
            .len();
        limit.check_size(bytes)?;
        max_raw_bytes = max_raw_bytes.min(limit.max_bytes);
    }
    let mut contents = Vec::new();
    // Limit even a file that grows after its length was observed. The lookahead
    // distinguishes a source at the limit from an oversized one.
    read_snapshot_payload(
        (&file).take(max_raw_bytes as u64 + 1),
        read_limit,
        |reader| reader.read_to_end(&mut contents),
    )?;
    if let Some(limit) = read_limit {
        limit.check_size(contents.len() as u64)?;
    }
    if contents.len() > MAX_RAW_OUTPUT_ARTIFACT_BYTES {
        return Err(ReadToolOutputError::Corrupt(
            "raw artifact exceeds its retained-byte limit".into(),
        ));
    }
    let bytes = contents.len() as u64;
    if raw_capture
        .as_ref()
        .is_some_and(|raw| raw.retained_bytes != bytes)
    {
        return Err(ReadToolOutputError::Corrupt(
            "raw capture size does not match metadata".to_string(),
        ));
    }
    let sha256 = hex::encode(Sha256::digest(&contents));
    if let Some(raw) = &raw_capture
        && raw.raw_capture_version == 2
        && raw.retained_sha256.as_deref() != Some(sha256.as_str())
    {
        return Err(ReadToolOutputError::Corrupt(
            "raw capture SHA identity does not match metadata".into(),
        ));
    }
    let metadata = LogicalArtifactMetadata {
        // Zero is an internal-only marker, never a persisted logical format.
        // A legacy raw receipt can be checked against an independent expected
        // digest, but cannot authenticate original bytes by ID alone.
        version: if raw_capture
            .as_ref()
            .is_some_and(|raw| raw.raw_capture_version == 2)
        {
            LOGICAL_ARTIFACT_METADATA_VERSION
        } else {
            0
        },
        artifact_id: id.to_string(),
        canonical_kind: CanonicalToolResultKind::Bytes,
        canonical_sha256: sha256.clone(),
        retained_sha256: Some(sha256),
        canonical_bytes: bytes,
        retained_bytes: bytes,
        capture_complete: raw_capture.is_some_and(|raw| raw.capture_complete),
        complete: true,
        unavailable_ranges: Vec::new(),
        json_pointers: CanonicalJsonIndex::default(),
        sections: Vec::new(),
        // Line addressing is optional; authenticated bytes must remain usable
        // when a dense line directory exceeds its independent memory bound.
        line_starts: canonical_line_starts(&contents).unwrap_or_default(),
        segments: vec![LogicalArtifactSegment {
            index: 0,
            range: CanonicalByteRange::new(0, bytes),
        }],
    };
    Ok((metadata, Some(contents), file))
}


pub(crate) fn visit_logical_range(
    path: &Path,
    metadata: &LogicalArtifactMetadata,
    range: CanonicalByteRange,
    read_limit: Option<&SnapshotReadLimit>,
    mut visit: impl FnMut(&mut File, u64) -> Result<(), ReadToolOutputError>,
) -> Result<(), ReadToolOutputError> {
    if let Some(limit) = read_limit {
        limit.check_cancelled()?;
        limit.check_size(range.len())?;
    }
    if range.start > range.end || range.end > metadata.retained_bytes {
        return Err(ReadToolOutputError::InvalidRange(format!(
            "byte range must be within retained bytes 0..{}",
            metadata.retained_bytes
        )));
    }
    if metadata.retained_bytes > MAX_RETAINED_ARTIFACT_BYTES_PER_THREAD.min(MAX_RETAINED_ARTIFACT_BYTES_TOTAL) {
        return Err(ReadToolOutputError::Corrupt("artifact exceeds its retained-byte limit".into()));
    }
    let mut covered = 0;
    for segment in &metadata.segments {
        if segment.range.start != covered || segment.range.end < covered
            || segment.range.end > metadata.retained_bytes
        {
            return Err(ReadToolOutputError::Corrupt("artifact segment coverage is invalid".into()));
        }
        covered = segment.range.end;
    }
    if covered != metadata.retained_bytes {
        return Err(ReadToolOutputError::Corrupt("artifact segments do not cover retained bytes".into()));
    }
    for segment in &metadata.segments {
        if let Some(limit) = read_limit {
            limit.check_cancelled()?;
        }
        // Validate size and read bytes through the same opened regular file.
        // Snapshot recovery used to open every segment once for validation and
        // again for delivery, including for a one-byte requested selection.
        let segment_path = logical_segment_path(path, segment.index);
        let (mut file, actual_bytes) = open_regular_artifact(&segment_path)?;
        file.try_lock_shared()
            .map_err(|_| ReadToolOutputError::StillWriting)?;
        if actual_bytes != segment.range.len() {
            return Err(ReadToolOutputError::Corrupt(
                "artifact segment size does not match metadata".to_string(),
            ));
        }
        let start = range.start.max(segment.range.start);
        let end = range.end.min(segment.range.end);
        if start >= end {
            continue;
        }
        file.seek(SeekFrom::Start(start - segment.range.start))
            .map_err(|err| ReadToolOutputError::Io(format!("failed to seek artifact: {err}")))?;
        visit(&mut file, end - start)?;
    }
    Ok(())
}

fn read_logical_range_with_limit(
    path: &Path,
    metadata: &LogicalArtifactMetadata,
    range: CanonicalByteRange,
    read_limit: Option<&SnapshotReadLimit>,
) -> Result<Vec<u8>, ReadToolOutputError> {
    let mut output = Vec::new();
    visit_logical_range(path, metadata, range, read_limit, |file, length| {
        let length = usize::try_from(length)
            .map_err(|_| ReadToolOutputError::Io("artifact range exceeds addressable memory".into()))?;
        output.try_reserve(length)
            .map_err(|_| ReadToolOutputError::Io("artifact range allocation failed".into()))?;
        let offset = output.len();
        output.resize(offset + length, 0);
        read_snapshot_payload(file, read_limit, |reader| {
            reader.read_exact(&mut output[offset..])
        })
    })?;
    if output.len() as u64 != range.len() {
        return Err(ReadToolOutputError::Corrupt(
            "artifact segments do not cover the requested range".to_string(),
        ));
    }
    Ok(output)
}

pub(crate) fn load_validated_logical_snapshot(
    path: &Path,
    metadata: &LogicalArtifactMetadata,
) -> Result<Vec<u8>, ReadToolOutputError> {
    load_validated_logical_snapshot_with_limit(path, metadata, None)
}

pub(crate) fn verify_logical_payload_digest(
    metadata: &LogicalArtifactMetadata,
    actual_sha256: &str,
) -> Result<(), ReadToolOutputError> {
    let expected_sha256 = metadata.retained_sha256.as_deref().or_else(|| {
        (metadata.complete && metadata.retained_bytes == metadata.canonical_bytes)
            .then_some(metadata.canonical_sha256.as_str())
    });
    let Some(expected_sha256) = expected_sha256 else {
        return Err(ReadToolOutputError::Corrupt(
            "incomplete artifact metadata has no retained SHA identity".to_string(),
        ));
    };
    if actual_sha256 != expected_sha256
        || (metadata.complete && actual_sha256 != metadata.canonical_sha256)
        || metadata.canonical_sha256.len() != 64
        || !metadata
            .canonical_sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(ReadToolOutputError::Corrupt(
            "artifact SHA identity does not match metadata".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_logical_snapshot_metadata(metadata: &LogicalArtifactMetadata) -> Result<(), ReadToolOutputError> {
    let unavailable_ranges_are_invalid =
        metadata
            .unavailable_ranges
            .iter()
            .enumerate()
            .any(|(index, range)| {
                range.start >= range.end
                    || range.end > metadata.canonical_bytes
                    || index.checked_sub(1).is_some_and(|previous| {
                        metadata.unavailable_ranges[previous].end >= range.start
                    })
            });
    if metadata.retained_bytes > metadata.canonical_bytes
        || unavailable_ranges_are_invalid
        || (metadata.complete
            && (metadata.retained_bytes != metadata.canonical_bytes
                || !metadata.unavailable_ranges.is_empty()))
        || (!metadata.complete && metadata.unavailable_ranges.is_empty())
    {
        return Err(ReadToolOutputError::Corrupt(
            "artifact retained and unavailable ranges do not match metadata".to_string(),
        ));
    }
    let ranges_are_valid = metadata.json_pointers.all_ranges_within(metadata.canonical_bytes) && metadata.sections.iter().all(|section| {
        section
            .canonical_range
            .is_none_or(|range| range.start <= range.end && range.end <= metadata.canonical_bytes)
    });
    if !ranges_are_valid {
        return Err(ReadToolOutputError::Corrupt(
            "artifact selector index is outside the validated snapshot".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn load_validated_logical_snapshot_with_limit(
    path: &Path,
    metadata: &LogicalArtifactMetadata,
    read_limit: Option<&SnapshotReadLimit>,
) -> Result<Vec<u8>, ReadToolOutputError> {
    validate_logical_snapshot_metadata(metadata)?;
    let snapshot = read_logical_range_with_limit(
        path,
        metadata,
        CanonicalByteRange::new(0, metadata.retained_bytes),
        read_limit,
    )?;
    if let Some(limit) = read_limit {
        limit.check_cancelled()?;
    }
    verify_logical_payload_digest(metadata, &hex::encode(Sha256::digest(&snapshot)))?;
    // A newline-dense result stores an empty index, and its line and search
    // selectors fail explicitly. Any stored index must match exactly.
    if !metadata.line_starts.is_empty()
        && canonical_line_starts(&snapshot).ok().as_ref() != Some(&metadata.line_starts)
    {
        return Err(ReadToolOutputError::Corrupt(
            "artifact line index does not match its validated snapshot".to_string(),
        ));
    }
    Ok(snapshot)
}

pub(crate) fn validated_snapshot_range(
    snapshot: &[u8],
    range: CanonicalByteRange,
) -> Result<&[u8], ReadToolOutputError> {
    let start = usize::try_from(range.start)
        .map_err(|_| ReadToolOutputError::InvalidRange("byte range is too large".to_string()))?;
    let end = usize::try_from(range.end)
        .map_err(|_| ReadToolOutputError::InvalidRange("byte range is too large".to_string()))?;
    snapshot.get(start..end).ok_or_else(|| {
        ReadToolOutputError::InvalidRange(
            "byte range is outside the validated artifact snapshot".to_string(),
        )
    })
}
