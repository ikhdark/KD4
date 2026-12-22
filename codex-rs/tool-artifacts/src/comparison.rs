//! Bounded byte comparison of retained evidence, not model-visible previews.
//! Reuses the snapshot owner's authentication and thread confinement.

use super::HistoricalAuthenticity;
use super::ReadToolOutputError;
use super::ToolOutputSelector;
use super::ToolOutputSelectorResult;
use super::capture;
use super::SnapshotReadLimit;
use super::LOGICAL_ARTIFACT_METADATA_VERSION;
use super::ToolOutputArtifactId;
use super::canonical::metadata::MAX_CANONICAL_LINE_OFFSETS;
use super::canonical::retention::{observe_canonical_retention, read_with_canonical_retention_failure};
#[cfg(windows)]
use super::immutable_snapshot_cache;
use super::snapshot::authentication::{
    load_logical_metadata_with_observation, read_snapshot_payload,
    validate_logical_snapshot_metadata, verify_logical_payload_digest, visit_logical_range,
};
use codex_tools::CanonicalByteRange;
use sha2::Digest;
use sha2::Sha256;
use base64::Engine as _;
use serde::Deserialize;
use serde::Serialize;
use std::path::Path;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_COMPARISON_BYTES: usize = 64 * 1024;
pub const MAX_COMPARISON_BYTES: usize = 1024 * 1024;
const MAX_DIFFERENCE_RANGES: usize = 32;
const CANCELLED_COMPARISON: &str = "artifact comparison cancelled; no verdict delivered";

#[derive(Serialize)]
pub(crate) struct ComparisonSource {
    artifact_id: String,
    canonical_sha256: Option<String>,
    canonical_bytes: u64,
    retained_bytes: u64,
    capture_complete: bool,
    historical_authenticity: HistoricalAuthenticity,
    available_prefix_bytes: u64,
}

// Decode the raw command reader's envelope without weakening snapshot identity.
#[derive(Deserialize)]
struct RawCommandComparisonInput {
    artifact_id: String,
    // Raw output always has this key, but may explicitly report a missing digest.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    canonical_sha256: Option<String>,
    canonical_bytes: u64,
    retained_bytes: u64,
    retained_artifact_complete: bool,
    results: Vec<ToolOutputSelectorResult>,
}

pub(super) struct Input {
    source: ComparisonSource,
    prefix: Vec<u8>,
    // Every compared prefix byte is producer output. An incomplete capture with
    // no located gap (for example head/tail command output with an inline
    // omission marker) can differ from a full capture of identical output.
    exact_prefix: bool,
}

