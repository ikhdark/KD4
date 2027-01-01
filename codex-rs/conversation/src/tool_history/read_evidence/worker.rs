//! Resolve worker source references and byte coverage from captured reads, never live files.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use codex_agent_task_store::AttemptId;
use codex_tool_artifacts::normalize_byte_ranges_with_fit;
use codex_utils_string::is_sha256_hex;
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::super::ToolHistoryState;

use crate::operation_history::worker_read::{ReadSource, WorkerRead};

/// Ranges address the canonical text of this many bytes. A decoded origin also
/// binds the original source bytes, even when another encoding produces exactly
/// the same text. Revisions sort by length.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SnapshotRevision {
    pub bytes: u64,
    pub sha256: String,
    pub source_sha256: Option<String>,
}

type RevisionRanges = BTreeMap<SnapshotRevision, Vec<(u64, u64)>>;
type WorkerSourceRanges = BTreeMap<String, RevisionRanges>;

impl SnapshotRevision {
    /// The ranges that were read from bytes that the current text still has,
    /// and whether every revision is one of those. A file may grow after a
    /// read: its first bytes, up to the size that was read, must still have
    /// the hash of that read. Decoded text counts only for the same source.
    pub fn unchanged_ranges(
        revisions: &RevisionRanges, text: &str, source_sha256: Option<&str>,
    ) -> (Vec<(u64, u64)>, bool) {
        let mut hasher = Sha256::new();
        let mut hashed = 0;
        let mut ranges = Vec::new();
        let mut all = true;
        // Ascending lengths let one pass over the text check every revision.
        for (revision, read) in revisions {
            let bytes = usize::try_from(revision.bytes).unwrap_or(usize::MAX);
            let same = revision.source_sha256.as_deref() == source_sha256
                && (source_sha256.is_none() || bytes == text.len())
                && text.as_bytes().get(hashed..bytes).is_some_and(|more| {
                    hasher.update(more);
                    hashed = bytes;
                    hex::encode(hasher.clone().finalize()) == revision.sha256
                });
            if same { ranges.extend_from_slice(read) } else { all = false }
        }
        (normalize_byte_ranges_with_fit(ranges, |_, _| true), all)
    }
}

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

    /// Resolve (canonical URI, lowercase hash prefix) pairs in order, or
    /// return the first unresolved index. This proves neither coverage nor
    /// freshness. A fork, correction or past turn cannot lend its reads.
    pub fn resolve_worker_read_hashes(
        &self,
        thread_id: &str,
        turn_id: &str,
        prefixes: &[(String, String)],
    ) -> Result<Vec<String>, usize> {
        let mut captures = prefixes.iter()
            .map(|(uri, _)| (uri.as_str(), BTreeSet::<String>::new()))
            .collect::<BTreeMap<_, _>>();
        // Join both native and carrier IDs, not user-controlled printed
        // output or a candidate from the enclosing script.
        for attempt in self.operation_attempts.values().flat_map(crate::operation_history::OperationAttempts::iter) {
            if attempt.thread_id != thread_id || attempt.turn_id != turn_id {
                continue;
            }
            let Some(read) = self.code_mode_nested_evidence.get(attempt.model_call_id())
                .and_then(|calls| calls.get(&attempt.call_id))
            else {
                continue;
            };
            let observation = &read.observation;
            if !observation.successful || observation.call_id != attempt.call_id {
                continue;
            }
            let Ok(packet) = serde_json::from_str::<Value>(&read.output) else {
                continue;
            };
            let (Some(uri), Some(hash)) = (
                packet["canonical_uri"].as_str(),
                packet["source_sha256"].as_str(),
            ) else {
                continue;
            };
            let Some(hashes) = captures.get_mut(uri) else {
                continue;
            };
            if !packet["git_source"].is_null()
                || !packet["canonical_bytes"].is_u64()
                || !is_sha256_hex(hash)
                || packet["results"].as_array().is_none_or(Vec::is_empty)
                || !observation.source_dependencies.iter().any(|dependency| {
                    !dependency.recursive && dependency.locator_uri.as_deref() == Some(uri)
                })
            {
                continue;
            }
            // For decoded UTF-16 this is the original file digest, not
            // canonical_sha256 (the retained UTF-8 representation).
            // A command with unknown effects marks every earlier read as not
            // current. The prefix still names the revision that was read.
            hashes.insert(hash.to_ascii_lowercase());
        }
        prefixes.iter().enumerate().map(|(index, (uri, prefix))| {
            let mut candidates = captures[uri.as_str()].iter()
                .filter(|hash| hash.starts_with(prefix.as_str()));
            match (candidates.next(), candidates.next()) {
                (Some(hash), None) => Ok(hash.clone()),
                _ => Err(index),
            }
        }).collect()
    }
}
