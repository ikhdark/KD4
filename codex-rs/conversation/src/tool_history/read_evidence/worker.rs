//! Resolve a worker's byte coverage from captured reads, never live files.

use std::collections::BTreeMap;

use codex_agent_task_store::AttemptId;
use codex_tool_artifacts::normalize_byte_ranges_with_fit;

use super::super::ToolHistoryState;

use crate::operation_history::worker_read::{ReadSource, WorkerRead};

/// Ranges address the canonical text of this many bytes. A decoded origin also
/// binds the original source bytes, even when another encoding produces exactly
/// the same text.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SnapshotRevision {
    pub bytes: u64,
    pub sha256: String,
    pub source_sha256: Option<String>,
}

type RevisionRanges = BTreeMap<SnapshotRevision, Vec<(u64, u64)>>;
type WorkerSourceRanges = BTreeMap<String, RevisionRanges>;

impl ToolHistoryState {
    /// Literal acquisition by one bound attempt, not currentness or semantic review.
    /// File and recovery operations occupy distinct journal buckets with no shared order.
    pub fn worker_source_ranges(&self, thread: &str, attempt: AttemptId) -> Option<WorkerSourceRanges> {
        let mut observed = false;
        let mut sources = WorkerSourceRanges::new();
        let mut origins = BTreeMap::new();
        let mut recoveries = Vec::new();
        let mut add = |uri: &str, file: &WorkerRead, ranges: &[(u64, u64)]| {
            if !ranges.is_empty() {
                let revision = SnapshotRevision {
                    bytes: file.bytes, sha256: file.sha256.clone(), source_sha256: file.source_sha256.clone(),
                };
                sources.entry(uri.to_owned()).or_default()
                    .entry(revision).or_default().extend_from_slice(ranges);
            }
        };
        for call in self.operation_attempts.values().flat_map(crate::operation_history::OperationAttempts::iter) {
            let Some(observation) = call.worker_observation(thread, attempt) else { continue };
            observed = true;
            let Some(read) = &observation.read else { continue };
            match &read.source {
                ReadSource::File { uri, snapshot } => {
                    add(uri, read, &read.ranges);
                    if let Some(id) = snapshot {
                        origins.entry(id).and_modify(|entry| *entry = None)
                            .or_insert(Some((&call.call_id, uri, read)));
                    }
                }
                ReadSource::Recovery { origin_call_id, artifact } => {
                    recoveries.push((origin_call_id, artifact, read));
                }
            }
        }
        for (origin, artifact, page) in recoveries {
            if let Some((call, uri, file)) = origins.get(artifact).copied().flatten()
                && origin == call && page.sha256 == file.sha256 && page.bytes == file.bytes
            {
                add(uri, file, &page.ranges);
            }
        }
        for ranges in sources.values_mut().flat_map(|hashes| hashes.values_mut()) {
            *ranges = normalize_byte_ranges_with_fit(std::mem::take(ranges), |_, _| true);
        }
        observed.then_some(sources)
    }
}