impl Input {
    pub(super) fn from_logical(metadata: &super::LogicalArtifactMetadata, mut prefix: Vec<u8>) -> Self {
        // Only the exact contiguous canonical prefix before the first gap is
        // comparable; never treat a missing span as a deletion.
        let available = metadata.unavailable_ranges.first().map_or(
            metadata.retained_bytes, |range| range.start.min(metadata.retained_bytes),
        );
        prefix.truncate(available as usize);
        let historical_authenticity = metadata.authenticity();
        let authenticated = historical_authenticity == HistoricalAuthenticity::Authenticated;
        Self {
            exact_prefix: authenticated && metadata.capture_complete,
            source: ComparisonSource {
                artifact_id: metadata.artifact_id.clone(),
                canonical_sha256: Some(metadata.canonical_sha256.clone()),
                canonical_bytes: metadata.canonical_bytes,
                retained_bytes: metadata.retained_bytes,
                capture_complete: authenticated
                    && metadata.coverage_complete()
                    && metadata.canonical_bytes == metadata.retained_bytes,
                historical_authenticity,
                available_prefix_bytes: available,
            },
            prefix,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct DifferenceRange {
    start: u64,
    end: u64,
}

crate::status::artifact_status!(ComparisonVerdict {
    Equal => "equal",
    Different => "different",
    Inconclusive => "inconclusive",
});

crate::status::artifact_status!(ComparisonLimitation {
    IncompleteCapture => "incomplete_capture",
    UnverifiedOrigin => "unverified_origin",
    ComparisonLimit => "comparison_limit",
});

#[derive(Serialize)]
pub struct ArtifactComparison {
    pub verdict: &'static str,
    left: ComparisonSource,
    right: ComparisonSource,
    compared_bytes: u64,
    comparison_complete: bool,
    observed_different_bytes: u64,
    difference_ranges: Vec<DifferenceRange>,
    difference_ranges_complete: bool,
    length_difference: bool,
    limitations: Vec<ComparisonLimitation>,
}

async fn load_input(
    home: &Path,
    thread: &str,
    artifact_id: &str,
    max_bytes: usize,
    cancellation: &CancellationToken,
) -> Result<Input, ReadToolOutputError> {
    if cancellation.is_cancelled() {
        return Err(ReadToolOutputError::Io(CANCELLED_COMPARISON.into()));
    }
    let raw = capture::read_command_log_cancellable(
        home,
        thread,
        artifact_id,
        &[ToolOutputSelector::Bytes {
            start: 0,
            end: max_bytes as u64,
        }],
        max_bytes,
        Some(cancellation),
    ).await;
    if cancellation.is_cancelled() {
        return Err(ReadToolOutputError::Io(CANCELLED_COMPARISON.into()));
    }
    if let Some(value) = raw? {
        let output: RawCommandComparisonInput = serde_json::from_value(value).map_err(|error| {
            ReadToolOutputError::Io(format!("invalid command comparison input: {error}"))
        })?;
        if output.retained_artifact_complete && output.canonical_sha256.is_none() {
            return Err(ReadToolOutputError::Io(
                "invalid command comparison input: complete capture has no digest".into(),
            ));
        }
        let row = output.results.first().ok_or_else(|| {
            ReadToolOutputError::Io("command comparison input has no byte selection".into())
        })?;
        let prefix = if let Some(text) = &row.text {
            text.as_bytes().to_vec()
        } else if let Some(encoded) = &row.data_base64 {
            base64::engine::general_purpose::STANDARD
                .decode(encoded)
                .map_err(|error| {
                    ReadToolOutputError::Io(format!("invalid command bytes: {error}"))
                })?
        } else {
            return Err(ReadToolOutputError::Io(
                "command comparison input has no bytes".into(),
            ));
        };
        if row
            .canonical_range
            .is_none_or(|range| range.start != 0 || range.end != prefix.len() as u64)
        {
            return Err(ReadToolOutputError::Io(
                "command comparison byte coordinates do not match".into(),
            ));
        }
        return Ok(Input {
            exact_prefix: output.retained_artifact_complete,
            source: ComparisonSource {
                artifact_id: output.artifact_id,
                canonical_sha256: output.canonical_sha256,
                canonical_bytes: output.canonical_bytes,
                retained_bytes: output.retained_bytes,
                capture_complete: output.retained_artifact_complete,
                // The command-log reader does not authenticate producer-time identity.
                historical_authenticity: HistoricalAuthenticity::Unverified,
                available_prefix_bytes: output.retained_bytes,
            },
            prefix,
        });
    }
    load_authenticated_comparison_prefix(
        home, thread, artifact_id, max_bytes, SnapshotReadLimit {
            max_bytes: usize::MAX,
            cancellation: cancellation.clone(),
            cancelled_message: CANCELLED_COMPARISON,
            oversized_message: "comparison source exceeds addressable memory",
        },
    ).await
}

// A small comparison still authenticates the entire committed family before
// yielding any verdict. On a cold logical read, stream that authentication
// and retain only the requested prefix; do not fill the full snapshot cache.
async fn load_authenticated_comparison_prefix(
    home: &Path,
    thread_id: &str,
    artifact_id: &str,
    prefix_bytes: usize,
    limit: SnapshotReadLimit,
) -> Result<Input, ReadToolOutputError> {
    limit.check_cancelled()?;
    let id = ToolOutputArtifactId::parse_canonical(artifact_id)
        .ok_or(ReadToolOutputError::InvalidArtifactId)?;
    let path = home.join("tool-output").join(thread_id).join(format!("{id}.log"));
    tokio::task::spawn_blocking(move || {
        let failure = observe_canonical_retention(&path)?;
        #[cfg(windows)]
        if let Some(snapshot) = immutable_snapshot_cache::shared().read_cached(&path, id) {
            limit.check_cancelled()?;
            return Ok(Input::from_logical(
                &snapshot.metadata, snapshot.bytes[..snapshot.bytes.len().min(prefix_bytes)].to_vec(),
            ));
        }
        let (metadata, stored_raw, _family_lease) = read_with_canonical_retention_failure(
            load_logical_metadata_with_observation(&path, id, None, Some(&limit)), failure,
            |(metadata, _, _)| metadata.version == LOGICAL_ARTIFACT_METADATA_VERSION,
        )?;

        if let Some(mut raw) = stored_raw {
            raw.truncate(raw.len().min(prefix_bytes));
            limit.check_cancelled()?;
            return Ok(Input::from_logical(&metadata, raw));
        }
        validate_logical_snapshot_metadata(&metadata)?;
        let prefix_capacity = metadata.retained_bytes.min(prefix_bytes as u64) as usize;
        let mut prefix = Vec::new();
        prefix.try_reserve_exact(prefix_capacity)
            .map_err(|_| ReadToolOutputError::Io("comparison prefix allocation failed".into()))?;
        let mut digest = Sha256::new();
        let mut offset = 0_u64;
        let line_starts = &metadata.line_starts;
        let mut lines = line_starts.iter();
        let mut valid_lines = line_starts.is_empty()
            || (line_starts.len() <= MAX_CANONICAL_LINE_OFFSETS && lines.next() == Some(&0));
        let mut buffer = vec![0_u8; 64 * 1024];
        visit_logical_range(
            &path, &metadata, CanonicalByteRange::new(0, metadata.retained_bytes), Some(&limit),
            |file, length| {
                let mut remaining = length;
                while remaining > 0 {
                    let count = remaining.min(buffer.len() as u64) as usize;
                    let bytes = &mut buffer[..count];
                    read_snapshot_payload(&mut *file, Some(&limit), |reader| reader.read_exact(bytes))?;
                    digest.update(&*bytes);
                    let copy = (prefix_capacity - prefix.len()).min(count);
                    prefix.extend_from_slice(&bytes[..copy]);
                    if valid_lines && !line_starts.is_empty() {
                        for relative in memchr::memchr_iter(b'\n', bytes) {
                            let next = offset + relative as u64 + 1;
                            if next < metadata.retained_bytes && lines.next() != Some(&next) {
                                valid_lines = false;
                                break;
                            }
                        }
                    }
                    offset += count as u64;
                    remaining -= count as u64;
                }
                Ok(())
            },
        )?;
        limit.check_cancelled()?;
        verify_logical_payload_digest(&metadata, &hex::encode(digest.finalize()))?;
        if !valid_lines || lines.next().is_some() {
            return Err(ReadToolOutputError::invalid_line_index());
        }
        Ok(Input::from_logical(&metadata, prefix))
    }).await.map_err(ReadToolOutputError::read_failed)?
}

pub async fn compare_artifacts(
    home: &Path,
    thread: &str,
    left_id: &str,
    right_id: &str,
    max_bytes: usize,
    cancellation: &CancellationToken,
) -> Result<ArtifactComparison, ReadToolOutputError> {
    let cancelled =
        || ReadToolOutputError::Io(CANCELLED_COMPARISON.into());
    if cancellation.is_cancelled() {
        return Err(cancelled());
    }
    let left = load_input(home, thread, left_id, max_bytes, cancellation).await?;
    if cancellation.is_cancelled() {
        return Err(cancelled());
    }
    let right = load_input(home, thread, right_id, max_bytes, cancellation).await?;
    let compared = left.prefix.len().min(right.prefix.len());
    let mut different = 0;
    let mut ranges: Vec<DifferenceRange> = Vec::new();
    let mut ranges_complete = true;
    let mut previous_different = false;
    for (index, (a, b)) in left.prefix.iter().zip(&right.prefix).enumerate() {
        if index % 4096 == 0 && cancellation.is_cancelled() {
            return Err(cancelled());
        }
        if a != b {
            different += 1;
            if previous_different {
                if ranges_complete && let Some(range) = ranges.last_mut() {
                    range.end = index as u64 + 1;
                }
            } else if ranges.len() < MAX_DIFFERENCE_RANGES {
                ranges.push(DifferenceRange {
                    start: index as u64,
                    end: index as u64 + 1,
                });
            } else {
                ranges_complete = false;
            }
        }
        previous_different = a != b;
    }
    if cancellation.is_cancelled() {
        return Err(cancelled());
    }
    let authenticated = left.source.historical_authenticity == HistoricalAuthenticity::Authenticated
        && right.source.historical_authenticity == HistoricalAuthenticity::Authenticated;
    let captures_complete = left.source.capture_complete && right.source.capture_complete;
    let length_difference = authenticated
        && captures_complete
        && left.source.canonical_bytes != right.source.canonical_bytes;
    let comparison_complete = captures_complete
        && left.prefix.len() as u64 == left.source.canonical_bytes
        && right.prefix.len() as u64 == right.source.canonical_bytes;
    // A mismatch proves different producer output only where both compared
    // prefixes are producer bytes; an unlocated omission stays inconclusive.
    let mismatch_evidence = different > 0 && left.exact_prefix && right.exact_prefix;
    let verdict = if authenticated && (mismatch_evidence || length_difference) {
        ComparisonVerdict::Different
    } else if authenticated && comparison_complete {
        ComparisonVerdict::Equal
    } else {
        ComparisonVerdict::Inconclusive
    };
    let mut limitations = Vec::new();
    if !captures_complete {
        limitations.push(ComparisonLimitation::IncompleteCapture);
    }
    if !authenticated {
        limitations.push(ComparisonLimitation::UnverifiedOrigin);
    }
    if left.source.available_prefix_bytes > max_bytes as u64
        || right.source.available_prefix_bytes > max_bytes as u64
    {
        limitations.push(ComparisonLimitation::ComparisonLimit);
    }
    Ok(ArtifactComparison {
        verdict: verdict.as_str(),
        left: left.source,
        right: right.source,
        compared_bytes: compared as u64,
        comparison_complete,
        observed_different_bytes: different,
        difference_ranges: ranges,
        difference_ranges_complete: ranges_complete,
        length_difference,
        limitations,
    })
}
