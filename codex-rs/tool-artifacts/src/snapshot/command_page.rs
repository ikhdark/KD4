//! Owns the desktop page of a finalized command capture.

use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use tokio_util::sync::CancellationToken;

use crate::HistoricalAuthenticity;
use crate::MAX_RAW_OUTPUT_ARTIFACT_BYTES;
use crate::ReadToolOutputError;
use crate::ReadToolOutputResult;
use crate::SelectionStatus;
use crate::ToolOutputSelector;
use crate::capture;
use crate::snapshot::authentication::SnapshotReadLimit;
use super::load_tool_output_snapshot_with_limit;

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
